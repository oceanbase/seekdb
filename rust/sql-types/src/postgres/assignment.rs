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

//! A typed path from a target column to one assigned value. Indexes
//! and the RHS stay as expressions until the old tuple is available.
use super::{Oid, SqlType};

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub enum AssignmentStep<E> {
    Field {
        slot: usize,
        fields: Vec<SqlType>,
    },
    Element {
        array: Oid,
        index: E,
    },
    Jsonb {
        bounds: Vec<E>,
    },
    Subscripts {
        array: Oid,
        spec: ArraySubscripts,
        bounds: Vec<E>,
    },
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct PartialAssignment<E> {
    pub path: Vec<AssignmentStep<E>>,
    pub target: SqlType,
    pub value: E,
}

/// Only written bounds consume expression slots. Omitted bounds depend on
/// the array at run time and are different from explicit SQL NULLs.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum ArrayAxis {
    Index,
    Slice { lower: bool, upper: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ArraySubscripts {
    axes: [ArrayAxis; super::Array::MAX_DIMENSIONS],
    len: u8,
}

impl ArraySubscripts {
    pub fn new(axes: &[ArrayAxis]) -> Option<Self> {
        let mut result = Self {
            axes: [ArrayAxis::Index; super::Array::MAX_DIMENSIONS],
            len: axes.len() as u8,
        };
        result.axes.get_mut(..axes.len())?.copy_from_slice(axes);
        Some(result)
    }

    pub fn axes(&self) -> &[ArrayAxis] {
        self.axes.get(..self.len as usize).unwrap_or(&[])
    }

    pub fn is_slice(&self) -> bool {
        self.axes()
            .iter()
            .any(|a| matches!(a, ArrayAxis::Slice { .. }))
    }

    pub fn arity(&self) -> usize {
        self.axes()
            .iter()
            .map(|a| match *a {
                ArrayAxis::Index => 1,
                ArrayAxis::Slice { lower, upper } => usize::from(lower) + usize::from(upper),
            })
            .sum()
    }
}
