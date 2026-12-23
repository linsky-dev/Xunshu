//! Roaring 风格的 64-bit 分块压缩位图，用于宽查询候选集的零大数组拷贝交并聚合。
//!
//! 每个 32 位记录 ID 按高 16 位（`id >> 16`）切分为覆盖 `65536` 个连续 ID 的块，
//! 块内根据基数密度自适应选择存储形态：
//! - 稀疏块（基数 `<= 4096`）：有序去重的 `Array(Vec<u16>)`，最多占用 8 KiB；
//! - 密集块（基数 `> 4096`）：固定 8 KiB 的 `Bitset(Box<[u64; 1024]>)`，利用 64 位按位 `&` / `|` 指令批量求交并。

const ARRAY_MAX_CARDINALITY: usize = 4096;
const BITSET_WORDS: usize = 1024;

/// 单个 65536-ID 分块的自适应容器。
#[derive(Debug, Clone, PartialEq, Eq)]
enum Chunk {
    /// 稀疏有序数组，严格递增且基数在 `1..=4096`。
    Array(Vec<u16>),
    /// 密集 64-bit 位图（8 KiB），基数在 `4097..=65536`。
    Bitset {
        words: Box<[u64; BITSET_WORDS]>,
        len: u32,
    },
}

impl Chunk {
    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::Array(items) => items.len(),
            Self::Bitset { len, .. } => *len as usize,
        }
    }

    #[inline]
    fn contains(&self, lo: u16) -> bool {
        match self {
            Self::Array(items) => items.binary_search(&lo).is_ok(),
            Self::Bitset { words, .. } => bitset_test(words, lo),
        }
    }

    /// 按递增顺序向当前块尾部追加一个低 16 位值。
    /// 若 `lo` 未大于当前末尾，会安全退化为有序插入以维持严格递增不变量。
    #[inline]
    fn push_sorted(&mut self, lo: u16) -> bool {
        match self {
            Self::Array(items) => {
                if let Some(&last) = items.last() {
                    if lo == last {
                        return false;
                    }
                    if lo < last {
                        return self.insert(lo);
                    }
                }
                if items.len() < ARRAY_MAX_CARDINALITY {
                    items.push(lo);
                } else {
                    let mut words = array_to_bitset(items);
                    bitset_set(&mut words, lo);
                    let len = (items.len() + 1) as u32;
                    *self = Self::Bitset { words, len };
                }
                true
            }
            Self::Bitset { words, len } => {
                if bitset_set(words, lo) {
                    *len += 1;
                    true
                } else {
                    false
                }
            }
        }
    }

    /// 通用插入，返回是否为新插入的元素。
    fn insert(&mut self, lo: u16) -> bool {
        match self {
            Self::Array(items) => match items.binary_search(&lo) {
                Ok(_) => false,
                Err(pos) => {
                    if items.len() < ARRAY_MAX_CARDINALITY {
                        items.insert(pos, lo);
                    } else {
                        let mut words = array_to_bitset(items);
                        bitset_set(&mut words, lo);
                        let len = (items.len() + 1) as u32;
                        *self = Self::Bitset { words, len };
                    }
                    true
                }
            },
            Self::Bitset { words, len } => {
                if bitset_set(words, lo) {
                    *len += 1;
                    true
                } else {
                    false
                }
            }
        }
    }

    /// 与另一块执行原地求交，返回交集是否非空。
    fn intersect_inplace(&mut self, other: &Self) -> bool {
        match (self, other) {
            (Self::Array(left), Self::Array(right)) => {
                intersect_u16_arrays_inplace(left, right);
                !left.is_empty()
            }
            (Self::Array(left), Self::Bitset { words, .. }) => {
                left.retain(|&lo| bitset_test(words, lo));
                !left.is_empty()
            }
            (slot @ Self::Bitset { .. }, Self::Array(right)) => {
                let mut out = Vec::with_capacity(right.len().min(slot.len()));
                if let Self::Bitset { words, .. } = slot {
                    for &lo in right {
                        if bitset_test(words, lo) {
                            out.push(lo);
                        }
                    }
                }
                if out.is_empty() {
                    false
                } else {
                    *slot = Self::Array(out);
                    true
                }
            }
            (
                slot @ Self::Bitset { .. },
                Self::Bitset {
                    words: right_words, ..
                },
            ) => {
                let mut count = 0u32;
                if let Self::Bitset { words, len } = slot {
                    for (dst, &src) in words.iter_mut().zip(right_words.iter()) {
                        *dst &= src;
                        count += dst.count_ones();
                    }
                    *len = count;
                }
                if count == 0 {
                    return false;
                }
                if count as usize <= ARRAY_MAX_CARDINALITY {
                    if let Self::Bitset { words, .. } = slot {
                        let items = bitset_to_array(words, count as usize);
                        *slot = Self::Array(items);
                    }
                }
                true
            }
        }
    }

    /// 与另一块执行原地求并。
    fn union_inplace(&mut self, other: &Self) {
        match (self, other) {
            (slot @ Self::Array(_), Self::Array(right)) => {
                let Self::Array(left) = slot else {
                    unreachable!()
                };
                if let (Some(&l_last), Some(&r_first)) = (left.last(), right.first()) {
                    if l_last < r_first && left.len() + right.len() <= ARRAY_MAX_CARDINALITY {
                        left.extend_from_slice(right);
                        return;
                    }
                }
                let mut merged =
                    Vec::with_capacity((left.len() + right.len()).min(ARRAY_MAX_CARDINALITY));
                let mut i = 0usize;
                let mut j = 0usize;
                while i < left.len() && j < right.len() {
                    let next = match left[i].cmp(&right[j]) {
                        std::cmp::Ordering::Less => {
                            let v = left[i];
                            i += 1;
                            v
                        }
                        std::cmp::Ordering::Greater => {
                            let v = right[j];
                            j += 1;
                            v
                        }
                        std::cmp::Ordering::Equal => {
                            let v = left[i];
                            i += 1;
                            j += 1;
                            v
                        }
                    };
                    if merged.len() < ARRAY_MAX_CARDINALITY {
                        merged.push(next);
                    } else {
                        let mut words = array_to_bitset(&merged);
                        let mut len = merged.len() as u32;
                        if bitset_set(&mut words, next) {
                            len += 1;
                        }
                        for &v in &left[i..] {
                            if bitset_set(&mut words, v) {
                                len += 1;
                            }
                        }
                        for &v in &right[j..] {
                            if bitset_set(&mut words, v) {
                                len += 1;
                            }
                        }
                        *slot = Self::Bitset { words, len };
                        return;
                    }
                }
                let tail = if i < left.len() {
                    &left[i..]
                } else {
                    &right[j..]
                };
                if merged.len() + tail.len() <= ARRAY_MAX_CARDINALITY {
                    merged.extend_from_slice(tail);
                    *left = merged;
                } else {
                    let mut words = array_to_bitset(&merged);
                    let mut len = merged.len() as u32;
                    for &v in tail {
                        if bitset_set(&mut words, v) {
                            len += 1;
                        }
                    }
                    *slot = Self::Bitset { words, len };
                }
            }
            (Self::Bitset { words, len }, Self::Array(right)) => {
                for &lo in right {
                    if bitset_set(words, lo) {
                        *len += 1;
                    }
                }
            }
            (
                slot @ Self::Array(_),
                Self::Bitset {
                    words: right_words,
                    len: right_len,
                },
            ) => {
                let mut words = right_words.clone();
                let mut len = *right_len;
                if let Self::Array(left) = slot {
                    for &lo in left.iter() {
                        if bitset_set(&mut words, lo) {
                            len += 1;
                        }
                    }
                }
                *slot = Self::Bitset { words, len };
            }
            (
                Self::Bitset { words, len },
                Self::Bitset {
                    words: right_words, ..
                },
            ) => {
                let mut count = 0u32;
                for (dst, &src) in words.iter_mut().zip(right_words.iter()) {
                    *dst |= src;
                    count += dst.count_ones();
                }
                *len = count;
            }
        }
    }
}

