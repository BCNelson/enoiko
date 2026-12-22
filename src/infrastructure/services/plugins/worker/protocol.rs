//! The server ⇄ worker wire protocol.
//!
//! Frames are a 4-byte big-endian length followed by that many bytes of JSON.
//! Every read is capped **before** allocating, because the worker is untrusted:
//! a compromised worker must not be able to make the server allocate an
//! arbitrary amount by announcing a huge frame.
//!
//! JSON rather than a binary encoding: the traffic is small (one frame per
//! invocation, plus one `Load` per worker start), it is debuggable with
//! `strace`, and serde already defines every type that crosses.

use std::io::{self, Read, Write};

use base64::Engine as _;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::super::runtime::InvokeOutcome;
use super::sandbox::SandboxReport;

/// Bumped on any incompatible change. The worker announces it in
/// [`FromWorker::Ready`] and the server refuses a mismatch, which can only
/// happen if the binary on disk is swapped mid-spawn.
pub const PROTOCOL_VERSION: u32 = 3;

/// Cap on a frame sent BY the worker. Holds an outcome plus capped log lines
/// (see [`MAX_LOG_LINES`] / [`MAX_LOG_LINE_BYTES`]), with room to spare.
pub const MAX_FROM_WORKER_FRAME: usize = 4 * 1024 * 1024;

/// Most log lines a worker returns for one invocation, and the most bytes per
/// line. Anything beyond is dropped in the worker and replaced by one marker
/// line, so the frame stays under [`MAX_FROM_WORKER_FRAME`].
pub const MAX_LOG_LINES: usize = 1000;
pub const MAX_LOG_LINE_BYTES: usize = 2048;

/// The limits the worker applies to the plugin. A copy of the relevant
/// `PluginConfig` fields; the worker has no environment to read config from.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerLimits {
    pub invocation_timeout_ms: u64,
    pub max_memory_pages: u32,
    pub max_input_bytes: usize,
    pub run_fuel: u64,
}

/// Server → worker.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToWorker {
    /// Compile this plugin and check it, answered by [`FromWorker::Loaded`].
    /// A worker loads exactly one plugin for its whole life.
    Load {
        plugin_id: String,
        /// The `.wasm`, base64-encoded.
        wasm_b64: String,
        required_exports: Vec<String>,
        limits: WorkerLimits,
    },
    /// Run one event handler, answered by [`FromWorker::Invoked`] — after
    /// any number of [`FromWorker::HostCall`] / [`ToWorker::HostResult`]
    /// exchanges while it runs.
    Invoke {
        export: String,
        invocation_id: String,
        input_json: String,
    },
    /// The server's reply to the worker's last [`FromWorker::HostCall`].
    HostResult { reply: String },
    /// Exit cleanly.
    Shutdown,
}

impl ToWorker {
    pub fn load(
        plugin_id: &str,
        wasm: &[u8],
        required_exports: &[String],
        limits: WorkerLimits,
    ) -> Self {
        ToWorker::Load {
            plugin_id: plugin_id.to_string(),
            wasm_b64: base64::engine::general_purpose::STANDARD.encode(wasm),
            required_exports: required_exports.to_vec(),
            limits,
        }
    }
}

/// Worker → server.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FromWorker {
    /// Sent once, after the sandbox is applied and before anything is read.
    Ready {
        protocol: u32,
        sandbox: SandboxReport,
    },
    /// The result of [`ToWorker::Load`]: `Ok`, or why the plugin cannot load.
    Loaded { outcome: InvokeOutcome },
    /// The result of [`ToWorker::Invoke`].
    Invoked {
        outcome: InvokeOutcome,
        logs: Vec<(String, String)>,
        fuel_used: u64,
    },
    /// The running plugin made a v1 host call. The worker blocks until the
    /// server's [`ToWorker::HostResult`]: the worker decides nothing.
    HostCall { op: String, request: String },
}

/// Why a frame could not be read.
#[derive(Debug)]
pub enum FrameError {
    /// The peer closed the stream cleanly between frames.
    Eof,
    /// The announced length is over the cap; nothing was allocated.
    TooLarge { len: usize, max: usize },
    /// I/O failed, including a read timeout.
    Io(io::Error),
    /// The bytes were not a valid frame of the expected type.
    Decode(String),
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FrameError::Eof => write!(f, "peer closed the connection"),
            FrameError::TooLarge { len, max } => {
                write!(f, "frame of {len} bytes exceeds the {max}-byte cap")
            }
            FrameError::Io(e) => write!(f, "i/o error: {e}"),
            FrameError::Decode(e) => write!(f, "malformed frame: {e}"),
        }
    }
}

impl FrameError {
    /// True when the error is a read timeout rather than a broken stream.
    pub fn is_timeout(&self) -> bool {
        matches!(
            self,
            FrameError::Io(e)
                if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)
        )
    }
}

