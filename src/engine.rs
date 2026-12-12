//! Движок: торренты, трекеры, DHT и пиры в отдельном потоке Tokio.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use rand::RngExt;
use serde::{Deserialize, Serialize};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::timeout;

use crate::dht::Dht;
use crate::peer::{
    self, ExtensionHandshake, MSG_BITFIELD, MSG_CHOKE, MSG_EXTENDED, MSG_HAVE, MSG_INTERESTED,
    MSG_NOT_INTERESTED, MSG_PIECE, MSG_REQUEST, MSG_UNCHOKE, MetadataMessage, PIPELINE,
    PeerConnection,
};
use crate::picker::{BLOCK_SIZE, Picker};
use crate::storage::{StateStore, Storage, recheck};
use crate::torrent::{TorrentMeta, parse_magnet};
use crate::tracker::{AnnounceStats, Tracker};

pub const TARGET_PEERS: usize = 25;
pub const MAX_PEERS: usize = 60;
pub const CONNECT_BATCH: usize = 6;
pub const UNCHOKE_SLOTS: usize = 4;

pub const STATE_METADATA: &str = "metadata";
pub const STATE_CHECKING: &str = "checking";
pub const STATE_DOWNLOADING: &str = "downloading";
pub const STATE_SEEDING: &str = "seeding";
pub const STATE_PAUSED: &str = "paused";
pub const STATE_STOPPED: &str = "stopped";
pub const STATE_ERROR: &str = "error";

type Hash20 = [u8; 20];

#[derive(Debug, Clone)]
pub struct EngineError(pub String);

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for EngineError {}

impl From<std::io::Error> for EngineError {
    fn from(e: std::io::Error) -> Self {
        Self(e.to_string())
    }
}

pub fn default_state_dir() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(home_dir);
    let new = base.join("PureTorrent");
    let old = base.join("CleanTorrent");
    if !new.exists() && old.exists() {
        let _ = copy_dir_recursive(&old, &new);
    }
    new
}

fn home_dir() -> PathBuf {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn copy_dir_recursive(source: &Path, destination: &Path) -> std::io::Result<()> {
    fs::create_dir_all(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let target = destination.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub download_dir: String,
    pub listen_port: u16,
    pub max_peers: usize,
    pub download_limit_kbs: u64,
    pub upload_limit_kbs: u64,
    pub enable_dht: bool,
    pub encrypt: bool,
    pub pause_on_complete: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            download_dir: home_dir().join("Downloads").to_string_lossy().into_owned(),
            listen_port: 6881,
            max_peers: TARGET_PEERS,
            download_limit_kbs: 0,
            upload_limit_kbs: 0,
            enable_dht: true,
            encrypt: true,
            pause_on_complete: false,
        }
    }
}

impl Settings {
    pub fn load(path: &Path) -> Self {
        fs::read(path)
            .ok()
            .and_then(|data| serde_json::from_slice(&data).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, serde_json::to_string_pretty(self).unwrap())
    }
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub hash: String,
    pub name: String,
    pub state: String,
    pub progress: f64,
    pub size: u64,
    pub total_size: u64,
    pub done: u64,
    pub dl: u64,
    pub ul: u64,
    pub peers: usize,
    pub seeds: usize,
    pub eta: i64,
    pub paused: bool,
    pub sequential: bool,
    pub save_path: String,
    pub error: String,
}

#[derive(Debug, Clone)]
pub struct DebugState {
    pub hash: String,
    pub name: String,
    pub state: String,
    pub addrs: usize,
    pub peers: usize,
    pub tracker_error: String,
}

#[derive(Debug, Clone)]
struct PersistedTorrent {
    hash: String,
    save_path: String,
    sequential: bool,
    paused: bool,
    skip_files: BTreeSet<usize>,
    magnet_uri: Option<String>,
}

#[derive(Debug)]
struct TorrentShared {
    snapshot: Snapshot,
    debug: DebugState,
    persisted: PersistedTorrent,
    uploaded: u64,
    downloaded: u64,
    check_progress: (usize, usize),
}

impl TorrentShared {
    fn new(
        info_hash: &Hash20,
        name: String,
        save_path: String,
        sequential: bool,
        paused: bool,
        skip_files: BTreeSet<usize>,
        magnet_uri: Option<String>,
        state: &str,
    ) -> Self {
        let hash = crate::util::to_hex(info_hash);
        Self {
            snapshot: Snapshot {
                hash: hash.clone(),
                name: name.clone(),
                state: state.into(),
                progress: 0.0,
                size: 0,
                total_size: 0,
                done: 0,
                dl: 0,
                ul: 0,
                peers: 0,
                seeds: 0,
                eta: -1,
                paused,
                sequential,
                save_path: save_path.clone(),
                error: String::new(),
            },
            debug: DebugState {
                hash: hash.clone(),
                name,
                state: state.into(),
                addrs: 0,
                peers: 0,
                tracker_error: String::new(),
            },
            persisted: PersistedTorrent {
                hash,
                save_path,
                sequential,
                paused,
                skip_files,
                magnet_uri,
            },
            uploaded: 0,
            downloaded: 0,
            check_progress: (0, 1),
        }
    }
}

pub struct RateLimiter {
    rate: AtomicUsize,
    inner: tokio::sync::Mutex<RateState>,
}

struct RateState {
    tokens: f64,
    at: Instant,
}

impl RateLimiter {
    fn new() -> Self {
        Self {
            rate: AtomicUsize::new(0),
            inner: tokio::sync::Mutex::new(RateState {
                tokens: 0.0,
                at: Instant::now(),
            }),
        }
    }

    fn set_rate(&self, bytes_per_sec: usize) {
        self.rate.store(bytes_per_sec, Ordering::Relaxed);
        if let Ok(mut state) = self.inner.try_lock() {
            state.tokens = bytes_per_sec as f64;
            state.at = Instant::now();
        }
    }

    pub async fn acquire(&self, n: usize) {
        let rate = self.rate.load(Ordering::Relaxed);
        if rate == 0 {
            return;
        }
        loop {
            let wait = {
                let mut state = self.inner.lock().await;
                let now = Instant::now();
                state.tokens = (state.tokens
                    + now.duration_since(state.at).as_secs_f64() * rate as f64)
                    .min(rate as f64);
                state.at = now;
                if state.tokens >= n as f64 {
                    state.tokens -= n as f64;
                    return;
                }
                Duration::from_secs_f64(((n as f64 - state.tokens) / rate as f64).min(1.0))
            };
            tokio::time::sleep(wait).await;
        }
    }
}

struct RuntimeContext {
    state_dir: PathBuf,
    torrents_dir: PathBuf,
    state_store: Arc<StateStore>,
    settings: Arc<RwLock<Settings>>,
    peer_id: Hash20,
    tracker_key: u32,
    listen_port: Arc<AtomicU16>,
    dht: Option<Dht>,
    upload_limiter: Arc<RateLimiter>,
    download_limiter: Arc<RateLimiter>,
    dht_nodes: Arc<AtomicUsize>,
    events: Arc<Mutex<Vec<String>>>,
}

impl RuntimeContext {
    fn event(&self, message: impl Into<String>) {
        push_event_into(&self.events, message.into());
    }

    fn listen_port(&self) -> u16 {
        self.listen_port.load(Ordering::Relaxed)
    }
}

#[derive(Clone)]
pub struct EngineHandle {
    inner: Arc<EngineInner>,
}

struct EngineInner {
    state_dir: PathBuf,
    torrents_dir: PathBuf,
    state_store: Arc<StateStore>,
    settings: Arc<RwLock<Settings>>,
    peer_id: Hash20,
    tracker_key: u32,
    listen_port: Arc<AtomicU16>,
    command_tx: mpsc::UnboundedSender<EngineCommand>,
    command_rx: Mutex<Option<mpsc::UnboundedReceiver<EngineCommand>>>,
    thread: Mutex<Option<thread::JoinHandle<()>>>,
    started: AtomicBool,
    ready: Arc<AtomicBool>,
    snapshots: Arc<Mutex<Vec<Snapshot>>>,
    totals: Arc<Mutex<(u64, u64)>>,
    events: Arc<Mutex<Vec<String>>>,
    debug: Arc<Mutex<Vec<DebugState>>>,
    dht_nodes: Arc<AtomicUsize>,
}

pub type Engine = EngineHandle;

impl EngineHandle {
    pub fn new(state_dir: Option<PathBuf>) -> Result<Self, EngineError> {
        let state_dir = state_dir.unwrap_or_else(default_state_dir);
        let torrents_dir = state_dir.join("torrents");
        fs::create_dir_all(&torrents_dir)?;
        let state_store = Arc::new(StateStore::new(&state_dir).map_err(|e| EngineError(e.0))?);
        let settings = Arc::new(RwLock::new(Settings::load(
            &state_dir.join("settings.json"),
        )));
        let listen_port = Arc::new(AtomicU16::new(settings.read().unwrap().listen_port));
        let mut random_id = *b"-PT1000-000000000000";
        for byte in &mut random_id[8..] {
            *byte = b'0' + rand::rng().random_range(0..10);
        }
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        Ok(Self {
            inner: Arc::new(EngineInner {
                state_dir,
                torrents_dir,
                state_store,
                settings,
                peer_id: random_id,
                tracker_key: rand::random::<u32>() & 0x7fff_ffff,
                listen_port,
                command_tx,
                command_rx: Mutex::new(Some(command_rx)),
                thread: Mutex::new(None),
                started: AtomicBool::new(false),
                ready: Arc::new(AtomicBool::new(false)),
                snapshots: Arc::new(Mutex::new(Vec::new())),
                totals: Arc::new(Mutex::new((0, 0))),
                events: Arc::new(Mutex::new(Vec::new())),
                debug: Arc::new(Mutex::new(Vec::new())),
                dht_nodes: Arc::new(AtomicUsize::new(0)),
            }),
        })
    }

