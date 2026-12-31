//! Writes MP4 files with one H.264 and one AAC track.
//!
//! While recording, the file grows in small complete pieces (fragments). If the PC crashes, everything
//! up to the last second can still be played. When the recording ends normally, a classic index is
//! added and the pieces are hidden behind it, so that every player and video editor accepts the file.

use std::io::{self, Seek, SeekFrom, Write};

/// Time unit of the video track. Divides evenly by all usual frame rates.
pub const VIDEO_SCALE: u32 = 90_000;
pub const AUDIO_SCALE: u32 = 48_000;
/// Sound samples in one AAC packet.
pub const AUDIO_FRAME: u32 = 1024;
const MOVIE_SCALE: u32 = 1000;

#[derive(Clone, Debug, PartialEq)]
pub struct VideoFormat {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
}

#[derive(Default)]
struct Track {
    /// Size of every sample; the top bit marks a picture that can be decoded on its own.
    sizes: Vec<u32>,
    /// (number of samples, duration of each)
    times: Vec<(u32, u32)>,
    /// (position in the file, number of samples)
    chunks: Vec<(u64, u32)>,
    /// Samples that are already in the file.
    written: usize,
    written_time: u64,
    total_time: u64,
    waiting: Vec<u8>,
    waiting_times: Vec<u32>,
}

const KEY: u32 = 1 << 31;

impl Track {
    fn add(&mut self, data: &[u8], duration: u32, key: bool) {
        self.sizes.push(data.len() as u32 | if key { KEY } else { 0 });
        match self.times.last_mut() {
            Some((count, d)) if *d == duration => *count += 1,
            _ => self.times.push((1, duration)),
        }
        self.total_time += duration as u64;
        self.waiting.extend_from_slice(data);
        self.waiting_times.push(duration);
    }
}

pub struct Mp4<W: Write + Seek> {
    out: W,
    pos: u64,
    cover: u64,
    format: VideoFormat,
    audio_config: Vec<u8>,
    audio_skip: u32,
    fragments: u32,
    video: Track,
    audio: Track,
    /// The last picture. Its duration is only known when the next one arrives.
    held: Option<(Vec<u8>, i64, bool)>,
}

/// Builds nested boxes: writes the size afterwards.
fn boxed(out: &mut Vec<u8>, name: &[u8; 4], fill: impl FnOnce(&mut Vec<u8>)) {
    let start = out.len();
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(name);
    fill(out);
    let size = (out.len() - start) as u32;
    out[start..start + 4].copy_from_slice(&size.to_be_bytes());
}

fn u16b(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_be_bytes());
}
fn u32b(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_be_bytes());
}
fn u64b(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_be_bytes());
}
fn matrix(out: &mut Vec<u8>) {
    for v in [0x10000u32, 0, 0, 0, 0x10000, 0, 0, 0, 0x40000000] {
        u32b(out, v);
    }
}
/// Length field of the MPEG-4 descriptors, always in its four byte form.
fn descriptor(out: &mut Vec<u8>, tag: u8, body: &[u8]) {
    let n = body.len() as u32;
    out.extend_from_slice(&[tag, 0x80 | (n >> 21) as u8, 0x80 | (n >> 14) as u8, 0x80 | (n >> 7) as u8, (n & 0x7F) as u8]);
    out.extend_from_slice(body);
}

impl<W: Write + Seek> Mp4<W> {
    /// `audio_skip`: how many sound samples at the start to leave out, because the first sound packet
    /// begins a little before the first picture.
    pub fn new(mut out: W, format: VideoFormat, audio_config: Vec<u8>, audio_skip: u32) -> io::Result<Self> {
        let mut head = Vec::new();
        boxed(&mut head, b"ftyp", |b| {
            b.extend_from_slice(b"isom");
            u32b(b, 0x200);
            b.extend_from_slice(b"isomiso5iso6avc1mp41");
        });
        let cover = head.len() as u64;
        // Becomes the head of one large data box when the file is finished.
        boxed(&mut head, b"free", |b| u64b(b, 0));
        let mut mp4 = Mp4 {
            out: {
                out.write_all(&head)?;
                out
            },
            pos: head.len() as u64,
            cover,
            format,
            audio_config,
            audio_skip,
            fragments: 0,
            video: Track::default(),
            audio: Track::default(),
            held: None,
        };
        let moov = mp4.index(true);
        mp4.put(&moov)?;
        Ok(mp4)
    }

