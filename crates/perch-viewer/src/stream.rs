//! Bounded streaming GLB response reader matching `web/src/glb-stream.ts`.
//!
//! Trusts neither `Content-Length` nor the response body:
//! validates the 20-byte GLB prefix before allocating the output buffer,
//! caps total size at 24 MiB, cancels the stream reader on overflow/error,
//! and rejects early EOF or mismatched `Content-Length`.

use perch_glb::{GLB_MAX_BYTES, parse_glb_prefix};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{ReadableStreamDefaultReader, Response};

/// Pure-Rust incremental GLB stream accumulator so framing invariants are testable independently.
pub struct GlbStreamAccumulator {
    expected_size: Option<usize>,
    prefix: [u8; 20],
    file: Option<Vec<u8>>,
    target_size: Option<usize>,
    received: usize,
}

impl GlbStreamAccumulator {
    pub fn new(expected_size: Option<usize>) -> Result<Self, String> {
        if let Some(sz) = expected_size
            && !(20..=GLB_MAX_BYTES).contains(&sz)
        {
            return Err("Invalid 3D model size.".into());
        }
        Ok(Self {
            expected_size,
            prefix: [0u8; 20],
            file: None,
            target_size: None,
            received: 0,
        })
    }

    pub fn validate_content_length(&mut self, header: Option<&str>) -> Result<(), String> {
        let Some(raw) = header else {
            return Ok(());
        };
        let parsed = raw
            .trim()
            .parse::<usize>()
            .map_err(|_| "3D model size changed.".to_string())?;
        if let Some(expected) = self.expected_size {
            if parsed != expected {
                return Err("3D model size changed.".into());
            }
        } else {
            if !(20..=GLB_MAX_BYTES).contains(&parsed) {
                return Err("Invalid 3D model size.".into());
            }
            self.expected_size = Some(parsed);
        }
        Ok(())
    }

    pub fn push(&mut self, chunk: &[u8]) -> Result<(), String> {
        if chunk.is_empty() {
            return Ok(());
        }
        if let Some(buf) = self.file.as_mut() {
            let target = self.target_size.unwrap_or(0);
            if chunk.len() > target.saturating_sub(self.received) {
                return Err("3D model response exceeds its size.".into());
            }
            buf.extend_from_slice(chunk);
            self.received += chunk.len();
            return Ok(());
        }

        if let Some(expected) = self.expected_size
            && chunk.len() > expected.saturating_sub(self.received)
        {
            return Err("3D model response exceeds its size.".into());
        }

        let need = 20 - self.received;
        let take = need.min(chunk.len());
        self.prefix[self.received..self.received + take].copy_from_slice(&chunk[..take]);

        if self.received + chunk.len() >= 20 {
            let declared_total = u32::from_le_bytes([
                self.prefix[8],
                self.prefix[9],
                self.prefix[10],
                self.prefix[11],
            ]) as usize;
            let target = self.expected_size.unwrap_or(declared_total);
            // Validate 20-byte GLB header & JSON chunk length BEFORE allocating full buffer.
            parse_glb_prefix(&self.prefix, target).map_err(|e| e.to_string())?;
            if chunk.len() > target.saturating_sub(self.received) {
                return Err("3D model response exceeds its size.".into());
            }
            let mut buf = Vec::with_capacity(target);
            buf.extend_from_slice(&self.prefix);
            buf.extend_from_slice(&chunk[take..]);
            self.received += chunk.len();
            self.target_size = Some(target);
            self.file = Some(buf);
        } else {
            self.received += chunk.len();
        }
        Ok(())
    }

    pub fn finish(self) -> Result<Vec<u8>, String> {
        match (self.file, self.target_size) {
            (Some(buf), Some(target)) if self.received == target && buf.len() == target => Ok(buf),
            _ => Err("3D model response was truncated.".into()),
        }
    }
}

struct ReaderGuard {
    reader: ReadableStreamDefaultReader,
    complete: bool,
}

impl Drop for ReaderGuard {
    fn drop(&mut self) {
        if !self.complete {
            let cancel_promise = self.reader.cancel();
            spawn_local(async move {
                let _ = JsFuture::from(cancel_promise).await;
            });
        }
        self.reader.release_lock();
    }
}

