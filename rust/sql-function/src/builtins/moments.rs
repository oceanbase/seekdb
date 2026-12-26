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

//! Youngs-Cramer centered sums for scalar samples and paired observations.
//! PG exposes the same states through the float8[] transition functions.
use super::cast::{postgres_text, text};
use crate::{FunctionCall, FunctionError as Error};
use sql_types::{
    postgres::{builtins::procedure::*, routines::AggregateDefinition, Array},
    Oid,
};
use values::ScalarValue;

#[derive(Clone, Debug, Default)]
pub struct Moments {
    n: f64,
    sx: f64,
    xx: f64,
    sy: f64,
    yy: f64,
    xy: f64,
    // Keep equal inputs exact, even if their floating sum has drifted.
    common_x: f64,
    common_y: f64,
}

fn overflow() -> Error {
    Error::Function(Box::new(sql_error::Diagnostic::error(
        sql_error::SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
        "value out of range: overflow",
    )))
}

fn number(value: &ScalarValue) -> Result<f64, Error> {
    value.as_float()?.ok_or(Error::InvalidRow)
}

impl Moments {
    fn read(input: &str, paired: bool) -> Option<Self> {
        let a = Array::parse(input, Oid::FLOAT8_ARRAY)?;
        if a.dimensions.len() != 1 || a.elements.len() != if paired { 8 } else { 3 } {
            return None;
        }
        let mut v = [0.; 8];
        for (slot, e) in v.iter_mut().zip(a.elements) {
            *slot = e?.parse().ok()?;
        }
        let [n, sx, xx, sy, yy, xy, common_x, common_y] = v;
        Some(Self {
            n,
            sx,
            xx,
            sy,
            yy,
            xy,
            common_x,
            common_y,
        })
    }

    pub(super) fn combine_array(&mut self, value: &ScalarValue, paired: bool) -> Result<(), Error> {
        let bytes = value.as_bytes()?.ok_or(Error::InvalidRow)?;
        let text = charset::decode_utf8(bytes).map_err(|_| Error::InvalidRow)?;
        self.combine(Self::read(text, paired).ok_or(Error::InvalidRow)?, paired)
    }

    pub(super) fn output(self, paired: bool) -> Result<ScalarValue, Error> {
        let values = [
            self.n,
            self.sx,
            self.xx,
            self.sy,
            self.yy,
            self.xy,
            self.common_x,
            self.common_y,
        ];
        let list = values[..if paired { 8 } else { 3 }]
            .iter()
            .map(|v| postgres_text(&ScalarValue::double(*v), Oid::FLOAT8))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(text(format!("{{{}}}", list.join(","))))
    }

    pub(super) fn prepare(d: &AggregateDefinition, nargs: usize) -> Option<Self> {
        let paired = match d.transition {
            FLOAT8_ACCUM | FLOAT4_ACCUM if nargs == 1 => false,
            FLOAT8_REGR_ACCUM if nargs == 2 => true,
            _ => return None,
        };
        if d.state_type != Oid::FLOAT8_ARRAY || !d.transition_strict || d.result_type != Oid::FLOAT8
        {
            return None;
        }
        let valid = if paired {
            matches!(
                d.final_function,
                FLOAT8_REGR_SXX
                    | FLOAT8_REGR_SYY
                    | FLOAT8_REGR_SXY
                    | FLOAT8_REGR_AVGX
                    | FLOAT8_REGR_AVGY
                    | FLOAT8_REGR_R2
                    | FLOAT8_REGR_INTERCEPT
                    | FLOAT8_REGR_SLOPE
                    | FLOAT8_CORR
                    | FLOAT8_COVAR_POP
                    | FLOAT8_COVAR_SAMP
            )
        } else {
            matches!(
                d.final_function,
                FLOAT8_AVG
                    | FLOAT8_VAR_POP
                    | FLOAT8_VAR_SAMP
                    | FLOAT8_STDDEV_POP
                    | FLOAT8_STDDEV_SAMP
            )
        };
        if !valid {
            return None;
        }
        Self::read(d.initial_value.as_deref()?, paired)
    }

