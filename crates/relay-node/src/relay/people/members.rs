//! Workspace people decoded from Agent Relay Cloud's `/members` response.

use crate::relay::cloud_session::CloudAccess;
use crate::relay::protocol::{ErrorKind, RpcError};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// An opaque, stable join key for a person on the roster.
pub fn identity_hash(identifier: &str) -> String {
    Sha256::digest(identifier.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The account's own avatar when it is https, otherwise the standard
/// Gravatar for the email.
pub fn avatar_url(account_avatar: Option<&str>, email: Option<&str>, size: u32) -> Option<String> {
    let direct = account_avatar.map(str::trim).unwrap_or_default();
    if direct.starts_with("https://") {
        return Some(direct.into());
    }
    let email = email
        .map(|e| e.trim().to_lowercase())
        .filter(|e| !e.is_empty())?;
    let digest = md5_hex(email.as_bytes());
    Some(format!(
        "https://www.gravatar.com/avatar/{digest}?d=identicon&s={}",
        size.clamp(16, 512)
    ))
}

/// A workspace member, as `people.list` reports them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, schemars::JsonSchema, Deserialize)]
pub struct WorkspacePerson {
    pub name: String,
    pub avatar_url: Option<String>,
    pub identity_hash: String,
    /// The signed-in person.
    pub is_self: bool,
}

/// A Cloud member: the person plus what Cloud's access API addresses
/// them by. Never sent over the bridge as is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
    pub user_id: String,
    pub person: WorkspacePerson,
    /// Cloud's role, lowercased (`owner`, `member`, …).
    pub role: String,
    pub joined_at_ms: Option<i64>,
}

/// One entry of Cloud's `members`; `None` without a user id.
pub fn decode_member(member: &Value, self_user_id: Option<&str>) -> Option<Member> {
    let user_id = member["userId"].as_str().filter(|id| !id.is_empty())?;
    let field = |key: &str| {
        member[key]
            .as_str()
            .map(str::trim)
            .filter(|v| !v.is_empty())
    };
    let name = field("name").or(field("email")).unwrap_or(user_id);
    Some(Member {
        user_id: user_id.into(),
        person: WorkspacePerson {
            name: name.into(),
            avatar_url: avatar_url(field("avatarUrl"), field("email"), 96),
            identity_hash: identity_hash(user_id),
            is_self: self_user_id == Some(user_id),
        },
        role: field("role").unwrap_or_default().to_lowercase(),
        joined_at_ms: field("joinedAt")
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
            .map(|d| d.timestamp_millis()),
    })
}

/// Cloud's `{"members": [...]}`; a member without a user id is skipped.
pub fn decode_member_list(value: &Value, self_user_id: Option<&str>) -> Vec<Member> {
    value["members"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|member| decode_member(member, self_user_id))
        .collect()
}

/// Cloud's `{"members": [...]}` as people, sorted by name.
pub fn decode_members(value: &Value, self_user_id: Option<&str>) -> Vec<WorkspacePerson> {
    let mut people: Vec<WorkspacePerson> = decode_member_list(value, self_user_id)
        .into_iter()
        .map(|member| member.person)
        .collect();
    people.sort_by_key(|person| person.name.to_lowercase());
    people
}

/// Cloud's `GET /members` body, checked to hold a member list.
pub async fn members_response(cloud: &dyn CloudAccess) -> Result<Value, RpcError> {
    let value = cloud
        .request("GET", "/members".into(), None)
        .await
        .map_err(|e| RpcError::cloud(&e))?;
    if !value["members"].is_array() {
        return Err(RpcError::new(
            ErrorKind::CloudFailed,
            "Agent Relay did not return the workspace's people.",
        ));
    }
    Ok(value)
}

/// MD5 is Gravatar's URL scheme, nothing more.
pub(super) fn md5_hex(input: &[u8]) -> String {
    use md5::{Digest as _, Md5};
    Md5::digest(input)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
