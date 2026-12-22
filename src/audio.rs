//! Game audio without voice chat.
//!
//! Sunshine records everything the host PC plays, including the friend's own
//! voice coming out of Discord, so the guest hears themself. DuoLink records
//! the host instead with Windows process loopback (Windows 10 2004+), leaving
//! out the voice-chat process tree, and sends 5 ms stereo frames through the
//! tunnel. Updated guests get low-delay Opus. Older guests receive PCM.

use std::{
    collections::{BTreeMap, VecDeque},
    mem::size_of,
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use opusic_c::{Application, Bitrate, Channels, Decoder, Encoder, ErrorCode, SampleRate, Signal};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, PROPERTYKEY, RPC_E_CHANGED_MODE, WAIT_OBJECT_0},
        Media::Audio::{
            AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
            AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AUDIOCLIENT_ACTIVATION_PARAMS,
            AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, ActivateAudioInterfaceAsync, DEVICE_STATE,
            EDataFlow, ERole, IActivateAudioInterfaceAsyncOperation,
            IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
            IAudioCaptureClient, IAudioClient, IAudioClient3, IAudioRenderClient, IMMDeviceEnumerator,
            IMMNotificationClient, IMMNotificationClient_Impl, MMDeviceEnumerator,
            PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eConsole, eRender,
        },
        System::{
            Com::{
                CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
                CoUninitialize, StructuredStorage::PROPVARIANT,
            },
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
                TH32CS_SNAPPROCESS,
            },
            Threading::{
                AVRT_PRIORITY_CRITICAL, AvRevertMmThreadCharacteristics,
                AvSetMmThreadCharacteristicsW, AvSetMmThreadPriority, CreateEventW,
                GetCurrentProcessId, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
            },
        },
    },
    core::{GUID, HRESULT, IUnknown, Interface, PCWSTR, Ref, implement, w},
};

use crate::platform::prioritize_thread;

pub const AUDIO_PORT: u16 = crate::protocol::MEDIA_PORT + 30;
const RATE: u32 = 48_000;
const CHANNELS: usize = 2;
/// Frames per datagram: 5 ms.
const CHUNK: usize = 240;
const SAMPLES: usize = CHUNK * CHANNELS;
const PCM_BYTES: usize = SAMPLES * 2;
const OPUS_BITRATE: u32 = 128_000;
const HELLO: &[u8] = b"duolink-audio";
/// Voice-chat programs whose output must not reach the guest, most likely first.
const VOICE: [&str; 6] = [
    "discord.exe",
    "discordptb.exe",
    "discordcanary.exe",
    "ts3client_win64.exe",
    "teamspeak.exe",
    "telegram.exe",
];

// platform: windows
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
    GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

// platform: windows
struct ComGuard(bool);

impl ComGuard {
    fn enter() -> Result<Self> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self(true))
        } else if hr == RPC_E_CHANGED_MODE {
            // Caller already initialized COM on this thread (e.g. STA).
            Ok(Self(false))
        } else {
            Err(windows::core::Error::from(hr).into())
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

// platform: windows
struct MmcssGuard(Option<HANDLE>);

impl MmcssGuard {
    fn enter() -> Self {
        let mut index = 0u32;
        if let Ok(handle) = unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut index) } {
            unsafe {
                let _ = AvSetMmThreadPriority(handle, AVRT_PRIORITY_CRITICAL);
            }
            Self(Some(handle))
        } else {
            prioritize_thread();
            Self(None)
        }
    }
}

impl Drop for MmcssGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            unsafe {
                let _ = AvRevertMmThreadCharacteristics(handle);
            }
        }
    }
}

fn format() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: 1, // WAVE_FORMAT_PCM
        nChannels: CHANNELS as u16,
        nSamplesPerSec: RATE,
        nAvgBytesPerSec: RATE * 4,
        nBlockAlign: 4,
        wBitsPerSample: 16,
        cbSize: 0,
    }
}

struct Event(HANDLE);

impl Event {
    fn new(manual_reset: bool) -> Result<Self> {
        Ok(Self(unsafe { CreateEventW(None, manual_reset, false, None)? }))
    }

    fn signal(&self) {
        unsafe {
            let _ = SetEvent(self.0);
        }
    }

    fn wait(&self, ms: u32) -> bool {
        unsafe { WaitForSingleObject(self.0, ms) == WAIT_OBJECT_0 }
    }

