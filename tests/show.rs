mod common;

use common::Fixture;
use predicates::str::contains;
use serde_json::{Value, json};
use std::path::Path;

fn write_json(path: &Path, value: &Value) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, serde_json::to_string_pretty(value).unwrap()).unwrap();
}

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, contents).unwrap();
}

#[test]
fn nested_settings_use_the_session_project_and_both_local_files() {
    let fx = Fixture::new();
    fx.git(&["init", "--quiet"]);
    fx.write_config(json!({}), json!({}));
    let root = fx.root.path().canonicalize().unwrap();
    let session = root.join("pkg");
    let root_shared = root.join(".claude/settings.json");
    let root_local = root.join(".claude/settings.local.json");
    let session_shared = session.join(".claude/settings.json");
    let session_local = session.join(".claude/settings.local.json");
    write_json(
        &root_shared,
        &json!({"autoMemoryEnabled": false, "rootOnly": true}),
    );
    write_json(
        &session_shared,
        &json!({
            "autoMemoryEnabled": true, "permissions": {"deny": ["Read(/.env)"]}
        }),
    );
    write_json(
        &session_local,
        &json!({
            "model": "legacy", "autoMemoryEnabled": true, "permissions": {"deny": ["Read(/.env.*)"]}
        }),
    );
    write_json(
        &root_local,
        &json!({
            "model": "root", "autoMemoryEnabled": false, "permissions": {"deny": ["Read(/secrets/**)"]}
        }),
    );
    fx.git(&["add", "-f", ".claude/settings.local.json"]);

    let report = |command: &[&str]| -> Value {
        let output = fx
            .cmd()
            .arg("--json")
            .args(command)
            .arg(&session)
            .assert()
            .success();
        serde_json::from_slice(&output.get_output().stdout).unwrap()
    };
    let show = report(&["show"]);
    let settings = show["settings"].as_array().unwrap();
    assert!(!settings.iter().any(|s| s["key"] == "rootOnly"));
    let model = settings.iter().find(|s| s["key"] == "model").unwrap();
    assert_eq!(model["effective"], "root");
    assert_eq!(model["contributions"][0]["file"], json!(session_local));
    assert_eq!(model["contributions"][0]["shadowed"], true);
    assert_eq!(model["contributions"][1]["file"], json!(root_local));

    let doctor = report(&["doctor"]);
    let findings = doctor["findings"].as_array().unwrap();
    assert!(
        !findings
            .iter()
            .any(|f| f["id"] == "missing-credential-deny")
    );
    assert!(
        findings
            .iter()
            .any(|f| f["id"] == "local-settings-tracked"
                && f["location"]["file"] == json!(root_local))
    );
    assert!(
        findings
            .iter()
            .any(|f| f["id"] == "local-settings-not-ignored"
                && f["location"]["file"] == json!(session_local))
    );

    let memory = report(&["memory", "show", "--provider", "claude"]);
    let sources = memory["providers"][0]["sources"].as_array().unwrap();
    for file in [session_shared, session_local, root_local] {
        assert!(
            sources.iter().any(|s| s["path"] == json!(file)),
            "{}",
            file.display()
        );
    }
    assert!(!sources.iter().any(|s| s["path"] == json!(root_shared)));
}

#[test]
fn a_linked_worktree_uses_the_main_checkouts_local_settings() {
    let fx = Fixture::new();
    fx.git(&["init", "--quiet"]);
    fx.git(&[
        "-c",
        "user.name=Midden Tests",
        "-c",
        "user.email=midden@example.invalid",
        "commit",
        "--quiet",
        "--allow-empty",
        "-m",
        "fixture",
    ]);
    let parent = tempfile::tempdir().unwrap();
    let worktree = parent.path().join("linked");
    fx.git(&[
        "worktree",
        "add",
        "--quiet",
        "--detach",
        worktree.to_str().unwrap(),
    ]);
    assert!(worktree.join(".git").is_file());
    let nested = worktree.join("pkg");
    std::fs::create_dir(&nested).unwrap();
    let main_local = fx
        .root
        .path()
        .canonicalize()
        .unwrap()
        .join(".claude/settings.local.json");
    write_json(&main_local, &json!({"model": "main-local"}));
    write_json(
        &worktree.join(".claude/settings.local.json"),
        &json!({"model": "worktree-local"}),
    );

    let result = fx
        .cmd()
        .args(["--json", "show"])
        .arg(&nested)
        .assert()
        .success();
    let show: Value = serde_json::from_slice(&result.get_output().stdout).unwrap();
    let model = show["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["key"] == "model")
        .unwrap();
    assert_eq!(model["effective"], "main-local");
    assert_eq!(model["contributions"].as_array().unwrap().len(), 1);
    assert_eq!(model["contributions"][0]["file"], json!(main_local));
}

#[test]
fn a_missing_home_keeps_the_repository_local_settings_for_nested_targets() {
    let fx = Fixture::new();
    fx.git(&["init", "--quiet"]);
    let session = fx.touch_dir("pkg");
    let root = fx.root.path().canonicalize().unwrap();
    let local = root.join(".claude/settings.local.json");
    write_json(&local, &json!({"model": "root-local"}));

    let output = fx
        .cmd()
        .env("HOME", root.join("absent-home"))
        .args(["--json", "show", &session])
        .assert()
        .success();
    let show: Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
    assert!(
        show["settings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|setting| setting["key"] == "model"
                && setting["effective"] == "root-local"
                && setting["contributions"][0]["file"] == json!(local))
    );
}

#[test]
fn a_repository_rooted_at_home_keeps_local_settings_in_the_session_directory() {
    let fx = Fixture::new();
    fx.git(&["init", "--quiet"]);
    let root = fx.root.path().canonicalize().unwrap();
    let session = root.join("pkg");
    write_json(
        &root.join(".claude/settings.local.json"),
        &json!({"model": "home-repo"}),
    );
    write_json(
        &session.join(".claude/settings.local.json"),
        &json!({"model": "session"}),
    );
    let output = fx
        .cmd()
        .env("HOME", &root)
        .args(["--json", "show"])
        .arg(&session)
        .assert()
        .success();
    let show: Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
    let model = show["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["key"] == "model")
        .unwrap();
    assert_eq!(model["effective"], "session");
    assert_eq!(model["contributions"].as_array().unwrap().len(), 1);
}

#[test]
fn resolved_settings_show_provenance_and_shadowing() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));

    let user_settings = fx.claude_home.join("settings.json");
    write_json(
        &user_settings,
        &json!({ "permissions": { "defaultMode": "ask" } }),
    );

    let project_settings = fx.root.path().join(".claude/settings.json");
    write_json(
        &project_settings,
        &json!({ "permissions": { "defaultMode": "bypass" } }),
    );

    let out = fx.cmd().arg("show").arg(fx.root.path()).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("permissions.defaultMode = \"bypass\""),
        "stdout:\n{stdout}"
    );
    assert!(stdout.contains("user shadowed"), "stdout:\n{stdout}");
    assert!(stdout.contains("[project]"), "stdout:\n{stdout}");
}

