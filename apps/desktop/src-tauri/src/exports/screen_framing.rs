//! Smart fill screen framing (ADR 024).
//!
//! The editor compiles the follow-cursor screen framing into sampled
//! source→canvas pose keyframes. Preview and both renderers evaluate those same
//! keyframes linearly; gaps between windows fall back to the legacy fit/slot
//! placement, so an absent plan renders exactly like before.

use super::{
    RenderCropFloat, RenderPlanScreenFraming, RenderPlanScreenFramingKeyframe,
    RenderPlanScreenFramingWindow,
};
use crate::errors::{InternalError, Result};

/// Normalized source crop rect in [0, 1]² of the screen recording.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ScreenFramingSourceRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Resolved per-frame smart fill pose: the source sub-rect drawn into a canvas rect.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ScreenFramingPose {
    pub source: ScreenFramingSourceRect,
    pub dest: RenderCropFloat,
}

/// Framing track bound to a render pass: the plan's framing windows plus the
/// fitted screen rect used as the pose destination outside them.
#[derive(Debug, Clone)]
pub(crate) struct ScreenFramingTrack {
    pub framing: RenderPlanScreenFraming,
    /// Fitted screen rect `(x, y, width, height)` in canvas px — the legacy
    /// fit destination for frames that fall between framing windows.
    pub fit_rect: (f64, f64, f64, f64),
}

impl ScreenFramingTrack {
    pub(crate) fn fit_pose(&self) -> ScreenFramingPose {
        ScreenFramingPose {
            source: ScreenFramingSourceRect {
                x: 0.0,
                y: 0.0,
                width: 1.0,
                height: 1.0,
            },
            dest: RenderCropFloat {
                x: self.fit_rect.0,
                y: self.fit_rect.1,
                width: self.fit_rect.2,
                height: self.fit_rect.3,
            },
        }
    }

    /// Pose at an absolute output time; outside every window the legacy fit
    /// pose applies.
    pub(crate) fn pose_at(&self, output_ms: f64) -> ScreenFramingPose {
        evaluate_screen_framing(&self.framing, output_ms).unwrap_or_else(|| self.fit_pose())
    }

    /// True when the pose destination covers the whole canvas (full-bleed fill).
    pub(crate) fn pose_covers_canvas(
        &self,
        pose: &ScreenFramingPose,
        canvas_w: f64,
        canvas_h: f64,
    ) -> bool {
        pose.dest.x.abs() <= 0.5
            && pose.dest.y.abs() <= 0.5
            && (pose.dest.width - canvas_w).abs() <= 0.5
            && (pose.dest.height - canvas_h).abs() <= 0.5
    }
}

fn even_floor(value: u32) -> u32 {
    (value / 2) * 2
}

fn round_even(value: f64) -> u32 {
    ((value / 2.0).round().max(0.0) as u32) * 2
}

#[cfg(test)]
fn framing_test_window(
    start_ms: u64,
    end_ms: u64,
    dest: (f64, f64, f64, f64),
) -> RenderPlanScreenFramingWindow {
    let keyframe = |time_ms: u64| RenderPlanScreenFramingKeyframe {
        time_ms,
        source_x: 0.3,
        source_y: 0.0,
        source_width: 0.316,
        source_height: 1.0,
        dest_x: dest.0,
        dest_y: dest.1,
        dest_width: dest.2,
        dest_height: dest.3,
    };
    RenderPlanScreenFramingWindow {
        start_ms,
        end_ms,
        mode: "fill".into(),
        keyframes: vec![keyframe(start_ms), keyframe(end_ms)],
    }
}

