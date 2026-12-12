//! Выбор кусков/блоков для скачивания: редкие вперёд или последовательно.
//! Готовность и кандидаты хранятся битовыми картами.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use rand::rngs::SmallRng;
use rand::{RngExt, SeedableRng};

pub const BLOCK_SIZE: u32 = 16384;
pub const MAX_ACTIVE_PIECES: usize = 24;
pub const SAMPLE_PIECES: usize = 64;

/// Битовая карта протокола: бит 0 — старший бит байта 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bitfield {
    bytes: Vec<u8>,
}

impl Bitfield {
    pub fn new(len_bytes: usize) -> Self {
        Bitfield {
            bytes: vec![0; len_bytes],
        }
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        Bitfield {
            bytes: bytes.to_vec(),
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Вне карты бита нет.
    pub fn get(&self, i: usize) -> bool {
        self.bytes
            .get(i >> 3)
            .is_some_and(|b| b & (0x80 >> (i & 7)) != 0)
    }

    pub fn set(&mut self, i: usize) {
        if let Some(b) = self.bytes.get_mut(i >> 3) {
            *b |= 0x80 >> (i & 7);
        }
    }

    pub fn unset(&mut self, i: usize) {
        if let Some(b) = self.bytes.get_mut(i >> 3) {
            *b &= !(0x80 >> (i & 7));
        }
    }

    pub fn any(&self) -> bool {
        self.bytes.iter().any(|&b| b != 0)
    }

    /// Есть ли общий установленный бит (карты одной длины).
    pub fn overlaps(&self, other: &[u8]) -> bool {
        self.bytes.iter().zip(other).any(|(a, b)| a & b != 0)
    }

    /// Побитовое И; карты должны быть одной длины.
    pub fn and(&self, other: &Bitfield) -> Bitfield {
        Bitfield {
            bytes: self
                .bytes
                .iter()
                .zip(&other.bytes)
                .map(|(a, b)| a & b)
                .collect(),
        }
    }

    /// Установленные биты по возрастанию индексов (пустые байты пропускаются).
    fn bits(&self) -> impl Iterator<Item = usize> + '_ {
        self.bytes
            .iter()
            .enumerate()
            .filter(|(_, b)| **b != 0)
            .flat_map(|(i, b)| {
                (0..8usize)
                    .filter(move |&k| b & (0x80 >> k) != 0)
                    .map(move |k| i * 8 + k)
            })
    }
}

fn piece_size_of(piece_length: u64, total_size: u64, num_pieces: usize, p: usize) -> u64 {
    if p < num_pieces {
        piece_length.min(total_size.saturating_sub(p as u64 * piece_length))
    } else {
        0
    }
}

fn blocks_in(size: u64) -> u32 {
    size.div_ceil(u64::from(BLOCK_SIZE)).max(1) as u32
}

pub struct Picker {
    pub num_pieces: usize,
    pub piece_length: u64,
    pub total_size: u64,
    have: Bitfield,
    /// 1 = кусок ещё не скачан (кандидаты)
    want_bits: Bitfield,
    /// Маска нужных кусков (None = все): куски, целиком лежащие в исключённых
    /// файлах, не качаются и не входят в прогресс
    wanted: Option<Bitfield>,
    wanted_count: usize,
    have_count: usize,
    have_bytes: u64,
    pub avail: Vec<u32>,
    blocks_per: Vec<u32>,
    /// piece → полученные блоки
    done: BTreeMap<u32, BTreeSet<u32>>,
    /// piece → блок → ключи пиров, запросивших блок
    req: HashMap<u32, HashMap<u32, BTreeSet<u64>>>,
    sequential: bool,
    rng: SmallRng,
}

impl Picker {
    pub fn new(num_pieces: usize, piece_length: u64, total_size: u64) -> Self {
        Self::with_rng(
            num_pieces,
            piece_length,
            total_size,
            SmallRng::from_rng(&mut rand::rng()),
        )
    }

    pub fn with_rng(num_pieces: usize, piece_length: u64, total_size: u64, rng: SmallRng) -> Self {
        let mut want_bits = Bitfield::new(num_pieces.div_ceil(8));
        for i in 0..num_pieces {
            want_bits.set(i);
        }
        let blocks_per = (0..num_pieces)
            .map(|p| blocks_in(piece_size_of(piece_length, total_size, num_pieces, p)))
            .collect();
        Picker {
            num_pieces,
            piece_length,
            total_size,
            have: Bitfield::new(num_pieces.div_ceil(8)),
            want_bits,
            wanted: None,
            wanted_count: num_pieces,
            have_count: 0,
            have_bytes: 0,
            avail: vec![0; num_pieces],
            blocks_per,
            done: BTreeMap::new(),
            req: HashMap::new(),
            sequential: false,
            rng,
        }
    }

