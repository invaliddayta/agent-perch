//! A small blocking HTTP/1.1 client over `std::net::TcpStream` + rustls (ring, webpki roots).
//!
//! Replaces `HttpURLConnection` (Api, PushService, Updater). Hand-rolled on purpose instead of
//! reqwest's blocking client: no tokio runtime inside the app's .so, and the push loop can drop
//! a blocked SSE read from another thread (`Kick`), which `PushService.kick()` needs.
//! One request per connection (`Connection: close`), no redirects, bodies by Content-Length,
//! chunked transfer encoding or until close.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// An error with the name of the Java exception it stands for (the push link shows it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpError {
    pub kind: &'static str,
    pub msg: String,
}

impl HttpError {
    pub fn new(kind: &'static str, msg: impl Into<String>) -> Self {
        Self {
            kind,
            msg: msg.into(),
        }
    }
    fn io(e: io::Error, what: &str) -> Self {
        let kind = match e.kind() {
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => "SocketTimeoutException",
            io::ErrorKind::ConnectionRefused => "ConnectException",
            io::ErrorKind::UnexpectedEof => "EOFException",
            io::ErrorKind::InvalidData if e.get_ref().is_some_and(|r| r.is::<rustls::Error>()) => {
                "SSLException"
            }
            _ => "IOException",
        };
        Self::new(kind, format!("{what}: {e}"))
    }
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.msg)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Url {
    pub tls: bool,
    pub host: String,
    pub port: u16,
    /// Path and query, starting with '/'.
    pub path: String,
    explicit_port: bool,
}

impl Url {
    pub fn parse(s: &str) -> Result<Url, HttpError> {
        let (tls, rest) = if let Some(r) = s.strip_prefix("https://") {
            (true, r)
        } else if let Some(r) = s.strip_prefix("http://") {
            (false, r)
        } else if !s.contains("://") {
            return Err(HttpError::new(
                "MalformedURLException",
                format!("no protocol: {s}"),
            ));
        } else {
            return Err(HttpError::new(
                "MalformedURLException",
                format!("unknown protocol: {s}"),
            ));
        };
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let auth = &rest[..end];
        let mut path = rest[end..].split('#').next().unwrap_or("").to_string();
        if !path.starts_with('/') {
            path.insert(0, '/');
        }
        let (host, port) = if let Some(v6) = auth.strip_prefix('[') {
            let close = v6
                .find(']')
                .ok_or_else(|| HttpError::new("MalformedURLException", format!("bad host: {s}")))?;
            (v6[..close].to_string(), v6[close + 1..].strip_prefix(':'))
        } else {
            match auth.rfind(':') {
                Some(i) => (auth[..i].to_string(), Some(&auth[i + 1..])),
                None => (auth.to_string(), None),
            }
        };
        if host.is_empty() {
            return Err(HttpError::new(
                "MalformedURLException",
                format!("no host: {s}"),
            ));
        }
        let explicit_port = port.is_some();
        let port = match port {
            Some(p) => p
                .parse()
                .map_err(|_| HttpError::new("MalformedURLException", format!("bad port: {s}")))?,
            None if tls => 443,
            None => 80,
        };
        Ok(Url {
            tls,
            host,
            port,
            path,
            explicit_port,
        })
    }

    fn host_header(&self) -> String {
        let h = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.explicit_port {
            format!("{h}:{}", self.port)
        } else {
            h
        }
    }
}

/// Lets another thread drop the connection a blocked read is waiting on.
#[derive(Default, Clone)]
pub struct Kick(Arc<Mutex<Option<TcpStream>>>);

impl Kick {
    pub fn kick(&self) {
        if let Some(s) = self.0.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = s.shutdown(Shutdown::Both);
        }
    }
    pub fn clear(&self) {
        self.set(None);
    }
    fn set(&self, s: Option<TcpStream>) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = s;
    }
}

enum Stream {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Read for Stream {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => s.read(b),
            Stream::Tls(s) => s.read(b),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => s.write(b),
            Stream::Tls(s) => s.write(b),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Plain(s) => s.flush(),
            Stream::Tls(s) => s.flush(),
        }
    }
}

pub struct Request<'a> {
    pub method: &'a str,
    pub url: &'a str,
    pub headers: Vec<(&'a str, String)>,
    pub body: Option<&'a [u8]>,
    pub connect_timeout: Duration,
    pub read_timeout: Duration,
}

impl<'a> Request<'a> {
    pub fn new(method: &'a str, url: &'a str, read_timeout_ms: u64) -> Self {
        Request {
            method,
            url,
            headers: Vec::new(),
            body: None,
            connect_timeout: Duration::from_millis(15_000),
            read_timeout: Duration::from_millis(read_timeout_ms),
        }
    }
}

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    body: Box<dyn Read + Send>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
    pub fn reader(&mut self) -> &mut (dyn Read + Send) {
        &mut *self.body
    }
    /// The whole body, at most `limit` bytes.
    pub fn bytes(mut self, limit: usize) -> Result<Vec<u8>, HttpError> {
        let mut out = Vec::new();
        let n = (&mut self.body)
            .take(limit as u64 + 1)
            .read_to_end(&mut out)
            .map_err(|e| HttpError::io(e, "read"))?;
        if n > limit {
            return Err(HttpError::new(
                "IOException",
                format!("response larger than {limit} bytes"),
            ));
        }
        Ok(out)
    }
}

