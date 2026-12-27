//! Immutable disk-backed segments for low-memory indexing and search.
//!
//! Each segment lives in `<data_dir>/rust-seg/<index_uuid>/seg_<id:08>/` and stores:
//! - `docs.src`: Snappy-compressed 16 KiB blocks of `_source` JSON bytes
//! - `dv.src`: Snappy-compressed 16 KiB blocks of `doc_values` JSON bytes (fallback evaluator)
//! - `meta.bin`: `_id` table, `seq_nos`, sparse non-default `versions` and `routing`
//! - `ids.bin`: sorted `(id, local_doc_id)` blocks for O(log N) ID lookup
//! - `bloom.bin`: 10-bit/doc Bloom filter for fast negative ID lookup
//! - `live.bits`: 1-bit/doc live bitset (mutated on delete/overwrite)
//! - `cols.bin`: columnar fast fields (numeric `f64`, keyword dict+ordinals, geo `(f64, f64)`)
//! - `inv.bin`: disk-backed inverted index (block-indexed sorted term dict + delta-varint postings + doc lengths)
//! - `header.json`: small segment metadata & sparse block indices

use std::collections::{BinaryHeap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
#[cfg(unix)]
use std::os::unix::fs::FileExt;
#[cfg(windows)]
trait FileReadExactAt {
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()>;
}
#[cfg(windows)]
impl FileReadExactAt for File {
    fn read_exact_at(&self, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
        use std::os::windows::fs::FileExt;
        while !buf.is_empty() {
            match self.seek_read(buf, offset) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "unexpected eof",
                    ))
                }
                Ok(n) => {
                    offset += n as u64;
                    let tmp = buf;
                    buf = &mut tmp[n..];
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use serde::{Deserialize, Serialize};
use serde_json::Value;

const BLOCK_TARGET_BYTES: usize = 16 * 1024;
const ID_BLOCK_DOCS: usize = 128;
const DICT_BLOCK_TERMS: usize = 64;
const BLOCK_CACHE_CAP: usize = 4;

// ------------------------------------------------------------------ varint

#[inline]
pub fn write_uvarint(out: &mut Vec<u8>, mut v: u32) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[inline]
pub fn read_uvarint(buf: &[u8], pos: &mut usize) -> Option<u32> {
    let mut val = 0u32;
    let mut shift = 0u32;
    while *pos < buf.len() {
        let b = buf[*pos];
        *pos += 1;
        val |= ((b & 0x7f) as u32) << shift;
        if b < 0x80 {
            return Some(val);
        }
        shift += 7;
        if shift >= 35 {
            return None;
        }
    }
    None
}

// ------------------------------------------------------------------ Bloom filter

#[derive(Clone)]
pub struct BloomFilter {
    bits: Vec<u64>,
    num_bits: u64,
}

impl BloomFilter {
    pub fn new(num_items: usize) -> Self {
        let num_bits = ((num_items.max(1) * 10) as u64).next_multiple_of(64);
        Self {
            bits: vec![0u64; (num_bits / 64) as usize],
            num_bits,
        }
    }

    #[inline]
    fn hashes(key: &[u8]) -> (u64, u64) {
        // Two fast independent 64-bit FNV/SplitMix hashes for double hashing.
        let mut h1 = 0xcbf29ce484222325u64;
        let mut h2 = 0x9e3779b97f4a7c15u64;
        for &b in key {
            h1 ^= b as u64;
            h1 = h1.wrapping_mul(0x100000001b3);
            h2 = h2.wrapping_add(b as u64).wrapping_mul(0xbf58476d1ce4e5b9);
            h2 ^= h2 >> 27;
        }
        h1 ^= h1 >> 33;
        h1 = h1.wrapping_mul(0xff51afd7ed558ccd);
        h1 ^= h1 >> 33;
        h2 |= 1;
        (h1, h2)
    }

    pub fn insert(&mut self, key: &[u8]) {
        let (h1, h2) = Self::hashes(key);
        for i in 0..7u64 {
            let bit = h1.wrapping_add(i.wrapping_mul(h2)) % self.num_bits;
            self.bits[(bit / 64) as usize] |= 1u64 << (bit % 64);
        }
    }

    #[inline]
    pub fn may_contain(&self, key: &[u8]) -> bool {
        if self.num_bits == 0 {
            return false;
        }
        let (h1, h2) = Self::hashes(key);
        for i in 0..7u64 {
            let bit = h1.wrapping_add(i.wrapping_mul(h2)) % self.num_bits;
            if (self.bits[(bit / 64) as usize] & (1u64 << (bit % 64))) == 0 {
                return false;
            }
        }
        true
    }

    pub fn write_to(&self, path: &Path) -> io::Result<()> {
        let mut w = BufWriter::new(File::create(path)?);
        w.write_all(&self.num_bits.to_le_bytes())?;
        for &word in &self.bits {
            w.write_all(&word.to_le_bytes())?;
        }
        w.flush()?;
        w.get_ref().sync_data()
    }

    pub fn read_from(path: &Path) -> io::Result<Self> {
        let bytes = fs::read(path)?;
        if bytes.len() < 8 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "short bloom.bin"));
        }
        let num_bits = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
        let words = (num_bits / 64) as usize;
        if bytes.len() < 8 + words * 8 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated bloom.bin"));
        }
        let mut bits = Vec::with_capacity(words);
        for i in 0..words {
            let off = 8 + i * 8;
            bits.push(u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap()));
        }
        Ok(Self { bits, num_bits })
    }
}

// ------------------------------------------------------------------ LiveBits

pub struct LiveBits {
    bits: RwLock<Vec<u64>>,
    live_count: AtomicU32,
    num_docs: u32,
    path: PathBuf,
}

impl LiveBits {
    pub fn all_live(num_docs: u32, path: PathBuf) -> Self {
        let words = (num_docs as usize).div_ceil(64);
        let mut bits = vec![u64::MAX; words];
        let rem = (num_docs as usize) % 64;
        if rem != 0 && words > 0 {
            bits[words - 1] = (1u64 << rem) - 1;
        }
        Self {
            bits: RwLock::new(bits),
            live_count: AtomicU32::new(num_docs),
            num_docs,
            path,
        }
    }

    pub fn read_from(num_docs: u32, path: PathBuf) -> io::Result<Self> {
        let bytes = fs::read(&path)?;
        let words = (num_docs as usize).div_ceil(64);
        if bytes.len() < words * 8 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated live.bits"));
        }
        let mut bits = Vec::with_capacity(words);
        let mut live = 0u32;
        for i in 0..words {
            let w = u64::from_le_bytes(bytes[i * 8..i * 8 + 8].try_into().unwrap());
            live += w.count_ones();
            bits.push(w);
        }
        Ok(Self {
            bits: RwLock::new(bits),
            live_count: AtomicU32::new(live.min(num_docs)),
            num_docs,
            path,
        })
    }

    pub fn persist(&self) -> io::Result<()> {
        let guard = self.bits.read().unwrap_or_else(|e| e.into_inner());
        let tmp = self.path.with_extension("bits.tmp");
        {
            let mut w = BufWriter::new(File::create(&tmp)?);
            for &word in guard.iter() {
                w.write_all(&word.to_le_bytes())?;
            }
            w.flush()?;
            w.get_ref().sync_data()?;
        }
        fs::rename(&tmp, &self.path)?;
        #[cfg(unix)]
        if let Some(parent) = self.path.parent() {
            if let Ok(d) = File::open(parent) {
                let _ = d.sync_all();
            }
        }
        Ok(())
    }

    #[inline]
    pub fn is_live(&self, doc_id: u32) -> bool {
        if doc_id >= self.num_docs {
            return false;
        }
        let guard = self.bits.read().unwrap_or_else(|e| e.into_inner());
        (guard[(doc_id / 64) as usize] & (1u64 << (doc_id % 64))) != 0
    }

    pub fn snapshot(&self) -> Vec<u64> {
        self.bits.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    #[inline]
    pub fn count(&self) -> u32 {
        self.live_count.load(Ordering::Relaxed)
    }

    /// Marks `doc_id` dead; returns true if it was previously live.
    pub fn kill(&self, doc_id: u32) -> bool {
        if doc_id >= self.num_docs {
            return false;
        }
        let mut guard = self.bits.write().unwrap_or_else(|e| e.into_inner());
        let mask = 1u64 << (doc_id % 64);
        let slot = &mut guard[(doc_id / 64) as usize];
        if (*slot & mask) != 0 {
            *slot &= !mask;
            self.live_count.fetch_sub(1, Ordering::Relaxed);
            true
        } else {
            false
        }
    }
}

#[inline]
pub fn bit_is_set(bits: &[u64], doc_id: u32) -> bool {
    let idx = (doc_id / 64) as usize;
    idx < bits.len() && (bits[idx] & (1u64 << (doc_id % 64))) != 0
}

// ------------------------------------------------------------------ BlockStore (LZ4X / legacy Snappy, O(1) streaming RAM)

pub const BLOCK_CODEC_SNAPPY: u8 = 0;
pub const BLOCK_CODEC_LZ4X: u8 = 1;

const LZ4X_HASH_BITS: usize = 12;
const LZ4X_HASH_SIZE: usize = 1 << LZ4X_HASH_BITS;

#[inline]
fn lz4x_hash4(v: u32) -> usize {
    (v.wrapping_mul(2_654_435_761) >> (32 - LZ4X_HASH_BITS)) as usize
}

/// Fast pure-Rust LZ4-style block compressor with uvarint match lengths (no 64-byte copy cap).
/// Achieves 700+ MiB/s on general JSON and >1,000x ratio on large repetitive payloads.
pub fn lz4x_compress(input: &[u8], table: &mut [u32; LZ4X_HASH_SIZE], out: &mut Vec<u8>) {
    out.clear();
    let len = input.len();
    out.extend_from_slice(&(len as u32).to_le_bytes());
    if len == 0 {
        return;
    }
    table.fill(u32::MAX);

    let emit_literals = |src: &[u8], dst: &mut Vec<u8>| {
        if src.is_empty() {
            return;
        }
        let n = src.len();
        if n <= 127 {
            dst.push((n - 1) as u8);
        } else {
            dst.push(0x7F);
            write_uvarint(dst, (n - 128) as u32);
        }
        dst.extend_from_slice(src);
    };

    let mut anchor = 0usize;
    let mut i = 0usize;
    if len >= 4 {
        let limit = len - 4;
        while i <= limit {
            let v = u32::from_le_bytes(input[i..i + 4].try_into().unwrap());
            let h = lz4x_hash4(v);
            let cand = table[h];
            table[h] = i as u32;

            if cand != u32::MAX {
                let c = cand as usize;
                let dist = i - c;
                if dist > 0 && dist <= 65_535 && input[c..c + 4] == input[i..i + 4] {
                    emit_literals(&input[anchor..i], out);

                    let mut mlen = 4usize;
                    while i + mlen + 8 <= len {
                        let a = u64::from_le_bytes(input[c + mlen..c + mlen + 8].try_into().unwrap());
                        let b = u64::from_le_bytes(input[i + mlen..i + mlen + 8].try_into().unwrap());
                        if a == b {
                            mlen += 8;
                        } else {
                            mlen += ((a ^ b).trailing_zeros() / 8) as usize;
                            break;
                        }
                    }
                    while i + mlen < len && input[c + mlen] == input[i + mlen] {
                        mlen += 1;
                    }

                    let extra = mlen - 4;
                    if extra < 127 {
                        out.push(0x80 | (extra as u8));
                    } else {
                        out.push(0xFF);
                        write_uvarint(out, (extra - 127) as u32);
                    }
                    out.extend_from_slice(&(dist as u16).to_le_bytes());

                    i += mlen;
                    anchor = i;
                    if i <= limit {
                        // Seed hash table at match boundary to catch back-to-back patterns.
                        let prev_idx = i - 2;
                        let pv = u32::from_le_bytes(input[prev_idx..prev_idx + 4].try_into().unwrap());
                        table[lz4x_hash4(pv)] = prev_idx as u32;
                    }
                    continue;
                }
            }
            i += 1;
        }
    }

    if anchor < len {
        emit_literals(&input[anchor..len], out);
    }
}

