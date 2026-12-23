use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;
use std::fs::{self, File};
use std::io::{self, Read, Seek};
use std::path::PathBuf;

use super::SSTable;
use crate::log::Log;
use crate::log::entry::Entry;
use crate::log::memtable::MemTable;

#[derive(Debug)]
struct MergeEntry {
    entry: Entry,
    table_index: usize,
}

impl Ord for MergeEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.entry
            .key()
            .cmp(other.entry.key())
            .then(self.table_index.cmp(&other.table_index))
    }
}

impl PartialOrd for MergeEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for MergeEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for MergeEntry {}

impl MergeEntry {
    fn new(entry: Entry, table_index: usize) -> Self {
        Self { entry, table_index }
    }
}

/// A k-way merge over sorted tables, given newest first. A heap holds the next entry of
/// each table that has one left.
#[derive(Debug)]
pub struct Merge<F = File> {
    sstables: Vec<SSTable<F>>,
    heap: BinaryHeap<Reverse<MergeEntry>>,
    previous_key: Option<String>,
}

impl<F: Read + Seek> Merge<F> {
    /// Takes the tables newest first and reads the first entry of each into the heap.
    ///
    /// # Errors
    ///
    /// The first error among `sstables`, or any I/O error from reading one.
    pub fn new(
        sstables: impl IntoIterator<Item = anyhow::Result<SSTable<F>>>,
    ) -> anyhow::Result<Self> {
        let mut heap: BinaryHeap<Reverse<MergeEntry>> = BinaryHeap::new();
        let sstables = sstables
            .into_iter()
            .enumerate()
            .map(|(index, r)| {
                r.and_then(|mut sst| {
                    if let Some(entry) = sst.read_next_entry()? {
                        heap.push(Reverse(MergeEntry::new(entry, index)));
                    }
                    Ok(sst)
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            sstables,
            heap,
            previous_key: None,
        })
    }

    /// Takes the smallest key off the heap, refills the heap from the table it came from,
    /// and adds the entry to `memtable` if it is the key's newest and not a tombstone.
    /// Returns `false` once the heap is empty.
    ///
    /// # Errors
    ///
    /// Any I/O error from reading the table.
    #[expect(
        clippy::indexing_slicing,
        reason = "table indexes come from enumerating sstables, so they are in bounds"
    )]
    pub fn step(&mut self, memtable: &mut MemTable) -> anyhow::Result<bool> {
        let Some(Reverse(MergeEntry {
            entry,
            table_index: index,
        })) = self.heap.pop()
        else {
            return Ok(false);
        };
        if let Some(entry) = self.sstables[index].read_next_entry()? {
            self.heap.push(Reverse(MergeEntry::new(entry, index)));
        }
        // Equal keys pop together, newest file first, so a repeat of this key is stale.
        if self.previous_key.as_ref().is_some_and(|p| p == entry.key()) {
            return Ok(true);
        }
        self.previous_key = Some(entry.key().to_owned());
        if matches!(entry, Entry::Set { .. }) {
            memtable.process(entry)?;
        }
        Ok(true)
    }

    /// The entries waiting in the heap, each with the index of its table, in no set order.
    pub fn heads(&self) -> impl Iterator<Item = (usize, &Entry)> {
        self.heap
            .iter()
            .map(|Reverse(head)| (head.table_index, &head.entry))
    }
}