/// Stream and bound-check a GLB `Response`, canceling the stream reader on any error or overflow.
pub async fn read_glb_response(
    res: Response,
    expected_size: Option<usize>,
) -> Result<Vec<u8>, String> {
    let body = res
        .body()
        .ok_or_else(|| "No 3D model data received.".to_string())?;
    let reader: ReadableStreamDefaultReader = body
        .get_reader()
        .dyn_into()
        .map_err(|_| "No 3D model data received.".to_string())?;
    let mut guard = ReaderGuard {
        reader,
        complete: false,
    };

    if !res.ok() {
        return Err("Could not load this 3D model. Close and reopen it to try again.".into());
    }

    let mut acc = GlbStreamAccumulator::new(expected_size)?;
    let content_length = res
        .headers()
        .get("content-length")
        .map_err(|_| "Could not read response headers.".to_string())?;
    acc.validate_content_length(content_length.as_deref())?;

    loop {
        let next = JsFuture::from(guard.reader.read())
            .await
            .map_err(js_err_to_string)?;
        let done = js_sys::Reflect::get(&next, &JsValue::from_str("done"))
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        if done {
            break;
        }
        let val = js_sys::Reflect::get(&next, &JsValue::from_str("value"))
            .map_err(|_| "3D model stream chunk missing value.".to_string())?;
        let arr = js_sys::Uint8Array::new(&val);
        let chunk = arr.to_vec();
        acc.push(&chunk)?;
    }

    let file = acc.finish()?;
    guard.complete = true;
    Ok(file)
}

pub fn js_err_to_string(err: JsValue) -> String {
    if let Some(s) = err.as_string() {
        return s;
    }
    if let Ok(msg) = js_sys::Reflect::get(&err, &JsValue::from_str("message"))
        && let Some(s) = msg.as_string()
    {
        return s;
    }
    "Could not load this 3D model.".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use perch_glb::{GLB_CHUNK_JSON, GLB_MAGIC};

    fn framed_24() -> Vec<u8> {
        let mut out = vec![0u8; 24];
        for (i, w) in [GLB_MAGIC, 2, 24, 4, GLB_CHUNK_JSON].into_iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        out
    }

    #[test]
    fn exact_chunked_response_fragmented_prefix_no_content_length() {
        let framed = framed_24();
        let mut acc = GlbStreamAccumulator::new(Some(24)).unwrap();
        acc.validate_content_length(None).unwrap();
        acc.push(&framed[0..2]).unwrap();
        acc.push(&framed[2..5]).unwrap();
        acc.push(&framed[5..22]).unwrap();
        acc.push(&framed[22..]).unwrap();
        assert_eq!(acc.finish().unwrap(), framed);
    }

    #[test]
    fn exact_chunked_response_without_expected_size() {
        let framed = framed_24();
        let mut acc = GlbStreamAccumulator::new(None).unwrap();
        acc.validate_content_length(None).unwrap();
        acc.push(&framed[0..7]).unwrap();
        acc.push(&framed[7..24]).unwrap();
        assert_eq!(acc.finish().unwrap(), framed);
    }

    #[test]
    fn body_overflow_rejected() {
        let framed = framed_24();
        let mut acc = GlbStreamAccumulator::new(Some(24)).unwrap();
        acc.push(&framed).unwrap();
        let err = acc.push(&[0u8; 1]).unwrap_err();
        assert!(err.contains("response exceeds"), "got: {err}");
    }

    #[test]
    fn reject_early_eof_mismatched_content_length_and_out_of_budget() {
        let framed = framed_24();
        let mut acc = GlbStreamAccumulator::new(Some(24)).unwrap();
        acc.push(&framed[..23]).unwrap();
        assert!(acc.finish().unwrap_err().contains("truncated"));

        let mut acc2 = GlbStreamAccumulator::new(Some(24)).unwrap();
        assert!(acc2
            .validate_content_length(Some("100"))
            .unwrap_err()
            .contains("size changed"));

        assert!(GlbStreamAccumulator::new(Some(GLB_MAX_BYTES + 1))
            .err()
            .unwrap()
            .contains("Invalid 3D model size"));
    }
}