/// Source crop rect `(x, y, width, height)` in source pixels for one pose,
/// even-aligned so YUV420 cropping stays chroma-safe. Width and height are at
/// least 2 px and the rect never leaves the source.
pub(crate) fn framing_source_crop_px(
    pose: &ScreenFramingPose,
    source_size: (u32, u32),
) -> (u32, u32, u32, u32) {
    let (source_w, source_h) = (source_size.0.max(2), source_size.1.max(2));
    let max_w = even_floor(source_w).max(2);
    let max_h = even_floor(source_h).max(2);
    let width = round_even(pose.source.width * source_w as f64).clamp(2, max_w);
    let height = round_even(pose.source.height * source_h as f64).clamp(2, max_h);
    let max_x = even_floor(source_w.saturating_sub(width));
    let max_y = even_floor(source_h.saturating_sub(height));
    let x = round_even(pose.source.x * source_w as f64).min(max_x);
    let y = round_even(pose.source.y * source_h as f64).min(max_y);
    (x, y, width, height)
}

/// One pose sample in the merged pass-local pose timeline used to build
/// per-frame FFmpeg expressions for mixed fit/fill/transition passes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FramingPosePoint {
    pub time_ms: f64,
    pub dest_x: f64,
    pub dest_y: f64,
    pub dest_width: f64,
    pub dest_height: f64,
}

impl FramingPosePoint {
    fn from_pose(time_ms: f64, pose: &ScreenFramingPose) -> Self {
        Self {
            time_ms,
            dest_x: pose.dest.x,
            dest_y: pose.dest.y,
            dest_width: pose.dest.width,
            dest_height: pose.dest.height,
        }
    }
}

/// Sub-millisecond gap used to place fit-pose sentinels just outside a hard
/// window edge, so expressions reproduce cuts instead of interpolating across.
const FRAMING_EDGE_EPSILON_MS: f64 = 0.01;

/// Merge the track's windows into an ordered pose timeline covering
/// `[win_start_ms, win_end_ms]`: inside windows the window's linearly
/// interpolated keyframe dest rect, in gaps the fit pose. The result is capped
/// at `max_points` (uniform decimation keeping endpoints) for expression size.
pub(crate) fn framing_pose_points_for_pass(
    track: &ScreenFramingTrack,
    win_start_ms: f64,
    win_end_ms: f64,
    max_points: usize,
) -> Vec<FramingPosePoint> {
    let mut points: Vec<FramingPosePoint> = Vec::new();
    let mut push = |time_ms: f64, pose: &ScreenFramingPose| {
        if time_ms < win_start_ms - 1e-6 || time_ms > win_end_ms + 1e-6 {
            return;
        }
        let point = FramingPosePoint::from_pose(time_ms.clamp(win_start_ms, win_end_ms), pose);
        if let Some(last) = points.last_mut() {
            // Equal destinations at later times must stay: they are the hold
            // end that keeps a static fill from interpolating toward the next
            // fit sentinel. At the same instant a later pose wins (a window
            // pose overrides the fit sentinel at a boundary-aligned start).
            if point.time_ms <= last.time_ms + 1e-9 {
                if (point.time_ms - last.time_ms).abs() <= 1e-6 {
                    *last = point;
                }
                return;
            }
        }
        points.push(point);
    };

    let fit_pose = track.fit_pose();
    push(win_start_ms, &fit_pose);
    let relevant: Vec<&RenderPlanScreenFramingWindow> = track
        .framing
        .windows
        .iter()
        .filter(|window| {
            (window.end_ms as f64) > win_start_ms && (window.start_ms as f64) < win_end_ms
        })
        .collect();
    let mut previous_end_ms: Option<f64> = None;
    for (index, window) in relevant.iter().enumerate() {
        let window_end = window.end_ms as f64;
        let clipped_start = (window.start_ms as f64).max(win_start_ms);
        let clipped_end = window_end.min(win_end_ms);
        // Fit sentinel just before a window that follows a gap, so the fit
        // plateau does not interpolate up to the window's first pose.
        let preceded_by_gap = match previous_end_ms {
            Some(previous_end) => clipped_start > previous_end + FRAMING_EDGE_EPSILON_MS,
            None => clipped_start > win_start_ms + FRAMING_EDGE_EPSILON_MS,
        };
        if preceded_by_gap {
            push(clipped_start - FRAMING_EDGE_EPSILON_MS, &fit_pose);
        }
        if let Some(pose) = interpolate_window(window, clipped_start) {
            push(clipped_start, &pose);
        }
        for keyframe in &window.keyframes {
            let keyframe_ms = keyframe.time_ms as f64;
            if keyframe_ms > clipped_start + 1e-6 && keyframe_ms < clipped_end - 1e-6 {
                push(keyframe_ms, &pose_from_keyframe(keyframe));
            }
        }
        if let Some(pose) = interpolate_window(window, clipped_end) {
            push(clipped_end, &pose);
        }
        // Fit resumes right after the window unless the next window abuts it.
        let next_abuts = relevant
            .get(index + 1)
            .is_some_and(|next| (next.start_ms as f64) <= window_end + 1e-6);
        if clipped_end < win_end_ms && !next_abuts {
            push(clipped_end + FRAMING_EDGE_EPSILON_MS, &fit_pose);
        }
        previous_end_ms = Some(window_end);
    }
    push(win_end_ms, &track.pose_at(win_end_ms));

    if points.len() > max_points.max(2) {
        let keep = max_points.max(2);
        let step = (points.len() - 1) as f64 / (keep - 1) as f64;
        points = (0..keep)
            .map(|index| points[((index as f64) * step).round() as usize])
            .collect();
    }
    points
}

