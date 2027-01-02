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

pub mod array;
pub mod assignment;
pub mod ordering;
pub mod record;
mod builtins;
mod call;
mod coercion;
mod context;
mod error;
mod info;
mod manager;
mod membership;
pub use membership::HashedMembership;
mod registry;
mod set;

use call::FunctionCall;
use info::ScalarFunction;
use registry::FunctionRegistry;

pub use builtins::aggregate::{AggregateInfo, AggregateState, WindowInfo};
pub use builtins::cast::literal_output;
pub use builtins::Moments;
pub use builtins::{compare_for_ordering, record_image_order, record_mismatch};
pub use context::{
    with_input_context, with_relation_context, with_standalone_context, ExecutionControl, ExecutionServices,
    FunctionContext, FunctionState, SetContext, DEFAULT_MEMORY_BUDGET_BYTES,
};
pub use error::{ExecutionInterruption, FunctionError};
pub use info::{CallDescription, FunctionInfo};
pub use manager::{FunctionManager, PrepareError};

/// Value conversions shared with the binder and scalar evaluator.
pub mod conversion {
    pub use crate::coercion::{Action, Coercion};
    pub use crate::builtins::literal::validate_literal;
    pub use crate::builtins::timestamp_input::{timestamp_literal, validate_timestamp};
    pub use crate::builtins::encoding::{decode_bytes, encode_text};
    pub use crate::builtins::bits::check_bit_length;
    pub use crate::builtins::cast::{binary_cast, cast_integer, convert_value, input_value, postgres_input, postgres_text, int4_range_error, array_input_error, validate_array_syntax, validate_date};
}

pub use set::{set_rows, SetRow, SetRows};
pub use builtins::extended::time_zone::time_zone_names;
pub use builtins::extended::{interval, make_interval, regexp_replace};
pub use builtins::numeric::numeric_series;
pub use builtins::range_bound::RangeBound;
pub use builtins::regexp::{regexp_matches, regexp_prefix, regexp_split};
pub use builtins::timestamp_ops::{statement_timestamp, timestamp_series};
pub use builtins::postgres::integer_range;
