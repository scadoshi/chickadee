pub(super) mod bloom_filter;
pub(super) mod compact;

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use anyhow::Context;

use self::bloom_filter::{BloomFilter, BloomFilterReader};
use super::entry::Entry;
use super::header::reader::HeaderReader;

/// An immutable, on-disk sorted table of key-value entries produced by flushing the
/// memtable.
///
/// Each file holds wincode-encoded [`Entry`] records prefixed with the standard on-disk
/// header, followed by a bloom filter footer used to skip files that cannot contain a
/// queried key. The bytes come from a file on disk, or from anything else that reads and
/// seeks.
#[derive(Debug)]
pub struct SSTable<F = File> {
    bloom_filter: BloomFilter,
    bloom_filter_pos: u64,
    file: F,
}

impl SSTable {
    /// Opens the `SSTable` at `path`, reads its bloom filter footer, and positions the
    /// cursor at the first entry. Returns `None` if the file is too small for a footer
    /// or holds no valid entry.
    pub(super) fn from_path(path: impl AsRef<Path>) -> anyhow::Result<Option<Self>> {
        Self::from_file(File::open(path.as_ref())?)
    }
}

impl<F: Read + Seek> SSTable<F> {
    /// Reads the bloom filter footer of an already open `file` and positions the cursor at
    /// the first entry. Returns `None` if the file is too small for a footer or holds no
    /// valid entry.
    ///
    /// # Errors
    ///
    /// Any I/O error from reading the file.
    pub fn from_file(mut file: F) -> anyhow::Result<Option<Self>> {
        let Some(bloom_filter) = file.read_bloom_filter()? else {
            return Ok(None);
        };
        let footer_len = u64::try_from(bloom_filter.len())?
            .checked_add(4)
            .context("bloom filter footer too large")?;
        let bloom_filter_pos = file
            .seek(SeekFrom::End(0))?
            .checked_sub(footer_len)
            .context("sstable shorter than its bloom filter footer")?;
        file.rewind()?;
        if !HeaderReader::<Entry>::header_has_at_least_one(&mut file)? {
            return Ok(None);
        }
        Ok(Some(Self {
            bloom_filter,
            bloom_filter_pos,
            file,
        }))
    }

    /// Whether this file's bloom filter lets `key` through. `false` means the key is
    /// definitely absent, `true` that it may be here.
    pub fn may_contain(&self, key: &str) -> bool {
        self.bloom_filter.may_contain(key.as_bytes())
    }

    /// The bits of this file's bloom filter in position order, `true` where a key set one.
    pub fn filter_bits(&self) -> impl Iterator<Item = bool> {
        self.bloom_filter.bits()
    }

    /// The 7 positions `key` picks in this file's bloom filter, as indexes into
    /// [`filter_bits`](Self::filter_bits).
    ///
    /// [`may_contain`](Self::may_contain) is `true` when all of them are set. In a small
    /// filter a key can pick the same position more than once.
    pub fn filter_positions(&self, key: &str) -> impl Iterator<Item = usize> {
        self.bloom_filter.positions(key.as_bytes())
    }

    /// `None` once the cursor reaches the bloom filter footer.
    ///
    /// # Errors
    ///
    /// Any I/O error from reading the file.
    pub fn read_next_entry(&mut self) -> anyhow::Result<Option<Entry>> {
        if self.file.stream_position()? > self.bloom_filter_pos {
            return Ok(None);
        }
        self.file.header_read_next()
    }
}
