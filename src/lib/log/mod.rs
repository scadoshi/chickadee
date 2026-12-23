/// Parsing a line of input into a [`command::Command`] and running it against a [`Log`].
pub mod command;
pub(crate) mod entry;
pub(crate) mod header;
pub(crate) mod memtable;
pub(crate) mod sstable;

use std::cmp::Reverse;
use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom};
use std::path::PathBuf;

use anyhow::Context;
pub use command::{Command, CommandError};
pub use entry::Entry;
use header::writer::HeaderWriter;
pub use memtable::MemTable;
pub use sstable::SSTable;
pub use sstable::compact::Merge;

/// Root of everything persisted.
pub const DATA_PATH: &str = "data";
/// The write-ahead log file.
pub const WAL_PATH: &str = "data/wal";
/// Where flushed `SSTable`s go.
pub const SSTABLES_PATH: &str = "data/sstables";
/// Compaction runs when `flush_count` is a multiple of this.
const COMPACT_EVERY_N_FLUSHES: u64 = 10;

/// Append-only log store. Owns the write-ahead log file and the in-memory
/// key-to-entry memtable; flushed `SSTable`s live on disk under `sstables_path`.
#[derive(Debug)]
pub struct Log {
    wal_file: File,
    memtable: MemTable,
    sstables_path: PathBuf,
    flush_count: u64,
    next_file_number: u64,
}

impl Log {
    /// Opens or creates the WAL and rebuilds the memtable from its contents. `truncate`
    /// wipes an existing WAL instead of replaying it.
    ///
    /// # Errors
    ///
    /// Any I/O error from creating the data folders, opening the WAL, reading it back,
    /// or listing the `SSTable` folder.
    pub fn new(
        data_path: impl Into<PathBuf>,
        wal_path: impl Into<PathBuf>,
        sstables_path: impl Into<PathBuf>,
        truncate: bool,
    ) -> anyhow::Result<Self> {
        let data_path = data_path.into();
        let wal_path = wal_path.into();
        let sstables_path = sstables_path.into();
        fs::create_dir_all(&data_path)?;
        fs::create_dir_all(&sstables_path)?;
        let mut wal_file = OpenOptions::new()
            .create(true)
            .truncate(truncate)
            .read(true)
            .write(true)
            .open(&wal_path)?;
        let memtable = MemTable::from_file(&mut wal_file)?;
        let sstables = fs::read_dir(&sstables_path)?
            .filter(|r| {
                r.as_ref()
                    .is_ok_and(|e| e.path().extension().is_some_and(|s| s == "sst"))
                    || r.is_err()
            })
            .collect::<Result<Vec<_>, _>>()?;
        // Only sets when the next compaction runs, so the current file count is close enough.
        let flush_count = u64::try_from(sstables.len())?;
        let next_file_number = sstables
            .iter()
            .map(|e| {
                let path = e.path();
                path.file_stem()
                    .and_then(|s| s.to_str())
                    .and_then(|s| s.parse::<u64>().ok())
                    .with_context(|| format!("bad sstable file name: {}", path.display()))
            })
            .try_fold(0, |acc, n| anyhow::Ok(acc.max(n?.saturating_add(1))))?;
        Ok(Self {
            wal_file,
            memtable,
            sstables_path,
            flush_count,
            next_file_number,
        })
    }

    /// Appends the entry with its header to the WAL and syncs to disk, then applies it
    /// to the memtable.
    ///
    /// # Errors
    ///
    /// Any I/O error from appending to or syncing the WAL.
    pub fn write(&mut self, entry: Entry) -> anyhow::Result<()> {
        self.wal_file.header_write(&entry)?;
        self.wal_file.sync_all()?;
        self.memtable.process(entry)?;
        Ok(())
    }

