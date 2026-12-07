//! Discord status ("Rich Presence") over Discord's local pipe.
//!
//! It shows only what the lobby is doing and how many people are in it: no
//! nicknames, no session code. Nothing is sent anywhere but to the Discord
//! app on this PC. Without Discord running it quietly does nothing.

use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::windows::io::AsRawHandle,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};

/// DuoLink's application ID from discord.com/developers. It is public (every
/// player's Discord shows it), not a secret. Empty switches the status off.
pub const APP_ID: &str = "1570522216171446383";

static NONCE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// The player switched the status off: it is cleared.
    Off,
    /// DuoLink is open and nothing is going on.
    Idle,
    /// A lobby the player hosts, `players` of `max` including the host.
    Lobby { players: usize, max: usize },
    /// Playing in someone else's lobby.
    Playing,
}

pub struct Presence {
    tx: Sender<Status>,
    english: Arc<AtomicBool>,
}

impl Presence {
    pub fn start() -> Option<Self> {
        if APP_ID.is_empty() {
            return None;
        }
        let (tx, rx) = mpsc::channel::<Status>();
        let english = Arc::new(AtomicBool::new(false));
        let lang = english.clone();
        thread::Builder::new()
            .name("duolink-presence".into())
            .spawn(move || {
                let started = unix_now();
                run(rx, Duration::from_secs(10), connect, move |file, status| {
                    send(file, &activity(status, started, lang.load(Ordering::Relaxed))).is_ok()
                });
            })
            .ok()?;
        Some(Self { tx, english })
    }

    pub fn set(&self, status: Status) {
        let _ = self.tx.send(status);
    }

    pub fn set_english(&self, en: bool) {
        self.english.store(en, Ordering::Relaxed);
    }
}

