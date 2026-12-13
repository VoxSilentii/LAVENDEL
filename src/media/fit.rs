//! Where a picture or a video frame lands on a screen, for every fit mode. Pure maths (no GPU, no COM):
//! the renderers (still, hardware video, software video) all draw the placements this returns.
use crate::config::{Anchor, Fit, ScreenCfg};
use windows::Win32::Foundation::RECT;

/// This monitor's part of the whole desktop, in buffer pixels (Span only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span { pub virt: (i32, i32), pub off: (i32, i32) }

#[derive(Debug, Clone, PartialEq)]
pub struct FitOpts {
    pub fit: Fit,
    pub anchor: Anchor,
    /// Fill only, percent; clamped to 100..=300.
    pub zoom: u32,
    pub bg: [u8; 3],
    pub blur: bool,
    /// Quality render scale: Center and Tile keep "actual size" on screen when the buffer is smaller.
    pub scale: f64,
    pub span: Option<Span>,
}

impl FitOpts {
    #[cfg(test)]
    pub fn plain(fit: Fit) -> FitOpts { FitOpts { fit, anchor: Anchor::Center, zoom: 100, bg: [0; 3], blur: false, scale: 1.0, span: None } }

    pub fn from_cfg(sc: &ScreenCfg, scale: f32, span: Option<Span>) -> FitOpts {
        FitOpts { fit: sc.fit, anchor: sc.anchor, zoom: sc.zoom, bg: parse_hex(&sc.bg), blur: sc.blur, scale: scale as f64, span }
    }
}

/// A monitor's slice of the desktop in buffer pixels: `mon` and `origin` are in virtual-screen pixels, `virt` is the
/// whole virtual screen's size, `scale` the quality render scale (the buffer is the monitor times it).
pub fn span_for(mon: RECT, origin: (i32, i32), virt: (i32, i32), scale: f32) -> Span {
    let k = |v: i32| (v as f32 * scale).round() as i32;
    Span { virt: (k(virt.0).max(1), k(virt.1).max(1)), off: (k(mon.left - origin.0), k(mon.top - origin.1)) }
}

/// `#rrggbb` (the `#` is optional); anything else is black.
pub fn parse_hex(s: &str) -> [u8; 3] {
    let t = s.trim().trim_start_matches('#');
    if t.len() != 6 || !t.is_ascii() { return [0; 3]; }
    let v = |i: usize| u8::from_str_radix(&t[i..i + 2], 16).ok();
    match (v(0), v(2), v(4)) { (Some(r), Some(g), Some(b)) => [r, g, b], _ => [0; 3] }
}

/// The part of the picture to show (0..1 of the source: left, top, right, bottom) and where it goes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placed {
    /// The whole picture's rectangle (may stick out of the buffer).
    pub full: RECT,
    /// The part of it that is inside the buffer.
    pub dst: RECT,
    pub src: [f32; 4],
}

/// The picture, scaled to cover `dst` (zoomed by `zoom` percent), placed by the anchor. May extend past `dst`.
fn cover(src: (u32, u32), dst: (i32, i32), a: Anchor, zoom: u32) -> RECT {
    let (sw, sh) = (src.0.max(1) as f64, src.1.max(1) as f64);
    let k = (dst.0 as f64 / sw).max(dst.1 as f64 / sh) * zoom.clamp(100, 300) as f64 / 100.0;
    place((sw * k, sh * k), dst, a)
}

fn place(size: (f64, f64), dst: (i32, i32), a: Anchor) -> RECT {
    let (w, h) = (size.0.round().max(1.0) as i32, size.1.round().max(1.0) as i32);
    let (ax, ay) = a.xy();
    let (l, t) = (((dst.0 - w) as f64 * ax).trunc() as i32, ((dst.1 - h) as f64 * ay).trunc() as i32);
    RECT { left: l, top: t, right: l + w, bottom: t + h }
}

/// The whole-picture rectangle for the single-rectangle modes (everything but Tile).
pub fn fit_rect(src: (u32, u32), dst: (i32, i32), o: &FitOpts) -> RECT {
    let (sw, sh) = (src.0.max(1) as f64, src.1.max(1) as f64);
    let (dw, dh) = (dst.0 as f64, dst.1 as f64);
    match o.fit {
        Fit::Stretch => RECT { left: 0, top: 0, right: dst.0, bottom: dst.1 },
        Fit::Center | Fit::Tile => place((sw * o.scale, sh * o.scale), dst, o.anchor),
        Fit::Fill => cover(src, dst, o.anchor, o.zoom),
        Fit::Fit => { let k = (dw / sw).min(dh / sh); place((sw * k, sh * k), dst, o.anchor) }
        // one picture over the whole desktop, then this monitor's slice of it
        Fit::Span => match o.span {
            Some(s) => { let r = cover(src, s.virt, Anchor::Center, 100); RECT { left: r.left - s.off.0, top: r.top - s.off.1, right: r.right - s.off.0, bottom: r.bottom - s.off.1 } }
            None => cover(src, dst, Anchor::Center, 100),
        },
    }
}

