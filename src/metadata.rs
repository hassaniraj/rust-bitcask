use std::{
    fs::{self, File, OpenOptions},
    io::{Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use crate::{
    crc32::{crc32, crc32_parts},
    record::validate_pointer,
    Error, Options, Result,
};

const ACTIVE_MAGIC: &[u8; 4] = b"BCA1";
const HINT_MAGIC: &[u8; 4] = b"BCH1";
const MANIFEST_MAGIC: &[u8; 4] = b"BCM1";

#[derive(Debug, Clone)]
pub(crate) struct HintEntry {
    pub(crate) key: Vec<u8>,
    pub(crate) sequence: u64,
    pub(crate) offset: u64,
    pub(crate) record_len: u64,
    pub(crate) deleted: bool,
}

pub(crate) struct HintWriter {
    file: File,
    count: u64,
}

impl HintWriter {
    pub(crate) fn create(path: &Path) -> Result<Self> {
        let mut file = OpenOptions::new()
            .write(true)
            .read(true)
            .create_new(true)
            .open(path)?;
        file.write_all(HINT_MAGIC)?;
        file.write_all(&0_u64.to_be_bytes())?;
        Ok(Self { file, count: 0 })
    }

    pub(crate) fn push(&mut self, entry: &HintEntry) -> Result<()> {
        let key_len = u32::try_from(entry.key.len())
            .map_err(|_| Error::InvalidArgument("hint key is too large"))?;
        let mut body = Vec::with_capacity(29 + entry.key.len());
        body.extend_from_slice(&entry.sequence.to_be_bytes());
        body.extend_from_slice(&entry.offset.to_be_bytes());
        body.extend_from_slice(&entry.record_len.to_be_bytes());
        body.extend_from_slice(&key_len.to_be_bytes());
        body.push(u8::from(entry.deleted));
        body.extend_from_slice(&entry.key);
        let checksum = crc32(&body);
        self.file.write_all(&checksum.to_be_bytes())?;
        self.file.write_all(&body)?;
        self.count = self
            .count
            .checked_add(1)
            .ok_or(Error::InvalidArgument("too many hint entries"))?;
        Ok(())
    }

    pub(crate) fn finish(mut self) -> Result<()> {
        self.file.seek(SeekFrom::Start(4))?;
        self.file.write_all(&self.count.to_be_bytes())?;
        self.file.seek(SeekFrom::End(0))?;
        self.file.sync_all()?;
        Ok(())
    }
}

pub(crate) fn data_path(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("{id:020}.data"))
}

pub(crate) fn hint_path(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("{id:020}.hint"))
}

pub(crate) fn temp_data_path(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("{id:020}.data.tmp"))
}

pub(crate) fn temp_hint_path(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("{id:020}.hint.tmp"))
}

pub(crate) fn discover_data_files(dir: &Path) -> Result<Vec<(u64, PathBuf)>> {
    let mut files = Vec::new();
    for item in fs::read_dir(dir)? {
        let item = item?;
        let path = item.path();
        if !item.file_type()?.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(stem) = name.strip_suffix(".data") else {
            continue;
        };
        if stem.len() != 20 || !stem.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        if let Ok(id) = stem.parse::<u64>() {
            files.push((id, path));
        }
    }
    files.sort_by_key(|(id, _)| *id);
    Ok(files)
}

pub(crate) fn remove_temporary_files(dir: &Path) -> Result<()> {
    for item in fs::read_dir(dir)? {
        let item = item?;
        if !item.file_type()?.is_file() {
            continue;
        }
        let Some(name) = item.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if name.ends_with(".tmp") {
            fs::remove_file(item.path())?;
        }
    }
    Ok(())
}

pub(crate) fn write_active_pointer(dir: &Path, id: u64) -> Result<()> {
    let mut bytes = Vec::with_capacity(16);
    bytes.extend_from_slice(ACTIVE_MAGIC);
    bytes.extend_from_slice(&id.to_be_bytes());
    let checksum = crc32(&bytes);
    bytes.extend_from_slice(&checksum.to_be_bytes());

    let temporary = dir.join(".active.tmp");
    let final_path = dir.join(".active");
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&temporary)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    fs::rename(&temporary, &final_path)?;
    sync_directory(dir)?;
    Ok(())
}

