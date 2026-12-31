//! The graphics card: one device for everything, and the compositor that builds the picture.

use crate::scene::Rect;
use std::sync::{Mutex, MutexGuard};
use windows::Win32::Foundation::{HMODULE, RECT};
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::{Interface, PCSTR, Result, s};

pub struct Gpu {
    pub device: ID3D11Device,
    pub ctx: ID3D11DeviceContext,
    pub adapter: IDXGIAdapter1,
    /// No real graphics card, for example in a virtual machine.
    pub software: bool,
    pub d2d_device: ID2D1Device,
    pub write: IDWriteFactory,
    lock: Mutex<()>,
}

// All drawing goes through `lock`, and the device itself is protected as well.
unsafe impl Send for Gpu {}
unsafe impl Sync for Gpu {}

/// Turns the "gives back a value" style of COM into a normal result.
pub fn made<T>(f: impl FnOnce(*mut Option<T>) -> Result<()>) -> Result<T> {
    let mut v = None;
    f(&mut v)?;
    v.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_POINTER))
}

impl Gpu {
    pub fn new() -> Result<Gpu> {
        Self::open(true)
    }

    /// Without `real` everything runs on the processor, as on a PC without a usable graphics card.
    pub fn open(real: bool) -> Result<Gpu> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
            // The first card is the one that shows the main monitor.
            let first = factory.EnumAdapters1(0)?;
            let basic = |a: &IDXGIAdapter1| a.GetDesc1().is_ok_and(|d| d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0);
            let mut result = if !real || basic(&first) { None } else { Self::create(Some(&first)).ok() };
            let software = result.is_none();
            if software {
                result = Some(Self::create(None)?);
            }
            let (device, ctx) = result.unwrap();
            device.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true).as_bool();
            let dxgi: IDXGIDevice1 = device.cast()?;
            dxgi.SetMaximumFrameLatency(1)?;
            let adapter: IDXGIAdapter1 = dxgi.GetAdapter()?.cast()?;
            let d2d: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_MULTI_THREADED, None)?;
            let d2d_device = d2d.CreateDevice(&dxgi)?;
            // Direct2D likes to keep a lot of memory for later. It does not need it.
            d2d_device.SetMaximumTextureMemory(24 << 20);
            let write = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            Ok(Gpu { device, ctx, adapter, software, d2d_device, write, lock: Mutex::new(()) })
        }
    }

    unsafe fn create(adapter: Option<&IDXGIAdapter1>) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
        let (mut device, mut ctx) = (None, None);
        let kind = if adapter.is_some() { D3D_DRIVER_TYPE_UNKNOWN } else { D3D_DRIVER_TYPE_WARP };
        let adapter: Option<IDXGIAdapter> = adapter.map(|a| a.cast()).transpose()?;
        let flags = [D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_CREATE_DEVICE_BGRA_SUPPORT];
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_1];
        for (i, f) in flags.into_iter().enumerate() {
            let r = unsafe {
                D3D11CreateDevice(adapter.as_ref(), kind, HMODULE::default(), f, Some(&levels), D3D11_SDK_VERSION, Some(&mut device), None, Some(&mut ctx))
            };
            match r {
                Ok(()) => break,
                Err(e) if i == 1 => return Err(e),
                Err(_) => {}
            }
        }
        Ok((device.unwrap(), ctx.unwrap()))
    }

    /// Whoever draws holds this. The parts of the program share one device, so they take turns.
    pub fn lock(&self) -> MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn texture(&self, w: u32, h: u32, format: DXGI_FORMAT, bind: D3D11_BIND_FLAG, pixels: Option<(&[u8], u32)>) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind.0 as u32,
            ..Default::default()
        };
        let data = pixels.map(|(p, pitch)| {
            assert!(p.len() >= pitch as usize * h as usize);
            D3D11_SUBRESOURCE_DATA { pSysMem: p.as_ptr().cast(), SysMemPitch: pitch, SysMemSlicePitch: 0 }
        });
        made(|v| unsafe { self.device.CreateTexture2D(&desc, data.as_ref().map(|d| d as *const _), Some(v)) })
    }

    /// A picture that can be used as a source for drawing.
    pub fn image(&self, w: u32, h: u32, pixels: Option<(&[u8], u32)>) -> Result<Image> {
        let bind = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
        let texture = self.texture(w, h, DXGI_FORMAT_B8G8R8A8_UNORM, bind, pixels)?;
        let view = made(|v| unsafe { self.device.CreateShaderResourceView(&texture, None, Some(v)) })?;
        Ok(Image { texture, view, w, h })
    }

    /// Copies a texture into normal memory. Returns the bytes and their line length.
    pub fn read(&self, texture: &ID3D11Texture2D) -> Result<(Vec<u8>, usize)> {
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            let lines = desc.Height as usize * if desc.Format == DXGI_FORMAT_NV12 { 3 } else { 2 } / 2;
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.MiscFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            let staging = made(|v| self.device.CreateTexture2D(&desc, None, Some(v)))?;
            self.ctx.CopyResource(&staging, texture);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
            let pitch = m.RowPitch as usize;
            let bytes = std::slice::from_raw_parts(m.pData as *const u8, pitch * lines).to_vec();
            self.ctx.Unmap(&staging, 0);
            Ok((bytes, pitch))
        }
    }
}

