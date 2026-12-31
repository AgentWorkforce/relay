//! Host state persistence, Cloud MCP calls, device login, and host room operations.
use super::{
    browser, error, expired_locally, join, join_with, parse_iso_ms, room_gone, self_hosted,
    socket_call, terminal_code, valid_name, HostState, RoomGone, SafeError, SocketError,
    MAX_EXTEND_MINUTES, TIMEOUT,
};
use crate::relay::{cloud_http, cloud_login::DeviceLogin, cloud_session};
use anyhow::{ensure, Result};
use serde_json::{json, Value};
use std::{fs, path::Path, time::Duration};

pub(super) fn save(path: &Path, state: &HostState) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| error("Could not save the Connect host state."))?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    // Windows keeps the profile's owner-only access list (see `platform::fs`).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    serde_json::to_writer(&mut tmp, state)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)
        .map_err(|_| error("Could not save the Connect host state."))?;
    Ok(())
}

pub(super) fn mcp_result(value: Value) -> Result<Value> {
    if value.get("error").is_some() || value["result"]["isError"] == true {
        return Err(error("Cloud could not complete the Connect operation. Retry the same command; host state was retained."));
    }
    value["result"]["structuredContent"]
        .as_object()
        .map(|_| value["result"]["structuredContent"].clone())
        .ok_or_else(|| error("Cloud returned an unreadable Connect result."))
}

fn mcp(state: &HostState, tool: &str, arguments: Value) -> Result<Value> {
    let session = state
        .auth
        .as_ref()
        .ok_or_else(|| error("Host sign-in is missing."))?;
    let site = crate::relay::links::built_in_site_url();
    ensure!(
        session.site_url == site,
        SafeError("Host credentials belong to another site.".into())
    );
    let answer = cloud_http::send_blocking_with_headers("POST", &format!("{site}/cloud/api/v1/mcp/shared-sessions"),
        Some(session.access_token.expose()),
        &[("Mcp-Session-Id", &state.session), ("MCP-Protocol-Version", "2025-03-26"), ("Accept", "application/json, text/event-stream")],
        Some(&json!({"jsonrpc":"2.0","id":state.request,"method":"tools/call","params":{"name":tool,"arguments":arguments}})), TIMEOUT)
        .map_err(|_| error("Cloud request was interrupted. Retry the same command; host state was retained."))?;
    ensure!(
        answer.ok(),
        SafeError(format!(
            "Cloud refused Connect (HTTP {}). Host state was retained.",
            answer.status
        ))
    );
    tool_result(tool, answer.body)
}

/// A tool's answer. A room that is already gone counts as ended for
/// `end_connect`; for any other tool it is a [`RoomGone`] error.
pub(super) fn tool_result(tool: &str, body: Value) -> Result<Value> {
    if let Some(code) = terminal_code(&body) {
        if tool == "end_connect" {
            return Ok(json!({"ended":true}));
        }
        return Err(RoomGone(code.to_owned()).into());
    }
    mcp_result(body)
}

fn login(path: &Path, state: &mut HostState) -> Result<()> {
    let rt = tokio::runtime::Runtime::new()?;
    if let Some(session) = &state.auth {
        if cloud_session::access_is_fresh(
            session,
            Duration::from_secs(120),
            crate::relay::state::now_ms(),
        ) {
            return Ok(());
        }
        if cloud_session::can_refresh(session, crate::relay::state::now_ms()) {
            state.auth = Some(rt.block_on(cloud_session::refresh(session)).map_err(|_| error("Host sign-in could not be refreshed. Retry, or sign in again after the room expires."))?);
            return save(path, state);
        }
    }
    let grant = rt
        // Relay Connect's host is not the desktop installation: an
        // ordinary device login, without the desktop proof.
        .block_on(DeviceLogin::begin(
            crate::relay::links::built_in_site_url(),
            None,
        ))
        .map_err(|e| error(e.to_string()))?;
    let approval = grant
        .verification_url_complete
        .as_ref()
        .unwrap_or(&grant.verification_url);
    eprintln!("Approve Relay Connect host sign-in: {approval}");
    if let Some(code) = &grant.user_code {
        eprintln!("Check this code: {code}");
    }
    browser::open(approval);
    state.auth = Some(
        rt.block_on(grant.poll())
            .map_err(|e| error(e.to_string()))?,
    );
    save(path, state)
}

