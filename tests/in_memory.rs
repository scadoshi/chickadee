//! The log and an `SSTable` held in memory, through the public API alone.

use std::io::{Cursor, Seek, SeekFrom};

use chickadee::log::{Entry, MemTable, SSTable};

/// Length of the header in front of every payload: magic (2), CRC32 (4), length (4).
const HEADER_LEN: usize = 10;

/// The bytes of a log holding `entries` in order.
fn log_of(entries: &[Entry]) -> Vec<u8> {
    let mut log = Cursor::new(Vec::new());
    for entry in entries {
        entry.append_to(&mut log).unwrap();
    }
    log.into_inner()
}

/// Every entry a log gives back, read from the start.
fn replay(bytes: Vec<u8>) -> Vec<Entry> {
    let mut log = Cursor::new(bytes);
    let mut entries = Vec::new();
    while let Some(entry) = Entry::read_next(&mut log).unwrap() {
        entries.push(entry);
    }
    entries
}

/// An open table holding `keys`, 10 filter bits to a key.
fn table_of(keys: &[&str]) -> SSTable<Cursor<Vec<u8>>> {
    let mut memtable = MemTable::new();
    for key in keys {
        memtable.process(Entry::set(*key, "value")).unwrap();
    }
    let mut file = Cursor::new(Vec::new());
    memtable.write_to(&mut file).unwrap();
    SSTable::from_file(file).unwrap().unwrap()
}

#[test]
fn a_record_is_magic_checksum_length_then_payload() {
    let bytes = log_of(&[Entry::set("and", "then")]);
    let (header, payload) = bytes.split_at(HEADER_LEN);
    assert_eq!(&header[..2], b"CD");
    assert_eq!(header[2..6], crc32fast::hash(payload).to_le_bytes());
    assert_eq!(
        header[6..],
        u32::try_from(payload.len()).unwrap().to_le_bytes()
    );
}

#[test]
fn a_whole_log_reads_back_in_order() {
    let entries = [
        Entry::set("and", "then"),
        Entry::delete("and"),
        Entry::set("car", "where"),
    ];
    assert_eq!(replay(log_of(&entries)), entries);
}

#[test]
fn a_record_torn_at_any_byte_is_never_returned() {
    let whole = [Entry::set("and", "then"), Entry::set("car", "where")];
    let torn = Entry::set("dude", "sweet");
    let kept = log_of(&whole);
    let full = log_of(&[whole[0].clone(), whole[1].clone(), torn]);
    for len in kept.len()..full.len() {
        assert_eq!(replay(full[..len].to_vec()), whole, "cut at byte {len}");
    }
}

#[test]
fn appending_goes_to_the_end_wherever_the_cursor_stands() {
    let mut log = Cursor::new(log_of(&[Entry::set("and", "then")]));
    log.seek(SeekFrom::Start(3)).unwrap();
    Entry::set("car", "where").append_to(&mut log).unwrap();
    assert_eq!(
        replay(log.into_inner()),
        [Entry::set("and", "then"), Entry::set("car", "where")]
    );
}

#[test]
fn a_filter_has_ten_bits_a_key_without_padding() {
    for keys in [&["and"][..], &["and", "car"], &["and", "babe", "car"]] {
        assert_eq!(table_of(keys).filter_bits().count(), 10 * keys.len());
    }
}

#[test]
fn the_bits_set_are_the_positions_its_keys_picked() {
    let keys = ["and", "babe", "car"];
    let table = table_of(&keys);
    let mut picked = vec![false; 30];
    for key in keys {
        for position in table.filter_positions(key) {
            picked[position] = true;
        }
    }
    assert_eq!(table.filter_bits().collect::<Vec<_>>(), picked);
}

#[test]
fn a_key_may_be_here_only_when_all_seven_positions_are_set() {
    let table = table_of(&["and", "car"]);
    let bits: Vec<bool> = table.filter_bits().collect();
    for i in 0..200 {
        let key = format!("key{i}");
        let positions: Vec<usize> = table.filter_positions(&key).collect();
        assert_eq!(positions.len(), 7, "{key}");
        assert_eq!(
            positions.iter().all(|&position| bits[position]),
            table.may_contain(&key),
            "{key} picks {positions:?}"
        );
    }
}
