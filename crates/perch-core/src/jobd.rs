//! Worker-facing grammar for the host job broker. Authority belongs to the broker's
//! per-launch socket, not to any name, identity, unit or host path in a request.
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub const MAX_REQUEST: usize = 128 * 1024;

/// Materialized by the trusted broker, not deserialized directly from worker RPC.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Payload {
    pub identity: crate::Identity,
    pub agent: String,
    pub cwd: String,
    pub env: Vec<(String, String)>,
    pub argv: Vec<String>,
    pub(crate) workspace: Option<crate::workspace::Workspace>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub args: Vec<String>,
    pub cwd: String,
    pub env: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewFileMeta {
    pub name: String,
    pub source_path: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Run {
        options: Vec<String>,
        cwd: String,
        env: Vec<(String, String)>,
        argv: Vec<String>,
        profile: bool,
    },
    Query(Vec<String>),
    /// Sandboxed `perch review add`: files are opened inside the worker's sandbox and passed via `SCM_RIGHTS`.
    ReviewAdd {
        from: Option<String>,
        title: String,
        request: String,
        files: Vec<ReviewFileMeta>,
    },
    /// Host-brokered self-only scheduling for sandboxed workers (`schedule` tool / `perch at|every|schedule`).
    Schedule {
        args: Vec<String>,
    },
    /// Host-brokered waking-job check for this worker (sandboxed workers hide `agent-job` and systemd units).
    Waking,
}

fn job_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 40
        && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        && !s.starts_with('-')
        && !s.ends_with('-')
}