    fn put(&mut self, data: &[u8]) -> io::Result<()> {
        self.out.write_all(data)?;
        self.pos += data.len() as u64;
        Ok(())
    }

    /// `time` counts in `VIDEO_SCALE` from any fixed start.
    pub fn add_video(&mut self, data: Vec<u8>, time: i64, key: bool) -> io::Result<()> {
        if let Some((old, start, old_key)) = self.held.take() {
            self.video.add(&old, (time - start).clamp(1, VIDEO_SCALE as i64 * 10) as u32, old_key);
        }
        let long = self.video.total_time - self.video.written_time >= VIDEO_SCALE as u64 && key;
        if long || self.video.waiting.len() > 6 << 20 {
            self.flush()?;
        }
        self.held = Some((data, time, key));
        Ok(())
    }

    pub fn add_audio(&mut self, data: &[u8]) {
        self.audio.add(data, AUDIO_FRAME, true);
    }

    pub fn seconds(&self) -> f64 {
        self.video.total_time as f64 / VIDEO_SCALE as f64
    }

    pub fn bytes(&self) -> u64 {
        self.pos + (self.video.waiting.len() + self.audio.waiting.len()) as u64
    }

    /// Writes everything that is waiting as one complete piece.
    fn flush(&mut self) -> io::Result<()> {
        if self.video.waiting_times.is_empty() && self.audio.waiting_times.is_empty() {
            return Ok(());
        }
        self.fragments += 1;
        let video_len = self.video.waiting.len();
        let mut moof = Vec::new();
        let mut patches = Vec::new();
        let number = self.fragments;
        boxed(&mut moof, b"moof", |b| {
            boxed(b, b"mfhd", |b| {
                u32b(b, 0);
                u32b(b, number);
            });
            for (id, t, before) in [(1u32, &self.video, 0usize), (2, &self.audio, video_len)] {
                if t.waiting_times.is_empty() {
                    continue;
                }
                boxed(b, b"traf", |b| {
                    boxed(b, b"tfhd", |b| {
                        u32b(b, 0x020000); // positions count from the start of this piece
                        u32b(b, id);
                    });
                    boxed(b, b"tfdt", |b| {
                        u32b(b, 1 << 24);
                        u64b(b, t.written_time);
                    });
                    boxed(b, b"trun", |b| {
                        u32b(b, 0x000701); // position, then duration, size and flags of each sample
                        u32b(b, t.waiting_times.len() as u32);
                        patches.push((b.len(), before));
                        u32b(b, 0);
                        for (d, s) in t.waiting_times.iter().zip(&t.sizes[t.written..]) {
                            u32b(b, *d);
                            u32b(b, s & !KEY);
                            u32b(b, if s & KEY != 0 { 0x0200_0000 } else { 0x0101_0000 });
                        }
                    });
                });
            }
        });
        for (at, before) in patches {
            let v = (moof.len() + 8 + before) as u32;
            moof[at..at + 4].copy_from_slice(&v.to_be_bytes());
        }
        let total = (video_len + self.audio.waiting.len() + 8) as u32;
        u32b(&mut moof, total);
        moof.extend_from_slice(b"mdat");
        self.put(&moof)?;
        for audio in [false, true] {
            let t = if audio { &mut self.audio } else { &mut self.video };
            let count = t.waiting_times.len();
            if count > 0 {
                self.out.write_all(&t.waiting)?;
                t.chunks.push((self.pos, count as u32));
                self.pos += t.waiting.len() as u64;
                t.waiting.clear();
                t.waiting_times.clear();
                t.written += count;
                t.written_time = t.total_time;
            }
        }
        Ok(())
    }

