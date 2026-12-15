// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Run the real plugin commands against a disposable collector.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const CLI: &str = env!("CARGO_BIN_EXE_birdsong");
const CODEX: &str = include_str!("../../../plugins/codex/birdsong/hooks/hooks.json");
const CLAUDE: &str = include_str!("../../../plugins/claude/birdsong/hooks/hooks.json");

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
        let root = std::env::temp_dir().join(format!("bs-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join(".git")).unwrap();
        Self { root, server: None }
    }
    fn command(&self) -> Command {
        let mut cmd = Command::new(CLI);
        cmd.env("BIRDSONG_HOME", self.root.join("home"))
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
    fn hook(&self, manifest: &str, kind: &str, mut input: Value) {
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
        let hooks = read(root.join("hooks/hooks.json"));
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
