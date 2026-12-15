#!/bin/sh
# Copyright 2026 the birdsong Authors
# SPDX-License-Identifier: Apache-2.0 OR MIT

# Replay sample events in an isolated workspace without touching a live collector.
set -eu
cd "$(dirname "$0")/.."
cargo build --quiet --locked --bin birdsong
bin="${CARGO_TARGET_DIR:-target}/debug/birdsong"
case "$bin" in /*) ;; *) bin="$PWD/$bin" ;; esac
demo=$(mktemp -d /tmp/birdsong.XXXXXXXX)
export BIRDSONG_HOME="$demo/home"
export BIRDSONG_FILES=1
mkdir -p "$demo/forest/.git" "$demo/forest/src"
"$bin" serve &
pid=$!
cleanup() {
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
    rm -rf -- "$demo"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM
tries=0
until "$bin" status >/dev/null 2>&1; do
    tries=$((tries + 1))
    [ "$tries" -lt 100 ] || exit 1
    sleep 0.05
done
"$bin" hook codex <<EOF
{"cwd":"$demo/forest","session_id":"demo-a","hook_event_name":"PostToolUse","tool_name":"apply_patch","tool_input":{"command":"*** Begin Patch\\n*** Update File: src/lib.rs\\n*** End Patch"}}
EOF
"$bin" hook claude <<EOF
{"cwd":"$demo/forest","session_id":"demo-b","hook_event_name":"PostToolUse","tool_name":"Edit","tool_input":{"file_path":"src/lib.rs"}}
EOF
"$bin" hook claude <<EOF
{"cwd":"$demo/forest","session_id":"demo-b","hook_event_name":"PermissionRequest"}
EOF
"$bin" watch --count 1
"$bin" conflicts --json
"$bin" status
