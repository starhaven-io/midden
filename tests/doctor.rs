mod common;

use common::{Fixture, project_slug};
use predicates::str::contains;
use serde_json::{Value, json};
use std::path::Path;

fn write_json(path: &Path, value: &Value) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, serde_json::to_string_pretty(value).unwrap()).unwrap();
}

fn track(fx: &Fixture, path: &str) {
    fx.git(&["init", "--quiet"]);
    fx.git(&["add", path]);
}

#[test]
fn detects_orphaned_projects() {
    let fx = Fixture::new();
    let live = fx.touch_dir("alive");
    fx.write_config(
        json!({
            &live: {},
            "/missing/x": {},
        }),
        json!({}),
    );

    fx.cmd()
        .arg("doctor")
        .arg(fx.root.path())
        .assert()
        .success()
        .stdout(contains("orphaned-project"))
        .stdout(contains("/missing/x"))
        .stdout(contains("auto-fixable"));
}

#[test]
fn fix_prunes_orphaned_projects() {
    let fx = Fixture::new();
    let live = fx.touch_dir("alive");
    fx.write_config(
        json!({
            &live: {},
            "/missing/x": {},
        }),
        json!({}),
    );

    fx.cmd()
        .arg("doctor")
        .arg(fx.root.path())
        .arg("--fix")
        .arg("--force")
        .assert()
        .success();

    let after = fx.read_config();
    let projects = after["projects"].as_object().unwrap();
    assert!(projects.contains_key(&live));
    assert!(!projects.contains_key("/missing/x"));
    assert_eq!(fx.backup_paths().len(), 1);
}

#[test]
fn flags_secrets_in_committed_settings_but_masks_by_default() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let project_settings = fx.root.path().join(".claude/settings.json");
    write_json(
        &project_settings,
        &json!({
            "env": { "ANTHROPIC_API_KEY": "sk-very-real-token-abc123" }
        }),
    );
    track(&fx, ".claude/settings.json");

    let out = fx.cmd().arg("doctor").arg(fx.root.path()).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("secret-in-committed-settings"));
    assert!(stdout.contains("env.ANTHROPIC_API_KEY"));
    assert!(stdout.contains("sk-v***"), "stdout:\n{stdout}");
    assert!(!stdout.contains("sk-very-real-token-abc123"));
}

#[test]
fn flags_secret_in_array_under_sensitive_key() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let project_settings = fx.root.path().join(".claude/settings.json");
    // A secret stored as a string array under a sensitive-named key.
    write_json(
        &project_settings,
        &json!({ "apiKeys": ["sk-real-committed-secret-aaaa"] }),
    );
    track(&fx, ".claude/settings.json");

    let out = fx.cmd().arg("doctor").arg(fx.root.path()).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("secret-in-committed-settings"),
        "stdout:\n{stdout}"
    );
    assert!(
        !stdout.contains("sk-real-committed-secret-aaaa"),
        "array secret leaked unmasked:\n{stdout}"
    );
    assert!(stdout.contains("sk-r***"), "stdout:\n{stdout}");
}

#[test]
fn show_secrets_unmasks() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let project_settings = fx.root.path().join(".claude/settings.json");
    write_json(
        &project_settings,
        &json!({
            "env": { "ANTHROPIC_API_KEY": "sk-very-real-token-abc123" }
        }),
    );

    let out = fx
        .cmd()
        .arg("doctor")
        .arg(fx.root.path())
        .arg("--show-secrets")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("sk-very-real-token-abc123"));
}

#[test]
fn gitignored_settings_json_is_not_flagged_as_committed_secret() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    fx.git(&["init", "--quiet"]);
    // A repo that gitignores .claude/ wholesale (midden's own convention).
    std::fs::write(fx.root.path().join(".gitignore"), ".claude/\n").unwrap();
    let project_settings = fx.root.path().join(".claude/settings.json");
    write_json(
        &project_settings,
        &json!({ "env": { "ANTHROPIC_API_KEY": "sk-very-real-token-abc123" } }),
    );

    let out = fx
        .cmd()
        .arg("--json")
        .arg("doctor")
        .arg(fx.root.path())
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let ids: Vec<&str> = v["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["id"].as_str())
        .collect();
    assert!(
        !ids.contains(&"secret-in-committed-settings"),
        "gitignored settings.json must not be flagged as a committed secret; ids: {ids:?}"
    );
}

#[test]
fn untracked_secret_is_reported_as_a_warning() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    fx.git(&["init", "--quiet"]);
    write_json(
        &fx.root.path().join(".claude/settings.json"),
        &json!({ "env": { "API_KEY": "sk-untracked-secret-aaaa" } }),
    );

    let out = fx
        .cmd()
        .arg("--json")
        .arg("doctor")
        .arg(fx.root.path())
        .output()
        .unwrap();
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let finding = v["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["id"] == "secret-in-unignored-settings")
        .expect("untracked secret finding");
    assert_eq!(finding["severity"], "warn");
}

#[test]
fn secret_outside_a_git_repository_is_not_called_committed() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    write_json(
        &fx.root.path().join(".claude/settings.json"),
        &json!({ "env": { "API_KEY": "sk-git-unknown-secret-aaaa" } }),
    );

    let out = fx
        .cmd()
        .arg("--json")
        .arg("doctor")
        .arg(fx.root.path())
        .output()
        .unwrap();
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let finding = v["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["id"] == "secret-exposure-unverifiable-settings")
        .expect("git-unverifiable secret finding");
    assert_eq!(finding["severity"], "warn");
}

