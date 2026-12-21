use anyhow::{Result, bail};
use colored::Colorize;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::claude_json::{self, ClaudeJson};
use crate::orphans;
use crate::output;
use crate::paths::Env;
use crate::process::{self, ClaudeActivity};
use crate::secrets;
use crate::terminal;
use crate::transcripts;

pub struct Options {
    pub apply: bool,
    pub transcripts: bool,
    pub worktrees_only: bool,
    pub force: bool,
    pub json: bool,
}

type ProjectApplyResult = Option<(PathBuf, usize, usize)>;
type TranscriptApplyResult = Option<transcripts::Report>;

struct CombinedApply {
    prune: ProjectApplyResult,
    transcripts: TranscriptApplyResult,
    /// Transcript deletion runs after the config write and keeps no backup, so
    /// a failure is reported alongside what already happened, not instead of it.
    failure: Option<anyhow::Error>,
}

fn display_text(value: &str) -> String {
    terminal::escape(&secrets::mask_free_text(value))
}

fn display_path(path: &Path) -> String {
    display_text(&path.display().to_string())
}

fn emit_json(mut value: Value) {
    secrets::mask_sensitive_values(&mut value);
    println!("{value}");
}

pub fn run(env: &Env, opts: Options) -> Result<ExitCode> {
    if opts.transcripts {
        return run_with_transcripts(env, opts);
    }

    let path = &env.claude_json;
    if !path.exists() {
        bail!("not found: {}", path.display());
    }

    let config = ClaudeJson::load(path)?;
    let Some(projects) = config.projects() else {
        if opts.json {
            emit_json(json!({"total": 0, "orphans": [], "removed": false}));
        } else {
            println!("no 'projects' map found; nothing to do");
        }
        return Ok(ExitCode::SUCCESS);
    };
    let total = projects.len();
    let orphans = orphans::find(projects, opts.worktrees_only);
    let unmounted = orphans::on_unmounted_volumes(projects, opts.worktrees_only);

    if orphans.is_empty() {
        if opts.json {
            emit_json(json!({
                "total": total,
                "orphans": [],
                "unmounted": unmounted_json(&unmounted),
                "removed": false,
            }));
        } else {
            println!("clean. {total} project entries, none orphaned.");
            print_unmounted(&unmounted);
        }
        return Ok(ExitCode::SUCCESS);
    }

    let (wt, other) = orphans::counts(&orphans);
    let new_raw = preview_pruned(&config, &orphans)?;
    let saved = config.raw.len().saturating_sub(new_raw.len());

    if opts.json {
        let applied = if opts.apply {
            apply_prune(env, &opts)?
        } else {
            None
        };
        emit_json(json!({
            "total": total,
            "orphans": orphans.iter().map(|o| json!({
                "path": o.path,
                "is_worktree": o.is_worktree,
            })).collect::<Vec<_>>(),
            "unmounted": unmounted_json(&unmounted),
            "bytes_before": config.raw.len(),
            "bytes_after": applied.as_ref().map(|(_, _, b)| *b).unwrap_or(new_raw.len()),
            "removed": applied.is_some(),
            "backup": applied.as_ref().map(|(p, _, _)| p.display().to_string()),
        }));
        return Ok(ExitCode::SUCCESS);
    }

    println!(
        "{total} project entries total; {} orphaned ({} worktree, {} other):",
        orphans.len().to_string().yellow(),
        wt,
        other,
    );
    println!();
    for o in &orphans {
        let tag = if o.is_worktree {
            "   [worktree]".dimmed().to_string()
        } else {
            String::new()
        };
        println!("  - {}{tag}", display_text(&o.path));
    }
    print_unmounted(&unmounted);
    println!();
    println!(
        "would shrink {} by ~{} ({} -> {}).",
        display_text(&path.file_name().unwrap_or_default().to_string_lossy()),
        output::kb(saved),
        output::kb(config.raw.len()),
        output::kb(new_raw.len()),
    );

    if !opts.apply {
        println!();
        println!("dry run. re-run with --apply to remove these entries.");
        println!("quit all Claude Code sessions first; it rewrites this file live.");
        return Ok(ExitCode::SUCCESS);
    }

    match apply_prune(env, &opts)? {
        Some((backup_path, removed, _)) => {
            println!();
            println!("backed up to {}", display_path(&backup_path));
            println!(
                "removed {removed} entries from {}",
                display_path(&env.claude_json)
            );
        }
        None => {
            println!();
            println!("nothing left to remove on re-check; file left unmodified.");
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn run_with_transcripts(env: &Env, opts: Options) -> Result<ExitCode> {
    let path = &env.claude_json;
    if !path.exists() {
        bail!("not found: {}", path.display());
    }

    let config = ClaudeJson::load(path)?;
    let total = config.projects().map(|p| p.len()).unwrap_or(0);
    let orphans = config
        .projects()
        .map(|projects| orphans::find(projects, opts.worktrees_only))
        .unwrap_or_default();
    let unmounted = config
        .projects()
        .map(|projects| orphans::on_unmounted_volumes(projects, opts.worktrees_only))
        .unwrap_or_default();
    let transcript_report = transcripts::discover(&env.claude_home, opts.worktrees_only)?;

    let new_raw = if orphans.is_empty() {
        None
    } else {
        Some(preview_pruned(&config, &orphans)?)
    };

    if opts.json {
        let applied = if opts.apply {
            Some(apply_prune_and_transcripts(env, &opts)?)
        } else {
            None
        };
        let applied_prune = applied.as_ref().and_then(|applied| applied.prune.as_ref());
        let transcript_json = applied
            .as_ref()
            .and_then(|applied| applied.transcripts.as_ref())
            .unwrap_or(&transcript_report)
            .to_json();
        emit_json(json!({
            "total": total,
            "orphans": orphans.iter().map(|o| json!({
                "path": o.path,
                "is_worktree": o.is_worktree,
            })).collect::<Vec<_>>(),
            "unmounted": unmounted_json(&unmounted),
            "bytes_before": config.raw.len(),
            "bytes_after": applied_prune
                .as_ref()
                .map(|(_, _, b)| *b)
                .or_else(|| new_raw.as_ref().map(String::len))
                .unwrap_or(config.raw.len()),
            "removed": applied_prune.is_some(),
            "backup": applied_prune.map(|(p, _, _)| p.display().to_string()),
            "transcripts": transcript_json,
        }));
        return match applied.and_then(|applied| applied.failure) {
            Some(error) => Err(error),
            None => Ok(ExitCode::SUCCESS),
        };
    }

    print_project_preview(
        path,
        &config,
        total,
        &orphans,
        &unmounted,
        new_raw.as_deref(),
    )?;
    print_transcript_preview(&transcript_report);

    if !opts.apply {
        println!();
        println!("dry run. re-run with --apply to remove these entries.");
        println!(
            "quit all Claude Code sessions first; it rewrites this file live and may add transcripts."
        );
        return Ok(ExitCode::SUCCESS);
    }

    let applied = apply_prune_and_transcripts(env, &opts)?;

    print_project_apply(env, applied.prune);
    if let Some(report) = &applied.transcripts {
        print_transcript_apply(report, applied.failure.is_some());
    } else {
        println!();
        println!("no orphaned transcript artifacts to remove.");
    }

    match applied.failure {
        Some(error) => Err(error),
        None => Ok(ExitCode::SUCCESS),
    }
}

fn print_project_preview(
    path: &std::path::Path,
    config: &ClaudeJson,
    total: usize,
    orphans: &[orphans::Orphan],
    unmounted: &[orphans::Unmounted],
    new_raw: Option<&str>,
) -> Result<()> {
    let Some(_projects) = config.projects() else {
        println!("no 'projects' map found.");
        return Ok(());
    };

    if orphans.is_empty() {
        println!("clean. {total} project entries, none orphaned.");
        print_unmounted(unmounted);
        return Ok(());
    }

    let (wt, other) = orphans::counts(orphans);
    let new_raw = new_raw.expect("new_raw is present when orphans are present");
    let saved = config.raw.len().saturating_sub(new_raw.len());
    println!(
        "{total} project entries total; {} orphaned ({} worktree, {} other):",
        orphans.len().to_string().yellow(),
        wt,
        other,
    );
    println!();
    for o in orphans {
        let tag = if o.is_worktree {
            "   [worktree]".dimmed().to_string()
        } else {
            String::new()
        };
        println!("  - {}{tag}", display_text(&o.path));
    }
    print_unmounted(unmounted);
    println!();
    println!(
        "would shrink {} by ~{} ({} -> {}).",
        display_text(&path.file_name().unwrap_or_default().to_string_lossy()),
        output::kb(saved),
        output::kb(config.raw.len()),
        output::kb(new_raw.len()),
    );
    Ok(())
}

fn unmounted_json(entries: &[orphans::Unmounted]) -> Value {
    entries
        .iter()
        .map(|entry| {
            json!({
                "path": entry.path,
                "volume": entry.volume.display().to_string(),
            })
        })
        .collect()
}

fn print_unmounted(entries: &[orphans::Unmounted]) {
    if entries.is_empty() {
        return;
    }
    println!();
    println!(
        "kept {} entries whose volume is not mounted; mount it to re-check:",
        entries.len().to_string().yellow()
    );
    for entry in entries {
        println!(
            "  ~ {}   [{} not mounted]",
            display_text(&entry.path),
            display_path(&entry.volume)
        );
    }
}

fn print_project_apply(env: &Env, applied: ProjectApplyResult) {
    match applied {
        Some((backup_path, removed, _)) => {
            println!();
            println!("backed up to {}", display_path(&backup_path));
            println!(
                "removed {removed} entries from {}",
                display_path(&env.claude_json)
            );
        }
        None => {
            println!();
            println!("no project entries removed.");
        }
    }
}

fn print_transcript_preview(report: &transcripts::Report) {
    println!();
    println!("transcripts");
    if report.total() == 0 {
        println!(
            "  no transcript project dirs found under {}",
            display_path(&report.projects_dir)
        );
        return;
    }

    println!(
        "  {} dirs; {} dead, {} kept, {} skipped; would reclaim ~{}; kept uses ~{}.",
        report.total(),
        report.dead_count().to_string().yellow(),
        report.kept_count(),
        report.skipped_count(),
        output::human_bytes(report.bytes()),
        output::human_bytes(report.kept_storage_bytes()),
    );

    for dir in &report.dirs {
        match dir.status {
            transcripts::DirStatus::Dead => {
                println!(
                    "  - {} -> {} ({})",
                    display_path(&dir.path),
                    display_text(dir.derived_cwd.as_deref().unwrap_or("<unknown>")),
                    output::human_bytes(dir.bytes)
                );
                for target in &dir.delete {
                    println!("      delete {}", display_path(target));
                }
                print_cleanup_note(dir);
            }
            transcripts::DirStatus::Skipped => {
                let cwd = dir
                    .derived_cwd
                    .as_deref()
                    .map(|cwd| format!(" -> {}", display_text(cwd)))
                    .unwrap_or_default();
                println!(
                    "  - {}{cwd} [skipped: {}]",
                    display_path(&dir.path),
                    display_text(dir.reason.unwrap_or("cannot-tell"))
                );
            }
            transcripts::DirStatus::Kept => {}
        }
    }

    print_kept_transcript_storage(report);
}

fn print_kept_transcript_storage(report: &transcripts::Report) {
    let dirs = report.top_kept_by_storage(5);
    if dirs.is_empty() {
        return;
    }

    println!("  largest kept transcript dirs:");
    for dir in dirs {
        println!(
            "    - {} -> {} ({})",
            display_path(&dir.path),
            display_text(dir.derived_cwd.as_deref().unwrap_or("<unknown>")),
            output::human_bytes(dir.storage_bytes),
        );
    }
}

fn print_transcript_apply(report: &transcripts::Report, stopped: bool) {
    println!();
    println!("transcripts");
    if report.dead_count() == 0 {
        println!("  no orphaned transcript artifacts to remove.");
        return;
    }

    let deleted = report.dirs.iter().map(|d| d.deleted.len()).sum::<usize>();
    if stopped {
        println!(
            "  deletion stopped after removing {deleted} artifacts; nothing further was deleted."
        );
    } else {
        println!(
            "  removed {} artifacts from {} dead dirs; reclaimed ~{}.",
            deleted,
            report.dead_count(),
            output::human_bytes(report.bytes()),
        );
    }
    for dir in report.dirs.iter().filter(|d| {
        d.is_dead()
            && (!stopped || !d.deleted.is_empty() || d.cleanup == transcripts::Cleanup::Failed)
    }) {
        println!("  - {}", display_path(&dir.path));
        for target in &dir.deleted {
            println!("      deleted {}", display_path(target));
        }
        print_cleanup_note(dir);
    }
}

fn print_cleanup_note(dir: &transcripts::DirReport) {
    match dir.cleanup {
        transcripts::Cleanup::MemoryPreserved => {
            println!("      memory preserved");
        }
        transcripts::Cleanup::PartiallyCleaned => {
            println!("      partially cleaned; unknown entries left in place");
        }
        transcripts::Cleanup::WouldRemoveDir => {
            println!("      directory would be removed");
        }
        transcripts::Cleanup::RemovedDir => {
            println!("      directory removed");
        }
        transcripts::Cleanup::Failed => {
            println!("      deletion failed here; see the error below");
        }
        transcripts::Cleanup::None => {}
    }
}

fn apply_prune_and_transcripts(env: &Env, opts: &Options) -> Result<CombinedApply> {
    apply_prune_and_transcripts_with(env, opts, || claude_activity(env))
}

fn apply_prune_and_transcripts_with(
    env: &Env,
    opts: &Options,
    scan: impl FnOnce() -> ClaudeActivity,
) -> Result<CombinedApply> {
    let mut transcript_report = transcripts::discover(&env.claude_home, false)?;
    // Unselected directories still indicate which machine owns this state,
    // even when the only selected removal is in the config.
    let host_check = ensure_transcript_wrong_host_gate(opts, &transcript_report);
    if opts.worktrees_only {
        transcript_report.retain_worktrees();
    }
    let transcript_removing = transcript_report.dead_count();
    let config = ClaudeJson::load(&env.claude_json)?;
    let drop = checked_project_drop(&config, opts, transcript_removing > 0)?;
    if drop.is_empty() && transcript_removing == 0 {
        return Ok(CombinedApply {
            prune: None,
            transcripts: None,
            failure: None,
        });
    }
    host_check?;
    process::ensure_claude_not_running(
        opts.force,
        scan,
        &running_claude_live_state(env, drop.len(), transcript_removing),
    )?;

    let prune = reload_and_prune(env, opts, transcript_removing > 0)?;
    if transcript_removing == 0 {
        return Ok(CombinedApply {
            prune,
            transcripts: None,
            failure: None,
        });
    }
    let failure = transcripts::delete_dead(&mut transcript_report).err();
    Ok(CombinedApply {
        prune,
        transcripts: Some(transcript_report),
        failure,
    })
}

fn checked_project_drop(
    config: &ClaudeJson,
    opts: &Options,
    removing_transcripts: bool,
) -> Result<BTreeSet<String>> {
    let Some(projects) = config.projects() else {
        return Ok(BTreeSet::new());
    };
    let orphans = orphans::find(projects, false);
    let orphan_count = orphans.len();
    let drop: BTreeSet<_> = orphans
        .into_iter()
        .filter(|orphan| !opts.worktrees_only || orphan.is_worktree)
        .map(|orphan| orphan.path)
        .collect();
    if !drop.is_empty() || removing_transcripts {
        let unmounted = orphans::on_unmounted_volumes(projects, false).len();
        orphans::ensure_not_wrong_host(opts.force, orphan_count, unmounted, projects.len())?;
    }
    Ok(drop)
}

fn running_claude_live_state(
    env: &Env,
    project_removing: usize,
    transcript_removing: usize,
) -> String {
    let config = env.claude_json.display();
    let projects = env.claude_home.join("projects");
    let projects = projects.display();

    match (project_removing > 0, transcript_removing > 0) {
        (true, true) => {
            format!("Claude Code rewrites {config} and may add transcripts under {projects} live")
        }
        (true, false) => {
            format!("Claude Code rewrites {config} live and may overwrite our changes")
        }
        (false, true) => format!("Claude Code may add transcripts under {projects} live"),
        (false, false) => "Claude Code state may change live".to_string(),
    }
}

fn ensure_transcript_wrong_host_gate(opts: &Options, report: &transcripts::Report) -> Result<()> {
    let unmounted = report.unmounted_count();
    let missing = report.dead_count() + unmounted;
    let resolvable = report.resolvable_count() + unmounted;
    if !opts.force
        && report.dead_count() > 0
        && orphans::looks_like_wrong_host_with_scope(missing, resolvable, report.total())
    {
        bail!(
            "{missing} of {resolvable} resolvable transcript dirs point at missing projects{} — \
             this usually means you are on a different machine or an unmounted volume, not that \
             they are all dead ({} total transcript dirs discovered). \
             Re-run with --force to prune them anyway.",
            orphans::unmounted_note(unmounted),
            report.total()
        );
    }
    Ok(())
}

fn claude_activity(env: &Env) -> ClaudeActivity {
    if fixture_assumes_no_claude_process(env) {
        ClaudeActivity::NotRunning
    } else {
        process::claude_activity()
    }
}

#[cfg(debug_assertions)]
fn fixture_assumes_no_claude_process(env: &Env) -> bool {
    let Some(config) = std::env::var_os("MIDDEN_TEST_ASSUME_NO_CLAUDE_PROCESS") else {
        return false;
    };
    if config != env.claude_json.as_os_str() {
        return false;
    }

    let tmp = std::env::temp_dir();
    // Fixture-only apply tests use --config/--claude-home under temp dirs; a
    // developer's real Claude Code session should not make those tests flaky.
    env.claude_json.starts_with(&tmp) && env.claude_home.starts_with(&tmp)
}

#[cfg(not(debug_assertions))]
fn fixture_assumes_no_claude_process(_env: &Env) -> bool {
    false
}

fn preview_pruned(config: &ClaudeJson, orphans: &[orphans::Orphan]) -> Result<String> {
    let drop: BTreeSet<&str> = orphans.iter().map(|o| o.path.as_str()).collect();
    let mut new_data = config.data.clone();
    if let Some(map) = new_data.get_mut("projects").and_then(|v| v.as_object_mut()) {
        map.retain(|k, _| !drop.contains(k.as_str()));
    }
    claude_json::render(&new_data)
}

fn apply_prune(env: &Env, opts: &Options) -> Result<ProjectApplyResult> {
    apply_prune_with(env, opts, || claude_activity(env))
}

fn apply_prune_with(
    env: &Env,
    opts: &Options,
    scan: impl FnOnce() -> ClaudeActivity,
) -> Result<ProjectApplyResult> {
    let config = ClaudeJson::load(&env.claude_json)?;
    let drop = checked_project_drop(&config, opts, false)?;
    if drop.is_empty() {
        return Ok(None);
    }
    process::ensure_claude_not_running(
        opts.force,
        scan,
        &running_claude_live_state(env, drop.len(), 0),
    )?;
    reload_and_prune(env, opts, false)
}

/// Remove the dead entries from the config as it is now. This loads again
/// after the running-Claude gate, because a session can save the file and exit
/// while the gate looks for it. It also re-checks existence, so a directory
/// re-created since detection is not pruned.
/// Returns (backup path, entries removed, bytes after), or None when the
/// re-check leaves nothing to remove and the file is left untouched.
fn reload_and_prune(
    env: &Env,
    opts: &Options,
    removing_transcripts: bool,
) -> Result<ProjectApplyResult> {
    let mut config = ClaudeJson::load(&env.claude_json)?;
    let drop = checked_project_drop(&config, opts, removing_transcripts)?;
    let removed = match config.projects_mut() {
        Some(map) => {
            let before = map.len();
            map.retain(|k, _| !drop.contains(k));
            before - map.len()
        }
        None => 0,
    };
    if removed == 0 {
        // Everything re-checked as live since detection — rewriting an
        // identical file (and leaving a backup behind) serves nobody.
        return Ok(None);
    }
    let (backup_path, written) = config.save(&env.claude_json)?;
    Ok(Some((backup_path, removed, written)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    fn test_env() -> Env {
        Env::new(
            Some(PathBuf::from("/tmp/test/.claude.json")),
            Some(PathBuf::from("/tmp/test/.claude")),
        )
    }

    #[test]
    fn running_claude_message_names_only_mutated_surfaces() {
        let env = test_env();

        let config_only = running_claude_live_state(&env, 1, 0);
        assert_eq!(
            config_only,
            "Claude Code rewrites /tmp/test/.claude.json live and may overwrite our changes"
        );

        let transcripts_only = running_claude_live_state(&env, 0, 1);
        assert_eq!(
            transcripts_only,
            "Claude Code may add transcripts under /tmp/test/.claude/projects live"
        );

        let both = running_claude_live_state(&env, 1, 1);
        assert_eq!(
            both,
            "Claude Code rewrites /tmp/test/.claude.json and may add transcripts under /tmp/test/.claude/projects live"
        );
    }

    #[test]
    fn apply_prune_skips_the_write_when_recheck_finds_nothing() {
        let home = tempfile::tempdir().unwrap();
        let config_path = home.path().join(".claude.json");
        let live = tempfile::tempdir().unwrap();
        let key = live.path().to_string_lossy().into_owned();
        std::fs::write(
            &config_path,
            serde_json::to_string_pretty(&json!({ "projects": { &key: {} } })).unwrap(),
        )
        .unwrap();
        let env = Env::new(Some(config_path.clone()), Some(home.path().join(".claude")));
        let opts = Options {
            apply: true,
            transcripts: false,
            worktrees_only: false,
            force: true,
            json: true,
        };
        let before = std::fs::read_to_string(&config_path).unwrap();

        let applied = apply_prune(&env, &opts).unwrap();

        assert!(applied.is_none(), "no orphans on re-check -> no write");
        assert_eq!(before, std::fs::read_to_string(&config_path).unwrap());
        let backups = std::fs::read_dir(home.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".bak-"))
            .count();
        assert_eq!(backups, 0, "no backup for a no-op");
    }

    #[test]
    fn a_save_during_the_process_scan_survives_the_prune() {
        type Apply = fn(&Env, &Options, &dyn Fn() -> ClaudeActivity) -> ProjectApplyResult;
        let applies: [(bool, Apply); 2] = [
            (false, |env, opts, scan| {
                apply_prune_with(env, opts, scan).unwrap()
            }),
            (true, |env, opts, scan| {
                apply_prune_and_transcripts_with(env, opts, scan)
                    .unwrap()
                    .prune
            }),
        ];
        for (transcripts, apply) in applies {
            let home = tempfile::tempdir().unwrap();
            let config_path = home.path().join(".claude.json");
            let env = Env::new(Some(config_path.clone()), Some(home.path().join(".claude")));
            let opts = Options {
                apply: true,
                transcripts,
                worktrees_only: false,
                force: false,
                json: true,
            };
            std::fs::write(&config_path, r#"{"projects":{"/no/such/dir":{}}}"#).unwrap();
            let saved = r#"{"projects":{"/no/such/dir":{}},"saved":"on exit"}"#;

            let applied = apply(&env, &opts, &|| {
                std::fs::write(&config_path, saved).unwrap();
                ClaudeActivity::NotRunning
            });

            let (backup, removed, _) = applied.unwrap();
            assert_eq!(removed, 1);
            assert_eq!(std::fs::read_to_string(backup).unwrap(), saved);
            let after: Value =
                serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
            assert_eq!(after, json!({ "projects": {}, "saved": "on exit" }));
        }
    }
}
