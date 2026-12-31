//! Core credential lease RPC methods and background expiry/renewal sweep.

use super::{
    address_machine, is_approval_ref, is_code, log, refused, unwrap_data, Binding, Caller, Held,
    LeaseInfo, LeaseRequest, Minted, Target, LISTED_LEASE_MAX_SECS, SWEEP_EVERY,
};
use crate::relay::cloud_session::{segment, CloudError};
use crate::relay::daemon::Core;
use crate::relay::store::Registration;
use crate::relay::workspace::Secret;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;

impl Core {
    /// This computer's node name, as a lease's `machine`.
    /// The machine `registration`'s agent is on, as the broker derives it
    /// from the agent's proven address: the address's host, lowercased,
    /// without a per-registration numeric suffix (`desk-2564…` → `desk`).
    fn lease_machine(&self, registration: &Registration) -> String {
        address_machine(&registration.machine_address(&self.machine_prefix))
    }

    /// The sign-in a lease would be issued under now, if any.
    pub(crate) fn lease_binding(&self) -> Option<Binding> {
        let cloud = &self.plugins.cloud;
        let generation = cloud.identity_sync_generation();
        Some(Binding {
            account: cloud.account()?,
            generation,
        })
    }

    /// Why leases cannot be asked for here, if they cannot.
    fn leases_unavailable(&self) -> Option<&'static str> {
        if self.delegation_unavailable().is_some() {
            return Some("gate_only");
        }
        if self.plugins.cloud.account().is_none() {
            return Some("signed_out");
        }
        None
    }

    /// One broker call as `caller`, pinned to the account and sign-in that
    /// authorized it, since the body carries the agent's token.
    ///
    /// The request goes out only as `binding`, the snapshot the caller took
    /// (and stores with what it holds), never one read again here.
    async fn lease_broker(
        &self,
        binding: &Binding,
        method: &'static str,
        path: &str,
        body: Value,
    ) -> Result<crate::relay::cloud_http::Answer, CloudError> {
        let path = format!(
            "/workspaces/{}/credential-leases{path}",
            segment(&binding.account.workspace_id)
        );
        self.plugins
            .cloud
            .request_for_account(&binding.account, binding.generation, method, path, body)
            .await
    }

    /// Whether the sign-in is still `binding`.
    fn still_bound(&self, binding: &Binding) -> bool {
        self.lease_binding().as_ref() == Some(binding)
    }

    /// Asks the broker for `request` as `registration`'s agent: the held
    /// lease when it is fresh, else a new one. The answer is what the
    /// session socket returns.
    pub(crate) async fn lease_credential(
        &self,
        registration: &Registration,
        token: &Secret,
        request: &LeaseRequest,
    ) -> Value {
        let now = crate::relay::state::now_ms();
        // A redeem always goes to the broker, so a decided approval is used.
        if request.approval_ref.is_none() {
            if let Some(held) = self.credential_leases.fresh(
                &registration.agent_id,
                &request.target,
                request.refresh,
                self.lease_binding().as_ref(),
                now,
            ) {
                return held;
            }
        }
        self.mint_lease(registration, token, request, None).await
    }

    async fn request_broker_mint(
        &self,
        binding: &Binding,
        registration: &Registration,
        token: &Secret,
        request: &LeaseRequest,
    ) -> Minted {
        let caller = Caller {
            agent_id: &registration.agent_id,
            token,
        };
        let mut body = caller.fields();
        body.insert("machine_id".into(), json!(self.lease_machine(registration)));
        body.insert("target".into(), json!(request.target.to_string()));
        body.insert("ttl_seconds".into(), json!(request.ttl_seconds));
        if let Some(approval) = &request.approval_ref {
            body.insert("approval_ref".into(), json!(approval));
        }
        match self
            .lease_broker(binding, "POST", "", Value::Object(body))
            .await
        {
            Ok(answer) => Minted::from_answer(
                answer.status,
                &answer.body,
                &request.target,
                crate::relay::state::now_ms(),
            ),
            Err(CloudError::Rejected) => Minted::unavailable("unauthorized"),
            Err(CloudError::SignedOut) => Minted::unavailable("signed_out"),
            Err(CloudError::GateOnly { .. }) => Minted::unavailable("gate_only"),
            Err(_) => Minted::unavailable("broker_unavailable"),
        }
    }

    async fn store_minted_lease(
        &self,
        registration: &Registration,
        token: &Secret,
        held: Held,
        replacing: Option<&str>,
    ) -> Value {
        let value = match replacing {
            None => match self.credential_leases.insert(&registration.agent_id, held) {
                Some(value) => value,
                None => return refused("unavailable", "stopping"),
            },
            Some(old) => match self
                .credential_leases
                .replace(&registration.agent_id, old, held)
            {
                Ok(value) => value,
                Err(orphan) => {
                    // Dropped (and zeroed) here; not left live there.
                    let lease_id = orphan.lease.lease_id.clone();
                    drop(orphan);
                    log(format_args!(
                        "{old} went while renewing; revoking its replacement {lease_id}"
                    ));
                    self.revoke_credential_lease(registration, token, &lease_id)
                        .await;
                    return refused("denied", "lease_revoked");
                }
            },
        };
        self.start_lease_sweep();
        value
    }

    /// Mints `request` at the broker as `registration`'s agent and holds
    /// it. A renewal names the lease it `replacing`: when that lease was
    /// revoked or replaced while the broker answered, the new one is not
    /// held and is revoked at the broker straight away.
    pub(super) async fn mint_lease(
        &self,
        registration: &Registration,
        token: &Secret,
        request: &LeaseRequest,
        replacing: Option<&str>,
    ) -> Value {
        if let Some(reason) = self.leases_unavailable() {
            return refused("unavailable", reason);
        }
        // Taken before asking: the request is pinned to this sign-in.
        let Some(binding) = self.lease_binding() else {
            return refused("unavailable", "signed_out");
        };
        let target = request.target.to_string();
        let minted = self
            .request_broker_mint(&binding, registration, token, request)
            .await;
        match minted {
            Minted::Issued { lease, .. } if !self.still_bound(&binding) => {
                log(format_args!(
                    "{} for {target} dropped: the sign-in changed while it was issued",
                    lease.lease_id
                ));
                refused("unavailable", "sign_in_changed")
            }
            Minted::Issued { lease, credential } => {
                log(format_args!(
                    "issued {} for {target} to {} until {}",
                    lease.lease_id, registration.agent_id, lease.expires_at
                ));
                let held = Held::new(
                    lease,
                    credential,
                    registration.name.clone(),
                    request,
                    binding,
                    crate::relay::state::now_ms(),
                );
                self.store_minted_lease(registration, token, held, replacing)
                    .await
            }
            other => format_non_issued_mint(other, &target, &registration.agent_id),
        }
    }

    /// The leases `registration`'s agent holds here, and the broker's list
    /// of its active leases when the broker can be asked (`null` when not).
    /// Neither carries a credential.
    pub(crate) async fn list_credential_leases(
        &self,
        registration: &Registration,
        token: &Secret,
    ) -> Value {
        let held = self.credential_leases.of(&registration.agent_id);
        let broker = if self.leases_unavailable().is_some() {
            Value::Null
        } else {
            self.fetch_broker_leases(&registration.agent_id, token)
                .await
        };
        json!({"ok": true, "held": held, "broker": broker})
    }

    async fn fetch_broker_leases(&self, agent_id: &str, token: &Secret) -> Value {
        let caller = Caller { agent_id, token };
        // A POST: the agent's token never rides in a URL.
        let answer = match self.lease_binding() {
            Some(binding) => {
                self.lease_broker(&binding, "POST", "/list", Value::Object(caller.fields()))
                    .await
            }
            None => Err(CloudError::SignedOut),
        };
        match answer {
            Ok(answer) if (200..300).contains(&answer.status) => {
                parse_broker_lease_list(&answer.body)
            }
            _ => Value::Null,
        }
    }

    /// Revokes `registration`'s agent's lease `lease_id`: dropped (and
    /// zeroed) here first, whatever the broker answers, then revoked there.
    pub(crate) async fn revoke_credential_lease(
        &self,
        registration: &Registration,
        token: &Secret,
        lease_id: &str,
    ) -> Value {
        let dropped = self
            .credential_leases
            .remove(&registration.agent_id, lease_id);
        if let Some(reason) = self.leases_unavailable() {
            return json!({"ok": false, "dropped": dropped, "status": "unavailable", "reason": reason});
        }
        let caller = Caller {
            agent_id: &registration.agent_id,
            token,
        };
        let path = format!("/{}/revoke", segment(lease_id));
        let answer = match self.lease_binding() {
            Some(binding) => {
                self.lease_broker(&binding, "POST", &path, Value::Object(caller.fields()))
                    .await
            }
            None => Err(CloudError::SignedOut),
        };
        revoke_response(lease_id, dropped, answer)
    }

    /// Starts the one task that drops expired leases and mints kept-fresh
    /// ones again, if it is not running. It ends when no lease is held or
    /// the core stops, zeroing every credential on the way out.
    fn start_lease_sweep(&self) {
        if self.credential_leases.sweeping.swap(true, Ordering::SeqCst) {
            return;
        }
        let Some(core) = self.me.upgrade() else {
            self.credential_leases
                .sweeping
                .store(false, Ordering::SeqCst);
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            self.credential_leases
                .sweeping
                .store(false, Ordering::SeqCst);
            return;
        };
        let weak = Arc::downgrade(&core);
        drop(core);
        runtime.spawn(async move {
            loop {
                let Some(core) = weak.upgrade() else { return };
                let mut stop = core.shutdown_requested();
                if core.stopping() {
                    core.credential_leases.close();
                    core.credential_leases
                        .sweeping
                        .store(false, Ordering::SeqCst);
                    return;
                }
                core.sweep_leases().await;
                if core.credential_leases.is_empty() {
                    core.credential_leases
                        .sweeping
                        .store(false, Ordering::SeqCst);
                    // A lease held between the check and the store starts
                    // its own sweep; one started meanwhile is left to run.
                    if core.credential_leases.is_empty()
                        || core.credential_leases.sweeping.swap(true, Ordering::SeqCst)
                    {
                        return;
                    }
                }
                drop(core);
                tokio::select! {
                    _ = tokio::time::sleep(SWEEP_EVERY) => {}
                    _ = stop.changed() => {}
                }
            }
        });
    }

    /// One sweep: expired leases dropped, kept-fresh ones near expiry
    /// minted again as their agent. One that cannot be minted again stays
    /// until it expires.
    pub(crate) async fn sweep_leases(&self) {
        let due = self
            .credential_leases
            .sweep(self.lease_binding().as_ref(), crate::relay::state::now_ms());
        for renewal in due {
            let Some((registration, token)) = self.agent_credential(&renewal.agent_name) else {
                continue;
            };
            if registration.agent_id != renewal.agent_id {
                continue;
            }
            let _ = self
                .mint_lease(
                    &registration,
                    &token,
                    &renewal.request,
                    Some(&renewal.replacing),
                )
                .await;
        }
    }
}