#[test]
fn flags_secret_in_committed_mcp_json() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    write_json(
        &fx.root.path().join(".mcp.json"),
        &json!({
            "mcpServers": {
                "svc": {
                    "command": "node",
                    "env": { "SERVICE_API_KEY": "sk-mcp-committed-aaaa" }
                }
            }
        }),
    );
    track(&fx, ".mcp.json");

    let out = fx.cmd().arg("doctor").arg(fx.root.path()).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("secret-in-committed-mcp"),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("mcpServers.svc.env.SERVICE_API_KEY"),
        "stdout:\n{stdout}"
    );
    assert!(stdout.contains("sk-m***"), "stdout:\n{stdout}");
    assert!(!stdout.contains("sk-mcp-committed-aaaa"), "leak:\n{stdout}");
}

#[test]
fn flags_token_shaped_value_under_innocent_key() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    // The key (`args`) is innocent; only the value's shape gives it away.
    // Assembled at runtime so the source holds no scanner-matching literal.
    let token = format!("ghp_{}", "AAAAbbbb1111cccc2222dddd3333eeee");
    write_json(
        &fx.root.path().join(".mcp.json"),
        &json!({
            "mcpServers": {
                "svc": {
                    "command": "node",
                    "args": ["--token", token]
                }
            }
        }),
    );
    track(&fx, ".mcp.json");

    let out = fx.cmd().arg("doctor").arg(fx.root.path()).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("secret-in-committed-mcp"),
        "stdout:\n{stdout}"
    );
    assert!(stdout.contains("args[1]"), "stdout:\n{stdout}");
    assert!(stdout.contains("ghp_***"), "stdout:\n{stdout}");
    assert!(!stdout.contains(&token), "leak:\n{stdout}");
}

#[test]
fn flags_url_password_in_committed_settings() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    // DATABASE_URL is not a sensitive-looking key name; the embedded
    // user:pass userinfo is what makes it a committed credential.
    write_json(
        &fx.root.path().join(".claude/settings.json"),
        &json!({ "env": { "DATABASE_URL": "postgres://app:hunter2pass@db.example.com/prod" } }),
    );
    track(&fx, ".claude/settings.json");

    let out = fx.cmd().arg("doctor").arg(fx.root.path()).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("secret-in-committed-settings"),
        "stdout:\n{stdout}"
    );
    assert!(stdout.contains("env.DATABASE_URL"), "stdout:\n{stdout}");
    assert!(!stdout.contains("hunter2pass"), "leak:\n{stdout}");
    assert!(
        stdout.contains("postgres://***@db.example.com/prod"),
        "context survives masking:\n{stdout}"
    );
}

#[test]
fn env_expansion_in_mcp_json_is_not_flagged() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    // The recommended pattern: the committed file references the environment
    // instead of carrying the credential.
    write_json(
        &fx.root.path().join(".mcp.json"),
        &json!({
            "mcpServers": {
                "svc": { "command": "node", "env": { "SERVICE_API_KEY": "${SERVICE_API_KEY}" } }
            }
        }),
    );

    let out = fx
        .cmd()
        .arg("--json")
        .arg("doctor")
        .arg(fx.root.path())
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let ids: Vec<&str> = v["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["id"].as_str())
        .collect();
    assert!(
        !ids.contains(&"secret-in-committed-mcp"),
        "a ${{VAR}} reference is not a committed secret; ids: {ids:?}"
    );
}

#[test]
fn numeric_settings_and_non_secret_argv_are_not_flagged_as_credentials() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    write_json(
        &fx.root.path().join(".mcp.json"),
        &json!({
            "oauth": { "callbackPort": 8080 },
            "env": {
                "MAX_THINKING_TOKENS": 10000,
                "tokenEndpoint": "https://identity.example.test/token",
                "privateKeyAlgorithm": "Ed25519"
            },
            "mcpServers": {
                "svc": {
                    "command": "helper",
                    "args": [
                        "--credentials-file", "/tmp/credentials.json",
                        "--credentials-file=/tmp/credentials.json",
                        "--auth", "oauth",
                        "--session-name", "work",
                        "--token-limit", "10000",
                        "--token-url", "https://identity.example.test/token"
                    ]
                }
            }
        }),
    );
    track(&fx, ".mcp.json");

    let out = fx
        .cmd()
        .arg("--json")
        .arg("doctor")
        .arg(fx.root.path())
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let flagged_ids = report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|finding| finding["id"].as_str())
        .filter(|id| id.starts_with("secret-"))
        .collect::<Vec<_>>();

    assert!(flagged_ids.is_empty(), "false positives: {flagged_ids:?}");
}

#[test]
fn gitignored_mcp_json_is_not_flagged() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    fx.git(&["init", "--quiet"]);
    std::fs::write(fx.root.path().join(".gitignore"), ".mcp.json\n").unwrap();
    write_json(
        &fx.root.path().join(".mcp.json"),
        &json!({
            "mcpServers": {
                "svc": { "command": "node", "env": { "API_KEY": "sk-mcp-ignored-aaaa" } }
            }
        }),
    );

    let out = fx
        .cmd()
        .arg("--json")
        .arg("doctor")
        .arg(fx.root.path())
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let ids: Vec<&str> = v["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["id"].as_str())
        .collect();
    assert!(
        !ids.contains(&"secret-in-committed-mcp"),
        "gitignored .mcp.json is not committed; ids: {ids:?}"
    );
}

#[test]
fn flags_missing_credential_deny_rules() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let project_settings = fx.root.path().join(".claude/settings.json");
    // permissions with no credential deny coverage
    write_json(
        &project_settings,
        &json!({ "permissions": { "deny": ["Bash(rm:*)"] } }),
    );

    fx.cmd()
        .arg("doctor")
        .arg(fx.root.path())
        .assert()
        .success()
        .stdout(contains("missing-credential-deny"));
}

