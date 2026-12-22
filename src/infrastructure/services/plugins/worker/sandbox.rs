//! The worker's self-applied sandbox.
//!
//! [`apply`] runs first thing in the worker, before it reads a single byte of
//! plugin code, and reports what took effect. The server refuses a worker
//! whose report is not [`SandboxReport::is_complete`] unless partial
//! sandboxing was explicitly allowed (fail closed, per VISION).
//!
//! Order matters (docs/plan/plugin-actions-and-permissions.md § Launch
//! sequence), and seccomp is last because it removes syscalls the earlier
//! steps need.
//!
//! **Deliberately absent: address-space and CPU-time rlimits.** wasmtime
//! reserves gigabytes of address space per linear memory as guard regions, so
//! `RLIMIT_AS` would break it; and `RLIMIT_CPU` accumulates over the worker's
//! whole life, so it would eventually kill a healthy long-lived worker. Memory
//! is bounded by the plugin's page limit inside wasmtime, and time by the
//! server's per-invocation watchdog.

use serde::{Deserialize, Serialize};

/// What the sandbox achieved. Sent to the server in `Ready`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxReport {
    /// e.g. `linux-x86_64`.
    pub platform: String,
    /// The worker started with no environment variables: the server cleared
    /// them, so no secret reaches a worker through its environment.
    pub env_empty: bool,
    /// Every inherited file descriptor above stderr was closed.
    pub fds_closed: bool,
    /// The worker dies with the server (`PR_SET_PDEATHSIG`).
    pub parent_death_signal: bool,
    /// `RLIMIT_CORE`, `RLIMIT_FSIZE` and `RLIMIT_NOFILE` are set, and the
    /// process is non-dumpable.
    pub rlimits: bool,
    pub no_new_privs: bool,
    pub capabilities_dropped: bool,
    /// Optional extra layer; many container runtimes refuse unprivileged user
    /// namespaces, so its absence does not make the sandbox partial.
    pub network_namespace: bool,
    /// No filesystem access at all, fully enforced.
    pub landlock: bool,
    /// The syscall allowlist is installed.
    pub seccomp: bool,
    /// Human-readable reasons for every step that did not take effect.
    pub problems: Vec<String>,
}

impl SandboxReport {
    /// Every REQUIRED layer took effect. The network namespace is optional.
    pub fn is_complete(&self) -> bool {
        self.env_empty
            && self.fds_closed
            && self.parent_death_signal
            && self.rlimits
            && self.no_new_privs
            && self.capabilities_dropped
            && self.landlock
            && self.seccomp
    }

    /// One line for logs and errors.
    pub fn summary(&self) -> String {
        if self.problems.is_empty() {
            format!("{}: complete", self.platform)
        } else {
            format!("{}: {}", self.platform, self.problems.join("; "))
        }
    }
}

/// Lock this process down. `expected_parent` is the server's PID, passed on
/// the command line: the worker cannot use "is my parent PID 1?" as its
/// orphan check, because in the Docker image the server itself IS PID 1.
pub fn apply(expected_parent: Option<u32>) -> SandboxReport {
    let mut report = SandboxReport {
        platform: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
        env_empty: std::env::vars_os().next().is_none(),
        ..Default::default()
    };
    if !report.env_empty {
        report
            .problems
            .push("started with a non-empty environment".to_string());
    }
    imp::apply(&mut report, expected_parent);
    report
}

#[cfg(target_os = "linux")]
mod imp {
    use std::collections::BTreeMap;

    use landlock::{ABI, Access, AccessFs, Ruleset, RulesetAttr, RulesetStatus};
    use rustix::process::{Resource, Rlimit, set_parent_process_death_signal, setrlimit};
    use rustix::thread::{CapabilitySet, CapabilitySets, set_capabilities, set_no_new_privs};
    use seccompiler::{
        BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
        SeccompRule, TargetArch,
    };

    use super::SandboxReport;