/// Nested `if(lt(t,K),…)` piecewise-linear expression for one pose channel over
/// sorted pose points — the expression-level twin of the track evaluator.
pub(crate) fn framing_lerp_expr(
    points: &[FramingPosePoint],
    field: impl Fn(&FramingPosePoint) -> f64,
    time_var: &str,
) -> String {
    let Some(last) = points.last() else {
        return "0".into();
    };
    let mut expr = format!("{:.4}", field(last));
    for pair in points.windows(2).rev() {
        let (from, to) = (&pair[0], &pair[1]);
        let span_s = ((to.time_ms - from.time_ms) / 1000.0).max(1e-4);
        let slope = (field(to) - field(from)) / span_s;
        expr = format!(
            "if(lt({time_var},{:.4}),{:.4}+({:.6})*({time_var}-{:.4}),{expr})",
            to.time_ms / 1000.0,
            field(from),
            slope,
            from.time_ms / 1000.0,
        );
    }
    expr
}

/// Force an eval=frame width/height expression onto the even grid YUV420
/// chroma needs, never below 2 px.
pub(crate) fn even_framing_expr(expr: &str) -> String {
    format!("max(2,floor(({expr})/2)*2)")
}

fn pose_from_keyframe(keyframe: &RenderPlanScreenFramingKeyframe) -> ScreenFramingPose {
    ScreenFramingPose {
        source: ScreenFramingSourceRect {
            x: keyframe.source_x,
            y: keyframe.source_y,
            width: keyframe.source_width,
            height: keyframe.source_height,
        },
        dest: RenderCropFloat {
            x: keyframe.dest_x,
            y: keyframe.dest_y,
            width: keyframe.dest_width,
            height: keyframe.dest_height,
        },
    }
}

fn lerp(from: f64, to: f64, alpha: f64) -> f64 {
    from + (to - from) * alpha
}

