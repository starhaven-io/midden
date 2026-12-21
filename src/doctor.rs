use anyhow::{Context, Result, bail};
use colored::Colorize;
use globset::GlobBuilder;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, SystemTime};
use walkdir::WalkDir;

use crate::claude_json::{self, ClaudeJson};
use crate::git;
use crate::orphans;
use crate::output;
use crate::paths::{
    Env, LOCAL_SETTINGS, ProjectPaths, managed_mcp_path, managed_settings_files, serialize_path,
};
use crate::process::{self, ClaudeActivity};
use crate::safe_io;
use crate::secrets;
use crate::show::Scope;
use crate::terminal;
use crate::transcripts;

const WORKTREE_STALE_AFTER: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const CLAUDE_JSON_BLOAT_THRESHOLD_KIB: usize = 512;
const TRANSCRIPT_STORAGE_BLOAT_THRESHOLD_BYTES: u64 = 64 * 1024 * 1024;
const CREDENTIAL_TARGETS: &[(&str, &str)] = &[
    (".env", ".env"),
    (".env variants", ".env.local"),
    ("secrets/**", "secrets/credential"),
];

pub struct Options {
    pub path: PathBuf,
    pub fix: bool,
    pub force: bool,
    pub show_secrets: bool,
    pub json: bool,
}

#[derive(Debug, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Info,
    Warn,
    Error,
}

#[derive(Debug, Serialize)]
pub struct Location {
    #[serde(serialize_with = "serialize_path")]
    pub file: PathBuf,
    /// Dotted JSON path inside `file`, when applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_path: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Finding {
    pub id: &'static str,
    pub severity: Severity,
    pub location: Location,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggested_fix: Option<String>,
    pub auto_fixable: bool,
}

pub fn run(env: &Env, opts: Options) -> Result<ExitCode> {
    // A typo'd path silently no-ops every project check and reports "clean" —
    // bad input is the exit-2 lane, not a passing bill of health.
    let root = opts
        .path
        .canonicalize()
        .with_context(|| format!("target directory not found: {}", opts.path.display()))?;
    if !root.is_dir() {
        bail!("target is not a directory: {}", root.display());
    }
    let project = ProjectPaths::new(root);
    let mut findings = Vec::new();

    // Share one state snapshot across checks; parse errors abort with exit 2.
    let claude_json = match std::fs::metadata(&env.claude_json) {
        Ok(_) => Some(ClaudeJson::load(&env.claude_json)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(error).with_context(|| format!("inspect {}", env.claude_json.display()));
        }
    };

    check_orphaned_projects(env, claude_json.as_ref(), &mut findings);
    check_claude_json_size(env, claude_json.as_ref(), &mut findings);
    check_transcript_storage(env, &mut findings);
    check_stale_worktrees(&project, &mut findings)?;
    check_secrets_in_committed_settings(&project, &mut findings, opts.show_secrets)?;
    check_local_settings_in_git(&project, &mut findings);
    check_credential_deny_rules(&project, env, &mut findings)?;
    check_dead_skill_command_agent_refs(&project, env, &mut findings)?;
    check_disabled_mcp_servers(&project, env, claude_json.as_ref(), &mut findings)?;
    check_mcpjson_approvals(&project, env, claude_json.as_ref(), &mut findings);

    // Sort by severity, then id, then location so output is stable regardless
    // of filesystem read order.
    findings.sort_by(|a, b| {
        severity_rank(a.severity)
            .cmp(&severity_rank(b.severity))
            .then(a.id.cmp(b.id))
            .then(a.location.file.cmp(&b.location.file))
            .then(a.location.key_path.cmp(&b.location.key_path))
    });

    if !opts.json {
        emit_human(&findings, opts.show_secrets);
    }

    // Apply before emitting JSON so `fix_applied` reflects whether a mutation
    // actually happened — not merely that --fix was passed. In human mode
    // apply_fixes prints its own progress after the findings, so order is kept.
    let fix_applied = if opts.fix {
        apply_fixes(env, &findings, &opts)?
    } else {
        false
    };

    if opts.json {
        emit_json(&findings, fix_applied, opts.show_secrets);
    }

    let exit = if findings.iter().any(|f| f.severity == Severity::Error) {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    };
    Ok(exit)
}

fn severity_rank(s: Severity) -> u8 {
    match s {
        Severity::Error => 0,
        Severity::Warn => 1,
        Severity::Info => 2,
    }
}

fn emit_human(findings: &[Finding], show_secrets: bool) {
    if findings.is_empty() {
        println!("{} no findings", "clean.".green().bold());
        return;
    }

    for f in findings {
        let tag = match f.severity {
            Severity::Error => "error".red().bold(),
            Severity::Warn => "warn".yellow().bold(),
            Severity::Info => "info".cyan().bold(),
        };
        let auto = if f.auto_fixable {
            " (auto-fixable)".dimmed().to_string()
        } else {
            String::new()
        };
        println!(
            "{tag} [{}] {}{auto}",
            f.id,
            display_text(&f.message, show_secrets)
        );
        let loc = match &f.location.key_path {
            Some(k) => format!(
                "  at {}:{}",
                display_path(&f.location.file, show_secrets),
                display_text(k, show_secrets)
            ),
            None => format!("  at {}", display_path(&f.location.file, show_secrets)),
        };
        println!("{}", loc.dimmed());
        if let Some(fix) = &f.suggested_fix {
            println!("  {} {}", "fix:".green(), display_text(fix, show_secrets));
        }
        println!();
    }

    let errs = findings
        .iter()
        .filter(|f| f.severity == Severity::Error)
        .count();
    let warns = findings
        .iter()
        .filter(|f| f.severity == Severity::Warn)
        .count();
    let infos = findings
        .iter()
        .filter(|f| f.severity == Severity::Info)
        .count();
    let fixable = findings.iter().filter(|f| f.auto_fixable).count();
    println!(
        "{} error, {} warn, {} info — {} auto-fixable",
        errs, warns, infos, fixable
    );
}

fn emit_json(findings: &[Finding], fix: bool, show_secrets: bool) {
    let mut v = json!({
        "findings": findings,
        "fix_applied": fix,
    });
    if !show_secrets {
        secrets::mask_sensitive_values(&mut v);
    }
    println!("{}", serde_json::to_string_pretty(&v).expect("serialize"));
}

fn display_text(value: &str, show_secrets: bool) -> String {
    let value = if show_secrets {
        value.to_string()
    } else {
        secrets::mask_free_text(value)
    };
    terminal::escape(&value)
}

fn display_path(path: &Path, show_secrets: bool) -> String {
    display_text(&path.display().to_string(), show_secrets)
}

/// Apply the auto-fixable findings. Returns whether the config was actually
/// mutated (false when nothing is auto-fixable or the targets no longer exist).
fn apply_fixes(env: &Env, findings: &[Finding], opts: &Options) -> Result<bool> {
    apply_fixes_with(env, findings, opts, process::claude_activity)
}