#[test]
fn covered_credential_deny_rules_pass() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let project_settings = fx.root.path().join(".claude/settings.json");
    write_json(
        &project_settings,
        &json!({
            "permissions": {
                "deny": ["Read(./.env)", "Read(./.env.*)", "Read(./secrets/**)"]
            }
        }),
    );

    let out = fx.cmd().arg("doctor").arg(fx.root.path()).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("missing-credential-deny"),
        "stdout:\n{stdout}"
    );
}

#[test]
fn project_root_relative_credential_deny_rules_pass() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    write_json(
        &fx.root.path().join(".claude/settings.json"),
        &json!({
            "permissions": {
                "deny": ["Read(/.env)", "Read(/.env.*)", "Read(/secrets/**)"]
            }
        }),
    );

    let out = fx.cmd().arg("doctor").arg(fx.root.path()).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("missing-credential-deny"),
        "stdout:\n{stdout}"
    );
}

#[test]
fn user_scope_slash_anchored_credential_deny_rules_do_not_cover_the_project() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    write_json(
        &fx.claude_home.join("settings.json"),
        &json!({
            "permissions": {
                "deny": ["Read(/.env)", "Read(/.env.*)", "Read(/secrets/**)"]
            }
        }),
    );

    fx.cmd()
        .arg("doctor")
        .arg(fx.root.path())
        .assert()
        .success()
        .stdout(contains(
            "no deny rule covers .env, .env variants, secrets/**",
        ));
}

#[test]
fn user_scope_absolute_credential_deny_rules_pass() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let root = fx.root.path().canonicalize().unwrap();
    write_json(
        &fx.claude_home.join("settings.json"),
        &json!({
            "permissions": {
                "deny": [
                    format!("Read(/{}/.env)", root.display()),
                    "Read(//**/.env.*)",
                    format!("Read(/{}/secrets/**)", root.display()),
                ]
            }
        }),
    );

    let out = fx.cmd().arg("doctor").arg(fx.root.path()).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("missing-credential-deny"),
        "stdout:\n{stdout}"
    );
}

#[test]
fn single_star_home_credential_deny_rules_do_not_reach_a_deeper_project() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let project = fx.claude_home.parent().unwrap().join("a/b/proj");
    std::fs::create_dir_all(&project).unwrap();
    write_json(
        &fx.claude_home.join("settings.json"),
        &json!({
            "permissions": {
                "deny": ["Read(~/*/.env)", "Read(~/*/.env.*)", "Read(~/*/secrets/**)"]
            }
        }),
    );

    fx.cmd()
        .arg("doctor")
        .arg(&project)
        .assert()
        .success()
        .stdout(contains(
            "no deny rule covers .env, .env variants, secrets/**",
        ));

    write_json(
        &fx.claude_home.join("settings.json"),
        &json!({
            "permissions": {
                "deny": ["Read(~/**/.env)", "Read(~/*/*/*/.env.*)", "Read(~/a/**/secrets/**)"]
            }
        }),
    );
    let out = fx.cmd().arg("doctor").arg(&project).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("missing-credential-deny"),
        "stdout:\n{stdout}"
    );
}

#[cfg(unix)]
#[test]
fn credential_deny_rules_cover_a_project_path_containing_a_backslash() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let project = fx.root.path().join(r"p\1");
    write_json(
        &project.join(".claude/settings.json"),
        &json!({
            "permissions": {
                "deny": ["Read(./.env)", "Read(/.env.*)", "Read(secrets/**)"]
            }
        }),
    );

    let out = fx.cmd().arg("doctor").arg(&project).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("missing-credential-deny"),
        "stdout:\n{stdout}"
    );
}

#[test]
fn flags_unreachable_mcp_server() {
    let fx = Fixture::new();
    fx.write_config(
        json!({}),
        json!({
            "mcpServers": {
                "broken": {}, // neither command nor url
                "ok": { "command": "node", "args": ["x.js"] }
            }
        }),
    );

    let out = fx.cmd().arg("doctor").arg(fx.root.path()).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("mcp-server-unreachable"),
        "stdout:\n{stdout}"
    );
    assert!(stdout.contains("broken"));
}

#[test]
fn flags_plaintext_remote_mcp_url() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    write_json(
        &fx.root.path().join(".mcp.json"),
        &json!({
            "mcpServers": {
                "remote": { "url": "http://mcp.example.com/sse" },
                "remote-ws": { "url": "ws://mcp.example.com/socket" },
                "local": { "url": "http://localhost:9999/sse" },
                "local-tld": { "url": "http://app.localhost:3000/sse" },
                "local-any": { "url": "http://0.0.0.0:8080/sse" },
                "secure-ws": { "url": "wss://mcp.example.com/socket" }
            }
        }),
    );

    let out = fx
        .cmd()
        .arg("--json")
        .arg("doctor")
        .arg(fx.root.path())
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let findings = v["findings"].as_array().unwrap();
    let plaintext: Vec<_> = findings
        .iter()
        .filter(|f| f["id"] == "mcp-server-plaintext-http")
        .collect();
    assert_eq!(
        plaintext.len(),
        2,
        "only the remote plaintext servers: {findings:?}"
    );
    for finding in &plaintext {
        assert!(
            finding["message"].as_str().unwrap().contains("remote"),
            "finding: {finding}"
        );
    }
}