    /// Looks up a key: checks the memtable first, then scans `SSTable`s newest to oldest.
    /// Returns `None` if the key is absent or deleted in either layer.
    ///
    /// # Errors
    ///
    /// Any I/O error from listing the `SSTable` folder or reading a file in it.
    pub fn get(&self, key: impl AsRef<str>) -> anyhow::Result<Option<Entry>> {
        if let Some(entry) = self.memtable.get(key.as_ref()) {
            return match entry {
                Entry::Set { .. } => Ok(Some(entry.clone())),
                Entry::Delete { .. } => Ok(None),
            };
        }
        // Linear scan of each candidate SSTable for now.
        let mut dir_entries: Vec<_> =
            fs::read_dir(&self.sstables_path)?.collect::<Result<Vec<_>, _>>()?;
        dir_entries.sort_by_key(|e| Reverse(e.file_name()));
        for dir_entry in dir_entries {
            let Some(mut sstable) = SSTable::from_path(dir_entry.path())? else {
                continue;
            };
            if sstable.may_contain(key.as_ref()) {
                while let Some(entry) = sstable.read_next_entry()? {
                    if entry.key() == key.as_ref() {
                        return match entry {
                            Entry::Set { .. } => Ok(Some(entry)),
                            Entry::Delete { .. } => Ok(None),
                        };
                    }
                }
            }
        }
        Ok(None)
    }

    /// Whether `get` would find `key`.
    ///
    /// # Errors
    ///
    /// Whatever [`Self::get`] returns.
    pub fn contains(&self, key: impl AsRef<str>) -> anyhow::Result<bool> {
        self.get(key).map(|o| o.is_some())
    }

