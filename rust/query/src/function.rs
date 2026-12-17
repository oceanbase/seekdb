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

use ::sql_types::postgres::{
    routines::{routine, Implementation, Routine},
    Comparison, Oid,
};

#[derive(Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Function {
    Procedure(ProcedureRef),
    /// Store the supplied arity even though execution sees all arguments.
    Sql { oid: Oid, supplied: usize },
    Field(usize),
    ArrayElement,
    ArrayMember,
    Record,
    /// Text fields retain their original input, unlike typed ROW arguments.
    RecordLiteral,
    WholeRow(crate::RelationIndex),
    Cast,
    EnumCast(Oid),
    DomainCast(Oid),
    RecordInput(Oid),
    /// Assignment coercion added around a typed expression. Evaluation
    /// retains the conversion, but its destination is implicit in the DDL.
    AssignmentCast,
    /// Early binding through regclassin retains a dependency on the named
    /// relation. A numeric cast with the same result is just a value.
    RegclassLiteral,
    RegprocLiteral,
    NullIf(Comparison),
    TypeOf(Oid),
    MinMax { greatest: bool },
    ArrayConstructor,
    ArrayComparison { procedure: ProcedureRef, all: bool },
}

/// Resolved once at binding or definition load. Only the procedure OID
/// belongs to the stored call, never a copy of its executable body.
#[derive(Clone, PartialEq)]
pub struct SqlFunction {
    pub atomic: bool,
    pub strict: bool,
    pub notices: Vec<FunctionNotice>,
    pub oid: Oid,
    pub args: Vec<sql_types::SqlType>,
    pub defaults: Vec<crate::Expr>,
    pub result: sql_types::SqlType,
    pub returns_set: bool,
    pub volatility: sql_types::postgres::routines::Volatility,
    pub body: FunctionBody,
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum FunctionBody {
    Expression(Box<crate::Expr>),
    /// The PL/pgSQL program in prosrc is parsed and bound at execution.
    Block { result: Oid, outputs: Vec<(String, Oid)> },
}

impl FunctionBody {
    pub fn sql_type(&self) -> Option<sql_types::SqlType> {
        match self {
            Self::Expression(expr) => expr.try_return_type().cloned(),
            Self::Block { result, .. } => result.as_builtin().map(Oid::sql_type),
        }
    }
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FunctionNotice {
    pub parts: Vec<String>,
    pub arguments: Vec<usize>,
}

impl SqlFunction {
    /// Compare SQL types, as for explicit call operands. For example, the
    /// physical representation of a text literal carries a varchar width.
    pub fn valid_defaults(args: &[sql_types::SqlType], defaults: &[crate::Expr]) -> bool {
        defaults.len() <= args.len()
            && defaults.iter().rev().zip(args.iter().rev()).all(|(expr, ty)| {
                expr.sql_type().is_some_and(|actual| actual.oid() == ty.oid())
            })
    }

    pub fn omitted_arguments(&self, supplied: usize) -> Option<&[crate::Expr]> {
        let count = self.args.len().checked_sub(supplied)?;
        self.defaults.get(self.defaults.len().checked_sub(count)?..)
    }

    /// Inline only scalar SQL expressions. Keep a separate evaluation
    /// scope for repeated nontrivial arguments, particularly volatile ones.
    /// The original call remains in the catalog for dependency tracking.
    pub fn inline(&self, args: &[crate::Expr]) -> Option<crate::Expr> {
        use crate::Expr;
        let FunctionBody::Expression(expr) = &self.body else { return None };
        if self.strict || !self.notices.is_empty() || self.returns_set || expr.exceeds_volatility(self.volatility) || self.args.len() != args.len() {
            return None;
        }
        let mut used = vec![false; args.len()];
        let mut valid = true;
        let mut body = expr.as_ref().clone();
        body.substitute_columns(&mut |var, _| {
            let slot = var.catalog_id()?.0.checked_sub(1)? as usize;
            let value = args.get(slot)?;
            if used[slot] && !matches!(value, Expr::Column(_)) {
                valid = false;
                return None;
            }
            used[slot] = true;
            Some(value.clone())
        });
        valid.then_some(body)
    }
}

#[derive(Clone)]
pub enum Candidate {
    Builtin(Routine),
    Sql(std::sync::Arc<SqlFunction>),
}

impl Candidate {
    /// Builtin categories are used for scoring after exact composite OID matching.
    pub fn category_type(&self, i: usize) -> Oid {
        match self {
            Self::Builtin(p) => p.argument(i),
            Self::Sql(p) => p.args[i].builtin().unwrap_or(Oid::RECORD),
        }
    }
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

impl crate::Expr {
    pub fn output_fields(&self) -> Vec<(&str, Oid)> {
        if let Self::Call { function, sql, .. } = self {
            if let Some(Implementation::Session(f)) = function.implementation() {
                return f.output_fields().to_vec();
            }
            if let Some(FunctionBody::Block { outputs, .. }) = sql.as_ref().map(|f| &f.body) {
                return outputs.iter().map(|(name, ty)| (name.as_str(), *ty)).collect();
            }
        }
        Vec::new()
    }

    pub fn contains_set_returning_call(&self) -> bool {
        self.returns_set() || self.any_operand(Self::contains_set_returning_call)
    }

    pub fn returns_set(&self) -> bool {
        matches!(self, Self::Call { sql: Some(f), .. } if f.returns_set)
            || matches!(self, Self::Call { function, .. }
            if matches!(function.implementation(), Some(Implementation::Session(f)) if f.returns_set()))
    }
}

impl Function {
    pub fn implementation(self) -> Option<Implementation> {
        Some(match self {
            Self::MinMax { .. } | Self::ArrayConstructor | Self::ArrayComparison { .. }
            | Self::ArrayElement | Self::ArrayMember | Self::Sql { .. } | Self::Record | Self::RecordLiteral | Self::WholeRow(_) | Self::Field(_) => return None,
            Self::Procedure(p) => p.implementation,
            Self::RecordInput(oid) => Implementation::Session(sql_types::postgres::routines::SessionFunction::RecordInput(oid)),
            Self::DomainCast(oid) => Implementation::Session(sql_types::postgres::routines::SessionFunction::DomainInput(oid)),
            Self::EnumCast(oid) => Implementation::Session(sql_types::postgres::routines::SessionFunction::EnumInput(oid)),
            Self::Cast | Self::AssignmentCast | Self::RegclassLiteral | Self::RegprocLiteral => Implementation::Convert,
            Self::NullIf(op) => Implementation::NullIf(op),
            Self::TypeOf(oid) => Implementation::TypeOfValue(oid),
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
