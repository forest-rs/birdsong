#!/bin/sh
# Copyright 2026 the birdsong Authors
# SPDX-License-Identifier: Apache-2.0 OR MIT

# Build and smoke-test a native binary distribution from a clean checkout.
set -eu
cd "$(dirname "$0")/.."
target=$(rustc -vV | sed -n 's/^host: //p')
case "$target" in
    aarch64-apple-darwin|x86_64-apple-darwin|aarch64-unknown-linux-gnu|x86_64-unknown-linux-gnu) ;;
    *) echo "Unsupported release target $target" >&2; exit 1 ;;
esac

cargo build --locked --release --target "$target" --bin birdsong
bin="${CARGO_TARGET_DIR:-target}/$target/release/birdsong"
version=$("$bin" --version | awk '{print $2}')
test -n "$version"
grep -Fq "## [$version][] (" CHANGELOG.md
name="birdsong-$version-$target"
stage=$(mktemp -d /tmp/birdsong-release.XXXXXXXX)
trap 'rm -rf -- "$stage"' EXIT
trap 'exit 1' HUP INT TERM

mkdir -p "$stage/$name/bin" target/dist
cp "$bin" "$stage/$name/bin/"
export COPYFILE_DISABLE=1
git ls-files -z -- .agents/plugins/marketplace.json .claude-plugin/marketplace.json \
    plugins docs README.md CONTRIBUTING.md CHANGELOG.md LICENSE-APACHE LICENSE-MIT |
    tar -cf - --null -T - | tar -xf - -C "$stage/$name"
archive="target/dist/$name.tar.gz"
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
        README.md CHANGELOG.md docs/cli.md docs/report.md LICENSE-APACHE LICENSE-MIT
    do
        test -s "$file"
    done
    test "$(bin/birdsong --version)" = "birdsong $version"
    export BIRDSONG_HOME="$stage/home"
    bin/birdsong serve --watch --count 1 --json
)
echo "$archive"