#[inline]
fn bitset_test(words: &[u64; BITSET_WORDS], lo: u16) -> bool {
    let idx = (lo >> 6) as usize;
    let bit = 1u64 << (lo & 63);
    (words[idx] & bit) != 0
}

#[inline]
fn bitset_set(words: &mut [u64; BITSET_WORDS], lo: u16) -> bool {
    let idx = (lo >> 6) as usize;
    let bit = 1u64 << (lo & 63);
    let was_unset = (words[idx] & bit) == 0;
    words[idx] |= bit;
    was_unset
}

fn array_to_bitset(items: &[u16]) -> Box<[u64; BITSET_WORDS]> {
    let mut words = Box::new([0u64; BITSET_WORDS]);
    for &lo in items {
        words[(lo >> 6) as usize] |= 1u64 << (lo & 63);
    }
    words
}

fn bitset_to_array(words: &[u64; BITSET_WORDS], capacity: usize) -> Vec<u16> {
    let mut out = Vec::with_capacity(capacity);
    for (word_idx, &word_val) in words.iter().enumerate() {
        let mut w = word_val;
        let base = (word_idx as u16) << 6;
        while w != 0 {
            let tz = w.trailing_zeros() as u16;
            out.push(base | tz);
            w &= w - 1;
        }
    }
    out
}

