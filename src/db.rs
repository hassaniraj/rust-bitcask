use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::RwLock,
    time::{SystemTime, UNIX_EPOCH},
};

use crate::{
    lock::ProcessLock,
    metadata::{
        cleanup_after_manifest, data_path, discover_data_files, hint_path, load_hint,
        read_active_pointer, read_manifest, remove_temporary_files, sync_directory, temp_data_path,
        temp_hint_path, write_active_pointer, write_manifest, HintEntry, HintWriter, MergeManifest,
    },
    record::{decode_record, encoded_len, write_record, DecodeResult, Record, RecordPointer},
    Error, Options, Result,
};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MergeStats {
    /// Number of immutable source segments removed by this merge.
    pub files_removed: usize,
    /// Number of compacted segments created.
    pub files_created: usize,
    /// Number of live records copied into compacted segments.
    pub records_compacted: usize,
    /// Total encoded bytes written into compacted data segments.
    pub bytes_written: u64,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Stats {
    pub key_count: usize,
    pub data_file_count: usize,
    pub total_data_bytes: u64,
}

#[derive(Clone)]
struct KeyEntry {
    pointer: RecordPointer,
}

struct State {
    keydir: HashMap<Vec<u8>, KeyEntry>,
    active_id: Option<u64>,
    active_file: Option<File>,
    next_file_id: u64,
    next_sequence: u64,
    write_blocked: bool,
}

/// A single-process-writer, append-only key/value store inspired by Bitcask.
///
/// `Bitcask` is safe to share between threads. Writes are serialized and reads
/// may run concurrently. A process-level advisory lock prevents two writer
/// processes from opening the same directory at once.
pub struct Bitcask {
    dir: PathBuf,
    options: Options,
    state: RwLock<State>,
    _process_lock: Option<ProcessLock>,
}

impl Bitcask {
    /// Open or create a Bitcask directory with the default options.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_options(path, Options::default())
    }

    /// Open or create a Bitcask directory with explicit options.
    pub fn open_with_options(path: impl AsRef<Path>, options: Options) -> Result<Self> {
        options.validate()?;
        let dir = path.as_ref().to_path_buf();
        if options.read_only {
            if !dir.is_dir() {
                return Err(Error::InvalidArgument(
                    "read-only database directory does not exist",
                ));
            }
        } else {
            fs::create_dir_all(&dir)?;
        }

        let lock_path = dir.join(".bitcask.lock");
        let process_lock = if options.read_only {
            match OpenOptions::new().read(true).open(&lock_path) {
                Ok(file) => Some(acquire_lock(file, false, &dir)?),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            }
        } else {
            let file = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(&lock_path)?;
            Some(acquire_lock(file, true, &dir)?)
        };

        if !options.read_only {
            remove_temporary_files(&dir)?;
        }

        let all_files = discover_data_files(&dir)?;
        let manifest = read_manifest(&dir)?;
        let pointer_id = read_active_pointer(&dir)?;
        let active_candidate = manifest
            .as_ref()
            .map(|manifest| manifest.active_id)
            .or(pointer_id)
            .or_else(|| all_files.last().map(|(id, _)| *id));

        if let (Some(manifest), Some(pointer_id)) = (&manifest, pointer_id) {
            if manifest.active_id != pointer_id {
                return Err(Error::Corruption {
                    path: dir.join(".merge.manifest"),
                    offset: 0,
                    reason: "merge manifest and active-file marker disagree".to_owned(),
                });
            }
        }

        let allowed_ids: Option<HashSet<u64>> = manifest
            .as_ref()
            .map(|manifest| manifest.keep_ids.iter().copied().collect());
        let files: Vec<(u64, PathBuf)> = all_files
            .into_iter()
            .filter(|(id, _)| {
                allowed_ids
                    .as_ref()
                    .is_none_or(|allowed| allowed.contains(id))
            })
            .collect();

        if let Some(active_id) = active_candidate {
            if !files.iter().any(|(id, _)| *id == active_id) {
                return Err(Error::Corruption {
                    path: dir.join(".active"),
                    offset: 0,
                    reason: format!("active data file {active_id} is missing"),
                });
            }
        }
        if let Some(manifest) = &manifest {
            for retained_id in &manifest.keep_ids {
                if !files.iter().any(|(id, _)| id == retained_id) {
                    return Err(Error::Corruption {
                        path: dir.join(".merge.manifest"),
                        offset: 0,
                        reason: format!(
                            "merge manifest references missing data file {retained_id}"
                        ),
                    });
                }
            }
        }

        let mut keydir = HashMap::new();
        let mut max_sequence = 0_u64;
        for (id, path) in &files {
            let file_len = fs::metadata(path)?.len();
            let use_hint = Some(*id) != active_candidate;
            if use_hint {
                if let Some(entries) = load_hint(&dir, *id, file_len, &options)? {
                    for hint in entries {
                        max_sequence = max_sequence.max(hint.sequence);
                        apply_entry(
                            &mut keydir,
                            hint.key,
                            KeyEntry {
                                pointer: RecordPointer {
                                    file_id: *id,
                                    offset: hint.offset,
                                    record_len: hint.record_len,
                                    sequence: hint.sequence,
                                    deleted: hint.deleted,
                                },
                            },
                        );
                    }
                    continue;
                }
            }

            let repair_tail = !options.read_only && Some(*id) == active_candidate;
            scan_data_file(
                path,
                *id,
                repair_tail,
                &options,
                &mut keydir,
                &mut max_sequence,
            )?;
        }

        if let Some(manifest) = &manifest {
            if !options.read_only {
                cleanup_after_manifest(&dir, manifest)?;
            }
        }

        let max_file_id = discover_data_files(&dir)?
            .iter()
            .map(|(id, _)| *id)
            .max()
            .unwrap_or(0);
        let next_file_id = max_file_id
            .checked_add(1)
            .ok_or(Error::InvalidArgument("data file id space exhausted"))?;
        let next_sequence = max_sequence
            .checked_add(1)
            .ok_or(Error::SequenceExhausted)?;

        let (active_id, active_file, next_file_id) = if options.read_only {
            (active_candidate, None, next_file_id)
        } else {
            let new_id = next_file_id;
            let next_id = new_id
                .checked_add(1)
                .ok_or(Error::InvalidArgument("data file id space exhausted"))?;
            let file = create_active_file(&dir, new_id)?;
            (Some(new_id), Some(file), next_id)
        };

        Ok(Self {
            dir,
            options,
            state: RwLock::new(State {
                keydir,
                active_id,
                active_file,
                next_file_id,
                next_sequence,
                write_blocked: false,
            }),
            _process_lock: process_lock,
        })
    }

    /// Store a value. The latest successful put for a key wins.
    pub fn put(&self, key: &[u8], value: &[u8]) -> Result<()> {
        self.validate_key_value(key, value)?;
        let mut state = self.state.write().map_err(|_| Error::LockPoisoned)?;
        ensure_writable(&self.options)?;
        self.append_locked(&mut state, key, value, false)
    }

    /// Retrieve a value. A missing key or a key deleted by a tombstone returns `None`.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let state = self.state.read().map_err(|_| Error::LockPoisoned)?;
        let Some(entry) = state.keydir.get(key) else {
            return Ok(None);
        };
        if entry.pointer.deleted {
            return Ok(None);
        }
        let record = read_pointer(&self.dir, key, &entry.pointer, &self.options)?;
        Ok(Some(record.value))
    }

    /// Append a tombstone for a present key. Returns `false` when the key is absent.
    pub fn delete(&self, key: &[u8]) -> Result<bool> {
        let mut state = self.state.write().map_err(|_| Error::LockPoisoned)?;
        ensure_writable(&self.options)?;
        if state.write_blocked {
            return Err(Error::MaintenanceRequired);
        }
        let Some(entry) = state.keydir.get(key) else {
            return Ok(false);
        };
        if entry.pointer.deleted {
            return Ok(false);
        }
        self.append_locked(&mut state, key, &[], true)?;
        Ok(true)
    }

    /// Return all live keys in bytewise sorted order.
    pub fn keys(&self) -> Result<Vec<Vec<u8>>> {
        let state = self.state.read().map_err(|_| Error::LockPoisoned)?;
        let mut keys: Vec<Vec<u8>> = state
            .keydir
            .iter()
            .filter(|(_, entry)| !entry.pointer.deleted)
            .map(|(key, _)| key.clone())
            .collect();
        keys.sort();
        Ok(keys)
    }

    /// Alias for [`keys`](Self::keys), matching the original Bitcask API name.
    pub fn list_keys(&self) -> Result<Vec<Vec<u8>>> {
        self.keys()
    }

    /// Fold over live records in bytewise key order.
    ///
    /// The current implementation materializes a sorted snapshot before invoking
    /// the callback; use point reads for large databases.
    pub fn fold<T, F>(&self, initial: T, mut f: F) -> Result<T>
    where
        F: FnMut(&[u8], &[u8], T) -> T,
    {
        let entries = self.scan()?;
        Ok(entries
            .into_iter()
            .fold(initial, |acc, (key, value)| f(&key, &value, acc)))
    }

    /// Return all live key/value pairs in bytewise key order.
    ///
    /// This is a materialized snapshot; large databases should prefer point reads.
    pub fn scan(&self) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let state = self.state.read().map_err(|_| Error::LockPoisoned)?;
        let mut entries: Vec<(Vec<u8>, RecordPointer)> = state
            .keydir
            .iter()
            .filter(|(_, entry)| !entry.pointer.deleted)
            .map(|(key, entry)| (key.clone(), entry.pointer.clone()))
            .collect();
        entries.sort_by(|left, right| left.0.cmp(&right.0));
        let mut result = Vec::with_capacity(entries.len());
        for (key, pointer) in entries {
            let record = read_pointer(&self.dir, &key, &pointer, &self.options)?;
            result.push((key, record.value));
        }
        Ok(result)
    }

    pub fn len(&self) -> Result<usize> {
        let state = self.state.read().map_err(|_| Error::LockPoisoned)?;
        Ok(state
            .keydir
            .values()
            .filter(|entry| !entry.pointer.deleted)
            .count())
    }

    pub fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }

    /// Flush userspace buffers and request durable storage of the active segment.
    pub fn sync(&self) -> Result<()> {
        let state = self.state.read().map_err(|_| Error::LockPoisoned)?;
        if let Some(file) = &state.active_file {
            file.sync_all()?;
        }
        sync_directory(&self.dir)?;
        Ok(())
    }

    /// Sync and release the database lock by consuming this handle.
    pub fn close(self) -> Result<()> {
        self.sync()
    }

    pub fn stats(&self) -> Result<Stats> {
        let state = self.state.read().map_err(|_| Error::LockPoisoned)?;
        let files = discover_data_files(&self.dir)?;
        let mut total_data_bytes = 0_u64;
        for (_, path) in &files {
            total_data_bytes = total_data_bytes.saturating_add(fs::metadata(path)?.len());
        }
        Ok(Stats {
            key_count: state
                .keydir
                .values()
                .filter(|entry| !entry.pointer.deleted)
                .count(),
            data_file_count: files.len(),
            total_data_bytes,
        })
    }

    /// Compact immutable segments. The active segment is never rewritten.
    ///
    /// The merge is crash-safe: compacted files are fsynced first, then a small
    /// checksummed manifest commits the new set before source files are removed.
    pub fn merge(&self) -> Result<MergeStats> {
        let mut state = self.state.write().map_err(|_| Error::LockPoisoned)?;
        ensure_writable(&self.options)?;
        if state.write_blocked {
            return Err(Error::MaintenanceRequired);
        }
        let active_id = state.active_id.ok_or(Error::ReadOnly)?;
        if let Some(active_file) = &state.active_file {
            active_file.sync_all()?;
        }

        let all_files = discover_data_files(&self.dir)?;
        let inactive_ids: BTreeSet<u64> = all_files
            .iter()
            .map(|(id, _)| *id)
            .filter(|id| *id != active_id)
            .collect();
        if inactive_ids.is_empty() {
            return Ok(MergeStats::default());
        }

        let mut candidates: Vec<(Vec<u8>, RecordPointer)> = state
            .keydir
            .iter()
            .filter(|(_, entry)| entry.pointer.file_id != active_id && !entry.pointer.deleted)
            .map(|(key, entry)| (key.clone(), entry.pointer.clone()))
            .collect();
        candidates.sort_by(|left, right| left.0.cmp(&right.0));

        let mut reserved_ids = Vec::new();
        let build_result = build_outputs(
            &self.dir,
            &self.options,
            &mut state.next_file_id,
            &mut reserved_ids,
            &candidates,
        );
        let mut outputs = match build_result {
            Ok(outputs) => outputs,
            Err(error) => {
                cleanup_output_ids(&self.dir, &reserved_ids);
                return Err(error);
            }
        };

        // Rename all staged files before publishing the manifest. Until the
        // manifest is durable, every source segment remains available.
        for output in &outputs {
            if let Err(error) = fs::rename(&output.data_tmp, &output.data_final) {
                cleanup_outputs(&self.dir, &outputs);
                return Err(error.into());
            }
            if let Err(error) = fs::rename(&output.hint_tmp, &output.hint_final) {
                cleanup_outputs(&self.dir, &outputs);
                return Err(error.into());
            }
        }
        sync_directory(&self.dir)?;

        let mut keep_ids: Vec<u64> = outputs.iter().map(|output| output.id).collect();
        keep_ids.push(active_id);
        keep_ids.sort_unstable();
        keep_ids.dedup();
        let manifest = MergeManifest {
            active_id,
            keep_ids,
        };
        if let Err(error) = write_manifest(&self.dir, &manifest) {
            // A manifest write can fail after its rename (the commit point).
            // Fail closed until reopen resolves whether the commit landed.
            state.write_blocked = true;
            return Err(error);
        }

        // The manifest is now the commit point. Update the in-memory keydir
        // before cleanup so the live handle never points at files being removed.
        state
            .keydir
            .retain(|_, entry| entry.pointer.file_id == active_id);
        for output in &outputs {
            for (key, pointer) in &output.entries {
                state.keydir.insert(
                    key.clone(),
                    KeyEntry {
                        pointer: pointer.clone(),
                    },
                );
            }
        }

        let files_created = outputs.len();
        let records_compacted = outputs.iter().map(|output| output.entries.len()).sum();
        let bytes_written = outputs.iter().map(|output| output.bytes_written).sum();
        let files_removed = match cleanup_after_manifest(&self.dir, &manifest) {
            Ok(removed) => removed,
            Err(error) => {
                state.write_blocked = true;
                return Err(error);
            }
        };
        outputs.clear();

        Ok(MergeStats {
            files_removed,
            files_created,
            records_compacted,
            bytes_written,
        })
    }

    fn validate_key_value(&self, key: &[u8], value: &[u8]) -> Result<()> {
        if key.len() > self.options.max_key_size {
            return Err(Error::InvalidArgument(
                "key exceeds configured maximum size",
            ));
        }
        if value.len() > self.options.max_value_size {
            return Err(Error::InvalidArgument(
                "value exceeds configured maximum size",
            ));
        }
        let _ = encoded_len(key.len(), value.len())?;
        Ok(())
    }

    fn append_locked(
        &self,
        state: &mut State,
        key: &[u8],
        value: &[u8],
        deleted: bool,
    ) -> Result<()> {
        if state.write_blocked {
            return Err(Error::MaintenanceRequired);
        }
        if state.next_sequence == u64::MAX {
            return Err(Error::SequenceExhausted);
        }
        let sequence = state.next_sequence;
        let timestamp_ms = now_millis();
        let record_len = encoded_len(key.len(), value.len())?;
        ensure_active_capacity(&self.dir, &self.options, state, record_len)?;

        let file_id = state.active_id.ok_or(Error::ReadOnly)?;
        let file = state.active_file.as_mut().ok_or(Error::ReadOnly)?;
        let offset = file.metadata()?.len();
        let result = write_record(file, timestamp_ms, sequence, key, value, deleted);
        let written = match result {
            Ok(written) => written,
            Err(error) => {
                if !rollback_append(file, offset) {
                    state.write_blocked = true;
                }
                return Err(error);
            }
        };
        if self.options.sync_on_write {
            if let Err(error) = file.sync_data() {
                if !rollback_append(file, offset) {
                    state.write_blocked = true;
                }
                return Err(error.into());
            }
        }

        state.keydir.insert(
            key.to_vec(),
            KeyEntry {
                pointer: RecordPointer {
                    file_id,
                    offset,
                    record_len: written,
                    sequence,
                    deleted,
                },
            },
        );
        state.next_sequence = sequence + 1;
        Ok(())
    }
}

