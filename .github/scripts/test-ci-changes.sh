#!/usr/bin/env bash
set -euo pipefail

classifier="$(dirname "$0")/ci-changes.sh"

expect() {
    local expected="$1"
    shift
    local actual
    actual=$(printf '%s\0' "$@" | bash "$classifier" | grep -E '^(native|platform|miri|deps|scripts|test_crates)=')
    if [[ "$actual" != "$expected" ]]; then
        printf 'Paths: %s\nExpected:\n%s\nActual:\n%s\n' "$*" "$expected" "$actual" >&2
        return 1
    fi
}

scripts_only=$'native=false\nmiri=false\ndeps=false\nscripts=true\nplatform=false\ntest_crates='
for file in visual-comparisons.py test_visual_comparisons.py visual-site-requirements.txt; do
    expect "$scripts_only" ".github/scripts/$file"
done

expect $'native=true\nmiri=false\ndeps=false\nscripts=true\nplatform=true\ntest_crates=gpui' \
    .github/scripts/visual-comparisons.py crates/gpui/src/lib.rs
expect $'native=true\nmiri=true\ndeps=true\nscripts=true\nplatform=true\ntest_crates=' \
    .github/scripts/unclassified.py

printf 'CI path classification tests passed\n'