pub(crate) fn read_active_pointer(dir: &Path) -> Result<Option<u64>> {
    let path = dir.join(".active");
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if bytes.len() != 16 || &bytes[..4] != ACTIVE_MAGIC {
        return Err(metadata_corruption(&path, "invalid active-file metadata"));
    }
    let expected = u32::from_be_bytes(bytes[12..16].try_into().expect("fixed-size slice"));
    if crc32(&bytes[..12]) != expected {
        return Err(metadata_corruption(
            &path,
            "active-file metadata checksum mismatch",
        ));
    }
    Ok(Some(u64::from_be_bytes(
        bytes[4..12].try_into().expect("fixed-size slice"),
    )))
}

#[derive(Debug, Clone)]
pub(crate) struct MergeManifest {
    pub(crate) active_id: u64,
    pub(crate) keep_ids: Vec<u64>,
}

pub(crate) fn write_manifest(dir: &Path, manifest: &MergeManifest) -> Result<()> {
    let count = u32::try_from(manifest.keep_ids.len())
        .map_err(|_| Error::InvalidArgument("too many files in merge manifest"))?;
    let mut bytes = Vec::with_capacity(20 + manifest.keep_ids.len() * 8);
    bytes.extend_from_slice(MANIFEST_MAGIC);
    bytes.extend_from_slice(&manifest.active_id.to_be_bytes());
    bytes.extend_from_slice(&count.to_be_bytes());
    for id in &manifest.keep_ids {
        bytes.extend_from_slice(&id.to_be_bytes());
    }
    let checksum = crc32(&bytes);
    bytes.extend_from_slice(&checksum.to_be_bytes());

    let temporary = dir.join(".merge.manifest.tmp");
    let final_path = dir.join(".merge.manifest");
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&temporary)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    fs::rename(&temporary, &final_path)?;
    sync_directory(dir)?;
    Ok(())
}

pub(crate) fn read_manifest(dir: &Path) -> Result<Option<MergeManifest>> {
    let path = dir.join(".merge.manifest");
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if bytes.len() < 20 || &bytes[..4] != MANIFEST_MAGIC {
        return Err(metadata_corruption(&path, "invalid merge manifest"));
    }
    let active_id = u64::from_be_bytes(bytes[4..12].try_into().expect("fixed-size slice"));
    let count = u32::from_be_bytes(bytes[12..16].try_into().expect("fixed-size slice")) as usize;
    let expected_len = 16_usize
        .checked_add(
            count
                .checked_mul(8)
                .ok_or_else(|| metadata_corruption(&path, "manifest length overflows"))?,
        )
        .and_then(|length| length.checked_add(4))
        .ok_or_else(|| metadata_corruption(&path, "manifest length overflows"))?;
    if bytes.len() != expected_len {
        return Err(metadata_corruption(&path, "merge manifest length mismatch"));
    }
    let expected_crc = u32::from_be_bytes(
        bytes[bytes.len() - 4..]
            .try_into()
            .expect("fixed-size slice"),
    );
    if crc32(&bytes[..bytes.len() - 4]) != expected_crc {
        return Err(metadata_corruption(
            &path,
            "merge manifest checksum mismatch",
        ));
    }
    let mut keep_ids = Vec::with_capacity(count);
    for chunk in bytes[16..16 + count * 8].chunks_exact(8) {
        keep_ids.push(u64::from_be_bytes(
            chunk.try_into().expect("fixed-size slice"),
        ));
    }
    if !keep_ids.contains(&active_id) {
        return Err(metadata_corruption(
            &path,
            "merge manifest omits the active file",
        ));
    }
    keep_ids.sort_unstable();
    keep_ids.dedup();
    Ok(Some(MergeManifest {
        active_id,
        keep_ids,
    }))
}

