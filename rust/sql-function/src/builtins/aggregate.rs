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

//! Aggregate support procedures and window kernels have their own protocols.
//! In particular, an internal transition state is not a SQL argument.

use crate::{FunctionError, FunctionManager, FunctionRegistry};
use sql_types::{
    Oid,
    postgres::{builtins::procedure, routines::AggregateDefinition},
};
use values::{Decimal, ScalarValue};

#[derive(Clone, Debug, Default)]
pub enum AggregateState {
    #[default]
    Empty,
    Integer(i128),
    Moments(Box<super::moments::Moments>),
    FloatInputs(Vec<u8>),
    Scalar(ScalarValue),
    Numeric(Box<values::decimal::NumericAccumulator>),
    Interval {
        sum: sql_types::postgres::interval::Interval,
        count: u64,
        positive: bool,
        negative: bool,
    },
}

impl AggregateState {
    pub fn retained_bytes(&self) -> usize {
        match self {
            Self::Scalar(value) => value.retained_payload_bytes(),
            Self::Numeric(state) => state.retained_bytes(),
            Self::Moments(state) => std::mem::size_of_val(&**state),
            Self::FloatInputs(bytes) => bytes.capacity(),
            _ => 0,
        }
    }

    fn integer(self) -> Result<Option<i128>, FunctionError> {
        match self {
            Self::Empty => Ok(None),
            Self::Integer(n) => Ok(Some(n)),
            Self::Scalar(_) | Self::Numeric(_) | Self::Interval { .. } | Self::Moments(_)
            | Self::FloatInputs(_) => Err(FunctionError::InvalidRow),
        }
    }
}

pub(crate) type Transition =
    fn(AggregateState, Option<&ScalarValue>) -> Result<AggregateState, FunctionError>;
pub(crate) type Finalize = fn(AggregateState) -> Result<ScalarValue, FunctionError>;
pub(crate) type Window = fn(i64) -> Result<ScalarValue, FunctionError>;

/// The window operator manages partitions and supplies the one-based position.
#[derive(Clone, Copy)]
pub struct WindowInfo(Window);

impl WindowInfo {
    pub fn invoke(self, position: i64) -> Result<ScalarValue, FunctionError> {
        (self.0)(position)
    }
}

#[derive(Clone, Debug)]
pub struct AggregateInfo {
    pub initial: AggregateState,
    strict: bool,
    program: Program,
}

#[derive(Clone, Debug)]
enum Program {
    Unary(Transition, Finalize),
    Exact(Transition, Finalize),
    PartialExact(Transition),
    CombineExact(Finalize),
    Scalar(Box<crate::FunctionInfo>),
    Moments(Oid),
    PartialMoments { paired: bool },
    CombineMoments { paired: bool, finish: Oid },
    PackAverageInputs,
    ReplayAverageInputs,
    Count { partial: bool },
}

impl FunctionManager {
    pub fn prepare_window(oid: Oid) -> Option<WindowInfo> {
        FunctionRegistry::window(oid).map(WindowInfo)
    }

    pub fn prepare_aggregate(
        definition: AggregateDefinition,
        has_input: bool,
    ) -> Option<AggregateInfo> {
        Self::prepare_aggregate_inputs(definition, usize::from(has_input))
    }

