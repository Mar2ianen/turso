//! Relocatable compact sorted-directory JSON probe with validated immutable bytes and borrowed reads.
//!
//! This format is experimental and is not compatible with SQLite or Turso JSONB. Offsets are relative to each container start, so an intact subtree can move as one byte slice.
use serde_json::Value;
use std::cmp::Ordering;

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

#[derive(Clone, Copy, Debug)]
pub enum PathItem<'a> {
    Key(&'a str),
    Index(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Null,
    Bool,
    Number,
    String,
    Array,
    Object,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    TooLarge,
    Malformed,
    DepthLimit,
}

/// Validated, immutable bytes. A `ValueRef` returned from this document borrows its storage.
#[derive(Debug)]
pub struct Document {
    bytes: Box<[u8]>,
}

#[derive(Clone, Copy, Debug)]
pub struct ValueRef<'a> {
    bytes: &'a [u8],
    start: usize,
}

impl Document {
    pub fn encode(value: &Value) -> Result<Self, Error> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(MAGIC);
        encode_node(value, &mut bytes, 0)?;
        Self::from_bytes(bytes.into_boxed_slice())
    }

    /// Validate an external byte buffer before exposing any borrowed view.
    pub fn from_bytes(bytes: Box<[u8]>) -> Result<Self, Error> {
        if bytes.get(..MAGIC.len()) != Some(MAGIC.as_slice()) {
            return Err(Error::Malformed);
        }
        let end = validate_node(&bytes, MAGIC.len(), bytes.len(), 0)?;
        if end != bytes.len() {
            return Err(Error::Malformed);
        }
        Ok(Self { bytes })
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn root(&self) -> ValueRef<'_> {
        ValueRef {
            bytes: &self.bytes,
            start: MAGIC.len(),
        }
    }

    pub fn lookup(&self, path: &[PathItem<'_>]) -> Option<ValueRef<'_>> {
        let mut value = self.root();
        for part in path {
            value = match part {
                PathItem::Key(key) => value.get(key)?,
                PathItem::Index(index) => value.get_index(*index)?,
            };
        }
        Some(value)
    }
}

impl<'a> ValueRef<'a> {
    pub fn kind(self) -> Kind {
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

    pub fn as_bool(self) -> Option<bool> {
        match self.bytes[self.start] {
            FALSE => Some(false),
            TRUE => Some(true),
            _ => None,
        }
    }

    pub fn as_str(self) -> Option<&'a str> {
        if self.bytes[self.start] != STRING {
            return None;
        }
        let payload = self.payload()?;
        Some(std::str::from_utf8(payload).expect("validated string payload"))
    }

    /// Returns the original valid JSON number text without parsing or allocation.
    pub fn number_text(self) -> Option<&'a str> {
        if self.bytes[self.start] != NUMBER {
            return None;
        }
        let payload = self.payload()?;
        Some(std::str::from_utf8(payload).expect("validated numeric payload"))
    }

    pub fn get(self, key: &str) -> Option<ValueRef<'a>> {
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
            match stored_key.as_bytes().cmp(key.as_bytes()) {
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

    pub fn get_index(self, index: usize) -> Option<ValueRef<'a>> {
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

fn encode_node(value: &Value, out: &mut Vec<u8>, depth: usize) -> Result<(), Error> {
    if depth > MAX_DEPTH {
        return Err(Error::DepthLimit);
    }
    let start = out.len();
    match value {
        Value::Null => write_leaf(NULL, &[], out),
        Value::Bool(false) => write_leaf(FALSE, &[], out),
        Value::Bool(true) => write_leaf(TRUE, &[], out),
        Value::Number(number) => write_leaf(NUMBER, number.to_string().as_bytes(), out),
        Value::String(text) => write_leaf(STRING, text.as_bytes(), out),
        Value::Array(values) => {
            write_container_header(ARRAY, values.len(), out)?;
            let table = start + HEADER_LEN + 4;
            let entries = table
                .checked_add(values.len().checked_mul(4).ok_or(Error::TooLarge)?)
                .ok_or(Error::TooLarge)?;
            out.resize(entries, 0);
            for (index, child) in values.iter().enumerate() {
                let child_at = out.len();
                write_u32_at(
                    out,
                    table + index * 4,
                    child_at.checked_sub(start).ok_or(Error::Malformed)?,
                )?;
                encode_node(child, out, depth + 1)?;
            }
            finish_container(start, out)
        }
        Value::Object(object) => {
            let mut pairs: Vec<_> = object.iter().collect();
            pairs.sort_unstable_by(|(left, _), (right, _)| left.as_bytes().cmp(right.as_bytes()));
            write_container_header(OBJECT, pairs.len(), out)?;
            let table = start + HEADER_LEN + 4;
            let entries = table
                .checked_add(pairs.len().checked_mul(4).ok_or(Error::TooLarge)?)
                .ok_or(Error::TooLarge)?;
            out.resize(entries, 0);
            for (index, (key, child)) in pairs.iter().enumerate() {
                let key_at = out.len();
                write_u32_at(
                    out,
                    table + index * 4,
                    key_at.checked_sub(start).ok_or(Error::Malformed)?,
                )?;
                write_u32(out, key.len())?;
                out.extend_from_slice(key.as_bytes());
                encode_node(child, out, depth + 1)?;
            }
            finish_container(start, out)
        }
    }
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

fn object_key_and_value(bytes: &[u8], key_at: usize, bound: usize) -> Option<(&str, usize)> {
    let key_len = read_u32(bytes, key_at)? as usize;
    let key_start = key_at.checked_add(4)?;
    let value_at = key_start.checked_add(key_len)?;
    if value_at > bound {
        return None;
    }
    let key = std::str::from_utf8(bytes.get(key_start..value_at)?).ok()?;
    Some((key, value_at))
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
            let mut previous_key: Option<&str> = None;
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
                    if previous_key.is_some_and(|prev| prev.as_bytes() >= key.as_bytes()) {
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
    use serde_json::json;

    #[test]
    fn nested_borrowed_lookup_preserves_number_text_and_borrows_strings() {
        let input = json!({
            "z": [false, {"ключ": "значение", "n": -12345.25}],
            "a": null
        });
        let document = Document::encode(&input).unwrap();
        let text = document
            .lookup(&[
                PathItem::Key("z"),
                PathItem::Index(1),
                PathItem::Key("ключ"),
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
                .lookup(&[PathItem::Key("z"), PathItem::Index(1), PathItem::Key("n")])
                .unwrap()
                .number_text(),
            Some("-12345.25")
        );
    }

    #[test]
    fn compact_object_uses_one_offset_per_pair() {
        let value = json!({"b": 2, "a": 1});
        let document = Document::encode(&value).unwrap();
        let bytes = document.as_bytes();
        let count = read_u32(bytes, MAGIC.len() + HEADER_LEN).unwrap() as usize;
        let payload_bytes = read_u32(bytes, MAGIC.len() + 1).unwrap() as usize;
        assert_eq!(count, 2);
        assert!(payload_bytes < 4 + count * 8 + 2 * (4 + 1 + 5 + 4));
    }

    #[test]
    fn offsets_and_lengths_use_utf8_bytes_and_container_origin() {
        let value = json!({"ключ": "значение"});
        let document = Document::encode(&value).unwrap();
        let bytes = document.as_bytes();
        let origin = MAGIC.len();
        let table = origin + HEADER_LEN + 4;
        let relative_key_at = read_u32(bytes, table).unwrap() as usize;
        let absolute_key_at = origin + relative_key_at;
        let key_len = read_u32(bytes, absolute_key_at).unwrap() as usize;

        assert_eq!("ключ".chars().count(), 4);
        assert_eq!("ключ".len(), 8);
        assert_eq!(key_len, "ключ".len());
        assert_eq!(absolute_key_at, table + 4);

        let value_at = absolute_key_at + 4 + key_len;
        let value_len = read_u32(bytes, value_at + 1).unwrap() as usize;
        assert_eq!("значение".chars().count(), 8);
        assert_eq!("значение".len(), 16);
        assert_eq!(value_len, "значение".len());
        assert_eq!(
            document.lookup(&[PathItem::Key("ключ")]).unwrap().as_str(),
            Some("значение")
        );
    }

    #[test]
    fn relative_offset_cannot_escape_its_container() {
        let mut bytes = Document::encode(&json!({"a": 1, "b": 2}))
            .unwrap()
            .as_bytes()
            .to_vec();
        let origin = MAGIC.len();
        let table = origin + HEADER_LEN + 4;
        let container_payload_len = read_u32(&bytes, origin + 1).unwrap() as usize;
        let escaping_offset = container_payload_len + 1;
        bytes[table..table + 4].copy_from_slice(&(escaping_offset as u32).to_le_bytes());
        assert_eq!(
            Document::from_bytes(bytes.into_boxed_slice()).unwrap_err(),
            Error::Malformed
        );
    }

    #[test]
    fn relative_offsets_allow_nested_subtree_relocation() {
        let source = json!({"outer": {"items": [1, {"leaf": "ok"}]}, "unused": false});
        let document = Document::encode(&source).unwrap();
        let subtree = document.lookup(&[PathItem::Key("outer")]).unwrap();
        let subtree_end = node_end(subtree.bytes, subtree.start, subtree.bytes.len()).unwrap();
        let mut relocated = MAGIC.to_vec();
        relocated.extend_from_slice(&subtree.bytes[subtree.start..subtree_end]);
        let relocated = Document::from_bytes(relocated.into_boxed_slice()).unwrap();
        assert_eq!(
            relocated
                .lookup(&[
                    PathItem::Key("items"),
                    PathItem::Index(1),
                    PathItem::Key("leaf")
                ])
                .unwrap()
                .as_str(),
            Some("ok")
        );
    }

    #[test]
    fn arbitrary_precision_numbers_keep_their_decimal_text() {
        let source = r#"{"large":12345678901234567890123456789012345678901234567890,"scale":0.123456789012345678901234567890123456789,"exp":1.234567890123456789e+400}"#;
        let value: Value = serde_json::from_str(source).unwrap();
        let document = Document::encode(&value).unwrap();
        for (key, expected) in [
            (
                "large",
                "12345678901234567890123456789012345678901234567890",
            ),
            ("scale", "0.123456789012345678901234567890123456789"),
            ("exp", "1.234567890123456789e+400"),
        ] {
            assert_eq!(
                document
                    .lookup(&[PathItem::Key(key)])
                    .unwrap()
                    .number_text(),
                Some(expected)
            );
        }
    }

    #[test]
    fn validation_rejects_bad_offsets_duplicate_keys_trailing_bytes_and_bad_numbers() {
        let value = json!({"a": 1, "b": 2});
        let valid = Document::encode(&value).unwrap().as_bytes().to_vec();
        let mut bad_offset = valid.clone();
        let table = MAGIC.len() + HEADER_LEN + 4;
        bad_offset[table..table + 4].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            Document::from_bytes(bad_offset.into_boxed_slice()).unwrap_err(),
            Error::Malformed
        );

        let mut duplicate_key = valid.clone();
        let origin = MAGIC.len();
        let first_key_at = origin + read_u32(&duplicate_key, table).unwrap() as usize;
        let second_key_at = origin + read_u32(&duplicate_key, table + 4).unwrap() as usize;
        duplicate_key[second_key_at + 4] = duplicate_key[first_key_at + 4];
        assert_eq!(
            &duplicate_key[first_key_at + 4..first_key_at + 5],
            &duplicate_key[second_key_at + 4..second_key_at + 5],
            "mutated keys must be byte-identical before validation"
        );
        assert_eq!(
            Document::from_bytes(duplicate_key.into_boxed_slice()).unwrap_err(),
            Error::Malformed
        );

        let mut trailing = valid.clone();
        trailing.push(0);
        assert_eq!(
            Document::from_bytes(trailing.into_boxed_slice()).unwrap_err(),
            Error::Malformed
        );

        let mut bad_number = vec![MAGIC.as_slice(), &[NUMBER], &4u32.to_le_bytes(), b"01"].concat();
        // Make the malformed scalar payload length exact.
        bad_number[6..10].copy_from_slice(&2u32.to_le_bytes());
        assert_eq!(
            Document::from_bytes(bad_number.into_boxed_slice()).unwrap_err(),
            Error::Malformed
        );

        let bad_utf8 = vec![MAGIC.as_slice(), &[STRING], &1u32.to_le_bytes(), &[0xff]].concat();
        assert_eq!(
            Document::from_bytes(bad_utf8.into_boxed_slice()).unwrap_err(),
            Error::Malformed
        );
    }

    #[test]
    fn missing_key_and_wrong_path_kind_are_none() {
        let document = Document::encode(&json!({"items": [1, 2]})).unwrap();
        assert!(document.lookup(&[PathItem::Key("missing")]).is_none());
        assert!(document
            .lookup(&[PathItem::Key("items"), PathItem::Key("x")])
            .is_none());
        assert!(document
            .lookup(&[PathItem::Key("items"), PathItem::Index(2)])
            .is_none());
    }
}
