//! Relocatable compact JSON layout for runtime-only indexed reads.
//!
//! Experimental: this format is NOT SQLite/Turso JSONB and must never be
//! persisted. A document is built in memory from already-validated pin
//! JSONB bytes; object/array directories give binary-search/direct
//! lookup instead of linear scans. Encoding refuses anything it cannot
//! represent exactly (escaped strings, depth over 128, duplicate
//! handling beyond pin first-wins dedup, malformed numbers), and the
//! caller falls back to the existing linear search on `Err`. Numbers
//! are limited to plain decimal JSON syntax: INT5 hex payloads, FLOAT5
//! shorthand (`.5`, `5.`), and leading-zero integers fall back, as do
//! escaped strings/keys, non-UTF-8 text, and nesting deeper than 128.
//! Results are materialized from the original pin bytes by callers, so
//! SQLite serialization order and semantics are unchanged.
//!
//! Layout (magic `JX2C\x02`): node = tag u8 + payload_len u32 LE.
//! Containers add count u32 + one u32 relative offset per entry
//! (relative to the container start); object entries are
//! `key_len u32 + key bytes + value node`, keys sorted by raw bytes.

use crate::alloc::Vec;
use crate::json::jsonb::{plain_string_payload, ElementType, JsonbHeader};
use std::cmp::Ordering;
use std::collections::HashSet;

const MAGIC: &[u8; 5] = b"JX2C\x02";
const NULL: u8 = 0;
const FALSE: u8 = 1;
const TRUE: u8 = 2;
const NUMBER: u8 = 3;
const STRING: u8 = 4;
const ARRAY: u8 = 5;
const OBJECT: u8 = 6;
const HEADER_LEN: usize = 5;
const MAX_DEPTH: usize = 128;

