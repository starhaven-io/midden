use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Map, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{backup, safe_io};

/// Loaded `~/.claude.json` plus the raw text it was parsed from. The raw text
/// is kept to report size deltas without re-serializing twice, and to notice
/// that the file changed before it is replaced.
pub struct ClaudeJson {
    pub raw: String,
    pub data: Value,
}

impl ClaudeJson {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = safe_io::read_to_string(path, safe_io::MAX_CLAUDE_JSON_BYTES)
            .with_context(|| format!("read {}", path.display()))?;
        let data: Value =
            serde_json::from_str(&raw).with_context(|| format!("parse {}", path.display()))?;
        Ok(Self { raw, data })
    }

    pub fn projects(&self) -> Option<&Map<String, Value>> {
        self.data.get("projects").and_then(Value::as_object)
    }

    pub fn projects_mut(&mut self) -> Option<&mut Map<String, Value>> {
        self.data.get_mut("projects").and_then(Value::as_object_mut)
    }

    /// Back up the file at `path`, then replace it with this data. Returns the
    /// backup path and the size written.
    ///
    /// Refuses if the file no longer holds the text this was loaded from: some
    /// other program saved it since, and replacing it would undo that save. No
    /// file API compares and renames in one step, so a save that lands between
    /// the two is still lost.
    pub fn save(&self, path: &Path) -> Result<(PathBuf, usize)> {
        let contents = render(&self.data)?;
        let backup = backup::timestamped_copy(path)?;
        write_atomic(path, &contents, || {
            let unchanged = self.ensure_unchanged(path);
            if unchanged.is_err() {
                // Nothing will be replaced, so there is nothing to restore.
                let _ = std::fs::remove_file(&backup);
            }
            unchanged
        })?;
        Ok((backup, contents.len()))
    }

    fn ensure_unchanged(&self, path: &Path) -> Result<()> {
        let current = safe_io::read_to_string(path, safe_io::MAX_CLAUDE_JSON_BYTES)
            .with_context(|| format!("re-read {} before replacing it", path.display()))?;
        if current != self.raw {
            bail!(
                "{} changed after midden read it, so midden did not write it. Quit Claude Code \
                 if it is running, then try again",
                path.display()
            );
        }
        Ok(())
    }
}

/// Render the JSON the same way Claude Code would: indent=2, preserving key
/// order. We rely on `serde_json`'s `preserve_order` feature so unrelated keys
/// keep their original positions.
pub fn render(data: &Value) -> Result<String> {
    serde_json::to_string_pretty(data).map_err(|e| anyhow!("serialize: {e}"))
}

/// The `projects.<dir>` entry whose key refers to `root`, if any. Claude Code
/// records the working directory as the shell reported it, which can differ
/// from the canonical form (macOS `/var` -> `/private/var`), so fall back to
/// comparing canonicalized keys when no exact match exists.
pub fn project_entry<'a>(data: &'a Value, root: &Path) -> Option<&'a Value> {
    let projects = data.get("projects")?.as_object()?;
    if let Some(v) = projects.get(root.to_string_lossy().as_ref()) {
        return Some(v);
    }
    projects
        .iter()
        .find_map(|(k, v)| (std::fs::canonicalize(k).ok()? == root).then_some(v))
}

/// Write `contents` to `path` atomically: stream to a temp sibling on the same
/// filesystem, flush it to disk, then rename over the target. `ready` runs just
/// before the rename, and an error from it leaves the target alone. A crash or
/// `ENOSPC` mid-write leaves either the old file or the new one intact — never
/// the truncated half-write a plain `fs::write` would produce on the central
/// `~/.claude.json`.
fn write_atomic(path: &Path, contents: &str, ready: impl FnOnce() -> Result<()>) -> Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("claude.json");
    // Close the handle (end of scope) before renaming.
    let tmp = {
        let (tmp, mut f) = create_temp_sibling(dir, name)?;
        // The rename publishes the temp's permissions as the target's, and
        // `OpenOptions` applies the umask. Mirror the target's current mode,
        // owner-only for new files, before any content is written.
        let write_result = (|| -> Result<()> {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = match std::fs::metadata(path) {
                    Ok(m) => m.permissions().mode() & 0o7777,
                    Err(_) => 0o600,
                };
                f.set_permissions(std::fs::Permissions::from_mode(mode))
                    .with_context(|| format!("set mode on temp {}", tmp.display()))?;
            }
            f.write_all(contents.as_bytes())
                .with_context(|| format!("write temp {}", tmp.display()))?;
            f.sync_all()
                .with_context(|| format!("sync temp {}", tmp.display()))?;
            Ok(())
        })();
        if let Err(e) = write_result {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        tmp
    };
    if let Err(e) = ready() {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(anyhow!(
            "rename {} -> {}: {e}",
            tmp.display(),
            path.display()
        ));
    }
    // The rename is durable only once the directory entry is synced; until
    // then a crash can roll back to the old file. Best-effort — not every
    // filesystem supports fsync on a directory handle.
    #[cfg(unix)]
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

