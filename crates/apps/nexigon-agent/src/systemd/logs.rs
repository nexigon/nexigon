//! Journal records of units.
//!
//! [`read_logs`] reads the most recent records of a unit with `journalctl` and
//! returns them as [`SystemdUnitLogs`]. Nexigon Hub stores the output of an
//! operation's command step only up to a size limit, 64 KiB by default, so the
//! output is bounded: long messages are cut, and the oldest records that do
//! not fit are omitted. [`follow_logs`] streams the most recent records and
//! then every new one as they are logged.

use std::process::Stdio;

use anyhow::Context;
use jiff::Timestamp;
use nexigon_api::types::systemd::SystemdLogPriority;
use nexigon_api::types::systemd::SystemdLogRecord;
use nexigon_api::types::systemd::SystemdUnitLogs;
use serde::Deserialize;
use serde::de::IgnoredAny;
use tokio::io::AsyncBufReadExt;
use tokio::io::BufReader;
use tokio::process::Command;

use crate::bounded_output::MAX_OUTPUT_BYTES;
use crate::bounded_output::cut;
use crate::bounded_output::json_size;
use crate::bounded_output::keep_recent;
use crate::handlers::CommandItemSink;
use crate::reconcile::process::run;

/// Number of records returned by default.
pub(crate) const DEFAULT_LINES: u32 = 100;
/// Maximum number of records, which bounds the work of `journalctl` and the
/// memory of the agent.
pub(crate) const MAX_LINES: u32 = 1000;
/// Length after which a message is cut.
const MAX_MESSAGE_BYTES: usize = 2 * 1024;

/// Read the most recent `lines` journal records of a unit.
pub(crate) async fn read_logs(unit: &str, lines: u32) -> anyhow::Result<SystemdUnitLogs> {
    let lines = lines.to_string();
    let output = run("journalctl", &journalctl_args(unit, &lines))
        .await
        .context("failed to read the journal")?;
    let records = output
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(parse_record)
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(bound_logs(records, MAX_OUTPUT_BYTES))
}

/// Send the most recent `lines` journal records of a unit as items, and then
/// every new record as it is logged.
///
/// Follows the journal until `journalctl` exits, which it only does if it
/// fails. Dropping the returned future ends `journalctl`.
pub(crate) async fn follow_logs(
    unit: &str,
    lines: u32,
    items: &CommandItemSink<'_, '_>,
) -> anyhow::Result<()> {
    let lines = lines.to_string();
    let mut journalctl = Command::new("journalctl")
        .args(journalctl_args(unit, &lines))
        .arg("--follow")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("failed to run journalctl")?;
    let stdout = journalctl
        .stdout
        .take()
        .expect("the standard output of journalctl is piped");
    let mut records = BufReader::new(stdout).lines();
    while let Some(line) = records
        .next_line()
        .await
        .context("failed to read the journal")?
    {
        if line.trim().is_empty() {
            continue;
        }
        let record = serde_json::to_value(cut_message(parse_record(&line)?))?;
        items.send(record).await.map_err(anyhow::Error::msg)?;
    }
    let output = journalctl
        .wait_with_output()
        .await
        .context("failed to run journalctl")?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    anyhow::bail!(
        "journalctl stopped following the journal: {}",
        stderr.trim()
    )
}

/// Arguments of `journalctl` that print the most recent `lines` records of a
/// unit as JSON.
fn journalctl_args<'a>(unit: &'a str, lines: &'a str) -> [&'a str; 8] {
    [
        "--unit",
        unit,
        "--lines",
        lines,
        "--output=json",
        "--output-fields=MESSAGE,PRIORITY,SYSLOG_IDENTIFIER,_PID",
        "--no-pager",
        "--quiet",
    ]
}

/// Parse a record that `journalctl --output=json` printed.
fn parse_record(line: &str) -> anyhow::Result<SystemdLogRecord> {
    serde_json::from_str::<JournalEntry>(line)
        .map(JournalEntry::into_record)
        .context("journalctl returned an invalid record")
}

