// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Deterministic actor and lease scenarios using a logical clock.

use super::*;
use clap::CommandFactory;
use event::{Event, Harness, Host, Phase};
use identity::Identity;
use probe::Reading;
use serde_json::json;

fn signal(host: Host, name: &str, files: bool) -> Event {
    let raw = json!({
        "cwd":env!("CARGO_MANIFEST_DIR"),"hook_event_name":name,
        "session_id":"private-session","prompt":"private-prompt",
        "tool_name":"Write","tool_input":{"file_path":"demo.rs","content":"private-body"},
        "tool_response":"private-response", "transcript_path":"/private/transcript"
    });
    event::normalize(&Identity::TEST, host, raw.to_string().as_bytes(), files).unwrap()
}

#[test]
fn hook_allowlist_excludes_payload_and_paths_by_default() {
    for files in [false, true] {
        let event = signal(Host::Claude, "PostToolUse", files);
        let encoded = serde_json::to_string(&event).unwrap();
        assert!(!encoded.contains("private"));
        assert!(!encoded.contains(env!("CARGO_MANIFEST_DIR")));
        assert_eq!(encoded.contains("demo.rs"), files);
        assert_eq!(event.edits.len(), usize::from(files));
    }
    assert!(signal(Host::Claude, "PreToolUse", true).edits.is_empty());
}

#[test]
fn duplicate_edits_are_rejected_before_mutating_an_existing_session() {
    let mut store = Collector::new(100, 30);
    store
        .apply(signal(Host::Claude, "SessionStart", true), 1)
        .unwrap();
    let mut update = signal(Host::Claude, "PostToolUse", true);
    update.edits = vec!["a.rs".into(), "b.rs".into(), "a.rs".into()];
    assert_eq!(store.apply(update, 5).unwrap_err().code, Code::InvalidInput);
    assert_eq!(store.status(5).sequence, 1);
    assert_eq!(store.next_expiry_ms(), Some(101));
    assert_eq!(store.rows(None, 5)[0].phase, Phase::Ready);
}

#[test]
fn edit_window_is_independent_of_sequenced_heartbeats() {
    let mut store = Collector::new(100, 30);
    let initial = store
        .apply(signal(Host::Claude, "PostToolUse", true), 10)
        .unwrap();
    assert_eq!(store.next_expiry_ms(), Some(40));
    let refreshed = store
        .apply(signal(Host::Claude, "UserPromptSubmit", true), 31)
        .unwrap();
    assert_eq!(initial.sequence + 1, refreshed.sequence);
    store.maintenance(40);
    let rows = store.rows(None, 40);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].age_ms, 9);
    assert!(rows[0].recent_edits.is_empty());
    assert_eq!(store.next_expiry_ms(), Some(131));
    store.maintenance(131);
    assert_eq!(store.status(131).sessions, 0);
    assert_eq!(store.status(131).expired, 2);
    assert_eq!(store.status(131).recorded, 3);
}

#[test]
fn leaving_only_retracts_the_correct_host_and_children() {
    let mut store = Collector::new(100, 30);
    for host in [Host::Codex, Host::Claude] {
        store.apply(signal(host, "PostToolUse", true), 10).unwrap();
        let mut child = signal(host, "SessionStart", true);
        child.session.agent = Some("aaaaaaaaaaaaaaaa".into());
        store.apply(child, 15).unwrap();
    }
    let mut end = signal(Host::Codex, "SessionEnd", false);
    end.workspace.id = "bbbbbbbbbbbbbbbb".into();
    assert_eq!(store.apply(end, 20).unwrap().removed, 3);
    let rows = store.rows(None, 20);
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .all(|row| row.session.host == Harness::Builtin(Host::Claude))
    );
}

#[test]
fn changing_checkout_or_disabling_sharing_clears_old_edits() {
    for moved in [false, true] {
        let mut store = Collector::new(100, 30);
        store
            .apply(signal(Host::Claude, "PostToolUse", true), 10)
            .unwrap();
        let mut next = signal(Host::Claude, "Stop", moved);
        if moved {
            next.workspace.id = "bbbbbbbbbbbbbbbb".into();
        }
        store.apply(next, 12).unwrap();
        let rows = store.rows(None, 12);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].phase, Phase::Idle);
        assert!(rows[0].recent_edits.is_empty());
        assert_eq!(store.status(12).entries, 1);
    }
}