    // ---------- состояние ----------

    pub fn sequential(&self) -> bool {
        self.sequential
    }

    pub fn set_sequential(&mut self, on: bool) {
        self.sequential = on;
    }

    /// Маска нужных кусков (bitfield, 1 = качаем). Звать до set_bitfield.
    pub fn set_wanted(&mut self, mask: Option<&[u8]>) {
        self.wanted = mask.map(Bitfield::from_bytes);
        self.wanted_count = (0..self.num_pieces)
            .filter(|&i| self.wanted_piece(i))
            .count();
        if let Some(wanted) = &self.wanted {
            self.want_bits = self.want_bits.and(wanted);
        }
    }

    pub fn wanted_piece(&self, p: usize) -> bool {
        match &self.wanted {
            None => true,
            Some(wanted) => p < self.num_pieces && wanted.get(p),
        }
    }

    pub fn num_have(&self) -> usize {
        self.have_count
    }

    pub fn have_piece(&self, i: u32) -> bool {
        (i as usize) < self.num_pieces && self.have.get(i as usize)
    }

    pub fn is_complete(&self) -> bool {
        self.have_count >= self.wanted_count
    }

    pub fn bytes_done(&self) -> u64 {
        self.done
            .iter()
            .fold(self.have_bytes, |total, (&p, blocks)| {
                blocks
                    .iter()
                    .fold(total, |total, &b| total + u64::from(self.block_size(p, b)))
            })
    }

    pub fn piece_size(&self, p: u32) -> u64 {
        piece_size_of(
            self.piece_length,
            self.total_size,
            self.num_pieces,
            p as usize,
        )
    }

    pub fn block_size(&self, p: u32, b: u32) -> u32 {
        u64::from(BLOCK_SIZE).min(
            self.piece_size(p)
                .saturating_sub(u64::from(b) * u64::from(BLOCK_SIZE)),
        ) as u32
    }

    pub fn have(&self) -> &Bitfield {
        &self.have
    }

    pub fn have_bits(&self) -> &[u8] {
        self.have.as_bytes()
    }

    pub fn set_have(&mut self, p: u32) {
        if self.have_piece(p) {
            return;
        }
        self.have.set(p as usize);
        self.want_bits.unset(p as usize);
        if self.wanted_piece(p as usize) {
            self.have_count += 1;
            self.have_bytes += self.piece_size(p);
        }
        self.done.remove(&p);
        self.req.remove(&p);
    }

    pub fn reset_piece(&mut self, p: u32) {
        if self.have_piece(p) {
            self.have.unset(p as usize);
            if self.wanted_piece(p as usize) {
                self.have_count -= 1;
                self.have_bytes -= self.piece_size(p);
            }
        }
        self.want_bits.set(p as usize);
        self.done.remove(&p);
        self.req.remove(&p);
    }

    /// Задать готовность целиком (после проверки диска).
    pub fn set_bitfield(&mut self, bf: &[u8]) {
        self.have = Bitfield::from_bytes(bf);
        let mut want = Bitfield::new(self.have.as_bytes().len());
        self.have_count = 0;
        self.have_bytes = 0;
        for i in 0..self.num_pieces {
            if self.have.get(i) {
                if self.wanted_piece(i) {
                    self.have_count += 1;
                    self.have_bytes += self.piece_size(i as u32);
                }
            } else {
                want.set(i);
            }
        }
        if let Some(wanted) = &self.wanted {
            want = want.and(wanted);
        }
        self.want_bits = want;
        self.done.clear();
        self.req.clear();
    }

    // ---------- доступность ----------