pub(crate) fn load_hint(
    dir: &Path,
    data_id: u64,
    data_len: u64,
    options: &Options,
) -> Result<Option<Vec<HintEntry>>> {
    let path = hint_path(dir, data_id);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if bytes.len() < 12 || &bytes[..4] != HINT_MAGIC {
        return Ok(None);
    }
    let count = u64::from_be_bytes(bytes[4..12].try_into().expect("fixed-size slice"));
    if count > ((bytes.len().saturating_sub(12)) / 33) as u64 {
        return Ok(None);
    }

    let data_file_path = data_path(dir, data_id);
    let mut data_file = File::open(&data_file_path)?;
    let mut cursor = 12_usize;
    let mut entries = Vec::with_capacity(usize::try_from(count).unwrap_or(0));
    for _ in 0..count {
        if bytes.len().saturating_sub(cursor) < 33 {
            return Ok(None);
        }
        let entry_start = cursor;
        let expected_crc = u32::from_be_bytes(
            bytes[cursor..cursor + 4]
                .try_into()
                .expect("fixed-size slice"),
        );
        cursor += 4;
        let sequence = u64::from_be_bytes(
            bytes[cursor..cursor + 8]
                .try_into()
                .expect("fixed-size slice"),
        );
        cursor += 8;
        let offset = u64::from_be_bytes(
            bytes[cursor..cursor + 8]
                .try_into()
                .expect("fixed-size slice"),
        );
        cursor += 8;
        let record_len = u64::from_be_bytes(
            bytes[cursor..cursor + 8]
                .try_into()
                .expect("fixed-size slice"),
        );
        cursor += 8;
        let key_len = u32::from_be_bytes(
            bytes[cursor..cursor + 4]
                .try_into()
                .expect("fixed-size slice"),
        ) as usize;
        cursor += 4;
        let flag = bytes[cursor];
        cursor += 1;
        if key_len > options.max_key_size || key_len > bytes.len().saturating_sub(cursor) {
            return Ok(None);
        }
        if flag > 1 {
            return Ok(None);
        }
        let key = bytes[cursor..cursor + key_len].to_vec();
        cursor += key_len;
        if crc32_parts(&[&bytes[entry_start + 4..cursor]]) != expected_crc {
            return Ok(None);
        }
        let deleted = flag == 1;
        let valid = validate_pointer(
            &mut data_file,
            offset,
            record_len,
            sequence,
            &key,
            deleted,
            data_len,
            options,
        )?;
        if !valid {
            return Ok(None);
        }
        entries.push(HintEntry {
            key,
            sequence,
            offset,
            record_len,
            deleted,
        });
    }
    if cursor != bytes.len() {
        return Ok(None);
    }
    Ok(Some(entries))
}

pub(crate) fn sync_directory(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        File::open(dir)?.sync_all()?;
    }
    Ok(())
}

pub(crate) fn cleanup_after_manifest(dir: &Path, manifest: &MergeManifest) -> Result<usize> {
    let keep: std::collections::HashSet<u64> = manifest.keep_ids.iter().copied().collect();
    let mut removed = 0;
    for (id, path) in discover_data_files(dir)? {
        if !keep.contains(&id) {
            fs::remove_file(path)?;
            let hint = hint_path(dir, id);
            match fs::remove_file(hint) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            removed += 1;
        }
    }
    // Also remove orphaned hint files left by an interrupted cleanup.
    for item in fs::read_dir(dir)? {
        let item = item?;
        if !item.file_type()?.is_file() {
            continue;
        }
        let path = item.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(stem) = name.strip_suffix(".hint") else {
            continue;
        };
        if stem.len() == 20 && stem.bytes().all(|byte| byte.is_ascii_digit()) {
            if let Ok(id) = stem.parse::<u64>() {
                if !keep.contains(&id) {
                    match fs::remove_file(path) {
                        Ok(()) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error.into()),
                    }
                }
            }
        }
    }
    let manifest_path = dir.join(".merge.manifest");
    fs::remove_file(manifest_path)?;
    sync_directory(dir)?;
    Ok(removed)
}

fn metadata_corruption(path: &Path, reason: &str) -> Error {
    Error::Corruption {
        path: path.to_path_buf(),
        offset: 0,
        reason: reason.to_owned(),
    }
}
