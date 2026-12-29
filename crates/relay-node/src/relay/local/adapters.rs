//! Local catalogs for transports uniquely identified by the wire session
//! kind. Discovery can share a store or a scan across several runtimes.
//! A transport remains responsible for its own kernel, hook and route proofs.
use super::messaging::{managed, sessions};
use super::*;
use crate::relay::{
    harness::runtime::{KindEvidence, KindSessions, Runtime},
    process::ProcessInfo,
    session_status::{SessionWorkSource, SessionWorkState as State, WorkObservation},
    state::now_ms,
};
use std::collections::HashMap;
mod aside_status;
mod copilot_status;
mod grok_status;
mod lifecycle;
mod muse_status;
mod opencode_status;
mod pi_status;

/// Only complete records from a bounded, regular native journal.
fn journal_tail(path: &Path) -> Option<(Vec<u8>, i64)> {
    use std::io::{Read, Seek, SeekFrom};
    if !std::fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let mut file = crate::platform::fs::no_follow(std::fs::OpenOptions::new().read(true))
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let modified = i64::try_from(
        meta.modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_millis(),
    )
    .ok()?;
    // Include the preceding byte so a newline exactly before the
    // requested window preserves its first complete record.
    let window = meta.len().saturating_sub(128 * 1024);
    let offset = window.saturating_sub(1);
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut tail = Vec::new();
    (&mut file)
        .take(meta.len() - offset)
        .read_to_end(&mut tail)
        .ok()?;
    let start = if window == 0 {
        0
    } else {
        tail.iter().position(|b| *b == b'\n')? + 1
    };

    if tail.len() as u64 != meta.len() - offset || file.metadata().ok()?.len() != meta.len() {
        return None;
    }
    tail.drain(..start);
    Some((tail, modified))
}

fn observed(state: State) -> WorkObservation {
    WorkObservation {
        state,
        source: SessionWorkSource::Harness,
    }
}

pub(crate) static GROK: KindSessions<grok_status::Evidence> = KindSessions {
    partition: SessionPartition::Grok,
    discover: |local| Some(local.grok_sessions()),
    runtimes: &[
        &Runtime::transport(SessionKind::Grok, |local, _| {
            Arc::new(managed::GrokHarness::new(local))
        })
        .observing(grok_status::Evidence::map),
        &Runtime::transport(SessionKind::GrokOpen, |local, _| {
            Arc::new(managed::GrokOpenHarness::new(local))
        })
        .observing(grok_status::Evidence::map)
        .terminal(),
    ],
};

pub(crate) static OPENCODE: KindSessions<opencode_status::Evidence> = KindSessions {
    partition: SessionPartition::OpenCode,
    discover: |local| Some(local.opencode_sessions()),
    runtimes: &[
        &Runtime::transport(SessionKind::OpenCode, |local, _| {
            Arc::new(managed::OpenCodeHarness::new(local))
        })
        .observing(opencode_status::Evidence::map),
        &Runtime::transport(SessionKind::OpenCodeOpen, |local, _| {
            Arc::new(managed::OpenCodeOpenHarness::new(local))
        })
        .observing(opencode_status::Evidence::map),
    ],
};

pub(crate) static MUSE: KindSessions<muse_status::Evidence> = KindSessions {
    partition: SessionPartition::Muse,
    discover: |local| Some(local.muse_sessions()),
    runtimes: &[&Runtime::transport(SessionKind::MuseOpen, |local, _| {
        Arc::new(managed::MuseOpenHarness::new(local))
    })
    .observing(muse_status::Evidence::map)
    .terminal()],
};

pub(crate) static DEVIN: KindSessions<lifecycle::Devin> = KindSessions {
    partition: SessionPartition::Devin,
    discover: |local| Some(local.devin_sessions()),
    runtimes: &[&Runtime::transport(SessionKind::Devin, |local, _| {
        Arc::new(sessions::DevinHarness::new(local))
    })
    .observing(lifecycle::Devin::map)
    .terminal()],
};

