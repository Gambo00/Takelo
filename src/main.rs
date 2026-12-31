#![cfg_attr(not(test), windows_subsystem = "windows")]
//! Takelo: a small screen recorder with scenes, sound mixer and instant clips.

mod app;
mod audio;
mod capture;
mod encode;
mod engine;
mod gpu;
mod mp4;
#[cfg(test)]
mod real;
mod replay;
mod scene;
mod system;
mod ui;

use scene::{Item, Project, Source};
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
use windows::core::{HSTRING, w};

fn main() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let _only = CreateMutexW(None, false, w!("Local\\Takelo.Running"));
        if GetLastError() == ERROR_ALREADY_EXISTS && !system::has_own_folder() && app::show_running() {
            return;
        }
        if let Err(e) = start() {
            MessageBoxW(None, &HSTRING::from(format!("Takelo cannot start.\n\n{}", e.message())), w!("Takelo"), MB_OK | MB_ICONERROR);
        }
    }
}

fn start() -> windows::core::Result<()> {
    encode::start().map_err(|_| windows::core::Error::new(windows::Win32::Foundation::E_FAIL, "Windows has no video support here. Install the Media Feature Pack in Settings > Apps > Optional features."))?;
    let gpu = gpu::Gpu::new()?;
    let project = Project::load(&system::settings_file()).unwrap_or_else(|| first_project(&gpu));
    let (engine, threads) = engine::Engine::start(gpu, project);
    app::run(engine, threads)
}

/// On the very first start the main monitor is already there, so recording works right away.
fn first_project(gpu: &gpu::Gpu) -> Project {
    let mut p = Project::default();
    if let Some(m) = gpu::monitors(gpu).first() {
        let (id, area) = (p.new_id(), p.canvas());
        let name = m.label.split(" (").next().unwrap_or("Monitor").to_string();
        p.scene_mut().items.push(Item { id, name, source: Source::Display { device: m.device.clone() }, area, visible: true, place: true });
    }
    p
}
