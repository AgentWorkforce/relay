use super::date_fields::null_as_default;
use super::{is_uuid, random_uuid, Target};
use crate::relay::workspace::Secret;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The signed-in account's Relaycast workspace.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudWorkspace {
    pub key: Secret,
    #[serde(rename = "baseURL", default, deserialize_with = "null_as_default")]
    pub base_url: String,
    /// The Relaycast workspace id (`rw_…`).
    #[serde(
        rename = "workspaceID",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub workspace_id: Option<String>,
    /// The Agent Relay (Cloud) workspace chosen at sign-in.
    #[serde(
        rename = "accountWorkspaceID",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub account_workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(
        rename = "relayfileWorkspaceID",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub relayfile_workspace_id: Option<String>,
    /// The relaygate origin of a gate-only install: agents enrol there with
    /// the desktop's device token instead of the workspace key. Absent (and
    /// never written) for every other workspace.
    #[serde(
        rename = "relaygateURL",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub gate_url: Option<String>,
}

/// The Agent Relay sign-in session kept for acting later without a browser.
/// Dates stay as the ISO-8601 strings Cloud sent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudSession {
    #[serde(rename = "accessToken")]
    pub access_token: Secret,
    #[serde(
        rename = "accessTokenExpiresAt",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub access_token_expires_at: Option<String>,
    #[serde(
        rename = "refreshToken",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub refresh_token: Option<Secret>,
    #[serde(
        rename = "refreshTokenExpiresAt",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub refresh_token_expires_at: Option<String>,
    #[serde(rename = "siteURL")]
    pub site_url: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CleanupKind {
    Channel,
    Agent,
}

/// An agent whose session was archived, so it left the relay: kept so the
/// person can see where an agent went after its name was released.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchivedSession {
    pub name: String,
    pub address: String,
    pub target: Target,
    #[serde(default)]
    pub title: String,
    /// ISO-8601, seconds precision.
    #[serde(rename = "archivedAt")]
    pub archived_at: String,
}

/// A Relaycast leftover whose removal failed, retried until it is gone.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PendingCleanup {
    /// A rollback may remove only this exact remote agent, never a later
    /// registration that reuses its name. Absent on legacy name cleanups.
    #[serde(rename = "agentID", default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    pub kind: CleanupKind,
    pub name: String,
    #[serde(rename = "baseURL")]
    pub base_url: String,
    #[serde(rename = "workspaceKey")]
    pub workspace_key: Secret,
}

/// A Cloud reconciliation that must survive sign-out, a workspace switch,
/// or the daemon stopping. The credential is retained only until Cloud has
/// accepted the empty identity set, then it is revoked when requested and
/// the record is removed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopIdentityClear {
    #[serde(rename = "requestID", default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(rename = "workspaceID")]
    pub workspace_id: String,
    #[serde(rename = "sourceID")]
    pub source_id: String,
    pub session: CloudSession,
    #[serde(rename = "revokeAfter")]
    pub revoke_after: bool,
}

impl DesktopIdentityClear {
    pub fn new(
        workspace_id: String,
        source_id: String,
        session: CloudSession,
        revoke_after: bool,
    ) -> DesktopIdentityClear {
        DesktopIdentityClear {
            request_id: Some(random_uuid()),
            workspace_id,
            source_id,
            session,
            revoke_after,
        }
    }

    /// Records written before request IDs existed get one deterministic
    /// identity, so two app processes cannot fork one cleanup during load.
    pub(super) fn normalized(&self) -> DesktopIdentityClear {
        if self.request_id.as_deref().is_some_and(is_uuid) {
            return self.clone();
        }
        let fields = [
            "desktop-identity-clear-v1",
            &self.workspace_id,
            &self.source_id,
            if self.revoke_after { "1" } else { "0" },
        ];
        let material = fields
            .iter()
            .map(|field| format!("{}:{field}", field.len()))
            .collect::<String>();
        let digest = Sha256::digest(material.as_bytes());
        let mut bytes = [0u8; 16];
        for (dst, src) in bytes.iter_mut().zip(digest.iter()) {
            *dst = *src;
        }
        // RFC 9562 version 8: an application-defined UUID with the standard
        // variant, carrying this deterministic SHA-256 prefix.
        bytes[6] = (bytes[6] & 0x0f) | 0x80;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        let request_id = format!(
            "{}-{}-{}-{}-{}",
            &hex[0..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..32]
        );
        DesktopIdentityClear {
            request_id: Some(request_id),
            ..self.clone()
        }
    }
}

/// The agent this computer sends test messages as, per workspace key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestSender {
    pub name: String,
    pub token: Secret,
}
