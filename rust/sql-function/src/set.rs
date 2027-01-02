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

//! A scalar set member can be consumed without materializing a tuple.
use crate::FunctionError;
use values::ScalarValue;

/// Pulling the next member may fail after startup.
pub type SetRows = Box<dyn Iterator<Item = Result<SetRow, FunctionError>> + Send>;

/// Keep scalar outputs inline until a consumer requires an owned tuple.
/// A tuple preserves its full arity, including zero or one column.
pub enum SetRow {
    Scalar(ScalarValue),
    Tuple(Vec<ScalarValue>),
}

impl SetRow {
    #[inline]
    pub fn as_slice(&self) -> &[ScalarValue] {
        match self {
            Self::Scalar(value) => std::slice::from_ref(value),
            Self::Tuple(values) => values,
        }
    }

    pub fn into_values(self) -> Vec<ScalarValue> {
        match self {
            Self::Scalar(value) => vec![value],
            Self::Tuple(values) => values,
        }
    }

    pub fn into_scalar(self) -> Option<ScalarValue> {
        match self {
            Self::Scalar(value) => Some(value),
            Self::Tuple(mut values) if values.len() == 1 => values.pop(),
            Self::Tuple(_) => None,
        }
    }
}

impl From<ScalarValue> for SetRow {
    #[inline]
    fn from(value: ScalarValue) -> Self {
        Self::Scalar(value)
    }
}

impl From<Vec<ScalarValue>> for SetRow {
    #[inline]
    fn from(values: Vec<ScalarValue>) -> Self {
        Self::Tuple(values)
    }
}

/// Adapt an infallible source without first boxing an intermediate iterator.
pub fn set_rows<T: Into<SetRow>>(rows: impl Iterator<Item = T> + Send + 'static) -> SetRows {
    Box::new(rows.map(|row| Ok(row.into())))
}
