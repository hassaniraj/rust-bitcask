//! A small, embeddable Bitcask-inspired key/value store.
//!
//! The engine uses append-only data segments and an in-memory key directory.
//! Deletions are represented by tombstone records. Immutable segments can be
//! compacted into new data files accompanied by checksummed hint files.
//!
//! This crate intentionally defines its own checksummed record format; it is
//! behaviorally Bitcask-like, but it is not binary-compatible with Erlang
//! Bitcask data files.

mod crc32;
mod db;
mod error;
mod lock;
mod metadata;
mod record;

pub use db::{Bitcask, MergeStats, Stats};
pub use error::{Error, Result};

/// Runtime configuration for a Bitcask database.
#[derive(Clone, Debug)]
pub struct Options {
    /// Target maximum size for a data segment. A single record larger than
    /// this threshold is allowed to occupy a segment by itself.
    pub max_data_file_size: u64,
    /// Call `sync_data` after each successful put/delete.
    pub sync_on_write: bool,
    /// Open without creating files or accepting writes.
    pub read_only: bool,
    /// Maximum key length, in bytes.
    pub max_key_size: usize,
    /// Maximum value length, in bytes.
    pub max_value_size: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            max_data_file_size: 64 * 1024 * 1024,
            sync_on_write: false,
            read_only: false,
            max_key_size: 1024 * 1024,
            max_value_size: 256 * 1024 * 1024,
        }
    }
}

