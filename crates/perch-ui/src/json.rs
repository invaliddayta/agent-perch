//! Minimal JSON for the browser UI, in place of serde_json (which with its generic
//! `Deserializer` monomorphisations was about a fifth of the wasm). Same model as
//! `serde_json::Value` without `preserve_order` (objects are a `BTreeMap`, keys sorted), the
//! same number split (an integer literal stays `u64`/`i64`, anything with `.`/`e` is `f64`), and
//! `FromJson` + `json_struct!` in place of `#[derive(Deserialize)]` (see `FromJson`).
//!
//! Deliberate differences from serde_json: duplicate keys keep the last value (serde_json's
//! derive errors on a duplicate *field*), error texts are shorter, and floats are written like
//! JS `JSON.stringify` (`48000`, not `48000.0`), which is what the TS UI sent.

use std::collections::BTreeMap;
use std::fmt;

pub type Map = BTreeMap<String, Value>;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Num {
    U(u64),
    I(i64),
    F(f64),
}

#[derive(Debug, Clone, PartialEq, Default)]
pub enum Value {
    #[default]
    Null,
    Bool(bool),
    Number(Num),
    String(String),
    Array(Vec<Value>),
    Object(Map),
}

static NULL: Value = Value::Null;

impl Value {
    pub fn get<I: Idx>(&self, i: I) -> Option<&Value> {
        i.at(self)
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(s) => Some(s),
            _ => None,
        }
    }
    pub fn as_bool(&self) -> Option<bool> {
        match *self {
            Value::Bool(b) => Some(b),
            _ => None,
        }
    }
    pub fn as_u64(&self) -> Option<u64> {
        match *self {
            Value::Number(Num::U(n)) => Some(n),
            Value::Number(Num::I(n)) => u64::try_from(n).ok(),
            _ => None,
        }
    }
    pub fn as_i64(&self) -> Option<i64> {
        match *self {
            Value::Number(Num::U(n)) => i64::try_from(n).ok(),
            Value::Number(Num::I(n)) => Some(n),
            _ => None,
        }
    }
    pub fn as_f64(&self) -> Option<f64> {
        match *self {
            Value::Number(Num::U(n)) => Some(n as f64),
            Value::Number(Num::I(n)) => Some(n as f64),
            Value::Number(Num::F(n)) => Some(n),
            _ => None,
        }
    }
    pub fn as_array(&self) -> Option<&Vec<Value>> {
        match self {
            Value::Array(a) => Some(a),
            _ => None,
        }
    }
    pub fn as_array_mut(&mut self) -> Option<&mut Vec<Value>> {
        match self {
            Value::Array(a) => Some(a),
            _ => None,
        }
    }
    pub fn as_object(&self) -> Option<&Map> {
        match self {
            Value::Object(m) => Some(m),
            _ => None,
        }
    }
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }
    pub fn is_object(&self) -> bool {
        matches!(self, Value::Object(_))
    }
    pub fn is_array(&self) -> bool {
        matches!(self, Value::Array(_))
    }
}

/// Index into a `Value` by object key or array position (like serde_json's `Index` trait).
pub trait Idx {
    fn at<'a>(&self, v: &'a Value) -> Option<&'a Value>;
    fn at_mut<'a>(&self, v: &'a mut Value) -> &'a mut Value;
}

impl Idx for str {
    fn at<'a>(&self, v: &'a Value) -> Option<&'a Value> {
        v.as_object().and_then(|m| m.get(self))
    }
    /// Like serde_json: `null` becomes `{}`, a missing key is inserted as `null`.
    fn at_mut<'a>(&self, v: &'a mut Value) -> &'a mut Value {
        if v.is_null() {
            *v = Value::Object(Map::new());
        }
        match v {
            Value::Object(m) => m.entry(self.to_owned()).or_insert(Value::Null),
            _ => panic!("cannot access key {self:?} in JSON {}", kind(v)),
        }
    }
}

