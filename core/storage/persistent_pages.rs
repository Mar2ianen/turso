//! T24.5 persistent compressed pages (opt-in prototype,
//! feature `persistent-compressed-pages`).
//!
//! Versioned page-map format, deliberately *separate* from the
//! SQLite database file format (no pager integration in this
//! slice): a directory of immutable segment files plus a
//! manifest that is the commit point.
//!
//! Segment file v1 (all integers little-endian):
//! - Header (64 B): magic `PCPAGE1\0`, version u32 (=1),
//!   generation u64, page_size u32, frame_count u32,
//!   dir_offset u64, crc32 u32 (over header[0..28] + dir_offset
//!   bytes i.e. header[0..28] and [32..40] — see `header_crc`).
//! - Frames: page_id u64, codec u8 (0=raw, 1=lz4, 2=zstd,
//!   255=tombstone), raw_len u32, comp_len u32, crc32 u32
//!   (over compressed payload; 0 for tombstones), payload.
//! - Directory at `dir_offset`: per frame {page_id u64,
//!   offset u64, comp_len u32, codec u8, pad[3]}. Open reads
//!   only the directory (no payload scans).
//! - Footer (32 B): dir_offset u64, dir_crc32 u32, total_len
//!   u64, end magic `PCE1`.
//!
//! Manifest (32 B + segment list): magic `PCMAN1\0\0`,
//! version u32, generation u64, segment_count u32, then
//! segment generations u64 each, crc32 trailing. Published by
//! tmp+fsync+rename+dirsync — the rename is the commit point,
//! exactly like the PBQ tx store. A crash before it leaves an
//! orphan segment (GC'd at open); a torn manifest or segment
//! directory fails closed at open; a torn frame payload fails
//! at read with `Corrupt` (per-page CRC), other pages intact.
//!
//! Codec choice per page at stage time: best available library
//! codec (lz4_flex preferred for speed, zstd when only it is
//! compiled); pages that do not shrink are stored raw.
//! Compaction merges live pages into one segment when the
//! live-segment count exceeds `AUTO_COMPACT_SEGMENTS`.
//!
//! Scope boundary: standalone page store with the same
//! commit-point discipline as the pager WAL protocol, but no
//! SQLite-format/pager integration yet — that is the follow-up
//! once this format's measurements (disk bytes vs RAM tier,
//! read latency) justify it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::alloc::Vec;
use crate::vector::blockwise_store::crc32;

const SEG_MAGIC: [u8; 8] = *b"PCPAGE1\0";
const SEG_VERSION: u32 = 1;
const HEADER_LEN: usize = 64;
const FOOTER_LEN: usize = 24;
const END_MAGIC: [u8; 4] = *b"PCE1";
const MANIFEST_MAGIC: [u8; 8] = *b"PCMAN1\0\0";
const MANIFEST_VERSION: u32 = 1;
const AUTO_COMPACT_SEGMENTS: usize = 8;

const CODEC_RAW: u8 = 0;
const CODEC_LZ4: u8 = 1;
const CODEC_ZSTD: u8 = 2;
const CODEC_TOMBSTONE: u8 = 255;

#[derive(Debug)]
pub enum PersistError {
    Io(std::io::Error),
    Corrupt(&'static str),
    BadMagic,
    UnsupportedVersion(u32),
    DimensionMismatch,
}

impl std::fmt::Display for PersistError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "persistent pages io: {e}"),
            Self::Corrupt(m) => write!(f, "persistent pages corrupt: {m}"),
            Self::BadMagic => write!(f, "persistent pages bad magic"),
            Self::UnsupportedVersion(v) => write!(f, "persistent pages version {v} unsupported"),
            Self::DimensionMismatch => write!(f, "persistent pages dimension mismatch"),
        }
    }
}

impl From<std::io::Error> for PersistError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

pub type PersistResult<T> = Result<T, PersistError>;

#[derive(Clone, Copy)]
struct PageLoc {
    seg_gen: u64,
    offset: u64,
    comp_len: u32,
    raw_len: u32,
    codec: u8,
    crc: u32,
}

