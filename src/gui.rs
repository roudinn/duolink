use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    ffi::OsStr,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use tao::{
    dpi::{LogicalSize, PhysicalPosition},
    event::{Event as WindowEvent, WindowEvent as NativeEvent},
    event_loop::{ControlFlow, EventLoopBuilder},
    platform::windows::IconExtWindows,
    window::{Icon, Theme, UserAttentionType, WindowBuilder},
};
use uuid::Uuid;
use wry::{
    NewWindowResponse, WebContext, WebView, WebViewBuilder, WebViewBuilderExtWindows,
    http::Response,
};

use crate::{
    chat::{
        ChatMessage, ChatStore, Group, Server, ServerChannel, ServerMember, dm_chat_id,
        group_chat_id, parse_server_chat_id, server_channel_chat_id,
    },
    friends::{
        self, Book, DIRECTORY_REFRESH, DIRECTORY_RETRY, INVITE_LIFETIME, Inbox, Incoming,
        MailHistory, Me, Message, RATE_LIMIT_BACKOFF, ServerCloudEvent, Status,
    },
    media::{Form, Preferences},
    mesh::{MeshEvent, MeshPacket, PeerMesh, SyncMessage, call_id_hash},
    platform::{data_dir, open},
    presence::{Presence, Status as PresenceStatus},
    protocol::Invite,
    screenshare::{ScreenBridge, ScreenSharer, ShareConfig, ShareSource, stream_id_for},
    session::{Event, Player, PlayerState, Session},
    setup,
    update::{self, Updater},
    voice::{AudioDevice, MicTest, VoiceEngine, VoicePrefs},
};

mod images;

const VIEW: &str = "duolink://localhost/index.html?v=2.0.6";
const WINDOWS_VIEW: &str = "https://duolink.localhost/index.html?v=2.0.6";
const GRAPHICS: &str = "ms-settings:display-advancedgraphics";
const SUPPORT_URL: &str = "https://pay.cloudtips.ru/p/2d792cfa";
/// An update found this soon after launch installs and restarts on its own.
const AUTO_RESTART: Duration = Duration::from_secs(120);
/// WebView2 without what a local two-screen UI never uses: less memory and no
/// background traffic. The GPU stays on: software drawing made scrolling choppy.
const BROWSER_ARGS: &str = "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection,Translate,\
OptimizationHints,AutofillServerCommunication,MediaRouter,SpareRendererForSitePerProcess \
--disable-background-networking --disable-component-update --disable-default-apps --disable-sync \
--no-first-run --no-proxy-server --renderer-process-limit=1";

pub fn webview_missing() -> bool {
    use webview2_com::Microsoft::Web::WebView2::Win32::GetAvailableCoreWebView2BrowserVersionString;
    use windows::{
        Win32::{Foundation::ERROR_FILE_NOT_FOUND, System::Com::CoTaskMemFree},
        core::{HRESULT, PCWSTR, PWSTR},
    };

    let mut version = PWSTR::null();
    let result = unsafe { GetAvailableCoreWebView2BrowserVersionString(PCWSTR::null(), &mut version) };
    unsafe { CoTaskMemFree(Some(version.0.cast())) };
    result.is_err_and(|error| error.code() == HRESULT::from_win32(ERROR_FILE_NOT_FOUND.0))
}

/// Lets WebView2 drop caches while the window is in the background.
// platform: windows
fn memory_level(view: &WebView, low: bool) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL, ICoreWebView2_19,
    };
    use windows::core::Interface;
    use wry::WebViewExtWindows;
    let level = if low { COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW } else { COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL };
    unsafe {
        if let Ok(core) = view.controller().CoreWebView2()
            && let Ok(core) = core.cast::<ICoreWebView2_19>()
        {
            let _ = core.SetMemoryUsageTargetLevel(level);
        }
    }
}

/// Suspends/resumes WebView2 rendering and compositor work when the window is hidden or minimized.
// platform: windows
fn set_webview_visible(view: &WebView, visible: bool) {
    use wry::WebViewExtWindows;
    unsafe {
        let _ = view.controller().SetIsVisible(visible);
    }
}

/// Session-wide so muting in the tray before joining also covers the first audio frame.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct VoiceControls {
    muted: bool,
    deafened: bool,
}

impl VoiceControls {
    fn apply(&mut self, action: &Action) -> bool {
        let before = *self;
        match *action {
            Action::CallToggleMute => self.muted = !self.muted,
            Action::CallToggleDeafen => self.deafened = !self.deafened,
            Action::CallSetMute { muted } => self.muted = muted,
            Action::CallSetDeafen { deafened } => self.deafened = deafened,
            _ => return false,
        }
        *self != before
    }

    fn labels(self, english: bool) -> (&'static str, &'static str) {
        let mic = match (english, self.muted) {
            (false, false) => "Выключить микрофон",
            (false, true) => "Включить микрофон",
            (true, false) => "Mute microphone",
            (true, true) => "Unmute microphone",
        };
        let sound = match (english, self.deafened) {
            (false, false) => "Выключить звук звонка",
            (false, true) => "Включить звук звонка",
            (true, false) => "Deafen",
            (true, true) => "Undeafen",
        };
        (mic, sound)
    }
}

struct TrayHandle {
    icon: tray_icon::TrayIcon,
    open: tray_icon::menu::MenuItem,
    mute: tray_icon::menu::MenuItem,
    deafen: tray_icon::menu::MenuItem,
    stop_share: tray_icon::menu::MenuItem,
    leave: tray_icon::menu::MenuItem,
    quit: tray_icon::menu::MenuItem,
    last_voice: Option<(VoiceControls, bool, bool)>,
    english: bool,
    last_tooltip: String,
}

impl TrayHandle {
    fn set_language(&mut self, english: bool) {
        if self.english == english {
            return;
        }
        self.english = english;
        self.last_voice = None;
        self.stop_share.set_text(if english { "Stop sharing" } else { "Остановить трансляцию" });
        self.leave.set_text(if english { "Leave call" } else { "Выйти из звонка" });
        self.open.set_text(if english { "Open Lineup" } else { "Открыть Lineup" });
        self.quit.set_text(if english { "Quit" } else { "Выйти" });
    }

    fn sync_voice(&mut self, controls: VoiceControls, call: Option<&ActiveCall>) {
        let in_call = call.is_some();
        let sharing = call.is_some_and(|c| c.sharer.is_some());
        let next = (controls, in_call, sharing);
        if self.last_voice == Some(next) {
            return;
        }
        self.last_voice = Some(next);
        let (mic, sound) = controls.labels(self.english);
        self.mute.set_text(mic);
        self.deafen.set_text(sound);
        self.stop_share.set_enabled(sharing);
        self.leave.set_enabled(in_call);
    }

    fn set_tooltip(&mut self, tooltip: &str) {
        if self.last_tooltip != tooltip {
            self.last_tooltip.clear();
            self.last_tooltip.push_str(tooltip);
            let _ = self.icon.set_tooltip(Some(tooltip));
        }
    }
}

/// Left click opens Lineup. The context menu controls calls without focusing WebView2.
fn tray(proxy: tao::event_loop::EventLoopProxy<Action>) -> Result<TrayHandle> {
    use tray_icon::{
        MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent,
        menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
    };
    let open = MenuItem::new("Открыть Lineup", true, None);
    let (mic, sound) = VoiceControls::default().labels(false);
    let mute = MenuItem::new(mic, true, None);
    let deafen = MenuItem::new(sound, true, None);
    let stop_share = MenuItem::new("Остановить трансляцию", false, None);
    let leave = MenuItem::new("Выйти из звонка", false, None);
    let quit = MenuItem::new("Выйти", true, None);
    let menu = Menu::new();
    menu.append_items(&[
        &open, &PredefinedMenuItem::separator(), &mute, &deafen,
        &stop_share, &leave, &PredefinedMenuItem::separator(), &quit,
    ])?;
    let (mute_id, deafen_id) = (mute.id().clone(), deafen.id().clone());
    let (stop_id, leave_id) = (stop_share.id().clone(), leave.id().clone());
    let (open_id, quit_id) = (open.id().clone(), quit.id().clone());
    let clicks = proxy.clone();
    TrayIconEvent::set_event_handler(Some(move |event| {
        if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. }
        | TrayIconEvent::DoubleClick { button: MouseButton::Left, .. } = event
        {
            let _ = clicks.send_event(Action::Show);
        }
    }));
    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        let action = if event.id == quit_id {
            Action::Quit
        } else if event.id == mute_id {
            Action::CallToggleMute
        } else if event.id == deafen_id {
            Action::CallToggleDeafen
        } else if event.id == stop_id {
            Action::CallStopScreen
        } else if event.id == leave_id {
            Action::CallLeave
        } else if event.id == open_id {
            Action::Show
        } else {
            return;
        };
        let _ = proxy.send_event(action);
    }));
    let icon = TrayIconBuilder::new()
        .with_icon(tray_icon::Icon::from_resource(1, None)?)
        .with_tooltip("Lineup")
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .build()?;
    Ok(TrayHandle {
        icon,
        open,
        mute,
        deafen,
        stop_share,
        leave,
        last_voice: None,
        quit,
        english: false,
        last_tooltip: "Lineup".into(),
    })
}

/// Downloads Sunshine and Moonlight in the background on first launch, so
/// the first session starts the game instead of a download. Pauses while a
/// session is active and stops promptly on app exit.
fn prefetch_engines(data: PathBuf, cancel: Arc<AtomicBool>, session_active: Arc<AtomicBool>) {
    thread::Builder::new()
        .name("duolink-prefetch".into())
        .spawn(move || {
            for _ in 0..20 {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                thread::sleep(Duration::from_millis(200));
            }
            for engine in [&crate::media::MOONLIGHT, &crate::media::SUNSHINE] {
                loop {
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    if session_active.load(Ordering::Relaxed) {
                        thread::sleep(Duration::from_millis(250));
                        continue;
                    }
                    if engine.path(&data).is_file() {
                        break;
                    }
                    let result = engine.ensure(&data, || {
                        if cancel.load(Ordering::Relaxed) || session_active.load(Ordering::Relaxed) {
                            anyhow::bail!("paused");
                        }
                        Ok(())
                    });
                    if result.is_ok() || cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    if !session_active.load(Ordering::Relaxed) {
                        // Real download error, don't spin in the background.
                        break;
                    }
                }
            }
        })
        .ok();
}

fn append_log(data: &Path, name: &str, line: &str) {
    let logs = data.join("logs");
    let _ = fs::create_dir_all(&logs);
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(logs.join(name)) {
        let _ = writeln!(file, "[{}] {line}", friends::now());
    }
}

