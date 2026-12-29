#!/usr/bin/env bash

set -euo pipefail

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
SKILL_DIR=$(CDPATH= cd -- "$SCRIPT_DIR/.." && pwd)
TARGET_ROOT="${1:-$PWD}"
CODEX_DIR="${TARGET_ROOT}/.codex"
AGENTS_DIR="${CODEX_DIR}/agents"
CONFIG_FILE="${CODEX_DIR}/config.toml"
HOOKS_FILE="${CODEX_DIR}/hooks.json"
WORKER_SOURCE="${SKILL_DIR}/codex-config/relay-worker.toml"
WORKER_TARGET="${AGENTS_DIR}/relay-worker.toml"

command_exists() {
  command -v "$1" >/dev/null 2>&1
}

# A saved MCP command starts when the project opens. Use only a lasting
# executable outside this project, never npm's temporary or project bin copy.
stable_relay_cli() {
  command_exists realpath || return 1
  local project skill dir file resolved
  project=$(realpath "$TARGET_ROOT" 2>/dev/null) || return 1
  local scan="$project" package_root="" parent
  while :; do
    if [ -e "$scan/.git" ]; then project="$scan"; break; fi
    if [ -f "$scan/package.json" ]; then package_root="$scan"; fi
    parent=$(dirname "$scan")
    if [ "$parent" = "$scan" ]; then
      if [ -n "$package_root" ]; then project="$package_root"; fi
      break
    fi
    scan="$parent"
  done
  skill=$(realpath "$SKILL_DIR" 2>/dev/null) || return 1
  local -a dirs
  IFS=: read -r -a dirs <<< "$PATH"
  for dir in "${dirs[@]}"; do
    [ -n "$dir" ] || continue
    case "$dir" in /*) ;; *) continue ;; esac
    resolved=$(realpath "$dir" 2>/dev/null) || continue
    case "$resolved" in
      */node_modules/.bin|*/.npm/_npx/*|*/bunx-*) continue ;;
    esac
    file="$dir/agent-relay"
    [ -f "$file" ] && [ -x "$file" ] || continue
    resolved=$(realpath "$file" 2>/dev/null) || continue
    case "$resolved" in
      "$project"/*|"$skill"/*|*/.npm/_npx/*|*/bunx-*) continue ;;
    esac
    case "$resolved" in
      *'"'*|*'\'*|*$'\n'*|*$'\r'*) continue ;;
    esac
    printf '%s' "$resolved"
    return 0
  done
  return 1
}

# Only the complete block written by earlier versions of this setup is ours
# to migrate. A changed block may be intentional, so leave it untouched.
legacy_npx_mcp_state() {
  awk '
    $0 == "[mcp_servers.agent-relay]" { in_relay = 1; blocks++; next }
    in_relay && /^\[/ { in_relay = 0 }
    in_relay && /^[[:space:]]*$/ { next }
    in_relay {
      lines++
      if ($0 == "command = \"npx\"") command = "npx"
      else if ($0 == "command = \"/usr/bin/false\"") command = "inert"
      else if ($0 == "args = [\"-y\", \"agent-relay\", \"mcp\"]") args = "npx"
      else if ($0 == "args = []") args = "inert"
      else if ($0 == "env = { RELAY_API_KEY = \"\", RELAY_BASE_URL = \"https://cast.agentrelay.com\", RELAY_AGENT_TYPE = \"agent\" }") env = "ours"
      else changed = 1
    }
    /^[[:space:]]*mcp_servers[.]agent-relay[.]command[[:space:]]*=[[:space:]]*"npx"/ { dotted_npx = 1 }
    END {
      if (blocks == 1 && lines == 3 && !changed && env == "ours" && command == args && command == "npx") print "exact_npx"
      else if (blocks == 1 && lines == 3 && !changed && env == "ours" && command == args && command == "inert") print "exact_inert"
      else if (command == "npx" || dotted_npx) print "edited_npx"
      else print "other"
    }
  ' "$1"
}

replace_exact_mcp_launcher() {
  local file="$1" command="$2" args="$3" tmp
  tmp=$(mktemp)
  awk -v command="$command" -v args="$args" '
    $0 == "[mcp_servers.agent-relay]" { in_relay = 1; print; next }
    in_relay && /^\[/ { in_relay = 0 }
    in_relay && ($0 == "command = \"npx\"" || $0 == "command = \"/usr/bin/false\"") {
      print "command = \"" command "\""; next
    }
    in_relay && ($0 == "args = [\"-y\", \"agent-relay\", \"mcp\"]" || $0 == "args = []") {
      print "args = " args; next
    }
    { print }
  ' "$file" > "$tmp"
  write_if_changed "$file" "$tmp"
}

shell_quote() {
  printf "'%s'" "$(printf '%s' "$1" | sed "s/'/'\\\\''/g")"
}

write_if_changed() {
  local path="$1"
  local tmp="$2"

  if [ -f "$path" ] && cmp -s "$path" "$tmp"; then
    rm -f "$tmp"
    return
  fi

  mv "$tmp" "$path"
}

ensure_features_codex_hooks() {
  local file="$1"
  local tmp
  tmp=$(mktemp)

  awk '
    BEGIN {
      in_features = 0
      features_seen = 0
      codex_hooks_written = 0
    }
    function write_codex_hooks() {
      if (!codex_hooks_written) {
        print "codex_hooks = true"
        codex_hooks_written = 1
      }
    }
    {
      if ($0 ~ /^[[:space:]]*features[.]codex_hooks[[:space:]]*=/) {
        print "features.codex_hooks = true"
        codex_hooks_written = 1
        next
      }

      if ($0 ~ /^\[[^]]+\][[:space:]]*$/) {
        if (in_features) {
          write_codex_hooks()
        }
        if ($0 == "[features]") {
          in_features = 1
          features_seen = 1
        } else {
          in_features = 0
        }
        print
        next
      }

      if (in_features && $0 ~ /^[[:space:]]*codex_hooks[[:space:]]*=/) {
        write_codex_hooks()
        next
      }

      print
    }
    END {
      if (in_features) {
        write_codex_hooks()
      }
      if (!features_seen && !codex_hooks_written) {
        if (NR > 0) {
          print ""
        }
        print "[features]"
        print "codex_hooks = true"
      }
    }
  ' "$file" > "$tmp"

  write_if_changed "$file" "$tmp"
}

ensure_top_level_approval_policy() {
  local file="$1"
  local tmp
  tmp=$(mktemp)

  awk '
    BEGIN {
      found = 0
      first_section = 0
      inserted = 0
    }
    {
      # If we find approval_policy at top level (before any section or as dotted key), mark found
      if (!first_section && $0 ~ /^[[:space:]]*approval_policy[[:space:]]*=/) {
        found = 1
        print
        next
      }

      # Detect first section header
      if ($0 ~ /^\[[^]]+\][[:space:]]*$/) {
        if (!first_section && !found && !inserted) {
          # Insert approval_policy before the first section header
          print "approval_policy = \"on-request\""
          print ""
          inserted = 1
        }
        first_section = 1
      }

      print
    }
    END {
      # File has no sections at all
      if (!found && !inserted) {
        if (NR > 0) {
          print ""
        }
        print "approval_policy = \"on-request\""
      }
    }
  ' "$file" > "$tmp"

  write_if_changed "$file" "$tmp"
}