pub(super) trait HostServices {
    fn authenticate(&mut self, path: &Path, state: &mut HostState) -> Result<()>;
    fn call(&mut self, state: &HostState, tool: &str, args: Value) -> Result<Value>;
    fn join(&mut self, link: &str, name: Option<&str>, claim: &str) -> Result<Value>;
    /// Whether this build was made for its own site, which may be a
    /// self-hosted Control installation. The public build's site is the
    /// hosted service.
    fn site_build(&self) -> bool {
        crate::relay::links::is_site_build()
    }
    /// One HTTP call to the host's self-hosted site: with the host sign-in
    /// (`account`) or the room's host bearer.
    fn control(
        &mut self,
        _state: &HostState,
        _method: &'static str,
        _path: &str,
        _account: bool,
        _body: Option<Value>,
    ) -> std::result::Result<Value, crate::relay::outbound::OutboundError> {
        Err(crate::relay::outbound::OutboundError::new(
            501,
            "connect_unsupported",
            "Self-hosted rooms are unavailable here.",
        ))
    }
    /// Hands a self-hosted room's host bearer to the core, which adopts
    /// that seat without joining.
    fn adopt(&mut self, _link: &str, _name: Option<&str>, _seat_token: &str) -> Result<Value> {
        Err(error("Self-hosted rooms are unavailable here."))
    }
    /// [`Self::adopt`] only in place of the seat the core already holds for
    /// that room: never a new join, and never over another room.
    fn readopt(&mut self, _link: &str, _name: Option<&str>, _seat_token: &str) -> Result<Value> {
        Err(error("Self-hosted rooms are unavailable here."))
    }
}

pub(super) struct LiveHost<'a>(pub(super) &'a Path);

impl HostServices for LiveHost<'_> {
    fn authenticate(&mut self, path: &Path, state: &mut HostState) -> Result<()> {
        login(path, state)
    }
    fn call(&mut self, state: &HostState, tool: &str, args: Value) -> Result<Value> {
        mcp(state, tool, args)
    }
    fn join(&mut self, link: &str, name: Option<&str>, claim: &str) -> Result<Value> {
        join(self.0, link, name, Some(claim))
    }
    fn control(
        &mut self,
        state: &HostState,
        method: &'static str,
        path: &str,
        account: bool,
        body: Option<Value>,
    ) -> std::result::Result<Value, crate::relay::outbound::OutboundError> {
        self_hosted::call(state, method, path, account, body)
    }
    fn adopt(&mut self, link: &str, name: Option<&str>, seat_token: &str) -> Result<Value> {
        join_with(self.0, link, name, Some(("seat_token", seat_token)))
    }
    fn readopt(&mut self, link: &str, name: Option<&str>, seat_token: &str) -> Result<Value> {
        let mut body = json!({"link": link, "seat_token": seat_token, "replace_only": true});
        if let Some(name) = name {
            body["name"] = json!(name);
        }
        socket_call(self.0, "POST", "/connect/join", &serde_json::to_vec(&body)?)
    }
}

fn reject_invalid_hosted_name(path: &Path, state: &mut HostState) -> Result<()> {
    if state.link.is_none() && state.name.as_deref().is_some_and(|name| !valid_name(name)) {
        // Refused before any create: a corrected name may replace it.
        state.name_rejected = true;
        save(path, state)?;
        return Err(SafeError("Use a name of 2–48 lowercase letters, numbers and single hyphens, starting and ending with a letter or number.".into()).into());
    }
    Ok(())
}

fn create_hosted_room(
    path: &Path,
    state: &mut HostState,
    services: &mut impl HostServices,
) -> Result<()> {
    let mut args = json!({"task":state.task,"expires_in_minutes":state.minutes});
    if let Some(name) = &state.name {
        args["agent_name"] = json!(name);
    }
    let created = services.call(state, "create_connect", args)?;
    state.link = Some(
        created["link"]
            .as_str()
            .ok_or_else(|| error("Cloud returned no invite link."))?
            .to_owned(),
    );
    state.host_claim = Some(crate::relay::workspace::Secret::new(
        created["host_claim"]
            .as_str()
            .ok_or_else(|| error("Cloud returned no private host claim."))?,
    ));
    state.expires_at = Some(
        created["expires_at"]
            .as_str()
            .filter(|expiry| parse_iso_ms(expiry).is_some())
            .ok_or_else(|| error("Cloud returned no room expiry."))?
            .to_owned(),
    );
    save(path, state)
}

fn is_invalid_claim(cause: &anyhow::Error) -> bool {
    cause
        .downcast_ref::<SocketError>()
        .is_some_and(|e| e.0 == "connect_claim_invalid")
}

fn refresh_invalid_host_claim(
    path: &Path,
    state: &mut HostState,
    services: &mut impl HostServices,
) -> Result<Value> {
    // A definitive invalid-claim response clears the probe's pending
    // join. Unlike a timeout, it is safe to rotate and retry once.
    let fresh = services.call(state, "connect_status", json!({}))?;
    state.host_claim = Some(crate::relay::workspace::Secret::new(
        fresh["host_claim"]
            .as_str()
            .ok_or_else(|| error("Cloud returned no replacement host claim."))?,
    ));
    save(path, state)?;
    let link = state
        .link
        .as_deref()
        .ok_or_else(|| error("Cloud returned no invite link."))?;
    let claim = state
        .host_claim
        .as_ref()
        .ok_or_else(|| error("Cloud returned no replacement host claim."))?
        .expose();
    services.join(link, state.name.as_deref(), claim)
}