    /// Waits for either this event or `stop`; returns `true` if `self` fired.
    fn wait_or_stop(&self, stop: &Event, ms: u32) -> bool {
        let handles = [self.0, stop.0];
        unsafe { WaitForMultipleObjects(&handles, false, ms) == WAIT_OBJECT_0 }
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

unsafe impl Send for Event {}
unsafe impl Sync for Event {}

/// The root of a running external voice-chat process tree, if any.
/// Kept for diagnostics; the game-audio capture now always excludes DuoLink
/// itself because DuoLink is the voice chat.
#[allow(dead_code)]
pub fn voice_app() -> Option<(u32, String)> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()? };
    let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
    let mut processes = Vec::new();
    let mut more = unsafe { Process32FirstW(snapshot, &mut entry).is_ok() };
    while more {
        let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
        let name = String::from_utf16_lossy(&entry.szExeFile[..len]).to_lowercase();
        processes.push((entry.th32ProcessID, entry.th32ParentProcessID, name));
        more = unsafe { Process32NextW(snapshot, &mut entry).is_ok() };
    }
    unsafe {
        let _ = CloseHandle(snapshot);
    }
    VOICE.iter().find_map(|voice| {
        processes
            .iter()
            .filter(|(_, _, name)| name == voice)
            // The tree root: its parent is not another copy of the same program.
            .find(|(_, parent, _)| !processes.iter().any(|(pid, _, name)| pid == parent && name == voice))
            .map(|(pid, _, name)| (*pid, name.trim_end_matches(".exe").to_string()))
    })
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(Arc<Event>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(&self, _operation: Ref<'_, IActivateAudioInterfaceAsyncOperation>) -> windows::core::Result<()> {
        self.0.signal();
        Ok(())
    }
}

#[implement(IMMNotificationClient)]
struct DeviceWatcher {
    changed: Arc<AtomicBool>,
    wake: Arc<Event>,
}

impl IMMNotificationClient_Impl for DeviceWatcher_Impl {
    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> windows::core::Result<()> {
        self.changed.store(true, Ordering::Release);
        self.wake.signal();
        Ok(())
    }
    fn OnDeviceAdded(&self, _: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnDeviceRemoved(&self, _: &PCWSTR) -> windows::core::Result<()> {
        self.changed.store(true, Ordering::Release);
        self.wake.signal();
        Ok(())
    }
    fn OnDefaultDeviceChanged(&self, flow: EDataFlow, role: ERole, _: &PCWSTR) -> windows::core::Result<()> {
        if flow == eRender && role == eConsole {
            self.changed.store(true, Ordering::Release);
            self.wake.signal();
        }
        Ok(())
    }
    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> windows::core::Result<()> {
        Ok(())
    }
}

struct ClientStopGuard<'a>(&'a IAudioClient);

impl Drop for ClientStopGuard<'_> {
    fn drop(&mut self) {
        unsafe {
            let _ = self.0.Stop();
        }
    }
}

/// PROPVARIANT holding a VT_BLOB, laid out as on x64.
#[repr(C)]
struct BlobVariant {
    vt: u16,
    reserved: [u16; 3],
    size: u32,
    data: *const AUDIOCLIENT_ACTIVATION_PARAMS,
}

/// Everything the host plays except the `exclude` process tree.
fn loopback_client(exclude: u32, stop: Option<&Event>) -> Result<IAudioClient> {
    let params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: exclude,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    let blob = BlobVariant {
        vt: 65, // VT_BLOB
        reserved: [0; 3],
        size: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
        data: &params,
    };
    const _: () = assert!(size_of::<BlobVariant>() == size_of::<PROPVARIANT>());
    let done = Arc::new(Event::new(false)?);
    let handler: IActivateAudioInterfaceCompletionHandler = Activated(done.clone()).into();
    let operation = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&blob as *const BlobVariant as *const PROPVARIANT),
            &handler,
        )?
    };
    let completed = match stop {
        Some(stop) => done.wait_or_stop(stop, 5000),
        None => done.wait(5000),
    };
    anyhow::ensure!(completed, "Windows не ответила на запрос захвата звука.");
    let mut result = HRESULT(0);
    let mut unknown: Option<IUnknown> = None;
    unsafe { operation.GetActivateResult(&mut result, &mut unknown)? };
    result.ok()?;
    Ok(unknown.context("Нет аудиоклиента.")?.cast()?)
}