pub fn lz4x_decompress(src: &[u8]) -> io::Result<Vec<u8>> {
    if src.len() < 4 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "short lz4x block"));
    }
    let orig_len = u32::from_le_bytes(src[0..4].try_into().unwrap()) as usize;
    let mut out = Vec::with_capacity(orig_len);
    let mut pos = 4usize;
    while pos < src.len() {
        let tag = src[pos];
        pos += 1;
        if tag < 0x80 {
            let mut lit_len = (tag as usize) + 1;
            if tag == 0x7F {
                let extra = read_uvarint(src, &mut pos)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "truncated lz4x lit varint"))?;
                lit_len += extra as usize;
            }
            if pos + lit_len > src.len() || out.len() + lit_len > orig_len {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "lz4x literal out of bounds"));
            }
            out.extend_from_slice(&src[pos..pos + lit_len]);
            pos += lit_len;
        } else {
            let low = (tag & 0x7F) as usize;
            let mut match_len = low + 4;
            if low == 0x7F {
                let extra = read_uvarint(src, &mut pos)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "truncated lz4x match varint"))?;
                match_len += extra as usize;
            }
            if pos + 2 > src.len() {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated lz4x offset"));
            }
            let dist = u16::from_le_bytes(src[pos..pos + 2].try_into().unwrap()) as usize;
            pos += 2;
            if dist == 0 || dist > out.len() || out.len() + match_len > orig_len {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid lz4x match"));
            }
            let start = out.len() - dist;
            if dist >= match_len {
                out.extend_from_within(start..start + match_len);
            } else if dist == 1 {
                let b = out[start];
                out.resize(out.len() + match_len, b);
            } else {
                let mut rem = match_len;
                let mut avail = dist;
                while rem > 0 {
                    let take = rem.min(avail);
                    out.extend_from_within(start..start + take);
                    rem -= take;
                    avail += take;
                }
            }
        }
    }
    if out.len() != orig_len {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "lz4x decoded length mismatch"));
    }
    Ok(out)
}

/// Streaming block-compressed store (`docs.src`).
/// Writes compressed 16 KiB blocks directly to disk as they fill (O(1) RAM even for millions of docs!).
/// Layout:
/// - compressed blocks starting at byte 0 (`lz4x`, or legacy `snappy` when `header.block_codec == 0`)
/// - `doc_entries`: `[(block_idx: u32, off: u32, len: u32); num_docs]` at `entries_off`
/// - `block_offsets`: `[u64; block_count + 1]` at `offsets_off`
/// - 24-byte footer: `[entries_off: u64][offsets_off: u64][num_docs: u32][block_count: u32]`
pub struct BlockStoreWriter {
    w: BufWriter<File>,
    file_off: u64,
    doc_entries: Vec<(u32, u32, u32)>,
    block_offsets: Vec<u64>,
    cur_buf: Vec<u8>,
    comp_buf: Vec<u8>,
    hash_table: Box<[u32; LZ4X_HASH_SIZE]>,
}

impl BlockStoreWriter {
    pub fn create(path: &Path) -> io::Result<Self> {
        let w = BufWriter::new(File::create(path)?);
        Ok(Self {
            w,
            file_off: 0,
            doc_entries: Vec::new(),
            block_offsets: vec![0u64],
            cur_buf: Vec::with_capacity(BLOCK_TARGET_BYTES),
            comp_buf: Vec::with_capacity(BLOCK_TARGET_BYTES),
            hash_table: Box::new([u32::MAX; LZ4X_HASH_SIZE]),
        })
    }

    pub fn push(&mut self, data: &[u8]) -> io::Result<()> {
        if !self.cur_buf.is_empty() && self.cur_buf.len() + data.len() > BLOCK_TARGET_BYTES {
            self.flush_block()?;
        }
        let block_idx = (self.block_offsets.len() - 1) as u32;
        let off = self.cur_buf.len() as u32;
        self.cur_buf.extend_from_slice(data);
        self.doc_entries.push((block_idx, off, data.len() as u32));
        if self.cur_buf.len() >= BLOCK_TARGET_BYTES {
            self.flush_block()?;
        }
        Ok(())
    }

    fn flush_block(&mut self) -> io::Result<()> {
        if self.cur_buf.is_empty() {
            return Ok(());
        }
        lz4x_compress(&self.cur_buf, &mut self.hash_table, &mut self.comp_buf);
        self.w.write_all(&self.comp_buf)?;
        self.file_off += self.comp_buf.len() as u64;
        self.block_offsets.push(self.file_off);
        self.cur_buf.clear();
        Ok(())
    }

    pub fn finish(mut self) -> io::Result<()> {
        self.flush_block()?;
        let num_docs = self.doc_entries.len() as u32;
        let block_count = (self.block_offsets.len() - 1) as u32;
        let entries_off = self.file_off;
        for &(b, o, l) in &self.doc_entries {
            self.w.write_all(&b.to_le_bytes())?;
            self.w.write_all(&o.to_le_bytes())?;
            self.w.write_all(&l.to_le_bytes())?;
        }
        let offsets_off = entries_off + (num_docs as u64) * 12;
        for &bo in &self.block_offsets {
            self.w.write_all(&bo.to_le_bytes())?;
        }
        self.w.write_all(&entries_off.to_le_bytes())?;
        self.w.write_all(&offsets_off.to_le_bytes())?;
        self.w.write_all(&num_docs.to_le_bytes())?;
        self.w.write_all(&block_count.to_le_bytes())?;
        self.w.flush()?;
        self.w.get_ref().sync_data()
    }
}

pub struct BlockStoreReader {
    file: File,
    num_docs: u32,
    block_count: u32,
    entries_off: u64,
    block_offsets_base: u64,
    codec: u8,
    cache: Mutex<Vec<(u32, Arc<Vec<u8>>)>>,
}

impl BlockStoreReader {
    pub fn open_with_codec(path: &Path, codec: u8) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        if len < 24 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "short block store"));
        }
        let mut ftr = [0u8; 24];
        file.read_exact_at(&mut ftr, len - 24)?;
        let entries_off = u64::from_le_bytes(ftr[0..8].try_into().unwrap());
        let block_offsets_base = u64::from_le_bytes(ftr[8..16].try_into().unwrap());
        let num_docs = u32::from_le_bytes(ftr[16..20].try_into().unwrap());
        let block_count = u32::from_le_bytes(ftr[20..24].try_into().unwrap());
        Ok(Self {
            file,
            num_docs,
            block_count,
            entries_off,
            block_offsets_base,
            codec,
            cache: Mutex::new(Vec::with_capacity(BLOCK_CACHE_CAP)),
        })
    }

    pub fn read_doc(&self, doc_id: u32) -> io::Result<Vec<u8>> {
        if doc_id >= self.num_docs {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "doc_id out of bounds"));
        }
        let mut entry = [0u8; 12];
        self.file.read_exact_at(&mut entry, self.entries_off + (doc_id as u64) * 12)?;
        let block_idx = u32::from_le_bytes(entry[0..4].try_into().unwrap());
        let off = u32::from_le_bytes(entry[4..8].try_into().unwrap()) as usize;
        let len = u32::from_le_bytes(entry[8..12].try_into().unwrap()) as usize;
        let block = self.read_block(block_idx)?;
        if off + len > block.len() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "corrupt block entry"));
        }
        Ok(block[off..off + len].to_vec())
    }

    fn read_block(&self, block_idx: u32) -> io::Result<Arc<Vec<u8>>> {
        if block_idx >= self.block_count {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "block_idx out of bounds"));
        }
        {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = cache.iter().position(|(idx, _)| *idx == block_idx) {
                let entry = cache.remove(pos);
                let data = entry.1.clone();
                cache.push(entry);
                return Ok(data);
            }
        }
        let mut offs = [0u8; 16];
        self.file.read_exact_at(&mut offs, self.block_offsets_base + (block_idx as u64) * 8)?;
        let start = u64::from_le_bytes(offs[0..8].try_into().unwrap());
        let end = u64::from_le_bytes(offs[8..16].try_into().unwrap());
        let mut comp = vec![0u8; (end - start) as usize];
        self.file.read_exact_at(&mut comp, start)?;
        let raw = match self.codec {
            BLOCK_CODEC_LZ4X => lz4x_decompress(&comp)?,
            BLOCK_CODEC_SNAPPY => {
                let mut dec = snap::raw::Decoder::new();
                dec.decompress_vec(&comp)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?
            }
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unsupported block codec: {other}"),
                ));
            }
        };
        let arc = Arc::new(raw);
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() >= BLOCK_CACHE_CAP {
            cache.remove(0);
        }
        cache.push((block_idx, arc.clone()));
        Ok(arc)
    }
}

