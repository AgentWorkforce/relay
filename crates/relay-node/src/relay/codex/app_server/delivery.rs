//! Loaded-thread delivery and resuming registered native spawns.

use super::*;

#[derive(Clone, Copy)]
enum Resume<'a> {
    LoadedOnly,
    Saved,
    FullAccess(&'a str),
}

/// Starts a turn with `text` in `thread` when the app-server has it loaded:
/// `Ok(false)` when it does not (or cannot say) before anything reached the
/// thread; after that, anything but a confirmed turn is an error.
pub fn send_if_loaded(
    stream: &mut dyn ProxyStream,
    thread: &str,
    text: &str,
    message_id: &str,
    hide: Hide,
    timeout: Duration,
) -> Result<bool, TurnError> {
    send(
        stream,
        thread,
        text,
        message_id,
        (hide, Resume::LoadedOnly),
        timeout,
        TurnSpeed::Inherit,
    )
}

/// The narrow fast-tier path for a verified voice delivery. The caller must
/// validate the Cloud assertion before invoking this; the message body or
/// sender-supplied metadata is never authority for this option.
/// Kept dormant until Cloud publishes the post-send attestation route.
#[cfg(test)]
pub(crate) fn send_if_loaded_fast(
    stream: &mut dyn ProxyStream,
    thread: &str,
    text: &str,
    message_id: &str,
    hide: Hide,
    timeout: Duration,
) -> Result<bool, TurnError> {
    send(
        stream,
        thread,
        text,
        message_id,
        (hide, Resume::LoadedOnly),
        timeout,
        TurnSpeed::Fast,
    )
}

/// The same dormant Fast path, with an optional exact accepted-turn receipt
/// for a future authenticated delta publisher. Missing `result.turn.id`
/// preserves the ordinary delivery result but produces no receipt.
#[cfg(test)]
pub(crate) fn send_if_loaded_fast_with_receipt(
    stream: &mut dyn ProxyStream,
    thread: &str,
    text: &str,
    message_id: &str,
    hide: Hide,
    timeout: Duration,
    accepted: &dyn Fn(super::super::TurnReceipt),
) -> Result<bool, TurnError> {
    send_with_state(
        stream,
        thread,
        text,
        message_id,
        (hide, Resume::LoadedOnly),
        timeout,
        TurnSpeed::Fast,
        Some(accepted),
    )
    .0
}

/// Delivers to a registered native spawn, resuming its exact thread when
/// Codex unloaded it after being idle. The caller must verify that the
/// registration is still a native spawn and the thread is not archived.
pub fn send_to_spawned(
    stream: &mut dyn ProxyStream,
    thread: &str,
    text: &str,
    message_id: &str,
    hide: Hide,
    timeout: Duration,
) -> Result<bool, TurnError> {
    send(
        stream,
        thread,
        text,
        message_id,
        (hide, Resume::Saved),
        timeout,
        TurnSpeed::Inherit,
    )
}

/// A desktop-driven spawned turn of the thread `claim` holds: as
/// `send_to_spawned`, but the app-server connection is kept open through
/// the turn so its approval requests can be answered (`drive`), until the
/// turn completes or `ended` says it is over.
#[cfg(test)]
pub(crate) fn send_spawned(
    stream: Box<dyn ProxyStream>,
    (claim, ended): (drive::Claim, drive::Ended),
    (text, message_id): (&str, &str),
    hide: Hide,
    timeout: Duration,
) -> Result<bool, TurnError> {
    send_spawned_checked(
        stream,
        (claim, ended),
        (text, message_id),
        hide,
        timeout,
        None,
        None,
    )
}

pub(crate) fn send_spawned_checked(
    mut stream: Box<dyn ProxyStream>,
    (claim, ended): (drive::Claim, drive::Ended),
    (text, message_id): (&str, &str),
    hide: Hide,
    timeout: Duration,
    full_access_cwd: Option<&str>,
    admit: Option<&dyn Fn() -> Result<(), TurnError>>,
) -> Result<bool, TurnError> {
    let thread = claim.thread().to_string();
    let resume = full_access_cwd.map_or(Resume::Saved, Resume::FullAccess);
    let (result, state) = send_with_state_checked(
        stream.as_mut(),
        &thread,
        text,
        message_id,
        (hide, resume),
        timeout,
        TurnSpeed::Inherit,
        None,
        admit,
    );
    if let (Ok(true) | Err(TurnError::InDoubt(_)), Some(state)) = (&result, state) {
        drive::start(stream, state, claim, ended);
    }
    result
}

