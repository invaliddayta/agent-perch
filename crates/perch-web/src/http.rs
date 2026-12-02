//! Response helpers, security headers and the request guards of `web/server.ts`
//! (`knownHost`, `sameOrigin`), plus URL helpers (`decodeURIComponent`, WHATWG path
//! normalisation, `URLSearchParams`).

use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Response, StatusCode, header};
use serde::Serialize;

pub type Resp = Response<Body>;

/// `HEADERS` of server.ts. Deviation (audit finding): added to EVERY response by
/// [`with_security_headers`], including `/api/events`, `/api/push`, `/app/version`,
/// `/app/perch.apk`, the 404/421 texts and websocket upgrades, which the TS server left bare.
pub const SECURITY_HEADERS: [(&str, &str); 5] = [
    ("cross-origin-opener-policy", "same-origin"),
    ("cross-origin-resource-policy", "same-origin"),
    ("x-content-type-options", "nosniff"),
    ("referrer-policy", "no-referrer"),
    ("permissions-policy", "microphone=(self), camera=(), geolocation=()"),
];

pub fn with_security_headers(mut r: Resp) -> Resp {
    let h = r.headers_mut();
    for (k, v) in SECURITY_HEADERS {
        let name = HeaderName::from_static(k);
        if !h.contains_key(&name) {
            h.insert(name, HeaderValue::from_static(v));
        }
    }
    r
}

pub fn json<T: Serialize + ?Sized>(data: &T, status: u16) -> Resp {
    let body = serde_json::to_vec(data).unwrap_or_else(|_| b"null".to_vec());
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json;charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(body))
        .unwrap()
}

pub fn ok<T: Serialize + ?Sized>(data: &T) -> Resp {
    json(data, 200)
}

pub fn err(msg: impl AsRef<str>, status: u16) -> Resp {
    json(&serde_json::json!({ "error": msg.as_ref() }), status)
}

pub fn bad(msg: impl AsRef<str>) -> Resp {
    err(msg, 400)
}

pub fn found<T: Serialize>(data: Option<T>, missing: &str) -> Resp {
    match data {
        Some(d) => ok(&d),
        None => err(missing, 404),
    }
}

pub fn written(e: Result<(), String>) -> Resp {
    match e {
        Ok(()) => ok(&serde_json::json!({ "ok": true })),
        Err(e) => bad(e),
    }
}

pub fn text(status: u16, body: impl Into<String>) -> Resp {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain;charset=utf-8")
        .body(Body::from(body.into()))
        .unwrap()
}

pub fn not_found() -> Resp {
    text(404, "not found")
}

pub fn empty(status: u16) -> Resp {
    Response::builder()
        .status(StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR))
        .body(Body::empty())
        .unwrap()
}

pub fn header_str<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
    h.get(name).and_then(|v| v.to_str().ok())
}

/// `sameOrigin()`: browsers always send Origin on POST and websocket requests; a request
/// without one comes from curl or a script on the tailnet (unless Fetch Metadata says browser).
pub fn same_origin(h: &HeaderMap) -> bool {
    let Some(origin) = h.get("origin") else {
        return !h.contains_key("sec-fetch-site");
    };
    let Ok(origin) = origin.to_str() else { return false };
    let Some(host) = origin_host(origin) else { return false };
    header_str(h, "host").is_some_and(|h| h == host)
}

/// `new URL(origin).host` for http(s) origins: lowercased host plus a non-default port.
pub fn origin_host(origin: &str) -> Option<String> {
    let (scheme, rest) = origin.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let auth = rest.split(['/', '?', '#']).next()?;
    let auth = auth.rsplit('@').next()?;
    if auth.is_empty() {
        return None;
    }
    let (host, port) = split_host_port(auth)?;
    let host = host.to_ascii_lowercase();
    let default = match scheme.as_str() {
        "http" | "ws" => Some("80"),
        "https" | "wss" => Some("443"),
        _ => None,
    };
    Some(match port {
        Some(p) if Some(p) != default => format!("{host}:{p}"),
        _ => host,
    })
}

