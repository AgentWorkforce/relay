//! Host-side staging only. No RPC, model tool, or network route exposes this journal.
use super::{authorized, Binding};
use crate::relay::codex::TurnReceipt;
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::Value;

/// Constructed from a current authenticated Cloud lookup and the observed turn callback.
/// Never accept a serialized proof from a sender.
#[derive(PartialEq, Eq)]
struct Proof(String);

impl Proof {
    fn observed(
        response: &Value,
        binding: &Binding<'_>,
        current_user: &str,
        registered_thread: &str,
        receipt: &TurnReceipt,
        now: DateTime<Utc>,
    ) -> Option<Self> {
        if !authorized(response, binding, now)
            || response["senderUserId"].as_str() != Some(current_user)
            || binding.recipient_session_id != registered_thread
            || registered_thread != receipt.thread_id
            || receipt.client_message_id != binding.message_id
            || receipt.turn_id.is_empty()
            || registered_thread.is_empty()
        {
            return None;
        }
        Some(Self(
            serde_json::json!({
                "workspace": binding.workspace_id, "person": current_user,
                "sender": binding.sender_agent_id, "recipient": binding.recipient_agent_id,
                "session": binding.recipient_session_id, "message": binding.message_id,
                "request": binding.request_id, "thread": registered_thread, "turn": receipt.turn_id
            })
            .to_string(),
        ))
    }
}

#[derive(Debug, PartialEq)]
enum Capture {
    Ignored,
    Stored,
    Duplicate,
    Fallback,
}

#[derive(Debug, PartialEq)]
enum Replay {
    Frames(Vec<(i64, String)>),
    AwaitDurableReply,
    Fallback,
}

struct Outbox(Connection);

impl Outbox {
    fn open(path: &std::path::Path) -> rusqlite::Result<Self> {
        let db = Connection::open(path)?;
        db.execute_batch(
            "PRAGMA synchronous=FULL;
            BEGIN IMMEDIATE;
            CREATE TABLE IF NOT EXISTS voice_stream (
                proof TEXT PRIMARY KEY NOT NULL, stopped INTEGER NOT NULL DEFAULT 0
            );
            CREATE UNIQUE INDEX IF NOT EXISTS voice_request ON voice_stream (
                json_extract(proof,'$.workspace'),json_extract(proof,'$.request'));
            CREATE UNIQUE INDEX IF NOT EXISTS voice_dm ON voice_stream (
                json_extract(proof,'$.workspace'),json_extract(proof,'$.message'));
            -- AnswerTap keys UUIDs by ASCII lowercase. Build the replacement
            -- before retiring the raw index. Ambiguous old rows fail open()
            -- and closing this connection rolls back the schema transaction.
            CREATE UNIQUE INDEX IF NOT EXISTS voice_turn_canonical ON voice_stream (
                lower(json_extract(proof,'$.thread')),lower(json_extract(proof,'$.turn')));
            DROP INDEX IF EXISTS voice_turn;
            CREATE TABLE IF NOT EXISTS voice_frame (
                proof TEXT NOT NULL, seq INTEGER NOT NULL, body TEXT NOT NULL,
                PRIMARY KEY (proof, seq)
            );
            COMMIT;",
        )?;
        Ok(Self(db))
    }

    fn bind(&self, proof: &Proof) -> rusqlite::Result<bool> {
        let inserted = self.0.execute(
            "INSERT INTO voice_stream(proof) VALUES (?) ON CONFLICT(proof) DO NOTHING",
            [&proof.0],
        )?;
        Ok(inserted == 1)
    }

    fn stop(&self, proof: &Proof) -> rusqlite::Result<()> {
        self.0.execute(
            "UPDATE voice_stream SET stopped=1 WHERE proof=?",
            [&proof.0],
        )?;
        Ok(())
    }