fn apply_fixes_with(
    env: &Env,
    findings: &[Finding],
    opts: &Options,
    scan: impl FnOnce() -> ClaudeActivity,
) -> Result<bool> {
    let auto: Vec<&Finding> = findings.iter().filter(|f| f.auto_fixable).collect();
    if auto.is_empty() {
        if !opts.json {
            println!("nothing auto-fixable.");
        }
        return Ok(false);
    }
    process::ensure_claude_not_running(
        opts.force,
        scan,
        &format!(
            "Claude Code rewrites {} live and may overwrite our changes",
            env.claude_json.display()
        ),
    )?;

    let prune_targets: HashSet<&str> = auto
        .iter()
        .filter(|f| f.id == "orphaned-project")
        .filter_map(|f| {
            f.location
                .key_path
                .as_deref()
                .and_then(|k| k.strip_prefix("projects."))
        })
        .collect();
    if prune_targets.is_empty() {
        return Ok(false);
    }

    let mut config = ClaudeJson::load(&env.claude_json)?;
    let total = config.projects().map(|p| p.len()).unwrap_or(0);
    // Re-verify against the just-loaded state, exactly as prune's apply path
    // does: a directory recreated since the scan must survive the fix.
    let still_orphaned: HashSet<String> = match config.projects() {
        Some(projects) => orphans::find(projects, false)
            .into_iter()
            .map(|o| o.path)
            .collect(),
        None => return Ok(false),
    };
    let targets: HashSet<&str> = prune_targets
        .into_iter()
        .filter(|k| still_orphaned.contains(*k))
        .collect();
    if targets.is_empty() {
        return Ok(false);
    }
    let unmounted = config
        .projects()
        .map(|projects| orphans::on_unmounted_volumes(projects, false).len())
        .unwrap_or(0);
    orphans::ensure_not_wrong_host(opts.force, targets.len(), unmounted, total)?;
    let Some(map) = config.projects_mut() else {
        return Ok(false);
    };
    let before = map.len();
    map.retain(|k, _| !targets.contains(k.as_str()));
    let removed = before - map.len();
    if removed == 0 {
        return Ok(false);
    }
    let (backup_path, _) = config.save(&env.claude_json)?;
    if !opts.json {
        println!("pruned {removed} orphaned project entries.");
        println!(
            "backed up to {}",
            display_path(&backup_path, opts.show_secrets)
        );
    }
    Ok(true)
}

// -- checks ------------------------------------------------------------------

fn check_orphaned_projects(env: &Env, config: Option<&ClaudeJson>, out: &mut Vec<Finding>) {
    let Some(config) = config else {
        return;
    };
    let Some(projects) = config.projects() else {
        return;
    };
    for o in orphans::find(projects, false) {
        out.push(Finding {
            id: "orphaned-project",
            severity: Severity::Warn,
            location: Location {
                file: env.claude_json.clone(),
                key_path: Some(format!("projects.{}", o.path)),
            },
            message: if o.is_worktree {
                format!("worktree directory no longer exists: {}", o.path)
            } else {
                format!("project directory no longer exists: {}", o.path)
            },
            suggested_fix: Some("remove this entry with `midden prune --apply`".into()),
            auto_fixable: true,
        });
    }
}

fn check_claude_json_size(env: &Env, config: Option<&ClaudeJson>, out: &mut Vec<Finding>) {
    let Some(config) = config else {
        return;
    };
    // `raw` is the file's text as read, so its byte length is the on-disk size.
    let kb = config.raw.len() / 1024;
    if kb < CLAUDE_JSON_BLOAT_THRESHOLD_KIB {
        return;
    }
    // Point at the actual culprits. prune only reclaims orphaned `projects`
    // entries; the bulk is usually regenerable `cached*` blobs and per-project
    // metrics Claude Code rewrites — neither is safe to hand-prune.
    let breakdown = match largest_top_level_keys(&config.data, 3) {
        keys if keys.is_empty() => String::new(),
        keys => {
            let parts: Vec<String> = keys
                .iter()
                .map(|(k, bytes)| format!("{k} ({})", output::kb(*bytes)))
                .collect();
            format!("; biggest: {}", parts.join(", "))
        }
    };
    out.push(Finding {
        id: "claude-json-bloat",
        severity: Severity::Info,
        location: Location {
            file: env.claude_json.clone(),
            key_path: None,
        },
        message: format!("{} is {} KiB{}", env.claude_json.display(), kb, breakdown),
        suggested_fix: Some(
            "`midden prune --apply` reclaims orphaned project entries; the rest is \
             cache and metrics Claude Code rewrites, not safe to hand-prune"
                .into(),
        ),
        auto_fixable: false,
    });
}

fn check_transcript_storage(env: &Env, out: &mut Vec<Finding>) {
    let report = match transcripts::discover(&env.claude_home, false) {
        Ok(report) => report,
        Err(e) => {
            let projects_dir = env.claude_home.join("projects");
            push_inaccessible(
                out,
                projects_dir.clone(),
                format!(
                    "could not inspect transcript project dirs under {}: {e}",
                    projects_dir.display()
                ),
            );
            return;
        }
    };

    for dir in report.dirs.iter().filter(|d| d.is_dead()) {
        out.push(Finding {
            id: "orphaned-transcript",
            severity: Severity::Warn,
            location: Location {
                file: dir.path.clone(),
                key_path: None,
            },
            message: format!(
                "transcript directory points at missing project: {} (reclaim ~{})",
                dir.derived_cwd.as_deref().unwrap_or("<unknown>"),
                output::human_bytes(dir.bytes),
            ),
            suggested_fix: Some(
                "remove orphaned transcript artifacts with `midden prune --transcripts --apply`"
                    .into(),
            ),
            auto_fixable: false,
        });
    }

    let kept_bytes = report.kept_storage_bytes();
    if kept_bytes < TRANSCRIPT_STORAGE_BLOAT_THRESHOLD_BYTES {
        return;
    }

    let largest = report
        .top_kept_by_storage(3)
        .into_iter()
        .map(|dir| {
            format!(
                "{} ({})",
                dir.derived_cwd.as_deref().unwrap_or_else(|| {
                    dir.path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("<unknown>")
                }),
                output::human_bytes(dir.storage_bytes)
            )
        })
        .collect::<Vec<_>>();
    let suffix = if largest.is_empty() {
        String::new()
    } else {
        format!("; largest: {}", largest.join(", "))
    };

    out.push(Finding {
        id: "claude-transcript-storage",
        severity: Severity::Info,
        location: Location {
            file: report.projects_dir.clone(),
            key_path: None,
        },
        message: format!(
            "kept transcript history uses ~{} across {} dirs{}",
            output::human_bytes(kept_bytes),
            report.kept_count(),
            suffix,
        ),
        suggested_fix: Some(
            "`midden prune --transcripts` shows dead transcript artifacts and the largest kept dirs"
                .into(),
        ),
        auto_fixable: false,
    });
}

/// The `n` largest top-level keys by compact-serialized byte size, so the bloat
/// finding can name what is actually big. Empty if `data` is not a JSON object.
fn largest_top_level_keys(data: &Value, n: usize) -> Vec<(String, usize)> {
    let Value::Object(map) = data else {
        return Vec::new();
    };
    let mut sizes: Vec<(String, usize)> = map
        .iter()
        .map(|(k, v)| (k.clone(), serde_json::to_string(v).map_or(0, |s| s.len())))
        .collect();
    sizes.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    sizes.truncate(n);
    sizes
}

fn check_stale_worktrees(project: &ProjectPaths, out: &mut Vec<Finding>) -> Result<()> {
    let dir = project.worktrees_dir();
    let now = SystemTime::now();
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            push_inaccessible(out, dir, format!("could not read worktrees directory: {e}"));
            return Ok(());
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                push_inaccessible(
                    out,
                    dir.clone(),
                    format!("could not inspect an entry in {}: {e}", dir.display()),
                );
                continue;
            }
        };
        let path = entry.path();
        if !audit_metadata(&path, out).is_some_and(|metadata| metadata.is_dir()) {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !is_ephemeral_slug(name) {
            continue;
        }
        let meta = match entry.metadata() {
            Ok(meta) => meta,
            Err(e) => {
                push_inaccessible(
                    out,
                    path.clone(),
                    format!("could not stat worktree {}: {e}", path.display()),
                );
                continue;
            }
        };
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let age = now.duration_since(mtime).unwrap_or_default();
        if age < WORKTREE_STALE_AFTER {
            continue;
        }
        let days = age.as_secs() / 86_400;
        out.push(Finding {
            id: "stale-worktree",
            severity: Severity::Info,
            location: Location {
                file: path.clone(),
                key_path: None,
            },
            message: format!("worktree {name} has been idle for {days} days"),
            suggested_fix: Some(format!(
                "inspect {} for uncommitted work before removing this directory",
                path.display()
            )),
            auto_fixable: false,
        });
    }
    Ok(())
}

