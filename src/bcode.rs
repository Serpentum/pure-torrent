//! Минимальный bencode-кодек (BEP 3). Строки всегда декодируются в `Vec<u8>`.

use std::collections::BTreeMap;
use std::fmt;

/// Глубина вложенности списков/словарей: legit-торренты не заходят глубже десяти,
/// а злонамеренный ответ трекера или пира не должен ронять стек.
const MAX_DEPTH: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BcodeError(pub String);

impl fmt::Display for BcodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BcodeError {}

fn err(msg: impl Into<String>) -> BcodeError {
    BcodeError(msg.into())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BValue {
    Int(i64),
    Bytes(Vec<u8>),
    List(Vec<BValue>),
    /// Ключи отсортированы по байтам — как и при кодировании в Python.
    Dict(BTreeMap<Vec<u8>, BValue>),
}

impl From<i64> for BValue {
    fn from(n: i64) -> Self {
        BValue::Int(n)
    }
}

impl From<i32> for BValue {
    fn from(n: i32) -> Self {
        BValue::Int(i64::from(n))
    }
}

impl From<u32> for BValue {
    fn from(n: u32) -> Self {
        BValue::Int(i64::from(n))
    }
}

impl From<u64> for BValue {
    fn from(n: u64) -> Self {
        BValue::Int(i64::try_from(n).expect("целое bencode не помещается в i64"))
    }
}

impl<const N: usize> From<&[u8; N]> for BValue {
    fn from(b: &[u8; N]) -> Self {
        BValue::Bytes(b.to_vec())
    }
}

impl From<&[u8]> for BValue {
    fn from(b: &[u8]) -> Self {
        BValue::Bytes(b.to_vec())
    }
}

impl From<Vec<u8>> for BValue {
    fn from(b: Vec<u8>) -> Self {
        BValue::Bytes(b)
    }
}

impl From<&str> for BValue {
    fn from(s: &str) -> Self {
        BValue::Bytes(s.as_bytes().to_vec())
    }
}

impl From<Vec<BValue>> for BValue {
    fn from(items: Vec<BValue>) -> Self {
        BValue::List(items)
    }
}

impl BValue {
    pub fn as_int(&self) -> Option<i64> {
        match self {
            BValue::Int(n) => Some(*n),
            _ => None,
        }
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            BValue::Bytes(b) => Some(b),
            _ => None,
        }
    }

    pub fn as_list(&self) -> Option<&[BValue]> {
        match self {
            BValue::List(items) => Some(items),
            _ => None,
        }
    }

    pub fn as_dict(&self) -> Option<&BTreeMap<Vec<u8>, BValue>> {
        match self {
            BValue::Dict(map) => Some(map),
            _ => None,
        }
    }

    /// Значение словаря по ключу (для не-словарей — None).
    pub fn get(&self, key: &[u8]) -> Option<&BValue> {
        self.as_dict().and_then(|d| d.get(key))
    }

    /// Содержит ли словарь ключ (для не-словарей — false).
    pub fn has(&self, key: &[u8]) -> bool {
        self.as_dict().is_some_and(|d| d.contains_key(key))
    }

    /// Истинность в духе Python: не ноль и не пустая строка/список/словарь.
    pub fn is_truthy(&self) -> bool {
        match self {
            BValue::Int(n) => *n != 0,
            BValue::Bytes(b) => !b.is_empty(),
            BValue::List(l) => !l.is_empty(),
            BValue::Dict(d) => !d.is_empty(),
        }
    }
}

// ---------- кодирование ----------

fn push_int(mut n: u64, out: &mut Vec<u8>) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.extend_from_slice(&buf[i..]);
}

pub fn encode(value: &BValue) -> Vec<u8> {
    let mut out = Vec::new();
    encode_into(value, &mut out);
    out
}

