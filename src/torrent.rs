//! Разбор .torrent-файлов и magnet-ссылок, метаданные торрента.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use encoding_rs::{Encoding, UTF_8, WINDOWS_1251};

use crate::bcode::{self, BValue};
use crate::util::{from_hex, sha1, to_hex};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetaError(pub String);

impl fmt::Display for MetaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MetaError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    /// Относительный путь с '/'.
    pub path: String,
    pub length: u64,
    /// Смещение внутри общего потока кусков.
    pub offset: u64,
}

fn sanitize(path: &str) -> Result<String, MetaError> {
    let normalized = path.replace('\\', "/");
    let parts: Vec<String> = normalized
        .split('/')
        .filter(|p| !p.is_empty() && *p != "." && *p != "..")
        .map(|part| part.replace(':', "_"))
        .collect();
    if parts.is_empty() {
        return Err(MetaError("пустой путь файла в торренте".into()));
    }
    Ok(parts.join("/"))
}

/// Имя торрента: `name.utf-8` → `name`; кодировки utf-8 → из `encoding` → cp1251.
fn decode_name(info: &BValue, top: &BValue) -> String {
    let truthy_bytes = |key: &[u8]| {
        info.get(key)
            .filter(|v| v.is_truthy())
            .and_then(BValue::as_bytes)
    };
    let raw = truthy_bytes(b"name.utf-8")
        .or_else(|| truthy_bytes(b"name"))
        .unwrap_or(&[]);

    let mut codecs = vec![UTF_8];
    if let Some(enc) = top.get(b"encoding").and_then(BValue::as_bytes) {
        // в Python: enc.decode("ascii", "ignore")
        let label: Vec<u8> = enc.iter().copied().filter(u8::is_ascii).collect();
        if let Some(found) = Encoding::for_label(&label) {
            codecs.push(found);
        }
    }
    codecs.push(WINDOWS_1251);
    let mut ordered: Vec<&'static Encoding> = Vec::new();
    for codec in codecs {
        if !ordered.contains(&codec) {
            ordered.push(codec);
        }
    }
    for codec in ordered {
        if codec == WINDOWS_1251 && raw.contains(&0x98) {
            continue;
        }
        if let Some(text) = codec.decode_without_bom_handling_and_without_replacement(raw) {
            return text.into_owned();
        }
    }
    UTF_8.decode_without_bom_handling(raw).0.into_owned()
}

/// Метаданные v1-торрента (v2 без v1-части не поддерживается).
#[derive(Debug, Clone)]
pub struct TorrentMeta {
    pub info_hash: [u8; 20],
    pub name: String,
    pub piece_length: u64,
    pub pieces: Vec<[u8; 20]>,
    pub files: Vec<FileEntry>,
    pub trackers: Vec<String>,
    pub private: bool,
    pub info_raw: Vec<u8>,
    pub total_size: u64,
    pub num_pieces: usize,
    pub multi_file: bool,
}