    /// Adds the classic index and returns the output.
    pub fn finish(mut self) -> io::Result<W> {
        if let Some((data, _, key)) = self.held.take() {
            let usual = VIDEO_SCALE / self.format.fps.max(1);
            self.video.add(&data, usual, key);
        }
        self.flush()?;
        let moov = self.index(false);
        let covered = self.pos - self.cover;
        self.put(&moov)?;
        self.out.flush()?;
        // Only now the old pieces disappear behind one large data box. Before this moment the file is
        // valid as a list of pieces, afterwards as a classic file.
        let mut head = Vec::new();
        u32b(&mut head, 1);
        head.extend_from_slice(b"mdat");
        u64b(&mut head, covered);
        self.out.seek(SeekFrom::Start(self.cover))?;
        self.out.write_all(&head)?;
        self.out.seek(SeekFrom::End(0))?;
        self.out.flush()?;
        Ok(self.out)
    }

    fn index(&self, pieces: bool) -> Vec<u8> {
        let to_movie = |time: u64, scale: u32| time * MOVIE_SCALE as u64 / scale as u64;
        let video_time = to_movie(self.video.total_time, VIDEO_SCALE);
        let audio_time = to_movie(self.audio.total_time.saturating_sub(self.audio_skip as u64), AUDIO_SCALE);
        let f = &self.format;
        let mut out = Vec::new();
        boxed(&mut out, b"moov", |b| {
            boxed(b, b"mvhd", |b| {
                u32b(b, 1 << 24);
                u64b(b, 0);
                u64b(b, 0);
                u32b(b, MOVIE_SCALE);
                u64b(b, video_time.max(audio_time));
                u32b(b, 0x10000);
                u16b(b, 0x100);
                b.extend_from_slice(&[0; 10]);
                matrix(b);
                b.extend_from_slice(&[0; 24]);
                u32b(b, 3);
            });
            for video in [true, false] {
                let t = if video { &self.video } else { &self.audio };
                let time = if video { video_time } else { audio_time };
                boxed(b, b"trak", |b| {
                    boxed(b, b"tkhd", |b| {
                        u32b(b, 1 << 24 | 3);
                        u64b(b, 0);
                        u64b(b, 0);
                        u32b(b, if video { 1 } else { 2 });
                        u32b(b, 0);
                        u64b(b, time);
                        b.extend_from_slice(&[0; 12]);
                        u16b(b, if video { 0 } else { 0x100 });
                        u16b(b, 0);
                        matrix(b);
                        u32b(b, if video { f.width << 16 } else { 0 });
                        u32b(b, if video { f.height << 16 } else { 0 });
                    });
                    if !video && self.audio_skip > 0 {
                        boxed(b, b"edts", |b| {
                            boxed(b, b"elst", |b| {
                                u32b(b, 1 << 24);
                                u32b(b, 1);
                                u64b(b, time);
                                u64b(b, self.audio_skip as u64);
                                u32b(b, 0x10000);
                            })
                        });
                    }
                    boxed(b, b"mdia", |b| {
                        boxed(b, b"mdhd", |b| {
                            u32b(b, 1 << 24);
                            u64b(b, 0);
                            u64b(b, 0);
                            u32b(b, if video { VIDEO_SCALE } else { AUDIO_SCALE });
                            u64b(b, t.total_time);
                            u16b(b, 0x55C4); // no particular language
                            u16b(b, 0);
                        });
                        boxed(b, b"hdlr", |b| {
                            u64b(b, 0);
                            b.extend_from_slice(if video { b"vide" } else { b"soun" });
                            b.extend_from_slice(&[0; 12]);
                            b.extend_from_slice(if video { b"Video\0" } else { b"Sound\0" });
                        });
                        boxed(b, b"minf", |b| {
                            if video {
                                boxed(b, b"vmhd", |b| {
                                    u32b(b, 1);
                                    u64b(b, 0);
                                });
                            } else {
                                boxed(b, b"smhd", |b| u64b(b, 0));
                            }
                            boxed(b, b"dinf", |b| {
                                boxed(b, b"dref", |b| {
                                    u32b(b, 0);
                                    u32b(b, 1);
                                    boxed(b, b"url ", |b| u32b(b, 1));
                                })
                            });
                            boxed(b, b"stbl", |b| self.sample_tables(b, t, video, pieces));
                        });
                    });
                });
            }
            if pieces {
                boxed(b, b"mvex", |b| {
                    for id in [1, 2] {
                        boxed(b, b"trex", |b| {
                            for v in [0, id, 1, 0, 0, 0] {
                                u32b(b, v);
                            }
                        });
                    }
                });
            }
        });
        out
    }

