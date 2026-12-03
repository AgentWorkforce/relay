//! Telling extensions that a bridge connection ended.

use crate::relay::daemon::{CallContext, Core};
use std::sync::Arc;

/// Tells every extension, once, that a connection ended: when the client
/// hangs up mid-call, when the connection winds down, or, failing both, when
/// its task unwinds.
pub(super) struct Closed {
    core: Arc<Core>,
    context: CallContext,
    fired: bool,
}

impl Closed {
    pub(super) fn new(core: Arc<Core>, context: CallContext) -> Closed {
        Closed {
            core,
            context,
            fired: false,
        }
    }

    pub(super) fn fire(&mut self) {
        if std::mem::replace(&mut self.fired, true) {
            return;
        }
        let mut failed = false;
        for extension in &self.core.plugins.extensions {
            // Every extension gets its once-only close signal even when an
            // earlier extension fails. A later owner may need it to settle
            // the call that the connection must retain before joining I/O.
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                extension.connection_closed(&self.context);
            }));
            if let Err(payload) = outcome {
                // An arbitrary panic payload can itself panic on Drop. Its
                // destructor must not prevent another extension from settling.
                // Exceptional payloads are intentionally leaked; carry only a
                // safe marker through the connection's normal cleanup instead.
                std::mem::forget(payload);
                failed = true;
            }
        }
        // The normal connection path catches this and joins handler + I/O
        // before reporting failure. During fallback Drop an existing panic
        // already marks failure; never abort the process with a double panic.
        if failed && !std::thread::panicking() {
            panic!("bridge close extension panicked");
        }
    }
}

impl Drop for Closed {
    fn drop(&mut self) {
        self.fire();
    }
}
