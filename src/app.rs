//! The main window.

use crate::engine::{Engine, Notice, Stats, Threads};
use crate::gpu::{Image, monitors};
use crate::scene::{Item, Project, Rect, Scene, Source};
use crate::system::{self, WindowInfo, clock};
use crate::ui::*;
use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{ScreenToClient, ValidateRect};
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, Result, w};

const CAPTION: f32 = 46.0;
const CLASS: PCWSTR = w!("TakeloWindow");

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Things that open windows of Windows itself. They run after the picture is finished.
enum Later {
    PickPicture,
    PickFolder,
    Show(PathBuf),
    Minimise,
    Maximise,
    Close,
    Quit,
}

pub enum Overlay {
    None,
    Add { windows: Vec<WindowInfo>, monitors: Vec<(String, String)> },
    Settings,
    Rename { scene: bool, id: u32, edit: Edit },
    Text { id: Option<u32>, edit: Edit, colour: u32 },
    Quit,
}

#[derive(Clone, Copy)]
enum Drag {
    Move { id: u32, dx: f32, dy: f32 },
    Size { id: u32, right: bool, bottom: bool, start: Rect },
}

struct Places {
    scenes: Rect,
    sources: Rect,
    stage: Rect,
    bar: Rect,
}

pub struct App {
    engine: Arc<Engine>,
    window: HWND,
    pub ui: Ui,
    swap: Option<IDXGISwapChain1>,
    pixels: (u32, u32),
    dpi: f32,
    /// Everything that changes rarely, already painted.
    base: Option<ID2D1Bitmap1>,
    dirty: bool,
    /// How far the bar has turned over to its recording look, 0 to 1.
    pub flip: f32,
    /// Where the name that is being changed stands.
    name_at: Option<Rect>,
    /// How much of a clip is there already.
    pub clip_part: f32,
    preview: Option<(Image, ID2D1Bitmap1)>,
    project: Project,
    revision: u64,
    saved: u64,
    save_at: Option<Instant>,
    pub selected: Option<u32>,
    pub overlay: Overlay,
    drag: Option<Drag>,
    pub toast: Option<(Notice, Instant)>,
    hint: Option<(Rect, String, Instant)>,
    keys_work: [bool; 3],
    catching: Option<usize>,
    levels: [[f32; 2]; 2],
    later: Vec<Later>,
    last: Instant,
    pub stats: Stats,
    /// When it was measured, work until then, processor use in percent, memory in bytes.
    pub load: (Instant, u64, f32, u64),
    free: Option<u64>,
    foreground: bool,
}

impl App {
    pub fn new(engine: Arc<Engine>, window: HWND) -> Result<App> {
        let ui = Ui::new(Painter::new(&engine.gpu)?);
        let project = engine.project.lock().unwrap().clone();
        let now = Instant::now();
        let mut app = App {
            engine,
            window,
            ui,
            swap: None,
            pixels: (0, 0),
            dpi: 96.0,
            base: None,
            dirty: true,
            flip: 0.0,
            name_at: None,
            clip_part: 0.0,
            preview: None,
            project,
            revision: 0,
            saved: 1,
            save_at: None,
            selected: None,
            overlay: Overlay::None,
            drag: None,
            toast: None,
            hint: None,
            keys_work: [true; 3],
            catching: None,
            levels: Default::default(),
            later: vec![],
            last: now,
            stats: Stats::default(),
            load: (now, 0, 0.0, 0),
            free: None,
            foreground: true,
        };
        app.look();
        Ok(app)
    }

    fn look(&mut self) {
        self.ui.p.dark = match self.project.theme.as_str() {
            "dark" => true,
            "light" => false,
            _ => system::windows_is_dark(),
        };
        self.ui.motion = system::animations();
        self.dirty = true;
    }

    fn edit<R>(&mut self, change: impl FnOnce(&mut Project) -> R) -> R {
        let r = self.engine.edit(change);
        self.pull();
        r
    }

    fn pull(&mut self) {
        let now = self.engine.revision.load(Relaxed);
        if now != self.revision {
            let theme = self.project.theme.clone();
            self.revision = now;
            self.project = self.engine.project.lock().unwrap().clone();
            self.save_at = Some(Instant::now() + Duration::from_secs(1));
            self.dirty = true;
            if theme != self.project.theme {
                self.look();
            }
        }
    }

    fn save(&mut self) {
        self.save_at = None;
        if self.saved != self.revision {
            self.saved = self.revision;
            if self.project.save(&system::settings_file()).is_err() {
                self.engine.notify("The settings could not be saved.".into(), true);
            }
        }
    }

    pub fn size(&self) -> (f32, f32) {
        (self.pixels.0 as f32 * 96.0 / self.dpi, self.pixels.1 as f32 * 96.0 / self.dpi)
    }

    // ---- drawing ----

    fn frame(&mut self) {
        unsafe {
            let mut r = RECT::default();
            let _ = GetClientRect(self.window, &mut r);
            let size = (r.right as u32, r.bottom as u32);
            let small = IsIconic(self.window).as_bool() || !IsWindowVisible(self.window).as_bool() || size.0 == 0 || size.1 == 0;
            self.engine.visible.store(!small, Relaxed);
            self.foreground = GetForegroundWindow() == self.window;
            self.engine.smooth.store(self.foreground, Relaxed);
            if small {
                self.housekeeping();
                return;
            }
            let engine = self.engine.clone();
            let _turn = engine.gpu.lock();
            let dpi = GetDpiForWindow(self.window) as f32;
            if self.swap.is_none() || size != self.pixels || dpi != self.dpi {
                self.resize(size, dpi);
            }
            let Some(swap) = self.swap.clone() else { return };
            let Ok(back) = swap.GetBuffer::<ID3D11Texture2D>(0) else { return };
            let Ok(target) = self.ui.p.target(&back, self.dpi, false) else { return };
            let _ = self.draw(&target);
            let _ = swap.Present(0, DXGI_PRESENT(0));
        }
        self.housekeeping();
    }

