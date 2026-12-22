//! Plugins run in a separate, sandboxed process: the plugin worker.
//!
//! wasmtime is the first line of defence and the worker is the second. If a
//! plugin finds a wasmtime bug that escapes the WASM sandbox, it lands in a
//! process with an empty environment, no filesystem, no network, no way to
//! start a program, and a syscall allowlist. It holds no database credentials,
//! no keys and no other plugin's state, because the server never gives it any.
//! Design: docs/plan/plugin-actions-and-permissions.md § Plugins in the
//! default build, and process isolation; § Launch sequence.
//!
//! - [`run`] is the worker side: `main` calls it for `enoiko plugin-worker`,
//!   before anything else (no `.env`, no tracing, no runtime threads), so the
//!   sandbox is applied to a process that has done nothing yet.
//! - [`supervisor::WorkerExecutor`] is the server side: it spawns, feeds,
//!   times out and kills workers, behind the same
//!   [`super::executor::PluginExecutor`] trait the manager uses.
//!
//! One worker loads one plugin for its whole life, so two plugins never share
//! an address space.

pub mod protocol;
pub mod sandbox;
pub mod supervisor;

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

use protocol::{FromWorker, PROTOCOL_VERSION, ToWorker, WorkerLimits};

use super::runtime::{HostBridge, InvokeOutcome, PluginRuntime, host_error};
use crate::common::config::PluginConfig;

/// argv[1] that selects the worker.
pub const WORKER_SUBCOMMAND: &str = "plugin-worker";

/// Cap on a frame sent BY the server: a `Load` carries the base64 wasm, which
/// the bundle-install cap already bounds well below this.
const MAX_TO_WORKER_FRAME: usize = 192 * 1024 * 1024;

/// Worker entry point. `args` are the arguments after `plugin-worker`.
/// Returns the process exit code.
pub fn run(args: &[String]) -> i32 {
    let expected_parent = parse_parent_pid(args);
    // Before reading anything the server sends.
    let report = sandbox::apply(expected_parent);

    #[cfg(feature = "test_utils")]
    if let Some(code) = self_test(args) {
        return code;
    }

    let io = Arc::new(Mutex::new(WorkerIo {
        input: Box::new(std::io::stdin()),
        output: Box::new(std::io::stdout()),
    }));

    let ready = FromWorker::Ready {
        protocol: PROTOCOL_VERSION,
        sandbox: report,
    };
    if io
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .send(&ready)
        .is_err()
    {
        return 1;
    }
    serve(io)
}

/// The worker's two ends of the socket. Shared between the request loop and
/// the [`WorkerBridge`], which uses them while an invocation is running; the
/// worker is single-threaded at the protocol level, so the lock is never
/// contended.
struct WorkerIo {
    input: Box<dyn Read + Send>,
    output: Box<dyn Write + Send>,
}

impl WorkerIo {
    fn send(&mut self, msg: &FromWorker) -> std::io::Result<()> {
        protocol::write_frame(&mut self.output, msg)
    }

    fn recv(&mut self) -> Result<ToWorker, protocol::FrameError> {
        protocol::read_frame(&mut self.input, MAX_TO_WORKER_FRAME)
    }
}

/// The worker's side of a host call: forward it to the server and wait for
/// the reply. Decides nothing — permissions, idempotency and limits are the
/// server's, since a compromised worker must be assumed to send anything.
struct WorkerBridge(Arc<Mutex<WorkerIo>>);

impl HostBridge for WorkerBridge {
    fn host_call(&self, op: &str, request: &str) -> String {
        let mut io = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let call = FromWorker::HostCall {
            op: op.to_string(),
            request: request.to_string(),
        };
        if let Err(e) = io.send(&call) {
            return host_error("unavailable", &format!("server unreachable: {e}"));
        }
        match io.recv() {
            Ok(ToWorker::HostResult { reply }) => reply,
            Ok(other) => host_error("unavailable", &format!("unexpected frame: {other:?}")),
            Err(e) => host_error("unavailable", &format!("server unreachable: {e}")),
        }
    }
}

