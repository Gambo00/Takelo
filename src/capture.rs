//! Where pictures come from: monitors, windows, image files and text.

use crate::gpu::{Gpu, Image, monitors};
use crate::scene::{Rect, Source};
use crate::system;
use std::time::{Duration, Instant};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, Interface, Result, w};
use windows_numerics::Vector2;

/// A running source. `picture` is what it looks like right now.
pub enum Feed {
    Display(DisplayFeed),
    Window(WindowFeed),
    Still(Image),
    /// Cannot be opened at the moment. Tried again later.
    Broken { since: Instant, reason: String },
}

pub struct Shown<'a> {
    pub image: &'a Image,
    pub opaque: bool,
    pub turns: u32,
    /// For monitors: their place on the desktop, to draw the mouse at the right spot.
    pub desktop: Option<RECT>,
}

impl Shown<'_> {
    pub fn size(&self) -> (f32, f32) {
        let (w, h) = (self.image.w as f32, self.image.h as f32);
        if self.turns % 2 == 1 { (h, w) } else { (w, h) }
    }
}

impl Feed {
    pub fn open(gpu: &Gpu, source: &Source, cursor: bool) -> Feed {
        let r = match source {
            Source::Display { device } => DisplayFeed::open(gpu, device).map(Feed::Display),
            Source::Window { exe, class, title } => match system::find_window(exe, class, title) {
                Some(h) => WindowFeed::open(gpu, h, cursor).map(Feed::Window),
                None => Err(other("The window is not open.")),
            },
            Source::Image { path } => load_image(gpu, path).map(Feed::Still),
            Source::Text { text, colour } => text_image(gpu, text, *colour).map(Feed::Still),
        };
        r.unwrap_or_else(|e| Feed::Broken { since: Instant::now(), reason: e.message().to_string() })
    }

    /// Fetches the newest picture. Returns false when the source is gone and has to be opened again.
    pub fn refresh(&mut self, gpu: &Gpu) -> bool {
        match self {
            Feed::Display(d) => d.refresh(gpu).is_ok(),
            Feed::Window(w) => w.refresh(gpu).is_ok(),
            Feed::Still(_) => true,
            Feed::Broken { since, .. } => since.elapsed() < Duration::from_secs(1),
        }
    }

    pub fn picture(&self) -> Option<Shown<'_>> {
        match self {
            Feed::Display(d) => Some(Shown { image: &d.image, opaque: true, turns: d.turns, desktop: Some(d.area) }),
            Feed::Window(w) => w.image.as_ref().map(|image| Shown { image, opaque: true, turns: 0, desktop: None }),
            Feed::Still(image) => Some(Shown { image, opaque: false, turns: 0, desktop: None }),
            Feed::Broken { .. } => None,
        }
    }
}

fn other(text: &str) -> windows::core::Error {
    windows::core::Error::new(windows::Win32::Foundation::E_FAIL, text)
}

/// A whole monitor. The graphics card hands its picture over directly and tells when it changed.
pub struct DisplayFeed {
    output: IDXGIOutput1,
    duplication: Option<IDXGIOutputDuplication>,
    area: RECT,
    turns: u32,
    image: Image,
    next_try: Instant,
    /// Duplication does not work here at all (some virtual machines): use the classic way.
    classic: bool,
}

impl DisplayFeed {
    fn open(gpu: &Gpu, device: &str) -> Result<Self> {
        let all = monitors(gpu);
        let m = all.iter().find(|m| m.device == device).ok_or_else(|| other("The monitor is not connected."))?;
        let (mut w, mut h) = ((m.area.right - m.area.left) as u32, (m.area.bottom - m.area.top) as u32);
        if m.turns % 2 == 1 {
            (w, h) = (h, w);
        }
        let mut feed = DisplayFeed { output: m.output.clone(), duplication: None, area: m.area, turns: m.turns, image: gpu.image(w, h, None)?, next_try: Instant::now(), classic: false };
        if m.turns == 0 {
            feed.classic_picture(gpu); // the graphics card only reports changes, so begin with a complete picture
        }
        match unsafe { feed.output.DuplicateOutput(&gpu.device) } {
            Ok(d) => feed.duplication = Some(d),
            // The second code means that the monitor belongs to another graphics card.
            Err(e) if [DXGI_ERROR_UNSUPPORTED, windows::Win32::Foundation::E_INVALIDARG].contains(&e.code()) && m.turns == 0 => feed.classic = true,
            Err(_) => {} // locked right now or too many users, works later
        }
        Ok(feed)
    }

