//! P2P screen & window sharing (up to 1080p @ 60 FPS) with optional system audio:
//! - Source enumeration: all monitors (`screen:<idx>`) + visible app/game windows (`window:<hwnd>`).
//! - Capture: DXGI Desktop Duplication for monitors with automatic GDI `BitBlt` fallback;
//!   Windows Graphics Capture for game windows with PrintWindow fallback.
//! - Encode: hardware H.264 with synchronous software fallback, SPS/PPS caching and injection
//!   before every IDR keyframe so late-joining viewers and local preview decode immediately.
//! - Audio: optional WASAPI process-loopback excluding DuoLink's own PID (no voice echo).
//! - Playback: authenticated local WebSocket (`127.0.0.1`) that replays the latest keyframe to
//!   every new subscriber so WebView2's WebCodecs `VideoDecoder` never starts on a black screen.

use std::{
    collections::HashMap,
    mem::size_of,
    net::Ipv4Addr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow};
use bytes::Bytes;
use futures_util::SinkExt;
use serde::Serialize;
use tokio::sync::broadcast;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use uuid::Uuid;

use crate::mesh::PeerMesh;

mod capture;
mod pointer;

const TARGET_MAX_W: u32 = 1920;
const TARGET_MAX_H: u32 = 1080;

/* ------------------------------------------- Shareable Sources */

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareSource {
    /// `"screen:<idx>"` or `"window:<hwnd>"`
    pub id: String,
    /// `"screen"` or `"window"`
    pub kind: String,
    pub title: String,
    pub app: String,
    pub width: u32,
    pub height: u32,
    /// Cache-busting version string when a live thumbnail is cached at `/thumb/<id>?v=<thumb>`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thumb: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct MonitorInfo {
    idx: u32,
    hmon: isize,
    left: i32,
    top: i32,
    width: i32,
    height: i32,
    primary: bool,
}

/// Lists all available monitors and visible application/game windows (Discord-style picker).
pub fn list_sources() -> Vec<ShareSource> {
    let mut out = Vec::new();
    for m in enumerate_monitors() {
        let label = if m.primary {
            format!("Экран {} (основной)", m.idx + 1)
        } else {
            format!("Экран {}", m.idx + 1)
        };
        out.push(ShareSource {
            id: format!("screen:{}", m.idx),
            kind: "screen".into(),
            title: label,
            app: format!("{}×{}", m.width, m.height),
            width: m.width.max(1) as u32,
            height: m.height.max(1) as u32,
            thumb: None,
        });
    }
    out.extend(enumerate_windows());
    out
}

fn enumerate_monitors() -> Vec<MonitorInfo> {
    use windows::Win32::{
        Foundation::{LPARAM, RECT},
        Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW},
    };
    use windows::core::BOOL;

    unsafe extern "system" fn callback(
        hmon: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        unsafe {
            let list = &mut *(data.0 as *mut Vec<MonitorInfo>);
            let mut info = MONITORINFOEXW::default();
            info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
            if GetMonitorInfoW(hmon, &mut info.monitorInfo as *mut _ as *mut _).as_bool() {
                let r = info.monitorInfo.rcMonitor;
                let w = r.right - r.left;
                let h = r.bottom - r.top;
                if w > 0 && h > 0 {
                    list.push(MonitorInfo {
                        idx: list.len() as u32,
                        hmon: hmon.0 as isize,
                        left: r.left,
                        top: r.top,
                        width: w,
                        height: h,
                        primary: (info.monitorInfo.dwFlags & 1) != 0,
                    });
                }
            }
            BOOL(1)
        }
    }

    let mut list: Vec<MonitorInfo> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(callback),
            LPARAM(&mut list as *mut Vec<MonitorInfo> as isize),
        );
    }
    // Put primary monitor first while preserving its enum index for DXGI/GDI consistency.
    list.sort_by_key(|m| (!m.primary, m.idx));
    list
}

fn process_name_map() -> HashMap<u32, String> {
    use windows::Win32::{
        Foundation::CloseHandle,
        System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        },
    };
    let mut map = HashMap::new();
    let Ok(snap) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return map;
    };
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut more = unsafe { Process32FirstW(snap, &mut entry).is_ok() };
    while more {
        let len = entry
            .szExeFile
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(entry.szExeFile.len());
        let exe = String::from_utf16_lossy(&entry.szExeFile[..len]);
        let clean = exe
            .strip_suffix(".exe")
            .or_else(|| exe.strip_suffix(".EXE"))
            .unwrap_or(&exe)
            .to_string();
        map.insert(entry.th32ProcessID, clean);
        more = unsafe { Process32NextW(snap, &mut entry).is_ok() };
    }
    unsafe {
        let _ = CloseHandle(snap);
    }
    map
}

fn enumerate_windows() -> Vec<ShareSource> {
    use windows::Win32::{
        Foundation::{HWND, LPARAM, RECT},
        Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
        System::Threading::GetCurrentProcessId,
        UI::WindowsAndMessaging::{
            EnumWindows, GWL_EXSTYLE, GetWindowLongW, GetWindowRect, GetWindowTextLengthW,
            GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible, WS_EX_TOOLWINDOW,
        },
    };
    use windows::core::BOOL;

    struct Ctx {
        my_pid: u32,
        procs: HashMap<u32, String>,
        out: Vec<ShareSource>,
    }

    unsafe extern "system" fn callback(hwnd: HWND, data: LPARAM) -> BOOL {
        unsafe {
            let ctx = &mut *(data.0 as *mut Ctx);
            if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                return BOOL(1);
            }
            let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
                return BOOL(1);
            }
            let mut cloaked = 0u32;
            let _ = DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                &mut cloaked as *mut u32 as *mut _,
                size_of::<u32>() as u32,
            );
            if cloaked != 0 {
                return BOOL(1);
            }

            let title_len = GetWindowTextLengthW(hwnd);
            if title_len <= 0 {
                return BOOL(1);
            }
            let mut buf = vec![0u16; (title_len as usize) + 1];
            let copied = GetWindowTextW(hwnd, &mut buf);
            if copied <= 0 {
                return BOOL(1);
            }
            let title = String::from_utf16_lossy(&buf[..copied as usize])
                .trim()
                .to_string();
            if title.is_empty()
                || title == "Program Manager"
                || title == "Windows Input Experience"
                || title == "Microsoft Text Input Application"
            {
                return BOOL(1);
            }

            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 || pid == ctx.my_pid {
                return BOOL(1);
            }

            let mut rect = RECT::default();
            if GetWindowRect(hwnd, &mut rect).is_err() {
                return BOOL(1);
            }
            let w = rect.right - rect.left;
            let h = rect.bottom - rect.top;
            if w < 160 || h < 90 {
                return BOOL(1);
            }

            let app = ctx
                .procs
                .get(&pid)
                .cloned()
                .unwrap_or_else(|| "Приложение".into());
            ctx.out.push(ShareSource {
                id: format!("window:{}", hwnd.0 as usize),
                kind: "window".into(),
                title,
                app,
                width: w as u32,
                height: h as u32,
                thumb: None,
            });
            BOOL(1)
        }
    }

    let mut ctx = Ctx {
        my_pid: unsafe { GetCurrentProcessId() },
        procs: process_name_map(),
        out: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(Some(callback), LPARAM(&mut ctx as *mut Ctx as isize));
    }
    ctx.out
}

fn fit_thumb_dims(src_w: i32, src_h: i32, max_w: i32, max_h: i32) -> (i32, i32) {
    let sw = src_w.max(1) as f64;
    let sh = src_h.max(1) as f64;
    let scale = (max_w as f64 / sw).min(max_h as f64 / sh).min(1.0);
    let w = (((sw * scale).round() as i32) / 4 * 4).clamp(16, max_w);
    let h = ((sh * scale).round() as i32).clamp(12, max_h);
    (w, h)
}

fn bgra_to_bmp24(bgra: &[u8], w: u32, h: u32) -> Vec<u8> {
    let row_stride = (w as usize * 3).div_ceil(4) * 4;
    let img_size = row_stride * h as usize;
    let file_size = 54 + img_size;
    let mut out = vec![0u8; file_size];
    // BITMAPFILEHEADER (14 bytes)
    out[0] = b'B';
    out[1] = b'M';
    out[2..6].copy_from_slice(&(file_size as u32).to_le_bytes());
    out[10..14].copy_from_slice(&54u32.to_le_bytes());
    // BITMAPINFOHEADER (40 bytes), bottom-up 24-bit BGR
    out[14..18].copy_from_slice(&40u32.to_le_bytes());
    out[18..22].copy_from_slice(&(w as i32).to_le_bytes());
    out[22..26].copy_from_slice(&(h as i32).to_le_bytes());
    out[26..28].copy_from_slice(&1u16.to_le_bytes());
    out[28..30].copy_from_slice(&24u16.to_le_bytes());
    out[34..38].copy_from_slice(&(img_size as u32).to_le_bytes());

    let src_stride = w as usize * 4;
    for y in 0..h as usize {
        let src_row = &bgra[y * src_stride..(y + 1) * src_stride];
        let dst_y = (h as usize - 1) - y;
        let dst_row = &mut out[54 + dst_y * row_stride..54 + (dst_y + 1) * row_stride];
        for x in 0..w as usize {
            let si = x * 4;
            let di = x * 3;
            dst_row[di] = src_row[si];
            dst_row[di + 1] = src_row[si + 1];
            dst_row[di + 2] = src_row[si + 2];
        }
    }
    out
}

fn buffer_looks_non_black(bgra: &[u8]) -> bool {
    let step = (bgra.len() / 256).max(4) & !3;
    let mut i = 0;
    while i + 2 < bgra.len() {
        if bgra[i] != 0 || bgra[i + 1] != 0 || bgra[i + 2] != 0 {
            return true;
        }
        i += step;
    }
    false
}

/// Captures compact preview thumbnails (BMP, <= 320×180) for monitors and visible windows
/// so the screen-share picker can show live visual cards like Discord.
pub fn capture_source_thumbnails(sources: &[ShareSource]) -> HashMap<String, Vec<u8>> {
    use windows::Win32::{
        Foundation::{HWND, RECT},
        Graphics::Gdi::{
            CAPTUREBLT, GetDC, HALFTONE, ReleaseDC, SRCCOPY, SetBrushOrgEx, SetStretchBltMode,
            StretchBlt,
        },
        UI::WindowsAndMessaging::{GetWindowRect, IsIconic, IsWindowVisible},
    };

    const MAX_W: i32 = 320;
    const MAX_H: i32 = 180;
    const MAX_WINDOWS: usize = 20;

    let monitors = enumerate_monitors();
    let mut out = HashMap::new();
    let mut win_count = 0usize;

    for s in sources {
        if let Some(idx_str) = s.id.strip_prefix("screen:") {
            let Ok(idx) = idx_str.parse::<u32>() else { continue };
            let Some(m) = monitors.iter().find(|m| m.idx == idx) else { continue };
            let (tw, th) = fit_thumb_dims(m.width, m.height, MAX_W, MAX_H);
            let Ok(dst) = GdiCapture::new(tw, th) else { continue };
            let ok = unsafe {
                let screen_dc = GetDC(None);
                let _ = SetStretchBltMode(dst.mem_dc, HALFTONE);
                let _ = SetBrushOrgEx(dst.mem_dc, 0, 0, None);
                let res = StretchBlt(
                    dst.mem_dc,
                    0,
                    0,
                    tw,
                    th,
                    Some(screen_dc),
                    m.left,
                    m.top,
                    m.width,
                    m.height,
                    SRCCOPY | CAPTUREBLT,
                )
                .as_bool();
                let _ = ReleaseDC(None, screen_dc);
                let _ = windows::Win32::Graphics::Gdi::GdiFlush();
                res
            };
            if ok {
                out.insert(s.id.clone(), bgra_to_bmp24(dst.as_slice(), tw as u32, th as u32));
            }
        } else if let Some(hwnd_str) = s.id.strip_prefix("window:") {
            if win_count >= MAX_WINDOWS {
                continue;
            }
            win_count += 1;
            let Ok(raw) = hwnd_str.parse::<usize>() else { continue };
            let hwnd = HWND(raw as *mut _);
            unsafe {
                if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                    continue;
                }
            }
            let mut r = RECT::default();
            if unsafe { GetWindowRect(hwnd, &mut r).is_err() } {
                continue;
            }
            let w = r.right - r.left;
            let h = r.bottom - r.top;
            if w < 160 || h < 90 || w > 8192 || h > 8192 {
                continue;
            }
            let Ok(src) = GdiCapture::new(w, h) else { continue };
            if !src.capture_window(hwnd) || !buffer_looks_non_black(src.as_slice()) {
                continue;
            }
            let (tw, th) = fit_thumb_dims(w, h, MAX_W, MAX_H);
            let Ok(dst) = GdiCapture::new(tw, th) else { continue };
            let ok = unsafe {
                let _ = SetStretchBltMode(dst.mem_dc, HALFTONE);
                let _ = SetBrushOrgEx(dst.mem_dc, 0, 0, None);
                StretchBlt(
                    dst.mem_dc,
                    0,
                    0,
                    tw,
                    th,
                    Some(src.mem_dc),
                    0,
                    0,
                    w,
                    h,
                    SRCCOPY,
                )
                .as_bool()
            };
            if ok {
                out.insert(s.id.clone(), bgra_to_bmp24(dst.as_slice(), tw as u32, th as u32));
            }
        }
    }
    out
}

