use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Write},
    net::SocketAddrV4,
    path::Path,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::os::windows::process::CommandExt;
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

use crate::platform::{run_tool, system_tool};

pub(crate) fn relay_url() -> String {
    // No relay server is deployed; direct P2P is the only path. Return an
    // empty string so callers skip the relay entirely. A custom relay can
    // still be injected via DUOLINK_RELAY_URL.
    if let Ok(url) = std::env::var("DUOLINK_RELAY_URL")
        && url.starts_with("wss://")
    {
        return url;
    }
    String::new()
}

// Signalling runs on public ntfy instances, reachable without our own server.
// Messages are already sealed (AES-256-GCM), so a public topic leaks nothing.
// Every topic is a 32-hex hash, so it is hard to guess and effectively private.
//
// A single instance has a hard quota (ntfy.sh allows 250 messages per day per
// IP), and every DuoLink user behind the same NAT shares it. Friends and calls
// must not die because one service said no, so the client races several public
// instances and uses whichever is healthy.
const ORIGINS: [&str; 4] = [
    "https://ntfy.sh",
    "https://ntfy.envs.net",
    "https://ntfy.adminforge.de",
    "https://ntfy.mzte.de",
];
// STUN uses public servers only (Google, Cloudflare); no private VPS.
pub(crate) const STUN: [SocketAddrV4; 2] = [
    SocketAddrV4::new(std::net::Ipv4Addr::new(142, 250, 74, 14), 19302),
    SocketAddrV4::new(std::net::Ipv4Addr::new(162, 159, 192, 9), 3478),
];

static CLOUD_URL: Mutex<Option<String>> = Mutex::new(None);

fn normalize_cloud_url(raw: &str) -> Option<String> {
    let url = raw.trim().trim_end_matches('/');
    if url.starts_with("https://") || url.starts_with("http://") {
        Some(url.to_owned())
    } else {
        None
    }
}

pub(crate) fn set_cloud_url(url: Option<String>) {
    let clean = url.as_deref().and_then(normalize_cloud_url);
    *CLOUD_URL.lock().unwrap_or_else(|e| e.into_inner()) = clean;
}

/// Default always-on zero-knowledge DuoLink Cloud node (Cloudflare Workers + D1 + Durable Objects).
/// Direct P2P QUIC is always Priority #1; this node provides permanent offline sync, 50ms WS push,
/// and E2E-encrypted voice/control fallback when direct UDP is blocked.
pub(crate) const DEFAULT_CLOUD_URL: &str = "https://cloud.kvalo.ru";

/// Configured always-on DuoLink Cloud URL (user setting > DUOLINK_CLOUD_URL env > built-in default).
pub(crate) fn cloud_url() -> Option<String> {
    if let Some(url) = CLOUD_URL.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        return Some(url);
    }
    if let Ok(url) = std::env::var("DUOLINK_CLOUD_URL")
        && let Some(clean) = normalize_cloud_url(&url)
    {
        return Some(clean);
    }
    option_env!("DUOLINK_CLOUD_URL")
        .and_then(normalize_cloud_url)
        .or_else(|| normalize_cloud_url(DEFAULT_CLOUD_URL))
}

pub(crate) fn cloud_ws_url(base: &str, my_pubkey_b64: &str) -> Option<String> {
    let clean = normalize_cloud_url(base)?;
    let ws_base = if let Some(rest) = clean.strip_prefix("https://") {
        format!("wss://{rest}")
    } else {
        let rest = clean.strip_prefix("http://")?;
        format!("ws://{rest}")
    };
    Some(format!("{ws_base}/ws?id={my_pubkey_b64}"))
}

fn curl_for(origin: &str) -> Result<Command> {
    let mut command = Command::new(system_tool("curl.exe")?);
    let proto = if origin.starts_with("http://") { "=http,https" } else { "=https" };
    command.args(["-q", "--silent", "--proto", proto])
        .creation_flags(CREATE_NO_WINDOW);
    Ok(command)
}