impl Log {
    /// Compacts all `SSTable`s into a fresh set using a k-way merge.
    ///
    /// Processes entries in sorted key order across all files at once; when several
    /// `SSTable`s hold the same key, the newest file wins and tombstones are dropped.
    /// Intermediate output is flushed to new `SSTable` files whenever the memtable
    /// threshold is exceeded, with a final flush for whatever remains. All original
    /// `SSTable`s are deleted once the compacted output is written.
    ///
    /// # Errors
    ///
    /// Any I/O error from reading, writing or deleting `SSTable` files.
    #[expect(
        clippy::arithmetic_side_effects,
        reason = "a u64 file number never overflows"
    )]
    pub fn compact(&mut self) -> anyhow::Result<()> {
        // File numbers only go up, so descending order is newest first.
        let mut entries: Vec<_> = fs::read_dir(&self.sstables_path)?.collect::<Result<_, _>>()?;
        entries.sort_unstable_by_key(|e| Reverse(e.file_name()));
        let to_delete: Vec<_> = entries.iter().map(fs::DirEntry::path).collect();
        let sstables = entries
            .into_iter()
            .filter_map(|e| SSTable::from_path(e.path()).transpose());
        let mut merge = Merge::new(sstables)?;
        let mut memtable = MemTable::new();
        while merge.step(&mut memtable)? {
            if memtable.should_flush() {
                memtable.flush_to(self.sstables_path.clone(), self.next_file_number)?;
                self.next_file_number += 1;
            }
        }
        if !memtable.is_empty() {
            memtable.flush_to(self.sstables_path.clone(), self.next_file_number)?;
            self.next_file_number += 1;
        }
        remove_originals(&to_delete)?;
        Ok(())
    }
}

