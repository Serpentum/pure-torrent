//! MSE — обфускация/шифрование BitTorrent-хендшейка (DH + RC4).

use std::fmt;
use std::time::Duration;

use num_bigint::BigUint;
use sha1::{Digest, Sha1};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::timeout;

use crate::util::random_bytes;

const DH_BYTES: usize = 96;
const P_HEX: &str = concat!(
    "FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD1",
    "29024E088A67CC74020BBEA63B139B22514A08798E3404DD",
    "EF9519B3CD3A431B302B0A6DF25F14374FE1356D6D51C245",
    "E485B576625E7EC6F44C42E9A63A36210000000000090563"
);
pub const CRYPTO_PLAIN: u32 = 1;
pub const CRYPTO_RC4: u32 = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MseError(pub String);

impl fmt::Display for MseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MseError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CryptoMode {
    Plain,
    Rc4,
}

#[derive(Debug)]
pub struct InitiateResult {
    pub mode: CryptoMode,
    pub pending: Vec<u8>,
    /// Шифрование исходящих keyA и расшифровка входящих keyB.
    pub rc4: Option<(Rc4, Rc4)>,
}

#[derive(Debug)]
pub struct RespondResult {
    pub info_hash: [u8; 20],
    pub mode: CryptoMode,
    pub remote_ia: Vec<u8>,
    pub pending: Vec<u8>,
    /// Расшифровка входящих keyA и шифрование исходящих keyB.
    pub rc4: Option<(Rc4, Rc4)>,
}

fn sha1_parts(parts: &[&[u8]]) -> [u8; 20] {
    let mut hash = Sha1::new();
    for part in parts {
        hash.update(part);
    }
    hash.finalize().into()
}

fn xor(a: &[u8; 20], b: &[u8; 20]) -> [u8; 20] {
    let mut out = [0u8; 20];
    for i in 0..20 {
        out[i] = a[i] ^ b[i];
    }
    out
}

#[derive(Clone)]
pub struct Rc4 {
    s: [u8; 256],
    i: u8,
    j: u8,
}

impl fmt::Debug for Rc4 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Rc4")
            .field("i", &self.i)
            .field("j", &self.j)
            .finish_non_exhaustive()
    }
}

impl Rc4 {
    pub fn new(key: &[u8]) -> Self {
        assert!(!key.is_empty(), "пустой ключ RC4");
        let mut s = [0u8; 256];
        for (i, slot) in s.iter_mut().enumerate() {
            *slot = i as u8;
        }
        let mut j = 0usize;
        for i in 0..256 {
            j = (j + usize::from(s[i]) + usize::from(key[i % key.len()])) & 0xff;
            s.swap(i, j);
        }
        let mut rc4 = Self { s, i: 0, j: 0 };
        rc4.skip(1024);
        rc4
    }

    fn step(&mut self) -> u8 {
        self.i = self.i.wrapping_add(1);
        self.j = self.j.wrapping_add(self.s[usize::from(self.i)]);
        self.s.swap(usize::from(self.i), usize::from(self.j));
        self.s[(usize::from(self.s[usize::from(self.i)])
            + usize::from(self.s[usize::from(self.j)]))
            & 0xff]
    }

    fn skip(&mut self, n: usize) {
        for _ in 0..n {
            self.step();
        }
    }

    pub fn crypt(&mut self, data: &[u8]) -> Vec<u8> {
        let mut out = data.to_vec();
        self.crypt_in_place(&mut out);
        out
    }

    pub fn crypt_in_place(&mut self, data: &mut [u8]) {
        for byte in data {
            *byte ^= self.step();
        }
    }
}

fn prime() -> BigUint {
    BigUint::parse_bytes(P_HEX.as_bytes(), 16).expect("константа простого MSE")
}

fn dh_pair() -> (BigUint, [u8; DH_BYTES]) {
    let p = prime();
    let random = BigUint::from_bytes_be(&random_bytes(DH_BYTES));
    let x = random % (&p - BigUint::from(2u8)) + BigUint::from(1u8);
    let y = BigUint::from(2u8).modpow(&x, &p);
    (x, fixed_96(y.to_bytes_be()))
}

fn fixed_96(raw: Vec<u8>) -> [u8; DH_BYTES] {
    let mut out = [0u8; DH_BYTES];
    let start = out.len().saturating_sub(raw.len());
    let source_start = raw.len().saturating_sub(out.len());
    out[start..].copy_from_slice(&raw[source_start..]);
    out
}

fn secret(x: &BigUint, other_y: &[u8]) -> [u8; DH_BYTES] {
    fixed_96(
        BigUint::from_bytes_be(other_y)
            .modpow(x, &prime())
            .to_bytes_be(),
    )
}

