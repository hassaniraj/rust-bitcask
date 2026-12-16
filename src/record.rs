use std::io::{Read, Seek, SeekFrom, Write};

use crate::{crc32::crc32_parts, Error, Options, Result};

pub(crate) const RECORD_HEADER_LEN: u64 = 33;
pub(crate) const FLAG_PUT: u8 = 0;
pub(crate) const FLAG_DELETE: u8 = 1;

#[derive(Debug)]
pub(crate) struct Record {
    pub(crate) timestamp_ms: u64,
    pub(crate) sequence: u64,
    pub(crate) key: Vec<u8>,
    pub(crate) value: Vec<u8>,
    pub(crate) deleted: bool,
    pub(crate) encoded_len: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct RecordPointer {
    pub(crate) file_id: u64,
    pub(crate) offset: u64,
    pub(crate) record_len: u64,
    pub(crate) sequence: u64,
    pub(crate) deleted: bool,
}

#[derive(Debug)]
pub(crate) enum DecodeResult {
    Eof,
    Truncated,
    Record(Record),
}

pub(crate) fn encoded_len(key_len: usize, value_len: usize) -> Result<u64> {
    let key_len = u64::try_from(key_len).map_err(|_| Error::InvalidArgument("key is too large"))?;
    let value_len =
        u64::try_from(value_len).map_err(|_| Error::InvalidArgument("value is too large"))?;
    RECORD_HEADER_LEN
        .checked_add(key_len)
        .and_then(|len| len.checked_add(value_len))
        .ok_or(Error::InvalidArgument("record length overflows u64"))
}

pub(crate) fn encode_record(
    timestamp_ms: u64,
    sequence: u64,
    key: &[u8],
    value: &[u8],
    deleted: bool,
) -> Result<Vec<u8>> {
    let key_len = u32::try_from(key.len())
        .map_err(|_| Error::InvalidArgument("key is larger than the on-disk format supports"))?;
    let value_len = u64::try_from(value.len())
        .map_err(|_| Error::InvalidArgument("value is larger than the on-disk format supports"))?;
    if deleted && !value.is_empty() {
        return Err(Error::InvalidArgument(
            "tombstones must have an empty value",
        ));
    }

    let flag = if deleted { FLAG_DELETE } else { FLAG_PUT };
    let mut body = Vec::with_capacity(29 + key.len() + value.len());
    body.extend_from_slice(&timestamp_ms.to_be_bytes());
    body.extend_from_slice(&sequence.to_be_bytes());
    body.extend_from_slice(&key_len.to_be_bytes());
    body.extend_from_slice(&value_len.to_be_bytes());
    body.push(flag);
    body.extend_from_slice(key);
    body.extend_from_slice(value);
    let checksum = crc32_parts(&[&body]);

    let mut encoded = Vec::with_capacity(4 + body.len());
    encoded.extend_from_slice(&checksum.to_be_bytes());
    encoded.extend_from_slice(&body);
    Ok(encoded)
}

pub(crate) fn decode_record<R: Read + Seek>(
    reader: &mut R,
    path: &std::path::Path,
    offset: u64,
    file_len: u64,
    options: &Options,
) -> Result<DecodeResult> {
    if offset == file_len {
        return Ok(DecodeResult::Eof);
    }
    let remaining = file_len.saturating_sub(offset);
    if remaining < RECORD_HEADER_LEN {
        return Ok(DecodeResult::Truncated);
    }

    let mut header = [0_u8; RECORD_HEADER_LEN as usize];
    reader.seek(SeekFrom::Start(offset))?;
    reader.read_exact(&mut header)?;

    let expected_crc = u32::from_be_bytes(header[0..4].try_into().expect("fixed-size slice"));
    let timestamp_ms = u64::from_be_bytes(header[4..12].try_into().expect("fixed-size slice"));
    let sequence = u64::from_be_bytes(header[12..20].try_into().expect("fixed-size slice"));
    let key_len = u32::from_be_bytes(header[20..24].try_into().expect("fixed-size slice")) as usize;
    let value_len_u64 = u64::from_be_bytes(header[24..32].try_into().expect("fixed-size slice"));
    let flag = header[32];

    if key_len > options.max_key_size {
        return Err(corruption(
            path,
            offset,
            "key length exceeds configured maximum",
        ));
    }
    if value_len_u64 > options.max_value_size as u64 {
        return Err(corruption(
            path,
            offset,
            "value length exceeds configured maximum",
        ));
    }
    let value_len = usize::try_from(value_len_u64)
        .map_err(|_| corruption(path, offset, "value length cannot fit in memory"))?;
    if flag != FLAG_PUT && flag != FLAG_DELETE {
        return Err(corruption(path, offset, "unknown record flag"));
    }
    if flag == FLAG_DELETE && value_len != 0 {
        return Err(corruption(path, offset, "tombstone has a non-empty value"));
    }

    let payload_len = key_len
        .checked_add(value_len)
        .ok_or_else(|| corruption(path, offset, "record payload length overflows"))?;
    let record_len = RECORD_HEADER_LEN
        .checked_add(payload_len as u64)
        .ok_or_else(|| corruption(path, offset, "record length overflows"))?;
    if record_len > remaining {
        return Ok(DecodeResult::Truncated);
    }

    let mut payload = vec![0_u8; payload_len];
    reader.read_exact(&mut payload)?;
    let actual_crc = crc32_parts(&[&header[4..], &payload]);
    if actual_crc != expected_crc {
        return Err(corruption(path, offset, "record checksum mismatch"));
    }

    let key = payload[..key_len].to_vec();
    let value = payload[key_len..].to_vec();
    Ok(DecodeResult::Record(Record {
        timestamp_ms,
        sequence,
        key,
        value,
        deleted: flag == FLAG_DELETE,
        encoded_len: record_len,
    }))
}

pub(crate) fn write_record<W: Write>(
    writer: &mut W,
    timestamp_ms: u64,
    sequence: u64,
    key: &[u8],
    value: &[u8],
    deleted: bool,
) -> Result<u64> {
    let bytes = encode_record(timestamp_ms, sequence, key, value, deleted)?;
    writer.write_all(&bytes)?;
    Ok(bytes.len() as u64)
}

pub(crate) fn corruption(path: &std::path::Path, offset: u64, reason: &str) -> Error {
    Error::Corruption {
        path: path.to_path_buf(),
        offset,
        reason: reason.to_owned(),
    }
}

/// Read the fixed record header and key only. This lets a valid hint file rebuild
/// the key directory without streaming every value during startup.
#[allow(clippy::too_many_arguments)]
pub(crate) fn validate_pointer(
    file: &mut std::fs::File,
    offset: u64,
    expected_len: u64,
    expected_sequence: u64,
    expected_key: &[u8],
    expected_deleted: bool,
    file_len: u64,
    options: &Options,
) -> Result<bool> {
    if offset
        .checked_add(expected_len)
        .is_none_or(|end| end > file_len)
    {
        return Ok(false);
    }
    if expected_len < RECORD_HEADER_LEN {
        return Ok(false);
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut header = [0_u8; RECORD_HEADER_LEN as usize];
    file.read_exact(&mut header)?;
    let sequence = u64::from_be_bytes(header[12..20].try_into().expect("fixed-size slice"));
    let key_len = u32::from_be_bytes(header[20..24].try_into().expect("fixed-size slice")) as usize;
    let value_len = u64::from_be_bytes(header[24..32].try_into().expect("fixed-size slice"));
    let flag = header[32];
    let actual_len = RECORD_HEADER_LEN
        .checked_add(key_len as u64)
        .and_then(|len| len.checked_add(value_len));
    if key_len > options.max_key_size
        || value_len > options.max_value_size as u64
        || sequence != expected_sequence
        || key_len != expected_key.len()
        || flag
            != (if expected_deleted {
                FLAG_DELETE
            } else {
                FLAG_PUT
            })
        || (expected_deleted && value_len != 0)
        || actual_len != Some(expected_len)
    {
        return Ok(false);
    }
    let mut key = vec![0_u8; key_len];
    file.read_exact(&mut key)?;
    if key != expected_key {
        return Ok(false);
    }
    Ok(true)
}

#[allow(dead_code)]
fn _assert_header_len_is_exact() {
    debug_assert_eq!(RECORD_HEADER_LEN as usize, 4 + 8 + 8 + 4 + 8 + 1);
}