pub fn encode_into(value: &BValue, out: &mut Vec<u8>) {
    match value {
        BValue::Int(n) => {
            out.push(b'i');
            if *n < 0 {
                out.push(b'-');
            }
            push_int(n.unsigned_abs(), out);
            out.push(b'e');
        }
        BValue::Bytes(b) => {
            push_int(b.len() as u64, out);
            out.push(b':');
            out.extend_from_slice(b);
        }
        BValue::List(items) => {
            out.push(b'l');
            for item in items {
                encode_into(item, out);
            }
            out.push(b'e');
        }
        BValue::Dict(map) => {
            out.push(b'd');
            for (k, v) in map {
                encode_into(&BValue::Bytes(k.clone()), out);
                encode_into(v, out);
            }
            out.push(b'e');
        }
    }
}

// ---------- декодирование ----------

/// Целое как `int()` в Python: знак, пробелы по краям и подчёркивания между цифрами допустимы.
fn parse_int(b: &[u8]) -> Option<i64> {
    let s = std::str::from_utf8(b).ok()?;
    let s = s.trim();
    let (neg, digits) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    if digits.is_empty() {
        return None;
    }
    let mut clean = String::with_capacity(digits.len());
    let mut prev_underscore = true; // подчёркивание в начале недопустимо
    for c in digits.chars() {
        if c == '_' {
            if prev_underscore {
                return None;
            }
            prev_underscore = true;
        } else if c.is_ascii_digit() {
            prev_underscore = false;
            clean.push(c);
        } else {
            return None;
        }
    }
    if prev_underscore {
        return None; // подчёркивание в конце
    }
    if neg {
        format!("-{clean}").parse().ok()
    } else {
        clean.parse().ok()
    }
}

pub fn decode(data: &[u8]) -> Result<BValue, BcodeError> {
    let (value, end) = decode_at(data, 0, 0)?;
    if end != data.len() {
        return Err(err("лишние данные после значения"));
    }
    Ok(value)
}

/// Декодирует значение с позиции `pos`; возвращает (значение, позиция конца).
pub fn decode_prefix(data: &[u8], pos: usize) -> Result<(BValue, usize), BcodeError> {
    decode_at(data, pos, 0)
}

fn decode_at(data: &[u8], pos: usize, depth: usize) -> Result<(BValue, usize), BcodeError> {
    if depth >= MAX_DEPTH {
        return Err(err("слишком глубокая вложенность"));
    }
    let limit = data.len();
    if pos >= limit {
        return Err(err("неожиданный конец данных"));
    }
    let c = data[pos];
    if c == b'i' {
        let rel_end = data[pos + 1..].iter().position(|&b| b == b'e');
        let Some(rel_end) = rel_end else {
            return Err(err("целое без завершения"));
        };
        let end = pos + 1 + rel_end;
        let n = parse_int(&data[pos + 1..end]).ok_or_else(|| err("плохое целое"))?;
        return Ok((BValue::Int(n), end + 1));
    }
    if c == b'l' {
        let mut pos = pos + 1;
        let mut out = Vec::new();
        loop {
            if pos >= limit {
                return Err(err("список без 'e'"));
            }
            if data[pos] == b'e' {
                return Ok((BValue::List(out), pos + 1));
            }
            let (v, p) = decode_at(data, pos, depth + 1)?;
            out.push(v);
            pos = p;
        }
    }
    if c == b'd' {
        let mut pos = pos + 1;
        let mut out = BTreeMap::new();
        loop {
            if pos >= limit {
                return Err(err("словарь без 'e'"));
            }
            if data[pos] == b'e' {
                return Ok((BValue::Dict(out), pos + 1));
            }
            let (k, p) = decode_at(data, pos, depth + 1)?;
            let BValue::Bytes(key) = k else {
                return Err(err("ключ словаря не строка"));
            };
            let (v, p) = decode_at(data, p, depth + 1)?;
            out.insert(key, v);
            pos = p;
        }
    }
    if c.is_ascii_digit() {
        let colon = data[pos..(pos + 12).min(limit)]
            .iter()
            .position(|&b| b == b':')
            .map(|rel| pos + rel);
        let Some(colon) = colon else {
            return Err(err("длина строки без ':'"));
        };
        let n = parse_int(&data[pos..colon]).ok_or_else(|| err("плохая длина строки"))?;
        if n < 0 {
            return Err(err("строка выходит за границы данных"));
        }
        let start = colon + 1;
        let end = start.checked_add(n as usize).filter(|&e| e <= limit);
        let Some(end) = end else {
            return Err(err("строка выходит за границы данных"));
        };
        return Ok((BValue::Bytes(data[start..end].to_vec()), end));
    }
    Err(BcodeError(format!("неожиданный символ на позиции {pos}")))
}

