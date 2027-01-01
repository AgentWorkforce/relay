//! `connect create`, `end` and `extend` for a room on a self-hosted Control
//! installation (`control-room-v1`).
//!
//! The hosted service creates a room over MCP (`create_connect`) and hands
//! back a host claim the core trades for a Relaycast token. Control instead
//! creates through `POST <site>/cloud/connect` with the host's CLI sign-in
//! and returns the host seat's room bearer at once; the core adopts that
//! bearer through its join route (`seat_token`) without joining again.

use anyhow::Result;
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

use super::{error, parse_iso_ms, random_id, save, HostServices, HostState, RoomGone, SocketError};
use crate::relay::connect::control::{self, ControlRequest, CONTROL_ROOM_PROTOCOL};
use crate::relay::outbound::OutboundError;
use crate::relay::workspace::Secret;

/// The decided protocol of a host whose site is the hosted service.
pub(super) const RELAYCAST: &str = "relaycast";

pub(super) fn is_control_room(state: &HostState) -> bool {
    state.protocol.as_deref() == Some(CONTROL_ROOM_PROTOCOL)
}

/// One call to the host's own site: the create and capability reads with
/// its CLI sign-in, room calls with the room's host bearer at the API origin
/// that created it.
pub(super) fn call(
    state: &HostState,
    method: &'static str,
    path: &str,
    account: bool,
    body: Option<Value>,
) -> std::result::Result<Value, OutboundError> {
    let site = crate::relay::links::built_in_site_url();
    let refused = |message: &str| OutboundError::new(401, "host_sign_in_missing", message);
    let (base, bearer) = if account {
        let session = state
            .auth
            .as_ref()
            .ok_or_else(|| refused("Host sign-in is missing."))?;
        if session.site_url != site {
            return Err(refused("Host credentials belong to another site."));
        }
        (site, session.access_token.expose().to_string())
    } else {
        let token = state
            .room_token
            .as_ref()
            .ok_or_else(|| refused("This room's host credential is missing."))?;
        (
            state.api_origin.as_deref().unwrap_or(site),
            token.expose().to_string(),
        )
    };
    control::send_control(ControlRequest {
        method,
        url: format!("{}{path}", base.trim_end_matches('/')),
        bearer: Some(Secret::new(bearer)),
        body,
        timeout: super::TIMEOUT,
    })
}

/// Decides, once and before anything is created, which room contract the
/// host's site speaks, and saves it so a retry takes the same path.
///
/// Why a capability read: Control's MCP surface also registers a
/// `create_connect` tool, but it makes a room bound to the MCP connection
/// with no bearer this command could hand to the core, so calling it first
/// and judging the answer's shape would leave a stray room behind on every
/// self-hosted create. Control instead says what it serves: an installation
/// with `capabilities.connect` true at `GET /cloud/api/v1/capabilities`
/// "serves the control-room-v1 room protocol" (Control's OpenAPI). Any other
/// answer from the site keeps the hosted MCP path; an unreachable site or a
/// server error decides nothing, so a retry asks again rather than guessing.
/// A room already created by an older CLI was always hosted, and the public
/// build's site is the hosted service, so neither asks.
pub(super) fn decide_protocol(
    path: &Path,
    state: &mut HostState,
    services: &mut impl HostServices,
) -> Result<()> {
    if state.protocol.is_some() {
        return Ok(());
    }
    if state.link.is_some() || !services.site_build() {
        state.protocol = Some(RELAYCAST.into());
        return save(path, state);
    }
    match services.control(state, "GET", "/cloud/api/v1/capabilities", true, None) {
        Ok(answer) if answer["capabilities"]["connect"] == true => {
            state.protocol = Some(CONTROL_ROOM_PROTOCOL.into());
        }
        Ok(_) => state.protocol = Some(RELAYCAST.into()),
        // A busy or unreachable site says nothing about which rooms it
        // serves: retry later.
        Err(failure) if failure.status >= 500 || failure.status == 429 => {
            return Err(error(format!(
                "{}: Could not check which Relay Connect rooms this site serves. Retry the same command; nothing was created.",
                failure.code
            )))
        }
        // The site refused this sign-in. Retrying with it cannot help, so it
        // is dropped: the next connect create signs in again, once.
        Err(failure) if matches!(failure.status, 401 | 403) => {
            state.auth = None;
            save(path, state)?;
            return Err(error(format!(
                "{}: This site refused the host sign-in. Run the same connect create again to sign in again; nothing was created.",
                failure.code
            )));
        }
        // No capability route (404, 405, …): a Cloud with the hosted contract.
        Err(_) => state.protocol = Some(RELAYCAST.into()),
    }
    save(path, state)
}