fn opus_encoder() -> std::result::Result<Encoder, ErrorCode> {
    let mut encoder = Encoder::new(Channels::Stereo, SampleRate::Hz48000, Application::LowDelay)?;
    encoder.set_bitrate(Bitrate::Value(OPUS_BITRATE))?;
    encoder.set_vbr(false)?;
    encoder.set_complexity(5)?;
    encoder.set_signal(Signal::Music)?;
    encoder.set_packet_loss(5)?;
    Ok(encoder)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct AudioRecipient {
    pub address: SocketAddr,
    pub opus: bool,
}

fn capture(
    socket: &UdpSocket,
    recipients: &Mutex<Vec<AudioRecipient>>,
    sequence: &mut u32,
    encoder: &mut Encoder,
    exclude: u32,
    stop: &AtomicBool,
    stop_event: &Event,
) -> Result<()> {
    // Declare `ready` BEFORE `client` so `client` is always stopped & dropped
    // before the event HANDLE registered via SetEventHandle is closed.
    let ready = Event::new(false)?;
    let client = loopback_client(exclude, Some(stop_event))?;
    unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK
                | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            0, // minimum shared-mode engine period
            0,
            &format(),
            None,
        )?;
        client.SetEventHandle(ready.0)?;
    }
    let reader: IAudioCaptureClient = unsafe { client.GetService()? };
    unsafe { client.Start()? };
    let _stop_guard = ClientStopGuard(&client);
    let mut pending: Vec<i16> = Vec::with_capacity(SAMPLES * 8);
    let mut pending_pos = 0usize;
    let mut targets = Vec::new();
    let mut pcm = [0; 4 + PCM_BYTES];
    let mut opus = [0; 4 + PCM_BYTES];
    let mut input = [0u16; SAMPLES];
    while !stop.load(Ordering::Relaxed) {
        ready.wait_or_stop(stop_event, 20);
        if stop.load(Ordering::Relaxed) {
            break;
        }
        targets.clone_from(&recipients.lock().unwrap());
        if targets.is_empty() {
            break;
        }
        loop {
            let frames = unsafe { reader.GetNextPacketSize()? };
            if frames == 0 {
                break;
            }
            let mut data = std::ptr::null_mut();
            let mut count = 0u32;
            let mut flags = 0u32;
            unsafe { reader.GetBuffer(&mut data, &mut count, &mut flags, None, None)? };
            let samples = count as usize * CHANNELS;
            if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                pending.resize(pending.len() + samples, 0);
            } else {
                pending.extend_from_slice(unsafe { std::slice::from_raw_parts(data as *const i16, samples) });
            }
            unsafe { reader.ReleaseBuffer(count)? };
        }
        let send_opus = targets.iter().any(|target| target.opus);
        let send_pcm = targets.iter().any(|target| !target.opus);
        while pending.len() - pending_pos >= SAMPLES {
            let stamp = sequence.to_be_bytes();
            let samples = &pending[pending_pos..pending_pos + SAMPLES];
            if send_pcm {
                pcm[..4].copy_from_slice(&stamp);
                for (bytes, sample) in pcm[4..].as_chunks_mut::<2>().0.iter_mut().zip(samples) {
                    bytes.copy_from_slice(&sample.to_le_bytes());
                }
            }
            let opus_len = if send_opus {
                opus[..4].copy_from_slice(&stamp);
                for (dest, &sample) in input.iter_mut().zip(samples) {
                    *dest = sample as u16;
                }
                encoder.encode_to_slice(&input, &mut opus[4..]).ok()
            } else {
                None
            };
            *sequence = sequence.wrapping_add(1);
            for target in &targets {
                if !target.opus {
                    let _ = socket.send_to(&pcm, target.address);
                } else if let Some(size) = opus_len {
                    let _ = socket.send_to(&opus[..4 + size], target.address);
                }
            }
            pending_pos += SAMPLES;
        }
        // Compact once read cursor passes half the buffer instead of memmoving every 5 ms.
        if pending_pos == pending.len() {
            pending.clear();
            pending_pos = 0;
        } else if pending_pos >= SAMPLES * 4 {
            pending.drain(..pending_pos);
            pending_pos = 0;
        }
    }
    unsafe {
        let _ = client.Stop();
    }
    Ok(())
}

/// Host side: records game audio once and sends it to the active streams.
pub struct HostAudio {
    stop: Arc<AtomicBool>,
    stop_event: Arc<Event>,
    recipients: Arc<Mutex<Vec<AudioRecipient>>>,
    task: Option<thread::JoinHandle<()>>,
}

impl HostAudio {
    /// Binds the audio port and checks that process loopback works here.
    pub fn start(address: Ipv4Addr) -> Result<Self> {
        let socket = UdpSocket::bind((address, AUDIO_PORT))
            .with_context(|| format!("UDP-порт {AUDIO_PORT} недоступен."))?;
        socket.set_nonblocking(true)?;
        let mut encoder = opus_encoder().map_err(|error| anyhow::anyhow!("Opus encoder: {error:?}"))?;
        // Probe loopback on a scoped helper thread so we never alter or leak
        // the caller's COM apartment. A machine without process-loopback
        // support then fails early with a clear message instead of silently
        // streaming no audio.
        let self_pid = unsafe { GetCurrentProcessId() };
        thread::spawn(move || -> Result<()> {
            let _com = ComGuard::enter()?;
            loopback_client(self_pid, None)?;
            Ok(())
        })
        .join()
        .map_err(|_| anyhow::anyhow!("Захват звука без голосового чата недоступен."))?
        .context("Захват звука без голосового чата недоступен.")?;

        // Exclude DuoLink's own audio output from the game-audio stream.
        // DuoLink itself is the voice chat now, so its rendering of peer voices
        // MUST NOT be captured: otherwise the guest's own voice is sent back to
        // him as "game audio" with a short delay. Previously a running
        // Discord/TeamSpeak was excluded instead, which left DuoLink's voice in
        // the captured mix — exactly the "he hears himself" bug.
        let self_pid = unsafe { GetCurrentProcessId() };

        let stop = Arc::new(AtomicBool::new(false));
        let stop_event = Arc::new(Event::new(true)?);
        let recipients = Arc::new(Mutex::new(Vec::new()));

        let flag = stop.clone();
        let flag_event = stop_event.clone();
        let targets = recipients.clone();
        let task = thread::Builder::new().name("duolink-audio".into()).spawn(move || {
            let _mmcss = MmcssGuard::enter();
            let _com = ComGuard::enter();
            let mut sequence = 0;
            while !flag.load(Ordering::Relaxed) {
                if targets.lock().unwrap().is_empty() {
                    thread::park();
                    continue;
                }
                if capture(
                    &socket,
                    &targets,
                    &mut sequence,
                    &mut encoder,
                    self_pid,
                    &flag,
                    &flag_event,
                )
                .is_err()
                {
                    let _ = flag_event.wait(500);
                }
            }
        })?;
        Ok(Self {
            stop,
            stop_event,
            recipients,
            task: Some(task),
        })
    }

