//! Файлы на диске: блочное чтение/запись поверх списка файлов, проверка кусков,
//! сохранение состояния докачки.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::picker::Bitfield;
use crate::torrent::TorrentMeta;
use crate::util::{from_hex, sha1, to_hex};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageError(pub String);

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StorageError {}

struct Inner {
    handles: BTreeMap<PathBuf, File>,
    written: u64,
}

pub struct Storage {
    pub save_path: PathBuf,
    pub meta: Arc<TorrentMeta>,
    /// Индексы исключённых файлов (не качаем). Кусок на границе нужного и
    /// исключённого файла пишется целиком — хэш куска покрывает все байты.
    pub skip: BTreeSet<usize>,
    /// (путь, длина, смещение в общем потоке кусков)
    pub files: Vec<(PathBuf, u64, u64)>,
    offsets: Vec<u64>,
    // Чтение и запись приходят из нескольких потоков, а файловый указатель у
    // дескриптора один: seek и read/write под одним замком атомарны друг
    // относительно друга.
    inner: Mutex<Inner>,
}

fn io_error(action: &str, path: &Path, e: io::Error) -> StorageError {
    StorageError(format!("не {action} {}: {e}", path.display()))
}

fn file_len(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn open_handle(path: &Path) -> Result<File, StorageError> {
    let cant = |e: io::Error| StorageError(format!("не открыть {}: {e}", path.display()));
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(cant)?;
    }
    let mut opts = OpenOptions::new();
    opts.read(true).write(true);
    // как open() в CPython: файл остаётся доступен другим процессам на чтение и запись
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
        opts.share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0);
    }
    match opts.open(path) {
        Ok(file) => Ok(file),
        Err(e) if e.kind() == io::ErrorKind::NotFound => opts.create(true).open(path).map_err(cant),
        Err(e) => Err(cant(e)),
    }
}

