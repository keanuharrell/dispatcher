#!/usr/bin/env bash
# Regenerates site/generated/ (actions, CLI tree, workspace file schemas)
# from the code. CI fails when the committed copy drifts from this output.
set -euo pipefail
cd "$(dirname "$0")/.."
rm -rf site/generated
DISPATCHER_SECRETS=env cargo run --quiet --locked -p dispatcher-cli -- --no-daemon docs export --out site/generated
