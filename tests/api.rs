use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use bitcask::{Bitcask, Options};

static NEXT: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("bitcask-api-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn public_api_exercises_put_get_delete_and_merge() {
    let dir = TempDir::new();
    let options = Options {
        max_data_file_size: 128,
        sync_on_write: true,
        ..Options::default()
    };
    let db = Bitcask::open_with_options(&dir.0, options).unwrap();

    db.put(b"language", b"Rust").unwrap();
    db.put(b"language", b"Rust 2024 edition").unwrap();
    assert_eq!(
        db.get(b"language").unwrap(),
        Some(b"Rust 2024 edition".to_vec())
    );
    assert!(db.delete(b"language").unwrap());
    assert_eq!(db.get(b"language").unwrap(), None);
    db.merge().unwrap();
    db.sync().unwrap();
}
