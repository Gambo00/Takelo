//! Runs everything in the background: builds the pictures, feeds the encoders and writes the files.

use crate::capture::{Feed, Pointer, pointer_place};
use crate::encode::{Encoded, Mode, SOUND_CONFIG, VideoEncoder};
use crate::gpu::{Compositor, Gpu, Image, VideoPicture};
use crate::mp4::{AUDIO_FRAME, Mp4, VIDEO_SCALE, VideoFormat};
use crate::replay::{Packet, Ring, audio_lead};
use crate::scene::{Project, Rect, Source};
use crate::system::{self, clock};
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{self, BufWriter};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::System::Threading::*;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::core::PCWSTR;

pub struct Notice {
    pub text: String,
    pub bad: bool,
    pub file: Option<PathBuf>,
}

#[derive(Clone, Default)]
pub struct Stats {
    pub recording: bool,
    pub seconds: f64,
    pub bytes: u64,
    /// Seconds that a clip would have now.
    pub clip: f64,
    pub pictures: u64,
    /// Pictures that could not be taken in time.
    pub lost: u64,
    pub encoder: String,
}

enum Order {
    Packet(Packet),
    Format(VideoFormat),
    StartFile(PathBuf),
    StopFile,
    Ring(Option<(u32, u32)>),
    SaveClip(PathBuf),
    End,
}

pub struct Engine {
    pub gpu: Gpu,
    pub project: Mutex<Project>,
    /// Counts up with every change of the project.
    pub revision: AtomicU64,
    pub stats: Mutex<Stats>,
    /// The finished picture, for the preview.
    pub canvas: Mutex<Option<Image>>,
    /// Natural size of each source, once known.
    pub sizes: Mutex<HashMap<u32, (f32, f32)>>,
    /// Why a source shows nothing.
    pub problems: Mutex<HashMap<u32, String>>,
    pub levels: Mutex<[[f32; 2]; 2]>,
    pub sound_problem: [Arc<Mutex<String>>; 2],
    pub notices: Mutex<VecDeque<Notice>>,
    pub record: AtomicBool,
    pub clip: AtomicBool,
    /// Somebody can see the preview.
    pub visible: AtomicBool,
    pub smooth: AtomicBool,
    pub quit: AtomicBool,
    /// Time of the first picture of the running encoder, 0 = nothing is encoded.
    pub session_start: AtomicI64,
    orders: Sender<Order>,
}

pub struct Threads(Vec<JoinHandle<()>>);

impl Threads {
    /// Finishes a running recording properly.
    pub fn stop(self, engine: &Engine) {
        engine.quit.store(true, Relaxed);
        for t in self.0 {
            let _ = t.join();
        }
    }
}

impl Engine {
    pub fn start(gpu: Gpu, project: Project) -> (Arc<Engine>, Threads) {
        let (orders, inbox) = channel();
        let engine = Arc::new(Engine {
            gpu,
            project: Mutex::new(project),
            revision: AtomicU64::new(1),
            stats: Default::default(),
            canvas: Default::default(),
            sizes: Default::default(),
            problems: Default::default(),
            levels: Default::default(),
            sound_problem: Default::default(),
            notices: Default::default(),
            record: Default::default(),
            clip: Default::default(),
            visible: Default::default(),
            smooth: Default::default(),
            quit: Default::default(),
            session_start: Default::default(),
            orders,
        });
        let spawn = |name: &str, f: Box<dyn FnOnce(&Engine) + Send>| {
            let e = engine.clone();
            std::thread::Builder::new().name(name.into()).stack_size(1 << 20).spawn(move || f(&e)).expect("thread")
        };
        let threads = vec![
            spawn("pictures", Box::new(|e| Studio::new(e).run())),
            spawn("mixer", Box::new(crate::audio::run)),
            spawn("files", Box::new(move |e| files(e, inbox))),
        ];
        (engine, Threads(threads))
    }

    pub fn edit<R>(&self, change: impl FnOnce(&mut Project) -> R) -> R {
        let r = change(&mut self.project.lock().unwrap());
        self.revision.fetch_add(1, Relaxed);
        r
    }

    pub fn notify(&self, text: String, bad: bool) {
        self.notices.lock().unwrap().push_back(Notice { text, bad, file: None });
    }