impl Drop for Bitcask {
    fn drop(&mut self) {
        if let Ok(state) = self.state.get_mut() {
            if let Some(file) = &state.active_file {
                let _ = file.sync_all();
            }
        }
    }
}

struct PendingOutput {
    id: u64,
    data_tmp: PathBuf,
    hint_tmp: PathBuf,
    data_final: PathBuf,
    hint_final: PathBuf,
    entries: Vec<(Vec<u8>, RecordPointer)>,
    bytes_written: u64,
}

struct OutputBuilder {
    id: u64,
    data_file: File,
    hint_writer: HintWriter,
    data_tmp: PathBuf,
    hint_tmp: PathBuf,
    data_final: PathBuf,
    hint_final: PathBuf,
    offset: u64,
    entries: Vec<(Vec<u8>, RecordPointer)>,
    bytes_written: u64,
}

impl OutputBuilder {
    fn create(dir: &Path, id: u64) -> Result<Self> {
        let data_tmp = temp_data_path(dir, id);
        let hint_tmp = temp_hint_path(dir, id);
        let data_file = OpenOptions::new()
            .write(true)
            .read(true)
            .create_new(true)
            .open(&data_tmp)?;
        let hint_writer = HintWriter::create(&hint_tmp)?;
        Ok(Self {
            id,
            data_file,
            hint_writer,
            data_tmp,
            hint_tmp,
            data_final: data_path(dir, id),
            hint_final: hint_path(dir, id),
            offset: 0,
            entries: Vec::new(),
            bytes_written: 0,
        })
    }

