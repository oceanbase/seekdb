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

//! Resolved calls and the contracts between binding, planning and execution.

use super::{
    builtins::procedure,
    Oid,
};

mod registry;
pub use registry::{aggregate_support, implementation, AggregateSupport};

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum Coercion {
    Implicit,
    Assignment,
    Explicit,
}

/// A compatible transition and final kernel selected before execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AggregateImplementation {
    IncrementRows,
    IncrementNonNull,
    DecrementRows,
    DecrementNonNull,
    IntegerSum,
    BigintSum,
}

/// Rebuilt from visible pg_aggregate and pg_proc entries during planning.
/// A valid declaration with no compatible kernel remains non-executable.
#[derive(Debug)]
pub struct AggregateDefinition {
    pub implementation: Option<AggregateImplementation>,
    pub result_type: Oid,
    pub initial_value: Option<i64>,
}

/// A selected pg_cast edge. Zero castfunc denotes a binary coercion.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Cast {
    pub oid: Oid,
    pub source: Oid,
    pub target: Oid,
    pub context: Coercion,
    pub function: Oid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Arithmetic {
    Add,
    Subtract,
    Multiply,
    Divide,
    Modulo,
}

impl Arithmetic {
    pub const fn symbol(self) -> &'static str {
        match self {
            Self::Add => "+",
            Self::Subtract => "-",
            Self::Multiply => "*",
            Self::Divide => "/",
            Self::Modulo => "%",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Implementation {
    Aggregate,
    RowNumber,
    NullIf(super::Comparison),
    Concat,
    ConcatValues,
    CurrentSchema,
    Session(SessionFunction),
    TypeOf,
    TypeOfValue(Oid),
    Charset,
    CollationName,
    Identity,
    Negate,
    Compare(super::Comparison),
    Arithmetic(Arithmetic),
    Round,
    Trunc,
    Ceil,
    Floor,
    SquareRoot,
    Sign,
    Abs,
    Length,
    Octets,
    Substring,
    Lower,
    Upper,
    Convert,
}

/// PostgreSQL routine categories. Only expression-callable kinds have kernels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ProcedureKind {
    Function,
    Aggregate,
    Window,
    Procedure,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Routine {
    pub kind: ProcedureKind,
    /// pg_proc.provariadic, or zero for a fixed-arity signature.
    pub variadic: Oid,
    /// Set by operator lookup, absent for a direct call to the same procedure.
    pub operator: Option<Oid>,
    pub oid: Oid,
    pub args: &'static [Oid],
    pub result: Oid,
    /// Declarations without a kernel still participate in overload resolution.
    pub implementation: Option<Implementation>,
}

impl Routine {
    pub fn accepts_arity(self, count: usize) -> bool {
        count == self.args.len() || (self.expands_variadic() && count > self.args.len())
    }

    /// An operator always takes the arguments declared by pg_operator, even
    /// if the underlying function accepts variadic calls by name.
    pub fn expands_variadic(self) -> bool {
        self.operator.is_none() && self.variadic != Oid::INVALID
    }

    /// Expand the trailing variadic type after checking the call's arity.
    pub fn argument_type(self, index: usize) -> Oid {
        if self.expands_variadic() && index + 1 >= self.args.len() {
            self.variadic
        } else {
            self.args[index]
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionFunction {
    BackendPid,
    CurrentSetting,
    SetConfig,
    IsBlocked,
}

pub fn routine(oid: Oid) -> Option<Routine> {
    let signature = procedure::signature(oid)?;
    let implementation = implementation(oid);
    if implementation.is_none() && aggregate_support(oid).is_some() {
        return None;
    }
    Some(Routine {
        oid,
        kind: signature.kind,
        variadic: signature.variadic,
        operator: None,
        args: signature.args,
        result: signature.result,
        implementation,
    })
}

#[derive(Clone, Copy)]
pub enum CallName<'a> {
    Function(&'a str),
    Operator(&'a str),
}
