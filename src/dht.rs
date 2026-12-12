//! DHT-нода (BEP 5): KRPC поверх UDP, поиск пиров и анонс для торрентов.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sha1::{Digest, Sha1};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::{UdpSocket, lookup_host};
use tokio::sync::{Notify, OnceCell, oneshot};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::timeout;

use crate::bcode::{self, BValue};
use crate::tracker::{pack_compact, unpack_compact};
use crate::util::random_bytes;

pub const BOOTSTRAP_NODES: &[(&str, u16)] = &[
    ("router.bittorrent.com", 6881),
    ("dht.transmissionbt.com", 6881),
    ("router.utorrent.com", 6881),
    ("dht.libtorrent.org", 25401),
    ("dht.aelitis.com", 6881),
];
pub const K: usize = 8;
pub const ALPHA: usize = 3;
pub const MAX_NODES: usize = 512;
pub const PEER_TTL: Duration = Duration::from_secs(30 * 60);
pub const TOKEN_TTL: Duration = Duration::from_secs(10 * 60);

type Hash20 = [u8; 20];
type Peers = HashMap<SocketAddr, Instant>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DhtError(pub String);

impl fmt::Display for DhtError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DhtError {}

#[derive(Debug, Clone)]
struct Node {
    nid: Hash20,
    addr: SocketAddr,
    last_seen: Instant,
    failed: u32,
}

impl Node {
    fn new(nid: Hash20, addr: SocketAddr) -> Self {
        Self {
            nid,
            addr,
            last_seen: Instant::now(),
            failed: 0,
        }
    }
}

struct Pending {
    sender: oneshot::Sender<BValue>,
    expires: Instant,
}

struct Secrets {
    values: ([u8; 8], [u8; 8]),
    at: Instant,
}

struct Inner {
    node_id: Hash20,
    port: AtomicU16,
    socket: OnceCell<Arc<UdpSocket>>,
    tx: Mutex<HashMap<Vec<u8>, Pending>>,
    nodes: Mutex<HashMap<Hash20, Node>>,
    secrets: Mutex<Secrets>,
    peer_store: Mutex<HashMap<Hash20, Peers>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    closed: AtomicBool,
    ready: AtomicBool,
    ready_notify: Notify,
}

#[derive(Clone)]
pub struct Dht {
    inner: Arc<Inner>,
}

impl Dht {
    pub fn new(port: u16) -> Self {
        Self {
            inner: Arc::new(Inner {
                node_id: random_bytes(20).try_into().unwrap(),
                port: AtomicU16::new(port),
                socket: OnceCell::new(),
                tx: Mutex::new(HashMap::new()),
                nodes: Mutex::new(HashMap::new()),
                secrets: Mutex::new(Secrets {
                    values: (
                        random_bytes(8).try_into().unwrap(),
                        random_bytes(8).try_into().unwrap(),
                    ),
                    at: Instant::now(),
                }),
                peer_store: Mutex::new(HashMap::new()),
                tasks: Mutex::new(Vec::new()),
                closed: AtomicBool::new(false),
                ready: AtomicBool::new(false),
                ready_notify: Notify::new(),
            }),
        }
    }

    pub fn node_id(&self) -> Hash20 {
        self.inner.node_id
    }

    pub fn port(&self) -> u16 {
        self.inner.port.load(Ordering::Relaxed)
    }

    pub fn node_count(&self) -> usize {
        self.inner.nodes.lock().unwrap().len()
    }

    pub async fn start(&self) -> Result<(), DhtError> {
        self.start_with_bootstrap(true).await
    }