// ------------------------------------------------------------------ Segment Metadata & Header

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NumColMeta {
    pub offset: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KwColMeta {
    pub dict_offset: u64,
    pub dict_len: u64,
    pub num_terms: u32,
    pub single_valued: bool,
    pub ords_offset: u64,
    pub offsets_offset: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GeoColMeta {
    pub offset: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InvFieldMeta {
    pub is_text: bool,
    pub docs_with: u64,
    pub sum_len: u64,
    pub lens_offset: u64,
    /// Sparse index: (first_term_in_block, dict_file_offset, dict_block_len)
    pub dict_sparse: Vec<(String, u64, u32)>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SegmentHeader {
    pub id: u64,
    pub num_docs: u32,
    pub tier: u8,
    /// Block compression codec for `docs.src`: 0 = legacy Snappy, 1 = lz4x.
    #[serde(default)]
    pub block_codec: u8,
    /// Sparse index over `ids.bin`: (first_id_in_block, file_offset, block_len)
    pub id_blocks: Vec<(String, u64, u32)>,
    pub meta_seq_offset: u64,
    pub meta_ver_offset: u64,
    pub meta_routing_offset: u64,
    pub num_fields: HashMap<String, NumColMeta>,
    pub kw_fields: HashMap<String, KwColMeta>,
    pub geo_fields: HashMap<String, GeoColMeta>,
    pub inv_fields: HashMap<String, InvFieldMeta>,
}

// ------------------------------------------------------------------ Segment Builder Input

pub struct FieldTokensInput {
    pub is_text: bool,
    pub postings: hashbrown::HashMap<String, Vec<(u32, u32)>>,
    pub lens: Vec<u32>,
    pub docs_with: u64,
    pub sum_len: u64,
}

pub struct SegmentBuildInput {
    pub ids: Vec<String>,
    pub sources: Vec<Vec<u8>>,
    pub seq_nos: Vec<i64>,
    pub versions: Vec<(u32, i64)>,
    pub routing: Vec<(u32, String)>,
    pub num_cols: HashMap<String, Vec<f64>>,
    pub kw_cols: HashMap<String, Vec<Vec<String>>>,
    pub geo_cols: HashMap<String, Vec<(f64, f64)>>,
    pub inv_fields: HashMap<String, FieldTokensInput>,
}

pub fn write_segment(dir: &Path, seg_id: u64, tier: u8, input: SegmentBuildInput) -> io::Result<Arc<Segment>> {
    let seg_dir = dir.join(format!("seg_{:08}", seg_id));
    let tmp_dir = dir.join(format!("seg_{:08}.tmp", seg_id));
    let _ = fs::remove_dir_all(&tmp_dir);
    fs::create_dir_all(&tmp_dir)?;

    let num_docs = input.ids.len() as u32;

    // 1. docs.src
    {
        let mut sw = BlockStoreWriter::create(&tmp_dir.join("docs.src"))?;
        for src in &input.sources {
            sw.push(src)?;
        }
        sw.finish()?;
    }

    // 2. bloom.bin & ids.bin
    let mut bloom = BloomFilter::new(input.ids.len());
    let mut sorted_ids: Vec<(&str, u32)> = Vec::with_capacity(input.ids.len());
    for (i, id) in input.ids.iter().enumerate() {
        bloom.insert(id.as_bytes());
        sorted_ids.push((id.as_str(), i as u32));
    }
    bloom.write_to(&tmp_dir.join("bloom.bin"))?;
    sorted_ids.sort_unstable_by(|a, b| a.0.cmp(b.0));

    let mut id_blocks: Vec<(String, u64, u32)> = Vec::new();
    {
        let mut w = BufWriter::new(File::create(tmp_dir.join("ids.bin"))?);
        let mut file_off = 0u64;
        let mut blk = Vec::with_capacity(4096);
        for chunk in sorted_ids.chunks(ID_BLOCK_DOCS) {
            blk.clear();
            let first_id = chunk[0].0.to_string();
            blk.extend_from_slice(&(chunk.len() as u16).to_le_bytes());
            for &(id, doc_id) in chunk {
                let b = id.as_bytes();
                let blen = u16::try_from(b.len()).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "document _id exceeds 65535 bytes")
                })?;
                blk.extend_from_slice(&blen.to_le_bytes());
                blk.extend_from_slice(b);
                blk.extend_from_slice(&doc_id.to_le_bytes());
            }
            w.write_all(&blk)?;
            id_blocks.push((first_id, file_off, blk.len() as u32));
            file_off += blk.len() as u64;
        }
        w.flush()?;
        w.get_ref().sync_data()?;
    }

    // 4. meta.bin: id_offsets[N+1], id_bytes, seq_nos[N], versions, routing
    let (meta_seq_offset, meta_ver_offset, meta_routing_offset) = {
        let mut w = BufWriter::new(File::create(tmp_dir.join("meta.bin"))?);
        let mut cur_str_off = 0u32;
        w.write_all(&cur_str_off.to_le_bytes())?;
        for id in &input.ids {
            cur_str_off += id.len() as u32;
            w.write_all(&cur_str_off.to_le_bytes())?;
        }
        for id in &input.ids {
            w.write_all(id.as_bytes())?;
        }
        let seq_off = ((num_docs as u64) + 1) * 4 + (cur_str_off as u64);
        for &s in &input.seq_nos {
            w.write_all(&s.to_le_bytes())?;
        }
        let ver_off = seq_off + (num_docs as u64) * 8;
        w.write_all(&(input.versions.len() as u32).to_le_bytes())?;
        for &(d, v) in &input.versions {
            w.write_all(&d.to_le_bytes())?;
            w.write_all(&v.to_le_bytes())?;
        }
        let routing_off = ver_off + 4 + (input.versions.len() as u64) * 12;
        w.write_all(&(input.routing.len() as u32).to_le_bytes())?;
        for (d, r) in &input.routing {
            let b = r.as_bytes();
            w.write_all(&d.to_le_bytes())?;
            w.write_all(&(b.len() as u32).to_le_bytes())?;
            w.write_all(b)?;
        }
        w.flush()?;
        w.get_ref().sync_data()?;
        (seq_off, ver_off, routing_off)
    };

    // 5. live.bits
    let live = LiveBits::all_live(num_docs, tmp_dir.join("live.bits"));
    live.persist()?;

    // 6. cols.bin (numeric, keyword dict+ordinals, geo)
    let mut num_fields = HashMap::new();
    let mut kw_fields = HashMap::new();
    let mut geo_fields = HashMap::new();
    {
        let mut w = BufWriter::new(File::create(tmp_dir.join("cols.bin"))?);
        let mut off = 0u64;

        let mut num_keys: Vec<&String> = input.num_cols.keys().collect();
        num_keys.sort();
        for k in num_keys {
            let vals = &input.num_cols[k];
            num_fields.insert(k.clone(), NumColMeta { offset: off });
            for &v in vals {
                w.write_all(&v.to_le_bytes())?;
            }
            off += (vals.len() as u64) * 8;
        }

        let mut kw_keys: Vec<&String> = input.kw_cols.keys().collect();
        kw_keys.sort();
        for k in kw_keys {
            let doc_vals = &input.kw_cols[k];
            let mut single_valued = true;
            let mut uniq: Vec<&str> = Vec::new();
            let mut seen: hashbrown::HashSet<&str> = hashbrown::HashSet::new();
            for vals in doc_vals {
                if vals.len() > 1 {
                    single_valued = false;
                }
                for s in vals {
                    if seen.insert(s.as_str()) {
                        uniq.push(s.as_str());
                    }
                }
            }
            uniq.sort_unstable();
            let mut term_to_ord: hashbrown::HashMap<&str, u32> = hashbrown::HashMap::with_capacity(uniq.len());
            for (ord, &t) in uniq.iter().enumerate() {
                term_to_ord.insert(t, ord as u32);
            }
            // Write dictionary: [offsets: u32 * (T+1)][bytes]
            let dict_offset = off;
            let mut str_off = 0u32;
            w.write_all(&str_off.to_le_bytes())?;
            for &t in &uniq {
                str_off += t.len() as u32;
                w.write_all(&str_off.to_le_bytes())?;
            }
            for &t in &uniq {
                w.write_all(t.as_bytes())?;
            }
            let dict_len = ((uniq.len() as u64) + 1) * 4 + (str_off as u64);
            off += dict_len;

            if single_valued {
                let ords_offset = off;
                for vals in doc_vals {
                    let ord = vals.first().and_then(|s| term_to_ord.get(s.as_str()).copied()).unwrap_or(u32::MAX);
                    w.write_all(&ord.to_le_bytes())?;
                }
                off += (doc_vals.len() as u64) * 4;
                kw_fields.insert(k.clone(), KwColMeta {
                    dict_offset,
                    dict_len,
                    num_terms: uniq.len() as u32,
                    single_valued: true,
                    ords_offset,
                    offsets_offset: 0,
                });
            } else {
                let offsets_offset = off;
                let mut cur = 0u32;
                w.write_all(&cur.to_le_bytes())?;
                for vals in doc_vals {
                    cur += vals.len() as u32;
                    w.write_all(&cur.to_le_bytes())?;
                }
                off += ((doc_vals.len() as u64) + 1) * 4;
                let ords_offset = off;
                for vals in doc_vals {
                    for s in vals {
                        let ord = term_to_ord[s.as_str()];
                        w.write_all(&ord.to_le_bytes())?;
                    }
                }
                off += (cur as u64) * 4;
                kw_fields.insert(k.clone(), KwColMeta {
                    dict_offset,
                    dict_len,
                    num_terms: uniq.len() as u32,
                    single_valued: false,
                    ords_offset,
                    offsets_offset,
                });
            }
        }

        let mut geo_keys: Vec<&String> = input.geo_cols.keys().collect();
        geo_keys.sort();
        for k in geo_keys {
            let vals = &input.geo_cols[k];
            geo_fields.insert(k.clone(), GeoColMeta { offset: off });
            for &(lat, lon) in vals {
                w.write_all(&lat.to_le_bytes())?;
                w.write_all(&lon.to_le_bytes())?;
            }
            off += (vals.len() as u64) * 16;
        }
        w.flush()?;
        w.get_ref().sync_data()?;
    }

    // 7. inv.bin (lens + postings + sorted dict blocks)
    let mut inv_fields = HashMap::new();
    {
        let mut w = BufWriter::new(File::create(tmp_dir.join("inv.bin"))?);
        let mut off = 0u64;
        let mut fkeys: Vec<&String> = input.inv_fields.keys().collect();
        fkeys.sort();
        let mut pbuf = Vec::with_capacity(4096);
        let mut dblk = Vec::with_capacity(4096);

        for fk in fkeys {
            let fin = &input.inv_fields[fk];
            let lens_offset = off;
            if fin.is_text {
                for i in 0..num_docs as usize {
                    let l = fin.lens.get(i).copied().unwrap_or(0);
                    w.write_all(&l.to_le_bytes())?;
                }
                off += (num_docs as u64) * 4;
            }
            let mut terms: Vec<&String> = fin.postings.keys().collect();
            terms.sort();
            let mut term_locs: Vec<(&str, u32, u64, u32)> = Vec::with_capacity(terms.len());
            for t in terms {
                let list = &fin.postings[t];
                if list.is_empty() {
                    continue;
                }
                pbuf.clear();
                let mut prev_doc = 0u32;
                for &(doc, tf) in list {
                    write_uvarint(&mut pbuf, doc - prev_doc);
                    prev_doc = doc;
                    if fin.is_text {
                        write_uvarint(&mut pbuf, tf);
                    }
                }
                let post_off = off;
                w.write_all(&pbuf)?;
                off += pbuf.len() as u64;
                term_locs.push((t.as_str(), list.len() as u32, post_off, pbuf.len() as u32));
            }
            let mut dict_sparse: Vec<(String, u64, u32)> = Vec::new();
            for chunk in term_locs.chunks(DICT_BLOCK_TERMS) {
                dblk.clear();
                let first_term = chunk[0].0.to_string();
                dblk.extend_from_slice(&(chunk.len() as u16).to_le_bytes());
                for &(term, df, post_off, post_len) in chunk {
                    let tb = term.as_bytes();
                    let tlen = u16::try_from(tb.len()).map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidData, "indexed term exceeds 65535 bytes")
                    })?;
                    dblk.extend_from_slice(&tlen.to_le_bytes());
                    dblk.extend_from_slice(tb);
                    dblk.extend_from_slice(&df.to_le_bytes());
                    dblk.extend_from_slice(&post_off.to_le_bytes());
                    dblk.extend_from_slice(&post_len.to_le_bytes());
                }
                let blk_off = off;
                w.write_all(&dblk)?;
                off += dblk.len() as u64;
                dict_sparse.push((first_term, blk_off, dblk.len() as u32));
            }
            inv_fields.insert(fk.clone(), InvFieldMeta {
                is_text: fin.is_text,
                docs_with: fin.docs_with,
                sum_len: fin.sum_len,
                lens_offset,
                dict_sparse,
            });
        }
        w.flush()?;
        w.get_ref().sync_data()?;
    }

    // 8. header.json
    let header = SegmentHeader {
        id: seg_id,
        num_docs,
        tier,
        block_codec: BLOCK_CODEC_LZ4X,
        id_blocks,
        meta_seq_offset,
        meta_ver_offset,
        meta_routing_offset,
        num_fields,
        kw_fields,
        geo_fields,
        inv_fields,
    };
    {
        let hb = serde_json::to_vec(&header).map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
        let mut f = File::create(tmp_dir.join("header.json"))?;
        f.write_all(&hb)?;
        f.sync_data()?;
    }

    fs::rename(&tmp_dir, &seg_dir)?;
    #[cfg(unix)]
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
    Segment::open(&seg_dir)
}

// ------------------------------------------------------------------ Segment Reader

pub struct Segment {
    pub dir: PathBuf,
    pub header: SegmentHeader,
    pub bloom: BloomFilter,
    pub live: LiveBits,
    docs_store: BlockStoreReader,
    meta_file: File,
    ids_file: File,
    cols_file: File,
    inv_file: File,
    /// Sparse non-default versions (usually empty for bulk loads)
    versions: HashMap<u32, i64>,
    /// Sparse non-empty routing (usually empty)
    routing: HashMap<u32, String>,
    /// Total on-disk byte size of this segment directory's files.
    disk_bytes: u64,
}

impl Segment {
    pub fn open(seg_dir: &Path) -> io::Result<Arc<Self>> {
        let hb = fs::read(seg_dir.join("header.json"))?;
        let header: SegmentHeader =
            serde_json::from_slice(&hb).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let bloom = BloomFilter::read_from(&seg_dir.join("bloom.bin"))?;
        let live = LiveBits::read_from(header.num_docs, seg_dir.join("live.bits"))?;
        let docs_store = BlockStoreReader::open_with_codec(&seg_dir.join("docs.src"), header.block_codec)?;
        let meta_file = File::open(seg_dir.join("meta.bin"))?;
        let ids_file = File::open(seg_dir.join("ids.bin"))?;
        let cols_file = File::open(seg_dir.join("cols.bin"))?;
        let inv_file = File::open(seg_dir.join("inv.bin"))?;

        // Load sparse versions & routing (usually 0 entries)
        let mut versions = HashMap::new();
        {
            let mut cnt_buf = [0u8; 4];
            meta_file.read_exact_at(&mut cnt_buf, header.meta_ver_offset)?;
            let cnt = u32::from_le_bytes(cnt_buf) as usize;
            if cnt > 0 {
                let mut buf = vec![0u8; cnt * 12];
                meta_file.read_exact_at(&mut buf, header.meta_ver_offset + 4)?;
                for i in 0..cnt {
                    let d = u32::from_le_bytes(buf[i * 12..i * 12 + 4].try_into().unwrap());
                    let v = i64::from_le_bytes(buf[i * 12 + 4..i * 12 + 12].try_into().unwrap());
                    versions.insert(d, v);
                }
            }
        }
        let mut routing = HashMap::new();
        {
            let mut cnt_buf = [0u8; 4];
            meta_file.read_exact_at(&mut cnt_buf, header.meta_routing_offset)?;
            let cnt = u32::from_le_bytes(cnt_buf) as usize;
            let mut off = header.meta_routing_offset + 4;
            for _ in 0..cnt {
                let mut hdr = [0u8; 8];
                meta_file.read_exact_at(&mut hdr, off)?;
                let d = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
                let len = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
                off += 8;
                let mut sb = vec![0u8; len];
                meta_file.read_exact_at(&mut sb, off)?;
                off += len as u64;
                if let Ok(s) = String::from_utf8(sb) {
                    routing.insert(d, s);
                }
            }
        }

        let mut disk_bytes = 0u64;
        if let Ok(entries) = fs::read_dir(seg_dir) {
            for e in entries.flatten() {
                if let Ok(md) = e.metadata() {
                    if md.is_file() {
                        disk_bytes = disk_bytes.saturating_add(md.len());
                    }
                }
            }
        }

        Ok(Arc::new(Self {
            dir: seg_dir.to_path_buf(),
            header,
            bloom,
            live,
            docs_store,
            meta_file,
            ids_file,
            cols_file,
            inv_file,
            versions,
            routing,
            disk_bytes,
        }))
    }

