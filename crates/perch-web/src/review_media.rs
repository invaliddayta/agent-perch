//! `GET|HEAD /api/reviews/<id>/<index>` (`web/reviews.ts`): sandboxed playback of pending review
//! media from the already-open `O_NOFOLLOW` fd, with one inclusive byte range.

use crate::http::Resp;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Method, Response};
use perch_core::paths::Paths;

pub fn byte_range(raw: &str, size: u64) -> Option<(u64, u64)> {
    let lower = raw.to_ascii_lowercase();
    let spec = lower.strip_prefix("bytes=")?;
    let (a, b) = spec.split_once('-')?;
    let digits = |s: &str| s.bytes().all(|c| c.is_ascii_digit());
    if !digits(a) || !digits(b) || (a.is_empty() && b.is_empty()) {
        return None;
    }
    let num = |s: &str| s.parse::<f64>().unwrap_or(f64::INFINITY);
    let size_f = size as f64;
    let start = if !a.is_empty() { num(a) } else { (size_f - num(b)).max(0.0) };
    let end = if !a.is_empty() && !b.is_empty() { (size_f - 1.0).min(num(b)) } else { size_f - 1.0 };
    (start <= end && start < size_f).then_some((start as u64, end as u64))
}

pub fn review_media(paths: &Paths, method: &Method, headers: &HeaderMap, id: &str, index: usize) -> Resp {
    let mut r = Response::builder()
        .header("cache-control", "private, no-store")
        .header("content-security-policy", "sandbox; default-src 'none'")
        .header("cross-origin-resource-policy", "same-origin")
        .header("referrer-policy", "no-referrer")
        .header("x-content-type-options", "nosniff")
        .header("vary", "Sec-Fetch-Site, Origin");
    let Some(file) = perch_core::reviews::open_review_media(paths, id, index) else {
        return r.status(404).body(Body::empty()).unwrap();
    };
    let size = file.asset.size;
    r = r.header("accept-ranges", "bytes");
    let raw = if method == Method::GET && !headers.contains_key("if-range") {
        headers.get("range").map(|v| v.to_str().unwrap_or("\u{0}"))
    } else {
        None
    };
    let range = raw.and_then(|raw| byte_range(raw, size));
    if raw.is_some() && range.is_none() {
        return r.status(416).header("content-range", format!("bytes */{size}")).body(Body::empty()).unwrap();
    }
    let (start, end) = range.unwrap_or((0, size.saturating_sub(1)));
    let len = if size == 0 { 0 } else { end - start + 1 };
    r = r
        .header("content-type", HeaderValue::from_str(&file.asset.mime).unwrap_or(HeaderValue::from_static("application/octet-stream")))
        .header("content-disposition", "inline")
        .header("content-length", len.to_string());
    if method == Method::HEAD {
        return r.body(Body::empty()).unwrap();
    }
    if range.is_some() {
        r = r.header("content-range", format!("bytes {start}-{end}/{size}")).status(206);
    }
    r.body(crate::statics::file_body(file.file, start, len)).unwrap()
}

#[cfg(test)]
mod tests {
    use super::byte_range;

    #[test]
    fn ranges_like_reviews_ts() {
        assert_eq!(byte_range("bytes=0-9", 100), Some((0, 9)));
        assert_eq!(byte_range("bytes=90-", 100), Some((90, 99)));
        assert_eq!(byte_range("bytes=-10", 100), Some((90, 99)));
        assert_eq!(byte_range("bytes=-200", 100), Some((0, 99)));
        assert_eq!(byte_range("bytes=50-500", 100), Some((50, 99)));
        assert_eq!(byte_range("BYTES=1-2", 100), Some((1, 2)));
        assert_eq!(byte_range("bytes=100-", 100), None);
        assert_eq!(byte_range("bytes=5-1", 100), None);
        assert_eq!(byte_range("bytes=-", 100), None);
        assert_eq!(byte_range("bytes=0-1,3-4", 100), None);
        assert_eq!(byte_range("items=0-1", 100), None);
    }
}