/// Journal entry as `journalctl --output=json` prints it.
///
/// Field values are strings, arrays of bytes for values that are not valid
/// UTF-8, or arrays of values for fields that appear more than once.
#[derive(Deserialize)]
struct JournalEntry {
    #[serde(rename = "__REALTIME_TIMESTAMP")]
    realtime: Option<String>,
    #[serde(rename = "MESSAGE")]
    message: Option<JournalField>,
    #[serde(rename = "PRIORITY")]
    priority: Option<JournalField>,
    #[serde(rename = "SYSLOG_IDENTIFIER")]
    identifier: Option<JournalField>,
    #[serde(rename = "_PID")]
    pid: Option<JournalField>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum JournalField {
    Text(String),
    Bytes(Vec<u8>),
    Other(IgnoredAny),
}

impl JournalField {
    fn into_text(self) -> Option<String> {
        match self {
            Self::Text(text) => Some(text),
            Self::Bytes(bytes) => Some(String::from_utf8_lossy(&bytes).into_owned()),
            Self::Other(_) => None,
        }
    }
}

impl JournalEntry {
    fn into_record(self) -> SystemdLogRecord {
        let timestamp = self
            .realtime
            .and_then(|micros| micros.parse::<i64>().ok())
            .and_then(|micros| Timestamp::from_microsecond(micros).ok());
        let priority = self
            .priority
            .and_then(JournalField::into_text)
            .and_then(|priority| priority.parse::<u8>().ok())
            .and_then(priority);
        SystemdLogRecord::new(
            self.message
                .and_then(JournalField::into_text)
                .unwrap_or_default(),
        )
        .with_timestamp(timestamp.map(Into::into))
        .with_priority(priority)
        .with_identifier(
            self.identifier
                .and_then(JournalField::into_text)
                .map(Into::into),
        )
        .with_pid(
            self.pid
                .and_then(JournalField::into_text)
                .and_then(|pid| pid.parse().ok()),
        )
    }
}

/// Cut the message of a record if it is long.
fn cut_message(mut record: SystemdLogRecord) -> SystemdLogRecord {
    if let Some(message) = cut(&record.message, MAX_MESSAGE_BYTES) {
        record.message = message.into();
        record.truncated = Some(true);
    }
    record
}

/// Priority of a syslog priority level.
fn priority(level: u8) -> Option<SystemdLogPriority> {
    Some(match level {
        0 => SystemdLogPriority::Emergency,
        1 => SystemdLogPriority::Alert,
        2 => SystemdLogPriority::Critical,
        3 => SystemdLogPriority::Error,
        4 => SystemdLogPriority::Warning,
        5 => SystemdLogPriority::Notice,
        6 => SystemdLogPriority::Info,
        7 => SystemdLogPriority::Debug,
        _ => return None,
    })
}

/// Keep the most recent records that fit into `max_bytes` as compact JSON,
/// after cutting long messages.
fn bound_logs(records: Vec<SystemdLogRecord>, max_bytes: usize) -> SystemdUnitLogs {
    // Reserve the space of the largest count of omitted records.
    let reserved = json_size(&SystemdUnitLogs::new(Vec::new().into()).with_omitted(Some(u32::MAX)));
    let records = records.into_iter().map(cut_message).collect();
    let (kept, omitted) = keep_recent(records, reserved, max_bytes);
    SystemdUnitLogs::new(kept.into()).with_omitted(
        (omitted > 0).then(|| u32::try_from(omitted).expect("at most `MAX_LINES` records")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Entries with text, binary, and repeated fields become records.
    #[test]
    fn journal_entries_become_records() {
        let entry: JournalEntry = serde_json::from_str(
            r#"{"__REALTIME_TIMESTAMP":"1764600000000000","MESSAGE":[104,105,255],"PRIORITY":"3","SYSLOG_IDENTIFIER":["a","b"],"_PID":"42"}"#,
        )
        .unwrap();
        let record = entry.into_record();
        assert_eq!(&*record.message, "hi\u{fffd}");
        assert!(matches!(record.priority, Some(SystemdLogPriority::Error)));
        assert_eq!(record.identifier, None);
        assert_eq!(record.pid, Some(42));
        assert!(record.timestamp.is_some());
    }

    /// The oldest records are omitted and long messages are cut to fit.
    #[test]
    fn logs_are_bounded() {
        let records = (0..100)
            .map(|index| SystemdLogRecord::new(format!("{index}: {}", "x".repeat(3000))))
            .collect::<Vec<_>>();
        let logs = bound_logs(records, 16 * 1024);
        assert!(json_size(&logs) <= 16 * 1024);
        assert!(logs.omitted.unwrap() > 0);
        let last = logs.records.last().unwrap();
        assert!(last.message.starts_with("99: "));
        assert_eq!(last.message.len(), MAX_MESSAGE_BYTES);
        assert_eq!(last.truncated, Some(true));
    }
}
