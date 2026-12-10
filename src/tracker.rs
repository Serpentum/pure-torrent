//! Анонс трекерам: HTTP(S) и UDP (BEP 15).

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use tokio::net::{UdpSocket, lookup_host};
use tokio::time::timeout;

use crate::bcode::{self, BValue};
use crate::util::random_bytes;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackerError(pub String);

impl fmt::Display for TrackerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TrackerError {}

#[derive(Debug, Clone, Copy, Default)]
pub struct AnnounceStats {
    pub uploaded: u64,
    pub downloaded: u64,
    pub left: u64,
}

fn esc(raw: &[u8]) -> String {
    let mut out = String::with_capacity(raw.len() * 3);
    for b in raw {
        out.push_str(&format!("%{b:02x}"));
    }
    out
}

pub fn unpack_compact(blob: &[u8]) -> Vec<SocketAddr> {
    blob.chunks_exact(6)
        .filter_map(|entry| {
            let port = u16::from_be_bytes([entry[4], entry[5]]);
            (port != 0).then(|| {
                SocketAddr::new(
                    IpAddr::V4(Ipv4Addr::new(entry[0], entry[1], entry[2], entry[3])),
                    port,
                )
            })
        })
        .collect()
}

pub fn pack_compact(addr: SocketAddr) -> Option<[u8; 6]> {
    let IpAddr::V4(ip) = addr.ip() else {
        return None;
    };
    let mut out = [0u8; 6];
    out[..4].copy_from_slice(&ip.octets());
    out[4..].copy_from_slice(&addr.port().to_be_bytes());
    Some(out)
}

fn clamp(v: Option<&BValue>, default: i64, lo: i64, hi: i64) -> i64 {
    as_int(v).unwrap_or(default).clamp(lo, hi)
}

