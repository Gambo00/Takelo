//! Sound of the PC and the microphone. Both are placed on one common time line, mixed and compressed.

use crate::engine::Engine;
use crate::encode::{SOUND_DELAY, SoundEncoder};
use crate::mp4::AUDIO_FRAME;
use crate::replay::Packet;
use crate::system::clock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;
use windows::core::Result;

const RATE: i64 = 48_000;
/// How long the mixer waits for sound that is still on its way, in samples.
const PATIENCE: i64 = RATE / 10;

/// Position on the time line in samples, from a time in units of 100 nanoseconds.
pub fn position(time: i64) -> i64 {
    (time as i128 * RATE as i128 / 10_000_000) as i64
}

/// The last second of one sound source, stereo.
pub struct Line {
    data: Vec<f32>,
    /// Position after the newest sample.
    end: i64,
}

impl Line {
    const SIZE: i64 = RATE;

    pub fn new() -> Self {
        Line { data: vec![0.0; Self::SIZE as usize * 2], end: i64::MIN / 2 }
    }

    fn put(&mut self, at: i64, sample: [f32; 2]) {
        let i = at.rem_euclid(Self::SIZE) as usize * 2;
        self.data[i..i + 2].copy_from_slice(&sample);
    }

    /// Adds samples that belong to position `at`. The clocks of sound devices run a little faster or
    /// slower than the clock of the PC. That is evened out with single samples, which nobody can hear.
    pub fn write(&mut self, at: i64, stereo: &[f32]) {
        let n = stereo.len() as i64 / 2;
        if n == 0 {
            return;
        }
        let gap = at - self.end;
        if gap.abs() > RATE / 33 {
            // A real pause (or the very first sound): fill with silence.
            for p in self.end.max(at - Self::SIZE)..at {
                self.put(p, [0.0; 2]);
            }
            self.end = at;
        }
        let out = if gap.abs() > RATE / 33 || gap.abs() < 96 || n < 8 { n } else { n + gap.signum() };
        for i in 0..out {
            let x = i as f64 * (n - 1) as f64 / (out - 1).max(1) as f64;
            let (a, k) = (x as usize, x.fract() as f32);
            let b = (a + 1).min(n as usize - 1);
            let mix = |c: usize| stereo[a * 2 + c] * (1.0 - k) + stereo[b * 2 + c] * k;
            self.put(self.end + i, [mix(0), mix(1)]);
        }
        self.end += out;
    }

    /// Adds this source to `out`, starting at position `at`.
    pub fn mix_into(&self, at: i64, gain: f32, out: &mut [f32]) {
        for (i, s) in out.chunks_exact_mut(2).enumerate() {
            let p = at + i as i64;
            if p < self.end && p >= self.end - Self::SIZE {
                let i = p.rem_euclid(Self::SIZE) as usize * 2;
                s[0] += self.data[i] * gain;
                s[1] += self.data[i + 1] * gain;
            }
        }
    }

    /// The loudest sample in the last moment, left and right.
    pub fn peak(&self, now: i64, samples: i64) -> [f32; 2] {
        let mut part = vec![0.0; samples as usize * 2];
        self.mix_into(now - samples, 1.0, &mut part);
        part.chunks_exact(2).fold([0.0f32; 2], |m, s| [m[0].max(s[0].abs()), m[1].max(s[1].abs())])
    }
}

