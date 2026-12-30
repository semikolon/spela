#!/usr/bin/env bash
# Every test there is, once per state of the code: the parts (cargo test, which also runs the page's
# own functions in node), the whole plays (tests/plays, about two minutes), and the keyboard
# shortcuts' (lua). A state that has passed is remembered in target/, so asking again costs nothing.
# bin/deploy-server.sh runs this first.
set -euo pipefail
cd "$(dirname "$0")/.."
state=$(git rev-parse 'HEAD^{tree}')
passed=target/tests-passed
clean=$(git status --porcelain)
if [[ -z "$clean" ]] && grep -qsx "$state" "$passed"; then
    echo "tests: this state has passed"
    exit 0
fi
command -v ffmpeg >/dev/null || { echo 'tests: ffmpeg is needed for the plays' >&2; exit 1; }
nice cargo test --quiet
if command -v lua >/dev/null; then
    lua tests/hammerspoon_handoff.lua
else
    echo 'tests: no lua here, the shortcuts were not tested'
fi
[[ -n "$clean" ]] || echo "$state" >> "$passed"
