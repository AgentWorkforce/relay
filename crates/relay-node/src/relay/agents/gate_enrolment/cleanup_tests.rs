use super::*;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[tokio::test]
async fn cancelling_a_held_cleanup_keeps_its_unstarted_sibling() {
    let (core, _temp) = super::super::tests::test_core();
    let gate = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", gate.local_addr().unwrap());
    let now = Instant::now();
    let later = now + Duration::from_secs(3600);
    let cleanup = |name: &str, not_before| GateCleanup {
        base_url: base.clone(),
        name: name.into(),
        agent_id: format!("ag_{name}"),
        token: Secret::new(format!("rg_original_{name}")),
        recovery: Some(Secret::new(format!("original-recovery-{name}"))),
        refused: name == "busy",
        not_before,
    };
    core.gate_cleanups.lock().unwrap().extend([
        cleanup("first", now),
        cleanup("waiting", later),
        cleanup("second", now),
        cleanup("busy", now),
    ]);

    // Poll up to the real per-name lock, before either DELETE can start.
    let lock = core.gate_locks.get("first");
    let held = lock.lock().await;
    let mut pass = Box::pin(core.retry_gate_cleanups());
    assert!(futures_util::poll!(&mut pass).is_pending());
    assert!(core.claiming.lock().unwrap().contains("first"));
    core.gate_cleanups
        .lock()
        .unwrap()
        .push(cleanup("new", later));
    drop(pass);
    drop(held);

    {
        let queue = core.gate_cleanups.lock().unwrap();
        assert_eq!(queue.len(), 5);
        for (name, deadline) in [
            ("first", now),
            ("second", now),
            ("busy", now),
            ("waiting", later),
            ("new", later),
        ] {
            let item = queue.iter().find(|item| item.name == name).unwrap();
            let expected = cleanup(name, deadline);
            assert_eq!(item.base_url, expected.base_url);
            assert_eq!(item.agent_id, expected.agent_id);
            assert_eq!(item.token, expected.token);
            assert_eq!(item.recovery, expected.recovery);
            assert_eq!(item.refused, expected.refused);
            assert_eq!(item.not_before, deadline);
        }
    }
    assert!(core.claiming.lock().unwrap().is_empty());

    // Another enrolment owns the third due name during the retry. Its
    // claim must survive, with the refused token still awaiting recovery.
    core.claim_name("busy").unwrap();
    let serve = async {
        for name in ["first", "second"] {
            let (stream, _) = gate.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert!(line.starts_with("DELETE /v1/agent "));
            let mut authorized = false;
            loop {
                line.clear();
                assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((header, value)) = line.split_once(':') {
                    if header.eq_ignore_ascii_case("authorization") {
                        assert_eq!(value.trim(), format!("Bearer rg_original_{name}"));
                        authorized = true;
                    }
                }
            }
            assert!(authorized);
            reader
                .get_mut()
                .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
        }
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(core.retry_gate_cleanups(), serve);
    })
    .await
    .unwrap();
    let queue = core.gate_cleanups.lock().unwrap();
    assert_eq!(queue.len(), 3);
    assert_eq!(
        queue.iter().filter(|item| item.not_before == later).count(),
        2
    );
    let busy = queue.iter().find(|item| item.name == "busy").unwrap();
    assert!(busy.refused);
    assert!(busy.not_before > now);
    assert!(core.claiming.lock().unwrap().contains("busy"));
}
