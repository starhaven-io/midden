mod backup;
mod claude_json;
mod doctor;
mod git;
mod memory;
mod orphans;
mod output;
mod paths;
mod process;
mod prune;
mod safe_io;
mod secrets;
mod show;
mod terminal;
mod transcripts;

use clap::{CommandFactory, Parser, Subcommand};
use clap_complete::Shell;
use colored::control;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Clone, Copy, PartialEq, clap::ValueEnum)]
enum ColorMode {
    Always,
    Auto,
    Never,
}

fn color_override(mode: ColorMode, json: bool) -> Option<bool> {
    match mode {
        ColorMode::Always => Some(true),
        ColorMode::Never => Some(false),
        ColorMode::Auto if json => Some(false),
        ColorMode::Auto => None,
    }
}

#[derive(Parser)]
#[command(
    name = "midden",
    about = "Resolve, audit, visualize, and clean coding-agent context and state",
    version,
    propagate_version = true
)]
struct Cli {
    /// When to use colors: auto, always, never
    #[arg(long, default_value = "auto", global = true)]
    color: ColorMode,

    /// Output as JSON
    #[arg(long, global = true)]
    json: bool,

    /// Path to `~/.claude.json` (default: $CLAUDE_CONFIG_DIR/.claude.json or $HOME/.claude.json)
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,

    /// Path to the Claude user-scope directory (default: $CLAUDE_CONFIG_DIR or $HOME/.claude)
    #[arg(long, global = true, value_name = "PATH")]
    claude_home: Option<PathBuf>,

    /// Path to the Codex user-scope directory (default: $CODEX_HOME or $HOME/.codex)
    #[arg(long, global = true, value_name = "PATH")]
    codex_home: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Garbage-collect dead `projects` entries from ~/.claude.json
    Prune {
        /// Actually remove entries (default is a dry run). With --claude-home, also needs --config;
        /// with --transcripts and --config, also needs --claude-home
        #[arg(long)]
        apply: bool,

        /// Also garbage-collect orphaned transcript artifacts under ~/.claude/projects/
        #[arg(long)]
        transcripts: bool,

        /// Only consider entries under a .claude/worktrees/ path
        #[arg(long = "worktrees-only")]
        worktrees_only: bool,

        /// Override the running-Claude and mass-deletion write gates
        #[arg(long)]
        force: bool,
    },
    /// Hygiene and audit lint for Claude Code configuration
    Doctor {
        /// Target directory (resolves project-scope state for this path)
        #[arg(default_value = ".")]
        path: PathBuf,

        /// Auto-resolve findings marked auto-fixable. With --claude-home, also needs --config
        #[arg(long)]
        fix: bool,

        /// Override the running-Claude and mass-deletion write gates
        #[arg(long)]
        force: bool,

        /// Unmask secret values in the output (dangerous)
        #[arg(long = "show-secrets")]
        show_secrets: bool,
    },
    /// Resolve every config surface for a target directory with provenance
    Show {
        /// Target directory
        #[arg(default_value = ".")]
        path: PathBuf,

        /// Unmask secret values in the output (dangerous)
        #[arg(long = "show-secrets")]
        show_secrets: bool,
    },
    /// Inspect and manage persistent agent memory
    Memory {
        #[command(subcommand)]
        command: MemoryCommand,
    },
    /// Generate shell completions
    Completions {
        /// Shell to generate completions for
        shell: Shell,
    },
}

#[derive(Subcommand)]
enum MemoryCommand {
    /// Show Codex and Claude memory sources for a target directory
    Show {
        /// Target directory
        #[arg(default_value = ".")]
        path: PathBuf,

        /// Provider to inspect
        #[arg(long, value_enum, default_value = "all")]
        provider: memory::ProviderFilter,

        /// Include unrelated and unassociated memory sources
        #[arg(long)]
        all: bool,
    },
}

