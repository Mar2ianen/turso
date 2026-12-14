//! Persistent block-major PBQ storage (experimental slice 1).
//!
//! File format v1 (all integers little-endian):
//! - Header (64 B): magic "PBQSTOR\0" (8 B), version u32 (=1),
//!   header_len u32 (=64), block_count u32, dims u32, rows u64,
//!   reserved zero bytes to 64 B.
//! - Block descriptors (44 B each) after the header: kind u32
//!   (0 = FP8 head, 1 = TQ-MSE), bits u32, coords u32, packed_len
//!   u32 (per-row packed bytes; FP8 head: = coords), seed u64,
//!   rotation u32 (0 = Dense, 1 = Hadamard), offset u64 (from file
//!   start), len u64.
//! - Sections, structure-of-arrays, one per block:
//!   * FP8 head: codes u8[rows*coords] || alpha f32[rows] ||
//!     shift f32[rows] || normsq f32[rows] (dequantized block
//!     norm^2; persistent size charges +12 B/row for head meta).
//!   * TQ-MSE: packed codes u8[rows*packed_len] || norms f32[rows].
//! - Footer (16 B): crc32 u32 (IEEE, over all preceding bytes),
//!   total_len u64 (whole file), end magic "PBQE" (4 B).
//!
//! Write protocol: build fully in memory, write a unique
//! `<path>.tmp-<pid>-<n>`, fsync file, rename over `<path>`,
//! fsync parent directory (errors propagated). A crash leaves
//! the old published file or an ignored tmp, never a torn file.
//! Open validates magic, version, layout bounds, section
//! arithmetic (incl. packed_len vs codec agreement and section
//! non-overlap) and CRC before any scan; corruption is an error,
//! never a panic or silent misread. File-backed opens read via
//! `pread` in bounded blocks/windows (no mmap faults; RSS is
//! O(block)); `from_bytes` keeps an owned buffer for tests.
//!
//! Scope boundary: standalone store file, not yet a Turso
//! B-tree/blob integration. Engine snapshot/WAL/MVCC semantics
//! are a later slice (T07 report); the layout maps 1:1 onto
//! future pages/blobs (block-major: stage-0 reads only the head
//! section, ~36.6 MB of the 408 B/row TQ3tail preset per query
//! over 261k rows, tails read only for the shortlist).

use crate::alloc::Vec;
use crate::io::{Buffer, Completion, File as IoFile, OpenFlags, IO};
use crate::sync::Arc;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use super::turboquant::{
    dot_mode, extract, fp8_dot, fp8_dot_int_prepared, prepare_int_query, DotMode, QjlKind,
    RotationKind, TurboQuantCodec, TurboQuantConfig, TurboQuantMode,
};

/// Newest format version written by this build. Reader also
/// accepts v1 (44-byte descriptors, whole-file CRC only).
pub const STORE_VERSION: u32 = 2;
pub const CODEC_VERSION: u32 = 1;
pub const CODEBOOK_VERSION: u32 = 1;
const MAGIC: [u8; 8] = *b"PBQSTOR\0";
const END_MAGIC: [u8; 4] = *b"PBQE";
const HEADER_LEN: usize = 64;
const FOOTER_LEN: usize = 16;
const DESC_LEN_V1: usize = 44;
const DESC_LEN_V2: usize = 56;
const KIND_FP8_HEAD: u32 = 0;
const KIND_TQ_MSE: u32 = 1;
const KIND_IDS: u32 = 2;
const BLOCKED_TOPK: usize = 8192;
const CUT0: usize = 2000;
const CUT1: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BlockKind {
    Fp8Head,
    TqMse,
    /// Explicit stable rowids (u64 LE per row); present only when
    /// the writer was given ids. Not counted in coord sums.
    Ids,
}

#[derive(Clone, Copy, Debug)]
pub struct BlockDesc {
    pub kind: BlockKind,
    pub bits: u32,
    pub coords: u32,
    pub packed_len: u32,
    pub seed: u64,
    pub rotation: u32,
    pub codec_version: u32,
    pub codebook_version: u32,
    pub section_crc: u32,
    pub offset: u64,
    pub len: u64,
}

#[derive(Debug)]
pub enum StoreError {
    Io(std::io::Error),
    BadMagic,
    BadEndMagic,
    UnsupportedVersion(u32),
    Truncated,
    CrcMismatch { stored: u32, computed: u32 },
    InvalidLayout(&'static str),
    UnsupportedBlock(u32),
    DimensionMismatch,
    NonFiniteInput,
    Cancelled,
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "blockwise store io: {e}"),
            Self::BadMagic => write!(f, "blockwise store bad magic"),
            Self::BadEndMagic => write!(f, "blockwise store bad end magic"),
            Self::UnsupportedVersion(v) => {
                write!(f, "blockwise store version {v} unsupported")
            }
            Self::Truncated => write!(f, "blockwise store truncated"),
            Self::CrcMismatch { stored, computed } => write!(
                f,
                "blockwise store crc mismatch stored={stored:#010x} computed={computed:#010x}"
            ),
            Self::InvalidLayout(m) => write!(f, "blockwise store invalid layout: {m}"),
            Self::UnsupportedBlock(k) => {
                write!(f, "blockwise store block kind {k} unsupported")
            }
            Self::Cancelled => write!(f, "blockwise store scan cancelled"),
            Self::DimensionMismatch => write!(f, "blockwise store dimension mismatch"),
            Self::NonFiniteInput => write!(f, "blockwise store query must be finite"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<std::io::Error> for StoreError {
    fn from(e: std::io::Error) -> Self {
        StoreError::Io(e)
    }
}

type StoreResult<T> = Result<T, StoreError>;

// CRC32 (IEEE 802.3), table-driven.
const CRC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xedb8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};

/// Incremental CRC32 (IEEE) state update; pair with `crc32_finish`.
fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    for &b in data {
        crc = CRC_TABLE[((crc ^ b as u32) & 0xff) as usize] ^ (crc >> 8);
    }
    crc
}

fn crc32_finish(crc: u32) -> u32 {
    crc ^ 0xffff_ffff
}

pub(crate) fn crc32(data: &[u8]) -> u32 {
    crc32_finish(crc32_update(0xffff_ffff, data))
}

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn get_u32(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]])
}
fn get_u64(data: &[u8], at: usize) -> u64 {
    u64::from_le_bytes([
        data[at],
        data[at + 1],
        data[at + 2],
        data[at + 3],
        data[at + 4],
        data[at + 5],
        data[at + 6],
        data[at + 7],
    ])
}
fn get_f32(data: &[u8], at: usize) -> f32 {
    f32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]])
}

fn rotation_kind(v: u32) -> StoreResult<RotationKind> {
    match v {
        0 => Ok(RotationKind::Dense),
        1 => Ok(RotationKind::Hadamard),
        _ => Err(StoreError::InvalidLayout("unknown rotation id")),
    }
}

fn codec_for(desc: &BlockDesc) -> StoreResult<TurboQuantCodec> {
    TurboQuantCodec::new(
        desc.coords as usize,
        TurboQuantConfig {
            bits: desc.bits as u8,
            mode: TurboQuantMode::Mse,
            seed: desc.seed,
            rotation: rotation_kind(desc.rotation)?,
            qjl: QjlKind::Gaussian,
        },
    )
    .map_err(|_| StoreError::InvalidLayout("codec construction failed"))
}

/// Row layout: (kind, bits, coords, seed, row_start).
fn layout(dims: usize, tail_bits: [u8; 3]) -> Vec<(u32, u32, u32, u64, usize)> {
    let mut out = Vec::new();
    let head = dims.min(128);
    out.push((KIND_FP8_HEAD, 8, head as u32, 0, 0));
    let mut at = head;
    let mut bi = 0usize;
    while at < dims {
        let cap = [128usize, 256, 256][bi.min(2)];
        let take = cap.min(dims - at);
        out.push((
            KIND_TQ_MSE,
            tail_bits[bi.min(2)] as u32,
            take as u32,
            1000 + (bi + 1) as u64,
            at,
        ));
        at += take;
        bi += 1;
    }
    out
}

/// Build and atomically publish a blockwise store. Returns total
/// file size in bytes.
pub fn write_blockwise(
    path: &Path,
    corpus: &[f32],
    dims: usize,
    tail_bits: [u8; 3],
) -> StoreResult<usize> {
    write_blockwise_with_ids(path, corpus, dims, tail_bits, None)
}