fn intersect_u16_arrays_inplace(left: &mut Vec<u16>, right: &[u16]) {
    if left.is_empty() || right.is_empty() {
        left.clear();
        return;
    }
    if right.len() > left.len().saturating_mul(8) {
        let mut pos = 0usize;
        let mut write = 0usize;
        for read in 0..left.len() {
            let needle = left[read];
            if pos >= right.len() {
                break;
            }
            if right[pos] < needle {
                pos += gallop_lower_bound_u16(&right[pos..], needle);
                if pos >= right.len() {
                    break;
                }
            }
            if right[pos] == needle {
                left[write] = needle;
                write += 1;
                pos += 1;
            }
        }
        left.truncate(write);
        return;
    }
    let mut i = 0usize;
    let mut j = 0usize;
    let mut write = 0usize;
    while i < left.len() && j < right.len() {
        match left[i].cmp(&right[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                left[write] = left[i];
                write += 1;
                i += 1;
                j += 1;
            }
        }
    }
    left.truncate(write);
}

#[inline]
fn gallop_lower_bound_u16(slice: &[u16], target: u16) -> usize {
    if slice.is_empty() || slice[0] >= target {
        return 0;
    }
    let mut step = 1usize;
    let mut prev = 0usize;
    let mut pos = 1usize;
    while pos < slice.len() && slice[pos] < target {
        prev = pos;
        step <<= 1;
        pos = pos.saturating_add(step);
    }
    let end = pos.min(slice.len());
    prev + slice[prev..end].partition_point(|&v| v < target)
}

/// Roaring 风格的 64-bit 分块压缩位图。
///
/// 按高 16 位划分 `65536` 连续记录 ID 块，块列表按高 16 位严格递增存储。
/// 稀疏块使用 `Array(Vec<u16>)`，密集块自动切换为 `Bitset(Box<[u64; 1024]>)`。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChunkedBitmap {
    chunks: Vec<(u16, Chunk)>,
    len: usize,
}

impl ChunkedBitmap {
    /// 创建空的分块位图。
    pub fn new() -> Self {
        Self::default()
    }

    /// 返回当前位图包含的记录 ID 总数（`O(1)`）。
    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    /// 位图是否为空（`O(1)`）。
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// 判断某个记录 ID 是否存在于位图中。
    pub fn contains(&self, id: u32) -> bool {
        let hi = (id >> 16) as u16;
        let lo = id as u16;
        self.chunks
            .binary_search_by_key(&hi, |(chunk_hi, _)| *chunk_hi)
            .ok()
            .is_some_and(|idx| self.chunks[idx].1.contains(lo))
    }

    /// 针对有序递增流优化的尾部追加接口。
    /// 若输入偶然乱序，自动回退为通用 `insert`，确保内部不变量不被破坏。
    #[inline]
    pub fn push_sorted(&mut self, id: u32) {
        let hi = (id >> 16) as u16;
        let lo = id as u16;
        if let Some((last_hi, last_chunk)) = self.chunks.last_mut() {
            match hi.cmp(last_hi) {
                std::cmp::Ordering::Equal => {
                    if last_chunk.push_sorted(lo) {
                        self.len += 1;
                    }
                    return;
                }
                std::cmp::Ordering::Greater => {
                    self.chunks.push((hi, Chunk::Array(vec![lo])));
                    self.len += 1;
                    return;
                }
                std::cmp::Ordering::Less => {
                    self.insert(id);
                    return;
                }
            }
        }
        self.chunks.push((hi, Chunk::Array(vec![lo])));
        self.len += 1;
    }

