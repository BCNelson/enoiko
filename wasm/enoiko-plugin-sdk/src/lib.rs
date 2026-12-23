//! Guest-side SDK for Enoiko plugins, ABI v1.
//!
//! Every host call is **asynchronous**: [`call`] submits an action and returns
//! its [`CallId`] at once, and the action runs on the server, not on the
//! plugin's thread. A plugin then checks it ([`call_status`]), waits for it
//! ([`call_wait`]), or finishes its run and asks to be woken when it completes
//! ([`wake_on`], delivered as a `plugin.call_completed` event).
//!
//! [`call_sync`] and [`all`] are the sync-looking wrappers most plugins want:
//! submit, wait, unwrap.
//!
//! **Idempotency keys** make retries safe. A delivery that fails is run again
//! from the start, and the host replays nothing; a call submitted again with
//! the same [`Key`] returns the existing call instead of acting twice. Derive
//! the key from the event (`deprov:{user}:transfer`) to make a retry a no-op,
//! or make it unique per attempt to make the action repeatable. Mutating
//! actions require one.
//!
//! The wire contract is `docs/plan/plugin-actions-and-permissions.md`
//! § Host functions. Each host function takes one JSON string and returns
//! one; this crate is the typed layer over them.

pub mod actions;

use extism_pdk::Error;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The ABI version a plugin built with this SDK speaks. Export it:
///
/// ```ignore
/// #[plugin_fn]
/// pub fn abi_version() -> FnResult<u32> { Ok(enoiko_plugin_sdk::ABI) }
/// ```
pub const ABI: u32 = 1;

/// The raw imports: one JSON string in, one out.
mod raw {
    use extism_pdk::*;

    #[host_fn("oxicloud:host:v1")]
    extern "ExtismHost" {
        pub fn log(level: String, message: String);
        pub fn call(request: String) -> String;
        pub fn call_status(request: String) -> String;
        pub fn call_wait(request: String) -> String;
        pub fn call_cancel(request: String) -> String;
        pub fn wake_on(request: String) -> String;
        pub fn wake_cancel(request: String) -> String;
        pub fn settings(request: String) -> String;
    }
}

/// A submitted call, as the host identifies it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CallId(pub String);

/// An idempotency key, unique per plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key(pub String);

/// Where a call is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CallState {
    Pending,
    Running,
    Done { result: Value },
    Failed { error: CallError },
    Cancelled,
}

impl CallState {
    pub fn is_finished(&self) -> bool {
        matches!(
            self,
            CallState::Done { .. } | CallState::Failed { .. } | CallState::Cancelled
        )
    }
}

/// Why an action failed, after it was accepted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallError {
    pub code: String,
    pub message: String,
}

/// Why the host refused a request outright.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostError {
    /// `permission_denied`, `invalid_args`, `key_required`,
    /// `idempotency_conflict`, `too_many_inflight`, `not_found`,
    /// `not_subscribed`, `limit`, `unavailable`, …
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for HostError {}

/// What [`call_sync`] and [`all`] fail with.
#[derive(Debug, Clone, PartialEq)]
pub enum SyncCallError {
    /// The host refused the request.
    Host(HostError),
    /// The action ran and failed.
    Failed(CallError),
    /// The call was cancelled.
    Cancelled,
    /// The wait timed out before the call finished.
    TimedOut,
}

impl std::fmt::Display for SyncCallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SyncCallError::Host(e) => write!(f, "refused: {e}"),
            SyncCallError::Failed(e) => write!(f, "failed: {}: {}", e.code, e.message),
            SyncCallError::Cancelled => write!(f, "cancelled"),
            SyncCallError::TimedOut => write!(f, "timed out"),
        }
    }
}

impl std::error::Error for SyncCallError {}

impl From<HostError> for SyncCallError {
    fn from(e: HostError) -> Self {
        SyncCallError::Host(e)
    }
}

/// Wait for any one, or for all, of the ids.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitMode {
    Any,
    All,
}

/// Send one request to a host function and decode its reply.
fn exchange<T: for<'de> Deserialize<'de>>(
    f: unsafe fn(String) -> Result<String, Error>,
    request: Value,
) -> Result<T, HostError> {
    let reply = unsafe { f(request.to_string()) }.map_err(|e| HostError {
        code: "host_call_failed".into(),
        message: e.to_string(),
    })?;
    let v: Value = serde_json::from_str(&reply).map_err(|e| HostError {
        code: "bad_reply".into(),
        message: e.to_string(),
    })?;
    if let Some(err) = v.get("error") {
        return Err(serde_json::from_value(err.clone()).unwrap_or(HostError {
            code: "bad_reply".into(),
            message: err.to_string(),
        }));
    }
    serde_json::from_value(v).map_err(|e| HostError {
        code: "bad_reply".into(),
        message: e.to_string(),
    })
}