    pub fn resize(&mut self, size: (u32, u32), dpi: f32) {
        (self.pixels, self.dpi) = (size, dpi);
        self.base = None;
        self.dirty = true;
        if self.window.is_invalid() {
            return;
        }
        unsafe {
            if let Some(s) = &self.swap {
                if s.ResizeBuffers(0, size.0, size.1, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0)).is_err() {
                    self.swap = None;
                }
                return;
            }
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: size.0,
                Height: size.1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                ..Default::default()
            };
            let g = &self.engine.gpu;
            let made = g.adapter.GetParent::<IDXGIFactory2>().and_then(|f| {
                let s = f.CreateSwapChainForHwnd(&g.device, self.window, &desc, None, None)?;
                f.MakeWindowAssociation(self.window, DXGI_MWA_NO_ALT_ENTER)?;
                Ok(s)
            });
            self.swap = made.ok();
        }
    }

    /// Paints the whole window onto `target`. The caller holds the graphics card.
    pub fn draw(&mut self, target: &ID2D1Bitmap1) -> Result<()> {
        let now = Instant::now();
        self.ui.passed = (now - self.last).as_secs_f32().min(0.1);
        self.last = now;
        self.pull();
        let (w, h) = self.size();
        self.ui.front = !matches!(self.overlay, Overlay::None) as u32;
        self.ui.pointer = Pointer::Arrow;
        self.ui.tip = None;
        if self.dirty || self.ui.restless || self.base.is_none() {
            self.dirty = false;
            self.ui.restless = false;
            if self.base.is_none() {
                let props = D2D1_BITMAP_PROPERTIES1 {
                    pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE },
                    dpiX: self.dpi,
                    dpiY: self.dpi,
                    bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET,
                    ..Default::default()
                };
                self.base = Some(unsafe { self.ui.p.dc.CreateBitmap(D2D_SIZE_U { width: self.pixels.0, height: self.pixels.1 }, None, 0, &props)? });
            }
            let base = self.base.clone().unwrap();
            self.ui.p.begin(&base, self.dpi);
            self.ui.layer = 0;
            self.main(w, h);
            self.ui.p.end()?;
            self.hint = match (self.ui.tip.take(), self.hint.take()) {
                (Some((r, text)), Some(old)) if old.0 == r && old.1 == text => Some(old),
                (Some((r, text)), _) => Some((r, text, now)),
                (None, _) => None,
            };
        }
        self.load_preview();
        self.ui.p.begin(target, self.dpi);
        unsafe {
            let base = self.base.as_ref().unwrap();
            self.ui.p.dc.DrawBitmap(base, None, 1.0, D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR, None, None);
        }
        self.live(w, h);
        self.ui.layer = 1;
        self.overlay(w, h);
        self.toast(w, h);
        self.tip(w, h);
        self.ui.p.end()?;
        self.ui.done();
        Ok(())
    }

    /// Two areas and a bar: lists on the left, the picture on the right, the controls below.
    fn places(&self, w: f32, h: f32) -> Places {
        let (side, bar) = (248.0, 112.0);
        let low = h - bar;
        let middle = (CAPTION + (low - CAPTION) * 0.38).round();
        Places {
            scenes: Rect::new(0.0, CAPTION + 8.0, side, middle - CAPTION - 8.0),
            sources: Rect::new(0.0, middle, side, low - middle),
            stage: Rect::new(side, 0.0, w - side, low),
            bar: Rect::new(0.0, low, w, bar),
        }
    }

    /// Where the canvas is shown.
    fn stage(&self, w: f32, h: f32) -> Rect {
        let s = self.places(w, h).stage;
        Rect::new(s.x + 24.0, CAPTION + 4.0, s.w - 48.0, s.h - CAPTION - 48.0).fit(self.project.width as f32, self.project.height as f32)
    }

    fn main(&mut self, w: f32, h: f32) {
        let c = self.ui.p.palette();
        let at = self.places(w, h);
        self.ui.p.fill(Rect::new(0.0, 0.0, w, h), 0.0, c.paper);
        self.ui.p.fill(at.stage, 0.0, c.stage);
        self.ui.p.logo(Rect::new(20.0, 14.0, 18.0, 18.0));
        self.ui.p.text(Rect::new(47.0, 4.0, 160.0, 38.0), "Takelo", Face(17.0, 600), Align::Left, c.ink);
        self.window_buttons(w);
        self.scenes(at.scenes);
        self.sources(at.sources);
        self.preview_input(self.stage(w, h));
        let recording = self.engine.record.load(Relaxed);
        // A quarter of a second, then it is over. Nothing else in the window moves by itself.
        let (to, step) = (recording as u8 as f32, if self.ui.motion { self.ui.passed * 4.0 } else { 1.0 });
        self.flip += (to - self.flip).clamp(-step, step);
        self.ui.restless |= self.flip != to;
        self.turned(at.bar, Self::bar);
    }

    /// Draws the bar. While it turns over, both looks are visible side by side; only the new one reacts.
    fn turned(&mut self, bar: Rect, paint: fn(&mut Self, Rect)) {
        let recording = self.engine.record.load(Relaxed);
        // It starts at the record button.
        let edge = bar.w * (1.0 - self.flip * self.flip * (3.0 - 2.0 * self.flip));
        for (inverted, part) in [(false, Rect { w: edge, ..bar }), (true, Rect::new(bar.x + edge, bar.y, bar.w - edge, bar.h))] {
            if part.w < 0.5 {
                continue;
            }
            let input = (self.ui.mouse, self.ui.pressed, self.ui.released, self.ui.down);
            if inverted != recording {
                (self.ui.mouse, self.ui.pressed, self.ui.released, self.ui.down) = ((-9.0, -9.0), false, false, false);
            }
            self.ui.p.inverted = inverted;
            self.ui.p.clip(part);
            paint(self, bar);
            self.ui.p.unclip();
            (self.ui.mouse, self.ui.pressed, self.ui.released, self.ui.down) = input;
        }
        self.ui.p.inverted = false;
    }

    fn window_buttons(&mut self, w: f32) {
        let c = self.ui.p.palette();
        let maximised = !self.window.is_invalid() && unsafe { IsZoomed(self.window) }.as_bool();
        if self.ui.icon_button(id("caption", 0), Rect::new(w - 188.0, 2.0, 36.0, 32.0), '\u{E713}', 15.0, "Settings", true) {
            self.overlay = if matches!(self.overlay, Overlay::Settings) { Overlay::None } else { Overlay::Settings };
        }
        for (i, glyph) in ['\u{E921}', if maximised { '\u{E923}' } else { '\u{E922}' }, '\u{E8BB}'].into_iter().enumerate() {
            let r = Rect::new(w - 46.0 * (3 - i) as f32, 0.0, 46.0, 36.0);
            let (glow, clicked) = self.ui.press(id("caption", i as u32 + 1), r);
            let close = i == 2;
            self.ui.p.fill(r, 0.0, fade(if close { c.ink } else { c.soft }, glow));
            self.ui.p.icon(r, glyph, 10.0, if close && glow > 0.5 { c.paper } else { c.ink });
            if clicked {
                self.later.push([Later::Minimise, Later::Maximise, Later::Close].into_iter().nth(i).unwrap());
            }
        }
    }

    /// One line of a list. What is chosen is inverted. Returns (clicked, double clicked, colour for its text).
    fn row(&mut self, name: u64, r: Rect, selected: bool) -> (bool, bool, Colour) {
        let over = self.ui.over(r);
        let (glow, clicked) = self.ui.press(name, r);
        let c = self.ui.p.palette();
        self.ui.p.fill(r, ROUND, fade(c.soft, glow));
        if selected {
            self.ui.p.fill(r, ROUND, c.ink);
        }
        (clicked, over && self.ui.double, if selected { c.paper } else { c.ink })
    }

    /// Scrolls a list with the mouse wheel. Returns how far it is moved up.
    fn scrolled(&mut self, name: u64, r: Rect, content: f32) -> f32 {
        let most = (content - r.h).max(0.0);
        let wheel = if self.ui.layer == self.ui.front && r.contains(self.ui.mouse.0, self.ui.mouse.1) { self.ui.wheel } else { 0.0 };
        let to = self.ui.scroll.entry(name).or_insert(0.0);
        *to = (*to - wheel * 60.0).clamp(0.0, most);
        let to = *to;
        let at = self.ui.ease(name ^ 0x99, to);
        if most > 0.0 {
            let c = self.ui.p.palette();
            let bar = (r.h * r.h / content).max(24.0);
            self.ui.p.fill(Rect::new(r.right() - 4.0, r.y + (r.h - bar) * at / most, 4.0, bar), 2.0, c.muted);
        }
        at
    }

    /// Heading of a list with its button. Returns true when something is to be added.
    fn heading(&mut self, r: Rect, text: &str, tip: &str) -> bool {
        let c = self.ui.p.palette();
        self.ui.p.text(Rect::new(20.0, r.y, 160.0, 34.0), text, HEADING, Align::Left, c.ink);
        self.ui.icon_button(id(text, 0), Rect::new(r.right() - 42.0, r.y + 1.0, 32.0, 32.0), '\u{E710}', 13.0, tip, true)
    }

    fn scenes(&mut self, r: Rect) {
        if self.heading(r, "Scenes", "New scene") {
            self.edit(|p| {
                let id = p.new_id();
                let n = (1..).find(|n| p.scenes.iter().all(|s| s.name != format!("Scene {n}"))).unwrap();
                p.scenes.push(Scene { id, name: format!("Scene {n}"), items: vec![] });
                p.active = p.scenes.len() - 1;
            });
            self.selected = None;
        }
        let list = Rect::new(8.0, r.y + 38.0, r.w - 16.0, r.h - 48.0);
        let rows: Vec<_> = self.project.scenes.iter().map(|s| (s.id, s.name.clone())).collect();
        let up = self.scrolled(id("scenes", 0), list, rows.len() as f32 * 36.0);
        self.ui.p.clip(list);
        self.ui.part = Some(list);
        for (i, (sid, name)) in rows.iter().enumerate() {
            let row = Rect::new(list.x, list.y + i as f32 * 36.0 - up, list.w, 34.0);
            let active = i == self.project.active;
            let bin = Rect::new(row.right() - 32.0, row.y + 2.0, 30.0, 30.0);
            let pen = Rect { x: bin.x - 30.0, ..bin };
            let over = self.ui.over(row);
            // The small buttons lie on top of the line, so they are asked first.
            let erase = over && rows.len() > 1 && self.ui.press(id("delete scene", *sid), bin).1;
            let rename = over && self.ui.press(id("rename scene", *sid), pen).1;
            let (clicked, double, ink) = self.row(id("scene", *sid), row, active);
            if over {
                self.ui.p.icon(pen, '\u{E8AC}', 13.0, ink);
                if rows.len() > 1 {
                    self.ui.p.icon(bin, '\u{E74D}', 13.0, ink);
                }
            }
            self.ui.p.text(Rect::new(row.x + 12.0, row.y, row.w - if over { 78.0 } else { 20.0 }, row.h), name, if active { STRONG } else { BODY }, Align::Left, ink);
            if matches!(self.overlay, Overlay::Rename { scene: true, id, .. } if id == *sid) {
                self.name_at = Some(row);
            }
            if erase {
                self.edit(|p| {
                    p.scenes.remove(i);
                    if p.active > i || p.active == p.scenes.len() {
                        p.active -= 1;
                    }
                });
                break;
            } else if rename || double {
                self.name_at = Some(row);
                self.overlay = Overlay::Rename { scene: true, id: *sid, edit: Edit::new(name) };
            } else if clicked && !active {
                self.edit(|p| p.active = i);
                self.selected = None;
            }
        }
        self.ui.part = None;
        self.ui.p.unclip();
    }

    fn sources(&mut self, r: Rect) {
        let c = self.ui.p.palette();
        if self.heading(r, "Sources", "Add a source") {
            self.open_add();
        }
        let items = self.project.scene().items.clone();
        let at = items.iter().position(|i| Some(i.id) == self.selected);
        let list = Rect::new(8.0, r.y + 38.0, r.w - 16.0, r.h - if at.is_some() { 90.0 } else { 46.0 });
        let problems = self.engine.problems.lock().unwrap().clone();
        let up = self.scrolled(id("sources", self.project.scene().id), list, items.len() as f32 * 42.0);
        self.ui.p.clip(list);
        self.ui.part = Some(list);
        for item in &items {
            let i = items.iter().position(|x| x.id == item.id).unwrap();
            let row = Rect::new(list.x, list.y + i as f32 * 42.0 - up, list.w, 40.0);
            let eye = Rect::new(row.right() - 36.0, row.y + 4.0, 32.0, 32.0);
            let clicked_eye = self.ui.press(id("eye", item.id), eye).1;
            let (clicked, double, ink) = self.row(id("source", item.id), row, self.selected == Some(item.id));
            let ink = if item.visible { ink } else { fade(ink, 0.4) };
            let problem = problems.get(&item.id).filter(|_| item.visible);
            let glyph = match item.source {
                _ if problem.is_some() => '\u{E7BA}',
                Source::Display { .. } => '\u{E7F4}',
                Source::Window { .. } => '\u{E737}',
                Source::Image { .. } => '\u{E8B9}',
                Source::Text { .. } => '\u{E8D2}',
            };
            self.ui.p.icon(Rect::new(row.x + 8.0, row.y, 24.0, row.h), glyph, 15.0, ink);
            self.ui.p.icon(eye, if item.visible { '\u{E890}' } else { '\u{ED1A}' }, 14.0, ink);
            let text = Rect::new(row.x + 40.0, row.y, row.w - 80.0, row.h);
            match problem {
                Some(why) => {
                    self.ui.p.text(Rect { y: row.y + 3.0, h: 19.0, ..text }, &item.name, BODY, Align::Left, ink);
                    self.ui.p.text(Rect { y: row.y + 20.0, h: 16.0, ..text }, why, Face(11.5, 400), Align::Left, ink);
                }
                None => self.ui.p.text(text, &item.name, BODY, Align::Left, ink),
            }
            if matches!(self.overlay, Overlay::Rename { scene: false, id, .. } if id == item.id) {
                self.name_at = Some(row);
            }
            if clicked_eye {
                self.edit(|p| p.item_mut(item.id).map(|i| i.visible = !i.visible));
            } else if double && !eye.contains(self.ui.mouse.0, self.ui.mouse.1) {
                self.name_at = Some(row);
                self.change(item);
            } else if clicked {
                self.selected = Some(item.id);
                self.dirty = true;
            }
        }
        self.ui.part = None;
        self.ui.p.unclip();

        // Tools for the chosen source. Without one there is nothing they could do, so they are not shown.
        let Some(i) = at else { return };
        let y = r.bottom() - 44.0;
        let tools = [('\u{E70E}', "Bring forward", i > 0), ('\u{E70D}', "Send back", i + 1 < items.len()), ('\u{E740}', "Fill the picture", true), ('\u{E8AC}', "Rename or change", true), ('\u{E74D}', "Remove", true)];
        for (n, (glyph, tip, enabled)) in tools.into_iter().enumerate() {
            let b = Rect::new(12.0 + n as f32 * (r.w - 24.0 - 36.0) / 4.0, y, 36.0, 34.0);
            if self.ui.icon_button(id("tool", n as u32), b, glyph, 13.0, tip, enabled) {
                match n {
                    0 => self.edit(|p| p.scene_mut().items.swap(i, i - 1)),
                    1 => self.edit(|p| p.scene_mut().items.swap(i, i + 1)),
                    2 => self.fill_canvas(items[i].id),
                    3 => self.change(&items[i]),
                    _ => self.remove(items[i].id),
                }
            }
        }
        let _ = c;
    }

    fn change(&mut self, item: &Item) {
        self.overlay = match &item.source {
            Source::Text { text, colour } => Overlay::Text { id: Some(item.id), edit: Edit::new(text), colour: *colour },
            _ => Overlay::Rename { scene: false, id: item.id, edit: Edit::new(&item.name) },
        };
    }

    fn remove(&mut self, item: u32) {
        self.edit(|p| p.scene_mut().items.retain(|i| i.id != item));
        self.selected = None;
    }

    fn natural(&self, item: &Item) -> (f32, f32) {
        self.engine.sizes.lock().unwrap().get(&item.id).copied().unwrap_or((item.area.w, item.area.h))
    }

    fn fill_canvas(&mut self, item: u32) {
        let Some(i) = self.project.scene().items.iter().find(|i| i.id == item).cloned() else { return };
        let (w, h) = self.natural(&i);
        self.edit(|p| {
            let area = p.canvas().fit(w, h);
            p.item_mut(item).map(|i| i.area = area)
        });
    }

    fn add(&mut self, name: String, source: Source) {
        let new = self.edit(|p| {
            let (id, area) = (p.new_id(), p.canvas());
            p.scene_mut().items.insert(0, Item { id, name, source, area, visible: true, place: true });
            id
        });
        self.selected = Some(new);
    }

    fn open_add(&mut self) {
        let list = monitors(&self.engine.gpu).into_iter().map(|m| (m.device, m.label)).collect();
        self.overlay = Overlay::Add { windows: system::windows(), monitors: list };
        self.ui.scroll.remove(&id("add", 0));
    }

    /// Selecting, moving and resizing directly in the preview.
    fn preview_input(&mut self, stage: Rect) {
        let k = stage.w / self.project.width as f32;
        let (x, y) = ((self.ui.mouse.0 - stage.x) / k, (self.ui.mouse.1 - stage.y) / k);
        if let Some(d) = self.drag {
            self.pull_at(d, x, y, k);
            if !self.ui.down {
                self.drag = None;
            }
            return;
        }
        if self.ui.layer != self.ui.front || self.ui.active != 0 || !stage.inset(-14.0).contains(self.ui.mouse.0, self.ui.mouse.1) {
            return;
        }
        let items = self.project.scene().items.clone();
        let content = |s: &Self, i: &Item| {
            let (w, h) = s.natural(i);
            i.area.fit(w, h)
        };
        if let Some(i) = items.iter().find(|i| Some(i.id) == self.selected && i.visible) {
            let a = content(self, i);
            for (right, bottom) in [(false, false), (true, false), (false, true), (true, true)] {
                let (cx, cy) = (if right { a.right() } else { a.x }, if bottom { a.bottom() } else { a.y });
                if (x - cx).abs() < 12.0 / k && (y - cy).abs() < 12.0 / k {
                    self.ui.pointer = if right == bottom { Pointer::Slope } else { Pointer::Slant };
                    if self.ui.pressed {
                        self.drag = Some(Drag::Size { id: i.id, right, bottom, start: a });
                    }
                    return;
                }
            }
        }
        // The selected source can be moved even when another one covers it.
        let under = |i: &&Item| i.visible && content(self, i).contains(x, y);
        let hit = items.iter().filter(under).find(|i| Some(i.id) == self.selected).or_else(|| items.iter().find(under)).cloned();
        if let Some(i) = &hit {
            self.ui.pointer = Pointer::Move;
            if self.ui.pressed {
                self.drag = Some(Drag::Move { id: i.id, dx: x - i.area.x, dy: y - i.area.y });
            }
        }
        if self.ui.pressed {
            self.selected = hit.map(|i| i.id);
            self.dirty = true;
        }
    }

    fn pull_at(&mut self, d: Drag, x: f32, y: f32, k: f32) {
        let canvas = self.project.canvas();
        let near = 9.0 / k;
        let snap = |v: f32, lines: &[f32]| lines.iter().copied().find(|l| (v - l).abs() < near).unwrap_or(v);
        match d {
            Drag::Move { id, dx, dy } => {
                self.ui.pointer = Pointer::Move;
                let Some(i) = self.project.item_mut(id).cloned() else { return };
                let (w, h) = self.natural(&i);
                let a = i.area.fit(w, h);
                let (ox, oy) = (a.x - i.area.x, a.y - i.area.y);
                let nx = snap(x - dx + ox, &[0.0, canvas.w - a.w, (canvas.w - a.w) / 2.0]);
                let ny = snap(y - dy + oy, &[0.0, canvas.h - a.h, (canvas.h - a.h) / 2.0]);
                if (nx - ox, ny - oy) != (i.area.x, i.area.y) {
                    self.edit(|p| p.item_mut(id).map(|i| (i.area.x, i.area.y) = (nx - ox, ny - oy)));
                }
            }
            Drag::Size { id, right, bottom, start } => {
                self.ui.pointer = if right == bottom { Pointer::Slope } else { Pointer::Slant };
                let (fx, fy) = (if right { start.x } else { start.right() }, if bottom { start.y } else { start.bottom() });
                let (x, y) = (snap(x, &[0.0, canvas.w]), snap(y, &[0.0, canvas.h]));
                // The opposite corner stays, and so do the proportions.
                let (w, h) = (if right { x - fx } else { fx - x }, if bottom { y - fy } else { fy - y });
                let k = (w / start.w).max(h / start.h).max(24.0 / start.w.min(start.h)).min(12.0);
                let (w, h) = (start.w * k, start.h * k);
                let area = Rect::new(if right { fx } else { fx - w }, if bottom { fy } else { fy - h }, w, h);
                self.edit(|p| p.item_mut(id).map(|i| i.area = area));
            }
        }
    }

    /// Places in the bar: the two sounds, the clips, the record button.
    fn bar_places(bar: Rect) -> [Rect; 4] {
        let record = Rect::new(bar.right() - 24.0 - 150.0, bar.y + 31.0, 150.0, 50.0);
        let clips = Rect::new(record.x - 28.0 - 176.0, bar.y, 176.0, bar.h);
        let from = bar.x + 216.0;
        let wide = (clips.x - 32.0 - from - 32.0) / 2.0;
        [Rect::new(from, bar.y, wide, bar.h), Rect::new(from + wide + 32.0, bar.y, wide, bar.h), clips, record]
    }

    fn fader_place(r: Rect) -> Rect {
        Rect::new(r.x + 5.0, r.y + 60.0, r.w - 10.0, 32.0)
    }

    /// The controls. What moves all the time is painted by `bar_live`.
    fn bar(&mut self, bar: Rect) {
        let c = self.ui.p.palette();
        self.ui.p.fill(bar, 0.0, c.paper);
        if !self.ui.p.inverted {
            self.ui.p.fill(Rect { h: 1.0, ..bar }, 0.0, c.line);
        }
        let [desktop, mic, clips, record] = Self::bar_places(bar);
        for (i, r) in [desktop, mic].into_iter().enumerate() {
            let mut ch = if i == 0 { self.project.desktop } else { self.project.mic };
            let b = Rect::new(r.x, r.y + 18.0, 34.0, 34.0);
            let clicked = self.ui.icon_button(id("mute", i as u32), b, [if ch.on { '\u{E767}' } else { '\u{E74F}' }, '\u{E720}'][i], 17.0, if ch.on { "Switch off" } else { "Switch on" }, true);
            if i == 1 && !ch.on {
                self.ui.p.line((b.x + 8.0, b.bottom() - 8.0), (b.right() - 8.0, b.y + 8.0), c.paper, 4.5);
                self.ui.p.line((b.x + 8.0, b.bottom() - 8.0), (b.right() - 8.0, b.y + 8.0), c.ink, 1.5);
            }
            let problem = self.engine.sound_problem[i].lock().unwrap().clone();
            let state = if !ch.on { "Off".into() } else if !problem.is_empty() { problem } else { format!("{:.0} %", ch.volume * 100.0) };
            let room = self.ui.p.width(&state, SMALL).min(r.w * 0.55) + 4.0;
            self.ui.p.text(Rect::new(b.right() + 8.0, b.y, r.w - 48.0 - room, 34.0), ["PC sound", if r.w < 200.0 { "Mic" } else { "Microphone" }][i], STRONG, Align::Left, c.ink);
            self.ui.p.text(Rect::new(r.right() - room, b.y, room, 34.0), &state, SMALL, Align::Right, c.muted);
            let changed = self.ui.fader(id("volume", i as u32), Self::fader_place(r), &mut ch.volume, ch.on);
            if clicked || changed {
                ch.on ^= clicked;
                self.edit(|p| *if i == 0 { &mut p.desktop } else { &mut p.mic } = ch);
            }
        }

        let mut on = self.project.replay_on;
        if self.ui.toggle(id("replay", 0), Rect::new(clips.x, clips.y + 18.0, clips.w, 34.0), "Instant clips", &mut on) {
            self.edit(|p| p.replay_on = on);
        }
        let length = span(self.project.replay_seconds);
        let b = Rect::new(clips.x, clips.y + 58.0, clips.w, 36.0);
        if on {
            let (glow, clicked) = self.ui.press(id("clip", 0), b);
            self.ui.p.fill(b, ROUND, c.stage);
            // Fills up until a whole clip is there.
            self.ui.p.clip(Rect { w: b.w * self.clip_part, ..b });
            self.ui.p.fill(b, ROUND, c.soft);
            self.ui.p.unclip();
            self.ui.p.fill(b, ROUND, fade(c.line, glow));
            self.ui.p.text(b, &format!("Save last {length}"), STRONG, Align::Centre, c.ink);
            if clicked {
                self.engine.clip.store(true, Relaxed);
            }
        } else {
            self.ui.p.text(b, &format!("Keeps the last {length}"), SMALL, Align::Left, c.muted);
        }

        let recording = self.ui.p.inverted;
        let (glow, clicked) = self.ui.press(id("record", 0), record);
        self.ui.p.fill(record, 25.0, c.ink);
        self.ui.p.outline(record.inset(-4.0 * glow), 25.0 + 4.0 * glow, fade(c.ink, glow), 1.5);
        let (x, y) = (record.x + 36.0, record.y + record.h / 2.0);
        if recording {
            self.ui.p.fill(Rect::new(x - 6.5, y - 6.5, 13.0, 13.0), 1.0, c.paper);
        } else {
            self.ui.p.dot(x, y, 7.0, c.paper);
        }
        self.ui.p.text(Rect::new(x + 18.0, record.y, 90.0, record.h), if recording { "Stop" } else { "Record" }, HEADING, Align::Left, c.paper);
        if clicked {
            self.engine.record.fetch_xor(true, Relaxed);
            self.dirty = true;
        }
    }

    fn bar_live(&mut self, bar: Rect) {
        let c = self.ui.p.palette();
        let [desktop, mic, ..] = Self::bar_places(bar);
        for (i, r) in [desktop, mic].into_iter().enumerate() {
            let ch = if i == 0 { self.project.desktop } else { self.project.mic };
            let f = Self::fader_place(r);
            let y = f.y + f.h / 2.0;
            for side in 0..2 {
                let track = Rect::new(f.x, y - 4.0 + side as f32 * 5.0, f.w, 3.0);
                self.ui.p.fill(track, 0.0, if ch.on { c.line } else { c.soft });
                self.ui.p.fill(Rect { w: track.w * self.levels[i][side], ..track }, 0.0, c.ink);
            }
            let x = f.x + f.w * ch.volume;
            self.ui.p.fill(Rect::new(x - 5.0, y - 14.0, 10.0, 28.0), 4.0, c.paper);
            self.ui.p.fill(Rect::new(x - 2.5, y - 11.5, 5.0, 23.0), 2.0, if ch.on { c.ink } else { c.line });
        }
        let recording = self.stats.recording;
        let s = if recording { self.stats.seconds as u64 } else { 0 };
        let time = format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60);
        self.ui.p.digits(24.0, bar.y + 18.0, 46.0, &time, NUMBERS, c.ink);
        let size = recording.then(|| size_text(self.stats.bytes));
        let free = self.free.map(|f| format!("{} free", size_text(f)));
        let line = size.into_iter().chain(free).collect::<Vec<_>>().join(", ");
        self.ui.p.text(Rect::new(24.0, bar.y + 66.0, 180.0, 22.0), &line, SMALL, Align::Left, c.muted);
    }


    /// What changes all the time.
    fn live(&mut self, w: f32, h: f32) {
        let c = self.ui.p.palette();
        let at = self.places(w, h);
        let stage = self.stage(w, h);
        self.ui.p.fill(stage, 0.0, 0xFF000000);
        if let Some((_, b)) = &self.preview {
            self.ui.p.show(b, stage);
        }
        // The chosen source. A white line between two black ones is visible on every picture.
        let k = stage.w / self.project.width as f32;
        if let Some(i) = self.project.scene().items.iter().find(|i| Some(i.id) == self.selected && i.visible && !i.place).cloned() {
            let (nw, nh) = self.natural(&i);
            let a = i.area.fit(nw, nh);
            let r = Rect::new(stage.x + a.x * k, stage.y + a.y * k, a.w * k, a.h * k);
            self.ui.p.clip(stage.inset(-6.0));
            self.ui.p.outline(r.inset(-2.0), 0.0, 0xFF000000, 4.0);
            self.ui.p.outline(r.inset(-1.0), 0.0, 0xFFFFFFFF, 2.0);
            for (x, y) in [(r.x, r.y), (r.right(), r.y), (r.x, r.bottom()), (r.right(), r.bottom())] {
                self.ui.p.fill(Rect::new(x - 6.0, y - 6.0, 12.0, 12.0), 0.0, 0xFF000000);
                self.ui.p.fill(Rect::new(x - 4.5, y - 4.5, 9.0, 9.0), 0.0, 0xFFFFFFFF);
            }
            self.ui.p.unclip();
        }
        if self.project.scene().items.is_empty() {
            let y = stage.y + stage.h / 2.0;
            self.ui.p.text(Rect::new(stage.x, y - 50.0, stage.w, 30.0), "Nothing to record yet", HEADING, Align::Centre, 0xFFFFFFFF);
            let dark = std::mem::replace(&mut self.ui.p.dark, true);
            if self.ui.button(id("first", 0), Rect::new(stage.x + stage.w / 2.0 - 75.0, y - 8.0, 150.0, 38.0), "Add a source", Look::Solid, true) {
                self.open_add();
            }
            self.ui.p.dark = dark;
        }
        // Below the picture, in line with its edges
        let line = Rect::new(stage.x, stage.bottom() + 6.0, stage.w, 24.0);
        let p = &self.project;
        let mut left = format!("{} x {}, {} fps", p.width, p.height, p.fps);
        if self.stats.lost > 0 && self.engine.session_start.load(Relaxed) != 0 {
            left += &format!(", {} left out", self.stats.lost);
        }
        if self.stats.encoder.starts_with("Windows") {
            left += ", without help from the graphics card";
        }
        self.ui.p.text(Rect { w: line.w * 0.5, ..line }, &left, SMALL, Align::Left, c.muted);
        let right = format!("Processor {:.1} %    Memory {} MB", self.load.2, self.load.3 >> 20);
        self.ui.p.text(Rect::new(line.x + line.w * 0.5, line.y, line.w * 0.5, line.h), &right, SMALL, Align::Right, c.muted);

        let fresh = *self.engine.levels.lock().unwrap();
        for (old, new) in self.levels.iter_mut().flatten().zip(fresh.into_iter().flatten()) {
            let level = if new > 0.0 { ((20.0 * new.log10() + 60.0) / 60.0).clamp(0.0, 1.0) } else { 0.0 };
            *old = level.max(*old - self.ui.passed * 1.1);
        }
        self.turned(at.bar, Self::bar_live);
    }

    /// A page in place of the picture. Returns the column for its content.
    fn page(&mut self, w: f32, h: f32, title: &str) -> Rect {
        let c = self.ui.p.palette();
        let s = self.places(w, h).stage;
        self.ui.p.fill(s, 0.0, c.stage);
        self.window_buttons(w);
        let r = Rect::new(s.x + 40.0, CAPTION + 10.0, (s.w - 80.0).min(640.0), s.h - CAPTION - 10.0);
        self.ui.p.text(Rect::new(r.x, r.y, r.w - 120.0, 40.0), title, TITLE, Align::Left, c.ink);
        r
    }

    fn overlay(&mut self, w: f32, h: f32) {
        let mut o = std::mem::replace(&mut self.overlay, Overlay::None);
        let stay = match &mut o {
            Overlay::None => false,
            Overlay::Add { windows, monitors } => self.add_page(w, h, windows, monitors),
            Overlay::Settings => self.settings_page(w, h),
            Overlay::Rename { scene, id, edit } => self.rename(*scene, *id, edit),
            Overlay::Text { id, edit, colour } => self.text_page(w, h, *id, edit, colour),
            Overlay::Quit => self.quit_question(w, h),
        };
        if stay && matches!(self.overlay, Overlay::None) {
            self.overlay = o;
        } else if !stay {
            self.dirty = true;
        }
    }

    fn closes(&mut self, w: f32, h: f32, r: Rect) -> bool {
        let done = self.ui.button(id("done", 0), Rect::new(r.right() - 90.0, r.y + 1.0, 90.0, 36.0), "Close", Look::Quiet, true);
        let outside = self.ui.pressed && !self.places(w, h).stage.contains(self.ui.mouse.0, self.ui.mouse.1);
        done || outside || self.ui.keys.contains(&Key::Escape)
    }

    fn add_page(&mut self, w: f32, h: f32, windows: &[WindowInfo], monitors: &[(String, String)]) -> bool {
        let c = self.ui.p.palette();
        enum Row<'a> {
            Head(&'a str),
            Pick(char, String, String, Option<Source>),
        }
        let mut rows = vec![Row::Head("Monitors")];
        rows.extend(monitors.iter().map(|(device, label)| Row::Pick('\u{E7F4}', label.clone(), String::new(), Some(Source::Display { device: device.clone() }))));
        rows.push(Row::Head("Picture and text"));
        rows.push(Row::Pick('\u{E8B9}', "Picture from a file".into(), String::new(), None));
        rows.push(Row::Pick('\u{E8D2}', "Text".into(), String::new(), None));
        if !windows.is_empty() {
            rows.push(Row::Head("Program windows"));
        }
        for x in windows {
            let source = Source::Window { exe: x.exe.clone(), class: x.class.clone(), title: x.title.clone() };
            rows.push(Row::Pick('\u{E737}', x.title.clone(), x.exe.clone(), Some(source)));
        }
        let height = |r: &Row| if matches!(r, Row::Head(_)) { 36.0 } else { 42.0 };
        let content: f32 = rows.iter().map(height).sum();
        let r = self.page(w, h, "Add a source");
        if self.closes(w, h, r) {
            return false;
        }
        let list = Rect::new(r.x - 10.0, r.y + 54.0, r.w + 20.0, r.h - 62.0);
        let up = self.scrolled(id("add", 0), list, content);
        self.ui.p.clip(list);
        self.ui.part = Some(list);
        let (mut y, mut chosen) = (list.y - up, None);
        for (n, row) in rows.into_iter().enumerate() {
            let line = Rect::new(list.x, y, list.w - 10.0, 40.0);
            y += height(&row);
            match row {
                Row::Head(text) => self.ui.p.text(Rect::new(line.x + 10.0, line.y + 6.0, 300.0, 28.0), text, SMALL, Align::Left, c.muted),
                Row::Pick(glyph, label, side, source) => {
                    let (clicked, ..) = self.row(id("pick", n as u32), line, false);
                    self.ui.p.icon(Rect::new(line.x + 10.0, line.y, 24.0, 40.0), glyph, 16.0, c.ink);
                    let room = if side.is_empty() { 0.0 } else { 150.0 };
                    self.ui.p.text(Rect::new(line.x + 46.0, line.y, line.w - 56.0 - room, 40.0), &label, BODY, Align::Left, c.ink);
                    self.ui.p.text(Rect::new(line.right() - 150.0, line.y, 140.0, 40.0), &side, SMALL, Align::Right, c.muted);
                    if clicked {
                        chosen = Some((glyph, label, side, source));
                    }
                }
            }
        }
        self.ui.part = None;
        self.ui.p.unclip();
        let Some((glyph, label, side, source)) = chosen else { return true };
        match source {
            Some(Source::Window { .. }) => {
                let program = side.trim_end_matches(".exe");
                self.add(if program.is_empty() { label } else { program.to_string() }, source.unwrap());
            }
            Some(s) => self.add(label.split(" (").next().unwrap_or("Monitor").to_string(), s),
            None if glyph == '\u{E8B9}' => self.later.push(Later::PickPicture),
            None => self.overlay = Overlay::Text { id: None, edit: Edit::new(""), colour: 0xFFFFFF },
        }
        false
    }

    /// The name is changed where it stands. A click elsewhere saves it, like Enter.
    fn rename(&mut self, scene: bool, target: u32, edit: &mut Edit) -> bool {
        let Some(at) = self.name_at else { return false };
        let mut result = self.ui.field(at, edit);
        if self.ui.pressed && !at.contains(self.ui.mouse.0, self.ui.mouse.1) {
            result = Some(true);
        }
        let name = edit.text.trim().to_string();
        if result == Some(true) && !name.is_empty() {
            self.edit(|p| {
                if scene {
                    p.scenes.iter_mut().filter(|s| s.id == target).for_each(|s| s.name = name.clone());
                } else {
                    p.scenes.iter_mut().flat_map(|s| &mut s.items).filter(|i| i.id == target).for_each(|i| i.name = name.clone());
                }
            });
        }
        result.is_none()
    }

    fn text_page(&mut self, w: f32, h: f32, target: Option<u32>, edit: &mut Edit, colour: &mut u32) -> bool {
        let c = self.ui.p.palette();
        let r = self.page(w, h, "Text");
        if self.closes(w, h, r) {
            return false;
        }
        let mut result = self.ui.field(Rect::new(r.x, r.y + 62.0, r.w, 42.0), edit);
        for (i, v) in [0xFFFFFFu32, 0x000000, 0xE5383B, 0xF5A524, 0x2FB886, 0x4C8DFF, 0x8C6BFF, 0xFF6FA3].into_iter().enumerate() {
            let spot = Rect::new(r.x + i as f32 * 42.0, r.y + 122.0, 34.0, 34.0);
            let (_, clicked) = self.ui.press(id("colour", i as u32), spot);
            if *colour == v {
                self.ui.p.outline(spot, ROUND, c.ink, 2.0);
            }
            self.ui.p.fill(spot.inset(4.0), 3.0, c.muted);
            self.ui.p.fill(spot.inset(5.0), 2.0, 0xFF000000 | v);
            if clicked {
                *colour = v;
            }
        }
        let ready = !edit.text.trim().is_empty();
        if self.ui.button(id("yes", 1), Rect::new(r.x, r.y + 178.0, 150.0, 40.0), if target.is_some() { "Save text" } else { "Add text" }, Look::Solid, ready) {
            result = Some(true);
        }
        if result == Some(true) && !ready {
            result = None;
        }
        if result == Some(true) {
            let (text, colour) = (edit.text.trim().to_string(), *colour);
            let name: String = text.chars().take(24).collect();
            let source = Source::Text { text, colour };
            match target {
                None => self.add(name, source),
                Some(t) => {
                    self.edit(|p| p.item_mut(t).map(|i| (i.name, i.source) = (name, source)));
                }
            }
        }
        result.is_none()
    }

    /// Takes the place of the bar, where the running recording is shown anyway.
    fn quit_question(&mut self, w: f32, h: f32) -> bool {
        let bar = self.places(w, h).bar;
        self.ui.p.inverted = true;
        let c = self.ui.p.palette();
        self.ui.p.fill(bar, 0.0, c.paper);
        self.ui.p.text(Rect::new(24.0, bar.y + 26.0, w - 420.0, 30.0), "Takelo is still recording", Face(20.0, 600), Align::Left, c.ink);
        self.ui.p.text(Rect::new(24.0, bar.y + 56.0, w - 420.0, 24.0), "The video is saved before the window closes.", BODY, Align::Left, c.muted);
        let y = bar.y + 34.0;
        let back = self.ui.button(id("no", 2), Rect::new(w - 24.0 - 160.0 - 12.0 - 150.0, y, 150.0, 44.0), "Keep recording", Look::Quiet, true);
        if self.ui.button(id("yes", 2), Rect::new(w - 24.0 - 160.0, y, 160.0, 44.0), "Save and close", Look::Solid, true) {
            self.later.push(Later::Quit);
        }
        self.ui.p.inverted = false;
        !(back || self.ui.keys.contains(&Key::Escape))
    }

    fn settings_page(&mut self, w: f32, h: f32) -> bool {
        let c = self.ui.p.palette();
        let content = 516.0f32;
        let r = self.page(w, h, "Settings");
        if self.catching.is_none() && self.closes(w, h, r) {
            return false;
        }
        let list = Rect::new(r.x - 4.0, r.y + 58.0, r.w + 20.0, r.h - 66.0);
        let up = self.scrolled(id("settings", 0), list, content);
        self.ui.p.clip(list);
        self.ui.part = Some(list);
        let (x, right) = (r.x, r.x + 200.0);
        let wide = r.right() - right;
        let mut y = list.y + 2.0 - up;
        let locked = self.engine.record.load(Relaxed);
        let mut label = |s: &mut Self, text: &str, step: f32| -> Rect {
            s.ui.p.text(Rect::new(x, y, 190.0, 34.0), text, BODY, Align::Left, c.ink);
            let r = Rect::new(right, y, wide, 34.0);
            y += step;
            r
        };
        let mut p = self.project.clone();

        let sizes = [(1280, 720), (1920, 1080), (2560, 1440), (3840, 2160)];
        let r1 = label(self, "Picture size", 42.0);
        let mut n = sizes.iter().position(|s| *s == (p.width, p.height)).unwrap_or(9);
        if self.ui.segments("size", r1, &["720p", "1080p", "1440p", "4K"], &mut n, !locked) {
            p.resize(sizes[n].0, sizes[n].1);
        }
        let r1 = label(self, "Frames per second", 42.0);
        let mut n = [30, 60, 120].iter().position(|f| *f == p.fps).unwrap_or(9);
        if self.ui.segments("fps", r1, &["30", "60", "120"], &mut n, !locked) {
            p.fps = [30, 60, 120][n];
        }
        let r1 = label(self, "Quality", 38.0);
        let mut n = p.quality as usize;
        if self.ui.segments("quality", r1, &["Small files", "Good", "Best"], &mut n, !locked) {
            p.quality = n as u32;
        }
        let most = (p.bitrate() as u64 + 192_000) / 8 * 60;
        let note = if locked { "Size, speed and quality are fixed while recording.".into() } else { format!("At most about {} per minute, much less when little moves.", size_text(most)) };
        let r1 = label(self, "", 32.0);
        self.ui.p.text(Rect { h: 18.0, ..r1 }, &note, SMALL, Align::Left, c.muted);
        let lengths = [15, 30, 60, 120, 300];
        let r1 = label(self, "Length of instant clips", 42.0);
        let mut n = lengths.iter().position(|f| *f == p.replay_seconds).unwrap_or(9);
        if self.ui.segments("length", r1, &["15 s", "30 s", "1 min", "2 min", "5 min"], &mut n, true) {
            p.replay_seconds = lengths[n];
        }
        let r1 = label(self, "Save in", 56.0);
        let folder = p.output_folder().display().to_string();
        self.ui.p.text(Rect { w: r1.w - 186.0, ..r1 }, &folder, SMALL, Align::Left, c.muted);
        if self.ui.button(id("open", 0), Rect::new(r1.right() - 178.0, r1.y, 84.0, 34.0), "Open", Look::Quiet, true) {
            self.later.push(Later::Show(p.output_folder()));
        }
        if self.ui.button(id("change", 0), Rect::new(r1.right() - 86.0, r1.y, 86.0, 34.0), "Change", Look::Quiet, true) {
            self.later.push(Later::PickFolder);
        }
        for (i, text) in ["Start or stop recording", "Save an instant clip", "Microphone on or off"].into_iter().enumerate() {
            let r1 = label(self, text, if i == 2 { 56.0 } else { 42.0 });
            let b = Rect { w: 190.0, ..r1 };
            let catching = self.catching == Some(i);
            let name = if catching { "Press the keys...".into() } else { system::key_name(p.keys[i]) };
            if self.ui.button(id("key", i as u32), b, &name, if catching { Look::Solid } else { Look::Quiet }, true) {
                self.catching = if catching { None } else { Some(i) };
            }
            if !self.keys_work[i] && !catching {
                self.ui.p.text(Rect::new(b.right() + 14.0, b.y, r1.w - 204.0, 34.0), "Used by another program", SMALL, Align::Left, c.ink);
            } else if catching {
                self.ui.p.text(Rect::new(b.right() + 14.0, b.y, r1.w - 204.0, 34.0), "Delete: no keys", SMALL, Align::Left, c.muted);
            }
        }
        let r1 = label(self, "Design", 48.0);
        let designs = ["system", "light", "dark"];
        let mut n = designs.iter().position(|d| *d == p.theme).unwrap_or(0);
        if self.ui.segments("design", r1, &["Like Windows", "White", "Black"], &mut n, true) {
            p.theme = designs[n].into();
        }
        let r1 = label(self, "", 36.0);
        self.ui.toggle(id("cursor", 0), Rect::new(x, r1.y, 560.0, 34.0), "Show the mouse pointer in recordings", &mut p.cursor);
        let r1 = label(self, "", 36.0);
        self.ui.toggle(id("hide", 0), Rect::new(x, r1.y, 560.0, 34.0), "Hide this window in recordings, screenshots and video calls", &mut p.hide_self);
        self.ui.part = None;
        self.ui.p.unclip();
        if p != self.project {
            // The engine may have placed a source meanwhile, so only take over what can be changed here.
            self.edit(|now| {
                if (p.width, p.height) != (now.width, now.height) {
                    now.resize(p.width, p.height);
                }
                (now.fps, now.quality, now.replay_seconds, now.cursor, now.hide_self) = (p.fps, p.quality, p.replay_seconds, p.cursor, p.hide_self);
                now.theme = p.theme;
            });
            self.apply_window();
        }
        true
    }

    fn toast(&mut self, w: f32, h: f32) {
        let Some((notice, since)) = &self.toast else { return };
        let age = since.elapsed().as_secs_f32();
        if age > if notice.bad { 9.0 } else { 6.0 } {
            self.toast = None;
            return;
        }
        let (text, bad, file) = (notice.text.clone(), notice.bad, notice.file.clone());
        let s = self.places(w, h).stage;
        let show = if file.is_some() { 84.0 } else { 0.0 };
        let wide = (self.ui.p.width(&text, STRONG) + 64.0 + show).min(s.w - 48.0);
        let rise = if self.ui.motion { (1.0 - age * 6.0).max(0.0) * 12.0 } else { 0.0 };
        let r = Rect::new(s.x + (s.w - wide) / 2.0, s.bottom() - 96.0 + rise, wide, 46.0);
        self.ui.p.inverted = true;
        let c = self.ui.p.palette();
        self.ui.p.fill(r.inset(-1.0), ROUND + 1.0, c.line);
        self.ui.p.fill(r, ROUND, c.paper);
        self.ui.p.icon(Rect::new(r.x + 14.0, r.y, 20.0, r.h), if bad { '\u{E7BA}' } else { '\u{E73E}' }, 15.0, c.ink);
        self.ui.p.text(Rect::new(r.x + 44.0, r.y, r.w - 56.0 - show, r.h), &text, STRONG, Align::Left, c.ink);
        let layer = std::mem::replace(&mut self.ui.layer, self.ui.front);
        if let Some(f) = file
            && self.ui.button(id("show", 0), Rect::new(r.right() - 80.0, r.y + 6.0, 74.0, 34.0), "Show", Look::Quiet, true)
        {
            self.later.push(Later::Show(f));
            self.toast = None;
        }
        self.ui.layer = layer;
        self.ui.p.inverted = false;
    }

    fn tip(&mut self, w: f32, h: f32) {
        let Some((r, text, since)) = &self.hint else { return };
        if since.elapsed() < Duration::from_millis(450) || self.ui.front != 0 || self.ui.down {
            return;
        }
        let (r, text) = (*r, text.clone());
        let c = self.ui.p.palette();
        let wide = self.ui.p.width(&text, SMALL) + 20.0;
        let x = (r.x + (r.w - wide) / 2.0).clamp(6.0, w - wide - 6.0);
        let y = if r.bottom() + 36.0 > h { r.y - 32.0 } else { r.bottom() + 6.0 };
        let b = Rect::new(x, y, wide, 26.0);
        self.ui.p.fill(b, 4.0, c.ink);
        self.ui.p.text(b, &text, SMALL, Align::Centre, c.paper);
    }

    // ---- everything else ----

    fn housekeeping(&mut self) {
        let e = self.engine.clone();
        let stats = e.stats.lock().unwrap().clone();
        if stats.recording != self.stats.recording {
            self.dirty = true;
        }
        self.stats = stats;
        let part = (self.stats.clip as f32 / self.project.replay_seconds as f32).clamp(0.0, 1.0);
        if (part - self.clip_part).abs() > 0.01 || (part == 1.0) != (self.clip_part == 1.0) {
            (self.clip_part, self.dirty) = (part, true);
        }
        if let Some(n) = e.notices.lock().unwrap().pop_front() {
            self.toast = Some((n, Instant::now()));
            self.dirty = true;
        }
        self.pull();
        if self.save_at.is_some_and(|t| Instant::now() >= t) {
            self.save();
        }
        if self.load.0.elapsed() > Duration::from_secs(1) || self.load.1 == 0 {
            let cycles = system::cycles();
            let seconds = self.load.0.elapsed().as_secs_f64();
            let cores = std::thread::available_parallelism().map_or(1, |n| n.get()) as f64;
            let load = if self.load.1 == 0 { 0.0 } else { (cycles - self.load.1) as f64 / system::cycles_per_second() / seconds / cores * 100.0 };
            self.load = (Instant::now(), cycles, load as f32, system::memory());
            self.free = system::free_space(&self.project.output_folder());
        }
    }

    pub fn apply_window(&mut self) {
        if self.window.is_invalid() {
            return;
        }
        let how = if self.project.hide_self { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE };
        unsafe {
            let _ = SetWindowDisplayAffinity(self.window, how);
        }
    }

    pub fn register_keys(&mut self) {
        for i in 0..3 {
            let k = self.project.keys[i];
            unsafe {
                let _ = UnregisterHotKey(Some(self.window), i as i32);
                self.keys_work[i] = k == 0 || self.catching.is_some() || RegisterHotKey(Some(self.window), i as i32, HOT_KEY_MODIFIERS(k >> 16) | MOD_NOREPEAT, k & 0xFFFF).is_ok();
            }
        }
        self.dirty = true;
    }

    fn hotkey(&mut self, i: usize) {
        match i {
            0 => {
                self.engine.record.fetch_xor(true, Relaxed);
            }
            1 => self.engine.clip.store(true, Relaxed),
            _ => self.edit(|p| p.mic.on = !p.mic.on),
        }
        self.dirty = true;
    }

    /// Returns true when the key was used.
    fn key(&mut self, code: u32) -> bool {
        let held = |k: VIRTUAL_KEY| unsafe { GetKeyState(k.0 as i32) } < 0;
        let (ctrl, shift, alt) = (held(VK_CONTROL), held(VK_SHIFT), held(VK_MENU));
        self.dirty = true;
        if let Some(i) = self.catching {
            if matches!(code, 0x10..=0x12 | 0x5B | 0x5C | 0xA0..=0xA5) {
                return true; // still waiting for the real key
            }
            let mods = alt as u32 | (ctrl as u32) << 1 | (shift as u32) << 2;
            match code {
                0x1B => {}
                0x08 | 0x2E if mods == 0 => self.edit(|p| p.keys[i] = 0),
                _ => self.edit(|p| {
                    // One combination can only do one thing.
                    let new = mods << 16 | code;
                    p.keys.iter_mut().filter(|k| **k == new).for_each(|k| *k = 0);
                    p.keys[i] = new;
                }),
            }
            self.catching = None;
            self.register_keys();
            return true;
        }
        let key = match code {
            0x25 => Key::Left(shift),
            0x27 => Key::Right(shift),
            0x26 => Key::Up,
            0x28 => Key::Down,
            0x24 => Key::Home,
            0x23 => Key::End,
            0x08 => Key::Back,
            0x2E => Key::Delete,
            0x0D => Key::Enter,
            0x1B => Key::Escape,
            0x41 if ctrl && !alt => Key::All,
            _ => return false,
        };
        if matches!(self.overlay, Overlay::None) {
            if let Some(s) = self.selected {
                let step = if shift { 10.0 } else { 1.0 };
                let (dx, dy) = match key {
                    Key::Left(_) => (-step, 0.0),
                    Key::Right(_) => (step, 0.0),
                    Key::Up => (0.0, -step),
                    Key::Down => (0.0, step),
                    Key::Delete => {
                        self.remove(s);
                        return true;
                    }
                    Key::Escape => {
                        self.selected = None;
                        return true;
                    }
                    _ => return false,
                };
                self.edit(|p| p.item_mut(s).map(|i| (i.area.x, i.area.y) = (i.area.x + dx, i.area.y + dy)));
            }
        } else {
            self.ui.keys.push(key);
        }
        true
    }

    fn character(&mut self, c: char) {
        let (Overlay::Rename { edit, .. } | Overlay::Text { edit, .. }) = &mut self.overlay else { return };
        match c {
            '\u{16}' => {
                if let Some(t) = clipboard(self.window) {
                    edit.insert(t.replace(['\r', '\n', '\t'], " ").trim());
                }
            }
            '\u{3}' | '\u{18}' => {
                if !edit.selected().is_empty() && set_clipboard(self.window, edit.selected()) && c == '\u{18}' {
                    edit.insert("");
                }
            }
            c if !c.is_control() && edit.text.chars().count() < 200 => edit.insert(c.encode_utf8(&mut [0; 4])),
            _ => {}
        }
    }

    fn load_preview(&mut self) {
        let canvas = self.engine.canvas.lock().unwrap().clone();
        match (&canvas, &self.preview) {
            (Some(c), Some((old, _))) if c.texture == old.texture => {}
            (Some(c), _) => self.preview = self.ui.p.picture(c).ok().map(|b| (c.clone(), b)),
            (None, _) => self.preview = None,
        }
    }
}