pub(crate) static DROID: KindSessions = KindSessions {
    partition: SessionPartition::Droid,
    discover: |local| {
        Some(crate::relay::droid::discover(
            &crate::relay::droid::DroidConfig::from_local(&local.config),
            local.scan(),
        ))
    },
    runtimes: &[&Runtime::transport(SessionKind::Droid, |local, _| {
        Arc::new(sessions::DroidHarness::new(local))
    })],
};

pub(crate) static ANTIGRAVITY: KindSessions<lifecycle::Antigravity> = KindSessions {
    partition: SessionPartition::Antigravity,
    discover: |local| {
        crate::relay::antigravity::discover(
            &local.config.antigravity,
            local.scan(),
            local.config.uid,
        )
    },
    runtimes: &[&Runtime::transport(SessionKind::Antigravity, |local, _| {
        Arc::new(sessions::AntigravityHarness::new(local))
    })
    .observing(lifecycle::Antigravity::map)
    .terminal()],
};

pub(crate) static ASIDE: KindSessions<aside_status::Evidence> = KindSessions {
    partition: SessionPartition::Aside,
    discover: |local| {
        crate::relay::aside::discover(&local.config.aside, local.scan(), local.config.uid)
    },
    runtimes: &[&Runtime::transport(SessionKind::Aside, |local, _| {
        Arc::new(sessions::AsideHarness::new(local))
    })
    .observing(aside_status::Evidence::map)],
};

pub(crate) static CURSOR: KindSessions<lifecycle::Cursor> = KindSessions {
    partition: SessionPartition::CursorCli,
    discover: |local| {
        Some(cursor_cli::discover(
            &local.config.cursor,
            local.scan(),
            local.config.uid,
        ))
    },
    runtimes: &[&Runtime::transport(SessionKind::CursorCli, |local, _| {
        Arc::new(sessions::CursorCliHarness::new(local))
    })
    .observing(lifecycle::Cursor::map)
    .terminal()],
};

pub(crate) static COPILOT: KindSessions<copilot_status::Evidence> = KindSessions {
    partition: SessionPartition::Copilot,
    discover: |local| {
        crate::relay::copilot::discover(&local.config.copilot, local.scan(), local.config.uid)
    },
    runtimes: &[&Runtime::transport(SessionKind::Copilot, |local, _| {
        Arc::new(sessions::CopilotHarness::new(local))
    })
    .observing(copilot_status::Evidence::map)],
};

pub(crate) static PI: KindSessions<pi_status::Evidence> = KindSessions {
    partition: SessionPartition::Pi,
    discover: |local| Some(local.pi_sessions()),
    runtimes: &[
        &Runtime::transport(SessionKind::Pi, |local, _| {
            Arc::new(sessions::PiExtensionHarness::new(SessionKind::Pi, local))
        })
        .observing(pi_status::Evidence::map)
        .terminal(),
        &Runtime::transport(SessionKind::Omp, |local, _| {
            Arc::new(sessions::PiExtensionHarness::new(SessionKind::Omp, local))
        })
        .observing(pi_status::Evidence::map)
        .terminal(),
    ],
};

pub(crate) static OPENCLAW: KindSessions = KindSessions {
    partition: SessionPartition::OpenClaw,
    discover: |local| {
        Some(
            local
                .config
                .openclaw
                .as_ref()
                .filter(|c| c.enabled())
                .map(|config| local.openclaw.sessions(config))
                .unwrap_or_default(),
        )
    },
    runtimes: &[&Runtime::transport(SessionKind::OpenClaw, |local, _| {
        Arc::new(managed::OpenClawHarness::new(local))
    })],
};

pub(crate) static HERMES: KindSessions = KindSessions {
    partition: SessionPartition::Hermes,
    discover: |local| {
        Some(
            local
                .config
                .hermes
                .as_ref()
                .filter(|c| c.enabled())
                .map(|config| local.hermes.sessions(config))
                .unwrap_or_default(),
        )
    },
    runtimes: &[&Runtime::transport(SessionKind::Hermes, |local, _| {
        Arc::new(managed::HermesHarness::new(local))
    })],
};

