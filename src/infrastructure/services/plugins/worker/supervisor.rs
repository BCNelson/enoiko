//! Server side of the plugin worker: spawn, load, invoke, time out, kill.
//!
//! The server treats the worker as hostile. Every read is size-capped
//! ([`protocol`]) and deadline-bound, and any protocol violation, crash or
//! overrun ends with the worker's whole process group being SIGKILLed. That
//! failure is reported as an [`InvokeOutcome`] like any other plugin failure,
//! so a dying worker costs one failed invocation and nothing else.

use std::io::{BufRead, BufReader, Read};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::super::executor::{ExecutorFactory, PluginExecutor};
use super::super::runtime::{HostBridge, InvokeOutcome, InvokeResult, MAX_HOST_REQUEST_BYTES};
use super::WORKER_SUBCOMMAND;
use super::protocol::{self, FrameError, FromWorker, PROTOCOL_VERSION, ToWorker, WorkerLimits};
use crate::common::config::PluginConfig;

/// How long a fresh worker has to apply its sandbox and say `Ready`.
const READY_DEADLINE: Duration = Duration::from_secs(10);
/// How long a worker has to compile and check a plugin.
const LOAD_DEADLINE: Duration = Duration::from_secs(60);
/// Added to the plugin's own timeout for the server's backstop deadline.
/// Normally Extism's timeout fires first inside the worker and the server
/// gets an ordinary `Timeout` outcome; this deadline catches a worker that is
/// wedged hard enough that Extism's timeout cannot fire.
const INVOKE_GRACE: Duration = Duration::from_secs(2);
/// Longest stderr line forwarded from a worker into the server log.
const MAX_STDERR_LINE: usize = 1024;

/// SIGSYS: what a seccomp `KILL_PROCESS` delivers.
const SIGSYS: i32 = 31;
/// SIGKILL: what the server delivers on an overrun.
const SIGKILL: i32 = 9;

/// Runs one plugin in sandboxed worker processes, keeping up to
/// `workers_per_plugin` idle ones warm.
pub struct WorkerExecutor {
    plugin_id: String,
    wasm: Arc<Vec<u8>>,
    exe: PathBuf,
    /// The exports the last successful `check_loadable` required, replayed on
    /// every later worker start.
    required_exports: Mutex<Vec<String>>,
    idle: Mutex<Vec<Worker>>,
}

impl WorkerExecutor {
    pub fn new(plugin_id: impl Into<String>, wasm: Vec<u8>, cfg: &PluginConfig) -> Self {
        Self {
            plugin_id: plugin_id.into(),
            wasm: Arc::new(wasm),
            exe: worker_exe(cfg),
            required_exports: Mutex::new(Vec::new()),
            idle: Mutex::new(Vec::new()),
        }
    }

    /// The production [`ExecutorFactory`].
    pub fn factory() -> ExecutorFactory {
        Arc::new(|id, wasm, cfg| Arc::new(WorkerExecutor::new(id, wasm, cfg)))
    }

    /// An idle worker loaded with exactly `limits`. One loaded with other
    /// limits (an admin changed them since) is dropped, which kills it, so
    /// a new limit applies from the next run.
    fn take_idle(&self, limits: &WorkerLimits) -> Option<Worker> {
        let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        while let Some(w) = idle.pop() {
            if &w.limits == limits {
                return Some(w);
            }
        }
        None
    }

    fn put_idle(&self, worker: Worker, cfg: &PluginConfig) {
        let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        if idle.len() < cfg.workers_per_plugin.max(1) {
            idle.push(worker);
        }
        // else: dropped here, which kills it.
    }

    /// Start a worker and load the plugin into it.
    fn start(&self, cfg: &PluginConfig, required: &[String]) -> Result<Worker, InvokeOutcome> {
        let mut worker = Worker::spawn(&self.exe, &self.plugin_id)?;
        worker.await_ready(cfg, &self.plugin_id)?;
        let limits = worker_limits(cfg);
        worker.limits = limits.clone();
        let load = ToWorker::load(&self.plugin_id, &self.wasm, required, limits);
        match worker.request(&load, LOAD_DEADLINE)? {
            FromWorker::Loaded {
                outcome: InvokeOutcome::Ok,
            } => Ok(worker),
            FromWorker::Loaded { outcome } => Err(outcome),
            other => Err(worker.violation(&format!("expected loaded, got {other:?}"))),
        }
    }
}