fn interpolate_window(
    window: &RenderPlanScreenFramingWindow,
    output_ms: f64,
) -> Option<ScreenFramingPose> {
    let first = window.keyframes.first()?;
    let last = window.keyframes.last()?;
    if window.keyframes.len() == 1 {
        return Some(pose_from_keyframe(first));
    }
    if output_ms <= first.time_ms as f64 {
        return Some(pose_from_keyframe(first));
    }
    if output_ms >= last.time_ms as f64 {
        return Some(pose_from_keyframe(last));
    }
    for pair in window.keyframes.windows(2) {
        let left = &pair[0];
        let right = &pair[1];
        if output_ms > right.time_ms as f64 {
            continue;
        }
        let span = (right.time_ms.saturating_sub(left.time_ms) as f64).max(1e-6);
        let alpha = ((output_ms - left.time_ms as f64) / span).clamp(0.0, 1.0);
        return Some(ScreenFramingPose {
            source: ScreenFramingSourceRect {
                x: lerp(left.source_x, right.source_x, alpha),
                y: lerp(left.source_y, right.source_y, alpha),
                width: lerp(left.source_width, right.source_width, alpha),
                height: lerp(left.source_height, right.source_height, alpha),
            },
            dest: RenderCropFloat {
                x: lerp(left.dest_x, right.dest_x, alpha),
                y: lerp(left.dest_y, right.dest_y, alpha),
                width: lerp(left.dest_width, right.dest_width, alpha),
                height: lerp(left.dest_height, right.dest_height, alpha),
            },
        });
    }
    Some(pose_from_keyframe(last))
}

/// Evaluate the framing pose for the rightmost window covering `output_ms`, or
/// `None` when the time falls between fill windows (legacy fit placement).
/// Matches the TS `evaluateScreenFramingAt` boundary rules exactly.
pub(crate) fn evaluate_screen_framing(
    framing: &RenderPlanScreenFraming,
    output_ms: f64,
) -> Option<ScreenFramingPose> {
    if !output_ms.is_finite() {
        return None;
    }
    let mut candidate: Option<&RenderPlanScreenFramingWindow> = None;
    for window in &framing.windows {
        if window.start_ms as f64 <= output_ms {
            candidate = Some(window);
        } else {
            break;
        }
    }
    let window = candidate?;
    if output_ms > window.end_ms as f64 {
        return None;
    }
    interpolate_window(window, output_ms)
}

fn invalid(message: &str) -> crate::errors::AppError {
    InternalError::Media(message.to_string()).into()
}

