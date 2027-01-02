//! relayfile-cloud HTTP client for delegated workspace calls.

use super::*;

/// The most of a relayfile error body read (ureq's own `into_string` cap).
const RELAYFILE_ERROR_BODY: u64 = 10 * 1024 * 1024;

/// relayfile-cloud for one workspace, with a delegated credential. Requests
/// never follow a redirect, so the credential stays with its origin.
pub(super) struct Relayfile {
    pub(super) base_url: String,
    pub(super) token: Secret,
    pub(super) workspace: String,
}

impl Relayfile {
    pub(super) async fn call(
        &self,
        method: &'static str,
        path: String,
        body: Option<Value>,
    ) -> Result<Value, RpcError> {
        let url = format!(
            "{}/v1/workspaces/{}{path}",
            self.base_url,
            segment(&self.workspace)
        );
        let token = self.token.clone();
        tokio::task::spawn_blocking(move || call_blocking(method, &url, &token, body))
            .await
            .unwrap_or_else(|_| Err(failed("relayfile could not be reached.")))
    }

    pub(super) fn inner(value: &Value) -> &Value {
        value.get("data").filter(|d| d.is_object()).unwrap_or(value)
    }

    /// Where Relaycast posts the agent's thread replies so they go back to
    /// the provider, and the secret it signs them with.
    pub(super) async fn writeback_secret(
        &self,
        channel: &str,
    ) -> Result<(String, Secret), RpcError> {
        let value = self
            .call(
                "GET",
                format!(
                    "/integrations/relay/writeback-secret?channel={}",
                    segment(channel)
                ),
                None,
            )
            .await?;
        let inner = Relayfile::inner(&value);
        match (inner["url"].as_str(), inner["secret"].as_str()) {
            (Some(url), Some(secret)) => Ok((url.into(), Secret::new(secret))),
            _ => Err(failed("Unreadable writeback details from relayfile.")),
        }
    }

    pub(super) async fn subscriptions(&self) -> Result<Vec<Value>, RpcError> {
        let value = self.call("GET", "/webhooks".into(), None).await?;
        let rows = match &value {
            Value::Array(rows) => Some(rows),
            Value::Object(_) => value["subscriptions"]
                .as_array()
                .or(value["data"].as_array()),
            _ => None,
        };
        rows.cloned()
            .ok_or_else(|| failed("Unreadable subscription list from relayfile."))
    }

    pub(super) async fn delete_subscription(&self, id: &str) -> Result<(), RpcError> {
        match self
            .call("DELETE", format!("/webhooks/{}", segment(id)), None)
            .await
        {
            Err(error) if error.data.kind == ErrorKind::NotFound => Ok(()),
            other => other.map(drop),
        }
    }
}

fn call_blocking(
    method: &'static str,
    url: &str,
    token: &Secret,
    body: Option<Value>,
) -> Result<Value, RpcError> {
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(Duration::from_secs(30))
        .build();
    let request = agent
        .request(method, url)
        .set("Authorization", &format!("Bearer {}", token.expose()))
        .set(
            "User-Agent",
            &format!("AgentRelayDesktop/{}", crate::version()),
        );
    // Follows no redirect, so the headers stay with the site's origin.
    let request = crate::relay::cf_access::hops::with_headers(
        request,
        crate::relay::cf_access::config(),
        url,
    );
    let response = match body {
        Some(body) => request.send_json(body),
        None => request.call(),
    };
    match response {
        Ok(response) => handle_ok_response(url, response),
        Err(ureq::Error::Status(404, _)) => Err(RpcError::new(
            ErrorKind::NotFound,
            "relayfile has no such resource.",
        )),
        Err(ureq::Error::Status(status, response)) => handle_error_status(url, status, response),
        Err(_) => Err(failed("relayfile could not be reached.")),
    }
}

fn handle_ok_response(url: &str, response: ureq::Response) -> Result<Value, RpcError> {
    // With redirects off, a redirect arrives here. Access's login redirect
    // names what to set and is retryable, so cleanup keeps the remote
    // subscription. Any other redirect is read as an answer, as before.
    if crate::relay::cf_access::is_access_block(
        url,
        response.status(),
        response.header("location"),
        None,
        b"",
    ) {
        crate::relay::cf_access::report_block(url);
        return Err(failed(crate::relay::cf_access::blocked_message(url)));
    }
    let text = response.into_string().unwrap_or_default();
    if text.trim().is_empty() {
        Ok(Value::Null)
    } else {
        serde_json::from_str(&text).map_err(|_| failed("Unreadable response from relayfile."))
    }
}

fn handle_error_status(
    url: &str,
    status: u16,
    response: ureq::Response,
) -> Result<Value, RpcError> {
    let retry_after = response.header("Retry-After").map(str::to_owned);
    let server = response.header("server").map(str::to_owned);
    // `read_to_end` keeps the bytes read before an error, so an Access page
    // whose connection closes early is still recognized.
    let mut bytes = Vec::new();
    let read = std::io::Read::read_to_end(
        &mut std::io::Read::take(response.into_reader(), RELAYFILE_ERROR_BODY + 1),
        &mut bytes,
    );
    // Access's 403 page names what to set, not a relayfile error.
    if crate::relay::cf_access::is_access_block(url, status, None, server.as_deref(), &bytes) {
        crate::relay::cf_access::report_block(url);
        return Err(failed(crate::relay::cf_access::blocked_message(url)));
    }
    // An answer cut off part way, or larger than the cap (one byte past it is
    // read to tell), says nothing definite: retryable, so cleanup keeps what
    // it could not remove.
    if read.is_err() || bytes.len() as u64 > RELAYFILE_ERROR_BODY {
        return Err(failed("relayfile could not be reached."));
    }
    let body = String::from_utf8_lossy(&bytes);
    Err(relayfile_error::relayfile_status_error(
        status,
        retry_after.as_deref(),
        &body,
    ))
}

pub(super) fn row_id(row: &Value) -> Option<String> {
    row["id"]
        .as_str()
        .or(row["subscriptionId"].as_str())
        .map(str::to_string)
}