    pub fn set_recipients(&self, recipients: &[AudioRecipient]) {
        let mut current = self.recipients.lock().unwrap();
        if current.as_slice() == recipients {
            return;
        }
        let wake = current.is_empty() && !recipients.is_empty();
        current.clear();
        current.extend_from_slice(recipients);
        drop(current);
        if wake && let Some(task) = &self.task {
            task.thread().unpark();
        }
    }
}

impl Drop for HostAudio {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.stop_event.signal();
        if let Some(task) = self.task.take() {
            task.thread().unpark();
            let _ = task.join();
        }
    }
}

/// Samples waiting to be played with smooth clock-drift compensation.
struct Jitter {
    samples: VecDeque<i16>,
    /// Fractional frame position within `samples` for micro-resampling.
    frac: f64,
    /// Smoothed fill level (in stereo frames) used to steer clock drift.
    avg_frames: f64,
    /// Last output stereo sample for click-free fade-out on underrun.
    last_frame: [i16; CHANNELS],
}

const TARGET_FRAMES: usize = 480; // 10 ms
const TARGET: usize = TARGET_FRAMES * CHANNELS;
const CEILING: usize = 1920 * CHANNELS; // 40 ms

impl Jitter {
    fn new() -> Self {
        Self {
            samples: VecDeque::with_capacity(CEILING + SAMPLES),
            frac: 0.0,
            avg_frames: TARGET_FRAMES as f64,
            last_frame: [0; CHANNELS],
        }
    }

    fn push(&mut self, samples: impl IntoIterator<Item = i16>) {
        self.samples.extend(samples);
        if self.samples.len() > CEILING {
            // Hard safety ceiling: trim with a brief 2 ms crossfade at the splice.
            let extra = self.samples.len() - TARGET;
            let drop_samples = extra - extra % CHANNELS;
            let fade_frames = 96.min(drop_samples / CHANNELS).min((self.samples.len() - drop_samples) / CHANNELS);
            let mut old_tail = [0i16; 96 * CHANNELS];
            for (i, slot) in old_tail.iter_mut().enumerate().take(fade_frames * CHANNELS) {
                *slot = self.samples[i];
            }
            self.samples.drain(..drop_samples);
            for frame in 0..fade_frames {
                let w = frame as f32 / fade_frames as f32;
                for ch in 0..CHANNELS {
                    let idx = frame * CHANNELS + ch;
                    let blended = old_tail[idx] as f32 * (1.0 - w) + self.samples[idx] as f32 * w;
                    self.samples[idx] = blended.round().clamp(i16::MIN as f32, i16::MAX as f32) as i16;
                }
            }
            self.frac = 0.0;
        }
    }

    /// Reads `frames` stereo frames into `out`, steering step rate gently
    /// (±0.2%) to absorb host/guest audio crystal drift without clicks.
    /// Returns the number of frames filled from live audio.
    fn pull_frames(&mut self, out: &mut [i16], frames: usize) -> usize {
        let avail_frames = self.samples.len() / CHANNELS;
        self.avg_frames = self.avg_frames * 0.96 + avail_frames as f64 * 0.04;
        let step: f64 = if self.avg_frames > (TARGET_FRAMES + 96) as f64 {
            1.002
        } else if self.avg_frames < (TARGET_FRAMES.saturating_sub(96)) as f64 {
            0.998
        } else {
            1.0
        };
        let mut produced = 0usize;
        if (step - 1.0).abs() < f64::EPSILON && self.frac == 0.0 {
            let take = frames.min(avail_frames);
            for slot in out.iter_mut().take(take * CHANNELS) {
                *slot = self.samples.pop_front().unwrap();
            }
            if take > 0 {
                self.last_frame = [out[(take - 1) * CHANNELS], out[(take - 1) * CHANNELS + 1]];
            }
            produced = take;
        } else {
            while produced < frames {
                let needed = if self.frac > 0.0 { 2 } else { 1 };
                if self.samples.len() < needed * CHANNELS {
                    break;
                }
                let t = self.frac as f32;
                for ch in 0..CHANNELS {
                    let s0 = self.samples[ch] as f32;
                    let s1 = if needed == 2 { self.samples[CHANNELS + ch] as f32 } else { s0 };
                    let sample = (s0 + (s1 - s0) * t).round().clamp(i16::MIN as f32, i16::MAX as f32) as i16;
                    out[produced * CHANNELS + ch] = sample;
                    self.last_frame[ch] = sample;
                }
                produced += 1;
                self.frac += step;
                let whole = self.frac.floor() as usize;
                if whole > 0 {
                    let drain = (whole * CHANNELS).min(self.samples.len());
                    self.samples.drain(..drain);
                    self.frac -= whole as f64;
                }
            }
        }
        // Smooth 2 ms fade-out on underrun to prevent harsh clicks.
        if produced < frames {
            let rem = frames - produced;
            let fade = rem.min(96);
            for f in 0..fade {
                let gain = 1.0 - (f + 1) as f32 / (fade + 1) as f32;
                for ch in 0..CHANNELS {
                    out[(produced + f) * CHANNELS + ch] = (self.last_frame[ch] as f32 * gain) as i16;
                }
            }
            out[(produced + fade) * CHANNELS..frames * CHANNELS].fill(0);
            self.last_frame = [0; CHANNELS];
        }
        produced
    }
}