#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub(crate) enum CompactPathItem<'a> {
    Key(&'a [u8]),
    Index(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Null,
    Bool,
    Number,
    String,
    Array,
    Object,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Error {
    TooLarge,
    Malformed,
    DepthLimit,
}

/// Validated immutable compact bytes. Wired into the read path in the
/// next T04 slice; currently exercised by unit tests only.
#[allow(dead_code)]
#[derive(Debug)]
pub(crate) struct Document {
    bytes: Vec<u8>,
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct ValueRef<'a> {
    bytes: &'a [u8],
    start: usize,
}

#[allow(dead_code)]
impl Document {
    /// Build a compact document from validated pin JSONB bytes.
    pub(crate) fn encode_pin_jsonb(data: &[u8]) -> Result<Self, Error> {
        let root_end = element_end(data, 0, data.len())?;
        if root_end != data.len() {
            return Err(Error::Malformed);
        }
        let mut bytes = Vec::new();
        bytes.extend_from_slice(MAGIC);
        encode_node(data, 0, data.len(), 0, &mut bytes)?;
        Self::from_bytes(bytes)
    }

    pub(crate) fn from_bytes(bytes: Vec<u8>) -> Result<Self, Error> {
        if bytes.get(..MAGIC.len()) != Some(MAGIC.as_slice()) {
            return Err(Error::Malformed);
        }
        let end = validate_node(&bytes, MAGIC.len(), bytes.len(), 0)?;
        if end != bytes.len() {
            return Err(Error::Malformed);
        }
        Ok(Self { bytes })
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub(crate) fn root(&self) -> ValueRef<'_> {
        ValueRef {
            bytes: &self.bytes,
            start: MAGIC.len(),
        }
    }

    pub(crate) fn lookup(&self, path: &[CompactPathItem<'_>]) -> Option<ValueRef<'_>> {
        let mut value = self.root();
        for part in path {
            value = match part {
                CompactPathItem::Key(key) => value.get(key)?,
                CompactPathItem::Index(index) => value.get_index(*index)?,
            };
        }
        Some(value)
    }
}

#[allow(dead_code)]
impl<'a> ValueRef<'a> {
    pub(crate) fn kind(self) -> Kind {
        match self.bytes[self.start] {
            NULL => Kind::Null,
            FALSE | TRUE => Kind::Bool,
            NUMBER => Kind::Number,
            STRING => Kind::String,
            ARRAY => Kind::Array,
            OBJECT => Kind::Object,
            _ => unreachable!("ValueRef is only constructed from validated bytes"),
        }
    }

    pub(crate) fn as_bool(self) -> Option<bool> {
        match self.bytes[self.start] {
            FALSE => Some(false),
            TRUE => Some(true),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> Option<&'a str> {
        if self.bytes[self.start] != STRING {
            return None;
        }
        let payload = self.payload()?;
        Some(std::str::from_utf8(payload).expect("validated string payload"))
    }

    pub(crate) fn number_text(self) -> Option<&'a str> {
        if self.bytes[self.start] != NUMBER {
            return None;
        }
        let payload = self.payload()?;
        Some(std::str::from_utf8(payload).expect("validated numeric payload"))
    }

    pub(crate) fn get(self, key: &[u8]) -> Option<ValueRef<'a>> {
        if self.bytes[self.start] != OBJECT {
            return None;
        }
        let count = read_u32(self.bytes, self.start + HEADER_LEN)? as usize;
        let table = self.start + HEADER_LEN + 4;
        table.checked_add(count.checked_mul(4)?)?;
        let bound = node_end(self.bytes, self.start, self.bytes.len()).ok()?;
        let mut lo = 0usize;
        let mut hi = count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let key_at = self
                .start
                .checked_add(read_u32(self.bytes, table + mid * 4)? as usize)?;
            let (stored_key, value_at) = object_key_and_value(self.bytes, key_at, bound)?;
            match stored_key.cmp(key) {
                Ordering::Less => lo = mid + 1,
                Ordering::Greater => hi = mid,
                Ordering::Equal => {
                    return Some(ValueRef {
                        bytes: self.bytes,
                        start: value_at,
                    })
                }
            }
        }
        None
    }

    pub(crate) fn get_index(self, index: usize) -> Option<ValueRef<'a>> {
        if self.bytes[self.start] != ARRAY {
            return None;
        }
        let count = read_u32(self.bytes, self.start + HEADER_LEN)? as usize;
        if index >= count {
            return None;
        }
        let table = self.start + HEADER_LEN + 4;
        let child = self
            .start
            .checked_add(read_u32(self.bytes, table + index * 4)? as usize)?;
        Some(ValueRef {
            bytes: self.bytes,
            start: child,
        })
    }

    fn payload(self) -> Option<&'a [u8]> {
        let size = read_u32(self.bytes, self.start + 1)? as usize;
        self.bytes
            .get(self.start + HEADER_LEN..self.start + HEADER_LEN + size)
    }
}

/// End offset of the pin JSONB element at `pos`, bounded by `limit`.
fn element_end(data: &[u8], pos: usize, limit: usize) -> Result<usize, Error> {
    if pos >= limit {
        return Err(Error::Malformed);
    }
    let (header, header_size) = JsonbHeader::from_slice(pos, data).map_err(|_| Error::Malformed)?;
    let end = pos
        .checked_add(header_size)
        .and_then(|p| p.checked_add(header.payload_size()))
        .ok_or(Error::Malformed)?;
    if end > limit {
        return Err(Error::Malformed);
    }
    Ok(end)
}