    pub(super) fn advance(
        &mut self,
        first: &ScalarValue,
        second: Option<&ScalarValue>,
    ) -> Result<(), Error> {
        let first = number(first)?;
        let Some(second) = second else {
            let n = self.n;
            let old = self.sx;
            self.n += 1.;
            self.sx += first;
            if n > 0. {
                let delta = first * self.n - self.sx;
                self.xx += delta * delta / (self.n * n);
                if self.sx.is_infinite() || self.xx.is_infinite() {
                    if !old.is_infinite() && !first.is_infinite() {
                        return Err(overflow());
                    }
                    self.xx = f64::NAN;
                }
            } else if !first.is_finite() {
                self.xx = f64::NAN;
            }
            return Ok(());
        };
        let (x, y) = (number(second)?, first);
        let (old_x, old_y) = (self.sx, self.sy);
        let n = self.n;
        self.n += 1.;
        self.sx += x;
        self.sy += y;
        if n == 0. {
            self.common_x = x;
            self.common_y = y;
            if !x.is_finite() {
                self.xx = f64::NAN;
                self.xy = f64::NAN;
            }
            if !y.is_finite() {
                self.yy = f64::NAN;
                self.xy = f64::NAN;
            }
            return Ok(());
        }
        if x != self.common_x {
            self.common_x = f64::NAN;
        }
        if y != self.common_y {
            self.common_y = f64::NAN;
        }
        let dx = x * self.n - self.sx;
        let dy = y * self.n - self.sy;
        let scale = 1. / (n * self.n);
        if self.common_x.is_nan() {
            self.xx += dx * dx * scale;
        }
        if self.common_y.is_nan() {
            self.yy += dy * dy * scale;
        }
        if self.common_x.is_nan() && self.common_y.is_nan() {
            self.xy += dx * dy * scale;
        } else if !x.is_finite() || !y.is_finite() {
            self.xy = f64::NAN;
        }
        self.check(
            old_x.is_infinite() || x.is_infinite(),
            old_y.is_infinite() || y.is_infinite(),
        )
    }

    fn check(&mut self, inf_x: bool, inf_y: bool) -> Result<(), Error> {
        if (!inf_x && (self.sx.is_infinite() || self.xx.is_infinite()))
            || (!inf_y && (self.sy.is_infinite() || self.yy.is_infinite()))
            || (!inf_x && !inf_y && self.xy.is_infinite())
        {
            return Err(overflow());
        }
        for value in [&mut self.xx, &mut self.yy, &mut self.xy] {
            if value.is_infinite() {
                *value = f64::NAN;
            }
        }
        Ok(())
    }

    fn combine(&mut self, b: Self, paired: bool) -> Result<(), Error> {
        if self.n == 0. {
            *self = b;
            return Ok(());
        }
        if b.n == 0. {
            return Ok(());
        }
        let dx = self.sx / self.n - b.sx / b.n;
        let dy = self.sy / self.n - b.sy / b.n;
        let inf_x = self.sx.is_infinite() || b.sx.is_infinite();
        let inf_y = self.sy.is_infinite() || b.sy.is_infinite();
        let product = self.n * b.n;
        self.n += b.n;
        self.sx += b.sx;
        let inf_xx = self.xx.is_infinite() || b.xx.is_infinite();
        self.xx += b.xx;
        if !paired {
            self.xx += product * dx * dx / self.n;
            if self.sx.is_infinite() && !inf_x || self.xx.is_infinite() && !inf_xx {
                return Err(overflow());
            }
            return Ok(());
        }
        self.sy += b.sy;
        self.yy += b.yy;
        self.xy += b.xy;
        if self.common_x != b.common_x {
            self.common_x = f64::NAN;
        }
        if self.common_y != b.common_y {
            self.common_y = f64::NAN;
        }
        if self.common_x.is_nan() {
            self.xx += product * dx * dx / self.n;
        }
        if self.common_y.is_nan() {
            self.yy += product * dy * dy / self.n;
        }
        if self.common_x.is_nan() && self.common_y.is_nan() {
            self.xy += product * dx * dy / self.n;
        } else if !self.sx.is_finite() || !self.sy.is_finite() {
            self.xy = f64::NAN;
        }
        self.check(inf_x, inf_y)?;
        Ok(())
    }