    pub fn prepare_aggregate_inputs(definition: AggregateDefinition, arity: usize) -> Option<AggregateInfo> {
        let signature = procedure::signature(definition.transition)?;
        if let Some(seed) = super::moments::Moments::prepare(&definition, arity) {
            return Some(AggregateInfo {
                initial: AggregateState::Moments(Box::new(seed)),
                strict: true,
                program: Program::Moments(definition.final_function),
            });
        }
        if arity == 2 && definition.transition == procedure::INT8INC_FLOAT8_FLOAT8
            && definition.transition_strict && definition.state_type == Oid::INT8
            && definition.result_type == Oid::INT8 && definition.final_function == Oid::INVALID {
            return Some(AggregateInfo {
                initial: AggregateState::Integer(i128::from(definition.initial_value?.parse::<i64>().ok()?)),
                strict: true,
                program: Program::Count { partial: false },
            });
        }
        if arity > 1 { return None; }
        let has_input = arity == 1;
        // INTERNAL does not encode the layout of the transition state.
        // Validate the implementation pair before allocating group state.
        if definition.state_type == Oid::INTERNAL {
            use procedure::*;
            if !matches!(
                (definition.transition, definition.final_function),
                (INT8_AVG_ACCUM, NUMERIC_POLY_SUM | NUMERIC_POLY_AVG)
                    | (NUMERIC_AVG_ACCUM, NUMERIC_AVG | NUMERIC_SUM)
                    | (
                        INT2_ACCUM | INT4_ACCUM,
                        NUMERIC_POLY_VAR_SAMP | NUMERIC_POLY_VAR_POP
                            | NUMERIC_POLY_STDDEV_SAMP | NUMERIC_POLY_STDDEV_POP
                    )
                    | (
                        NUMERIC_ACCUM | INT8_ACCUM,
                        NUMERIC_VAR_SAMP
                            | NUMERIC_VAR_POP
                            | NUMERIC_STDDEV_SAMP
                            | NUMERIC_STDDEV_POP
                    )
                    | (INTERVAL_AVG_ACCUM, INTERVAL_AVG | INTERVAL_SUM)
            ) {
                return None;
            }
        }
        let state = definition.state_type;
        // A strict binary transition whose state and argument have the
        // same type takes its first non-null input as the initial state.
        if has_input && definition.transition_strict && signature.null_behavior.is_strict()
            && definition.initial_value.is_none() && definition.final_function == Oid::INVALID
            && state == definition.result_type && signature.result == state
            && signature.args() == [state, state]
        {
            use procedure::{INT4PL, INT2AND, INT2OR, INT2XOR, INT4AND, INT4OR, INT4XOR, INT8AND, INT8OR, INT8XOR, BITAND, BITOR, BITXOR};
            if matches!(definition.transition, INT4PL | INT2AND | INT2OR | INT2XOR | INT4AND | INT4OR | INT4XOR
                | INT8AND | INT8OR | INT8XOR | BITAND | BITOR | BITXOR) {
                let call = Self::prepare(crate::CallDescription {
                    function_oid: definition.transition, operator_oid: None, variadic_array: false,
                    argument_types: Box::new([state.sql_type(), state.sql_type()]),
                    return_type: state.sql_type(), input_collation: None, null_behavior: signature.null_behavior,
                }).ok()?;
                return Some(AggregateInfo {
                    initial: AggregateState::Empty, strict: true,
                    program: Program::Scalar(Box::new(call)),
                });
            }
            let transition: Transition = match definition.transition {
                procedure::ANY_VALUE_TRANSFN => |state,value| match state {
                    AggregateState::Empty => Ok(AggregateState::Scalar(value.ok_or(FunctionError::MissingInput)?.clone())),
                    _ => Ok(state),
                },
                procedure::CASH_PL => scalar_sum::<{Oid::MONEY.0}>,
                procedure::FLOAT4PL => scalar_sum::<{Oid::FLOAT4.0}>,
                procedure::FLOAT8PL => scalar_sum::<{Oid::FLOAT8.0}>,
                _ => return None,
            };
            return Some(AggregateInfo {
                initial: AggregateState::Empty,
                strict: true,
                program: Program::Unary(transition, |state| match state {
                    AggregateState::Empty => Ok(ScalarValue::NULL),
                    AggregateState::Scalar(value) => Ok(value),
                    _ => Err(FunctionError::InvalidRow),
                }),
            });
        }
        if signature.args().first() != Some(&state)
            || signature.args().len() != 1 + usize::from(has_input)
            || signature.result != state
            || signature.null_behavior.is_strict() != definition.transition_strict
            || (definition.transition_strict && definition.initial_value.is_none())
        {
            return None;
        }
        // Small integer averages use an int8[2] count/sum seed. Bigint
        // averages have an internal state shared with sum in pg_catalog.
        // Keep the count as well as an exact sum when finalizing as AVG.
        let average = match (definition.transition, definition.final_function) {
            (procedure::INT2_AVG_ACCUM | procedure::INT4_AVG_ACCUM, procedure::INT8_AVG) => {
                let seed = sql_types::postgres::Array::parse(definition.initial_value.as_deref()?, state)?;
                seed.elements.len() == 2 && seed.elements.iter().all(|v| v.as_deref() == Some("0"))
            }
            (procedure::INT8_AVG_ACCUM, procedure::NUMERIC_POLY_AVG) => definition.initial_value.is_none(),
            _ => false,
        };
        if average && definition.result_type == Oid::NUMERIC {
            return Some(AggregateInfo {
                initial: AggregateState::Empty,
                strict: definition.transition_strict,
                program: Program::Exact(integer_average, numeric_avg),
            });
        }
        // pg_aggregate stores the seed in the transition type's text format.
        let initial = match definition.initial_value {
            None => None,
            Some(text) if state == Oid::INT8 => Some(i128::from(text.parse::<i64>().ok()?)),
            Some(_) => return None,
        };
        let finalize = if definition.final_function == Oid::INVALID {
            if state != Oid::INT8 || state != definition.result_type {
                return None;
            }
            int8_result as Finalize
        } else {
            let signature = procedure::signature(definition.final_function)?;
            if signature.args() != [state] || signature.result != definition.result_type {
                return None;
            }
            FunctionRegistry::final_function(definition.final_function)?
        };
        let step = FunctionRegistry::transition(definition.transition)?;
        let program = if state == Oid::INT8 && definition.final_function == Oid::INVALID
            && matches!(definition.transition, procedure::INT8INC | procedure::INT8INC_ANY)
            && initial == Some(0)
        {
            Program::Count { partial: false }
        } else if state == Oid::INTERNAL && definition.transition != procedure::INTERVAL_AVG_ACCUM
            || state == Oid::INT8 && definition.final_function == Oid::INVALID
                && matches!(definition.transition, procedure::INT2_SUM | procedure::INT4_SUM)
                && initial.is_none()
        {
            Program::Exact(step, finalize)
        } else {
            Program::Unary(step, finalize)
        };
        Some(AggregateInfo {
            initial: initial.map_or(AggregateState::Empty, AggregateState::Integer),
            strict: definition.transition_strict,
            program,
        })
    }
}

