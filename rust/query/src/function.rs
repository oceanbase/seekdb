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
//! OIDs. Plan construction resolves the kernel once, outside the row loop.

use ::sql_types::postgres::{
    routines::{routine, Cast, Implementation, Routine},
    Comparison, Oid,
};

#[derive(Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Function {
    Procedure(ProcedureRef),
    /// Literal input, I/O conversion or a type relabel without a pg_cast edge.
    Cast,
    CatalogCast(Cast),
    NullIf(ComparisonOperator),
    TypeOf(ProcedureRef, Oid),
    // The binder currently supplies the schema as a session-specific literal.
    #[serde(skip)]
    SessionSchema(ProcedureRef),
}

impl From<Routine> for Function {
    fn from(routine: Routine) -> Self {
        Self::Procedure(routine.into())
    }
}

impl Function {
    pub fn implementation(self) -> Option<Implementation> {
        Some(match self {
            Self::Procedure(procedure) => procedure.implementation()?,
            Self::Cast => Implementation::Convert,
            // Binary-compatible PG types can still differ in local value layout
            // (e.g. signed int4 versus oid). Convert uses both type OIDs.
            Self::CatalogCast(cast) if cast.function == Oid::INVALID => Implementation::Convert,
            Self::CatalogCast(cast) => routine(cast.function)?.implementation,
            Self::SessionSchema(procedure) if procedure.implementation()? == Implementation::CurrentSchema => {
                Implementation::Convert
            }
            Self::NullIf(operator) => Implementation::NullIf(operator.operation()?),
            Self::TypeOf(procedure, oid) if procedure.implementation()? == Implementation::TypeOf => {
                Implementation::TypeOfValue(oid.as_builtin()?)
            }
            _ => return None,
        })
    }
}

/// An operator and a direct call can refer to the same function. Keep both
/// identities but never persist a Rust implementation tag as catalog data.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(into = "(Oid, Option<Oid>)", try_from = "(Oid, Option<Oid>)")]
pub struct ProcedureRef {
    pub oid: Oid,
    pub operator: Option<Oid>,
}

impl ProcedureRef {
    fn implementation(self) -> Option<Implementation> {
        Some(routine(self.oid)?.implementation)
    }
}

impl From<Routine> for ProcedureRef {
    fn from(routine: Routine) -> Self {
        Self { oid: routine.oid, operator: routine.operator }
    }
}

impl From<ProcedureRef> for (Oid, Option<Oid>) {
    fn from(p: ProcedureRef) -> Self {
        (p.oid, p.operator)
    }
}

impl TryFrom<(Oid, Option<Oid>)> for ProcedureRef {
    type Error = &'static str;

    fn try_from((oid, operator): (Oid, Option<Oid>)) -> Result<Self, Self::Error> {
        routine(oid).ok_or("unknown procedure OID")?;
        Ok(Self { oid, operator })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum BoundFunction<T> {
    Catalog(ProcedureRef),
    /// Catalog-free expressions cannot be stored as PostgreSQL definitions.
    #[serde(skip)]
    Native(T),
}

pub type ComparisonOperator = BoundFunction<Comparison>;

impl ComparisonOperator {
    pub fn operation(self) -> Option<Comparison> {
        match self {
            Self::Catalog(procedure) => {
                procedure.operator?;
                let Implementation::Compare(operation) = procedure.implementation()? else {
                    return None;
                };
                Some(operation)
            }
            Self::Native(operation) => Some(operation),
        }
    }
}

impl BoundFunction<super::AggregateFunction> {
    pub fn aggregate(self) -> Option<super::AggregateFunction> {
        match self {
            Self::Catalog(procedure) => Some(match procedure.implementation()? {
                Implementation::Count => super::AggregateFunction::Count,
                Implementation::Sum => super::AggregateFunction::Sum,
                _ => return None,
            }),
            Self::Native(function) => Some(function),
        }
    }
}

impl BoundFunction<super::WindowFunction> {
    pub fn window(self) -> Option<super::WindowFunction> {
        match self {
            Self::Catalog(procedure) => match procedure.implementation()? {
                Implementation::RowNumber => Some(super::WindowFunction::RowNumber),
                _ => None,
            },
            Self::Native(function) => Some(function),
        }
    }
}
