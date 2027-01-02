use super::socket_response;
use crate::relay::copilot::{stop_wait, CopilotConfig};
use crate::relay::outbound::Build;
use anyhow::Result;
use serde::{
    de::{DeserializeOwned, IgnoredAny},
    Deserialize,
};
use serde_json::{json, Value};
use std::io::{BufReader, Read, Write};
use std::time::Duration;

/// A native Copilot hook talks only to this user's session socket. A stop
/// waits without model calls, and returns when the person cancels the hook,
/// setup is removed, the runtime exits, or the configured timeout approaches.
pub fn copilot_hook(development: bool, event: &str) -> Result<()> {
    let Some(mut value) = input(std::io::stdin().lock(), event) else {
        std::io::stdout().write_all(b"{}\n")?;
        return Ok(());
    };
    let Some(target) = crate::relay::session_socket::provider_hook_target(development) else {
        return Ok(());
    };
    let Some(socket) = target.socket.as_deref() else {
        // Neither the build's pointer nor its default socket: it is not
        // running. Say so once a chat, not on every tool call.
        if let ("start", Build::Profile(id)) = (event, &target.build) {
            let _ = writeln!(
                std::io::stderr(),
                "[Agent Relay] The Agent Relay app for this Copilot setup is not running, so this chat is not connected to Agent Relay. Open the app to connect this chat. (Build: {id})"
            );
        }
        return Ok(());
    };
    if value["relayEvent"] == "stop" && value["stopReason"] == "end_turn" {
        let stamp = (|| {
            let config = CopilotConfig::from_env(&|key| target.env(key), &target.home);
            let sid = value["sessionId"].as_str()?;
            match value["timestamp"].as_u64() {
                Some(timestamp) => stop_wait::started_snapshot(&config, sid, timestamp),
                None => stop_wait::snapshot(&config, sid),
            }
        })();
        if let Some(stamp) = stamp {
            value["relayJournal"] = stamp;
        }
    }
    let input = serde_json::to_vec(&value)?;
    let wait = waits(&value);
    let until = std::time::Instant::now() + Duration::from_secs(if wait { 3540 } else { 0 });
    loop {
        let response = socket_response(
            socket,
            "POST",
            "/copilot/hook",
            &input,
            Duration::from_secs(match event {
                // Native MCP attestation revalidates the sealed host and
                // held chat before issuing its exact-call capability. Keep
                // this caller alive while those checks finish under load.
                "before" => 58,
                "start" => 18,
                // A pending delivery revalidates the sealed native app. Let
                // that proof finish under load while the stop hook remains
                // alive; exiting after eight seconds invalidates its caller.
                "stop" => 30,
                _ => 8,
            }),
        );
        let Ok((status, bytes)) = response else {
            #[cfg(debug_assertions)]
            eprintln!("[copilot-hook] released: session socket transport");
            break;
        };
        if status != 200 {
            #[cfg(debug_assertions)]
            eprintln!("[copilot-hook] released: session socket HTTP {status}");
            break;
        }
        let Some(value) = answer(&bytes) else { break };
        if value.as_object().is_some_and(|o| !o.is_empty()) {
            let mut stdout = std::io::stdout();
            stdout.write_all(serde_json::to_string(&value)?.as_bytes())?;
            stdout.write_all(b"\n")?;
            stdout.flush()?;
            return Ok(());
        }
        if !wait || std::time::Instant::now() >= until {
            break;
        }
        std::thread::sleep(Duration::from_millis(1000));
    }
    std::io::stdout().write_all(b"{}\n")?;
    Ok(())
}

