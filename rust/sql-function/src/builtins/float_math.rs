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

use super::float::range;
use crate::{FunctionCall, FunctionError};
use sql_error::{Diagnostic, SqlState};
use sql_types::{postgres::builtins::procedure::*, Oid};
use values::{ScalarValue, ScalarValueView};

pub(crate) fn float_math(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let argument = |i| match call.view(i)? {
        ScalarValueView::Float64 { value, .. } => Ok(value),
        _ => Err(FunctionError::TypeMismatch),
    };
    let op = call.info.description.function_oid;
    if op == PI {
        return Ok(ScalarValue::double(std::f64::consts::PI));
    }
    let x = argument(0)?;
    let result = match op {
        _ if x.is_nan() => x,
        DEXP | EXP_FLOAT8 => {
            let n = x.exp();
            if n.is_infinite() && x.is_finite() {
                return Err(range("overflow"));
            }
            if n == 0.0 && x.is_finite() {
                return Err(range("underflow"));
            }
            n
        }
        DLOG1 | LN_FLOAT8 => {
            if x <= 0.0 {
                let message = if x == 0.0 {
                    "cannot take logarithm of zero"
                } else {
                    "cannot take logarithm of a negative number"
                };
                return Err(FunctionError::Function(Box::new(Diagnostic::error(
                    SqlState::INVALID_ARGUMENT_FOR_LOG,
                    message,
                ))));
            }
            x.ln()
        }
        SINH => x.sinh(),
        COSH => x.cosh(),
        TANH => x.tanh(),
        ASINH => math::asinh(x),
        ACOSH if x < 1.0 => return Err(FunctionError::InputOutOfRange),
        ACOSH => math::acosh(x),
        ATANH if x.abs() > 1.0 => return Err(FunctionError::InputOutOfRange),
        ATANH => math::atanh(x),
        ERF => math::erf(x),
        ERFC => math::erfc(x),
        GAMMA | LGAMMA => gamma(x, op == LGAMMA)?,
        ASIND | ACOSD if x.abs() > 1.0 => return Err(FunctionError::InputOutOfRange),
        ASIND | ACOSD => inverse_angle(x, op == ACOSD),
        ATAND => x.atan() / std::f64::consts::FRAC_PI_4 * 45.0,
        ATAN2D => x.atan2(argument(1)?) / std::f64::consts::FRAC_PI_4 * 45.0,
        SIND | COSD | TAND | COTD => degrees(op, x)?,
        _ => return Err(FunctionError::InvalidProgram),
    };
    Ok(ScalarValue::double(result))
}

fn gamma(x: f64, log: bool) -> Result<f64, FunctionError> {
    if x == f64::INFINITY || (log && x == f64::NEG_INFINITY) {
        return Ok(f64::INFINITY);
    }
    if x == f64::NEG_INFINITY || (x <= 0.0 && x.fract() == 0.0) {
        return Err(range("overflow"));
    }
    // Gamma(n + 1/2) = sqrt(pi) * (2n-1)!! / 2^n. Through n=15
    // the odd product fits exactly in a binary64 significand (29!! < 2^53).
    // Keep the residual of sqrt(pi) until the final rounded multiplication.
    if !log && x.fract() == 0.5 && x < 16.0 {
        const ROOT_PI: f64 = 1.772453850905516;
        const RESIDUAL: f64 = -7.666586499825799e-17;
        let coefficient = (0..x as i32).fold(1.0, |c, i| c * (f64::from(i) + 0.5));
        return Ok(ROOT_PI.mul_add(coefficient, RESIDUAL * coefficient));
    }
    let result = if log {
        math::lgamma(x)
    } else {
        math::tgamma(x)
    };
    if !result.is_finite() {
        Err(range("overflow"))
    } else if !log && result == 0.0 {
        Err(range("underflow"))
    } else {
        Ok(result)
    }
}

// Reduce to the part of each inverse function away from the singular
// endpoint, and scale by the same library's value at one half.
fn inverse_angle(x: f64, cosine: bool) -> f64 {
    let a = x.abs();
    let (sin, cos) = if a <= 0.5 {
        let angle = a.asin() / 0.5f64.asin() * 30.0;
        (angle, 90.0 - angle)
    } else {
        let angle = a.acos() / 0.5f64.acos() * 60.0;
        (90.0 - angle, angle)
    };
    if cosine {
        if x < 0.0 {
            90.0 + sin
        } else {
            cos
        }
    } else {
        sin.copysign(x)
    }
}

// Normalizing by the 30 and 60 degree values gives an exact half and
// keeps small angles accurate near the axes.
fn quadrant(x: f64) -> (f64, f64) {
    let sin = |a: f64| a.to_radians().sin() / 30f64.to_radians().sin() / 2.0;
    let cos = |a: f64| 1.0 - (1.0 - a.to_radians().cos()) / (1.0 - 60f64.to_radians().cos()) / 2.0;
    let s = if x <= 30.0 { sin(x) } else { cos(90.0 - x) };
    let c = if x <= 60.0 { cos(x) } else { sin(90.0 - x) };
    (s, c)
}

fn degrees(op: Oid, value: f64) -> Result<f64, FunctionError> {
    if value.is_infinite() {
        return Err(FunctionError::InputOutOfRange);
    }
    let mut x = value % 360.0;
    let (mut s, mut c) = (1.0, 1.0);
    if x < 0.0 {
        x = -x;
        s = -s;
    }
    if x > 180.0 {
        x = 360.0 - x;
        s = -s;
    }
    if x > 90.0 {
        x = 180.0 - x;
        c = -c;
    }
    let (sin, cos) = quadrant(x);
    let result = match op {
        SIND => return Ok(s * sin),
        COSD => return Ok(c * cos),
        TAND => {
            let (a, b) = quadrant(45.0);
            s * c * (sin / cos) / (a / b)
        }
        COTD => {
            let (a, b) = quadrant(45.0);
            s * c * (cos / sin) / (b / a)
        }
        _ => return Err(FunctionError::InvalidProgram),
    };
    Ok(if result == 0.0 { 0.0 } else { result })
}
