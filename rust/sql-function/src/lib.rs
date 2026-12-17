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

//! OID-selected built-in implementations. The manager prepares immutable
//! call sites once; execution only borrows arguments and statement services.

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
pub use context::{ExecutionControl, ExecutionServices, FunctionContext};
pub use error::{ExecutionInterruption, FunctionError};
pub use info::{CallDescription, FunctionInfo};
pub use manager::{FunctionManager, PrepareError};

/// Value conversions shared with the scalar evaluator.
pub mod conversion {
    pub use crate::builtins::cast::{cast_integer, convert_value};
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

#[cfg(test)]
mod tests;
