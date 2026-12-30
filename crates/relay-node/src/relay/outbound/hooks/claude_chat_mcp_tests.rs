use super::*;
use crate::relay::{
    daemon::{Config, Core, Plugins},
    delivery::DeliveryTiming,
    paths::CorePaths,
    peer::current_uid,
    push::PushTiming,
    setup::DirectDelivery,
    test_account::TestAccount,
};
use serde_json::json;
use std::{collections::BTreeMap, sync::Arc, time::Duration};
struct Direct;
impl DirectDelivery for Direct {
    fn delivers_directly(&self) -> bool {
        false
    }
    fn managed_value(&self) -> Option<String> {
        None
    }
    fn user_choice(&self) -> Option<String> {
        None
    }
    fn set_direct_delivery(&self, _: bool) -> Result<(), String> {
        Ok(())
    }
}
fn fixture(account: Option<TestAccount>) -> (tempfile::TempDir, Outbound) {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().to_path_buf();
    let config = Config {
        paths: CorePaths::for_socket(home.join("core.sock")).unwrap(),
        home: home.clone(),
        app_data_dir: home.join("data"),
        env: BTreeMap::new(),
        version: "test".into(),
        host_name: "test".into(),
        rediscover_every: Duration::from_secs(3600),
        push_timing: PushTiming::default(),
        delivery_timing: DeliveryTiming::default(),
    };
    let plugins = Plugins {
        account: account.map(TestAccount::into_plugin),
        ..Plugins::default()
    };
    let (core, _) = Core::with_plugins(config, plugins);
    (directory, Outbound::new(core, Arc::new(Direct)))
}
fn request(method: &str) -> Request {
    Request {
        method: method.into(),
        path: "/claude-chat/mcp".into(),
        query: vec![],
        headers: Default::default(),
        body: serde_json::to_vec(
            &json!({"binding":{},"request":{"jsonrpc":"2.0","id":0,"method":"initialize"}}),
        )
        .unwrap(),
    }
}
fn private_route(pid: i32, uid: u32, request: &Request) -> Option<Result<Value, OutboundError>> {
    (request.path == "/claude-chat/mcp").then(|| Ok(json!({"fixture":true,"pid":pid,"uid":uid,"body":serde_json::from_slice::<Value>(&request.body).unwrap()})))
}
#[tokio::test]
async fn managed_claude_chat_mcp_post_reaches_the_private_handler_with_original_peer_and_body() {
    let mut account = TestAccount::new();
    account.session_route = Some(private_route);
    let (_directory, outbound) = fixture(Some(account));
    let value = outbound
        .handle(123, current_uid(), &request("POST"))
        .await
        .unwrap();
    assert_eq!(
        value,
        json!({"fixture":true,"pid":123,"uid":current_uid(),"body":{"binding":{},"request":{"jsonrpc":"2.0","id":0,"method":"initialize"}}})
    );
    assert_eq!(
        outbound
            .handle(123, current_uid(), &request("GET"))
            .await
            .unwrap_err()
            .status,
        404
    );
}
#[tokio::test]
async fn managed_claude_chat_mcp_without_a_private_handler_fails_closed() {
    for account in [None, Some(TestAccount::new())] {
        let (_directory, outbound) = fixture(account);
        let error = outbound
            .handle(123, current_uid(), &request("POST"))
            .await
            .unwrap_err();
        assert_eq!(
            (error.status, error.code.as_str()),
            (409, "claude_chat_native_unavailable")
        );
    }
}
fn private_refusal(_: i32, _: u32, request: &Request) -> Option<Result<Value, OutboundError>> {
    (request.path == "/claude-chat/mcp").then(|| {
        Err(OutboundError::new(
            403,
            "native_peer_unavailable",
            "The private verifier refused this caller.",
        ))
    })
}
#[tokio::test]
async fn managed_claude_chat_mcp_preserves_the_private_verifiers_refusal() {
    let mut account = TestAccount::new();
    account.session_route = Some(private_refusal);
    let (_directory, outbound) = fixture(Some(account));
    let error = outbound
        .handle(123, current_uid(), &request("POST"))
        .await
        .unwrap_err();
    assert_eq!(
        (error.status, error.code.as_str()),
        (403, "native_peer_unavailable")
    );
}
