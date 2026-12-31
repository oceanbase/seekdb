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

//! FunctionScan pulls each member of ROWS FROM once per output row.
//! Ordinality belongs to the scan and restarts with every lateral probe.

use super::{Error, EvalContext, Row, ScalarValue};
use crate::operator::memory::Reservation;
use physical_expr::SetCursor;
use physical_plan::RangeFunction;
use std::borrow::Cow;

pub(super) struct FunctionRows {
    members: Vec<(SetCursor, usize)>,
    width: usize,
    ordinal: Option<i64>,
}

impl FunctionRows {
    pub(super) fn open(
        functions: &[RangeFunction],
        ordinality: bool,
        params: &[ScalarValue],
        eval: EvalContext<'_>,
        reserved: &mut Reservation,
    ) -> Result<Self, Error> {
        Self::with_members(functions, ordinality, |_, function| {
            function.expression.open_set(
                eval.outer.unwrap_or_default(),
                params,
                eval,
                &mut |bytes| reserved.grow(bytes).is_ok(),
            )
        })
    }

    pub(super) fn with_members(
        functions: &[RangeFunction],
        ordinality: bool,
        mut open: impl FnMut(usize, &RangeFunction) -> Result<SetCursor, Error>,
    ) -> Result<Self, Error> {
        let members = functions
            .iter()
            .enumerate()
            .map(|(i, member)| Ok((open(i, member)?, member.width)))
            .collect::<Result<_, Error>>()?;
        Ok(Self {
            members,
            width: functions.iter().map(|f| f.width).sum::<usize>() + usize::from(ordinality),
            ordinal: ordinality.then_some(0),
        })
    }

    /// Most functions finish evaluating arguments at open. Only retain
    /// bindings when a later pull can still evaluate an outer reference.
    pub(super) fn retain_inputs(
        &self,
        inputs: Cow<'_, [ScalarValue]>,
        reserved: &mut Reservation,
    ) -> Result<Option<Row>, Error> {
        if !self.members.iter().any(|(cursor, _)| cursor.needs_outer()) {
            return Ok(None);
        }
        reserved
            .grow(size_of_val(inputs.as_ref()))
            .map_err(|_| Error::SpillMemory)?;
        Ok(Some(inputs.into_owned()))
    }

    pub(super) fn next_row(
        &mut self,
        params: &[ScalarValue],
        eval: EvalContext<'_>,
    ) -> Result<Option<Row>, Error> {
        if let ([(cursor, _)], None) = (self.members.as_mut_slice(), self.ordinal) {
            return cursor.next_row(params, eval);
        }
        let mut row = Vec::with_capacity(self.width);
        let mut emitted = false;
        for (cursor, count) in &mut self.members {
            let end = row.len() + *count;
            if cursor.append_next(&mut row, params, eval)? {
                if row.len() != end {
                    return Err(Error::InvalidRow);
                }
                emitted = true;
            } else {
                row.resize(end, ScalarValue::NULL);
            }
        }
        if !emitted {
            return Ok(None);
        }
        if let Some(number) = &mut self.ordinal {
            *number += 1;
            row.push(ScalarValue::bigint(*number));
        }
        Ok(Some(row))
    }
}
