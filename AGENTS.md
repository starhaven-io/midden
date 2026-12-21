# Agent Instructions for midden

midden is a Rust CLI for resolving, auditing, visualizing, and cleaning the context and state Codex and Claude Code accumulate. Its provider-neutral memory inventory makes generated memories, repository instructions, and session evidence legible with provenance while preserving each provider's native behavior. Its Claude-specific commands resolve layered configuration, audit hygiene, and garbage-collect `~/.claude.json` project entries and orphaned transcript artifacts. It is deliberately *not* another MCP-server-list editor.

## Project overview

- **Language:** Rust; edition and minimum supported version are declared in `Cargo.toml`.
- **Platforms:** macOS and Linux. Windows is unsupported; conditional portability code does not establish Windows support.
- **License:** AGPL-3.0-only.
- **Binary:** one CLI; subcommands `memory show`, `prune`, `doctor`, `show`, plus `completions` for shell completion.
- **Dependencies:** `Cargo.toml` is authoritative. Preserve JSON key order and use anyhow for contextual errors.

## Project-specific notes

### Commands

- `memory show [PATH] [--provider all|codex|claude] [--all]` — inventory Codex and Claude Code instructions, retained memory, and evidence stores through one normalized read-only schema while preserving provider-native loading behavior. The default provider is `all`; `--all` includes unrelated and unassociated sources.
- `prune [--apply] [--transcripts] [--worktrees-only] [--force]` — GC dead `projects` entries from `~/.claude.json`. Dry-run by default; removes only entries whose directory is provably absent. `--transcripts` additionally cleans orphaned session artifacts under `~/.claude/projects/` by deriving cwd from JSONL heads, never from lossy slugs. A directory is dead only when its name is also Claude Code's encoding of that cwd, because a moved session keeps its first cwd. `--apply` backs up then writes `.claude.json`; transcript deletion deliberately does not create backups. `--worktrees-only` restricts to `.claude/worktrees/` paths; `--force` overrides the write gates.
- `doctor [PATH] [--fix] [--force] [--show-secrets]` — emit structured `Finding { id, severity, location, message, suggested_fix, auto_fixable }`. `--fix` applies the `auto_fixable` findings under the same write gates and backup + atomic-write discipline as prune (only `orphaned-project` is auto-fixable). See the README for the full check list.
- `show [PATH] [--show-secrets]` — resolve every config surface for a directory with provenance: settings (with shadow/merge tags), every contributing `CLAUDE.md`, skills, commands, subagents, hooks, MCP servers (user/local/project/managed — local being the per-project `mcpServers` map inside `~/.claude.json`), worktrees.

Global flags: `--json` (machine output; disables color), `--color auto|always|never`, `--config <PATH>` (override `$CLAUDE_CONFIG_DIR/.claude.json` / `~/.claude.json`), `--claude-home <PATH>` (override `$CLAUDE_CONFIG_DIR` / `~/.claude`), `--codex-home <PATH>` (override `$CODEX_HOME` / `~/.codex`). Path overrides support relocated state and isolated integration fixtures. A write to the path that a lone `--config` or `--claude-home` does not select is refused (`ensure_writes_stay_in_one_profile` in `main.rs`); a new write path must be added there.

### Gotchas

- `~/.claude.json` is the central, live file Claude Code rewrites constantly — the highest-stakes thing midden touches. All mutations go through write gates → load → backup → unchanged check → atomic write.
- Orphan detection is existence-only (`fs::metadata`): only `NotFound` / `NotADirectory` (or an existing non-directory) count as provably absent — any other stat failure (permission denied, I/O error, dead mount) means "can't tell" and the entry is kept. A missing volume directory under a volume root (`/Volumes`, `/mnt`, `/media`, …) also stats as `NotFound` but means "not mounted", so `orphans::unmounted_volume` is consulted before `provably_absent` counts a path as dead. It walks the path the way the kernel resolves it, through symlinks and `..`, and stops at the first missing component, so an alias of a project on an unplugged disk is kept too while a path that is missing before any volume root is dead. "Not visible on this host" ≠ "dead", which is why the mass-deletion gate also exists; entries kept for an unmounted volume still count as missing there.
- `git.rs` shells out; treat `None` as "can't tell" (not a repo / no git), never as "false".
- Integration tests isolate `HOME`, `XDG_CONFIG_HOME`, and `GIT_CONFIG_NOSYSTEM` so a developer's global gitignore can't sway doctor's git checks — preserve that in `tests/common/mod.rs`.

### CI workflows (`.github/workflows/`)