    async fn start_with_bootstrap(&self, bootstrap: bool) -> Result<(), DhtError> {
        if self.inner.socket.get().is_some() {
            self.wait_ready().await;
            return Ok(());
        }
        self.inner.closed.store(false, Ordering::Relaxed);
        let mut bound = None;
        for candidate in [self.port(), 0] {
            match bind_udp(candidate) {
                Ok(socket) => {
                    bound = Some(socket);
                    break;
                }
                Err(_) => continue,
            }
        }
        let socket = bound.ok_or_else(|| DhtError("не удалось занять UDP-порт для DHT".into()))?;
        let port = socket
            .local_addr()
            .map_err(|e| DhtError(e.to_string()))?
            .port();
        self.inner.port.store(port, Ordering::Relaxed);
        let socket = Arc::new(socket);
        self.inner
            .socket
            .set(socket.clone())
            .map_err(|_| DhtError("DHT уже запущен".into()))?;

        let recv_node = self.clone();
        let recv_socket = socket.clone();
        self.inner
            .tasks
            .lock()
            .unwrap()
            .push(tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
                while !recv_node.inner.closed.load(Ordering::Relaxed) {
                    match recv_socket.recv_from(&mut buf).await {
                        Ok((n, addr)) => recv_node.datagram_received(&buf[..n], addr),
                        Err(_) if recv_node.inner.closed.load(Ordering::Relaxed) => break,
                        Err(_) => continue,
                    }
                }
            }));
        let maintenance = self.clone();
        self.inner
            .tasks
            .lock()
            .unwrap()
            .push(tokio::spawn(async move {
                maintenance.maintenance().await;
            }));
        if bootstrap {
            let node = self.clone();
            self.inner
                .tasks
                .lock()
                .unwrap()
                .push(tokio::spawn(async move {
                    let _ = timeout(Duration::from_secs(25), node.bootstrap()).await;
                    node.inner.ready.store(true, Ordering::Release);
                    node.inner.ready_notify.notify_waiters();
                }));
        } else {
            self.inner.ready.store(true, Ordering::Release);
            self.inner.ready_notify.notify_waiters();
        }
        Ok(())
    }

    pub async fn wait_ready(&self) {
        while !self.inner.ready.load(Ordering::Acquire) {
            let notified = self.inner.ready_notify.notified();
            if self.inner.ready.load(Ordering::Acquire) {
                break;
            }
            notified.await;
        }
    }

    pub async fn stop(&self) {
        self.inner.closed.store(true, Ordering::Relaxed);
        for task in self.inner.tasks.lock().unwrap().drain(..) {
            task.abort();
        }
        self.inner.tx.lock().unwrap().clear();
        self.inner.ready.store(false, Ordering::Release);
    }

    fn datagram_received(&self, data: &[u8], addr: SocketAddr) {
        if self.inner.closed.load(Ordering::Relaxed) {
            return;
        }
        let Ok(msg) = bcode::decode(data) else { return };
        if msg.as_dict().is_none() {
            return;
        }
        match msg.get(b"y").and_then(BValue::as_bytes) {
            Some(b"r") | Some(b"e") => {
                let txid = msg.get(b"t").and_then(BValue::as_bytes).unwrap_or(&[]);
                let pending = self.inner.tx.lock().unwrap().remove(txid);
                let Some(pending) = pending else { return };
                if msg.get(b"y").and_then(BValue::as_bytes) == Some(b"r") {
                    if let Some(response) = msg.get(b"r") {
                        if let Some(nid) = response
                            .get(b"id")
                            .and_then(BValue::as_bytes)
                            .and_then(as_hash20)
                        {
                            self.touch(nid, addr);
                        }
                        let _ = pending.sender.send(response.clone());
                    }
                }
            }
            Some(b"q") => {
                let node = self.clone();
                tokio::spawn(async move { node.on_query(msg, addr).await });
            }
            _ => {}
        }
    }

    async fn query(
        &self,
        addr: SocketAddr,
        name: &str,
        args: BTreeMap<Vec<u8>, BValue>,
        wait: Duration,
    ) -> Option<BValue> {
        if self.inner.closed.load(Ordering::Relaxed) {
            return None;
        }
        let socket = self.inner.socket.get()?.clone();
        let txid = loop {
            let id = random_bytes(2);
            if !self.inner.tx.lock().unwrap().contains_key(&id) {
                break id;
            }
        };
        let (sender, receiver) = oneshot::channel();
        self.inner.tx.lock().unwrap().insert(
            txid.clone(),
            Pending {
                sender,
                expires: Instant::now() + wait,
            },
        );
        let mut a = args;
        a.insert(b"id".to_vec(), BValue::Bytes(self.inner.node_id.to_vec()));
        let payload = bcode::encode(&BValue::Dict(BTreeMap::from([
            (b"t".to_vec(), BValue::Bytes(txid.clone())),
            (b"y".to_vec(), BValue::Bytes(b"q".to_vec())),
            (b"q".to_vec(), BValue::Bytes(name.as_bytes().to_vec())),
            (b"a".to_vec(), BValue::Dict(a)),
        ])));
        let result = match socket.send_to(&payload, addr).await {
            Ok(_) => timeout(wait, receiver).await.ok()?.ok(),
            Err(_) => None,
        };
        self.inner.tx.lock().unwrap().remove(&txid);
        result
    }

    fn touch(&self, nid: Hash20, addr: SocketAddr) {
        if nid == self.inner.node_id {
            return;
        }
        let mut nodes = self.inner.nodes.lock().unwrap();
        if let Some(node) = nodes.get_mut(&nid) {
            node.last_seen = Instant::now();
            node.failed = 0;
            node.addr = addr;
            return;
        }
        if nodes.len() >= MAX_NODES {
            if let Some(oldest) = nodes
                .iter()
                .min_by_key(|(_, n)| n.last_seen)
                .map(|(id, _)| *id)
            {
                nodes.remove(&oldest);
            }
        }
        nodes.insert(nid, Node::new(nid, addr));
    }

    fn closest(&self, target: &Hash20, count: usize) -> Vec<Node> {
        let mut nodes: Vec<Node> = self.inner.nodes.lock().unwrap().values().cloned().collect();
        nodes.sort_by_key(|n| distance(&n.nid, target));
        nodes.truncate(count);
        nodes
    }

    fn pack_nodes(nodes: &[Node]) -> Vec<u8> {
        let mut out = Vec::with_capacity(nodes.len() * 26);
        for node in nodes {
            if let Some(compact) = pack_compact(node.addr) {
                out.extend_from_slice(&node.nid);
                out.extend_from_slice(&compact);
            }
        }
        out
    }

    pub fn parse_nodes(blob: &[u8]) -> Vec<(Hash20, SocketAddr)> {
        let mut out = Vec::new();
        for entry in blob.chunks_exact(26) {
            let nid = entry[..20].try_into().unwrap();
            let ip = Ipv4Addr::new(entry[20], entry[21], entry[22], entry[23]);
            let port = u16::from_be_bytes([entry[24], entry[25]]);
            if port != 0 && !ip.is_unspecified() {
                out.push((nid, SocketAddr::new(IpAddr::V4(ip), port)));
            }
        }
        out
    }

    async fn on_query(&self, msg: BValue, addr: SocketAddr) {
        let Some(t) = msg.get(b"t").and_then(BValue::as_bytes).map(<[u8]>::to_vec) else {
            return;
        };
        let q = msg.get(b"q").and_then(BValue::as_bytes).unwrap_or(&[]);
        let empty = BTreeMap::new();
        let a = msg.get(b"a").and_then(BValue::as_dict).unwrap_or(&empty);
        if let Some(nid) = a
            .get(b"id".as_slice())
            .and_then(BValue::as_bytes)
            .and_then(as_hash20)
        {
            self.touch(nid, addr);
        }
        let mut response = BTreeMap::new();
        let mut error = None;
        match q {
            b"ping" => {}
            b"find_node" => {
                let target = a
                    .get(b"target".as_slice())
                    .and_then(BValue::as_bytes)
                    .and_then(as_hash20)
                    .unwrap_or(self.inner.node_id);
                response.insert(
                    b"nodes".to_vec(),
                    BValue::Bytes(Self::pack_nodes(&self.closest(&target, K))),
                );
            }
            b"get_peers" => {
                let hash = a
                    .get(b"info_hash".as_slice())
                    .and_then(BValue::as_bytes)
                    .and_then(as_hash20);
                response.insert(
                    b"token".to_vec(),
                    BValue::Bytes(self.make_token(addr).to_vec()),
                );
                if let Some(hash) = hash {
                    let now = Instant::now();
                    let values: Vec<BValue> = self
                        .inner
                        .peer_store
                        .lock()
                        .unwrap()
                        .get(&hash)
                        .map(|peers| {
                            peers
                                .iter()
                                .filter(|(_, ts)| now.duration_since(**ts) <= PEER_TTL)
                                .filter_map(|(addr, _)| {
                                    pack_compact(*addr).map(|p| BValue::Bytes(p.to_vec()))
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    if !values.is_empty() {
                        response.insert(b"values".to_vec(), BValue::List(values));
                    }
                }
                if !response.contains_key(b"values".as_slice()) {
                    let target = hash.unwrap_or(self.inner.node_id);
                    response.insert(
                        b"nodes".to_vec(),
                        BValue::Bytes(Self::pack_nodes(&self.closest(&target, K))),
                    );
                }
            }
            b"announce_peer" => {
                let hash = a
                    .get(b"info_hash".as_slice())
                    .and_then(BValue::as_bytes)
                    .and_then(as_hash20);
                let token = a.get(b"token".as_slice()).and_then(BValue::as_bytes);
                if !self.check_token(addr, token) || hash.is_none() {
                    error = Some((203, "Protocol Error"));
                } else {
                    let mut port = a
                        .get(b"port".as_slice())
                        .and_then(BValue::as_int)
                        .and_then(|p| u16::try_from(p).ok())
                        .unwrap_or(0);
                    if a.get(b"implied_port".as_slice())
                        .is_some_and(BValue::is_truthy)
                    {
                        port = addr.port();
                    }
                    if port != 0 {
                        let peer_addr = SocketAddr::new(addr.ip(), port);
                        let mut store = self.inner.peer_store.lock().unwrap();
                        let peers = store.entry(hash.unwrap()).or_default();
                        peers.insert(peer_addr, Instant::now());
                        if peers.len() > 256 {
                            let mut oldest: Vec<(SocketAddr, Instant)> =
                                peers.iter().map(|(a, ts)| (*a, *ts)).collect();
                            oldest.sort_by_key(|(_, ts)| *ts);
                            for (addr, _) in oldest.into_iter().take(64) {
                                peers.remove(&addr);
                            }
                        }
                    }
                }
            }
            _ => error = Some((204, "Method Unknown")),
        }
        let mut reply = BTreeMap::new();
        reply.insert(b"t".to_vec(), BValue::Bytes(t));
        if let Some((code, text)) = error {
            reply.insert(b"y".to_vec(), BValue::Bytes(b"e".to_vec()));
            reply.insert(
                b"e".to_vec(),
                BValue::List(vec![
                    BValue::Int(code),
                    BValue::Bytes(text.as_bytes().to_vec()),
                ]),
            );
        } else {
            response.insert(b"id".to_vec(), BValue::Bytes(self.inner.node_id.to_vec()));
            reply.insert(b"y".to_vec(), BValue::Bytes(b"r".to_vec()));
            reply.insert(b"r".to_vec(), BValue::Dict(response));
        }
        if let Some(socket) = self.inner.socket.get() {
            let _ = socket
                .send_to(&bcode::encode(&BValue::Dict(reply)), addr)
                .await;
        }
    }

    fn rotate_secrets(&self) {
        let mut secrets = self.inner.secrets.lock().unwrap();
        if secrets.at.elapsed() > TOKEN_TTL {
            secrets.values = (secrets.values.1, random_bytes(8).try_into().unwrap());
            secrets.at = Instant::now();
        }
    }

    fn token_for(addr: SocketAddr, secret: &[u8; 8]) -> [u8; 8] {
        let mut hash = Sha1::new();
        hash.update(addr.ip().to_string().as_bytes());
        hash.update(secret);
        let digest: [u8; 20] = hash.finalize().into();
        digest[..8].try_into().unwrap()
    }

    fn make_token(&self, addr: SocketAddr) -> [u8; 8] {
        self.rotate_secrets();
        Self::token_for(addr, &self.inner.secrets.lock().unwrap().values.1)
    }

    fn check_token(&self, addr: SocketAddr, token: Option<&[u8]>) -> bool {
        let Some(token) = token else { return false };
        self.rotate_secrets();
        let secrets = self.inner.secrets.lock().unwrap();
        [secrets.values.0, secrets.values.1]
            .iter()
            .any(|secret| Self::token_for(addr, secret) == token)
    }

    async fn bootstrap(&self) {
        let mut tasks = JoinSet::new();
        for &(host, port) in BOOTSTRAP_NODES {
            let node = self.clone();
            tasks.spawn(async move {
                let addr = lookup_host((host, port))
                    .await
                    .ok()?
                    .find(SocketAddr::is_ipv4)?;
                node.query(addr, "ping", BTreeMap::new(), Duration::from_secs(8))
                    .await
                    .map(|_| addr)
            });
        }
        let mut found = Vec::new();
        while let Some(result) = tasks.join_next().await {
            if let Ok(Some(addr)) = result {
                found.push(addr);
            }
        }
        for addr in found {
            self.find_self(addr).await;
        }
    }

    async fn find_self(&self, addr: SocketAddr) {
        if let Some(response) = self
            .query(
                addr,
                "find_node",
                BTreeMap::from([(
                    b"target".to_vec(),
                    BValue::Bytes(self.inner.node_id.to_vec()),
                )]),
                Duration::from_secs(8),
            )
            .await
        {
            if let Some(blob) = response.get(b"nodes").and_then(BValue::as_bytes) {
                for (nid, addr) in Self::parse_nodes(blob) {
                    self.touch(nid, addr);
                }
            }
        }
    }

    async fn maintenance(&self) {
        let mut bootstrapped_once = false;
        while !self.inner.closed.load(Ordering::Relaxed) {
            let delay = if self.node_count() < 16 { 30 } else { 120 };
            tokio::time::sleep(Duration::from_secs(delay)).await;
            if self.inner.closed.load(Ordering::Relaxed) {
                break;
            }
            if !bootstrapped_once || self.node_count() < 16 {
                let node = self.clone();
                let _ = timeout(
                    Duration::from_secs(20),
                    async move { node.bootstrap().await },
                )
                .await;
                bootstrapped_once = true;
            }
            let stale: Vec<Node> = {
                let now = Instant::now();
                self.inner
                    .nodes
                    .lock()
                    .unwrap()
                    .values()
                    .filter(|n| now.duration_since(n.last_seen) > Duration::from_secs(300))
                    .take(16)
                    .cloned()
                    .collect()
            };
            for mut node in stale {
                if self
                    .query(node.addr, "ping", BTreeMap::new(), Duration::from_secs(8))
                    .await
                    .is_none()
                {
                    node.failed += 1;
                    if node.failed >= 2 {
                        self.inner.nodes.lock().unwrap().remove(&node.nid);
                    } else if let Some(current) =
                        self.inner.nodes.lock().unwrap().get_mut(&node.nid)
                    {
                        current.failed = node.failed;
                    }
                }
            }
            let now = Instant::now();
            self.inner.peer_store.lock().unwrap().retain(|_, peers| {
                peers.retain(|_, ts| now.duration_since(*ts) <= PEER_TTL);
                !peers.is_empty()
            });
            self.inner
                .tx
                .lock()
                .unwrap()
                .retain(|_, pending| pending.expires >= now);
        }
    }

    pub async fn lookup(&self, info_hash: &Hash20, announce: bool) -> Vec<SocketAddr> {
        let mut queried = HashSet::new();
        let mut peers = HashSet::new();
        let mut tokens = HashMap::new();
        for _round in 0..12 {
            let mut candidates: Vec<Node> = self
                .closest(info_hash, 32)
                .into_iter()
                .filter(|n| !queried.contains(&n.addr))
                .collect();
            if candidates.is_empty() {
                break;
            }
            candidates.sort_by_key(|n| distance(&n.nid, info_hash));
            candidates.truncate(K);
            let mut tasks = JoinSet::new();
            for node in candidates {
                let dht = self.clone();
                let target = *info_hash;
                tasks.spawn(async move {
                    let response = dht
                        .query(
                            node.addr,
                            "get_peers",
                            BTreeMap::from([(
                                b"info_hash".to_vec(),
                                BValue::Bytes(target.to_vec()),
                            )]),
                            Duration::from_secs(6),
                        )
                        .await;
                    (node, response)
                });
            }
            let mut progressed = false;
            while let Some(result) = tasks.join_next().await {
                let Ok((mut node, response)) = result else {
                    continue;
                };
                queried.insert(node.addr);
                let Some(response) = response else {
                    node.failed += 1;
                    if let Some(current) = self.inner.nodes.lock().unwrap().get_mut(&node.nid) {
                        current.failed = node.failed;
                    }
                    continue;
                };
                if let Some(token) = response.get(b"token").and_then(BValue::as_bytes) {
                    tokens.insert(node.addr, token.to_vec());
                }
                if let Some(values) = response.get(b"values").and_then(BValue::as_list) {
                    for value in values.iter().filter_map(BValue::as_bytes) {
                        if value.len() == 6 {
                            peers.extend(unpack_compact(value));
                        }
                    }
                }
                if let Some(blob) = response.get(b"nodes").and_then(BValue::as_bytes) {
                    for (nid, addr) in Self::parse_nodes(blob) {
                        self.touch(nid, addr);
                        progressed = true;
                    }
                }
            }
            if peers.is_empty() && !progressed && queried.len() >= 24 {
                break;
            }
        }
        if announce {
            let mut tasks = JoinSet::new();
            for node in self
                .closest(info_hash, K)
                .into_iter()
                .filter(|n| tokens.contains_key(&n.addr))
            {
                let dht = self.clone();
                let token = tokens[&node.addr].clone();
                let target = *info_hash;
                tasks.spawn(async move {
                    dht.query(
                        node.addr,
                        "announce_peer",
                        BTreeMap::from([
                            (b"info_hash".to_vec(), BValue::Bytes(target.to_vec())),
                            (b"port".to_vec(), BValue::Int(i64::from(dht.port()))),
                            (b"token".to_vec(), BValue::Bytes(token)),
                            (b"implied_port".to_vec(), BValue::Int(1)),
                        ]),
                        Duration::from_secs(8),
                    )
                    .await
                });
            }
            while tasks.join_next().await.is_some() {}
        }
        peers.into_iter().collect()
    }

    pub fn stored_peers(&self, info_hash: &Hash20) -> Vec<SocketAddr> {
        let now = Instant::now();
        self.inner
            .peer_store
            .lock()
            .unwrap()
            .get(info_hash)
            .map(|peers| {
                peers
                    .iter()
                    .filter(|(_, ts)| now.duration_since(**ts) <= PEER_TTL)
                    .map(|(addr, _)| *addr)
                    .collect()
            })
            .unwrap_or_default()
    }
}

fn bind_udp(port: u16) -> std::io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows::Win32::Networking::WinSock::{
            SO_EXCLUSIVEADDRUSE, SOCKET, SOL_SOCKET, setsockopt,
        };
        let enabled = 1i32;
        let result = unsafe {
            setsockopt(
                SOCKET(socket.as_raw_socket() as usize),
                SOL_SOCKET,
                SO_EXCLUSIVEADDRUSE,
                Some(&enabled.to_ne_bytes()),
            )
        };
        if result != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    socket.set_nonblocking(true)?;
    socket.bind(&SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port).into())?;
    UdpSocket::from_std(socket.into())
}

fn distance(a: &Hash20, b: &Hash20) -> Hash20 {
    let mut out = [0u8; 20];
    for i in 0..20 {
        out[i] = a[i] ^ b[i];
    }
    out
}

fn as_hash20(bytes: &[u8]) -> Option<Hash20> {
    bytes.try_into().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nodes_compact_roundtrip() {
        let nodes = vec![
            Node::new([1; 20], "127.0.0.1:6881".parse().unwrap()),
            Node::new([2; 20], "10.20.30.40:51413".parse().unwrap()),
        ];
        let packed = Dht::pack_nodes(&nodes);
        assert_eq!(packed.len(), 52);
        assert_eq!(
            Dht::parse_nodes(&packed),
            vec![([1; 20], nodes[0].addr), ([2; 20], nodes[1].addr)]
        );
        assert!(Dht::parse_nodes(&[0; 25]).is_empty());
    }

    #[test]
    fn tokens_are_bound_to_address() {
        let dht = Dht::new(0);
        let addr = "127.0.0.1:5000".parse().unwrap();
        let token = dht.make_token(addr);
        assert!(dht.check_token(addr, Some(&token)));
        assert!(!dht.check_token("127.0.0.2:5000".parse().unwrap(), Some(&token)));
        assert!(!dht.check_token(addr, None));
    }

    #[tokio::test]
    async fn local_get_peers_announce_and_lookup() {
        let first = Dht::new(0);
        let second = Dht::new(0);
        first.start_with_bootstrap(false).await.unwrap();
        second.start_with_bootstrap(false).await.unwrap();
        let second_addr: SocketAddr = format!("127.0.0.1:{}", second.port()).parse().unwrap();
        first.touch(second.node_id(), second_addr);
        let hash = [9u8; 20];

        let found = first.lookup(&hash, false).await;
        assert!(found.is_empty());
        let response = first
            .query(
                second_addr,
                "get_peers",
                BTreeMap::from([(b"info_hash".to_vec(), BValue::Bytes(hash.to_vec()))]),
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        let token = response.get(b"token").unwrap().as_bytes().unwrap().to_vec();
        let announced = first
            .query(
                second_addr,
                "announce_peer",
                BTreeMap::from([
                    (b"info_hash".to_vec(), BValue::Bytes(hash.to_vec())),
                    (b"port".to_vec(), BValue::Int(51413)),
                    (b"token".to_vec(), BValue::Bytes(token)),
                ]),
                Duration::from_secs(2),
            )
            .await;
        assert!(announced.is_some());
        assert_eq!(
            second.stored_peers(&hash),
            vec!["127.0.0.1:51413".parse().unwrap()]
        );
        assert_eq!(
            first.lookup(&hash, false).await,
            vec!["127.0.0.1:51413".parse().unwrap()]
        );
        assert!(first.node_count() >= 1);

        first.stop().await;
        second.stop().await;
    }
}
