//! GPU helpers for the hardware video path. The Media Engine keeps the picture's aspect ratio when it
//! copies a frame, so Stretch and the blurred background go through a texture: the frame is copied
//! into it, then Direct2D draws that texture scaled (linear) onto the backbuffer.
use crate::gfx::Gfx;
use windows::core::*;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGISurface};

pub struct Aux { dc: ID2D1DeviceContext, tex: Option<((u32, u32), ID3D11Texture2D)> }

/// The target is premultiplied like the backbuffer; the source ignores its alpha byte (a video frame is opaque,
/// and the Media Engine does not promise 255 there).
fn props(target: bool) -> D2D1_BITMAP_PROPERTIES1 {
    D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: if target { D2D1_ALPHA_MODE_PREMULTIPLIED } else { D2D1_ALPHA_MODE_IGNORE } },
        dpiX: 96.0, dpiY: 96.0,
        bitmapOptions: if target { D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW } else { D2D1_BITMAP_OPTIONS_NONE },
        ..Default::default()
    }
}

impl Aux {
    pub fn new(gfx: &Gfx) -> Result<Aux> {
        unsafe {
            let factory: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let dev = factory.CreateDevice(&gfx.device.cast::<IDXGIDevice>()?)?;
            let dc = dev.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            dc.SetUnitMode(D2D1_UNIT_MODE_PIXELS);
            Ok(Aux { dc, tex: None })
        }
    }

    /// A render-target texture of `size` (kept while the size stays the same).
    pub fn texture(&mut self, gfx: &Gfx, size: (u32, u32)) -> Result<ID3D11Texture2D> {
        if let Some((s, t)) = &self.tex { if *s == size { return Ok(t.clone()); } }
        let desc = D3D11_TEXTURE2D_DESC { Width: size.0.max(1), Height: size.1.max(1), MipLevels: 1, ArraySize: 1, Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32, ..Default::default() };
        let mut t = None;
        unsafe { gfx.device.CreateTexture2D(&desc, None, Some(&mut t))?; }
        let t = t.ok_or_else(|| Error::from(windows::Win32::Foundation::E_FAIL))?;
        self.tex = Some((size, t.clone()));
        Ok(t)
    }

    /// Draw all of `src` stretched over `dst` of `target` (linear filter); the rest of `target` is left alone.
    pub fn draw(&self, src: &ID3D11Texture2D, target: &ID3D11Texture2D, dst: RECT) -> Result<()> {
        unsafe {
            let from = self.dc.CreateBitmapFromDxgiSurface(&src.cast::<IDXGISurface>()?, Some(&props(false)))?;
            let to = self.dc.CreateBitmapFromDxgiSurface(&target.cast::<IDXGISurface>()?, Some(&props(true)))?;
            self.dc.SetTarget(&to);
            self.dc.BeginDraw();
            let r = D2D_RECT_F { left: dst.left as f32, top: dst.top as f32, right: dst.right as f32, bottom: dst.bottom as f32 };
            self.dc.DrawBitmap(&from, Some(&r), 1.0, D2D1_INTERPOLATION_MODE_LINEAR, None, None);
            let end = self.dc.EndDraw(None, None);
            self.dc.SetTarget(None); // let the swapchain release its buffers on rebuild
            end
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

    fn texture(gfx: &Gfx, w: u32, h: u32, init: Option<&[u8]>) -> ID3D11Texture2D {
        let desc = D3D11_TEXTURE2D_DESC { Width: w, Height: h, MipLevels: 1, ArraySize: 1, Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32, ..Default::default() };
        let data = init.map(|b| D3D11_SUBRESOURCE_DATA { pSysMem: b.as_ptr() as _, SysMemPitch: w * 4, SysMemSlicePitch: 0 });
        let mut t = None;
        unsafe { gfx.device.CreateTexture2D(&desc, data.as_ref().map(|d| d as *const _), Some(&mut t)).unwrap(); }
        t.unwrap()
    }

    fn read(gfx: &Gfx, t: &ID3D11Texture2D, w: u32, h: u32) -> Vec<u8> {
        unsafe {
            let mut d = D3D11_TEXTURE2D_DESC::default();
            t.GetDesc(&mut d);
            let sd = D3D11_TEXTURE2D_DESC { Usage: D3D11_USAGE_STAGING, BindFlags: 0, CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32, ..d };
            let mut st = None;
            gfx.device.CreateTexture2D(&sd, None, Some(&mut st)).unwrap();
            let st = st.unwrap();
            gfx.ctx.CopyResource(&st, t);
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            gfx.ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut map)).unwrap();
            let mut out = Vec::new();
            for y in 0..h as usize {
                out.extend_from_slice(std::slice::from_raw_parts((map.pData as *const u8).add(y * map.RowPitch as usize), w as usize * 4));
            }
            gfx.ctx.Unmap(&st, 0);
            out
        }
    }

    /// The Direct2D stretch that Stretch and the blurred background rely on, run offscreen: a 4 x 2 picture
    /// (left half red, right half blue, alpha byte 0 as a video frame may deliver it) is stretched over the middle of an 8 x 8 target that is cleared green.
    #[test]
    fn stretch_draw_scales_a_texture_onto_a_target() {
        unsafe { let _ = CoInitializeEx(None, COINIT_MULTITHREADED); }
        let gfx = Gfx::new().expect("d3d device");
        let red = [0u8, 0, 255, 0];
        let blue = [255u8, 0, 0, 0];
        let src: Vec<u8> = (0..8).flat_map(|i| if i % 4 < 2 { red } else { blue }).collect();
        let src = texture(&gfx, 4, 2, Some(&src));
        let target = texture(&gfx, 8, 8, None);
        unsafe {
            let mut rtv = None;
            gfx.device.CreateRenderTargetView(&target, None, Some(&mut rtv)).unwrap();
            gfx.ctx.ClearRenderTargetView(&rtv.unwrap(), &[0.0, 0.8, 0.0, 1.0]);
        }
        let mut aux = Aux::new(&gfx).expect("d2d");
        aux.draw(&src, &target, RECT { left: 0, top: 2, right: 8, bottom: 6 }).expect("draw");
        let px = read(&gfx, &target, 8, 8);
        let at = |x: usize, y: usize| { let i = (y * 8 + x) * 4; [px[i + 2], px[i + 1], px[i]] };
        assert_eq!(at(4, 0), [0, 204, 0], "outside the destination rectangle the target is untouched");
        assert_eq!(at(4, 7), [0, 204, 0]);
        assert_eq!(at(1, 3), [255, 0, 0], "left half of the stretched picture is red");
        assert_eq!(at(6, 4), [0, 0, 255], "right half is blue");
        // a texture of any size comes from the cache while the size repeats
        let a = aux.texture(&gfx, (16, 9)).unwrap();
        let b = aux.texture(&gfx, (16, 9)).unwrap();
        assert!(a.as_raw() == b.as_raw());
    }
}
