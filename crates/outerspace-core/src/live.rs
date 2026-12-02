//! Live frames of the virtual display, for the Peek window. DXGI Desktop Duplication: the GPU hands
//! over each new picture of one output, the copy happens on the GPU, and nothing is done while the
//! display does not change. Agents' screenshots stay on GDI ([`crate::capture`]), which needs no
//! state.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter, IDXGIFactory1, IDXGIOutput,
    IDXGIOutput1, IDXGIOutput5, IDXGIOutputDuplication, IDXGIResource,
};
use windows::core::Interface;

use crate::capture::{CaptureError, Screenshot};
use crate::display::layout::from_wide;
use crate::system::dpi_aware;

/// Frame numbers keep growing across captures, so a viewer's "newer than" survives a new duplication.
static FRAMES: AtomicU64 = AtomicU64::new(0);

/// One output's duplication and its latest picture. Recreate it after an error: Windows ends a
/// duplication when the display's mode changes, or a full-screen app or the secure desktop takes over.
pub struct LiveCapture {
    device_name: String,
    context: ID3D11DeviceContext,
    device: ID3D11Device,
    duplication: IDXGIOutputDuplication,
    staging: Option<ID3D11Texture2D>,
    /// The latest picture, RGBA, row after row.
    rgba: Vec<u8>,
    width: u32,
    height: u32,
    /// Number of the latest picture: 0 until the first one.
    frame: u64,
}

// The COM objects are only ever used by one thread at a time (callers keep the capture behind a lock).
unsafe impl Send for LiveCapture {}

impl LiveCapture {
    /// Duplicates the output shown as `device_name` (`\\.\DISPLAY7`).
    pub fn open(device_name: &str) -> Result<Self, CaptureError> {
        dpi_aware();
        let (adapter, output) = find_output(device_name)?;
        let (mut device, mut context) = (None, None);
        unsafe {
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .map_err(|e| failed("Direct3D device", e))?;
        let (device, context) =
            device.zip(context).ok_or_else(|| CaptureError::new("Direct3D returned no device".into()))?;
        // DuplicateOutput1 is the one meant for per-monitor DPI-aware processes like this one.
        let duplication = match output.cast::<IDXGIOutput5>() {
            Ok(output) => unsafe { output.DuplicateOutput1(&device, 0, &[DXGI_FORMAT_B8G8R8A8_UNORM]) },
            Err(_) => unsafe { output.cast::<IDXGIOutput1>().and_then(|output| output.DuplicateOutput(&device)) },
        }
        .map_err(|e| failed("desktop duplication", e))?;
        Ok(LiveCapture {
            device_name: device_name.to_owned(),
            context,
            device,
            duplication,
            staging: None,
            rgba: Vec::new(),
            width: 0,
            height: 0,
            frame: 0,
        })
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    /// Number of the latest picture; 0 before the first.
    pub fn frame(&self) -> u64 {
        self.frame
    }

    /// Waits up to `timeout` for the display to show something new. Returns whether there is a
    /// newer picture; mouse-only changes don't count (the cursor isn't drawn).
    pub fn next(&mut self, timeout: Duration) -> Result<bool, CaptureError> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        let wait = timeout.as_millis().min(u128::from(u32::MAX)) as u32;
        match unsafe { self.duplication.AcquireNextFrame(wait, &mut info, &mut resource) } {
            Ok(()) => {}
            Err(err) if err.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(false),
            Err(err) => return Err(failed("next frame", err)),
        }
        let copied = match resource {
            Some(resource) if info.LastPresentTime != 0 || self.frame == 0 => self.copy(&resource),
            _ => Ok(false),
        };
        let _ = unsafe { self.duplication.ReleaseFrame() };
        copied
    }

    fn copy(&mut self, resource: &IDXGIResource) -> Result<bool, CaptureError> {
        let texture: ID3D11Texture2D = resource.cast().map_err(|e| failed("frame texture", e))?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            return Err(CaptureError::new(format!("unexpected pixel format {:?}", desc.Format)));
        }
        if self.width != desc.Width || self.height != desc.Height || self.staging.is_none() {
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: desc.Width,
                Height: desc.Height,
                MipLevels: 1,
                ArraySize: 1,
                Format: desc.Format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging = None;
            unsafe { self.device.CreateTexture2D(&staging_desc, None, Some(&mut staging)) }
                .map_err(|e| failed("staging texture", e))?;
            self.staging = staging;
            self.width = desc.Width;
            self.height = desc.Height;
        }
        let staging = self.staging.as_ref().ok_or_else(|| CaptureError::new("no staging texture".into()))?;
        unsafe { self.context.CopyResource(staging, &texture) };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { self.context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
            .map_err(|e| failed("reading the frame", e))?;
        let (width, height, pitch) = (self.width as usize, self.height as usize, mapped.RowPitch as usize);
        self.rgba.resize(width * height * 4, 0);
        // SAFETY: Map gives `height` rows of `RowPitch` bytes, each starting with `width` BGRA pixels.
        let source = unsafe { std::slice::from_raw_parts(mapped.pData as *const u8, pitch * height) };
        for (row, out) in source.chunks(pitch).zip(self.rgba.chunks_exact_mut(width * 4)) {
            for (bgra, rgba) in row[..width * 4].as_chunks::<4>().0.iter().zip(out.as_chunks_mut::<4>().0) {
                *rgba = [bgra[2], bgra[1], bgra[0], 255];
            }
        }
        unsafe { self.context.Unmap(staging, 0) };
        self.frame = FRAMES.fetch_add(1, Ordering::Relaxed) + 1;
        Ok(true)
    }

    /// The latest picture as a JPEG no wider than about `max_width` (halved, thirded… as needed —
    /// the view scales the rest), or `None` before the first one.
    pub fn jpeg(&self, max_width: u32, quality: u8) -> Result<Option<Screenshot>, CaptureError> {
        if self.frame == 0 {
            return Ok(None);
        }
        let factor = (self.width / max_width.max(1)).clamp(1, 4);
        let (width, height, pixels) = if factor == 1 {
            (self.width, self.height, std::borrow::Cow::Borrowed(&self.rgba))
        } else {
            let (w, h, p) = shrink(&self.rgba, self.width, self.height, factor);
            (w, h, std::borrow::Cow::Owned(p))
        };
        let mut bytes = Vec::with_capacity(pixels.len() / 8);
        let mut encoder = Encoder::new(&mut bytes, quality);
        // No chroma subsampling: colored text stays sharp.
        encoder.set_sampling_factor(SamplingFactor::R_4_4_4);
        encoder
            .encode(&pixels, width as u16, height as u16, ColorType::Rgba)
            .map_err(|e| CaptureError::new(format!("JPEG encoding failed: {e}")))?;
        Ok(Some(Screenshot { bytes, mime: "image/jpeg", width, height }))
    }
}

/// Averages `factor`×`factor` blocks of pixels into one.
fn shrink(rgba: &[u8], width: u32, height: u32, factor: u32) -> (u32, u32, Vec<u8>) {
    let (w, h, f) = (width / factor, height / factor, factor as usize);
    let area = (f * f) as u32;
    let mut out = vec![0u8; w as usize * h as usize * 4];
    for (y, out_row) in out.chunks_exact_mut(w as usize * 4).enumerate() {
        for (x, pixel) in out_row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let mut sum = [0u32; 3];
            for dy in 0..f {
                let start = ((y * f + dy) * width as usize + x * f) * 4;
                for source in rgba[start..start + f * 4].as_chunks::<4>().0 {
                    for c in 0..3 {
                        sum[c] += u32::from(source[c]);
                    }
                }
            }
            *pixel = [(sum[0] / area) as u8, (sum[1] / area) as u8, (sum[2] / area) as u8, 255];
        }
    }
    (w, h, out)
}

