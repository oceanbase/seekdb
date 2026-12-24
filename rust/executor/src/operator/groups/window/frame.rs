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

//! Represent an inclusive SQL frame after exclusion as at most three disjoint
//! half-open ranges. Both positional and aggregate windows consume these.
use super::{Position, Row};
use crate::plan::{SortKey, WindowFrame};
use crate::expression::Error;
use sql_error::{Diagnostic, SqlState};
use sql_types::query::{FrameBound, FrameExclusion, FrameUnit};
use std::ops::Range;

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Selection(pub [Range<usize>; 3]);

impl Selection {
    pub fn prefix(end: usize) -> Self {
        Self([0..end, 0..0, 0..0])
    }

    pub fn nth(&self, mut n: usize) -> Option<usize> {
        for range in &self.0 {
            if n < range.len() {
                return Some(range.start + n);
            }
            n -= range.len();
        }
        None
    }

    pub fn last(&self) -> Option<usize> {
        self.0
            .iter()
            .rev()
            .find(|range| !range.is_empty())
            .map(|range| range.end - 1)
    }
}

impl Position {
    pub(super) fn select(
        &self,
        frame: &WindowFrame,
        rows: &[Row],
        peers: &[SortKey],
        starts: &[usize],
        layout: &sql_types::RowLayout,
        eval: crate::expression::EvalContext<'_>,
    ) -> Result<Selection, Error> {
        let bound = |kind: FrameBound, end: bool| -> Result<usize, Error> {
            let len = rows.len();
            let trailing = usize::from(end);
            let current = match kind {
                FrameBound::UnboundedPreceding => return Ok(0),
                FrameBound::UnboundedFollowing => return Ok(len),
                FrameBound::CurrentRow => 0,
                FrameBound::Preceding | FrameBound::Following => {
                    let slot = frame.offsets[trailing].ok_or(Error::InvalidProgram)?;
                    let side = if end { "ending" } else { "starting" };
                    let value = rows[0].get(slot.0).ok_or(Error::MissingInput)?;
                    if value.is_null() {
                        return Err(Error::Function(Box::new(Diagnostic::error(
                            SqlState::NULL_VALUE_NOT_ALLOWED,
                            format!("frame {side} offset must not be null"),
                        ))));
                    }
                    if frame.unit == FrameUnit::Range {
                        return self.range_bound(rows, peers, layout, eval, value, kind, end);
                    }
                    let offset = value.as_i64()?.ok_or(Error::InvalidRow)?;
                    if offset < 0 {
                        return Err(Error::Function(Box::new(Diagnostic::error(
                            SqlState::INVALID_PRECEDING_OR_FOLLOWING_SIZE,
                            format!("frame {side} offset must not be negative"),
                        ))));
                    }
                    if kind == FrameBound::Preceding {
                        -i128::from(offset)
                    } else {
                        i128::from(offset)
                    }
                }
            };
            Ok(match frame.unit {
                FrameUnit::Rows => {
                    (self.row as i128 + current + trailing as i128).clamp(0, len as i128) as usize
                }
                FrameUnit::Groups => {
                    let group = self.dense_rank as i128 - 1 + current + trailing as i128;
                    starts[group.clamp(0, starts.len() as i128 - 1) as usize]
                }
                FrameUnit::Range => {
                    if end {
                        self.peer_end
                    } else {
                        self.peer_start
                    }
                }
            })
        };
        let lo = bound(frame.start, false)?;
        let hi = bound(frame.end, true)?.max(lo);
        let (left, right) = match frame.exclusion {
            FrameExclusion::NoOthers => return Ok(Selection([lo..hi, 0..0, 0..0])),
            FrameExclusion::CurrentRow => (self.row, self.row + 1),
            FrameExclusion::Group | FrameExclusion::Ties => (self.peer_start, self.peer_end),
        };
        let keep = if frame.exclusion == FrameExclusion::Ties && (lo..hi).contains(&self.row) {
            self.row..self.row + 1
        } else {
            0..0
        };
        Ok(Selection([
            lo..left.clamp(lo, hi),
            keep,
            right.clamp(lo, hi)..hi,
        ]))
    }
}

impl Position {
    fn range_bound(
        &self,
        rows: &[Row],
        peers: &[SortKey],
        layout: &sql_types::RowLayout,
        eval: crate::expression::EvalContext<'_>,
        offset: &values::ScalarValue,
        kind: FrameBound,
        end: bool,
    ) -> Result<usize, Error> {
        let [key] = peers else {
            return Err(Error::InvalidProgram);
        };
        let read = |i: usize| rows[i].get(key.slot.0).ok_or(Error::MissingInput);
        let base = read(self.row)?;
        if base.is_null() {
            return Ok(if end { self.peer_end } else { self.peer_start });
        }
        let ty = layout
            .column(key.slot.0)
            .ok_or(Error::MissingInput)?
            .sql_type
            .oid();
        let subtract = (kind == FrameBound::Preceding) != key.descending;
        let boundary = sql_function::RangeBound::new(
            ty,
            base,
            offset,
            subtract,
            eval.functions.services.time_zone(),
        )?;
        let (mut lo, mut hi) = (0, rows.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let value = read(mid)?;
            let before = if value.is_null() {
                key.nulls_first
            } else {
                let ord = boundary.compare_value(value)?;
                let ord = if key.descending { ord.reverse() } else { ord };
                ord.is_lt() || end && ord.is_eq()
            };
            if before {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        Ok(lo)
    }
}
