//! Settings-file targeting, transactional editing, backup, and rollback.

use super::{permissions, rollback::store_planned, ClaudeSessionHookSettings, BACKUP_SUFFIX};
use crate::relay::claude_settings::{
    claude_settings_edit_lock, resolve_symlinks, write_keeping_file, ClaudeSettings,
};
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

enum BackupOutcome {
    Restored,
    KeepFile,
    CheckEmpty,
}

impl ClaudeSessionHookSettings {
    /// `settings.json` paths from `logins`, one per real file, skipping a
    /// login whose directory does not exist.
    fn paths_of(&self, logins: impl IntoIterator<Item = ClaudeSettings>) -> Vec<PathBuf> {
        let mut seen = HashSet::new();
        logins
            .into_iter()
            .map(|login| login.user_settings)
            .filter(|path| {
                self.claude.dirs.settings_writable(path) && path.parent().is_some_and(Path::is_dir)
            })
            .filter(|path| {
                seen.insert(std::fs::canonicalize(path).unwrap_or_else(|_| path.clone()))
            })
            .collect()
    }

    /// Shared logins the hook is installed into. An unshared default is
    /// left out, so turning a folder off stops new nudges there.
    pub(super) fn install_targets(&self) -> Vec<PathBuf> {
        let Some(home) = self.claude.user_settings.parent() else {
            return Vec::new();
        };
        let include_default = self.claude.dirs.default_shared(home);
        self.paths_of(
            self.claude
                .login_settings()
                .into_iter()
                .filter(|login| include_default || login.user_settings.parent() != Some(home)),
        )
    }

    /// Every watched login, shared or not. Turning the hook off and
    /// reporting whether it is on use this, so a hook installed before a
    /// folder was unshared is not forgotten.
    pub(super) fn removal_targets(&self) -> Vec<PathBuf> {
        self.paths_of(self.claude.watched_logins())
    }

    pub(super) fn applies(&self) -> bool {
        !self.removal_targets().is_empty()
    }