fn encode_node(
    data: &[u8],
    start: usize,
    bound: usize,
    depth: usize,
    out: &mut Vec<u8>,
) -> Result<usize, Error> {
    if depth > MAX_DEPTH {
        return Err(Error::DepthLimit);
    }
    let end = element_end(data, start, bound)?;
    let (header, header_size) =
        JsonbHeader::from_slice(start, data).map_err(|_| Error::Malformed)?;
    let payload = &data[start + header_size..end];
    let out_start = out.len();
    match header.element_type() {
        ElementType::NULL | ElementType::FALSE | ElementType::TRUE => {
            // Pin-produced payloads are empty; anything else is a
            // malformed element the linear path would reject.
            if !payload.is_empty() {
                return Err(Error::Malformed);
            }
            let tag = match header.element_type() {
                ElementType::NULL => NULL,
                ElementType::FALSE => FALSE,
                _ => TRUE,
            };
            write_leaf(tag, &[], out)?;
        }
        ElementType::INT | ElementType::INT5 | ElementType::FLOAT | ElementType::FLOAT5 => {
            let text = std::str::from_utf8(payload).map_err(|_| Error::Malformed)?;
            if !valid_json_number(text) {
                return Err(Error::Malformed);
            }
            write_leaf(NUMBER, payload, out)?;
        }
        ElementType::TEXT | ElementType::TEXTJ | ElementType::TEXTRAW => {
            let decoded = plain_string_payload(&data[start..end]).ok_or(Error::Malformed)?;
            std::str::from_utf8(decoded).map_err(|_| Error::Malformed)?;
            write_leaf(STRING, decoded, out)?;
        }
        ElementType::ARRAY => {
            let mut children = Vec::new();
            let mut pos = start + header_size;
            while pos < end {
                let child_end = element_end(data, pos, end)?;
                children.push((pos, child_end));
                pos = child_end;
            }
            write_container_header(ARRAY, children.len(), out)?;
            let table = out_start + HEADER_LEN + 4;
            let entries = table
                .checked_add(children.len().checked_mul(4).ok_or(Error::TooLarge)?)
                .ok_or(Error::TooLarge)?;
            out.resize(entries, 0);
            for (index, (child_start, child_end)) in children.iter().enumerate() {
                let child_at = out.len();
                write_u32_at(
                    out,
                    table + index * 4,
                    child_at.checked_sub(out_start).ok_or(Error::Malformed)?,
                )?;
                let written_end = encode_node(data, *child_start, *child_end, depth + 1, out)?;
                if written_end != *child_end {
                    return Err(Error::Malformed);
                }
            }
            finish_container(out_start, out)?;
        }
        ElementType::OBJECT => {
            // Collect members, dedup first-wins (pin semantics), sort by key.
            let mut seen: HashSet<&[u8]> = HashSet::new();
            let mut members: Vec<(&[u8], usize, usize)> = Vec::new();
            let mut pos = start + header_size;
            while pos < end {
                let (key_header, _key_header_size) =
                    JsonbHeader::from_slice(pos, data).map_err(|_| Error::Malformed)?;
                if !key_header.element_type().is_valid_key() {
                    return Err(Error::Malformed);
                }
                let value_start = element_end(data, pos, end)?;
                let decoded =
                    plain_string_payload(&data[pos..value_start]).ok_or(Error::Malformed)?;
                std::str::from_utf8(decoded).map_err(|_| Error::Malformed)?;
                let value_end = element_end(data, value_start, end)?;
                if seen.insert(decoded) {
                    members.push((decoded, value_start, value_end));
                }
                pos = value_end;
            }
            members.sort_unstable_by(|(a, _, _), (b, _, _)| a.cmp(b));
            write_container_header(OBJECT, members.len(), out)?;
            let table = out_start + HEADER_LEN + 4;
            let entries = table
                .checked_add(members.len().checked_mul(4).ok_or(Error::TooLarge)?)
                .ok_or(Error::TooLarge)?;
            out.resize(entries, 0);
            for (index, (key, value_start, value_end)) in members.iter().enumerate() {
                let key_at = out.len();
                write_u32_at(
                    out,
                    table + index * 4,
                    key_at.checked_sub(out_start).ok_or(Error::Malformed)?,
                )?;
                write_u32(out, key.len())?;
                out.extend_from_slice(key);
                let written_end = encode_node(data, *value_start, *value_end, depth + 1, out)?;
                if written_end != *value_end {
                    return Err(Error::Malformed);
                }
            }
            finish_container(out_start, out)?;
        }
        _ => return Err(Error::Malformed),
    }
    Ok(end)
}

fn write_leaf(tag: u8, payload: &[u8], out: &mut Vec<u8>) -> Result<(), Error> {
    out.push(tag);
    write_u32(out, payload.len())?;
    out.extend_from_slice(payload);
    Ok(())
}

