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

#[test]
fn protected_tool_guidance_requires_a_caller_key_without_changing_ordinary_schema() {
    let description = tool()["description"].as_str().unwrap().to_string();
    assert!(description
        .contains("optional for ordinary sends and required for protected DMs and replies"));
    assert!(description.contains("reuse it unchanged for an exact retry"));
    assert_eq!(tool()["inputSchema"]["required"], json!(["to", "text"]));
}

#[test]
fn lost_socket_receipts_are_unknown_and_keyed_retries_keep_exact_wire_bytes() {
    use crate::relay::transport::CoreListener;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    struct OwnedSocket {
        socket: std::path::PathBuf,
        worker: Option<std::thread::JoinHandle<Vec<String>>>,
        _home: tempfile::TempDir,
    }
    impl Drop for OwnedSocket {
        fn drop(&mut self) {
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }
    for invalid_receipt in ["lost", "contradictory", "null-error"] {
        for keyed in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let socket = home.path().join("mcp-loss.sock");
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let mut listener = {
                let _entered = runtime.enter();
                CoreListener::bind(&socket).unwrap()
            };
            let count = if keyed { 2 } else { 1 };
            let worker = std::thread::spawn(move || {
                runtime.block_on(async move {
            tokio::time::timeout(std::time::Duration::from_secs(5), async move {
                let mut requests = Vec::new();
                for index in 0..count {
                    let mut stream = listener.accept().await.unwrap();
                    let mut head = Vec::new();
                    while !head.ends_with(b"\r\n\r\n") {
                        assert!(head.len() < 8192);
                        head.push(stream.read_u8().await.unwrap());
                    }
                    let head = String::from_utf8(head).unwrap();
                    let length: usize = head.lines().find_map(|line| line.strip_prefix("Content-Length: ")).unwrap().parse().unwrap();
                    assert!(length <= 65_536);
                    let mut body = vec![0; length];
                    stream.read_exact(&mut body).await.unwrap();
                    requests.push(format!("{head}{}", String::from_utf8(body).unwrap()));
                    if index == 0 && invalid_receipt == "lost" { continue; } // full request read, then receipt loss
                    let body = if index == 0 && invalid_receipt == "contradictory" {
                        r#"{"ok":true,"data":{"from":"mcp-worker","to":"alice@laptop","message_id":"123456"},"error":{"code":"refused","message":"private fixture response"}}"#
                    } else if index == 0 && invalid_receipt == "null-error" {
                        r#"{"ok":true,"data":{"from":"mcp-worker","to":"alice@laptop","message_id":"123456"},"error":null}"#
                    } else { r#"{"ok":true,"data":{"from":"mcp-worker","to":"alice@laptop","message_id":"123456"}}"# };
                    let response = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    stream.write_all(response.as_bytes()).await.unwrap();
                }
                requests
            }).await.expect("owned MCP receipt-loss server must finish within5s")
        })
            });
            let mut owned = OwnedSocket {
                socket,
                worker: Some(worker),
                _home: home,
            };
            let mut arguments =
                json!({"to":"alice@laptop","text":"same frozen tool request","reply_to":"42"});
            if keyed {
                arguments["idempotency_key"] = json!("mcp-receipt-loss");
            }
            let request =
                json!({"id":1,"method":"tools/call","params":{"name":TOOL,"arguments":arguments}});
            let first = dispatch(&request, &mut |args| {
                send_message_on_socket(args, &owned.socket)
            });
            assert_eq!(first["result"]["isError"], true);
            let reason = first["result"]["content"][0]["text"].as_str().unwrap();
            assert!(reason.contains("delivery is unknown"));
            assert!(
                !reason.contains("could not send this message")
                    && !reason.contains("private fixture response")
            );
            if keyed {
                assert!(reason.contains("same idempotency_key"));
                let retried = dispatch(&request, &mut |args| {
                    send_message_on_socket(args, &owned.socket)
                });
                assert!(retried["result"].get("isError").is_none());
                assert!(retried["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("123456"));
            } else {
                assert!(reason.contains("inspect the conversation"));
                assert!(!reason.contains("reuse the same"));
            }
            let captured = owned.worker.take().unwrap().join().unwrap();
            assert_eq!(captured.len(), count);
            if keyed {
                assert_eq!(captured[0], captured[1]);
                assert_eq!(
                    captured[0]
                        .matches("\r\nIdempotency-Key: mcp-receipt-loss\r\n")
                        .count(),
                    1
                );
            } else {
                assert!(!captured[0]
                    .to_ascii_lowercase()
                    .contains("idempotency-key:"));
            }
        }
    }
}

#[test]
fn socket_setup_and_known_unsent_timeouts_are_distinct_from_unknown_delivery() {
    use crate::relay::transport::CoreListener;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    struct OwnedResponseWorker(Option<std::thread::JoinHandle<Vec<String>>>);
    impl Drop for OwnedResponseWorker {
        fn drop(&mut self) {
            if let Some(worker) = self.0.take() {
                let _ = worker.join();
            }
        }
    }
    for keyed in [false, true] {
        let mut arguments = json!({"to":"alice@laptop","text":"same request"});
        if keyed {
            arguments["idempotency_key"] = json!("mcp-uncertain");
        }
        let request =
            json!({"id":1,"method":"tools/call","params":{"name":TOOL,"arguments":arguments}});
        let home = tempfile::tempdir().unwrap();
        let missing = home.path().join("absent.sock");
        let setup = dispatch(&request, &mut |args| send_message_on_socket(args, &missing));
        let reason = setup["result"]["content"][0]["text"].as_str().unwrap();
        assert_eq!(setup["result"]["isError"], true);
        assert!(reason.contains("this attempt did not submit a send"));
        assert!(
            !reason.contains("delivery is unknown") && !reason.contains("inspect the conversation")
        );
        assert!(!reason.contains(missing.to_str().unwrap()));
        for (case, (status, response, uncertain)) in [
            (
                504,
                r#"{"ok":false,"error":{"code":"send_in_doubt","message":"private backend detail"}}"#,
                true,
            ),
            (504, "gateway timed out", true),
            (503, "", true),
            (502, "private unreadable failure", true),
            (409, r#"{"ok":true,"data":{"from":"devin-worker","to":"alice@laptop","message_id":"contradictory-receipt-id"}}"#, true),
            (503, r#"[false,["sender_proof_invalid","proof refused"]]"#, true),
            (500, r#"{"ok":false,"error":{"code":"unknown","code":"sender_proof_invalid","message":"proof refused"}}"#, true),
            (503, r#"{"ok":false,"error":{"code":"sender_proof_invalid","message":"proof refused"},"data":{"message_id":"contradictory-receipt-id"}}"#, true),
            (504, r#"[false,["send_timed_out","nothing was sent"]]"#, true),
            (504, r#"{"ok":false,"error":["send_timed_out","nothing was sent"]}"#, true),
            (200, r#"{"ok":false,"ok":true,"data":{"from":"devin-worker","to":"alice@laptop","message_id":"123456"}}"#, true),
            (200, r#"{"ok":true,"data":{"from":"devin-worker","to":"alice@laptop","message_id":"999"},"data":{"from":"devin-worker","to":"alice@laptop","message_id":"123456"}}"#, true),
            (200, r#"{"ok":true,"data":{"from":"devin-worker","to":"alice@laptop","message_id":"999","message_id":"123456"}}"#, true),

            (504, r#"{"ok":false,"error":{"code":"unknown","code":"send_timed_out","message":"nothing was sent"}}"#, true),
            (504, r#"{"ok":true,"ok":false,"error":{"code":"send_timed_out","message":"nothing was sent"}}"#, true),
            (504, r#"{"ok":false,"error":{"code":"send_in_doubt","message":"The generated retry may have delivered. Idempotency-Key: generated-fixture-key\nRetry only with this exact key, recipient, parent and text on the same ordinary route/mode."}}"#, true),
            (
                504,
                r#"{"ok":false,"error":{"code":"other_gateway_timeout","message":"private backend detail"}}"#,
                true,
            ),
            (
                503,
                r#"{"ok":false,"error":{"code":"send_in_doubt","message":"private backend detail"}}"#,
                true,
            ),
            (
                504,
                r#"{"ok":false,"error":{"code":"send_timed_out","message":"Agent Relay could not send within 45 seconds, and nothing was sent. Try again."}}"#,
                false,
            ),
            (504, r#"{"ok":false,"error":{"code":"send_timed_out","message":"nothing was sent"},"data":{"from":"devin-worker","to":"alice@laptop","message_id":"contradictory-receipt-id"}}"#, true),
            (504, r#"{"ok":false,"error":{"code":"send_timed_out","message":"nothing was sent"},"data":null}"#, true),
            (504, r#"{"ok":false,"error":{"code":"send_timed_out","message":"nothing was sent"},"message_id":"contradictory-receipt-id"}"#, true),
            (504, r#"{"ok":false,"error":{"code":"send_timed_out","message":"nothing was sent","message_id":"contradictory-receipt-id"}}"#, true),
            (504, r#"{"ok":false,"error":{"code":"send_timed_out","message":"nothing was sent","data":null}}"#, true),
            (504, r#"{"ok":false,"error":{"code":"send_timed_out","message":"nothing was sent","accepted":true}}"#, true),
            (504, r#"{"ok":true,"error":{"code":"send_timed_out","message":"nothing was sent"}}"#, true),
            (504, r#"{"error":{"code":"send_timed_out","message":"nothing was sent"}}"#, true),
            (504, r#"{"ok":false,"error":{"code":"send_timed_out"}}"#, true),
            (504, r#"{"ok":false,"error":{"code":"send_timed_out","message":7}}"#, true),
            (504, r#"{"ok":false,"error":{"code":"send_timed_out","message":""}}"#, true),
            (
                403,
                r#"{"ok":false,"error":{"code":"sender_proof_invalid","message":"proof refused"}}"#,
                false,
            ),
        ].into_iter().enumerate() {
            let socket = home
                .path()
                .join(format!("response-{case}-{status}.sock"));
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let mut listener = {
                let _entered = runtime.enter();
                CoreListener::bind(&socket).unwrap()
            };
            // A valid receipt for this exact keyed request may precede a
            // later known-unsent attempt. Do not erase that earlier history.
            let prior_delivery = keyed && response.contains("send_timed_out");
            let mut worker = OwnedResponseWorker(Some(std::thread::spawn(move || {
                runtime.block_on(async move {
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    let mut requests = Vec::new();
                    for index in 0..(1 + usize::from(prior_delivery)) {
                    let mut stream = listener.accept().await.unwrap();
                    let mut head=Vec::new();
                    while !head.ends_with(b"\r\n\r\n") { assert!(head.len()<8192); head.push(stream.read_u8().await.unwrap()); }
                    let head=String::from_utf8(head).unwrap();
                    let length:usize=head.lines().find_map(|s|s.strip_prefix("Content-Length: ")).unwrap().parse().unwrap();
                    assert!(length<=65_536); let mut body=vec![0;length]; stream.read_exact(&mut body).await.unwrap();
                    assert_eq!(body,b"same request");
                    let (reply_status, reply_body) = if prior_delivery && index == 0 {
                        (200, r#"{"ok":true,"data":{"from":"devin-worker","to":"alice@laptop","message_id":"123456"}}"#)
                    } else { (status, response) };
                    let wire=format!("HTTP/1.1 {reply_status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply_body}",reply_body.len());
                    stream.write_all(wire.as_bytes()).await.unwrap();
                    requests.push(head);
                    }
                    requests
                }).await.expect("owned response server deadline")
            })
            })));
            if prior_delivery {
                let accepted = send_message_on_socket(&arguments, &socket).unwrap();
                assert_eq!(accepted["accepted"], true);
                assert_eq!(accepted["message_id"], "123456");
            }
            let answer = dispatch(&request, &mut |args| send_message_on_socket(args, &socket));
            let captured = worker.0.take().unwrap().join().unwrap();
            assert_eq!(captured.len(), 1 + usize::from(prior_delivery));
            for head in &captured {
                assert!(head.starts_with("POST /send?to=alice@laptop HTTP/1.1\r\n"));
                assert_eq!(
                    head.matches("Idempotency-Key: mcp-uncertain").count(),
                    usize::from(keyed)
                );
            }
            if prior_delivery {
                assert_eq!(
                    captured[0], captured[1],
                    "exact key, target and body framing survive the retry"
                );
            }
            assert_eq!(answer["result"]["isError"], true);
            let reason = answer["result"]["content"][0]["text"].as_str().unwrap();
            assert_eq!(reason.contains("delivery is unknown"), uncertain);
            if uncertain {
                assert!(
                    !reason.contains("could not send this message")
                        && !reason.contains("private backend detail")
                        && !reason.contains("private unreadable failure")
                        && !reason.contains("contradictory-receipt-id")
                );
                if !keyed && response.contains("generated-fixture-key") {
                    assert!(reason.contains("Idempotency-Key: generated-fixture-key"));
                    assert!(reason.contains("same ordinary route/mode") && reason.contains("recipient, parent and text"));
                    assert!(!reason.contains("No idempotency key was supplied"));
                } else {
                    assert_eq!(reason.contains("same idempotency_key"), keyed);
                    assert_eq!(reason.contains("inspect the conversation"), !keyed);
                }
            } else if response.contains("send_timed_out") {
                if keyed {
                    assert!(reason.contains("This send attempt timed out before it started."));
                    assert!(
                        reason.contains("Prior use of this idempotency_key may have delivered.")
                    );
                    assert!(reason.contains("same key for any retry"));
                    assert!(reason.contains("earlier delivery remains uncertain"));
                    assert!(!reason.contains("nothing was sent"));
                } else {
                    assert!(reason.contains("Agent Relay could not send within 45 seconds, and nothing was sent. Try again."));
                    assert!(!reason.contains("same key"));
                    assert!(!reason.contains("idempotency_key"));
                }
                assert!(!reason.contains("inspect the conversation"));
            } else {
                assert!(reason.contains("proof refused"));
            }
        }
    }
}

#[test]
fn framed_maximum_key_and_text_fit_together_but_the_wire_reader_stays_bounded() {
    for (text, keyed) in [
        ("\"".repeat(65_440), false),
        ("\"".repeat(65_440), true),
        ("\u{1}".repeat(65_536), true),
    ] {
        let key = "\"".repeat(255); // visible ASCII with maximum JSON escaping
        let mut arguments = json!({"to":"alice", "text":text});
        if keyed {
            arguments["idempotency_key"] = json!(key);
        }
        assert!(
            valid_arguments(&arguments),
            "every decoded field is supported"
        );
        let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":TOOL,"arguments":arguments}});
        let mut wire = serde_json::to_vec(&request).unwrap();
        wire.push(b'\n');
        if keyed {
            assert!(
                wire.len() > 128 * 1024,
                "control exceeds the old wire-only limit"
            );
        }
        let mut reader = std::io::Cursor::new(wire);
        let mut output = Vec::new();
        let mut called = 0usize;
        run_io(
            &mut reader,
            &mut output,
            &mut |actual: &Value| -> Result<Value> {
                called += 1;
                assert!(actual["text"].as_str() == Some(text.as_str()));
                assert_eq!(
                    actual["idempotency_key"].as_str(),
                    keyed.then_some(key.as_str())
                );
                Ok(json!({"accepted":true,"message_id":"bounded-frame-fixture"}))
            },
        )
        .unwrap();
        assert_eq!(called, 1, "one actual bounded-reader dispatch");
        let response: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(response["id"], 1);
        assert_ne!(response["result"]["isError"], true);
        assert!(response.get("error").is_none());
    }
    let mut oversized = vec![b' '; FRAME_LIMIT as usize + 1];
    oversized.push(b'\n');
    let mut called = false;
    let mut output = Vec::new();
    let failure = run_io(
        &mut std::io::Cursor::new(oversized),
        &mut output,
        &mut |_: &Value| -> Result<Value> {
            called = true;
            Ok(Value::Null)
        },
    )
    .unwrap_err();
    assert!(failure.to_string().contains("frame is too large"));
    assert!(
        !called && output.is_empty(),
        "oversize refuses before dispatch/transport"
    );
}

#[test]
fn a_missing_selected_build_pointer_is_setup_failure_before_any_send() {
    for build in [
        Build::Production,
        Build::Development,
        Build::Profile("fixture".into()),
    ] {
        let home = tempfile::tempdir().unwrap();
        let arguments = json!({"to":"alice","text":"pointer setup"});
        let request =
            json!({"id":1,"method":"tools/call","params":{"name":TOOL,"arguments":arguments}});
        let reached_socket = std::cell::Cell::new(false);
        let answer = dispatch(&request, &mut |args| {
            let socket = pointed_send_socket(home.path(), &build)?;
            reached_socket.set(true);
            send_message_on_socket(args, &socket)
        });
        assert!(
            !reached_socket.get(),
            "missing pointer cannot reach transport"
        );
        assert_eq!(answer["result"]["isError"], true);
        let message = answer["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            message.contains("this attempt did not submit a send")
                && message.contains("selected Agent Relay build")
        );
        assert!(
            !message.contains("delivery is unknown")
                && !message.contains(home.path().to_str().unwrap())
        );
    }
}
