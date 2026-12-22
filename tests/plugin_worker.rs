//! The plugin worker, end to end: real `enoiko plugin-worker` processes,
//! started by the real supervisor, running the committed `.wasm` fixtures.
//!
//! This lives in `tests/` because only an integration test gets the server
//! binary (`CARGO_BIN_EXE_enoiko`); a unit-test binary has no worker entry
//! point to spawn.
//!
//! **This file pins the seccomp allowlist.** Every fixture runs under the full
//! sandbox here, so a dependency upgrade (wasmtime, Extism, std) that starts
//! making a syscall the allowlist lacks fails these tests with "killed by the
//! seccomp filter" in CI — instead of failing every plugin in production.
#![cfg(all(feature = "plugins", feature = "test_utils", target_os = "linux"))]

use std::collections::HashMap;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use oxicloud::common::config::PluginConfig;
use oxicloud::infrastructure::services::plugins::executor::PluginExecutor;
use oxicloud::infrastructure::services::plugins::runtime::{
    HostBridge, InvokeOutcome, NoHost, host_error,
};
use oxicloud::infrastructure::services::plugins::worker::supervisor::{
    WorkerExecutor, probe_sandbox,
};

const SIGSYS: i32 = 31;

fn exe() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_enoiko"))
}

fn cfg() -> PluginConfig {
    PluginConfig {
        worker_exe: Some(exe()),
        ..PluginConfig::default()
    }
}