impl TorrentMeta {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        info_hash: [u8; 20],
        name: String,
        piece_length: u64,
        pieces: Vec<[u8; 20]>,
        files: Vec<FileEntry>,
        trackers: Vec<String>,
        private: bool,
        info_raw: Vec<u8>,
    ) -> Self {
        let total_size = files.last().map_or(0, |f| f.offset + f.length);
        let num_pieces = pieces.len();
        let multi_file = files.len() > 1
            || bcode::decode_prefix(&info_raw, 0)
                .ok()
                .is_some_and(|(info, _)| info.has(b"files"));
        TorrentMeta {
            info_hash,
            name,
            piece_length,
            pieces,
            files,
            trackers,
            private,
            info_raw,
            total_size,
            num_pieces,
            multi_file,
        }
    }

    pub fn info_hash_hex(&self) -> String {
        to_hex(&self.info_hash)
    }

    pub fn piece_size(&self, index: usize) -> u64 {
        if index < self.num_pieces {
            self.piece_length.min(
                self.total_size
                    .saturating_sub(index as u64 * self.piece_length),
            )
        } else {
            0
        }
    }

    pub fn from_bytes(data: &[u8]) -> Result<TorrentMeta, MetaError> {
        let (top, _) =
            bcode::decode_prefix(data, 0).map_err(|e| MetaError(format!("битый .torrent: {e}")))?;
        if top.get(b"info").and_then(BValue::as_dict).is_none() {
            return Err(MetaError("в .torrent нет словаря info".into()));
        }
        let Some(info) = top.get(b"info") else {
            return Err(MetaError("в .torrent нет словаря info".into()));
        };
        let (start, end) = bcode::dict_value_span(data, b"info")
            .map_err(|e| MetaError(format!("не удалось найти info: {e}")))?
            .ok_or_else(|| MetaError("не удалось найти info: b'info'".into()))?;
        let info_raw = data[start..end].to_vec();
        build(&top, info, sha1(&info_raw), info_raw)
    }

    /// Метаданные, полученные по magnet (BEP 9).
    pub fn from_info_bytes(info_raw: &[u8]) -> Result<TorrentMeta, MetaError> {
        let (info, _) = bcode::decode_prefix(info_raw, 0)
            .map_err(|e| MetaError(format!("битые метаданные: {e}")))?;
        if info.as_dict().is_none() {
            return Err(MetaError("метаданные не словарь".into()));
        }
        let top = BValue::Dict(BTreeMap::new());
        build(&top, &info, sha1(info_raw), info_raw.to_vec())
    }

    /// .torrent с теми же метаданными (путь к файлу внутри — каталог torrents состояния).
    pub fn to_torrent_bytes(&self) -> Vec<u8> {
        let empty = BValue::Dict(BTreeMap::new());
        let (info, _) = bcode::decode_prefix(&self.info_raw, 0).unwrap_or((empty, 0));
        let mut top: BTreeMap<Vec<u8>, BValue> = BTreeMap::new();
        top.insert(b"info".to_vec(), info);
        if let Some(first) = self.trackers.first() {
            top.insert(b"announce".to_vec(), first.as_bytes().to_vec().into());
            if self.trackers.len() > 1 {
                let tiers = self
                    .trackers
                    .iter()
                    .map(|t| BValue::List(vec![t.as_bytes().to_vec().into()]))
                    .collect();
                top.insert(b"announce-list".to_vec(), BValue::List(tiers));
            }
        }
        bcode::encode(&BValue::Dict(top))
    }

    pub fn magnet_uri(&self) -> String {
        let mut parts = vec![format!("magnet:?xt=urn:btih:{}", self.info_hash_hex())];
        parts.push(format!("dn={}", quote(&self.name)));
        for t in &self.trackers {
            parts.push(format!("tr={}", quote(t)));
        }
        parts.join("&")
    }
}

fn build(
    top: &BValue,
    info: &BValue,
    info_hash: [u8; 20],
    info_raw: Vec<u8>,
) -> Result<TorrentMeta, MetaError> {
    let piece_length = match info.get(b"piece length") {
        Some(BValue::Int(n)) if *n > 0 => *n as u64,
        _ => return Err(MetaError("нет piece length".into())),
    };
    let pieces: Vec<[u8; 20]> = match info.get(b"pieces") {
        Some(BValue::Bytes(blob)) if !blob.is_empty() && blob.len() % 20 == 0 => blob
            .chunks_exact(20)
            .map(|c| {
                let mut hash = [0u8; 20];
                hash.copy_from_slice(c);
                hash
            })
            .collect(),
        _ => {
            return Err(MetaError(
                "торрент v2 (без v1-части) или битые pieces — не поддерживается".into(),
            ));
        }
    };
    if info.has(b"file tree") && !info.has(b"files") && !info.has(b"length") {
        return Err(MetaError("торрент v2 не поддерживается".into()));
    }

    // Любая беда в списке файлов → одна общая ошибка (как в Python).
    let files = build_files(info, top)
        .ok_or_else(|| MetaError("не удалось разобрать список файлов".into()))?;
    let files = if files.is_empty() {
        // нулевой объём — оставляем один пустой файл, чтобы не ломать расчёты
        vec![FileEntry {
            path: sanitize(&decode_name(info, top))?,
            length: 0,
            offset: 0,
        }]
    } else {
        files
    };

    let total_size = files.last().map_or(0, |file| file.offset + file.length);
    let expected_pieces = total_size.div_ceil(piece_length) as usize;
    if pieces.len() != expected_pieces && !(total_size == 0 && pieces.len() == 1) {
        return Err(MetaError(
            "число кусков не соответствует размеру файлов".into(),
        ));
    }

    let mut urls: Vec<&[u8]> = Vec::new();
    if let Some(BValue::Bytes(u)) = top.get(b"announce") {
        urls.push(u);
    }
    if let Some(BValue::List(tiers)) = top.get(b"announce-list") {
        for tier in tiers {
            if let BValue::List(items) = tier {
                urls.extend(items.iter().filter_map(BValue::as_bytes));
            }
        }
    }
    let mut trackers: Vec<String> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for u in urls {
        let s = String::from_utf8_lossy(u).trim().to_owned();
        if !s.is_empty() && seen.insert(s.clone()) {
            trackers.push(s);
        }
    }
    trackers.truncate(32);

    let private = info.get(b"private").is_some_and(BValue::is_truthy);
    let name = decode_name(info, top);
    Ok(TorrentMeta::new(
        info_hash,
        name,
        piece_length,
        pieces,
        files,
        trackers,
        private,
        info_raw,
    ))
}

