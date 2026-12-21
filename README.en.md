[Русский](README.md) | **English**

<div align="center">
  <img src="docs/lineup.svg" width="76" height="76" alt="Lineup">
  <h1>Lineup</h1>
  <p>Lightweight Windows app for voice chat, servers, screen sharing, and online local co-op.</p>
  <p><strong>No accounts or subscriptions. Works without a VPN.</strong></p>
  <p>Hybrid E2E transport (Direct P2P QUIC → 1-hop Peer Relay → Cloud WSS), RNNoise suppression, up to 1080p60 screen sharing with app audio and webcam.</p>
  <p>
    <img alt="Windows 10 and 11, x64" src="https://img.shields.io/badge/Windows-10%20%2F%2011%20x64-303036?style=flat-square">
    <a href="https://github.com/roudinn/duolink/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/roudinn/duolink?style=flat-square&amp;color=22c55e"></a>
    <img alt="Rust 1.88+" src="https://img.shields.io/badge/Rust-1.88%2B-303036?style=flat-square">
    <a href="LICENSE"><img alt="MIT License" src="https://img.shields.io/badge/License-MIT-303036?style=flat-square"></a>
  </p>
  <h3><a href="https://github.com/roudinn/duolink/releases/latest/download/Lineup.exe">Download Lineup 2.0 for Windows</a></h3>
  <p><strong><a href="https://pay.cloudtips.ru/p/2d792cfa">Support the project</a></strong></p>
  <p><a href="https://roudinn.github.io/duolink/en.html">Official Lineup website</a> · <a href="https://github.com/roudinn/duolink/releases/latest">Portable build and release notes</a></p>
</div>

> *DuoLink is now Lineup. Upgrading from 1.x keeps your profile, friends and invite codes.*

## What's in Lineup 2.0

- **Servers & channels** — Servers with text and voice channels, invite links, live presence, and E2E offline message sync.
- **Voice calls** — 1:1 and group voice with low latency, RNNoise suppression, automatic stream audio ducking while speaking, per-user volume/mute controls, and global over-game hotkeys.
- **Screen sharing & webcam** — Share a monitor or a specific window up to 1080p60 with per-app audio capture, live source thumbnails, split-view multi-stream grid, and fullscreen zoom/pan.
- **E2E encrypted chat** — Direct messages, groups, and server channels with local SQLite history, replies, edits, deletes, reactions, images, and avatars.
- **Online local co-op** — Up to 4 players in split-screen games, fighters, and emulators with separate guest gamepads (Sunshine + Moonlight + ViGEmBus, hardware AV1 / HEVC / H.264, no FPS or resolution caps).
- **Works without a VPN** — 3-tier hybrid transport (Direct P2P QUIC → 1-hop E2E Peer Relay → Cloud WSS fallback) plus automatic physical adapter pinning for VPN bypass.

## Quick start

1. Download and run `Lineup.exe`.
2. Pick a nickname — no sign-up, email, or password required.
3. Add friends via `nickname#tag`, create a server, or start a co-op session by code.

> [!IMPORTANT]
> Lineup requires Microsoft Edge WebView2 (if missing, it offers [Microsoft's download page](https://developer.microsoft.com/microsoft-edge/webview2/#download)). For co-op game streaming, pinned SHA-256-verified builds of Sunshine and Moonlight download automatically on first use, and Windows may prompt to install ViGEmBus for guest gamepads.

The download link above provides the self-installing `.exe` with auto-updates. Extract `Lineup-2.0.3-portable.zip` to run from a folder.

> [!WARNING]
> Release binaries are unsigned, so Windows SmartScreen may show a warning. Source code is open — install the [build prerequisites](docs/SELF_HOSTING.md#windows-клиент) and run `cargo build --release --locked` to build yourself.
>
> Verify `Get-FileHash .\Lineup.exe -Algorithm SHA256` against `SHA256SUMS.txt` in the release assets.

## Chat images

Attach a file up to 16 MB, drag it into the chat or paste from the clipboard. Lineup sends the supplied file without re-encoding it. Select the file itself to preserve its original format and metadata. The recipient needs to be online for direct transfers.

Open an image and click **100%** to see it at native resolution. Drag to pan. **Save** copies the original into a folder of your choice.

## Call controls

- Right-click the Lineup tray icon to mute your microphone or deafen. During a call you can also stop sharing and leave the call. Microphone and deafen settings carry over between calls until you quit Lineup.
- Deafening silences other voices and your microphone. A stream you are watching keeps playing with its own volume control. Right-click a participant's card to change their voice volume.
- In **Settings → Hotkeys**, click a binding and press a key or a combination. For Ctrl, Shift or Alt alone, press and release the key. Left and right modifiers are distinct. Hold the assigned button for Push-to-Talk. Middle and side mouse buttons also work.
- Click the same binding again to cancel or use the × button to clear it. Windows reserves some system shortcuts.

## Stream cursor

If your game draws its own pointer, turn off **Show cursor** in the screen sharing dialog. Lineup remembers your choice when you start sharing. This setting controls the system cursor in the outgoing video.

## FAQ

<details>
<summary>Do I need an account or subscription?</summary>

No. Your X25519 identity is generated locally and protected with Windows DPAPI. There are no artificial caps on FPS, resolution, or friends.

</details>

<details>
<summary>Will existing DuoLink 1.x installations update automatically?</summary>

Yes. Release 2.0 ships a backward-compatible update asset so existing DuoLink 1.x users auto-update seamlessly to Lineup 2.0 while keeping all friends, settings, and keys.

</details>

<details>
<summary>Does my friend need a copy of the game for co-op?</summary>

Only the host needs the game. Guests only need Lineup and a gamepad to play (up to 4 XInput controllers, or join as a spectator).

</details>

<details>
<summary>What if both sides have strict NAT or a VPN enabled?</summary>

Lineup pins direct UDP traffic to the physical adapter to bypass VPNs and uses a 3-tier hybrid transport: direct P2P QUIC first, 1-hop E2E peer relay next, and an E2E cloud WSS fallback when direct UDP is blocked.

</details>

## Documentation

[Architecture and networking (Russian)](docs/ARCHITECTURE.md) · [Privacy (Russian)](docs/PRIVACY.md) · [Build and self-hosting (Russian)](docs/SELF_HOSTING.md) · [Report a bug](https://github.com/roudinn/duolink/issues/new?template=bug_report.yml)