fn split_host_port(auth: &str) -> Option<(&str, Option<&str>)> {
    if auth.starts_with('[') {
        let end = auth.find(']')?;
        let host = &auth[..=end];
        let rest = &auth[end + 1..];
        if rest.is_empty() {
            return Some((host, None));
        }
        let port = rest.strip_prefix(':')?;
        return Some((host, (!port.is_empty()).then_some(port)));
    }
    match auth.rsplit_once(':') {
        Some((h, p)) if p.bytes().all(|b| b.is_ascii_digit()) => Some((h, (!p.is_empty()).then_some(p))),
        Some(_) => None,
        None => Some((auth, None)),
    }
}

/// `knownHost()` minus the tailnet lookup (done by the caller): no Host, IP literals, and
/// our own names are fine.
pub fn host_is_literal_or_named(host: &str, names: &std::collections::HashSet<String>) -> (bool, String) {
    let h = host.to_ascii_lowercase();
    if is_bracketed_v6(&h) {
        return (true, h);
    }
    let name = strip_port(&h).trim_end_matches('.').to_string();
    if is_ipv4_literal(&name) || names.contains(&name) {
        return (true, name);
    }
    (false, name)
}

fn is_bracketed_v6(h: &str) -> bool {
    // /^\[[0-9a-f:.]+\](:\d+)?$/
    let Some(rest) = h.strip_prefix('[') else { return false };
    let Some(end) = rest.find(']') else { return false };
    let inner = &rest[..end];
    if inner.is_empty() || !inner.bytes().all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.') {
        return false;
    }
    let tail = &rest[end + 1..];
    tail.is_empty() || tail.strip_prefix(':').is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

fn strip_port(h: &str) -> &str {
    // .replace(/:\d+$/, "")
    if let Some(i) = h.rfind(':') {
        let p = &h[i + 1..];
        if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) {
            return &h[..i];
        }
    }
    h
}

fn is_ipv4_literal(s: &str) -> bool {
    // /^\d{1,3}(\.\d{1,3}){3}$/
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() == 4 && parts.iter().all(|p| (1..=3).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()))
}

/// JS `decodeURIComponent`: percent-decodes every `%XX`; a malformed escape or invalid UTF-8
/// is an error (the TS server crashed the request with a URIError here; we answer 400/404).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UriError;

pub fn decode_uri_component(s: &str) -> Result<String, UriError> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hi = hex(*b.get(i + 1).ok_or(UriError)?).ok_or(UriError)?;
            let lo = hex(*b.get(i + 2).ok_or(UriError)?).ok_or(UriError)?;
            out.push(hi << 4 | lo);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| UriError)
}

fn hex(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// `encodeURIComponent`.
pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &c in s.as_bytes() {
        if c.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&c) {
            out.push(c as char);
        } else {
            out.push_str(&format!("%{c:02X}"));
        }
    }
    out
}

/// `URLSearchParams` decoding of one component: `+` is a space, bad escapes stay literal.
fn form_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' => match (b.get(i + 1).and_then(|c| hex(*c)), b.get(i + 2).and_then(|c| hex(*c))) {
                (Some(h), Some(l)) => {
                    out.push(h << 4 | l);
                    i += 3;
                }
                _ => {
                    out.push(b'%');
                    i += 1;
                }
            },
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parsed query string, first value wins (`searchParams.get`).
#[derive(Debug, Default, Clone)]
pub struct Query(Vec<(String, String)>);

impl Query {
    pub fn parse(q: Option<&str>) -> Self {
        let mut v = Vec::new();
        for part in q.unwrap_or("").split('&') {
            if part.is_empty() {
                continue;
            }
            let (k, val) = part.split_once('=').unwrap_or((part, ""));
            v.push((form_decode(k), form_decode(val)));
        }
        Query(v)
    }
    pub fn get(&self, k: &str) -> Option<&str> {
        self.0.iter().find(|(key, _)| key == k).map(|(_, v)| v.as_str())
    }
}