    pub fn start(&self) {
        if self.inner.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let receiver = self
            .inner
            .command_rx
            .lock()
            .unwrap()
            .take()
            .expect("движок уже запускался");
        let inner = self.inner.clone();
        let handle = thread::Builder::new()
            .name("engine".into())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .thread_name("engine-aio")
                    .build()
                    .expect("Tokio runtime");
                runtime.block_on(engine_main(inner, receiver));
                runtime.shutdown_background();
            })
            .expect("поток движка");
        *self.inner.thread.lock().unwrap() = Some(handle);
    }

    pub fn stop(&self) {
        if !self.inner.started.load(Ordering::SeqCst) {
            return;
        }
        let _ = self.inner.command_tx.send(EngineCommand::Shutdown);
        if let Some(handle) = self.inner.thread.lock().unwrap().take() {
            let _ = handle.join();
        }
        self.inner.ready.store(false, Ordering::Release);
    }

    pub fn stop_with_timeout(&self, wait: Duration) -> bool {
        if !self.inner.started.load(Ordering::SeqCst) {
            return true;
        }
        let _ = self.inner.command_tx.send(EngineCommand::Shutdown);
        let deadline = Instant::now() + wait;
        loop {
            let finished = {
                let thread = self.inner.thread.lock().unwrap();
                thread.as_ref().map_or(true, |handle| handle.is_finished())
            };
            if finished {
                if let Some(handle) = self.inner.thread.lock().unwrap().take() {
                    let _ = handle.join();
                }
                self.inner.ready.store(false, Ordering::Release);
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn is_ready(&self) -> bool {
        self.inner.ready.load(Ordering::Acquire)
    }

    pub fn settings(&self) -> Settings {
        self.inner.settings.read().unwrap().clone()
    }

    pub fn update_settings(&self, settings: Settings) {
        *self.inner.settings.write().unwrap() = settings;
        let _ = self.inner.command_tx.send(EngineCommand::ApplyLimits);
        let _ = self
            .settings()
            .save(&self.inner.state_dir.join("settings.json"));
    }

    pub fn add_torrent_file(
        &self,
        path: impl AsRef<Path>,
        save_path: Option<PathBuf>,
        skip_files: Option<Vec<usize>>,
    ) -> Result<String, EngineError> {
        self.add_torrent_file_with_pause(path, save_path, skip_files, false)
    }

    pub fn add_torrent_file_with_pause(
        &self,
        path: impl AsRef<Path>,
        save_path: Option<PathBuf>,
        skip_files: Option<Vec<usize>>,
        start_paused: bool,
    ) -> Result<String, EngineError> {
        let data = fs::read(path)?;
        let meta = TorrentMeta::from_bytes(&data).map_err(|e| EngineError(e.0))?;
        let hash = meta.info_hash_hex();
        let save_path = save_path
            .unwrap_or_else(|| PathBuf::from(&self.settings().download_dir))
            .to_string_lossy()
            .into_owned();
        let _ = self.inner.command_tx.send(EngineCommand::AddMeta {
            meta: Arc::new(meta),
            save_path,
            start_paused,
            sequential: false,
            magnet_uri: None,
            skip_files,
        });
        Ok(hash)
    }

    pub fn add_magnet(
        &self,
        uri: &str,
        save_path: Option<PathBuf>,
        skip_files: Option<Vec<usize>>,
    ) -> Result<String, EngineError> {
        self.add_magnet_with_pause(uri, save_path, skip_files, false)
    }

    pub fn add_magnet_with_pause(
        &self,
        uri: &str,
        save_path: Option<PathBuf>,
        skip_files: Option<Vec<usize>>,
        start_paused: bool,
    ) -> Result<String, EngineError> {
        let (info_hash, name, trackers) = parse_magnet(uri).map_err(|e| EngineError(e.0))?;
        let info_hash =
            info_hash.ok_or_else(|| EngineError("в magnet-ссылке нет info-hash".into()))?;
        let hash = crate::util::to_hex(&info_hash);
        let save_path = save_path
            .unwrap_or_else(|| PathBuf::from(&self.settings().download_dir))
            .to_string_lossy()
            .into_owned();
        let _ = self.inner.command_tx.send(EngineCommand::AddMagnet {
            info_hash,
            name,
            trackers,
            uri: uri.into(),
            save_path,
            skip_files,
            start_paused,
        });
        Ok(hash)
    }

    pub fn pause(&self, hash: &str) {
        self.command(hash, TorrentCommand::Pause);
    }

    pub fn resume(&self, hash: &str) {
        self.command(hash, TorrentCommand::Resume);
    }

    pub fn set_sequential(&self, hash: &str, on: bool) {
        self.command(hash, TorrentCommand::Sequential(on));
    }

    pub fn force_recheck(&self, hash: &str) {
        self.command(hash, TorrentCommand::Recheck);
    }

    pub fn set_skip_files(&self, hash: &str, files: Vec<usize>) {
        self.command(hash, TorrentCommand::SetSkip(files));
    }

    pub fn remove(&self, hash: &str, delete_files: bool) {
        let _ = self.inner.command_tx.send(EngineCommand::Remove {
            hash: hash.into(),
            delete_files,
        });
    }

    pub fn add_peers(&self, hash: &str, addrs: Vec<SocketAddr>) {
        self.command(hash, TorrentCommand::AddPeers(addrs));
    }

    fn command(&self, hash: &str, command: TorrentCommand) {
        let _ = self.inner.command_tx.send(EngineCommand::Torrent {
            hash: hash.into(),
            command,
        });
    }

    pub fn snapshot(&self) -> Vec<Snapshot> {
        self.inner.snapshots.lock().unwrap().clone()
    }

    pub fn totals(&self) -> (u64, u64) {
        *self.inner.totals.lock().unwrap()
    }

    pub fn events(&self) -> Vec<String> {
        std::mem::take(&mut *self.inner.events.lock().unwrap())
    }

    pub fn debug_states(&self) -> Vec<DebugState> {
        self.inner.debug.lock().unwrap().clone()
    }

    pub fn dht_nodes(&self) -> usize {
        self.inner.dht_nodes.load(Ordering::Relaxed)
    }

    pub fn listen_port(&self) -> u16 {
        self.inner.listen_port.load(Ordering::Relaxed)
    }

    pub fn torrent_file_path(&self, hash: &str) -> Option<PathBuf> {
        let path = self.inner.torrents_dir.join(format!("{hash}.torrent"));
        path.exists().then_some(path)
    }

    pub fn state_dir(&self) -> &Path {
        &self.inner.state_dir
    }
}

enum EngineCommand {
    AddMeta {
        meta: Arc<TorrentMeta>,
        save_path: String,
        start_paused: bool,
        sequential: bool,
        magnet_uri: Option<String>,
        skip_files: Option<Vec<usize>>,
    },
    AddMagnet {
        info_hash: Hash20,
        name: Option<String>,
        trackers: Vec<String>,
        uri: String,
        save_path: String,
        skip_files: Option<Vec<usize>>,
        start_paused: bool,
    },
    Torrent {
        hash: String,
        command: TorrentCommand,
    },
    Remove {
        hash: String,
        delete_files: bool,
    },
    ApplyLimits,
    Wake,
    Shutdown,
}

enum TorrentCommand {
    Pause,
    Resume,
    Sequential(bool),
    SetSkip(Vec<usize>),
    Recheck,
    AddPeers(Vec<SocketAddr>),
    Wake,
    AttachIncoming(PeerConnection, SocketAddr),
    TrackerResult {
        url: String,
        result: Result<Vec<SocketAddr>, String>,
        interval: u64,
    },
    DhtResult(Vec<SocketAddr>),
    Stop {
        delete_files: bool,
        remove_state: bool,
        notify_trackers: bool,
    },
}

#[derive(Clone)]
struct TorrentHandle {
    command: mpsc::UnboundedSender<TorrentCommand>,
    shared: Arc<Mutex<TorrentShared>>,
}

type ActorMap = Arc<Mutex<HashMap<Hash20, TorrentHandle>>>;

async fn engine_main(
    inner: Arc<EngineInner>,
    mut commands: mpsc::UnboundedReceiver<EngineCommand>,
) {
    let requested_port = inner.settings.read().unwrap().listen_port;
    let mut listener = None;
    for offset in 0..10u16 {
        match TcpListener::bind(("0.0.0.0", requested_port.saturating_add(offset))).await {
            Ok(bound) => {
                listener = Some(bound);
                break;
            }
            Err(_) => continue,
        }
    }
    if let Some(listener) = &listener {
        let port = listener
            .local_addr()
            .map(|a| a.port())
            .unwrap_or(requested_port);
        inner.listen_port.store(port, Ordering::Relaxed);
    } else {
        push_event_into(
            &inner.events,
            format!("не удалось занять порт {requested_port}..+9"),
        );
    }
    let dht = if inner.settings.read().unwrap().enable_dht {
        let node = Dht::new(inner.listen_port.load(Ordering::Relaxed));
        match node.start().await {
            Ok(()) => Some(node),
            Err(e) => {
                push_event_into(&inner.events, format!("DHT не запущен: {e}"));
                None
            }
        }
    } else {
        None
    };
    let ctx = Arc::new(RuntimeContext {
        state_dir: inner.state_dir.clone(),
        torrents_dir: inner.torrents_dir.clone(),
        state_store: inner.state_store.clone(),
        settings: inner.settings.clone(),
        peer_id: inner.peer_id,
        tracker_key: inner.tracker_key,
        listen_port: inner.listen_port.clone(),
        dht,
        upload_limiter: Arc::new(RateLimiter::new()),
        download_limiter: Arc::new(RateLimiter::new()),
        dht_nodes: inner.dht_nodes.clone(),
        events: inner.events.clone(),
    });
    apply_limits(&ctx);
    let actors: ActorMap = Arc::new(Mutex::new(HashMap::new()));
    let mut tasks: HashMap<Hash20, JoinHandle<()>> = HashMap::new();
    load_engine_state(&ctx, &actors, &mut tasks).await;
    update_engine_snapshots(&inner, &actors);
    inner.ready.store(true, Ordering::Release);

    let mut tick = tokio::time::interval(Duration::from_millis(500));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_wall = Instant::now();
    let mut save_counter = 0u8;
    loop {
        tokio::select! {
            command = commands.recv() => {
                let Some(command) = command else { break };
                match command {
                    EngineCommand::AddMeta { meta, save_path, start_paused, sequential, magnet_uri, skip_files } => {
                        let hash = meta.info_hash;
                        if let Some(existing) = actors.lock().unwrap().get(&hash).cloned() {
                            if let Some(files) = skip_files {
                                let _ = existing.command.send(TorrentCommand::SetSkip(files));
                                ctx.event(format!("Обновлён выбор файлов: {}", existing.shared.lock().unwrap().snapshot.name));
                            }
                        } else {
                            let _ = fs::write(ctx.torrents_dir.join(format!("{}.torrent", meta.info_hash_hex())), meta.to_torrent_bytes());
                            spawn_actor(ctx.clone(), &actors, &mut tasks, ActorArgs::from_meta(meta, save_path, start_paused, sequential, magnet_uri, skip_files.unwrap_or_default()));
                            save_engine_state(&ctx, &actors);
                        }
                    }
                    EngineCommand::AddMagnet { info_hash, name, trackers, uri, save_path, skip_files, start_paused } => {
                        if let Some(existing) = actors.lock().unwrap().get(&info_hash).cloned() {
                            if let Some(files) = skip_files {
                                let _ = existing.command.send(TorrentCommand::SetSkip(files));
                            }
                        } else {
                            spawn_actor(ctx.clone(), &actors, &mut tasks, ActorArgs::from_magnet(info_hash, name, trackers, uri, save_path, start_paused, skip_files.unwrap_or_default()));
                            save_engine_state(&ctx, &actors);
                        }
                    }
                    EngineCommand::Torrent { hash, command } => {
                        if let Some(hash) = crate::util::from_hex(&hash).and_then(|h| <[u8; 20]>::try_from(h).ok()) {
                            if let Some(actor) = actors.lock().unwrap().get(&hash) {
                                let _ = actor.command.send(command);
                            }
                        }
                    }
                    EngineCommand::Remove { hash, delete_files } => {
                        if let Some(hash) = crate::util::from_hex(&hash).and_then(|h| <[u8; 20]>::try_from(h).ok()) {
                            if let Some(actor) = actors.lock().unwrap().remove(&hash) {
                                let _ = actor.command.send(TorrentCommand::Stop {
                                    delete_files,
                                    remove_state: true,
                                    notify_trackers: true,
                                });
                                tasks.remove(&hash);
                            }
                        }
                        save_engine_state(&ctx, &actors);
                    }
                    EngineCommand::ApplyLimits => apply_limits(&ctx),
                    EngineCommand::Wake => {
                        ctx.event("выход из сна — перезапускаю загрузки");
                        let handles: Vec<TorrentHandle> = actors.lock().unwrap().values().cloned().collect();
                        for actor in handles {
                            let _ = actor.command.send(TorrentCommand::Wake);
                        }
                    }
                    EngineCommand::Shutdown => break,
                }
            }
            accepted = accept_listener(&listener) => {
                if let Ok((stream, addr)) = accepted {
                    spawn_incoming(ctx.clone(), actors.clone(), stream, addr);
                }
            }
            _ = tick.tick() => {
                ctx.dht_nodes.store(ctx.dht.as_ref().map_or(0, Dht::node_count), Ordering::Relaxed);
                update_engine_snapshots(&inner, &actors);
                save_counter += 1;
                if save_counter >= 4 {
                    save_counter = 0;
                    save_engine_state(&ctx, &actors);
                }
                if last_wall.elapsed() > Duration::from_secs(30) {
                    let _ = inner.command_tx.send(EngineCommand::Wake);
                    if let Some(dht) = &ctx.dht {
                        let node = dht.clone();
                        tokio::spawn(async move { let _ = node.lookup(&node.node_id(), false).await; });
                    }
                }
                last_wall = Instant::now();
            }
        }
    }

    save_engine_state(&ctx, &actors);
    let handles: Vec<(Hash20, TorrentHandle)> = actors.lock().unwrap().drain().collect();
    for (_, actor) in &handles {
        let _ = actor.command.send(TorrentCommand::Stop {
            delete_files: false,
            remove_state: false,
            notify_trackers: false,
        });
    }
    let stop_all = async {
        for (_, task) in tasks.drain() {
            let _ = task.await;
        }
    };
    let _ = timeout(Duration::from_secs(2), stop_all).await;
    if let Some(dht) = &ctx.dht {
        dht.stop().await;
    }
    let _ = inner
        .settings
        .read()
        .unwrap()
        .save(&inner.state_dir.join("settings.json"));
    inner.ready.store(false, Ordering::Release);
}

async fn accept_listener(
    listener: &Option<TcpListener>,
) -> std::io::Result<(TcpStream, SocketAddr)> {
    match listener {
        Some(listener) => listener.accept().await,
        None => std::future::pending().await,
    }
}

fn apply_limits(ctx: &RuntimeContext) {
    let settings = ctx.settings.read().unwrap();
    ctx.upload_limiter
        .set_rate(settings.upload_limit_kbs as usize * 1024);
    ctx.download_limiter
        .set_rate(settings.download_limit_kbs as usize * 1024);
}

fn spawn_incoming(ctx: Arc<RuntimeContext>, actors: ActorMap, stream: TcpStream, addr: SocketAddr) {
    tokio::spawn(async move {
        let candidates: Vec<Hash20> = actors
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, actor)| {
                let shared = actor.shared.lock().unwrap();
                !shared.snapshot.paused && shared.snapshot.state != STATE_STOPPED
            })
            .map(|(hash, _)| *hash)
            .collect();
        if candidates.is_empty() {
            return;
        }
        let encrypt = ctx.settings.read().unwrap().encrypt;
        if let Ok((connection, hash)) =
            PeerConnection::incoming(stream, &candidates, &ctx.peer_id, encrypt).await
        {
            let actor = actors.lock().unwrap().get(&hash).cloned();
            if let Some(actor) = actor {
                if actor.shared.lock().unwrap().snapshot.paused {
                    return;
                }
                let _ = actor
                    .command
                    .send(TorrentCommand::AttachIncoming(connection, addr));
            }
        }
    });
}