#[test]
fn flags_unreachable_local_scope_mcp_server() {
    let fx = Fixture::new();
    // Local scope: the server definition lives in the project's entry inside
    // ~/.claude.json, the default destination of `claude mcp add`.
    let root_key = fx.root.path().to_string_lossy().into_owned();
    fx.write_config(
        json!({ &root_key: { "mcpServers": { "broken": {} } } }),
        json!({}),
    );

    let out = fx
        .cmd()
        .arg("--json")
        .arg("doctor")
        .arg(fx.root.path())
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let finding = v["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["id"] == "mcp-server-unreachable")
        .expect("local-scope server should be linted");
    let key_path = finding["location"]["key_path"].as_str().unwrap();
    assert!(
        key_path.starts_with("projects.") && key_path.ends_with(".mcpServers.broken"),
        "key_path should locate the projects entry: {key_path}"
    );
}

#[test]
fn flags_stale_mcpjson_approvals_and_real_disables() {
    let fx = Fixture::new();
    let root_key = fx.root.path().to_string_lossy().into_owned();
    // .mcp.json defines `real`; the project entry approves a server that no
    // longer exists and disables the one that does.
    write_json(
        &fx.root.path().join(".mcp.json"),
        &json!({ "mcpServers": { "real": { "command": "node" } } }),
    );
    fx.write_config(
        json!({
            &root_key: {
                "enabledMcpjsonServers": ["ghost"],
                "disabledMcpjsonServers": ["real"]
            }
        }),
        json!({}),
    );

    let out = fx
        .cmd()
        .arg("--json")
        .arg("doctor")
        .arg(fx.root.path())
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let findings = v["findings"].as_array().unwrap();
    let stale = findings
        .iter()
        .find(|f| f["id"] == "stale-mcp-approval")
        .expect("ghost approval should be flagged");
    assert!(
        stale["message"].as_str().unwrap().contains("ghost"),
        "message: {}",
        stale["message"]
    );
    let disabled = findings
        .iter()
        .find(|f| f["id"] == "mcp-server-disabled")
        .expect("disabledMcpjsonServers entry should surface");
    assert!(
        disabled["message"].as_str().unwrap().contains("real"),
        "message: {}",
        disabled["message"]
    );
}

#[test]
fn flags_skill_directory_missing_skill_md() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let skill_dir = fx.root.path().join(".claude/skills/broken-skill");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(skill_dir.join("README.md"), "hi").unwrap();

    fx.cmd()
        .arg("doctor")
        .arg(fx.root.path())
        .assert()
        .success()
        .stdout(contains("skill-missing-skill-md"));
}

#[test]
fn json_fix_applied_reflects_whether_a_mutation_happened() {
    // Nothing auto-fixable -> fix_applied is false even though --fix was passed.
    let fx = Fixture::new();
    let live = fx.touch_dir("alive");
    fx.write_config(json!({ &live: {} }), json!({}));
    let project_settings = fx.root.path().join(".claude/settings.json");
    write_json(
        &project_settings,
        &json!({ "permissions": { "deny": ["Read(./.env)", "Read(./.env.*)", "Read(./secrets/**)"] } }),
    );

    let out = fx
        .cmd()
        .arg("--json")
        .arg("doctor")
        .arg(fx.root.path())
        .arg("--fix")
        .arg("--force")
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["fix_applied"], json!(false), "no auto-fixable findings");

    // An orphan present -> fix_applied is true.
    let fx2 = Fixture::new();
    let live2 = fx2.touch_dir("alive");
    fx2.write_config(json!({ &live2: {}, "/missing": {} }), json!({}));
    let out2 = fx2
        .cmd()
        .arg("--json")
        .arg("doctor")
        .arg(fx2.root.path())
        .arg("--fix")
        .arg("--force")
        .output()
        .unwrap();
    let v2: Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(v2["fix_applied"], json!(true), "orphan pruned");
}

#[test]
fn nonexistent_target_path_is_an_error() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    fx.cmd()
        .arg("doctor")
        .arg("/no/such/target")
        .assert()
        .code(2)
        .stderr(contains("target directory not found"));
}

#[test]
fn errors_on_malformed_claude_json() {
    let fx = Fixture::new();
    std::fs::write(&fx.config, "{ not valid json").unwrap();
    fx.cmd()
        .arg("doctor")
        .arg(fx.root.path())
        .assert()
        .failure()
        .stderr(contains("parse"));
}

#[test]
fn skips_malformed_settings_json_but_still_runs_other_checks() {
    let fx = Fixture::new();
    let live = fx.touch_dir("alive");
    fx.write_config(json!({ &live: {}, "/missing": {} }), json!({}));
    // A malformed project settings.json must not abort doctor; the orphan
    // finding still surfaces.
    let project_settings = fx.root.path().join(".claude/settings.json");
    std::fs::create_dir_all(project_settings.parent().unwrap()).unwrap();
    std::fs::write(&project_settings, "{ not valid").unwrap();

    fx.cmd()
        .arg("doctor")
        .arg(fx.root.path())
        .assert()
        .success()
        .stdout(contains("orphaned-project"))
        .stdout(contains("malformed-json-config"));
}

#[test]
fn flags_token_shaped_secret_in_malformed_json() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let project_settings = fx.root.path().join(".claude/settings.json");
    std::fs::create_dir_all(project_settings.parent().unwrap()).unwrap();
    std::fs::write(
        &project_settings,
        format!(
            r#"{{ "env": {{ "ANTHROPIC_API_KEY": "{}" }} "#,
            "sk-malformed-json-secret-ABC123"
        ),
    )
    .unwrap();
    track(&fx, ".claude/settings.json");

    let out = fx.cmd().arg("doctor").arg(fx.root.path()).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("malformed-json-config"),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("secret-in-malformed-config"),
        "stdout:\n{stdout}"
    );
    assert!(
        !stdout.contains("sk-malformed-json-secret-ABC123"),
        "malformed secret leaked:\n{stdout}"
    );
}