#[derive(Clone)]
pub struct Image {
    pub texture: ID3D11Texture2D,
    pub view: ID3D11ShaderResourceView,
    pub w: u32,
    pub h: u32,
}

/// A monitor as the graphics card sees it.
#[derive(Clone)]
pub struct Monitor {
    pub device: String,
    pub label: String,
    pub area: RECT,
    /// Quarter turns clockwise.
    pub turns: u32,
    pub output: IDXGIOutput1,
}

pub fn monitors(gpu: &Gpu) -> Vec<Monitor> {
    let mut found: Vec<Monitor> = Vec::new();
    unsafe {
        // Our own graphics card first, then others: laptops often have two.
        let mut adapters = vec![gpu.adapter.clone()];
        if let Ok(f) = gpu.adapter.GetParent::<IDXGIFactory1>() {
            adapters.extend((0..).map_while(|i| f.EnumAdapters1(i).ok()));
        }
        for o in adapters.iter().flat_map(|a| (0..).map_while(|i| a.EnumOutputs(i).ok())) {
            let (Ok(d), Ok(output)) = (o.GetDesc(), o.cast::<IDXGIOutput1>()) else { continue };
            let a = d.DesktopCoordinates;
            let device = String::from_utf16_lossy(&d.DeviceName).trim_end_matches('\0').to_string();
            if found.iter().any(|m| m.device == device) {
                continue;
            }
            let main = if a.left == 0 && a.top == 0 { ", main" } else { "" };
            let label = format!("Monitor {} ({} x {}{main})", device.trim_start_matches("\\\\.\\DISPLAY"), a.right - a.left, a.bottom - a.top);
            let turns = (d.Rotation.0 - 1).max(0) as u32;
            found.push(Monitor { device, label, area: a, turns, output });
        }
    }
    found.sort_by_key(|m| (m.area.left != 0 || m.area.top != 0, m.device.clone()));
    found
}

const SHADER: &str = r"
cbuffer C : register(b0) { float4 rect; float4 uv; float4 extra; };
struct V { float4 p : SV_Position; float2 t : TEXCOORD0; };
Texture2D picture : register(t0);
SamplerState smooth : register(s0);

V corner(uint i : SV_VertexID) {
    float2 c = float2(i & 1, i >> 1);
    V o;
    o.p = float4(rect.x + c.x * rect.z, rect.y - c.y * rect.w, 0, 1);
    float2 t = c;
    if (extra.y == 1) t = float2(c.y, 1 - c.x);
    if (extra.y == 2) t = 1 - c;
    if (extra.y == 3) t = float2(1 - c.y, c.x);
    o.t = uv.xy + t * uv.zw;
    return o;
}

