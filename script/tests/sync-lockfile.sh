#!/usr/bin/env bash
set -euo pipefail

script=${1:-"$(dirname "$0")/../sync-lockfile"}
scratch=$(mktemp -d)
first_pid=
second_pid=

cleanup() {
  for pid in "$first_pid" "$second_pid"; do
    if [[ -n "$pid" ]]; then
      kill "$pid" 2>/dev/null || true
    fi
  done
  rm -rf "$scratch"
}
trap cleanup EXIT

mkdir -p "$scratch"/{script,demo/src,bin}
cp "$script" "$scratch/script/sync-lockfile"
sync="$scratch/script/sync-lockfile"
demo="$scratch/demo"
printf 'version = 4\n' > "$scratch/Cargo.lock"
printf 'previous\n' > "$scratch/previous"
printf 'version = 4\n\n[[package]]\nname = "demo"\nversion = "0.1.0"\n' > "$scratch/resolved"

expect_status() {
  local expected=$1 status=0
  shift
  "$@" || status=$?
  if [[ "$status" != "$expected" ]]; then
    echo "Expected status $expected, got $status from $*" >&2
    return 1
  fi
}

select_case=${2:-all}

if [[ "$select_case" == all || "$select_case" == concurrent ]]; then
  cp "$scratch/previous" "$demo/Cargo.lock"
  ln -s "$demo" "$scratch/demo alias"
  mkfifo "$scratch"/{events,release-first,release-second}
  exec 7<>"$scratch/events" 8<>"$scratch/release-first" 9<>"$scratch/release-second"
  cat > "$scratch/bin/cargo" <<'CARGO'
#!/usr/bin/env bash
set -euo pipefail
if [[ "$RUN" == first ]]; then
  echo first-in-cargo >&7
  read -rt 10 -u 8
  exit 42
fi
cat "$FIXTURE/resolved" > Cargo.lock
CARGO
  cat > "$scratch/bin/sleep" <<'SLEEP'
#!/usr/bin/env bash
set -euo pipefail
[[ "$RUN" == second ]]
echo second-waiting >&7
read -rt 10 -u 9
SLEEP
  chmod +x "$scratch/bin/"{cargo,sleep}
  FIXTURE="$scratch" RUN=first PATH="$scratch/bin:$PATH" "$sync" "$demo" &
  first_pid=$!
  read -rt 10 -u 7 event
  [[ "$event" == first-in-cargo ]]

  (
    status=0
    FIXTURE="$scratch" RUN=second PATH="$scratch/bin:$PATH" "$sync" "$scratch/demo alias" || status=$?
    echo second-finished >&7
    exit "$status"
  ) &
  second_pid=$!
  read -rt 10 -u 7 event
  [[ "$event" == second-waiting || "$event" == second-finished ]]
  echo release >&8
  expect_status 42 wait "$first_pid"
  first_pid=
  if [[ "$event" == second-waiting ]]; then
    cmp "$scratch/previous" "$demo/Cargo.lock"
    echo release >&9
  fi
  wait "$second_pid"
  second_pid=
  cmp "$scratch/resolved" "$demo/Cargo.lock"
  rm "$demo/Cargo.lock"
  echo 'PASS: a failed sync preserves the concurrent successful result'
fi

if [[ "$select_case" == all || "$select_case" == symlink ]]; then
  cat > "$scratch/bin/cargo" <<'CARGO'
#!/usr/bin/env bash
set -euo pipefail
cat "$FIXTURE/resolved" > Cargo.lock
if [[ "${UNPINNED:-0}" == 1 ]]; then
  printf '\n[[package]]\nname = "extra"\nversion = "1.0.0"\nsource = "registry+https://example.invalid"\n' >> Cargo.lock
fi
exit "${CARGO_STATUS:-0}"
CARGO
  chmod +x "$scratch/bin/cargo"
  cp "$scratch/previous" "$scratch/target.lock"
  ln -s ../target.lock "$demo/Cargo.lock"
  expect_status 42 env FIXTURE="$scratch" CARGO_STATUS=42 PATH="$scratch/bin:$PATH" "$sync" "$demo"
  [[ "$(readlink "$demo/Cargo.lock")" == ../target.lock ]]
  cmp "$scratch/previous" "$scratch/target.lock"
  expect_status 1 env FIXTURE="$scratch" UNPINNED=1 PATH="$scratch/bin:$PATH" "$sync" "$demo"
  [[ "$(readlink "$demo/Cargo.lock")" == ../target.lock ]]
  cmp "$scratch/previous" "$scratch/target.lock"
  FIXTURE="$scratch" PATH="$scratch/bin:$PATH" "$sync" "$demo"
  [[ "$(readlink "$demo/Cargo.lock")" == ../target.lock ]]
  cmp "$scratch/resolved" "$scratch/target.lock"
  rm "$demo/Cargo.lock"
  echo 'PASS: sync updates a relative symlink target and restores it on failure'
fi

if [[ "$select_case" == all || "$select_case" == cargo ]]; then
  export CARGO_HOME="$scratch/cargo-home" CARGO_NET_OFFLINE=true
  printf '[package]\nname = "demo"\nversion = "0.1.0"\n\n[workspace]\n' > "$demo/Cargo.toml"
  touch "$demo/src/lib.rs"
  "$sync" "$demo"
  (cd "$demo" && cargo metadata --locked --format-version 1 >/dev/null)
  cp "$demo/Cargo.lock" "$scratch/offline.lock"
  printf '\ninvalid manifest\n' >> "$demo/Cargo.toml"
  expect_status 101 "$sync" "$demo"
  cmp "$scratch/offline.lock" "$demo/Cargo.lock"
  rm "$demo/Cargo.lock"
  expect_status 101 "$sync" "$demo"
  [[ ! -e "$demo/Cargo.lock" ]]
  [[ ! -e "$demo/.sync-lockfile" ]]
  echo 'PASS: real offline Cargo succeeds, then preserves file contents or absence on failure'
fi
