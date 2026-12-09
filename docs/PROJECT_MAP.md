# Карта проекта DuoLink

Технический обзор для быстрого входа в код. Обновляйте при изменении архитектуры.

## Что это

Windows-приложение на Rust (edition 2024), GUI — WebView2 через `wry`/`tao`, фронтенд — ванильный JS без сборщика. Всё, включая HTML/CSS/JS/шрифт/звуки, компилируется в один `DuoLink.exe`.

Две функции в одном приложении:

1. **Кооп/versus через интернет** — хост запускает игру, гость видит экран и играет своим геймпадом. Видео и звук идут напрямую по QUIC, движки — Sunshine и Moonlight.
2. **Свой Discord внутри** — друзья, личные и групповые чаты, голосовые звонки, демонстрация экрана.

## Слои

| Слой | Файлы | Назначение |
|---|---|---|
| Вход | `src/main.rs` | self-install, single instance, `--tray`, `--uninstall`, `--after-update` |
| GUI | `src/gui.rs`, `src/ui/*` | окно, трей, IPC, состояние `App` → `window.duo.applyState()` |
| Лобби | `src/session.rs` | хост/гость, допуск игроков, запуск Sunshine/Moonlight, TLS-канал |
| Туннель | `src/tunnel.rs` | QUIC (`quinn`), STUN, UPnP, hole punching, выбор маршрута, проброс портов |
| Протокол | `src/protocol.rs` | код `DL2-`, X25519/сертификаты, pin по SHA-256, `Request`/`Reply` |
| Медиа | `src/media.rs`, `src/pairing.rs` | Sunshine/Moonlight (скачиваются), спаривание |
| Игровой звук | `src/audio.rs` | WASAPI process loopback → Opus → UDP |
| Друзья | `src/friends.rs` | `me.json` (DPAPI), ник#тег, `DLF-` код, sealed AES-GCM через ntfy |
| Чат | `src/chat.rs` | SQLite `chat.db`, лички и группы, файлы, непрочитанные |
| Голос | `src/voice.rs` | P2P звонки через mesh: Opus, RNNoise, AEC, AGC, PTT, mic test |
| Экран | `src/screenshare.rs` | DXGI/PrintWindow → H.264 (Media Foundation) → WebCodecs |
| Mesh | `src/mesh.rs` | отдельный QUIC между друзьями: чат, голос, экран, файлы |
| Инфраструктура | `src/infra.rs`, `src/update.rs` | ntfy.sh, curl, самообновление с GitHub |
| Платформа | `src/platform.rs`, `src/setup.rs` | DPAPI, Job Objects, display mode, ViGEm, установка, firewall |
| Сервер | `server/` | axum: signal + relay + STUN, SQLite, nginx/systemd, тесты нагрузки |

## Порты

| Порт | Протокол | Назначение |
|---|---|---|
| 48170 | UDP | QUIC-туннель (`ALPN duolink/2`) |
| 48171 | TCP | управляющий канал лобби |
| 48184 | TCP | зарезервирован |
| 48189 | TCP | Sunshine (видео/ввод) |
| 48190 | TCP | Sunshine admin API |
| 48198–48200 | UDP | видео движков |
| 48219 | UDP | игровой звук DuoLink |

Mesh использует эфемерный UDP-порт. Все внешние сервисы — публичные: `ntfy.sh` (сигналинг и почта друзей), публичные STUN, GitHub (обновления и движки).

## Ключевые потоки

**Хост:** `ProcessLock` → `reserve_check` → `HostStream::start` → `Identity::generate` → `HostAudio::start` → `new_token` → `HostTunnel::open` → `Invite` → TLS-сервер на `127.0.0.1:48171` → `PairingWorker`.

**Гость:** `GuestStream` (Moonlight) → `GuestTunnel::connect` → TCP через туннель → TLS с pin → `Request::Join` → замер потерь → `Request::Measured` → `Ready` → запуск Moonlight → `GuestAudio`.

**Код приглашения:** `DL2-` + base64url(`token[16] ‖ fingerprint[32] ‖ count[1] ‖ count×(kind[1] ‖ IPv4[4] ‖ port[2])`), до 12 кандидатов.

**Маршрут:** одновременно проверяются LAN, внешний порт через UPnP и адрес от STUN; побеждает лучший по числу эхо и RTT. Сертификат хоста проверяется по SHA-256 из кода, поэтому MITM невозможен.

**Голос и экран** идут не через игровой туннель, а через `mesh.rs` — отдельное QUIC-соединение между друзьями с собственным X25519-хендшейком.

## Состояние и данные

`%LOCALAPPDATA%\DuoLink` (или `DUOLINK_DATA_DIR`):

- `me.json` — ключ X25519, секрет под DPAPI (`dpapi:`)
- `friends.json` — книга друзей
- `inbox.json` — дедуп почты
- `chat.db` — SQLite: группы, сообщения, непрочитанные
- `attachments/` — вложения в открытом виде
- `prefs.json`, `voice.json` — настройки
- `engines/`, `clients/`, `logs/`, `downloads/`, `setup/`

## Известные ограничения

- Ретранслятор в клиенте выключен: `infra::relay_url()` возвращает пустую строку. За строгим NAT соединения не будет. Сервер для ретрансляции есть в `server/`, но не развёрнут.
- Автобитрейт с перезапуском стрима отключён намеренно с 1.15.20: смена битрейта требует перезапуска Moonlight и рвёт картинку.
- Аккаунтов нет: личность — ключ в `me.json`. Перенос на другой ПК не предусмотрен.
- Истории чата на сервере нет: SQLite локально, офлайн-доставка — через кэш ntfy (~12 ч).
- Голос — P2P-mesh, без SFU; на 16+ участников не рассчитан.
- Демонстрация экрана захватывает экран заново, даже если игровой стрим активен.
- Оверлея поверх игры нет.
- Mesh-аутентификация на статических ключах без forward secrecy.
- Туннель только IPv4 (`SocketAddrV4`).

## Правила разработки

- Проверка компиляции: `cargo check --message-format=short`. Тесты: `cargo test`.
- Строки интерфейса — по-русски, идентификаторы и комментарии — по-английски.
- Платформенный код помечать `// platform: windows`.
- Новая функциональность — отдельными модулями, существующие файлы трогать только в точках интеграции.
- Пользовательские строки в JS добавлять в `src/ui/i18n.js` (ключ — русская строка).
