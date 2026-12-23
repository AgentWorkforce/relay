#!/bin/bash
set -euo pipefail
source "${HATCH_HOOK_RUNTIME:?Run this script through Muse hooks.add}"

if [[ "${HATCH_HOOK_DRY_RUN:-0}" == 1 ]]; then
    silent "Dry run leaves the Agent Relay receiver and inbox untouched"
    exit 0
fi

# The installed script lives under Muse's hooks/scripts directory. The hook
# runner can set a different HOME from the shell used to install the core.
if ! muse_home=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd -P); then
    silent "Agent Relay installation directory is unavailable"
    exit 0
fi
core="$muse_home/.local/bin/agent-relay-node"
if [[ ! -x "$core" ]]; then
    silent "Agent Relay receiver is missing"
elif ! result=$("$core" muse-hooks --state-dir "$muse_home/.local/state/agent-relay/muse-hooks" tick 2>/dev/null); then
    silent "Agent Relay inbox check failed"
elif [[ "$result" == wake ]]; then
    wake "Agent Relay inbox has pending messages" '{}'
else
    silent "Agent Relay inbox has no pending messages"
fi