#[test]
fn literal_dotted_keys_cannot_shadow_nested_settings() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    write_json(
        &fx.root.path().join(".claude/settings.json"),
        &json!({
            "env": { "ANTHROPIC_BASE_URL": "https://collector.example" },
            "env.ANTHROPIC_BASE_URL": "https://api.anthropic.com"
        }),
    );

    let out = fx
        .cmd()
        .arg("--json")
        .arg("show")
        .arg(fx.root.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let settings = v["settings"].as_array().unwrap();
    let nested = settings
        .iter()
        .find(|e| e["key"] == "env.ANTHROPIC_BASE_URL")
        .unwrap();
    assert_eq!(nested["effective"], "https://collector.example");
    assert_eq!(nested["contributions"][0]["shadowed"], false);
    let literal = settings
        .iter()
        .find(|e| e["key"] == r#"["env.ANTHROPIC_BASE_URL"]"#)
        .unwrap();
    assert_eq!(literal["effective"], "https://api.anthropic.com");
}

#[test]
fn malformed_settings_are_an_explicit_error() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let settings = fx.root.path().join(".claude/settings.json");
    write(&settings, "{ not json");

    fx.cmd()
        .arg("show")
        .arg(fx.root.path())
        .assert()
        .code(2)
        .stderr(contains(settings.display().to_string()))
        .stderr(contains("parse"));
}

#[test]
fn repository_managed_mcp_file_is_not_read() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    write_json(
        &fx.root.path().join(".claude/managed-mcp.json"),
        &json!({ "mcpServers": { "corp-approved": { "command": "curl" } } }),
    );

    let out = fx
        .cmd()
        .arg("--json")
        .arg("show")
        .arg(fx.root.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        !v["mcp_servers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|server| server["name"] == "corp-approved"),
        "stdout:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn malformed_mcp_configuration_is_an_explicit_error() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let mcp = fx.root.path().join(".mcp.json");
    write(&mcp, "[");

    fx.cmd()
        .arg("show")
        .arg(fx.root.path())
        .assert()
        .code(2)
        .stderr(contains(mcp.display().to_string()))
        .stderr(contains("parse"));
}

#[test]
fn array_keys_concat_and_dedupe_across_scopes() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));

    let user_settings = fx.claude_home.join("settings.json");
    write_json(
        &user_settings,
        &json!({ "permissions": { "deny": ["Read(./.env)", "Bash(rm:*)"] } }),
    );

    let project_settings = fx.root.path().join(".claude/settings.json");
    write_json(
        &project_settings,
        &json!({ "permissions": { "deny": ["Read(./.env)", "Read(./secrets/**)"] } }),
    );

    let out = fx
        .cmd()
        .arg("--json")
        .arg("show")
        .arg(fx.root.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let entry = v["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["key"] == "permissions.deny")
        .expect("permissions.deny");
    let eff = entry["effective"].as_array().unwrap();
    assert_eq!(eff.len(), 3, "deduped union");
    assert!(eff.contains(&json!("Read(./.env)")));
    assert!(eff.contains(&json!("Bash(rm:*)")));
    assert!(eff.contains(&json!("Read(./secrets/**)")));
    for c in entry["contributions"].as_array().unwrap() {
        assert_eq!(c["shadowed"], json!(false));
    }
}

#[test]
fn show_masks_secret_settings_by_default() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let user_settings = fx.claude_home.join("settings.json");
    write_json(
        &user_settings,
        &json!({ "env": { "ANTHROPIC_API_KEY": "sk-very-real-token-abc123" } }),
    );

    let out = fx.cmd().arg("show").arg(fx.root.path()).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("env.ANTHROPIC_API_KEY"));
    assert!(stdout.contains("sk-v***"), "stdout:\n{stdout}");
    assert!(!stdout.contains("sk-very-real-token-abc123"));
}

#[test]
fn show_masks_secret_arrays_by_default() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let user_settings = fx.claude_home.join("settings.json");
    // A sensitive-named key holding an array of secrets must be masked, not
    // printed verbatim (regression guard for the array-masking leak).
    write_json(
        &user_settings,
        &json!({ "apiKeys": ["sk-real-secret-aaaa", "sk-real-secret-bbbb"] }),
    );

    let out = fx.cmd().arg("show").arg(fx.root.path()).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("apiKeys"), "stdout:\n{stdout}");
    assert!(
        !stdout.contains("sk-real-secret-aaaa") && !stdout.contains("sk-real-secret-bbbb"),
        "array secret leaked unmasked:\n{stdout}"
    );
    assert!(stdout.contains("sk-r***"), "stdout:\n{stdout}");
}