fn update_engine_snapshots(inner: &EngineInner, actors: &ActorMap) {
    let mut snapshots: Vec<Snapshot> = actors
        .lock()
        .unwrap()
        .values()
        .map(|actor| actor.shared.lock().unwrap().snapshot.clone())
        .collect();
    snapshots.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    let totals = snapshots
        .iter()
        .fold((0, 0), |acc, s| (acc.0 + s.dl, acc.1 + s.ul));
    let debug = actors
        .lock()
        .unwrap()
        .values()
        .map(|actor| actor.shared.lock().unwrap().debug.clone())
        .collect();
    *inner.snapshots.lock().unwrap() = snapshots;
    *inner.totals.lock().unwrap() = totals;
    *inner.debug.lock().unwrap() = debug;
}

fn push_event_into(events: &Mutex<Vec<String>>, message: String) {
    let mut events = events.lock().unwrap();
    events.push(message);
    if events.len() > 50 {
        let drain = events.len() - 50;
        events.drain(..drain);
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct StateEntry {
    hash: String,
    save_path: String,
    #[serde(default)]
    sequential: bool,
    #[serde(default)]
    paused: bool,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    skip_files: BTreeSet<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    torrent_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    magnet: Option<String>,
}

fn save_engine_state(ctx: &RuntimeContext, actors: &ActorMap) {
    let entries: Vec<StateEntry> = actors
        .lock()
        .unwrap()
        .values()
        .map(|actor| {
            let shared = actor.shared.lock().unwrap();
            let p = &shared.persisted;
            let torrent_file = ctx.torrents_dir.join(format!("{}.torrent", p.hash));
            StateEntry {
                hash: p.hash.clone(),
                save_path: p.save_path.clone(),
                sequential: p.sequential,
                paused: p.paused,
                skip_files: p.skip_files.clone(),
                torrent_file: torrent_file
                    .exists()
                    .then(|| format!("torrents/{}.torrent", p.hash)),
                magnet: if torrent_file.exists() {
                    None
                } else {
                    Some(
                        p.magnet_uri
                            .clone()
                            .unwrap_or_else(|| format!("magnet:?xt=urn:btih:{}", p.hash)),
                    )
                },
            }
        })
        .collect();
    let data = serde_json::json!({ "torrents": entries });
    let tmp = ctx.state_dir.join("state.json.tmp");
    if fs::write(&tmp, serde_json::to_string_pretty(&data).unwrap()).is_ok() {
        let destination = ctx.state_dir.join("state.json");
        if destination.exists() {
            let _ = fs::remove_file(&destination);
        }
        let _ = fs::rename(tmp, destination);
    }
}

struct ActorArgs {
    info_hash: Hash20,
    meta: Option<Arc<TorrentMeta>>,
    display_name: Option<String>,
    magnet_trackers: Vec<String>,
    magnet_uri: Option<String>,
    save_path: String,
    sequential: bool,
    start_paused: bool,
    skip_files: BTreeSet<usize>,
}

impl ActorArgs {
    fn from_meta(
        meta: Arc<TorrentMeta>,
        save_path: String,
        start_paused: bool,
        sequential: bool,
        magnet_uri: Option<String>,
        skip_files: Vec<usize>,
    ) -> Self {
        Self {
            info_hash: meta.info_hash,
            meta: Some(meta),
            display_name: None,
            magnet_trackers: Vec::new(),
            magnet_uri,
            save_path,
            sequential,
            start_paused,
            skip_files: skip_files.into_iter().collect(),
        }
    }

    fn from_magnet(
        info_hash: Hash20,
        display_name: Option<String>,
        magnet_trackers: Vec<String>,
        magnet_uri: String,
        save_path: String,
        start_paused: bool,
        skip_files: Vec<usize>,
    ) -> Self {
        Self {
            info_hash,
            meta: None,
            display_name,
            magnet_trackers,
            magnet_uri: Some(magnet_uri),
            save_path,
            sequential: false,
            start_paused,
            skip_files: skip_files.into_iter().collect(),
        }
    }
}

fn spawn_actor(
    ctx: Arc<RuntimeContext>,
    actors: &ActorMap,
    tasks: &mut HashMap<Hash20, JoinHandle<()>>,
    args: ActorArgs,
) {
    let hash = args.info_hash;
    let (command_tx, command_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let actor = TorrentActor::new(
        ctx,
        command_tx.clone(),
        command_rx,
        event_tx,
        event_rx,
        args,
    );
    let shared = actor.shared.clone();
    actors.lock().unwrap().insert(
        hash,
        TorrentHandle {
            command: command_tx,
            shared,
        },
    );
    tasks.insert(hash, tokio::spawn(actor.run()));
}

async fn load_engine_state(
    ctx: &Arc<RuntimeContext>,
    actors: &ActorMap,
    tasks: &mut HashMap<Hash20, JoinHandle<()>>,
) {
    let Ok(data) = fs::read(ctx.state_dir.join("state.json")) else {
        return;
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&data) else {
        return;
    };
    let Some(entries) = value.get("torrents").and_then(serde_json::Value::as_array) else {
        return;
    };
    for entry in entries {
        let result = (|| -> Option<ActorArgs> {
            let hash = entry.get("hash")?.as_str()?;
            let save_path = entry
                .get("save_path")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| ctx.settings.read().unwrap().download_dir.clone());
            let sequential = entry
                .get("sequential")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let paused = entry
                .get("paused")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let skip: BTreeSet<usize> = entry
                .get("skip_files")
                .and_then(serde_json::Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(serde_json::Value::as_u64)
                        .map(|n| n as usize)
                        .collect()
                })
                .unwrap_or_default();
            if let Some(relative) = entry
                .get("torrent_file")
                .and_then(serde_json::Value::as_str)
            {
                let path = ctx.state_dir.join(relative);
                if path.exists() {
                    let meta = TorrentMeta::from_bytes(&fs::read(path).ok()?).ok()?;
                    if meta.info_hash_hex() != hash {
                        return None;
                    }
                    return Some(ActorArgs::from_meta(
                        Arc::new(meta),
                        save_path,
                        paused,
                        sequential,
                        None,
                        skip.into_iter().collect(),
                    ));
                }
            }
            let uri = entry.get("magnet")?.as_str()?;
            let (info_hash, name, trackers) = parse_magnet(uri).ok()?;
            let info_hash = info_hash?;
            if crate::util::to_hex(&info_hash) != hash {
                return None;
            }
            let mut args = ActorArgs::from_magnet(
                info_hash,
                name,
                trackers,
                uri.into(),
                save_path,
                paused,
                skip.into_iter().collect(),
            );
            args.sequential = sequential;
            args.start_paused = paused;
            Some(args)
        })();
        match result {
            Some(args) if !actors.lock().unwrap().contains_key(&args.info_hash) => {
                spawn_actor(ctx.clone(), actors, tasks, args)
            }
            Some(_) => {}
            None => ctx.event("восстановление: битая запись state.json"),
        }
    }
}

enum PeerCommand {
    PostHandshake {
        listen_port: u16,
        metadata_size: Option<usize>,
        bitfield: Option<Vec<u8>>,
    },
    Message(u8, Vec<u8>),
    Request(u32, u32, u32),
    Piece(u32, u32, Vec<u8>),
    Extended(u8, Vec<u8>),
    Interested(bool),
    Choke(bool),
    Stop,
}

enum PeerEvent {
    Ready {
        key: String,
    },
    Closed {
        key: String,
        supported: bool,
    },
    Choke {
        key: String,
        choking: bool,
    },
    Interested {
        key: String,
        interested: bool,
    },
    Have {
        key: String,
        piece: u32,
    },
    Bitfield {
        key: String,
        bitfield: Vec<u8>,
    },
    Request {
        key: String,
        piece: u32,
        begin: u32,
        length: u32,
    },
    Piece {
        key: String,
        piece: u32,
        begin: u32,
        data: Vec<u8>,
    },
    Extensions {
        key: String,
        handshake: ExtensionHandshake,
    },
    Metadata {
        key: String,
        message: MetadataMessage,
    },
    Stats {
        key: String,
        downloaded: u64,
        uploaded: u64,
        dl_rate: u64,
    },
}

struct PeerHandle {
    id: u64,
    key: String,
    addr: SocketAddr,
    outgoing: bool,
    command: mpsc::UnboundedSender<PeerCommand>,
    supported: bool,
    bitfield: Option<Vec<u8>>,
    choking_us: bool,
    interested_in_us: bool,
    we_choke: bool,
    we_interested: bool,
    extensions: ExtensionHandshake,
    outstanding: usize,
    downloaded: u64,
    uploaded: u64,
    dl_rate: u64,
}

impl PeerHandle {
    fn new(
        id: u64,
        addr: SocketAddr,
        outgoing: bool,
        command: mpsc::UnboundedSender<PeerCommand>,
    ) -> Self {
        Self {
            id,
            key: addr.to_string(),
            addr,
            outgoing,
            command,
            supported: false,
            bitfield: None,
            choking_us: true,
            interested_in_us: false,
            we_choke: true,
            we_interested: false,
            extensions: ExtensionHandshake {
                extensions: BTreeMap::new(),
                metadata_size: 0,
            },
            outstanding: 0,
            downloaded: 0,
            uploaded: 0,
            dl_rate: 0,
        }
    }
}

enum PeerStart {
    Outgoing(SocketAddr),
    Incoming(PeerConnection, SocketAddr),
}

fn block_data_len(meta: &TorrentMeta, piece: u32, begin: u32) -> Option<usize> {
    if begin % BLOCK_SIZE != 0 {
        return None;
    }
    let size = meta.piece_size(piece as usize);
    let length = u64::from(BLOCK_SIZE).min(size.checked_sub(u64::from(begin))?);
    (length > 0).then_some(length as usize)
}

struct TorrentActor {
    ctx: Arc<RuntimeContext>,
    shared: Arc<Mutex<TorrentShared>>,
    command_tx: mpsc::UnboundedSender<TorrentCommand>,
    commands: mpsc::UnboundedReceiver<TorrentCommand>,
    peer_event_tx: mpsc::UnboundedSender<PeerEvent>,
    peer_events: mpsc::UnboundedReceiver<PeerEvent>,
    activities: JoinSet<()>,
    peer_tasks: JoinSet<()>,
    info_hash: Hash20,
    hash_hex: String,
    meta: Option<Arc<TorrentMeta>>,
    display_name: Option<String>,
    magnet_trackers: Vec<String>,
    save_path: String,
    sequential: bool,
    skip_files: BTreeSet<usize>,
    wanted_mask: Option<Vec<u8>>,
    wanted_size: u64,
    paused: bool,
    state: String,
    error: String,
    stopping: bool,
    storage: Option<Arc<Storage>>,
    picker: Option<Picker>,
    peers: HashMap<String, PeerHandle>,
    next_peer_id: u64,
    addrs: HashMap<SocketAddr, Instant>,
    addr_retry: Vec<(Instant, SocketAddr)>,
    addr_fails: HashMap<SocketAddr, usize>,
    intervals: HashMap<String, u64>,
    started_once: bool,
    tracker_err: String,
    meta_fetching: bool,
    meta_buf: BTreeMap<u32, Vec<u8>>,
    meta_total: usize,
    meta_peer: Option<String>,
    meta_piece: u32,
    meta_attempts: usize,
    meta_sent_at: Instant,
    downloaded: u64,
    uploaded: u64,
    dl_rate: u64,
    ul_rate: u64,
    last_dl: u64,
    last_ul: u64,
    last_rate_at: Instant,
    state_dirty: bool,
    last_state_save: Instant,
    last_unchoke: Instant,
}

impl TorrentActor {
    fn new(
        ctx: Arc<RuntimeContext>,
        command_tx: mpsc::UnboundedSender<TorrentCommand>,
        commands: mpsc::UnboundedReceiver<TorrentCommand>,
        peer_event_tx: mpsc::UnboundedSender<PeerEvent>,
        peer_events: mpsc::UnboundedReceiver<PeerEvent>,
        args: ActorArgs,
    ) -> Self {
        let state = if args.start_paused {
            STATE_PAUSED
        } else if args.meta.is_some() {
            STATE_CHECKING
        } else {
            STATE_METADATA
        };
        let name = args
            .meta
            .as_ref()
            .map(|m| m.name.clone())
            .or_else(|| args.display_name.clone())
            .unwrap_or_else(|| crate::util::to_hex(&args.info_hash));
        let shared = Arc::new(Mutex::new(TorrentShared::new(
            &args.info_hash,
            name,
            args.save_path.clone(),
            args.sequential,
            args.start_paused,
            args.skip_files.clone(),
            args.magnet_uri.clone(),
            state,
        )));
        let now = Instant::now();
        Self {
            ctx,
            shared,
            command_tx,
            commands,
            peer_event_tx,
            peer_events,
            activities: JoinSet::new(),
            peer_tasks: JoinSet::new(),
            info_hash: args.info_hash,
            hash_hex: crate::util::to_hex(&args.info_hash),
            meta: args.meta,
            display_name: args.display_name,
            magnet_trackers: args.magnet_trackers,
            save_path: args.save_path,
            sequential: args.sequential,
            skip_files: args.skip_files,
            wanted_mask: None,
            wanted_size: 0,
            paused: args.start_paused,
            state: state.into(),
            error: String::new(),
            stopping: false,
            storage: None,
            picker: None,
            peers: HashMap::new(),
            next_peer_id: 1,
            addrs: HashMap::new(),
            addr_retry: Vec::new(),
            addr_fails: HashMap::new(),
            intervals: HashMap::new(),
            started_once: false,
            tracker_err: String::new(),
            meta_fetching: false,
            meta_buf: BTreeMap::new(),
            meta_total: 0,
            meta_peer: None,
            meta_piece: 0,
            meta_attempts: 0,
            meta_sent_at: now,
            downloaded: 0,
            uploaded: 0,
            dl_rate: 0,
            ul_rate: 0,
            last_dl: 0,
            last_ul: 0,
            last_rate_at: now,
            state_dirty: false,
            last_state_save: now,
            last_unchoke: now.checked_sub(Duration::from_secs(13)).unwrap_or(now),
        }
    }

    fn name(&self) -> String {
        self.meta
            .as_ref()
            .map(|m| m.name.clone())
            .or_else(|| self.display_name.clone())
            .unwrap_or_else(|| self.hash_hex.clone())
    }

    fn total_size(&self) -> u64 {
        self.meta.as_ref().map(|m| m.total_size).unwrap_or(0)
    }

    fn trackers(&self) -> Vec<String> {
        if let Some(meta) = &self.meta {
            if !meta.trackers.is_empty() {
                return meta.trackers.clone();
            }
        }
        self.magnet_trackers.clone()
    }

    async fn run(mut self) {
        if self.meta.is_some() {
            self.init_from_meta().await;
        } else if !self.paused {
            self.start_activities();
        }
        self.update_shared();
        let mut tick = tokio::time::interval(Duration::from_millis(500));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        while !self.stopping {
            tokio::select! {
                command = self.commands.recv() => {
                    let Some(command) = command else { break };
                    self.handle_command(command).await;
                }
                event = self.peer_events.recv() => {
                    let Some(event) = event else { break };
                    self.handle_peer_event(event).await;
                }
                _ = tick.tick() => self.tick().await,
            }
        }
        self.update_shared();
    }

    async fn handle_command(&mut self, command: TorrentCommand) {
        match command {
            TorrentCommand::Pause => self.pause().await,
            TorrentCommand::Resume => self.resume(),
            TorrentCommand::Sequential(on) => {
                self.sequential = on;
                if let Some(picker) = &mut self.picker {
                    picker.set_sequential(on);
                }
            }
            TorrentCommand::SetSkip(files) => self.set_skip_files(files),
            TorrentCommand::Recheck => self.force_recheck().await,
            TorrentCommand::AddPeers(addrs) => self.add_addrs(addrs),
            TorrentCommand::Wake => {
                self.activities.abort_all();
                self.close_peers();
                self.started_once = false;
                if self.meta.is_some() && !self.paused {
                    self.announce_now("");
                }
                self.start_activities();
            }
            TorrentCommand::AttachIncoming(connection, addr) => {
                if self.peers.len() < MAX_PEERS && !self.paused && !self.stopping {
                    self.spawn_peer(PeerStart::Incoming(connection, addr));
                }
            }
            TorrentCommand::TrackerResult {
                url,
                result,
                interval,
            } => match result {
                Ok(peers) => {
                    self.add_addrs(peers);
                    self.tracker_err.clear();
                    self.intervals.insert(url, interval);
                }
                Err(error) => {
                    self.tracker_err = format!(
                        "{}: {}",
                        url.split("//")
                            .last()
                            .unwrap_or(&url)
                            .chars()
                            .take(32)
                            .collect::<String>(),
                        error.chars().take(70).collect::<String>()
                    )
                }
            },
            TorrentCommand::DhtResult(peers) => self.add_addrs(peers),
            TorrentCommand::Stop {
                delete_files,
                remove_state,
                notify_trackers,
            } => self.stop(delete_files, remove_state, notify_trackers).await,
        }
    }

    async fn handle_peer_event(&mut self, event: PeerEvent) {
        match event {
            PeerEvent::Ready { key } => {
                let metadata_size = self.meta.as_ref().map(|m| m.info_raw.len());
                let bitfield = self
                    .picker
                    .as_ref()
                    .filter(|p| p.num_have() > 0)
                    .map(|p| p.have_bits().to_vec());
                if let Some(peer) = self.peers.get_mut(&key) {
                    peer.supported = true;
                    let _ = peer.command.send(PeerCommand::PostHandshake {
                        listen_port: self.ctx.listen_port(),
                        metadata_size,
                        bitfield,
                    });
                }
                self.drive(&key);
            }
            PeerEvent::Closed { key, supported } => {
                if let Some(peer) = self.peers.remove(&key) {
                    if let Some(picker) = &mut self.picker {
                        picker.peer_gone(peer.bitfield.as_deref());
                        picker.release(peer.id);
                    }
                    if peer.outgoing {
                        if supported {
                            self.addr_fails.remove(&peer.addr);
                        } else {
                            let fails = self.addr_fails.get(&peer.addr).copied().unwrap_or(0) + 1;
                            if fails < 3 {
                                self.addr_retry
                                    .push((Instant::now() + Duration::from_secs(120), peer.addr));
                            } else {
                                self.addr_fails.remove(&peer.addr);
                            }
                        }
                    }
                }
                if self.meta_peer.as_deref() == Some(&key) {
                    self.reset_metadata_fetch();
                }
            }
            PeerEvent::Choke { key, choking } => {
                if let Some(peer) = self.peers.get_mut(&key) {
                    peer.choking_us = choking;
                }
                self.drive(&key);
            }
            PeerEvent::Interested { key, interested } => {
                if let Some(peer) = self.peers.get_mut(&key) {
                    peer.interested_in_us = interested;
                }
            }
            PeerEvent::Have { key, piece } => {
                let expected = self
                    .meta
                    .as_ref()
                    .map(|m| m.num_pieces as u32)
                    .unwrap_or(1 << 30);
                if piece >= expected {
                    if let Some(peer) = self.peers.get(&key) {
                        let _ = peer.command.send(PeerCommand::Stop);
                    }
                    return;
                }
                let mut availability = false;
                if let Some(peer) = self.peers.get_mut(&key) {
                    if let Some(bitfield) = &mut peer.bitfield {
                        if !peer::bit_has(bitfield, piece) {
                            peer::bit_or(bitfield, piece);
                            availability = true;
                        }
                    }
                }
                if availability {
                    if let Some(picker) = &mut self.picker {
                        picker.peer_set_bit(piece);
                    }
                }
                self.drive(&key);
            }
            PeerEvent::Bitfield { key, bitfield } => {
                if let Some(meta) = &self.meta {
                    let valid = bitfield.len() == meta.num_pieces.div_ceil(8)
                        && (meta.num_pieces..bitfield.len() * 8)
                            .all(|i| !peer::bit_has(&bitfield, i as u32));
                    if !valid {
                        if let Some(peer) = self.peers.get(&key) {
                            let _ = peer.command.send(PeerCommand::Stop);
                        }
                        return;
                    }
                } else if bitfield.len() > 65536 {
                    return;
                }
                if let Some(peer) = self.peers.get_mut(&key) {
                    if peer.bitfield.is_some() {
                        let _ = peer.command.send(PeerCommand::Stop);
                        return;
                    }
                    peer.bitfield = Some(bitfield.clone());
                }
                if let Some(picker) = &mut self.picker {
                    picker.peer_has(Some(&bitfield));
                }
                self.drive(&key);
            }
            PeerEvent::Request {
                key,
                piece,
                begin,
                length,
            } => self.serve_request(&key, piece, begin, length).await,
            PeerEvent::Piece {
                key,
                piece,
                begin,
                data,
            } => {
                if let Some(peer) = self.peers.get_mut(&key) {
                    peer.outstanding = peer.outstanding.saturating_sub(1);
                    peer.downloaded += data.len() as u64;
                }
                self.got_block(&key, piece, begin, data).await;
                self.drive(&key);
            }
            PeerEvent::Extensions { key, handshake } => {
                if let Some(peer) = self.peers.get_mut(&key) {
                    peer.extensions = handshake.clone();
                }
                if self.meta.is_none() && !self.meta_fetching {
                    if let Some(ut_id) = handshake.ut_metadata() {
                        self.meta_fetching = true;
                        self.meta_peer = Some(key.clone());
                        self.meta_total = handshake.metadata_size;
                        self.meta_piece = 0;
                        self.meta_attempts = 0;
                        self.send_metadata_request(&key, ut_id, 0);
                    }
                }
            }
            PeerEvent::Metadata { key, message } => self.handle_metadata(&key, message).await,
            PeerEvent::Stats {
                key,
                downloaded,
                uploaded,
                dl_rate,
            } => {
                if let Some(peer) = self.peers.get_mut(&key) {
                    peer.downloaded = downloaded;
                    peer.uploaded = uploaded;
                    peer.dl_rate = dl_rate;
                }
            }
        }
    }

    fn add_addrs(&mut self, addrs: Vec<SocketAddr>) {
        let own = SocketAddr::new("127.0.0.1".parse().unwrap(), self.ctx.listen_port());
        for addr in addrs {
            if addr != own && addr.port() != 0 {
                self.addrs.entry(addr).or_insert_with(Instant::now);
            }
        }
    }

    fn spawn_peer(&mut self, start: PeerStart) {
        let (addr, outgoing) = match &start {
            PeerStart::Outgoing(addr) => (*addr, true),
            PeerStart::Incoming(_, addr) => (*addr, false),
        };
        let key = addr.to_string();
        if self.peers.contains_key(&key) {
            return;
        }
        let (command, receiver) = mpsc::unbounded_channel();
        let id = self.next_peer_id;
        self.next_peer_id += 1;
        self.peers
            .insert(key.clone(), PeerHandle::new(id, addr, outgoing, command));
        self.peer_tasks.spawn(run_peer(
            start,
            id,
            key,
            self.info_hash,
            self.ctx.peer_id,
            self.ctx.settings.read().unwrap().encrypt,
            self.peer_event_tx.clone(),
            receiver,
        ));
    }

    fn drive(&mut self, key: &str) {
        let Some(picker) = &mut self.picker else {
            return;
        };
        let Some(peer) = self.peers.get_mut(key) else {
            return;
        };
        if !peer.supported || peer.bitfield.is_none() {
            return;
        }
        let bitfield = peer.bitfield.as_ref().unwrap();
        if picker.wants(Some(bitfield)) {
            if !peer.we_interested {
                peer.we_interested = true;
                let _ = peer.command.send(PeerCommand::Interested(true));
            }
            if !peer.choking_us {
                while peer.outstanding < PIPELINE {
                    let requests = picker.pick(peer.id, Some(bitfield), 1);
                    let Some((piece, begin, length)) = requests.first().copied() else {
                        break;
                    };
                    if peer
                        .command
                        .send(PeerCommand::Request(piece, begin, length))
                        .is_err()
                    {
                        break;
                    }
                    peer.outstanding += 1;
                }
            }
        } else if peer.we_interested {
            peer.we_interested = false;
            let _ = peer.command.send(PeerCommand::Interested(false));
        }
    }

    fn compute_wanted(&mut self) {
        let Some(meta) = &self.meta else { return };
        let (mask, size) = wanted_for(meta, &self.skip_files);
        self.wanted_mask = mask;
        self.wanted_size = size;
    }

    async fn init_from_meta(&mut self) {
        let Some(meta) = self.meta.clone() else {
            return;
        };
        self.state = STATE_CHECKING.into();
        {
            let mut shared = self.shared.lock().unwrap();
            shared.check_progress = (0, 1);
            shared.snapshot.progress = 0.0;
        }
        let storage = Arc::new(Storage::new(
            &self.save_path,
            meta.clone(),
            self.skip_files.clone(),
        ));
        self.storage = Some(storage.clone());
        let mut picker = Picker::new(meta.num_pieces, meta.piece_length, meta.total_size);
        picker.set_sequential(self.sequential);
        self.compute_wanted();
        if let Some(mask) = &self.wanted_mask {
            picker.set_wanted(Some(mask));
        }
        let store = self.ctx.state_store.clone();
        let hash = self.hash_hex.clone();
        let disk_meta = meta.clone();
        let disk_storage = storage.clone();
        let wanted = self.wanted_mask.clone();
        let shared = self.shared.clone();
        let checked = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, String> {
            let saved = store.load(&hash, &disk_meta);
            if let Some(saved) = saved {
                if disk_storage.files_exist_with_size() {
                    return Ok(saved);
                }
                if !disk_storage.any_file_exists() {
                    return Ok(vec![0; disk_meta.num_pieces.div_ceil(8)]);
                }
                let bf = recheck(
                    &disk_meta,
                    &disk_storage,
                    Some(&saved),
                    wanted.as_deref(),
                    |cur, total| {
                        let mut shared = shared.lock().unwrap();
                        shared.check_progress = (cur, total);
                        shared.snapshot.progress = if total == 0 {
                            0.0
                        } else {
                            cur as f64 / total as f64
                        };
                    },
                )
                .map_err(|e| e.0)?;
                return Ok(bf.as_bytes().to_vec());
            }
            if !disk_storage.any_file_exists() {
                return Ok(vec![0; disk_meta.num_pieces.div_ceil(8)]);
            }
            let bf = recheck(
                &disk_meta,
                &disk_storage,
                None,
                wanted.as_deref(),
                |cur, total| {
                    let mut shared = shared.lock().unwrap();
                    shared.check_progress = (cur, total);
                    shared.snapshot.progress = if total == 0 {
                        0.0
                    } else {
                        cur as f64 / total as f64
                    };
                },
            )
            .map_err(|e| e.0)?;
            Ok(bf.as_bytes().to_vec())
        })
        .await;
        let bitfield = match checked {
            Ok(Ok(bitfield)) => bitfield,
            Ok(Err(error)) => {
                self.state = STATE_ERROR.into();
                self.error = format!("проверка: {error}");
                self.update_shared();
                return;
            }
            Err(error) => {
                self.state = STATE_ERROR.into();
                self.error = format!("проверка: {error}");
                self.update_shared();
                return;
            }
        };
        picker.set_bitfield(&bitfield);
        for peer in self.peers.values() {
            if let Some(bitfield) = &peer.bitfield {
                picker.peer_has(Some(bitfield));
            }
        }
        self.picker = Some(picker);
        self.save_piece_state().await;
        if self.paused {
            self.state = STATE_PAUSED.into();
        } else {
            self.state = if self.picker.as_ref().unwrap().is_complete() {
                STATE_SEEDING.into()
            } else {
                STATE_DOWNLOADING.into()
            };
            self.start_activities();
            self.announce_now("started");
        }
        self.update_shared();
    }

    async fn save_piece_state(&self) {
        let (Some(meta), Some(picker)) = (&self.meta, &self.picker) else {
            return;
        };
        let store = self.ctx.state_store.clone();
        let hash = self.hash_hex.clone();
        let meta = meta.clone();
        let bitfield = picker.have_bits().to_vec();
        let _ = tokio::task::spawn_blocking(move || store.save(&hash, &bitfield, &meta)).await;
    }

    fn start_activities(&mut self) {
        if self.started_once || self.paused || self.stopping {
            return;
        }
        self.started_once = true;
        for url in self.trackers() {
            self.activities.spawn(tracker_loop(
                self.ctx.clone(),
                self.shared.clone(),
                self.command_tx.clone(),
                self.info_hash,
                url,
            ));
        }
        if self.ctx.dht.is_some() && !self.meta.as_ref().is_some_and(|m| m.private) {
            self.activities.spawn(dht_loop(
                self.ctx.clone(),
                self.shared.clone(),
                self.command_tx.clone(),
                self.info_hash,
            ));
        }
    }

    fn announce_now(&mut self, event: &str) {
        for url in self.trackers() {
            self.activities.spawn(tracker_once(
                self.ctx.clone(),
                self.shared.clone(),
                self.command_tx.clone(),
                self.info_hash,
                url,
                event.to_string(),
            ));
        }
    }

    async fn got_block(&mut self, key: &str, piece: u32, begin: u32, data: Vec<u8>) {
        let (Some(meta), Some(storage)) = (self.meta.clone(), self.storage.clone()) else {
            return;
        };
        let Some(peer_id) = self.peers.get(key).map(|peer| peer.id) else {
            return;
        };
        let Some(picker) = &mut self.picker else {
            return;
        };
        if block_data_len(&meta, piece, begin) != Some(data.len())
            || picker.have_piece(piece)
            || picker.has_block(piece, begin)
            || !picker.requesters(piece, begin).contains(&peer_id)
        {
            return;
        }
        self.ctx.download_limiter.acquire(data.len()).await;
        let disk = storage.clone();
        let write_data = data.clone();
        let offset = u64::from(piece) * meta.piece_length + u64::from(begin);
        match tokio::task::spawn_blocking(move || disk.write(offset, &write_data)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                self.state = STATE_ERROR.into();
                self.error = format!("запись: {error}");
                return;
            }
            Err(error) => {
                self.state = STATE_ERROR.into();
                self.error = format!("запись: {error}");
                return;
            }
        }
        self.downloaded += data.len() as u64;
        let complete_piece = self.picker.as_mut().unwrap().got_block(piece, begin);
        if complete_piece {
            let disk = storage.clone();
            match tokio::task::spawn_blocking(move || disk.verify_piece(piece)).await {
                Ok(Ok(true)) => {
                    let complete = {
                        let picker = self.picker.as_mut().unwrap();
                        picker.set_have(piece);
                        picker.is_complete()
                    };
                    self.broadcast_have(piece);
                    self.state_dirty = true;
                    if complete {
                        self.on_complete().await;
                    }
                }
                Ok(Ok(false)) => {
                    self.picker.as_mut().unwrap().reset_piece(piece);
                    self.ctx.event(format!(
                        "{}: битый кусок {piece}, качаем заново",
                        self.name()
                    ));
                }
                Ok(Err(error)) => {
                    self.state = STATE_ERROR.into();
                    self.error = format!("проверка: {error}");
                }
                Err(error) => {
                    self.state = STATE_ERROR.into();
                    self.error = format!("проверка: {error}");
                }
            }
        }
    }

    fn broadcast_have(&self, piece: u32) {
        for peer in self.peers.values().filter(|p| p.supported) {
            let _ = peer
                .command
                .send(PeerCommand::Message(MSG_HAVE, piece.to_be_bytes().to_vec()));
        }
    }

    async fn on_complete(&mut self) {
        self.state_dirty = true;
        if self.ctx.settings.read().unwrap().pause_on_complete {
            self.paused = true;
            self.activities.abort_all();
            self.close_peers();
            if let Some(storage) = &self.storage {
                storage.close();
            }
            self.started_once = false;
            self.state = STATE_PAUSED.into();
            self.dl_rate = 0;
            self.ul_rate = 0;
            self.save_piece_state().await;
            self.update_shared();
            self.announce_now("completed");
            self.ctx.event(format!(
                "Загрузка завершена, раздача на паузе: {}",
                self.name()
            ));
            return;
        }
        self.announce_now("completed");
        self.ctx
            .event(format!("Загрузка завершена: {}", self.name()));
        self.state = STATE_SEEDING.into();
        if let Some(dht) = &self.ctx.dht {
            if !self.meta.as_ref().is_some_and(|m| m.private) {
                let dht = dht.clone();
                let hash = self.info_hash;
                self.activities.spawn(async move {
                    let _ = dht.lookup(&hash, true).await;
                });
            }
        }
    }

    async fn serve_request(&mut self, key: &str, piece: u32, begin: u32, length: u32) {
        let (Some(meta), Some(storage), Some(picker), Some(peer)) =
            (&self.meta, &self.storage, &self.picker, self.peers.get(key))
        else {
            return;
        };
        if peer.we_choke || length == 0 || length > 128 * 1024 {
            return;
        }
        let size = meta.piece_size(piece as usize);
        if size == 0 || u64::from(begin) + u64::from(length) > size || !picker.have_piece(piece) {
            return;
        }
        self.ctx.upload_limiter.acquire(length as usize).await;
        let offset = u64::from(piece) * meta.piece_length + u64::from(begin);
        let disk = storage.clone();
        let Ok(Ok(data)) =
            tokio::task::spawn_blocking(move || disk.read(offset, length as usize)).await
        else {
            return;
        };
        let Some(peer) = self.peers.get_mut(key) else {
            return;
        };
        if peer.we_choke {
            return;
        }
        if peer
            .command
            .send(PeerCommand::Piece(piece, begin, data.clone()))
            .is_ok()
        {
            peer.uploaded += data.len() as u64;
            self.uploaded += data.len() as u64;
        }
    }

    async fn handle_metadata(&mut self, key: &str, message: MetadataMessage) {
        match message.msg_type {
            0 => {
                let Some(peer) = self.peers.get(key) else {
                    return;
                };
                let Some(ut_id) = peer.extensions.ut_metadata() else {
                    return;
                };
                let Some(meta) = &self.meta else {
                    let _ = peer.command.send(PeerCommand::Extended(
                        ut_id,
                        peer::metadata_message(2, message.piece, None, b""),
                    ));
                    return;
                };
                let start = message.piece as usize * 16384;
                let end = (start + 16384).min(meta.info_raw.len());
                let chunk = if start < end {
                    &meta.info_raw[start..end]
                } else {
                    &[]
                };
                let _ = peer.command.send(PeerCommand::Extended(
                    ut_id,
                    peer::metadata_message(1, message.piece, Some(meta.info_raw.len()), chunk),
                ));
            }
            1 => {
                if !self.meta_fetching || self.meta_peer.as_deref() != Some(key) {
                    return;
                }
                self.meta_buf.insert(message.piece, message.raw);
                if message.total_size != 0 {
                    self.meta_total = message.total_size;
                }
                if self.meta_total == 0 || self.meta_total > 32 * 1024 * 1024 {
                    return;
                }
                let pieces = self.meta_total.div_ceil(16384);
                if (0..pieces).all(|piece| self.meta_buf.contains_key(&(piece as u32))) {
                    let data: Vec<u8> = (0..pieces)
                        .flat_map(|piece| self.meta_buf[&(piece as u32)].clone())
                        .collect();
                    if data.len() != self.meta_total {
                        self.reset_metadata_fetch();
                        return;
                    }
                    match TorrentMeta::from_info_bytes(&data) {
                        Ok(mut meta) if meta.info_hash == self.info_hash => {
                            let _ = fs::write(
                                self.ctx
                                    .torrents_dir
                                    .join(format!("{}.torrent", self.hash_hex)),
                                meta.to_torrent_bytes(),
                            );
                            if !self.magnet_trackers.is_empty() {
                                meta.trackers = self.magnet_trackers.clone();
                            }
                            self.display_name = Some(meta.name.clone());
                            self.meta = Some(Arc::new(meta));
                            self.reset_metadata_fetch();
                            self.init_from_meta().await;
                        }
                        Ok(_) => self.reset_metadata_fetch(),
                        Err(error) => {
                            self.ctx
                                .event(format!("{}: метаданные: {error}", self.name()));
                            self.reset_metadata_fetch();
                        }
                    }
                } else if let Some(piece) =
                    (0..pieces).find(|piece| !self.meta_buf.contains_key(&(*piece as u32)))
                {
                    self.meta_piece = piece as u32;
                    self.meta_attempts = 0;
                    if let Some(peer) = self.peers.get(key) {
                        if let Some(ut_id) = peer.extensions.ut_metadata() {
                            self.send_metadata_request(key, ut_id, self.meta_piece);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn send_metadata_request(&mut self, key: &str, ut_id: u8, piece: u32) {
        if let Some(peer) = self.peers.get(key) {
            let _ = peer.command.send(PeerCommand::Extended(
                ut_id,
                peer::metadata_message(0, piece, None, b""),
            ));
            self.meta_sent_at = Instant::now();
        }
    }

    fn reset_metadata_fetch(&mut self) {
        self.meta_fetching = false;
        self.meta_buf.clear();
        self.meta_total = 0;
        self.meta_peer = None;
        self.meta_attempts = 0;
    }

    async fn pause(&mut self) {
        if self.paused {
            return;
        }
        self.paused = true;
        self.activities.abort_all();
        self.close_peers();
        if let Some(storage) = &self.storage {
            storage.close();
        }
        self.started_once = false;
        self.state = STATE_PAUSED.into();
        self.dl_rate = 0;
        self.ul_rate = 0;
        self.save_piece_state().await;
        self.update_shared();
    }

    fn resume(&mut self) {
        if !self.paused || self.stopping {
            return;
        }
        self.paused = false;
        self.started_once = false;
        if self.meta.is_none() {
            self.state = STATE_METADATA.into();
        } else {
            self.state = if self.picker.as_ref().is_some_and(Picker::is_complete) {
                STATE_SEEDING.into()
            } else {
                STATE_DOWNLOADING.into()
            };
            self.announce_now("started");
        }
        self.start_activities();
        self.update_shared();
    }

    fn set_skip_files(&mut self, files: Vec<usize>) {
        let selected: BTreeSet<usize> = files.into_iter().collect();
        if selected == self.skip_files {
            return;
        }
        self.skip_files = selected.clone();
        self.compute_wanted();
        if let Some(meta) = &self.meta {
            self.storage = Some(Arc::new(Storage::new(
                &self.save_path,
                meta.clone(),
                selected,
            )));
        }
        let mut completed = None;
        if let Some(picker) = &mut self.picker {
            let have = picker.have_bits().to_vec();
            picker.set_wanted(self.wanted_mask.as_deref());
            picker.set_bitfield(&have);
            completed = Some(picker.is_complete());
        }
        if let Some(completed) = completed {
            self.close_peers();
            if !self.paused
                && ![STATE_ERROR, STATE_CHECKING, STATE_METADATA].contains(&self.state.as_str())
            {
                self.state = if completed {
                    STATE_SEEDING.into()
                } else {
                    STATE_DOWNLOADING.into()
                };
            }
        }
        self.state_dirty = true;
        self.update_shared();
    }

    async fn force_recheck(&mut self) {
        let (Some(meta), Some(storage)) = (self.meta.clone(), self.storage.clone()) else {
            return;
        };
        self.activities.abort_all();
        self.close_peers();
        self.started_once = false;
        self.state = STATE_CHECKING.into();
        let wanted = self.wanted_mask.clone();
        let shared = self.shared.clone();
        let checked = tokio::task::spawn_blocking(move || {
            recheck(&meta, &storage, None, wanted.as_deref(), |cur, total| {
                let mut shared = shared.lock().unwrap();
                shared.check_progress = (cur, total);
                shared.snapshot.progress = if total == 0 {
                    0.0
                } else {
                    cur as f64 / total as f64
                };
            })
            .map(|bf| bf.as_bytes().to_vec())
            .map_err(|e| e.0)
        })
        .await;
        match checked {
            Ok(Ok(bitfield)) => {
                if let Some(picker) = &mut self.picker {
                    picker.set_bitfield(&bitfield);
                }
                self.save_piece_state().await;
                if self.paused {
                    self.state = STATE_PAUSED.into();
                } else {
                    self.state = if self.picker.as_ref().is_some_and(Picker::is_complete) {
                        STATE_SEEDING.into()
                    } else {
                        STATE_DOWNLOADING.into()
                    };
                    self.start_activities();
                    self.announce_now("started");
                }
            }
            Ok(Err(error)) => {
                self.state = STATE_ERROR.into();
                self.error = format!("проверка: {error}");
            }
            Err(error) => {
                self.state = STATE_ERROR.into();
                self.error = format!("проверка: {error}");
            }
        }
        self.update_shared();
    }

    fn close_peers(&mut self) {
        for (_, peer) in self.peers.drain() {
            if let Some(picker) = &mut self.picker {
                picker.peer_gone(peer.bitfield.as_deref());
                picker.release(peer.id);
            }
        }
        self.peer_tasks.abort_all();
    }

    async fn stop(&mut self, delete_files: bool, remove_state: bool, notify_trackers: bool) {
        if self.stopping {
            return;
        }
        self.stopping = true;
        self.activities.abort_all();
        self.close_peers();
        if notify_trackers {
            let mut announces = JoinSet::new();
            for url in self.trackers() {
                let mut tracker = Tracker::new(
                    url,
                    self.info_hash,
                    self.ctx.peer_id,
                    self.ctx.listen_port(),
                    self.ctx.tracker_key,
                );
                let stats = self.announce_stats();
                announces.spawn(async move {
                    let _ =
                        timeout(Duration::from_secs(5), tracker.announce("stopped", stats)).await;
                });
            }
            while announces.join_next().await.is_some() {}
        }
        self.save_piece_state().await;
        if let Some(storage) = &self.storage {
            storage.flush();
            if delete_files {
                let storage = storage.clone();
                let _ = tokio::task::spawn_blocking(move || storage.delete_files()).await;
            }
            storage.close();
        }
        if remove_state {
            let _ = fs::remove_file(
                self.ctx
                    .torrents_dir
                    .join(format!("{}.torrent", self.hash_hex)),
            );
            self.ctx.state_store.remove(&self.hash_hex);
        }
        self.state = STATE_STOPPED.into();
        self.update_shared();
    }

    async fn tick(&mut self) {
        self.update_rates();
        if self.paused || self.stopping {
            self.update_shared();
            return;
        }
        let now = Instant::now();
        if !self.addr_retry.is_empty() {
            let ready: Vec<SocketAddr> = self
                .addr_retry
                .iter()
                .filter(|(at, _)| *at <= now)
                .map(|(_, addr)| *addr)
                .collect();
            self.addr_retry.retain(|(at, _)| *at > now);
            self.add_addrs(ready);
        }
        let max_peers = self.ctx.settings.read().unwrap().max_peers;
        let mut batch = 0;
        while !self.addrs.is_empty()
            && batch < CONNECT_BATCH
            && self.peers.len() < max_peers
            && self.peers.len() < MAX_PEERS
        {
            let addr = *self.addrs.keys().next().unwrap();
            self.addrs.remove(&addr);
            self.spawn_peer(PeerStart::Outgoing(addr));
            batch += 1;
        }
        if now.duration_since(self.last_unchoke) > Duration::from_secs(12) {
            self.last_unchoke = now;
            self.unchoke();
        }
        if ![STATE_ERROR, STATE_PAUSED, STATE_METADATA, STATE_CHECKING]
            .contains(&self.state.as_str())
        {
            self.state = if self.picker.as_ref().is_some_and(Picker::is_complete) {
                STATE_SEEDING.into()
            } else {
                STATE_DOWNLOADING.into()
            };
        }
        if self.meta_fetching && now.duration_since(self.meta_sent_at) > Duration::from_secs(20) {
            if self.meta_attempts >= 2 {
                self.reset_metadata_fetch();
            } else {
                self.meta_attempts += 1;
                if let Some(key) = self.meta_peer.clone() {
                    if let Some(peer) = self.peers.get(&key) {
                        if let Some(ut_id) = peer.extensions.ut_metadata() {
                            let piece = self.meta_piece;
                            self.send_metadata_request(&key, ut_id, piece);
                        }
                    }
                }
            }
        }
        if self.state_dirty && now.duration_since(self.last_state_save) > Duration::from_secs(10) {
            self.last_state_save = now;
            self.state_dirty = false;
            self.save_piece_state().await;
        }
        self.update_shared();
    }

    fn unchoke(&mut self) {
        let mut interested: Vec<&PeerHandle> = self
            .peers
            .values()
            .filter(|p| p.supported && p.interested_in_us)
            .collect();
        interested.sort_by_key(|p| std::cmp::Reverse(p.dl_rate));
        let mut chosen: HashSet<String> = interested
            .iter()
            .take(UNCHOKE_SLOTS - 1)
            .map(|p| p.key.clone())
            .collect();
        let rest: Vec<String> = interested
            .iter()
            .filter(|p| !chosen.contains(&p.key))
            .map(|p| p.key.clone())
            .collect();
        if !rest.is_empty() {
            chosen.insert(rest[rand::rng().random_range(0..rest.len())].clone());
        }
        for peer in self.peers.values_mut().filter(|p| p.supported) {
            let want = chosen.contains(&peer.key);
            if want != !peer.we_choke {
                peer.we_choke = !want;
                let _ = peer.command.send(PeerCommand::Choke(!want));
            }
        }
    }

    fn update_rates(&mut self) {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_rate_at).as_secs_f64();
        if elapsed >= 1.0 {
            self.dl_rate = ((self.downloaded - self.last_dl) as f64 / elapsed) as u64;
            self.ul_rate = ((self.uploaded - self.last_ul) as f64 / elapsed) as u64;
            self.last_dl = self.downloaded;
            self.last_ul = self.uploaded;
            self.last_rate_at = now;
        }
    }

    fn announce_stats(&self) -> AnnounceStats {
        let left = (self.wanted_size.max(0))
            .saturating_sub(self.picker.as_ref().map(Picker::bytes_done).unwrap_or(0));
        AnnounceStats {
            uploaded: self.uploaded,
            downloaded: self.downloaded,
            left,
        }
    }

    fn update_shared(&mut self) {
        let size = if self.wanted_size != 0 {
            self.wanted_size
        } else {
            self.total_size()
        };
        let done = self.picker.as_ref().map(Picker::bytes_done).unwrap_or(0);
        let mut progress = if size == 0 {
            0.0
        } else {
            done as f64 / size as f64
        };
        if self.state == STATE_CHECKING {
            let (cur, total) = self.shared.lock().unwrap().check_progress;
            progress = if total == 0 {
                0.0
            } else {
                cur as f64 / total as f64
            };
        } else if self.state == STATE_SEEDING {
            progress = 1.0;
        }
        let active: Vec<&PeerHandle> = self.peers.values().filter(|p| p.supported).collect();
        let seeds = if let Some(picker) = &self.picker {
            active
                .iter()
                .filter(|peer| {
                    peer.bitfield.as_ref().is_some_and(|bf| {
                        bf.len() == picker.have_bits().len()
                            && bf.iter().map(|b| b.count_ones() as usize).sum::<usize>()
                                >= picker.num_pieces
                    })
                })
                .count()
        } else {
            0
        };
        let eta = if self.state == STATE_DOWNLOADING && self.dl_rate > 0 && size > done {
            ((size - done) / self.dl_rate) as i64
        } else {
            -1
        };
        let state = if self.paused && self.state != STATE_ERROR {
            STATE_PAUSED
        } else {
            &self.state
        };
        let mut shared = self.shared.lock().unwrap();
        shared.snapshot = Snapshot {
            hash: self.hash_hex.clone(),
            name: self.name(),
            state: state.into(),
            progress: progress.min(1.0),
            size,
            total_size: self.total_size(),
            done,
            dl: self.dl_rate,
            ul: self.ul_rate,
            peers: active.len(),
            seeds,
            eta,
            paused: self.paused,
            sequential: self.sequential,
            save_path: self.save_path.clone(),
            error: self.error.clone(),
        };
        shared.debug = DebugState {
            hash: self.hash_hex.clone(),
            name: self.name().chars().take(28).collect(),
            state: self.state.clone(),
            addrs: self.addrs.len() + self.addr_retry.len(),
            peers: self.peers.len(),
            tracker_error: self.tracker_err.clone(),
        };
        shared.persisted.paused = self.paused;
        shared.persisted.sequential = self.sequential;
        shared.persisted.skip_files = self.skip_files.clone();
        shared.uploaded = self.uploaded;
        shared.downloaded = self.downloaded;
    }
}

fn wanted_for(meta: &TorrentMeta, skip: &BTreeSet<usize>) -> (Option<Vec<u8>>, u64) {
    if skip.is_empty() {
        return (None, meta.total_size);
    }
    let mut mask = vec![0u8; meta.num_pieces.div_ceil(8)];
    let mut size = 0;
    for (i, file) in meta.files.iter().enumerate() {
        if skip.contains(&i) || file.length == 0 {
            continue;
        }
        size += file.length;
        let first = file.offset / meta.piece_length;
        let last = (file.offset + file.length - 1) / meta.piece_length;
        for piece in first..=last.min(meta.num_pieces.saturating_sub(1) as u64) {
            mask[(piece >> 3) as usize] |= 0x80 >> (piece & 7);
        }
    }
    (Some(mask), size)
}

async fn tracker_loop(
    ctx: Arc<RuntimeContext>,
    shared: Arc<Mutex<TorrentShared>>,
    command: mpsc::UnboundedSender<TorrentCommand>,
    info_hash: Hash20,
    url: String,
) {
    let mut tracker = Tracker::new(
        url.clone(),
        info_hash,
        ctx.peer_id,
        ctx.listen_port(),
        ctx.tracker_key,
    );
    let mut event = "started";
    let mut fails = 0u64;
    loop {
        let stats = shared_stats(&shared);
        match tracker.announce(event, stats).await {
            Ok(peers) => {
                event = "";
                fails = 0;
                let _ = command.send(TorrentCommand::TrackerResult {
                    url: url.clone(),
                    result: Ok(peers),
                    interval: tracker.interval,
                });
            }
            Err(error) => {
                fails += 1;
                let _ = command.send(TorrentCommand::TrackerResult {
                    url: url.clone(),
                    result: Err(error.0),
                    interval: tracker.interval,
                });
            }
        }
        let mut interval = tracker.interval.clamp(60, 900);
        let (peer_count, addr_count) = {
            let snapshot = shared.lock().unwrap();
            (snapshot.snapshot.peers, snapshot.debug.addrs)
        };
        if peer_count < 3 && addr_count == 0 {
            interval = interval.min(120);
        }
        if fails != 0 {
            interval = (60 * fails).min(1800);
        }
        tokio::time::sleep(Duration::from_secs(interval)).await;
    }
}

async fn tracker_once(
    ctx: Arc<RuntimeContext>,
    shared: Arc<Mutex<TorrentShared>>,
    command: mpsc::UnboundedSender<TorrentCommand>,
    info_hash: Hash20,
    url: String,
    event: String,
) {
    let mut tracker = Tracker::new(
        url.clone(),
        info_hash,
        ctx.peer_id,
        ctx.listen_port(),
        ctx.tracker_key,
    );
    let result = tracker
        .announce(&event, shared_stats(&shared))
        .await
        .map_err(|e| e.0);
    let _ = command.send(TorrentCommand::TrackerResult {
        url,
        result,
        interval: tracker.interval,
    });
}

fn shared_stats(shared: &Mutex<TorrentShared>) -> AnnounceStats {
    let shared = shared.lock().unwrap();
    AnnounceStats {
        uploaded: shared.uploaded,
        downloaded: shared.downloaded,
        left: shared.snapshot.size.saturating_sub(shared.snapshot.done),
    }
}

async fn dht_loop(
    ctx: Arc<RuntimeContext>,
    shared: Arc<Mutex<TorrentShared>>,
    command: mpsc::UnboundedSender<TorrentCommand>,
    info_hash: Hash20,
) {
    let Some(dht) = &ctx.dht else { return };
    loop {
        dht.wait_ready().await;
        if let Ok(peers) = timeout(Duration::from_secs(60), dht.lookup(&info_hash, false)).await {
            let mut all = peers;
            all.extend(dht.stored_peers(&info_hash));
            let _ = command.send(TorrentCommand::DhtResult(all));
        }
        let interval = if shared.lock().unwrap().snapshot.peers == 0 {
            20
        } else {
            180
        };
        tokio::time::sleep(Duration::from_secs(interval)).await;
    }
}

async fn run_peer(
    start: PeerStart,
    _id: u64,
    key: String,
    info_hash: Hash20,
    peer_id: Hash20,
    encrypt: bool,
    events: mpsc::UnboundedSender<PeerEvent>,
    mut commands: mpsc::UnboundedReceiver<PeerCommand>,
) {
    let mut outgoing = false;
    let result = match start {
        PeerStart::Outgoing(addr) => {
            outgoing = true;
            PeerConnection::outgoing(addr, &info_hash, &peer_id, encrypt).await
        }
        PeerStart::Incoming(connection, _) => Ok(connection),
    };
    let mut connection = match result {
        Ok(connection) => connection,
        Err(_) => {
            let _ = events.send(PeerEvent::Closed {
                key,
                supported: false,
            });
            return;
        }
    };
    let supported = true;
    if events.send(PeerEvent::Ready { key: key.clone() }).is_err() {
        return;
    }
    let mut last_rx = Instant::now();
    let mut last_tx = Instant::now();
    let mut downloaded = 0u64;
    let mut uploaded = 0u64;
    let mut last_count = 0u64;
    let mut count_at = Instant::now();
    let mut stopped = false;
    while !stopped {
        while let Ok(command) = commands.try_recv() {
            let sent = match command {
                PeerCommand::PostHandshake {
                    listen_port,
                    metadata_size,
                    bitfield,
                } => {
                    let ext = peer::extended_handshake(listen_port, metadata_size);
                    let first = connection
                        .send_message(MSG_EXTENDED, &[&[0][..], &ext].concat())
                        .await;
                    if first.is_ok() {
                        if let Some(bitfield) = bitfield {
                            connection.send_message(MSG_BITFIELD, &bitfield).await
                        } else {
                            first
                        }
                    } else {
                        first
                    }
                }
                PeerCommand::Message(mid, payload) => connection.send_message(mid, &payload).await,
                PeerCommand::Request(piece, begin, length) => {
                    connection.send_request(piece, begin, length).await
                }
                PeerCommand::Piece(piece, begin, data) => {
                    uploaded += data.len() as u64;
                    connection.send_piece(piece, begin, &data).await
                }
                PeerCommand::Extended(id, payload) => {
                    connection
                        .send_message(MSG_EXTENDED, &[&[id][..], &payload].concat())
                        .await
                }
                PeerCommand::Interested(interested) => {
                    connection
                        .send_message(
                            if interested {
                                MSG_INTERESTED
                            } else {
                                MSG_NOT_INTERESTED
                            },
                            &[],
                        )
                        .await
                }
                PeerCommand::Choke(choke) => {
                    connection
                        .send_message(if choke { MSG_CHOKE } else { MSG_UNCHOKE }, &[])
                        .await
                }
                PeerCommand::Stop => {
                    stopped = true;
                    Ok(())
                }
            };
            if sent.is_ok() {
                last_tx = Instant::now();
            } else {
                stopped = true;
                break;
            }
        }
        if stopped {
            break;
        }
        match timeout(Duration::from_millis(100), connection.read_message()).await {
            Ok(Ok(None)) => {
                last_rx = Instant::now();
            }
            Ok(Ok(Some((mid, payload)))) => {
                last_rx = Instant::now();
                let event = match mid {
                    MSG_CHOKE => Some(PeerEvent::Choke {
                        key: key.clone(),
                        choking: true,
                    }),
                    MSG_UNCHOKE => Some(PeerEvent::Choke {
                        key: key.clone(),
                        choking: false,
                    }),
                    MSG_INTERESTED => Some(PeerEvent::Interested {
                        key: key.clone(),
                        interested: true,
                    }),
                    MSG_NOT_INTERESTED => Some(PeerEvent::Interested {
                        key: key.clone(),
                        interested: false,
                    }),
                    MSG_HAVE if payload.len() == 4 => Some(PeerEvent::Have {
                        key: key.clone(),
                        piece: u32::from_be_bytes(payload.try_into().unwrap()),
                    }),
                    MSG_BITFIELD => Some(PeerEvent::Bitfield {
                        key: key.clone(),
                        bitfield: payload,
                    }),
                    MSG_REQUEST if payload.len() == 12 => {
                        let piece = u32::from_be_bytes(payload[..4].try_into().unwrap());
                        let begin = u32::from_be_bytes(payload[4..8].try_into().unwrap());
                        let length = u32::from_be_bytes(payload[8..12].try_into().unwrap());
                        Some(PeerEvent::Request {
                            key: key.clone(),
                            piece,
                            begin,
                            length,
                        })
                    }
                    MSG_PIECE if payload.len() >= 8 => {
                        let piece = u32::from_be_bytes(payload[..4].try_into().unwrap());
                        let begin = u32::from_be_bytes(payload[4..8].try_into().unwrap());
                        downloaded += (payload.len() - 8) as u64;
                        Some(PeerEvent::Piece {
                            key: key.clone(),
                            piece,
                            begin,
                            data: payload[8..].to_vec(),
                        })
                    }
                    MSG_EXTENDED if !payload.is_empty() && payload[0] == 0 => {
                        peer::parse_extended_handshake(&payload[1..]).map(|handshake| {
                            PeerEvent::Extensions {
                                key: key.clone(),
                                handshake,
                            }
                        })
                    }
                    MSG_EXTENDED if !payload.is_empty() => {
                        peer::parse_metadata_message(&payload[1..]).map(|message| {
                            PeerEvent::Metadata {
                                key: key.clone(),
                                message,
                            }
                        })
                    }
                    MSG_REQUEST | MSG_PIECE | MSG_HAVE => break,
                    _ => None,
                };
                if let Some(event) = event {
                    if events.send(event).is_err() {
                        stopped = true;
                    }
                }
                let elapsed = count_at.elapsed().as_secs_f64();
                if elapsed >= 2.0 {
                    let dl_rate = ((downloaded - last_count) as f64 / elapsed) as u64;
                    last_count = downloaded;
                    count_at = Instant::now();
                    let _ = events.send(PeerEvent::Stats {
                        key: key.clone(),
                        downloaded,
                        uploaded,
                        dl_rate,
                    });
                }
            }
            Ok(Err(_)) => break,
            Err(_) => {
                if last_rx.elapsed() > peer::READ_TIMEOUT {
                    break;
                }
                if last_tx.elapsed() > peer::KEEPALIVE_IDLE {
                    if connection.send_keepalive().await.is_err() {
                        break;
                    }
                    last_tx = Instant::now();
                }
            }
        }
    }
    connection.shutdown().await;
    let _ = outgoing;
    let _ = events.send(PeerEvent::Closed { key, supported });
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener as StdTcpListener;
    use std::sync::atomic::AtomicU64;
    use std::time::{SystemTime, UNIX_EPOCH};

    use crate::bcode::{self, BValue};
    use crate::torrent::FileEntry;
    use crate::util::sha1;

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "pure-torrent-engine-{}-{nanos}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(windows)]
    fn rename_ok(path: &Path) -> bool {
        let mut name = path.file_name().unwrap().to_os_string();
        name.push(".locktest");
        let temporary = path.with_file_name(name);
        match fs::rename(path, &temporary) {
            Ok(()) => fs::rename(temporary, path).is_ok(),
            Err(_) => false,
        }
    }

    fn free_port() -> u16 {
        StdTcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    fn start_tracker(
        peers: Arc<Mutex<Vec<u16>>>,
    ) -> (u16, Arc<AtomicBool>, thread::JoinHandle<()>) {
        let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stopped = Arc::new(AtomicBool::new(false));
        let flag = stopped.clone();
        let handle = thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let mut request = Vec::new();
                        let mut buf = [0u8; 2048];
                        loop {
                            let Ok(n) = stream.read(&mut buf) else { break };
                            if n == 0 {
                                break;
                            }
                            request.extend_from_slice(&buf[..n]);
                            if request.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                        let blob: Vec<u8> = peers
                            .lock()
                            .unwrap()
                            .iter()
                            .flat_map(|port| [127, 0, 0, 1].into_iter().chain(port.to_be_bytes()))
                            .collect();
                        let body = bcode::encode(&BValue::Dict(BTreeMap::from([
                            (b"interval".to_vec(), BValue::Int(2)),
                            (b"complete".to_vec(), BValue::Int(1)),
                            (b"incomplete".to_vec(), BValue::Int(1)),
                            (b"peers".to_vec(), BValue::Bytes(blob)),
                        ])));
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.write_all(&body);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(20))
                    }
                    Err(_) => break,
                }
            }
        });
        (port, stopped, handle)
    }

    fn crc32(data: &[u8]) -> u32 {
        let mut crc = !0u32;
        for byte in data {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
            }
        }
        !crc
    }

    fn stored_zip(name: &str, data: &[u8]) -> Vec<u8> {
        let name = name.as_bytes();
        let crc = crc32(data);
        let mut zip = Vec::new();
        zip.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&crc.to_le_bytes());
        zip.extend_from_slice(&(data.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(data.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(name);
        zip.extend_from_slice(data);
        let central_offset = zip.len() as u32;
        zip.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&crc.to_le_bytes());
        zip.extend_from_slice(&(data.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(data.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(name);
        let central_size = zip.len() as u32 - central_offset;
        zip.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&1u16.to_le_bytes());
        zip.extend_from_slice(&1u16.to_le_bytes());
        zip.extend_from_slice(&central_size.to_le_bytes());
        zip.extend_from_slice(&central_offset.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip
    }

    fn assert_stored_zip(zip: &[u8], name: &str, data: &[u8]) {
        assert_eq!(&zip[..4], &0x0403_4b50u32.to_le_bytes());
        let name_len = u16::from_le_bytes([zip[26], zip[27]]) as usize;
        let extra_len = u16::from_le_bytes([zip[28], zip[29]]) as usize;
        let data_start = 30 + name_len + extra_len;
        assert_eq!(&zip[30..data_start], name.as_bytes());
        assert_eq!(&zip[data_start..data_start + data.len()], data);
        let expected_crc = u32::from_le_bytes(zip[14..18].try_into().unwrap());
        assert_eq!(expected_crc, crc32(data));
        let central = data_start + data.len();
        assert_eq!(&zip[central..central + 4], &0x0201_4b50u32.to_le_bytes());
        assert_eq!(
            &zip[zip.len() - 22..zip.len() - 18],
            &0x0605_4b50u32.to_le_bytes()
        );
    }

    fn make_fixture(
        root: &Path,
        tracker_port: u16,
    ) -> (PathBuf, Arc<TorrentMeta>, Vec<(String, Vec<u8>)>) {
        let files = vec![
            (
                "a.bin".to_string(),
                (0..80_000)
                    .map(|i| (i * 31 % 251) as u8)
                    .collect::<Vec<_>>(),
            ),
            (
                "sub/b.bin".to_string(),
                (0..150_000)
                    .map(|i| (i * 17 % 241) as u8)
                    .collect::<Vec<_>>(),
            ),
            (
                "c.txt".to_string(),
                b"PureTorrent rust engine\n".repeat(2500),
            ),
        ];
        make_fixture_from_files(root, tracker_port, files)
    }

    fn make_fixture_from_files(
        root: &Path,
        tracker_port: u16,
        files: Vec<(String, Vec<u8>)>,
    ) -> (PathBuf, Arc<TorrentMeta>, Vec<(String, Vec<u8>)>) {
        let pack = root.join("pack");
        fs::create_dir_all(pack.join("sub")).unwrap();
        let mut entries = Vec::new();
        let mut all_data = Vec::new();
        let mut offset = 0u64;
        for (path, data) in &files {
            let disk = pack.join(path);
            fs::create_dir_all(disk.parent().unwrap()).unwrap();
            fs::write(&disk, data).unwrap();
            entries.push(BValue::Dict(BTreeMap::from([
                (b"length".to_vec(), BValue::Int(data.len() as i64)),
                (
                    b"path".to_vec(),
                    BValue::List(
                        path.split('/')
                            .map(|part| BValue::Bytes(part.as_bytes().to_vec()))
                            .collect(),
                    ),
                ),
            ])));
            all_data.extend_from_slice(data);
            offset += data.len() as u64;
        }
        let _ = offset;
        let piece_length = 32768usize;
        let pieces: Vec<u8> = all_data
            .chunks(piece_length)
            .flat_map(|chunk| sha1(chunk))
            .collect();
        let info = BValue::Dict(BTreeMap::from([
            (b"name".to_vec(), BValue::Bytes(b"pack".to_vec())),
            (b"piece length".to_vec(), BValue::Int(piece_length as i64)),
            (b"pieces".to_vec(), BValue::Bytes(pieces)),
            (b"files".to_vec(), BValue::List(entries)),
        ]));
        let top = BValue::Dict(BTreeMap::from([
            (
                b"announce".to_vec(),
                BValue::Bytes(format!("http://127.0.0.1:{tracker_port}/announce").into_bytes()),
            ),
            (b"info".to_vec(), info),
        ]));
        let path = root.join("test.torrent");
        fs::write(&path, bcode::encode(&top)).unwrap();
        let meta = Arc::new(TorrentMeta::from_bytes(&fs::read(&path).unwrap()).unwrap());
        (path, meta, files)
    }

    fn configured_engine(path: PathBuf, port: u16) -> Engine {
        let engine = Engine::new(Some(path)).unwrap();
        let mut settings = engine.settings();
        settings.listen_port = port;
        settings.enable_dht = false;
        settings.encrypt = true;
        engine.update_settings(settings);
        engine
    }

    fn snapshot(engine: &Engine, hash: &str) -> Option<Snapshot> {
        engine.snapshot().into_iter().find(|s| s.hash == hash)
    }

    fn wait_for(timeout_secs: u64, mut predicate: impl FnMut() -> bool) {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(timeout_secs) {
            if predicate() {
                return;
            }
            thread::sleep(Duration::from_millis(200));
        }
        panic!("таймаут ожидания состояния движка");
    }

    #[test]
    fn block_shape_is_checked_against_torrent_geometry() {
        let temp = TempDir::new();
        let (_, meta, _) = make_fixture(&temp.0, free_port());
        assert_eq!(block_data_len(&meta, 0, 0), Some(BLOCK_SIZE as usize));
        assert_eq!(
            block_data_len(&meta, 0, BLOCK_SIZE),
            Some(BLOCK_SIZE as usize)
        );
        assert_eq!(block_data_len(&meta, 0, 1), None);
        assert_eq!(block_data_len(&meta, 0, 32_768), None);
        let last = meta.num_pieces as u32 - 1;
        let last_size = meta.piece_size(last as usize);
        let last_begin = (last_size - 1) / u64::from(BLOCK_SIZE) * u64::from(BLOCK_SIZE);
        assert_eq!(
            block_data_len(&meta, last, last_begin as u32),
            Some((last_size - last_begin) as usize)
        );
        assert_eq!(block_data_len(&meta, meta.num_pieces as u32, 0), None);
    }

    #[test]
    fn wanted_mask_matches_piece_boundaries() {
        let meta = TorrentMeta::new(
            [1; 20],
            "pack".into(),
            100,
            vec![[0; 20]; 5],
            vec![
                FileEntry {
                    path: "a".into(),
                    length: 150,
                    offset: 0,
                },
                FileEntry {
                    path: "b".into(),
                    length: 200,
                    offset: 150,
                },
                FileEntry {
                    path: "c".into(),
                    length: 150,
                    offset: 350,
                },
            ],
            vec![],
            false,
            vec![],
        );
        let (mask, size) = wanted_for(&meta, &BTreeSet::from([1]));
        assert_eq!(size, 300);
        assert_eq!(mask.unwrap(), [0b1101_1000]);
    }

    #[test]
    fn restored_list_is_published_before_engine_is_ready() {
        let temp = TempDir::new();
        let (torrent_path, _, _) = make_fixture(&temp.0, free_port());
        let state_dir = temp.0.join("restore");
        let engine = configured_engine(state_dir.clone(), free_port());
        let hash = engine
            .add_torrent_file(&torrent_path, Some(temp.0.clone()), None)
            .unwrap();
        engine.start();
        wait_for(5, || !engine.snapshot().is_empty());
        engine.stop();

        let restored = configured_engine(state_dir, free_port());
        let mut settings = restored.settings();
        settings.enable_dht = true;
        restored.update_settings(settings);
        restored.start();
        wait_for(5, || restored.is_ready());
        assert!(snapshot(&restored, &hash).is_some());
        restored.stop();
    }

    #[test]
    fn shutdown_does_not_wait_for_an_unresponsive_tracker() {
        let temp = TempDir::new();
        let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
        let tracker_port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            if let Ok((_stream, _)) = listener.accept() {
                thread::sleep(Duration::from_secs(6));
            }
        });
        let (torrent_path, _, _) = make_fixture(&temp.0, tracker_port);
        let engine = configured_engine(temp.0.join("shutdown"), free_port());
        engine
            .add_torrent_file(&torrent_path, Some(temp.0.clone()), None)
            .unwrap();
        engine.start();
        wait_for(5, || !engine.snapshot().is_empty());

        let started = Instant::now();
        assert!(engine.stop_with_timeout(Duration::from_secs(1)));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn completed_download_pauses_only_when_enabled() {
        assert!(!Settings::default().pause_on_complete);
        let temp = TempDir::new();
        let seed_port = free_port();
        let leech_port = free_port();
        let ports = Arc::new(Mutex::new(vec![seed_port, leech_port]));
        let (tracker_port, tracker_stop, tracker_thread) = start_tracker(ports);
        let payload: Vec<u8> = (0..48_123).map(|i| (i * 29 % 256) as u8).collect();
        let archive = stored_zip("payload.bin", &payload);
        let files = vec![("archive.zip".to_string(), archive.clone())];
        let (torrent_path, _, _) = make_fixture_from_files(&temp.0, tracker_port, files);
        let seed = configured_engine(temp.0.join("pause_seed"), seed_port);
        seed.add_torrent_file(&torrent_path, Some(temp.0.clone()), None)
            .unwrap();
        seed.start();
        let download = temp.0.join("pause_download");
        let leech = configured_engine(temp.0.join("pause_leech"), leech_port);
        let mut settings = leech.settings();
        settings.pause_on_complete = true;
        leech.update_settings(settings);
        let hash = leech
            .add_torrent_file(&torrent_path, Some(download.clone()), None)
            .unwrap();
        leech.start();
        wait_for(60, || {
            snapshot(&leech, &hash).is_some_and(|snapshot| {
                snapshot.paused && snapshot.state == STATE_PAUSED && snapshot.progress >= 1.0
            })
        });
        assert_eq!(snapshot(&leech, &hash).unwrap().peers, 0);
        assert_stored_zip(
            &fs::read(download.join("pack/archive.zip")).unwrap(),
            "payload.bin",
            &payload,
        );

        leech.resume(&hash);
        wait_for(10, || {
            snapshot(&leech, &hash)
                .is_some_and(|snapshot| !snapshot.paused && snapshot.state == STATE_SEEDING)
        });
        leech.stop();
        seed.stop();
        tracker_stop.store(true, Ordering::Relaxed);
        tracker_thread.join().unwrap();
    }

    #[test]
    fn archive_download_is_byte_exact_and_survives_restart() {
        let temp = TempDir::new();
        let seed_port = free_port();
        let leech_port = free_port();
        let ports = Arc::new(Mutex::new(vec![seed_port, leech_port]));
        let (tracker_port, tracker_stop, tracker_thread) = start_tracker(ports);
        let payload: Vec<u8> = (0..137_819)
            .map(|i| ((i * 73 + i / 251) % 256) as u8)
            .collect();
        let archive = stored_zip("payload.bin", &payload);
        let files = vec![
            ("archive.zip".to_string(), archive.clone()),
            (
                "sub/notes.bin".to_string(),
                (0..7_931).map(|i| (i * 19 % 253) as u8).collect(),
            ),
        ];
        let (torrent_path, _, _) = make_fixture_from_files(&temp.0, tracker_port, files);
        let seed = configured_engine(temp.0.join("archive_seed"), seed_port);
        seed.add_torrent_file(&torrent_path, Some(temp.0.clone()), None)
            .unwrap();
        seed.start();
        let download = temp.0.join("archive_download");
        let leech_state = temp.0.join("archive_leech");
        let leech = configured_engine(leech_state.clone(), leech_port);
        let hash = leech
            .add_torrent_file(&torrent_path, Some(download.clone()), None)
            .unwrap();
        leech.start();
        wait_for(90, || {
            snapshot(&leech, &hash).is_some_and(|snapshot| snapshot.progress >= 1.0)
        });
        let downloaded_archive = download.join("pack/archive.zip");
        let downloaded = fs::read(&downloaded_archive).unwrap();
        assert_eq!(downloaded, archive);
        assert_stored_zip(&downloaded, "payload.bin", &payload);
        assert_eq!(
            fs::read(download.join("pack/sub/notes.bin")).unwrap(),
            (0..7_931).map(|i| (i * 19 % 253) as u8).collect::<Vec<_>>()
        );

        leech.stop();
        let restored = configured_engine(leech_state, free_port());
        restored.start();
        wait_for(30, || {
            snapshot(&restored, &hash)
                .is_some_and(|snapshot| snapshot.state == STATE_SEEDING && snapshot.progress >= 1.0)
        });
        assert_eq!(fs::read(downloaded_archive).unwrap(), archive);
        restored.stop();
        seed.stop();
        tracker_stop.store(true, Ordering::Relaxed);
        tracker_thread.join().unwrap();
    }

    #[test]
    fn local_download_magnet_pause_and_restart() {
        let temp = TempDir::new();
        let seed_port = free_port();
        let leech_port = free_port();
        let magnet_port = free_port();
        let ports = Arc::new(Mutex::new(vec![seed_port, leech_port, magnet_port]));
        let (tracker_port, tracker_stop, tracker_thread) = start_tracker(ports);
        let (torrent_path, meta, files) = make_fixture(&temp.0, tracker_port);
        let seed = configured_engine(temp.0.join("s_seed"), seed_port);
        let seed_hash = seed
            .add_torrent_file(&torrent_path, Some(temp.0.clone()), None)
            .unwrap();
        seed.start();
        wait_for(30, || {
            snapshot(&seed, &seed_hash).is_some_and(|s| s.state == STATE_SEEDING)
        });

        let download = temp.0.join("download");
        let leech = configured_engine(temp.0.join("s_leech"), leech_port);
        let leech_hash = leech
            .add_torrent_file(&torrent_path, Some(download.clone()), None)
            .unwrap();
        leech.start();
        wait_for(60, || {
            snapshot(&leech, &leech_hash).is_some_and(|s| s.progress >= 1.0)
        });
        for (path, data) in &files {
            assert_eq!(fs::read(download.join("pack").join(path)).unwrap(), *data);
        }
        #[cfg(windows)]
        assert!(!rename_ok(&download.join("pack/a.bin")));
        leech.pause(&leech_hash);
        wait_for(5, || {
            snapshot(&leech, &leech_hash).is_some_and(|s| s.paused)
        });
        #[cfg(windows)]
        assert!(rename_ok(&download.join("pack/a.bin")));
        leech.resume(&leech_hash);
        wait_for(5, || {
            snapshot(&leech, &leech_hash).is_some_and(|s| !s.paused && s.state == STATE_SEEDING)
        });

        let magnet_dir = temp.0.join("magnet");
        let magnet = configured_engine(temp.0.join("s_magnet"), magnet_port);
        let magnet_hash = magnet
            .add_magnet(&meta.magnet_uri(), Some(magnet_dir.clone()), None)
            .unwrap();
        magnet.start();
        wait_for(60, || {
            snapshot(&magnet, &magnet_hash).is_some_and(|s| s.state != STATE_METADATA)
        });
        wait_for(90, || {
            snapshot(&magnet, &magnet_hash).is_some_and(|s| s.progress >= 1.0)
        });
        for (path, data) in &files {
            assert_eq!(fs::read(magnet_dir.join("pack").join(path)).unwrap(), *data);
        }
        assert!(magnet.torrent_file_path(&magnet_hash).is_some());

        let skip_dir = temp.0.join("skip");
        let skip = configured_engine(temp.0.join("s_skip"), free_port());
        let skip_hash = skip
            .add_torrent_file(&torrent_path, Some(skip_dir.clone()), Some(vec![1]))
            .unwrap();
        skip.start();
        wait_for(90, || {
            snapshot(&skip, &skip_hash).is_some_and(|s| s.progress >= 1.0)
        });
        let skip_snapshot = snapshot(&skip, &skip_hash).unwrap();
        assert_eq!(
            skip_snapshot.size,
            files[0].1.len() as u64 + files[2].1.len() as u64
        );
        assert_eq!(skip_snapshot.state, STATE_SEEDING);
        assert_eq!(fs::read(skip_dir.join("pack/a.bin")).unwrap(), files[0].1);
        assert_eq!(fs::read(skip_dir.join("pack/c.txt")).unwrap(), files[2].1);
        let partial = fs::read(skip_dir.join("pack/sub/b.bin")).unwrap();
        let head = 3 * 32768 - files[0].1.len();
        let tail = 7 * 32768 - files[0].1.len();
        assert_eq!(partial[..head], files[1].1[..head]);
        assert!(partial[head..tail].iter().all(|b| *b == 0));
        assert_eq!(partial[tail..], files[1].1[tail..]);
        let state: serde_json::Value =
            serde_json::from_slice(&fs::read(temp.0.join("s_skip/state.json")).unwrap()).unwrap();
        let entry = state["torrents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["hash"] == skip_hash)
            .unwrap();
        assert_eq!(entry["skip_files"], serde_json::json!([1]));
        skip.stop();
        let skip_restored = configured_engine(temp.0.join("s_skip"), free_port());
        skip_restored.start();
        wait_for(30, || {
            snapshot(&skip_restored, &skip_hash).is_some_and(|s| s.state == STATE_SEEDING)
        });
        assert_eq!(
            snapshot(&skip_restored, &skip_hash).unwrap().size,
            skip_snapshot.size
        );
        skip_restored.stop();

        leech.pause(&leech_hash);
        wait_for(5, || {
            snapshot(&leech, &leech_hash).is_some_and(|s| s.paused)
        });
        leech.stop();
        let restored = configured_engine(temp.0.join("s_leech"), leech_port);
        restored.start();
        wait_for(30, || {
            snapshot(&restored, &leech_hash).is_some_and(|s| s.paused)
        });
        restored.resume(&leech_hash);
        wait_for(30, || {
            snapshot(&restored, &leech_hash).is_some_and(|s| s.state == STATE_SEEDING)
        });
        restored.stop();
        magnet.stop();
        seed.stop();
        tracker_stop.store(true, Ordering::Relaxed);
        let _ = tracker_thread.join();
    }
}