#[test]
fn patch_uses_only_paths_inside_checkout_and_never_shell_text() {
    let cwd = std::env::current_dir().unwrap();
    let mut raw = json!({"session_id":"one","cwd":cwd,"hook_event_name":"PostToolUse",
        "tool_name":"apply_patch","tool_input":{"command":"*** Begin Patch\n*** Update File: src/lib.rs\n+abc\n*** Add File: /outside.txt\n*** Move to: src/main.rs\n*** End Patch"}});
    let event = event::normalize(
        &Identity::TEST,
        Host::Codex,
        raw.to_string().as_bytes(),
        true,
    )
    .unwrap();
    assert_eq!(event.edits.len(), 2);
    assert!(
        event
            .edits
            .iter()
            .all(|s| s.ends_with("src/lib.rs") || s.ends_with("src/main.rs"))
    );
    raw["tool_name"] = json!("Bash");
    assert!(
        event::normalize(
            &Identity::TEST,
            Host::Codex,
            raw.to_string().as_bytes(),
            true
        )
        .unwrap()
        .edits
        .is_empty()
    );
}

#[test]
fn invalid_payloads_fail_without_repeating_raw_text() {
    let unknown = br#"{"hook_event_name":"private-data","session_id":"s","cwd":"/"}"#;
    for bytes in [unknown.as_slice(), b"private-data"] {
        let err = event::normalize(&Identity::TEST, Host::Claude, bytes, false).unwrap_err();
        assert_eq!(err.code, Code::InvalidInput);
        assert!(!err.message.contains("private-data"));
    }
}

#[test]
fn cli_contract_is_consistent() {
    Cli::command().debug_assert();
}

#[test]
fn capacity_rejection_keeps_the_current_session_and_existing_entries() {
    let mut store = Collector::new(100, 30);
    let initial = signal(Host::Claude, "SessionStart", true);
    for n in 0..4096 {
        let mut event = Event {
            tool: None,
            session: initial.session.clone(),
            workspace: initial.workspace.clone(),
            phase: initial.phase,
            files_enabled: true,
            edits: Vec::new(),
            intents: Vec::new(),
            locks: None,
        };
        event.session.id = format!("{n:016x}");
        store.apply(event, 0).unwrap();
    }
    store.maintenance(1);
    let mut edit = signal(Host::Claude, "PostToolUse", true);
    edit.session.id = "0000000000000000".into();
    let before = store.status(1);
    assert_eq!(store.apply(edit, 1).unwrap_err().code, Code::Capacity);
    let after = store.status(1);
    assert_eq!(before.sequence, after.sequence);
    assert_eq!(before.entries, after.entries);
    assert!(
        store
            .rows(None, 1)
            .iter()
            .all(|row| row.phase == Phase::Ready)
    );
    store.maintenance(100);
    assert_eq!(store.status(100).entries, 0);
}

#[test]
fn workspace_scoping_keeps_similarly_named_checkouts_separate() {
    let mut store = Collector::new(100, 30);
    let first = signal(Host::Claude, "PostToolUse", true);
    let scope = first.workspace.clone();
    let mut second = signal(Host::Codex, "PostToolUse", true);
    second.workspace.id = "bbbbbbbbbbbbbbbb".into();
    store.apply(first, 1).unwrap();
    store.apply(second, 1).unwrap();
    let rows = store.rows(Some(scope), 2);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].session.host, Harness::Builtin(Host::Claude));
}

fn report_input() -> serde_json::Value {
    json!({
        "version":1, "session_id":"private-session", "cwd":env!("CARGO_MANIFEST_DIR"),
        "phase":"working", "edits":["src/main.rs","src/main.rs"]
    })
}

fn report(input: &serde_json::Value, files: bool) -> Result<Event> {
    event::report(
        &Identity::TEST,
        "opencode".parse().unwrap(),
        input.to_string().as_bytes(),
        files,
    )
}

#[test]
fn harness_names_round_trip_and_are_validated_on_both_sides() {
    for name in [
        "opencode",
        "pi",
        "vendor.tool-2_test",
        "codex",
        "claude",
        &"x".repeat(64),
    ] {
        let harness = name.parse::<Harness>().unwrap();
        let encoded = serde_json::to_value(&harness).unwrap();
        assert_eq!(encoded, name);
        assert_eq!(serde_json::from_value::<Harness>(encoded).unwrap(), harness);
    }
    for name in [
        "",
        "-host",
        "0",
        "x y",
        "PI",
        "/agent",
        "a\n",
        &"x".repeat(65),
    ] {
        assert!(name.parse::<Harness>().is_err());
        assert!(serde_json::from_value::<Harness>(json!(name)).is_err());
    }
}

#[test]
fn hook_and_report_share_builtin_actor_and_privacy_rules() {
    let input = report_input();
    let event = event::report(
        &Identity::TEST,
        "claude".parse().unwrap(),
        input.to_string().as_bytes(),
        false,
    )
    .unwrap();
    assert_eq!(
        event.session,
        signal(Host::Claude, "UserPromptSubmit", false).session
    );
    assert!(!event.files_enabled);
    assert!(event.edits.is_empty());
    let mut input = input;
    input["agent_id"] = json!("private-agent");
    let child = report(&input, true).unwrap();
    assert_ne!(child.session.id, event.session.id);
    assert!(child.session.agent.is_some());
    assert_eq!(child.edits.len(), 1);
    let stored = serde_json::to_string(&child).unwrap();
    assert!(!stored.contains("private-"));
    assert!(!stored.contains(env!("CARGO_MANIFEST_DIR")));
}