ensure_agent_relay_mcp_block() {
  local file="$1"
  local cli="$2"
  local tmp
  tmp=$(mktemp)

  awk -v cli="$cli" '
    BEGIN {
      in_block = 0
      block_seen = 0
      dotted_seen = 0
      command_seen = 0
      args_seen = 0
      env_seen = 0
      command_line = "command = \"" cli "\""
      args_line = "args = [\"mcp\"]"
      env_line = "env = { RELAY_API_KEY = \"\", RELAY_BASE_URL = \"https://cast.agentrelay.com\", RELAY_AGENT_TYPE = \"agent\" }"
    }
    function write_missing_keys() {
      if (!command_seen) {
        print command_line
        command_seen = 1
      }
      if (!args_seen) {
        print args_line
        args_seen = 1
      }
      if (!env_seen) {
        print env_line
        env_seen = 1
      }
    }
    {
      if (!in_block && $0 ~ /^[[:space:]]*mcp_servers[.]agent-relay[.]command[[:space:]]*=/) {
        block_seen = 1
        dotted_seen = 1
        command_seen = 1
        print
        next
      }
      if (!in_block && $0 ~ /^[[:space:]]*mcp_servers[.]agent-relay[.]args[[:space:]]*=/) {
        block_seen = 1
        dotted_seen = 1
        args_seen = 1
        print
        next
      }
      if (!in_block && $0 ~ /^[[:space:]]*mcp_servers[.]agent-relay[.]env[[:space:]]*=/) {
        block_seen = 1
        dotted_seen = 1
        env_seen = 1
        env_line = $0
        sub(/^[[:space:]]*mcp_servers[.]agent-relay[.]env[[:space:]]*=/, "env =", env_line)
        print
        next
      }

      if ($0 ~ /^\[[^]]+\][[:space:]]*$/) {
        if (in_block) {
          write_missing_keys()
        }
        if ($0 == "[mcp_servers.agent-relay]") {
          in_block = 1
          block_seen = 1
        } else {
          in_block = 0
        }
        print
        next
      }

      if (in_block) {
        if ($0 ~ /^[[:space:]]*command[[:space:]]*=/) {
          command_seen = 1
          print
          next
        }
        if ($0 ~ /^[[:space:]]*args[[:space:]]*=/) {
          args_seen = 1
          print
          next
        }
        if ($0 ~ /^[[:space:]]*env[[:space:]]*=/) {
          env_seen = 1
          print
          next
        }
      }

      print
    }
    END {
      if (in_block) {
        write_missing_keys()
      }
      if (!block_seen && !dotted_seen) {
        if (NR > 0) {
          print ""
        }
        print "[mcp_servers.agent-relay]"
        print command_line
        print args_line
        print env_line
      }
    }
  ' "$file" > "$tmp"

  write_if_changed "$file" "$tmp"
}