impl Idx for usize {
    fn at<'a>(&self, v: &'a Value) -> Option<&'a Value> {
        v.as_array().and_then(|a| a.get(*self))
    }
    fn at_mut<'a>(&self, v: &'a mut Value) -> &'a mut Value {
        match v {
            Value::Array(a) => {
                let n = a.len();
                a.get_mut(*self).unwrap_or_else(|| {
                    panic!("cannot access index {self} of JSON array of length {n}")
                })
            }
            _ => panic!("cannot access index {self} of JSON {}", kind(v)),
        }
    }
}

impl<T: Idx + ?Sized> Idx for &T {
    fn at<'a>(&self, v: &'a Value) -> Option<&'a Value> {
        (**self).at(v)
    }
    fn at_mut<'a>(&self, v: &'a mut Value) -> &'a mut Value {
        (**self).at_mut(v)
    }
}

fn kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

impl<I: Idx> std::ops::Index<I> for Value {
    type Output = Value;
    fn index(&self, i: I) -> &Value {
        i.at(self).unwrap_or(&NULL)
    }
}

impl<I: Idx> std::ops::IndexMut<I> for Value {
    fn index_mut(&mut self, i: I) -> &mut Value {
        i.at_mut(self)
    }
}

/// What `json!(expr)` accepts; takes a reference like serde_json's `to_value(&expr)`.
pub trait ToJson {
    fn to_json(&self) -> Value;
}

impl ToJson for Value {
    fn to_json(&self) -> Value {
        self.clone()
    }
}
impl ToJson for str {
    fn to_json(&self) -> Value {
        Value::String(self.to_owned())
    }
}
impl ToJson for String {
    fn to_json(&self) -> Value {
        Value::String(self.clone())
    }
}
impl ToJson for bool {
    fn to_json(&self) -> Value {
        Value::Bool(*self)
    }
}
impl ToJson for f64 {
    fn to_json(&self) -> Value {
        Value::Number(Num::F(*self))
    }
}
impl ToJson for f32 {
    fn to_json(&self) -> Value {
        Value::Number(Num::F(*self as f64))
    }
}
macro_rules! to_json_int {
    ($($u:ty)*; $($i:ty)*) => {
        $(impl ToJson for $u { fn to_json(&self) -> Value { Value::Number(Num::U(*self as u64)) } })*
        $(impl ToJson for $i { fn to_json(&self) -> Value { Value::Number(Num::I(*self as i64)) } })*
    };
}
to_json_int!(u32 u64 usize; i32 i64);
impl<T: ToJson> ToJson for [T] {
    fn to_json(&self) -> Value {
        Value::Array(self.iter().map(T::to_json).collect())
    }
}
impl<T: ToJson> ToJson for Vec<T> {
    fn to_json(&self) -> Value {
        self.as_slice().to_json()
    }
}
impl<T: ToJson> ToJson for Option<T> {
    fn to_json(&self) -> Value {
        self.as_ref().map_or(Value::Null, T::to_json)
    }
}
impl<T: ToJson + ?Sized> ToJson for &T {
    fn to_json(&self) -> Value {
        (**self).to_json()
    }
}

/// `json!` for the forms the UI uses: `{}`, `[]`, flat `{ "k": expr, … }`, `[expr, …]`, `expr`.
#[doc(hidden)]
#[macro_export]
macro_rules! __json {
    ({}) => {
        $crate::json::Value::Object($crate::json::Map::new())
    };
    ([]) => {
        $crate::json::Value::Array(Vec::new())
    };
    ({ $($k:literal : $v:expr),+ $(,)? }) => {{
        let mut m = $crate::json::Map::new();
        $(m.insert(String::from($k), $crate::json::ToJson::to_json(&$v));)+
        $crate::json::Value::Object(m)
    }};
    ([ $($v:expr),+ $(,)? ]) => {
        $crate::json::Value::Array(vec![$($crate::json::ToJson::to_json(&$v)),+])
    };
    ($v:expr) => {
        $crate::json::ToJson::to_json(&$v)
    };
}
pub use crate::__json as json;

// ---- writer ----

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = String::new();
        write(self, &mut s);
        f.write_str(&s)
    }
}