    /// Карта чужой длины — как и её отсутствие — игнорируется.
    fn same_len<'a>(&self, bf: Option<&'a [u8]>) -> Option<&'a [u8]> {
        bf.filter(|bf| bf.len() == self.have.as_bytes().len())
    }

    pub fn peer_has(&mut self, bf: Option<&[u8]>) {
        let Some(bf) = self.same_len(bf) else {
            return;
        };
        let bf = Bitfield::from_bytes(bf);
        for i in 0..self.num_pieces {
            if bf.get(i) {
                self.avail[i] = self.avail[i].saturating_add(1);
            }
        }
    }

    pub fn peer_gone(&mut self, bf: Option<&[u8]>) {
        let Some(bf) = self.same_len(bf) else {
            return;
        };
        let bf = Bitfield::from_bytes(bf);
        for i in 0..self.num_pieces {
            if bf.get(i) {
                self.avail[i] = self.avail[i].saturating_sub(1);
            }
        }
    }

    pub fn peer_set_bit(&mut self, i: u32) {
        if let Some(a) = self.avail.get_mut(i as usize) {
            *a = a.saturating_add(1);
        }
    }

    /// Нужен ли нам хоть один кусок, который есть у пира.
    pub fn wants(&self, bf: Option<&[u8]>) -> bool {
        match self.same_len(bf) {
            Some(bf) => !self.is_complete() && self.want_bits.overlaps(bf),
            None => false,
        }
    }

    // ---------- выбор блоков ----------

    fn free_block(&self, p: u32) -> Option<u32> {
        let Some(done) = self.done.get(&p) else {
            return (self.blocks_per[p as usize] > 0).then_some(0);
        };
        let req = self.req.get(&p);
        (0..self.blocks_per[p as usize])
            .find(|&b| !done.contains(&b) && !req.is_some_and(|r| r.contains_key(&b)))
    }

    /// Активный кусок со свободным блоком, самый редкий.
    fn pick_active(&mut self, cand: &Bitfield) -> Option<u32> {
        let mut best: Option<(u32, f64, u32)> = None;
        for &p in self.done.keys() {
            if !cand.get(p as usize) || self.free_block(p).is_none() {
                continue;
            }
            let key = (self.avail[p as usize], self.rng.random::<f64>());
            if best.is_none_or(|b| (key.0, key.1) < (b.0, b.1)) {
                best = Some((key.0, key.1, p));
            }
        }
        best.map(|b| b.2)
    }

    /// Новый кусок из кандидатов (ещё не активный), редкий вперёд.
    fn pick_new(&mut self, cand: &Bitfield) -> Option<u32> {
        if !cand.any() {
            return None;
        }
        if self.sequential {
            // первые восемь кандидатов с наименьшими индексами
            return cand
                .bits()
                .take(8)
                .find(|idx| !self.done.contains_key(&(*idx as u32)))
                .map(|idx| idx as u32);
        }
        let mut best: Option<(u32, f64, u32)> = None;
        for idx in cand.bits().take(SAMPLE_PIECES).map(|idx| idx as u32) {
            if self.done.contains_key(&idx) {
                continue;
            }
            let key = (self.avail[idx as usize], self.rng.random::<f64>());
            if best.is_none_or(|b| (key.0, key.1) < (b.0, b.1)) {
                best = Some((key.0, key.1, idx));
            }
            if self.done.len() >= MAX_ACTIVE_PIECES {
                break;
            }
        }
        best.map(|b| b.2)
    }

    /// Блок, не полученный и не запрошенный этим пиром (повторный запрос в эндгейме).
    fn endgame_block(&self, p: u32, peer_key: u64) -> Option<u32> {
        let empty = BTreeSet::new();
        let done = self.done.get(&p).unwrap_or(&empty);
        (0..self.blocks_per[p as usize]).find(|&b| {
            !done.contains(&b) && !self.requesters(p, b * BLOCK_SIZE).contains(&peer_key)
        })
    }

    /// → [(piece, begin, length)]; блоки помечаются запрошенными этим пиром.
    pub fn pick(&mut self, peer_key: u64, bf: Option<&[u8]>, count: usize) -> Vec<(u32, u32, u32)> {
        let Some(bf) = self.same_len(bf) else {
            return Vec::new();
        };
        if self.is_complete() {
            return Vec::new();
        }
        let cand = self.want_bits.and(&Bitfield::from_bytes(bf));
        let mut out = Vec::new();
        while out.len() < count {
            let p = match self.pick_active(&cand) {
                Some(p) => p,
                None => {
                    if self.done.len() >= MAX_ACTIVE_PIECES {
                        break;
                    }
                    let Some(p) = self.pick_new(&cand) else {
                        break;
                    };
                    self.done.entry(p).or_default();
                    p
                }
            };
            let b = match self.free_block(p) {
                Some(b) => b,
                None => match self.endgame_block(p, peer_key) {
                    Some(b) => b,
                    None => break,
                },
            };
            self.req
                .entry(p)
                .or_default()
                .entry(b)
                .or_default()
                .insert(peer_key);
            out.push((p, b * BLOCK_SIZE, self.block_size(p, b)));
        }
        out
    }

    // ---------- получение блоков ----------

    /// Отметить блок полученным; True — кусок собран.
    pub fn got_block(&mut self, p: u32, begin: u32) -> bool {
        let Some(&count) = self.blocks_per.get(p as usize) else {
            return false;
        };
        let b = begin / BLOCK_SIZE;
        if b >= count {
            return false;
        }
        let done = self.done.entry(p).or_default();
        done.insert(b);
        if let Some(req) = self.req.get_mut(&p) {
            req.remove(&b);
        }
        done.len() as u32 >= count
    }

    pub fn has_block(&self, p: u32, begin: u32) -> bool {
        self.done
            .get(&p)
            .is_some_and(|blocks| blocks.contains(&(begin / BLOCK_SIZE)))
    }

    /// Снять все запросы пира (при отключении).
    pub fn release(&mut self, peer_key: u64) {
        for req in self.req.values_mut() {
            req.retain(|_, peers| {
                peers.remove(&peer_key);
                !peers.is_empty()
            });
        }
        self.req.retain(|_, req| !req.is_empty());
    }

    pub fn requesters(&self, p: u32, begin: u32) -> BTreeSet<u64> {
        self.req
            .get(&p)
            .and_then(|req| req.get(&(begin / BLOCK_SIZE)))
            .cloned()
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const L: u64 = BLOCK_SIZE as u64;

    fn picker(num_pieces: usize, piece_length: u64) -> Picker {
        Picker::with_rng(
            num_pieces,
            piece_length,
            num_pieces as u64 * piece_length,
            SmallRng::seed_from_u64(7),
        )
    }

    fn bits_of(indices: &[usize]) -> Vec<u8> {
        let mut bf = Bitfield::new(
            indices
                .iter()
                .copied()
                .max()
                .unwrap_or(0)
                .div_ceil(8)
                .max(1),
        );
        for &i in indices {
            bf.set(i);
        }
        bf.as_bytes().to_vec()
    }

    fn full(num_pieces: usize) -> Vec<u8> {
        bits_of(&(0..num_pieces).collect::<Vec<_>>())
    }

    #[test]
    fn bitfield_basics() {
        let mut bf = Bitfield::new(2);
        assert!(!bf.any());
        bf.set(0);
        bf.set(9);
        bf.set(15);
        assert_eq!(bf.as_bytes(), &[0x80, 0x41]);
        assert!(bf.get(0) && bf.get(9) && bf.get(15));
        assert!(!bf.get(1) && !bf.get(8) && !bf.get(16)); // 16 — вне карты
        bf.set(100); // вне карты — игнор
        assert_eq!(bf.as_bytes(), &[0x80, 0x41]);
        assert_eq!(Bitfield::from_bytes(&[0x80, 0x41]), bf);
        bf.unset(9);
        assert_eq!(bf.as_bytes(), &[0x80, 0x01]);
        assert_eq!(
            Bitfield::from_bytes(&[0xF0, 0x0F])
                .bits()
                .collect::<Vec<_>>(),
            vec![0, 1, 2, 3, 12, 13, 14, 15]
        );
        let a = Bitfield::from_bytes(&[0b1010_0000, 0xFF]);
        let b = Bitfield::from_bytes(&[0b0110_0000, 0x0F]);
        assert_eq!(a.and(&b).as_bytes(), &[0b0010_0000, 0x0F]);
        assert!(a.overlaps(&[0x20, 0x00]));
        assert!(!a.overlaps(&[0x01, 0x00]));
    }

    #[test]
    fn sequential_pick_goes_in_order() {
        let mut p = picker(20, 2 * L);
        p.set_sequential(true);
        assert!(p.sequential());
        assert_eq!(
            p.pick(1, Some(&full(20)), 5),
            vec![
                (0, 0, BLOCK_SIZE),
                (0, BLOCK_SIZE, BLOCK_SIZE),
                (1, 0, BLOCK_SIZE),
                (1, BLOCK_SIZE, BLOCK_SIZE),
                (2, 0, BLOCK_SIZE)
            ]
        );
    }

    #[test]
    fn rarest_first_within_sample() {
        // десять кусков: у третьего нет владельцев, у остальных по три — он и выбирается
        let mut p = picker(10, L);
        for a in p.avail.iter_mut() {
            *a = 3;
        }
        p.avail[3] = 0;
        assert_eq!(p.pick(1, Some(&full(10)), 1), vec![(3, 0, BLOCK_SIZE)]);
        // следующий редкий — седьмой
        p.avail[7] = 0;
        assert_eq!(p.pick(2, Some(&full(10)), 1), vec![(7, 0, BLOCK_SIZE)]);
    }

    #[test]
    fn new_piece_candidates_match_python_order() {
        let mut p = picker(1000, L);
        let got = p.pick(1, Some(&full(1000)), 60);
        assert_eq!(got.len(), MAX_ACTIVE_PIECES);
        let pieces: BTreeSet<u32> = got.iter().map(|g| g.0).collect();
        assert_eq!(pieces.len(), MAX_ACTIVE_PIECES);
        assert!(pieces.iter().all(|&p| p < SAMPLE_PIECES as u32));
    }

    #[test]
    fn got_block_completes_piece_and_updates_counts() {
        let mut p = picker(2, 2 * L);
        p.pick(1, Some(&full(2)), 2);
        assert!(!p.got_block(0, 0));
        assert!(p.has_block(0, 0));
        assert!(!p.has_block(0, BLOCK_SIZE));
        assert_eq!(p.bytes_done(), L);
        assert!(p.got_block(0, BLOCK_SIZE));
        assert!(!p.got_block(0, BLOCK_SIZE * 9)); // за пределами куска
        assert!(!p.got_block(7, 0));
        assert!(p.requesters(0, 0).is_empty()); // запрос снят вместе с блоком
        p.set_have(0);
        assert!(p.have_piece(0));
        assert_eq!(p.num_have(), 1);
        assert_eq!(p.bytes_done(), 2 * L);
        assert!(!p.is_complete());
        p.set_bitfield(&full(2));
        assert!(p.is_complete());
        assert_eq!(p.bytes_done(), 4 * L);
        assert!(p.pick(2, Some(&full(2)), 4).is_empty());
        assert!(!p.wants(Some(&full(2))));
    }

    #[test]
    fn fully_requested_piece_is_not_re_requested() {
        // один кусок из двух блоков: первый пир забрал оба, второму не достаётся ничего
        let mut p = picker(1, 2 * L);
        assert_eq!(p.pick(1, Some(&full(1)), 5).len(), 2);
        assert!(p.pick(2, Some(&full(1)), 5).is_empty());
        assert_eq!(p.requesters(0, 0), BTreeSet::from([1]));
        assert_eq!(p.requesters(0, BLOCK_SIZE), BTreeSet::from([1]));
        p.release(1);
        assert!(p.requesters(0, 0).is_empty());
        assert_eq!(p.pick(2, Some(&full(1)), 5).len(), 2);
        assert_eq!(p.requesters(0, 0), BTreeSet::from([2]));
        p.release(99); // неизвестный пир ничего не меняет
        assert_eq!(p.requesters(0, 0), BTreeSet::from([2]));
    }

    #[test]
    fn wanted_mask_excludes_pieces_from_progress_and_picking() {
        let mut p = picker(10, L);
        p.set_wanted(Some(&bits_of(&[0, 1, 2, 3, 4])));
        p.set_sequential(true);
        for i in 0u32..5 {
            assert_eq!(p.pick(1, Some(&full(10)), 1), vec![(i, 0, BLOCK_SIZE)]);
            assert!(p.got_block(i, 0));
            p.set_have(i);
        }
        assert!(p.is_complete());
        assert_eq!(p.num_have(), 5);
        assert_eq!(p.bytes_done(), 5 * L);
        assert!(p.pick(1, Some(&full(10)), 3).is_empty());
        // кусок вне маски не попадает в прогресс
        p.set_have(7);
        assert!(p.have_piece(7));
        assert_eq!(p.num_have(), 5);
        assert_eq!(p.bytes_done(), 5 * L);
        assert!(!p.wanted_piece(5));
        assert!(p.wanted_piece(4));
        // как в движке: готовность с диска → маска → готовность заново
        let mut p = picker(10, L);
        p.set_bitfield(&full(10));
        p.set_wanted(Some(&bits_of(&[0, 1, 2])));
        p.set_bitfield(&full(10));
        assert!(p.is_complete());
        assert_eq!(p.num_have(), 3);
        assert!(!p.wants(Some(&full(10))));
    }

    #[test]
    fn set_bitfield_restores_counts() {
        let mut p = picker(4, 2 * L);
        p.set_bitfield(&bits_of(&[1, 3]));
        assert_eq!(p.num_have(), 2);
        assert_eq!(p.bytes_done(), 4 * L);
        assert!(!p.wants(Some(&bits_of(&[1, 3]))));
        assert!(p.wants(Some(&bits_of(&[0]))));
        assert!(!p.wants(Some(&[0xFF, 0xFF, 0xFF]))); // другая длина
        assert!(!p.wants(None));
    }

    #[test]
    fn peer_availability() {
        let mut p = picker(10, L);
        let bf = bits_of(&[1, 3, 9]);
        p.peer_has(Some(&bf));
        assert_eq!(&p.avail[1..4], &[1, 0, 1]);
        assert_eq!(p.avail[9], 1);
        p.peer_set_bit(1);
        p.peer_set_bit(5);
        assert_eq!(p.avail[1], 2);
        p.peer_gone(Some(&bf));
        assert_eq!(p.avail[1], 1);
        p.peer_gone(Some(&bf));
        // ниже нуля не опускается
        assert_eq!(&p.avail[1..10], &[0, 0, 0, 0, 1, 0, 0, 0, 0]);
        // карта другой длины игнорируется
        let short = [0xFFu8; 1];
        p.peer_has(Some(&short));
        p.peer_gone(Some(&short));
        assert_eq!(p.avail.iter().sum::<u32>(), 1);
        assert!(p.pick(1, Some(&short), 3).is_empty());
        assert!(p.pick(1, None, 3).is_empty());
    }

    #[test]
    fn active_piece_must_be_available_on_the_requesting_peer() {
        let mut p = picker(2, 2 * L);
        let first = p.pick(1, Some(&full(2)), 1)[0].0;
        let other = 1 - first;
        let other_bitfield = bits_of(&[other as usize]);
        assert_eq!(
            p.pick(2, Some(&other_bitfield), 1),
            vec![(other, 0, BLOCK_SIZE)]
        );
    }

    #[test]
    fn active_pieces_are_capped() {
        let mut p = picker(100, L); // по одному блоку в куске
        let got = p.pick(1, Some(&full(100)), 60);
        assert_eq!(got.len(), MAX_ACTIVE_PIECES);
        let pieces: BTreeSet<u32> = got.iter().map(|g| g.0).collect();
        assert_eq!(pieces.len(), MAX_ACTIVE_PIECES);
        assert!(got.iter().all(|g| g.1 == 0 && g.2 == BLOCK_SIZE));
        // все активные уже запрошены, лимит достигнут — другому пиру ничего
        assert!(p.pick(2, Some(&full(100)), 5).is_empty());
        // освобождение запросов возвращает блоки
        p.release(1);
        assert_eq!(p.pick(2, Some(&full(100)), 60).len(), MAX_ACTIVE_PIECES);
    }

    #[test]
    fn reset_piece_returns_piece_to_candidates() {
        let mut p = picker(4, L);
        p.set_bitfield(&bits_of(&[0, 2]));
        assert_eq!(p.num_have(), 2);
        let only0 = bits_of(&[0]);
        assert!(!p.wants(Some(&only0)));
        p.reset_piece(0);
        assert!(!p.have_piece(0));
        assert_eq!(p.num_have(), 1);
        assert!(p.wants(Some(&only0)));
        assert_eq!(p.bytes_done(), L);
        assert_eq!(p.piece_size(9), 0);
        assert_eq!(p.block_size(9, 0), 0);
    }

    #[test]
    fn last_block_is_short_and_empty_piece_is_one_block() {
        let mut p = Picker::with_rng(2, 20_000, 20_500, SmallRng::seed_from_u64(1));
        assert_eq!(p.piece_size(0), 20_000);
        assert_eq!(p.piece_size(1), 500);
        assert_eq!(p.block_size(0, 1), 3_616);
        assert_eq!(p.block_size(1, 0), 500);
        p.set_sequential(true);
        assert_eq!(
            p.pick(1, Some(&full(2)), 5),
            vec![(0, 0, BLOCK_SIZE), (0, BLOCK_SIZE, 3_616), (1, 0, 500)]
        );
        let mut empty = Picker::with_rng(1, L, 0, SmallRng::seed_from_u64(1));
        assert_eq!(empty.piece_size(0), 0);
        assert_eq!(empty.pick(1, Some(&full(1)), 3), vec![(0, 0, 0)]);
    }
}