struct StagedFrame {
    codec: u8,
    raw_len: u32,
    payload: Vec<u8>,
}

pub struct PersistentPages {
    dir: PathBuf,
    page_size: usize,
    gen: u64,
    live_segments: Vec<u64>,
    index: BTreeMap<u64, PageLoc>,
    pending: BTreeMap<u64, Option<StagedFrame>>,
}

fn seg_filename(gen: u64) -> String {
    format!("seg-{gen:020}.pcp")
}

fn fsync_dir(dir: &Path) -> PersistResult<()> {
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

fn header_crc(h: &[u8]) -> u32 {
    // CRC over magic..dir_offset-end excluding the crc field
    // itself (bytes 28..32): compute over the two spans.
    let mut buf: Vec<u8> = Vec::with_capacity(40);
    buf.extend_from_slice(&h[0..28]);
    buf.extend_from_slice(&h[32..40]);
    crc32(&buf)
}

fn read_exact_at(file: &std::fs::File, offset: u64, buf: &mut [u8]) -> PersistResult<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.read_exact_at(buf, offset)?;
    }
    #[cfg(not(unix))]
    {
        use std::io::{Read, Seek, SeekFrom};
        let mut f = file;
        f.seek(SeekFrom::Start(offset))?;
        f.read_exact(buf)?;
    }
    Ok(())
}

fn compress_page(raw: &[u8]) -> (u8, Vec<u8>) {
    #[cfg(feature = "compressed-page-cache-lz4")]
    {
        let c = crate::storage::compressed_tier::compress_lz4(raw);
        if c.len() < raw.len() {
            return (CODEC_LZ4, c);
        }
    }
    #[cfg(feature = "compressed-page-cache-zstd")]
    {
        let c = crate::storage::compressed_tier::compress_zstd(raw);
        if c.len() < raw.len() {
            return (CODEC_ZSTD, c);
        }
    }
    #[cfg(not(any(
        feature = "compressed-page-cache-lz4",
        feature = "compressed-page-cache-zstd"
    )))]
    {
        let _ = raw;
    }
    (CODEC_RAW, raw.to_vec())
}

fn decompress_page(codec: u8, payload: &[u8], raw_len: usize) -> PersistResult<Vec<u8>> {
    match codec {
        CODEC_RAW => {
            if payload.len() != raw_len {
                return Err(PersistError::Corrupt("raw frame length mismatch"));
            }
            Ok(payload.to_vec())
        }
        #[cfg(feature = "compressed-page-cache-lz4")]
        CODEC_LZ4 => crate::storage::compressed_tier::decompress_lz4(payload, raw_len)
            .ok_or(PersistError::Corrupt("lz4 decode failed")),
        #[cfg(feature = "compressed-page-cache-zstd")]
        CODEC_ZSTD => crate::storage::compressed_tier::decompress_zstd(payload, raw_len)
            .ok_or(PersistError::Corrupt("zstd decode failed")),
        _ => Err(PersistError::Corrupt("codec unavailable in this build")),
    }
}

impl PersistentPages {
    /// Create a fresh store (gen 0, empty manifest) in `dir`.
    pub fn create(dir: &Path, page_size: usize) -> PersistResult<Self> {
        if page_size == 0 || page_size > 65536 {
            return Err(PersistError::DimensionMismatch);
        }
        std::fs::create_dir_all(dir)?;
        if dir.join("manifest").exists() {
            return Err(PersistError::Corrupt(
                "store already exists (manifest present)",
            ));
        }
        let store = Self {
            dir: dir.to_path_buf(),
            page_size,
            gen: 0,
            live_segments: Vec::new(),
            index: BTreeMap::new(),
            pending: BTreeMap::new(),
        };
        store.write_manifest(0, &[])?;
        Ok(store)
    }

