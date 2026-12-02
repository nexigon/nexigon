//! Log records of containers.
//!
//! The engine returns the log output of a container without a terminal as a
//! stream of frames, each with an 8-byte header naming the output stream and the
//! payload's length. With a terminal, the output is a single raw stream. Each line
//! starts with its timestamp. [`LogDecoder`] turns either into records as the
//! output arrives. [`LogSnapshot`] collects the most recent records, interleaves
//! the streams, and keeps the output within the limit of Nexigon Hub for the
//! output of an operation's command step, like the logs of Rugix Apps.

use std::collections::VecDeque;

use jiff::Timestamp;
use nexigon_api::types::docker::DockerLogRecord;
use nexigon_api::types::docker::DockerLogStream;
use nexigon_api::types::docker::DockerLogs;

/// Number of records that the logs command returns by default.
pub(crate) const DEFAULT_TAIL: u32 = 200;
/// Maximum number of records that the logs command returns.
pub(crate) const MAX_TAIL: u32 = 5000;
/// Maximum size of the output as compact JSON.
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
/// Size of the records that a snapshot collects before it drops the oldest ones.
///
/// Collecting more than the output holds leaves room for ordering the streams.
const MAX_COLLECTED_BYTES: usize = 4 * MAX_OUTPUT_BYTES;
/// Length after which a message is cut.
const MAX_MESSAGE_BYTES: usize = 2 * 1024;
/// Length after which an unfinished line becomes a record of its own.
const MAX_LINE_BYTES: usize = 16 * 1024;
/// Size of the header of a frame in a multiplexed stream.
const FRAME_HEADER_LEN: usize = 8;

/// Decoder of log output that arrives in arbitrary chunks.
pub(crate) struct LogDecoder {
    /// Whether the output is a single raw stream.
    tty: bool,
    /// Received bytes of an incomplete frame header of a multiplexed stream.
    header: Vec<u8>,
    /// Stream byte of the current frame.
    stream: u8,
    /// Bytes of the current frame's payload that are yet to arrive.
    remaining: usize,
    /// Unfinished line of each output stream, by its stream byte.
    lines: Vec<(u8, Vec<u8>)>,
}

impl LogDecoder {
    /// Create a decoder for a container with or without a terminal.
    pub(crate) fn new(tty: bool) -> Self {
        Self {
            tty,
            header: Vec::new(),
            stream: 0,
            remaining: 0,
            lines: Vec::new(),
        }
    }

    /// Decode a chunk of output and return the records that it completes.
    pub(crate) fn push(&mut self, mut data: &[u8]) -> Vec<DockerLogRecord> {
        let mut records = Vec::new();
        if self.tty {
            self.push_payload(&mut records, 0, data);
            return records;
        }
        while !data.is_empty() {
            if self.remaining == 0 {
                let missing = FRAME_HEADER_LEN - self.header.len();
                let (header, rest) = data.split_at(missing.min(data.len()));
                self.header.extend_from_slice(header);
                data = rest;
                if self.header.len() == FRAME_HEADER_LEN {
                    self.stream = self.header[0];
                    let len: [u8; 4] = self.header[4..].try_into().expect("4 bytes");
                    self.remaining = u32::from_be_bytes(len) as usize;
                    self.header.clear();
                }
                continue;
            }
            // Lines are complete as soon as they end, even within a frame.
            let (payload, rest) = data.split_at(self.remaining.min(data.len()));
            data = rest;
            self.remaining -= payload.len();
            self.push_payload(&mut records, self.stream, payload);
        }
        records
    }

    /// Finish decoding and return the records of unfinished lines.
    ///
    /// Fails if the output ends within a frame.
    pub(crate) fn finish(mut self) -> anyhow::Result<Vec<DockerLogRecord>> {
        if !self.header.is_empty() || self.remaining > 0 {
            anyhow::bail!("the container engine returned truncated logs");
        }
        let mut records = Vec::new();
        for (stream, line) in std::mem::take(&mut self.lines) {
            if !line.is_empty() {
                records.push(self.record(stream, &line));
            }
        }
        Ok(records)
    }