fn curl() -> Result<Command> {
    curl_for("https://")
}

/// Public signalling origins (used directly or as fallback behind DuoLink Cloud).
/// `DUOLINK_SIGNAL_URL` replaces the public list with a self-hosted instance.
fn public_origins() -> Vec<String> {
    if let Ok(url) = std::env::var("DUOLINK_SIGNAL_URL") {
        let url = url.trim().trim_end_matches('/').to_owned();
        if url.starts_with("https://") || url.starts_with("http://") {
            return vec![url];
        }
    }
    ORIGINS.iter().map(|origin| (*origin).to_owned()).collect()
}

/// Instances that answered "too many requests"; skipped for a while so the
/// client does not waste a round trip on them for every message.
static BLOCKED: Mutex<Vec<(String, Instant)>> = Mutex::new(Vec::new());
const BLOCKED_FOR: Duration = Duration::from_secs(30 * 60);

fn is_blocked(origin: &str) -> bool {
    let mut blocked = BLOCKED.lock().unwrap_or_else(|e| e.into_inner());
    blocked.retain(|(_, until)| *until > Instant::now());
    blocked.iter().any(|(url, _)| url == origin)
}

fn block(origin: &str) {
    let mut blocked = BLOCKED.lock().unwrap_or_else(|e| e.into_inner());
    blocked.retain(|(url, _)| url != origin);
    blocked.push((origin.to_owned(), Instant::now() + BLOCKED_FOR));
}

/// ntfy's free tier allows 250 messages per day per IP; keep a margin so normal
/// invites and friend requests still work after a burst.
const DAILY_POST_LIMIT: u32 = 180;
/// Never send two signalling messages closer than this.
const MIN_POST_GAP: Duration = Duration::from_millis(300);

struct PostBudget {
    sent_today: u32,
    day_start: Instant,
    last: Option<Instant>,
}

impl PostBudget {
    fn new() -> Self {
        Self { sent_today: 0, day_start: Instant::now(), last: None }
    }

    fn prune(&mut self) {
        if self.day_start.elapsed() >= Duration::from_secs(24 * 3600) {
            self.sent_today = 0;
            self.day_start = Instant::now();
        }
    }
}

static POST_BUDGET: Mutex<Option<PostBudget>> = Mutex::new(None);

fn signal_curl(origin: &str, direct: bool) -> Result<Command> {
    let mut command = curl_for(origin)?;
    command.args(["--connect-timeout", "3"]);
    if direct {
        command.args(["--noproxy", "*"]);
        if let Some(phys_ip) = crate::tunnel::direct_bypass_ip() {
            command.args(["--interface", &phys_ip.to_string()]);
        }
    }
    Ok(command)
}

#[derive(Deserialize)]
pub(crate) struct SignalEvent {
    #[serde(default)]
    pub event: String,
    pub topic: String,
    pub time: u64,
    #[serde(default)]
    pub message: String,
    #[serde(skip)]
    pub stale: bool,
}

