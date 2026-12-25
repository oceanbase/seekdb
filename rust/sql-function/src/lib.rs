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
pub mod resolve;

use call::FunctionCall;
use info::ScalarFunction;
use registry::FunctionRegistry;

pub use builtins::ranges::{
    Accumulator as RangeAccumulator, RangeProbe, construct_range, range_input, range_rows,
};
pub use builtins::comparison::compare_postgres;
pub use builtins::aggregate::{AggregateInfo, AggregateState, WindowInfo};
pub use builtins::cast::{bytea_output, literal_output};
pub use builtins::Moments;
pub use builtins::{record_image_order, record_mismatch};
pub use context::{
    with_relation_context, with_standalone_context, ExecutionControl, ExecutionServices,
    FunctionContext, JsonPathOutput, SetContext, DEFAULT_MEMORY_BUDGET_BYTES,
};
pub use error::{ExecutionInterruption, FunctionError};
pub use info::{CallDescription, FunctionInfo};
pub use manager::{FunctionManager, PrepareError};

/// Value conversions shared with the scalar evaluator.
pub mod conversion {
    pub use crate::builtins::timestamp_input::{timestamp_constant, timestamp_literal, validate_timestamp};
    pub use crate::builtins::encoding::{decode_bytes, encode_text};
    pub use crate::builtins::bits::check_bit_length;
    pub use crate::builtins::cast::{cast_integer, convert_value, input_value, postgres_input, postgres_text, validate_array_syntax, validate_date};
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

#[cfg(test)]
mod tests;

pub type SetRows = Box<dyn Iterator<Item = Result<Vec<values::ScalarValue>, FunctionError>> + Send>;
pub use builtins::jsonpath::{jsonb_path_rows, json_table_items, path_is_mutable, sql_path_item};
pub use builtins::extended::time_zone::time_zone_names;
pub use builtins::extended::{interval, make_interval, regexp_replace, replace_native_text};
pub use builtins::numeric::numeric_series;
pub use builtins::range_bound::RangeBound;
pub use builtins::like::LikeMatcher;
pub use builtins::regexp::{regexp_matches, regexp_prefix, regexp_split};
pub use builtins::timestamp_ops::timestamp_series;
