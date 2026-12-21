//! Cover Flow for the taut window: covers in perspective, drawn as thin vertical
//! strips into a picture, with bottom-40% reflections, icon floor-margin trimming,
//! opaque occlusion culling, viewport-edge fade, vertical gradient background,
//! hit-testing, and glide/fling physics matching the GPUI implementation.

use std::collections::VecDeque;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

/// Seconds for the glide to cover about two thirds of the way left.
pub const GLIDE: f32 = 0.09;
/// How far covers aside are turned (radians, about 70°).
const TURN: f32 = 1.22;
/// Pointer travel per cover while dragging, in pixels.
pub const DRAG_PER_COVER: f32 = 36.;
/// The part of an image mirrored under it.
const REFLECTION: f32 = 0.4;
/// Covers on each side whose pictures are asked for.
pub const SIDE_COVERS: isize = 24;
/// The covers' height, at least, and at most as a part of the view.
pub const MIN_HEIGHT: f32 = 180.;
pub const MAX_SHARE: f32 = 0.75;
/// Resize handle thickness between the covers and the list.
pub const HANDLE: f32 = 8.;

/// Precomputed 256-entry lookup table for `0.4 * (1.0 - t).powf(1.7)` reflection alpha falloff.
static REFLECTION_LUT: LazyLock<[u8; 256]> = LazyLock::new(|| {
    let mut lut = [0u8; 256];
    for (i, slot) in lut.iter_mut().enumerate() {
        let t = i as f32 / 255.0;
        let fade = 0.4 * (1.0 - t).powf(1.7);
        *slot = (fade * 255.0).round() as u8;
    }
    lut
});

/// Zero-copy borrowed cover descriptor for [`paint_into`] and [`hit_boxes`].
#[derive(Clone, Copy)]
pub struct CoverRef<'a> {
    pub index: usize,
    pub width: usize,
    pub height: usize,
    pub pixels: &'a [u32],
    pub icon: bool,
}

impl<'a> CoverRef<'a> {
    pub fn from_u32(index: usize, width: usize, height: usize, pixels: &'a [u32], icon: bool) -> Self {
        Self { index, width, height, pixels, icon }
    }
}

fn find_last_visible_row(width: usize, height: usize, pixels: &[u32]) -> Option<usize> {
    (0..height).rev().find(|&y| {
        let row = &pixels[y * width..(y + 1) * width];
        row.iter().any(|&px| (px >> 24) > 8)
    })
}

fn pixels_all_opaque(pixels: &[u32], count: usize) -> bool {
    pixels[..count].iter().all(|&px| (px >> 24) == 255)
}

/// Resolves `(last_row, margin, has_reflection)` for a cover without scanning for opacity.
fn resolve_vertical_metrics(cover: &CoverRef<'_>) -> (usize, f32, bool) {
    let h = cover.height;
    if cover.width == 0 || h == 0 || cover.pixels.len() < cover.width.saturating_mul(h) {
        return (0, 0.0, false);
    }
    match find_last_visible_row(cover.width, h, cover.pixels) {
        Some(last_row) => {
            let margin = (h - 1 - last_row) as f32 / h as f32;
            (last_row, margin, true)
        }
        None => (0, 0.0, false),
    }
}

/// Exponential glide step matching GPUI's `GLIDE = 0.09` feel.
/// Callers driving real-time frames typically pass `dt_secs.min(0.05)` to bound frame hitches.
pub fn glide_step(current: f32, target: f32, dt_secs: f32) -> f32 {
    if !dt_secs.is_finite() || dt_secs <= 0.0 {
        return current;
    }
    let next = current + (target - current) * (1.0 - (-dt_secs / GLIDE).exp());
    if (target - next).abs() < 0.002 {
        target
    } else {
        next
    }
}

/// Tracks recent drag positions over a 120 ms window to compute release fling distance.
#[derive(Clone, Debug, Default)]
pub struct FlingTracker {
    samples: VecDeque<(Instant, f32)>,
}

impl FlingTracker {
    /// Recent sample retention window (120 ms, matching GPUI).
    pub const WINDOW: Duration = Duration::from_millis(120);
    /// Velocity multiplier converting covers/sec into release fling distance.
    pub const FLING_SCALE: f32 = 0.3;

    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.samples.clear();
    }

    /// Records a drag position at the current wall-clock time.
    pub fn record(&mut self, pos: f32) {
        self.record_at(Instant::now(), pos);
    }

    /// Records a drag position at an explicit timestamp.
    pub fn record_at(&mut self, now: Instant, pos: f32) {
        self.samples.push_back((now, pos));
        while self
            .samples
            .front()
            .is_some_and(|(t, _)| now.saturating_duration_since(*t) > Self::WINDOW)
        {
            self.samples.pop_front();
        }
    }

    /// Estimated velocity in covers per second across the active 120 ms window.
    pub fn velocity(&self) -> f32 {
        match (self.samples.front(), self.samples.back()) {
            (Some((t0, p0)), Some((t1, p1))) if *t1 > *t0 => {
                let dt = t1.duration_since(*t0).as_secs_f32();
                if dt > 0.0 { (p1 - p0) / dt } else { 0.0 }
            }
            _ => 0.0,
        }
    }

    /// Release fling offset (`velocity * 0.3`) in cover units.
    pub fn fling_delta(&self) -> f32 {
        self.velocity() * Self::FLING_SCALE
    }
}

#[derive(Clone, Copy, Debug)]
struct Placement {
    x: f32,
    angle: f32,
    depth: f32,
    aside: f32,
}