fn push_inaccessible(out: &mut Vec<Finding>, file: PathBuf, message: String) {
    out.push(Finding {
        id: "config-path-inaccessible",
        severity: Severity::Warn,
        location: Location {
            file,
            key_path: None,
        },
        message,
        suggested_fix: Some("check the path permissions or remove the stale entry".into()),
        auto_fixable: false,
    });
}

fn is_ephemeral_slug(s: &str) -> bool {
    // adjective-scientist pattern: two lowercase tokens separated by a single
    // hyphen, each at least 3 chars. Deliberately conservative.
    let mut parts = s.split('-');
    let (Some(a), Some(b), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    a.len() >= 3
        && b.len() >= 3
        && a.chars().all(|c| c.is_ascii_lowercase())
        && b.chars().all(|c| c.is_ascii_lowercase())
}

fn check_secrets_in_committed_settings(
    project: &ProjectPaths,
    out: &mut Vec<Finding>,
    show_secrets: bool,
) -> Result<()> {
    scan_committed_secret_file(
        project,
        &project.settings(),
        "secret-in-committed-settings",
        |key_path| format!("move `{key_path}` to .claude/settings.local.json (gitignored)"),
        out,
        show_secrets,
    )?;
    // .mcp.json is committed by design, and MCP server definitions are exactly
    // where credentials land: env blocks, headers, tokens in args.
    scan_committed_secret_file(
        project,
        &project.mcp_json(),
        "secret-in-committed-mcp",
        |key_path| {
            format!(
                "replace `{key_path}` with a ${{VAR}} expansion, or define the server at \
                 local scope (`claude mcp add` without `--scope project`)"
            )
        },
        out,
        show_secrets,
    )?;
    Ok(())
}

/// Scan one committed JSON file for secret-looking values under
/// sensitive-named keys.
fn scan_committed_secret_file(
    project: &ProjectPaths,
    file: &Path,
    id: &'static str,
    suggested_fix: impl Fn(&str) -> String,
    out: &mut Vec<Finding>,
    show_secrets: bool,
) -> Result<()> {
    match file.try_exists() {
        Ok(true) => {}
        Ok(false) => return Ok(()),
        Err(e) => {
            push_inaccessible(
                out,
                file.to_path_buf(),
                format!("could not check whether {} exists: {e}", file.display()),
            );
            return Ok(());
        }
    }
    let rel = file.strip_prefix(&project.root).unwrap_or(file);
    let Some(exposure) = secret_exposure(&project.root, rel) else {
        return Ok(());
    };
    let name = file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let raw = match safe_io::read_to_string_lossy(file, safe_io::MAX_CONFIG_BYTES) {
        Ok(raw) => raw,
        Err(error) => {
            push_inaccessible(
                out,
                file.to_path_buf(),
                format!("could not read {}: {error}", file.display()),
            );
            return Ok(());
        }
    };
    let value: Value = match serde_json::from_str(&raw) {
        Ok(value) => value,
        Err(e) => {
            out.push(Finding {
                id: "malformed-json-config",
                severity: Severity::Warn,
                location: Location {
                    file: file.to_path_buf(),
                    key_path: None,
                },
                message: format!(
                    "{name} is not valid JSON; key-aware secret checks were skipped: {e}"
                ),
                suggested_fix: Some(
                    "fix the JSON syntax, then re-run `midden doctor` before trusting the file"
                        .into(),
                ),
                auto_fixable: false,
            });
            if secrets::value_looks_sensitive(&raw) {
                out.push(Finding {
                    id: exposure.malformed_id(),
                    severity: exposure.severity(),
                    location: Location {
                        file: file.to_path_buf(),
                        key_path: None,
                    },
                    message: format!(
                        "possible token-shaped secret in malformed {} {name}; inspect manually",
                        exposure.label()
                    ),
                    suggested_fix: Some(
                        "remove the credential, repair the JSON, and re-run `midden doctor`".into(),
                    ),
                    auto_fixable: false,
                });
            }
            return Ok(());
        }
    };

    let mut hits = Vec::new();
    walk_for_secrets(&value, "", &mut hits);
    for (key_path, raw_value) in hits {
        // A pure `${VAR}` reference resolves at load time and commits nothing
        // — it's the very fix we recommend, so don't flag it.
        if secrets::is_env_expansion(&raw_value) {
            continue;
        }
        let displayed = if show_secrets {
            raw_value.clone()
        } else {
            secrets::masked_for_display(&raw_value)
        };
        out.push(Finding {
            id: exposure.finding_id(id),
            severity: exposure.severity(),
            location: Location {
                file: file.to_path_buf(),
                key_path: Some(key_path.clone()),
            },
            message: format!(
                "possible secret in {} {name}: {key_path} = {displayed}",
                exposure.label()
            ),
            suggested_fix: Some(suggested_fix(&key_path)),
            auto_fixable: false,
        });
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum SecretExposure {
    Committed,
    Unignored,
    Unknown,
}

impl SecretExposure {
    fn severity(self) -> Severity {
        match self {
            Self::Committed => Severity::Error,
            Self::Unignored | Self::Unknown => Severity::Warn,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Committed => "committed",
            Self::Unignored => "untracked, non-ignored",
            Self::Unknown => "git-unverifiable",
        }
    }

    fn finding_id(self, committed_id: &'static str) -> &'static str {
        match (self, committed_id) {
            (Self::Committed, id) => id,
            (Self::Unignored, "secret-in-committed-settings") => "secret-in-unignored-settings",
            (Self::Unignored, _) => "secret-in-unignored-mcp",
            (Self::Unknown, "secret-in-committed-settings") => {
                "secret-exposure-unverifiable-settings"
            }
            (Self::Unknown, _) => "secret-exposure-unverifiable-mcp",
        }
    }

    fn malformed_id(self) -> &'static str {
        match self {
            Self::Committed => "secret-in-malformed-config",
            Self::Unignored => "secret-in-malformed-unignored-config",
            Self::Unknown => "secret-in-malformed-unverifiable-config",
        }
    }
}

fn secret_exposure(root: &Path, relative: &Path) -> Option<SecretExposure> {
    if git::is_ignored(root, relative) == Some(true) {
        return None;
    }
    match git::is_tracked(root, relative) {
        Some(true) => Some(SecretExposure::Committed),
        Some(false) => Some(SecretExposure::Unignored),
        None => Some(SecretExposure::Unknown),
    }
}

fn walk_for_secrets(value: &Value, path: &str, out: &mut Vec<(String, String)>) {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                let new_path = if path.is_empty() {
                    k.clone()
                } else {
                    format!("{path}.{k}")
                };
                if secrets::key_expects_secret_value(k) {
                    // Generic authentication/session objects still recurse
                    // normally; the narrower predicate here means this key
                    // specifically names credential material, so every string
                    // in its value is suspect.
                    collect_secret_strings(v, &new_path, out);
                } else if secrets::key_holds_command(k)
                    && let Value::String(command) = v
                {
                    if secrets::command_looks_sensitive(command) {
                        out.push((new_path, command.clone()));
                    }
                } else {
                    walk_for_secrets(v, &new_path, out);
                }
            }
        }
        Value::Array(arr) => {
            let mut paired = HashSet::new();
            for (index, pair) in arr.windows(2).enumerate() {
                let Some(argument) = pair[0].as_str() else {
                    continue;
                };
                let Some(raw_value) = pair[1].as_str() else {
                    continue;
                };
                if secrets::argument_expects_secret(argument)
                    && !secrets::is_env_expansion(raw_value)
                {
                    out.push((
                        format!("{path}[{}] (value for {argument})", index + 1),
                        raw_value.to_string(),
                    ));
                    paired.insert(index + 1);
                }
            }
            for (i, v) in arr.iter().enumerate() {
                if !paired.contains(&i) {
                    walk_for_secrets(v, &format!("{path}[{i}]"), out);
                }
            }
        }
        // Content-shaped detection: a token under an innocent key — an `args`
        // array, env.DATABASE_URL — is still a committed secret.
        Value::String(s) if secrets::value_looks_sensitive(s) => {
            out.push((path.to_string(), s.clone()));
        }
        _ => {}
    }
}

