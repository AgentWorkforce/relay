//! Deterministic scheduling hooks, absent from product builds and authority.
use std::cell::RefCell;
thread_local! {
    static JOURNAL: RefCell<Option<Box<dyn FnMut(bool)>>> = RefCell::new(None);
}
pub(in crate::relay::devin) fn set_journal(hook: impl FnMut(bool) + 'static) {
    JOURNAL.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}
pub(super) fn journal_event(acquired: bool) {
    JOURNAL.with(|slot| {
        if let Some(hook) = slot.borrow_mut().as_mut() {
            hook(acquired);
        }
    });
}