fn write(v: &Value, o: &mut String) {
    match v {
        Value::Null => o.push_str("null"),
        Value::Bool(b) => o.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => match *n {
            Num::U(n) => o.push_str(&n.to_string()),
            Num::I(n) => o.push_str(&n.to_string()),
            Num::F(n) if n.is_finite() => o.push_str(&crate::fmt::js_string(n)),
            Num::F(_) => o.push_str("null"),
        },
        Value::String(s) => write_str(s, o),
        Value::Array(a) => {
            o.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    o.push(',');
                }
                write(x, o);
            }
            o.push(']');
        }
        Value::Object(m) => {
            o.push('{');
            for (i, (k, x)) in m.iter().enumerate() {
                if i > 0 {
                    o.push(',');
                }
                write_str(k, o);
                o.push(':');
                write(x, o);
            }
            o.push('}');
        }
    }
}

fn write_str(s: &str, o: &mut String) {
    o.push('"');
    let mut start = 0;
    for (i, b) in s.bytes().enumerate() {
        let esc = match b {
            b'"' => "\\\"",
            b'\\' => "\\\\",
            b'\n' => "\\n",
            b'\r' => "\\r",
            b'\t' => "\\t",
            0x08 => "\\b",
            0x0c => "\\f",
            0..0x20 => "",
            _ => continue,
        };
        o.push_str(&s[start..i]);
        if esc.is_empty() {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            o.push_str("\\u00");
            o.push(HEX[(b >> 4) as usize] as char);
            o.push(HEX[(b & 15) as usize] as char);
        } else {
            o.push_str(esc);
        }
        start = i + 1;
    }
    o.push_str(&s[start..]);
    o.push('"');
}

// ---- parser ----

#[derive(Debug, Clone, PartialEq)]
pub struct Error(String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

pub fn parse(s: &str) -> Result<Value, Error> {
    let mut p = Parser {
        s,
        b: s.as_bytes(),
        i: 0,
        depth: 0,
    };
    let v = p.value()?;
    p.ws();
    if p.i < p.b.len() {
        return Err(p.err("trailing characters"));
    }
    Ok(v)
}

struct Parser<'a> {
    s: &'a str,
    b: &'a [u8],
    i: usize,
    depth: u32,
}