/// Clip a picture rectangle to the buffer: the part of the source to show and where it goes.
pub fn clip(full: RECT, dst: (i32, i32)) -> Option<Placed> {
    let v = RECT { left: full.left.max(0), top: full.top.max(0), right: full.right.min(dst.0), bottom: full.bottom.min(dst.1) };
    let (fw, fh) = ((full.right - full.left) as f32, (full.bottom - full.top) as f32);
    if v.right <= v.left || v.bottom <= v.top || fw <= 0.0 || fh <= 0.0 { return None; }
    let src = [(v.left - full.left) as f32 / fw, (v.top - full.top) as f32 / fh, (v.right - full.left) as f32 / fw, (v.bottom - full.top) as f32 / fh];
    Some(Placed { full, dst: v, src })
}

/// Tiles never get smaller than 1/8 of the screen, so a tiny picture costs at most 9 × 9 draws a frame.
const MAX_TILES_ACROSS: f64 = 8.0;

fn tile_rects(src: (u32, u32), dst: (i32, i32), o: &FitOpts) -> Vec<RECT> {
    let (sw, sh) = (src.0.max(1) as f64, src.1.max(1) as f64);
    let k = o.scale.max(dst.0 as f64 / MAX_TILES_ACROSS / sw).max(dst.1 as f64 / MAX_TILES_ACROSS / sh);
    let (tw, th) = ((sw * k).round().max(1.0) as i32, (sh * k).round().max(1.0) as i32);
    let (ax, ay) = o.anchor.xy();
    // the anchored tile sits at the anchor point of the buffer; the grid repeats from there
    let (ox, oy) = (((dst.0 - tw) as f64 * ax).trunc() as i32, ((dst.1 - th) as f64 * ay).trunc() as i32);
    let (x0, y0) = (-((-ox).rem_euclid(tw)), -((-oy).rem_euclid(th)));
    let mut v = Vec::new();
    let mut y = y0;
    while y < dst.1 {
        let mut x = x0;
        while x < dst.0 { v.push(RECT { left: x, top: y, right: x + tw, bottom: y + th }); x += tw; }
        y += th;
    }
    v
}

/// Everything to draw for a `src`-sized picture in a `dst`-sized buffer. Empty for a zero size.
pub fn layout(src: (u32, u32), dst: (i32, i32), o: &FitOpts) -> Vec<Placed> {
    if src.0 == 0 || src.1 == 0 || dst.0 <= 0 || dst.1 <= 0 { return vec![]; }
    if o.fit == Fit::Tile { return tile_rects(src, dst, o).into_iter().filter_map(|r| clip(r, dst)).collect(); }
    clip(fit_rect(src, dst, o), dst).into_iter().collect()
}

/// Fit and Center leave parts of the buffer uncovered: those get the colour or the blurred copy.
pub fn needs_bg(o: &FitOpts) -> bool { matches!(o.fit, Fit::Fit | Fit::Center) }

/// The blurred copy behind a letterboxed picture: the picture covering the buffer.
pub fn cover_rect(src: (u32, u32), dst: (i32, i32)) -> RECT { cover(src, dst, Anchor::Center, 100) }

#[cfg(test)]
mod tests {
    use super::*;
    fn r(l: i32, t: i32, rr: i32, b: i32) -> RECT { RECT { left: l, top: t, right: rr, bottom: b } }
    fn o(fit: Fit) -> FitOpts { FitOpts::plain(fit) }

    #[test]
    fn the_four_old_modes_are_unchanged() {
        assert_eq!(fit_rect((1920, 1080), (1920, 1200), &o(Fit::Fill)), r(-106, 0, 2027, 1200));
        assert_eq!(fit_rect((1920, 1080), (1920, 1200), &o(Fit::Fit)), r(0, 60, 1920, 1140));
        assert_eq!(fit_rect((1920, 1080), (1920, 1200), &o(Fit::Stretch)), r(0, 0, 1920, 1200));
        assert_eq!(fit_rect((1280, 720), (1920, 1200), &o(Fit::Center)), r(320, 240, 1600, 960));
    }

