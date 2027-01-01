//! Durable delivery receipt journal for OpenCode injections.

use super::types::{printable, Binding, Request};
use crate::relay::existing_session;
use crate::relay::existing_session::platform::{self, DirBuilderExt, MetadataExt, OpenOptionsExt};
use crate::relay::store::random_hex;
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Claim {
    Send,
    Completed(String),
    Reconcile,
    Mismatch,
}

pub(super) struct Journal {
    pub(super) directory: PathBuf,
}

impl Journal {
    pub(super) fn new(directory: &Path) -> std::io::Result<Self> {
        match fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory)
        {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let metadata = fs::symlink_metadata(directory)?;
        if !metadata.is_dir()
            || metadata.uid() != platform::getuid()
            || metadata.mode() & 0o077 != 0
        {
            return Err(std::io::Error::new(
                ErrorKind::PermissionDenied,
                "OpenCode journal is not private",
            ));
        }
        if let Some(cutoff) =
            std::time::SystemTime::now().checked_sub(existing_session::STALE_JOURNAL_TEMP_AGE)
        {
            existing_session::sweep_stale_journal_temps(directory, cutoff);
        }
        Ok(Self {
            directory: directory.into(),
        })
    }

    pub(super) fn digest(parts: &[&str]) -> String {
        let mut digest = Sha256::new();
        for part in parts {
            digest.update(part.as_bytes());
            digest.update([0]);
        }
        format!("{:x}", digest.finalize())
    }

    pub(super) fn request_hash(request: &Request<'_>) -> String {
        let binding = request.binding;
        let original = Self::digest(&[
            &binding.relay_workspace_id,
            &binding.owner_id,
            &binding.session_id,
            &binding.endpoint,
            &binding.server_pid.to_string(),
            &binding.server_start.to_string(),
            &binding.server_uid.to_string(),
            &binding.executable.to_string_lossy(),
            &binding.directory.to_string_lossy(),
            &binding.project_id,
            binding.opencode_workspace_id.as_deref().unwrap_or(""),
            &binding.credential_reference,
            request.message_id,
            request.text,
        ]);
        // Retain pre-upgrade delivery receipts when the prompt is unchanged.
        if binding.model_options.omitted() {
            original
        } else {
            Self::digest(&[
                &original,
                binding.model_options.model.as_deref().unwrap_or(""),
                binding
                    .model_options
                    .reasoning_effort
                    .as_deref()
                    .unwrap_or(""),
            ])
        }
    }

    pub(super) fn path(&self, delivery_id: &str) -> PathBuf {
        self.directory
            .join(format!("{}.receipt", Self::digest(&[delivery_id])))
    }

    pub(super) fn lock_path(&self, binding: &Binding) -> PathBuf {
        self.directory.join(format!(
            "route-{}.lock",
            Self::digest(&[&binding.endpoint, &binding.session_id])
        ))
    }

    pub(super) fn private_file(path: &Path, create_new: bool) -> std::io::Result<File> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(create_new)
            .custom_flags(platform::O_NOFOLLOW)
            .mode(0o600)
            .open(path)
    }

    pub(super) fn sync_dir(&self) -> std::io::Result<()> {
        File::open(&self.directory)?.sync_all()
    }

    pub(super) fn with_lock<T>(
        &self,
        binding: &Binding,
        run: impl FnOnce() -> T,
    ) -> std::io::Result<T> {
        let path = self.lock_path(binding);
        let _file = crate::platform::fs::lock_exclusive(&path)?;
        Ok(run())
    }

    pub(super) fn claim(&self, request: &Request<'_>) -> std::io::Result<Claim> {
        let path = self.path(request.delivery_id);
        let hash = Self::request_hash(request);
        match Self::private_file(&path, true) {
            Ok(mut file) => {
                write!(file, "pending\n{hash}\n")?;
                file.sync_all()?;
                self.sync_dir()?;
                Ok(Claim::Send)
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                let file = Self::private_file(&path, false)?;
                let metadata = file.metadata()?;
                if !metadata.is_file()
                    || metadata.uid() != platform::getuid()
                    || metadata.mode() & 0o077 != 0
                {
                    return Err(std::io::Error::new(
                        ErrorKind::PermissionDenied,
                        "OpenCode receipt is not private",
                    ));
                }
                let mut contents = String::new();
                file.take(1024).read_to_string(&mut contents)?;
                let mut lines = contents.lines();
                let state = lines.next();
                let prior = lines.next();
                if prior != Some(hash.as_str()) {
                    return Ok(Claim::Mismatch);
                }
                Ok(match state {
                    Some("completed") => lines
                        .next()
                        .filter(|receipt| printable(receipt, 256))
                        .map_or(Claim::Reconcile, |receipt| Claim::Completed(receipt.into())),
                    Some("accepted") | Some("pending") => Claim::Reconcile,
                    _ => Claim::Reconcile,
                })
            }
            Err(error) => Err(error),
        }
    }

    pub(super) fn replace(
        &self,
        request: &Request<'_>,
        state: &str,
        receipt: Option<&str>,
    ) -> std::io::Result<()> {
        let path = self.path(request.delivery_id);
        let temp = self.directory.join(format!(
            ".{}-{}.tmp",
            Self::digest(&[request.delivery_id, state, receipt.unwrap_or("")]),
            random_hex(32)
        ));
        let result = (|| {
            let mut file = Self::private_file(&temp, true)?;
            write!(file, "{state}\n{}\n", Self::request_hash(request))?;
            if let Some(receipt) = receipt {
                writeln!(file, "{receipt}")?;
            }
            file.sync_all()?;
            fs::rename(&temp, path)?;
            self.sync_dir()
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result
    }

    pub(super) fn release(&self, request: &Request<'_>) -> std::io::Result<()> {
        fs::remove_file(self.path(request.delivery_id))?;
        self.sync_dir()
    }
}
