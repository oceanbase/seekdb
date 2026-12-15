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

//! The catalog selects the procedure. A stored call retains the selected
//! OIDs, while code generation uses an already resolved implementation.

use sql_types::postgres::{
    routines::{routine, Implementation, Routine},
    Builtin, Comparison, Oid,
};

#[derive(Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Function {
    Procedure(ProcedureRef),
    Cast,
    NullIf(Comparison),
    TypeOf(Oid),
    // The binder currently supplies the schema as a session-specific literal.
    #[serde(skip)]
    SessionSchema,
}

impl From<Routine> for Function {
    fn from(proc: Routine) -> Self {
        Self::Procedure(ProcedureRef {
            oid: proc.oid,
            operator: proc.operator,
            implementation: proc.implementation,
        })
    }
}

impl Function {
    pub fn implementation(self) -> Option<Implementation> {
        Some(match self {
            Self::Procedure(p) => p.implementation,
            Self::Cast | Self::SessionSchema => Implementation::Convert,
            Self::NullIf(op) => Implementation::NullIf(op),
            Self::TypeOf(ty) => Implementation::TypeOfValue(Builtin::from_oid(ty)?),
        })
    }
}

/// Only OIDs are stored. Resolve the implementation once on load.
#[derive(Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(into = "(Oid, Option<Oid>)", try_from = "(Oid, Option<Oid>)")]
pub struct ProcedureRef {
    pub oid: Oid,
    pub operator: Option<Oid>,
    implementation: Implementation,
}

impl From<ProcedureRef> for (Oid, Option<Oid>) {
    fn from(p: ProcedureRef) -> Self {
        (p.oid, p.operator)
    }
}

impl TryFrom<(Oid, Option<Oid>)> for ProcedureRef {
    type Error = &'static str;

    fn try_from((oid, operator): (Oid, Option<Oid>)) -> Result<Self, Self::Error> {
        let proc = routine(oid).ok_or("unknown procedure OID")?;
        Ok(Self {
            oid,
            operator,
            implementation: proc.implementation,
        })
    }
}