pub(crate) fn post(topic: &str, body: &str, timeout: &str) -> Result<u16> {
    // 1. If a dedicated DuoLink Cloud node is configured, write to its permanent D1
    //    database first (zero 250/day ntfy cap + instant 50ms WebSocket push).
    if let Some(cloud) = cloud_url()
        && let Ok(status) = post_to(&cloud, topic, body, timeout)
        && (200..300).contains(&status)
    {
        // Best-effort background mirror to a public ntfy origin for peers without the
        // cloud URL configured yet (only when plenty of daily ntfy budget remains).
        let can_mirror = {
            let mut guard = POST_BUDGET.lock().unwrap_or_else(|e| e.into_inner());
            let budget = guard.get_or_insert_with(PostBudget::new);
            budget.prune();
            if budget.sent_today < DAILY_POST_LIMIT.saturating_sub(40) {
                budget.sent_today = budget.sent_today.saturating_add(1);
                true
            } else {
                false
            }
        };
        if can_mirror {
            let topic_bg = topic.to_owned();
            let body_bg = body.to_owned();
            let timeout_bg = timeout.to_owned();
            thread::spawn(move || {
                for origin in public_origins() {
                    if is_blocked(&origin) {
                        continue;
                    }
                    match post_to(&origin, &topic_bg, &body_bg, &timeout_bg) {
                        Ok(s) if (200..300).contains(&s) => break,
                        Ok(429) => block(&origin),
                        _ => {}
                    }
                }
            });
        }
        return Ok(status);
    }

    // 2. Fallback to public ntfy mirrors with local token-bucket rate protection.
    let sleep_for = {
        let mut guard = POST_BUDGET.lock().unwrap_or_else(|e| e.into_inner());
        let budget = guard.get_or_insert_with(PostBudget::new);
        budget.prune();
        if budget.sent_today >= DAILY_POST_LIMIT {
            anyhow::bail!("Лимит отправки исчерпан на сегодня. Попробуйте позже.");
        }
        let now = Instant::now();
        let next_slot = budget
            .last
            .map_or(now, |last| (last + MIN_POST_GAP).max(now));
        budget.last = Some(next_slot);
        budget.sent_today = budget.sent_today.saturating_add(1);
        next_slot.saturating_duration_since(now)
    };
    if !sleep_for.is_zero() {
        thread::sleep(sleep_for);
    }
    let mut blocked_by_limit = false;
    let mut last_error: Option<anyhow::Error> = None;
    for origin in public_origins() {
        if is_blocked(&origin) {
            blocked_by_limit = true;
            continue;
        }
        match post_to(&origin, topic, body, timeout) {
            Ok(status) if (200..300).contains(&status) => return Ok(status),
            Ok(429) => {
                block(&origin);
                blocked_by_limit = true;
            }
            Ok(status) => return Ok(status),
            Err(error) => last_error = Some(error),
        }
    }
    if blocked_by_limit {
        anyhow::bail!("Лимит отправки исчерпан на всех публичных серверах. Попробуйте позже.");
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("Нет связи с сигнальным сервером.")))
}

