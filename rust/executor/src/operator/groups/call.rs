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

    #[inline]
    pub(super) fn advance(
        &mut self,
        call: &AggregateCall,
        row: &[ScalarValue],
        context: &FunctionContext<'_>,
        memory: &mut Reservation,
    ) -> Result<(), GroupError> {
        let mut inputs = call
            .inputs()
            .map(|slot| row.get(slot.0).ok_or(Error::MissingInput));
        let first = inputs.next().transpose()?;
        let second = inputs.next().transpose()?;
        let before = self.0.retained_bytes();
        let result = call
            .function()
            .advance_inputs(&mut self.0, first, second, context)
            .map_err(|error| GroupError::Scalar(error.into()))
            .and_then(|()| {
                let after = self.0.retained_bytes();
                if after > before {
                    memory.grow(after - before)?;
                } else {
                    memory.release(before - after);
                }
                Ok(())
            });
        if result.is_err() {
            // Discard any partially updated state and its original charge.
            self.0 = AggregateState::Empty;
            memory.release(before);
        }
        result
    }

    pub(super) fn finish(self, call: &AggregateCall) -> Result<ScalarValue, Error> {
        Ok(call.function().finish(self.0)?)
    }
}
