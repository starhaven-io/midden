mod common;

use common::Fixture;
use predicates::str::contains;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// The default profile in a fake home, and a second one Claude Code would use
/// with `CLAUDE_CONFIG_DIR`. Each has one dead project and its transcript.
struct Profiles {
    fx: Fixture,
    home: PathBuf,
    work: PathBuf,
}

impl Profiles {
    fn new() -> Self {
        let fx = Fixture::new();
        let home = fx.config.parent().unwrap().to_path_buf();
        let work = home.join("work-profile");
        let profiles = Self { fx, home, work };
        profiles.seed(
            &profiles.fx.config,
            &profiles.fx.claude_home,
            "/gone/default",
        );
        profiles.seed(&profiles.work_config(), &profiles.work, "/gone/work");
        profiles
    }

    fn seed(&self, config: &Path, claude_home: &Path, project: &str) {
        let transcripts = claude_home.join("projects").join(project.replace('/', "-"));
        std::fs::create_dir_all(&transcripts).unwrap();
        std::fs::write(
            transcripts.join("session.jsonl"),
            json!({ "cwd": project }).to_string(),
        )
        .unwrap();
        std::fs::write(config, json!({ "projects": { project: {} } }).to_string()).unwrap();
        std::fs::write(
            claude_home.join("settings.json"),
            json!({ "model": project }).to_string(),
        )
        .unwrap();
    }

    fn work_config(&self) -> PathBuf {
        self.work.join(".claude.json")
    }

    fn transcript(&self, project: &str) -> PathBuf {
        let claude_home = match project {
            "/gone/work" => &self.work,
            _ => &self.fx.claude_home,
        };
        claude_home
            .join("projects")
            .join(project.replace('/', "-"))
            .join("session.jsonl")
    }

    /// midden with no path flags, so only the environment selects a profile.
    fn midden(&self, config_dir: Option<&Path>) -> assert_cmd::Command {
        let mut cmd = assert_cmd::Command::cargo_bin("midden").unwrap();
        cmd.env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CODEX_HOME")
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(self.fx.root.path());
        if let Some(dir) = config_dir {
            cmd.env("CLAUDE_CONFIG_DIR", dir);
        }
        cmd
    }
}

