#!/bin/bash
# Muse runs this in the Linux runtime every five seconds.
core="$HOME/.local/bin/agent-relay-node"
if [[ -x "$core" ]]; then
    result=$("$core" muse-hooks tick 2>/dev/null)
    if [[ "$result" == wake ]]; then
        printf 'wake\n'
        exit 0
    fi
fi
printf 'silent\n'
