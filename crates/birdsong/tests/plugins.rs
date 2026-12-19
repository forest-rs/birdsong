// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Test marketplace operations without running the user's host CLIs.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::Value;

const CLI: &str = env!("CARGO_BIN_EXE_birdsong");
const HOST: &str = r#"#!/bin/sh
set -eu
host=${0##*/}
echo "$host $*" >> calls
case "$*" in
    "plugin list --json"|"plugin list --marketplace birdsong-local --json")
        if [ "$host" = codex ]; then
            [ "$*" = "plugin list --marketplace birdsong-local --json" ] || exit 4
        else
            [ "$*" = "plugin list --json" ] || exit 5
        fi
        enabled=true
        if [ -f disabled ]; then enabled=false; fi
        user=""
        if [ -f "$host.installed" ]; then
            user="{\"id\":\"birdsong@birdsong-local\",\"scope\":\"user\",\"enabled\":$enabled},"
        fi
        if [ "$host" = claude ]; then
            echo "[$user{\"id\":\"birdsong@birdsong-local\",\"scope\":\"project\",\"enabled\":true}]"
        elif [ -f "$host.installed" ]; then
            echo '{"installed":[{"pluginId":"birdsong@birdsong-local","enabled":true}]}'
        else
            echo '{"installed":[{"pluginId":"birdsong@other","enabled":true}]}'
        fi ;;
    "plugin marketplace list --json")
        if [ -f conflict ]; then
            echo '{"marketplaces":[{"name":"birdsong-local","root":"/"}]}'
        elif [ "$host" = claude ]; then echo '[]'
        else echo '{"marketplaces":[]}'; fi ;;
    "plugin marketplace add $SOURCE --json") : ;;
    "plugin add birdsong@birdsong-local --json"|"plugin install birdsong@birdsong-local --scope user --json")
        if [ ! -f noop ]; then : > "$host.installed"; fi ;;
    "plugin remove birdsong@birdsong-local --json"|"plugin uninstall birdsong@birdsong-local --scope user --keep-data --json")
        /bin/rm "$host.installed" ;;
    *) exit 3 ;;
esac
"#;

struct Hosts(PathBuf);

impl Drop for Hosts {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Hosts {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "bs-plugins-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        symlink(CLI, root.join("birdsong")).unwrap();
        Self(root)
    }