fn env_name(s: &str) -> bool {
    let mut b = s.bytes();
    matches!(b.next(), Some(c) if c.is_ascii_alphabetic() || c == b'_')
        && b.all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

fn job_size(s: &str) -> bool {
    let split = s.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(s.len());
    let (n, unit) = s.split_at(split);
    n.parse::<f64>().is_ok_and(|n| n > 0.0 && n <= 1_000_000.0)
        && matches!(unit.to_ascii_uppercase().as_str(), "" | "K" | "M" | "MB" | "MIB" | "G" | "GB" | "GIB" | "T")
}

fn absolute_cwd(s: &str) -> bool {
    Path::new(s).is_absolute() && !s.contains('\0') && !s.contains('\n')
}

impl Request {
    pub fn validate(self) -> Result<Action, String> {
        let Request { args, cwd, mut env } = self;
        if args.iter().any(|s| s.contains('\0')) || !absolute_cwd(&cwd) {
            return Err("invalid job argument or working directory".into());
        }
        if env.len() > 512 || env.iter().any(|(k, v)| !env_name(k) || v.contains('\0')) {
            return Err("invalid job environment".into());
        }
        if args.first().is_some_and(|c| c == "review-add") {
            return review_add(args);
        }
        if args.first().is_some_and(|c| c == "schedule") {
            return schedule_action(args);
        }
        if args.len() == 1 && args[0] == "waking" {
            return Ok(Action::Waking);
        }
        let mut args = args.into_iter();
        let command = args.next().ok_or("missing job command")?;
        let profile = command == "gpu-profile";
        if command != "run" && !profile {
            return query(command, args.collect());
        }
        let mut options = Vec::new();
        let mut target = cwd;
        let mut delim = false;
        while let Some(arg) = args.next() {
            if arg == "--" {
                delim = true;
                break;
            }
            let (flag, inline) = arg.split_once('=').map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
            if matches!(flag, "--gpu" | "--exclusive" | "--no-notify" | "--idle-io") && inline.is_none() {
                options.push(arg);
                continue;
            }
            let value = inline.map(str::to_string).or_else(|| args.next()).ok_or("missing job option value")?;
            match flag {
                "--dir" if absolute_cwd(&value) => target = value,
                "--env" => {
                    let (key, value) = value.split_once('=').ok_or("--env needs KEY=VALUE")?;
                    if !env_name(key) || env.len() >= 512 {
                        return Err("invalid job environment key or count".into());
                    }
                    env.push((key.into(), value.into()));
                }
                "--name" if job_name(&value) => options.push(format!("{flag}={value}")),
                "--mem" | "--vram" if job_size(&value) => options.push(format!("{flag}={value}")),
                "--nice" if value.parse::<u8>().is_ok_and(|n| n <= 19) => options.push(format!("{flag}={value}")),
                "--reason" if value.len() <= 400 && !value.contains(['\n', '\r']) => options.push(format!("{flag}={value}")),
                _ => return Err(format!("invalid or unsupported job run option: {flag}")),
            }
        }
        let mut argv: Vec<_> = args.collect();
        if !delim || argv.is_empty() || argv[0].is_empty() {
            return Err("job run requires -- before the command".into());
        }
        if argv.len() == 1 && argv[0].contains(char::is_whitespace) {
            argv.splice(0..0, ["bash".into(), "-c".into()]);
        }
        Ok(Action::Run { options, cwd: target, env, argv, profile })
    }
}

fn query(command: String, mut args: Vec<String>) -> Result<Action, String> {
    let valid = match command.as_str() {
        "status" | "list" | "ls" => args.is_empty() || (args.len() == 1 && job_name(&args[0])),
        "stop" | "log" => args.len() == 1 && job_name(&args[0]),
        "wait" => match args.as_slice() {
            [name] => job_name(name),
            [name, max] => job_name(name) && max.strip_prefix("--max=").is_some_and(valid_wait),
            [name, flag, max] => job_name(name) && flag == "--max" && valid_wait(max),
            _ => false,
        },
        _ => false,
    };
    if !valid {
        return Err("unsupported job command or arguments".into());
    }
    args.insert(0, command);
    Ok(Action::Query(args))
}

fn review_add(args: Vec<String>) -> Result<Action, String> {
    if args.len() < 6 || !(args.len() - 4).is_multiple_of(2) {
        return Err("invalid review-add request".into());
    }
    let from = (!args[1].is_empty()).then(|| args[1].clone());
    if let Some(ref f) = from
        && !crate::store::is_valid_name(f)
    {
        return Err("Source must be a worker name (lowercase letters, digits and dashes).".into());
    }
    let title = args[2].clone();
    let request = args[3].clone();
    let file_pairs = &args[4..];
    let n = file_pairs.len() / 2;
    if n == 0 || n > perch_types::REVIEW_MAX_FILES {
        return Err("Give 1 to 6 local media files.".into());
    }
    let mut files = Vec::with_capacity(n);
    for chunk in file_pairs.as_chunks::<2>().0 {
        if chunk[0].is_empty() || chunk[0].len() > 255 || chunk[1].len() > 4096 {
            return Err("invalid review file metadata".into());
        }
        files.push(ReviewFileMeta {
            name: chunk[0].clone(),
            source_path: (!chunk[1].is_empty()).then(|| chunk[1].clone()),
        });
    }
    Ok(Action::ReviewAdd { from, title, request, files })
}

fn schedule_action(mut args: Vec<String>) -> Result<Action, String> {
    args.remove(0); // drop "schedule"
    let valid = match args.first().map(String::as_str) {
        Some("list") => args.len() == 1,
        Some("cancel") => args.len() == 2 && !args[1].is_empty() && args[1].len() <= 80,
        Some("create") => {
            args.len() == 5
                && args[1].len() <= 80
                && args[2].len() <= 200
                && args[3].len() <= 100
                && !args[4].trim().is_empty()
                && args[4].len() <= 16_384
                && (!args[1].is_empty() ^ !args[2].is_empty())
        }
        _ => false,
    };
    if !valid {
        return Err("schedule: workers may only list, cancel, or create self-targeted message schedules".into());
    }
    Ok(Action::Schedule { args })
}

fn valid_wait(n: &str) -> bool {
    n.parse::<u16>().is_ok_and(|n| n <= 570) && n.bytes().all(|c| c.is_ascii_digit())
}

const MAX_REPLY: usize = 512 * 1024;

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Reply {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Reply {
    fn invalid(error: &str) -> Self {
        Self { status: 2, stdout: String::new(), stderr: format!("jobd: {error}\n") }
    }
}

fn bounded_json<T: serde::de::DeserializeOwned>(source: &mut impl Read, max: usize) -> io::Result<T> {
    let mut bytes = Vec::new();
    source.take(max as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > max {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "jobd message too large"));
    }
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

fn peer_uid(sock: &UnixStream) -> io::Result<u32> {
    let mut cred = std::mem::MaybeUninit::<libc::ucred>::uninit();
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: sock is live, cred is writable for len bytes; getsockopt initializes it on success.
    let rc = unsafe {
        libc::getsockopt(sock.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, cred.as_mut_ptr().cast(), &mut len)
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    if len as usize != std::mem::size_of::<libc::ucred>() {
        return Err(io::Error::other("invalid peer credentials"));
    }
    // SAFETY: on success the kernel wrote one ucred.
    Ok(unsafe { cred.assume_init() }.uid)
}

const MAX_PASS_FDS: usize = perch_types::REVIEW_MAX_FILES;

fn send_with_fds(sock: &mut UnixStream, data: &[u8], fds: &[RawFd]) -> io::Result<()> {
    if fds.is_empty() {
        return sock.write_all(data);
    }
    if data.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty payload for SCM_RIGHTS"));
    }
    if fds.len() > MAX_PASS_FDS {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "too many file descriptors"));
    }
    let fds_bytes = std::mem::size_of_val(fds);
    // SAFETY: CMSG_SPACE computes the aligned ancillary buffer length for `fds_bytes`.
    let space = unsafe { libc::CMSG_SPACE(fds_bytes as libc::c_uint) } as usize;
    let mut cbuf = vec![0u64; space.div_ceil(std::mem::size_of::<u64>())];
    let first_len = data.len().min(4096);
    let mut iov = libc::iovec {
        iov_base: data.as_ptr() as *mut libc::c_void,
        iov_len: first_len,
    };
    // SAFETY: zeroed msghdr with valid iov and aligned cbuf of length `space`.
    let sent = unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr().cast();
        msg.msg_controllen = space as _;
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        if cmsg.is_null() {
            return Err(io::Error::other("CMSG_FIRSTHDR returned null"));
        }
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(fds_bytes as libc::c_uint) as _;
        std::ptr::copy_nonoverlapping(fds.as_ptr().cast::<u8>(), libc::CMSG_DATA(cmsg), fds_bytes);
        loop {
            let n = libc::sendmsg(sock.as_raw_fd(), &msg, libc::MSG_NOSIGNAL);
            if n >= 0 {
                break n as usize;
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    };
    if sent < data.len() {
        sock.write_all(&data[sent..])?;
    }
    Ok(())
}

fn recv_bounded_with_fds(sock: &mut UnixStream, max: usize, max_fds: usize) -> io::Result<(Vec<u8>, Vec<OwnedFd>)> {
    let mut bytes = Vec::new();
    let mut fds: Vec<OwnedFd> = Vec::new();
    let mut buf = [0u8; 4096];
    let cmsg_fds_bytes = (max_fds + 2) * std::mem::size_of::<RawFd>();
    // SAFETY: CMSG_SPACE computes the aligned ancillary buffer length.
    let space = unsafe { libc::CMSG_SPACE(cmsg_fds_bytes as libc::c_uint) } as usize;
    let mut cbuf = vec![0u64; space.div_ceil(std::mem::size_of::<u64>())];

    loop {
        let mut iov = libc::iovec {
            iov_base: buf.as_mut_ptr().cast(),
            iov_len: buf.len(),
        };
        // SAFETY: zeroed msghdr with valid iov and aligned cbuf; MSG_CMSG_CLOEXEC marks received FDs CLOEXEC.
        let (n, trunc, batch) = unsafe {
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = cbuf.as_mut_ptr().cast();
            msg.msg_controllen = space as _;
            let n = loop {
                let rc = libc::recvmsg(sock.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC);
                if rc >= 0 {
                    break rc as usize;
                }
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::Interrupted {
                    return Err(err);
                }
            };
            let trunc = (msg.msg_flags & libc::MSG_CTRUNC) != 0;
            let mut batch = Vec::new();
            let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                    let hdr_len = libc::CMSG_LEN(0) as usize;
                    let total = (*cmsg).cmsg_len as usize;
                    if total >= hdr_len {
                        let count = (total - hdr_len) / std::mem::size_of::<RawFd>();
                        let ptr = libc::CMSG_DATA(cmsg);
                        for i in 0..count {
                            let mut fd: RawFd = 0;
                            std::ptr::copy_nonoverlapping(
                                ptr.add(i * std::mem::size_of::<RawFd>()),
                                (&mut fd as *mut RawFd).cast::<u8>(),
                                std::mem::size_of::<RawFd>(),
                            );
                            if fd >= 0 {
                                batch.push(OwnedFd::from_raw_fd(fd));
                            }
                        }
                    }
                }
                cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
            }
            (n, trunc, batch)
        };
        fds.extend(batch);
        if trunc || fds.len() > max_fds {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "too many jobd file descriptors"));
        }
        if n == 0 {
            break;
        }
        bytes.extend_from_slice(&buf[..n]);
        if bytes.len() > max {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "jobd message too large"));
        }
    }
    Ok((bytes, fds))
}

