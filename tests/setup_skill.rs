//! Integration tests for R6: packaged `skills/logfog/SKILL.md` frontmatter
//! compliance and `logfog setup` installer (dry-run, write, JSON/TOML round-trip,
//! backup preservation, and idempotency).

use assert_cmd::Command;
use logfog::setup::{parse_skill_frontmatter, ActionStatus, SetupMode, SetupReport, SKILL_MD};
use serde_json::Value;
use std::fs;
use std::path::PathBuf;

fn bin() -> Command {
    Command::cargo_bin("logfog").unwrap()
}

#[test]
fn skill_file_matches_embedded_and_passes_frontmatter_rules() {
    let on_disk = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("skills/logfog/SKILL.md");
    let raw = fs::read_to_string(&on_disk).expect("read skills/logfog/SKILL.md");
    assert_eq!(raw, SKILL_MD, "embedded SKILL_MD must match file on disk");

    let fm = parse_skill_frontmatter(&raw).expect("valid YAML frontmatter");
    assert_eq!(fm.fields.get("name").map(String::as_str), Some("logfog"));
    let desc = fm.fields.get("description").expect("description present");
    assert!(!desc.is_empty());
    assert!(
        desc.chars().count() < 1024,
        "desc len {}",
        desc.chars().count()
    );
    assert!(fm.body_lines < 500, "body lines {}", fm.body_lines);
    assert!(raw.contains("summary --json"));
    assert!(raw.contains("patterns --sort rare"));
    assert!(raw.contains("--budget"));
    assert!(raw.contains("--after"));
}

#[test]
fn setup_dry_run_all_prints_exact_diffs_and_writes_nothing() {
    let project = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();

    // Both implicit default (no --write) and explicit --dry-run must write nothing.
    for extra in [&[][..], &["--dry-run"][..]] {
        let mut cmd = bin();
        cmd.current_dir(project.path())
            .env("HOME", home.path())
            .args(["setup", "--client", "all"])
            .args(extra);
        let out = cmd.assert().success();
        let stdout = String::from_utf8_lossy(&out.get_output().stdout);
        assert!(stdout.contains("dry-run"), "{stdout}");
        assert!(stdout.contains("--- /dev/null"), "{stdout}");
        assert!(
            stdout.contains(".agents/skills/logfog/SKILL.md"),
            "{stdout}"
        );
        assert!(
            stdout.contains(".claude/skills/logfog/SKILL.md"),
            "{stdout}"
        );
        assert!(stdout.contains(".mcp.json"), "{stdout}");
        assert!(stdout.contains(".cursor/mcp.json"), "{stdout}");
        assert!(stdout.contains(".codex/config.toml"), "{stdout}");
        assert!(stdout.contains("[mcp_servers.logfog]"), "{stdout}");

        assert_eq!(
            fs::read_dir(project.path()).unwrap().count(),
            0,
            "dry-run must not write into project dir"
        );
        assert_eq!(
            fs::read_dir(home.path()).unwrap().count(),
            0,
            "dry-run must not write into HOME"
        );
    }
}