    pub fn send_packet(&self, p: Packet) {
        let _ = self.orders.send(Order::Packet(p));
    }

    fn order(&self, o: Order) {
        let _ = self.orders.send(o);
    }
}

/// What has to stay the same while an encoder runs.
#[derive(Clone, PartialEq)]
struct Setup {
    w: u32,
    h: u32,
    fps: u32,
    quality: u32,
}

struct Session {
    encoder: VideoEncoder,
    setup: Setup,
    pictures: Vec<VideoPicture>,
    start: i64,
    next: i64,
    key: bool,
    format: VideoFormat,
}

/// The thread that builds and encodes the pictures.
struct Studio<'a> {
    engine: &'a Engine,
    project: Project,
    revision: u64,
    compositor: Option<Compositor>,
    feeds: HashMap<String, Feed>,
    pointer: Pointer,
    session: Option<Session>,
    ring: Option<u32>,
    recording: bool,
    timer: Timer,
}

impl<'a> Studio<'a> {
    fn new(engine: &'a Engine) -> Self {
        Studio { engine, project: Project::default(), revision: 0, compositor: None, feeds: HashMap::new(), pointer: Pointer::default(), session: None, ring: None, recording: false, timer: Timer::new() }
    }

    fn run(mut self) {
        unsafe {
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
        }
        let mut preview = clock();
        while !self.engine.quit.load(Relaxed) {
            self.update();
            let e = self.engine;
            let wanted = e.record.load(Relaxed) || self.project.replay_on;
            if let Err(error) = self.manage(wanted) {
                e.record.store(false, Relaxed);
                e.edit(|p| p.replay_on = false);
                self.end_session();
                e.notify(format!("The recording could not start. {}", error.message()), true);
            }
            if let Some(s) = &self.session {
                let fps = s.setup.fps as i64;
                self.timer.wait_until(s.start + s.next * 10_000_000 / fps);
                let due = (clock() - s.start) * fps / 10_000_000;
                if due > s.next {
                    e.stats.lock().unwrap().lost += (due - s.next) as u64;
                }
                let number = due.max(s.next);
                if let Err(error) = self.picture(Some(number)) {
                    e.record.store(false, Relaxed);
                    e.edit(|p| p.replay_on = false);
                    self.end_session();
                    e.notify(format!("The recording was stopped and saved. {}", error.message()), true);
                }
            } else if e.visible.load(Relaxed) {
                let step = 10_000_000 / if e.smooth.load(Relaxed) { 60 } else { 30 };
                preview = (preview + step).max(clock() - step);
                self.timer.wait_until(preview);
                let _ = self.picture(None);
            } else {
                self.feeds.clear(); // nobody looks and nothing is recorded: do nothing at all
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        self.end_session();
        self.engine.order(Order::End);
    }

    fn update(&mut self) {
        let now = self.engine.revision.load(Relaxed);
        if now != self.revision {
            self.revision = now;
            self.project = self.engine.project.lock().unwrap().clone();
        }
    }

    /// Starts and stops the encoder, the recording and the clip memory as needed.
    fn manage(&mut self, wanted: bool) -> windows::core::Result<()> {
        let e = self.engine;
        let p = self.project.clone();
        let setup = Setup { w: p.width, h: p.height, fps: p.fps, quality: p.quality };
        let changed = self.session.as_ref().is_some_and(|s| s.setup != setup);
        if self.session.is_some() && (!wanted || (changed && !self.recording)) {
            self.end_session();
        }
        if wanted && self.session.is_none() {
            let g = &e.gpu;
            let encoder = VideoEncoder::new(g, setup.w, setup.h, setup.fps, p.bitrate(), Mode::Capped([26, 21, 17][p.quality.min(2) as usize]))?;
            let _turn = g.lock();
            if self.compositor.as_ref().is_none_or(|c| (c.canvas.w, c.canvas.h) != (setup.w, setup.h)) {
                self.compositor = Some(Compositor::new(g, setup.w, setup.h)?);
                *e.canvas.lock().unwrap() = self.compositor.as_ref().map(|c| c.canvas.clone());
            }
            let c = self.compositor.as_ref().unwrap();
            let count = if encoder.hardware() { 8 } else { 1 };
            let pictures = (0..count).map(|_| c.video_picture(g)).collect::<windows::core::Result<Vec<_>>>()?;
            let format = encoder.format.clone();
            {
                let mut s = e.stats.lock().unwrap();
                *s = Stats { encoder: encoder.name.clone(), ..Default::default() };
            }
            let start = clock() + 300_000;
            self.session = Some(Session { encoder, setup, pictures, start, next: 0, key: true, format });
            e.session_start.store(start, Relaxed);
        }
        let ring = (p.replay_on && self.session.is_some()).then_some(p.replay_seconds);
        if ring != self.ring {
            self.ring = ring;
            e.order(Order::Ring(ring.map(|s| (s, p.bitrate()))));
        }
        let record = e.record.load(Relaxed);
        if record && !self.recording {
            self.recording = true;
            let name = format!("Takelo {}", system::time_stamp());
            e.order(Order::StartFile(system::free_name(&p.output_folder(), &name)));
            self.session.as_mut().unwrap().key = true;
        } else if !record && self.recording {
            self.recording = false;
            e.order(Order::StopFile);
        }
        if e.clip.swap(false, Relaxed) {
            if self.ring.is_some() {
                let name = format!("Clip {}", system::time_stamp());
                e.order(Order::SaveClip(system::free_name(&p.output_folder(), &name)));
            } else {
                e.notify("Switch on instant clips first.".into(), true);
            }
        }
        Ok(())
    }

    fn end_session(&mut self) {
        let e = self.engine;
        if let Some(mut s) = self.session.take() {
            let mut out = Vec::new();
            let _ = s.encoder.finish(&mut out);
            Self::deliver(e, &mut s, out);
            // The mixer is a little behind. Let it catch up, so that the end is not silent.
            std::thread::sleep(Duration::from_millis(130));
        }
        e.session_start.store(0, Relaxed);
        if self.recording {
            self.recording = false;
            e.order(Order::StopFile);
        }
        if self.ring.take().is_some() {
            e.order(Order::Ring(None));
        }
    }

    fn deliver(engine: &Engine, s: &mut Session, out: Vec<Encoded>) {
        if s.encoder.format != s.format {
            s.format = s.encoder.format.clone();
            engine.order(Order::Format(s.format.clone()));
        }
        for p in out {
            let time = p.number * (VIDEO_SCALE / s.setup.fps.max(1)) as i64;
            engine.send_packet(Packet { video: true, key: p.key, time, data: p.data });
        }
    }

    /// Builds one picture and hands it to the encoder.
    fn picture(&mut self, number: Option<i64>) -> windows::core::Result<()> {
        let g = &self.engine.gpu;
        let turn = g.lock();
        self.compose()?;
        let (Some(number), Some(s), Some(c)) = (number, &mut self.session, &self.compositor) else { return Ok(()) };
        let count = s.pictures.len() as i64;
        let target = &s.pictures[(number % count) as usize];
        c.convert(g, target);
        drop(turn);
        let mut out = Vec::new();
        let taken = s.encoder.encode(g, target, number, std::mem::take(&mut s.key), &mut out)?;
        s.next = number + 1;
        Self::deliver(self.engine, s, out);
        let mut stats = self.engine.stats.lock().unwrap();
        stats.pictures += taken as u64;
        stats.lost += !taken as u64;
        Ok(())
    }

    fn compose(&mut self) -> windows::core::Result<()> {
        let (e, g, p) = (self.engine, &self.engine.gpu, &self.project);
        if self.compositor.as_ref().is_none_or(|c| (c.canvas.w, c.canvas.h) != (p.width, p.height)) && self.session.is_none() {
            self.compositor = None;
            self.compositor = Some(Compositor::new(g, p.width, p.height)?);
            *e.canvas.lock().unwrap() = self.compositor.as_ref().map(|c| c.canvas.clone());
        }
        let c = self.compositor.as_ref().unwrap();
        let items: Vec<_> = p.scene().items.iter().filter(|i| i.visible).map(|i| (format!("{:?}", i.source), i)).collect();
        self.feeds.retain(|key, _| items.iter().any(|(k, _)| k == key));
        for (key, item) in &items {
            // Two sources that show the same thing share one feed.
            let cursor = p.cursor;
            let feed = self.feeds.entry(key.clone()).or_insert_with(|| Feed::open(g, &item.source, cursor));
            if !feed.refresh(g) {
                *feed = Feed::open(g, &item.source, cursor);
            }
        }
        c.begin(g);
        let mut placed = Vec::new();
        for (key, item) in items.iter().rev() {
            let feed = &self.feeds[key];
            let Some(shown) = feed.picture() else {
                if let Feed::Broken { reason, .. } = feed {
                    e.problems.lock().unwrap().insert(item.id, reason.clone());
                }
                continue;
            };
            e.problems.lock().unwrap().remove(&item.id);
            let (w, h) = shown.size();
            e.sizes.lock().unwrap().insert(item.id, (w, h));
            let mut box_ = item.area;
            if item.place {
                box_ = first_place(p.canvas(), &item.source, w, h);
                placed.push((item.id, box_));
            }
            let area = box_.fit(w, h);
            c.draw(g, shown.image, area, shown.opaque, shown.turns);
            if let Some(monitor) = shown.desktop
                && p.cursor
                && let Some((image, x, y)) = self.pointer.now(g)
                && let Some(place) = pointer_place(monitor, area, x, y, image.w, image.h)
            {
                c.draw(g, image, place, false, 0);
            }
        }
        c.end(g);
        if !placed.is_empty() {
            e.edit(|p| {
                for (id, area) in placed {
                    for i in p.scenes.iter_mut().flat_map(|s| &mut s.items).filter(|i| i.id == id) {
                        (i.area, i.place) = (area, false);
                    }
                }
            });
        }
        Ok(())
    }
}

/// Monitors and windows fill the canvas. Pictures and text keep their size if they fit.
fn first_place(canvas: Rect, source: &Source, w: f32, h: f32) -> Rect {
    let whole = canvas.fit(w, h);
    if matches!(source, Source::Display { .. } | Source::Window { .. }) || (w > canvas.w || h > canvas.h) {
        return whole;
    }
    Rect::new((canvas.w - w) / 2.0, (canvas.h - h) / 2.0, w, h)
}

/// Wakes up more precisely than a normal sleep.
struct Timer(Option<windows::Win32::Foundation::HANDLE>);

impl Timer {
    fn new() -> Self {
        unsafe { Timer(CreateWaitableTimerExW(None, PCWSTR::null(), CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0).ok()) }
    }

    fn wait_until(&self, time: i64) {
        let left = time - clock();
        if left <= 0 {
            return;
        }
        if let Some(t) = self.0 {
            let due = -left;
            unsafe {
                if SetWaitableTimer(t, &due, 0, None, None, false).is_ok() {
                    WaitForSingleObject(t, 1000);
                    return;
                }
            }
        }
        std::thread::sleep(Duration::from_nanos(left as u64 * 100));
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        if let Some(t) = self.0.take() {
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(t);
            }
        }
    }
}

type Output = Mp4<BufWriter<File>>;

enum Target {
    None,
    /// Waits for a key picture and for the sound that belongs to it.
    Waiting { path: PathBuf, pictures: Vec<Packet>, since: Instant },
    Writing { path: PathBuf, file: Output },
}

/// The thread that writes to the disk. Slow disks hold up nobody but this one.
fn files(engine: &Engine, inbox: Receiver<Order>) {
    let mut target = Target::None;
    let mut ring: Option<Ring> = None;
    let mut format: Option<VideoFormat> = None;
    let mut told = Instant::now();
    while let Ok(order) = inbox.recv() {
        let result = match order {
            Order::End => break,
            Order::Format(f) => {
                format = Some(f);
                Ok(())
            }
            Order::Ring(None) => {
                ring = None;
                engine.stats.lock().unwrap().clip = 0.0;
                Ok(())
            }
            Order::Ring(Some((seconds, bits))) => {
                ring = Ring::new(&std::env::temp_dir(), seconds, bits + 192_000).inspect_err(|e| engine.notify(format!("Instant clips do not work. {}", explain(e)), true)).ok();
                Ok(())
            }
            Order::StartFile(path) => {
                target = Target::Waiting { path, pictures: vec![], since: Instant::now() };
                engine.stats.lock().unwrap().recording = true;
                Ok(())
            }
            Order::StopFile => finish(engine, &mut target, &format),
            Order::SaveClip(path) => {
                save_clip(engine, &ring, &format, &path);
                Ok(())
            }
            Order::Packet(p) => {
                if let Some(r) = &mut ring
                    && let Err(e) = r.push(&p)
                {
                    engine.notify(format!("Instant clips stopped. {}", explain(&e)), true);
                    ring = None;
                }
                record(&mut target, p, &format)
            }
        };
        if let Err(e) = result {
            engine.record.store(false, Relaxed);
            let _ = finish(engine, &mut target, &format);
            engine.notify(format!("The recording was stopped. {}", explain(&e)), true);
        }
        if told.elapsed() > Duration::from_millis(100) {
            told = Instant::now();
            let mut s = engine.stats.lock().unwrap();
            s.clip = ring.as_ref().map_or(0.0, Ring::length);
            if let Target::Writing { file, .. } = &target {
                (s.seconds, s.bytes) = (file.seconds(), file.bytes());
            }
        }
    }
    let _ = finish(engine, &mut target, &format);
}

fn open(path: &Path, format: &VideoFormat, skip: u32) -> io::Result<Output> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    Mp4::new(BufWriter::with_capacity(1 << 20, File::create(path)?), format.clone(), SOUND_CONFIG.to_vec(), skip)
}