/* ------------------------------------------- Local WebSocket for WebCodecs */

/// Stable 64-bit stream ID derived from a peer's 32-byte public key.
pub fn stream_id_for(key: &[u8; 32]) -> u64 {
    u64::from_be_bytes(key[..8].try_into().unwrap())
}

/// Streams received H.264 Annex-B frames for ALL active screen shares simultaneously
/// to WebView2's WebCodecs `VideoDecoder`s over a local loopback WebSocket.
pub struct ScreenBridge {
    pub url: String,
    tx: broadcast::Sender<Bytes>,
    last_keyframes: Arc<Mutex<HashMap<u64, Bytes>>>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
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
        let (tx, _) = broadcast::channel::<Bytes>(64);
        let last_keyframes: Arc<Mutex<HashMap<u64, Bytes>>> = Arc::new(Mutex::new(HashMap::new()));
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let tx_bg = tx.clone();
        let kf_bg = last_keyframes.clone();
        let expected_token = token.clone();

        let (ready_tx, ready_rx) = mpsc::channel();
        thread::Builder::new()
            .name("duolink-screen-ws".into())
            .spawn(move || {
                let _ = ready_tx.send(());
                runtime.block_on(async move {
                    let Ok(listener) = tokio::net::TcpListener::from_std(listener) else {
                        return;
                    };
                    loop {
                        let accepted = tokio::select! {
                            _ = &mut shutdown_rx => break,
                            res = listener.accept() => res,
                        };
                        let Ok((stream, _)) = accepted else { break };
                        let _ = stream.set_nodelay(true);
                        let tx_sub = tx_bg.clone();
                        let kf_slot = kf_bg.clone();
                        let tok = expected_token.clone();
                        tokio::spawn(async move {
                            let mut authorized = false;
                            let ws = tokio_tungstenite::accept_hdr_async(
                                stream,
                                #[allow(clippy::result_large_err)]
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
                            let mut rx = tx_sub.subscribe();
                            let cached: Vec<Bytes> = kf_slot
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .values()
                                .cloned()
                                .collect();
                            for frame in cached {
                                if ws.send(WsMessage::Binary(frame)).await.is_err() {
                                    return;
                                }
                            }
                            let mut synced_streams: std::collections::HashSet<u64> =
                                std::collections::HashSet::new();
                            let mut need_kf_resync = false;
                            loop {
                                match rx.recv().await {
                                    Ok(frame) => {
                                        if frame.len() >= 9 {
                                            let is_kf = (frame[0] & 1) != 0;
                                            let sid = u64::from_be_bytes(
                                                frame[1..9].try_into().unwrap(),
                                            );
                                            if need_kf_resync {
                                                synced_streams.clear();
                                                need_kf_resync = false;
                                            }
                                            if is_kf {
                                                synced_streams.insert(sid);
                                            } else if !synced_streams.contains(&sid) {
                                                continue;
                                            }
                                        }
                                        if ws.send(WsMessage::Binary(frame)).await.is_err() {
                                            break;
                                        }
                                    }
                                    Err(broadcast::error::RecvError::Lagged(_)) => {
                                        need_kf_resync = true;
                                        continue;
                                    }
                                    Err(broadcast::error::RecvError::Closed) => break,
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
            last_keyframes,
            shutdown: Some(shutdown_tx),
        })
    }

    pub fn clear(&self) {
        self.last_keyframes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub fn remove_stream(&self, stream_id: u64) {
        self.last_keyframes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&stream_id);
    }

    /// Pushes an encoded H.264 frame for `stream_id` to the UI `<canvas>` decoder grid.
    /// Wire format: `[flags:1][stream_id:8][frame_id:4][ts_ms:8][w:2][h:2][h264...]` (25 B header).
    #[allow(clippy::too_many_arguments)]
    pub fn push_frame(
        &self,
        stream_id: u64,
        frame_id: u32,
        keyframe: bool,
        ts_ms: u64,
        width: u16,
        height: u16,
        data: &[u8],
    ) {
        if data.is_empty() || (!keyframe && self.tx.receiver_count() == 0) {
            return;
        }
        let mut pkt = Vec::with_capacity(25 + data.len());
        pkt.push(if keyframe { 1 } else { 0 });
        pkt.extend_from_slice(&stream_id.to_be_bytes());
        pkt.extend_from_slice(&frame_id.to_be_bytes());
        pkt.extend_from_slice(&ts_ms.to_be_bytes());
        pkt.extend_from_slice(&width.to_be_bytes());
        pkt.extend_from_slice(&height.to_be_bytes());
        pkt.extend_from_slice(data);
        let bytes = Bytes::from(pkt);
        if keyframe {
            self.last_keyframes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(stream_id, bytes.clone());
        }
        if self.tx.receiver_count() > 0 {
            let _ = self.tx.send(bytes);
        }
    }
}

impl Drop for ScreenBridge {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

/* ----------------------------------------- Screen & Window Sharer */

#[derive(Debug, Clone)]
pub struct ShareConfig {
    pub source_id: String,
    pub max_height: u32,
    pub fps: u32,
    pub audio: bool,
    pub show_cursor: bool,
}

impl Default for ShareConfig {
    fn default() -> Self {
        Self {
            source_id: "screen:0".into(),
            max_height: 1080,
            fps: 60,
            audio: true,
            show_cursor: true,
        }
    }
}

pub struct ScreenSharer {
    running: Arc<AtomicBool>,
    force_keyframe: Arc<AtomicBool>,
    preview_enabled: Arc<AtomicBool>,
    viewers: Arc<Mutex<Vec<[u8; 32]>>>,
    worker: Option<thread::JoinHandle<()>>,
    audio_worker: Option<thread::JoinHandle<()>>,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub is_camera: bool,
}

impl ScreenSharer {
    pub fn start(
        mesh: Arc<PeerMesh>,
        bridge: Arc<ScreenBridge>,
        call_hash: u32,
        self_stream_id: u64,
        cfg: ShareConfig,
        initial_viewers: Vec<[u8; 32]>,
    ) -> Result<Self> {
        let max_h = cfg.max_height.clamp(480, TARGET_MAX_H);
        let max_w = ((max_h as u64 * 16) / 9).min(TARGET_MAX_W as u64) as u32;
        let fps = cfg.fps.clamp(15, 60);

        let (src_w, src_h) = resolve_source_size(&cfg.source_id)?;
        let (width, height) = fit_bounds(src_w, src_h, max_w, max_h);

        let running = Arc::new(AtomicBool::new(true));
        let force_keyframe = Arc::new(AtomicBool::new(true));
        let preview_enabled = Arc::new(AtomicBool::new(false));
        let viewers = Arc::new(Mutex::new(initial_viewers));

        let (init_tx, init_rx) = mpsc::channel::<Result<()>>();
        let r = running.clone();
        let kf = force_keyframe.clone();
        let pv = preview_enabled.clone();
        let v = viewers.clone();
        let src_id = cfg.source_id.clone();
        let mesh_v = mesh.clone();

        let worker = thread::Builder::new()
            .name("duolink-screenshare".into())
            .spawn(move || {
                run_share_loop(
                    mesh_v,
                    bridge,
                    call_hash,
                    self_stream_id,
                    src_id,
                    cfg.show_cursor,
                    width,
                    height,
                    fps,
                    r,
                    kf,
                    pv,
                    v,
                    init_tx,
                );
            })?;

        match init_rx.recv_timeout(Duration::from_secs(4)) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                running.store(false, Ordering::Relaxed);
                let _ = worker.join();
                return Err(e);
            }
            Err(_) => {
                // Detach hung worker instead of blocking the GUI thread indefinitely.
                running.store(false, Ordering::Relaxed);
                drop(worker);
                return Err(anyhow!("Таймаут инициализации видеокодека"));
            }
        }

        // A missing process must never broaden window sharing to system audio.
        let target_pid = resolve_window_pid(&cfg.source_id);
        let audio_worker = if cfg.audio && (cfg.source_id.starts_with("screen:") || target_pid.is_some()) {
            let r_a = running.clone();
            let v_a = viewers.clone();
            let mesh_a = mesh;
            thread::Builder::new()
                .name("duolink-screen-audio".into())
                .spawn(move || {
                    // WASAPI activation can fail transiently (device change,
                    // audio-service restart). Retry with interruptible backoff.
                    let mut delay = Duration::from_millis(500);
                    while r_a.load(Ordering::Relaxed) {
                        let started = Instant::now();
                        match run_screen_audio_loop(
                            mesh_a.clone(),
                            call_hash,
                            target_pid,
                            r_a.clone(),
                            v_a.clone(),
                        ) {
                            Ok(()) => break,
                            Err(_) if r_a.load(Ordering::Relaxed) => {
                                if started.elapsed() >= Duration::from_secs(5) {
                                    delay = Duration::from_millis(500);
                                }
                                let deadline = Instant::now() + delay;
                                while r_a.load(Ordering::Relaxed) && Instant::now() < deadline {
                                    std::thread::sleep(Duration::from_millis(50));
                                }
                                delay = (delay * 2).min(Duration::from_secs(5));
                            }
                            Err(_) => break,
                        }
                    }
                })
                .ok()
        } else {
            None
        };

        let is_camera = cfg.source_id.starts_with("camera");
        Ok(Self {
            running,
            force_keyframe,
            preview_enabled,
            viewers,
            worker: Some(worker),
            audio_worker,
            width,
            height,
            fps,
            is_camera,
        })
    }

    pub fn set_preview(&self, on: bool) {
        if self.preview_enabled.load(Ordering::Relaxed) == on {
            return;
        }
        self.preview_enabled.store(on, Ordering::Relaxed);
        if on {
            self.force_keyframe.store(true, Ordering::Relaxed);
        }
    }

    pub fn set_viewers(&self, list: Vec<[u8; 32]>) {
        *self.viewers.lock().unwrap_or_else(|e| e.into_inner()) = list;
        self.force_keyframe.store(true, Ordering::Relaxed);
    }

    pub fn request_keyframe(&self) {
        self.force_keyframe.store(true, Ordering::Relaxed);
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }
}

impl Drop for ScreenSharer {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        if let Some(h) = self.worker.take() {
            h.thread().unpark();
            let _ = h.join();
        }
        if let Some(h) = self.audio_worker.take() {
            let _ = h.join();
        }
    }
}

fn resolve_window_pid(source_id: &str) -> Option<u32> {
    let raw: usize = source_id.strip_prefix("window:")?.parse().ok()?;
    use windows::Win32::{
        Foundation::HWND,
        System::Threading::GetCurrentProcessId,
        UI::WindowsAndMessaging::{GetWindowThreadProcessId, IsWindow},
    };
    let hwnd = HWND(raw as *mut _);
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let my_pid = GetCurrentProcessId();
        (pid != 0 && pid != my_pid).then_some(pid)
    }
}

/// Returns true if at least one video capture device (webcam) is available on Windows.
pub fn has_camera() -> bool {
    use windows::Win32::{
        Media::MediaFoundation::{
            IMFActivate, IMFAttributes, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID, MF_VERSION, MFCreateAttributes,
            MFEnumDeviceSources, MFShutdown, MFStartup, MFSTARTUP_NOSOCKET,
        },
        System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize},
    };
    unsafe {
        let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let mf_ok = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).is_ok();
        let found = if mf_ok {
            let mut attrs: Option<IMFAttributes> = None;
            if MFCreateAttributes(&mut attrs, 1).is_ok()
                && let Some(attrs) = attrs
                && attrs
                    .SetGUID(
                        &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                        &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
                    )
                    .is_ok()
            {
                let mut ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
                let mut count = 0u32;
                let ok = MFEnumDeviceSources(&attrs, &mut ptr, &mut count).is_ok();
                if !ptr.is_null() {
                    let slice = std::slice::from_raw_parts_mut(ptr, count as usize);
                    for slot in slice {
                        let _ = slot.take();
                    }
                    CoTaskMemFree(Some(ptr as *const _));
                }
                ok && count > 0
            } else {
                false
            }
        } else {
            false
        };
        if mf_ok {
            let _ = MFShutdown();
        }
        if com_ok {
            CoUninitialize();
        }
        found
    }
}

struct CameraCapture {
    source: windows::Win32::Media::MediaFoundation::IMFMediaSource,
    reader: windows::Win32::Media::MediaFoundation::IMFSourceReader,
    width: u32,
    height: u32,
    stride: i32,
    scratch: Vec<u8>,
}

impl CameraCapture {
    /// Opens the first available webcam using Media Foundation `IMFSourceReader`
    /// with automatic video processing (MJPEG/YUY2/NV12 -> RGB32).
    /// Caller must have initialized COM and Media Foundation on the current thread.
    unsafe fn open() -> Result<Self> {
        use windows::Win32::{
            Media::MediaFoundation::{
                IMFActivate, IMFAttributes, IMFMediaSource, IMFSourceReader,
                MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID, MF_MT_DEFAULT_STRIDE,
                MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
                MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
                MFCreateAttributes, MFCreateMediaType, MFCreateSourceReaderFromMediaSource,
                MFEnumDeviceSources, MFMediaType_Video, MFVideoFormat_RGB32,
            },
            System::Com::CoTaskMemFree,
        };

        unsafe {
            let mut attrs: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attrs, 1).context("MFCreateAttributes")?;
            let attrs = attrs.context("MFCreateAttributes returned null")?;
            attrs
                .SetGUID(
                    &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                    &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
                )
                .context("SetGUID VIDCAP")?;

            let mut ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            MFEnumDeviceSources(&attrs, &mut ptr, &mut count)
                .context("Не удалось получить список камер")?;

            let mut first: Option<IMFActivate> = None;
            if !ptr.is_null() {
                let slice = std::slice::from_raw_parts_mut(ptr, count as usize);
                if let Some(slot) = slice.first_mut() {
                    first = slot.take();
                }
                for slot in slice.iter_mut().skip(1) {
                    let _ = slot.take();
                }
                CoTaskMemFree(Some(ptr as *const _));
            }
            let activate = first.ok_or_else(|| anyhow!("Камера не найдена"))?;
            let source: IMFMediaSource = activate
                .ActivateObject()
                .context("Камера занята другим приложением или недоступна")?;

            let mut reader_attrs: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut reader_attrs, 1).context("MFCreateAttributes reader")?;
            let reader_attrs = reader_attrs.context("reader_attrs null")?;
            let _ = reader_attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1);

            let reader: IMFSourceReader =
                MFCreateSourceReaderFromMediaSource(&source, Some(&reader_attrs))
                    .context("Не удалось открыть поток камеры")?;

            let stream_idx = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
            let mt = MFCreateMediaType().context("MFCreateMediaType")?;
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
            reader
                .SetCurrentMediaType(stream_idx, None, &mt)
                .context("Камера не поддерживает вывод видео")?;

            let cur_mt = reader
                .GetCurrentMediaType(stream_idx)
                .context("GetCurrentMediaType")?;
            let packed = cur_mt.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or((1280u64 << 32) | 720u64);
            let width = ((packed >> 32) as u32).max(2);
            let height = ((packed & 0xFFFF_FFFF) as u32).max(2);
            let stride = cur_mt
                .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                .map(|v| v as i32)
                .unwrap_or((width as i32) * 4);

            Ok(Self {
                source,
                reader,
                width,
                height,
                stride,
                scratch: Vec::new(),
            })
        }
    }

    unsafe fn grab(&mut self, nv12_buf: &mut [u8], out_w: usize, out_h: usize) -> Result<bool> {
        use windows::Win32::Media::MediaFoundation::{
            IMFSample, MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_SOURCE_READERF_ENDOFSTREAM,
            MF_SOURCE_READERF_ERROR,
        };
        unsafe {
            let mut flags = 0u32;
            let mut sample: Option<IMFSample> = None;
            self.reader
                .ReadSample(
                    MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                    0,
                    None,
                    Some(&mut flags),
                    None,
                    Some(&mut sample),
                )
                .context("Ошибка чтения кадра камеры")?;

            if (flags & (MF_SOURCE_READERF_ERROR.0 as u32 | MF_SOURCE_READERF_ENDOFSTREAM.0 as u32))
                != 0
            {
                return Err(anyhow!("Камера отключена"));
            }

            let Some(sample) = sample else {
                return Ok(false);
            };
            let buf = sample.ConvertToContiguousBuffer()?;
            let mut data_ptr: *mut u8 = std::ptr::null_mut();
            let mut cur_len = 0u32;
            buf.Lock(&mut data_ptr, None, Some(&mut cur_len))?;
            let res = (|| -> bool {
                if data_ptr.is_null() {
                    return false;
                }
                let abs_stride = self.stride.unsigned_abs() as usize;
                let row_bytes = (self.width as usize) * 4;
                if abs_stride < row_bytes {
                    return false;
                }
                let needed = abs_stride * (self.height as usize);
                if (cur_len as usize) < needed {
                    return false;
                }
                let raw = std::slice::from_raw_parts(data_ptr, needed);
                if self.stride < 0 {
                    // Bottom-up RGB32: flip rows into scratch buffer.
                    let h = self.height as usize;
                    if self.scratch.len() != h * row_bytes {
                        self.scratch.resize(h * row_bytes, 0);
                    }
                    for y in 0..h {
                        let src_off = (h - 1 - y) * abs_stride;
                        let dst_off = y * row_bytes;
                        self.scratch[dst_off..dst_off + row_bytes]
                            .copy_from_slice(&raw[src_off..src_off + row_bytes]);
                    }
                    bgra_to_nv12(
                        &self.scratch,
                        row_bytes,
                        self.width as usize,
                        self.height as usize,
                        nv12_buf,
                        out_w,
                        out_h,
                    );
                } else {
                    bgra_to_nv12(
                        raw,
                        abs_stride,
                        self.width as usize,
                        self.height as usize,
                        nv12_buf,
                        out_w,
                        out_h,
                    );
                }
                true
            })();
            let _ = buf.Unlock();
            Ok(res)
        }
    }
}