fn format_non_issued_mint(minted: Minted, target: &str, agent_id: &str) -> Value {
    match minted {
        Minted::ApprovalRequired {
            approval_ref,
            approve_url,
            expires_at,
        } => {
            log(format_args!(
                "{target} for {agent_id} needs owner approval {approval_ref}"
            ));
            // An approval request id (`apq_…`) is not an approval: it is
            // redeemable only once approved, by the approval's own id
            // (`apv_…`), unless the broker resolves request ids itself.
            json!({"ok": false, "status": "approval_required",
                "approval_request_id": approval_ref,
                "approval_ref": is_approval_ref(&approval_ref).then_some(&approval_ref),
                "approve_url": approve_url, "expires_at": expires_at})
        }
        // Named as for `approval_required`: a request id is never offered
        // as the ref to retry with.
        Minted::Pending { approval_ref } => {
            json!({"ok": false, "status": "pending",
                "approval_request_id": approval_ref,
                "approval_ref": is_approval_ref(&approval_ref).then_some(&approval_ref)})
        }
        Minted::Denied { reason } => {
            log(format_args!("{target} for {agent_id} refused: {reason}"));
            refused("denied", &reason)
        }
        Minted::Unavailable {
            reason,
            approval_consumed,
        } => {
            log(format_args!("{target} for {agent_id} not issued: {reason}"));
            let mut answer = refused("unavailable", &reason);
            if approval_consumed {
                answer["approval_consumed"] = json!(true);
            }
            answer
        }
        Minted::Issued { .. } => refused("unavailable", "invalid_broker_answer"),
    }
}

