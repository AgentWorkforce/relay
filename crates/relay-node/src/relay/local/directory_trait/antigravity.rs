//! Antigravity requests from its managed helper processes.
use super::LocalSessions;
use crate::relay::antigravity;

pub(super) fn present(sessions: &LocalSessions, pid: i32) -> bool {
    antigravity::call::present(
        &sessions.config.antigravity,
        &*sessions.table,
        sessions.config.uid,
        pid,
    )
}

pub(super) fn wake_candidate(
    sessions: &LocalSessions,
    pid: i32,
    allowed: &(dyn Fn(&str, &str) -> bool + Sync),
    still_current: &(dyn Fn() -> bool + Sync),
) -> Option<String> {
    antigravity::wake_candidate(
        &sessions.config.antigravity,
        &*sessions.table,
        sessions.config.uid,
        pid,
        allowed,
        still_current,
    )
}
