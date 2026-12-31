//! Small services of Windows: folders, windows of other programs, pictures, memory use.

use std::path::{Path, PathBuf};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::System::Com::*;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::ProcessStatus::*;
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, HSTRING, PWSTR, Result, w};

fn known_folder(id: &windows::core::GUID) -> Option<PathBuf> {
    unsafe {
        // The folder may not exist yet. Without this flag Windows would answer with nothing then.
        let p = SHGetKnownFolderPath(id, KF_FLAG_DONT_VERIFY, None).ok()?;
        let text = p.to_string().ok();
        CoTaskMemFree(Some(p.0.cast()));
        text.map(PathBuf::from)
    }
}

/// `--data <folder>`: keep settings and recordings there, for tests and for use from a USB stick.
fn own_folder() -> Option<PathBuf> {
    let mut args = std::env::args_os();
    args.find(|a| a == "--data")?;
    args.next().map(PathBuf::from)
}

pub fn has_own_folder() -> bool {
    own_folder().is_some()
}

pub fn videos() -> PathBuf {
    if let Some(f) = own_folder() {
        return f;
    }
    known_folder(&FOLDERID_Videos).unwrap_or_else(std::env::temp_dir)
}

pub fn settings_file() -> PathBuf {
    if let Some(f) = own_folder() {
        return f.join("settings.txt");
    }
    known_folder(&FOLDERID_RoamingAppData).unwrap_or_else(std::env::temp_dir).join("Takelo").join("settings.txt")
}

/// Time since the PC started, in units of 100 nanoseconds. Sound packets use the same clock.
pub fn clock() -> i64 {
    static FREQUENCY: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    let f = *FREQUENCY.get_or_init(|| {
        let mut f = 0;
        unsafe { QueryPerformanceFrequency(&mut f).unwrap() };
        f
    });
    let mut t = 0;
    unsafe { QueryPerformanceCounter(&mut t).unwrap() };
    (t as i128 * 10_000_000 / f as i128) as i64
}

/// Memory that belongs to this program alone, in bytes. The same number as in the Task Manager details.
pub fn memory() -> u64 {
    let mut m = PROCESS_MEMORY_COUNTERS_EX2 { cb: size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32, ..Default::default() };
    unsafe {
        if GetProcessMemoryInfo(GetCurrentProcess(), (&raw mut m).cast(), m.cb).is_ok() {
            return m.PrivateWorkingSetSize as u64;
        }
        let mut m = PROCESS_MEMORY_COUNTERS::default();
        let _ = GetProcessMemoryInfo(GetCurrentProcess(), &mut m, size_of::<PROCESS_MEMORY_COUNTERS>() as u32);
        m.WorkingSetSize as u64
    }
}

/// Work done so far, in processor cycles. The usual processor time misses threads that wake up only
/// for a moment, so it would look too good here.
pub fn cycles() -> u64 {
    let mut n = 0;
    unsafe {
        let _ = windows::Win32::System::WindowsProgramming::QueryProcessCycleTime(GetCurrentProcess(), &mut n);
    }
    n
}

/// Cycles that one processor core offers per second.
pub fn cycles_per_second() -> f64 {
    static RATE: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    *RATE.get_or_init(|| unsafe {
        let (t, c) = (clock(), core::arch::x86_64::_rdtsc());
        std::thread::sleep(std::time::Duration::from_millis(20));
        (core::arch::x86_64::_rdtsc() - c) as f64 / ((clock() - t) as f64 / 1e7)
    })
}

pub fn free_space(folder: &Path) -> Option<u64> {
    let mut at = folder;
    while !at.exists() {
        at = at.parent()?;
    }
    let mut free = 0;
    unsafe { GetDiskFreeSpaceExW(&HSTRING::from(at), Some(&mut free), None, None).ok()? };
    Some(free)
}

pub fn windows_is_dark() -> bool {
    let (mut value, mut size) = (1u32, 4u32);
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut value).cast()),
            Some(&mut size),
        )
    };
    r.is_ok() && value == 0
}

/// Respects "Show animations in Windows".
pub fn animations() -> bool {
    let mut on = BOOL(1);
    unsafe {
        let _ = SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, Some((&raw mut on).cast()), Default::default());
    }
    on.as_bool()
}

#[derive(Clone, Debug)]
pub struct WindowInfo {
    pub handle: isize,
    pub exe: String,
    pub class: String,
    pub title: String,
}

/// All program windows that a user would recognise.
pub fn windows() -> Vec<WindowInfo> {
    unsafe extern "system" fn each(h: HWND, list: LPARAM) -> BOOL {
        unsafe {
            let list = &mut *(list.0 as *mut Vec<WindowInfo>);
            let mut cloaked = 0u32;
            let _ = DwmGetWindowAttribute(h, DWMWA_CLOAKED, (&raw mut cloaked).cast(), 4);
            let tool = GetWindowLongW(h, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0;
            let mut process = 0;
            GetWindowThreadProcessId(h, Some(&mut process));
            if !IsWindowVisible(h).as_bool() || cloaked != 0 || tool || process == GetCurrentProcessId() {
                return true.into();
            }
            let mut text = [0u16; 300];
            let n = GetWindowTextW(h, &mut text) as usize;
            if n > 0 {
                let title = String::from_utf16_lossy(&text[..n]);
                let n = GetClassNameW(h, &mut text) as usize;
                let class = String::from_utf16_lossy(&text[..n]);
                if class != "Progman" {
                    list.push(WindowInfo { handle: h.0 as isize, exe: program_name(process), class, title });
                }
            }
            true.into()
        }
    }
    let mut list = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM((&raw mut list) as isize));
    }
    list
}

