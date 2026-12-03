//! HTTP details of the session socket's answers.

/// The reason phrase for `status`.
pub(super) fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

use super::{
    read_request, write_error, write_response, CoreStream, Outbound, OutboundError, Purpose,
    Request, READ_TIMEOUT,
};
use serde_json::{json, Map, Value};
use std::sync::Arc;

// Framing has admitted no handler or side effect. Both the daemon and a
// standalone RelaySocket::stop may cancel it; once a complete request returns,
// the caller retains its normal admitted-handler drain without this select.
async fn read_before_shutdown(
    stream: &mut CoreStream,
    mut core_stopping: tokio::sync::watch::Receiver<bool>,
    mut socket_stopping: tokio::sync::watch::Receiver<bool>,
) -> Result<Option<Request>, OutboundError> {
    tokio::select! {
        biased;
        _ = core_stopping.wait_for(|stopping| *stopping) => Ok(None),
        _ = socket_stopping.wait_for(|stopping| *stopping) => Ok(None),
        request = tokio::time::timeout(READ_TIMEOUT, read_request(stream)) =>
            request.unwrap_or(Ok(None)),
    }
}

pub(super) async fn connection(
    outbound: Arc<Outbound>,
    mut stream: CoreStream,
    mut socket_stopping: tokio::sync::watch::Receiver<bool>,
) {
    let request = match read_before_shutdown(
        &mut stream,
        outbound.core.shutdown_requested(),
        socket_stopping.clone(),
    )
    .await
    {
        Ok(None) => return,
        Err(error) if error.code == "closed" => return,
        Err(error) => {
            write_error(&mut stream, &error).await;
            return;
        }
        Ok(Some(request)) => request,
    };
    let peer = match stream.peer_credentials() {
        Ok(peer) => peer,
        Err(_) => {
            let error =
                OutboundError::new(403, "not_this_user", "The caller could not be identified.");
            write_error(&mut stream, &error).await;
            return;
        }
    };
    let Some(pid) = peer.pid else {
        write_error(&mut stream, &OutboundError::not_a_session()).await;
        return;
    };
    if request.method == "GET" && request.path == super::mobile_handoff::WATCH {
        // Only this read-only doorbell is cancellable. Include its entire
        // identity/listener/READY/ring I/O future so a blocked write also ends.
        // Admitted sends and other request effects retain their normal drain.
        let mut core_stopping = outbound.core.shutdown_requested();
        tokio::select! {
            biased;
            _ = core_stopping.wait_for(|stopping| *stopping) => {},
            _ = socket_stopping.wait_for(|stopping| *stopping) => {},
            _ = outbound.handle_connection(pid, peer.uid, &request, &mut stream) => {},
        }
        return;
    }
    let Some(response) = outbound
        .handle_connection(pid, peer.uid, &request, &mut stream)
        .await
    else {
        return;
    };
    match response {
        Ok(data) => write_response(&mut stream, 200, &json!({"ok": true, "data": data})).await,
        Err(error) => write_error(&mut stream, &error).await,
    }
}

pub fn payload(request: &Request, purpose: Purpose) -> Result<Map<String, Value>, OutboundError> {
    if matches!(purpose, Purpose::Send) && !request.query.is_empty() {
        let mut fields: Map<String, Value> = request
            .query
            .iter()
            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
            .collect();
        fields.insert(
            "text".into(),
            Value::String(String::from_utf8_lossy(&request.body).into_owned()),
        );
        return Ok(fields);
    }
    let body: &[u8] = if request.body.iter().all(u8::is_ascii_whitespace) {
        b"{}"
    } else {
        &request.body
    };
    let value: Value = serde_json::from_slice(body).map_err(|_| {
        let message = match purpose {
            Purpose::Send => {
                "Send JSON {\"address\"|\"to\"|\"channel\", \"text\", optional \"files\"}, or a destination query with the text as the body."
            }
            Purpose::Register => "Send JSON with optional \"name\" and \"description\".",
            Purpose::Json => "Send a JSON object for this route.",
        };
        OutboundError::new(400, "invalid_json", message)
    })?;
    match value {
        Value::Object(fields) => Ok(fields),
        _ => Err(OutboundError::new(
            400,
            "invalid_json",
            "Send a JSON object.",
        )),
    }
}

#[cfg(test)]
mod framing_shutdown_tests {
    use super::*;
    use crate::relay::daemon::lifecycle_probe::within;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn incomplete_http_framing_ends_on_either_stop_without_admitting_a_request() {
        for socket_stop in [false, true] {
            for partial in [
                b"POST /send HTTP/1.1\r\nContent-Length: 4\r\n".as_slice(),
                b"POST /send HTTP/1.1\r\nContent-Length: 4\r\n\r\na".as_slice(),
            ] {
                let (mut stream, mut peer) = CoreStream::pair().await.unwrap();
                peer.write_all(partial).await.unwrap();
                let (core_tx, core_rx) = tokio::sync::watch::channel(false);
                let (socket_tx, socket_rx) = tokio::sync::watch::channel(false);
                let mut framing = Box::pin(read_before_shutdown(&mut stream, core_rx, socket_rx));
                assert!(
                    futures_util::poll!(&mut framing).is_pending(),
                    "actual partial headers/body remain inside framing"
                );
                if socket_stop {
                    socket_tx.send_replace(true);
                } else {
                    core_tx.send_replace(true);
                }
                let result = within(Duration::from_secs(2), &mut framing).await;
                let cancelled_without_request = matches!(result, Ok(Ok(None)));
                drop(framing);
                drop(stream);
                // Client remains open until AFTER server-side closure proof.
                let mut tail = Vec::new();
                let closed = within(Duration::from_secs(2), peer.read_to_end(&mut tail)).await;
                assert!(
                    cancelled_without_request,
                    "stop cancels only pre-admission framing: socket_stop={socket_stop}"
                );
                let peer_closed = match &closed {
                    Ok(Ok(_)) => true,
                    Ok(Err(error)) => error.kind() == std::io::ErrorKind::ConnectionReset,
                    Err(_) => false,
                };
                assert!(peer_closed && tail.is_empty(),
                    "no response/handler result is fabricated for an incomplete request: {closed:?}");
            }
        }
    }

    #[tokio::test]
    async fn complete_http_framing_keeps_its_method_path_and_body() {
        let (mut stream, mut peer) = CoreStream::pair().await.unwrap();
        peer.write_all(b"POST /send HTTP/1.1\r\nContent-Length: 4\r\n\r\ntest")
            .await
            .unwrap();
        let (_core, core_rx) = tokio::sync::watch::channel(false);
        let (_socket, socket_rx) = tokio::sync::watch::channel(false);
        let request = within(
            Duration::from_secs(2),
            read_before_shutdown(&mut stream, core_rx, socket_rx),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/send");
        assert_eq!(request.body, b"test");
    }
}