// Stream native input, skipping unneeded values rather than retaining tool
// results or truncating valid JSON at the old 4 MiB boundary. The total input
// limit is separate from the much smaller retained/socket fields.
const MAX_INPUT: u64 = 64 << 20;
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Hook<A> {
    session_id: String,
    cwd: Option<String>,
    initial_prompt: Option<String>,
    stop_reason: Option<String>,
    tool_name: Option<String>,
    tool_args: Option<A>,
    tool_calls: Option<Vec<ToolCall<A>>>,
    timestamp: Option<u64>,
}
#[derive(Deserialize)]
struct ToolCall<A> {
    name: String,
    args: A,
}
impl<A> Hook<A> {
    fn fields(&self) -> serde_json::Map<String, Value> {
        let mut fields = serde_json::Map::new();
        for (key, text, limit) in [
            ("sessionId", Some(self.session_id.as_str()), 4096),
            ("cwd", self.cwd.as_deref(), 4096),
            ("initialPrompt", self.initial_prompt.as_deref(), 96),
            ("stopReason", self.stop_reason.as_deref(), 4096),
        ] {
            if let Some(text) = text {
                fields.insert(
                    key.into(),
                    json!(text.chars().take(limit).collect::<String>()),
                );
            }
        }
        if let Some(timestamp) = self.timestamp {
            fields.insert("timestamp".into(), json!(timestamp));
        }
        fields
    }
}
fn read_hook<A: DeserializeOwned>(reader: impl Read) -> Option<Hook<A>> {
    let mut limited = reader.take(MAX_INPUT + 1);
    let mut parser = serde_json::Deserializer::from_reader(BufReader::new(&mut limited));
    let hook = Hook::deserialize(&mut parser).ok()?;
    parser.end().ok()?;
    drop(parser);
    (limited.limit() > 0).then_some(hook)
}
fn input(reader: impl Read, event: &str) -> Option<Value> {
    let mut fields = if event == "before" {
        let hook = read_hook::<Value>(reader)?;
        let (raw_name, raw_args) = match (
            hook.tool_name.as_deref(),
            hook.tool_args.as_ref(),
            hook.tool_calls.as_deref(),
        ) {
            (Some(name), Some(args), None) => (name, args),
            (None, None, Some([call])) => (call.name.as_str(), &call.args),
            _ => return None,
        };
        // Copilot's own question tool goes to question escalation; its
        // arguments may come as a JSON string.
        let question = raw_name == crate::relay::copilot::QUESTION_TOOL;
        // New Copilot installations use an unambiguous managed server ID.
        // Forward legacy names too; Desktop decides which calls it can sign.
        if !question {
            let name = raw_name
                .strip_prefix("agentrelay-")
                .or_else(|| raw_name.strip_prefix("agent-relay-"))?;
            if name.is_empty() {
                return None;
            }
        }
        let parsed = raw_args
            .as_str()
            .filter(|_| question)
            .and_then(|text| serde_json::from_str::<Value>(text).ok());
        let args = parsed
            .as_ref()
            .or(Some(raw_args))
            .filter(|v| v.is_object())?;
        if serde_json::to_vec(args).ok()?.len() > 32 * 1024 {
            return None;
        }
        let mut fields = hook.fields();
        fields.insert(
            "toolName".into(),
            json!(raw_name.chars().take(256).collect::<String>()),
        );
        fields.insert("toolArgs".into(), args.clone());
        fields
    } else {
        read_hook::<IgnoredAny>(reader)?.fields()
    };
    fields.insert("relayEvent".into(), json!(event));
    Some(Value::Object(fields))
}
fn answer(bytes: &[u8]) -> Option<Value> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    (value["ok"] == true && value["data"].is_object()).then(|| value["data"].clone())
}
fn waits(value: &Value) -> bool {
    value["relayEvent"] == "stop" && value["stopReason"] == "end_turn"
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn before_forwards_new_and_legacy_names_with_exact_arguments() {
        let args = json!({"text":"fixture reply","nested":{"number":1.0},"_meta":{"fixture":true}});
        for name in [
            "agentrelay-send_relay_message",
            "agent-relay-send_relay_message",
        ] {
            let payload =
                json!({"sessionId":"native-id","cwd":"/fixture","toolName":name,"toolArgs":args});
            let value = input(serde_json::to_vec(&payload).unwrap().as_slice(), "before").unwrap();
            assert_eq!(value["toolName"], name);
            assert_eq!(value["toolArgs"], args);
            assert_eq!(value["sessionId"], "native-id");
            assert_eq!(value["relayEvent"], "before");
        }
    }
    #[test]
    fn before_forwards_current_desktop_single_tool_call_shape() {
        let payload = json!({
            "sessionId":"native-id",
            "cwd":"/fixture",
            "toolCalls":[{"id":"call-1","name":"agentrelay-list_relay_agents","args":{"status":"all"}}]
        });
        let value = input(serde_json::to_vec(&payload).unwrap().as_slice(), "before").unwrap();
        assert_eq!(value["toolName"], "agentrelay-list_relay_agents");
        assert_eq!(value["toolArgs"], json!({"status":"all"}));
        assert_eq!(value["sessionId"], "native-id");
        for bad in [
            json!([]),
            json!([{"name":"agentrelay-list_relay_agents","args":{}},
                {"name":"agentrelay-send_relay_message","args":{}}]),
            json!([{"name":"agentrelay-list_relay_agents","args":"{}"}]),
        ] {
            let mut invalid = payload.clone();
            invalid["toolCalls"] = bad;
            assert!(input(serde_json::to_vec(&invalid).unwrap().as_slice(), "before").is_none());
        }
        let mut mixed = payload;
        mixed["toolName"] = json!("agentrelay-list_relay_agents");
        mixed["toolArgs"] = json!({"status":"all"});
        assert!(input(serde_json::to_vec(&mixed).unwrap().as_slice(), "before").is_none());
    }
    /// Copilot's `ask_user` is forwarded for question escalation, its
    /// arguments as an object or a JSON string; anything else is not.
    #[test]
    fn before_forwards_ask_user_with_object_or_string_arguments() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../fixtures/questions/copilot-1.0.94-pre-tool-use-ask-user.json"
        ))
        .unwrap();
        let payload = fixture["input"].clone();
        let value = input(serde_json::to_vec(&payload).unwrap().as_slice(), "before").unwrap();
        assert_eq!(value["toolName"], "ask_user");
        assert_eq!(value["toolArgs"], payload["toolArgs"]);
        let mut stringly = payload.clone();
        stringly["toolArgs"] = json!(payload["toolArgs"].to_string());
        let value = input(serde_json::to_vec(&stringly).unwrap().as_slice(), "before").unwrap();
        assert_eq!(value["toolArgs"], payload["toolArgs"]);
        for args in [json!("not json"), json!("[1,2]"), json!(3)] {
            let mut bad = payload.clone();
            bad["toolArgs"] = args.clone();
            assert!(
                input(serde_json::to_vec(&bad).unwrap().as_slice(), "before").is_none(),
                "{args}"
            );
        }
        // A string is only parsed for ask_user: a relay tool's must be an object.
        let mut relay = payload.clone();
        relay["toolName"] = json!("agentrelay-send_relay_message");
        relay["toolArgs"] = json!("{}");
        assert!(input(serde_json::to_vec(&relay).unwrap().as_slice(), "before").is_none());
    }

    /// The Copilot CLI 1.0.112's own `preToolUse` input for `ask_user` (its
    /// `elicitation` form, captured live) is forwarded whole.
    #[test]
    fn before_forwards_the_cli_form_ask_user() {
        for fixture in [
            include_str!("../fixtures/questions/copilot-1.0.112-pre-tool-use-ask-user.json"),
            include_str!("../fixtures/questions/copilot-1.0.112-pre-tool-use-ask-user-form.json"),
        ] {
            let payload = serde_json::from_str::<Value>(fixture).unwrap()["input"].clone();
            let value = input(serde_json::to_vec(&payload).unwrap().as_slice(), "before").unwrap();
            assert_eq!(value["toolName"], "ask_user");
            assert_eq!(value["toolArgs"], payload["toolArgs"]);
            assert_eq!(value["sessionId"], payload["sessionId"]);
        }
    }

    #[test]
    fn before_rejects_empty_and_unrelated_names_without_creating_a_call() {
        for name in [
            "agentrelay-",
            "agent-relay-",
            "other-send_relay_message",
            "agentrelay_other-send_relay_message",
        ] {
            let payload = json!({"sessionId":"native-id","toolName":name,"toolArgs":{}});
            assert!(input(serde_json::to_vec(&payload).unwrap().as_slice(), "before").is_none());
        }
    }
    #[test]
    fn before_keeps_the_serialized_argument_limit_for_both_namespaces() {
        let overhead = serde_json::to_vec(&json!({"text":""})).unwrap().len();
        for prefix in ["agentrelay-", "agent-relay-"] {
            let mut payload = json!({"sessionId":"native-id","toolName":format!("{prefix}send_relay_message"),
                "toolArgs":{"text":"x".repeat(32 * 1024 - overhead)}});
            let value = input(serde_json::to_vec(&payload).unwrap().as_slice(), "before").unwrap();
            assert_eq!(value["toolArgs"], payload["toolArgs"]);
            payload["toolArgs"]["text"] = json!("x".repeat(32 * 1024 - overhead + 1));
            assert!(input(serde_json::to_vec(&payload).unwrap().as_slice(), "before").is_none());
        }
    }
    #[test]
    fn hook_forwards_identity_without_large_tool_results_or_client_binding() {
        let payload = json!({"sessionId":"native-id","cwd":"/fixture","timestamp":1794029389427_u64,"relayJournal":{"identity":"forged"},"initialPrompt":"x".repeat(1000),"toolResult":"x".repeat(5 * 1024 * 1024),"toolArgs":{"patch":"x".repeat(5 * 1024 * 1024)},"relayBinding":"forged"});
        let value = input(serde_json::to_vec(&payload).unwrap().as_slice(), "tool").unwrap();
        assert_eq!(value["sessionId"], "native-id");
        assert_eq!(value["initialPrompt"].as_str().unwrap().len(), 96);
        assert!(value.get("toolResult").is_none());
        assert!(value.get("relayBinding").is_none());
        assert!(value.get("relayJournal").is_none());
        assert_eq!(value["timestamp"], 1794029389427_u64);
        assert!(serde_json::to_vec(&value).unwrap().len() < 1024);
    }
    #[test]
    fn socket_envelope_never_becomes_hook_output() {
        assert_eq!(answer(br#"{"ok":true,"data":{}}"#), Some(json!({})));
        assert_eq!(
            answer(br#"{"ok":true,"data":{"decision":"block","reason":"message"}}"#),
            Some(json!({"decision":"block","reason":"message"}))
        );
        assert!(answer(br#"{"ok":false,"error":{"message":"failed"}}"#).is_none());
    }
    #[test]
    fn malformed_input_is_quiet_and_only_end_turn_waits() {
        for bytes in [b"null".as_slice(), b"[]", b"invalid"] {
            assert!(input(bytes, "stop").is_none());
        }
        assert!(!waits(
            &json!({"relayEvent":"stop","stopReason":"cancelled"})
        ));
        assert!(!waits(
            &json!({"relayEvent":"tool","stopReason":"end_turn"})
        ));
        assert!(waits(&json!({"relayEvent":"stop","stopReason":"end_turn"})));
        assert!(waits(
            &json!({"relayEvent":"stop","stopReason":"end_turn", "timestamp":123, "relayJournal":{}})
        ));
    }
}