/// Serve one RPC on an already scoped socket. EOF delimits each JSON value; the client's
/// write side is closed before it starts reading. The handler only sees validated requests.
fn serve_one_with_fds(
    mut sock: UnixStream,
    expected_uid: u32,
    handler: impl FnOnce(Action, Vec<OwnedFd>) -> Reply,
) -> io::Result<()> {
    if peer_uid(&sock)? != expected_uid {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "jobd peer UID mismatch"));
    }
    sock.set_read_timeout(Some(Duration::from_secs(2)))?;
    sock.set_write_timeout(Some(Duration::from_secs(2)))?;
    let response = match recv_bounded_with_fds(&mut sock, MAX_REQUEST, MAX_PASS_FDS)
        .and_then(|(bytes, fds)| serde_json::from_slice::<Request>(&bytes).map(|r| (r, fds)).map_err(io::Error::other))
        .map_err(|e| e.to_string())
        .and_then(|(req, fds)| req.validate().map(|action| (action, fds)))
    {
        Ok((Action::ReviewAdd { from, title, request, files }, fds)) => {
            if files.len() != fds.len() {
                Reply::invalid("review file descriptor count mismatch")
            } else {
                handler(Action::ReviewAdd { from, title, request, files }, fds)
            }
        }
        Ok((action, fds)) => {
            if !fds.is_empty() {
                Reply::invalid("unexpected file descriptors for jobd action")
            } else {
                handler(action, fds)
            }
        }
        Err(error) => Reply::invalid(&error),
    };
    let data = serde_json::to_vec(&response).map_err(io::Error::other)?;
    if data.len() > MAX_REPLY {
        serde_json::to_writer(&mut sock, &Reply::invalid("job output exceeds broker reply limit"))?;
    } else {
        sock.write_all(&data)?;
    }
    Ok(())
}

