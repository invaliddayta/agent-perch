//! Small helpers with the exact semantics of the Java app they replace: Base64 like
//! `android.util.Base64`, `org.json` `opt*`/`getString` coercions, `JSONObject.quote`,
//! `URLEncoder.encode`, `String.hashCode`, and the XXXX-XXXX-XXXX key fingerprints.

use base64::Engine as _;
use base64::alphabet;
use base64::engine::DecodePaddingMode;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, STANDARD};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// `Base64.encodeToString(x, NO_WRAP)`.
pub fn b64(x: &[u8]) -> String {
    STANDARD.encode(x)
}

/// `Base64.decode(s, DEFAULT)`: standard alphabet, whitespace ignored, padding optional.
pub fn unb64(s: &str) -> Result<Vec<u8>, String> {
    const LENIENT: GeneralPurpose = GeneralPurpose::new(
        &alphabet::STANDARD,
        GeneralPurposeConfig::new()
            .with_decode_padding_mode(DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true),
    );
    let clean: String = s.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    LENIENT.decode(clean).map_err(|_| "bad base-64".to_string())
}

pub fn sha256(x: &[u8]) -> [u8; 32] {
    Sha256::digest(x).into()
}

pub fn hex(x: &[u8]) -> String {
    x.iter().map(|b| format!("{b:02x}")).collect()
}

/// XXXX-XXXX-XXXX fingerprint of the first 6 bytes of a SHA-256 digest.
pub fn code_of_hash(h: &[u8]) -> String {
    let mut s = String::new();
    for (i, b) in h.iter().take(6).enumerate() {
        s.push_str(&format!("{b:02X}"));
        if i % 2 == 1 && i < 5 {
            s.push('-');
        }
    }
    s
}

/// `Trust.code(key)`: the code of one key (the laptop's).
pub fn key_code(key: &[u8]) -> String {
    code_of_hash(&sha256(key))
}

/// `Vault.code`: the code of both phone keys (vault SPKI then answer SPKI).
pub fn phone_code(vault_spki: &[u8], answer_spki: &[u8]) -> String {
    let mut d = Sha256::new();
    d.update(vault_spki);
    d.update(answer_spki);
    code_of_hash(&d.finalize())
}

/// `String.hashCode()` (UTF-16 code units), used for PendingIntent request codes.
pub fn java_hash(s: &str) -> i32 {
    s.encode_utf16()
        .fold(0i32, |h, c| h.wrapping_mul(31).wrapping_add(c as i32))
}

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("OS random source unavailable");
    b
}

/// Overwrite secret bytes (key material) before they are dropped.
pub fn wipe(x: &mut [u8]) {
    for b in x.iter_mut() {
        // SAFETY: b is a valid, aligned &mut u8; volatile so the store is not elided.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// How org.json turns a value into a string (`optString` / `getString` coercion).
fn json_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".into(),
        other => other.to_string(),
    }
}

/// `JSONObject.optString(k, def)`.
pub fn opt_str(o: &Value, k: &str, def: &str) -> String {
    match o.get(k) {
        None => def.to_string(),
        Some(v) => json_text(v),
    }
}

/// `JSONObject.getString(k)`.
pub fn get_str(o: &Value, k: &str) -> Result<String, String> {
    match o.get(k) {
        None | Some(Value::Null) => Err(format!("No value for {k}")),
        Some(v) => Ok(json_text(v)),
    }
}

/// `JSONObject.optLong(k, def)`: numbers truncate, numeric strings parse, anything else = def.
pub fn opt_long(o: &Value, k: &str, def: i64) -> i64 {
    match o.get(k) {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(def),
        Some(Value::String(s)) => s.trim().parse::<f64>().map(|f| f as i64).unwrap_or(def),
        _ => def,
    }
}

/// `JSONObject.getLong(k)`.
pub fn get_long(o: &Value, k: &str) -> Result<i64, String> {
    match o.get(k) {
        None | Some(Value::Null) => Err(format!("No value for {k}")),
        Some(Value::Number(_)) | Some(Value::String(_)) => {
            let v = opt_long(o, k, i64::MIN);
            if v == i64::MIN {
                Err(format!("Value at {k} is not a long"))
            } else {
                Ok(v)
            }
        }
        Some(_) => Err(format!("Value at {k} is not a long")),
    }
}

/// `JSONObject.optBoolean(k)`: true for `true` or the string "true" (any case).
pub fn opt_bool(o: &Value, k: &str) -> bool {
    match o.get(k) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

/// `JSONObject.quote(s)` as Android's org.json writes it, plus U+2028/2029 (a JS string literal
/// for `evaluateJavascript`).
pub fn quote(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' | '\\' | '/' => {
                o.push('\\');
                o.push(c);
            }
            '\t' => o.push_str("\\t"),
            '\u{8}' => o.push_str("\\b"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\u{c}' => o.push_str("\\f"),
            '\u{2028}' => o.push_str("\\u2028"),
            '\u{2029}' => o.push_str("\\u2029"),
            c if (c as u32) <= 0x1f => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// `URLEncoder.encode(s, "UTF-8")` (form encoding: space = '+').
pub fn form_encode(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'.' | b'-' | b'*' | b'_' => {
                o.push(b as char)
            }
            b' ' => o.push('+'),
            _ => o.push_str(&format!("%{b:02X}")),
        }
    }
    o
}