    fn classic_picture(&self, gpu: &Gpu) {
        if let Some(pixels) = grab(self.area) {
            unsafe { gpu.ctx.UpdateSubresource(&self.image.texture, 0, None, pixels.as_ptr().cast(), self.image.w * 4, 0) };
        }
    }

    fn refresh(&mut self, gpu: &Gpu) -> Result<()> {
        if self.classic {
            if Instant::now() >= self.next_try {
                self.next_try = Instant::now() + Duration::from_millis(30);
                self.classic_picture(gpu);
            }
            return Ok(());
        }
        let Some(d) = &self.duplication else {
            // After a new resolution, a lock screen or a game that changed the screen mode.
            if Instant::now() < self.next_try {
                return Ok(());
            }
            self.next_try = Instant::now() + Duration::from_millis(250);
            let now = unsafe { self.output.GetDesc()? };
            if now.DesktopCoordinates != self.area || !now.AttachedToDesktop.as_bool() {
                return Err(other("The monitor has changed."));
            }
            self.duplication = unsafe { self.output.DuplicateOutput(&gpu.device).ok() };
            return Ok(());
        };
        unsafe {
            let (mut info, mut resource) = (DXGI_OUTDUPL_FRAME_INFO::default(), None);
            match d.AcquireNextFrame(0, &mut info, &mut resource) {
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(()),
                Err(_) => {
                    self.duplication = None;
                    return Ok(());
                }
                Ok(()) => {}
            }
            let mut result = Ok(());
            if info.LastPresentTime != 0
                && let Some(texture) = resource.and_then(|r| r.cast::<ID3D11Texture2D>().ok())
            {
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                texture.GetDesc(&mut desc);
                if (desc.Width, desc.Height) != (self.image.w, self.image.h) {
                    result = Err(other("The monitor has changed."));
                } else if desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM {
                    gpu.ctx.CopyResource(&self.image.texture, &texture);
                }
            }
            let _ = d.ReleaseFrame();
            result
        }
    }
}

/// Copies a part of the desktop the way every Windows version can.
fn grab(area: RECT) -> Option<Vec<u8>> {
    let (w, h) = (area.right - area.left, area.bottom - area.top);
    unsafe {
        let screen = GetDC(None);
        let memory = CreateCompatibleDC(Some(screen));
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER { biSize: 40, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, ..Default::default() },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let bitmap = CreateDIBSection(Some(screen), &info, DIB_RGB_COLORS, &mut bits, None, 0);
        let mut pixels = None;
        if let Ok(bitmap) = bitmap {
            let old = SelectObject(memory, bitmap.into());
            if BitBlt(memory, 0, 0, w, h, Some(screen), area.left, area.top, SRCCOPY).is_ok() {
                let _ = GdiFlush();
                pixels = Some(std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize).to_vec());
            }
            SelectObject(memory, old);
            let _ = DeleteObject(bitmap.into());
        }
        let _ = DeleteDC(memory);
        ReleaseDC(None, screen);
        pixels
    }
}

/// One program window, even when others cover it.
pub struct WindowFeed {
    window: HWND,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    device: IDirect3DDevice,
    size: SizeInt32,
    image: Option<Image>,
    _item: GraphicsCaptureItem,
}

impl WindowFeed {
    fn open(gpu: &Gpu, window: HWND, cursor: bool) -> Result<Self> {
        unsafe {
            let device: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&gpu.device.cast::<IDXGIDevice>()?)?.cast()?;
            let item: GraphicsCaptureItem = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?.CreateForWindow(window)?;
            let size = item.Size()?;
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&device, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, size)?;
            pool.FrameArrived(&TypedEventHandler::new(|_, _| Ok(())))?;
            let session = pool.CreateCaptureSession(&item)?;
            let _ = session.SetIsCursorCaptureEnabled(cursor);
            let _ = session.SetIsBorderRequired(false); // Windows 11 can do without the yellow frame
            session.StartCapture()?;
            Ok(WindowFeed { window, pool, session, device, size, image: None, _item: item })
        }
    }

    fn refresh(&mut self, gpu: &Gpu) -> Result<()> {
        if !unsafe { IsWindow(Some(self.window)) }.as_bool() {
            return Err(other("The window was closed."));
        }
        let mut newest = None;
        while let Ok(frame) = self.pool.TryGetNextFrame() {
            newest = Some(frame);
        }
        let Some(frame) = newest else { return Ok(()) };
        let size = frame.ContentSize()?;
        let texture: ID3D11Texture2D = unsafe { frame.Surface()?.cast::<IDirect3DDxgiInterfaceAccess>()?.GetInterface()? };
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        let (w, h) = ((size.Width.max(1) as u32).min(desc.Width), (size.Height.max(1) as u32).min(desc.Height));
        if self.image.as_ref().is_none_or(|i| (i.w, i.h) != (w, h)) {
            self.image = Some(gpu.image(w, h, None)?);
        }
        let area = D3D11_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 };
        unsafe { gpu.ctx.CopySubresourceRegion(&self.image.as_ref().unwrap().texture, 0, 0, 0, 0, &texture, 0, Some(&area)) };
        drop(frame);
        if size != self.size && size.Width > 0 && size.Height > 0 {
            self.size = size;
            self.pool.Recreate(&self.device, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, size)?;
        }
        Ok(())
    }
}

