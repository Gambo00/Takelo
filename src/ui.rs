//! A small toolkit: draws text and controls with Direct2D and tells what was clicked.
//!
//! The look: pure black and white, so that the recorded picture is the only colour in the window. Areas
//! are told apart by tone, not by frames and shadows. What is chosen or running is inverted.
//!
//! Controls are not objects. The program describes the whole window again whenever something changes,
//! and every control reports right away whether it was used. That keeps memory use very low.

use crate::gpu::{Gpu, Image};
use crate::scene::Rect;
use std::collections::HashMap;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::IDXGISurface;
use windows::core::{HSTRING, Interface, Result, w};
use windows_numerics::{Matrix3x2, Vector2};

pub type Colour = u32; // AARRGGBB

pub struct Palette {
    pub paper: Colour,
    pub ink: Colour,
    /// The area around the preview.
    pub stage: Colour,
    /// Quiet buttons and whatever the mouse is over.
    pub soft: Colour,
    pub line: Colour,
    pub muted: Colour,
}

pub const WHITE: Palette = Palette { paper: 0xFFFFFFFF, ink: 0xFF000000, stage: 0xFFF1F1F1, soft: 0xFFE3E3E3, line: 0xFFD0D0D0, muted: 0xFF636363 };
pub const BLACK: Palette = Palette { paper: 0xFF000000, ink: 0xFFFFFFFF, stage: 0xFF181818, soft: 0xFF2C2C2C, line: 0xFF444444, muted: 0xFFA0A0A0 };

/// Round corners of everything that can be pressed.
pub const ROUND: f32 = 6.0;

#[derive(Clone, Copy, PartialEq)]
pub enum Align {
    Left,
    Centre,
    Right,
}

/// Text sizes and weights. Negative size: symbol font.
#[derive(Clone, Copy, PartialEq)]
pub struct Face(pub f32, pub u32);
pub const BODY: Face = Face(14.0, 400);
pub const STRONG: Face = Face(14.0, 600);
pub const SMALL: Face = Face(12.5, 400);
pub const HEADING: Face = Face(16.0, 600);
pub const TITLE: Face = Face(26.0, 600);
pub const NUMBERS: Face = Face(38.0, 400);

fn mix(a: Colour, b: Colour, t: f32) -> Colour {
    let part = |s: u32| {
        let (x, y) = ((a >> s & 255) as f32, (b >> s & 255) as f32);
        ((x + (y - x) * t).round() as u32) << s
    };
    part(24) | part(16) | part(8) | part(0)
}

pub fn fade(c: Colour, t: f32) -> Colour {
    (((c >> 24) as f32 * t.clamp(0.0, 1.0)) as u32) << 24 | c & 0xFFFFFF
}

fn colour(c: Colour) -> D2D1_COLOR_F {
    let part = |s: u32| (c >> s & 255) as f32 / 255.0;
    D2D1_COLOR_F { r: part(16), g: part(8), b: part(0), a: part(24) }
}

fn rect(r: Rect) -> D2D_RECT_F {
    D2D_RECT_F { left: r.x, top: r.y, right: r.right(), bottom: r.bottom() }
}

fn point(x: f32, y: f32) -> Vector2 {
    Vector2 { X: x, Y: y }
}

fn rounded(r: Rect, radius: f32) -> D2D1_ROUNDED_RECT {
    D2D1_ROUNDED_RECT { rect: rect(r), radiusX: radius, radiusY: radius }
}

/// Everything that draws. Sizes are in units of 1/96 inch, so the window looks the same on every monitor.
pub struct Painter {
    pub dc: ID2D1DeviceContext,
    write: IDWriteFactory,
    brush: ID2D1SolidColorBrush,
    formats: HashMap<(i32, u32, u8), IDWriteTextFormat>,
    pub dark: bool,
    /// Swaps black and white, for the bar while recording.
    pub inverted: bool,
}

