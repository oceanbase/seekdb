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

use std::fmt;

/// PostgreSQL uses scientific notation at different thresholds for
/// single and double precision, with a signed exponent of at least two digits.
pub struct FloatText<T>(pub T);

impl<T: fmt::LowerExp + fmt::Display + Copy + Into<f64>> fmt::Display for FloatText<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value: f64 = self.0.into();
        let limit = if std::mem::size_of::<T>() == 4 {
            1e6
        } else {
            1e15
        };
        if value.is_infinite() {
            f.write_str(if value.is_sign_negative() {
                "-Infinity"
            } else {
                "Infinity"
            })
        } else if value != 0.0 && !value.is_nan() && !(1e-4..limit).contains(&value.abs()) {
            let raw = format!("{:e}", self.0);
            let (mantissa, exponent) = raw.split_once('e').ok_or(fmt::Error)?;
            write!(
                f,
                "{mantissa}e{:+03}",
                exponent.parse::<i32>().map_err(|_| fmt::Error)?
            )
        } else {
            write!(f, "{}", self.0)
        }
    }
}
