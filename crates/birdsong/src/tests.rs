// Copyright 2026 the birdsong Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Deterministic actor and lease scenarios using a logical clock.

use super::*;
use event::{Event, Host, Phase};
use serde_json::json;

fn signal(host: Host, name: &str, files: bool) -> Event {
    let raw = json!({
        "cwd":env!("CARGO_MANIFEST_DIR"),"hook_event_name":name,
        "session_id":"private-session","prompt":"private-prompt",
        "tool_name":"Write","tool_input":{"file_path":"demo.rs","content":"private-body"},
        "tool_response":"private-response", "transcript_path":"/private/transcript"
    });
    event::normalize(host, raw.to_string().as_bytes(), files).unwrap()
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
fn edit_window_is_independent_of_coalesced_heartbeats() {
    let mut store = Collector::new(100, 30);
    let initial = store
        .apply(signal(Host::Claude, "PostToolUse", true), 10)
        .unwrap();
    assert_eq!(store.next_expiry_ms(), Some(40));
    let refreshed = store
        .apply(signal(Host::Claude, "UserPromptSubmit", true), 31)
        .unwrap();
    assert_eq!(initial.sequence, refreshed.sequence);
    store.maintenance(40);
    let rows = store.rows(None, 40);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].age_ms, 9);
    assert!(rows[0].recent_edits.is_empty());
    assert_eq!(store.next_expiry_ms(), Some(131));
    store.maintenance(131);
    assert_eq!(store.status(131).sessions, 0);
    assert_eq!(store.status(131).expired, 2);
    assert_eq!(store.status(131).refreshed, 1);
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
    assert!(rows.iter().all(|row| row.session.host == Host::Claude));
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
    let event = event::normalize(Host::Codex, raw.to_string().as_bytes(), true).unwrap();
    assert_eq!(event.edits.len(), 2);
    assert!(
        event
            .edits
            .iter()
            .all(|s| s.ends_with("src/lib.rs") || s.ends_with("src/main.rs"))
    );
    raw["tool_name"] = json!("Bash");
    assert!(
        event::normalize(Host::Codex, raw.to_string().as_bytes(), true)
            .unwrap()
            .edits
            .is_empty()
    );
}

#[test]
fn invalid_payloads_fail_without_repeating_raw_text() {
    let unknown = br#"{"hook_event_name":"private-data","session_id":"s","cwd":"/"}"#;
    for bytes in [unknown.as_slice(), b"private-data"] {
        let err = event::normalize(Host::Claude, bytes, false).unwrap_err();
        assert_eq!(err.code, "invalid_input");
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
            session: initial.session.clone(),
            workspace: initial.workspace.clone(),
            phase: initial.phase,
            files_enabled: true,
            edits: Vec::new(),
        };
        event.session.id = format!("{n:016x}");
        store.apply(event, 0).unwrap();
    }
    store.maintenance(1);
    let mut edit = signal(Host::Claude, "PostToolUse", true);
    edit.session.id = "0000000000000000".into();
    let before = store.status(1);
    assert_eq!(store.apply(edit, 1).unwrap_err().code, "capacity");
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
    assert_eq!(rows[0].session.host, Host::Claude);
}