/// Log a line to the plugin's log (`debug` / `info` / `warn` / `error`).
pub fn log_line(level: &str, message: &str) {
    let _ = unsafe { raw::log(level.to_string(), message.to_string()) };
}

/// Submit `action` with `args`. Returns at once with the call's id; the action
/// runs on the host. `key` is required for mutating actions.
pub fn call(action: &str, args: Value, key: Option<&Key>) -> Result<CallId, HostError> {
    #[derive(Deserialize)]
    struct Reply {
        call_id: CallId,
    }
    let r: Reply = exchange(
        raw::call,
        serde_json::json!({
            "action": action,
            "args": args,
            "key": key.map(|k| k.0.clone()),
        }),
    )?;
    Ok(r.call_id)
}

/// The call's current state, without waiting.
pub fn call_status(id: &CallId) -> Result<CallState, HostError> {
    exchange(raw::call_status, serde_json::json!({ "call_id": id }))
}

/// Block until `mode` is satisfied for `ids` or `timeout_ms` passes, and
/// return every call's state. Waiting costs no fuel, but it counts against
/// the run's wall-clock limit, which also caps the timeout.
pub fn call_wait(
    ids: &[CallId],
    mode: WaitMode,
    timeout_ms: u64,
) -> Result<Vec<CallState>, HostError> {
    #[derive(Deserialize)]
    struct Reply {
        states: Vec<CallState>,
    }
    let r: Reply = exchange(
        raw::call_wait,
        serde_json::json!({ "ids": ids, "mode": mode, "timeout_ms": timeout_ms }),
    )?;
    Ok(r.states)
}

/// Cancel a call that has not started. Returns whether it was cancelled.
pub fn call_cancel(id: &CallId) -> Result<bool, HostError> {
    #[derive(Deserialize)]
    struct Reply {
        cancelled: bool,
    }
    let r: Reply = exchange(raw::call_cancel, serde_json::json!({ "call_id": id }))?;
    Ok(r.cancelled)
}

/// When `id` finishes, queue a `plugin.call_completed` run at `priority`
/// (0..=100), carrying `tag`. If it already finished, the run is queued now.
/// The plugin must subscribe to `plugin.call_completed`.
pub fn wake_on(id: &CallId, priority: u8, tag: Option<&str>) -> Result<(), HostError> {
    let _: Value = exchange(
        raw::wake_on,
        serde_json::json!({ "call_id": id, "priority": priority, "tag": tag }),
    )?;
    Ok(())
}

/// Drop a wake-up that has not been queued yet. Returns whether one was.
pub fn wake_cancel(id: &CallId) -> Result<bool, HostError> {
    #[derive(Deserialize)]
    struct Reply {
        cancelled: bool,
    }
    let r: Reply = exchange(raw::wake_cancel, serde_json::json!({ "call_id": id }))?;
    Ok(r.cancelled)
}

/// The plugin's settings, as the admin set them in the form its manifest's
/// `[settings]` describes: every declared key, with the stored value, else
/// the default, else `null`. Fixed for the run: an admin's edit applies
/// from the next run. Needs no permission.
pub fn settings() -> Result<serde_json::Map<String, Value>, HostError> {
    exchange(raw::settings, serde_json::json!({}))
}

/// The plugin's settings decoded into `T` (a struct mirroring `[settings]`).
pub fn settings_as<T: serde::de::DeserializeOwned>() -> Result<T, HostError> {
    let map = settings()?;
    serde_json::from_value(Value::Object(map)).map_err(|e| HostError {
        code: "bad_settings".to_string(),
        message: e.to_string(),
    })
}

/// Submit, wait, unwrap: the sync-looking call.
pub fn call_sync(
    action: &str,
    args: Value,
    key: Option<&Key>,
    timeout_ms: u64,
) -> Result<Value, SyncCallError> {
    let id = call(action, args, key)?;
    let mut results = all(&[id], timeout_ms)?;
    Ok(results.remove(0))
}

/// Wait for every call in `ids` and return their results in order: the
/// parallel form of [`call_sync`].
pub fn all(ids: &[CallId], timeout_ms: u64) -> Result<Vec<Value>, SyncCallError> {
    let states = call_wait(ids, WaitMode::All, timeout_ms)?;
    states
        .into_iter()
        .map(|s| match s {
            CallState::Done { result } => Ok(result),
            CallState::Failed { error } => Err(SyncCallError::Failed(error)),
            CallState::Cancelled => Err(SyncCallError::Cancelled),
            CallState::Pending | CallState::Running => Err(SyncCallError::TimedOut),
        })
        .collect()
}
