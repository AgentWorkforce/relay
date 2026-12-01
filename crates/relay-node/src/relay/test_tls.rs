//! Tests only (`cfg(test)`: absent from every non-test build, whatever its
//! features): a local HTTPS fake's own CA, trusted by clients for exactly
//! that fake's origin.
//!
//! A fake registers its origin (`https://127.0.0.1:<its port>`) with its CA
//! and deregisters it when dropped ([`Registration`]). A protected OP client
//! or a guarded SDK transport built for that exact origin then trusts that
//! CA and nothing else; a client for any other origin, and the shared
//! platform configuration, are unchanged. Certificate and hostname checks
//! are rustls's own.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Origin → (the registration that set it, its configuration).
type Roots = HashMap<String, (u64, Arc<rustls::ClientConfig>)>;

static ROOTS: Mutex<Option<Roots>> = Mutex::new(None);
static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Deregisters its origin when dropped, unless a later registration for
/// the same origin replaced it (that one is left alone).
#[must_use]
pub struct Registration {
    origin: String,
    id: u64,
}

impl Drop for Registration {
    fn drop(&mut self) {
        if let Some(roots) = ROOTS.lock().unwrap().as_mut() {
            if roots
                .get(&self.origin)
                .is_some_and(|(id, _)| *id == self.id)
            {
                roots.remove(&self.origin);
            }
        }
    }
}

/// Clients for exactly `origin` trust `ca_der` (and only it) while the
/// returned registration lives.
pub fn trust(origin: &str, ca_der: &[u8]) -> Registration {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(rustls::pki_types::CertificateDer::from(ca_der.to_vec()))
        .expect("a test CA");
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("TLS versions")
    .with_root_certificates(roots)
    .with_no_client_auth();
    let origin = origin.trim_end_matches('/').to_string();
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    ROOTS
        .lock()
        .unwrap()
        .get_or_insert_with(HashMap::new)
        .insert(origin.clone(), (id, Arc::new(config)));
    Registration { origin, id }
}

/// The test configuration for a client of `base_url`, when its origin is a
/// registered fake's.
pub(crate) fn for_origin(base_url: &str) -> Option<Arc<rustls::ClientConfig>> {
    let url = url::Url::parse(base_url).ok()?;
    let origin = url.origin().ascii_serialization();
    ROOTS
        .lock()
        .unwrap()
        .as_ref()?
        .get(&origin)
        .map(|(_, config)| config.clone())
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_older_registration_never_withdraws_a_newer_one() {
        let ca: &[u8] = include_bytes!("../../tests/fixtures/op-sender-tls/ca.der");
        let origin = "https://127.0.0.1:1";
        let first = super::trust(origin, ca);
        let second = super::trust(origin, ca);
        drop(first);
        assert!(super::for_origin(origin).is_some(), "the newer one stays");
        drop(second);
        assert!(super::for_origin(origin).is_none());
    }
}