    fn append(&mut self, proof: &Proof, seq: i64, body: &str) -> rusqlite::Result<Capture> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let active = tx
            .query_row(
                "SELECT stopped=0 FROM voice_stream WHERE proof=?",
                [&proof.0],
                |r| r.get::<_, bool>(0),
            )
            .optional()?;
        if active != Some(true) {
            return Ok(Capture::Fallback);
        }
        let previous = tx
            .query_row(
                "SELECT body FROM voice_frame WHERE proof=? AND seq=?",
                params![proof.0, seq],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        if previous.as_deref() == Some(body) {
            return Ok(Capture::Duplicate);
        }
        let (count, bytes): (i64,i64) = tx.query_row("SELECT count(*),coalesce(sum(length(CAST(body AS BLOB))),0) FROM voice_frame WHERE proof=?", [&proof.0], |r| Ok((r.get(0)?,r.get(1)?)))?;
        if seq != count + 1
            || count >= 512
            || body.is_empty()
            || body.len() > 4096
            || bytes + body.len() as i64 > 65536
        {
            tx.execute(
                "UPDATE voice_stream SET stopped=1 WHERE proof=?",
                [&proof.0],
            )?;
            tx.commit()?;
            return Ok(Capture::Fallback);
        }
        tx.execute(
            "INSERT INTO voice_frame VALUES (?,?,?)",
            params![proof.0, seq, body],
        )?;
        tx.commit()?;
        Ok(Capture::Stored)
    }

    /// Supply a proof reconstructed from fresh authorization on each replay.
    /// Reaching the last persisted frame never implies answer completion.
    fn replay(
        &mut self,
        proof: &Proof,
        after: i64,
        reauthorize: impl FnOnce() -> Option<Proof>,
    ) -> rusqlite::Result<Replay> {
        if reauthorize().as_ref() != Some(proof) {
            self.stop(proof)?;
            return Ok(Replay::Fallback);
        }
        let tx = self.0.transaction()?;
        let head = tx.query_row("SELECT (SELECT count(*) FROM voice_frame WHERE proof=s.proof) FROM voice_stream s WHERE proof=? AND stopped=0", [&proof.0], |r| r.get::<_,i64>(0)).optional()?;
        if after < 0 || head.is_none_or(|head| after > head) {
            return Ok(Replay::Fallback);
        }
        let mut statement =
            tx.prepare("SELECT seq,body FROM voice_frame WHERE proof=? AND seq>? ORDER BY seq")?;
        let frames: Vec<_> = statement
            .query_map(params![proof.0, after], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(if frames.is_empty() {
            Replay::AwaitDurableReply
        } else {
            Replay::Frames(frames)
        })
    }
}

/// A watcher is armed once, at the observed acceptance. After a restart only
/// persisted frames are replayable. Reopening a journal never starts a turn.
struct WatchCapture {
    proof: Proof,
    tap: crate::relay::codex::app_server::watch::answer::AnswerTap,
    receipt: TurnReceipt,
    request: String,
    completed: bool,
}

impl WatchCapture {
    fn start(
        journal: &mut Outbox,
        response: &Value,
        binding: &Binding<'_>,
        person: &str,
        thread: &str,
        receipt: TurnReceipt,
        now: DateTime<Utc>,
    ) -> rusqlite::Result<Option<Self>> {
        let Some(proof) = Proof::observed(response, binding, person, thread, &receipt, now) else {
            return Ok(None);
        };
        let mut tap = crate::relay::codex::app_server::watch::answer::AnswerTap::default();
        if !tap.arm(
            thread,
            &receipt.turn_id,
            binding.message_id,
            binding.request_id,
        ) {
            return Ok(None);
        }
        if !journal.bind(&proof)? {
            return Ok(None);
        }
        Ok(Some(Self {
            proof,
            tap,
            receipt,
            request: binding.request_id.into(),
            completed: false,
        }))
    }