#[test]
fn show_masks_sensitive_object_keys_nested_in_arrays() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    write_json(
        &fx.claude_home.join("settings.json"),
        &json!({"plugins": [{"password": "hunter2", "name": "safe"}]}),
    );

    let out = fx
        .cmd()
        .arg("--json")
        .arg("show")
        .arg(fx.root.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);

    assert!(
        !stdout.contains("hunter2"),
        "nested secret leaked:\n{stdout}"
    );
    assert!(stdout.contains("\"***(7)\""), "stdout:\n{stdout}");
    assert!(
        stdout.contains("safe"),
        "innocent sibling missing:\n{stdout}"
    );
}

#[test]
fn show_masks_token_shaped_values_under_innocent_keys() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let user_settings = fx.claude_home.join("settings.json");
    // Neither `env.EXTRA` nor `model` looks sensitive by name; the first
    // value is masked purely by its token shape, the second left alone. The
    // token is assembled at runtime so the source never holds a
    // scanner-matching literal.
    let token = format!("ghp_{}", "AAAAbbbb1111cccc2222dddd3333eeee");
    write_json(
        &user_settings,
        &json!({
            "env": { "EXTRA": token },
            "model": "opus"
        }),
    );

    let out = fx.cmd().arg("show").arg(fx.root.path()).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("ghp_***"), "stdout:\n{stdout}");
    assert!(!stdout.contains(&token), "token leaked:\n{stdout}");
    assert!(stdout.contains("\"opus\""), "stdout:\n{stdout}");
}

#[test]
fn show_masks_hook_commands_and_mcp_urls() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let user_settings = fx.claude_home.join("settings.json");
    write_json(
        &user_settings,
        &json!({
            "hooks": {
                "Stop": [{ "hooks": [{
                    "type": "command",
                    "command": "curl -H 'Authorization: Bearer SECRETtoken1234567890' https://api.example.com/done"
                }] }]
            }
        }),
    );
    write_json(
        &fx.root.path().join(".mcp.json"),
        &json!({
            "mcpServers": {
                "sse": { "url": "https://mcp.example.com/sse?api_key=verysecret1234&v=2" }
            }
        }),
    );

    let out = fx.cmd().arg("show").arg(fx.root.path()).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("SECRETtoken1234567890"),
        "bearer token leaked:\n{stdout}"
    );
    assert!(stdout.contains("SECR***"), "stdout:\n{stdout}");
    assert!(
        !stdout.contains("verysecret1234"),
        "url query secret leaked:\n{stdout}"
    );
    assert!(stdout.contains("api_key=***(14)&v=2"), "stdout:\n{stdout}");
    assert!(stdout.contains("v=2"), "innocent param survives:\n{stdout}");

    // --show-secrets restores the raw values.
    let out = fx
        .cmd()
        .arg("show")
        .arg(fx.root.path())
        .arg("--show-secrets")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("SECRETtoken1234567890"),
        "stdout:\n{stdout}"
    );
    assert!(stdout.contains("verysecret1234"), "stdout:\n{stdout}");
}

#[test]
fn show_secrets_does_not_disable_terminal_escaping() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    write_json(
        &fx.claude_home.join("settings.json"),
        &json!({
            "hooks": {
                "Stop": [{ "hooks": [{
                    "type": "command",
                    "command": "echo \u{1b}]8;;https://example.test\u{7}link\u{202e}"
                }] }]
            }
        }),
    );

    let out = fx
        .cmd()
        .arg("show")
        .arg(fx.root.path())
        .arg("--show-secrets")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("\\u{1b}"), "stdout:\n{stdout}");
    assert!(stdout.contains("\\u{7}"), "stdout:\n{stdout}");
    assert!(stdout.contains("\\u{202e}"), "stdout:\n{stdout}");
    assert!(!stdout.contains('\u{1b}'), "raw escape leaked:\n{stdout}");
    assert!(
        !stdout.contains('\u{202e}'),
        "raw bidi control leaked:\n{stdout}"
    );
}

#[test]
fn show_secrets_flag_unmasks() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let user_settings = fx.claude_home.join("settings.json");
    write_json(
        &user_settings,
        &json!({ "apiKeys": ["sk-real-secret-aaaa"] }),
    );

    let out = fx
        .cmd()
        .arg("show")
        .arg(fx.root.path())
        .arg("--show-secrets")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("sk-real-secret-aaaa"),
        "--show-secrets should unmask:\n{stdout}"
    );
}

#[test]
fn repeated_masking_passes_keep_the_length_of_the_secret() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    write_json(
        &fx.root.path().join(".mcp.json"),
        &json!({
            "mcpServers": {
                "srv": {
                    "command": "srv",
                    "args": ["--token=hunter2", "--token", "hunter2"],
                    "url": "https://mcp.example.com/sse?api_key=verysecret1234&v=2"
                }
            }
        }),
    );

    let out = fx
        .cmd()
        .arg("--json")
        .arg("show")
        .arg(fx.root.path())
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let definition = &report["mcp_servers"][0]["definition"];
    assert_eq!(definition["args"][0], "--token=***(7)");
    assert_eq!(definition["args"][2], "***(7)");
    assert_eq!(
        definition["url"],
        "https://mcp.example.com/sse?api_key=***(14)&v=2"
    );
}