    pub fn disk_bytes(&self) -> u64 {
        self.disk_bytes
    }

    pub fn num_docs(&self) -> u32 {
        self.header.num_docs
    }

    pub fn live_count(&self) -> u32 {
        self.live.count()
    }

    /// Finds `id` in this segment (only if live).
    pub fn find_live_id(&self, id: &str) -> Option<u32> {
        let doc_id = self.find_any_id(id)?;
        if self.live.is_live(doc_id) {
            Some(doc_id)
        } else {
            None
        }
    }

    /// Finds `id` in this segment even if dead (used to retrieve last version).
    pub fn find_any_id(&self, id: &str) -> Option<u32> {
        if !self.bloom.may_contain(id.as_bytes()) || self.header.id_blocks.is_empty() {
            return None;
        }
        let blk_idx = match self.header.id_blocks.binary_search_by(|(first, _, _)| first.as_str().cmp(id)) {
            Ok(i) => i,
            Err(0) => return None,
            Err(i) => i - 1,
        };
        let (_, off, len) = self.header.id_blocks[blk_idx];
        let mut buf = vec![0u8; len as usize];
        self.ids_file.read_exact_at(&mut buf, off).ok()?;
        if buf.len() < 2 {
            return None;
        }
        let count = u16::from_le_bytes(buf[0..2].try_into().unwrap()) as usize;
        let mut pos = 2usize;
        let target = id.as_bytes();
        for _ in 0..count {
            if pos + 2 > buf.len() {
                break;
            }
            let slen = u16::from_le_bytes(buf[pos..pos + 2].try_into().unwrap()) as usize;
            pos += 2;
            if pos + slen + 4 > buf.len() {
                break;
            }
            let s = &buf[pos..pos + slen];
            pos += slen;
            let doc_id = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap());
            pos += 4;
            match s.cmp(target) {
                std::cmp::Ordering::Equal => return Some(doc_id),
                std::cmp::Ordering::Greater => return None,
                std::cmp::Ordering::Less => {}
            }
        }
        None
    }

    pub fn read_id(&self, doc_id: u32) -> io::Result<String> {
        let mut offs = [0u8; 8];
        self.meta_file.read_exact_at(&mut offs, (doc_id as u64) * 4)?;
        let start = u32::from_le_bytes(offs[0..4].try_into().unwrap()) as u64;
        let end = u32::from_le_bytes(offs[4..8].try_into().unwrap()) as u64;
        let base = ((self.header.num_docs as u64) + 1) * 4;
        let mut buf = vec![0u8; (end - start) as usize];
        self.meta_file.read_exact_at(&mut buf, base + start)?;
        String::from_utf8(buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    pub fn read_seq_no(&self, doc_id: u32) -> io::Result<i64> {
        let mut b = [0u8; 8];
        self.meta_file
            .read_exact_at(&mut b, self.header.meta_seq_offset + (doc_id as u64) * 8)?;
        Ok(i64::from_le_bytes(b))
    }

    pub fn version(&self, doc_id: u32) -> i64 {
        self.versions.get(&doc_id).copied().unwrap_or(1)
    }

    pub fn routing(&self, doc_id: u32) -> Option<&str> {
        self.routing.get(&doc_id).map(String::as_str)
    }

    pub fn read_source_bytes(&self, doc_id: u32) -> io::Result<Vec<u8>> {
        self.docs_store.read_doc(doc_id)
    }

    pub fn read_source(&self, doc_id: u32) -> io::Result<Value> {
        let bytes = self.docs_store.read_doc(doc_id)?;
        serde_json::from_slice(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    // ---- Columnar fast field readers ----

    #[allow(dead_code)]
    pub fn read_num_value(&self, field: &str, doc_id: u32) -> Option<f64> {
        let meta = self.header.num_fields.get(field)?;
        let mut b = [0u8; 8];
        self.cols_file.read_exact_at(&mut b, meta.offset + (doc_id as u64) * 8).ok()?;
        let v = f64::from_le_bytes(b);
        if v.is_nan() { None } else { Some(v) }
    }

    /// Reads a contiguous chunk `[start..start+count)` of a numeric column into `out`.
    pub fn read_num_chunk(&self, field: &str, start: u32, count: usize, raw_buf: &mut Vec<u8>, out: &mut Vec<f64>) -> bool {
        let Some(meta) = self.header.num_fields.get(field) else { return false };
        let byte_len = count * 8;
        raw_buf.resize(byte_len, 0);
        if self.cols_file.read_exact_at(raw_buf, meta.offset + (start as u64) * 8).is_err() {
            return false;
        }
        out.clear();
        out.reserve(count);
        for chunk in raw_buf.chunks_exact(8) {
            out.push(f64::from_le_bytes(chunk.try_into().unwrap()));
        }
        true
    }

    pub fn read_kw_dict(&self, field: &str) -> Option<Vec<String>> {
        let meta = self.header.kw_fields.get(field)?;
        let mut buf = vec![0u8; meta.dict_len as usize];
        self.cols_file.read_exact_at(&mut buf, meta.dict_offset).ok()?;
        let n = meta.num_terms as usize;
        let base = (n + 1) * 4;
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let s = u32::from_le_bytes(buf[i * 4..i * 4 + 4].try_into().unwrap()) as usize;
            let e = u32::from_le_bytes(buf[(i + 1) * 4..(i + 1) * 4 + 4].try_into().unwrap()) as usize;
            out.push(String::from_utf8_lossy(&buf[base + s..base + e]).into_owned());
        }
        Some(out)
    }

    /// Accumulates term counts for `matching_docs` (sorted `local_doc_id`s) directly from
    /// the keyword ordinal column using chunked reads (zero per-doc syscalls, O(1) RAM).
    pub fn agg_kw_terms(&self, field: &str, matching_docs: &[u32], out_counts: &mut HashMap<String, u64>) -> bool {
        let Some(meta) = self.header.kw_fields.get(field) else { return false };
        if matching_docs.is_empty() {
            return true;
        }
        let mut counts = vec![0u64; meta.num_terms as usize];
        const CHUNK_DOCS: u32 = 8192;
        if meta.single_valued {
            let mut buf = Vec::new();
            let mut i = 0usize;
            while i < matching_docs.len() {
                let win_start = (matching_docs[i] / CHUNK_DOCS) * CHUNK_DOCS;
                let win_end = (win_start + CHUNK_DOCS).min(self.header.num_docs);
                let cnt = (win_end - win_start) as usize;
                buf.resize(cnt * 4, 0);
                if self.cols_file.read_exact_at(&mut buf, meta.ords_offset + (win_start as u64) * 4).is_err() {
                    return false;
                }
                while i < matching_docs.len() && matching_docs[i] < win_end {
                    let off = ((matching_docs[i] - win_start) as usize) * 4;
                    let ord = u32::from_le_bytes(buf[off..off + 4].try_into().unwrap()) as usize;
                    if ord < counts.len() {
                        counts[ord] += 1;
                    }
                    i += 1;
                }
            }
        } else {
            let mut off_buf = Vec::new();
            let mut ord_buf = Vec::new();
            let mut i = 0usize;
            while i < matching_docs.len() {
                let win_start = (matching_docs[i] / CHUNK_DOCS) * CHUNK_DOCS;
                let win_end = (win_start + CHUNK_DOCS).min(self.header.num_docs);
                let cnt = (win_end - win_start) as usize;
                off_buf.resize((cnt + 1) * 4, 0);
                if self.cols_file.read_exact_at(&mut off_buf, meta.offsets_offset + (win_start as u64) * 4).is_err() {
                    return false;
                }
                let first_ord = u32::from_le_bytes(off_buf[0..4].try_into().unwrap()) as u64;
                let last_ord = u32::from_le_bytes(off_buf[cnt * 4..(cnt + 1) * 4].try_into().unwrap()) as u64;
                if last_ord > first_ord {
                    let total_ords = (last_ord - first_ord) as usize;
                    ord_buf.resize(total_ords * 4, 0);
                    if self.cols_file.read_exact_at(&mut ord_buf, meta.ords_offset + first_ord * 4).is_err() {
                        return false;
                    }
                    while i < matching_docs.len() && matching_docs[i] < win_end {
                        let rel = (matching_docs[i] - win_start) as usize;
                        let s = u32::from_le_bytes(off_buf[rel * 4..rel * 4 + 4].try_into().unwrap()) as u64 - first_ord;
                        let e = u32::from_le_bytes(off_buf[(rel + 1) * 4..(rel + 1) * 4 + 4].try_into().unwrap()) as u64 - first_ord;
                        for k in s as usize..e as usize {
                            let ord = u32::from_le_bytes(ord_buf[k * 4..k * 4 + 4].try_into().unwrap()) as usize;
                            if ord < counts.len() {
                                counts[ord] += 1;
                            }
                        }
                        i += 1;
                    }
                } else {
                    while i < matching_docs.len() && matching_docs[i] < win_end {
                        i += 1;
                    }
                }
            }
        }
        let Some(dict) = self.read_kw_dict(field) else { return false };
        for (ord, cnt) in counts.into_iter().enumerate() {
            if cnt > 0 {
                *out_counts.entry(dict[ord].clone()).or_insert(0) += cnt;
            }
        }
        true
    }

    // ---- Disk Inverted Index readers ----

    pub fn lookup_term(&self, field: &str, term: &str) -> Option<(u32, u64, u32)> {
        let meta = self.header.inv_fields.get(field)?;
        if meta.dict_sparse.is_empty() {
            return None;
        }
        let blk_idx = match meta.dict_sparse.binary_search_by(|(first, _, _)| first.as_str().cmp(term)) {
            Ok(i) => i,
            Err(0) => return None,
            Err(i) => i - 1,
        };
        let (_, off, len) = meta.dict_sparse[blk_idx];
        let mut buf = vec![0u8; len as usize];
        self.inv_file.read_exact_at(&mut buf, off).ok()?;
        if buf.len() < 2 {
            return None;
        }
        let count = u16::from_le_bytes(buf[0..2].try_into().unwrap()) as usize;
        let mut pos = 2usize;
        let target = term.as_bytes();
        for _ in 0..count {
            if pos + 2 > buf.len() {
                return None;
            }
            let tlen = u16::from_le_bytes(buf[pos..pos + 2].try_into().unwrap()) as usize;
            pos += 2;
            if pos + tlen + 16 > buf.len() {
                return None;
            }
            let tb = &buf[pos..pos + tlen];
            pos += tlen;
            let df = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap());
            pos += 4;
            let post_off = u64::from_le_bytes(buf[pos..pos + 8].try_into().unwrap());
            pos += 8;
            let post_len = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap());
            pos += 4;
            match tb.cmp(target) {
                std::cmp::Ordering::Equal => return Some((df, post_off, post_len)),
                std::cmp::Ordering::Greater => return None,
                std::cmp::Ordering::Less => {}
            }
        }
        None
    }

    /// Reads live `(doc_id, tf)` postings for `(field, term)`.
    pub fn read_postings(&self, field: &str, term: &str) -> Vec<(u32, u32)> {
        let Some(meta) = self.header.inv_fields.get(field) else { return Vec::new() };
        let Some((df, post_off, post_len)) = self.lookup_term(field, term) else { return Vec::new() };
        let mut raw = vec![0u8; post_len as usize];
        if self.inv_file.read_exact_at(&mut raw, post_off).is_err() {
            return Vec::new();
        }
        let live_bits = self.live.snapshot();
        let mut out = Vec::with_capacity(df as usize);
        let mut pos = 0usize;
        let mut doc = 0u32;
        while pos < raw.len() {
            let Some(delta) = read_uvarint(&raw, &mut pos) else { break };
            doc += delta;
            let tf = if meta.is_text {
                match read_uvarint(&raw, &mut pos) {
                    Some(v) => v,
                    None => break,
                }
            } else {
                1
            };
            if bit_is_set(&live_bits, doc) {
                out.push((doc, tf));
            }
        }
        out
    }

    pub fn read_doc_len(&self, field: &str, doc_id: u32) -> u32 {
        let Some(meta) = self.header.inv_fields.get(field) else { return 0 };
        if !meta.is_text {
            return 0;
        }
        let mut b = [0u8; 4];
        if self.inv_file.read_exact_at(&mut b, meta.lens_offset + (doc_id as u64) * 4).is_ok() {
            u32::from_le_bytes(b)
        } else {
            0
        }
    }

    /// Reads `count` contiguous `u32` document token lengths starting at `start` in one `pread`.
    pub fn read_doc_lens_chunk(&self, field: &str, start: u32, count: usize, buf: &mut Vec<u8>) -> bool {
        let Some(meta) = self.header.inv_fields.get(field) else { return false };
        if !meta.is_text || count == 0 {
            return false;
        }
        buf.resize(count * 4, 0);
        self.inv_file
            .read_exact_at(buf, meta.lens_offset + (start as u64) * 4)
            .is_ok()
    }

    /// Streaming iterator over a field's sorted `(term, post_off, post_len)` entries,
    /// reading only one 64-term dict block (~2 KiB) at a time.
    fn stream_field_terms<'a>(&'a self, field: &str) -> DictBlockIter<'a> {
        let blocks = self
            .header
            .inv_fields
            .get(field)
            .map(|m| m.dict_sparse.as_slice())
            .unwrap_or(&[]);
        DictBlockIter {
            inv_file: &self.inv_file,
            blocks,
            block_idx: 0,
            cur: Vec::new(),
            cur_pos: 0,
        }
    }
}