impl Parser<'_> {
    fn err(&self, msg: &str) -> Error {
        let before = &self.b[..self.i.min(self.b.len())];
        let line = before.iter().filter(|&&c| c == b'\n').count() + 1;
        let col = before.len()
            - before
                .iter()
                .rposition(|&c| c == b'\n')
                .map_or(0, |p| p + 1);
        Error(format!("{msg} at line {line} column {col}"))
    }

    fn ws(&mut self) {
        while let Some(b' ' | b'\n' | b'\r' | b'\t') = self.b.get(self.i) {
            self.i += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn lit(&mut self, word: &str, v: Value) -> Result<Value, Error> {
        if self.b[self.i..].starts_with(word.as_bytes()) {
            self.i += word.len();
            Ok(v)
        } else {
            Err(self.err("expected value"))
        }
    }

    fn value(&mut self) -> Result<Value, Error> {
        self.ws();
        match self.peek() {
            Some(b'n') => self.lit("null", Value::Null),
            Some(b't') => self.lit("true", Value::Bool(true)),
            Some(b'f') => self.lit("false", Value::Bool(false)),
            Some(b'"') => self.string().map(Value::String),
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(c @ (b'[' | b'{')) => {
                self.depth += 1;
                if self.depth > 128 {
                    return Err(self.err("recursion limit exceeded"));
                }
                self.i += 1;
                let v = if c == b'[' {
                    self.array()
                } else {
                    self.object()
                };
                self.depth -= 1;
                v
            }
            Some(_) => Err(self.err("expected value")),
            None => Err(self.err("EOF while parsing a value")),
        }
    }

    /// After a value in a list: `,` → true (more), `close` → false (done).
    fn next(&mut self, close: u8) -> Result<bool, Error> {
        self.ws();
        match self.peek() {
            Some(b',') => {
                self.i += 1;
                Ok(true)
            }
            Some(c) if c == close => {
                self.i += 1;
                Ok(false)
            }
            Some(_) => Err(self.err(if close == b']' {
                "expected `,` or `]`"
            } else {
                "expected `,` or `}`"
            })),
            None => Err(self.err("EOF while parsing a list")),
        }
    }

    fn array(&mut self) -> Result<Value, Error> {
        let mut a = Vec::new();
        self.ws();
        if self.peek() == Some(b']') {
            self.i += 1;
            return Ok(Value::Array(a));
        }
        loop {
            a.push(self.value()?);
            if !self.next(b']')? {
                return Ok(Value::Array(a));
            }
        }
    }

    fn object(&mut self) -> Result<Value, Error> {
        let mut m = Map::new();
        self.ws();
        if self.peek() == Some(b'}') {
            self.i += 1;
            return Ok(Value::Object(m));
        }
        loop {
            self.ws();
            if self.peek() != Some(b'"') {
                return Err(self.err("key must be a string"));
            }
            let k = self.string()?;
            self.ws();
            if self.peek() != Some(b':') {
                return Err(self.err("expected `:`"));
            }
            self.i += 1;
            m.insert(k, self.value()?);
            if !self.next(b'}')? {
                return Ok(Value::Object(m));
            }
        }
    }

    fn hex4(&mut self) -> Result<u32, Error> {
        let h = self
            .b
            .get(self.i..self.i + 4)
            .ok_or_else(|| self.err("EOF while parsing a string"))?;
        let mut n = 0;
        for &c in h {
            let d = (c as char)
                .to_digit(16)
                .ok_or_else(|| self.err("invalid escape"))?;
            n = n * 16 + d;
        }
        self.i += 4;
        Ok(n)
    }

    /// At the opening quote; returns the unescaped string.
    fn string(&mut self) -> Result<String, Error> {
        self.i += 1;
        let mut out = String::new();
        let mut start = self.i;
        loop {
            let Some(c) = self.peek() else {
                return Err(self.err("EOF while parsing a string"));
            };
            match c {
                b'"' => {
                    out.push_str(&self.s[start..self.i]);
                    self.i += 1;
                    return Ok(out);
                }
                b'\\' => {
                    out.push_str(&self.s[start..self.i]);
                    self.i += 1;
                    let e = self
                        .peek()
                        .ok_or_else(|| self.err("EOF while parsing a string"))?;
                    self.i += 1;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let mut cp = self.hex4()?;
                            if (0xDC00..0xE000).contains(&cp) {
                                return Err(self.err("lone leading surrogate in hex escape"));
                            }
                            if (0xD800..0xDC00).contains(&cp) {
                                if !self.b[self.i..].starts_with(b"\\u") {
                                    return Err(self.err("unexpected end of hex escape"));
                                }
                                self.i += 2;
                                let lo = self.hex4()?;
                                if !(0xDC00..0xE000).contains(&lo) {
                                    return Err(self.err("lone leading surrogate in hex escape"));
                                }
                                cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                            }
                            out.push(
                                char::from_u32(cp)
                                    .ok_or_else(|| self.err("invalid unicode code point"))?,
                            );
                        }
                        _ => return Err(self.err("invalid escape")),
                    }
                    start = self.i;
                }
                0..0x20 => {
                    return Err(self
                        .err("control character (\\u0000-\\u001F) found while parsing a string"));
                }
                _ => self.i += 1,
            }
        }
    }

    fn digits(&mut self) -> usize {
        let s = self.i;
        while let Some(b'0'..=b'9') = self.peek() {
            self.i += 1;
        }
        self.i - s
    }

    fn number(&mut self) -> Result<Value, Error> {
        let start = self.i;
        let neg = self.peek() == Some(b'-');
        if neg {
            self.i += 1;
        }
        let int_start = self.i;
        let n = self.digits();
        if n == 0 || (n > 1 && self.b[int_start] == b'0') {
            return Err(self.err("invalid number"));
        }
        let mut float = false;
        if self.peek() == Some(b'.') {
            self.i += 1;
            if self.digits() == 0 {
                return Err(self.err("invalid number"));
            }
            float = true;
        }
        if let Some(b'e' | b'E') = self.peek() {
            self.i += 1;
            if let Some(b'+' | b'-') = self.peek() {
                self.i += 1;
            }
            if self.digits() == 0 {
                return Err(self.err("invalid number"));
            }
            float = true;
        }
        let text = &self.s[start..self.i];
        if !float {
            // serde_json: non-negative → u64, negative → i64, `-0` → -0.0, overflow → f64
            if !neg && let Ok(u) = text.parse::<u64>() {
                return Ok(Value::Number(Num::U(u)));
            }
            if neg && let Ok(i) = text.parse::<i64>() {
                return Ok(Value::Number(if i == 0 { Num::F(-0.0) } else { Num::I(i) }));
            }
        }
        let f = crate::fmt::parse_f64(text);
        if f.is_finite() {
            Ok(Value::Number(Num::F(f)))
        } else {
            Err(self.err("number out of range"))
        }
    }
}

