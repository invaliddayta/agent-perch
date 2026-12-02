//! Static Perch glTF 2.0 Binary (GLB) validator and parser.
//!
//! Shared between native CLI/server ingest and the browser WASM 3D viewer.
//! Enforces the static untextured GLB profile with bounded parsing, strict allowlists,
//! finite coordinate/transform validation, and exact binary bounds computation.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const GLB_MAGIC: u32 = 0x4654_6c67;
pub const GLB_VERSION: u32 = 2;
pub const GLB_CHUNK_JSON: u32 = 0x4e4f_534a;
pub const GLB_CHUNK_BIN: u32 = 0x004e_4942;

const MIB: usize = 1024 * 1024;
pub const GLB_MAX_BYTES: usize = 24 * MIB;
pub const GLB_MAX_JSON_BYTES: usize = 2 * MIB;
pub const GLB_MAX_TRIANGLES: usize = 1_000_000;
pub const GLB_MAX_DRAW_CALLS: usize = 1024;
pub const GLB_MAX_LAYOUT_BYTES: usize = 24 * MIB;
pub const GLB_MAX_ELEMENTS: usize = 3_000_000;
pub const GLB_MAX_BUFFER_VIEWS: usize = 4096;
pub const GLB_MAX_ACCESSORS: usize = 4096;
pub const GLB_MAX_NODES: usize = 1024;
pub const GLB_MAX_MESHES: usize = 512;
pub const GLB_MAX_MATERIALS: usize = 256;
pub const GLB_MAX_DEPTH: usize = 24;
pub const GLB_MAX_JSON_TOKENS: usize = 160_000;
pub const GLB_MAX_COORD: f64 = 1_000_000.0;

const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991; // 2^53 - 1

/// Validation or parsing error returned by [`parse_glb_prefix`] or [`validate_glb_bytes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlbError(pub String);

impl std::fmt::Display for GlbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for GlbError {}

impl GlbError {
    fn raw(msg: impl Into<String>) -> Self {
        Self(msg.into())
    }