fn create_temp_sibling(dir: &Path, name: &str) -> Result<(PathBuf, std::fs::File)> {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    for attempt in 0..100 {
        let tmp = dir.join(format!(
            ".{name}.tmp-{}-{nonce}-{attempt}",
            std::process::id()
        ));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        // Start owner-only even when the target intentionally has a broader mode;
        // we widen to the target's exact mode before writing content.
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&tmp) {
            Ok(file) => return Ok((tmp, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(anyhow!("create temp {}: {e}", tmp.display())),
        }
    }
    Err(anyhow!(
        "create temp in {}: exhausted collision retries",
        dir.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn project_entry_matches_an_exact_key() {
        let data = json!({ "projects": { "/x/y": { "k": 1 } } });
        assert!(project_entry(&data, Path::new("/x/y")).is_some());
        assert!(project_entry(&data, Path::new("/x/z")).is_none());
    }

    #[test]
    fn project_entry_falls_back_to_canonical_comparison() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        std::fs::create_dir(&a).unwrap();
        let root = a.canonicalize().unwrap();
        // A key recorded in non-canonical form (here via a `.` component) must
        // still resolve to the same entry.
        let noncanon = dir.path().join(".").join("a");
        let mut projects = Map::new();
        projects.insert(noncanon.to_string_lossy().into_owned(), json!({ "k": 1 }));
        let mut top = Map::new();
        top.insert("projects".into(), Value::Object(projects));
        let data = Value::Object(top);
        assert!(project_entry(&data, &root).is_some());
    }

    #[test]
    fn write_atomic_replaces_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.json");
        std::fs::write(&path, "old").unwrap();
        write_atomic(&path, "new", || Ok(())).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
    }

    #[test]
    fn write_atomic_removes_temp_file_after_success() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.json");
        write_atomic(&path, "{}", || Ok(())).unwrap();

        let temps = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".c.json.tmp-")
            })
            .count();
        assert_eq!(
            temps, 0,
            "successful atomic write should publish or clean temp"
        );
    }

    fn file_names(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    #[test]
    fn save_replaces_an_unchanged_file_and_keeps_its_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.json");
        let before = r#"{"projects":{"/dead":{}}}"#;
        std::fs::write(&path, before).unwrap();
        let mut config = ClaudeJson::load(&path).unwrap();
        config.projects_mut().unwrap().clear();

        let (backup, written) = config.save(&path).unwrap();

        let after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(after, render(&json!({ "projects": {} })).unwrap());
        assert_eq!(written, after.len());
        assert_eq!(std::fs::read_to_string(backup).unwrap(), before);
        assert_eq!(file_names(dir.path()).len(), 2);
    }

    #[test]
    fn save_leaves_a_file_that_changed_since_it_was_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.json");
        std::fs::write(&path, r#"{"projects":{"/dead":{}}}"#).unwrap();
        let mut config = ClaudeJson::load(&path).unwrap();
        config.projects_mut().unwrap().clear();
        let newer = r#"{"projects":{"/dead":{}},"saved":"by a session"}"#;
        std::fs::write(&path, newer).unwrap();

        let error = config.save(&path).unwrap_err().to_string();

        assert!(error.contains("changed after midden read it"), "{error}");
        assert!(error.contains("did not write it"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), newer);
        assert_eq!(file_names(dir.path()), ["c.json"], "no backup or temp");
    }

    #[test]
    fn the_last_check_runs_against_a_complete_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.json");
        std::fs::write(&path, "old").unwrap();

        let error = write_atomic(&path, "new", || {
            // Only the rename is left, so the check is as late as it can be.
            let staged = file_names(dir.path())
                .into_iter()
                .find(|name| name.starts_with(".c.json.tmp-"))
                .unwrap();
            assert_eq!(
                std::fs::read_to_string(dir.path().join(staged)).unwrap(),
                "new"
            );
            bail!("changed")
        })
        .unwrap_err();

        assert_eq!(error.to_string(), "changed");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
        assert_eq!(file_names(dir.path()), ["c.json"]);
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    #[cfg(unix)]
    fn chmod(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_preserves_a_restrictive_target_mode() {
        // Regression: File::create + umask used to broaden a 0600 target to
        // 0644 on every rewrite.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.json");
        std::fs::write(&path, "{}").unwrap();
        chmod(&path, 0o600);
        write_atomic(&path, "{\"k\":1}", || Ok(())).unwrap();
        assert_eq!(mode(&path), 0o600, "0600 target must stay 0600");
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_preserves_a_broad_target_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.json");
        std::fs::write(&path, "{}").unwrap();
        chmod(&path, 0o644);
        write_atomic(&path, "{\"k\":1}", || Ok(())).unwrap();
        assert_eq!(mode(&path), 0o644, "deliberate modes are kept, not clamped");
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_creates_missing_targets_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new.json");
        write_atomic(&path, "{}", || Ok(())).unwrap();
        assert_eq!(mode(&path), 0o600, "this file class holds credentials");
    }
}
