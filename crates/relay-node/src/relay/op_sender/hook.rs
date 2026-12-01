//! The opt-in hook from the session socket's `/send` into protected sends.
//!
//! An actor is opted in exactly when an operator has set its approved
//! enrollment ref (`SenderStates::set_approved_ref`). Then every DM and
//! DM-thread reply it sends goes through the journal as a protected send,
//! and nothing else is allowed: no unsigned fallback, no attachments, no
//! channel posts, no owner-approval messages. Actors without a ref are
//! untouched and keep ordinary messaging.

use super::enrollment::SenderStates;
use super::http::{Client, Receipt, SendError};
use super::journal::Outbox;
use super::KeyStore;
use serde_json::{json, Value};
use std::path::Path;

/// What a session asked to send, as the protected path needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target<'a> {
    /// A new DM to a recipient by name.
    Name(&'a str),
    /// A new DM to an exact address.
    Address(&'a str),
    /// A reply beneath an original message.
    Reply(&'a str),
}

/// Whether `agent` (Core-local id) is opted in to protected sending.
/// Unreadable state counts as opted in: it must fail closed, never fall
/// back to an unsigned send.
pub fn opted_in(private_dir: &Path, agent: &str) -> bool {
    match SenderStates::new(private_dir).load(agent) {
        Ok(state) => state.approved_enrollment_ref.is_some(),
        Err(_) => true,
    }
}

/// The path and exact body a protected send carries, matching the
/// ordinary SDK bodies (DM `mode: "wait"`; reply text only).
pub fn request(target: &Target<'_>, text: &str) -> (String, Value) {
    match target {
        Target::Name(name) => (
            "/v1/dm".into(),
            json!({"to": name, "text": text, "mode": "wait"}),
        ),
        Target::Address(address) => ("/v1/dm".into(), json!({"address": address, "text": text})),
        Target::Reply(parent) => (
            format!("/v1/messages/{parent}/replies"),
            json!({"text": text}),
        ),
    }
}

/// Sends one protected DM or reply through the journal, over `client`.
pub fn send_with(
    private_dir: &Path,
    agent: &str,
    target: &Target<'_>,
    text: &str,
    request_key: &str,
    client: &Client,
) -> Result<Receipt, SendError> {
    let (path, body) = request(target, text);
    Outbox::new(private_dir).send(
        &SenderStates::new(private_dir),
        &KeyStore::new(private_dir),
        agent,
        &path,
        &body,
        request_key,
        client,
    )
}

/// `send_with` over the production client: an HTTPS origin only. A base
/// URL that is not one is refused (fail closed), never sent unsigned.
pub fn send(
    private_dir: &Path,
    agent: &str,
    base_url: &str,
    bearer: &str,
    target: &Target<'_>,
    text: &str,
    request_key: &str,
) -> Result<Receipt, SendError> {
    let client = Client::new(base_url, bearer).map_err(|_| SendError::Unconfigured)?;
    send_with(private_dir, agent, target, text, request_key, &client)
}

#[cfg(test)]
mod tests {
    use super::super::http::tests::{enrolled, enrollment_answer, fake_engine};
    use super::*;

    #[test]
    fn opt_in_follows_the_operator_ref_and_fails_closed_on_unreadable_state() {
        let folder = tempfile::tempdir().unwrap();
        assert!(!opted_in(folder.path(), "local-1"));
        SenderStates::new(folder.path())
            .set_approved_ref("local-1", Some("approved"))
            .unwrap();
        assert!(opted_in(folder.path(), "local-1"));
        std::fs::write(
            folder.path().join("op-sender-state/local-2.json"),
            b"not json",
        )
        .unwrap();
        assert!(
            opted_in(folder.path(), "local-2"),
            "unreadable state fails closed"
        );
    }

    #[test]
    fn bodies_match_the_ordinary_sdk_shapes() {
        assert_eq!(
            request(&Target::Name("alice"), "hi"),
            (
                "/v1/dm".into(),
                json!({"to": "alice", "text": "hi", "mode": "wait"})
            )
        );
        assert_eq!(
            request(&Target::Address("alice@node"), "hi"),
            (
                "/v1/dm".into(),
                json!({"address": "alice@node", "text": "hi"})
            )
        );
        assert_eq!(
            request(&Target::Reply("42"), "hi"),
            ("/v1/messages/42/replies".into(), json!({"text": "hi"}))
        );
    }

    #[test]
    fn an_opted_in_actor_sends_through_the_journal_and_a_plain_http_base_is_refused() {
        let (url, seen) = fake_engine(Box::new(|r| match r.path.as_str() {
            "/v1/dm" => Some((
                201,
                json!({"ok": true, "data": {"id": "77", "message": {"id": "77"}}}).to_string(),
            )),
            _ => enrollment_answer(r),
        }));
        let (folder, _states, _keys, client) = enrolled(&url);
        let receipt = send_with(
            folder.path(),
            "local-1",
            &Target::Name("worker"),
            "hello",
            "hook-1",
            &client,
        )
        .unwrap();
        assert_eq!(receipt.message_id, "77");
        assert!(
            folder
                .path()
                .join("op-sender-outbox")
                .read_dir()
                .unwrap()
                .count()
                >= 1
        );
        let before = seen.lock().unwrap().len();
        // The production constructor refuses a non-HTTPS base: nothing sent.
        assert_eq!(
            send(
                folder.path(),
                "local-1",
                &url,
                "at_test",
                &Target::Name("worker"),
                "x",
                "hook-2"
            ),
            Err(SendError::Unconfigured)
        );
        assert_eq!(seen.lock().unwrap().len(), before);
        // A non-numeric parent is not a proof operation.
        assert!(matches!(
            send_with(
                folder.path(),
                "local-1",
                &Target::Reply("abc"),
                "x",
                "hook-3",
                &client
            ),
            Err(SendError::Proof(_))
        ));
    }
}