/// Prompts the user to recover when `me.json` cannot be read or decrypted (e.g. after a Windows reinstall).
// platform: windows
fn confirm_identity_reset(path: &Path, error: &anyhow::Error) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{IDYES, MB_ICONWARNING, MB_YESNO, MessageBoxW};
    let text = format!(
        "Не удалось прочитать профиль Lineup ({}).\n\nПричина: {error:#}\n\nПереименовать повреждённый файл в me.json.bak и создать новый профиль?",
        path.display()
    );
    let title = "Lineup — восстановление профиля";
    let wide_text: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    let wide_title: Vec<u16> = title.encode_utf16().chain(Some(0)).collect();
    unsafe { MessageBoxW(std::ptr::null_mut(), wide_text.as_ptr(), wide_title.as_ptr(), MB_YESNO | MB_ICONWARNING) == IDYES }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum Action {
    Ready,
    HostStart,
    HostStop,
    Allow { id: u32 },
    Deny { id: u32 },
    Kick { id: u32 },
    Copy,
    GuestStart { code: String, options: Form },
    GuestStop,
    ClearCodeError,
    ClearVideoError,
    Paste,
    Graphics,
    CheckUpdate,
    CheckNetwork,
    Restart,
    Logs,
    Support,
    SetName { name: String },
    AddFriend { query: String },
    AcceptFriend { id: String },
    RemoveFriend { id: String },
    CopyHandle,
    CopyCode,
    InviteFriend { id: String },
    AcceptInvite { id: String, options: Form },
    DeclineInvite { id: String },
    /// Sent by background threads to wake the event loop.
    #[serde(skip_deserializing)]
    Wake,
    SetDiscord { on: bool },
    SetSounds { on: bool },
    SetDnd { on: bool },
    SetAvatar {
        data_b64: String,
        #[serde(default)]
        thumb_b64: Option<String>,
    },
    SetAutostart { on: bool },
    SetLanguage { lang: String },
    OpenChat { chat_id: String },
    CloseChat,
    SendMessage { chat_id: String, body: String, #[serde(default)] reply_to: Option<String> },
    EditMessage { chat_id: String, id: String, body: String },
    DeleteMessage { chat_id: String, id: String },
    ToggleReaction { chat_id: String, id: String, emoji: String },
    SendTyping { chat_id: String },
    SendFile { chat_id: String, name: String, mime: String, data_b64: String },
    CreateGroup { name: String, members: Vec<String> },
    LeaveGroup { group_id: String },
    SelectServer { server_id: Option<String> },
    CreateServer { name: String, members: Vec<String> },
    JoinServerCode { code: String },
    CopyServerInvite { server_id: String },
    CopyVoiceInvite { server_id: String, channel_id: String },
    InviteToServer { server_id: String, id: String },
    CreateChannel { server_id: String, name: String, kind: String },
    DeleteChannel { server_id: String, channel_id: String },
    RenameServer { server_id: String, name: String },
    SetServerIcon { server_id: String, data_b64: String },
    KickServerMember { server_id: String, pubkey: String },
    LeaveServer { server_id: String },
    JoinVoiceChannel { server_id: String, channel_id: String },
    SetDrawerChat { chat_id: Option<String> },
    CallHostGame,
    CallJoinGame { options: Form },
    CallStart { chat_id: String },
    CallInvitePeer { id: String },
    AcceptCall { chat_id: String },
    DeclineCall { chat_id: String },
    CallLeave,
    CallToggleMute,
    CallToggleDeafen,
    CallSetMute { muted: bool },
    CallSetDeafen { deafened: bool },
    CallSetPtt { pressed: bool },
    ListShareSources,
    CallStartScreen { source_id: String, max_height: u32, fps: u32, audio: bool, show_cursor: bool },
    CallStopScreen,
    CallWatchScreen { id: Option<String> },
    CallWatchScreens { ids: Vec<String> },
    CallRequestKeyframe { stream_id: String },
    CallSetPreview { on: bool },
    /// Enter or leave native borderless fullscreen for the screen-share stage.
    SetFullscreen { on: bool },
    WinMinimize,
    WinToggleMax,
    WinClose,
    WinDrag,
    CallPeerVolume { id: String, volume: f32 },
    CallPeerMute { id: String, muted: bool },
    CallToggleScreen,
    CallToggleCamera,
    CallScreenVolume { #[serde(default)] id: Option<String>, volume: f32 },
    SetVoicePrefs { prefs: VoicePrefs },
    SetHotkeys { hotkeys: Box<HotkeyMap> },
    SetCloudUrl { url: String },
    OpenUrl { url: String },
    ToggleMicTest,
    StopMicTest,
    RefreshDevices,
    OpenAttachment { file: String },
    SaveImage { file: String, name: String },
    /// Tray click, tray menu or a second launch: bring the window back.
    #[serde(skip_deserializing)]
    Show,
    /// Tray menu: really exit.
    #[serde(skip_deserializing)]
    Quit,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FriendView {
    id: String,
    chat_id: String,
    name: String,
    tag: String,
    status: Status,
    sending: bool,
    online: bool,
    unread: u32,
    last_preview: String,
    last_ts: u64,
    in_call: bool,
    remote_call: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct GroupView {
    id: String,
    chat_id: String,
    name: String,
    member_count: usize,
    unread: u32,
    last_preview: String,
    last_ts: u64,
    in_call: bool,
    remote_call: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct VoiceOccupantView {
    id: String,
    name: String,
    is_self: bool,
    muted: bool,
    deafened: bool,
    sharing: bool,
    speaking: bool,
    joined_at: u64,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ServerChannelView {
    id: String,
    chat_id: String,
    name: String,
    kind: String,
    position: i32,
    unread: u32,
    in_call: bool,
    occupants: Vec<VoiceOccupantView>,
    started_at: Option<u64>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ServerMemberView {
    id: String,
    pubkey: String,
    name: String,
    is_owner: bool,
    is_self: bool,
    online: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ServerView {
    id: String,
    name: String,
    owner_id: String,
    is_owner: bool,
    icon_id: Option<String>,
    invite_code: String,
    unread: u32,
    voice_active: bool,
    voice_count: usize,
    channels: Vec<ServerChannelView>,
    members: Vec<ServerMemberView>,
}

#[derive(Default)]
struct CallSeqTracker {
    leave: HashMap<[u8; 32], u64>,
    vp: HashMap<[u8; 32], u64>,
    state: HashMap<[u8; 32], u64>,
}

impl CallSeqTracker {
    /// Rejects stale `CallJoin` packets sent before an already-processed `CallLeave`,
    /// without ever dropping a valid `CallJoin` just because `VoicePresence` (`seq + 1`)
    /// arrived a few milliseconds earlier over a faster transport.
    fn accept_join(&self, from: [u8; 32], seq: u64) -> bool {
        seq == 0 || !self.leave.get(&from).is_some_and(|&leave| seq <= leave)
    }

    fn accept_leave(&mut self, from: [u8; 32], seq: u64) -> bool {
        if seq == 0 {
            return true;
        }
        if self.leave.get(&from).is_some_and(|&prev| seq <= prev) {
            return false;
        }
        self.leave.insert(from, seq);
        true
    }

    fn accept_state(&mut self, from: [u8; 32], seq: u64) -> bool {
        if seq == 0 {
            return true;
        }
        if self.leave.get(&from).is_some_and(|&leave| seq <= leave)
            || self.state.get(&from).is_some_and(|&prev| seq <= prev)
        {
            return false;
        }
        self.state.insert(from, seq);
        true
    }

    fn accept_voice_presence(&mut self, from: [u8; 32], seq: u64, is_leave: bool) -> bool {
        if seq == 0 {
            return true;
        }
        if self.vp.get(&from).is_some_and(|&prev| seq <= prev) {
            return false;
        }
        if !is_leave && self.leave.get(&from).is_some_and(|&leave| seq <= leave) {
            return false;
        }
        self.vp.insert(from, seq);
        if is_leave {
            let entry = self.leave.entry(from).or_insert(0);
            *entry = (*entry).max(seq);
        }
        true
    }
}

#[derive(Clone)]
struct VoicePresenceEntry {
    channel_id: String,
    muted: bool,
    deafened: bool,
    sharing: bool,
    joined_at: u64,
    expires_at: Instant,
}

/// Normalizes an incoming `VoicePresence` timestamp into local Unix seconds.
///
/// - Prefers monotonic `elapsed_secs` (immune to peer clock / timezone skew).
/// - For legacy clients (`elapsed_secs == None`), clamps future or >3h stale timestamps
///   (clock skew or sleep/tray zombies) to `now`.
/// - When we are already in the same voice channel for >20 s and this peer was not
///   previously present, prevents a newly appearing peer from jumping our running timer
///   backwards earlier than `our_joined_at`.
fn resolve_voice_joined_at(
    now: u64,
    remote_joined_at: u64,
    elapsed_secs: Option<u64>,
    existing_joined_at: Option<u64>,
    in_same_channel_for_secs: Option<(u64, u64)>,
) -> u64 {
    const MAX_ELAPSED: u64 = 24 * 3600;
    const MAX_LEGACY_AGE: u64 = 3 * 3600;

    let candidate = if let Some(elapsed) = elapsed_secs {
        let computed = now.saturating_sub(elapsed.min(MAX_ELAPSED));
        if let Some(prev) = existing_joined_at
            && prev.abs_diff(computed) <= 4
        {
            prev
        } else {
            computed
        }
    } else if let Some(prev) = existing_joined_at {
        prev
    } else if remote_joined_at == 0
        || remote_joined_at > now.saturating_add(5)
        || now.saturating_sub(remote_joined_at) > MAX_LEGACY_AGE
    {
        now
    } else {
        remote_joined_at
    };

    if existing_joined_at.is_none()
        && let Some((our_joined_at, our_elapsed)) = in_same_channel_for_secs
        && our_elapsed > 20
        && our_joined_at > 0
        && candidate < our_joined_at
    {
        return now;
    }

    candidate
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ServerInvitePayload {
    v: u8,
    id: String,
    n: String,
    o: String,
    k: String,
    b: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vc: Option<String>,
}

fn encode_server_invite(server: &Server, my_public: &[u8; 32]) -> String {
    let me_b64 = URL_SAFE_NO_PAD.encode(my_public);
    let mut bootstrap = Vec::with_capacity(4);
    bootstrap.push(me_b64.clone());
    if !bootstrap.contains(&server.owner) && friends::parse_public(&server.owner).is_some() {
        bootstrap.push(server.owner.clone());
    }
    for m in &server.members {
        if bootstrap.len() >= 4 {
            break;
        }
        if !bootstrap.contains(&m.pubkey) && friends::parse_public(&m.pubkey).is_some() {
            bootstrap.push(m.pubkey.clone());
        }
    }
    let payload = ServerInvitePayload {
        v: 1,
        id: server.id.clone(),
        n: server.name.clone(),
        o: server.owner.clone(),
        k: server.key_b64(),
        b: bootstrap,
        vc: None,
    };
    let json = serde_json::to_vec(&payload).unwrap_or_default();
    format!("lineup://server/{}", URL_SAFE_NO_PAD.encode(json))
}

fn decode_server_invite(raw: &str) -> Result<ServerInvitePayload> {
    let trimmed = raw.trim();
    let (main_part, frag_vc) = match trimmed.split_once("#vc=") {
        Some((head, vc)) => (
            head.trim(),
            Some(vc.trim().to_owned()).filter(|v| {
                !v.is_empty()
                    && v.len() <= 32
                    && v.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            }),
        ),
        None => (trimmed, None),
    };
    let encoded = main_part
        .strip_prefix("lineup://server/")
        .or_else(|| main_part.strip_prefix("duolink://server/"))
        .or_else(|| main_part.strip_prefix("DLS-"))
        .unwrap_or(main_part)
        .trim();
    let bytes = URL_SAFE_NO_PAD
        .decode(encoded)
        .ok()
        .context("Неверный код или ссылка сервера.")?;
    anyhow::ensure!(bytes.len() <= 2048, "Код сервера повреждён.");
    let mut payload: ServerInvitePayload =
        serde_json::from_slice(&bytes).context("Неверный код или ссылка сервера.")?;
    anyhow::ensure!(payload.v == 1, "Неподдерживаемая версия приглашения.");
    anyhow::ensure!(
        !payload.id.is_empty()
            && payload.id.len() <= 32
            && payload
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "Неверный идентификатор сервера."
    );
    let clean_name = payload.n.trim().to_owned();
    anyhow::ensure!(
        !clean_name.is_empty() && clean_name.chars().count() <= 40,
        "Неверное название сервера."
    );
    payload.n = clean_name;
    anyhow::ensure!(friends::parse_public(&payload.o).is_some(), "Неверный ключ владельца.");
    let key_vec = URL_SAFE_NO_PAD
        .decode(&payload.k)
        .ok()
        .context("Неверный ключ сервера.")?;
    anyhow::ensure!(key_vec.len() == 32, "Неверный ключ сервера.");
    let mut clean_bootstrap = Vec::new();
    for b in payload.b {
        if friends::parse_public(&b).is_some() && !clean_bootstrap.contains(&b) {
            clean_bootstrap.push(b);
            if clean_bootstrap.len() >= 8 {
                break;
            }
        }
    }
    if !clean_bootstrap.contains(&payload.o) {
        clean_bootstrap.push(payload.o.clone());
    }
    anyhow::ensure!(!clean_bootstrap.is_empty(), "В приглашении нет участников.");
    payload.b = clean_bootstrap;
    if payload.vc.is_none() {
        payload.vc = frag_vc;
    }
    Ok(payload)
}

fn sanitize_server_channels(raw: Vec<ServerChannel>) -> Vec<ServerChannel> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for mut ch in raw {
        let name = ch.name.trim().to_owned();
        if ch.id.is_empty()
            || ch.id.len() > 32
            || !ch
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            || name.is_empty()
            || name.chars().count() > 32
            || (ch.kind != "text" && ch.kind != "voice")
            || !seen.insert(ch.id.clone())
        {
            continue;
        }
        ch.name = name;
        out.push(ch);
        if out.len() >= 64 {
            break;
        }
    }
    out
}

fn sanitize_server_members(raw: Vec<ServerMember>) -> Vec<ServerMember> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for mut m in raw {
        let Some(k) = friends::parse_public(&m.pubkey) else { continue };
        let canonical = URL_SAFE_NO_PAD.encode(k);
        if !seen.insert(canonical.clone()) {
            continue;
        }
        m.pubkey = canonical;
        m.name = m.name.trim().chars().take(32).collect();
        out.push(m);
        if out.len() >= 128 {
            break;
        }
    }
    out
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct CallParticipantView {
    id: String,
    name: String,
    is_self: bool,
    muted: bool,
    deafened: bool,
    speaking: bool,
    sharing: bool,
    ringing: bool,
    volume: f32,
    local_muted: bool,
    rtt_ms: Option<f64>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ScreenStreamView {
    id: String,
    stream_id: String,
    name: String,
    is_self: bool,
    width: u32,
    height: u32,
    fps: u32,
    volume: f32,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct CallLobbyView {
    host_id: String,
    host_name: String,
    is_self: bool,
    starting: bool,
    live: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct CallView {
    call_id: String,
    chat_id: String,
    title: String,
    muted: bool,
    deafened: bool,
    sharing: bool,
    camera_on: bool,
    has_camera: bool,
    screen_url: Option<String>,
    screen_sharer: Option<String>,
    watching_id: Option<String>,
    preview_self: bool,
    streams: Vec<ScreenStreamView>,
    screen_width: u32,
    screen_height: u32,
    screen_fps: u32,
    mic_level: f32,
    self_speaking: bool,
    outgoing_ringing: bool,
    avg_rtt_ms: Option<f64>,
    connection_state: &'static str,
    lobby: Option<CallLobbyView>,
    participants: Vec<CallParticipantView>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct PeerAudioPrefs {
    voice_volumes: HashMap<String, f32>,
    voice_mutes: HashSet<String>,
    screen_volumes: HashMap<String, f32>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct HotkeySpec {
    ctrl: bool,
    shift: bool,
    alt: bool,
    meta: bool,
    code: String,
    vk: u8,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
struct HotkeyMap {
    mute: HotkeySpec,
    deafen: HotkeySpec,
    ptt: HotkeySpec,
    screen: HotkeySpec,
    leave: HotkeySpec,
    mic_off: HotkeySpec,
    mic_on: HotkeySpec,
    sound_off: HotkeySpec,
    sound_on: HotkeySpec,
    camera: HotkeySpec,
    stop_share: HotkeySpec,
}

impl HotkeyMap {
    fn shortcut(code: &str) -> HotkeySpec {
        HotkeySpec { ctrl: true, shift: true, code: code.into(), ..Default::default() }
    }
}

impl Default for HotkeyMap {
    fn default() -> Self {
        Self {
            mute: Self::shortcut("KeyM"),
            deafen: Self::shortcut("KeyD"),
            ptt: HotkeySpec { code: "KeyV".into(), ..Default::default() },
            screen: Self::shortcut("KeyS"),
            leave: Self::shortcut("KeyE"),
            mic_off: HotkeySpec::default(),
            mic_on: HotkeySpec::default(),
            sound_off: HotkeySpec::default(),
            sound_on: HotkeySpec::default(),
            camera: HotkeySpec::default(),
            stop_share: HotkeySpec::default(),
        }
    }
}

struct GlobalHotkeyShared {
    hotkeys: Mutex<HotkeyMap>,
    in_call: AtomicBool,
    ptt_enabled: AtomicBool,
    hwnd: isize,
    stop: AtomicBool,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct WindowBounds {
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    maximized: bool,
}

#[derive(Clone, Copy)]
struct StreamInfo {
    width: u32,
    height: u32,
    fps: u32,
}

struct PeerCallState {
    muted: bool,
    deafened: bool,
    sharing: bool,
    last_join_ack: Instant,
    last_seen: Instant,
}

struct ActiveCall {
    call_id: String,
    call_hash: u32,
    chat_id: String,
    title: String,
    peers: HashMap<[u8; 32], PeerCallState>,
    ringing_peers: HashSet<[u8; 32]>,
    declined_peers: HashSet<[u8; 32]>,
    streams: HashMap<[u8; 32], StreamInfo>,
    watching_screen: Arc<Mutex<Option<[u8; 32]>>>,
    /// Whether the sharer's own preview frames are pushed to the UI. The user
    /// can hide their own preview to give other streams more room without
    /// stopping the share.
    preview_self: bool,
    voice: VoiceEngine,
    sharer: Option<ScreenSharer>,
    hosting_lobby: bool,
    announced_lobby_code: Option<String>,
    remote_lobby: Option<([u8; 32], String, String)>,
    started_at: Instant,
    last_retry: Instant,
    last_call_hb: Instant,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct IncomingCallView {
    chat_id: String,
    from_name: String,
    title: String,
    at: u64,
    #[serde(skip)]
    call_id: String,
    #[serde(skip)]
    expires_at: Instant,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MeView {
    id: String,
    name: String,
    tag: String,
    chosen: bool,
}

/// A friend's invite waiting for an answer.
#[derive(Clone, Serialize)]
struct Invitation {
    id: String,
    name: String,
    #[serde(skip)]
    key: [u8; 32],
    #[serde(skip)]
    code: String,
    #[serde(skip)]
    at: u64,
    /// Monotonic expiry so clock skew on the guest PC never drops fresh invites.
    #[serde(skip)]
    expires_at: Instant,
}

impl Invitation {
    fn id(key: &[u8; 32], at: u64) -> String {
        format!("{}-{at}", friends::short_id(key))
    }
}

/// A friend the running lobby was sent to.
#[derive(Clone, Serialize)]
struct HostFor {
    name: String,
    #[serde(skip)]
    key: [u8; 32],
    #[serde(skip)]
    sent_at: Option<u64>,
    #[serde(skip)]
    joined: bool,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    #[default]
    Idle,
    Working,
    Invite,
    Live,
    Stopping,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Pane {
    phase: Phase,
    message: String,
    code: String,
    error: bool,
    code_error: bool,
    video_error: bool,
    facts: Vec<(&'static str, String)>,
    /// The host's lobby.
    players: Vec<Player>,
    /// Round trip in milliseconds while connected.
    latency: Option<f64>,
    #[serde(skip)]
    session: Option<Session>,
}

impl Pane {
    fn set(&mut self, phase: Phase, message: impl Into<String>) {
        self.phase = phase;
        self.message = message.into();
        self.code.clear();
        self.error = false;
        self.code_error = false;
        self.video_error = false;
    }

    fn begin(&mut self, session: Session, message: &str) {
        self.set(Phase::Working, message);
        self.facts.clear();
        self.players.clear();
        self.latency = None;
        self.session = Some(session);
    }

    fn fail(&mut self, message: impl Into<String>) {
        self.set(Phase::Idle, message);
        self.error = true;
    }

    fn fail_video(&mut self, error: anyhow::Error) {
        self.fail(error.to_string());
        self.video_error = true;
    }

    fn stop(&mut self) {
        if let Some(session) = &self.session {
            session.cancel();
            self.set(Phase::Stopping, "Завершаем…");
        }
    }

    fn decide(&mut self, id: u32, accept: bool) {
        if let Some(session) = &self.session
            && let Some(player) = self.players.iter_mut().find(|p| p.id == id && p.state == PlayerState::Waiting)
        {
            session.decide(id, accept);
            if accept {
                player.state = PlayerState::Starting;
            }
        }
    }

    fn kick(&mut self, id: u32) {
        if let Some(session) = &self.session {
            session.kick(id);
            self.players.retain(|p| p.id != id);
        }
    }

    fn waiting(&self) -> usize {
        self.players.iter().filter(|p| p.state == PlayerState::Waiting).count()
    }

    /// Applies queued session events. Returns (structural_change, latency_only_change, finished).
    fn poll(&mut self, host: bool) -> (bool, bool, bool) {
        let Some(session) = &self.session else {
            return (false, false, false);
        };
        let events: Vec<Event> = session.events.try_iter().collect();
        let mut structural = false;
        let mut latency_only = false;
        let mut finished = false;
        for event in &events {
            if self.phase == Phase::Stopping && !matches!(event, Event::Finished { .. }) {
                continue;
            }
            match event {
                Event::Status(message) => {
                    if self.message != *message {
                        self.message = message.clone();
                        structural = true;
                    }
                }
                Event::Fact(key, value) => match self.facts.iter_mut().find(|(name, _)| name == key) {
                    Some(entry) if entry.1 == *value => {}
                    Some(entry) => {
                        entry.1 = value.clone();
                        structural = true;
                    }
                    None => {
                        self.facts.push((key, value.clone()));
                        structural = true;
                    }
                },
                Event::Invite(code) => {
                    self.set(Phase::Invite, "Отправьте код друзьям.");
                    self.code = code.clone();
                    structural = true;
                }
                Event::Players(players) => {
                    let same_structure = self.players.len() == players.len()
                        && self.players.iter().zip(players.iter()).all(|(a, b)| {
                            a.id == b.id && a.name == b.name && a.state == b.state && a.place == b.place
                        });
                    self.players = players.clone();
                    if same_structure {
                        latency_only = true;
                    } else {
                        structural = true;
                    }
                }
                Event::Latency(rtt) => {
                    self.latency = Some(rtt.as_secs_f64() * 1000.0);
                    latency_only = true;
                }
                Event::Streaming if host => {
                    // The lobby stays open: the code still lets more friends in.
                    self.phase = Phase::Live;
                    self.message = "Добавьте игроков в игре.".into();
                    structural = true;
                }
                Event::Streaming => {
                    self.set(Phase::Live, "Окно игры открыто.");
                    structural = true;
                }
                Event::Finished { message, failed } => {
                    self.set(Phase::Idle, message.clone());
                    self.error = *failed;
                    self.video_error = *failed && message == crate::session::DECODE_FAILED;
                    self.latency = None;
                    self.players.clear();
                    finished = true;
                    structural = true;
                }
            }
        }
        if finished {
            self.session.take();
        }
        (structural, latency_only, finished)
    }
}

/// Results of background work, delivered back to the UI thread.
enum Job {
    Network(crate::tunnel::Mapping),
    Announced { name: String, result: Result<()> },
    NickPublished { name: String, result: Result<()> },
    Lookup { name: String, input: String, result: Result<[u8; 32]> },
    FriendRequest { key: [u8; 32], new: bool, input: String, result: Result<()> },
    FriendAccepted { key: [u8; 32], input: Option<String>, result: Result<()> },
    InviteSent { key: [u8; 32], at: u64, result: Result<()> },
    OutboxDelivered { key: [u8; 32], delivered: bool },
    ShareSources { seq: u64, sources: Vec<ShareSource>, thumbs: HashMap<String, Vec<u8>> },
    ServerCloudFetched { server_id: String, events: Vec<(u64, ServerCloudEvent)> },
    CloudInboxFetched { events: Vec<Incoming> },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct App {
    host: Pane,
    guest: Pane,
    setup: Pane,
    version: &'static str,
    update: update::Status,
    /// Discord status switch; `None` when this build has no Discord application.
    discord: Option<bool>,
    sounds: bool,
    dnd: bool,
    show_cursor: bool,
    cloud_url: String,
    cloud_connected: bool,
    avatars: HashMap<String, String>,
    autostart: bool,
    suppress_control_sfx: bool,
    network: Option<&'static str>,
    me: MeView,
    friends: Vec<FriendView>,
    groups: Vec<GroupView>,
    servers: Vec<ServerView>,
    active_server: Option<String>,
    active_chat: Option<String>,
    messages: Vec<ChatMessage>,
    drawer_chat: Option<String>,
    drawer_messages: Vec<ChatMessage>,
    typing: Vec<String>,
    call: Option<CallView>,
    incoming_call: Option<IncomingCallView>,
    share_sources: Vec<ShareSource>,
    voice_prefs: VoicePrefs,
    mic_testing: bool,
    mic_test_level: f32,
    audio_inputs: Vec<AudioDevice>,
    audio_outputs: Vec<AudioDevice>,
    invitations: Vec<Invitation>,
    host_for: Vec<HostFor>,
    looking_up: bool,
    saving_nick: bool,
    #[serde(skip)]
    mic_test: Option<MicTest>,
    #[serde(skip)]
    chat: ChatStore,
    #[serde(skip)]
    mesh: Option<Arc<PeerMesh>>,
    #[serde(skip)]
    screen_bridge: Option<Arc<ScreenBridge>>,
    #[serde(skip)]
    active_call: Option<ActiveCall>,
    #[serde(skip)]
    voice_controls: VoiceControls,
    #[serde(skip)]
    last_knock: HashMap<[u8; 32], (u32, Instant)>,
    #[serde(skip)]
    last_call_knock: HashMap<[u8; 32], Instant>,
    #[serde(skip)]
    typing_map: HashMap<(String, [u8; 32]), Instant>,
    #[serde(skip)]
    declined_calls: HashMap<String, Instant>,
    #[serde(skip)]
    p2p_avatar_peers: HashSet<[u8; 32]>,
    #[serde(skip)]
    pending_nickname: Option<String>,
    #[serde(skip)]
    retry_nickname_at: Option<Instant>,
    #[serde(skip)]
    nick_retry_count: u32,
    #[serde(skip)]
    identity: Me,
    #[serde(skip)]
    book: Book,
    #[serde(skip)]
    inbox: Option<Inbox>,
    #[serde(skip)]
    mail_history: MailHistory,
    /// Outgoing envelopes that could not be delivered yet (rate limits, offline).
    /// Persisted so a friend request survives a restart.
    #[serde(skip)]
    outbox: friends::Outbox,
    #[serde(skip)]
    outbox_next: Instant,
    #[serde(skip)]
    sending_requests: HashSet<[u8; 32]>,
    #[serde(skip)]
    jobs: (Sender<Job>, Receiver<Job>),
    #[serde(skip)]
    wake: Arc<dyn Fn() + Send + Sync>,
    #[serde(skip)]
    attention: bool,
    #[serde(skip)]
    flash_taskbar: bool,
    #[serde(skip)]
    peer_audio_prefs: PeerAudioPrefs,
    #[serde(skip)]
    remote_active_calls: HashMap<String, Instant>,
    #[serde(skip)]
    voice_presence: HashMap<(String, [u8; 32]), VoicePresenceEntry>,
    #[serde(skip)]
    last_voice_presence_hb: Instant,
    #[serde(skip)]
    voice_joined_at: u64,
    #[serde(skip)]
    last_sleep_clocks: (u64, u64),
    #[serde(skip)]
    last_call_poll: Option<Instant>,
    #[serde(skip)]
    call_event_seq: u64,
    #[serde(skip)]
    call_seq: CallSeqTracker,
    #[serde(skip)]
    last_voice_sync_req: HashMap<String, Instant>,
    #[serde(skip)]
    last_voice_sync_reply: HashMap<(String, [u8; 32]), Instant>,
    #[serde(skip)]
    recent_call_leaves: HashMap<(String, [u8; 32]), Instant>,
    #[serde(skip)]
    last_leave_reply: HashMap<(String, [u8; 32]), Instant>,
    #[serde(skip)]
    last_server_knock_sweep: Instant,
    #[serde(skip)]
    last_cloud_sync: HashMap<String, Instant>,
    #[serde(skip)]
    pending_voice_join: Option<(String, String)>,
    #[serde(skip)]
    last_notify_at: Instant,
    #[serde(skip)]
    hotkey_shared: Arc<GlobalHotkeyShared>,
    #[serde(skip)]
    next_announce: Option<Instant>,
    #[serde(skip)]
    updater: Option<Updater>,
    #[serde(skip)]
    quit: bool,
    #[serde(skip)]
    presence: Option<Presence>,
    #[serde(skip)]
    shown_presence: Option<PresenceStatus>,
    #[serde(skip)]
    launched: Instant,
    /// The user stopped hosting while the driver/firewall check was running.
    #[serde(skip)]
    setup_cancelled: bool,
    #[serde(skip)]
    window_visible: bool,
    #[serde(skip)]
    window_minimized: bool,
    #[serde(skip)]
    window_focused: bool,
    #[serde(skip)]
    dirty: bool,
    #[serde(skip)]
    last_ui_push: Instant,
    #[serde(skip)]
    interacted: bool,
    #[serde(skip)]
    english: bool,
    #[serde(skip)]
    prefetch_cancel: Arc<AtomicBool>,
    #[serde(skip)]
    session_active: Arc<AtomicBool>,
    #[serde(skip)]
    thumb_cache: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    #[serde(skip)]
    thumb_gen: u64,
    #[serde(skip)]
    has_camera: bool,
    #[serde(skip)]
    data: PathBuf,
}

impl App {
    #[allow(clippy::too_many_arguments)]
    fn new(
        data: PathBuf,
        wake: Arc<dyn Fn() + Send + Sync>,
        updater: Option<Updater>,
        window_visible: bool,
        prefetch_cancel: Arc<AtomicBool>,
        session_active: Arc<AtomicBool>,
        hotkey_shared: Arc<GlobalHotkeyShared>,
        thumb_cache: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    ) -> Result<Self> {
        let identity = match Me::load_or_create(&data) {
            Ok(identity) => identity,
            Err(error) => {
                let me_path = data.join("me.json");
                if me_path.exists() && confirm_identity_reset(&me_path, &error) {
                    let backup = data.join("me.json.bak");
                    let _ = fs::remove_file(&backup);
                    fs::rename(&me_path, &backup)?;
                    Me::load_or_create(&data)?
                } else {
                    return Err(error);
                }
            }
        };
        let book = Book::load(&data);
        let chat = ChatStore::open(&data)?;
        let voice_prefs = load_voice_prefs(&data);
        let peer_audio_prefs = load_peer_audio_prefs(&data);
        let prefs = load_prefs(&data);
        let saved_cloud_url = prefs["cloudUrl"].as_str().unwrap_or_default().to_owned();
        if !saved_cloud_url.is_empty() {
            crate::infra::set_cloud_url(Some(saved_cloud_url.clone()));
        }
        let active_cloud_url = crate::infra::cloud_url().unwrap_or_default();
        hotkey_shared.ptt_enabled.store(voice_prefs.ptt, Ordering::Relaxed);
        let (audio_inputs, audio_outputs) = crate::voice::list_devices();
        let mesh = PeerMesh::start(identity.secret_bytes(), identity.public, wake.clone())
            .ok()
            .map(Arc::new);
        if let Some(m) = &mesh {
            let mut allowed: HashSet<[u8; 32]> = book
                .entries
                .iter()
                .filter(|f| f.status == Status::Friend)
                .filter_map(|f| f.public())
                .collect();
            for g in chat.groups() {
                for k in g.member_keys() {
                    if k != identity.public {
                        allowed.insert(k);
                    }
                }
            }
            for s in chat.servers() {
                for k in s.member_keys() {
                    if k != identity.public {
                        allowed.insert(k);
                    }
                }
            }
            m.set_allowed_peers(allowed);
            let mut topics = vec![friends::inbox_topic(&identity.public)];
            for s in chat.servers() {
                topics.push(friends::server_cloud_topic(&s.key));
            }
            m.set_cloud_topics(topics);
            m.set_cloud_url(crate::infra::cloud_url());
        }
        let screen_bridge = ScreenBridge::start().ok().map(Arc::new);
        let presence = Presence::start();
        let next_announce = identity.chosen.then(Instant::now);
        let mut app = Self {
            host: Pane::default(),
            guest: Pane::default(),
            setup: Pane::default(),
            version: env!("CARGO_PKG_VERSION"),
            update: update::Status::Idle,
            discord: presence.as_ref().map(|_| prefs["discord"].as_bool().unwrap_or(true)),
            sounds: prefs["sounds"].as_bool().unwrap_or(true),
            dnd: prefs["dnd"].as_bool().unwrap_or(false),
            show_cursor: prefs["showCursor"].as_bool().unwrap_or(true),
            cloud_url: active_cloud_url,
            cloud_connected: false,
            avatars: load_avatar_index(&data),
            autostart: crate::platform::autostart_enabled(),
            suppress_control_sfx: false,
            network: None,
            me: MeView { id: String::new(), name: String::new(), tag: String::new(), chosen: false },
            friends: Vec::new(),
            groups: Vec::new(),
            servers: Vec::new(),
            active_server: None,
            active_chat: None,
            messages: Vec::new(),
            drawer_chat: None,
            drawer_messages: Vec::new(),
            typing: Vec::new(),
            call: None,
            incoming_call: None,
            share_sources: Vec::new(),
            voice_prefs,
            mic_testing: false,
            mic_test_level: 0.0,
            audio_inputs,
            audio_outputs,
            invitations: Vec::new(),
            host_for: Vec::new(),
            looking_up: false,
            saving_nick: false,
            mic_test: None,
            chat,
            mesh,
            screen_bridge,
            active_call: None,
            voice_controls: VoiceControls::default(),
            last_knock: HashMap::new(),
            last_call_knock: HashMap::new(),
            typing_map: HashMap::new(),
            declined_calls: HashMap::new(),
            p2p_avatar_peers: HashSet::new(),
            pending_nickname: None,
            retry_nickname_at: None,
            nick_retry_count: 0,
            mail_history: MailHistory::load(&data),
            outbox: friends::Outbox::load(&data),
            outbox_next: Instant::now() + Duration::from_secs(2),
            sending_requests: HashSet::new(),
            identity,
            book,
            inbox: None,
            jobs: mpsc::channel(),
            wake,
            attention: false,
            flash_taskbar: false,
            peer_audio_prefs,
            remote_active_calls: HashMap::new(),
            voice_presence: HashMap::new(),
            last_voice_presence_hb: Instant::now() - Duration::from_secs(60),
            voice_joined_at: 0,
            last_sleep_clocks: crate::platform::system_sleep_clocks_ms(),
            last_call_poll: None,
            call_event_seq: friends::now().saturating_mul(1000),
            call_seq: CallSeqTracker::default(),
            last_voice_sync_req: HashMap::new(),
            last_voice_sync_reply: HashMap::new(),
            recent_call_leaves: HashMap::new(),
            last_leave_reply: HashMap::new(),
            last_server_knock_sweep: Instant::now() - Duration::from_secs(60),
            last_cloud_sync: HashMap::new(),
            pending_voice_join: None,
            last_notify_at: Instant::now() - Duration::from_secs(10),
            hotkey_shared,
            next_announce,
            updater,
            quit: false,
            presence,
            shown_presence: None,
            launched: Instant::now(),
            setup_cancelled: false,
            window_visible,
            window_minimized: false,
            window_focused: window_visible,
            dirty: false,
            last_ui_push: Instant::now() - Duration::from_secs(10),
            interacted: false,
            english: false,
            prefetch_cancel,
            session_active,
            thumb_cache,
            thumb_gen: 0,
            has_camera: crate::screenshare::has_camera(),
            data,
        };
        if app.identity.chosen {
            app.listen();
            // Proactively greet accepted friends so online green dots light up automatically.
            let friend_keys: Vec<[u8; 32]> = app
                .book
                .entries
                .iter()
                .filter(|f| f.status == Status::Friend)
                .filter_map(|f| f.public())
                .collect();
            for key in friend_keys {
                app.knock_peer(key, None, None);
            }
            let mut server_peers = HashSet::new();
            for s in app.chat.servers() {
                for k in s.member_keys() {
                    if k != app.identity.public {
                        server_peers.insert(k);
                    }
                }
            }
            for key in server_peers {
                app.knock_peer(key, None, None);
            }
            for s in app.chat.servers() {
                app.fetch_server_cloud(&s, true);
            }
        }
        app.start_network_check();
        app.sync();
        Ok(app)
    }

    fn start_network_check(&self) {
        let sender = self.jobs.0.clone();
        let wake = self.wake.clone();
        thread::spawn(move || {
            let _ = sender.send(Job::Network(crate::tunnel::diagnose_network()));
            wake();
        });
    }

    fn listen(&mut self) {
        self.inbox = Some(Inbox::listen(
            &self.identity.public,
            self.mail_history.latest(),
            self.wake.clone(),
        ));
    }

    fn announce_if_due(&mut self, now: Instant) {
        if !self.next_announce.is_some_and(|deadline| now >= deadline) {
            return;
        }
        self.next_announce = None;
        let name = self.identity.name.clone();
        let key = self.identity.public;
        let sender = self.jobs.0.clone();
        let wake = self.wake.clone();
        thread::spawn(move || {
            let result = friends::announce(&name, &key);
            let _ = sender.send(Job::Announced { name, result });
            wake();
        });
    }

    fn publish_nickname(&self, name: String) {
        let key = self.identity.public;
        let sender = self.jobs.0.clone();
        let wake = self.wake.clone();
        thread::spawn(move || {
            let result = friends::publish_nickname(&name, &key);
            let _ = sender.send(Job::NickPublished { name, result });
            wake();
        });
    }

    fn retry_nickname_if_due(&mut self, now: Instant) {
        if !self.session_idle() {
            return;
        }
        if self.retry_nickname_at.is_some_and(|deadline| now >= deadline) {
            self.retry_nickname_at = None;
            if let Some(name) = self.pending_nickname.clone() {
                self.publish_nickname(name);
            }
        }
    }

    /// Mirrors identity, friends, groups, and active chat into the serialized state.
    fn sync(&mut self) {
        let my_id = friends::short_id(&self.identity.public);
        self.me = MeView {
            id: my_id.clone(),
            name: self.identity.name.clone(),
            tag: friends::tag_label(&self.identity.name, &self.identity.public),
            chosen: self.identity.chosen,
        };
        let summaries = self.chat.summaries(&my_id);
        let groups_now = self.chat.groups();
        let servers_now = self.chat.servers();
        if let Some(mesh) = &self.mesh {
            let mut allowed: HashSet<[u8; 32]> = self
                .book
                .entries
                .iter()
                .filter(|f| f.status == Status::Friend)
                .filter_map(|f| f.public())
                .collect();
            for g in &groups_now {
                for k in g.member_keys() {
                    if k != self.identity.public {
                        allowed.insert(k);
                    }
                }
            }
            for s in &servers_now {
                for k in s.member_keys() {
                    if k != self.identity.public {
                        allowed.insert(k);
                    }
                }
            }
            mesh.set_allowed_peers(allowed);
            // Build candidate 1-hop E2E relay helpers: prioritize active call participants FIRST
            // so relayed video/voice picks a live mutual peer in the same voice channel.
            let mut helpers: HashMap<[u8; 32], Vec<[u8; 32]>> = HashMap::new();
            let mut link_cluster = |keys: &[[u8; 32]]| {
                for &a in keys {
                    if a == self.identity.public {
                        continue;
                    }
                    let entry = helpers.entry(a).or_default();
                    for &b in keys {
                        if b != a && b != self.identity.public && !entry.contains(&b) {
                            entry.push(b);
                        }
                    }
                }
            };
            if let Some(call) = &self.active_call {
                let mut participants: Vec<[u8; 32]> = call.peers.keys().copied().collect();
                for &r in &call.ringing_peers {
                    if !participants.contains(&r) {
                        participants.push(r);
                    }
                }
                link_cluster(&participants);
            }
            for g in &groups_now {
                link_cluster(&g.member_keys());
            }
            for s in &servers_now {
                link_cluster(&s.member_keys());
            }
            mesh.set_relay_helpers(helpers);

            let mut topics = vec![friends::inbox_topic(&self.identity.public)];
            for s in &servers_now {
                topics.push(friends::server_cloud_topic(&s.key));
            }
            mesh.set_cloud_topics(topics);
            self.cloud_connected = mesh.is_cloud_connected();
        }
        let online = self
            .mesh
            .as_ref()
            .map(|m| m.online_peers())
            .unwrap_or_default();
        let active_call_chat = self.active_call.as_ref().map(|c| c.chat_id.as_str());
        let now = Instant::now();
        self.remote_active_calls.retain(|_, exp| *exp > now);

        self.friends = self
            .book
            .entries
            .iter()
            .filter_map(|f| {
                let key = f.public()?;
                let cid = dm_chat_id(&key);
                let summary = summaries.get(&cid);
                let in_call = self
                    .active_call
                    .as_ref()
                    .is_some_and(|c| c.chat_id == cid && c.peers.contains_key(&key));
                let remote_call = !in_call && self.remote_active_calls.contains_key(&cid);
                Some(FriendView {
                    id: f.id(),
                    chat_id: cid.clone(),
                    name: f.name.clone(),
                    tag: friends::tag_label(&f.name, &key),
                    status: f.status.clone(),
                    sending: self.sending_requests.contains(&key),
                    online: online.contains(&key),
                    unread: summary.map_or(0, |s| s.unread),
                    last_preview: summary.map_or_else(String::new, |s| s.last_preview.clone()),
                    last_ts: summary.map_or(0, |s| s.last_ts),
                    in_call,
                    remote_call,
                })
            })
            .collect();

        self.groups = groups_now
            .into_iter()
            .map(|g| {
                let cid = g.chat_id();
                let summary = summaries.get(&cid);
                let in_call = active_call_chat == Some(cid.as_str());
                let remote_call = !in_call && self.remote_active_calls.contains_key(&cid);
                GroupView {
                    id: g.id,
                    chat_id: cid.clone(),
                    name: g.name,
                    member_count: g.members.len(),
                    unread: summary.map_or(0, |s| s.unread),
                    last_preview: summary.map_or_else(String::new, |s| s.last_preview.clone()),
                    last_ts: summary.map_or(0, |s| s.last_ts),
                    in_call,
                    remote_call,
                }
            })
            .collect();

        self.voice_presence.retain(|_, v| v.expires_at > now);
        let me_b64 = URL_SAFE_NO_PAD.encode(self.identity.public);
        let active_speaking = self
            .active_call
            .as_ref()
            .map(|c| c.voice.speaking_peers())
            .unwrap_or_default();
        let self_speaking = self
            .active_call
            .as_ref()
            .is_some_and(|c| c.voice.self_speaking());
        if let Some(act_srv) = &self.active_server
            && !servers_now.iter().any(|s| &s.id == act_srv)
        {
            self.active_server = None;
        }
        self.servers = servers_now
            .into_iter()
            .map(|s| {
                let is_owner = s.owner == me_b64;
                let owner_id = s
                    .owner_key()
                    .map(|k| friends::short_id(&k))
                    .unwrap_or_default();
                let icon_key = format!("srv_{}", s.id);
                let icon_id = self.avatars.contains_key(&icon_key).then_some(icon_key);
                let invite_code = encode_server_invite(&s, &self.identity.public);
                let mut total_unread = 0u32;
                let mut voice_count = 0usize;
                let channels: Vec<ServerChannelView> = s
                    .channels
                    .iter()
                    .map(|ch| {
                        let cid = server_channel_chat_id(&s.id, &ch.id);
                        let summary = summaries.get(&cid);
                        let unread = if ch.kind == "text" {
                            summary.map_or(0, |sm| sm.unread)
                        } else {
                            0
                        };
                        total_unread = total_unread.saturating_add(unread);
                        let in_call = active_call_chat == Some(cid.as_str());
                        let mut occupants = Vec::new();
                        let mut confirmed_started_at: Option<u64> = None;
                        if ch.kind == "voice" {
                            if in_call && let Some(call) = &self.active_call {
                                if self.voice_joined_at > 0 {
                                    confirmed_started_at = Some(
                                        confirmed_started_at
                                            .map_or(self.voice_joined_at, |t| t.min(self.voice_joined_at)),
                                    );
                                }
                                occupants.push(VoiceOccupantView {
                                    id: my_id.clone(),
                                    name: self.identity.name.clone(),
                                    is_self: true,
                                    muted: self.voice_controls.muted,
                                    deafened: self.voice_controls.deafened,
                                    sharing: call.sharer.is_some(),
                                    speaking: self_speaking,
                                    joined_at: self.voice_joined_at,
                                });
                            }
                            let mut seen_peers = HashSet::new();
                            // Live peers connected in our active call for this voice channel
                            if in_call && let Some(call) = &self.active_call {
                                for (pk, st) in &call.peers {
                                    seen_peers.insert(*pk);
                                    let joined_at = self
                                        .voice_presence
                                        .get(&(s.id.clone(), *pk))
                                        .filter(|vp| vp.channel_id == ch.id)
                                        .map_or(self.voice_joined_at, |vp| vp.joined_at);
                                    if joined_at > 0 {
                                        confirmed_started_at = Some(
                                            confirmed_started_at
                                                .map_or(joined_at, |t| t.min(joined_at)),
                                        );
                                    }
                                    occupants.push(VoiceOccupantView {
                                        id: friends::short_id(pk),
                                        name: self.peer_name(pk),
                                        is_self: false,
                                        muted: st.muted,
                                        deafened: st.deafened,
                                        sharing: st.sharing,
                                        speaking: !st.muted && !st.deafened && active_speaking.contains(pk),
                                        joined_at,
                                    });
                                }
                            }
                            // Remote peers seen via VoicePresence in this voice channel
                            for ((sid, pk), vp) in &self.voice_presence {
                                if sid == &s.id && vp.channel_id == ch.id && !seen_peers.contains(pk) {
                                    occupants.push(VoiceOccupantView {
                                        id: friends::short_id(pk),
                                        name: self.peer_name(pk),
                                        is_self: false,
                                        muted: vp.muted,
                                        deafened: vp.deafened,
                                        sharing: vp.sharing,
                                        speaking: false,
                                        joined_at: vp.joined_at,
                                    });
                                }
                            }
                            occupants.sort_by(|a, b| {
                                b.is_self
                                    .cmp(&a.is_self)
                                    .then_with(|| a.joined_at.cmp(&b.joined_at))
                                    .then_with(|| a.name.cmp(&b.name))
                            });
                            voice_count = voice_count.saturating_add(occupants.len());
                        }
                        let started_at = if in_call {
                            confirmed_started_at
                        } else {
                            occupants
                                .iter()
                                .map(|o| o.joined_at)
                                .filter(|&t| t > 0)
                                .min()
                        };
                        ServerChannelView {
                            id: ch.id.clone(),
                            chat_id: cid,
                            name: ch.name.clone(),
                            kind: ch.kind.clone(),
                            position: ch.position,
                            unread,
                            in_call,
                            occupants,
                            started_at,
                        }
                    })
                    .collect();
                let mut members: Vec<ServerMemberView> = s
                    .members
                    .iter()
                    .filter_map(|m| {
                        let key = friends::parse_public(&m.pubkey)?;
                        let is_self = key == self.identity.public;
                        let name = if is_self {
                            self.identity.name.clone()
                        } else if !m.name.is_empty() {
                            self.book
                                .find(&key)
                                .map(|f| f.name.clone())
                                .unwrap_or_else(|| m.name.clone())
                        } else {
                            self.peer_name(&key)
                        };
                        Some(ServerMemberView {
                            id: friends::short_id(&key),
                            pubkey: m.pubkey.clone(),
                            name,
                            is_owner: m.pubkey == s.owner,
                            is_self,
                            online: is_self || online.contains(&key),
                        })
                    })
                    .collect();
                members.sort_by(|a, b| {
                    b.is_owner
                        .cmp(&a.is_owner)
                        .then_with(|| b.online.cmp(&a.online))
                        .then_with(|| a.name.cmp(&b.name))
                });
                ServerView {
                    id: s.id,
                    name: s.name,
                    owner_id,
                    is_owner,
                    icon_id,
                    invite_code,
                    unread: total_unread,
                    voice_active: voice_count > 0,
                    voice_count,
                    channels,
                    members,
                }
            })
            .collect();

        if let Some(cid) = &self.active_chat {
            self.messages = self.chat.messages_for_user(cid, 150, &my_id);
            let now = Instant::now();
            self.typing = self
                .typing_map
                .iter()
                .filter(|((c, _), exp)| c == cid && **exp > now)
                .map(|((_, k), _)| self.peer_name(k))
                .collect();
        } else {
            self.messages.clear();
            self.typing.clear();
        }
        if let Some(dcid) = &self.drawer_chat {
            self.drawer_messages = self.chat.messages_for_user(dcid, 100, &my_id);
        } else {
            self.drawer_messages.clear();
        }
        self.sync_call_view();
    }

    fn sync_call_view(&mut self) {
        let Some(call) = &self.active_call else {
            self.call = None;
            return;
        };
        let mut speaking = call.voice.speaking_peers();
        // Mute and deafen override the speech indicator's short hold immediately.
        speaking.retain(|key| call.peers.get(key).is_some_and(|p| !p.muted && !p.deafened));
        let self_speaking = !self.voice_controls.muted && !self.voice_controls.deafened
            && call.voice.self_speaking();
        let mic_level = call.voice.mic_level();
        let mut participants = Vec::with_capacity(call.peers.len() + call.ringing_peers.len() + 1);
        participants.push(CallParticipantView {
            id: friends::short_id(&self.identity.public),
            name: self.identity.name.clone(),
            is_self: true,
            muted: self.voice_controls.muted,
            deafened: self.voice_controls.deafened,
            speaking: self_speaking,
            sharing: call.sharer.is_some(),
            ringing: false,
            volume: 1.0,
            local_muted: false,
            rtt_ms: None,
        });
        for (key, st) in &call.peers {
            let name = self.peer_name(key);
            let rtt_ms = self.mesh.as_ref().and_then(|m| m.peer_rtt_ms(key));
            participants.push(CallParticipantView {
                id: friends::short_id(key),
                name,
                is_self: false,
                muted: st.muted,
                deafened: st.deafened,
                speaking: speaking.contains(key),
                sharing: st.sharing,
                ringing: false,
                volume: call.voice.peer_volume(key),
                local_muted: call.voice.peer_muted(key),
                rtt_ms,
            });
        }
        let still_ringing = call.started_at.elapsed() < Duration::from_secs(45);
        let mut any_ringing = false;
        if still_ringing {
            let mut ring_list: Vec<[u8; 32]> = call
                .ringing_peers
                .iter()
                .copied()
                .filter(|k| !call.peers.contains_key(k))
                .collect();
            ring_list.sort();
            for key in ring_list {
                any_ringing = true;
                let name = self.peer_name(&key);
                participants.push(CallParticipantView {
                    id: friends::short_id(&key),
                    name,
                    is_self: false,
                    muted: false,
                    deafened: false,
                    speaking: false,
                    sharing: false,
                    ringing: true,
                    volume: 1.0,
                    local_muted: false,
                    rtt_ms: None,
                });
            }
        }
        let outgoing_ringing = any_ringing && call.peers.is_empty();
        let watching = *call.watching_screen.lock().unwrap_or_else(|e| e.into_inner());
        let watching_valid = watching.filter(|k| call.streams.contains_key(k));
        let watching_info = watching_valid.and_then(|k| call.streams.get(&k).copied());
        let screen_sharer = watching_valid.map(|k| self.peer_name(&k));
        let watching_id = watching_valid.map(|k| friends::short_id(&k));
        let screen_url = (!call.streams.is_empty())
            .then(|| self.screen_bridge.as_ref().map(|b| b.url.clone()))
            .flatten();

        let mut streams: Vec<ScreenStreamView> = call
            .streams
            .iter()
            .map(|(k, info)| ScreenStreamView {
                id: friends::short_id(k),
                stream_id: format!("{:016x}", stream_id_for(k)),
                name: self.peer_name(k),
                is_self: *k == self.identity.public,
                width: info.width,
                height: info.height,
                fps: info.fps,
                volume: if *k == self.identity.public {
                    1.0
                } else {
                    call.voice.peer_screen_volume(k)
                },
            })
            .collect();
        streams.sort_by(|a, b| a.is_self.cmp(&b.is_self).then_with(|| a.name.cmp(&b.name)));

        let any_direct = self
            .mesh
            .as_ref()
            .is_some_and(|m| call.peers.keys().any(|k| m.is_direct(k)));
        let rtts: Vec<f64> = participants.iter().filter_map(|p| p.rtt_ms).collect();
        let cloud_rtt = self.mesh.as_ref().and_then(|m| m.cloud_rtt_ms());
        let (avg_rtt_ms, connection_state) = if !rtts.is_empty() {
            let avg = rtts.iter().sum::<f64>() / rtts.len() as f64;
            (Some(avg), if any_direct { "direct" } else { "relay" })
        } else if !call.peers.is_empty() {
            (cloud_rtt, if any_direct { "direct" } else { "relay" })
        } else if call.chat_id.starts_with("srv:") {
            let ready = self
                .mesh
                .as_ref()
                .is_some_and(|m| m.is_cloud_connected() || !m.online_peers().is_empty());
            (cloud_rtt, if ready { "ready" } else { "connecting" })
        } else {
            (None, "connecting")
        };

        // Mirror live speaking state into the active server voice channel's occupant list.
        if let Some((sid, ch_id)) = parse_server_chat_id(&call.chat_id)
            && let Some(srv) = self.servers.iter_mut().find(|s| s.id == sid)
            && let Some(ch) = srv.channels.iter_mut().find(|c| c.id == ch_id)
        {
            let speaking_ids: HashSet<String> = speaking.iter().map(friends::short_id).collect();
            for occ in &mut ch.occupants {
                occ.speaking = if occ.is_self {
                    self_speaking
                } else {
                    speaking_ids.contains(&occ.id)
                };
            }
        }

        let lobby = if call.hosting_lobby && (self.host.session.is_some() || self.setup.session.is_some()) {
            Some(CallLobbyView {
                host_id: friends::short_id(&self.identity.public),
                host_name: self.identity.name.clone(),
                is_self: true,
                starting: self.setup.session.is_some() || self.host.phase == Phase::Working,
                live: matches!(self.host.phase, Phase::Invite | Phase::Live),
            })
        } else if let Some((hk, hname, _)) = &call.remote_lobby {
            Some(CallLobbyView {
                host_id: friends::short_id(hk),
                host_name: hname.clone(),
                is_self: false,
                starting: false,
                live: true,
            })
        } else {
            None
        };

        self.call = Some(CallView {
            call_id: call.call_id.clone(),
            chat_id: call.chat_id.clone(),
            title: call.title.clone(),
            muted: self.voice_controls.muted,
            deafened: self.voice_controls.deafened,
            sharing: call.sharer.as_ref().is_some_and(|s| !s.is_camera),
            camera_on: call.sharer.as_ref().is_some_and(|s| s.is_camera),
            has_camera: self.has_camera,
            screen_url,
            screen_sharer,
            watching_id,
            preview_self: call.preview_self,
            streams,
            screen_width: watching_info.map_or(1920, |i| i.width),
            screen_height: watching_info.map_or(1080, |i| i.height),
            screen_fps: watching_info.map_or(60, |i| i.fps),
            mic_level,
            self_speaking,
            outgoing_ringing,
            avg_rtt_ms,
            connection_state,
            lobby,
            participants,
        });
    }

    fn peer_name(&self, key: &[u8; 32]) -> String {
        if *key == self.identity.public {
            return self.identity.name.clone();
        }
        if let Some(f) = self.book.find(key) {
            return f.name.clone();
        }
        if let Some(name) = self.chat.server_member_name(&URL_SAFE_NO_PAD.encode(key)) {
            return name;
        }
        friends::short_id(key)
    }

    /// A group chat ID (`grp:<uuid>`) may only be used by a peer that is a
    /// member of that group. Without this check any friend who remembers the
    /// UUID could read or write the group after leaving it.
    fn group_member(&self, chat_id: &str, key: &[u8; 32]) -> bool {
        chat_id
            .strip_prefix("grp:")
            .and_then(|id| self.chat.group(id))
            .is_some_and(|group| group.member_keys().contains(key))
    }

    fn is_server_peer(&self, key: &[u8; 32]) -> bool {
        self.chat
            .servers()
            .iter()
            .any(|s| s.member_keys().contains(key))
    }

    fn is_group_peer(&self, key: &[u8; 32]) -> bool {
        self.chat
            .groups()
            .iter()
            .any(|g| g.member_keys().contains(key))
    }

    fn server_member(&self, server_id: &str, key: &[u8; 32]) -> bool {
        self.chat
            .server(server_id)
            .is_some_and(|s| s.member_keys().contains(key))
    }

    fn apply_server_icon_bytes(&mut self, server_id: &str, icon_b64: Option<&str>) {
        let icon_key = format!("srv_{server_id}");
        match icon_b64 {
            Some(b64) if !b64.is_empty() => {
                use base64::engine::general_purpose::STANDARD;
                if let Ok(bytes) = STANDARD.decode(b64.as_bytes())
                    && bytes.len() <= 96 * 1024
                    && let Some(ver) = save_avatar_bytes(&self.data, &icon_key, &bytes)
                {
                    self.avatars.insert(icon_key, ver);
                }
            }
            _ => {
                let _ = fs::remove_file(self.data.join("avatars").join(format!("{icon_key}.img")));
                self.avatars.remove(&icon_key);
            }
        }
    }

    fn broadcast_server_sync(&self, server: &Server, include_mail_fallback: bool) {
        let packet = MeshPacket::ServerSync {
            server_id: server.id.clone(),
            name: server.name.clone(),
            owner: server.owner.clone(),
            key: server.key_b64(),
            rev: server.rev,
            icon_b64: server.icon_b64.clone(),
            channels: server.channels.clone(),
            members: server.members.clone(),
        };
        let invite_msg = include_mail_fallback.then(|| Message::ServerInvite {
            server_id: server.id.clone(),
            name: server.name.clone(),
            owner: server.owner.clone(),
            key: server.key_b64(),
            rev: server.rev,
            channels: server.channels.clone(),
            members: server.members.clone(),
        });
        for peer in server.member_keys() {
            if peer == self.identity.public {
                continue;
            }
            if let Some(m) = &self.mesh {
                m.send_packet(peer, packet.clone());
            }
            // Always send durable mailbox ServerInvite when requested (e.g. server creation),
            // even if direct QUIC looks open: guarantees delivery across reconnects & offline races.
            if let Some(msg) = &invite_msg {
                self.tell(&peer, msg);
            }
        }
    }

    /// Publishes 1 E2E-encrypted structural snapshot to the server's zero-cost shared cloud topic
    /// so offline members and brand-new link joiners always get the latest channels & members.
    fn publish_server_snapshot(&self, server: &Server) {
        friends::publish_server_event(
            &server.key,
            &ServerCloudEvent::Snapshot {
                server_id: server.id.clone(),
                name: server.name.clone(),
                owner: server.owner.clone(),
                rev: server.rev,
                channels: server.channels.clone(),
                members: server.members.clone(),
                at: friends::now(),
            },
        );
    }

    fn fetch_server_cloud(&mut self, server: &Server, force: bool) {
        if !force
            && self
                .last_cloud_sync
                .get(&server.id)
                .is_some_and(|at| at.elapsed() < Duration::from_secs(60))
        {
            return;
        }
        self.last_cloud_sync.insert(server.id.clone(), Instant::now());
        let server_id = server.id.clone();
        let key = server.key;
        let tx = self.jobs.0.clone();
        let wake = self.wake.clone();
        thread::spawn(move || {
            if let Ok(events) = friends::fetch_server_events(&key) {
                let _ = tx.send(Job::ServerCloudFetched { server_id, events });
                wake();
            }
        });
    }

    /// Catches up any DMs, friend requests, invites, or knocks stored in DuoLink Cloud D1
    /// while offline or while Cloud WSS was reconnecting. Marks events older than 45 s as
    /// `stale` so backlog knocks never trigger phantom calls while messages/invites always land.
    fn fetch_cloud_inbox(&self) {
        let Some(cloud) = crate::infra::cloud_url() else {
            return;
        };
        let topic = friends::inbox_topic(&self.identity.public);
        let tx = self.jobs.0.clone();
        let wake = self.wake.clone();
        thread::spawn(move || {
            if let Ok(raw) = crate::infra::history_custom(&cloud, &topic, "8") {
                let now_s = friends::now();
                let latest_t = raw.iter().map(|e| e.time).max().unwrap_or(0);
                let ref_now = now_s.max(latest_t);
                let events: Vec<Incoming> = raw
                    .into_iter()
                    .filter(|e| e.topic == topic && !e.message.is_empty())
                    .map(|e| Incoming {
                        time: e.time,
                        text: e.message,
                        stale: e.time > 0 && ref_now.saturating_sub(e.time) > 45,
                    })
                    .collect();
                if !events.is_empty() {
                    let _ = tx.send(Job::CloudInboxFetched { events });
                    wake();
                }
            }
        });
    }

    fn apply_server_cloud_events(
        &mut self,
        view: &WebView,
        server_id: &str,
        events: Vec<(u64, ServerCloudEvent)>,
        refresh_snapshot: bool,
    ) -> bool {
        let Some(mut srv) = self.chat.server(server_id) else {
            return false;
        };
        let me_b64 = URL_SAFE_NO_PAD.encode(self.identity.public);
        let mut srv_dirty = false;
        let mut changed = false;
        let mut newest_snap_ts = 0u64;
        let mut newest_snap_rev = 0u64;
        let mut kicked_self = false;
        for (ev_ts, ev) in events {
            match ev {
                ServerCloudEvent::Snapshot {
                    server_id: sid,
                    name,
                    owner,
                    rev,
                    channels,
                    members,
                    at,
                } if sid == server_id && owner == srv.owner => {
                    newest_snap_ts = newest_snap_ts.max(at.max(ev_ts));
                    newest_snap_rev = newest_snap_rev.max(rev);
                    let clean_name = name.trim();
                    if clean_name.is_empty() || clean_name.chars().count() > 40 {
                        continue;
                    }
                    let clean_channels = sanitize_server_channels(channels);
                    let clean_members = sanitize_server_members(members);
                    if rev > srv.rev {
                        if !clean_members.iter().any(|m| m.pubkey == me_b64) && srv.rev > 0 {
                            kicked_self = true;
                            break;
                        }
                        srv.name = clean_name.to_owned();
                        if !clean_channels.is_empty() {
                            srv.channels = clean_channels;
                        }
                        srv.members = clean_members;
                        if !srv.members.iter().any(|m| m.pubkey == me_b64) {
                            srv.members.push(ServerMember {
                                pubkey: me_b64.clone(),
                                name: self.identity.name.clone(),
                            });
                        }
                        srv.rev = rev;
                        srv_dirty = true;
                    } else if rev == srv.rev {
                        for m in clean_members {
                            if !srv.members.iter().any(|em| em.pubkey == m.pubkey) {
                                srv.members.push(m);
                                srv_dirty = true;
                            }
                        }
                    }
                }
                ServerCloudEvent::Join { server_id: sid, pubkey, name, .. } if sid == server_id => {
                    if let Some(pk) = friends::parse_public(&pubkey) {
                        let canonical = URL_SAFE_NO_PAD.encode(pk);
                        let clean: String = name.trim().chars().take(32).collect();
                        if !srv.members.iter().any(|m| m.pubkey == canonical)
                            && srv.members.len() < 128
                        {
                            srv.members.push(ServerMember {
                                pubkey: canonical,
                                name: if clean.is_empty() {
                                    friends::short_id(&pk)
                                } else {
                                    clean
                                },
                            });
                            srv_dirty = true;
                        }
                    }
                }
                ServerCloudEvent::Leave { server_id: sid, pubkey, .. }
                    if sid == server_id && pubkey != me_b64 && pubkey != srv.owner =>
                {
                    let before = srv.members.len();
                    srv.members.retain(|m| m.pubkey != pubkey);
                    if srv.members.len() != before {
                        srv_dirty = true;
                    }
                }
                ServerCloudEvent::Kick { server_id: sid, target, by, .. }
                    if sid == server_id && by == srv.owner =>
                {
                    if target == me_b64 {
                        kicked_self = true;
                        break;
                    }
                    let before = srv.members.len();
                    srv.members.retain(|m| m.pubkey != target);
                    if srv.members.len() != before {
                        srv_dirty = true;
                    }
                }
                ServerCloudEvent::Msg {
                    server_id: sid,
                    channel_id,
                    id,
                    sender_pubkey,
                    sender_name,
                    body,
                    at,
                    reply_to,
                } if sid == server_id => {
                    if let Some(pk) = friends::parse_public(&sender_pubkey)
                        && srv.has_channel(&channel_id)
                        && !body.trim().is_empty()
                        && body.chars().count() <= 4000
                    {
                        let cid = server_channel_chat_id(server_id, &channel_id);
                        let msg = ChatMessage {
                            id,
                            chat_id: cid.clone(),
                            sender: friends::short_id(&pk),
                            sender_name: sender_name.chars().take(32).collect(),
                            ts: at.min(friends::now().saturating_add(300)),
                            kind: "text".into(),
                            body,
                            meta: None,
                            reply_to: reply_to.filter(|r| !r.is_empty() && r.len() <= 64),
                            ..Default::default()
                        };
                        if self.chat.insert_message(&msg).unwrap_or(false) {
                            self.message_arrived(&cid, msg.ts);
                            changed = true;
                        }
                    }
                }
                _ => {}
            }
        }
        if kicked_self {
            let _ = self.chat.delete_server(server_id);
            self.apply_server_icon_bytes(server_id, None);
            self.voice_presence.retain(|(sid, _), _| sid != server_id);
            if self.active_server.as_deref() == Some(server_id) {
                self.active_server = None;
            }
            return true;
        }
        if srv_dirty {
            let _ = self.chat.upsert_server(&srv);
            // Refresh allowed peers & relay helpers right away so newly discovered
            // server members' packets (VoicePresence / CallJoin) are accepted immediately.
            self.sync();
            for peer in srv.member_keys() {
                if peer != self.identity.public {
                    self.knock_peer(peer, None, None);
                }
            }
            self.request_server_voice_sync(server_id, true);
            if self
                .active_call
                .as_ref()
                .and_then(|c| parse_server_chat_id(&c.chat_id))
                .is_some_and(|(sid, _)| sid == server_id)
            {
                self.broadcast_voice_presence();
            }
            changed = true;
        }
        if refresh_snapshot {
            let now_s = friends::now();
            if srv.rev > 0
                && (newest_snap_rev < srv.rev || now_s.saturating_sub(newest_snap_ts) >= 6 * 3600)
            {
                self.publish_server_snapshot(&srv);
            }
        }
        if let Some((p_sid, p_vc)) = self.pending_voice_join.clone()
            && p_sid == server_id
            && srv.channel(&p_vc).is_some_and(|c| c.kind == "voice")
        {
            self.pending_voice_join = None;
            let cid = server_channel_chat_id(&p_sid, &p_vc);
            self.active_server = Some(p_sid);
            self.active_chat = Some(cid.clone());
            let _ = self.start_call(cid, None, true, view);
            changed = true;
        }
        changed
    }

    fn next_call_seq(&mut self) -> u64 {
        self.call_event_seq = self.call_event_seq.saturating_add(1);
        self.call_event_seq
    }

    fn send_voice_presence_to(&mut self, server_id: &str, peer: [u8; 32]) {
        if peer == self.identity.public {
            return;
        }
        let active_in_srv = self.active_call.as_ref().and_then(|call| {
            parse_server_chat_id(&call.chat_id)
                .filter(|(sid, _)| *sid == server_id)
                .map(|(_, cid)| {
                    (
                        cid.to_owned(),
                        call.sharer.is_some(),
                        call.started_at.elapsed().as_secs(),
                    )
                })
        });
        let seq = self.next_call_seq();
        let Some(mesh) = &self.mesh else { return };
        let pkt = match active_in_srv {
            Some((ch_id, sharing, elapsed_secs)) => MeshPacket::VoicePresence {
                server_id: server_id.to_owned(),
                channel_id: Some(ch_id),
                muted: self.voice_controls.muted,
                deafened: self.voice_controls.deafened,
                sharing,
                joined_at: self.voice_joined_at,
                seq,
                elapsed_secs: Some(elapsed_secs),
            },
            None => MeshPacket::VoicePresence {
                server_id: server_id.to_owned(),
                channel_id: None,
                muted: false,
                deafened: false,
                sharing: false,
                joined_at: 0,
                seq,
                elapsed_secs: None,
            },
        };
        mesh.send_packet(peer, pkt);
    }

    fn request_server_voice_sync(&mut self, server_id: &str, force: bool) {
        if !force
            && self
                .last_voice_sync_req
                .get(server_id)
                .is_some_and(|at| at.elapsed() < Duration::from_secs(2))
        {
            return;
        }
        let Some(server) = self.chat.server(server_id) else {
            return;
        };
        let members = server.member_keys();
        self.last_voice_sync_req.insert(server_id.to_owned(), Instant::now());
        let Some(mesh) = &self.mesh else { return };
        let pkt = MeshPacket::VoiceSyncReq {
            server_id: server_id.to_owned(),
        };
        for peer in members {
            if peer != self.identity.public {
                mesh.send_packet(peer, pkt.clone());
            }
        }
    }

    fn request_all_voice_sync(&mut self, force: bool) {
        let server_ids: Vec<String> = self.chat.servers().into_iter().map(|s| s.id).collect();
        for sid in server_ids {
            self.request_server_voice_sync(&sid, force);
        }
    }

    fn recently_left_call(&self, call_id: &str, peer: &[u8; 32]) -> bool {
        self.recent_call_leaves
            .get(&(call_id.to_owned(), *peer))
            .is_some_and(|at| at.elapsed() < Duration::from_secs(8))
    }

    fn broadcast_voice_presence(&mut self) {
        let Some(call) = &self.active_call else { return };
        let Some((sid, cid)) = parse_server_chat_id(&call.chat_id) else {
            return;
        };
        let sid = sid.to_owned();
        let cid = cid.to_owned();
        let sharing = call.sharer.is_some();
        let elapsed_secs = call.started_at.elapsed().as_secs();
        let Some(server) = self.chat.server(&sid) else {
            return;
        };
        let members = server.member_keys();
        let seq = self.next_call_seq();
        let Some(mesh) = &self.mesh else { return };
        let pkt = MeshPacket::VoicePresence {
            server_id: sid,
            channel_id: Some(cid),
            muted: self.voice_controls.muted,
            deafened: self.voice_controls.deafened,
            sharing,
            joined_at: self.voice_joined_at,
            seq,
            elapsed_secs: Some(elapsed_secs),
        };
        for peer in members {
            if peer != self.identity.public {
                mesh.send_packet(peer, pkt.clone());
            }
        }
    }

    /// Resolve an incoming chat ID against the sender. Direct messages require
    /// an active friendship; group and server channel IDs are accepted only from current members.
    fn incoming_chat_id(&self, chat_id: &str, from: &[u8; 32]) -> Option<String> {
        if chat_id.starts_with("grp:") {
            self.group_member(chat_id, from).then(|| chat_id.to_owned())
        } else if let Some((sid, cid)) = parse_server_chat_id(chat_id) {
            self.chat
                .server(sid)
                .is_some_and(|s| s.member_keys().contains(from) && s.has_channel(cid))
                .then(|| chat_id.to_owned())
        } else if self
            .book
            .find(from)
            .is_some_and(|f| f.status == Status::Friend)
        {
            Some(dm_chat_id(from))
        } else {
            None
        }
    }

    fn chat_recipients(&self, chat_id: &str) -> Vec<[u8; 32]> {
        if let Some(short) = chat_id.strip_prefix("dm:") {
            return self
                .friend(short)
                .map(|(_, k)| vec![k])
                .unwrap_or_default();
        }
        if let Some(gid) = chat_id.strip_prefix("grp:")
            && let Some(group) = self.chat.group(gid)
        {
            return group
                .member_keys()
                .into_iter()
                .filter(|k| *k != self.identity.public)
                .collect();
        }
        if let Some((sid, _)) = parse_server_chat_id(chat_id)
            && let Some(server) = self.chat.server(sid)
        {
            return server
                .member_keys()
                .into_iter()
                .filter(|k| *k != self.identity.public)
                .collect();
        }
        Vec::new()
    }

    fn chat_title(&self, chat_id: &str) -> String {
        if let Some(short) = chat_id.strip_prefix("dm:") {
            return self
                .friend(short)
                .map(|(f, _)| f.name)
                .unwrap_or_else(|| short.to_owned());
        }
        if let Some(gid) = chat_id.strip_prefix("grp:")
            && let Some(group) = self.chat.group(gid)
        {
            return group.name;
        }
        if let Some((sid, cid)) = parse_server_chat_id(chat_id)
            && let Some(server) = self.chat.server(sid)
        {
            if let Some(ch) = server.channel(cid) {
                return format!("{} · {}", ch.name, server.name);
            }
            return server.name;
        }
        "Звонок".into()
    }

    fn knock_peer(&mut self, peer: [u8; 32], call_id: Option<String>, chat_id: Option<String>) {
        if call_id.is_some() {
            self.knock_peer_urgent(peer, call_id, chat_id, false);
            return;
        }
        let Some(mesh) = &self.mesh else { return };
        if mesh.is_direct(&peer) {
            // Directly connected over QUIC: forget past attempts so a later disconnect knocks at once.
            self.last_knock.remove(&peer);
            return;
        }
        // Background presence knocks share the public signalling quota: back off slowly.
        let (attempt, at) = self
            .last_knock
            .get(&peer)
            .copied()
            .unwrap_or((0, Instant::now() - Duration::from_secs(3600)));
        let wait = Duration::from_secs(30).saturating_mul(1u32 << attempt.min(3));
        if at.elapsed() < wait {
            return;
        }
        self.last_knock.insert(peer, (attempt.saturating_add(1), Instant::now()));
        let (addrs, cert_fp) = mesh.local_candidates();
        self.tell(
            &peer,
            &Message::PeerKnock {
                addrs,
                cert_fp,
                call_id: None,
                chat_id: None,
            },
        );
    }

    /// Priority call signalling / NAT hole-punch knock: never blocked by the
    /// background presence backoff (`last_knock`), so clicking Call or Accept
    /// always delivers fresh UDP candidates & ring notification immediately.
    fn knock_peer_urgent(
        &mut self,
        peer: [u8; 32],
        call_id: Option<String>,
        chat_id: Option<String>,
        force: bool,
    ) {
        let Some(mesh) = &self.mesh else { return };
        if !force
            && self
                .last_call_knock
                .get(&peer)
                .is_some_and(|at| at.elapsed() < Duration::from_secs(4))
        {
            return;
        }
        self.last_call_knock.insert(peer, Instant::now());
        let (addrs, cert_fp) = mesh.local_candidates();
        self.tell(
            &peer,
            &Message::PeerKnock {
                addrs,
                cert_fp,
                call_id,
                chat_id,
            },
        );
    }

    fn canonical_call_id(&self, chat_id: &str) -> String {
        if let Some(short) = chat_id.strip_prefix("dm:")
            && let Some((_, peer_key)) = self.friend(short)
        {
            let a = friends::short_id(&self.identity.public);
            let b = friends::short_id(&peer_key);
            return if a <= b {
                format!("call:dm:{a}:{b}")
            } else {
                format!("call:dm:{b}:{a}")
            };
        }
        format!("call:{chat_id}")
    }

    fn start_call(
        &mut self,
        chat_id: String,
        call_id_override: Option<String>,
        was_incoming: bool,
        view: &WebView,
    ) -> Result<()> {
        self.mic_test = None;
        self.mic_testing = false;
        self.mic_test_level = 0.0;
        self.stop_active_call();
        let incoming_match = self
            .incoming_call
            .as_ref()
            .is_some_and(|ic| ic.chat_id == chat_id);
        let was_incoming = was_incoming || incoming_match;
        let call_id_from_incoming = if incoming_match {
            self.incoming_call
                .take()
                .map(|ic| ic.call_id)
                .filter(|id| !id.is_empty())
        } else {
            None
        };
        let Some(mesh) = self.mesh.clone() else {
            toast(view, "P2P-сеть недоступна.")?;
            return Ok(());
        };
        let call_id = call_id_override
            .or(call_id_from_incoming)
            .unwrap_or_else(|| self.canonical_call_id(&chat_id));
        let call_hash = call_id_hash(&call_id);
        let title = self.chat_title(&chat_id);
        let voice = VoiceEngine::start(
            mesh.clone(), call_hash, self.voice_prefs.clone(),
            self.voice_controls.muted, self.voice_controls.deafened,
        );
        self.apply_saved_peer_audio(&voice);
        self.hotkey_shared.in_call.store(true, Ordering::Relaxed);
        self.remote_active_calls.remove(&chat_id);
        self.declined_calls.remove(&chat_id);
        let is_voice_channel = chat_id.starts_with("srv:");
        let recipients = self.chat_recipients(&chat_id);
        let join_seq = self.next_call_seq();
        for &peer in &recipients {
            let direct = mesh.is_direct(&peer);
            // ALWAYS deliver CallJoin immediately over our 3-tier hybrid mesh
            // (Direct QUIC -> 1-hop Peer Relay -> 50ms Cloud WSS) so no peer ever misses
            // an incoming call just because they weren't yet marked `is_online`.
            mesh.send_packet(
                peer,
                MeshPacket::CallJoin {
                    call_id: call_id.clone(),
                    chat_id: chat_id.clone(),
                    seq: join_seq,
                },
            );
            if !direct {
                if is_voice_channel {
                    // Server voice channel: never ring offline members (call_id = None),
                    // but immediately punch direct UDP NAT instead of waiting on 30-240s backoff.
                    self.knock_peer_urgent(peer, None, None, true);
                } else {
                    // Peer is not yet on direct QUIC: send an immediate unthrottled call knock
                    // with our UDP candidates so both sides punch NAT simultaneously.
                    self.knock_peer_urgent(peer, Some(call_id.clone()), Some(chat_id.clone()), true);
                }
            }
        }
        // Do not stream live mic audio until peers explicitly join via CallJoin.
        voice.set_peers(Vec::new());

        let watching_screen = Arc::new(Mutex::new(None));
        let preview_self = true;
        if let Some(bridge) = self.screen_bridge.clone() {
            bridge.clear();
            let expected_hash = call_hash;
            mesh.set_video_sink(Some(Arc::new(move |from, hash, fid, keyframe, ts_ms, data| {
                if hash == expected_hash {
                    bridge.push_frame(
                        stream_id_for(&from),
                        fid,
                        keyframe,
                        ts_ms,
                        // The mesh stream does not carry the encoded size.
                        // 0 means "unknown": the UI lets the decoder read it
                        // from the H.264 SPS. Hardcoding 1920x1080 mis-sizes
                        // 720p and ultrawide shares.
                        0,
                        0,
                        &data,
                    );
                }
            })));
        }

        let ringing_peers: HashSet<[u8; 32]> = if was_incoming || is_voice_channel {
            HashSet::new()
        } else {
            recipients.iter().copied().collect()
        };
        let now = Instant::now();
        self.voice_joined_at = friends::now();
        self.last_voice_presence_hb = now;
        self.last_call_poll = Some(now);
        self.has_camera = crate::screenshare::has_camera();
        self.active_call = Some(ActiveCall {
            call_id,
            call_hash,
            chat_id,
            title,
            peers: HashMap::new(),
            ringing_peers,
            declined_peers: HashSet::new(),
            streams: HashMap::new(),
            watching_screen,
            preview_self,
            voice,
            sharer: None,
            hosting_lobby: false,
            announced_lobby_code: None,
            remote_lobby: None,
            started_at: now,
            last_retry: now,
            last_call_hb: now,
        });
        if is_voice_channel {
            self.broadcast_voice_presence();
            if let Some((sid, _)) = self
                .active_call
                .as_ref()
                .and_then(|c| parse_server_chat_id(&c.chat_id))
                .map(|(s, c)| (s.to_owned(), c.to_owned()))
            {
                self.request_server_voice_sync(&sid, true);
            }
        }
        self.sync();
        Ok(())
    }

    fn set_watching_screen(&mut self, target: Option<[u8; 32]>) {
        let Some(call) = self.active_call.as_mut() else {
            return;
        };
        let valid = target.filter(|k| call.streams.contains_key(k));
        *call.watching_screen.lock().unwrap_or_else(|e| e.into_inner()) = valid;
        call.voice
            .set_watched_screen(valid.filter(|k| *k != self.identity.public));
        // Watching is only about requesting a fresh keyframe from a remote
        // stream; never clear `ScreenBridge` here or other streams lose their
        // cached keyframes on multi-stream calls.
        if let Some(k) = valid
            && k != self.identity.public
            && let Some(mesh) = &self.mesh
        {
            mesh.send_packet(k, MeshPacket::ScreenKeyframeReq { call_id: call.call_id.clone() });
        }
    }

    fn start_screen_share(&mut self, cfg: ShareConfig, view: &WebView) -> Result<()> {
        let Some(call) = self.active_call.as_mut() else {
            toast(view, "Сначала начните звонок.")?;
            return Ok(());
        };
        let (Some(mesh), Some(bridge)) = (self.mesh.clone(), self.screen_bridge.clone()) else {
            toast(view, "Трансляция недоступна.")?;
            return Ok(());
        };
        let had_previous = call.sharer.take().is_some();
        let viewers: Vec<[u8; 32]> = call.peers.keys().copied().collect();
        let self_sid = stream_id_for(&self.identity.public);
        let is_camera = cfg.source_id.starts_with("camera");
        match ScreenSharer::start(mesh.clone(), bridge.clone(), call.call_hash, self_sid, cfg, viewers) {
            Ok(sharer) => {
                let (w, h, fps) = (sharer.width, sharer.height, sharer.fps);
                call.streams.insert(self.identity.public, StreamInfo { width: w, height: h, fps });
                call.sharer = Some(sharer);
                for peer in call.peers.keys() {
                    mesh.send_packet(
                        *peer,
                        MeshPacket::ScreenStart {
                            call_id: call.call_id.clone(),
                            width: w,
                            height: h,
                            fps,
                        },
                    );
                }
            }
            Err(error) => {
                call.streams.remove(&self.identity.public);
                if had_previous {
                    bridge.remove_stream(self_sid);
                    for peer in call.peers.keys() {
                        mesh.send_packet(
                            *peer,
                            MeshPacket::ScreenStop {
                                call_id: call.call_id.clone(),
                            },
                        );
                    }
                }
                let prefix = if is_camera { "Не удалось включить камеру" } else { "Не удалось запустить трансляцию" };
                toast(view, &format!("{prefix}: {error:#}"))?;
            }
        }
        self.broadcast_voice_presence();
        self.sync_call_view();
        Ok(())
    }

    fn stop_screen_share(&mut self) {
        if let Some(call) = self.active_call.as_mut()
            && call.sharer.take().is_some()
        {
            call.streams.remove(&self.identity.public);
            if let Some(bridge) = &self.screen_bridge {
                bridge.remove_stream(stream_id_for(&self.identity.public));
            }
            if let Some(mesh) = &self.mesh {
                for peer in call.peers.keys() {
                    mesh.send_packet(
                        *peer,
                        MeshPacket::ScreenStop {
                            call_id: call.call_id.clone(),
                        },
                    );
                }
            }
        }
        self.broadcast_voice_presence();
        self.sync_call_view();
    }

    fn stop_active_call(&mut self) {
        self.hotkey_shared.in_call.store(false, Ordering::Relaxed);
        if let Some(call) = self.active_call.take() {
            let leave_seq = self.next_call_seq();
            if let Some(mesh) = &self.mesh {
                mesh.set_voice_sink(None);
                mesh.set_video_sink(None);
                // Tell everyone we are leaving: all chat/channel recipients, peers who joined,
                // those still ringing, and any voice-channel occupants who may have seen our CallJoin.
                let mut leave_targets: HashSet<[u8; 32]> = call
                    .peers
                    .keys()
                    .copied()
                    .chain(call.ringing_peers.iter().copied())
                    .chain(self.chat_recipients(&call.chat_id))
                    .collect();
                if let Some((sid, cid)) = parse_server_chat_id(&call.chat_id) {
                    for ((vp_sid, pk), vp) in &self.voice_presence {
                        if vp_sid == sid && vp.channel_id == cid {
                            leave_targets.insert(*pk);
                        }
                    }
                }
                for peer in leave_targets {
                    if call.hosting_lobby {
                        mesh.send_packet(
                            peer,
                            MeshPacket::LobbyAnnounce {
                                call_id: call.call_id.clone(),
                                chat_id: call.chat_id.clone(),
                                code: None,
                                host_name: self.identity.name.clone(),
                            },
                        );
                    }
                    mesh.send_packet(
                        peer,
                        MeshPacket::CallLeave {
                            call_id: call.call_id.clone(),
                            seq: leave_seq,
                        },
                    );
                }
                if let Some((sid, _)) = parse_server_chat_id(&call.chat_id)
                    && let Some(server) = self.chat.server(sid)
                {
                    let pkt = MeshPacket::VoicePresence {
                        server_id: sid.to_owned(),
                        channel_id: None,
                        muted: false,
                        deafened: false,
                        sharing: false,
                        joined_at: 0,
                        seq: leave_seq,
                        elapsed_secs: None,
                    };
                    // Broadcast leave to ALL server members (including Cloud-relayed members),
                    // matching `broadcast_voice_presence`, so nobody sees us as a 25s ghost.
                    for peer in server.member_keys() {
                        if peer != self.identity.public {
                            mesh.send_packet(peer, pkt.clone());
                        }
                    }
                }
            }
            if let Some(bridge) = &self.screen_bridge {
                bridge.clear();
            }
            drop(call);
        }
        self.voice_joined_at = 0;
        self.last_call_poll = None;
        self.call = None;
    }

    fn tell(&self, to: &[u8; 32], message: &Message) {
        if let Ok(envelope) = self.identity.seal(to, message) {
            friends::send(envelope, to);
        }
    }

    /// Queues the envelope first, then tries to deliver it. If the public
    /// signalling service is rate-limited or the network is down, the message
    /// stays on disk and is retried by `drain_outbox` until it gets through.
    fn send(&mut self, to: [u8; 32], message: &Message, done: impl FnOnce(Result<()>) -> Job + Send + 'static) {
        let Ok(envelope) = self.identity.seal(&to, message) else { return };
        // Queue first, deliver second: nothing is lost if the public signalling
        // service is rate-limited or the network drops.
        self.outbox.push(&to, &envelope);
        let _ = self.outbox.save(&self.data);
        let sender = self.jobs.0.clone();
        let wake = self.wake.clone();
        thread::spawn(move || {
            let outcome = friends::deliver(&envelope, &to);
            let _ = sender.send(done(outcome));
            wake();
        });
    }

    /// Delivers queued envelopes that are due. Runs from `poll`, so nothing is
    /// lost while the public signalling service is rate-limited or the app is
    /// offline; the queue is persisted and resumes on the next start.
    fn drain_outbox(&mut self) {
        if self.outbox.is_empty() || Instant::now() < self.outbox_next {
            return;
        }
        self.outbox_next = Instant::now() + Duration::from_secs(20);
        let now = friends::now();
        if self.outbox.prune(now) {
            let _ = self.outbox.save(&self.data);
        }
        let Some(index) = self.outbox.next_due(now) else {
            return;
        };
        let entry = self.outbox.entries[index].clone();
        let Some(key) = friends::parse_public(&entry.key) else {
            self.outbox.entries.remove(index);
            let _ = self.outbox.save(&self.data);
            return;
        };
        let sender = self.jobs.0.clone();
        let wake = self.wake.clone();
        thread::spawn(move || {
            let delivered = friends::deliver(&entry.envelope, &key).is_ok();
            let _ = sender.send(Job::OutboxDelivered { key, delivered });
            wake();
        });
    }

    fn invite_to_server(&mut self, server_id: &str, id: &str, view: &WebView) -> Result<()> {
        let mut srv = self.chat.server(server_id).context("Сервер не найден.")?;
        let (friend, key) = self.friend(id)
            .filter(|(f, _)| self.identity.chosen && f.status == Status::Friend)
            .context("Друг недоступен.")?;
        let enc = URL_SAFE_NO_PAD.encode(key);
        if srv.members.iter().any(|m| m.pubkey == enc) {
            self.sync();
            return Ok(());
        }
        if srv.members.len() >= 128 {
            anyhow::bail!("На сервере уже 128 участников.");
        }
        srv.members.push(ServerMember { pubkey: enc, name: friend.name.clone() });
        if srv.owner == URL_SAFE_NO_PAD.encode(self.identity.public) {
            srv.rev = srv.rev.saturating_add(1);
        }
        let envelope = self.identity.seal(&key, &Message::ServerInvite {
            server_id: srv.id.clone(),
            name: srv.name.clone(),
            owner: srv.owner.clone(),
            key: srv.key_b64(),
            rev: srv.rev,
            channels: srv.channels.clone(),
            members: srv.members.clone(),
        })?;
        self.chat.upsert_server(&srv).context("Не удалось сохранить приглашение.")?;
        friends::send(envelope, &key);
        self.broadcast_server_sync(&srv, false);
        self.publish_server_snapshot(&srv);
        self.knock_peer(key, None, None);
        self.sync();
        toast(view, &format!("{} приглашён на сервер.", friend.name))
    }

    fn friend(&self, id: &str) -> Option<(friends::Friend, [u8; 32])> {
        let friend = self.book.by_id(id)?;
        let key = friend.public()?;
        Some((friend, key))
    }

    fn game_session_idle(&self) -> bool {
        self.guest.session.is_none()
            && self.setup.session.is_none()
            && self.host.session.is_none()
    }

    fn session_idle(&self) -> bool {
        self.game_session_idle()
            && self.active_call.is_none()
            && self.mic_test.is_none()
    }

    fn start_host(&mut self) {
        self.host.begin(Session::host(self.data.clone()), "Создаём сессию…");
    }

    fn begin_hosting(&mut self) {
        self.host.set(Phase::Idle, "");
        self.setup.begin(setup::prepare(self.data.clone()), "Проверяем драйвер и брандмауэр…");
    }

    fn start_guest(&mut self, invite: Invite, preferences: Preferences) {
        let name = if self.identity.chosen { self.identity.name.clone() } else { String::new() };
        self.guest.begin(
            Session::guest(self.data.clone(), invite, preferences, name),
            "Подключаемся…",
        );
    }

    fn accept_friend(&mut self, key: [u8; 32], input: Option<String>) {
        // Accept locally first: the friendship is the user's decision, and the
        // outgoing notice must not depend on a public signalling service that
        // can be rate-limited. Delivery is retried in the background.
        if let Some(friend) = self.book.find(&key).cloned()
            && friend.status == Status::Incoming
        {
            self.book.set(&key, &friend.name, Status::Friend);
        }
        if self.sending_requests.insert(key) {
            let message = Message::FriendAccept { name: self.identity.name.clone() };
            self.send(
                key,
                &message,
                move |result| Job::FriendAccepted { key, input, result },
            );
        }
    }

    /// Adds `key` as a friend, or completes a pending request.
    fn befriend(&mut self, view: &WebView, key: [u8; 32], name: &str, input: String) -> Result<()> {
        if key == self.identity.public {
            return toast(view, "Это вы.");
        }
        let handle = friends::handle(name, &key);
        match self.book.find(&key).map(|f| f.status.clone()) {
            Some(Status::Friend) => {
                toast(view, &format!("{handle} уже в друзьях."))?;
                clear_friend_input(view, &input)?;
            }
            Some(Status::Incoming) => {
                self.accept_friend(key, Some(input));
            }
            status => {
                if !self.sending_requests.insert(key) {
                    return Ok(());
                }
                self.book.set(&key, name, Status::Outgoing);
                let new = status.is_none();
                self.send(
                    key,
                    &Message::FriendRequest { name: self.identity.name.clone() },
                    move |result| Job::FriendRequest { key, new, input, result },
                );
                toast(view, "Отправляем запрос…")?;
            }
        }
        self.sync();
        Ok(())
    }

    fn handle_mail(
        &mut self,
        view: &WebView,
        from: [u8; 32],
        message: Message,
        time: u64,
        stale: bool,
    ) -> Result<()> {
        let known = self.book.find(&from).cloned();
        let is_friend = known.as_ref().is_some_and(|f| f.status == Status::Friend);
        let is_known_peer = is_friend || self.is_server_peer(&from) || self.is_group_peer(&from);
        match message {
            Message::FriendRequest { name } => match known.map(|f| f.status) {
                Some(Status::Friend) | Some(Status::Outgoing) => {
                    // Mutual or repeated request: settle as friends.
                    self.book.set(&from, &name, Status::Friend);
                    self.tell(&from, &Message::FriendAccept { name: self.identity.name.clone() });
                }
                _ => {
                    self.book.set(&from, &name, Status::Incoming);
                    if !self.dnd {
                        self.attention = true;
                    }
                    toast(view, &format!("{} хочет дружить", friends::handle(&name, &from)))?;
                }
            },
            Message::FriendAccept { name } => {
                if known.is_some_and(|f| f.status == Status::Outgoing) {
                    self.book.set(&from, &name, Status::Friend);
                    toast(view, &format!("{} теперь в друзьях.", friends::handle(&name, &from)))?;
                }
            }
            Message::FriendRemove => {
                let dm = dm_chat_id(&from);
                self.book.remove(&from);
                self.invitations.retain(|invite| invite.key != from);
                self.outbox.delivered(&from);
                let _ = self.outbox.save(&self.data);
                self.remote_active_calls.remove(&dm);
                if self.active_chat.as_deref() == Some(dm.as_str()) {
                    self.active_chat = None;
                }
                if self.incoming_call.as_ref().is_some_and(|ic| ic.chat_id == dm) {
                    self.incoming_call = None;
                }
                if self.active_call.as_ref().is_some_and(|c| c.chat_id == dm) {
                    self.stop_active_call();
                }
                if let Some(mesh) = &self.mesh {
                    mesh.disconnect(&from);
                }
            }
            Message::Rename { name } => {
                if let Some(friend) = known {
                    self.book.set(&from, &name, friend.status);
                }
            }
            Message::Invite { name, code, at } => {
                let id = Invitation::id(&from, at);
                let now = friends::now();
                // Only reject obviously ancient replays (> 24 h behind local clock);
                // otherwise give the invite a monotonic lifetime so a fast local clock
                // never discards a fresh invite on arrival.
                let age_from_server = now.saturating_sub(time);
                let remaining = if time <= now && age_from_server >= INVITE_LIFETIME {
                    // Could be an old backlog invite from inbox history (> 15 min old).
                    // Allow a 2-minute tolerance for modest PC clock skew ahead of server.
                    if age_from_server >= INVITE_LIFETIME + 120 {
                        0
                    } else {
                        INVITE_LIFETIME.saturating_sub(age_from_server.saturating_sub(120))
                    }
                } else {
                    INVITE_LIFETIME.saturating_sub(age_from_server)
                };
                let accepting_friend = known.is_some_and(|f| f.status == Status::Incoming)
                    && self.sending_requests.contains(&from);
                if (is_friend || accepting_friend)
                    && remaining > 0
                    && !self.mail_history.invite_cancelled(&id)
                    && !self.invitations.iter().any(|invite| invite.key == from && invite.at >= at)
                {
                    self.book.set(&from, &name, Status::Friend);
                    self.invitations.retain(|invite| invite.key != from);
                    self.invitations.push(Invitation {
                        id,
                        name: self.book.find(&from).unwrap().handle(),
                        key: from,
                        code,
                        at,
                        expires_at: Instant::now() + Duration::from_secs(remaining),
                    });
                    if !self.dnd {
                        self.attention = true;
                        if self.sounds {
                            crate::audio::play_chime();
                        }
                    }
                }
            }
            Message::InviteDecline { at } => {
                if let Some(index) = self
                    .host_for
                    .iter()
                    .position(|t| t.key == from && t.sent_at == Some(at) && !t.joined)
                {
                    let target = self.host_for.remove(index);
                    toast(view, &format!("{} отказался.", target.name))?;
                }
            }
            Message::InviteCancel { at } if is_friend || self.sending_requests.contains(&from) => {
                let id = Invitation::id(&from, at);
                self.mail_history.cancel_invite(&id, time);
                self.invitations.retain(|invite| invite.id != id);
            }
            Message::InviteCancel { .. } => {}
            Message::Chat { id, body, at } if is_friend => {
                let cid = dm_chat_id(&from);
                let msg = ChatMessage {
                    id,
                    chat_id: cid.clone(),
                    sender: friends::short_id(&from),
                    sender_name: self.peer_name(&from),
                    ts: at,
                    kind: "text".into(),
                    body,
                    meta: None,
                    ..Default::default()
                };
                if self.chat.insert_message(&msg).unwrap_or(false) {
                    self.message_arrived(&cid, at);
                }
            }
            Message::ChatEdit { chat_id, id, body } if is_known_peer => {
                if let Some(cid) = self.incoming_chat_id(&chat_id, &from)
                    && !body.trim().is_empty()
                    && body.chars().count() <= 4000
                {
                    let _ = self
                        .chat
                        .edit_message(&cid, &id, &friends::short_id(&from), body.trim());
                }
            }
            Message::ChatDelete { chat_id, id } if is_known_peer => {
                if let Some(cid) = self.incoming_chat_id(&chat_id, &from) {
                    let _ = self.chat.delete_message(&cid, &id, &friends::short_id(&from));
                }
            }
            Message::ChatReact { chat_id, id, emoji, on } if is_known_peer => {
                if let Some(cid) = self.incoming_chat_id(&chat_id, &from)
                    && !emoji.is_empty()
                    && emoji.chars().count() <= 8
                {
                    let _ = self
                        .chat
                        .set_reaction(&cid, &id, &friends::short_id(&from), &emoji, on);
                }
            }
            Message::Avatar { data_b64 } if is_known_peer => {
                // Don't let a stale inbox thumbnail overwrite a full-res P2P avatar
                // already received in this session.
                if stale && self.p2p_avatar_peers.contains(&from) {
                    return Ok(());
                }
                let sid = friends::short_id(&from);
                if data_b64.is_empty() {
                    let _ = fs::remove_file(self.data.join("avatars").join(format!("{sid}.img")));
                    self.avatars.remove(&sid);
                } else {
                    use base64::engine::general_purpose::STANDARD;
                    if let Ok(bytes) = STANDARD.decode(data_b64.as_bytes())
                        && bytes.len() <= 96 * 1024
                        && let Some(ver) = save_avatar_bytes(&self.data, &sid, &bytes)
                    {
                        self.avatars.insert(sid, ver);
                    }
                }
            }
            Message::GroupInvite { group_id, name, key, members } if is_friend => {
                let clean_name = name.trim();
                if !clean_name.is_empty()
                    && clean_name.chars().count() <= 64
                    && let Ok(key_vec) = URL_SAFE_NO_PAD.decode(&key)
                    && let Ok(key_arr) = <[u8; 32]>::try_from(key_vec.as_slice())
                {
                    if let Some(existing) = self.chat.group(&group_id)
                        && (!existing.member_keys().contains(&from) || existing.key != key_arr)
                    {
                        return Ok(());
                    }
                    let me_b64 = URL_SAFE_NO_PAD.encode(self.identity.public);
                    // Validate the peer-supplied member list instead of trusting
                    // it verbatim: keep only well-formed 32-byte keys, dedupe
                    // and cap the size so a hostile invite cannot bloat the
                    // group or inject junk that breaks message fan-out.
                    let mut all_members: Vec<String> = Vec::new();
                    let mut seen = HashSet::new();
                    for member in members {
                        let Ok(raw) = URL_SAFE_NO_PAD.decode(&member) else { continue };
                        let Ok(key) = <[u8; 32]>::try_from(raw.as_slice()) else { continue };
                        if seen.insert(key) {
                            all_members.push(URL_SAFE_NO_PAD.encode(key));
                        }
                        if all_members.len() >= 128 {
                            break;
                        }
                    }
                    if !all_members.contains(&me_b64) {
                        all_members.push(me_b64);
                    }
                    let group = Group {
                        id: group_id,
                        name: clean_name.to_owned(),
                        key: key_arr,
                        members: all_members,
                        created_at: time,
                    };
                    let _ = self.chat.upsert_group(&group);
                    toast(view, &format!("Группа «{clean_name}» добавлена."))?;
                }
            }
            Message::GroupMsg { group_id, id, body, at } if is_friend => {
                if self
                    .chat
                    .group(&group_id)
                    .is_some_and(|group| group.member_keys().contains(&from))
                {
                    let cid = group_chat_id(&group_id);
                    let msg = ChatMessage {
                        id,
                        chat_id: cid.clone(),
                        sender: friends::short_id(&from),
                        sender_name: self.peer_name(&from),
                        ts: at,
                        kind: "text".into(),
                        body,
                        meta: None,
                        ..Default::default()
                    };
                    if self.chat.insert_message(&msg).unwrap_or(false) {
                        self.message_arrived(&cid, at);
                    }
                }
            }
            Message::GroupLeave { group_id } if is_friend => {
                let _ = self.chat.remove_group_member(&group_id, &URL_SAFE_NO_PAD.encode(from));
            }
            Message::ServerInvite { server_id, name, owner, key, rev, channels, members } => {
                let clean_name = name.trim();
                let key_arr = URL_SAFE_NO_PAD
                    .decode(&key)
                    .ok()
                    .and_then(|v| <[u8; 32]>::try_from(v.as_slice()).ok());
                let existing = self.chat.server(&server_id);
                let authorized = match (&existing, key_arr) {
                    (Some(ex), Some(k)) => ex.key == k && (ex.member_keys().contains(&from) || is_friend),
                    (None, Some(_)) => is_friend,
                    _ => false,
                };
                if authorized
                    && !server_id.is_empty()
                    && server_id.len() <= 32
                    && server_id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                    && !clean_name.is_empty()
                    && clean_name.chars().count() <= 40
                    && friends::parse_public(&owner).is_some()
                    && let Some(key_arr) = key_arr
                {
                    let mut clean_channels = sanitize_server_channels(channels);
                    if clean_channels.is_empty() {
                        clean_channels.push(ServerChannel {
                            id: "general".into(),
                            name: "общее".into(),
                            kind: "text".into(),
                            position: 0,
                        });
                    }
                    let mut clean_members = sanitize_server_members(members);
                    let me_b64 = URL_SAFE_NO_PAD.encode(self.identity.public);
                    if !clean_members.iter().any(|m| m.pubkey == me_b64) {
                        clean_members.push(ServerMember {
                            pubkey: me_b64,
                            name: self.identity.name.clone(),
                        });
                    }
                    let is_new = existing.is_none();
                    let icon_b64 = existing.as_ref().and_then(|e| e.icon_b64.clone());
                    let srv = Server {
                        id: server_id,
                        name: clean_name.to_owned(),
                        owner,
                        key: key_arr,
                        rev: rev.max(1),
                        icon_b64,
                        channels: clean_channels,
                        members: clean_members,
                        created_at: existing.as_ref().map_or(time, |e| e.created_at),
                    };
                    let _ = self.chat.upsert_server(&srv);
                    self.sync();
                    for k in srv.member_keys() {
                        if k != self.identity.public {
                            self.knock_peer(k, None, None);
                        }
                    }
                    if is_new {
                        toast(view, &format!("Сервер «{clean_name}» добавлен."))?;
                    }
                }
            }
            Message::ServerJoin { server_id, key, name } => {
                // Anyone presenting the server's 32-byte secret key from an invite link/code
                // is cryptographically authorized to join without needing to be friends first.
                if let Some(mut srv) = self.chat.server(&server_id)
                    && srv.key_b64() == key
                {
                    let from_b64 = URL_SAFE_NO_PAD.encode(from);
                    let clean_name: String = name.trim().chars().take(32).collect();
                    let member_name = if clean_name.is_empty() {
                        self.peer_name(&from)
                    } else {
                        clean_name
                    };
                    let mut changed = false;
                    if let Some(m) = srv.members.iter_mut().find(|m| m.pubkey == from_b64) {
                        if !member_name.is_empty() && m.name != member_name {
                            m.name = member_name;
                            changed = true;
                        }
                    } else if srv.members.len() < 128 {
                        srv.members.push(ServerMember {
                            pubkey: from_b64.clone(),
                            name: member_name.clone(),
                        });
                        changed = true;
                        toast(view, &format!("{member_name} вошёл на сервер «{}».", srv.name))?;
                    }
                    if changed {
                        let me_b64 = URL_SAFE_NO_PAD.encode(self.identity.public);
                        if srv.owner == me_b64 {
                            srv.rev = srv.rev.saturating_add(1);
                        }
                        let _ = self.chat.upsert_server(&srv);
                        self.sync();
                    }
                    // Immediately send full server definition back to the joiner and wake QUIC.
                    self.tell(
                        &from,
                        &Message::ServerInvite {
                            server_id: srv.id.clone(),
                            name: srv.name.clone(),
                            owner: srv.owner.clone(),
                            key: srv.key_b64(),
                            rev: srv.rev,
                            channels: srv.channels.clone(),
                            members: srv.members.clone(),
                        },
                    );
                    self.knock_peer_urgent(from, None, None, true);
                    self.broadcast_server_sync(&srv, false);
                }
            }
            Message::ServerLeave { server_id } => {
                if self.server_member(&server_id, &from) {
                    let _ = self
                        .chat
                        .remove_server_member(&server_id, &URL_SAFE_NO_PAD.encode(from));
                    self.voice_presence.remove(&(server_id, from));
                }
            }
            Message::ServerKick { server_id, target } => {
                if let Some(srv) = self.chat.server(&server_id)
                    && srv.owner_key() == Some(from)
                {
                    let me_b64 = URL_SAFE_NO_PAD.encode(self.identity.public);
                    if target == me_b64 {
                        let srv_name = srv.name.clone();
                        let _ = self.chat.delete_server(&server_id);
                        self.voice_presence.retain(|(sid, _), _| sid != &server_id);
                        if self.active_server.as_deref() == Some(server_id.as_str()) {
                            self.active_server = None;
                        }
                        if self
                            .active_chat
                            .as_deref()
                            .and_then(parse_server_chat_id)
                            .is_some_and(|(sid, _)| sid == server_id)
                        {
                            self.active_chat = None;
                        }
                        if self
                            .active_call
                            .as_ref()
                            .and_then(|c| parse_server_chat_id(&c.chat_id))
                            .is_some_and(|(sid, _)| sid == server_id)
                        {
                            self.stop_active_call();
                        }
                        toast(view, &format!("Вы были удалены с сервера «{srv_name}»."))?;
                    } else {
                        let _ = self.chat.remove_server_member(&server_id, &target);
                        if let Some(tk) = friends::parse_public(&target) {
                            self.voice_presence.remove(&(server_id, tk));
                        }
                    }
                }
            }
            Message::ServerMsg { server_id, channel_id, id, body, at, reply_to } => {
                if self
                    .chat
                    .server(&server_id)
                    .is_some_and(|s| s.member_keys().contains(&from) && s.has_channel(&channel_id))
                {
                    let cid = server_channel_chat_id(&server_id, &channel_id);
                    let msg = ChatMessage {
                        id,
                        chat_id: cid.clone(),
                        sender: friends::short_id(&from),
                        sender_name: self.peer_name(&from),
                        ts: at,
                        kind: "text".into(),
                        body,
                        meta: None,
                        reply_to,
                        ..Default::default()
                    };
                    if self.chat.insert_message(&msg).unwrap_or(false) {
                        self.message_arrived(&cid, at);
                    }
                }
            }
            Message::PeerKnock { addrs, cert_fp, call_id, chat_id } if is_known_peer => {
                // Ignore stale knocks replayed from inbox history (measured in server time,
                // immune to skewed Windows clocks) so phantom calls never ring at startup.
                if stale {
                    return Ok(());
                }
                if let Some(mesh) = &self.mesh {
                    mesh.connect(from, addrs, cert_fp);
                }
                let is_call_knock = call_id.is_some();
                let in_call_with_peer = self
                    .active_call
                    .as_ref()
                    .is_some_and(|c| self.chat_recipients(&c.chat_id).contains(&from));
                // Check `is_direct` (NOT `is_online`): relayed peers MUST still exchange
                // fresh UDP candidates so simultaneous NAT hole-punching upgrades to direct P2P!
                let peer_direct = self.mesh.as_ref().is_some_and(|m| m.is_direct(&from));
                if !peer_direct {
                    if is_call_knock {
                        // Answer call knocks immediately with our own UDP candidates so
                        // simultaneous NAT hole-punching succeeds on the first try.
                        let active_for_peer = self.active_call.as_ref().and_then(|c| {
                            self.chat_recipients(&c.chat_id)
                                .contains(&from)
                                .then(|| (c.call_id.clone(), c.chat_id.clone()))
                        });
                        if let Some((my_call_id, my_chat_id)) = active_for_peer {
                            self.knock_peer_urgent(from, Some(my_call_id), Some(my_chat_id), false);
                        } else {
                            self.knock_peer_urgent(from, None, None, false);
                        }
                    } else if in_call_with_peer {
                        // Server voice-channel knocks omit `call_id` so they never ring offline
                        // members, but when we are already in that voice channel we MUST reply
                        // immediately instead of hitting the 30–240s background knock backoff!
                        self.knock_peer_urgent(from, None, None, false);
                    } else {
                        self.knock_peer(from, None, None);
                    }
                }
                if let Some(raw_cid) = chat_id
                    && let Some(incoming_call_id) = call_id
                {
                    let Some(cid) = self.incoming_chat_id(&raw_cid, &from) else {
                        return Ok(());
                    };
                    if cid.starts_with("srv:") {
                        return Ok(());
                    }
                    if let Some((c_id, c_chat)) = self
                        .active_call
                        .as_ref()
                        .filter(|c| c.call_id == incoming_call_id || c.chat_id == cid)
                        .map(|c| (c.call_id.clone(), c.chat_id.clone()))
                    {
                        // We are already in this call: if QUIC/relay is up, nudge CallJoin.
                        let seq = self.next_call_seq();
                        if let Some(mesh) = &self.mesh
                            && mesh.is_online(&from)
                        {
                            mesh.send_packet(
                                from,
                                MeshPacket::CallJoin {
                                    call_id: c_id,
                                    chat_id: c_chat,
                                    seq,
                                },
                            );
                        }
                        return Ok(());
                    }
                    let declined = self
                        .declined_calls
                        .get(&cid)
                        .is_some_and(|exp| Instant::now() < *exp);
                    if declined {
                        return Ok(());
                    }
                    let already_ringing = self
                        .incoming_call
                        .as_ref()
                        .is_some_and(|ic| ic.chat_id == cid);
                    if let Some(ic) = self.incoming_call.as_mut()
                        && ic.chat_id == cid
                    {
                        ic.call_id = incoming_call_id.clone();
                        ic.expires_at = Instant::now() + Duration::from_secs(35);
                    }
                    if self.active_call.as_ref().is_none_or(|c| c.chat_id != cid) && !already_ringing {
                        let who = self.peer_name(&from);
                        let title = self.chat_title(&cid);
                        let now = friends::now();
                        let msg = ChatMessage {
                            id: format!("call-{}", Uuid::new_v4().simple()),
                            chat_id: cid.clone(),
                            sender: friends::short_id(&from),
                            sender_name: who.clone(),
                            ts: now,
                            kind: "call".into(),
                            body: format!("{who} начал звонок"),
                            meta: Some(cid.clone()),
                            ..Default::default()
                        };
                        let _ = self.chat.insert_message(&msg);
                        self.incoming_call = Some(IncomingCallView {
                            chat_id: cid,
                            from_name: who.clone(),
                            title: title.clone(),
                            at: now,
                            call_id: incoming_call_id,
                            expires_at: Instant::now() + Duration::from_secs(35),
                        });
                        self.maybe_notify(&who, &format!("Входящий звонок ({title})"), true);
                        if !self.dnd {
                            self.attention = true;
                            if !self.ui_visible() && self.sounds {
                                crate::audio::play_chime();
                            }
                        }
                        toast(view, &format!("{who} зовёт в звонок"))?;
                    }
                }
            }
            Message::Chat { .. }
            | Message::ChatEdit { .. }
            | Message::ChatDelete { .. }
            | Message::ChatReact { .. }
            | Message::Avatar { .. }
            | Message::GroupInvite { .. }
            | Message::GroupMsg { .. }
            | Message::GroupLeave { .. }
            | Message::PeerKnock { .. } => {}
        }
        Ok(())
    }

    fn ui_visible(&self) -> bool {
        self.window_visible && !self.window_minimized
    }

    // Window hide, minimize and restore are native events, not WebView actions.
    fn sync_preview(&self) {
        if let Some(call) = &self.active_call && let Some(sharer) = &call.sharer {
            let visible = self.ui_visible() && self.active_chat.as_ref() == Some(&call.chat_id);
            sharer.set_preview(call.preview_self && visible);
        }
    }

    /// A message for `cid` just landed. Mark it read only if the user is
    /// actually looking at that chat; a hidden window (tray) keeps it unread
    /// and falls back to the native chime. The web UI plays its own sound when
    fn apply_saved_peer_audio(&self, voice: &VoiceEngine) {
        for entry in &self.book.entries {
            if let Some(key) = entry.public() {
                self.apply_saved_peer_audio_one(voice, key);
            }
        }
    }

    fn apply_saved_peer_audio_one(&self, voice: &VoiceEngine, key: [u8; 32]) {
        let sid = friends::short_id(&key);
        if let Some(&v) = self.peer_audio_prefs.voice_volumes.get(&sid) {
            voice.set_peer_volume(key, v);
        }
        if self.peer_audio_prefs.voice_mutes.contains(&sid) {
            voice.set_peer_muted(key, true);
        }
        if let Some(&sv) = self.peer_audio_prefs.screen_volumes.get(&sid) {
            voice.set_peer_screen_volume(key, sv);
        }
    }

    fn maybe_notify(&mut self, title: &str, body: &str, urgent: bool) {
        if self.window_focused || self.dnd {
            return;
        }
        self.flash_taskbar = true;
        if urgent || self.last_notify_at.elapsed() >= Duration::from_secs(2) {
            self.last_notify_at = Instant::now();
            notify_windows(title, body);
        }
    }

    /// visible, so the native chime would otherwise double up.
    fn message_arrived(&mut self, cid: &str, ts: u64) {
        if self.ui_visible()
            && (self.active_chat.as_deref() == Some(cid) || self.drawer_chat.as_deref() == Some(cid))
        {
            self.chat.mark_read(cid, ts);
        } else {
            if !self.ui_visible() && self.sounds && !self.dnd {
                crate::audio::play_chime();
            }
            if !self.window_focused && !self.dnd {
                let latest = self.chat.messages(cid, 1).pop();
                let title = latest
                    .as_ref()
                    .map(|m| m.sender_name.clone())
                    .unwrap_or_else(|| self.chat_title(cid));
                let body = latest
                    .as_ref()
                    .map(|m| {
                        if m.kind == "file" {
                            format!("📎 {}", m.body)
                        } else {
                            m.body.clone()
                        }
                    })
                    .unwrap_or_else(|| "Новое сообщение".into());
                self.maybe_notify(&title, &body, false);
            }
        }
    }

    fn update(&mut self, view: &WebView) -> Result<()> {
        if !self.ui_visible() {
            self.dirty = true;
            return Ok(());
        }
        self.dirty = false;
        self.last_ui_push = Instant::now();
        let json = serde_json::to_string(self)?;
        self.suppress_control_sfx = false;
        view.evaluate_script(&format!("window.duo.applyState({json});"))?;
        Ok(())
    }

    fn flush_ui_if_dirty(&mut self, view: &WebView) {
        if self.dirty && self.ui_visible() {
            let _ = self.update(view);
        }
    }

    fn tray_tooltip(&self) -> String {
        if self.guest.phase == Phase::Live {
            return if self.english { "Lineup — In game" } else { "Lineup — В игре" }.into();
        }
        if matches!(self.host.phase, Phase::Invite | Phase::Live) && !self.host.code.is_empty() {
            let playing = self.host.players.iter().filter(|p| p.state == PlayerState::Playing).count() + 1;
            return if self.english {
                format!("Lineup — Lobby ({playing})")
            } else {
                format!("Lineup — Лобби ({playing})")
            };
        }
        "Lineup".into()
    }

    fn action(&mut self, action: Action, view: &WebView, tray: &mut Option<TrayHandle>) -> Result<()> {
        if !matches!(action, Action::Ready | Action::Wake | Action::Show | Action::SetLanguage { .. } | Action::SetHotkeys { .. }) {
            self.interacted = true;
        }
        match action {
            Action::Ready
            | Action::Wake
            | Action::Show
            | Action::SetFullscreen { .. }
            | Action::WinMinimize
            | Action::WinToggleMax
            | Action::WinClose
            | Action::WinDrag => {}
            Action::SetLanguage { lang } => {
                self.english = lang == "en";
                if let Some(presence) = &self.presence {
                    presence.set_english(self.english);
                    self.shown_presence = None;
                }
                if let Some(tray) = tray.as_mut() {
                    tray.set_language(self.english);
                    tray.set_tooltip(&self.tray_tooltip());
                }
                return Ok(());
            }
            Action::SetDiscord { on } if self.discord.is_some() => {
                self.discord = Some(on);
                self.shown_presence = None;
                if !on && let Some(presence) = &self.presence {
                    presence.set(PresenceStatus::Off);
                }
                if save_prefs(&self.data, self.discord.unwrap_or(true), self.sounds, self.dnd, self.show_cursor, &self.cloud_url).is_err() {
                    toast(view, "Не удалось сохранить настройку Discord.")?;
                }
            }
            Action::SetSounds { on } => {
                self.sounds = on;
                if save_prefs(&self.data, self.discord.unwrap_or(true), self.sounds, self.dnd, self.show_cursor, &self.cloud_url).is_err() {
                    toast(view, "Не удалось сохранить настройку звуков.")?;
                }
            }
            Action::SetDnd { on } => {
                self.dnd = on;
                if save_prefs(&self.data, self.discord.unwrap_or(true), self.sounds, self.dnd, self.show_cursor, &self.cloud_url).is_err() {
                    toast(view, "Не удалось сохранить статус.")?;
                }
            }
            Action::SetCloudUrl { url } => {
                let trimmed = url.trim().trim_end_matches('/').to_owned();
                if !trimmed.is_empty()
                    && !trimmed.starts_with("https://")
                    && !trimmed.starts_with("http://")
                {
                    toast(view, "Укажите адрес с https:// (например https://duolink-cloud.xxx.workers.dev)")?;
                    return Ok(());
                }
                let opt = (!trimmed.is_empty()).then_some(trimmed.clone());
                crate::infra::set_cloud_url(opt);
                let active_url = crate::infra::cloud_url().unwrap_or_default();
                self.cloud_url = active_url;
                if let Some(mesh) = &self.mesh {
                    mesh.set_cloud_url(crate::infra::cloud_url());
                    self.cloud_connected = mesh.is_cloud_connected();
                }
                if save_prefs(&self.data, self.discord.unwrap_or(true), self.sounds, self.dnd, self.show_cursor, &trimmed).is_err() {
                    toast(view, "Не удалось сохранить адрес облачного узла.")?;
                } else {
                    for s in self.chat.servers() {
                        self.fetch_server_cloud(&s, true);
                    }
                    toast(view, "Облачный узел сохранён и подключается.")?;
                }
            }
            Action::SetAvatar { data_b64, thumb_b64 } => {
                let my_id = friends::short_id(&self.identity.public);
                let mut valid_update = false;
                if data_b64.is_empty() {
                    let _ = fs::remove_file(self.data.join("avatars").join(format!("{my_id}.img")));
                    self.avatars.remove(&my_id);
                    valid_update = true;
                } else {
                    use base64::engine::general_purpose::STANDARD;
                    if let Ok(bytes) = STANDARD.decode(data_b64.as_bytes())
                        && bytes.len() <= 96 * 1024
                        && let Some(ver) = save_avatar_bytes(&self.data, &my_id, &bytes)
                    {
                        self.avatars.insert(my_id, ver);
                        valid_update = true;
                    }
                }
                if valid_update {
                    let mut sent_peers = HashSet::new();
                    if let Some(mesh) = &self.mesh {
                        for peer in mesh.online_peers() {
                            if mesh.send_packet(peer, MeshPacket::Avatar { data_b64: data_b64.clone() }) {
                                sent_peers.insert(peer);
                            }
                        }
                    }
                    // For friends not currently reachable over QUIC, deliver a compact
                    // fallback avatar via inbox mail (within ntfy's 4 KB inline message
                    // limit) AND knock them so P2P upgrades it to full 128x128 on connect.
                    let offline_friends: Vec<[u8; 32]> = self
                        .book
                        .entries
                        .iter()
                        .filter(|f| f.status == Status::Friend)
                        .filter_map(|f| f.public())
                        .filter(|k| !sent_peers.contains(k))
                        .collect();
                    for key in offline_friends {
                        let fallback_envelope = if data_b64.is_empty() {
                            self.identity
                                .seal(&key, &Message::Avatar { data_b64: String::new() })
                                .ok()
                        } else {
                            self.identity
                                .seal(&key, &Message::Avatar { data_b64: data_b64.clone() })
                                .ok()
                                .filter(|env| env.len() <= 3800)
                                .or_else(|| {
                                    thumb_b64.as_ref().and_then(|tb| {
                                        self.identity
                                            .seal(&key, &Message::Avatar { data_b64: tb.clone() })
                                            .ok()
                                            .filter(|env| env.len() <= 3800)
                                    })
                                })
                        };
                        if let Some(envelope) = fallback_envelope {
                            friends::send(envelope, &key);
                        }
                        self.knock_peer(key, None, None);
                    }
                }
            }
            Action::SetAutostart { on } => match crate::platform::set_autostart(on) {
                Ok(()) => self.autostart = on,
                Err(error) => toast(view, &format!("Не удалось изменить автозапуск: {error:#}"))?,
            },
            Action::Quit => self.quit = true,
            Action::HostStart if self.game_session_idle() => {
                self.host_for.clear();
                self.begin_hosting();
            }
            Action::HostStop => {
                // Hosting may still be in its driver/firewall check.
                if self.setup.session.is_some() {
                    self.setup_cancelled = true;
                    self.setup.stop();
                }
                self.host.stop();
            }
            Action::Allow { id } => self.host.decide(id, true),
            Action::Deny { id } => self.host.decide(id, false),
            Action::Kick { id } => self.host.kick(id),
            Action::Copy if !self.host.code.is_empty() => copy(view, &self.host.code, "Код скопирован")?,
            Action::GuestStart { code, options } if self.game_session_idle() => match Invite::decode(&code) {
                Ok(invite) => match Preferences::parse(&options) {
                    Ok(preferences) => self.start_guest(invite, preferences),
                    Err(error) => self.guest.fail_video(error),
                },
                Err(error) => {
                    self.guest.fail(if code.trim().is_empty() { "Вставьте код.".into() } else { error.to_string() });
                    self.guest.code_error = true;
                }
            },
            Action::GuestStop => self.guest.stop(),
            Action::ClearCodeError if self.guest.code_error => self.guest.set(Phase::Idle, ""),
            Action::ClearVideoError if self.guest.video_error => self.guest.set(Phase::Idle, ""),
            Action::Paste if self.game_session_idle() => match clipboard_win::get_clipboard_string() {
                Ok(text) if !text.trim().is_empty() => {
                    let code: String = text.trim().chars().take(256).collect();
                    view.evaluate_script(&format!("window.duo.pasted({});", serde_json::to_string(&code)?))?;
                    self.guest.set(Phase::Idle, "");
                }
                _ => toast(view, "В буфере обмена нет текста.")?,
            },
            Action::CheckUpdate if matches!(self.update, update::Status::Idle | update::Status::Current | update::Status::Failed(_)) => match &self.updater {
                Some(updater) => {
                    updater.check_now();
                    self.update = update::Status::Checking;
                }
                None => toast(view, "В этой сборке обновления выключены.")?,
            },
            Action::CheckNetwork => {
                self.network = None;
                self.start_network_check();
            }
            Action::Restart if matches!(self.update, update::Status::Ready(_)) => {
                // Automatically end any active call or game session when the user confirms restarting to update.
                if self.active_call.is_some() {
                    self.stop_active_call();
                }
                if self.setup.session.is_some() {
                    self.setup_cancelled = true;
                    self.setup.stop();
                }
                self.host.stop();
                self.guest.stop();
                if let Some(updater) = &self.updater {
                    match updater.relaunch(false) {
                        Ok(()) => self.quit = true,
                        Err(error) => toast(view, &format!("{error:#}"))?,
                    }
                }
            }
            Action::Graphics => open_or_toast(view, OsStr::new(GRAPHICS))?,
            Action::Support => open_or_toast(view, OsStr::new(SUPPORT_URL))?,
            Action::Logs => {
                let directory = self.data.join("logs");
                let _ = fs::create_dir_all(&directory);
                open_or_toast(view, directory.as_os_str())?;
            }
            Action::SetName { name } if !self.saving_nick => {
                match friends::valid_nickname(&name) {
                    Ok(name) => {
                        self.saving_nick = true;
                        self.nick_retry_count = 0;
                        if self.pending_nickname.as_ref() != Some(&name) || self.retry_nickname_at.is_some() {
                            self.retry_nickname_at = None;
                            self.pending_nickname = Some(name.clone());
                            self.publish_nickname(name);
                        }
                    }
                    Err(error) => toast(view, &error.to_string())?,
                }
            }
            Action::AddFriend { query } if self.identity.chosen => {
                let query = query.trim().to_string();
                if query.starts_with("DLF-") {
                    match friends::parse_code(&query) {
                        Ok((key, name)) => self.befriend(view, key, &name, query)?,
                        Err(error) => toast(view, &error.to_string())?,
                    }
                } else if !self.looking_up {
                    match friends::parse_handle(&query) {
                        Ok((name, number)) => {
                            self.looking_up = true;
                            let sender = self.jobs.0.clone();
                            let wake = self.wake.clone();
                            thread::spawn(move || {
                                let result = friends::lookup(&name, number);
                                let _ = sender.send(Job::Lookup { name, input: query, result });
                                wake();
                            });
                        }
                        Err(error) => toast(view, &error.to_string())?,
                    }
                }
            }
            Action::AcceptFriend { id } if self.identity.chosen => {
                if let Some((_, key)) = self.friend(&id).filter(|(f, _)| f.status == Status::Incoming) {
                    self.accept_friend(key, None);
                    self.sync();
                }
            }
            Action::RemoveFriend { id } => {
                if let Some((_, key)) = self.friend(&id).filter(|(_, key)| !self.sending_requests.contains(key)) {
                    let dm = dm_chat_id(&key);
                    self.book.remove(&key);
                    self.invitations.retain(|invite| invite.key != key);
                    self.outbox.delivered(&key);
                    let _ = self.outbox.save(&self.data);
                    self.remote_active_calls.remove(&dm);
                    if self.active_chat.as_deref() == Some(dm.as_str()) {
                        self.active_chat = None;
                    }
                    if self.incoming_call.as_ref().is_some_and(|ic| ic.chat_id == dm) {
                        self.incoming_call = None;
                    }
                    if self.active_call.as_ref().is_some_and(|c| c.chat_id == dm) {
                        self.stop_active_call();
                    }
                    if let Some(mesh) = &self.mesh {
                        mesh.disconnect(&key);
                    }
                    self.tell(&key, &Message::FriendRemove);
                    self.sync();
                }
            }
            Action::CopyHandle if self.identity.chosen => copy(view, &self.identity.handle(), "Ник скопирован")?,
            Action::CopyCode if self.identity.chosen => copy(view, &self.identity.code(), "Код друга скопирован")?,
            Action::InviteFriend { id } if self.identity.chosen => {
                if let Some((friend, key)) = self.friend(&id).filter(|(f, _)| f.status == Status::Friend) {
                    let lobby_open = (self.host.session.is_some() && self.host.phase != Phase::Stopping)
                        || (self.setup.session.is_some() && self.setup.phase != Phase::Stopping);
                    if self.game_session_idle() {
                        self.host_for.clear();
                        self.host_for.push(HostFor { name: friend.handle(), key, sent_at: None, joined: false });
                        self.begin_hosting();
                    } else if lobby_open {
                        // More friends into the running lobby; inviting again
                        // re-sends the code even if the first invite was missed.
                        if let Some(target) = self.host_for.iter_mut().find(|t| t.key == key) {
                            target.sent_at = None;
                            target.joined = false;
                        } else {
                            self.host_for.push(HostFor { name: friend.handle(), key, sent_at: None, joined: false });
                        }
                    }
                }
            }
            Action::AcceptInvite { id, options } if self.game_session_idle() => {
                if let Some(index) = self.invitations.iter().position(|invite| invite.id == id) {
                    if self.invitations[index].expires_at <= Instant::now() {
                        self.invitations.remove(index);
                        self.guest.fail("Приглашение истекло.");
                    } else {
                        match Invite::decode(&self.invitations[index].code) {
                            Ok(invite) => match Preferences::parse(&options) {
                                Ok(preferences) => {
                                    self.invitations.remove(index);
                                    self.start_guest(invite, preferences);
                                }
                                Err(error) => self.guest.fail_video(error),
                            },
                            Err(error) => {
                                self.invitations.remove(index);
                                self.guest.fail(error.to_string());
                            }
                        }
                    }
                }
            }
            Action::DeclineInvite { id } => {
                if let Some(index) = self.invitations.iter().position(|invite| invite.id == id) {
                    let invitation = self.invitations.remove(index);
                    self.tell(&invitation.key, &Message::InviteDecline { at: invitation.at });
                }
            }
            Action::OpenChat { chat_id } => {
                self.active_chat = Some(chat_id.clone());
                // Mark read only up to the newest message we actually have.
                // Using the local clock would push the cursor into the future
                // when our clock runs ahead of the sender's, silently hiding
                // every message that arrives until their clock catches up.
                let latest = self.chat.latest_ts(&chat_id);
                self.chat.mark_read(&chat_id, latest);
                for peer in self.chat_recipients(&chat_id) {
                    self.knock_peer(peer, None, None);
                }
                self.sync();
            }
            Action::CloseChat => {
                self.active_chat = None;
                self.messages.clear();
            }
            Action::SendMessage { chat_id, body, reply_to } if self.identity.chosen => {
                let body = body.trim().to_string();
                // Count characters, not UTF-8 bytes: 2000 Cyrillic characters
                // are a valid 4000-byte message and must not be dropped.
                if !body.is_empty() && body.chars().count() <= 4000 {
                    let id = Uuid::new_v4().simple().to_string();
                    let ts = friends::now();
                    let reply_clean = reply_to.filter(|r| !r.is_empty());
                    let msg = ChatMessage {
                        id: id.clone(),
                        chat_id: chat_id.clone(),
                        sender: friends::short_id(&self.identity.public),
                        sender_name: self.identity.name.clone(),
                        ts,
                        kind: "text".into(),
                        body: body.clone(),
                        meta: None,
                        reply_to: reply_clean.clone(),
                        ..Default::default()
                    };
                    let _ = self.chat.insert_message(&msg);
                    let recipients = self.chat_recipients(&chat_id);
                    let is_server_msg = parse_server_chat_id(&chat_id).is_some();
                    for peer in recipients {
                        let direct = self.mesh.as_ref().is_some_and(|m| m.is_direct(&peer));
                        if let Some(m) = &self.mesh {
                            m.send_packet(
                                peer,
                                MeshPacket::Chat {
                                    id: id.clone(),
                                    chat_id: chat_id.clone(),
                                    body: body.clone(),
                                    ts,
                                    reply_to: reply_clean.clone(),
                                },
                            );
                        }
                        // Always persist DM/group messages to D1 mailbox whenever there is no
                        // confirmed direct QUIC link, so offline peers NEVER lose messages.
                        if !direct {
                            if !is_server_msg {
                                if let Some(gid) = chat_id.strip_prefix("grp:") {
                                    self.tell(
                                        &peer,
                                        &Message::GroupMsg {
                                            group_id: gid.to_owned(),
                                            id: id.clone(),
                                            body: body.clone(),
                                            at: ts,
                                        },
                                    );
                                } else {
                                    self.tell(
                                        &peer,
                                        &Message::Chat {
                                            id: id.clone(),
                                            body: body.clone(),
                                            at: ts,
                                        },
                                    );
                                }
                            }
                            self.knock_peer(peer, None, None);
                        }
                    }
                    // Always publish server text messages to the encrypted server cloud topic so
                    // every member (online, newly joined, or reconnecting) stays 100% in sync.
                    if let Some((sid, ch_id)) = parse_server_chat_id(&chat_id)
                        && let Some(srv) = self.chat.server(sid)
                    {
                        friends::publish_server_event(
                            &srv.key,
                            &ServerCloudEvent::Msg {
                                server_id: sid.to_owned(),
                                channel_id: ch_id.to_owned(),
                                id,
                                sender_pubkey: URL_SAFE_NO_PAD.encode(self.identity.public),
                                sender_name: self.identity.name.clone(),
                                body,
                                at: ts,
                                reply_to: reply_clean,
                            },
                        );
                    }
                    self.sync();
                }
            }
            Action::EditMessage { chat_id, id, body } if self.identity.chosen => {
                let body = body.trim().to_string();
                let my_id = friends::short_id(&self.identity.public);
                if !body.is_empty()
                    && body.chars().count() <= 4000
                    && self
                        .chat
                        .edit_message(&chat_id, &id, &my_id, &body)
                        .unwrap_or(false)
                {
                    for peer in self.chat_recipients(&chat_id) {
                        let direct = self.mesh.as_ref().is_some_and(|m| m.is_direct(&peer));
                        if let Some(m) = &self.mesh {
                            m.send_packet(
                                peer,
                                MeshPacket::ChatEdit {
                                    id: id.clone(),
                                    chat_id: chat_id.clone(),
                                    body: body.clone(),
                                },
                            );
                        }
                        if !direct {
                            self.tell(
                                &peer,
                                &Message::ChatEdit {
                                    chat_id: chat_id.clone(),
                                    id: id.clone(),
                                    body: body.clone(),
                                },
                            );
                            self.knock_peer(peer, None, None);
                        }
                    }
                    self.sync();
                }
            }
            Action::DeleteMessage { chat_id, id } if self.identity.chosen => {
                let my_id = friends::short_id(&self.identity.public);
                if self.chat.delete_message(&chat_id, &id, &my_id).unwrap_or(false) {
                    for peer in self.chat_recipients(&chat_id) {
                        let direct = self.mesh.as_ref().is_some_and(|m| m.is_direct(&peer));
                        if let Some(m) = &self.mesh {
                            m.send_packet(
                                peer,
                                MeshPacket::ChatDelete {
                                    id: id.clone(),
                                    chat_id: chat_id.clone(),
                                },
                            );
                        }
                        if !direct {
                            self.tell(
                                &peer,
                                &Message::ChatDelete {
                                    chat_id: chat_id.clone(),
                                    id: id.clone(),
                                },
                            );
                            self.knock_peer(peer, None, None);
                        }
                    }
                    self.sync();
                }
            }
            Action::ToggleReaction { chat_id, id, emoji } if self.identity.chosen => {
                let my_id = friends::short_id(&self.identity.public);
                if !emoji.is_empty()
                    && emoji.chars().count() <= 8
                    && let Ok(on) = self.chat.toggle_reaction(&chat_id, &id, &my_id, &emoji)
                {
                    for peer in self.chat_recipients(&chat_id) {
                        let direct = self.mesh.as_ref().is_some_and(|m| m.is_direct(&peer));
                        if let Some(m) = &self.mesh {
                            m.send_packet(
                                peer,
                                MeshPacket::ChatReact {
                                    id: id.clone(),
                                    chat_id: chat_id.clone(),
                                    emoji: emoji.clone(),
                                    on,
                                },
                            );
                        }
                        if !direct {
                            self.tell(
                                &peer,
                                &Message::ChatReact {
                                    chat_id: chat_id.clone(),
                                    id: id.clone(),
                                    emoji: emoji.clone(),
                                    on,
                                },
                            );
                            self.knock_peer(peer, None, None);
                        }
                    }
                    self.sync();
                }
            }
            Action::SendTyping { chat_id } if self.identity.chosen => {
                if let Some(mesh) = &self.mesh {
                    for peer in self.chat_recipients(&chat_id) {
                        mesh.send_packet(peer, MeshPacket::Typing { chat_id: chat_id.clone() });
                    }
                }
                return Ok(());
            }
            Action::SendFile { chat_id, name, mime, data_b64 } if self.identity.chosen => {
                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&data_b64)
                    && !bytes.is_empty()
                    && bytes.len() <= 16 * 1024 * 1024
                {
                    let id = Uuid::new_v4().simple().to_string();
                    let safe_ext = Path::new(&name)
                        .extension()
                        .and_then(|e| e.to_str())
                        .filter(|e| e.len() <= 8 && e.chars().all(|c| c.is_ascii_alphanumeric()))
                        .unwrap_or("bin");
                    let stored_name = format!("{id}.{safe_ext}");
                    let dest = self.chat.attachments_dir().join(&stored_name);
                    if fs::write(&dest, &bytes).is_ok() {
                        let is_img = images::content_type(&stored_name).is_some();
                        let ts = friends::now();
                        let msg = ChatMessage {
                            id: id.clone(),
                            chat_id: chat_id.clone(),
                            sender: friends::short_id(&self.identity.public),
                            sender_name: self.identity.name.clone(),
                            ts,
                            kind: if is_img { "image" } else { "file" }.into(),
                            body: name.clone(),
                            meta: Some(stored_name),
                            ..Default::default()
                        };
                        let _ = self.chat.insert_message(&msg);
                        let mut delivered = 0usize;
                        for peer in self.chat_recipients(&chat_id) {
                            if self.mesh.as_ref().is_some_and(|m| {
                                m.is_online(&peer)
                                    && m.send_packet(
                                        peer,
                                        MeshPacket::File {
                                            id: id.clone(),
                                            chat_id: chat_id.clone(),
                                            name: name.clone(),
                                            mime: mime.clone(),
                                            ts,
                                            data_b64: data_b64.clone(),
                                        },
                                    )
                            }) {
                                delivered += 1;
                            }
                        }
                        if delivered == 0 {
                            toast(view, "Файл сохранён локально. Собеседник должен быть онлайн для P2P-передачи.")?;
                        }
                        self.sync();
                    }
                }
            }
            Action::CreateGroup { name, members } if self.identity.chosen => {
                let name = name.trim().to_string();
                if name.is_empty() || name.chars().count() > 32 {
                    toast(view, "Название группы — от 1 до 32 символов.")?;
                } else {
                    let mut keys = Vec::new();
                    let mut member_b64 = vec![URL_SAFE_NO_PAD.encode(self.identity.public)];
                    for id in members {
                        if let Some((_, key)) = self.friend(&id).filter(|(f, _)| f.status == Status::Friend) {
                            let enc = URL_SAFE_NO_PAD.encode(key);
                            if !member_b64.contains(&enc) {
                                member_b64.push(enc);
                                keys.push(key);
                            }
                        }
                    }
                    if keys.is_empty() {
                        toast(view, "Выберите хотя бы одного друга.")?;
                    } else {
                        let group_id = Uuid::new_v4().simple().to_string();
                        let mut key = [0u8; 32];
                        rand::rngs::OsRng.fill_bytes(&mut key);
                        let group = Group {
                            id: group_id.clone(),
                            name: name.clone(),
                            key,
                            members: member_b64.clone(),
                            created_at: friends::now(),
                        };
                        let _ = self.chat.upsert_group(&group);
                        let key_b64 = group.key_b64();
                        for peer in keys {
                            self.tell(
                                &peer,
                                &Message::GroupInvite {
                                    group_id: group_id.clone(),
                                    name: name.clone(),
                                    key: key_b64.clone(),
                                    members: member_b64.clone(),
                                },
                            );
                        }
                        self.active_chat = Some(group.chat_id());
                        self.sync();
                    }
                }
            }
            Action::LeaveGroup { group_id } => {
                if let Some(group) = self.chat.group(&group_id) {
                    let cid = group.chat_id();
                    for peer in group.member_keys() {
                        if peer != self.identity.public {
                            self.tell(&peer, &Message::GroupLeave { group_id: group_id.clone() });
                        }
                    }
                    let _ = self.chat.delete_group(&group_id);
                    if self.active_chat.as_deref() == Some(cid.as_str()) {
                        self.active_chat = None;
                    }
                    if self.active_call.as_ref().is_some_and(|c| c.chat_id == cid) {
                        self.stop_active_call();
                    }
                    self.sync();
                }
            }
            Action::SelectServer { server_id } => {
                match server_id {
                    Some(sid) => {
                        if let Some(srv) = self.chat.server(&sid) {
                            self.active_server = Some(sid.clone());
                            let already_on_server = self
                                .active_chat
                                .as_deref()
                                .and_then(parse_server_chat_id)
                                .is_some_and(|(s, c)| s == sid && srv.has_channel(c));
                            if !already_on_server
                                && let Some(ch) = srv
                                    .channels
                                    .iter()
                                    .find(|c| c.kind == "text")
                                    .or_else(|| srv.channels.first())
                            {
                                let cid = server_channel_chat_id(&sid, &ch.id);
                                let latest = self.chat.latest_ts(&cid);
                                self.chat.mark_read(&cid, latest);
                                self.active_chat = Some(cid);
                            }
                            for peer in srv.member_keys() {
                                if peer != self.identity.public {
                                    self.knock_peer(peer, None, None);
                                }
                            }
                            self.fetch_server_cloud(&srv, false);
                            self.request_server_voice_sync(&sid, false);
                        } else {
                            self.active_server = None;
                        }
                    }
                    None => {
                        self.active_server = None;
                        if self
                            .active_chat
                            .as_deref()
                            .is_some_and(|c| c.starts_with("srv:"))
                        {
                            self.active_chat = None;
                        }
                    }
                }
                self.sync();
            }
            Action::CreateServer { name, members } if self.identity.chosen => {
                let name = name.trim().to_string();
                if name.is_empty() || name.chars().count() > 40 {
                    toast(view, "Название сервера — от 1 до 40 символов.")?;
                } else {
                    let now = friends::now();
                    let server_id = Uuid::new_v4().simple().to_string()[..12].to_string();
                    let mut key = [0u8; 32];
                    rand::rngs::OsRng.fill_bytes(&mut key);
                    let me_b64 = URL_SAFE_NO_PAD.encode(self.identity.public);
                    let mut srv_members = vec![ServerMember {
                        pubkey: me_b64.clone(),
                        name: self.identity.name.clone(),
                    }];
                    let mut invited_keys = Vec::new();
                    for id in members {
                        if let Some((f, k)) = self.friend(&id).filter(|(f, _)| f.status == Status::Friend) {
                            let enc = URL_SAFE_NO_PAD.encode(k);
                            if !srv_members.iter().any(|m| m.pubkey == enc) {
                                srv_members.push(ServerMember {
                                    pubkey: enc,
                                    name: f.name.clone(),
                                });
                                invited_keys.push(k);
                            }
                        }
                    }
                    let channels = vec![
                        ServerChannel {
                            id: "general".into(),
                            name: "общее".into(),
                            kind: "text".into(),
                            position: 0,
                        },
                        ServerChannel {
                            id: "voice-1".into(),
                            name: "Голосовой".into(),
                            kind: "voice".into(),
                            position: 0,
                        },
                    ];
                    let srv = Server {
                        id: server_id.clone(),
                        name: name.clone(),
                        owner: me_b64,
                        key,
                        rev: 1,
                        icon_b64: None,
                        channels,
                        members: srv_members,
                        created_at: now,
                    };
                    let _ = self.chat.upsert_server(&srv);
                    self.broadcast_server_sync(&srv, true);
                    self.publish_server_snapshot(&srv);
                    for peer in invited_keys {
                        self.knock_peer(peer, None, None);
                    }
                    self.active_server = Some(server_id.clone());
                    self.active_chat = Some(server_channel_chat_id(&server_id, "general"));
                    self.sync();
                    toast(view, &format!("Сервер «{name}» создан."))?;
                }
            }
            Action::JoinServerCode { code } if self.identity.chosen => {
                match decode_server_invite(&code) {
                    Ok(payload) => {
                        let target_vc = payload.vc.clone();
                        if let Some(existing) = self.chat.server(&payload.id) {
                            self.active_server = Some(existing.id.clone());
                            self.fetch_server_cloud(&existing, true);
                            if let Some(vc_id) = target_vc {
                                if existing
                                    .channel(&vc_id)
                                    .is_some_and(|c| c.kind == "voice")
                                {
                                    let cid = server_channel_chat_id(&existing.id, &vc_id);
                                    self.active_chat = Some(cid.clone());
                                    if self.active_call.as_ref().is_none_or(|c| c.chat_id != cid) {
                                        self.start_call(cid, None, true, view)?;
                                    } else {
                                        self.sync();
                                    }
                                    toast(view, &format!("Подключение к каналу «{}»…", existing.name))?;
                                } else {
                                    self.pending_voice_join = Some((existing.id.clone(), vc_id));
                                    self.sync();
                                    toast(view, &format!("Вы уже на сервере «{}».", existing.name))?;
                                }
                            } else {
                                if let Some(ch) = existing
                                    .channels
                                    .iter()
                                    .find(|c| c.kind == "text")
                                    .or_else(|| existing.channels.first())
                                {
                                    self.active_chat = Some(server_channel_chat_id(&existing.id, &ch.id));
                                }
                                self.sync();
                                toast(view, &format!("Вы уже на сервере «{}».", existing.name))?;
                            }
                        } else if let Ok(key_vec) = URL_SAFE_NO_PAD.decode(&payload.k)
                            && let Ok(key_arr) = <[u8; 32]>::try_from(key_vec.as_slice())
                        {
                            let now = friends::now();
                            let me_b64 = URL_SAFE_NO_PAD.encode(self.identity.public);
                            let mut members = vec![ServerMember {
                                pubkey: me_b64.clone(),
                                name: self.identity.name.clone(),
                            }];
                            let mut bootstrap_keys = Vec::new();
                            for b in &payload.b {
                                if let Some(pk) = friends::parse_public(b) {
                                    let enc = URL_SAFE_NO_PAD.encode(pk);
                                    if !members.iter().any(|m| m.pubkey == enc) {
                                        members.push(ServerMember {
                                            pubkey: enc,
                                            name: self.peer_name(&pk),
                                        });
                                    }
                                    if pk != self.identity.public && !bootstrap_keys.contains(&pk) {
                                        bootstrap_keys.push(pk);
                                    }
                                }
                            }
                            let srv = Server {
                                id: payload.id.clone(),
                                name: payload.n.clone(),
                                owner: payload.o.clone(),
                                key: key_arr,
                                rev: 0,
                                icon_b64: None,
                                channels: vec![
                                    ServerChannel {
                                        id: "general".into(),
                                        name: "общее".into(),
                                        kind: "text".into(),
                                        position: 0,
                                    },
                                    ServerChannel {
                                        id: "voice-1".into(),
                                        name: "Голосовой".into(),
                                        kind: "voice".into(),
                                        position: 0,
                                    },
                                ],
                                members,
                                created_at: now,
                            };
                            let _ = self.chat.upsert_server(&srv);
                            self.active_server = Some(payload.id.clone());
                            self.active_chat = Some(server_channel_chat_id(&payload.id, "general"));
                            if let Some(vc_id) = target_vc {
                                if srv.channel(&vc_id).is_some_and(|c| c.kind == "voice") {
                                    let cid = server_channel_chat_id(&payload.id, &vc_id);
                                    self.active_chat = Some(cid.clone());
                                    self.start_call(cid, None, true, view)?;
                                } else {
                                    self.pending_voice_join = Some((payload.id.clone(), vc_id));
                                }
                            }
                            self.sync();
                            // Pull the latest channels/members/messages from the E2E cloud topic immediately
                            // (works even when the owner and all other members are offline!) and announce our join.
                            friends::publish_server_event(
                                &srv.key,
                                &ServerCloudEvent::Join {
                                    server_id: payload.id.clone(),
                                    pubkey: me_b64,
                                    name: self.identity.name.clone(),
                                    at: now,
                                },
                            );
                            self.fetch_server_cloud(&srv, true);
                            let join_msg = Message::ServerJoin {
                                server_id: payload.id.clone(),
                                key: payload.k.clone(),
                                name: self.identity.name.clone(),
                            };
                            for peer in bootstrap_keys {
                                self.tell(&peer, &join_msg);
                                self.knock_peer_urgent(peer, None, None, true);
                            }
                            toast(view, &format!("Вы вошли на сервер «{}».", payload.n))?;
                        }
                    }
                    Err(error) => {
                        toast(view, &error.to_string())?;
                    }
                }
            }
            Action::CopyServerInvite { server_id } if self.identity.chosen => {
                if let Some(srv) = self.chat.server(&server_id) {
                    let link = encode_server_invite(&srv, &self.identity.public);
                    copy(view, &link, "Ссылка-приглашение скопирована")?;
                }
            }
            Action::CopyVoiceInvite { server_id, channel_id } if self.identity.chosen => {
                if let Some(srv) = self.chat.server(&server_id)
                    && srv.channel(&channel_id).is_some_and(|c| c.kind == "voice")
                {
                    let link = format!("{}#vc={channel_id}", encode_server_invite(&srv, &self.identity.public));
                    copy(view, &link, "Ссылка в голосовой канал скопирована")?;
                }
            }
            Action::InviteToServer { server_id, id } => {
                if let Err(error) = self.invite_to_server(&server_id, &id, view) {
                    view.evaluate_script(&format!(
                        "window.duo.serverInviteFailed({}, {});",
                        serde_json::to_string(&server_id)?,
                        serde_json::to_string(&id)?,
                    ))?;
                    toast(view, &error.to_string())?;
                }
            }
            Action::CreateChannel { server_id, name, kind } if self.identity.chosen => {
                let clean = name.trim().to_string();
                let kind = if kind == "voice" { "voice" } else { "text" };
                let me_b64 = URL_SAFE_NO_PAD.encode(self.identity.public);
                if clean.is_empty() || clean.chars().count() > 32 {
                    toast(view, "Название канала — от 1 до 32 символов.")?;
                } else if let Some(mut srv) = self.chat.server(&server_id) {
                    if srv.owner != me_b64 {
                        toast(view, "Создавать каналы может только владелец сервера.")?;
                    } else if srv.channels.len() >= 64 {
                        toast(view, "Достигнут лимит каналов на сервере.")?;
                    } else {
                        let next_pos = srv
                            .channels
                            .iter()
                            .filter(|c| c.kind == kind)
                            .map(|c| c.position + 1)
                            .max()
                            .unwrap_or(0);
                        let ch_id = Uuid::new_v4().simple().to_string()[..8].to_string();
                        srv.channels.push(ServerChannel {
                            id: ch_id.clone(),
                            name: clean,
                            kind: kind.to_owned(),
                            position: next_pos,
                        });
                        srv.rev = srv.rev.saturating_add(1);
                        let _ = self.chat.upsert_server(&srv);
                        self.broadcast_server_sync(&srv, true);
                        self.publish_server_snapshot(&srv);
                        if kind == "text" {
                            self.active_chat = Some(server_channel_chat_id(&server_id, &ch_id));
                        }
                        self.sync();
                    }
                }
            }
            Action::DeleteChannel { server_id, channel_id } if self.identity.chosen => {
                let me_b64 = URL_SAFE_NO_PAD.encode(self.identity.public);
                if let Some(mut srv) = self.chat.server(&server_id) {
                    if srv.owner != me_b64 {
                        toast(view, "Удалять каналы может только владелец сервера.")?;
                    } else if let Some(idx) = srv.channels.iter().position(|c| c.id == channel_id) {
                        let is_text = srv.channels[idx].kind == "text";
                        let text_count = srv.channels.iter().filter(|c| c.kind == "text").count();
                        if is_text && text_count <= 1 {
                            toast(view, "На сервере должен остаться хотя бы один текстовый канал.")?;
                        } else {
                            srv.channels.remove(idx);
                            srv.rev = srv.rev.saturating_add(1);
                            let cid = server_channel_chat_id(&server_id, &channel_id);
                            let _ = self.chat.delete_server_channel(&server_id, &channel_id);
                            let _ = self.chat.upsert_server(&srv);
                            self.voice_presence
                                .retain(|(sid, _), v| !(sid == &server_id && v.channel_id == channel_id));
                            if self.active_call.as_ref().is_some_and(|c| c.chat_id == cid) {
                                self.stop_active_call();
                            }
                            if self.active_chat.as_deref() == Some(cid.as_str()) {
                                self.active_chat = srv
                                    .channels
                                    .iter()
                                    .find(|c| c.kind == "text")
                                    .map(|c| server_channel_chat_id(&server_id, &c.id));
                            }
                            self.broadcast_server_sync(&srv, true);
                            self.publish_server_snapshot(&srv);
                            self.sync();
                        }
                    }
                }
            }
            Action::RenameServer { server_id, name } if self.identity.chosen => {
                let clean = name.trim().to_string();
                let me_b64 = URL_SAFE_NO_PAD.encode(self.identity.public);
                if clean.is_empty() || clean.chars().count() > 40 {
                    toast(view, "Название сервера — от 1 до 40 символов.")?;
                } else if let Some(mut srv) = self.chat.server(&server_id)
                    && srv.owner == me_b64
                {
                    srv.name = clean;
                    srv.rev = srv.rev.saturating_add(1);
                    let _ = self.chat.upsert_server(&srv);
                    self.broadcast_server_sync(&srv, true);
                    self.publish_server_snapshot(&srv);
                    self.sync();
                    toast(view, "Название сервера обновлено.")?;
                }
            }
            Action::SetServerIcon { server_id, data_b64 } if self.identity.chosen => {
                let me_b64 = URL_SAFE_NO_PAD.encode(self.identity.public);
                if let Some(mut srv) = self.chat.server(&server_id)
                    && srv.owner == me_b64
                {
                    let valid = if data_b64.is_empty() {
                        true
                    } else {
                        base64::engine::general_purpose::STANDARD
                            .decode(data_b64.as_bytes())
                            .is_ok_and(|b| b.len() <= 96 * 1024)
                    };
                    if valid {
                        let icon_opt = (!data_b64.is_empty()).then_some(data_b64);
                        self.apply_server_icon_bytes(&server_id, icon_opt.as_deref());
                        srv.icon_b64 = icon_opt;
                        srv.rev = srv.rev.saturating_add(1);
                        let _ = self.chat.upsert_server(&srv);
                        self.broadcast_server_sync(&srv, false);
                        self.sync();
                    }
                }
            }
            Action::KickServerMember { server_id, pubkey } if self.identity.chosen => {
                let me_b64 = URL_SAFE_NO_PAD.encode(self.identity.public);
                if pubkey != me_b64
                    && let Some(mut srv) = self.chat.server(&server_id)
                    && srv.owner == me_b64
                {
                    srv.members.retain(|m| m.pubkey != pubkey);
                    srv.rev = srv.rev.saturating_add(1);
                    let _ = self.chat.upsert_server(&srv);
                    if let Some(tk) = friends::parse_public(&pubkey) {
                        self.voice_presence.remove(&(server_id.clone(), tk));
                        self.tell(
                            &tk,
                            &Message::ServerKick {
                                server_id: server_id.clone(),
                                target: pubkey.clone(),
                            },
                        );
                    }
                    self.broadcast_server_sync(&srv, true);
                    self.publish_server_snapshot(&srv);
                    friends::publish_server_event(
                        &srv.key,
                        &ServerCloudEvent::Kick {
                            server_id: server_id.clone(),
                            target: pubkey,
                            by: me_b64,
                            at: friends::now(),
                        },
                    );
                    self.sync();
                }
            }
            Action::LeaveServer { server_id } => {
                if let Some(srv) = self.chat.server(&server_id) {
                    let me_b64 = URL_SAFE_NO_PAD.encode(self.identity.public);
                    let is_owner = srv.owner == me_b64;
                    for peer in srv.member_keys() {
                        if peer == self.identity.public {
                            continue;
                        }
                        if is_owner {
                            self.tell(
                                &peer,
                                &Message::ServerKick {
                                    server_id: server_id.clone(),
                                    target: URL_SAFE_NO_PAD.encode(peer),
                                },
                            );
                        } else {
                            self.tell(
                                &peer,
                                &Message::ServerLeave {
                                    server_id: server_id.clone(),
                                },
                            );
                        }
                    }
                    if !is_owner {
                        friends::publish_server_event(
                            &srv.key,
                            &ServerCloudEvent::Leave {
                                server_id: server_id.clone(),
                                pubkey: me_b64,
                                at: friends::now(),
                            },
                        );
                    }
                    if self
                        .active_call
                        .as_ref()
                        .and_then(|c| parse_server_chat_id(&c.chat_id))
                        .is_some_and(|(sid, _)| sid == server_id)
                    {
                        self.stop_active_call();
                    }
                    let _ = self.chat.delete_server(&server_id);
                    self.apply_server_icon_bytes(&server_id, None);
                    self.voice_presence.retain(|(sid, _), _| sid != &server_id);
                    if self.active_server.as_deref() == Some(server_id.as_str()) {
                        self.active_server = None;
                    }
                    if self
                        .active_chat
                        .as_deref()
                        .and_then(parse_server_chat_id)
                        .is_some_and(|(sid, _)| sid == server_id)
                    {
                        self.active_chat = None;
                    }
                    self.sync();
                }
            }
            Action::JoinVoiceChannel { server_id, channel_id } if self.identity.chosen => {
                if let Some(srv) = self.chat.server(&server_id)
                    && srv
                        .channel(&channel_id)
                        .is_some_and(|ch| ch.kind == "voice")
                {
                    let cid = server_channel_chat_id(&server_id, &channel_id);
                    self.active_server = Some(server_id);
                    let already_in = self
                        .active_call
                        .as_ref()
                        .is_some_and(|c| c.chat_id == cid);
                    if !already_in {
                        self.start_call(cid, None, true, view)?;
                    } else {
                        self.sync();
                    }
                }
            }
            Action::SetDrawerChat { chat_id } => {
                if let Some(cid) = chat_id {
                    let latest = self.chat.latest_ts(&cid);
                    self.chat.mark_read(&cid, latest);
                    self.drawer_chat = Some(cid);
                } else {
                    self.drawer_chat = None;
                }
                self.sync();
            }
            Action::CallHostGame if self.identity.chosen => {
                if self.active_call.is_some() {
                    let idle = self.game_session_idle();
                    let already_hosting = self.host.session.is_some() || self.setup.session.is_some();
                    if idle {
                        if let Some(call) = self.active_call.as_mut() {
                            call.hosting_lobby = true;
                            call.announced_lobby_code = None;
                        }
                        self.host_for.clear();
                        self.begin_hosting();
                        self.sync();
                        toast(view, "Запускаем игру для участников канала…")?;
                    } else if already_hosting {
                        if let Some(call) = self.active_call.as_mut() {
                            call.hosting_lobby = true;
                            call.announced_lobby_code = None;
                        }
                        self.sync();
                    } else {
                        toast(view, "Сначала завершите текущую игровую сессию.")?;
                    }
                }
            }
            Action::CallJoinGame { options } if self.identity.chosen => {
                if !self.game_session_idle() {
                    toast(view, "Сначала завершите текущую игровую сессию.")?;
                } else if let Some((_, host_name, code)) = self
                    .active_call
                    .as_ref()
                    .and_then(|c| c.remote_lobby.clone())
                {
                    match Invite::decode(&code) {
                        Ok(invite) => match Preferences::parse(&options) {
                            Ok(preferences) => {
                                self.start_guest(invite, preferences);
                                toast(view, &format!("Подключаемся к игре {host_name}…"))?;
                            }
                            Err(error) => {
                                self.guest.fail_video(error);
                                toast(view, "Проверьте настройки видео.")?;
                            }
                        },
                        Err(error) => {
                            toast(view, &error.to_string())?;
                        }
                    }
                }
            }
            Action::CallStart { chat_id } if self.identity.chosen => {
                self.start_call(chat_id, None, false, view)?;
            }
            Action::CallInvitePeer { id } if self.identity.chosen => {
                if let Some((friend, new_key)) = self.friend(&id)
                    && let Some(call_snapshot) = self.active_call.as_ref().map(|c| {
                        (c.call_id.clone(), c.chat_id.clone(), c.peers.keys().copied().collect::<Vec<_>>())
                    })
                {
                    let (call_id, current_chat_id, current_peers) = call_snapshot;
                    let new_b64 = URL_SAFE_NO_PAD.encode(new_key);
                    let target_chat_id = if let Some(gid) = current_chat_id.strip_prefix("grp:") {
                        if let Some(mut grp) = self.chat.group(gid)
                            && !grp.members.contains(&new_b64)
                        {
                            grp.members.push(new_b64.clone());
                            let _ = self.chat.upsert_group(&grp);
                            let invite = Message::GroupInvite {
                                group_id: grp.id.clone(),
                                name: grp.name.clone(),
                                key: grp.key_b64(),
                                members: grp.members.clone(),
                            };
                            for k in grp.member_keys() {
                                if k != self.identity.public {
                                    self.tell(&k, &invite);
                                }
                            }
                        }
                        current_chat_id.clone()
                    } else {
                        // Seamlessly upgrade 1-on-1 DM call to a group call without dropping VoiceEngine!
                        let mut member_keys = vec![self.identity.public];
                        if let Some(dm_short) = current_chat_id.strip_prefix("dm:")
                            && let Some((_, k)) = self.friend(dm_short)
                        {
                            member_keys.push(k);
                        }
                        for k in &current_peers {
                            if !member_keys.contains(k) {
                                member_keys.push(*k);
                            }
                        }
                        if !member_keys.contains(&new_key) {
                            member_keys.push(new_key);
                        }
                        let mut names: Vec<String> = member_keys
                            .iter()
                            .filter(|k| **k != self.identity.public)
                            .map(|k| self.peer_name(k))
                            .collect();
                        names.truncate(3);
                        let gname = names.join(", ");
                        let mut key = [0u8; 32];
                        rand::rngs::OsRng.fill_bytes(&mut key);
                        let grp = Group {
                            id: Uuid::new_v4().simple().to_string()[..12].to_string(),
                            name: if gname.is_empty() { friend.name.clone() } else { gname },
                            key,
                            members: member_keys.iter().map(|k| URL_SAFE_NO_PAD.encode(k)).collect(),
                            created_at: friends::now(),
                        };
                        let gcid = grp.chat_id();
                        let _ = self.chat.upsert_group(&grp);
                        let invite = Message::GroupInvite {
                            group_id: grp.id.clone(),
                            name: grp.name.clone(),
                            key: grp.key_b64(),
                            members: grp.members.clone(),
                        };
                        for k in &member_keys {
                            if *k != self.identity.public {
                                self.tell(k, &invite);
                            }
                        }
                        if let Some(call) = self.active_call.as_mut() {
                            call.chat_id = gcid.clone();
                            call.title = grp.name.clone();
                        }
                        self.active_chat = Some(gcid.clone());
                        gcid
                    };

                    if let Some(call) = self.active_call.as_mut() {
                        call.ringing_peers.insert(new_key);
                        call.started_at = Instant::now();
                    }
                    let invite_seq = self.next_call_seq();
                    if let Some(mesh) = &self.mesh {
                        for k in &current_peers {
                            mesh.send_packet(
                                *k,
                                MeshPacket::CallJoin {
                                    call_id: call_id.clone(),
                                    chat_id: target_chat_id.clone(),
                                    seq: invite_seq,
                                },
                            );
                        }
                        mesh.send_packet(
                            new_key,
                            MeshPacket::CallJoin {
                                call_id: call_id.clone(),
                                chat_id: target_chat_id.clone(),
                                seq: invite_seq,
                            },
                        );
                    }
                    self.knock_peer_urgent(new_key, Some(call_id), Some(target_chat_id), true);
                    self.sync();
                    toast(view, &format!("Зовём {} в звонок…", friend.name))?;
                }
            }
            Action::AcceptCall { chat_id } if self.identity.chosen => {
                let (was_incoming, call_id_override) = match self.incoming_call.as_ref() {
                    Some(ic) if ic.chat_id == chat_id => (
                        true,
                        (!ic.call_id.is_empty()).then(|| ic.call_id.clone()),
                    ),
                    _ => (false, None),
                };
                self.incoming_call = None;
                self.active_chat = Some(chat_id.clone());
                self.start_call(chat_id, call_id_override, was_incoming, view)?;
            }
            Action::DeclineCall { chat_id } => {
                let declined_call_id = self
                    .incoming_call
                    .as_ref()
                    .filter(|c| c.chat_id == chat_id)
                    .map(|c| c.call_id.clone())
                    .filter(|id| !id.is_empty())
                    .unwrap_or_else(|| self.canonical_call_id(&chat_id));
                if self.incoming_call.as_ref().is_some_and(|c| c.chat_id == chat_id) {
                    self.incoming_call = None;
                }
                let decline_seq = self.next_call_seq();
                let decline_recipients = self.chat_recipients(&chat_id);
                if let Some(mesh) = &self.mesh {
                    for peer in decline_recipients {
                        mesh.send_packet(
                            peer,
                            MeshPacket::CallLeave {
                                call_id: declined_call_id.clone(),
                                seq: decline_seq,
                            },
                        );
                    }
                }
                self.declined_calls
                    .insert(chat_id, Instant::now() + Duration::from_secs(60));
            }
            Action::CallLeave => {
                let left_chat = self.active_call.as_ref().map(|c| c.chat_id.clone());
                self.stop_active_call();
                if let Some(left) = left_chat
                    && self.active_chat.as_deref() == Some(left.as_str())
                    && let Some((sid, _)) = parse_server_chat_id(&left)
                    && let Some(srv) = self.chat.server(sid)
                {
                    self.active_chat = srv
                        .channels
                        .iter()
                        .find(|c| c.kind == "text")
                        .map(|c| server_channel_chat_id(sid, &c.id));
                }
                self.sync();
            }
            Action::CallToggleMute | Action::CallToggleDeafen
            | Action::CallSetMute { .. } | Action::CallSetDeafen { .. } => {
                let prev = self.voice_controls;
                if !self.voice_controls.apply(&action) {
                    return Ok(());
                }
                let VoiceControls { muted, deafened } = self.voice_controls;
                // When minimized, in tray, or unfocused behind a fullscreen game, WebView2
                // may be hidden or have its AudioContext throttled. Play the mute/deafen cue
                // immediately via native audio and tell the UI not to replay it on next focus.
                if !self.window_focused && self.active_call.is_some() {
                    self.suppress_control_sfx = true;
                    if self.sounds {
                        if prev.deafened != deafened {
                            crate::audio::play_voice_cue(if deafened { "deafen" } else { "undeafen" });
                        } else if prev.muted != muted {
                            crate::audio::play_voice_cue(if muted { "mute" } else { "unmute" });
                        }
                    }
                }
                if let Some((call_id, peers, sharing)) = self.active_call.as_ref().map(|call| {
                    call.voice.set_controls(muted, deafened);
                    (
                        call.call_id.clone(),
                        call.peers.keys().copied().collect::<Vec<_>>(),
                        call.sharer.is_some(),
                    )
                }) {
                    let state_seq = self.next_call_seq();
                    if let Some(mesh) = &self.mesh {
                        for peer in peers {
                            mesh.send_packet(
                                peer,
                                MeshPacket::CallState {
                                    call_id: call_id.clone(),
                                    muted,
                                    deafened,
                                    sharing,
                                    seq: state_seq,
                                },
                            );
                        }
                    }
                    self.broadcast_voice_presence();
                    self.sync();
                }
            }
            Action::CallSetPtt { pressed } => {
                if let Some(call) = self.active_call.as_ref() {
                    call.voice.set_ptt_pressed(pressed);
                }
                return Ok(());
            }
            Action::ListShareSources => {
                let sources = crate::screenshare::list_sources();
                self.share_sources = sources.clone();
                self.thumb_gen = self.thumb_gen.wrapping_add(1);
                let seq = self.thumb_gen;
                let tx = self.jobs.0.clone();
                let wake = self.wake.clone();
                thread::spawn(move || {
                    let thumbs = crate::screenshare::capture_source_thumbnails(&sources);
                    let _ = tx.send(Job::ShareSources { seq, sources, thumbs });
                    wake();
                });
            }
            Action::CallStartScreen { source_id, max_height, fps, audio, show_cursor } => {
                if self.show_cursor != show_cursor {
                    self.show_cursor = show_cursor;
                    if save_prefs(&self.data, self.discord.unwrap_or(true), self.sounds, self.dnd, show_cursor, &self.cloud_url).is_err() {
                        toast(view, "Не удалось сохранить настройку курсора.")?;
                    }
                }
                self.start_screen_share(
                    ShareConfig { source_id, max_height, fps, audio, show_cursor },
                    view,
                )?;
            }
            Action::CallStopScreen => {
                self.stop_screen_share();
            }
            Action::CallWatchScreen { id } => {
                let target = id.and_then(|sid| {
                    if sid == friends::short_id(&self.identity.public) {
                        Some(self.identity.public)
                    } else {
                        self.active_call
                            .as_ref()
                            .and_then(|c| {
                                c.streams
                                    .keys()
                                    .find(|k| friends::short_id(k) == sid)
                                    .copied()
                            })
                            .or_else(|| self.friend(&sid).map(|(_, k)| k))
                    }
                });
                self.set_watching_screen(target);
                self.sync_call_view();
            }
            Action::CallWatchScreens { ids } => {
                if let Some(call) = self.active_call.as_mut() {
                    let mut remote_set = HashSet::new();
                    let mut first_valid = None;
                    for sid in ids {
                        let resolved = if sid == friends::short_id(&self.identity.public) {
                            Some(self.identity.public)
                        } else {
                            call.streams
                                .keys()
                                .find(|k| friends::short_id(k) == sid)
                                .copied()
                        };
                        if let Some(k) = resolved
                            && call.streams.contains_key(&k)
                        {
                            if first_valid.is_none() {
                                first_valid = Some(k);
                            }
                            if k != self.identity.public {
                                remote_set.insert(k);
                                if let Some(mesh) = &self.mesh {
                                    mesh.send_packet(
                                        k,
                                        MeshPacket::ScreenKeyframeReq {
                                            call_id: call.call_id.clone(),
                                        },
                                    );
                                }
                            }
                        }
                    }
                    *call.watching_screen.lock().unwrap_or_else(|e| e.into_inner()) = first_valid;
                    call.voice.set_watched_screens(remote_set);
                }
                self.sync_call_view();
            }
            Action::CallRequestKeyframe { stream_id } => {
                if let Some(call) = self.active_call.as_ref() {
                    let self_sid = format!("{:016x}", stream_id_for(&self.identity.public));
                    if stream_id == self_sid {
                        if let Some(s) = &call.sharer {
                            s.request_keyframe();
                        }
                    } else if let Some(mesh) = &self.mesh
                        && let Some(&peer) = call.streams.keys().find(|peer| {
                            format!("{:016x}", stream_id_for(peer)) == stream_id
                        })
                    {
                        let call_id = call.call_id.clone();
                        mesh.send_packet(peer, MeshPacket::ScreenKeyframeReq { call_id: call_id.clone() });
                        // Voice can continue on a relay while video needs a direct
                        // link. Refresh candidates only for the stalled peer.
                        if !mesh.is_direct(&peer) {
                            self.knock_peer_urgent(peer, Some(call_id), Some(call.chat_id.clone()), false);
                        }
                    }
                }
                return Ok(());
            }
            Action::CallSetPreview { on } => {
                if let Some(call) = self.active_call.as_mut() {
                    call.preview_self = on;
                }
                self.sync_call_view();
            }
            Action::CallPeerVolume { id, volume } => {
                let clamped = volume.clamp(0.0, 2.0);
                self.peer_audio_prefs.voice_volumes.insert(id.clone(), clamped);
                let _ = save_peer_audio_prefs(&self.data, &self.peer_audio_prefs);
                if let Some(call) = self.active_call.as_ref() {
                    let key = call
                        .peers
                        .keys()
                        .find(|k| friends::short_id(k) == id)
                        .copied()
                        .or_else(|| self.friend(&id).map(|(_, k)| k));
                    if let Some(key) = key {
                        call.voice.set_peer_volume(key, clamped);
                    }
                }
                self.sync_call_view();
            }
            Action::CallPeerMute { id, muted } => {
                if muted {
                    self.peer_audio_prefs.voice_mutes.insert(id.clone());
                } else {
                    self.peer_audio_prefs.voice_mutes.remove(&id);
                }
                let _ = save_peer_audio_prefs(&self.data, &self.peer_audio_prefs);
                if let Some(call) = self.active_call.as_ref() {
                    let key = call
                        .peers
                        .keys()
                        .find(|k| friends::short_id(k) == id)
                        .copied()
                        .or_else(|| self.friend(&id).map(|(_, k)| k));
                    if let Some(key) = key {
                        call.voice.set_peer_muted(key, muted);
                    }
                }
                self.sync_call_view();
            }
            Action::CallToggleScreen => {
                if self.active_call.as_ref().is_some_and(|c| c.sharer.as_ref().is_some_and(|s| !s.is_camera)) {
                    self.stop_screen_share();
                } else {
                    self.start_screen_share(ShareConfig {
                        show_cursor: self.show_cursor,
                        ..ShareConfig::default()
                    }, view)?;
                }
            }
            Action::CallToggleCamera => {
                if self.active_call.as_ref().is_some_and(|c| c.sharer.as_ref().is_some_and(|s| s.is_camera)) {
                    self.stop_screen_share();
                } else {
                    self.has_camera = crate::screenshare::has_camera();
                    if !self.has_camera {
                        toast(view, "Камера не найдена.")?;
                        self.sync_call_view();
                    } else {
                        self.start_screen_share(
                            ShareConfig {
                                source_id: "camera:0".into(),
                                max_height: 720,
                                fps: 30,
                                audio: false,
                                show_cursor: false,
                            },
                            view,
                        )?;
                    }
                }
            }
            Action::CallScreenVolume { id, volume } => {
                let clamped = volume.clamp(0.0, 2.0);
                if let Some(peer_id) = id {
                    self.peer_audio_prefs.screen_volumes.insert(peer_id.clone(), clamped);
                    let _ = save_peer_audio_prefs(&self.data, &self.peer_audio_prefs);
                    if let Some(call) = self.active_call.as_ref() {
                        let key = call
                            .streams
                            .keys()
                            .chain(call.peers.keys())
                            .find(|k| friends::short_id(k) == peer_id)
                            .copied()
                            .or_else(|| self.friend(&peer_id).map(|(_, k)| k));
                        if let Some(key) = key {
                            call.voice.set_peer_screen_volume(key, clamped);
                        }
                    }
                } else if let Some(call) = self.active_call.as_ref() {
                    call.voice.set_screen_volume(clamped);
                }
                self.sync_call_view();
            }
            Action::SetVoicePrefs { mut prefs } => {
                prefs.ptt_key.clone_from(&self.voice_prefs.ptt_key);
                self.voice_prefs = prefs.clone();
                self.hotkey_shared.ptt_enabled.store(prefs.ptt, Ordering::Relaxed);
                let _ = save_voice_prefs(&self.data, &prefs);
                if let Some(call) = self.active_call.as_ref() {
                    call.voice.set_prefs(prefs.clone());
                }
                if let Some(test) = self.mic_test.as_ref() {
                    test.set_prefs(prefs);
                }
            }
            Action::SetHotkeys { hotkeys } => {
                let hotkeys = *hotkeys;
                *self.hotkey_shared.hotkeys.lock().unwrap_or_else(|e| e.into_inner()) = hotkeys.clone();
                if self.voice_prefs.ptt_key != hotkeys.ptt.code {
                    self.voice_prefs.ptt_key = hotkeys.ptt.code.clone();
                    let _ = save_voice_prefs(&self.data, &self.voice_prefs);
                }
                if save_hotkeys(&self.data, &hotkeys).is_err() {
                    toast(view, "Не удалось сохранить горячие клавиши.")?;
                }
                return Ok(());
            }
            Action::OpenUrl { url } => {
                if url.starts_with("https://") || url.starts_with("http://") {
                    open_or_toast(view, OsStr::new(&url))?;
                }
                return Ok(());
            }
            Action::ToggleMicTest => {
                if self.mic_test.take().is_some() {
                    self.mic_testing = false;
                    self.mic_test_level = 0.0;
                } else {
                    self.mic_test = Some(MicTest::start(self.voice_prefs.clone()));
                    self.mic_testing = true;
                }
            }
            Action::StopMicTest => {
                self.mic_test = None;
                self.mic_testing = false;
                self.mic_test_level = 0.0;
            }
            Action::RefreshDevices => {
                let (ins, outs) = crate::voice::list_devices();
                self.audio_inputs = ins;
                self.audio_outputs = outs;
                self.has_camera = crate::screenshare::has_camera();
                self.sync_call_view();
            }
            Action::SaveImage { file, name } => {
                match images::save(view, self.chat.attachments_dir(), &file, &name) {
                    Ok(true) => toast(view, "Оригинал сохранён.")?,
                    Ok(false) => {}
                    Err(_) => toast(view, "Не удалось сохранить изображение.")?,
                }
            }
            Action::OpenAttachment { file } => {
                if safe_attachment_filename(&file) {
                    let full = self.chat.attachments_dir().join(&file);
                    if full.is_file() {
                        let safe_open = Path::new(&file)
                            .extension()
                            .and_then(|e| e.to_str())
                            .map(|e| e.to_ascii_lowercase())
                            .is_some_and(|ext| {
                                matches!(
                                    ext.as_str(),
                                    "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "pdf" | "txt"
                                        | "mp4" | "webm" | "mp3" | "wav" | "ogg"
                                )
                            });
                        if safe_open {
                            open_or_toast(view, full.as_os_str())?;
                        } else {
                            // Never execute untrusted executables/scripts/shortcuts directly;
                            // reveal them in Explorer instead.
                            let _ = std::process::Command::new("explorer.exe")
                                .arg(format!("/select,{}", full.display()))
                                .spawn();
                        }
                    }
                }
                return Ok(());
            }
            _ => {}
        }
        self.session_active.store(self.active(), Ordering::Relaxed);
        self.update(view)
    }

    /// What the Discord status should say right now.
    fn presence_status(&self) -> PresenceStatus {
        if self.guest.phase == Phase::Live {
            return PresenceStatus::Playing;
        }
        if matches!(self.host.phase, Phase::Invite | Phase::Live) && !self.host.code.is_empty() {
            let playing = self.host.players.iter().filter(|p| p.state == PlayerState::Playing).count();
            // The game sees four controllers; spectators can make it more.
            let players = playing + 1;
            return PresenceStatus::Lobby { players, max: players.max(4) };
        }
        if !self.window_visible {
            return PresenceStatus::Off;
        }
        PresenceStatus::Idle
    }

    fn poll(&mut self, view: &WebView, tray: &mut Option<TrayHandle>) {
        // Detect Windows Sleep / Modern Standby / Hibernation BEFORE draining mesh events
        // or sending VoicePresence heartbeats so a waking PC never ghosts into voice channels
        // with a hours-old `voice_joined_at` timestamp.
        let mut woke_changed = false;
        let (total_ms, awake_ms) = crate::platform::system_sleep_clocks_ms();
        let slept_ms = total_ms
            .saturating_sub(self.last_sleep_clocks.0)
            .saturating_sub(awake_ms.saturating_sub(self.last_sleep_clocks.1));
        self.last_sleep_clocks = (total_ms, awake_ms);
        let tray_frozen = !self.window_visible
            && self.active_call.is_some()
            && self
                .last_call_poll
                .is_some_and(|at| at.elapsed() >= Duration::from_secs(120));
        if self.active_call.is_some() {
            self.last_call_poll = Some(Instant::now());
        } else {
            self.last_call_poll = None;
        }
        if slept_ms >= 15_000 || tray_frozen {
            if self.active_call.is_some() {
                self.stop_active_call();
                woke_changed = true;
            }
            if !self.voice_presence.is_empty()
                || !self.remote_active_calls.is_empty()
                || self.incoming_call.is_some()
                || !self.typing_map.is_empty()
            {
                self.voice_presence.clear();
                self.remote_active_calls.clear();
                self.incoming_call = None;
                self.typing_map.clear();
                woke_changed = true;
            }
        }

        self.session_active.store(self.active(), Ordering::Relaxed);
        self.drain_outbox();
        if let (Some(presence), Some(true)) = (&self.presence, self.discord) {
            let status = self.presence_status();
            if self.shown_presence.as_ref() != Some(&status) {
                presence.set(status.clone());
                self.shown_presence = Some(status);
            }
        }
        if let Some(tray) = tray.as_mut() {
            tray.set_tooltip(&self.tray_tooltip());
            tray.sync_voice(self.voice_controls, self.active_call.as_ref());
        }
        let waiting = self.host.waiting();
        let (host_struct, host_latency, host_done) = self.host.poll(true);
        // Someone new knocked: get the host's attention.
        if self.host.waiting() > waiting {
            self.attention = !self.dnd;
            if self.sounds && !self.dnd {
                crate::audio::play_chime();
            }
        }
        let (guest_struct, guest_latency, _) = self.guest.poll(false);
        let (setup_struct, _, setup_done) = self.setup.poll(false);
        let mut structural = host_struct || guest_struct || setup_struct || woke_changed;
        let mut latency_changed = host_latency || guest_latency;
        let mut friends_dirty = woke_changed;

        if let Some(updater) = &self.updater {
            for status in updater.statuses.try_iter() {
                if let update::Status::Failed(reason) = &status {
                    append_log(&self.data, "update.log", &format!("Update failed: {reason}"));
                }
                self.update = status;
                structural = true;
            }
            // Found at launch and the user hasn't started interacting (or app is hidden in tray):
            // switch to the new version straight away.
            if matches!(self.update, update::Status::Ready(_))
                && self.launched.elapsed() < AUTO_RESTART
                && self.session_idle()
                && (!self.interacted || !self.window_visible)
                && updater.relaunch(!self.window_visible).is_ok()
            {
                self.quit = true;
            }
        }
        if setup_done {
            if std::mem::take(&mut self.setup_cancelled) {
                self.host_for.clear();
                self.setup.set(Phase::Idle, "");
                self.host.set(Phase::Idle, "");
            } else if self.setup.error {
                self.host_for.clear();
                self.host.fail(self.setup.message.clone());
            } else {
                self.start_host();
            }
            structural = true;
        }

        // Friend invite: hand the session code to the friend once it exists.
        let mut invites_to_send = Vec::new();
        let lobby_ready = matches!(self.host.phase, Phase::Invite | Phase::Live) && !self.host.code.is_empty();
        let present: std::collections::HashSet<String> =
            self.host.players.iter().map(|p| p.name.clone()).collect();
        // A guest who joined and then left may be invited again.
        let host_for_before = self.host_for.len();
        self.host_for.retain(|target| {
            let nick = target.name.split('#').next().unwrap_or_default();
            !target.joined || present.contains(nick)
        });
        if self.host_for.len() != host_for_before {
            structural = true;
        }
        for target in &mut self.host_for {
            if target.sent_at.is_none() && lobby_ready {
                let at = friends::now();
                target.sent_at = Some(at);
                invites_to_send.push((target.key, at));
            }
            let nick = target.name.split('#').next().unwrap_or_default();
            target.joined |= present.contains(nick);
        }
        for (key, at) in invites_to_send {
            let message = Message::Invite { name: self.identity.name.clone(), code: self.host.code.clone(), at };
            self.send(key, &message, move |result| Job::InviteSent { key, at, result });
            structural = true;
        }
        // Broadcast co-op lobby invite code to everyone sitting in the active voice channel/call.
        if lobby_ready
            && let Some(call) = self.active_call.as_mut()
            && call.hosting_lobby
            && call.announced_lobby_code.as_deref() != Some(self.host.code.as_str())
        {
            let code = self.host.code.clone();
            call.announced_lobby_code = Some(code.clone());
            if let Some(mesh) = &self.mesh {
                let pkt = MeshPacket::LobbyAnnounce {
                    call_id: call.call_id.clone(),
                    chat_id: call.chat_id.clone(),
                    code: Some(code),
                    host_name: self.identity.name.clone(),
                };
                for peer in call.peers.keys() {
                    mesh.send_packet(*peer, pkt.clone());
                }
            }
            structural = true;
        }
        if host_done {
            if let Some(call) = self.active_call.as_mut()
                && call.hosting_lobby
            {
                call.hosting_lobby = false;
                call.announced_lobby_code = None;
                if let Some(mesh) = &self.mesh {
                    let pkt = MeshPacket::LobbyAnnounce {
                        call_id: call.call_id.clone(),
                        chat_id: call.chat_id.clone(),
                        code: None,
                        host_name: self.identity.name.clone(),
                    };
                    for peer in call.peers.keys() {
                        mesh.send_packet(*peer, pkt.clone());
                    }
                }
            }
            let mut cleared_outbox = false;
            for target in std::mem::take(&mut self.host_for) {
                self.outbox.delivered(&target.key);
                cleared_outbox = true;
                if let (Some(at), false) = (target.sent_at, target.joined) {
                    self.tell(&target.key, &Message::InviteCancel { at });
                }
            }
            if cleared_outbox {
                let _ = self.outbox.save(&self.data);
            }
            structural = true;
        }
        let count = self.invitations.len();
        let now = Instant::now();
        self.invitations.retain(|invite| invite.expires_at > now);
        structural |= self.invitations.len() != count;

        let incoming: Vec<Incoming> = self.inbox.as_ref().map(|i| i.messages.try_iter().collect()).unwrap_or_default();
        let mut mail_changed = false;
        for Incoming { time, text, stale } in incoming {
            if let Some((from, message)) = self.identity.open(&text)
                && self.mail_history.remember(time, &text)
            {
                let _ = self.handle_mail(view, from, message, time, stale);
                mail_changed = true;
                friends_dirty = true;
            }
        }
        structural |= mail_changed;
        if mail_changed && self.mail_history.save(&self.data).is_err() {
            let _ = toast(view, "Не удалось сохранить историю сообщений.");
        }

        for job in self.jobs.1.try_iter().collect::<Vec<_>>() {
            match job {
                Job::Network(mapping) => self.network = Some(mapping.label()),
                Job::Announced { name, result } => {
                    if name == self.identity.name && self.next_announce.is_none() {
                        let delay = match &result {
                            Ok(()) => DIRECTORY_REFRESH,
                            // Rate limited: retrying every 30 s only wastes the
                            // request budget. Wait for the daily quota to reset.
                            Err(error) if friends::is_rate_limited(error) => RATE_LIMIT_BACKOFF,
                            Err(_) => DIRECTORY_RETRY,
                        };
                        self.next_announce = Some(Instant::now() + delay);
                    }
                    continue;
                }
                Job::Lookup { name, input, result } => {
                    self.looking_up = false;
                    match result {
                        Ok(key) => {
                            let _ = self.befriend(view, key, &name, input);
                            friends_dirty = true;
                        }
                        Err(error) => {
                            let _ = toast(view, &error.to_string());
                        }
                    }
                }
                Job::NickPublished { name, result } => {
                    if self.pending_nickname.as_ref() != Some(&name) {
                        continue;
                    }
                    let requested = std::mem::take(&mut self.saving_nick);
                    if let Err(error) = result {
                        append_log(&self.data, "friends.log", &format!("Nickname publication: {error:#}"));
                        if requested {
                            let _ = toast(view, &error.to_string());
                        }
                        self.nick_retry_count = self.nick_retry_count.saturating_add(1);
                        let delay = if requested {
                            Duration::from_secs(10)
                        } else if friends::is_rate_limited(&error) {
                            RATE_LIMIT_BACKOFF
                        } else {
                            match self.nick_retry_count {
                                1 => DIRECTORY_RETRY,
                                2 => Duration::from_secs(120),
                                _ => Duration::from_secs(600),
                            }
                        };
                        self.retry_nickname_at = Some(Instant::now() + delay);
                    } else {
                        self.pending_nickname = None;
                        self.retry_nickname_at = None;
                        self.nick_retry_count = 0;
                        let first = !self.identity.chosen;
                        let renamed = name != self.identity.name;
                        match self.identity.rename(&name) {
                            Ok(()) => {
                                friends_dirty = true;
                                self.next_announce = Some(Instant::now() + DIRECTORY_REFRESH);
                                if requested {
                                    let _ = toast(view, "Ник сохранён.");
                                }
                                if first {
                                    self.listen();
                                } else if renamed {
                                    let recipients: Vec<([u8; 32], String)> = self
                                        .book
                                        .entries
                                        .iter()
                                        .filter(|f| f.status == Status::Friend)
                                        .filter_map(|f| {
                                            let key = f.public()?;
                                            let env = self.identity.seal(&key, &Message::Rename { name: name.clone() }).ok()?;
                                            Some((key, env))
                                        })
                                        .collect();
                                    if !recipients.is_empty() {
                                        thread::spawn(move || {
                                            for (key, envelope) in recipients {
                                                let _ = friends::deliver(&envelope, &key);
                                            }
                                        });
                                    }
                                }
                            }
                            Err(error) => { let _ = toast(view, &error.to_string()); }
                        }
                    }
                }
                Job::FriendRequest { key, new, input, result } => {
                    self.sending_requests.remove(&key);
                    friends_dirty = true;
                    if result.is_ok() {
                        self.outbox.delivered(&key);
                        let _ = self.outbox.save(&self.data);
                        let _ = clear_friend_input(view, &input);
                    }
                    if self.book.find(&key).is_some_and(|entry| entry.status == Status::Outgoing) {
                        match result {
                            Ok(()) => { let _ = toast(view, "Запрос отправлен."); }
                            Err(error) => {
                                if new {
                                    self.book.remove(&key);
                                    self.outbox.delivered(&key);
                                    let _ = self.outbox.save(&self.data);
                                }
                                let _ = toast(view, &error.to_string());
                            }
                        }
                    }
                }
                Job::FriendAccepted { key, input, result } => {
                    self.sending_requests.remove(&key);
                    friends_dirty = true;
                    if result.is_ok() {
                        self.outbox.delivered(&key);
                        let _ = self.outbox.save(&self.data);
                    }
                    if let (Ok(()), Some(input)) = (&result, input) {
                        let _ = clear_friend_input(view, &input);
                    }
                    // The friendship was already accepted locally. Only report a
                    // delivery problem: the peer will learn about it when their
                    // own request is answered or on the next retry.
                    if let Err(error) = result {
                        append_log(&self.data, "friends.log", &format!("Friend accept delivery: {error:#}"));
                    }
                }
                Job::OutboxDelivered { key, delivered } => {
                    if delivered {
                        self.outbox.delivered(&key);
                        let _ = self.outbox.save(&self.data);
                    } else if let Some(index) = self
                        .outbox
                        .entries
                        .iter()
                        .position(|entry| friends::parse_public(&entry.key) == Some(key))
                    {
                        self.outbox.retry_later(index, friends::now());
                        let _ = self.outbox.save(&self.data);
                    }
                    self.outbox_next = Instant::now() + Duration::from_secs(15);
                    continue;
                }
                Job::InviteSent { key, at, result } => {
                    if result.is_ok() {
                        self.outbox.delivered(&key);
                        let _ = self.outbox.save(&self.data);
                    }
                    if let Some(index) = self.host_for.iter().position(|t| t.key == key && t.sent_at == Some(at)) {
                        let name = self.host_for[index].name.clone();
                        match result {
                            Ok(()) => { let _ = toast(view, &format!("Приглашение для {name} отправлено.")); }
                            Err(error) => {
                                self.host_for.remove(index);
                                let _ = toast(view, &format!("{error} Отправьте {name} код сессии."));
                            }
                        }
                    } else if result.is_ok() {
                        // It may have arrived after the user closed the session.
                        self.tell(&key, &Message::InviteCancel { at });
                    }
                }
                Job::ShareSources { seq, mut sources, thumbs } => {
                    if seq != self.thumb_gen {
                        continue;
                    }
                    let ver = seq.to_string();
                    for s in &mut sources {
                        if thumbs.contains_key(&s.id) {
                            s.thumb = Some(ver.clone());
                        }
                    }
                    if let Ok(mut cache) = self.thumb_cache.lock() {
                        *cache = thumbs;
                    }
                    self.share_sources = sources;
                }
                Job::ServerCloudFetched { server_id, events } => {
                    if self.apply_server_cloud_events(view, &server_id, events, true) {
                        friends_dirty = true;
                    }
                }
                Job::CloudInboxFetched { events } => {
                    let mut changed = false;
                    for Incoming { time, text, stale } in events {
                        if let Some((from, message)) = self.identity.open(&text)
                            && self.mail_history.remember(time, &text)
                        {
                            let _ = self.handle_mail(view, from, message, time, stale);
                            changed = true;
                        }
                    }
                    if changed {
                        let _ = self.mail_history.save(&self.data);
                        friends_dirty = true;
                    }
                }
            }
            structural = true;
        }

        if let Some(mesh) = self.mesh.clone() {
            let mesh_events = mesh.drain_events();
            for ev in mesh_events {
                match ev {
                    MeshEvent::PeerConnected(peer) => {
                        friends_dirty = true;
                        structural = true;
                        // Gossip sync for DM and any shared groups (last hour so recent
                        // edits and reactions sync cleanly on P2P reconnect).
                        let dm = dm_chat_id(&peer);
                        let after = self.chat.latest_ts(&dm).saturating_sub(3600);
                        mesh.send_packet(peer, MeshPacket::SyncReq { chat_id: dm, after_ts: after });
                        // Share our custom avatar (or clear it on the peer if deleted) on P2P connect.
                        let my_id = friends::short_id(&self.identity.public);
                        let avatar_b64 = fs::read(self.data.join("avatars").join(format!("{my_id}.img")))
                            .map(|bytes| base64::engine::general_purpose::STANDARD.encode(bytes))
                            .unwrap_or_default();
                        mesh.send_packet(peer, MeshPacket::Avatar { data_b64: avatar_b64 });
                        for g in self.chat.groups() {
                            if g.member_keys().contains(&peer) {
                                let cid = g.chat_id();
                                let after = self.chat.latest_ts(&cid).saturating_sub(3600);
                                mesh.send_packet(peer, MeshPacket::SyncReq { chat_id: cid, after_ts: after });
                            }
                        }
                        for s in self.chat.servers() {
                            if s.member_keys().contains(&peer) {
                                mesh.send_packet(
                                    peer,
                                    MeshPacket::ServerSync {
                                        server_id: s.id.clone(),
                                        name: s.name.clone(),
                                        owner: s.owner.clone(),
                                        key: s.key_b64(),
                                        rev: s.rev,
                                        icon_b64: s.icon_b64.clone(),
                                        channels: s.channels.clone(),
                                        members: s.members.clone(),
                                    },
                                );
                                for ch in &s.channels {
                                    if ch.kind == "text" {
                                        let cid = server_channel_chat_id(&s.id, &ch.id);
                                        let after = self.chat.latest_ts(&cid).saturating_sub(3600);
                                        mesh.send_packet(peer, MeshPacket::SyncReq { chat_id: cid, after_ts: after });
                                    }
                                }
                                self.send_voice_presence_to(&s.id, peer);
                                mesh.send_packet(
                                    peer,
                                    MeshPacket::VoiceSyncReq {
                                        server_id: s.id.clone(),
                                    },
                                );
                            }
                        }
                        let call_info = self
                            .active_call
                            .as_ref()
                            .map(|c| (c.call_id.clone(), c.chat_id.clone()));
                        if let Some((call_id, chat_id)) = call_info
                            && self.chat_recipients(&chat_id).contains(&peer)
                        {
                            let join_seq = self.next_call_seq();
                            mesh.send_packet(
                                peer,
                                MeshPacket::CallJoin {
                                    call_id,
                                    chat_id,
                                    seq: join_seq,
                                },
                            );
                        }
                    }
                    MeshEvent::PeerDisconnected(peer) => {
                        friends_dirty = true;
                        structural = true;
                        self.p2p_avatar_peers.remove(&peer);
                        let has_relay = mesh.has_relay_path(&peer);
                        if !has_relay {
                            let dm = dm_chat_id(&peer);
                            self.remote_active_calls.remove(&dm);
                            if self.incoming_call.as_ref().is_some_and(|ic| ic.chat_id == dm) {
                                self.incoming_call = None;
                            }
                        }
                        let mut reknock_call: Option<(String, String)> = None;
                        let mut send_rejoin: Option<(String, String)> = None;
                        if let Some(call) = self.active_call.as_mut() {
                            if has_relay && call.peers.contains_key(&peer) {
                                // Direct QUIC hiccupped while a relay path is available: keep peer in
                                // the call seamlessly, re-handshake over relay, and try upgrading back to P2P!
                                send_rejoin = Some((call.call_id.clone(), call.chat_id.clone()));
                                reknock_call = Some((call.call_id.clone(), call.chat_id.clone()));
                            } else if let Some(st) = call.peers.get_mut(&peer) {
                                // Do not immediately evict on a transient 1-second link drop (prevents
                                // phantom leave+join chatter). If the peer truly vanished without sending
                                // CallLeave, accelerate their liveness deadline so they expire in ~8 s.
                                let accelerated = Instant::now() - Duration::from_secs(10);
                                if st.last_seen > accelerated {
                                    st.last_seen = accelerated;
                                }
                                reknock_call = Some((call.call_id.clone(), call.chat_id.clone()));
                            }
                            if call.streams.remove(&peer).is_some()
                                && let Some(bridge) = &self.screen_bridge
                            {
                                bridge.remove_stream(stream_id_for(&peer));
                            }
                        }
                        if let Some((cid, chat_id)) = send_rejoin {
                            let rejoin_seq = self.next_call_seq();
                            mesh.send_packet(
                                peer,
                                MeshPacket::CallJoin {
                                    call_id: cid,
                                    chat_id,
                                    seq: rejoin_seq,
                                },
                            );
                        }
                        if let Some((cid, chat_id)) = reknock_call {
                            self.knock_peer_urgent(peer, Some(cid), Some(chat_id), false);
                        }
                    }
                    MeshEvent::CloudStatus(connected) => {
                        self.cloud_connected = connected;
                        structural = true;
                        if connected {
                            // Full live resync whenever Cloud WSS connects or reconnects:
                            // 1. Pull missed inbox mail + server structure/chat from D1.
                            self.fetch_cloud_inbox();
                            for srv in self.chat.servers() {
                                self.fetch_server_cloud(&srv, true);
                            }
                            // 2. Ask every online server member for ground-truth voice state.
                            self.request_all_voice_sync(true);
                            // 3. Re-announce our active voice presence & call state immediately.
                            if let Some(call_snap) = self.active_call.as_ref().map(|c| {
                                (
                                    c.call_id.clone(),
                                    c.chat_id.clone(),
                                    c.peers.keys().copied().collect::<Vec<_>>(),
                                    c.sharer.as_ref().map(|s| (s.width, s.height, s.fps)),
                                )
                            }) {
                                self.broadcast_voice_presence();
                                let (call_id, chat_id, peers_now, share_meta) = call_snap;
                                let join_seq = self.next_call_seq();
                                let st_seq = self.next_call_seq();
                                let mut targets: HashSet<[u8; 32]> = peers_now.into_iter().collect();
                                for p in self.chat_recipients(&chat_id) {
                                    if chat_id.starts_with("srv:") {
                                        if let Some((sid, ch_id)) = parse_server_chat_id(&chat_id)
                                            && self
                                                .voice_presence
                                                .get(&(sid.to_owned(), p))
                                                .is_some_and(|v| v.channel_id == ch_id)
                                        {
                                            targets.insert(p);
                                        }
                                    } else {
                                        targets.insert(p);
                                    }
                                }
                                for p in targets {
                                    mesh.send_packet(
                                        p,
                                        MeshPacket::CallJoin {
                                            call_id: call_id.clone(),
                                            chat_id: chat_id.clone(),
                                            seq: join_seq,
                                        },
                                    );
                                    mesh.send_packet(
                                        p,
                                        MeshPacket::CallState {
                                            call_id: call_id.clone(),
                                            muted: self.voice_controls.muted,
                                            deafened: self.voice_controls.deafened,
                                            sharing: share_meta.is_some(),
                                            seq: st_seq,
                                        },
                                    );
                                    if let Some((w, h, fps)) = share_meta {
                                        mesh.send_packet(
                                            p,
                                            MeshPacket::ScreenStart {
                                                call_id: call_id.clone(),
                                                width: w,
                                                height: h,
                                                fps,
                                            },
                                        );
                                    }
                                }
                            }
                        }
                    }
                    MeshEvent::CloudEvent { topic, time, message } => {
                        if topic == friends::inbox_topic(&self.identity.public) {
                            if let Some((from, msg)) = self.identity.open(&message)
                                && self.mail_history.remember(time, &message)
                            {
                                let _ = self.handle_mail(view, from, msg, time, false);
                                let _ = self.mail_history.save(&self.data);
                                friends_dirty = true;
                                structural = true;
                            }
                        } else {
                            let matched_srv = self
                                .chat
                                .servers()
                                .into_iter()
                                .find(|s| friends::server_cloud_topic(&s.key) == topic);
                            if let Some(srv) = matched_srv
                                && let Some(ev) = friends::open_server_event(&srv.key, &message)
                                && self.apply_server_cloud_events(view, &srv.id, vec![(time, ev)], false)
                            {
                                friends_dirty = true;
                                structural = true;
                            }
                        }
                    }
                    MeshEvent::Packet { from, packet } => {
                        let allowed_peer = self
                            .book
                            .find(&from)
                            .is_some_and(|f| f.status == Status::Friend)
                            || self.chat.groups().iter().any(|g| g.member_keys().contains(&from))
                            || self.is_server_peer(&from);
                        if !allowed_peer {
                            continue;
                        }
                        match packet {
                            MeshPacket::Chat { id, chat_id, body, ts, reply_to } => {
                                let Some(cid) = self.incoming_chat_id(&chat_id, &from) else {
                                    continue;
                                };
                                let msg = ChatMessage {
                                    id,
                                    chat_id: cid.clone(),
                                    sender: friends::short_id(&from),
                                    sender_name: self.peer_name(&from),
                                    ts,
                                    kind: "text".into(),
                                    body,
                                    meta: None,
                                    reply_to,
                                    ..Default::default()
                                };
                                if self.chat.insert_message(&msg).unwrap_or(false) {
                                    self.message_arrived(&cid, ts);
                                    friends_dirty = true;
                                    structural = true;
                                }
                            }
                            MeshPacket::ChatEdit { id, chat_id, body } => {
                                if let Some(cid) = self.incoming_chat_id(&chat_id, &from)
                                    && !body.trim().is_empty()
                                    && body.chars().count() <= 4000
                                    && self
                                        .chat
                                        .edit_message(&cid, &id, &friends::short_id(&from), body.trim())
                                        .unwrap_or(false)
                                {
                                    friends_dirty = true;
                                    structural = true;
                                }
                            }
                            MeshPacket::ChatDelete { id, chat_id } => {
                                if let Some(cid) = self.incoming_chat_id(&chat_id, &from)
                                    && self
                                        .chat
                                        .delete_message(&cid, &id, &friends::short_id(&from))
                                        .unwrap_or(false)
                                {
                                    friends_dirty = true;
                                    structural = true;
                                }
                            }
                            MeshPacket::ChatReact { id, chat_id, emoji, on } => {
                                if let Some(cid) = self.incoming_chat_id(&chat_id, &from)
                                    && !emoji.is_empty()
                                    && emoji.chars().count() <= 8
                                    && self
                                        .chat
                                        .set_reaction(&cid, &id, &friends::short_id(&from), &emoji, on)
                                        .unwrap_or(false)
                                {
                                    friends_dirty = true;
                                    structural = true;
                                }
                            }
                            MeshPacket::Avatar { data_b64 } => {
                                self.p2p_avatar_peers.insert(from);
                                let sid = friends::short_id(&from);
                                if data_b64.is_empty() {
                                    let _ = fs::remove_file(self.data.join("avatars").join(format!("{sid}.img")));
                                    if self.avatars.remove(&sid).is_some() {
                                        friends_dirty = true;
                                        structural = true;
                                    }
                                } else {
                                    use base64::engine::general_purpose::STANDARD;
                                    if let Ok(bytes) = STANDARD.decode(data_b64.as_bytes())
                                        && bytes.len() <= 96 * 1024
                                        && let Some(ver) = save_avatar_bytes(&self.data, &sid, &bytes)
                                    {
                                        self.avatars.insert(sid, ver);
                                        friends_dirty = true;
                                        structural = true;
                                    }
                                }
                            }
                            MeshPacket::File { id, chat_id, name, ts, data_b64, .. } => {
                                let Some(cid) = self.incoming_chat_id(&chat_id, &from) else {
                                    continue;
                                };
                                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&data_b64)
                                    && !bytes.is_empty()
                                    && bytes.len() <= 16 * 1024 * 1024
                                {
                                    let safe_ext = Path::new(&name)
                                        .extension()
                                        .and_then(|e| e.to_str())
                                        .filter(|e| e.len() <= 8 && e.chars().all(|c| c.is_ascii_alphanumeric()))
                                        .unwrap_or("bin");
                                    // Always generate a local UUID filename to prevent path traversal via peer `id`.
                                    let stored = format!("{}.{safe_ext}", Uuid::new_v4().simple());
                                    let dest = self.chat.attachments_dir().join(&stored);
                                    if fs::write(&dest, &bytes).is_ok() {
                                        mark_downloaded_file(&dest);
                                        let msg = ChatMessage {
                                            id,
                                            chat_id: cid.clone(),
                                            sender: friends::short_id(&from),
                                            sender_name: self.peer_name(&from),
                                            ts,
                                            kind: if images::content_type(&stored).is_some() { "image" } else { "file" }.into(),
                                            body: name,
                                            meta: Some(stored),
                                            ..Default::default()
                                        };
                                        if self.chat.insert_message(&msg).unwrap_or(false) {
                                            self.message_arrived(&cid, ts);
                                            friends_dirty = true;
                                            structural = true;
                                        } else {
                                            let _ = fs::remove_file(&dest);
                                        }
                                    }
                                }
                            }
                            MeshPacket::SyncReq { chat_id, after_ts } => {
                                let Some(cid) = self.incoming_chat_id(&chat_id, &from) else {
                                    continue;
                                };
                                let raw_msgs: Vec<ChatMessage> = self
                                    .chat
                                    .messages_since(&cid, after_ts, 80)
                                    .into_iter()
                                    .filter(|m| m.kind == "text")
                                    .collect();
                                let ids: Vec<&str> = raw_msgs.iter().map(|m| m.id.as_str()).collect();
                                let mut raw_reacts = self.chat.raw_reactions_for_messages(&ids);
                                let list: Vec<SyncMessage> = raw_msgs
                                    .into_iter()
                                    .map(|m| {
                                        let reactions = raw_reacts.remove(&m.id).unwrap_or_default();
                                        SyncMessage {
                                            id: m.id,
                                            sender: m.sender,
                                            sender_name: m.sender_name,
                                            ts: m.ts,
                                            kind: m.kind,
                                            body: m.body,
                                            meta: m.meta,
                                            reply_to: m.reply_to,
                                            edited: m.edited,
                                            reactions,
                                        }
                                    })
                                    .collect();
                                if !list.is_empty() {
                                    mesh.send_packet(
                                        from,
                                        MeshPacket::SyncBatch {
                                            chat_id: cid,
                                            messages: list,
                                        },
                                    );
                                }
                            }
                            MeshPacket::SyncBatch { chat_id, messages } => {
                                let Some(cid) = self.incoming_chat_id(&chat_id, &from) else {
                                    continue;
                                };
                                let allowed_senders: HashSet<String> = if let Some(gid) = cid.strip_prefix("grp:") {
                                    self.chat
                                        .group(gid)
                                        .map(|g| {
                                            g.member_keys()
                                                .iter()
                                                .map(friends::short_id)
                                                .collect()
                                        })
                                        .unwrap_or_default()
                                } else if let Some((sid, _)) = parse_server_chat_id(&cid) {
                                    self.chat
                                        .server(sid)
                                        .map(|s| {
                                            s.member_keys()
                                                .iter()
                                                .map(friends::short_id)
                                                .collect()
                                        })
                                        .unwrap_or_default()
                                } else {
                                    [friends::short_id(&from), friends::short_id(&self.identity.public)]
                                        .into_iter()
                                        .collect()
                                };
                                let max_ts = friends::now().saturating_add(300);
                                let mut added = false;
                                for m in messages.into_iter().take(100) {
                                    if m.kind != "text"
                                        || m.id.is_empty()
                                        || m.id.len() > 64
                                        || m.body.trim().is_empty()
                                        || m.body.chars().count() > 4000
                                        || !allowed_senders.contains(&m.sender)
                                    {
                                        continue;
                                    }
                                    let msg_id = m.id.clone();
                                    let msg = ChatMessage {
                                        id: m.id,
                                        chat_id: cid.clone(),
                                        sender: m.sender,
                                        sender_name: m.sender_name.chars().take(64).collect(),
                                        ts: m.ts.min(max_ts),
                                        kind: "text".into(),
                                        body: m.body,
                                        meta: None,
                                        reply_to: m.reply_to.filter(|r| !r.is_empty() && r.len() <= 64),
                                        edited: m.edited,
                                        reactions: Vec::new(),
                                    };
                                    added |= self.chat.upsert_synced_message(&msg).unwrap_or(false);
                                    for (r_sender, emoji) in m.reactions.into_iter().take(64) {
                                        if allowed_senders.contains(&r_sender)
                                            && !emoji.is_empty()
                                            && emoji.chars().count() <= 8
                                        {
                                            added |= self
                                                .chat
                                                .set_reaction(&cid, &msg_id, &r_sender, &emoji, true)
                                                .unwrap_or(false);
                                        }
                                    }
                                }
                                if added {
                                    if self.active_chat.as_deref() == Some(cid.as_str()) && self.ui_visible() {
                                        let latest = self.chat.latest_ts(&cid);
                                        self.chat.mark_read(&cid, latest);
                                    }
                                    friends_dirty = true;
                                    structural = true;
                                }
                            }
                            MeshPacket::CallJoin { call_id, chat_id, seq } => {
                                if !self.call_seq.accept_join(from, seq) {
                                    continue;
                                }
                                self.recent_call_leaves.remove(&(call_id.clone(), from));
                                let valid_upgrade = chat_id.starts_with("grp:")
                                    && self.group_member(&chat_id, &from);
                                let upgrade_title = valid_upgrade.then(|| self.chat_title(&chat_id));
                                let ack_info = if let Some(call) = self.active_call.as_mut()
                                    && call.call_id == call_id
                                {
                                    // Follow DM -> Group call upgrades initiated by the other peer.
                                    if valid_upgrade && call.chat_id != chat_id {
                                        call.chat_id = chat_id.clone();
                                        if let Some(t) = upgrade_title {
                                            call.title = t;
                                        }
                                        self.active_chat = Some(chat_id.clone());
                                    }
                                    let is_new = !call.peers.contains_key(&from);
                                    let already_sharing = call.streams.contains_key(&from);
                                    call.ringing_peers.remove(&from);
                                    call.declined_peers.remove(&from);
                                    let now_call = Instant::now();
                                    let should_ack = if is_new {
                                        call.peers.insert(
                                            from,
                                            PeerCallState {
                                                muted: false,
                                                deafened: false,
                                                sharing: already_sharing,
                                                last_join_ack: now_call,
                                                last_seen: now_call,
                                            },
                                        );
                                        true
                                    } else if let Some(st) = call.peers.get_mut(&from) {
                                        st.last_seen = now_call;
                                        if st.last_join_ack.elapsed() >= Duration::from_secs(2) {
                                            st.last_join_ack = now_call;
                                            true
                                        } else {
                                            false
                                        }
                                    } else {
                                        false
                                    };
                                    let sid = friends::short_id(&from);
                                    if let Some(&v) = self.peer_audio_prefs.voice_volumes.get(&sid) {
                                        call.voice.set_peer_volume(from, v);
                                    }
                                    if self.peer_audio_prefs.voice_mutes.contains(&sid) {
                                        call.voice.set_peer_muted(from, true);
                                    }
                                    if let Some(&sv) = self.peer_audio_prefs.screen_volumes.get(&sid) {
                                        call.voice.set_peer_screen_volume(from, sv);
                                    }
                                    let list: Vec<[u8; 32]> = call.peers.keys().copied().collect();
                                    call.voice.set_peers(list.clone());
                                    if let Some(s) = &call.sharer {
                                        s.set_viewers(list);
                                        if should_ack {
                                            mesh.send_packet(
                                                from,
                                                MeshPacket::ScreenStart {
                                                    call_id: call.call_id.clone(),
                                                    width: s.width,
                                                    height: s.height,
                                                    fps: s.fps,
                                                },
                                            );
                                        }
                                    }
                                    let joined_srv_vc = parse_server_chat_id(&call.chat_id)
                                        .map(|(s, c)| (s.to_owned(), c.to_owned()));
                                    Some((
                                        should_ack,
                                        call.call_id.clone(),
                                        call.chat_id.clone(),
                                        call.sharer.is_some(),
                                        call.hosting_lobby,
                                        already_sharing,
                                        joined_srv_vc,
                                    ))
                                } else {
                                    None
                                };
                                if let Some((
                                    should_ack,
                                    act_call_id,
                                    act_chat_id,
                                    my_sharing,
                                    hosting_lobby,
                                    already_sharing,
                                    joined_srv_vc,
                                )) = ack_info
                                {
                                    if should_ack {
                                        let ack_seq = self.next_call_seq();
                                        mesh.send_packet(
                                            from,
                                            MeshPacket::CallJoin {
                                                call_id: act_call_id.clone(),
                                                chat_id: act_chat_id.clone(),
                                                seq: ack_seq,
                                            },
                                        );
                                        if self.voice_controls.muted || self.voice_controls.deafened || my_sharing {
                                            let st_seq = self.next_call_seq();
                                            mesh.send_packet(
                                                from,
                                                MeshPacket::CallState {
                                                    call_id: act_call_id.clone(),
                                                    muted: self.voice_controls.muted,
                                                    deafened: self.voice_controls.deafened,
                                                    sharing: my_sharing,
                                                    seq: st_seq,
                                                },
                                            );
                                        }
                                        if hosting_lobby && !self.host.code.is_empty() {
                                            mesh.send_packet(
                                                from,
                                                MeshPacket::LobbyAnnounce {
                                                    call_id: act_call_id,
                                                    chat_id: act_chat_id,
                                                    code: Some(self.host.code.clone()),
                                                    host_name: self.identity.name.clone(),
                                                },
                                            );
                                        }
                                    }
                                    if let Some((sid, ch_id)) = joined_srv_vc {
                                        let prev = self
                                            .voice_presence
                                            .get(&(sid.clone(), from))
                                            .filter(|v| v.channel_id == ch_id);
                                        let peer_st = self
                                            .active_call
                                            .as_ref()
                                            .and_then(|c| c.peers.get(&from));
                                        let joined_at = prev.map_or_else(friends::now, |v| v.joined_at);
                                        let muted = peer_st
                                            .map(|s| s.muted)
                                            .or_else(|| prev.map(|v| v.muted))
                                            .unwrap_or(false);
                                        let deafened = peer_st
                                            .map(|s| s.deafened)
                                            .or_else(|| prev.map(|v| v.deafened))
                                            .unwrap_or(false);
                                        self.voice_presence.insert(
                                            (sid, from),
                                            VoicePresenceEntry {
                                                channel_id: ch_id,
                                                muted,
                                                deafened,
                                                sharing: already_sharing,
                                                joined_at,
                                                expires_at: Instant::now() + Duration::from_secs(15),
                                            },
                                        );
                                        friends_dirty = true;
                                    }
                                    if !mesh.is_direct(&from) {
                                        self.knock_peer_urgent(from, None, None, false);
                                    }
                                    structural = true;
                                } else {
                                    let Some(cid) = self.incoming_chat_id(&chat_id, &from) else {
                                        continue;
                                    };
                                    // Server voice channels NEVER ring or show an incoming call banner:
                                    // instead they update live voice presence so anyone on the server
                                    // sees who is sitting in the voice channel and can join in 1 click.
                                    if let Some((sid, ch_id)) = parse_server_chat_id(&cid) {
                                        let joined_at = self
                                            .voice_presence
                                            .get(&(sid.to_owned(), from))
                                            .filter(|v| v.channel_id == ch_id)
                                            .map_or_else(friends::now, |v| v.joined_at);
                                        self.voice_presence.insert(
                                            (sid.to_owned(), from),
                                            VoicePresenceEntry {
                                                channel_id: ch_id.to_owned(),
                                                muted: false,
                                                deafened: false,
                                                sharing: false,
                                                joined_at,
                                                expires_at: Instant::now() + Duration::from_secs(15),
                                            },
                                        );
                                        friends_dirty = true;
                                        structural = true;
                                        continue;
                                    }
                                    self.remote_active_calls
                                        .insert(cid.clone(), Instant::now() + Duration::from_secs(45));
                                    friends_dirty = true;
                                    let declined = self
                                        .declined_calls
                                        .get(&cid)
                                        .is_some_and(|exp| Instant::now() < *exp);
                                    if !declined {
                                        let who = self.peer_name(&from);
                                        let title = self.chat_title(&cid);
                                        let is_fresh = self
                                            .incoming_call
                                            .as_ref()
                                            .is_none_or(|ic| ic.chat_id != cid);
                                        self.incoming_call = Some(IncomingCallView {
                                            chat_id: cid,
                                            from_name: who.clone(),
                                            title: title.clone(),
                                            at: friends::now(),
                                            call_id,
                                            expires_at: Instant::now() + Duration::from_secs(35),
                                        });
                                        if is_fresh {
                                            self.maybe_notify(&who, &format!("Входящий звонок ({title})"), true);
                                            if !self.ui_visible() && self.sounds && !self.dnd {
                                                crate::audio::play_chime();
                                            }
                                        }
                                        if !self.dnd {
                                            self.attention = true;
                                        }
                                        structural = true;
                                    }
                                }
                            }
                            MeshPacket::CallLeave { call_id, seq } => {
                                if !self.call_seq.accept_leave(from, seq) {
                                    continue;
                                }
                                self.recent_call_leaves
                                    .insert((call_id.clone(), from), Instant::now());
                                if let Some(rest) = call_id.strip_prefix("call:")
                                    && let Some((sid, _)) = parse_server_chat_id(rest)
                                    && self.voice_presence.remove(&(sid.to_owned(), from)).is_some()
                                {
                                    friends_dirty = true;
                                    structural = true;
                                }
                                let before_rc = self.remote_active_calls.len();
                                let canonical_matches: Vec<String> = self
                                    .remote_active_calls
                                    .keys()
                                    .filter(|cid| self.canonical_call_id(cid) == call_id)
                                    .cloned()
                                    .collect();
                                for cid in canonical_matches {
                                    self.remote_active_calls.remove(&cid);
                                }
                                if self.remote_active_calls.len() != before_rc {
                                    friends_dirty = true;
                                    structural = true;
                                }
                                if self.incoming_call.as_ref().is_some_and(|ic| {
                                    ic.call_id == call_id
                                        || self.canonical_call_id(&ic.chat_id) == call_id
                                }) {
                                    self.incoming_call = None;
                                    structural = true;
                                }
                                if let Some(call) = self.active_call.as_mut()
                                    && call.call_id == call_id
                                {
                                    call.declined_peers.insert(from);
                                    if call.ringing_peers.remove(&from) {
                                        structural = true;
                                    }
                                    if call.peers.remove(&from).is_some() {
                                        let list: Vec<[u8; 32]> = call.peers.keys().copied().collect();
                                        call.voice.set_peers(list.clone());
                                        if let Some(s) = &call.sharer {
                                            s.set_viewers(list);
                                        }
                                        call.streams.remove(&from);
                                        if call.remote_lobby.as_ref().is_some_and(|(hk, _, _)| *hk == from) {
                                            call.remote_lobby = None;
                                        }
                                        if let Some(bridge) = &self.screen_bridge {
                                            bridge.remove_stream(stream_id_for(&from));
                                        }
                                        structural = true;
                                    }
                                }
                            }
                            MeshPacket::CallState { call_id, muted, deafened, sharing, seq } => {
                                if !self.call_seq.accept_state(from, seq) {
                                    continue;
                                }
                                let recently_left = self.recently_left_call(&call_id, &from);
                                let mut need_join_ack: Option<(String, String)> = None;
                                let mut send_screen_start: Option<(String, u32, u32, u32)> = None;
                                let mut in_this_call = false;
                                if let Some(call) = self.active_call.as_mut()
                                    && call.call_id == call_id
                                {
                                    in_this_call = true;
                                    if let Some(p) = call.peers.get_mut(&from) {
                                        let changed = p.muted != muted || p.deafened != deafened || p.sharing != sharing;
                                        p.muted = muted;
                                        p.deafened = deafened;
                                        p.sharing = sharing;
                                        p.last_seen = Instant::now();
                                        if sharing && !call.streams.contains_key(&from) {
                                            // Peer reports sharing but we missed ScreenStart: nudge CallJoin.
                                            need_join_ack = Some((call.call_id.clone(), call.chat_id.clone()));
                                        }
                                        if changed {
                                            structural = true;
                                        }
                                    } else if !recently_left {
                                        // Self-heal asymmetric call state if CallJoin was lost in transit
                                        // (never resurrect a peer who just sent CallLeave).
                                        let now_cs = Instant::now();
                                        call.ringing_peers.remove(&from);
                                        call.declined_peers.remove(&from);
                                        call.peers.insert(
                                            from,
                                            PeerCallState {
                                                muted,
                                                deafened,
                                                sharing,
                                                last_join_ack: now_cs,
                                                last_seen: now_cs,
                                            },
                                        );
                                        let sid = friends::short_id(&from);
                                        if let Some(&v) = self.peer_audio_prefs.voice_volumes.get(&sid) {
                                            call.voice.set_peer_volume(from, v);
                                        }
                                        if self.peer_audio_prefs.voice_mutes.contains(&sid) {
                                            call.voice.set_peer_muted(from, true);
                                        }
                                        if let Some(&sv) = self.peer_audio_prefs.screen_volumes.get(&sid) {
                                            call.voice.set_peer_screen_volume(from, sv);
                                        }
                                        let list: Vec<[u8; 32]> = call.peers.keys().copied().collect();
                                        call.voice.set_peers(list.clone());
                                        if let Some(s) = &call.sharer {
                                            s.set_viewers(list);
                                            send_screen_start = Some((call.call_id.clone(), s.width, s.height, s.fps));
                                        }
                                        need_join_ack = Some((call.call_id.clone(), call.chat_id.clone()));
                                        structural = true;
                                    }
                                }
                                if let Some((cid, w, h, fps)) = send_screen_start {
                                    mesh.send_packet(
                                        from,
                                        MeshPacket::ScreenStart {
                                            call_id: cid,
                                            width: w,
                                            height: h,
                                            fps,
                                        },
                                    );
                                }
                                if let Some((cid, chat_id)) = need_join_ack {
                                    let ack_seq = self.next_call_seq();
                                    mesh.send_packet(
                                        from,
                                        MeshPacket::CallJoin {
                                            call_id: cid,
                                            chat_id,
                                            seq: ack_seq,
                                        },
                                    );
                                } else if !in_this_call {
                                    // Sender still thinks we are in `call_id` (missed our CallLeave):
                                    // reply with CallLeave (rate-limited) so they drop our ghost immediately.
                                    let key = (call_id.clone(), from);
                                    let should_reply = self
                                        .last_leave_reply
                                        .get(&key)
                                        .is_none_or(|t| t.elapsed() >= Duration::from_secs(3));
                                    if should_reply {
                                        self.last_leave_reply.insert(key, Instant::now());
                                        let lseq = self.next_call_seq();
                                        mesh.send_packet(
                                            from,
                                            MeshPacket::CallLeave {
                                                call_id,
                                                seq: lseq,
                                            },
                                        );
                                    }
                                }
                            }
                            MeshPacket::ScreenStart { call_id, width, height, fps } => {
                                if let Some(call) = self.active_call.as_mut()
                                    && call.call_id == call_id
                                {
                                    call.streams.insert(from, StreamInfo { width, height, fps });
                                    call.voice.reset_peer_screen_audio(&from);
                                    if let Some(p) = call.peers.get_mut(&from) {
                                        p.sharing = true;
                                        p.last_seen = Instant::now();
                                    }
                                    mesh.send_packet(from, MeshPacket::ScreenKeyframeReq { call_id });
                                    if !mesh.is_direct(&from) {
                                        self.knock_peer_urgent(from, None, None, false);
                                    }
                                    structural = true;
                                }
                            }
                            MeshPacket::ScreenStop { call_id } => {
                                if let Some(call) = self.active_call.as_mut()
                                    && call.call_id == call_id
                                {
                                    call.streams.remove(&from);
                                    call.voice.reset_peer_screen_audio(&from);
                                    let mut watching = call
                                        .watching_screen
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner());
                                    if *watching == Some(from) {
                                        *watching = None;
                                        call.voice.set_watched_screen(None);
                                    }
                                    drop(watching);
                                    if let Some(bridge) = &self.screen_bridge {
                                        bridge.remove_stream(stream_id_for(&from));
                                    }
                                    if let Some(p) = call.peers.get_mut(&from) {
                                        p.sharing = false;
                                    }
                                    structural = true;
                                }
                            }
                            MeshPacket::ScreenKeyframeReq { call_id } => {
                                if let Some(call) = self.active_call.as_ref()
                                    && call.call_id == call_id
                                    && call.peers.contains_key(&from)
                                    && let Some(s) = &call.sharer
                                {
                                    s.set_viewers(call.peers.keys().copied().collect());
                                }
                            }
                            MeshPacket::LobbyAnnounce { call_id, chat_id, code, host_name } => {
                                let fallback_name = self.peer_name(&from);
                                if let Some(call) = self.active_call.as_mut()
                                    && (call.call_id == call_id || call.chat_id == chat_id)
                                {
                                    match code {
                                        Some(c) if !c.is_empty() => {
                                            let clean_host: String = host_name.trim().chars().take(32).collect();
                                            let name = if clean_host.is_empty() {
                                                fallback_name
                                            } else {
                                                clean_host
                                            };
                                            call.remote_lobby = Some((from, name, c));
                                        }
                                        _ => {
                                            if call.remote_lobby.as_ref().is_some_and(|(hk, _, _)| *hk == from) {
                                                call.remote_lobby = None;
                                            }
                                        }
                                    }
                                    structural = true;
                                }
                            }
                            MeshPacket::Typing { chat_id } => {
                                let Some(cid) = self.incoming_chat_id(&chat_id, &from) else {
                                    continue;
                                };
                                self.typing_map
                                    .insert((cid, from), Instant::now() + Duration::from_secs(4));
                                friends_dirty = true;
                                structural = true;
                            }
                            MeshPacket::ServerSync {
                                server_id,
                                name,
                                owner,
                                key,
                                rev,
                                icon_b64,
                                channels,
                                members,
                            } => {
                                let Some(existing) = self.chat.server(&server_id) else {
                                    // Brand-new server pushed directly over QUIC/Relay by a friend (e.g. invited at creation).
                                    let is_friend = self
                                        .book
                                        .find(&from)
                                        .is_some_and(|f| f.status == Status::Friend);
                                    let clean_name = name.trim();
                                    let key_arr = URL_SAFE_NO_PAD
                                        .decode(&key)
                                        .ok()
                                        .and_then(|v| <[u8; 32]>::try_from(v.as_slice()).ok());
                                    if is_friend
                                        && !server_id.is_empty()
                                        && server_id.len() <= 32
                                        && server_id
                                            .bytes()
                                            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                                        && !clean_name.is_empty()
                                        && clean_name.chars().count() <= 40
                                        && friends::parse_public(&owner).is_some()
                                        && let Some(key_arr) = key_arr
                                    {
                                        let mut clean_channels = sanitize_server_channels(channels);
                                        if clean_channels.is_empty() {
                                            clean_channels.push(ServerChannel {
                                                id: "general".into(),
                                                name: "общее".into(),
                                                kind: "text".into(),
                                                position: 0,
                                            });
                                        }
                                        let mut clean_members = sanitize_server_members(members);
                                        let me_b64 = URL_SAFE_NO_PAD.encode(self.identity.public);
                                        if !clean_members.iter().any(|m| m.pubkey == me_b64) {
                                            clean_members.push(ServerMember {
                                                pubkey: me_b64,
                                                name: self.identity.name.clone(),
                                            });
                                        }
                                        let srv = Server {
                                            id: server_id.clone(),
                                            name: clean_name.to_owned(),
                                            owner,
                                            key: key_arr,
                                            rev: rev.max(1),
                                            icon_b64: icon_b64.clone(),
                                            channels: clean_channels,
                                            members: clean_members,
                                            created_at: friends::now(),
                                        };
                                        let _ = self.chat.upsert_server(&srv);
                                        if icon_b64.is_some() {
                                            self.apply_server_icon_bytes(&server_id, icon_b64.as_deref());
                                        }
                                        for k in srv.member_keys() {
                                            if k != self.identity.public {
                                                self.knock_peer(k, None, None);
                                            }
                                        }
                                        let _ = toast(view, &format!("Сервер «{clean_name}» добавлен."));
                                        friends_dirty = true;
                                        structural = true;
                                    }
                                    continue;
                                };
                                if existing.key_b64() != key || !existing.member_keys().contains(&from) {
                                    continue;
                                }
                                let clean_name = name.trim();
                                if clean_name.is_empty() || clean_name.chars().count() > 40 {
                                    continue;
                                }
                                let from_is_owner = existing.owner_key() == Some(from);
                                let clean_channels = sanitize_server_channels(channels);
                                let clean_members = sanitize_server_members(members);
                                let me_b64 = URL_SAFE_NO_PAD.encode(self.identity.public);
                                // If the owner removed us in a newer revision, drop the server cleanly.
                                if from_is_owner
                                    && rev > existing.rev
                                    && !clean_members.iter().any(|m| m.pubkey == me_b64)
                                {
                                    let _ = self.chat.delete_server(&server_id);
                                    self.apply_server_icon_bytes(&server_id, None);
                                    self.voice_presence.retain(|(sid, _), _| sid != &server_id);
                                    if self.active_server.as_deref() == Some(server_id.as_str()) {
                                        self.active_server = None;
                                    }
                                    if self
                                        .active_chat
                                        .as_deref()
                                        .and_then(parse_server_chat_id)
                                        .is_some_and(|(sid, _)| sid == server_id)
                                    {
                                        self.active_chat = None;
                                    }
                                    if self
                                        .active_call
                                        .as_ref()
                                        .and_then(|c| parse_server_chat_id(&c.chat_id))
                                        .is_some_and(|(sid, _)| sid == server_id)
                                    {
                                        self.stop_active_call();
                                    }
                                    friends_dirty = true;
                                    structural = true;
                                    continue;
                                }
                                if rev > existing.rev {
                                    let final_channels = if clean_channels.is_empty() {
                                        existing.channels.clone()
                                    } else {
                                        clean_channels
                                    };
                                    let mut final_members = clean_members;
                                    if !final_members.iter().any(|m| m.pubkey == me_b64) {
                                        final_members.push(ServerMember {
                                            pubkey: me_b64,
                                            name: self.identity.name.clone(),
                                        });
                                    }
                                    let icon_changed = icon_b64 != existing.icon_b64;
                                    let updated = Server {
                                        id: server_id.clone(),
                                        name: clean_name.to_owned(),
                                        owner: existing.owner.clone(),
                                        key: existing.key,
                                        rev,
                                        icon_b64: icon_b64.clone(),
                                        channels: final_channels,
                                        members: final_members,
                                        created_at: existing.created_at,
                                    };
                                    let _ = self.chat.upsert_server(&updated);
                                    if icon_changed {
                                        self.apply_server_icon_bytes(&server_id, icon_b64.as_deref());
                                    }
                                    if let Some((p_sid, p_vc)) = self.pending_voice_join.clone()
                                        && p_sid == server_id
                                        && updated.channel(&p_vc).is_some_and(|c| c.kind == "voice")
                                    {
                                        self.pending_voice_join = None;
                                        let cid = server_channel_chat_id(&p_sid, &p_vc);
                                        self.active_server = Some(p_sid);
                                        self.active_chat = Some(cid.clone());
                                        let _ = self.start_call(cid, None, true, view);
                                    }
                                    friends_dirty = true;
                                    structural = true;
                                } else if rev == existing.rev {
                                    // Union-merge any newly joined members discovered via a peer.
                                    let mut added_member = false;
                                    for m in clean_members {
                                        if !existing.members.iter().any(|em| em.pubkey == m.pubkey) {
                                            let _ = self
                                                .chat
                                                .upsert_server_member(&server_id, &m.pubkey, &m.name);
                                            added_member = true;
                                        }
                                    }
                                    if icon_b64.is_some() && existing.icon_b64.is_none() {
                                        let _ = self.chat.set_server_icon(
                                            &server_id,
                                            icon_b64.as_deref(),
                                            existing.rev,
                                        );
                                        self.apply_server_icon_bytes(&server_id, icon_b64.as_deref());
                                        added_member = true;
                                    }
                                    if added_member {
                                        friends_dirty = true;
                                        structural = true;
                                    }
                                } else if rev < existing.rev && existing.owner == owner {
                                    // Peer is behind: push our newer revision back to them.
                                    mesh.send_packet(
                                        from,
                                        MeshPacket::ServerSync {
                                            server_id: existing.id.clone(),
                                            name: existing.name.clone(),
                                            owner: existing.owner.clone(),
                                            key: existing.key_b64(),
                                            rev: existing.rev,
                                            icon_b64: existing.icon_b64.clone(),
                                            channels: existing.channels.clone(),
                                            members: existing.members.clone(),
                                        },
                                    );
                                }
                            }
                            MeshPacket::VoicePresence {
                                server_id,
                                channel_id,
                                muted,
                                deafened,
                                sharing,
                                joined_at,
                                seq,
                                elapsed_secs,
                            } => {
                                if !self.server_member(&server_id, &from) {
                                    continue;
                                }
                                if !self.call_seq.accept_voice_presence(from, seq, channel_id.is_none()) {
                                    continue;
                                }
                                match channel_id {
                                    Some(ch_id) => {
                                        if !self
                                            .chat
                                            .server(&server_id)
                                            .is_some_and(|s| s.has_channel(&ch_id))
                                        {
                                            continue;
                                        }
                                        let target_cid = server_channel_chat_id(&server_id, &ch_id);
                                        let target_call_id = format!("call:{target_cid}");
                                        if seq == 0 && self.recently_left_call(&target_call_id, &from) {
                                            continue;
                                        }
                                        let existing_joined_at = self
                                            .voice_presence
                                            .get(&(server_id.clone(), from))
                                            .filter(|v| v.channel_id == ch_id)
                                            .map(|v| v.joined_at);
                                        let (in_same_channel_for, peer_in_call) = match self.active_call.as_ref() {
                                            Some(call) if call.chat_id == target_cid => (
                                                Some((self.voice_joined_at, call.started_at.elapsed().as_secs())),
                                                call.peers.contains_key(&from),
                                            ),
                                            _ => (None, false),
                                        };
                                        let normalized_joined_at = resolve_voice_joined_at(
                                            friends::now(),
                                            joined_at,
                                            elapsed_secs,
                                            existing_joined_at,
                                            in_same_channel_for,
                                        );
                                        // If we are actively inside this voice channel and `from` has not
                                        // yet completed CallJoin with us, keep a shorter 6 s TTL so a single
                                        // stale/zombie presence packet clears quickly instead of haunting.
                                        let ttl = if in_same_channel_for.is_some() && !peer_in_call {
                                            Duration::from_secs(6)
                                        } else {
                                            Duration::from_secs(15)
                                        };
                                        self.voice_presence.insert(
                                            (server_id.clone(), from),
                                            VoicePresenceEntry {
                                                channel_id: ch_id.clone(),
                                                muted,
                                                deafened,
                                                sharing,
                                                joined_at: normalized_joined_at,
                                                expires_at: Instant::now() + ttl,
                                            },
                                        );
                                        // If we are sitting in that same voice channel:
                                        // - refresh liveness if already in call.peers;
                                        // - otherwise handshake CallJoin immediately and punch P2P.
                                        let mut need_join_vc: Option<(String, String)> = None;
                                        if let Some(call) = self.active_call.as_mut()
                                            && call.chat_id == target_cid
                                        {
                                            if let Some(st) = call.peers.get_mut(&from) {
                                                st.last_seen = Instant::now();
                                            } else {
                                                need_join_vc = Some((call.call_id.clone(), call.chat_id.clone()));
                                            }
                                        }
                                        if let Some((cid, ch_chat)) = need_join_vc {
                                            let jseq = self.next_call_seq();
                                            mesh.send_packet(
                                                from,
                                                MeshPacket::CallJoin {
                                                    call_id: cid,
                                                    chat_id: ch_chat,
                                                    seq: jseq,
                                                },
                                            );
                                            if !mesh.is_direct(&from) {
                                                self.knock_peer_urgent(from, None, None, false);
                                            }
                                        }
                                        friends_dirty = true;
                                        structural = true;
                                    }
                                    None => {
                                        if let Some(prev) = self.voice_presence.remove(&(server_id.clone(), from)) {
                                            let left_cid = server_channel_chat_id(&server_id, &prev.channel_id);
                                            self.recent_call_leaves.insert(
                                                (format!("call:{left_cid}"), from),
                                                Instant::now(),
                                            );
                                            friends_dirty = true;
                                            structural = true;
                                        }
                                    }
                                }
                            }
                            MeshPacket::VoiceSyncReq { server_id } => {
                                if !self.server_member(&server_id, &from) {
                                    continue;
                                }
                                let key = (server_id.clone(), from);
                                let ok_to_reply = self
                                    .last_voice_sync_reply
                                    .get(&key)
                                    .is_none_or(|t| t.elapsed() >= Duration::from_millis(1200));
                                if ok_to_reply {
                                    self.last_voice_sync_reply.insert(key, Instant::now());
                                    self.send_voice_presence_to(&server_id, from);
                                }
                            }
                            MeshPacket::Relay { .. } => {}
                        }
                    }
                }
            }
        }

        // Periodic call handshake retry:
        // - For outgoing calls: retry unjoined ringing peers for up to 45 s.
        // - For accepted incoming calls: retry unjoined chat peers for up to 30 s while
        //   no peer has joined yet (so accepting a call before QUIC finishes connecting
        //   still guarantees both sides meet inside the call instead of sitting alone).
        let retry_info = self.active_call.as_mut().and_then(|c| {
            let elapsed = c.started_at.elapsed();
            let should_retry_ringing = !c.ringing_peers.is_empty() && elapsed < Duration::from_secs(45);
            let should_retry_accept = c.peers.is_empty() && elapsed < Duration::from_secs(30);
            if (should_retry_ringing || should_retry_accept)
                && c.last_retry.elapsed() >= Duration::from_millis(1500)
            {
                c.last_retry = Instant::now();
                let joined: HashSet<[u8; 32]> = c.peers.keys().copied().collect();
                let declined = c.declined_peers.clone();
                let ringing = c.ringing_peers.clone();
                Some((
                    c.call_id.clone(),
                    c.chat_id.clone(),
                    joined,
                    declined,
                    ringing,
                    elapsed,
                ))
            } else {
                None
            }
        });
        if let Some((call_id, chat_id, joined, declined, ringing, elapsed)) = retry_info {
            let is_voice_channel = chat_id.starts_with("srv:");
            let recipients = self.chat_recipients(&chat_id);
            let retry_seq = self.next_call_seq();
            for peer in recipients {
                if joined.contains(&peer) || declined.contains(&peer) {
                    continue;
                }
                if is_voice_channel {
                    // Server voice channels have an empty `ringing` set, so NEVER suppress retries
                    // once 1+ peers joined! Keep handshaking anyone seen in this voice channel
                    // (plus all server members for the first 15 s after joining).
                    let seen_in_vc = parse_server_chat_id(&chat_id).is_some_and(|(sid, ch_id)| {
                        self.voice_presence
                            .get(&(sid.to_owned(), peer))
                            .is_some_and(|v| v.channel_id == ch_id)
                    });
                    if seen_in_vc || elapsed < Duration::from_secs(15) {
                        if let Some(mesh) = &self.mesh {
                            mesh.send_packet(
                                peer,
                                MeshPacket::CallJoin {
                                    call_id: call_id.clone(),
                                    chat_id: chat_id.clone(),
                                    seq: retry_seq,
                                },
                            );
                        }
                        if seen_in_vc && !self.mesh.as_ref().is_some_and(|m| m.is_direct(&peer)) {
                            self.knock_peer_urgent(peer, None, None, false);
                        }
                    }
                    continue;
                }
                // Once at least one peer is in a DM/Group call, only keep retrying peers we are actively ringing.
                if !joined.is_empty() && !ringing.contains(&peer) {
                    continue;
                }
                let online = self.mesh.as_ref().is_some_and(|m| m.is_online(&peer));
                let direct = self.mesh.as_ref().is_some_and(|m| m.is_direct(&peer));
                // After 1.4 s of direct P2P hole-punching, also try hybrid send_packet
                // (1-hop Peer Relay or E2E Cloud WSS Relay) so cross-country / dual-strict-NAT
                // calls ALWAYS connect on the very first 1.5s retry tick while still upgrading to P2P!
                if online || elapsed >= Duration::from_millis(1400) {
                    if let Some(mesh) = &self.mesh {
                        mesh.send_packet(
                            peer,
                            MeshPacket::CallJoin {
                                call_id: call_id.clone(),
                                chat_id: chat_id.clone(),
                                seq: retry_seq,
                            },
                        );
                    }
                    if !direct || elapsed >= Duration::from_secs(4) {
                        self.knock_peer_urgent(
                            peer,
                            Some(call_id.clone()),
                            Some(chat_id.clone()),
                            false,
                        );
                    }
                } else {
                    self.knock_peer_urgent(
                        peer,
                        Some(call_id.clone()),
                        Some(chat_id.clone()),
                        false,
                    );
                }
            }
        }

        // Periodic 6 s CallState heartbeat & 18 s liveness reaper:
        // - Keeps active call peers alive even when both sides are muted/silent.
        // - Reaps ghost peers whose CallLeave was lost OR whose PC crashed, even if
        //   their app still maintains a background direct QUIC link in the tray!
        let hb_due = self
            .active_call
            .as_ref()
            .is_some_and(|c| c.last_call_hb.elapsed() >= Duration::from_secs(6));
        if hb_due {
            let hb_seq = self.next_call_seq();
            if let (Some(mesh), Some(call)) = (&self.mesh, self.active_call.as_mut()) {
                call.last_call_hb = Instant::now();
                let now_hb = Instant::now();
                let hb_pkt = MeshPacket::CallState {
                    call_id: call.call_id.clone(),
                    muted: self.voice_controls.muted,
                    deafened: self.voice_controls.deafened,
                    sharing: call.sharer.is_some(),
                    seq: hb_seq,
                };
                let mut stale_peers = Vec::new();
                for (&pk, st) in call.peers.iter_mut() {
                    if call.voice.peer_recently_active(&pk, Duration::from_secs(8)) {
                        st.last_seen = now_hb;
                    } else if st.last_seen.elapsed() > Duration::from_secs(18) {
                        stale_peers.push(pk);
                        continue;
                    }
                    mesh.send_packet(pk, hb_pkt.clone());
                }
                if !stale_peers.is_empty() {
                    for pk in stale_peers {
                        call.peers.remove(&pk);
                        if call.remote_lobby.as_ref().is_some_and(|(hk, _, _)| *hk == pk) {
                            call.remote_lobby = None;
                        }
                        if call.streams.remove(&pk).is_some()
                            && let Some(bridge) = &self.screen_bridge
                        {
                            bridge.remove_stream(stream_id_for(&pk));
                        }
                    }
                    let list: Vec<[u8; 32]> = call.peers.keys().copied().collect();
                    call.voice.set_peers(list.clone());
                    if let Some(s) = &call.sharer {
                        s.set_viewers(list);
                    }
                    structural = true;
                }
            }
            self.recent_call_leaves.retain(|_, at| at.elapsed() < Duration::from_secs(10));
            self.last_leave_reply.retain(|_, at| at.elapsed() < Duration::from_secs(10));
            self.last_voice_sync_reply.retain(|_, at| at.elapsed() < Duration::from_secs(10));
        }

        // Periodic VoicePresence heartbeat (every 5 s) while sitting in a server voice channel,
        // plus stale voice presence expiry (15 s) so nobody remains a ghost in a channel.
        if self
            .active_call
            .as_ref()
            .is_some_and(|c| c.chat_id.starts_with("srv:"))
            && self.last_voice_presence_hb.elapsed() >= Duration::from_secs(5)
        {
            self.last_voice_presence_hb = Instant::now();
            self.broadcast_voice_presence();
        }
        let now_vp = Instant::now();
        let before_vp = self.voice_presence.len();
        self.voice_presence.retain(|_, v| v.expires_at > now_vp);
        if self.voice_presence.len() != before_vp {
            friends_dirty = true;
            structural = true;
        }
        if let Some(act_srv) = self.active_server.clone()
            && self.last_server_knock_sweep.elapsed() >= Duration::from_secs(45)
        {
            self.last_server_knock_sweep = Instant::now();
            if let Some(srv) = self.chat.server(&act_srv) {
                for peer in srv.member_keys() {
                    if peer != self.identity.public {
                        self.knock_peer(peer, None, None);
                    }
                }
                self.fetch_server_cloud(&srv, false);
            }
        }

        let now_t = Instant::now();
        let before_t = self.typing_map.len();
        self.typing_map.retain(|_, exp| *exp > now_t);
        if self.typing_map.len() != before_t {
            friends_dirty = true;
            structural = true;
        }

        if self
            .incoming_call
            .as_ref()
            .is_some_and(|ic| Instant::now() >= ic.expires_at)
        {
            self.incoming_call = None;
            structural = true;
        }

        // Auto-stop screen share cleanly if the shared window was closed by the user.
        if self
            .active_call
            .as_ref()
            .and_then(|c| c.sharer.as_ref())
            .is_some_and(|s| !s.is_running())
        {
            self.stop_screen_share();
            structural = true;
        }
        self.declined_calls.retain(|_, exp| *exp > Instant::now());

        if self.active_call.is_some() {
            self.sync_call_view();
            latency_changed |= true;
        }
        if let Some(test) = &self.mic_test {
            self.mic_test_level = test.mic_level();
            latency_changed |= true;
        }

        if friends_dirty {
            self.sync();
        }
        if structural {
            let _ = self.update(view);
        } else if latency_changed {
            if !self.ui_visible() {
                self.dirty = true;
            } else if self.window_focused || self.last_ui_push.elapsed() >= Duration::from_secs(1) {
                let _ = self.update(view);
            } else {
                self.dirty = true;
            }
        }
    }

    fn next_invite_expiry(&self) -> Option<Instant> {
        self.invitations.iter().map(|invite| invite.expires_at).min()
    }

    fn active(&self) -> bool {
        self.host.session.is_some()
            || self.guest.session.is_some()
            || self.setup.session.is_some()
            || self.active_call.is_some()
            || self.mic_test.is_some()
    }

    fn shutdown(&mut self) {
        self.mic_test = None;
        let had_call = self.active_call.is_some();
        self.stop_active_call();
        if had_call && self.mesh.is_some() {
            // Give QUIC a brief moment to flush CallLeave before closing the endpoint.
            thread::sleep(Duration::from_millis(60));
        }
        self.mesh = None;
        self.screen_bridge = None;
        self.prefetch_cancel.store(true, Ordering::Relaxed);
        if let Some(updater) = self.updater.as_mut() {
            updater.stop();
        }
        let sessions = [self.host.session.as_ref(), self.guest.session.as_ref(), self.setup.session.as_ref()];
        for session in sessions.into_iter().flatten() {
            session.cancel();
        }
        let mut cancel_handles = Vec::new();
        for target in &self.host_for {
            if let (Some(at), false) = (target.sent_at, target.joined)
                && let Ok(envelope) = self.identity.seal(&target.key, &Message::InviteCancel { at })
            {
                let key = target.key;
                cancel_handles.push(thread::spawn(move || {
                    friends::send_once(&envelope, &key);
                }));
            }
        }
        self.inbox = None;
        let cancel_by = Instant::now() + Duration::from_millis(1500);
        for handle in cancel_handles {
            while !handle.is_finished() && Instant::now() < cancel_by {
                thread::sleep(Duration::from_millis(20));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
        let by = Instant::now() + Duration::from_secs(2);
        while Instant::now() < by && sessions.into_iter().flatten().any(|session| !session.finished()) {
            thread::sleep(Duration::from_millis(30));
        }
    }
}

fn clear_friend_input(view: &WebView, input: &str) -> Result<()> {
    view.evaluate_script(&format!("window.duo.friendAdded({});", serde_json::to_string(input)?))?;
    Ok(())
}

fn toast(view: &WebView, message: &str) -> Result<()> {
    view.evaluate_script(&format!("window.duo.toast({});", serde_json::to_string(message)?))?;
    Ok(())
}

fn copy(view: &WebView, text: &str, done: &str) -> Result<()> {
    match clipboard_win::set_clipboard_string(text) {
        Ok(()) => toast(view, done),
        Err(_) => toast(view, "Не удалось скопировать."),
    }
}

fn open_or_toast(view: &WebView, target: &OsStr) -> Result<()> {
    if let Err(error) = open(target) {
        toast(view, &error.to_string())?;
    }
    Ok(())
}

fn asset(
    path: &str,
    attachments: &Path,
    avatars: &Path,
    thumbs: &Mutex<HashMap<String, Vec<u8>>>,
) -> Response<Cow<'static, [u8]>> {
    if let Some(raw_id) = path.strip_prefix("/thumb/") {
        let id = raw_id.replace("%3A", ":").replace("%3a", ":");
        if let Ok(map) = thumbs.lock()
            && let Some(bytes) = map.get(&id)
        {
            return Response::builder()
                .header("Content-Type", "image/bmp")
                .header("Cache-Control", "no-store")
                .header("X-Content-Type-Options", "nosniff")
                .body(Cow::Owned(bytes.clone()))
                .unwrap();
        }
        return Response::builder().status(404).body(Cow::Borrowed(&[][..])).unwrap();
    }
    if let Some(id) = path.strip_prefix("/av/") {
        if !id.is_empty()
            && id.len() <= 32
            && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            && let Ok(bytes) = fs::read(avatars.join(format!("{id}.img")))
        {
            let ct = if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
                "image/webp"
            } else if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
                "image/png"
            } else {
                "image/jpeg"
            };
            return Response::builder()
                .header("Content-Type", ct)
                .header("Cache-Control", "no-store")
                .header("X-Content-Type-Options", "nosniff")
                .body(Cow::Owned(bytes))
                .unwrap();
        }
        return Response::builder().status(404).body(Cow::Borrowed(&[][..])).unwrap();
    }
    if let Some(file) = path.strip_prefix("/att/") {
        if safe_attachment_filename(file)
            && let Ok(bytes) = fs::read(attachments.join(file))
        {
            let ct = images::content_type(file).unwrap_or("application/octet-stream");
            return Response::builder()
                .header("Content-Type", ct)
                .header("X-Content-Type-Options", "nosniff")
                .body(Cow::Owned(bytes))
                .unwrap();
        }
        return Response::builder().status(404).body(Cow::Borrowed(&[][..])).unwrap();
    }
    let (content_type, body): (&str, &'static [u8]) = match path {
        "/index.html" => ("text/html; charset=utf-8", include_bytes!("ui/index.html")),
        "/style.css" => ("text/css; charset=utf-8", include_bytes!("ui/style.css")),
        "/i18n.js" => ("text/javascript; charset=utf-8", include_bytes!("ui/i18n.js")),
        "/sounds.js" => ("text/javascript; charset=utf-8", include_bytes!("ui/sounds.js")),
        "/app.js" => ("text/javascript; charset=utf-8", include_bytes!("ui/app.js")),
        "/inter.woff2" => ("font/woff2", include_bytes!("ui/inter.woff2")),
        "/sounds/mute.mp3" => ("audio/mpeg", include_bytes!("../assets/sounds/mute.mp3")),
        "/sounds/unmute.mp3" => ("audio/mpeg", include_bytes!("../assets/sounds/unmute.mp3")),
        "/sounds/deafen.mp3" => ("audio/mpeg", include_bytes!("../assets/sounds/deafen.mp3")),
        "/sounds/undeafen.mp3" => ("audio/mpeg", include_bytes!("../assets/sounds/undeafen.mp3")),
        "/sounds/callJoin.mp3" => ("audio/mpeg", include_bytes!("../assets/sounds/callJoin.mp3")),
        "/sounds/callLeave.mp3" => ("audio/mpeg", include_bytes!("../assets/sounds/callLeave.mp3")),
        "/sounds/peerJoin.mp3" => ("audio/mpeg", include_bytes!("../assets/sounds/peerJoin.mp3")),
        "/sounds/peerLeave.mp3" => ("audio/mpeg", include_bytes!("../assets/sounds/peerLeave.mp3")),
        "/sounds/screenStart.mp3" => ("audio/mpeg", include_bytes!("../assets/sounds/screenStart.mp3")),
        "/sounds/screenStop.mp3" => ("audio/mpeg", include_bytes!("../assets/sounds/screenStop.mp3")),
        "/sounds/message.mp3" => ("audio/mpeg", include_bytes!("../assets/sounds/message.mp3")),
        "/sounds/pttDown.mp3" => ("audio/mpeg", include_bytes!("../assets/sounds/pttDown.mp3")),
        "/sounds/pttUp.mp3" => ("audio/mpeg", include_bytes!("../assets/sounds/pttUp.mp3")),
        "/sounds/dial.mp3" => ("audio/mpeg", include_bytes!("../assets/sounds/dial.mp3")),
        "/sounds/ring.mp3" => ("audio/mpeg", include_bytes!("../assets/sounds/ring.mp3")),
        _ => {
            return Response::builder().status(404).body(Cow::Borrowed(&[][..])).unwrap();
        }
    };
    Response::builder()
        .header("Content-Type", content_type)
        .header("Cache-Control", "no-store")
        .header("X-Content-Type-Options", "nosniff")
        .body(Cow::Borrowed(body))
        .unwrap()
}

fn load_prefs(data: &Path) -> serde_json::Value {
    fs::read(data.join("prefs.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_prefs(data: &Path, discord: bool, sounds: bool, dnd: bool, show_cursor: bool, cloud_url: &str) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(data)?;
    serde_json::to_writer(
        &mut file,
        &serde_json::json!({
            "discord": discord,
            "sounds": sounds,
            "dnd": dnd,
            "showCursor": show_cursor,
            "cloudUrl": cloud_url,
        }),
    )?;
    file.persist(data.join("prefs.json"))?;
    Ok(())
}

fn avatar_hash(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let h = Sha256::digest(bytes);
    hex::encode(&h[..4])
}

fn load_avatar_index(data: &Path) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let dir = data.join("avatars");
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("img")
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                && let Ok(bytes) = fs::read(&path)
            {
                out.insert(stem.to_owned(), avatar_hash(&bytes));
            }
        }
    }
    out
}

fn save_avatar_bytes(data: &Path, id: &str, bytes: &[u8]) -> Option<String> {
    let dir = data.join("avatars");
    fs::create_dir_all(&dir).ok()?;
    let mut file = tempfile::NamedTempFile::new_in(&dir).ok()?;
    file.write_all(bytes).ok()?;
    file.persist(dir.join(format!("{id}.img"))).ok()?;
    Some(avatar_hash(bytes))
}

fn load_voice_prefs(data: &Path) -> VoicePrefs {
    fs::read(data.join("voice.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_voice_prefs(data: &Path, prefs: &VoicePrefs) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(data)?;
    serde_json::to_writer_pretty(&mut file, prefs)?;
    file.persist(data.join("voice.json"))?;
    Ok(())
}

fn load_peer_audio_prefs(data: &Path) -> PeerAudioPrefs {
    fs::read(data.join("peer_audio.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_peer_audio_prefs(data: &Path, prefs: &PeerAudioPrefs) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(data)?;
    serde_json::to_writer_pretty(&mut file, prefs)?;
    file.persist(data.join("peer_audio.json"))?;
    Ok(())
}

fn load_hotkeys(data: &Path) -> Option<HotkeyMap> {
    fs::read(data.join("hotkeys.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
}

fn save_hotkeys(data: &Path, hotkeys: &HotkeyMap) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(data)?;
    serde_json::to_writer_pretty(&mut file, hotkeys)?;
    file.persist(data.join("hotkeys.json"))?;
    Ok(())
}

fn load_window_bounds(data: &Path) -> Option<WindowBounds> {
    fs::read(data.join("window.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
}

fn save_window_bounds(data: &Path, bounds: WindowBounds) {
    if let Ok(mut file) = tempfile::NamedTempFile::new_in(data)
        && serde_json::to_writer(&mut file, &bounds).is_ok()
    {
        let _ = file.persist(data.join("window.json"));
    }
}

fn safe_attachment_filename(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.contains("..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Tags a peer-received attachment with Windows Mark-of-the-Web (ZoneId=3) so
/// Windows SmartScreen & Shell know the file came from the internet.
fn mark_downloaded_file(path: &Path) {
    let mut ads = path.as_os_str().to_os_string();
    ads.push(":Zone.Identifier");
    let _ = fs::write(ads, b"[ZoneTransfer]\r\nZoneId=3\r\n");
}

/// Fires a non-blocking native Windows toast notification on a detached thread.
/// Passes user/peer-controlled strings strictly through environment variables
/// (never interpolated into PowerShell source) to eliminate script injection.
fn notify_windows(title: &str, body: &str) {
    fn sanitize_text(s: &str) -> String {
        s.chars()
            .take(140)
            .map(|c| {
                if (c as u32) < 0x20 || c == '\u{FFFE}' || c == '\u{FFFF}' {
                    ' '
                } else {
                    c
                }
            })
            .collect()
    }
    let title = sanitize_text(title);
    let body = sanitize_text(body);
    let _ = thread::Builder::new()
        .name("duolink-toast".into())
        .spawn(move || {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let Ok(ps) = crate::platform::system_tool(r"WindowsPowerShell\v1.0\powershell.exe") else {
                return;
            };
            const SCRIPT: &str = r#"
[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] | Out-Null;
[Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime] | Out-Null;
$t = [System.Security.SecurityElement]::Escape($env:DUOLINK_TOAST_TITLE);
$b = [System.Security.SecurityElement]::Escape($env:DUOLINK_TOAST_BODY);
$xml = New-Object Windows.Data.Xml.Dom.XmlDocument;
$xml.LoadXml("<toast><visual><binding template=`"ToastGeneric`"><text>$t</text><text>$b</text></binding></visual><audio silent=`"true`"/></toast>");
$toast = [Windows.UI.Notifications.ToastNotification]::new($xml);
[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('Lineup').Show($toast);
"#;
            let _ = std::process::Command::new(ps)
                .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", SCRIPT])
                .env("DUOLINK_TOAST_TITLE", title)
                .env("DUOLINK_TOAST_BODY", body)
                .creation_flags(CREATE_NO_WINDOW)
                .status();
        });
}

/// Maps DOM `KeyboardEvent.code` strings (e.g. `"KeyM"`, `"F4"`, `"Space"`) to Windows VK codes.
fn code_to_vk(code: &str) -> Option<i32> {
    if let Some(ch) = code.strip_prefix("Key")
        && ch.len() == 1
    {
        let b = ch.as_bytes()[0].to_ascii_uppercase();
        if b.is_ascii_uppercase() {
            return Some(b as i32);
        }
    }
    if let Some(d) = code.strip_prefix("Digit")
        && d.len() == 1
    {
        let b = d.as_bytes()[0];
        if b.is_ascii_digit() {
            return Some(b as i32);
        }
    }
    if let Some(f) = code.strip_prefix('F')
        && let Ok(n) = f.parse::<i32>()
        && (1..=24).contains(&n)
    {
        return Some(0x6F + n); // VK_F1 = 0x70
    }
    if let Some(np) = code.strip_prefix("Numpad")
        && np.len() == 1
        && let Ok(n) = np.parse::<i32>()
    {
        return Some(0x60 + n); // VK_NUMPAD0 = 0x60
    }
    Some(match code {
        "MouseMiddle" => 0x04,
        "MouseBack" => 0x05,
        "MouseForward" => 0x06,
        "Backspace" => 0x08,
        "Enter" | "NumpadEnter" => 0x0D,
        "Escape" => 0x1B,
        "PrintScreen" => 0x2C,
        "MetaLeft" => 0x5B,
        "MetaRight" => 0x5C,
        "ContextMenu" => 0x5D,
        "NumpadMultiply" => 0x6A,
        "NumpadAdd" => 0x6B,
        "NumpadComma" => 0x6C,
        "NumpadSubtract" => 0x6D,
        "NumpadDecimal" => 0x6E,
        "NumpadDivide" => 0x6F,
        "NumLock" => 0x90,
        "ShiftLeft" => 0xA0,
        "ShiftRight" => 0xA1,
        "ControlLeft" => 0xA2,
        "ControlRight" => 0xA3,
        "AltLeft" => 0xA4,
        "AltRight" => 0xA5,
        "BrowserBack" => 0xA6,
        "BrowserForward" => 0xA7,
        "AudioVolumeMute" => 0xAD,
        "AudioVolumeDown" => 0xAE,
        "AudioVolumeUp" => 0xAF,
        "MediaTrackNext" => 0xB0,
        "MediaTrackPrevious" => 0xB1,
        "MediaStop" => 0xB2,
        "MediaPlayPause" => 0xB3,
        "IntlBackslash" => 0xE2,
        "Space" => 0x20,
        "Tab" => 0x09,
        "CapsLock" => 0x14,
        "Backquote" => 0xC0,
        "Minus" => 0xBD,
        "Equal" => 0xBB,
        "BracketLeft" => 0xDB,
        "BracketRight" => 0xDD,
        "Backslash" => 0xDC,
        "Semicolon" => 0xBA,
        "Quote" => 0xDE,
        "Comma" => 0xBC,
        "Period" => 0xBE,
        "Slash" => 0xBF,
        "Insert" => 0x2D,
        "Delete" => 0x2E,
        "Home" => 0x24,
        "End" => 0x23,
        "PageUp" => 0x21,
        "PageDown" => 0x22,
        "ArrowUp" => 0x26,
        "ArrowDown" => 0x28,
        "ArrowLeft" => 0x25,
        "ArrowRight" => 0x27,
        "Pause" => 0x13,
        "ScrollLock" => 0x91,
        _ => return None,
    })
}

impl HotkeySpec {
    fn key(&self) -> Option<i32> {
        if self.code.is_empty() {
            return None;
        }
        code_to_vk(&self.code).or_else(|| (self.vk != 0).then_some(self.vk as i32))
    }

    fn modifiers_match(&self, vk: i32, down: &impl Fn(i32) -> bool, holding: bool) -> bool {
        // Windows reports both Ctrl and Left Ctrl for a single physical key.
        let matches = |required: bool, pressed: bool| {
            if holding { !required || pressed } else { required == pressed }
        };
        matches(self.ctrl || matches!(vk, 0xA2 | 0xA3), down(0x11))
            && matches(self.shift || matches!(vk, 0xA0 | 0xA1), down(0x10))
            && matches(self.alt || matches!(vk, 0xA4 | 0xA5), down(0x12))
            && matches(self.meta || matches!(vk, 0x5B | 0x5C), down(0x5B) || down(0x5C))
    }
}

fn modifier_vk(vk: i32) -> bool {
    matches!(vk, 0x10..=0x12 | 0x5B | 0x5C | 0xA0..=0xA5)
}

#[derive(Default, Clone, Copy)]
struct HotkeyEdge {
    down: bool,
    tap: bool,
}

impl HotkeyEdge {
    fn fired(&mut self, spec: &HotkeySpec, down: &impl Fn(i32) -> bool, entering: bool) -> bool {
        let Some(vk) = spec.key() else {
            *self = Self::default();
            return false;
        };
        let pressed = down(vk);
        let fresh = pressed && !self.down && !entering;
        self.down = pressed;
        if !modifier_vk(vk) {
            return fresh && spec.modifiers_match(vk, down, false);
        }
        // A modifier alone fires on release, never as a side effect of e.g.
        // Ctrl+C or Ctrl+Shift+M. No other key is retained or intercepted.
        if !pressed {
            return std::mem::take(&mut self.tap);
        }
        if fresh || self.tap {
            self.tap = spec.modifiers_match(vk, down, false)
                && !(1..=0xFE).any(|k| !modifier_vk(k) && down(k));
        }
        false
    }
}

impl HotkeyMap {
    fn actions(&self) -> [(&HotkeySpec, Action); 10] {
        [
            (&self.mute, Action::CallToggleMute),
            (&self.deafen, Action::CallToggleDeafen),
            (&self.mic_off, Action::CallSetMute { muted: true }),
            (&self.mic_on, Action::CallSetMute { muted: false }),
            (&self.sound_off, Action::CallSetDeafen { deafened: true }),
            (&self.sound_on, Action::CallSetDeafen { deafened: false }),
            (&self.screen, Action::CallToggleScreen),
            (&self.camera, Action::CallToggleCamera),
            (&self.stop_share, Action::CallStopScreen),
            (&self.leave, Action::CallLeave),
        ]
    }
}

/// Poll while in a background call, including over fullscreen games. Check
/// the top-level HWND: a focused WebView2 child can take focus from Tao.
fn spawn_global_hotkey_thread(
    shared: Arc<GlobalHotkeyShared>,
    proxy: tao::event_loop::EventLoopProxy<Action>,
) {
    use windows_sys::Win32::UI::{
        Input::KeyboardAndMouse::GetAsyncKeyState, WindowsAndMessaging::GetForegroundWindow,
    };
    let _ = thread::Builder::new()
        .name("lineup-hotkeys".into())
        .spawn(move || {
            let down = |vk| unsafe { GetAsyncKeyState(vk) < 0 };
            let mut edges = [HotkeyEdge::default(); 10];
            let mut ptt = false;
            let mut entering = true;
            while !shared.stop.load(Ordering::Relaxed) {
                let in_call = shared.in_call.load(Ordering::Relaxed);
                if !in_call || unsafe { GetForegroundWindow() } as isize == shared.hwnd {
                    if ptt {
                        ptt = false;
                        let _ = proxy.send_event(Action::CallSetPtt { pressed: false });
                    }
                    edges.fill(HotkeyEdge::default());
                    entering = true;
                    thread::sleep(Duration::from_millis(if in_call { 20 } else { 100 }));
                    continue;
                }

                let hk = shared.hotkeys.lock().unwrap_or_else(|e| e.into_inner());
                let mut fired = None;
                for (edge, (spec, action)) in edges.iter_mut().zip(hk.actions()) {
                    if edge.fired(spec, &down, entering) && fired.is_none() {
                        fired = Some(action);
                    }
                }
                let pressed = shared.ptt_enabled.load(Ordering::Relaxed)
                    && hk.ptt.key().is_some_and(|vk| down(vk) && hk.ptt.modifiers_match(vk, &down, ptt));
                drop(hk);
                entering = false;
                if let Some(action) = fired {
                    let _ = proxy.send_event(action);
                }
                if ptt != pressed {
                    ptt = pressed;
                    let _ = proxy.send_event(Action::CallSetPtt { pressed });
                }
                thread::sleep(Duration::from_millis(6));
            }
        });
}

pub fn run(hidden: bool) -> Result<()> {
    crate::platform::register_toast_aumid();
    let data = data_dir()?;
    fs::create_dir_all(&data)?;
    let mut context = WebContext::new(Some(data.join("interface")));
    let event_loop = EventLoopBuilder::<Action>::with_user_event().build();
    let window = WindowBuilder::new()
        .with_title("Lineup")
        .with_decorations(false)
        .with_theme(Some(Theme::Dark))
        .with_window_icon(Icon::from_resource(1, None).ok())
        .with_inner_size(LogicalSize::new(880.0, 580.0))
        .with_min_inner_size(LogicalSize::new(420.0, 520.0))
        .with_visible(false)
        .build(&event_loop)?;
    // Apply native Windows 11 rounded corners + dark frame shadow on our frameless window.
    {
        use tao::platform::windows::WindowExtWindows;
        use windows::Win32::Foundation::HWND;
        use windows::Win32::Graphics::Dwm::{DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute};
        let hwnd = HWND(window.hwnd() as *mut _);
        let pref = DWMWCP_ROUND;
        unsafe {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                std::ptr::from_ref(&pref).cast(),
                std::mem::size_of_val(&pref) as u32,
            );
        }
    }
    if let Some(saved) = load_window_bounds(&data)
        && saved.w >= 420
        && saved.h >= 520
    {
        let on_screen = window.available_monitors().any(|m| {
            let mp = m.position();
            let ms = m.size();
            let cx = saved.x + (saved.w as i32) / 2;
            let cy = saved.y + (saved.h as i32) / 2;
            cx >= mp.x
                && cx < mp.x + ms.width as i32
                && cy >= mp.y
                && cy < mp.y + ms.height as i32
        });
        if on_screen {
            window.set_inner_size(tao::dpi::PhysicalSize::new(saved.w, saved.h));
            window.set_outer_position(PhysicalPosition::new(saved.x, saved.y));
        }
    } else if let Some(monitor) = window.current_monitor() {
        let screen = monitor.size();
        let origin = monitor.position();
        // Small laptop screens at 125–150% scaling are narrower than 880×580 logical.
        let scale = monitor.scale_factor();
        let fit_width = (screen.width as f64 / scale * 0.9).max(420.0);
        let fit_height = (screen.height as f64 / scale * 0.85).max(520.0);
        if fit_width < 880.0 || fit_height < 580.0 {
            window.set_inner_size(LogicalSize::new(fit_width.min(880.0), fit_height.min(580.0)));
        }
        let size = window.outer_size();
        let x = screen.width.saturating_sub(size.width) / 2;
        let y = screen.height.saturating_sub(size.height) / 2;
        window.set_outer_position(PhysicalPosition::new(origin.x + x as i32, origin.y + y as i32));
    }
    window.set_maximized(true);
    let proxy = event_loop.create_proxy();
    let waker = event_loop.create_proxy();
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        let _ = waker.send_event(Action::Wake);
    });
    // The update check runs while the window and WebView2 start.
    let updater = Updater::start(wake.clone());
    let attachments_dir = data.join("attachments");
    let avatars_dir = data.join("avatars");
    let _ = fs::create_dir_all(&attachments_dir);
    let _ = fs::create_dir_all(&avatars_dir);
    let thumb_cache: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::new(Mutex::new(HashMap::new()));
    let thumb_cache_proto = thumb_cache.clone();
    // WebView storage can be recreated after an upgrade. Never replace saved
    // global bindings with JavaScript defaults on a fresh WebView profile.
    let saved_hotkeys = load_hotkeys(&data);
    let view = WebViewBuilder::new_with_web_context(&mut context)
        .with_initialization_script(format!(
            "window.lineupHotkeys = {};",
            serde_json::to_string(&saved_hotkeys)?
        ))
        .with_additional_browser_args(BROWSER_ARGS)
        .with_background_color((11, 11, 12, 255))
        .with_theme(wry::Theme::Dark)
        .with_https_scheme(true)
        .with_default_context_menus(false)
        .with_browser_accelerator_keys(false)
        .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
        .with_navigation_handler(|url| url == VIEW || url == WINDOWS_VIEW)
        .with_custom_protocol("duolink".into(), move |_, request| {
            asset(request.uri().path(), &attachments_dir, &avatars_dir, &thumb_cache_proto)
        })
        .with_ipc_handler(move |request| {
            if matches!(request.uri().to_string().as_str(), VIEW | WINDOWS_VIEW)
                && request.body().len() < 24 * 1024 * 1024
                && let Ok(action) = serde_json::from_str(request.body())
            {
                let _ = proxy.send_event(action);
            }
        })
        .with_url(VIEW)
        .build(&window)
        .context("Не удалось открыть окно Lineup.")?;
    let prefetch_cancel = Arc::new(AtomicBool::new(false));
    let session_active = Arc::new(AtomicBool::new(false));
    prefetch_engines(data.clone(), prefetch_cancel.clone(), session_active.clone());
    // Closing the window keeps Lineup in the tray, so invites still arrive.
    let mut tray_handle = Some(tray(event_loop.create_proxy())?);
    let shower = event_loop.create_proxy();
    crate::platform::on_show_request(move || {
        let _ = shower.send_event(Action::Show);
    });
    let hotkey_shared = Arc::new(GlobalHotkeyShared {
        hotkeys: Mutex::new(saved_hotkeys.unwrap_or_default()),
        in_call: AtomicBool::new(false),
        ptt_enabled: AtomicBool::new(false),
        hwnd: tao::platform::windows::WindowExtWindows::hwnd(&window),
        stop: AtomicBool::new(false),
    });
    spawn_global_hotkey_thread(hotkey_shared.clone(), event_loop.create_proxy());
    let bounds_data = data.clone();
    let mut in_stream_fs = false;
    let mut last_normal_bounds = load_window_bounds(&data);
    let mut app = App::new(
        data,
        wake,
        updater,
        !hidden,
        prefetch_cancel,
        session_active,
        hotkey_shared.clone(),
        thumb_cache,
    )?;
    if hidden {
        set_webview_visible(&view, false);
        memory_level(&view, true);
    } else {
        window.set_visible(true);
        set_webview_visible(&view, true);
    }
    event_loop.run(move |event, _, control| {
        match event {
            WindowEvent::UserEvent(Action::Show) => {
                window.set_visible(true);
                window.set_minimized(false);
                window.set_focus();
                app.window_visible = true;
                app.window_minimized = false;
                app.window_focused = true;
                set_webview_visible(&view, true);
                memory_level(&view, false);
                if let Some(cid) = app.active_chat.clone() {
                    let latest = app.chat.latest_ts(&cid);
                    app.chat.mark_read(&cid, latest);
                    app.sync();
                    app.dirty = true;
                }
                app.flush_ui_if_dirty(&view);
            }
            WindowEvent::UserEvent(Action::WinMinimize) => {
                window.set_minimized(true);
            }
            WindowEvent::UserEvent(Action::WinToggleMax) => {
                window.set_maximized(!window.is_maximized());
            }
            WindowEvent::UserEvent(Action::WinDrag) => {
                let _ = window.drag_window();
            }
            WindowEvent::UserEvent(Action::WinClose) => {
                if let Some(b) = last_normal_bounds {
                    save_window_bounds(&bounds_data, b);
                }
                window.set_visible(false);
                app.window_visible = false;
                app.window_focused = false;
                set_webview_visible(&view, false);
                memory_level(&view, true);
            }
            WindowEvent::UserEvent(Action::SetFullscreen { on }) => {
                in_stream_fs = on;
                // Disable Windows 11 DWM rounded corners & 1px window border while in
                // borderless fullscreen so no hairline gray frame bleeds around the video.
                {
                    use tao::platform::windows::WindowExtWindows;
                    use windows::Win32::Foundation::HWND;
                    use windows::Win32::Graphics::Dwm::{
                        DWMWA_BORDER_COLOR, DWMWA_COLOR_DEFAULT, DWMWA_COLOR_NONE,
                        DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DWMWCP_ROUND,
                        DwmSetWindowAttribute,
                    };
                    let hwnd = HWND(window.hwnd() as *mut _);
                    let corner = if on { DWMWCP_DONOTROUND } else { DWMWCP_ROUND };
                    let border = if on { DWMWA_COLOR_NONE } else { DWMWA_COLOR_DEFAULT };
                    unsafe {
                        let _ = DwmSetWindowAttribute(
                            hwnd,
                            DWMWA_WINDOW_CORNER_PREFERENCE,
                            std::ptr::from_ref(&corner).cast(),
                            std::mem::size_of_val(&corner) as u32,
                        );
                        let _ = DwmSetWindowAttribute(
                            hwnd,
                            DWMWA_BORDER_COLOR,
                            std::ptr::from_ref(&border).cast(),
                            std::mem::size_of_val(&border) as u32,
                        );
                    }
                }
                // The webview fullscreen API only fills the client area, which
                // still shows the window frame and taskbar. Make the native
                // window borderless-fullscreen so a shared stream truly covers
                // the whole screen.
                window.set_fullscreen(if on {
                    Some(tao::window::Fullscreen::Borderless(None))
                } else {
                    None
                });
            }
            WindowEvent::UserEvent(action) => {
                if let Err(error) = app.action(action, &view, &mut tray_handle) {
                    let _ = toast(&view, &error.to_string());
                }
                if app.quit {
                    if let Some(b) = last_normal_bounds {
                        save_window_bounds(&bounds_data, b);
                    }
                    hotkey_shared.stop.store(true, Ordering::Relaxed);
                    window.set_visible(false);
                    app.shutdown();
                    tray_handle.take();
                    *control = ControlFlow::Exit;
                    return;
                }
            }
            WindowEvent::MainEventsCleared => {
                app.poll(&view, &mut tray_handle);
                if app.quit {
                    if let Some(b) = last_normal_bounds {
                        save_window_bounds(&bounds_data, b);
                    }
                    hotkey_shared.stop.store(true, Ordering::Relaxed);
                    window.set_visible(false);
                    app.shutdown();
                    tray_handle.take();
                    *control = ControlFlow::Exit;
                    return;
                }
                if std::mem::take(&mut app.attention) {
                    // An invite or a knock while in the tray: show the window.
                    if !window.is_visible() {
                        window.set_visible(true);
                        app.window_visible = true;
                        app.window_minimized = false;
                        set_webview_visible(&view, true);
                        memory_level(&view, false);
                        app.flush_ui_if_dirty(&view);
                    }
                    window.request_user_attention(Some(UserAttentionType::Critical));
                } else if std::mem::take(&mut app.flash_taskbar) {
                    window.request_user_attention(Some(UserAttentionType::Informational));
                }
                app.announce_if_due(Instant::now());
                app.retry_nickname_if_due(Instant::now());
            }
            WindowEvent::WindowEvent { event: NativeEvent::Focused(focused), .. } => {
                app.window_focused = focused;
                if app.ui_visible() {
                    memory_level(&view, !focused);
                    if focused {
                        app.flush_ui_if_dirty(&view);
                    }
                }
            }
            WindowEvent::WindowEvent { event: NativeEvent::Moved(pos), .. } => {
                if !in_stream_fs && !window.is_minimized() && !window.is_maximized() {
                    let sz = window.inner_size();
                    if sz.width >= 420 && sz.height >= 520 {
                        last_normal_bounds = Some(WindowBounds {
                            x: pos.x,
                            y: pos.y,
                            w: sz.width,
                            h: sz.height,
                            maximized: false,
                        });
                    }
                }
            }
            WindowEvent::WindowEvent { event: NativeEvent::Resized(size), .. } => {
                let minimized = size.width == 0 || size.height == 0 || window.is_minimized();
                if !in_stream_fs && !minimized {
                    let max = window.is_maximized();
                    if max {
                        if let Some(ref mut b) = last_normal_bounds {
                            b.maximized = true;
                        } else if let Ok(pos) = window.outer_position() {
                            last_normal_bounds = Some(WindowBounds {
                                x: pos.x,
                                y: pos.y,
                                w: size.width,
                                h: size.height,
                                maximized: true,
                            });
                        }
                    } else if size.width >= 420 && size.height >= 520 && let Ok(pos) = window.outer_position() {
                        last_normal_bounds = Some(WindowBounds {
                            x: pos.x,
                            y: pos.y,
                            w: size.width,
                            h: size.height,
                            maximized: false,
                        });
                    }
                }
                if minimized != app.window_minimized {
                    app.window_minimized = minimized;
                    if minimized {
                        set_webview_visible(&view, false);
                        memory_level(&view, true);
                    } else if app.window_visible {
                        set_webview_visible(&view, true);
                        memory_level(&view, !app.window_focused);
                        if let Some(cid) = app.active_chat.clone() {
                            let latest = app.chat.latest_ts(&cid);
                            app.chat.mark_read(&cid, latest);
                            app.sync();
                            app.dirty = true;
                        }
                        app.flush_ui_if_dirty(&view);
                    }
                }
            }
            WindowEvent::WindowEvent { event: NativeEvent::CloseRequested, .. } => {
                if let Some(b) = last_normal_bounds {
                    save_window_bounds(&bounds_data, b);
                }
                // The cross hides; "Выйти" in the tray menu exits.
                window.set_visible(false);
                app.window_visible = false;
                app.window_focused = false;
                set_webview_visible(&view, false);
                memory_level(&view, true);
            }
            _ => {}
        }
        app.sync_preview();
        *control = if app.active() {
            let interval = if app.ui_visible() {
                Duration::from_millis(80)
            } else {
                Duration::from_millis(150)
            };
            ControlFlow::WaitUntil(Instant::now() + interval)
        } else {
            app.next_invite_expiry()
                .into_iter()
                .chain(app.next_announce)
                .chain(app.retry_nickname_at)
                .chain((!app.outbox.is_empty()).then_some(app.outbox_next))
                .chain(app.incoming_call.as_ref().map(|ic| ic.expires_at))
                .chain(app.remote_active_calls.values().copied().min())
                .chain(app.voice_presence.values().map(|v| v.expires_at).min())
                .chain(app.typing_map.values().copied().min())
                .min()
                .map_or(ControlFlow::Wait, ControlFlow::WaitUntil)
        };
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_and_shortcuts_share_voice_state() {
        let mut audio = VoiceControls::default();
        assert_eq!(audio.labels(false).0, "Выключить микрофон");
        assert!(audio.apply(&Action::CallToggleMute));
        assert_eq!(audio.labels(false).0, "Включить микрофон");
        assert!(!audio.apply(&Action::CallSetMute { muted: true }));
        assert!(audio.apply(&Action::CallSetDeafen { deafened: true }));
        assert_eq!(audio.labels(true), ("Unmute microphone", "Undeafen"));
        assert!(audio.apply(&Action::CallToggleDeafen));
        assert!(audio.muted && !audio.deafened);
        assert!(audio.apply(&Action::CallSetMute { muted: false }));
        assert!(audio == VoiceControls::default());
    }

    #[test]
    fn modifier_hotkeys_ignore_chords_and_focus_transitions() {
        let mut edge = HotkeyEdge::default();
        let spec = HotkeySpec { code: "ControlLeft".into(), ..Default::default() };
        let mut poll = |held: &[i32], entering| edge.fired(&spec, &|k| held.contains(&k), entering);
        let ctrl = &[0x11, 0xA2];
        assert!(!poll(ctrl, true)); // tabbed out with Ctrl already held
        assert!(!poll(&[], false));
        assert!(!poll(ctrl, false));
        assert!(!poll(&[0x11, 0xA2, 0x43], false)); // copy
        assert!(!poll(ctrl, false));
        assert!(!poll(&[], false));
        assert!(!poll(ctrl, false));
        assert!(!poll(&[0x11, 0xA2, 0x10, 0xA0], false));
        assert!(!poll(&[], false));
        assert!(!poll(ctrl, false));
        assert!(poll(&[], false));
        assert!(!poll(&[], false));
        assert!(!poll(&[0x11, 0xA3], false)); // right Ctrl is distinct
        assert!(!poll(&[], false));
    }

    #[test]
    fn background_bindings_support_modifiers_and_special_keys() {
        for (code, vk, family) in [
            ("ControlLeft", 0xA2, 0x11), ("ControlRight", 0xA3, 0x11),
            ("ShiftLeft", 0xA0, 0x10), ("ShiftRight", 0xA1, 0x10),
            ("AltLeft", 0xA4, 0x12), ("AltRight", 0xA5, 0x12),
            ("MetaLeft", 0x5B, 0x5B), ("MetaRight", 0x5C, 0x5C),
        ] {
            let spec = HotkeySpec { code: code.into(), ..Default::default() };
            assert_eq!(spec.key(), Some(vk));
            assert!(spec.modifiers_match(vk, &|k| k == family || k == vk, false));
        }
        let mut edge = HotkeyEdge::default();
        let keys = HotkeyMap::default();
        let full = |k| [0x11, 0x10, 0x4d].contains(&k);
        assert!(edge.fired(&keys.mute, &full, false));
        assert!(!edge.fired(&keys.mute, &full, false)); // held
        assert!(!edge.fired(&keys.mute, &|k| k == 0x4d, false));
        assert!(!edge.fired(&keys.mute, &full, false)); // modifiers pressed after M
        for code in ["MouseMiddle", "MouseBack", "MouseForward", "Enter", "Backspace",
                     "Delete", "Escape", "NumpadAdd", "NumpadEnter", "F24", "BracketRight"] {
            assert!(code_to_vk(code).is_some(), "{code}");
        }
        assert_eq!(HotkeySpec::default().key(), None);
    }

    #[test]
    fn screen_cursor_preference_round_trips_with_existing_settings() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("prefs.json"), r#"{"sounds":false,"dnd":true}"#).unwrap();
        let old = load_prefs(dir.path());
        assert!(old["showCursor"].as_bool().unwrap_or(true));
        save_prefs(dir.path(), true, false, true, false, "").unwrap();
        let saved = load_prefs(dir.path());
        assert_eq!(saved["showCursor"], false);
        assert_eq!(saved["sounds"], old["sounds"]);
        assert_eq!(saved["dnd"], old["dnd"]);
        let action: Action = serde_json::from_str(
            r#"{"action":"call_start_screen","source_id":"window:2","max_height":1080,"fps":60,"audio":true,"show_cursor":false}"#,
        ).unwrap();
        assert!(matches!(action, Action::CallStartScreen { show_cursor: false, audio: true, .. }));
    }

    #[test]
    fn older_hotkeys_preserve_user_bindings_and_cleared_ptt() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_hotkeys(dir.path()).is_none());
        let keys: HotkeyMap = serde_json::from_str(
            r#"{"mute":{"code":"BracketRight"},"ptt":{"code":""}}"#,
        ).unwrap();
        save_hotkeys(dir.path(), &keys).unwrap();
        let saved = load_hotkeys(dir.path()).unwrap();
        assert_eq!(saved.mute.key(), Some(0xDD));
        assert!(saved.deafen.ctrl && saved.deafen.shift);
        assert_eq!(saved.ptt.key(), None);
        assert_eq!(saved.camera.key(), None);
        assert_eq!(saved.actions().len(), 10);
    }

    #[test]
    fn server_invite_roundtrip_and_validation() {
        let owner_key = [11u8; 32];
        let member_key = [22u8; 32];
        let srv = Server {
            id: "a1b2c3d4e5f6".into(),
            name: "Squad HQ".into(),
            owner: URL_SAFE_NO_PAD.encode(owner_key),
            key: [99u8; 32],
            rev: 3,
            icon_b64: None,
            channels: vec![],
            members: vec![
                ServerMember {
                    pubkey: URL_SAFE_NO_PAD.encode(owner_key),
                    name: "roud".into(),
                },
                ServerMember {
                    pubkey: URL_SAFE_NO_PAD.encode(member_key),
                    name: "alex".into(),
                },
            ],
            created_at: 100,
        };
        let link = encode_server_invite(&srv, &member_key);
        assert!(link.starts_with("lineup://server/"));
        let decoded = decode_server_invite(&link).unwrap();
        assert_eq!(decoded.id, srv.id);
        assert_eq!(decoded.n, "Squad HQ");
        assert_eq!(decoded.o, srv.owner);
        assert_eq!(decoded.k, srv.key_b64());
        assert_eq!(decoded.b.len(), 2);
        assert_eq!(decoded.b[0], URL_SAFE_NO_PAD.encode(member_key));
        assert_eq!(decoded.b[1], URL_SAFE_NO_PAD.encode(owner_key));
        // Also works without the prefix (raw code pasted) and legacy duolink:// links.
        let raw = link.strip_prefix("lineup://server/").unwrap();
        assert_eq!(decode_server_invite(raw).unwrap(), decoded);
        assert_eq!(decode_server_invite(&format!("duolink://server/{raw}")).unwrap(), decoded);
        // Direct voice-channel link preserves `#vc=<channel_id>` target.
        let vc_link = format!("{link}#vc=voice-1");
        let vc_decoded = decode_server_invite(&vc_link).unwrap();
        assert_eq!(vc_decoded.id, srv.id);
        assert_eq!(vc_decoded.vc.as_deref(), Some("voice-1"));
        // Reject garbage
        assert!(decode_server_invite("not-a-valid-invite").is_err());
    }

    #[test]
    fn voice_presence_timer_resists_clock_skew_and_stale_zombies() {
        let now = 1_750_000_000u64;
        // Modern peer sends monotonic elapsed_secs even when its wall clock is 6 hours off.
        assert_eq!(
            resolve_voice_joined_at(now, now - 6 * 3600, Some(120), None, None),
            now - 120
        );
        // Steady-state heartbeat keeps existing joined_at without ±1s jitter.
        assert_eq!(
            resolve_voice_joined_at(now, now - 6 * 3600, Some(122), Some(now - 120), None),
            now - 120
        );
        // Legacy peer with 6h39m zombie/skewed timestamp gets clamped to now.
        assert_eq!(
            resolve_voice_joined_at(now, now - (6 * 3600 + 39 * 60), None, None, None),
            now
        );
        // Legacy peer with future clock gets clamped to now.
        assert_eq!(
            resolve_voice_joined_at(now, now + 3600, None, None, None),
            now
        );
        // We have been in channel for 10 min (600 s); newly appearing peer claiming 6h or 2h
        // must NOT jump our running channel timer backwards.
        assert_eq!(
            resolve_voice_joined_at(now, now - 7200, Some(7200), None, Some((now - 600, 600))),
            now
        );
        // Right when we join a channel (our_elapsed <= 20 s), adopt existing peer's 45-min timer.
        assert_eq!(
            resolve_voice_joined_at(now, now - 2700, Some(2700), None, Some((now - 2, 2))),
            now - 2700
        );
    }

    #[test]
    fn call_seq_allows_simultaneous_voice_presence_and_blocks_post_leave_ghosts() {
        let mut tracker = CallSeqTracker::default();
        let peer = [7u8; 32];
        // VoicePresence (seq 102) arrives 10 ms BEFORE CallJoin (seq 101): CallJoin MUST still pass!
        assert!(tracker.accept_voice_presence(peer, 102, false));
        assert!(tracker.accept_join(peer, 101));
        assert!(tracker.accept_state(peer, 103));
        // Duplicate/older CallState or VoicePresence is dropped.
        assert!(!tracker.accept_state(peer, 103));
        assert!(!tracker.accept_voice_presence(peer, 102, false));
        // Peer leaves with seq 105: older in-flight CallJoin/CallState/VoicePresence(Some) are rejected!
        assert!(tracker.accept_leave(peer, 105));
        assert!(!tracker.accept_join(peer, 104));
        assert!(!tracker.accept_state(peer, 104));
        assert!(!tracker.accept_voice_presence(peer, 104, false));
        // Peer legitimately rejoins with seq 106: accepted cleanly!
        assert!(tracker.accept_join(peer, 106));
        assert!(tracker.accept_voice_presence(peer, 107, false));
    }
}
