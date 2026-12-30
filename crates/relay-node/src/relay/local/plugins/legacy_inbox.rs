//! Migrates the legacy development inbox and its recovery markers.

use super::LocalConfig;
use std::path::Path;

pub(super) fn migrate(local: &LocalConfig, development: bool, isolated_profile: bool) {
    if development {
        migrate_legacy_dev_inbox(
            &local.devin.data_dir.join("relay").join("inbox-dev.d"),
            &local.devin.inbox(),
            isolated_profile,
        );
        migrate_legacy_dev_inbox(
            &local
                .cursor
                .home
                .join(".agentworkforce")
                .join("desktop")
                .join("cursor")
                .join("inbox-dev.d"),
            &local.cursor.inbox(),
            isolated_profile,
        );
    }
}

/// One-time Dev-only upgrade migration: moves pending messages and consumed-message
/// records (`drained/`, `claimed/`) from a pre-upgrade `inbox-dev.d` queue into
/// `inbox.d`. Production never calls this. When running outside an isolated
/// `ClientProfile` (`!isolated_profile`), an existing `inbox.d` belongs to
/// Production and is never merged into.
fn migrate_legacy_dev_inbox(legacy: &Path, current: &Path, isolated_profile: bool) {
    let Ok(meta) = std::fs::symlink_metadata(legacy) else {
        return;
    };
    if !meta.file_type().is_dir() || !crate::platform::fs::owned_by_current_user(&meta) {
        return;
    }
    if !isolated_profile && std::fs::symlink_metadata(current).is_ok() {
        return;
    }
    let Some(parent) = current.parent() else {
        return;
    };
    let Ok(_lock) = crate::platform::fs::lock_exclusive(&parent.join(".inbox-migrate.lock")) else {
        return;
    };
    let Ok(meta) = std::fs::symlink_metadata(legacy) else {
        return;
    };
    if !meta.file_type().is_dir() || !crate::platform::fs::owned_by_current_user(&meta) {
        return;
    }
    if std::fs::symlink_metadata(current).is_err() {
        if std::fs::rename(legacy, current).is_ok() {
            let _ = crate::platform::fs::sync_dir(parent);
        }
        return;
    }
    if !isolated_profile {
        return;
    }
    merge_inbox_dir(legacy, current, true);
    let _ = std::fs::remove_dir(legacy);
}

fn merge_inbox_dir(from: &Path, into: &Path, allow_subdirs: bool) {
    let Ok(entries) = std::fs::read_dir(from) else {
        return;
    };
    let _ = crate::platform::fs::create_private_dir_all(into);
    for entry in entries.flatten() {
        let src = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&src) else {
            continue;
        };
        if !crate::platform::fs::owned_by_current_user(&meta) {
            continue;
        }
        let dst = into.join(entry.file_name());
        if meta.file_type().is_file() {
            if entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(".oversized-"))
            {
                // Retained bytes are not delivery candidates. Move collisions
                // to another excluded name, never overwrite either original.
                let _ = move_recovery_marker(&src, into, &dst);
            } else if std::fs::symlink_metadata(&dst).is_err() {
                let _ = std::fs::rename(&src, &dst);
            } else {
                let _ = std::fs::remove_file(&src);
            }
        } else if allow_subdirs
            && meta.file_type().is_dir()
            && matches!(
                entry.file_name().to_str(),
                Some("drained" | "claimed" | "waiting")
            )
        {
            merge_inbox_dir(&src, &dst, false);
            let _ = std::fs::remove_dir(&src);
        }
    }
    let _ = crate::platform::fs::sync_dir(into);
}

fn move_recovery_marker(source: &Path, into: &Path, target: &Path) -> std::io::Result<()> {
    let target = match std::fs::hard_link(source, target) {
        Ok(()) => target.to_path_buf(),
        Err(e)
            if e.kind() == std::io::ErrorKind::AlreadyExists
                && same_regular_file_no_follow(source, target) =>
        {
            target.to_path_buf()
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let collision = into.join(format!(
                ".oversized-collision-{}.msg",
                crate::relay::store::random_uuid()
            ));
            std::fs::hard_link(source, &collision)?;
            collision
        }
        Err(e) => return Err(e),
    };
    crate::platform::fs::sync_dir(into)?;
    std::fs::remove_file(source)?;
    if let Some(parent) = source.parent() {
        crate::platform::fs::sync_dir(parent)?;
    }
    crate::relay::diagnostics::write(format_args!(
        "[devin] retained legacy recovery bytes moved to {}",
        target.display()
    ));
    Ok(())
}