fn find_output(device_name: &str) -> Result<(IDXGIAdapter, IDXGIOutput), CaptureError> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.map_err(|e| failed("DXGI", e))?;
    for a in 0.. {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(a) }) else { break };
        for o in 0.. {
            let Ok(output) = (unsafe { adapter.EnumOutputs(o) }) else { break };
            if unsafe { output.GetDesc() }.is_ok_and(|desc| from_wide(&desc.DeviceName) == device_name) {
                let adapter = adapter.cast().map_err(|e| failed("DXGI adapter", e))?;
                return Ok((adapter, output));
            }
        }
    }
    Err(CaptureError::new(format!("{device_name} is not an active output")))
}

fn failed(what: &str, err: windows::core::Error) -> CaptureError {
    CaptureError::new(format!("{what}: {}", err.message()))
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn shrink_averages_blocks() {
        let rgba = [[0, 0, 0, 255], [100, 0, 0, 255], [0, 200, 0, 255], [0, 0, 40, 255]].concat();
        assert_eq!(shrink(&rgba, 2, 2, 2), (1, 1, vec![25, 50, 10, 255]));
    }

    /// Times live frames of the virtual display; move a window on it to see new ones.
    /// `cargo test --release -p outerspace-core live_frames -- --ignored --nocapture`
    #[test]
    #[ignore = "needs the virtual display switched on"]
    fn live_frames() {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONULL, MONITORINFOEXW, MonitorFromPoint};
        let display = crate::display::parsec::plugged_display().expect("switch the virtual display on first");
        let (x, y) = display.center();
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        unsafe {
            let monitor = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONULL);
            assert!(GetMonitorInfoW(monitor, &mut info.monitorInfo).as_bool());
        }
        let device_name = from_wide(&info.szDevice);
        let mut live = LiveCapture::open(&device_name).expect("open");
        let started = Instant::now();
        let mut new = 0;
        while started.elapsed() < Duration::from_secs(3) {
            if live.next(Duration::from_millis(100)).expect("next") {
                new += 1;
            }
        }
        println!("{new} new frames in 3 s ({}x{})", live.width, live.height);
        for (max_width, quality) in [(4000, 85), (4000, 92), (live.width / 2, 85)] {
            let started = Instant::now();
            let shot = live.jpeg(max_width, quality).unwrap().expect("a first frame");
            println!(
                "jpeg {}x{} q{quality}: {:.1?}, {} KB",
                shot.width,
                shot.height,
                started.elapsed(),
                shot.bytes.len() / 1024
            );
        }
        let started = Instant::now();
        for _ in 0..10 {
            let _ = live.next(Duration::ZERO);
        }
        println!("next() with no change: {:.1?}", started.elapsed() / 10);
    }
}