    /// 向位图插入任意记录 ID，返回是否为新插入的元素。
    pub fn insert(&mut self, id: u32) -> bool {
        let hi = (id >> 16) as u16;
        let lo = id as u16;
        match self
            .chunks
            .binary_search_by_key(&hi, |(chunk_hi, _)| *chunk_hi)
        {
            Ok(idx) => {
                if self.chunks[idx].1.insert(lo) {
                    self.len += 1;
                    true
                } else {
                    false
                }
            }
            Err(pos) => {
                self.chunks.insert(pos, (hi, Chunk::Array(vec![lo])));
                self.len += 1;
                true
            }
        }
    }

    /// 从有序 `u32` 切片直接构建分块压缩位图。
    pub fn from_sorted_slice(ids: &[u32]) -> Self {
        let mut bitmap = Self::new();
        for &id in ids {
            bitmap.push_sorted(id);
        }
        bitmap
    }

    /// 从倒排流迭代器直接构建分块压缩位图（避免先收集大 `Vec<u32>` 再拷贝）。
    pub fn from_postings_stream<I>(iter: I) -> Self
    where
        I: IntoIterator<Item = u32>,
    {
        let mut bitmap = Self::new();
        for id in iter {
            bitmap.push_sorted(id);
        }
        bitmap
    }

    /// 原地与另一位图求交（`self &= other`），自动剔除空块并将稀疏块降级回 `Array`。
    pub fn intersect_inplace(&mut self, other: &Self) {
        if self.is_empty() || other.is_empty() {
            self.chunks.clear();
            self.len = 0;
            return;
        }
        let old_chunks = std::mem::take(&mut self.chunks);
        let mut out = Vec::with_capacity(old_chunks.len().min(other.chunks.len()));
        let mut right_idx = 0usize;
        let mut new_len = 0usize;
        for (left_hi, mut left_chunk) in old_chunks {
            while right_idx < other.chunks.len() && other.chunks[right_idx].0 < left_hi {
                right_idx += 1;
            }
            if right_idx >= other.chunks.len() {
                break;
            }
            if other.chunks[right_idx].0 == left_hi {
                if left_chunk.intersect_inplace(&other.chunks[right_idx].1) {
                    new_len += left_chunk.len();
                    out.push((left_hi, left_chunk));
                }
                right_idx += 1;
            }
        }
        self.chunks = out;
        self.len = new_len;
    }

    /// 原地与另一位图求并（`self |= other`），自动执行 64-bit 按位或与密集块升级。
    pub fn union_inplace(&mut self, other: &Self) {
        if other.is_empty() {
            return;
        }
        if self.is_empty() {
            *self = other.clone();
            return;
        }
        let old_chunks = std::mem::take(&mut self.chunks);
        let mut out = Vec::with_capacity(old_chunks.len().max(other.chunks.len()));
        let mut left_iter = old_chunks.into_iter().peekable();
        let mut right_idx = 0usize;
        let mut new_len = 0usize;
        while let Some(&(left_hi, _)) = left_iter.peek() {
            if right_idx >= other.chunks.len() {
                break;
            }
            let right_hi = other.chunks[right_idx].0;
            match left_hi.cmp(&right_hi) {
                std::cmp::Ordering::Less => {
                    let (hi, chunk) = left_iter.next().unwrap();
                    new_len += chunk.len();
                    out.push((hi, chunk));
                }
                std::cmp::Ordering::Greater => {
                    let (hi, chunk) = other.chunks[right_idx].clone();
                    new_len += chunk.len();
                    out.push((hi, chunk));
                    right_idx += 1;
                }
                std::cmp::Ordering::Equal => {
                    let (hi, mut chunk) = left_iter.next().unwrap();
                    chunk.union_inplace(&other.chunks[right_idx].1);
                    new_len += chunk.len();
                    out.push((hi, chunk));
                    right_idx += 1;
                }
            }
        }
        for (hi, chunk) in left_iter {
            new_len += chunk.len();
            out.push((hi, chunk));
        }
        while right_idx < other.chunks.len() {
            let (hi, chunk) = other.chunks[right_idx].clone();
            new_len += chunk.len();
            out.push((hi, chunk));
            right_idx += 1;
        }
        self.chunks = out;
        self.len = new_len;
    }

