//! One-time Dev-only upgrade migration from legacy `inbox-dev.d` queues into
//! `inbox.d`. Production never calls this. When running outside an isolated
//! `ClientProfile`, an existing `inbox.d` belongs to Production and is never
//! merged into.

use std::path::Path;

pub(super) fn migrate_dev_inboxes(local: &super::LocalConfig, isolated_profile: bool) {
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

pub(super) fn migrate_legacy_dev_inbox(legacy: &Path, current: &Path, isolated_profile: bool) {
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
        merge_inbox_entry(&entry, &src, &dst, into, &meta, allow_subdirs);
    }
    let _ = crate::platform::fs::sync_dir(into);
}

fn merge_inbox_entry(
    entry: &std::fs::DirEntry,
    src: &Path,
    dst: &Path,
    into: &Path,
    meta: &std::fs::Metadata,
    allow_subdirs: bool,
) {
    if meta.file_type().is_file() {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(".oversized-"))
        {
            // Retained bytes are not delivery candidates. Move collisions
            // to another excluded name, never overwrite either original.
            let _ = move_recovery_marker(src, into, dst);
        } else if std::fs::symlink_metadata(dst).is_err() {
            let _ = std::fs::rename(src, dst);
        } else {
            let _ = std::fs::remove_file(src);
        }
    } else if allow_subdirs
        && meta.file_type().is_dir()
        && matches!(
            entry.file_name().to_str(),
            Some("drained" | "claimed" | "waiting")
        )
    {
        merge_inbox_dir(src, dst, false);
        let _ = std::fs::remove_dir(src);
    }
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

pub(super) fn same_regular_file_no_follow(first: &Path, second: &Path) -> bool {
    match (
        open_owned_regular_no_follow(first),
        open_owned_regular_no_follow(second),
    ) {
        (Ok(first), Ok(second)) => first == second,
        _ => false,
    }
}

fn open_owned_regular_no_follow(path: &Path) -> std::io::Result<same_file::Handle> {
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
}