    pub(super) fn apply(report: &mut SandboxReport, expected_parent: Option<u32>) {
        close_inherited_fds(report);
        parent_death_signal(report, expected_parent);
        rlimits(report);
        no_new_privs(report);
        // Before dropping capabilities: a new user namespace grants a full
        // capability set inside it, which the drop then removes.
        network_namespace(report);
        drop_capabilities(report);
        landlock(report);
        // Last: it removes the syscalls everything above needs.
        seccomp(report);
    }

    /// Close every fd above stderr. Rust marks the fds it creates
    /// close-on-exec, but the server may itself have inherited non-CLOEXEC
    /// fds (systemd socket activation, a supervisor's pipes), and those would
    /// otherwise reach the worker.
    fn close_inherited_fds(report: &mut SandboxReport) {
        let fds: Vec<i32> = match std::fs::read_dir("/proc/self/fd") {
            Ok(dir) => dir
                .flatten()
                .filter_map(|e| e.file_name().to_str()?.parse().ok())
                .filter(|fd| *fd > 2)
                .collect(),
            Err(e) => {
                report.problems.push(format!("cannot list fds: {e}"));
                return;
            }
        };
        // The directory handle used for the listing is already closed (the
        // iterator was dropped), so its number may be in `fds`: closing it
        // again is a harmless EBADF.
        for fd in fds {
            // SAFETY: this runs single-threaded at the very start of the
            // worker, before anything else holds an fd above 2, so no live
            // Rust object owns the descriptors being closed.
            unsafe {
                libc::close(fd);
            }
        }
        report.fds_closed = true;
    }

    fn parent_death_signal(report: &mut SandboxReport, expected_parent: Option<u32>) {
        if let Err(e) = set_parent_process_death_signal(Some(rustix::process::Signal::KILL)) {
            report.problems.push(format!("PR_SET_PDEATHSIG: {e}"));
            return;
        }
        // The signal only fires on a FUTURE parent exit. If the server died
        // between spawning us and here, we are already orphaned.
        if let Some(expected) = expected_parent {
            let parent = rustix::process::getppid().map(|p| p.as_raw_nonzero().get() as u32);
            if parent != Some(expected) {
                // Nobody is listening; exiting is the only correct move.
                std::process::exit(3);
            }
        }
        report.parent_death_signal = true;
    }

    fn rlimits(report: &mut SandboxReport) {
        let zero = Rlimit {
            current: Some(0),
            maximum: Some(0),
        };
        // stdin, stdout, stderr, plus headroom for what wasmtime/Extism
        // might hold internally. Nothing in the worker opens files.
        let nofile = Rlimit {
            current: Some(16),
            maximum: Some(16),
        };
        let results = [
            ("RLIMIT_CORE", setrlimit(Resource::Core, zero)),
            ("RLIMIT_FSIZE", setrlimit(Resource::Fsize, zero)),
            ("RLIMIT_NOFILE", setrlimit(Resource::Nofile, nofile)),
            // Not dumpable: no core dump even through a piped `core_pattern`
            // (which ignores RLIMIT_CORE), and no ptrace attach from another
            // process of the same user. After the fd listing above, since it
            // also makes `/proc/self` unreadable to us.
            (
                "PR_SET_DUMPABLE",
                rustix::process::set_dumpable_behavior(
                    rustix::process::DumpableBehavior::NotDumpable,
                ),
            ),
        ];
        let mut ok = true;
        for (name, r) in results {
            if let Err(e) = r {
                report.problems.push(format!("{name}: {e}"));
                ok = false;
            }
        }
        report.rlimits = ok;
    }

    fn no_new_privs(report: &mut SandboxReport) {
        match set_no_new_privs(true) {
            Ok(()) => report.no_new_privs = true,
            Err(e) => report.problems.push(format!("PR_SET_NO_NEW_PRIVS: {e}")),
        }
    }