struct RawBuf<'a, R> {
    reader: &'a mut R,
    buf: Vec<u8>,
}

impl<'a, R: AsyncRead + Unpin> RawBuf<'a, R> {
    fn new(reader: &'a mut R) -> Self {
        Self {
            reader,
            buf: Vec::new(),
        }
    }

    async fn need(&mut self, n: usize, wait: Duration) -> Result<Vec<u8>, MseError> {
        while self.buf.len() < n {
            let mut chunk = [0u8; 4096];
            let read = timeout(wait, self.reader.read(&mut chunk))
                .await
                .map_err(|_| MseError("таймаут MSE".into()))?
                .map_err(|e| MseError(e.to_string()))?;
            if read == 0 {
                return Err(MseError("соединение закрыто".into()));
            }
            self.buf.extend_from_slice(&chunk[..read]);
        }
        Ok(self.buf.drain(..n).collect())
    }

    fn take_raw(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.buf)
    }
}

fn keys(s: &[u8; DH_BYTES], info_hash: &[u8; 20]) -> ([u8; 20], [u8; 20], [u8; 8]) {
    (
        sha1_parts(&[b"keyA", s, info_hash]),
        sha1_parts(&[b"keyB", s, info_hash]),
        [0; 8],
    )
}

async fn write_all<W: AsyncWrite + Unpin>(writer: &mut W, data: &[u8]) -> Result<(), MseError> {
    writer
        .write_all(data)
        .await
        .map_err(|e| MseError(e.to_string()))?;
    writer.flush().await.map_err(|e| MseError(e.to_string()))
}

pub async fn initiate<R, W>(
    reader: &mut R,
    writer: &mut W,
    info_hash: &[u8; 20],
    ia: &[u8],
    wait: Duration,
) -> Result<InitiateResult, MseError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let (x, ya) = dh_pair();
    let mut hello = ya.to_vec();
    hello.extend_from_slice(&random_bytes(80));
    write_all(writer, &hello).await?;

    let mut raw = RawBuf::new(reader);
    let yb = raw.need(DH_BYTES, wait).await?;
    let _pad_b = raw.take_raw();
    let s = secret(&x, &yb);
    let (key_a, key_b, vc) = keys(&s, info_hash);

    let mut enc_a = Rc4::new(&key_a);
    let pad_c = random_bytes(16);
    let mut body = Vec::new();
    body.extend_from_slice(&vc);
    body.extend_from_slice(&(CRYPTO_PLAIN | CRYPTO_RC4).to_be_bytes());
    body.extend_from_slice(&(pad_c.len() as u16).to_be_bytes());
    body.extend_from_slice(&pad_c);
    body.extend_from_slice(&(ia.len() as u16).to_be_bytes());
    body.extend_from_slice(ia);
    let mut request = sha1_parts(&[b"req1", &s]).to_vec();
    request.extend_from_slice(&xor(
        &sha1_parts(&[b"req2", info_hash]),
        &sha1_parts(&[b"req3", &s]),
    ));
    request.extend_from_slice(&enc_a.crypt(&body));
    write_all(writer, &request).await?;

    let mut enc_b = Rc4::new(&key_b);
    let encrypted = raw.need(14, wait).await?;
    let head = enc_b.crypt(&encrypted);
    if head[..8] != vc {
        return Err(MseError("не совпал VC (шаг D)".into()));
    }
    let select = u32::from_be_bytes(head[8..12].try_into().unwrap());
    let pad_d_len = usize::from(u16::from_be_bytes(head[12..14].try_into().unwrap()));
    if pad_d_len != 0 {
        let encrypted = raw.need(pad_d_len, wait).await?;
        enc_b.crypt(&encrypted);
    }
    let mode = match select {
        CRYPTO_PLAIN => CryptoMode::Plain,
        CRYPTO_RC4 => CryptoMode::Rc4,
        _ => return Err(MseError(format!("неизвестный crypto_select {select}"))),
    };
    let pending = raw.take_raw();
    Ok(InitiateResult {
        mode,
        pending,
        rc4: (mode == CryptoMode::Rc4).then_some((enc_a, enc_b)),
    })
}