/// "30 s" or "2 min"
fn span(seconds: u32) -> String {
    if seconds >= 60 { format!("{} min", seconds / 60) } else { format!("{seconds} s") }
}

pub fn size_text(bytes: u64) -> String {
    match bytes {
        ..1_048_576 => format!("{} KB", bytes >> 10),
        ..1_073_741_824 => format!("{:.0} MB", bytes as f64 / 1_048_576.0),
        _ => format!("{:.1} GB", bytes as f64 / 1_073_741_824.0),
    }
}

fn clipboard(owner: HWND) -> Option<String> {
    unsafe {
        OpenClipboard(Some(owner)).ok()?;
        let text = GetClipboardData(13).ok().and_then(|h| {
            let h = HGLOBAL(h.0);
            let p = GlobalLock(h) as *const u16;
            let t = (!p.is_null()).then(|| PCWSTR(p).to_string().ok()).flatten();
            let _ = GlobalUnlock(h);
            t
        });
        let _ = CloseClipboard();
        text
    }
}

fn set_clipboard(owner: HWND, text: &str) -> bool {
    let wide: Vec<u16> = text.encode_utf16().chain([0]).collect();
    unsafe {
        if OpenClipboard(Some(owner)).is_err() {
            return false;
        }
        let _ = EmptyClipboard();
        let done = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2).is_ok_and(|h| {
            std::ptr::copy_nonoverlapping(wide.as_ptr(), GlobalLock(h) as *mut u16, wide.len());
            let _ = GlobalUnlock(h);
            SetClipboardData(13, Some(HANDLE(h.0))).is_ok()
        });
        let _ = CloseClipboard();
        done
    }
}