fn build_files(info: &BValue, top: &BValue) -> Option<Vec<FileEntry>> {
    let length_of = |v: Option<&BValue>| match v {
        Some(BValue::Int(n)) if *n >= 0 => Some(*n as u64),
        _ => None,
    };
    let mut files = Vec::new();
    if let Some(list) = info.get(b"files") {
        let mut offset: u64 = 0;
        for f in list.as_list()? {
            let length = length_of(f.get(b"length"))?;
            let mut parts = Vec::new();
            for p in f.get(b"path")?.as_list()? {
                if let Some(bytes) = p.as_bytes() {
                    if !bytes.is_empty() && bytes != b"." {
                        parts.push(String::from_utf8_lossy(bytes));
                    }
                }
            }
            let path = sanitize(&parts.join("/")).ok()?;
            files.push(FileEntry {
                path,
                length,
                offset,
            });
            offset = offset.checked_add(length)?;
        }
    } else {
        let length = length_of(info.get(b"length"))?;
        let path = sanitize(&decode_name(info, top)).ok()?;
        files.push(FileEntry {
            path,
            length,
            offset: 0,
        });
    }
    Some(files)
}

/// Процентное кодирование как `urllib.parse.quote` (по умолчанию «/» не кодируется).
fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"_.-~/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

// ---------- magnet ----------

/// `urllib.parse.unquote` с errors="replace": подряд идущие %XX декодируются вместе.
fn unquote(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut pending: Vec<u8> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let escape = if bytes[i] == b'%' && i + 2 < bytes.len() {
            match (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                (Some(hi), Some(lo)) => Some(hi << 4 | lo),
                _ => None,
            }
        } else {
            None
        };
        match escape {
            Some(byte) => {
                pending.push(byte);
                i += 2;
            }
            None => {
                flush_escaped(&mut pending, &mut out);
                // символ входа целиком (многобайтные последовательности не ломаем)
                let mut end = i + 1;
                while !s.is_char_boundary(end) {
                    end += 1;
                }
                out.push_str(&s[i..end]);
                i = end - 1;
            }
        }
        i += 1;
    }
    flush_escaped(&mut pending, &mut out);
    out
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

fn flush_escaped(pending: &mut Vec<u8>, out: &mut String) {
    if !pending.is_empty() {
        out.push_str(&String::from_utf8_lossy(pending));
        pending.clear();
    }
}

/// Пары «ключ=значение» как `urllib.parse.parse_qs(..., keep_blank_values=True)`.
fn parse_qs(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((name, value)) => (name.replace('+', " "), value.replace('+', " ")),
            None => (pair.replace('+', " "), String::new()),
        })
        .map(|(name, value)| (unquote(&name), unquote(&value)))
        .collect()
}

