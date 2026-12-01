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

/// Origin → its live registrations, oldest first: (id, configuration).
type Roots = HashMap<String, Vec<(u64, Arc<rustls::ClientConfig>)>>;

static ROOTS: Mutex<Option<Roots>> = Mutex::new(None);
static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Withdraws its own trust when dropped. The most recent live
/// registration for an origin is the one in force; an older one comes back
/// into force when a newer one is dropped.
#[must_use]
pub struct Registration {
    origin: String,
    id: u64,
}

impl Drop for Registration {
    fn drop(&mut self) {
        if let Some(roots) = ROOTS.lock().unwrap().as_mut() {
            if let Some(live) = roots.get_mut(&self.origin) {
                live.retain(|(id, _)| *id != self.id);
                if live.is_empty() {
                    roots.remove(&self.origin);
                }
            }
        }
    }
}

/// Clients for exactly `origin` trust `ca_der` (and only it) while the
/// returned registration lives. Dropping it affects only clients built
/// afterwards: a client already built keeps the configuration it copied.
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
    // The same normalization as the lookup: an HTTPS URL's parsed origin
    // (`https://h:443` and `https://h` are one origin).
    let origin = normalized(origin).expect("an HTTPS test origin");
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    ROOTS
        .lock()
        .unwrap()
        .get_or_insert_with(HashMap::new)
        .entry(origin.clone())
        .or_default()
        .push((id, Arc::new(config)));
    Registration { origin, id }
}

/// The test configuration for a client of `base_url`, when its origin is a
/// registered fake's.
pub(crate) fn for_origin(base_url: &str) -> Option<Arc<rustls::ClientConfig>> {
    let origin = normalized(base_url)?;
    ROOTS
        .lock()
        .unwrap()
        .as_ref()?
        .get(&origin)?
        .last()
        .map(|(_, config)| config.clone())
}

/// An HTTPS URL's origin, as the url crate serializes it.
fn normalized(url: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    (url.scheme() == "https").then(|| url.origin().ascii_serialization())
}

#[cfg(test)]
mod tests {
    #[test]
    fn each_live_registration_keeps_its_trust_whichever_drops_first() {
        use std::sync::Arc;
        let a: &[u8] = include_bytes!("../../tests/fixtures/op-sender-tls/ca.der");
        let b: &[u8] = include_bytes!("../../tests/fixtures/op-sender-tls/ca-b.der");
        let origin = "https://127.0.0.1:1";
        let same = |left: &Arc<rustls::ClientConfig>, right: &Arc<rustls::ClientConfig>| {
            Arc::ptr_eq(left, right)
        };
        // Older dropped first: the newer stays in force.
        let older = super::trust(origin, a);
        let older_config = super::for_origin(origin).unwrap();
        let newer = super::trust(origin, b);
        let newer_config = super::for_origin(origin).unwrap();
        assert!(!same(&older_config, &newer_config));
        drop(older);
        assert!(same(&super::for_origin(origin).unwrap(), &newer_config));
        drop(newer);
        assert!(super::for_origin(origin).is_none());
        // Newer dropped first: the older comes back into force.
        let older = super::trust(origin, a);
        let older_config = super::for_origin(origin).unwrap();
        let newer = super::trust(origin, b);
        drop(newer);
        assert!(same(&super::for_origin(origin).unwrap(), &older_config));
        drop(older);
        assert!(super::for_origin(origin).is_none());
    }

    #[test]
    fn registration_and_lookup_normalize_the_same_origin() {
        let ca: &[u8] = include_bytes!("../../tests/fixtures/op-sender-tls/ca.der");
        let explicit = super::trust("https://127.0.0.1:443", ca);
        assert!(super::for_origin("https://127.0.0.1").is_some());
        assert!(super::for_origin("https://127.0.0.1:443/").is_some());
        drop(explicit);
        let _distinct = super::trust("https://127.0.0.1:8443/", ca);
        assert!(super::for_origin("https://127.0.0.1:8443").is_some());
        assert!(super::for_origin("https://127.0.0.1").is_none());
    }
}