    /// Recover: validate manifest + segment directories, build
    /// the page map, GC orphan segments/tmps not in the manifest.
    pub fn open(dir: &Path, page_size: usize) -> PersistResult<Self> {
        let (gen, segments) = Self::read_manifest(dir)?;
        let mut index: BTreeMap<u64, PageLoc> = BTreeMap::new();
        for &seg_gen in &segments {
            let path = dir.join(seg_filename(seg_gen));
            let entries = Self::read_segment_dir(&path)?;
            for (page_id, loc) in entries {
                if loc.codec == CODEC_TOMBSTONE {
                    index.remove(&page_id);
                } else {
                    index.insert(page_id, loc);
                }
            }
        }
        let mut store = Self {
            dir: dir.to_path_buf(),
            page_size,
            gen,
            live_segments: segments,
            index,
            pending: BTreeMap::new(),
        };
        store.gc_orphans()?;
        Ok(store)
    }

    fn read_manifest(dir: &Path) -> PersistResult<(u64, Vec<u64>)> {
        let data = std::fs::read(dir.join("manifest"))?;
        if data.len() < 28 || data[0..8] != MANIFEST_MAGIC {
            return Err(PersistError::BadMagic);
        }
        let stored = u32::from_le_bytes(
            data[data.len() - 4..]
                .try_into()
                .map_err(|_| PersistError::Corrupt("manifest crc field"))?,
        );
        if stored != crc32(&data[..data.len() - 4]) {
            return Err(PersistError::Corrupt("manifest crc mismatch"));
        }
        let version = u32::from_le_bytes(data[8..12].try_into().unwrap());
        if version != MANIFEST_VERSION {
            return Err(PersistError::UnsupportedVersion(version));
        }
        let gen = u64::from_le_bytes(data[12..20].try_into().unwrap());
        let count = u32::from_le_bytes(data[20..24].try_into().unwrap()) as usize;
        let mut segs = Vec::with_capacity(count);
        let mut pos = 24usize;
        for _ in 0..count {
            let b = data
                .get(pos..pos + 8)
                .ok_or(PersistError::Corrupt("manifest truncated"))?;
            segs.push(u64::from_le_bytes(b.try_into().unwrap()));
            pos += 8;
        }
        if pos != data.len() - 4 {
            return Err(PersistError::Corrupt("manifest length mismatch"));
        }
        Ok((gen, segs))
    }

