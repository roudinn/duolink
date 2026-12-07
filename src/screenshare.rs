//! 1080p @ 60 FPS P2P screen sharing:
//! - Capture: DXGI Desktop Duplication (`IDXGIOutputDuplication`) on GPU.
//! - Encode: Windows Media Foundation Hardware H.264 MFT (NVENC/AMF/QSV) with
//!   automatic fallback to Windows built-in H.264 MFT.
//! - Transport: QUIC uni-streams via `PeerMesh` (max 2 frames in flight/viewer).
//! - Playback: authenticated local WebSocket (`127.0.0.1`) feeding Annex-B
//!   H.264 frames directly into WebView2's hardware WebCodecs `VideoDecoder`.

use std::{
    net::Ipv4Addr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use bytes::Bytes;
use futures_util::SinkExt;
use tokio::sync::broadcast;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use uuid::Uuid;

use crate::mesh::PeerMesh;

const TARGET_MAX_W: u32 = 1920;
const TARGET_MAX_H: u32 = 1080;
const TARGET_FPS: u32 = 60;
const TARGET_BITRATE: u32 = 7_000_000; // 7 Mbps CBR for crisp 1080p60

/* ------------------------------------------- Local WebSocket for WebCodecs */

/// Streams received H.264 Annex-B frames to WebView2's WebCodecs `VideoDecoder`
/// over a local loopback WebSocket (no base64 IPC overhead).
pub struct ScreenBridge {
    pub url: String,
    tx: broadcast::Sender<Bytes>,
    runtime: Option<tokio::runtime::Runtime>,
}

impl ScreenBridge {
    pub fn start() -> Result<Self> {
        let token = Uuid::new_v4().simple().to_string();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;
        let (tx, _) = broadcast::channel::<Bytes>(16);
        let tx_bg = tx.clone();
        let expected_token = token.clone();

        // Dedicated background thread running the lightweight loopback WS server.
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        thread::Builder::new()
            .name("duolink-screen-ws".into())
            .spawn(move || {
                let _ = ready_tx.send(());
                runtime.block_on(async move {
                    let Ok(listener) = tokio::net::TcpListener::from_std(listener) else {
                        return;
                    };
                    while let Ok((stream, _)) = listener.accept().await {
                        let _ = stream.set_nodelay(true);
                        let mut rx = tx_bg.subscribe();
                        let tok = expected_token.clone();
                        tokio::spawn(async move {
                            let mut authorized = false;
                            let ws = tokio_tungstenite::accept_hdr_async(
                                stream,
                                |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
                                 resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                                    if req
                                        .uri()
                                        .query()
                                        .is_some_and(|q| q.contains(&format!("token={tok}")))
                                    {
                                        authorized = true;
                                        Ok(resp)
                                    } else {
                                        Err(tokio_tungstenite::tungstenite::http::Response::builder()
                                            .status(403)
                                            .body(None)
                                            .unwrap())
                                    }
                                },
                            )
                            .await;
                            let Ok(mut ws) = ws else { return };
                            if !authorized {
                                return;
                            }
                            while let Ok(frame) = rx.recv().await {
                                if ws.send(WsMessage::Binary(frame)).await.is_err() {
                                    break;
                                }
                            }
                        });
                    }
                });
            })?;
        let _ = ready_rx.recv();

        Ok(Self {
            url: format!("ws://127.0.0.1:{port}/?token={token}"),
            tx,
            runtime: None,
        })
    }

    /// Pushes an encoded H.264 frame to the UI `<canvas>` decoder.
    pub fn push_frame(&self, keyframe: bool, ts_ms: u64, width: u16, height: u16, data: &[u8]) {
        if self.tx.receiver_count() == 0 || data.is_empty() {
            return;
        }
        let mut pkt = Vec::with_capacity(13 + data.len());
        pkt.push(if keyframe { 1 } else { 0 });
        pkt.extend_from_slice(&ts_ms.to_be_bytes());
        pkt.extend_from_slice(&width.to_be_bytes());
        pkt.extend_from_slice(&height.to_be_bytes());
        pkt.extend_from_slice(data);
        let _ = self.tx.send(Bytes::from(pkt));
    }
}