pub struct Http {
    tls: Arc<rustls::ClientConfig>,
}

fn default_tls() -> Arc<rustls::ClientConfig> {
    static CFG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CFG.get_or_init(|| {
        let roots = rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        Arc::new(tls_with_roots(roots))
    })
    .clone()
}

/// A ring-only rustls client config with the given roots.
pub fn tls_with_roots(roots: rustls::RootCertStore) -> rustls::ClientConfig {
    rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .expect("ring supports the default TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth()
}

impl Default for Http {
    fn default() -> Self {
        Http { tls: default_tls() }
    }
}

const MAX_HEADER: usize = 64 * 1024;

impl Http {
    pub fn with_tls(tls: rustls::ClientConfig) -> Self {
        Http { tls: Arc::new(tls) }
    }

    /// Sends the request and reads the status line and headers; the body streams from the reply.
    pub fn send(&self, req: &Request<'_>, kick: Option<&Kick>) -> Result<Response, HttpError> {
        let url = Url::parse(req.url)?;
        let addrs: Vec<_> = (url.host.as_str(), url.port)
            .to_socket_addrs()
            .map_err(|e| {
                HttpError::new(
                    "UnknownHostException",
                    format!("Unable to resolve host \"{}\": {e}", url.host),
                )
            })?
            .collect();
        let mut last = HttpError::new(
            "UnknownHostException",
            format!("Unable to resolve host \"{}\"", url.host),
        );
        let mut tcp = None;
        for a in &addrs {
            match TcpStream::connect_timeout(a, req.connect_timeout) {
                Ok(s) => {
                    tcp = Some(s);
                    break;
                }
                Err(e) => {
                    let mut err =
                        HttpError::io(e, &format!("Failed to connect to {}", url.host_header()));
                    if err.kind == "IOException" {
                        err.kind = "ConnectException";
                    }
                    last = err;
                }
            }
        }
        let tcp = tcp.ok_or(last)?;
        tcp.set_read_timeout(Some(req.read_timeout)).ok();
        tcp.set_write_timeout(Some(req.read_timeout)).ok();
        tcp.set_nodelay(true).ok();
        if let Some(k) = kick {
            k.set(tcp.try_clone().ok());
        }
        let mut stream = if url.tls {
            let name = rustls::pki_types::ServerName::try_from(url.host.clone()).map_err(|_| {
                HttpError::new("SSLException", format!("bad server name {}", url.host))
            })?;
            let conn = rustls::ClientConnection::new(self.tls.clone(), name)
                .map_err(|e| HttpError::new("SSLException", e.to_string()))?;
            Stream::Tls(Box::new(rustls::StreamOwned::new(conn, tcp)))
        } else {
            Stream::Plain(tcp)
        };

        let mut head = format!(
            "{} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nUser-Agent: perch-android\r\nAccept-Encoding: identity\r\n",
            req.method,
            url.path,
            url.host_header()
        );
        for (k, v) in &req.headers {
            if v.contains(['\r', '\n']) || k.contains(['\r', '\n', ':']) {
                return Err(HttpError::new(
                    "IllegalArgumentException",
                    format!("bad header {k}"),
                ));
            }
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        if let Some(b) = req.body {
            head.push_str(&format!("Content-Length: {}\r\n", b.len()));
        } else if req.method == "POST" {
            head.push_str("Content-Length: 0\r\n");
        }
        head.push_str("\r\n");
        let mut msg = head.into_bytes();
        if let Some(b) = req.body {
            msg.extend_from_slice(b);
        }
        stream
            .write_all(&msg)
            .map_err(|e| HttpError::io(e, "write"))?;
        stream.flush().map_err(|e| HttpError::io(e, "write"))?;

        let mut r = BufReader::new(stream);
        let (status, headers) = loop {
            let (status, headers) = read_head(&mut r)?;
            if !(100..200).contains(&status) {
                break (status, headers);
            }
        };
        let find = |n: &str| {
            headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(n))
                .map(|(_, v)| v.clone())
        };
        let body: Box<dyn Read + Send> = if req.method == "HEAD" || status == 204 || status == 304 {
            Box::new(io::empty())
        } else if find("transfer-encoding")
            .is_some_and(|t| t.to_ascii_lowercase().contains("chunked"))
        {
            Box::new(Chunked {
                r,
                left: 0,
                done: false,
            })
        } else if let Some(n) = find("content-length").and_then(|v| v.trim().parse::<u64>().ok()) {
            Box::new(Exact {
                r: r.take(n),
                want: n,
            })
        } else {
            Box::new(UntilClose(r))
        };
        Ok(Response {
            status,
            headers,
            body,
        })
    }
}

fn read_line(r: &mut impl BufRead, budget: &mut usize) -> Result<String, HttpError> {
    let mut line = Vec::new();
    let n = r
        .take(*budget as u64)
        .read_until(b'\n', &mut line)
        .map_err(|e| HttpError::io(e, "read"))?;
    if n == 0 {
        return Err(HttpError::new("EOFException", "unexpected end of stream"));
    }
    if !line.ends_with(b"\n") {
        return Err(HttpError::new("IOException", "response header too long"));
    }
    *budget -= n;
    while line.last().is_some_and(|c| *c == b'\n' || *c == b'\r') {
        line.pop();
    }
    Ok(String::from_utf8_lossy(&line).into_owned())
}

fn read_head(r: &mut impl BufRead) -> Result<(u16, Vec<(String, String)>), HttpError> {
    let mut budget = MAX_HEADER;
    let status_line = read_line(r, &mut budget)?;
    let mut parts = status_line.split_whitespace();
    let proto = parts.next().unwrap_or("");
    let status = parts.next().and_then(|s| s.parse::<u16>().ok());
    let status = match (proto.starts_with("HTTP/"), status) {
        (true, Some(s)) => s,
        _ => {
            return Err(HttpError::new(
                "ProtocolException",
                format!("bad status line: {status_line}"),
            ));
        }
    };
    let mut headers = Vec::new();
    loop {
        let l = read_line(r, &mut budget)?;
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    Ok((status, headers))
}

/// Maps a TLS peer that closes without close_notify to a plain end of stream.
fn eof_ok(r: io::Result<usize>) -> io::Result<usize> {
    match r {
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(0),
        other => other,
    }
}

struct UntilClose<R>(R);

impl<R: Read> Read for UntilClose<R> {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        eof_ok(self.0.read(b))
    }
}

struct Exact<R> {
    r: io::Take<R>,
    want: u64,
}

impl<R: Read> Read for Exact<R> {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        if b.is_empty() {
            return Ok(0);
        }
        let n = self.r.read(b)?;
        if n == 0 && self.r.limit() > 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("body ended {} bytes short of {}", self.r.limit(), self.want),
            ));
        }
        Ok(n)
    }
}

