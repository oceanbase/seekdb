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

//! Immutable declarations shared by catalog bootstrap and signature checks.
//! The database snapshot determines which names and definitions are visible.

use super::{routines::{NullBehavior, ProcedureKind, ResultCollation, ResultNullability, Volatility}, Comparison, Oid};

mod cast;
pub mod procedure;

pub use cast::CASTS;
pub use procedure::{operator, OPERATORS, PROCEDURES};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcedureSignature {
    pub oid: Oid,
    pub name: &'static str,
    pub args: &'static [Oid],
    pub result: Oid,
    pub kind: ProcedureKind,
    pub variadic: Oid,
    pub null_behavior: NullBehavior,
    pub volatility: Volatility,
    pub nullability: ResultNullability,
    pub collation: ResultCollation,
    pub comparison: Option<Comparison>,
    pub executable: bool,
    pub support_only: bool,
}

pub struct OperatorSignature {
    pub oid: Oid,
    pub name: OperatorName,
    pub procedure: &'static ProcedureSignature,
}

/// A comparison also defines the ordering used by index strategies.
#[derive(Clone, Copy)]
pub enum OperatorName {
    Comparison(Comparison),
    Symbol(&'static str),
}

impl OperatorName {
    pub const fn symbol(self) -> &'static str {
        match self {
            Self::Comparison(operation) => operation.symbol(),
            Self::Symbol(symbol) => symbol,
        }
    }
}