/// base32 без дополнения, ровно 20 байт (32 символа).
fn b32_decode_20(s: &str) -> Option<[u8; 20]> {
    if s.len() != 32 {
        return None;
    }
    let mut out = [0u8; 20];
    for (i, chunk) in s.as_bytes().chunks(8).enumerate() {
        let mut value: u64 = 0;
        for &c in chunk {
            let digit = match c {
                b'A'..=b'Z' => c - b'A',
                b'2'..=b'7' => c - b'2' + 26,
                _ => return None,
            };
            value = value << 5 | u64::from(digit);
        }
        out[i * 5..i * 5 + 5].copy_from_slice(&value.to_be_bytes()[3..]);
    }
    Some(out)
}

/// → (info_hash | None, имя | None, [трекеры]).
pub fn parse_magnet(
    uri: &str,
) -> Result<(Option<[u8; 20]>, Option<String>, Vec<String>), MetaError> {
    let uri = uri.trim();
    if !uri
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("magnet:?"))
    {
        return Err(MetaError("это не magnet-ссылка".into()));
    }
    let params = parse_qs(&uri[8..]);

    let mut info_hash = None;
    for xt in params.iter().filter(|(k, _)| k == "xt").map(|(_, v)| v) {
        let low = xt.trim().to_lowercase();
        let Some(v) = low.strip_prefix("urn:btih:") else {
            continue;
        };
        if v.len() == 40 {
            if let Some(hash) = from_hex(v).and_then(|h| h.try_into().ok()) {
                info_hash = Some(hash);
                break;
            }
        } else if v.len() == 32 {
            if let Some(hash) = b32_decode_20(&v.to_ascii_uppercase()) {
                info_hash = Some(hash);
                break;
            }
        }
    }
    let name = params
        .iter()
        .find(|(k, _)| k == "dn")
        .map(|(_, v)| v.clone());
    let trackers = params
        .iter()
        .filter(|(k, v)| k == "tr" && !v.is_empty())
        .map(|(_, v)| v.clone())
        .collect();
    Ok((info_hash, name, trackers))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: [u8; 20] = [
        0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77,
        0x88, 0x99, 0xaa, 0xbb, 0xcc,
    ];

    fn dict(pairs: Vec<(&[u8], BValue)>) -> BValue {
        BValue::Dict(pairs.into_iter().map(|(k, v)| (k.to_vec(), v)).collect())
    }

    fn bytes(b: &[u8]) -> BValue {
        BValue::Bytes(b.to_vec())
    }

    /// Кусок фиксированной длины; хэши — просто счётчики.
    fn info_dict(name: &[u8], length: u64, piece_length: u64, pieces: usize) -> BValue {
        let mut blob = Vec::new();
        for i in 0..pieces {
            blob.extend_from_slice(&[i as u8; 20]);
        }
        dict(vec![
            (b"name", bytes(name)),
            (b"piece length", piece_length.into()),
            (b"pieces", bytes(&blob)),
            (b"length", length.into()),
        ])
    }

    fn single_file_torrent(name: &[u8], extra: Vec<(&[u8], BValue)>) -> Vec<u8> {
        let mut pairs = vec![(b"announce".as_slice(), bytes(b"http://tracker/announce"))];
        pairs.extend(extra);
        pairs.push((b"info", info_dict(name, 3000, 1024, 3)));
        bcode::encode(&dict(pairs))
    }

    #[test]
    fn sanitize_drops_dangerous_parts() {
        assert_eq!(sanitize("a/b/c.bin").unwrap(), "a/b/c.bin");
        assert_eq!(sanitize("../../etc/passwd").unwrap(), "etc/passwd");
        assert_eq!(sanitize("/abs/./x/").unwrap(), "abs/x");
        assert_eq!(sanitize("C:\\dir\\file.txt").unwrap(), "C_/dir/file.txt");
        assert_eq!(
            sanitize("..").unwrap_err().0,
            "пустой путь файла в торренте"
        );
        assert_eq!(sanitize("").unwrap_err().0, "пустой путь файла в торренте");
    }

    #[test]
    fn single_file_torrent_fields_and_info_hash() {
        let data = single_file_torrent(b"hello.bin", vec![]);
        let meta = TorrentMeta::from_bytes(&data).unwrap();
        assert_eq!(meta.name, "hello.bin");
        assert_eq!(meta.piece_length, 1024);
        assert_eq!(meta.num_pieces, 3);
        assert_eq!(meta.total_size, 3000);
        assert_eq!(meta.piece_size(0), 1024);
        assert_eq!(meta.piece_size(2), 952);
        assert_eq!(meta.piece_size(3), 0);
        assert_eq!(meta.files.len(), 1);
        assert_eq!(
            meta.files[0],
            FileEntry {
                path: "hello.bin".into(),
                length: 3000,
                offset: 0
            }
        );
        assert_eq!(meta.trackers, vec!["http://tracker/announce".to_string()]);
        assert!(!meta.private);
        assert!(!meta.multi_file);
        // info_hash — SHA-1 ровно тех байт, что лежат в файле под ключом info
        let (start, end) = bcode::dict_value_span(&data, b"info").unwrap().unwrap();
        assert_eq!(&data[start..end], &meta.info_raw[..]);
        assert_eq!(meta.info_hash, sha1(&data[start..end]));
        assert_eq!(meta.info_hash_hex().len(), 40);
    }

    #[test]
    fn multi_file_torrent_offsets_and_paths() {
        let files = BValue::List(vec![
            dict(vec![
                (b"length", 100u64.into()),
                (b"path", BValue::List(vec![bytes(b"dir"), bytes(b"a.bin")])),
            ]),
            dict(vec![
                (b"length", 50u64.into()),
                (
                    b"path",
                    BValue::List(vec![bytes(b""), bytes(b"."), bytes(b"b.bin")]),
                ),
            ]),
            dict(vec![
                (b"length", 0u64.into()),
                (
                    b"path",
                    BValue::List(vec![bytes(b"dir"), bytes(b".."), bytes(b"c.bin")]),
                ),
            ]),
        ]);
        let mut info = match info_dict(b"pack", 150, 100, 2) {
            BValue::Dict(map) => map,
            _ => unreachable!(),
        };
        info.remove(b"length".as_slice());
        info.insert(b"files".to_vec(), files);
        let data = bcode::encode(&dict(vec![
            (b"announce", bytes(b"udp://one/announce")),
            (
                b"announce-list",
                BValue::List(vec![
                    BValue::List(vec![
                        bytes(b"udp://one/announce"),
                        bytes(b"  "),
                        bytes(b"udp://two/announce"),
                    ]),
                    BValue::List(vec![bytes(b"udp://three/announce")]),
                    bytes(b"not-a-tier"),
                ]),
            ),
            (b"info", BValue::Dict(info)),
        ]));
        let meta = TorrentMeta::from_bytes(&data).unwrap();
        assert_eq!(meta.name, "pack");
        assert_eq!(meta.total_size, 150);
        assert!(meta.multi_file);
        let paths: Vec<&FileEntry> = meta.files.iter().collect();
        assert_eq!(
            paths,
            vec![
                &FileEntry {
                    path: "dir/a.bin".into(),
                    length: 100,
                    offset: 0
                },
                &FileEntry {
                    path: "b.bin".into(),
                    length: 50,
                    offset: 100
                },
                &FileEntry {
                    path: "dir/c.bin".into(),
                    length: 0,
                    offset: 150
                },
            ]
        );
        // без «хвостовых» пробелов, без пустых и повторов, в порядке появления
        assert_eq!(
            meta.trackers,
            vec![
                "udp://one/announce",
                "udp://two/announce",
                "udp://three/announce"
            ]
        );
    }

    #[test]
    fn single_entry_multi_file_structure_is_preserved() {
        let mut info = match info_dict(b"pack", 100, 100, 1) {
            BValue::Dict(map) => map,
            _ => unreachable!(),
        };
        info.remove(b"length".as_slice());
        info.insert(
            b"files".to_vec(),
            BValue::List(vec![dict(vec![
                (b"length", 100u64.into()),
                (b"path", BValue::List(vec![bytes(b"archive.zip")])),
            ])]),
        );
        let meta =
            TorrentMeta::from_bytes(&bcode::encode(&dict(vec![(b"info", BValue::Dict(info))])))
                .unwrap();
        assert!(meta.multi_file);
        assert_eq!(meta.files.len(), 1);
    }

    #[test]
    fn piece_count_must_match_the_data_size() {
        for pieces in [2usize, 4] {
            let mut blob = Vec::new();
            for i in 0..pieces {
                blob.extend_from_slice(&[i as u8; 20]);
            }
            let info = dict(vec![
                (b"name", bytes(b"hello.bin")),
                (b"piece length", 1024u64.into()),
                (b"pieces", bytes(&blob)),
                (b"length", 3000u64.into()),
            ]);
            let error =
                TorrentMeta::from_bytes(&bcode::encode(&dict(vec![(b"info", info)]))).unwrap_err();
            assert_eq!(error.0, "число кусков не соответствует размеру файлов");
        }
    }

    #[test]
    fn empty_file_list_keeps_one_empty_file() {
        let mut info = match info_dict(b"void", 0, 1024, 1) {
            BValue::Dict(map) => map,
            _ => unreachable!(),
        };
        info.remove(b"length".as_slice());
        info.insert(b"files".to_vec(), BValue::List(vec![]));
        let meta =
            TorrentMeta::from_bytes(&bcode::encode(&dict(vec![(b"info", BValue::Dict(info))])))
                .unwrap();
        assert_eq!(meta.name, "void");
        assert_eq!(meta.total_size, 0);
        assert_eq!(
            meta.files,
            vec![FileEntry {
                path: "void".into(),
                length: 0,
                offset: 0
            }]
        );
        assert_eq!(meta.piece_size(0), 0);
    }

    #[test]
    fn name_decoding_fallbacks() {
        let cp1251 = [0xCFu8, 0xF0, 0xE8, 0xE2, 0xE5, 0xF2];
        // utf-8 не подходит → cp1251
        let meta = TorrentMeta::from_bytes(&single_file_torrent(&cp1251, vec![])).unwrap();
        assert_eq!(meta.name, "Привет");
        // та же кодировка объявлена явно
        let meta = TorrentMeta::from_bytes(&single_file_torrent(
            &cp1251,
            vec![(b"encoding", bytes(b"cp1251"))],
        ))
        .unwrap();
        assert_eq!(meta.name, "Привет");
        // name.utf-8 важнее name
        let extra = vec![(b"encoding".as_slice(), bytes(b"cp1251"))];
        let mut pairs: Vec<(&[u8], BValue)> = vec![(b"announce".as_slice(), bytes(b"http://t/a"))];
        pairs.extend(extra);
        pairs.push((
            b"info",
            dict(vec![
                (b"name", bytes(&cp1251)),
                (b"name.utf-8", "Прямо".into()),
                (b"piece length", 1024u64.into()),
                (b"pieces", bytes(&[0u8; 20])),
                (b"length", 0u64.into()),
            ]),
        ));
        let meta = TorrentMeta::from_bytes(&bcode::encode(&dict(pairs))).unwrap();
        assert_eq!(meta.name, "Прямо");
        // 0x98 в cp1251 не определён → utf-8 с заменами
        let meta = TorrentMeta::from_bytes(&single_file_torrent(&[0x98], vec![])).unwrap();
        assert_eq!(meta.name, "\u{FFFD}");
    }

    #[test]
    fn private_flag() {
        let meta = TorrentMeta::from_bytes(&single_file_torrent(b"x", vec![])).unwrap();
        assert!(!meta.private);
        let mut info = match info_dict(b"x", 1, 1024, 1) {
            BValue::Dict(map) => map,
            _ => unreachable!(),
        };
        info.insert(b"private".to_vec(), 1.into());
        let meta =
            TorrentMeta::from_bytes(&bcode::encode(&dict(vec![(b"info", BValue::Dict(info))])))
                .unwrap();
        assert!(meta.private);
    }

    #[test]
    fn errors_match_python_messages() {
        assert_eq!(
            TorrentMeta::from_bytes(b"garbage").unwrap_err().0,
            "битый .torrent: неожиданный символ на позиции 0"
        );
        assert_eq!(
            TorrentMeta::from_bytes(b"i1e").unwrap_err().0,
            "в .torrent нет словаря info"
        );
        assert_eq!(
            TorrentMeta::from_bytes(&bcode::encode(&dict(vec![])))
                .unwrap_err()
                .0,
            "в .torrent нет словаря info"
        );
        assert_eq!(
            TorrentMeta::from_info_bytes(b"i5e").unwrap_err().0,
            "метаданные не словарь"
        );
        assert_eq!(
            TorrentMeta::from_info_bytes(b"zz").unwrap_err().0,
            "битые метаданные: неожиданный символ на позиции 0"
        );
        assert_eq!(
            TorrentMeta::from_bytes(&bcode::encode(&dict(vec![(
                b"info",
                dict(vec![(b"pieces", bytes(&[0u8; 20]))])
            )])))
            .unwrap_err()
            .0,
            "нет piece length"
        );
        assert_eq!(
            TorrentMeta::from_bytes(&bcode::encode(&dict(vec![(
                b"info",
                dict(vec![
                    (b"piece length", 1024u64.into()),
                    (b"pieces", bytes(&[0u8; 19]))
                ])
            )])))
            .unwrap_err()
            .0,
            "торрент v2 (без v1-части) или битые pieces — не поддерживается"
        );
        assert_eq!(
            TorrentMeta::from_bytes(&bcode::encode(&dict(vec![(
                b"info",
                dict(vec![
                    (b"piece length", 1024u64.into()),
                    (b"pieces", bytes(&[]))
                ])
            )])))
            .unwrap_err()
            .0,
            "торрент v2 (без v1-части) или битые pieces — не поддерживается"
        );
        assert_eq!(
            TorrentMeta::from_bytes(&bcode::encode(&dict(vec![(
                b"info",
                dict(vec![
                    (b"piece length", 1024u64.into()),
                    (b"pieces", bytes(&[0u8; 20])),
                    (b"file tree", dict(vec![]))
                ])
            )])))
            .unwrap_err()
            .0,
            "торрент v2 не поддерживается"
        );
        assert_eq!(
            TorrentMeta::from_bytes(&bcode::encode(&dict(vec![(
                b"info",
                dict(vec![
                    (b"piece length", 1024u64.into()),
                    (b"pieces", bytes(&[0u8; 20])),
                    (b"length", (-1).into())
                ])
            )])))
            .unwrap_err()
            .0,
            "не удалось разобрать список файлов"
        );
        assert_eq!(
            TorrentMeta::from_bytes(&bcode::encode(&dict(vec![(
                b"info",
                dict(vec![
                    (b"piece length", 1024u64.into()),
                    (b"pieces", bytes(&[0u8; 20]))
                ])
            )])))
            .unwrap_err()
            .0,
            "не удалось разобрать список файлов"
        );
        assert_eq!(
            TorrentMeta::from_bytes(&bcode::encode(&dict(vec![(
                b"info",
                dict(vec![
                    (b"piece length", 1024u64.into()),
                    (b"pieces", bytes(&[0u8; 20])),
                    (b"files", 5.into())
                ])
            )])))
            .unwrap_err()
            .0,
            "не удалось разобрать список файлов"
        );
    }

    #[test]
    fn torrent_bytes_roundtrip() {
        let data = single_file_torrent(b"hello.bin", vec![]);
        let meta = TorrentMeta::from_bytes(&data).unwrap();
        let again = TorrentMeta::from_bytes(&meta.to_torrent_bytes()).unwrap();
        assert_eq!(again.info_hash, meta.info_hash);
        assert_eq!(again.trackers, meta.trackers);
        assert_eq!(again.files, meta.files);
        // метаданные magnet без трекеров → .torrent только с info
        let raw = bcode::encode(&info_dict(b"solo", 10, 4096, 1));
        let meta = TorrentMeta::from_info_bytes(&raw).unwrap();
        assert!(meta.trackers.is_empty());
        assert_eq!(
            meta.to_torrent_bytes(),
            bcode::encode(&dict(vec![(b"info", info_dict(b"solo", 10, 4096, 1))]))
        );
    }

    #[test]
    fn magnet_uri_quoting() {
        let meta = TorrentMeta::new(
            HASH,
            "Мой Файл & (1).iso".into(),
            1,
            vec![[0; 20]],
            vec![],
            vec![],
            false,
            vec![],
        );
        assert_eq!(
            meta.magnet_uri(),
            "magnet:?xt=urn:btih:123456789abcdef0112233445566778899aabbcc&dn=%D0%9C%D0%BE%D0%B9%20%D0%A4%D0%B0%D0%B9%D0%BB%20%26%20%281%29.iso"
        );
        let meta = TorrentMeta::new(
            HASH,
            "a/b~._-x".into(),
            1,
            vec![[0; 20]],
            vec![],
            vec!["udp://tr:80/x?y=1".into()],
            false,
            vec![],
        );
        assert_eq!(
            meta.magnet_uri(),
            "magnet:?xt=urn:btih:123456789abcdef0112233445566778899aabbcc&dn=a/b~._-x&tr=udp%3A//tr%3A80/x%3Fy%3D1"
        );
    }

    #[test]
    fn parse_magnet_hex_base32_and_params() {
        let hex = "123456789abcdef0112233445566778899aabbcc";
        let uri = format!(
            "  magnet:?xt=urn:btih:{hex}&dn=My+Torrent+1&tr=udp%3A%2F%2Ftracker%3A80&tr=&xt=ignored"
        );
        let (hash, name, trackers) = parse_magnet(&uri).unwrap();
        assert_eq!(hash, Some(HASH));
        assert_eq!(name.as_deref(), Some("My Torrent 1"));
        assert_eq!(trackers, vec!["udp://tracker:80".to_string()]);
        // 32-символьный base32 — та же хэш-сумма, регистр не важен
        let b32 = "AAAQEAYEAUDAOCAJBIFQYDIOB4IBCEQT";
        let (hash, _, _) = parse_magnet(&format!("magnet:?xt=urn:btih:{b32}")).unwrap();
        assert_eq!(
            hash,
            Some([
                0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19
            ])
        );
        let (hash, _, _) =
            parse_magnet(&format!("MAGNET:?xt=urn:btih:{}", b32.to_lowercase())).unwrap();
        assert_eq!(
            hash,
            Some([
                0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19
            ])
        );
        // ни hex, ни base32 → хэша нет; dn с percent-кодированием и «+»
        let (hash, name, trackers) =
            parse_magnet("magnet:?xt=urn:btih:zz&dn=%D0%9F%D1%80+%D0%B8+xff&dn=second").unwrap();
        assert_eq!(hash, None);
        assert_eq!(name.as_deref(), Some("Пр и xff"));
        assert!(trackers.is_empty());
        // ключи чувствительны к регистру, как в parse_qs
        let (hash, name, _) = parse_magnet(&format!("magnet:?XT=urn:btih:{hex}&DN=x")).unwrap();
        assert_eq!(hash, None);
        assert_eq!(name, None);
        assert_eq!(parse_magnet("hello").unwrap_err().0, "это не magnet-ссылка");
        assert_eq!(parse_magnet("").unwrap_err().0, "это не magnet-ссылка");
    }

    #[test]
    fn unquote_matches_urllib() {
        assert_eq!(unquote("a%20b"), "a b");
        assert_eq!(unquote("%D0%9F%D1%80"), "Пр");
        assert_eq!(unquote("100%"), "100%");
        assert_eq!(unquote("%zz%4"), "%zz%4");
        // «запасной» utf-8-байт заменяется, а не рвёт строку
        assert_eq!(unquote("%FF%"), "\u{FFFD}%");
        assert_eq!(
            parse_qs("a&b=&c=d=e&&=x"),
            vec![
                ("a".to_string(), "".to_string()),
                ("b".into(), "".into()),
                ("c".into(), "d=e".into()),
                ("".into(), "x".into())
            ]
        );
    }
}
