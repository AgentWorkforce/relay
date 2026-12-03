use super::*;

#[test]
fn only_send_is_exposed_and_arbitrary_commands_never_reach_transport() {
    let mut sent = Vec::new();
    let mut send = |value: &Value| {
        sent.push(value.clone());
        Ok(json!({"message_id":"42"}))
    };
    let list = dispatch(&json!({"id":1,"method":"tools/list"}), &mut send);
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 1);
    assert_eq!(list["result"]["tools"][0]["name"], TOOL);
    for params in [
        json!({"name":"shell","arguments":{"command":"echo unsafe"}}),
        json!({"name":TOOL,"arguments":{"to":"alice","text":"hi","command":"echo unsafe"}}),
    ] {
        let answer = dispatch(
            &json!({"id":2,"method":"tools/call","params":params}),
            &mut send,
        );
        assert!(answer.get("error").is_some() || answer["result"]["isError"] == true);
    }
    let result = dispatch(
        &json!({"id":3,"method":"tools/call","params":{"name":TOOL,"arguments":{"to":"alice@laptop","text":"hello","reply_to":"42"}}}),
        &mut send,
    );
    assert!(result["result"].get("isError").is_none());
    assert_eq!(
        sent,
        [json!({"to":"alice@laptop","text":"hello","reply_to":"42"})]
    );
}

#[test]
fn message_schema_bounds_receiver_body_and_parent_without_extra_authority() {
    assert!(valid_arguments(&json!({"to":"@alice","text":"hi"})));
    for to in [
        "",
        "alice bob",
        "alice\n",
        "alice@@host",
        "alice@",
        "a/b",
        "$(id)",
    ] {
        assert!(!valid_arguments(&json!({"to":to,"text":"hi"})), "{to:?}");
    }
    for arguments in [
        json!({"to":"alice","text":" "}),
        json!({"to":"alice","text":"\0"}),
        json!({"to":"alice","text":"a".repeat(65_537)}),
        json!({"to":"alice","text":"hi","reply_to":"abc"}),
        json!({"to":"alice","text":"hi","reply_to":42}),
        json!({"to":"alice","text":"hi","reply_to":"9".repeat(33)}),
        json!({"to":"alice","text":"hi","socket":"/tmp/socket"}),
        json!({"to":false,"text":"hi"}),
    ] {
        assert!(!valid_arguments(&arguments));
    }
}

#[test]
fn failed_transport_never_becomes_a_successful_tool_result() {
    let result = dispatch(
        &json!({"id":1,"method":"tools/call","params":{"name":TOOL,"arguments":{"to":"alice","text":"nonce"}}}),
        &mut |_| anyhow::bail!("private backend details"),
    );
    assert_eq!(result["result"]["isError"], true);
    assert!(!result.to_string().contains("private backend details"));
}

#[test]
fn a_refused_send_shows_the_sockets_own_reason() {
    let body = br#"{"ok":false,"error":{"code":"ambiguous_recipient","message":"\"codex\" matches more than one agent: codex-a@m, codex-b@m. Send to one full address."}}"#;
    let result = dispatch(
        &json!({"id":1,"method":"tools/call","params":{"name":TOOL,"arguments":{"to":"codex","text":"hi"}}}),
        &mut |_| Err(Refused::from_body(body, 400).into()),
    );
    assert_eq!(result["result"]["isError"], true);
    assert_eq!(
        result["result"]["content"][0]["text"],
        "Agent Relay could not send this message: \"codex\" matches more than one agent: codex-a@m, codex-b@m. Send to one full address. No broader permission was granted."
    );
    assert_eq!(
        Refused::from_body(b"not json", 502).to_string(),
        "Agent Relay refused the send (HTTP 502)."
    );
}

#[test]
fn the_tool_teaches_the_messaging_etiquette() {
    let description = tool()["description"].as_str().unwrap().to_string();
    assert!(description.ends_with(crate::relay::hosted_mcp::ETIQUETTE));
}

#[test]
fn successful_send_requires_the_nested_authenticated_receipt() {
    let wire =
        json!({"ok":true,"data":{"from":"devin-worker","to":"alice@laptop","message_id":"123456"}});
    assert_eq!(
        receipt(&serde_json::to_vec(&wire).unwrap(), "alice@laptop").unwrap(),
        json!({"accepted":true,"from":"devin-worker","to":"alice@laptop","message_id":"123456"})
    );
    let display_name =
        json!({"ok":true,"data":{"from":"devin-worker","to":"alice","message_id":"123456"}});
    assert!(receipt(&serde_json::to_vec(&display_name).unwrap(), "@alice").is_ok());
}

