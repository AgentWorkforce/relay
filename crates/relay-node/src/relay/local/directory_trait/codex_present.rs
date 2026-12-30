//! Which registered Codex threads are still open.
use super::*;

impl LocalSessions {
    /// The ones of `targets` that are Codex threads a process of this user
    /// holds open, for `SessionDirectory::registered_present`.
    pub(super) fn codex_present(&self, targets: &[Target]) -> HashSet<Target> {
        let codex: Vec<&Target> = {
            let owned = self
                .fleet_owned
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            targets
                .iter()
                .filter(|t| t.kind == SessionKind::Codex && !owned.contains(&fleet_key(t)))
                .collect()
        };
        // Each thread is asked in the Codex home it is in.
        let homes = super::super::codex_homes::HomeSet::read(&self.config);
        let mut present = HashSet::new();
        for (config, targets) in homes.group(&self.codex_home_index, codex) {
            let live = codex::live_threads(
                &config,
                &*self.table,
                self.config.uid,
                targets.iter().map(|t| t.id.as_str()),
            );
            present.extend(
                targets
                    .into_iter()
                    .filter(|t| live.contains(&t.id.to_lowercase()))
                    .cloned(),
            );
        }
        present
    }
}