    fn observe(
        &mut self,
        journal: &mut Outbox,
        message: &Value,
        reauthorize: impl FnOnce() -> Option<Proof>,
    ) -> rusqlite::Result<Capture> {
        if reauthorize().as_ref() != Some(&self.proof) {
            journal.stop(&self.proof)?;
            return Ok(Capture::Fallback);
        }
        if self.completed {
            return Ok(Capture::Ignored);
        }
        let receipt = &self.receipt;
        self.tap.observe(message);
        let frames = self.tap.take(
            &receipt.thread_id,
            &receipt.turn_id,
            &receipt.client_message_id,
            &self.request,
        );
        for frame in &frames {
            if journal.append(&self.proof, frame.seq as i64, &frame.text)? == Capture::Fallback {
                return Ok(Capture::Fallback);
            }
        }
        let params = &message["params"];
        let matches_id =
            |value: &Value, id: &str| value.as_str().is_some_and(|s| s.eq_ignore_ascii_case(id));
        if message["method"] == "turn/completed"
            && matches_id(&params["threadId"], &receipt.thread_id)
            && matches_id(&params["turn"]["id"], &receipt.turn_id)
            && params["turn"]["status"] == "completed"
        {
            self.completed = true;
            return Ok(Capture::Ignored);
        }
        if !self.tap.is_armed(&receipt.thread_id, &receipt.turn_id)
            || (message["method"] == "item/agentMessage/delta"
                && matches_id(&params["threadId"], &receipt.thread_id)
                && matches_id(&params["turnId"], &receipt.turn_id)
                && frames.is_empty()
                && !params["itemId"].as_str().is_some_and(|id| {
                    self.tap
                        .known_non_answer(&receipt.thread_id, &receipt.turn_id, id)
                }))
        {
            journal.stop(&self.proof)?;
            return Ok(Capture::Fallback);
        }
        Ok(if frames.is_empty() {
            Capture::Ignored
        } else {
            Capture::Stored
        })
    }
    fn disconnected(self, journal: &Outbox) -> rusqlite::Result<()> {
        if self.completed {
            Ok(())
        } else {
            journal.stop(&self.proof)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const THREAD: &str = "aaaaaaaa-aaaa-4aaa-aaaa-aaaaaaaaaaaa";
    fn issuance(now: DateTime<Utc>) -> (Binding<'static>, Value) {
        let binding = Binding {
            workspace_id: "w",
            sender_agent_id: "a",
            recipient_agent_id: "skip",
            recipient_session_id: THREAD,
            message_id: "dm",
            request_id: "r",
        };
        let response = serde_json::json!({"authorized":true, "workspaceId":"w", "senderAgentId":"a", "recipientAgentId":"skip", "recipientSessionId":THREAD, "messageId":"dm","requestId":"r","senderUserId":"person","expiresAt":(now + chrono::Duration::seconds(30)).to_rfc3339()});
        (binding, response)
    }
    fn proof(turn: &str) -> Proof {
        let now = Utc::now();
        let (binding, response) = issuance(now);
        let receipt = TurnReceipt::new(THREAD, turn, "dm").unwrap();
        assert!(Proof::observed(&response, &binding, "other", THREAD, &receipt, now).is_none());
        assert!(Proof::observed(&response, &binding, "person", "other", &receipt, now).is_none());
        Proof::observed(&response, &binding, "person", THREAD, &receipt, now).unwrap()
    }

    #[test]
    fn exact_binding_and_ack_loss_survive_restart_until_revocation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal");
        let bound = proof("turn");
        let mut journal = Outbox::open(&path).unwrap();
        journal.bind(&bound).unwrap();
        assert!(journal.bind(&proof("changed")).is_err());
        assert_eq!(journal.append(&bound, 1, "one").unwrap(), Capture::Stored);
        drop(journal);
        let mut journal = Outbox::open(&path).unwrap();
        assert_eq!(
            journal.append(&bound, 1, "one").unwrap(),
            Capture::Duplicate
        );
        assert_eq!(journal.append(&bound, 2, "two").unwrap(), Capture::Stored);
        assert_eq!(
            journal.replay(&bound, 1, || Some(proof("turn"))).unwrap(),
            Replay::Frames(vec![(2, "two".into())])
        );
        assert_eq!(
            journal.replay(&bound, 0, || None).unwrap(),
            Replay::Fallback
        );
        assert_eq!(
            journal.replay(&bound, 0, || Some(proof("turn"))).unwrap(),
            Replay::Fallback
        );
    }

    #[test]
    fn exact_same_session_answer_requires_an_observed_item_and_only_arms_once() {
        use serde_json::json;
        let mut journal = Outbox::open(std::path::Path::new(":memory:")).unwrap();
        let now = Utc::now();
        let (binding, response) = issuance(now);
        let turn = "bbbbbbbb-bbbb-4bbb-bbbb-bbbbbbbbbbbb";
        let receipt = TurnReceipt::new(THREAD, turn, "dm").unwrap();
        let mut capture = WatchCapture::start(
            &mut journal,
            &response,
            &binding,
            "person",
            THREAD,
            receipt.clone(),
            now,
        )
        .unwrap()
        .unwrap();
        assert!(WatchCapture::start(
            &mut journal,
            &response,
            &binding,
            "person",
            THREAD,
            receipt,
            now
        )
        .unwrap()
        .is_none());
        let started = json!({"method":"item/started","params":{"threadId":THREAD,"turnId":turn,"item":{"type":"agentMessage","id":"item","phase":"partial_answer"}}});
        let mut delta = json!({"method":"item/agentMessage/delta","params":{"threadId":THREAD,"turnId":turn,"itemId":"item","delta":"heard"}});
        let mut commentary = started.clone();
        commentary["params"]["item"]["phase"] = json!("commentary");
        for event in [&commentary, &delta] {
            assert_eq!(
                capture
                    .observe(&mut journal, event, || Some(proof(turn)))
                    .unwrap(),
                Capture::Ignored
            );
        }
        assert_eq!(
            capture
                .observe(&mut journal, &started, || Some(proof(turn)))
                .unwrap(),
            Capture::Ignored
        );
        assert_eq!(
            capture
                .observe(&mut journal, &delta, || Some(proof(turn)))
                .unwrap(),
            Capture::Stored
        );
        assert_eq!(
            journal
                .replay(&capture.proof, 0, || Some(proof(turn)))
                .unwrap(),
            Replay::Frames(vec![(1, "heard".into())])
        );
        delta["params"]["itemId"] = json!("missing");
        assert_eq!(
            capture
                .observe(&mut journal, &delta, || Some(proof(turn)))
                .unwrap(),
            Capture::Fallback
        );
        assert_eq!(
            journal
                .replay(&capture.proof, 0, || Some(proof(turn)))
                .unwrap(),
            Replay::Fallback
        );
    }

    #[test]
    fn distinct_deliveries_cannot_arm_case_aliases_of_an_existing_turn() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal");
        let now = Utc::now();
        let turn = "bbbbbbbb-bbbb-4bbb-bbbb-bbbbbbbbbbbb";
        let (binding, response) = issuance(now);
        let mut journal = Outbox::open(&path).unwrap();
        assert!(WatchCapture::start(
            &mut journal,
            &response,
            &binding,
            "person",
            THREAD,
            TurnReceipt::new(THREAD, turn, "dm").unwrap(),
            now
        )
        .unwrap()
        .is_some());
        drop(journal);

        let mut journal = Outbox::open(&path).unwrap();
        for (thread, turn) in [
            (THREAD.to_uppercase(), turn.to_string()),
            (THREAD.to_string(), turn.to_uppercase()),
        ] {
            let (mut binding, mut response) = issuance(now);
            binding.recipient_session_id = &thread;
            binding.message_id = "another-dm";
            binding.request_id = "another-request";
            response["recipientSessionId"] = thread.as_str().into();
            response["messageId"] = binding.message_id.into();
            response["requestId"] = binding.request_id.into();
            let receipt = TurnReceipt::new(&thread, &turn, binding.message_id).unwrap();
            let result = WatchCapture::start(
                &mut journal,
                &response,
                &binding,
                "person",
                &thread,
                receipt,
                now,
            );
            assert!(matches!(result, Err(rusqlite::Error::SqliteFailure(err, _))
                if err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE));
        }
    }