impl Drop for ScreenBridge {
    fn drop(&mut self) {
        if let Some(rt) = self.runtime.take() {
            rt.shutdown_timeout(Duration::from_millis(50));
        }
    }
}

/* ----------------------------------------- 1080p60 GPU Screen Sharer */

pub struct ScreenSharer {
    running: Arc<AtomicBool>,
    force_keyframe: Arc<AtomicBool>,
    viewers: Arc<Mutex<Vec<[u8; 32]>>>,
    worker: Option<thread::JoinHandle<()>>,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

impl ScreenSharer {
    pub fn start(
        mesh: Arc<PeerMesh>,
        call_hash: u32,
        initial_viewers: Vec<[u8; 32]>,
    ) -> Result<Self> {
        let mode = crate::platform::display_mode()?;
        let (width, height) = fit_1080p(mode.width, mode.height);
        let running = Arc::new(AtomicBool::new(true));
        let force_keyframe = Arc::new(AtomicBool::new(true));
        let viewers = Arc::new(Mutex::new(initial_viewers));

        let r = running.clone();
        let kf = force_keyframe.clone();
        let v = viewers.clone();
        let worker = thread::Builder::new()
            .name("duolink-screenshare".into())
            .spawn(move || {
                let _ = run_share_loop(mesh, call_hash, width, height, TARGET_FPS, r, kf, v);
            })?;

        Ok(Self {
            running,
            force_keyframe,
            viewers,
            worker: Some(worker),
            width,
            height,
            fps: TARGET_FPS,
        })
    }

    pub fn set_viewers(&self, list: Vec<[u8; 32]>) {
        *self.viewers.lock().unwrap_or_else(|e| e.into_inner()) = list;
        self.force_keyframe.store(true, Ordering::Relaxed);
    }