/// Like `write_blockwise`, but also stores explicit stable
/// rowids (`ids.len()` must equal the row count). Scans then
/// return rowids instead of positional indices. The published
/// file is an immutable generation: re-writing the same path
/// atomically replaces it, and already-open readers keep seeing
/// the old generation (rename over an open file handle).
pub fn write_blockwise_with_ids(
    path: &Path,
    corpus: &[f32],
    dims: usize,
    tail_bits: [u8; 3],
    ids: Option<&[u64]>,
) -> StoreResult<usize> {
    if dims == 0 || corpus.len() % dims != 0 {
        return Err(StoreError::DimensionMismatch);
    }
    let rows = corpus.len() / dims;
    let layout = layout(dims, tail_bits);
    let nblocks = layout.len();

    // Per-block builders.
    struct Builder {
        codes: Vec<u8>,
        meta_a: Vec<f32>, // head: alpha; tq: norms
        meta_b: Vec<f32>, // head: shift
        meta_c: Vec<f32>, // head: normsq
        packed_len: u32,
        codec: Option<TurboQuantCodec>,
    }
    let mut builders: Vec<Builder> = Vec::with_capacity(nblocks);
    for &(kind, bits, coords, seed, _) in &layout {
        if kind == KIND_FP8_HEAD {
            builders.push(Builder {
                codes: Vec::with_capacity(rows * coords as usize),
                meta_a: Vec::with_capacity(rows),
                meta_b: Vec::with_capacity(rows),
                meta_c: Vec::with_capacity(rows),
                packed_len: coords,
                codec: None,
            });
        } else {
            let desc = BlockDesc {
                kind: BlockKind::TqMse,
                bits,
                coords,
                packed_len: 0,
                seed,
                rotation: 1,
                codec_version: CODEC_VERSION,
                codebook_version: CODEBOOK_VERSION,
                section_crc: 0,
                offset: 0,
                len: 0,
            };
            let codec = codec_for(&desc)?;
            let pl = codec.packed_len();
            builders.push(Builder {
                codes: Vec::with_capacity(rows * pl),
                meta_a: Vec::with_capacity(rows),
                meta_b: Vec::new(),
                meta_c: Vec::new(),
                packed_len: pl as u32,
                codec: Some(codec),
            });
        }
    }

    for i in 0..rows {
        let row = &corpus[i * dims..(i + 1) * dims];
        for (bi, &(kind, _, coords, _, start)) in layout.iter().enumerate() {
            let seg = &row[start..start + coords as usize];
            let b = &mut builders[bi];
            if kind == KIND_FP8_HEAD {
                let (mut mn, mut mx) = (f32::INFINITY, f32::NEG_INFINITY);
                for &v in seg {
                    mn = mn.min(v);
                    mx = mx.max(v);
                }
                let alpha = if mx > mn { (mx - mn) / 255.0 } else { 0.0 };
                let mut nsq = 0.0f32;
                for &v in seg {
                    let qv = if alpha == 0.0 {
                        0u8
                    } else {
                        (((v - mn) / alpha + 0.5) as i32).clamp(0, 255) as u8
                    };
                    b.codes.push(qv);
                    let dv = alpha * qv as f32 + mn;
                    nsq += dv * dv;
                }
                b.meta_a.push(alpha);
                b.meta_b.push(mn);
                b.meta_c.push(nsq);
            } else {
                let codec = b.codec.as_ref().expect("tq builder has codec");
                let code = codec
                    .encode(seg)
                    .map_err(|_| StoreError::InvalidLayout("encode failed"))?;
                b.codes.extend_from_slice(&code.mse_packed);
                b.meta_a.push(code.norm);
            }
        }
    }

    // Assemble sections.
    let mut sections: Vec<Vec<u8>> = Vec::with_capacity(nblocks);
    for (bi, &(kind, _, _, _, _)) in layout.iter().enumerate() {
        let b = &builders[bi];
        let mut sec = Vec::with_capacity(
            b.codes.len() + 4 * (b.meta_a.len() + b.meta_b.len() + b.meta_c.len()),
        );
        sec.extend_from_slice(&b.codes);
        for v in &b.meta_a {
            sec.extend_from_slice(&v.to_le_bytes());
        }
        if kind == KIND_FP8_HEAD {
            for v in &b.meta_b {
                sec.extend_from_slice(&v.to_le_bytes());
            }
            for v in &b.meta_c {
                sec.extend_from_slice(&v.to_le_bytes());
            }
        }
        sections.push(sec);
    }

    // Optional rowids section (kind 2), appended last.
    if let Some(ids) = ids {
        if ids.len() != rows {
            return Err(StoreError::DimensionMismatch);
        }
        let mut sec = Vec::with_capacity(rows * 8);
        for id in ids {
            sec.extend_from_slice(&id.to_le_bytes());
        }
        sections.push(sec);
    }
    let nblocks = sections.len();
    // Offsets.
    let desc_bytes = nblocks * DESC_LEN_V2;
    let mut offsets: Vec<u64> = Vec::with_capacity(nblocks);
    let mut cur = (HEADER_LEN + desc_bytes) as u64;
    for sec in &sections {
        offsets.push(cur);
        cur += sec.len() as u64;
    }
    let total_len = cur + FOOTER_LEN as u64;

    let mut out: Vec<u8> = Vec::with_capacity(total_len as usize);
    out.extend_from_slice(&MAGIC);
    put_u32(&mut out, STORE_VERSION);
    put_u32(&mut out, HEADER_LEN as u32);
    put_u32(&mut out, sections.len() as u32);
    put_u32(&mut out, dims as u32);
    put_u64(&mut out, rows as u64);
    while out.len() < HEADER_LEN {
        out.push(0);
    }
    for (bi, &(kind, bits, coords, seed, _)) in layout.iter().enumerate() {
        put_u32(&mut out, kind);
        put_u32(&mut out, bits);
        put_u32(&mut out, coords);
        put_u32(&mut out, builders[bi].packed_len);
        put_u64(&mut out, seed);
        put_u32(&mut out, 1); // rotation: Hadamard
        put_u32(&mut out, CODEC_VERSION);
        put_u32(&mut out, CODEBOOK_VERSION);
        put_u32(&mut out, crc32(&sections[bi]));
        put_u64(&mut out, offsets[bi]);
        put_u64(&mut out, sections[bi].len() as u64);
    }
    if ids.is_some() {
        let bi = sections.len() - 1;
        put_u32(&mut out, KIND_IDS);
        put_u32(&mut out, 64); // bits sentinel: u64 rowids
        put_u32(&mut out, 8); // coords sentinel: 8 bytes per id
        put_u32(&mut out, 8); // packed_len sentinel
        put_u64(&mut out, 0); // seed unused
        put_u32(&mut out, 0); // rotation unused
        put_u32(&mut out, CODEC_VERSION);
        put_u32(&mut out, CODEBOOK_VERSION);
        put_u32(&mut out, crc32(&sections[bi]));
        put_u64(&mut out, offsets[bi]);
        put_u64(&mut out, sections[bi].len() as u64);
    }
    for sec in &sections {
        out.extend_from_slice(sec);
    }
    let crc = crc32(&out);
    put_u32(&mut out, crc);
    put_u64(&mut out, total_len);
    out.extend_from_slice(&END_MAGIC);
    debug_assert_eq!(out.len() as u64, total_len);

    // Atomic publish: unique tmp + fsync + rename + dir fsync.
    // The tmp name carries pid + a process counter so concurrent
    // writers to the same path never share a temp file.
    use std::sync::atomic::{AtomicU64, Ordering};
    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut tmp_os = path.as_os_str().to_os_string();
    tmp_os.push(format!(".tmp-{}-{n}", std::process::id()));
    let tmp_path = std::path::PathBuf::from(&tmp_os);
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp_path)?;
        f.write_all(&out)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp_path, path)?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            // Propagate: a failed dir fsync means the rename may not
            // be durable — silently ignoring it would fake durability.
            let dir = std::fs::File::open(parent)?;
            dir.sync_all()?;
        }
    }
    Ok(out.len())
}

/// Backing storage: owned buffer (`from_bytes`, tests, non-unix
/// fallback) or a plain file read via `pread` (unix). Reads are
/// batched/streamed by the scanner (8192-row blocks, 32 KiB tail
/// windows) with bounded buffers — RSS stays O(block), never
/// O(corpus) or O(file). Cold scans are device-bandwidth bound
/// (measured: HDD ~62 MB/s sequential; mmap fault-driven scans
/// measured no better cold and bounded RSS matters more).
enum Storage {
    Memory(Vec<u8>),
    #[cfg(unix)]
    File(std::fs::File),
    /// Pager-IO backed file: reads go through the async
    /// `core::io` completion machinery (batchable, cancellable)
    /// instead of synchronous `pread`. The `Arc<dyn File>`
    /// pins the opened generation exactly like an open fd:
    /// a later atomic rename over the path does not affect us.
    AsyncFile {
        io: Arc<dyn IO>,
        file: Arc<dyn IoFile>,
    },
}

fn limbo_to_store(e: crate::LimboError) -> StoreError {
    StoreError::Io(std::io::Error::other(e.to_string()))
}

