//! Peer-wire протокол (BEP 3) + расширения BEP 10/9 + MSE-хендшейк.

use std::collections::BTreeMap;
use std::fmt;
use std::net::SocketAddr;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::bcode::{self, BValue};
use crate::mse::{self, CryptoMode, MseError, Rc4};

pub const PROTO_NAME: &[u8; 19] = b"BitTorrent protocol";
pub const RESERVED: &[u8; 8] = b"\x00\x00\x00\x00\x00\x10\x00\x01";
pub const PIPELINE: usize = 6;
pub const KEEPALIVE_IDLE: Duration = Duration::from_secs(60);
pub const READ_TIMEOUT: Duration = Duration::from_secs(120);
pub const MAX_MSG: usize = 4 * 1024 * 1024;

pub const MSG_CHOKE: u8 = 0;
pub const MSG_UNCHOKE: u8 = 1;
pub const MSG_INTERESTED: u8 = 2;
pub const MSG_NOT_INTERESTED: u8 = 3;
pub const MSG_HAVE: u8 = 4;
pub const MSG_BITFIELD: u8 = 5;
pub const MSG_REQUEST: u8 = 6;
pub const MSG_PIECE: u8 = 7;
pub const MSG_CANCEL: u8 = 8;
pub const MSG_PORT: u8 = 9;
pub const MSG_EXTENDED: u8 = 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerError(pub String);

impl fmt::Display for PeerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PeerError {}

impl From<std::io::Error> for PeerError {
    fn from(e: std::io::Error) -> Self {
        Self(e.to_string())
    }
}

impl From<MseError> for PeerError {
    fn from(e: MseError) -> Self {
        Self(e.0)
    }
}

pub fn plain_handshake(info_hash: &[u8; 20], peer_id: &[u8; 20]) -> Vec<u8> {
    let mut out = Vec::with_capacity(68);
    out.push(19);
    out.extend_from_slice(PROTO_NAME);
    out.extend_from_slice(RESERVED);
    out.extend_from_slice(info_hash);
    out.extend_from_slice(peer_id);
    out
}

pub fn valid_handshake(head: &[u8], info_hash: &[u8; 20]) -> bool {
    head.len() >= 68 && head[0] == 19 && &head[1..20] == PROTO_NAME && &head[28..48] == info_hash
}

pub struct PeerConnection {
    stream: TcpStream,
    pre: Vec<u8>,
    read_rc4: Option<Rc4>,
    write_rc4: Option<Rc4>,
}

impl PeerConnection {
    pub async fn outgoing(
        addr: SocketAddr,
        info_hash: &[u8; 20],
        peer_id: &[u8; 20],
        encrypt: bool,
    ) -> Result<Self, PeerError> {
        let modes = if encrypt {
            [true, false].as_slice()
        } else {
            [false].as_slice()
        };
        let mut last_error = None;
        for &use_mse in modes {
            match Self::outgoing_once(addr, info_hash, peer_id, use_mse).await {
                Ok(connection) => return Ok(connection),
                Err(e) => last_error = Some(e),
            }
        }
        Err(last_error.unwrap_or_else(|| PeerError("нет соединения".into())))
    }

    async fn outgoing_once(
        addr: SocketAddr,
        info_hash: &[u8; 20],
        peer_id: &[u8; 20],
        use_mse: bool,
    ) -> Result<Self, PeerError> {
        let stream = timeout(Duration::from_secs(10), TcpStream::connect(addr))
            .await
            .map_err(|_| PeerError(format!("нет соединения: таймаут {addr}")))?
            .map_err(|e| PeerError(format!("нет соединения: {e}")))?;
        stream.set_nodelay(true).ok();
        let ours = plain_handshake(info_hash, peer_id);
        let mut connection = Self {
            stream,
            pre: Vec::new(),
            read_rc4: None,
            write_rc4: None,
        };
        if use_mse {
            let (mut reader, mut writer) = connection.stream.split();
            let result = mse::initiate(
                &mut reader,
                &mut writer,
                info_hash,
                &ours,
                Duration::from_secs(20),
            )
            .await?;
            connection.apply_mse(result.mode, result.pending, result.rc4);
        } else {
            connection.stream.write_all(&ours).await?;
        }
        connection.verify_remote_handshake(info_hash).await?;
        Ok(connection)
    }