desired_hooks_json() {
  local session_cmd prompt_cmd stop_cmd
  session_cmd="bash $(shell_quote "${SKILL_DIR}/hooks/session-start.sh")"
  prompt_cmd="bash $(shell_quote "${SKILL_DIR}/hooks/prompt-inbox.sh")"
  stop_cmd="bash $(shell_quote "${SKILL_DIR}/hooks/stop-inbox.sh")"

  jq -n \
    --arg session_cmd "$session_cmd" \
    --arg prompt_cmd "$prompt_cmd" \
    --arg stop_cmd "$stop_cmd" \
    '{
      hooks: {
        SessionStart: [
          {
            hooks: [
              {
                type: "command",
                command: $session_cmd,
                timeoutSec: 15,
                statusMessage: "Connecting Relaycast"
              }
            ]
          }
        ],
        UserPromptSubmit: [
          {
            hooks: [
              {
                type: "command",
                command: $prompt_cmd,
                timeoutSec: 5,
                statusMessage: "Checking relay inbox"
              }
            ]
          }
        ],
        Stop: [
          {
            hooks: [
              {
                type: "command",
                command: $stop_cmd,
                timeoutSec: 5,
                statusMessage: "Verifying relay inbox"
              }
            ]
          }
        ]
      }
    }'
}

merge_hooks_file() {
  local desired_json="$1"
  local tmp
  tmp=$(mktemp)

  if [ -f "$HOOKS_FILE" ] && jq empty "$HOOKS_FILE" >/dev/null 2>&1; then
    jq \
      --argjson desired "$desired_json" \
      '
        def remove_owned_groups($event; $status; $script):
          .hooks[$event] = (
            (.hooks[$event] // [])
            | map(
                select(
                  (
                    (.hooks // [])
                    | any(
                        ((.statusMessage // "") == $status) or
                        (((.command // "") | tostring) | contains($script))
                      )
                  ) | not
                )
              )
          );

        .hooks = (.hooks // {})
        | remove_owned_groups("SessionStart"; "Connecting Relaycast"; "session-start.sh")
        | remove_owned_groups("UserPromptSubmit"; "Checking relay inbox"; "prompt-inbox.sh")
        | remove_owned_groups("Stop"; "Verifying relay inbox"; "stop-inbox.sh")
        | .hooks.SessionStart = ((.hooks.SessionStart // []) + $desired.hooks.SessionStart)
        | .hooks.UserPromptSubmit = ((.hooks.UserPromptSubmit // []) + $desired.hooks.UserPromptSubmit)
        | .hooks.Stop = ((.hooks.Stop // []) + $desired.hooks.Stop)
      ' "$HOOKS_FILE" > "$tmp"
  else
    printf '%s\n' "$desired_json" > "$tmp"
  fi

  write_if_changed "$HOOKS_FILE" "$tmp"
}

install_worker_agent() {
  if [ ! -f "$WORKER_SOURCE" ]; then
    return
  fi

  local tmp
  tmp=$(mktemp)
  cp "$WORKER_SOURCE" "$tmp"
  write_if_changed "$WORKER_TARGET" "$tmp"
}

main() {
  if ! command_exists jq; then
    exit 0
  fi

  mkdir -p "$CODEX_DIR" "$AGENTS_DIR"
  touch "$CONFIG_FILE"

  chmod +x "${SKILL_DIR}/scripts/setup.sh" "${SKILL_DIR}/hooks/"*.sh 2>/dev/null || true

  ensure_features_codex_hooks "$CONFIG_FILE"
  ensure_top_level_approval_policy "$CONFIG_FILE"
  local relay_cli legacy_state
  relay_cli=$(stable_relay_cli || true)
  legacy_state=$(legacy_npx_mcp_state "$CONFIG_FILE")
  case "$legacy_state" in
    exact_npx)
      if [ -n "$relay_cli" ]; then
        replace_exact_mcp_launcher "$CONFIG_FILE" "$relay_cli" '["mcp"]'
        printf 'Replaced the old Relay MCP start with %s.\n' "$relay_cli" >&2
      else
        replace_exact_mcp_launcher "$CONFIG_FILE" /usr/bin/false '[]'
        printf 'Switched off the old Relay MCP start because no installed agent-relay was found. Run npm install -g agent-relay, then rerun this setup.\n' >&2
      fi
      ;;
    exact_inert)
      if [ -n "$relay_cli" ]; then
        replace_exact_mcp_launcher "$CONFIG_FILE" "$relay_cli" '["mcp"]'
        printf 'Replaced the old Relay MCP start with %s.\n' "$relay_cli" >&2
      fi
      ;;
    edited_npx)
      printf 'An edited Relay MCP npx entry was left unchanged. Install agent-relay and update that entry yourself.\n' >&2
      ;;
  esac
  if [ -n "$relay_cli" ]; then
    if [ "$legacy_state" != edited_npx ]; then
      ensure_agent_relay_mcp_block "$CONFIG_FILE" "$relay_cli"
    fi
  fi
  merge_hooks_file "$(desired_hooks_json)"
  install_worker_agent
}

main "$@"