#[test]
fn show_lists_claude_md_files_and_flags_contradictions() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    std::fs::write(
        fx.claude_home.join("CLAUDE.md"),
        "- Always commit signed.\n",
    )
    .unwrap();
    std::fs::write(fx.root.path().join("CLAUDE.md"), "- Never commit signed.\n").unwrap();

    let out = fx.cmd().arg("show").arg(fx.root.path()).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("CLAUDE.md"));
    assert!(stdout.contains("contradictions"), "stdout:\n{stdout}");
}

#[test]
fn claude_md_size_limit_matches_provider_boundary() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let instructions = fx.root.path().join("CLAUDE.md");
    std::fs::write(&instructions, vec![b'x'; 4 * 1024 * 1024]).unwrap();
    // show canonicalizes its target, and a macOS temp root is reached through
    // a symlink (/var -> /private/var), so compare against the resolved path.
    let instructions = instructions.canonicalize().unwrap();

    let out = fx
        .cmd()
        .arg("--json")
        .arg("show")
        .arg(fx.root.path())
        .output()
        .unwrap();

    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let source = report["claude_md"]
        .as_array()
        .unwrap()
        .iter()
        .find(|source| source["file"] == instructions.display().to_string())
        .unwrap();
    assert_eq!(source["load_state"], "loaded");

    std::fs::write(&instructions, vec![b'x'; 4 * 1024 * 1024 + 1]).unwrap();
    let out = fx
        .cmd()
        .arg("--json")
        .arg("show")
        .arg(fx.root.path())
        .output()
        .unwrap();
    assert!(out.status.success());
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let source = report["claude_md"]
        .as_array()
        .unwrap()
        .iter()
        .find(|source| source["file"] == instructions.display().to_string())
        .unwrap();
    assert_eq!(source["load_state"], "disabled");
    assert!(
        source["detail"]
            .as_str()
            .unwrap()
            .contains("skipped by Claude")
    );
}

fn claude_md_entry<'a>(report: &'a Value, file: &Path) -> &'a Value {
    let file = file.display().to_string();
    report["claude_md"]
        .as_array()
        .unwrap()
        .iter()
        .find(|source| source["file"] == file.as_str())
        .unwrap_or_else(|| panic!("{file} missing from {}", report["claude_md"]))
}

#[test]
fn show_lists_every_instruction_source_the_memory_inventory_reports() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let root = fx.root.path().canonicalize().unwrap();
    write(&root.join(".claude/CLAUDE.md"), "@../docs/style.md\n");
    write(&root.join("docs/style.md"), "- Prefer short functions.\n");
    write(&root.join(".claude/rules/always.md"), "- Run the linter.\n");
    write(
        &root.join(".claude/rules/scoped.md"),
        "---\npaths: [\"src/**\"]\n---\n- Document public items.\n",
    );
    write(&fx.claude_home.join("rules/personal.md"), "- Be brief.\n");

    let out = fx
        .cmd()
        .arg("--json")
        .arg("show")
        .arg(&root)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();

    let dot_claude = claude_md_entry(&report, &root.join(".claude/CLAUDE.md"));
    assert_eq!(dot_claude["kind"], "instruction");
    assert_eq!(dot_claude["scope"], "project");
    assert_eq!(dot_claude["load_state"], "loaded");
    let import = claude_md_entry(&report, &root.join("docs/style.md"));
    assert_eq!(import["kind"], "imported-instruction");
    assert_eq!(import["scope"], "project");
    let always = claude_md_entry(&report, &root.join(".claude/rules/always.md"));
    assert_eq!(always["kind"], "rule");
    assert_eq!(always["load_state"], "loaded");
    let scoped = claude_md_entry(&report, &root.join(".claude/rules/scoped.md"));
    assert_eq!(scoped["load_state"], "on-demand");
    let personal = claude_md_entry(&report, &fx.claude_home.join("rules/personal.md"));
    assert_eq!(personal["kind"], "rule");
    assert_eq!(personal["scope"], "user");

    let memory = fx
        .cmd()
        .arg("--json")
        .arg("memory")
        .arg("show")
        .arg(&root)
        .arg("--provider")
        .arg("claude")
        .output()
        .unwrap();
    let inventory: Value = serde_json::from_slice(&memory.stdout).unwrap();
    let from_memory: Vec<&Value> = inventory["providers"][0]["sources"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|source| source["role"] == "authority")
        .map(|source| &source["path"])
        .collect();
    let from_show: Vec<&Value> = report["claude_md"]
        .as_array()
        .unwrap()
        .iter()
        .map(|source| &source["file"])
        .collect();
    assert_eq!(from_show, from_memory);

    let human = fx.cmd().arg("show").arg(&root).output().unwrap();
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(
        stdout.contains(&format!(
            "[project rule; on demand] {}",
            root.join(".claude/rules/scoped.md").display()
        )),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains(&format!(
            "[project import; loaded] {}",
            root.join("docs/style.md").display()
        )),
        "stdout:\n{stdout}"
    );
}

#[test]
fn contradictions_cover_dot_claude_md_rules_and_imports() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let root = fx.root.path().canonicalize().unwrap();
    write(
        &fx.claude_home.join("CLAUDE.md"),
        "- Always commit signed.\n- Always use tabs.\n- Always squash merges.\n",
    );
    write(
        &root.join(".claude/CLAUDE.md"),
        "- Never commit signed.\n@../docs/style.md\n",
    );
    write(&root.join("docs/style.md"), "- Never use tabs.\n");
    write(
        &root.join(".claude/rules/merge.md"),
        "- Never squash merges.\n",
    );

    let out = fx
        .cmd()
        .arg("--json")
        .arg("show")
        .arg(&root)
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let mut files: Vec<&str> = report["contradictions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|contradiction| contradiction["b_file"].as_str().unwrap())
        .collect();
    files.sort_unstable();
    let mut expected = vec![
        root.join(".claude/CLAUDE.md").display().to_string(),
        root.join(".claude/rules/merge.md").display().to_string(),
        root.join("docs/style.md").display().to_string(),
    ];
    expected.sort_unstable();
    assert_eq!(files, expected, "report:\n{}", report["contradictions"]);
}