impl AggregateInfo {
    /// Transfer the transition array across a partition boundary, delaying
    /// the final function until all counts and centered sums are combined.
    pub fn split_moments(&self, paired: bool) -> Option<(Self, Self)> {
        let Program::Moments(finish) = self.program else { return None };
        let prepare = |program| Self { initial: self.initial.clone(), strict: true, program };
        Some((prepare(Program::PartialMoments { paired }), prepare(Program::CombineMoments { paired, finish })))
    }

    /// Floating-point results and overflow depend on transition order.
    /// Keep each key's non-null inputs in scan order and replay them once
    /// per matching probe row. Unmatched keys never run the transition.
    pub fn split_eager_average(&self) -> Option<(Self, Self)> {
        let Program::Moments(procedure::FLOAT8_AVG) = self.program else { return None };
        Some((
            Self { initial: AggregateState::FloatInputs(Vec::new()), strict: true, program: Program::PackAverageInputs },
            Self { program: Program::ReplayAverageInputs, ..self.clone() },
        ))
    }

    pub fn split_exact(&self) -> Option<(Self, Self)> {
        let (partial, finish) = match self.program {
            Program::Exact(step, finish) => (Program::PartialExact(step), finish),
            Program::Count { partial: false } if matches!(self.initial, AggregateState::Integer(0)) =>
                (Program::Count { partial: true }, int8_result as Finalize),
            _ => return None,
        };
        Some((
            Self { initial: self.initial.clone(), strict: self.strict, program: partial },
            Self { initial: self.initial.clone(), strict: true, program: Program::CombineExact(finish) },
        ))
    }

    /// For a prepared strict count, only NULL arguments suppress the step.
    /// A combine step still reads the binary state produced by each worker.
    pub fn uses_only_validity(&self) -> bool {
        self.strict && matches!(self.program, Program::Count { .. })
    }

    pub fn is_partial(&self) -> bool {
        matches!(self.program, Program::PartialMoments { .. } | Program::PartialExact(_) | Program::Count { partial: true } | Program::PackAverageInputs)
    }

    pub fn is_combine(&self) -> bool {
        matches!(self.program, Program::CombineMoments { .. } | Program::CombineExact(_) | Program::ReplayAverageInputs)
    }

    pub fn advance(
        &self,
        state: AggregateState,
        value: Option<&ScalarValue>,
    ) -> Result<AggregateState, FunctionError> {
        self.advance_inputs(state, value, None, None)
    }

