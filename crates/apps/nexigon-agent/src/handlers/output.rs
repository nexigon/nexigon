//! Account for stdout and stderr together and retain a bounded tail of diagnostics.

use std::collections::VecDeque;
use std::sync::Mutex;

use anyhow::Context;
use nexigon_agent_protocol::MAX_COMMAND_OUTPUT_BYTES;
use nexigon_agent_protocol::MAX_COMMAND_OUTPUT_LINES;
use tokio::io::AsyncBufRead;
use tokio::io::AsyncBufReadExt;

/// A single invocation shares these limits across both output pipes.
pub(crate) struct CommandOutputBudget {
    state: Mutex<CommandOutputBudgetState>,
    max_bytes: usize,
    max_lines: usize,
}

#[derive(Default)]
struct CommandOutputBudgetState {
    bytes: usize,
    lines: usize,
}

impl CommandOutputBudget {
    pub(crate) fn new() -> Self {
        Self::with_limits(MAX_COMMAND_OUTPUT_BYTES, MAX_COMMAND_OUTPUT_LINES)
    }

    fn with_limits(max_bytes: usize, max_lines: usize) -> Self {
        Self {
            state: Mutex::new(CommandOutputBudgetState::default()),
            max_bytes,
            max_lines,
        }
    }

    fn consume_bytes(&self, bytes: usize) -> anyhow::Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("output budget mutex poisoned"))?;
        let total = state
            .bytes
            .checked_add(bytes)
            .context("command output byte count overflow")?;
        if total > self.max_bytes {
            anyhow::bail!(
                "command output exceeded the {max} byte limit",
                max = self.max_bytes
            );
        }
        state.bytes = total;
        Ok(())
    }

    fn consume_line(&self) -> anyhow::Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("output budget mutex poisoned"))?;
        if state.lines >= self.max_lines {
            anyhow::bail!(
                "command output exceeded the {max} line limit",
                max = self.max_lines
            );
        }
        state.lines += 1;
        Ok(())
    }
}

/// Read one line without allowing `AsyncBufReadExt::read_line` to grow a peer-
/// controlled allocation. An EOF-terminated final line is returned normally.
pub(crate) async fn read_bounded_line(
    reader: &mut (impl AsyncBufRead + Unpin),
    budget: &CommandOutputBudget,
    max_line_len: usize,
) -> anyhow::Result<Option<Vec<u8>>> {
    let mut line = Vec::with_capacity(max_line_len.min(8192));
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if line.is_empty() {
                return Ok(None);
            }
            budget.consume_line()?;
            return Ok(Some(line));
        }

        let take = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |index| index + 1);
        let new_len = line
            .len()
            .checked_add(take)
            .context("command output line length overflow")?;
        if new_len > max_line_len {
            anyhow::bail!("command output line exceeded the {max_line_len} byte limit");
        }
        budget.consume_bytes(take)?;
        line.extend_from_slice(&available[..take]);
        let complete = available[take - 1] == b'\n';
        reader.consume(take);
        if complete {
            budget.consume_line()?;
            return Ok(Some(line));
        }
    }
}

/// Fixed-capacity ring buffer that retains the last N bytes.
pub(crate) struct StderrRingBuffer {
    buf: VecDeque<u8>,
    capacity: usize,
}

impl StderrRingBuffer {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            buf: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    pub(crate) fn push(&mut self, data: &[u8]) {
        for &byte in data {
            if self.buf.len() == self.capacity {
                self.buf.pop_front();
            }
            self.buf.push_back(byte);
        }
    }

    pub(crate) fn lines(&self) -> Vec<String> {
        let bytes: Vec<u8> = self.buf.iter().copied().collect();
        let text = String::from_utf8_lossy(&bytes);
        text.lines().map(|l| l.to_owned()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::BufReader;
    #[tokio::test]
    async fn bounded_line_accepts_exact_unterminated_line_and_rejects_limit_plus_one() {
        let budget = CommandOutputBudget::with_limits(64, 4);
        let exact = b"12345678";
        let mut reader = BufReader::new(&exact[..]);
        assert_eq!(
            read_bounded_line(&mut reader, &budget, exact.len())
                .await
                .unwrap(),
            Some(exact.to_vec())
        );
        assert_eq!(
            read_bounded_line(&mut reader, &budget, exact.len())
                .await
                .unwrap(),
            None
        );

        let oversized = b"123456789";
        let mut reader = BufReader::new(&oversized[..]);
        let error = read_bounded_line(&mut reader, &budget, exact.len())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("line exceeded"));
    }

    #[tokio::test]
    async fn stdout_and_stderr_share_total_byte_and_line_budgets() {
        let budget = CommandOutputBudget::with_limits(6, 2);
        let first = b"a\n";
        let second = b"b\n";
        let third = b"c\n";

        for input in [first.as_slice(), second.as_slice()] {
            let mut reader = BufReader::new(input);
            read_bounded_line(&mut reader, &budget, 8).await.unwrap();
        }
        let mut reader = BufReader::new(third.as_slice());
        let error = read_bounded_line(&mut reader, &budget, 8)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("line limit"));

        let budget = CommandOutputBudget::with_limits(3, 4);
        let mut reader = BufReader::new(b"abcd".as_slice());
        let error = read_bounded_line(&mut reader, &budget, 8)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("byte limit"));
    }
}
