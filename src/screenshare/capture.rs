//! Capture game windows independently of their message loop. Both WGC and
//! Desktop Duplication submit GPU work, release the frame and read it next tick.
use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use windows::{
    Graphics::{
        Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession},
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
        SizeInt32,
    },
    Win32::{
        Foundation::HWND,
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0},
            Direct3D11::*,
            Dxgi::{
                Common::{
                    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
                },
                DXGI_ERROR_WAS_STILL_DRAWING, IDXGIDevice,
            },
        },
        System::WinRT::{
            Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
            Graphics::Capture::IGraphicsCaptureItemInterop,
        },
    },
    core::{Interface, factory},
};

fn device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let (mut device, mut context) = (None, None);
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            Default::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
    }
    Ok((
        device.context("D3D11 device")?,
        context.context("D3D11 context")?,
    ))
}

fn texture(device: &ID3D11Device, desc: &D3D11_TEXTURE2D_DESC) -> Result<ID3D11Texture2D> {
    let mut tex = None;
    unsafe { device.CreateTexture2D(desc, None, Some(&mut tex))? };
    tex.context("D3D11 texture")
}

/// Use the driver's video processor for scaling and RGB -> NV12. On unsupported
/// adapters Readback falls back to copying BGRA and converting it on the CPU.
struct Converter {
    video: ID3D11VideoContext,
    processor: ID3D11VideoProcessor,
    input: ID3D11Texture2D,
    output: ID3D11Texture2D,
    input_view: ID3D11VideoProcessorInputView,
    output_view: ID3D11VideoProcessorOutputView,
}

impl Converter {
    fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        src: &D3D11_TEXTURE2D_DESC,
        dst: (u32, u32),
    ) -> Result<Self> {
        let vd: ID3D11VideoDevice = device.cast()?;
        let video: ID3D11VideoContext = context.cast()?;
        let rate = DXGI_RATIONAL {
            Numerator: 60,
            Denominator: 1,
        };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: src.Width,
            InputHeight: src.Height,
            OutputFrameRate: rate,
            OutputWidth: dst.0,
            OutputHeight: dst.1,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        let input_desc = D3D11_TEXTURE2D_DESC {
            Width: src.Width,
            Height: src.Height,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            MipLevels: 1,
            ArraySize: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        let input = texture(device, &input_desc)?;
        let output = texture(
            device,
            &D3D11_TEXTURE2D_DESC {
                Width: dst.0,
                Height: dst.1,
                Format: DXGI_FORMAT_NV12,
                ..input_desc
            },
        )?;
        let (mut input_view, mut output_view) = (None, None);
        unsafe {
            let caps = vd.CreateVideoProcessorEnumerator(&content)?;
            let processor = vd.CreateVideoProcessor(&caps, 0)?;
            vd.CreateVideoProcessorInputView(
                &input,
                &caps,
                &D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                },
                Some(&mut input_view),
            )?;
            vd.CreateVideoProcessorOutputView(
                &output,
                &caps,
                &D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                },
                Some(&mut output_view),
            )?;
            video.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            video.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            // YCbCr_Matrix = 1 (BT.709), studio range, matching the CPU path.
            video.VideoProcessorSetOutputColorSpace(
                &processor,
                &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 1 << 2 },
            );
            Ok(Self {
                video,
                processor,
                input,
                output,
                input_view: input_view.context("input view")?,
                output_view: output_view.context("output view")?,
            })
        }
    }

    fn convert(&self, context: &ID3D11DeviceContext, src: &ID3D11Texture2D) -> Result<()> {
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(Some(self.input_view.clone())),
            ..Default::default()
        };
        unsafe {
            context.CopyResource(&self.input, src);
            let result = self.video.VideoProcessorBlt(
                &self.processor,
                &self.output_view,
                0,
                std::slice::from_ref(&stream),
            );
            ManuallyDrop::drop(&mut stream.pInputSurface);
            result?;
        }
        Ok(())
    }
}

struct Buffers {
    size: (u32, u32),
    converter: Option<Converter>,
    staging: [ID3D11Texture2D; 2],
}

pub(super) struct Readback {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    dst: (u32, u32),
    buffers: Option<Buffers>,
    pending: [Option<Instant>; 2],
    read_idx: usize,
    write_idx: usize,
}

impl Readback {
    pub(super) fn new(device: ID3D11Device, context: ID3D11DeviceContext, dst: (u32, u32)) -> Self {
        Self {
            device,
            context,
            dst,
            buffers: None,
            pending: [None, None],
            read_idx: 0,
            write_idx: 0,
        }
    }

