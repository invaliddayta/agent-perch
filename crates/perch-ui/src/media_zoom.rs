//! Pure zoom, pan, swipe, gallery, and video-timestamp math for the full-screen media viewer.
//! Unit-tested natively with `cargo test --lib`.

use crate::types::Review;

pub const MIN_SCALE: f64 = 1.0;
pub const DEFAULT_MAX_SCALE: f64 = 6.0;
pub const MAX_SCALE_CAP: f64 = 16.0;
pub const DOUBLE_TAP_SCALE: f64 = 2.5;
const ZOOM_EPS: f64 = 1.01;
const SNAP_EPS: f64 = 1.005;

#[inline]
fn clamp_f64(x: f64, lo: f64, hi: f64) -> f64 {
    x.max(lo).min(hi)
}

/// Fit an image of intrinsic size `(nat_w, nat_h)` into `(avail_w, avail_h)` CSS px (`contain`),
/// allowing upscaling on high-DPR screens so the image fills the stage cleanly.
/// Returns `(base_w, base_h, native_at_fit, max_scale)` where `native_at_fit` is the displayed
/// device-pixel ratio at `scale = 1.0` (`base_w * dpr / nat_w`, e.g. `1.74` -> `174%`, `0.47` -> `47%`).
pub fn fit_image_box(
    nat_w: f64,
    nat_h: f64,
    avail_w: f64,
    avail_h: f64,
    dpr: f64,
) -> (f64, f64, f64, f64) {
    let nw = nat_w.max(1.0);
    let nh = nat_h.max(1.0);
    let aw = avail_w.max(1.0);
    let ah = avail_h.max(1.0);
    let dpr = if dpr.is_finite() && dpr >= 1.0 { dpr } else { 1.0 };
    let fit_css_per_nat = (aw / nw).min(ah / nh);
    let base_w = nw * fit_css_per_nat;
    let base_h = nh * fit_css_per_nat;
    let native_at_fit = (fit_css_per_nat * dpr).max(0.001);
    let native_rel = (1.0 / native_at_fit).max(1.0);
    let max_scale = DEFAULT_MAX_SCALE.max(native_rel * 2.0).min(MAX_SCALE_CAP);
    (base_w, base_h, native_at_fit, max_scale)
}

/// Target relative scale for double-tap / double-click:
/// toggles fit ↔ 100% native device pixels when fit shrank the image meaningfully (`native_at_fit <= 0.74`),
/// otherwise toggles fit ↔ `DOUBLE_TAP_SCALE` (2.5×) so double-tap still zooms in.
pub fn double_tap_target(native_at_fit: f64, max_scale: f64) -> f64 {
    let native_rel = 1.0 / native_at_fit.max(0.001);
    let target = if native_rel >= 1.35 {
        native_rel
    } else {
        DOUBLE_TAP_SCALE
    };
    clamp_f64(target, MIN_SCALE, max_scale.max(MIN_SCALE))
}