#[test]
fn invalid_reports_reject_the_entire_event_without_echoing_payloads() {
    for (field, value) in [
        ("version", json!(2)),
        ("version", json!("1")),
        ("session_id", json!(" ")),
        ("agent_id", json!("")),
        ("cwd", json!("private-folder")),
        ("phase", json!("unknown")),
        ("phase", json!({"working":null})),
        ("phase", json!("ended")),
        ("edits", json!(["a", "../private"])),
        ("edits", json!(["/private"])),
        ("edits", json!(["private\nfile"])),
        ("edits", json!(["x".repeat(513)])),
        ("edits", json!(vec!["x"; 33])),
        ("files_enabled", json!(true)),
        ("host", json!("fake")),
        ("prompt", json!("private-prompt")),
    ] {
        let mut input = report_input();
        input[field] = value;
        let err = report(&input, true).unwrap_err();
        assert_eq!(err.code, Code::InvalidInput);
        assert!(!err.message.contains("private"));
    }
    for raw in [
        r#"[1,"s",null,"/","ready",[]]"#,
        "{}",
        "not-json",
        &" ".repeat(4 * 1024 * 1024 + 1),
    ] {
        assert!(
            event::report(&Identity::TEST, "pi".parse().unwrap(), raw.as_bytes(), true).is_err()
        );
    }
}

#[test]
fn external_reports_use_collector_time_and_lease_expiry() {
    let mut store = Collector::new(100, 30);
    let input = report_input();
    let first = store.apply(report(&input, true).unwrap(), 0).unwrap();
    let mut next = input;
    next["edits"] = json!([]);
    let second = store.apply(report(&next, true).unwrap(), 15).unwrap();
    assert_eq!(first.sequence + 1, second.sequence);
    store.maintenance(30);
    assert!(store.rows(None, 30)[0].recent_edits.is_empty());
    store.maintenance(100);
    assert_eq!(store.status(100).sessions, 1);
    store.maintenance(115);
    assert_eq!(store.status(115).sessions, 0);
}

#[test]
fn subscriptions_pair_snapshots_with_changes_and_scope_moves() {
    let mut store = Collector::new(100, 30);
    let first = signal(Host::Claude, "PostToolUse", true);
    let file = first.edits[0].clone();
    let a = first.workspace.clone();
    let mut moved = signal(Host::Claude, "Stop", false);
    moved.workspace.id = "bbbbbbbbbbbbbbbb".into();
    let b = moved.workspace.clone();
    let original = store.apply(first, 10).unwrap();
    let mut old = store.subscribe(Some(a), 11).unwrap();
    let mut new = store.subscribe(Some(b), 11).unwrap();
    let mut both = store.subscribe(None, 11).unwrap();
    // Queue updates before even reading the baseline.
    let change = store.apply(moved, 12).unwrap();
    let start = old.next().unwrap().unwrap();
    assert_eq!(start.sequence, original.sequence);
    assert_eq!(start.rows[0].recent_edits[0].file, file);
    assert!(new.next().unwrap().unwrap().rows.is_empty());
    let left = old.next().unwrap().unwrap();
    let joined = new.next().unwrap().unwrap();
    assert_eq!(left.sequence, change.sequence);
    assert!(left.rows.is_empty() && joined.removed.is_empty());
    assert_eq!(left.removed[0].1, joined.rows[0].session);
    assert!(joined.rows[0].recent_edits.is_empty());
    both.next().unwrap();
    let combined = both.next().unwrap().unwrap();
    assert_eq!((combined.rows.len(), combined.removed.len()), (1, 1));
}

#[test]
fn subscribers_follow_refresh_edit_expiry_and_session_expiry() {
    let mut store = Collector::new(100, 30);
    let mut stream = store.subscribe(None, 0).unwrap();
    stream.next().unwrap();
    store
        .apply(signal(Host::Claude, "PostToolUse", true), 10)
        .unwrap();
    let change = stream.next().unwrap().unwrap();
    store
        .apply(signal(Host::Claude, "UserPromptSubmit", true), 31)
        .unwrap();
    let refreshed = stream.next().unwrap().unwrap();
    assert_eq!(change.sequence + 1, refreshed.sequence);
    assert_eq!(refreshed.rows[0].expires_in_ms, 100);
    store.maintenance(40);
    let expiry = stream.next().unwrap().unwrap();
    assert!(expiry.rows[0].recent_edits.is_empty());
    assert_eq!(expiry.rows[0].expires_in_ms, 91);
    store.maintenance(131);
    let end = stream.next().unwrap().unwrap();
    assert_eq!(end.removed.len(), 1);
    assert!(end.rows.is_empty());
}