impl Painter {
    pub fn new(gpu: &Gpu) -> Result<Self> {
        unsafe {
            let dc = gpu.d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let brush = dc.CreateSolidColorBrush(&colour(0), None)?;
            Ok(Painter { dc, write: gpu.write.clone(), brush, formats: HashMap::new(), dark: false, inverted: false })
        }
    }

    pub fn palette(&self) -> &'static Palette {
        if self.dark != self.inverted { &BLACK } else { &WHITE }
    }

    /// A surface to draw on, backed by a texture.
    pub fn target(&self, texture: &ID3D11Texture2D, dpi: f32, readable: bool) -> Result<ID2D1Bitmap1> {
        let mut options = D2D1_BITMAP_OPTIONS_TARGET;
        if !readable {
            options |= D2D1_BITMAP_OPTIONS_CANNOT_DRAW;
        }
        self.bitmap(texture, dpi, options, D2D1_ALPHA_MODE_PREMULTIPLIED)
    }

    pub fn picture(&self, image: &Image) -> Result<ID2D1Bitmap1> {
        self.bitmap(&image.texture, 96.0, D2D1_BITMAP_OPTIONS_NONE, D2D1_ALPHA_MODE_IGNORE)
    }

    fn bitmap(&self, texture: &ID3D11Texture2D, dpi: f32, options: D2D1_BITMAP_OPTIONS, alpha: D2D1_ALPHA_MODE) -> Result<ID2D1Bitmap1> {
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: alpha },
            dpiX: dpi,
            dpiY: dpi,
            bitmapOptions: options,
            ..Default::default()
        };
        unsafe { self.dc.CreateBitmapFromDxgiSurface(&texture.cast::<IDXGISurface>()?, Some(&props)) }
    }

    pub fn begin(&self, target: &ID2D1Bitmap1, dpi: f32) {
        unsafe {
            self.dc.SetTarget(target);
            self.dc.SetDpi(dpi, dpi);
            self.dc.SetTransform(&Matrix3x2::identity());
            self.dc.BeginDraw();
        }
    }

    pub fn end(&self) -> Result<()> {
        unsafe {
            let r = self.dc.EndDraw(None, None);
            self.dc.SetTarget(None);
            r
        }
    }

    fn solid(&self, c: Colour) -> &ID2D1SolidColorBrush {
        unsafe { self.brush.SetColor(&colour(c)) };
        &self.brush
    }

    pub fn fill(&self, r: Rect, radius: f32, c: Colour) {
        unsafe { self.dc.FillRoundedRectangle(&rounded(r, radius.min(r.h / 2.0).min(r.w / 2.0)), self.solid(c)) };
    }

    pub fn outline(&self, r: Rect, radius: f32, c: Colour, width: f32) {
        let r = r.inset(width / 2.0);
        unsafe { self.dc.DrawRoundedRectangle(&rounded(r, radius.min(r.h / 2.0)), self.solid(c), width, None) };
    }

    pub fn dot(&self, x: f32, y: f32, radius: f32, c: Colour) {
        let e = D2D1_ELLIPSE { point: point(x, y), radiusX: radius, radiusY: radius };
        unsafe { self.dc.FillEllipse(&e, self.solid(c)) };
    }

    pub fn line(&self, a: (f32, f32), b: (f32, f32), c: Colour, width: f32) {
        unsafe { self.dc.DrawLine(point(a.0, a.1), point(b.0, b.1), self.solid(c), width, None) };
    }




    /// The sign of the program: the record symbol. The white disc keeps it visible on any taskbar.
    pub fn logo(&self, r: Rect) {
        let (x, y, k) = (r.x + r.w / 2.0, r.y + r.h / 2.0, r.w / 2.0);
        self.dot(x, y, k, 0xFF000000);
        self.dot(x, y, k * 0.86, 0xFFFFFFFF);
        self.dot(x, y, k * 0.46, 0xFF000000);
    }






    /// Shows a picture, made smaller or larger to fit.
    pub fn show(&self, b: &ID2D1Bitmap1, r: Rect) {
        unsafe {
            let size = b.GetSize();
            let mode = if size.width > r.w * 1.05 { D2D1_INTERPOLATION_MODE_ANISOTROPIC } else { D2D1_INTERPOLATION_MODE_LINEAR };
            let props = D2D1_BITMAP_BRUSH_PROPERTIES1 { extendModeX: D2D1_EXTEND_MODE_CLAMP, extendModeY: D2D1_EXTEND_MODE_CLAMP, interpolationMode: mode };
            if let Ok(brush) = self.dc.CreateBitmapBrush(b, Some(&props), None) {
                let m = Matrix3x2 { M11: r.w / size.width, M12: 0.0, M21: 0.0, M22: r.h / size.height, M31: r.x, M32: r.y };
                brush.SetTransform(&m);
                self.dc.FillRectangle(&rect(r), &brush);
            }
        }
    }

    fn format(&mut self, face: Face, align: Align) -> Option<IDWriteTextFormat> {
        let key = ((face.0 * 10.0) as i32, face.1, align as u8);
        if let Some(f) = self.formats.get(&key) {
            return Some(f.clone());
        }
        unsafe {
            let family = if face.0 < 0.0 { w!("Segoe MDL2 Assets") } else { w!("Bahnschrift") };
            let f = self.write.CreateTextFormat(family, None, DWRITE_FONT_WEIGHT(face.1 as i32), DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, face.0.abs(), w!("en-us")).ok()?;
            f.SetTextAlignment(match align {
                Align::Left => DWRITE_TEXT_ALIGNMENT_LEADING,
                Align::Centre => DWRITE_TEXT_ALIGNMENT_CENTER,
                Align::Right => DWRITE_TEXT_ALIGNMENT_TRAILING,
            })
            .ok()?;
            f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER).ok()?;
            f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP).ok()?;
            let dots = self.write.CreateEllipsisTrimmingSign(&f).ok()?;
            f.SetTrimming(&DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, ..Default::default() }, &dots).ok()?;
            self.formats.insert(key, f.clone());
            Some(f)
        }
    }

    /// One line of text, centred vertically. Too long text ends with dots.
    pub fn text(&mut self, r: Rect, text: &str, face: Face, align: Align, c: Colour) {
        let Some(f) = self.format(face, align) else { return };
        let wide: Vec<u16> = text.encode_utf16().collect();
        unsafe { self.dc.DrawText(&wide, &f, &rect(r), self.solid(c), D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT | D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL) };
    }


    pub fn width(&mut self, text: &str, face: Face) -> f32 {
        let Some(f) = self.format(face, Align::Left) else { return 0.0 };
        unsafe {
            let mut m = DWRITE_TEXT_METRICS::default();
            if let Ok(l) = self.write.CreateTextLayout(&HSTRING::from(text), &f, 5000.0, 100.0) {
                let _ = l.GetMetrics(&mut m);
            }
            m.widthIncludingTrailingWhitespace
        }
    }

    pub fn icon(&mut self, r: Rect, glyph: char, size: f32, c: Colour) {
        self.text(r, &glyph.to_string(), Face(-size, 400), Align::Centre, c);
    }

    /// Numbers that do not jump while they count: every digit gets the same room.
    pub fn digits(&mut self, x: f32, y: f32, h: f32, text: &str, face: Face, c: Colour) {
        let (wide, narrow) = (self.width("0", face) + 1.0, self.width(":", face) + 2.0);
        let mut x = x;
        for d in text.chars() {
            let w = if d == ':' { narrow } else { wide };
            self.text(Rect::new(x - 4.0, y, w + 8.0, h), &d.to_string(), face, Align::Centre, c);
            x += w;
        }
    }

    pub fn clip(&self, r: Rect) {
        unsafe { self.dc.PushAxisAlignedClip(&rect(r), D2D1_ANTIALIAS_MODE_PER_PRIMITIVE) };
    }
    pub fn unclip(&self) {
        unsafe { self.dc.PopAxisAlignedClip() };
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Key {
    Left(bool),
    Right(bool),
    Up,
    Down,
    Home,
    End,
    Back,
    Delete,
    Enter,
    Escape,
    All,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Look {
    Quiet,
    Solid,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Pointer {
    Arrow,
    Hand,
    Text,
    Move,
    Slope,
    Slant,
}

/// What a text field is doing.
#[derive(Default)]
pub struct Edit {
    pub text: String,
    /// Positions in characters: fixed end and moving end of the selection.
    from: usize,
    to: usize,
}

impl Edit {
    pub fn new(text: &str) -> Self {
        Edit { text: text.into(), from: 0, to: text.chars().count() }
    }

    fn byte(&self, at: usize) -> usize {
        self.text.char_indices().nth(at).map_or(self.text.len(), |(i, _)| i)
    }

    pub fn insert(&mut self, s: &str) {
        let (a, b) = (self.from.min(self.to), self.from.max(self.to));
        let (x, y) = (self.byte(a), self.byte(b));
        self.text.replace_range(x..y, s);
        self.to = a + s.chars().count();
        self.from = self.to;
    }

    pub fn selected(&self) -> &str {
        &self.text[self.byte(self.from.min(self.to))..self.byte(self.from.max(self.to))]
    }

    pub fn key(&mut self, k: Key) {
        let n = self.text.chars().count();
        let (to, keep) = match k {
            Key::Left(_) | Key::Right(_) if self.from != self.to && !matches!(k, Key::Left(true) | Key::Right(true)) => {
                (if matches!(k, Key::Left(_)) { self.from.min(self.to) } else { self.from.max(self.to) }, false)
            }
            Key::Left(s) => (self.to.saturating_sub(1), s),
            Key::Right(s) => ((self.to + 1).min(n), s),
            Key::Home => (0, false),
            Key::End => (n, false),
            Key::All => {
                (self.from, self.to) = (0, n);
                return;
            }
            Key::Back | Key::Delete => {
                if self.from == self.to {
                    self.from = if k == Key::Back { self.to.saturating_sub(1) } else { (self.to + 1).min(n) };
                }
                self.insert("");
                return;
            }
            _ => return,
        };
        self.to = to;
        if !keep {
            self.from = to;
        }
    }
}

/// Input since the last picture and what the controls remember between pictures.
pub struct Ui {
    pub p: Painter,
    pub mouse: (f32, f32),
    pub pressed: bool,
    pub released: bool,
    pub double: bool,
    pub wheel: f32,
    pub down: bool,
    pub keys: Vec<Key>,
    /// The control that the mouse holds.
    pub active: u64,
    /// Controls only react when their layer is in front.
    pub layer: u32,
    pub front: u32,
    pub pointer: Pointer,
    /// Inside a scrolling list only this part can be clicked.
    pub part: Option<Rect>,
    glow: HashMap<u64, f32>,
    /// Something still moves, so draw again.
    pub restless: bool,
    pub motion: bool,
    pub passed: f32,
    pub tip: Option<(Rect, String)>,
    pub scroll: HashMap<u64, f32>,
}

pub fn id(name: &str, n: u32) -> u64 {
    name.bytes().fold(0xCBF29CE484222325u64 ^ n as u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001B3)) | 1
}

impl Ui {
    pub fn new(p: Painter) -> Self {
        Ui {
            p,
            mouse: (-1.0, -1.0),
            pressed: false,
            released: false,
            double: false,
            wheel: 0.0,
            down: false,
            keys: vec![],
            active: 0,
            layer: 0,
            front: 0,
            pointer: Pointer::Arrow,
            part: None,
            glow: HashMap::new(),
            restless: false,
            motion: true,
            passed: 0.016,
            tip: None,
            scroll: HashMap::new(),
        }
    }

    /// Call when a picture has been described: the clicks have been dealt with.
    pub fn done(&mut self) {
        if !self.down {
            self.active = 0;
        }
        (self.pressed, self.released, self.double, self.wheel) = (false, false, false, 0.0);
        self.keys.clear();
    }

    pub fn over(&self, r: Rect) -> bool {
        let (x, y) = self.mouse;
        self.layer == self.front && r.contains(x, y) && self.active == 0 && self.part.is_none_or(|p| p.contains(x, y))
    }

    /// Moves smoothly towards a value.
    pub fn ease(&mut self, id: u64, to: f32) -> f32 {
        let v = self.glow.entry(id).or_insert(to);
        if !self.motion {
            *v = to;
        }
        let d = to - *v;
        if d.abs() < 0.01 {
            *v = to;
        } else {
            *v += d * (1.0 - (-self.passed * 16.0).exp());
            self.restless = true;
        }
        *v
    }

    /// (glow from 0 to 1, clicked)
    pub fn press(&mut self, id: u64, r: Rect) -> (f32, bool) {
        let over = self.over(r) || (self.active == id && r.contains(self.mouse.0, self.mouse.1));
        if over {
            self.pointer = Pointer::Hand;
        }
        if over && self.pressed && self.active == 0 {
            self.active = id;
        }
        let clicked = self.active == id && self.released && over;
        (self.ease(id, over as u8 as f32), clicked)
    }

    fn hint(&mut self, r: Rect, tip: &str) {
        if !tip.is_empty() && self.over(r) {
            self.tip = Some((r, tip.into()));
        }
    }

    pub fn button(&mut self, id: u64, r: Rect, label: &str, look: Look, enabled: bool) -> bool {
        let (glow, clicked) = if enabled { self.press(id, r) } else { (0.0, false) };
        let c = self.p.palette();
        let (fill, ink) = match look {
            Look::Quiet => (mix(c.soft, c.line, glow), c.ink),
            Look::Solid => (mix(c.ink, c.muted, glow * 0.5), c.paper),
        };
        let k = if enabled { 1.0 } else { 0.35 };
        self.p.fill(r, ROUND, fade(fill, k));
        self.p.text(r, label, STRONG, Align::Centre, if look == Look::Solid { ink } else { fade(ink, k) });
        clicked
    }

    pub fn icon_button(&mut self, id: u64, r: Rect, glyph: char, size: f32, tip: &str, enabled: bool) -> bool {
        let (glow, clicked) = if enabled { self.press(id, r) } else { (0.0, false) };
        let c = self.p.palette();
        self.p.fill(r, ROUND, fade(c.soft, glow));
        self.p.icon(r, glyph, size, fade(c.ink, if enabled { 1.0 } else { 0.3 }));
        self.hint(r, tip);
        clicked
    }

    pub fn toggle(&mut self, name: u64, r: Rect, label: &str, on: &mut bool) -> bool {
        let (glow, clicked) = self.press(name, r);
        if clicked {
            *on = !*on;
        }
        let t = self.ease(name ^ 0x5555, *on as u8 as f32);
        let c = self.p.palette();
        let s = Rect::new(r.x, r.y + r.h / 2.0 - 10.0, 36.0, 20.0);
        self.p.fill(s, 10.0, fade(c.soft, glow));
        self.p.fill(s, 10.0, fade(c.ink, t));
        self.p.outline(s, 10.0, mix(c.muted, c.ink, t), 1.5);
        self.p.dot(s.x + 10.0 + 16.0 * t, s.y + 10.0, 5.5 + 1.0 * t, mix(c.muted, c.paper, t));
        self.p.text(Rect::new(s.right() + 12.0, r.y, r.w - 48.0, r.h), label, BODY, Align::Left, c.ink);
        clicked
    }

    /// A fader. Its track shows the sound level, see `App::live`.
    pub fn fader(&mut self, name: u64, r: Rect, value: &mut f32, enabled: bool) -> bool {
        if enabled {
            self.press(name, r);
        }
        let mut changed = false;
        if self.active == name && self.down {
            let v = ((self.mouse.0 - r.x) / r.w).clamp(0.0, 1.0);
            let v = if v > 0.985 { 1.0 } else { v };
            changed = v != *value;
            *value = v;
        }
        changed
    }

    pub fn segments(&mut self, name: &str, r: Rect, labels: &[&str], chosen: &mut usize, enabled: bool) -> bool {
        let c = self.p.palette();
        let w = r.w / labels.len() as f32;
        let k = if enabled { 1.0 } else { 0.4 };
        self.p.fill(r, ROUND, c.soft);
        let at = self.ease(id(name, 999), *chosen as f32);
        self.p.fill(Rect::new(r.x + w * at, r.y, w, r.h), ROUND, fade(c.ink, k));
        let mut changed = false;
        for (i, label) in labels.iter().enumerate() {
            let s = Rect::new(r.x + w * i as f32, r.y, w, r.h);
            let (glow, clicked) = if enabled && *chosen != i { self.press(id(name, i as u32), s) } else { (0.0, false) };
            self.p.fill(s, ROUND, fade(c.line, glow));
            let near = 1.0 - (at - i as f32).abs().min(1.0);
            let ink = mix(fade(c.ink, k), c.paper, near);
            self.p.text(s, label, if *chosen == i { STRONG } else { BODY }, Align::Centre, ink);
            if clicked {
                *chosen = i;
                changed = true;
            }
        }
        changed
    }

    /// A text field that has the keyboard. Returns Some(true) for Enter and Some(false) for Escape.
    pub fn field(&mut self, r: Rect, edit: &mut Edit) -> Option<bool> {
        let c = self.p.palette();
        self.p.fill(r, ROUND, c.paper);
        self.p.outline(r, ROUND, c.ink, 2.0);
        let mut result = None;
        for k in std::mem::take(&mut self.keys) {
            match k {
                Key::Enter => result = Some(true),
                Key::Escape => result = Some(false),
                k => edit.key(k),
            }
        }
        let inner = Rect::new(r.x + 10.0, r.y, r.w - 20.0, r.h);
        let place = |s: &mut Self, n: usize| -> f32 {
            let part: String = edit.text.chars().take(n).collect();
            s.p.width(&part, BODY)
        };
        let (from, to) = (place(self, edit.from), place(self, edit.to));
        let shift = (to - inner.w).max(0.0);
        self.p.clip(inner.inset(-1.0));
        if from != to {
            self.p.fill(Rect::new(inner.x + from.min(to) - shift, r.y + 6.0, (to - from).abs(), r.h - 12.0), 0.0, fade(c.ink, 0.22));
        }
        let text = edit.text.clone();
        self.p.text(Rect::new(inner.x - shift, r.y, 5000.0, r.h), &text, BODY, Align::Left, c.ink);
        let x = inner.x + to - shift;
        self.p.line((x, r.y + 7.0), (x, r.bottom() - 7.0), c.ink, 1.2);
        self.p.unclip();
        if self.over(r) {
            self.pointer = Pointer::Text;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_field_edits() {
        let mut e = Edit::new("Szene ü");
        assert_eq!(e.selected(), "Szene ü");
        e.insert("Go");
        e.key(Key::Left(false));
        e.insert("é🎮");
        assert_eq!(e.text, "Gé🎮o");
        e.key(Key::Back);
        e.key(Key::Left(true));
        assert_eq!(e.selected(), "é");
        e.key(Key::Delete);
        assert_eq!(e.text, "Go");
        e.key(Key::Home);
        e.key(Key::Back);
        e.key(Key::Delete);
        assert_eq!(e.text, "o");
    }

    #[test]
    fn colours_blend() {
        assert_eq!(mix(0xFF000000, 0xFFFFFFFF, 0.5), 0xFF808080);
        assert_eq!(fade(0xFF123456, 0.5), 0x7F123456);
    }
}