    #[test]
    fn anchor_moves_the_picture() {
        let a = |an| FitOpts { anchor: an, ..o(Fit::Fill) };
        // a wide picture in a 16:10 buffer is cropped left and right: the anchor picks which part stays
        assert_eq!(fit_rect((1920, 1080), (1920, 1200), &a(Anchor::Left)).left, 0);
        assert_eq!(fit_rect((1920, 1080), (1920, 1200), &a(Anchor::Right)).right, 1920);
        assert_eq!(fit_rect((1920, 1080), (1920, 1200), &a(Anchor::TopLeft)), r(0, 0, 2133, 1200));
        // Fit letterboxes top and bottom: Top pins the picture to the top edge, Bottom to the bottom
        let f = |an| FitOpts { anchor: an, ..o(Fit::Fit) };
        assert_eq!(fit_rect((1920, 1080), (1920, 1200), &f(Anchor::Top)), r(0, 0, 1920, 1080));
        assert_eq!(fit_rect((1920, 1080), (1920, 1200), &f(Anchor::Bottom)), r(0, 120, 1920, 1200));
        // Center at actual size
        let c = |an| FitOpts { anchor: an, ..o(Fit::Center) };
        assert_eq!(fit_rect((1280, 720), (1920, 1200), &c(Anchor::BottomRight)), r(640, 480, 1920, 1200));
    }

    #[test]
    fn zoom_grows_fill_only_and_is_clamped() {
        let z = |n| FitOpts { zoom: n, ..o(Fit::Fill) };
        assert_eq!(fit_rect((1000, 1000), (1000, 1000), &z(200)), r(-500, -500, 1500, 1500));
        assert_eq!(fit_rect((1000, 1000), (1000, 1000), &z(0)), r(0, 0, 1000, 1000));
        assert_eq!(fit_rect((1000, 1000), (1000, 1000), &z(9999)), r(-1000, -1000, 2000, 2000));
        let f = FitOpts { zoom: 250, ..o(Fit::Fit) };
        assert_eq!(fit_rect((1000, 500), (1000, 1000), &f), r(0, 250, 1000, 750));
    }

    #[test]
    fn center_keeps_actual_size_at_a_lower_quality_scale() {
        let c = FitOpts { scale: 2.0 / 3.0, ..o(Fit::Center) };
        assert_eq!(fit_rect((900, 600), (1280, 800), &c), r(340, 200, 940, 600));
    }