// ---- typed reading: `FromJson` and the `json_struct!` derive ----

/// Typed conversion from a parsed `Value`, in place of `serde::Deserialize`: serde's derive
/// instantiated a full visitor state machine per struct (about 1/8 of the wasm); here each struct
/// is a list of `field` calls that are generic only over the ~15 field types.
///
/// Semantics follow `#[serde(default)]` on the struct as the serde version had: a missing field
/// takes its `Default`, `null` is only accepted for `Option`/`Value` fields, a wrong type is an
/// error for the whole value, unknown fields are ignored. Not kept: serde's quirk of also
/// reading a struct from an array of its fields in order.
pub trait FromJson: Sized {
    fn from_json(v: Value) -> Result<Self, Error>;
}

fn invalid(v: &Value, want: &str) -> Error {
    Error(format!("invalid type: {}, expected {want}", kind(v)))
}

impl FromJson for Value {
    fn from_json(v: Value) -> Result<Self, Error> {
        Ok(v)
    }
}
impl FromJson for String {
    fn from_json(v: Value) -> Result<Self, Error> {
        match v {
            Value::String(s) => Ok(s),
            v => Err(invalid(&v, "a string")),
        }
    }
}
impl FromJson for bool {
    fn from_json(v: Value) -> Result<Self, Error> {
        v.as_bool().ok_or_else(|| invalid(&v, "a boolean"))
    }
}
impl FromJson for f64 {
    fn from_json(v: Value) -> Result<Self, Error> {
        v.as_f64().ok_or_else(|| invalid(&v, "f64"))
    }
}
impl FromJson for u64 {
    fn from_json(v: Value) -> Result<Self, Error> {
        v.as_u64().ok_or_else(|| invalid(&v, "u64"))
    }
}
impl FromJson for usize {
    fn from_json(v: Value) -> Result<Self, Error> {
        u64::from_json(v).and_then(|n| {
            usize::try_from(n)
                .map_err(|_| Error(format!("invalid value: integer `{n}`, expected usize")))
        })
    }
}
impl FromJson for u32 {
    fn from_json(v: Value) -> Result<Self, Error> {
        u64::from_json(v).and_then(|n| {
            u32::try_from(n)
                .map_err(|_| Error(format!("invalid value: integer `{n}`, expected u32")))
        })
    }
}
impl<T: FromJson> FromJson for Option<T> {
    fn from_json(v: Value) -> Result<Self, Error> {
        match v {
            Value::Null => Ok(None),
            v => T::from_json(v).map(Some),
        }
    }
}
impl<T: FromJson> FromJson for Vec<T> {
    fn from_json(v: Value) -> Result<Self, Error> {
        match v {
            Value::Array(a) => a.into_iter().map(T::from_json).collect(),
            v => Err(invalid(&v, "a sequence")),
        }
    }
}
impl<T: FromJson> FromJson for BTreeMap<String, T> {
    fn from_json(v: Value) -> Result<Self, Error> {
        match v {
            Value::Object(m) => m
                .into_iter()
                .map(|(k, v)| Ok((k, T::from_json(v)?)))
                .collect(),
            v => Err(invalid(&v, "a map")),
        }
    }
}
impl<A: FromJson, B: FromJson, C: FromJson> FromJson for (A, B, C) {
    fn from_json(v: Value) -> Result<Self, Error> {
        match v {
            Value::Array(a) if a.len() == 3 => {
                let mut it = a.into_iter();
                let mut next = || it.next().unwrap_or_default();
                Ok((
                    A::from_json(next())?,
                    B::from_json(next())?,
                    C::from_json(next())?,
                ))
            }
            Value::Array(a) => Err(Error(format!(
                "invalid length {}, expected a tuple of size 3",
                a.len()
            ))),
            v => Err(invalid(&v, "a tuple of size 3")),
        }
    }
}

