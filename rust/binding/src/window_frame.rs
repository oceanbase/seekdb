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

use parser::{
    FrameBound, FrameUnit, LiteralKind, Node,
    expression::{FrameEndpoint, WindowFrame},
};

use crate::scalar::OperandInput;
use crate::BindingContext;

pub use query::Frame;

#[derive(Clone, Copy)]
pub(crate) struct ExplicitFrame {
    pub exclusion: sql_types::query::FrameExclusion,
    pub unit: FrameUnit,
    pub start: FrameBound,
    pub end: Option<FrameBound>,
}

#[derive(Clone)]
pub(crate) struct BoundFrame {
    pub shape: Frame,
    pub offsets: [Option<Box<BoundFrameOffset>>; 2],
}

pub use query::BoundFrameOffset;

pub use query::BoundIntervalUnit;

pub(crate) struct FrameInput<'sql> {
    pub position: usize,
    pub locations: [usize; 2],
    pub shape: ExplicitFrame,
    pub offsets: [Option<Box<OperandInput<'sql>>>; 2],
    pub interval_units: [Option<&'sql Node>; 2],
}

impl<'sql> FrameInput<'sql> {
    pub(crate) fn read(
        frame: WindowFrame<'sql>,
        context: BindingContext<'_>,
        depth: usize,
        allow_placeholder: bool,
    ) -> Option<Self> {
        let locations = [frame.start.position,frame.end.as_ref().map_or(frame.position,|end| end.position)];
        let interval_units = [
            frame.start.interval_unit,
            frame.end.as_ref().and_then(|end| end.interval_unit),
        ];
        if frame.unit == FrameUnit::Rows && interval_units.iter().any(Option::is_some) {
            return None;
        }
        let operand = |end: FrameEndpoint<'sql>| match end.offset {
            Some(node) => {
                if end.interval_unit.is_some() {
                    let value = OperandInput::read_operand(node, context, depth)?;
                    return value.is_constant().then(|| Some(Box::new(value)));
                }
                if context.catalog_types || node.as_literal().is_some_and(|value|
                    matches!(value.kind, LiteralKind::Integer | LiteralKind::Unsigned) || (allow_placeholder && value.kind == LiteralKind::Placeholder))
                {
                    Some(Some(Box::new(OperandInput::read_operand(
                        node, context, depth,
                    )?)))
                } else {
                    None
                }
            }
            None => Some(None),
        };
        let shape = ExplicitFrame {
            exclusion: frame.exclusion,
            unit: frame.unit,
            start: frame.start.kind,
            end: frame.end.as_ref().map(|end| end.kind),
        };
        let start = operand(frame.start)?;
        let end = match frame.end {
            Some(end) => operand(end)?,
            None => None,
        };
        Some(Self {
            position: frame.position,
            locations,
            shape,
            offsets: [start, end],
            interval_units,
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum FrameError {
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
                exclusion: frame.exclusion,
                unit: frame.unit,
                start: frame.start,
                end,
            });
        }
    }

    Ok(Frame {
        exclusion: Default::default(),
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
