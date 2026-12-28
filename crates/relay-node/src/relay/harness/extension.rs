//! Trusted, statically linked extensions installed by a host before creating
//! any cores. Identities are fixed for the process, including during recovery.
use super::{sessions::SessionFacet, Descriptor, HarnessAdapter, HarnessContext, HarnessId};
use crate::relay::store::{SessionKind, Target};
use std::sync::{Arc, OnceLock};

pub struct Extension {
    descriptor: Descriptor,
    pub(super) build: fn(&HarnessContext, &'static Descriptor) -> Arc<dyn HarnessAdapter>,
    pub(super) sessions: &'static dyn SessionFacet,
}

impl Extension {
    pub const fn new(
        name: &'static str,
        label: &'static str,
        build: fn(&HarnessContext, &'static Descriptor) -> Arc<dyn HarnessAdapter>,
        sessions: &'static dyn SessionFacet,
    ) -> Self {
        Self {
            descriptor: Descriptor {
                id: HarnessId(name),
                label,
                full_access: None,
                billing: false,
            },
            build,
            sessions,
        }
    }

    pub(super) fn descriptor(&self) -> &Descriptor {
        &self.descriptor
    }
}

static EXTENSIONS: OnceLock<&'static [Extension]> = OnceLock::new();

pub(crate) fn installed() -> &'static [Extension] {
    EXTENSIONS.get().copied().unwrap_or_default()
}

/// Install once, before constructing a Registry, settings, store or core.
/// Only compiled-in, trusted code belongs here. No library paths or RPC input.
pub fn install(extensions: &'static [Extension]) -> Result<(), &'static str> {
    let mut names = std::collections::HashSet::new();
    for extension in extensions {
        let name = extension.descriptor.id.name();
        if !valid_name(name) || extension.descriptor.label.trim().is_empty() || !names.insert(name)
        {
            return Err("reserved, invalid or duplicate harness id or empty label");
        }
    }
    EXTENSIONS
        .set(extensions)
        .map_err(|_| "harness extensions already installed")
}

pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name.as_bytes()[0].is_ascii_lowercase()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !matches!(
            name,
            "unknown" | "external" | "report" | "cursor" | "muse" | "claude"
        )
        && !super::builtins().any(|b| b.descriptor.id.name() == name)
        && serde_json::from_value::<SessionKind>(serde_json::Value::String(name.into())).is_err()
}

pub(crate) fn valid_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        && !matches!(id, "." | "..")
}

pub(crate) fn owner(target: &Target) -> Option<HarnessId> {
    if target.kind != SessionKind::External {
        return None;
    }
    let (name, id) = target.id.split_once(':')?;
    if !valid_id(id) {
        return None;
    }
    installed()
        .iter()
        .map(|e| e.descriptor.id)
        .find(|h| h.name() == name)
}

impl HarnessId {
    /// Construct an external target within this installed adapter's namespace.
    pub fn target(self, native: &str) -> Option<Target> {
        (self.is_extension() && valid_id(native))
            .then(|| Target::new(SessionKind::External, format!("{}:{native}", self.name())))
    }

    pub fn native_id(self, target: &Target) -> Option<&str> {
        if owner(target)? != self {
            return None;
        }
        Some(target.id.split_once(':')?.1)
    }

    pub(crate) fn is_extension(self) -> bool {
        installed().iter().any(|e| e.descriptor.id == self)
    }

    pub(crate) fn allows(self, target: &Target) -> bool {
        if target.kind == SessionKind::External {
            owner(target) == Some(self)
        } else {
            !self.is_extension()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn extension_names_are_disjoint_and_registration_is_explicit() {
        for name in [
            "",
            "Foo",
            "a:b",
            "..",
            "report",
            "external",
            "codex",
            "claude",
            "claude-terminal",
            "grok-open",
            "pi",
            "opencode",
            "droid",
            "agy",
            "cursor",
        ] {
            assert!(!valid_name(name), "{name}");
        }
        assert!(valid_name("foo-2"));
        assert!(HarnessId::from_name("foo-2").is_none());
        assert!(!Target::new(SessionKind::External, "foo-2:s1").is_valid());
        assert!(!Target::new(SessionKind::External, "report:foo-2:s1").is_valid());
        assert!(super::super::codex::ID.target("s1").is_none());
    }
}