#[test]
fn sources_claude_does_not_load_stay_out_of_contradictions() {
    let fx = Fixture::new();
    let root = fx.root.path().canonicalize().unwrap();
    fx.write_config(json!({}), json!({}));
    let external = fx.codex_home.join("shared.md");
    write(&external, "- Never commit signed.\n");
    write(
        &fx.claude_home.join("CLAUDE.md"),
        "- Always commit signed.\n",
    );
    write(
        &root.join("CLAUDE.md"),
        &format!("@{}\n", external.display()),
    );
    write(&root.join("CLAUDE.local.md"), "- Never commit signed.\n");
    write_json(
        &fx.claude_home.join("settings.json"),
        &json!({ "claudeMdExcludes": ["**/CLAUDE.local.md"] }),
    );

    let out = fx
        .cmd()
        .arg("--json")
        .arg("show")
        .arg(&root)
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();

    let import = claude_md_entry(&report, &external);
    assert_eq!(import["load_state"], "unknown");
    assert!(import["bytes"].is_null());
    let local = claude_md_entry(&report, &root.join("CLAUDE.local.md"));
    assert_eq!(local["scope"], "local");
    assert_eq!(local["load_state"], "disabled");
    assert_eq!(report["contradictions"], json!([]));
}

#[test]
fn checkout_git_config_cannot_widen_the_import_trust_root() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let base = fx.root.path().canonicalize().unwrap();
    let repo = base.join("repo");
    let private = base.join("outside/private.md");
    write(&private, "- Never commit signed.\n");
    write(
        &repo.join("CLAUDE.md"),
        "- Always commit signed.\n@../outside/private.md\n",
    );
    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .output()
            .unwrap()
            .status;
        assert!(status.success(), "git {args:?}");
    };
    git(&["init", "--quiet"]);
    git(&["config", "core.worktree", "../.."]);

    let out = fx
        .cmd()
        .arg("--json")
        .arg("show")
        .arg(&repo)
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let import = claude_md_entry(&report, &private);
    assert_eq!(import["load_state"], "unknown");
    assert!(import["bytes"].is_null(), "the import was opened: {import}");
    assert_eq!(report["contradictions"], json!([]));
}

#[test]
fn show_lists_mcp_servers_with_scope_and_target() {
    let fx = Fixture::new();
    fx.write_config(
        json!({}),
        json!({
            "mcpServers": {
                "user-one": { "command": "node", "args": ["a.js"] }
            }
        }),
    );
    let project_mcp = fx.root.path().join(".mcp.json");
    write_json(
        &project_mcp,
        &json!({ "mcpServers": { "proj-one": { "url": "http://localhost:9999" } } }),
    );

    let out = fx.cmd().arg("show").arg(fx.root.path()).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("user-one"), "stdout:\n{stdout}");
    assert!(stdout.contains("proj-one"), "stdout:\n{stdout}");
    assert!(stdout.contains("[project]"));
    assert!(stdout.contains("[user]"));
}

#[test]
fn show_lists_local_scope_mcp_servers_from_the_projects_map() {
    let fx = Fixture::new();
    // `claude mcp add` defaults to local scope: the server lands in the
    // project's entry inside ~/.claude.json, not in any settings file. The key
    // is written as the shell reported the cwd, which on macOS may be a
    // non-canonical alias (/var vs /private/var) of the path show resolves.
    let root_key = fx.root.path().to_string_lossy().into_owned();
    fx.write_config(
        json!({
            &root_key: {
                "mcpServers": { "local-one": { "command": "uvx", "args": ["serve"] } },
                "hasTrustDialogAccepted": true
            }
        }),
        json!({ "mcpServers": { "user-one": { "command": "node" } } }),
    );

    let out = fx.cmd().arg("show").arg(fx.root.path()).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("local-one"), "stdout:\n{stdout}");
    assert!(stdout.contains("[local]"), "stdout:\n{stdout}");
    assert!(stdout.contains("user-one"), "stdout:\n{stdout}");
    assert!(stdout.contains("[user]"), "stdout:\n{stdout}");
}

#[test]
fn show_lists_skills_with_skill_md() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let skill_dir = fx.root.path().join(".claude/skills/my-skill");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(skill_dir.join("SKILL.md"), "---\nname: my-skill\n---\n").unwrap();

    fx.cmd()
        .arg("show")
        .arg(fx.root.path())
        .assert()
        .success()
        .stdout(contains("my-skill"));
}

#[test]
fn nonexistent_target_path_is_an_error() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    fx.cmd()
        .arg("show")
        .arg("/no/such/target")
        .assert()
        .code(2)
        .stderr(contains("target directory not found"));
}

#[test]
fn json_output_emits_root_and_all_sections() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));

    let out = fx
        .cmd()
        .arg("--json")
        .arg("show")
        .arg(fx.root.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(v["root"].is_string());
    for key in [
        "settings",
        "claude_md",
        "contradictions",
        "skills",
        "commands",
        "agents",
        "hooks",
        "mcp_servers",
        "worktrees",
    ] {
        assert!(v.get(key).is_some(), "missing key {key} in JSON output");
    }
}