#[test]
fn approval_survives_five_minutes_but_edits_and_ordinary_sessions_expire() {
    let mut store = Collector::new(300_000, 60_000);
    let mut feed = store.subscribe(None, 0).unwrap();
    feed.next().unwrap();
    store
        .apply(signal(Host::Codex, "PostToolUse", true), 0)
        .unwrap();
    store
        .apply(signal(Host::Codex, "PermissionRequest", true), 1)
        .unwrap();
    store
        .apply(signal(Host::Claude, "PermissionDenied", false), 1)
        .unwrap();
    store.maintenance(300_001);
    let rows = store.rows(None, 300_001);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].phase, Phase::PermissionRequested);
    assert_eq!(rows[0].age_ms, 300_000);
    assert_eq!(rows[0].expires_in_ms, 3_300_000);
    assert!(rows[0].recent_edits.is_empty());
    assert_eq!(store.next_expiry_ms(), Some(3_600_001));
    store.maintenance(3_600_001);
    assert!(store.rows(None, 3_600_001).is_empty());
    for _ in 0..4 {
        feed.next().unwrap();
    }
    let expiry = feed.next().unwrap().unwrap();
    assert_eq!(expiry.removed.len(), 1);
    assert_eq!(expiry.removed[0].1.host, Harness::Builtin(Host::Codex));
}

#[test]
fn approval_refresh_resume_and_end_use_the_actual_deadline() {
    let mut store = Collector::new(100, 30).with_approval_lease(600);
    let request = || signal(Host::Claude, "PermissionRequest", false);
    let first = store.apply(request(), 0).unwrap();
    assert_eq!(
        store.apply(request(), 200).unwrap().sequence,
        first.sequence + 1
    );
    assert_eq!(store.next_expiry_ms(), Some(800));
    store
        .apply(signal(Host::Claude, "PostToolUse", false), 400)
        .unwrap();
    assert_eq!(store.rows(None, 420)[0].expires_in_ms, 80);
    store.maintenance(500);
    assert!(store.rows(None, 500).is_empty());
    store.apply(request(), 501).unwrap();
    store
        .apply(signal(Host::Claude, "SessionEnd", false), 502)
        .unwrap();
    assert!(store.rows(None, 502).is_empty());
    assert_eq!(
        Collector::new(100, 30)
            .with_approval_lease(10)
            .status(0)
            .approval_lease_ms,
        Some(100)
    );
}

#[test]
fn scoped_watches_skip_unrelated_traffic_then_refresh_without_a_gap() {
    let mut store = Collector::new(1000, 100);
    let event = || signal(Host::Claude, "PermissionRequest", false);
    store.apply(event(), 0).unwrap();
    let mut feed = store.subscribe(Some(event().workspace), 1).unwrap();
    let baseline = feed.next().unwrap().unwrap();
    assert_eq!(baseline.rows[0].age_ms, 1);
    for n in 2..70 {
        let mut other = signal(Host::Codex, "SessionStart", false);
        other.workspace.id = "eeeeeeeeeeeeeeee".into();
        store.apply(other, n).unwrap();
    }
    // Same scope and scan position, but this subscriber's baseline already
    // covers the unrelated changes. Each needs its own delivery range.
    let mut late = store.subscribe(Some(event().workspace), 69).unwrap();
    let late_baseline = late.next().unwrap().unwrap();
    assert!(late_baseline.sequence > baseline.sequence);
    let changed = store.apply(event(), 70).unwrap();
    let delta = feed.next().unwrap().unwrap();
    assert_eq!(delta.sequence, changed.sequence);
    assert_eq!(delta.rows[0].age_ms, 0);
    assert_eq!(delta.rows[0].expires_in_ms, 3_600_000);
    let late_delta = late.next().unwrap().unwrap();
    assert_eq!(late_delta.sequence, changed.sequence);
    assert_eq!(late_delta.rows[0].age_ms, 0);
}