fn json_output(cmd: &mut assert_cmd::Command) -> Value {
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

/// The dead project and the transcript directory a dry run would remove.
fn dead_state(report: &Value) -> (&str, &str) {
    assert_eq!(report["orphans"].as_array().unwrap().len(), 1, "{report}");
    let dirs = report["transcripts"]["dirs"].as_array().unwrap();
    assert_eq!(dirs.len(), 1, "{report}");
    (
        report["orphans"][0]["path"].as_str().unwrap(),
        dirs[0]["derived_cwd"].as_str().unwrap(),
    )
}

#[test]
fn claude_config_dir_selects_the_profile() {
    let profiles = Profiles::new();
    let dry_run = ["--json", "prune", "--transcripts"];
    for (config_dir, project) in [
        (None, "/gone/default"),
        (Some(Path::new("")), "/gone/default"),
        (Some(profiles.work.as_path()), "/gone/work"),
    ] {
        let report = json_output(profiles.midden(config_dir).args(dry_run));
        assert_eq!(dead_state(&report), (project, project), "{config_dir:?}");
        profiles
            .midden(config_dir)
            .arg("show")
            .assert()
            .success()
            .stdout(contains(format!("model = \"{project}\"")));
    }
}

#[test]
fn applying_with_claude_config_dir_leaves_the_default_profile_alone() {
    let profiles = Profiles::new();
    let default_before = std::fs::read_to_string(&profiles.fx.config).unwrap();

    profiles
        .midden(Some(&profiles.work))
        .args(["prune", "--transcripts", "--apply", "--force"])
        .assert()
        .success();

    let work: Value =
        serde_json::from_str(&std::fs::read_to_string(profiles.work_config()).unwrap()).unwrap();
    assert_eq!(work["projects"], json!({}));
    assert!(!profiles.work.join("projects/-gone-work").exists());
    assert_eq!(
        std::fs::read_to_string(&profiles.fx.config).unwrap(),
        default_before
    );
    assert!(
        profiles
            .fx
            .claude_home
            .join("projects/-gone-default/session.jsonl")
            .exists()
    );
}

#[test]
fn path_flags_take_priority_over_claude_config_dir() {
    let profiles = Profiles::new();
    let report = json_output(
        profiles
            .midden(Some(&profiles.work))
            .args(["--json", "prune", "--transcripts", "--config"])
            .arg(&profiles.fx.config)
            .arg("--claude-home")
            .arg(&profiles.fx.claude_home),
    );
    assert_eq!(dead_state(&report), ("/gone/default", "/gone/default"));
}

/// Every file midden could rewrite or delete, in both profiles.
fn state(profiles: &Profiles) -> Vec<Option<String>> {
    [
        profiles.fx.config.clone(),
        profiles.transcript("/gone/default"),
        profiles.work_config(),
        profiles.transcript("/gone/work"),
    ]
    .iter()
    .map(|file| std::fs::read_to_string(file).ok())
    .collect()
}

#[test]
fn a_write_that_would_leave_the_selected_profile_is_refused() {
    let profiles = Profiles::new();
    let before = state(&profiles);
    let work_config = profiles.work_config();
    let default_projects = profiles.fx.claude_home.join("projects");
    let home_only = ("--claude-home", &profiles.work, &profiles.fx.config);
    let config_only = ("--config", &work_config, &default_projects);

    for ((flag, selected, at_risk), command) in [
        (home_only, &["prune", "--apply"][..]),
        (home_only, &["prune", "--transcripts", "--apply"]),
        (home_only, &["doctor", "--fix"]),
        (config_only, &["prune", "--transcripts", "--apply"]),
    ] {
        profiles
            .midden(None)
            .arg(flag)
            .arg(selected)
            .args(command)
            .arg("--force")
            .assert()
            .code(2)
            .stderr(contains("pass both --claude-home and --config"))
            .stderr(contains(at_risk.display().to_string()));
        assert_eq!(state(&profiles), before, "{flag} {command:?}");
    }
}

#[test]
fn reports_accept_a_single_path_flag() {
    let profiles = Profiles::new();
    let before = state(&profiles);
    let work_config = profiles.work_config();

    for (flag, selected) in [
        ("--claude-home", &profiles.work),
        ("--config", &work_config),
    ] {
        for command in [
            &["prune"][..],
            &["prune", "--transcripts"],
            &["doctor"],
            &["show"],
        ] {
            profiles
                .midden(None)
                .arg(flag)
                .arg(selected)
                .args(command)
                .assert()
                .success();
        }
    }
    assert_eq!(state(&profiles), before);
}

#[test]
fn writes_that_touch_only_the_config_need_only_its_flag() {
    for command in [&["prune", "--apply"][..], &["doctor", "--fix"]] {
        let profiles = Profiles::new();
        let mut expected = state(&profiles);
        profiles
            .midden(None)
            .arg("--config")
            .arg(profiles.work_config())
            .args(command)
            .arg("--force")
            .assert()
            .success();

        let mut after = state(&profiles);
        let work: Value = serde_json::from_str(&after.remove(2).unwrap()).unwrap();
        assert_eq!(work["projects"], json!({}), "{command:?}");
        expected.remove(2);
        assert_eq!(after, expected, "{command:?}");
    }
}

#[test]
fn both_path_flags_apply_to_the_selected_profile() {
    let profiles = Profiles::new();
    let before = state(&profiles);
    profiles
        .midden(None)
        .arg("--config")
        .arg(profiles.work_config())
        .arg("--claude-home")
        .arg(&profiles.work)
        .args(["prune", "--transcripts", "--apply", "--force"])
        .assert()
        .success();

    let after = state(&profiles);
    assert_eq!(after[..2], before[..2]);
    let work: Value = serde_json::from_str(after[2].as_ref().unwrap()).unwrap();
    assert_eq!(work["projects"], json!({}));
    assert_eq!(after[3], None);
}