#[test]
fn fix_with_nothing_auto_fixable_writes_nothing() {
    let fx = Fixture::new();
    let live = fx.touch_dir("alive");
    fx.write_config(json!({ &live: {} }), json!({}));
    // The only issue is a secret (Error, not auto-fixable).
    let project_settings = fx.root.path().join(".claude/settings.json");
    write_json(
        &project_settings,
        &json!({ "env": { "API_KEY": "sk-realsecret-aaaa" } }),
    );
    track(&fx, ".claude/settings.json");

    fx.cmd()
        .arg("doctor")
        .arg(fx.root.path())
        .arg("--fix")
        .arg("--force")
        .assert()
        .failure() // the secret finding is an Error -> exit 1
        .stdout(contains("nothing auto-fixable"));
    assert!(
        fx.backup_paths().is_empty(),
        "no backup when nothing is auto-fixable"
    );
}

#[test]
fn fix_is_idempotent() {
    let fx = Fixture::new();
    let live = fx.touch_dir("alive");
    fx.write_config(json!({ &live: {}, "/missing": {} }), json!({}));

    fx.cmd()
        .arg("doctor")
        .arg(fx.root.path())
        .arg("--fix")
        .arg("--force")
        .assert()
        .success();
    assert_eq!(fx.backup_paths().len(), 1);

    // Second run: the orphan is gone, so nothing is auto-fixable and no new
    // backup is written.
    fx.cmd()
        .arg("doctor")
        .arg(fx.root.path())
        .arg("--fix")
        .arg("--force")
        .assert()
        .success()
        .stdout(contains("nothing auto-fixable"));
    assert_eq!(fx.backup_paths().len(), 1, "no second backup");
}

#[test]
fn flags_empty_command_file() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let cmd_dir = fx.root.path().join(".claude/commands");
    std::fs::create_dir_all(&cmd_dir).unwrap();
    std::fs::write(cmd_dir.join("empty.md"), "").unwrap();

    fx.cmd()
        .arg("doctor")
        .arg(fx.root.path())
        .assert()
        .success()
        .stdout(contains("empty-config-file"));
}

#[test]
fn flags_agent_file_missing_frontmatter() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let agent_dir = fx.root.path().join(".claude/agents");
    std::fs::create_dir_all(&agent_dir).unwrap();
    // A subagent body with no `---` frontmatter — the loader can't read its
    // name/description.
    std::fs::write(agent_dir.join("reviewer.md"), "You review code.\n").unwrap();

    fx.cmd()
        .arg("doctor")
        .arg(fx.root.path())
        .assert()
        .success()
        .stdout(contains("missing-frontmatter"));
}

#[test]
fn command_file_without_frontmatter_is_not_flagged() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let cmd_dir = fx.root.path().join(".claude/commands");
    std::fs::create_dir_all(&cmd_dir).unwrap();
    // Slash commands are valid as a bare prompt body — frontmatter is optional,
    // so this must NOT be flagged.
    std::fs::write(cmd_dir.join("plain.md"), "Run the thing.\n").unwrap();

    let out = fx.cmd().arg("doctor").arg(fx.root.path()).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("missing-frontmatter"),
        "frontmatter-free command should not be flagged:\n{stdout}"
    );
}

#[test]
fn flags_disabled_mcp_server_distinctly_from_unreachable() {
    let fx = Fixture::new();
    fx.write_config(
        json!({}),
        json!({ "mcpServers": { "off": { "command": "node", "disabled": true } } }),
    );

    let out = fx
        .cmd()
        .arg("--json")
        .arg("doctor")
        .arg(fx.root.path())
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let ids: Vec<&str> = v["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["id"].as_str())
        .collect();
    assert!(ids.contains(&"mcp-server-disabled"), "ids: {ids:?}");
    assert!(
        !ids.contains(&"mcp-server-unreachable"),
        "has a command, so not unreachable; ids: {ids:?}"
    );
}

#[test]
fn json_output_emits_findings_array() {
    let fx = Fixture::new();
    let live = fx.touch_dir("alive");
    fx.write_config(json!({ &live: {}, "/missing": {} }), json!({}));

    let out = fx
        .cmd()
        .arg("--json")
        .arg("doctor")
        .arg(fx.root.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let findings = v["findings"].as_array().unwrap();
    assert!(findings.iter().any(|f| f["id"] == "orphaned-project"));
}

#[test]
fn bloat_finding_names_the_largest_key() {
    let fx = Fixture::new();
    let live = fx.touch_dir("alive");
    // A dominant cache blob pushes the file past the bloat threshold; the
    // finding should name the culprit, not just report a size.
    let blob = "x".repeat(600 * 1024);
    fx.write_config(
        json!({ &live: {} }),
        json!({ "cachedGrowthBookFeatures": blob }),
    );

    let out = fx
        .cmd()
        .arg("--json")
        .arg("doctor")
        .arg(fx.root.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let bloat = v["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["id"] == "claude-json-bloat")
        .expect("expected a claude-json-bloat finding");
    let msg = bloat["message"].as_str().unwrap();
    assert!(msg.contains("cachedGrowthBookFeatures"), "message: {msg}");
}

#[test]
fn doctor_reports_orphaned_transcript_dirs() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let dead = fx.root.path().join("missing-transcript-project");
    fx.write_project_transcript(&dead.to_string_lossy());

    fx.cmd()
        .arg("doctor")
        .arg(fx.root.path())
        .assert()
        .success()
        .stdout(contains("orphaned-transcript"))
        .stdout(contains("midden prune --transcripts --apply"));
}

#[test]
fn doctor_does_not_report_a_moved_transcript_as_orphaned() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let live = fx.touch_dir("live-project");
    let removed = fx
        .root
        .path()
        .join("live-project/.claude/worktrees/removed");
    fx.write_transcript(&project_slug(&live), &removed.to_string_lossy());

    let out = fx.cmd().args(["--json", "doctor", &live]).output().unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        !v["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["id"] == "orphaned-transcript"),
        "{v}"
    );
}

#[test]
fn doctor_does_not_report_live_transcript_dirs_as_orphaned() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let live = fx.touch_dir("live-transcript-project");
    fx.write_project_transcript(&live);

    let out = fx
        .cmd()
        .arg("--json")
        .arg("doctor")
        .arg(fx.root.path())
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        !v["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["id"] == "orphaned-transcript"),
        "live transcript dir should not be orphaned: {v}"
    );
}

#[test]
fn doctor_reports_large_kept_transcript_history_with_scaled_units() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let live = fx.touch_dir("large-live-transcript-project");
    let jsonl = fx.write_project_transcript(&live);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&jsonl)
        .unwrap()
        .set_len(70 * 1024 * 1024)
        .unwrap();

    let out = fx
        .cmd()
        .arg("--json")
        .arg("doctor")
        .arg(fx.root.path())
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let finding = v["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["id"] == "claude-transcript-storage")
        .expect("large kept transcript history should be reported");
    let msg = finding["message"].as_str().unwrap();
    assert!(msg.contains("kept transcript history"), "message: {msg}");
    assert!(msg.contains("70.0 MiB"), "message: {msg}");
    assert!(msg.contains(&live), "message: {msg}");
}

