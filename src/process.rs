use anyhow::{Result, bail};
use std::ffi::{OsStr, OsString};
use std::path::Path;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

/// What the process list says about Claude Code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaudeActivity {
    Running,
    NotRunning,
    /// The list hides other processes, so finding no Claude proves nothing.
    Unknown,
}

/// The write gate: refuse unless Claude Code is known not to be running.
/// `live_state` names what a running session could change.
pub fn ensure_claude_not_running(
    force: bool,
    scan: impl FnOnce() -> ClaudeActivity,
    live_state: &str,
) -> Result<()> {
    if force {
        return Ok(());
    }
    match scan() {
        ClaudeActivity::NotRunning => Ok(()),
        ClaudeActivity::Running => bail!(
            "a `claude` process is running — quit it first, or pass --force \
             ({live_state})"
        ),
        ClaudeActivity::Unknown => bail!(
            "cannot tell whether Claude Code is running, because other processes are hidden \
             from midden (usual inside a sandbox). Run midden outside the sandbox, or quit \
             Claude Code and pass --force ({live_state})"
        ),
    }
}

pub fn claude_activity() -> ClaudeActivity {
    let Ok(mut sys) = System::new() else {
        return ClaudeActivity::Unknown;
    };
    sys.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing()
            .with_cmd(UpdateKind::Always)
            .with_exe(UpdateKind::Always),
    );
    let me = std::process::id();
    let visible = |pid| sys.process(Pid::from_u32(pid)).is_some();
    classify(
        has_claude_process(
            sys.processes().values().map(|process| {
                (
                    process.pid().as_u32(),
                    process.name(),
                    process.cmd(),
                    process.exe(),
                )
            }),
            me,
        ),
        // A sandboxed macOS process still gets every PID, but sysinfo drops
        // those it may not inspect. launchd is always there to be seen. Linux
        // has no such marker: PID 1 can be hidden from a user whose own
        // processes are all listed.
        visible(me) && (!cfg!(target_os = "macos") || visible(1)),
        // Claude Code sets this for the commands and hooks it runs. Its Linux
        // sandbox has a process namespace that looks like any container's.
        std::env::var_os("CLAUDE_CODE_CHILD_SESSION").is_some(),
    )
}

fn classify(found: bool, list_is_complete: bool, started_by_claude: bool) -> ClaudeActivity {
    if found {
        ClaudeActivity::Running
    } else if list_is_complete && !started_by_claude {
        ClaudeActivity::NotRunning
    } else {
        ClaudeActivity::Unknown
    }
}

type ProcessInfo<'a> = (u32, &'a OsStr, &'a [OsString], Option<&'a Path>);

fn has_claude_process<'a>(processes: impl IntoIterator<Item = ProcessInfo<'a>>, me: u32) -> bool {
    processes
        .into_iter()
        .any(|(pid, name, cmd, exe)| pid != me && is_claude(name, cmd, exe))
}

