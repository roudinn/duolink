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

// Signalling runs on ntfy.sh, a public publish/subscribe service reachable
// without our own server. Messages are already sealed (AES-256-GCM), so a
// public topic leaks nothing. Every topic is a 32-hex hash, so it is hard to
// guess and effectively private.
const ORIGIN: &str = "https://ntfy.sh";
// STUN uses public servers only (Google, Cloudflare); no private VPS.
pub(crate) const STUN: [SocketAddrV4; 2] = [
    SocketAddrV4::new(std::net::Ipv4Addr::new(142, 250, 74, 14), 19302),
    SocketAddrV4::new(std::net::Ipv4Addr::new(162, 159, 192, 9), 3478),
];

fn curl() -> Result<Command> {
    let mut command = Command::new(system_tool("curl.exe")?);
    command.args(["-q", "--silent", "--proto", "=https"])
        .creation_flags(CREATE_NO_WINDOW);
    Ok(command)
}

/// Signalling origin. ntfy.sh by default; `DUOLINK_SIGNAL_URL` points the client
/// at a self-hosted instance when the public service is rate-limited or blocked.
fn origin() -> String {
    std::env::var("DUOLINK_SIGNAL_URL")
        .ok()
        .map(|url| url.trim().trim_end_matches('/').to_owned())
        .filter(|url| url.starts_with("https://") || url.starts_with("http://"))
        .unwrap_or_else(|| ORIGIN.to_owned())
}

fn signal(topic: &str) -> String {
    format!("{}/{topic}", origin())
}

/// ntfy's free tier allows 250 messages per day per IP; keep a margin so normal
/// invites and friend requests still work after a burst.
const DAILY_POST_LIMIT: u32 = 180;
/// Never send two signalling messages closer than this.
const MIN_POST_GAP: Duration = Duration::from_secs(2);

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

fn signal_curl() -> Result<Command> {
    let mut command = curl()?;
    command.args(["--connect-timeout", "3"]);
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
}

pub(crate) fn post(topic: &str, body: &str, timeout: &str) -> Result<u16> {
    // A public ntfy topic allows only 250 messages per day per IP, and the app
    // shares that budget with every other DuoLink user behind the same NAT.
    // A local token bucket stops a retry storm from burning it in minutes.
    {
        let mut guard = POST_BUDGET.lock().unwrap_or_else(|e| e.into_inner());
        let budget = guard.get_or_insert_with(PostBudget::new);
        budget.prune();
        if budget.sent_today >= DAILY_POST_LIMIT {
            anyhow::bail!("Лимит отправки исчерпан на сегодня. Попробуйте позже.");
        }
        if let Some(last) = budget.last {
            let gap = last.elapsed();
            if gap < MIN_POST_GAP {
                thread::sleep(MIN_POST_GAP - gap);
            }
        }
        budget.last = Some(Instant::now());
        budget.sent_today = budget.sent_today.saturating_add(1);
    }
    let mut child = signal_curl()?
        .args(["--max-time", timeout, "--data-binary", "@-",
            "--output", "NUL", "--write-out", "%{http_code}"])
        .arg(signal(topic))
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
}

pub(crate) fn history(topic: &str, timeout: &str) -> Result<Vec<SignalEvent>> {
    let request = || {
        signal_curl()?
            .args(["--fail", "--max-time", timeout, "--write-out", "\n%{http_code}"])
            .arg(format!("{}/json?poll=1&since=all", signal(topic)))
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .context("Нет связи.")
    };
    let mut output = request()?;
    let (_, status) = history_response(&output.stdout);
    if matches!(status, b"429" | b"503") {
        thread::sleep(Duration::from_millis(400 + u64::from(rand::random::<u8>())));
        output = request()?;
    }
    ensure!(output.status.success(), "Нет связи.");
    let (body, _) = history_response(&output.stdout);
    Ok(String::from_utf8_lossy(body).lines()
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

/// A reconnecting NDJSON subscription. Read the boundary second again after a
/// reconnect so two posts in the same second cannot skip one another.
pub(crate) struct Subscription {
    child: Arc<Mutex<Option<Child>>>,
    stop: Arc<AtomicBool>,
}

impl Subscription {
    pub fn start(topic: String, since: u64, mut receive: impl FnMut(SignalEvent) + Send + 'static) -> Self {
        let child = Arc::new(Mutex::new(None::<Child>));
        let stop = Arc::new(AtomicBool::new(false));
        let task_child = child.clone();
        let task_stop = stop.clone();
        thread::spawn(move || {
            let mut cursor = since;
            let mut retry = 1;
            let mut deliver = |event: SignalEvent| {
                // Advance cursor on keepalive ticks too so idle reconnects
                // don't keep re-fetching stale hours-old boundary messages.
                if event.time > 0 {
                    cursor = cursor.max(event.time);
                }
                if event.topic == topic && !event.message.is_empty() && event.event != "keepalive" {
                    receive(event);
                }
                cursor
            };
            let mut since = since.saturating_sub(1);
            while !task_stop.load(Ordering::Relaxed) {
                // ntfy sends keepalive frames every ~45 s: speed-limit 1 for
                // 90 s + TCP keepalive detects dead Wi-Fi / sleep sockets in
                // ~90 s instead of hanging silently for 30 minutes.
                let spawned = signal_curl().and_then(|mut command| Ok(command
                    .args([
                        "--fail", "--no-buffer", "--max-time", "1800",
                        "--keepalive-time", "30",
                        "--speed-limit", "1", "--speed-time", "90",
                    ])
                    .arg(format!("{}/json?since={since}", signal(&topic)))
                    .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?));
                if let Ok(mut process) = spawned {
                    let stdout = process.stdout.take();
                    {
                        let mut slot = task_child.lock().unwrap();
                        if task_stop.load(Ordering::Relaxed) {
                            let _ = process.kill();
                            let _ = process.wait();
                            break;
                        }
                        *slot = Some(process);
                    }
                    let mut connected = false;
                    for line in stdout.into_iter().flat_map(|out| BufReader::new(out).lines().map_while(Result::ok)) {
                        connected = true;
                        retry = 1;
                        if let Ok(event) = serde_json::from_str::<SignalEvent>(&line) {
                            since = deliver(event).saturating_sub(1);
                        }
                    }
                    let process = task_child.lock().unwrap().take();
                    let _ = process.and_then(|mut process| process.wait().ok());
                    if !connected && !task_stop.load(Ordering::Relaxed)
                        && let Ok(events) = history(&topic, "4")
                    {
                        // When streaming is temporarily unavailable, short
                        // HTTPS polls can still receive invitations and mail.
                        for event in events {
                            since = deliver(event).saturating_sub(1);
                        }
                        retry = 15;
                    }
                }
                let jitter = rand::random::<u8>() % 30;
                for _ in 0..retry * 10 + u64::from(jitter) {
                    if task_stop.load(Ordering::Relaxed) { return }
                    thread::sleep(Duration::from_millis(100));
                }
                retry = (retry * 2).min(15);
            }
        });
        Self { child, stop }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(mut process) = self.child.lock().unwrap().take() {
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
