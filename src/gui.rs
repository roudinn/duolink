use std::{
    borrow::Cow,
    collections::HashSet,
    ffi::OsStr,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tao::{
    dpi::{LogicalSize, PhysicalPosition},
    event::{Event as WindowEvent, WindowEvent as NativeEvent},
    event_loop::{ControlFlow, EventLoopBuilder},
    platform::windows::IconExtWindows,
    window::{Icon, Theme, UserAttentionType, WindowBuilder},
};
use wry::{
    NewWindowResponse, WebContext, WebView, WebViewBuilder, WebViewBuilderExtWindows,
    http::Response,
};

use crate::{
    friends::{
        self, Book, DIRECTORY_REFRESH, DIRECTORY_RETRY, INVITE_LIFETIME, Inbox, Incoming, MailHistory, Me, Message,
        Status,
    },
    media::{Form, Preferences},
    platform::{data_dir, open},
    protocol::Invite,
    presence::{Presence, Status as PresenceStatus},
    session::{Event, Player, PlayerState, Session},
    setup,
    update::{self, Updater},
};

const VIEW: &str = "duolink://localhost/index.html";
const WINDOWS_VIEW: &str = "https://duolink.localhost/index.html";
const GRAPHICS: &str = "ms-settings:display-advancedgraphics";
const SUPPORT_URL: &str = "https://pay.cloudtips.ru/p/2d792cfa";
/// An update found this soon after launch installs and restarts on its own.
const AUTO_RESTART: Duration = Duration::from_secs(120);
/// WebView2 without what a local two-screen UI never uses: less memory and no
/// background traffic. The GPU stays on: software drawing made scrolling choppy.
const BROWSER_ARGS: &str = "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection,Translate,\
OptimizationHints,AutofillServerCommunication,MediaRouter,SpareRendererForSitePerProcess \
--disable-background-networking --disable-component-update --disable-default-apps --disable-sync \
--no-first-run --renderer-process-limit=1";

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

struct TrayHandle {
    icon: tray_icon::TrayIcon,
    open: tray_icon::menu::MenuItem,
    quit: tray_icon::menu::MenuItem,
    english: bool,
    last_tooltip: String,
}

impl TrayHandle {
    fn set_language(&mut self, english: bool) {
        if self.english == english {
            return;
        }
        self.english = english;
        self.open.set_text(if english { "Open DuoLink" } else { "Открыть DuoLink" });
        self.quit.set_text(if english { "Quit" } else { "Выйти" });
    }

    fn set_tooltip(&mut self, tooltip: &str) {
        if self.last_tooltip != tooltip {
            self.last_tooltip.clear();
            self.last_tooltip.push_str(tooltip);
            let _ = self.icon.set_tooltip(Some(tooltip));
        }
    }
}

/// The tray icon: click opens the window, the right-click menu opens or exits.
fn tray(proxy: tao::event_loop::EventLoopProxy<Action>) -> Result<TrayHandle> {
    use tray_icon::{
        MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent,
        menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
    };
    let open = MenuItem::new("Открыть DuoLink", true, None);
    let quit = MenuItem::new("Выйти", true, None);
    let menu = Menu::new();
    menu.append_items(&[&open, &PredefinedMenuItem::separator(), &quit])?;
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
        } else if event.id == open_id {
            Action::Show
        } else {
            return;
        };
        let _ = proxy.send_event(action);
    }));
    let icon = TrayIconBuilder::new()
        .with_icon(tray_icon::Icon::from_resource(1, None)?)
        .with_tooltip("DuoLink")
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .build()?;
    Ok(TrayHandle {
        icon,
        open,
        quit,
        english: false,
        last_tooltip: "DuoLink".into(),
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
        "Не удалось прочитать профиль DuoLink ({}).\n\nПричина: {error:#}\n\nПереименовать повреждённый файл в me.json.bak и создать новый профиль?",
        path.display()
    );
    let title = "DuoLink — восстановление профиля";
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
    SetAutostart { on: bool },
    SetLanguage { lang: String },
    /// Tray click, tray menu or a second launch: bring the window back.
    #[serde(skip_deserializing)]
    Show,
    /// Tray menu: really exit.
    #[serde(skip_deserializing)]
    Quit,
}

