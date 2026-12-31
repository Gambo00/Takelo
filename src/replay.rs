//! Keeps the last seconds of picture and sound, so that a clip can be saved afterwards.
//!
//! The data lives in a temporary file instead of memory. Windows keeps such files in its cache where
//! possible and deletes them when the program ends, whatever happens.

use crate::mp4::{AUDIO_FRAME, AUDIO_SCALE, Mp4, VIDEO_SCALE, VideoFormat};
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::path::Path;

/// One compressed picture or sound packet.
pub struct Packet {
    pub video: bool,
    pub key: bool,
    /// In `VIDEO_SCALE` for pictures, in sound samples for sound. Both count from the same moment.
    pub time: i64,
    pub data: Vec<u8>,
}

impl Packet {
    pub fn seconds(&self) -> f64 {
        self.time as f64 / if self.video { VIDEO_SCALE } else { AUDIO_SCALE } as f64
    }
}

struct Entry {
    at: u64,
    len: u32,
    video: bool,
    key: bool,
    time: i64,
}

pub struct Ring {
    file: File,
    size: u64,
    /// Total bytes ever written; the place in the file is this modulo `size`.
    head: u64,
    entries: VecDeque<Entry>,
    seconds: u32,
}

/// How far the first sound packet begins before the first picture, in sound samples.
pub fn audio_lead(video_time: i64, audio_time: i64) -> i64 {
    video_time * AUDIO_SCALE as i64 / VIDEO_SCALE as i64 - audio_time
}

impl Ring {
    pub fn new(folder: &Path, seconds: u32, bits_per_second: u32) -> io::Result<Self> {
        let name = format!("takelo-clip-{}.tmp", std::process::id());
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .share_mode(0)
            .custom_flags(0x0400_0000) // delete on close
            .attributes(0x100) // temporary
            .open(folder.join(name))?;
        let size = (seconds as u64 + 4) * bits_per_second as u64 / 8 * 2 + (4 << 20);
        Ok(Ring { file, size, head: 0, entries: VecDeque::new(), seconds })
    }

    pub fn push(&mut self, p: &Packet) -> io::Result<()> {
        let len = p.data.len() as u64;
        if len > self.size / 2 {
            return Ok(());
        }
        let left = self.size - self.head % self.size;
        if left < len {
            self.head += left; // never split a packet at the end of the file
        }
        self.write(self.head % self.size, &p.data)?;
        self.entries.push_back(Entry { at: self.head, len: len as u32, video: p.video, key: p.key, time: p.time });
        self.head += len;
        while self.entries.front().is_some_and(|e| e.at + self.size < self.head) {
            self.entries.pop_front();
        }
        // Forget what is too old, but keep the key picture that the clip needs as its start.
        let newest = p.seconds();
        while let Some(second) = self.second_key() {
            if newest - second < self.seconds as f64 {
                break;
            }
            self.entries.pop_front();
            while self.entries.front().is_some_and(|e| !(e.video && e.key)) {
                self.entries.pop_front();
            }
        }
        Ok(())
    }

    /// Time of the second key picture: everything before it is a complete part that may go.
    fn second_key(&self) -> Option<f64> {
        let mut keys = self.entries.iter().filter(|e| e.video && e.key);
        keys.next()?;
        keys.next().map(|e| e.time as f64 / VIDEO_SCALE as f64)
    }

    fn write(&self, mut at: u64, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            let n = self.file.seek_write(data, at)?;
            data = &data[n..];
            at += n as u64;
        }
        Ok(())
    }

    fn read(&self, e: &Entry) -> io::Result<Vec<u8>> {
        let mut data = vec![0; e.len as usize];
        let (mut done, start) = (0, e.at % self.size);
        while done < data.len() {
            match self.file.seek_read(&mut data[done..], start + done as u64)? {
                0 => return Err(io::ErrorKind::UnexpectedEof.into()),
                n => done += n,
            }
        }
        Ok(data)
    }

    pub fn length(&self) -> f64 {
        let mut video = self.entries.iter().filter(|e| e.video);
        match (video.find(|e| e.key), self.entries.iter().rev().find(|e| e.video)) {
            (Some(a), Some(b)) => (b.time - a.time) as f64 / VIDEO_SCALE as f64,
            _ => 0.0,
        }
    }

    /// Writes everything that is kept to a file of its own.
    pub fn save(&self, path: &Path, format: VideoFormat, audio_config: &[u8]) -> io::Result<f64> {
        let first = self.entries.iter().position(|e| e.video && e.key).ok_or_else(|| io::Error::other("There is nothing to save yet."))?;
        let start = self.entries[first].time;
        // The sound packet that is playing when the first picture appears.
        let wanted = |e: &Entry| !e.video && audio_lead(start, e.time) < AUDIO_FRAME as i64;
        let first_sound = self.entries.iter().filter(|e| wanted(e)).map(|e| e.time).min();
        let skip = first_sound.map_or(0, |t| audio_lead(start, t).max(0)) as u32;
        let out = BufWriter::with_capacity(1 << 20, File::create(path)?);
        let mut mp4 = Mp4::new(out, format, audio_config.to_vec(), skip)?;
        for (i, e) in self.entries.iter().enumerate() {
            if e.video && i >= first {
                mp4.add_video(self.read(e)?, e.time, e.key)?;
            } else if wanted(e) {
                mp4.add_audio(&self.read(e)?);
            }
        }
        let seconds = mp4.seconds();
        mp4.finish()?.flush()?;
        Ok(seconds)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_only_the_last_seconds() {
        let dir = std::env::temp_dir();
        let mut r = Ring::new(&dir, 5, 80_000).unwrap();
        r.size = 40_000; // small, so that it wraps around many times
        for i in 0..1800i64 {
            r.push(&Packet { video: true, key: i % 30 == 0, time: i * 3000, data: vec![(i % 251) as u8; 90 + (i % 7) as usize] }).unwrap();
            r.push(&Packet { video: false, key: true, time: i * 1600, data: vec![7; 40] }).unwrap();
        }
        assert!((5.0..6.1).contains(&r.length()), "{}", r.length());
        for e in r.entries.iter().filter(|e| e.video) {
            let i = e.time / 3000;
            assert_eq!(r.read(e).unwrap(), vec![(i % 251) as u8; 90 + (i % 7) as usize]);
        }
        let path = dir.join(format!("takelo-test-{}.mp4", std::process::id()));
        let format = VideoFormat { width: 64, height: 64, fps: 30, sps: vec![0x67, 77, 0, 31], pps: vec![0x68] };
        let seconds = r.save(&path, format, &[0x11, 0x90]).unwrap();
        assert!((5.0..6.1).contains(&seconds));
        std::fs::remove_file(path).unwrap();
        // When the data does not fit, the oldest goes first and nothing gets mixed up.
        for i in 0..400i64 {
            r.push(&Packet { video: true, key: i % 30 == 0, time: (1800 + i) * 3000, data: vec![(i % 251) as u8; 900] }).unwrap();
        }
        assert!(r.entries.iter().all(|e| e.at + r.size >= r.head));
        let last = r.entries.back().unwrap();
        assert_eq!(r.read(last).unwrap(), vec![(399 % 251) as u8; 900]);
    }
}
