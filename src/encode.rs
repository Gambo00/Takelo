//! Turns pictures into H.264 and sound into AAC, with the encoders that Windows and the graphics card bring along.

use crate::gpu::{Gpu, VideoPicture};
use crate::mp4::{VideoFormat, units};
use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_UI4};
use windows::core::{Error, GUID, Interface, Result};

const SOFTWARE_H264: GUID = GUID::from_u128(0x6CA50344_051A_4DED_9779_A43305165E35);
const SOFTWARE_AAC: GUID = GUID::from_u128(0x93AF0C51_2275_45D2_A35B_F2BA21CAED00);

/// Fails on Windows editions without video support ("N" editions without the Media Feature Pack).
pub fn start() -> Result<()> {
    unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }
}

fn failed(text: &str) -> Error {
    Error::new(windows::Win32::Foundation::E_FAIL, text)
}

fn pair(a: u32, b: u32) -> u64 {
    (a as u64) << 32 | b as u64
}

fn video_type(format: &GUID, w: u32, h: u32, fps: u32) -> Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, format)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, pair(w, h))?;
        t.SetUINT64(&MF_MT_FRAME_RATE, pair(fps, 1))?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        Ok(t)
    }
}

/// One finished picture.
pub struct Encoded {
    /// Number of the picture, as given to `encode`.
    pub number: i64,
    pub key: bool,
    pub data: Vec<u8>,
}

/// How the encoder decides about the amount of data.
#[derive(Clone, Copy, Debug)]
#[cfg_attr(not(test), allow(dead_code))]
pub enum Mode {
    /// A fixed average. Works everywhere, but wastes space on still pictures.
    Average,
    /// A fixed average that is only used up when the picture needs it: this is the finest
    /// quantisation allowed (0 to 51, lower is better), so still pictures cost almost nothing.
    Capped(u32),
}

pub struct VideoEncoder {
    transform: IMFTransform,
    settings: Option<ICodecAPI>,
    /// Only encoders in hardware work in the background and report with events.
    events: Option<IMFMediaEventGenerator>,
    _manager: Option<IMFDXGIDeviceManager>,
    w: u32,
    h: u32,
    fps: u32,
    wanted: u32,
    drained: bool,
    pub format: VideoFormat,
    pub name: String,
}

unsafe impl Send for VideoEncoder {}

impl VideoEncoder {
    /// The encoder of the graphics card if there is one, otherwise the one of Windows.
    pub fn new(gpu: &Gpu, w: u32, h: u32, fps: u32, bitrate: u32, mode: Mode) -> Result<Self> {
        if !gpu.software {
            for activate in hardware_encoders() {
                let name = friendly_name(&activate);
                let made = unsafe { activate.ActivateObject::<IMFTransform>() }.and_then(|t| Self::setup(gpu, t, name, true, w, h, fps, bitrate, mode));
                match made {
                    Ok(e) => return Ok(e),
                    Err(e) => eprintln!("Encoder in hardware: {e}"),
                }
            }
        }
        let t = unsafe { CoCreateInstance(&SOFTWARE_H264, None, CLSCTX_INPROC_SERVER)? };
        Self::setup(gpu, t, "Windows (processor)".into(), false, w, h, fps, bitrate, mode)
    }