/// Runs `f` with the window, unless it is busy right now (Windows sometimes calls back in between).
fn with<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| a.try_borrow_mut().ok().and_then(|mut a| a.as_mut().map(f)))
}

fn step() {
    with(App::frame);
    let todo = with(|a| std::mem::take(&mut a.later)).unwrap_or_default();
    let Some(window) = with(|a| a.window) else { return };
    for l in todo {
        unsafe {
            match l {
                Later::Minimise => drop(ShowWindow(window, SW_MINIMIZE)),
                Later::Maximise => drop(ShowWindow(window, if IsZoomed(window).as_bool() { SW_RESTORE } else { SW_MAXIMIZE })),
                Later::Close => drop(PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0))),
                Later::Quit => drop(DestroyWindow(window)),
                Later::Show(path) => system::show_in_explorer(&path),
                Later::PickPicture => {
                    if let Some(path) = system::pick(window, false) {
                        let name = path.rsplit('\\').next().unwrap_or("Picture").to_string();
                        with(|a| a.add(name, Source::Image { path }));
                    }
                }
                Later::PickFolder => {
                    if let Some(folder) = system::pick(window, true) {
                        with(|a| {
                            a.edit(|p| p.folder = folder);
                            a.load.1 = 0;
                        });
                    }
                }
            }
        }
    }
}