    #[test]
    fn layout_clips_to_the_buffer_and_maps_the_source() {
        let l = layout((1920, 1080), (1920, 1200), &o(Fit::Fill));
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].dst, r(0, 0, 1920, 1200));
        assert!((l[0].src[0] - 106.0 / 2133.0).abs() < 1e-6 && (l[0].src[2] - 2026.0 / 2133.0).abs() < 1e-6);
        assert_eq!((l[0].src[1], l[0].src[3]), (0.0, 1.0));
        let l = layout((1920, 1080), (1920, 1200), &o(Fit::Fit));
        assert_eq!((l[0].dst, l[0].src), (r(0, 60, 1920, 1140), [0.0, 0.0, 1.0, 1.0]));
        assert_eq!(layout((1920, 1080), (1920, 1200), &o(Fit::Stretch))[0].dst, r(0, 0, 1920, 1200));
    }

    #[test]
    fn degenerate_sizes_give_nothing_instead_of_dividing_by_zero() {
        for fit in [Fit::Fill, Fit::Fit, Fit::Stretch, Fit::Center, Fit::Tile, Fit::Span] {
            assert!(layout((0, 100), (100, 100), &o(fit)).is_empty());
            assert!(layout((100, 0), (100, 100), &o(fit)).is_empty());
            assert!(layout((100, 100), (0, 100), &o(fit)).is_empty());
            assert!(layout((100, 100), (100, -5), &o(fit)).is_empty());
        }
        // a huge picture centred in a small buffer still clips cleanly
        let l = layout((8000, 8000), (100, 100), &o(Fit::Center));
        assert_eq!(l[0].dst, r(0, 0, 100, 100));
        assert!(l[0].src.iter().all(|v| (0.0..=1.0).contains(v)));
    }

    #[test]
    fn tile_repeats_from_the_anchor_and_is_capped() {
        let t = |an, w, h| layout((w, h), (100, 60), &FitOpts { anchor: an, ..o(Fit::Tile) });
        // 40 x 30 tiles from the top left: 3 columns (the last is cut) and 2 rows
        let l = t(Anchor::TopLeft, 40, 30);
        assert_eq!(l.len(), 6);
        assert_eq!(l[0].dst, r(0, 0, 40, 30));
        assert_eq!(l[2].dst, r(80, 0, 100, 30));
        assert!((l[2].src[2] - 0.5).abs() < 1e-6, "the cut tile shows the left half of the picture");
        // anchored in the middle, one whole tile is centred and the grid repeats around it
        let c = t(Anchor::Center, 40, 30);
        assert!(c.iter().any(|p| p.full == r(30, 15, 70, 45)));
        assert!(c.iter().all(|p| p.dst.left >= 0 && p.dst.right <= 100 && p.dst.top >= 0 && p.dst.bottom <= 60));
        // every pixel of the buffer is covered exactly once
        let area: i32 = c.iter().map(|p| (p.dst.right - p.dst.left) * (p.dst.bottom - p.dst.top)).sum();
        assert_eq!(area, 100 * 60);
        // a 1 x 1 picture would be 6000 draws: tiles are never smaller than 1/8 of the buffer
        let tiny = t(Anchor::TopLeft, 1, 1);
        assert!(tiny.len() <= 81, "{} tiles", tiny.len());
    }

    #[test]
    fn span_slices_one_picture_across_monitors() {
        // two 1920 x 1080 screens side by side = a 3840 x 1080 desktop; the picture is 3840 x 1080
        let left = FitOpts { span: Some(Span { virt: (3840, 1080), off: (0, 0) }), ..o(Fit::Span) };
        let right = FitOpts { span: Some(Span { virt: (3840, 1080), off: (1920, 0) }), ..o(Fit::Span) };
        let (l, rr) = (layout((3840, 1080), (1920, 1080), &left), layout((3840, 1080), (1920, 1080), &right));
        assert_eq!((l[0].dst, l[0].src), (r(0, 0, 1920, 1080), [0.0, 0.0, 0.5, 1.0]));
        assert_eq!((rr[0].dst, rr[0].src), (r(0, 0, 1920, 1080), [0.5, 0.0, 1.0, 1.0]));
        // a 16:9 picture over that 32:9 desktop covers it (crops top and bottom); each monitor shows its half
        let l = layout((1920, 1080), (1920, 1080), &left);
        assert_eq!(l[0].full, r(0, -540, 3840, 1620));
        assert!((l[0].src[2] - 0.5).abs() < 1e-6 && (l[0].src[1] - 0.25).abs() < 1e-6 && (l[0].src[3] - 0.75).abs() < 1e-6);
        // a monitor above-left of the primary has a negative offset in virtual space, which the caller turns into off
        let up = FitOpts { span: Some(Span { virt: (1920, 2160), off: (0, 1080) }), ..o(Fit::Span) };
        let u = layout((1920, 2160), (1920, 1080), &up);
        assert_eq!(u[0].src, [0.0, 0.5, 1.0, 1.0]);
        // no span info (a lone monitor, an old caller) falls back to Fill
        assert_eq!(fit_rect((1920, 1080), (1920, 1200), &o(Fit::Span)), fit_rect((1920, 1080), (1920, 1200), &o(Fit::Fill)));
    }

    #[test]
    fn a_monitor_left_of_the_primary_gets_its_own_slice() {
        // the virtual screen starts at x = -1920: the left monitor is the left half, the primary the right half
        let left = span_for(r(-1920, 0, 0, 1080), (-1920, 0), (3840, 1080), 1.0);
        let main = span_for(r(0, 0, 1920, 1080), (-1920, 0), (3840, 1080), 1.0);
        assert_eq!((left.off, main.off, main.virt), ((0, 0), (1920, 0), (3840, 1080)));
        // at the Low quality scale the buffers are 2/3 of the monitor and the slice scales with them
        let low = span_for(r(0, 0, 1920, 1080), (-1920, 0), (3840, 1080), 2.0 / 3.0);
        assert_eq!((low.off, low.virt), ((1280, 0), (2560, 720)));
    }

    #[test]
    fn background_only_where_the_picture_leaves_gaps() {
        assert!(needs_bg(&o(Fit::Fit)) && needs_bg(&o(Fit::Center)));
        assert!(!needs_bg(&o(Fit::Fill)) && !needs_bg(&o(Fit::Stretch)) && !needs_bg(&o(Fit::Tile)) && !needs_bg(&o(Fit::Span)));
        assert_eq!(cover_rect((1920, 1080), (1920, 1200)), r(-106, 0, 2027, 1200));
    }

    #[test]
    fn colours_parse_or_fall_back_to_black() {
        assert_eq!(parse_hex("#ff8000"), [255, 128, 0]);
        assert_eq!(parse_hex("00FF7f"), [0, 255, 127]);
        for bad in ["", "#fff", "red", "#gg0000", "#ff80000", "#ÿ00000"] { assert_eq!(parse_hex(bad), [0, 0, 0], "{bad}"); }
    }
}