impl Drop for CameraCapture {
    fn drop(&mut self) {
        unsafe {
            let _ = self.source.Shutdown();
        }
    }
}

fn resolve_source_size(source_id: &str) -> Result<(u32, u32)> {
    if source_id.starts_with("camera") {
        return Ok((1280, 720));
    }
    if let Some(rest) = source_id.strip_prefix("window:") {
        let raw: usize = rest.parse().context("Неверный ID окна")?;
        use windows::Win32::{
            Foundation::{HWND, RECT},
            UI::WindowsAndMessaging::{GetWindowRect, IsWindow},
        };
        let hwnd = HWND(raw as *mut _);
        unsafe {
            if !IsWindow(Some(hwnd)).as_bool() {
                return Err(anyhow!("Выбранное окно уже закрыто"));
            }
            let mut rect = RECT::default();
            GetWindowRect(hwnd, &mut rect).context("Не удалось получить размер окна")?;
            let w = (rect.right - rect.left).max(320) as u32;
            let h = (rect.bottom - rect.top).max(180) as u32;
            return Ok((w, h));
        }
    }
    let idx: u32 = source_id
        .strip_prefix("screen:")
        .and_then(|s| s.parse().ok())
        .context("Неверный ID экрана")?;
    let monitors = enumerate_monitors();
    let m = monitors.iter().find(|m| m.idx == idx).context("Выбранный экран недоступен")?;
    Ok((m.width.max(320) as u32, m.height.max(180) as u32))
}

/// Scales `(src_w, src_h)` to fit within `(max_w, max_h)` with even H.264-compatible dimensions.
pub fn fit_bounds(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 {
        return (max_w & !1, max_h & !1);
    }
    let scale = (max_w as f64 / src_w as f64)
        .min(max_h as f64 / src_h as f64)
        .min(1.0);
    let w = (((src_w as f64 * scale).round() as u32) & !1).max(320);
    let h = (((src_h as f64 * scale).round() as u32) & !1).max(180);
    (w, h)
}

/// Scales `(src_w, src_h)` to fit within 1920x1080 while preserving aspect ratio and even dimensions.
#[allow(dead_code)]
pub fn fit_1080p(src_w: u32, src_h: u32) -> (u32, u32) {
    fit_bounds(src_w, src_h, TARGET_MAX_W, TARGET_MAX_H)
}

