mod common;

use common::Fixture;
use predicates::str::contains;
use serde_json::json;

const APPLY_COMMANDS: [&[&str]; 3] = [
    &["prune", "--apply"],
    &["prune", "--transcripts", "--apply"],
    &["doctor", "--fix"],
];

/// A fixture with something for every apply command to remove.
fn prunable_fixture() -> (Fixture, std::path::PathBuf) {
    let fx = Fixture::new();
    let live = fx.touch_dir("live");
    fx.write_config(json!({ live: {}, "/no/such/dir": {} }), json!({}));
    let transcript = fx.write_transcript("-no-such-dir", "/no/such/dir");
    (fx, transcript)
}

/// Compared as text, because parsing the result with the same library could
/// hide the difference.
#[test]
fn a_rewrite_keeps_unrelated_decimals() {
    let decimals = [
        "9.802276884360401",
        "9.468657143000001",
        "9.230818300000001",
        "0.1",
        "1.0",
    ];
    for args in APPLY_COMMANDS {
        let (fx, _) = prunable_fixture();
        let raw = std::fs::read_to_string(&fx.config).unwrap();
        let costs = decimals.join(",");
        std::fs::write(
            &fx.config,
            raw.replacen('{', &format!("{{\"costs\":[{costs}],"), 1),
        )
        .unwrap();

        fx.cmd()
            .args(args)
            .arg("--force")
            .current_dir(fx.root.path())
            .assert()
            .success();

        assert!(fx.read_config()["projects"].get("/no/such/dir").is_none());
        let after = std::fs::read_to_string(&fx.config).unwrap();
        let after: String = after.split_whitespace().collect();
        assert!(
            after.contains(&format!("\"costs\":[{costs}]")),
            "{args:?}: {after}"
        );
    }
}

/// Holds this test binary's copy open while `versioned_claude_blocks_every_write`
/// uses it as a stand-in process.
#[test]
#[ignore = "only a stand-in for another test"]
fn stand_in_process() {
    if std::env::var_os("MIDDEN_TEST_STAND_IN").is_some() {
        std::io::copy(&mut std::io::stdin(), &mut std::io::sink()).unwrap();
    }
}

#[test]
fn versioned_claude_blocks_every_write() {
    let install = tempfile::tempdir().unwrap();
    let versions = install.path().join("claude/versions");
    std::fs::create_dir_all(&versions).unwrap();
    let binary = versions.join("9.9.9");
    std::fs::copy(std::env::current_exe().unwrap(), &binary).unwrap();
    // The stand-in exits when its stdin closes, so a failed assertion cannot
    // leave it running.
    let mut command = std::process::Command::new(&binary);
    command
        .args(["--ignored", "--exact", "stand_in_process"])
        .env("MIDDEN_TEST_STAND_IN", "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null());
    let mut claude = loop {
        match command.spawn() {
            // Linux will not run a file that is open for writing, and a process
            // another test starts during the copy inherits it until it execs.
            Err(error) if error.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            result => break result.unwrap(),
        }
    };

    let (fx, transcript) = prunable_fixture();
    let before = fx.read_config();
    for args in APPLY_COMMANDS {
        fx.cmd()
            .args(args)
            .current_dir(fx.root.path())
            .assert()
            .code(2)
            .stderr(contains("a `claude` process is running"));
        assert_eq!(fx.read_config(), before, "{args:?}");
        assert!(transcript.exists(), "{args:?}");
    }

    drop(claude.stdin.take());
    claude.wait().unwrap();
}

#[test]
fn a_command_run_by_claude_code_needs_force_to_write() {
    let (fx, transcript) = prunable_fixture();
    let before = fx.read_config();
    let run = |args: &[&str]| {
        fx.cmd()
            .env("CLAUDE_CODE_CHILD_SESSION", "1")
            .args(args)
            .current_dir(fx.root.path())
            .assert()
    };

    run(&["prune", "--transcripts"]).success();
    run(&["doctor"]).success();
    for args in APPLY_COMMANDS {
        run(args).code(2).stderr(contains("--force"));
        assert_eq!(fx.read_config(), before, "{args:?}");
        assert!(transcript.exists(), "{args:?}");
    }

    run(&["prune", "--transcripts", "--apply", "--force"]).success();
    assert!(!transcript.exists());
    assert_ne!(fx.read_config(), before);
}

/// Hosted runners are the one place known to show midden the full process list.
#[test]
fn an_ordinary_process_list_is_complete() {
    if std::env::var_os("CI").is_none() {
        return;
    }
    let (fx, _) = prunable_fixture();
    let output = fx.cmd().args(["prune", "--apply"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("cannot tell"), "{stderr}");
}
