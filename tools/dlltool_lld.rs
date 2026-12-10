//! Замена dlltool для `raw-dylib` на GNU-таргете без MinGW.
//!
//! Крейты семейства `windows-*` объявляют импорты через `#[link(kind = "raw-dylib")]`.
//! Для `x86_64-pc-windows-gnu` rustc генерирует под ними импорт-библиотеки вызовом
//! `dlltool -d X.def -D name.dll -l X.lib -m i386:x86-64 ...`, а GNU dlltool'у для этого
//! нужен ассемблер `as` — в rustup его нет, поэтому сборка падает с «CreateProcess».
//!
//! Обёртка делает то же, что dlltool, только без ассемблера:
//! 1. `rust-lld /def` из того же тулчейна разбирает .def и выдаёт короткие
//!    импорт-записи — по ним видно, какие символы, с каким hint и типом нужны;
//! 2. из них собирается импорт-библиотека GNU-стиля: head-объект с дескриптором,
//!    по COFF-объекту на символ (переходник `jmp *__imp_X`, записи ILT/IAT, hint/name)
//!    и tail-объект с именем DLL и терминаторами. Формат снят с библиотек
//!    `lib*.a` из `rust-mingw`.
//!
//! Почему не короткие записи как есть: `rust-lld` в GNU-режиме сортирует GNU-объекты
//! по «архив/член» и ждёт самодостаточных библиотек (head → записи → tail). Короткие
//! записи он дописывает в конец после чужих терминаторов — часть IAT остаётся без
//! дескриптора, загрузчик её не заполняет, процесс падает на старте. А служебные
//! объекты в стиле MSVC (нулевой дескриптор `.idata$3`), которые `rust-lld` добавляет
//! сам, обрывают список дескрипторов раньше времени.
//!
//! Ещё два нюанса вызова со стороны rustc:
//! - rustc приклеивает `.dll` к имени библиотеки, даже если оно кончается на `.dll`
//!   (`-D kernel32.dll.dll`) — задвоенный суффикс отбрасывается;
//! - rustc раскладывает библиотеку по членам прямо в rlib, поэтому имена членов и
//!   служебные символы несут ещё и хеш каталога сборки: иначе одноимённые `_head_*`
//!   разных крейтов конфликтовали бы.
//!
//! Сборка: `rustc --edition 2024 -O -o tools\bin\dlltool-lld.exe tools\dlltool_lld.rs`
//! Подключение: `RUSTFLAGS=-Cdlltool=<путь к dlltool-lld.exe>` (см. run.bat).

use std::path::{Path, PathBuf};
use std::process::Command;

/// Ключи dlltool, после которых идёт отдельный аргумент-значение.
const VALUE_OPTS: &[&str] = &[
    "-d",
    "--input-def",
    "-l",
    "--output-lib",
    "-m",
    "--machine",
    "-D",
    "--dllname",
    "-f",
    "--as-flags",
    "-t",
    "--temp-prefix",
    "-S",
    "--as",
];

/// Сигнатура короткой импорт-записи (IMPORT_OBJECT_HEADER: Sig1 = 0, Sig2 = 0xFFFF).
const SHORT_IMPORT: [u8; 4] = [0x00, 0x00, 0xFF, 0xFF];

// Поле Type короткой записи: биты 0–12 — тип имени, биты 13+ — тип импорта.
const IMPORT_CODE: u16 = 0;

// Характеристики секций и типы релокаций COFF amd64.
const CHARS_CODE: u32 = 0x6030_0020; // CODE | EXECUTE | READ | ALIGN_16BYTES
const CHARS_DATA: u32 = 0xC030_0040; // INITIALIZED_DATA | READ | ALIGN_16BYTES
const CHARS_IDATA: u32 = 0xC030_0000;
const CHARS_HINT_NAME: u32 = 0xC020_0000;
const ADDR32NB: u16 = 3; // RVA символа
const REL32: u16 = 4; // rip-относительное смещение

fn fnv1a(text: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    format!("{h:08x}")
}

// ---------- COFF-объект ----------