/// Write one frame and flush it.
pub fn write_frame<W: Write, T: Serialize>(w: &mut W, msg: &T) -> io::Result<()> {
    let body = serde_json::to_vec(msg).map_err(io::Error::other)?;
    let len = u32::try_from(body.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame too large"))?;
    w.write_all(&len.to_be_bytes())?;
    w.write_all(&body)?;
    w.flush()
}

/// Read one frame of type `T`, refusing anything longer than `max` bytes.
pub fn read_frame<R: Read, T: DeserializeOwned>(r: &mut R, max: usize) -> Result<T, FrameError> {
    let mut len_buf = [0u8; 4];
    // A clean close lands exactly on a frame boundary; distinguish it from a
    // stream that breaks halfway through the length prefix.
    match r.read(&mut len_buf[..1]) {
        Ok(0) => return Err(FrameError::Eof),
        Ok(_) => {}
        Err(e) => return Err(FrameError::Io(e)),
    }
    r.read_exact(&mut len_buf[1..]).map_err(FrameError::Io)?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > max {
        return Err(FrameError::TooLarge { len, max });
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).map_err(FrameError::Io)?;
    serde_json::from_slice(&body).map_err(|e| FrameError::Decode(e.to_string()))
}

/// Decode a [`ToWorker::Load`] payload's wasm bytes.
pub fn decode_wasm(wasm_b64: &str) -> Result<Vec<u8>, String> {
    base64::engine::general_purpose::STANDARD
        .decode(wasm_b64)
        .map_err(|e| format!("bad wasm encoding: {e}"))
}

/// Apply the per-invocation log caps, appending one marker line when anything
/// was dropped so the plugin's log says so instead of silently ending.
pub fn cap_logs(mut logs: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut truncated = false;
    if logs.len() > MAX_LOG_LINES {
        logs.truncate(MAX_LOG_LINES);
        truncated = true;
    }
    for (_, msg) in logs.iter_mut() {
        if msg.len() > MAX_LOG_LINE_BYTES {
            let mut cut = MAX_LOG_LINE_BYTES;
            while !msg.is_char_boundary(cut) {
                cut -= 1;
            }
            msg.truncate(cut);
            msg.push('…');
            truncated = true;
        }
    }
    if truncated {
        logs.push((
            "warn".to_string(),
            format!(
                "plugin output truncated (at most {MAX_LOG_LINES} lines of \
                 {MAX_LOG_LINE_BYTES} bytes per invocation)"
            ),
        ));
    }
    logs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_round_trips() {
        let mut buf = Vec::new();
        write_frame(&mut buf, &ToWorker::Shutdown).unwrap();
        let back: ToWorker = read_frame(&mut buf.as_slice(), 1024).unwrap();
        assert!(matches!(back, ToWorker::Shutdown));
    }

    #[test]
    fn oversized_frame_is_refused_before_allocating() {
        // Regression pin: a worker is untrusted, so a length prefix announcing
        // 4 GiB must be refused on the prefix alone, not after a 4 GiB
        // allocation. Belongs here (unit) because it is a property of the
        // frame reader, whatever sends the frame.
        let mut buf = u32::MAX.to_be_bytes().to_vec();
        buf.extend_from_slice(b"{}");
        let err = read_frame::<_, ToWorker>(&mut buf.as_slice(), 1024).unwrap_err();
        assert!(
            matches!(err, FrameError::TooLarge { max: 1024, .. }),
            "{err}"
        );
    }

    #[test]
    fn clean_close_is_eof_and_torn_prefix_is_io() {
        let empty: &[u8] = &[];
        assert!(matches!(
            read_frame::<_, ToWorker>(&mut &*empty, 1024),
            Err(FrameError::Eof)
        ));
        let torn: &[u8] = &[0, 0];
        assert!(matches!(
            read_frame::<_, ToWorker>(&mut &*torn, 1024),
            Err(FrameError::Io(_))
        ));
    }

    #[test]
    fn logs_are_capped_with_a_marker() {
        let many: Vec<_> = (0..MAX_LOG_LINES + 5)
            .map(|i| ("info".to_string(), format!("line {i}")))
            .collect();
        let capped = cap_logs(many);
        assert_eq!(capped.len(), MAX_LOG_LINES + 1);
        assert!(capped.last().unwrap().1.contains("truncated"));

        let long = vec![("info".to_string(), "é".repeat(MAX_LOG_LINE_BYTES))];
        let capped = cap_logs(long);
        assert!(capped[0].1.len() <= MAX_LOG_LINE_BYTES + '…'.len_utf8());
        assert_eq!(capped.len(), 2);
    }

    #[test]
    fn wasm_survives_the_load_frame() {
        let wasm = vec![0u8, 97, 115, 109, 1, 0, 0, 0, 255];
        let limits = WorkerLimits {
            invocation_timeout_ms: 250,
            max_memory_pages: 16,
            max_input_bytes: 1024,
            run_fuel: 1_000_000,
        };
        let mut buf = Vec::new();
        write_frame(&mut buf, &ToWorker::load("p", &wasm, &[], limits)).unwrap();
        let back: ToWorker = read_frame(&mut buf.as_slice(), 1 << 20).unwrap();
        match back {
            ToWorker::Load { wasm_b64, .. } => assert_eq!(decode_wasm(&wasm_b64).unwrap(), wasm),
            other => panic!("unexpected {other:?}"),
        }
    }
}