pub fn request(socket: &Path, req: &Request) -> io::Result<Reply> {
    request_with_fds(socket, req, &[])
}

fn request_with_fds(socket: &Path, req: &Request, fds: &[RawFd]) -> io::Result<Reply> {
    request_with_timeout(socket, req, fds, Duration::from_secs(590))
}

fn request_with_timeout(socket: &Path, req: &Request, fds: &[RawFd], read_timeout: Duration) -> io::Result<Reply> {
    let data = serde_json::to_vec(req).map_err(io::Error::other)?;
    if data.len() > MAX_REQUEST {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "job request exceeds broker limit"));
    }
    let mut sock = UnixStream::connect(socket)?;
    sock.set_read_timeout(Some(read_timeout))?;
    sock.set_write_timeout(Some(Duration::from_secs(2)))?;
    send_with_fds(&mut sock, &data, fds)?;
    sock.shutdown(Shutdown::Write)?;
    bounded_json(&mut sock, MAX_REPLY)
}

/// Submit a review from inside a sandboxed worker by opening each media file inside the
/// sandbox (kernel-enforcing the worker's mount namespace) and passing the FDs via `SCM_RIGHTS`.
pub fn request_review_add(
    socket: &Path,
    from: Option<&str>,
    title: &str,
    request_text: &str,
    files: &[&Path],
) -> Result<Reply, String> {
    if files.is_empty() || files.len() > perch_types::REVIEW_MAX_FILES {
        return Err("Give 1 to 6 local media files.".into());
    }
    let mut opened: Vec<File> = Vec::with_capacity(files.len());
    let mut args: Vec<String> = Vec::with_capacity(4 + files.len() * 2);
    args.push("review-add".into());
    args.push(from.unwrap_or("").to_string());
    args.push(title.to_string());
    args.push(request_text.to_string());
    for (i, path) in files.iter().enumerate() {
        if !crate::reviews::has_supported_review_ext(path) {
            return Err(format!("File {}: use MP4, MP3, WAV, PNG, JPEG, WebP or GLB.", i + 1));
        }
        let file = crate::reviews::open_readonly_nofollow(path).map_err(|_| {
            format!("File {}: could not open a local file (symlinks are not accepted).", i + 1)
        })?;
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("file").to_string();
        let source_path = std::fs::canonicalize(path)
            .ok()
            .or_else(|| {
                if path.is_absolute() {
                    Some(path.to_path_buf())
                } else {
                    std::env::current_dir().ok().map(|d| d.join(path))
                }
            })
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        args.push(name);
        args.push(source_path);
        opened.push(file);
    }
    let raw_fds: Vec<RawFd> = opened.iter().map(AsRawFd::as_raw_fd).collect();
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "/".into());
    let req = Request { args, cwd, env: Vec::new() };
    request_with_fds(socket, &req, &raw_fds).map_err(|e| format!("review broker: {e}"))
}

/// Invoke a worker-scoped schedule operation through the host job broker (`PERCH_JOB_SOCKET`).
pub fn request_schedule(socket: &Path, sub_args: Vec<String>) -> Result<Reply, String> {
    let mut args = Vec::with_capacity(sub_args.len() + 1);
    args.push("schedule".into());
    args.extend(sub_args);
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "/".into());
    let req = Request { args, cwd, env: Vec::new() };
    request(socket, &req).map_err(|e| format!("schedule broker: {e}"))
}