/// The object a struct is read from: its entries (sorted, from the `BTreeMap`) and the first
/// field error. Fields never fail on their own; `done` reports the first error, so a struct's
/// `from_json` is a flat list of calls without per-field unwinding.
pub struct Fields(Vec<(String, Value)>, Option<Error>);

impl Fields {
    pub fn new(v: Value) -> Result<Fields, Error> {
        match v {
            Value::Object(m) => Ok(Fields(m.into_iter().collect(), None)),
            v => Err(invalid(&v, "a map")),
        }
    }

    fn take(&mut self, key: &str) -> Option<Value> {
        let i = self.0.binary_search_by(|(k, _)| k.as_str().cmp(key)).ok()?;
        Some(std::mem::take(&mut self.0[i].1))
    }

    /// A `#[serde(default)]` field: missing → `Default`.
    pub fn field<T: FromJson + Default>(&mut self, key: &str) -> T {
        let v = self.take(key);
        self.conv(v)
    }

    /// A required field (no serde default).
    pub fn required<T: FromJson + Default>(&mut self, key: &str) -> T {
        let v = self.take(key);
        if v.is_none() {
            self.1
                .get_or_insert_with(|| Error(format!("missing field `{key}`")));
        }
        self.conv(v)
    }

    fn conv<T: FromJson + Default>(&mut self, v: Option<Value>) -> T {
        match v.map(T::from_json) {
            Some(Ok(t)) => t,
            None => T::default(),
            Some(Err(e)) => {
                self.1.get_or_insert(e);
                T::default()
            }
        }
    }

    pub fn done<T>(self, t: T) -> Result<T, Error> {
        match self.1 {
            None => Ok(t),
            Some(e) => Err(e),
        }
    }
}

/// Applies an `/api/events` patch (perch-web `stream.rs`) to the last snapshot, in place:
/// `set` replaces top-level keys, `del` removes them, `arr` rebuilds arrays from `[i, n]` (copy
/// `n` old items from `i`) and `[item]` (a new item).
pub fn apply_patch(snap: &mut Value, p: Value) {
    let (Value::Object(o), Value::Object(mut p)) = (snap, p) else { return };
    if let Some(Value::Object(set)) = p.remove("set") {
        o.extend(set);
    }
    if let Some(Value::Object(arr)) = p.remove("arr") {
        for (k, ops) in arr {
            let prev = match o.remove(&k) {
                Some(Value::Array(a)) => a,
                _ => Vec::new(),
            };
            let mut out = Vec::new();
            for op in ops.as_array().into_iter().flatten() {
                match op.as_array().map(Vec::as_slice) {
                    Some([i, n]) if i.as_u64().is_some() && n.as_u64().is_some() => {
                        let (i, n) = (i.as_u64().unwrap_or(0) as usize, n.as_u64().unwrap_or(0) as usize);
                        out.extend(prev.iter().skip(i).take(n).cloned());
                    }
                    Some([item]) => out.push(item.clone()),
                    _ => {}
                }
            }
            o.insert(k, Value::Array(out));
        }
    }
    if let Some(Value::Array(del)) = p.remove("del") {
        for k in del.iter().filter_map(Value::as_str) {
            o.remove(k);
        }
    }
}

pub fn from_str<T: FromJson>(s: &str) -> Result<T, Error> {
    T::from_json(parse(s)?)
}