fn write_container_header(tag: u8, count: usize, out: &mut Vec<u8>) -> Result<(), Error> {
    out.push(tag);
    out.extend_from_slice(&0u32.to_le_bytes());
    write_u32(out, count)
}

fn finish_container(start: usize, out: &mut [u8]) -> Result<(), Error> {
    let payload_len = out
        .len()
        .checked_sub(start + HEADER_LEN)
        .ok_or(Error::Malformed)?;
    write_u32_at(out, start + 1, payload_len)
}

fn write_u32(out: &mut Vec<u8>, value: usize) -> Result<(), Error> {
    out.extend_from_slice(
        &u32::try_from(value)
            .map_err(|_| Error::TooLarge)?
            .to_le_bytes(),
    );
    Ok(())
}

fn write_u32_at(out: &mut [u8], at: usize, value: usize) -> Result<(), Error> {
    let value = u32::try_from(value).map_err(|_| Error::TooLarge)?;
    let end = at.checked_add(4).ok_or(Error::Malformed)?;
    out.get_mut(at..end)
        .ok_or(Error::Malformed)?
        .copy_from_slice(&value.to_le_bytes());
    Ok(())
}

fn read_u32(bytes: &[u8], at: usize) -> Option<u32> {
    let end = at.checked_add(4)?;
    Some(u32::from_le_bytes(bytes.get(at..end)?.try_into().ok()?))
}

fn node_end(bytes: &[u8], start: usize, bound: usize) -> Result<usize, Error> {
    let tag = *bytes.get(start).ok_or(Error::Malformed)?;
    if tag > OBJECT {
        return Err(Error::Malformed);
    }
    let len = read_u32(bytes, start + 1).ok_or(Error::Malformed)? as usize;
    let end = start
        .checked_add(HEADER_LEN)
        .and_then(|pos| pos.checked_add(len))
        .filter(|end| *end <= bound)
        .ok_or(Error::Malformed)?;
    Ok(end)
}

fn object_key_and_value(bytes: &[u8], key_at: usize, bound: usize) -> Option<(&[u8], usize)> {
    let key_len = read_u32(bytes, key_at)? as usize;
    let key_start = key_at.checked_add(4)?;
    let value_at = key_start.checked_add(key_len)?;
    if value_at > bound {
        return None;
    }
    Some((bytes.get(key_start..value_at)?, value_at))
}

fn validate_node(bytes: &[u8], start: usize, bound: usize, depth: usize) -> Result<usize, Error> {
    if depth > MAX_DEPTH {
        return Err(Error::DepthLimit);
    }
    let tag = *bytes.get(start).ok_or(Error::Malformed)?;
    let end = node_end(bytes, start, bound)?;
    let payload_start = start + HEADER_LEN;
    match tag {
        NULL | FALSE | TRUE if payload_start == end => {}
        STRING => {
            std::str::from_utf8(&bytes[payload_start..end]).map_err(|_| Error::Malformed)?;
        }
        NUMBER => {
            let text =
                std::str::from_utf8(&bytes[payload_start..end]).map_err(|_| Error::Malformed)?;
            if !valid_json_number(text) {
                return Err(Error::Malformed);
            }
        }
        ARRAY | OBJECT => {
            let count = read_u32(bytes, payload_start).ok_or(Error::Malformed)? as usize;
            let table = payload_start + 4;
            let table_len = count.checked_mul(4).ok_or(Error::Malformed)?;
            let mut cursor = table.checked_add(table_len).ok_or(Error::Malformed)?;
            if cursor > end {
                return Err(Error::Malformed);
            }
            let mut previous_key: Option<&[u8]> = None;
            for index in 0..count {
                let offset = start
                    .checked_add(
                        read_u32(bytes, table + index * 4).ok_or(Error::Malformed)? as usize
                    )
                    .ok_or(Error::Malformed)?;
                if offset != cursor {
                    return Err(Error::Malformed);
                }
                if tag == ARRAY {
                    cursor = validate_node(bytes, cursor, end, depth + 1)?;
                } else {
                    let (key, value_at) =
                        object_key_and_value(bytes, cursor, end).ok_or(Error::Malformed)?;
                    if previous_key.is_some_and(|prev| prev >= key) {
                        return Err(Error::Malformed);
                    }
                    previous_key = Some(key);
                    cursor = validate_node(bytes, value_at, end, depth + 1)?;
                }
            }
            if cursor != end {
                return Err(Error::Malformed);
            }
        }
        _ => return Err(Error::Malformed),
    }
    Ok(end)
}