    fn push(&mut self, key: &[u8], record: &Record) -> Result<()> {
        let offset = self.offset;
        let len = write_record(
            &mut self.data_file,
            record.timestamp_ms,
            record.sequence,
            key,
            &record.value,
            false,
        )?;
        self.hint_writer.push(&HintEntry {
            key: key.to_vec(),
            sequence: record.sequence,
            offset,
            record_len: len,
            deleted: false,
        })?;
        self.entries.push((
            key.to_vec(),
            RecordPointer {
                file_id: self.id,
                offset,
                record_len: len,
                sequence: record.sequence,
                deleted: false,
            },
        ));
        self.offset = self.offset.saturating_add(len);
        self.bytes_written = self.bytes_written.saturating_add(len);
        Ok(())
    }

    fn finish(self) -> Result<PendingOutput> {
        self.data_file.sync_all()?;
        self.hint_writer.finish()?;
        Ok(PendingOutput {
            id: self.id,
            data_tmp: self.data_tmp,
            hint_tmp: self.hint_tmp,
            data_final: self.data_final,
            hint_final: self.hint_final,
            entries: self.entries,
            bytes_written: self.bytes_written,
        })
    }
}

fn build_outputs(
    dir: &Path,
    options: &Options,
    next_file_id: &mut u64,
    reserved_ids: &mut Vec<u64>,
    candidates: &[(Vec<u8>, RecordPointer)],
) -> Result<Vec<PendingOutput>> {
    let mut outputs = Vec::new();
    let mut current: Option<OutputBuilder> = None;
    for (key, pointer) in candidates {
        let record = read_pointer(dir, key, pointer, options)?;
        let len = record.encoded_len;
        let should_rotate = current.as_ref().is_some_and(|builder| {
            builder.offset > 0 && builder.offset.saturating_add(len) > options.max_data_file_size
        });
        if should_rotate {
            let finished = current.take().expect("checked above").finish()?;
            outputs.push(finished);
        }
        if current.is_none() {
            let id = *next_file_id;
            *next_file_id = id
                .checked_add(1)
                .ok_or(Error::InvalidArgument("data file id space exhausted"))?;
            reserved_ids.push(id);
            current = Some(OutputBuilder::create(dir, id)?);
        }
        current
            .as_mut()
            .expect("created above")
            .push(key, &record)?;
    }
    if let Some(builder) = current {
        outputs.push(builder.finish()?);
    }
    Ok(outputs)
}