extern "system" fn message(window: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        let scale = GetDpiForWindow(window).max(48) as f32 / 96.0;
        let (lx, ly) = ((lp.0 & 0xFFFF) as i16 as i32, (lp.0 >> 16 & 0xFFFF) as i16 as i32);
        match msg {
            WM_NCCALCSIZE if wp.0 != 0 => {
                // The window draws its own title bar, everything else of the frame stays.
                let r = &mut (*(lp.0 as *mut NCCALCSIZE_PARAMS)).rgrc[0];
                let top = r.top;
                DefWindowProcW(window, msg, wp, lp);
                let dpi = GetDpiForWindow(window);
                let frame = GetSystemMetricsForDpi(SM_CYSIZEFRAME, dpi) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
                r.top = top + if IsZoomed(window).as_bool() { frame } else { 0 };
                return LRESULT(0);
            }
            WM_NCHITTEST => {
                let hit = DefWindowProcW(window, msg, wp, lp);
                if hit.0 != HTCLIENT as isize {
                    return hit;
                }
                let mut p = POINT { x: lx, y: ly };
                let _ = ScreenToClient(window, &mut p);
                let mut r = RECT::default();
                let _ = GetClientRect(window, &mut r);
                let (x, y) = (p.x as f32 / scale, p.y as f32 / scale);
                let buttons = x > r.right as f32 / scale - 192.0;
                let free = with(|a| matches!(a.overlay, Overlay::None)).unwrap_or(true);
                return LRESULT(if y < 5.0 && !buttons && !IsZoomed(window).as_bool() { HTTOP } else if y < CAPTION && !buttons && free { HTCAPTION } else { HTCLIENT } as isize);
            }
            WM_ERASEBKGND => return LRESULT(1),
            WM_PAINT => {
                let _ = ValidateRect(Some(window), None);
                return LRESULT(0);
            }
            WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                with(|a| {
                    a.ui.mouse = (lx as f32 / scale, ly as f32 / scale);
                    a.dirty = true;
                    if msg == WM_LBUTTONUP {
                        (a.ui.down, a.ui.released) = (false, true);
                    } else if msg != WM_MOUSEMOVE {
                        (a.ui.down, a.ui.pressed, a.ui.double) = (true, true, msg == WM_LBUTTONDBLCLK);
                    }
                });
                match msg {
                    WM_LBUTTONUP => drop(ReleaseCapture()),
                    WM_MOUSEMOVE => {
                        let mut t = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: window, dwHoverTime: 0 };
                        let _ = TrackMouseEvent(&mut t);
                    }
                    _ => {
                        SetCapture(window);
                    }
                }
                return LRESULT(0);
            }
            WM_MOUSELEAVE => {
                with(|a| {
                    // A click that was not handled yet still needs its place.
                    if !a.ui.down && !a.ui.released {
                        a.ui.mouse = (-1.0, -1.0);
                    }
                    a.dirty = true;
                });
                return LRESULT(0);
            }
            WM_CAPTURECHANGED => {
                with(|a| a.ui.down = false);
            }
            WM_MOUSEWHEEL => {
                with(|a| {
                    a.ui.wheel += (wp.0 >> 16) as i16 as f32 / 120.0;
                    a.dirty = true;
                });
                return LRESULT(0);
            }
            WM_SETCURSOR if (lp.0 & 0xFFFF) as u32 == HTCLIENT => {
                let shape = match with(|a| a.ui.pointer).unwrap_or(Pointer::Arrow) {
                    Pointer::Arrow => IDC_ARROW,
                    Pointer::Hand => IDC_HAND,
                    Pointer::Text => IDC_IBEAM,
                    Pointer::Move => IDC_SIZEALL,
                    Pointer::Slope => IDC_SIZENWSE,
                    Pointer::Slant => IDC_SIZENESW,
                };
                if let Ok(c) = LoadCursorW(None, shape) {
                    SetCursor(Some(c));
                }
                return LRESULT(1);
            }
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                if with(|a| a.key(wp.0 as u32)).unwrap_or(false) {
                    return LRESULT(0);
                }
            }
            WM_CHAR => {
                // Characters like emoji arrive in two parts.
                thread_local!(static HIGH: std::cell::Cell<u16> = const { std::cell::Cell::new(0) });
                let unit = wp.0 as u16;
                if (0xD800..0xDC00).contains(&unit) {
                    HIGH.set(unit);
                } else {
                    let pair = [HIGH.take(), unit];
                    let units = if pair[0] == 0 { &pair[1..] } else { &pair[..] };
                    if let Some(Ok(c)) = char::decode_utf16(units.iter().copied()).next() {
                        with(|a| a.character(c));
                    }
                }
                return LRESULT(0);
            }
            WM_HOTKEY => {
                with(|a| a.hotkey(wp.0 & 3));
                return LRESULT(0);
            }
            WM_GETMINMAXINFO => {
                let i = &mut *(lp.0 as *mut MINMAXINFO);
                i.ptMinTrackSize = POINT { x: (980.0 * scale) as i32, y: (640.0 * scale) as i32 };
                return LRESULT(0);
            }
            WM_DPICHANGED => {
                let r = &*(lp.0 as *const RECT);
                let _ = SetWindowPos(window, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
                return LRESULT(0);
            }
            WM_SETTINGCHANGE => {
                with(App::look);
            }
            // While Windows moves or resizes the window, or shows a file dialog, only timers get through.
            WM_ENTERSIZEMOVE | WM_ENTERMENULOOP => {
                SetTimer(Some(window), 1, 15, None);
            }
            WM_EXITSIZEMOVE | WM_EXITMENULOOP => {
                let _ = KillTimer(Some(window), 1);
            }
            WM_TIMER => {
                with(App::frame);
                return LRESULT(0);
            }
            WM_CLOSE => {
                let busy = with(|a| {
                    let busy = a.engine.record.load(Relaxed);
                    if busy {
                        a.overlay = Overlay::Quit;
                        a.dirty = true;
                    }
                    busy
                });
                if busy != Some(true) {
                    let _ = DestroyWindow(window);
                }
                return LRESULT(0);
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                return LRESULT(0);
            }
            WM_ENDSESSION if wp.0 != 0 => {
                // Windows shuts down: finish the file first.
                if let Some(e) = with(|a| a.engine.clone()) {
                    e.quit.store(true, Relaxed);
                    for _ in 0..40 {
                        std::thread::sleep(Duration::from_millis(50));
                        if !e.stats.lock().unwrap().recording {
                            break;
                        }
                    }
                }
                return LRESULT(0);
            }
            _ => {}
        }
        DefWindowProcW(window, msg, wp, lp)
    }
}