fn parse_broker_lease_list(body: &Value) -> Value {
    let now_ms = crate::relay::state::now_ms();
    unwrap_data(body)["leases"]
        .as_array()
        .map(|leases| {
            leases
                .iter()
                .filter_map(|lease| {
                    let target = Target::parse(lease["target"].as_str()?).ok()?;
                    // Metadata only: a credential is never listed.
                    LeaseInfo::from_broker(lease, &target, LISTED_LEASE_MAX_SECS, now_ms)
                        .map(|lease| lease.to_value())
                })
                .collect::<Vec<_>>()
        })
        .map(Value::from)
        .unwrap_or(Value::Null)
}

fn revoke_response(
    lease_id: &str,
    dropped: bool,
    answer: Result<crate::relay::cloud_http::Answer, CloudError>,
) -> Value {
    let unavailable = |reason: &str| json!({"ok": false, "dropped": dropped, "status": "unavailable", "reason": reason});
    let denied = |reason: &str| json!({"ok": false, "dropped": dropped, "status": "denied", "reason": reason});
    match answer {
        Ok(answer) if (200..300).contains(&answer.status) => {
            revoke_success(lease_id, dropped, unwrap_data(&answer.body))
        }
        // Already revoked: it is revoked.
        Ok(answer) if answer.status == 409 => {
            json!({"ok": true, "dropped": dropped, "already_revoked": true})
        }
        Ok(answer) if answer.status == 401 => unavailable("unauthorized"),
        Ok(answer) if answer.status < 500 => denied(&revoke_reason(&answer.body)),
        _ => unavailable("broker_unavailable"),
    }
}

