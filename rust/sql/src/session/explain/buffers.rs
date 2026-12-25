// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Keep block counts and their elapsed read time on the same measurement boundary.
use serde_json::{json, Value};
use std::time::Duration;

#[derive(Clone, Copy, Default)]
pub(in crate::session) struct BufferReads {
    blocks: u64,
    time: Duration,
}

impl BufferReads {
    pub(in crate::session) fn snapshot() -> Self {
        Self {
            blocks: engine::thread_block_reads(),
            time: if engine::io_timing_enabled() {
                engine::thread_block_read_time()
            } else {
                Duration::ZERO
            },
        }
    }

    pub(in crate::session) fn elapsed(self) -> Self {
        let now = Self::snapshot();
        Self {
            blocks: now.blocks.wrapping_sub(self.blocks),
            time: now.time.saturating_sub(self.time),
        }
    }

    pub(super) fn is_empty(self) -> bool {
        self.blocks == 0 && self.time.is_zero()
    }

    pub(super) fn text(self, indent: &str, mut emit: impl FnMut(String)) {
        if self.blocks != 0 {
            emit(format!("{indent}Buffers: shared read={}", self.blocks));
        }
        if engine::io_timing_enabled() && !self.time.is_zero() {
            emit(format!(
                "{indent}I/O Timings: shared read={:.3}",
                self.time.as_secs_f64() * 1000.0
            ));
        }
    }

    pub(super) fn json(self, object: &mut Value) {
        object["Shared Read Blocks"] = json!(self.blocks);
        if engine::io_timing_enabled() {
            // SSTable reads use shared storage. There are no backend writes
            // or separate local and temporary buffer pools in these counters.
            object["Shared I/O Read Time"] =
                json!((self.time.as_secs_f64() * 1e6).round() / 1000.0);
            object["Shared I/O Write Time"] = json!(0.0);
            object["Local I/O Read Time"] = json!(0.0);
            object["Local I/O Write Time"] = json!(0.0);
            object["Temp I/O Read Time"] = json!(0.0);
            object["Temp I/O Write Time"] = json!(0.0);
        }
    }
}

impl From<executor::ScanIo> for BufferReads {
    fn from(scan: executor::ScanIo) -> Self {
        Self {
            blocks: scan.blocks,
            time: scan.read_time,
        }
    }
}

impl std::ops::AddAssign for BufferReads {
    fn add_assign(&mut self, other: Self) {
        self.blocks += other.blocks;
        self.time += other.time;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_reads_report_milliseconds_and_omit_zero_text_timings() {
        let _timing = engine::track_io_timing(true);
        let mut reads = BufferReads::default();
        let mut lines = Vec::new();
        reads.text("  ", |line| lines.push(line));
        assert!(lines.is_empty());
        let mut fields = json!({});
        reads.json(&mut fields);
        assert_eq!(fields["Shared I/O Read Time"], 0.0);
        assert_eq!(fields["Temp I/O Write Time"], 0.0);

        reads += BufferReads {
            blocks: 2,
            time: Duration::from_micros(1250),
        };
        reads += BufferReads {
            blocks: 1,
            time: Duration::from_micros(3),
        };
        reads.text("  ", |line| lines.push(line));
        assert_eq!(
            lines,
            [
                "  Buffers: shared read=3",
                "  I/O Timings: shared read=1.253"
            ]
        );
        reads.json(&mut fields);
        assert_eq!(fields["Shared I/O Read Time"], 1.253);
    }

    #[test]
    fn disabled_timing_keeps_only_block_counts() {
        let _timing = engine::track_io_timing(false);
        let mut fields = json!({});
        BufferReads::default().json(&mut fields);
        assert_eq!(fields, json!({"Shared Read Blocks": 0}));
    }
}