    fn buffers(&self, desc: &D3D11_TEXTURE2D_DESC, gpu: bool) -> Result<Buffers> {
        let converter = if gpu {
            Some(Converter::new(&self.device, &self.context, desc, self.dst)?)
        } else {
            None
        };
        let size = (desc.Width, desc.Height);
        let (width, height) = if gpu { self.dst } else { size };
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            Format: if gpu { DXGI_FORMAT_NV12 } else { desc.Format },
            MipLevels: 1,
            ArraySize: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..Default::default()
        };
        let s0 = texture(&self.device, &staging_desc)?;
        let s1 = texture(&self.device, &staging_desc)?;
        Ok(Buffers {
            size,
            converter,
            staging: [s0, s1],
        })
    }

    pub(super) fn busy(&self) -> bool {
        self.pending[self.write_idx].is_some()
    }

    pub(super) fn submit(&mut self, src: &ID3D11Texture2D) -> Result<()> {
        if self.busy() {
            return Ok(()); // Both ping-pong slots in flight; never wait behind a busy game.
        }
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { src.GetDesc(&mut desc) };
        if self
            .buffers
            .as_ref()
            .is_none_or(|b| b.size != (desc.Width, desc.Height))
        {
            self.pending = [None, None];
            self.read_idx = 0;
            self.write_idx = 0;
            self.buffers = Some(
                self.buffers(&desc, true)
                    .or_else(|_| self.buffers(&desc, false))?,
            );
        }
        if let Some(conv) = self.buffers.as_ref().and_then(|b| b.converter.as_ref())
            && conv.convert(&self.context, src).is_err()
        {
            self.pending = [None, None];
            self.read_idx = 0;
            self.write_idx = 0;
            self.buffers = Some(self.buffers(&desc, false)?);
        }
        let b = self.buffers.as_ref().unwrap();
        let data = b.converter.as_ref().map_or(src, |c| &c.output);
        let slot = self.write_idx;
        unsafe {
            self.context.CopyResource(&b.staging[slot], data);
            self.context.Flush();
        }
        self.pending[slot] = Some(Instant::now());
        self.write_idx ^= 1;
        Ok(())
    }

    pub(super) fn read(&mut self, dst: &mut [u8]) -> Result<Option<(i32, i32)>> {
        let slot = self.read_idx;
        let Some(since) = self.pending[slot] else {
            return Ok(None);
        };
        let b = self.buffers.as_ref().unwrap();
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            if let Err(e) = self.context.Map(
                &b.staging[slot],
                0,
                D3D11_MAP_READ,
                D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32,
                Some(&mut mapped),
            ) {
                if e.code() == DXGI_ERROR_WAS_STILL_DRAWING
                    && since.elapsed() < Duration::from_millis(500)
                {
                    return Ok(None);
                }
                return Err(e.into());
            }
            self.pending[slot] = None;
            self.read_idx ^= 1;
            let (w, h) = (self.dst.0 as usize, self.dst.1 as usize);
            let pitch = mapped.RowPitch as usize;
            let gpu = b.converter.is_some();
            let bytes = if gpu { w } else { b.size.0 as usize * 4 };
            if mapped.pData.is_null() || pitch < bytes {
                self.context.Unmap(&b.staging[slot], 0);
                bail!("Invalid capture stride");
            }
            let rows = if gpu { h * 3 / 2 } else { b.size.1 as usize };
            let src = std::slice::from_raw_parts(mapped.pData.cast::<u8>(), pitch * rows);
            if gpu {
                if pitch == w {
                    dst.copy_from_slice(src);
                } else {
                    for (to, from) in dst.chunks_exact_mut(w).zip(src.chunks_exact(pitch)) {
                        to.copy_from_slice(&from[..w]);
                    }
                }
            } else {
                super::bgra_to_nv12(src, pitch, b.size.0 as usize, b.size.1 as usize, dst, w, h);
            }
            self.context.Unmap(&b.staging[slot], 0);
        }
        Ok(Some((b.size.0 as i32, b.size.1 as i32)))
    }
}

pub(super) struct GraphicsCapture {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    device: IDirect3DDevice,
    size: SizeInt32,
    reader: Readback,
    first_frame: Option<Instant>,
}

impl GraphicsCapture {
    const FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;