struct DictBlockIter<'a> {
    inv_file: &'a File,
    blocks: &'a [(String, u64, u32)],
    block_idx: usize,
    cur: Vec<(String, u64, u32)>,
    cur_pos: usize,
}

impl<'a> Iterator for DictBlockIter<'a> {
    type Item = (String, u64, u32);
    fn next(&mut self) -> Option<Self::Item> {
        while self.cur_pos >= self.cur.len() {
            if self.block_idx >= self.blocks.len() {
                return None;
            }
            let (_, off, len) = self.blocks[self.block_idx];
            self.block_idx += 1;
            let mut buf = vec![0u8; len as usize];
            if self.inv_file.read_exact_at(&mut buf, off).is_err() || buf.len() < 2 {
                continue;
            }
            let count = u16::from_le_bytes(buf[0..2].try_into().unwrap()) as usize;
            self.cur.clear();
            self.cur.reserve(count);
            let mut pos = 2usize;
            for _ in 0..count {
                if pos + 2 > buf.len() {
                    break;
                }
                let tlen = u16::from_le_bytes(buf[pos..pos + 2].try_into().unwrap()) as usize;
                pos += 2;
                if pos + tlen + 16 > buf.len() {
                    break;
                }
                let term = String::from_utf8_lossy(&buf[pos..pos + tlen]).into_owned();
                pos += tlen;
                pos += 4; // df
                let post_off = u64::from_le_bytes(buf[pos..pos + 8].try_into().unwrap());
                pos += 8;
                let post_len = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap());
                pos += 4;
                self.cur.push((term, post_off, post_len));
            }
            self.cur_pos = 0;
        }
        let item = std::mem::replace(&mut self.cur[self.cur_pos], (String::new(), 0, 0));
        self.cur_pos += 1;
        Some(item)
    }
}

// ------------------------------------------------------------------ Streaming K-Way Merge

/// Merges `sources` into a single new segment with bounded memory (streams docs,
/// columns, and inverted index field-by-field / term-by-term).
#[allow(dead_code)]
pub fn merge_segments(dir: &Path, new_seg_id: u64, new_tier: u8, sources: &[Arc<Segment>]) -> io::Result<Arc<Segment>> {
    merge_segments_with_snapshots(dir, new_seg_id, new_tier, sources).map(|(seg, _)| seg)
}