/// Restore the default SIGPIPE disposition. The Rust runtime ignores SIGPIPE,
/// so `midden ... | head` would otherwise panic with a broken-pipe I/O error
/// once the reader closes; dying of SIGPIPE like any other Unix filter is the
/// contract downstream tools expect.
#[cfg(unix)]
#[expect(
    unsafe_code,
    reason = "restoring the default SIGPIPE disposition requires libc::signal"
)]
fn reset_sigpipe() {
    // SAFETY: installing SIG_DFL registers no handler code, and this runs
    // before any thread or I/O exists.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

#[cfg(not(unix))]
fn reset_sigpipe() {}

fn emit_error(error: &str, json: bool) {
    let safe = secrets::mask_free_text(error);
    if json {
        eprintln!("{}", serde_json::json!({ "error": safe }));
    } else {
        eprintln!("error: {}", terminal::escape(&safe));
    }
}

/// Refuse a write to a path that the one given path flag does not select.
/// Reports may combine profiles, but a write must not change one the user
/// did not name.
fn ensure_writes_stay_in_one_profile(cli: &Cli, env: &paths::Env) -> anyhow::Result<()> {
    let (rewrites_config, deletes_transcripts) = match cli.command {
        Command::Prune {
            apply, transcripts, ..
        } => (apply, apply && transcripts),
        Command::Doctor { fix, .. } => (fix, false),
        _ => (false, false),
    };
    let (given, missing, change) = match (&cli.claude_home, &cli.config) {
        (Some(_), None) if rewrites_config => (
            "--claude-home",
            "--config",
            format!("rewrite {}", env.claude_json.display()),
        ),
        (None, Some(_)) if deletes_transcripts => (
            "--config",
            "--claude-home",
            format!(
                "delete transcripts under {}",
                env.claude_home.join("projects").display()
            ),
        ),
        _ => return Ok(()),
    };
    anyhow::bail!(
        "without {missing}, this could {change}, which {given} does not select. \
         To apply changes, pass both --claude-home and --config"
    )
}

fn main() -> ExitCode {
    reset_sigpipe();
    let cli = Cli::parse();

    if let Some(enabled) = color_override(cli.color, cli.json) {
        control::set_override(enabled);
    }

    let env = match paths::Env::try_new(
        cli.config.clone(),
        cli.claude_home.clone(),
        cli.codex_home.clone(),
    ) {
        Ok(env) => env,
        Err(error) => {
            emit_error(&error.to_string(), cli.json);
            return ExitCode::from(2);
        }
    };

    if let Err(error) = ensure_writes_stay_in_one_profile(&cli, &env) {
        emit_error(&error.to_string(), cli.json);
        return ExitCode::from(2);
    }

    let result = match cli.command {
        Command::Prune {
            apply,
            transcripts,
            worktrees_only,
            force,
        } => prune::run(
            &env,
            prune::Options {
                apply,
                transcripts,
                worktrees_only,
                force,
                json: cli.json,
            },
        ),
        Command::Doctor {
            ref path,
            fix,
            force,
            show_secrets,
        } => doctor::run(
            &env,
            doctor::Options {
                path: path.clone(),
                fix,
                force,
                show_secrets,
                json: cli.json,
            },
        ),
        Command::Show {
            ref path,
            show_secrets,
        } => show::run(
            &env,
            show::Options {
                path: path.clone(),
                show_secrets,
                json: cli.json,
            },
        ),
        Command::Memory {
            command:
                MemoryCommand::Show {
                    ref path,
                    provider,
                    all,
                },
        } => memory::run_show(
            &env,
            memory::ShowOptions {
                path: path.clone(),
                provider,
                include_unassociated: all,
                json: cli.json,
            },
        ),
        Command::Completions { shell } => {
            clap_complete::generate(shell, &mut Cli::command(), "midden", &mut std::io::stdout());
            return ExitCode::SUCCESS;
        }
    };

    match result {
        Ok(code) => code,
        Err(e) => {
            emit_error(&format!("{e:#}"), cli.json);
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_disables_color_in_auto_mode() {
        assert_eq!(color_override(ColorMode::Auto, true), Some(false));
        assert_eq!(color_override(ColorMode::Auto, false), None);
        assert_eq!(color_override(ColorMode::Always, true), Some(true));
        assert_eq!(color_override(ColorMode::Never, false), Some(false));
    }
}