impl Storage {
    pub fn new(
        save_path: impl Into<PathBuf>,
        meta: Arc<TorrentMeta>,
        skip_files: impl IntoIterator<Item = usize>,
    ) -> Self {
        let save_path = save_path.into();
        // мульти-файловый торрент: файлы в save_path/<имя торрента>/...
        // одиночный: сам файл лежит в save_path/<имя>
        let root = if meta.multi_file {
            save_path.join(&meta.name)
        } else {
            save_path.clone()
        };
        let files = meta
            .files
            .iter()
            .map(|f| (root.join(&f.path), f.length, f.offset))
            .collect();
        let offsets = meta.files.iter().map(|f| f.offset).collect();
        Storage {
            save_path,
            meta,
            skip: skip_files.into_iter().collect(),
            files,
            offsets,
            inner: Mutex::new(Inner {
                handles: BTreeMap::new(),
                written: 0,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // отравленный замок не повод терять данные: состояние Inner целое после каждой операции
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Файл, к которому относится смещение общего потока.
    pub fn file_at(&self, offset: u64) -> Option<&(PathBuf, u64, u64)> {
        let idx = self
            .offsets
            .partition_point(|&o| o <= offset)
            .checked_sub(1)?;
        self.files.get(idx)
    }

    fn handle<'a>(&self, inner: &'a mut Inner, path: &Path) -> Result<&'a mut File, StorageError> {
        match inner.handles.entry(path.to_path_buf()) {
            std::collections::btree_map::Entry::Occupied(e) => Ok(e.into_mut()),
            std::collections::btree_map::Entry::Vacant(e) => Ok(e.insert(open_handle(path)?)),
        }
    }

    pub fn close(&self) {
        self.lock().handles.clear();
    }

    pub fn flush(&self) {
        let mut inner = self.lock();
        for file in inner.handles.values_mut() {
            let _ = file.flush();
            let _ = file.sync_data();
        }
    }

    pub fn written(&self) -> u64 {
        self.lock().written
    }

    pub fn write(&self, offset: u64, data: &[u8]) -> Result<(), StorageError> {
        let mut inner = self.lock();
        let mut pos = 0usize;
        while pos < data.len() {
            let (path, length, foff) = self
                .file_at(offset + pos as u64)
                .ok_or_else(|| StorageError("запись за пределами файлов".into()))?;
            let rel = offset + pos as u64 - foff;
            let n = (data.len() - pos).min(length.saturating_sub(rel) as usize);
            if n == 0 {
                return Err(StorageError("запись за пределами файлов".into()));
            }
            let h = self.handle(&mut inner, path)?;
            h.seek(SeekFrom::Start(rel))
                .map_err(|e| io_error("записать", path, e))?;
            h.write_all(&data[pos..pos + n])
                .map_err(|e| io_error("записать", path, e))?;
            pos += n;
        }
        inner.written += data.len() as u64;
        Ok(())
    }

    /// Отсутствующие куски файла возвращаются нулями (файлы при чтении не создаются).
    pub fn read(&self, offset: u64, length: usize) -> Result<Vec<u8>, StorageError> {
        let mut inner = self.lock();
        let mut out = vec![0u8; length];
        let mut pos = 0usize;
        while pos < length {
            let (path, flen, foff) = self
                .file_at(offset + pos as u64)
                .ok_or_else(|| StorageError("чтение за пределами файлов".into()))?;
            let rel = offset + pos as u64 - foff;
            let n = (length - pos).min(flen.saturating_sub(rel) as usize);
            if n == 0 {
                break; // дальше файлов нет — остаток остаётся нулями
            }
            if path.exists() {
                let h = self.handle(&mut inner, path)?;
                h.seek(SeekFrom::Start(rel))
                    .map_err(|e| io_error("прочитать", path, e))?;
                let mut filled = 0usize;
                while filled < n {
                    match h.read(&mut out[pos + filled..pos + n]) {
                        Ok(0) => break, // файл короче — недочитанное остаётся нулями
                        Ok(k) => filled += k,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) => return Err(io_error("прочитать", path, e)),
                    }
                }
            }
            pos += n;
        }
        Ok(out)
    }

    pub fn any_file_exists(&self) -> bool {
        self.files
            .iter()
            .any(|(p, _, _)| p.exists() && file_len(p) > 0)
    }

    pub fn files_exist_with_size(&self) -> bool {
        for (i, (p, length, _)) in self.files.iter().enumerate() {
            if *length == 0 || self.skip.contains(&i) {
                continue;
            }
            if !p.exists() || file_len(p) != *length {
                return false;
            }
        }
        true
    }

    // ---------- куски ----------

    pub fn piece_offset(&self, p: u32) -> u64 {
        p as u64 * self.meta.piece_length
    }

    pub fn verify_piece(&self, p: u32) -> Result<bool, StorageError> {
        let size = self.meta.piece_size(p as usize);
        if size == 0 {
            return Ok(true);
        }
        let Some(&expected) = self.meta.pieces.get(p as usize) else {
            return Ok(false);
        };
        let data = self.read(self.piece_offset(p), size as usize)?;
        Ok(sha1(&data) == expected)
    }

    pub fn delete_files(&self) {
        self.close();
        for (path, _, _) in &self.files {
            if path.is_file() {
                let _ = fs::remove_file(path);
            }
        }
        // убрать опустевшие каталоги файлов внутри save_path, начиная с вложенных
        let mut dirs: Vec<PathBuf> = self
            .files
            .iter()
            .filter_map(|(p, _, _)| p.parent().map(Path::to_path_buf))
            .collect();
        dirs.sort();
        dirs.dedup();
        dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
        for dir in dirs {
            if dir == self.save_path {
                continue;
            }
            let empty = fs::read_dir(&dir)
                .map(|mut entries| entries.next().is_none())
                .unwrap_or(false);
            if empty {
                let _ = fs::remove_dir(&dir);
            }
        }
    }
}

/// Проверка кусков на диске (вызывать в рабочем потоке).
/// `bitfield` — ранее сохранённое состояние (может быть None); `wanted_mask` —
/// куски, которые качаем (None = все), остальные не проверяются.
/// → карта готовности.
#[allow(clippy::too_many_arguments)]
pub fn recheck(
    meta: &TorrentMeta,
    storage: &Storage,
    bitfield: Option<&[u8]>,
    wanted_mask: Option<&[u8]>,
    mut progress_cb: impl FnMut(usize, usize),
) -> Result<Bitfield, StorageError> {
    let n = meta.num_pieces;
    let saved = bitfield.map(Bitfield::from_bytes);
    let wanted = wanted_mask.map(Bitfield::from_bytes);
    let mut result = Bitfield::new(n.div_ceil(8));
    let skip_full = bitfield.is_some() && storage.files_exist_with_size();
    for p in 0..n {
        if wanted.as_ref().is_some_and(|w| !w.get(p)) {
            continue; // кусок исключённых файлов — не нужен и не проверяется
        }
        if skip_full && saved.as_ref().is_some_and(|s| s.get(p)) {
            result.set(p);
            continue;
        }
        // не хэшируем отсутствующие файлы
        if meta.piece_size(p) > 0 {
            let (path, _, _) = storage
                .file_at(p as u64 * meta.piece_length)
                .ok_or_else(|| StorageError("чтение за пределами файлов".into()))?;
            if !path.exists() || file_len(path) == 0 {
                if p % 32 == 0 {
                    progress_cb(p + 1, n);
                }
                continue;
            }
        }
        if storage.verify_piece(p as u32)? {
            result.set(p);
        }
        if p % 32 == 0 {
            progress_cb(p + 1, n);
        }
    }
    progress_cb(n, n);
    Ok(result)
}

/// Сохранение bitfield докачки: state_dir/pieces/<hex>.json (формат общий с Python-версией).
#[derive(Clone)]
pub struct StateStore {
    dir: PathBuf,
}

fn files_json(meta: &TorrentMeta) -> serde_json::Value {
    serde_json::json!(
        meta.files
            .iter()
            .map(|f| (&f.path, f.length))
            .collect::<Vec<_>>()
    )
}

impl StateStore {
    pub fn new(state_dir: impl AsRef<Path>) -> Result<Self, StorageError> {
        let dir = state_dir.as_ref().join("pieces");
        fs::create_dir_all(&dir)
            .map_err(|e| StorageError(format!("не создать {}: {e}", dir.display())))?;
        Ok(StateStore { dir })
    }