`ci.yml` (conventional-commit check, fleet guard, a path-routed matrix of lint, test on Linux/Linux-ARM/macOS, MSRV, and coverage to Codecov, plus link check, zizmor, and pinprick when their paths change; every job feeds the always-run `conclusion` aggregate); `release.yml` (manual dispatch: Rust tests on every shipped target, cross-platform signed + notarized binaries, build-provenance attestation, crates.io publish via OIDC, Homebrew cask bump); `codeql.yml`, `zizmor.yml`, `pinprick-audit.yml` (dogfood), `link-check.yml`, `fleet-guard.yml`; `cargo-deny.yml` (Monday scheduled/dispatch advisory drift scan that opens or updates a tracking issue when the result flips). Third-party actions are SHA-pinned and workflows are least-privilege (`permissions: {}` at the top, granted per-job). `release.yml` deliberately omits shell `-x` so secrets don't leak into public logs.

### Dependency automation

Dependency automation is split between two fleet-rendered configs. `.github/dependabot.yml` owns Cargo manifests and GitHub Actions. `renovate.json` extends the shared preset at a pinned `local>starhaven-io/.github:renovate-config#<fleet-release>` reference and owns what no Dependabot ecosystem covers: the `rust-toolchain.toml` channel and the prebuilt tool release URLs and SHA-256 pins in `ci.yml` and `cargo-deny.yml`.

Keep the `cargo-deny` pins in `ci.yml` and `cargo-deny.yml` aligned; script tests enforce equality and Renovate groups their updates. Confirm hosted dependency automation liveness in Mend's run log when investigating missing updates; the pull request list alone cannot distinguish inactivity from failure.

Never drop the `#<fleet-release>` tag or point the reference at a branch: an unpinned preset lets hub `main` change dependency behavior here with no review. Each fleet release moves the pin in a fleet-sync pull request, and validation does not resolve the reference, so a green `renovate-config-validator` run says nothing about whether the tag exists or contains the preset.

## Repository structure

- `main.rs` — clap CLI definition and dispatch.
- `prune.rs` — prune command.
- `doctor.rs` — doctor command: the `Finding` lint and its checks.
- `show.rs` — show command. `resolve_settings` is the single source of truth for settings precedence + provenance.
- `orphans.rs` — orphan detection and the mass-deletion heuristic and gate (`looks_like_wrong_host`, `ensure_not_wrong_host`), shared by `prune --apply` and `doctor --fix`.
- `transcripts.rs` — transcript cwd derivation and artifact cleanup under `~/.claude/projects/`; deletes only `*.jsonl` and UUID session dirs, never `memory/`.
- `claude_json.rs` — read/render `~/.claude.json` (preserving key order and decimal values) and `ClaudeJson::save`, the only way to write it.
- `paths.rs` — user/project/managed path helpers and JSON path presentation. Managed system paths are deliberately not overridable; discovery is tested with local unit fixtures.
- `backup.rs` — timestamped sibling copy taken before any write.
- `process.rs` — the running-`claude` write gate shared by `prune --apply` and `doctor --fix`, and the process detection behind it.
- `secrets.rs` — sensitive-key detection (`key_looks_sensitive`) and masking (`mask`, `mask_value`).
- `git.rs` — tracked/ignored checks and repository/common-directory identities via Git; unresolved queries return `None`.
- `memory/` — provider-neutral inventory and provider-specific discovery.
- `safe_io.rs` — bounded regular-file reads.
- `output.rs` / `terminal.rs` — size and walk-error formatting and safe terminal presentation.

Tests: command integration tests in `tests/`, shared fixtures in `tests/common/mod.rs`, unit modules in `src/`, and release/CI contract tests in `scripts/tests/`. Preserve paired Codex/Claude fixtures and exercise commands through their public CLI when checking output behavior.

### Settings precedence (the `show` model)

`settings.json`, highest scope to lowest: **Managed → Local → Project → User**. Scalars: highest scope wins, lower contributions are tagged `shadowed`. Arrays: concatenate + dedupe across all scopes (no shadowing). This mirrors Claude Code's documented behavior — arrays merge, scalars override, objects deep-merge — and Managed cannot be overridden. `resolve_settings` in `show.rs` is the single source of truth; keep it so.

There is **no** "command-line args" settings scope — the `Scope` enum is exactly `User | Project | Local | Managed`.

### CLAUDE.md handling

CLAUDE.md does **not** follow settings precedence. Applicable files within the provider size limit load together; midden does a no-precedence merge and runs a heuristic contradiction-detection pass instead of picking a winner. The one ordering exception: `CLAUDE.local.md` loads after `CLAUDE.md` in the same directory.

## Safety / do-not-touch rules

