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

use crate::{CollationCoercibility, Expr};
use ::sql_types::SqlType;
use ::sql_types::postgres::{
    builtins::procedure,
    routines::{routine, Cast, NullBehavior, Routine, Volatility},
    Comparison, Oid,
};

#[derive(Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Function {
    Procedure(ProcedureRef),
    /// Literal input, I/O conversion or a type relabel without a pg_cast edge.
    Cast,
    CatalogCast(Cast),
    NullIf(ComparisonOperator),
}

impl From<Routine> for Function {
    fn from(routine: Routine) -> Self {
        Self::Procedure(routine.into())
    }
}

impl Function {
    /// Call-local volatility. Expr::is_immutable also checks argument trees.
    pub fn is_immutable(self) -> bool {
        match self {
            Self::Procedure(function) => function.volatility == Volatility::Immutable,
            Self::CatalogCast(cast) if cast.function != Oid::INVALID => procedure::signature(cast.function)
                .is_some_and(|signature| signature.volatility == Volatility::Immutable),
            Self::NullIf(operator) => operator.is_immutable(),
            Self::CatalogCast(_) | Self::Cast => true,
        }
    }
}

/// An operator and a direct call can refer to the same function. Keep both
/// identities but never persist a Rust implementation tag as catalog data.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(into = "(Oid, Option<Oid>)", try_from = "(Oid, Option<Oid>)")]
pub struct ProcedureRef {
    pub oid: Oid,
    pub operator: Option<Oid>,
    pub null_behavior: NullBehavior,
    pub volatility: Volatility,
}

impl ProcedureRef {
    /// Called on the validated tree, before replacing expressions with slots.
    /// ANY needs the actual input identity, including an unresolved literal.
    pub fn argument_types(self, operands: &[Expr]) -> Box<[SqlType]> {
        let declared = routine(self.oid).filter(|signature| signature.accepts_arity(operands.len()));
        operands.iter().enumerate().map(|(index, operand)| {
            match declared.map(|signature| signature.argument_type(index)) {
                Some(Oid::ANY) | None => operand.argument_type(),
                Some(target) => operand.sql_type().unwrap_or_else(|| target.sql_type()),
            }
        }).collect()
    }
}

/// Binder has already rejected incompatible explicit collations. Prefer an
/// explicit choice, then non-default column collation, then database default.
pub fn input_collation(operands: &[Expr]) -> Option<Oid> {
    let mut selected = None;
    for operand in operands {
        let Some(input) = operand.sql_type() else { continue };
        let collation = input.collation_oid();
        if collation == Oid::INVALID {
            continue;
        }
        if operand.collation_coercibility() == CollationCoercibility::Explicit {
            return Some(collation);
        }
        if selected.is_none() || selected == Some(Oid::DEFAULT_COLLATION) {
            selected = Some(collation);
        }
    }
    selected
}

impl From<Routine> for ProcedureRef {
    fn from(routine: Routine) -> Self {
        Self {
            oid: routine.oid,
            operator: routine.operator,
            null_behavior: routine.null_behavior,
            volatility: routine.volatility,
        }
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
        // Only identities are serialized. The codec additionally validates
        // the declaration and operator link against the caller's snapshot.
        let function = routine(oid)
            .filter(|function| function.executable)
            .ok_or("unknown or unsupported procedure OID")?;
        Ok(Self { operator, ..function.into() })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ComparisonOperator {
    Catalog(ProcedureRef),
    /// Comparisons without a pg_operator entry (including <=>) cannot be stored.
    #[serde(skip)]
    Native(Comparison),
}

/// A range or simple CASE evaluates its subject once. Each comparison can
/// require an independent implicit conversion of that original value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SubjectComparison {
    pub operator: ComparisonOperator,
    pub cast: Option<Cast>,
}

impl From<ComparisonOperator> for SubjectComparison {
    fn from(operator: ComparisonOperator) -> Self {
        Self { operator, cast: None }
    }
}

impl SubjectComparison {
    pub fn is_immutable(self) -> bool {
        self.operator.is_immutable()
            && self.cast.is_none_or(|cast| Function::CatalogCast(cast).is_immutable())
    }
}

impl ComparisonOperator {
    pub fn operation(self) -> Option<Comparison> {
        match self {
            Self::Catalog(procedure) => {
                procedure.operator?;
                procedure::signature(procedure.oid)?.comparison
            }
            Self::Native(operation) => Some(operation),
        }
    }

    pub fn is_immutable(self) -> bool {
        match self {
            Self::Catalog(function) => function.volatility == Volatility::Immutable,
            Self::Native(_) => true,
        }
    }
}