    pub fn path_for(&self, info_hash_hex: &str) -> PathBuf {
        self.dir.join(format!("{info_hash_hex}.json"))
    }

    pub fn save(
        &self,
        info_hash_hex: &str,
        bitfield: &[u8],
        meta: &TorrentMeta,
    ) -> Result<(), StorageError> {
        let data = serde_json::json!({ "files": files_json(meta), "bitfield": to_hex(bitfield) });
        let tmp = self.path_for(info_hash_hex).with_extension("tmp");
        fs::write(&tmp, data.to_string())
            .map_err(|e| StorageError(format!("не записать {}: {e}", tmp.display())))?;
        let destination = self.path_for(info_hash_hex);
        #[cfg(windows)]
        if destination.exists() {
            fs::remove_file(&destination)
                .map_err(|e| StorageError(format!("не заменить {}: {e}", destination.display())))?;
        }
        fs::rename(&tmp, &destination).map_err(|e| {
            StorageError(format!(
                "не заменить {}: {e}",
                self.path_for(info_hash_hex).display()
            ))
        })?;
        Ok(())
    }

    /// → сохранённая карта готовности; None, если записи нет или она от другого набора файлов.
    pub fn load(&self, info_hash_hex: &str, meta: &TorrentMeta) -> Option<Vec<u8>> {
        let text = fs::read(self.path_for(info_hash_hex)).ok()?;
        let data: serde_json::Value = serde_json::from_slice(&text).ok()?;
        let bitfield = from_hex(data.get("bitfield")?.as_str()?)?;
        if data.get("files") != Some(&files_json(meta)) {
            return None;
        }
        if bitfield.len() != meta.num_pieces.div_ceil(8) {
            return None;
        }
        Some(bitfield)
    }