#[test]
fn wire_mirror_applies_a_checkout_move_atomically_and_rejects_gaps() {
    use crate::replication::{Mirror, Scope};
    let mut store = Collector::new(100, 30);
    let mut mirror = Mirror::default();
    let mut stream = store.watch(mirror.begin(&Scope::All), 0).unwrap();
    let baseline = stream.packet().unwrap().unwrap();
    assert!(mirror.apply(baseline).unwrap().unwrap().baseline);
    let edit = || signal(Host::Codex, "PostToolUse", true);
    store.apply(edit(), 1).unwrap();
    let first = stream.packet().unwrap().unwrap();
    let row = mirror.apply(first.clone()).unwrap().unwrap();
    assert_eq!(row.rows[0].recent_edits.len(), 1);
    assert!(mirror.apply(first).unwrap().is_none());
    let mut next = edit();
    next.workspace.id = "cccccccccccccccc".into();
    store.apply(next, 2).unwrap();
    let moved = mirror
        .apply(stream.packet().unwrap().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!((moved.removed.len(), moved.rows.len()), (1, 1));
    assert_eq!(moved.rows[0].recent_edits.len(), 1);
    store.apply(edit(), 3).unwrap();
    let _missed = stream.packet().unwrap().unwrap();
    store.apply(edit(), 4).unwrap();
    let err = mirror.apply(stream.packet().unwrap().unwrap()).unwrap_err();
    assert_eq!(err.code, Code::StreamClosed);
}

#[test]
fn antigravity_hooks_preserve_privacy_phases_and_identity() {
    let cwd = env!("CARGO_MANIFEST_DIR");
    let raw = json!({
        "conversationId": "private-conv-42",
        "cwd": cwd,
        "workspacePaths": [cwd],
        "transcriptPath": "/private/transcript.jsonl",
        "artifactDirectoryPath": "/private/artifacts",
        "lastUserInput": "private-prompt",
        "hookEventName": "PostToolUse",
        "toolCall": {
            "id": "toolu_01",
            "name": "edit_file",
            "args": {
                "Path": format!("{cwd}/src/main.rs"),
                "Replacement": "private-code"
            }
        }
    });
    for files in [false, true] {
        let event = event::normalize(
            &Identity::TEST,
            Host::Antigravity,
            raw.to_string().as_bytes(),
            files,
        )
        .unwrap();
        let encoded = serde_json::to_string(&event).unwrap();
        assert!(!encoded.contains("private"));
        assert!(!encoded.contains(cwd));
        assert_eq!(event.phase, Phase::Working);
        assert_eq!(event.edits.len(), usize::from(files));
        if files {
            assert!(event.edits[0].ends_with("src/main.rs"));
        }
    }

    // Hook and `birdsong report antigravity` must produce identical handles.
    let reported = event::report(
        &Identity::TEST,
        "antigravity".parse().unwrap(),
        json!({
            "version": 1,
            "session_id": "private-conv-42",
            "cwd": cwd,
            "phase": "working"
        })
        .to_string()
        .as_bytes(),
        false,
    )
    .unwrap();
    let hooked = event::normalize(
        &Identity::TEST,
        Host::Antigravity,
        raw.to_string().as_bytes(),
        false,
    )
    .unwrap();
    assert_eq!(hooked.session, reported.session);

    let mut child = raw.clone();
    child["rootConversationId"] = raw["conversationId"].clone();
    child["conversationId"] = json!("child-conversation");
    child["cwd"] = json!("");
    let child = event::normalize(
        &Identity::TEST,
        Host::Antigravity,
        child.to_string().as_bytes(),
        false,
    )
    .unwrap();
    assert_eq!(child.session.id, reported.session.id);
    assert!(child.session.agent.is_some());
    assert_eq!(child.workspace, reported.workspace);

    // Failed PostToolUse surfaces Phase::Failed and records no edits.
    let mut failed = raw.clone();
    failed["error"] = json!("exit status 1");
    let failed_event = event::normalize(
        &Identity::TEST,
        Host::Antigravity,
        failed.to_string().as_bytes(),
        true,
    )
    .unwrap();
    assert_eq!(failed_event.phase, Phase::Failed);
    assert!(failed_event.edits.is_empty());

    // Shell commands never produce inferred edits.
    let shell = json!({
        "conversationId": "private-conv-42",
        "cwd": cwd,
        "hookEventName": "PostToolUse",
        "toolCall": {
            "name": "run_command",
            "args": { "CommandLine": "sed -i '' s/a/b/ src/main.rs" }
        }
    });
    assert!(
        event::normalize(
            &Identity::TEST,
            Host::Antigravity,
            shell.to_string().as_bytes(),
            true,
        )
        .unwrap()
        .edits
        .is_empty()
    );

    // PreToolUse tool classification and SessionStart workspacePaths fallback.
    let start = json!({
        "conversationId": "private-conv-42",
        "workspacePaths": [cwd],
        "hookEventName": "SessionStart"
    });
    assert_eq!(
        event::normalize(
            &Identity::TEST,
            Host::Antigravity,
            start.to_string().as_bytes(),
            false,
        )
        .unwrap()
        .phase,
        Phase::Ready
    );
    for (tool, expected) in [
        ("edit_file", Phase::Editing),
        ("read_file", Phase::Reading),
        ("run_command", Phase::RunningTool),
    ] {
        let pre = json!({
            "conversationId": "private-conv-42",
            "cwd": cwd,
            "hookEventName": "PreToolUse",
            "toolCall": { "name": tool, "args": { "Path": "src/main.rs" } }
        });
        let ev = event::normalize(
            &Identity::TEST,
            Host::Antigravity,
            pre.to_string().as_bytes(),
            true,
        )
        .unwrap();
        assert_eq!(ev.phase, expected);
        assert!(ev.edits.is_empty());
    }

    // Stop maps terminationReason accurately.
    for (reason, expected) in [
        ("NO_TOOL_CALL", Phase::Idle),
        ("USER_CANCELED", Phase::Interrupted),
        ("ERROR", Phase::Failed),
        ("MAX_INVOCATIONS", Phase::Failed),
    ] {
        let stop = json!({
            "conversationId": "private-conv-42",
            "cwd": cwd,
            "hookEventName": "Stop",
            "terminationReason": reason
        });
        assert_eq!(
            event::normalize(
                &Identity::TEST,
                Host::Antigravity,
                stop.to_string().as_bytes(),
                false,
            )
            .unwrap()
            .phase,
            expected
        );
    }

    // Invalid payloads fail without repeating raw input text.
    let bad = br#"{"hookEventName":"private-secret","conversationId":"s","cwd":"/"}"#;
    let err =
        event::normalize(&Identity::TEST, Host::Antigravity, bad.as_slice(), false).unwrap_err();
    assert_eq!(err.code, Code::InvalidInput);
    assert!(!err.message.contains("private-secret"));
}

fn cargo_reading(held: bool) -> Reading {
    Reading {
        id: probe::LockId::CargoBuild("0123456789abcdef".into()),
        held,
    }
}

#[test]
fn lock_observations_preserve_held_duration_and_isolate_from_session_retractions() {
    use crate::probe::{LockKind, LockObservation, ObservationOrigin};

    let mut store = Collector::new(100, 30);
    let workspace = signal(Host::Claude, "SessionStart", false).workspace;

    // Duplicate lock kinds are rejected before mutating state.
    let dup = LockObservation {
        workspace: workspace.clone(),
        locks: vec![cargo_reading(true), cargo_reading(true)],
    };
    assert_eq!(store.observe(dup, 5).unwrap_err().code, Code::InvalidInput);
    assert_eq!(store.status(5).sequence, 0);

    // Acquiring a lock records BuildLock origin without inflating session count.
    let acquired = store
        .observe(
            LockObservation {
                workspace: workspace.clone(),
                locks: vec![cargo_reading(true)],
            },
            10,
        )
        .unwrap();
    assert_eq!(acquired.locks, vec![LockKind::CargoBuild]);
    assert_eq!(store.status(10).sessions, 0);
    assert_eq!(store.status(10).locks, 1);

    // Starting and ending a session in the same workspace never disturbs the lock.
    store
        .apply(signal(Host::Claude, "SessionStart", false), 15)
        .unwrap();
    store
        .apply(signal(Host::Claude, "SessionEnd", false), 20)
        .unwrap();
    assert_eq!(store.status(20).sessions, 0);
    assert_eq!(store.status(20).locks, 1);

    // Refreshing the held lock preserves its initial acquisition timestamp.
    store
        .observe(
            LockObservation {
                workspace: workspace.clone(),
                locks: vec![cargo_reading(true)],
            },
            50,
        )
        .unwrap();
    let locks = store.locks(Some(workspace.clone()), 55);
    assert_eq!(locks.len(), 1);
    assert_eq!(locks[0].id.kind(), LockKind::CargoBuild);
    assert_eq!(locks[0].origin, ObservationOrigin::BuildLock);
    assert_eq!(locks[0].held_ms, 45);
    assert_eq!(locks[0].age_ms, 5);

    // Releasing the lock retracts it immediately, and repeated empty probes cause zero churn.
    let released = store
        .observe(
            LockObservation {
                workspace: workspace.clone(),
                locks: vec![cargo_reading(false)],
            },
            60,
        )
        .unwrap();
    assert!(store.locks(None, 60).is_empty());
    assert_eq!(store.status(60).locks, 0);
    let idle = store
        .observe(
            LockObservation {
                workspace: workspace.clone(),
                locks: vec![cargo_reading(false)],
            },
            70,
        )
        .unwrap();
    assert_eq!(idle.sequence, released.sequence);

    // Unrefreshed locks expire cleanly when their lease elapses.
    store
        .observe(
            LockObservation {
                workspace,
                locks: vec![Reading {
                    id: probe::LockId::GitIndex,
                    held: true,
                }],
            },
            80,
        )
        .unwrap();
    assert_eq!(store.status(80).locks, 1);
    store.maintenance(180);
    assert_eq!(store.status(180).locks, 1);
    store.maintenance(80 + collector::LOCK_LEASE_MS);
    assert_eq!(store.status(80 + collector::LOCK_LEASE_MS).locks, 0);
}

#[test]
fn pre_tool_use_edit_intents_publish_and_clear_on_post_tool_use() {
    let mut store = Collector::new(100, 30);

    // File sharing off emits no intents.
    assert!(signal(Host::Claude, "PreToolUse", false).intents.is_empty());

    // PreToolUse with file sharing emits a pending intent without claiming a completed edit.
    let pre = signal(Host::Claude, "PreToolUse", true);
    assert!(pre.edits.is_empty());
    assert_eq!(pre.intents.len(), 1);
    store.apply(pre, 10).unwrap();

    let rows = store.rows(None, 12);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].phase, Phase::Editing);
    assert!(rows[0].recent_edits.is_empty());
    assert_eq!(rows[0].pending_edits.len(), 1);
    assert_eq!(rows[0].pending_edits[0].age_ms, 2);

    // PostToolUse retracts the pending intent and records the completed edit atomically.
    store
        .apply(signal(Host::Claude, "PostToolUse", true), 15)
        .unwrap();
    let rows = store.rows(None, 16);
    assert_eq!(rows.len(), 1);
    assert!(rows[0].pending_edits.is_empty());
    assert_eq!(rows[0].recent_edits.len(), 1);
    assert_eq!(rows[0].recent_edits[0].age_ms, 1);

    // Antigravity PreToolUse populates intents for edit tools only.
    let cwd = env!("CARGO_MANIFEST_DIR");
    let agy_edit = json!({
        "conversationId": "c1",
        "cwd": cwd,
        "hookEventName": "PreToolUse",
        "toolCall": { "name": "edit_file", "args": { "Path": "src/main.rs" } }
    });
    let ev = event::normalize(
        &Identity::TEST,
        Host::Antigravity,
        agy_edit.to_string().as_bytes(),
        true,
    )
    .unwrap();
    assert!(ev.edits.is_empty());
    assert_eq!(ev.intents.len(), 1);
    assert!(ev.intents[0].ends_with("src/main.rs"));
}

