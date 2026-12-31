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

mod env;
mod format;
pub mod replay;
mod recovery_log;
mod stream;

pub use env::Env;
pub use recovery_log::RecoveryLog;
pub use format::{Error, SegmentSize, BLOCK_SIZE, MAX_LOG_BODY_SIZE};
pub use stream::{
    AppendResult, BatchEvent, OrderedBatches, OrderedReceipts, ApplyProgress, BaseInfo, CheckpointRecycleBoundary, Cursor, DurableAppend,
    DurableApply, EntryCursor, EntryPosition, GroupCursor, ImportedGroup, LogEntry, LogGroup,
    Next, Progress, Read, ReadRetention, RecoveryBounds, Stream, TrackedAppend, TrackedAppendBatch,
    MAX_APPEND_BATCH_BYTES, MAX_APPEND_BATCH_REQUESTS,
};