impl Storage {
    fn len(&self) -> StoreResult<usize> {
        match self {
            Storage::Memory(v) => Ok(v.len()),
            #[cfg(unix)]
            Storage::File(f) => Ok(f.metadata()?.len() as usize),
            Storage::AsyncFile { file, .. } => Ok(file.size().map_err(limbo_to_store)? as usize),
        }
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> StoreResult<()> {
        self.read_at_batch(&mut [(offset, buf)])
    }

    /// Batched reads: all requests are submitted before any
    /// wait on the async backend (one completion drain), while
    /// memory/std-file backends serve them inline. Buffers are
    /// caller-owned slices (bounded by the scanner's block
    /// sizes); the async path adds one temporary buffer per
    /// request of the same bounded size.
    fn read_at_batch(&self, reqs: &mut [(u64, &mut [u8])]) -> StoreResult<()> {
        let lens: Vec<(u64, usize)> = reqs.iter().map(|(o, b)| (*o, b.len())).collect();
        let batch = self.submit_batch(&lens)?;
        self.wait_batch(&batch)?;
        let mut dests: Vec<&mut [u8]> = reqs.iter_mut().map(|(_, b)| &mut **b).collect();
        self.harvest_batch(&batch, &mut dests)
    }

    /// Submit a batch of reads without waiting (async backend)
    /// or inline (memory/std-file). The returned handle is
    /// polled via `arc_first_unfinished`-style helpers so
    /// callers (AsyncScan) can yield to the executor instead
    /// of blocking in `wait_for_completion`.
    fn submit_batch(&self, reqs: &[(u64, usize)]) -> StoreResult<BatchIo> {
        match self {
            Storage::Memory(v) => {
                let mut bufs = Vec::with_capacity(reqs.len());
                for (offset, len) in reqs {
                    let start = *offset as usize;
                    let end = start.checked_add(*len).ok_or(StoreError::Truncated)?;
                    if end > v.len() {
                        return Err(StoreError::Truncated);
                    }
                    bufs.push(Arc::new(Buffer::new(v[start..end].to_vec())));
                }
                Ok(BatchIo::inline(bufs, reqs))
            }
            #[cfg(unix)]
            Storage::File(f) => {
                use std::os::unix::fs::FileExt;
                let mut bufs = Vec::with_capacity(reqs.len());
                for (offset, len) in reqs {
                    let mut data = vec![0u8; *len];
                    f.read_exact_at(&mut data, *offset).map_err(|e| {
                        if e.kind() == std::io::ErrorKind::UnexpectedEof {
                            StoreError::Truncated
                        } else {
                            StoreError::Io(e)
                        }
                    })?;
                    bufs.push(Arc::new(Buffer::new(data)));
                }
                Ok(BatchIo::inline(bufs, reqs))
            }
            Storage::AsyncFile { io, file } => {
                let mut bufs = Vec::with_capacity(reqs.len());
                let mut got = Vec::with_capacity(reqs.len());
                let mut completions = Vec::with_capacity(reqs.len());
                for (offset, len) in reqs {
                    // Not zeroed: got==len validation gates the
                    // harvest copy (see read_at_batch history).
                    let tmp = Arc::new(Buffer::new_temporary(*len));
                    let got_one = Arc::new(AtomicI32::new(-1));
                    let got_cb = got_one.clone();
                    let c = Completion::new_read(tmp.clone(), move |res| {
                        if let Ok((_, n)) = res {
                            got_cb.store(n, Ordering::SeqCst);
                        }
                        None
                    });
                    match file.pread(*offset, c) {
                        Ok(c) => {
                            bufs.push(tmp);
                            got.push(got_one);
                            completions.push(c);
                        }
                        Err(e) => {
                            let _ = io.cancel(&completions);
                            let _ = io.drain_completions(&completions);
                            return Err(limbo_to_store(e));
                        }
                    }
                }
                Ok(BatchIo {
                    bufs,
                    got,
                    completions,
                    lens: reqs.iter().map(|(_, l)| *l).collect(),
                })
            }
        }
    }

    fn batch_first_unfinished(&self, b: &BatchIo) -> Option<Completion> {
        b.completions.iter().find(|c| !c.finished()).cloned()
    }

    fn harvest_batch(&self, b: &BatchIo, dests: &mut [&mut [u8]]) -> StoreResult<()> {
        if dests.len() != b.bufs.len() {
            return Err(StoreError::InvalidLayout("batch harvest arity"));
        }
        for (i, dest) in dests.iter_mut().enumerate() {
            if dest.len() != b.lens[i] {
                return Err(StoreError::InvalidLayout("batch harvest length"));
            }
            if b.got[i].load(Ordering::SeqCst) != b.lens[i] as i32 {
                return Err(StoreError::Truncated);
            }
            dest.copy_from_slice(b.bufs[i].as_slice());
        }
        Ok(())
    }

    /// Blocking wait (sync wrappers/tests). AsyncScan's
    /// non-blocking path polls `batch_first_unfinished`
    /// instead and yields the completion to the executor.
    fn wait_batch(&self, b: &BatchIo) -> StoreResult<()> {
        if let Storage::AsyncFile { io, .. } = self {
            for c in &b.completions {
                io.wait_for_completion(c.clone()).map_err(limbo_to_store)?;
            }
        }
        Ok(())
    }

    fn cancel_batch(&self, b: &BatchIo) {
        if let Storage::AsyncFile { io, .. } = self {
            let _ = io.cancel(&b.completions);
        }
    }

    fn wait_completion(&self, c: Completion) -> StoreResult<()> {
        if let Storage::AsyncFile { io, .. } = self {
            io.wait_for_completion(c).map_err(limbo_to_store)?;
        }
        Ok(())
    }

    fn submit_arc(&self, offset: u64, len: usize) -> StoreResult<ArcSubmit> {
        match self {
            Storage::Memory(v) => {
                let start = offset as usize;
                let end = start.checked_add(len).ok_or(StoreError::Truncated)?;
                if end > v.len() {
                    return Err(StoreError::Truncated);
                }
                Ok(ArcSubmit::Ready(Arc::new(Buffer::new(
                    v[start..end].to_vec(),
                ))))
            }
            #[cfg(unix)]
            Storage::File(f) => {
                use std::os::unix::fs::FileExt;
                let mut data = vec![0u8; len];
                f.read_exact_at(&mut data, offset).map_err(|e| {
                    if e.kind() == std::io::ErrorKind::UnexpectedEof {
                        StoreError::Truncated
                    } else {
                        StoreError::Io(e)
                    }
                })?;
                Ok(ArcSubmit::Ready(Arc::new(Buffer::new(data))))
            }
            Storage::AsyncFile { file, .. } => {
                let tmp = Arc::new(Buffer::new_temporary(len));
                let got = Arc::new(AtomicI32::new(-1));
                let got_cb = got.clone();
                let c = Completion::new_read(tmp.clone(), move |res| {
                    if let Ok((_, n)) = res {
                        got_cb.store(n, Ordering::SeqCst);
                    }
                    None
                });
                let c = file.pread(offset, c).map_err(limbo_to_store)?;
                Ok(ArcSubmit::Pending {
                    buf: tmp,
                    got,
                    completion: c,
                    len,
                })
            }
        }
    }

    fn arc_first_unfinished(&self, a: &ArcSubmit) -> Option<Completion> {
        match a {
            ArcSubmit::Ready(_) => None,
            ArcSubmit::Pending { completion, .. } if !completion.finished() => {
                Some(completion.clone())
            }
            ArcSubmit::Pending { .. } => None,
        }
    }

    fn finish_arc(&self, a: ArcSubmit) -> StoreResult<Arc<Buffer>> {
        match a {
            ArcSubmit::Ready(b) => Ok(b),
            ArcSubmit::Pending {
                buf,
                got,
                completion,
                len,
            } => {
                if let Storage::AsyncFile { io, .. } = self {
                    io.wait_for_completion(completion).map_err(limbo_to_store)?;
                }
                if got.load(Ordering::SeqCst) != len as i32 {
                    return Err(StoreError::Truncated);
                }
                Ok(buf)
            }
        }
    }

    /// Async-backend fast path for window fills: submit one
    /// pread and return the filled buffer itself (no staging
    /// copy into caller memory). `Ok(None)` for other backends,
    /// which fill caller slices via `read_at`.
    fn try_read_at_arc(&self, offset: u64, len: usize) -> StoreResult<Option<Arc<Buffer>>> {
        match self {
            Storage::AsyncFile { .. } => {
                let submitted = self.submit_arc(offset, len)?;
                Ok(Some(self.finish_arc(submitted)?))
            }
            _ => Ok(None),
        }
    }
}

/// Handle for a submitted read batch (see `submit_batch`).
pub(crate) struct BatchIo {
    bufs: Vec<Arc<Buffer>>,
    got: Vec<Arc<AtomicI32>>,
    completions: Vec<Completion>,
    lens: Vec<usize>,
}

impl BatchIo {
    fn inline(bufs: Vec<Arc<Buffer>>, reqs: &[(u64, usize)]) -> Self {
        let got = reqs
            .iter()
            .map(|(_, l)| Arc::new(AtomicI32::new(*l as i32)))
            .collect();
        Self {
            bufs,
            got,
            completions: Vec::new(),
            lens: reqs.iter().map(|(_, l)| *l).collect(),
        }
    }
}

/// One submitted zero-copy read (see `submit_arc`).
pub(crate) enum ArcSubmit {
    Ready(Arc<Buffer>),
    Pending {
        buf: Arc<Buffer>,
        got: Arc<AtomicI32>,
        completion: Completion,
        len: usize,
    },
}

impl ArcSubmit {
    fn cancel(&self, storage: &Storage) {
        if let ArcSubmit::Pending { completion, .. } = self {
            storage.cancel_batch(&BatchIo {
                bufs: Vec::new(),
                got: Vec::new(),
                completions: vec![completion.clone()],
                lens: Vec::new(),
            });
        }
    }
}

pub struct BlockwiseStore {
    data: Storage,
    blocks: Vec<BlockDesc>,
    rows: usize,
    dims: usize,
    len: usize,
    /// Codecs built once at open (construction solves the Lloyd-Max
    /// codebook — rebuilding per query would dominate scan time).
    codecs: Vec<Option<TurboQuantCodec>>,
}

impl BlockwiseStore {
    pub fn open(path: &Path) -> StoreResult<Self> {
        #[cfg(unix)]
        {
            let file = std::fs::File::open(path)?;
            Self::from_storage(Storage::File(file))
        }
        #[cfg(not(unix))]
        {
            let data = std::fs::read(path)?;
            Self::from_storage(Storage::Memory(data))
        }
    }

    pub fn from_bytes(data: Vec<u8>) -> StoreResult<Self> {
        Self::from_storage(Storage::Memory(data))
    }

    /// Open through the pager async IO backend (`core::io`):
    /// reads are submitted as completions and can be batched
    /// and cancelled (see `scan_topk_with_cancel`). The opened
    /// file is pinned for the store's lifetime: an atomic
    /// rename over `path` publishes a new generation without
    /// disturbing this reader.
    pub fn open_async(io: Arc<dyn IO>, path: &str) -> StoreResult<Self> {
        let file = io
            .open_file(path, OpenFlags::ReadOnly, false)
            .map_err(limbo_to_store)?;
        Self::from_storage(Storage::AsyncFile { io, file })
    }

    fn from_storage(storage: Storage) -> StoreResult<Self> {
        let flen = storage.len()?;
        if flen < HEADER_LEN + FOOTER_LEN {
            return Err(StoreError::Truncated);
        }
        let mut header = [0u8; HEADER_LEN];
        storage.read_at(0, &mut header)?;
        if header[0..8] != MAGIC {
            return Err(StoreError::BadMagic);
        }
        let version = get_u32(&header, 8);
        let desc_len = match version {
            1 => DESC_LEN_V1,
            2 => DESC_LEN_V2,
            other => return Err(StoreError::UnsupportedVersion(other)),
        };
        let header_len = get_u32(&header, 12) as usize;
        if header_len < HEADER_LEN || header_len > flen {
            return Err(StoreError::InvalidLayout("header_len out of range"));
        }
        let nblocks = get_u32(&header, 16) as usize;
        let desc_bytes = nblocks
            .checked_mul(desc_len)
            .ok_or(StoreError::InvalidLayout("descriptor table overflow"))?;
        if nblocks == 0 || header_len + desc_bytes > flen - FOOTER_LEN {
            return Err(StoreError::InvalidLayout("descriptor table out of range"));
        }
        let dims = get_u32(&header, 20) as usize;
        let rows = get_u64(&header, 24) as usize;
        if dims == 0 || dims > (1 << 20) {
            return Err(StoreError::InvalidLayout("dims out of range"));
        }
        let mut footer = [0u8; FOOTER_LEN];
        storage.read_at((flen - FOOTER_LEN) as u64, &mut footer)?;
        if footer[12..16] != END_MAGIC {
            return Err(StoreError::BadEndMagic);
        }
        let total_len = get_u64(&footer, 4) as usize;
        if total_len != flen {
            return Err(StoreError::InvalidLayout("footer total_len mismatch"));
        }
        let stored_crc = get_u32(&footer, 0);
        let mut desc_buf = vec![0u8; desc_bytes];
        storage.read_at(header_len as u64, &mut desc_buf)?;

        let mut blocks: Vec<BlockDesc> = Vec::with_capacity(nblocks);
        let mut coord_sum = 0usize;
        for bi in 0..nblocks {
            let at = bi * desc_len;
            let kind_raw = get_u32(&desc_buf, at);
            let kind = match kind_raw {
                KIND_FP8_HEAD => BlockKind::Fp8Head,
                KIND_TQ_MSE => BlockKind::TqMse,
                KIND_IDS => BlockKind::Ids,
                other => return Err(StoreError::UnsupportedBlock(other)),
            };
            let desc = BlockDesc {
                kind,
                bits: get_u32(&desc_buf, at + 4),
                coords: get_u32(&desc_buf, at + 8),
                packed_len: get_u32(&desc_buf, at + 12),
                seed: get_u64(&desc_buf, at + 16),
                rotation: get_u32(&desc_buf, at + 24),
                codec_version: if version >= 2 {
                    get_u32(&desc_buf, at + 28)
                } else {
                    0
                },
                codebook_version: if version >= 2 {
                    get_u32(&desc_buf, at + 32)
                } else {
                    0
                },
                section_crc: if version >= 2 {
                    get_u32(&desc_buf, at + 36)
                } else {
                    0
                },
                offset: if version >= 2 {
                    get_u64(&desc_buf, at + 40)
                } else {
                    get_u64(&desc_buf, at + 28)
                },
                len: if version >= 2 {
                    get_u64(&desc_buf, at + 48)
                } else {
                    get_u64(&desc_buf, at + 36)
                },
            };
            // Section bounds + arithmetic vs rows.
            let (off, len) = (desc.offset as usize, desc.len as usize);
            if off.checked_add(len).is_none_or(|e| e > flen - FOOTER_LEN) {
                return Err(StoreError::InvalidLayout("section out of bounds"));
            }
            // bits must name a codec the scan can actually run:
            // TQ blocks 1..=8 bits, FP8 head exactly 8. (A crafted
            // bits=257 would otherwise truncate through `as u8` in
            // codec construction and desync every later offset.)
            match kind {
                BlockKind::Fp8Head if desc.bits != 8 => {
                    return Err(StoreError::InvalidLayout("fp8 head bits must be 8"));
                }
                BlockKind::TqMse if !(1..=8).contains(&desc.bits) => {
                    return Err(StoreError::InvalidLayout("tq bits out of range 1..=8"));
                }
                _ => {}
            }
            let expect = match kind {
                BlockKind::Fp8Head => rows.checked_mul(desc.coords as usize + 12),
                BlockKind::TqMse => rows.checked_mul(desc.packed_len as usize + 4),
                BlockKind::Ids => rows.checked_mul(8),
            }
            .ok_or(StoreError::InvalidLayout("section size overflow"))?;
            if expect != len {
                return Err(StoreError::InvalidLayout("section length mismatch"));
            }
            if kind != BlockKind::Ids {
                coord_sum += desc.coords as usize;
            }
            blocks.push(desc);
        }
        if coord_sum != dims {
            return Err(StoreError::InvalidLayout("block coords do not sum to dims"));
        }
        if blocks.first().is_none_or(|b| b.kind != BlockKind::Fp8Head) {
            return Err(StoreError::InvalidLayout("first block must be FP8 head"));
        }
        // Exactly one FP8 head (first) and at most one Ids block:
        // duplicates would desync segment offsets / rowid mapping.
        if blocks[1..].iter().any(|b| b.kind == BlockKind::Fp8Head) {
            return Err(StoreError::InvalidLayout("duplicate FP8 head block"));
        }
        if blocks.iter().filter(|b| b.kind == BlockKind::Ids).count() > 1 {
            return Err(StoreError::InvalidLayout("duplicate ids block"));
        }
        // Sections must not overlap each other, the descriptor
        // table, or the footer.
        let mut spans: Vec<(usize, usize, usize)> = blocks
            .iter()
            .enumerate()
            .map(|(i, d)| (d.offset as usize, d.offset as usize + d.len as usize, i))
            .collect();
        spans.sort_unstable();
        {
            let mut prev_end = header_len + desc_bytes;
            for &(start, end, _) in &spans {
                if start < prev_end || end > flen - FOOTER_LEN {
                    return Err(StoreError::InvalidLayout(
                        "sections overlap or out of bounds",
                    ));
                }
                prev_end = end;
            }
        }
        // Streaming CRC pass over [0, flen-FOOTER): whole-file CRC
        // plus per-section CRCs (v2), segmented at section bounds.
        // Bounded memory (1 MiB chunks), sequential reads.
        {
            let mut whole = crc32_update(0xffff_ffffu32, &[]);
            let mut sec_state: Vec<u32> = blocks.iter().map(|_| 0xffff_ffffu32).collect();
            let crc_end = flen - FOOTER_LEN;
            let mut buf = vec![0u8; 1 << 20];
            let mut pos = 0usize;
            let mut span_idx = 0usize;
            while pos < crc_end {
                let take = buf.len().min(crc_end - pos);
                storage.read_at(pos as u64, &mut buf[..take])?;
                whole = crc32_update(whole, &buf[..take]);
                if version >= 2 {
                    let c1 = pos + take;
                    while span_idx < spans.len() && spans[span_idx].1 <= pos {
                        span_idx += 1;
                    }
                    let mut si = span_idx;
                    while si < spans.len() && spans[si].0 < c1 {
                        let (s0, s1, bi) = spans[si];
                        let lo = s0.max(pos) - pos;
                        let hi = s1.min(c1) - pos;
                        if hi > lo {
                            sec_state[bi] = crc32_update(sec_state[bi], &buf[lo..hi]);
                        }
                        si += 1;
                    }
                }
                pos += take;
            }
            let computed_whole = crc32_finish(whole);
            if computed_whole != stored_crc {
                return Err(StoreError::CrcMismatch {
                    stored: stored_crc,
                    computed: computed_whole,
                });
            }
            if version >= 2 {
                for (bi, desc) in blocks.iter().enumerate() {
                    let computed = crc32_finish(sec_state[bi]);
                    if computed != desc.section_crc {
                        return Err(StoreError::CrcMismatch {
                            stored: desc.section_crc,
                            computed,
                        });
                    }
                }
            }
        }
        let mut codecs: Vec<Option<TurboQuantCodec>> = Vec::with_capacity(blocks.len());
        for desc in &blocks {
            match desc.kind {
                BlockKind::Fp8Head | BlockKind::Ids => codecs.push(None),
                BlockKind::TqMse => {
                    if version >= 2
                        && (desc.codec_version != CODEC_VERSION
                            || desc.codebook_version != CODEBOOK_VERSION)
                    {
                        return Err(StoreError::InvalidLayout(
                            "unsupported codec/codebook version",
                        ));
                    }
                    let codec = codec_for(desc)?;
                    // Descriptor must agree with the codec it names:
                    // a lying packed_len would corrupt every scan.
                    if desc.packed_len != codec.packed_len() as u32 {
                        return Err(StoreError::InvalidLayout("packed_len mismatch vs codec"));
                    }
                    codecs.push(Some(codec));
                }
            }
        }
        Ok(BlockwiseStore {
            data: storage,
            blocks,
            rows,
            dims,
            len: flen,
            codecs,
        })
    }