    pub(super) fn window(hwnd: HWND, dst: (u32, u32), fps: u32, show_cursor: bool) -> Result<Self> {
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd)? };
        Self::open(item, dst, fps, show_cursor)
    }

    pub(super) fn monitor_without_cursor(
        monitor: isize,
        dst: (u32, u32),
        fps: u32,
    ) -> Result<Self> {
        use windows::Win32::Graphics::Gdi::HMONITOR;
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item = unsafe { interop.CreateForMonitor(HMONITOR(monitor as *mut _))? };
        Self::open(item, dst, fps, false)
    }

    fn open(
        item: GraphicsCaptureItem,
        dst: (u32, u32),
        fps: u32,
        show_cursor: bool,
    ) -> Result<Self> {
        let size = item.Size()?;
        let (dev, ctx) = device()?;
        let dxgi: IDXGIDevice = dev.cast()?;
        let device: IDirect3DDevice =
            unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? }.cast()?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&device, Self::FORMAT, 3, size)?;
        let session = pool.CreateCaptureSession(&item)?;
        // Hide the bright yellow Windows Graphics Capture border around captured windows/screens
        // (supported on Windows 10 2104+ and Windows 11; ignored gracefully on older builds).
        let _ = session.SetIsBorderRequired(false);
        if !show_cursor {
            session.SetIsCursorCaptureEnabled(false)?;
        }
        // Only throttle WGC for low target FPS with 20% headroom: setting exact 16.66ms
        // for 60 FPS beat-aliases against 59.94/60 Hz DWM and cuts output straight to 30 FPS.
        if fps < 45 {
            let _ = session.SetMinUpdateInterval(windows::Foundation::TimeSpan {
                Duration: 8_000_000 / fps.max(1) as i64,
            });
        }
        session.StartCapture()?;
        Ok(Self {
            pool,
            session,
            device,
            size,
            reader: Readback::new(dev, ctx, dst),
            first_frame: Some(Instant::now()),
        })
    }

    pub(super) fn grab(&mut self, dst: &mut [u8]) -> Result<bool> {
        let ready = self.reader.read(dst)?.is_some();
        if ready {
            self.first_frame = None;
        }
        if self
            .first_frame
            .is_some_and(|t| t.elapsed() > Duration::from_secs(2))
        {
            bail!("Window capture produced no frames");
        }
        if self.reader.busy() {
            return Ok(false);
        }
        // Drain to the freshest frame in the 3-slot pool so we never lag behind DWM.
        let Ok(mut frame) = self.pool.TryGetNextFrame() else {
            return Ok(ready);
        };
        while let Ok(newer) = self.pool.TryGetNextFrame() {
            frame.Close()?;
            frame = newer;
        }
        let size = frame.ContentSize()?;
        if size.Width <= 0 || size.Height <= 0 {
            frame.Close()?;
        } else if size != self.size {
            frame.Close()?;
            self.pool.Recreate(&self.device, Self::FORMAT, 3, size)?;
            self.size = size;
        } else {
            let surface: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
            let tex: ID3D11Texture2D = unsafe { surface.GetInterface()? };
            self.reader.submit(&tex)?;
            frame.Close()?;
        }
        Ok(ready)
    }
}

impl Drop for GraphicsCapture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    #[ignore = "requires a D3D11 video processor"]
    fn gpu_downscales_and_converts_bgra_to_nv12() {
        let (dev, ctx) = device().unwrap();
        let desc = D3D11_TEXTURE2D_DESC {
            Width: 1920,
            Height: 1080,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            MipLevels: 1,
            ArraySize: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        let src = texture(&dev, &desc).unwrap();
        let mut reader = Readback::new(dev, ctx.clone(), (1280, 720));
        let mut nv12 = vec![0; 1280 * 720 * 3 / 2];
        for (color, expected) in [(0xff000000u32, 16i32), (0xffffffff, 235), (0xffff0000, 63)] {
            let rgba = vec![color; 1920 * 1080];
            unsafe { ctx.UpdateSubresource(&src, 0, None, rgba.as_ptr().cast(), 1920 * 4, 0) };
            reader.submit(&src).unwrap();
            assert!(reader.buffers.as_ref().unwrap().converter.is_some());
            while reader.read(&mut nv12).unwrap().is_none() {
                thread::sleep(Duration::from_millis(1));
            }
            assert!(
                nv12[..1280 * 720]
                    .iter()
                    .all(|&y| (i32::from(y) - expected).abs() <= 3),
                "Y = {}",
                nv12[0]
            );
            let uv = &nv12[1280 * 720..];
            let (u, v) = if expected == 63 {
                (102, 240)
            } else {
                (128, 128)
            };
            assert!(
                uv.as_chunks::<2>()
                    .0
                    .iter()
                    .all(|p| (i32::from(p[0]) - u).abs() <= 3 && (i32::from(p[1]) - v).abs() <= 3),
                "UV = {:?}",
                &uv[..2]
            );
        }
    }

    #[test]
    #[ignore = "requires Windows Graphics Capture and an interactive desktop"]
    fn captures_own_test_window_without_printwindow() {
        use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
        use windows::Win32::UI::WindowsAndMessaging::*;
        use windows::core::w;
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
            // Off-screen, non-activating test surface. Never read a user window.
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!("Lineup capture test"),
                WS_POPUP | WS_VISIBLE,
                -16000,
                -16000,
                640,
                360,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let mut cap = GraphicsCapture::window(hwnd, (640, 360), 60, false).unwrap();
            assert!(!cap.session.IsCursorCaptureEnabled().unwrap());
            let mut dst = vec![0; 640 * 360 * 3 / 2];
            let mut msg = MSG::default();
            let start = Instant::now();
            let mut ready = false;
            while start.elapsed() < Duration::from_secs(2) {
                while PeekMessageW(&mut msg, Some(hwnd), 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
                ready = cap.grab(&mut dst).unwrap();
                if ready {
                    break;
                }
                thread::sleep(Duration::from_millis(16));
            }
            drop(cap);
            DestroyWindow(hwnd).unwrap();
            CoUninitialize();
            assert!(ready && dst.iter().any(|&v| v != 0));
        }
    }
}