    /// A no-op as the unprivileged `enoiko` user in the container, but not
    /// when someone runs the server as root.
    fn drop_capabilities(report: &mut SandboxReport) {
        let empty = CapabilitySets {
            effective: CapabilitySet::empty(),
            permitted: CapabilitySet::empty(),
            inheritable: CapabilitySet::empty(),
        };
        match set_capabilities(None, empty) {
            Ok(()) => report.capabilities_dropped = true,
            Err(e) => report.problems.push(format!("capset: {e}")),
        }
    }

    /// Best effort: a private network namespace with no interfaces. Often
    /// refused inside containers, so failure is recorded, not fatal.
    fn network_namespace(report: &mut SandboxReport) {
        use rustix::thread::UnshareFlags;
        // SAFETY: the worker is single-threaded here and holds no state that
        // depends on the namespaces being changed.
        match unsafe {
            rustix::thread::unshare_unsafe(UnshareFlags::NEWUSER | UnshareFlags::NEWNET)
        } {
            Ok(()) => report.network_namespace = true,
            // Recorded for diagnosis only; this layer is optional.
            Err(e) => report.problems.push(format!("optional netns: {e}")),
        }
    }

    /// Handle every ABI v1 filesystem right and grant none. v1 already covers
    /// opening, reading, writing, executing and creating anything, so this
    /// denies all filesystem access on every Landlock kernel (5.13+), and
    /// "fully enforced" is achievable without depending on newer ABIs.
    fn landlock(report: &mut SandboxReport) {
        let status = Ruleset::default()
            .handle_access(AccessFs::from_all(ABI::V1))
            .and_then(|r| r.create())
            .and_then(|r| r.restrict_self());
        match status {
            Ok(s) if s.ruleset == RulesetStatus::FullyEnforced => report.landlock = true,
            Ok(s) => report
                .problems
                .push(format!("landlock not fully enforced: {:?}", s.ruleset)),
            Err(e) => report.problems.push(format!("landlock: {e}")),
        }
    }

    fn seccomp(report: &mut SandboxReport) {
        match build_and_install() {
            Ok(()) => report.seccomp = true,
            Err(e) => report.problems.push(format!("seccomp: {e}")),
        }
    }

    fn arch() -> Result<TargetArch, String> {
        std::env::consts::ARCH
            .try_into()
            .map_err(|e| format!("unsupported architecture: {e:?}"))
    }

