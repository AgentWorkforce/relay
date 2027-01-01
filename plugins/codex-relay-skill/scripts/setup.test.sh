#!/usr/bin/env bash
set -euo pipefail

command -v jq >/dev/null 2>&1 || { echo 'jq is needed for this test'; exit 0; }
test_root=$(mktemp -d)
trap 'rm -rf "$test_root"' EXIT
project="$test_root/project"
project_bin="$project/node_modules/.bin"
lasting_bin="$test_root/lasting-bin"
mkdir -p "$project_bin" "$lasting_bin"
printf '#!/bin/sh\nexit 1\n' > "$project_bin/agent-relay"
printf '#!/bin/sh\nexit 0\n' > "$lasting_bin/agent-relay"
chmod +x "$project_bin/agent-relay" "$lasting_bin/agent-relay"
setup="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)/setup.sh"
system_path="$(dirname "$(command -v jq)"):/usr/bin:/bin"

# A project package is not a lasting launcher, so a new config gets no MCP entry.
env PATH="$project_bin:$system_path" /bin/bash "$setup" "$project"
config="$project/.codex/config.toml"
! grep -q 'mcp_servers.agent-relay' "$config"

# A real install outside the project can be saved by absolute path.
env PATH="$project_bin:$lasting_bin:$system_path" /bin/bash "$setup" "$project"
grep -Fq "command = \"$(realpath "$lasting_bin/agent-relay")\"" "$config"
grep -Fq 'args = ["mcp"]' "$config"

# An older saved npx entry is inert without the install and repaired with it.
cat > "$config" <<'TOML'
[mcp_servers.agent-relay]
command = "npx"
args = ["-y", "agent-relay", "mcp"]
env = { RELAY_API_KEY = "", RELAY_BASE_URL = "https://cast.agentrelay.com", RELAY_AGENT_TYPE = "agent" }
TOML
env PATH="$project_bin:$system_path" /bin/bash "$setup" "$project" 2>"$test_root/warning"
grep -Fq 'command = "/usr/bin/false"' "$config"
grep -Fq 'args = []' "$config"
grep -Fq 'Switched off the old Relay MCP start because no installed agent-relay was found.' "$test_root/warning"
env PATH="$project_bin:$lasting_bin:$system_path" /bin/bash "$setup" "$project" 2>"$test_root/warning"
grep -Fq "command = \"$(realpath "$lasting_bin/agent-relay")\"" "$config"
grep -Fq 'args = ["mcp"]' "$config"
grep -Fq 'Replaced the old Relay MCP start with' "$test_root/warning"

# A changed entry belongs to the person: do not change its command or args.
cat > "$config" <<'TOML'
[mcp_servers.agent-relay]
command = "npx"
args = ["-y", "custom-agent-relay", "mcp"]
env = { RELAY_AGENT_TYPE = "agent" }
TOML
env PATH="$project_bin:$lasting_bin:$system_path" /bin/bash "$setup" "$project" 2>"$test_root/warning"
grep -Fq 'command = "npx"' "$config"
grep -Fq 'args = ["-y", "custom-agent-relay", "mcp"]' "$config"
grep -Fq 'env = { RELAY_AGENT_TYPE = "agent" }' "$config"
grep -Fq 'An edited Relay MCP npx entry was left unchanged.' "$test_root/warning"

# A pinned older package must never become a new command with npx arguments.
cat > "$config" <<'TOML'
[mcp_servers.agent-relay]
command = "npx"
args = ["-y", "agent-relay@18.20.0", "mcp"]
env = { RELAY_API_KEY = "", RELAY_BASE_URL = "https://cast.agentrelay.com", RELAY_AGENT_TYPE = "agent" }
TOML
env PATH="$project_bin:$lasting_bin:$system_path" /bin/bash "$setup" "$project" 2>"$test_root/warning"
grep -Fq 'command = "npx"' "$config"
grep -Fq 'args = ["-y", "agent-relay@18.20.0", "mcp"]' "$config"
grep -Fq 'An edited Relay MCP npx entry was left unchanged.' "$test_root/warning"

# A symlink in a lasting-looking bin directory still points into the project.
ln -sf "$project_bin/agent-relay" "$lasting_bin/agent-relay"
cat > "$config" <<'TOML'
[mcp_servers.agent-relay]
command = "npx"
args = ["-y", "agent-relay", "mcp"]
env = { RELAY_API_KEY = "", RELAY_BASE_URL = "https://cast.agentrelay.com", RELAY_AGENT_TYPE = "agent" }
TOML
env PATH="$project_bin:$lasting_bin:$system_path" /bin/bash "$setup" "$project" 2>"$test_root/warning"
grep -Fq 'command = "/usr/bin/false"' "$config"