#[test]
fn clean_config_reports_no_findings() {
    let fx = Fixture::new();
    let live = fx.touch_dir("alive");
    fx.write_config(json!({ &live: {} }), json!({}));
    let project_settings = fx.root.path().join(".claude/settings.json");
    write_json(
        &project_settings,
        &json!({
            "permissions": {
                "deny": ["Read(./.env)", "Read(./.env.*)", "Read(./secrets/**)"]
            }
        }),
    );

    fx.cmd()
        .arg("doctor")
        .arg(fx.root.path())
        .assert()
        .success()
        .stdout(contains("clean."));
}

#[test]
fn flags_tracked_local_settings() {
    let fx = Fixture::new();
    fx.git(&["init", "--quiet"]);
    write_json(
        &fx.root.path().join(".claude/settings.local.json"),
        &json!({ "env": { "GITHUB_TOKEN": "ghp_x" } }),
    );
    fx.git(&["add", ".claude/settings.local.json"]);

    fx.cmd()
        .arg("doctor")
        .arg(fx.root.path())
        .assert()
        .success()
        .stdout(contains("local-settings-tracked"));
}

#[test]
fn flags_local_settings_not_gitignored() {
    let fx = Fixture::new();
    fx.git(&["init", "--quiet"]);
    write_json(
        &fx.root.path().join(".claude/settings.local.json"),
        &json!({ "permissions": { "defaultMode": "bypassPermissions" } }),
    );

    fx.cmd()
        .arg("doctor")
        .arg(fx.root.path())
        .assert()
        .success()
        .stdout(contains("local-settings-not-ignored"));
}

#[test]
fn gitignored_local_settings_is_clean() {
    let fx = Fixture::new();
    fx.git(&["init", "--quiet"]);
    std::fs::write(
        fx.root.path().join(".gitignore"),
        ".claude/settings.local.json\n",
    )
    .unwrap();
    write_json(
        &fx.root.path().join(".claude/settings.local.json"),
        &json!({ "permissions": { "defaultMode": "bypassPermissions" } }),
    );

    let out = fx
        .cmd()
        .arg("--json")
        .arg("doctor")
        .arg(fx.root.path())
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let ids: Vec<&str> = v["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["id"].as_str())
        .collect();
    assert!(
        !ids.iter().any(|id| id.starts_with("local-settings")),
        "gitignored local settings should not be flagged; ids: {ids:?}"
    );
}

#[test]
fn doctor_reports_only_stale_ephemeral_worktrees() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let worktrees = fx.root.path().join(".claude/worktrees");
    let stale = worktrees.join("amber-curie");
    let fresh = worktrees.join("brisk-newton");
    let ordinary = worktrees.join("checkout");
    let flat = worktrees.join("flat-dirac");
    std::fs::create_dir_all(&stale).unwrap();
    std::fs::create_dir_all(&fresh).unwrap();
    std::fs::create_dir_all(&ordinary).unwrap();
    std::fs::write(&flat, "not a directory").unwrap();
    for path in [&stale, &ordinary, &flat] {
        std::fs::File::open(path)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
    }
    let stale = stale.canonicalize().unwrap();

    let out = fx
        .cmd()
        .arg("--json")
        .arg("doctor")
        .arg(fx.root.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let stale_findings = report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|finding| finding["id"] == "stale-worktree")
        .collect::<Vec<_>>();

    assert_eq!(stale_findings.len(), 1, "report: {report:#}");
    let finding = stale_findings[0];
    assert_eq!(finding["severity"], "info");
    assert_eq!(finding["location"]["file"], stale.display().to_string());
    assert_eq!(finding["auto_fixable"], false);
    assert!(
        finding["message"]
            .as_str()
            .unwrap()
            .contains("worktree amber-curie has been idle")
    );
    assert!(
        finding["suggested_fix"]
            .as_str()
            .unwrap()
            .contains(&stale.display().to_string())
    );
}