fn fixture(name: &str) -> Vec<u8> {
    let path = format!(
        "{}/tests/fixtures/plugins/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read(&path).unwrap_or_else(|e| panic!("missing fixture {path}: {e}"))
}

fn upload_input() -> String {
    serde_json::json!({
        "abi": 0,
        "event": "file.uploaded",
        "context": {"plugin_id": "com.example.hello", "user_id": "u", "invocation_id": "inv"},
        "payload": {"path": "/a.jpg", "size": 1, "mime": "image/jpeg"}
    })
    .to_string()
}

fn executor(wasm: &str) -> WorkerExecutor {
    WorkerExecutor::new("com.example.test", fixture(wasm), &cfg())
}

fn no_host() -> Arc<dyn HostBridge> {
    Arc::new(NoHost)
}

/// An in-memory stand-in for the server's call service: enough semantics
/// (ids, idempotency keys, instant completion) for `calls.wasm` to run its
/// whole script, so the test pins the frame flow through a REAL sandboxed
/// worker. The real semantics are pinned against Postgres in
/// `host_calls_test.rs`.
#[derive(Default)]
struct FakeHost {
    seen: Mutex<Vec<String>>,
    calls: Mutex<HashMap<String, serde_json::Value>>,
    keys: Mutex<HashMap<String, (String, serde_json::Value)>>,
    wakes: Mutex<Vec<serde_json::Value>>,
}

impl HostBridge for FakeHost {
    fn host_call(&self, op: &str, request: &str) -> String {
        self.seen.lock().unwrap().push(op.to_string());
        let req: serde_json::Value = serde_json::from_str(request).unwrap();
        match op {
            "call" => {
                let args = req["args"].clone();
                if let Some(key) = req["key"].as_str()
                    && let Some((id, prev)) = self.keys.lock().unwrap().get(key)
                {
                    return if *prev == args {
                        serde_json::json!({ "call_id": id }).to_string()
                    } else {
                        host_error("idempotency_conflict", "different request")
                    };
                }
                let id = format!("c{}", self.calls.lock().unwrap().len());
                self.calls.lock().unwrap().insert(id.clone(), args.clone());
                if let Some(key) = req["key"].as_str() {
                    self.keys
                        .lock()
                        .unwrap()
                        .insert(key.into(), (id.clone(), args));
                }
                serde_json::json!({ "call_id": id }).to_string()
            }
            "call_wait" => {
                let calls = self.calls.lock().unwrap();
                let states: Vec<_> = req["ids"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|id| serde_json::json!({ "state": "done", "result": calls[id.as_str().unwrap()] }))
                    .collect();
                serde_json::json!({ "states": states }).to_string()
            }
            "wake_on" => {
                self.wakes.lock().unwrap().push(req);
                "{}".to_string()
            }
            other => host_error("unknown_op", other),
        }
    }
}

fn upload_export() -> Vec<String> {
    vec!["on_file_uploaded".to_string()]
}

#[test]
fn the_sandbox_is_complete_on_this_platform() {
    // CI runs on Linux with Landlock; a regression in any layer (an env var
    // leaking through, Landlock not enforced, seccomp failing to install)
    // makes plugins fail closed in production, so pin every layer here.
    let report = probe_sandbox(&cfg()).expect("worker starts");
    assert!(report.env_empty, "{report:?}");
    assert!(report.fds_closed, "{report:?}");
    assert!(report.parent_death_signal, "{report:?}");
    assert!(report.rlimits, "{report:?}");
    assert!(report.no_new_privs, "{report:?}");
    assert!(report.capabilities_dropped, "{report:?}");
    assert!(report.landlock, "{report:?}");
    assert!(report.seccomp, "{report:?}");
    assert!(report.is_complete(), "{}", report.summary());
}

#[test]
fn hello_runs_in_a_worker_and_its_logs_come_back() {
    let ex = executor("hello.wasm");
    assert_eq!(
        ex.check_loadable(&cfg(), &upload_export()),
        InvokeOutcome::Ok
    );
    // Twice: the second reuses the warm worker the first returned to the pool.
    for _ in 0..2 {
        let result = ex.invoke(
            &cfg(),
            "on_file_uploaded",
            "inv",
            &upload_input(),
            no_host(),
        );
        assert_eq!(result.outcome, InvokeOutcome::Ok);
        assert!(!result.logs.is_empty(), "hello logs its input");
    }
}

#[test]
fn a_missing_export_is_reported_by_the_worker() {
    let ex = executor("omit_login.wasm");
    let outcome = ex.check_loadable(&cfg(), &["on_user_login".to_string()]);
    assert!(
        matches!(outcome, InvokeOutcome::MissingExport(_)),
        "{outcome:?}"
    );
}

#[test]
fn wrong_abi_is_refused_by_the_worker() {
    let ex = executor("wrong_abi.wasm");
    let outcome = ex.check_loadable(&cfg(), &[]);
    assert!(
        matches!(outcome, InvokeOutcome::AbiMismatch { .. }),
        "{outcome:?}"
    );
}

#[test]
fn a_trap_is_contained_and_the_worker_survives_it() {
    let ex = executor("panic.wasm");
    assert_eq!(
        ex.check_loadable(&cfg(), &upload_export()),
        InvokeOutcome::Ok
    );
    for _ in 0..2 {
        let r = ex.invoke(
            &cfg(),
            "on_file_uploaded",
            "inv",
            &upload_input(),
            no_host(),
        );
        assert!(
            matches!(r.outcome, InvokeOutcome::Trap(_)),
            "{:?}",
            r.outcome
        );
    }
}

#[test]
fn a_spinning_plugin_times_out_inside_the_worker() {
    // Extism's timeout thread is the one part of the worker that needs
    // `clone`; this pins that thread creation survives the seccomp filter.
    // Fuel to spare, so the clock is what stops it.
    let cfg = PluginConfig {
        run_fuel: u64::MAX / 2,
        ..cfg()
    };
    let ex = WorkerExecutor::new("com.example.test", fixture("sleep.wasm"), &cfg);
    assert_eq!(ex.check_loadable(&cfg, &upload_export()), InvokeOutcome::Ok);
    let start = Instant::now();
    let r = ex.invoke(&cfg, "on_file_uploaded", "inv", &upload_input(), no_host());
    assert_eq!(r.outcome, InvokeOutcome::Timeout);
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "{:?}",
        start.elapsed()
    );
}

#[test]
fn network_is_denied_without_killing_the_worker() {
    let ex = executor("net.wasm");
    assert_eq!(
        ex.check_loadable(&cfg(), &upload_export()),
        InvokeOutcome::Ok
    );
    let r = ex.invoke(
        &cfg(),
        "on_file_uploaded",
        "inv",
        &upload_input(),
        no_host(),
    );
    // Extism refuses the call (no `allowed_hosts`) and the plugin traps on
    // the error: a contained failure, not a dead worker.
    assert!(
        !r.outcome.is_ok() && !matches!(r.outcome, InvokeOutcome::WorkerFailed(_)),
        "denied by Extism, not by a dead worker: {:?}",
        r.outcome
    );
    // And the worker it ran in is still usable.
    let again = ex.invoke(
        &cfg(),
        "on_file_uploaded",
        "inv",
        &upload_input(),
        no_host(),
    );
    assert!(
        !matches!(again.outcome, InvokeOutcome::WorkerFailed(_)),
        "{:?}",
        again.outcome
    );
}