/// Collect every non-empty string under an already-sensitive key, descending
/// through nested objects and arrays so a secret stored as `apiKeys: ["sk-…"]`
/// is caught, not just one stored as a direct string value.
fn collect_secret_strings(value: &Value, path: &str, out: &mut Vec<(String, String)>) {
    match value {
        Value::String(s) if !s.is_empty() => out.push((path.to_string(), s.clone())),
        Value::Array(arr) => {
            for (i, v) in arr.iter().enumerate() {
                collect_secret_strings(v, &format!("{path}[{i}]"), out);
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                collect_secret_strings(v, &format!("{path}.{k}"), out);
            }
        }
        _ => {}
    }
}

/// `settings.local.json` is the machine-local override file — Claude Code, and
/// our own secret-in-committed-settings fix, steer credentials into it on the
/// assumption it stays out of git. Flag it when git tracks it (already exposed)
/// or merely fails to ignore it (one `git add` away from exposure).
fn check_local_settings_in_git(project: &ProjectPaths, out: &mut Vec<Finding>) {
    for root in project.local_settings_roots() {
        check_local_settings_file(root, out);
    }
}

fn check_local_settings_file(root: &Path, out: &mut Vec<Finding>) {
    let local = root.join(LOCAL_SETTINGS);
    if !local.is_file() {
        return;
    }
    let rel = Path::new(LOCAL_SETTINGS);
    if git::is_tracked(root, rel) == Some(true) {
        out.push(Finding {
            id: "local-settings-tracked",
            severity: Severity::Warn,
            location: Location {
                file: local.clone(),
                key_path: None,
            },
            message: "settings.local.json is tracked by git — it is meant to stay machine-local \
                      and often holds secrets"
                .into(),
            suggested_fix: Some(
                "from the directory containing this .claude folder, run `git rm --cached .claude/settings.local.json` and add the file to .gitignore".into(),
            ),
            auto_fixable: false,
        });
    } else if git::is_ignored(root, rel) == Some(false) {
        out.push(Finding {
            id: "local-settings-not-ignored",
            severity: Severity::Warn,
            location: Location {
                file: local,
                key_path: None,
            },
            message: "settings.local.json is not gitignored — `git add` would commit your \
                      machine-local overrides"
                .into(),
            suggested_fix: Some("add `.claude/settings.local.json` to .gitignore".into()),
            auto_fixable: false,
        });
    }
}

fn check_credential_deny_rules(
    project: &ProjectPaths,
    env: &Env,
    out: &mut Vec<Finding>,
) -> Result<()> {
    let merged_deny = merged_deny_rules(project, env, out);
    let home = std::env::home_dir();
    let mut missing = Vec::new();
    for (label, representative) in CREDENTIAL_TARGETS {
        if !merged_deny
            .iter()
            .any(|rule| read_deny_covers(rule, &project.root, home.as_deref(), representative))
        {
            missing.push(*label);
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    // Cite an existing settings file where the rule could be added. Deny
    // arrays concat across scopes, so a user-scope rule covers every project.
    // Prefer user → project → local → user-as-fallback (suggest creating it).
    let (location_file, suggested_fix) = recommend_deny_location(project, env);
    out.push(Finding {
        id: "missing-credential-deny",
        severity: Severity::Warn,
        location: Location {
            file: location_file,
            key_path: Some("permissions.deny".into()),
        },
        message: format!(
            "no deny rule covers {} — Claude could read credentials here",
            missing.join(", ")
        ),
        suggested_fix: Some(suggested_fix),
        auto_fixable: false,
    });
    Ok(())
}

struct DenyRule {
    scope: Scope,
    file: PathBuf,
    rule: String,
}

impl DenyRule {
    /// Claude Code anchors a `/path` rule at a directory tied to the settings
    /// source: the Claude config directory for user settings, the working
    /// directory for project, local and managed settings. The permissions
    /// documentation omits the managed case; it follows Claude Code's own
    /// resolution of the `policySettings` source.
    fn settings_anchor(&self, root: &Path) -> Option<PathBuf> {
        match self.scope {
            Scope::User => self.file.parent().map(Path::to_path_buf),
            Scope::Project | Scope::Local | Scope::Managed => Some(root.to_path_buf()),
        }
    }
}

/// Whether a deny rule, anchored the way Claude Code anchors it for the
/// settings file that contributed it, blocks reading `representative` under
/// the canonical project `root`.
fn read_deny_covers(
    rule: &DenyRule,
    root: &Path,
    home: Option<&Path>,
    representative: &str,
) -> bool {
    let Some(pattern) = rule
        .rule
        .strip_prefix("Read(")
        .and_then(|value| value.strip_suffix(')'))
    else {
        return false;
    };
    let (anchor, pattern) = if let Some(absolute) = pattern.strip_prefix("//") {
        (Some(PathBuf::from("/")), absolute)
    } else if let Some(from_home) = pattern.strip_prefix("~/") {
        (home.map(Path::to_path_buf), from_home)
    } else if let Some(from_source) = pattern.strip_prefix('/') {
        (rule.settings_anchor(root), from_source)
    } else {
        (
            Some(root.to_path_buf()),
            pattern.strip_prefix("./").unwrap_or(pattern),
        )
    };
    let Some(anchor) = anchor else {
        return false;
    };
    let target = root.join(representative);
    // `root` is canonical, so an anchor reached through a symlink (a macOS
    // home under /var, say) has to be compared in its resolved form too.
    let resolved = anchor.canonicalize().ok();
    std::iter::once(&anchor)
        .chain(resolved.as_ref())
        .filter_map(|anchor| anchor.to_str())
        .any(|anchor| {
            // `globset::escape` leaves a backslash alone, and an unescaped one
            // would swallow the path separator that follows it.
            let anchor = globset::escape(anchor.trim_end_matches('/')).replace('\\', r"\\");
            // Claude Code matches gitignore-style: `*` and `?` stay inside one
            // path segment and only `**` crosses directories.
            GlobBuilder::new(&format!("{anchor}/{pattern}"))
                .literal_separator(true)
                .build()
                .is_ok_and(|glob| glob.compile_matcher().is_match(&target))
        })
}

fn recommend_deny_location(project: &ProjectPaths, env: &Env) -> (PathBuf, String) {
    let user = env.user_settings();
    let proj = project.settings();
    let example =
        r#"add e.g. "Read(./.env)", "Read(./.env.*)", "Read(./secrets/**)" to permissions.deny"#;
    if user.is_file() {
        (
            user.clone(),
            format!("{example} in {} to cover every project", user.display()),
        )
    } else if proj.is_file() {
        (proj.clone(), format!("{example} in {}", proj.display()))
    } else if let Some(local) = project.local_settings().rev().find(|path| path.is_file()) {
        (local.clone(), format!("{example} in {}", local.display()))
    } else {
        (
            user.clone(),
            format!(
                "{example} (create {} to apply across all projects)",
                user.display()
            ),
        )
    }
}

fn merged_deny_rules(
    project: &ProjectPaths,
    env: &Env,
    findings: &mut Vec<Finding>,
) -> Vec<DenyRule> {
    let mut out = Vec::new();
    // Managed scope can carry the org-wide deny rules; ignoring it produced
    // false missing-credential-deny findings on MDM-managed machines.
    let mut paths = vec![
        (Scope::User, env.user_settings()),
        (Scope::Project, project.settings()),
    ];
    paths.extend(project.local_settings().map(|path| (Scope::Local, path)));
    let managed = managed_settings_files();
    for (path, error) in managed.errors {
        push_inaccessible(
            findings,
            path,
            format!("could not inspect managed settings: {error}"),
        );
    }
    paths.extend(managed.paths.into_iter().map(|path| (Scope::Managed, path)));
    for (scope, path) in paths {
        if let Some(v) = read_optional_json_for_audit(&path, findings)
            && let Some(deny) = v.pointer("/permissions/deny").and_then(Value::as_array)
        {
            for d in deny {
                if let Value::String(s) = d {
                    out.push(DenyRule {
                        scope,
                        file: path.clone(),
                        rule: s.clone(),
                    });
                }
            }
        }
    }
    out
}

fn audit_metadata(path: &Path, findings: &mut Vec<Finding>) -> Option<std::fs::Metadata> {
    match std::fs::metadata(path) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            push_inaccessible(findings, path.to_path_buf(), error.to_string());
            None
        }
    }
}