    #[test]
    fn legacy_claims_upgrade_without_rewriting_proofs_or_choosing_a_collision_winner() {
        let turn = "bbbbbbbb-bbbb-4bbb-bbbb-bbbbbbbbbbbb";
        for collision in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("journal");
            let mut journal = Outbox::open(&path).unwrap();
            journal
                .0
                .execute_batch(
                    "DROP INDEX voice_turn_canonical;
                CREATE UNIQUE INDEX voice_turn ON voice_stream (
                    json_extract(proof,'$.thread'),json_extract(proof,'$.turn'));",
                )
                .unwrap();
            let bound = proof(&turn.to_uppercase());
            assert!(journal.bind(&bound).unwrap());
            assert_eq!(
                journal.append(&bound, 1, "legacy").unwrap(),
                Capture::Stored
            );
            if collision {
                let mut alias: Value = serde_json::from_str(&bound.0).unwrap();
                alias["turn"] = turn.into();
                alias["message"] = "another-dm".into();
                alias["request"] = "another-request".into();
                assert!(journal.bind(&Proof(alias.to_string())).unwrap());
            }
            drop(journal);
            if collision {
                assert!(
                    matches!(Outbox::open(&path), Err(rusqlite::Error::SqliteFailure(err, _))
                    if err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE)
                );
                let db = Connection::open(&path).unwrap();
                assert_eq!(
                    db.query_row(
                        "SELECT count(*) FROM voice_stream INDEXED BY voice_turn",
                        [],
                        |r| r.get::<_, i64>(0)
                    )
                    .unwrap(),
                    2
                );
                assert_eq!(
                    db.query_row(
                        "SELECT body FROM voice_frame WHERE proof=?",
                        [&bound.0],
                        |r| r.get::<_, String>(0)
                    )
                    .unwrap(),
                    "legacy"
                );
            } else {
                let mut journal = Outbox::open(&path).unwrap();
                assert_eq!(
                    journal
                        .replay(&bound, 0, || Some(proof(&turn.to_uppercase())))
                        .unwrap(),
                    Replay::Frames(vec![(1, "legacy".into())])
                );
            }
        }
    }