/// Converts BGRA desktop/window image into NV12 (BT.709) at `(dst_w, dst_h)`.
/// Uses a division-free fast path for 1:1 native captures and precomputed index tables
/// when downscaling, with 2×2 chroma averaging for sharper small text & game UI.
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

    if src_w == dst_w && src_h == dst_h {
        let mut dy = 0usize;
        while dy + 1 < dst_h {
            let s0 = dy * src_pitch;
            let s1 = s0 + src_pitch;
            let y0 = dy * dst_w;
            let y1 = y0 + dst_w;
            let uv_row = (dy >> 1) * dst_w;
            let mut dx = 0usize;
            while dx + 1 < dst_w {
                let p00 = s0 + (dx << 2);
                let p01 = p00 + 4;
                let p10 = s1 + (dx << 2);
                let p11 = p10 + 4;

                let b00 = src[p00] as i32;
                let g00 = src[p00 + 1] as i32;
                let r00 = src[p00 + 2] as i32;

                let b01 = src[p01] as i32;
                let g01 = src[p01 + 1] as i32;
                let r01 = src[p01 + 2] as i32;

                let b10 = src[p10] as i32;
                let g10 = src[p10 + 1] as i32;
                let r10 = src[p10 + 2] as i32;

                let b11 = src[p11] as i32;
                let g11 = src[p11 + 1] as i32;
                let r11 = src[p11 + 2] as i32;

                y_plane[y0 + dx] = (((47 * r00 + 157 * g00 + 16 * b00 + 128) >> 8) + 16).clamp(16, 235) as u8;
                y_plane[y0 + dx + 1] = (((47 * r01 + 157 * g01 + 16 * b01 + 128) >> 8) + 16).clamp(16, 235) as u8;
                y_plane[y1 + dx] = (((47 * r10 + 157 * g10 + 16 * b10 + 128) >> 8) + 16).clamp(16, 235) as u8;
                y_plane[y1 + dx + 1] = (((47 * r11 + 157 * g11 + 16 * b11 + 128) >> 8) + 16).clamp(16, 235) as u8;

                let r = (r00 + r01 + r10 + r11 + 2) >> 2;
                let g = (g00 + g01 + g10 + g11 + 2) >> 2;
                let b = (b00 + b01 + b10 + b11 + 2) >> 2;
                uv_plane[uv_row + dx] = (((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128).clamp(16, 240) as u8;
                uv_plane[uv_row + dx + 1] = (((112 * r - 102 * g - 10 * b + 128) >> 8) + 128).clamp(16, 240) as u8;

                dx += 2;
            }
            dy += 2;
        }
        return;
    }

    // Fast 8-bit fixed-point bilinear downscale: eliminates pixelated aliasing on 1080p->720p
    // and 1440p->1080p game streams while keeping CPU overhead tiny.
    let max_sx = src_w.saturating_sub(1);
    let max_sy = src_h.saturating_sub(1);
    let x_lut: Vec<(usize, usize, i32)> = (0..dst_w)
        .map(|dx| {
            let num = ((dx as u64 * 2 + 1) * src_w as u64)
                .saturating_sub(dst_w as u64)
                .saturating_mul(128)
                / dst_w as u64;
            let x0 = ((num >> 8) as usize).min(max_sx);
            let x1 = (x0 + 1).min(max_sx);
            let wx = if x0 == x1 { 0 } else { (num & 0xFF) as i32 };
            (x0 * 4, x1 * 4, wx)
        })
        .collect();
    let y_lut: Vec<(usize, usize, i32)> = (0..dst_h)
        .map(|dy| {
            let num = ((dy as u64 * 2 + 1) * src_h as u64)
                .saturating_sub(dst_h as u64)
                .saturating_mul(128)
                / dst_h as u64;
            let y0 = ((num >> 8) as usize).min(max_sy);
            let y1 = (y0 + 1).min(max_sy);
            let wy = if y0 == y1 { 0 } else { (num & 0xFF) as i32 };
            (y0 * src_pitch, y1 * src_pitch, wy)
        })
        .collect();

    #[inline(always)]
    fn sample_bilinear(
        src: &[u8],
        r0: usize,
        r1: usize,
        wy: i32,
        x0: usize,
        x1: usize,
        wx: i32,
    ) -> (i32, i32, i32) {
        let iwx = 256 - wx;
        let iwy = 256 - wy;
        let w00 = iwx * iwy;
        let w01 = wx * iwy;
        let w10 = iwx * wy;
        let w11 = wx * wy;
        let p00 = r0 + x0;
        let p01 = r0 + x1;
        let p10 = r1 + x0;
        let p11 = r1 + x1;
        let b = (src[p00] as i32 * w00
            + src[p01] as i32 * w01
            + src[p10] as i32 * w10
            + src[p11] as i32 * w11
            + 32768)
            >> 16;
        let g = (src[p00 + 1] as i32 * w00
            + src[p01 + 1] as i32 * w01
            + src[p10 + 1] as i32 * w10
            + src[p11 + 1] as i32 * w11
            + 32768)
            >> 16;
        let r = (src[p00 + 2] as i32 * w00
            + src[p01 + 2] as i32 * w01
            + src[p10 + 2] as i32 * w10
            + src[p11 + 2] as i32 * w11
            + 32768)
            >> 16;
        (r, g, b)
    }

    let mut dy = 0usize;
    while dy + 1 < dst_h {
        let (r0a, r1a, wya) = y_lut[dy];
        let (r0b, r1b, wyb) = y_lut[dy + 1];
        let y0 = dy * dst_w;
        let y1 = y0 + dst_w;
        let uv_row = (dy >> 1) * dst_w;
        let mut dx = 0usize;
        while dx + 1 < dst_w {
            let (xa0, xa1, wxa) = x_lut[dx];
            let (xb0, xb1, wxb) = x_lut[dx + 1];

            let (r00, g00, b00) = sample_bilinear(src, r0a, r1a, wya, xa0, xa1, wxa);
            let (r01, g01, b01) = sample_bilinear(src, r0a, r1a, wya, xb0, xb1, wxb);
            let (r10, g10, b10) = sample_bilinear(src, r0b, r1b, wyb, xa0, xa1, wxa);
            let (r11, g11, b11) = sample_bilinear(src, r0b, r1b, wyb, xb0, xb1, wxb);

            y_plane[y0 + dx] = (((47 * r00 + 157 * g00 + 16 * b00 + 128) >> 8) + 16).clamp(16, 235) as u8;
            y_plane[y0 + dx + 1] = (((47 * r01 + 157 * g01 + 16 * b01 + 128) >> 8) + 16).clamp(16, 235) as u8;
            y_plane[y1 + dx] = (((47 * r10 + 157 * g10 + 16 * b10 + 128) >> 8) + 16).clamp(16, 235) as u8;
            y_plane[y1 + dx + 1] = (((47 * r11 + 157 * g11 + 16 * b11 + 128) >> 8) + 16).clamp(16, 235) as u8;

            let r = (r00 + r01 + r10 + r11 + 2) >> 2;
            let g = (g00 + g01 + g10 + g11 + 2) >> 2;
            let b = (b00 + b01 + b10 + b11 + 2) >> 2;
            uv_plane[uv_row + dx] = (((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128).clamp(16, 240) as u8;
            uv_plane[uv_row + dx + 1] = (((112 * r - 102 * g - 10 * b + 128) >> 8) + 128).clamp(16, 240) as u8;

            dx += 2;
        }
        dy += 2;
    }
}

/* ------------------------------------------- Annex-B NAL helpers */

struct NalSpan {
    start_code_pos: usize,
    end: usize,
    nal_type: u8,
}

fn parse_annex_b_nals(data: &[u8]) -> Vec<NalSpan> {
    let mut starts: Vec<(usize, usize)> = Vec::new();
    let mut i = 0usize;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                starts.push((i, i + 3));
                i += 3;
                continue;
            } else if i + 4 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }
    let mut out = Vec::with_capacity(starts.len());
    for (idx, &(sc, nal)) in starts.iter().enumerate() {
        let end = starts.get(idx + 1).map(|&(s, _)| s).unwrap_or(data.len());
        if nal < end {
            out.push(NalSpan {
                start_code_pos: sc,
                end,
                nal_type: data[nal] & 0x1F,
            });
        }
    }
    out
}

/// Scans Annex-B NAL units for IDR (type 5) or SPS (type 7) to flag keyframes.
#[allow(dead_code)]
pub fn is_h264_keyframe(data: &[u8]) -> bool {
    parse_annex_b_nals(data)
        .iter()
        .any(|n| n.nal_type == 5 || n.nal_type == 7)
}

/// Extracts SPS (7) + PPS (8) NALs (including start codes) if present.
fn extract_sps_pps(data: &[u8]) -> Option<Vec<u8>> {
    let nals = parse_annex_b_nals(data);
    let mut sps = None;
    let mut pps = None;
    for n in &nals {
        if n.nal_type == 7 {
            sps = Some(&data[n.start_code_pos..n.end]);
        } else if n.nal_type == 8 {
            pps = Some(&data[n.start_code_pos..n.end]);
        }
    }
    let (Some(s), Some(p)) = (sps, pps) else {
        return None;
    };
    let mut buf = Vec::with_capacity(s.len() + p.len());
    buf.extend_from_slice(s);
    buf.extend_from_slice(p);
    Some(buf)
}

/// Guarantees that every IDR keyframe begins with SPS + PPS so WebCodecs can decode immediately.
fn ensure_sps_pps_on_keyframe(frame: &[u8], cached_sps_pps: &mut Option<Vec<u8>>) -> (Vec<u8>, bool) {
    if let Some(params) = extract_sps_pps(frame) {
        *cached_sps_pps = Some(params);
    }
    let nals = parse_annex_b_nals(frame);
    let has_idr = nals.iter().any(|n| n.nal_type == 5);
    let has_sps = nals.iter().any(|n| n.nal_type == 7);
    if has_idr && !has_sps
        && let Some(params) = cached_sps_pps.as_ref()
    {
        let mut combined = Vec::with_capacity(params.len() + frame.len());
        combined.extend_from_slice(params);
        combined.extend_from_slice(frame);
        return (combined, true);
    }
    (frame.to_vec(), has_idr)
}

/* ------------------------------------------- GDI / PrintWindow Capture */

struct GdiCapture {
    mem_dc: windows::Win32::Graphics::Gdi::HDC,
    bitmap: windows::Win32::Graphics::Gdi::HBITMAP,
    old_obj: windows::Win32::Graphics::Gdi::HGDIOBJ,
    bits: *mut u8,
    width: i32,
    height: i32,
}

impl GdiCapture {
    fn new(width: i32, height: i32) -> Result<Self> {
        use windows::Win32::Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection,
            DIB_RGB_COLORS, DeleteDC, GetDC, ReleaseDC, SelectObject,
        };
        let width = width.max(2);
        let height = height.max(2);
        unsafe {
            let screen_dc = GetDC(None);
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            let _ = ReleaseDC(None, screen_dc);
            if mem_dc.is_invalid() {
                return Err(anyhow!("CreateCompatibleDC failed"));
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height, // top-down BGRA
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
            let bitmap = CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
                .map_err(|e| {
                    let _ = DeleteDC(mem_dc);
                    anyhow!("CreateDIBSection failed: {e}")
                })?;
            if bits.is_null() {
                let _ = windows::Win32::Graphics::Gdi::DeleteObject(bitmap.into());
                let _ = DeleteDC(mem_dc);
                return Err(anyhow!("CreateDIBSection returned null buffer"));
            }
            let old_obj = SelectObject(mem_dc, bitmap.into());
            Ok(Self {
                mem_dc,
                bitmap,
                old_obj,
                bits: bits as *mut u8,
                width,
                height,
            })
        }
    }

    fn capture_rect(&self, left: i32, top: i32) -> bool {
        use windows::Win32::Graphics::Gdi::{BitBlt, CAPTUREBLT, GdiFlush, GetDC, ReleaseDC, SRCCOPY};
        unsafe {
            let screen_dc = GetDC(None);
            let ok = BitBlt(
                self.mem_dc,
                0,
                0,
                self.width,
                self.height,
                Some(screen_dc),
                left,
                top,
                SRCCOPY | CAPTUREBLT,
            )
            .is_ok();
            let _ = ReleaseDC(None, screen_dc);
            if ok {
                let _ = GdiFlush();
            }
            ok
        }
    }

    fn capture_window(&self, hwnd: windows::Win32::Foundation::HWND) -> bool {
        use windows::Win32::{
            Graphics::Gdi::GdiFlush,
            Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow},
        };
        // Restrict compatibility capture to the selected window. A screen
        // rectangle at the same coordinates can contain a different app.
        unsafe {
            PrintWindow(hwnd, self.mem_dc, PRINT_WINDOW_FLAGS(2)).as_bool() && GdiFlush().as_bool()
        }
    }

    fn as_slice(&self) -> &[u8] {
        unsafe {
            std::slice::from_raw_parts(
                self.bits as *const u8,
                (self.width as usize) * (self.height as usize) * 4,
            )
        }
    }
}

impl Drop for GdiCapture {
    fn drop(&mut self) {
        use windows::Win32::Graphics::Gdi::{DeleteDC, DeleteObject, SelectObject};
        unsafe {
            let _ = SelectObject(self.mem_dc, self.old_obj);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.mem_dc);
        }
    }
}

/* ------------------------------------------- Media Foundation H.264 Encoder */

struct EncodedFrame {
    data: Vec<u8>,
    keyframe: bool,
    // Output may arrive one or two capture ticks after its input.
    timestamp_ms: Option<u64>,
}

struct HardwareEvents {
    source: windows::Win32::Media::MediaFoundation::IMFMediaEventGenerator,
    input_slots: usize,
    in_flight: usize,
    waiting_since: Option<Instant>,
    retry: bool,
}

struct H264Encoder {
    hardware: Option<HardwareEvents>,
    mft: windows::Win32::Media::MediaFoundation::IMFTransform,
    out_w: u32,
    out_h: u32,
    fps: u32,
    target_bitrate: u32,
    alloc_output: bool,
    out_buf_size: u32,
    cached_sps_pps: Option<Vec<u8>>,
}

impl H264Encoder {
    unsafe fn new(out_w: u32, out_h: u32, fps: u32) -> Result<Self> {
        unsafe {
            Self::open(out_w, out_h, fps, true)
                .or_else(|_| Self::open(out_w, out_h, fps, false))
        }
    }