fn as_int(v: Option<&BValue>) -> Option<i64> {
    match v {
        Some(BValue::Int(n)) => Some(*n),
        Some(BValue::Bytes(b)) => std::str::from_utf8(b).ok()?.trim().parse().ok(),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub struct Tracker {
    pub url: String,
    pub info_hash: [u8; 20],
    pub peer_id: [u8; 20],
    pub port: u16,
    pub key: u32,
    pub interval: u64,
    pub seeds: u64,
    pub leeches: u64,
}

impl Tracker {
    pub fn new(
        url: impl Into<String>,
        info_hash: [u8; 20],
        peer_id: [u8; 20],
        port: u16,
        key: u32,
    ) -> Self {
        Self {
            url: url.into(),
            info_hash,
            peer_id,
            port,
            key,
            interval: 1800,
            seeds: 0,
            leeches: 0,
        }
    }

    pub async fn announce(
        &mut self,
        event: &str,
        stats: AnnounceStats,
    ) -> Result<Vec<SocketAddr>, TrackerError> {
        if self
            .url
            .get(..6)
            .is_some_and(|s| s.eq_ignore_ascii_case("udp://"))
        {
            self.udp(event, stats).await
        } else if self
            .url
            .get(..7)
            .is_some_and(|s| s.eq_ignore_ascii_case("http://"))
            || self
                .url
                .get(..8)
                .is_some_and(|s| s.eq_ignore_ascii_case("https://"))
        {
            self.http(event, stats).await
        } else {
            Err(TrackerError(format!("неизвестная схема url: {}", self.url)))
        }
    }

    async fn http(
        &mut self,
        event: &str,
        stats: AnnounceStats,
    ) -> Result<Vec<SocketAddr>, TrackerError> {
        let mut query = vec![
            format!("info_hash={}", esc(&self.info_hash)),
            format!("peer_id={}", esc(&self.peer_id)),
            format!("port={}", self.port),
            format!("uploaded={}", stats.uploaded),
            format!("downloaded={}", stats.downloaded),
            format!("left={}", stats.left),
            "compact=1".into(),
            "no_peer_id=1".into(),
            "numwant=50".into(),
            format!("key={:08x}", self.key),
        ];
        if !event.is_empty() {
            query.push(format!("event={event}"));
        }
        let url = format!(
            "{}{}{}",
            self.url,
            if self.url.contains('?') { '&' } else { '?' },
            query.join("&")
        );
        let data = tokio::task::spawn_blocking(move || {
            let config = ureq::Agent::config_builder()
                .timeout_global(Some(Duration::from_secs(10)))
                .tls_config(
                    ureq::tls::TlsConfig::builder()
                        .provider(ureq::tls::TlsProvider::NativeTls)
                        .build(),
                )
                .build();
            let agent = ureq::Agent::new_with_config(config);
            let mut response = agent
                .get(&url)
                .header("User-Agent", "PureTorrent/1.0")
                .call()
                .map_err(|e| TrackerError(format!("http: {e}")))?;
            response
                .body_mut()
                .with_config()
                .limit(1 << 20)
                .read_to_vec()
                .map_err(|e| TrackerError(format!("http: {e}")))
        })
        .await
        .map_err(|e| TrackerError(format!("http: {e}")))??;
        self.parse_http_response(&data)
    }

    fn parse_http_response(&mut self, data: &[u8]) -> Result<Vec<SocketAddr>, TrackerError> {
        let response =
            bcode::decode(data).map_err(|e| TrackerError(format!("ответ не bencode: {e}")))?;
        let dict = response
            .as_dict()
            .ok_or_else(|| TrackerError("ответ трекера не словарь".into()))?;
        if let Some(BValue::Bytes(reason)) = dict.get(b"failure reason".as_slice()) {
            return Err(TrackerError(format!(
                "трекер: {}",
                String::from_utf8_lossy(reason)
            )));
        }
        let mut peers = Vec::new();
        match dict.get(b"peers".as_slice()) {
            Some(BValue::Bytes(blob)) => peers.extend(unpack_compact(blob)),
            Some(BValue::List(items)) => {
                for item in items {
                    let Some(ip) = item.get(b"ip").and_then(BValue::as_bytes) else {
                        continue;
                    };
                    let Ok(ip) = std::str::from_utf8(ip) else {
                        continue;
                    };
                    let Ok(ip) = ip.parse::<IpAddr>() else {
                        continue;
                    };
                    let Some(port) = as_int(item.get(b"port")).and_then(|p| u16::try_from(p).ok())
                    else {
                        continue;
                    };
                    peers.push(SocketAddr::new(ip, port));
                }
            }
            _ => {}
        }
        if let Some(BValue::Bytes(blob)) = dict.get(b"peers6".as_slice()) {
            for entry in blob.chunks_exact(18) {
                let port = u16::from_be_bytes([entry[16], entry[17]]);
                if port == 0 {
                    continue;
                }
                let mut octets = [0u8; 16];
                octets.copy_from_slice(&entry[..16]);
                peers.push(SocketAddr::new(IpAddr::V6(octets.into()), port));
            }
        }
        self.interval = clamp(dict.get(b"interval".as_slice()), 1800, 60, 3600) as u64;
        self.seeds = as_int(dict.get(b"complete".as_slice())).unwrap_or(0).max(0) as u64;
        self.leeches = as_int(dict.get(b"incomplete".as_slice()))
            .unwrap_or(0)
            .max(0) as u64;
        Ok(peers)
    }

    async fn udp(
        &mut self,
        event: &str,
        stats: AnnounceStats,
    ) -> Result<Vec<SocketAddr>, TrackerError> {
        let (host, port) = udp_host_port(&self.url)?;
        let addr = lookup_host((host.as_str(), port))
            .await
            .map_err(|e| TrackerError(format!("dns: {e}")))?
            .find(SocketAddr::is_ipv4)
            .ok_or_else(|| TrackerError("dns: нет IPv4-адреса".into()))?;
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
            .await
            .map_err(|e| TrackerError(format!("udp: {e}")))?;
        socket
            .connect(addr)
            .await
            .map_err(|e| TrackerError(format!("udp: {e}")))?;
        let connection_id = self.udp_connect(&socket).await?;
        self.udp_announce(&socket, connection_id, event, stats)
            .await
    }

    async fn udp_connect(&self, socket: &UdpSocket) -> Result<u64, TrackerError> {
        for attempt in 0..2 {
            let tx = random_u32();
            let mut packet = Vec::with_capacity(16);
            packet.extend_from_slice(&0x41727101980u64.to_be_bytes());
            packet.extend_from_slice(&0u32.to_be_bytes());
            packet.extend_from_slice(&tx.to_be_bytes());
            socket
                .send(&packet)
                .await
                .map_err(|e| TrackerError(format!("udp connect: {e}")))?;
            let mut buf = [0u8; 2048];
            match timeout(Duration::from_secs(15), socket.recv(&mut buf)).await {
                Ok(Ok(n)) if n >= 16 => {
                    let action = u32::from_be_bytes(buf[..4].try_into().unwrap());
                    let recv_tx = u32::from_be_bytes(buf[4..8].try_into().unwrap());
                    if action == 0 && recv_tx == tx {
                        return Ok(u64::from_be_bytes(buf[8..16].try_into().unwrap()));
                    }
                }
                Ok(Err(e)) if attempt == 1 => {
                    return Err(TrackerError(format!("udp connect: {e}")));
                }
                Err(_) if attempt == 1 => {
                    return Err(TrackerError("udp connect: истёк таймаут".into()));
                }
                _ => {}
            }
        }
        Err(TrackerError("udp connect: нет ответа".into()))
    }

    async fn udp_announce(
        &mut self,
        socket: &UdpSocket,
        connection_id: u64,
        event: &str,
        stats: AnnounceStats,
    ) -> Result<Vec<SocketAddr>, TrackerError> {
        let code = match event {
            "started" => 2u32,
            "completed" => 1,
            "stopped" => 3,
            _ => 0,
        };
        for attempt in 0..2 {
            let tx = random_u32();
            let mut packet = Vec::with_capacity(98);
            packet.extend_from_slice(&connection_id.to_be_bytes());
            packet.extend_from_slice(&1u32.to_be_bytes());
            packet.extend_from_slice(&tx.to_be_bytes());
            packet.extend_from_slice(&self.info_hash);
            packet.extend_from_slice(&self.peer_id);
            packet.extend_from_slice(&stats.downloaded.to_be_bytes());
            packet.extend_from_slice(&stats.left.to_be_bytes());
            packet.extend_from_slice(&stats.uploaded.to_be_bytes());
            packet.extend_from_slice(&code.to_be_bytes());
            packet.extend_from_slice(&0u32.to_be_bytes());
            packet.extend_from_slice(&(self.key & 0x7fff_ffff).to_be_bytes());
            packet.extend_from_slice(&(-1i32).to_be_bytes());
            packet.extend_from_slice(&self.port.to_be_bytes());
            socket
                .send(&packet)
                .await
                .map_err(|e| TrackerError(format!("udp announce: {e}")))?;
            let mut buf = [0u8; 4096];
            match timeout(Duration::from_secs(15), socket.recv(&mut buf)).await {
                Ok(Ok(n)) if n >= 20 => {
                    let action = u32::from_be_bytes(buf[..4].try_into().unwrap());
                    let recv_tx = u32::from_be_bytes(buf[4..8].try_into().unwrap());
                    if action == 1 && recv_tx == tx {
                        let interval = u32::from_be_bytes(buf[8..12].try_into().unwrap());
                        self.leeches = u32::from_be_bytes(buf[12..16].try_into().unwrap()) as u64;
                        self.seeds = u32::from_be_bytes(buf[16..20].try_into().unwrap()) as u64;
                        self.interval =
                            u64::from(if interval == 0 { 1800 } else { interval }).clamp(60, 3600);
                        return Ok(unpack_compact(&buf[20..n]));
                    }
                    if action == 3 {
                        return Err(TrackerError(format!(
                            "трекер: {}",
                            String::from_utf8_lossy(&buf[20..n])
                        )));
                    }
                }
                Ok(Err(e)) if attempt == 1 => {
                    return Err(TrackerError(format!("udp announce: {e}")));
                }
                Err(_) if attempt == 1 => {
                    return Err(TrackerError("udp announce: истёк таймаут".into()));
                }
                _ => {}
            }
        }
        Err(TrackerError("udp announce: нет ответа".into()))
    }
}

fn udp_host_port(url: &str) -> Result<(String, u16), TrackerError> {
    let rest = url
        .get(6..)
        .ok_or_else(|| TrackerError("битый udp-url".into()))?;
    let authority = rest.split('/').next().unwrap_or("");
    let (host, port) = authority
        .rsplit_once(':')
        .ok_or_else(|| TrackerError("битый udp-url".into()))?;
    if host.is_empty() {
        return Err(TrackerError("битый udp-url".into()));
    }
    let port = port
        .parse()
        .map_err(|_| TrackerError("битый udp-url".into()))?;
    if port == 0 {
        return Err(TrackerError("битый udp-url".into()));
    }
    Ok((host.trim_matches(['[', ']']).to_string(), port))
}

fn random_u32() -> u32 {
    random_bytes(4).try_into().map(u32::from_be_bytes).unwrap()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn dict(items: Vec<(&[u8], BValue)>) -> BValue {
        BValue::Dict(
            items
                .into_iter()
                .map(|(k, v)| (k.to_vec(), v))
                .collect::<BTreeMap<_, _>>(),
        )
    }

    #[test]
    fn compact_peers_skip_zero_ports_and_trailing_bytes() {
        let peers = unpack_compact(&[127, 0, 0, 1, 0x1f, 0x90, 10, 0, 0, 2, 0, 0, 1, 2]);
        assert_eq!(peers, vec!["127.0.0.1:8080".parse().unwrap()]);
        assert_eq!(pack_compact(peers[0]), Some([127, 0, 0, 1, 0x1f, 0x90]));
        assert_eq!(pack_compact("[::1]:80".parse().unwrap()), None);
    }

    #[test]
    fn http_response_supports_compact_dictionary_and_ipv6_peers() {
        let mut compact6 = vec![0u8; 16];
        compact6[15] = 1;
        compact6.extend_from_slice(&6881u16.to_be_bytes());
        let response = dict(vec![
            (b"interval", 2.into()),
            (b"complete", 4.into()),
            (b"incomplete", 7.into()),
            (b"peers", BValue::Bytes(vec![127, 0, 0, 1, 0x1a, 0xe1])),
            (b"peers6", BValue::Bytes(compact6)),
        ]);
        let mut tracker = Tracker::new("http://localhost", [1; 20], [2; 20], 6881, 3);
        let peers = tracker
            .parse_http_response(&bcode::encode(&response))
            .unwrap();
        assert_eq!(
            peers,
            vec![
                "127.0.0.1:6881".parse().unwrap(),
                "[::1]:6881".parse().unwrap()
            ]
        );
        assert_eq!(tracker.interval, 60);
        assert_eq!((tracker.seeds, tracker.leeches), (4, 7));
    }

    #[test]
    fn http_failure_is_reported() {
        let response = dict(vec![(
            b"failure reason",
            BValue::Bytes("плохой хэш".into()),
        )]);
        let mut tracker = Tracker::new("http://localhost", [1; 20], [2; 20], 6881, 3);
        assert_eq!(
            tracker
                .parse_http_response(&bcode::encode(&response))
                .unwrap_err()
                .0,
            "трекер: плохой хэш"
        );
    }

    #[test]
    fn udp_url_parsing() {
        assert_eq!(
            udp_host_port("udp://tracker.example:6969/announce").unwrap(),
            ("tracker.example".into(), 6969)
        );
        assert!(udp_host_port("udp://tracker.example/announce").is_err());
        assert!(udp_host_port("udp://:6969").is_err());
    }
}
