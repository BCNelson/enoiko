//! Typed wrappers for the host's actions, and the compositions a plugin
//! usually wants.
//!
//! The host's actions are generic on purpose (grants and moves,
//! `src/application/services/plugin_actions.rs`); a task like "hand this
//! drive to someone" is a composition of them, and lives here, not in the
//! host. Each composition derives its calls' keys from the one key it is
//! given, so retrying a run repeats nothing.
//!
//! The submitters ([`grants_set`], …) are async like [`crate::call`]: they
//! return a [`CallId`]. The compositions are sync: a later step depends on
//! an earlier one.

use serde::Serialize;
use serde_json::{json, Value};

use crate::{call, call_sync, CallId, HostError, Key, SyncCallError};

/// What a grant is on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Resource {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub id: String,
}

impl Resource {
    pub fn file(id: impl Into<String>) -> Self {
        Self {
            kind: "file",
            id: id.into(),
        }
    }
    pub fn folder(id: impl Into<String>) -> Self {
        Self {
            kind: "folder",
            id: id.into(),
        }
    }
    pub fn drive(id: impl Into<String>) -> Self {
        Self {
            kind: "drive",
            id: id.into(),
        }
    }
    pub fn calendar(id: impl Into<String>) -> Self {
        Self {
            kind: "calendar",
            id: id.into(),
        }
    }
    pub fn address_book(id: impl Into<String>) -> Self {
        Self {
            kind: "address_book",
            id: id.into(),
        }
    }
    pub fn playlist(id: impl Into<String>) -> Self {
        Self {
            kind: "playlist",
            id: id.into(),
        }
    }
}

/// Who holds a grant: a user or a group. Links are not grants here; they
/// are [`links_disable`] / [`links_enable`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Subject {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub id: String,
}

impl Subject {
    pub fn user(id: impl Into<String>) -> Self {
        Self {
            kind: "user",
            id: id.into(),
        }
    }
    pub fn group(id: impl Into<String>) -> Self {
        Self {
            kind: "group",
            id: id.into(),
        }
    }
}

/// The kinds a filter covers. Files, folders and drives need the
/// `:files` permissions; calendars, address books and playlists `:pim`.
pub const FILE_KINDS: &[&str] = &["file", "folder", "drive"];
pub const PIM_KINDS: &[&str] = &["calendar", "address_book", "playlist"];

fn sub(key: &Key, step: &str) -> Key {
    Key(format!("{}:{step}", key.0))
}

// ---- submitters ----------------------------------------------------------

/// Pause `user`'s public links (reversible). Needs `links.disable`.
pub fn links_disable(user: &str, key: &Key) -> Result<CallId, HostError> {
    call("links.disable", json!({ "user_id": user }), Some(key))
}

/// Restore the links [`links_disable`] paused. Needs `links.enable`.
pub fn links_enable(user: &str, key: &Key) -> Result<CallId, HostError> {
    call("links.enable", json!({ "user_id": user }), Some(key))
}

/// Give `subject` `role` (`viewer`, `commenter`, `contributor`, `editor`,
/// `owner`) on `resource`, or change it.
pub fn grants_set(
    resource: &Resource,
    subject: &Subject,
    role: &str,
    key: &Key,
) -> Result<CallId, HostError> {
    call(
        "grants.set",
        json!({ "resource": resource, "subject": subject, "role": role }),
        Some(key),
    )
}

/// Revoke `subject`'s grant on `resource`.
pub fn grants_revoke(
    resource: &Resource,
    subject: &Subject,
    key: &Key,
) -> Result<CallId, HostError> {
    call(
        "grants.revoke",
        json!({ "resource": resource, "subject": subject }),
        Some(key),
    )
}

/// Revoke what a filter matches: `{ "subject"?, "granted_by"?, "types",
/// "roles"?, "limit"?, "after"? }`. One call covers at most `limit`
/// grants; while the result's `more` is true, call again with `after` set
/// to its `next`, so grants the host kept are not matched again.
pub fn grants_revoke_matching(filter: Value, key: &Key) -> Result<CallId, HostError> {
    call("grants.revoke", json!({ "filter": filter }), Some(key))
}

/// Move everything directly in a folder or drive (`container`: `"folder"`
/// or `"drive"`) into `to`, or into a folder named `folder_name` inside it.
/// The result counts `moved` and `unchanged` (already there, as after a
/// recovered call), and lists what `failed`, with `failed_total`.
pub fn items_move_contents(
    container: &str,
    id: &str,
    to: &str,
    folder_name: Option<&str>,
    key: &Key,
) -> Result<CallId, HostError> {
    call(
        "items.move",
        json!({
            "contents_of": { "type": container, "id": id },
            "to": to,
            "folder_name": folder_name,
        }),
        Some(key),
    )
}

// ---- compositions ----------------------------------------------------------

/// Remove `user` from a shared drive. The host refuses the drive's last
/// owner.
pub fn remove_member(
    drive: &str,
    user: &str,
    key: &Key,
    timeout_ms: u64,
) -> Result<Value, SyncCallError> {
    call_sync(
        "grants.revoke",
        json!({ "resource": Resource::drive(drive), "subject": Subject::user(user) }),
        Some(key),
        timeout_ms,
    )
}

/// Hand `from`'s ownership of a shared drive to `to`: `to` becomes an
/// owner first, then `from` leaves, so the drive has an owner at every
/// step.
pub fn reassign_owner(
    drive: &str,
    from: &str,
    to: &str,
    key: &Key,
    timeout_ms: u64,
) -> Result<Value, SyncCallError> {
    let d = Resource::drive(drive);
    call_sync(
        "grants.set",
        json!({ "resource": d, "subject": Subject::user(to), "role": "owner" }),
        Some(&sub(key, "set")),
        timeout_ms,
    )?;
    call_sync(
        "grants.revoke",
        json!({ "resource": d, "subject": Subject::user(from) }),
        Some(&sub(key, "revoke")),
        timeout_ms,
    )
}

/// Revoke every file and folder grant `user` gave other users and groups,
/// page by page. Drive membership and links are left alone. Returns how
/// many were revoked and how many the host kept (each page's result says
/// why).
pub fn revoke_outgoing(
    user: &str,
    key: &Key,
    timeout_ms: u64,
) -> Result<(u64, u64), SyncCallError> {
    let (mut revoked, mut kept) = (0, 0);
    let mut after = Value::Null;
    for page in 0u32.. {
        let r = call_sync(
            "grants.revoke",
            json!({ "filter": {
                "granted_by": user,
                "types": ["file", "folder"],
                "after": after,
            } }),
            Some(&sub(key, &format!("page{page}"))),
            timeout_ms,
        )?;
        revoked += r["revoked"].as_u64().unwrap_or(0);
        kept += r["kept_total"].as_u64().unwrap_or(0);
        if r["more"] != Value::Bool(true) {
            break;
        }
        after = r["next"].clone();
    }
    Ok((revoked, kept))
}
