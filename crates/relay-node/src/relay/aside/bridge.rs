//! The one way a process under Aside's daemon can speak for a chat: Agent
//! Relay's MCP bridge, which the daemon starts, says which chat it acts for
//! on the relay-send socket (`outbound::ASIDE_SESSION_HEADER`), and the claim
//! is checked here.

use super::*;

/// The chat a bridge says it acts for, once checked: `pid` is a child of
/// this user's own Aside daemon, not of anything under it, and `claimed` is
/// a person's chat with a turn running now, all still true at the end. The
/// caller of this checks that the chat is registered.
///
/// What this cannot show is that the running turn is the one that called the
/// bridge: Aside's record of a turn in progress does not say which tool it
/// is calling. So another program the daemon starts directly (another MCP
/// server the person installed, or a chat's command) could claim a different
/// registered chat, while that chat runs. It gains that chat's name on the
/// relay for those moments, never a chat that is idle or off the relay, and
/// never the person.
pub fn bridge_session(
    config: &AsideConfig,
    table: &dyn ProcessTable,
    uid: u32,
    pid: i32,
    claimed: &str,
) -> Option<DiscoveredSession> {
    if !is_session_id(claimed) {
        return None;
    }
    let caller = table.process(pid).filter(|process| process.uid == uid)?;
    let daemon = table.process(caller.parent)?;
    if !trusted_daemon(config, table, uid, daemon.pid) {
        return None;
    }
    let (_, connection, chat) = find(config, claimed).ok()??;
    // The status alone could be left over from a turn that ended badly.
    let in_turn: bool = connection
        .query_row(
            "SELECT s.status = 'running' AND t.finished_at IS NULL AND t.aborted_at IS NULL \
             FROM session_turns t JOIN sessions s ON s.id = t.session_id \
             WHERE t.session_id = ?1 ORDER BY t.id DESC LIMIT 1",
            [claimed],
            |row| row.get(0),
        )
        .optional()
        .ok()??;
    if !chat.personal || chat.archived || !in_turn {
        return None;
    }
    (table.process(pid) == Some(caller)
        && table.process(daemon.pid) == Some(daemon)
        && trusted_daemon(config, table, uid, daemon.pid))
    .then(|| listed(chat))
}