/// First `n` chars (Java `substring(0, n)` on mostly-ASCII text).
pub fn take_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Minimal HTML escaping for the offline page.
pub fn html_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '&' => o.push_str("&amp;"),
            '\'' => o.push_str("&#39;"),
            '"' => o.push_str("&quot;"),
            c => o.push(c),
        }
    }
    o
}

/// Scheme, host and port of a URI the way `android.net.Uri` reports them (port -1 if absent).
pub fn uri_parts(s: &str) -> (String, Option<String>, i32) {
    let Some(colon) = s.find(':') else {
        return (String::new(), None, -1);
    };
    let scheme = &s[..colon];
    if scheme.is_empty()
        || !scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
    {
        return (String::new(), None, -1);
    }
    let rest = &s[colon + 1..];
    let Some(auth) = rest.strip_prefix("//") else {
        return (scheme.to_string(), None, -1);
    };
    let end = auth.find(['/', '?', '#']).unwrap_or(auth.len());
    let mut a = &auth[..end];
    if let Some(at) = a.rfind('@') {
        a = &a[at + 1..];
    }
    let (host, port) = if let Some(v6) = a.strip_prefix('[') {
        match v6.find(']') {
            Some(close) => {
                let p = v6[close + 1..]
                    .strip_prefix(':')
                    .and_then(|p| p.parse().ok())
                    .unwrap_or(-1);
                (format!("[{}]", &v6[..close]), p)
            }
            None => (a.to_string(), -1),
        }
    } else {
        match a.rfind(':') {
            Some(i) => (a[..i].to_string(), a[i + 1..].parse().unwrap_or(-1)),
            None => (a.to_string(), -1),
        }
    };
    let host = if host.is_empty() { None } else { Some(host) };
    (scheme.to_string(), host, port)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn codes_and_hashes() {
        assert_eq!(
            code_of_hash(&[0xab, 0xcd, 0x01, 0x02, 0x03, 0x04, 0xff]),
            "ABCD-0102-0304"
        );
        assert_eq!(java_hash("a:kp-1"), {
            let mut h: i32 = 0;
            for c in "a:kp-1".chars() {
                h = h.wrapping_mul(31).wrapping_add(c as i32);
            }
            h
        });
        assert_eq!(java_hash(""), 0);
        assert_eq!(java_hash("hello"), 99162322);
    }

    #[test]
    fn base64_like_android() {
        assert_eq!(unb64("aGk=").unwrap(), b"hi");
        assert_eq!(unb64("aGk").unwrap(), b"hi");
        assert_eq!(unb64("aG\nk=\n").unwrap(), b"hi");
        assert!(unb64("a*b").is_err());
        assert_eq!(b64(b"hi"), "aGk=");
    }

    #[test]
    fn org_json_coercions() {
        let o = json!({"s": "x", "n": 5, "f": 2.9, "ns": "42", "b": true, "bs": "TRUE", "z": null});
        assert_eq!(opt_str(&o, "n", "d"), "5");
        assert_eq!(opt_str(&o, "missing", "d"), "d");
        assert_eq!(opt_long(&o, "f", 0), 2);
        assert_eq!(opt_long(&o, "ns", 0), 42);
        assert_eq!(opt_long(&o, "s", 7), 7);
        assert!(opt_bool(&o, "b") && opt_bool(&o, "bs") && !opt_bool(&o, "s"));
        assert_eq!(get_str(&o, "z").unwrap_err(), "No value for z");
        assert_eq!(get_long(&o, "n").unwrap(), 5);
        assert!(get_long(&o, "s").is_err());
    }

    #[test]
    fn quoting_and_encoding() {
        assert_eq!(quote("a\"b</c>\n"), "\"a\\\"b<\\/c>\\n\"");
        assert_eq!(quote("\u{1}"), "\"\\u0001\"");
        assert_eq!(
            form_encode("Refusals/entry x+ü"),
            "Refusals%2Fentry+x%2B%C3%BC"
        );
    }

    #[test]
    fn uri() {
        assert_eq!(
            uri_parts("https://h.ts.net:4331/x"),
            ("https".into(), Some("h.ts.net".into()), 4331)
        );
        assert_eq!(
            uri_parts("https://h.ts.net/#/a"),
            ("https".into(), Some("h.ts.net".into()), -1)
        );
        assert_eq!(
            uri_parts("perch-app://settings"),
            ("perch-app".into(), Some("settings".into()), -1)
        );
        assert_eq!(uri_parts("mailto:x@y"), ("mailto".into(), None, -1));
        assert_eq!(
            uri_parts("https://[::1]:8/"),
            ("https".into(), Some("[::1]".into()), 8)
        );
    }
}