fn cleanup_outputs(dir: &Path, outputs: &[PendingOutput]) {
    for output in outputs {
        for path in [
            &output.data_tmp,
            &output.hint_tmp,
            &output.data_final,
            &output.hint_final,
        ] {
            let _ = fs::remove_file(path);
        }
    }
}

fn cleanup_output_ids(dir: &Path, ids: &[u64]) {
    for id in ids {
        for path in [
            temp_data_path(dir, *id),
            temp_hint_path(dir, *id),
            data_path(dir, *id),
            hint_path(dir, *id),
        ] {
            let _ = fs::remove_file(path);
        }
    }
}

fn ensure_active_capacity(
    dir: &Path,
    options: &Options,
    state: &mut State,
    upcoming_len: u64,
) -> Result<()> {
    let active_file = state.active_file.as_ref().ok_or(Error::ReadOnly)?;
    let current_len = active_file.metadata()?.len();
    if current_len == 0 || current_len.saturating_add(upcoming_len) <= options.max_data_file_size {
        return Ok(());
    }

    active_file.sync_all()?;
    let new_id = state.next_file_id;
    let next_id = new_id
        .checked_add(1)
        .ok_or(Error::InvalidArgument("data file id space exhausted"))?;
    let new_file = match create_active_file(dir, new_id) {
        Ok(file) => file,
        Err(error) => {
            // The active marker may have been renamed even if its directory
            // fsync failed. Do not append to either generation until reopen.
            state.write_blocked = true;
            return Err(error);
        }
    };
    state.active_id = Some(new_id);
    state.active_file = Some(new_file);
    state.next_file_id = next_id;
    Ok(())
}