/// A 2xx revoke answer: `{"v":1,"lease":{…},"upstream_revoked":…}`, or
/// Control's `{"data":{"lease":{…}}}`. One that refuses outright, or is not
/// a revoke answer at all, is no confirmation.
fn revoke_success(lease_id: &str, dropped: bool, body: &Value) -> Value {
    if body["ok"] == false {
        let reason = revoke_reason(body);
        return json!({"ok": false, "dropped": dropped, "status": "denied", "reason": reason});
    }
    if !body["lease"].is_object() && body["ok"] != true {
        return json!({"ok": false, "dropped": dropped, "status": "unavailable", "reason": "invalid_broker_answer"});
    }
    log(format_args!("revoked {lease_id}"));
    let revoked_at = body["lease"]["revoked_at"]
        .as_str()
        .or(body["revoked_at"].as_str())
        .filter(|at| crate::parse_iso_ms(at).is_some());
    let mut done = json!({"ok": true, "dropped": dropped, "revoked_at": revoked_at});
    if let Some(upstream) = body["upstream_revoked"].as_bool() {
        done["upstream_revoked"] = json!(upstream);
    }
    done
}

/// A refusal's reason code, from a bare or `{"data":…}`-wrapped body.
fn revoke_reason(body: &Value) -> String {
    let inner = unwrap_data(body);
    inner["reason"]
        .as_str()
        .or(inner["code"].as_str())
        .or(inner["error"]["code"].as_str())
        .or(body["error"]["code"].as_str())
        .filter(|reason| is_code(reason))
        .unwrap_or("refused")
        .to_string()
}