fn program_name(process: u32) -> String {
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process) else { return String::new() };
        let (mut text, mut n) = ([0u16; 1024], 1024u32);
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(text.as_mut_ptr()), &mut n).is_ok();
        let _ = CloseHandle(h);
        let path = String::from_utf16_lossy(&text[..if ok { n as usize } else { 0 }]);
        path.rsplit('\\').next().unwrap_or("").to_string()
    }
}

/// Finds a window again after a restart: titles change, programs and window classes do not.
pub fn find_window(exe: &str, class: &str, title: &str) -> Option<HWND> {
    let all: Vec<_> = windows().into_iter().filter(|w| w.exe.eq_ignore_ascii_case(exe)).collect();
    let best = all.iter().find(|w| w.title == title && w.class == class).or_else(|| all.iter().find(|w| w.class == class));
    best.map(|w| HWND(w.handle as *mut _))
}

fn imaging() -> Result<IWICImagingFactory> {
    unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
}

/// Loads a picture as BGRA with transparency already applied. Larger ones are made smaller.
pub fn read_picture(path: &str, max: u32) -> Result<(u32, u32, Vec<u8>)> {
    unsafe {
        let f = imaging()?;
        let decoder = f.CreateDecoderFromFilename(&HSTRING::from(path), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)?;
        let frame = decoder.GetFrame(0)?;
        let (mut w, mut h) = (0, 0);
        frame.GetSize(&mut w, &mut h)?;
        let k = (max as f64 / w.max(h) as f64).min(1.0);
        let (sw, sh) = (((w as f64 * k) as u32).max(1), ((h as f64 * k) as u32).max(1));
        let scaler = f.CreateBitmapScaler()?;
        scaler.Initialize(&frame, sw, sh, WICBitmapInterpolationModeFant)?;
        let c = f.CreateFormatConverter()?;
        c.Initialize(&scaler, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)?;
        let mut pixels = vec![0; (sw * sh * 4) as usize];
        c.CopyPixels(std::ptr::null(), sw * 4, &mut pixels)?;
        Ok((sw, sh, pixels))
    }
}

/// Writes BGRA pixels as a PNG file.
#[cfg(test)]
pub fn write_png(path: &Path, w: u32, h: u32, pitch: usize, pixels: &[u8]) -> Result<()> {
    unsafe {
        let f = imaging()?;
        let stream = f.CreateStream()?;
        stream.InitializeFromFilename(&HSTRING::from(path), GENERIC_WRITE.0)?;
        let encoder = f.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let mut frame = None;
        encoder.CreateNewFrame(&mut frame, std::ptr::null_mut())?;
        let frame = frame.unwrap();
        frame.Initialize(None)?;
        frame.SetSize(w, h)?;
        let mut format = GUID_WICPixelFormat32bppBGRA;
        frame.SetPixelFormat(&mut format)?;
        frame.WritePixels(h, pitch as u32, pixels)?;
        frame.Commit()?;
        encoder.Commit()
    }
}

/// Lets the user pick a picture file or a folder.
pub fn pick(owner: HWND, folder: bool) -> Option<String> {
    unsafe {
        let d: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let mut options = d.GetOptions().ok()? | FOS_FORCEFILESYSTEM;
        if folder {
            options |= FOS_PICKFOLDERS;
        } else {
            let filter = COMDLG_FILTERSPEC { pszName: w!("Pictures"), pszSpec: w!("*.png;*.jpg;*.jpeg;*.bmp;*.gif;*.tif;*.tiff;*.webp;*.ico") };
            d.SetFileTypes(&[filter]).ok()?;
        }
        d.SetOptions(options).ok()?;
        d.Show(Some(owner)).ok()?;
        let p = d.GetResult().ok()?.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let text = p.to_string().ok();
        CoTaskMemFree(Some(p.0.cast()));
        text
    }
}

/// Opens a folder in the Explorer, with the file selected when there is one.
pub fn show_in_explorer(path: &Path) {
    unsafe {
        if path.is_file() {
            let args = HSTRING::from(format!("/select,\"{}\"", path.display()));
            ShellExecuteW(None, w!("open"), w!("explorer.exe"), &args, None, SW_SHOWNORMAL);
        } else {
            let _ = std::fs::create_dir_all(path);
            ShellExecuteW(None, w!("open"), &HSTRING::from(path), None, None, SW_SHOWNORMAL);
        }
    }
}

/// "Ctrl + F9" and the like.
pub fn key_name(key: u32) -> String {
    if key == 0 {
        return "None".into();
    }
    let mut text = String::new();
    for (bit, name) in [(2, "Ctrl"), (1, "Alt"), (4, "Shift"), (8, "Windows")] {
        if key >> 16 & bit != 0 {
            text += name;
            text += " + ";
        }
    }
    let code = key & 0xFFFF;
    let extended = matches!(code, 0x21..=0x28 | 0x2D | 0x2E);
    let scan = unsafe { MapVirtualKeyW(code, MAPVK_VK_TO_VSC) } << 16 | (extended as u32) << 24;
    let mut name = [0u16; 40];
    let n = unsafe { GetKeyNameTextW(scan as i32, &mut name) } as usize;
    match code {
        0x70..=0x87 => text += &format!("F{}", code - 0x6F),
        _ if n > 0 => text += &String::from_utf16_lossy(&name[..n]),
        _ => text += &format!("Key {code}"),
    }
    text
}

/// "2026-12-31 18-04-22", good for file names.
pub fn time_stamp() -> String {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!("{:04}-{:02}-{:02} {:02}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

/// A path that does not exist yet.
pub fn free_name(folder: &Path, name: &str) -> PathBuf {
    let first = folder.join(format!("{name}.mp4"));
    if !first.exists() {
        return first;
    }
    (2..).map(|i| folder.join(format!("{name} ({i}).mp4"))).find(|p| !p.exists()).unwrap()
}
