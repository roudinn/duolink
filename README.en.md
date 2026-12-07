[Русский](README.md) | **English**

<div align="center">
  <h1>DuoLink</h1>
  <p>Play local co-op and versus games online on Windows.</p>
  <p><strong>Join by code without an account. No built-in caps on FPS or resolution.</strong></p>
  <p>Direct QUIC connection. Hardware AV1, HEVC, or H.264 video and adaptive bitrate.</p>
  <p>
    <img alt="Windows 10 and 11, x64" src="https://img.shields.io/badge/Windows-10%20%2F%2011%20x64-303036?style=flat-square">
    <a href="https://github.com/roudinn/duolink/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/roudinn/duolink?style=flat-square&amp;color=303036"></a>
    <img alt="Rust 1.88+" src="https://img.shields.io/badge/Rust-1.88%2B-303036?style=flat-square">
    <a href="LICENSE"><img alt="MIT License" src="https://img.shields.io/badge/License-MIT-303036?style=flat-square"></a>
  </p>
  <h3><a href="https://github.com/roudinn/duolink/releases/latest/download/DuoLink.exe">Download DuoLink for Windows</a></h3>
  <p><strong><a href="https://pay.cloudtips.ru/p/2d792cfa">Support DuoLink</a></strong></p>
  <p><a href="https://roudinn.github.io/duolink/en.html">Official DuoLink website</a></p>
  <p><a href="https://github.com/roudinn/duolink/releases/latest">Portable build and release notes</a></p>
  <img src="docs/preview.en.png" width="1000" alt="DuoLink lobby with a guest and the join-by-code form">
</div>

## What you can play

Play local multiplayer games online with up to 4 players, including split-screen games, fighting games, and emulators that support multiple controllers. DuoLink streams the host's game and audio, and each guest joins with a separate gamepad.

## How DuoLink compares

<table>
  <tr>
    <td>Feature</td>
    <td><strong>DuoLink</strong></td>
    <td>Parsec</td>
    <td>Steam Remote Play Together</td>
  </tr>
  <tr>
    <td>Play without an account on either side</td>
    <td><strong>Yes, with a session code</strong></td>
    <td>No</td>
    <td>No, the host needs Steam</td>
  </tr>
  <tr>
    <td>Non-Steam games and emulators</td>
    <td><strong>Yes</strong></td>
    <td>Yes</td>
    <td>Games with Remote Play Together support</td>
  </tr>
  <tr>
    <td>FPS and resolution caps</td>
    <td><strong>No built-in caps</strong></td>
    <td>Limited</td>
    <td>Limited</td>
  </tr>
  <tr>
    <td>Play without a VPN or manual port forwarding</td>
    <td><strong>Yes, if direct UDP works</strong></td>
    <td>Yes, if direct UDP works</td>
    <td>Yes</td>
  </tr>
</table>

## First session

1. Download and run `DuoLink.exe` on both PCs.
2. Start the game on the host and select **Create session**.
3. Send the code to your friend. They select **Connect**, and the host selects **Allow**. Add the second player in the game.

> [!IMPORTANT]
> DuoLink needs WebView2. If it is missing, DuoLink offers to open [Microsoft's download page](https://developer.microsoft.com/microsoft-edge/webview2/#download). On first launch DuoLink automatically downloads pinned, SHA-256-verified builds of Sunshine and Moonlight, and on the first host session Windows may prompt to install ViGEmBus (needed for guest gamepads).

The main download is the installer. Extract the ZIP with `portable` in its name to run DuoLink from its own folder.

> [!WARNING]
> The release EXE is unsigned, so Windows may show a SmartScreen warning. DuoLink’s source is public. With the [build prerequisites](docs/SELF_HOSTING.md#windows-клиент) installed, run `cargo build --release --locked` to build it yourself.
>
> Compare `Get-FileHash .\DuoLink.exe -Algorithm SHA256` with `SHA256SUMS.txt` in the release assets. If Defender quarantines a file, check the detection name in Protection history and [submit the file to Microsoft for analysis](https://www.microsoft.com/en-us/wdsi/filesubmission).

## FAQ

<details>
<summary>Does my friend need a copy of the game?</summary>

The host's copy is enough. The guest needs DuoLink and a gamepad to play as a second player.

</details>

<details>
<summary>Can I join without a gamepad?</summary>

Yes, as a spectator. XInput games can see up to four controllers, including the host's. If the game supports controller changes during play, one guest can free a slot for another while staying in the stream.

</details>

<details>
<summary>What if both networks have strict NAT?</summary>

DuoLink connects directly. If the connection fails, try switching hosts. A public IPv4 address on either side or an open UDP port on the router can help. The release has no built-in relay, though you can run an optional [self-hosted relay (Russian)](docs/SELF_HOSTING.md#свой-ретранслятор).

</details>

<details>
<summary>How do I invite a friend without copying a session code each time?</summary>

Open **Friends**, save a nickname and add your friend by their nickname and tag or the friend code in Settings. Once they accept, use **Invite**.

</details>

## Documentation

[Architecture and networking (Russian)](docs/ARCHITECTURE.md) · [Privacy (Russian)](docs/PRIVACY.md) · [Build and self-hosting (Russian)](docs/SELF_HOSTING.md) · [Report a bug](https://github.com/roudinn/duolink/issues/new?template=bug_report.yml)
