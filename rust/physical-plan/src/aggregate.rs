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

//! Bind aggregate functions to input slots and plan partial and final calls.

use physical_expr::InputSlot;
use sql_function::{AggregateInfo, AggregateState, FunctionManager};
use sql_types::postgres::routines::AggregateDefinition;

#[derive(Clone, Debug)]
pub struct AggregateCall {
    input: Option<InputSlot>,
    second: Option<InputSlot>,
    function: AggregateInfo,
}

impl AggregateCall {
    pub fn new(definition: AggregateDefinition, input: Option<InputSlot>) -> Option<Self> {
        Self::with_arguments(definition, input.unwrap_or(InputSlot(0)), usize::from(input.is_some()))
    }

    pub fn range(definition:&AggregateDefinition, input:InputSlot, ty:&sql_types::SqlType)->Option<Self>{
        Some(Self {input:Some(input),second:None,function:FunctionManager::prepare_range_aggregate(definition,ty)?})
    }

    pub fn with_arguments(definition: AggregateDefinition, start: InputSlot, arity: usize) -> Option<Self> {
        Some(Self {
            input: (arity > 0).then_some(start),
            second: (arity == 2).then(|| InputSlot(start.0 + 1)),
            function: FunctionManager::prepare_aggregate_inputs(definition, arity)?,
        })
    }

    pub fn partition_calls(&self, state: InputSlot) -> Option<(Self, Self)> {
        Some(self.split(state, self.function.split_moments(self.second.is_some())?))
    }

    /// Move a scalar transition to a new input slot on the build side.
    /// The finalizer consumes one state for each matching probe row.
    pub fn eager_calls(&self, input: InputSlot, state: InputSlot) -> Option<(Self, Self, sql_types::Oid)> {
        use sql_types::Oid;
        if self.second.is_some() { return None; }
        let functions = self.function.split_exact().or_else(|| self.function.split_eager_average())?;
        let (mut local, combine) = self.split(state, functions);
        local.input = self.input.map(|_| input);
        Some((local, combine, Oid::BYTEA))
    }

    /// Only an argument-free count can be moved across a join without
    /// evaluating an expression on the matching pair.
    pub fn is_row_count(&self) -> bool {
        self.input.is_none() && matches!(self.function.initial, AggregateState::Integer(0))
            && self.function.split_exact().is_some()
    }

    pub fn row_count_calls(&self, state: InputSlot) -> Option<(Self, Self)> {
        if self.input.is_some() { return None; }
        self.parallel_calls(state)
    }

    pub fn parallel_calls(&self, state: InputSlot) -> Option<(Self, Self)> {
        Some(self.split(state, self.function.split_exact()?))
    }

    fn split(&self, state: InputSlot, (partial, combine): (AggregateInfo, AggregateInfo)) -> (Self, Self) {
        (
            Self { input: self.input, second: self.second, function: partial },
            Self { input: Some(state), second: None, function: combine },
        )
    }

    pub fn inputs(&self) -> impl Iterator<Item = InputSlot> {
        self.input.into_iter().chain(self.second)
    }

    pub fn unary_input(&self) -> Option<InputSlot> {
        self.input.filter(|_| self.second.is_none())
    }

    pub fn is_partial(&self) -> bool { self.function.is_partial() }
    pub fn is_combine(&self) -> bool { self.function.is_combine() }

    pub fn function(&self) -> &AggregateInfo {
        &self.function
    }
}