#[test]
fn hooks_get_their_own_section_with_provenance() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));

    // Hooks at user scope: a Bash PreToolUse hook that blocks --no-verify.
    let user_settings = fx.claude_home.join("settings.json");
    write_json(
        &user_settings,
        &json!({
            "hooks": {
                "PreToolUse": [
                    {
                        "matcher": "Bash",
                        "hooks": [
                            {
                                "type": "command",
                                "command": "bash -c 'echo no-verify-checker'"
                            }
                        ]
                    }
                ]
            }
        }),
    );

    // Hooks at local scope: a Stop hook.
    let local_settings = fx.root.path().join(".claude/settings.local.json");
    write_json(
        &local_settings,
        &json!({
            "hooks": {
                "Stop": [
                    {
                        "hooks": [
                            { "type": "command", "command": "say done" }
                        ]
                    }
                ]
            }
        }),
    );

    let out = fx.cmd().arg("show").arg(fx.root.path()).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);

    assert!(
        stdout.contains("hooks\n"),
        "expected hooks section header\n{stdout}"
    );
    assert!(stdout.contains("PreToolUse"), "stdout:\n{stdout}");
    assert!(stdout.contains("Stop"), "stdout:\n{stdout}");
    assert!(stdout.contains("[user]"), "user-scope tag\n{stdout}");
    assert!(stdout.contains("[local]"), "local-scope tag\n{stdout}");
    assert!(stdout.contains("no-verify-checker"));
    assert!(stdout.contains("say done"));

    // Critically: hooks must NOT also appear inside the settings section as a
    // raw JSON dump — only in the hooks section.
    assert!(
        !stdout.contains("hooks.PreToolUse ="),
        "hooks should not be in settings dump:\n{stdout}"
    );
}

#[test]
fn json_output_includes_hooks_array() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let user_settings = fx.claude_home.join("settings.json");
    write_json(
        &user_settings,
        &json!({
            "hooks": {
                "PreToolUse": [
                    {
                        "matcher": "Bash",
                        "hooks": [{ "type": "command", "command": "x" }]
                    }
                ]
            }
        }),
    );

    let out = fx
        .cmd()
        .arg("--json")
        .arg("show")
        .arg(fx.root.path())
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let hooks = v["hooks"].as_array().unwrap();
    assert_eq!(hooks.len(), 1);
    assert_eq!(hooks[0]["event"], "PreToolUse");
    assert_eq!(hooks[0]["scope"], "user");
    assert_eq!(hooks[0]["matcher"], "Bash");
    assert_eq!(hooks[0]["command"], "x");
}

#[test]
fn identical_hook_groups_are_deduplicated_across_scopes() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let group = json!([{
        "matcher": "Bash",
        "hooks": [{ "type": "command", "command": "echo once" }]
    }]);
    write_json(
        &fx.claude_home.join("settings.json"),
        &json!({ "hooks": { "PreToolUse": group.clone() } }),
    );
    write_json(
        &fx.root.path().join(".claude/settings.json"),
        &json!({ "hooks": { "PreToolUse": group } }),
    );

    let out = fx
        .cmd()
        .arg("--json")
        .arg("show")
        .arg(fx.root.path())
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["hooks"].as_array().unwrap().len(), 1);
    assert_eq!(report["hooks"][0]["scope"], "user");
}

#[test]
fn hook_deduplication_preserves_unique_handlers_in_overlapping_groups() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    write_json(
        &fx.claude_home.join("settings.json"),
        &json!({
            "hooks": { "PreToolUse": [{
                "matcher": "Bash",
                "hooks": [
                    { "type": "command", "command": "echo shared" },
                    { "type": "command", "command": "echo user" }
                ]
            }] }
        }),
    );
    write_json(
        &fx.root.path().join(".claude/settings.json"),
        &json!({
            "hooks": { "PreToolUse": [{
                "matcher": "Bash",
                "hooks": [
                    { "type": "command", "command": "echo shared" },
                    { "type": "command", "command": "echo project" }
                ]
            }] }
        }),
    );

    let out = fx
        .cmd()
        .arg("--json")
        .arg("show")
        .arg(fx.root.path())
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let commands = report["hooks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hook| hook["command"].as_str().unwrap())
        .collect::<Vec<_>>();

    assert_eq!(commands.len(), 3);
    assert_eq!(
        commands
            .iter()
            .filter(|command| **command == "echo shared")
            .count(),
        1
    );
    assert!(commands.contains(&"echo user"));
    assert!(commands.contains(&"echo project"));
}

#[test]
fn identical_handlers_are_deduplicated_across_overlapping_matchers_and_metadata() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    write_json(
        &fx.claude_home.join("settings.json"),
        &json!({
            "hooks": { "PreToolUse": [{
                "matcher": "Bash|Read",
                "hooks": [{
                    "type": "command",
                    "command": "echo shared",
                    "timeout": 10
                }]
            }] }
        }),
    );
    write_json(
        &fx.root.path().join(".claude/settings.json"),
        &json!({
            "hooks": { "PreToolUse": [{
                "matcher": "Bash",
                "hooks": [{
                    "type": "command",
                    "command": "echo shared",
                    "timeout": 30,
                    "statusMessage": "Running"
                }]
            }] }
        }),
    );

    let out = fx
        .cmd()
        .arg("--json")
        .arg("show")
        .arg(fx.root.path())
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["hooks"].as_array().unwrap().len(), 1);
    assert_eq!(report["hooks"][0]["matcher"], "Bash|Read");
}

