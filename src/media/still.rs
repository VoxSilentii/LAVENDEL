//! Still images: WIC decodes and scales once on the CPU into a buffer-sized BGRA image (background,
//! then every placement of the picture), which is copied to the backbuffer in one go.
use super::fit::{cover_rect, layout, needs_bg, FitOpts};
use crate::gfx::Gfx;
use crate::surface::Surface;
use std::path::Path;
use windows::core::*;
use windows::Win32::Foundation::{GENERIC_READ, RECT};
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::*;

/// A blurred background is the picture shrunk by this much and scaled back up.
const BLUR_DOWN: i32 = 32;

pub fn draw(gfx: &Gfx, s: &Surface, path: &Path, o: &FitOpts) -> Result<()> {
    let px = compose(path, s.size, o)?;
    // the caller presents (after keeping a copy for the frog)
    s.blit(gfx, RECT { left: 0, top: 0, right: s.size.0, bottom: s.size.1 }, &px, s.size.0 as u32 * 4)
}

/// The finished `size.0 x size.1` BGRA image of `path` under the fit options.
pub fn compose(path: &Path, size: (i32, i32), o: &FitOpts) -> Result<Vec<u8>> {
    unsafe {
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let dec = wic.CreateDecoderFromFilename(&HSTRING::from(path.as_os_str()), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)?;
        let frame = dec.GetFrame(0)?;
        let conv = wic.CreateFormatConverter()?;
        conv.Initialize(&frame, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)?;
        let (mut w, mut h) = (0u32, 0u32);
        conv.GetSize(&mut w, &mut h)?;
        let (bw, bh) = (size.0.max(1) as usize, size.1.max(1) as usize);
        let mut buf = vec![0u8; bw * bh * 4];
        for px in buf.chunks_exact_mut(4) { px.copy_from_slice(&[o.bg[2], o.bg[1], o.bg[0], 255]); }
        if needs_bg(o) && o.blur { blur_bg(&wic, &conv, (w, h), size, &mut buf)?; }
        // one scaler per picture size (every tile has the same size)
        let mut cache: Option<((u32, u32), IWICBitmapScaler)> = None;
        for p in layout((w, h), size, o) {
            let full = ((p.full.right - p.full.left) as u32, (p.full.bottom - p.full.top) as u32);
            if cache.as_ref().map(|c| c.0) != Some(full) {
                let sc = wic.CreateBitmapScaler()?;
                sc.Initialize(&conv, full.0, full.1, WICBitmapInterpolationModeHighQualityCubic)?;
                cache = Some((full, sc));
            }
            let (vw, vh) = ((p.dst.right - p.dst.left) as usize, (p.dst.bottom - p.dst.top) as usize);
            let crop = WICRect { X: p.dst.left - p.full.left, Y: p.dst.top - p.full.top, Width: vw as i32, Height: vh as i32 };
            let mut part = vec![0u8; vw * vh * 4];
            cache.as_ref().unwrap().1.CopyPixels(&crop, (vw * 4) as u32, &mut part)?;
            paste(&mut buf, bw, &part, vw, p.dst.left as usize, p.dst.top as usize);
        }
        Ok(buf)
    }
}