fn valid_json_number(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let mut i = 0;
    if bytes[i] == b'-' {
        i += 1;
        if i == bytes.len() {
            return false;
        }
    }
    match bytes[i] {
        b'0' => i += 1,
        b'1'..=b'9' => {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
        }
        _ => return false,
    }
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == start {
            return false;
        }
    }
    if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
        i += 1;
        if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
            i += 1;
        }
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == start {
            return false;
        }
    }
    i == bytes.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::jsonb::Jsonb;
    use crate::json::Conv;

    fn pin_bytes(text: &str) -> Vec<u8> {
        let jsonb = Jsonb::from_str_with_mode(text, Conv::Strict).unwrap();
        jsonb.as_bytes().to_vec()
    }

    #[test]
    fn nested_borrowed_lookup_from_pin_bytes() {
        let data = pin_bytes(r#"{"z":[false,{"ключ":"значение","n":-12345.25}],"a":null}"#);
        let document = Document::encode_pin_jsonb(&data).unwrap();
        let text = document
            .lookup(&[
                CompactPathItem::Key(b"z"),
                CompactPathItem::Index(1),
                CompactPathItem::Key("ключ".as_bytes()),
            ])
            .unwrap()
            .as_str()
            .unwrap();
        assert_eq!(text, "значение");
        let base = document.as_bytes().as_ptr() as usize;
        let end = base + document.as_bytes().len();
        let ptr = text.as_ptr() as usize;
        assert!(
            (base..end).contains(&ptr),
            "lookup must borrow from immutable document bytes"
        );
        assert_eq!(
            document
                .lookup(&[
                    CompactPathItem::Key(b"z"),
                    CompactPathItem::Index(1),
                    CompactPathItem::Key(b"n"),
                ])
                .unwrap()
                .number_text(),
            Some("-12345.25")
        );
        assert!(document
            .lookup(&[CompactPathItem::Key(b"missing")])
            .is_none());
        assert!(document
            .lookup(&[CompactPathItem::Key(b"z"), CompactPathItem::Index(9)])
            .is_none());
    }

    #[test]
    fn duplicate_keys_keep_first_pin_semantics() {
        let data = pin_bytes(r#"{"a":1,"a":2}"#);
        let document = Document::encode_pin_jsonb(&data).unwrap();
        assert_eq!(
            document
                .lookup(&[CompactPathItem::Key(b"a")])
                .unwrap()
                .number_text(),
            Some("1")
        );
    }

    #[test]
    fn escaped_strings_fall_back() {
        let data = pin_bytes(r#"{"a":"x\ny"}"#);
        assert_eq!(
            Document::encode_pin_jsonb(&data).unwrap_err(),
            Error::Malformed
        );
    }

    #[test]
    fn deep_nesting_falls_back() {
        let mut text = String::new();
        for _ in 0..200 {
            text.push('[');
        }
        text.push('1');
        for _ in 0..200 {
            text.push(']');
        }
        let data = pin_bytes(&text);
        assert_eq!(
            Document::encode_pin_jsonb(&data).unwrap_err(),
            Error::DepthLimit
        );
    }

    #[test]
    fn corrupt_offsets_are_rejected() {
        let data = pin_bytes(r#"{"a":1,"b":2}"#);
        let mut bytes = Document::encode_pin_jsonb(&data)
            .unwrap()
            .as_bytes()
            .to_vec();
        let origin = MAGIC.len();
        let table = origin + HEADER_LEN + 4;
        bytes[table..table + 4].copy_from_slice(&9999u32.to_le_bytes());
        assert_eq!(Document::from_bytes(bytes).unwrap_err(), Error::Malformed);
    }

    #[test]
    fn fallback_classes_and_boundaries() {
        // Escaped keys encode as TEXT5 on the pin and fall back.
        let data = pin_bytes(r#"{"a\nb":1}"#);
        assert_eq!(
            Document::encode_pin_jsonb(&data).unwrap_err(),
            Error::Malformed
        );
        // Hand-built pin elements: INT5 hex payload, FLOAT5 shorthand,
        // and a NULL with a non-empty payload all fall back.
        let int5 = [0x44u8, b'0', b'x', b'1', b'0'];
        assert_eq!(
            Document::encode_pin_jsonb(&int5).unwrap_err(),
            Error::Malformed
        );
        let float5 = [0x26u8, b'.', b'5'];
        assert_eq!(
            Document::encode_pin_jsonb(&float5).unwrap_err(),
            Error::Malformed
        );
        let null_payload = [0x10u8, 0x00];
        assert_eq!(
            Document::encode_pin_jsonb(&null_payload).unwrap_err(),
            Error::Malformed
        );
        // Empty and prefix keys binary-search correctly.
        let data = pin_bytes(r#"{"":1,"a":2,"ab":3,"abc":4,"b":5}"#);
        let document = Document::encode_pin_jsonb(&data).unwrap();
        for (key, expected) in [
            (b"".as_slice(), "1"),
            (b"a".as_slice(), "2"),
            (b"ab".as_slice(), "3"),
            (b"abc".as_slice(), "4"),
            (b"b".as_slice(), "5"),
        ] {
            assert_eq!(
                document
                    .lookup(&[CompactPathItem::Key(key)])
                    .unwrap()
                    .number_text(),
                Some(expected),
                "key={key:?}"
            );
        }
        assert!(document.lookup(&[CompactPathItem::Key(b"ac")]).is_none());
        // Depth boundary: 128 nested arrays encode, 129 fall back.
        for (depth, ok) in [(128usize, true), (129usize, false)] {
            let mut text = String::new();
            for _ in 0..depth {
                text.push('[');
            }
            text.push('1');
            for _ in 0..depth {
                text.push(']');
            }
            let data = pin_bytes(&text);
            let encoded = Document::encode_pin_jsonb(&data);
            assert_eq!(encoded.is_ok(), ok, "depth={depth}");
            if ok {
                let path: Vec<CompactPathItem<'_>> =
                    (0..depth).map(|_| CompactPathItem::Index(0)).collect();
                assert_eq!(
                    encoded.unwrap().lookup(&path).unwrap().number_text(),
                    Some("1")
                );
            }
        }
    }

    #[test]
    fn mutated_pin_bytes_never_panic() {
        let docs = [
            r#"{"a":[1,2.5,"x"],"b":{"c":null}}"#,
            r#"[true,false,123,"текст"]"#,
            r#"{"":{}, "k":[]}"#,
        ];
        for text in docs {
            let original = pin_bytes(text);
            for pos in 0..original.len() {
                for replacement in [0x00u8, 0xFF, 0x44] {
                    let mut mutated = original.clone();
                    mutated[pos] = replacement;
                    if let Ok(document) = Document::encode_pin_jsonb(&mutated) {
                        let _ = document.lookup(&[CompactPathItem::Key(b"a")]);
                        let _ = document.lookup(&[CompactPathItem::Index(0)]);
                        let _ = document.root().kind();
                    }
                }
            }
        }
    }

    #[test]
    fn scalar_and_empty_roots() {
        for (text, kind) in [
            ("null", Kind::Null),
            ("true", Kind::Bool),
            ("[]", Kind::Array),
            ("{}", Kind::Object),
            ("\"x\"", Kind::String),
            ("42", Kind::Number),
        ] {
            let data = pin_bytes(text);
            let document = Document::encode_pin_jsonb(&data).unwrap();
            assert_eq!(document.root().kind(), kind, "{text}");
        }
    }
}