    fn sample_tables(&self, b: &mut Vec<u8>, t: &Track, video: bool, empty: bool) {
        let f = &self.format;
        boxed(b, b"stsd", |b| {
            u32b(b, 0);
            u32b(b, 1);
            if video {
                boxed(b, b"avc1", |b| {
                    b.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1]);
                    b.extend_from_slice(&[0; 16]);
                    u16b(b, f.width as u16);
                    u16b(b, f.height as u16);
                    u32b(b, 0x480000);
                    u32b(b, 0x480000);
                    u32b(b, 0);
                    u16b(b, 1);
                    b.extend_from_slice(&[0; 32]);
                    u16b(b, 24);
                    u16b(b, 0xFFFF);
                    boxed(b, b"avcC", |b| {
                        let p = |i: usize| f.sps.get(i).copied().unwrap_or(0);
                        b.extend_from_slice(&[1, p(1), p(2), p(3), 0xFF, 0xE1]);
                        u16b(b, f.sps.len() as u16);
                        b.extend_from_slice(&f.sps);
                        b.push(1);
                        u16b(b, f.pps.len() as u16);
                        b.extend_from_slice(&f.pps);
                        if matches!(p(1), 100 | 110 | 122 | 144) {
                            b.extend_from_slice(&[0xFD, 0xF8, 0xF8, 0]); // 4:2:0, 8 bit
                        }
                    });
                    boxed(b, b"colr", |b| {
                        b.extend_from_slice(b"nclx");
                        for v in [1, 1, 1] {
                            u16b(b, v); // BT.709, the colours of HD video
                        }
                        b.push(0);
                    });
                });
            } else {
                boxed(b, b"mp4a", |b| {
                    b.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1]);
                    u64b(b, 0);
                    u16b(b, 2);
                    u16b(b, 16);
                    u32b(b, 0);
                    u32b(b, AUDIO_SCALE << 16);
                    boxed(b, b"esds", |b| {
                        u32b(b, 0);
                        let mut decoder = vec![0x40, 0x15, 0, 0x18, 0];
                        u32b(&mut decoder, 256_000);
                        u32b(&mut decoder, 192_000);
                        descriptor(&mut decoder, 5, &self.audio_config);
                        let mut stream = vec![0, 2, 0];
                        descriptor(&mut stream, 4, &decoder);
                        descriptor(&mut stream, 6, &[2]);
                        descriptor(b, 3, &stream);
                    });
                });
            }
        });
        let list = |b: &mut Vec<u8>, name: &[u8; 4], rows: &[Vec<u32>]| {
            boxed(b, name, |b| {
                u32b(b, 0);
                u32b(b, rows.len() as u32);
                rows.iter().flatten().for_each(|v| u32b(b, *v));
            })
        };
        if empty {
            list(b, b"stts", &[]);
            list(b, b"stsc", &[]);
            boxed(b, b"stsz", |b| b.extend_from_slice(&[0; 12]));
            list(b, b"stco", &[]);
            return;
        }
        list(b, b"stts", &t.times.iter().map(|(n, d)| vec![*n, *d]).collect::<Vec<_>>());
        if video {
            let keys = t.sizes.iter().enumerate().filter(|(_, s)| *s & KEY != 0);
            list(b, b"stss", &keys.map(|(i, _)| vec![i as u32 + 1]).collect::<Vec<_>>());
        }
        let mut rows: Vec<Vec<u32>> = Vec::new();
        for (i, (_, count)) in t.chunks.iter().enumerate() {
            if rows.last().is_none_or(|r| r[1] != *count) {
                rows.push(vec![i as u32 + 1, *count, 1]);
            }
        }
        list(b, b"stsc", &rows);
        boxed(b, b"stsz", |b| {
            u32b(b, 0);
            u32b(b, 0);
            u32b(b, t.sizes.len() as u32);
            t.sizes.iter().for_each(|s| u32b(b, s & !KEY));
        });
        boxed(b, b"co64", |b| {
            u32b(b, 0);
            u32b(b, t.chunks.len() as u32);
            t.chunks.iter().for_each(|(at, _)| u64b(b, *at));
        });
    }
}