    unsafe fn open(out_w: u32, out_h: u32, fps: u32, hardware: bool) -> Result<Self> {
        use windows::core::Interface;
        use windows::Win32::{
            Media::MediaFoundation::{
                IMFActivate, IMFMediaType, IMFTransform, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE,
                MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE,
                MF_MT_SUBTYPE, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_SORTANDFILTER,
                MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
                MF_LOW_LATENCY, MF_TRANSFORM_ASYNC_UNLOCK,
                MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_REGISTER_TYPE_INFO, MFCreateMediaType,
                MFTEnumEx, MFMediaType_Video, MFVideoFormat_H264, MFVideoFormat_NV12,
                MFVideoInterlace_Progressive,
            },
            System::Com::CoTaskMemFree,
        };

        let in_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let out_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };
        let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                (if hardware { MFT_ENUM_FLAG_HARDWARE } else { MFT_ENUM_FLAG_SYNCMFT })
                    | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&in_info),
                Some(&out_info),
                &mut activates,
                &mut count,
            )
            .context("MFTEnumEx H.264 failed")?;
        }
        let mut candidates: Vec<IMFTransform> = Vec::new();
        if count > 0 && !activates.is_null() {
            let slice = unsafe { std::slice::from_raw_parts_mut(activates, count as usize) };
            for act_slot in slice.iter_mut() {
                if let Some(act) = act_slot.take() {
                    if let Ok(mft) = unsafe { act.ActivateObject::<IMFTransform>() } {
                        candidates.push(mft);
                    }
                    drop(act);
                }
            }
            unsafe { CoTaskMemFree(Some(activates as *const _)) };
        }
        if candidates.is_empty() {
            return Err(anyhow!("В Windows не найден H.264 Media Foundation кодек"));
        }

        // High-clarity gaming bitrate with Peak-Constrained VBR + AIMD congestion adaptation.
        let bitrate = if out_h >= 1000 && fps >= 50 {
            12_000_000
        } else if out_h >= 1000 || fps >= 50 {
            8_000_000
        } else {
            5_500_000
        };
        let pack_u64 = |hi: u32, lo: u32| ((hi as u64) << 32) | (lo as u64);

        let mut last_err: Option<anyhow::Error> = None;
        for mft in candidates {
            let init_one = unsafe {
                (|| -> Result<Self> {
                    let events = if hardware {
                        let attrs = mft.GetAttributes()?;
                        attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                        let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
                        Some(HardwareEvents {
                            source: mft.cast()?,
                            input_slots: 0,
                            in_flight: 0,
                            waiting_since: None,
                            retry: false,
                        })
                    } else {
                        None
                    };
                    Self::configure_codec_api(&mft, fps, bitrate, hardware);

                    let out_type: IMFMediaType = MFCreateMediaType()?;
                    out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                    out_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
                    out_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
                    out_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                    out_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(out_w, out_h))?;
                    out_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))?;
                    // High profile (100, CABAC) yields ~20% sharper picture at the same bitrate;
                    // gracefully fall back to Main (77) and Baseline (66).
                    out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, 100)?;
                    if mft.SetOutputType(0, &out_type, 0).is_err() {
                        out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, 77)?;
                        if mft.SetOutputType(0, &out_type, 0).is_err() {
                            out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, 66)?;
                            mft.SetOutputType(0, &out_type, 0)
                                .context("H.264 SetOutputType failed")?;
                        }
                    }

                    let in_type: IMFMediaType = MFCreateMediaType()?;
                    in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                    in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
                    in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                    in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(out_w, out_h))?;
                    in_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))?;
                    mft.SetInputType(0, &in_type, 0)
                        .context("H.264 SetInputType(NV12) failed")?;

                    mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
                    mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

                    let info = mft.GetOutputStreamInfo(0)?;
                    let alloc_output = (info.dwFlags & 0x100) == 0;
                    Ok(Self {
                        hardware: events,
                        mft,
                        out_w,
                        out_h,
                        fps,
                        target_bitrate: bitrate,
                        alloc_output,
                        out_buf_size: info.cbSize.max(512 * 1024),
                        cached_sps_pps: None,
                    })
                })()
            };
            match init_one {
                Ok(enc) => return Ok(enc),
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("Не удалось инициализировать H.264 кодек")))
    }

    unsafe fn configure_codec_api(
        mft: &windows::Win32::Media::MediaFoundation::IMFTransform,
        fps: u32,
        bitrate: u32,
        hardware: bool,
    ) {
        use windows::Win32::Media::MediaFoundation::{
            CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonMaxBitRate,
            CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonQuality,
            CODECAPI_AVEncCommonQualityVsSpeed, CODECAPI_AVEncCommonRateControlMode,
            CODECAPI_AVEncH264CABACEnable, CODECAPI_AVEncMPVDefaultBPictureCount,
            CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncNumWorkerThreads, CODECAPI_AVEncVideoMaxQP,
            CODECAPI_AVLowLatencyMode, ICodecAPI,
            eAVEncCommonRateControlMode_PeakConstrainedVBR,
        };
        use windows::Win32::System::Variant::VARIANT;
        use windows::core::Interface;
        if let Ok(api) = mft.cast::<ICodecAPI>() {
            // Keep AVLowLatencyMode=true (0-frame lookahead), while PeakConstrainedVBR (1.5x peak)
            // + MaxQP=28 + Quality=85 + 1s VBV + CABAC preserve crisp text/motion clarity without
            // massive 2x bursts that stall poor connections.
            let low_lat = VARIANT::from(true);
            let _ = unsafe { api.SetValue(&CODECAPI_AVLowLatencyMode, &low_lat) };
            let zero_b = VARIANT::from(0u32);
            let _ = unsafe { api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &zero_b) };
            let gop = VARIANT::from(fps * 8);
            let _ = unsafe { api.SetValue(&CODECAPI_AVEncMPVGOPSize, &gop) };
            let cabac = VARIANT::from(true);
            let _ = unsafe { api.SetValue(&CODECAPI_AVEncH264CABACEnable, &cabac) };
            let rc = VARIANT::from(eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32);
            let _ = unsafe { api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &rc) };
            let mean_br = VARIANT::from(bitrate);
            let _ = unsafe { api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &mean_br) };
            let max_br = VARIANT::from((bitrate as u64 * 3 / 2).min(u32::MAX as u64) as u32);
            let _ = unsafe { api.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &max_br) };
            let vbv = VARIANT::from(bitrate);
            let _ = unsafe { api.SetValue(&CODECAPI_AVEncCommonBufferSize, &vbv) };
            let qual = VARIANT::from(85u32);
            let _ = unsafe { api.SetValue(&CODECAPI_AVEncCommonQuality, &qual) };
            let max_qp = VARIANT::from(28u32);
            let _ = unsafe { api.SetValue(&CODECAPI_AVEncVideoMaxQP, &max_qp) };
            if !hardware {
                // CPU software encoder needs 2-4 threads + fast preset (20) to actually sustain
                // 60 FPS at 1080p while still leaving plenty of cores free for games.
                let cores = std::thread::available_parallelism()
                    .map(|n| n.get() as u32)
                    .unwrap_or(4);
                let workers = VARIANT::from((cores / 2).clamp(2, 4));
                let _ = unsafe { api.SetValue(&CODECAPI_AVEncNumWorkerThreads, &workers) };
                let qvs = VARIANT::from(20u32);
                let _ = unsafe { api.SetValue(&CODECAPI_AVEncCommonQualityVsSpeed, &qvs) };
            } else {
                let qvs = VARIANT::from(30u32);
                let _ = unsafe { api.SetValue(&CODECAPI_AVEncCommonQualityVsSpeed, &qvs) };
            }
        }
    }

    unsafe fn set_bitrate(&self, bitrate: u32) {
        use windows::Win32::Media::MediaFoundation::{
            CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonMaxBitRate,
            CODECAPI_AVEncCommonMeanBitRate, ICodecAPI,
        };
        use windows::Win32::System::Variant::VARIANT;
        use windows::core::Interface;
        if let Ok(api) = self.mft.cast::<ICodecAPI>() {
            let mean_br = VARIANT::from(bitrate);
            let _ = unsafe { api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &mean_br) };
            let max_br = VARIANT::from((bitrate as u64 * 3 / 2).min(u32::MAX as u64) as u32);
            let _ = unsafe { api.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &max_br) };
            let vbv = VARIANT::from(bitrate);
            let _ = unsafe { api.SetValue(&CODECAPI_AVEncCommonBufferSize, &vbv) };
        }
    }

    unsafe fn force_idr(&self) {
        use windows::Win32::Media::MediaFoundation::{CODECAPI_AVEncVideoForceKeyFrame, ICodecAPI};
        use windows::Win32::System::Variant::VARIANT;
        use windows::core::Interface;
        if let Ok(api) = self.mft.cast::<ICodecAPI>() {
            let one = VARIANT::from(1u32);
            let _ = unsafe { api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &one) };
        }
    }

    /// Drain ready events once per capture tick. Never wait for the GPU or
    /// queue more than two frames. Static desktops still drain their final frame.
    fn poll_hardware(&mut self) -> Result<Vec<EncodedFrame>> {
        use windows::Win32::Media::MediaFoundation::{
            METransformHaveOutput, METransformNeedInput, MF_E_NO_EVENTS_AVAILABLE, MF_EVENT_FLAG_NO_WAIT,
        };
        let mut packets = Vec::new();
        for _ in 0..16 {
            let hw = self.hardware.as_mut().unwrap();
            let event = match unsafe { hw.source.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => event,
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                Err(e) => return Err(e.into()),
            };
            unsafe { event.GetStatus()?.ok()? };
            let kind = unsafe { event.GetType()? } as i32;
            if kind == METransformNeedInput.0 {
                hw.input_slots += 1;
            } else if kind == METransformHaveOutput.0 {
                hw.in_flight = hw.in_flight.saturating_sub(1);
                hw.waiting_since = (hw.in_flight > 0).then(Instant::now);
                for packet in self.collect_output()? {
                    if self.cached_sps_pps.is_none() {
                        return Err(anyhow!("Hardware encoder returned no Annex-B parameter sets"));
                    }
                    packets.push(packet);
                }
            }
        }
        Ok(packets)
    }

    unsafe fn encode_nv12(
        &mut self,
        nv12: &[u8],
        ts_ms: u64,
        force_idr: bool,
        overlay: impl FnOnce(&mut [u8]),
    ) -> Result<Vec<EncodedFrame>> {
        use windows::Win32::Media::MediaFoundation::{
            IMFSample, MF_E_NOTACCEPTING, MFCreateMemoryBuffer, MFCreateSample,
        };

        let frame_duration_100ns = 10_000_000i64 / self.fps as i64;
        let mut out = Vec::new();
        if self.hardware.is_some() {
            out = self.poll_hardware()?;
            let hw = self.hardware.as_mut().unwrap();
            if hw.waiting_since.is_some_and(|t| t.elapsed() > Duration::from_millis(500)) {
                return Err(anyhow!("Hardware encoder stalled"));
            }
            if nv12.is_empty() {
                return Ok(out);
            }
            hw.waiting_since.get_or_insert_with(Instant::now);
            hw.retry = hw.input_slots == 0 || hw.in_flight >= 3;
            if hw.retry {
                return Ok(out);
            }
            hw.input_slots -= 1;
            hw.in_flight += 1;
        }
        unsafe {
            if force_idr {
                self.force_idr();
            }
            let sample: IMFSample = MFCreateSample()?;
            let mem = MFCreateMemoryBuffer(nv12.len() as u32)?;
            let mut dst_ptr = std::ptr::null_mut();
            mem.Lock(&mut dst_ptr, None, None)?;
            std::ptr::copy_nonoverlapping(nv12.as_ptr(), dst_ptr, nv12.len());
            // Composite directly in the encoder sample. Keep the clean desktop
            // for pointer-only frames without another full NV12 copy.
            overlay(std::slice::from_raw_parts_mut(dst_ptr, nv12.len()));
            mem.Unlock()?;
            mem.SetCurrentLength(nv12.len() as u32)?;
            sample.AddBuffer(&mem)?;
            sample.SetSampleTime((ts_ms as i64) * 10_000)?;
            sample.SetSampleDuration(frame_duration_100ns)?;

            if self.hardware.is_some() {
                self.mft.ProcessInput(0, &sample, 0)?;
                out.extend(self.poll_hardware()?);
                return Ok(out);
            }
            // MF_E_NOTACCEPTING means an output sample is still pending. Drain
            // it and retry instead of failing every following frame forever.
            let mut attempts = 0;
            loop {
                match self.mft.ProcessInput(0, &sample, 0) {
                    Ok(()) => break,
                    Err(e) if e.code() == MF_E_NOTACCEPTING && attempts < 2 => {
                        attempts += 1;
                        out.extend(self.collect_output()?);
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            out.extend(self.collect_output()?);
            Ok(out)
        }
    }

    fn collect_output(&mut self) -> Result<Vec<EncodedFrame>> {
        use windows::Win32::Media::MediaFoundation::{
            MF_E_BUFFERTOOSMALL, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
            MFT_OUTPUT_DATA_BUFFER, MFCreateMemoryBuffer, MFCreateSample,
        };

        let mut out = Vec::new();
        let mut retries = 0u32;
        unsafe {
            loop {
                let out_sample = if self.alloc_output {
                    let s = MFCreateSample()?;
                    let b = MFCreateMemoryBuffer(self.out_buf_size)?;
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
                let hr = self.mft.ProcessOutput(0, &mut out_bufs, &mut status);
                let [out_buf] = out_bufs;
                let got_sample = std::mem::ManuallyDrop::into_inner(out_buf.pSample);
                let _ = std::mem::ManuallyDrop::into_inner(out_buf.pEvents);
                match hr {
                    Ok(()) => {
                        retries = 0;
                        if let Some(s) = got_sample
                            && let Ok(buf) = s.ConvertToContiguousBuffer()
                        {
                            let mut ptr = std::ptr::null_mut();
                            let mut cur_len = 0u32;
                            if buf.Lock(&mut ptr, None, Some(&mut cur_len)).is_ok() {
                                if cur_len > 0 && !ptr.is_null() {
                                    let slice = std::slice::from_raw_parts(ptr as *const u8, cur_len as usize);
                                    let (data, is_kf) = ensure_sps_pps_on_keyframe(
                                        slice,
                                        &mut self.cached_sps_pps,
                                    );
                                    let timestamp_ms = s.GetSampleTime().ok()
                                        .and_then(|t| u64::try_from(t).ok())
                                        .map(|t| t / 10_000);
                                    out.push(EncodedFrame { data, keyframe: is_kf, timestamp_ms });
                                }
                                let _ = buf.Unlock();
                            }
                        }
                        if self.hardware.is_some() {
                            break; // Exactly one ProcessOutput per HaveOutput event.
                        }
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE && retries < 2 => {
                        retries += 1;
                        if let Ok(new_type) = self.mft.GetOutputAvailableType(0, 0) {
                            let _ = self.mft.SetOutputType(0, &new_type, 0);
                        }
                        if let Ok(info) = self.mft.GetOutputStreamInfo(0) {
                            self.alloc_output = (info.dwFlags & 0x100) == 0;
                            self.out_buf_size = info.cbSize.max(self.out_buf_size);
                        }
                    }
                    Err(e) if e.code() == MF_E_BUFFERTOOSMALL && retries < 2 => {
                        retries += 1;
                        self.out_buf_size = self.out_buf_size.saturating_mul(2).min(4 * 1024 * 1024);
                    }
                    Err(e) => return Err(e.into()),
                }
            }
        }
        Ok(out)
    }
}

impl Drop for H264Encoder {
    fn drop(&mut self) {
        use windows::Win32::Media::MediaFoundation::{
            MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_END_STREAMING,
        };
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            use windows::core::Interface;
            if let Ok(shutdown) = self.mft.cast::<windows::Win32::Media::MediaFoundation::IMFShutdown>() {
                let _ = shutdown.Shutdown();
            }
        }
    }
}

/* ------------------------------------------- Main Capture + Encode Loop */

/// Keep a steady cadence without spinning. Compensate for small sleep overruns
/// but never run a burst of catch-up frames after a long render stall.
struct FramePacer {
    next: Instant,
    timer: bool,
}

impl FramePacer {
    fn new() -> Self {
        Self {
            next: Instant::now(),
            timer: unsafe { windows_sys::Win32::Media::timeBeginPeriod(1) } == 0,
        }
    }

    fn wait(&mut self, fps: u32, running: &AtomicBool) {
        let step = Duration::from_nanos(1_000_000_000 / fps.max(1) as u64);
        let now = Instant::now();
        self.next += step;
        // Never burst catch-up frames after a long stall (> 2 frames behind),
        // but preserve exact phase across small sub-millisecond jitter so 60 FPS stays 60.0 FPS.
        if self.next + step * 2 < now {
            self.next = now;
            return;
        }
        while running.load(Ordering::Relaxed) {
            let cur = Instant::now();
            if cur >= self.next {
                break;
            }
            let rem = self.next - cur;
            if rem > Duration::from_millis(2) {
                thread::park_timeout(rem - Duration::from_millis(1));
            } else {
                std::hint::spin_loop();
            }
        }
    }
}

impl Drop for FramePacer {
    fn drop(&mut self) {
        if self.timer {
            unsafe { windows_sys::Win32::Media::timeEndPeriod(1) };
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_share_loop(
    mesh: Arc<PeerMesh>,
    bridge: Arc<ScreenBridge>,
    call_hash: u32,
    self_stream_id: u64,
    source_id: String,
    show_cursor: bool,
    out_w: u32,
    out_h: u32,
    fps: u32,
    running: Arc<AtomicBool>,
    force_keyframe: Arc<AtomicBool>,
    preview_enabled: Arc<AtomicBool>,
    viewers: Arc<Mutex<Vec<[u8; 32]>>>,
    init_tx: mpsc::Sender<Result<()>>,
) {
    use windows::Win32::{
        Foundation::{HWND, RECT},
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0},
            Direct3D11::{
                D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
                D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
                ID3D11Texture2D,
            },
            Dxgi::{
                Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB},
                CreateDXGIFactory1, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
                IDXGIAdapter, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
            },
        },
        Media::MediaFoundation::{MF_VERSION, MFShutdown, MFStartup, MFSTARTUP_NOSOCKET},
        System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
        UI::WindowsAndMessaging::{GetWindowRect, IsIconic, IsWindow},
    };
    use windows::core::Interface;

    unsafe {
        let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let mf_ok = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).is_ok();
        if !mf_ok {
            let _ = init_tx.send(Err(anyhow!("MFStartup failed")));
            if com_ok {
                CoUninitialize();
            }
            return;
        }

        let mut encoder = match H264Encoder::new(out_w, out_h, fps) {
            Ok(enc) => enc,
            Err(e) => {
                let _ = init_tx.send(Err(e));
                let _ = MFShutdown();
                if com_ok {
                    CoUninitialize();
                }
                return;
            }
        };

        // Determine capture mode: webcam, monitor (DXGI + GDI fallback), or window (WGC).
        let is_camera = source_id.starts_with("camera");
        let mut camera = if is_camera {
            match CameraCapture::open() {
                Ok(cam) => Some(cam),
                Err(e) => {
                    let _ = init_tx.send(Err(e));
                    drop(encoder);
                    let _ = MFShutdown();
                    if com_ok {
                        CoUninitialize();
                    }
                    return;
                }
            }
        } else {
            None
        };

        let window_hwnd: Option<HWND> = if is_camera {
            None
        } else {
            source_id
                .strip_prefix("window:")
                .and_then(|s| s.parse::<usize>().ok())
                .map(|raw| HWND(raw as *mut _))
        };

        let monitor_info: Option<MonitorInfo> = if !is_camera && window_hwnd.is_none() {
            let idx: u32 = source_id
                .strip_prefix("screen:")
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            let list = enumerate_monitors();
            list.iter()
                .find(|m| m.idx == idx)
                .copied()
        } else {
            None
        };

        if !is_camera && window_hwnd.is_none() && monitor_info.is_none() {
            let _ = init_tx.send(Err(anyhow!("Выбранный экран недоступен")));
            drop(encoder);
            let _ = MFShutdown();
            if com_ok { CoUninitialize(); }
            return;
        }

        // Keep capture/encode slightly below foreground games so mouse input never stutters,
        // without dropping all the way to LOWEST where Windows starves 60 FPS pacing.
        // platform: windows
        let _ = windows::Win32::System::Threading::SetThreadPriority(
            windows::Win32::System::Threading::GetCurrentThread(),
            windows::Win32::System::Threading::THREAD_PRIORITY_BELOW_NORMAL,
        );

        // WGC reads the compositor's window surface, without sending WM_PRINT
        // to the game on its input thread. It already draws the cursor.
        let mut window_capture = window_hwnd.and_then(|hwnd| {
            capture::GraphicsCapture::window(hwnd, (out_w, out_h), fps, show_cursor).ok()
        });
        // On systems that composite the cursor into a desktop frame, only
        // Graphics Capture can explicitly exclude the system cursor.
        let mut monitor_capture = monitor_info.filter(|_| !show_cursor).and_then(|mon| {
            capture::GraphicsCapture::monitor_without_cursor(mon.hmon, (out_w, out_h), fps).ok()
        });
        struct DxgiState {
            pointer: pointer::Pointer,
            dupl: IDXGIOutputDuplication,
            reader: capture::Readback,
        }
        fn create_dxgi(mon: MonitorInfo, dst: (u32, u32)) -> Option<DxgiState> {
            (|| -> Result<DxgiState> {
                unsafe {
                    // Enumerate all DXGI adapters (supports hybrid/Optimus & multi-GPU rigs)
                    // to match the exact HMONITOR and create the D3D11 device on its owning GPU.
                    let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
                    let mut matched: Option<(IDXGIAdapter, IDXGIOutput1)> = None;
                    let mut ad_idx = 0u32;
                    while let Ok(adapter1) = factory.EnumAdapters1(ad_idx) {
                        let mut out_idx = 0u32;
                        while let Ok(out) = adapter1.EnumOutputs(out_idx) {
                            if let Ok(desc) = out.GetDesc()
                                && (desc.Monitor.0 as isize) == mon.hmon
                                && let Ok(out1) = out.cast::<IDXGIOutput1>()
                            {
                                let base: IDXGIAdapter = adapter1.cast()?;
                                matched = Some((base, out1));
                                break;
                            }
                            out_idx += 1;
                        }
                        if matched.is_some() {
                            break;
                        }
                        ad_idx += 1;
                    }
                    let (adapter, output1) =
                        matched.context("DXGI output for monitor not found")?;
                    let mut device: Option<ID3D11Device> = None;
                    let mut context: Option<ID3D11DeviceContext> = None;
                    D3D11CreateDevice(
                        Some(&adapter),
                        D3D_DRIVER_TYPE_UNKNOWN,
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
                    let dupl = output1.DuplicateOutput(&device)?;
                    Ok(DxgiState {
                        pointer: pointer::Pointer::default(),
                        dupl,
                        reader: capture::Readback::new(device, context, dst),
                    })
                }
            })()
            .ok()
        }
        let mut dxgi = monitor_info.filter(|_| monitor_capture.is_none())
            .and_then(|m| create_dxgi(m, (out_w, out_h)));
        let mut hdr_fallback = false;
        // DXGI can be lost on UAC, resolution changes and driver resets. Retry
        // instead of degrading to the slow GDI path for the rest of the share.
        let mut dxgi_retry_at = Instant::now() + Duration::from_secs(2);

        // Signal successful init to caller.
        let _ = init_tx.send(Ok(()));

        let nv12_size = (out_w as usize) * (out_h as usize) * 3 / 2;
        let mut nv12_buf = vec![0u8; nv12_size];
        let mut cursor_dirty = false;
        let mut cursor_tick = Instant::now() - Duration::from_secs(1);
        let mut cursor = pointer::Pointer::default();
        let mut cap_size = (out_w as i32, out_h as i32);
        let mut gdi: Option<GdiCapture> = None;
        let mut have_frame = false;
        let started = Instant::now();
        let mut last_kf_at = Instant::now() - Duration::from_secs(10);
        let mut last_kf_request = last_kf_at;
        let mut last_congestion_at = Instant::now() - Duration::from_secs(10);
        let mut last_adapt_at = Instant::now();
        let mut congested_ticks = 0u32;
        let target_bitrate = encoder.target_bitrate;
        let mut cur_bitrate = target_bitrate;
        let mut cloud_only_mode = false;
        let min_bitrate: u32 = if out_h >= 1000 && fps >= 50 {
            3_500_000
        } else if out_h >= 1000 || fps >= 50 {
            2_500_000
        } else {
            2_000_000
        };
        let mut frame_id = 0u32;
        let mut encode_errors = 0u32;

        let mut pacer = FramePacer::new();
        while running.load(Ordering::Relaxed) {
            let mut captured_new = false;

            if let Some(ref mut cam) = camera {
                match cam.grab(&mut nv12_buf, out_w as usize, out_h as usize) {
                    Ok(true) => {
                        captured_new = true;
                        have_frame = true;
                    }
                    Ok(false) => {}
                    Err(_) => break,
                }
            } else if let Some(hwnd) = window_hwnd {
                if !IsWindow(Some(hwnd)).as_bool() {
                    break;
                }
                if !IsIconic(hwnd).as_bool() && let Some(wgc) = &mut window_capture {
                    match wgc.grab(&mut nv12_buf) {
                        Ok(true) => {
                            captured_new = true;
                            have_frame = true;
                        }
                        Ok(false) => {}
                        Err(_) => window_capture = None,
                    }
                }
                if !IsIconic(hwnd).as_bool() && window_capture.is_none() {
                    let mut rect = RECT::default();
                    if GetWindowRect(hwnd, &mut rect).is_ok() {
                        let w = (rect.right - rect.left).max(2);
                        let h = (rect.bottom - rect.top).max(2);
                        if gdi
                            .as_ref()
                            .is_none_or(|g| g.width != w || g.height != h)
                        {
                            gdi = GdiCapture::new(w, h).ok();
                        }
                        if let Some(ref g) = gdi
                            && g.capture_window(hwnd)
                        {
                            bgra_to_nv12(
                                g.as_slice(),
                                (g.width as usize) * 4,
                                g.width as usize,
                                g.height as usize,
                                &mut nv12_buf,
                                out_w as usize,
                                out_h as usize,
                            );
                            captured_new = true;
                            have_frame = true;
                        }
                    }
                }
            } else if let Some(cap) = &mut monitor_capture {
                match cap.grab(&mut nv12_buf) {
                    Ok(true) => {
                        captured_new = true;
                        have_frame = true;
                    }
                    Ok(false) => {}
                    Err(_) => {
                        monitor_capture = None;
                        dxgi_retry_at = Instant::now();
                    }
                }
            } else if let Some(mon) = monitor_info {
                if dxgi.is_none() && !hdr_fallback && Instant::now() >= dxgi_retry_at {
                    dxgi = create_dxgi(mon, (out_w, out_h));
                    dxgi_retry_at = Instant::now() + Duration::from_secs(2);
                }
                if let Some(d) = &mut dxgi {
                    match d.reader.read(&mut nv12_buf) {
                        Ok(Some(size)) => {
                            cursor.clone_from(&d.pointer);
                            cap_size = size;
                            captured_new = true;
                            have_frame = true;
                        }
                        Ok(None) => {}
                        Err(_) => {
                            dxgi = None;
                            dxgi_retry_at = Instant::now() + Duration::from_secs(2);
                        }
                    }
                }
                let mut need_gdi = dxgi.is_none();
                if let Some(ref mut d) = dxgi && !d.reader.busy() {
                    let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
                    let mut resource = None;
                    match d.dupl.AcquireNextFrame(0, &mut info, &mut resource) {
                        Ok(()) => {
                            let mut hdr_mismatch = false;
                            // Skip expensive GPU copy + CPU NV12 conversion when AcquireNextFrame
                            // woke up only for a hardware cursor move (no desktop frame update).
                            let frame_updated =
                                info.LastPresentTime != 0 || info.AccumulatedFrames > 0 || !have_frame;
                            if show_cursor && d.pointer.update(&d.dupl, &info) && !frame_updated {
                                // A pointer-only event can reuse the clean desktop
                                // immediately. New textures carry their own snapshot.
                                cursor.clone_from(&d.pointer);
                                cursor_dirty = true;
                            }
                            if frame_updated
                                && let Some(res) = resource
                                && let Ok(tex) = res.cast::<ID3D11Texture2D>()
                            {
                                let mut desc = D3D11_TEXTURE2D_DESC::default();
                                tex.GetDesc(&mut desc);
                                if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
                                    && desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
                                {
                                    // HDR desktop (FP16 / R10G10B10A2): latch GDI tonemapped capture
                                    // instead of recreating D3D11 every 2 seconds.
                                    hdr_mismatch = true;
                                } else if d.reader.submit(&tex).is_err() {
                                    need_gdi = true;
                                }
                            }
                            let _ = d.dupl.ReleaseFrame();
                            if hdr_mismatch {
                                dxgi = None;
                                hdr_fallback = true;
                                need_gdi = true;
                            } else if need_gdi {
                                dxgi = None;
                                dxgi_retry_at = Instant::now() + Duration::from_secs(2);
                            }
                        }
                        Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                            // If we haven't captured any frame yet on a static desktop, grab 1 frame via GDI!
                            if !have_frame {
                                need_gdi = true;
                            }
                        }
                        Err(_) => {
                            // DXGI lost (e.g. UAC/fullscreen mode switch) — use GDI
                            // in the meantime and try to re-open duplication later.
                            dxgi = None;
                            need_gdi = true;
                            dxgi_retry_at = Instant::now() + Duration::from_secs(2);
                        }
                    }
                }
                if need_gdi {
                    if gdi
                        .as_ref()
                        .is_none_or(|g| g.width != mon.width || g.height != mon.height)
                    {
                        gdi = GdiCapture::new(mon.width, mon.height).ok();
                    }
                    if let Some(ref g) = gdi
                        && g.capture_rect(mon.left, mon.top)
                    {
                        bgra_to_nv12(
                            g.as_slice(),
                            (g.width as usize) * 4,
                            g.width as usize,
                            g.height as usize,
                            &mut nv12_buf,
                            out_w as usize,
                            out_h as usize,
                        );
                        cursor = pointer::Pointer::default();
                        cursor_dirty = false;
                        captured_new = true;
                        have_frame = true;
                    }
                }
            }

            // Keep cursor motion smooth at the selected frame rate.
            if cursor_dirty && have_frame
                && (encoder.hardware.is_some()
                    || cursor_tick.elapsed() >= Duration::from_millis(1000 / fps.max(1) as u64))
            {
                captured_new = true;
            }

            let periodic_kf = last_kf_at.elapsed() >= Duration::from_secs(8);
            // Cooldown forced keyframes to >= 600 ms so recovery after a drop is fast (~0.6s)
            // without triggering an IDR death-spiral on a saturated link.
            let kf_cooldown_ok = frame_id == 0 || last_kf_at.elapsed() >= Duration::from_millis(600);
            // An asynchronous encoder may still be working on the previous
            // IDR. Do not turn every frame in that interval into an IDR.
            let want_kf = last_kf_request.elapsed() >= Duration::from_millis(300)
                && (periodic_kf || (kf_cooldown_ok && force_keyframe.load(Ordering::Relaxed)));

            // Smooth AIMD recovery: after 2.5 s with zero congestion, ramp bitrate back up
            // to target while always keeping the user's selected FPS locked.
            let aimd_target = if cloud_only_mode {
                2_400_000.min(target_bitrate)
            } else {
                target_bitrate
            };
            if cur_bitrate < aimd_target
                && last_congestion_at.elapsed() >= Duration::from_millis(2500)
                && last_adapt_at.elapsed() >= Duration::from_millis(1500)
            {
                cur_bitrate = ((cur_bitrate as u64 * 115) / 100).min(aimd_target as u64) as u32;
                encoder.set_bitrate(cur_bitrate);
                last_adapt_at = Instant::now();
            }

            let submit = captured_new || want_kf || encoder.hardware.as_ref().is_some_and(|h| h.retry);
            if have_frame && (submit || encoder.hardware.as_ref().is_some_and(|h| h.in_flight > 0)) {
                let overlay = |sample: &mut [u8]| cursor.draw(sample, (out_w, out_h), cap_size);
                if submit {
                    cursor_dirty = false;
                    cursor_tick = Instant::now();
                }
                let ts_ms = started.elapsed().as_millis() as u64;
                let input = if submit { nv12_buf.as_slice() } else { &[] };
                let mut encoded = encoder.encode_nv12(input, ts_ms, want_kf, overlay);
                if encoded.is_err() && encoder.hardware.is_some() {
                    // A driver may accept the format but reject system-memory
                    // samples or stop making progress after a device reset.
                    let Ok(cpu) = H264Encoder::open(out_w, out_h, fps, false) else { break };
                    encoder = cpu;
                    encoder.set_bitrate(cur_bitrate);
                    encoded = encoder.encode_nv12(&nv12_buf, ts_ms, true, overlay);
                }
                match encoded {
                    Err(_) => {
                        // Transient encoder hiccups are retried on the next
                        // frame; a persistent failure must stop the share
                        // instead of showing a frozen picture as "live".
                        encode_errors += 1;
                        if encode_errors >= 90 {
                            break;
                        }
                    }
                    Ok(packets) => {
                        encode_errors = 0;
                        if want_kf && !encoder.hardware.as_ref().is_some_and(|h| h.retry) {
                            last_kf_request = Instant::now();
                        }
                        let targets = viewers
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .clone();
                        for EncodedFrame { data, keyframe, timestamp_ms } in packets {
                            let ts_ms = timestamp_ms.unwrap_or(ts_ms);
                            if keyframe {
                                last_kf_at = Instant::now();
                                force_keyframe.store(false, Ordering::Relaxed);
                            }
                            // Local preview for the sharer in the multi-stream grid.
                            if preview_enabled.load(Ordering::Relaxed) {
                                bridge.push_frame(
                                    self_stream_id,
                                    frame_id,
                                    keyframe,
                                    ts_ms,
                                    encoder.out_w as u16,
                                    encoder.out_h as u16,
                                    &data,
                                );
                            }
                            // Remote viewers over ordered QUIC stream; shed FPS first on
                            // congestion so per-frame clarity stays high and stalls never happen.
                            if !targets.is_empty() {
                                let status = mesh.send_video_frame(
                                    &targets,
                                    call_hash,
                                    frame_id,
                                    keyframe,
                                    ts_ms,
                                    Bytes::from(data),
                                );
                                cloud_only_mode = status.cloud_only;
                                let effective_min_br: u32 = if status.cloud_only {
                                    1_200_000
                                } else {
                                    min_bitrate
                                };
                                let cloud_cap: u32 = if status.cloud_only {
                                    2_400_000.min(target_bitrate)
                                } else {
                                    target_bitrate
                                };
                                if cur_bitrate > cloud_cap
                                    && last_adapt_at.elapsed() >= Duration::from_millis(800)
                                {
                                    cur_bitrate = cloud_cap;
                                    encoder.set_bitrate(cur_bitrate);
                                    last_adapt_at = Instant::now();
                                }
                                if status.dropped {
                                    let now_d = Instant::now();
                                    last_congestion_at = now_d;
                                    congested_ticks = 0;
                                    // Always arm keyframe recovery; kf_cooldown_ok prevents IDR floods.
                                    force_keyframe.store(true, Ordering::Relaxed);
                                    if last_adapt_at.elapsed() >= Duration::from_millis(800) {
                                        let next_br = ((cur_bitrate as u64 * 88) / 100)
                                            .max(effective_min_br as u64) as u32;
                                        if next_br != cur_bitrate {
                                            cur_bitrate = next_br;
                                            encoder.set_bitrate(cur_bitrate);
                                        }
                                        last_adapt_at = now_d;
                                    }
                                } else if status.congested {
                                    let now_d = Instant::now();
                                    last_congestion_at = now_d;
                                    congested_ticks = congested_ticks.saturating_add(1);
                                    // Gentle early trim BEFORE the queue overflows and drops a GOP.
                                    if congested_ticks >= 4
                                        && last_adapt_at.elapsed() >= Duration::from_millis(1000)
                                    {
                                        let next_br = ((cur_bitrate as u64 * 92) / 100)
                                            .max(effective_min_br as u64) as u32;
                                        if next_br != cur_bitrate {
                                            cur_bitrate = next_br;
                                            encoder.set_bitrate(cur_bitrate);
                                        }
                                        congested_ticks = 0;
                                        last_adapt_at = now_d;
                                    }
                                } else {
                                    congested_ticks = 0;
                                }
                            }
                            frame_id = frame_id.wrapping_add(1);
                        }
                    }
                }
            }

            // The compatibility path asks the application to paint synchronously.
            // Cap that path and always leave CPU time for the game on overload.
            let fallback = (window_hwnd.is_some() && window_capture.is_none())
                || (monitor_info.is_some() && monitor_capture.is_none() && dxgi.is_none());
            let preview_only = viewers.lock().unwrap_or_else(|e| e.into_inner()).is_empty();
            // Always run at the full selected FPS whenever anyone (including local preview!)
            // is watching; only idle down to 5 FPS when literally nobody is viewing.
            let actual_fps = if preview_only && !preview_enabled.load(Ordering::Relaxed) {
                5
            } else if fallback {
                fps.min(30)
            } else {
                fps
            };
            pacer.wait(actual_fps, &running);
        }

        // Signal stop so audio_worker & GUI know immediately if a shared window was closed.
        running.store(false, Ordering::Relaxed);
        bridge.remove_stream(self_stream_id);
        drop(window_capture);
        drop(monitor_capture);
        drop(dxgi);
        drop(gdi);
        drop(encoder);
        let _ = MFShutdown();
        if com_ok {
            CoUninitialize();
        }
    }
}

/* ------------------------------------------- Screen-Share System Audio (WASAPI Process Loopback) */

fn run_screen_audio_loop(
    mesh: Arc<PeerMesh>,
    call_hash: u32,
    target_pid: Option<u32>,
    running: Arc<AtomicBool>,
    viewers: Arc<Mutex<Vec<[u8; 32]>>>,
) -> Result<()> {
    use opusic_c::{Application, Bitrate, Channels, Encoder, SampleRate, Signal};
    use windows::Win32::{
        Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
        Media::Audio::{
            AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK,
            AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AUDIOCLIENT_ACTIVATION_PARAMS,
            AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, ActivateAudioInterfaceAsync,
            IActivateAudioInterfaceAsyncOperation, IActivateAudioInterfaceCompletionHandler,
            IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient, IAudioClient,
            PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
            PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVEFORMATEX,
        },
        System::{
            Com::{
                COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize,
                StructuredStorage::PROPVARIANT,
            },
            Threading::{CreateEventW, GetCurrentProcessId, SetEvent, WaitForSingleObject},
        },
    };
    use windows::core::{Interface, Ref, implement};

    #[implement(IActivateAudioInterfaceCompletionHandler)]
    struct Done(HANDLE);
    impl Drop for Done {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
    impl IActivateAudioInterfaceCompletionHandler_Impl for Done_Impl {
        fn ActivateCompleted(
            &self,
            _: Ref<'_, IActivateAudioInterfaceAsyncOperation>,
        ) -> windows::core::Result<()> {
            unsafe {
                let _ = SetEvent(self.0);
            }
            Ok(())
        }
    }

    #[repr(C)]
    struct BlobVariant {
        vt: u16,
        reserved: [u16; 3],
        size: u32,
        data: *const AUDIOCLIENT_ACTIVATION_PARAMS,
    }

    unsafe {
        let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let res = (|| -> Result<()> {
            let activate_loopback = |pid: u32, include: bool| -> Result<IAudioClient> {
                let params = AUDIOCLIENT_ACTIVATION_PARAMS {
                    ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
                    Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                        ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                            TargetProcessId: pid,
                            ProcessLoopbackMode: if include {
                                PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE
                            } else {
                                PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE
                            },
                        },
                    },
                };
                let variant = BlobVariant {
                    vt: 65, // VT_BLOB
                    reserved: [0; 3],
                    size: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                    data: &params,
                };
                let ev = CreateEventW(None, true, false, None)?;
                let handler: IActivateAudioInterfaceCompletionHandler = Done(ev).into();
                let op = ActivateAudioInterfaceAsync(
                    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
                    &IAudioClient::IID,
                    Some(&variant as *const BlobVariant as *const PROPVARIANT),
                    &handler,
                )?;
                let deadline = Instant::now() + Duration::from_secs(3);
                loop {
                    if !running.load(Ordering::Relaxed) {
                        return Err(anyhow!("share stopped"));
                    }
                    match WaitForSingleObject(ev, 50) {
                        WAIT_OBJECT_0 => break,
                        WAIT_TIMEOUT if Instant::now() < deadline => continue,
                        _ => return Err(anyhow!("loopback activation failed or timed out")),
                    }
                }
                let mut hr = windows::core::HRESULT(0);
                let mut iface = None;
                op.GetActivateResult(&mut hr, &mut iface)?;
                hr.ok()?;
                let client: IAudioClient = iface.context("no IAudioClient")?.cast()?;
                Ok(client)
            };

            let my_pid = GetCurrentProcessId();
            let client = if let Some(pid) = target_pid {
                activate_loopback(pid, true)?
            } else {
                activate_loopback(my_pid, false)?
            };

            // 48 kHz mono 16-bit PCM (matches voice.rs Opus decoder).
            let fmt = WAVEFORMATEX {
                wFormatTag: 1,
                nChannels: 1,
                nSamplesPerSec: 48_000,
                nAvgBytesPerSec: 48_000 * 2,
                nBlockAlign: 2,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                200_000, // 20 ms
                0,
                &fmt,
                None,
            )?;
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            struct StopGuard<'a>(&'a IAudioClient);
            impl Drop for StopGuard<'_> {
                fn drop(&mut self) {
                    unsafe {
                        let _ = self.0.Stop();
                    }
                }
            }
            let _stop_guard = StopGuard(&client);

            let mut opus_enc = Encoder::new(Channels::Mono, SampleRate::Hz48000, Application::Audio)
                .map_err(|e| anyhow!("opus screen-audio enc: {e:?}"))?;
            let _ = opus_enc.set_bitrate(Bitrate::Value(64_000));
            let _ = opus_enc.set_signal(Signal::Music);

            let mut pcm_accum: Vec<u16> = Vec::with_capacity(1920);
            let mut opus_out = [std::mem::MaybeUninit::<u8>::uninit(); 512];
            let mut seq = 0u32;

            while running.load(Ordering::Relaxed) {
                loop {
                    let pkt_len = capture.GetNextPacketSize()?;
                    if pkt_len == 0 {
                        break;
                    }
                    let mut ptr = std::ptr::null_mut();
                    let mut frames = 0u32;
                    let mut flags = 0u32;
                    capture.GetBuffer(&mut ptr, &mut frames, &mut flags, None, None)?;
                    if (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || ptr.is_null() {
                        pcm_accum.resize(pcm_accum.len() + frames as usize, 0);
                    } else {
                        let samples = std::slice::from_raw_parts(ptr as *const u16, frames as usize);
                        pcm_accum.extend_from_slice(samples);
                    }
                    capture.ReleaseBuffer(frames)?;
                }

                // Opus takes the original 16-bit PCM bit pattern. Reuse the
                // capture buffer rather than allocating twice per audio packet.
                let (frames, tail) = pcm_accum.as_chunks::<960>();
                for frame in frames {
                    let silent = frame.iter().all(|&s| (s as i16).unsigned_abs() < 4);
                    if !silent && let Ok(n) = opus_enc.encode_to(frame, &mut opus_out) && n > 0 {
                        let encoded = std::slice::from_raw_parts(opus_out.as_ptr().cast::<u8>(), n);
                        let targets = viewers.lock().unwrap_or_else(|e| e.into_inner()).clone();
                        if !targets.is_empty() {
                            mesh.send_screen_audio(&targets, call_hash, seq, encoded);
                        }
                    }
                    seq = seq.wrapping_add(1);
                }
                let consumed = pcm_accum.len() - tail.len();
                pcm_accum.drain(..consumed);
                thread::sleep(Duration::from_millis(8));
            }
            Ok(())
        })();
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
    fn invalid_share_sources_never_fall_back_to_the_desktop() {
        for source in ["window:bad", "window:0", "screen:4294967295", "screen:bad", ""] {
            assert!(resolve_source_size(source).is_err(), "{source}");
        }
    }

    #[test]
    fn fit_1080p_preserves_aspect_and_even_dimensions() {
        assert_eq!(fit_1080p(1920, 1080), (1920, 1080));
        assert_eq!(fit_1080p(2560, 1440), (1920, 1080));
        assert_eq!(fit_1080p(3840, 2160), (1920, 1080));
        assert_eq!(fit_1080p(1280, 720), (1280, 720));
        assert_eq!(fit_bounds(1920, 1080, 1280, 720), (1280, 720));
    }

    #[test]
    fn detects_h264_idr_and_sps_keyframes() {
        assert!(is_h264_keyframe(&[0, 0, 0, 1, 0x67, 0x42, 0x00]));
        assert!(is_h264_keyframe(&[0, 0, 1, 0x65, 0x88]));
        assert!(!is_h264_keyframe(&[0, 0, 0, 1, 0x41, 0x9a]));
    }

    #[test]
    fn prepends_cached_sps_pps_to_bare_idr() {
        let mut cache = None;
        let first = [0, 0, 0, 1, 0x67, 0x4D, 0x40, 0x28, 0, 0, 0, 1, 0x68, 0xEE, 0, 0, 0, 1, 0x65, 0x88];
        let (_, kf1) = ensure_sps_pps_on_keyframe(&first, &mut cache);
        assert!(kf1);
        assert!(cache.is_some());

        let bare_idr = [0, 0, 0, 1, 0x65, 0x99, 0xAA];
        let (fixed, kf2) = ensure_sps_pps_on_keyframe(&bare_idr, &mut cache);
        assert!(kf2);
        let nals = parse_annex_b_nals(&fixed);
        assert!(nals.iter().any(|n| n.nal_type == 7));
        assert!(nals.iter().any(|n| n.nal_type == 8));
        assert!(nals.iter().any(|n| n.nal_type == 5));
    }

    #[test]
    #[ignore = "requires a Windows hardware H.264 encoder"]
    fn hardware_encodes_motion_and_recovers_keyframes() {
        use windows::Win32::{
            Media::MediaFoundation::{MF_VERSION, MFShutdown, MFStartup, MFSTARTUP_NOSOCKET},
            System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
        };
        unsafe {
            let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).unwrap();
            let (w, h) = (1920, 1080);
            let mut enc = H264Encoder::open(w, h, 60, true).expect("hardware H.264");
            let mut input = vec![128; (w * h * 3 / 2) as usize];
            let mut count = 0;
            let mut keys = 0;
            let mut times = Vec::new();
            let running = AtomicBool::new(true);
            let mut pacer = FramePacer::new();
            let started = Instant::now();
            for frame in 0..100u64 {
                // Motion across the frame without capturing a real screen.
                for row in input[..(w * h) as usize].chunks_exact_mut(w as usize) {
                    let x = (frame * 47 % 1780) as usize;
                    row[x..x + 128].fill((frame * 5 % 220 + 16) as u8);
                }
                let clock = Instant::now();
                let packets = enc.encode_nv12(&input, frame * 1000 / 60, frame == 0 || frame == 60, |_| {}).unwrap();
                times.push(clock.elapsed().as_micros());
                for EncodedFrame { data: bytes, keyframe, timestamp_ms } in packets {
                    if let Some(ts) = timestamp_ms {
                        assert!(ts <= frame * 1000 / 60);
                    }
                    assert!(!parse_annex_b_nals(&bytes).is_empty());
                    if keyframe {
                        assert!(extract_sps_pps(&bytes).is_some());
                        keys += 1;
                    }
                    count += 1;
                }
                pacer.wait(60, &running);
            }
            for i in 0..50 {
                if enc.hardware.as_ref().unwrap().in_flight == 0 { break; }
                thread::sleep(Duration::from_millis(2));
                count += enc.encode_nv12(&[], 1700 + i * 2, false, |_| {}).unwrap().len();
            }
            assert_eq!(enc.hardware.as_ref().unwrap().in_flight, 0);
            times.sort_unstable();
            eprintln!("1080p60: {count} packets in {:?}, {keys} IDRs, encoder median {} us, p95 {} us", started.elapsed(), times[50], times[95]);
            drop(enc);
            let _ = MFShutdown();
            if com_ok { CoUninitialize(); }
            assert!(count >= 85 && keys >= 2);
        }
    }

    #[test]
    fn encodes_synthetic_frame_to_valid_h264_annex_b() {
        use windows::Win32::{
            Media::MediaFoundation::{MF_VERSION, MFShutdown, MFStartup, MFSTARTUP_NOSOCKET},
            System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
        };
        unsafe {
            let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).expect("MFStartup");

            let (w, h) = (640u32, 360u32);
            let mut enc = H264Encoder::open(w, h, 30, false).expect("software encoder");
            let mut bgra = vec![0u8; (w as usize) * (h as usize) * 4];
            for y in 0..h as usize {
                for x in 0..w as usize {
                    let i = (y * w as usize + x) * 4;
                    bgra[i] = (x & 0xFF) as u8;
                    bgra[i + 1] = (y & 0xFF) as u8;
                    bgra[i + 2] = 180;
                    bgra[i + 3] = 255;
                }
            }
            let mut nv12 = vec![0u8; (w as usize) * (h as usize) * 3 / 2];
            bgra_to_nv12(&bgra, (w as usize) * 4, w as usize, h as usize, &mut nv12, w as usize, h as usize);

            let mut got_kf = false;
            let mut has_sps = false;
            let mut has_pps = false;
            let mut has_idr = false;
            for i in 0..8u64 {
                let packets = enc.encode_nv12(&nv12, i * 33, i == 0, |_| {}).expect("encode_nv12");
                for EncodedFrame { data, keyframe: kf, .. } in packets {
                    if kf {
                        got_kf = true;
                    }
                    for n in parse_annex_b_nals(&data) {
                        if n.nal_type == 7 {
                            has_sps = true;
                        }
                        if n.nal_type == 8 {
                            has_pps = true;
                        }
                        if n.nal_type == 5 {
                            has_idr = true;
                        }
                    }
                }
            }
            drop(enc);
            let _ = MFShutdown();
            if com_ok {
                CoUninitialize();
            }
            assert!(got_kf, "expected at least one H.264 keyframe");
            assert!(has_sps && has_pps && has_idr, "expected SPS+PPS+IDR in Annex-B stream");
        }
    }
}
