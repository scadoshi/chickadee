use std::io::{Read, Seek, Write};

use wincode::{SchemaRead, SchemaWrite};

use super::header::reader::HeaderReader;
use super::header::writer::HeaderWriter;

/// What gets written to the WAL and `SSTable`s.
#[derive(Debug, SchemaRead, SchemaWrite, Clone, PartialEq)]
#[expect(
    missing_docs,
    reason = "each field is the key or value its variant names"
)]
pub enum Entry {
    /// A key holds this value.
    Set { key: String, value: String },
    /// Tombstone.
    Delete { key: String },
}

impl Entry {
    /// The key of either variant.
    pub fn key(&self) -> &str {
        match self {
            Self::Set { key, .. } | Self::Delete { key } => key.as_str(),
        }
    }

    /// The value for `Set`; `None` for `Delete`.
    pub fn value(&self) -> Option<&str> {
        match self {
            Self::Set { value, .. } => Some(value.as_str()),
            Self::Delete { .. } => None,
        }
    }

    /// Builds a `Set`.
    pub fn set(key: impl Into<String>, value: impl Into<String>) -> Self {
        Self::Set {
            key: key.into(),
            value: value.into(),
        }
    }

    /// Builds a `Delete` tombstone.
    pub fn delete(key: impl Into<String>) -> Self {
        Self::Delete { key: key.into() }
    }

    /// Appends the entry to `log` behind the header every record on disk carries: magic
    /// `CD`, CRC32 of the payload, then the payload's length.
    ///
    /// Writes at the end wherever the cursor stands, and does not sync.
    ///
    /// # Errors
    ///
    /// An entry that does not serialize, or any I/O error from writing to `log`.
    pub fn append_to(&self, log: &mut (impl Write + Seek)) -> anyhow::Result<()> {
        log.header_write(self)
    }

    /// Reads the next whole entry in `log` from the cursor and leaves the cursor after it.
    ///
    /// Bytes that fail the header's checks are skipped, so a record cut short by a crash is
    /// never returned. `None` once no whole entry is left.
    ///
    /// # Errors
    ///
    /// Any I/O error from reading `log`.
    pub fn read_next(log: &mut (impl Read + Seek)) -> anyhow::Result<Option<Self>> {
        log.header_read_next()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_set_key_returns_key() {
        let key = "a".to_string();
        let set = Entry::set(key.clone(), "1");
        assert_eq!(set.key(), key.as_str());
    }

    #[test]
    fn entry_delete_key_returns_key() {
        let key = "a".to_string();
        let delete = Entry::delete(key.clone());
        assert_eq!(delete.key(), key);
    }

    #[test]
    fn entry_set_value_returns_value() {
        let value = "1".to_string();
        let set = Entry::set("a", value.clone());
        assert_eq!(set.value(), Some(value.as_str()));
    }

    #[test]
    fn entry_delete_value_returns_none() {
        let delete = Entry::delete("a");
        assert_eq!(delete.value(), None);
    }
}