pub async fn respond<R, W>(
    reader: &mut R,
    writer: &mut W,
    info_hashes: &[[u8; 20]],
    initial: &[u8],
    wait: Duration,
) -> Result<RespondResult, MseError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let (x, yb) = dh_pair();
    let mut hello = yb.to_vec();
    hello.extend_from_slice(&random_bytes(80));
    write_all(writer, &hello).await?;

    let mut raw = RawBuf::new(reader);
    let rest = raw
        .need(DH_BYTES.saturating_sub(initial.len()), wait)
        .await?;
    let mut ya = initial.to_vec();
    ya.extend_from_slice(&rest);
    ya.truncate(DH_BYTES);
    let _pad_a = raw.take_raw();
    let s = secret(&x, &ya);

    let marker = raw.need(40, wait).await?;
    if marker[..20] != sha1_parts(&[b"req1", &s]) {
        return Err(MseError("не совпал req1".into()));
    }
    let req3 = sha1_parts(&[b"req3", &s]);
    let info_hash = info_hashes
        .iter()
        .copied()
        .find(|hash| xor(&sha1_parts(&[b"req2", hash]), &req3) == marker[20..40])
        .ok_or_else(|| MseError("info_hash не найден среди наших торрентов".into()))?;

    let (key_a, key_b, vc) = keys(&s, &info_hash);
    let mut dec_a = Rc4::new(&key_a);
    let encrypted = raw.need(14, wait).await?;
    let head = dec_a.crypt(&encrypted);
    if head[..8] != vc {
        return Err(MseError("не совпал VC (шаг C)".into()));
    }
    let provide = u32::from_be_bytes(head[8..12].try_into().unwrap());
    let pad_c_len = usize::from(u16::from_be_bytes(head[12..14].try_into().unwrap()));
    if pad_c_len != 0 {
        let encrypted = raw.need(pad_c_len, wait).await?;
        dec_a.crypt(&encrypted);
    }
    let encrypted = raw.need(2, wait).await?;
    let ia_len = usize::from(u16::from_be_bytes(
        dec_a.crypt(&encrypted).try_into().unwrap(),
    ));
    if ia_len == 0 || ia_len > 4096 {
        return Err(MseError("странная длина IA".into()));
    }
    let encrypted = raw.need(ia_len, wait).await?;
    let ia = dec_a.crypt(&encrypted);

    let mode = if provide & CRYPTO_PLAIN != 0 {
        CryptoMode::Plain
    } else {
        CryptoMode::Rc4
    };
    let select = if mode == CryptoMode::Plain {
        CRYPTO_PLAIN
    } else {
        CRYPTO_RC4
    };
    let mut enc_b = Rc4::new(&key_b);
    let pad_d = random_bytes(8);
    let mut step_d = Vec::new();
    step_d.extend_from_slice(&vc);
    step_d.extend_from_slice(&select.to_be_bytes());
    step_d.extend_from_slice(&(pad_d.len() as u16).to_be_bytes());
    step_d.extend_from_slice(&pad_d);
    let step_d = enc_b.crypt(&step_d);
    write_all(writer, &step_d).await?;

    let pending = raw.take_raw();
    Ok(RespondResult {
        info_hash,
        mode,
        remote_ia: ia,
        pending,
        rc4: (mode == CryptoMode::Rc4).then_some((dec_a, enc_b)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rc4_matches_python_vectors_and_roundtrips() {
        assert_eq!(
            crate::util::to_hex(&Rc4::new(b"Key").crypt(b"Plaintext")),
            "9ae466368e7ea8f2f5"
        );
        let key: Vec<u8> = (0..20).collect();
        assert_eq!(
            crate::util::to_hex(&Rc4::new(&key).crypt(&[0; 32])),
            "cb84e3c95ede7bb7651390078ae97777bdd3ee89dabafaf3b97aee6290b88d8c"
        );
        let mut enc = Rc4::new(b"secret");
        let mut dec = Rc4::new(b"secret");
        let source = b"two independent stream positions";
        assert_eq!(dec.crypt(&enc.crypt(source)), source);
    }

    #[tokio::test]
    async fn mse_plain_handshake_roundtrip() {
        let hash = [7u8; 20];
        let ia = [9u8; 68];
        let (a, b) = tokio::io::duplex(16384);
        let (mut ar, mut aw) = tokio::io::split(a);
        let (mut br, mut bw) = tokio::io::split(b);
        let hashes = [hash];
        let (outgoing, incoming) = tokio::join!(
            initiate(&mut ar, &mut aw, &hash, &ia, Duration::from_secs(5)),
            respond(&mut br, &mut bw, &hashes, &[], Duration::from_secs(5))
        );
        let outgoing = outgoing.unwrap();
        let incoming = incoming.unwrap();
        assert_eq!(outgoing.mode, CryptoMode::Plain);
        assert_eq!(incoming.mode, CryptoMode::Plain);
        assert_eq!(incoming.info_hash, hash);
        assert_eq!(incoming.remote_ia, ia);
        assert!(outgoing.rc4.is_none() && incoming.rc4.is_none());
    }
}
