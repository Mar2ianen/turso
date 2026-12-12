//! Independent in-memory format probes for T20. Not a persistent Turso codec.
pub mod compact;
pub mod relative;
use serde_json::Value;
use std::collections::HashMap;

const SORTED: u8 = 6;
const HASH: u8 = 7;
const SMALL: u8 = 8;
const SEQUENTIAL: u8 = 9;
const ARRAY_INDEXED: u8 = 10;
const ARRAY_SEQUENTIAL: u8 = 14;

#[derive(Clone, Copy, Debug)]
pub enum Layout {
    SortedDirectory,
    HashDirectory,
    Adaptive,
    LazySideIndex,
}
#[derive(Clone, Debug)]
pub enum PathItem<'a> {
    Key(&'a str),
    Index(usize),
}
#[derive(Debug)]
pub enum Error {
    TooLarge,
    Malformed,
    WrongKind,
}

#[derive(Debug)]
pub struct Document {
    pub bytes: Vec<u8>,
    layout: Layout,
    side: HashMap<u32, SideIndex>,
}
#[derive(Debug)]
enum SideIndex {
    Object(HashMap<String, u32>),
    Array(Vec<u32>),
}

impl Document {
    pub fn encode(value: &Value, layout: Layout) -> Result<Self, Error> {
        let mut bytes = if matches!(layout, Layout::LazySideIndex) {
            Vec::new()
        } else {
            vec![b'J', b'X', b'2', b'0', 1]
        };
        if matches!(layout, Layout::LazySideIndex) {
            encode_sqlite_jsonb(value, &mut bytes)?;
        } else {
            encode_node(value, layout, &mut bytes)?;
        }
        Ok(Self {
            bytes,
            layout,
            side: HashMap::new(),
        })
    }
    pub fn lookup(&mut self, path: &[PathItem<'_>]) -> Result<Option<Value>, Error> {
        let sqlite = matches!(self.layout, Layout::LazySideIndex);
        if !sqlite && self.bytes.get(..5) != Some(&b"JX20\x01"[..]) {
            return Err(Error::Malformed);
        }
        let mut at = if sqlite { 0 } else { 5 };
        for part in path {
            let Some(next) = self.child_offset(at, part)? else {
                return Ok(None);
            };
            at = next;
        }
        if sqlite {
            decode_sqlite_node(&self.bytes, at as usize).map(Some)
        } else {
            decode_node(&self.bytes, at as usize).map(Some)
        }
    }
    fn child_offset(&mut self, at: u32, part: &PathItem<'_>) -> Result<Option<u32>, Error> {
        let bytes = &self.bytes;
        let sqlite = matches!(self.layout, Layout::LazySideIndex);
        let mut tag = *bytes.get(at as usize).ok_or(Error::Malformed)?;
        if sqlite {
            tag &= 15;
        }
        match (tag, part) {
            (12, PathItem::Key(key)) if sqlite => {
                if !self.side.contains_key(&at) {
                    let index = build_sqlite_object_side_index(bytes, at)?;
                    self.side.insert(at, SideIndex::Object(index));
                }
                match self.side.get(&at).unwrap() {
                    SideIndex::Object(index) => Ok(index.get(*key).copied()),
                    _ => Err(Error::Malformed),
                }
            }
            (11, PathItem::Index(i)) if sqlite => {
                if !self.side.contains_key(&at) {
                    let offsets = build_sqlite_array_side_index(bytes, at)?;
                    self.side.insert(at, SideIndex::Array(offsets));
                }
                match self.side.get(&at).unwrap() {
                    SideIndex::Array(offsets) => Ok(offsets.get(*i).copied()),
                    _ => Err(Error::Malformed),
                }
            }
            (SORTED, PathItem::Key(key)) if !sqlite => sorted_lookup(bytes, at, key),
            (HASH, PathItem::Key(key)) if !sqlite => hash_lookup(bytes, at, key),
            (SMALL, PathItem::Key(key)) if !sqlite => sequential_object_lookup(bytes, at, key),
            (SEQUENTIAL, PathItem::Key(key)) if !sqlite => {
                if !self.side.contains_key(&at) {
                    let index = build_object_side_index(bytes, at)?;
                    self.side.insert(at, SideIndex::Object(index));
                }
                match self.side.get(&at).unwrap() {
                    SideIndex::Object(index) => Ok(index.get(*key).copied()),
                    _ => Err(Error::Malformed),
                }
            }
            (ARRAY_INDEXED, PathItem::Index(i)) if !sqlite => array_indexed(bytes, at, *i),
            (ARRAY_SEQUENTIAL, PathItem::Index(i)) if !sqlite => {
                if !self.side.contains_key(&at) {
                    let offsets = build_array_side_index(bytes, at)?;
                    self.side.insert(at, SideIndex::Array(offsets));
                }
                match self.side.get(&at).unwrap() {
                    SideIndex::Array(offsets) => Ok(offsets.get(*i).copied()),
                    _ => Err(Error::Malformed),
                }
            }
            (SORTED | HASH | SMALL | SEQUENTIAL, PathItem::Index(_)) if !sqlite => Ok(None),
            (ARRAY_INDEXED | ARRAY_SEQUENTIAL, PathItem::Key(_)) if !sqlite => Ok(None),
            (_, _) => Ok(None),
        }
    }
}

fn u32_at(b: &[u8], p: usize) -> Result<u32, Error> {
    let x = b
        .get(p..p.checked_add(4).ok_or(Error::Malformed)?)
        .ok_or(Error::Malformed)?;
    Ok(u32::from_le_bytes(
        x.try_into().map_err(|_| Error::Malformed)?,
    ))
}
fn u64_at(b: &[u8], p: usize) -> Result<u64, Error> {
    let x = b
        .get(p..p.checked_add(8).ok_or(Error::Malformed)?)
        .ok_or(Error::Malformed)?;
    Ok(u64::from_le_bytes(
        x.try_into().map_err(|_| Error::Malformed)?,
    ))
}
fn checked_region_end(b: &[u8], start: usize, count: usize, stride: usize) -> Result<usize, Error> {
    let bytes = count.checked_mul(stride).ok_or(Error::Malformed)?;
    let end = start.checked_add(bytes).ok_or(Error::Malformed)?;
    if end > b.len() {
        return Err(Error::Malformed);
    }
    Ok(end)
}
fn check_min_items(b: &[u8], start: usize, count: usize, min_bytes: usize) -> Result<(), Error> {
    let remaining = b.len().checked_sub(start).ok_or(Error::Malformed)?;
    if count > remaining / min_bytes {
        return Err(Error::Malformed);
    }
    Ok(())
}
fn put_u32(b: &mut Vec<u8>, n: usize) -> Result<(), Error> {
    b.extend_from_slice(&u32::try_from(n).map_err(|_| Error::TooLarge)?.to_le_bytes());
    Ok(())
}
fn set_u32(b: &mut [u8], p: usize, n: usize) -> Result<(), Error> {
    b.get_mut(p..p + 4)
        .ok_or(Error::Malformed)?
        .copy_from_slice(&u32::try_from(n).map_err(|_| Error::TooLarge)?.to_le_bytes());
    Ok(())
}
fn key_order(a: &str, b: &str) -> std::cmp::Ordering {
    a.len()
        .cmp(&b.len())
        .then_with(|| a.as_bytes().cmp(b.as_bytes()))
}
fn hash_key(key: &str) -> u64 {
    key.as_bytes().iter().fold(0xcbf29ce484222325u64, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x100000001b3)
    })
}

