//! Example OxiCloud plugin — ABI v0 (M0 walking skeleton).
//!
//! The default build is the well-behaved "hello" plugin. It exports one handler
//! per event it subscribes to — `on_file_uploaded` and `on_user_login` — each of
//! which reads the event metadata, calls the host `log` function (the only
//! authority a plugin has), and returns `{"ok": true}`.
//!
//! Cargo features select the variants the host's tests load:
//! - `panic` / `sleep` / `net` — make `on_file_uploaded` misbehave (failure
//!   isolation, timeout, network-denial tests);
//! - `wrong_abi` — `abi_version` returns 1 (load-rejection test);
//! - `omit_login` — drops the `on_user_login` export (missing-export test).
//!
//! See `scripts/build-plugin-hello.sh`.

use extism_pdk::*;

/// The one host function OxiCloud exposes, imported from its namespaced module.
#[host_fn("oxicloud:host:v0")]
extern "ExtismHost" {
    fn log(level: String, message: String);
}

/// Required export: which ABI this plugin was built against. The host rejects
/// the plugin at load if it does not speak it.
#[cfg(not(any(feature = "wrong_abi", feature = "calls")))]
#[plugin_fn]
pub fn abi_version() -> FnResult<u32> {
    Ok(0)
}

/// `calls` variant: ABI v1, the host-call ABI.
#[cfg(feature = "calls")]
#[plugin_fn]
pub fn abi_version() -> FnResult<u32> {
    Ok(enoiko_plugin_sdk::ABI)
}

/// `wrong_abi` variant: claim an ABI the host does not speak.
#[cfg(feature = "wrong_abi")]
#[plugin_fn]
pub fn abi_version() -> FnResult<u32> {
    Ok(99)
}

/// Handler for the `file.uploaded` event.
///
/// `#[plugin_fn]` rewrites the fn signature, so an outer `#[allow]` doesn't
/// reach the inner scope where `input` is bound — hence the `_` prefix on the
/// parameter. The well-behaved tail rebinds it as `input` locally.
#[plugin_fn]
pub fn on_file_uploaded(_input: String) -> FnResult<String> {
    // --- misbehaving variants (compiled in only under their feature) ---------
    #[cfg(feature = "panic")]
    panic!("intentional panic: exercises host failure isolation");

    #[cfg(feature = "sleep")]
    {
        // Busy-loop forever; the host's wall-clock timeout must cancel us.
        let mut spin: u64 = 0;
        loop {
            spin = spin.wrapping_add(1);
            std::hint::black_box(spin);
        }
    }

    // The well-behaved tail is unreachable under the diverging variants above;
    // gate it so the compiler doesn't flag input/tail as unused/dead.
    #[cfg(feature = "calls")]
    return calls::on_file_uploaded(&_input);

    #[cfg(not(any(feature = "panic", feature = "sleep", feature = "calls")))]
    {
        let input = _input;

        #[cfg(feature = "net")]
        {
            // Attempt an outbound HTTP call. The host grants no `allowed_hosts`,
            // so Extism denies this before any socket is opened
            // (offline-deterministic) and the error propagates out.
            let req = HttpRequest::new("https://example.com/");
            let _ = http::request::<()>(&req, None)?;
        }

        let ev: serde_json::Value = serde_json::from_str(&input)?;
        let path = ev["payload"]["path"].as_str().unwrap_or("<unknown>");
        let size = ev["payload"]["size"].as_u64().unwrap_or(0);

        unsafe {
            log(
                "info".to_string(),
                format!("hello plugin saw upload: {path} ({size} bytes)"),
            )?;
        }
        Ok(serde_json::json!({ "ok": true }).to_string())
    }
}