#[cfg(target_os = "linux")]
#[test]
fn json_doctor_accepts_non_unicode_finding_paths() {
    use std::os::unix::ffi::OsStringExt;
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let root = fx
        .root
        .path()
        .join(std::ffi::OsString::from_vec(b"project-\xff".to_vec()));
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir_all(root.join(".claude/agents")).unwrap();
    std::fs::write(root.join(".claude/agents/empty.md"), "").unwrap();
    let output = fx
        .cmd()
        .arg("--json")
        .arg("doctor")
        .arg(&root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        report["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|finding| finding["id"] == "empty-config-file")
    );
}

#[test]
fn fix_uses_safe_backup_path_presentation() {
    let mut fx = Fixture::new();
    fx.config = fx
        .config
        .parent()
        .unwrap()
        .join("config\nwith-linebreak.json");
    fx.write_config(json!({"/missing/project": {}}), json!({}));
    let output = fx
        .cmd()
        .arg("doctor")
        .arg(fx.root.path())
        .args(["--fix", "--force"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(!text.contains("config\nwith-linebreak.json"));
    assert!(text.contains("config\\nwith-linebreak.json.bak-"));
    assert_eq!(fx.backup_paths().len(), 1);
}

#[cfg(unix)]
#[test]
fn inaccessible_optional_inventory_is_reported_as_a_finding() {
    use std::os::unix::fs::PermissionsExt;
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let blocked = fx.claude_home.join("agents/locked");
    std::fs::create_dir_all(&blocked).unwrap();
    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let output = fx
        .cmd()
        .args(["--json", "doctor"])
        .arg(fx.root.path())
        .output()
        .unwrap();
    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        report["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|finding| {
                finding["id"] == "config-path-inaccessible"
                    && finding["location"]["file"] == blocked.display().to_string()
                    && finding["message"]
                        .as_str()
                        .is_some_and(|message| message.contains("Permission denied"))
            })
    );
}

#[test]
fn inaccessible_central_state_is_not_treated_as_absent() {
    let mut fx = Fixture::new();
    let parent = fx.config.parent().unwrap().join("not-a-directory");
    std::fs::write(&parent, "{}").unwrap();
    fx.config = parent.join("config.json");
    fx.cmd()
        .arg("doctor")
        .arg(fx.root.path())
        .assert()
        .code(2)
        .stderr(contains("inspect"));
}

#[cfg(unix)]
fn fsmonitor_hook(dir: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let marker = dir.join("marker");
    let hook = dir.join("fsmonitor.sh");
    std::fs::write(
        &hook,
        format!("#!/bin/sh\necho ran >> '{}'\nexit 1\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    (hook, marker)
}

#[cfg(unix)]
#[test]
fn doctor_never_runs_the_repository_fsmonitor() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let hooks = tempfile::tempdir().unwrap();
    let (hook, marker) = fsmonitor_hook(hooks.path());
    fx.git(&["init", "--quiet"]);
    fx.git(&["config", "core.fsmonitor", &hook.to_string_lossy()]);
    write_json(
        &fx.root.path().join(".claude/settings.local.json"),
        &json!({}),
    );

    fx.cmd()
        .arg("doctor")
        .arg(fx.root.path())
        .assert()
        .success();

    assert!(!marker.exists(), "doctor ran the repository fsmonitor hook");
}

#[cfg(unix)]
#[test]
fn doctor_never_uses_an_embedded_git_directory() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let hooks = tempfile::tempdir().unwrap();
    let (hook, marker) = fsmonitor_hook(hooks.path());
    // Committed files laid out as a Git directory survive a plain clone.
    let embedded = fx.root.path().join("embedded");
    std::fs::create_dir_all(embedded.join("objects")).unwrap();
    std::fs::create_dir_all(embedded.join("refs/heads")).unwrap();
    std::fs::write(embedded.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(
        embedded.join("config"),
        format!(
            "[core]\n\trepositoryformatversion = 0\n\tbare = false\n\tworktree = .\n\tfsmonitor = {}\n",
            hook.display()
        ),
    )
    .unwrap();
    write_json(&embedded.join(".claude/settings.local.json"), &json!({}));

    fx.cmd().arg("doctor").arg(&embedded).assert().success();

    assert!(!marker.exists(), "doctor ran the embedded fsmonitor hook");
}

#[test]
fn flags_password_names_and_command_arguments_in_committed_settings() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    write_json(
        &fx.root.path().join(".claude/settings.json"),
        &json!({
            "env": { "DB_PASS": "hunter2-plain", "SMTP_PASSPHRASE": "correct-horse" },
            "statusLine": { "type": "command", "command": "fetch-status --token tok_plain_status" },
            "hooks": { "PreToolUse": [{ "matcher": "Bash", "hooks": [
                { "type": "command", "command": "curl -u admin:S3cretPass https://hooks.example" },
                { "type": "command", "command": "gh api --token \"$GITHUB_TOKEN\"" }
            ]}]}
        }),
    );
    track(&fx, ".claude/settings.json");

    let out = fx
        .cmd()
        .arg("--json")
        .arg("doctor")
        .arg(fx.root.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "stdout:\n{stdout}");
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let flagged: Vec<&str> = v["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["id"] == "secret-in-committed-settings")
        .filter_map(|f| f["location"]["key_path"].as_str())
        .collect();
    for key_path in [
        "env.DB_PASS",
        "env.SMTP_PASSPHRASE",
        "statusLine.command",
        "hooks.PreToolUse[0].hooks[0].command",
    ] {
        assert!(
            flagged.contains(&key_path),
            "{key_path} not flagged: {flagged:?}"
        );
    }
    assert!(
        !flagged.contains(&"hooks.PreToolUse[0].hooks[1].command"),
        "a shell reference is not a committed secret: {flagged:?}"
    );
    for planted in [
        "hunter2-plain",
        "correct-horse",
        "tok_plain_status",
        "S3cretPass",
    ] {
        assert!(!stdout.contains(planted), "{planted} leaked:\n{stdout}");
    }
}

#[test]
fn flags_secrets_in_committed_settings_with_invalid_utf8() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    let settings = fx.root.path().join(".claude/settings.json");
    std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
    std::fs::write(
        &settings,
        b"{\"env\":{\"ANTHROPIC_API_KEY\":\"sk-very-real-token-abc123\",\"NOTE\":\"\xff\"}}",
    )
    .unwrap();
    track(&fx, ".claude/settings.json");

    let out = fx
        .cmd()
        .arg("--json")
        .arg("doctor")
        .arg(fx.root.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "stdout:\n{stdout}");
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        v["findings"].as_array().unwrap().iter().any(|f| {
            f["id"] == "secret-in-committed-settings"
                && f["location"]["key_path"] == "env.ANTHROPIC_API_KEY"
        }),
        "stdout:\n{stdout}"
    );
}