#[test]
fn http_success_with_false_ok_missing_id_or_wrong_destination_is_not_accepted() {
    let valid =
        json!({"ok":true,"data":{"from":"devin-worker","to":"alice@laptop","message_id":"123456"}});
    for (key, value) in [
        ("ok", json!(false)),
        ("message_id", Value::Null),
        ("message_id", json!("")),
        ("message_id", json!(123)),
        ("from", json!("")),
        ("to", json!("different@laptop")),
    ] {
        let mut wire = valid.clone();
        if key == "ok" {
            wire[key] = value;
        } else {
            wire["data"][key] = value;
        }
        assert!(receipt(&serde_json::to_vec(&wire).unwrap(), "alice@laptop").is_err());
    }
    assert!(receipt(br#"{"ok":true,"message_id":"123456"}"#, "alice@laptop").is_err());
}

#[test]
fn binding_is_the_current_helper_with_no_caller_identity_or_credentials() {
    let production = definition(
        Path::new("/trusted/helper"),
        "fresh-alias",
        &Build::Production,
        Harness::Devin,
    );
    assert_eq!(
        production,
        json!({"name":"fresh-alias","command":"/trusted/helper","args":["devin-spawn-mcp"],"env":[]})
    );
    assert_eq!(
        definition(
            Path::new("/trusted/helper"),
            "fresh-alias",
            &Build::Development,
            Harness::Devin
        )["args"],
        json!(["devin-spawn-mcp", "--dev"])
    );
    assert_eq!(
        definition(
            Path::new("/trusted/helper"),
            "fresh-alias",
            &Build::Profile("devaws".into()),
            Harness::Devin
        )["args"],
        json!(["devin-spawn-mcp", "--profile=devaws"])
    );
}

#[test]
fn the_schema_and_arguments_accept_only_a_bounded_explicit_key() {
    let schema = tool()["inputSchema"].clone();
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(
        schema["properties"]["idempotency_key"],
        json!({"type":"string","minLength":1,"maxLength":255,"pattern":"^[!-~]{1,255}$"})
    );
    for key in ["!", "retry-key-42", &"~".repeat(255)] {
        assert!(valid_arguments(
            &json!({"to":"alice","text":"hi","idempotency_key":key})
        ));
    }
    let mut calls = 0;
    let mut send = |_: &Value| {
        calls += 1;
        Ok(json!({}))
    };
    for key in [
        json!(""),
        json!("bad\r\nX-Actor:other"),
        json!("bad key"),
        json!("é"),
        json!("\u{7f}"),
        json!("x".repeat(256)),
        Value::Null,
        json!(42),
        json!(false),
    ] {
        let arguments = json!({"to":"alice","text":"hi","idempotency_key":key});
        assert!(!valid_arguments(&arguments));
        let response = dispatch(
            &json!({"id":1,"method":"tools/call","params":{"name":TOOL,"arguments":arguments}}),
            &mut send,
        );
        assert_eq!(response["result"]["isError"], true);
    }
    for field in ["headers", "actor", "socket", "method", "path"] {
        let mut arguments = json!({"to":"alice","text":"hi","idempotency_key":"retry-1"});
        arguments[field] = json!("untrusted");
        assert!(!valid_arguments(&arguments));
        let response = dispatch(
            &json!({"id":1,"method":"tools/call","params":{"name":TOOL,"arguments":arguments}}),
            &mut send,
        );
        assert_eq!(response["result"]["isError"], true);
    }
    assert_eq!(
        calls, 0,
        "invalid or extra-authority inputs never reach transport"
    );
}

#[test]
fn the_tool_retries_a_504_with_the_same_fixed_key_and_body() {
    let arguments = json!({"to":"alice@laptop","text":"hello","reply_to":"42","idempotency_key":"manual-retry-42"});
    let captured = crate::relay::cli::capture_test_send_requests(2, true, |socket| {
        assert!(send_message_on_socket(&arguments, socket).is_err());
        assert_eq!(
            send_message_on_socket(&arguments, socket).unwrap()["accepted"],
            true
        );
    });
    for request in &captured {
        assert!(request.starts_with("POST /send?to=alice@laptop&reply_to=42 HTTP/1.1\r\n"));
        assert_eq!(
            request
                .matches("\r\nIdempotency-Key: manual-retry-42\r\n")
                .count(),
            1
        );
        assert!(request
            .split("\r\n\r\n")
            .next()
            .unwrap()
            .lines()
            .skip(1)
            .filter_map(|line| line.split_once(':'))
            .all(|(name, _)| !name.eq_ignore_ascii_case("authorization")));
        assert!(request.ends_with("\r\n\r\nhello"));
    }
    assert_eq!(
        captured[0], captured[1],
        "no new key, body or caller header is generated"
    );
}

#[test]
fn the_ordinary_tool_send_stays_keyless() {
    let captured = crate::relay::cli::capture_test_send_requests(1, false, |socket| {
        assert_eq!(
            send_message_on_socket(&json!({"to":"alice@laptop","text":"hello"}), socket).unwrap()
                ["accepted"],
            true
        );
    });
    assert!(!captured[0]
        .to_ascii_lowercase()
        .contains("idempotency-key:"));
}