#[test]
fn phase_age_survives_same_phase_heartbeats_and_resets_on_transition() {
    let mut store = Collector::new(100, 30).with_approval_lease(600);
    store
        .apply(signal(Host::Claude, "PermissionRequest", false), 10)
        .unwrap();
    assert_eq!(store.rows(None, 10)[0].phase_age_ms, Some(0));

    // Repeating the same phase refreshes liveness without resetting phase_age_ms.
    store
        .apply(signal(Host::Claude, "PermissionRequest", false), 60)
        .unwrap();
    let rows = store.rows(None, 80);
    assert_eq!(rows[0].age_ms, 20);
    assert_eq!(rows[0].phase_age_ms, Some(70));

    // Moving to a different phase resets phase_age_ms.
    store
        .apply(signal(Host::Claude, "PostToolUse", false), 90)
        .unwrap();
    let rows = store.rows(None, 95);
    assert_eq!(rows[0].phase, Phase::Working);
    assert_eq!(rows[0].age_ms, 5);
    assert_eq!(rows[0].phase_age_ms, Some(5));
}

#[test]
fn wire_mirror_replicates_locks_intents_and_lock_release() {
    use crate::probe::{LockKind, LockObservation};
    use crate::replication::{Mirror, Scope};

    let mut store = Collector::new(100, 30);
    let mut mirror = Mirror::default();
    let mut stream = store.watch(mirror.begin(&Scope::All), 0).unwrap();
    let baseline = mirror
        .apply(stream.packet().unwrap().unwrap())
        .unwrap()
        .unwrap();
    assert!(baseline.baseline);
    assert!(baseline.locks.is_empty());

    let pre = signal(Host::Codex, "PreToolUse", true);
    let workspace = pre.workspace.clone();
    store.apply(pre, 10).unwrap();
    let delta = mirror
        .apply(stream.packet().unwrap().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(delta.rows[0].pending_edits.len(), 1);

    store
        .observe(
            LockObservation {
                workspace: workspace.clone(),
                locks: vec![cargo_reading(true)],
            },
            20,
        )
        .unwrap();
    let acquired = mirror
        .apply(stream.packet().unwrap().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(acquired.locks.len(), 1);
    assert_eq!(acquired.locks[0].id.kind(), LockKind::CargoBuild);
    assert_eq!(acquired.locks[0].held_ms, 0);

    store
        .observe(
            LockObservation {
                workspace: workspace.clone(),
                locks: vec![cargo_reading(true)],
            },
            50,
        )
        .unwrap();
    let refreshed = mirror
        .apply(stream.packet().unwrap().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(refreshed.locks[0].held_ms, 30);
    assert_eq!(refreshed.locks[0].age_ms, 0);

    store
        .observe(
            LockObservation {
                workspace,
                locks: vec![cargo_reading(false)],
            },
            70,
        )
        .unwrap();
    let released = mirror
        .apply(stream.packet().unwrap().unwrap())
        .unwrap()
        .unwrap();
    assert!(released.locks.is_empty());
    assert_eq!(released.removed_locks.len(), 1);
    assert_eq!(released.removed_locks[0].1.kind(), LockKind::CargoBuild);
}

#[test]
fn hiding_file_resources_preserves_an_unchanged_phase() {
    let mut store = Collector::new(1000, 500);
    store
        .apply(signal(Host::Claude, "PostToolUse", true), 10)
        .unwrap();
    assert_eq!(store.rows(None, 20)[0].recent_edits.len(), 1);
    store
        .apply(signal(Host::Claude, "PostToolUse", false), 50)
        .unwrap();
    let row = &store.rows(None, 60)[0];
    assert!(row.recent_edits.is_empty());
    assert_eq!(row.phase_age_ms, Some(50));
    assert_eq!(row.age_ms, 10);
}

#[test]
fn independent_targets_expire_and_clear_independently_across_refreshes() {
    use probe::{LockId, LockObservation};
    let mut store = Collector::new(2_000, 1_000);
    let mut hook = signal(Host::Claude, "SessionStart", false);
    let workspace = hook.workspace.clone();
    let other = |held| Reading {
        id: LockId::CargoBuild("fedcba9876543210".into()),
        held,
    };
    let sample = |locks| LockObservation {
        workspace: workspace.clone(),
        locks,
    };
    store.observe(sample(vec![cargo_reading(true)]), 0).unwrap();
    hook.locks = Some(vec![other(false)]);
    store.apply(hook, 1).unwrap();
    store.observe(sample(vec![]), 2).unwrap();
    assert_eq!(store.status(2).locks, 1);
    store.observe(sample(vec![other(true)]), 3).unwrap();
    assert_eq!(store.status(3).locks, 2);
    for i in 1..=5 {
        let now = i * 4000;
        store.maintenance(now);
        store
            .observe(sample(vec![cargo_reading(true)]), now)
            .unwrap();
        assert_eq!(store.locks(None, now)[0].held_ms, now);
    }
    assert_eq!(store.status(20_000).locks, 1);
    store
        .observe(sample(vec![cargo_reading(false)]), 20_001)
        .unwrap();
    assert_eq!(store.status(20_001).locks, 0);
}

#[test]
fn tools_are_categories_even_with_file_sharing_off() {
    for (host, name, category) in [
        (Host::Codex, "exec_command", "shell"),
        (Host::Codex, "apply_patch", "edit"),
        (Host::Claude, "Bash", "shell"),
        (Host::Claude, "Grep", "search"),
        (Host::Claude, "mcp__private_name__op", "integration"),
        (Host::Claude, "private_tool", "other"),
        (Host::Antigravity, "run_command", "shell"),
        (Host::Antigravity, "view_file", "read"),
    ] {
        let cwd = env!("CARGO_MANIFEST_DIR");
        let input = if host == Host::Antigravity {
            json!({"conversationId":"private_id","cwd":cwd,"hookEventName":"PostToolUse",
                "toolCall":{"name":name,"args":{"CommandLine":"private_command"}}})
        } else {
            json!({"session_id":"private_id","cwd":cwd,"hook_event_name":"PostToolUse",
                "tool_name":name,"tool_input":{"command":"private_command","file_path":"private_file.rs"}})
        };
        let event =
            event::normalize(&Identity::TEST, host, input.to_string().as_bytes(), false).unwrap();
        let payload = serde_json::to_value(event).unwrap();
        assert_eq!(payload["tool"], category);
        assert_eq!(payload["edits"], json!([]));
        assert!(!payload.to_string().contains("private_"));
    }
}

#[test]
fn last_tool_ages_from_completion_and_never_leaks_into_another_turn_or_checkout() {
    for moved in [false, true] {
        let mut store = Collector::new(5000, 1000);
        store
            .apply(signal(Host::Claude, "PostToolUse", false), 10)
            .unwrap();
        store
            .apply(signal(Host::Claude, "Stop", false), 50)
            .unwrap();
        let row = &store.rows(None, 90)[0];
        assert_eq!(row.phase, Phase::Idle);
        assert_eq!(row.age_ms, 40);
        assert_eq!(row.last_tool.unwrap().age_ms, 80);
        assert_eq!(row.last_tool.unwrap().tool, event::Tool::Edit);
        let mut next = signal(
            Host::Claude,
            if moved { "Stop" } else { "UserPromptSubmit" },
            false,
        );
        if moved {
            next.workspace.id = "0123456789abcdef".into();
        }
        store.apply(next, 100).unwrap();
        let row = &store.rows(None, 110)[0];
        assert!(row.tool.is_none() && row.last_tool.is_none());
    }
}