/// Query this worker's waking `job run` jobs on the host via `PERCH_JOB_SOCKET`.
pub fn request_waking(socket: &Path) -> Result<perch_types::Background, String> {
    let req = Request { args: vec!["waking".into()], cwd: "/".into(), env: Vec::new() };
    let reply = request_with_timeout(socket, &req, &[], Duration::from_secs(2)).map_err(|e| format!("waking broker: {e}"))?;
    if reply.status != 0 {
        let err = reply.stderr.trim();
        return Err(if err.is_empty() { format!("waking broker failed (exit {})", reply.status) } else { err.to_string() });
    }
    serde_json::from_str(&reply.stdout).map_err(|e| format!("waking broker json: {e}"))
}

/// Trusted context for a worker launch. Nothing in a client request can set these fields.
#[derive(Debug)]
struct Broker {
    agent: String,
    identity: crate::Identity,
    job: PathBuf,
    perch: PathBuf,
    home: PathBuf,
    run_root: PathBuf,
    runtime: PathBuf,
    workspace: Option<crate::workspace::Workspace>,
}

impl Broker {
    fn host_job(&self) -> Command {
        let mut c = Command::new(&self.job);
        c.env_clear().current_dir(&self.home).stdin(Stdio::null());
        for key in ["PATH", "XDG_STATE_HOME", "XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS", "PI_CODING_AGENT_DIR"] {
            if let Some(value) = std::env::var_os(key) { c.env(key, value); }
        }
        c.env("HOME", &self.home)
            .env("PERCH_HOME", &self.run_root)
            .env("PERCH_NAME", &self.agent)
            .env("PERCH_SESSION", &self.agent)
            .env("PERCH_CLI", &self.perch)
            .env("JOB_SCOPED", "1");
        c
    }

    fn handle(&self, action: Action, fds: Vec<OwnedFd>) -> Reply {
        self.dispatch(action, fds).unwrap_or_else(|err| Reply::invalid(&err.to_string()))
    }

    fn review_add(
        &self,
        from: Option<String>,
        title: String,
        request: String,
        files: Vec<ReviewFileMeta>,
        fds: Vec<OwnedFd>,
    ) -> Reply {
        if let Some(ref requested) = from
            && requested != &self.agent
        {
            return Reply {
                status: 1,
                stdout: String::new(),
                stderr: format!(
                    "perch review: sandboxed worker `{}` cannot submit a review as `{requested}`\n",
                    self.agent
                ),
            };
        }
        let inputs = files
            .into_iter()
            .zip(fds)
            .map(|(meta, fd)| crate::reviews::ReviewFileInput {
                file: File::from(fd),
                name: meta.name,
                source_path: meta.source_path,
            })
            .collect();
        let paths = crate::Paths { root: self.run_root.clone() };
        match crate::reviews::add_review_from_files(&paths, &title, &request, &self.agent, inputs) {
            Ok(item) => Reply {
                status: 0,
                stdout: format!("Queued for Overview → Needs review ({} files).\n", item.files.len()),
                stderr: String::new(),
            },
            Err(e) => Reply {
                status: 1,
                stdout: String::new(),
                stderr: format!("perch review: {e}\n"),
            },
        }
    }

    fn schedule(&self, args: Vec<String>) -> Reply {
        let paths = crate::Paths { root: self.run_root.clone() };
        match crate::schedule::execute_worker_op(&paths, &self.agent, &args, crate::fs_util::now_ms()) {
            Ok(text) => Reply { status: 0, stdout: format!("{text}\n"), stderr: String::new() },
            Err(e) => Reply { status: 1, stdout: String::new(), stderr: format!("{e}\n") },
        }
    }

