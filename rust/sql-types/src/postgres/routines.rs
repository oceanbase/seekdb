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

use super::{builtins::procedure, Comparison, Oid};

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum Coercion {
    Implicit,
    Assignment,
    Explicit,
}

/// Rebuilt from visible pg_aggregate and pg_proc entries during planning.
/// State layout and executable support are checked by sql-function.
#[derive(Debug)]
pub struct AggregateDefinition {
    pub transition: Oid,
    pub transition_strict: bool,
    pub final_function: Oid,
    pub state_type: Oid,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NullBehavior {
    Strict,
    CalledOnNullInput,
}

impl NullBehavior {
    pub fn is_strict(self) -> bool {
        self == Self::Strict
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Volatility {
    Immutable,
    Stable,
    Volatile,
}

/// A result guarantee is independent of whether SQL NULL arguments cause
/// the function body to be skipped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResultNullability {
    Never,
    Propagate,
    Always,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResultCollation {
    FromArguments,
    Default,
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
    pub executable: bool,
    pub null_behavior: NullBehavior,
    pub volatility: Volatility,
    pub nullability: ResultNullability,
    pub collation: ResultCollation,
    pub comparison: Option<Comparison>,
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

/// SQL-callable declarations, including unimplemented overloads. Internal
/// support signatures are reached through pg_aggregate instead.
pub fn routine(oid: Oid) -> Option<Routine> {
    let signature = procedure::signature(oid)?;
    if signature.support_only {
        return None;
    }
    Some(Routine {
        oid,
        kind: signature.kind,
        variadic: signature.variadic,
        operator: None,
        args: signature.args,
        result: signature.result,
        executable: signature.executable,
        null_behavior: signature.null_behavior,
        volatility: signature.volatility,
        nullability: signature.nullability,
        collation: signature.collation,
        comparison: signature.comparison,
    })
}

#[derive(Clone, Copy)]
pub enum CallName<'a> {
    Function(&'a str),
    Operator(&'a str),
}