fn check_dead_skill_command_agent_refs(
    project: &ProjectPaths,
    env: &Env,
    out: &mut Vec<Finding>,
) -> Result<()> {
    // Skills are directories with SKILL.md. Flag a skill dir missing SKILL.md.
    for (label, dir) in [
        ("user skill", env.user_skills_dir()),
        ("project skill", project.skills_dir()),
    ] {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                push_inaccessible(out, dir.clone(), format!("could not read {label} dir: {e}"));
                continue;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    push_inaccessible(
                        out,
                        dir.clone(),
                        format!("could not inspect an entry in {}: {e}", dir.display()),
                    );
                    continue;
                }
            };
            let path = entry.path();
            if !audit_metadata(&path, out).is_some_and(|metadata| metadata.is_dir()) {
                continue;
            }
            let required = path.join("SKILL.md");
            let missing = match std::fs::metadata(&required) {
                Ok(metadata) => !metadata.is_file(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
                Err(error) => {
                    push_inaccessible(out, required, error.to_string());
                    continue;
                }
            };
            if missing {
                out.push(Finding {
                    id: "skill-missing-skill-md",
                    severity: Severity::Warn,
                    location: Location {
                        file: path.clone(),
                        key_path: None,
                    },
                    message: format!(
                        "{label} {:?} is missing SKILL.md",
                        path.file_name().unwrap_or_default()
                    ),
                    suggested_fix: Some(
                        "add a SKILL.md with frontmatter, or remove the directory".into(),
                    ),
                    auto_fixable: false,
                });
            }
        }
    }

    // Commands and agents are bare markdown files. Flag empty files, and flag
    // subagents missing the YAML frontmatter their loader requires. Slash
    // commands work without frontmatter, so only agents are checked for it.
    for (label, dir, requires_frontmatter) in [
        ("user command", env.user_commands_dir(), false),
        ("project command", project.commands_dir(), false),
        ("user agent", env.user_agents_dir(), true),
        ("project agent", project.agents_dir(), true),
    ] {
        let Some(metadata) = audit_metadata(&dir, out) else {
            continue;
        };
        if !metadata.is_dir() {
            push_inaccessible(out, dir, "expected a directory".into());
            continue;
        }
        for entry in WalkDir::new(&dir).max_depth(3) {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    push_inaccessible(
                        out,
                        error.path().unwrap_or(&dir).to_path_buf(),
                        output::walk_error(&error),
                    );
                    continue;
                }
            };
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("md")
                || !audit_metadata(path, out).is_some_and(|metadata| metadata.is_file())
            {
                continue;
            }
            let text = match safe_io::read_to_string(path, safe_io::MAX_INSTRUCTION_BYTES) {
                Ok(text) => text,
                Err(e) => {
                    push_inaccessible(
                        out,
                        path.to_path_buf(),
                        format!("could not read {label} file {}: {e}", path.display()),
                    );
                    continue;
                }
            };
            if text.is_empty() {
                out.push(Finding {
                    id: "empty-config-file",
                    severity: Severity::Warn,
                    location: Location {
                        file: path.to_path_buf(),
                        key_path: None,
                    },
                    message: format!("{label} file is empty: {}", path.display()),
                    suggested_fix: Some("remove the file or add content".into()),
                    auto_fixable: false,
                });
            } else if requires_frontmatter && !has_frontmatter(&text) {
                out.push(Finding {
                    id: "missing-frontmatter",
                    severity: Severity::Warn,
                    location: Location {
                        file: path.to_path_buf(),
                        key_path: None,
                    },
                    message: format!("{label} file is missing frontmatter: {}", path.display()),
                    suggested_fix: Some(
                        "add YAML frontmatter delimited by `---` (subagents need at least \
                         name and description), or remove the file"
                            .into(),
                    ),
                    auto_fixable: false,
                });
            }
        }
    }
    Ok(())
}

// Subagent files require leading YAML frontmatter (`---` … `---`); a missing
// block means the loader can't read the agent's name/description. Slash
// commands have no such requirement, so callers gate this on agent dirs.
fn has_frontmatter(text: &str) -> bool {
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return false;
    }
    lines.any(|line| line.trim() == "---")
}

fn check_disabled_mcp_servers(
    project: &ProjectPaths,
    env: &Env,
    config: Option<&ClaudeJson>,
    out: &mut Vec<Finding>,
) -> Result<()> {
    // User and local scope both live in the already-parsed ~/.claude.json:
    // top-level `mcpServers` is user scope; the per-project entry's is local
    // scope, where `claude mcp add` writes by default.
    if let Some(config) = config {
        scan_mcp_servers(&config.data, &env.claude_json, "", out);
        if let Some(entry) = claude_json::project_entry(&config.data, &project.root) {
            let prefix = format!("projects.{}.", project.root.display());
            scan_mcp_servers(entry, &env.claude_json, &prefix, out);
        }
    }
    // Project and managed scopes live in their own files.
    for path in std::iter::once(project.mcp_json()).chain(managed_mcp_path()) {
        let Some(v) = read_optional_json_for_audit(&path, out) else {
            continue;
        };
        scan_mcp_servers(&v, &path, "", out);
    }
    Ok(())
}

fn scan_mcp_servers(v: &Value, file: &Path, key_prefix: &str, out: &mut Vec<Finding>) {
    let Some(servers) = v.get("mcpServers").and_then(Value::as_object) else {
        return;
    };
    for (name, def) in servers {
        let cmd = def.get("command").and_then(Value::as_str).unwrap_or("");
        let url = def.get("url").and_then(Value::as_str).unwrap_or("");
        if cmd.is_empty() && url.is_empty() {
            out.push(Finding {
                id: "mcp-server-unreachable",
                severity: Severity::Warn,
                location: Location {
                    file: file.to_path_buf(),
                    key_path: Some(format!("{key_prefix}mcpServers.{name}")),
                },
                message: format!("MCP server `{name}` has no command or url — it will never start"),
                suggested_fix: Some(
                    "set `command` (stdio) or `url` (http/sse), or remove the entry".into(),
                ),
                auto_fixable: false,
            });
        }
        if is_plaintext_remote_url(url) {
            out.push(Finding {
                id: "mcp-server-plaintext-http",
                severity: Severity::Warn,
                location: Location {
                    file: file.to_path_buf(),
                    key_path: Some(format!("{key_prefix}mcpServers.{name}")),
                },
                message: format!(
                    "MCP server `{name}` uses a plaintext protocol for a non-local URL"
                ),
                suggested_fix: Some(
                    "use https/wss for remote MCP servers, or bind to localhost for local-only \
                     servers"
                        .into(),
                ),
                auto_fixable: false,
            });
        }
        if def.get("disabled").and_then(Value::as_bool) == Some(true) {
            out.push(Finding {
                id: "mcp-server-disabled",
                severity: Severity::Info,
                location: Location {
                    file: file.to_path_buf(),
                    key_path: Some(format!("{key_prefix}mcpServers.{name}")),
                },
                message: format!("MCP server `{name}` is defined but disabled"),
                suggested_fix: Some("remove the entry if you no longer need it".into()),
                auto_fixable: false,
            });
        }
    }
}

