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
    routines::{routine, Cast, Implementation, NullBehavior, Routine, Volatility},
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
    RangeConstructor(Oid),
    /// Assignment coercion added around a typed expression. Evaluation
    /// retains the conversion, but its destination is implicit in the DDL.
    AssignmentCast,
    /// Early binding through regclassin retains a dependency on the named
    /// relation. A numeric cast with the same result is just a value.
    RegclassLiteral,
    RegprocLiteral,
    /// Retain the pg_cast identity for both written and assignment casts.
    /// Only the latter may be omitted from a stored SQL definition.
    CatalogCast { cast: Cast, assignment: bool },
    NullIf(ComparisonOperator),
    MinMax { greatest: bool },
    ArrayConstructor,
    ArrayComparison { procedure: ProcedureRef, all: bool },
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ParallelSafety {
    Safe,
    Restricted,
    Unsafe,
}

/// Resolved once at binding or definition load. Only the procedure OID
/// belongs to the stored call, never a copy of its executable body.
#[derive(Clone, PartialEq)]
pub struct SqlFunction {
    pub plpgsql: bool,
    pub parallel: ParallelSafety,
    pub atomic: bool,
    pub strict: bool,
    pub notices: Vec<FunctionNotice>,
    pub oid: Oid,
    pub args: Vec<sql_types::SqlType>,
    pub variadic: Oid,
    pub polymorphic: sql_types::postgres::polymorphic::PolymorphicTypes,
    pub defaults: Vec<crate::Expr>,
    pub result: sql_types::SqlType,
    pub returns_set: bool,
    pub volatility: sql_types::postgres::routines::Volatility,
    pub body: FunctionBody,
}

#[derive(Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PlOutput {
    pub position: usize,
    pub inout: bool,
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum FunctionBody {
    Expression(Box<crate::Expr>),
    SqlSource(Oid),
    /// The PL/pgSQL program in prosrc is parsed and bound at execution.
    Block {
        result: Oid,
        outputs: Vec<(String, Oid)>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        bindings: Vec<PlOutput>,
    },
}

impl FunctionBody {
    pub fn valid_pl_outputs(&self, args: &[SqlType], returns_set: bool) -> bool {
        let Self::Block { result, outputs, bindings } = self else { return false };
        if !bindings.is_empty() {
            if bindings.len() != outputs.len() || bindings.windows(2).any(|w| w[0].position >= w[1].position) {
                return false;
            }
            let mut out_only = 0;
            for (binding, (_, ty)) in bindings.iter().zip(outputs) {
                let Some(index) = binding.position.checked_sub(out_only) else { return false };
                if binding.inout {
                    if args.get(index).map(SqlType::oid) != Some(*ty) { return false; }
                } else {
                    if index > args.len() { return false; }
                    out_only += 1;
                }
            }
        }
        let valid = |ty: Oid| !ty.pseudo() ||
            (ty.family().is_some() && ty.missing_polymorphic_input(args).is_none());
        match outputs.as_slice() {
            [] => result.missing_polymorphic_input(args).is_none() && (!returns_set || *result != Oid::VOID),
            [(_, ty)] => ty == result && valid(*ty),
            _ => *result == Oid::RECORD && outputs.iter().all(|(_, ty)| valid(*ty)),
        }
    }

    pub fn sql_type(&self) -> Option<sql_types::SqlType> {
        match self {
            Self::Expression(expr) => expr.try_return_type().cloned(),
            Self::SqlSource(result) => result.as_builtin().filter(|ty| !ty.pseudo()).map(Oid::sql_type),
            Self::Block { result, .. } => result.as_builtin().map(Oid::sql_type)
                .or_else(|| sql_types::SqlType::composite(*result)),
        }
    }
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FunctionNotice {
    pub parts: Vec<String>,
    pub arguments: Vec<usize>,
}

impl SqlFunction {
    pub fn specialize<E>(
        &mut self,
        types: sql_types::postgres::polymorphic::PolymorphicTypes,
        mut declaration: impl FnMut(Oid) -> Result<SqlType, E>,
    ) -> Result<(), E> {
        for ty in self.args.iter_mut().chain([&mut self.result]) {
            if ty.oid().family().is_some() {
                *ty = declaration(types.resolve(ty.oid()))?;
            }
        }
        if let FunctionBody::Block { result, outputs, .. } = &mut self.body {
            *result = self.result.oid();
            for (_, oid) in outputs {
                *oid = types.resolve(*oid);
            }
        }
        self.polymorphic = types;
        Ok(())
    }

