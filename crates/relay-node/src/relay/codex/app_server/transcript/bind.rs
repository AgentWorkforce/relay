//! One-time binding between a transcript's requested command and the process
//! that first asked to be vouched for it.

use super::Spawned;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The most commands remembered as bound.
const MAX_BOUND: usize = 4096;
/// How long a binding is kept before it may make room for another: longer
/// than any command a call keeps running.
const BOUND_KEEP: Duration = Duration::from_secs(24 * 3600);

/// One command a call asked for: (thread, call id, which of the call's
/// requested commands).
type CommandKey = (String, String, usize);

/// The process each requested command has vouched for → (pid, kernel
/// start). Every process form of one requested command (`zsh -c S`, `bash
/// -c S`, `S`'s own words) shares its key, so only one process is ever named
/// for it.
#[derive(Default)]
pub(super) struct Bound {
    pub(super) by_command: HashMap<CommandKey, (i32, u64)>,
    order: VecDeque<(CommandKey, Instant)>,
}

pub(super) fn bound() -> &'static Mutex<Bound> {
    static BOUND: OnceLock<Mutex<Bound>> = OnceLock::new();
    BOUND.get_or_init(|| Mutex::new(Bound::default()))
}

/// Forgets the bindings of calls the chats in `live` (each held chat's
/// pending calls) no longer have pending: a call with recorded output never
/// asks again, so its binding can go.
pub(super) fn retire(live: &BTreeMap<String, BTreeSet<String>>) {
    let mut bound = bound().lock().unwrap_or_else(|e| e.into_inner());
    let over = |key: &CommandKey| {
        live.get(&key.0)
            .is_some_and(|pending| !pending.contains(&key.1))
    };
    bound.by_command.retain(|key, _| !over(key));
    bound.order.retain(|(key, _)| !over(key));
}

/// Binds `spawned` to the first of `calls` (one chat's requested commands
/// it runs) that it already holds or that is free. False when every one
/// vouched for another process first.
pub(super) fn bind(thread: &str, calls: &[(String, usize)], spawned: &Spawned) -> bool {
    let mut bound = bound().lock().unwrap_or_else(|e| e.into_inner());
    let me = (spawned.pid, spawned.start);
    let keys: Vec<CommandKey> = calls
        .iter()
        .map(|(call, which)| (thread.to_string(), call.clone(), *which))
        .collect();
    if keys
        .iter()
        .any(|key| bound.by_command.get(key) == Some(&me))
    {
        return true;
    }
    let Some(free) = keys
        .into_iter()
        .find(|key| !bound.by_command.contains_key(key))
    else {
        return false;
    };
    // Still full after `retire`: only a binding old enough that its command
    // has surely ended makes room; otherwise nothing new is vouched for.
    if bound.order.len() >= MAX_BOUND {
        match bound.order.front() {
            Some((_, at)) if at.elapsed() >= BOUND_KEEP => {
                if let Some((oldest, _)) = bound.order.pop_front() {
                    bound.by_command.remove(&oldest);
                }
            }
            _ => return false,
        }
    }
    bound.order.push_back((free.clone(), Instant::now()));
    bound.by_command.insert(free, me);
    true
}
