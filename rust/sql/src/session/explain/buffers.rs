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

//! Measure completed block reads over a statement or one of its phases.
use serde_json::{json, Value};

#[derive(Clone, Copy, Default)]
pub(in crate::session) struct BufferReads(pub(super) u64);

impl BufferReads {
    pub(in crate::session) fn snapshot() -> Self {
        Self(engine::thread_block_reads())
    }

    pub(in crate::session) fn elapsed(self) -> Self {
        Self(engine::thread_block_reads().wrapping_sub(self.0))
    }

    pub(super) fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub(super) fn text(self, indent: &str, mut emit: impl FnMut(String)) {
        if !self.is_empty() {
            emit(format!("{indent}Buffers: shared read={}", self.0));
        }
    }

    pub(super) fn json(self, object: &mut Value) {
        object["Shared Read Blocks"] = json!(self.0);
    }
}

impl std::ops::AddAssign for BufferReads {
    fn add_assign(&mut self, other: Self) {
        self.0 += other.0;
    }
}