    pub fn rows(&self) -> usize {
        self.rows
    }
    pub fn dims(&self) -> usize {
        self.dims
    }
    pub fn blocks(&self) -> &[BlockDesc] {
        &self.blocks
    }

    /// Funnel scan: FP8-head blocked int-dot stage (bounded
    /// memory, streamed block reads), then packed-ADC MSE stages
    /// with prefix-cosine scoring; tail rows are read in id order
    /// through 32 KiB windows. Returns up to `k` rowids (explicit
    /// ids section when present, else positional indices).
    pub fn scan_topk(&self, query: &[f32], k: usize) -> StoreResult<Vec<u64>> {
        self.scan_topk_with_cancel(query, k, None)
    }

    /// Like `scan_topk`, but polls `cancel` between read batches
    /// and stages: when set, outstanding async reads are
    /// cancelled/drained and `Err(StoreError::Cancelled)` is
    /// returned promptly instead of blocking the caller for the
    /// rest of the scan. Cancellation never observes partial
    /// results (the scan is all-or-nothing).
    pub fn scan_topk_with_cancel(
        &self,
        query: &[f32],
        k: usize,
        cancel: Option<&AtomicBool>,
    ) -> StoreResult<Vec<u64>> {
        let mut scan = AsyncScan::new_borrowed(self, query, k, cancel.map(|c| c as *const _))?;
        loop {
            match scan.step()? {
                StepOut::Done(ids) => return Ok(ids),
                StepOut::Yield(c) => {
                    self.data.wait_completion(c)?;
                }
            }
        }
    }
}

/// Outcome of one `AsyncScan::step` call.
#[derive(Debug)]
pub(crate) enum StepOut {
    /// Executor should drive IO and re-enter `step`.
    Yield(Completion),
    /// Scan finished with the top-k rowids.
    Done(Vec<u64>),
}

enum ScanState {
    Stage0Submit {
        start: usize,
    },
    Stage0Wait {
        start: usize,
        codes: ArcSubmit,
        meta: BatchIo,
    },
    NormsqRead,
    TqPrepare {
        ti: usize,
    },
    TqRead {
        ti: usize,
    },
    IdsSubmit,
    IdsWait {
        batch: BatchIo,
    },
    Done(Vec<u64>),
}

/// Store reference held by an `AsyncScan`: borrowed (sync
/// wrapper paths) or owned Arc (index-method cursor, whose
/// snapshot outlives individual statements).
enum ScanStore<'a> {
    Borrowed(&'a BlockwiseStore),
    Owned(Arc<BlockwiseStore>),
}

impl ScanStore<'_> {
    fn get(&self) -> &BlockwiseStore {
        match self {
            ScanStore::Borrowed(s) => s,
            ScanStore::Owned(s) => s,
        }
    }
}

/// Non-blocking PBQ funnel scan. `step()` never waits on IO:
/// it submits batches, yields the first unfinished completion
/// to the caller (statement executor drives `io.step()`), and
/// resumes exactly where it left off. On memory/std-file
/// backends steps never yield. Dropping a scan cancels its
/// in-flight reads (best-effort, no drain).
pub(crate) struct AsyncScan<'a> {
    store: ScanStore<'a>,
    query: Vec<f32>,
    k: usize,
    cancel: Option<*const AtomicBool>,
    state: ScanState,
    hc: usize,
    codes_off: u64,
    alpha_off: u64,
    shift_off: u64,
    normsq_off: u64,
    qsum: f32,
    qq: turso_vector_simd::QuantizedQuery8,
    sq: f64,
    dmode: DotMode,
    keep0: usize,
    best: Vec<(f32, f32, u32)>,
    blk: Vec<(f32, f32, u32)>,
    meta_buf: Vec<u8>,
    shift_buf: Vec<u8>,
    normsq_buf: Vec<u8>,
    // normsq shortlist
    nr: WindowReader,
    nsq_order: Vec<usize>,
    nsq_by_pos: Vec<f32>,
    nsq_pos: usize,
    nb: [u8; 4],
    cand: Vec<(f32, f32, u32)>,
    // current TQ stage
    seg_start: usize,
    tq_order: Vec<usize>,
    tq_pos: usize,
    tq_phase: u8, // 0=row read, 1=norm read
    contribs: Vec<f32>,
    norms: Vec<f32>,
    row_reader: WindowReader,
    norm_reader: WindowReader,
    row_buf: Vec<u8>,
    norm_buf: [u8; 4],
    table: Vec<f32>,
    coords: usize,
    levels: usize,
    bits: u8,
    pl: usize,
    sec_off: u64,
    norms_off: u64,
    nscale: f32,
    cut: usize,
    ids_buf: Vec<u8>,
}

impl<'a> AsyncScan<'a> {
    pub(crate) fn new_borrowed(
        store: &'a BlockwiseStore,
        query: &[f32],
        k: usize,
        cancel: Option<*const AtomicBool>,
    ) -> StoreResult<Self> {
        Self::new_inner(ScanStore::Borrowed(store), query, k, cancel)
    }

    pub(crate) fn new_owned(
        store: Arc<BlockwiseStore>,
        query: &[f32],
        k: usize,
        cancel: Option<*const AtomicBool>,
    ) -> StoreResult<Self> {
        Self::new_inner(ScanStore::Owned(store), query, k, cancel)
    }

    fn new_inner(
        store: ScanStore<'a>,
        query: &[f32],
        k: usize,
        cancel: Option<*const AtomicBool>,
    ) -> StoreResult<Self> {
        let s = store.get();
        if query.len() != s.dims {
            return Err(StoreError::DimensionMismatch);
        }
        if query.iter().any(|v| !v.is_finite()) {
            return Err(StoreError::NonFiniteInput);
        }
        let rows = s.rows;
        let head = &s.blocks[0];
        let hc = head.coords as usize;
        let codes_off = head.offset;
        let alpha_off = codes_off + (rows * hc) as u64;
        let shift_off = alpha_off + (rows * 4) as u64;
        let normsq_off = shift_off + (rows * 4) as u64;
        let qseg = &query[..hc];
        let qsum: f32 = qseg.iter().sum();
        let (qq, sq) = if hc == 128 {
            prepare_int_query(qseg)
        } else {
            (
                turso_vector_simd::QuantizedQuery8::try_from_i8([0i8; 128]).unwrap(),
                1.0,
            )
        };
        let keep0 = CUT0.max(k).min(rows);
        let state = if k == 0 || rows == 0 {
            ScanState::Done(Vec::new())
        } else {
            ScanState::Stage0Submit { start: 0 }
        };
        Ok(Self {
            store,
            query: query.to_vec(),
            k,
            cancel,
            state,
            hc,
            codes_off,
            alpha_off,
            shift_off,
            normsq_off,
            qsum,
            qq,
            sq,
            dmode: dot_mode(),
            keep0,
            best: Vec::with_capacity(keep0 + BLOCKED_TOPK),
            blk: Vec::with_capacity(BLOCKED_TOPK),
            meta_buf: vec![0u8; BLOCKED_TOPK * 4],
            shift_buf: vec![0u8; BLOCKED_TOPK * 4],
            normsq_buf: vec![0u8; BLOCKED_TOPK * 4],
            nr: WindowReader::new(),
            nsq_order: Vec::new(),
            nsq_by_pos: Vec::new(),
            nsq_pos: 0,
            nb: [0u8; 4],
            cand: Vec::new(),
            seg_start: hc,
            tq_order: Vec::new(),
            tq_pos: 0,
            tq_phase: 0,
            contribs: Vec::new(),
            norms: Vec::new(),
            row_reader: WindowReader::new(),
            norm_reader: WindowReader::new(),
            row_buf: Vec::new(),
            norm_buf: [0u8; 4],
            table: Vec::new(),
            coords: 0,
            levels: 0,
            bits: 0,
            pl: 0,
            sec_off: 0,
            norms_off: 0,
            nscale: 1.0,
            cut: 0,
            ids_buf: Vec::new(),
        })
    }