    pub async fn incoming(
        mut stream: TcpStream,
        info_hashes: &[[u8; 20]],
        peer_id: &[u8; 20],
        encrypt: bool,
    ) -> Result<(Self, [u8; 20]), PeerError> {
        stream.set_nodelay(true).ok();
        let mut first = [0u8; 1];
        timeout(Duration::from_secs(20), stream.read_exact(&mut first))
            .await
            .map_err(|_| PeerError("таймаут входящего хендшейка".into()))??;
        let mut connection = Self {
            stream,
            pre: Vec::new(),
            read_rc4: None,
            write_rc4: None,
        };
        let info_hash;
        if first[0] == 19 {
            let mut head = vec![0u8; 68];
            head[0] = first[0];
            timeout(
                Duration::from_secs(20),
                connection.stream.read_exact(&mut head[1..]),
            )
            .await
            .map_err(|_| PeerError("таймаут входящего хендшейка".into()))??;
            if head[1..20] != PROTO_NAME[..] {
                return Err(PeerError("не BitTorrent-протокол".into()));
            }
            info_hash = head[28..48].try_into().unwrap();
            if !info_hashes.contains(&info_hash) {
                return Err(PeerError("неизвестный info_hash".into()));
            }
            let ours = plain_handshake(&info_hash, peer_id);
            connection.stream.write_all(&ours).await?;
        } else {
            if !encrypt {
                return Err(PeerError("MSE отключён".into()));
            }
            let (mut reader, mut writer) = connection.stream.split();
            let result = timeout(
                Duration::from_secs(30),
                mse::respond(
                    &mut reader,
                    &mut writer,
                    info_hashes,
                    &first,
                    Duration::from_secs(30),
                ),
            )
            .await
            .map_err(|_| PeerError("таймаут MSE".into()))??;
            info_hash = result.info_hash;
            if !valid_handshake(&result.remote_ia, &info_hash) {
                return Err(PeerError("битый IA в MSE".into()));
            }
            connection.apply_mse(result.mode, result.pending, result.rc4);
            let ours = plain_handshake(&info_hash, peer_id);
            connection.send_raw(&ours).await?;
        }
        Ok((connection, info_hash))
    }

    fn apply_mse(&mut self, mode: CryptoMode, pending: Vec<u8>, rc4: Option<(Rc4, Rc4)>) {
        if mode == CryptoMode::Rc4 {
            let (write, read) = rc4.expect("RC4-режим без ключей");
            self.write_rc4 = Some(write);
            self.read_rc4 = Some(read);
            self.pre = self.read_rc4.as_mut().unwrap().crypt(&pending);
        } else {
            self.pre = pending;
        }
    }

    async fn verify_remote_handshake(&mut self, info_hash: &[u8; 20]) -> Result<(), PeerError> {
        let head = self.read_ex(68, Duration::from_secs(15)).await?;
        if head[0] != 19 || head[1..20] != PROTO_NAME[..] {
            return Err(PeerError("не BitTorrent-протокол".into()));
        }
        if head[28..48] != info_hash[..] {
            return Err(PeerError("не тот info_hash".into()));
        }
        Ok(())
    }

    async fn read_ex(&mut self, n: usize, wait: Duration) -> Result<Vec<u8>, PeerError> {
        while self.pre.len() < n {
            let mut chunk = [0u8; 16 * 1024];
            let read = timeout(wait, self.stream.read(&mut chunk))
                .await
                .map_err(|_| PeerError("таймаут чтения".into()))??;
            if read == 0 {
                return Err(PeerError("соединение закрыто".into()));
            }
            let mut chunk = chunk[..read].to_vec();
            if let Some(dec) = &mut self.read_rc4 {
                dec.crypt_in_place(&mut chunk);
            }
            self.pre.extend_from_slice(&chunk);
        }
        Ok(self.pre.drain(..n).collect())
    }