#[derive(Clone, Copy)]
enum Target {
    Section(usize),
    Symbol(usize),
}

struct Reloc {
    offset: u32,
    target: Target,
    kind: u16,
}

struct Section {
    name: &'static str,
    data: Vec<u8>,
    chars: u32,
    relocs: Vec<Reloc>,
}

struct Symbol {
    name: String,
    /// Номер секции с единицы; 0 — внешний неразрешённый символ.
    section: u16,
}

#[derive(Default)]
struct Coff {
    sections: Vec<Section>,
    symbols: Vec<Symbol>,
}

impl Coff {
    fn add_section(&mut self, name: &'static str, data: Vec<u8>, chars: u32) -> usize {
        self.sections.push(Section {
            name,
            data,
            chars,
            relocs: Vec::new(),
        });
        self.sections.len() - 1
    }

    /// → индекс символа; `section == None` — неразрешённая ссылка.
    fn add_symbol(&mut self, name: impl Into<String>, section: Option<usize>) -> usize {
        self.symbols.push(Symbol {
            name: name.into(),
            section: section.map_or(0, |s| s as u16 + 1),
        });
        self.symbols.len() - 1
    }

    fn add_reloc(&mut self, section: usize, offset: u32, target: Target, kind: u16) {
        self.sections[section].relocs.push(Reloc {
            offset,
            target,
            kind,
        });
    }

    fn align(body: &mut Vec<u8>) {
        while body.len() % 4 != 0 {
            body.push(0);
        }
    }