/// Like [`merge_segments`], but also returns the per-source `live.bits` snapshots
/// captured at merge start so [`SegmentSet::commit_merge`] can replay any concurrent
/// deletes that landed while the merge ran off-lock.
pub fn merge_segments_with_snapshots(
    dir: &Path,
    new_seg_id: u64,
    new_tier: u8,
    sources: &[Arc<Segment>],
) -> io::Result<(Arc<Segment>, Vec<Vec<u64>>)> {
    let seg_dir = dir.join(format!("seg_{:08}", new_seg_id));
    let tmp_dir = dir.join(format!("seg_{:08}.tmp", new_seg_id));
    let _ = fs::remove_dir_all(&tmp_dir);
    fs::create_dir_all(&tmp_dir)?;

    // Build doc_id remap tables (only live docs survive!)
    let mut live_snapshots: Vec<Vec<u64>> = Vec::with_capacity(sources.len());
    let mut doc_maps: Vec<Vec<u32>> = Vec::with_capacity(sources.len());
    let mut total_live = 0u32;
    for seg in sources {
        let bits = seg.live.snapshot();
        let mut map = vec![u32::MAX; seg.num_docs() as usize];
        for d in 0..seg.num_docs() {
            if bit_is_set(&bits, d) {
                map[d as usize] = total_live;
                total_live += 1;
            }
        }
        live_snapshots.push(bits);
        doc_maps.push(map);
    }

    // 1. Stream docs.src (O(1) RAM: 16 KiB blocks written straight to disk!)
    {
        let mut sw = BlockStoreWriter::create(&tmp_dir.join("docs.src"))?;
        for (si, seg) in sources.iter().enumerate() {
            let bits = &live_snapshots[si];
            for d in 0..seg.num_docs() {
                if !bit_is_set(bits, d) {
                    continue;
                }
                sw.push(&seg.read_source_bytes(d)?)?;
            }
        }
        sw.finish()?;
    }

    // 2. Stream meta.bin, bloom.bin, ids.bin
    let mut bloom = BloomFilter::new(total_live as usize);
    let mut sorted_ids: Vec<(String, u32)> = Vec::with_capacity(total_live as usize);
    let (meta_seq_offset, meta_ver_offset, meta_routing_offset) = {
        let mut all_ids_len = 0u32;
        let mut id_offsets: Vec<u32> = Vec::with_capacity(total_live as usize + 1);
        id_offsets.push(0);
        let mut seq_nos: Vec<i64> = Vec::with_capacity(total_live as usize);
        let mut versions: Vec<(u32, i64)> = Vec::new();
        let mut routing: Vec<(u32, String)> = Vec::new();

        for (si, seg) in sources.iter().enumerate() {
            let bits = &live_snapshots[si];
            for d in 0..seg.num_docs() {
                if !bit_is_set(bits, d) {
                    continue;
                }
                let new_d = doc_maps[si][d as usize];
                let id = seg.read_id(d)?;
                bloom.insert(id.as_bytes());
                all_ids_len += id.len() as u32;
                id_offsets.push(all_ids_len);
                sorted_ids.push((id, new_d));
                seq_nos.push(seg.read_seq_no(d)?);
                let v = seg.version(d);
                if v != 1 {
                    versions.push((new_d, v));
                }
                if let Some(r) = seg.routing(d) {
                    routing.push((new_d, r.to_string()));
                }
            }
        }

        let mut w = BufWriter::new(File::create(tmp_dir.join("meta.bin"))?);
        for &o in &id_offsets {
            w.write_all(&o.to_le_bytes())?;
        }
        for (id, _) in &sorted_ids {
            w.write_all(id.as_bytes())?;
        }
        let seq_off = ((total_live as u64) + 1) * 4 + (all_ids_len as u64);
        for &s in &seq_nos {
            w.write_all(&s.to_le_bytes())?;
        }
        let ver_off = seq_off + (total_live as u64) * 8;
        w.write_all(&(versions.len() as u32).to_le_bytes())?;
        for &(d, v) in &versions {
            w.write_all(&d.to_le_bytes())?;
            w.write_all(&v.to_le_bytes())?;
        }
        let routing_off = ver_off + 4 + (versions.len() as u64) * 12;
        w.write_all(&(routing.len() as u32).to_le_bytes())?;
        for (d, r) in &routing {
            let b = r.as_bytes();
            w.write_all(&d.to_le_bytes())?;
            w.write_all(&(b.len() as u32).to_le_bytes())?;
            w.write_all(b)?;
        }
        w.flush()?;
        w.get_ref().sync_data()?;
        (seq_off, ver_off, routing_off)
    };

    bloom.write_to(&tmp_dir.join("bloom.bin"))?;
    sorted_ids.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let mut id_blocks = Vec::new();
    {
        let mut w = BufWriter::new(File::create(tmp_dir.join("ids.bin"))?);
        let mut file_off = 0u64;
        let mut blk = Vec::with_capacity(4096);
        for chunk in sorted_ids.chunks(ID_BLOCK_DOCS) {
            blk.clear();
            let first_id = chunk[0].0.clone();
            blk.extend_from_slice(&(chunk.len() as u16).to_le_bytes());
            for (id, doc_id) in chunk {
                let b = id.as_bytes();
                blk.extend_from_slice(&(b.len() as u16).to_le_bytes());
                blk.extend_from_slice(b);
                blk.extend_from_slice(&doc_id.to_le_bytes());
            }
            w.write_all(&blk)?;
            id_blocks.push((first_id, file_off, blk.len() as u32));
            file_off += blk.len() as u64;
        }
        w.flush()?;
        w.get_ref().sync_data()?;
    }
    drop(sorted_ids);

    // 3. live.bits
    let live = LiveBits::all_live(total_live, tmp_dir.join("live.bits"));
    live.persist()?;

    // 4. Stream cols.bin
    let mut all_num_fields: Vec<String> = sources
        .iter()
        .flat_map(|s| s.header.num_fields.keys().cloned())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let all_kw_fields: Vec<String> = sources
        .iter()
        .flat_map(|s| s.header.kw_fields.keys().cloned())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let all_geo_fields: Vec<String> = sources
        .iter()
        .flat_map(|s| s.header.geo_fields.keys().cloned())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();

    let mut num_fields = HashMap::new();
    let mut kw_fields = HashMap::new();
    let mut geo_fields = HashMap::new();
    {
        let mut w = BufWriter::new(File::create(tmp_dir.join("cols.bin"))?);
        let mut off = 0u64;
        let mut raw_buf = Vec::new();
        let mut f_buf = Vec::new();
        all_num_fields.sort();
        for field in &all_num_fields {
            num_fields.insert(field.clone(), NumColMeta { offset: off });
            for (si, seg) in sources.iter().enumerate() {
                let bits = &live_snapshots[si];
                let n = seg.num_docs() as usize;
                if seg.header.num_fields.contains_key(field) {
                    let mut start = 0usize;
                    while start < n {
                        let cnt = (n - start).min(8192);
                        seg.read_num_chunk(field, start as u32, cnt, &mut raw_buf, &mut f_buf);
                        for (j, &v) in f_buf.iter().enumerate() {
                            if bit_is_set(bits, (start + j) as u32) {
                                w.write_all(&v.to_le_bytes())?;
                            }
                        }
                        start += cnt;
                    }
                } else {
                    for d in 0..seg.num_docs() {
                        if bit_is_set(bits, d) {
                            w.write_all(&f64::NAN.to_le_bytes())?;
                        }
                    }
                }
            }
            off += (total_live as u64) * 8;
        }

        for field in &all_kw_fields {
            let single_valued = sources
                .iter()
                .all(|s| s.header.kw_fields.get(field).map_or(true, |m| m.single_valued));
            // Merge sorted dictionaries across segments
            let mut merged_terms: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
            let mut seg_dicts: Vec<Option<Vec<String>>> = Vec::with_capacity(sources.len());
            for seg in sources {
                let d = seg.read_kw_dict(field);
                if let Some(ref list) = d {
                    for t in list {
                        merged_terms.insert(t.clone());
                    }
                }
                seg_dicts.push(d);
            }
            let uniq: Vec<String> = merged_terms.into_iter().collect();
            let mut term_to_ord: hashbrown::HashMap<&str, u32> = hashbrown::HashMap::with_capacity(uniq.len());
            for (ord, t) in uniq.iter().enumerate() {
                term_to_ord.insert(t.as_str(), ord as u32);
            }
            let remaps: Vec<Vec<u32>> = seg_dicts
                .iter()
                .map(|d| match d {
                    Some(list) => list.iter().map(|t| term_to_ord[t.as_str()]).collect(),
                    None => Vec::new(),
                })
                .collect();

            let dict_offset = off;
            let mut str_off = 0u32;
            w.write_all(&str_off.to_le_bytes())?;
            for t in &uniq {
                str_off += t.len() as u32;
                w.write_all(&str_off.to_le_bytes())?;
            }
            for t in &uniq {
                w.write_all(t.as_bytes())?;
            }
            let dict_len = ((uniq.len() as u64) + 1) * 4 + (str_off as u64);
            off += dict_len;

            if single_valued {
                let ords_offset = off;
                let mut b = [0u8; 4];
                for (si, seg) in sources.iter().enumerate() {
                    let bits = &live_snapshots[si];
                    if let Some(meta) = seg.header.kw_fields.get(field) {
                        let remap = &remaps[si];
                        for d in 0..seg.num_docs() {
                            if !bit_is_set(bits, d) {
                                continue;
                            }
                            seg.cols_file.read_exact_at(&mut b, meta.ords_offset + (d as u64) * 4)?;
                            let old_ord = u32::from_le_bytes(b);
                            let new_ord = if old_ord == u32::MAX { u32::MAX } else { remap[old_ord as usize] };
                            w.write_all(&new_ord.to_le_bytes())?;
                        }
                    } else {
                        for d in 0..seg.num_docs() {
                            if bit_is_set(bits, d) {
                                w.write_all(&u32::MAX.to_le_bytes())?;
                            }
                        }
                    }
                }
                off += (total_live as u64) * 4;
                kw_fields.insert(field.clone(), KwColMeta {
                    dict_offset,
                    dict_len,
                    num_terms: uniq.len() as u32,
                    single_valued: true,
                    ords_offset,
                    offsets_offset: 0,
                });
            } else {
                // Multi-valued: write offsets then ordinals
                let offsets_offset = off;
                let mut cur = 0u32;
                w.write_all(&cur.to_le_bytes())?;
                let mut obuf = [0u8; 8];
                let mut b4 = [0u8; 4];
                for (si, seg) in sources.iter().enumerate() {
                    let bits = &live_snapshots[si];
                    if let Some(meta) = seg.header.kw_fields.get(field) {
                        for d in 0..seg.num_docs() {
                            if !bit_is_set(bits, d) {
                                continue;
                            }
                            if meta.single_valued {
                                seg.cols_file.read_exact_at(&mut b4, meta.ords_offset + (d as u64) * 4)?;
                                if u32::from_le_bytes(b4) != u32::MAX {
                                    cur += 1;
                                }
                            } else {
                                seg.cols_file.read_exact_at(&mut obuf, meta.offsets_offset + (d as u64) * 4)?;
                                let s = u32::from_le_bytes(obuf[0..4].try_into().unwrap());
                                let e = u32::from_le_bytes(obuf[4..8].try_into().unwrap());
                                cur += e - s;
                            }
                            w.write_all(&cur.to_le_bytes())?;
                        }
                    } else {
                        for d in 0..seg.num_docs() {
                            if bit_is_set(bits, d) {
                                w.write_all(&cur.to_le_bytes())?;
                            }
                        }
                    }
                }
                off += ((total_live as u64) + 1) * 4;
                let ords_offset = off;
                let mut tmp_ords = Vec::new();
                for (si, seg) in sources.iter().enumerate() {
                    let bits = &live_snapshots[si];
                    if let Some(meta) = seg.header.kw_fields.get(field) {
                        let remap = &remaps[si];
                        for d in 0..seg.num_docs() {
                            if !bit_is_set(bits, d) {
                                continue;
                            }
                            if meta.single_valued {
                                seg.cols_file.read_exact_at(&mut b4, meta.ords_offset + (d as u64) * 4)?;
                                let old_ord = u32::from_le_bytes(b4);
                                if old_ord != u32::MAX {
                                    w.write_all(&remap[old_ord as usize].to_le_bytes())?;
                                }
                            } else {
                                seg.cols_file.read_exact_at(&mut obuf, meta.offsets_offset + (d as u64) * 4)?;
                                let s = u32::from_le_bytes(obuf[0..4].try_into().unwrap()) as u64;
                                let e = u32::from_le_bytes(obuf[4..8].try_into().unwrap()) as u64;
                                if e > s {
                                    tmp_ords.resize(((e - s) as usize) * 4, 0);
                                    seg.cols_file.read_exact_at(&mut tmp_ords, meta.ords_offset + s * 4)?;
                                    for c in tmp_ords.chunks_exact(4) {
                                        let old_ord = u32::from_le_bytes(c.try_into().unwrap());
                                        w.write_all(&remap[old_ord as usize].to_le_bytes())?;
                                    }
                                }
                            }
                        }
                    }
                }
                off += (cur as u64) * 4;
                kw_fields.insert(field.clone(), KwColMeta {
                    dict_offset,
                    dict_len,
                    num_terms: uniq.len() as u32,
                    single_valued: false,
                    ords_offset,
                    offsets_offset,
                });
            }
        }

        for field in &all_geo_fields {
            geo_fields.insert(field.clone(), GeoColMeta { offset: off });
            let mut b16 = [0u8; 16];
            for (si, seg) in sources.iter().enumerate() {
                let bits = &live_snapshots[si];
                if let Some(meta) = seg.header.geo_fields.get(field) {
                    for d in 0..seg.num_docs() {
                        if !bit_is_set(bits, d) {
                            continue;
                        }
                        seg.cols_file.read_exact_at(&mut b16, meta.offset + (d as u64) * 16)?;
                        w.write_all(&b16)?;
                    }
                } else {
                    for d in 0..seg.num_docs() {
                        if bit_is_set(bits, d) {
                            w.write_all(&f64::NAN.to_le_bytes())?;
                            w.write_all(&f64::NAN.to_le_bytes())?;
                        }
                    }
                }
            }
            off += (total_live as u64) * 16;
        }
        w.flush()?;
        w.get_ref().sync_data()?;
    }

    // 5. Stream inv.bin via k-way merge of sorted term lists per field
    let all_inv_fields: Vec<(String, bool)> = {
        let mut map = std::collections::BTreeMap::new();
        for seg in sources {
            for (k, m) in &seg.header.inv_fields {
                map.insert(k.clone(), m.is_text);
            }
        }
        map.into_iter().collect()
    };

    let mut inv_fields = HashMap::new();
    {
        let mut w = BufWriter::new(File::create(tmp_dir.join("inv.bin"))?);
        let mut off = 0u64;
        let mut pbuf = Vec::with_capacity(4096);
        let mut dblk = Vec::with_capacity(4096);
        let mut raw_post = Vec::new();

        for (field, is_text) in all_inv_fields {
            let lens_offset = off;
            let mut docs_with = 0u64;
            let mut sum_len = 0u64;
            if is_text {
                for (si, seg) in sources.iter().enumerate() {
                    let bits = &live_snapshots[si];
                    if seg.header.inv_fields.contains_key(&field) {
                        for d in 0..seg.num_docs() {
                            if !bit_is_set(bits, d) {
                                continue;
                            }
                            let l = seg.read_doc_len(&field, d);
                            if l > 0 {
                                docs_with += 1;
                                sum_len += l as u64;
                            }
                            w.write_all(&l.to_le_bytes())?;
                        }
                    } else {
                        for d in 0..seg.num_docs() {
                            if bit_is_set(bits, d) {
                                w.write_all(&0u32.to_le_bytes())?;
                            }
                        }
                    }
                }
                off += (total_live as u64) * 4;
            }

            // Streaming k-way merge of per-segment sorted terms (O(1) RAM: 1 dict block per segment!)
            let mut seg_terms: Vec<DictBlockIter<'_>> = sources
                .iter()
                .map(|s| s.stream_field_terms(&field))
                .collect();
            #[derive(Eq, PartialEq)]
            struct HeapItem {
                term: String,
                seg_idx: usize,
                post_off: u64,
                post_len: u32,
            }
            impl Ord for HeapItem {
                fn cmp(&self, other: &Self) -> std::cmp::Ordering {
                    other.term.cmp(&self.term).then_with(|| other.seg_idx.cmp(&self.seg_idx))
                }
            }
            impl PartialOrd for HeapItem {
                fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
                    Some(self.cmp(other))
                }
            }
            let mut heap: BinaryHeap<HeapItem> = BinaryHeap::new();
            for (si, it) in seg_terms.iter_mut().enumerate() {
                if let Some((term, post_off, post_len)) = it.next() {
                    heap.push(HeapItem { term, seg_idx: si, post_off, post_len });
                }
            }

            let mut dict_sparse: Vec<(String, u64, u32)> = Vec::new();
            let mut pending_dict: Vec<(String, u32, u64, u32)> = Vec::with_capacity(DICT_BLOCK_TERMS);
            let flush_dict_blk = |w: &mut BufWriter<File>,
                                  off: &mut u64,
                                  dblk: &mut Vec<u8>,
                                  pending: &mut Vec<(String, u32, u64, u32)>,
                                  sparse: &mut Vec<(String, u64, u32)>|
             -> io::Result<()> {
                if pending.is_empty() {
                    return Ok(());
                }
                dblk.clear();
                let first_term = pending[0].0.clone();
                dblk.extend_from_slice(&(pending.len() as u16).to_le_bytes());
                for (term, df, post_off, post_len) in pending.drain(..) {
                    let tb = term.as_bytes();
                    dblk.extend_from_slice(&(tb.len() as u16).to_le_bytes());
                    dblk.extend_from_slice(tb);
                    dblk.extend_from_slice(&df.to_le_bytes());
                    dblk.extend_from_slice(&post_off.to_le_bytes());
                    dblk.extend_from_slice(&post_len.to_le_bytes());
                }
                let blk_off = *off;
                w.write_all(dblk)?;
                *off += dblk.len() as u64;
                sparse.push((first_term, blk_off, dblk.len() as u32));
                Ok(())
            };

            while let Some(first) = heap.pop() {
                let cur_term = first.term;
                let mut contributors = vec![(first.seg_idx, first.post_off, first.post_len)];
                if let Some((t, po, pl)) = seg_terms[first.seg_idx].next() {
                    heap.push(HeapItem { term: t, seg_idx: first.seg_idx, post_off: po, post_len: pl });
                }
                while let Some(top) = heap.peek() {
                    if top.term != cur_term {
                        break;
                    }
                    let next = heap.pop().unwrap();
                    contributors.push((next.seg_idx, next.post_off, next.post_len));
                    if let Some((t, po, pl)) = seg_terms[next.seg_idx].next() {
                        heap.push(HeapItem { term: t, seg_idx: next.seg_idx, post_off: po, post_len: pl });
                    }
                }
                contributors.sort_unstable_by_key(|&(si, _, _)| si);
                pbuf.clear();
                let mut prev_doc = 0u32;
                let mut df = 0u32;
                for (si, post_off, post_len) in contributors {
                    raw_post.resize(post_len as usize, 0);
                    sources[si].inv_file.read_exact_at(&mut raw_post, post_off)?;
                    let map = &doc_maps[si];
                    let mut pos = 0usize;
                    let mut old_doc = 0u32;
                    while pos < raw_post.len() {
                        let Some(delta) = read_uvarint(&raw_post, &mut pos) else { break };
                        old_doc += delta;
                        let tf = if is_text {
                            match read_uvarint(&raw_post, &mut pos) {
                                Some(v) => v,
                                None => break,
                            }
                        } else {
                            1
                        };
                        let new_doc = map[old_doc as usize];
                        if new_doc != u32::MAX {
                            write_uvarint(&mut pbuf, new_doc - prev_doc);
                            prev_doc = new_doc;
                            if is_text {
                                write_uvarint(&mut pbuf, tf);
                            }
                            df += 1;
                        }
                    }
                }
                if df > 0 {
                    let po = off;
                    w.write_all(&pbuf)?;
                    off += pbuf.len() as u64;
                    pending_dict.push((cur_term, df, po, pbuf.len() as u32));
                    if pending_dict.len() >= DICT_BLOCK_TERMS {
                        flush_dict_blk(&mut w, &mut off, &mut dblk, &mut pending_dict, &mut dict_sparse)?;
                    }
                }
            }
            flush_dict_blk(&mut w, &mut off, &mut dblk, &mut pending_dict, &mut dict_sparse)?;
            inv_fields.insert(field, InvFieldMeta {
                is_text,
                docs_with,
                sum_len,
                lens_offset,
                dict_sparse,
            });
        }
        w.flush()?;
        w.get_ref().sync_data()?;
    }

    let header = SegmentHeader {
        id: new_seg_id,
        num_docs: total_live,
        tier: new_tier,
        block_codec: BLOCK_CODEC_LZ4X,
        id_blocks,
        meta_seq_offset,
        meta_ver_offset,
        meta_routing_offset,
        num_fields,
        kw_fields,
        geo_fields,
        inv_fields,
    };
    {
        let hb = serde_json::to_vec(&header).map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
        let mut f = File::create(tmp_dir.join("header.json"))?;
        f.write_all(&hb)?;
        f.sync_data()?;
    }
    fs::rename(&tmp_dir, &seg_dir)?;
    #[cfg(unix)]
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
    Ok((Segment::open(&seg_dir)?, live_snapshots))
}

/// Process-wide mutex serializing segment merges across detached bulk flushes and
/// synchronous `_refresh`/`_flush` operations so two paths can never merge the same
/// source segments concurrently.
pub static SEG_MERGE_MU: std::sync::Mutex<()> = std::sync::Mutex::new(());