    fn check_cancel(&self) -> StoreResult<()> {
        if let Some(c) = self.cancel {
            // SAFETY: caller guarantees the token outlives the scan.
            if unsafe { &*c }.load(Ordering::Relaxed) {
                return Err(StoreError::Cancelled);
            }
        }
        Ok(())
    }

    pub(crate) fn step(&mut self) -> Result<StepOut, StoreError> {
        use crate::types::IOResult;
        self.check_cancel()?;
        let s = self.store.get();
        let rows = s.rows;
        loop {
            match std::mem::replace(&mut self.state, ScanState::Done(Vec::new())) {
                ScanState::Done(ids) => return Ok(StepOut::Done(ids)),
                ScanState::Stage0Submit { start } => {
                    if start >= rows {
                        let cmp_desc = |a: &(f32, f32, u32), b: &(f32, f32, u32)| {
                            b.0.total_cmp(&a.0).then_with(|| a.2.cmp(&b.2))
                        };
                        self.best.sort_by(cmp_desc);
                        let mut order: Vec<usize> = (0..self.best.len()).collect();
                        order.sort_unstable_by_key(|&p| self.best[p].2);
                        self.nsq_order = order;
                        self.nsq_by_pos = vec![0.0f32; self.best.len()];
                        self.nsq_pos = 0;
                        self.state = ScanState::NormsqRead;
                        continue;
                    }
                    self.check_cancel()?;
                    let cnt = (start + BLOCKED_TOPK).min(rows) - start;
                    let codes = s
                        .data
                        .submit_arc(self.codes_off + (start * self.hc) as u64, cnt * self.hc)?;
                    let meta = s.data.submit_batch(&[
                        (self.alpha_off + (start * 4) as u64, cnt * 4),
                        (self.shift_off + (start * 4) as u64, cnt * 4),
                        (self.normsq_off + (start * 4) as u64, cnt * 4),
                    ])?;
                    self.state = ScanState::Stage0Wait { start, codes, meta };
                }
                ScanState::Stage0Wait { start, codes, meta } => {
                    if let Some(c) = s.data.arc_first_unfinished(&codes) {
                        self.state = ScanState::Stage0Wait { start, codes, meta };
                        return Ok(StepOut::Yield(c));
                    }
                    if let Some(c) = s.data.batch_first_unfinished(&meta) {
                        self.state = ScanState::Stage0Wait { start, codes, meta };
                        return Ok(StepOut::Yield(c));
                    }
                    let cnt = (start + BLOCKED_TOPK).min(rows) - start;
                    let codes_buf = s.data.finish_arc(codes)?;
                    {
                        let mut dests: Vec<&mut [u8]> = vec![
                            &mut self.meta_buf[..cnt * 4],
                            &mut self.shift_buf[..cnt * 4],
                            &mut self.normsq_buf[..cnt * 4],
                        ];
                        s.data.harvest_batch(&meta, &mut dests)?;
                    }
                    let codes_data = codes_buf.as_slice();
                    self.blk.clear();
                    for li in 0..cnt {
                        let i = start + li;
                        let bytes = &codes_data[li * self.hc..(li + 1) * self.hc];
                        let alpha = get_f32(&self.meta_buf, li * 4);
                        let shift = get_f32(&self.shift_buf, li * 4);
                        let nsq = get_f32(&self.normsq_buf, li * 4);
                        let raw = if self.hc == 128 {
                            let barr: &[u8; 128] = bytes.try_into().expect("hc == 128 checked");
                            alpha * (fp8_dot_int_prepared(barr, &self.qq) as f64 * self.sq) as f32
                                + shift * self.qsum
                        } else {
                            alpha * fp8_dot(bytes, &self.query[..self.hc], self.dmode)
                                + shift * self.qsum
                        };
                        let score = if nsq > 0.0 { raw / nsq.sqrt() } else { 0.0 };
                        self.blk.push((score, raw, i as u32));
                    }
                    let cmp_desc = |a: &(f32, f32, u32), b: &(f32, f32, u32)| {
                        b.0.total_cmp(&a.0).then_with(|| a.2.cmp(&b.2))
                    };
                    if self.blk.len() > self.keep0 {
                        self.blk.select_nth_unstable_by(self.keep0, cmp_desc);
                        self.blk.truncate(self.keep0);
                    }
                    let mut blk = std::mem::take(&mut self.blk);
                    self.best.append(&mut blk);
                    if self.best.len() > self.keep0 {
                        self.best.select_nth_unstable_by(self.keep0, cmp_desc);
                        self.best.truncate(self.keep0);
                    }
                    self.state = ScanState::Stage0Submit {
                        start: start + BLOCKED_TOPK,
                    };
                }
                ScanState::NormsqRead => {
                    if self.nsq_pos >= self.nsq_order.len() {
                        let mut cand: Vec<(f32, f32, u32)> = Vec::with_capacity(self.best.len());
                        for (p, &(_s, r, idx)) in self.best.iter().enumerate() {
                            cand.push((r, self.nsq_by_pos[p], idx));
                        }
                        self.cand = cand;
                        self.state = ScanState::TqPrepare { ti: 0 };
                        continue;
                    }
                    let p = self.nsq_order[self.nsq_pos];
                    let idx = self.best[p].2 as usize;
                    let off = self.normsq_off + (idx * 4) as u64;
                    match self.nr.get_nb(s, off, &mut self.nb) {
                        Ok(IOResult::Done(())) => {
                            self.nsq_by_pos[p] = get_f32(&self.nb, 0);
                            self.nsq_pos += 1;
                            self.state = ScanState::NormsqRead;
                        }
                        Ok(IOResult::IO(io)) => {
                            self.state = ScanState::NormsqRead;
                            return Ok(StepOut::Yield(io.0));
                        }
                        Err(e) => return Err(e),
                    }
                }
                ScanState::TqPrepare { ti } => {
                    let tq_blocks: Vec<(usize, &BlockDesc)> = s
                        .blocks
                        .iter()
                        .enumerate()
                        .filter(|(_, d)| d.kind == BlockKind::TqMse)
                        .collect();
                    if ti >= tq_blocks.len() {
                        self.state = ScanState::IdsSubmit;
                        continue;
                    }
                    self.check_cancel()?;
                    let (bidx, desc) = tq_blocks[ti];
                    let codec = s.codecs[bidx].as_ref().expect("tq codec built at open");
                    let coords = desc.coords as usize;
                    let prepared = codec
                        .prepare_query(&self.query[self.seg_start..self.seg_start + coords])
                        .map_err(|_| StoreError::DimensionMismatch)?;
                    let levels = 1usize << desc.bits;
                    let mut table = vec![0.0f32; coords * levels];
                    for c in 0..coords {
                        let rv = prepared.rotated()[c];
                        for l in 0..levels {
                            table[c * levels + l] = (codec.codebook()[l] as f32) * rv;
                        }
                    }
                    self.table = table;
                    self.coords = coords;
                    self.levels = levels;
                    self.bits = desc.bits as u8;
                    self.pl = desc.packed_len as usize;
                    self.sec_off = desc.offset;
                    self.norms_off = desc.offset + (rows * self.pl) as u64;
                    self.nscale = 1.0f32 / (codec.padded_dims() as f32).sqrt();
                    self.cut = if ti + 1 == tq_blocks.len() {
                        self.k
                    } else {
                        CUT1.max(self.k)
                    };
                    let mut order: Vec<usize> = (0..self.cand.len()).collect();
                    order.sort_unstable_by_key(|&p| self.cand[p].2);
                    self.tq_order = order;
                    self.contribs = vec![0.0f32; self.cand.len()];
                    self.norms = vec![0.0f32; self.cand.len()];
                    self.row_reader = WindowReader::new();
                    self.norm_reader = WindowReader::new();
                    self.row_buf = vec![0u8; self.pl];
                    self.tq_pos = 0;
                    self.tq_phase = 0;
                    self.state = ScanState::TqRead { ti };
                }
                ScanState::TqRead { ti } => {
                    if self.tq_pos >= self.tq_order.len() {
                        let mut next: Vec<(f32, f32, u32)> = Vec::with_capacity(self.cand.len());
                        for (p, &(raw_prev, nsq_prev, idx)) in self.cand.iter().enumerate() {
                            let norm = self.norms[p];
                            next.push((raw_prev + self.contribs[p], nsq_prev + norm * norm, idx));
                        }
                        next.sort_by(|a, b| {
                            let sa = if a.1 > 0.0 { a.0 / a.1.sqrt() } else { 0.0 };
                            let sb = if b.1 > 0.0 { b.0 / b.1.sqrt() } else { 0.0 };
                            sb.total_cmp(&sa).then_with(|| a.2.cmp(&b.2))
                        });
                        next.truncate(self.cut);
                        self.cand = next;
                        self.seg_start += self.coords;
                        self.state = ScanState::TqPrepare { ti: ti + 1 };
                        continue;
                    }
                    let p = self.tq_order[self.tq_pos];
                    let i = self.cand[p].2 as usize;
                    if self.tq_phase == 0 {
                        match self.row_reader.get_nb(
                            s,
                            self.sec_off + (i * self.pl) as u64,
                            &mut self.row_buf,
                        ) {
                            Ok(IOResult::Done(())) => {
                                self.tq_phase = 1;
                                self.state = ScanState::TqRead { ti };
                            }
                            Ok(IOResult::IO(io)) => {
                                self.state = ScanState::TqRead { ti };
                                return Ok(StepOut::Yield(io.0));
                            }
                            Err(e) => return Err(e),
                        }
                    } else {
                        match self.norm_reader.get_nb(
                            s,
                            self.norms_off + (i * 4) as u64,
                            &mut self.norm_buf,
                        ) {
                            Ok(IOResult::Done(())) => {}
                            Ok(IOResult::IO(io)) => {
                                self.state = ScanState::TqRead { ti };
                                return Ok(StepOut::Yield(io.0));
                            }
                            Err(e) => return Err(e),
                        }
                        let mut acc = 0.0f32;
                        let mut bitpos = 0usize;
                        for c in 0..self.coords {
                            let code_idx = extract(&self.row_buf, bitpos, self.bits);
                            bitpos += self.bits as usize;
                            acc += self.table[c * self.levels + code_idx];
                        }
                        let norm = get_f32(&self.norm_buf, 0);
                        self.contribs[p] = acc * norm * self.nscale;
                        self.norms[p] = norm;
                        self.tq_pos += 1;
                        self.tq_phase = 0;
                        self.state = ScanState::TqRead { ti };
                    }
                }
                ScanState::IdsSubmit => match s.blocks.iter().find(|d| d.kind == BlockKind::Ids) {
                    None => {
                        let ids: Vec<u64> = self.cand.iter().map(|c| c.2 as u64).collect();
                        return Ok(StepOut::Done(ids));
                    }
                    Some(desc) => {
                        let off = desc.offset;
                        let reqs: Vec<(u64, usize)> = self
                            .cand
                            .iter()
                            .map(|c| (off + c.2 as u64 * 8, 8))
                            .collect();
                        self.ids_buf = vec![0u8; self.cand.len() * 8];
                        let batch = s.data.submit_batch(&reqs)?;
                        self.state = ScanState::IdsWait { batch };
                    }
                },
                ScanState::IdsWait { batch } => {
                    if let Some(c) = s.data.batch_first_unfinished(&batch) {
                        self.state = ScanState::IdsWait { batch };
                        return Ok(StepOut::Yield(c));
                    }
                    let mut dests: Vec<&mut [u8]> = self
                        .ids_buf
                        .chunks_exact_mut(8)
                        .map(|chunk| &mut chunk[..])
                        .collect();
                    s.data.harvest_batch(&batch, &mut dests)?;
                    let ids: Vec<u64> = (0..self.cand.len())
                        .map(|i| get_u64(&self.ids_buf, i * 8))
                        .collect();
                    return Ok(StepOut::Done(ids));
                }
            }
        }
    }
}

