use std::collections::VecDeque;

use crate::{
    terminal_backend::TerminalBackendResult,
    terminal_runtime_contract::{TerminalRuntimeOutputEvent, TerminalRuntimeOutputReadResult},
};

pub const OUTPUT_CAPACITY_BYTES: usize = 1024 * 1024;
pub const MIN_OUTPUT_READ_BYTES: usize = 4;

struct OutputChunk {
    start_cursor: u64,
    data: String,
}

pub struct OutputBuffer {
    capacity: usize,
    size: usize,
    next_cursor: u64,
    chunks: VecDeque<OutputChunk>,
    screen: crate::terminal_screen::TerminalScreen,
}

impl OutputBuffer {
    #[cfg(test)]
    pub fn new(capacity: usize) -> Self {
        Self::with_size(capacity, 24, 80)
    }

    pub fn with_size(capacity: usize, rows: u32, cols: u32) -> Self {
        Self {
            capacity,
            size: 0,
            next_cursor: 0,
            chunks: VecDeque::new(),
            screen: crate::terminal_screen::TerminalScreen::new(rows, cols),
        }
    }

    pub fn resize_screen(&mut self, rows: u32, cols: u32) {
        self.screen.resize(rows, cols);
    }

    pub fn screen_snapshot(
        &self,
        runtime_id: &str,
        max_bytes: usize,
    ) -> crate::terminal_runtime_contract::TerminalScreenSnapshot {
        self.screen
            .snapshot(runtime_id, self.next_cursor, max_bytes)
    }

    pub fn next_cursor(&self) -> u64 {
        self.next_cursor
    }

    /// Number of vt100 panics the auxiliary screen contained. Output keeps
    /// flowing either way; this says how often the screen had to restart.
    pub fn screen_recoveries(&self) -> u64 {
        self.screen.recoveries()
    }

    /// Recoveries whose screen contents could not be restored, leaving the
    /// auxiliary screen empty from that point on.
    pub fn degraded_screen_recoveries(&self) -> u64 {
        self.screen.degraded_recoveries()
    }

    pub fn push(&mut self, runtime_id: &str, data: String) -> TerminalRuntimeOutputEvent {
        self.screen.process(data.as_bytes());
        let event = TerminalRuntimeOutputEvent::new(runtime_id, self.next_cursor, data);
        self.next_cursor = event.end_cursor;
        let mut chunk = OutputChunk {
            start_cursor: event.start_cursor,
            data: event.data.clone(),
        };
        if chunk.data.len() > self.capacity {
            let mut offset = chunk.data.len() - self.capacity;
            while !chunk.data.is_char_boundary(offset) {
                offset += 1;
            }
            chunk.start_cursor += offset as u64;
            chunk.data.drain(..offset);
        }
        self.size += chunk.data.len();
        self.chunks.push_back(chunk);
        while self.size > self.capacity {
            if let Some(removed) = self.chunks.pop_front() {
                self.size -= removed.data.len();
            }
        }
        event
    }

    pub fn read(
        &self,
        runtime_id: &str,
        requested_cursor: u64,
        max_bytes: usize,
    ) -> TerminalBackendResult<TerminalRuntimeOutputReadResult> {
        let earliest_cursor = self
            .chunks
            .front()
            .map(|chunk| chunk.start_cursor)
            .unwrap_or(self.next_cursor);
        let cursor = requested_cursor.max(earliest_cursor).min(self.next_cursor);
        let max_bytes = max_bytes.max(MIN_OUTPUT_READ_BYTES);
        let mut data = String::new();
        let mut next_cursor = cursor;
        for chunk in &self.chunks {
            let chunk_end = chunk.start_cursor + chunk.data.len() as u64;
            if chunk_end <= next_cursor || chunk.start_cursor > next_cursor {
                continue;
            }
            let mut offset = (next_cursor - chunk.start_cursor) as usize;
            while offset < chunk.data.len() && !chunk.data.is_char_boundary(offset) {
                offset += 1;
            }
            next_cursor = chunk.start_cursor + offset as u64;
            if offset == chunk.data.len() {
                continue;
            }
            let remaining = max_bytes.saturating_sub(data.len());
            if remaining == 0 {
                break;
            }
            let mut end = (offset + remaining).min(chunk.data.len());
            while end > offset && !chunk.data.is_char_boundary(end) {
                end -= 1;
            }
            if end == offset {
                break;
            }
            data.push_str(&chunk.data[offset..end]);
            next_cursor = chunk.start_cursor + end as u64;
            if data.len() == max_bytes {
                break;
            }
        }
        Ok(TerminalRuntimeOutputReadResult {
            runtime_id: runtime_id.into(),
            requested_cursor,
            earliest_cursor,
            next_cursor,
            truncated: requested_cursor < earliest_cursor,
            data,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::OutputBuffer;

    #[test]
    fn reads_utf8_incrementally_and_reports_truncation() {
        let mut output = OutputBuffer::new(6);
        let first = output.push("runtime-1", "abc".into());
        let second = output.push("runtime-1", "中def".into());
        assert_eq!((first.start_cursor, first.end_cursor), (0, 3));
        assert_eq!((second.start_cursor, second.end_cursor), (3, 9));
        let truncated = output.read("runtime-1", 0, 32).unwrap();
        assert!(truncated.truncated);
        assert_eq!(truncated.earliest_cursor, 3);
        assert_eq!(truncated.data, "中def");
        assert_eq!(output.read("runtime-1", 6, 3).unwrap().data, "def");
        let small = output.read("runtime-1", 3, 1).unwrap();
        // Reads are rounded up to MIN_OUTPUT_READ_BYTES (4 UTF-8 bytes), so
        // the three-byte character is returned together with the next byte.
        assert_eq!(small.data, "中d");
        assert!(small.next_cursor > 3);
    }

    #[test]
    fn screen_survives_ring_eviction_without_changing_raw_output() {
        let mut output = OutputBuffer::with_size(8, 4, 40);
        output.push("r", "retained screen\r\n".into());
        output.push("r", "\x1b[32mnew\x1b[0m".into());
        let raw = output.read("r", 0, 64).unwrap();
        assert!(raw.truncated);
        let screen = output.screen_snapshot("r", 1000);
        assert_eq!(screen.lines[0], "retained screen");
        assert_eq!(screen.lines[1], "new");
        assert_eq!(screen.output_cursor, raw.next_cursor);
        assert!(!screen.truncated);
    }

    /// The freeze arrived through this method: the parse ran while the runtime's
    /// output lock was held, so the unwind discarded the chunk *and* killed the
    /// reader. `push` has to survive the parse panic and still hand the bytes on.
    #[test]
    fn a_parser_panic_keeps_delivering_output() {
        let mut output = OutputBuffer::with_size(1024, 4, 3);
        let first = output.push("r", "a中".into());
        output.resize_screen(4, 2);
        let second = output.push("r", "a".into());
        assert_eq!(second.data, "a");
        assert_eq!(second.start_cursor, first.end_cursor);
        assert_eq!(output.next_cursor(), second.end_cursor);
        assert!(output.screen_recoveries() >= 1);
        // The raw stream is what the pane renders from, and it is intact.
        assert_eq!(output.read("r", first.end_cursor, 64).unwrap().data, "a");
        // The auxiliary screen came back at the size the resize asked for.
        let screen = output.screen_snapshot("r", 1000);
        assert_eq!((screen.rows, screen.cols), (4, 2));
        assert_eq!(screen.output_cursor, second.end_cursor);
    }
}