    /// Stacked filters. The kernel applies the most restrictive answer of all
    /// installed filters (KILL > ERRNO > ALLOW), which lets us return errors
    /// for a few syscalls alongside an allowlist, something a single
    /// seccompiler filter (one match action) cannot:
    ///
    /// 1. `ENOSYS`, so the caller takes its fallback path:
    ///    - `clone3` passes its flags in a struct seccomp cannot read, so it
    ///      cannot be limited to threads; glibc falls back to plain `clone`,
    ///      which can.
    ///    - `memfd_create`: wasmtime's copy-on-write memory images. It falls
    ///      back to initialising memory eagerly, and the worker never holds
    ///      an anonymous file.
    /// 2. Opening or probing a PATH → `EACCES` ([`path_syscalls`]).
    ///    wasmtime's compiler asks std how many CPUs it may use, and std
    ///    reads cgroup files to answer; it copes with a refusal. Landlock
    ///    refuses every open anyway, so an error here grants nothing, and
    ///    killing would only break compilation. The `access` family is
    ///    included because Landlock does not cover it: it would otherwise
    ///    reveal which files exist.
    /// 3. `prctl(PR_SET_VMA)` → `EINVAL`. mimalloc names each arena it
    ///    reserves; many kernels lack `CONFIG_ANON_VMA_NAME` and answer
    ///    `EINVAL` anyway, and mimalloc ignores the answer. Killing on it
    ///    killed a worker whenever a run needed a NEW arena after the sandbox
    ///    was installed, which is load-dependent and so intermittent.
    /// 4. The allowlist ([`allowed_syscalls`]), with `clone` limited to
    ///    thread creation and `prctl` to `PR_SET_NAME` (and `PR_SET_VMA`, for
    ///    filter 3 to answer). Everything else —
    ///    `socket`, `execve`, `fork`, `ptrace`, … — kills the process.
    fn build_and_install() -> Result<(), String> {
        let arch = arch()?;

        let errno_filter = |syscalls: &[i64], errno: i32| -> Result<BpfProgram, String> {
            let rules = syscalls.iter().map(|nr| (*nr, vec![])).collect();
            SeccompFilter::new(
                rules,
                SeccompAction::Allow,
                SeccompAction::Errno(errno as u32),
                arch,
            )
            .map_err(|e| e.to_string())?
            .try_into()
            .map_err(|e| format!("{e:?}"))
        };
        let deny_clone3 = errno_filter(&[libc::SYS_clone3, libc::SYS_memfd_create], libc::ENOSYS)?;
        let deny_open = errno_filter(path_syscalls(), libc::EACCES)?;
        let deny_vma_name: BpfProgram = SeccompFilter::new(
            [(libc::SYS_prctl, vec![prctl_option(PR_SET_VMA)?])].into(),
            SeccompAction::Allow,
            SeccompAction::Errno(libc::EINVAL as u32),
            arch,
        )
        .map_err(|e| e.to_string())?
        .try_into()
        .map_err(|e| format!("{e:?}"))?;

        let allow = SeccompFilter::new(
            allowed_syscalls()?,
            SeccompAction::KillProcess,
            SeccompAction::Allow,
            arch,
        )
        .map_err(|e| e.to_string())?;

        let allow: BpfProgram = allow.try_into().map_err(|e| format!("{e:?}"))?;
        // TSYNC: apply to every thread. The worker is single-threaded at this
        // point, but this keeps the guarantee if that ever changes.
        //
        // The allowlist goes on LAST: seccompiler calls
        // `prctl(PR_SET_NO_NEW_PRIVS)` before each install, which the
        // allowlist kills.
        seccompiler::apply_filter_all_threads(&deny_clone3).map_err(|e| e.to_string())?;
        seccompiler::apply_filter_all_threads(&deny_open).map_err(|e| e.to_string())?;
        seccompiler::apply_filter_all_threads(&deny_vma_name).map_err(|e| e.to_string())?;
        seccompiler::apply_filter_all_threads(&allow).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// The syscalls wasmtime, Extism, the Rust runtime and the RPC loop need.
    ///
    /// **Established by tracing, not guesswork** (`strace -f` over the worker
    /// running every test fixture), and pinned by `tests/plugin_worker.rs`: a
    /// wasmtime upgrade that needs a new syscall kills the worker in CI, not
    /// in production. Notably absent: `open*`, `socket`, `connect`, `execve`,
    /// `ptrace`, `kill`, `fork`.
    pub(super) fn allowed_syscalls() -> Result<BTreeMap<i64, Vec<SeccompRule>>, String> {
        let unconditional: &[i64] = &[
            // The RPC loop on stdin/stdout and the stderr log.
            libc::SYS_read,
            libc::SYS_write,
            libc::SYS_readv,
            libc::SYS_writev,
            libc::SYS_close,
            libc::SYS_ppoll,
            // Memory: wasmtime maps linear memories and JIT code (`mprotect`
            // to PROT_EXEC), the allocator grows the heap.
            libc::SYS_mmap,
            libc::SYS_munmap,
            libc::SYS_mprotect,
            libc::SYS_mremap,
            libc::SYS_madvise,
            libc::SYS_brk,
            // wasmtime flushes the icache of other cores after writing code.
            libc::SYS_membarrier,
            // Signals: wasmtime traps out-of-bounds memory access through
            // SIGSEGV handlers on an alternate stack.
            libc::SYS_rt_sigaction,
            libc::SYS_rt_sigprocmask,
            libc::SYS_rt_sigreturn,
            libc::SYS_sigaltstack,
            // Threads: Extism's timeout uses a timer thread.
            libc::SYS_futex,
            libc::SYS_set_robust_list,
            libc::SYS_rseq,
            libc::SYS_set_tid_address,
            libc::SYS_gettid,
            libc::SYS_getpid,
            libc::SYS_sched_yield,
            libc::SYS_sched_getaffinity,
            // Time, randomness, exit.
            libc::SYS_clock_gettime,
            libc::SYS_clock_nanosleep,
            libc::SYS_nanosleep,
            libc::SYS_getrandom,
            libc::SYS_exit,
            libc::SYS_exit_group,
            // Allowed here so the allowlist does not kill on them; the errno
            // filters answer them first (see `build_and_install`).
            libc::SYS_clone3,
            libc::SYS_memfd_create,
        ];
        let mut rules: BTreeMap<i64, Vec<SeccompRule>> =
            unconditional.iter().map(|nr| (*nr, vec![])).collect();
        for nr in arch_specific().iter().chain(path_syscalls()) {
            rules.insert(*nr, vec![]);
        }

        // `clone` only when it creates a THREAD: the flags must include
        // CLONE_THREAD. A plain fork has no reason to exist in the worker.
        let thread_flag = libc::CLONE_THREAD as u64;
        rules.insert(
            libc::SYS_clone,
            vec![
                SeccompRule::new(vec![
                    SeccompCondition::new(
                        0,
                        SeccompCmpArgLen::Qword,
                        SeccompCmpOp::MaskedEq(thread_flag),
                        thread_flag,
                    )
                    .map_err(|e| e.to_string())?,
                ])
                .map_err(|e| e.to_string())?,
            ],
        );
        // `prctl` only to name a thread (the Rust runtime names its threads),
        // or a mapping, which filter 3 answers `EINVAL` before this sees it.
        rules.insert(
            libc::SYS_prctl,
            vec![
                prctl_option(libc::PR_SET_NAME as u64)?,
                prctl_option(PR_SET_VMA)?,
            ],
        );
        Ok(rules)
    }

    /// `prctl(PR_SET_VMA, …)`: linux/prctl.h, not in every libc release.
    pub(super) const PR_SET_VMA: u64 = 0x5356_4d41;

    /// A rule matching `prctl` whose option (argument 0) is `option`.
    fn prctl_option(option: u64) -> Result<SeccompRule, String> {
        SeccompRule::new(vec![
            SeccompCondition::new(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Eq, option)
                .map_err(|e| e.to_string())?,
        ])
        .map_err(|e| e.to_string())
    }

    /// Syscalls that name a filesystem PATH, answered `EACCES`.
    #[cfg(target_arch = "x86_64")]
    fn path_syscalls() -> &'static [i64] {
        &[
            libc::SYS_open,
            libc::SYS_openat,
            libc::SYS_openat2,
            libc::SYS_access,
            libc::SYS_faccessat,
            libc::SYS_faccessat2,
        ]
    }

    #[cfg(not(target_arch = "x86_64"))]
    fn path_syscalls() -> &'static [i64] {
        &[
            libc::SYS_openat,
            libc::SYS_openat2,
            libc::SYS_faccessat,
            libc::SYS_faccessat2,
        ]
    }

    #[cfg(target_arch = "x86_64")]
    fn arch_specific() -> &'static [i64] {
        &[libc::SYS_poll, libc::SYS_arch_prctl]
    }

    #[cfg(not(target_arch = "x86_64"))]
    fn arch_specific() -> &'static [i64] {
        &[]
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use super::SandboxReport;

    /// macOS and anything else: a separate process with an empty environment
    /// and core dumps off, but no Landlock or seccomp. Reported as partial, so
    /// the server refuses it unless partial sandboxing is allowed.
    pub(super) fn apply(report: &mut SandboxReport, _expected_parent: Option<u32>) {
        use rustix::process::{Resource, Rlimit, setrlimit};
        let zero = Rlimit {
            current: Some(0),
            maximum: Some(0),
        };
        report.rlimits = setrlimit(Resource::Core, zero).is_ok();
        report
            .problems
            .push("no Landlock or seccomp on this platform".to_string());
    }
}
