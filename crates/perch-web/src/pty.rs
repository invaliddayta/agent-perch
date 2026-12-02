//! A child process on a pseudo-terminal (`libc::openpty`), for the browser terminals.
//! Output is read on a dedicated thread; input is written on another so a full PTY buffer never
//! stalls the async runtime.

use std::ffi::OsStr;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use tokio::sync::mpsc as tmpsc;

pub struct Pty {
    master: std::sync::Arc<OwnedFd>,
    pid: i32,
    input: mpsc::Sender<Vec<u8>>,
}

fn winsize(cols: u16, rows: u16) -> libc::winsize {
    libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 }
}

fn cloexec(fd: RawFd) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
    }
}

impl Pty {
    /// Start `program args` on a new PTY of `cols`×`rows`; output chunks arrive on the returned
    /// receiver, which closes when the child's side of the terminal is gone.
    pub fn spawn<I, S>(program: &str, args: I, env: &[(&str, &str)], cols: u16, rows: u16) -> io::Result<(Pty, tmpsc::Receiver<Vec<u8>>)>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut master: RawFd = -1;
        let mut slave: RawFd = -1;
        let ws = winsize(cols, rows);
        let rc = unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null(), &ws) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        let master = unsafe { OwnedFd::from_raw_fd(master) };
        let slave = unsafe { OwnedFd::from_raw_fd(slave) };
        cloexec(master.as_raw_fd());
        cloexec(slave.as_raw_fd());
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave.try_clone()?));
        for (k, v) in env {
            cmd.env(k, v);
        }
        unsafe {
            cmd.pre_exec(|| {
                // Own session with the PTY as controlling terminal (fd 0 is the slave here).
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn()?;
        drop(slave);
        drop(cmd);
        let pid = child.id() as i32;
        // Reap the child whenever it ends (never leave a zombie).
        std::thread::Builder::new().name("pty-wait".into()).spawn(move || {
            let mut child = child;
            let _ = child.wait();
        })?;
        let master = std::sync::Arc::new(master);
        let (out_tx, out_rx) = tmpsc::channel::<Vec<u8>>(64);
        let m = master.clone();
        std::thread::Builder::new().name("pty-read".into()).spawn(move || {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let n = unsafe { libc::read(m.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                if n < 0 {
                    if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    break; // EIO: the child side closed
                }
                if n == 0 || out_tx.blocking_send(buf[..n as usize].to_vec()).is_err() {
                    break;
                }
            }
        })?;
        let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>();
        let m = master.clone();
        std::thread::Builder::new().name("pty-write".into()).spawn(move || {
            while let Ok(data) = in_rx.recv() {
                let mut off = 0;
                while off < data.len() {
                    let n = unsafe { libc::write(m.as_raw_fd(), data[off..].as_ptr().cast(), data.len() - off) };
                    if n < 0 {
                        if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        return;
                    }
                    off += n as usize;
                }
            }
        })?;
        Ok((Pty { master, pid, input: in_tx }, out_rx))
    }

    pub fn write(&self, data: &[u8]) {
        let _ = self.input.send(data.to_vec());
    }

    /// TIOCSWINSZ on the master: the kernel sends SIGWINCH to the child's foreground group.
    pub fn resize(&self, cols: u16, rows: u16) {
        let ws = winsize(cols, rows);
        unsafe {
            libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ as _, &ws);
        }
    }

    pub fn kill(&self) {
        unsafe {
            libc::kill(self.pid, libc::SIGTERM);
        }
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        self.kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn echo_through_a_pty() {
        let (pty, mut rx) = Pty::spawn("sh", ["-c", "stty size; read x; echo got-$x"], &[], 77, 22).unwrap();
        let mut out = String::new();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while !out.contains("22 77") {
            let Ok(Some(c)) = tokio::time::timeout_at(deadline, rx.recv()).await else { break };
            out.push_str(&String::from_utf8_lossy(&c));
        }
        assert!(out.contains("22 77"), "{out}");
        pty.write(b"abc\r");
        while !out.contains("got-abc") {
            let Ok(Some(c)) = tokio::time::timeout_at(deadline, rx.recv()).await else { break };
            out.push_str(&String::from_utf8_lossy(&c));
        }
        assert!(out.contains("got-abc"), "{out}");
    }
}