    #[allow(clippy::too_many_arguments)]
    fn setup(gpu: &Gpu, t: IMFTransform, name: String, hardware: bool, w: u32, h: u32, fps: u32, bitrate: u32, mode: Mode) -> Result<Self> {
        unsafe {
            let (mut events, mut manager) = (None, None);
            if hardware {
                t.GetAttributes()?.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                events = Some(t.cast()?);
                let (mut token, mut m) = (0, None);
                MFCreateDXGIDeviceManager(&mut token, &mut m)?;
                let m = m.ok_or_else(|| failed("No device manager."))?;
                m.ResetDevice(&gpu.device, token)?;
                t.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, m.as_raw() as usize)?;
                manager = Some(m);
            }
            let settings: Option<ICodecAPI> = t.cast().ok();
            let set = |key: &GUID, value: VARIANT| settings.as_ref().is_some_and(|s| s.SetValue(key, &value).is_ok());
            let control = |mode: eAVEncCommonRateControlMode| set(&CODECAPI_AVEncCommonRateControlMode, number(mode.0 as u32));
            if !control(eAVEncCommonRateControlMode_PeakConstrainedVBR) {
                control(eAVEncCommonRateControlMode_CBR);
            }
            if let Mode::Capped(finest) = mode {
                set(&CODECAPI_AVEncVideoMinQP, number(finest));
            }
            set(&CODECAPI_AVEncCommonMeanBitRate, number(bitrate));
            set(&CODECAPI_AVEncCommonMaxBitRate, number(bitrate / 2 * 3));
            set(&CODECAPI_AVEncMPVDefaultBPictureCount, number(0));
            set(&CODECAPI_AVEncMPVGOPSize, number(fps));
            // Higher values take twice as long and look the same. This leaves room for 4K and for games.
            set(&CODECAPI_AVEncCommonQualityVsSpeed, number(if hardware { 33 } else { 20 }));
            if !hardware {
                set(&CODECAPI_AVLowLatencyMode, yes()); // no waiting for later pictures
            }

            let out = video_type(&MFVideoFormat_H264, w, h, fps)?;
            out.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            t.SetOutputType(0, &out, 0)?;
            t.SetInputType(0, &video_type(&MFVideoFormat_NV12, w, h, fps)?, 0)?;
            t.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            t.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            let format = VideoFormat { width: w, height: h, fps, sps: vec![], pps: vec![] };
            Ok(VideoEncoder { transform: t, settings, events, _manager: manager, w, h, fps, wanted: 0, drained: false, format, name })
        }
    }

    pub fn hardware(&self) -> bool {
        self.events.is_some()
    }

    /// Takes one picture. Returns false when the encoder is too busy and the picture was left out.
    pub fn encode(&mut self, gpu: &Gpu, picture: &VideoPicture, number_: i64, key: bool, out: &mut Vec<Encoded>) -> Result<bool> {
        unsafe {
            if self.events.is_some() {
                let limit = Instant::now() + Duration::from_millis(1000 / self.fps as u64);
                self.collect(out)?;
                while self.wanted == 0 {
                    if Instant::now() > limit {
                        return Ok(false);
                    }
                    std::thread::sleep(Duration::from_micros(500));
                    self.collect(out)?;
                }
                self.wanted -= 1;
            }
            if key && let Some(s) = &self.settings {
                let _ = s.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &number(1));
            }
            let sample = MFCreateSample()?;
            if self.events.is_some() {
                let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &picture.texture, 0, false)?;
                buffer.SetCurrentLength(self.w * self.h * 3 / 2)?;
                sample.AddBuffer(&buffer)?;
            } else {
                sample.AddBuffer(&self.copy(gpu, picture)?)?;
            }
            sample.SetSampleTime(number_ * 10_000_000 / self.fps as i64)?;
            sample.SetSampleDuration(10_000_000 / self.fps as i64)?;
            self.transform.ProcessInput(0, &sample, 0)?;
            if self.events.is_none() {
                while self.output(out)? {}
            }
            Ok(true)
        }
    }

    /// The encoder of Windows works in normal memory.
    fn copy(&self, gpu: &Gpu, picture: &VideoPicture) -> Result<IMFMediaBuffer> {
        let (w, h) = (self.w as usize, self.h as usize);
        let (bytes, pitch) = gpu.read(&picture.texture)?;
        unsafe {
            let buffer = MFCreateMemoryBuffer((w * h * 3 / 2) as u32)?;
            let mut to = std::ptr::null_mut();
            buffer.Lock(&mut to, None, None)?;
            for y in 0..h * 3 / 2 {
                std::ptr::copy_nonoverlapping(bytes[y * pitch..][..w].as_ptr(), to.add(y * w), w);
            }
            buffer.Unlock()?;
            buffer.SetCurrentLength((w * h * 3 / 2) as u32)?;
            Ok(buffer)
        }
    }

    /// Fetches what the hardware has finished.
    #[allow(non_upper_case_globals)] // the names of Windows
    pub fn collect(&mut self, out: &mut Vec<Encoded>) -> Result<()> {
        let Some(events) = self.events.clone() else { return Ok(()) };
        loop {
            let event = match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(e) => e,
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                Err(e) => return Err(e),
            };
            match MF_EVENT_TYPE(unsafe { event.GetType()? } as i32) {
                METransformNeedInput => self.wanted += 1,
                METransformHaveOutput => {
                    self.output(out)?;
                }
                METransformDrainComplete => self.drained = true,
                MEError => return Err(unsafe { event.GetStatus() }.err().unwrap_or_else(|| failed("The video encoder stopped."))),
                _ => {}
            }
        }
    }

    fn output(&mut self, out: &mut Vec<Encoded>) -> Result<bool> {
        let Some(sample) = process_output(&self.transform, self.w * self.h)? else { return Ok(false) };
        unsafe {
            let time = sample.GetSampleTime()?;
            let number = (time * self.fps as i64 + 5_000_000) / 10_000_000;
            let bytes = sample_bytes(&sample)?;
            let mut data = Vec::with_capacity(bytes.len() + 16);
            let mut key = false;
            for u in units(&bytes) {
                match u[0] & 31 {
                    7 => self.format.sps = u.to_vec(),
                    8 => self.format.pps = u.to_vec(),
                    9 | 12 => {} // separators and filling
                    kind => {
                        key |= kind == 5;
                        data.extend_from_slice(&(u.len() as u32).to_be_bytes());
                        data.extend_from_slice(u);
                    }
                }
            }
            if !data.is_empty() {
                out.push(Encoded { number, key, data });
            }
            Ok(true)
        }
    }

    /// Waits for the pictures that are still being worked on.
    pub fn finish(&mut self, out: &mut Vec<Encoded>) -> Result<()> {
        unsafe {
            self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)?;
            self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)?;
        }
        if self.events.is_none() {
            while self.output(out)? {}
            return Ok(());
        }
        let limit = Instant::now() + Duration::from_secs(2);
        while !self.drained && Instant::now() < limit {
            self.collect(out)?;
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    }
}