    pub fn advance_inputs(&self, state: AggregateState, value: Option<&ScalarValue>,
        second: Option<&ScalarValue>, context: Option<&crate::FunctionContext<'_>>) -> Result<AggregateState, FunctionError> {
        if self.strict && (value.is_some_and(ScalarValue::is_null) || second.is_some_and(ScalarValue::is_null)) {
            return Ok(state);
        }
        match self.program {
            Program::Unary(step, _) | Program::Exact(step, _) | Program::PartialExact(step) => step(state, value),
            Program::CombineExact(_) => {
                let bytes = value.ok_or(FunctionError::MissingInput)?.as_bytes()?.ok_or(FunctionError::InvalidRow)?;
                match bytes.split_first() {
                    Some((0, data)) => {
                        let part = i128::from_le_bytes(data.try_into().map_err(|_| FunctionError::InvalidRow)?);
                        let sum = state.integer()?.unwrap_or_default().checked_add(part)
                            .ok_or(FunctionError::IntegerDomainOutOfRange)?;
                        Ok(AggregateState::Integer(sum))
                    }
                    Some((1, data)) => {
                        let mut sum = match state {
                            AggregateState::Empty => Box::default(),
                            AggregateState::Numeric(sum) => sum,
                            _ => return Err(FunctionError::InvalidRow),
                        };
                        sum.merge_partial(data).map_err(FunctionError::Decimal)?;
                        Ok(AggregateState::Numeric(sum))
                    }
                    _ => Err(FunctionError::InvalidRow),
                }
            }
            Program::Scalar(ref call) => {
                let value = value.ok_or(FunctionError::MissingInput)?;
                let prior = match state {
                    AggregateState::Empty => return Ok(AggregateState::Scalar(value.clone())),
                    AggregateState::Scalar(v) => v,
                    _ => return Err(FunctionError::InvalidRow),
                };
                // The next transition depends on this result. Submit its state
                // and input as two constant columns in one selected position.
                let declaration = &call.description.return_type;
                let prior = column_batch::Vector::Constant(prior);
                let input = column_batch::Vector::Constant(value.clone());
                let step = |context: &crate::FunctionContext<'_>| {
                    let storage;
                    let cache = match context.batch_row {
                        Some((_, cache)) => cache,
                        None => {
                            storage = context.services.column_cache();
                            &storage
                        }
                    };
                    let result = crate::execute(
                        call.as_ref(), context, [(&prior, declaration), (&input, declaration)],
                        declaration, &column_batch::RowSet::All, 1, cache,
                    )?;
                    result.read(declaration, 0).map_err(FunctionError::from)
                };
                let result = match context {
                    Some(ctx) => step(ctx),
                    None => crate::with_standalone_context(|ctx| step(&ctx)),
                }?;
                Ok(AggregateState::Scalar(result))
            }
            Program::Count { .. } => change_count(state, 1),
            Program::PackAverageInputs => {
                let AggregateState::FloatInputs(mut bytes) = state else { return Err(FunctionError::InvalidRow) };
                let sample = value.ok_or(FunctionError::MissingInput)?.as_float()?.ok_or(FunctionError::InvalidRow)?;
                bytes.extend_from_slice(&sample.to_le_bytes());
                Ok(AggregateState::FloatInputs(bytes))
            }
            Program::ReplayAverageInputs => {
                let AggregateState::Moments(mut moments) = state else { return Err(FunctionError::InvalidRow) };
                let bytes = value.ok_or(FunctionError::MissingInput)?.as_bytes()?.ok_or(FunctionError::InvalidRow)?;
                let (samples, []) = bytes.as_chunks::<8>() else { return Err(FunctionError::InvalidRow) };
                for &sample in samples {
                    moments.advance(&ScalarValue::double(f64::from_le_bytes(sample)), None)?;
                }
                Ok(AggregateState::Moments(moments))
            }
            Program::CombineMoments { paired, .. } => {
                let AggregateState::Moments(moments) = state else { return Err(FunctionError::InvalidRow) };
                let next = moments.combine_array(value.ok_or(FunctionError::MissingInput)?, paired)?;
                Ok(AggregateState::Moments(Box::new(next)))
            }
            Program::Moments(_) | Program::PartialMoments { .. } => {
                let AggregateState::Moments(mut moments) = state else { return Err(FunctionError::InvalidRow) };
                moments.advance(value.ok_or(FunctionError::MissingInput)?, second)?;
                Ok(AggregateState::Moments(moments))
            }
        }
    }

    pub fn finish(&self, state: AggregateState) -> Result<ScalarValue, FunctionError> {
        match self.program {
            Program::Unary(_, finish) | Program::Exact(_, finish) | Program::CombineExact(finish) => finish(state),
            Program::PartialExact(_) | Program::Count { partial: true } => {
                let bytes = match state {
                    AggregateState::Empty => return Ok(ScalarValue::NULL),
                    AggregateState::Integer(n) => [ &[0][..], &n.to_le_bytes() ].concat(),
                    AggregateState::Numeric(n) => [ &[1][..], &n.partial_bytes() ].concat(),
                    _ => return Err(FunctionError::InvalidRow),
                };
                Ok(ScalarValue::binary(bytes.into()))
            }
            Program::Scalar(_) => match state {
                AggregateState::Empty => Ok(ScalarValue::NULL),
                AggregateState::Scalar(v) => Ok(v),
                _ => Err(FunctionError::InvalidRow),
            },
            Program::Count { partial: false } => int8_result(state),
            Program::PackAverageInputs => {
                let AggregateState::FloatInputs(bytes) = state else { return Err(FunctionError::InvalidRow) };
                if bytes.is_empty() { return Ok(ScalarValue::NULL); }
                Ok(ScalarValue::binary(bytes.into()))
            }
            Program::ReplayAverageInputs => {
                let AggregateState::Moments(moments) = state else { return Err(FunctionError::InvalidRow) };
                moments.finish(procedure::FLOAT8_AVG)
            }
            Program::PartialMoments { paired } => {
                let AggregateState::Moments(moments) = state else { return Err(FunctionError::InvalidRow) };
                moments.output(paired)
            }
            Program::Moments(oid) | Program::CombineMoments { finish: oid, .. } => {
                let AggregateState::Moments(moments) = state else { return Err(FunctionError::InvalidRow) };
                moments.finish(oid)
            }
        }
    }
}