fn placement(d: f32, size: f32) -> Placement {
    let aside = d.abs().min(1.);
    let (gap, spacing) = (size * 0.62, size * 0.14);
    let x = d.signum() * (aside * gap + (d.abs() - 1.).max(0.) * spacing);
    Placement { x, angle: d.signum() * TURN * aside, depth: aside * size * 0.5, aside }
}

#[derive(Clone, Copy)]
struct Projection {
    center: f32,
    at: Placement,
    camera: f32,
}

impl Projection {
    #[inline(always)]
    fn scale(&self, local: f32) -> f32 {
        self.camera / (self.camera + self.at.depth - local * self.at.angle.sin())
    }

    #[inline(always)]
    fn screen_x(&self, local: f32) -> f32 {
        self.center + (self.at.x + local * self.at.angle.cos()) * self.scale(local)
    }

    #[inline(always)]
    fn local_x(&self, screen: f32) -> f32 {
        let q = screen - self.center;
        let (sin, cos) = self.at.angle.sin_cos();
        (q * (self.camera + self.at.depth) - self.camera * self.at.x) / (self.camera * cos + q * sin)
    }
}

#[derive(Clone, Copy)]
struct Shape {
    projection: Projection,
    w: f32,
    h: f32,
    top: f32,
    floor: f32,
    bottom: f32,
    left: f32,
    right: f32,
    margin: f32,
    last_row: usize,
    has_reflection: bool,
}

impl Shape {
    fn new(cover: &CoverRef<'_>, pos: f32, size: f32, center: f32, camera: f32, width: f32) -> Option<Self> {
        let at = placement(cover.index as f32 - pos, size);
        let projection = Projection { center, at, camera };
        let box_size = if cover.icon { size * 0.62 } else { size };
        let aspect = cover.width.max(1) as f32 / cover.height.max(1) as f32;
        let (w, h) = if aspect >= 1. { (box_size, box_size / aspect) } else { (box_size * aspect, box_size) };
        let (left, right) = (projection.screen_x(-w / 2.), projection.screen_x(w / 2.));
        if right < 0. || left > width || right <= left {
            return None;
        }
        let (last_row, margin, has_reflection) = resolve_vertical_metrics(cover);
        let floor = size / 2. + margin * h;
        let reflection_top = floor - margin * h + 2.;
        let bottom = if has_reflection { (reflection_top + h * REFLECTION).max(floor) } else { floor };
        Some(Self {
            projection,
            w,
            h,
            top: floor - h,
            floor,
            bottom,
            left,
            right,
            margin,
            last_row,
            has_reflection,
        })
    }

    /// Top and bottom on screen of the column at `x`.
    #[inline(always)]
    fn edges(&self, horizon: f32, x: f32) -> (f32, f32) {
        let s = self.projection.scale(self.projection.local_x(x));
        (horizon + self.top * s, horizon + self.bottom * s)
    }

    /// Whether the strip `x0..x1`, from `top` to `bottom` on screen, is completely behind this cover.
    #[inline(always)]
    fn hides(&self, horizon: f32, x0: f32, x1: f32, top: f32, bottom: f32) -> bool {
        if self.left > x0 || x1 > self.right {
            return false;
        }
        let (mine_top, mine_bottom) = self.edges(horizon, (x0 + x1) * 0.5);
        mine_top <= top + 0.5 && mine_bottom >= bottom - 0.5
    }

    /// Screen-space bounding box `(left, top_most, right, bottom)` for hit-testing.
    fn hit_rect(&self, horizon: f32, width: f32) -> Option<(f32, f32, f32, f32)> {
        let top_most = if self.projection.at.angle.abs() < 0.01 {
            let s = self.projection.scale(self.projection.local_x((self.left + self.right) * 0.5));
            horizon + self.top * s
        } else {
            let from = self.left.max(0.0);
            let to = self.right.min(width);
            if to <= from {
                return None;
            }
            let s_from = self.projection.scale(self.projection.local_x(from));
            let s_to = self.projection.scale(self.projection.local_x(to));
            (horizon + self.top * s_from).min(horizon + self.top * s_to)
        };
        let bottom = horizon + (self.floor - self.margin * self.h) * self.projection.scale(0.0);
        Some((self.left, top_most, self.right, bottom))
    }
}

struct Canvas<'a> {
    out: &'a mut [u32],
    width: usize,
    height: usize,
    row_bg: &'a [u32],
    horizon: f32,
    lut: &'a [u8; 256],
}

struct CoverDraw<'a> {
    cover: CoverRef<'a>,
    shape: &'a Shape,
    fade_u8: u32,
    opaque: bool,
}