impl Drop for WindowFeed {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

fn load_image(gpu: &Gpu, path: &str) -> Result<Image> {
    let (w, h, pixels) = system::read_picture(path, 4096)?;
    gpu.image(w, h, Some((&pixels, w * 4)))
}

/// Text on a transparent background, large enough to stay sharp when it is made bigger.
fn text_image(gpu: &Gpu, text: &str, colour: u32) -> Result<Image> {
    let text = if text.trim().is_empty() { " " } else { text };
    unsafe {
        let format = gpu.write.CreateTextFormat(w!("Segoe UI"), None, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, 120.0, w!("en-us"))?;
        format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        let layout = gpu.write.CreateTextLayout(&HSTRING::from(text), &format, 4000.0, 2000.0)?;
        let mut m = DWRITE_TEXT_METRICS::default();
        layout.GetMetrics(&mut m)?;
        let (w, h) = ((m.widthIncludingTrailingWhitespace.ceil() as u32 + 16).clamp(16, 4096), (m.height.ceil() as u32 + 8).clamp(16, 2048));
        let image = gpu.image(w, h, None)?;
        let dc = gpu.d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
            ..Default::default()
        };
        let target = dc.CreateBitmapFromDxgiSurface(&image.texture.cast::<IDXGISurface>()?, Some(&props))?;
        dc.SetTarget(&target);
        dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        let part = |shift: u32| (colour >> shift & 255) as f32 / 255.0;
        let brush = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: part(16), g: part(8), b: part(0), a: 1.0 }, None)?;
        dc.BeginDraw();
        dc.Clear(Some(&D2D1_COLOR_F::default()));
        dc.DrawTextLayout(Vector2 { X: 8.0, Y: 4.0 }, &layout, &brush, D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT);
        dc.EndDraw(None, None)?;
        dc.SetTarget(None);
        Ok(image)
    }
}

/// The mouse pointer. Monitors hand over their picture without it, so it is drawn on top.
#[derive(Default)]
pub struct Pointer {
    known: isize,
    image: Option<Image>,
    hot: (i32, i32),
}

impl Pointer {
    /// Its picture and its place on the desktop, if it is visible.
    pub fn now(&mut self, gpu: &Gpu) -> Option<(&Image, i32, i32)> {
        unsafe {
            let mut info = CURSORINFO { cbSize: size_of::<CURSORINFO>() as u32, ..Default::default() };
            GetCursorInfo(&mut info).ok()?;
            if info.flags.0 & CURSOR_SHOWING.0 == 0 {
                return None;
            }
            if self.known != info.hCursor.0 as isize {
                self.known = info.hCursor.0 as isize;
                self.image = None;
                if let Some((w, h, pixels, hot)) = pointer_pixels(info.hCursor) {
                    self.image = gpu.image(w, h, Some((&pixels, w * 4))).ok();
                    self.hot = hot;
                }
            }
            let POINT { x, y } = info.ptScreenPos;
            self.image.as_ref().map(|i| (i, x - self.hot.0, y - self.hot.1))
        }
    }
}