    fn waking(&self) -> Reply {
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty()).map(PathBuf::from);
        let state_home = env("XDG_STATE_HOME").unwrap_or_else(|| self.home.join(".local/state"));
        let units = self.runtime.join("systemd/units");
        let dirs = crate::background::Dirs {
            subagent_runs: PathBuf::new(),
            job_state: env("PERCH_JOB_STATE").unwrap_or_else(|| state_home.join("agent-job")),
            job_units: env("PERCH_JOB_UNITS").or_else(|| units.is_dir().then_some(units)),
        };
        let bg = crate::background::waking_jobs(&dirs, &self.agent);
        match serde_json::to_string(&bg) {
            Ok(stdout) => Reply { status: 0, stdout, stderr: String::new() },
            Err(e) => Reply { status: 1, stdout: String::new(), stderr: format!("waking encode: {e}\n") },
        }
    }

    fn dispatch(&self, action: Action, fds: Vec<OwnedFd>) -> io::Result<Reply> {
        let mut cmd = self.host_job();
        let _plan = match action {
            Action::ReviewAdd { from, title, request, files } => {
                return Ok(self.review_add(from, title, request, files, fds));
            }
            Action::Schedule { args } => return Ok(self.schedule(args)),
            Action::Waking => return Ok(self.waking()),
            Action::Query(args) => { cmd.args(args); None }
            Action::Run { mut options, cwd, env, argv, profile } => {
                let mut file = tempfile::NamedTempFile::new_in(&self.runtime)?;
                let payload = Payload { identity: self.identity.clone(), agent: self.agent.clone(), cwd, env, argv, workspace: self.workspace.clone() };
                serde_json::to_writer(file.as_file_mut(), &payload).map_err(io::Error::other)?;
                let in_subagent = payload.env.iter().any(|(k, v)| k == "PI_SUBAGENT_CHILD" && v == "1");
                if in_subagent { cmd.env("PI_SUBAGENT_CHILD", "1"); }
                if let Some((_, session)) = payload.env.iter().find(|(k, _)| k == "PI_SESSION_ID")
                    && !session.contains(['\n', '\r'])
                    && session.len() <= 100
                {
                    cmd.env("PI_SESSION_ID", session);
                }
                if !options.iter().any(|option| option.starts_with("--name=")) {
                    // The scheduler only sees a display label, not the worker's argv or env.
                    let first = Path::new(&payload.argv[0]).file_name().and_then(|s| s.to_str()).unwrap_or("cmd");
                    let safe: String = first.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_').take(24).collect();
                    let clock = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_err(io::Error::other)?.as_millis();
                    options.push(format!("--name={}-{clock:x}", if safe.is_empty() { "cmd" } else { &safe }));
                }
                cmd.env("JOB_BROKER_PLAN", file.path()).env("JOB_BROKER_PERCH", &self.perch);
                cmd.arg(if profile { "gpu-profile" } else { "run" }).args(options).args(["--", "sandboxed-payload"]);
                Some(file)
            }
        };
        let result = cmd.output()?;
        Ok(Reply {
            status: result.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&result.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&result.stderr).into_owned(),
        })
    }
}

fn pinned_runner(home: &Path) -> Result<PathBuf, String> {
    let candidate = std::env::var_os("PERCH_JOB_RUNNER")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/bin/job"));
    let job = candidate.canonicalize().map_err(|e| format!("installed job runner: {e}"))?;
    if !job.is_file() {
        return Err(format!("job runner {} is not an executable file", job.display()));
    }
    Ok(job)
}

/// Start a sandbox with a capability socket that lives only as long as the launch.
/// The unit's PID remains owned by the trusted launcher, never by an RPC parameter.
pub fn wrap(paths: &crate::Paths, id: crate::Identity, agent: &str, cmd: &[String]) -> Result<i32, String> {
    if !id.is_sandboxed() || !crate::store::is_valid_name(agent) || agent == "boss" || cmd.is_empty() {
        return Err("expected a sandboxed worker and command".into());
    }
    let uid = unsafe { libc::geteuid() };
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(format!("/run/user/{uid}")));
    let home = crate::paths::user_home();
    let job = pinned_runner(&home)?;
    let workspace = if id.is_none() {
        Some(crate::workspace::Workspace::for_launch(paths, &home, agent)?)
    } else { None };
    let socket_dir = tempfile::Builder::new().prefix("pjob-").tempdir_in(&runtime).map_err(|e| e.to_string())?;
    let socket = socket_dir.path().join("s");
    let listener = UnixListener::bind(&socket).map_err(|e| e.to_string())?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let id_str = id.as_str().to_string();
    let broker = Arc::new(Broker {
        agent: agent.into(), identity: id,
        job,
        perch: std::env::current_exe().map_err(|e| e.to_string())?,
        home, run_root: paths.root.clone(), runtime: socket_dir.path().into(), workspace,
    });
    // The inner command execs bwrap in place, retaining the launch PID for OOM ordering.
    let mut child = Command::new(&broker.perch)
        .args(["job-sandbox", &id_str, agent])
        .arg(&socket).args(cmd).spawn().map_err(|e| e.to_string())?;
    let requests = Arc::new(AtomicUsize::new(0));
    loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            return Ok(status.code().unwrap_or(1));
        }
        match listener.accept() {
            Ok((sock, _)) if requests.fetch_add(1, Ordering::AcqRel) < 8 => {
                let broker = Arc::clone(&broker);
                let requests = Arc::clone(&requests);
                std::thread::spawn(move || {
                    let _ = serve_one_with_fds(sock, uid, |action, fds| broker.handle(action, fds));
                    requests.fetch_sub(1, Ordering::AcqRel);
                });
            }
            Ok(_) => { requests.fetch_sub(1, Ordering::AcqRel); }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(40));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e.to_string());
            }
        }
    }
}