    pub async fn read_message(&mut self) -> Result<Option<(u8, Vec<u8>)>, PeerError> {
        let header = self.read_ex(4, READ_TIMEOUT).await?;
        let n = u32::from_be_bytes(header.try_into().unwrap()) as usize;
        if n == 0 {
            return Ok(None);
        }
        if n > MAX_MSG {
            return Err(PeerError("сообщение слишком большое".into()));
        }
        let payload = self.read_ex(n, READ_TIMEOUT).await?;
        Ok(Some((payload[0], payload[1..].to_vec())))
    }

    pub async fn send_raw(&mut self, data: &[u8]) -> Result<(), PeerError> {
        let encrypted = match &mut self.write_rc4 {
            Some(enc) => enc.crypt(data),
            None => data.to_vec(),
        };
        self.stream
            .write_all(&encrypted)
            .await
            .map_err(PeerError::from)
    }

    pub async fn send_message(&mut self, mid: u8, payload: &[u8]) -> Result<(), PeerError> {
        let mut data = Vec::with_capacity(5 + payload.len());
        data.extend_from_slice(&((payload.len() + 1) as u32).to_be_bytes());
        data.push(mid);
        data.extend_from_slice(payload);
        self.send_raw(&data).await
    }

    pub async fn send_keepalive(&mut self) -> Result<(), PeerError> {
        self.send_raw(&0u32.to_be_bytes()).await
    }

    pub async fn send_have(&mut self, piece: u32) -> Result<(), PeerError> {
        self.send_message(MSG_HAVE, &piece.to_be_bytes()).await
    }

    pub async fn send_request(
        &mut self,
        piece: u32,
        begin: u32,
        length: u32,
    ) -> Result<(), PeerError> {
        let mut payload = Vec::with_capacity(12);
        payload.extend_from_slice(&piece.to_be_bytes());
        payload.extend_from_slice(&begin.to_be_bytes());
        payload.extend_from_slice(&length.to_be_bytes());
        self.send_message(MSG_REQUEST, &payload).await
    }

    pub async fn send_piece(
        &mut self,
        piece: u32,
        begin: u32,
        data: &[u8],
    ) -> Result<(), PeerError> {
        let mut payload = Vec::with_capacity(8 + data.len());
        payload.extend_from_slice(&piece.to_be_bytes());
        payload.extend_from_slice(&begin.to_be_bytes());
        payload.extend_from_slice(data);
        self.send_message(MSG_PIECE, &payload).await
    }

    pub async fn shutdown(&mut self) {
        let _ = self.stream.shutdown().await;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionHandshake {
    pub extensions: BTreeMap<Vec<u8>, i64>,
    pub metadata_size: usize,
}

impl ExtensionHandshake {
    pub fn ut_metadata(&self) -> Option<u8> {
        self.extensions
            .get(b"ut_metadata".as_slice())
            .and_then(|id| u8::try_from(*id).ok())
            .filter(|id| *id != 0)
    }
}

pub fn extended_handshake(listen_port: u16, metadata_size: Option<usize>) -> Vec<u8> {
    let mut m = BTreeMap::new();
    m.insert(b"ut_metadata".to_vec(), BValue::Int(1));
    let mut dict = BTreeMap::new();
    dict.insert(b"m".to_vec(), BValue::Dict(m));
    dict.insert(b"v".to_vec(), BValue::Bytes(b"PureTorrent 1.0".to_vec()));
    dict.insert(b"p".to_vec(), BValue::Int(i64::from(listen_port)));
    dict.insert(b"reqq".to_vec(), BValue::Int(250));
    if let Some(size) = metadata_size {
        dict.insert(b"metadata_size".to_vec(), BValue::Int(size as i64));
    }
    bcode::encode(&BValue::Dict(dict))
}

pub fn parse_extended_handshake(data: &[u8]) -> Option<ExtensionHandshake> {
    let (value, _) = bcode::decode_prefix(data, 0).ok()?;
    let dict = value.as_dict()?;
    let extensions = dict
        .get(b"m".as_slice())
        .and_then(BValue::as_dict)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_int().map(|n| (k.clone(), n)))
                .collect()
        })
        .unwrap_or_default();
    let metadata_size = dict
        .get(b"metadata_size".as_slice())
        .and_then(BValue::as_int)
        .filter(|n| *n > 0 && *n <= 32 * 1024 * 1024)
        .unwrap_or(0) as usize;
    Some(ExtensionHandshake {
        extensions,
        metadata_size,
    })
}

