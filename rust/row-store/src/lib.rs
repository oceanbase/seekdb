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

mod record;
mod alteration;
pub use alteration::visit_altered_rows;
mod mutations;
mod scan;

pub use mutations::RowWriter;
pub use row_format::{like_trigram, set_missing_value, equality_key, not_distinct_key, KeyOrder, KeyPart, RecordKey, UniqueProbe, RowExpression, RowTransform, key, Error, IndexEncoding, IndexTarget, LeafStorage, RowCodec};
pub use scan::{tuple_range, LocatorBitmap, scan, lookup, signed_range, IndexCursor, RowCursor};