/// Validate the serialized framing plan shape (mirrors the TS zod schema).
pub(crate) fn validate(framing: Option<&RenderPlanScreenFraming>) -> Result<()> {
    let Some(framing) = framing else {
        return Ok(());
    };
    if framing.windows.is_empty() {
        return Err(invalid("screen framing must contain at least one window"));
    }
    let epsilon = 1e-6;
    let mut previous_end: Option<u64> = None;
    for window in &framing.windows {
        if window.end_ms <= window.start_ms {
            return Err(invalid(
                "screen framing window must have a positive duration",
            ));
        }
        if previous_end.is_some_and(|previous| window.start_ms < previous) {
            return Err(invalid("screen framing windows must not overlap"));
        }
        previous_end = Some(window.end_ms);
        if !matches!(window.mode.as_str(), "fill" | "transition") {
            return Err(invalid("unsupported screen framing window mode"));
        }
        if window.keyframes.len() < 2 {
            return Err(invalid(
                "screen framing window needs at least two keyframes",
            ));
        }
        let first = &window.keyframes[0];
        let last = &window.keyframes[window.keyframes.len() - 1];
        if first.time_ms != window.start_ms || last.time_ms != window.end_ms {
            return Err(invalid(
                "screen framing keyframes must span the window start to end",
            ));
        }
        for (index, keyframe) in window.keyframes.iter().enumerate() {
            if index > 0 && keyframe.time_ms <= window.keyframes[index - 1].time_ms {
                return Err(invalid(
                    "screen framing keyframes must be strictly increasing",
                ));
            }
            if keyframe.time_ms < window.start_ms || keyframe.time_ms > window.end_ms {
                return Err(invalid("screen framing keyframe lies outside its window"));
            }
            let numbers = [
                keyframe.source_x,
                keyframe.source_y,
                keyframe.source_width,
                keyframe.source_height,
                keyframe.dest_x,
                keyframe.dest_y,
                keyframe.dest_width,
                keyframe.dest_height,
            ];
            if numbers.iter().any(|value| !value.is_finite()) {
                return Err(invalid(
                    "screen framing keyframe contains a non-finite value",
                ));
            }
            if keyframe.source_width <= 0.0
                || keyframe.source_height <= 0.0
                || keyframe.source_width > 1.0 + epsilon
                || keyframe.source_height > 1.0 + epsilon
            {
                return Err(invalid("screen framing source rect has invalid dimensions"));
            }
            if keyframe.source_x < -epsilon
                || keyframe.source_y < -epsilon
                || keyframe.source_x + keyframe.source_width > 1.0 + epsilon
                || keyframe.source_y + keyframe.source_height > 1.0 + epsilon
            {
                return Err(invalid("screen framing source rect leaves the source"));
            }
            if keyframe.dest_width < 0.0 || keyframe.dest_height < 0.0 {
                return Err(invalid("screen framing destination rect is negative"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keyframe(
        time_ms: u64,
        source_x: f64,
        source_width: f64,
        dest_x: f64,
        dest_width: f64,
    ) -> RenderPlanScreenFramingKeyframe {
        RenderPlanScreenFramingKeyframe {
            time_ms,
            source_x,
            source_y: 0.0,
            source_width,
            source_height: 1.0,
            dest_x,
            dest_y: 0.0,
            dest_width,
            dest_height: 1_920.0,
        }
    }

    fn window(
        start_ms: u64,
        end_ms: u64,
        keyframes: Vec<RenderPlanScreenFramingKeyframe>,
    ) -> RenderPlanScreenFramingWindow {
        RenderPlanScreenFramingWindow {
            start_ms,
            end_ms,
            mode: "fill".into(),
            keyframes,
        }
    }

    #[test]
    fn interpolates_keyframes_linearly_and_clamps_to_edges() {
        let framing = RenderPlanScreenFraming {
            windows: vec![window(
                1_000,
                2_000,
                vec![
                    keyframe(1_000, 0.1, 0.3, 0.0, 1_080.0),
                    keyframe(2_000, 0.5, 0.2, 100.0, 980.0),
                ],
            )],
        };
        let middle = evaluate_screen_framing(&framing, 1_500.0).expect("middle pose");
        assert!((middle.source.x - 0.3).abs() < 1e-9);
        assert!((middle.source.width - 0.25).abs() < 1e-9);
        assert!((middle.dest.x - 50.0).abs() < 1e-9);
        assert!((middle.dest.width - 1_030.0).abs() < 1e-9);

        let start = evaluate_screen_framing(&framing, 1_000.0).expect("start pose");
        assert!((start.source.x - 0.1).abs() < 1e-9);
        let end = evaluate_screen_framing(&framing, 2_000.0).expect("end pose");
        assert!((end.source.x - 0.5).abs() < 1e-9);
        // Before the window and after it there is no framing (legacy fit).
        assert!(evaluate_screen_framing(&framing, 999.0).is_none());
        assert!(evaluate_screen_framing(&framing, 2_000.5).is_none());
        assert!(evaluate_screen_framing(&framing, f64::NAN).is_none());
    }

    #[test]
    fn picks_the_rightmost_window_on_a_shared_boundary() {
        let first = window(
            0,
            1_000,
            vec![
                keyframe(0, 0.0, 0.3, 0.0, 1_080.0),
                keyframe(1_000, 0.2, 0.3, 0.0, 1_080.0),
            ],
        );
        let mut second = window(
            1_000,
            2_000,
            vec![
                keyframe(1_000, 0.6, 0.3, 0.0, 1_080.0),
                keyframe(2_000, 0.6, 0.3, 0.0, 1_080.0),
            ],
        );
        second.mode = "transition".into();
        let framing = RenderPlanScreenFraming {
            windows: vec![first, second],
        };
        let at_boundary = evaluate_screen_framing(&framing, 1_000.0).expect("boundary pose");
        assert!((at_boundary.source.x - 0.6).abs() < 1e-9);

        let gap = RenderPlanScreenFraming {
            windows: vec![window(
                0,
                500,
                vec![
                    keyframe(0, 0.0, 0.3, 0.0, 1_080.0),
                    keyframe(500, 0.0, 0.3, 0.0, 1_080.0),
                ],
            )],
        };
        assert!(evaluate_screen_framing(&gap, 700.0).is_none());
    }

    #[test]
    fn validates_windows_and_keyframes() {
        assert!(validate(None).is_ok());
        let valid = RenderPlanScreenFraming {
            windows: vec![window(
                0,
                1_000,
                vec![
                    keyframe(0, 0.0, 0.3, 0.0, 1_080.0),
                    keyframe(1_000, 0.2, 0.3, 0.0, 1_080.0),
                ],
            )],
        };
        assert!(validate(Some(&valid)).is_ok());

        let empty = RenderPlanScreenFraming { windows: vec![] };
        assert!(validate(Some(&empty)).is_err());

        let overlapping = RenderPlanScreenFraming {
            windows: vec![
                window(
                    0,
                    1_000,
                    vec![
                        keyframe(0, 0.0, 0.3, 0.0, 1_080.0),
                        keyframe(1_000, 0.0, 0.3, 0.0, 1_080.0),
                    ],
                ),
                window(
                    900,
                    2_000,
                    vec![
                        keyframe(900, 0.0, 0.3, 0.0, 1_080.0),
                        keyframe(2_000, 0.0, 0.3, 0.0, 1_080.0),
                    ],
                ),
            ],
        };
        assert!(validate(Some(&overlapping)).is_err());

        let mut bad_mode = valid.clone();
        bad_mode.windows[0].mode = "fit".into();
        assert!(validate(Some(&bad_mode)).is_err());

        let mut short = valid.clone();
        short.windows[0].keyframes.pop();
        assert!(validate(Some(&short)).is_err());

        let mut unsorted = valid.clone();
        unsorted.windows[0].keyframes.swap(0, 1);
        assert!(validate(Some(&unsorted)).is_err());

        let mut outside = valid.clone();
        outside.windows[0].keyframes[0].source_x = 0.8;
        assert!(validate(Some(&outside)).is_err());

        let mut negative_dest = valid.clone();
        negative_dest.windows[0].keyframes[0].dest_width = -1.0;
        assert!(validate(Some(&negative_dest)).is_err());
    }

    #[test]
    fn source_crop_px_is_even_aligned_and_clamped() {
        let dest = RenderCropFloat {
            x: 0.0,
            y: 0.0,
            width: 1080.0,
            height: 1920.0,
        };
        let pose = ScreenFramingPose {
            source: ScreenFramingSourceRect {
                x: 0.3,
                y: 0.0,
                width: 0.3,
                height: 0.5,
            },
            dest: dest.clone(),
        };
        assert_eq!(
            framing_source_crop_px(&pose, (1920, 1080)),
            (576, 0, 576, 540)
        );

        let edge = ScreenFramingPose {
            source: ScreenFramingSourceRect {
                x: 0.95,
                y: 0.98,
                width: 0.3,
                height: 0.3,
            },
            dest: dest.clone(),
        };
        assert_eq!(
            framing_source_crop_px(&edge, (1920, 1080)),
            (1344, 756, 576, 324)
        );

        // 16:9 → 9:16 at intensity 1.5: a 405 px source crop rounds to the
        // nearest even width, and every component stays chroma-aligned.
        let zoomed = ScreenFramingPose {
            source: ScreenFramingSourceRect {
                x: 0.3,
                y: 0.0,
                width: 0.2109375,
                height: 0.6666667,
            },
            dest: dest.clone(),
        };
        let (x, y, w, h) = framing_source_crop_px(&zoomed, (1920, 1080));
        assert_eq!((x % 2, y % 2, w % 2, h % 2), (0, 0, 0, 0));
        assert!(x + w <= 1920 && y + h <= 1080);
        assert!((w as i32 - 406).abs() <= 2);

        // Degenerate tiny crops clamp to the 2 px minimum.
        let tiny = ScreenFramingPose {
            source: ScreenFramingSourceRect {
                x: 0.0,
                y: 0.0,
                width: 0.0001,
                height: 0.0001,
            },
            dest,
        };
        assert_eq!(framing_source_crop_px(&tiny, (1920, 1080)), (0, 0, 2, 2));
    }

    #[test]
    fn merges_framing_windows_with_fit_gaps_and_respects_the_cap() {
        let fit = (0.0, 656.0, 1080.0, 608.0);
        let track = ScreenFramingTrack {
            framing: RenderPlanScreenFraming {
                windows: vec![
                    framing_test_window(1_000, 2_000, (0.0, 0.0, 1080.0, 1920.0)),
                    framing_test_window(3_000, 4_000, (0.0, 0.0, 1080.0, 1920.0)),
                ],
            },
            fit_rect: fit,
        };
        let points = framing_pose_points_for_pass(&track, 0.0, 5_000.0, 96);
        assert!(points
            .windows(2)
            .all(|pair| pair[1].time_ms > pair[0].time_ms));
        assert_eq!(
            (points[0].time_ms, points[0].dest_y, points[0].dest_height),
            (0.0, 656.0, 608.0)
        );
        // A fit sentinel sits just before the fill window starts; the fill
        // pose lands exactly on the window start and holds to its end.
        assert!(points.iter().any(
            |point| (point.time_ms - (1_000.0 - FRAMING_EDGE_EPSILON_MS)).abs() < 1e-6
                && (point.dest_height - 608.0).abs() < 1e-6
        ));
        assert!(points
            .iter()
            .any(|point| (point.time_ms - 1_000.0).abs() < 1e-6
                && (point.dest_height - 1_920.0).abs() < 1e-6));
        assert!(points
            .iter()
            .any(|point| (point.time_ms - 2_000.0).abs() < 1e-6
                && (point.dest_height - 1_920.0).abs() < 1e-6));
        assert!(points.iter().any(
            |point| (point.time_ms - (2_000.0 + FRAMING_EDGE_EPSILON_MS)).abs() < 1e-6
                && (point.dest_height - 608.0).abs() < 1e-6
        ));
        let last = points.last().expect("final point");
        assert_eq!((last.time_ms, last.dest_height), (5_000.0, 608.0));

        // The expression builder produces a nested piecewise-linear chain for
        // every dest channel; the even helper snaps dimensions to the 2px grid.
        let height_expr = framing_lerp_expr(&points, |point| point.dest_height, "t");
        assert!(height_expr.starts_with("if(lt(t,"));
        assert!(height_expr.contains("1920.0000"));
        assert_eq!(even_framing_expr("t"), "max(2,floor((t)/2)*2)");

        // The cap keeps both endpoints.
        let capped = framing_pose_points_for_pass(&track, 0.0, 5_000.0, 4);
        assert!(capped.len() <= 4);
        assert_eq!(capped.first().unwrap().time_ms, 0.0);
        assert_eq!(capped.last().unwrap().time_ms, 5_000.0);
    }

    #[test]
    fn framing_track_falls_back_to_fit_outside_windows() {
        let track = ScreenFramingTrack {
            framing: RenderPlanScreenFraming {
                windows: vec![framing_test_window(
                    1_000,
                    2_000,
                    (0.0, 0.0, 1080.0, 1920.0),
                )],
            },
            fit_rect: (10.0, 656.0, 1080.0, 608.0),
        };
        let inside = track.pose_at(1_500.0);
        assert_eq!(inside.dest.height, 1_920.0);
        assert!(track.pose_covers_canvas(&inside, 1080.0, 1920.0));
        let outside = track.pose_at(500.0);
        assert_eq!(outside.source.width, 1.0);
        assert_eq!(outside.dest.x, 10.0);
        assert_eq!(outside.dest.height, 608.0);
        assert!(!track.pose_covers_canvas(&outside, 1080.0, 1920.0));
    }
}