#[allow(dead_code)]
fn newer_packet(sequence: u32, last: u32) -> bool {
    let distance = sequence.wrapping_sub(last);
    distance != 0 && distance <= u32::MAX / 2
}

/// Small sequence-indexed reorder window (2 packets = 10 ms) that feeds
/// in-order frames to Opus/PCM and generates Opus PLC for lost packets.
struct ReorderBuffer {
    next_seq: Option<u32>,
    pending: BTreeMap<u32, Vec<u8>>,
}

const REORDER_WINDOW: u32 = 2; // 10 ms
const MAX_PLC_FRAMES: u32 = 4; // 20 ms

impl ReorderBuffer {
    fn new() -> Self {
        Self {
            next_seq: None,
            pending: BTreeMap::new(),
        }
    }

    fn insert(&mut self, seq: u32, payload: &[u8]) {
        match self.next_seq {
            None => {
                self.next_seq = Some(seq);
                self.pending.insert(seq, payload.to_vec());
            }
            Some(expected) => {
                let ahead = seq.wrapping_sub(expected);
                if ahead == 0 || ahead <= 12 {
                    self.pending.entry(seq).or_insert_with(|| payload.to_vec());
                } else if ahead < u32::MAX / 2 {
                    // Large forward jump (network pause): resync cleanly.
                    self.pending.clear();
                    self.next_seq = Some(seq);
                    self.pending.insert(seq, payload.to_vec());
                }
                // Late packet behind `expected` is dropped.
            }
        }
    }

    /// Pops the next ready frame: `Some(Some(payload))` for an arrived packet,
    /// `Some(None)` when a gap exceeded the reorder window (triggering PLC),
    /// or `None` when waiting for more packets.
    fn pop_next(&mut self) -> Option<Option<Vec<u8>>> {
        let expected = self.next_seq?;
        if let Some(payload) = self.pending.remove(&expected) {
            self.next_seq = Some(expected.wrapping_add(1));
            return Some(Some(payload));
        }
        // Check if packets ahead have moved past the reorder window.
        let max_ahead = self
            .pending
            .keys()
            .map(|&s| s.wrapping_sub(expected))
            .filter(|&d| d < u32::MAX / 2)
            .max()?;
        if max_ahead >= REORDER_WINDOW {
            self.next_seq = Some(expected.wrapping_add(1));
            return Some(None);
        }
        None
    }
}

// platform: windows
fn is_48k_stereo_float(fmt: &WAVEFORMATEX) -> bool {
    if fmt.nSamplesPerSec != RATE || fmt.nChannels != CHANNELS as u16 || fmt.wBitsPerSample != 32 {
        return false;
    }
    if fmt.wFormatTag == WAVE_FORMAT_IEEE_FLOAT {
        return true;
    }
    if fmt.wFormatTag == WAVE_FORMAT_EXTENSIBLE && fmt.cbSize >= 22 {
        let ext = unsafe { &*(fmt as *const WAVEFORMATEX as *const WAVEFORMATEXTENSIBLE) };
        let sub = ext.SubFormat;
        return sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
    }
    false
}

/// Initializes WASAPI render with `IAudioClient3` minimal engine period (~2.7-5 ms)
/// when the shared mix format matches 48 kHz stereo float, falling back to
/// `IAudioClient` with minimum shared buffer duration otherwise.
// platform: windows
fn init_render(client: &IAudioClient, ready: &Event) -> Result<(u32, u32, bool)> {
    if let Ok(client3) = client.cast::<IAudioClient3>()
        && let Ok(mix_ptr) = unsafe { client3.GetMixFormat() }
    {
        let native_float = unsafe { is_48k_stereo_float(&*mix_ptr) };
        let mut default_period = 0u32;
        let mut fundamental = 0u32;
        let mut min_period = 0u32;
        let mut max_period = 0u32;
        let ok = if native_float
            && unsafe {
                client3.GetSharedModeEnginePeriod(
                    mix_ptr,
                    &mut default_period,
                    &mut fundamental,
                    &mut min_period,
                    &mut max_period,
                )
            }
            .is_ok()
        {
            let target = min_period.clamp(128, 240).min(max_period).max(min_period);
            let period = match target.saturating_sub(min_period).checked_div(fundamental) {
                Some(steps) => (min_period + steps * fundamental).min(max_period),
                None => target,
            };
            unsafe {
                client3.InitializeSharedAudioStream(
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    period,
                    mix_ptr,
                    None,
                )
            }
            .is_ok()
            .then_some(period)
        } else {
            None
        };
        unsafe { CoTaskMemFree(Some(mix_ptr.cast())) };
        if let Some(period) = ok {
            unsafe { client.SetEventHandle(ready.0)? };
            let size = unsafe { client.GetBufferSize()? };
            return Ok((size, period.min(size), true));
        }
    }
    unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            0, // minimum shared-mode engine period
            0,
            &format(),
            None,
        )?;
        client.SetEventHandle(ready.0)?;
    }
    let size = unsafe { client.GetBufferSize()? };
    let mut default_hns = 0i64;
    let period = if unsafe { client.GetDevicePeriod(Some(&mut default_hns), None) }.is_ok()
        && default_hns > 0
    {
        ((default_hns as u64 * u64::from(RATE)) / 10_000_000).clamp(128, u64::from(size)) as u32
    } else {
        (CHUNK as u32 * 2).min(size)
    };
    Ok((size, period, false))
}

