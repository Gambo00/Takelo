//! What the user has set up: scenes with their sources, sound and all settings. Stored as plain text.

use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Rect { x, y, w, h }
    }
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && y >= self.y && x < self.right() && y < self.bottom()
    }
    pub fn inset(&self, d: f32) -> Rect {
        Rect::new(self.x + d, self.y + d, (self.w - 2.0 * d).max(0.0), (self.h - 2.0 * d).max(0.0))
    }
    /// The largest area with these proportions that fits inside, centred.
    pub fn fit(&self, w: f32, h: f32) -> Rect {
        if w <= 0.0 || h <= 0.0 {
            return *self;
        }
        let k = (self.w / w).min(self.h / h);
        Rect::new(self.x + (self.w - w * k) / 2.0, self.y + (self.h - h * k) / 2.0, w * k, h * k)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    /// A monitor, for example `\\.\DISPLAY1`.
    Display { device: String },
    /// A program window. The handle changes with every start, so it is found again by these texts.
    Window { exe: String, class: String, title: String },
    Image { path: String },
    Text { text: String, colour: u32 },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub id: u32,
    pub name: String,
    pub source: Source,
    /// Place on the canvas, in canvas pixels.
    pub area: Rect,
    pub visible: bool,
    /// The size of the source was not known yet when it was added: place it when the first picture is there.
    pub place: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Scene {
    pub id: u32,
    pub name: String,
    /// The first one is in front.
    pub items: Vec<Item>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Channel {
    pub on: bool,
    /// 0 to 1, the position of the slider.
    pub volume: f32,
}

impl Channel {
    /// Loudness as heard is not linear, so the slider is curved.
    pub fn gain(&self) -> f32 {
        if self.on { self.volume.powi(2) } else { 0.0 }
    }
}

/// Modifiers in the upper half (Alt 1, Ctrl 2, Shift 4, Windows 8), key code in the lower half. 0 = none.
pub type Hotkey = u32;

#[derive(Clone, Debug, PartialEq)]
pub struct Project {
    pub scenes: Vec<Scene>,
    pub active: usize,
    pub next_id: u32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// 0 small files, 1 good, 2 best
    pub quality: u32,
    pub replay_on: bool,
    pub replay_seconds: u32,
    pub desktop: Channel,
    pub mic: Channel,
    pub folder: String,
    /// "system", "light" or "dark"
    pub theme: String,
    pub hide_self: bool,
    pub cursor: bool,
    /// Record, save clip, microphone
    pub keys: [Hotkey; 3],
}

impl Default for Project {
    fn default() -> Self {
        Project {
            scenes: vec![Scene { id: 1, name: "Scene 1".into(), items: vec![] }],
            active: 0,
            next_id: 2,
            width: 1920,
            height: 1080,
            fps: 60,
            quality: 1,
            replay_on: false,
            replay_seconds: 30,
            desktop: Channel { on: true, volume: 1.0 },
            mic: Channel { on: false, volume: 1.0 }, // nobody should be heard without knowing it
            folder: String::new(),
            theme: "system".into(),
            hide_self: false,
            cursor: true,
            keys: [2 << 16 | 0x78, 2 << 16 | 0x79, 2 << 16 | 0x7A], // Ctrl + F9, F10, F11
        }
    }
}

fn escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\t', "\\t").replace('\n', "\\n").replace('\r', "")
}

fn unescape(s: &str) -> String {
    let (mut out, mut chars) = (String::new(), s.chars());
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

impl Project {
    pub fn scene(&self) -> &Scene {
        &self.scenes[self.active]
    }
    pub fn scene_mut(&mut self) -> &mut Scene {
        &mut self.scenes[self.active]
    }
    pub fn item_mut(&mut self, id: u32) -> Option<&mut Item> {
        self.scene_mut().items.iter_mut().find(|i| i.id == id)
    }
    pub fn canvas(&self) -> Rect {
        Rect::new(0.0, 0.0, self.width as f32, self.height as f32)
    }
    pub fn new_id(&mut self) -> u32 {
        self.next_id += 1;
        self.next_id - 1
    }

    /// How many bits per second a busy picture may use on average. Quiet ones need far less.
    pub fn bitrate(&self) -> u32 {
        let full_hd = (self.width * self.height) as f64 / (1920.0 * 1080.0) * (self.fps as f64 / 60.0).powf(0.75);
        let mbit = [10.0, 24.0, 50.0][self.quality.min(2) as usize] * full_hd.powf(0.85);
        (mbit.clamp(1.5, 120.0) * 1e6) as u32
    }

    /// Changes the size of the canvas and moves everything along.
    pub fn resize(&mut self, width: u32, height: u32) {
        let (kx, ky) = (width as f32 / self.width as f32, height as f32 / self.height as f32);
        for a in self.scenes.iter_mut().flat_map(|s| &mut s.items).map(|i| &mut i.area) {
            *a = Rect::new(a.x * kx, a.y * ky, a.w * kx, a.h * ky);
        }
        (self.width, self.height) = (width, height);
    }

    pub fn to_text(&self) -> String {
        let mut t = format!("takelo\t1\ncanvas\t{}\t{}\t{}\t{}\n", self.width, self.height, self.fps, self.quality);
        t += &format!("clip\t{}\t{}\n", self.replay_on as u8, self.replay_seconds);
        for (name, c) in [("desktop", self.desktop), ("mic", self.mic)] {
            t += &format!("{name}\t{}\t{:.3}\n", c.on as u8, c.volume);
        }
        t += &format!("folder\t{}\ntheme\t{}\n", escape(&self.folder), escape(&self.theme));
        t += &format!("window\t{}\t{}\n", self.hide_self as u8, self.cursor as u8);
        t += &format!("keys\t{}\t{}\t{}\n", self.keys[0], self.keys[1], self.keys[2]);
        for (i, s) in self.scenes.iter().enumerate() {
            t += &format!("scene\t{}\t{}\n", escape(&s.name), (i == self.active) as u8);
            for i in &s.items {
                let a = i.area;
                t += &format!("item\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t", escape(&i.name), i.visible as u8, i.place as u8, a.x, a.y, a.w, a.h);
                t += &match &i.source {
                    Source::Display { device } => format!("display\t{}\n", escape(device)),
                    Source::Window { exe, class, title } => format!("window\t{}\t{}\t{}\n", escape(exe), escape(class), escape(title)),
                    Source::Image { path } => format!("image\t{}\n", escape(path)),
                    Source::Text { text, colour } => format!("text\t{}\t{colour}\n", escape(text)),
                };
            }
        }
        t
    }

    /// Never fails: what cannot be read keeps its default.
    pub fn from_text(text: &str) -> Project {
        let mut p = Project { scenes: vec![], ..Default::default() };
        p.next_id = 1;
        for line in text.lines() {
            let f: Vec<String> = line.split('\t').map(unescape).collect();
            let s = |i: usize| f.get(i).cloned().unwrap_or_default();
            let n = |i: usize, old: u32, min: u32, max: u32| f.get(i).and_then(|v| v.parse::<u32>().ok()).filter(|v| (min..=max).contains(v)).unwrap_or(old);
            let float = |i: usize| f.get(i).and_then(|v| v.parse::<f32>().ok()).filter(|v| v.is_finite() && v.abs() < 1e5).unwrap_or(0.0);
            match f[0].as_str() {
                "canvas" => {
                    p.width = n(1, p.width, 128, 4096) & !1;
                    p.height = n(2, p.height, 128, 4096) & !1;
                    p.fps = n(3, p.fps, 10, 240);
                    p.quality = n(4, p.quality, 0, 2);
                }
                "clip" => {
                    p.replay_on = n(1, 0, 0, 1) == 1;
                    p.replay_seconds = n(2, 30, 5, 600);
                }
                "desktop" | "mic" => {
                    let c = Channel { on: n(1, 0, 0, 1) == 1, volume: float(2).clamp(0.0, 1.0) };
                    if f[0] == "mic" { p.mic = c } else { p.desktop = c }
                }
                "folder" => p.folder = s(1),
                "theme" if ["light", "dark", "system"].contains(&s(1).as_str()) => p.theme = s(1),
                "window" => {
                    p.hide_self = n(1, 0, 0, 1) == 1;
                    p.cursor = n(2, 1, 0, 1) == 1;
                }
                "keys" => p.keys = [n(1, p.keys[0], 0, u32::MAX), n(2, p.keys[1], 0, u32::MAX), n(3, p.keys[2], 0, u32::MAX)],
                "scene" => {
                    let id = p.new_id();
                    if n(2, 0, 0, 1) == 1 {
                        p.active = p.scenes.len();
                    }
                    p.scenes.push(Scene { id, name: s(1), items: vec![] });
                }
                "item" => {
                    let source = match s(8).as_str() {
                        "display" => Source::Display { device: s(9) },
                        "window" => Source::Window { exe: s(9), class: s(10), title: s(11) },
                        "image" => Source::Image { path: s(9) },
                        "text" => Source::Text { text: s(9), colour: n(10, 0xFFFFFF, 0, 0xFFFFFF) },
                        _ => continue,
                    };
                    let id = p.new_id();
                    let area = Rect::new(float(4), float(5), float(6).max(8.0), float(7).max(8.0));
                    let item = Item { id, name: s(1), visible: n(2, 1, 0, 1) == 1, place: n(3, 0, 0, 1) == 1, area, source };
                    if let Some(scene) = p.scenes.last_mut() {
                        scene.items.push(item);
                    }
                }
                _ => {}
            }
        }
        if p.scenes.is_empty() {
            let id = p.new_id();
            p.scenes.push(Scene { id, name: "Scene 1".into(), items: vec![] });
        }
        p.active = p.active.min(p.scenes.len() - 1);
        p
    }

    pub fn load(file: &Path) -> Option<Project> {
        std::fs::read_to_string(file).ok().map(|t| Project::from_text(&t))
    }

    /// Goes through a second file, so that a crash never leaves half of the settings.
    pub fn save(&self, file: &Path) -> std::io::Result<()> {
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let temp = file.with_extension("new");
        std::fs::write(&temp, self.to_text())?;
        std::fs::rename(temp, file)
    }

    pub fn output_folder(&self) -> PathBuf {
        if self.folder.is_empty() { crate::system::videos().join("Takelo") } else { PathBuf::from(&self.folder) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_survive_a_round_trip() {
        let mut p = Project { quality: 2, fps: 30, theme: "dark".into(), folder: "D:\\new\\table".into(), ..Default::default() };
        let sources = [
            Source::Display { device: "\\\\.\\DISPLAY1".into() },
            Source::Window { exe: "game.exe".into(), class: "X".into(), title: "A\tB\\n".into() },
            Source::Text { text: "Two\nlines ü 🎮".into(), colour: 0x12AB34 },
            Source::Image { path: "C:\\a b.png".into() },
        ];
        p.scenes = vec![Scene { id: 1, name: "Game".into(), items: vec![] }, Scene { id: 2, name: "Pause".into(), items: vec![] }];
        p.active = 1;
        p.next_id = 3;
        for source in sources {
            let id = p.new_id();
            p.scene_mut().items.push(Item { id, name: "N".into(), source, area: Rect::new(1.5, -20.0, 300.0, 200.0), visible: id % 2 == 0, place: false });
        }
        let q = Project::from_text(&p.to_text());
        assert_eq!(q, p);
    }

    #[test]
    fn broken_settings_do_no_harm() {
        for text in ["", "\t\t\t", "canvas\t1\t99999\t0\t9", "item\tx\t1\t0\t1\t2\t3\t4\tdisplay\ty", "scene\nitem\ta\t1\t0\tNaN\tinf\t-5\t0\ttext\thi\tzz", "mic\t1\t99"] {
            let p = Project::from_text(text);
            assert!(!p.scenes.is_empty() && p.active < p.scenes.len());
            assert!(p.width >= 128 && p.fps >= 10 && p.mic.volume <= 1.0);
            assert!(p.scene().items.iter().all(|i| i.area.w >= 8.0 && i.area.x.is_finite()));
        }
        assert!(!Project::from_text("").mic.on, "the microphone is off until somebody switches it on");
    }

    #[test]
    fn fitting_keeps_proportions() {
        let r = Rect::new(0.0, 0.0, 1920.0, 1080.0).fit(1000.0, 1000.0);
        assert_eq!(r, Rect::new(420.0, 0.0, 1080.0, 1080.0));
        let mut p = Project::default();
        p.scene_mut().items.push(Item { id: 9, name: String::new(), source: Source::Image { path: String::new() }, area: Rect::new(960.0, 540.0, 960.0, 540.0), visible: true, place: false });
        p.resize(1280, 720);
        assert_eq!(p.scene().items[0].area, Rect::new(640.0, 360.0, 640.0, 360.0));
    }
}