/// Handler for the `user.login` event. Dropped by the `omit_login` variant so
/// the host's missing-export validation has something to reject.
#[cfg(not(feature = "omit_login"))]
#[plugin_fn]
pub fn on_user_login(input: String) -> FnResult<String> {
    let ev: serde_json::Value = serde_json::from_str(&input)?;
    let user_id = ev["payload"]["user_id"].as_str().unwrap_or("<unknown>");
    let first_login = ev["payload"]["first_login"].as_bool().unwrap_or(false);

    unsafe {
        log(
            "info".to_string(),
            format!("hello plugin saw login: user {user_id} (first_login={first_login})"),
        )?;
    }
    Ok(serde_json::json!({ "ok": true }).to_string())
}

/// The `calls` variant: exercises every host call the test suite pins.
#[cfg(feature = "calls")]
mod calls {
    use enoiko_plugin_sdk::{self as sdk, CallState, Key, WaitMode};
    use extism_pdk::*;

    fn fail(msg: String) -> FnResult<String> {
        sdk::log_line("error", &msg);
        Ok(serde_json::json!({ "ok": false, "error": msg }).to_string())
    }

    pub fn on_file_uploaded(input: &str) -> FnResult<String> {
        let ev: serde_json::Value = serde_json::from_str(input)?;
        let invocation = ev["context"]["invocation_id"].as_str().unwrap_or("none");

        // 1. A read-only call, the sync way.
        let echoed = match sdk::call_sync("test.echo", serde_json::json!({ "n": 42 }), None, 5000) {
            Ok(v) => v,
            Err(e) => return fail(format!("echo: {e}")),
        };
        if echoed["n"] != 42 {
            return fail(format!("echo returned {echoed}"));
        }
        sdk::log_line("info", "echo returned 42");

        // 2. A mutating call needs a key; the same key again is the same call.
        let key = Key(format!("sleep:{invocation}"));
        let args = serde_json::json!({ "ms": 20 });
        let first = match sdk::call("test.sleep", args.clone(), Some(&key)) {
            Ok(id) => id,
            Err(e) => return fail(format!("sleep: {e}")),
        };
        let again = match sdk::call("test.sleep", args, Some(&key)) {
            Ok(id) => id,
            Err(e) => return fail(format!("sleep again: {e}")),
        };
        if first != again {
            return fail("an idempotency key made two calls".to_string());
        }
        // ...and with different arguments it is refused.
        match sdk::call("test.sleep", serde_json::json!({ "ms": 21 }), Some(&key)) {
            Err(e) if e.code == "idempotency_conflict" => {}
            other => return fail(format!("expected idempotency_conflict, got {other:?}")),
        }

        // 3. Wait for it.
        match sdk::call_wait(std::slice::from_ref(&first), WaitMode::All, 5000) {
            Ok(states) if matches!(states[0], CallState::Done { .. }) => {}
            other => return fail(format!("wait: {other:?}")),
        }
        sdk::log_line("info", "sleep finished");

        // 4. Ask to be woken when another call finishes.
        let later = match sdk::call("test.echo", serde_json::json!({ "n": 7 }), None) {
            Ok(id) => id,
            Err(e) => return fail(format!("echo for wake: {e}")),
        };
        if let Err(e) = sdk::wake_on(&later, 70, Some("echo-7")) {
            return fail(format!("wake_on: {e}"));
        }
        Ok(serde_json::json!({ "ok": true }).to_string())
    }

    /// The wake-up `wake_on` asked for.
    #[plugin_fn]
    pub fn on_plugin_call_completed(input: String) -> FnResult<String> {
        let ev: serde_json::Value = serde_json::from_str(&input)?;
        let p = &ev["payload"];
        sdk::log_line(
            "info",
            &format!(
                "woken: tag={} state={} n={}",
                p["tag"].as_str().unwrap_or("-"),
                p["state"].as_str().unwrap_or("-"),
                p["result"]["n"]
            ),
        );
        Ok(serde_json::json!({ "ok": p["state"] == "done" && p["tag"] == "echo-7" }).to_string())
    }
}
