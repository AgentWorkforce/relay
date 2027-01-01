//! Track one launch across live process-table reads. An exec or reparent
//! can change the image or parent without changing the process identity.

use super::{ProcessInfo, ProcessTable};
use std::time::{Duration, Instant};

impl ProcessInfo {
    pub(crate) fn same_identity(self, other: Self) -> bool {
        (self.pid, self.start, self.uid) == (other.pid, other.start, other.uid)
    }

    /// A fresh check immediately before acting on a previously observed process.
    pub(crate) fn is_current(self, table: &dyn ProcessTable) -> bool {
        let table = table.uncached().unwrap_or(table);
        !table.zombie(self.pid)
            && table
                .process(self.pid)
                .is_some_and(|now| self.same_identity(now))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProcessUnavailable {
    /// No positive evidence of exit. The same watch can be polled again.
    Unreadable,
    Exited,
    Replaced,
}

/// A launcher may return only a PID. Pin the first kernel identity, even
/// when the read after it fails. Only a new launch gets a new watch.
pub(crate) struct ProcessWatch {
    pid: i32,
    owner_uid: u32,
    pinned: Option<ProcessInfo>,
    ended: Option<ProcessUnavailable>,
}

impl ProcessWatch {
    pub(crate) fn new(pid: i32, owner_uid: u32) -> Self {
        Self {
            pid,
            owner_uid,
            pinned: None,
            ended: None,
        }
    }

    /// Poll one launch. The adapter supplies evidence tying the PID to the
    /// launch (for example, a marker) and any facts needed for its probe.
    /// Only an observed, still-matching process can be stopped on timeout.
    /// Any probe answer is terminal, including an uncertain side effect.
    pub(crate) fn wait_until<Facts, Answer>(
        mut self,
        table: &dyn ProcessTable,
        deadline: Instant,
        read: impl Fn(&dyn ProcessTable, i32) -> Option<Facts>,
        mut ready: impl FnMut(ProcessInfo, Facts) -> Option<Answer>,
        terminate: &dyn Fn(ProcessInfo),
    ) -> Option<Answer> {
        let mut launched = None;
        loop {
            match self.inspect(table, &read) {
                Ok((process, Some(facts))) => {
                    launched = Some(process);
                    if Instant::now() >= deadline {
                        break;
                    }
                    if let Some(answer) = ready(process, facts) {
                        return Some(answer);
                    }
                }
                Ok((_, None)) | Err(ProcessUnavailable::Unreadable) => {}
                Err(ProcessUnavailable::Exited | ProcessUnavailable::Replaced) => return None,
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            std::thread::sleep(remaining.min(Duration::from_millis(100)));
        }
        if let Some(process) = launched.filter(|process| process.is_current(table)) {
            terminate(process);
        }
        None
    }

    /// Return adapter-specific facts only when bracketed by matching live
    /// observations. The adapter still has to prove the process is its own.
    fn inspect<T>(
        &mut self,
        table: &dyn ProcessTable,
        read: impl FnOnce(&dyn ProcessTable, i32) -> T,
    ) -> Result<(ProcessInfo, T), ProcessUnavailable> {
        let table = table.uncached().unwrap_or(table);
        self.observe(table)?;
        let facts = read(table, self.pid);
        Ok((self.observe(table)?, facts))
    }

    fn observe(&mut self, table: &dyn ProcessTable) -> Result<ProcessInfo, ProcessUnavailable> {
        use ProcessUnavailable::*;
        if let Some(reason) = self.ended {
            return Err(reason);
        }
        let reason = match table.process(self.pid) {
            None if !table.process_gone(self.pid) => return Err(Unreadable),
            None => Exited,
            Some(now) if now.pid != self.pid || now.uid != self.owner_uid => Replaced,
            Some(now) if self.pinned.is_some_and(|first| !first.same_identity(now)) => Replaced,
            Some(_) if table.zombie(self.pid) => Exited,
            Some(now) => {
                self.pinned.get_or_insert(now);
                return Ok(now);
            }
        };
        self.ended = Some(reason);
        Err(reason)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::process::{FakeProcess, FakeProcesses, ProcessSnapshot};
    use std::sync::Arc;

    fn process(start: u64) -> FakeProcess {
        FakeProcess {
            uid: 501,
            start,
            ..Default::default()
        }
    }

    #[test]
    fn reuse_during_an_adapter_read_discards_the_facts_without_probing_or_signalling() {
        let table = FakeProcesses::default();
        table.insert(42, process(1));
        table
            .executable_sequence
            .lock()
            .unwrap()
            .insert(42, vec!["/shim".into()]);
        table
            .replace_after_executable
            .lock()
            .unwrap()
            .insert(42, process(2));
        let result = ProcessWatch::new(42, 501).wait_until(
            &table,
            Instant::now() + Duration::from_secs(5),
            |table, pid| table.executable(pid),
            |_, _| Some(()),
            &|_| panic!("the watched process was replaced"),
        );
        assert_eq!(result, None);
        assert_eq!(table.process(42).unwrap().start, 2);
    }

    #[test]
    fn a_terminal_answer_survives_an_exit_during_the_probe() {
        let table = FakeProcesses::default();
        table.insert(42, process(1));
        let result = ProcessWatch::new(42, 501).wait_until(
            &table,
            Instant::now() + Duration::from_secs(5),
            |_, _| Some(()),
            |process, ()| {
                table.remove(process.pid);
                table.gone.lock().unwrap().insert(process.pid);
                Some(Err::<(), _>("answer lost"))
            },
            &|_| panic!("already gone"),
        );
        assert_eq!(result, Some(Err("answer lost")));
    }

    #[test]
    fn a_failed_second_read_keeps_the_first_identity_even_across_a_cached_snapshot() {
        let table = Arc::new(FakeProcesses::default());
        let snapshot = ProcessSnapshot::new(table.clone());
        table.insert(42, process(1));
        assert!(snapshot.process(42).is_some());
        let mut watch = ProcessWatch::new(42, 501);
        assert_eq!(
            watch.inspect(&snapshot, |_, pid| table.remove(pid)),
            Err(ProcessUnavailable::Unreadable)
        );
        table.insert(42, process(2));
        assert_eq!(
            watch.inspect(&snapshot, |_, _| ()),
            Err(ProcessUnavailable::Replaced)
        );
        table.insert(42, process(1));
        assert_eq!(
            watch.inspect(&snapshot, |_, _| ()),
            Err(ProcessUnavailable::Replaced)
        );
    }

    #[test]
    fn unreadable_can_recover_but_confirmed_exit_is_final() {
        let table = FakeProcesses::default();
        let mut watch = ProcessWatch::new(42, 501);
        assert_eq!(
            watch.inspect(&table, |_, _| ()),
            Err(ProcessUnavailable::Unreadable)
        );
        table.insert(42, process(1));
        let (first, ()) = watch.inspect(&table, |_, _| ()).unwrap();
        table.insert(
            42,
            FakeProcess {
                parent: 99,
                ..process(1)
            },
        );
        assert!(first.is_current(&table));
        assert_eq!(watch.inspect(&table, |_, _| ()).unwrap().0.parent, 99);
        table.remove(42);
        table.gone.lock().unwrap().insert(42);
        assert_eq!(
            watch.inspect(&table, |_, _| ()),
            Err(ProcessUnavailable::Exited)
        );
    }

    #[test]
    fn neither_a_zombie_nor_an_owner_change_is_a_live_match() {
        for (changed, reason) in [
            (
                FakeProcess {
                    zombie: true,
                    ..process(1)
                },
                ProcessUnavailable::Exited,
            ),
            (
                FakeProcess {
                    uid: 502,
                    ..process(1)
                },
                ProcessUnavailable::Replaced,
            ),
        ] {
            let table = FakeProcesses::default();
            table.insert(42, process(1));
            let initial = table.process(42).unwrap();
            let mut watch = ProcessWatch::new(42, 501);
            assert_eq!(
                watch.inspect(&table, |_, pid| table.insert(pid, changed)),
                Err(reason)
            );
            assert!(!initial.is_current(&table));
        }
    }
}
