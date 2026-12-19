#!/usr/bin/env bash
# Fails when a tracked file still holds merge-conflict markers
# (`<<<<<<< `, `=======`, `>>>>>>> ` at the start of a line). CI runs this in
# the `fmt` job.
#
# Exclusions: none today (`git grep` finds no file that holds such lines on
# purpose). If a test fixture ever needs them, add its path to EXCLUDE as a
# `:(exclude)` pathspec, e.g. ':(exclude)tests/fixtures/conflicted/**'.
set -euo pipefail
cd "$(dirname "$0")/.."

EXCLUDE=()

# `git grep` exits 0 on a match, 1 on none, and >1 on an error.
status=0
hits=$(git grep -n -E '^(<<<<<<< |=======$|>>>>>>> )' -- . ${EXCLUDE[@]+"${EXCLUDE[@]}"}) || status=$?
case $status in
  0)
    echo "error: merge-conflict markers found in tracked files:" >&2
    echo "$hits" >&2
    echo "Resolve the conflict (or, for a file that needs these lines, add it to EXCLUDE in $0)." >&2
    exit 1
    ;;
  1) echo "No merge-conflict markers." ;;
  *) echo "error: git grep failed (exit $status)" >&2; exit "$status" ;;
esac