pub fn exec_worker(paths: &crate::Paths, id: crate::Identity, agent: &str, socket: &Path, argv: &[String]) -> Result<(), String> {
    use crate::identity::{SandboxMode, sandbox_command};
    if !id.is_sandboxed() || !crate::store::is_valid_name(agent) || agent == "boss" || argv.is_empty() {
        return Err("invalid jobd worker launch".into());
    }
    let workspace = if id.is_none() {
        Some(crate::workspace::Workspace::for_launch(paths, &crate::paths::user_home(), agent)?)
    } else { None };
    let mut cmd = sandbox_command(paths, &id, Some(agent), argv, SandboxMode::Broker(socket, workspace.as_ref()))?;
    let runner = pinned_runner(&crate::paths::user_home())?;
    let client = std::env::current_exe().map_err(|e| e.to_string())?;
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs = runner.parent().into_iter().map(Path::to_owned).chain(std::env::split_paths(&path));
    cmd.env("PATH", std::env::join_paths(dirs).map_err(|e| e.to_string())?)
        .env("PERCH_JOB_CLIENT", client)
        .env_remove("PERCH_JOB_RUNNER")
        .env("PERCH_RUN_PID", std::process::id().to_string());
    Err(cmd.exec().to_string())
}

pub fn exec_payload(paths: &crate::Paths, plan: &Path, tmp: &Path) -> Result<(), String> {
    use crate::identity::{SandboxMode, sandbox_command};
    let mut file = std::fs::File::open(plan).map_err(|e| e.to_string())?;
    let payload: Payload = bounded_json(&mut file, MAX_REQUEST).map_err(|e| e.to_string())?;
    if !payload.identity.is_sandboxed() || !crate::store::is_valid_name(&payload.agent)
        || !absolute_cwd(&payload.cwd) || payload.argv.is_empty() || !tmp.is_absolute() {
        return Err("invalid trusted job payload".into());
    }
    if let Some(ws) = &payload.workspace {
        ws.verify(paths, &crate::paths::user_home(), &payload.agent)?;
    } else if payload.identity.is_none() {
        return Err("missing none job workspace grant".into());
    }
    let mut cmd = sandbox_command(paths, &payload.identity, Some(&payload.agent), &payload.argv, SandboxMode::Job(&payload, tmp))?;
    Err(cmd.exec().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(args: &[&str]) -> Request {
        Request { args: args.iter().map(|s| s.to_string()).collect(), cwd: "/work".into(), env: vec![] }
    }

    #[test]
    fn scheduler_only_gets_typed_resource_options() {
        let r = request(&[
            "run", "--gpu", "--vram", "300M", "--dir=/work/build", "--env", "FOO=a b", "--", "echo", "hi",
        ]);
        assert_eq!(r.validate().unwrap(), Action::Run {
            options: vec!["--gpu".into(), "--vram=300M".into()],
            cwd: "/work/build".into(),
            env: vec![("FOO".into(), "a b".into())],
            argv: vec!["echo".into(), "hi".into()],
            profile: false,
        });
    }

    #[test]
    fn malformed_wire_requests_never_reach_handler() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let responder = std::thread::spawn(move || {
            serve_one_with_fds(server, unsafe { libc::geteuid() }, |_, _| panic!("invalid request dispatched")).unwrap();
        });
        client.write_all(br#"{"args":["status"],"cwd":"/work","env":[],"identity":"host"}"#).unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        let reply: Reply = bounded_json(&mut client, MAX_REPLY).unwrap();
        assert_eq!(reply.status, 2);
        responder.join().unwrap();
    }

    #[test]
    fn refuses_non_capability_operations_and_ambiguous_options() {
        for args in [
            vec!["__exec", "x"], vec!["stop", "../x"], vec!["log", "x", "-f"],
            vec!["wait", "x", "--max=99999"], vec!["status", "-x"],
            vec!["run", "--name", "", "--", "true"],
            vec!["run", "--mem=x", "--", "true"],
            vec!["run", "--env", "BAD-KEY=x", "--", "true"],
            vec!["run", "--dir=relative", "--", "true"], vec!["run", "true"],
            vec!["review-add"], vec!["review-add", "", "T", "R"],
            vec!["review-add", "", "T", "R", "only-name"],
            vec!["review-add", "../bad", "T", "R", "a.png", "/tmp/a.png"],
        ] {
            assert!(request(&args).validate().is_err(), "{args:?}");
        }
    }

    #[test]
    fn broker_review_add_passes_fds_and_blocks_spoofing() {
        let tmp = tempfile::tempdir().unwrap();
        let run_root = tmp.path().join("perch");
        std::fs::create_dir_all(&run_root).unwrap();
        let sock_dir = tempfile::Builder::new().prefix("pjr-").tempdir_in("/tmp").unwrap();
        let sock_path = sock_dir.path().join("s");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let png = tmp.path().join("still.png");
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(&[0u8; 32]);
        std::fs::write(&png, bytes).unwrap();

        let broker = Arc::new(Broker {
            agent: "media-worker".into(),
            identity: crate::Identity::none(),
            job: PathBuf::from("/bin/true"),
            perch: PathBuf::from("/bin/true"),
            home: tmp.path().to_path_buf(),
            run_root: run_root.clone(),
            runtime: tmp.path().to_path_buf(),
            workspace: None,
        });
        let uid = unsafe { libc::geteuid() };
        let b_srv = Arc::clone(&broker);
        let server = std::thread::spawn(move || {
            for _ in 0..3 {
                let (sock, _) = listener.accept().unwrap();
                serve_one_with_fds(sock, uid, |action, fds| b_srv.handle(action, fds)).unwrap();
            }
        });

        let r1 = request_review_add(&sock_path, None, "Check cut", "Look ok?", &[png.as_path()]).unwrap();
        assert_eq!(r1.status, 0, "stderr={}", r1.stderr);
        assert!(r1.stdout.contains("Queued for Overview"));

        let r2 = request_review_add(&sock_path, Some("media-worker"), "Second cut", "Better?", &[png.as_path()]).unwrap();
        assert_eq!(r2.status, 0, "stderr={}", r2.stderr);

        let r3 = request_review_add(&sock_path, Some("other-worker"), "Spoof", "Nope", &[png.as_path()]).unwrap();
        assert_eq!(r3.status, 1);
        assert!(r3.stderr.contains("cannot submit a review as `other-worker`"), "stderr={}", r3.stderr);

        server.join().unwrap();
        let pending = crate::reviews::pending_reviews(&crate::Paths { root: run_root });
        assert_eq!(pending.len(), 2);
        assert!(pending.iter().all(|r| r.source == "media-worker"));
    }

    #[test]
    fn broker_waking_returns_only_own_notifying_active_jobs() {
        let tmp = tempfile::tempdir().unwrap();
        let jobs = tmp.path().join(".local/state/agent-job");
        let units = tmp.path().join("runtime/systemd/units");
        std::fs::create_dir_all(&units).unwrap();
        let write_meta = |dir: &str, body: &str| {
            let p = jobs.join(dir).join("meta");
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        };
        write_meta("alpha-run", "name=run\nagent=alpha\nunit=job-alpha-run.service\nnotify=1\nstate=running\nstarted=100\n");
        write_meta("alpha-quiet", "name=quiet\nagent=alpha\nunit=job-alpha-quiet.service\nnotify=0\nstate=running\nstarted=100\n");
        write_meta("beta-run", "name=run\nagent=beta\nunit=job-beta-run.service\nnotify=1\nstate=running\nstarted=100\n");
        for u in ["job-alpha-run.service", "job-alpha-quiet.service", "job-beta-run.service"] {
            std::os::unix::fs::symlink("deadbeef", units.join(format!("invocation:{u}"))).unwrap();
        }
        let sock_dir = tempfile::Builder::new().prefix("pjw-").tempdir_in("/tmp").unwrap();
        let sock = sock_dir.path().join("s1");
        let listener = UnixListener::bind(&sock).unwrap();
        let uid = unsafe { libc::geteuid() };
        let broker = Arc::new(Broker {
            agent: "alpha".into(),
            identity: crate::Identity::none(),
            job: PathBuf::from("/bin/true"),
            perch: PathBuf::from("/bin/true"),
            home: tmp.path().to_path_buf(),
            run_root: tmp.path().join("perch"),
            runtime: tmp.path().join("runtime"),
            workspace: None,
        });
        let srv = Arc::clone(&broker);
        let t = std::thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            serve_one_with_fds(s, uid, |action, fds| srv.handle(action, fds)).unwrap();
        });
        let bg = super::request_waking(&sock).unwrap();
        t.join().unwrap();
        assert_eq!(bg.jobs, 1);
        assert_eq!(bg.queued_jobs, 0);
        assert_eq!(bg.job_list.len(), 1);
        assert_eq!(bg.job_list[0].name, "run");
    }
}