    pub fn request_keyframe(&self) {
        self.force_keyframe.store(true, Ordering::Relaxed);
    }
}

impl Drop for ScreenSharer {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

/// Scales `(src_w, src_h)` to fit within 1920x1080 while preserving aspect ratio and even dimensions.
pub fn fit_1080p(src_w: u32, src_h: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 {
        return (TARGET_MAX_W, TARGET_MAX_H);
    }
    let scale = (TARGET_MAX_W as f64 / src_w as f64)
        .min(TARGET_MAX_H as f64 / src_h as f64)
        .min(1.0);
    let w = (((src_w as f64 * scale).round() as u32) & !1).max(320);
    let h = (((src_h as f64 * scale).round() as u32) & !1).max(180);
    (w, h)
}

/// Converts BGRA desktop image into NV12 (BT.709) at `(dst_w, dst_h)`.
fn bgra_to_nv12(
    src: &[u8],
    src_pitch: usize,
    src_w: usize,
    src_h: usize,
    dst: &mut [u8],
    dst_w: usize,
    dst_h: usize,
) {
    let y_plane_len = dst_w * dst_h;
    let (y_plane, uv_plane) = dst.split_at_mut(y_plane_len);

    for dy in 0..dst_h {
        let sy = (dy * src_h) / dst_h;
        let src_row = sy * src_pitch;
        let y_row = dy * dst_w;
        let uv_row = (dy / 2) * dst_w;
        for dx in 0..dst_w {
            let sx = (dx * src_w) / dst_w;
            let p = src_row + sx * 4;
            let b = src[p] as i32;
            let g = src[p + 1] as i32;
            let r = src[p + 2] as i32;
            // BT.709 limited-range Y
            let y = ((47 * r + 157 * g + 16 * b + 128) >> 8) + 16;
            y_plane[y_row + dx] = y.clamp(16, 235) as u8;

            if (dy & 1) == 0 && (dx & 1) == 0 {
                let u = ((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128;
                let v = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
                uv_plane[uv_row + dx] = u.clamp(16, 240) as u8;
                uv_plane[uv_row + dx + 1] = v.clamp(16, 240) as u8;
            }
        }
    }
}

/// Scans Annex-B NAL units for IDR (type 5) or SPS (type 7) to flag keyframes.
pub fn is_h264_keyframe(data: &[u8]) -> bool {
    let mut i = 0;
    while i + 4 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            let nal_idx = if data[i + 2] == 1 {
                Some(i + 3)
            } else if data[i + 2] == 0 && i + 4 < data.len() && data[i + 3] == 1 {
                Some(i + 4)
            } else {
                None
            };
            if let Some(idx) = nal_idx {
                let nal_type = data[idx] & 0x1F;
                if nal_type == 5 || nal_type == 7 {
                    return true;
                }
                i = idx + 1;
                continue;
            }
        }
        i += 1;
    }
    false
}

// platform: windows
#[allow(clippy::too_many_arguments)]
fn run_share_loop(
    mesh: Arc<PeerMesh>,
    call_hash: u32,
    out_w: u32,
    out_h: u32,
    fps: u32,
    running: Arc<AtomicBool>,
    force_keyframe: Arc<AtomicBool>,
    viewers: Arc<Mutex<Vec<[u8; 32]>>>,
) -> Result<()> {
    use windows::{
        Win32::{
            Graphics::{
                Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0},
                Direct3D11::{
                    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
                    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
                    D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
                    ID3D11Texture2D,
                },
                Dxgi::{
                    Common::DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_ERROR_WAIT_TIMEOUT,
                    DXGI_OUTDUPL_FRAME_INFO, IDXGIDevice, IDXGIOutput1,
                },
            },
            Media::MediaFoundation::{
                IMFActivate, IMFMediaType, IMFSample, IMFTransform, MF_E_TRANSFORM_NEED_MORE_INPUT,
                MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
                MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_SUBTYPE, MF_VERSION,
                MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
                MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_COMMAND_FLUSH,
                MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
                MFT_OUTPUT_DATA_BUFFER, MFT_REGISTER_TYPE_INFO, MFCreateMediaType,
                MFCreateMemoryBuffer, MFCreateSample, MFTEnumEx, MFShutdown, MFStartup,
                MFSTARTUP_NOSOCKET, MFMediaType_Video, MFVideoFormat_H264, MFVideoFormat_NV12,
                MFVideoInterlace_Progressive,
            },
            System::Com::{
                COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
            },
        },
        core::Interface,
    };

    unsafe {
        let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let mf_ok = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).is_ok();