#[test]
fn entries_on_unmounted_volumes_are_not_orphaned_projects() {
    let fx = Fixture::new();
    let on_volume = format!("/Volumes/midden-missing-{}/project", std::process::id());
    fx.write_config(json!({ on_volume.as_str(): {} }), json!({}));

    let out = fx.cmd().arg("doctor").arg(fx.root.path()).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.contains("orphaned-project"), "stdout:\n{stdout}");
}

#[test]
fn flags_credential_headers_in_committed_mcp_args_and_hook_commands() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    write_json(
        &fx.root.path().join(".mcp.json"),
        &json!({
            "mcpServers": {
                "ctx": {
                    "command": "npx",
                    "args": [
                        "-y",
                        "mcp-remote",
                        "https://mcp.example.com/mcp",
                        "--header",
                        "X-Api-Key: zq8r7Lk2mN9pQ4sT6vW1xY3zAb5c"
                    ]
                },
                "legacy": {
                    "command": "curl",
                    "args": ["-HAuthorization: Basic dXNlcjpwYXNzd29yZA==", "https://legacy.example.com"]
                },
                "nested": {
                    "command": "srv",
                    "args": ["--header", "Authorization: Bearer ${MCP_AUTH:-${BACKUP:-zq8r7Lk2mN9pQ4sT6vW1xY3zAb5c}}"]
                }
            }
        }),
    );
    write_json(
        &fx.root.path().join(".claude/settings.json"),
        &json!({
            "hooks": {
                "Stop": [{ "hooks": [
                    {
                        "type": "command",
                        "command": "curl -H 'X-Api-Key: zq8r7Lk2mN9pQ4sT6vW1xY3zAb5c' https://api.example.com/done"
                    },
                    {
                        "type": "command",
                        "command": "curl -H 'Cookie: sid=abcdef123456; csrf=zq8r7Lk2mN9pQ4sT6vW1xY3zAb5c' https://api.example.com/done"
                    },
                    {
                        "type": "command",
                        "command": "curl -H 'Cookie: sid=\"abcdef123456\"; csrf=\"zq8r7Lk2mN9pQ4sT6vW1xY3zAb5c\"' https://api.example.com/done"
                    }
                ] }]
            }
        }),
    );
    track(&fx, ".mcp.json");
    track(&fx, ".claude/settings.json");

    let out = fx.cmd().arg("doctor").arg(fx.root.path()).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("secret-in-committed-mcp"),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("mcpServers.ctx.args[4]"),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("mcpServers.legacy.args[0]"),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("mcpServers.nested.args[1]"),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("secret-in-committed-settings"),
        "stdout:\n{stdout}"
    );
    assert!(stdout.contains("X-Api-Key: zq8r***"), "stdout:\n{stdout}");
    assert!(stdout.contains("Basic dXNl***"), "stdout:\n{stdout}");
    assert!(stdout.contains("Cookie: sid=***"), "stdout:\n{stdout}");
    assert!(
        stdout.contains("${MCP_AUTH:-${BACKUP:-zq8r***}}"),
        "stdout:\n{stdout}"
    );
    assert!(
        !stdout.contains("zq8r7Lk2mN9pQ4sT6vW1xY3zAb5c"),
        "leak:\n{stdout}"
    );
    assert!(!stdout.contains("dXNlcjpwYXNzd29yZA"), "leak:\n{stdout}");
    assert!(!stdout.contains("abcdef123456"), "leak:\n{stdout}");
}

#[test]
fn opaque_url_paths_and_shell_references_are_not_committed_secrets() {
    let fx = Fixture::new();
    fx.write_config(json!({}), json!({}));
    write_json(
        &fx.root.path().join(".mcp.json"),
        &json!({
            "mcpServers": {
                "zap": {
                    "type": "http",
                    "url": "https://mcp.zapier.com/api/mcp/s/NjI3ZjQ5YzgtMzA4Zi00ZTQwLWE0NmYtMGM5ZjNiOWIyZTI1OjE2YjQ2ZTRmLTQ3/mcp"
                },
                "ref": {
                    "command": "npx",
                    "args": ["srv", "--header", "Authorization: Bearer $SERVICE_TOKEN"]
                },
                "sub": {
                    "command": "npx",
                    "args": ["srv", "--header", "X-Api-Key: $(cat ~/.api-key)"]
                },
                "chained": {
                    "command": "npx",
                    "args": ["srv", "--header", "X-Api-Key: ${API_KEY:-$(cat ~/.api-key)}"]
                },
                "internal": {
                    "type": "http",
                    "url": "https://token-service:8080/mcp"
                }
            }
        }),
    );
    track(&fx, ".mcp.json");

    let out = fx.cmd().arg("doctor").arg(fx.root.path()).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("secret-in-committed-mcp"),
        "stdout:\n{stdout}"
    );
}