/// WHATWG URL path normalisation of a raw request path: `\` is `/`, `.`/`..` segments
/// (also percent-encoded as `%2e`) are resolved. Everything else stays encoded.
pub fn normalize_path(raw: &str) -> String {
    let raw = raw.replace('\\', "/");
    let mut out: Vec<&str> = Vec::new();
    let segs: Vec<&str> = raw.split('/').skip(1).collect();
    let n = segs.len();
    for (i, seg) in segs.iter().enumerate() {
        let last = i + 1 == n;
        let lower = seg.to_ascii_lowercase();
        let is_dot = lower == "." || lower == "%2e";
        let is_dotdot = matches!(lower.as_str(), ".." | ".%2e" | "%2e." | "%2e%2e");
        if is_dotdot {
            out.pop();
            if last {
                out.push("");
            }
        } else if is_dot {
            if last {
                out.push("");
            }
        } else {
            out.push(seg);
        }
    }
    format!("/{}", out.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_component_rejects_malformed() {
        assert_eq!(decode_uri_component("a%20b").unwrap(), "a b");
        assert_eq!(decode_uri_component("f%C3%BCr").unwrap(), "für");
        assert!(decode_uri_component("%").is_err());
        assert!(decode_uri_component("%E0%A4%A").is_err());
        assert!(decode_uri_component("%zz").is_err());
        assert!(decode_uri_component("%ff").is_err());
        assert_eq!(decode_uri_component("a+b").unwrap(), "a+b");
    }

    #[test]
    fn encode_component_like_js() {
        assert_eq!(encode_uri_component("Notes_für Alice.md"), "Notes_f%C3%BCr%20Alice.md");
        assert_eq!(encode_uri_component("a'b(c)!~*"), "a'b(c)!~*");
    }

    #[test]
    fn path_normalisation_like_whatwg() {
        assert_eq!(normalize_path("/files/../settings.json"), "/settings.json");
        assert_eq!(normalize_path("/assets/%2e%2e/x"), "/x");
        assert_eq!(normalize_path("/a/./b/"), "/a/b/");
        assert_eq!(normalize_path("/a/.."), "/");
        assert_eq!(normalize_path("/a\\..\\b"), "/b");
        assert_eq!(normalize_path("/"), "/");
    }

    #[test]
    fn origin_host_parsing() {
        assert_eq!(origin_host("http://127.0.0.1:4320").as_deref(), Some("127.0.0.1:4320"));
        assert_eq!(origin_host("https://Perch.Example.org").as_deref(), Some("perch.example.org"));
        assert_eq!(origin_host("https://x.org:443").as_deref(), Some("x.org"));
        assert_eq!(origin_host("http://[::1]:80").as_deref(), Some("[::1]"));
        assert_eq!(origin_host("null"), None);
    }

    #[test]
    fn query_like_url_search_params() {
        let q = Query::parse(Some("session=a%3Ab&name=x+y&bad=%zz&session=2"));
        assert_eq!(q.get("session"), Some("a:b"));
        assert_eq!(q.get("name"), Some("x y"));
        assert_eq!(q.get("bad"), Some("%zz"));
        assert_eq!(q.get("nope"), None);
    }

    #[test]
    fn host_literals() {
        let names: std::collections::HashSet<String> = ["localhost".to_string()].into();
        assert!(host_is_literal_or_named("[::1]:4320", &names).0);
        assert!(host_is_literal_or_named("127.0.0.1:4320", &names).0);
        assert!(host_is_literal_or_named("LOCALHOST.:4320", &names).0);
        assert!(!host_is_literal_or_named("rebind.evil.example:4320", &names).0);
        assert!(!host_is_literal_or_named("[::1]x", &names).0);
    }
}
