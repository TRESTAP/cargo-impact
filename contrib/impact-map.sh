#!/usr/bin/env bash
# Keeps a coverage map of the base branch in step with it, for a repository
# whose checks run in git worktrees and read the map of the main checkout
# through CARGO_IMPACT_MAP. Copy it into the repository (scripts/) and adjust
# the settings below, or set them in the environment.
#
#   impact-map.sh            bring the map to the current base branch
#   impact-map.sh update     (only the tests the merges since its commit can
#                            affect run again)
#   impact-map.sh build      build it from nothing
#
# It works in a worktree of its own, so the main checkout is never switched
# or built in, and puts the finished map in place with one rename: a check
# that runs meanwhile reads the old map or the new one, never half of one.
# Two runs at once: the second waits for the first.
#
# Settings (environment):
#   IMPACT_BASE          the base branch                          (main)
#   IMPACT_MAP_PACKAGES  packages a build maps, space-separated   (all)
#   IMPACT_MAP_JOBS      tests mapped at once                     (8)
#   IMPACT_MAP_WORKTREE  the worktree, relative to the checkout   (.impact/worktree)
#   IMPACT_WRAPPER       a command to run the whole job under, such as one
#                        that takes a machine-wide build slot     (none)
#   IMPACT_ENV_FILE      a file of variables the tests need       (.env, if there)
set -euo pipefail

MAIN="$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --path-format=absolute --git-common-dir)"
MAIN="${MAIN%/.git}"
MODE="${1:-update}"
case "$MODE" in update|build) ;; *) echo "usage: impact-map.sh [update|build]" >&2; exit 2 ;; esac

ENV_FILE="${IMPACT_ENV_FILE:-$MAIN/.env}"
if [[ -f "$ENV_FILE" ]]; then set -a; . "$ENV_FILE"; set +a; fi
if [[ -n "${IMPACT_WRAPPER:-}" && -z "${IMPACT_MAP_WRAPPED:-}" ]]; then
  export IMPACT_MAP_WRAPPED=1
  # shellcheck disable=SC2086
  exec $IMPACT_WRAPPER "${BASH_SOURCE[0]}" "$MODE"
fi

BASE="${IMPACT_BASE:-main}"
W="$MAIN/${IMPACT_MAP_WORKTREE:-.impact/worktree}"
mkdir -p "$MAIN/.impact"
exec 8>"$MAIN/.impact/map.lock"
flock 8

[[ -d "$W" ]] || git -C "$MAIN" worktree add --quiet --detach "$W" "$BASE"
mkdir -p "$W/.impact"
if [[ ! -f "$W/.impact/map.json" && -f "$MAIN/.impact/map.json" ]]; then
  cp "$MAIN/.impact/map.json" "$W/.impact/map.json"
fi
git -C "$W" checkout --quiet --detach "$BASE"
cd "$W"
echo "coverage map: $MODE at $BASE $(git rev-parse --short HEAD)"

if [[ "$MODE" == update && ! -f .impact/map.json ]]; then
  echo "there is no map yet: building it"
  MODE=build
fi
if [[ "$MODE" == update ]]; then
  cargo impact map update --workspace --jobs "${IMPACT_MAP_JOBS:-8}"
else
  args=()
  for p in ${IMPACT_MAP_PACKAGES:-}; do args+=(-p "$p"); done
  cargo impact map build "${args[@]}" --jobs "${IMPACT_MAP_JOBS:-8}"
fi
cp .impact/map.json "$MAIN/.impact/.map.json.new"
mv -f "$MAIN/.impact/.map.json.new" "$MAIN/.impact/map.json"
echo "coverage map: now at $(git rev-parse --short HEAD) in $MAIN/.impact/map.json"