/// Declares a struct and its `FromJson` (every field defaulted, like `#[serde(default)]`).
/// The JSON key is the field name unless given as `field: Type = "jsonKey"`.
#[doc(hidden)]
#[macro_export]
macro_rules! __json_struct {
    ($(#[$m:meta])* pub struct $name:ident {
        $($(#[$fm:meta])* pub $f:ident : $t:ty $(= $k:literal)?),* $(,)?
    }) => {
        $(#[$m])*
        pub struct $name {
            $($(#[$fm])* pub $f: $t,)*
        }
        impl $crate::json::FromJson for $name {
            fn from_json(v: $crate::json::Value) -> Result<Self, $crate::json::Error> {
                let mut m = $crate::json::Fields::new(v)?;
                let r = $name { $($f: m.field($crate::json::json_struct!(@key $f $($k)?)),)* };
                m.done(r)
            }
        }
    };
    (@key $f:ident) => { stringify!($f) };
    (@key $f:ident $k:literal) => { $k };
}
pub use crate::__json_struct as json_struct;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_patch_like_the_server() {
        // A patch as perch-web `stream::patch` writes it.
        let mut v = parse(r#"{"now":1,"gone":true,"l":[{"a":1},{"a":2},{"a":3}],"m":[1]}"#).unwrap();
        let p = parse(r#"{"set":{"now":2,"m":[[5]]},"arr":{"l":[[1,2],[{"a":9}],[0,1]]},"del":["gone"]}"#).unwrap();
        apply_patch(&mut v, p);
        assert_eq!(v.to_string(), r#"{"l":[{"a":2},{"a":3},{"a":9},{"a":1}],"m":[[5]],"now":2}"#);
    }

    #[test]
    fn parse_and_write_round_trip() {
        let s = r#"{"a":[1,-2,3.5,true,false,null],"b":{"c":"d"},"e":""}"#;
        let v = parse(s).unwrap();
        assert_eq!(v.to_string(), s);
        assert_eq!(v["a"][0].as_u64(), Some(1));
        assert_eq!(v["a"][1].as_i64(), Some(-2));
        assert_eq!(v["a"][1].as_u64(), None);
        assert_eq!(v["a"][2].as_f64(), Some(3.5));
        assert_eq!(v["a"][2].as_u64(), None);
        assert_eq!(v["a"][3].as_bool(), Some(true));
        assert!(v["a"][5].is_null());
        assert!(v["missing"]["deeper"][3].is_null());
        assert_eq!(
            v.get("b").and_then(|b| b.get("c")).and_then(Value::as_str),
            Some("d")
        );
        assert_eq!(v["a"].as_array().map(Vec::len), Some(6));
        assert_eq!(v.as_object().map(|m| m.len()), Some(3));
        // whitespace everywhere, keys come out sorted
        let v = parse(" \n{ \"z\" : 1 ,\t\"a\":[ ] , \"m\" : { } }\r\n").unwrap();
        assert_eq!(v.to_string(), r#"{"a":[],"m":{},"z":1}"#);
    }

    #[test]
    fn numbers() {
        let n = |s: &str| parse(s).unwrap();
        assert_eq!(n("0"), Value::Number(Num::U(0)));
        assert_eq!(n("18446744073709551615"), Value::Number(Num::U(u64::MAX)));
        assert_eq!(
            n("18446744073709551616"),
            Value::Number(Num::F(18446744073709551616.0))
        );
        assert_eq!(n("-9223372036854775808"), Value::Number(Num::I(i64::MIN)));
        assert_eq!(n("1e3"), Value::Number(Num::F(1000.0)));
        assert_eq!(n("-1.5E-2"), Value::Number(Num::F(-0.015)));
        assert_eq!(n("2.0").as_u64(), None);
        assert_eq!(n("2.0").as_f64(), Some(2.0));
        for bad in ["01", "-", "1.", ".5", "1e", "+1", "1e999", "NaN", "--1"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        // writer: integers as integers, finite floats like JS, non-finite → null
        assert_eq!(json!(48000.0f32).to_string(), "48000");
        assert_eq!(json!(0.25).to_string(), "0.25");
        assert_eq!(json!(f64::NAN).to_string(), "null");
        assert_eq!(json!(-7i64).to_string(), "-7");
        assert_eq!(json!(7usize).to_string(), "7");
    }

    #[test]
    fn strings_and_escapes() {
        let v = parse(r#""a\"b\\c\/d\b\f\n\r\t\u0041\u00e9\u20ac\ud83d\ude00 ü""#).unwrap();
        assert_eq!(v.as_str(), Some("a\"b\\c/d\u{8}\u{c}\n\r\tAé€😀 ü"));
        assert_eq!(v.to_string(), "\"a\\\"b\\\\c/d\\b\\f\\n\\r\\tAé€😀 ü\"");
        assert_eq!(
            json!("\u{1}\u{1f}\u{7f}").to_string(),
            "\"\\u0001\\u001f\u{7f}\""
        );
        for bad in [
            r#""\ud83d""#,
            r#""\ude00""#,
            r#""\ud83d\u0041""#,
            r#""\x""#,
            r#""\u12""#,
            "\"a\nb\"",
            "\"abc",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn structure_errors() {
        for bad in [
            "",
            "[1,]",
            "{\"a\":1,}",
            "{\"a\" 1}",
            "{a:1}",
            "[1 2]",
            "[1",
            "{\"a\":1",
            "nul",
            "true x",
            "[]]",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        let deep = "[".repeat(200) + &"]".repeat(200);
        assert!(parse(&deep).is_err());
        let ok = "[".repeat(100) + &"]".repeat(100);
        assert!(parse(&ok).is_ok());
        assert_eq!(
            parse("{\"a\":\n tru}").unwrap_err().to_string(),
            "expected value at line 2 column 1"
        );
    }

    #[test]
    fn index_mut_and_macro() {
        let mut d = Value::Null;
        d["boss"]["thinking"] = json!("high");
        d["list"] = json!([]);
        d["list"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "model": "m", "n": 2, "on": true }));
        d["list"][0]["note"] = json!(String::from("x"));
        let ids = vec!["a".to_string(), "b".to_string()];
        d["ids"] = json!(ids);
        d["opt"] = json!(None::<u32>);
        assert_eq!(ids.len(), 2); // json! borrows like serde_json's
        assert_eq!(
            d.to_string(),
            r#"{"boss":{"thinking":"high"},"ids":["a","b"],"list":[{"model":"m","n":2,"note":"x","on":true}],"opt":null}"#
        );
        assert_eq!(json!({}).to_string(), "{}");
        assert_eq!(json!([1, "x"]).to_string(), r#"[1,"x"]"#);
    }

    json_struct! {
        #[derive(Debug, Default, PartialEq)]
        pub struct Inner {
            pub some_name: String = "someName",
            pub n: usize,
            pub f: f64,
            pub o: Option<String>,
            pub list: Vec<(f64, f64, String)>,
            pub any: Option<Value>,
            pub map: BTreeMap<String, Vec<Option<f64>>>,
            pub small: u32,
            pub flag: bool,
        }
    }

    #[test]
    fn typed_structs() {
        let x: Inner = from_str(
            r#"{"someName":"s","n":3,"f":2,"o":null,"list":[[1,2.5,"w"]],"any":{"k":[1]},"map":{"a":[1,null]},"small":7,"flag":true,"unknown":{"deep":[1,2,{"x":null}]}}"#,
        )
        .unwrap();
        assert_eq!(x.some_name, "s");
        assert_eq!(x.n, 3);
        assert_eq!(x.f, 2.0);
        assert_eq!(x.o, None);
        assert_eq!(x.list, vec![(1.0, 2.5, "w".to_string())]);
        assert_eq!(x.any.unwrap().to_string(), r#"{"k":[1]}"#);
        assert_eq!(x.map["a"], vec![Some(1.0), None]);
        assert_eq!((x.small, x.flag), (7, true));
        // defaults for everything missing; `null` only for Option/Value
        assert_eq!(from_str::<Inner>("{}").unwrap(), Inner::default());
        assert_eq!(
            from_str::<Inner>(r#"{"any":null}"#).unwrap(),
            Inner::default()
        );
        for bad in [
            r#"{"someName":null}"#,
            r#"{"n":"3"}"#,
            r#"{"n":3.0}"#,
            r#"{"n":-1}"#,
            r#"{"small":4294967296}"#,
            r#"{"flag":1}"#,
            r#"{"list":[[1,2,"w",4]]}"#,
            r#"{"list":[[1,2]]}"#,
            r#"{"list":{}}"#,
            r#"{"map":[]}"#,
            "[]",
        ] {
            assert!(from_str::<Inner>(bad).is_err(), "{bad}");
        }
        let v: Vec<Value> = from_str(r#"[1,"a",null]"#).unwrap();
        assert_eq!(v.len(), 3);
    }
}