/// Deletes the compacted originals, given newest first. Stops at the first failure.
fn remove_originals(newest_first: &[PathBuf]) -> io::Result<()> {
    for path in newest_first.iter().rev() {
        fs::remove_file(path)?;
    }
    Ok(())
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
    fn compact_with_no_sstables_is_noop() {
        let (_dir, mut log) = temp_log();
        log.compact().unwrap();
        assert_eq!(
            fs::read_dir(&log.sstables_path)
                .unwrap()
                .flatten()
                .filter(|e| e.path().extension().is_some_and(|ext| ext == "sst"))
                .count(),
            0
        );
    }

    #[test]
    fn compact_newest_wins_for_duplicate_key() {
        let (_dir, mut log) = temp_log();
        log.write(Entry::set("a", "1")).unwrap();
        log.flush().unwrap();
        let set2 = Entry::set("a", "2");
        log.write(set2.clone()).unwrap();
        log.flush().unwrap();
        log.compact().unwrap();
        assert_eq!(log.get("a").unwrap().unwrap().value(), set2.value());
    }

    #[test]
    fn compact_preserves_all_unique_keys() {
        let (_dir, mut log) = temp_log();
        log.write(Entry::set("a", "1")).unwrap();
        log.flush().unwrap();
        log.write(Entry::set("b", "2")).unwrap();
        log.flush().unwrap();
        log.compact().unwrap();
        log.get("a").unwrap().unwrap();
        log.get("b").unwrap().unwrap();
    }

    #[test]
    fn compact_deletes_original_sstables() {
        let (_dir, mut log) = temp_log();
        log.write(Entry::set("a", "1")).unwrap();
        log.flush().unwrap();
        log.write(Entry::set("b", "2")).unwrap();
        log.flush().unwrap();
        let existing_paths: Vec<_> = fs::read_dir(&log.sstables_path)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        log.compact().unwrap();
        assert!(
            fs::read_dir(&log.sstables_path)
                .unwrap()
                .flatten()
                .all(|e| !existing_paths.contains(&e.path()))
        );
    }

    #[test]
    fn compact_result_readable_via_get() {
        let (_dir, mut log) = temp_log();
        let set1 = Entry::set("a", "1");
        let set2 = Entry::set("b", "2");
        let set3 = Entry::set("c", "3");
        log.write(set1.clone()).unwrap();
        log.flush().unwrap();
        log.write(set2.clone()).unwrap();
        log.flush().unwrap();
        log.write(set3.clone()).unwrap();
        log.flush().unwrap();
        log.compact().unwrap();
        assert_eq!(log.get(set1.key()).unwrap().unwrap(), set1);
        assert_eq!(log.get(set2.key()).unwrap().unwrap(), set2);
        assert_eq!(log.get(set3.key()).unwrap().unwrap(), set3);
    }

    #[test]
    fn compact_reduces_sstable_count() {
        let (_dir, mut log) = temp_log();
        log.write(Entry::set("a", "1")).unwrap();
        log.flush().unwrap();
        log.write(Entry::set("a", "2")).unwrap();
        log.flush().unwrap();
        let count = fs::read_dir(&log.sstables_path).unwrap().count();
        log.compact().unwrap();
        assert!(count > fs::read_dir(&log.sstables_path).unwrap().count());
    }

    #[test]
    fn compact_single_sstable_produces_one_output_and_deletes_original() {
        let (_dir, mut log) = temp_log();
        log.write(Entry::set("a", "1")).unwrap();
        log.flush().unwrap();
        let original: Vec<_> = fs::read_dir(&log.sstables_path)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        assert_eq!(original.len(), 1);
        log.compact().unwrap();
        assert!(!original[0].exists());
        assert_eq!(
            fs::read_dir(&log.sstables_path).unwrap().flatten().count(),
            1
        );
    }

    #[test]
    fn compact_three_sstables_with_overlapping_keys() {
        let (_dir, mut log) = temp_log();
        log.write(Entry::set("a", "1")).unwrap();
        log.write(Entry::set("b", "only")).unwrap();
        log.flush().unwrap();
        log.write(Entry::set("a", "2")).unwrap();
        log.write(Entry::set("c", "only")).unwrap();
        log.flush().unwrap();
        log.write(Entry::set("a", "3")).unwrap();
        log.flush().unwrap();
        log.compact().unwrap();
        assert_eq!(log.get("a").unwrap().unwrap().value(), Some("3"));
        assert!(log.get("b").unwrap().is_some());
        assert!(log.get("c").unwrap().is_some());
    }

    #[test]
    fn compact_drops_tombstone_from_output() {
        // A winning Delete must not land in the output, or get() would find the older Set.
        let (_dir, mut log) = temp_log();
        log.write(Entry::set("a", "1")).unwrap();
        log.flush().unwrap();
        log.write(Entry::delete("a")).unwrap();
        log.flush().unwrap();
        log.compact().unwrap();
        assert!(log.get("a").unwrap().is_none());
    }

    #[test]
    fn partial_removal_does_not_resurrect_deleted_key() {
        let (dir, mut log) = temp_log();
        log.write(Entry::set("a", "1")).unwrap();
        log.flush().unwrap();
        log.write(Entry::delete("a")).unwrap();
        log.flush().unwrap();
        let mut paths: Vec<_> = fs::read_dir(&log.sstables_path)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        paths.sort_by(|a, b| b.cmp(a));
        assert_eq!(paths.len(), 2);
        // A missing file between the two stops the removal halfway, as a crash would.
        paths.insert(1, dir.path().join("missing.sst"));
        remove_originals(&paths).unwrap_err();
        assert_eq!(log.get("a").unwrap(), None, "deleted key came back");
    }

    #[test]
    fn flush_after_compact_keeps_compacted_output() {
        let (_dir, mut log) = temp_log();
        log.write(Entry::set("a", "1")).unwrap();
        log.flush().unwrap();
        log.compact().unwrap();
        log.write(Entry::set("b", "2")).unwrap();
        log.flush().unwrap();
        assert!(log.get("a").unwrap().is_some());
        assert!(log.get("b").unwrap().is_some());
    }

    #[test]
    fn compact_past_flush_threshold_keeps_every_key() {
        let (_dir, mut log) = temp_log();
        // 9 MB in total, so the merge flushes more than once.
        let value = "x".repeat(1 << 20);
        for i in 0..9 {
            log.write(Entry::set(format!("k{i}"), value.clone()))
                .unwrap();
            log.flush().unwrap();
        }
        log.compact().unwrap();
        assert!(fs::read_dir(&log.sstables_path).unwrap().count() > 1);
        for i in 0..9 {
            assert!(log.get(format!("k{i}")).unwrap().is_some(), "k{i} was lost");
        }
    }
}