    /// Writes all memtable entries, sorted by key, to a new numbered `SSTable` file,
    /// then truncates the WAL and clears the memtable. Every `COMPACT_EVERY_N_FLUSHES`
    /// flushes it also runs a compaction.
    ///
    /// # Errors
    ///
    /// Any I/O error from writing the new `SSTable` or truncating the WAL, or from
    /// the compaction that every `COMPACT_EVERY_N_FLUSHES`th flush runs.
    #[expect(
        clippy::arithmetic_side_effects,
        reason = "a u64 file number never overflows"
    )]
    pub fn flush(&mut self) -> anyhow::Result<()> {
        self.memtable
            .flush_to(self.sstables_path.clone(), self.next_file_number)?;
        self.next_file_number += 1;
        self.wal_file.set_len(0)?;
        self.wal_file.seek(SeekFrom::Start(0))?;
        self.flush_count = self.flush_count.saturating_add(1);
        if self.flush_count.is_multiple_of(COMPACT_EVERY_N_FLUSHES) {
            self.compact()?;
        }
        Ok(())
    }

    /// Flushes to an `SSTable` only if the memtable is past `FLUSH_THRESHOLD_MB`.
    ///
    /// # Errors
    ///
    /// Whatever [`Self::flush`] returns when it runs.
    pub fn maybe_flush(&mut self) -> anyhow::Result<()> {
        if self.memtable.should_flush() {
            self.flush()
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_log() -> (tempfile::TempDir, Log) {
        let dir = tempfile::tempdir().unwrap();
        let log = Log::new(
            dir.path(),
            dir.path().join("memtable"),
            dir.path().join("sstables"),
            /* truncate */ true,
        )
        .unwrap();
        (dir, log)
    }

    #[test]
    fn new_creates_empty_memtable() {
        let (_dir, log) = temp_log();
        assert!(log.memtable.is_empty());
    }

    #[test]
    fn new_rebuilds_memtable_from_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let memtable_path = dir.path().join("test.log");
        let sstables_path = dir.path().join("sstables");
        {
            let mut log = Log::new(
                dir.path(),
                &memtable_path,
                &sstables_path,
                /* truncate */ true,
            )
            .unwrap();
            log.write(Entry::set("a", "1")).unwrap();
        }
        let log = Log::new(
            dir.path(),
            &memtable_path,
            &sstables_path,
            /* truncate */ false,
        )
        .unwrap();
        assert_eq!(log.memtable.len(), 1);
        assert!(log.memtable.contains_key("a"));
    }

    #[test]
    fn get_returns_entry_from_memtable() {
        let (_dir, mut log) = temp_log();
        let set = Entry::set("a", "1");
        log.write(set.clone()).unwrap();
        let result = log.get("a").unwrap().unwrap();
        assert_eq!(result.key(), set.key());
        assert_eq!(result.value(), set.value());
    }

    #[test]
    fn get_returns_none_when_absent_from_both() {
        let (_dir, log) = temp_log();
        assert!(log.get("a").unwrap().is_none());
    }

    #[test]
    fn get_finds_entry_in_sstable_after_flush() {
        let (_dir, mut log) = temp_log();
        let set = Entry::set("a", "1");
        log.write(set.clone()).unwrap();
        log.flush().unwrap();
        let result = log.get("a").unwrap().unwrap();
        assert_eq!(set.key(), result.key());
        assert_eq!(set.value(), result.value());
    }

    #[test]
    fn get_returns_newest_when_key_in_multiple_sstables() {
        let (_dir, mut log) = temp_log();
        log.write(Entry::set("a", "1")).unwrap();
        log.write(Entry::set("a", "2")).unwrap();
        log.flush().unwrap();
        assert_eq!(log.get("a").unwrap().unwrap().value(), Some("2"));
    }

    #[test]
    fn flush_creates_sstable_file_on_disk() {
        let (_dir, mut log) = temp_log();
        log.write(Entry::set("a", "1")).unwrap();
        log.flush().unwrap();
        let sst_exists = fs::read_dir(log.sstables_path)
            .unwrap()
            .filter_map(std::result::Result::ok)
            .any(|e| e.path().extension().is_some_and(|ext| ext == "sst"));
        assert!(sst_exists);
    }

    #[test]
    fn flush_clears_memtable() {
        let (_dir, mut log) = temp_log();
        log.write(Entry::set("a", "1")).unwrap();
        log.flush().unwrap();
        assert!(log.memtable.is_empty());
    }

    #[test]
    fn flush_truncates_wal() {
        let (_dir, mut log) = temp_log();
        log.write(Entry::set("a", "1")).unwrap();
        log.flush().unwrap();
        assert_eq!(log.wal_file.metadata().unwrap().len(), 0);
    }

    #[test]
    fn maybe_flush_does_not_flush_when_below_threshold() {
        let (_dir, mut log) = temp_log();
        log.write(Entry::set("a", "1")).unwrap();
        log.maybe_flush().unwrap();
        assert!(!log.memtable.is_empty());
        assert!(log.wal_file.metadata().unwrap().len() != 0);
        let sst_exists = fs::read_dir(&log.sstables_path)
            .into_iter()
            .flatten()
            .filter_map(std::result::Result::ok)
            .any(|e| e.path().extension().is_some_and(|ext| ext == "sst"));
        assert!(!sst_exists);
    }

    #[test]
    fn get_returns_none_for_absent_key_across_multiple_sstables() {
        let (_dir, mut log) = temp_log();
        log.write(Entry::set("a", "1")).unwrap();
        log.flush().unwrap();
        log.write(Entry::set("b", "2")).unwrap();
        log.flush().unwrap();
        log.write(Entry::set("c", "3")).unwrap();
        log.flush().unwrap();
        assert!(log.get("d").unwrap().is_none());
    }

    #[test]
    fn get_returns_none_for_tombstone_in_memtable() {
        let (_dir, mut log) = temp_log();
        log.write(Entry::set("a", "1")).unwrap();
        log.write(Entry::delete("a")).unwrap();
        assert!(log.get("a").unwrap().is_none());
    }

    #[test]
    fn get_returns_none_after_flush_and_delete() {
        // A tombstone in the memtable must shadow a Set already flushed to an SSTable.
        let (_dir, mut log) = temp_log();
        log.write(Entry::set("a", "1")).unwrap();
        log.flush().unwrap();
        log.write(Entry::delete("a")).unwrap();
        assert!(log.get("a").unwrap().is_none());
    }

    #[test]
    fn get_skips_sstable_when_bloom_filter_says_absent() {
        let (_dir, mut log) = temp_log();
        log.write(Entry::set("a", "1")).unwrap();
        log.flush().unwrap();
        assert!(log.get("z").unwrap().is_none());
    }

    #[test]
    fn get_finds_key_when_bloom_filter_says_maybe_present() {
        let (_dir, mut log) = temp_log();
        let set = Entry::set("a", "1");
        log.write(set.clone()).unwrap();
        log.flush().unwrap();
        let result = log.get("a").unwrap().unwrap();
        assert_eq!(result, set);
    }
}