fn is_plaintext_remote_url(url: &str) -> bool {
    // The scheme is case-insensitive (RFC 3986), and ws:// is exactly as
    // plaintext as http:// — only their TLS variants are exempt.
    const PLAINTEXT_SCHEMES: [&str; 2] = ["http://", "ws://"];
    let Some(rest) = PLAINTEXT_SCHEMES.iter().find_map(|scheme| {
        url.get(..scheme.len())
            .filter(|prefix| prefix.eq_ignore_ascii_case(scheme))
            .map(|_| &url[scheme.len()..])
    }) else {
        return false;
    };
    let authority = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .rsplit('@')
        .next()
        .unwrap_or("");
    let host = authority
        .strip_prefix('[')
        .and_then(|s| s.split_once(']').map(|(host, _)| host))
        .or_else(|| authority.split_once(':').map(|(host, _)| host))
        .unwrap_or(authority);
    let host = host.to_ascii_lowercase();
    // localhost and *.localhost are loopback by RFC 6761; 0.0.0.0 and [::]
    // are bindable only on this machine.
    let local_ip = host
        .parse::<IpAddr>()
        .is_ok_and(|address| address.is_loopback() || address.is_unspecified());
    !(host == "localhost" || host.ends_with(".localhost") || local_ip)
}

/// `.mcp.json` servers are approved or rejected per project via the
/// `enabledMcpjsonServers` / `disabledMcpjsonServers` arrays in the project's
/// `~/.claude.json` entry — Claude Code's actual disable mechanism (a
/// `disabled: true` key on a definition, scanned above, is another
/// ecosystem's convention). Flag list entries naming servers that no longer
/// exist, and surface defined-but-disabled servers.
fn check_mcpjson_approvals(
    project: &ProjectPaths,
    env: &Env,
    config: Option<&ClaudeJson>,
    out: &mut Vec<Finding>,
) {
    let Some(config) = config else { return };
    let Some(entry) = claude_json::project_entry(&config.data, &project.root) else {
        return;
    };
    let mut defined: HashSet<String> = HashSet::new();
    if let Some(v) = read_optional_json_for_audit(&project.mcp_json(), out)
        && let Some(servers) = v.get("mcpServers").and_then(Value::as_object)
    {
        defined.extend(servers.keys().cloned());
    }
    for list in ["enabledMcpjsonServers", "disabledMcpjsonServers"] {
        let Some(names) = entry.get(list).and_then(Value::as_array) else {
            continue;
        };
        for name in names.iter().filter_map(Value::as_str) {
            let key_path = Some(format!("projects.{}.{list}", project.root.display()));
            if !defined.contains(name) {
                out.push(Finding {
                    id: "stale-mcp-approval",
                    severity: Severity::Info,
                    location: Location {
                        file: env.claude_json.clone(),
                        key_path,
                    },
                    message: format!("{list} lists `{name}`, but .mcp.json defines no such server"),
                    suggested_fix: Some(format!(
                        "remove `{name}` from {list}; the server it referred to is gone"
                    )),
                    auto_fixable: false,
                });
            } else if list == "disabledMcpjsonServers" {
                out.push(Finding {
                    id: "mcp-server-disabled",
                    severity: Severity::Info,
                    location: Location {
                        file: env.claude_json.clone(),
                        key_path,
                    },
                    message: format!(
                        "MCP server `{name}` (.mcp.json) is disabled for this project"
                    ),
                    suggested_fix: Some(format!(
                        "re-enable it, or remove `{name}` from .mcp.json if no longer needed"
                    )),
                    auto_fixable: false,
                });
            }
        }
    }
}