// SAFETY: the only non-Send field is the cancel token
// pointer; it is only ever dereferenced for atomic loads,
// and the caller guarantees the token outlives the scan.
// The store is either borrowed for the scan's lifetime or
// Arc-owned. Moving a scan between threads therefore cannot
// data-race.
unsafe impl Send for AsyncScan<'_> {}

impl Drop for AsyncScan<'_> {
    fn drop(&mut self) {
        // Best-effort cancellation of in-flight reads; no drain
        // (dropping must not block — buffers live in the
        // completions/Arc<Buffer> until the backend polls).
        let s = self.store.get();
        match &self.state {
            ScanState::Stage0Wait { codes, meta, .. } => {
                codes.cancel(&s.data);
                s.data.cancel_batch(meta);
            }
            ScanState::IdsWait { batch } => s.data.cancel_batch(batch),
            _ => {}
        }
        self.nr.cancel_pending(s);
        self.row_reader.cancel_pending(s);
        self.norm_reader.cancel_pending(s);
    }
}

/// 32 KiB windowed reader over the store file: sequential-ish
/// access pattern for sorted candidate rows, bounded memory.
/// On the async backend the window is held as the filled
/// `Arc<Buffer>` itself (no 32 KiB staging copy per fill —
/// measured regression otherwise); other backends fill the
/// owned Vec directly. Window size measured: 32 KiB beat both
/// 64 KiB (async p50 10.06 ms) and 256 KiB (10.95 ms) on RU.
/// `get_nb` is the non-blocking fill: it submits the window
/// read once and yields the completion until finished;
/// retries are idempotent (pending fill is retained).
struct WindowReader {
    win_start: u64,
    arc_buf: Option<Arc<Buffer>>,
    win_len: usize,
    valid: bool,
    pending: Option<ArcSubmit>,
    pending_win_start: u64,
    pending_want: usize,
}

const WINDOW: usize = 32 * 1024;

impl WindowReader {
    fn new() -> Self {
        WindowReader {
            win_start: 0,
            arc_buf: None,
            win_len: 0,
            valid: false,
            pending: None,
            pending_win_start: 0,
            pending_want: 0,
        }
    }

    fn get_nb(
        &mut self,
        store: &BlockwiseStore,
        off: u64,
        out: &mut [u8],
    ) -> Result<crate::types::IOResult<()>, StoreError> {
        use crate::types::IOResult;
        if out.is_empty() {
            return Ok(IOResult::Done(()));
        }
        let in_win = self.valid
            && off >= self.win_start
            && off + out.len() as u64 <= self.win_start + self.win_len as u64;
        if !in_win {
            if self.pending.is_none() {
                self.pending_win_start = off & !(WINDOW as u64 - 1);
                let want = (WINDOW as u64).min(store.len as u64 - self.pending_win_start);
                self.pending_want = want as usize;
                self.pending = Some(
                    store
                        .data
                        .submit_arc(self.pending_win_start, self.pending_want)?,
                );
            }
            if let Some(c) = store
                .data
                .arc_first_unfinished(self.pending.as_ref().expect("pending fill"))
            {
                return Ok(IOResult::IO(crate::types::IOCompletions(c)));
            }
            let buf = self
                .pending
                .take()
                .map(|p| store.data.finish_arc(p))
                .transpose()?;
            debug_assert!(buf.is_some());
            self.arc_buf = buf;
            self.win_start = self.pending_win_start;
            self.win_len = self.pending_want;
            self.valid = true;
        }
        let at = (off - self.win_start) as usize;
        if at + out.len() > self.win_len {
            // Row straddles the aligned window boundary (or EOF
            // tail): read it directly (sync; rare, bounded by
            // validation — the async submit path also goes
            // through the same storage read_at used elsewhere).
            store.data.read_at(off, out)?;
            return Ok(IOResult::Done(()));
        }
        let data: &[u8] = match &self.arc_buf {
            Some(b) => &b.as_slice()[..self.win_len],
            None => &[][..0],
        };
        out.copy_from_slice(&data[at..at + out.len()]);
        Ok(IOResult::Done(()))
    }