#[derive(Serialize)]
struct FriendView {
    id: String,
    name: String,
    tag: String,
    status: Status,
    sending: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MeView {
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
            player.state = PlayerState::Starting;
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
    Announced { name: String, published: bool },
    NickPublished { name: String, result: Result<()> },
    Lookup { name: String, input: String, result: Result<[u8; 32]> },
    FriendRequest { key: [u8; 32], new: bool, input: String, result: Result<()> },
    FriendAccepted { key: [u8; 32], input: Option<String>, result: Result<()> },
    InviteSent { key: [u8; 32], at: u64, result: Result<()> },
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
    autostart: bool,
    network: Option<&'static str>,
    me: MeView,
    friends: Vec<FriendView>,
    invitations: Vec<Invitation>,
    host_for: Vec<HostFor>,
    looking_up: bool,
    saving_nick: bool,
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
    #[serde(skip)]
    sending_requests: HashSet<[u8; 32]>,
    #[serde(skip)]
    jobs: (Sender<Job>, Receiver<Job>),
    #[serde(skip)]
    wake: Arc<dyn Fn() + Send + Sync>,
    #[serde(skip)]
    attention: bool,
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
    data: PathBuf,
}

impl App {
    fn new(
        data: PathBuf,
        wake: Arc<dyn Fn() + Send + Sync>,
        updater: Option<Updater>,
        window_visible: bool,
        prefetch_cancel: Arc<AtomicBool>,
        session_active: Arc<AtomicBool>,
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
        let presence = Presence::start();
        let next_announce = identity.chosen.then(Instant::now);
        let mut app = Self {
            host: Pane::default(),
            guest: Pane::default(),
            setup: Pane::default(),
            version: env!("CARGO_PKG_VERSION"),
            update: update::Status::Idle,
            discord: presence.as_ref().map(|_| discord_pref(&data)),
            autostart: crate::platform::autostart_enabled(),
            network: None,
            me: MeView { name: String::new(), tag: String::new(), chosen: false },
            friends: Vec::new(),
            invitations: Vec::new(),
            host_for: Vec::new(),
            looking_up: false,
            saving_nick: false,
            pending_nickname: None,
            retry_nickname_at: None,
            nick_retry_count: 0,
            mail_history: MailHistory::load(&data),
            sending_requests: HashSet::new(),
            identity,
            book,
            inbox: None,
            jobs: mpsc::channel(),
            wake,
            attention: false,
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
            data,
        };
        if app.identity.chosen {
            app.listen();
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
            let published = friends::announce(&name, &key).is_ok();
            let _ = sender.send(Job::Announced { name, published });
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

    /// Mirrors identity and friends into the serialized state.
    fn sync(&mut self) {
        self.me = MeView {
            name: self.identity.name.clone(),
            tag: friends::tag_label(&self.identity.name, &self.identity.public),
            chosen: self.identity.chosen,
        };
        self.friends = self
            .book
            .entries
            .iter()
            .filter_map(|f| {
                let key = f.public()?;
                Some(FriendView {
                    id: f.id(),
                    name: f.name.clone(),
                    tag: friends::tag_label(&f.name, &key),
                    status: f.status.clone(),
                    sending: self.sending_requests.contains(&key),
                })
            })
            .collect();
    }

    fn tell(&self, to: &[u8; 32], message: &Message) {
        if let Ok(envelope) = self.identity.seal(to, message) {
            friends::send(envelope, to);
        }
    }

    fn send(&self, to: [u8; 32], message: &Message, done: impl FnOnce(Result<()>) -> Job + Send + 'static) {
        let envelope = self.identity.seal(&to, message);
        let sender = self.jobs.0.clone();
        let wake = self.wake.clone();
        thread::spawn(move || {
            let _ = sender.send(done(envelope.and_then(|envelope| friends::deliver(&envelope, &to))));
            wake();
        });
    }

    fn friend(&self, id: &str) -> Option<(friends::Friend, [u8; 32])> {
        let friend = self.book.by_id(id)?;
        let key = friend.public()?;
        Some((friend, key))
    }

    fn session_idle(&self) -> bool {
        self.guest.session.is_none() && self.setup.session.is_none() && self.host.session.is_none()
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
        if self.sending_requests.insert(key) {
            self.send(
                key,
                &Message::FriendAccept { name: self.identity.name.clone() },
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

    fn handle_mail(&mut self, view: &WebView, from: [u8; 32], message: Message, time: u64) -> Result<()> {
        let known = self.book.find(&from).cloned();
        let is_friend = known.as_ref().is_some_and(|f| f.status == Status::Friend);
        match message {
            Message::FriendRequest { name } => match known.map(|f| f.status) {
                Some(Status::Friend) | Some(Status::Outgoing) => {
                    // Mutual or repeated request: settle as friends.
                    self.book.set(&from, &name, Status::Friend);
                    self.tell(&from, &Message::FriendAccept { name: self.identity.name.clone() });
                }
                _ => {
                    self.book.set(&from, &name, Status::Incoming);
                    self.attention = true;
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
                self.book.remove(&from);
                self.invitations.retain(|invite| invite.key != from);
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
                    self.attention = true;
                    crate::audio::play_chime();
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
        }
        Ok(())
    }

    fn ui_visible(&self) -> bool {
        self.window_visible && !self.window_minimized
    }

    fn update(&mut self, view: &WebView) -> Result<()> {
        if !self.ui_visible() {
            self.dirty = true;
            return Ok(());
        }
        self.dirty = false;
        self.last_ui_push = Instant::now();
        view.evaluate_script(&format!("window.duo.applyState({});", serde_json::to_string(self)?))?;
        Ok(())
    }

    fn flush_ui_if_dirty(&mut self, view: &WebView) {
        if self.dirty && self.ui_visible() {
            let _ = self.update(view);
        }
    }

    fn tray_tooltip(&self) -> String {
        if self.guest.phase == Phase::Live {
            return if self.english { "DuoLink — In game" } else { "DuoLink — В игре" }.into();
        }
        if matches!(self.host.phase, Phase::Invite | Phase::Live) && !self.host.code.is_empty() {
            let playing = self.host.players.iter().filter(|p| p.state == PlayerState::Playing).count() + 1;
            return if self.english {
                format!("DuoLink — Lobby ({playing})")
            } else {
                format!("DuoLink — Лобби ({playing})")
            };
        }
        "DuoLink".into()
    }

    fn action(&mut self, action: Action, view: &WebView, tray: &mut Option<TrayHandle>) -> Result<()> {
        if !matches!(action, Action::Ready | Action::Wake | Action::Show | Action::SetLanguage { .. }) {
            self.interacted = true;
        }
        match action {
            Action::Ready | Action::Wake | Action::Show => {}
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
                if save_discord_pref(&self.data, on).is_err() {
                    toast(view, "Не удалось сохранить настройку Discord.")?;
                }
            }
            Action::SetAutostart { on } => match crate::platform::set_autostart(on) {
                Ok(()) => self.autostart = on,
                Err(error) => toast(view, &format!("Не удалось изменить автозапуск: {error:#}"))?,
            },
            Action::Quit => self.quit = true,
            Action::HostStart if self.session_idle() => {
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
            Action::GuestStart { code, options } if self.session_idle() => match Invite::decode(&code) {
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
            Action::Paste if self.session_idle() => match clipboard_win::get_clipboard_string() {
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
                if !self.session_idle() {
                    toast(view, "Сначала завершите сессию.")?;
                } else if let Some(updater) = &self.updater {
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
                    self.book.remove(&key);
                    self.invitations.retain(|invite| invite.key != key);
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
                    if self.session_idle() {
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
            Action::AcceptInvite { id, options } if self.session_idle() => {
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
        self.session_active.store(self.active(), Ordering::Relaxed);
        if let (Some(presence), Some(true)) = (&self.presence, self.discord) {
            let status = self.presence_status();
            if self.shown_presence.as_ref() != Some(&status) {
                presence.set(status.clone());
                self.shown_presence = Some(status);
            }
        }
        if let Some(tray) = tray.as_mut() {
            tray.set_tooltip(&self.tray_tooltip());
        }
        let waiting = self.host.waiting();
        let (host_struct, host_latency, host_done) = self.host.poll(true);
        // Someone new knocked: get the host's attention.
        if self.host.waiting() > waiting {
            self.attention = true;
            crate::audio::play_chime();
        }
        let (guest_struct, guest_latency, _) = self.guest.poll(false);
        let (setup_struct, _, setup_done) = self.setup.poll(false);
        let mut structural = host_struct || guest_struct || setup_struct;
        let latency_changed = host_latency || guest_latency;
        let mut friends_dirty = false;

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
        if host_done {
            for target in std::mem::take(&mut self.host_for) {
                if let (Some(at), false) = (target.sent_at, target.joined) {
                    self.tell(&target.key, &Message::InviteCancel { at });
                }
            }
            structural = true;
        }
        let count = self.invitations.len();
        let now = Instant::now();
        self.invitations.retain(|invite| invite.expires_at > now);
        structural |= self.invitations.len() != count;

        let incoming: Vec<Incoming> = self.inbox.as_ref().map(|i| i.messages.try_iter().collect()).unwrap_or_default();
        let mut mail_changed = false;
        for Incoming { time, text } in incoming {
            if let Some((from, message)) = self.identity.open(&text)
                && self.mail_history.remember(time, &text)
            {
                let _ = self.handle_mail(view, from, message, time);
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
                Job::Announced { name, published } => {
                    if name == self.identity.name && self.next_announce.is_none() {
                        let delay = if published { DIRECTORY_REFRESH } else { DIRECTORY_RETRY };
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
                        let _ = clear_friend_input(view, &input);
                    }
                    if self.book.find(&key).is_some_and(|entry| entry.status == Status::Outgoing) {
                        match result {
                            Ok(()) => { let _ = toast(view, "Запрос отправлен."); }
                            Err(error) => {
                                if new {
                                    self.book.remove(&key);
                                }
                                let _ = toast(view, &error.to_string());
                            }
                        }
                    }
                }
                Job::FriendAccepted { key, input, result } => {
                    self.sending_requests.remove(&key);
                    friends_dirty = true;
                    if let (Ok(()), Some(input)) = (&result, input) {
                        let _ = clear_friend_input(view, &input);
                    }
                    if let Some(friend) = self.book.find(&key).filter(|entry| entry.status == Status::Incoming) {
                        match result {
                            Ok(()) => {
                                let name = friend.name.clone();
                                self.book.set(&key, &name, Status::Friend);
                            }
                            Err(error) => {
                                let _ = toast(view, &error.to_string());
                            }
                        }
                    }
                }
                Job::InviteSent { key, at, result } => {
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
            }
            structural = true;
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
    }

    fn shutdown(&mut self) {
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

fn asset(path: &str) -> Response<Cow<'static, [u8]>> {
    let (content_type, body): (&str, &'static [u8]) = match path {
        "/index.html" => ("text/html; charset=utf-8", include_bytes!("ui/index.html")),
        "/style.css" => ("text/css; charset=utf-8", include_bytes!("ui/style.css")),
        "/i18n.js" => ("text/javascript; charset=utf-8", include_bytes!("ui/i18n.js")),
        "/app.js" => ("text/javascript; charset=utf-8", include_bytes!("ui/app.js")),
        "/inter.woff2" => ("font/woff2", include_bytes!("ui/inter.woff2")),
        _ => {
            return Response::builder().status(404).body(Cow::Borrowed(&[][..])).unwrap();
        }
    };
    Response::builder()
        .header("Content-Type", content_type)
        .header("X-Content-Type-Options", "nosniff")
        .body(Cow::Borrowed(body))
        .unwrap()
}

/// Discord status is enabled by default. An explicit setting takes precedence.
fn discord_pref(data: &Path) -> bool {
    fs::read(data.join("prefs.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|value| value["discord"].as_bool())
        .unwrap_or(true)
}

fn save_discord_pref(data: &Path, on: bool) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(data)?;
    serde_json::to_writer(&mut file, &serde_json::json!({ "discord": on }))?;
    file.persist(data.join("prefs.json"))?;
    Ok(())
}

pub fn run(hidden: bool) -> Result<()> {
    let data = data_dir()?;
    fs::create_dir_all(&data)?;
    let mut context = WebContext::new(Some(data.join("interface")));
    let event_loop = EventLoopBuilder::<Action>::with_user_event().build();
    let window = WindowBuilder::new()
        .with_title("DuoLink")
        .with_theme(Some(Theme::Dark))
        .with_window_icon(Icon::from_resource(1, None).ok())
        .with_inner_size(LogicalSize::new(880.0, 580.0))
        .with_min_inner_size(LogicalSize::new(420.0, 520.0))
        .with_visible(false)
        .build(&event_loop)?;
    if let Some(monitor) = window.current_monitor() {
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
    let proxy = event_loop.create_proxy();
    let waker = event_loop.create_proxy();
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        let _ = waker.send_event(Action::Wake);
    });
    // The update check runs while the window and WebView2 start.
    let updater = Updater::start(wake.clone());
    let view = WebViewBuilder::new_with_web_context(&mut context)
        .with_additional_browser_args(BROWSER_ARGS)
        .with_background_color((11, 11, 12, 255))
        .with_theme(wry::Theme::Dark)
        .with_https_scheme(true)
        .with_default_context_menus(false)
        .with_browser_accelerator_keys(false)
        .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
        .with_drag_drop_handler(|_| true)
        .with_navigation_handler(|url| url == VIEW || url == WINDOWS_VIEW)
        .with_custom_protocol("duolink".into(), |_, request| asset(request.uri().path()))
        .with_ipc_handler(move |request| {
            if matches!(request.uri().to_string().as_str(), VIEW | WINDOWS_VIEW)
                && request.body().len() < 4096
                && let Ok(action) = serde_json::from_str(request.body())
            {
                let _ = proxy.send_event(action);
            }
        })
        .with_url(VIEW)
        .build(&window)
        .context("Не удалось открыть окно DuoLink.")?;
    let prefetch_cancel = Arc::new(AtomicBool::new(false));
    let session_active = Arc::new(AtomicBool::new(false));
    prefetch_engines(data.clone(), prefetch_cancel.clone(), session_active.clone());
    // Closing the window keeps DuoLink in the tray, so invites still arrive.
    let mut tray_handle = Some(tray(event_loop.create_proxy())?);
    let shower = event_loop.create_proxy();
    crate::platform::on_show_request(move || {
        let _ = shower.send_event(Action::Show);
    });
    let mut app = App::new(data, wake, updater, !hidden, prefetch_cancel, session_active)?;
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
                app.flush_ui_if_dirty(&view);
            }
            WindowEvent::UserEvent(action) => {
                if let Err(error) = app.action(action, &view, &mut tray_handle) {
                    let _ = toast(&view, &error.to_string());
                }
                if app.quit {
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
            WindowEvent::WindowEvent { event: NativeEvent::Resized(size), .. } => {
                let minimized = size.width == 0 || size.height == 0 || window.is_minimized();
                if minimized != app.window_minimized {
                    app.window_minimized = minimized;
                    if minimized {
                        set_webview_visible(&view, false);
                        memory_level(&view, true);
                    } else if app.window_visible {
                        set_webview_visible(&view, true);
                        memory_level(&view, !app.window_focused);
                        app.flush_ui_if_dirty(&view);
                    }
                }
            }
            WindowEvent::WindowEvent { event: NativeEvent::CloseRequested, .. } => {
                // The cross hides; "Выйти" in the tray menu exits.
                window.set_visible(false);
                app.window_visible = false;
                app.window_focused = false;
                set_webview_visible(&view, false);
                memory_level(&view, true);
            }
            _ => {}
        }
        *control = if app.active() {
            let interval = if app.ui_visible() {
                Duration::from_millis(80)
            } else {
                Duration::from_millis(150)
            };
            ControlFlow::WaitUntil(Instant::now() + interval)
        } else {
            app.next_invite_expiry().into_iter().chain(app.next_announce).chain(app.retry_nickname_at).min()
                .map_or(ControlFlow::Wait, ControlFlow::WaitUntil)
        };
    });
}
