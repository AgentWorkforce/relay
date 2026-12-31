//! App-owned private Unix control-socket host manager.

use super::platform::{FileTypeExt, MetadataExt, UnixListener, UnixStream};
use super::wire::{ControlRequest, ControlResponse, WireBinding, WireFailure};
use super::{
    peer_of, Binding, Journal, MspEngine, Outcome, Provider, Request, Transport, CONTROL_VERSION,
    MAX_CONTROL_FRAME,
};
use crate::relay::peer::current_uid;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

/// The app-owned Unix endpoint around one long-lived `muse serve` host.
pub struct HostManager {
    binding: Binding,
    listener: UnixListener,
    engine: Mutex<Box<dyn MspEngine>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct SocketIdentity {
    device: u64,
    inode: u64,
}

pub(super) fn socket_identity(metadata: &fs::Metadata) -> SocketIdentity {
    SocketIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    }
}

fn remove_exact_socket(path: &Path, expected: SocketIdentity) -> std::io::Result<bool> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if !metadata.file_type().is_socket() || socket_identity(&metadata) != expected {
        return Ok(false);
    }
    fs::remove_file(path)?;
    Ok(true)
}

fn remove_stale_socket(path: &Path, owner_uid: u32) -> std::io::Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if !metadata.file_type().is_socket() || metadata.uid() != owner_uid {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "control socket path is not a stale owned socket",
        ));
    }
    let expected = socket_identity(&metadata);
    match UnixStream::connect(path) {
        Ok(_) => Err(std::io::Error::new(
            std::io::ErrorKind::AddrInUse,
            "control socket is active",
        )),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
            ) =>
        {
            if remove_exact_socket(path, expected)? {
                Ok(())
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::AddrInUse,
                    "control socket changed during stale cleanup",
                ))
            }
        }
        Err(error) => Err(error),
    }
}

pub(super) struct BoundSocketGuard {
    pub(super) path: PathBuf,
    pub(super) identity: SocketIdentity,
    pub(super) armed: bool,
}

impl BoundSocketGuard {
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for BoundSocketGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = remove_exact_socket(&self.path, self.identity);
        }
    }
}

impl HostManager {
    pub fn bind(mut binding: Binding, engine: impl MspEngine + 'static) -> std::io::Result<Self> {
        if binding.provider != Provider::Muse
            || binding.transport != Transport::Msp
            || binding.owner_uid != current_uid()
            || binding.leader_pid != std::process::id() as i32
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "host identity mismatch",
            ));
        }
        let parent = binding.socket_path.parent().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing socket parent")
        })?;
        let parent_metadata = fs::symlink_metadata(parent)?;
        if !parent_metadata.is_dir()
            || parent_metadata.uid() != binding.owner_uid
            || parent_metadata.mode() & 0o077 != 0
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "control directory is not private",
            ));
        }
        remove_stale_socket(&binding.socket_path, binding.owner_uid)?;
        let listener = UnixListener::bind(&binding.socket_path)?;
        let metadata = match fs::symlink_metadata(&binding.socket_path) {
            Ok(metadata) => metadata,
            Err(error) => {
                let _ = fs::remove_file(&binding.socket_path);
                return Err(error);
            }
        };
        if !metadata.file_type().is_socket() || metadata.uid() != binding.owner_uid {
            let _ = fs::remove_file(&binding.socket_path);
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "control socket identity mismatch",
            ));
        }
        let identity = socket_identity(&metadata);
        let guard = BoundSocketGuard {
            path: binding.socket_path.clone(),
            identity,
            armed: true,
        };
        super::super::platform::set_mode(&binding.socket_path, 0o600)?;
        let metadata = fs::symlink_metadata(&binding.socket_path)?;
        if !metadata.file_type().is_socket()
            || metadata.uid() != binding.owner_uid
            || metadata.mode() & 0o077 != 0
            || socket_identity(&metadata) != identity
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "control socket changed during bind",
            ));
        }
        binding.socket_device = identity.device;
        binding.socket_inode = identity.inode;
        let manager = Self {
            binding,
            listener,
            engine: Mutex::new(Box::new(engine)),
        };
        guard.disarm();
        Ok(manager)
    }

    pub fn binding(&self) -> &Binding {
        &self.binding
    }

    /// Serve one request. The hosting app calls this for its process lifetime.
    pub fn serve_one(&self) -> std::io::Result<()> {
        let (socket, _) = self.listener.accept()?;
        // A client may time out and close while Muse is still settling its
        // turn. That connection is expendable; only an accept failure ends the
        // long-lived host.
        let _ = self.serve_connection(socket);
        Ok(())
    }

    fn serve_connection(&self, mut socket: UnixStream) -> std::io::Result<()> {
        let peer = peer_of(&socket)?;
        if peer.uid != self.binding.owner_uid {
            return Ok(());
        }
        let _ = socket.set_read_timeout(Some(Duration::from_secs(35)));
        let _ = socket.set_write_timeout(Some(Duration::from_secs(5)));
        let mut line = String::new();
        let read = BufReader::new(socket.try_clone()?)
            .take(MAX_CONTROL_FRAME)
            .read_line(&mut line)?;
        if read == 0 || read as u64 >= MAX_CONTROL_FRAME {
            return Ok(());
        }
        let response = self.handle(line.trim());
        serde_json::to_writer(&mut socket, &response)?;
        socket.write_all(b"\n")?;
        socket.flush()
    }

    /// Serve until the app drops or terminates the manager process.
    pub fn serve(&self) -> std::io::Result<()> {
        loop {
            self.serve_one()?;
        }
    }

    fn handle(&self, line: &str) -> ControlResponse {
        let Ok(frame) = serde_json::from_str::<ControlRequest>(line) else {
            return ControlResponse::Refused {
                failure: WireFailure::ProviderRefused,
            };
        };
        let expected = WireBinding::of(&self.binding);
        if frame.version != CONTROL_VERSION
            || expected.as_ref() != Some(&frame.binding)
            || !super::super::is_uuid_v7(&frame.command_id)
            || !(1_000..=30_000).contains(&frame.timeout_ms)
        {
            return ControlResponse::Refused {
                failure: WireFailure::IdentityMismatch,
            };
        }
        let request = Request {
            binding: &self.binding,
            delivery_id: "control",
            message_id: &frame.message_id,
            text: &frame.text,
            timeout: Duration::from_millis(frame.timeout_ms),
        };
        if Journal::request_hash(&request) != frame.request_hash {
            return ControlResponse::Refused {
                failure: WireFailure::RequestConflict,
            };
        }
        let outcome = self
            .engine
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .submit(
                &self.binding.session_id,
                &frame.command_id,
                &frame.request_hash,
                &frame.text,
                frame.replay,
                request.timeout,
            );
        match outcome {
            Outcome::Delivered { receipt_id } => ControlResponse::Delivered {
                command_id: frame.command_id,
                request_hash: frame.request_hash,
                receipt_id,
            },
            other => other.into(),
        }
    }
}

impl Drop for HostManager {
    fn drop(&mut self) {
        let _ = remove_exact_socket(
            &self.binding.socket_path,
            SocketIdentity {
                device: self.binding.socket_device,
                inode: self.binding.socket_inode,
            },
        );
    }
}
