#!/bin/sh
# Copyright 2026 the birdsong Authors
# SPDX-License-Identifier: Apache-2.0 OR MIT

# Build and smoke-test a native binary distribution from a clean checkout.
set -eu
cd "$(dirname "$0")/.."
case "$*" in
    ""|--check) ;;
    *) echo "Usage: ./scripts/package.sh [--check]" >&2; exit 2 ;;
esac
target=$(rustc -vV | sed -n 's/^host: //p')
suffix=""
case "$target" in
    x86_64-pc-windows-msvc) suffix=".exe" ;;
    aarch64-apple-darwin|x86_64-apple-darwin|aarch64-unknown-linux-gnu|x86_64-unknown-linux-gnu) ;;
    *) echo "Unsupported release target $target" >&2; exit 1 ;;
esac

cargo build --locked --features lan --release --target "$target" --bin birdsong
bin="${CARGO_TARGET_DIR:-target}/$target/release/birdsong$suffix"
version=$("$bin" --version | awk '{print $2}')
test -n "$version"
if [ "$#" -eq 0 ]; then
    grep -Fq "## [$version][] (" CHANGELOG.md
fi
name="birdsong-$version-$target"
stage=$(mktemp -d /tmp/birdsong-release.XXXXXXXX)
trap 'rm -rf -- "$stage"' EXIT
trap 'exit 1' HUP INT TERM

mkdir -p "$stage/$name/bin"
cp "$bin" "$stage/$name/bin/"
export COPYFILE_DISABLE=1
git ls-files -z -- .agents/plugins/marketplace.json .claude-plugin/marketplace.json \
    plugins docs README.md CONTRIBUTING.md CHANGELOG.md LICENSE-APACHE LICENSE-MIT |
    tar -cf - --null -T - | tar -xf - -C "$stage/$name"
archive="$stage/$name.tar.gz"
tar -czf "$archive" -C "$stage" "$name"

# Exercise the exact files that users extract, outside the source tree.
mkdir "$stage/test"
tar -xzf "$archive" -C "$stage/test"
(
    cd "$stage/test/$name"
    for file in .agents/plugins/marketplace.json .claude-plugin/marketplace.json \
        plugins/codex/birdsong/plugin.json plugins/claude/birdsong/.claude-plugin/plugin.json \
        plugins/antigravity/birdsong/plugin.json \
        plugins/codex/birdsong/hooks/hooks.json plugins/claude/birdsong/hooks/hooks.json \
        plugins/antigravity/birdsong/hooks.json \
        plugins/codex/birdsong/skills/roster/SKILL.md plugins/claude/birdsong/skills/roster/SKILL.md \
        plugins/antigravity/birdsong/skills/roster/SKILL.md \
        README.md CHANGELOG.md docs/cli.md docs/report.md docs/lan.md LICENSE-APACHE LICENSE-MIT
    do
        test -s "$file"
    done
    cli="bin/birdsong$suffix"
    test "$("$cli" --version)" = "birdsong $version"
    "$cli" discover --help >/dev/null
    if [ -z "$suffix" ]; then
        unset BIRDSONG_REMOTE
        export BIRDSONG_HOME="$stage/home"
        "$cli" serve --watch --listen 127.0.0.1:0 --count 1 --json
        test -s "$BIRDSONG_HOME/lan-identity.pem"
    fi
)
if [ "$#" -eq 0 ]; then
    mkdir -p target/dist
    # Publish only a tested archive and never replace an earlier build.
    (set -C; cat "$archive" > "target/dist/$name.tar.gz")
    echo "target/dist/$name.tar.gz"
fi
