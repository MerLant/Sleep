# Sleep

Голосовой и текстовый чат с демонстрацией экрана. Сервер — один бинарник без внешних зависимостей, клиент — нативный, без WebView. Всё на Rust: Axum, str0m, SQLite, GPUI.

## Запуск

Сервер (HTTP на 8080, медиа на UDP 8081):

```bash
cargo run --release -p sleep-server
```

Клиент:

```bash
cargo run --release -p sleep-desktop
```

Первый зарегистрированный аккаунт становится владельцем, остальным нужен код приглашения (кнопка рядом с адресом сервера).

На macOS удобнее собрать приложение: тогда доступ к микрофону и экрану выдаётся ему, а не терминалу.

```bash
scripts/bundle-macos.sh
```

### Свой сервер в интернете

1. `cp server.example.toml server.toml`, указать `media.public_ips`.
2. Включить `[tls]` или поставить TLS-прокси. По `http://` клиент подключается только к локальным адресам.
3. Открыть TCP-порт API и UDP-порт медиа. Или `docker compose up -d`.

## Устройство

| Крейт | Что делает |
| --- | --- |
| `apps/server` | REST, WebSocket, присутствие, метрики |
| `apps/desktop` | Интерфейс (`app`), сеть (`backend`), голосовая сессия (`voice`) |
| `crates/protocol` | Общие типы клиента и сервера |
| `crates/storage` | Весь SQL; схема в `migrations/` |
| `crates/auth` | Argon2id, токены |
| `crates/media-core` | Настройка str0m, UDP, клиентская сторона WebRTC |
| `crates/media-sfu` | Пересылка кадров между участниками |
| `crates/media-audio` | cpal, RNNoise, Opus, джиттер-буфер |
| `crates/media-video` | H.264: VideoToolbox, OpenH264 |
| `crates/media-capture` | Захват экрана через pinray |
| `crates/ui` | Палитра и элементы интерфейса |

Решения, которые не видны из кода сразу:

- **SDP без коллизий.** Клиент делает единственный offer при входе в канал, все следующие — сервер.
- **Экран по запросу.** SFU шлёт видео только тем, кто открыл просмотр, и начинает с ключевого кадра.
- **Медиа в своём потоке** со своим рантаймом: нагрузка на API не задерживает голос.
- **Матрица BT.601.** Её ждёт шейдер `surface()` в GPUI.

## Состояние стека

| Что | macOS | Windows, Linux |
| --- | --- | --- |
| Кодирование и декодирование | VideoToolbox, аппаратно | OpenH264, программно |
| Показ видео | без копирования (`CVPixelBuffer` → Metal) | через память CPU |
| Захват экрана | через память CPU | через память CPU |

- `gpu-video` работает через Vulkan Video и не поддерживает macOS. Место для него — `crates/media-video/src/software.rs`.
- `pinray` 0.2.9 объявляет нативные GPU-хэндлы, но пока отдаёт кадры только в памяти CPU.
- AV1, TURN и simulcast не реализованы.

Эхоподавление (WebRTC APM) выключено по умолчанию: его сборке нужны `meson` и `ninja`.

```bash
cargo run --release -p sleep-desktop --features aec
```

## Проверка

```bash
cargo test --workspace
```

Скорость видеокодека в 4K:

```bash
cargo test -p sleep-media-video --release -- --ignored --nocapture
```

Собеседник-бот, который гудит и показывает тестовую картинку (токен выдаёт `POST /api/v1/auth/login`):

```bash
cargo run -p sleep-desktop --example bot -- 127.0.0.1:8080 ТОКЕН
```

`SLEEP_PROFILE=имя` запускает клиент с отдельными настройками и аккаунтом, `SLEEP_TOKEN` входит без системной связки ключей.
