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

use sql_parser::{
    FrameBound, FrameUnit, LiteralKind,
    expression::{FrameEndpoint, WindowFrame},
};

pub(crate) fn read_literal_frame(frame: WindowFrame<'_>) -> Option<ExplicitFrame> {
    fn supported(endpoint: &FrameEndpoint<'_>) -> bool {
        endpoint.interval_unit.is_none()
            && endpoint.offset.is_none_or(|offset| {
                offset.as_literal().is_some_and(|value| {
                    matches!(value.kind, LiteralKind::Integer | LiteralKind::Unsigned)
                })
            })
    }

    if !supported(&frame.start) || frame.end.as_ref().is_some_and(|end| !supported(end)) {
        return None;
    }
    Some(ExplicitFrame {
        unit: frame.unit,
        start: frame.start.kind,
        end: frame.end.map(|end| end.kind),
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Frame {
    pub unit: FrameUnit,
    pub start: FrameBound,
    pub end: FrameBound,
}

#[derive(Clone, Copy)]
pub(crate) struct ExplicitFrame {
    pub unit: FrameUnit,
    pub start: FrameBound,
    pub end: Option<FrameBound>,
}

#[derive(Clone, Copy, Debug)]
pub enum FrameError {
    Syntax,
    RangeOrder,
    InvalidUse,
}

pub(crate) fn normalize(
    explicit: Option<ExplicitFrame>,
    frame_written: bool,
    order_keys: usize,
    ignores_frame: bool,
) -> Result<Frame, FrameError> {
    if let Some(frame) = explicit {
        if frame.start == FrameBound::UnboundedFollowing
            || frame.end == Some(FrameBound::UnboundedPreceding)
            || (frame.end.is_none() && frame.start == FrameBound::Following)
        {
            return Err(FrameError::Syntax);
        }
        if frame_written
            && frame.unit == FrameUnit::Range
            && order_keys == 0
            && (is_offset(frame.start) || frame.end.is_some_and(is_offset))
        {
            return Err(FrameError::RangeOrder);
        }
        if !ignores_frame {
            let end = frame.end.unwrap_or(FrameBound::CurrentRow);
            if matches!(
                (frame.start, end),
                (FrameBound::CurrentRow, FrameBound::Preceding)
                    | (
                        FrameBound::Following,
                        FrameBound::CurrentRow | FrameBound::Preceding
                    )
            ) || (frame.unit == FrameUnit::Range
                && order_keys > 1
                && (is_offset(frame.start) || is_offset(end)))
            {
                return Err(FrameError::InvalidUse);
            }
            return Ok(Frame {
                unit: frame.unit,
                start: frame.start,
                end,
            });
        }
    }

    Ok(Frame {
        unit: FrameUnit::Range,
        start: FrameBound::UnboundedPreceding,
        end: if order_keys == 0 || ignores_frame {
            FrameBound::UnboundedFollowing
        } else {
            FrameBound::CurrentRow
        },
    })
}

pub(crate) fn is_offset(bound: FrameBound) -> bool {
    matches!(bound, FrameBound::Preceding | FrameBound::Following)
}
