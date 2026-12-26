#!/usr/bin/env bash
set -eu

# Containment fake: no MCP test expects a Claude invocation. Record it in the
# fixture and fail, so a guard regression stays inside the fixture and never
# reaches a host executable.
printf 'claude %s\n' "$*" >> "$HERDER_STATE_DIR/worker-launches"
exit 1