pub fn metadata_message(
    msg_type: u8,
    piece: u32,
    total_size: Option<usize>,
    raw: &[u8],
) -> Vec<u8> {
    let mut dict = BTreeMap::new();
    dict.insert(b"msg_type".to_vec(), BValue::Int(i64::from(msg_type)));
    dict.insert(b"piece".to_vec(), BValue::Int(i64::from(piece)));
    if let Some(size) = total_size {
        dict.insert(b"total_size".to_vec(), BValue::Int(size as i64));
    }
    let mut out = bcode::encode(&BValue::Dict(dict));
    out.extend_from_slice(raw);
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataMessage {
    pub msg_type: i64,
    pub piece: u32,
    pub total_size: usize,
    pub raw: Vec<u8>,
}

pub fn parse_metadata_message(data: &[u8]) -> Option<MetadataMessage> {
    let (value, consumed) = bcode::decode_prefix(data, 0).ok()?;
    value.as_dict()?;
    let msg_type = value.get(b"msg_type")?.as_int()?;
    let piece = u32::try_from(value.get(b"piece").and_then(BValue::as_int).unwrap_or(0)).ok()?;
    let total_size = usize::try_from(
        value
            .get(b"total_size")
            .and_then(BValue::as_int)
            .unwrap_or(0),
    )
    .unwrap_or(0);
    Some(MetadataMessage {
        msg_type,
        piece,
        total_size,
        raw: data[consumed..].to_vec(),
    })
}

pub fn bit_has(bf: &[u8], i: u32) -> bool {
    bf.get((i >> 3) as usize)
        .is_some_and(|b| b & (0x80 >> (i & 7)) != 0)
}

pub fn bit_or(bf: &mut [u8], i: u32) {
    if let Some(b) = bf.get_mut((i >> 3) as usize) {
        *b |= 0x80 >> (i & 7);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_handshake_layout() {
        let head = plain_handshake(&[1; 20], &[2; 20]);
        assert_eq!(head.len(), 68);
        assert!(valid_handshake(&head, &[1; 20]));
        assert!(!valid_handshake(&head, &[3; 20]));
        assert_eq!(&head[20..28], RESERVED);
        assert_eq!(&head[48..68], &[2; 20]);
    }

    #[test]
    fn extension_and_metadata_roundtrip() {
        let payload = extended_handshake(6881, Some(50_000));
        let ext = parse_extended_handshake(&payload).unwrap();
        assert_eq!(ext.ut_metadata(), Some(1));
        assert_eq!(ext.metadata_size, 50_000);
        let data = metadata_message(1, 3, Some(50_000), b"raw-info");
        let parsed = parse_metadata_message(&data).unwrap();
        assert_eq!(
            parsed,
            MetadataMessage {
                msg_type: 1,
                piece: 3,
                total_size: 50_000,
                raw: b"raw-info".to_vec()
            }
        );
        assert_eq!(
            metadata_message(2, 3, None, b""),
            b"d8:msg_typei2e5:piecei3ee"
        );
    }

    #[tokio::test]
    async fn plain_connection_and_peer_messages() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hash = [4u8; 20];
        let client = tokio::spawn(async move {
            PeerConnection::outgoing(addr, &hash, &[6; 20], false)
                .await
                .unwrap()
        });
        let (stream, _) = listener.accept().await.unwrap();
        let (mut server, found) = PeerConnection::incoming(stream, &[hash], &[7; 20], false)
            .await
            .unwrap();
        assert_eq!(found, hash);
        let mut client = client.await.unwrap();
        server.send_message(MSG_BITFIELD, &[0x80]).await.unwrap();
        assert_eq!(
            client.read_message().await.unwrap(),
            Some((MSG_BITFIELD, vec![0x80]))
        );
        client.send_piece(2, 16384, b"block").await.unwrap();
        assert_eq!(
            server.read_message().await.unwrap(),
            Some((
                MSG_PIECE,
                [2u32.to_be_bytes(), 16384u32.to_be_bytes()]
                    .concat()
                    .into_iter()
                    .chain(b"block".iter().copied())
                    .collect()
            ))
        );
        client.shutdown().await;
        server.shutdown().await;
    }
}