    pub fn remove(&self, info_hash_hex: &str) {
        let _ = fs::remove_file(self.path_for(info_hash_hex));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use crate::bcode::{self, BValue};
    use crate::torrent::FileEntry;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let path = std::env::temp_dir().join(format!(
                "pure-torrent-{tag}-{}-{nanos}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            TempDir(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn meta(
        name: &str,
        piece_length: u64,
        pieces: Vec<Vec<u8>>,
        files: Vec<(&str, u64)>,
    ) -> Arc<TorrentMeta> {
        let mut offset = 0;
        let files = files
            .into_iter()
            .map(|(path, length)| {
                let entry = FileEntry {
                    path: path.into(),
                    length,
                    offset,
                };
                offset += length;
                entry
            })
            .collect();
        Arc::new(TorrentMeta::new(
            [7u8; 20],
            name.into(),
            piece_length,
            pieces.iter().map(|p| sha1(p)).collect(),
            files,
            vec![],
            false,
            vec![],
        ))
    }

    /// Однофайловый торрент из `pieces` по `piece_length` байт; → метаданные и все данные.
    fn flat_meta(name: &str, piece_length: u64, num_pieces: usize) -> (Arc<TorrentMeta>, Vec<u8>) {
        let data: Vec<u8> = (0..piece_length as usize * num_pieces)
            .map(|i| (i * 31 % 251) as u8)
            .collect();
        let pieces: Vec<Vec<u8>> = data
            .chunks(piece_length as usize)
            .map(<[u8]>::to_vec)
            .collect();
        (
            meta(name, piece_length, pieces, vec![(name, data.len() as u64)]),
            data,
        )
    }

    #[test]
    fn concurrent_blocks_land_at_their_offsets() {
        let dir = TempDir::new("storage-parallel");
        let first: Vec<u8> = (0..1 << 20).map(|i| (i * 7 % 251) as u8).collect();
        let second: Vec<u8> = (0..1 << 20).map(|i| (i * 13 % 251) as u8).collect();
        let mut expected = first.clone();
        expected.extend_from_slice(&second);
        let storage = Arc::new(Storage::new(
            &dir.0,
            meta(
                "archive.bin",
                expected.len() as u64,
                vec![expected.clone()],
                vec![("archive.bin", expected.len() as u64)],
            ),
            [],
        ));
        let path = storage.files[0].0.clone();
        let (a, b) = (storage.clone(), storage.clone());
        let (offset, f, s) = (first.len() as u64, first, second);
        std::thread::scope(|scope| {
            scope.spawn(move || a.write(0, &f).unwrap());
            scope.spawn(move || b.write(offset, &s).unwrap());
        });
        storage.flush();
        assert_eq!(fs::read(&path).unwrap(), expected);
        assert!(storage.verify_piece(0).unwrap());
        assert_eq!(storage.written(), expected.len() as u64);
    }

    #[test]
    fn multi_file_write_read_across_boundaries() {
        let dir = TempDir::new("storage-multi");
        let (meta, data) = flat_meta("pack", 11, 2);
        let meta = Arc::new(TorrentMeta::new(
            [7u8; 20],
            "pack".into(),
            11,
            meta.pieces.clone(),
            vec![
                FileEntry {
                    path: "a.bin".into(),
                    length: 10,
                    offset: 0,
                },
                FileEntry {
                    path: "sub/b.bin".into(),
                    length: 0,
                    offset: 10,
                },
                FileEntry {
                    path: "sub/c.bin".into(),
                    length: 5,
                    offset: 10,
                },
                FileEntry {
                    path: "d.bin".into(),
                    length: 7,
                    offset: 15,
                },
            ],
            vec![],
            false,
            vec![],
        ));
        let storage = Storage::new(&dir.0, meta, []);
        // мульти-файловый торрент лежит в save_path/<имя торрента>/
        assert!(
            storage.files[0]
                .0
                .ends_with(Path::new("pack").join("a.bin"))
        );
        storage.write(0, &data).unwrap();
        assert_eq!(fs::read(&storage.files[0].0).unwrap(), &data[..10]);
        assert!(!storage.files[1].0.exists()); // пустой файл не создаётся
        assert_eq!(fs::read(&storage.files[2].0).unwrap(), &data[10..15]);
        assert_eq!(fs::read(&storage.files[3].0).unwrap(), &data[15..]);
        assert!(storage.files_exist_with_size());
        assert_eq!(storage.read(0, data.len()).unwrap(), data);
        assert_eq!(storage.read(8, 6).unwrap(), data[8..14]); // через границу двух файлов
        assert!(storage.verify_piece(0).unwrap() && storage.verify_piece(1).unwrap());
        assert!(storage.any_file_exists());
        // запись через границу
        let patch = [1u8, 2, 3, 4, 5, 6, 7, 8];
        storage.write(8, &patch).unwrap();
        assert_eq!(storage.read(8, 8).unwrap(), patch);
        assert_eq!(fs::read(&storage.files[0].0).unwrap()[8..], [1, 2]);
        assert_eq!(fs::read(&storage.files[2].0).unwrap(), [3, 4, 5, 6, 7]);
        assert_eq!(fs::read(&storage.files[3].0).unwrap()[0], 8);
        assert_eq!(fs::read(&storage.files[3].0).unwrap().len(), 7);
    }

    #[test]
    fn single_entry_multi_file_torrent_keeps_its_root_folder() {
        let dir = TempDir::new("storage-single-entry-multi");
        let (single, _) = flat_meta("archive.zip", 4, 1);
        let info = BValue::Dict(BTreeMap::from([
            (b"name".to_vec(), BValue::Bytes(b"pack".to_vec())),
            (b"piece length".to_vec(), BValue::Int(4)),
            (b"pieces".to_vec(), BValue::Bytes(single.pieces[0].to_vec())),
            (
                b"files".to_vec(),
                BValue::List(vec![BValue::Dict(BTreeMap::from([
                    (b"length".to_vec(), BValue::Int(4)),
                    (
                        b"path".to_vec(),
                        BValue::List(vec![BValue::Bytes(b"archive.zip".to_vec())]),
                    ),
                ]))]),
            ),
        ]));
        let meta = Arc::new(TorrentMeta::from_info_bytes(&bcode::encode(&info)).unwrap());
        let storage = Storage::new(&dir.0, meta, []);
        assert!(
            storage.files[0]
                .0
                .ends_with(Path::new("pack").join("archive.zip"))
        );
    }

    #[test]
    fn missing_files_read_as_zeroes_and_are_not_created() {
        let dir = TempDir::new("storage-missing");
        let (meta, _) = flat_meta("x.bin", 4, 3);
        let storage = Storage::new(&dir.0, meta, []);
        assert!(!storage.any_file_exists());
        assert!(!storage.files_exist_with_size());
        assert_eq!(storage.read(0, 12).unwrap(), vec![0u8; 12]);
        assert!(!storage.files[0].0.exists());
        assert!(!storage.verify_piece(0).unwrap());
        assert!(storage.verify_piece(99).unwrap()); // пустой кусок — без данных
        fs::create_dir_all(storage.files[0].0.parent().unwrap()).unwrap();
        fs::write(&storage.files[0].0, [9u8; 2]).unwrap();
        assert!(storage.any_file_exists());
        assert!(!storage.files_exist_with_size());
        assert_eq!(storage.read(0, 8).unwrap(), [9, 9, 0, 0, 0, 0, 0, 0]); // короткий файл добирается нулями
        storage.close();
    }

    #[test]
    fn write_outside_files_is_rejected() {
        let dir = TempDir::new("storage-outside");
        let (meta, data) = flat_meta("x.bin", 4, 3);
        let storage = Storage::new(&dir.0, meta, []);
        storage.write(0, &data).unwrap();
        let err = storage.write(12, &[1, 2]).unwrap_err();
        assert_eq!(err.0, "запись за пределами файлов");
        assert_eq!(storage.read(100, 4).unwrap(), vec![0u8; 4]);
        assert!(
            Storage::new(&dir.0, flat_meta("void", 4, 0).0, [])
                .write(0, &[1])
                .is_err()
        );
    }

    #[test]
    fn recheck_hashes_disk_and_honours_mask() {
        let dir = TempDir::new("storage-recheck");
        let (meta, data) = flat_meta("x.bin", 4, 3);
        let storage = Storage::new(&dir.0, meta.clone(), []);
        let mut progress = Vec::new();
        assert_eq!(
            recheck(&meta, &storage, None, None, |d, t| progress.push((d, t)))
                .unwrap()
                .as_bytes(),
            &[0]
        );
        assert_eq!(progress, vec![(1, 3), (3, 3)]);
        storage.write(0, &data[..8]).unwrap();
        let bf = recheck(&meta, &storage, None, None, |_, _| {}).unwrap();
        assert_eq!(bf.as_bytes(), &[0b1100_0000]);
        assert_eq!(storage.read(0, 2).unwrap(), &data[..2]);
        assert_eq!(
            recheck(&meta, &storage, None, Some(&[0b0100_0000]), |_, _| {})
                .unwrap()
                .as_bytes(),
            &[0b0100_0000]
        );
        assert_eq!(
            recheck(&meta, &storage, None, Some(&[0]), |_, _| {})
                .unwrap()
                .as_bytes(),
            &[0]
        );
        // все файлы на месте с точными размерами и есть сохранённая карта — куски не перехэшируются
        storage.write(8, &data[8..]).unwrap();
        assert!(storage.files_exist_with_size());
        let saved = [0b1111_1110u8];
        assert_eq!(
            recheck(&meta, &storage, Some(&saved), None, |_, _| {})
                .unwrap()
                .as_bytes(),
            &[0b1110_0000]
        );
        // размеры не сошлись — сохранённой карте не верим
        fs::write(&storage.files[0].0, &data[..5]).unwrap();
        assert_eq!(
            recheck(&meta, &storage, Some(&saved), None, |_, _| {})
                .unwrap()
                .as_bytes(),
            &[0b1000_0000]
        );
        // пропущенные файлы не считаются препятствием
        let storage = Storage::new(&dir.0, meta.clone(), [0]);
        assert!(storage.files_exist_with_size());
        assert_eq!(
            recheck(&meta, &storage, Some(&saved), None, |_, _| {})
                .unwrap()
                .as_bytes(),
            &[0b1110_0000]
        );
    }

    #[test]
    fn delete_files_removes_files_and_emptied_dirs() {
        let dir = TempDir::new("storage-delete");
        let meta = Arc::new(TorrentMeta::new(
            [7u8; 20],
            "pack".into(),
            4,
            vec![],
            vec![
                FileEntry {
                    path: "sub/deep/a.bin".into(),
                    length: 3,
                    offset: 0,
                },
                FileEntry {
                    path: "sub/b.bin".into(),
                    length: 3,
                    offset: 3,
                },
                FileEntry {
                    path: "c.bin".into(),
                    length: 3,
                    offset: 6,
                },
            ],
            vec![],
            false,
            vec![],
        ));
        let storage = Storage::new(&dir.0, meta, []);
        storage.write(0, &[1, 2, 3, 4, 5, 6, 7, 8, 9]).unwrap();
        let root = dir.0.join("pack");
        assert!(root.join("sub/deep/a.bin").exists() && root.join("c.bin").exists());
        storage.delete_files();
        assert!(
            !root.join("c.bin").exists()
                && !root.join("sub/b.bin").exists()
                && !root.join("sub/deep/a.bin").exists()
        );
        assert!(!root.join("sub/deep").exists());
        assert!(!root.join("sub").exists());
        // после close() файлы можно удалить/переименовать из другого процесса
        storage.delete_files();
        storage.delete_files();
    }

    #[test]
    fn state_store_roundtrip() {
        let dir = TempDir::new("storage-state");
        let (meta, _data) = flat_meta("x.bin", 4, 3);
        let store = StateStore::new(&dir.0).unwrap();
        let hex = "0707070707070707070707070707070707070707";
        assert_eq!(
            store.path_for(hex),
            dir.0.join("pieces").join(format!("{hex}.json"))
        );
        assert_eq!(store.load(hex, &meta), None);
        store.save(hex, &[0b1010_0000], &meta).unwrap();
        assert_eq!(store.load(hex, &meta), Some(vec![0b1010_0000]));
        store.save(hex, &[0b1110_0000], &meta).unwrap();
        assert_eq!(store.load(hex, &meta), Some(vec![0b1110_0000]));
        store.save(hex, &[0b1010_0000], &meta).unwrap();
        // формат общий с Python-версией: читаем что записали их инструментами
        let text = fs::read_to_string(store.path_for(hex)).unwrap();
        let json: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(json["files"], serde_json::json!([["x.bin", 12]]));
        assert_eq!(json["bitfield"], "a0");
        // чужой набор файлов, другая длина карты, мусор — как отсутствие записи
        let (other, _) = flat_meta("y.bin", 4, 3);
        assert_eq!(store.load(hex, &other), None);
        store.save(hex, &[0, 1], &meta).unwrap();
        assert_eq!(store.load(hex, &meta), None);
        fs::write(store.path_for(hex), "not json").unwrap();
        assert_eq!(store.load(hex, &meta), None);
        store.remove(hex);
        assert!(!store.path_for(hex).exists());
        store.remove(hex);
    }
}