/// Reads one sound device in the background.
struct Tap {
    line: Arc<Mutex<Line>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Tap {
    fn start(microphone: bool, problem: Arc<Mutex<String>>) -> Tap {
        let line = Arc::new(Mutex::new(Line::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (l, s) = (line.clone(), stop.clone());
        if cfg!(test) && microphone {
            return Tap { line, stop, thread: None }; // tests never listen to anybody
        }
        let thread = std::thread::Builder::new().name("sound".into()).stack_size(256 << 10).spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            // The device may disappear or change at any time. Then simply begin again.
            while !s.load(Ordering::Relaxed) {
                let result = listen(microphone, &l, &s, &problem);
                if let Err(e) = result {
                    let text = match e.code().0 as u32 {
                        0x80070490 => if microphone { "No microphone found" } else { "No speakers found" }.to_string(),
                        0x80070005 => "Windows does not allow access. See Settings > Privacy > Microphone".to_string(),
                        _ => e.message().to_string(),
                    };
                    *problem.lock().unwrap() = text;
                    for _ in 0..10 {
                        if !s.load(Ordering::Relaxed) {
                            std::thread::sleep(Duration::from_millis(100));
                        }
                    }
                }
            }
        });
        Tap { line, stop, thread: thread.ok() }
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn device_id(d: &IMMDevice) -> String {
    unsafe {
        d.GetId().map_or(String::new(), |p| {
            let s = p.to_string().unwrap_or_default();
            CoTaskMemFree(Some(p.0.cast()));
            s
        })
    }
}

fn listen(microphone: bool, line: &Mutex<Line>, stop: &AtomicBool, problem: &Mutex<String>) -> Result<()> {
    unsafe {
        let all: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let flow = if microphone { eCapture } else { eRender };
        let device = all.GetDefaultAudioEndpoint(flow, eConsole)?;
        let id = device_id(&device);
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        // Windows converts to this format, whatever the device uses.
        let format = WAVEFORMATEX { wFormatTag: 3, nChannels: 2, nSamplesPerSec: 48_000, nAvgBytesPerSec: 384_000, nBlockAlign: 8, wBitsPerSample: 32, cbSize: 0 };
        let mut flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        if !microphone {
            flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
        }
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &format, None)?;
        let capture: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        problem.lock().unwrap().clear();
        let mut checked = Instant::now();
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(10));
            while capture.GetNextPacketSize()? > 0 {
                let (mut data, mut n, mut flags, mut time) = (std::ptr::null_mut(), 0, 0, 0u64);
                capture.GetBuffer(&mut data, &mut n, &mut flags, None, Some(&mut time))?;
                let bad_time = flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0;
                let at = if bad_time { position(clock()) - n as i64 } else { position(time as i64) };
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                    line.lock().unwrap().write(at, &vec![0.0; n as usize * 2]);
                } else {
                    line.lock().unwrap().write(at, std::slice::from_raw_parts(data as *const f32, n as usize * 2));
                }
                capture.ReleaseBuffer(n)?;
            }
            // Headphones plugged in? Then follow Windows to the new device.
            if checked.elapsed() > Duration::from_secs(2) {
                checked = Instant::now();
                if device_id(&all.GetDefaultAudioEndpoint(flow, eConsole)?) != id {
                    break;
                }
            }
        }
        let _ = client.Stop();
        Ok(())
    }
}

