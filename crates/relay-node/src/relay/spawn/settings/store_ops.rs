//! Applying and rolling back store-backed settings changes on `Core`.

use super::{values, Change, NODE_NAME_GATE_ONLY};
use crate::relay::daemon::Core;
use crate::relay::harness::HarnessId;
use crate::relay::protocol::RpcError;
use crate::relay::store::Store;
use serde_json::{Map, Value};

/// What a store-settings save changed: the store just before the write and
/// just after it.
pub(crate) struct StoreWrite {
    pub(super) previous: Store,
    pub(super) written: Store,
}

/// `put_back!` for one harness's spawn settings.
pub(super) fn put_back_harness(store: &mut Store, write: &StoreWrite, id: HarnessId) -> bool {
    let written = write.written.spawn_harness(id.name());
    let previous = write.previous.spawn_harness(id.name());
    if store.spawn_harness(id.name()) == written && written != previous {
        store.set_spawn_harness(id.name(), previous);
        return true;
    }
    false
}

fn apply_store_flags(store: &mut Store, flags: [Option<bool>; 11]) {
    let [allow, auto, show, general, mobile_handoff, native_continuation, teammate_input, connect, pi_auto, opencode_auto, send_tokens] =
        flags;
    store.allow_self_registration = allow.or(store.allow_self_registration);
    store.auto_activate = auto.or(store.auto_activate);
    store.mobile_claude_handoff = mobile_handoff.or(store.mobile_claude_handoff);
    store.mobile_native_continuation = native_continuation.or(store.mobile_native_continuation);
    store.show_relay_messages = show.or(store.show_relay_messages);
    store.extras.auto_join_general = general.or(store.extras.auto_join_general);
    store.extras.teammate_native_input = teammate_input.or(store.extras.teammate_native_input);
    store.extras.connect_detected_tools = connect.or(store.extras.connect_detected_tools);
    store.extras.pi_auto_activate = pi_auto.or(store.extras.pi_auto_activate);
    store.extras.opencode_auto_activate = opencode_auto.or(store.extras.opencode_auto_activate);
    store.extras.session_send_tokens = send_tokens.or(store.extras.session_send_tokens);
}

fn restore_store_flags(store: &mut Store, write: &StoreWrite, flags: [bool; 11]) -> (bool, bool) {
    let [allow, auto, show, general, mobile_handoff, native_continuation, teammate_input, connect, pi_auto, opencode_auto, send_tokens] =
        flags;
    if allow {
        put_back!(store, write, allow_self_registration);
    }
    if auto {
        put_back!(store, write, auto_activate);
    }
    if show {
        put_back!(store, write, show_relay_messages);
    }
    if general {
        put_back!(store, write, extras.auto_join_general);
    }
    if teammate_input {
        put_back!(store, write, extras.teammate_native_input);
    }
    if connect {
        put_back!(store, write, extras.connect_detected_tools);
    }
    if pi_auto {
        put_back!(store, write, extras.pi_auto_activate);
    }
    if opencode_auto {
        put_back!(store, write, extras.opencode_auto_activate);
    }
    if send_tokens {
        put_back!(store, write, extras.session_send_tokens);
    }
    (
        mobile_handoff && put_back!(store, write, mobile_claude_handoff),
        native_continuation && put_back!(store, write, mobile_native_continuation),
    )
}

