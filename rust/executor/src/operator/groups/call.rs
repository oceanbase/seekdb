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

//! Each group owns the transition state of its built-in aggregate calls.

use super::{Error, GroupError, ScalarValue};
use crate::operator::memory::Reservation;
use physical_plan::AggregateCall;
use sql_function::{AggregateState, FunctionContext};

#[derive(Clone)]
pub(super) struct Accumulator(AggregateState);

impl Accumulator {
    pub(super) fn new(call: &AggregateCall) -> Self {
        Self(call.function().initial.clone())
    }

    pub(super) fn advance(
        &mut self,
        call: &AggregateCall,
        row: &[ScalarValue],
        context: &FunctionContext<'_>,
        memory: &mut Reservation,
    ) -> Result<(), GroupError> {
        let previous = std::mem::take(&mut self.0);
        memory.release(previous.retained_bytes());
        let mut inputs = call
            .inputs()
            .map(|slot| row.get(slot.0).ok_or(Error::MissingInput));
        let first = inputs.next().transpose()?;
        let second = inputs.next().transpose()?;
        let next = call
            .function()
            .advance_inputs(previous, first, second, Some(context))
            .map_err(Error::from)?;
        memory.grow(next.retained_bytes())?;
        self.0 = next;
        Ok(())
    }

    pub(super) fn finish(self, call: &AggregateCall) -> Result<ScalarValue, Error> {
        Ok(call.function().finish(self.0)?)
    }
}