/// Splits the output of an H.264 encoder at its start codes.
pub fn units(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i);
            i += 3;
        } else {
            i += 1;
        }
    }
    starts
        .iter()
        .enumerate()
        .map(|(n, s)| {
            let mut end = starts.get(n + 1).copied().unwrap_or(data.len());
            while end > s + 3 && data[end - 1] == 0 {
                end -= 1; // belongs to the next start code
            }
            &data[s + 3..end]
        })
        .filter(|u| !u.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn boxes(data: &[u8]) -> Vec<(String, usize, usize)> {
        let (mut at, mut found) = (0, Vec::new());
        while at + 8 <= data.len() {
            let mut size = u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) as usize;
            if size == 1 {
                size = u64::from_be_bytes(data[at + 8..at + 16].try_into().unwrap()) as usize;
            }
            assert!(size >= 8 && at + size <= data.len(), "box at {at} has the wrong size {size}");
            found.push((String::from_utf8_lossy(&data[at + 4..at + 8]).into_owned(), at, size));
            at += size;
        }
        assert_eq!(at, data.len());
        found
    }

    fn sample_file(finish: bool) -> (Vec<u8>, Vec<Vec<u8>>) {
        let format = VideoFormat { width: 640, height: 360, fps: 30, sps: vec![0x67, 77, 0, 31, 9], pps: vec![0x68, 1] };
        let mut m = Mp4::new(Cursor::new(Vec::new()), format, vec![0x11, 0x90], 300).unwrap();
        let mut pictures = Vec::new();
        for i in 0..100i64 {
            let data = vec![i as u8; 50 + i as usize];
            pictures.push(data.clone());
            m.add_video(data, 7000 + i * 3000, i % 30 == 0).unwrap();
            m.add_audio(&[0xAA; 20]);
        }
        let out = if finish { m.finish().unwrap() } else { m.out };
        (out.into_inner(), pictures)
    }

    #[test]
    fn finished_file_is_a_classic_mp4() {
        let (file, pictures) = sample_file(true);
        let top: Vec<_> = boxes(&file).into_iter().map(|b| b.0).collect();
        assert_eq!(top, ["ftyp", "mdat", "moov"]);
        // Follow the index to every picture.
        let co = file.windows(4).rposition(|w| w == b"co64").unwrap(); // last one is the sound
        let co = file[..co].windows(4).rposition(|w| w == b"co64").unwrap();
        let count = u32::from_be_bytes(file[co + 8..co + 12].try_into().unwrap()) as usize;
        assert!(count >= 3);
        let mut index = 0;
        for c in 0..count {
            let at = co + 12 + c * 8;
            let mut pos = u64::from_be_bytes(file[at..at + 8].try_into().unwrap()) as usize;
            let next = if c + 1 < count { 30 } else { pictures.len() - index };
            for _ in 0..next {
                assert_eq!(&file[pos..pos + pictures[index].len()], &pictures[index][..], "picture {index}");
                pos += pictures[index].len();
                index += 1;
            }
        }
        assert_eq!(index, 100);
    }

    #[test]
    fn unfinished_file_is_a_list_of_pieces() {
        let (file, _) = sample_file(false);
        let top: Vec<_> = boxes(&file).into_iter().map(|b| b.0).collect();
        assert_eq!(top, ["ftyp", "free", "moov", "moof", "mdat", "moof", "mdat", "moof", "mdat"]);
    }

    #[test]
    fn start_codes_are_found() {
        let data = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3, 0, 0, 1, 0x65, 0, 0, 3, 1];
        assert_eq!(units(&data), [&[0x67, 1, 2][..], &[0x68, 3], &[0x65, 0, 0, 3, 1]]);
        assert!(units(&[]).is_empty() && units(&[1, 2, 3]).is_empty());
    }
}