        let res = (|| -> Result<()> {
            // 1. Create D3D11 device + DXGI Desktop Duplication on primary display.
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                windows::Win32::Foundation::HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let device = device.context("D3D11 device")?;
            let context = context.context("D3D11 context")?;
            let dxgi_dev: IDXGIDevice = device.cast()?;
            let adapter = dxgi_dev.GetAdapter()?;
            let output = adapter.EnumOutputs(0)?;
            let output1: IDXGIOutput1 = output.cast()?;
            let dupl = output1.DuplicateOutput(&device)?;

            // 2. Find Hardware H.264 MFT (fallback to sync software H.264 MFT).
            let out_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_H264,
            };
            let encoder: IMFTransform = {
                let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
                let mut count = 0u32;
                let mut found = None;
                for flags in [
                    MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                    MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                ] {
                    if MFTEnumEx(
                        MFT_CATEGORY_VIDEO_ENCODER,
                        flags,
                        None,
                        Some(&out_info),
                        &mut activates,
                        &mut count,
                    )
                    .is_ok()
                        && count > 0
                        && !activates.is_null()
                    {
                        let slice = std::slice::from_raw_parts(activates, count as usize);
                        for act in slice.iter().flatten() {
                            if let Ok(mft) = act.ActivateObject::<IMFTransform>() {
                                found = Some(mft);
                                break;
                            }
                        }
                        CoTaskMemFree(Some(activates as *const _));
                        if found.is_some() {
                            break;
                        }
                    }
                }
                found.context("No H.264 Media Foundation encoder available")?
            };

            let pack_u64 = |hi: u32, lo: u32| ((hi as u64) << 32) | (lo as u64);

            // Configure output type (H.264 1080p60 CBR Baseline).
            let out_type: IMFMediaType = MFCreateMediaType()?;
            out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            out_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            out_type.SetUINT32(&MF_MT_AVG_BITRATE, TARGET_BITRATE)?;
            out_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            out_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(out_w, out_h))?;
            out_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))?;
            out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, 66)?; // H.264 Baseline for universal WebCodecs
            encoder.SetOutputType(0, &out_type, 0)?;

            // Configure input type (NV12).
            let in_type: IMFMediaType = MFCreateMediaType()?;
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(out_w, out_h))?;
            in_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))?;
            encoder.SetInputType(0, &in_type, 0)?;

            encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

            let nv12_size = (out_w as usize) * (out_h as usize) * 3 / 2;
            let mut nv12_buf = vec![0u8; nv12_size];
            let mut staging: Option<(ID3D11Texture2D, u32, u32)> = None;
            let frame_duration_100ns = 10_000_000i64 / fps as i64;
            let started = Instant::now();
            let mut frame_id = 0u32;

            let out_stream_info = encoder.GetOutputStreamInfo(0)?;
            let alloc_output = (out_stream_info.dwFlags & 0x100) == 0; // MFT_OUTPUT_STREAM_PROVIDES_SAMPLES

            while running.load(Ordering::Relaxed) {
                let tick_start = Instant::now();
                let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
                let mut resource = None;
                match dupl.AcquireNextFrame(16, &mut info, &mut resource) {
                    Ok(()) => {
                        if let Some(res) = resource
                            && let Ok(tex) = res.cast::<ID3D11Texture2D>()
                        {
                            let mut desc = D3D11_TEXTURE2D_DESC::default();
                            tex.GetDesc(&mut desc);
                            if staging
                                .as_ref()
                                .is_none_or(|(_, sw, sh)| *sw != desc.Width || *sh != desc.Height)
                            {
                                let mut sdesc = desc;
                                sdesc.Usage = D3D11_USAGE_STAGING;
                                sdesc.BindFlags = 0;
                                sdesc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                                sdesc.MiscFlags = 0;
                                sdesc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
                                let mut stex = None;
                                device.CreateTexture2D(&sdesc, None, Some(&mut stex))?;
                                if let Some(stex) = stex {
                                    staging = Some((stex, desc.Width, desc.Height));
                                }
                            }
                            if let Some((ref stex, sw, sh)) = staging {
                                context.CopyResource(stex, &tex);
                                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                                if context
                                    .Map(stex, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                                    .is_ok()
                                {
                                    let pitch = mapped.RowPitch as usize;
                                    let bytes = std::slice::from_raw_parts(
                                        mapped.pData as *const u8,
                                        pitch * sh as usize,
                                    );
                                    bgra_to_nv12(
                                        bytes,
                                        pitch,
                                        sw as usize,
                                        sh as usize,
                                        &mut nv12_buf,
                                        out_w as usize,
                                        out_h as usize,
                                    );
                                    context.Unmap(stex, 0);
                                }
                            }
                        }
                        let _ = dupl.ReleaseFrame();
                    }
                    Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                        // Static desktop: re-encode last frame only if keyframe was requested.
                        if !force_keyframe.load(Ordering::Relaxed) {
                            continue;
                        }
                    }
                    Err(_) => {
                        thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                }

                // Feed NV12 sample to H.264 encoder.
                let sample: IMFSample = MFCreateSample()?;
                let mem = MFCreateMemoryBuffer(nv12_size as u32)?;
                let mut dst_ptr = std::ptr::null_mut();
                mem.Lock(&mut dst_ptr, None, None)?;
                std::ptr::copy_nonoverlapping(nv12_buf.as_ptr(), dst_ptr, nv12_size);
                mem.Unlock()?;
                mem.SetCurrentLength(nv12_size as u32)?;
                sample.AddBuffer(&mem)?;
                let ts_ms = started.elapsed().as_millis() as u64;
                sample.SetSampleTime((ts_ms as i64) * 10_000)?;
                sample.SetSampleDuration(frame_duration_100ns)?;

                if force_keyframe.swap(false, Ordering::Relaxed) {
                    // Request IDR via MFT flush/keyframe hint if supported.
                    let _ = encoder.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                }

                if encoder.ProcessInput(0, &sample, 0).is_ok() {
                    loop {
                        let out_sample = if alloc_output {
                            let s = MFCreateSample()?;
                            let b = MFCreateMemoryBuffer(
                                out_stream_info.cbSize.max(512 * 1024),
                            )?;
                            s.AddBuffer(&b)?;
                            Some(s)
                        } else {
                            None
                        };
                        let mut out_bufs = [MFT_OUTPUT_DATA_BUFFER {
                            dwStreamID: 0,
                            pSample: std::mem::ManuallyDrop::new(out_sample),
                            dwStatus: 0,
                            pEvents: std::mem::ManuallyDrop::new(None),
                        }];
                        let mut status = 0u32;
                        let hr = encoder.ProcessOutput(0, &mut out_bufs, &mut status);
                        let [out_buf] = out_bufs;
                        let got_sample = std::mem::ManuallyDrop::into_inner(out_buf.pSample);
                        let _ = std::mem::ManuallyDrop::into_inner(out_buf.pEvents);
                        match hr {
                            Ok(()) => {
                                if let Some(s) = got_sample
                                    && let Ok(buf) = s.ConvertToContiguousBuffer()
                                {
                                    let mut ptr = std::ptr::null_mut();
                                    let mut cur_len = 0u32;
                                    if buf.Lock(&mut ptr, None, Some(&mut cur_len)).is_ok() {
                                        let slice = std::slice::from_raw_parts(
                                            ptr as *const u8,
                                            cur_len as usize,
                                        );
                                        let keyframe = is_h264_keyframe(slice);
                                        let targets = viewers
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .clone();
                                        if !targets.is_empty() && !slice.is_empty() {
                                            mesh.send_video_frame(
                                                &targets,
                                                call_hash,
                                                frame_id,
                                                keyframe,
                                                ts_ms,
                                                Bytes::copy_from_slice(slice),
                                            );
                                            frame_id = frame_id.wrapping_add(1);
                                        }
                                        let _ = buf.Unlock();
                                    }
                                }
                            }
                            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                            Err(_) => break,
                        }
                    }
                }

                let frame_budget = Duration::from_micros(1_000_000 / fps as u64);
                if let Some(sleep) = frame_budget.checked_sub(tick_start.elapsed()) {
                    thread::sleep(sleep);
                }
            }
            Ok(())
        })();

        if mf_ok {
            let _ = MFShutdown();
        }
        if com_ok {
            CoUninitialize();
        }
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_1080p_preserves_aspect_and_even_dimensions() {
        assert_eq!(fit_1080p(1920, 1080), (1920, 1080));
        assert_eq!(fit_1080p(2560, 1440), (1920, 1080));
        assert_eq!(fit_1080p(3840, 2160), (1920, 1080));
        assert_eq!(fit_1080p(1280, 720), (1280, 720));
    }

    #[test]
    fn detects_h264_idr_and_sps_keyframes() {
        assert!(is_h264_keyframe(&[0, 0, 0, 1, 0x67, 0x42, 0x00])); // SPS
        assert!(is_h264_keyframe(&[0, 0, 1, 0x65, 0x88])); // IDR
        assert!(!is_h264_keyframe(&[0, 0, 0, 1, 0x41, 0x9a])); // P-frame
    }
}