#[test]
fn an_evicted_worker_is_replaced_transparently() {
    let ex = executor("hello.wasm");
    assert_eq!(
        ex.check_loadable(&cfg(), &upload_export()),
        InvokeOutcome::Ok
    );
    assert!(
        ex.evict_if_idle(Duration::ZERO),
        "the warm worker is stopped"
    );
    assert!(!ex.evict_if_idle(Duration::ZERO), "nothing left to stop");
    let r = ex.invoke(
        &cfg(),
        "on_file_uploaded",
        "inv",
        &upload_input(),
        no_host(),
    );
    assert_eq!(r.outcome, InvokeOutcome::Ok, "a fresh worker recompiled it");
}

#[test]
fn a_worker_that_dies_fails_the_run_not_the_server() {
    // `/bin/true` exits at once, as a worker crashing on start would.
    let config = PluginConfig {
        worker_exe: Some(PathBuf::from("/bin/true")),
        ..PluginConfig::default()
    };
    let ex = WorkerExecutor::new("com.example.test", fixture("hello.wasm"), &config);
    let outcome = ex.check_loadable(&config, &[]);
    assert!(
        matches!(outcome, InvokeOutcome::WorkerFailed(_)),
        "{outcome:?}"
    );
}

#[test]
fn a_worker_announcing_a_huge_frame_is_killed_without_the_allocation() {
    // A compromised worker must not be able to make the server allocate
    // gigabytes by announcing a frame that large.
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("evil-worker");
    std::fs::write(
        &script,
        "#!/bin/sh\nprintf '\\377\\377\\377\\377'\nexec sleep 5\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let config = PluginConfig {
        worker_exe: Some(script),
        ..PluginConfig::default()
    };
    let ex = WorkerExecutor::new("com.example.test", fixture("hello.wasm"), &config);
    let start = Instant::now();
    let outcome = ex.check_loadable(&config, &[]);
    assert!(
        matches!(&outcome, InvokeOutcome::WorkerFailed(m) if m.contains("protocol violation")),
        "{outcome:?}"
    );
    assert!(
        start.elapsed() < Duration::from_secs(4),
        "killed, not waited out"
    );
}

/// Run `enoiko plugin-worker --self-test <probe>` the way the supervisor
/// starts a worker, and return how it ended.
fn self_test(probe: &str) -> std::process::Output {
    Command::new(exe())
        .args(["plugin-worker", "--self-test", probe])
        .env_clear()
        .current_dir("/")
        .output()
        .expect("spawn worker")
}