    fn write_manifest(&self, gen: u64, segments: &[u64]) -> PersistResult<()> {
        let mut buf: Vec<u8> = Vec::new();
        buf.extend_from_slice(&MANIFEST_MAGIC);
        buf.extend_from_slice(&MANIFEST_VERSION.to_le_bytes());
        buf.extend_from_slice(&gen.to_le_bytes());
        buf.extend_from_slice(&(segments.len() as u32).to_le_bytes());
        for s in segments {
            buf.extend_from_slice(&s.to_le_bytes());
        }
        let crc = crc32(&buf);
        buf.extend_from_slice(&crc.to_le_bytes());
        let tmp = self
            .dir
            .join(format!("manifest.tmp-{}", std::process::id()));
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&buf)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, self.dir.join("manifest"))?;
        fsync_dir(&self.dir)
    }

    fn read_segment_dir(path: &Path) -> PersistResult<Vec<(u64, PageLoc)>> {
        let file = std::fs::File::open(path)?;
        let flen = file.metadata()?.len() as usize;
        if flen < HEADER_LEN + FOOTER_LEN {
            return Err(PersistError::Corrupt("segment too short"));
        }
        let mut header = [0u8; HEADER_LEN];
        read_exact_at(&file, 0, &mut header)?;
        if header[0..8] != SEG_MAGIC {
            return Err(PersistError::BadMagic);
        }
        let version = u32::from_le_bytes(header[8..12].try_into().unwrap());
        if version != SEG_VERSION {
            return Err(PersistError::UnsupportedVersion(version));
        }
        let stored_crc = u32::from_le_bytes(header[28..32].try_into().unwrap());
        if stored_crc != header_crc(&header) {
            return Err(PersistError::Corrupt("segment header crc mismatch"));
        }
        let gen = u64::from_le_bytes(header[12..20].try_into().unwrap());
        let frame_count = u32::from_le_bytes(header[24..28][0..4].try_into().unwrap()) as usize;
        let dir_offset = u64::from_le_bytes(header[32..40].try_into().unwrap()) as usize;
        let mut footer = [0u8; FOOTER_LEN];
        read_exact_at(&file, (flen - FOOTER_LEN) as u64, &mut footer)?;
        if footer[20..24] != END_MAGIC {
            return Err(PersistError::Corrupt("segment footer magic mismatch"));
        }
        let f_dir_offset = u64::from_le_bytes(footer[0..8].try_into().unwrap()) as usize;
        let f_dir_crc = u32::from_le_bytes(footer[8..12].try_into().unwrap());
        let total_len = u64::from_le_bytes(footer[12..20].try_into().unwrap()) as usize;
        if f_dir_offset != dir_offset || f_dir_offset > flen - FOOTER_LEN || total_len != flen {
            return Err(PersistError::Corrupt("segment footer/dir mismatch"));
        }
        let dir_len = frame_count * 21;
        if dir_offset + dir_len != flen - FOOTER_LEN {
            return Err(PersistError::Corrupt("segment directory length mismatch"));
        }
        let mut dirbuf = vec![0u8; dir_len];
        read_exact_at(&file, dir_offset as u64, &mut dirbuf)?;
        if crc32(&dirbuf) != f_dir_crc {
            return Err(PersistError::Corrupt("segment directory crc mismatch"));
        }
        let mut out = Vec::with_capacity(frame_count);
        for i in 0..frame_count {
            let at = i * 21;
            let page_id = u64::from_le_bytes(dirbuf[at..at + 8].try_into().unwrap());
            let offset = u64::from_le_bytes(dirbuf[at + 8..at + 16].try_into().unwrap());
            let comp_len = u32::from_le_bytes(dirbuf[at + 16..at + 20].try_into().unwrap());
            let codec = dirbuf[at + 20];
            out.push((
                page_id,
                PageLoc {
                    seg_gen: gen,
                    offset,
                    comp_len,
                    raw_len: 0, // filled from frame header on read
                    codec,
                    crc: 0,
                },
            ));
        }
        Ok(out)
    }

    fn gc_orphans(&mut self) -> PersistResult<()> {
        let live: std::collections::HashSet<u64> = self.live_segments.iter().copied().collect();
        let mut removed = false;
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let is_tmp = name.starts_with("manifest.tmp-") || name.contains(".tmp-");
            let orphan_seg = name
                .strip_prefix("seg-")
                .and_then(|r| r.strip_suffix(".pcp"))
                .and_then(|n| n.parse::<u64>().ok())
                .map(|g| !live.contains(&g))
                .unwrap_or(false);
            if (is_tmp || orphan_seg) && std::fs::remove_file(entry.path()).is_ok() {
                removed = true;
            }
        }
        if removed {
            fsync_dir(&self.dir)?;
        }
        Ok(())
    }

    pub fn generation(&self) -> u64 {
        self.gen
    }

    pub fn live_pages(&self) -> usize {
        self.index.len()
    }

    pub fn page_ids(&self) -> Vec<u64> {
        self.index.keys().copied().collect()
    }

    /// Stage a page write (compressed per codec policy).
    /// `data.len()` must be <= page_size.
    pub fn put_page(&mut self, page_id: u64, data: &[u8]) -> PersistResult<()> {
        if data.len() > self.page_size {
            return Err(PersistError::DimensionMismatch);
        }
        let (codec, payload) = compress_page(data);
        self.pending.insert(
            page_id,
            Some(StagedFrame {
                codec,
                raw_len: data.len() as u32,
                payload,
            }),
        );
        Ok(())
    }

    pub fn delete_page(&mut self, page_id: u64) {
        self.pending.insert(page_id, None);
    }

    /// Write pending pages as a new immutable segment and
    /// publish it via the manifest (the commit point).
    /// Returns the new generation.
    pub fn commit(&mut self) -> PersistResult<u64> {
        if self.pending.is_empty() {
            return Ok(self.gen);
        }
        let new_gen = self.gen + 1;
        let frames: Vec<(u64, Option<StagedFrame>)> =
            std::mem::take(&mut self.pending).into_iter().collect();
        self.write_segment(new_gen, &frames)?;
        let mut segments = self.live_segments.clone();
        segments.push(new_gen);
        // Commit point: manifest flip.
        self.write_manifest(new_gen, &segments)?;
        self.gen = new_gen;
        self.live_segments = segments;
        for (page_id, frame) in &frames {
            match frame {
                Some(f) => {
                    self.index.insert(
                        *page_id,
                        PageLoc {
                            seg_gen: new_gen,
                            offset: 0, // recomputed below from directory read
                            comp_len: f.payload.len() as u32,
                            raw_len: f.raw_len,
                            codec: f.codec,
                            crc: crc32(&f.payload),
                        },
                    );
                }
                None => {
                    self.index.remove(page_id);
                }
            }
        }
        // Refresh offsets from the written directory (single
        // source of truth for frame locations).
        self.rebuild_index()?;
        if self.live_segments.len() > AUTO_COMPACT_SEGMENTS {
            self.compact()?;
        }
        Ok(self.gen)
    }

    fn rebuild_index(&mut self) -> PersistResult<()> {
        let mut index: BTreeMap<u64, PageLoc> = BTreeMap::new();
        for &seg_gen in &self.live_segments.clone() {
            let path = self.dir.join(seg_filename(seg_gen));
            for (page_id, loc) in Self::read_segment_dir(&path)? {
                if loc.codec == CODEC_TOMBSTONE {
                    index.remove(&page_id);
                } else {
                    index.insert(page_id, loc);
                }
            }
        }
        self.index = index;
        Ok(())
    }

    fn write_segment(&self, gen: u64, frames: &[(u64, Option<StagedFrame>)]) -> PersistResult<()> {
        let mut buf: Vec<u8> = vec![0; HEADER_LEN];
        let mut dirents: Vec<(u64, u64, u32, u8)> = Vec::with_capacity(frames.len());
        for (page_id, frame) in frames {
            let offset = buf.len() as u64;
            match frame {
                Some(f) => {
                    buf.extend_from_slice(&page_id.to_le_bytes());
                    buf.push(f.codec);
                    buf.extend_from_slice(&f.raw_len.to_le_bytes());
                    buf.extend_from_slice(&(f.payload.len() as u32).to_le_bytes());
                    buf.extend_from_slice(&crc32(&f.payload).to_le_bytes());
                    buf.extend_from_slice(&f.payload);
                    dirents.push((*page_id, offset, f.payload.len() as u32, f.codec));
                }
                None => {
                    buf.extend_from_slice(&page_id.to_le_bytes());
                    buf.push(CODEC_TOMBSTONE);
                    buf.extend_from_slice(&0u32.to_le_bytes());
                    buf.extend_from_slice(&0u32.to_le_bytes());
                    buf.extend_from_slice(&0u32.to_le_bytes());
                    dirents.push((*page_id, offset, 0, CODEC_TOMBSTONE));
                }
            }
        }
        let dir_offset = buf.len() as u64;
        let mut dirbuf: Vec<u8> = Vec::with_capacity(dirents.len() * 21);
        for (page_id, offset, comp_len, codec) in &dirents {
            dirbuf.extend_from_slice(&page_id.to_le_bytes());
            dirbuf.extend_from_slice(&offset.to_le_bytes());
            dirbuf.extend_from_slice(&comp_len.to_le_bytes());
            dirbuf.push(*codec);
        }
        buf.extend_from_slice(&dirbuf);
        let dir_crc = crc32(&dirbuf);
        // Header (crc last over the two spans in header_crc).
        buf[0..8].copy_from_slice(&SEG_MAGIC);
        buf[8..12].copy_from_slice(&SEG_VERSION.to_le_bytes());
        buf[12..20].copy_from_slice(&gen.to_le_bytes());
        buf[20..24].copy_from_slice(&(self.page_size as u32).to_le_bytes());
        buf[24..28].copy_from_slice(&(frames.len() as u32).to_le_bytes());
        buf[32..40].copy_from_slice(&dir_offset.to_le_bytes());
        let hcrc = header_crc(&buf[0..HEADER_LEN]);
        buf[28..32].copy_from_slice(&hcrc.to_le_bytes());
        // Footer.
        let total_len = (buf.len() + FOOTER_LEN) as u64;
        buf.extend_from_slice(&dir_offset.to_le_bytes());
        buf.extend_from_slice(&dir_crc.to_le_bytes());
        buf.extend_from_slice(&total_len.to_le_bytes());
        buf.extend_from_slice(&END_MAGIC);

        let final_path = self.dir.join(seg_filename(gen));
        let tmp_path = self
            .dir
            .join(format!("seg-{gen:020}.pcp.tmp-{}", std::process::id()));
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&tmp_path)?;
            f.write_all(&buf)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp_path, &final_path)?;
        fsync_dir(&self.dir)
    }

    /// Merge all live pages into a single new segment and
    /// publish it; old segments are deleted after the flip.
    pub fn compact(&mut self) -> PersistResult<()> {
        if self.live_segments.len() <= 1 {
            return Ok(());
        }
        // Snapshot live pages through the read path (CRC-checked).
        let mut frames: Vec<(u64, Option<StagedFrame>)> = Vec::new();
        for &page_id in self.index.keys() {
            if let Some(data) = self.get_page(page_id)? {
                let (codec, payload) = compress_page(&data);
                frames.push((
                    page_id,
                    Some(StagedFrame {
                        codec,
                        raw_len: data.len() as u32,
                        payload,
                    }),
                ));
            }
        }
        let new_gen = self.gen + 1;
        self.write_segment(new_gen, &frames)?;
        self.write_manifest(new_gen, &[new_gen])?;
        let old = std::mem::replace(&mut self.live_segments, vec![new_gen]);
        self.gen = new_gen;
        for g in old {
            let _ = std::fs::remove_file(self.dir.join(seg_filename(g)));
        }
        fsync_dir(&self.dir)?;
        self.rebuild_index()
    }

    /// Read and verify a page (CRC-checked decompression).
    /// Returns None for absent/tombstoned pages.
    pub fn get_page(&self, page_id: u64) -> PersistResult<Option<Vec<u8>>> {
        let Some(loc) = self.index.get(&page_id) else {
            return Ok(None);
        };
        // Pending deletes shadow committed state in-callers that
        // check `pending` first; get_page reads committed state.
        let path = self.dir.join(seg_filename(loc.seg_gen));
        let file = std::fs::File::open(&path)?;
        // Frame header: page_id(8) codec(1) raw_len(4) comp_len(4) crc(4) = 21 B.
        let mut fh = [0u8; 21];
        read_exact_at(&file, loc.offset, &mut fh)?;
        let codec = fh[8];
        if codec != loc.codec {
            return Err(PersistError::Corrupt("frame codec mismatch with directory"));
        }
        let raw_len = u32::from_le_bytes(fh[9..13].try_into().unwrap()) as usize;
        let comp_len = u32::from_le_bytes(fh[13..17].try_into().unwrap()) as usize;
        let crc = u32::from_le_bytes(fh[17..21].try_into().unwrap());
        if comp_len != loc.comp_len as usize {
            return Err(PersistError::Corrupt(
                "frame length mismatch with directory",
            ));
        }
        let mut payload = vec![0u8; comp_len];
        read_exact_at(&file, loc.offset + 21, &mut payload)?;
        if crc32(&payload) != crc {
            return Err(PersistError::Corrupt("frame payload crc mismatch"));
        }
        Ok(Some(decompress_page(codec, &payload, raw_len)?))
    }

    /// Total on-disk bytes of live segment files + manifest.
    pub fn disk_bytes(&self) -> usize {
        let mut total = 0usize;
        for &g in &self.live_segments {
            if let Ok(m) = std::fs::metadata(self.dir.join(seg_filename(g))) {
                total += m.len() as usize;
            }
        }
        if let Ok(m) = std::fs::metadata(self.dir.join("manifest")) {
            total += m.len() as usize;
        }
        total
    }

    #[cfg(test)]
    fn page_codec(&self, page_id: u64) -> Option<u8> {
        self.index.get(&page_id).map(|l| l.codec)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "pcpages-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    fn page(seed: u8, len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| seed.wrapping_add((i % 251) as u8))
            .collect()
    }

    #[test]
    fn roundtrip_overwrite_delete_and_reopen() {
        let dir = tmp_dir("rt");
        let mut pp = PersistentPages::create(&dir, 4096).unwrap();
        for id in 1..=50u64 {
            pp.put_page(id, &page(id as u8, 4096)).unwrap();
        }
        pp.commit().unwrap();
        assert_eq!(pp.get_page(7).unwrap().unwrap(), page(7, 4096));
        // Overwrite + delete across generations.
        pp.put_page(7, &page(200, 4096)).unwrap();
        pp.delete_page(8);
        pp.commit().unwrap();
        assert_eq!(pp.get_page(7).unwrap().unwrap(), page(200, 4096));
        assert!(pp.get_page(8).unwrap().is_none());
        drop(pp);
        let pp2 = PersistentPages::open(&dir, 4096).unwrap();
        assert_eq!(pp2.live_pages(), 49);
        assert_eq!(pp2.get_page(7).unwrap().unwrap(), page(200, 4096));
        assert!(pp2.get_page(8).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn orphan_segment_from_crash_ignored_and_gc() {
        let dir = tmp_dir("orphan");
        let mut pp = PersistentPages::create(&dir, 4096).unwrap();
        pp.put_page(1, &page(1, 4096)).unwrap();
        pp.commit().unwrap();
        let committed = pp.generation();
        drop(pp);
        // Simulate crash after segment rename, before manifest
        // publish: an unreferenced future generation file exists.
        let src = std::fs::read(dir.join(seg_filename(committed))).unwrap();
        std::fs::write(dir.join(seg_filename(committed + 9)), &src).unwrap();
        let pp2 = PersistentPages::open(&dir, 4096).unwrap();
        assert_eq!(pp2.generation(), committed);
        assert_eq!(pp2.get_page(1).unwrap().unwrap(), page(1, 4096));
        assert!(
            !dir.join(seg_filename(committed + 9)).exists(),
            "orphan segment GC'd at open"
        );
        // Torn manifest fails closed.
        std::fs::write(dir.join("manifest"), b"PCMAN").unwrap();
        assert!(PersistentPages::open(&dir, 4096).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_frame_detected_other_pages_intact() {
        let dir = tmp_dir("corrupt");
        let mut pp = PersistentPages::create(&dir, 4096).unwrap();
        pp.put_page(1, &page(1, 4096)).unwrap();
        pp.put_page(2, &page(2, 4096)).unwrap();
        pp.commit().unwrap();
        let gen = pp.generation();
        drop(pp);
        // Flip a payload byte in the first frame.
        let path = dir.join(seg_filename(gen));
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[HEADER_LEN + 21] ^= 0xff;
        std::fs::write(&path, &bytes).unwrap();
        let pp2 = PersistentPages::open(&dir, 4096).unwrap();
        assert!(
            matches!(pp2.get_page(1), Err(PersistError::Corrupt(_))),
            "corrupt frame must error, got variable result"
        );
        assert_eq!(pp2.get_page(2).unwrap().unwrap(), page(2, 4096));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compaction_preserves_live_pages_and_shrinks() {
        let dir = tmp_dir("compact");
        let mut pp = PersistentPages::create(&dir, 4096).unwrap();
        for round in 0..10u64 {
            for id in 1..=20u64 {
                pp.put_page(id, &page((round * 20 + id) as u8, 4096))
                    .unwrap();
            }
            pp.commit().unwrap();
        }
        let before = pp.disk_bytes();
        pp.compact().unwrap();
        let after = pp.disk_bytes();
        assert!(after < before, "compaction shrinks: {before} -> {after}");
        assert_eq!(pp.live_segments.len(), 1);
        for id in 1..=20u64 {
            assert_eq!(
                pp.get_page(id).unwrap().unwrap(),
                page((9 * 20 + id) as u8, 4096)
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(feature = "compressed-page-cache-lz4")]
    fn incompressible_pages_stored_raw() {
        let dir = tmp_dir("raw");
        let mut pp = PersistentPages::create(&dir, 4096).unwrap();
        let mut s = 0x1234_5678u64;
        let random: Vec<u8> = (0..4096)
            .map(|_| {
                s = s
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (s >> 56) as u8
            })
            .collect();
        pp.put_page(1, &random).unwrap();
        pp.commit().unwrap();
        assert_eq!(pp.page_codec(1), Some(CODEC_RAW));
        assert_eq!(pp.get_page(1).unwrap().unwrap(), random);
        // Patterned page compresses.
        pp.put_page(2, &page(3, 4096)).unwrap();
        pp.commit().unwrap();
        assert_eq!(pp.page_codec(2), Some(CODEC_LZ4));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "Anatase persistent-vs-RAM-tier A/B: needs page_samples via ANATASE_PAGES_DIR"]
    fn persist_vs_ram_tier_anatase() {
        let dir = std::env::var_os("ANATASE_PAGES_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/srv/storage/research/work/anatase-copy"));
        let data = std::fs::read(dir.join("page_samples.bin")).expect("page_samples.bin");
        let cats = std::fs::read_to_string(dir.join("page_samples.tsv")).expect("tsv");
        let cat_of: Vec<&str> = cats
            .lines()
            .map(|l| l.split('\t').next().unwrap_or(""))
            .collect();
        assert_eq!(data.len(), cat_of.len() * 4096);
        // Persistent store (temp dir under target tmp).
        let pdir = tmp_dir("anatase-ab");
        let mut pp = PersistentPages::create(&pdir, 4096).unwrap();
        let t0 = std::time::Instant::now();
        for (i, page) in data.chunks_exact(4096).enumerate() {
            pp.put_page(i as u64 + 1, page).unwrap();
        }
        pp.commit().unwrap();
        let put_s = t0.elapsed().as_secs_f64();
        let disk = pp.disk_bytes();
        let t0 = std::time::Instant::now();
        let mut ok = 0usize;
        for (i, page) in data.chunks_exact(4096).enumerate() {
            if pp.get_page(i as u64 + 1).unwrap().as_deref() == Some(page) {
                ok += 1;
            }
        }
        let get_s = t0.elapsed().as_secs_f64();
        let n = cat_of.len() as f64;
        eprintln!(
            "PERSIST anatase pages={} disk_bytes={} ({:.1} B/page) put={:.2}MB/s get={:.0}MB/s verified={ok}",
            cat_of.len(),
            disk,
            disk as f64 / n.max(1.0),
            (n * 4096.0) / put_s / 1e6,
            (n * 4096.0) / get_s / 1e6,
        );
        assert_eq!(ok, cat_of.len());
        // RAM tier equivalent over identical pages.
        #[cfg(feature = "compressed-page-cache")]
        {
            use crate::storage::compressed_tier::CompressedTier;
            use crate::storage::page_cache::PageCacheKey;
            let mut tier = CompressedTier::new(1 << 30);
            let mut admitted = 0usize;
            for (i, page) in data.chunks_exact(4096).enumerate() {
                if tier.retain(PageCacheKey::new(i + 1), page, None) {
                    admitted += 1;
                }
            }
            eprintln!(
                "RAMTIER anatase pages={} admitted={} charged_bytes={} ({:.1} B/admitted-page)",
                cat_of.len(),
                admitted,
                tier.bytes(),
                tier.bytes() as f64 / admitted.max(1) as f64,
            );
        }
        let _ = std::fs::remove_dir_all(&pdir);
    }
}