/// Opens the window and runs until it is closed.
pub fn run(engine: Arc<Engine>, threads: Threads) -> Result<()> {
    unsafe {
        let module = GetModuleHandleW(None)?;
        let icon = LoadIconW(Some(module.into()), PCWSTR(std::ptr::without_provenance(1))).unwrap_or_default();
        let class = WNDCLASSW { style: CS_DBLCLKS, lpfnWndProc: Some(message), hInstance: module.into(), hIcon: icon, lpszClassName: CLASS, ..Default::default() };
        RegisterClassW(&class);
        let window = CreateWindowExW(WINDOW_EX_STYLE(0), CLASS, w!("Takelo"), WS_OVERLAPPEDWINDOW, CW_USEDEFAULT, CW_USEDEFAULT, 1180, 760, None, None, Some(module.into()), None)?;
        let k = GetDpiForWindow(window) as f32 / 96.0;
        SetWindowPos(window, None, 0, 0, (1180.0 * k) as i32, (770.0 * k) as i32, SWP_NOMOVE | SWP_NOZORDER | SWP_FRAMECHANGED)?;
        let round = DWMWCP_ROUND; // only Windows 11 knows this
        let _ = DwmSetWindowAttribute(window, DWMWA_WINDOW_CORNER_PREFERENCE, (&raw const round).cast(), 4);
        let mut app = App::new(engine.clone(), window)?;
        app.register_keys();
        app.apply_window();
        APP.set(Some(app));
        let _ = ShowWindow(window, SW_SHOW);

        let timer = CreateWaitableTimerExW(None, PCWSTR::null(), CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0).ok();
        let mut next = clock();
        let mut msg = MSG::default();
        'all: loop {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    break 'all;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let now = clock();
            if now >= next {
                step();
                let rate = if IsIconic(window).as_bool() { 5 } else if GetForegroundWindow() == window { 60 } else { 30 };
                next = (next + 10_000_000 / rate).max(now);
                continue;
            }
            match timer {
                Some(t) if SetWaitableTimer(t, &(now - next), 0, None, None, false).is_ok() => {
                    MsgWaitForMultipleObjectsEx(Some(&[t]), 1000, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
                }
                _ => {
                    MsgWaitForMultipleObjectsEx(None, ((next - now) / 10_000) as u32 + 1, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
                }
            }
        }
        threads.stop(&engine);
        if let Some(mut a) = APP.take() {
            a.pull();
            a.save();
        }
        Ok(())
    }
}

/// Brings the window that is already open to the front.
pub fn show_running() -> bool {
    unsafe {
        let Ok(window) = FindWindowW(CLASS, None) else { return false };
        if IsIconic(window).as_bool() {
            let _ = ShowWindow(window, SW_RESTORE);
        }
        let _ = SetForegroundWindow(window);
        true
    }
}