fn run<T>(
    rx: Receiver<Status>,
    base_retry: Duration,
    mut connect: impl FnMut() -> Option<T>,
    mut publish: impl FnMut(&mut T, &Status) -> bool,
) {
    let mut wanted = Status::Off;
    let mut shown = None;
    let mut pipe = None;
    let mut wait = base_retry;
    let max_retry = (base_retry * 6).max(Duration::from_secs(60));
    loop {
        let timed_out = match rx.recv_timeout(wait) {
            Ok(status) => {
                wanted = rx.try_iter().last().unwrap_or(status);
                wait = base_retry;
                false
            }
            Err(RecvTimeoutError::Timeout) => true,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        if wanted == Status::Off {
            if let Some(mut pipe) = pipe.take() {
                publish(&mut pipe, &Status::Off);
            }
            shown = None;
            wait = max_retry;
            continue;
        }
        // On periodic timeout when already connected and up to date, re-verify
        // by refreshing only if disconnected; if Discord was absent, back off.
        if shown.as_ref() == Some(&wanted) {
            if timed_out
                && let Some(file) = pipe.as_mut()
                && !publish(file, &wanted)
            {
                pipe = None;
                shown = None;
            }
            continue;
        }
        if pipe.is_none() {
            pipe = connect();
            if pipe.is_none() {
                wait = (wait * 2).min(max_retry);
                continue;
            }
        }
        let Some(file) = pipe.as_mut() else { continue };
        if publish(file, &wanted) {
            shown = Some(wanted.clone());
            wait = max_retry;
        } else {
            pipe = None;
            shown = None;
            wait = (wait * 2).min(max_retry);
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn frame(opcode: u32, payload: &Value) -> Vec<u8> {
    let body = payload.to_string().into_bytes();
    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(&opcode.to_le_bytes());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

/// Waits up to `timeout` for at least `needed` bytes to become readable on a
/// Windows named pipe so a hung Discord client never blocks this thread forever.
// platform: windows
fn wait_pipe_bytes(file: &File, needed: usize, timeout: Duration) -> std::io::Result<()> {
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;
    let deadline = Instant::now() + timeout;
    loop {
        let mut available = 0u32;
        let ok = unsafe {
            PeekNamedPipe(
                file.as_raw_handle(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                &mut available,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        if available as usize >= needed {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// Reads one frame from Discord with a bounded timeout and returns its JSON text.
fn read_frame(file: &mut File) -> std::io::Result<String> {
    wait_pipe_bytes(file, 8, Duration::from_secs(2))?;
    let mut header = [0u8; 8];
    file.read_exact(&mut header)?;
    let length = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
    if length > 64 * 1024 {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    wait_pipe_bytes(file, length, Duration::from_secs(2))?;
    let mut body = vec![0u8; length];
    file.read_exact(&mut body)?;
    Ok(String::from_utf8_lossy(&body).into_owned())
}

fn connect() -> Option<File> {
    (0..10).find_map(|index| {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(format!(r"\\.\pipe\discord-ipc-{index}"))
            .ok()?;
        file.write_all(&frame(0, &json!({ "v": 1, "client_id": APP_ID }))).ok()?;
        read_frame(&mut file).ok()?;
        Some(file)
    })
}

fn activity(status: &Status, started: u64, english: bool) -> Value {
    let body = match (status, english) {
        (Status::Off, _) => None,
        (Status::Idle, false) => Some(json!({
            "details": "В приложении DuoLink",
            "state": "Игра с друзьями по сети",
            "timestamps": { "start": started },
        })),
        (Status::Idle, true) => Some(json!({
            "details": "In DuoLink",
            "state": "Playing local co-op online",
            "timestamps": { "start": started },
        })),
        (Status::Lobby { players, max }, false) => Some(json!({
            "details": "Лобби DuoLink",
            "state": if *players > 1 { "Играют вместе" } else { "Ждёт игроков" },
            "timestamps": { "start": started },
            "party": { "id": "duolink-lobby", "size": [players, max] },
        })),
        (Status::Lobby { players, max }, true) => Some(json!({
            "details": "DuoLink Lobby",
            "state": if *players > 1 { "Playing together" } else { "Waiting for players" },
            "timestamps": { "start": started },
            "party": { "id": "duolink-lobby", "size": [players, max] },
        })),
        (Status::Playing, false) => Some(json!({
            "details": "Играет вместе по DuoLink",
            "timestamps": { "start": started },
        })),
        (Status::Playing, true) => Some(json!({
            "details": "Playing together on DuoLink",
            "timestamps": { "start": started },
        })),
    };
    let seq = NONCE_SEQ.fetch_add(1, Ordering::Relaxed);
    json!({
        "cmd": "SET_ACTIVITY",
        "args": { "pid": std::process::id(), "activity": body },
        "nonce": format!("{started}-{seq}"),
    })
}

fn send(file: &mut File, message: &Value) -> std::io::Result<String> {
    file.write_all(&frame(1, message))?;
    let reply = read_frame(file)?;
    // Discord answers a rejected status with an ERROR event.
    if reply.contains("\"evt\":\"ERROR\"") {
        return Err(std::io::Error::other(reply));
    }
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presence_waits_for_enable_and_clears_on_disable() {
        let (command, rx) = mpsc::channel();
        let (observed, events) = mpsc::channel();
        let task = thread::spawn(move || {
            run(rx, Duration::from_millis(10), || {
                observed.send(None).unwrap();
                Some(())
            }, |_, status| {
                observed.send(Some(status.clone())).unwrap();
                true
            });
        });
        let no_activity = || {
            assert_eq!(events.recv_timeout(Duration::from_millis(100)), Err(RecvTimeoutError::Timeout));
        };
        let next = || events.recv_timeout(Duration::from_secs(1)).unwrap();
        no_activity();
        command.send(Status::Idle).unwrap();
        assert_eq!(next(), None);
        assert_eq!(next(), Some(Status::Idle));
        command.send(Status::Off).unwrap();
        assert_eq!(next(), Some(Status::Off));
        no_activity();
        command.send(Status::Playing).unwrap();
        assert_eq!(next(), None);
        assert_eq!(next(), Some(Status::Playing));
        drop(command);
        task.join().unwrap();
    }

    #[test]
    #[ignore = "needs the Discord desktop app running"]
    fn discord_accepts_the_status() {
        let mut file = connect().expect("Discord is not running or refused DuoLink's application ID");
        let reply = send(&mut file, &activity(&Status::Lobby { players: 2, max: 4 }, unix_now(), false)).unwrap();
        eprintln!("Discord replied: {reply}");
        assert!(reply.contains("SET_ACTIVITY"));
        std::thread::sleep(Duration::from_secs(4));
        send(&mut file, &activity(&Status::Off, 0, false)).unwrap();
    }

    #[test]
    fn frames_are_length_prefixed() {
        let bytes = frame(1, &json!({ "a": 1 }));
        assert_eq!(&bytes[..4], &1u32.to_le_bytes());
        assert_eq!(u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize, bytes.len() - 8);
    }

    #[test]
    fn status_shows_counts_and_never_names() {
        let lobby = activity(&Status::Lobby { players: 3, max: 5 }, 100, false).to_string();
        assert!(lobby.contains("[3,5]") && lobby.contains("Играют вместе"));
        let alone = activity(&Status::Lobby { players: 1, max: 5 }, 100, false).to_string();
        assert!(alone.contains("Ждёт игроков"));
        assert!(activity(&Status::Off, 100, false)["args"]["activity"].is_null());
        assert!(activity(&Status::Idle, 100, false).to_string().contains("В приложении DuoLink"));
        assert!(activity(&Status::Playing, 100, false).to_string().contains("Играет вместе"));
        assert!(activity(&Status::Playing, 100, true).to_string().contains("Playing together"));
    }
}