    fn host(&self, name: &str, script: &str) {
        let path = self.0.join(name);
        fs::write(&path, script).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn antigravity(&self) {
        fs::create_dir_all(self.0.join(".gemini/config")).unwrap();
    }

    fn run(&self, args: &[&str], exit: i32) -> Value {
        let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap();
        let mut cmd = Command::new(CLI);
        cmd.current_dir(&self.0)
            .env("HOME", &self.0)
            .env("BIRDSONG_HOME", self.0.join("collector"))
            .env("PATH", &self.0)
            .env("SOURCE", &source)
            .arg("--json")
            .args(args);
        if args.last() == Some(&"--source") {
            cmd.arg(source);
        }
        let output = cmd.output().unwrap();
        assert_eq!(output.status.code(), Some(exit), "{output:?}");
        let (data, empty) = if exit == 0 {
            (output.stdout, output.stderr)
        } else {
            (output.stderr, output.stdout)
        };
        assert!(empty.is_empty(), "unexpected extra host output");
        let v: Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(v["version"], 1, "unexpected JSON version");
        assert_eq!(v["ok"], exit == 0, "unexpected status");
        v
    }
}

#[test]
fn marketplace_roundtrip_is_idempotent_and_preserves_disabled_and_project_plugins() {
    let hosts = Hosts::new();
    hosts.host("codex", HOST);
    hosts.host("claude", HOST);
    hosts.antigravity();
    let before = hosts.run(&["plugins", "list"], 0);
    for row in before["data"]["plugins"].as_array().unwrap() {
        assert_eq!(row["state"], "absent");
    }
    let installed = hosts.run(&["install", "--all", "--source"], 0);
    assert_eq!(installed["data"]["plugins"][0]["state"], "enabled");
    assert_eq!(installed["data"]["plugins"][1]["state"], "enabled");
    assert_eq!(installed["data"]["plugins"][2]["state"], "enabled");
    fs::write(hosts.0.join("disabled"), "").unwrap();
    fs::write(
        hosts.0.join(".gemini/config/config.json"),
        r#"{"plugins":{"birdsong":{"enabled":false}}}"#,
    )
    .unwrap();
    let repeat = hosts.run(&["install", "--all"], 0);
    assert_eq!(repeat["data"]["plugins"][1]["state"], "disabled");
    assert_eq!(repeat["data"]["plugins"][2]["state"], "disabled");
    let removed = hosts.run(&["uninstall", "--all"], 0);
    assert_eq!(removed["data"]["plugins"][0]["state"], "absent");
    assert_eq!(removed["data"]["plugins"][1]["state"], "absent");
    assert_eq!(removed["data"]["plugins"][2]["state"], "absent");
    hosts.run(&["uninstall", "--all"], 0);
    let calls = fs::read_to_string(hosts.0.join("calls")).unwrap();
    for action in [
        "plugin install",
        "plugin add",
        "plugin remove",
        "plugin uninstall",
    ] {
        assert_eq!(calls.matches(action).count(), 1);
    }
    assert_eq!(calls.matches("marketplace add").count(), 2);
}

#[test]
fn missing_hosts_partial_failure_and_doctor_have_actionable_json() {
    let hosts = Hosts::new();
    hosts.run(&["install"], 2);
    hosts.run(&["uninstall", "codex", "--all"], 2);
    hosts.run(&["install", "--all"], 1);
    hosts.host("claude", HOST);
    hosts.run(&["install", "codex"], 1);
    let report = hosts.run(&["install", "--all", "--source"], 0);
    assert_eq!(report["data"]["plugins"][0]["state"], "host_missing");
    let doctor = hosts.run(&["doctor"], 1);
    let details = &doctor["error"]["details"];
    assert_eq!(details["cli_on_path"], true);
    assert_eq!(details["collector"]["online"], false);
    assert_eq!(details["plugins"][1]["state"], "enabled");
    hosts.host("codex", "#!/bin/sh\nexit 1\n");
    let partial = hosts.run(&["uninstall", "--all"], 1);
    let checks = &partial["error"]["details"]["plugins"];
    assert_eq!(checks[0]["error_code"], "host_error");
    assert_eq!(checks[1]["state"], "absent");
    hosts.host("codex", "#!/bin/sh\necho '[]'\n");
    let malformed = hosts.run(&["plugins", "list"], 1);
    assert_eq!(
        malformed["error"]["details"]["plugins"][0]["error_code"],
        "host_output"
    );
}

#[test]
fn detects_conflicting_sources_and_unconfirmed_changes() {
    let hosts = Hosts::new();
    hosts.host("codex", HOST);
    let failure =
        |args: &[&str]| hosts.run(args, 1)["error"]["details"]["plugins"][0]["error_code"].clone();
    assert_eq!(failure(&["install", "codex"]), "marketplace_missing");
    fs::write(hosts.0.join("noop"), "").unwrap();
    assert_eq!(
        failure(&["install", "codex", "--source"]),
        "verification_failed"
    );
    fs::write(hosts.0.join("conflict"), "").unwrap();
    assert_eq!(
        failure(&["install", "codex", "--source"]),
        "marketplace_conflict"
    );
    let calls = fs::read_to_string(hosts.0.join("calls")).unwrap();
    assert_eq!(calls.matches("plugin add").count(), 1);
}

#[test]
fn human_install_announces_host_checks_and_verification() {
    let hosts = Hosts::new();
    // Require the progress line before the host starts its first lookup.
    hosts.host(
        "codex",
        &HOST.replace(
            "set -eu",
            r#"set -eu
IFS= read -r first < progress
[ "$first" = "Codex  ·  Checking Birdsong…" ]"#,
        ),
    );
    hosts.host("claude", HOST);
    hosts.antigravity();
    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    let output = Command::new(CLI)
        .current_dir(&hosts.0)
        .env("HOME", &hosts.0)
        .env("PATH", &hosts.0)
        .env("SOURCE", &source)
        .args(["install", "--all", "--source"])
        .arg(&source)
        .stderr(fs::File::create(hosts.0.join("progress")).unwrap())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let progress = fs::read_to_string(hosts.0.join("progress")).unwrap();
    for host in ["Codex", "Claude"] {
        for step in [
            "Checking Birdsong",
            "Checking birdsong-local",
            "Registering birdsong-local",
            "Installing Birdsong",
            "Verifying plugin state",
        ] {
            assert!(
                progress.contains(&format!("{host}  ·  {step}")),
                "{progress}"
            );
        }
    }
    for step in [
        "Checking Birdsong",
        "Installing Birdsong",
        "Verifying plugin state",
    ] {
        assert!(
            progress.contains(&format!("Antigravity  ·  {step}")),
            "{progress}"
        );
    }
    let summary = String::from_utf8(output.stdout).unwrap();
    assert_eq!(summary.matches("Installed and enabled").count(), 3);
}

#[test]
fn doctor_flags_the_old_codex_manifest_and_keeps_json_plain() {
    let hosts = Hosts::new();
    hosts.host(
        "codex",
        r#"#!/bin/sh
echo '{"installed":[{"pluginId":"birdsong@birdsong-local","enabled":true,"version":"0.1.0"}]}'
"#,
    );
    let report = hosts.run(&["doctor", "--color", "always"], 1);
    let codex = &report["error"]["details"]["plugins"][0];
    assert_eq!(codex["state"], "enabled");
    assert_eq!(codex["error_code"], "plugin_update_required");
    assert!(codex.get("recent_sessions").is_none());
    assert!(!report.to_string().contains("\\u001b"));
    for mode in ["always", "never"] {
        let output = Command::new(CLI)
            .current_dir(&hosts.0)
            .env("HOME", &hosts.0)
            .env("PATH", &hosts.0)
            .env("BIRDSONG_HOME", hosts.0.join("collector"))
            .args(["doctor", "--color", mode])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(stderr.contains('\x1b'), mode == "always");
        assert!(stderr.contains("Unreachable") && stderr.contains("Update needed"));
        assert!(stderr.contains("codex plugin add birdsong@birdsong-local"));
    }
}

#[test]
fn antigravity_preserves_unmanaged_files_and_refuses_linked_directories() {
    let hosts = Hosts::new();
    hosts.antigravity();
    let plugins = hosts.0.join(".gemini/config/plugins");
    let dest = plugins.join("birdsong");
    hosts.run(&["install", "antigravity", "--source"], 0);
    fs::write(dest.join("notes"), "keep").unwrap();
    hosts.run(&["uninstall", "antigravity"], 0);
    assert_eq!(fs::read(dest.join("notes")).unwrap(), b"keep");
    assert!(!dest.join("plugin.json").exists());
    hosts.run(&["install", "antigravity", "--source"], 1);
    let saved = hosts.0.join("saved");
    fs::rename(&plugins, &saved).unwrap();
    symlink(&saved, &plugins).unwrap();
    hosts.run(&["install", "antigravity", "--source"], 1);
    hosts.run(&["uninstall", "antigravity"], 1);
    assert_eq!(fs::read(saved.join("birdsong/notes")).unwrap(), b"keep");
}