pub(crate) fn increment_rows(
    state: AggregateState,
    _: Option<&ScalarValue>,
) -> Result<AggregateState, FunctionError> {
    change_count(state, 1)
}

pub(crate) fn decrement_rows(
    state: AggregateState,
    _: Option<&ScalarValue>,
) -> Result<AggregateState, FunctionError> {
    change_count(state, -1)
}

pub(crate) use decrement_rows as decrement_non_null;
pub(crate) use increment_rows as increment_non_null;

fn change_count(state: AggregateState, delta: i128) -> Result<AggregateState, FunctionError> {
    let value = state.integer()?.ok_or(FunctionError::InvalidRow)? + delta;
    i64::try_from(value).map_err(|_| FunctionError::IntegerDomainOutOfRange)?;
    Ok(AggregateState::Integer(value))
}

fn scalar_sum<const TYPE: u32>(
    state: AggregateState,
    input: Option<&ScalarValue>,
) -> Result<AggregateState, FunctionError> {
    let value = input.ok_or(FunctionError::MissingInput)?;
    let prior = match state {
        AggregateState::Empty => return Ok(AggregateState::Scalar(value.clone())),
        AggregateState::Scalar(prior) => prior,
        _ => return Err(FunctionError::InvalidRow),
    };
    let result = if Oid(TYPE) == Oid::MONEY {
        let left = prior.as_i64()?.ok_or(FunctionError::InvalidRow)?;
        let right = value.as_i64()?.ok_or(FunctionError::InvalidRow)?;
        ScalarValue::bigint(left.checked_add(right).ok_or_else(|| super::cast::range_error("money"))?)
    } else {
        let left = prior.as_float()?.ok_or(FunctionError::InvalidRow)?;
        let right = value.as_float()?.ok_or(FunctionError::InvalidRow)?;
        let sum = if Oid(TYPE) == Oid::FLOAT4 {
            f64::from(left as f32 + right as f32)
        } else {
            left + right
        };
        if sum.is_infinite() && left.is_finite() && right.is_finite() {
            return Err(FunctionError::Function(Box::new(sql_error::Diagnostic::error(
                sql_error::SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "value out of range: overflow",
            ))));
        }
        if Oid(TYPE) == Oid::FLOAT4 { ScalarValue::float(sum as f32) } else { ScalarValue::double(sum) }
    };
    Ok(AggregateState::Scalar(result))
}