/// Runs in its own thread until the program ends.
pub fn run(engine: &Engine) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let (mut desktop, mut mic): (Option<Tap>, Option<Tap>) = (None, None);
    // (start of the time line, encoder, next sample to mix, packets sent)
    let mut session: Option<(i64, SoundEncoder, i64, i64)> = None;
    while !engine.quit.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(15));
        let channels = {
            let p = engine.project.lock().unwrap();
            [p.desktop, p.mic]
        };
        let start = engine.session_start.load(Ordering::Relaxed);
        let active = start != 0 || engine.visible.load(Ordering::Relaxed);
        for (i, (tap, c)) in [(&mut desktop, channels[0]), (&mut mic, channels[1])].into_iter().enumerate() {
            // A device that is not needed is closed, so Windows also shows that nobody listens.
            match (c.on && active, tap.is_some()) {
                (true, false) => *tap = Some(Tap::start(i == 1, engine.sound_problem[i].clone())),
                (false, true) => {
                    *tap = None;
                    engine.sound_problem[i].lock().unwrap().clear();
                }
                _ => {}
            }
        }

        let now = position(clock());
        let mut levels = [[0.0f32; 2]; 2];
        for (l, (tap, c)) in levels.iter_mut().zip([(&desktop, channels[0]), (&mic, channels[1])]) {
            if let Some(t) = tap {
                *l = t.line.lock().unwrap().peak(now - RATE / 50, RATE / 25).map(|v| v * c.gain());
            }
        }
        *engine.levels.lock().unwrap() = levels;

        if start == 0 {
            session = None;
            continue;
        }
        if session.as_ref().is_none_or(|s| s.0 != start) {
            match SoundEncoder::new() {
                Ok(e) => session = Some((start, e, 0, 0)),
                Err(e) => {
                    engine.notify(format!("The sound cannot be recorded. {}", e.message()), true);
                    // Do not try again for this recording.
                    while engine.session_start.load(Ordering::Relaxed) == start && !engine.quit.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    continue;
                }
            }
        }
        let Some((_, encoder, next, sent)) = &mut session else { continue };
        let origin = position(start);
        while origin + *next + AUDIO_FRAME as i64 + PATIENCE <= now {
            let mut mix = [0.0f32; AUDIO_FRAME as usize * 2];
            for (tap, c) in [(&desktop, channels[0]), (&mic, channels[1])] {
                if let Some(t) = tap {
                    t.line.lock().unwrap().mix_into(origin + *next, c.gain(), &mut mix);
                }
            }
            *next += AUDIO_FRAME as i64;
            let samples = mix.map(|v| (limit(v) * 32767.0) as i16);
            match encoder.encode(&samples) {
                Ok(packets) => {
                    // Each call gives back the packet of an earlier one.
                    for data in packets {
                        let time = *sent * AUDIO_FRAME as i64 - SOUND_DELAY;
                        *sent += 1;
                        engine.send_packet(Packet { video: false, key: true, time, data });
                    }
                }
                Err(e) => engine.notify(format!("Sound: {}", e.message()), true),
            }
        }
    }
}

/// Loud passages of two sources together would crackle. This rounds them off instead.
fn limit(v: f32) -> f32 {
    let a = v.abs();
    if a <= 0.8 { v } else { v.signum() * (0.8 + 0.2 * ((a - 0.8) / 0.2).tanh()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(from: i64, n: i64) -> Vec<f32> {
        (from..from + n).flat_map(|i| [(i as f32 * 0.05).sin() * 0.5; 2]).collect()
    }

    #[test]
    fn pauses_become_silence() {
        let mut l = Line::new();
        l.write(1000, &tone(0, 480));
        l.write(6000, &tone(0, 480));
        let mut out = vec![0.0; 6000 * 2];
        l.mix_into(1000, 1.0, &mut out);
        assert!(out[100 * 2] != 0.0 && out[5100 * 2] != 0.0);
        assert!(out[480 * 2..5000 * 2].iter().all(|v| *v == 0.0));
        // What was never recorded is silent as well.
        let mut out = vec![0.0; 200];
        l.mix_into(900_000, 1.0, &mut out);
        assert!(out.iter().all(|v| *v == 0.0));
    }

    #[test]
    fn different_clocks_do_not_crackle() {
        // A device that is 0.05 % slow and reports slightly jumping times, for two minutes.
        let mut l = Line::new();
        let (mut fed, mut worst, mut late) = (0i64, 0.0f32, 0i64);
        for k in 0..12_000i64 {
            let at = 10_000 + (fed as f64 * 1.0005) as i64 + (k % 3) * 20;
            l.write(at, &tone(fed, 480));
            fed += 480;
            late = late.max((at + 480 - l.end).abs());
            let mut out = vec![0.0; 482 * 2];
            l.mix_into(l.end - 482, 1.0, &mut out);
            if k > 1 {
                worst = out.chunks_exact(2).collect::<Vec<_>>().windows(2).fold(worst, |w, p| w.max((p[1][0] - p[0][0]).abs()));
            }
        }
        assert!(late < 200, "stays in step, off by {late} samples");
        assert!(worst < 0.06, "largest jump between two samples: {worst}");
    }

    #[test]
    fn loud_sound_is_rounded_off() {
        assert_eq!(limit(0.5), 0.5);
        assert!(limit(3.0) <= 1.0 && limit(-9.0) >= -1.0 && limit(1.0) > 0.9);
    }
}