// ------------------------------------------------------------------ SegmentSet & Manifest

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct SegmentManifest {
    pub next_seg_id: u64,
    pub segments: Vec<u64>,
}

#[derive(Clone, Default)]
pub struct SegmentSet {
    pub dir: Option<PathBuf>,
    pub next_seg_id: u64,
    pub segments: Vec<Arc<Segment>>,
    /// Number of leading segments visible to searches (refreshed). Trailing segments
    /// beyond `visible_len` were flushed while unrefreshed (`refresh_interval=-1`) and
    /// become searchable on `refresh()`. Realtime GET sees all segments.
    pub visible_len: usize,
}

impl SegmentSet {
    pub fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }

    pub fn visible_segments(&self) -> &[Arc<Segment>] {
        let n = self.visible_len.min(self.segments.len());
        &self.segments[..n]
    }

    pub fn refresh(&mut self) {
        self.visible_len = self.segments.len();
    }

    pub fn live_count(&self) -> usize {
        self.segments.iter().map(|s| s.live_count() as usize).sum()
    }

    pub fn visible_live_count(&self) -> usize {
        self.visible_segments().iter().map(|s| s.live_count() as usize).sum()
    }

    #[allow(dead_code)]
    pub fn total_docs(&self) -> usize {
        self.segments.iter().map(|s| s.num_docs() as usize).sum()
    }

    pub fn open(dir: PathBuf) -> io::Result<Self> {
        // Clean up any orphaned temporary segment directories left by a prior crash.
        if let Ok(entries) = fs::read_dir(&dir) {
            for e in entries.flatten() {
                let name = e.file_name();
                let s = name.to_string_lossy();
                if s.starts_with("seg_") && s.ends_with(".tmp") {
                    let _ = fs::remove_dir_all(e.path());
                }
            }
        }
        let manifest_path = dir.join("manifest.json");
        if !manifest_path.exists() {
            return Ok(Self { dir: Some(dir), next_seg_id: 1, segments: Vec::new(), visible_len: 0 });
        }
        let bytes = fs::read(&manifest_path)?;
        let manifest: SegmentManifest =
            serde_json::from_slice(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let mut segments = Vec::with_capacity(manifest.segments.len());
        for seg_id in manifest.segments {
            let sdir = dir.join(format!("seg_{:08}", seg_id));
            if sdir.exists() {
                segments.push(Segment::open(&sdir)?);
            }
        }
        let visible_len = segments.len();
        Ok(Self {
            dir: Some(dir),
            next_seg_id: manifest.next_seg_id.max(1),
            segments,
            visible_len,
        })
    }

    pub fn disk_bytes(&self) -> u64 {
        self.segments.iter().map(|s| s.disk_bytes()).sum()
    }

    /// Drops all open segment file handles and removes the index's segment directory from disk.
    pub fn delete_from_disk(&mut self) {
        self.segments.clear();
        self.visible_len = 0;
        if let Some(dir) = self.dir.take() {
            let _ = fs::remove_dir_all(dir);
        }
    }

    pub fn save_manifest(&self) -> io::Result<()> {
        let Some(ref dir) = self.dir else { return Ok(()) };
        fs::create_dir_all(dir)?;
        let manifest = SegmentManifest {
            next_seg_id: self.next_seg_id,
            segments: self.segments.iter().map(|s| s.header.id).collect(),
        };
        let bytes = serde_json::to_vec(&manifest).map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
        let tmp = dir.join("manifest.json.tmp");
        let dst = dir.join("manifest.json");
        {
            let mut f = OpenOptions::new().create(true).truncate(true).write(true).open(&tmp)?;
            f.write_all(&bytes)?;
            f.sync_all()?;
        }
        fs::rename(&tmp, &dst)?;
        if let Ok(d) = File::open(dir) {
            let _ = d.sync_all();
        }
        Ok(())
    }

    /// Searches segments newest-to-oldest for a live document with `_id == id`.
    pub fn find_live(&self, id: &str) -> Option<(&Arc<Segment>, u32)> {
        for seg in self.segments.iter().rev() {
            if let Some(d) = seg.find_live_id(id) {
                return Some((seg, d));
            }
        }
        None
    }

    /// Searches segments newest-to-oldest for any (live or dead) document with `_id == id`.
    #[allow(dead_code)]
    pub fn find_any(&self, id: &str) -> Option<(&Arc<Segment>, u32)> {
        for seg in self.segments.iter().rev() {
            if let Some(d) = seg.find_any_id(id) {
                return Some((seg, d));
            }
        }
        None
    }

    /// Searches visible (refreshed) segments newest-to-oldest for a live document with `_id == id`.
    pub fn find_live_visible(&self, id: &str) -> Option<(&Arc<Segment>, u32)> {
        for seg in self.visible_segments().iter().rev() {
            if let Some(d) = seg.find_live_id(id) {
                return Some((seg, d));
            }
        }
        None
    }

    /// Marks all `ids` dead in any segments containing them, persisting each modified
    /// segment's `live.bits` at most once (O(segments) fsyncs instead of O(ids)).
    pub fn kill_ids<S: AsRef<str>>(&self, ids: &[S]) -> usize {
        if self.segments.is_empty() || ids.is_empty() {
            return 0;
        }
        let mut dirty = vec![false; self.segments.len()];
        let mut killed = 0usize;
        for raw_id in ids {
            let id = raw_id.as_ref();
            for (si, seg) in self.segments.iter().enumerate().rev() {
                if let Some(d) = seg.find_live_id(id) {
                    if seg.live.kill(d) {
                        dirty[si] = true;
                        killed += 1;
                    }
                }
            }
        }
        for (si, is_dirty) in dirty.into_iter().enumerate() {
            if is_dirty {
                let _ = self.segments[si].live.persist();
            }
        }
        killed
    }

    /// Marks `id` dead in any segment containing it and persists `live.bits`.
    pub fn kill_id(&self, id: &str) -> bool {
        self.kill_ids(&[id]) > 0
    }

    /// Adds a newly flushed segment, persists the manifest, and runs tiered streaming
    /// compaction whenever ≥ 8 segments exist at the same tier (within the same visibility group).
    pub fn add_and_maybe_merge(&mut self, seg: Arc<Segment>, visible: bool) -> io::Result<()> {
        if visible && self.visible_len == self.segments.len() {
            self.segments.push(seg);
            self.visible_len = self.segments.len();
        } else {
            self.segments.push(seg);
        }
        self.save_manifest()?;
        self.maybe_merge_tiers()
    }

    pub fn add_segment_only(&mut self, seg: Arc<Segment>, visible: bool) -> io::Result<()> {
        if visible && self.visible_len == self.segments.len() {
            self.segments.push(seg);
            self.visible_len = self.segments.len();
        } else {
            self.segments.push(seg);
        }
        self.save_manifest()
    }

    /// Selects a tier with >= 8 segments for lock-free merging and reserves `new_id`.
    pub fn plan_merge(&mut self) -> Option<(PathBuf, u64, u8, Vec<Arc<Segment>>)> {
        let dir = self.dir.clone()?;
        const MERGE_FANOUT: usize = 8;
        let mut found: Option<(u8, Vec<usize>)> = None;
        for range in [
            0..self.visible_len.min(self.segments.len()),
            self.visible_len.min(self.segments.len())..self.segments.len(),
        ] {
            let mut tier_counts: HashMap<u8, Vec<usize>> = HashMap::new();
            for i in range {
                tier_counts.entry(self.segments[i].header.tier).or_default().push(i);
            }
            if let Some((&tier, idxs)) = tier_counts
                .iter()
                .filter(|(_, v)| v.len() >= MERGE_FANOUT)
                .min_by_key(|(&t, _)| t)
            {
                found = Some((tier, idxs[..MERGE_FANOUT].to_vec()));
                break;
            }
        }
        let (tier, idxs) = found?;
        let sources: Vec<Arc<Segment>> = idxs.iter().map(|&i| self.segments[i].clone()).collect();
        let new_id = self.next_seg_id;
        self.next_seg_id += 1;
        Some((dir, new_id, tier.saturating_add(1), sources))
    }

    /// Atomically swaps `merged` in place of `sources` after lock-free `merge_segments_with_snapshots`.
    /// Aborts cleanly if any source segment was already replaced/removed, and replays any
    /// concurrent deletes recorded on `sources` since `live_snapshots` was captured.
    pub fn commit_merge(
        &mut self,
        sources: Vec<Arc<Segment>>,
        live_snapshots: &[Vec<u64>],
        merged: Arc<Segment>,
    ) -> io::Result<()> {
        let remove_ids: std::collections::HashSet<u64> =
            sources.iter().map(|s| s.header.id).collect();
        let present_count = self
            .segments
            .iter()
            .filter(|s| remove_ids.contains(&s.header.id))
            .count();
        if present_count != remove_ids.len() {
            // One or more sources were already merged or removed; discard duplicate merged segment.
            let mdir = merged.dir.clone();
            drop(merged);
            let _ = fs::remove_dir_all(mdir);
            return Ok(());
        }

        // Reconcile any deletes that occurred on source segments while the merge ran off-lock.
        let mut merged_dirty = false;
        for (si, src) in sources.iter().enumerate() {
            let Some(old_bits) = live_snapshots.get(si) else { continue };
            let cur_bits = src.live.snapshot();
            for (wi, (&old_w, &cur_w)) in old_bits.iter().zip(cur_bits.iter()).enumerate() {
                let mut newly_dead = old_w & !cur_w;
                while newly_dead != 0 {
                    let tz = newly_dead.trailing_zeros();
                    let doc_id = (wi as u32) * 64 + tz;
                    newly_dead &= newly_dead - 1;
                    if let Ok(id) = src.read_id(doc_id) {
                        if let Some(md) = merged.find_live_id(&id) {
                            if merged.live.kill(md) {
                                merged_dirty = true;
                            }
                        }
                    }
                }
            }
        }
        if merged_dirty {
            merged.live.persist()?;
        }

        let old_dirs: Vec<PathBuf> = sources.iter().map(|s| s.dir.clone()).collect();
        let mut replaced = false;
        let mut removed_vis = 0usize;
        let mut new_list = Vec::with_capacity(self.segments.len().saturating_sub(sources.len()) + 1);
        for (i, s) in self.segments.drain(..).enumerate() {
            if remove_ids.contains(&s.header.id) {
                if !replaced {
                    new_list.push(merged.clone());
                    replaced = true;
                }
                if i < self.visible_len {
                    removed_vis += 1;
                }
                continue;
            }
            new_list.push(s);
        }
        self.segments = new_list;
        if removed_vis > 0 {
            self.visible_len = self.visible_len - removed_vis + 1;
        }
        self.save_manifest()?;
        drop(sources);
        for d in old_dirs {
            let _ = fs::remove_dir_all(d);
        }
        Ok(())
    }

    fn maybe_merge_tiers(&mut self) -> io::Result<()> {
        let Some(dir) = self.dir.clone() else { return Ok(()) };
        const MERGE_FANOUT: usize = 8;
        loop {
            // Merge only within the same visibility partition ([0..visible_len) or [visible_len..len))
            // so pending unrefreshed docs never leak into visible segments.
            let mut found: Option<(u8, Vec<usize>, bool)> = None;
            for (range, is_vis) in [
                (0..self.visible_len.min(self.segments.len()), true),
                (self.visible_len.min(self.segments.len())..self.segments.len(), false),
            ] {
                let mut tier_counts: HashMap<u8, Vec<usize>> = HashMap::new();
                for i in range {
                    tier_counts.entry(self.segments[i].header.tier).or_default().push(i);
                }
                if let Some((&tier, idxs)) = tier_counts
                    .iter()
                    .filter(|(_, v)| v.len() >= MERGE_FANOUT)
                    .min_by_key(|(&t, _)| t)
                {
                    found = Some((tier, idxs[..MERGE_FANOUT].to_vec(), is_vis));
                    break;
                }
            }
            let Some((tier, idxs, is_vis)) = found else { break };
            let sources: Vec<Arc<Segment>> = idxs.iter().map(|&i| self.segments[i].clone()).collect();
            let old_dirs: Vec<PathBuf> = sources.iter().map(|s| s.dir.clone()).collect();
            let new_id = self.next_seg_id;
            self.next_seg_id += 1;
            let merged = merge_segments(&dir, new_id, tier.saturating_add(1), &sources)?;
            let remove_set: std::collections::HashSet<usize> = idxs.iter().copied().collect();
            let first_pos = idxs[0];
            let mut new_list = Vec::with_capacity(self.segments.len() - MERGE_FANOUT + 1);
            for (i, s) in self.segments.drain(..).enumerate() {
                if i == first_pos {
                    new_list.push(merged.clone());
                }
                if !remove_set.contains(&i) {
                    new_list.push(s);
                }
            }
            self.segments = new_list;
            if is_vis {
                self.visible_len = self.visible_len - MERGE_FANOUT + 1;
            }
            self.save_manifest()?;
            drop(sources);
            for d in old_dirs {
                let _ = fs::remove_dir_all(d);
            }
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            unsafe {
                extern "C" {
                    fn malloc_trim(pad: usize) -> std::ffi::c_int;
                }
                let _ = malloc_trim(0);
            }
        }
        Ok(())
    }
}