/// Для bencode-словаря верхнего уровня — (начало, конец) сырых байт значения по ключу.
/// `Ok(None)` — ключа нет.
pub fn dict_value_span(data: &[u8], key: &[u8]) -> Result<Option<(usize, usize)>, BcodeError> {
    if data.first() != Some(&b'd') {
        return Err(err("ожидался словарь верхнего уровня"));
    }
    let limit = data.len();
    let mut pos = 1;
    while pos >= limit || data[pos] != b'e' {
        if pos >= limit {
            return Err(err("словарь без 'e'"));
        }
        let (k, p) = decode_at(data, pos, 1)?;
        let BValue::Bytes(k) = k else {
            return Err(err("ключ словаря не строка"));
        };
        pos = p;
        let (_, p) = decode_at(data, pos, 1)?;
        if k == key {
            return Ok(Some((pos, p)));
        }
        pos = p;
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes_pairs(pairs: &[(&[u8], BValue)]) -> BValue {
        BValue::Dict(pairs.iter().map(|(k, v)| (k.to_vec(), v.clone())).collect())
    }

    #[test]
    fn encode_primitives() {
        assert_eq!(encode(&BValue::Int(0)), b"i0e");
        assert_eq!(encode(&BValue::Int(42)), b"i42e");
        assert_eq!(encode(&BValue::Int(-7)), b"i-7e");
        assert_eq!(encode(&BValue::Int(i64::MIN)), b"i-9223372036854775808e");
        assert_eq!(encode(&BValue::Bytes(b"".to_vec())), b"0:");
        assert_eq!(encode(&BValue::Bytes(b"abc".to_vec())), b"3:abc");
        assert_eq!(encode(&BValue::List(vec![])), b"le");
        assert_eq!(encode(&bytes_pairs(&[])), b"de");
    }

    #[test]
    fn encode_sorts_dict_keys_by_bytes() {
        // сортировка по байтам, не по алфавиту юникода: "z" < "~" < "\xff"
        let d = bytes_pairs(&[
            (b"\xff", BValue::Int(3)),
            (b"aa", BValue::Int(1)),
            (b"a\x00", BValue::Int(0)),
            (b"zz", BValue::Int(2)),
        ]);
        assert_eq!(encode(&d), b"d2:a\x00i0e2:aai1e2:zzi2e1:\xffi3ee");
    }

    #[test]
    fn decode_roundtrip_nested() {
        let src = b"d4:infod6:lengthi5e4:name5:helloe3:xxxl1:A1:Bee";
        let (v, end) = decode_prefix(src, 0).unwrap();
        assert_eq!(end, src.len());
        assert_eq!(encode(&v), src);
        assert_eq!(
            v.get(b"xxx").unwrap(),
            &BValue::List(vec![b"A".into(), b"B".into()])
        );
        assert_eq!(
            v.get(b"info").unwrap().get(b"length"),
            Some(&BValue::Int(5))
        );
    }

    #[test]
    fn decode_rejects_trailing_data_only_in_decode() {
        assert!(decode(b"i1ei2e").is_err());
        assert!(decode(b"i1e").is_ok());
        let (_, end) = decode_prefix(b"i1ejunk", 0).unwrap();
        assert_eq!(end, 3);
    }

    #[test]
    fn decode_int_is_lenient_like_python_int() {
        assert_eq!(decode(b"i007e").unwrap(), BValue::Int(7));
        assert_eq!(decode(b"i+5e").unwrap(), BValue::Int(5));
        assert_eq!(decode(b"i 5 e").unwrap(), BValue::Int(5));
        assert_eq!(decode(b"i1_0e").unwrap(), BValue::Int(10));
        assert!(decode(b"i-0e").is_ok());
        assert!(decode(b"i-e").is_err());
        assert!(decode(b"ie").is_err());
        assert!(decode(b"i 1__0 e").is_err());
        assert!(decode(b"i1_e").is_err());
        assert!(decode(b"i9223372036854775808e").is_err()); // не влезает в i64
    }

    #[test]
    fn decode_errors_match_python_messages() {
        assert_eq!(decode(b"").unwrap_err().0, "неожиданный конец данных");
        assert_eq!(decode(b"i12").unwrap_err().0, "целое без завершения");
        assert_eq!(decode(b"ix e").unwrap_err().0, "плохое целое");
        assert_eq!(decode(b"li1e").unwrap_err().0, "список без 'e'");
        assert_eq!(decode(b"d1:a").unwrap_err().0, "неожиданный конец данных");
        assert_eq!(decode(b"d1:ai1e").unwrap_err().0, "словарь без 'e'");
        assert_eq!(
            decode(b"di1e4:namee").unwrap_err().0,
            "ключ словаря не строка"
        );
        assert_eq!(decode(b"12abc").unwrap_err().0, "длина строки без ':'");
        assert_eq!(decode(b"1x:abc").unwrap_err().0, "плохая длина строки");
        assert_eq!(
            decode(b"-5:abc").unwrap_err().0,
            "неожиданный символ на позиции 0"
        );
        assert_eq!(
            decode(b"9:abc").unwrap_err().0,
            "строка выходит за границы данных"
        );
        assert_eq!(
            decode(b"x").unwrap_err().0,
            "неожиданный символ на позиции 0"
        );
        assert_eq!(
            decode(b"d1:ax").unwrap_err().0,
            "неожиданный символ на позиции 4"
        );
    }

    #[test]
    fn duplicate_keys_last_wins() {
        let v = decode(b"d1:ai1e1:ai2ee").unwrap();
        assert_eq!(v.get(b"a"), Some(&BValue::Int(2)));
    }

    #[test]
    fn deeply_nested_input_is_rejected_not_crashed() {
        let mut src = vec![b'l'; MAX_DEPTH + 1];
        src.extend(std::iter::repeat_n(b'e', MAX_DEPTH + 1));
        assert_eq!(decode(&src).unwrap_err().0, "слишком глубокая вложенность");
        let mut ok = vec![b'l'; MAX_DEPTH];
        ok.extend(std::iter::repeat_n(b'e', MAX_DEPTH));
        assert!(decode(&ok).is_ok());
    }

    #[test]
    fn long_string_length_is_not_looked_up_beyond_12_chars() {
        let mut src = b"4:".to_vec();
        src.extend(std::iter::repeat_n(b'a', 4));
        let (_, end) = decode_prefix(&src, 0).unwrap();
        assert_eq!(end, src.len());
    }

    #[test]
    fn dict_value_span_returns_raw_bytes() {
        // info лежит не первым и содержит вложенный словарь
        let src = b"d8:announce3:udp4:infod6:lengthi5e4:name5:helloee";
        let (start, end) = dict_value_span(src, b"info").unwrap().unwrap();
        assert_eq!(&src[start..end], b"d6:lengthi5e4:name5:helloe");
        assert_eq!(dict_value_span(src, b"nope").unwrap(), None);
        assert_eq!(
            dict_value_span(b"i1e", b"info").unwrap_err().0,
            "ожидался словарь верхнего уровня"
        );
        assert_eq!(
            dict_value_span(b"d4:info", b"info").unwrap_err().0,
            "неожиданный конец данных"
        );
        assert_eq!(
            dict_value_span(b"d4:infoi1e", b"info").unwrap(),
            Some((7, 10))
        );
    }

    #[test]
    fn truthiness_follows_python() {
        assert!(!BValue::Int(0).is_truthy());
        assert!(BValue::Int(-1).is_truthy());
        assert!(!BValue::Bytes(vec![]).is_truthy());
        assert!(BValue::List(vec![]).as_list().is_some());
        assert!(!BValue::List(vec![]).is_truthy());
        assert!(BValue::Bytes(b"x".to_vec()).is_truthy());
    }
}