    /// 按严格升序遍历位图中的所有记录 ID。
    pub fn iter(&self) -> ChunkedBitmapIter<'_> {
        ChunkedBitmapIter::new(&self.chunks)
    }

    /// 将当前位图物化为有序 `Vec<u32>`。
    pub fn to_vec(&self) -> Vec<u32> {
        let mut out = Vec::with_capacity(self.len);
        out.extend(self.iter());
        out
    }

    /// 返回当前已分配的 65536-ID 块数量（用于诊断和单测）。
    pub fn chunk_count(&self) -> usize {
        self.chunks.len()
    }
}

enum ChunkIterState<'a> {
    Empty,
    Array {
        hi: u32,
        slice: &'a [u16],
        pos: usize,
    },
    Bitset {
        hi: u32,
        words: &'a [u64; BITSET_WORDS],
        word_idx: usize,
        current_word: u64,
    },
}

/// `ChunkedBitmap` 的零分配升序迭代器。
pub struct ChunkedBitmapIter<'a> {
    chunks: &'a [(u16, Chunk)],
    chunk_idx: usize,
    state: ChunkIterState<'a>,
}

impl<'a> ChunkedBitmapIter<'a> {
    fn new(chunks: &'a [(u16, Chunk)]) -> Self {
        let mut iter = Self {
            chunks,
            chunk_idx: 0,
            state: ChunkIterState::Empty,
        };
        iter.advance_chunk();
        iter
    }

    fn advance_chunk(&mut self) {
        if self.chunk_idx >= self.chunks.len() {
            self.state = ChunkIterState::Empty;
            return;
        }
        let (hi, chunk) = &self.chunks[self.chunk_idx];
        self.chunk_idx += 1;
        let hi_shifted = u32::from(*hi) << 16;
        self.state = match chunk {
            Chunk::Array(items) => ChunkIterState::Array {
                hi: hi_shifted,
                slice: items.as_slice(),
                pos: 0,
            },
            Chunk::Bitset { words, .. } => ChunkIterState::Bitset {
                hi: hi_shifted,
                words,
                word_idx: 0,
                current_word: words[0],
            },
        };
    }
}