    /// Expression bodies can run in a standalone evaluator. Source bodies
    /// need the session's language handler and the caller's transaction.
    pub fn routine_call(&self) -> Option<sql_types::postgres::routines::RoutineCall> {
        use sql_types::postgres::routines::{RoutineCall, RoutineLanguage};
        let language = if matches!(self.body, FunctionBody::SqlSource(_)) {
            RoutineLanguage::Sql
        } else if self.uses_block() {
            RoutineLanguage::PlPgSql
        } else {
            return None;
        };
        Some(RoutineCall {
            oid: self.oid,
            language,
            strict: self.strict,
            returns_set: self.returns_set,
            types: self.polymorphic,
        })
    }

    pub fn uses_block(&self) -> bool {
        self.plpgsql && (self.result.builtin().is_some() || matches!(self.body, FunctionBody::Block { .. }))
    }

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
        if self.uses_block() || self.strict || !self.notices.is_empty() || self.returns_set || expr.exceeds_volatility(self.volatility) || self.args.len() != args.len() {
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
            Self::Builtin(p) => p.argument_type(i),
            Self::Sql(p) => p.args[i].builtin().unwrap_or(Oid::RECORD),
        }
    }
}

impl From<Routine> for Function {
    fn from(routine: Routine) -> Self {
        Self::Procedure(routine.into())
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
        self.returns_set() || self.any_child(Self::contains_set_returning_call)
    }

    pub fn returns_set(&self) -> bool {
        matches!(self, Self::Call { sql: Some(f), .. } if f.returns_set)
            || matches!(self, Self::Call { function, .. }
            if matches!(function.implementation(), Some(Implementation::Session(f)) if f.returns_set()))
    }
}

impl Function {
    pub fn implementation(self) -> Option<Implementation> {
        use sql_types::postgres::routines::SessionFunction;
        Some(match self {
            Self::Procedure(p) => routine(p.oid)?.implementation,
            Self::RangeConstructor(oid) => Implementation::Session(SessionFunction::RangeConstructor(oid)),
            Self::RecordInput(oid) => Implementation::Session(SessionFunction::RecordInput(oid)),
            Self::DomainCast(oid) => Implementation::Session(SessionFunction::DomainInput(oid)),
            Self::EnumCast(oid) => Implementation::Session(SessionFunction::EnumInput(oid)),
            _ => return None,
        })
    }

    /// Call-local volatility. SQL bodies are checked on the expression,
    /// which also carries their snapshot-scoped definitions.
    pub(crate) fn volatility(self) -> Volatility {
        match self {
            Self::Procedure(function) | Self::ArrayComparison { procedure: function, .. }
            | Self::NullIf(ComparisonOperator::Catalog(function)) => function.volatility,
            Self::CatalogCast { cast, .. } if cast.function != Oid::INVALID => {
                procedure::signature(cast.function)
                    .map_or(Volatility::Volatile, |signature| signature.volatility)
            }
            Self::RecordInput(_) | Self::DomainCast(_) | Self::EnumCast(_) => Volatility::Stable,
            Self::Sql { .. } => Volatility::Volatile,
            _ => Volatility::Immutable,
        }
    }

    pub fn is_immutable(self) -> bool {
        self.volatility() == Volatility::Immutable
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
    /// Row programs can contain null-safe tests and composite equality
    /// without a pg_operator entry. The codec restricts this representation.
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
            && self.cast.is_none_or(|cast| Function::CatalogCast { cast, assignment: false }.is_immutable())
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