/// Creates the room (or recovers it with the saved key) and records its
/// link, expiry and host bearer.
fn create_room(path: &Path, state: &mut HostState, services: &mut impl HostServices) -> Result<()> {
    if let Some(name) = state
        .name
        .as_deref()
        .filter(|name| !crate::relay::connect::control::valid_agent_name(name))
    {
        let message = format!(
            "\"{name}\" cannot be a Relay Connect name on this site: use 2 to 48 lowercase letters, digits or hyphens, starting and ending with a letter or digit. Choose another --name; nothing was created."
        );
        if state.create_key.is_none() {
            state.name_rejected = true;
            save(path, state)?;
        }
        return Err(error(message));
    }
    if state.create_key.is_none() {
        // 48 hex characters: base64url, private, at least 32 as Control
        // requires. Saved before the request, so a lost answer is recovered
        // by repeating the same key instead of creating a second room.
        state.create_key = Some(Secret::new(random_id()?));
        save(path, state)?;
    }
    let mut body = json!({
        "task": state.task,
        "expires_in_minutes": state.minutes,
        "idempotency_key": state.create_key.as_ref().map(Secret::expose),
    });
    if let Some(name) = &state.name {
        body["agent_name"] = json!(name);
    }
    let created = services
        .control(state, "POST", "/cloud/connect", true, Some(body))
        .map_err(|failure| room_error(failure, "create"))?;
    let link = created["link"]
        .as_str()
        .filter(|link| {
            crate::relay::connect::connect_id(link.rsplit('/').next().unwrap_or("")).is_some()
        })
        .ok_or_else(|| error("The site returned no invite link."))?;
    let token = created["token"]
        .as_str()
        .filter(|token| !token.is_empty())
        .ok_or_else(|| error("The site returned no host credential for this room."))?;
    let expires_at = created["expires_at"]
        .as_str()
        .filter(|expiry| parse_iso_ms(expiry).is_some())
        .ok_or_else(|| error("The site returned no room expiry."))?;
    // A new bearer in place of a saved one is a rotation: the core's seat
    // still holds the one it replaced, so the handover it is owed is saved
    // in the same write as the bearer (cleared once handed over).
    if state
        .room_token
        .as_ref()
        .is_some_and(|saved| saved.expose() != token)
    {
        state.adopt_pending = true;
    }
    state.link = Some(link.to_owned());
    state.room_token = Some(Secret::new(token));
    state.expires_at = Some(expires_at.to_owned());
    state.api_origin = Some(crate::relay::links::built_in_site_url().to_owned());
    state.share_text = created["share_text"].as_str().map(str::to_owned);
    save(path, state)
}

/// The room id of the saved link. The core is handed the bare id, which it
/// reads as this build's own site: the link itself names the dashboard
/// origin, which can differ from the API origin this build signs in to.
fn room_id(state: &HostState) -> Result<String> {
    state
        .link
        .as_deref()
        .and_then(|link| link.rsplit('/').next())
        .and_then(crate::relay::connect::connect_id)
        .ok_or_else(|| error("This coding session's room was never created. Run connect create."))
}

fn refused_seat(cause: &anyhow::Error) -> bool {
    cause
        .downcast_ref::<SocketError>()
        .is_some_and(|failure| failure.0 == "connect_unauthorized")
}

pub(super) fn complete_create(
    path: &Path,
    state: &mut HostState,
    services: &mut impl HostServices,
) -> Result<Value> {
    if state.link.is_none() || state.room_token.is_none() {
        create_room(path, state, services)?;
    }
    let id = room_id(state)?;
    let adopt_result = {
        let token = state
            .room_token
            .as_ref()
            .ok_or_else(|| error("The site returned no host credential for this room."))?
            .expose();
        services.adopt(&id, state.name.as_deref(), token)
    };
    let joined = match adopt_result {
        // The saved bearer was rotated, by a create retry from another
        // attempt: the same key rotates it again and returns the new one.
        Err(cause) if refused_seat(&cause) => {
            create_room(path, state, services)?;
            let token = state
                .room_token
                .as_ref()
                .ok_or_else(|| error("The site returned no host credential for this room."))?
                .expose();
            services.adopt(&id, state.name.as_deref(), token)?
        }
        result => result?,
    };
    if state.adopt_pending {
        // The core now holds the current bearer.
        state.adopt_pending = false;
        save(path, state)?;
    }
    anyhow::ensure!(
        joined["role"] == "host",
        super::SafeError("The probe did not attach the host identity. Retry create.".into())
    );
    let web_link = state.link.clone().unwrap_or_default();
    let link = joinable_link(&web_link, &id);
    let share_text = match &state.share_text {
        Some(text) => text.replace(&web_link, &link),
        None => format!("Join {link} for me with agent-relay connect join. No account is needed."),
    };
    let mut output = json!({
        "link": link,
        "expires_at": state.expires_at,
        "agent_name": joined["agent_name"],
        "share_text": share_text,
    });
    if link != web_link {
        output["web_link"] = json!(web_link);
    }
    Ok(output)
}