    #[test]
    fn completed_answer_replays_after_disconnect() {
        use serde_json::json;
        let mut journal = Outbox::open(std::path::Path::new(":memory:")).unwrap();
        let now = Utc::now();
        let (binding, response) = issuance(now);
        let turn = "bbbbbbbb-bbbb-4bbb-bbbb-bbbbbbbbbbbb";
        let receipt = TurnReceipt::new(THREAD, turn, "dm").unwrap();
        let mut capture = WatchCapture::start(
            &mut journal,
            &response,
            &binding,
            "person",
            THREAD,
            receipt,
            now,
        )
        .unwrap()
        .unwrap();
        for event in [
            json!({"method":"item/started","params":{"threadId":THREAD,"turnId":turn,"item":{"type":"agentMessage","id":"i","phase":"final_answer"}}}),
            json!({"method":"item/agentMessage/delta","params":{"threadId":THREAD,"turnId":turn,"itemId":"i","delta":"done"}}),
            json!({"method":"turn/completed","params":{"threadId":THREAD,"turn":{"id":turn,"status":"completed"}}}),
        ] {
            capture
                .observe(&mut journal, &event, || Some(proof(turn)))
                .unwrap();
        }
        capture.disconnected(&journal).unwrap();
        assert_eq!(
            journal
                .replay(&proof(turn), 0, || Some(proof(turn)))
                .unwrap(),
            Replay::Frames(vec![(1, "done".into())])
        );
    }

    #[test]
    fn changed_duplicate_gap_and_overflow_stop_replay() {
        for (seq, body) in [(1, "changed"), (3, "gap"), (2, &"x".repeat(4097)[..])] {
            let mut journal = Outbox::open(std::path::Path::new(":memory:")).unwrap();
            let bound = proof("turn");
            journal.bind(&bound).unwrap();
            assert_eq!(journal.append(&bound, 1, "one").unwrap(), Capture::Stored);
            assert_eq!(
                journal.append(&bound, seq, body).unwrap(),
                Capture::Fallback
            );
            assert_eq!(
                journal.replay(&bound, 0, || Some(proof("turn"))).unwrap(),
                Replay::Fallback
            );
        }
    }
}