fn play(queue: &Mutex<Jitter>, stop: &AtomicBool, stop_event: &Event) -> Result<()> {
    let enumerator: IMMDeviceEnumerator = unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
    let device_changed = Arc::new(AtomicBool::new(false));
    let ready = Arc::new(Event::new(false)?);
    let watcher: IMMNotificationClient = DeviceWatcher {
        changed: device_changed.clone(),
        wake: ready.clone(),
    }
    .into();
    let registered = unsafe { enumerator.RegisterEndpointNotificationCallback(&watcher) }.is_ok();
    let result = (|| -> Result<()> {
        let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole)? };
        let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None)? };
        let (size, period, is_float) = init_render(&client, &ready)?;
        let writer: IAudioRenderClient = unsafe { client.GetService()? };
        // Pre-fill exactly one engine period of silence before Start() so
        // GetCurrentPadding stays pinned at 1 period instead of filling the
        // entire ring buffer with 10-20 ms of dead latency.
        let prefill = period.min(size);
        if prefill > 0 {
            let ptr = unsafe { writer.GetBuffer(prefill)? };
            let bytes = prefill as usize * CHANNELS * if is_float { 4 } else { 2 };
            unsafe {
                std::ptr::write_bytes(ptr, 0, bytes);
                writer.ReleaseBuffer(prefill, 0)?;
            }
        }
        unsafe { client.Start()? };
        let _stop_guard = ClientStopGuard(&client);
        let mut primed = false;
        let mut scratch = vec![0i16; size as usize * CHANNELS];
        while !stop.load(Ordering::Relaxed) && !device_changed.load(Ordering::Acquire) {
            let signaled = ready.wait_or_stop(stop_event, 100);
            if stop.load(Ordering::Relaxed) || device_changed.load(Ordering::Acquire) {
                break;
            }
            let padding = unsafe { client.GetCurrentPadding()? };
            if !signaled {
                continue;
            }
            let free = size.saturating_sub(padding);
            // Cap each write to one engine period so padding never grows past
            // 1-2 periods even right after startup or an underrun.
            let frames = free.min(period);
            if frames == 0 {
                continue;
            }
            let sample_count = frames as usize * CHANNELS;
            let mut queue = queue.lock().unwrap();
            primed = (primed && queue.samples.len() >= CHANNELS) || queue.samples.len() >= TARGET;
            if primed {
                let produced = queue.pull_frames(&mut scratch[..sample_count], frames as usize);
                if produced == 0 {
                    primed = false;
                }
            } else {
                scratch[..sample_count].fill(0);
            }
            drop(queue);
            let data = unsafe { writer.GetBuffer(frames)? };
            if is_float {
                let out = unsafe { std::slice::from_raw_parts_mut(data as *mut f32, sample_count) };
                for (slot, &sample) in out.iter_mut().zip(&scratch[..sample_count]) {
                    *slot = f32::from(sample) * (1.0 / 32768.0);
                }
            } else {
                let out = unsafe { std::slice::from_raw_parts_mut(data as *mut i16, sample_count) };
                out.copy_from_slice(&scratch[..sample_count]);
            }
            unsafe { writer.ReleaseBuffer(frames, 0)? };
        }
        unsafe {
            let _ = client.Stop();
        }
        Ok(())
    })();
    if registered {
        unsafe {
            let _ = enumerator.UnregisterEndpointNotificationCallback(&watcher);
        }
    }
    result
}

/// Guest side: receives the host's audio and plays it on the default device.
pub struct GuestAudio {
    stop: Arc<AtomicBool>,
    stop_event: Arc<Event>,
    #[cfg(test)]
    pub address: SocketAddr,
    #[cfg_attr(not(test), allow(dead_code))]
    pub received: Arc<AtomicU64>,
    tasks: Vec<thread::JoinHandle<()>>,
}