float4 paint(V i) : SV_Target {
    float4 c = picture.Sample(smooth, i.t);
    c.a = max(c.a, extra.x);
    return c;
}

// BT.709 with video levels, what every player expects for HD.
float brightness(V i) : SV_Target {
    float3 c = picture.Sample(smooth, i.t).rgb;
    return (16 + 219 * dot(c, float3(0.2126, 0.7152, 0.0722))) / 255;
}

float2 colour(V i) : SV_Target {
    // Colour samples sit on the left pixel of each pair, so look half a pixel to both sides of it.
    float3 c = (picture.Sample(smooth, i.t).rgb + picture.Sample(smooth, i.t - float2(extra.z, 0)).rgb) / 2;
    return (128 + 224 * float2(dot(c, float3(-0.114572, -0.385428, 0.5)), dot(c, float3(0.5, -0.454153, -0.045847)))) / 255;
}
";

fn compile(entry: PCSTR, target: PCSTR) -> Result<Vec<u8>> {
    unsafe {
        let (mut code, mut errors) = (None, None);
        let r = D3DCompile(SHADER.as_ptr().cast(), SHADER.len(), None, None, None, entry, target, 0, 0, &mut code, Some(&mut errors));
        if let (Err(e), Some(text)) = (&r, errors) {
            let text = std::slice::from_raw_parts(text.GetBufferPointer() as *const u8, text.GetBufferSize());
            return Err(windows::core::Error::new(e.code(), String::from_utf8_lossy(text)));
        }
        r?;
        let code = code.unwrap();
        Ok(std::slice::from_raw_parts(code.GetBufferPointer() as *const u8, code.GetBufferSize()).to_vec())
    }
}

/// A video picture in the format that encoders want (NV12: brightness, then colour at half size).
pub struct VideoPicture {
    pub texture: ID3D11Texture2D,
    y: ID3D11RenderTargetView,
    uv: ID3D11RenderTargetView,
}

/// Draws all sources onto the canvas.
pub struct Compositor {
    corner: ID3D11VertexShader,
    paint: ID3D11PixelShader,
    brightness: ID3D11PixelShader,
    colour: ID3D11PixelShader,
    constants: ID3D11Buffer,
    sampler: ID3D11SamplerState,
    blend: ID3D11BlendState,
    pub canvas: Image,
    target: ID3D11RenderTargetView,
}

