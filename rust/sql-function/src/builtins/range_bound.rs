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

//! A RANGE endpoint is computed once for the current sort key and can lie
//! outside its data type. Keep widened integer bounds and unwrapped clocks.
use super::extended::{date_midnight, shift_timestamp};
use crate::FunctionError as Error;
use sql_types::{
    postgres::{interval::Interval, time::Time},
    Oid,
};
use std::cmp::Ordering;
use values::{Decimal, ScalarValue, TimestampTimeZone};

pub enum RangeBound {
    Integer(i128),
    Float(f64),
    Numeric(Decimal),
    Instant(i64, bool),
    Clock(i128, i32, bool),
    Span(i128),
    // Opposite infinities cancel. PostgreSQL includes every non-NaN value
    // on this side of the frame in that case.
    Unbounded,
}

fn invalid() -> Error {
    Error::Function(Box::new(sql_error::Diagnostic::error(
        sql_error::SqlState::INVALID_PRECEDING_OR_FOLLOWING_SIZE,
        "invalid preceding or following size in window function",
    )))
}

fn integer(value: &ScalarValue) -> Result<i64, Error> {
    value.as_i64()?.ok_or(Error::InvalidRow)
}

fn raw(value: &ScalarValue) -> Result<&str, Error> {
    charset::decode_utf8(value.as_bytes()?.ok_or(Error::InvalidRow)?).map_err(|_| Error::InvalidText)
}

fn span(value: &ScalarValue) -> Result<Interval, Error> {
    Interval::from_storage(raw(value)?).ok_or(Error::InvalidTemporal)
}

fn clock(value: &ScalarValue, zoned: bool) -> Result<(i64, i32), Error> {
    Time::from_storage(raw(value)?, zoned)
        .map(|t| t.order_key())
        .map_err(|_| Error::InvalidTemporal)
}

impl RangeBound {
    pub fn new(
        ty: Oid,
        base: &ScalarValue,
        offset: &ScalarValue,
        subtract: bool,
        zone: Option<&dyn TimestampTimeZone>,
    ) -> Result<Self, Error> {
        let shift = |value: i128| if subtract { -value } else { value };
        Ok(match ty {
            Oid::INT2 | Oid::INT4 | Oid::INT8 => {
                let delta = integer(offset)?;
                if delta < 0 {
                    return Err(invalid());
                }
                Self::Integer(i128::from(integer(base)?) + shift(i128::from(delta)))
            }
            Oid::FLOAT4 | Oid::FLOAT8 => {
                let delta = offset.as_float()?.ok_or(Error::InvalidRow)?;
                if delta.is_nan() || delta < 0.0 {
                    return Err(invalid());
                }
                let value = base.as_float()?.ok_or(Error::InvalidRow)?;
                if value.is_infinite()
                    && delta.is_infinite()
                    && value.is_sign_positive() == subtract
                {
                    Self::Unbounded
                } else {
                    Self::Float(if subtract {
                        value - delta
                    } else {
                        value + delta
                    })
                }
            }
            Oid::NUMERIC => {
                let delta = offset.as_decimal()?.ok_or(Error::InvalidRow)?;
                if delta.is_nan() || delta.is_negative() {
                    return Err(invalid());
                }
                let value = base.as_decimal()?.ok_or(Error::InvalidRow)?;
                if !value.is_finite()
                    && !value.is_nan()
                    && !delta.is_finite()
                    && value.is_negative() != subtract
                {
                    Self::Unbounded
                } else {
                    let ty = Oid::NUMERIC.sql_type();
                    let shifted = if subtract {
                        value.sub(delta, &ty)
                    } else {
                        value.add(delta, &ty)
                    };
                    Self::Numeric(shifted.map_err(Error::Decimal)?)
                }
            }
            Oid::TIME | Oid::TIME_WITH_TIME_ZONE => {
                let delta = span(offset)?.micros;
                if delta < 0 {
                    return Err(invalid());
                }
                let zoned = ty == Oid::TIME_WITH_TIME_ZONE;
                let (time, west) = clock(base, zoned)?;
                Self::Clock(i128::from(time) + shift(i128::from(delta)), west, zoned)
            }
            Oid::INTERVAL => {
                let delta = span(offset)?;
                if delta.key() < 0 {
                    return Err(invalid());
                }
                let value = span(base)?;
                if delta == Interval::POSITIVE {
                    if value
                        == if subtract {
                            Interval::POSITIVE
                        } else {
                            Interval::NEGATIVE
                        }
                    {
                        Self::Unbounded
                    } else {
                        Self::Span(if subtract {
                            Interval::NEGATIVE.key()
                        } else {
                            Interval::POSITIVE.key()
                        })
                    }
                } else if matches!(value, Interval::POSITIVE | Interval::NEGATIVE) {
                    Self::Span(value.key())
                } else {
                    Self::Span(value.key() + shift(delta.key()))
                }
            }
            Oid::DATE | Oid::TIMESTAMP | Oid::TIMESTAMPTZ => {
                let delta = span(offset)?;
                if delta.key() < 0 {
                    return Err(invalid());
                }
                let midnight;
                let value = if ty == Oid::DATE {
                    midnight = date_midnight(base)?;
                    &midnight
                } else {
                    base
                };
                if delta == Interval::POSITIVE
                    && integer(value)? == if subtract { i64::MAX } else { i64::MIN }
                {
                    Self::Unbounded
                } else {
                    let zone = if ty == Oid::TIMESTAMPTZ { zone } else { None };
                    let shifted = shift_timestamp(value, offset, subtract, zone)?;
                    Self::Instant(integer(&shifted)?, ty == Oid::DATE)
                }
            }
            _ => return Err(Error::TypeMismatch),
        })
    }

    pub fn compare_value(&self, value: &ScalarValue) -> Result<Ordering, Error> {
        Ok(match self {
            Self::Integer(end) => i128::from(integer(value)?).cmp(end),
            Self::Float(end) => {
                let n = value.as_float()?.ok_or(Error::InvalidRow)?;
                n.partial_cmp(end)
                    .unwrap_or_else(|| n.is_nan().cmp(&end.is_nan()))
            }
            Self::Numeric(end) => value.as_decimal()?.ok_or(Error::InvalidRow)?.compare(end),
            Self::Span(end) => span(value)?.key().cmp(end),
            Self::Clock(end, west, zoned) => {
                let (micros, offset) = clock(value, *zoned)?;
                (i128::from(micros), offset).cmp(&(*end, *west))
            }
            Self::Instant(end, date) => {
                let time = if *date {
                    integer(&date_midnight(value)?)?
                } else {
                    integer(value)?
                };
                time.cmp(end)
            }
            Self::Unbounded => {
                let nan = value.as_float().ok().flatten().is_some_and(f64::is_nan)
                    || value
                        .as_decimal()
                        .ok()
                        .flatten()
                        .is_some_and(Decimal::is_nan);
                nan.cmp(&false)
            }
        })
    }
}