    fn push_payload(&mut self, records: &mut Vec<DockerLogRecord>, stream: u8, payload: &[u8]) {
        let index = match self.lines.iter().position(|(other, _)| *other == stream) {
            Some(index) => index,
            None => {
                self.lines.push((stream, Vec::new()));
                self.lines.len() - 1
            }
        };
        for (position, part) in payload.split(|byte| *byte == b'\n').enumerate() {
            let line = &mut self.lines[index].1;
            let finished = position > 0;
            if finished {
                let line = std::mem::take(line);
                records.push(self.record(stream, &line));
            }
            let line = &mut self.lines[index].1;
            line.extend_from_slice(part);
            if line.len() > MAX_LINE_BYTES {
                let line = std::mem::take(line);
                records.push(self.record(stream, &line));
            }
        }
    }

    /// Turn a line into a record, cutting long messages.
    fn record(&self, stream: u8, line: &[u8]) -> DockerLogRecord {
        let line = String::from_utf8_lossy(line);
        let line = line.trim_end_matches('\r');
        let (timestamp, message) = match line.split_once(' ') {
            Some((time, message)) => match time.parse::<Timestamp>() {
                Ok(time) => (Some(time), message),
                Err(_) => (None, line),
            },
            None => match line.parse::<Timestamp>() {
                Ok(time) => (Some(time), ""),
                Err(_) => (None, line),
            },
        };
        let end = message.floor_char_boundary(MAX_MESSAGE_BYTES);
        let stream = (!self.tty).then(|| match stream {
            1 => DockerLogStream::Stdout,
            2 => DockerLogStream::Stderr,
            other => DockerLogStream::Other(other.to_string().into()),
        });
        DockerLogRecord::new(message[..end].to_owned())
            .with_timestamp(timestamp.map(Into::into))
            .with_stream(stream)
            .with_truncated((end < message.len()).then_some(true))
    }
}

/// Most recent records of a container's logs.
///
/// The collected records stay within a fixed size, however many lines the
/// container wrote, because the oldest records are dropped as new ones arrive.
#[derive(Debug, Default)]
pub(crate) struct LogSnapshot {
    /// Collected records with their size as compact JSON.
    records: VecDeque<(DockerLogRecord, usize)>,
    /// Total size of the collected records.
    size: usize,
    /// Number of records dropped to stay within the size.
    dropped: usize,
}

impl LogSnapshot {
    /// Collect records, dropping the oldest ones beyond the size.
    pub(crate) fn extend(&mut self, records: impl IntoIterator<Item = DockerLogRecord>) {
        for record in records {
            let size = json_size(&record);
            self.size += size;
            self.records.push_back((record, size));
            while self.size > MAX_COLLECTED_BYTES
                && let Some((_, size)) = self.records.pop_front()
            {
                self.size -= size;
                self.dropped += 1;
            }
        }
    }

    /// Order the records by time and keep the most recent ones that fit into the
    /// output limit.
    pub(crate) fn finish(self, tty: bool) -> DockerLogs {
        let mut records = self
            .records
            .into_iter()
            .map(|(record, _)| record)
            .collect::<Vec<_>>();
        sort_chronologically(&mut records, tty);
        bound_logs(records, self.dropped)
    }
}

/// Order the records of a container's output streams by time.
///
/// The output of a container with a terminal is a single stream in order. A
/// stable sort keeps the order of each stream otherwise.
fn sort_chronologically(records: &mut [DockerLogRecord], tty: bool) {
    if !tty {
        records.sort_by_key(|record| record.timestamp.map(Timestamp::from));
    }
}

/// Keep the most recent records that fit into the output limit, counting the
/// `dropped` records as omitted as well.
fn bound_logs(records: Vec<DockerLogRecord>, dropped: usize) -> DockerLogs {
    let total = records.len() + dropped;
    // Reserve the space of the largest count of omitted records.
    let mut size = json_size(&DockerLogs::new(Vec::new().into()).with_omitted(Some(u32::MAX)));
    let mut kept = Vec::new();
    for record in records.into_iter().rev() {
        // Records after the first one are preceded by a comma.
        let record_size = json_size(&record) + usize::from(!kept.is_empty());
        if size + record_size > MAX_OUTPUT_BYTES {
            break;
        }
        size += record_size;
        kept.push(record);
    }
    kept.reverse();
    let omitted = total - kept.len();
    DockerLogs::new(kept.into())
        .with_omitted((omitted > 0).then(|| u32::try_from(omitted).unwrap_or(u32::MAX)))
}