impl PluginExecutor for WorkerExecutor {
    fn check_loadable(&self, cfg: &PluginConfig, required_exports: &[String]) -> InvokeOutcome {
        match self.start(cfg, required_exports) {
            Ok(worker) => {
                *self
                    .required_exports
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = required_exports.to_vec();
                self.put_idle(worker, cfg);
                InvokeOutcome::Ok
            }
            Err(outcome) => outcome,
        }
    }

    fn invoke(
        &self,
        cfg: &PluginConfig,
        export: &str,
        invocation_id: &str,
        input_json: &str,
        host: Arc<dyn HostBridge>,
    ) -> InvokeResult {
        let fail = |outcome| InvokeResult::not_run(outcome, Vec::new());
        // Checked here as well as in the worker, so an oversized input never
        // costs a worker start.
        if input_json.len() > cfg.max_input_bytes {
            return fail(InvokeOutcome::MalformedInput {
                size: input_json.len(),
                max: cfg.max_input_bytes,
            });
        }
        let mut worker = match self.take_idle(&worker_limits(cfg)) {
            Some(w) => w,
            None => {
                let required = self
                    .required_exports
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                match self.start(cfg, &required) {
                    Ok(w) => w,
                    Err(outcome) => return fail(outcome),
                }
            }
        };
        let msg = ToWorker::Invoke {
            export: export.to_string(),
            invocation_id: invocation_id.to_string(),
            input_json: input_json.to_string(),
        };
        // ONE deadline for the whole run, host calls included: time the
        // server spends answering them (a `call_wait`) is the run's time.
        let deadline =
            Instant::now() + Duration::from_millis(cfg.invocation_timeout_ms) + INVOKE_GRACE;
        if let Err(e) = worker.send(&msg) {
            return fail(e);
        }
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match worker.read(remaining.max(Duration::from_millis(1))) {
                Ok(FromWorker::Invoked {
                    outcome,
                    logs,
                    fuel_used,
                }) => {
                    // A plugin that trapped or timed out may have left nothing
                    // behind (each run is a fresh instance), so the worker is
                    // reusable whatever the outcome.
                    worker.last_used = Instant::now();
                    self.put_idle(worker, cfg);
                    return InvokeResult {
                        outcome,
                        logs,
                        fuel_used,
                    };
                }
                Ok(FromWorker::HostCall { op, request }) => {
                    // The worker caps requests itself; one that arrives
                    // larger came from a worker that is not running our code.
                    if request.len() > MAX_HOST_REQUEST_BYTES {
                        return fail(worker.violation("host call request over the cap"));
                    }
                    let reply = host.host_call(&op, &request);
                    if let Err(e) = worker.send(&ToWorker::HostResult { reply }) {
                        return fail(e);
                    }
                }
                Ok(other) => {
                    return fail(worker.violation(&format!("expected invoked, got {other:?}")));
                }
                Err(outcome) => return fail(outcome),
            }
        }
    }

    fn evict_if_idle(&self, ttl: Duration) -> bool {
        let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        let before = idle.len();
        idle.retain(|w| w.last_used.elapsed() < ttl);
        idle.len() != before
    }
}

/// Start a worker, read its sandbox report, and stop it. The server calls
/// this once at startup so the operator sees what isolation plugins get
/// before the first event arrives.
pub fn probe_sandbox(cfg: &PluginConfig) -> Result<super::sandbox::SandboxReport, String> {
    let mut worker =
        Worker::spawn(&worker_exe(cfg), "(sandbox probe)").map_err(|o| format!("{o:?}"))?;
    match worker.read(READY_DEADLINE) {
        Ok(FromWorker::Ready { sandbox, .. }) => Ok(sandbox),
        Ok(other) => Err(format!("expected ready, got {other:?}")),
        Err(o) => Err(format!("{o:?}")),
    }
}

fn worker_exe(cfg: &PluginConfig) -> PathBuf {
    if let Some(exe) = &cfg.worker_exe {
        return exe.clone();
    }
    // `/proc/self/exe` rather than `current_exe()`'s resolved path: it names
    // the binary this process is RUNNING even if the file on disk was replaced
    // by an upgrade, so a worker is always the same build as its server.
    #[cfg(target_os = "linux")]
    {
        PathBuf::from("/proc/self/exe")
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::env::current_exe().unwrap_or_else(|_| PathBuf::from("enoiko"))
    }
}

