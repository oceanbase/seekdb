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

use super::{routines::{NullBehavior, ProcedureKind, ResultNullability, Volatility}, Comparison, Oid};

mod cast;
pub mod procedure;

pub use cast::CASTS;
pub use procedure::{operator, OPERATORS, PROCEDURES};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcedureSignature {
    pub oid: Oid,
    name_start: u16,
    args_start: u16,
    implementation: u16,
    name_len: u8,
    arg_count: u8,
    pub result: Oid,
    pub kind: ProcedureKind,
    pub variadic: Oid,
    pub null_behavior: NullBehavior,
    pub volatility: Volatility,
    pub nullability: ResultNullability,
    pub comparison: Option<Comparison>,
    pub executable: bool,
    pub support_only: bool,
}

impl ProcedureSignature {
    /// Semantics needed by binding or by kernels shared between procedures.
    pub const fn implementation(&self) -> super::routines::Implementation {
        procedure::IMPLEMENTATIONS[self.implementation as usize]
    }

    pub const fn name(&self) -> &'static str {
        let (_, tail) = procedure::NAMES.split_at(self.name_start as usize);
        tail.split_at(self.name_len as usize).0
    }

    pub const fn args(&self) -> &'static [Oid] {
        let (_, tail) = procedure::ARGUMENTS.split_at(self.args_start as usize);
        tail.split_at(self.arg_count as usize).0
    }
}

#[derive(Clone, Copy)]
pub struct OperatorSignature {
    pub oid: Oid,
    pub name: OperatorName,
    pub procedure: &'static ProcedureSignature,
}

/// A comparison also defines the ordering used by index strategies.
#[derive(Clone, Copy)]
pub enum OperatorName {
    Comparison(Comparison),
    #[non_exhaustive]
    Symbol { start: u16, len: u8 },
}

impl OperatorName {
    pub const fn symbol(self) -> &'static str {
        match self {
            Self::Comparison(operation) => operation.symbol(),
            Self::Symbol { start, len } => {
                let (_, suffix) = procedure::SYMBOLS.split_at(start as usize);
                suffix.split_at(len as usize).0
            }
        }
    }
}