fn same_regular_file_no_follow(first: &Path, second: &Path) -> bool {
    let open = |path: &Path| -> std::io::Result<same_file::Handle> {
        let meta = std::fs::symlink_metadata(path)?;
        if !meta.is_file() || !crate::platform::fs::owned_by_current_user(&meta) {
            return Err(std::io::Error::other("Invalid retained recovery file"));
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        let file = crate::platform::fs::no_follow(&mut options).open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || !crate::platform::fs::owned_by_current_user(&meta) {
            return Err(std::io::Error::other("Invalid retained recovery file"));
        }
        same_file::Handle::from_file(file)
    };
    match (open(first), open(second)) {
        (Ok(first), Ok(second)) => first == second,
        _ => false,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn dev_upgrade_migrates_legacy_inbox_dev_preserving_messages_and_tombstones() {
        let home = tempfile::tempdir().unwrap();
        let client_home = home.path().join("dev-profile");
        let devin_legacy = client_home.join(".local/share/devin/relay/inbox-dev.d");
        let devin_current = client_home.join(".local/share/devin/relay/inbox.d");
        let cursor_legacy = client_home.join(".agentworkforce/desktop/cursor/inbox-dev.d");
        let cursor_current = client_home.join(".agentworkforce/desktop/cursor/inbox.d");

        // 1) Fast path: inbox.d does not exist yet — whole directory moves atomically.
        std::fs::create_dir_all(devin_legacy.join("drained")).unwrap();
        std::fs::write(devin_legacy.join("s1.m1.msg"), "pending devin").unwrap();
        std::fs::write(devin_legacy.join("drained/s1.m0.msg"), "consumed").unwrap();
        migrate_legacy_dev_inbox(&devin_legacy, &devin_current, true);
        assert!(!devin_legacy.exists());
        assert_eq!(
            std::fs::read_to_string(devin_current.join("s1.m1.msg")).unwrap(),
            "pending devin"
        );
        assert!(devin_current.join("drained/s1.m0.msg").is_file());

        // 2) Merge path in isolated profile: inbox.d already exists — merge without clobbering.
        std::fs::create_dir_all(cursor_legacy.join("drained")).unwrap();
        std::fs::create_dir_all(cursor_legacy.join("claimed")).unwrap();
        std::fs::create_dir_all(cursor_current.join("drained")).unwrap();
        std::fs::write(cursor_legacy.join("c1.m1.msg"), "legacy pending").unwrap();
        std::fs::write(cursor_legacy.join("c1.m1.msg.lease"), "").unwrap();
        std::fs::write(cursor_legacy.join("c1.m2.msg"), "older duplicate").unwrap();
        std::fs::write(cursor_current.join("c1.m2.msg"), "newer current").unwrap();
        std::fs::write(cursor_legacy.join("drained/c1.m0.msg"), "").unwrap();
        std::fs::write(cursor_legacy.join("claimed/c1.m3.msg"), "in-flight").unwrap();
        migrate_legacy_dev_inbox(&cursor_legacy, &cursor_current, true);
        assert!(!cursor_legacy.exists());
        assert_eq!(
            std::fs::read_to_string(cursor_current.join("c1.m1.msg")).unwrap(),
            "legacy pending"
        );
        assert!(cursor_current.join("c1.m1.msg.lease").is_file());
        assert_eq!(
            std::fs::read_to_string(cursor_current.join("c1.m2.msg")).unwrap(),
            "newer current"
        );
        assert!(cursor_current.join("drained/c1.m0.msg").is_file());
        assert!(cursor_current.join("claimed/c1.m3.msg").is_file());

        // 3) Shared home (!isolated_profile) with existing Production inbox.d is never merged.
        let shared_legacy = home.path().join("shared/inbox-dev.d");
        let shared_prod = home.path().join("shared/inbox.d");
        std::fs::create_dir_all(&shared_legacy).unwrap();
        std::fs::create_dir_all(&shared_prod).unwrap();
        std::fs::write(shared_legacy.join("s1.dev.msg"), "dev only").unwrap();
        std::fs::write(shared_prod.join("s1.prod.msg"), "prod only").unwrap();
        migrate_legacy_dev_inbox(&shared_legacy, &shared_prod, false);
        assert!(shared_legacy.join("s1.dev.msg").is_file());
        assert!(!shared_prod.join("s1.dev.msg").exists());
    }
    #[test]
    fn isolated_merge_preserves_recovery_markers_without_delivering_or_overwriting() {
        let home = tempfile::tempdir().unwrap();
        let legacy = home.path().join("inbox-dev.d");
        let current = home.path().join("inbox.d");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::create_dir_all(&current).unwrap();
        std::fs::write(legacy.join(".oversized-one.msg"), "legacy bytes").unwrap();
        std::fs::write(legacy.join(".oversized-collision.msg"), "old bytes").unwrap();
        std::fs::write(current.join(".oversized-collision.msg"), "current bytes").unwrap();
        migrate_legacy_dev_inbox(&legacy, &current, true);
        assert_eq!(
            std::fs::read_to_string(current.join(".oversized-one.msg")).unwrap(),
            "legacy bytes"
        );
        assert_eq!(
            std::fs::read_to_string(current.join(".oversized-collision.msg")).unwrap(),
            "current bytes"
        );
        let collisions: Vec<_> = std::fs::read_dir(&current)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".oversized-collision-")
            })
            .collect();
        assert_eq!(collisions.len(), 1);
        assert_eq!(
            std::fs::read_to_string(collisions[0].path()).unwrap(),
            "old bytes"
        );
        assert!(!legacy.exists());
        assert!(!current.join("drained").exists());
        assert!(!current.join("claimed").exists());
    }

    #[test]
    fn recovery_destination_symlink_never_masquerades_as_a_completed_move() {
        let home = tempfile::tempdir().unwrap();
        let legacy = home.path().join("inbox-dev.d");
        let current = home.path().join("inbox.d");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::create_dir_all(&current).unwrap();
        let source = legacy.join(".oversized-collision.msg");
        let target = current.join(".oversized-collision.msg");
        std::fs::write(&source, "retained original").unwrap();
        std::os::unix::fs::symlink(&source, &target).unwrap();
        assert!(!same_regular_file_no_follow(&source, &target));
        migrate_legacy_dev_inbox(&legacy, &current, true);
        assert!(std::fs::symlink_metadata(&target).unwrap().is_symlink());
        let retained: Vec<_> = std::fs::read_dir(&current)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".oversized-collision-")
            })
            .collect();
        assert_eq!(retained.len(), 1);
        assert_eq!(
            std::fs::read_to_string(retained[0].path()).unwrap(),
            "retained original"
        );
        assert!(!legacy.exists());
    }
}
