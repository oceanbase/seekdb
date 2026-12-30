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

#[derive(Clone, Default)]
pub(super) struct Accumulator(Option<AggregateState>);

impl Accumulator {
    pub(super) fn advance(
        &mut self,
        call: &AggregateCall,
        row: &[ScalarValue],
        context: &FunctionContext<'_>,
        memory: &mut Reservation,
    ) -> Result<(), GroupError> {
        // A heap-backed initial value belongs to the plan. Only a state
        // saved by an earlier advance has charged this group.
        let (previous, charged) = match self.0.take() {
            Some(state) => {
                let bytes = state.retained_bytes();
                (state, bytes)
            }
            None => (call.function().initial.clone(), 0),
        };
        let update = (|| -> Result<AggregateState, GroupError> {
            let mut inputs = call
                .inputs()
                .map(|slot| row.get(slot.0).ok_or(Error::MissingInput));
            let first = inputs.next().transpose()?;
            let second = inputs.next().transpose()?;
            let next = call
                .function()
                .advance_inputs(previous, first, second, Some(context))
                .map_err(Error::from)?;
            let retained = next.retained_bytes();
            if retained > charged {
                memory.grow(retained - charged)?;
            } else {
                memory.release(charged - retained);
            }
            Ok(next)
        })();
        match update {
            Ok(next) => {
                self.0 = Some(next);
                Ok(())
            }
            Err(error) => {
                memory.release(charged);
                Err(error)
            }
        }
    }

    pub(super) fn finish(self, call: &AggregateCall) -> Result<ScalarValue, Error> {
        let state = self.0.unwrap_or_else(|| call.function().initial.clone());
        Ok(call.function().finish(state)?)
    }
}
