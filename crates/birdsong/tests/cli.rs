// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Run the real plugin commands against a disposable collector.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const CLI: &str = env!("CARGO_BIN_EXE_birdsong");
const CODEX: &str = include_str!("../../../plugins/codex/birdsong/hooks/hooks.json");
const CLAUDE: &str = include_str!("../../../plugins/claude/birdsong/hooks/hooks.json");
const ANTIGRAVITY: &str = include_str!("../../../plugins/antigravity/birdsong/hooks.json");

struct Fixture {
    root: PathBuf,
    server: Option<Child>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop();
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "bs-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join(".git")).unwrap();
        Self { root, server: None }
    }
    fn command(&self) -> Command {
        let mut cmd = Command::new(CLI);
        cmd.env_remove("BIRDSONG_REMOTE")
            .env_remove("CARGO_TARGET_DIR")
            .env("BIRDSONG_HOME", self.root.join("home"))
            .current_dir(&self.root);
        cmd
    }
    fn start(&mut self) {
        self.server = Some(self.command().arg("serve").spawn().unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self
            .command()
            .arg("status")
            .output()
            .unwrap()
            .status
            .success()
        {
            assert!(
                self.server.as_mut().unwrap().try_wait().unwrap().is_none(),
                "server exited"
            );
            assert!(Instant::now() < deadline, "collector readiness timeout");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    fn stop(&mut self) {
        if let Some(mut server) = self.server.take() {
            let _ = server.kill();
            server.wait().unwrap();
        }
    }
    fn query(&self, args: &[&str]) -> Value {
        let result = self.command().args(args).arg("--json").output().unwrap();
        assert!(result.status.success(), "{result:?}");
        let mut value: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(value["version"], 1, "unexpected schema");
        assert_eq!(value["ok"], true, "query failed");
        value["data"].take()
    }
    fn report(&self, args: &[&str], event: &Value, success: bool) -> Value {
        let mut child = self
            .command()
            .env_remove("BIRDSONG_FILES")
            .arg("report")
            .args(args)
            .arg("--json")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        serde_json::to_writer(child.stdin.take().unwrap(), event).unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.success(), success, "{out:?}");
        let (bytes, extra) = if success {
            (out.stdout, out.stderr)
        } else {
            (out.stderr, out.stdout)
        };
        assert!(extra.is_empty(), "unexpected output");
        let response: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(response["version"], 1, "unexpected schema");
        assert_eq!(response["ok"], success, "unexpected status");
        response
    }
    fn hook(&self, manifest: &str, kind: &str, input: Value) {
        self.hook_with_files(manifest, kind, input, true);
    }

    fn hook_with_files(&self, manifest: &str, kind: &str, mut input: Value, files: bool) {
        let plugin: Value = serde_json::from_str(manifest).unwrap();
        let hook = &plugin["hooks"][kind][0]["hooks"][0];
        assert_eq!(hook["type"], "command", "expected shell hook");
        input["session_id"] = json!("same-id");
        input["cwd"] = json!(self.root);
        input["hook_event_name"] = json!(kind);
        let mut proc = Command::new("/bin/sh")
            .arg("-c")
            .arg(hook["command"].as_str().unwrap())
            .env("PATH", Path::new(CLI).parent().unwrap())
            .env("BIRDSONG_HOME", self.root.join("home"))
            .env_remove("BIRDSONG_REMOTE")
            .env_remove("CARGO_TARGET_DIR")
            .env("BIRDSONG_FILES", if files { "1" } else { "0" })
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        proc.stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .unwrap();
        let output = proc.wait_with_output().unwrap();
        assert!(output.status.success(), "host must keep working");
        assert_eq!(output.stdout, b"{}\n", "hooks must return neutral JSON");
        assert!(
            output.stderr.is_empty(),
            "no diagnostics should reach the agent"
        );
    }
    fn antigravity_hook(&self, kind: &str, mut input: Value) {
        let plugin: Value = serde_json::from_str(ANTIGRAVITY).unwrap();
        let event = &plugin["birdsong"][kind][0];
        let hook = if matches!(kind, "PreToolUse" | "PostToolUse") {
            assert!(event["matcher"].is_string(), "expected tool matcher");
            &event["hooks"][0]
        } else {
            event
        };
        assert_eq!(hook["type"], "command", "expected shell hook");
        input["conversationId"] = json!("same-id");
        input["cwd"] = json!(self.root);
        input["hookEventName"] = json!(kind);
        let mut proc = Command::new("/bin/sh")
            .arg("-c")
            .arg(hook["command"].as_str().unwrap())
            .env("PATH", Path::new(CLI).parent().unwrap())
            .env("BIRDSONG_HOME", self.root.join("home"))
            .env_remove("BIRDSONG_REMOTE")
            .env("BIRDSONG_FILES", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        proc.stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .unwrap();
        let output = proc.wait_with_output().unwrap();
        assert!(output.status.success(), "host must keep working");
        assert_eq!(output.stdout, b"{}\n", "hooks must return neutral JSON");
        assert!(
            output.stderr.is_empty(),
            "no diagnostics should reach the agent"
        );
    }
}

#[test]
fn plugins_and_cli_share_one_local_roster() {
    let mut f = Fixture::new();
    f.hook(CODEX, "SessionStart", json!({}));
    let unavailable = f.command().args(["who", "--json"]).output().unwrap();
    assert!(!unavailable.status.success());
    let err: Value = serde_json::from_slice(&unavailable.stderr).unwrap();
    assert_eq!(err["error"]["code"], "unavailable");
    f.start();
    let second = f.command().args(["serve", "--json"]).output().unwrap();
    assert!(!second.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&second.stderr).unwrap()["error"]["code"],
        "busy"
    );
    f.hook(CODEX,"PostToolUse",json!({"tool_name":"apply_patch","tool_input":{"command":"*** Begin Patch\n*** Update File: src/lib.rs\n+x\n*** End Patch"}}));
    f.hook(
        CLAUDE,
        "PostToolUse",
        json!({"tool_name":"Edit","tool_input":{"file_path":f.root.join("src/lib.rs")}}),
    );
    let view = f.query(&["conflicts", "--repo", "."]);
    assert_eq!(view["sessions"].as_array().unwrap().len(), 2);
    assert_eq!(view["conflicts"][0]["file"], "src/lib.rs");
    assert_eq!(
        f.query(&["who", "--file", "src/lib.rs"])["sessions"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    f.hook(CLAUDE, "PermissionRequest", json!({}));
    assert_eq!(
        f.query(&["attention"])["sessions"][0]["session"]["host"],
        "claude"
    );
    f.hook(CLAUDE, "Stop", json!({}));
    assert_eq!(f.query(&["attention"])["sessions"], json!([]));
    f.hook(CODEX, "SessionEnd", json!({}));
    assert_eq!(f.query(&["conflicts"])["conflicts"], json!([]));
    let sample = f.query(&["watch", "--count", "1"]);
    assert_eq!(sample["sessions"][0]["phase"], "idle");
    assert_eq!(f.query(&["status"])["sessions"], 1);
    f.stop();
    f.start();
    assert_eq!(f.query(&["who"])["sessions"], json!([]));
}

#[test]
fn marketplace_entries_point_to_the_bundled_plugins() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for (host, marketplace, manifest) in [
        ("codex", ".agents/plugins/marketplace.json", "plugin.json"),
        (
            "claude",
            ".claude-plugin/marketplace.json",
            ".claude-plugin/plugin.json",
        ),
    ] {
        let read =
            |path: PathBuf| serde_json::from_slice::<Value>(&fs::read(path).unwrap()).unwrap();
        let catalog = read(repo.join(marketplace));
        let entry = &catalog["plugins"][0];
        let source = &entry["source"];
        let path = source.as_str().or_else(|| source["path"].as_str()).unwrap();
        let root = repo.join(path);
        let package = read(root.join(manifest));
        assert_eq!(package["name"], entry["name"]);
        assert!(root.join("skills/roster/SKILL.md").is_file());
        // Codex can enable the skill while discovering zero lifecycle hooks.
        let hook_path = if host == "codex" {
            let declared = &package["extensions"]["com.openai"]["hooks"];
            assert_eq!(declared, "./hooks/hooks.json");
            declared.as_str().unwrap()
        } else {
            "hooks/hooks.json"
        };
        let hooks = read(root.join(hook_path));
        let events = hooks["hooks"].as_object().unwrap();
        for required in [
            "SessionStart",
            "SessionEnd",
            "UserPromptSubmit",
            "PostToolUse",
            "Stop",
            "PermissionRequest",
        ] {
            assert!(events.contains_key(required));
        }
        for event in events.values() {
            let command = event[0]["hooks"][0]["command"].as_str().unwrap();
            assert!(command.starts_with(&format!("birdsong hook {host} ")));
        }
    }
}

#[test]
fn independent_harnesses_share_views_and_retract_only_their_own_sessions() {
    let mut f = Fixture::new();
    let src = f.root.join("src");
    fs::create_dir(&src).unwrap();
    f.start();
    let mut event = json!({"version":1,"session_id":"same-id","cwd":src,"phase":"editing","edits":["lib.rs","./lib.rs"]});
    let hidden = f.report(&["opencode"], &event, true);
    assert_eq!(hidden["data"]["edits"], 0);
    assert_eq!(f.query(&["who"])["sessions"][0]["files_enabled"], false);
    let shown = f.report(&["opencode", "--files"], &event, true);
    assert_eq!(shown["data"]["session"], hidden["data"]["session"]);
    assert_eq!(shown["data"]["edits"], 1);
    assert_eq!(shown["data"]["session"]["host"], "opencode");
    f.hook(
        CLAUDE,
        "PostToolUse",
        json!({"tool_name":"Write","tool_input":{"file_path":"src/lib.rs"}}),
    );
    let conflicts = f.query(&["conflicts", "--repo", ".", "--file", "src/lib.rs"]);
    assert_eq!(conflicts["sessions"].as_array().unwrap().len(), 2);
    assert_eq!(conflicts["conflicts"][0]["file"], "src/lib.rs");
    f.report(&["opencode"], &event, true);
    assert_eq!(f.query(&["conflicts"])["conflicts"], json!([]));

    event["edits"] = json!([]);
    event["phase"] = json!("permission_requested");
    let pi = f.report(&["pi"], &event, true);
    assert_ne!(pi["data"]["session"]["id"], shown["data"]["session"]["id"]);
    assert_eq!(
        f.query(&["attention"])["sessions"][0]["session"]["host"],
        "pi"
    );
    event["agent_id"] = json!("private-child");
    event["phase"] = json!("reading");
    let child = f.report(&["pi"], &event, true);
    assert_ne!(child["data"]["session"]["agent"], "private-child");
    assert_eq!(
        f.query(&["watch", "--count", "1"])["sessions"]
            .as_array()
            .unwrap()
            .len(),
        4
    );
    event["phase"] = json!("ended");
    assert_eq!(f.report(&["pi"], &event, true)["data"]["removed"], 1);
    event["phase"] = json!("idle");
    f.report(&["pi"], &event, true);
    event.as_object_mut().unwrap().remove("agent_id");
    event["phase"] = json!("ended");
    assert_eq!(f.report(&["pi"], &event, true)["data"]["removed"], 2);
    let remaining = f.query(&["who"]);
    assert_eq!(remaining["sessions"].as_array().unwrap().len(), 2);
    assert!(
        remaining["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["session"]["host"] != "pi")
    );
}

#[test]
fn reports_reject_outside_paths_and_unknown_versions_before_publication() {
    let mut f = Fixture::new();
    f.start();
    symlink(f.root.parent().unwrap(), f.root.join("outside")).unwrap();
    symlink(f.root.join("unknown"), f.root.join("dangling")).unwrap();
    let mut event = json!({"version":1,"session_id":"private-id","cwd":f.root,"phase":"editing"});
    for bad in ["outside/private.rs", "dangling", "../file"] {
        event["edits"] = json!(["valid.rs", bad]);
        let error = f.report(&["antigravity", "--files"], &event, false);
        assert_eq!(error["error"]["code"], "invalid_input");
        assert!(!error.to_string().contains("private"));
    }
    event["edits"] = json!([]);
    event["version"] = json!(2);
    assert_eq!(
        f.report(&["antigravity"], &event, false)["error"]["code"],
        "invalid_input"
    );
    assert_eq!(f.query(&["status"])["sequence"], 0);
}

#[test]
fn combined_watch_serves_clients_and_only_filters_its_display() {
    let mut f = Fixture::new();
    let mut child = f
        .command()
        .args([
            "serve",
            "--watch",
            "--json",
            "--repo",
            ".",
            "--file",
            "lib.rs",
            "--interval",
            "1",
            "--lease-secs",
            "30",
            "--approval-secs",
            "600",
            "--edit-secs",
            "20",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    f.server = Some(child);

    // Wait for rendered frames rather than guessing when the listener is ready.
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if tx.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    let sample = || {
        let line = rx.recv_timeout(Duration::from_secs(6)).unwrap();
        let frame: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(frame["ok"], true, "expected successful roster");
        assert_eq!(frame["version"], 1, "expected the usual JSON envelope");
        frame["data"].clone()
    };
    assert_eq!(sample(), f.query(&["watch", "--count", "1"]));
    let status = f.query(&["status"]);
    assert_eq!(status["lease_ms"], 30000);
    assert_eq!(status["approval_lease_ms"], 600_000);
    assert_eq!(status["edit_window_ms"], 20000);
    let busy = f
        .command()
        .args(["serve", "--watch", "--count", "1", "--json"])
        .output()
        .unwrap();
    assert!(!busy.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&busy.stderr).unwrap()["error"]["code"],
        "busy"
    );

    let other = f.root.join("other");
    fs::create_dir_all(other.join(".git")).unwrap();
    f.report(
        &["opencode", "--files"],
        &json!({
            "version":1,"session_id":"a","cwd":other,"phase":"working","edits":["lib.rs"]
        }),
        true,
    );
    f.report(
        &["pi", "--files"],
        &json!({
            "version": 1, "session_id": "b", "cwd": f.root,
            "phase": "editing", "edits": ["lib.rs", "secret.rs"]
        }),
        true,
    );
    assert_eq!(f.query(&["who"])["sessions"].as_array().unwrap().len(), 2);
    let deadline = Instant::now() + Duration::from_secs(6);
    let frame = loop {
        let next = sample();
        if next["sessions"] != json!([]) {
            break next;
        }
        assert!(Instant::now() < deadline, "watch never showed the edit");
    };
    assert_eq!(frame["sessions"].as_array().unwrap().len(), 1);
    let row = &frame["sessions"][0];
    assert_eq!(row["session"]["host"], "pi");
    assert_eq!(row["recent_edits"].as_array().unwrap().len(), 1);
    assert_eq!(row["recent_edits"][0]["file"], "lib.rs");

    f.stop();
    reader.join().unwrap();
    f.start();
    assert_eq!(f.query(&["status"])["sessions"], 0);
}

#[test]
fn finite_combined_watch_releases_the_socket_and_lock() {
    let f = Fixture::new();
    for args in [
        vec!["serve", "--count", "1"],
        vec!["serve", "--watch", "--repo", "missing", "--count", "1"],
    ] {
        let invalid = f.command().args(args).output().unwrap();
        assert!(!invalid.status.success());
        assert!(!f.root.join("home/collector.sock").exists());
    }
    for _ in 0..2 {
        let output = f
            .command()
            .args(["serve", "--watch", "--count", "1"])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        let text = String::from_utf8(output.stdout).unwrap();
        assert_eq!(text.matches("Birdsong  /  Roster").count(), 1);
        assert!(!text.contains('\x1b'));
        assert!(!f.root.join("home/collector.sock").exists());
    }
}

#[test]
fn idle_connections_do_not_block_status_or_reports() {
    let mut f = Fixture::new();
    f.start();
    let idle: Vec<_> = (0..6)
        .map(|_| UnixStream::connect(f.root.join("home/collector.sock")).unwrap())
        .collect();
    assert_eq!(f.query(&["status"])["sessions"], 0);
    f.report(
        &["pi"],
        &json!({"version":1,"cwd":f.root,"session_id":"s","phase":"working"}),
        true,
    );
    assert_eq!(f.query(&["who"])["sessions"][0]["phase"], "working");
    drop(idle);
}

#[test]
fn handles_survive_restarts_and_are_scoped_to_the_collector_home() {
    let mut first = Fixture::new();
    let mut second = Fixture::new();
    let input = json!({"version":1,"session_id":"same","agent_id":"child","cwd":first.root,"phase":"ready"});
    let ids = |f: &Fixture| {
        let result = f.report(&["pi"], &input, true);
        let rows = f.query(&["who", "--repo", input["cwd"].as_str().unwrap()]);
        let row = &rows["sessions"][0];
        assert_eq!(
            row["session"], result["data"]["session"],
            "client and collector agree"
        );
        (
            row["session"]["id"].clone(),
            row["session"]["agent"].clone(),
            row["workspace"]["id"].clone(),
        )
    };
    first.start();
    let original = ids(&first);
    let key = first.root.join("home/identity.key");
    let meta = key.symlink_metadata().unwrap();
    assert_eq!(meta.len(), 32);
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    first.stop();
    first.start();
    assert_eq!(ids(&first), original);
    second.start();
    let different = ids(&second);
    assert_ne!(different.0, original.0);
    assert_ne!(different.1, original.1);
    assert_ne!(different.2, original.2);
}

#[test]
fn invalid_identity_key_is_never_replaced_silently() {
    let f = Fixture::new();
    let home = f.root.join("home");
    fs::create_dir(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    let key = home.join("identity.key");
    for (len, mode) in [(7, 0o600), (32, 0o644)] {
        fs::write(&key, vec![0_u8; len]).unwrap();
        fs::set_permissions(&key, fs::Permissions::from_mode(mode)).unwrap();
        let out = f
            .command()
            .args(["serve", "--watch", "--count", "1", "--json"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert_eq!(
            serde_json::from_slice::<Value>(&out.stderr).unwrap()["error"]["code"],
            "identity_key"
        );
        assert_eq!(fs::metadata(&key).unwrap().len(), len as u64);
    }
}

#[test]
fn roster_colors_are_optional_and_never_enter_json() {
    let mut f = Fixture::new();
    f.start();
    for (host, phase) in [
        ("codex", "permission_requested"),
        ("claude", "failed"),
        ("example-long-host-name", "editing"),
    ] {
        f.report(
            &[host, "--files"],
            &json!({
                "version":1,"session_id":"color","cwd":f.root,"phase":phase,"edits":["src/main.rs"]
            }),
            true,
        );
    }
    let render = |args: &[&str]| {
        let output = f
            .command()
            .args(["watch", "--count", "1"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let plain = render(&[]);
    assert!(!plain.contains('\x1b'));
    let mut columns = plain
        .lines()
        .filter(|line| line.starts_with("  !") || line.starts_with("  •"))
        .map(|line| {
            line.split_whitespace()
                .nth(2)
                .map(|actor| line.split_once(actor).unwrap().0.chars().count())
                .unwrap()
        });
    let first = columns.next().unwrap();
    assert!(columns.all(|width| width == first));
    assert!(!render(&["--color", "never"]).contains('\x1b'));
    let colored = render(&["--color", "always"]);
    assert!(colored.contains("\x1b["));
    for text in [
        "permission requested",
        "failed",
        "editing",
        "shared",
        "Claude",
        "Codex",
    ] {
        assert!(
            colored.contains(&format!("m{text}")),
            "missing color on {text}"
        );
    }
    let json = render(&["--color", "always", "--json"]);
    assert!(!json.contains('\x1b'));
    assert_eq!(
        serde_json::from_str::<Value>(&json).unwrap()["data"]["sessions"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}

#[test]
fn status_and_doctor_distinguish_setup_from_recent_activity() {
    let mut f = Fixture::new();
    f.start();
    symlink(CLI, f.root.join("birdsong")).unwrap();
    let codex = f.root.join("codex");
    fs::write(
        &codex,
        r#"#!/bin/sh
echo '{"installed":[{"pluginId":"birdsong@birdsong-local","enabled":true,"version":"0.1.1"}]}'
"#,
    )
    .unwrap();
    fs::set_permissions(&codex, fs::Permissions::from_mode(0o700)).unwrap();
    let render = |args: &[&str]| {
        let output = f
            .command()
            .env("HOME", &f.root)
            .env("PATH", &f.root)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        if args.contains(&"--json") {
            assert!(output.stderr.is_empty());
        }
        String::from_utf8(output.stdout).unwrap()
    };
    for args in [&["status"][..], &["doctor"], &["plugins", "list"]] {
        let mut cmd = args.to_vec();
        assert!(!render(&cmd).contains('\x1b'));
        cmd.extend(["--color", "always"]);
        assert!(render(&cmd).contains("\x1b["));
        cmd.push("--json");
        let response: Value = serde_json::from_str(&render(&cmd)).unwrap();
        assert!(!response.to_string().contains("\\u001b"));
    }
    let status = render(&["status", "--color", "never"]);
    assert!(status.contains("0 sessions") && status.contains("birdsong doctor"));
    assert!(status.contains("5m session lease") && status.contains("1m edit window"));
    let setup = render(&["doctor"]);
    assert!(setup.contains("Installed and enabled") && setup.contains("No recent sessions"));
    assert!(setup.contains("/hooks"));
    f.hook(CODEX, "SessionStart", json!({}));
    let active = render(&["doctor"]);
    assert!(active.contains("1 session on roster"));
    let report: Value = serde_json::from_str(&render(&["doctor", "--json"])).unwrap();
    assert_eq!(report["data"]["plugins"][0]["recent_sessions"], 1);
    assert_eq!(report["data"]["plugins"][1]["recent_sessions"], 0);
    assert!(!render(&["status"]).contains("recent sessions"));
}

#[test]
fn host_packages_agree_on_skills_and_shared_hook_behavior() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins");
    let read = |host: &str, file: &str| {
        fs::read_to_string(root.join(host).join("birdsong").join(file)).unwrap()
    };
    let skill = "skills/roster/SKILL.md";
    assert_eq!(read("codex", skill), read("claude", skill));
    assert_eq!(read("codex", skill), read("antigravity", skill));
    let hooks = |host: &str, extras: &[&str]| {
        let normalized = read(host, "hooks/hooks.json")
            .replace(&format!("birdsong hook {host} "), "birdsong hook HOST ");
        let mut data: Value = serde_json::from_str(&normalized).unwrap();
        let events = data["hooks"].as_object_mut().unwrap();
        for name in extras {
            assert!(events.remove(*name).is_some(), "missing {name} in {host}");
        }
        data
    };
    assert_eq!(
        hooks("codex", &["Interrupt"]),
        hooks(
            "claude",
            &["PermissionDenied", "PostToolUseFailure", "StopFailure"]
        )
    );

    // Antigravity requires root-level hooks.json with flat lifecycle hooks and
    // matcher-grouped tool hooks.
    let agy_hooks: Value = serde_json::from_str(&read("antigravity", "hooks.json")).unwrap();
    let agy_spec = agy_hooks["birdsong"].as_object().unwrap();
    for flat in ["SessionStart", "PreInvocation", "Stop"] {
        let cmd = agy_spec[flat][0]["command"].as_str().unwrap();
        assert!(cmd.starts_with("birdsong hook antigravity "));
    }
    for grouped in ["PreToolUse", "PostToolUse"] {
        assert_eq!(agy_spec[grouped][0]["matcher"], "*");
        let cmd = agy_spec[grouped][0]["hooks"][0]["command"]
            .as_str()
            .unwrap();
        assert!(cmd.starts_with("birdsong hook antigravity "));
    }

    // Hosts cache updates independently. A hook-only fix can bump one patch.
    for (host, path) in [
        ("codex", "plugin.json"),
        ("claude", ".claude-plugin/plugin.json"),
        ("antigravity", "plugin.json"),
    ] {
        let manifest: Value = serde_json::from_str(&read(host, path)).unwrap();
        let (line, patch) = manifest["version"]
            .as_str()
            .unwrap()
            .rsplit_once('.')
            .unwrap();
        assert_eq!(
            line,
            concat!(
                env!("CARGO_PKG_VERSION_MAJOR"),
                ".",
                env!("CARGO_PKG_VERSION_MINOR")
            )
        );
        assert!(patch.parse::<u64>().is_ok());
    }
}

struct Live {
    child: Child,
    lines: std::sync::mpsc::Receiver<String>,
}

impl Live {
    fn open(f: &Fixture, args: &[&str]) -> Self {
        Self::from_command(f.command(), args)
    }

    fn from_command(mut command: Command, args: &[&str]) -> Self {
        let mut child = command
            .args(args)
            .args(["--json", "--color", "always"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if tx.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        Self { child, lines }
    }

    fn next(&self) -> Value {
        self.next_with_timeout(6)
    }

    fn next_with_timeout(&self, seconds: u64) -> Value {
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(seconds))
            .expect("missing stream frame");
        let value: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["version"], 1, "stream schema changed");
        assert_eq!(value["ok"], true, "expected a successful frame");
        value["data"].clone()
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        let _ = self.child.kill();
        self.child.wait().unwrap();
    }
}

#[test]
fn subscriptions_capture_brief_attention_and_overlap_without_duplicate_alerts() {
    let mut f = Fixture::new();
    f.start();
    let event = |host, phase, paths: &[&str]| {
        f.report(&[host, "--files"], &json!({"version":1,"session_id":"private-id","cwd":f.root,"phase":phase,"edits":paths}), true);
    };
    event("pi", "working", &["demo.rs", "hidden.rs"]);
    let mut live = Live::open(
        &f,
        &[
            "subscribe",
            "--repo",
            ".",
            "--file",
            "demo.rs",
            "--events",
            "conflicts,attention",
            "--count",
            "4",
        ],
    );
    let baseline = live.next();
    assert_eq!(baseline["kind"], "baseline");
    assert_eq!(baseline["events"], json!([]));
    event("other", "permission_requested", &["hidden.rs"]);
    event("other", "permission_requested", &["demo.rs"]);
    event("other", "permission_requested", &["demo.rs"]);
    event("other", "working", &[]);
    event("other", "ended", &[]);
    let delta = live.next();
    assert_eq!(delta["kind"], "delta");
    let text = delta.to_string();
    assert!(!text.contains("hidden.rs") && !text.contains("private-id"));
    assert_eq!(delta["events"].as_array().unwrap().len(), 2);
    assert_eq!(delta["events"][0]["phase"], "permission_requested");
    assert_eq!(delta["events"][1]["file"], "demo.rs");
    assert_eq!(delta["events"][1]["sessions"].as_array().unwrap().len(), 2);
    let cleared = live.next();
    assert_eq!(cleared["events"][0]["kind"], "attention");
    assert!(cleared["events"][0]["phase"].is_null());
    assert_eq!(live.next()["events"][0]["sessions"], json!([]));
    assert!(matches!(
        live.lines.recv_timeout(Duration::from_secs(5)),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
    ));
    assert!(live.child.wait().unwrap().success());
}

#[test]
fn streaming_connections_leave_workers_available_and_stop_on_disconnect() {
    let mut f = Fixture::new();
    f.start();
    let mut streams = Vec::new();
    for _ in 0..17 {
        let mut socket = UnixStream::connect(f.root.join("home/collector.sock")).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(4)))
            .unwrap();
        writeln!(
            socket,
            "{}",
            json!({"version":1,"payload":{"birdsong_version":1,"message":{"Watch":{"Subscribe":{"scope":"All","generation":1}}}}})
        )
        .unwrap();
        let mut reader = BufReader::new(socket);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let response: Value = serde_json::from_str(&line).unwrap();
        let baseline = &response["payload"]["message"]["Update"]["event"]["Baseline"];
        assert_eq!(baseline["generation"], 1);
        assert_eq!(baseline["snapshots"], json!([]));
        streams.push(reader);
    }
    assert_eq!(streams.len(), 17);
    let mut live = Live::open(&f, &["subscribe"]);
    assert_eq!(live.next()["kind"], "baseline");
    let watch = Live::open(&f, &["watch", "--interval", "3600"]);
    assert_eq!(watch.next()["sessions"], json!([]));
    f.hook(CODEX, "SessionStart", json!({}));
    assert_eq!(f.query(&["status"])["sessions"], 1);
    assert_eq!(live.next()["events"][0]["kind"], "presence");
    assert_eq!(watch.next()["sessions"][0]["session"]["host"], "codex");
    f.stop();
    assert!(matches!(
        live.lines.recv_timeout(Duration::from_secs(5)),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
    ));
    assert!(!live.child.wait().unwrap().success());
    let err: Value = serde_json::from_reader(live.child.stderr.take().unwrap()).unwrap();
    assert_eq!(err["error"]["code"], "stream_closed");
}

#[test]
fn expiration_reaches_an_idle_subscriber_without_an_rpc() {
    let mut f = Fixture::new();
    f.server = Some(
        f.command()
            .args(["serve", "--lease-secs", "1"])
            .spawn()
            .unwrap(),
    );
    let start = Instant::now();
    while !f.command().arg("status").output().unwrap().status.success() {
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(10));
    }
    let live = Live::open(&f, &["subscribe", "--events", "presence"]);
    assert_eq!(live.next()["events"], json!([]));
    f.hook(CODEX, "SessionStart", json!({}));
    let observed = live.next();
    assert_eq!(observed["events"][0]["state"]["phase"], "ready");
    let expired = live.next();
    assert_eq!(
        expired["events"][0]["session"],
        observed["events"][0]["session"]
    );
    assert_eq!(expired["events"][0]["state"], Value::Null);
}

#[test]
fn untagged_reports_get_an_upgrade_error_before_dispatch() {
    let mut f = Fixture::new();
    f.start();
    let mut socket = UnixStream::connect(f.root.join("home/collector.sock")).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(4)))
        .unwrap();
    let legacy = json!({"version":1,"payload":{"Report":{
        "session":{"host":"codex","id":"0123456789abcdef"},
        "workspace":{"name":"demo","id":"0123456789abcdef"},
        "phase":"working","files_enabled":false,"edits":[]
    }}});
    writeln!(socket, "{legacy}").unwrap();
    let mut line = String::new();
    BufReader::new(socket).read_line(&mut line).unwrap();
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(reply["version"], 1);
    assert_eq!(reply["payload"]["Failed"]["code"], "protocol_mismatch");
    assert_eq!(f.query(&["status"])["sequence"], 0);
}

#[test]
fn pre_subscription_collectors_get_an_actionable_upgrade_diagnostic() {
    let f = Fixture::new();
    let home = f.root.join("home");
    fs::create_dir(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(home.join("identity.key"), [1; 32]).unwrap();
    fs::set_permissions(home.join("identity.key"), fs::Permissions::from_mode(0o600)).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(home.join("collector.sock")).unwrap();
    let worker = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(&mut socket).read_line(&mut line).unwrap();
        assert!(
            line.contains("Subscribe"),
            "expected subscription handshake"
        );
        writeln!(socket,"{}",json!({"version":1,"payload":{"Failed":{"code":"invalid_input","message":"Invalid Birdsong socket message"}}})).unwrap();
    });
    let result = f.command().args(["subscribe", "--json"]).output().unwrap();
    assert!(!result.status.success());
    assert!(result.stdout.is_empty());
    let err: Value = serde_json::from_slice(&result.stderr).unwrap();
    assert_eq!(err["error"]["code"], "protocol_mismatch");
    assert!(
        err["error"]["message"]
            .as_str()
            .unwrap()
            .contains("restart")
    );
    worker.join().unwrap();
}

#[cfg(feature = "lan")]
mod lan {
    use super::*;

    struct Pair {
        f: Fixture,
        address: String,
        pin: String,
        client: PathBuf,
    }

    impl Pair {
        fn start() -> Self {
            Self::serve(&[])
        }

        fn serve(extra: &[&str]) -> Self {
            let mut f = Fixture::new();
            let (address, pin) = Self::listen(&mut f, "127.0.0.1:0", extra);
            let client = f.root.join("client");
            fs::create_dir(&client).unwrap();
            fs::set_permissions(&client, fs::Permissions::from_mode(0o700)).unwrap();
            fs::copy(f.root.join("home/lan.key"), client.join("lan.key")).unwrap();
            Self {
                f,
                address,
                pin,
                client,
            }
        }

        fn listen(f: &mut Fixture, bind: &str, extra: &[&str]) -> (String, String) {
            let server = f
                .command()
                .args(["serve", "--listen", bind])
                .args(extra)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            f.server = Some(server);
            let stderr = f.server.as_mut().unwrap().stderr.take().unwrap();
            let mut lines = BufReader::new(stderr).lines();
            let line = lines.next().unwrap().unwrap();
            let (address, pin) = line
                .strip_prefix("WebTransport ")
                .unwrap()
                .split_once("  BIRDSONG_PIN=")
                .unwrap();
            if extra.contains(&"--watch") {
                let stdout = f.server.as_mut().unwrap().stdout.as_mut().unwrap();
                let first = BufReader::new(stdout).lines().next().unwrap().unwrap();
                assert_eq!(
                    serde_json::from_str::<Value>(&first).unwrap()["data"]["sessions"],
                    json!([]),
                    "combined collector should start with an empty roster"
                );
            } else {
                assert!(
                    lines.next().unwrap().unwrap().contains("Listening"),
                    "local socket did not start"
                );
            }
            (address.to_owned(), pin.to_owned())
        }

        fn restart(&mut self) {
            self.f.stop();
            let (address, pin) = Self::listen(&mut self.f, &self.address, &[]);
            assert_eq!(address, self.address, "collector changed addresses");
            assert_eq!(
                pin, self.pin,
                "collector changed its certificate on restart"
            );
        }

        fn remote(&self, device: &str) -> Command {
            let mut cmd = self.f.command();
            cmd.env("BIRDSONG_HOME", &self.client)
                .env("BIRDSONG_REMOTE", &self.address)
                .env("BIRDSONG_PIN", &self.pin)
                .env("BIRDSONG_DEVICE", device);
            cmd
        }

        fn report(&self, device: &str, phase: &str) {
            let mut child = self
                .remote(device)
                .args(["report", "pi"])
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            serde_json::to_writer(
                child.stdin.take().unwrap(),
                &json!({"version":1, "session_id":"same", "cwd":self.f.root, "phase":phase}),
            )
            .unwrap();
            assert!(child.wait().unwrap().success(), "remote report failed");
        }
    }

    #[test]
    fn finite_collector_exits_with_an_idle_network_subscriber() {
        // Count the initial roster and one local update. A count of one
        // would let the collector exit before the network watch connects.
        let mut pair = Pair::serve(&["--watch", "--json", "--count", "2", "--interval", "3600"]);
        let remote = Live::from_command(pair.remote("pc"), &["subscribe", "--repo", "."]);
        assert_eq!(remote.next()["kind"], "baseline");
        // The remote device has a different workspace key, so its read stays idle.
        let start = Instant::now();
        pair.f.hook(CODEX, "SessionStart", json!({}));
        let server = pair.f.server.as_mut().unwrap();
        let exit = loop {
            if let Some(exit) = server.try_wait().unwrap() {
                break exit;
            }
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "collector did not exit"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(exit.success(), "{exit}");
        assert!(!pair.f.root.join("home/collector.sock").exists());
        drop(remote);
    }

    #[test]
    fn paired_clients_and_local_hooks_share_one_live_roster() {
        let pair = Pair::start();
        let live = Live::from_command(pair.remote("pc"), &["subscribe", "--events", "attention"]);
        assert_eq!(live.next()["events"], json!([]));
        pair.f.hook(CODEX, "PermissionRequest", json!({}));
        assert_eq!(live.next()["events"][0]["phase"], "permission_requested");
        pair.report("pc", "permission_requested");
        let event = live.next();
        assert!(
            event["events"][0]["workspace"]["name"]
                .as_str()
                .unwrap()
                .ends_with(" @ pc")
        );
        pair.report("other", "working");
        let all = pair.f.query(&["who"]);
        assert_eq!(all["sessions"].as_array().unwrap().len(), 3);
        let result = pair
            .remote("pc")
            .args(["watch", "--repo", ".", "--count", "1", "--json"])
            .output()
            .unwrap();
        let view: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(view["data"]["sessions"].as_array().unwrap().len(), 1);
        assert!(
            view["data"]["sessions"][0]["expires_in_ms"]
                .as_u64()
                .unwrap()
                > 300_000
        );
        pair.report("pc", "ended");
        assert!(live.next()["events"][0]["phase"].is_null());
        assert_eq!(pair.f.query(&["status"])["sessions"], 2);
        assert!(!pair.client.join("identity.key").exists());
    }

    #[test]
    #[ignore = "requires multicast on loopback"]
    fn discovered_service_has_the_same_pinned_watch_as_an_explicit_address() {
        let name = format!("bs-test-{}", std::process::id());
        let pair = Pair::serve(&["--advertise", &name]);
        let found = pair.f.query(&["discover", "--timeout-ms", "2500"]);
        assert_eq!(found[&name], json!([pair.address]));
        pair.f.hook(CODEX, "PermissionRequest", json!({}));
        let read = |remote: &str| {
            let result = pair
                .remote("pc")
                .env("BIRDSONG_REMOTE", remote)
                .args([
                    "subscribe",
                    "--events",
                    "attention",
                    "--count",
                    "1",
                    "--json",
                ])
                .output()
                .unwrap();
            assert!(result.status.success(), "{result:?}");
            serde_json::from_slice::<Value>(&result.stdout).unwrap()
        };
        let baseline = read(&format!("@{name}"));
        assert_eq!(
            baseline["data"]["events"][0]["phase"],
            "permission_requested"
        );
        assert_eq!(baseline, read(&pair.address));
    }

    #[test]
    fn collector_reuses_private_tls_identity_and_rejects_corruption() {
        let mut pair = Pair::start();
        let file = pair.f.root.join("home/lan-identity.pem");
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert!(!pair.client.join("lan-identity.pem").exists());
        pair.restart();
        pair.report("pc", "working");
        assert_eq!(pair.f.query(&["status"])["sessions"], 1);
        pair.f.stop();
        fs::write(&file, "broken").unwrap();
        let result = pair
            .f
            .command()
            .args([
                "serve",
                "--listen",
                "127.0.0.1:0",
                "--watch",
                "--count",
                "1",
                "--json",
            ])
            .output()
            .unwrap();
        assert!(!result.status.success());
        let err: Value = serde_json::from_slice(&result.stderr).unwrap();
        assert_eq!(err["error"]["code"], "identity_key");
        assert_eq!(fs::read(file).unwrap(), b"broken");
    }

    #[test]
    fn remote_readers_replace_old_state_even_on_an_empty_restart() {
        let mut pair = Pair::start();
        pair.report("pc", "permission_requested");
        let attention = Live::from_command(
            pair.remote("pc"),
            &["subscribe", "--repo", ".", "--events", "attention"],
        );
        let roster = Live::from_command(
            pair.remote("pc"),
            &["watch", "--repo", ".", "--interval", "3600"],
        );
        assert_eq!(
            attention.next()["events"][0]["phase"],
            "permission_requested"
        );
        assert_eq!(roster.next()["sessions"].as_array().unwrap().len(), 1);

        pair.restart();
        assert_eq!(
            attention.next_with_timeout(15),
            json!({"kind":"baseline","sequence":0,"events":[]})
        );
        assert_eq!(roster.next_with_timeout(15)["sessions"], json!([]));

        pair.report("other", "permission_requested");
        pair.report("pc", "permission_requested");
        let delta = attention.next();
        assert_eq!(delta["kind"], "delta");
        assert_eq!(delta["events"][0]["phase"], "permission_requested");
        assert!(
            delta["events"][0]["workspace"]["name"]
                .as_str()
                .unwrap()
                .ends_with(" @ pc")
        );
        assert_eq!(roster.next()["sessions"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn wrong_pin_or_key_cannot_query_the_collector() {
        let pair = Pair::start();
        let result = pair
            .remote("pc")
            .env("BIRDSONG_PIN", vec!["00"; 32].join(":"))
            .args(["status", "--json"])
            .output()
            .unwrap();
        assert!(!result.status.success());
        assert!(result.stdout.is_empty());
        fs::write(pair.client.join("lan.key"), [7; 32]).unwrap();
        let result = pair
            .remote("pc")
            .args(["status", "--json"])
            .output()
            .unwrap();
        assert!(!result.status.success());
        let error: Value = serde_json::from_slice(&result.stderr).unwrap();
        assert_eq!(error["error"]["code"], "verification_failed", "{error}");
    }
}

#[test]
fn antigravity_plugin_lifecycle_and_hooks_work_end_to_end() {
    let mut f = Fixture::new();
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let home = f.root.join("user-home");
    fs::create_dir(&home).unwrap();
    symlink(CLI, f.root.join("birdsong")).unwrap();

    // Hook returns neutral JSON even before the collector is running.
    f.antigravity_hook("SessionStart", json!({}));

    let run_cli = |f: &Fixture, args: &[&str], ok: bool| -> Value {
        let output = f
            .command()
            .env("HOME", &home)
            .env("PATH", &f.root)
            .args(args)
            .arg("--json")
            .output()
            .unwrap();
        assert_eq!(output.status.success(), ok, "{output:?}");
        let bytes = if ok { output.stdout } else { output.stderr };
        serde_json::from_slice(&bytes).unwrap()
    };

    // Without ~/.gemini/config, Antigravity reports host_missing.
    let listed = run_cli(&f, &["plugins", "list"], true);
    assert_eq!(listed["data"]["plugins"][2]["host"], "antigravity");
    assert_eq!(listed["data"]["plugins"][2]["state"], "host_missing");

    // Create ~/.gemini/config and install the bundle from the checkout.
    let agy_config = home.join(".gemini/config");
    fs::create_dir_all(&agy_config).unwrap();
    let installed = run_cli(
        &f,
        &["install", "antigravity", "--source", repo.to_str().unwrap()],
        true,
    );
    assert_eq!(installed["data"]["plugins"][0]["state"], "enabled");
    let dest = agy_config.join("plugins/birdsong");
    assert!(dest.join("plugin.json").is_file());
    assert!(dest.join("hooks.json").is_file());
    assert!(dest.join("skills/roster/SKILL.md").is_file());
    assert!(!agy_config.join("config.json").exists());

    // Start the collector and exercise real Antigravity hooks + doctor.
    f.start();
    f.antigravity_hook(
        "PostToolUse",
        json!({
            "toolCall": {
                "name": "edit_file",
                "args": { "Path": f.root.join("src/lib.rs") }
            }
        }),
    );
    f.hook(
        CLAUDE,
        "PostToolUse",
        json!({"tool_name":"Edit","tool_input":{"file_path":f.root.join("src/lib.rs")}}),
    );
    let conflicts = f.query(&["conflicts", "--repo", "."]);
    assert_eq!(conflicts["sessions"].as_array().unwrap().len(), 2);
    assert_eq!(conflicts["conflicts"][0]["file"], "src/lib.rs");

    let doc = run_cli(&f, &["doctor"], true);
    assert_eq!(doc["data"]["plugins"][2]["state"], "enabled");
    assert_eq!(doc["data"]["plugins"][2]["recent_sessions"], 1);

    // Failed tool call appears in attention; normal Stop clears it.
    f.antigravity_hook(
        "PostToolUse",
        json!({
            "toolCall": { "name": "run_command", "args": { "CommandLine": "cargo test" } },
            "error": "exit status 1"
        }),
    );
    assert_eq!(
        f.query(&["attention"])["sessions"][0]["session"]["host"],
        "antigravity"
    );
    f.antigravity_hook("Stop", json!({"terminationReason": "NO_TOOL_CALL"}));
    assert_eq!(f.query(&["attention"])["sessions"], json!([]));

    // Respect user disabled preference in config.json without modifying it.
    let config_bytes = br#"{"plugins":{"birdsong":{"enabled":false}}}"#;
    fs::write(agy_config.join("config.json"), config_bytes).unwrap();
    let disabled = run_cli(&f, &["plugins", "list"], true);
    assert_eq!(disabled["data"]["plugins"][2]["state"], "disabled");
    let reinstalled = run_cli(
        &f,
        &["install", "antigravity", "--source", repo.to_str().unwrap()],
        true,
    );
    assert_eq!(reinstalled["data"]["plugins"][0]["state"], "disabled");
    assert_eq!(
        fs::read(agy_config.join("config.json")).unwrap(),
        config_bytes
    );

    // Uninstall removes only the plugin directory and preserves config.json.
    let removed = run_cli(&f, &["uninstall", "antigravity"], true);
    assert_eq!(removed["data"]["plugins"][0]["state"], "absent");
    assert!(!dest.exists());
    assert_eq!(
        fs::read(agy_config.join("config.json")).unwrap(),
        config_bytes
    );
}

#[test]
fn hooks_report_lock_transitions_without_exposing_target_paths() {
    let mut f = Fixture::new();
    fs::write(f.root.join("Cargo.toml"), "[workspace]").unwrap();
    let profile = f.root.join("target/release");
    fs::create_dir_all(&profile).unwrap();
    let lock = fs::File::create(profile.join(".cargo-build-lock")).unwrap();
    lock.lock().unwrap();
    f.start();
    let stream = Live::open(&f, &["subscribe", "--events", "locks"]);
    assert_eq!(stream.next()["events"], json!([]));
    f.hook(CLAUDE, "SessionStart", json!({}));
    let start = stream.next();
    assert_eq!(start["events"][0]["held"], true);
    assert!(!start.to_string().contains("target/release"));
    let target = &start["events"][0]["target_id"];
    assert_eq!(f.query(&["locks"])["locks"][0]["target_id"], *target);
    lock.unlock().unwrap();
    f.hook(CLAUDE, "Stop", json!({}));
    let end = stream.next();
    assert_eq!(end["events"][0]["held"], false);
    assert_eq!(end["events"][0]["target_id"], *target);
    assert_eq!(f.query(&["status"])["locks"], 0);
}

#[test]
fn observes_actual_cargo_builds_in_both_profiles() {
    let mut f = Fixture::new();
    fs::write(
        f.root.join("Cargo.toml"),
        "[package]\nname='probe_fixture'\nversion='0.0.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::create_dir(f.root.join("src")).unwrap();
    fs::write(f.root.join("src/lib.rs"), "").unwrap();
    // Cargo owns the lock. Keep the build alive until the observer samples it.
    fs::write(
        f.root.join("build.rs"),
        r#"
        fn main() {
            std::fs::write("building", "").unwrap();
            let start = std::time::Instant::now();
            while !std::path::Path::new("release-build").exists() {
                assert!(start.elapsed().as_secs() < 30);
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    "#,
    )
    .unwrap();
    f.start();
    for release in [false, true] {
        let mut cargo = Command::new(env!("CARGO"));
        cargo.current_dir(&f.root).args([
            "build",
            "--offline",
            "--quiet",
            "--target-dir",
            "target",
        ]);
        if release {
            cargo.arg("--release");
        }
        let mut build = cargo.spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !f.root.join("building").exists() {
            assert!(
                build.try_wait().unwrap().is_none(),
                "fixture build exited early"
            );
            assert!(Instant::now() < deadline, "fixture build timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
        let observation = f.query(&["observe", "--once"]);
        fs::write(f.root.join("release-build"), "").unwrap();
        assert!(build.wait().unwrap().success());
        assert_eq!(
            observation["observations"][0]["locks"],
            json!(["cargo_build"])
        );
        assert_eq!(
            f.query(&["observe", "--once"])["observations"][0]["locks"],
            json!([])
        );
        assert_eq!(f.query(&["locks"])["locks"], json!([]));
        fs::remove_file(f.root.join("building")).unwrap();
        fs::remove_file(f.root.join("release-build")).unwrap();
    }
}

#[test]
fn hooks_and_unreadable_probes_cannot_clear_another_target() {
    let mut f = Fixture::new();
    fs::write(f.root.join("Cargo.toml"), "[workspace]").unwrap();
    let custom = f.root.join("custom-target");
    fs::create_dir_all(custom.join("debug")).unwrap();
    let path = custom.join("debug/.cargo-lock");
    let holder = fs::File::create(&path).unwrap();
    holder.lock().unwrap();
    f.start();
    let live = Live::open(&f, &["subscribe", "--events", "locks"]);
    assert_eq!(live.next()["events"], json!([]));
    let observe = || {
        let result = f
            .command()
            .env("CARGO_TARGET_DIR", &custom)
            .args(["observe", "--once", "--json"])
            .output()
            .unwrap();
        assert!(result.status.success());
        serde_json::from_slice::<Value>(&result.stdout).unwrap()
    };
    assert_eq!(
        observe()["data"]["observations"][0]["locks"],
        json!(["cargo_build"])
    );
    let acquired = live.next();
    let id = &acquired["events"][0]["target_id"];
    assert_eq!(id.as_str().unwrap().len(), 16);
    let alias = f.root.join("alias");
    symlink(&custom, &alias).unwrap();
    assert!(
        f.command()
            .env("CARGO_TARGET_DIR", alias)
            .args(["observe", "--once"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(f.query(&["status"])["locks"], 1);
    f.hook(CLAUDE, "SessionStart", json!({}));
    assert_eq!(f.query(&["locks"])["locks"][0]["target_id"], *id);
    fs::rename(&path, custom.join("held")).unwrap();
    symlink(custom.join("held"), &path).unwrap();
    assert_eq!(
        observe()["data"]["observations"][0]["checked"],
        json!(["git_index"])
    );
    assert_eq!(f.query(&["status"])["locks"], 1);
    fs::remove_file(&path).unwrap();
    holder.unlock().unwrap();
    observe();
    let released = live.next();
    assert_eq!(released["events"][0]["target_id"], *id);
    assert_eq!(released["events"][0]["held"], false);
}

#[test]
fn embedded_observer_renews_locks_beyond_short_session_leases() {
    let mut f = Fixture::new();
    fs::write(f.root.join(".git/index.lock"), "").unwrap();
    f.server = Some(
        f.command()
            .args(["serve", "--observe", ".", "--lease-secs", "2"])
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !f.command().arg("status").output().unwrap().status.success() {
        assert!(Instant::now() < deadline, "collector readiness timeout");
        std::thread::sleep(Duration::from_millis(20));
    }
    // Wait for a real renewal. A spurious expiry/reacquisition would reset held_ms.
    loop {
        let data = f.query(&["locks"]);
        let lock = &data["locks"][0];
        assert_eq!(lock["kind"], "git_index");
        let age = lock["age_ms"].as_u64().unwrap();
        let held = lock["held_ms"].as_u64().unwrap();
        if held >= 4000 && age < held {
            break;
        }
        assert!(Instant::now() < deadline, "no renewal before deadline");
        std::thread::sleep(Duration::from_millis(250));
    }
    assert_eq!(f.query(&["status"])["expired"], 0);
}

#[test]
fn special_files_do_not_block_collector_startup() {
    let f = Fixture::new();
    fs::write(f.root.join("Cargo.toml"), "[workspace]").unwrap();
    fs::create_dir_all(f.root.join("target/debug")).unwrap();
    let pipe = f.root.join("target/debug/.cargo-lock");
    assert!(
        Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap()
            .success()
    );
    symlink(&pipe, f.root.join("target/debug/.cargo-build-lock")).unwrap();
    let mut child = f
        .command()
        .args([
            "serve",
            "--observe",
            ".",
            "--watch",
            "--count",
            "1",
            "--json",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("collector blocked opening a special file");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let frame: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(frame["data"]["locks"], json!([]));
}

#[test]
fn cargo_build_lock_observation_surfaces_contention_and_release_end_to_end() {
    let mut f = Fixture::new();
    fs::write(f.root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
    let target = f.root.join("target/debug");
    fs::create_dir_all(&target).unwrap();
    let lock_path = target.join(".cargo-lock");

    // Hold a real exclusive OS lock simulating an active Cargo build.
    let holder = fs::File::options()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    holder.lock().unwrap();

    // `serve --watch --observe . --count 1` immediately sees the lock on its baseline.
    let watch_out = f
        .command()
        .args([
            "serve",
            "--watch",
            "--observe",
            ".",
            "--count",
            "1",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(watch_out.status.success(), "{watch_out:?}");
    let baseline_frame: Value = serde_json::from_slice(&watch_out.stdout).unwrap();
    assert_eq!(baseline_frame["data"]["locks"][0]["kind"], "cargo_build");
    assert_eq!(baseline_frame["data"]["locks"][0]["origin"], "build_lock");

    // Release and start a regular collector to exercise observe + subscribe + contention.
    holder.unlock().unwrap();
    drop(holder);
    f.start();
    let live = Live::open(&f, &["subscribe", "--events", "locks"]);
    assert_eq!(live.next()["events"], json!([]));

    // Re-acquire exclusive lock and report via `birdsong observe --repo . --once`.
    let holder = fs::File::options()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    holder.lock().unwrap();

    let obs = f.query(&["observe", "--repo", ".", "--once"]);
    assert_eq!(obs["observations"][0]["locks"], json!(["cargo_build"]));

    let acquired = live.next();
    assert_eq!(acquired["events"][0]["kind"], "lock");
    assert_eq!(acquired["events"][0]["lock"], "cargo_build");
    assert_eq!(acquired["events"][0]["origin"], "build_lock");
    assert_eq!(acquired["events"][0]["held"], true);

    // Two agents running tools in the locked workspace trigger contention.
    f.hook(
        CLAUDE,
        "PreToolUse",
        json!({"tool_name":"Bash","tool_input":{"command":"cargo test"}}),
    );
    f.hook(
        CODEX,
        "PreToolUse",
        json!({"tool_name":"Bash","tool_input":{"command":"cargo clippy"}}),
    );

    let locks_view = f.query(&["locks", "--repo", "."]);
    assert_eq!(locks_view["locks"].as_array().unwrap().len(), 1);
    assert_eq!(locks_view["locks"][0]["kind"], "cargo_build");
    assert_eq!(locks_view["locks"][0]["possible_contention"], true);
    assert_eq!(
        locks_view["locks"][0]["sessions"].as_array().unwrap().len(),
        2
    );
    assert_eq!(f.query(&["status"])["locks"], 1);
    assert_eq!(f.query(&["status"])["sessions"], 2);

    let who_plain = f
        .command()
        .args(["who", "--color", "never"])
        .output()
        .unwrap();
    assert!(who_plain.status.success());
    let who_text = String::from_utf8(who_plain.stdout).unwrap();
    assert!(who_text.contains("cargo build lock"), "{who_text}");
    assert!(who_text.contains("(possible contention)"), "{who_text}");

    assert_eq!(f.query(&["who", "--file", "unrelated"])["locks"], json!([]));
    let filtered = f.query(&["subscribe", "--file", "unrelated", "--count", "1"]);
    assert_eq!(filtered["events"], json!([]));

    // Releasing the lock immediately clears it across observe, locks and subscribe.
    holder.unlock().unwrap();
    drop(holder);
    let cleared_obs = f.query(&["observe", "--repo", ".", "--once"]);
    assert_eq!(cleared_obs["observations"][0]["locks"], json!([]));

    let released = live.next();
    assert_eq!(released["events"][0]["kind"], "lock");
    assert_eq!(released["events"][0]["lock"], "cargo_build");
    assert_eq!(released["events"][0]["held"], false);
    assert_eq!(f.query(&["locks"])["locks"], json!([]));
}

#[test]
fn linked_git_worktrees_surface_cross_worktree_overlaps_and_separate_index_locks() {
    let mut f = Fixture::new();
    let main_repo = f.root.join("main-repo");
    let linked = f.root.join("feat-wt");
    let wt_git = main_repo.join(".git/worktrees/feat-wt");
    fs::create_dir_all(&wt_git).unwrap();
    fs::create_dir_all(main_repo.join("src")).unwrap();
    fs::create_dir_all(linked.join("src")).unwrap();
    fs::write(
        linked.join(".git"),
        format!("gitdir: {}\n", wt_git.display()),
    )
    .unwrap();
    fs::write(wt_git.join("commondir"), "../..\n").unwrap();

    f.start();

    // Two agents editing the same file in sibling worktrees of one Git repository.
    f.report(
        &["claude", "--files"],
        &json!({
            "version": 1,
            "session_id": "s-main",
            "cwd": main_repo,
            "phase": "editing",
            "edits": ["src/lib.rs"]
        }),
        true,
    );
    f.report(
        &["codex", "--files"],
        &json!({
            "version": 1,
            "session_id": "s-wt",
            "cwd": linked,
            "phase": "editing",
            "edits": ["src/lib.rs"]
        }),
        true,
    );

    let conflicts = f.query(&["conflicts"]);
    assert_eq!(conflicts["conflicts"], json!([]));
    assert_eq!(conflicts["worktree_overlaps"].as_array().unwrap().len(), 1);
    assert_eq!(conflicts["worktree_overlaps"][0]["file"], "src/lib.rs");
    assert_eq!(
        conflicts["worktree_overlaps"][0]["workspaces"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let plain = f
        .command()
        .args(["conflicts", "--color", "never"])
        .output()
        .unwrap();
    let text = String::from_utf8(plain.stdout).unwrap();
    assert!(text.contains("[also in"), "{text}");

    // Git index.lock in the linked worktree is attributed solely to the linked worktree.
    fs::write(wt_git.join("index.lock"), b"").unwrap();
    let obs = f.query(&[
        "observe",
        "--repo",
        main_repo.to_str().unwrap(),
        "--repo",
        linked.to_str().unwrap(),
        "--once",
    ]);
    assert_eq!(obs["observations"][0]["locks"], json!([]));
    assert_eq!(obs["observations"][1]["locks"], json!(["git_index"]));
    let locks = f.query(&["locks"]);
    assert_eq!(locks["locks"].as_array().unwrap().len(), 1);
    assert_eq!(locks["locks"][0]["kind"], "git_index");
    assert_eq!(locks["locks"][0]["origin"], "git_probe");
}

#[test]
fn current_and_recent_activity_reach_watch_and_subscriptions_without_file_sharing() {
    let mut f = Fixture::new();
    f.start();
    let live = Live::open(&f, &["subscribe", "--events", "presence,attention"]);
    assert_eq!(live.next()["events"], json!([]));
    let send = |event, name| {
        f.hook_with_files(
            CODEX,
            event,
            json!({"tool_name":name,"tool_input":{"command":"sensitive command"}}),
            false,
        );
    };
    let display = |view| {
        let out = f
            .command()
            .args([view, "--color", "never"])
            .output()
            .unwrap();
        assert!(out.status.success());
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(!text.contains("sensitive"));
        text
    };
    send("PreToolUse", "exec_command");
    let event = live.next();
    assert_eq!(event["events"][0]["state"]["tool"], "shell");
    assert!(!event.to_string().contains("sensitive"));
    assert!(display("who").contains("running shell"));
    send("PermissionRequest", "exec_command");
    assert_eq!(live.next()["events"][1]["tool"], "shell");
    assert!(display("attention").contains("awaiting permission · shell command"));
    send("PostToolUse", "exec_command");
    let finished = live.next();
    assert_eq!(finished["events"][0]["state"]["last_tool"], "shell");
    assert_eq!(finished["events"][1]["phase"], Value::Null);
    let watch = f.query(&["watch", "--count", "1"]);
    let row = &watch["sessions"][0];
    assert_eq!(row["phase"], "working");
    assert_eq!(row["files_enabled"], false);
    assert_eq!(row["last_tool"]["tool"], "shell");
    assert!(row["last_tool"]["age_ms"].is_u64());
    send("Stop", "ignored");
    assert!(display("who").contains("last  shell command"));
    send("UserPromptSubmit", "ignored");
    assert!(!display("who").contains("shell command"));
}