/// The link a guest's `connect join` on this build accepts. Control's link
/// names its dashboard, and a split installation serves that on another
/// origin than the API this build was made for; `connect join` opens only
/// this build's own site (or the public one), never a pasted origin, so such
/// a link is handed out on this build's site instead, where the room's
/// invitation is served.
fn joinable_link(web_link: &str, id: &str) -> String {
    if crate::relay::connect::connect_site(web_link).is_some() {
        return web_link.to_owned();
    }
    format!(
        "{}/connect/{id}",
        crate::relay::links::built_in_site_url().trim_end_matches('/')
    )
}

/// A failed room call as the command's error. A room that is over is
/// [`RoomGone`]; anything else keeps the host state for a retry.
fn room_error(failure: OutboundError, operation: &str) -> anyhow::Error {
    if control::terminal(&failure) {
        return RoomGone(failure.code).into();
    }
    error(format!(
        "{}: {} The {operation} did not complete; host state was retained, so retry the same command.",
        failure.code, failure.message
    ))
}

/// One room call with the host bearer; a bearer another create attempt
/// rotated is recovered once with the saved key and the call repeated.
fn with_host_seat(
    path: &Path,
    state: &mut HostState,
    services: &mut impl HostServices,
    method: &'static str,
    path_suffix: &str,
    body: Option<Value>,
) -> std::result::Result<Value, OutboundError> {
    // A handover an earlier command could not finish is retried first.
    if path_suffix != "end" {
        let _ = settle_adoption(path, state, services);
    }
    if room_id(state).is_err() && state.create_key.is_some() {
        // A create whose answer was lost may still have made the room: only
        // its saved key knows. Replay that create (it returns the same room)
        // before acting on it, and never take the missing link as proof the
        // room is gone, which would drop the only key that can recover it.
        // The replay uses the host sign-in, which may have lapsed since.
        services
            .authenticate(path, state)
            .and_then(|()| create_room(path, state, services))
            .map_err(|cause| {
            OutboundError::new(
                503,
                "connect_create_unconfirmed",
                format!(
                    "An earlier connect create may have made a room, but the site could not confirm it ({cause}). Host state was retained; retry the same command."
                ),
            )
        })?;
    }
    let route = format!(
        "/cloud/connect/{}/{path_suffix}",
        room_id(state).map_err(|_| {
            OutboundError::new(404, "connect_not_found", "This room was never created.")
        })?
    );
    match services.control(state, method, &route, false, body.clone()) {
        Err(failure) if failure.code == "connect_unauthorized" && state.create_key.is_some() => {
            services
                .authenticate(path, state)
                .map_err(|_| failure.clone())?;
            // The rotated bearer is saved with the handover it owes the
            // core's seat ([`create_room`]). Ending the room needs no
            // handover unless the end does not complete ([`complete_end`]
            // settles it then); any other call hands it over now, and a
            // failure stays saved as work to retry.
            create_room(path, state, services).map_err(|_| failure)?;
            if path_suffix != "end" {
                let _ = settle_adoption(path, state, services);
            }
            services.control(state, method, &route, false, body)
        }
        result => result,
    }
}

/// Hands a rotated host bearer to the core's seat for this room, if one is
/// still owed ([`HostState::adopt_pending`]). Only the seat the core holds
/// for this room is refreshed: a session that left it or joined another
/// room is left alone, and nothing is owed any more.
fn settle_adoption(
    path: &Path,
    state: &mut HostState,
    services: &mut impl HostServices,
) -> Result<()> {
    if !state.adopt_pending {
        return Ok(());
    }
    let (Ok(id), Some(token)) = (room_id(state), state.room_token.clone()) else {
        return Ok(());
    };
    match services.readopt(&id, state.name.as_deref(), token.expose()) {
        Ok(_) => {}
        Err(cause)
            if cause
                .downcast_ref::<SocketError>()
                .is_some_and(|failure| failure.0 == "connect_not_held") => {}
        Err(cause) => return Err(cause),
    }
    state.adopt_pending = false;
    save(path, state)
}

pub(super) fn complete_end(
    path: &Path,
    state: &mut HostState,
    force: bool,
    services: &mut impl HostServices,
) -> Result<Value> {
    // As for a hosted room, Control's clock decides whether the room is
    // still open, and a room already over counts as ended. A room that stays
    // open hands a rotated bearer to the core's seat; if that fails too, the
    // end's own error is the answer and the handover stays owed.
    match with_host_seat(
        path,
        state,
        services,
        "POST",
        "end",
        Some(json!({"force": force})),
    ) {
        Ok(answer) => anyhow::ensure!(
            answer["ended"] == true,
            super::SafeError("The site did not confirm the room ended.".into())
        ),
        Err(failure) if control::terminal(&failure) => {}
        Err(failure) if failure.code == "connect_unread" => {
            let _ = settle_adoption(path, state, services);
            let message = format!(
                "connect_unread: {} Run connect end --force to end it anyway; host state was retained.",
                failure.message
            );
            return Err(error(message));
        }
        Err(failure) => {
            let _ = settle_adoption(path, state, services);
            return Err(room_error(failure, "end"));
        }
    }
    fs::remove_file(path)?;
    Ok(json!({"ended": true}))
}