impl Drop for VideoEncoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
            if self.events.is_some()
                && let Ok(s) = self.transform.cast::<IMFShutdown>()
            {
                let _ = s.Shutdown();
            }
        }
    }
}

fn number(v: u32) -> VARIANT {
    let mut x = VARIANT::default();
    unsafe {
        let inner = &mut *x.Anonymous.Anonymous;
        inner.vt = VT_UI4;
        inner.Anonymous.ulVal = v;
    }
    x
}

fn yes() -> VARIANT {
    let mut x = VARIANT::default();
    unsafe {
        let inner = &mut *x.Anonymous.Anonymous;
        inner.vt = VT_BOOL;
        inner.Anonymous.boolVal = windows::Win32::Foundation::VARIANT_TRUE;
    }
    x
}

fn hardware_encoders() -> Vec<IMFActivate> {
    let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
    let (mut list, mut count) = (std::ptr::null_mut(), 0);
    let mut found = Vec::new();
    unsafe {
        let flags = MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
        if MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, flags, None, Some(&output), &mut list, &mut count).is_ok() && !list.is_null() {
            for i in 0..count as usize {
                found.extend((*list.add(i)).take());
            }
            CoTaskMemFree(Some(list.cast()));
        }
    }
    found
}

fn friendly_name(a: &IMFActivate) -> String {
    let mut text = [0u16; 120];
    let mut n = 0;
    match unsafe { a.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut text, Some(&mut n)) } {
        Ok(()) => String::from_utf16_lossy(&text[..n as usize]).replace(" Encoder MFT", ""),
        Err(_) => "Graphics card".into(),
    }
}