/// Picture of a mouse pointer with transparency.
fn pointer_pixels(cursor: HCURSOR) -> Option<(u32, u32, Vec<u8>, (i32, i32))> {
    unsafe {
        let mut icon = ICONINFO::default();
        GetIconInfo(cursor.into(), &mut icon).ok()?;
        let read = |b: HBITMAP| -> Option<(i32, i32, Vec<u8>)> {
            let mut m = BITMAP::default();
            if GetObjectW(b.into(), size_of::<BITMAP>() as i32, Some((&raw mut m).cast())) == 0 {
                return None;
            }
            let (w, h) = (m.bmWidth, m.bmHeight.abs());
            let mut info = BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: 40, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, ..Default::default() }, ..Default::default() };
            let mut pixels = vec![0u8; (w * h * 4) as usize];
            let screen = GetDC(None);
            let lines = GetDIBits(screen, b, 0, h as u32, Some(pixels.as_mut_ptr().cast()), &mut info, DIB_RGB_COLORS);
            ReleaseDC(None, screen);
            (lines == h).then_some((w, h, pixels))
        };
        let mask = read(icon.hbmMask);
        let colour = if icon.hbmColor.is_invalid() { None } else { read(icon.hbmColor) };
        let _ = DeleteObject(icon.hbmMask.into());
        if !icon.hbmColor.is_invalid() {
            let _ = DeleteObject(icon.hbmColor.into());
        }
        let hot = (icon.xHotspot as i32, icon.yHotspot as i32);
        let (mw, mh, mask) = mask?;
        match colour {
            Some((w, h, mut p)) => {
                let has_alpha = p.chunks_exact(4).any(|c| c[3] != 0);
                for (i, c) in p.chunks_exact_mut(4).enumerate() {
                    let a = if has_alpha { c[3] } else if mask.get(i * 4).is_some_and(|m| *m == 0) { 255 } else { 0 };
                    for v in &mut c[..3] {
                        *v = (*v as u32 * a as u32 / 255) as u8;
                    }
                    c[3] = a;
                }
                Some((w as u32, h as u32, p, hot))
            }
            None => Some((mw as u32, mh as u32 / 2, two_colour_pointer(mw as usize, mh as usize / 2, &mask), hot)),
        }
    }
}

/// Old pointers, like the text cursor, invert what is behind them. A black shape with a white edge is
/// visible on every background too.
fn two_colour_pointer(w: usize, h: usize, mask: &[u8]) -> Vec<u8> {
    let bit = |part: usize, x: usize, y: usize| mask[((part * h + y) * w + x) * 4] != 0;
    let mut out = vec![0u8; w * h * 4];
    let inverted = |x: isize, y: isize| x >= 0 && y >= 0 && (x as usize) < w && (y as usize) < h && bit(0, x as usize, y as usize) && bit(1, x as usize, y as usize);
    for y in 0..h {
        for x in 0..w {
            let pixel = match (bit(0, x, y), bit(1, x, y)) {
                (false, false) | (true, true) => [0, 0, 0, 255],
                (false, true) => [255; 4],
                (true, false) => {
                    let near = (-1..=1).any(|dy| (-1..=1).any(|dx| inverted(x as isize + dx, y as isize + dy)));
                    if near { [200; 4] } else { [0; 4] }
                }
            };
            out[(y * w + x) * 4..][..4].copy_from_slice(&pixel);
        }
    }
    out
}

/// Where the pointer has to be drawn when a monitor is shown in `area`.
pub fn pointer_place(monitor: RECT, area: Rect, x: i32, y: i32, w: u32, h: u32) -> Option<Rect> {
    let k = area.w / (monitor.right - monitor.left) as f32;
    let r = Rect::new(area.x + (x - monitor.left) as f32 * k, area.y + (y - monitor.top) as f32 * k, w as f32 * k, h as f32 * k);
    let outside = r.right() < area.x || r.bottom() < area.y || r.x > area.right() || r.y > area.bottom();
    (!outside).then_some(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointer_follows_the_scaled_monitor() {
        let m = RECT { left: 1920, top: 0, right: 3840, bottom: 1080 };
        let area = Rect::new(100.0, 50.0, 960.0, 540.0);
        assert_eq!(pointer_place(m, area, 2920, 100, 32, 32), Some(Rect::new(600.0, 100.0, 16.0, 16.0)));
        assert_eq!(pointer_place(m, area, 900, 100, 32, 32), None);
    }

    #[test]
    fn inverting_pointer_stays_visible() {
        // One inverted pixel in the middle of a 3 x 3 pointer.
        let mut mask = vec![0u8; 3 * 6 * 4];
        (0..9).for_each(|i| mask[i * 4] = 255);
        mask[(9 + 4) * 4] = 255;
        let p = two_colour_pointer(3, 3, &mask);
        assert_eq!(&p[16..20], &[0, 0, 0, 255]);
        assert_eq!(&p[0..4], &[200; 4]);
    }
}