pub(super) fn complete_extend(
    path: &Path,
    state: &mut HostState,
    minutes: u32,
    services: &mut impl HostServices,
) -> Result<Value> {
    let extended = match with_host_seat(
        path,
        state,
        services,
        "POST",
        "extend",
        Some(json!({"extend_by_minutes": minutes})),
    ) {
        Ok(extended) => extended,
        Err(failure) if control::terminal(&failure) => {
            fs::remove_file(path)?;
            return Err(RoomGone(failure.code).into());
        }
        Err(failure) => return Err(room_error(failure, "extension")),
    };
    let expiry = extended["expires_at"]
        .as_str()
        .filter(|expiry| parse_iso_ms(expiry).is_some())
        .ok_or_else(|| {
            error("The site did not report the room's new expiry. Run connect status to check it.")
        })?;
    state.expires_at = Some(expiry.to_owned());
    save(path, state)?;
    let warning = state.adopt_pending.then_some(
        "This session still holds the room's previous host credential, so messages to it may not arrive. Run connect extend or connect end again to hand it the new one.",
    );
    let link = match (&state.link, room_id(state)) {
        (Some(web_link), Ok(id)) => Some(joinable_link(web_link, &id)),
        (link, _) => link.clone(),
    };
    let mut output = json!({"link": link, "expires_at": state.expires_at});
    if let Some(warning) = warning {
        output["warning"] = json!(warning);
    }
    Ok(output)
}

/// [`super::discard_if_gone`] for a self-hosted room: its status, read with
/// the host bearer, says whether it is over.
pub(super) fn discard_if_gone(
    path: &Path,
    state: HostState,
    services: &mut impl HostServices,
) -> Result<Option<HostState>> {
    let mut state = state;
    match with_host_seat(path, &mut state, services, "GET", "status", None) {
        Err(failure) if control::terminal(&failure) => {
            fs::remove_file(path)?;
            Ok(None)
        }
        Err(failure) => Err(room_error(failure, "status check")),
        Ok(_) => Ok(Some(state)),
    }
}

#[cfg(test)]
mod tests {
    use super::super::{complete_create, complete_end, complete_extend, host_state};
    use super::*;
    use std::collections::VecDeque;

    const ROOM: &str = "4b1e9c6a-5f0d-4c1e-9a7b-2d3c4e5f6a7b";

    /// A self-hosted site: each control call answers from `answers` by
    /// route, or from the defaults below.
    #[derive(Default)]
    struct FakeSite {
        site_build: bool,
        capabilities: Option<std::result::Result<Value, OutboundError>>,
        /// Queued answers per route, taken before the defaults.
        queued: Vec<(String, VecDeque<std::result::Result<Value, OutboundError>>)>,
        /// (method, route, account, body) of every control call.
        calls: Vec<(String, String, bool, Option<Value>)>,
        mcp_calls: usize,
        adopted: Vec<String>,
        adopt_refusals: usize,
        tokens_issued: usize,
        /// Bearers handed to the core in place of its seat's.
        readopted: Vec<String>,
        /// Refusals the next handovers answer with, in order.
        readopt_errors: VecDeque<&'static str>,
        /// Host sign-ins refreshed, and whether the next one fails.
        sign_ins: usize,
        sign_in_fails: bool,
    }

    impl FakeSite {
        fn self_hosted() -> FakeSite {
            FakeSite {
                site_build: true,
                capabilities: Some(Ok(json!({"capabilities": {"connect": true}}))),
                ..FakeSite::default()
            }
        }
        fn queue(&mut self, route: &str, answer: std::result::Result<Value, OutboundError>) {
            match self.queued.iter_mut().find(|(known, _)| known == route) {
                Some((_, answers)) => answers.push_back(answer),
                None => self.queued.push((route.into(), VecDeque::from([answer]))),
            }
        }
        fn routes(&self) -> Vec<String> {
            self.calls.iter().map(|call| call.1.clone()).collect()
        }
    }