/// Asks an encoder for its next result. None: it needs more input first.
fn process_output(t: &IMFTransform, room: u32) -> Result<Option<IMFSample>> {
    unsafe {
        let info = t.GetOutputStreamInfo(0)?;
        let brings_own = info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32 != 0;
        let sample = if brings_own {
            None
        } else {
            let s = MFCreateSample()?;
            s.AddBuffer(&MFCreateMemoryBuffer(info.cbSize.max(room))?)?;
            Some(s)
        };
        let mut buffers = [MFT_OUTPUT_DATA_BUFFER { dwStreamID: 0, pSample: ManuallyDrop::new(sample), dwStatus: 0, pEvents: ManuallyDrop::new(None) }];
        let mut status = 0;
        let result = t.ProcessOutput(0, &mut buffers, &mut status);
        let [b] = buffers;
        let sample = ManuallyDrop::into_inner(b.pSample);
        drop(ManuallyDrop::into_inner(b.pEvents));
        match result {
            Ok(()) => Ok(sample),
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(None),
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                t.SetOutputType(0, &t.GetOutputAvailableType(0, 0)?, 0)?;
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }
}

fn sample_bytes(sample: &IMFSample) -> Result<Vec<u8>> {
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let (mut data, mut n) = (std::ptr::null_mut(), 0);
        buffer.Lock(&mut data, None, Some(&mut n))?;
        let bytes = std::slice::from_raw_parts(data, n as usize).to_vec();
        buffer.Unlock()?;
        Ok(bytes)
    }
}

/// AAC, 48 kHz stereo, 192 kbit/s.
pub struct SoundEncoder {
    transform: IMFTransform,
    count: i64,
}

unsafe impl Send for SoundEncoder {}

/// Describes the sound to players: AAC-LC, 48 kHz, stereo.
pub const SOUND_CONFIG: [u8; 2] = [0x11, 0x90];
/// How many samples the first packet lies before the real sound. Measured: the encoder of Windows hides its delay.
pub const SOUND_DELAY: i64 = 0;

impl SoundEncoder {
    pub fn new() -> Result<Self> {
        unsafe {
            let t: IMFTransform = CoCreateInstance(&SOFTWARE_AAC, None, CLSCTX_INPROC_SERVER)?;
            let make = |format: &GUID, bytes: u32| -> Result<IMFMediaType> {
                let m = MFCreateMediaType()?;
                m.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                m.SetGUID(&MF_MT_SUBTYPE, format)?;
                m.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                m.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000)?;
                m.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
                m.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bytes)?;
                Ok(m)
            };
            let input = make(&MFAudioFormat_PCM, 192_000)?;
            input.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
            t.SetInputType(0, &input, 0)?;
            t.SetOutputType(0, &make(&MFAudioFormat_AAC, 24_000)?, 0)?;
            t.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            t.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(SoundEncoder { transform: t, count: 0 })
        }
    }

    /// Takes `AUDIO_FRAME` stereo samples and returns finished packets, one for each earlier call.
    pub fn encode(&mut self, stereo: &[i16]) -> Result<Vec<Vec<u8>>> {
        unsafe {
            let bytes = size_of_val(stereo);
            let buffer = MFCreateMemoryBuffer(bytes as u32)?;
            let mut to = std::ptr::null_mut();
            buffer.Lock(&mut to, None, None)?;
            std::ptr::copy_nonoverlapping(stereo.as_ptr().cast(), to, bytes);
            buffer.Unlock()?;
            buffer.SetCurrentLength(bytes as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(self.count * 10_000_000 / 48_000)?;
            sample.SetSampleDuration(stereo.len() as i64 / 2 * 10_000_000 / 48_000)?;
            self.count += stereo.len() as i64 / 2;
            self.transform.ProcessInput(0, &sample, 0)?;
            let mut out = Vec::new();
            while let Some(s) = process_output(&self.transform, 8192)? {
                out.push(sample_bytes(&s)?);
            }
            Ok(out)
        }
    }
}