impl GuestAudio {
    /// `silent`: receive only (host and guest on one PC would loop the sound).
    pub fn start(host: SocketAddr, silent: bool, opus: bool) -> Result<Self> {
        let socket = UdpSocket::bind((host.ip(), 0)).context("Не удалось открыть порт для звука.")?;
        #[cfg(test)]
        let address = socket.local_addr()?;
        socket.set_read_timeout(Some(Duration::from_millis(50)))?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_event = Arc::new(Event::new(true)?);
        let received = Arc::new(AtomicU64::new(0));
        let mut decoder = opus
            .then(|| Decoder::new(Channels::Stereo, SampleRate::Hz48000))
            .transpose()
            .map_err(|error| anyhow::anyhow!("Opus decoder: {error:?}"))?;
        let queue = Arc::new(Mutex::new(Jitter::new()));
        let mut tasks = Vec::new();
        {
            let (stop, received, queue) = (stop.clone(), received.clone(), queue.clone());
            tasks.push(thread::Builder::new().name("duolink-audio-in".into()).spawn(move || {
                prioritize_thread();
                let mut buffer = [0u8; 2048];
                let mut decoded = [0u16; SAMPLES];
                let mut reorder = ReorderBuffer::new();
                let mut plc_streak = 0u32;
                let mut hello = Instant::now();
                let _ = socket.send_to(HELLO, host);
                while !stop.load(Ordering::Relaxed) {
                    if hello.elapsed() > Duration::from_secs(1) {
                        let _ = socket.send_to(HELLO, host);
                        hello = Instant::now();
                    }
                    let Ok((count, _)) = socket.recv_from(&mut buffer) else { continue };
                    if count <= 4 {
                        continue;
                    }
                    let sequence = u32::from_be_bytes(buffer[..4].try_into().unwrap());
                    reorder.insert(sequence, &buffer[4..count]);
                    while let Some(frame) = reorder.pop_next() {
                        match frame {
                            Some(payload) => {
                                plc_streak = 0;
                                if let Some(decoder) = &mut decoder {
                                    if decoder.get_nb_samples(&payload) != Ok(CHUNK)
                                        || decoder.decode_to_slice(&payload, &mut decoded, false) != Ok(CHUNK)
                                    {
                                        continue;
                                    }
                                    if !silent {
                                        queue.lock().unwrap().push(decoded.iter().map(|&s| s as i16));
                                    }
                                } else {
                                    if payload.len() != PCM_BYTES {
                                        continue;
                                    }
                                    if !silent {
                                        queue.lock().unwrap().push(
                                            payload.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b)),
                                        );
                                    }
                                }
                                received.fetch_add(1, Ordering::Relaxed);
                            }
                            None => {
                                // Packet lost past reorder window: conceal with Opus PLC.
                                if plc_streak < MAX_PLC_FRAMES {
                                    plc_streak += 1;
                                    if let Some(decoder) = &mut decoder
                                        && decoder.decode_to_slice(&[], &mut decoded, false) == Ok(CHUNK)
                                        && !silent
                                    {
                                        queue.lock().unwrap().push(decoded.iter().map(|&s| s as i16));
                                    }
                                }
                            }
                        }
                    }
                }
            })?);
        }
        if !silent {
            let stop = stop.clone();
            let stop_event = stop_event.clone();
            tasks.push(thread::Builder::new().name("duolink-audio-out".into()).spawn(move || {
                let _mmcss = MmcssGuard::enter();
                let _com = ComGuard::enter();
                // A device change (headphones unplugged or default switched) ends play(); open the new default.
                while !stop.load(Ordering::Relaxed) {
                    if play(&queue, &stop, &stop_event).is_err() {
                        let _ = stop_event.wait(300);
                    }
                }
            })?);
        }
        Ok(Self {
            stop,
            stop_event,
            #[cfg(test)]
            address,
            received,
            tasks,
        })
    }
}

impl Drop for GuestAudio {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.stop_event.signal();
        for task in self.tasks.drain(..) {
            let _ = task.join();
        }
    }
}

/// The invite sound, shipped inside the exe.
const INVITE_SOUND: &[u8] = include_bytes!("../assets/invite.mp3");
const MUTE_SOUND: &[u8] = include_bytes!("../assets/sounds/mute.mp3");
const UNMUTE_SOUND: &[u8] = include_bytes!("../assets/sounds/unmute.mp3");
const DEAFEN_SOUND: &[u8] = include_bytes!("../assets/sounds/deafen.mp3");
const UNDEAFEN_SOUND: &[u8] = include_bytes!("../assets/sounds/undeafen.mp3");

/// Plays an embedded UI MP3 sound natively via Windows MCI without blocking.
/// Used when WebView2 is hidden/minimized or unfocused behind a fullscreen game
/// so hotkey mute/deafen and invite chimes always play instantaneously.
fn play_embedded_mp3(bytes: &'static [u8], key: &'static str, volume: u32) {
    use windows::{Win32::Media::Multimedia::mciSendStringW, core::PCWSTR};
    static PLAYING: Mutex<()> = Mutex::new(());
    thread::spawn(move || {
        let Ok(_one_at_a_time) = PLAYING.lock() else { return };
        let path = std::env::temp_dir().join(format!("lineup-sfx-{key}.mp3"));
        if std::fs::metadata(&path).map_or(true, |m| m.len() != bytes.len() as u64)
            && std::fs::write(&path, bytes).is_err()
        {
            return;
        }
        let alias = format!("lineup_sfx_{key}");
        let run = |command: String| {
            let wide: Vec<u16> = command.encode_utf16().chain(Some(0)).collect();
            unsafe { mciSendStringW(PCWSTR(wide.as_ptr()), None, None) }
        };
        let _ = run(format!("close {alias}"));
        if run(format!("open \"{}\" type mpegvideo alias {alias}", path.display())) != 0 {
            return;
        }
        let _ = run(format!("setaudio {alias} volume to {volume}"));
        let _ = run(format!("play {alias} wait"));
        let _ = run(format!("close {alias}"));
    });
}