fn sqlite_header(tag: u8, len: usize, out: &mut Vec<u8>) -> Result<(), Error> {
    if len <= 11 {
        out.push((tag & 15) | ((len as u8) << 4));
    } else if len <= u8::MAX as usize {
        out.push((tag & 15) | (12 << 4));
        out.push(len as u8);
    } else if len <= u16::MAX as usize {
        out.push((tag & 15) | (13 << 4));
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else if len <= u32::MAX as usize {
        out.push((tag & 15) | (14 << 4));
        out.extend_from_slice(&(len as u32).to_be_bytes());
    } else {
        out.push((tag & 15) | (15 << 4));
        out.extend_from_slice(&(u64::try_from(len).map_err(|_| Error::TooLarge)?).to_be_bytes());
    }
    Ok(())
}

fn encode_sqlite_jsonb(value: &Value, out: &mut Vec<u8>) -> Result<(), Error> {
    match value {
        Value::Null => sqlite_header(0, 0, out),
        Value::Bool(true) => sqlite_header(1, 0, out),
        Value::Bool(false) => sqlite_header(2, 0, out),
        Value::Number(number) => {
            let raw = number.to_string();
            sqlite_header(
                if number.is_i64() || number.is_u64() {
                    3
                } else {
                    5
                },
                raw.len(),
                out,
            )?;
            out.extend_from_slice(raw.as_bytes());
            Ok(())
        }
        Value::String(text) => {
            sqlite_header(7, text.len(), out)?;
            out.extend_from_slice(text.as_bytes());
            Ok(())
        }
        Value::Array(values) => {
            let mut payload = Vec::new();
            for value in values {
                encode_sqlite_jsonb(value, &mut payload)?;
            }
            sqlite_header(11, payload.len(), out)?;
            out.extend_from_slice(&payload);
            Ok(())
        }
        Value::Object(object) => {
            let mut payload = Vec::new();
            for (key, value) in object {
                sqlite_header(7, key.len(), &mut payload)?;
                payload.extend_from_slice(key.as_bytes());
                encode_sqlite_jsonb(value, &mut payload)?;
            }
            sqlite_header(12, payload.len(), out)?;
            out.extend_from_slice(&payload);
            Ok(())
        }
    }
}

fn sqlite_header_at(bytes: &[u8], at: usize) -> Result<(u8, usize, usize), Error> {
    let first = *bytes.get(at).ok_or(Error::Malformed)?;
    let tag = first & 15;
    let marker = first >> 4;
    let (size, header_len) = match marker {
        0..=11 => (marker as usize, 1),
        12 => (*bytes.get(at + 1).ok_or(Error::Malformed)? as usize, 2),
        13 => (
            u16::from_be_bytes(
                bytes
                    .get(at + 1..at + 3)
                    .ok_or(Error::Malformed)?
                    .try_into()
                    .map_err(|_| Error::Malformed)?,
            ) as usize,
            3,
        ),
        14 => (
            u32::from_be_bytes(
                bytes
                    .get(at + 1..at + 5)
                    .ok_or(Error::Malformed)?
                    .try_into()
                    .map_err(|_| Error::Malformed)?,
            ) as usize,
            5,
        ),
        15 => (
            usize::try_from(u64::from_be_bytes(
                bytes
                    .get(at + 1..at + 9)
                    .ok_or(Error::Malformed)?
                    .try_into()
                    .map_err(|_| Error::Malformed)?,
            ))
            .map_err(|_| Error::Malformed)?,
            9,
        ),
        _ => return Err(Error::Malformed),
    };
    let end = at
        .checked_add(header_len)
        .and_then(|p| p.checked_add(size))
        .ok_or(Error::Malformed)?;
    if end > bytes.len() {
        return Err(Error::Malformed);
    }
    Ok((tag, size, header_len))
}

fn sqlite_skip_node(bytes: &[u8], at: usize) -> Result<usize, Error> {
    let (_, size, header_len) = sqlite_header_at(bytes, at)?;
    at.checked_add(header_len)
        .and_then(|p| p.checked_add(size))
        .ok_or(Error::Malformed)
}

fn build_sqlite_object_side_index(bytes: &[u8], at: u32) -> Result<HashMap<String, u32>, Error> {
    let (tag, payload_len, header_len) = sqlite_header_at(bytes, at as usize)?;
    if tag != 12 {
        return Err(Error::Malformed);
    }
    let end = at as usize + header_len + payload_len;
    let mut pos = at as usize + header_len;
    let mut index = HashMap::new();
    while pos < end {
        let (key_tag, key_len, key_header) = sqlite_header_at(bytes, pos)?;
        if key_tag != 7 {
            return Err(Error::Malformed);
        }
        let key_start = pos + key_header;
        let key_end = key_start
            .checked_add(key_len)
            .filter(|x| *x <= end)
            .ok_or(Error::Malformed)?;
        let key = std::str::from_utf8(bytes.get(key_start..key_end).ok_or(Error::Malformed)?)
            .map_err(|_| Error::Malformed)?
            .to_owned();
        let value_at = key_end;
        let value_end = sqlite_skip_node(bytes, value_at)?;
        if value_end > end {
            return Err(Error::Malformed);
        }
        index
            .entry(key)
            .or_insert(u32::try_from(value_at).map_err(|_| Error::TooLarge)?);
        pos = value_end;
    }
    if pos != end {
        return Err(Error::Malformed);
    }
    Ok(index)
}

fn build_sqlite_array_side_index(bytes: &[u8], at: u32) -> Result<Vec<u32>, Error> {
    let (tag, payload_len, header_len) = sqlite_header_at(bytes, at as usize)?;
    if tag != 11 {
        return Err(Error::Malformed);
    }
    let end = at as usize + header_len + payload_len;
    let mut pos = at as usize + header_len;
    let mut offsets = Vec::new();
    while pos < end {
        offsets.push(u32::try_from(pos).map_err(|_| Error::TooLarge)?);
        pos = sqlite_skip_node(bytes, pos)?;
        if pos > end {
            return Err(Error::Malformed);
        }
    }
    if pos != end {
        return Err(Error::Malformed);
    }
    Ok(offsets)
}

fn decode_sqlite_node(bytes: &[u8], at: usize) -> Result<Value, Error> {
    let (tag, len, header_len) = sqlite_header_at(bytes, at)?;
    let start = at + header_len;
    let payload = bytes.get(start..start + len).ok_or(Error::Malformed)?;
    match tag {
        0 => Ok(Value::Null),
        1 => Ok(Value::Bool(true)),
        2 => Ok(Value::Bool(false)),
        3 | 4 | 5 | 6 => serde_json::from_slice(payload).map_err(|_| Error::Malformed),
        7 | 8 | 9 | 10 => Ok(Value::String(
            std::str::from_utf8(payload)
                .map_err(|_| Error::Malformed)?
                .to_owned(),
        )),
        _ => Err(Error::WrongKind),
    }
}

fn encode_node(v: &Value, layout: Layout, out: &mut Vec<u8>) -> Result<(), Error> {
    match v {
        Value::Null => out.push(0),
        Value::Bool(false) => out.push(1),
        Value::Bool(true) => out.push(2),
        Value::Number(n) => {
            out.push(3);
            let s = n.to_string();
            put_u32(out, s.len())?;
            out.extend_from_slice(s.as_bytes());
        }
        Value::String(s) => {
            out.push(4);
            put_u32(out, s.len())?;
            out.extend_from_slice(s.as_bytes());
        }
        Value::Array(a) => {
            let indexed = !matches!(layout, Layout::LazySideIndex);
            out.push(if indexed {
                ARRAY_INDEXED
            } else {
                ARRAY_SEQUENTIAL
            });
            put_u32(out, a.len())?;
            let table = out.len();
            if indexed {
                out.resize(
                    table
                        .checked_add(a.len().checked_mul(4).ok_or(Error::TooLarge)?)
                        .ok_or(Error::TooLarge)?,
                    0,
                );
            }
            let mut offsets = Vec::with_capacity(a.len());
            for (i, x) in a.iter().enumerate() {
                let off = out.len();
                offsets.push(off);
                if indexed {
                    set_u32(out, table + i * 4, off)?;
                }
                encode_node(x, layout, out)?;
            }
        }
        Value::Object(o) => {
            let mut pairs = o.iter().collect::<Vec<_>>();
            pairs.sort_by(|(a, _), (b, _)| key_order(a, b));
            let tag = match layout {
                Layout::SortedDirectory => SORTED,
                Layout::HashDirectory => HASH,
                Layout::Adaptive if pairs.len() <= 8 => SMALL,
                Layout::Adaptive => SORTED,
                Layout::LazySideIndex => SEQUENTIAL,
            };
            out.push(tag);
            put_u32(out, pairs.len())?;
            let table = out.len();
            let buckets = if tag == HASH {
                (pairs.len().saturating_mul(2).max(1)).next_power_of_two()
            } else {
                0
            };
            if tag == HASH {
                put_u32(out, buckets)?;
                out.resize(
                    out.len()
                        .checked_add(buckets.checked_mul(16).ok_or(Error::TooLarge)?)
                        .ok_or(Error::TooLarge)?,
                    0,
                );
            } else if tag == SORTED {
                out.resize(
                    table
                        .checked_add(pairs.len().checked_mul(8).ok_or(Error::TooLarge)?)
                        .ok_or(Error::TooLarge)?,
                    0,
                );
            }
            for (i, (k, val)) in pairs.iter().enumerate() {
                let key_at = out.len();
                put_u32(out, k.len())?;
                out.extend_from_slice(k.as_bytes());
                let value_at = out.len();
                encode_node(val, layout, out)?;
                match tag {
                    SORTED => {
                        set_u32(out, table + i * 8, key_at)?;
                        set_u32(out, table + i * 8 + 4, value_at)?;
                    }
                    HASH => {
                        let mut bucket = (hash_key(k) as usize) & (buckets - 1);
                        loop {
                            let slot = table + 4 + bucket * 16;
                            if u32_at(out, slot + 12)? == 0 {
                                out[slot..slot + 8].copy_from_slice(&hash_key(k).to_le_bytes());
                                set_u32(out, slot + 8, key_at)?;
                                set_u32(out, slot + 12, value_at)?;
                                break;
                            }
                            bucket = (bucket + 1) & (buckets - 1);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

fn read_key(b: &[u8], at: u32) -> Result<&str, Error> {
    let p = at as usize;
    let n = u32_at(b, p)? as usize;
    std::str::from_utf8(b.get(p + 4..p + 4 + n).ok_or(Error::Malformed)?)
        .map_err(|_| Error::Malformed)
}
fn sorted_lookup(b: &[u8], at: u32, key: &str) -> Result<Option<u32>, Error> {
    let p = at as usize;
    let n = u32_at(b, p + 1)? as usize;
    let table = p + 5;
    checked_region_end(b, table, n, 8)?;
    let (mut lo, mut hi) = (0, n);
    while lo < hi {
        let mid = (lo + hi) / 2;
        let ko = u32_at(b, table + mid * 8)?;
        match key_order(read_key(b, ko)?, key) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => return Ok(Some(u32_at(b, table + mid * 8 + 4)?)),
        }
    }
    Ok(None)
}
fn hash_lookup(b: &[u8], at: u32, key: &str) -> Result<Option<u32>, Error> {
    let p = at as usize;
    let n = u32_at(b, p + 1)? as usize;
    let buckets = u32_at(b, p + 5)? as usize;
    if buckets == 0 || !buckets.is_power_of_two() || n > buckets {
        return Err(Error::Malformed);
    }
    let table = p.checked_add(9).ok_or(Error::Malformed)?;
    checked_region_end(b, table, buckets, 16)?;
    for step in 0..buckets {
        let i = ((hash_key(key) as usize) + step) & (buckets - 1);
        let slot = table + i * 16;
        let ko = u32_at(b, slot + 8)?;
        if ko == 0 {
            return Ok(None);
        }
        if u64_at(b, slot)? == hash_key(key) && read_key(b, ko)? == key {
            return Ok(Some(u32_at(b, slot + 12)?));
        }
    }
    let _ = n;
    Ok(None)
}
fn sequential_object_lookup(b: &[u8], at: u32, key: &str) -> Result<Option<u32>, Error> {
    let mut p = at as usize;
    let n = u32_at(b, p + 1)? as usize;
    p += 5;
    check_min_items(b, p, n, 5)?;
    for _ in 0..n {
        let len = u32_at(b, p)? as usize;
        let name = std::str::from_utf8(b.get(p + 4..p + 4 + len).ok_or(Error::Malformed)?)
            .map_err(|_| Error::Malformed)?;
        let value = (p + 4 + len) as u32;
        if name == key {
            return Ok(Some(value));
        }
        p = skip_node(b, value as usize)?;
    }
    Ok(None)
}
fn build_object_side_index(b: &[u8], at: u32) -> Result<HashMap<String, u32>, Error> {
    let mut p = at as usize;
    let n = u32_at(b, p + 1)? as usize;
    p += 5;
    if n > b.len().saturating_sub(p) / 5 {
        return Err(Error::Malformed);
    }
    let mut m = HashMap::with_capacity(n);
    for _ in 0..n {
        let len = u32_at(b, p)? as usize;
        let name = std::str::from_utf8(b.get(p + 4..p + 4 + len).ok_or(Error::Malformed)?)
            .map_err(|_| Error::Malformed)?
            .to_owned();
        let value = (p + 4 + len) as u32;
        p = skip_node(b, value as usize)?;
        m.insert(name, value);
    }
    Ok(m)
}
fn array_indexed(b: &[u8], at: u32, i: usize) -> Result<Option<u32>, Error> {
    let p = at as usize;
    let n = u32_at(b, p + 1)? as usize;
    let table = p.checked_add(5).ok_or(Error::Malformed)?;
    checked_region_end(b, table, n, 4)?;
    if i >= n {
        return Ok(None);
    }
    let child = u32_at(b, table + i * 4)?;
    if child as usize >= b.len() {
        return Err(Error::Malformed);
    }
    Ok(Some(child))
}
fn build_array_side_index(b: &[u8], at: u32) -> Result<Vec<u32>, Error> {
    let mut p = at as usize;
    let n = u32_at(b, p + 1)? as usize;
    p += 5;
    if n > b.len().saturating_sub(p) {
        return Err(Error::Malformed);
    }
    let mut v = Vec::with_capacity(n);
    for _ in 0..n {
        v.push(u32::try_from(p).map_err(|_| Error::TooLarge)?);
        p = skip_node(b, p)?;
    }
    Ok(v)
}
fn skip_node(b: &[u8], p: usize) -> Result<usize, Error> {
    let tag = *b.get(p).ok_or(Error::Malformed)?;
    match tag {
        0 | 1 | 2 => Ok(p + 1),
        3 | 4 => {
            let n = u32_at(b, p + 1)? as usize;
            let start = p.checked_add(5).ok_or(Error::Malformed)?;
            let end = start.checked_add(n).ok_or(Error::Malformed)?;
            if end > b.len() {
                return Err(Error::Malformed);
            }
            Ok(end)
        }
        ARRAY_INDEXED => {
            let n = u32_at(b, p + 1)? as usize;
            let table = p.checked_add(5).ok_or(Error::Malformed)?;
            let mut q = checked_region_end(b, table, n, 4)?;
            check_min_items(b, q, n, 1)?;
            for _ in 0..n {
                q = skip_node(b, q)?;
            }
            Ok(q)
        }
        ARRAY_SEQUENTIAL => {
            let n = u32_at(b, p + 1)? as usize;
            let mut q = p.checked_add(5).ok_or(Error::Malformed)?;
            check_min_items(b, q, n, 1)?;
            for _ in 0..n {
                q = skip_node(b, q)?;
            }
            Ok(q)
        }
        SORTED => {
            let n = u32_at(b, p + 1)? as usize;
            let table = p.checked_add(5).ok_or(Error::Malformed)?;
            let mut q = checked_region_end(b, table, n, 8)?;
            check_min_items(b, q, n, 5)?;
            for _ in 0..n {
                let kl = u32_at(b, q)? as usize;
                q = q.checked_add(4 + kl).ok_or(Error::Malformed)?;
                q = skip_node(b, q)?;
            }
            Ok(q)
        }
        HASH => {
            let buckets = u32_at(b, p + 5)? as usize;
            let n = u32_at(b, p + 1)? as usize;
            if buckets == 0 || !buckets.is_power_of_two() || n > buckets {
                return Err(Error::Malformed);
            }
            let table_start = p.checked_add(9).ok_or(Error::Malformed)?;
            let table = checked_region_end(b, table_start, buckets, 16)?;
            check_min_items(b, table, n, 5)?;
            let mut q = table;
            for _ in 0..n {
                let kl = u32_at(b, q)? as usize;
                q = q.checked_add(4 + kl).ok_or(Error::Malformed)?;
                q = skip_node(b, q)?;
            }
            Ok(q)
        }
        SMALL | SEQUENTIAL => {
            let n = u32_at(b, p + 1)? as usize;
            let mut q = p.checked_add(5).ok_or(Error::Malformed)?;
            check_min_items(b, q, n, 5)?;
            for _ in 0..n {
                let kl = u32_at(b, q)? as usize;
                q = q.checked_add(4 + kl).ok_or(Error::Malformed)?;
                q = skip_node(b, q)?;
            }
            Ok(q)
        }
        _ => Err(Error::Malformed),
    }
}
fn decode_node(b: &[u8], p: usize) -> Result<Value, Error> {
    let tag = *b.get(p).ok_or(Error::Malformed)?;
    match tag {
        0 => Ok(Value::Null),
        1 => Ok(Value::Bool(false)),
        2 => Ok(Value::Bool(true)),
        3 | 4 => {
            let n = u32_at(b, p + 1)? as usize;
            let s = std::str::from_utf8(b.get(p + 5..p + 5 + n).ok_or(Error::Malformed)?)
                .map_err(|_| Error::Malformed)?;
            if tag == 3 {
                serde_json::from_str(s).map_err(|_| Error::Malformed)
            } else {
                Ok(Value::String(s.to_owned()))
            }
        }
        _ => Err(Error::WrongKind),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Map;
    #[test]
    fn deterministic_and_root_lookup_all_layouts() {
        let v: Value = serde_json::from_str(r#"{"z":1,"a":{"x":true},"arr":[0,1,2]}"#).unwrap();
        for layout in [
            Layout::SortedDirectory,
            Layout::HashDirectory,
            Layout::Adaptive,
            Layout::LazySideIndex,
        ] {
            let mut d = Document::encode(&v, layout).unwrap();
            let p = [PathItem::Key("arr"), PathItem::Index(2)];
            assert_eq!(
                d.lookup(&p).unwrap(),
                Some(serde_json::json!(2)),
                "{layout:?}"
            );
            let again = Document::encode(&v, layout).unwrap();
            assert_eq!(d.bytes, again.bytes);
        }
    }
    #[test]
    fn generated_nested_lookup_matrix_matches_serde_for_all_layouts() {
        // Deterministic generated/property-style coverage across the adaptive
        // threshold, Unicode/escaped keys, missing entries, and direct arrays.
        for n in [1usize, 8, 9, 16, 128] {
            let mut input = String::from("{");
            for i in 0..n {
                if i != 0 {
                    input.push(',');
                }
                input.push_str(&format!(
                    "\"k{i:04}\":{{\"items\":[{i},true,\"x\\\\ny\"],\"\u{043a}\u{043b}\u{044e}\u{0447}\":{i}}}"
                ));
            }
            input.push('}');
            let reference: Value = serde_json::from_str(&input).unwrap();
            let key = format!("k{:04}", n - 1);
            let unicode_key = "ключ";
            for layout in [
                Layout::SortedDirectory,
                Layout::HashDirectory,
                Layout::Adaptive,
                Layout::LazySideIndex,
            ] {
                let mut doc = Document::encode(&reference, layout).unwrap();
                for i in 0..n {
                    let generated_key = format!("k{i:04}");
                    assert_eq!(
                        doc.lookup(&[
                            PathItem::Key(&generated_key),
                            PathItem::Key("items"),
                            PathItem::Index(0),
                        ])
                        .unwrap(),
                        Some(serde_json::json!(i)),
                        "all generated members n={n} key={generated_key} {layout:?}"
                    );
                }
                let paths = [
                    vec![
                        PathItem::Key(&key),
                        PathItem::Key("items"),
                        PathItem::Index(0),
                    ],
                    vec![
                        PathItem::Key(&key),
                        PathItem::Key("items"),
                        PathItem::Index(1),
                    ],
                    vec![
                        PathItem::Key(&key),
                        PathItem::Key("items"),
                        PathItem::Index(2),
                    ],
                    vec![PathItem::Key(&key), PathItem::Key(unicode_key)],
                    vec![PathItem::Key("missing")],
                ];
                let expected = [
                    Some(serde_json::json!(n - 1)),
                    Some(serde_json::json!(true)),
                    Some(serde_json::json!("x\\ny")),
                    Some(serde_json::json!(n - 1)),
                    None,
                ];
                for (path, want) in paths.iter().zip(expected) {
                    assert_eq!(doc.lookup(path).unwrap(), want, "n={n} {layout:?}");
                }
            }
        }
    }
    #[test]
    fn numeric_roundtrip_matches_serde_for_supported_value_domain() {
        for raw in [
            "0",
            "-1",
            "1.0",
            "1e0",
            "-0.0",
            "18446744073709551615",
            "-9223372036854775808",
            "9007199254740993",
            "1e-300",
            "1.7976931348623157e308",
        ] {
            let value: Value = serde_json::from_str(raw).unwrap();
            let root = serde_json::json!({"v": value});
            for layout in [
                Layout::SortedDirectory,
                Layout::HashDirectory,
                Layout::Adaptive,
                Layout::LazySideIndex,
            ] {
                let mut doc = Document::encode(&root, layout).unwrap();
                assert_eq!(
                    doc.lookup(&[PathItem::Key("v")]).unwrap(),
                    Some(root["v"].clone()),
                    "raw={raw} {layout:?}"
                );
            }
        }
    }
    #[test]
    fn deterministic_generated_documents_match_serde_leaf_paths() {
        #[derive(Clone)]
        enum Step {
            Key(String),
            Index(usize),
        }
        struct Rng(u64);
        impl Rng {
            fn next(&mut self) -> u64 {
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                self.0
            }
        }
        fn generate(rng: &mut Rng, depth: usize) -> Value {
            if depth == 0 {
                return match rng.next() % 5 {
                    0 => Value::Null,
                    1 => Value::Bool(rng.next() % 2 == 0),
                    2 => Value::from(rng.next() as i64),
                    3 => Value::from((rng.next() % 10000) as f64 / 100.0),
                    _ => Value::String(format!("строка-{}-\\\"", rng.next() % 999)),
                };
            }
            match rng.next() % 3 {
                0 => {
                    let len = (rng.next() % 4) as usize;
                    let mut map = Map::new();
                    for i in 0..len {
                        let key = format!("k{i}-ключ\\\"");
                        map.insert(key, generate(rng, depth - 1));
                    }
                    Value::Object(map)
                }
                1 => {
                    let len = (rng.next() % 5) as usize;
                    Value::Array((0..len).map(|_| generate(rng, depth - 1)).collect())
                }
                _ => generate(rng, 0),
            }
        }
        fn leaves(value: &Value, path: &mut Vec<Step>, out: &mut Vec<(Vec<Step>, Value)>) {
            match value {
                Value::Object(map) => {
                    for (key, child) in map {
                        path.push(Step::Key(key.clone()));
                        leaves(child, path, out);
                        path.pop();
                    }
                }
                Value::Array(array) => {
                    for (i, child) in array.iter().enumerate() {
                        path.push(Step::Index(i));
                        leaves(child, path, out);
                        path.pop();
                    }
                }
                _ => out.push((path.clone(), value.clone())),
            }
        }
        let layouts = [
            Layout::SortedDirectory,
            Layout::HashDirectory,
            Layout::Adaptive,
            Layout::LazySideIndex,
        ];
        let mut rng = Rng(0x9e3779b97f4a7c15);
        for case in 0..128 {
            let value = generate(&mut rng, 4);
            let mut expected = Vec::new();
            leaves(&value, &mut Vec::new(), &mut expected);
            for layout in layouts {
                let mut doc = Document::encode(&value, layout).unwrap();
                for (steps, reference) in &expected {
                    let path: Vec<PathItem<'_>> = steps
                        .iter()
                        .map(|step| match step {
                            Step::Key(key) => PathItem::Key(key),
                            Step::Index(index) => PathItem::Index(*index),
                        })
                        .collect();
                    assert_eq!(
                        doc.lookup(&path).unwrap(),
                        Some(reference.clone()),
                        "case={case} {layout:?}"
                    );
                }
            }
        }
    }
    #[test]
    fn mutated_encoded_inputs_do_not_panic_during_path_lookup() {
        use std::panic::{catch_unwind, AssertUnwindSafe};
        let value = serde_json::json!({"a":[1,2,{"nested":"value"}],"b":"text"});
        for layout in [
            Layout::SortedDirectory,
            Layout::HashDirectory,
            Layout::Adaptive,
            Layout::LazySideIndex,
        ] {
            let base = Document::encode(&value, layout).unwrap().bytes;
            for seed in 0..250usize {
                let mut bytes = base.clone();
                let first = (seed.wrapping_mul(17) + 1) % bytes.len();
                let second = (seed.wrapping_mul(31) + 7) % bytes.len();
                bytes[first] ^= (seed as u8).wrapping_add(1);
                bytes[second] ^= (seed as u8).rotate_left(3).wrapping_add(0x5b);
                let result = catch_unwind(AssertUnwindSafe(|| {
                    let mut doc = Document {
                        bytes,
                        layout,
                        side: HashMap::new(),
                    };
                    let _ = doc.lookup(&[PathItem::Key("a"), PathItem::Index(0)]);
                }));
                assert!(result.is_ok(), "layout={layout:?} seed={seed}");
            }
        }
    }
    #[test]
    fn sqlite_scalar_tag_collision_does_not_enter_native_object_index() {
        // SQLite tag 9 is a scalar, but the experimental native format also
        // assigned tag 9 to a sequential object. Keep the two namespaces apart.
        let value = serde_json::json!({"a":[1,2,{"nested":"value"}],"b":"text"});
        let mut bytes = Document::encode(&value, Layout::LazySideIndex)
            .unwrap()
            .bytes;
        assert_eq!(bytes[0], 0xcc);
        bytes[0] = 0x59; // SQLite scalar tag 9, 5-byte payload.
        let mut doc = Document {
            bytes,
            layout: Layout::LazySideIndex,
            side: HashMap::new(),
        };
        assert_eq!(doc.lookup(&[PathItem::Key("a")]).unwrap(), None);
    }
    #[test]
    fn hash_miss_and_side_index_repeat() {
        let v = serde_json::json!({"a":1,"b":2});
        let mut d = Document::encode(&v, Layout::LazySideIndex).unwrap();
        assert_eq!(d.lookup(&[PathItem::Key("missing")]).unwrap(), None);
        assert_eq!(
            d.lookup(&[PathItem::Key("b")]).unwrap(),
            Some(serde_json::json!(2))
        );
        assert!(matches!(d.side.get(&0), Some(SideIndex::Object(_))));
    }

    #[test]
    fn sqlite_side_index_preserves_first_duplicate_member() {
        // SQLite's current Jsonb::find_object_member returns the first matching
        // member; do not silently apply PostgreSQL's last-key-wins rule here.
        let mut bytes = Vec::new();
        sqlite_header(7, 1, &mut bytes).unwrap();
        bytes.push(b'a');
        sqlite_header(3, 1, &mut bytes).unwrap();
        bytes.push(b'1');
        sqlite_header(7, 1, &mut bytes).unwrap();
        bytes.push(b'a');
        sqlite_header(3, 1, &mut bytes).unwrap();
        bytes.push(b'2');
        let payload = bytes;
        let mut bytes = Vec::new();
        sqlite_header(12, payload.len(), &mut bytes).unwrap();
        bytes.extend_from_slice(&payload);
        let mut doc = Document {
            bytes,
            layout: Layout::LazySideIndex,
            side: HashMap::new(),
        };
        assert_eq!(
            doc.lookup(&[PathItem::Key("a")]).unwrap(),
            Some(serde_json::json!(1))
        );
    }

    #[test]
    fn malformed_sqlite_directory_input_is_rejected() {
        let mut doc = Document {
            bytes: vec![0x1c, 0x17], // one-byte object payload, incomplete key
            layout: Layout::LazySideIndex,
            side: HashMap::new(),
        };
        assert!(matches!(
            doc.lookup(&[PathItem::Key("a")]),
            Err(Error::Malformed)
        ));
    }

    #[test]
    fn malformed_sorted_offset_is_rejected() {
        let mut doc =
            Document::encode(&serde_json::json!({"a": 1}), Layout::SortedDirectory).unwrap();
        doc.bytes[10..14].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(
            doc.lookup(&[PathItem::Key("a")]),
            Err(Error::Malformed)
        ));
    }

    #[test]
    fn malformed_hash_directory_sizes_are_rejected_before_probe() {
        for buckets in [0u32, 3, u32::MAX] {
            let mut doc =
                Document::encode(&serde_json::json!({"a": 1}), Layout::HashDirectory).unwrap();
            doc.bytes[10..14].copy_from_slice(&buckets.to_le_bytes());
            assert!(
                matches!(doc.lookup(&[PathItem::Key("a")]), Err(Error::Malformed)),
                "buckets={buckets}"
            );
        }
    }

    #[test]
    fn sqlite_side_index_uses_sqlite_jsonb_bytes_for_fixture() {
        let value: Value = serde_json::from_str(r#"{"a":1,"b":[true,"x"]}"#).unwrap();
        let doc = Document::encode(&value, Layout::LazySideIndex).unwrap();
        let hex = doc
            .bytes
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        assert_eq!(hex, "ac1761133117623b011778");
    }
}