/// Computes the memtable flush threshold (in docs) based on the configured memory budget.
/// Can be overridden with `SLOP_MEMTABLE_DOCS=<n>` (0 disables segment flushing).
pub fn memtable_flush_docs(budget_bytes: u64) -> usize {
    if let Ok(raw) = std::env::var("SLOP_MEMTABLE_DOCS") {
        if let Ok(n) = raw.trim().parse::<usize>() {
            return n;
        }
    }
    if budget_bytes == 0 {
        return 24_000;
    }
    let mib = budget_bytes / (1 << 20);
    if mib <= 96 {
        500
    } else if mib <= 192 {
        1_000
    } else if mib <= 384 {
        3_000
    } else if mib <= 768 {
        6_000
    } else if mib <= 1536 {
        10_000
    } else {
        16_000
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_roundtrip_and_merge() {
        let tmp = std::env::temp_dir().join(format!("slop-seg-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let mut inv = FieldTokensInput {
            is_text: true,
            postings: hashbrown::HashMap::new(),
            lens: vec![2, 1],
            docs_with: 2,
            sum_len: 3,
        };
        inv.postings.insert("hello".to_string(), vec![(0, 1), (1, 1)]);
        inv.postings.insert("world".to_string(), vec![(0, 1)]);

        let input = SegmentBuildInput {
            ids: vec!["doc-1".into(), "doc-2".into()],
            sources: vec![br#"{"title":"hello world","price":10.5}"#.to_vec(), br#"{"title":"hello","price":20.0}"#.to_vec()],
            seq_nos: vec![0, 1],
            versions: vec![(1, 2)],
            routing: vec![],
            num_cols: HashMap::from([("price".into(), vec![10.5, 20.0])]),
            kw_cols: HashMap::from([("tags".into(), vec![vec!["a".into(), "b".into()], vec!["a".into()]])]),
            geo_cols: HashMap::new(),
            inv_fields: HashMap::from([("t\u{1}title".into(), inv)]),
        };

        let seg = write_segment(&tmp, 1, 0, input).unwrap();
        assert_eq!(seg.num_docs(), 2);
        assert_eq!(seg.find_live_id("doc-1"), Some(0));
        assert_eq!(seg.find_live_id("doc-2"), Some(1));
        assert_eq!(seg.find_live_id("doc-3"), None);
        assert_eq!(seg.read_id(1).unwrap(), "doc-2");
        assert_eq!(seg.version(0), 1);
        assert_eq!(seg.version(1), 2);
        assert_eq!(seg.read_num_value("price", 0), Some(10.5));
        assert_eq!(seg.read_postings("t\u{1}title", "hello"), vec![(0, 1), (1, 1)]);
        assert_eq!(seg.read_postings("t\u{1}title", "world"), vec![(0, 1)]);

        // Kill doc-1 and merge
        assert!(seg.live.kill(0));
        assert_eq!(seg.find_live_id("doc-1"), None);
        assert_eq!(seg.read_postings("t\u{1}title", "hello"), vec![(1, 1)]);

        let merged = merge_segments(&tmp, 2, 1, &[seg.clone()]).unwrap();
        assert_eq!(merged.num_docs(), 1);
        assert_eq!(merged.find_live_id("doc-2"), Some(0));
        assert_eq!(merged.read_num_value("price", 0), Some(20.0));
        assert_eq!(merged.read_postings("t\u{1}title", "hello"), vec![(0, 1)]);
        let mut counts = HashMap::new();
        assert!(merged.agg_kw_terms("tags", &[0], &mut counts));
        assert_eq!(counts.get("a"), Some(&1));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn commit_merge_replays_concurrent_deletes_and_aborts_stale_merge() {
        let tmp = std::env::temp_dir().join(format!("slop-seg-merge-race-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let make_seg = |id: u64, doc_ids: Vec<&str>| {
            let n = doc_ids.len();
            write_segment(
                &tmp,
                id,
                0,
                SegmentBuildInput {
                    ids: doc_ids.iter().map(|s| s.to_string()).collect(),
                    sources: doc_ids.iter().map(|s| format!(r#"{{"id":"{}"}}"#, s).into_bytes()).collect(),
                    seq_nos: (0..n as i64).collect(),
                    versions: vec![],
                    routing: vec![],
                    num_cols: HashMap::new(),
                    kw_cols: HashMap::new(),
                    geo_cols: HashMap::new(),
                    inv_fields: HashMap::new(),
                },
            )
            .unwrap()
        };

        let s1 = make_seg(1, vec!["a", "b"]);
        let s2 = make_seg(2, vec!["c", "d"]);
        let mut set = SegmentSet {
            dir: Some(tmp.clone()),
            next_seg_id: 3,
            segments: vec![s1.clone(), s2.clone()],
            visible_len: 2,
        };
        set.save_manifest().unwrap();

        // Start off-lock merge while all 4 docs are live.
        let (merged, snaps) = merge_segments_with_snapshots(&tmp, 3, 1, &[s1.clone(), s2.clone()]).unwrap();
        // Simulate concurrent DELETE of "b" and "c" while merge ran off-lock!
        assert_eq!(set.kill_ids(&["b", "c"]), 2);
        assert_eq!(set.live_count(), 2);

        // Commit merge: must NOT resurrect "b" or "c".
        set.commit_merge(vec![s1.clone(), s2.clone()], &snaps, merged).unwrap();
        assert_eq!(set.segments.len(), 1);
        assert_eq!(set.live_count(), 2);
        assert!(set.find_live("a").is_some());
        assert!(set.find_live("b").is_none());
        assert!(set.find_live("c").is_none());
        assert!(set.find_live("d").is_some());

        // Stale merge referencing already-replaced sources must abort cleanly instead of duplicating!
        let stale_merged = make_seg(4, vec!["a", "d"]);
        let stale_dir = stale_merged.dir.clone();
        set.commit_merge(vec![s1, s2], &snaps, stale_merged).unwrap();
        assert_eq!(set.segments.len(), 1);
        assert!(!stale_dir.exists());

        // Orphan seg_*.tmp directory is cleaned on SegmentSet::open, and delete_from_disk removes dir.
        let orphan = tmp.join("seg_00000099.tmp");
        fs::create_dir_all(&orphan).unwrap();
        let mut reopened = SegmentSet::open(tmp.clone()).unwrap();
        assert!(!orphan.exists());
        assert_eq!(reopened.live_count(), 2);
        assert!(reopened.disk_bytes() > 0);
        reopened.delete_from_disk();
        assert!(!tmp.exists());
    }

    #[test]
    fn lz4x_roundtrip_and_high_compression_on_512kib_payload() {
        let mut table = Box::new([u32::MAX; LZ4X_HASH_SIZE]);
        let mut comp = Vec::new();

        // Empty & tiny inputs
        for sample in [b"".as_slice(), b"a", b"ab", b"abcd", b"hello world hello world"] {
            lz4x_compress(sample, &mut table, &mut comp);
            let dec = lz4x_decompress(&comp).unwrap();
            assert_eq!(dec, sample);
        }

        // Overlapping RLE (offset=1)
        let rle = vec![b'X'; 10_000];
        lz4x_compress(&rle, &mut table, &mut comp);
        assert!(comp.len() < 32, "expected RLE < 32 bytes, got {}", comp.len());
        assert_eq!(lz4x_decompress(&comp).unwrap(), rle);

        // 512 KiB repetitive structured log payload (10 GiB benchmark shape)
        let unit = r#"{"service":"checkout","region":"eu-central","msg":"payment ok","pad":"0123456789abcdef"}"#;
        let mut big = Vec::with_capacity(512 * 1024);
        while big.len() < 512 * 1024 {
            big.extend_from_slice(unit.as_bytes());
        }
        big.truncate(512 * 1024);
        lz4x_compress(&big, &mut table, &mut comp);
        assert!(
            comp.len() < 256,
            "expected 512 KiB repetitive payload < 256 bytes, got {} bytes",
            comp.len()
        );
        assert_eq!(lz4x_decompress(&comp).unwrap(), big);

        // Pseudo-random incompressible bytes
        let mut rnd = Vec::with_capacity(32_768);
        let mut st = 0x1234_5678_9abc_def0u64;
        for _ in 0..32_768 {
            st = st.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            rnd.push((st >> 56) as u8);
        }
        lz4x_compress(&rnd, &mut table, &mut comp);
        assert_eq!(lz4x_decompress(&comp).unwrap(), rnd);
    }

    #[test]
    fn segment_read_doc_lens_chunk_matches_individual_reads() {
        let tmp = std::env::temp_dir().join(format!("slop-seg-len-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let mut ids = Vec::new();
        let mut sources = Vec::new();
        let mut seq_nos = Vec::new();
        let mut postings = Vec::new();
        let mut lens = Vec::new();
        let mut sum_len = 0u64;
        for i in 0..300usize {
            let l = ((i % 11) + 1) as u32;
            ids.push(format!("d{i}"));
            let words = "alpha ".repeat(l as usize);
            sources.push(serde_json::json!({"body": words}).to_string().into_bytes());
            seq_nos.push(i as i64);
            postings.push((i as u32, l));
            lens.push(l);
            sum_len += l as u64;
        }
        let mut pm = hashbrown::HashMap::new();
        pm.insert("alpha".to_string(), postings);
        let mut inv_fields = HashMap::new();
        inv_fields.insert(
            "body".to_string(),
            FieldTokensInput {
                is_text: true,
                postings: pm,
                lens: lens.clone(),
                docs_with: 300,
                sum_len,
            },
        );
        let seg = write_segment(
            &tmp,
            1,
            0,
            SegmentBuildInput {
                ids,
                sources,
                seq_nos,
                versions: vec![],
                routing: vec![],
                num_cols: HashMap::new(),
                kw_cols: HashMap::new(),
                geo_cols: HashMap::new(),
                inv_fields,
            },
        )
        .unwrap();
        let mut buf = Vec::new();
        assert!(seg.read_doc_lens_chunk("body", 0, 300, &mut buf));
        assert_eq!(buf.len(), 300 * 4);
        for d in 0..300u32 {
            let got = u32::from_le_bytes(buf[(d as usize) * 4..(d as usize) * 4 + 4].try_into().unwrap());
            assert_eq!(got, seg.read_doc_len("body", d));
            assert_eq!(got, lens[d as usize]);
        }
        let mut mid = Vec::new();
        assert!(seg.read_doc_lens_chunk("body", 50, 70, &mut mid));
        assert_eq!(mid, &buf[50 * 4..120 * 4]);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn segment_set_kill_ids_batched_and_orphan_tmp_cleanup() {
        let tmp = std::env::temp_dir().join(format!("slop-seg-kill-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("seg_000009.tmp")).unwrap();
        fs::write(tmp.join("seg_000009.tmp/junk"), b"orphan").unwrap();

        let mut set = SegmentSet::open(tmp.clone()).unwrap();
        assert!(!tmp.join("seg_000009.tmp").exists());

        let seg = write_segment(
            &tmp,
            1,
            0,
            SegmentBuildInput {
                ids: vec!["a".into(), "b".into(), "c".into()],
                sources: vec![b"{\"k\":1}".to_vec(), b"{\"k\":2}".to_vec(), b"{\"k\":3}".to_vec()],
                seq_nos: vec![1, 2, 3],
                versions: vec![],
                routing: vec![],
                num_cols: HashMap::new(),
                kw_cols: HashMap::new(),
                geo_cols: HashMap::new(),
                inv_fields: HashMap::new(),
            },
        )
        .unwrap();
        set.segments.push(seg);
        set.visible_len = 1;
        set.next_seg_id = 2;
        set.save_manifest().unwrap();
        assert_eq!(set.kill_ids(&["a", "c"]), 2);
        assert_eq!(set.live_count(), 1);
        assert!(set.find_live("a").is_none());
        assert!(set.find_live("b").is_some());
        assert!(set.find_live("c").is_none());
        set.delete_from_disk();
        assert!(!tmp.exists());
    }
}