fn read_optional_json_for_audit(path: &Path, out: &mut Vec<Finding>) -> Option<Value> {
    let raw = match safe_io::read_to_string(path, safe_io::MAX_CONFIG_BYTES) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            if !out.iter().any(|finding| {
                finding.id == "config-path-inaccessible" && finding.location.file == path
            }) {
                push_inaccessible(
                    out,
                    path.to_path_buf(),
                    format!("could not read {}: {error}", path.display()),
                );
            }
            return None;
        }
    };
    match serde_json::from_str(&raw) {
        Ok(value) => Some(value),
        Err(error) => {
            if !out.iter().any(|finding| {
                finding.id == "malformed-json-config" && finding.location.file == path
            }) {
                out.push(Finding {
                    id: "malformed-json-config",
                    severity: Severity::Warn,
                    location: Location {
                        file: path.to_path_buf(),
                        key_path: None,
                    },
                    message: format!("{} is not valid JSON: {error}", path.display()),
                    suggested_fix: Some("fix the JSON syntax and re-run `midden doctor`".into()),
                    auto_fixable: false,
                });
            }
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ephemeral_slug_matches_adjective_scientist() {
        assert!(is_ephemeral_slug("witty-curie"));
        assert!(is_ephemeral_slug("clever-darwin"));
        assert!(!is_ephemeral_slug("not-ephemeral-name"));
        assert!(!is_ephemeral_slug("Some-Name"));
        assert!(!is_ephemeral_slug("singleword"));
        assert!(!is_ephemeral_slug("a-b"));
    }

    #[test]
    fn plaintext_remote_url_detection() {
        // Remote plaintext HTTP — flagged.
        assert!(is_plaintext_remote_url("http://mcp.example.com/sse"));
        assert!(is_plaintext_remote_url("http://example.com"));
        assert!(is_plaintext_remote_url(
            "http://example.com:8080/path?q=1#frag"
        ));
        // Userinfo is stripped before the host is read.
        assert!(is_plaintext_remote_url("http://user:pass@example.com/x"));
        assert!(is_plaintext_remote_url("http://user@host.example/x"));
        // The scheme is matched case-insensitively, so an uppercased scheme
        // can't evade the check.
        assert!(is_plaintext_remote_url("HTTP://example.com"));
        assert!(is_plaintext_remote_url("HtTp://mcp.example.com/sse"));

        // HTTPS is never plaintext, in any case.
        assert!(!is_plaintext_remote_url("https://example.com"));
        assert!(!is_plaintext_remote_url("https://mcp.example.com/sse"));
        assert!(!is_plaintext_remote_url("HTTPS://example.com"));

        // Loopback hosts are local — not flagged.
        assert!(!is_plaintext_remote_url("http://localhost"));
        assert!(!is_plaintext_remote_url("http://localhost:9999/sse"));
        assert!(!is_plaintext_remote_url("http://LOCALHOST:9999")); // host match is case-insensitive
        assert!(!is_plaintext_remote_url("http://127.0.0.1:3000"));
        assert!(!is_plaintext_remote_url("http://127.0.0.53/path")); // all of 127.0.0.0/8
        assert!(!is_plaintext_remote_url("http://[::1]:8080/sse"));
        // RFC 6761: *.localhost is loopback; 0.0.0.0 / [::] bind this machine.
        assert!(!is_plaintext_remote_url("http://app.localhost:3000"));
        assert!(!is_plaintext_remote_url("http://0.0.0.0:8080"));
        assert!(!is_plaintext_remote_url("http://[::]:8080/sse"));

        // ws:// is plaintext exactly like http://; wss:// is TLS.
        assert!(is_plaintext_remote_url("ws://example.com"));
        assert!(is_plaintext_remote_url("WS://mcp.example.com/socket"));
        assert!(!is_plaintext_remote_url("ws://localhost:9999"));
        assert!(!is_plaintext_remote_url("wss://example.com"));

        // A hostname that merely starts like "localhost" is still remote.
        assert!(is_plaintext_remote_url("http://localhost.evil.example"));
        assert!(is_plaintext_remote_url("http://notlocalhost"));
        assert!(is_plaintext_remote_url("http://127.attacker.example"));

        // Empty url (stdio server), other schemes — not plaintext HTTP.
        assert!(!is_plaintext_remote_url(""));
        assert!(!is_plaintext_remote_url("npx some-server"));
    }

    #[test]
    fn walk_for_secrets_captures_dotted_paths() {
        let v: Value = serde_json::from_str(
            r#"{
                "env": { "ANTHROPIC_API_KEY": "sk-secret-123" },
                "permissions": { "deny": ["Read(./.env)"] }
            }"#,
        )
        .unwrap();
        let mut hits = Vec::new();
        walk_for_secrets(&v, "", &mut hits);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, "env.ANTHROPIC_API_KEY");
    }

    #[test]
    fn walk_for_secrets_captures_array_elements_under_sensitive_key() {
        // A secret stored as an array of bare strings under a sensitive key
        // used to slip through (the elements have no key of their own).
        let v: Value = serde_json::from_str(
            r#"{ "apiKeys": ["sk-aaaa-1111", "sk-bbbb-2222"], "name": "fine" }"#,
        )
        .unwrap();
        let mut hits = Vec::new();
        walk_for_secrets(&v, "", &mut hits);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].0, "apiKeys[0]");
        assert_eq!(hits[1].0, "apiKeys[1]");
    }

    #[test]
    fn walk_for_secrets_descends_objects_under_sensitive_key() {
        // Every string under a sensitive-named key is suspect, including those
        // nested in a sub-object.
        let v: Value =
            serde_json::from_str(r#"{ "credentials": { "user": "alice", "pass": "hunter2-x" } }"#)
                .unwrap();
        let mut hits = Vec::new();
        walk_for_secrets(&v, "", &mut hits);
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().any(|(k, _)| k == "credentials.user"));
        assert!(hits.iter().any(|(k, _)| k == "credentials.pass"));
    }

    #[test]
    fn apply_fixes_keeps_entries_whose_directory_reappeared() {
        let home = tempfile::tempdir().unwrap();
        let config_path = home.path().join(".claude.json");
        let live = tempfile::tempdir().unwrap();
        let live_key = live.path().to_string_lossy().into_owned();
        std::fs::write(
            &config_path,
            serde_json::to_string_pretty(&serde_json::json!({ "projects": { &live_key: {} } }))
                .unwrap(),
        )
        .unwrap();
        let env = Env::new(Some(config_path.clone()), Some(home.path().join(".claude")));

        // A finding recorded while the directory was missing; it exists again
        // by the time the fix runs and must survive.
        let findings = vec![Finding {
            id: "orphaned-project",
            severity: Severity::Warn,
            location: Location {
                file: config_path.clone(),
                key_path: Some(format!("projects.{live_key}")),
            },
            message: String::new(),
            suggested_fix: None,
            auto_fixable: true,
        }];
        let opts = Options {
            path: PathBuf::from("."),
            fix: true,
            force: true,
            show_secrets: false,
            json: true,
        };
        let before = std::fs::read_to_string(&config_path).unwrap();

        let changed = apply_fixes(&env, &findings, &opts).unwrap();

        assert!(!changed, "a re-verified live directory must not be pruned");
        assert_eq!(
            before,
            std::fs::read_to_string(&config_path).unwrap(),
            "config must be untouched"
        );
        let backups = std::fs::read_dir(home.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".bak-"))
            .count();
        assert_eq!(backups, 0, "no backup when nothing is fixed");
    }

    fn orphaned_project_finding(config_path: &Path, key: &str) -> Finding {
        Finding {
            id: "orphaned-project",
            severity: Severity::Warn,
            location: Location {
                file: config_path.to_path_buf(),
                key_path: Some(format!("projects.{key}")),
            },
            message: String::new(),
            suggested_fix: None,
            auto_fixable: true,
        }
    }

    #[test]
    fn apply_fixes_counts_unmounted_entries_toward_the_mass_deletion_gate() {
        let home = tempfile::tempdir().unwrap();
        let config_path = home.path().join(".claude.json");
        let volume = format!("/Volumes/midden-missing-{}", std::process::id());
        let mut projects = serde_json::Map::new();
        for i in 0..9 {
            projects.insert(format!("{volume}/p{i}"), serde_json::json!({}));
        }
        projects.insert("/no/such/dir".to_string(), serde_json::json!({}));
        std::fs::write(
            &config_path,
            serde_json::to_string_pretty(&serde_json::json!({ "projects": projects })).unwrap(),
        )
        .unwrap();
        let env = Env::new(Some(config_path.clone()), Some(home.path().join(".claude")));
        let findings = vec![orphaned_project_finding(&config_path, "/no/such/dir")];
        let mut opts = Options {
            path: PathBuf::from("."),
            fix: true,
            force: false,
            show_secrets: false,
            json: true,
        };
        let before = std::fs::read_to_string(&config_path).unwrap();

        // Only 1 of 10 entries is removable, but all 10 resolve missing on
        // this host, which is the signal the gate exists for.
        let error = apply_fixes_with(&env, &findings, &opts, || ClaudeActivity::NotRunning)
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with(
                "10 of 10 project entries resolve missing (9 on volumes that are not mounted)"
            ),
            "{error}"
        );
        assert_eq!(before, std::fs::read_to_string(&config_path).unwrap());

        opts.force = true;
        assert!(apply_fixes_with(&env, &findings, &opts, || ClaudeActivity::NotRunning).unwrap());
        let after: Value =
            serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        let after = after["projects"].as_object().unwrap();
        assert_eq!(after.len(), 9, "only the dead entry goes");
        assert!(!after.contains_key("/no/such/dir"));
    }

    #[test]
    fn running_claude_gate_blocks_unforced_fixes() {
        let home = tempfile::tempdir().unwrap();
        let config_path = home.path().join(".claude.json");
        let before = r#"{"projects":{"/no/such/dir":{}}}"#;
        std::fs::write(&config_path, before).unwrap();
        let env = Env::new(Some(config_path.clone()), Some(home.path().join(".claude")));
        let opts = Options {
            path: home.path().to_path_buf(),
            fix: true,
            force: false,
            show_secrets: false,
            json: true,
        };
        let mut findings = Vec::new();
        let config = ClaudeJson::load(&config_path).unwrap();
        check_orphaned_projects(&env, Some(&config), &mut findings);

        for (activity, reason) in [
            (ClaudeActivity::Running, "a `claude` process is running"),
            (ClaudeActivity::Unknown, "cannot tell whether Claude Code"),
        ] {
            let error = apply_fixes_with(&env, &findings, &opts, || activity)
                .unwrap_err()
                .to_string();
            assert!(error.starts_with(reason), "{error}");
            assert!(
                error.contains(&config_path.display().to_string()),
                "{error}"
            );
            assert_eq!(std::fs::read_to_string(&config_path).unwrap(), before);
        }
        assert!(apply_fixes_with(&env, &findings, &opts, || ClaudeActivity::NotRunning).unwrap());
    }

    #[test]
    fn a_save_during_the_process_scan_survives_the_fix() {
        let home = tempfile::tempdir().unwrap();
        let config_path = home.path().join(".claude.json");
        std::fs::write(&config_path, r#"{"projects":{"/no/such/dir":{}}}"#).unwrap();
        let env = Env::new(Some(config_path.clone()), Some(home.path().join(".claude")));
        let opts = Options {
            path: home.path().to_path_buf(),
            fix: true,
            force: false,
            show_secrets: false,
            json: true,
        };
        let findings = vec![orphaned_project_finding(&config_path, "/no/such/dir")];

        let fixed = apply_fixes_with(&env, &findings, &opts, || {
            let saved = r#"{"projects":{"/no/such/dir":{}},"saved":"on exit"}"#;
            std::fs::write(&config_path, saved).unwrap();
            ClaudeActivity::NotRunning
        });

        assert!(fixed.unwrap());
        let after: Value =
            serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        assert_eq!(
            after,
            serde_json::json!({ "projects": {}, "saved": "on exit" })
        );
    }

    #[test]
    fn env_expansion_detection() {
        assert!(secrets::is_env_expansion("${API_KEY}"));
        assert!(secrets::is_env_expansion("${a1_b2}"));
        assert!(
            !secrets::is_env_expansion("${API_KEY:-sk-default}"),
            "defaults ship content"
        );
        assert!(!secrets::is_env_expansion("sk-real-value"));
        assert!(!secrets::is_env_expansion("${}"));
        assert!(!secrets::is_env_expansion("prefix ${API_KEY}"));
    }

    #[test]
    fn recommend_deny_location_prefers_existing_user_settings() {
        let home = tempfile::tempdir().unwrap();
        let proj_root = tempfile::tempdir().unwrap();
        let env = Env::new(
            Some(home.path().join(".claude.json")),
            Some(home.path().join(".claude")),
        );
        let project = ProjectPaths::new(proj_root.path());
        std::fs::create_dir_all(env.user_settings().parent().unwrap()).unwrap();
        std::fs::write(env.user_settings(), "{}").unwrap();

        let (file, fix) = recommend_deny_location(&project, &env);
        assert_eq!(
            file,
            env.user_settings(),
            "should cite the user settings file"
        );
        assert!(
            fix.contains(&env.user_settings().display().to_string()),
            "fix: {fix}"
        );
    }

    #[test]
    fn recommend_deny_location_falls_back_to_user_path_when_nothing_exists() {
        let home = tempfile::tempdir().unwrap();
        let proj_root = tempfile::tempdir().unwrap();
        let env = Env::new(
            Some(home.path().join(".claude.json")),
            Some(home.path().join(".claude")),
        );
        let project = ProjectPaths::new(proj_root.path());
        // No settings files created anywhere.

        let (file, fix) = recommend_deny_location(&project, &env);
        assert_eq!(file, env.user_settings());
        assert!(fix.contains("create"), "fix should hint creation: {fix}");
    }

    #[test]
    fn recommend_deny_location_uses_project_when_user_missing() {
        let home = tempfile::tempdir().unwrap();
        let proj_root = tempfile::tempdir().unwrap();
        let env = Env::new(
            Some(home.path().join(".claude.json")),
            Some(home.path().join(".claude")),
        );
        let project = ProjectPaths::new(proj_root.path());
        // Only project-scope settings exists.
        std::fs::create_dir_all(project.settings().parent().unwrap()).unwrap();
        std::fs::write(project.settings(), "{}").unwrap();

        let (file, _) = recommend_deny_location(&project, &env);
        assert_eq!(file, project.settings());
    }

    fn deny(scope: Scope, file: &Path, rule: &str) -> DenyRule {
        DenyRule {
            scope,
            file: file.to_path_buf(),
            rule: rule.into(),
        }
    }

    #[test]
    fn slash_anchored_deny_rules_resolve_against_their_settings_source() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("project");
        let claude_home = base.join("home").join(".claude");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&claude_home).unwrap();
        let user = claude_home.join("settings.json");
        let project = root.join(".claude").join("settings.json");

        for scope in [Scope::Project, Scope::Local, Scope::Managed] {
            assert!(
                read_deny_covers(&deny(scope, &project, "Read(/.env)"), &root, None, ".env"),
                "{scope:?}"
            );
        }
        for rule in ["Read(/.env)", "Read(/**/.env)", "Read(/**)"] {
            assert!(
                !read_deny_covers(&deny(Scope::User, &user, rule), &root, None, ".env"),
                "{rule} is anchored at the Claude config directory"
            );
        }
        for rule in ["Read(.env)", "Read(./.env)", "Read(**/.env)"] {
            assert!(
                read_deny_covers(&deny(Scope::User, &user, rule), &root, None, ".env"),
                "{rule} is relative to the working directory"
            );
        }

        let nested = claude_home.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        assert!(read_deny_covers(
            &deny(Scope::User, &user, "Read(/nested/.env)"),
            &nested,
            None,
            ".env"
        ));
    }

    #[test]
    fn absolute_and_home_deny_rules_count_only_when_they_reach_the_project() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let home = base.join("home");
        let root = home.join("work").join("project [1]");
        std::fs::create_dir_all(&root).unwrap();
        let user = home.join(".claude").join("settings.json");
        let covers = |rule: &str, home: Option<&Path>, representative: &str| {
            read_deny_covers(&deny(Scope::User, &user, rule), &root, home, representative)
        };
        let absolute = format!("Read(/{}/secrets/**)", base.join("home/work").display());

        assert!(covers("Read(//**/.env)", None, ".env"));
        assert!(covers("Read(//**/.env.*)", None, ".env.local"));
        assert!(!covers("Read(//**/.env)", None, ".env.local"));
        assert!(!covers(&absolute, None, "secrets/credential"));
        assert!(covers(
            &absolute.replace("/secrets/", "/*/secrets/"),
            None,
            "secrets/credential"
        ));
        assert!(!covers("Read(//srv/elsewhere/**)", None, ".env"));

        assert!(covers("Read(~/work/**/.env)", Some(&home), ".env"));
        assert!(covers(
            "Read(~/**/secrets/**)",
            Some(&home),
            "secrets/credential"
        ));
        assert!(!covers("Read(~/other/**/.env)", Some(&home), ".env"));
        assert!(!covers(
            "Read(~/work/**/.env)",
            Some(&base.join("nobody")),
            ".env"
        ));
        assert!(!covers("Read(~/work/**/.env)", None, ".env"));

        // `*` stays inside one path segment, so these stop one level short
        // of a project two directories below the home.
        for (rule, representative) in [
            ("Read(~/*/.env)", ".env"),
            ("Read(~/*/.env.*)", ".env.local"),
            ("Read(~/*/secrets/**)", "secrets/credential"),
            ("Read(~/work/project ?1?/.e?v)", ".env.local"),
        ] {
            assert!(!covers(rule, Some(&home), representative), "{rule}");
        }
        assert!(covers("Read(~/*/*/.env)", Some(&home), ".env"));
        assert!(covers("Read(~/work/project ?1?/.e?v)", Some(&home), ".env"));
        assert!(!covers("Read(./*)", None, "secrets/credential"));
        assert!(covers("Read(./**)", None, "secrets/credential"));

        // A project-anchored rule must not treat the root's own brackets as a
        // character class.
        let project = root.join(".claude").join("settings.json");
        assert!(read_deny_covers(
            &deny(Scope::Project, &project, "Read(/.env)"),
            &root,
            None,
            ".env"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn deny_rules_match_under_a_root_containing_glob_syntax() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        for name in [r"p\1", r"p\*", "p{a,b}", "p[!x]?"] {
            let root = base.join(name);
            std::fs::create_dir_all(&root).unwrap();
            let project = root.join(".claude").join("settings.json");
            for rule in ["Read(/.env)", "Read(./.env)", "Read(.env)"] {
                assert!(
                    read_deny_covers(&deny(Scope::Project, &project, rule), &root, None, ".env"),
                    "{rule} under {name}"
                );
            }
            assert!(
                read_deny_covers(
                    &deny(Scope::User, &project, "Read(~/**/.env)"),
                    &root,
                    Some(&base),
                    ".env"
                ),
                "home-anchored rule under {name}"
            );
        }
    }

    #[test]
    fn largest_top_level_keys_ranks_by_size() {
        let v: Value =
            serde_json::from_str(r#"{"small":1,"big":"xxxxxxxxxxxxxxxxxxxx","mid":[1,2,3]}"#)
                .unwrap();
        let top = largest_top_level_keys(&v, 2);
        assert_eq!(top.len(), 2, "truncated to n");
        assert_eq!(top[0].0, "big");
        assert_eq!(top[1].0, "mid");
    }

    #[test]
    fn largest_top_level_keys_empty_on_non_object() {
        let v: Value = serde_json::from_str(r#""just a string""#).unwrap();
        assert!(largest_top_level_keys(&v, 3).is_empty());
    }
    #[cfg(unix)]
    #[test]
    fn finding_serialization_accepts_non_unicode_paths() {
        use std::os::unix::ffi::OsStringExt;
        let path = PathBuf::from(std::ffi::OsString::from_vec(b"project-\xff".to_vec()));
        let finding = Finding {
            id: "empty-config-file",
            severity: Severity::Warn,
            location: Location {
                file: path.clone(),
                key_path: None,
            },
            message: "empty instruction".into(),
            suggested_fix: None,
            auto_fixable: false,
        };
        let value = serde_json::to_value(&finding).unwrap();
        assert_eq!(value["location"]["file"], path.display().to_string());
    }
}
