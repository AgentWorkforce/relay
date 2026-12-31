//! Polling, acknowledgement, and refusal recording on `super::Journal`.

use super::{
    expire, Action, Active, Binding, Journal, Refusal, Runtime, State, LEASE_MS, MAX_ENTRIES,
};
use crate::relay::store::random_uuid;

impl Journal {
    /// `poll_allowing` with teammates' messages allowed.
    #[cfg(test)]
    pub fn poll(&mut self, binding: &Binding, runtime: &Runtime, now: i64) -> Option<Action> {
        self.poll_allowing(binding, runtime, true, now)
    }

    /// The next message for the session's plugin to submit. With
    /// `teammates` off, a teammate's unsent message is cancelled instead of
    /// handed over, so a setting turned off between queueing and polling
    /// still holds.
    pub fn poll_allowing(
        &mut self,
        binding: &Binding,
        runtime: &Runtime,
        teammates: bool,
        now: i64,
    ) -> Option<Action> {
        if !teammates {
            self.cancel_teammates();
        }
        if !self
            .active
            .iter()
            .any(|active| active.binding.scope == binding.scope)
            && self.active.len() >= MAX_ENTRIES
        {
            return None;
        }
        let entry = self.entries.iter_mut().find(|entry| {
            entry.binding == *binding
                && matches!(entry.state, State::Queued { .. } | State::Submitting { .. })
        })?;
        expire(entry, now);
        if let State::Queued { until } = &mut entry.state {
            // A verified installed mod can keep an idle-wait alive. An absent
            // mod cannot leave a phone message queued forever.
            if *until - now < LEASE_MS / 2 {
                *until = now + LEASE_MS;
            }
        } else {
            return None;
        }
        if !runtime.idle {
            return None;
        }
        let lease_id = random_uuid();
        let delivery_id = entry.delivery_id.clone();
        let text = entry.text.clone();
        let forward_answer = !entry.teammate;
        entry.state = State::Submitting {
            runtime: runtime.clone(),
            lease: lease_id.clone(),
            until: now + LEASE_MS,
        };
        if !self.active_runtime(binding, runtime) {
            self.active
                .retain(|active| active.binding.scope != binding.scope);
            self.active.push(Active {
                binding: binding.clone(),
                runtime: runtime.clone(),
                confirmed: false,
                control_token: random_uuid(),
            });
        }
        let control_token = self
            .active
            .iter()
            .find(|active| active.binding == *binding)
            .map(|active| active.control_token.clone())?;
        Some(Action::Submit {
            delivery_id,
            lease_id,
            control_token,
            text,
            forward_answer,
        })
    }

    pub fn ack(
        &mut self,
        binding: &Binding,
        runtime: &Runtime,
        lease: &str,
        started: bool,
        now: i64,
    ) -> Option<String> {
        let entry = self.entries.iter_mut().find(|entry| {
            entry.binding == *binding
                && match &entry.state {
                    State::Submitting {
                        runtime: claimed,
                        lease: key,
                        ..
                    } => {
                        key == lease && (claimed.pid, claimed.start) == (runtime.pid, runtime.start)
                    }
                    _ => false,
                }
        })?;
        expire(entry, now);
        entry.state = match (&entry.state, started) {
            (State::Submitting { .. }, true) => State::Started,
            (State::Submitting { .. }, false) => State::Failed,
            _ => return None,
        };
        entry.text.clear();
        let delivery_id = entry.delivery_id.clone();
        if started {
            for active in &mut self.active {
                if active.binding == *binding
                    && (active.runtime.pid, active.runtime.start) == (runtime.pid, runtime.start)
                {
                    active.confirmed = true;
                }
            }
        } else {
            // Provisional control exists only so the first submission can
            // ask for approval before its acknowledgement. A refusal ends
            // that authority. A previously confirmed generation, however,
            // still belongs to the earlier accepted turn.
            self.active.retain(|active| {
                active.binding != *binding
                    || (active.runtime.pid, active.runtime.start) != (runtime.pid, runtime.start)
                    || active.confirmed
            });
        }
        Some(delivery_id)
    }

    /// Called only after this lease's authenticated failed acknowledgement.
    /// It adds an explanation, never a second submission or retry path.
    pub fn record_refusal(&mut self, delivery_id: &str, refusal: Refusal) {
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.delivery_id == delivery_id && matches!(entry.state, State::Failed))
        {
            entry.refusal = Some(refusal);
        }
    }
}