impl Iterator for ChunkedBitmapIter<'_> {
    type Item = u32;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match &mut self.state {
                ChunkIterState::Empty => return None,
                ChunkIterState::Array { hi, slice, pos } => {
                    if *pos < slice.len() {
                        let lo = slice[*pos];
                        *pos += 1;
                        return Some(*hi | u32::from(lo));
                    }
                }
                ChunkIterState::Bitset {
                    hi,
                    words,
                    word_idx,
                    current_word,
                } => {
                    while *current_word == 0 {
                        *word_idx += 1;
                        if *word_idx >= BITSET_WORDS {
                            break;
                        }
                        *current_word = words[*word_idx];
                    }
                    if *word_idx < BITSET_WORDS {
                        let tz = current_word.trailing_zeros();
                        *current_word &= *current_word - 1;
                        let lo = ((*word_idx as u32) << 6) | tz;
                        return Some(*hi | lo);
                    }
                }
            }
            self.advance_chunk();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_intersect(a: &[u32], b: &[u32]) -> Vec<u32> {
        let mut out = Vec::new();
        let (mut i, mut j) = (0, 0);
        while i < a.len() && j < b.len() {
            match a[i].cmp(&b[j]) {
                std::cmp::Ordering::Less => i += 1,
                std::cmp::Ordering::Greater => j += 1,
                std::cmp::Ordering::Equal => {
                    out.push(a[i]);
                    i += 1;
                    j += 1;
                }
            }
        }
        out
    }

    fn reference_union(a: &[u32], b: &[u32]) -> Vec<u32> {
        let mut out = Vec::with_capacity(a.len() + b.len());
        let (mut i, mut j) = (0, 0);
        while i < a.len() && j < b.len() {
            match a[i].cmp(&b[j]) {
                std::cmp::Ordering::Less => {
                    out.push(a[i]);
                    i += 1;
                }
                std::cmp::Ordering::Greater => {
                    out.push(b[j]);
                    j += 1;
                }
                std::cmp::Ordering::Equal => {
                    out.push(a[i]);
                    i += 1;
                    j += 1;
                }
            }
        }
        out.extend_from_slice(&a[i..]);
        out.extend_from_slice(&b[j..]);
        out
    }

    #[test]
    fn array_and_bitset_promotions_and_downgrades_are_exact() {
        // 4096 项保持 Array，4097 项升级为 Bitset
        let sparse: Vec<u32> = (0..4096).map(|i| i * 2).collect();
        let dense: Vec<u32> = (0..5000).map(|i| i * 2).collect();
        let mut bm_sparse = ChunkedBitmap::from_sorted_slice(&sparse);
        let bm_dense = ChunkedBitmap::from_sorted_slice(&dense);
        assert_eq!(bm_sparse.len(), 4096);
        assert!(matches!(bm_sparse.chunks[0].1, Chunk::Array(_)));
        assert_eq!(bm_dense.len(), 5000);
        assert!(matches!(bm_dense.chunks[0].1, Chunk::Bitset { .. }));

        // Bitset & Bitset 结果 <= 4096 时降级为 Array
        let dense_b: Vec<u32> = (3000..8000).map(|i| i * 2).collect();
        let mut bm_a = bm_dense.clone();
        let bm_b = ChunkedBitmap::from_sorted_slice(&dense_b);
        bm_a.intersect_inplace(&bm_b);
        assert_eq!(bm_a.len(), 2000);
        assert!(matches!(bm_a.chunks[0].1, Chunk::Array(_)));
        assert_eq!(bm_a.to_vec(), reference_intersect(&dense, &dense_b));

        // Array | Array 超过 4096 项时升级为 Bitset
        let sparse_b: Vec<u32> = (0..4096).map(|i| i * 2 + 1).collect();
        let bm_sparse_b = ChunkedBitmap::from_sorted_slice(&sparse_b);
        bm_sparse.union_inplace(&bm_sparse_b);
        assert_eq!(bm_sparse.len(), 8192);
        assert!(matches!(bm_sparse.chunks[0].1, Chunk::Bitset { .. }));
        assert_eq!(bm_sparse.to_vec(), reference_union(&sparse, &sparse_b));
    }

    #[test]
    fn cross_chunk_and_extremes_match_reference_set_operations() {
        let a: Vec<u32> = (0..12_000)
            .step_by(2)
            .chain((65_536..140_000).step_by(3))
            .chain([u32::MAX - 10, u32::MAX])
            .collect();
        let b: Vec<u32> = (0..12_000)
            .step_by(3)
            .chain((65_536..140_000).step_by(5))
            .chain([u32::MAX - 5, u32::MAX])
            .collect();

        let bm_a = ChunkedBitmap::from_postings_stream(a.iter().copied());
        let bm_b = ChunkedBitmap::from_sorted_slice(&b);
        assert_eq!(bm_a.len(), a.len());
        assert_eq!(bm_b.len(), b.len());
        assert!(bm_a.contains(u32::MAX));
        assert!(!bm_a.contains(u32::MAX - 5));

        let mut inter = bm_a.clone();
        inter.intersect_inplace(&bm_b);
        let expected_inter = reference_intersect(&a, &b);
        assert_eq!(inter.len(), expected_inter.len());
        assert_eq!(inter.to_vec(), expected_inter);

        let mut uni = bm_a.clone();
        uni.union_inplace(&bm_b);
        let expected_uni = reference_union(&a, &b);
        assert_eq!(uni.len(), expected_uni.len());
        assert_eq!(uni.to_vec(), expected_uni);

        // 对称性校验（覆盖 Bitset & Array、Array & Bitset、Array | Bitset、Bitset | Array）
        let tiny: Vec<u32> = vec![0, 6, 65_536, 65_539, 131_072, u32::MAX];
        let bm_tiny = ChunkedBitmap::from_sorted_slice(&tiny);
        let mut dense_and_tiny = bm_a.clone();
        dense_and_tiny.intersect_inplace(&bm_tiny);
        assert_eq!(dense_and_tiny.to_vec(), reference_intersect(&a, &tiny));

        let mut tiny_and_dense = bm_tiny.clone();
        tiny_and_dense.intersect_inplace(&bm_a);
        assert_eq!(tiny_and_dense.to_vec(), reference_intersect(&tiny, &a));

        let mut tiny_or_dense = bm_tiny.clone();
        tiny_or_dense.union_inplace(&bm_a);
        assert_eq!(tiny_or_dense.to_vec(), reference_union(&tiny, &a));

        let mut dense_or_tiny = bm_a.clone();
        dense_or_tiny.union_inplace(&bm_tiny);
        assert_eq!(dense_or_tiny.to_vec(), reference_union(&a, &tiny));
    }
}