/// The picture covering the buffer, shrunk and enlarged again: a cheap blur that needs no shader.
unsafe fn blur_bg(wic: &IWICImagingFactory, conv: &IWICFormatConverter, src: (u32, u32), size: (i32, i32), buf: &mut [u8]) -> Result<()> {
    let r = cover_rect(src, size);
    let (cw, ch) = ((r.right - r.left).max(1), (r.bottom - r.top).max(1));
    let down = wic.CreateBitmapScaler()?;
    down.Initialize(conv, (cw / BLUR_DOWN).max(2) as u32, (ch / BLUR_DOWN).max(2) as u32, WICBitmapInterpolationModeFant)?;
    let small = wic.CreateBitmapFromSource(&down, WICBitmapCacheOnLoad)?;
    let up = wic.CreateBitmapScaler()?;
    up.Initialize(&small, cw as u32, ch as u32, WICBitmapInterpolationModeHighQualityCubic)?;
    let v = RECT { left: r.left.max(0), top: r.top.max(0), right: r.right.min(size.0), bottom: r.bottom.min(size.1) };
    let (vw, vh) = ((v.right - v.left).max(0) as usize, (v.bottom - v.top).max(0) as usize);
    if vw == 0 || vh == 0 { return Ok(()); }
    let mut part = vec![0u8; vw * vh * 4];
    up.CopyPixels(&WICRect { X: v.left - r.left, Y: v.top - r.top, Width: vw as i32, Height: vh as i32 }, (vw * 4) as u32, &mut part)?;
    paste(buf, size.0.max(1) as usize, &part, vw, v.left as usize, v.top as usize);
    Ok(())
}

