//! Resolve thread worktrees before directory policy admits sessions.

use super::*;

impl UiDirectories {
    fn pending_rows<'a>(
        &mut self,
        rows: Vec<&'a mut DiscoveredSession>,
    ) -> Vec<&'a mut DiscoveredSession> {
        // A worktree read can be slow. Reuse successful reads while the
        // catalog revision matches, and continue after the last attempted
        // target so the same slow thread cannot starve the end of the list.
        let mut pending = Vec::new();
        for row in rows {
            match self.checked.get(&row.target) {
                Some((at, path)) if row.updated_at_ms.is_some() && row.updated_at_ms == *at => {
                    if let Some(path) = path {
                        row.directory = Some(path.clone());
                    }
                }
                _ => {
                    row.live = false;
                    pending.push(row);
                }
            }
        }
        pending.sort_unstable_by(|a, b| a.target.cmp(&b.target));
        if let Some(after) = &self.after {
            let next = pending.partition_point(|row| row.target <= *after);
            pending.rotate_left(next);
        }
        pending
    }
}

impl T3Adapter {
    /// Resolve actual worktrees before the ordinary directory policy sees
    /// candidates. Use one MCP connection for the pass.
    pub(crate) fn resolve_ui_directories(&self, rows: &mut [DiscoveredSession]) {
        let rows: Vec<_> = rows
            .iter_mut()
            .filter(|row| row.target.kind == SessionKind::T3)
            .collect();
        if rows.is_empty() {
            return;
        }
        let Some(credential) = self.credential() else {
            rows.into_iter().for_each(|row| row.live = false);
            return;
        };
        let pairing = Self::gate_key(&credential);
        let mut directories = self
            .ui_directories
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if directories.pairing != pairing {
            *directories = UiDirectories {
                pairing,
                ..Default::default()
            };
        }
        let listed: HashSet<_> = rows.iter().map(|row| row.target.clone()).collect();
        directories
            .checked
            .retain(|target, _| listed.contains(target));

        let pending = directories.pending_rows(rows);
        if pending.is_empty() {
            return;
        }
        drop(directories);

        let Ok((mut connection, environment)) = self.connect(&credential) else {
            return;
        };
        let deadline = Instant::now() + self.timeout;
        let mut checked = Vec::new();
        let mut after = None;
        for row in pending {
            if Instant::now() >= deadline || self.held_back(&credential) {
                break;
            }
            let Some((_, thread)) =
                split_target(&row.target.id).filter(|(env, _)| *env == environment)
            else {
                continue;
            };
            after = Some(row.target.clone());
            if let Ok(detail) = self.read_ui_thread(&mut connection, &credential, thread) {
                if !self.same_pairing(&credential) {
                    break;
                }
                let path = worktree(detail);
                checked.push((row.target.clone(), (row.updated_at_ms, path.clone())));
                if let Some(path) = path {
                    row.directory = Some(path);
                }
                row.live = true;
            }
        }
        if self.same_pairing(&credential) {
            let mut directories = self
                .ui_directories
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if directories.pairing == Self::gate_key(&credential) {
                directories.checked.extend(checked);
                directories.after = after;
            }
        }
    }
}