impl Core {
    /// Why the spawn node cannot be named on this computer, when it cannot
    /// ([`NODE_NAME_GATE_ONLY`]); `None` otherwise.
    pub(crate) fn node_name_unavailable(&self) -> Option<&'static str> {
        self.workspace()
            .is_some_and(|workspace| workspace.is_gate_only())
            .then_some(NODE_NAME_GATE_ONLY)
    }

    /// Whether this is Agent Relay Dev, which turns approvals from the
    /// spawning agent on by default.
    pub(crate) fn development(&self) -> bool {
        crate::relay::outbound::is_development(&self.config.app_data_dir)
    }

    /// `settings.get`'s spawn values (`values`) for this build.
    pub(crate) fn spawn_setting_values(&self) -> Map<String, Value> {
        let development = self.development();
        self.store.read(|store| values(store, development))
    }

    /// Saves the settings the store keeps among `changes` in one write:
    /// self-registration, auto-activation, relay messages, joining #general,
    /// connecting the tools found here, and spawning. The
    /// save refreshes `show_relay_messages` for the next delivery
    /// (`HandleState::saved`); a change to spawning then brings the spawn
    /// node in line.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn set_store_settings(&self, changes: &Map<String, Value>) -> Result<(), RpcError> {
        self.save_store_settings(changes).map(|_| ())
    }

    /// [`Self::set_store_settings`], answering what the store held just
    /// before its write and just after it, when it wrote.
    pub(crate) fn save_store_settings(
        &self,
        changes: &Map<String, Value>,
    ) -> Result<Option<StoreWrite>, RpcError> {
        let spawn = Change::read(changes).map_err(RpcError::invalid_params)?;
        let mut flags = crate::relay::store_settings::STORE_SETTINGS
            .map(|key| changes.get(key).and_then(Value::as_bool));
        if flags[5] == Some(true) {
            self.require_native_continuation_claim()
                .map_err(|message| {
                    RpcError::new(crate::relay::protocol::ErrorKind::Refused, message)
                })?;
        }
        // Turning Claude's route on installs its plugin first. A failed
        // install stores no choice for Claude, but the rest of the change
        // (the other adapters' route among it, which the one Settings row
        // sets together with Claude's) is still saved; the error is then
        // reported.
        let mut install_error = None;
        if flags[4] == Some(true) {
            self.require_mobile_claude_owner_claim()
                .map_err(|message| {
                    RpcError::new(crate::relay::protocol::ErrorKind::Refused, message)
                })?;
            if let Err(message) = self.install_mobile_claude_plugin() {
                install_error = Some(message);
                flags[4] = None;
            }
        }
        let mut write = None;
        if flags.iter().any(Option::is_some) || !spawn.is_empty() {
            write = self
                .store
                .update(|store| {
                    let previous = store.clone();
                    apply_store_flags(store, flags);
                    spawn.apply(store);
                    if spawn.share_usage.is_some() || spawn.accept.is_some() {
                        self.clear_subscription_usage();
                    }
                    Some(StoreWrite {
                        previous,
                        written: store.clone(),
                    })
                })
                .map_err(|e| RpcError::store(&e))?;
        }
        self.apply_store_setting_hooks(flags[4], flags[6], flags[5], &spawn, install_error)?;
        Ok(write)
    }

    fn apply_store_setting_hooks(
        &self,
        mobile_handoff: Option<bool>,
        teammate_input: Option<bool>,
        native_continuation: Option<bool>,
        spawn: &Change,
        install_error: Option<String>,
    ) -> Result<(), RpcError> {
        if let Some(enabled) = mobile_handoff {
            self.mobile_claude_setting_changed(enabled)
                .map_err(|message| {
                    RpcError::new(crate::relay::protocol::ErrorKind::Refused, message)
                })?;
        }
        if teammate_input == Some(false) {
            self.teammate_native_input_disabled().map_err(|message| {
                RpcError::new(crate::relay::protocol::ErrorKind::Refused, message)
            })?;
        }
        if let Some(message) = install_error {
            return Err(RpcError::new(
                crate::relay::protocol::ErrorKind::Refused,
                message,
            ));
        }
        if spawn.moves_node() {
            if let Some(core) = self.arc() {
                tokio::spawn(async move { core.sync_spawn_node().await });
            }
        }
        if native_continuation.is_some() {
            self.native_continuation_setting_changed();
        }
        Ok(())
    }

    /// Puts the settings [`Self::save_store_settings`] saved from `changes`
    /// back as the store had them before `write`, so a `settings.set` batch
    /// that then fails keeps none of its store changes. Each key is compared
    /// and put back under the store's lock: one another writer changed since
    /// is left as that writer saved it. The hooks that follow those settings
    /// run again for the keys put back; what a hook already did outside the
    /// store (a plugin installed, queued teammate messages cancelled) is not
    /// undone.
    pub(crate) fn restore_store_settings(
        &self,
        changes: &Map<String, Value>,
        write: &StoreWrite,
    ) -> Result<(), RpcError> {
        let Ok(spawn) = Change::read(changes) else {
            return Ok(());
        };
        let flags = crate::relay::store_settings::STORE_SETTINGS
            .map(|key| changes.get(key).and_then(Value::as_bool).is_some());
        let (handoff, continuation, spawning) = self
            .store
            .update(|store| {
                let (handoff, continuation) = restore_store_flags(store, write, flags);
                let spawning = spawn.restore(store, write);
                if spawning && (spawn.share_usage.is_some() || spawn.accept.is_some()) {
                    self.clear_subscription_usage();
                }
                (handoff, continuation, spawning)
            })
            .map_err(|e| RpcError::store(&e))?;
        if handoff {
            let _ = self.mobile_claude_setting_changed(write.previous.mobile_claude_handoff_on());
        }
        if spawning && spawn.moves_node() {
            if let Some(core) = self.arc() {
                tokio::spawn(async move { core.sync_spawn_node().await });
            }
        }
        if continuation {
            self.native_continuation_setting_changed();
        }
        Ok(())
    }
}