    fn login_name(path: &Path) -> String {
        path.parent()
            .and_then(|dir| dir.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Claude".into())
    }

    pub(super) fn fail(path: &Path, why: &str) -> String {
        format!("{}/settings.json {why}.", Self::login_name(path))
    }

    pub(super) fn read_object(&self, path: &Path) -> Result<Map<String, Value>, String> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
            Err(_) => return Err(Self::fail(path, "cannot be read")),
        };
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(Map::new());
        }
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(object)) => Ok(object),
            Ok(_) => Err(Self::fail(
                path,
                "is not a JSON object, so it was left unchanged",
            )),
            Err(_) => Err(Self::fail(
                path,
                "is not valid JSON, so it was left unchanged",
            )),
        }
    }

    /// Writes `value`, the first time copying the file as it was beside it
    /// (`.relay-desktop-backup`). A file that already holds the hook is
    /// never the person's own copy.
    pub(super) fn write(&self, path: &Path, value: &Value) -> Result<(), String> {
        self.claude.check_write_target(path)?;
        let path = resolve_symlinks(path);
        let existing = match std::fs::read(&path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => return Err(Self::fail(&path, "cannot be read")),
        };
        let existing = existing.filter(|bytes| {
            !serde_json::from_slice::<Value>(bytes).is_ok_and(|value| self.holds_ours(&value))
        });
        let mut bytes = serde_json::to_vec_pretty(value).map_err(|error| error.to_string())?;
        bytes.push(b'\n');
        write_keeping_file(&path, existing.as_deref(), &bytes, BACKUP_SUFFIX, 0o600)
            .map_err(|_| Self::fail(&path, "cannot be written"))
    }

    /// Validates the shared logins before writing any. The settings lock is
    /// held for the whole edit, so a direct-delivery write cannot land
    /// between the read and the write. If a later login cannot be
    /// snapshotted or stored, the logins already written are restored.
    /// Turning the hook on with nowhere shared to put it does not remove
    /// leftovers. An unshared file that cannot be read is skipped, so it
    /// cannot block the shared logins.
    /// The logins an edit touches: every login holding the hook, plus, when
    /// turning it on, every shared login (`install`).
    fn edit_targets(
        &self,
        enable: bool,
        install: &HashSet<PathBuf>,
    ) -> Result<Vec<PathBuf>, String> {
        if enable && install.is_empty() {
            return Err(if self.removal_targets().is_empty() {
                "No Claude Code login was found, so the hook was not changed.".into()
            } else {
                "No shared Claude Code login was found, so the hook was not turned on.".into()
            });
        }
        let mut targets = self.removal_targets();
        if enable {
            for path in install {
                if !targets.contains(path) {
                    targets.push(path.clone());
                }
            }
        }
        if targets.is_empty() {
            return Err("No Claude Code login was found, so the hook was not changed.".into());
        }
        Ok(targets)
    }

    /// Each target's settings after the edit, for the files it changes, and
    /// the rules Agent Relay will then have added to each.
    fn plan_edit(
        &self,
        enable: bool,
        install: &HashSet<PathBuf>,
        targets: Vec<PathBuf>,
        added_before: &permissions::Added,
    ) -> Result<(Vec<(PathBuf, Value)>, permissions::Added), String> {
        let rules = self.rules();
        let mut added = added_before.clone();
        let mut planned = Vec::new();
        for path in targets {
            let shared = install.contains(&path);
            let mut object = match self.read_object(&path) {
                Ok(object) => object,
                Err(_) if !shared => continue,
                Err(error) => return Err(error),
            };
            let before = Value::Object(object.clone());
            if enable && shared {
                self.install_into(&path, &mut object, cfg!(windows))?;
                if self.permissions.is_some() {
                    let owned = permissions::add(&mut object, &rules, added_before.of(&path))
                        .map_err(|why| Self::fail(&path, why))?;
                    added.set(&path, owned);
                }
            } else {
                self.remove_from(&mut object);
                permissions::take_out(&mut object, added_before.of(&path));
                added.set(&path, Vec::new());
            }
            let after = Value::Object(object);
            if after != before {
                planned.push((path, after));
            }
        }
        Ok((planned, added))
    }

    pub(super) fn edit(&self, enable: bool) -> Result<(), String> {
        let _edit = claude_settings_edit_lock();
        let install: HashSet<PathBuf> = self.install_targets().into_iter().collect();
        let targets = self.edit_targets(enable, &install)?;
        let added_before = self.added();
        let (planned, added) = self.plan_edit(enable, &install, targets, &added_before)?;
        // While the files are written, the record names every rule that may
        // be in them, so none Agent Relay added is ever left unrecorded.
        if added != added_before {
            self.save_added(&added_before.union(&added))?;
        }
        // Copies of the person's files go only once every login is written:
        // a later login that fails rolls the earlier ones back, and they
        // still need their copy.
        let mut spent = Vec::new();
        let stored = store_planned(
            &planned,
            |path| self.snapshot(path),
            |path, value| self.store(path, value, added_before.of(path), &mut spent),
            |path, previous| self.restore(path, previous),
        );
        if stored.is_ok() {
            for backup in spent {
                let _ = std::fs::remove_file(backup);
            }
        }
        if added != added_before {
            let _ = self.save_added(if stored.is_ok() {
                &added
            } else {
                &added_before
            });
        }
        stored
    }

    /// Bytes of the resolved file before this edit changes it. `None` when
    /// there was no file, which a failed edit then removes again.
    pub(super) fn snapshot(&self, path: &Path) -> Result<Option<Vec<u8>>, String> {
        let path = resolve_symlinks(path);
        match std::fs::read(&path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(Self::fail(&path, "cannot be read")),
        }
    }

    pub(super) fn restore(&self, path: &Path, previous: &Option<Vec<u8>>) -> Result<(), String> {
        self.claude.check_write_target(path)?;
        let path = resolve_symlinks(path);
        match previous {
            Some(bytes) => {
                let existing = std::fs::read(&path).ok();
                write_keeping_file(&path, existing.as_deref(), bytes, BACKUP_SUFFIX, 0o600)
                    .map_err(|_| Self::fail(&path, "cannot be restored"))
            }
            None => remove_if_present(&path, "cannot be restored"),
        }
    }

    /// Writes `value`. Once the hook and its rules are out, the file goes
    /// back to how the person had it: their own copy (`.relay-desktop-backup`) is put back byte for byte when the
    /// file differs from it in nothing they set, and a file Agent Relay
    /// created (no copy) is removed once it is an empty object. A file the
    /// person changed since keeps their change, and the copy is kept. A
    /// file reached through a link is never removed: that would leave the
    /// link dangling. A copy no longer needed is added to `spent`, for the
    /// edit to remove once every login is written.
    pub(super) fn store(
        &self,
        path: &Path,
        value: &Value,
        added: &[String],
        spent: &mut Vec<PathBuf>,
    ) -> Result<(), String> {
        if self.holds_ours(value) {
            return self.write(path, value);
        }
        let resolved = resolve_symlinks(path);
        let outcome = self.try_restore_backup(&resolved, value, added, spent)?;
        if matches!(outcome, BackupOutcome::Restored) {
            return Ok(());
        }
        let linked = std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink());
        if matches!(outcome, BackupOutcome::CheckEmpty)
            && !linked
            && value.as_object().is_some_and(Map::is_empty)
        {
            return remove_if_present(&resolved, "cannot be removed");
        }
        self.write(path, value)
    }

    fn try_restore_backup(
        &self,
        resolved: &Path,
        value: &Value,
        added: &[String],
        spent: &mut Vec<PathBuf>,
    ) -> Result<BackupOutcome, String> {
        let mut backup = resolved.to_path_buf().into_os_string();
        backup.push(BACKUP_SUFFIX);
        let backup = PathBuf::from(backup);
        let Ok(original) = std::fs::read(&backup) else {
            return Ok(BackupOutcome::CheckEmpty);
        };
        let normal = permissions::without_empty(value);
        match serde_json::from_slice::<Value>(&original) {
            Ok(saved)
                if !self.holds_ours(&saved) && permissions::without_empty(&saved) == normal =>
            {
                write_keeping_file(resolved, None, &original, BACKUP_SUFFIX, 0o600)
                    .map_err(|_| Self::fail(resolved, "cannot be restored"))?;
                spent.push(backup);
                Ok(BackupOutcome::Restored)
            }
            // An earlier build copied a file that already held the hook:
            // the copy has nothing the file does not.
            Ok(saved)
                if self.holds_ours(&saved)
                    && permissions::without_empty(&self.without_ours(&saved, added)) == normal =>
            {
                spent.push(backup);
                Ok(BackupOutcome::CheckEmpty)
            }
            _ => Ok(BackupOutcome::KeepFile),
        }
    }
}

fn remove_if_present(path: &Path, why: &str) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(ClaudeSessionHookSettings::fail(path, why)),
    }
}
