//! Durable step-by-step execution of a frozen OP sender enrollment operation.

use super::{
    bounded, ActorLock, Challenge, ChallengeRequest, EnrollError, EnrollRequest, EnrollmentProof,
    EnrollmentTransport, Incarnation, KeyStore, Operation, Pending, SenderState, SenderStates,
};

struct Context<'a> {
    states: &'a SenderStates,
    keys: &'a KeyStore,
    agent: &'a str,
    operation: Operation,
    owner: &'a ActorLock,
}

fn ensure_pending(ctx: &Context<'_>, state: &mut SenderState) -> Result<Pending, EnrollError> {
    if let Some(pending) = state.pending.clone() {
        if pending.operation == ctx.operation {
            return Ok(pending);
        }
        return Err(EnrollError::OtherOperationPending(pending.operation));
    }
    let reference = state
        .approved_enrollment_ref
        .clone()
        .ok_or(EnrollError::Unconfigured)?;
    let current = state.incarnation.as_ref().map(|i| i.id.clone());
    let key = match (ctx.operation, &current) {
        (Operation::Enroll, None) => match ctx.keys.load(ctx.agent)? {
            Some(key) => key,
            None => ctx.keys.create(ctx.agent)?,
        },
        (Operation::Renew | Operation::Retire, Some(_)) => ctx
            .keys
            .load(ctx.agent)?
            .ok_or(EnrollError::State("runtime key is missing"))?,
        _ => return Err(EnrollError::NotApplicable),
    };
    let pending = Pending {
        operation: ctx.operation,
        enrollment_request_id: crate::relay::store::random_uuid(),
        approved_enrollment_ref: reference,
        runtime_public_key: key.public_key(),
        expected_current_id: current,
        challenge: None,
        signature: None,
        retired: false,
        terminal: false,
    };
    state.pending = Some(pending.clone());
    ctx.states.save(ctx.agent, state, ctx.owner)?;
    Ok(pending)
}

fn ensure_challenge(
    ctx: &Context<'_>,
    transport: &dyn EnrollmentTransport,
    state: &mut SenderState,
    pending: &mut Pending,
    request: &ChallengeRequest,
) -> Result<Challenge, EnrollError> {
    if let Some(challenge) = pending.challenge.clone() {
        return Ok(challenge);
    }
    let challenge = transport
        .challenge(request)
        .map_err(EnrollError::Transport)?;
    for (value, field) in [
        (&challenge.challenge_id, "challenge_id"),
        (&challenge.challenge, "challenge"),
        (&challenge.workspace_id, "workspace_id"),
        (&challenge.agent_id, "agent_id"),
    ] {
        bounded(value, field)?;
    }
    pending.challenge = Some(challenge.clone());
    state.pending = Some(pending.clone());
    ctx.states.save(ctx.agent, state, ctx.owner)?;
    Ok(challenge)
}

fn ensure_signature(
    ctx: &Context<'_>,
    state: &mut SenderState,
    pending: &mut Pending,
    challenge: &Challenge,
) -> Result<String, EnrollError> {
    if let Some(signature) = pending.signature.clone() {
        return Ok(signature);
    }
    let key = ctx
        .keys
        .load(ctx.agent)?
        .ok_or(EnrollError::State("runtime key is missing"))?;
    if key.public_key() != pending.runtime_public_key {
        return Err(EnrollError::State(
            "runtime key changed under a pending operation",
        ));
    }
    let signature = key.sign_enrollment(&EnrollmentProof {
        operation: ctx.operation.as_str(),
        workspace_id: &challenge.workspace_id,
        agent_id: &challenge.agent_id,
        enrollment_request_id: &pending.enrollment_request_id,
        approved_enrollment_ref: &pending.approved_enrollment_ref,
        expected_current_id: pending.expected_current_id.as_deref(),
        challenge_id: &challenge.challenge_id,
        challenge: &challenge.challenge,
    })?;
    pending.signature = Some(signature.clone());
    state.pending = Some(pending.clone());
    ctx.states.save(ctx.agent, state, ctx.owner)?;
    Ok(signature)
}