/// Draw premultiplied BGRA `part` (`pw` wide) onto the opaque buffer at (x, y): `out = src + dst * (1 - a)`.
fn paste(buf: &mut [u8], bw: usize, part: &[u8], pw: usize, x: usize, y: usize) {
    for (row, src) in part.chunks_exact(pw * 4).enumerate() {
        let at = ((y + row) * bw + x) * 4;
        for (d, s) in buf[at..at + pw * 4].chunks_exact_mut(4).zip(src.chunks_exact(4)) {
            let inv = 255 - s[3] as u32;
            for c in 0..3 { d[c] = (s[c] as u32 + (d[c] as u32 * inv + 127) / 255).min(255) as u8; }
            d[3] = 255;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Anchor, Fit};

    /// A 24-bit BMP: `px` rows from the top, each a list of (r, g, b).
    fn bmp(rows: &[&[(u8, u8, u8)]]) -> Vec<u8> {
        let (w, h) = (rows[0].len(), rows.len());
        let stride = (w * 3).div_ceil(4) * 4;
        let mut v = Vec::new();
        v.extend(b"BM");
        v.extend(((54 + stride * h) as u32).to_le_bytes());
        v.extend([0u8; 4]);
        v.extend(54u32.to_le_bytes());
        v.extend(40u32.to_le_bytes());
        v.extend((w as i32).to_le_bytes());
        v.extend((h as i32).to_le_bytes());
        v.extend(1u16.to_le_bytes());
        v.extend(24u16.to_le_bytes());
        v.extend([0u8; 24]);
        for row in rows.iter().rev() {
            let mut line: Vec<u8> = row.iter().flat_map(|&(r, g, b)| [b, g, r]).collect();
            line.resize(stride, 0);
            v.extend(line);
        }
        v
    }

    const RED: (u8, u8, u8) = (255, 0, 0);
    const BLUE: (u8, u8, u8) = (0, 0, 255);

    /// 4 x 2 picture: the left half red, the right half blue.
    fn picture(name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("njw-still-{name}-{}.bmp", std::process::id()));
        std::fs::write(&p, bmp(&[&[RED, RED, BLUE, BLUE], &[RED, RED, BLUE, BLUE]])).unwrap();
        p
    }
    fn at(buf: &[u8], w: usize, x: usize, y: usize) -> [u8; 3] { let i = (y * w + x) * 4; [buf[i + 2], buf[i + 1], buf[i]] }
    fn com() { unsafe { let _ = CoInitializeEx(None, COINIT_MULTITHREADED); } }

    #[test]
    fn fit_letterboxes_with_the_chosen_colour() {
        com();
        let o = FitOpts { bg: [0, 200, 0], ..FitOpts::plain(Fit::Fit) };
        let b = compose(&picture("fit"), (8, 8), &o).unwrap();
        assert_eq!(b.len(), 8 * 8 * 4);
        assert_eq!(at(&b, 8, 4, 0), [0, 200, 0], "top bar is the background colour");
        assert_eq!(at(&b, 8, 4, 7), [0, 200, 0]);
        assert_eq!(at(&b, 8, 1, 4), [255, 0, 0], "picture: left half red");
        assert_eq!(at(&b, 8, 6, 4), [0, 0, 255], "right half blue");
        // Top anchor pins the picture to the top: the bar moves to the bottom
        let o = FitOpts { anchor: Anchor::Top, bg: [0, 200, 0], ..FitOpts::plain(Fit::Fit) };
        let b = compose(&picture("fit"), (8, 8), &o).unwrap();
        assert_eq!((at(&b, 8, 1, 0), at(&b, 8, 4, 7)), ([255, 0, 0], [0, 200, 0]));
    }

    #[test]
    fn fill_crops_and_stretch_does_not() {
        com();
        let b = compose(&picture("fill"), (8, 8), &FitOpts::plain(Fit::Fill)).unwrap();
        assert_eq!((at(&b, 8, 1, 0), at(&b, 8, 6, 7)), ([255, 0, 0], [0, 0, 255]));
        let b = compose(&picture("fill"), (8, 8), &FitOpts::plain(Fit::Stretch)).unwrap();
        assert_eq!((at(&b, 8, 1, 0), at(&b, 8, 1, 7), at(&b, 8, 6, 3)), ([255, 0, 0], [255, 0, 0], [0, 0, 255]));
        // zoomed in on the left (anchor Left): only red is left on screen
        let o = FitOpts { anchor: Anchor::Left, zoom: 300, ..FitOpts::plain(Fit::Fill) };
        let b = compose(&picture("fill"), (8, 8), &o).unwrap();
        assert_eq!((at(&b, 8, 0, 0), at(&b, 8, 7, 7)), ([255, 0, 0], [255, 0, 0]));
    }

    #[test]
    fn center_keeps_actual_size_and_tile_repeats() {
        com();
        let o = FitOpts { bg: [9, 9, 9], ..FitOpts::plain(Fit::Center) };
        let b = compose(&picture("center"), (8, 8), &o).unwrap();
        assert_eq!((at(&b, 8, 0, 0), at(&b, 8, 2, 3), at(&b, 8, 5, 3)), ([9, 9, 9], [255, 0, 0], [0, 0, 255]));
        let o = FitOpts { anchor: Anchor::TopLeft, ..FitOpts::plain(Fit::Tile) };
        let b = compose(&picture("center"), (8, 8), &o).unwrap();
        // 4 x 2 tiles from the top left: red at x 0-1 and 4-5, blue at 2-3 and 6-7, every 2 rows
        assert_eq!((at(&b, 8, 0, 0), at(&b, 8, 3, 1), at(&b, 8, 4, 2), at(&b, 8, 7, 7)), ([255, 0, 0], [0, 0, 255], [255, 0, 0], [0, 0, 255]));
    }

    #[test]
    fn blurred_background_is_made_of_the_picture_not_the_colour() {
        com();
        let o = FitOpts { bg: [0, 200, 0], blur: true, ..FitOpts::plain(Fit::Fit) };
        let b = compose(&picture("blur"), (64, 64), &o).unwrap();
        let top = at(&b, 64, 2, 1);
        assert_ne!(top, [0, 200, 0], "the colour is not used when blurring");
        assert!(top[0] > 150 && top[2] < 100, "the left of the bar takes the picture's red: {top:?}");
        let right = at(&b, 64, 61, 1);
        assert!(right[2] > 150 && right[0] < 100, "and the right takes its blue: {right:?}");
        assert_eq!(at(&b, 64, 8, 32), [255, 0, 0], "the sharp picture still sits on top");
    }

    #[test]
    fn transparent_pixels_show_the_background() {
        let mut buf = vec![0u8; 2 * 1 * 4];
        for p in buf.chunks_exact_mut(4) { p.copy_from_slice(&[10, 20, 30, 255]); }
        paste(&mut buf, 2, &[0, 0, 0, 0, 50, 50, 50, 255], 2, 0, 0);
        assert_eq!(&buf, &[10, 20, 30, 255, 50, 50, 50, 255]);
    }
}