    impl HostServices for FakeSite {
        fn authenticate(&mut self, _: &Path, _: &mut HostState) -> Result<()> {
            self.sign_ins += 1;
            if std::mem::take(&mut self.sign_in_fails) {
                return Err(error("sign-in expired"));
            }
            Ok(())
        }
        fn call(&mut self, _: &HostState, _: &str, _: Value) -> Result<Value> {
            self.mcp_calls += 1;
            Ok(json!({}))
        }
        fn join(&mut self, _: &str, _: Option<&str>, _: &str) -> Result<Value> {
            panic!("a self-hosted room never uses a host claim")
        }
        fn site_build(&self) -> bool {
            self.site_build
        }
        fn control(
            &mut self,
            state: &HostState,
            method: &'static str,
            path: &str,
            account: bool,
            body: Option<Value>,
        ) -> std::result::Result<Value, OutboundError> {
            self.calls
                .push((method.into(), path.into(), account, body.clone()));
            if let Some((_, answers)) = self.queued.iter_mut().find(|(route, _)| route == path) {
                if let Some(answer) = answers.pop_front() {
                    return answer;
                }
            }
            if path == "/cloud/api/v1/capabilities" {
                return self.capabilities.clone().unwrap();
            }
            if path == "/cloud/connect" {
                assert!(account, "create uses the host sign-in");
                self.tokens_issued += 1;
                return Ok(json!({
                    "connect_id": ROOM,
                    "link": format!("https://dash.relay.example/connect/{ROOM}"),
                    "share_text": format!("This chat is saved by default. Join https://dash.relay.example/connect/{ROOM} to collaborate."),
                    "token": format!("rc_seat_{}", self.tokens_issued),
                    "task": state.task, "expires_at": "2099-01-01T00:00:00.000Z",
                    "role": "host", "saved_by_default": true,
                    "replay": self.tokens_issued > 1, "poll_required": true,
                }));
            }
            assert!(!account, "room calls use the room bearer");
            if path.ends_with("/end") {
                return Ok(json!({"connect_id": ROOM, "ended": true}));
            }
            if path.ends_with("/extend") {
                return Ok(json!({"connect_id": ROOM, "expires_at": "2099-01-02T00:00:00.000Z"}));
            }
            Ok(json!({"connect_id": ROOM, "state": "active", "role": "host"}))
        }
        fn adopt(&mut self, link: &str, _: Option<&str>, seat_token: &str) -> Result<Value> {
            assert_eq!(link, ROOM, "the core is handed the bare room id");
            self.adopted.push(seat_token.into());
            if self.adopt_refusals > 0 {
                self.adopt_refusals -= 1;
                return Err(SocketError("connect_unauthorized".into(), false, None).into());
            }
            Ok(json!({"role": "host", "agent_name": "host"}))
        }
        fn readopt(&mut self, link: &str, _: Option<&str>, seat_token: &str) -> Result<Value> {
            assert_eq!(link, ROOM, "only this room's seat is refreshed");
            self.readopted.push(seat_token.into());
            if let Some(code) = self.readopt_errors.pop_front() {
                return Err(SocketError(code.into(), false, None).into());
            }
            Ok(json!({"role": "host", "agent_name": "host"}))
        }
    }

    fn fresh() -> HostState {
        host_state::for_create(None, "Review".into(), 60, Some("host".into())).unwrap()
    }

    fn reload(path: &Path) -> HostState {
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    #[test]
    fn a_self_hosted_create_adopts_the_host_bearer_without_mcp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.json");
        let mut site = FakeSite::self_hosted();
        let output = complete_create(&path, &mut fresh(), &mut site).unwrap();
        assert_eq!(
            site.mcp_calls, 0,
            "Control's MCP create would leave a stray room"
        );
        assert_eq!(
            site.routes(),
            ["/cloud/api/v1/capabilities", "/cloud/connect"]
        );
        let body = site.calls[1].3.clone().unwrap();
        assert_eq!(body["task"], "Review");
        assert_eq!(body["expires_in_minutes"], 60);
        assert_eq!(body["agent_name"], "host");
        let key = body["idempotency_key"].as_str().unwrap();
        assert!(
            key.len() >= 32
                && key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );
        assert_eq!(site.adopted, ["rc_seat_1"]);
        // The dashboard origin is not one `connect join` opens: the shared
        // link is this build's own, where the invitation is served, and the
        // dashboard link stays available for a browser.
        let joinable = format!(
            "{}/connect/{ROOM}",
            crate::relay::links::built_in_site_url().trim_end_matches('/')
        );
        assert_eq!(output["link"], joinable);
        assert_eq!(
            output["web_link"],
            format!("https://dash.relay.example/connect/{ROOM}")
        );
        let share_text = output["share_text"].as_str().unwrap();
        assert!(share_text.contains("saved by default"));
        assert!(share_text.contains(&joinable) && !share_text.contains("dash.relay.example"));
        assert!(crate::relay::connect::connect_id(&joinable).is_some());
        let printed = output.to_string();
        assert!(!printed.contains("rc_seat_") && !printed.contains(key));
        let saved = reload(&path);
        assert_eq!(saved.protocol.as_deref(), Some(CONTROL_ROOM_PROTOCOL));
        assert_eq!(saved.room_token.unwrap().expose(), "rc_seat_1");
        #[cfg(unix)]
        super::super::private_file(&path).unwrap();
    }

