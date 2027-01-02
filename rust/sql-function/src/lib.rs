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

//! Resolve signatures against a catalog snapshot, then prepare OID-selected
//! implementations for execution. Resolution never builds expressions.

mod builtins;
mod call;
mod context;
mod error;
mod info;
mod manager;
mod registry;

use call::FunctionCall;
use info::ScalarFunction;
use registry::FunctionRegistry;

pub use builtins::aggregate::{AggregateInfo, AggregateState, WindowInfo};
pub use builtins::cast::literal_output;
pub use builtins::{Moments, split_field, replace_text};
pub use builtins::{record_image_order, record_mismatch};
pub use context::{
    with_input_context, with_relation_context, with_standalone_context, ExecutionControl, ExecutionServices,
    FunctionContext, JsonInput, SetContext, DEFAULT_MEMORY_BUDGET_BYTES,
};
pub use error::{ExecutionInterruption, FunctionError};
pub use info::{CallDescription, FunctionInfo};
pub use manager::{FunctionManager, PrepareError};

/// Value conversions shared with the binder and scalar evaluator.
pub mod conversion {
    pub use crate::builtins::literal::validate_literal;
    pub use crate::builtins::timestamp_input::{timestamp_literal, validate_timestamp};
    pub use crate::builtins::encoding::{decode_bytes, encode_text};
    pub use crate::builtins::bits::check_bit_length;
    pub use crate::builtins::cast::{cast_integer, convert_value, input_value, postgres_input, postgres_text, int4_range_error, array_input_error, validate_array_syntax, validate_date};
}

pub type SetRows = Box<dyn Iterator<Item = Result<Vec<values::ScalarValue>, FunctionError>> + Send>;
pub use builtins::extended::time_zone::time_zone_names;
pub use builtins::extended::{interval, make_interval, regexp_replace};
pub use builtins::jsonpath::jsonb_path_rows;
pub use builtins::jsonpath::sql_json::{immutable_json_path, json_response, sql_json, FirstDocument, JsonDocumentBatch, JsonDocuments, JsonField, JsonPathInput, JsonPathRows, JsonResult, JsonTableArray, JsonTableItem, JsonTablePath, JsonTableRow, JsonVariables};
pub use builtins::numeric::numeric_series;
pub use builtins::range_bound::RangeBound;
pub use builtins::like::match_like;
pub use builtins::regexp::{regexp_matches, regexp_prefix, regexp_split};
pub use builtins::timestamp_ops::timestamp_series;