impl LocalSessions {
    fn grok_sessions(&self) -> Vec<DiscoveredSession> {
        let mut found = Vec::new();
        // Each Grok row is offered exactly when delivery would use it: a
        // managed row is judged by the same per-session claim `grok_route`
        // reads, so a session both routes claim, or one whose claim cannot
        // be read, is listed under neither kind.
        if let Some(managed) = &self.managed {
            let routed = |session: &DiscoveredSession| {
                session.target.kind != SessionKind::Grok
                    || self.config.existing_grok.is_none()
                    || matches!(
                        existing_grok_claim(
                            &self.config,
                            &self.scans,
                            self.managed.as_deref(),
                            &session.target.id,
                        ),
                        Ok(ExistingClaim::Absent)
                    )
            };
            found.extend(
                managed
                    .sessions_for(SessionKind::Grok)
                    .into_iter()
                    .filter(routed),
            );
        }
        if let Ok(existing) =
            existing_grok_bindings(&self.config, &self.scans, self.managed.as_deref())
        {
            // A proved binding says the leader runs, not that the client
            // does: the shared leader outlives a closed TUI. The row is live
            // only while the session is still deliverable: the TUI registry
            // lists it, or the Paseo stdio client is attached to a leader
            // that is running.
            let open =
                crate::relay::grok::open_sessions(&self.config.grok, &*self.scans, self.config.uid);
            let hosted: HashSet<String> =
                crate::relay::grok::paseo_sessions(&*self.scans, self.config.uid)
                    .into_iter()
                    .map(|session| session.session_id)
                    .collect();
            found.extend(existing.free.iter().map(|binding| {
                let live = open.iter().any(|session| {
                    session.session_id == binding.session_id
                        && session.cwd.as_deref().is_some_and(|cwd| {
                            Path::new(cwd) == binding.cwd
                                || std::fs::canonicalize(cwd).ok()
                                    == std::fs::canonicalize(&binding.cwd).ok()
                        })
                });
                DiscoveredSession {
                    title: crate::relay::grok::binding_title(binding, &*self.scans)
                        .unwrap_or_else(|| format!("Grok {}", binding.model_id)),
                    live,
                    host: hosted
                        .contains(&binding.session_id)
                        .then(|| crate::relay::paseo::HOST.to_string()),
                    ..enablement::session(binding)
                }
            }));
            found.extend(self.open_grok_sessions(&existing));
        }
        found
    }

    fn muse_sessions(&self) -> Vec<DiscoveredSession> {
        let mut found = Vec::new();
        // Open Muse sessions the person started, delivered to through a
        // probe-owned courier. On by default (`AGENT_RELAY_ENABLE_MUSE_OPEN=0`
        // turns it off). A TUI is read from this probe's registry when that
        // directory exists. A `muse serve` session Paseo drives is listed
        // from that process even when this probe has no Muse directory: its
        // log is in the process's own store.
        if self.config.muse_open {
            found.extend(crate::relay::muse::discover(
                &self.config.muse,
                &*self.scans,
                self.config.uid,
                true,
                &|_| false,
            ));
        }
        found
    }

    fn pi_sessions(&self) -> Vec<DiscoveredSession> {
        let mut found = Vec::new();
        for extension in [&self.config.pi, &self.config.omp] {
            found.extend(crate::relay::pi::discover(
                extension,
                &*self.scans,
                self.config.uid,
            ));
        }
        found
    }

    fn opencode_sessions(&self) -> Vec<DiscoveredSession> {
        let mut found = Vec::new();
        if let Some(managed) = &self.managed {
            found.extend(managed.sessions_for(SessionKind::OpenCode));
        }
        // OpenCode sessions held by a process running Agent Relay's plugin,
        // which the person installs from Settings.
        if self.config.opencode_open && self.config.opencode.installed() {
            found.extend(crate::relay::opencode::discover(
                &self.config.opencode,
                &*self.scans,
                self.config.uid,
            ));
            // OpenCode windows opened before the plugin was on: listed, not
            // live, until OpenCode restarts.
            found.extend(crate::relay::opencode::needing_restart(
                &self.config.opencode,
                &*self.scans,
                self.config.uid,
            ));
        }
        found
    }

    fn devin_sessions(&self) -> Vec<DiscoveredSession> {
        let mut found = Vec::new();
        lock_held::discover_devin(&self.config, &*self.scans, &mut found);
        found
    }
}

#[cfg(all(test, unix))]
mod tests;