fn verify_issued(
    operation: Operation,
    pending: &Pending,
    challenge: &Challenge,
    issued: &Incarnation,
) -> Result<(), EnrollError> {
    if issued.workspace_id != challenge.workspace_id || issued.agent_id != challenge.agent_id {
        return Err(EnrollError::Mismatch("workspace or actor"));
    }
    if issued.runtime_public_key != pending.runtime_public_key
        || issued.approved_enrollment_ref != pending.approved_enrollment_ref
    {
        return Err(EnrollError::Mismatch("key or approved enrollment"));
    }
    bounded(&issued.id, "incarnation_id")?;
    if operation == Operation::Renew && Some(&issued.id) != pending.expected_current_id.as_ref() {
        // Renewal preserves the incarnation; a different one is not adopted.
        return Err(EnrollError::Mismatch("renewal changed the incarnation"));
    }
    if operation == Operation::Retire
        && (!issued.retired || Some(&issued.id) != pending.expected_current_id.as_ref())
    {
        // Only an explicit retirement of exactly this incarnation is confirmed.
        return Err(EnrollError::Mismatch("retirement not confirmed"));
    }
    if operation != Operation::Retire && issued.retired {
        return Err(EnrollError::Mismatch(
            "an issued incarnation is already retired",
        ));
    }
    Ok(())
}

pub(super) fn run_steps(
    states: &SenderStates,
    keys: &KeyStore,
    agent: &str,
    operation: Operation,
    transport: &dyn EnrollmentTransport,
    owner: &ActorLock,
) -> Result<Option<Incarnation>, EnrollError> {
    let ctx = Context {
        states,
        keys,
        agent,
        operation,
        owner,
    };
    // Before anything read here can lead to a network call: an earlier save
    // whose directory sync failed may be visible but not yet durable.
    states.settle()?;
    keys.settle()?;
    let mut state = states.load(agent)?;
    let mut pending = ensure_pending(&ctx, &mut state)?;
    if pending.retired {
        // Retirement already confirmed: finish local cleanup, nothing remote.
        return finish_retirement(&ctx, state);
    }
    let request = ChallengeRequest {
        operation,
        enrollment_request_id: pending.enrollment_request_id.clone(),
        approved_enrollment_ref: pending.approved_enrollment_ref.clone(),
        runtime_public_key: pending.runtime_public_key.clone(),
        expected_current_id: pending.expected_current_id.clone(),
    };
    let challenge = ensure_challenge(&ctx, transport, &mut state, &mut pending, &request)?;
    let signature = ensure_signature(&ctx, &mut state, &mut pending, &challenge)?;
    let issued = transport
        .enroll(&EnrollRequest {
            request,
            challenge_id: challenge.challenge_id.clone(),
            signature,
        })
        .map_err(EnrollError::Transport)?;
    verify_issued(operation, &pending, &challenge, &issued)?;
    if operation == Operation::Retire {
        // Record the confirmed retirement before touching the key, so neither
        // a failed unlink nor a crash forgets it.
        pending.retired = true;
        state.pending = Some(pending);
        states.save(agent, &state, owner)?;
        return finish_retirement(&ctx, state);
    }
    state.pending = None;
    state.incarnation = Some(issued.clone());
    states.save(agent, &state, owner)?;
    Ok(Some(issued))
}

/// Removes the retired runtime key durably, then commits the cleared state.
/// Safe to repeat: a key already gone is still synced, and the confirmed
/// pending retirement stays until the final save succeeds.
fn finish_retirement(
    ctx: &Context<'_>,
    mut state: SenderState,
) -> Result<Option<Incarnation>, EnrollError> {
    ctx.keys.remove(ctx.agent)?;
    state.pending = None;
    state.incarnation = None;
    ctx.states.save(ctx.agent, &state, ctx.owner)?;
    Ok(None)
}