fn record(target: &mut Target, p: Packet, format: &Option<VideoFormat>) -> io::Result<()> {
    let Target::Waiting { path, pictures, since } = target else {
        if let Target::Writing { file, .. } = target {
            if p.video { file.add_video(p.data, p.time, p.key)? } else { file.add_audio(&p.data) }
        }
        return Ok(());
    };
    let Some(format) = format else { return Ok(()) };
    let mut sound = None;
    if p.video {
        if p.key || !pictures.is_empty() {
            pictures.push(p);
        }
    } else if let Some(first) = pictures.first()
        && audio_lead(first.time, p.time) < AUDIO_FRAME as i64
    {
        sound = Some(p);
    }
    // Without any sound for two seconds, begin with pictures only.
    if sound.is_none() && (pictures.is_empty() || since.elapsed() < Duration::from_secs(2)) {
        return Ok(());
    }
    let skip = sound.as_ref().map_or(0, |s| audio_lead(pictures[0].time, s.time).max(0));
    let mut file = open(path, format, skip as u32)?;
    for p in pictures.drain(..) {
        file.add_video(p.data, p.time, p.key)?;
    }
    if let Some(s) = sound {
        file.add_audio(&s.data);
    }
    *target = Target::Writing { path: std::mem::take(path), file };
    Ok(())
}

