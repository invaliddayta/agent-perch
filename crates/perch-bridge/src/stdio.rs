//! Stdio NDJSON event loop for `perch ext-bridge`:
//! reads `HostMessage` lines from stdin, watches `inbox/` with inotify (libc), ticks every 200ms,
//! and writes `BridgeCommand` NDJSON lines to stdout.

use crate::engine::BridgeEngine;
use crate::protocol::{BridgeCommand, HostMessage};
use perch_core::fs_util::now_ms;
use perch_core::paths::Paths;
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// Minimal inotify watch on one directory: a thread sends `InboxEvent` on any
/// create/move/close-write/delete. Dropping it removes the watch, which wakes the reader
/// (IN_IGNORED) so it sees `stop` and exits; the shared fd closes with the last `Arc`.
struct DirWatch {
    fd: std::sync::Arc<std::os::fd::OwnedFd>,
    wd: i32,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl DirWatch {
    fn new(dir: &std::path::Path, tx: mpsc::Sender<Input>) -> Option<Self> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::ffi::OsStrExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let raw = unsafe { libc::inotify_init1(libc::IN_CLOEXEC) };
        if raw < 0 {
            return None;
        }
        let fd = Arc::new(unsafe { OwnedFd::from_raw_fd(raw) });
        let c = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
        let mask = libc::IN_CREATE | libc::IN_MOVED_TO | libc::IN_CLOSE_WRITE | libc::IN_DELETE | libc::IN_MOVED_FROM;
        let wd = unsafe { libc::inotify_add_watch(fd.as_raw_fd(), c.as_ptr(), mask) };
        if wd < 0 {
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let (rfd, rstop) = (fd.clone(), stop.clone());
        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                let n = unsafe { libc::read(rfd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                if rstop.load(Ordering::SeqCst) || n <= 0 || tx.send(Input::InboxEvent).is_err() {
                    break;
                }
            }
        });
        Some(DirWatch { fd, wd, stop })
    }
}

impl Drop for DirWatch {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        unsafe { libc::inotify_rm_watch(self.fd.as_raw_fd(), self.wd) };
    }
}

enum Input {
    Host(HostMessage),
    InboxEvent,
    Tick,
    Eof,
}

fn emit_commands<W: Write>(out: &mut W, cmds: &[BridgeCommand]) -> io::Result<()> {
    for cmd in cmds {
        let line = serde_json::to_string(cmd)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        out.write_all(line.as_bytes())?;
        out.write_all(b"\n")?;
    }
    if !cmds.is_empty() {
        out.flush()?;
    }
    Ok(())
}

/// Run the stdio NDJSON bridge until stdin closes.
pub fn run_stdio(paths: Paths) {
    // The bridge shares pi's terminal session and process group: a tmux kill-server, a closed
    // pane or a scope stop signals both. Under TS this logic lived inside pi and recorded the
    // signal before exiting; here pi forwards the signal to us, so we must outlive it: ignore
    // the terminating signals and end on stdin EOF (pi gone) instead.
    // SAFETY: setting signal dispositions to SIG_IGN before any thread exists.
    unsafe {
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGTERM, libc::SIG_IGN);
    }
    let (tx, rx) = mpsc::channel::<Input>();

    // Stdin reader thread
    let tx_stdin = tx.clone();
    thread::spawn(move || {
        let stdin = io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(text) => {
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if let Ok(msg) = serde_json::from_str::<HostMessage>(trimmed)
                        && tx_stdin.send(Input::Host(msg)).is_err() {
                            break;
                        }
                }
                Err(_) => break,
            }
        }
        let _ = tx_stdin.send(Input::Eof);
    });

    // Periodic 200ms ticker thread (drives 2s inbox poll, 15s heartbeat, 3s widget/dormant, 200ms post-abort)
    let tx_tick = tx.clone();
    thread::spawn(move || loop {
        thread::sleep(Duration::from_millis(200));
        if tx_tick.send(Input::Tick).is_err() {
            break;
        }
    });

    let mut engine = BridgeEngine::new(paths);
    let mut watched_dir: Option<PathBuf> = None;
    let mut _watcher: Option<DirWatch> = None;
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    for input in rx {
        let cmds = match input {
            Input::Host(msg) => engine.handle_host(msg, now_ms()),
            Input::InboxEvent => engine.on_inbox_event(now_ms()),
            Input::Tick => engine.tick(now_ms()),
            Input::Eof => break,
        };
        let want = engine.watch_dir();
        if want != watched_dir {
            _watcher = None;
            if let Some(dir) = &want {
                let _ = fs::create_dir_all(dir);
                _watcher = DirWatch::new(dir, tx.clone());
            }
            watched_dir = want;
        }
        if emit_commands(&mut out, &cmds).is_err() {
            break;
        }
    }
}