#[test]
fn setup_write_project_produces_valid_json_toml_and_is_idempotent() {
    let project = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();

    // First run: creates all 5 files cleanly.
    let first = bin()
        .current_dir(project.path())
        .env("HOME", home.path())
        .args(["setup", "--write", "--client", "all", "--project", "--json"])
        .assert()
        .success();
    let rep1: SetupReport = serde_json::from_slice(&first.get_output().stdout).unwrap();
    assert_eq!(rep1.schema_version, 1);
    assert_eq!(rep1.mode, SetupMode::Write);
    assert_eq!(rep1.actions.len(), 5);
    assert!(rep1
        .actions
        .iter()
        .all(|a| a.status == ActionStatus::Created));
    assert!(rep1.actions.iter().all(|a| a.backup_path.is_none()));

    // Verify installed skill files match SKILL_MD verbatim.
    assert_eq!(
        fs::read_to_string(project.path().join(".agents/skills/logfog/SKILL.md")).unwrap(),
        SKILL_MD
    );
    assert_eq!(
        fs::read_to_string(project.path().join(".claude/skills/logfog/SKILL.md")).unwrap(),
        SKILL_MD
    );

    // Round-trip parse JSON configs.
    for rel in [".mcp.json", ".cursor/mcp.json"] {
        let raw = fs::read_to_string(project.path().join(rel)).unwrap();
        let val: Value = serde_json::from_str(&raw).expect("valid JSON");
        assert_eq!(val["mcpServers"]["logfog"]["command"], "logfog");
        assert_eq!(
            val["mcpServers"]["logfog"]["args"],
            serde_json::json!(["mcp", "--attach", "dev"])
        );
    }

    // Round-trip parse Codex TOML config with `toml`.
    let codex_raw = fs::read_to_string(project.path().join(".codex/config.toml")).unwrap();
    let codex: toml::Value = toml::from_str(&codex_raw).expect("valid TOML");
    assert_eq!(
        codex["mcp_servers"]["logfog"]["command"].as_str(),
        Some("logfog")
    );
    let toml_args: Vec<&str> = codex["mcp_servers"]["logfog"]["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(toml_args, vec!["mcp", "--attach", "dev"]);

    // Second run: strictly idempotent (unchanged, no backups).
    let second = bin()
        .current_dir(project.path())
        .env("HOME", home.path())
        .args(["setup", "--write", "--client", "all", "--project", "--json"])
        .assert()
        .success();
    let rep2: SetupReport = serde_json::from_slice(&second.get_output().stdout).unwrap();
    assert!(rep2
        .actions
        .iter()
        .all(|a| a.status == ActionStatus::Unchanged));
    assert!(rep2.actions.iter().all(|a| a.backup_path.is_none()));
    assert!(!project.path().join(".mcp.json.logfog.bak").exists());
    assert!(!project
        .path()
        .join(".codex/config.toml.logfog.bak")
        .exists());
}

#[test]
fn setup_write_user_preserves_existing_configs_creates_backups_and_merges_cleanly() {
    let project = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();

    // Seed existing user configs with unrelated keys, sibling MCP servers, and TOML comments.
    let orig_claude = r#"{
  "theme": "dark",
  "mcpServers": {
    "other": { "command": "other-mcp", "args": ["--stdio"] }
  }
}
"#;
    fs::write(home.path().join(".claude.json"), orig_claude).unwrap();

    fs::create_dir_all(home.path().join(".codex")).unwrap();
    let orig_codex = "# Personal Codex config\nmodel = \"o3\"\n\n[mcp_servers.existing]\ncommand = \"existing\"\nargs = [\"serve\"]\n\n[mcp_servers.logfog]\ncommand = \"old-logfog\"\nargs = [\"mcp\", \"old.log\"]\n\n[mcp_servers.logfog.env]\nLOGFOG_RETAIN_MB = \"256\"\n";
    fs::write(home.path().join(".codex/config.toml"), orig_codex).unwrap();

    let res = bin()
        .current_dir(project.path())
        .env("HOME", home.path())
        .args([
            "setup",
            "--write",
            "--user",
            "--client",
            "all",
            "--command",
            "/usr/local/bin/logfog",
            "--attach",
            "api",
            "--json",
        ])
        .assert()
        .success();
    let report: SetupReport = serde_json::from_slice(&res.get_output().stdout).unwrap();
    assert_eq!(report.actions.len(), 5);

    // Existing `~/.claude.json` kept `theme` + `other` server, added `logfog`, and backed up original.
    assert_eq!(
        fs::read_to_string(home.path().join(".claude.json.logfog.bak")).unwrap(),
        orig_claude
    );
    let claude: Value =
        serde_json::from_str(&fs::read_to_string(home.path().join(".claude.json")).unwrap())
            .unwrap();
    assert_eq!(claude["theme"], "dark");
    assert_eq!(claude["mcpServers"]["other"]["command"], "other-mcp");
    assert_eq!(
        claude["mcpServers"]["logfog"]["command"],
        "/usr/local/bin/logfog"
    );
    assert_eq!(
        claude["mcpServers"]["logfog"]["args"],
        serde_json::json!(["mcp", "--attach", "api"])
    );

    // Existing `~/.codex/config.toml` kept comments, `model`, `existing`, and `[mcp_servers.logfog.env]`.
    assert_eq!(
        fs::read_to_string(home.path().join(".codex/config.toml.logfog.bak")).unwrap(),
        orig_codex
    );
    let codex_text = fs::read_to_string(home.path().join(".codex/config.toml")).unwrap();
    assert!(
        codex_text.contains("# Personal Codex config"),
        "{codex_text}"
    );
    let codex: toml::Value = toml::from_str(&codex_text).expect("valid merged TOML");
    assert_eq!(codex["model"].as_str(), Some("o3"));
    assert_eq!(
        codex["mcp_servers"]["existing"]["command"].as_str(),
        Some("existing")
    );
    assert_eq!(
        codex["mcp_servers"]["logfog"]["command"].as_str(),
        Some("/usr/local/bin/logfog")
    );
    assert_eq!(
        codex["mcp_servers"]["logfog"]["env"]["LOGFOG_RETAIN_MB"].as_str(),
        Some("256")
    );
    let args: Vec<&str> = codex["mcp_servers"]["logfog"]["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(args, vec!["mcp", "--attach", "api"]);

    // Repeat write is idempotent.
    let res2 = bin()
        .current_dir(project.path())
        .env("HOME", home.path())
        .args([
            "setup",
            "--write",
            "--user",
            "--client",
            "all",
            "--command",
            "/usr/local/bin/logfog",
            "--attach",
            "api",
            "--json",
        ])
        .assert()
        .success();
    let rep2: SetupReport = serde_json::from_slice(&res2.get_output().stdout).unwrap();
    assert!(rep2
        .actions
        .iter()
        .all(|a| a.status == ActionStatus::Unchanged));
}

#[test]
fn setup_supports_skill_only_and_explicit_log_paths() {
    let project = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();

    // --skill-only for cursor installs only .agents/skills/logfog/SKILL.md and no MCP config.
    bin()
        .current_dir(project.path())
        .env("HOME", home.path())
        .args(["setup", "--write", "--client", "cursor", "--skill-only"])
        .assert()
        .success();
    assert!(project
        .path()
        .join(".agents/skills/logfog/SKILL.md")
        .is_file());
    assert!(!project
        .path()
        .join(".claude/skills/logfog/SKILL.md")
        .exists());
    assert!(!project.path().join(".cursor/mcp.json").exists());

    // Explicit log paths override default `--attach dev`.
    bin()
        .current_dir(project.path())
        .env("HOME", home.path())
        .args([
            "setup",
            "--write",
            "--client",
            "cursor",
            "./logs/app.jsonl",
            "./logs/worker.log",
        ])
        .assert()
        .success();
    let cursor: Value =
        serde_json::from_str(&fs::read_to_string(project.path().join(".cursor/mcp.json")).unwrap())
            .unwrap();
    assert_eq!(
        cursor["mcpServers"]["logfog"]["args"],
        serde_json::json!(["mcp", "./logs/app.jsonl", "./logs/worker.log"])
    );
}
