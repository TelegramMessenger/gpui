#!/usr/bin/env bash
# Fetches the baseline images for the Visual workflow.
#
#   visual-baseline.sh latest DIR    Downloads the newest `visual-baseline` artifact of an earlier
#                                    Visual run on main into DIR. If every one has expired, downloads
#                                    the images of the newest run that passed instead: they matched
#                                    the baseline of their day. Leaves DIR empty if there is neither.
#   visual-baseline.sh promote RUN DIR
#                                    Downloads the images Visual run RUN rendered into DIR, after
#                                    checking that RUN is a Visual run on main.
#
# Needs GH_TOKEN with `actions: read`, GITHUB_REPOSITORY and GITHUB_RUN_ID.
set -euo pipefail

# shellcheck source=SCRIPTDIR/visual-artifacts.sh
source "$(dirname "${BASH_SOURCE[0]}")/visual-artifacts.sh"

latest() {
  local dir=$1 runs run conclusion artifacts
  # Newest first, as "ID conclusion" lines. Runs still in progress, such as this one, have no
  # conclusion yet.
  runs=$(trusted_runs 50 | jq -r '.[] | "\(.id) \(.conclusion)"')

  while read -r run _; do
    [[ -z "$run" || "$run" == "$GITHUB_RUN_ID" ]] && continue
    artifacts=$(live_artifacts "$run" '^visual-baseline$') || return
    if [[ -n "$artifacts" ]]; then
      echo "Using the baseline from run $run."
      gh run download "$run" --repo "$GITHUB_REPOSITORY" --name visual-baseline --dir "$dir"
      return
    fi
  done <<< "$runs"

  while read -r run conclusion; do
    [[ -z "$run" || "$run" == "$GITHUB_RUN_ID" || "$conclusion" != success ]] && continue
    artifacts=$(live_artifacts "$run" '^visual-scenes-') || return
    if [[ -n "$artifacts" ]]; then
      echo "::notice::Every baseline has expired, so the images of run $run, which passed, become the baseline."
      gh run download "$run" --repo "$GITHUB_REPOSITORY" --pattern 'visual-scenes-*' --dir "$dir"
      return
    fi
  done <<< "$runs"

  echo "::notice::No baseline is available for comparison."
}

promote() {
  local dir=$1 run=$2
  [[ "$run" =~ ^[0-9]+$ ]] || die "promote_run must be a run ID, not '$run'."
  is_trusted_run "$run" || die "Run $run is not a scheduled or manually started Visual run on main."
  gh run download "$run" --repo "$GITHUB_REPOSITORY" --pattern 'visual-scenes-*' --dir "$dir"
  local count
  count=$(find "$dir" -name manifest.json | wc -l)
  [[ "$count" -gt 0 ]] || die "Run $run has no rendered images; they may have expired."
  echo "Promoting the images of run $run from $count platforms."
}

cleanup_baseline() {
  if [[ -d "$stage/previous" && -d "$stage/download" ]]; then
    mv -T -- "$stage/previous" "$dir" ||
      die "Could not restore the previous baseline from $stage/previous."
  fi
  rm -rf -- "$stage"
}

replace_baseline() (
  action=$1
  dir=$(realpath -ms -- "$2")
  shift 2

  [[ ! -L "$dir" && ( ! -e "$dir" || -d "$dir" ) ]] || die "Invalid baseline directory $dir."
  dir=$(realpath -m -- "$dir")
  case "$(pwd -P)/" in
    "${dir%/}/"*) die "Invalid baseline directory $dir." ;;
  esac
  parent=$(dirname -- "$dir")
  mkdir -p -- "$parent"
  shopt -s dotglob nullglob
  for entry in "$dir"/*; do
    [[ "${entry##*/}" == visual-scenes-* && -d "$entry" && ! -L "$entry" ]] ||
      die "Unexpected entry in baseline directory: $entry."
  done
  shopt -u dotglob nullglob

  stage=$(mktemp -d -- "$parent/.visual-baseline.XXXXXXXX")
  trap cleanup_baseline EXIT
  trap 'exit 1' HUP INT TERM
  mkdir -- "$stage/download"
  "$action" "$stage/download" "$@"
  if [[ -d "$dir" ]]; then
    mv -T -- "$dir" "$stage/previous"
  fi
  mv -T -- "$stage/download" "$dir"
)

case "${1:-}" in
  latest) replace_baseline latest "${2:?DIR is required}" ;;
  promote) replace_baseline promote "${3:?DIR is required}" "${2:?RUN is required}" ;;
  *) die "usage: $0 latest DIR | promote RUN DIR" ;;
esac
