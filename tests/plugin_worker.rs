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

use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use oxicloud::common::config::PluginConfig;
use oxicloud::infrastructure::services::plugins::executor::PluginExecutor;
use oxicloud::infrastructure::services::plugins::runtime::InvokeOutcome;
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
        let result = ex.invoke(&cfg(), "on_file_uploaded", "inv", &upload_input());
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
        let r = ex.invoke(&cfg(), "on_file_uploaded", "inv", &upload_input());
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
    let ex = executor("sleep.wasm");
    assert_eq!(
        ex.check_loadable(&cfg(), &upload_export()),
        InvokeOutcome::Ok
    );
    let start = Instant::now();
    let r = ex.invoke(&cfg(), "on_file_uploaded", "inv", &upload_input());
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
    let r = ex.invoke(&cfg(), "on_file_uploaded", "inv", &upload_input());
    // Extism refuses the call (no `allowed_hosts`) and the plugin traps on
    // the error: a contained failure, not a dead worker.
    assert!(
        !r.outcome.is_ok() && !matches!(r.outcome, InvokeOutcome::WorkerFailed(_)),
        "denied by Extism, not by a dead worker: {:?}",
        r.outcome
    );
    // And the worker it ran in is still usable.
    let again = ex.invoke(&cfg(), "on_file_uploaded", "inv", &upload_input());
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
    let r = ex.invoke(&cfg(), "on_file_uploaded", "inv", &upload_input());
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
