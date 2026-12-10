use std::path::PathBuf;
use std::time::{Duration, Instant};

use pure_torrent::engine::{Engine, STATE_SEEDING};

fn usage() {
    eprintln!(
        "Использование: pt-headless [--state-dir DIR] [--listen-port N] [--no-dht] [--seconds N] <файл.torrent | magnet> [папка загрузки]"
    );
}

fn main() {
    let mut state_dir = None;
    let mut listen_port = None;
    let mut enable_dht = true;
    let mut seconds = 0u64;
    let mut positional = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--state-dir" => state_dir = args.next().map(PathBuf::from),
            "--listen-port" => listen_port = args.next().and_then(|v| v.parse().ok()),
            "--no-dht" => enable_dht = false,
            "--seconds" => seconds = args.next().and_then(|v| v.parse().ok()).unwrap_or(0),
            "-h" | "--help" => {
                usage();
                return;
            }
            _ => positional.push(arg),
        }
    }
    if positional.is_empty() {
        usage();
        std::process::exit(2);
    }
    let engine = Engine::new(state_dir).expect("каталог состояния");
    let mut settings = engine.settings();
    if let Some(port) = listen_port {
        settings.listen_port = port;
    }
    settings.enable_dht = enable_dht;
    engine.update_settings(settings);
    let save_path = positional.get(1).map(PathBuf::from);
    let input = &positional[0];
    let hash = if input
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("magnet:?"))
    {
        engine.add_magnet(input, save_path, None)
    } else {
        engine.add_torrent_file(input, save_path, None)
    }
    .expect("добавление торрента");
    engine.start();
    let started = Instant::now();
    loop {
        std::thread::sleep(Duration::from_secs(1));
        if let Some(snapshot) = engine.snapshot().into_iter().find(|s| s.hash == hash) {
            println!(
                "{:11} {:6.2}% ↓ {}/с ↑ {}/с пиры={} {}",
                snapshot.state,
                snapshot.progress * 100.0,
                snapshot.dl,
                snapshot.ul,
                snapshot.peers,
                snapshot.name
            );
            if snapshot.state == STATE_SEEDING && snapshot.progress >= 1.0 {
                break;
            }
            if !snapshot.error.is_empty() {
                eprintln!("{}", snapshot.error);
                engine.stop();
                std::process::exit(1);
            }
        }
        for event in engine.events() {
            eprintln!("{event}");
        }
        if seconds != 0 && started.elapsed() >= Duration::from_secs(seconds) {
            break;
        }
    }
    engine.stop();
}