    #[test]
    fn an_interrupted_create_is_recovered_with_the_same_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.json");
        let mut site = FakeSite::self_hosted();
        site.queue(
            "/cloud/connect",
            Err(OutboundError::new(504, "connect_timeout", "timed out")),
        );
        let mut state = fresh();
        assert!(complete_create(&path, &mut state, &mut site).is_err());
        // The key was saved before the lost request.
        let retried = reload(&path);
        let first_key = retried.create_key.as_ref().unwrap().expose().to_owned();
        complete_create(&path, &mut reload(&path), &mut site).unwrap();
        let keys: Vec<_> = site
            .calls
            .iter()
            .filter(|call| call.1 == "/cloud/connect")
            .map(|call| call.3.as_ref().unwrap()["idempotency_key"].clone())
            .collect();
        assert_eq!(keys, [json!(first_key), json!(first_key)]);
        // The capability check is not repeated: the path is decided.
        assert_eq!(
            site.routes()
                .iter()
                .filter(|r| r.ends_with("capabilities"))
                .count(),
            1
        );
    }

    #[test]
    fn ending_after_a_lost_create_recovers_the_room_before_ending_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.json");
        let mut site = FakeSite::self_hosted();
        site.queue(
            "/cloud/connect",
            Err(OutboundError::new(504, "connect_timeout", "timed out")),
        );
        assert!(complete_create(&path, &mut fresh(), &mut site).is_err());
        let key = reload(&path).create_key.unwrap().expose().to_owned();
        // The site still cannot confirm it: nothing is reported ended and
        // the key that can recover the room is kept.
        site.queue(
            "/cloud/connect",
            Err(OutboundError::new(503, "connect_unreachable", "down")),
        );
        let refused = complete_end(&path, &mut reload(&path), false, &mut site)
            .unwrap_err()
            .to_string();
        assert!(refused.contains("connect_create_unconfirmed"), "{refused}");
        assert_eq!(reload(&path).create_key.unwrap().expose(), key);
        // Once it answers, the same key recovers the room, which is ended.
        let ended = complete_end(&path, &mut reload(&path), false, &mut site).unwrap();
        assert_eq!(ended, json!({"ended": true}));
        let creates: Vec<_> = site
            .calls
            .iter()
            .filter(|call| call.1 == "/cloud/connect")
            .map(|call| call.3.as_ref().unwrap()["idempotency_key"].clone())
            .collect();
        assert_eq!(creates, [json!(key), json!(key), json!(key)]);
        assert_eq!(
            site.routes().last().unwrap(),
            &format!("/cloud/connect/{ROOM}/end")
        );
        assert!(!path.exists());
    }

    #[test]
    fn a_self_hosted_create_takes_a_name_only_control_accepts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.json");
        let mut site = FakeSite::self_hosted();
        let mut state = fresh();
        state.name = Some("qa--review".into());
        complete_create(&path, &mut state, &mut site).unwrap();
        let create = site
            .calls
            .iter()
            .find(|call| call.1 == "/cloud/connect")
            .unwrap();
        assert_eq!(create.3.as_ref().unwrap()["agent_name"], "qa--review");
    }

    fn unauthorized() -> std::result::Result<Value, OutboundError> {
        Err(OutboundError::new(403, "connect_unauthorized", "rotated"))
    }

    #[test]
    fn an_unfinished_end_hands_the_core_the_recovered_bearer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.json");
        let mut site = FakeSite::self_hosted();
        complete_create(&path, &mut fresh(), &mut site).unwrap();
        let end = format!("/cloud/connect/{ROOM}/end");
        site.queue(&end, unauthorized());
        site.queue(
            &end,
            Err(OutboundError::new(409, "connect_unread", "2 unread")),
        );
        assert!(complete_end(&path, &mut reload(&path), false, &mut site).is_err());
        assert_eq!(site.readopted, ["rc_seat_2"]);
        assert!(!reload(&path).adopt_pending);
        // A confirmed end after a rotation hands nothing over: the room is over.
        site.queue(&end, unauthorized());
        complete_end(&path, &mut reload(&path), true, &mut site).unwrap();
        assert_eq!(site.readopted, ["rc_seat_2"]);
    }

    #[test]
    fn a_rotated_bearer_is_saved_with_the_handover_it_owes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.json");
        let mut site = FakeSite::self_hosted();
        complete_create(&path, &mut fresh(), &mut site).unwrap();
        assert!(!reload(&path).adopt_pending);
        // The rotation's one save holds both: a command that stops right
        // after it (a later save failing, a crash) still owes the handover.
        create_room(&path, &mut reload(&path), &mut site).unwrap();
        let saved = reload(&path);
        assert_eq!(saved.room_token.unwrap().expose(), "rc_seat_2");
        assert!(saved.adopt_pending);
        // The next command hands it over and clears it.
        complete_extend(&path, &mut reload(&path), 30, &mut site).unwrap();
        assert_eq!(site.readopted, ["rc_seat_2"]);
        assert!(!reload(&path).adopt_pending);
    }

    #[test]
    fn a_failed_handover_is_kept_and_retried_by_the_next_command() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.json");
        let mut site = FakeSite::self_hosted();
        complete_create(&path, &mut fresh(), &mut site).unwrap();
        let extend = format!("/cloud/connect/{ROOM}/extend");
        site.queue(&extend, unauthorized());
        site.readopt_errors.push_back("connect_unreachable");
        let extended = complete_extend(&path, &mut reload(&path), 30, &mut site).unwrap();
        assert!(extended["warning"]
            .as_str()
            .unwrap()
            .contains("previous host credential"));
        assert!(reload(&path).adopt_pending, "the handover is still owed");
        // The next command retries it first, and it lands.
        let extended = complete_extend(&path, &mut reload(&path), 30, &mut site).unwrap();
        assert!(extended.get("warning").is_none());
        assert_eq!(site.readopted, ["rc_seat_2", "rc_seat_2"]);
        assert!(!reload(&path).adopt_pending);
        // A session that no longer holds the room is left alone.
        site.queue(&extend, unauthorized());
        site.readopt_errors.push_back("connect_not_held");
        complete_extend(&path, &mut reload(&path), 30, &mut site).unwrap();
        assert!(!reload(&path).adopt_pending);
    }

    #[test]
    fn a_name_the_site_refused_can_be_corrected_without_ending() {
        for site_build in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("host.json");
            let mut site = FakeSite::self_hosted();
            site.site_build = site_build;
            let rejected = if site_build { "Host_1" } else { "qa--review" };
            let mut state =
                host_state::for_create(None, "Review".into(), 60, Some(rejected.into())).unwrap();
            save(&path, &state).unwrap();
            assert!(complete_create(&path, &mut state, &mut site).is_err());
            assert_eq!(site.mcp_calls, 0);
            // Without a name at all, too.
            assert!(
                host_state::for_create(Some(reload(&path)), "Review".into(), 60, None)
                    .unwrap()
                    .name
                    .is_none()
            );
            let mut corrected = host_state::for_create(
                Some(reload(&path)),
                "Review".into(),
                60,
                Some("qa-review".into()),
            )
            .unwrap();
            assert_eq!(corrected.name.as_deref(), Some("qa-review"));
            assert!(!corrected.name_rejected);
            if site_build {
                complete_create(&path, &mut corrected, &mut site).unwrap();
            }
        }
    }

    #[test]
    fn a_lost_create_is_recovered_with_a_fresh_host_sign_in() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.json");
        let mut site = FakeSite::self_hosted();
        site.queue(
            "/cloud/connect",
            Err(OutboundError::new(504, "connect_timeout", "timed out")),
        );
        assert!(complete_create(&path, &mut fresh(), &mut site).is_err());
        let key = reload(&path).create_key.unwrap().expose().to_owned();
        let creates = |site: &FakeSite| {
            site.routes()
                .iter()
                .filter(|r| *r == "/cloud/connect")
                .count()
        };
        // The sign-in cannot be refreshed: no replay, and the key is kept.
        site.sign_in_fails = true;
        let refused = complete_end(&path, &mut reload(&path), false, &mut site)
            .unwrap_err()
            .to_string();
        assert!(refused.contains("connect_create_unconfirmed"), "{refused}");
        assert_eq!(creates(&site), 1);
        assert_eq!(reload(&path).create_key.unwrap().expose(), key);
        // Refreshed, the replay recovers the room, which is then ended.
        let before = site.sign_ins;
        complete_end(&path, &mut reload(&path), false, &mut site).unwrap();
        assert_eq!(site.sign_ins, before + 1);
        assert_eq!(creates(&site), 2);
        assert!(!path.exists());
    }

    #[test]
    fn a_name_control_would_refuse_fails_before_any_room_is_made() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.json");
        let mut site = FakeSite::self_hosted();
        let mut state = fresh();
        state.name = Some("Host_1".into());
        let message = complete_create(&path, &mut state, &mut site)
            .unwrap_err()
            .to_string();
        assert!(message.contains("Choose another --name"), "{message}");
        assert!(!site.routes().iter().any(|route| route == "/cloud/connect"));
        assert!(state.create_key.is_none(), "nothing to recover");
    }

    #[test]
    fn a_rotated_host_bearer_is_recovered_once_with_the_saved_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.json");
        let mut site = FakeSite::self_hosted();
        site.adopt_refusals = 1;
        complete_create(&path, &mut fresh(), &mut site).unwrap();
        assert_eq!(site.adopted, ["rc_seat_1", "rc_seat_2"]);
        assert_eq!(reload(&path).room_token.unwrap().expose(), "rc_seat_2");
    }

    #[test]
    fn a_hosted_site_or_the_public_build_keeps_the_mcp_create() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.json");
        // A site build whose site serves no control-room-v1.
        let mut site = FakeSite::self_hosted();
        site.capabilities = Some(Err(OutboundError::new(404, "not_found", "no")));
        let mut state = fresh();
        decide_protocol(&path, &mut state, &mut site).unwrap();
        assert_eq!(state.protocol.as_deref(), Some(RELAYCAST));
        // The public build never asks.
        let mut public = FakeSite::default();
        let mut state = fresh();
        decide_protocol(&path, &mut state, &mut public).unwrap();
        assert_eq!(state.protocol.as_deref(), Some(RELAYCAST));
        assert!(public.calls.is_empty());
        // An unreachable or busy site decides nothing.
        for failure in [
            OutboundError::new(503, "connect_unreachable", "down"),
            OutboundError::new(429, "connect_rate_limited", "busy"),
        ] {
            let mut down = FakeSite::self_hosted();
            down.capabilities = Some(Err(failure));
            let mut state = fresh();
            let refused = decide_protocol(&path, &mut state, &mut down).unwrap_err();
            assert!(refused.to_string().contains("Retry the same command"));
            assert!(state.protocol.is_none());
        }
        // A refused sign-in decides nothing and is dropped, so the next
        // create signs in again instead of repeating the refusal.
        let mut refused = FakeSite::self_hosted();
        refused.capabilities = Some(Err(OutboundError::new(401, "unauthorized", "expired")));
        let mut state = fresh();
        state.auth = Some(
            serde_json::from_value(
                json!({"siteURL": "https://relay.example", "accessToken": "at_old"}),
            )
            .unwrap(),
        );
        let message = decide_protocol(&path, &mut state, &mut refused)
            .unwrap_err()
            .to_string();
        assert!(message.contains("sign in again"), "{message}");
        assert!(state.protocol.is_none() && state.auth.is_none());
        // A Cloud without the capability route keeps the hosted MCP create.
        let mut hosted = FakeSite::self_hosted();
        hosted.capabilities = Some(Err(OutboundError::new(405, "method_not_allowed", "no")));
        let mut state = fresh();
        decide_protocol(&path, &mut state, &mut hosted).unwrap();
        assert_eq!(state.protocol.as_deref(), Some(RELAYCAST));
    }

    #[test]
    fn end_asks_for_force_while_messages_are_unread_and_treats_gone_as_ended() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.json");
        let mut site = FakeSite::self_hosted();
        let mut state = fresh();
        complete_create(&path, &mut state, &mut site).unwrap();
        let end = format!("/cloud/connect/{ROOM}/end");
        site.queue(
            &end,
            Err(control::control_error(
                409,
                &json!({"error": "connect_unread", "count": 2}),
            )),
        );
        let refused = complete_end(&path, &mut state, false, &mut site).unwrap_err();
        assert!(refused.to_string().contains("--force"), "{refused}");
        assert!(path.exists(), "the host keeps its authority");
        assert_eq!(
            complete_end(&path, &mut state, true, &mut site).unwrap()["ended"],
            true
        );
        assert_eq!(site.calls.last().unwrap().3, Some(json!({"force": true})));
        assert!(!path.exists());

        let path = dir.path().join("gone.json");
        let mut state = fresh();
        complete_create(&path, &mut state, &mut site).unwrap();
        site.queue(
            &end,
            Err(control::control_error(
                410,
                &json!({"error": "connect_expired"}),
            )),
        );
        assert_eq!(
            complete_end(&path, &mut state, false, &mut site).unwrap()["ended"],
            true
        );
        assert!(!path.exists());
    }

    #[test]
    fn extend_records_control_s_expiry_and_a_gone_room_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.json");
        let mut site = FakeSite::self_hosted();
        let mut state = fresh();
        complete_create(&path, &mut state, &mut site).unwrap();
        let output = complete_extend(&path, &mut state, 30, &mut site).unwrap();
        assert_eq!(output["expires_at"], "2099-01-02T00:00:00.000Z");
        assert_eq!(
            site.calls.last().unwrap().3,
            Some(json!({"extend_by_minutes": 30}))
        );
        site.queue(
            &format!("/cloud/connect/{ROOM}/extend"),
            Err(control::control_error(
                410,
                &json!({"error": "connect_ended"}),
            )),
        );
        let gone = complete_extend(&path, &mut state, 30, &mut site).unwrap_err();
        assert!(gone.to_string().contains("connect create"));
        assert!(!path.exists());
    }

    #[test]
    fn a_hosted_state_from_an_older_cli_still_reads_as_hosted() {
        let old = json!({"session": "s", "request": "r", "auth": null, "task": "t",
            "minutes": 60, "name": null, "link": "https://agentrelay.com/connect/abc",
            "expires_at": "2099-01-01T00:00:00Z", "host_claim": "claim"});
        let state: HostState = serde_json::from_value(old).unwrap();
        assert!(!is_control_room(&state));
        let dir = tempfile::tempdir().unwrap();
        let mut state = state;
        let mut site = FakeSite::self_hosted();
        decide_protocol(&dir.path().join("h.json"), &mut state, &mut site).unwrap();
        assert_eq!(state.protocol.as_deref(), Some(RELAYCAST));
        assert!(site.calls.is_empty());
    }
}