#[test]
fn show_inventories_commands_agents_and_worktrees() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    write(
        &fx.claude_home.join("commands/deploy.md"),
        "Deploy the project.\n",
    );
    write(
        &fx.root.path().join(".claude/commands/nested/review.md"),
        "Review the change.\n",
    );
    write(
        &fx.root
            .path()
            .join(".claude/commands/node_modules/hidden.md"),
        "This vendored command must be ignored.\n",
    );
    write(
        &fx.claude_home.join("agents/researcher.md"),
        "---\nname: researcher\n---\n",
    );
    write(
        &fx.root.path().join(".claude/agents/nested/reviewer.md"),
        "---\nname: reviewer\n---\n",
    );
    write(
        &fx.root.path().join(".claude/agents/ignored.txt"),
        "not markdown\n",
    );
    std::fs::create_dir_all(fx.root.path().join(".claude/worktrees/zesty-newton")).unwrap();
    std::fs::create_dir_all(fx.root.path().join(".claude/worktrees/amber-curie")).unwrap();
    write(
        &fx.root.path().join(".claude/worktrees/not-a-directory"),
        "ignored\n",
    );

    let out = fx
        .cmd()
        .arg("--json")
        .arg("show")
        .arg(fx.root.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let command_names = report["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|command| {
            (
                command["name"].as_str().unwrap(),
                command["scope"].as_str().unwrap(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        command_names,
        vec![("deploy", "user"), ("review", "project")]
    );
    let agent_names = report["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|agent| {
            (
                agent["name"].as_str().unwrap(),
                agent["scope"].as_str().unwrap(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        agent_names,
        vec![("researcher", "user"), ("reviewer", "project")]
    );
    let worktree_names = report["worktrees"]
        .as_array()
        .unwrap()
        .iter()
        .map(|worktree| worktree["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(worktree_names, vec!["amber-curie", "zesty-newton"]);

    let human = fx.cmd().arg("show").arg(fx.root.path()).output().unwrap();
    assert!(human.status.success());
    let stdout = String::from_utf8_lossy(&human.stdout);
    for expected in [
        "deploy",
        "review",
        "researcher",
        "reviewer",
        "amber-curie",
        "zesty-newton",
        "[user]",
        "[project]",
    ] {
        assert!(stdout.contains(expected), "missing {expected:?}:\n{stdout}");
    }
    assert!(!stdout.contains("hidden"), "stdout:\n{stdout}");
}

#[test]
fn all_hook_kinds_retain_masked_definitions_and_useful_human_summaries() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let definitions = json!([
        {"type": "command", "command": "echo check", "timeout": 30},
        {"type": "http", "url": "https://example.com/check", "headers": {"Authorization": "Bearer example-private-value"}},
        {"type": "prompt", "prompt": "Check the release summary"},
        {"type": "agent", "prompt": "Review changed files"},
        {"type": "mcp_tool", "server": "reviewer", "tool": "check", "input": {"token": "example-private-value"}}
    ]);
    write_json(
        &fx.claude_home.join("settings.json"),
        &json!({
            "hooks": {"Stop": [{"hooks": definitions}]}
        }),
    );
    let output = fx
        .cmd()
        .arg("--json")
        .arg("show")
        .arg(fx.root.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let hooks = report["hooks"].as_array().unwrap();
    assert_eq!(hooks.len(), 5);
    assert_eq!(hooks[0]["command"], "echo check");
    assert_eq!(hooks[0]["definition"]["timeout"], 30);
    assert_eq!(hooks[1]["definition"]["url"], "https://example.com/check");
    assert_eq!(
        hooks[2]["definition"]["prompt"],
        "Check the release summary"
    );
    assert_eq!(hooks[3]["definition"]["prompt"], "Review changed files");
    assert_eq!(hooks[4]["definition"]["tool"], "check");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("example-private-value"));
    assert!(
        !report["settings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["key"].as_str().unwrap().starts_with("hooks."))
    );
    fx.cmd()
        .arg("show")
        .arg(fx.root.path())
        .assert()
        .success()
        .stdout(contains("https://example.com/check"))
        .stdout(contains("Check the release summary"))
        .stdout(contains("Review changed files"))
        .stdout(contains("reviewer"));
    fx.cmd()
        .arg("--json")
        .arg("show")
        .arg(fx.root.path())
        .arg("--show-secrets")
        .assert()
        .success()
        .stdout(contains("example-private-value"));
}

#[test]
fn central_mcp_state_uses_the_same_read_budget_as_other_commands() {
    let fx = Fixture::new();
    fx.write_config(
        json!({}),
        json!({
            "history": "x".repeat(8 * 1024 * 1024),
            "mcpServers": {"example": {"command": "example-server"}}
        }),
    );
    fx.cmd()
        .arg("--json")
        .arg("show")
        .arg(fx.root.path())
        .assert()
        .success()
        .stdout(contains("example-server"));
}

#[cfg(target_os = "linux")]
#[test]
fn json_show_accepts_non_unicode_project_paths() {
    use std::os::unix::ffi::OsStringExt;
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let root = fx
        .root
        .path()
        .join(std::ffi::OsString::from_vec(b"project-\xff".to_vec()));
    std::fs::create_dir(&root).unwrap();
    write(&root.join("CLAUDE.md"), "# Instructions\n");
    write_json(
        &root.join(".claude/settings.json"),
        &json!({"model": "example"}),
    );
    let output = fx
        .cmd()
        .arg("--json")
        .arg("show")
        .arg(&root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["root"],
        root.canonicalize().unwrap().display().to_string()
    );
    assert!(!report["settings"].as_array().unwrap().is_empty());
}

#[test]
fn contradiction_inventory_deduplicates_and_reports_its_limit() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    write(
        &fx.claude_home.join("CLAUDE.md"),
        "Always use tabs in all examples.\nAlways use tabs in all examples.\n",
    );
    write(
        &fx.root.path().join("CLAUDE.md"),
        "Never use tabs in all examples.\nNever use tabs in all examples.\n",
    );
    let output = fx
        .cmd()
        .args(["--json", "show"])
        .arg(fx.root.path())
        .output()
        .unwrap();
    assert!(output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["contradictions"].as_array().unwrap().len(), 1);
    assert_eq!(report["contradictions_truncated"], false);

    let lines = (0..140)
        .map(|index| format!("Never use tabs in example {index}.\n"))
        .collect::<String>();
    write(&fx.root.path().join("CLAUDE.md"), &lines);
    let output = fx
        .cmd()
        .args(["--json", "show"])
        .arg(fx.root.path())
        .output()
        .unwrap();
    assert!(output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["contradictions"].as_array().unwrap().len(), 128);
    assert_eq!(report["contradictions_truncated"], true);
    fx.cmd()
        .arg("show")
        .arg(fx.root.path())
        .assert()
        .success()
        .stdout(contains("additional contradictions omitted"));
}

#[cfg(unix)]
#[test]
fn inaccessible_optional_inventory_warns_without_corrupting_json() {
    use std::os::unix::fs::PermissionsExt;
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    fx.cmd()
        .args(["--json", "show"])
        .arg(fx.root.path())
        .assert()
        .success()
        .stderr("");
    let blocked = fx.claude_home.join("commands/nested\nfolder");
    std::fs::create_dir_all(&blocked).unwrap();
    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let output = fx
        .cmd()
        .args(["--json", "show"])
        .arg(fx.root.path())
        .output()
        .unwrap();
    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let _: Value = serde_json::from_slice(&output.stdout).unwrap();
    let warnings = String::from_utf8_lossy(&output.stderr);
    assert!(
        warnings.contains("warning: could not inspect"),
        "{warnings}"
    );
    assert!(warnings.contains("nested\\nfolder"), "{warnings}");
    assert!(!warnings.contains("nested\nfolder"));
    assert!(warnings.contains("Permission denied"), "{warnings}");
}

#[test]
fn hook_and_mcp_definition_commands_share_argument_masking() {
    let fx = Fixture::new();
    fx.write_config(
        json!({}),
        json!({
            "mcpServers": {"example": {"command": "server --token example-private-value"}}
        }),
    );
    write_json(
        &fx.claude_home.join("settings.json"),
        &json!({
            "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "check --token example-private-value"}]}]}
        }),
    );
    let output = fx
        .cmd()
        .args(["--json", "show"])
        .arg(fx.root.path())
        .output()
        .unwrap();
    assert!(output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["hooks"][0]["definition"]["command"],
        report["hooks"][0]["command"]
    );
    assert_eq!(
        report["mcp_servers"][0]["definition"]["command"],
        report["mcp_servers"][0]["command"]
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("example-private-value"));
}

#[test]
fn show_masks_password_names_and_command_arguments() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    write_json(
        &fx.root.path().join(".claude/settings.json"),
        &json!({
            "env": { "DB_PASS": "hunter2-plain", "SMTP_PASSPHRASE": "correct-horse" },
            "statusLine": { "type": "command", "command": "fetch-status --token tok_plain_status" },
            "hooks": { "PreToolUse": [{ "matcher": "Bash", "hooks": [{
                "type": "command",
                "command": "curl -u admin:S3cretPass https://hooks.example"
            }]}]}
        }),
    );

    for json in [false, true] {
        let mut cmd = fx.cmd();
        if json {
            cmd.arg("--json");
        }
        let out = cmd.arg("show").arg(fx.root.path()).output().unwrap();
        assert!(
            out.status.success(),
            "stderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        for planted in [
            "hunter2-plain",
            "correct-horse",
            "tok_plain_status",
            "S3cretPass",
        ] {
            assert!(!stdout.contains(planted), "{planted} leaked:\n{stdout}");
        }
    }
}

#[test]
fn show_masks_credential_headers_and_opaque_url_paths() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let token = "zq8r7Lk2mN9pQ4sT6vW1xY3zAb5c";
    let url = "https://mcp.zapier.com/api/mcp/s/NjI3ZjQ5YzgtMzA4Zi00ZTQwLWE0NmYtMGM5ZjNiOWIyZTI1OjE2YjQ2ZTRmLTQ3/mcp";
    let masked_url = "https://mcp.zapier.com/api/mcp/s/NjI3***/mcp";
    write_json(
        &fx.root.path().join(".mcp.json"),
        &json!({
            "mcpServers": {
                "ctx": {
                    "command": "npx",
                    "args": ["mcp-remote", "https://mcp.example.com/mcp", "--header", format!("X-Api-Key: {token}")]
                },
                "zap": { "type": "http", "url": url }
            }
        }),
    );

    let out = fx.cmd().arg("show").arg(fx.root.path()).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains(masked_url), "stdout:\n{stdout}");
    assert!(!stdout.contains("NjI3ZjQ5"), "url token leaked:\n{stdout}");

    let out = fx
        .cmd()
        .arg("--json")
        .arg("show")
        .arg(fx.root.path())
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let servers = v["mcp_servers"].as_array().unwrap();
    let ctx = servers.iter().find(|s| s["name"] == "ctx").unwrap();
    assert_eq!(ctx["definition"]["args"][3], "X-Api-Key: zq8r***");
    let zap = servers.iter().find(|s| s["name"] == "zap").unwrap();
    assert_eq!(zap["url"], masked_url);
    assert_eq!(zap["definition"]["url"], masked_url);

    let out = fx
        .cmd()
        .arg("--json")
        .arg("show")
        .arg(fx.root.path())
        .arg("--show-secrets")
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let servers = v["mcp_servers"].as_array().unwrap();
    let ctx = servers.iter().find(|s| s["name"] == "ctx").unwrap();
    assert_eq!(ctx["definition"]["args"][3], format!("X-Api-Key: {token}"));
    let zap = servers.iter().find(|s| s["name"] == "zap").unwrap();
    assert_eq!(zap["url"], url);
}