fn send(
    stream: &mut dyn ProxyStream,
    thread: &str,
    text: &str,
    message_id: &str,
    flags: (Hide, Resume<'_>),
    timeout: Duration,
    speed: TurnSpeed,
) -> Result<bool, TurnError> {
    send_with_state(
        stream, thread, text, message_id, flags, timeout, speed, None,
    )
    .0
}

/// As `send`, with the connection's state once a turn was asked for.
fn send_with_state(
    stream: &mut dyn ProxyStream,
    thread: &str,
    text: &str,
    message_id: &str,
    (hide, resume): (Hide, Resume<'_>),
    timeout: Duration,
    speed: TurnSpeed,
    accepted: Option<&dyn Fn(super::super::TurnReceipt)>,
) -> (Result<bool, TurnError>, Option<ClientState>) {
    send_with_state_checked(
        stream,
        thread,
        text,
        message_id,
        (hide, resume),
        timeout,
        speed,
        accepted,
        None,
    )
}

fn send_with_state_checked(
    stream: &mut dyn ProxyStream,
    thread: &str,
    text: &str,
    message_id: &str,
    (hide, resume): (Hide, Resume<'_>),
    timeout: Duration,
    speed: TurnSpeed,
    accepted: Option<&dyn Fn(super::super::TurnReceipt)>,
    admit: Option<&dyn Fn() -> Result<(), TurnError>>,
) -> (Result<bool, TurnError>, Option<ClientState>) {
    let deadline = Instant::now() + timeout;
    let Ok(mut client) = Client::open(stream, deadline) else {
        return (Ok(false), None);
    };
    // Thread ids are UUIDs, compared without case; the turn names the
    // thread as the host listed it.
    let hosted = match client.loaded(deadline) {
        Ok(loaded) => loaded
            .into_iter()
            .find(|id| id.eq_ignore_ascii_case(thread)),
        Err(_) => return (Ok(false), None),
    };
    let hosted = match (hosted, resume) {
        (Some(hosted), _) => Ok(Some(hosted)),
        (None, Resume::LoadedOnly) => Ok(None),
        (None, Resume::Saved) => resume_spawned(&mut client, thread, json!({}), deadline),
        (None, Resume::FullAccess(directory)) => {
            full_access_params(&mut client, directory, deadline)
                .map_err(|error| TurnError::Refused(error.to_string()))
                .and_then(|params| {
                    if let Some(admit) = admit {
                        admit()?;
                    }
                    resume_spawned(&mut client, thread, params, deadline)
                })
        }
    };
    let thread = match hosted {
        Ok(Some(thread)) => thread,
        Ok(None) => return (Ok(false), None),
        Err(error) => return (Err(error), None),
    };
    if let Some(admit) = admit {
        if let Err(outcome) = admit() {
            return (Err(outcome), None);
        }
    }
    let compact = hide != Hide::Never;
    let Some((input, injected)) = turn_input(&mut client, &thread, text, message_id, compact)
    else {
        return (Ok(false), None);
    };
    if hide == Hide::Only && !injected {
        return (Ok(false), None);
    }
    if let Some(admit) = admit {
        if let Err(outcome) = admit() {
            return (Err(outcome), None);
        }
    }
    let result = start_turn(
        &mut client,
        &thread,
        input,
        injected,
        message_id,
        timeout,
        speed,
        accepted,
    );
    (result, Some(client.into_state()))
}

/// A resume alone starts no turn. Restore the exact thread, with the
/// original full-access policy when supplied by a managed spawn.
/// `excludeTurns` keeps long histories out of the app-server response.
fn resume_spawned(
    client: &mut Client,
    thread: &str,
    mut params: Value,
    deadline: Instant,
) -> Result<Option<String>, TurnError> {
    params["threadId"] = json!(thread);
    params["excludeTurns"] = json!(true);
    let resume = json!({"method": "thread/resume", "id": RESUME_ID, "params": params});
    if client.send(&resume, deadline).is_err() {
        return Ok(None);
    }
    let Ok(response) = client.response(RESUME_ID, deadline) else {
        return Ok(None);
    };
    if let Some(error) = response.get("error").filter(|error| !error.is_null()) {
        return Err(TurnError::Refused(refusal(
            error,
            "Codex refused to resume the spawned thread",
        )));
    }
    Ok(response["result"]["thread"]["id"]
        .as_str()
        .filter(|id| id.eq_ignore_ascii_case(thread))
        .map(str::to_string))
}