fn post_to(origin: &str, topic: &str, body: &str, timeout: &str) -> Result<u16> {
    let run = |direct: bool| -> Result<u16> {
        let mut child = signal_curl(origin, direct)?
            .args(["--max-time", timeout, "--data-binary", "@-",
                "--output", "NUL", "--write-out", "%{http_code}"])
            .arg(format!("{origin}/{topic}"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let written = child.stdin.take().is_some_and(|mut stdin| stdin.write_all(body.as_bytes()).is_ok());
        let output = child.wait_with_output()?;
        let status = String::from_utf8_lossy(&output.stdout).trim().parse().unwrap_or(0);
        // curl can receive a success status before the response finishes.
        if (!written || !output.status.success()) && (200..300).contains(&status) {
            return Ok(0);
        }
        if status == 0 {
            anyhow::bail!("curl {}", output.status.code().unwrap_or(-1));
        }
        Ok(status)
    };
    run(true).or_else(|_| run(false))
}

pub(crate) fn post_custom(origin: &str, topic: &str, body: &str, timeout: &str) -> Result<u16> {
    post_to(origin, topic, body, timeout)
}

pub(crate) fn history_custom(origin: &str, topic: &str, timeout: &str) -> Result<Vec<SignalEvent>> {
    history_from(origin, topic, timeout)
}

pub(crate) fn history(topic: &str, timeout: &str) -> Result<Vec<SignalEvent>> {
    let mut events = Vec::new();
    let mut any_ok = false;
    let mut last_error: Option<anyhow::Error> = None;
    let mut all_origins = Vec::new();
    if let Some(cloud) = cloud_url() {
        all_origins.push(cloud);
    }
    all_origins.extend(public_origins());
    for origin in all_origins {
        match history_from(&origin, topic, timeout) {
            Ok(mut found) => {
                any_ok = true;
                events.append(&mut found);
            }
            Err(error) => last_error = Some(error),
        }
    }
    if any_ok {
        return Ok(events);
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("Нет связи.")))
}

fn history_from(origin: &str, topic: &str, timeout: &str) -> Result<Vec<SignalEvent>> {
    let request = |direct: bool| {
        signal_curl(origin, direct)?
            .args(["--fail", "--max-time", timeout, "--write-out", "\n%{http_code}"])
            .arg(format!("{origin}/{topic}/json?poll=1&since=all"))
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .context("Нет связи.")
    };
    let mut direct = true;
    let mut output = match request(true) {
        Ok(out) if out.status.success() => out,
        _ => {
            direct = false;
            request(false)?
        }
    };
    let (_, status) = history_response(&output.stdout);
    if matches!(status, b"429" | b"503") {
        thread::sleep(Duration::from_millis(400 + u64::from(rand::random::<u8>())));
        output = request(direct)?;
    }
    ensure!(output.status.success(), "Нет связи.");
    let (body, _) = history_response(&output.stdout);
    Ok(String::from_utf8_lossy(body)
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .filter(|event: &SignalEvent| !event.message.is_empty())
        .collect())
}

fn history_response(output: &[u8]) -> (&[u8], &[u8]) {
    match output.iter().rposition(|&byte| byte == b'\n') {
        Some(end) => (&output[..end], &output[end + 1..]),
        None => (output, b""),
    }
}

/// A reconnecting NDJSON subscription, running against every signalling origin
/// so a message posted to any public instance is still received.
pub(crate) struct Subscription {
    children: Arc<Mutex<Vec<Child>>>,
    stop: Arc<AtomicBool>,
}

impl Subscription {
    pub fn start(topic: String, since: u64, receive: impl FnMut(SignalEvent) + Send + 'static) -> Self {
        let children = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let receive = Arc::new(Mutex::new(receive));
        for origin in public_origins() {
            let origin = origin.clone();
            let topic = topic.clone();
            let children = children.clone();
            let stop = stop.clone();
            let receive = receive.clone();
            thread::spawn(move || listen(&origin, &topic, since, children, stop, receive));
        }
        Self { children, stop }
    }
}

fn listen(
    origin: &str,
    topic: &str,
    since: u64,
    children: Arc<Mutex<Vec<Child>>>,
    stop: Arc<AtomicBool>,
    receive: Arc<Mutex<impl FnMut(SignalEvent) + Send + 'static>>,
) {
    let mut cursor = since;
    let mut retry = 1;
    let mut since = since.saturating_sub(1);
    let mut direct = true;
    while !stop.load(Ordering::Relaxed) {
        let spawn = |use_direct: bool| -> Option<Child> {
            signal_curl(origin, use_direct)
                .ok()?
                .args([
                    "--fail", "--no-buffer", "--max-time", "1800",
                    "--keepalive-time", "30",
                    "--speed-limit", "1", "--speed-time", "90",
                ])
                .arg(format!("{origin}/{topic}/json?since={since}"))
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .ok()
        };
        if let Some(mut process) = spawn(direct) {
            let pid = process.id();
            let stdout = process.stdout.take();
            {
                let mut slot = children.lock().unwrap();
                if stop.load(Ordering::Relaxed) {
                    let _ = process.kill();
                    let _ = process.wait();
                    return;
                }
                slot.push(process);
            }
            let mut connected = false;
            let mut open_time = 0u64;
            for line in stdout.into_iter().flat_map(|out| BufReader::new(out).lines().map_while(Result::ok)) {
                connected = true;
                retry = 1;
                if let Ok(mut event) = serde_json::from_str::<SignalEvent>(&line) {
                    if event.time > 0 {
                        cursor = cursor.max(event.time);
                    }
                    if event.event == "open" && event.time > 0 {
                        open_time = event.time;
                    }
                    if event.topic == topic && !event.message.is_empty() && event.event != "keepalive" && event.event != "open" {
                        // Compare against server's own `open` timestamp so skewed Windows clocks
                        // never discard live incoming calls while old backlog knocks stay marked stale.
                        event.stale = open_time > 0
                            && event.time > 0
                            && open_time.saturating_sub(event.time) > 45;
                        (receive.lock().unwrap())(event);
                    }
                    since = cursor.saturating_sub(1);
                }
            }
            let own = {
                let mut slot = children.lock().unwrap();
                slot.iter()
                    .position(|p| p.id() == pid)
                    .map(|idx| slot.swap_remove(idx))
            };
            if let Some(mut p) = own {
                let _ = p.wait();
            }
            if !connected {
                direct = !direct;
            }
            if !connected && !stop.load(Ordering::Relaxed)
                && let Ok(events) = history_from(origin, topic, "4")
            {
                let latest_t = events.iter().map(|e| e.time).max().unwrap_or(0);
                for mut event in events {
                    if event.time > 0 {
                        cursor = cursor.max(event.time);
                    }
                    if event.topic == topic && !event.message.is_empty() {
                        event.stale = latest_t > 0
                            && event.time > 0
                            && latest_t.saturating_sub(event.time) > 45;
                        (receive.lock().unwrap())(event);
                    }
                    since = cursor.saturating_sub(1);
                }
                retry = 15;
            }
        }
        let jitter = rand::random::<u8>() % 30;
        for _ in 0..retry * 10 + u64::from(jitter) {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
        retry = (retry * 2).min(15);
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let mut children = self.children.lock().unwrap();
        for mut process in children.drain(..) {
            let _ = process.kill();
            let _ = process.wait();
        }
    }
}

pub(crate) fn sha256(path: &Path) -> Result<String> {
    let mut sha = Sha256::new();
    std::io::copy(&mut File::open(path)?, &mut sha)?;
    Ok(format!("{:x}", sha.finalize()))
}

pub(crate) fn fetch(
    name: &str,
    origin: &str,
    _mirror: Option<&str>,
    expected: &str,
    target: &Path,
    log: &File,
    check: &impl Fn() -> Result<()>,
) -> Result<()> {
    // No mirror server is deployed: download straight from the source (GitHub),
    // which is reachable without our own infrastructure. A transient failure
    // (flaky Wi-Fi, a reset connection, a truncated body) must not force the
    // user to restart: retry a few times with a short pause before giving up.
    let mut last: Option<anyhow::Error> = None;
    for attempt in 0..3 {
        if attempt > 0 {
            let pause = Duration::from_millis(400 * (attempt as u64) + u64::from(rand::random::<u8>()) % 300);
            std::thread::sleep(pause);
        }
        check()?;
        let _ = fs::remove_file(target);
        let _ = writeln!(&*log, "GET {origin} (attempt {})", attempt + 1);
        let outcome = run_tool(
            curl()?.args(["--fail", "--location", "--show-error", "--proto-redir", "=https",
                "--retry", "2", "--retry-delay", "1", "--retry-all-errors",
                "--connect-timeout", "15", "--max-time", "180", "--output"])
                .arg(target).arg(origin)
                .stdin(Stdio::null()).stdout(Stdio::null()).stderr(log.try_clone()?),
            check,
        );
        check()?;
        if outcome.is_err() {
            last = Some(anyhow::anyhow!("Не удалось скачать {name}. См. журнал."));
            continue;
        }
        if fs::metadata(target).is_ok_and(|meta| meta.len() > 0) && sha256(target)? == expected {
            return Ok(());
        }
        let _ = writeln!(&*log, "SHA-256 mismatch");
        let _ = fs::remove_file(target);
        last = Some(anyhow::anyhow!("Контрольная сумма {name} не совпала."));
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("Не удалось скачать {name}. См. журнал.")))
}