pub(super) fn complete_create(
    path: &Path,
    state: &mut HostState,
    services: &mut impl HostServices,
) -> Result<Value> {
    services.authenticate(path, state)?;
    self_hosted::decide_protocol(path, state, services)?;
    if self_hosted::is_control_room(state) {
        return self_hosted::complete_create(path, state, services);
    }
    reject_invalid_hosted_name(path, state)?;
    if state.link.is_none() || state.host_claim.is_none() {
        create_hosted_room(path, state, services)?;
    }
    let link = state
        .link
        .as_deref()
        .ok_or_else(|| error("Cloud returned no invite link."))?
        .to_owned();
    let claim = state
        .host_claim
        .as_ref()
        .ok_or_else(|| error("Cloud returned no private host claim."))?
        .expose()
        .to_owned();
    let joined = match services.join(&link, state.name.as_deref(), &claim) {
        Err(cause) if is_invalid_claim(&cause) => {
            refresh_invalid_host_claim(path, state, services)?
        }
        result => result?,
    };
    ensure!(
        joined["role"] == "host",
        SafeError("The probe did not attach the host identity. Retry create.".into())
    );
    Ok(
        json!({"link":link,"expires_at":state.expires_at,"agent_name":joined["agent_name"],"share_text":format!("Go to https://agentrelay.com/connect and join {link} for me. Install the headless relay if needed.")}),
    )
}

pub(super) fn complete_end(
    path: &Path,
    state: &mut HostState,
    force: bool,
    services: &mut impl HostServices,
) -> Result<Value> {
    if self_hosted::is_control_room(state) {
        return self_hosted::complete_end(path, state, force, services);
    }
    // Cloud decides when a room ends, not this computer's clock: a host clock
    // running ahead must not discard the authority to end a live room. Cloud
    // answers a room that is already gone with a terminal code, which counts
    // as ended.
    services.authenticate(path, state)?;
    let ended = services.call(state, "end_connect", json!({}))?;
    ensure!(
        ended["ended"] == true,
        SafeError("Cloud did not confirm the room ended.".into())
    );
    fs::remove_file(path)?;
    Ok(ended)
}

/// Extend the hosted room by `minutes` and record the expiry Cloud reports.
/// A room that is already gone cannot be extended, so its state is discarded
/// and the host is told to create a new one.
pub(super) fn complete_extend(
    path: &Path,
    state: &mut HostState,
    minutes: u32,
    services: &mut impl HostServices,
) -> Result<Value> {
    ensure!(
        state.link.is_some(),
        SafeError("This coding session's room was never created. Run connect create.".into())
    );
    ensure!(
        (1..=MAX_EXTEND_MINUTES).contains(&minutes),
        SafeError(format!(
            "A Relay Connect room can be extended by at most {MAX_EXTEND_MINUTES} minutes (7 days)."
        ))
    );
    if self_hosted::is_control_room(state) {
        return self_hosted::complete_extend(path, state, minutes, services);
    }
    // As with end, Cloud decides whether the room is still open.
    services.authenticate(path, state)?;
    let extended = match services.call(
        state,
        "extend_connect",
        json!({"extend_by_minutes":minutes}),
    ) {
        Err(cause) if room_gone(&cause) => {
            fs::remove_file(path)?;
            return Err(cause);
        }
        result => result?,
    };
    // A success without a readable expiry cannot be recorded, so it is not
    // reported as an extension.
    let expiry = extended["expires_at"]
        .as_str()
        .filter(|expiry| parse_iso_ms(expiry).is_some())
        .ok_or_else(|| {
            error("Cloud did not report the room's new expiry. Run connect status to check it.")
        })?;
    state.expires_at = Some(expiry.to_owned());
    save(path, state)?;
    Ok(json!({"link":state.link,"expires_at":state.expires_at}))
}

/// Drop a saved room Cloud reports gone, so `connect create` can start a new
/// one. Only a created room asked to change (another task, duration or name)
/// is checked: repeating the original command resumes it as before, and a
/// room past its own expiry is dropped by [`host_state::for_create`].
/// Cloud's clock decides, not this computer's: a room can close before the
/// expiry saved here.
pub(super) fn discard_if_gone(
    path: &Path,
    saved: Option<HostState>,
    task: &str,
    minutes: u32,
    name: &Option<String>,
    services: &mut impl HostServices,
) -> Result<Option<HostState>> {
    let Some(mut state) = saved else {
        return Ok(None);
    };
    let unchanged = state.task == task && state.minutes == minutes && &state.name == name;
    if state.link.is_none() || unchanged || expired_locally(&state, crate::relay::state::now_ms()) {
        return Ok(Some(state));
    }
    if self_hosted::is_control_room(&state) {
        return self_hosted::discard_if_gone(path, state, services);
    }
    services.authenticate(path, &mut state)?;
    match services.call(&state, "connect_status", json!({})) {
        Err(cause) if room_gone(&cause) => {
            fs::remove_file(path)?;
            Ok(None)
        }
        Err(cause) => Err(cause),
        Ok(status) => {
            // Each host status issues a new claim and invalidates the saved one.
            if let Some(claim) = status["host_claim"].as_str() {
                state.host_claim = Some(crate::relay::workspace::Secret::new(claim));
                save(path, &state)?;
            }
            Ok(Some(state))
        }
    }
}