struct Chunked<R> {
    r: R,
    left: u64,
    done: bool,
}

impl<R: BufRead> Chunked<R> {
    fn line(&mut self) -> io::Result<String> {
        let mut l = Vec::new();
        (&mut self.r).take(4096).read_until(b'\n', &mut l)?;
        if !l.ends_with(b"\n") {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "bad chunk framing",
            ));
        }
        Ok(String::from_utf8_lossy(&l).trim().to_string())
    }
}

impl<R: BufRead> Read for Chunked<R> {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        if self.done || b.is_empty() {
            return Ok(0);
        }
        if self.left == 0 {
            let l = self.line()?;
            let size = l.split(';').next().unwrap_or("").trim();
            self.left = u64::from_str_radix(size, 16).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("bad chunk size {size:?}"),
                )
            })?;
            if self.left == 0 {
                // trailers until the empty line
                while !self.line()?.is_empty() {}
                self.done = true;
                return Ok(0);
            }
        }
        let max = b.len().min(self.left as usize);
        let n = self.r.read(&mut b[..max])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "chunked body ended early",
            ));
        }
        self.left -= n as u64;
        if self.left == 0 {
            self.line()?; // CRLF after the chunk data
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_parsing() {
        let u = Url::parse("https://h.ts.net:4331/api/push?x=1#frag").unwrap();
        assert!(u.tls);
        assert_eq!(
            (u.host.as_str(), u.port, u.path.as_str()),
            ("h.ts.net", 4331, "/api/push?x=1")
        );
        assert_eq!(u.host_header(), "h.ts.net:4331");
        let u = Url::parse("https://h.ts.net").unwrap();
        assert_eq!(
            (u.port, u.path.as_str(), u.host_header().as_str()),
            (443, "/", "h.ts.net")
        );
        assert_eq!(
            Url::parse("api/push").unwrap_err().msg,
            "no protocol: api/push"
        );
        assert!(Url::parse("ftp://x/").is_err());
        let u = Url::parse("http://[::1]:8/a").unwrap();
        assert_eq!(
            (u.host.as_str(), u.host_header().as_str()),
            ("::1", "[::1]:8")
        );
    }

    #[test]
    fn chunked_decoding() {
        let raw = b"4\r\nWiki\r\n6;ext=1\r\npedia \r\n0\r\nTrailer: x\r\n\r\n";
        let mut c = Chunked {
            r: &raw[..],
            left: 0,
            done: false,
        };
        let mut s = String::new();
        c.read_to_string(&mut s).unwrap();
        assert_eq!(s, "Wikipedia ");
        let mut bad = Chunked {
            r: &b"zz\r\n"[..],
            left: 0,
            done: false,
        };
        assert!(bad.read_to_string(&mut String::new()).is_err());
    }

    #[test]
    fn head_parsing() {
        let mut r =
            &b"HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nX: a:b\r\n\r\nbody"[..];
        let (s, h) = read_head(&mut r).unwrap();
        assert_eq!(s, 404);
        assert_eq!(h[1], ("X".to_string(), "a:b".to_string()));
        assert!(read_head(&mut &b"garbage\r\n\r\n"[..]).is_err());
    }
}