impl Options {
    fn validate(&self) -> Result<()> {
        if self.max_data_file_size == 0 {
            return Err(Error::InvalidArgument(
                "max_data_file_size must be non-zero",
            ));
        }
        if self.max_key_size > u32::MAX as usize {
            return Err(Error::InvalidArgument(
                "max_key_size exceeds the on-disk format",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs::{self, OpenOptions},
        io::Write,
        path::PathBuf,
        sync::{
            atomic::{AtomicU64, Ordering},
            Arc,
        },
        thread,
    };

    use super::{metadata, Bitcask, Error, Options};

    static NEXT_DIR: AtomicU64 = AtomicU64::new(1);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("rust-bitcask-test-{}-{id}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &PathBuf {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn small_options() -> Options {
        Options {
            max_data_file_size: 160,
            max_key_size: 1024,
            max_value_size: 1024 * 1024,
            ..Options::default()
        }
    }

    #[test]
    fn put_get_overwrite_delete_and_empty_values() {
        let dir = TestDir::new();
        let db = Bitcask::open(dir.path()).unwrap();

        db.put(b"alpha", b"one").unwrap();
        assert_eq!(db.get(b"alpha").unwrap(), Some(b"one".to_vec()));
        db.put(b"alpha", b"two").unwrap();
        assert_eq!(db.get(b"alpha").unwrap(), Some(b"two".to_vec()));
        db.put(b"empty", b"").unwrap();
        assert_eq!(db.get(b"empty").unwrap(), Some(Vec::new()));
        assert!(db.delete(b"alpha").unwrap());
        assert_eq!(db.get(b"alpha").unwrap(), None);
        assert!(!db.delete(b"alpha").unwrap());
        assert!(!db.delete(b"missing").unwrap());
        assert_eq!(db.len().unwrap(), 1);
        assert_eq!(db.list_keys().unwrap(), vec![b"empty".to_vec()]);
        let total_bytes = db
            .fold(0_usize, |key, value, total| total + key.len() + value.len())
            .unwrap();
        assert_eq!(total_bytes, 5);
    }

    #[test]
    fn persists_across_reopen_and_rebuilds_keydir() {
        let dir = TestDir::new();
        {
            let db = Bitcask::open(dir.path()).unwrap();
            db.put(b"a", b"first").unwrap();
            db.put(b"b", b"second").unwrap();
            db.put(b"a", b"latest").unwrap();
            db.delete(b"b").unwrap();
            db.sync().unwrap();
        }
        let db = Bitcask::open(dir.path()).unwrap();
        assert_eq!(db.get(b"a").unwrap(), Some(b"latest".to_vec()));
        assert_eq!(db.get(b"b").unwrap(), None);
        assert_eq!(db.keys().unwrap(), vec![b"a".to_vec()]);
    }

    #[test]
    fn rotates_segments_and_merge_removes_obsolete_versions() {
        let dir = TestDir::new();
        let db = Bitcask::open_with_options(dir.path(), small_options()).unwrap();
        for index in 0..20 {
            db.put(format!("key-{index:02}").as_bytes(), &vec![index as u8; 40])
                .unwrap();
        }
        for index in 0..10 {
            db.put(format!("key-{index:02}").as_bytes(), b"new")
                .unwrap();
        }
        assert!(db.stats().unwrap().data_file_count > 2);
        let before = db.scan().unwrap();
        let merged = db.merge().unwrap();
        assert!(merged.files_removed > 0);
        assert_eq!(db.scan().unwrap(), before);
        assert!(db.stats().unwrap().data_file_count < 25);
    }

    #[test]
    fn compacted_hint_files_rebuild_keydir_on_reopen() {
        let dir = TestDir::new();
        {
            let db = Bitcask::open_with_options(dir.path(), small_options()).unwrap();
            for i in 0..12 {
                db.put(format!("k{i}").as_bytes(), format!("v{i}").as_bytes())
                    .unwrap();
            }
            db.merge().unwrap();
            assert!(fs::read_dir(dir.path()).unwrap().any(|item| {
                item.unwrap()
                    .path()
                    .extension()
                    .is_some_and(|ext| ext == "hint")
            }));
        }
        let db = Bitcask::open(dir.path()).unwrap();
        for i in 0..12 {
            assert_eq!(
                db.get(format!("k{i}").as_bytes()).unwrap(),
                Some(format!("v{i}").into_bytes())
            );
        }
    }

    #[test]
    fn corrupt_hint_falls_back_to_data_scan() {
        let dir = TestDir::new();
        {
            let db = Bitcask::open_with_options(dir.path(), small_options()).unwrap();
            for i in 0..8 {
                db.put(format!("key{i}").as_bytes(), b"value").unwrap();
            }
            db.merge().unwrap();
        }
        let hint = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(std::result::Result::ok)
            .map(|item| item.path())
            .find(|path| path.extension().is_some_and(|ext| ext == "hint"))
            .unwrap();
        let mut bytes = fs::read(&hint).unwrap();
        *bytes.last_mut().unwrap() ^= 0x80;
        fs::write(hint, bytes).unwrap();

        let db = Bitcask::open(dir.path()).unwrap();
        for i in 0..8 {
            assert_eq!(
                db.get(format!("key{i}").as_bytes()).unwrap(),
                Some(b"value".to_vec())
            );
        }
    }

    #[test]
    fn committed_merge_manifest_ignores_uncommitted_orphan_segments() {
        let dir = TestDir::new();
        {
            let db = Bitcask::open_with_options(dir.path(), small_options()).unwrap();
            for i in 0..16 {
                db.put(
                    format!("manifest-key-{i}").as_bytes(),
                    format!("manifest-value-{i}").as_bytes(),
                )
                .unwrap();
            }
            let result = db.merge().unwrap();
            assert!(result.files_created > 0);
        }

        let active_bytes = fs::read(dir.path().join(".active")).unwrap();
        let active_id = u64::from_be_bytes(active_bytes[4..12].try_into().unwrap());
        let keep_ids: Vec<u64> = metadata::discover_data_files(dir.path())
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        // Simulate a segment from a merge that never reached its manifest
        // commit point. The committed manifest must make it non-authoritative.
        let orphan = dir.path().join("00000000000000000000.data");
        fs::write(&orphan, b"not a valid data segment; manifest must skip it").unwrap();
        metadata::write_manifest(
            dir.path(),
            &metadata::MergeManifest {
                active_id,
                keep_ids,
            },
        )
        .unwrap();

        let db = Bitcask::open(dir.path()).unwrap();
        assert!(!orphan.exists());
        for i in 0..16 {
            assert_eq!(
                db.get(format!("manifest-key-{i}").as_bytes()).unwrap(),
                Some(format!("manifest-value-{i}").into_bytes())
            );
        }
    }

    #[test]
    fn recovers_a_truncated_tail_of_the_last_active_file() {
        let dir = TestDir::new();
        {
            let db = Bitcask::open(dir.path()).unwrap();
            db.put(b"safe", b"value").unwrap();
            db.sync().unwrap();
        }
        let active_id = fs::read(dir.path().join(".active")).unwrap();
        let id = u64::from_be_bytes(active_id[4..12].try_into().unwrap());
        let data_path = dir.path().join(format!("{id:020}.data"));
        let original_len = fs::metadata(&data_path).unwrap().len();
        let mut file = OpenOptions::new().append(true).open(&data_path).unwrap();
        file.write_all(&[0xAA, 0xBB, 0xCC]).unwrap();
        drop(file);

        let db = Bitcask::open(dir.path()).unwrap();
        assert_eq!(db.get(b"safe").unwrap(), Some(b"value".to_vec()));
        assert_eq!(fs::metadata(&data_path).unwrap().len(), original_len);
    }

    #[test]
    fn complete_record_checksum_failure_is_not_silently_discarded() {
        let dir = TestDir::new();
        {
            let db = Bitcask::open(dir.path()).unwrap();
            db.put(b"key", b"value").unwrap();
            db.sync().unwrap();
        }
        let active = fs::read(dir.path().join(".active")).unwrap();
        let id = u64::from_be_bytes(active[4..12].try_into().unwrap());
        let data_path = dir.path().join(format!("{id:020}.data"));
        let mut bytes = fs::read(&data_path).unwrap();
        bytes[0] ^= 0x01;
        fs::write(data_path, bytes).unwrap();
        assert!(matches!(
            Bitcask::open(dir.path()),
            Err(Error::Corruption { .. })
        ));
    }

    #[test]
    fn one_writer_process_lock_is_enforced_and_released_on_drop() {
        let dir = TestDir::new();
        let first = Bitcask::open(dir.path()).unwrap();
        assert!(matches!(Bitcask::open(dir.path()), Err(Error::Locked(_))));
        drop(first);
        assert!(Bitcask::open(dir.path()).is_ok());
    }

    #[test]
    fn read_only_mode_rejects_mutations() {
        let dir = TestDir::new();
        {
            let db = Bitcask::open(dir.path()).unwrap();
            db.put(b"key", b"value").unwrap();
        }
        let options = Options {
            read_only: true,
            ..Options::default()
        };
        let db = Bitcask::open_with_options(dir.path(), options).unwrap();
        assert_eq!(db.get(b"key").unwrap(), Some(b"value".to_vec()));
        assert!(matches!(db.put(b"other", b"value"), Err(Error::ReadOnly)));
        assert!(matches!(db.delete(b"key"), Err(Error::ReadOnly)));
        assert!(matches!(db.merge(), Err(Error::ReadOnly)));
    }

    #[test]
    fn concurrent_threads_do_not_lose_updates() {
        let dir = TestDir::new();
        let db = Arc::new(Bitcask::open(dir.path()).unwrap());
        let mut threads = Vec::new();
        for worker in 0..8 {
            let db = Arc::clone(&db);
            threads.push(thread::spawn(move || {
                for item in 0..100 {
                    let key = format!("{worker}-{item}");
                    db.put(key.as_bytes(), key.as_bytes()).unwrap();
                }
            }));
        }
        for handle in threads {
            handle.join().unwrap();
        }
        assert_eq!(db.len().unwrap(), 800);
        for worker in 0..8 {
            for item in 0..100 {
                let key = format!("{worker}-{item}");
                assert_eq!(db.get(key.as_bytes()).unwrap(), Some(key.into_bytes()));
            }
        }
    }

    #[test]
    fn deterministic_operation_sequence_matches_hashmap_oracle() {
        use std::collections::HashMap;
        let dir = TestDir::new();
        let mut oracle = HashMap::<Vec<u8>, Vec<u8>>::new();
        let mut seed = 0x1234_5678_u64;
        {
            let db = Bitcask::open_with_options(dir.path(), small_options()).unwrap();
            for step in 0..1_000 {
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                let key = format!("k{}", (seed >> 32) % 41).into_bytes();
                if seed & 3 == 0 {
                    let was_present = oracle.remove(&key).is_some();
                    assert_eq!(db.delete(&key).unwrap(), was_present);
                } else {
                    let value = format!("v-{step}-{}", seed & 0xFFFF).into_bytes();
                    db.put(&key, &value).unwrap();
                    oracle.insert(key, value);
                }
                if step % 73 == 0 {
                    db.merge().unwrap();
                }
            }
            let mut expected: Vec<_> = oracle.into_iter().collect();
            expected.sort_by(|left, right| left.0.cmp(&right.0));
            assert_eq!(db.scan().unwrap(), expected);
            db.sync().unwrap();
            drop(db);
            let reopened = Bitcask::open(dir.path()).unwrap();
            assert_eq!(reopened.scan().unwrap(), expected);
        }
    }

    #[test]
    fn merge_does_not_resurrect_a_key_deleted_in_an_inactive_segment() {
        let dir = TestDir::new();
        let db = Bitcask::open_with_options(dir.path(), small_options()).unwrap();

        db.put(b"target", b"old").unwrap();
        db.put(b"filler-1", &vec![1; 100]).unwrap();
        db.put(b"target", b"newest").unwrap();
        db.put(b"filler-2", &vec![2; 100]).unwrap();
        assert!(db.delete(b"target").unwrap());
        db.put(b"filler-3", &vec![3; 100]).unwrap();

        assert!(db.stats().unwrap().data_file_count >= 4);
        db.merge().unwrap();
        assert_eq!(db.get(b"target").unwrap(), None);
        drop(db);

        let reopened = Bitcask::open(dir.path()).unwrap();
        assert_eq!(reopened.get(b"target").unwrap(), None);
    }

    #[test]
    fn truncated_immutable_segment_is_reported_not_repaired() {
        let dir = TestDir::new();
        {
            let db = Bitcask::open_with_options(dir.path(), small_options()).unwrap();
            db.put(b"first", b"value-1").unwrap();
            db.put(b"second", &vec![9; 150]).unwrap();
            db.sync().unwrap();
        }

        let active_bytes = fs::read(dir.path().join(".active")).unwrap();
        let active_id = u64::from_be_bytes(active_bytes[4..12].try_into().unwrap());
        let immutable = metadata::discover_data_files(dir.path())
            .unwrap()
            .into_iter()
            .find(|(id, _)| *id != active_id)
            .map(|(_, path)| path)
            .unwrap();
        let mut file = OpenOptions::new().append(true).open(&immutable).unwrap();
        file.write_all(&[0xDE, 0xAD]).unwrap();
        drop(file);

        assert!(matches!(
            Bitcask::open(dir.path()),
            Err(Error::Corruption { .. })
        ));
    }

    #[test]
    fn key_and_value_size_limits_are_enforced() {
        let dir = TestDir::new();
        let options = Options {
            max_key_size: 3,
            max_value_size: 4,
            ..Options::default()
        };
        let db = Bitcask::open_with_options(dir.path(), options).unwrap();
        assert!(matches!(
            db.put(b"long", b"v"),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            db.put(b"key", b"value"),
            Err(Error::InvalidArgument(_))
        ));
    }
}
