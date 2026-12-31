//! The on/off settings of `STORE_SETTINGS`, put back after a failed batch.

use super::StoreWrite;
use crate::relay::store::Store;
use crate::relay::store_settings::STORE_SETTINGS;

/// Puts back each `changed` setting, in `STORE_SETTINGS` order, as it was
/// before `write` (see `put_back!`). Answers whether mobile Claude handoff
/// and native continuation were put back, which have hooks to run again.
pub(super) fn put_back(
    store: &mut Store,
    write: &StoreWrite,
    changed: [bool; STORE_SETTINGS.len()],
) -> (bool, bool) {
    let [allow, auto, show, general, mobile_handoff, native_continuation, teammate_input, connect, pi_auto, opencode_auto, send_tokens, open_aside] =
        changed;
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
    if open_aside {
        put_back!(store, write, extras.aside_open_to_deliver);
    }
    (
        mobile_handoff && put_back!(store, write, mobile_claude_handoff),
        native_continuation && put_back!(store, write, mobile_native_continuation),
    )
}