    pub(super) fn finish(&self, oid: Oid) -> Result<ScalarValue, Error> {
        let Self {
            n,
            sx,
            xx,
            sy,
            yy,
            xy,
            common_x,
            common_y,
        } = *self;
        let sample = matches!(
            oid,
            FLOAT8_STDDEV_SAMP | FLOAT8_VAR_SAMP | FLOAT8_COVAR_SAMP
        );
        if n < if sample { 2. } else { 1. } {
            return Ok(ScalarValue::NULL);
        }
        let divisor = if sample { n - 1. } else { n };
        let v = match oid {
            FLOAT8_AVG => sx / n,
            FLOAT8_STDDEV_SAMP | FLOAT8_STDDEV_POP => (xx / divisor).sqrt(),
            FLOAT8_VAR_SAMP | FLOAT8_VAR_POP => xx / divisor,
            FLOAT8_REGR_SXX => xx,
            FLOAT8_REGR_SYY => yy,
            FLOAT8_REGR_SXY => xy,
            FLOAT8_REGR_AVGX => {
                if common_x.is_nan() {
                    sx / n
                } else {
                    common_x
                }
            }
            FLOAT8_REGR_AVGY => {
                if common_y.is_nan() {
                    sy / n
                } else {
                    common_y
                }
            }
            FLOAT8_COVAR_SAMP | FLOAT8_COVAR_POP => xy / divisor,
            FLOAT8_CORR | FLOAT8_REGR_R2 | FLOAT8_REGR_SLOPE | FLOAT8_REGR_INTERCEPT
                if xx == 0. =>
            {
                return Ok(ScalarValue::NULL)
            }
            FLOAT8_REGR_SLOPE => xy / xx,
            FLOAT8_REGR_INTERCEPT => {
                let mut dy = sx * xy / xx;
                if (dy == 0. || dy.is_infinite())
                    && sx.is_finite()
                    && xy.is_finite()
                    && xx.is_finite()
                {
                    dy = sx * (xy / xx);
                }
                (sy - dy) / n
            }
            FLOAT8_CORR if yy == 0. => return Ok(ScalarValue::NULL),
            FLOAT8_REGR_R2 if yy == 0. => 1.,
            FLOAT8_CORR | FLOAT8_REGR_R2 => {
                let product = xx * yy;
                let scaled = product == 0. || product.is_infinite();
                if oid == FLOAT8_CORR {
                    let denominator = if scaled {
                        xx.sqrt() * yy.sqrt()
                    } else {
                        product.sqrt()
                    };
                    (xy / denominator).clamp(-1., 1.)
                } else {
                    let numerator = xy * xy;
                    let r = if scaled || numerator == 0. || numerator.is_infinite() {
                        let root = xy / (xx.sqrt() * yy.sqrt());
                        root * root
                    } else {
                        numerator / product
                    };
                    if r > 1. {
                        1.
                    } else {
                        r
                    }
                }
            }
            _ => return Err(Error::InvalidRow),
        };
        Ok(ScalarValue::double(v))
    }
}

pub(crate) fn statistics(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let oid = call.info.description.function_oid;
    if oid == ANY_VALUE_TRANSFN {
        return Ok(call.value(0)?.clone());
    }
    if oid == INT8INC_FLOAT8_FLOAT8 {
        return Ok(ScalarValue::bigint(
            call.value(0)?
                .as_i64()?
                .ok_or(Error::InvalidRow)?
                .checked_add(1)
                .ok_or(Error::IntegerDomainOutOfRange)?,
        ));
    }
    let paired = !matches!(
        oid,
        FLOAT8_ACCUM
            | FLOAT4_ACCUM
            | FLOAT8_COMBINE
            | FLOAT8_AVG
            | FLOAT8_STDDEV_POP
            | FLOAT8_STDDEV_SAMP
            | FLOAT8_VAR_POP
            | FLOAT8_VAR_SAMP
    );
    let read = |i| {
        Moments::read(&call.text(i)?, paired).ok_or_else(|| {
            Error::Function(Box::new(sql_error::Diagnostic::error(
                sql_error::SqlState::DATA_EXCEPTION,
                format!(
                    "{}: expected {}-element float8 array",
                    sql_types::postgres::builtins::procedure::signature(oid)
                        .unwrap()
                        .name(),
                    if paired { 8 } else { 3 }
                ),
            )))
        })
    };
    let mut s = read(0)?;
    match oid {
        FLOAT8_COMBINE | FLOAT8_REGR_COMBINE => s.combine(read(1)?, paired)?,
        FLOAT8_ACCUM | FLOAT4_ACCUM => s.advance(call.value(1)?, None)?,
        FLOAT8_REGR_ACCUM => s.advance(call.value(1)?, Some(call.value(2)?))?,
        _ => return s.finish(oid),
    }
    s.output(paired)
}