pub(crate) fn integer_sum(
    state: AggregateState,
    input: Option<&ScalarValue>,
) -> Result<AggregateState, FunctionError> {
    let Some(value) = input.ok_or(FunctionError::MissingInput)?.as_i64()? else {
        return Ok(state);
    };
    let sum = state
        .integer()?
        .unwrap_or_default()
        .checked_add(i128::from(value))
        .ok_or(FunctionError::IntegerDomainOutOfRange)?;
    Ok(AggregateState::Integer(sum))
}

pub(crate) use integer_sum as bigint_sum;

fn int8_result(state: AggregateState) -> Result<ScalarValue, FunctionError> {
    match state.integer()? {
        None => Ok(ScalarValue::NULL),
        Some(value) => Ok(ScalarValue::bigint(
            i64::try_from(value).map_err(|_| FunctionError::IntegerDomainOutOfRange)?,
        )),
    }
}

pub(crate) fn numeric_poly_sum(state: AggregateState) -> Result<ScalarValue, FunctionError> {
    let Some(value) = state.integer()? else {
        return Ok(ScalarValue::NULL);
    };
    let result = Oid::NUMERIC.sql_type();
    let value = Decimal::from_integer(value)
        .cast(&result)
        .map_err(FunctionError::Decimal)?;
    Ok(ScalarValue::decimal_with_type(&result, value)?)
}

pub(crate) fn row_number(position: i64) -> Result<ScalarValue, FunctionError> {
    Ok(ScalarValue::bigint(position))
}

pub(crate) fn interval_accum(
    state: AggregateState,
    input: Option<&ScalarValue>,
) -> Result<AggregateState, FunctionError> {
    use super::extended::interval::overflow;
    use sql_types::postgres::interval::Interval;
    let Some(bytes) = input.ok_or(FunctionError::MissingInput)?.as_bytes()? else {
        return Ok(state);
    };
    let v = charset::decode_utf8(bytes)
        .ok()
        .and_then(Interval::from_storage)
        .ok_or(FunctionError::InvalidTemporal)?;
    let (mut sum, mut count, mut positive, mut negative) = match state {
        AggregateState::Empty => (Interval::default(), 0, false, false),
        AggregateState::Interval {
            sum,
            count,
            positive,
            negative,
        } => (sum, count, positive, negative),
        AggregateState::Scalar(_) | AggregateState::Integer(_) | AggregateState::Numeric(_)
        | AggregateState::Moments(_) | AggregateState::FloatInputs(_) => {
            return Err(FunctionError::InvalidRow);
        }
    };
    match v {
        Interval::POSITIVE => positive = true,
        Interval::NEGATIVE => negative = true,
        _ => {
            sum.months = sum.months.checked_add(v.months).ok_or_else(overflow)?;
            sum.days = sum.days.checked_add(v.days).ok_or_else(overflow)?;
            sum.micros = sum.micros.checked_add(v.micros).ok_or_else(overflow)?;
            if matches!(sum, Interval::POSITIVE | Interval::NEGATIVE) {
                return Err(overflow());
            }
            count = count.checked_add(1).ok_or_else(overflow)?;
        }
    }
    Ok(AggregateState::Interval {
        sum,
        count,
        positive,
        negative,
    })
}

pub(crate) fn interval_average(state: AggregateState) -> Result<ScalarValue, FunctionError> {
    finish_interval(state, true)
}

pub(crate) fn interval_sum(state: AggregateState) -> Result<ScalarValue, FunctionError> {
    finish_interval(state, false)
}

fn finish_interval(state: AggregateState, average: bool) -> Result<ScalarValue, FunctionError> {
    use super::extended::interval;
    match state {
        AggregateState::Empty => Ok(ScalarValue::NULL),
        AggregateState::Scalar(_) | AggregateState::Integer(_) | AggregateState::Numeric(_)
        | AggregateState::Moments(_) | AggregateState::FloatInputs(_) => Err(FunctionError::InvalidRow),
        AggregateState::Interval {
            positive: true,
            negative: true,
            ..
        } => Err(interval::overflow()),
        AggregateState::Interval {
            sum,
            count,
            positive,
            negative,
        } => {
            if positive || negative {
                return Ok(interval::infinite_value(negative));
            }
            let span = pg_interval::Interval::new(sum.months, sum.days, sum.micros);
            if !average {
                return Ok(interval::value_of(span));
            }
            interval::scale_span(
                span,
                count as f64,
                true,
            )
        }
    }
}