fn create_active_file(dir: &Path, id: u64) -> Result<File> {
    let path = data_path(dir, id);
    let file = OpenOptions::new()
        .create_new(true)
        .read(true)
        .append(true)
        .open(&path)?;
    file.sync_all()?;
    write_active_pointer(dir, id)?;
    Ok(file)
}

fn scan_data_file(
    path: &Path,
    file_id: u64,
    repair_tail: bool,
    options: &Options,
    keydir: &mut HashMap<Vec<u8>, KeyEntry>,
    max_sequence: &mut u64,
) -> Result<()> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(repair_tail)
        .open(path)?;
    let mut offset = 0_u64;
    let mut file_len = file.metadata()?.len();
    loop {
        match decode_record(&mut file, path, offset, file_len, options)? {
            DecodeResult::Eof => break,
            DecodeResult::Truncated => {
                if !repair_tail {
                    return Err(Error::Corruption {
                        path: path.to_path_buf(),
                        offset,
                        reason: "truncated record in an immutable segment".to_owned(),
                    });
                }
                file.set_len(offset)?;
                file.sync_all()?;
                break;
            }
            DecodeResult::Record(record) => {
                *max_sequence = (*max_sequence).max(record.sequence);
                let pointer = RecordPointer {
                    file_id,
                    offset,
                    record_len: record.encoded_len,
                    sequence: record.sequence,
                    deleted: record.deleted,
                };
                apply_entry(keydir, record.key, KeyEntry { pointer });
                offset = offset.saturating_add(record.encoded_len);
            }
        }
    }
    Ok(())
}