fn finish(engine: &Engine, target: &mut Target, format: &Option<VideoFormat>) -> io::Result<()> {
    let old = std::mem::replace(target, Target::None);
    engine.stats.lock().unwrap().recording = false;
    let (path, file) = match old {
        Target::None => return Ok(()),
        Target::Writing { path, file } => (path, file),
        Target::Waiting { path, pictures, .. } => {
            // Stopped again within a moment.
            let (Some(format), false) = (format, pictures.is_empty()) else { return Ok(()) };
            let mut file = open(&path, format, 0)?;
            for p in pictures {
                file.add_video(p.data, p.time, p.key)?;
            }
            (path, file)
        }
    };
    file.finish()?;
    engine.notices.lock().unwrap().push_back(Notice { text: "Recording saved".into(), bad: false, file: Some(path) });
    Ok(())
}

fn save_clip(engine: &Engine, ring: &Option<Ring>, format: &Option<VideoFormat>, path: &Path) {
    let (Some(ring), Some(format)) = (ring, format) else { return };
    let result = path.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|_| ring.save(path, format.clone(), &SOUND_CONFIG));
    let notice = match result {
        Ok(seconds) => Notice { text: format!("Clip saved, {seconds:.0} seconds"), bad: false, file: Some(path.to_path_buf()) },
        Err(e) => {
            let _ = std::fs::remove_file(path);
            Notice { text: format!("The clip could not be saved. {}", explain(&e)), bad: true, file: None }
        }
    };
    engine.notices.lock().unwrap().push_back(notice);
}

/// Error texts of Windows come in the language of the PC. The program speaks English.
fn explain(e: &io::Error) -> String {
    match e.raw_os_error() {
        Some(112 | 39) => "The disk is full.".into(),
        Some(5) => "Windows does not allow writing there.".into(),
        Some(3 | 21 | 53 | 67) => "The folder cannot be reached.".into(),
        Some(n) => format!("Windows error {n}."),
        None => e.to_string(),
    }
}