pub(crate) fn integer_statistic(
    state: AggregateState,
    input: Option<&ScalarValue>,
) -> Result<AggregateState, FunctionError> {
    let Some(value) = input.ok_or(FunctionError::MissingInput)?.as_i64()? else {
        return Ok(state);
    };
    // Retain both integer coefficients exactly. Even a pair of int8
    // values can overflow a signed 128-bit sum of squares.
    let value = Decimal::from_integer(i128::from(value));
    add_numeric(state, &value, true)
}

fn accumulate_numeric(
    state: AggregateState,
    input: Option<&ScalarValue>,
    squares: bool,
) -> Result<AggregateState, FunctionError> {
    let Some(value) = input.ok_or(FunctionError::MissingInput)?.as_decimal()? else {
        return Ok(state);
    };
    add_numeric(state, value, squares)
}

fn add_numeric(
    state: AggregateState, value: &Decimal, squares: bool,
) -> Result<AggregateState, FunctionError> {
    let mut accumulator = match state {
        AggregateState::Empty => Box::default(),
        AggregateState::Numeric(state) => state,
        _ => return Err(FunctionError::InvalidRow),
    };
    accumulator
        .add(value, squares)
        .map_err(FunctionError::Decimal)?;
    Ok(AggregateState::Numeric(accumulator))
}

fn integer_average(
    state: AggregateState,
    input: Option<&ScalarValue>,
) -> Result<AggregateState, FunctionError> {
    let Some(value) = input.ok_or(FunctionError::MissingInput)?.as_i64()? else {
        return Ok(state);
    };
    let mut accumulator = match state {
        AggregateState::Empty => Box::default(),
        AggregateState::Numeric(state) => state,
        _ => return Err(FunctionError::InvalidRow),
    };
    accumulator.add(&Decimal::from_integer(i128::from(value)), false)
        .map_err(FunctionError::Decimal)?;
    Ok(AggregateState::Numeric(accumulator))
}

pub(crate) fn numeric_avg_accum(
    state: AggregateState,
    input: Option<&ScalarValue>,
) -> Result<AggregateState, FunctionError> {
    accumulate_numeric(state, input, false)
}

pub(crate) fn numeric_accum(
    state: AggregateState,
    input: Option<&ScalarValue>,
) -> Result<AggregateState, FunctionError> {
    accumulate_numeric(state, input, true)
}

fn finish_numeric(
    state: AggregateState,
    finalize: impl FnOnce(
        values::decimal::NumericAccumulator,
    ) -> Result<Option<Decimal>, values::DecimalError>,
) -> Result<ScalarValue, FunctionError> {
    let result = match state {
        AggregateState::Empty => return Ok(ScalarValue::NULL),
        AggregateState::Numeric(state) => finalize(*state),
        _ => return Err(FunctionError::InvalidRow),
    };
    match result {
        Ok(None) => Ok(ScalarValue::NULL),
        Ok(Some(value)) => Ok(ScalarValue::decimal(value)?),
        Err(error) => super::numeric::numeric_result(Err(error)),
    }
}

pub(crate) fn numeric_sum(state: AggregateState) -> Result<ScalarValue, FunctionError> {
    finish_numeric(state, |s| s.total(false))
}

pub(crate) fn numeric_avg(state: AggregateState) -> Result<ScalarValue, FunctionError> {
    finish_numeric(state, |s| s.total(true))
}

pub(crate) fn numeric_var_samp(state: AggregateState) -> Result<ScalarValue, FunctionError> {
    finish_numeric(state, |s| s.variance(true, false))
}

pub(crate) fn numeric_var_pop(state: AggregateState) -> Result<ScalarValue, FunctionError> {
    finish_numeric(state, |s| s.variance(false, false))
}

pub(crate) fn numeric_stddev_samp(state: AggregateState) -> Result<ScalarValue, FunctionError> {
    finish_numeric(state, |s| s.variance(true, true))
}

pub(crate) fn numeric_stddev_pop(state: AggregateState) -> Result<ScalarValue, FunctionError> {
    finish_numeric(state, |s| s.variance(false, true))
}