/// A native install runs as `claude`, or under its version number when the
/// binary in `claude/versions/` is run directly. An npm install runs under
/// `node` or `bun` with the `claude` script as its argument, and macOS keeps
/// the interpreter's name even when Claude Code sets its process title. No
/// other argument is inspected: editors and shells often mention "claude" in
/// their arguments, and they must not trip the safety gate.
fn is_claude(name: &OsStr, cmd: &[OsString], exe: Option<&Path>) -> bool {
    let claude_name = |value: &OsStr| {
        value
            .to_str()
            .is_some_and(|v| v == "claude" || v == "claude-code")
    };
    let claude_program = |program: &Path| {
        program.file_name().is_some_and(claude_name)
            || program
                .parent()
                .is_some_and(|parent| parent.ends_with("claude/versions"))
            || program
                .components()
                .any(|component| component.as_os_str() == "ClaudeCode.app")
    };
    if claude_name(name)
        || exe.is_some_and(claude_program)
        || cmd.first().map(Path::new).is_some_and(claude_program)
    {
        return true;
    }
    if !name
        .to_str()
        .is_some_and(|name| name == "node" || name == "bun")
    {
        return false;
    }
    cmd.iter()
        .skip(1)
        .find(|argument| !argument.to_string_lossy().starts_with('-'))
        .is_some_and(|script| {
            Path::new(script).file_name().is_some_and(claude_name)
                || script
                    .to_string_lossy()
                    .contains("/@anthropic-ai/claude-code/")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(arguments: &[&str]) -> Vec<OsString> {
        arguments.iter().map(OsString::from).collect()
    }

    #[test]
    fn process_matching_is_exact_and_ignores_self() {
        let me = 7;
        let none = cmd(&[]);
        assert!(!has_claude_process([], me));
        assert!(!has_claude_process(
            [(me, OsStr::new("claude"), none.as_slice(), None)],
            me
        ));
        assert!(!has_claude_process(
            [(8, OsStr::new("claude-editor"), none.as_slice(), None)],
            me
        ));
        assert!(has_claude_process(
            [(8, OsStr::new("claude"), none.as_slice(), None)],
            me
        ));
        assert!(has_claude_process(
            [(8, OsStr::new("claude-code"), none.as_slice(), None)],
            me
        ));
    }

    #[test]
    fn node_hosted_claude_is_matched_by_its_script() {
        assert!(is_claude(
            OsStr::new("node"),
            &cmd(&["node", "/opt/homebrew/bin/claude"]),
            None
        ));
        assert!(is_claude(
            OsStr::new("node"),
            &cmd(&[
                "node",
                "--no-warnings",
                "/x/node_modules/@anthropic-ai/claude-code/cli.js"
            ]),
            None
        ));
        assert!(is_claude(
            OsStr::new("bun"),
            &cmd(&["bun", "/x/bin/claude"]),
            None
        ));
        assert!(!is_claude(
            OsStr::new("node"),
            &cmd(&["node", "server.js"]),
            None
        ));
        assert!(!is_claude(
            OsStr::new("node"),
            &cmd(&["node", "/usr/local/bin/claude-editor"]),
            None
        ));
        assert!(!is_claude(
            OsStr::new("vim"),
            &cmd(&["vim", "/x/node_modules/@anthropic-ai/claude-code/cli.js"]),
            None
        ));
    }

    #[test]
    fn versioned_native_claude_is_matched_by_its_program() {
        let version = OsStr::new("2.1.354");
        let installed = "/Users/me/.local/share/claude/versions/2.1.354";
        let app = "/Users/me/.local/share/claude/ClaudeCode.app/Contents/MacOS/host";

        assert!(is_claude(version, &cmd(&[]), Some(Path::new(installed))));
        assert!(is_claude(version, &cmd(&[installed, "--resume"]), None));
        assert!(is_claude(version, &cmd(&["claude"]), None));
        assert!(is_claude(
            OsStr::new("host"),
            &cmd(&[]),
            Some(Path::new(app))
        ));

        for other in [
            "/Users/me/.local/share/node/versions/2.1.354",
            "/Users/me/claude/versions/2.1.354/bin/tool",
            "/Users/me/claude/target/debug/server",
        ] {
            assert!(
                !is_claude(version, &cmd(&[other, installed]), Some(Path::new(other))),
                "{other}"
            );
        }
    }

    #[test]
    fn an_incomplete_process_list_is_not_proof_of_absence() {
        use ClaudeActivity::{NotRunning, Running, Unknown};

        assert_eq!(classify(false, true, false), NotRunning);
        assert_eq!(classify(false, false, false), Unknown);
        assert_eq!(classify(false, true, true), Unknown);
        for list_is_complete in [false, true] {
            assert_eq!(classify(true, list_is_complete, false), Running);
        }
    }

    #[test]
    fn the_gate_refuses_unless_claude_is_known_to_be_absent() {
        let gate = |activity| {
            ensure_claude_not_running(false, || activity, "live state")
                .map_err(|error| error.to_string())
        };

        assert_eq!(gate(ClaudeActivity::NotRunning), Ok(()));
        assert_eq!(
            gate(ClaudeActivity::Running).unwrap_err(),
            "a `claude` process is running — quit it first, or pass --force (live state)"
        );
        let unknown = gate(ClaudeActivity::Unknown).unwrap_err();
        assert!(unknown.contains("cannot tell"), "{unknown}");
        assert!(unknown.contains("--force"), "{unknown}");
        assert!(
            ensure_claude_not_running(true, || panic!("must not scan when forced"), "").is_ok()
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_process_names_do_not_panic_or_match() {
        use std::os::unix::ffi::OsStrExt;

        assert!(!is_claude(
            OsStr::from_bytes(b"claude\xff"),
            &cmd(&[]),
            None
        ));
    }
}