    fn cancel_pending(&self, store: &BlockwiseStore) {
        if let Some(p) = &self.pending {
            p.cancel(&store.data);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Tiny deterministic LCG for synthetic fixtures.
    struct Lcg(u64);
    impl Lcg {
        fn next_f32(&mut self) -> f32 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 40) as f32 / (1u64 << 23) as f32) - 1.0
        }
    }

    fn synth(rows: usize, dims: usize, seed: u64) -> Vec<f32> {
        let mut rng = Lcg(seed);
        let mut v = Vec::with_capacity(rows * dims);
        for _ in 0..rows * dims {
            v.push(rng.next_f32());
        }
        // Normalize rows.
        for i in 0..rows {
            let n: f32 = v[i * dims..(i + 1) * dims]
                .iter()
                .map(|x| x * x)
                .sum::<f32>()
                .sqrt();
            if n > 0.0 {
                for x in &mut v[i * dims..(i + 1) * dims] {
                    *x /= n;
                }
            }
        }
        v
    }

    fn tmp_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("pbq-store-test-{tag}-{}.pbqs", std::process::id()))
    }

    #[test]
    fn roundtrip_scan_and_corruption() {
        let dims = 768usize;
        let rows = 300usize;
        let corpus = synth(rows, dims, 42);
        let path = tmp_path("rt");
        let size = write_blockwise(&path, &corpus, dims, [4, 3, 3]).unwrap();
        let file_len = std::fs::metadata(&path).unwrap().len() as usize;
        assert_eq!(size, file_len);

        let store = BlockwiseStore::open(&path).unwrap();
        assert_eq!(store.rows(), rows);
        assert_eq!(store.dims(), dims);
        // Per-row persistent size for TQ3tail preset == 408 B.
        let per_row: usize = store
            .blocks()
            .iter()
            .map(|d| match d.kind {
                BlockKind::Fp8Head => d.coords as usize + 12,
                BlockKind::TqMse => d.packed_len as usize + 4,
                BlockKind::Ids => 8,
            })
            .sum();
        assert_eq!(per_row, 408, "per-row bytes");

        // Scan quality: overlap with brute-force exact top-10.
        let mut lcg = Lcg(7);
        let mut overlaps = 0.0f64;
        let nq = 10;
        for _ in 0..nq {
            let q: Vec<f32> = (0..dims).map(|_| lcg.next_f32()).collect();
            let top = store.scan_topk(&q, 10).unwrap();
            assert_eq!(top.len(), 10);
            // Determinism.
            assert_eq!(top, store.scan_topk(&q, 10).unwrap());
            let mut scored: Vec<(f32, u32)> = (0..rows)
                .map(|i| {
                    let s: f32 = corpus[i * dims..(i + 1) * dims]
                        .iter()
                        .zip(&q)
                        .map(|(a, b)| a * b)
                        .sum();
                    (s, i as u32)
                })
                .collect();
            scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            let exact: Vec<u64> = scored.iter().take(10).map(|x| x.1 as u64).collect();
            overlaps += top.iter().filter(|i| exact.contains(i)).count() as f64 / 10.0;
        }
        let mean_overlap = overlaps / nq as f64;
        assert!(mean_overlap >= 0.7, "scan overlap {mean_overlap}");

        // Dimension mismatch is an error, not a panic.
        assert!(matches!(
            store.scan_topk(&[0.0; 767], 10),
            Err(StoreError::DimensionMismatch)
        ));

        // Corruption: flipped payload byte -> CRC mismatch.
        let mut bytes = std::fs::read(&path).unwrap();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0xff;
        assert!(matches!(
            BlockwiseStore::from_bytes(bytes.clone()),
            Err(StoreError::CrcMismatch { .. })
        ));
        // Truncation -> error.
        bytes.truncate(bytes.len() - 100);
        assert!(BlockwiseStore::from_bytes(bytes).is_err());
        // Bad magic.
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[0] = b'X';
        assert!(matches!(
            BlockwiseStore::from_bytes(bytes),
            Err(StoreError::BadMagic)
        ));
        // Unsupported version.
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[8] = 99;
        assert!(matches!(
            BlockwiseStore::from_bytes(bytes),
            Err(StoreError::UnsupportedVersion(99))
        ));
        // Non-finite query is rejected at scan entry.
        let mut bad_q = vec![0.0f32; dims];
        bad_q[0] = f32::NAN;
        assert!(matches!(
            store.scan_topk(&bad_q, 10),
            Err(StoreError::NonFiniteInput)
        ));
        bad_q[0] = f32::INFINITY;
        assert!(matches!(
            store.scan_topk(&bad_q, 10),
            Err(StoreError::NonFiniteInput)
        ));
        // Crafted descriptor with bits=257 (truncates to 1 via
        // `as u8` in codec construction) + recomputed CRC must be
        // rejected at open, not panic at scan.
        {
            let mut bytes = std::fs::read(&path).unwrap();
            // descriptor 1 (first TQ block) starts after 64B header
            // + 44B head descriptor; bits field at +4.
            let bits_at = HEADER_LEN + DESC_LEN_V2 + 4;
            bytes[bits_at..bits_at + 4].copy_from_slice(&257u32.to_le_bytes());
            let flen = bytes.len();
            let crc = crc32(&bytes[..flen - FOOTER_LEN]);
            bytes[flen - 16..flen - 12].copy_from_slice(&crc.to_le_bytes());
            assert!(matches!(
                BlockwiseStore::from_bytes(bytes),
                Err(StoreError::InvalidLayout(_))
            ));
        }
        // Leftover .tmp does not affect the published file.
        let mut tmp_os = path.as_os_str().to_os_string();
        tmp_os.push(".tmp");
        std::fs::write(std::path::PathBuf::from(&tmp_os), b"garbage").unwrap();
        assert!(BlockwiseStore::open(&path).is_ok());
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(std::path::PathBuf::from(tmp_os));
    }

    #[test]
    fn ids_roundtrip_and_generation_pinning() {
        let dims = 768usize;
        let rows = 200usize;
        let corpus_a = synth(rows, dims, 100);
        let corpus_b = synth(rows, dims, 200);
        let ids: Vec<u64> = (0..rows as u64).map(|i| 1_000_000 + i * 7).collect();
        let path = tmp_path("gen");
        // Gen 1 with explicit rowids.
        write_blockwise_with_ids(&path, &corpus_a, dims, [4, 3, 3], Some(&ids)).unwrap();
        let reader1 = BlockwiseStore::open(&path).unwrap();
        let q: Vec<f32> = synth(1, dims, 55);
        let top1 = reader1.scan_topk(&q, 10).unwrap();
        assert!(top1
            .iter()
            .all(|id| *id >= 1_000_000 && (*id - 1_000_000) % 7 == 0));
        // Gen 2 overwrites the path atomically; the already-open
        // reader keeps seeing generation 1 (open fd / snapshot).
        write_blockwise_with_ids(&path, &corpus_b, dims, [4, 3, 3], Some(&ids)).unwrap();
        let top1_again = reader1.scan_topk(&q, 10).unwrap();
        assert_eq!(top1, top1_again, "open reader pinned to generation 1");
        let reader2 = BlockwiseStore::open(&path).unwrap();
        let top2 = reader2.scan_topk(&q, 10).unwrap();
        assert!(top2.iter().all(|id| *id >= 1_000_000));
        // Wrong ids length is rejected.
        assert!(matches!(
            write_blockwise_with_ids(&path, &corpus_b, dims, [4, 3, 3], Some(&ids[..10])),
            Err(StoreError::DimensionMismatch)
        ));
        let _ = std::fs::remove_file(&path);
    }

    /// The state machine must actually yield completions to
    /// its driver (executor) on the async backend instead of
    /// blocking inside step(): first step submits stage-0
    /// reads and yields; driving each yielded completion to
    /// completion (as the executor's io.step would) finishes
    /// with results identical to the synchronous scan.
    #[cfg(all(
        unix,
        feature = "fs",
        feature = "io_memory_yield",
        not(target_family = "wasm")
    ))]
    #[test]
    fn async_scan_yields_completions_and_matches_sync() {
        use crate::io::{File as _, MemoryYieldIO};
        let dims = 768usize;
        let rows = 200usize;
        let corpus = synth(rows, dims, 100);
        let path = tmp_path("asyncnb");
        write_blockwise(&path, &corpus, dims, [4, 3, 3]).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let io: crate::sync::Arc<dyn crate::io::IO> = crate::sync::Arc::new(MemoryYieldIO::new());
        // Seed the deferred backend's file, driving step()
        // until the write lands.
        let file = io.open_file("scan.db", OpenFlags::Create, false).unwrap();
        let wc = Completion::new_write(|_| {});
        let wc = file
            .pwrite(0, crate::sync::Arc::new(Buffer::new(bytes)), wc)
            .unwrap();
        while !wc.finished() {
            io.step().unwrap();
        }
        io.wait_for_completion(wc).unwrap();
        let reader = BlockwiseStore::open_async(io.clone(), "scan.db").unwrap();
        let q: Vec<f32> = synth(1, dims, 55);
        let mut scan = AsyncScan::new_borrowed(&reader, &q, 10, None).unwrap();
        let mut yields = 0usize;
        let ids = loop {
            match scan.step().unwrap() {
                StepOut::Yield(c) => {
                    yields += 1;
                    // Executor role: drive the backend until
                    // the yielded completion lands, then
                    // re-enter step().
                    while !c.finished() {
                        io.step().unwrap();
                    }
                }
                StepOut::Done(ids) => break ids,
            }
        };
        assert!(yields >= 1, "expected IO yields, got {yields}");
        assert_eq!(ids, reader.scan_topk(&q, 10).unwrap());
        drop(scan);
        let _ = std::fs::remove_file(&path);
    }

    #[cfg(all(unix, feature = "fs"))]
    #[test]
    fn async_open_scan_matches_and_pins_generation() {
        use std::sync::atomic::AtomicBool;
        let dims = 768usize;
        let rows = 200usize;
        let corpus_a = synth(rows, dims, 100);
        let corpus_b = synth(rows, dims, 200);
        let ids: Vec<u64> = (0..rows as u64).map(|i| 1_000_000 + i * 7).collect();
        let path = tmp_path("asyncgen");
        let path_s = path.to_str().unwrap().to_string();
        write_blockwise_with_ids(&path, &corpus_a, dims, [4, 3, 3], Some(&ids)).unwrap();
        let io = crate::sync::Arc::new(crate::io::UnixIO::new().unwrap());
        let reader = BlockwiseStore::open_async(io.clone(), &path_s).unwrap();
        let sync_reader = BlockwiseStore::open(&path).unwrap();
        let q: Vec<f32> = synth(1, dims, 55);
        let top_async = reader.scan_topk(&q, 10).unwrap();
        assert_eq!(top_async, sync_reader.scan_topk(&q, 10).unwrap());
        // Cancellation before start: prompt Cancelled, no partials.
        let flag = AtomicBool::new(true);
        assert!(matches!(
            reader.scan_topk_with_cancel(&q, 10, Some(&flag)),
            Err(StoreError::Cancelled)
        ));
        let flag_off = AtomicBool::new(false);
        assert_eq!(
            reader
                .scan_topk_with_cancel(&q, 10, Some(&flag_off))
                .unwrap(),
            top_async
        );
        // Gen 2 publishes over the path; the async reader (holding
        // the opened Arc<dyn File>) stays pinned to generation 1.
        write_blockwise_with_ids(&path, &corpus_b, dims, [4, 3, 3], Some(&ids)).unwrap();
        assert_eq!(
            reader.scan_topk(&q, 10).unwrap(),
            top_async,
            "async reader pinned to generation 1"
        );
        let reader2 = BlockwiseStore::open_async(io, &path_s).unwrap();
        assert_ne!(reader2.scan_topk(&q, 10).unwrap().len(), 0);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn torn_write_rejected_and_stray_tmp_ignored() {
        // Crash-atomicity at the store level: the write protocol
        // publishes by rename, so a torn file at the target path
        // (non-atomic overwrite) must be rejected at open — never
        // a panic or a silent partial scan — and a stray tmp file
        // next to a good published generation must not affect it.
        let dims = 768usize;
        let rows = 50usize;
        let corpus = synth(rows, dims, 300);
        let path = tmp_path("torn");
        write_blockwise(&path, &corpus, dims, [4, 3, 3]).unwrap();
        let q: Vec<f32> = synth(1, dims, 55);
        let good = BlockwiseStore::open(&path)
            .unwrap()
            .scan_topk(&q, 5)
            .unwrap();
        // Stray tmp from a crashed writer: ignored by readers.
        let mut tmp_name = path.clone().into_os_string();
        tmp_name.push(".tmp-99999-0");
        std::fs::write(&tmp_name, b"partial").unwrap();
        assert_eq!(
            BlockwiseStore::open(&path)
                .unwrap()
                .scan_topk(&q, 5)
                .unwrap(),
            good
        );
        // Torn published file: half the bytes -> open errors.
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, &bytes[..bytes.len() / 2]).unwrap();
        assert!(
            BlockwiseStore::open(&path).is_err(),
            "torn file must be rejected at open"
        );
        // Corrupted payload byte -> CRC rejects at open.
        write_blockwise(&path, &corpus, dims, [4, 3, 3]).unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0xff;
        std::fs::write(&path, &bytes).unwrap();
        assert!(
            BlockwiseStore::open(&path).is_err(),
            "corrupt file must be rejected at open"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn v1_file_still_reads() {
        // Synthesize a v1-framed file (44-byte descriptors, no
        // per-section CRCs) from a v2-written store's sections.
        let dims = 768usize;
        let rows = 50usize;
        let corpus = synth(rows, dims, 77);
        let path = tmp_path("v1src");
        write_blockwise(&path, &corpus, dims, [4, 3, 3]).unwrap();
        let v2 = std::fs::read(&path).unwrap();
        let nblocks = get_u32(&v2, 16) as usize;
        let mut sections: Vec<Vec<u8>> = Vec::new();
        let mut descs_v1: Vec<Vec<u8>> = Vec::new();
        for bi in 0..nblocks {
            let at = HEADER_LEN + bi * DESC_LEN_V2;
            let (off, len) = (
                get_u64(&v2, at + 40) as usize,
                get_u64(&v2, at + 48) as usize,
            );
            sections.push(v2[off..off + len].to_vec());
            descs_v1.push(v2[at..at + 28].to_vec()); // kind..rotation
        }
        let mut out: Vec<u8> = Vec::new();
        out.extend_from_slice(&MAGIC);
        put_u32(&mut out, 1); // version 1
        put_u32(&mut out, HEADER_LEN as u32);
        put_u32(&mut out, nblocks as u32);
        put_u32(&mut out, dims as u32);
        put_u64(&mut out, rows as u64);
        while out.len() < HEADER_LEN {
            out.push(0);
        }
        let mut cur = (HEADER_LEN + nblocks * DESC_LEN_V1) as u64;
        for sec in &sections {
            // placeholder offsets patched below via rebuild:
            let _ = &mut cur;
            cur += sec.len() as u64;
        }
        let total_len = cur + FOOTER_LEN as u64;
        let mut cur = (HEADER_LEN + nblocks * DESC_LEN_V1) as u64;
        for (bi, sec) in sections.iter().enumerate() {
            out.extend_from_slice(&descs_v1[bi]);
            put_u64(&mut out, cur);
            put_u64(&mut out, sec.len() as u64);
            cur += sec.len() as u64;
        }
        for sec in &sections {
            out.extend_from_slice(sec);
        }
        let crc = crc32(&out);
        put_u32(&mut out, crc);
        put_u64(&mut out, total_len);
        out.extend_from_slice(&END_MAGIC);
        let store = BlockwiseStore::from_bytes(out).unwrap();
        assert_eq!(store.rows(), rows);
        let q: Vec<f32> = synth(1, dims, 5);
        let top = store.scan_topk(&q, 10).unwrap();
        assert_eq!(top.len(), 10);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn crc32_known_vector() {
        // IEEE CRC32 of "123456789" is 0xCBF43926.
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(crc32(b""), 0);
    }

    /// Cold-IO probe: evict page cache (fadvise), then
    /// time (a) sequential pread of the head section, (b) first
    /// pread scan, (c) second scan. Separates device bandwidth
    /// from synchronous fault costs. Unix-only.
    #[test]
    #[cfg(unix)]
    #[ignore = "cold IO probe: needs PBQ_STORE_DIR dump with built store file"]
    fn store_cold_probe() {
        use std::os::unix::fs::FileExt;
        use std::os::unix::io::AsRawFd;
        let dir = std::env::var_os("PBQ_STORE_DIR").expect("PBQ_STORE_DIR must be set");
        let store_path = std::path::PathBuf::from(&dir).join("store-tq3tail.pbqs");
        let store = BlockwiseStore::open(&store_path).unwrap();
        let head = store.blocks()[0];
        let (hoff, hlen) = (head.offset as usize, head.len as usize);
        let q = vec![0.01f32; store.dims()];
        let evict = |store: &BlockwiseStore| {
            if let Ok(f) = std::fs::File::open(&store_path) {
                // SAFETY: fadvise on our own fd, whole file.
                unsafe {
                    libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
                }
            }
        };
        // (a) sequential pread of head section, cold.
        evict(&store);
        let f = std::fs::File::open(&store_path).unwrap();
        let mut buf = vec![0u8; 1 << 20];
        let t0 = std::time::Instant::now();
        let mut done = 0usize;
        while done < hlen {
            let take = buf.len().min(hlen - done);
            f.read_exact_at(&mut buf[..take], (hoff + done) as u64)
                .unwrap();
            done += take;
        }
        let pread_ms = t0.elapsed().as_secs_f64() * 1000.0;
        eprintln!(
            "COLDPROBE pread head {hlen} B in {pread_ms:.1} ms ({:.0} MB/s)",
            hlen as f64 / (pread_ms / 1000.0) / 1e6
        );
        // (b) first scan right after (head now cache-warm from pread).
        let t0 = std::time::Instant::now();
        let top = store.scan_topk(&q, 10).unwrap();
        eprintln!(
            "COLDPROBE scan-after-pread-head: {:.1} ms top0={}",
            t0.elapsed().as_secs_f64() * 1000.0,
            top.first().copied().unwrap_or(u64::MAX)
        );
        // (d) evict, readahead(head) via syscall, then scan.
        evict(&store);
        {
            let f = std::fs::File::open(&store_path).unwrap();
            // SAFETY: readahead on our own fd, validated offsets.
            unsafe {
                libc::readahead(f.as_raw_fd(), hoff as i64, hlen);
            }
        }
        let t0 = std::time::Instant::now();
        let _ = store.scan_topk(&q, 10).unwrap();
        eprintln!(
            "COLDPROBE readahead+scan: {:.1} ms",
            t0.elapsed().as_secs_f64() * 1000.0
        );
        // (c) evict again, first scan fully cold + warm second.
        evict(&store);
        let t0 = std::time::Instant::now();
        let _ = store.scan_topk(&q, 10).unwrap();
        let cold_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let t0 = std::time::Instant::now();
        for _ in 0..10 {
            let _ = store.scan_topk(&q, 10).unwrap();
        }
        let warm_ms = t0.elapsed().as_secs_f64() * 1000.0 / 10.0;
        eprintln!("COLDPROBE pread cold_first={cold_ms:.1} ms warm_avg10={warm_ms:.2} ms");
    }

    /// End-to-end persistence check on a MIRACL dump: build the
    /// TQ3tail store file, reopen it, scan all qrel'd queries.
    /// Anchors are the in-memory harness numbers (int-dot measured
    /// RU 0.9346 / EN 0.9160 recall); gate is anchor − 0.002.
    #[test]
    #[ignore = "needs external corpus dump via PBQ_STORE_DIR"]
    fn blockwise_miracl_eval() {
        let dir = std::env::var_os("PBQ_STORE_DIR").expect("PBQ_STORE_DIR must be set");
        let dir_path = std::path::PathBuf::from(&dir);
        let read_f32 = |name: &str| -> Vec<f32> {
            let bytes = std::fs::read(dir_path.join(name)).unwrap();
            bytes
                .chunks_exact(4)
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect()
        };
        let corpus = read_f32("corpus.bin");
        let queries = read_f32("query.bin");
        let dims = 768usize;
        let rows = corpus.len() / dims;
        let query_rows = queries.len() / dims;
        let corpus_ids: Vec<String> = std::fs::read_to_string(dir_path.join("corpus_ids.tsv"))
            .unwrap()
            .lines()
            .map(|s| s.to_owned())
            .collect();
        let query_ids: Vec<String> = std::fs::read_to_string(dir_path.join("query_ids.tsv"))
            .unwrap()
            .lines()
            .map(|s| s.to_owned())
            .collect();
        assert_eq!(corpus_ids.len(), rows);
        assert_eq!(query_ids.len(), query_rows);
        let id_to_idx: std::collections::HashMap<&str, usize> = corpus_ids
            .iter()
            .enumerate()
            .map(|(i, id)| (id.as_str(), i))
            .collect();
        let qid_to_idx: std::collections::HashMap<&str, usize> = query_ids
            .iter()
            .enumerate()
            .map(|(i, id)| (id.as_str(), i))
            .collect();
        let mut qrels: std::collections::HashMap<usize, Vec<(usize, f64)>> =
            std::collections::HashMap::new();
        for line in std::fs::read_to_string(dir_path.join("qrels.tsv"))
            .unwrap()
            .lines()
        {
            let mut parts = line.split('\t');
            let (Some(q), Some(d), Some(s)) = (parts.next(), parts.next(), parts.next()) else {
                continue;
            };
            if let (Some(&qi), Some(&di)) = (qid_to_idx.get(q), id_to_idx.get(d)) {
                if let Ok(gain) = s.parse::<f64>() {
                    qrels.entry(qi).or_default().push((di, gain));
                }
            }
        }
        let eval_queries: Vec<usize> = (0..query_rows)
            .filter(|qi| qrels.get(qi).is_some_and(|v| !v.is_empty()))
            .collect();

        // Exact tops (parallel; not latency-bearing).
        let exact_tops: Vec<Vec<usize>> = {
            let exact_top10 = |q: &[f32]| -> Vec<usize> {
                let mut scored: Vec<(f64, usize)> = (0..rows)
                    .map(|i| {
                        let d = &corpus[i * dims..(i + 1) * dims];
                        (
                            q.iter()
                                .zip(d.iter())
                                .map(|(a, b)| (*a as f64) * (*b as f64))
                                .sum(),
                            i,
                        )
                    })
                    .collect();
                scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                scored.truncate(10);
                scored.into_iter().map(|(_, i)| i).collect()
            };
            let chunks: Vec<&[usize]> = eval_queries
                .chunks(eval_queries.len().div_ceil(6))
                .collect();
            let parts: Vec<Vec<Vec<usize>>> = std::thread::scope(|scope| {
                let handles: Vec<_> = chunks
                    .iter()
                    .map(|chunk| {
                        let exact_top10 = &exact_top10;
                        let queries_ref = &queries;
                        scope.spawn(move || {
                            chunk
                                .iter()
                                .map(|&qi| exact_top10(&queries_ref[qi * dims..(qi + 1) * dims]))
                                .collect::<Vec<Vec<usize>>>()
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            parts.into_iter().flatten().collect()
        };

        // Build + reopen persistent store.
        let store_path = dir_path.join("store-tq3tail.pbqs");
        let t0 = std::time::Instant::now();
        let size = write_blockwise(&store_path, &corpus, dims, [4, 3, 3]).unwrap();
        let build_s = t0.elapsed().as_secs_f64();
        // PBQ_ASYNC=1 measures the pager-IO async read path
        // (batched completions) instead of the std-file pread.
        let store = if std::env::var_os("PBQ_ASYNC").is_some_and(|v| v != "0") {
            #[cfg(all(unix, feature = "fs"))]
            {
                let io = crate::sync::Arc::new(crate::io::UnixIO::new().unwrap());
                BlockwiseStore::open_async(io, store_path.to_str().unwrap()).unwrap()
            }
            #[cfg(not(all(unix, feature = "fs")))]
            {
                BlockwiseStore::open(&store_path).unwrap()
            }
        } else {
            BlockwiseStore::open(&store_path).unwrap()
        };
        assert_eq!(store.rows(), rows);

        // Cold-cache probe (unix): evict the file's pages from
        // the OS page cache after open+CRC (fadvise DONTNEED on a
        // fresh fd), then time the first scan separately — it
        // reads head+tail sections from disk via pread.
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            if let Ok(f) = std::fs::File::open(&store_path) {
                // SAFETY: fadvise on our own fd, whole file.
                unsafe {
                    libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
                }
            }
        }
        let mut recall_sum = 0.0f64;
        let mut ndcg_sum = 0.0f64;
        let mut lat_ms: Vec<f64> = Vec::with_capacity(eval_queries.len());
        let mut cold_ms = 0.0f64;
        for (qpos, &qi) in eval_queries.iter().enumerate() {
            let tq = std::time::Instant::now();
            let top = store
                .scan_topk(&queries[qi * dims..(qi + 1) * dims], 10)
                .unwrap();
            let elapsed_ms = tq.elapsed().as_secs_f64() * 1000.0;
            if qpos == 0 {
                cold_ms = elapsed_ms;
            }
            lat_ms.push(elapsed_ms);
            let exact = &exact_tops[qpos];
            recall_sum += top
                .iter()
                .filter(|i| exact.contains(&(**i as usize)))
                .count() as f64
                / exact.len() as f64;
            let gains = &qrels[&qi];
            let dcg: f64 = top
                .iter()
                .enumerate()
                .map(|(r, &d)| {
                    let g = gains
                        .iter()
                        .find(|(doc, _)| *doc == d as usize)
                        .map(|(_, g)| *g)
                        .unwrap_or(0.0);
                    g / ((r + 2) as f64).log2()
                })
                .sum();
            let mut ideal: Vec<f64> = gains.iter().map(|(_, g)| *g).collect();
            ideal.sort_by(|a, b| b.total_cmp(a));
            let idcg: f64 = ideal
                .iter()
                .take(10)
                .enumerate()
                .map(|(r, g)| g / ((r + 2) as f64).log2())
                .sum();
            if idcg > 0.0 {
                ndcg_sum += dcg / idcg;
            }
        }
        lat_ms.sort_by(|a, b| a.total_cmp(b));
        let pct = |p: f64| lat_ms[((p * lat_ms.len() as f64) as usize).min(lat_ms.len() - 1)];
        let n = eval_queries.len() as f64;
        let recall = recall_sum / n;
        let ndcg = ndcg_sum / n;
        let rss_mb = std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find(|l| l.starts_with("VmRSS:"))
                    .and_then(|l| l.split_whitespace().nth(1))
                    .and_then(|v| v.parse::<f64>().ok())
                    .map(|kb| kb / 1024.0)
            })
            .unwrap_or(0.0);
        eprintln!(
            "STORE tq3tail file={size} B ({:.1} B/row incl header/footer) build={build_s:.1}s rows={rows} \
             recall@10={recall:.4} ndcg@10={ndcg:.4} scan p50={:.2} ms p95={:.2} ms p99={:.2} ms cold_first={cold_ms:.2} ms RSS={rss_mb:.0} MiB",
            size as f64 / rows as f64,
            pct(0.50),
            pct(0.95),
            pct(0.99)
        );
        let (anchor_r, anchor_n) = if eval_queries.len() > 1000 {
            (0.9343, 0.8455)
        } else {
            (0.9168, 0.7375)
        };
        assert!(
            recall >= anchor_r - 0.002,
            "recall {recall} < anchor {anchor_r}-0.002"
        );
        assert!(
            ndcg >= anchor_n - 0.002,
            "ndcg {ndcg} < anchor {anchor_n}-0.002"
        );
    }
}