- **Read-only by default.** Mutation requires an explicit flag (`--apply` / `--fix`).
- **Backup before every write.** `backup::timestamped_copy` writes a `.bak-YYYYMMDD-HHMMSS` sibling (suffix-bumped on a same-second collision) before any mutation.
- **Transcript deletion is the backup exception.** `prune --transcripts --apply` deletes append-only `*.jsonl` logs and UUID session artifact dirs without making `.bak` copies, because backing up hundreds of MB defeats GC. It never deletes `memory/` and still uses dry-run, running-`claude`, and mass-deletion gates.
- **Atomic writes.** `ClaudeJson::save` streams to a temp sibling, fsyncs, re-reads the target, then renames over it — never an in-place truncating write of `~/.claude.json`. The temp mirrors the target's file mode (owner-only `0600` for new files) so a rewrite never broadens permissions on a credential-bearing file; backups are clamped to `0600` likewise.
- **Running-`claude` gate.** Refuses to write while a `claude` process runs (Claude Code rewrites the file live), or when the process list is incomplete, as in a sandbox, and so cannot rule one out. `--force` overrides.
- **Mass-deletion gate.** `prune --apply` and `doctor --fix` refuse to prune when ≥90% of a non-trivial `projects` map resolves missing (entries kept for an unmounted volume included) — that usually means the wrong host or an unmounted volume, not real orphans. `--force` overrides.
- **Conservative deletion.** Removes only entries whose directory is provably absent; never guesses from value contents. Apply loads and re-derives after the running-`claude` gate, and `ClaudeJson::save` refuses if the file changed since that load, `--force` included. This narrows the race with concurrent writers but does not close it: a save that lands between the last check and the rename is overwritten.
- **Mask secrets by default.** Sensitive-named keys (`token`, `secret`, `password`, `apikey`, `auth`, `credential`, …) have their string values masked — including strings nested in arrays/objects under such a key. `--show-secrets` opts out.
- `doctor`'s `Error`-severity secret findings (`secret-in-committed-settings`, `secret-in-committed-mcp`, `secret-in-malformed-config`) are suppressed for git-ignored files.
- **`--json` on every command** for CI/scripting.

## Required checks

`rust-toolchain.toml` pins CI and rustup-based workstations to the reviewed
stable toolchain. Homebrew's standalone Rust does not honor that file, so verify
`rustc --version` matches its `channel` before running the required checks.

Script contract tests execute local shell/JSON payload builders and require the Ruby version in `.ruby-version`, Bundler, Bash, Git, and `jq`. Run `bundle install` once, then `bundle exec ruby scripts/test.rb`. They mock API calls and do not publish. The fleet-managed Codecov uploader requires Python 3.

`just` recipes (raw command in parens):
- `just build` / `just test` (`cargo build --locked` / `cargo test --locked`)
- `just clippy` — `cargo clippy --locked --all-targets -- -D warnings` (zero warnings required)
- `just fmt` / `just fmt-check` — rustfmt, 2024 style edition (`rustfmt.toml`)
- `just typos`, `just deny` (`cargo deny check`), `just lychee`, `just audit` (zizmor)
- `just check` — run all local checks, including script tests; missing tools make the gate fail.
- Errors: anyhow throughout (`Result`, `.with_context`, `bail!`). Flat modules, except the per-provider `memory/` tree.
  Comments explain *why*, not *what*.

### Exit codes

`0` clean / successful apply · `1` doctor found an `Error`-severity finding · `2` error (bad input, missing file, or a write blocked by a gate).

<!-- fleet:block commit-and-pr-conventions -->

## Commit and PR conventions

- Conventional Commits: `type(scope): description`. Valid types: `feat`,
  `fix`, `docs`, `style`, `refactor`, `perf`, `test`, `build`, `ci`, `chore`.
  Mark a breaking change with `!` before the colon (`feat!:`,
  `feat(scope)!:`).
- Commits require DCO sign-off. Make all commits with `git commit -s` (enforced
  by the `.githooks/commit-msg` hook; run `just install-hooks` once per clone).
- Do not identify an AI tool or model as an author, co-author, committer, or
  signatory of a commit. Do not name an AI tool or model in `Co-authored-by`,
  `Assisted-by`, `Co-developed-by`, `Generated-by`, or similar trailers. Human
  `Co-authored-by` trailers are allowed.
- Never commit directly to `main`; create a feature branch and open a PR.
- PR descriptions should contain a concise summary of changes. Do not add a
  standalone test-plan section or checklists.
- When AI/LLM was used to generate or assist with a pull request, the initial
  PR description must end with exactly one unformatted line as the last line of
  the PR body: `AI disclosure: <model> with <how the output was verified>.`
  This is PR body text, not a commit trailer. Omit the line when no AI/LLM was
  used.
- Name the model with the name and version its vendor uses. Do not also name a
  tool or harness unless the harness is the only identifier. Do not describe
  what the AI did.
- Do not format the disclosure as a heading, bullet, bold label, or horizontal
  rule, and do not add a promotional "generated with" footer.
- Keep each prose paragraph in a PR description on one source line. Do not
  hard-wrap PR body prose like a commit message; preserve intentional Markdown
  line breaks in lists, code blocks, and other structured content.
- Comments must earn their keep: a comment states a constraint or rationale the
  code cannot express. Never add comments that narrate what the code does,
  restate names, or explain a change to its reviewer.

<!-- fleet:end -->