    fn fail(msg: impl AsRef<str>) -> Self {
        Self(format!("GLB {}.", msg.as_ref()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AlphaMode {
    Opaque,
    Mask,
    Blend,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GlbAccessor {
    /// Byte offset from the start of the GLB byte slice.
    pub offset: usize,
    pub count: usize,
    /// glTF componentType: 5121 (u8), 5123 (u16), 5125 (u32), or 5126 (f32).
    pub component: u32,
    /// Number of scalar components per element: 1, 2, 3, or 4.
    pub width: usize,
    pub normalized: bool,
    /// Exact component-wise minimum computed from binary data.
    pub min: Vec<f64>,
    /// Exact component-wise maximum computed from binary data.
    pub max: Vec<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlbPrimitive {
    pub pos: usize,
    pub normal: Option<usize>,
    pub color: Option<usize>,
    pub index: Option<usize>,
    pub material: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlbMesh {
    pub name: Option<String>,
    pub draws: usize,
    pub cost: usize,
    pub geometry: Vec<GlbPrimitive>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodePerchMeta {
    pub part: Option<String>,
    pub label: Option<String>,
    pub group: Option<String>,
    pub explode: Option<[f64; 3]>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GlbNode {
    pub name: Option<String>,
    pub children: Vec<usize>,
    pub mesh: Option<usize>,
    pub matrix: Option<[f64; 16]>,
    pub translation: Option<[f64; 3]>,
    pub rotation: Option<[f64; 4]>,
    pub scale: Option<[f64; 3]>,
    pub perch: Option<NodePerchMeta>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GlbMaterial {
    pub color: [f64; 4],
    pub metallic: f64,
    pub roughness: f64,
    pub emissive: [f64; 3],
    pub alpha: AlphaMode,
    pub cutoff: f64,
    pub double_sided: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlbStats {
    pub nodes: usize,
    pub meshes: usize,
    pub primitives: usize,
    pub triangles: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScenePerchMeta {
    pub z_up: bool,
    pub summary: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ValidatedGlb {
    pub roots: Vec<usize>,
    pub nodes: Vec<GlbNode>,
    pub meshes: Vec<GlbMesh>,
    pub accessors: Vec<GlbAccessor>,
    pub materials: Vec<GlbMaterial>,
    pub name: Option<String>,
    pub z_up: bool,
    pub summary: Option<String>,
    pub scene: ScenePerchMeta,
    pub stats: GlbStats,
}

#[inline]
fn read_u32_le(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

#[inline]
fn read_u16_le(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

#[inline]
fn read_f32_le(bytes: &[u8], offset: usize) -> f32 {
    f32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

/// Validate the 20-byte GLB header + JSON chunk header against `actual_size` before allocating or reading the full file.
/// Returns the validated JSON chunk byte length.
pub fn parse_glb_prefix(prefix: &[u8], actual_size: usize) -> Result<usize, GlbError> {
    if actual_size < 20 || prefix.len() < 20 {
        return Err(GlbError::raw("GLB file is truncated."));
    }
    if actual_size > GLB_MAX_BYTES {
        return Err(GlbError::raw("GLB file exceeds the 24 MiB limit."));
    }
    if read_u32_le(prefix, 0) != GLB_MAGIC {
        return Err(GlbError::raw("Not a valid GLB file."));
    }
    if read_u32_le(prefix, 4) != GLB_VERSION {
        return Err(GlbError::raw("Only glTF 2.0 GLB files are supported."));
    }
    if (read_u32_le(prefix, 8) as usize) != actual_size {
        return Err(GlbError::raw("GLB header length does not match file size."));
    }
    let json_length = read_u32_le(prefix, 12) as usize;
    if read_u32_le(prefix, 16) != GLB_CHUNK_JSON {
        return Err(GlbError::raw("GLB must start with a JSON chunk."));
    }
    if json_length < 2 || !json_length.is_multiple_of(4) {
        return Err(GlbError::raw("GLB JSON chunk length is invalid."));
    }
    if json_length > GLB_MAX_JSON_BYTES {
        return Err(GlbError::raw("GLB JSON metadata exceeds size limit."));
    }
    if 20usize.checked_add(json_length).is_none_or(|end| end > actual_size) {
        return Err(GlbError::raw("GLB JSON chunk extends past end of file."));
    }
    Ok(json_length)
}

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

fn as_object<'a>(
    v: Option<&'a Value>,
    fields: &[&str],
    what: &str,
) -> Result<&'a Map<String, Value>, GlbError> {
    let Some(Value::Object(map)) = v else {
        return Err(GlbError::fail(format!("invalid {what}")));
    };
    for k in map.keys() {
        if !fields.iter().any(|&f| f == k) {
            return Err(GlbError::fail(format!(
                "unsupported {what} field ({})",
                truncate_chars(k, 48)
            )));
        }
    }
    Ok(map)
}

fn as_list<'a>(v: Option<&'a Value>, limit: usize, what: &str) -> Result<&'a [Value], GlbError> {
    let Some(Value::Array(arr)) = v else {
        return Err(GlbError::fail(format!("invalid {what} or exceeds limit ({limit})")));
    };
    if arr.len() > limit {
        return Err(GlbError::fail(format!("invalid {what} or exceeds limit ({limit})")));
    }
    Ok(arr)
}

fn as_int(v: Option<&Value>, max: usize, what: &str) -> Result<usize, GlbError> {
    let Some(Value::Number(n)) = v else {
        return Err(GlbError::fail(format!("invalid {what}")));
    };
    let val_u64 = if let Some(u) = n.as_u64() {
        if u > MAX_SAFE_INTEGER {
            return Err(GlbError::fail(format!("invalid {what}")));
        }
        u
    } else if let Some(f) = n.as_f64() {
        if !f.is_finite() || f < 0.0 || f.fract() != 0.0 || f > (MAX_SAFE_INTEGER as f64) {
            return Err(GlbError::fail(format!("invalid {what}")));
        }
        f as u64
    } else {
        return Err(GlbError::fail(format!("invalid {what}")));
    };
    if val_u64 > (max as u64) {
        return Err(GlbError::fail(format!("invalid {what}")));
    }
    Ok(val_u64 as usize)
}

fn as_index(v: Option<&Value>, len: usize, what: &str) -> Result<usize, GlbError> {
    if len == 0 {
        return Err(GlbError::fail(format!("invalid {what}")));
    }
    as_int(v, len - 1, what)
}

fn as_optional_index(v: Option<&Value>, len: usize, what: &str) -> Result<Option<usize>, GlbError> {
    match v {
        None => Ok(None),
        Some(val) => Ok(Some(as_index(Some(val), len, what)?)),
    }
}

fn as_num(v: Option<&Value>, min: f64, max: f64, what: &str) -> Result<f64, GlbError> {
    let Some(Value::Number(n)) = v else {
        return Err(GlbError::fail(format!("invalid {what}")));
    };
    let Some(f) = n.as_f64() else {
        return Err(GlbError::fail(format!("invalid {what}")));
    };
    if !f.is_finite() || f < min || f > max {
        return Err(GlbError::fail(format!("invalid {what}")));
    }
    Ok(f)
}

fn as_vec(v: Option<&Value>, n: usize, min: f64, max: f64, what: &str) -> Result<Vec<f64>, GlbError> {
    let arr = as_list(v, n, what)?;
    if arr.len() != n {
        return Err(GlbError::fail(format!("invalid {what} length")));
    }
    let mut out = Vec::with_capacity(n);
    for x in arr {
        out.push(as_num(Some(x), min, max, what)?);
    }
    Ok(out)
}

fn as_vec3(v: Option<&Value>, min: f64, max: f64, what: &str) -> Result<[f64; 3], GlbError> {
    let v = as_vec(v, 3, min, max, what)?;
    Ok([v[0], v[1], v[2]])
}

fn as_vec4(v: Option<&Value>, min: f64, max: f64, what: &str) -> Result<[f64; 4], GlbError> {
    let v = as_vec(v, 4, min, max, what)?;
    Ok([v[0], v[1], v[2], v[3]])
}

fn as_mat4(v: Option<&Value>, min: f64, max: f64, what: &str) -> Result<[f64; 16], GlbError> {
    let v = as_vec(v, 16, min, max, what)?;
    let mut out = [0.0; 16];
    out.copy_from_slice(&v);
    Ok(out)
}

fn opt_str(v: Option<&Value>, max_chars: usize) -> Option<String> {
    v.and_then(|x| x.as_str()).map(|s| truncate_chars(s, max_chars))
}

fn parse_json(bytes: &[u8]) -> Result<Value, GlbError> {
    let mut depth: isize = 0;
    let mut tokens: usize = 0;
    let mut quoted = false;
    let mut escaped = false;
    for &c in bytes {
        if c == 0 {
            return Err(GlbError::fail("JSON chunk contains NUL bytes"));
        }
        if quoted {
            if escaped {
                escaped = false;
            } else if c == b'\\' {
                escaped = true;
            } else if c == b'"' {
                quoted = false;
            }
            continue;
        }
        if c == b'"' {
            quoted = true;
        }
        if c == b'{' || c == b'[' {
            depth += 1;
            if depth > GLB_MAX_DEPTH as isize {
                return Err(GlbError::fail("JSON nesting exceeds depth limit"));
            }
        }
        if c == b'}' || c == b']' {
            depth -= 1;
        }
        if c == b',' || c == b':' {
            tokens += 1;
            if tokens > GLB_MAX_JSON_TOKENS {
                return Err(GlbError::fail("JSON structure exceeds token limit"));
            }
        }
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|_| GlbError::fail("JSON chunk is not valid JSON or UTF-8"))?;
    serde_json::from_str::<Value>(text)
        .map_err(|_| GlbError::fail("JSON chunk is not valid JSON or UTF-8"))
}

fn check_keys(v: &Value, depth: usize) -> Result<(), GlbError> {
    if depth > GLB_MAX_DEPTH {
        return Err(GlbError::fail("JSON nesting exceeds depth limit"));
    }
    match v {
        Value::Array(arr) => {
            for x in arr {
                check_keys(x, depth + 1)?;
            }
        }
        Value::Object(map) => {
            for (k, val) in map {
                if k.eq_ignore_ascii_case("uri") {
                    return Err(GlbError::fail("must be self-contained without external URIs"));
                }
                if k.eq_ignore_ascii_case("extensions")
                    || k.eq_ignore_ascii_case("extensionsUsed")
                    || k.eq_ignore_ascii_case("extensionsRequired")
                {
                    return Err(GlbError::fail("extensions are not supported"));
                }
                if k == "__proto__" || k == "constructor" || k == "prototype" {
                    return Err(GlbError::fail("contains an unsupported object key"));
                }
                check_keys(val, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

#[inline]
fn hypot3(v: [f64; 3]) -> f64 {
    let m = v[0].abs().max(v[1].abs()).max(v[2].abs());
    if m == 0.0 {
        return 0.0;
    }
    let x = v[0] / m;
    let y = v[1] / m;
    let z = v[2] / m;
    m * (x * x + y * y + z * z).sqrt()
}

#[inline]
fn hypot4(v: [f64; 4]) -> f64 {
    let m = v[0].abs().max(v[1].abs()).max(v[2].abs()).max(v[3].abs());
    if m == 0.0 {
        return 0.0;
    }
    let a = v[0] / m;
    let b = v[1] / m;
    let c = v[2] / m;
    let d = v[3] / m;
    m * (a * a + b * b + c * c + d * d).sqrt()
}

#[inline]
fn dot3(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

struct BufferView {
    off: usize,
    len: usize,
    stride: Option<usize>,
}

/// Validate a complete GLB binary payload and return its validated scene graph, accessors, bounds, and stats.
pub fn validate_glb_bytes(bytes: &[u8]) -> Result<ValidatedGlb, GlbError> {
    let json_length = parse_glb_prefix(bytes, bytes.len())?;
    let json_end = 20 + json_length;
    if bytes.len() < json_end + 8 {
        return Err(GlbError::fail("binary chunk header is truncated"));
    }
    let end = json_end + 8;
    let bin_length = read_u32_le(bytes, json_end) as usize;
    if read_u32_le(bytes, json_end + 4) != GLB_CHUNK_BIN {
        return Err(GlbError::fail("contains an unsupported chunk type"));
    }
    if bin_length == 0
        || !bin_length.is_multiple_of(4)
        || end.checked_add(bin_length) != Some(bytes.len())
    {
        return Err(GlbError::fail("binary chunk length does not match file size"));
    }

    let json = parse_json(&bytes[20..json_end])?;
    check_keys(&json, 0)?;

    let d = as_object(
        Some(&json),
        &[
            "asset",
            "scene",
            "scenes",
            "nodes",
            "meshes",
            "materials",
            "accessors",
            "bufferViews",
            "buffers",
            "extras",
        ],
        "document",
    )?;

    let asset = as_object(
        d.get("asset"),
        &["version", "minVersion", "generator", "copyright", "extras"],
        "asset",
    )?;
    if asset.get("version").and_then(Value::as_str) != Some("2.0")
        || asset
            .get("minVersion")
            .is_some_and(|v| v.as_str() != Some("2.0"))
    {
        return Err(GlbError::fail("asset version must be glTF 2.0"));
    }

    let buffers = as_list(d.get("buffers"), 1, "buffers")?;
    let b = as_object(buffers.first(), &["name", "byteLength", "extras"], "buffer")?;
    let buffer_bytes = as_int(b.get("byteLength"), bin_length, "buffer length")?;
    if bin_length - buffer_bytes > 3 {
        return Err(GlbError::fail("BIN chunk does not match embedded buffer length"));
    }

    let mut views_bytes: usize = 0;
    let raw_views = as_list(d.get("bufferViews"), GLB_MAX_BUFFER_VIEWS, "bufferViews")?;
    let mut views = Vec::with_capacity(raw_views.len());
    for v in raw_views {
        let bv = as_object(
            Some(v),
            &["name", "buffer", "byteLength", "byteOffset", "byteStride", "target", "extras"],
            "bufferView",
        )?;
        if as_int(bv.get("buffer"), 0, "bufferView buffer").is_err() {
            return Err(GlbError::fail("bufferView must reference embedded buffer 0"));
        }
        let off = match bv.get("byteOffset") {
            None => 0,
            Some(val) => as_int(Some(val), buffer_bytes, "bufferView offset")?,
        };
        let len = as_int(bv.get("byteLength"), buffer_bytes, "bufferView length")?;
        if len == 0 || !off.is_multiple_of(4) || off.checked_add(len).is_none_or(|e| e > buffer_bytes) {
            return Err(GlbError::fail(
                "bufferView range exceeds embedded buffer or is unaligned",
            ));
        }
        views_bytes = views_bytes.saturating_add(len);
        if views_bytes > GLB_MAX_LAYOUT_BYTES {
            return Err(GlbError::fail("aggregate bufferView bytes exceed limit"));
        }
        let stride = match bv.get("byteStride") {
            None => None,
            Some(val) => {
                let s = as_int(Some(val), 252, "bufferView stride")?;
                if s == 0 || !s.is_multiple_of(4) {
                    return Err(GlbError::fail("invalid bufferView stride"));
                }
                Some(s)
            }
        };
        if let Some(target_val) = bv.get("target") {
            let target = as_int(Some(target_val), 34963, "bufferView target")
                .map_err(|_| GlbError::fail("invalid bufferView target"))?;
            if target != 34962 && target != 34963 {
                return Err(GlbError::fail("invalid bufferView target"));
            }
        }
        views.push(BufferView { off, len, stride });
    }

    let mut layouts_bytes: usize = 0;
    let mut elements: usize = 0;
    let raw_accessors = as_list(d.get("accessors"), GLB_MAX_ACCESSORS, "accessors")?;
    let mut accessors = Vec::with_capacity(raw_accessors.len());
    for a in raw_accessors {
        let o = as_object(
            Some(a),
            &[
                "name",
                "bufferView",
                "byteOffset",
                "componentType",
                "normalized",
                "count",
                "type",
                "min",
                "max",
                "extras",
            ],
            "accessor",
        )?;
        let bv_idx = as_index(o.get("bufferView"), views.len(), "accessor bufferView")?;
        let bv = &views[bv_idx];
        let component = as_int(o.get("componentType"), 5126, "accessor component type")? as u32;
        let size: usize = match component {
            5126 | 5125 => 4,
            5123 => 2,
            5121 => 1,
            _ => return Err(GlbError::fail("unsupported accessor component type")),
        };
        let width: usize = match o.get("type").and_then(Value::as_str) {
            Some("VEC4") => 4,
            Some("VEC3") => 3,
            Some("VEC2") => 2,
            Some("SCALAR") => 1,
            _ => return Err(GlbError::fail("unsupported accessor type")),
        };
        let normalized = match o.get("normalized") {
            None => false,
            Some(Value::Bool(b)) => *b,
            _ => return Err(GlbError::fail("invalid accessor normalization")),
        };
        if normalized && component != 5121 && component != 5123 {
            return Err(GlbError::fail("invalid accessor normalization"));
        }
        let count = as_int(o.get("count"), GLB_MAX_TRIANGLES * 3, "accessor count")?;
        let off = match o.get("byteOffset") {
            None => 0,
            Some(val) => as_int(Some(val), bv.len, "accessor offset")?,
        };
        let elem_bytes = size * width;
        let len = count
            .checked_mul(elem_bytes)
            .ok_or_else(|| GlbError::fail("accessor layout exceeds bufferView or is not packed and aligned"))?;
        if count == 0
            || !off.is_multiple_of(size)
            || off.checked_add(len).is_none_or(|e| e > bv.len)
            || bv.stride.is_some_and(|s| s != elem_bytes)
        {
            return Err(GlbError::fail(
                "accessor layout exceeds bufferView or is not packed and aligned",
            ));
        }
        layouts_bytes = layouts_bytes.saturating_add(len);
        elements = elements.saturating_add(count.saturating_mul(width));
        if layouts_bytes > GLB_MAX_LAYOUT_BYTES || elements > GLB_MAX_ELEMENTS {
            return Err(GlbError::fail("aggregate accessor work exceeds limit"));
        }
        for key in ["min", "max"] {
            if let Some(val) = o.get(key) {
                as_vec(
                    Some(val),
                    width,
                    -(0xffff_ffffu64 as f64),
                    0xffff_ffffu64 as f64,
                    &format!("accessor {key}"),
                )?;
            }
        }
        accessors.push(GlbAccessor {
            offset: end + bv.off + off,
            count,
            component,
            width,
            normalized,
            min: Vec::new(),
            max: Vec::new(),
        });
    }

    let raw_materials = match d.get("materials") {
        None => &[][..],
        Some(v) => as_list(Some(v), GLB_MAX_MATERIALS, "materials")?,
    };
    let mut materials = Vec::with_capacity(raw_materials.len());
    for m in raw_materials {
        let o = as_object(
            Some(m),
            &[
                "name",
                "pbrMetallicRoughness",
                "emissiveFactor",
                "alphaMode",
                "alphaCutoff",
                "doubleSided",
                "extras",
            ],
            "material",
        )?;
        let empty_map = Map::new();
        let p = match o.get("pbrMetallicRoughness") {
            None => &empty_map,
            Some(val) => as_object(
                Some(val),
                &["baseColorFactor", "metallicFactor", "roughnessFactor"],
                "material PBR",
            )?,
        };
        let alpha = match o.get("alphaMode") {
            None => AlphaMode::Opaque,
            Some(Value::String(s)) if s == "OPAQUE" => AlphaMode::Opaque,
            Some(Value::String(s)) if s == "MASK" => AlphaMode::Mask,
            Some(Value::String(s)) if s == "BLEND" => AlphaMode::Blend,
            _ => return Err(GlbError::fail("invalid material alpha mode")),
        };
        let double_sided = match o.get("doubleSided") {
            None => false,
            Some(Value::Bool(b)) => *b,
            _ => return Err(GlbError::fail("invalid doubleSided material flag")),
        };
        let color = match p.get("baseColorFactor") {
            None => [1.0, 1.0, 1.0, 1.0],
            Some(val) => as_vec4(Some(val), 0.0, 1.0, "material base color")?,
        };
        let metallic = match p.get("metallicFactor") {
            None => 1.0,
            Some(val) => as_num(Some(val), 0.0, 1.0, "material metallic factor")?,
        };
        let roughness = match p.get("roughnessFactor") {
            None => 1.0,
            Some(val) => as_num(Some(val), 0.0, 1.0, "material roughness factor")?,
        };
        let emissive = match o.get("emissiveFactor") {
            None => [0.0, 0.0, 0.0],
            Some(val) => as_vec3(Some(val), 0.0, 1.0, "material emissive color")?,
        };
        let cutoff = match o.get("alphaCutoff") {
            None => 0.5,
            Some(val) => as_num(Some(val), 0.0, 1.0, "material alpha cutoff")?,
        };
        materials.push(GlbMaterial {
            color,
            metallic,
            roughness,
            emissive,
            alpha,
            cutoff,
            double_sided,
        });
    }

    let mut def_primitives: usize = 0;
    let mut def_triangles: usize = 0;
    let mut index_limits: HashMap<usize, usize> = HashMap::new();
    let raw_meshes = as_list(d.get("meshes"), GLB_MAX_MESHES, "meshes")?;
    let mut meshes = Vec::with_capacity(raw_meshes.len());
    for m in raw_meshes {
        let mesh = as_object(Some(m), &["name", "primitives", "extras"], "mesh")?;
        let mut cost: usize = 0;
        let mut draws: usize = 0;
        let raw_prims = as_list(mesh.get("primitives"), GLB_MAX_DRAW_CALLS, "primitives")?;
        let mut geometry = Vec::with_capacity(raw_prims.len());
        for p in raw_prims {
            let o = as_object(
                Some(p),
                &["mode", "attributes", "indices", "material", "extras"],
                "primitive",
            )?;
            if let Some(mode_val) = o.get("mode") {
                let mode = as_int(Some(mode_val), 4, "primitive mode")
                    .map_err(|_| GlbError::fail("only TRIANGLES primitive mode is supported"))?;
                if mode != 4 {
                    return Err(GlbError::fail("only TRIANGLES primitive mode is supported"));
                }
            }
            let a = as_object(
                o.get("attributes"),
                &["POSITION", "NORMAL", "COLOR_0", "TEXCOORD_0"],
                "primitive attributes",
            )?;
            let pos = as_index(a.get("POSITION"), accessors.len(), "POSITION accessor")?;
            let positions_count = accessors[pos].count;
            if accessors[pos].width != 3 || accessors[pos].component != 5126 {
                return Err(GlbError::fail("POSITION must be float VEC3"));
            }

            let normal = as_optional_index(a.get("NORMAL"), accessors.len(), "NORMAL accessor")?;
            if let Some(i) = normal {
                let acc = &accessors[i];
                if acc.count != positions_count || acc.width != 3 || acc.component != 5126 {
                    return Err(GlbError::fail("invalid NORMAL layout or count"));
                }
            }

            let color = as_optional_index(a.get("COLOR_0"), accessors.len(), "COLOR_0 accessor")?;
            if let Some(i) = color {
                let acc = &accessors[i];
                if acc.count != positions_count
                    || (acc.width != 3 && acc.width != 4)
                    || (acc.component != 5126 && !acc.normalized)
                {
                    return Err(GlbError::fail("invalid COLOR_0 layout or count"));
                }
            }

            // TEXCOORD_0 is validated if present, not uploaded.
            let texcoord =
                as_optional_index(a.get("TEXCOORD_0"), accessors.len(), "TEXCOORD_0 accessor")?;
            if let Some(i) = texcoord {
                let acc = &accessors[i];
                if acc.count != positions_count
                    || acc.width != 2
                    || (acc.component != 5126 && !acc.normalized)
                {
                    return Err(GlbError::fail("invalid TEXCOORD_0 layout or count"));
                }
            }

            let index = as_optional_index(o.get("indices"), accessors.len(), "indices accessor")?;
            let mut count = positions_count;
            if let Some(idx) = index {
                let acc = &accessors[idx];
                if acc.width != 1 || acc.normalized || acc.component == 5126 {
                    return Err(GlbError::fail("indices must be unsigned integers"));
                }
                index_limits
                    .entry(idx)
                    .and_modify(|e| *e = (*e).min(count))
                    .or_insert(count);
                count = acc.count;
            }
            if !count.is_multiple_of(3) {
                return Err(GlbError::fail("triangle element count must be a multiple of three"));
            }
            def_primitives += 1;
            def_triangles = def_triangles.saturating_add(count / 3);
            if def_primitives > GLB_MAX_DRAW_CALLS || def_triangles > GLB_MAX_TRIANGLES {
                return Err(GlbError::fail(
                    "mesh definitions exceed primitive or triangle limit",
                ));
            }
            let material =
                as_optional_index(o.get("material"), materials.len(), "material reference")?;
            let passes = if material
                .is_some_and(|mi| materials[mi].alpha == AlphaMode::Blend && materials[mi].double_sided)
            {
                2
            } else {
                1
            };
            draws = draws.saturating_add(passes);
            cost = cost.saturating_add(passes.saturating_mul(count / 3));
            geometry.push(GlbPrimitive {
                pos,
                normal,
                color,
                index,
                material,
            });
        }
        if geometry.is_empty() {
            return Err(GlbError::fail("empty mesh"));
        }
        meshes.push(GlbMesh {
            name: opt_str(mesh.get("name"), 160),
            draws,
            cost,
            geometry,
        });
    }

    let raw_nodes = as_list(d.get("nodes"), GLB_MAX_NODES, "nodes")?;
    let mut nodes = Vec::with_capacity(raw_nodes.len());
    for n in raw_nodes {
        let o = as_object(
            Some(n),
            &[
                "name",
                "children",
                "mesh",
                "matrix",
                "translation",
                "rotation",
                "scale",
                "extras",
            ],
            "node",
        )?;
        let mesh = as_optional_index(o.get("mesh"), meshes.len(), "node mesh reference")?;
        let raw_children = match o.get("children") {
            None => &[][..],
            Some(v) => as_list(Some(v), GLB_MAX_NODES, "children")?,
        };
        let mut children = Vec::with_capacity(raw_children.len());
        for c in raw_children {
            children.push(as_index(Some(c), raw_nodes.len(), "node child reference")?);
        }
        let matrix = match o.get("matrix") {
            None => None,
            Some(v) => Some(as_mat4(Some(v), -GLB_MAX_COORD, GLB_MAX_COORD, "node matrix")?),
        };
        let translation = match o.get("translation") {
            None => None,
            Some(v) => Some(as_vec3(
                Some(v),
                -GLB_MAX_COORD,
                GLB_MAX_COORD,
                "node translation",
            )?),
        };
        let rotation = match o.get("rotation") {
            None => None,
            Some(v) => Some(as_vec4(Some(v), -1.0, 1.0, "node rotation")?),
        };
        let scale = match o.get("scale") {
            None => None,
            Some(v) => Some(as_vec3(Some(v), -1e3, 1e3, "node scale")?),
        };
        if let Some(m) = matrix
            && (translation.is_some()
                || rotation.is_some()
                || scale.is_some()
                || m[3] != 0.0
                || m[7] != 0.0
                || m[11] != 0.0
                || m[15] != 1.0)
        {
            return Err(GlbError::fail("invalid affine node matrix or mixed TRS"));
        }
        if let Some(r) = rotation
            && (hypot4(r) - 1.0).abs() > 1e-4
        {
            return Err(GlbError::fail("node rotation must be unit length"));
        }
        let perch = o
            .get("extras")
            .and_then(Value::as_object)
            .and_then(|ex| ex.get("perch"))
            .and_then(Value::as_object)
            .map(|meta| {
                let explode = match meta.get("explode") {
                    None => None,
                    Some(v) => Some(as_vec3(
                        Some(v),
                        -GLB_MAX_COORD,
                        GLB_MAX_COORD,
                        "explode offset",
                    )?),
                };
                Ok(NodePerchMeta {
                    part: opt_str(meta.get("part"), 80),
                    label: opt_str(meta.get("label"), 80),
                    group: opt_str(meta.get("group"), 32),
                    explode,
                })
            })
            .transpose()?;

        nodes.push(GlbNode {
            name: opt_str(o.get("name"), 160),
            children,
            mesh,
            matrix,
            translation,
            rotation,
            scale,
            perch,
        });
    }

    let scenes = as_list(d.get("scenes"), 1, "scenes")?;
    let scene_obj = as_object(scenes.first(), &["name", "nodes", "extras"], "scene")?;
    if let Some(scene_idx) = d.get("scene")
        && as_int(Some(scene_idx), 0, "scene").is_err()
    {
        return Err(GlbError::fail("only default scene 0 is supported"));
    }
    let raw_roots = as_list(scene_obj.get("nodes"), GLB_MAX_NODES, "scene roots")?;
    let mut roots = Vec::with_capacity(raw_roots.len());
    for r in raw_roots {
        roots.push(as_index(Some(r), nodes.len(), "scene root reference")?);
    }

    struct TraverseState<'a> {
        nodes: &'a [GlbNode],
        meshes: &'a [GlbMesh],
        visited: Vec<bool>,
        primitives: usize,
        triangles: usize,
        reached: usize,
    }

    impl<'a> TraverseState<'a> {
        fn visit(
            &mut self,
            i: usize,
            depth: usize,
            mut max_scale: f64,
            mut min_scale: f64,
            mut world_offset: f64,
        ) -> Result<(), GlbError> {
            if depth > GLB_MAX_DEPTH {
                return Err(GlbError::fail("node graph exceeds depth limit"));
            }
            if self.visited[i] {
                return Err(GlbError::fail(
                    "node graph has a cycle, repeated root or multiple parents",
                ));
            }
            self.visited[i] = true;
            self.reached += 1;
            let n = &self.nodes[i];
            let mv = if let Some(m) = n.matrix {
                [m[12], m[13], m[14]]
            } else {
                n.translation.unwrap_or([0.0, 0.0, 0.0])
            };
            let explode_len = n
                .perch
                .as_ref()
                .and_then(|p| p.explode)
                .map(hypot3)
                .unwrap_or(0.0);
            world_offset += max_scale * (hypot3(mv) + explode_len);

            let (s_max, s_min) = if let Some(m) = n.matrix {
                let cols = [
                    [m[0], m[1], m[2]],
                    [m[4], m[5], m[6]],
                    [m[8], m[9], m[10]],
                ];
                let s = [hypot3(cols[0]), hypot3(cols[1]), hypot3(cols[2])];
                for j in 0..3 {
                    for k in (j + 1)..3 {
                        if dot3(cols[j], cols[k]).abs() > 1e-5 * s[j] * s[k] {
                            return Err(GlbError::fail("sheared node matrix is unsupported"));
                        }
                    }
                }
                (s[0].max(s[1]).max(s[2]), s[0].min(s[1]).min(s[2]))
            } else if let Some(sc) = n.scale {
                let s = [sc[0].abs(), sc[1].abs(), sc[2].abs()];
                (s[0].max(s[1]).max(s[2]), s[0].min(s[1]).min(s[2]))
            } else {
                (1.0, 1.0)
            };

            max_scale *= s_max;
            min_scale *= s_min;
            if !max_scale.is_finite()
                || !min_scale.is_finite()
                || !world_offset.is_finite()
                || max_scale > 1e6
                || min_scale < 1e-9
                || world_offset > 1e9
            {
                return Err(GlbError::fail("node world transform exceeds limits"));
            }

            if let Some(mesh_idx) = n.mesh {
                let mesh = &self.meshes[mesh_idx];
                self.primitives = self.primitives.saturating_add(mesh.draws);
                self.triangles = self.triangles.saturating_add(mesh.cost);
                if self.primitives > GLB_MAX_DRAW_CALLS || self.triangles > GLB_MAX_TRIANGLES {
                    return Err(GlbError::fail(
                        "rendered instances exceed draw or triangle limit",
                    ));
                }
            }

            for &child in &n.children {
                self.visit(child, depth + 1, max_scale, min_scale, world_offset)?;
            }
            Ok(())
        }
    }

    let mut state = TraverseState {
        nodes: &nodes,
        meshes: &meshes,
        visited: vec![false; nodes.len()],
        primitives: 0,
        triangles: 0,
        reached: 0,
    };
    for &root in &roots {
        state.visit(root, 1, 1.0, 1.0, 0.0)?;
    }
    if state.reached != nodes.len() || state.triangles == 0 {
        return Err(GlbError::fail(
            "scene must reach every node and render some triangles",
        ));
    }
    let rendered_primitives = state.primitives;
    let rendered_triangles = state.triangles;

    // Scan bounded binary ranges to validate finite coords, index bounds, and exact min/max.
    for (idx, a) in accessors.iter_mut().enumerate() {
        let step: usize = match a.component {
            5126 | 5125 => 4,
            5123 => 2,
            _ => 1,
        };
        let limit = index_limits.get(&idx).copied();
        let mut min = vec![f64::INFINITY; a.width];
        let mut max = vec![f64::NEG_INFINITY; a.width];
        let mut off = a.offset;
        for _row in 0..a.count {
            for col in 0..a.width {
                let v: f64 = match a.component {
                    5126 => {
                        let f = read_f32_le(bytes, off) as f64;
                        if !f.is_finite() || f.abs() > GLB_MAX_COORD {
                            return Err(GlbError::fail(
                                "non-finite or out-of-range geometry value",
                            ));
                        }
                        f
                    }
                    5125 => {
                        let u = read_u32_le(bytes, off);
                        if let Some(lim) = limit
                            && (u as u64) >= (lim as u64)
                        {
                            return Err(GlbError::fail("index exceeds POSITION count"));
                        }
                        u as f64
                    }
                    5123 => {
                        let u = read_u16_le(bytes, off);
                        if let Some(lim) = limit
                            && (u as usize) >= lim
                        {
                            return Err(GlbError::fail("index exceeds POSITION count"));
                        }
                        u as f64
                    }
                    _ => {
                        let u = bytes[off];
                        if let Some(lim) = limit
                            && (u as usize) >= lim
                        {
                            return Err(GlbError::fail("index exceeds POSITION count"));
                        }
                        u as f64
                    }
                };
                if v < min[col] {
                    min[col] = v;
                }
                if v > max[col] {
                    max[col] = v;
                }
                off += step;
            }
        }
        a.min = min;
        a.max = max;
    }

    let scene_meta_obj = scene_obj
        .get("extras")
        .and_then(Value::as_object)
        .and_then(|ex| ex.get("perch"))
        .and_then(Value::as_object);
    let z_up = scene_meta_obj
        .and_then(|m| m.get("up"))
        .and_then(Value::as_str)
        == Some("Z");
    let summary = scene_meta_obj.and_then(|m| opt_str(m.get("summary"), 200));

    let stats = GlbStats {
        nodes: nodes.len(),
        meshes: meshes.len(),
        primitives: rendered_primitives,
        triangles: rendered_triangles,
    };

    Ok(ValidatedGlb {
        roots,
        nodes,
        meshes,
        accessors,
        materials,
        name: opt_str(scene_obj.get("name"), 160),
        z_up,
        summary: summary.clone(),
        scene: ScenePerchMeta { z_up, summary },
        stats,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[derive(Default)]
    struct PackOpts {
        magic: Option<u32>,
        version: Option<u32>,
        length_delta: i64,
        json_type: Option<u32>,
        bin_type: Option<u32>,
        extra_chunk: Option<Vec<u8>>,
    }

    fn pad4(mut buf: Vec<u8>, fill: u8) -> Vec<u8> {
        let rem = buf.len() & 3;
        if rem != 0 {
            buf.resize(buf.len() + (4 - rem), fill);
        }
        buf
    }

    fn pack_glb_raw(raw_json: Vec<u8>, bin: Option<&[u8]>, opts: PackOpts) -> Vec<u8> {
        let json_chunk = pad4(raw_json, 0x20);
        let bin_chunk = bin.filter(|b| !b.is_empty()).map(|b| pad4(b.to_vec(), 0x00));

        let mut body = Vec::new();
        body.extend_from_slice(&(json_chunk.len() as u32).to_le_bytes());
        body.extend_from_slice(&opts.json_type.unwrap_or(GLB_CHUNK_JSON).to_le_bytes());
        body.extend_from_slice(&json_chunk);

        if let Some(bc) = bin_chunk {
            body.extend_from_slice(&(bc.len() as u32).to_le_bytes());
            body.extend_from_slice(&opts.bin_type.unwrap_or(GLB_CHUNK_BIN).to_le_bytes());
            body.extend_from_slice(&bc);
        }
        if let Some(extra) = opts.extra_chunk {
            body.extend_from_slice(&extra);
        }

        let total_len = ((12 + body.len()) as i64 + opts.length_delta) as u32;
        let mut out = Vec::with_capacity(12 + body.len());
        out.extend_from_slice(&opts.magic.unwrap_or(GLB_MAGIC).to_le_bytes());
        out.extend_from_slice(&opts.version.unwrap_or(GLB_VERSION).to_le_bytes());
        out.extend_from_slice(&total_len.to_le_bytes());
        out.extend_from_slice(&body);
        out
    }

    fn pack_glb(gltf: &Value, bin: Option<&[u8]>, opts: PackOpts) -> Vec<u8> {
        let raw = serde_json::to_vec(gltf).expect("serialize gltf");
        pack_glb_raw(raw, bin, opts)
    }

    struct BoxGeom {
        pos: Vec<f32>,
        nor: Vec<f32>,
        idx: Vec<u16>,
        min: [f64; 3],
        max: [f64; 3],
    }

    fn box_geom(cx: f32, cy: f32, cz: f32, hx: f32, hy: f32, hz: f32) -> BoxGeom {
        let faces: [([f32; 3], [[f32; 3]; 4]); 6] = [
            ([0.0, 0.0, 1.0], [[-1.0, -1.0, 1.0], [1.0, -1.0, 1.0], [1.0, 1.0, 1.0], [-1.0, 1.0, 1.0]]),
            ([0.0, 0.0, -1.0], [[1.0, -1.0, -1.0], [-1.0, -1.0, -1.0], [-1.0, 1.0, -1.0], [1.0, 1.0, -1.0]]),
            ([1.0, 0.0, 0.0], [[1.0, -1.0, 1.0], [1.0, -1.0, -1.0], [1.0, 1.0, -1.0], [1.0, 1.0, 1.0]]),
            ([-1.0, 0.0, 0.0], [[-1.0, -1.0, -1.0], [-1.0, -1.0, 1.0], [-1.0, 1.0, 1.0], [-1.0, 1.0, -1.0]]),
            ([0.0, 1.0, 0.0], [[-1.0, 1.0, 1.0], [1.0, 1.0, 1.0], [1.0, 1.0, -1.0], [-1.0, 1.0, -1.0]]),
            ([0.0, -1.0, 0.0], [[-1.0, -1.0, -1.0], [1.0, -1.0, -1.0], [1.0, -1.0, 1.0], [-1.0, -1.0, 1.0]]),
        ];
        let mut pos = Vec::new();
        let mut nor = Vec::new();
        let mut idx = Vec::new();
        let mut min = [f64::INFINITY; 3];
        let mut max = [f64::NEG_INFINITY; 3];
        for (n, verts) in faces {
            let base = (pos.len() / 3) as u16;
            for [vx, vy, vz] in verts {
                let x = cx + vx * hx;
                let y = cy + vy * hy;
                let z = cz + vz * hz;
                pos.extend_from_slice(&[x, y, z]);
                nor.extend_from_slice(&n);
                min[0] = min[0].min(x as f64);
                min[1] = min[1].min(y as f64);
                min[2] = min[2].min(z as f64);
                max[0] = max[0].max(x as f64);
                max[1] = max[1].max(y as f64);
                max[2] = max[2].max(z as f64);
            }
            idx.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
        }
        BoxGeom { pos, nor, idx, min, max }
    }

    struct BoxSpec<'a> {
        name: &'a str,
        pos: [f64; 3],
        half: [f32; 3],
        color: [f64; 4],
        metallic: Option<f64>,
        roughness: Option<f64>,
        extras: Option<Value>,
    }

    fn build_multi_box_glb(boxes: &[BoxSpec<'_>], scene_extras: Option<Value>) -> Vec<u8> {
        let mut bin = Vec::new();
        let mut buffer_views = Vec::new();
        let mut accessors = Vec::new();
        let mut materials = Vec::new();
        let mut meshes = Vec::new();
        let mut nodes = Vec::new();

        let mut push_buf = |raw: &[u8], target: u32| -> usize {
            let offset = bin.len();
            let view_idx = buffer_views.len();
            buffer_views.push(json!({
                "buffer": 0,
                "byteOffset": offset,
                "byteLength": raw.len(),
                "target": target
            }));
            bin.extend_from_slice(raw);
            let rem = bin.len() & 3;
            if rem != 0 {
                bin.resize(bin.len() + (4 - rem), 0);
            }
            view_idx
        };

        for spec in boxes {
            let g = box_geom(0.0, 0.0, 0.0, spec.half[0], spec.half[1], spec.half[2]);
            let pos_bytes: Vec<u8> = g.pos.iter().flat_map(|f| f.to_le_bytes()).collect();
            let nor_bytes: Vec<u8> = g.nor.iter().flat_map(|f| f.to_le_bytes()).collect();
            let idx_bytes: Vec<u8> = g.idx.iter().flat_map(|u| u.to_le_bytes()).collect();

            let pos_view = push_buf(&pos_bytes, 34962);
            let nor_view = push_buf(&nor_bytes, 34962);
            let idx_view = push_buf(&idx_bytes, 34963);

            let pos_acc = accessors.len();
            accessors.push(json!({
                "bufferView": pos_view,
                "componentType": 5126,
                "count": g.pos.len() / 3,
                "type": "VEC3",
                "min": g.min,
                "max": g.max
            }));
            let nor_acc = accessors.len();
            accessors.push(json!({
                "bufferView": nor_view,
                "componentType": 5126,
                "count": g.nor.len() / 3,
                "type": "VEC3"
            }));
            let idx_acc = accessors.len();
            accessors.push(json!({
                "bufferView": idx_view,
                "componentType": 5123,
                "count": g.idx.len(),
                "type": "SCALAR"
            }));
            let mat_idx = materials.len();
            materials.push(json!({
                "name": format!("{}_mat", spec.name),
                "pbrMetallicRoughness": {
                    "baseColorFactor": spec.color,
                    "metallicFactor": spec.metallic.unwrap_or(0.1),
                    "roughnessFactor": spec.roughness.unwrap_or(0.55)
                }
            }));
            let mesh_idx = meshes.len();
            meshes.push(json!({
                "name": spec.name,
                "primitives": [{
                    "attributes": { "POSITION": pos_acc, "NORMAL": nor_acc },
                    "indices": idx_acc,
                    "material": mat_idx
                }]
            }));
            let mut node = json!({
                "name": spec.name,
                "mesh": mesh_idx,
                "translation": spec.pos
            });
            if let Some(ex) = &spec.extras {
                node["extras"] = ex.clone();
            }
            nodes.push(node);
        }

        let root_indices: Vec<usize> = (0..nodes.len()).collect();
        let mut scene = json!({ "name": "Scene", "nodes": root_indices });
        if let Some(ex) = scene_extras {
            scene["extras"] = ex;
        }
        let gltf = json!({
            "asset": { "version": "2.0", "generator": "perch-synthetic-fixture" },
            "scene": 0,
            "scenes": [scene],
            "nodes": nodes,
            "meshes": meshes,
            "materials": materials,
            "accessors": accessors,
            "bufferViews": buffer_views,
            "buffers": [{ "byteLength": bin.len() }]
        });
        pack_glb(&gltf, Some(&bin), PackOpts::default())
    }

    fn make_cad_glb() -> Vec<u8> {
        build_multi_box_glb(
            &[
                BoxSpec {
                    name: "tub_front",
                    pos: [0.0, 0.0, 20.0],
                    half: [90.0, 75.0, 20.0],
                    color: [0.22, 0.48, 0.78, 1.0],
                    metallic: None,
                    roughness: None,
                    extras: Some(json!({ "perch": { "part": "tub_front", "label": "Front Tub", "group": "printed", "explode": [0, 0, 0] } })),
                },
                BoxSpec {
                    name: "deck_plate",
                    pos: [0.0, 0.0, 52.0],
                    half: [78.0, 65.0, 6.0],
                    color: [0.85, 0.68, 0.22, 1.0],
                    metallic: None,
                    roughness: None,
                    extras: Some(json!({ "perch": { "part": "deck_plate", "label": "Electronics Deck", "group": "printed", "explode": [0, 0, 75] } })),
                },
                BoxSpec {
                    name: "top_shell",
                    pos: [0.0, 0.0, 88.0],
                    half: [94.0, 78.0, 22.0],
                    color: [0.88, 0.89, 0.92, 1.0],
                    metallic: None,
                    roughness: None,
                    extras: Some(json!({ "perch": { "part": "top_shell", "label": "Top Shell <img src=x onerror=window.__xss=1>", "group": "printed", "explode": [0, 0, 170] } })),
                },
                BoxSpec {
                    name: "wheel_left",
                    pos: [0.0, 96.0, 30.0],
                    half: [32.0, 14.0, 32.0],
                    color: [0.16, 0.18, 0.21, 1.0],
                    metallic: None,
                    roughness: Some(0.85),
                    extras: Some(json!({ "perch": { "part": "wheel_left", "label": "Drive Wheel L", "group": "bought", "explode": [0, 95, 0] } })),
                },
                BoxSpec {
                    name: "wheel_right",
                    pos: [0.0, -96.0, 30.0],
                    half: [32.0, 14.0, 32.0],
                    color: [0.16, 0.18, 0.21, 1.0],
                    metallic: None,
                    roughness: Some(0.85),
                    extras: Some(json!({ "perch": { "part": "wheel_right", "label": "Drive Wheel R", "group": "bought", "explode": [0, -95, 0] } })),
                },
            ],
            Some(json!({
                "perch": {
                    "up": "Z",
                    "summary": "Synthetic CAD assembly (5 parts, mm, Z-up) <script>window.__xss=2</script>"
                }
            })),
        )
    }

    fn make_pcb_glb() -> Vec<u8> {
        build_multi_box_glb(
            &[
                BoxSpec { name: "PCB_Board", pos: [0.0, 0.0, 0.0], half: [0.045, 0.0008, 0.030], color: [0.06, 0.34, 0.14, 1.0], metallic: None, roughness: Some(0.45), extras: None },
                BoxSpec { name: "U1_MCU", pos: [-0.012, 0.0022, 0.004], half: [0.007, 0.0014, 0.007], color: [0.11, 0.12, 0.14, 1.0], metallic: None, roughness: Some(0.4), extras: None },
                BoxSpec { name: "J1_XT60", pos: [0.032, 0.0048, -0.012], half: [0.008, 0.004, 0.005], color: [0.92, 0.72, 0.12, 1.0], metallic: None, roughness: Some(0.5), extras: None },
                BoxSpec { name: "L1_Buck", pos: [0.012, 0.0038, 0.012], half: [0.006, 0.003, 0.006], color: [0.32, 0.34, 0.38, 1.0], metallic: Some(0.5), roughness: Some(0.4), extras: None },
                BoxSpec { name: "C1_Bottom", pos: [-0.020, -0.0020, -0.010], half: [0.004, 0.0012, 0.003], color: [0.78, 0.56, 0.26, 1.0], metallic: Some(0.7), roughness: Some(0.3), extras: None },
            ],
            None,
        )
    }

    fn unpack(b: &[u8]) -> (Value, Vec<u8>) {
        let end = 20 + read_u32_le(b, 12) as usize;
        let model: Value = serde_json::from_slice(&b[20..end]).expect("unpack json");
        let bin = b[end + 8..].to_vec();
        (model, bin)
    }

    fn mutate(base: &[u8], f: impl FnOnce(&mut Value, &mut Vec<u8>)) -> Vec<u8> {
        let (mut model, mut bin) = unpack(base);
        f(&mut model, &mut bin);
        pack_glb(&model, Some(&bin), PackOpts::default())
    }

    fn doc_with_small_bin(mut extra: Map<String, Value>) -> Vec<u8> {
        extra.insert("asset".to_string(), json!({ "version": "2.0" }));
        pack_glb(&Value::Object(extra), Some(&[0u8; 4]), PackOpts::default())
    }

    fn assert_refused(name: &str, bytes: &[u8], needle: &str) {
        let err = validate_glb_bytes(bytes)
            .expect_err(&format!("{name}: expected refusal containing {needle:?}"));
        let msg = err.to_string();
        assert!(
            msg.contains(needle),
            "{name}: expected error containing {needle:?}, got {msg:?}"
        );
    }

    #[test]
    fn valid_cad_z_up_and_pcb_y_up() {
        let cad = make_cad_glb();
        let validated_cad = validate_glb_bytes(&cad).expect("valid CAD GLB");
        assert_eq!(validated_cad.stats.nodes, 5);
        assert_eq!(validated_cad.stats.meshes, 5);
        assert_eq!(validated_cad.stats.primitives, 5);
        assert_eq!(validated_cad.stats.triangles, 60);
        assert!(validated_cad.z_up);
        assert!(validated_cad.scene.z_up);
        assert_eq!(
            validated_cad.summary.as_deref(),
            Some("Synthetic CAD assembly (5 parts, mm, Z-up) <script>window.__xss=2</script>")
        );
        // Check exact computed bounds on first box (half = [90, 75, 20])
        assert_eq!(validated_cad.accessors[0].min, vec![-90.0, -75.0, -20.0]);
        assert_eq!(validated_cad.accessors[0].max, vec![90.0, 75.0, 20.0]);
        // Check node perch metadata
        let deck = validated_cad.nodes[1].perch.as_ref().expect("deck perch meta");
        assert_eq!(deck.part.as_deref(), Some("deck_plate"));
        assert_eq!(deck.label.as_deref(), Some("Electronics Deck"));
        assert_eq!(deck.group.as_deref(), Some("printed"));
        assert_eq!(deck.explode, Some([0.0, 0.0, 75.0]));

        let pcb = make_pcb_glb();
        let validated_pcb = validate_glb_bytes(&pcb).expect("valid PCB GLB");
        assert_eq!(validated_pcb.stats.nodes, 5);
        assert_eq!(validated_pcb.stats.meshes, 5);
        assert_eq!(validated_pcb.stats.primitives, 5);
        assert_eq!(validated_pcb.stats.triangles, 60);
        assert!(!validated_pcb.z_up);
        assert!(!validated_pcb.scene.z_up);
        assert_eq!(validated_pcb.summary, None);
        // Exact bounds on PCB board (half = [0.045, 0.0008, 0.030])
        assert!((validated_pcb.accessors[0].min[0] - (-0.045)).abs() < 1e-6);
        assert!((validated_pcb.accessors[0].max[1] - 0.0008).abs() < 1e-6);
    }

    #[test]
    fn valid_exact_max_triangles_and_explicit_matching_stride() {
        let narrow = json!({
            "asset": { "version": "2.0" },
            "buffers": [{ "byteLength": 3072 }],
            "bufferViews": [
                { "buffer": 0, "byteLength": 36, "byteStride": 12 },
                { "buffer": 0, "byteOffset": 36, "byteLength": 3000 }
            ],
            "accessors": [
                { "bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3" },
                { "bufferView": 1, "componentType": 5121, "count": 3000, "type": "SCALAR" }
            ],
            "meshes": [{ "primitives": [{ "attributes": { "POSITION": 0 }, "indices": 1 }] }],
            "nodes": (0..1000).map(|_| json!({ "mesh": 0 })).collect::<Vec<_>>(),
            "scenes": [{ "nodes": (0..1000).collect::<Vec<_>>() }]
        });
        let bin = vec![0u8; 3072];
        let v = validate_glb_bytes(&pack_glb(&narrow, Some(&bin), PackOpts::default()))
            .expect("exact 1M triangles with matching stride should pass");
        assert_eq!(v.stats.triangles, GLB_MAX_TRIANGLES);
    }

    // All 47 refusal cases ported from test/glb-review.ts (plus additional security/profile invariants).
    #[test]
    fn refuse_01_truncated() {
        assert_refused("truncated.glb", b"glTF", "truncated");
    }

    #[test]
    fn refuse_02_html_disguised() {
        assert_refused(
            "html-disguised.glb",
            b"<html><script>alert(1)</script></html>",
            "Not a valid GLB",
        );
    }

    #[test]
    fn refuse_03_version_1() {
        let b = pack_glb(
            &json!({ "asset": { "version": "2.0" } }),
            None,
            PackOpts { version: Some(1), ..Default::default() },
        );
        assert_refused("v1.glb", &b, "glTF 2.0");
    }

    #[test]
    fn refuse_04_length_mismatch() {
        let b = pack_glb(
            &json!({ "asset": { "version": "2.0" } }),
            None,
            PackOpts { length_delta: 8, ..Default::default() },
        );
        assert_refused("len-mismatch.glb", &b, "does not match file size");
    }

    #[test]
    fn refuse_05_wrong_first_chunk() {
        let b = pack_glb(
            &json!({ "asset": { "version": "2.0" } }),
            None,
            PackOpts { json_type: Some(GLB_CHUNK_BIN), ..Default::default() },
        );
        assert_refused("wrong-first-chunk.glb", &b, "JSON chunk");
    }

    #[test]
    fn refuse_06_extra_chunk() {
        let b = pack_glb(
            &json!({ "asset": { "version": "2.0" } }),
            Some(&[0u8; 16]),
            PackOpts { extra_chunk: Some(vec![0u8; 12]), ..Default::default() },
        );
        assert_refused("extra-chunk.glb", &b, "does not match file size");
    }

    #[test]
    fn refuse_07_bad_bin_type() {
        let b = pack_glb(
            &json!({ "asset": { "version": "2.0" } }),
            Some(&[0u8; 16]),
            PackOpts { bin_type: Some(0x5858_5858), ..Default::default() },
        );
        assert_refused("bad-bin-type.glb", &b, "unsupported chunk");
    }

    #[test]
    fn refuse_08_bad_json() {
        let b = pack_glb_raw(b"{bad json}".to_vec(), Some(&[0u8; 4]), PackOpts::default());
        assert_refused("bad-json.glb", &b, "not valid JSON");
    }

    #[test]
    fn refuse_09_nul_json() {
        let b = pack_glb_raw(
            b"{\"asset\":{\"version\":\"2.0\"}}\0".to_vec(),
            Some(&[0u8; 4]),
            PackOpts::default(),
        );
        assert_refused("nul-json.glb", &b, "NUL");
    }

    #[test]
    fn refuse_10_ext_buffer_http() {
        let mut m = Map::new();
        m.insert("buffers".into(), json!([{ "uri": "https://invalid.example/a.bin" }]));
        assert_refused("ext-buffer-http.glb", &doc_with_small_bin(m), "external URIs");
    }

    #[test]
    fn refuse_11_ext_buffer_data() {
        let mut m = Map::new();
        m.insert("buffers".into(), json!([{ "uri": "data:application/octet-stream;base64,AAAA" }]));
        assert_refused("ext-buffer-data.glb", &doc_with_small_bin(m), "external URIs");
    }

    #[test]
    fn refuse_12_ext_buffer_rel() {
        let mut m = Map::new();
        m.insert("buffers".into(), json!([{ "uri": "../else.bin" }]));
        assert_refused("ext-buffer-rel.glb", &doc_with_small_bin(m), "external URIs");
    }

    #[test]
    fn refuse_13_ext_image_http() {
        let mut m = Map::new();
        m.insert("images".into(), json!([{ "uri": "https://invalid.example/pixel.png" }]));
        assert_refused("ext-image-http.glb", &doc_with_small_bin(m), "external URIs");
    }

    #[test]
    fn refuse_14_extension_required() {
        let mut m = Map::new();
        m.insert("extensionsRequired".into(), json!(["KHR_draco_mesh_compression"]));
        assert_refused("extension-required.glb", &doc_with_small_bin(m), "extensions are not supported");
    }

    #[test]
    fn refuse_15_extension_used() {
        let mut m = Map::new();
        m.insert("extensionsUsed".into(), json!(["EXT_mesh_gpu_instancing"]));
        assert_refused("extension-used.glb", &doc_with_small_bin(m), "extensions are not supported");
    }

    #[test]
    fn refuse_16_undeclared_extension() {
        let cad = make_cad_glb();
        let b = mutate(&cad, |m, _| {
            m["nodes"][0]["extensions"] = json!({ "EXT_mesh_gpu_instancing": {} });
        });
        assert_refused("undeclared-extension.glb", &b, "extensions are not supported");
    }

    #[test]
    fn refuse_17_nested_extension_case_insensitive() {
        let cad = make_cad_glb();
        let b = mutate(&cad, |m, _| {
            m["nodes"][0]["extras"] = json!({ "hidden": [{ "exteNSions": { "UNKNOWN": {} } }] });
        });
        assert_refused("nested-extension.glb", &b, "extensions are not supported");
    }

    #[test]
    fn refuse_18_animation() {
        let cad = make_cad_glb();
        let b = mutate(&cad, |m, _| {
            m["animations"] = json!([{ "name": "explode" }]);
        });
        assert_refused("animation.glb", &b, "unsupported document field");
    }

    #[test]
    fn refuse_19_skin() {
        let cad = make_cad_glb();
        let b = mutate(&cad, |m, _| {
            m["nodes"][0]["skin"] = json!(0);
        });
        assert_refused("skin.glb", &b, "unsupported node field");
    }

    #[test]
    fn refuse_20_morph() {
        let cad = make_cad_glb();
        let b = mutate(&cad, |m, _| {
            m["meshes"][0]["primitives"][0]["targets"] = json!([]);
        });
        assert_refused("morph.glb", &b, "unsupported primitive field");
    }

    #[test]
    fn refuse_21_sparse() {
        let cad = make_cad_glb();
        let b = mutate(&cad, |m, _| {
            m["accessors"][0]["sparse"] = json!({ "count": 1 });
        });
        assert_refused("sparse.glb", &b, "unsupported accessor field");
    }

    #[test]
    fn refuse_22_missing_base_view() {
        let cad = make_cad_glb();
        let b = mutate(&cad, |m, _| {
            m["accessors"][0].as_object_mut().unwrap().remove("bufferView");
            m["accessors"][0]["count"] = json!(1_u64 << 30);
        });
        assert_refused("missing-base-view.glb", &b, "invalid accessor bufferView");
    }

    #[test]
    fn refuse_23_accessor_ref() {
        let cad = make_cad_glb();
        let b = mutate(&cad, |m, _| {
            m["meshes"][0]["primitives"][0]["attributes"]["NORMAL"] = json!(44);
        });
        assert_refused("accessor-ref.glb", &b, "invalid NORMAL accessor");
    }

    #[test]
    fn refuse_24_accessor_range() {
        let cad = make_cad_glb();
        let b = mutate(&cad, |m, _| {
            let c = m["accessors"][0]["count"].as_u64().unwrap();
            m["accessors"][0]["count"] = json!(c + 1);
        });
        assert_refused("accessor-range.glb", &b, "layout exceeds bufferView");
    }

    #[test]
    fn refuse_25_accessor_offset() {
        let cad = make_cad_glb();
        let b = mutate(&cad, |m, _| {
            m["accessors"][0]["byteOffset"] = json!(1);
        });
        assert_refused("accessor-offset.glb", &b, "not packed and aligned");
    }

    #[test]
    fn refuse_26_accessor_stride() {
        let cad = make_cad_glb();
        let b = mutate(&cad, |m, _| {
            m["bufferViews"][0]["byteStride"] = json!(16);
        });
        assert_refused("accessor-stride.glb", &b, "not packed and aligned");
    }

    #[test]
    fn refuse_27_index_range() {
        let cad = make_cad_glb();
        let b = mutate(&cad, |m, bin| {
            let off = m["bufferViews"][2]["byteOffset"].as_u64().unwrap() as usize;
            bin[off..off + 2].copy_from_slice(&24u16.to_le_bytes());
        });
        assert_refused("index-range.glb", &b, "index exceeds POSITION count");
    }

    #[test]
    fn refuse_28_nonfinite() {
        let cad = make_cad_glb();
        let b = mutate(&cad, |_, bin| {
            bin[0..4].copy_from_slice(&f32::INFINITY.to_le_bytes());
        });
        assert_refused("nonfinite.glb", &b, "non-finite");
    }

    #[test]
    fn refuse_29_bv_oob() {
        let cad = make_cad_glb();
        let b = mutate(&cad, |m, _| {
            let bl = m["buffers"][0]["byteLength"].as_u64().unwrap();
            m["bufferViews"][0]["byteLength"] = json!(bl + 1);
        });
        assert_refused("bv-oob.glb", &b, "bufferView length");
    }

    #[test]
    fn refuse_30_repeated_scene() {
        let cad = make_cad_glb();
        let b = mutate(&cad, |m, _| {
            let s0 = m["scenes"][0].clone();
            m["scenes"].as_array_mut().unwrap().push(s0);
        });
        assert_refused("repeated-scene.glb", &b, "scenes or exceeds limit");
    }

    #[test]
    fn refuse_31_repeated_root() {
        let cad = make_cad_glb();
        let b = mutate(&cad, |m, _| {
            m["scenes"][0]["nodes"].as_array_mut().unwrap().push(json!(0));
        });
        assert_refused("repeated-root.glb", &b, "repeated root");
    }

    #[test]
    fn refuse_32_node_cycle() {
        let cad = make_cad_glb();
        let b = mutate(&cad, |m, _| {
            m["nodes"][1]["children"] = json!([1]);
        });
        assert_refused("node-cycle.glb", &b, "cycle");
    }

    #[test]
    fn refuse_33_multiple_parents() {
        let cad = make_cad_glb();
        let b = mutate(&cad, |m, _| {
            m["nodes"][0]["children"] = json!([1]);
        });
        assert_refused("multiple-parents.glb", &b, "multiple parents");
    }

    #[test]
    fn refuse_34_depth() {
        let cad = make_cad_glb();
        let b = mutate(&cad, |m, _| {
            m["scenes"][0]["nodes"] = json!([0]);
            m["nodes"] = Value::Array(
                (0..26)
                    .map(|i| if i < 25 { json!({ "children": [i + 1] }) } else { json!({ "mesh": 0 }) })
                    .collect(),
            );
        });
        assert_refused("depth.glb", &b, "graph exceeds depth");
    }

    #[test]
    fn refuse_35_render_weight() {
        let cad = make_cad_glb();
        let b = mutate(&cad, |m, _| {
            let p0 = m["meshes"][0]["primitives"][0].clone();
            m["meshes"][0]["primitives"].as_array_mut().unwrap().push(p0);
            m["nodes"] = Value::Array((0..513).map(|_| json!({ "mesh": 0 })).collect());
            m["scenes"][0]["nodes"] = json!((0..513).collect::<Vec<_>>());
        });
        assert_refused("render-weight.glb", &b, "rendered instances exceed");
    }

    #[test]
    fn refuse_36_render_triangles() {
        let cad = make_cad_glb();
        let b = mutate(&cad, |m, _| {
            let p0 = m["meshes"][0]["primitives"][0].clone();
            m["meshes"] = json!([{ "primitives": (0..100).map(|_| p0.clone()).collect::<Vec<_>>() }]);
            m["nodes"] = Value::Array((0..11).map(|_| json!({ "mesh": 0 })).collect());
            m["scenes"][0]["nodes"] = json!((0..11).collect::<Vec<_>>());
        });
        assert_refused("render-triangles.glb", &b, "rendered instances exceed");
    }

    #[test]
    fn refuse_37_png_large_dimensions() {
        let mut m = Map::new();
        m.insert(
            "images".into(),
            json!([{ "mimeType": "image/png", "bufferView": 0, "extras": { "width": 100000, "height": 100000 } }]),
        );
        assert_refused(
            "png-large-dimensions.glb",
            &doc_with_small_bin(m),
            "unsupported document field (images)",
        );
    }

    #[test]
    fn refuse_38_webp_compressed_image() {
        let mut m = Map::new();
        m.insert("images".into(), json!([{ "mimeType": "image/webp", "bufferView": 0 }]));
        assert_refused(
            "webp-compressed-image.glb",
            &doc_with_small_bin(m),
            "unsupported document field (images)",
        );
    }

    #[test]
    fn refuse_39_pbr_texture_ref() {
        let cad = make_cad_glb();
        let b = mutate(&cad, |m, _| {
            m["materials"][0]["pbrMetallicRoughness"]["baseColorTexture"] = json!({ "index": 0 });
        });
        assert_refused("pbr-texture-ref.glb", &b, "unsupported material PBR field");
    }

    #[test]
    fn refuse_40_weighted_triangles() {
        let narrow = json!({
            "asset": { "version": "2.0" },
            "buffers": [{ "byteLength": 3072 }],
            "bufferViews": [
                { "buffer": 0, "byteLength": 36 },
                { "buffer": 0, "byteOffset": 36, "byteLength": 3000 }
            ],
            "accessors": [
                { "bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3" },
                { "bufferView": 1, "componentType": 5121, "count": 3000, "type": "SCALAR" }
            ],
            "meshes": [{ "primitives": [{ "attributes": { "POSITION": 0 }, "indices": 1 }] }],
            "nodes": (0..1001).map(|_| json!({ "mesh": 0 })).collect::<Vec<_>>(),
            "scenes": [{ "nodes": (0..1001).collect::<Vec<_>>() }]
        });
        let bin = vec![0u8; 3072];
        assert_refused(
            "weighted-triangles.glb",
            &pack_glb(&narrow, Some(&bin), PackOpts::default()),
            "rendered instances exceed",
        );
    }

    #[test]
    fn refuse_41_view_aliases() {
        let size = 8 * 1024;
        let gltf = json!({
            "asset": { "version": "2.0" },
            "buffers": [{ "byteLength": size }],
            "bufferViews": (0..3073).map(|_| json!({ "buffer": 0, "byteLength": size })).collect::<Vec<_>>(),
            "accessors": (0..1024).map(|_| json!({ "bufferView": 0, "componentType": 5121, "count": size, "type": "SCALAR" })).collect::<Vec<_>>()
        });
        assert_refused(
            "view-aliases.glb",
            &pack_glb(&gltf, Some(&vec![0u8; size]), PackOpts::default()),
            "aggregate bufferView bytes",
        );
    }

    #[test]
    fn refuse_42_accessor_aliases() {
        let size = 4096;
        let gltf = json!({
            "asset": { "version": "2.0" },
            "buffers": [{ "byteLength": size }],
            "bufferViews": [{ "buffer": 0, "byteLength": size }],
            "accessors": (0..1024).map(|_| json!({ "bufferView": 0, "componentType": 5121, "count": size, "type": "SCALAR" })).collect::<Vec<_>>()
        });
        assert_refused(
            "accessor-aliases.glb",
            &pack_glb(&gltf, Some(&vec![0u8; size]), PackOpts::default()),
            "aggregate accessor work",
        );
    }

    #[test]
    fn refuse_43_png_small() {
        // 1x1 PNG bytes
        let tiny_png: [u8; 67] = [
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9c, 0x63, 0x64, 0xf8, 0xcf, 0x50, 0x0f, 0x00, 0x03, 0x86, 0x01, 0x80, 0x5a, 0x34,
            0x7d, 0x6b, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae,
        ];
        let gltf = json!({
            "asset": { "version": "2.0" },
            "images": [{ "mimeType": "image/png", "bufferView": 0 }]
        });
        assert_refused(
            "png-small.glb",
            &pack_glb(&gltf, Some(&tiny_png), PackOpts::default()),
            "unsupported document field (images)",
        );
    }

    #[test]
    fn refuse_44_deep_json() {
        let mut nested = json!({ "ok": 1 });
        for _ in 0..40 {
            nested = json!({ "a": nested });
        }
        let mut m = Map::new();
        m.insert("extras".into(), nested);
        assert_refused("deep-json.glb", &doc_with_small_bin(m), "depth limit");
    }

    #[test]
    fn refuse_45_oversized_24mib_prefix() {
        let cad = make_cad_glb();
        let err = parse_glb_prefix(&cad[..20], GLB_MAX_BYTES + 4)
            .expect_err("oversized file should be refused");
        assert!(err.to_string().contains("24 MiB"), "got: {err}");
    }

    #[test]
    fn refuse_46_huge_json_chunk() {
        let mut huge_json = vec![0x20u8; GLB_MAX_JSON_BYTES + 16];
        let header = br#"{"asset":{"version":"2.0"}}"#;
        huge_json[..header.len()].copy_from_slice(header);
        let b = pack_glb_raw(huge_json, None, PackOpts::default());
        assert_refused("huge-json.glb", &b, "JSON metadata exceeds");
    }

    #[test]
    fn refuse_47_prototype_pollution_keys() {
        for bad_key in ["__proto__", "constructor", "prototype"] {
            let raw = format!(r#"{{"asset":{{"version":"2.0"}},"extras":{{"{bad_key}":{{}}}}}}"#);
            let b = pack_glb_raw(raw.into_bytes(), Some(&[0u8; 4]), PackOpts::default());
            assert_refused(bad_key, &b, "unsupported object key");
        }
    }

    #[test]
    fn refuse_extra_invariants() {
        let cad = make_cad_glb();

        // Non-unit quaternion
        let bad_quat = mutate(&cad, |m, _| {
            m["nodes"][0]["rotation"] = json!([0.5, 0.5, 0.5, 0.501]);
        });
        assert_refused("non-unit-quat", &bad_quat, "unit length");

        // Sheared matrix
        let sheared = mutate(&cad, |m, _| {
            m["nodes"][0].as_object_mut().unwrap().remove("translation");
            m["nodes"][0]["matrix"] = json!([
                1.0, 0.0, 0.0, 0.0,
                0.5, 1.0, 0.0, 0.0,
                0.0, 0.0, 1.0, 0.0,
                0.0, 0.0, 0.0, 1.0
            ]);
        });
        assert_refused("sheared-matrix", &sheared, "sheared node matrix");

        // Mixed matrix + TRS
        let mixed = mutate(&cad, |m, _| {
            m["nodes"][0]["matrix"] = json!([
                1.0, 0.0, 0.0, 0.0,
                0.0, 1.0, 0.0, 0.0,
                0.0, 0.0, 1.0, 0.0,
                0.0, 0.0, 0.0, 1.0
            ]);
        });
        assert_refused("mixed-trs-matrix", &mixed, "invalid affine node matrix or mixed TRS");

        // Non-TRIANGLES mode (LINES = 1)
        let lines = mutate(&cad, |m, _| {
            m["meshes"][0]["primitives"][0]["mode"] = json!(1);
        });
        assert_refused("non-triangles-mode", &lines, "only TRIANGLES");

        // Out-of-range coordinate (> 1e6)
        let huge_coord = mutate(&cad, |_, bin| {
            bin[0..4].copy_from_slice(&1_500_000.0f32.to_le_bytes());
        });
        assert_refused("out-of-range-coord", &huge_coord, "out-of-range geometry value");

        // Unreached node
        let unreached = mutate(&cad, |m, _| {
            m["scenes"][0]["nodes"].as_array_mut().unwrap().pop();
        });
        assert_refused("unreached-node", &unreached, "reach every node");

        // Invalid UTF-8 in JSON chunk
        let bad_utf8 = pack_glb_raw(vec![b'{', 0xff, 0xfe, b'}'], Some(&[0u8; 4]), PackOpts::default());
        assert_refused("bad-utf8", &bad_utf8, "not valid JSON or UTF-8");

        // Token limit (> 160_000 separators)
        let mut many_tokens = Vec::with_capacity(400_000);
        many_tokens.extend_from_slice(br#"{"asset":{"version":"2.0"},"extras":["#);
        for i in 0..160_005 {
            if i > 0 {
                many_tokens.push(b',');
            }
            many_tokens.push(b'0');
        }
        many_tokens.extend_from_slice(br#"]}"#);
        let tok_glb = pack_glb_raw(many_tokens, Some(&[0u8; 4]), PackOpts::default());
        assert_refused("json-tokens", &tok_glb, "token limit");

        // Double-sided BLEND counts as 2 draw passes
        let ds_blend = mutate(&cad, |m, _| {
            m["materials"][0]["alphaMode"] = json!("BLEND");
            m["materials"][0]["doubleSided"] = json!(true);
        });
        let v = validate_glb_bytes(&ds_blend).expect("double-sided BLEND should pass");
        assert_eq!(v.stats.primitives, 6); // 4*1 + 1*2
        assert_eq!(v.stats.triangles, 72); // 4*12 + 1*24
    }

    // perch-core used its own copy of this validator until the slim-down (Nov 2026); it differed
    // on these inputs. This one is the reference (as in the TS original): pin it.
    #[test]
    fn json_numbers_like_js() {
        let cad = make_cad_glb();
        let floats = mutate(&cad, |m, _| {
            m["bufferViews"][0]["buffer"] = json!(0.0);
            m["bufferViews"][0]["target"] = json!(34962.0);
            m["meshes"][0]["primitives"][0]["mode"] = json!(4.0);
            m["scene"] = json!(0.0);
        });
        validate_glb_bytes(&floats).expect("integral floats are integers");
        let huge = mutate(&cad, |m, _| m["accessors"][0]["count"] = json!(9_007_199_254_740_993u64));
        assert_refused("above-2^53", &huge, "invalid accessor count");
        let alpha = mutate(&cad, |m, _| m["materials"][0]["alphaMode"] = json!(0));
        assert_refused("alpha-number", &alpha, "invalid material alpha mode");
        let near = mutate(&cad, |m, _| m["nodes"][0]["rotation"] = json!([0, 0, 0, 0.99995]));
        validate_glb_bytes(&near).expect("rotation norm within 1e-4");
        let off = mutate(&cad, |m, _| m["nodes"][0]["rotation"] = json!([0, 0, 0, 0.9998]));
        assert_refused("rotation-norm", &off, "unit length");
    }
}