/// Size of a value as compact JSON.
fn json_size(value: &impl serde::Serialize) -> usize {
    serde_json::to_vec(value)
        .expect("log records serialize to JSON")
        .len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(stream: u8, payload: &str) -> Vec<u8> {
        let mut frame = vec![stream, 0, 0, 0];
        frame.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_be_bytes());
        frame.extend_from_slice(payload.as_bytes());
        frame
    }

    fn parse_logs(output: &[u8], tty: bool) -> anyhow::Result<Vec<DockerLogRecord>> {
        let mut decoder = LogDecoder::new(tty);
        let mut records = decoder.push(output);
        records.extend(decoder.finish()?);
        sort_chronologically(&mut records, tty);
        Ok(records)
    }

    fn messages(records: &[DockerLogRecord]) -> Vec<String> {
        records
            .iter()
            .map(|record| record.message.to_string())
            .collect()
    }

    /// Multiplexed output is split into records of both streams, ordered by
    /// time, including lines that span frames.
    #[test]
    fn multiplexed_output_is_parsed() {
        let mut output = frame(
            1,
            "2026-01-01T00:00:00.000000001Z first\n2026-01-01T00:00:02Z thi",
        );
        output.extend(frame(1, "rd\n"));
        output.extend(frame(2, "2026-01-01T00:00:01Z second\r\n"));
        let records = parse_logs(&output, false).unwrap();
        assert_eq!(messages(&records), ["first", "second", "third"]);
        assert!(matches!(records[1].stream, Some(DockerLogStream::Stderr)));
        assert!(records[0].timestamp.is_some());
        assert!(parse_logs(&output[..output.len() - 1], false).is_err());
    }

    /// Records are complete as soon as their line ends, however the output is
    /// split into chunks.
    #[test]
    fn chunked_output_is_decoded() {
        let mut output = frame(1, "one\ntw");
        output.extend(frame(2, "err\n"));
        output.extend(frame(1, "o\nthree"));
        for chunk_len in 1..output.len() {
            let mut decoder = LogDecoder::new(false);
            let mut records = Vec::new();
            for chunk in output.chunks(chunk_len) {
                records.extend(decoder.push(chunk));
            }
            assert_eq!(messages(&records), ["one", "err", "two"], "{chunk_len}");
            assert_eq!(messages(&decoder.finish().unwrap()), ["three"]);
        }
    }

    /// Output of a container with a terminal is a raw stream without streams.
    #[test]
    fn terminal_output_is_parsed() {
        let records = parse_logs(b"2026-01-01T00:00:00Z hello\nno timestamp\n", true).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(&*records[0].message, "hello");
        assert!(records[0].stream.is_none());
        assert!(records[1].timestamp.is_none());
        assert_eq!(&*records[1].message, "no timestamp");
    }

    /// Long messages are cut, and unfinished lines do not grow without bound.
    #[test]
    fn long_lines_are_cut() {
        let records = parse_logs(&"x".repeat(5000).into_bytes(), true).unwrap();
        assert_eq!(records[0].message.len(), MAX_MESSAGE_BYTES);
        assert_eq!(records[0].truncated, Some(true));

        let mut decoder = LogDecoder::new(true);
        let records = decoder.push(&vec![b'x'; MAX_LINE_BYTES + 1]);
        assert_eq!(records.len(), 1);
        assert!(decoder.finish().unwrap().is_empty());
    }

    /// The output keeps the most recent records within the limit, and the
    /// snapshot does not keep many more while it collects them.
    #[test]
    fn logs_are_bounded() {
        let count = 20_000;
        let mut snapshot = LogSnapshot::default();
        snapshot.extend((0..count).map(|index| DockerLogRecord::new(format!("{index:0>100}"))));
        assert!(snapshot.size <= MAX_COLLECTED_BYTES);
        assert!(snapshot.dropped > 0);
        let logs = snapshot.finish(true);
        assert!(json_size(&logs) <= MAX_OUTPUT_BYTES);
        let kept = logs.records.len();
        assert_eq!(logs.omitted, Some(u32::try_from(count - kept).unwrap()));
        assert_eq!(
            &*logs.records.last().unwrap().message,
            &format!("{:0>100}", count - 1)
        );
        assert_eq!(LogSnapshot::default().finish(false).omitted, None);
    }
}
