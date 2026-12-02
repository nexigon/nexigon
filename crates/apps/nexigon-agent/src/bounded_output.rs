//! Bounded outputs of commands that return many records, such as log records.
//!
//! Nexigon Hub stores the output of an operation's command step only up to a
//! size limit, 64 KiB by default. [`keep_recent`] keeps the most recent records
//! that fit into such a limit, and [`cut`] shortens long texts of a record.

use serde::Serialize;

/// Default limit of Nexigon Hub for the output of an operation's command step,
/// as compact JSON.
pub(crate) const MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// Keep the most recent records that fit into `max_bytes` as compact JSON.
///
/// `reserved` is the size of the rest of the output with no records. Returns
/// the kept records in their original order and the number of omitted ones.
pub(crate) fn keep_recent<T: Serialize>(
    records: Vec<T>,
    reserved: usize,
    max_bytes: usize,
) -> (Vec<T>, usize) {
    let total = records.len();
    let mut size = reserved;
    let mut kept = Vec::new();
    for record in records.into_iter().rev() {
        // Records after the first one are preceded by a comma.
        let record_size = json_size(&record) + usize::from(!kept.is_empty());
        if size + record_size > max_bytes {
            break;
        }
        size += record_size;
        kept.push(record);
    }
    kept.reverse();
    let omitted = total - kept.len();
    (kept, omitted)
}

/// The beginning of a text of at most `max_bytes`, cut at a character boundary,
/// if the text is longer.
pub(crate) fn cut(text: &str, max_bytes: usize) -> Option<&str> {
    (text.len() > max_bytes).then(|| &text[..text.floor_char_boundary(max_bytes)])
}

/// Size of a value as compact JSON.
pub(crate) fn json_size(value: &impl Serialize) -> usize {
    serde_json::to_vec(value)
        .expect("command outputs serialize to JSON")
        .len()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The most recent records that fit are kept in their original order.
    #[test]
    fn most_recent_records_are_kept() {
        let records = vec!["aaaa", "bbbb", "cccc"];
        // Two records take 6 + 1 + 6 bytes, a third would exceed the limit.
        let (kept, omitted) = keep_recent(records, 2, 16);
        assert_eq!(kept, ["bbbb", "cccc"]);
        assert_eq!(omitted, 1);
    }

    /// Texts are cut at a character boundary.
    #[test]
    fn texts_are_cut_at_character_boundaries() {
        assert_eq!(cut("short", 10), None);
        assert_eq!(cut("ää", 3), Some("ä"));
    }
}