    /// Сериализует объект: заголовок, таблица секций, данные, релокации, символы, строки.
    fn emit(&self) -> Vec<u8> {
        let header_size = 20 + 40 * self.sections.len();
        let mut body = Vec::new();
        let raw_ptr: Vec<u32> = self
            .sections
            .iter()
            .map(|s| {
                Self::align(&mut body);
                let ptr = if s.data.is_empty() { 0 } else { header_size + body.len() };
                body.extend_from_slice(&s.data);
                ptr as u32
            })
            .collect();
        let rel_ptr: Vec<u32> = self
            .sections
            .iter()
            .map(|s| {
                Self::align(&mut body);
                let ptr = if s.relocs.is_empty() { 0 } else { header_size + body.len() };
                for r in &s.relocs {
                    let index = match r.target {
                        Target::Section(i) => i,
                        Target::Symbol(i) => self.sections.len() + i,
                    };
                    body.extend_from_slice(&r.offset.to_le_bytes());
                    body.extend_from_slice(&(index as u32).to_le_bytes());
                    body.extend_from_slice(&r.kind.to_le_bytes());
                }
                ptr as u32
            })
            .collect();
        Self::align(&mut body);
        let sym_ptr = header_size + body.len();

        // Таблица символов: по одному символьному символу секции, затем именованные.
        let mut strings = 4u32.to_le_bytes().to_vec();
        for (i, s) in self.sections.iter().enumerate() {
            push_name(&mut body, &mut strings, s.name.as_bytes());
            body.extend_from_slice(&[0; 4]); // value
            body.extend_from_slice(&((i + 1) as u16).to_le_bytes());
            body.extend_from_slice(&[0; 4]); // type, class = SECTION (3), aux = 0
            let class_at = body.len() - 2;
            body[class_at] = 3;
        }
        for s in &self.symbols {
            push_name(&mut body, &mut strings, s.name.as_bytes());
            body.extend_from_slice(&[0; 4]); // value
            body.extend_from_slice(&s.section.to_le_bytes());
            body.extend_from_slice(&[0, 0, 2, 0]); // type, class = EXTERNAL, aux = 0
        }
        let strings_len = strings.len() as u32;
        strings[..4].copy_from_slice(&strings_len.to_le_bytes());
        let total_symbols = self.sections.len() + self.symbols.len();
        debug_assert_eq!(sym_ptr + 18 * total_symbols, header_size + body.len());

        let mut out = Vec::with_capacity(header_size + body.len() + strings.len());
        out.extend_from_slice(&0x8664u16.to_le_bytes()); // IMAGE_FILE_MACHINE_AMD64
        out.extend_from_slice(&(self.sections.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // TimeDateStamp
        out.extend_from_slice(&(sym_ptr as u32).to_le_bytes());
        out.extend_from_slice(&(total_symbols as u32).to_le_bytes());
        out.extend_from_slice(&[0, 0]); // SizeOfOptionalHeader
        out.extend_from_slice(&4u16.to_le_bytes()); // LINE_NUMS_STRIPPED
        for (s, (&raw, &rel)) in self.sections.iter().zip(raw_ptr.iter().zip(&rel_ptr)) {
            let mut name = [0u8; 8];
            name[..s.name.len()].copy_from_slice(s.name.as_bytes());
            out.extend_from_slice(&name);
            out.extend_from_slice(&[0; 8]); // VirtualSize, VirtualAddress
            out.extend_from_slice(&(s.data.len() as u32).to_le_bytes());
            out.extend_from_slice(&raw.to_le_bytes());
            out.extend_from_slice(&rel.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes()); // PointerToLinenumbers
            out.extend_from_slice(&(s.relocs.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // NumberOfLinenumbers
            out.extend_from_slice(&s.chars.to_le_bytes());
        }
        out.extend_from_slice(&body);
        out.extend_from_slice(&strings);
        out
    }
}

/// Имя символа: до 8 байт — в самом поле, длиннее — смещением в таблицу строк.
fn push_name(out: &mut Vec<u8>, strings: &mut Vec<u8>, name: &[u8]) {
    if name.len() <= 8 {
        out.extend_from_slice(name);
        out.resize(out.len() + 8 - name.len(), 0);
    } else {
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&(strings.len() as u32).to_le_bytes());
        strings.extend_from_slice(name);
        strings.push(0);
    }
}

// ---------- объекты импорт-библиотеки ----------

/// Объект на один импорт (как у dlltool): переходник `jmp *__imp_X`, записи ILT/IAT,
/// hint/name. Ссылка на head-символ затягивает head в линковку.
fn import_object(import_name: &str, hint: u16, is_code: bool, head_symbol: &str) -> Vec<u8> {
    let mut o = Coff::default();
    let text = is_code.then(|| o.add_section(".text", vec![0xFF, 0x25, 0, 0, 0, 0, 0x90, 0x90], CHARS_CODE));
    let idata7 = o.add_section(".idata$7", vec![0; 4], CHARS_IDATA);
    let idata5 = o.add_section(".idata$5", vec![0; 8], CHARS_IDATA);
    let idata4 = o.add_section(".idata$4", vec![0; 8], CHARS_IDATA);
    let mut hint_name = Vec::with_capacity(import_name.len() + 4);
    hint_name.extend_from_slice(&hint.to_le_bytes());
    hint_name.extend_from_slice(import_name.as_bytes());
    hint_name.push(0);
    if hint_name.len() % 2 == 1 {
        hint_name.push(0);
    }
    let idata6 = o.add_section(".idata$6", hint_name, CHARS_HINT_NAME);

    let head = o.add_symbol(head_symbol, None);
    let imp = o.add_symbol(format!("__imp_{import_name}"), Some(idata5));
    o.add_reloc(idata7, 0, Target::Symbol(head), ADDR32NB);
    o.add_reloc(idata5, 0, Target::Section(idata6), ADDR32NB);
    o.add_reloc(idata4, 0, Target::Section(idata6), ADDR32NB);
    if let Some(text) = text {
        o.add_symbol(import_name, Some(text));
        o.add_reloc(text, 2, Target::Symbol(imp), REL32);
    }
    o.emit()
}

/// Head-объект: дескриптор импорта и пустые якоря ILT/IAT. При сортировке по имени
/// члена (`…h.o` < `…sNNNNN.o` < `…t.o`) якоря встают в начало таблиц, терминаторы — в конец.
fn head_object(head_symbol: &str, iname: &str) -> Vec<u8> {
    let mut o = Coff::default();
    let idata2 = o.add_section(".idata$2", vec![0; 20], CHARS_DATA);
    let idata5 = o.add_section(".idata$5", Vec::new(), CHARS_DATA);
    let idata4 = o.add_section(".idata$4", Vec::new(), CHARS_DATA);
    let name = o.add_symbol(iname, None);
    o.add_symbol(head_symbol, Some(idata2));
    // OriginalFirstThunk → ILT, Name → имя DLL из tail-объекта, FirstThunk → IAT
    o.add_reloc(idata2, 0, Target::Section(idata4), ADDR32NB);
    o.add_reloc(idata2, 12, Target::Symbol(name), ADDR32NB);
    o.add_reloc(idata2, 16, Target::Section(idata5), ADDR32NB);
    o.emit()
}

/// Tail-объект: терминаторы ILT/IAT и имя DLL.
fn tail_object(dll: &str, iname: &str) -> Vec<u8> {
    let mut o = Coff::default();
    o.add_section(".idata$4", vec![0; 8], CHARS_DATA);
    o.add_section(".idata$5", vec![0; 8], CHARS_DATA);
    let name = o.add_section(".idata$7", dll.bytes().chain(std::iter::once(0)).collect(), CHARS_DATA);
    o.add_symbol(iname, Some(name));
    o.emit()
}

// ---------- ar-архив ----------

struct Member {
    name: String,
    data: Vec<u8>,
}

fn field(hdr: &[u8], from: usize, len: usize) -> String {
    String::from_utf8_lossy(&hdr[from..from + len]).trim_end().to_owned()
}

/// Члены архива без служебных (таблица символов, длинные имена).
fn parse_archive(bytes: &[u8]) -> Result<Vec<Member>, String> {
    if !bytes.starts_with(b"!<arch>\n") {
        return Err("результат rust-lld — не ar-архив".to_string());
    }
    let mut long_names: &[u8] = &[];
    let mut out = Vec::new();
    let mut off = 8;
    while off + 60 <= bytes.len() {
        let hdr = &bytes[off..off + 60];
        if &hdr[58..60] != b"`\n" {
            return Err(format!("битый заголовок члена архива на {off}"));
        }
        let raw_name = field(hdr, 0, 16);
        let size: usize = field(hdr, 48, 10).parse().map_err(|_| "битый размер члена архива")?;
        let start = off + 60;
        let end = start.checked_add(size).filter(|&e| e <= bytes.len()).ok_or("член архива обрезан")?;
        let data = &bytes[start..end];
        match raw_name.as_str() {
            "/" | "/SYM64/" => {} // таблица символов
            "//" => long_names = data, // длинные имена
            _ => {
                let name = match raw_name.strip_prefix('/') {
                    Some(idx) if !idx.is_empty() && idx.bytes().all(|b| b.is_ascii_digit()) => {
                        let idx: usize = idx.parse().map_err(|_| "битое имя члена архива")?;
                        let tail = long_names.get(idx..).ok_or("имя члена архива вне таблицы длинных имён")?;
                        let end = tail.iter().position(|&b| b == b'\n' || b == b'\0').unwrap_or(tail.len());
                        String::from_utf8_lossy(&tail[..end]).trim_end_matches('/').to_owned()
                    }
                    _ => raw_name.trim_end_matches('/').to_owned(),
                };
                out.push(Member {
                    name,
                    data: data.to_vec(),
                });
            }
        }
        off = start + size + (size & 1);
    }
    Ok(out)
}

fn push_member_header(out: &mut Vec<u8>, name: &str, size: usize) {
    // имя (16), дата (12), uid (6), gid (6), режим (8), размер (10), флаг (2)
    let date = "0".repeat(12);
    let uid = "0".repeat(6);
    let gid = "0".repeat(6);
    let mode = "644".to_string();
    let size = size.to_string();
    out.extend_from_slice(format!("{name:<16}{date}{uid}{gid}{mode:<8}{size:<10}`\n").as_bytes());
}

/// Архив с таблицей символов в формате GNU: `symbols` — (имя, индекс члена).
fn write_archive(members: &[Member], symbols: &[(String, usize)]) -> Vec<u8> {
    // Длинные имена — в член «//» (запись «имя/\n»), короткие пишутся как «имя/».
    let mut long_names = Vec::new();
    let mut header_names = Vec::new();
    for m in members {
        if m.name.len() <= 15 {
            header_names.push(format!("{}/", m.name));
        } else {
            header_names.push(format!("/{}", long_names.len()));
            long_names.extend_from_slice(m.name.as_bytes());
            long_names.extend_from_slice(b"/\n");
        }
    }

    // Размер таблицы символов зависит только от имён, так что смещения считаются сразу.
    let index_len = 4 + symbols.iter().map(|(s, _)| 4 + s.len() + 1).sum::<usize>();
    let mut cursor = 8 + 60 + index_len + (index_len & 1);
    if !long_names.is_empty() {
        cursor += 60 + long_names.len() + (long_names.len() & 1);
    }
    let mut offsets = Vec::with_capacity(members.len());
    for m in members {
        offsets.push(cursor as u32);
        cursor += 60 + m.data.len() + (m.data.len() & 1);
    }

    let mut out = b"!<arch>\n".to_vec();
    push_member_header(&mut out, "/", index_len);
    out.extend_from_slice(&(symbols.len() as u32).to_be_bytes());
    for (_, member) in symbols {
        out.extend_from_slice(&offsets[*member].to_be_bytes());
    }
    for (name, _) in symbols {
        out.extend_from_slice(name.as_bytes());
        out.push(0);
    }
    if index_len & 1 == 1 {
        out.push(b'\n');
    }
    if !long_names.is_empty() {
        push_member_header(&mut out, "//", long_names.len());
        out.extend_from_slice(&long_names);
        if long_names.len() & 1 == 1 {
            out.push(b'\n');
        }
    }
    for (name, m) in header_names.iter().zip(members) {
        push_member_header(&mut out, name, m.data.len());
        out.extend_from_slice(&m.data);
        if m.data.len() & 1 == 1 {
            out.push(b'\n');
        }
    }
    out
}

// ---------- вызов со стороны rustc ----------

/// `-D kernel32.dll.dll` → `kernel32.dll`; `-D foo.dll` остаётся как есть.
fn dedupe_dll_suffix(name: &str) -> String {
    const DOUBLE: &str = ".dll.dll";
    if name.len() > DOUBLE.len() && name[name.len() - DOUBLE.len()..].eq_ignore_ascii_case(DOUBLE) {
        name[..name.len() - 4].to_owned()
    } else {
        name.to_owned()
    }
}

/// rust-lld: переопределение → рядом с обёрткой → sysroot текущего rustc → rustup по умолчанию.
fn find_rust_lld() -> Result<PathBuf, String> {
    const REL: &str = "lib/rustlib/x86_64-pc-windows-gnu/bin/rust-lld.exe";
    if let Some(p) = std::env::var_os("PT_RUST_LLD") {
        return Ok(p.into());
    }
    if let Ok(exe) = std::env::current_exe() {
        let p = exe.with_file_name("rust-lld.exe");
        if p.exists() {
            return Ok(p);
        }
    }
    if let Ok(out) = Command::new("rustc").args(["--print", "sysroot"]).output() {
        if out.status.success() {
            let root = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            let p = Path::new(&root).join(REL);
            if p.exists() {
                return Ok(p);
            }
        }
    }
    let home = std::env::var_os("RUSTUP_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(|h| PathBuf::from(h).join(".rustup")))
        .map(|h| h.join("toolchains/stable-x86_64-pc-windows-gnu").join(REL));
    match home {
        Some(p) if p.exists() => Ok(p),
        _ => Err("rust-lld.exe не найден: задайте PT_RUST_LLD".to_string()),
    }
}

/// Короткая импорт-запись → (имя, hint, тип имени, тип импорта).
fn decode_short_import(data: &[u8]) -> Option<(String, u16, u16, u16)> {
    let header = data.get(..20)?;
    if header[..4] != SHORT_IMPORT {
        return None;
    }
    let hint = u16::from_le_bytes([header[16], header[17]]);
    let ty = u16::from_le_bytes([header[18], header[19]]);
    let end = data[20..].iter().position(|&b| b == 0).map_or(data.len(), |p| 20 + p);
    Some((String::from_utf8_lossy(&data[20..end]).into_owned(), hint, ty & 0x1FFF, ty >> 13))
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (mut def, mut lib, mut dll) = (None, None, None);
    let mut machine = String::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if VALUE_OPTS.contains(&a) {
            let v = args.get(i + 1).ok_or_else(|| format!("{a}: нет значения"))?;
            match a {
                "-d" | "--input-def" => def = Some(v.clone()),
                "-l" | "--output-lib" => lib = Some(v.clone()),
                "-D" | "--dllname" => dll = Some(dedupe_dll_suffix(v)),
                "-m" | "--machine" => machine = v.clone(),
                _ => {}
            }
            i += 2;
        } else {
            // -f --64: значение «--64» — это флаги ассемблера, уже пропущены выше
            i += 1;
        }
    }
    let def = def.ok_or("нет -d <def>")?;
    let lib = lib.ok_or("нет -l <lib>")?;
    if machine != "i386:x86-64" {
        return Err(format!("поддерживается только i386:x86-64, получено «{machine}»"));
    }
    let lib_path = Path::new(&lib);
    // Имя DLL: из -D, иначе rust-lld возьмёт имя файла библиотеки.
    let dll = dll.unwrap_or_else(|| {
        lib_path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    });
    let dll_path = lib_path.with_file_name(&dll);

    let status = Command::new(find_rust_lld()?)
        .arg("-flavor")
        .arg("link")
        .arg(format!("/def:{def}"))
        .arg(format!("/out:{}", dll_path.display()))
        .arg(format!("/implib:{lib}"))
        .arg("/machine:x64")
        .args(["/dll", "/noentry", "/nodefaultlib"])
        .status()
        .map_err(|e| format!("не запустить rust-lld: {e}"))?;
    let _ = std::fs::remove_file(&dll_path);
    if !status.success() {
        return Err(format!("rust-lld завершился с {status}"));
    }

    let raw = std::fs::read(&lib).map_err(|e| format!("не прочитать {lib}: {e}"))?;
    let imports: Vec<(String, u16, u16, u16)> = parse_archive(&raw)?
        .iter()
        .filter_map(|m| decode_short_import(&m.data))
        .collect();
    if imports.is_empty() {
        return Err(format!("в {def} нет ни одного импорта"));
    }

    // Ключ уникален для одной библиотеки: имя DLL + хеш каталога сборки.
    let base = dll
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '_' { c } else { '_' })
        .collect::<String>();
    let salt = lib_path
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let key = format!("{base}_{}", fnv1a(&salt));
    let head_symbol = format!("_head_{key}");
    let iname = format!("__iname_{key}");

    let mut members = vec![
        Member {
            name: format!("{key}t.o"),
            data: tail_object(&dll, &iname),
        },
        Member {
            name: format!("{key}h.o"),
            data: head_object(&head_symbol, &iname),
        },
    ];
    // → индекс члена архива
    let mut symbols: Vec<(String, usize)> = vec![(iname.clone(), 0), (head_symbol.clone(), 1)];
    for (i, (name, hint, name_type, import_type)) in imports.iter().enumerate() {
        // UNDECORATE: из hint/name убирается суффикс «@N»
        let import_name = if *name_type == 3 {
            name.split('@').next().unwrap_or(name)
        } else {
            name.as_str()
        };
        let is_code = *import_type == IMPORT_CODE;
        members.push(Member {
            name: format!("{key}s{i:05}.o"),
            data: import_object(import_name, *hint, is_code, &head_symbol),
        });
        symbols.push((format!("__imp_{import_name}"), 2 + i));
        if is_code {
            symbols.push((import_name.to_owned(), 2 + i));
        }
    }
    symbols.sort();
    symbols.dedup_by(|a, b| a.0 == b.0);

    std::fs::write(&lib, write_archive(&members, &symbols)).map_err(|e| format!("не записать {lib}: {e}"))?;
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("dlltool-lld: {e}");
        std::process::exit(1);
    }
}