/// Zero-copy Cover Flow rasterizer into a reusable `Vec<u32>`.
///
/// Output pixels are opaque straight-alpha `0xFFRRGGBB`.
/// Fills the pane with a vertical linear gradient from `back_top` to `back_bottom`.
pub fn paint_into(
    out: &mut Vec<u32>,
    width: usize,
    height: usize,
    back_top: u32,
    back_bottom: u32,
    covers: &[CoverRef<'_>],
    pos: f32,
) {
    let Some(total) = width.checked_mul(height) else {
        out.clear();
        return;
    };
    if total == 0 {
        out.clear();
        return;
    }
    out.resize(total, 0);

    let top_opaque = back_top | 0xFF00_0000;
    let bot_opaque = back_bottom | 0xFF00_0000;
    let mut row_bg = vec![top_opaque; height];
    if top_opaque == bot_opaque {
        out[..total].fill(top_opaque);
    } else {
        let denom = height.saturating_sub(1);
        for (y, bg) in row_bg.iter_mut().enumerate() {
            let color = lerp_rgb_opaque(top_opaque, bot_opaque, y, denom);
            *bg = color;
            out[y * width..(y + 1) * width].fill(color);
        }
    }

    let (wf, hf) = (width as f32, height as f32);
    let size = (hf * 0.58).min(wf * 0.3).max(40.);
    let horizon = hf * 0.4;
    let center = wf * 0.5;
    let camera = size * 2.4;

    // Sort farthest-from-pos first so the middle cover is painted last (on top).
    let mut order: Vec<usize> = (0..covers.len()).collect();
    order.sort_by(|&a, &b| {
        (covers[b].index as f32 - pos)
            .abs()
            .total_cmp(&(covers[a].index as f32 - pos).abs())
    });

    let shapes: Vec<Option<Shape>> = order
        .iter()
        .map(|&i| Shape::new(&covers[i], pos, size, center, camera, wf))
        .collect();
    // Lazily resolved opacity per ordered entry (only computed when queried as an occluder).
    let mut opaque_cache: Vec<Option<bool>> = order
        .iter()
        .map(|&i| covers[i].icon.then_some(false))
        .collect();

    let mut canvas = Canvas { out, width, height, row_bg: &row_bg, horizon, lut: &REFLECTION_LUT };
    let mut src_xs = Vec::new();

    for (ord_idx, &cover_idx) in order.iter().enumerate() {
        let Some(shape) = shapes[ord_idx] else { continue };
        let cover = covers[cover_idx];
        if cover.width == 0 || cover.height == 0 || cover.pixels.len() < cover.width * cover.height {
            continue;
        }
        let at = shape.projection.at;

        // Viewport-edge fade matching GPUI: outer covers sink smoothly into the background.
        let edge = (((shape.left + shape.right) * 0.5 - center).abs() - wf * 0.3).max(0.0) / (wf * 0.2);
        let fade = (0.3 * at.aside + edge).min(1.0);
        let fade_u8 = if fade > 0.01 { (fade * 255.0).round() as u32 } else { 0 };
        if fade_u8 >= 255 {
            continue;
        }

        // Next cover toward center occludes strips behind it only when `c.opaque && !c.icon`.
        let d = cover.index as f32 - pos;
        let next = (cover.index as isize - d.signum() as isize).max(0) as usize;
        let occluder = if (next as f32 - pos).abs() < d.abs() {
            order
                .iter()
                .position(|&ci| covers[ci].index == next && !covers[ci].icon)
                .and_then(|ix| {
                    let s = shapes[ix].as_ref()?;
                    let is_opaque = *opaque_cache[ix].get_or_insert_with(|| {
                        let oc = &covers[order[ix]];
                        s.has_reflection
                            && oc.width > 0
                            && oc.height > 0
                            && oc.pixels.len() >= oc.width * oc.height
                            && pixels_all_opaque(oc.pixels, oc.width * oc.height)
                    });
                    is_opaque.then_some(s)
                })
        } else {
            None
        };

        let draw = CoverDraw {
            cover,
            shape: &shape,
            fade_u8,
            opaque: opaque_cache[ord_idx].unwrap_or(false),
        };

        if at.angle.abs() < 0.01 && occluder.is_none() {
            paint_upright(&mut canvas, &draw, &mut src_xs);
        } else {
            let from = shape.left.max(0.0);
            let to = shape.right.min(wf);
            for (x0, x1) in strips(from, to, 2.0) {
                paint_strip(&mut canvas, &draw, x0, x1, occluder);
            }
        }
    }
}

/// Fast row-major rasterizer for the upright center cover (`|angle| < 0.01`).
fn paint_upright(canvas: &mut Canvas<'_>, draw: &CoverDraw<'_>, src_xs: &mut Vec<usize>) {
    let shape = draw.shape;
    let src = draw.cover.pixels;
    let (src_w, src_h) = (draw.cover.width, draw.cover.height);
    let fade_u8 = draw.fade_u8;

    let s = shape.projection.scale(shape.projection.local_x((shape.left + shape.right) * 0.5));
    let top = canvas.horizon + shape.top * s;
    let bottom = canvas.horizon + shape.floor * s;
    let r_top = bottom - shape.margin * shape.h * s + 2.0 * s;
    let r_bottom = r_top + shape.h * REFLECTION * s;

    let x_from = shape.left.floor().max(0.0) as usize;
    let x_to = (shape.right.ceil() as usize).min(canvas.width);
    if x_from >= x_to {
        return;
    }

    let inv_span_x = 1.0 / (shape.right - shape.left).max(f32::EPSILON);
    let src_wf = src_w as f32;
    let max_sx = src_w - 1;
    src_xs.clear();
    src_xs.reserve(x_to - x_from);
    for x in x_from..x_to {
        let u = ((x as f32 + 0.5 - shape.left) * inv_span_x).clamp(0.0, 1.0);
        src_xs.push(((u * src_wf) as usize).min(max_sx));
    }

    // Main cover body.
    if bottom > top {
        let y_from = top.floor().max(0.0) as usize;
        let y_to = (bottom.ceil() as usize).min(canvas.height);
        let inv_h = 1.0 / (bottom - top);
        let src_hf = src_h as f32;
        let max_sy = src_h - 1;
        for y in y_from..y_to {
            let t = ((y as f32 + 0.5 - top) * inv_h).clamp(0.0, 1.0);
            let src_y = ((t * src_hf) as usize).min(max_sy);
            let row_off = src_y * src_w;
            let dst_row = &mut canvas.out[y * canvas.width + x_from..y * canvas.width + x_to];
            if fade_u8 == 0 {
                if draw.opaque {
                    for (dst, &sx) in dst_row.iter_mut().zip(src_xs.iter()) {
                        *dst = src[row_off + sx] | 0xFF00_0000;
                    }
                } else {
                    for (dst, &sx) in dst_row.iter_mut().zip(src_xs.iter()) {
                        *dst = blend_over_opaque(src[row_off + sx], *dst);
                    }
                }
            } else {
                let bg = canvas.row_bg[y];
                for (dst, &sx) in dst_row.iter_mut().zip(src_xs.iter()) {
                    let px = fade_rgb_keep_alpha(src[row_off + sx], bg, fade_u8);
                    *dst = blend_over_opaque(px, *dst);
                }
            }
        }
    }

    // Bottom-40% reflection below the cover (2px gap after visible bottom).
    if shape.has_reflection && r_bottom > r_top {
        let refl_rows = ((src_h as f32 * REFLECTION).ceil() as usize).min(shape.last_row + 1);
        if refl_rows > 0 {
            let ry_from = r_top.floor().max(0.0) as usize;
            let ry_to = (r_bottom.ceil() as usize).min(canvas.height);
            let inv_rh = 1.0 / (r_bottom - r_top);
            let refl_f = refl_rows as f32;
            let max_r = refl_rows - 1;
            for y in ry_from..ry_to {
                let t = ((y as f32 + 0.5 - r_top) * inv_rh).clamp(0.0, 1.0);
                let refl_a = canvas.lut[(t * 255.0) as usize] as u32;
                if refl_a == 0 {
                    continue;
                }
                let r = ((t * refl_f) as usize).min(max_r);
                let src_y = shape.last_row - r;
                let row_off = src_y * src_w;
                let dst_row = &mut canvas.out[y * canvas.width + x_from..y * canvas.width + x_to];
                if fade_u8 == 0 {
                    for (dst, &sx) in dst_row.iter_mut().zip(src_xs.iter()) {
                        let px = src[row_off + sx];
                        let sa = div255((px >> 24) * refl_a);
                        if sa != 0 {
                            *dst = blend_over_opaque((px & 0x00FF_FFFF) | (sa << 24), *dst);
                        }
                    }
                } else {
                    let bg = canvas.row_bg[y];
                    for (dst, &sx) in dst_row.iter_mut().zip(src_xs.iter()) {
                        let px = src[row_off + sx];
                        let sa = div255((px >> 24) * refl_a);
                        if sa != 0 {
                            let c = fade_rgb_keep_alpha((px & 0x00FF_FFFF) | (sa << 24), bg, fade_u8);
                            *dst = blend_over_opaque(c, *dst);
                        }
                    }
                }
            }
        }
    }
}

fn paint_strip(
    canvas: &mut Canvas<'_>,
    draw: &CoverDraw<'_>,
    x0: f32,
    x1: f32,
    occluder: Option<&Shape>,
) {
    let Shape { projection, w, h, top: rel_top, floor, margin, last_row, has_reflection, .. } = *draw.shape;
    let src = draw.cover.pixels;
    let (src_w, src_h) = (draw.cover.width, draw.cover.height);
    let fade_u8 = draw.fade_u8;

    let (l0, l1) = (projection.local_x(x0), projection.local_x(x1));
    let s = projection.scale(projection.local_x((x0 + x1) * 0.5));
    let (u0, u1) = (((l0 + w * 0.5) / w).clamp(0.0, 1.0), ((l1 + w * 0.5) / w).clamp(0.0, 1.0));
    if u1 - u0 <= f32::EPSILON {
        return;
    }
    let top = canvas.horizon + rel_top * s;
    let bottom = canvas.horizon + floor * s;
    let r_top = bottom - margin * h * s + 2.0 * s;
    let r_bottom = r_top + h * REFLECTION * s;
    let lowest = if has_reflection { bottom.max(r_bottom) } else { bottom };
    if occluder.is_some_and(|over| over.hides(canvas.horizon, x0, x1, top, lowest)) {
        return;
    }
    let x_from = x0.floor().max(0.0) as usize;
    let x_to = (x1.ceil() as usize).min(canvas.width);
    if x_from >= x_to {
        return;
    }
    let span_x = (x1 - x0).max(f32::EPSILON);
    let src_wf = src_w as f32;
    let max_sx = src_w - 1;
    let sample_sx = |x: usize| -> usize {
        let frac = ((x as f32 + 0.5 - x0) / span_x).clamp(0.0, 1.0);
        let u = u0 + (u1 - u0) * frac;
        ((u * src_wf) as usize).min(max_sx)
    };
    let single_sx = (x_to - x_from == 1).then(|| sample_sx(x_from));
    let pair_sx = (x_to - x_from == 2).then(|| (sample_sx(x_from), sample_sx(x_from + 1)));

    // Main cover strip.
    if bottom > top {
        let y_from = top.floor().max(0.0) as usize;
        let y_to = (bottom.ceil() as usize).min(canvas.height);
        let inv_h = 1.0 / (bottom - top);
        let src_hf = src_h as f32;
        let max_sy = src_h - 1;
        for y in y_from..y_to {
            let t = ((y as f32 + 0.5 - top) * inv_h).clamp(0.0, 1.0);
            let src_y = ((t * src_hf) as usize).min(max_sy);
            let row_off = src_y * src_w;
            let bg = canvas.row_bg[y];
            if let Some(sx) = single_sx {
                paint_cover_px(&mut canvas.out[y * canvas.width + x_from], src[row_off + sx], bg, fade_u8);
            } else if let Some((sx0, sx1)) = pair_sx {
                let row = &mut canvas.out[y * canvas.width + x_from..y * canvas.width + x_from + 2];
                if sx0 == sx1 {
                    let px = src[row_off + sx0];
                    paint_cover_px(&mut row[0], px, bg, fade_u8);
                    paint_cover_px(&mut row[1], px, bg, fade_u8);
                } else {
                    paint_cover_px(&mut row[0], src[row_off + sx0], bg, fade_u8);
                    paint_cover_px(&mut row[1], src[row_off + sx1], bg, fade_u8);
                }
            } else {
                for x in x_from..x_to {
                    let px = src[row_off + sample_sx(x)];
                    paint_cover_px(&mut canvas.out[y * canvas.width + x], px, bg, fade_u8);
                }
            }
        }
    }

    // Reflection strip (bottom 40% of visible image, starting 2px below visible bottom).
    if has_reflection && r_bottom > r_top {
        let refl_rows = ((src_h as f32 * REFLECTION).ceil() as usize).min(last_row + 1);
        if refl_rows > 0 {
            let ry_from = r_top.floor().max(0.0) as usize;
            let ry_to = (r_bottom.ceil() as usize).min(canvas.height);
            let inv_rh = 1.0 / (r_bottom - r_top);
            let refl_f = refl_rows as f32;
            let max_r = refl_rows - 1;
            for y in ry_from..ry_to {
                let t = ((y as f32 + 0.5 - r_top) * inv_rh).clamp(0.0, 1.0);
                let refl_a = canvas.lut[(t * 255.0) as usize] as u32;
                if refl_a == 0 {
                    continue;
                }
                let r = ((t * refl_f) as usize).min(max_r);
                let src_y = last_row - r;
                let row_off = src_y * src_w;
                let bg = canvas.row_bg[y];
                if let Some(sx) = single_sx {
                    paint_refl_px(&mut canvas.out[y * canvas.width + x_from], src[row_off + sx], refl_a, bg, fade_u8);
                } else if let Some((sx0, sx1)) = pair_sx {
                    let row = &mut canvas.out[y * canvas.width + x_from..y * canvas.width + x_from + 2];
                    if sx0 == sx1 {
                        let px = src[row_off + sx0];
                        paint_refl_px(&mut row[0], px, refl_a, bg, fade_u8);
                        paint_refl_px(&mut row[1], px, refl_a, bg, fade_u8);
                    } else {
                        paint_refl_px(&mut row[0], src[row_off + sx0], refl_a, bg, fade_u8);
                        paint_refl_px(&mut row[1], src[row_off + sx1], refl_a, bg, fade_u8);
                    }
                } else {
                    for x in x_from..x_to {
                        let px = src[row_off + sample_sx(x)];
                        paint_refl_px(&mut canvas.out[y * canvas.width + x], px, refl_a, bg, fade_u8);
                    }
                }
            }
        }
    }
}

#[inline(always)]
fn paint_cover_px(dst: &mut u32, px: u32, bg: u32, fade_u8: u32) {
    let sa = px >> 24;
    if sa == 0 {
        return;
    }
    let c = if fade_u8 > 0 { fade_rgb_keep_alpha(px, bg, fade_u8) } else { px };
    *dst = if sa == 255 { c } else { blend_over_opaque(c, *dst) };
}

#[inline(always)]
fn paint_refl_px(dst: &mut u32, px: u32, refl_a: u32, bg: u32, fade_u8: u32) {
    let sa = div255((px >> 24) * refl_a);
    if sa == 0 {
        return;
    }
    let mut c = (px & 0x00FF_FFFF) | (sa << 24);
    if fade_u8 > 0 {
        c = fade_rgb_keep_alpha(c, bg, fade_u8);
    }
    *dst = blend_over_opaque(c, *dst);
}

/// Exact rounded division by 255 for `0 <= x <= 65025` with no integer division instruction.
#[inline(always)]
fn div255(x: u32) -> u32 {
    ((x + 128) * 257) >> 16
}

/// Linearly interpolates RGB between `top` and `bottom` for row `y` of `0..=denom`, returning opaque `0xFFRRGGBB`.
#[inline(always)]
fn lerp_rgb_opaque(top: u32, bottom: u32, y: usize, denom: usize) -> u32 {
    if denom == 0 {
        return top | 0xFF00_0000;
    }
    let inv = (denom - y) as u64;
    let t = y as u64;
    let d = denom as u64;
    let r = ((((top >> 16) & 0xFF) as u64 * inv + ((bottom >> 16) & 0xFF) as u64 * t + d / 2) / d) as u32;
    let g = ((((top >> 8) & 0xFF) as u64 * inv + ((bottom >> 8) & 0xFF) as u64 * t + d / 2) / d) as u32;
    let b = (((top & 0xFF) as u64 * inv + (bottom & 0xFF) as u64 * t + d / 2) / d) as u32;
    0xFF00_0000 | (r << 16) | (g << 8) | b
}

/// Blends `color`'s RGB toward `back` by `fade_u8` (`0..=255`) while preserving `color`'s alpha.
#[inline(always)]
fn fade_rgb_keep_alpha(color: u32, back: u32, fade_u8: u32) -> u32 {
    let inv = 255 - fade_u8;
    let rb = (color & 0x00FF_00FF) * inv + (back & 0x00FF_00FF) * fade_u8 + 0x0080_0080;
    let rb = ((rb + ((rb >> 8) & 0x00FF_00FF)) >> 8) & 0x00FF_00FF;
    let g = (((color >> 8) & 0xFF) * inv + ((back >> 8) & 0xFF) * fade_u8 + 128) * 257;
    (color & 0xFF00_0000) | rb | ((g >> 8) & 0x0000_FF00)
}

/// Fast straight-alpha `src` over opaque `dst` (`0xFFRRGGBB`), producing opaque `0xFFRRGGBB`.
#[inline(always)]
fn blend_over_opaque(src: u32, dst: u32) -> u32 {
    let sa = src >> 24;
    if sa == 255 {
        return src;
    }
    if sa == 0 {
        return dst;
    }
    let inv = 255 - sa;
    let rb = (src & 0x00FF_00FF) * sa + (dst & 0x00FF_00FF) * inv + 0x0080_0080;
    let rb = ((rb + ((rb >> 8) & 0x00FF_00FF)) >> 8) & 0x00FF_00FF;
    let g = (((src >> 8) & 0xFF) * sa + ((dst >> 8) & 0xFF) * inv + 128) * 257;
    0xFF00_0000 | rb | ((g >> 8) & 0x0000_FF00)
}

/// The strips `step` wide that make `left..right`. Counted, not added up.
fn strips(left: f32, right: f32, step: f32) -> impl Iterator<Item = (f32, f32)> {
    let sound = left.is_finite() && right.is_finite() && step > 0. && right > left;
    let (first, last) = if sound { ((left / step).floor() as i64 - 1, (right / step).ceil() as i64 + 1) } else { (0, 0) };
    (first..last).filter_map(move |k| {
        let (x0, x1) = ((k as f32 * step).max(left), ((k + 1) as f32 * step).min(right));
        (x1 > x0).then_some((x0, x1))
    })
}

/// Returns `(index, left, top_most, right, bottom)` for all visible covers, ordered
/// farthest-to-closest so reverse iteration checks the frontmost cover first.
pub fn hit_boxes(covers: &[CoverRef<'_>], pos: f32, width: f32, height: f32) -> Vec<(usize, f32, f32, f32, f32)> {
    if width <= 0.0 || height <= 0.0 {
        return Vec::new();
    }
    let size = (height * 0.58).min(width * 0.3).max(40.);
    let horizon = height * 0.4;
    let camera = size * 2.4;
    let mut order: Vec<usize> = (0..covers.len()).collect();
    order.sort_by(|&a, &b| {
        (covers[b].index as f32 - pos)
            .abs()
            .total_cmp(&(covers[a].index as f32 - pos).abs())
    });
    order
        .into_iter()
        .filter_map(|i| {
            let c = &covers[i];
            let shape = Shape::new(c, pos, size, width * 0.5, camera, width)?;
            let (l, t, r, b) = shape.hit_rect(horizon, width)?;
            Some((c.index, l, t, r, b))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pick_cover(boxes: &[(usize, f32, f32, f32, f32)], x: f32, y: f32) -> Option<usize> {
        boxes
            .iter()
            .rev()
            .find(|&&(_, l, t, r, b)| x >= l && x <= r && y >= t && y <= b)
            .map(|&(idx, ..)| idx)
    }

    #[test]
    fn strips_cover_the_range_and_end() {
        let made: Vec<_> = strips(1.3, 10.2, 2.).collect();
        assert!(!made.is_empty());
        assert!(made.first().unwrap().0 <= 1.3 + f32::EPSILON);
        assert!((made.last().unwrap().1 - 10.2).abs() < 0.01);
        for pair in made.windows(2) {
            assert!((pair[0].1 - pair[1].0).abs() < 0.01);
        }
    }

    #[test]
    fn covers_aside_turn_and_space_out() {
        let mid = placement(0., 100.);
        let side = placement(1., 100.);
        let far = placement(3., 100.);
        assert_eq!(mid.x, 0.);
        assert!(side.x > 0. && far.x > side.x);
        assert!(side.angle.abs() > 1.);
    }

    #[test]
    fn reflection_samples_only_bottom_40_percent() {
        // Top 60 rows = bright red, bottom 40 rows = bright blue.
        let (cw, ch) = (20, 100);
        let mut px = vec![0xFFFF_0000u32; cw * ch];
        for y in 60..ch {
            for x in 0..cw {
                px[y * cw + x] = 0xFF00_00FF;
            }
        }
        let cover = CoverRef::from_u32(0, cw, ch, &px, false);
        let (w, h) = (400, 300);
        let bg = 0xFF00_0000;
        let mut out = Vec::new();
        paint_into(&mut out, w, h, bg, bg, &[cover], 0.0);

        let size = (h as f32 * 0.58).min(w as f32 * 0.3).max(40.0);
        let horizon = h as f32 * 0.4;
        let floor_y = (horizon + size * 0.5) as usize;
        // Reflection starts 2px below the cover floor.
        let refl_start = floor_y + 4;
        let refl_end = (floor_y as f32 + size * 0.35) as usize;
        let cx = w / 2;
        let mut saw_blue = false;
        for y in refl_start..refl_end {
            let p = out[y * w + cx];
            let r = (p >> 16) & 0xFF;
            let b = p & 0xFF;
            assert_eq!(p >> 24, 255, "output must be opaque");
            assert_eq!(r, 0, "reflection at y={y} must not contain red from top 60%");
            if b > 10 {
                saw_blue = true;
            }
        }
        assert!(saw_blue, "reflection should show blue from bottom 40%");
    }

    #[test]
    fn icon_margin_trimming_sits_on_floor_with_gap() {
        // 40x100 icon: rows 0..70 green, rows 70..100 transparent (30% bottom margin).
        let (cw, ch) = (40, 100);
        let mut px = vec![0x0000_0000u32; cw * ch];
        for y in 0..70 {
            for x in 0..cw {
                px[y * cw + x] = 0xFF00_FF00;
            }
        }
        let cover = CoverRef::from_u32(0, cw, ch, &px, true);
        let (last_row, margin, has_refl) = resolve_vertical_metrics(&cover);
        assert_eq!(last_row, 69);
        assert!((margin - 0.30).abs() < 1e-4);
        assert!(has_refl);
        assert!(!pixels_all_opaque(&px, cw * ch));

        let (w, h) = (400, 300);
        let bg = 0xFF00_0000;
        let mut out = Vec::new();
        paint_into(&mut out, w, h, bg, bg, &[cover], 0.0);

        let size = (h as f32 * 0.58).min(w as f32 * 0.3).max(40.0);
        let horizon = h as f32 * 0.4;
        let floor_y = (horizon + size * 0.5).floor() as usize;
        let cx = w / 2;

        // Just above the floor should be bright green (the icon's visible bottom shifted down to the floor).
        let above = out[(floor_y - 2) * w + cx];
        assert!(((above >> 8) & 0xFF) > 200, "icon visible bottom should sit on the floor, got {above:#010x}");

        // 1px below floor (inside the 2px gap) should be pure background.
        let gap = out[(floor_y + 1) * w + cx];
        assert_eq!(gap, bg, "2px gap between icon and reflection should be background");

        // Just below the 2px gap should show the faded green reflection.
        let refl = out[(floor_y + 4) * w + cx];
        let g = (refl >> 8) & 0xFF;
        assert!(g > 30 && g < 150, "reflection should start right after the 2px gap, got {refl:#010x}");
    }

    #[test]
    fn opaque_occlusion_only_blocks_when_opaque_and_not_icon() {
        // Cover 2 (behind) is bright green; cover 1 (closer to center) is transparent (alpha = 0)
        // in its middle. When cover 1 is non-opaque, cover 2 must show through!
        let (cw, ch) = (64, 64);
        let green = vec![0xFF00_FF00u32; cw * ch];
        let mut hollow = vec![0xFFFF_0000u32; cw * ch];
        for y in 16..48 {
            for x in 16..48 {
                hollow[y * cw + x] = 0x0000_0000;
            }
        }
        let c1_trans = CoverRef::from_u32(1, cw, ch, &hollow, false);
        let c2 = CoverRef::from_u32(2, cw, ch, &green, false);

        let (w, h) = (600, 300);
        let bg = 0xFF00_0000;
        let mut out = Vec::new();
        paint_into(&mut out, w, h, bg, bg, &[c1_trans, c2], 0.0);

        // Find pixels where cover 2's green shows through cover 1's transparent hole.
        let green_pixels = out.iter().filter(|&&p| ((p >> 8) & 0xFF) > 80 && ((p >> 16) & 0xFF) < 20).count();
        assert!(green_pixels > 20, "cover behind transparent cover should remain visible");

        // Now make cover 1 fully opaque: pixels behind cover 1 must be occluded/covered.
        let red_opaque = vec![0xFFFF_0000u32; cw * ch];
        let c1_opaque = CoverRef::from_u32(1, cw, ch, &red_opaque, false);
        let mut out_opaque = Vec::new();
        paint_into(&mut out_opaque, w, h, bg, bg, &[c1_opaque, c2], 0.0);

        // Cover 1's bounding span should have zero green pixels (occluded by cover 1).
        let size = (h as f32 * 0.58).min(w as f32 * 0.3).max(40.0);
        let s1 = Shape::new(&c1_opaque, 0.0, size, w as f32 * 0.5, size * 2.4, w as f32).unwrap();
        let x0 = s1.left.ceil().max(0.0) as usize + 2;
        let x1 = (s1.right.floor() as usize).min(w).saturating_sub(2);
        let y_mid = (h as f32 * 0.4) as usize;
        for x in x0..x1 {
            let p = out_opaque[y_mid * w + x];
            assert_eq!((p >> 8) & 0xFF, 0, "opaque cover 1 should hide cover 2 at x={x}");
        }
    }

    #[test]
    fn gradient_background_and_opaque_output() {
        let (cw, ch) = (16, 16);
        let blue = vec![0xFF00_00FFu32; cw * ch];
        let cover = CoverRef::from_u32(0, cw, ch, &blue, false);
        let (w, h) = (200, 100);
        let mut out = Vec::new();
        paint_into(&mut out, w, h, 0xFF10_2030, 0xFF50_6070, &[cover], 0.0);

        assert!(out.iter().all(|&p| (p >> 24) == 255));
        // Top-left and bottom-left corners (outside cover) match gradient endpoints.
        assert_eq!(out[0], 0xFF10_2030);
        assert_eq!(out[(h - 1) * w], 0xFF50_6070);
        // Center pixel of cover is pure blue.
        let center_y = (h as f32 * 0.4) as usize;
        assert_eq!(out[center_y * w + w / 2], 0xFF00_00FF);
    }

    #[test]
    fn hit_boxes_prefers_closest_cover_and_uses_top_most() {
        let px = vec![0xFFFF_FFFFu32; 64 * 64];
        let covers: Vec<CoverRef<'_>> = (0..5).map(|i| CoverRef::from_u32(i, 64, 64, &px, false)).collect();
        let (w, h) = (800.0, 400.0);

        let boxes = hit_boxes(&covers, 2.0, w, h);
        // At pos = 2.0, center of viewport hits cover 2 even if side covers overlap near it.
        assert_eq!(pick_cover(&boxes, w * 0.5, h * 0.4), Some(2));

        // Verify angled cover's top_most is higher (smaller y) than center-scale top.
        let &(_, l, top_most, r, _b) = boxes.iter().find(|&&(i, ..)| i == 3).unwrap();
        let size = (h * 0.58).min(w * 0.3).max(40.0);
        let horizon = h * 0.4;
        let shape = Shape::new(&covers[3], 2.0, size, w * 0.5, size * 2.4, w).unwrap();
        let old_center_top = horizon + shape.top * shape.projection.scale(0.0);
        assert!(
            top_most < old_center_top - 1.0,
            "angled cover top_most ({top_most}) should be above center-scale top ({old_center_top})"
        );

        // Where covers 3 and 4 overlap, cover 3 (closer to pos=2) must win even if covers are passed reversed.
        let reversed: Vec<CoverRef<'_>> = covers.iter().rev().copied().collect();
        let rev_boxes = hit_boxes(&reversed, 2.0, w, h);
        let hit_x = (l + r) * 0.5;
        let hit_y = horizon;
        assert_eq!(pick_cover(&rev_boxes, hit_x, hit_y), Some(3));
    }

    #[test]
    fn glide_step_matches_exponential_decay_and_snaps() {
        // After dt = GLIDE, covers 1 - e^-1 (~63.21%) of the distance.
        let after_one = glide_step(0.0, 10.0, GLIDE);
        let expected = 10.0 * (1.0 - (-1.0f32).exp());
        assert!((after_one - expected).abs() < 1e-4, "got {after_one}, expected {expected}");

        // Zero or negative dt leaves position unchanged.
        assert_eq!(glide_step(3.5, 10.0, 0.0), 3.5);
        assert_eq!(glide_step(3.5, 10.0, -0.1), 3.5);

        // Snaps directly to target once within 0.002.
        assert_eq!(glide_step(9.999, 10.0, 0.016), 10.0);
    }

    #[test]
    fn fling_tracker_uses_120ms_window_and_0_3_scale() {
        let mut tracker = FlingTracker::new();
        let t0 = Instant::now();
        // Old sample outside 120ms window: should be evicted when newer samples arrive.
        tracker.record_at(t0, 0.0);
        tracker.record_at(t0 + Duration::from_millis(100), 1.0);
        tracker.record_at(t0 + Duration::from_millis(200), 5.0);
        // Window now holds (t0+100ms, 1.0) and (t0+200ms, 5.0): velocity = 4.0 / 0.1s = 40 covers/s.
        let vel = tracker.velocity();
        assert!((vel - 40.0).abs() < 0.1, "expected ~40 covers/s, got {vel}");
        let delta = tracker.fling_delta();
        assert!((delta - 12.0).abs() < 0.05, "expected ~12.0 covers, got {delta}");

        tracker.clear();
        assert_eq!(tracker.fling_delta(), 0.0);
    }

    #[test]
    fn fast_blend_matches_exact_div255() {
        for sa in [0u32, 1, 64, 127, 128, 200, 254, 255] {
            for sc in [0u32, 17, 128, 240, 255] {
                for dc in [0u32, 33, 127, 211, 255] {
                    let src = (sa << 24) | (sc << 16) | (sc << 8) | sc;
                    let dst = 0xFF00_0000 | (dc << 16) | (dc << 8) | dc;
                    let fast = blend_over_opaque(src, dst);
                    let expected_c = div255(sc * sa + dc * (255 - sa));
                    let expected = 0xFF00_0000 | (expected_c << 16) | (expected_c << 8) | expected_c;
                    assert_eq!(fast, expected, "sa={sa}, sc={sc}, dc={dc}");
                }
            }
        }
        // Distinct R, G, B, A channels in fade_rgb_keep_alpha
        let faded = fade_rgb_keep_alpha(0x80FF_8020, 0xFF10_20F0, 128);
        assert_eq!(faded >> 24, 0x80, "alpha must be preserved");
        assert_eq!((faded >> 16) & 0xFF, div255(0xFF * 127 + 0x10 * 128));
        assert_eq!((faded >> 8) & 0xFF, div255(0x80 * 127 + 0x20 * 128));
        assert_eq!(faded & 0xFF, div255(0x20 * 127 + 0xF0 * 128));
    }

    #[test]
    fn viewport_edge_fade_dims_outer_covers_toward_background() {
        let white = vec![0xFFFF_FFFFu32; 32 * 32];
        let (w, h) = (800, 300);
        let bg = 0xFF00_0000;
        let size = (h as f32 * 0.58).min(w as f32 * 0.3).max(40.0);
        let y_mid = (h as f32 * 0.4) as usize;

        // Render cover at d = 1 (inside 30% core), d = 12 (strong edge fade), and d = 16 (fully faded).
        let near = CoverRef::from_u32(1, 32, 32, &white, false);
        let far = CoverRef::from_u32(12, 32, 32, &white, false);
        let outer = CoverRef::from_u32(16, 32, 32, &white, false);
        let mut out_near = Vec::new();
        let mut out_far = Vec::new();
        let mut out_outer = Vec::new();
        paint_into(&mut out_near, w, h, bg, bg, &[near], 0.0);
        paint_into(&mut out_far, w, h, bg, bg, &[far], 0.0);
        paint_into(&mut out_outer, w, h, bg, bg, &[outer], 0.0);

        let s_near = Shape::new(&near, 0.0, size, w as f32 * 0.5, size * 2.4, w as f32).unwrap();
        let s_far = Shape::new(&far, 0.0, size, w as f32 * 0.5, size * 2.4, w as f32).unwrap();
        let s_outer = Shape::new(&outer, 0.0, size, w as f32 * 0.5, size * 2.4, w as f32).unwrap();
        let x_near = ((s_near.left + s_near.right) * 0.5) as usize;
        let x_far = ((s_far.left + s_far.right) * 0.5) as usize;
        let x_outer = ((s_outer.left + s_outer.right) * 0.5).min((w - 1) as f32) as usize;

        let lum_near = out_near[y_mid * w + x_near] & 0xFF;
        let lum_far = out_far[y_mid * w + x_far] & 0xFF;
        let lum_outer = out_outer[y_mid * w + x_outer] & 0xFF;
        assert!(lum_near > 150, "near side cover should remain bright, got {lum_near}");
        assert!(lum_far < lum_near / 2, "far edge cover ({lum_far}) should fade strongly vs near ({lum_near})");
        assert_eq!(lum_outer, 0, "cover past viewport fade edge should dissolve into background");
    }
}