/// Plays the invite sound without blocking. Windows' own MCI player decodes
/// the MP3, so no codec ships with DuoLink.
pub fn play_chime() {
    play_embedded_mp3(INVITE_SOUND, "invite", 700);
}

/// Plays native mute/unmute/deafen/undeafen cues immediately when the app window
/// is minimized, in tray, or occluded behind a fullscreen game.
pub fn play_voice_cue(kind: &str) {
    let (bytes, key) = match kind {
        "mute" => (MUTE_SOUND, "mute"),
        "unmute" => (UNMUTE_SOUND, "unmute"),
        "deafen" => (DEAFEN_SOUND, "deafen"),
        "undeafen" => (UNDEAFEN_SOUND, "undeafen"),
        _ => return,
    };
    play_embedded_mp3(bytes, key, 850);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jitter_drops_old_and_late_audio() {
        assert!(newer_packet(0, u32::MAX));
        assert!(!newer_packet(9, 10));
        assert!(!newer_packet(10, 10));
        let mut jitter = Jitter::new();
        for _ in 0..40 {
            jitter.push([1i16; SAMPLES]);
        }
        assert!(jitter.samples.len() <= CEILING);
    }

    #[test]
    fn reorder_recovers_out_of_order_and_emits_plc_on_loss() {
        let mut buf = ReorderBuffer::new();
        buf.insert(10, b"a");
        assert_eq!(buf.pop_next(), Some(Some(b"a".to_vec())));
        // Packet 12 arrives before 11 (within reorder window).
        buf.insert(12, b"c");
        assert_eq!(buf.pop_next(), None);
        buf.insert(11, b"b");
        assert_eq!(buf.pop_next(), Some(Some(b"b".to_vec())));
        assert_eq!(buf.pop_next(), Some(Some(b"c".to_vec())));
        // Packet 13 is lost; 14 and 15 arrive -> PLC emitted for 13, then 14 and 15.
        buf.insert(14, b"e");
        assert_eq!(buf.pop_next(), None);
        buf.insert(15, b"f");
        assert_eq!(buf.pop_next(), Some(None));
        assert_eq!(buf.pop_next(), Some(Some(b"e".to_vec())));
        assert_eq!(buf.pop_next(), Some(Some(b"f".to_vec())));
    }

    #[test]
    fn opus_uses_short_frames_and_less_bandwidth() {
        const FRAMES: usize = 400;
        let mut encoder = opus_encoder().unwrap();
        let mut decoder = Decoder::new(Channels::Stereo, SampleRate::Hz48000).unwrap();
        let lookahead = encoder.get_look_ahead().unwrap();
        assert_eq!(lookahead, 120);
        let mut packet = [0u8; PCM_BYTES];
        let mut output = [0u16; SAMPLES];
        let mut total_bytes = 0;
        let mut elapsed = Vec::with_capacity(FRAMES);
        for frame in 0..FRAMES {
            let input: [u16; SAMPLES] = std::array::from_fn(|sample| {
                let t = (frame * CHUNK + sample / CHANNELS) as f32 / RATE as f32;
                let frequency = if sample % CHANNELS == 0 { 440.0 } else { 660.0 };
                ((std::f32::consts::TAU * frequency * t).sin() * 12000.0) as i16 as u16
            });
            let start = Instant::now();
            let bytes = encoder.encode_to_slice(&input, &mut packet).unwrap();
            assert_eq!(decoder.get_nb_samples(&packet[..bytes]), Ok(CHUNK));
            assert_eq!(decoder.decode_to_slice(&packet[..bytes], &mut output, false), Ok(CHUNK));
            elapsed.push(start.elapsed());
            total_bytes += 4 + bytes;
        }
        // Verify Opus PLC succeeds on empty slice.
        assert_eq!(decoder.decode_to_slice(&[], &mut output, false), Ok(CHUNK));
        assert!(output.iter().any(|&sample| sample != 0));
        assert_eq!(total_bytes, FRAMES * (4 + 80));
        elapsed.sort_unstable();
        let pcm_bytes = FRAMES * (4 + PCM_BYTES);
        eprintln!(
            "2 s stereo: Opus {total_bytes} bytes, PCM {pcm_bytes} bytes; lookahead {lookahead} samples; encode + decode p99 {:.1} us",
            elapsed[FRAMES * 99 / 100 - 1].as_secs_f64() * 1e6,
        );
    }

    #[test]
    fn invite_sound_is_an_mp3() {
        // MPEG frame sync, or an ID3 tag in front of it.
        assert!(INVITE_SOUND.len() > 1000);
        assert!(INVITE_SOUND.starts_with(b"ID3") || (INVITE_SOUND[0] == 0xff && INVITE_SOUND[1] & 0xe0 == 0xe0));
    }

    #[test]
    #[ignore = "needs an audio device"]
    fn process_loopback_activates() {
        let _com = ComGuard::enter().unwrap();
        loopback_client(unsafe { GetCurrentProcessId() }, None).unwrap();
        eprintln!("voice app: {:?}", voice_app());
    }
}
