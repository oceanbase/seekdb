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
    builtins::{procedure, ProcedureSignature, PROCEDURES},
    Oid,
};

mod registry;
pub use registry::{aggregate_support, implementation, AggregateSupport, SESSION_PROCEDURES};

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

pub struct SessionProcedure {
    pub signature: &'static ProcedureSignature,
    pub function: SessionFunction,
}

pub fn routine(oid: Oid) -> Option<Routine> {
    let signature = procedure::signature(oid)?;
    let implementation = implementation(oid);
    if implementation.is_none() && is_special_procedure(oid) {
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

pub fn is_special_procedure(oid: Oid) -> bool {
    aggregate_support(oid).is_some() || SESSION_PROCEDURES.iter().any(|p| p.signature.oid == oid)
}

/// regproc output is qualified for overloaded PostgreSQL names. A numeric
/// OID remains printable even when there is no corresponding pg_proc row.
pub fn procedure_label(oid: Oid) -> std::borrow::Cow<'static, str> {
    use std::borrow::Cow::{Borrowed, Owned};
    if oid == Oid::INVALID {
        return Borrowed("-");
    }
    let Some(signature) = procedure::signature(oid) else {
        return Owned(oid.to_string());
    };
    let name = signature.name;
    match name {
        "current_schema" => Borrowed("\"current_schema\""),
        "char" | "varchar" | "numeric" | "substring" => Owned(format!("pg_catalog.\"{name}\"")),
        // PostgreSQL also declares overloads on types outside the local seed.
        "bool" | "lower" | "upper" => Owned(format!("pg_catalog.{name}")),
        _ if PROCEDURES
            .iter()
            .filter(|p| p.name == name)
            .nth(1)
            .is_some() =>
        {
            Owned(format!("pg_catalog.{name}"))
        }
        _ => Borrowed(name),
    }
}

#[derive(Clone, Copy)]
pub enum CallName<'a> {
    Function(&'a str),
    Operator(&'a str),
}