/// Convert a DOM `WheelEvent` delta into CSS pixels according to `deltaMode`.
pub fn wheel_pixels(delta: f64, delta_mode: u32) -> f64 {
    if !delta.is_finite() {
        return 0.0;
    }
    match delta_mode {
        1 => delta * 32.0,
        2 => delta * 320.0,
        _ => delta,
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ZoomState {
    pub scale: f64,
    pub tx: f64,
    pub ty: f64,
    pub max_scale: f64,
}

impl Default for ZoomState {
    fn default() -> Self {
        Self::new()
    }
}

impl ZoomState {
    pub const fn new() -> Self {
        Self {
            scale: MIN_SCALE,
            tx: 0.0,
            ty: 0.0,
            max_scale: DEFAULT_MAX_SCALE,
        }
    }

    pub fn is_zoomed(&self) -> bool {
        self.scale > ZOOM_EPS
    }

    pub fn reset(&mut self) {
        self.scale = MIN_SCALE;
        self.tx = 0.0;
        self.ty = 0.0;
    }

    pub fn clamp(&mut self, stage_w: f64, stage_h: f64, base_w: f64, base_h: f64) {
        if !self.scale.is_finite() {
            self.reset();
            return;
        }
        let hi = self.max_scale.max(MIN_SCALE);
        self.scale = clamp_f64(self.scale, MIN_SCALE, hi);
        if self.scale <= SNAP_EPS {
            self.reset();
            return;
        }
        let sw = stage_w.max(1.0);
        let sh = stage_h.max(1.0);
        let bw = if base_w > 1.0 { base_w } else { sw };
        let bh = if base_h > 1.0 { base_h } else { sh };
        let max_x = ((bw * self.scale - sw) * 0.5).max(0.0);
        let max_y = ((bh * self.scale - sh) * 0.5).max(0.0);
        if !self.tx.is_finite() {
            self.tx = 0.0;
        }
        if !self.ty.is_finite() {
            self.ty = 0.0;
        }
        self.tx = clamp_f64(self.tx, -max_x, max_x);
        self.ty = clamp_f64(self.ty, -max_y, max_y);
    }

    /// Scale to `new_scale`, keeping the image point under `(old_fx, old_fy)` aligned with
    /// `(new_fx, new_fy)` (both in CSS px relative to the stage center).
    #[allow(clippy::too_many_arguments)]
    pub fn zoom_around(
        &mut self,
        new_scale: f64,
        old_fx: f64,
        old_fy: f64,
        new_fx: f64,
        new_fy: f64,
        stage_w: f64,
        stage_h: f64,
        base_w: f64,
        base_h: f64,
    ) {
        let old_s = self.scale.max(MIN_SCALE);
        let hi = self.max_scale.max(MIN_SCALE);
        let target_s = clamp_f64(new_scale, MIN_SCALE, hi);
        let ratio = target_s / old_s;
        self.tx = new_fx - (old_fx - self.tx) * ratio;
        self.ty = new_fy - (old_fy - self.ty) * ratio;
        self.scale = target_s;
        self.clamp(stage_w, stage_h, base_w, base_h);
    }

    pub fn pan_by(
        &mut self,
        dx: f64,
        dy: f64,
        stage_w: f64,
        stage_h: f64,
        base_w: f64,
        base_h: f64,
    ) {
        self.tx += dx;
        self.ty += dy;
        self.clamp(stage_w, stage_h, base_w, base_h);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn toggle_double_tap(
        &mut self,
        target_scale: f64,
        fx: f64,
        fy: f64,
        stage_w: f64,
        stage_h: f64,
        base_w: f64,
        base_h: f64,
    ) {
        if self.is_zoomed() {
            self.reset();
        } else {
            self.zoom_around(
                target_scale,
                fx,
                fy,
                fx,
                fy,
                stage_w,
                stage_h,
                base_w,
                base_h,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn wheel_zoom(
        &mut self,
        delta_y: f64,
        delta_mode: u32,
        fx: f64,
        fy: f64,
        stage_w: f64,
        stage_h: f64,
        base_w: f64,
        base_h: f64,
    ) {
        let dy = wheel_pixels(delta_y, delta_mode);
        // Smooth approximation of exp(-dy * 0.0025) without pulling libm into wasm.
        let step = clamp_f64(-dy * 0.0025, -0.69, 0.69);
        let factor = clamp_f64(1.0 + step + 0.5 * step * step, 0.5, 2.0);
        self.zoom_around(
            self.scale * factor,
            fx,
            fy,
            fx,
            fy,
            stage_w,
            stage_h,
            base_w,
            base_h,
        );
    }

    /// Pan a zoomed image via wheel/trackpad scroll (`delta_x`, `delta_y` follow browser scroll
    /// sign: positive `delta_y` scrolls down to reveal lower content, decreasing `ty`).
    #[allow(clippy::too_many_arguments)]
    pub fn wheel_pan(
        &mut self,
        delta_x: f64,
        delta_y: f64,
        delta_mode: u32,
        shift_key: bool,
        stage_w: f64,
        stage_h: f64,
        base_w: f64,
        base_h: f64,
    ) -> bool {
        if !self.is_zoomed() {
            return false;
        }
        let mut dx = wheel_pixels(delta_x, delta_mode);
        let mut dy = wheel_pixels(delta_y, delta_mode);
        if shift_key && dx.abs() < 0.01 && dy.abs() > 0.01 {
            dx = dy;
            dy = 0.0;
        }
        let old = (self.tx, self.ty);
        self.pan_by(-dx, -dy, stage_w, stage_h, base_w, base_h);
        (self.tx - old.0).abs() > 0.01 || (self.ty - old.1).abs() > 0.01
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SwipeAxis {
    #[default]
    None,
    Dismiss,
    Navigate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwipeOutcome {
    None,
    Close,
    Prev,
    Next,
}

/// Lock an unzoomed 1-finger drag into dismiss (down) or navigate (horizontal) once it travels >= 10 px.
pub fn detect_swipe_axis(dx: f64, dy: f64, can_navigate: bool) -> SwipeAxis {
    if dx * dx + dy * dy < 100.0 {
        return SwipeAxis::None;
    }
    if dy > 0.0 && dy.abs() > dx.abs() * 1.15 {
        SwipeAxis::Dismiss
    } else if can_navigate && dx.abs() > dy.abs() * 1.15 {
        SwipeAxis::Navigate
    } else {
        SwipeAxis::None
    }
}

/// Decide what happens when the swipe finger lifts.
pub fn eval_swipe_release(
    axis: SwipeAxis,
    dx: f64,
    dy: f64,
    elapsed_ms: f64,
    has_prev: bool,
    has_next: bool,
) -> SwipeOutcome {
    let dt = elapsed_ms.max(1.0);
    match axis {
        SwipeAxis::Dismiss => {
            let vy = dy / dt;
            if dy > 90.0 || (dy > 45.0 && vy > 0.45) {
                SwipeOutcome::Close
            } else {
                SwipeOutcome::None
            }
        }
        SwipeAxis::Navigate => {
            let vx = dx / dt;
            if (dx < -60.0 || (dx < -30.0 && vx < -0.4)) && has_next {
                SwipeOutcome::Next
            } else if (dx > 60.0 || (dx > 30.0 && vx > 0.4)) && has_prev {
                SwipeOutcome::Prev
            } else {
                SwipeOutcome::None
            }
        }
        SwipeAxis::None => SwipeOutcome::None,
    }
}

/// Apply soft resistance when swiping past the first or last slide.
pub fn rubber_band(dx: f64, has_prev: bool, has_next: bool) -> f64 {
    if (dx > 0.0 && !has_prev) || (dx < 0.0 && !has_next) {
        dx * 0.28
    } else {
        dx
    }
}

/// Format video seconds as `M:SS` or `H:MM:SS`.
pub fn fmt_video_time(secs: f64) -> String {
    let total = if secs.is_finite() && secs > 0.0 {
        secs.floor() as u64
    } else {
        0
    };
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Append a `[M:SS] ` marker into a review comment draft cleanly.
pub fn append_timestamp(draft: &str, secs: f64) -> String {
    let tag = format!("[{}] ", fmt_video_time(secs));
    if draft.trim().is_empty() {
        tag
    } else if draft.ends_with('\n') || draft.ends_with(' ') {
        format!("{draft}{tag}")
    } else {
        format!("{draft}\n{tag}")
    }
}

/// Pending image and video file indices of a review, in display order.
pub fn review_gallery_indices(item: &Review) -> Vec<usize> {
    item.files
        .iter()
        .enumerate()
        .filter(|(i, f)| {
            !item.reviewed.as_ref().is_some_and(|r| r.contains(i))
                && f.kind != "audio"
                && f.kind != "model"
        })
        .map(|(i, _)| i)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ReviewFile;

    #[test]
    fn zoom_around_keeps_focal_point_stationary() {
        let mut z = ZoomState::new();
        // Stage 1000x800, image fits 1000x800. Zoom 2x around (100, -50).
        z.zoom_around(2.0, 100.0, -50.0, 100.0, -50.0, 1000.0, 800.0, 1000.0, 800.0);
        assert!((z.scale - 2.0).abs() < 1e-9);
        assert!((z.tx - -100.0).abs() < 1e-9);
        assert!((z.ty - 50.0).abs() < 1e-9);
        // The image point at (100, -50) moved to (100*2 + -100, -50*2 + 50) = (100, -50).
    }

    #[test]
    fn pinch_and_pan_combined() {
        let mut z = ZoomState::new();
        // Pinch 1x -> 2x while midpoint moves by (+20, -10).
        z.zoom_around(2.0, 0.0, 0.0, 20.0, -10.0, 400.0, 800.0, 400.0, 600.0);
        assert!((z.scale - 2.0).abs() < 1e-9);
        assert!((z.tx - 20.0).abs() < 1e-9);
        assert!((z.ty - -10.0).abs() < 1e-9);
    }

    #[test]
    fn pan_clamps_to_image_bounds() {
        let mut z = ZoomState {
            scale: 2.0,
            tx: 0.0,
            ty: 0.0,
            max_scale: DEFAULT_MAX_SCALE,
        };
        // Image 300x200 at 2x = 600x400 inside 400x400 stage => max_x = 100, max_y = 0.
        z.pan_by(500.0, 500.0, 400.0, 400.0, 300.0, 200.0);
        assert!((z.tx - 100.0).abs() < 1e-9);
        assert!(z.ty.abs() < 1e-9);
        z.pan_by(-500.0, -500.0, 400.0, 400.0, 300.0, 200.0);
        assert!((z.tx - -100.0).abs() < 1e-9);
        assert!(z.ty.abs() < 1e-9);
    }

    #[test]
    fn double_tap_toggles_and_resets() {
        let mut z = ZoomState::new();
        z.toggle_double_tap(DOUBLE_TAP_SCALE, 40.0, 20.0, 400.0, 800.0, 400.0, 800.0);
        assert!((z.scale - DOUBLE_TAP_SCALE).abs() < 1e-9);
        assert!(z.is_zoomed());
        z.toggle_double_tap(DOUBLE_TAP_SCALE, 0.0, 0.0, 400.0, 800.0, 400.0, 800.0);
        assert_eq!(z, ZoomState::new());
    }

    #[test]
    fn fit_image_box_fills_stage_and_reports_real_native_ratio() {
        // Tall 660x930 A4 on desktop 1432x840 @ DPR 1: height-limited, fills 100% avail height.
        let (bw, bh, native_at_fit, _) = fit_image_box(660.0, 930.0, 1432.0, 840.0, 1.0);
        assert!(bw <= 1432.0 + 1e-6 && (bh - 840.0).abs() < 1e-6);
        assert!((native_at_fit - 840.0 / 930.0).abs() < 1e-6);

        // Tall 660x930 A4 on phone 382x784 @ DPR 3: fills 100% avail width (no 1/dpr cap),
        // and native_at_fit reflects real ~174% device-pixel ratio.
        let (bw, bh, native_at_fit, _) = fit_image_box(660.0, 930.0, 382.0, 784.0, 3.0);
        assert!((bw - 382.0).abs() < 1e-6);
        assert!(bh < 784.0);
        assert!((native_at_fit - (382.0 * 3.0 / 660.0)).abs() < 1e-6);
        assert!((double_tap_target(native_at_fit, 6.0) - DOUBLE_TAP_SCALE).abs() < 1e-6);

        // High-res tall 2480x3508 A4 on phone 382x784 @ DPR 3: width-limited, double-tap targets 100% native.
        let (bw, bh, native_at_fit, max_s) = fit_image_box(2480.0, 3508.0, 382.0, 784.0, 3.0);
        assert!((bw - 382.0).abs() < 1e-6);
        assert!(bh < 784.0);
        let dt = double_tap_target(native_at_fit, max_s);
        assert!((bw * 3.0 * dt - 2480.0).abs() < 1e-3);

        // Wide 2400x900 on desktop 1432x840 @ DPR 1: width-limited, double-tap targets 100% native.
        let (bw, bh, native_at_fit, max_s) = fit_image_box(2400.0, 900.0, 1432.0, 840.0, 1.0);
        assert!((bw - 1432.0).abs() < 1e-6);
        assert!(bh < 840.0);
        let dt = double_tap_target(native_at_fit, max_s);
        assert!((bw * dt - 2400.0).abs() < 1e-3);
    }

    #[test]
    fn wheel_pan_scrolls_when_zoomed_and_ignores_at_fit() {
        let mut z = ZoomState::new();
        assert!(!z.wheel_pan(0.0, 120.0, 0, false, 1000.0, 800.0, 560.0, 790.0));
        z.scale = 2.0;
        // Positive delta_y scrolls down -> moves image up (negative ty).
        assert!(z.wheel_pan(20.0, 120.0, 0, false, 1000.0, 800.0, 560.0, 790.0));
        assert!((z.tx - -20.0).abs() < 1e-9);
        assert!((z.ty - -120.0).abs() < 1e-9);
        // Shift+wheel maps delta_y to horizontal pan.
        assert!(z.wheel_pan(0.0, -30.0, 0, true, 1000.0, 800.0, 560.0, 790.0));
        assert!((z.tx - 10.0).abs() < 1e-9);
    }

    #[test]
    fn wheel_zoom_respects_direction_and_limits() {
        let mut z = ZoomState::new();
        z.wheel_zoom(-120.0, 0, 0.0, 0.0, 1000.0, 800.0, 1000.0, 800.0);
        assert!(z.scale > 1.2);
        // Zooming way out snaps cleanly to 1.0, (0, 0).
        for _ in 0..20 {
            z.wheel_zoom(240.0, 0, 50.0, 50.0, 1000.0, 800.0, 1000.0, 800.0);
        }
        assert_eq!(z, ZoomState::new());
    }

    #[test]
    fn swipe_detection_and_release() {
        assert_eq!(detect_swipe_axis(3.0, 4.0, true), SwipeAxis::None);
        assert_eq!(detect_swipe_axis(4.0, 30.0, true), SwipeAxis::Dismiss);
        assert_eq!(detect_swipe_axis(4.0, -30.0, true), SwipeAxis::None);
        assert_eq!(detect_swipe_axis(-30.0, 4.0, true), SwipeAxis::Navigate);
        assert_eq!(detect_swipe_axis(-30.0, 4.0, false), SwipeAxis::None);

        assert_eq!(
            eval_swipe_release(SwipeAxis::Dismiss, 0.0, 110.0, 400.0, false, false),
            SwipeOutcome::Close
        );
        assert_eq!(
            eval_swipe_release(SwipeAxis::Dismiss, 0.0, 60.0, 80.0, false, false),
            SwipeOutcome::Close
        );
        assert_eq!(
            eval_swipe_release(SwipeAxis::Dismiss, 0.0, 50.0, 500.0, false, false),
            SwipeOutcome::None
        );
        assert_eq!(
            eval_swipe_release(SwipeAxis::Navigate, -80.0, 0.0, 200.0, true, true),
            SwipeOutcome::Next
        );
        assert_eq!(
            eval_swipe_release(SwipeAxis::Navigate, 80.0, 0.0, 200.0, true, true),
            SwipeOutcome::Prev
        );
        assert_eq!(
            eval_swipe_release(SwipeAxis::Navigate, -80.0, 0.0, 200.0, true, false),
            SwipeOutcome::None
        );
    }

    #[test]
    fn video_time_and_timestamp_draft() {
        assert_eq!(fmt_video_time(0.0), "0:00");
        assert_eq!(fmt_video_time(12.8), "0:12");
        assert_eq!(fmt_video_time(65.0), "1:05");
        assert_eq!(fmt_video_time(3661.0), "1:01:01");
        assert_eq!(fmt_video_time(-5.0), "0:00");
        assert_eq!(append_timestamp("", 12.4), "[0:12] ");
        assert_eq!(append_timestamp("Looks good", 65.0), "Looks good\n[1:05] ");
        assert_eq!(append_timestamp("Note: ", 5.0), "Note: [0:05] ");
    }

    #[test]
    fn gallery_filters_reviewed_audio_and_models() {
        let rev = Review {
            id: "r1".into(),
            files: vec![
                ReviewFile { name: "a.png".into(), size: 10.0, kind: "image".into() },
                ReviewFile { name: "b.mp4".into(), size: 20.0, kind: "video".into() },
                ReviewFile { name: "c.wav".into(), size: 30.0, kind: "audio".into() },
                ReviewFile { name: "d.glb".into(), size: 40.0, kind: "model".into() },
                ReviewFile { name: "e.webp".into(), size: 50.0, kind: "image".into() },
            ],
            reviewed: Some(vec![0]),
            ..Default::default()
        };
        assert_eq!(review_gallery_indices(&rev), vec![1, 4]);
    }
}
