# rust-bitcask

A small embedded key/value engine in Rust, inspired by the original Bitcask design.

**Status:** educational / experimental implementation. It demonstrates Bitcask's central storage model and includes crash-recovery, compaction, and concurrency tests. It is not yet a production replacement for Riak Bitcask.

## Design

- **Append-only data segments:** writes append checksummed records to one active segment. Once rotated, a segment is immutable.
- **In-memory keydir:** a hash map points each key to its latest record (`file_id`, offset, length, sequence number).
- **Tombstones:** delete appends a tombstone rather than rewriting a segment in place. The next merge can remove both the tombstone and all older versions once the merge manifest commits.
- **Rotation:** the active segment rolls when the configured target size would be exceeded. A single oversized record may occupy its own segment.
- **Merge / compaction:** only immutable segments are compacted. The merge copies live values to new segments and writes checksummed `.hint` files.
- **Crash-safe merge commit:** compacted files are synced before a checksummed merge manifest is atomically published. Only after that commit point are old files removed. On recovery, the manifest identifies the authoritative set of files.
- **Recovery:** startup reconstructs the keydir from hint files where valid and falls back to scanning data files. A truncated tail is truncated only in the segment marked active by the durable active-file marker. A complete record with a bad checksum is reported as corruption rather than silently discarded.
- **Concurrency:** multiple threads can share one handle. Writes are serialized; point reads can run concurrently. Unix advisory locks enforce one writer process per directory. Read-only opens take a shared advisory lock when the lock file exists.

## Important compatibility note

This is **behaviorally Bitcask-like**, not binary-compatible with the Erlang Basho Bitcask file format. This implementation uses a custom record layout with a 64-bit logical sequence number in addition to a timestamp. The sequence number makes last-write-wins ordering deterministic across compacted segments, including when timestamps collide. It therefore cannot directly open or create data files for the original Erlang implementation.

## API

```rust
use bitcask::{Bitcask, Options};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db = Bitcask::open_with_options(
        "./my-data",
        Options {
            sync_on_write: true,
            ..Options::default()
        },
    )?;

    db.put(b"hello", b"world")?;
    assert_eq!(db.get(b"hello")?, Some(b"world".to_vec()));
    db.delete(b"hello")?;
    db.merge()?;
    db.sync()?;
    Ok(())
}
```

### Options

| Option | Default | Meaning |
|---|---:|---|
| `max_data_file_size` | 64 MiB | Segment rotation target |
| `sync_on_write` | `false` | Call `sync_data` after every successful put/delete |
| `read_only` | `false` | Do not create or mutate database files |
| `max_key_size` | 1 MiB | Maximum key size in bytes |
| `max_value_size` | 256 MiB | Maximum value size in bytes |

`sync_on_write = false` favors throughput. Call `sync()` at durability boundaries. As with other local storage engines, filesystem and device write-cache behavior still affects power-loss guarantees.

## Run the tests

Requires Rust 1.82 or newer.

```bash
cargo fmt --all -- --check
cargo test --all-targets
cargo clippy --all-targets --all-features -- -D warnings
```

The tests cover record checksums, persistence, overwrite/delete semantics, segment rotation, hint recovery and fallback, torn-tail recovery, corruption detection, writer locking, read-only behavior, concurrent threads, size limits, and a deterministic randomized sequence checked against a `HashMap` oracle.

## Run the example

```bash
cargo run --example basic
```

The example creates `./example-data` in the current directory. Remove that directory to start fresh.

## Known limitations / production hardening backlog

- Unix (Linux/macOS/BSD) process locking is implemented with `flock`; non-Unix platforms currently return `Unsupported` when acquiring the process lock.
- The keydir is entirely in RAM, as in Bitcask. The complete keyspace must fit in memory.
- `scan()` and `fold()` currently materialize live key/value pairs and are intended for small datasets or diagnostics.
- Read-only opens are not snapshot-isolated from another process that is concurrently writing when a legacy database has no `.bitcask.lock` file.
- No replication, transactions across multiple keys, compression, encryption-at-rest, backup orchestration, background merge scheduler, metrics, or benchmarks are included.
- The current implementation is a learning-quality engine. Before production use, add fuzzing/property tests, crash-injection tests at every merge commit boundary, benchmark suites, filesystem-specific durability validation, and independent code review.

## Repository layout

```text
src/
  lib.rs       Public API and unit tests
  db.rs        Keydir, segment lifecycle, recovery, merge
  record.rs    Checksummed data record codec
  metadata.rs  Active marker, hint files, merge manifest
  crc32.rs     CRC-32/ISO-HDLC
  lock.rs      Unix process-level advisory lock
  error.rs     Public error type
examples/
  basic.rs
 tests/
  api.rs
```

## License

Apache-2.0. See `LICENSE`.

## Validation status of this snapshot

The test suite and CI workflow are included, but this generated snapshot was not compiled in the authoring environment because `rustc`, `cargo`, `rustfmt`, and Clippy were unavailable and the Rust distribution host could not be reached. Do not treat this as a verified release until the CI workflow passes on a Rust-enabled machine. See [`VERIFICATION.md`](VERIFICATION.md) for the exact status and release gates.