impl Compositor {
    pub fn new(gpu: &Gpu, w: u32, h: u32) -> Result<Self> {
        unsafe {
            let d = &gpu.device;
            let pixel = |entry| -> Result<ID3D11PixelShader> {
                let code = compile(entry, s!("ps_4_0"))?;
                made(|v| d.CreatePixelShader(&code, None, Some(v)))
            };
            let code = compile(s!("corner"), s!("vs_4_0"))?;
            let corner = made(|v| d.CreateVertexShader(&code, None, Some(v)))?;
            let desc = D3D11_BUFFER_DESC { ByteWidth: 48, Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32, ..Default::default() };
            let constants = made(|v| d.CreateBuffer(&desc, None, Some(v)))?;
            let clamp = D3D11_TEXTURE_ADDRESS_CLAMP;
            let desc = D3D11_SAMPLER_DESC { Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR, AddressU: clamp, AddressV: clamp, AddressW: clamp, MaxLOD: f32::MAX, ..Default::default() };
            let sampler = made(|v| d.CreateSamplerState(&desc, Some(v)))?;
            let mut desc = D3D11_BLEND_DESC::default();
            desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_ONE,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: 15,
            };
            let blend = made(|v| d.CreateBlendState(&desc, Some(v)))?;
            let canvas = gpu.image(w, h, None)?;
            let target = made(|v| d.CreateRenderTargetView(&canvas.texture, None, Some(v)))?;
            Ok(Compositor { corner, paint: pixel(s!("paint"))?, brightness: pixel(s!("brightness"))?, colour: pixel(s!("colour"))?, constants, sampler, blend, canvas, target })
        }
    }

    fn quad(&self, gpu: &Gpu, view: &ID3D11ShaderResourceView, place: [f32; 4], uv: [f32; 4], extra: [f32; 4]) {
        unsafe {
            let data = [place, uv, extra];
            gpu.ctx.UpdateSubresource(&self.constants, 0, None, data.as_ptr().cast(), 0, 0);
            gpu.ctx.PSSetShaderResources(0, Some(&[Some(view.clone())]));
            gpu.ctx.Draw(4, 0);
        }
    }

    fn prepare(&self, gpu: &Gpu, target: &ID3D11RenderTargetView, w: u32, h: u32) {
        unsafe {
            let c = &gpu.ctx;
            c.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            c.IASetInputLayout(None);
            c.VSSetShader(&self.corner, None);
            c.VSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            c.PSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            c.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            c.RSSetState(None);
            c.OMSetDepthStencilState(None, 0);
            c.PSSetShaderResources(0, Some(&[None])); // the canvas cannot be source and target at once
            c.OMSetRenderTargets(Some(&[Some(target.clone())]), None);
            c.RSSetViewports(Some(&[D3D11_VIEWPORT { TopLeftX: 0.0, TopLeftY: 0.0, Width: w as f32, Height: h as f32, MinDepth: 0.0, MaxDepth: 1.0 }]));
        }
    }

    pub fn begin(&self, gpu: &Gpu) {
        unsafe {
            self.prepare(gpu, &self.target, self.canvas.w, self.canvas.h);
            gpu.ctx.ClearRenderTargetView(&self.target, &[0.0, 0.0, 0.0, 1.0]);
            gpu.ctx.OMSetBlendState(&self.blend, None, u32::MAX);
            gpu.ctx.PSSetShader(&self.paint, None);
        }
    }

    /// Draws a picture. `turns` rotates it clockwise in quarter turns.
    pub fn draw(&self, gpu: &Gpu, image: &Image, area: Rect, opaque: bool, turns: u32) {
        let (w, h) = (self.canvas.w as f32 / 2.0, self.canvas.h as f32 / 2.0);
        let place = [area.x / w - 1.0, 1.0 - area.y / h, area.w / w, area.h / h];
        self.quad(gpu, &image.view, place, [0.0, 0.0, 1.0, 1.0], [opaque as u8 as f32, turns as f32, 0.0, 0.0]);
    }

    pub fn end(&self, gpu: &Gpu) {
        unsafe {
            gpu.ctx.PSSetShaderResources(0, Some(&[None]));
            gpu.ctx.OMSetRenderTargets(Some(&[None]), None);
        }
    }

    pub fn video_picture(&self, gpu: &Gpu) -> Result<VideoPicture> {
        let texture = gpu.texture(self.canvas.w, self.canvas.h, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET, None)?;
        let view = |format| {
            let desc = D3D11_RENDER_TARGET_VIEW_DESC { Format: format, ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D, ..Default::default() };
            made(|v| unsafe { gpu.device.CreateRenderTargetView(&texture, Some(&desc), Some(v)) })
        };
        let (y, uv) = (view(DXGI_FORMAT_R8_UNORM)?, view(DXGI_FORMAT_R8G8_UNORM)?);
        Ok(VideoPicture { texture, y, uv })
    }

    /// Converts the canvas for the encoder.
    pub fn convert(&self, gpu: &Gpu, to: &VideoPicture) {
        let (w, h) = (self.canvas.w, self.canvas.h);
        let full = [-1.0, 1.0, 2.0, 2.0];
        unsafe {
            for (target, shader, k) in [(&to.y, &self.brightness, 1), (&to.uv, &self.colour, 2)] {
                self.prepare(gpu, target, w / k, h / k);
                gpu.ctx.OMSetBlendState(None, None, u32::MAX);
                gpu.ctx.PSSetShader(shader, None);
                self.quad(gpu, &self.canvas.view, full, [0.0, 0.0, 1.0, 1.0], [0.0, 0.0, 1.0 / w as f32, 0.0]);
            }
        }
        self.end(gpu);
    }
}
