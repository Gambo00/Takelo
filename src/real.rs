//! Tests with the real graphics card, screen and sound of this PC. They need ffmpeg to check the result
//! independently: `cargo test --profile quick -- --ignored --nocapture`. All recordings are deleted.

use crate::encode::{SOUND_CONFIG, SOUND_DELAY, SoundEncoder, VideoEncoder};
use crate::engine::{Engine, Threads};
use crate::gpu::{Compositor, Gpu, monitors};
use crate::mp4::{AUDIO_FRAME, Mp4, VIDEO_SCALE};
use crate::scene::{Item, Project, Rect, Source};
use crate::system;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

struct Folder(PathBuf);
impl Folder {
    fn new(name: &str) -> Self {
        let f = std::env::temp_dir().join(format!("takelo-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&f).unwrap();
        Folder(f)
    }
}
impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn begin() -> Gpu {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    crate::encode::start().unwrap();
    Gpu::new().unwrap()
}

fn run(program: &str, args: &[&str], file: &Path) -> Vec<u8> {
    let o = Command::new(program).args(args.iter().map(|a| if *a == "FILE" { file.to_str().unwrap() } else { a })).output().expect(program);
    assert!(o.stderr.is_empty(), "{program} complains: {}", String::from_utf8_lossy(&o.stderr));
    o.stdout
}

fn probe(file: &Path) -> String {
    let entries = "stream=codec_name,profile,width,height,avg_frame_rate,color_space,color_range,duration,nb_frames,start_time:format=duration,bit_rate";
    String::from_utf8(run("ffprobe", &["-v", "error", "-show_entries", entries, "-of", "compact", "FILE"], file)).unwrap()
}

/// Average brightness of a few pictures.
fn brightness(file: &Path) -> Vec<f32> {
    let gray = run("ffmpeg", &["-v", "error", "-i", "FILE", "-vf", "fps=2,scale=64:36", "-f", "rawvideo", "-pix_fmt", "gray", "-"], file);
    gray.chunks_exact(64 * 36).map(|c| c.iter().map(|v| *v as f32).sum::<f32>() / c.len() as f32).collect()
}

fn item(p: &mut Project, source: Source, area: Option<Rect>) {
    let (id, canvas) = (p.new_id(), p.canvas());
    p.scene_mut().items.insert(0, Item { id, name: "Test".into(), source, area: area.unwrap_or(canvas), visible: true, place: area.is_none() });
}

fn record(engine: &Engine, seconds: u64) -> PathBuf {
    engine.record.store(true, Relaxed);
    std::thread::sleep(Duration::from_secs(seconds));
    engine.record.store(false, Relaxed);
    for _ in 0..100 {
        std::thread::sleep(Duration::from_millis(50));
        if let Some(n) = engine.notices.lock().unwrap().pop_front() {
            assert!(!n.bad, "{}", n.text);
            return n.file.unwrap();
        }
    }
    panic!("no file");
}

fn engine(p: Project) -> (Arc<Engine>, Threads) {
    Engine::start(begin(), p)
}

#[test]
#[ignore]
fn screen_recording_and_clip() {
    let dir = Folder::new("screen");
    let gpu = begin();
    let all = monitors(&gpu);
    all.iter().for_each(|m| println!("{} turned {} times", m.label, m.turns));
    let mut p = Project { folder: dir.0.to_str().unwrap().into(), replay_on: true, replay_seconds: 5, ..Default::default() };
    item(&mut p, Source::Display { device: all[0].device.clone() }, None);
    let (e, t) = Engine::start(gpu, p);
    std::thread::sleep(Duration::from_secs(1));
    let (rate, work, time) = (system::cycles_per_second(), system::cycles(), system::clock());
    let film = record(&e, 6);
    let load = (system::cycles() - work) as f64 / rate / ((system::clock() - time) as f64 / 1e7);
    println!("processor: {:.1} % of one core, {:.2} % of the whole PC", load * 100.0, load * 100.0 / std::thread::available_parallelism().unwrap().get() as f64);
    e.clip.store(true, Relaxed);
    std::thread::sleep(Duration::from_millis(900));
    let clip = e.notices.lock().unwrap().pop_front().expect("clip").file.expect("clip file");
    let s = e.stats.lock().unwrap().clone();
    println!("{}: {} pictures, {} lost, memory {} MB", s.encoder, s.pictures, s.lost, system::memory() >> 20);
    for (f, min, max) in [(&film, 5.5, 7.0), (&clip, 4.9, 6.6)] {
        let info = probe(f);
        println!("{info}");
        assert!(info.contains("codec_name=h264") && info.contains("codec_name=aac") && info.contains("bt709") && info.contains("width=1920"));
        let seconds: f64 = info.lines().last().unwrap().split("duration=").nth(1).unwrap().split('|').next().unwrap().trim().parse().unwrap();
        assert!((min..max).contains(&seconds), "{seconds}");
        let bits: f64 = info.lines().find(|l| l.contains("bit_rate=")).unwrap().split("bit_rate=").nth(1).unwrap().trim().parse().unwrap();
        assert!(bits < 38e6, "{bits} bits per second are more than allowed");
        run("ffmpeg", &["-v", "error", "-i", "FILE", "-f", "null", "-"], f); // every picture and sound packet can be decoded
    }
    assert!(brightness(&film).iter().any(|b| *b > 17.0), "the picture is not black");
    assert!(s.lost * 50 < s.pictures, "lost {} of {}", s.lost, s.pictures);
    t.stop(&e);
}

/// Known colours must come out of the finished file as the same colours.
#[test]
#[ignore]
fn colours_and_places_are_right() {
    let dir = Folder::new("colour");
    let (e, t) = engine(Project { folder: dir.0.to_str().unwrap().into(), width: 640, height: 360, fps: 30, ..Default::default() });
    let mut squares = vec![];
    for (i, c) in [[0u8, 0, 255], [0, 255, 0], [255, 0, 0], [255, 255, 255], [128, 128, 128]].into_iter().enumerate() {
        let path = dir.0.join(format!("{i}.png"));
        let pixels: Vec<u8> = (0..64 * 64).flat_map(|_| [c[0], c[1], c[2], 255]).collect();
        system::write_png(&path, 64, 64, 256, &pixels).unwrap();
        squares.push((path, c));
    }
    e.edit(|p| {
        for (i, (path, _)) in squares.iter().enumerate() {
            item(p, Source::Image { path: path.to_str().unwrap().into() }, Some(Rect::new(20.0 + i as f32 * 120.0, 100.0, 100.0, 100.0)));
        }
    });
    let film = record(&e, 2);
    t.stop(&e);
    let rgb = run("ffmpeg", &["-v", "error", "-ss", "1", "-i", "FILE", "-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "bgr24", "-"], &film);
    let at = |x: usize, y: usize| &rgb[(y * 640 + x) * 3..][..3];
    for (i, (_, c)) in squares.iter().enumerate() {
        let got = at(70 + i * 120, 150);
        println!("wanted {c:?}, got {got:?}");
        assert!(got.iter().zip(c).all(|(a, b)| a.abs_diff(*b) <= 6), "wanted {c:?}, got {got:?}");
        assert!(at(15 + i * 120, 150).iter().all(|v| *v < 6), "black between the squares");
    }
    assert!(at(70, 90).iter().all(|v| *v < 6) && at(70, 210).iter().all(|v| *v < 6));
}

/// Picture and sound must stay together: a click in the sound has to be where it was recorded.
#[test]
#[ignore]
fn sound_is_in_step_with_the_picture() {
    let dir = Folder::new("sync");
    let gpu = begin();
    let (w, h, fps) = (320, 180, 30);
    let comp = Compositor::new(&gpu, w, h).unwrap();
    let picture = comp.video_picture(&gpu).unwrap();
    let mut video = VideoEncoder::new(&gpu, w, h, fps, 1_000_000, crate::encode::Mode::Average).unwrap();
    let mut out = vec![];
    for i in 0..60 {
        comp.begin(&gpu);
        comp.end(&gpu);
        comp.convert(&gpu, &picture);
        video.encode(&gpu, &picture, i, i == 0, &mut out).unwrap();
        std::thread::sleep(Duration::from_millis(4));
    }
    video.finish(&mut out).unwrap();
    assert_eq!(out.len(), 60, "every picture comes back");
    let mut sound = SoundEncoder::new().unwrap();
    let click = 30_000usize;
    // As if the first picture appeared 700 samples after the start of the time line.
    let first_picture = 700i64;
    let mut packets = vec![];
    for k in 0..90usize {
        let part: Vec<i16> = (0..1024).flat_map(|i| [if (k * 1024 + i).abs_diff(click) < 4 { 25_000i16 } else { 0 }; 2]).collect();
        packets.extend(sound.encode(&part).unwrap());
    }
    let times: Vec<i64> = (0..packets.len() as i64).map(|i| i * AUDIO_FRAME as i64 - SOUND_DELAY).collect();
    let first = times.iter().rposition(|t| *t <= first_picture).unwrap();
    let mut mp4 = Mp4::new(Cursor::new(vec![]), video.format.clone(), SOUND_CONFIG.to_vec(), (first_picture - times[first]) as u32).unwrap();
    for p in out {
        mp4.add_video(p.data, p.number * (VIDEO_SCALE / fps) as i64, p.key).unwrap();
    }
    packets[first..].iter().for_each(|p| mp4.add_audio(p));
    let file = dir.0.join("sync.mp4");
    std::fs::write(&file, mp4.finish().unwrap().into_inner()).unwrap();
    let pcm = run("ffmpeg", &["-v", "error", "-i", "FILE", "-f", "s16le", "-ac", "1", "-"], &file);
    let loudest = pcm.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]).unsigned_abs()).enumerate().max_by_key(|v| v.1).unwrap();
    let off = loudest.0 as i64 - (click as i64 - first_picture);
    println!("the click is off by {off} samples ({:.1} ms), loudness {}", off as f64 / 48.0, loudest.1);
    assert!(off.abs() < 480, "less than 10 ms");
}

/// Compares the ways an encoder can spend its data: amount and error against the original.
#[test]
#[ignore]
fn encoder_modes() {
    use crate::encode::Mode;
    let gpu = begin();
    let dir = Folder::new("modes");
    let (w, h, fps) = (1280u32, 720u32, 60);
    let comp = Compositor::new(&gpu, w, h).unwrap();
    let mut r = 1u32;
    // Leaves-like detail with hard edges, about as difficult as a game.
    let detail: Vec<u8> = (0..w * h).flat_map(|i| {
        r = r.wrapping_mul(1664525).wrapping_add(1013904223);
        let (x, y) = ((i % w) as f32, (i / w) as f32);
        let v = 120.0 + (x / 7.0 + (y / 19.0).sin() * 4.0).sin() * 45.0 + (y / 5.0 + (x / 31.0).cos() * 3.0).cos() * 40.0 + (r >> 28) as f32;
        let edge = if ((x / 53.0) as u32 + (y / 37.0) as u32).is_multiple_of(5) { 60.0 } else { 0.0 };
        [(v * 0.6 + edge) as u8, v as u8, (v * 0.9) as u8, 255]
    }).collect();
    let image = gpu.image(w, h, Some((&detail, w * 4))).unwrap();
    // Snow: nothing can be predicted, the worst case for every encoder.
    let snow: Vec<u8> = (0..w * h * 4).map(|_| {
        r = r.wrapping_mul(1664525).wrapping_add(1013904223);
        (r >> 24) as u8
    }).collect();
    let snow = gpu.image(w, h, Some((&snow, w * 4))).unwrap();
    let modes = [("average", Mode::Average), ("finest 30", Mode::Capped(30)), ("finest 26", Mode::Capped(26)), ("finest 21", Mode::Capped(21)), ("finest 17", Mode::Capped(17))];
    for (picture, image) in [("still", &image), ("moving", &image), ("snow", &snow)] { for (name, mode) in modes {
        let pictures: Vec<_> = (0..8).map(|_| comp.video_picture(&gpu).unwrap()).collect();
        let Ok(mut v) = VideoEncoder::new(&gpu, w, h, fps, 8_000_000, mode) else { println!("{name} refused"); continue };
        let (mut out, mut original) = (vec![], vec![]);
        for i in 0..120i64 {
            comp.begin(&gpu);
            let still = picture == "still";
            let shift = if still { 0.0 } else { (i as f32 * 6.5) % w as f32 };
            for x in 0..2 {
                comp.draw(&gpu, image, Rect::new(x as f32 * w as f32 - shift, if still { 0.0 } else { (i as f32 / 9.0).sin() * 20.0 }, w as f32, h as f32), true, 0);
            }
            comp.end(&gpu);
            if i == 100 {
                original = gpu.read(&comp.canvas.texture).unwrap().0;
            }
            let p = &pictures[i as usize % 8];
            comp.convert(&gpu, p);
            // No picture may be left out here, or the comparison would look at the wrong one.
            while !v.encode(&gpu, p, i, i == 0, &mut out).unwrap() {}
        }
        v.finish(&mut out).unwrap();
        let bits: usize = out.iter().map(|p| p.data.len() * 8).sum();
        let mut mp4 = Mp4::new(Cursor::new(vec![]), v.format.clone(), SOUND_CONFIG.to_vec(), 0).unwrap();
        out.into_iter().for_each(|p| mp4.add_video(p.data, p.number * 1500, p.key).unwrap());
        let file = dir.0.join("m.mp4");
        std::fs::write(&file, mp4.finish().unwrap().into_inner()).unwrap();
        let got = run("ffmpeg", &["-v", "error", "-i", "FILE", "-vf", "select=eq(n\\,100)", "-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "bgra", "-"], &file);
        let gray = |c: &[u8]| c[2] as f64 * 0.2126 + c[1] as f64 * 0.7152 + c[0] as f64 * 0.0722;
        let error = got.chunks_exact(4).zip(original.chunks_exact(4)).map(|(a, b)| (gray(a) - gray(b)).powi(2)).sum::<f64>() / (w * h) as f64;
        let quality = 10.0 * (65025.0 / error).log10();
        println!("{picture:>8}, {name:>9}: {:6.1} Mbit/s, {quality:.1} dB", bits as f64 / 2e6);
        assert!(picture == "snow" || quality > 33.0, "the wrong picture came out");
        assert!(bits as f64 / 2e6 < 13.0, "more data than allowed");
    } }
}

/// Saves pictures of the window for looking at them. Shows drawings, not the real screen.
#[test]
#[ignore]
fn pictures_of_the_window() {
    use crate::app::{App, Overlay};
    use crate::engine::Notice;
    use crate::ui::Edit;
    use std::time::Instant;
    use windows::Win32::Foundation::HWND;
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let out = PathBuf::from("target/shots");
    std::fs::create_dir_all(&out).unwrap();
    let dir = Folder::new("shots");
    // A made-up game picture
    let (w, h) = (1280u32, 720u32);
    let pixels: Vec<u8> = (0..w * h).flat_map(|i| {
        let (x, y) = ((i % w) as f32 / w as f32, (i / w) as f32 / h as f32);
        let hill = |f: f32, a: f32, b: f32| b + a * (x * f).sin() + a * 0.5 * (x * f * 2.7 + 1.0).sin();
        let sun = ((x - 0.7).powi(2) * 3.1 + (y - 0.35).powi(2)).sqrt();
        let c = if y > hill(9.0, 0.05, 0.86) { [34.0, 22.0, 44.0] } else if y > hill(6.0, 0.07, 0.68) { [70.0, 38.0, 84.0] } else if sun < 0.11 { [255.0, 226.0, 170.0] } else {
            let t = y / 0.75;
            [62.0 + 190.0 * t, 40.0 + 105.0 * t, 110.0 + 25.0 * t]
        };
        [c[2] as u8, c[1] as u8, c[0] as u8, 255]
    }).collect();
    let game = dir.0.join("Mountain Drive.png");
    system::write_png(&game, w, h, w as usize * 4, &pixels).unwrap();
    let mut p = Project { folder: dir.0.to_str().unwrap().into(), replay_on: true, theme: "light".into(), ..Default::default() };
    p.scenes[0].name = "Game".into();
    item(&mut p, Source::Image { path: game.to_str().unwrap().into() }, Some(Rect::new(0.0, 0.0, 1920.0, 1080.0)));
    p.scene_mut().items[0].name = "Mountain Drive".into();
    item(&mut p, Source::Window { exe: "nothing.exe".into(), class: String::new(), title: String::new() }, None);
    p.scene_mut().items[0].name = "Chat".into();
    item(&mut p, Source::Text { text: "Live from the mountains".into(), colour: 0xFFFFFF }, Some(Rect::new(120.0, 860.0, 900.0, 110.0)));
    p.scene_mut().items[0].name = "Title".into();
    let title = p.scene().items[0].id;
    for name in ["Break", "Desktop"] {
        let id = p.new_id();
        p.scenes.push(crate::scene::Scene { id, name: name.into(), items: vec![] });
    }
    let (e, t) = engine(p);
    e.visible.store(true, Relaxed);
    std::thread::sleep(Duration::from_millis(1200));
    *e.levels.lock().unwrap() = [[0.32, 0.21], [0.0, 0.0]];
    let mut app = App::new(e.clone(), HWND::default()).unwrap();
    let shot = |app: &mut App, name: &str, size: (u32, u32), dpi: f32| {
        std::thread::sleep(Duration::from_millis(120)); // the engine shows changes with its next picture
        let _turn = e.gpu.lock();
        let image = e.gpu.image(size.0, size.1, None).unwrap();
        app.resize(size, dpi);
        app.ui.motion = false;
        *e.levels.lock().unwrap() = [[0.32, 0.21], [0.0, 0.0]];
        for _ in 0..2 {
            let target = app.ui.p.target(&image.texture, dpi, false).unwrap();
            app.draw(&target).unwrap();
        }
        let (bytes, pitch) = e.gpu.read(&image.texture).unwrap();
        system::write_png(&out.join(format!("{name}.png")), size.0, size.1, pitch, &bytes).unwrap();
    };
    let usual = (1164, 762);
    app.selected = Some(title);
    app.clip_part = 0.62;
    // The numbers that were measured with the finished program; those of this test would be wrong.
    (app.load.2, app.load.3) = (0.6, 21 << 20);
    shot(&mut app, "white", usual, 96.0);
    e.edit(|p| p.theme = "dark".into());
    app.selected = None;
    shot(&mut app, "black", usual, 96.0);
    app.overlay = Overlay::Settings;
    e.edit(|p| p.folder = "D:\\Videos\\Takelo".into()); // only shown, nothing is recorded here
    shot(&mut app, "black-settings", usual, 96.0);
    e.edit(|p| (p.folder, p.mic.on) = (dir.0.to_str().unwrap().into(), true));
    app.overlay = Overlay::None;
    e.record.store(true, Relaxed);
    (app.load.2, app.load.3) = (0.9, 35 << 20);
    app.stats = crate::engine::Stats { recording: true, seconds: 754.0, bytes: 412 << 20, clip: 21.0, encoder: "NVIDIA H.264".into(), ..Default::default() };
    {
        // Halfway through turning over
        let _turn = e.gpu.lock();
        let image = e.gpu.image(usual.0, usual.1, None).unwrap();
        app.ui.motion = true;
        while app.flip < 0.4 {
            std::thread::sleep(Duration::from_millis(5));
            app.ui.restless = true;
            app.draw(&app.ui.p.target(&image.texture, 96.0, false).unwrap()).unwrap();
        }
        let (bytes, pitch) = e.gpu.read(&image.texture).unwrap();
        system::write_png(&out.join("black-turning.png"), usual.0, usual.1, pitch, &bytes).unwrap();
    }
    app.toast = Some((Notice { text: "Clip saved, 30 seconds".into(), bad: false, file: Some(PathBuf::from("x")) }, Instant::now() - Duration::from_secs(1)));
    shot(&mut app, "black-recording", usual, 96.0);
    app.toast = None;
    e.edit(|p| p.theme = "light".into());
    shot(&mut app, "white-recording", usual, 96.0);
    let window = |t: &str, e: &str| system::WindowInfo { handle: 0, exe: e.into(), class: String::new(), title: t.into() };
    app.overlay = Overlay::Add { monitors: vec![("a".into(), "Monitor 1 (1920 x 1080, main)".into()), ("b".into(), "Monitor 2 (1920 x 1080)".into())], windows: vec![window("Mountain Drive", "drive.exe"), window("New tab, Browser", "browser.exe"), window("Notes", "notepad.exe")] };
    shot(&mut app, "white-add", usual, 96.0);
    app.overlay = Overlay::Text { id: None, edit: Edit::new("Live from the mountains"), colour: 0xF5A524 };
    shot(&mut app, "white-text", usual, 96.0);
    app.overlay = Overlay::Quit;
    shot(&mut app, "white-quit", usual, 96.0);
    app.overlay = Overlay::None;
    e.record.store(false, Relaxed);
    app.stats = Default::default();
    e.edit(|p| (p.active, p.replay_on) = (1, false));
    std::thread::sleep(Duration::from_millis(500)); // the clip memory finishes first
    shot(&mut app, "white-empty-small-150", (1446, 930), 144.0);
    let canvas = e.canvas.lock().unwrap().clone().unwrap();
    let (bytes, _) = { let _turn = e.gpu.lock(); e.gpu.read(&canvas.texture).unwrap() };
    assert!(bytes.chunks_exact(4).all(|c| c[..3] == [0, 0, 0]), "an empty scene is black");
    t.stop(&e);
}

/// Draws `assets/takelo.ico` with the same code that paints the logo in the window.
#[test]
#[ignore]
fn make_the_icon() {
    use crate::ui::{Painter, Ui};
    let gpu = begin();
    let ui = Ui::new(Painter::new(&gpu).unwrap());
    let (mut head, mut body) = (vec![0u8, 0, 1, 0, 7, 0], vec![]);
    for size in [16u32, 20, 24, 32, 48, 64, 256] {
        let image = gpu.image(size, size, None).unwrap();
        ui.p.begin(&ui.p.target(&image.texture, 96.0, false).unwrap(), 96.0);
        unsafe { ui.p.dc.Clear(None) };
        let edge = if size > 32 { size as f32 / 24.0 } else { 0.0 };
        ui.p.logo(Rect::new(edge, edge, size as f32 - 2.0 * edge, size as f32 - 2.0 * edge));
        ui.p.end().unwrap();
        let (mut pixels, pitch) = gpu.read(&image.texture).unwrap();
        // PNG wants colours that are not yet multiplied with their transparency.
        for c in pixels.chunks_exact_mut(4).filter(|c| c[3] > 0) {
            let a = c[3] as u32;
            c[..3].iter_mut().for_each(|v| *v = (*v as u32 * 255 / a).min(255) as u8);
        }
        let file = std::env::temp_dir().join(format!("takelo-icon-{size}.png"));
        system::write_png(&file, size, size, pitch, &pixels).unwrap();
        let png = std::fs::read(&file).unwrap();
        std::fs::remove_file(file).unwrap();
        head.extend([size as u8, size as u8, 0, 0, 1, 0, 32, 0]);
        head.extend((png.len() as u32).to_le_bytes());
        head.extend((6 + 7 * 16 + body.len() as u32).to_le_bytes());
        body.extend(png);
    }
    head.extend(body);
    std::fs::write("assets/takelo.ico", head).unwrap();
}

/// Records a window of another program: a plain green one that is opened only for this.
#[test]
#[ignore]
fn window_recording() {
    let dir = Folder::new("window");
    let script = "Add-Type -AssemblyName System.Windows.Forms; $f = New-Object Windows.Forms.Form; $f.Text = 'Takelo test window'; $f.BackColor = 'Lime'; $f.Width = 660; $f.Height = 400; $f.ShowInTaskbar = $false; $t = New-Object Windows.Forms.Timer; $t.Interval = 9000; $t.Add_Tick({ $f.Close() }); $t.Start(); [void]$f.ShowDialog()";
    let mut other = Command::new("powershell").args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", script]).spawn().unwrap();
    let mut found = None;
    for _ in 0..60 {
        std::thread::sleep(Duration::from_millis(100));
        found = system::windows().into_iter().find(|w| w.title == "Takelo test window");
        if found.is_some() {
            break;
        }
    }
    let w = found.expect("test window");
    let mut p = Project { folder: dir.0.to_str().unwrap().into(), width: 1280, height: 720, ..Default::default() };
    // The title differs, as it does after a restart: the window is found by program and kind.
    item(&mut p, Source::Window { exe: w.exe.clone(), class: w.class.clone(), title: "Something else".into() }, None);
    let (e, t) = engine(p);
    let film = record(&e, 3);
    println!("problems: {:?}, sizes: {:?}", e.problems.lock().unwrap(), e.sizes.lock().unwrap());
    let rgb = run("ffmpeg", &["-v", "error", "-ss", "2", "-i", "FILE", "-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"], &film);
    let middle = &rgb[(360 * 1280 + 640) * 3..][..3];
    println!("middle of the window: {middle:?}");
    assert!(middle[1] > 240 && middle[0] < 12 && middle[2] < 12);
    let _ = other.kill();
    e.visible.store(true, Relaxed); // sources are only looked after while somebody can see them
    std::thread::sleep(Duration::from_millis(1500));
    assert!(e.problems.lock().unwrap().values().any(|v| v.contains("not open")), "a closed window is reported");
    t.stop(&e);
}

/// Large, fast, and without help from a graphics card.
#[test]
#[ignore]
fn other_sizes_and_slow_computers() {
    for (name, w, h, fps, real, hardware) in [("4K", 3840, 2160, 60, true, true), ("fast", 1920, 1080, 120, true, true), ("no video chip", 1280, 720, 30, true, false), ("no graphics card", 1280, 720, 30, false, false)] {
        let dir = Folder::new("sizes");
        begin();
        let mut gpu = Gpu::open(real).unwrap();
        gpu.software |= !hardware;
        let mut p = Project { folder: dir.0.to_str().unwrap().into(), width: w, height: h, fps, ..Default::default() };
        item(&mut p, Source::Text { text: "Takelo".into(), colour: 0xFFFFFF }, None);
        let all = monitors(&gpu);
        if let Some(m) = all.first() {
            item(&mut p, Source::Display { device: m.device.clone() }, None);
            p.scene_mut().items.swap(0, 1);
        }
        let (e, t) = Engine::start(gpu, p);
        let film = record(&e, 3);
        let s = e.stats.lock().unwrap().clone();
        let info = probe(&film);
        println!("{name}: {} pictures, {} lost, {}, memory {} MB\n  {}", s.pictures, s.lost, s.encoder, system::memory() >> 20, info.lines().next().unwrap());
        assert!(info.contains(&format!("width={w}|height={h}")));
        assert!(brightness(&film).iter().any(|b| *b > 17.0));
        assert!(s.lost * 20 < s.pictures.max(1), "{name} loses too many pictures");
        t.stop(&e);
    }
}