#[test]
fn the_sandbox_refuses_to_open_a_file() {
    // Answered EACCES, not killed: wasmtime's compiler probes cgroup files
    // and must survive the refusal. Exit 11 = refused; 10 = it opened.
    let out = self_test("open");
    assert_eq!(
        out.status.code(),
        Some(11),
        "{:?}: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn the_sandbox_refuses_mimalloc_naming_an_arena_without_killing() {
    // Regression: mimalloc calls prctl(PR_SET_VMA) whenever it reserves an
    // arena. The allowlist killed on it, so a worker died whenever a run
    // needed a new arena after the sandbox was installed: load-dependent,
    // so intermittent (it surfaced when fuel metering raised memory use).
    let out = self_test("vma_name");
    assert_eq!(
        out.status.code(),
        Some(11),
        "{:?}: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn the_sandbox_kills_a_worker_that_opens_a_socket() {
    let out = self_test("socket");
    assert_eq!(
        out.status.signal(),
        Some(SIGSYS),
        "{:?}: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn the_sandbox_kills_a_worker_that_starts_a_program() {
    let out = self_test("exec");
    assert_eq!(
        out.status.signal(),
        Some(SIGSYS),
        "{:?}: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn the_sandbox_kills_a_worker_that_forks() {
    let out = self_test("fork");
    assert_eq!(
        out.status.signal(),
        Some(SIGSYS),
        "{:?}: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn host_calls_round_trip_through_a_sandboxed_worker() {
    // The worker forwards each v1 host call to the server mid-invocation
    // and blocks for the reply. calls.wasm makes eight of them: a sync echo,
    // an idempotent pair, a refused conflict, a wait, an echo and a wake_on.
    let ex = executor("calls.wasm");
    assert_eq!(
        ex.check_loadable(&cfg(), &upload_export()),
        InvokeOutcome::Ok
    );
    let host = Arc::new(FakeHost::default());
    let result = ex.invoke(
        &cfg(),
        "on_file_uploaded",
        "inv",
        &upload_input(),
        host.clone(),
    );
    assert_eq!(result.outcome, InvokeOutcome::Ok, "{:?}", result.logs);
    let output = result
        .logs
        .iter()
        .map(|(_, l)| l.as_str())
        .collect::<Vec<_>>();
    assert!(output.contains(&"echo returned 42"), "{output:?}");
    assert!(output.contains(&"sleep finished"), "{output:?}");
    assert_eq!(
        *host.seen.lock().unwrap(),
        [
            "call",
            "call_wait",
            "call",
            "call",
            "call",
            "call_wait",
            "call",
            "wake_on"
        ]
    );
    let wakes = host.wakes.lock().unwrap();
    assert_eq!(wakes[0]["priority"], 70);
    assert_eq!(wakes[0]["tag"], "echo-7");

    // The worker survives host calls: a second run reuses it.
    let again = ex.invoke(
        &cfg(),
        "on_file_uploaded",
        "inv2",
        &upload_input(),
        Arc::new(FakeHost::default()),
    );
    assert_eq!(again.outcome, InvokeOutcome::Ok, "{:?}", again.logs);
}

#[test]
fn a_refused_host_call_reaches_the_plugin_as_an_error() {
    // No bridge: every host call is refused, and the plugin sees the
    // refusal as a value it can handle, not as a crash.
    let ex = executor("calls.wasm");
    let result = ex.invoke(
        &cfg(),
        "on_file_uploaded",
        "inv",
        &upload_input(),
        no_host(),
    );
    // The plugin reports `ok: false`: its own error, and the worker lives.
    assert!(
        matches!(result.outcome, InvokeOutcome::PluginError(_)),
        "{:?}",
        result.outcome
    );
    assert!(
        result.logs.iter().any(|(_, l)| l.contains("unavailable")),
        "{:?}",
        result.logs
    );
}

#[test]
fn a_v0_plugin_still_loads_beside_v1() {
    // ABI v1 is additive: the v0 hello fixture loads and runs unchanged.
    let ex = executor("hello.wasm");
    assert_eq!(
        ex.check_loadable(&cfg(), &upload_export()),
        InvokeOutcome::Ok
    );
    let r = ex.invoke(
        &cfg(),
        "on_file_uploaded",
        "inv",
        &upload_input(),
        no_host(),
    );
    assert_eq!(r.outcome, InvokeOutcome::Ok);
}

#[test]
fn fuel_crosses_the_worker_boundary() {
    // The run's fuel limit goes to the worker with the other limits, and
    // the fuel it used comes back with the result.
    let ex = executor("hello.wasm");
    let r = ex.invoke(
        &cfg(),
        "on_file_uploaded",
        "inv",
        &upload_input(),
        no_host(),
    );
    assert_eq!(r.outcome, InvokeOutcome::Ok);
    assert!(r.fuel_used > 0);

    let cfg = PluginConfig {
        run_fuel: 10_000_000,
        invocation_timeout_ms: 10_000,
        ..cfg()
    };
    let ex = WorkerExecutor::new("com.example.test", fixture("sleep.wasm"), &cfg);
    let r = ex.invoke(&cfg, "on_file_uploaded", "inv", &upload_input(), no_host());
    assert_eq!(r.outcome, InvokeOutcome::FuelExhausted);
}

#[test]
fn a_warm_worker_loaded_with_other_limits_is_not_reused() {
    // Step 5: limits are per plugin and an admin can change them while a
    // worker is warm. A worker applies its limits when it LOADS the plugin,
    // so reusing a warm one would keep the old limits until it was evicted.
    // Here the warm worker allows 10 s; the next run asks for 300 ms and
    // must time out at 300 ms, not run on under the old limit.
    let roomy = PluginConfig {
        run_fuel: u64::MAX / 2,
        invocation_timeout_ms: 10_000,
        ..cfg()
    };
    let ex = WorkerExecutor::new("com.example.test", fixture("sleep.wasm"), &roomy);
    assert_eq!(
        ex.check_loadable(&roomy, &upload_export()),
        InvokeOutcome::Ok
    );
    let tight = PluginConfig {
        invocation_timeout_ms: 300,
        ..roomy.clone()
    };
    let start = Instant::now();
    let r = ex.invoke(
        &tight,
        "on_file_uploaded",
        "inv",
        &upload_input(),
        no_host(),
    );
    assert_eq!(r.outcome, InvokeOutcome::Timeout);
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "ran under the warm worker's old limit: {:?}",
        start.elapsed()
    );
}