/// One running worker process.
struct Worker {
    child: Child,
    stream: UnixStream,
    plugin_id: String,
    last_used: Instant,
    /// What it was loaded with; fixed for its life.
    limits: WorkerLimits,
}

/// The limits a worker started for `cfg` is loaded with.
fn worker_limits(cfg: &PluginConfig) -> WorkerLimits {
    WorkerLimits {
        invocation_timeout_ms: cfg.invocation_timeout_ms,
        max_memory_pages: cfg.max_memory_pages,
        max_input_bytes: cfg.max_input_bytes,
        run_fuel: cfg.run_fuel,
    }
}

impl Worker {
    fn spawn(exe: &PathBuf, plugin_id: &str) -> Result<Worker, InvokeOutcome> {
        let (ours, theirs) = UnixStream::pair()
            .map_err(|e| InvokeOutcome::WorkerFailed(format!("socketpair: {e}")))?;
        let theirs_out = theirs
            .try_clone()
            .map_err(|e| InvokeOutcome::WorkerFailed(format!("dup: {e}")))?;
        let mut cmd = Command::new(exe);
        cmd.arg(WORKER_SUBCOMMAND)
            .arg("--parent-pid")
            .arg(std::process::id().to_string())
            // Nothing from the server's environment reaches a worker:
            // DATABASE_URL, secrets and keys all live there.
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::from(OwnedFd::from(theirs)))
            .stdout(Stdio::from(OwnedFd::from(theirs_out)))
            .stderr(Stdio::piped())
            // Its own process group, so a kill reaches anything it started.
            .process_group(0);
        let mut child = cmd
            .spawn()
            .map_err(|e| InvokeOutcome::WorkerFailed(format!("spawn {}: {e}", exe.display())))?;
        if let Some(stderr) = child.stderr.take() {
            forward_stderr(stderr, plugin_id.to_string());
        }
        Ok(Worker {
            child,
            stream: ours,
            plugin_id: plugin_id.to_string(),
            last_used: Instant::now(),
            // Set by `WorkerExecutor::start` when it loads the plugin; a
            // worker never reaches the idle pool before that.
            limits: WorkerLimits {
                invocation_timeout_ms: 0,
                max_memory_pages: 0,
                max_input_bytes: 0,
                run_fuel: 0,
            },
        })
    }

    /// Wait for `Ready`, and refuse a worker whose sandbox is incomplete
    /// unless partial sandboxing is allowed.
    fn await_ready(&mut self, cfg: &PluginConfig, plugin_id: &str) -> Result<(), InvokeOutcome> {
        match self.read(READY_DEADLINE)? {
            FromWorker::Ready { protocol, sandbox } => {
                if protocol != PROTOCOL_VERSION {
                    return Err(self.violation(&format!(
                        "worker speaks protocol {protocol}, server {PROTOCOL_VERSION}"
                    )));
                }
                if sandbox.is_complete() {
                    tracing::debug!(
                        target: "oxicloud::plugins",
                        plugin_id,
                        sandbox = %sandbox.summary(),
                        "plugin worker ready"
                    );
                    return Ok(());
                }
                if cfg.allow_partial_sandbox {
                    tracing::warn!(
                        target: "oxicloud::plugins",
                        plugin_id,
                        sandbox = %sandbox.summary(),
                        "plugin worker running with a PARTIAL sandbox \
                         (OXICLOUD_PLUGINS_ALLOW_PARTIAL_SANDBOX=true)"
                    );
                    return Ok(());
                }
                tracing::warn!(
                    target: "audit",
                    event = "plugin.sandbox_refused",
                    reason = "sandbox_incomplete",
                    plugin_id,
                    sandbox = %sandbox.summary(),
                    "👮🏻‍♂️ plugin worker refused: sandbox incomplete; set \
                     OXICLOUD_PLUGINS_ALLOW_PARTIAL_SANDBOX=true to run it anyway"
                );
                Err(InvokeOutcome::SandboxUnavailable(sandbox.summary()))
            }
            other => Err(self.violation(&format!("expected ready, got {other:?}"))),
        }
    }

    fn request(&mut self, msg: &ToWorker, deadline: Duration) -> Result<FromWorker, InvokeOutcome> {
        self.send(msg)?;
        let reply = self.read(deadline);
        self.last_used = Instant::now();
        reply
    }

    fn send(&mut self, msg: &ToWorker) -> Result<(), InvokeOutcome> {
        self.last_used = Instant::now();
        protocol::write_frame(&mut self.stream, msg).map_err(|e| self.died(&format!("write: {e}")))
    }

    fn read(&mut self, deadline: Duration) -> Result<FromWorker, InvokeOutcome> {
        if let Err(e) = self.stream.set_read_timeout(Some(deadline)) {
            return Err(self.died(&format!("set timeout: {e}")));
        }
        match protocol::read_frame(&mut self.stream, protocol::MAX_FROM_WORKER_FRAME) {
            Ok(msg) => Ok(msg),
            Err(e) if e.is_timeout() => {
                self.kill();
                tracing::warn!(
                    target: "oxicloud::plugins",
                    plugin_id = %self.plugin_id,
                    deadline_ms = deadline.as_millis() as u64,
                    "plugin worker overran the server deadline; killed"
                );
                Err(InvokeOutcome::Timeout)
            }
            Err(FrameError::Decode(e)) => Err(self.violation(&e)),
            Err(e @ FrameError::TooLarge { .. }) => Err(self.violation(&e.to_string())),
            Err(e) => Err(self.died(&e.to_string())),
        }
    }

    /// The worker broke the protocol. Treated as compromised: killed.
    fn violation(&mut self, detail: &str) -> InvokeOutcome {
        self.kill();
        tracing::warn!(
            target: "audit",
            event = "plugin.worker_killed",
            reason = "protocol_violation",
            plugin_id = %self.plugin_id,
            detail,
            "👮🏻‍♂️ plugin worker broke the protocol; killed"
        );
        InvokeOutcome::WorkerFailed(format!("protocol violation: {detail}"))
    }

    /// The stream broke: find out how the worker ended.
    fn died(&mut self, detail: &str) -> InvokeOutcome {
        self.kill();
        let how = match self.child.wait() {
            Ok(status) => match status.signal() {
                Some(SIGSYS) => {
                    tracing::warn!(
                        target: "audit",
                        event = "plugin.worker_killed",
                        reason = "seccomp_violation",
                        plugin_id = %self.plugin_id,
                        "👮🏻‍♂️ plugin worker made a syscall outside its allowlist"
                    );
                    "killed by the seccomp filter (a syscall outside the allowlist)".to_string()
                }
                Some(SIGKILL) => "killed".to_string(),
                Some(sig) => format!("killed by signal {sig}"),
                None => format!("exited with {status}"),
            },
            Err(e) => format!("unknown ({e})"),
        };
        InvokeOutcome::WorkerFailed(format!("worker {how}: {detail}"))
    }

    fn kill(&mut self) {
        if let Some(pid) = rustix::process::Pid::from_raw(self.child.id() as i32) {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
        let _ = self.child.kill();
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.kill();
        // Reap it, so no zombie is left behind.
        let _ = self.child.wait();
    }
}

/// Copy a worker's stderr (panics, the Rust runtime's own messages) into the
/// server log, line by line and capped, on a thread that ends with the worker.
fn forward_stderr(stderr: std::process::ChildStderr, plugin_id: String) {
    let spawned = std::thread::Builder::new()
        .name("plugin-worker-stderr".to_string())
        .spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut line = Vec::new();
            loop {
                line.clear();
                // Bounded: a worker printing no newline cannot grow this.
                match (&mut reader)
                    .take(MAX_STDERR_LINE as u64)
                    .read_until(b'\n', &mut line)
                {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let text = String::from_utf8_lossy(&line);
                        tracing::warn!(
                            target: "oxicloud::plugins",
                            plugin_id = %plugin_id,
                            "plugin worker stderr: {}",
                            text.trim_end()
                        );
                    }
                }
            }
        });
    if let Err(e) = spawned {
        tracing::warn!(target: "oxicloud::plugins", error = %e, "cannot forward plugin worker stderr");
    }
}
