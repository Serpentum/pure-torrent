# PureTorrent

Чистый торрент-клиент на Rust: без рекламы, Python, libtorrent и закрытых бинарных библиотек.
Графический интерфейс — `egui`/`eframe`, сетевой runtime — Tokio.

![Platform](https://img.shields.io/badge/platform-Windows-blueviolet?style=flat-square)
![Rust](https://img.shields.io/badge/rust-stable-orange?style=flat-square)
![License](https://img.shields.io/github/license/Serpentum/pure-torrent?style=flat-square)

## Возможности

- добавление `.torrent`-файлов и magnet-ссылок, в том числе drag&drop и аргументы командной строки;
- диалог добавления с выбором папки, последовательным режимом и деревом файлов;
- исключение файлов и целых папок из загрузки; лишние куски не скачиваются;
- загрузка и раздача, докачка и восстановление после перезапуска;
- пауза/возобновление, удаление с файлами или без, перепроверка файлов;
- HTTP(S)- и UDP-трекеры (BEP 15), DHT (BEP 5);
- обмен метаданными `ut_metadata` (BEP 9) для magnet-ссылок;
- MSE-обфускация handshake и RC4-режим;
- лимиты скорости загрузки/отдачи и лимит пиров;
- прогресс, скорости, пиры/сиды, ETA и число узлов DHT;
- тёмный интерфейс и отдельная консольная утилита `pt-headless`.

## Запуск готового приложения

Запустите `PureTorrent.exe` в корне проекта или скачайте свежий релиз со
[страницы релизов](https://github.com/Serpentum/pure-torrent/releases/latest).
Python и другие runtime-зависимости не нужны.

Exe не подписан, поэтому Windows SmartScreen может показать предупреждение при первом запуске.

## Запуск из исходников

Нужен стабильный Rust с поддержкой edition 2024 и Cargo. На Windows рекомендуется MSVC-тулчейн.

```bat
cargo run --release --bin PureTorrent
```

Можно также запустить `run.bat`: он использует Cargo, а при его отсутствии — уже собранный exe.
Файлы и magnet-ссылки можно передать аргументами:

```bat
cargo run --release --bin PureTorrent -- "path\to\file.torrent"
cargo run --release --bin PureTorrent -- "magnet:?xt=urn:btih:..."
```

## Консольный режим

```bat
cargo run --release --bin pt-headless -- --no-dht "path\to\file.torrent" "D:\Downloads"
cargo run --release --bin pt-headless -- --help
```

Доступны `--state-dir`, `--listen-port`, `--no-dht` и `--seconds`.

## Тесты

Все обязательные тесты офлайновые: используются локальные трекер, сид, качалка и DHT-ноды.

```bat
cargo fmt --all -- --check
cargo test --all-targets --locked -- --test-threads=1
```

Сквозной тест движка проверяет `.torrent`, magnet/метаданные, содержимое файлов,
исключение файлов, паузу/возобновление и восстановление состояния.

## Release-сборка

```bat
cargo build --release --bins
```

Результат:

- `target\release\PureTorrent.exe` — графическое приложение;
- `target\release\pt-headless.exe` — консольная утилита.

PyInstaller и отдельный упаковщик не требуются.

## Архитектура

| Файл | Ответственность |
|---|---|
| `src/bcode.rs` | bencode-кодек (BEP 3) |
| `src/torrent.rs` | разбор `.torrent` и magnet, метаданные |
| `src/tracker.rs` | HTTP(S)- и UDP-анонсы |
| `src/dht.rs` | KRPC, DHT-нода, поиск и анонс пиров |
| `src/mse.rs` | DH и RC4 для MSE |
| `src/peer.rs` | peer-wire, BEP 10/9, буферизованное чтение |
| `src/picker.rs` | редкие/последовательные куски, endgame |
| `src/storage.rs` | файлы, проверка SHA-1, состояние кусков |
| `src/engine.rs` | торренты, пиры, трекеры, DHT, снимки и состояние |
| `src/ui.rs` | графический интерфейс |
| `src/main.rs` | запуск GUI и аргументы командной строки |
| `src/bin/pt_headless.rs` | консольная точка входа |

Движок работает в отдельном потоке с Tokio runtime. GUI получает потокобезопасные
снимки и отправляет команды, не ожидая диск или сеть.

## Состояние

`%APPDATA%\PureTorrent\`:

- `settings.json` — настройки;
- `state.json` — список торрентов и выбор файлов;
- `torrents\` — копии `.torrent`;
- `pieces\` — карты готовности кусков.

При первом запуске состояние переносится из старой папки `CleanTorrent`, если она есть.
Формат JSON остаётся совместимым с прежними установками PureTorrent.

## Отладка

`PT_DEBUG=1` включает периодический вывод состояния движка:

```bat
set PT_DEBUG=1&& cargo run --bin PureTorrent
```

## Ограничения

- только v1-торренты; гибридные используются через v1-часть;
- нет uTP и PEX.

## Лицензия

MIT — см. [LICENSE](LICENSE).