fn apply_entry(keydir: &mut HashMap<Vec<u8>, KeyEntry>, key: Vec<u8>, incoming: KeyEntry) {
    let replace = keydir.get(&key).is_none_or(|existing| {
        incoming.pointer.sequence > existing.pointer.sequence
            || (incoming.pointer.sequence == existing.pointer.sequence
                && incoming.pointer.file_id > existing.pointer.file_id)
    });
    if replace {
        keydir.insert(key, incoming);
    }
}

fn read_pointer(
    dir: &Path,
    key: &[u8],
    pointer: &RecordPointer,
    options: &Options,
) -> Result<Record> {
    let path = data_path(dir, pointer.file_id);
    let mut file = File::open(&path)?;
    let file_len = file.metadata()?.len();
    match decode_record(&mut file, &path, pointer.offset, file_len, options)? {
        DecodeResult::Record(record) => {
            if record.key != key
                || record.sequence != pointer.sequence
                || record.encoded_len != pointer.record_len
                || record.deleted != pointer.deleted
            {
                return Err(Error::Corruption {
                    path,
                    offset: pointer.offset,
                    reason: "key directory pointer does not match the record".to_owned(),
                });
            }
            Ok(record)
        }
        DecodeResult::Eof | DecodeResult::Truncated => Err(Error::Corruption {
            path,
            offset: pointer.offset,
            reason: "key directory points outside a complete record".to_owned(),
        }),
    }
}

fn rollback_append(file: &mut File, original_len: u64) -> bool {
    file.set_len(original_len).is_ok()
        && file.sync_data().is_ok()
        && file.seek(SeekFrom::End(0)).is_ok()
}

fn ensure_writable(options: &Options) -> Result<()> {
    if options.read_only {
        Err(Error::ReadOnly)
    } else {
        Ok(())
    }
}

fn acquire_lock(file: File, exclusive: bool, dir: &Path) -> Result<ProcessLock> {
    ProcessLock::new(file, exclusive, dir).map_err(|error| {
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            Error::Locked(dir.to_path_buf())
        } else {
            Error::Io(error)
        }
    })
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}
