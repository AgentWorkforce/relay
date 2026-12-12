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

thread_local! {
    static REMOVE_STAGE: RefCell<Option<Box<dyn FnMut(&std::path::Path) -> std::io::Result<()>>>> = RefCell::new(None);
}
pub(in crate::relay::devin) fn set_remove_stage(
    hook: impl FnMut(&std::path::Path) -> std::io::Result<()> + 'static,
) {
    REMOVE_STAGE.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}
pub(super) fn remove_stage(path: &std::path::Path) -> std::io::Result<()> {
    REMOVE_STAGE.with(|slot| match slot.borrow_mut().as_mut() {
        Some(hook) => hook(path),
        None => Ok(()),
    })
}

thread_local! {
    static DEFER_RESTORED: RefCell<Option<Box<dyn FnMut()>>> = RefCell::new(None);
}
pub(in crate::relay::devin) fn set_defer_restored(hook: impl FnMut() + 'static) {
    DEFER_RESTORED.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}
pub(super) fn defer_restored() {
    DEFER_RESTORED.with(|slot| {
        if let Some(hook) = slot.borrow_mut().as_mut() {
            hook();
        }
    });
}

thread_local! {
    static DEFER_COMMIT: RefCell<Option<Box<dyn FnMut() -> std::io::Result<()>>>> = RefCell::new(None);
}
pub(in crate::relay::devin) fn set_defer_commit(
    hook: impl FnMut() -> std::io::Result<()> + 'static,
) {
    DEFER_COMMIT.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}
pub(super) fn defer_commit() -> std::io::Result<()> {
    DEFER_COMMIT.with(|slot| match slot.borrow_mut().as_mut() {
        Some(hook) => hook(),
        None => Ok(()),
    })
}

thread_local! {
    static DEFER_UNLINKED: RefCell<Option<Box<dyn FnMut() -> std::io::Result<()>>>> = RefCell::new(None);
    static DEFER_ROLLBACK: RefCell<Option<Box<dyn FnMut() -> std::io::Result<()>>>> = RefCell::new(None);
}
pub(in crate::relay::devin) fn set_defer_unlinked(
    hook: impl FnMut() -> std::io::Result<()> + 'static,
) {
    DEFER_UNLINKED.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}
pub(super) fn defer_unlinked() -> std::io::Result<()> {
    DEFER_UNLINKED.with(|slot| match slot.borrow_mut().as_mut() {
        Some(hook) => hook(),
        None => Ok(()),
    })
}
pub(in crate::relay::devin) fn set_defer_rollback(
    hook: impl FnMut() -> std::io::Result<()> + 'static,
) {
    DEFER_ROLLBACK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}
pub(super) fn defer_rollback() -> std::io::Result<()> {
    DEFER_ROLLBACK.with(|slot| match slot.borrow_mut().as_mut() {
        Some(hook) => hook(),
        None => Ok(()),
    })
}

thread_local! {
    static IO_EVENT: RefCell<Option<Box<dyn FnMut(&str) -> std::io::Result<()>>>> = RefCell::new(None);
}
pub(in crate::relay::devin) fn set_io_event(
    hook: impl FnMut(&str) -> std::io::Result<()> + 'static,
) {
    IO_EVENT.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}
pub(in crate::relay::devin) fn io_event(event: &str) -> std::io::Result<()> {
    IO_EVENT.with(|slot| {
        // A hook may inspect state through another instrumented operation.
        // Skip only that recursive call, retaining the outer FnMut and its
        // result for subsequent non-nested events on this test thread.
        let Ok(mut slot) = slot.try_borrow_mut() else {
            return Ok(());
        };
        match slot.as_mut() {
            Some(hook) => hook(event),
            None => Ok(()),
        }
    })
}

#[test]
fn nested_io_instrumentation_preserves_outer_errors_and_later_hook_calls() {
    use std::{cell::RefCell, io, rc::Rc};
    let observed = Rc::new(RefCell::new(Vec::new()));
    let calls = observed.clone();
    let mut count = 0;
    set_io_event(move |event| {
        count += 1;
        calls.borrow_mut().push((event.to_string(), count));
        assert!(io_event("nested inspection").is_ok());
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("outer error {count}"),
        ))
    });
    let first = io_event("first outer call").unwrap_err();
    assert_eq!(first.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(first.to_string(), "outer error 1");
    let next = io_event("next outer call").unwrap_err();
    assert_eq!(next.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(next.to_string(), "outer error 2");
    assert_eq!(
        *observed.borrow(),
        [
            ("first outer call".into(), 1),
            ("next outer call".into(), 2)
        ]
    );
    set_io_event(|_| Ok(()));
}