/// The request loop. Split out so it can be driven over an in-memory pipe.
fn serve(io: Arc<Mutex<WorkerIo>>) -> i32 {
    let bridge: Arc<dyn HostBridge> = Arc::new(WorkerBridge(io.clone()));
    let mut loaded: Option<(PluginRuntime, PluginConfig)> = None;
    loop {
        // The lock is released before the invocation runs, so the bridge
        // can take it for host calls.
        let msg = io.lock().unwrap_or_else(|e| e.into_inner()).recv();
        let msg = match msg {
            Ok(m) => m,
            // The server closed the socket: it is shutting down or replacing us.
            Err(protocol::FrameError::Eof) => return 0,
            Err(e) => {
                eprintln!("plugin-worker: {e}");
                return 2;
            }
        };
        let reply = match msg {
            ToWorker::Shutdown => return 0,
            ToWorker::HostResult { .. } => {
                eprintln!("plugin-worker: host result with no host call pending");
                return 2;
            }
            ToWorker::Load {
                plugin_id,
                wasm_b64,
                required_exports,
                limits,
            } => {
                let outcome = match protocol::decode_wasm(&wasm_b64) {
                    Ok(wasm) => {
                        let runtime = PluginRuntime::new(plugin_id, wasm);
                        let cfg = config_from(&limits);
                        let outcome = runtime.check_loadable(&cfg, &required_exports);
                        if outcome.is_ok() {
                            loaded = Some((runtime, cfg));
                        }
                        outcome
                    }
                    Err(e) => InvokeOutcome::LoadError(e),
                };
                FromWorker::Loaded { outcome }
            }
            ToWorker::Invoke {
                export,
                invocation_id,
                input_json,
            } => match &loaded {
                Some((runtime, cfg)) => {
                    let result = runtime.invoke_with_host(
                        cfg,
                        &export,
                        &invocation_id,
                        &input_json,
                        bridge.clone(),
                    );
                    FromWorker::Invoked {
                        outcome: result.outcome,
                        logs: protocol::cap_logs(result.logs),
                        fuel_used: result.fuel_used,
                    }
                }
                None => FromWorker::Invoked {
                    outcome: InvokeOutcome::LoadError("no plugin loaded".to_string()),
                    logs: Vec::new(),
                    fuel_used: 0,
                },
            },
        };
        if io
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(&reply)
            .is_err()
        {
            return 1;
        }
    }
}

/// `--self-test <probe>`: after the sandbox is applied, attempt something the
/// sandbox must forbid. For most probes a correct sandbox kills the process
/// (SIGSYS) before this returns. Opening a file is answered with an error
/// instead (see `sandbox::build_and_install`), so that probe exits 11 when
/// refused. Exit 10 — the probe SUCCEEDED — is the failure
/// `tests/plugin_worker.rs` detects. Test builds only: a production worker has
/// no such door.
#[cfg(feature = "test_utils")]
fn self_test(args: &[String]) -> Option<i32> {
    let probe = args
        .windows(2)
        .find(|w| w[0] == "--self-test")
        .map(|w| w[1].clone())?;
    let survived = match probe.as_str() {
        "open" => match std::fs::File::open("/etc/hostname") {
            Ok(_) => "opened /etc/hostname".to_string(),
            Err(e) => {
                eprintln!("plugin-worker self-test open refused: {e}");
                return Some(11);
            }
        },
        "socket" => format!("{:?}", std::net::UdpSocket::bind("127.0.0.1:0").map(|_| ())),
        // What mimalloc does when it reserves an arena: must be refused
        // with an error, never killed.
        #[cfg(target_os = "linux")]
        "vma_name" => {
            let name = c"probe";
            // SAFETY: names no mapping (addr 0, len 0); the call only tests
            // the filter.
            let rc = unsafe { libc::prctl(0x5356_4d41, 0, 0, 0, name.as_ptr()) };
            if rc == -1 {
                eprintln!("plugin-worker self-test vma_name refused");
                return Some(11);
            }
            format!("prctl returned {rc}")
        }
        "exec" => format!("{:?}", std::process::Command::new("/bin/true").status()),
        "fork" => {
            // SAFETY: the child exits immediately and touches nothing.
            let pid = unsafe { libc::fork() };
            if pid == 0 {
                unsafe { libc::_exit(0) };
            }
            format!("fork returned {pid}")
        }
        other => format!("unknown probe {other}"),
    };
    eprintln!("plugin-worker self-test {probe} SURVIVED: {survived}");
    Some(10)
}

fn config_from(limits: &WorkerLimits) -> PluginConfig {
    PluginConfig {
        invocation_timeout_ms: limits.invocation_timeout_ms,
        max_memory_pages: limits.max_memory_pages,
        max_input_bytes: limits.max_input_bytes,
        run_fuel: limits.run_fuel,
        ..PluginConfig::default()
    }
}

fn parse_parent_pid(args: &[String]) -> Option<u32> {
    args.windows(2)
        .find(|w| w[0] == "--parent-pid")
        .and_then(|w| w[1].parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parent_pid_is_parsed() {
        let args = vec!["--parent-pid".to_string(), "42".to_string()];
        assert_eq!(parse_parent_pid(&args), Some(42));
        assert_eq!(parse_parent_pid(&[]), None);
    }

    /// A `Write` whose bytes the test can read back after `serve` owns it.
    #[derive(Clone, Default)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn invoke_before_load_is_a_load_error_not_a_crash() {
        let mut req = Vec::new();
        protocol::write_frame(
            &mut req,
            &ToWorker::Invoke {
                export: "on_file_uploaded".into(),
                invocation_id: "i".into(),
                input_json: "{}".into(),
            },
        )
        .unwrap();
        let out = SharedBuf::default();
        let io = Arc::new(Mutex::new(WorkerIo {
            input: Box::new(std::io::Cursor::new(req)),
            output: Box::new(out.clone()),
        }));
        assert_eq!(serve(io), 0);
        let bytes = out.0.lock().unwrap().clone();
        let reply: FromWorker = protocol::read_frame(&mut bytes.as_slice(), 1 << 20).unwrap();
        assert!(matches!(
            reply,
            FromWorker::Invoked {
                outcome: InvokeOutcome::LoadError(_),
                ..
            }
        ));
    }
}
