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
    routines::{routine, Cast, Coercion, Implementation, NullBehavior, Routine, Volatility},
    Comparison, Oid,
};

#[derive(Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Function {
    /// Statement-local membership check introduced after catalog binding.
    #[serde(skip)]
    ViewPredicate(Oid),
    Procedure(ProcedureRef),
    /// Store the supplied arity even though execution sees all arguments.
    Sql {
        oid: Oid,
        supplied: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        operator: Option<Oid>,
    },
    Field(usize),
    ArrayElement,
    ArraySubscript(sql_types::postgres::ArraySubscripts),
    ArrayMember,
    Record,
    Range,
    /// Text fields retain their original input, unlike typed ROW arguments.
    RecordLiteral,
    /// Relation slot and number of enclosing scopes to cross.
    WholeRow(crate::RelationIndex, usize),
    /// Evaluate a virtual value only for a present outer-join input row.
    NullExtend,
    Cast,
    EnumCast(Oid),
    // Positions belong to the submitting statement, never to stored expressions.
    DomainCast(Oid, #[serde(skip)] Option<usize>),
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
    CatalogCast { cast: Cast, context: Coercion },
    NullIf(ComparisonOperator),
    MinMax { greatest: bool },
    ArrayConstructor,
    ArrayComparison { procedure: ProcedureRef, all: bool },
    /// The row is followed by its optional formatting flag and field names.
    JsonRecord { pretty: bool },
    JsonArray { absent: bool, returning: Oid },
    /// FROM unnest(a, b, ...) pairs independently typed arrays by position.
    UnnestArrays,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ParallelSafety {
    Safe,
    Restricted,
    Unsafe,
}

/// The caller needs no right on the functions in a SECURITY DEFINER body,
/// but the owner does. A session checks them on entry. An evaluator without
/// a session can only apply the decision made when the function was loaded.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum OwnerRights {
    /// The body calls no function, or only a session can run it.
    #[default]
    Unneeded,
    Granted,
    /// The object type and name of the first function without EXECUTE.
    Denied(&'static str, String),
}

/// Resolved once at binding or definition load. Only the procedure OID
/// belongs to the stored call, never a copy of its executable body.
#[derive(Clone, PartialEq)]
pub struct SqlFunction {
    pub language: sql_types::postgres::routines::RoutineLanguage,
    pub parallel: ParallelSafety,
    pub cost: f32,
    pub leakproof: bool,
    /// Name reported when the function cannot run where it is called.
    pub name: String,
    /// Runs as its owner. Only a session can establish that identity.
    pub definer: bool,
    /// The owner's rights on the functions in a SECURITY DEFINER body that
    /// can run without a session. The catalog snapshot decides them.
    pub owner_rights: OwnerRights,
    pub atomic: bool,
    pub strict: bool,
    pub assertions: Vec<FunctionAssertion>,
    pub notices: Vec<FunctionNotice>,
    pub oid: Oid,
    pub args: Vec<sql_types::SqlType>,
    pub variadic: Oid,
    pub polymorphic: sql_types::postgres::polymorphic::PolymorphicTypes,
    pub defaults: Vec<crate::Expr>,
    pub result: sql_types::SqlType,
    /// Snapshot layout for a named composite returned as one scalar.
    /// Only a range function exposes these attributes as columns.
    pub result_fields: Vec<(String, SqlType)>,
    pub output_name: Option<String>,
    pub returns_set: bool,
    pub volatility: sql_types::postgres::routines::Volatility,
    pub body: FunctionBody,
}

pub use sql_types::postgres::routines::{FunctionNotice, OutputBinding as PlOutput};

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum FunctionBody {
    /// Validated internal window entry point and declared argument names.
    Window { implementation: Oid, names: Vec<String> },
    Expression(Box<crate::Expr>),
    /// Rebind prosrc on invocation. The live result layout follows the
    /// named composite and is reconstructed from the caller's snapshot.
    SqlQuery {
        result: Oid,
        // Anonymous RECORD has no relation from which to reconstruct OUT columns.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        outputs: Vec<(String, Oid)>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        updates: Vec<AtomicUpdate>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        select: Option<AtomicSelect>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        insert: Option<Box<AtomicInsert>>,
    },
    Wasm { result: Oid, library: String, digest: [u8; 32] },
    /// The PL/pgSQL program in prosrc is parsed and bound at execution.
    Block {
        result: Oid,
        outputs: Vec<(String, Oid)>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        bindings: Vec<PlOutput>,
    },
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AtomicInsert {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub select: Option<AtomicSelect>,
    pub relation: Oid,
    pub columns: Vec<i16>,
    pub rows: Vec<Vec<Expr>>,
    pub slots: Vec<usize>,
}

/// A bound SQL-standard SELECT with its argument mapping.
#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AtomicSelect {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preceding: Vec<AtomicSelect>,
    pub returns: bool,
    pub query: String,
    /// The parser numbers occurrences of named parameters, not arguments.
    pub slots: Vec<usize>,
}

/// The encoded query stores SET values before RETURNING entries, with
/// the target as its first range. SET destinations retain pg_attribute
/// numbers, independent of physical slots and column renames.
#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AtomicUpdate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_insert_start: Option<usize>,
    pub cte: Option<String>,
    pub columns: Vec<i16>,
    pub aliases: Vec<(bool, String)>,
    pub query: String,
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
            Self::Window {implementation,..} => sql_types::postgres::routines::routine(*implementation)
                .map(|r|r.result.sql_type()),
            Self::Expression(expr) => expr.try_return_type().cloned(),
            Self::Wasm { result, .. } => result.as_builtin().map(Oid::sql_type),
            Self::SqlQuery { result, .. } | Self::Block { result, .. } => result.as_builtin().map(Oid::sql_type).or_else(|| SqlType::composite(*result)),
        }
    }
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FunctionAssertion {
    pub condition: crate::Expr,
    pub message: Option<crate::Expr>,
}

impl SqlFunction {
    pub fn signature_types(&self) -> impl Iterator<Item = Oid> + '_ {
        let outputs = match &self.body {
            FunctionBody::Block { outputs, .. } | FunctionBody::SqlQuery { outputs, .. } => outputs.as_slice(),
            _ => &[],
        };
        self.args.iter().map(SqlType::oid).chain([self.result.oid()])
            .chain(outputs.iter().map(|(_, oid)| *oid))
    }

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
        if let FunctionBody::Block {
            result, outputs, ..
        }
        | FunctionBody::SqlQuery {
            result, outputs, ..
        } = &mut self.body
        {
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
    /// A SECURITY DEFINER body also needs the session to become its owner.
    pub fn routine_call(&self) -> Option<sql_types::postgres::routines::RoutineCall> {
        use sql_types::postgres::routines::RoutineCall;
        let session = match self.body {
            FunctionBody::Expression(_) => self.definer || self.uses_block(),
            FunctionBody::SqlQuery { .. } | FunctionBody::Block { .. } => true,
            FunctionBody::Window { .. } | FunctionBody::Wasm { .. } => false,
        };
        if !session { return None; }
        Some(RoutineCall {
            oid: self.oid,
            language: self.language,
            strict: self.strict,
            returns_set: self.returns_set,
            types: self.polymorphic,
        })
    }

    pub fn uses_block(&self) -> bool {
        self.language.is_procedural() && (self.result.builtin().is_some() || matches!(self.body, FunctionBody::Block { .. }))
    }

    /// Index keys and row constraints are evaluated without a session, so
    /// they cannot switch roles. A SECURITY DEFINER body qualifies only if
    /// no effective user could make its result differ.
    pub fn standalone_body(&self) -> Option<&crate::Expr> {
        let FunctionBody::Expression(body) = &self.body else { return None };
        let messages = self.assertions.iter().filter_map(|check| check.message.as_ref());
        let independent = || {
            std::iter::once(body.as_ref()).chain(self.assertions.iter().map(|check| &check.condition))
                .chain(messages).all(crate::Expr::ignores_role)
        };
        (!self.definer || independent()).then_some(body)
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
    /// A SECURITY DEFINER body never becomes part of the caller's query.
    pub fn inline(&self, args: &[crate::Expr]) -> Option<crate::Expr> {
        use crate::Expr;
        if self.definer { return None; }
        let FunctionBody::Expression(expr) = &self.body else { return None };
        // A direct parameter return has no failing operation inside the
        // function. Other PL bodies must retain their RETURN error frame.
        if self.language.is_procedural() && !(args.len() == 1 && matches!(expr.as_ref(), Expr::Column(_))) {
            return None;
        }
        if !self.assertions.is_empty() || self.strict || !self.notices.is_empty() || self.returns_set
            || expr.exceeds_volatility(self.volatility) || self.args.len() != args.len()
        {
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

    /// Extract text equality keys from an inlineable binary SQL operator.
    /// The second column belongs to a different query level even when
    /// both range tables happen to use the same relation and column IDs.
    pub fn text_probe_keys(&self, left: &Expr, right: &Expr) -> Option<Vec<(Expr, bool)>> {
        use crate::{ColumnRef, ComparisonOperator, LogicalOperator, Predicate};
        let Expr::Column(ColumnRef::Column(outer)) = left else { return None };
        let Expr::Column(ColumnRef::Column(inner)) = right else { return None };
        if inner.column_type.sql_type.oid() != Oid::TEXT { return None; }
        let mut inner = inner.clone();
        inner.relation = crate::RelationIndex(outer.relation.0.checked_add(1)?);
        let inner = Expr::Column(ColumnRef::Column(inner));
        let expr = self.inline(&[left.clone(), inner.clone()])?;
        fn collect(expr: &Expr, inner: &Expr, keys: &mut Vec<(Expr, bool)>) -> Option<()> {
            let Expr::Predicate(predicate) = expr else { return None };
            match &**predicate {
                Predicate::Logical { operator: LogicalOperator::And, operands } => {
                    for operand in operands { collect(operand, inner, keys)?; }
                }
                Predicate::Compare { operator: ComparisonOperator::Catalog(op), left, right, .. }
                    if op.oid == procedure::TEXTEQ => {
                    let (key, reversed) = if right == inner { (left, false) }
                        else if left == inner { (right, true) } else { return None };
                    fn uses(e: &Expr, inner: &Expr) -> bool {
                        e == inner || e.any_child(|child| uses(child, inner))
                    }
                    if uses(key, inner) || key.exceeds_volatility(Volatility::Immutable) {
                        return None;
                    }
                    keys.push((key.clone(), reversed));
                }
                _ => return None,
            }
            Some(())
        }
        let mut keys = Vec::new();
        collect(&expr, &inner, &mut keys)?;
        (!keys.is_empty()).then_some(keys)
    }

}

#[derive(Clone)]
pub enum Candidate {
    Builtin(Routine),
    Aggregate { function: ProcedureRef, inputs: Vec<SqlType>, result: SqlType, variadic: Oid },
    Sql(std::sync::Arc<SqlFunction>),
}

impl Candidate {
    /// Builtin categories are used for scoring after exact composite OID matching.
    pub fn category_type(&self, i: usize) -> Oid {
        match self {
            Self::Builtin(p) => p.argument_type(i),
            Self::Aggregate { inputs, .. } => inputs[i].base_type().builtin().unwrap_or(Oid::RECORD),
            Self::Sql(p) => p.args[i].base_type().builtin().unwrap_or(Oid::RECORD),
        }
    }
}

impl From<Routine> for Function {
    fn from(routine: Routine) -> Self {
        Self::Procedure(routine.into())
    }
}

impl crate::Expr {
    pub fn scan_record_fields(&self) -> Option<&[(String, SqlType)]> {
        if let Self::Call { sql: Some(def), .. } = self {
            if !def.result_fields.is_empty() { return Some(&def.result_fields); }
        }
        self.try_return_type()?.record_fields()
    }

    pub fn output_fields(&self) -> Vec<(&str, Oid)> {
        if let Self::Coalesce { return_type, .. } = self {
            if let Some(fields) = return_type.record_fields() {
                return fields
                    .iter()
                    .map(|(name, ty)| (name.as_str(), ty.oid()))
                    .collect();
            }
        }
        if let Self::Call { sql: Some(def), .. } = self {
            if !def.result_fields.is_empty() {
                return def.result_fields.iter().map(|(name, ty)| (name.as_str(), ty.oid())).collect();
            }
        }
        if let Self::Call {
            function,
            sql,
            return_type,
            ..
        } = self
        {
            if matches!(sql.as_deref().map(|f| &f.body), Some(FunctionBody::SqlQuery { outputs, .. }) if outputs.is_empty())
            {
                if let Some(fields) = return_type.record_fields() {
                    return fields
                        .iter()
                        .map(|(name, ty)| (name.as_str(), ty.oid()))
                        .collect();
                }
            }
            if let Some(Implementation::Session(f)) = function.implementation() {
                if matches!(
                    f,
                    sql_types::postgres::routines::SessionFunction::JsonPopulate { .. }
                        | sql_types::postgres::routines::SessionFunction::UnnestArrays
                        | sql_types::postgres::routines::SessionFunction::Unnest(_)
                        | sql_types::postgres::routines::SessionFunction::ExpandArray(_)
                ) {
                    return return_type
                        .record_fields()
                        .unwrap_or_default()
                        .iter()
                        .map(|(name, ty)| (name.as_str(), ty.oid()))
                        .collect();
                }
                return f.output_fields().to_vec();
            }
            if let Some(FunctionBody::Block { outputs, .. } | FunctionBody::SqlQuery { outputs, .. }) = sql.as_ref().map(|f| &f.body) {
                return outputs.iter().map(|(name, ty)| (name.as_str(), *ty)).collect();
            }
        }
        Vec::new()
    }

    pub fn requires_session_routine(&self) -> bool {
        if let Self::Call { sql: Some(def), .. } = self {
            match &def.body {
                FunctionBody::Block { .. } | FunctionBody::SqlQuery { .. } | FunctionBody::Wasm { .. } => return true,
                FunctionBody::Expression(body) if body.requires_session_routine() => return true,
                _ => {}
            }
        }
        self.any_child(Self::requires_session_routine)
    }

    /// Name a SECURITY DEFINER function that a standalone evaluator cannot
    /// run as its owner. It must never fall back to another identity.
    pub fn owner_function(&self) -> Option<String> {
        if let Self::Call { sql: Some(def), .. } = self {
            if let FunctionBody::Expression(body) = &def.body {
                if def.standalone_body().is_none() { return Some(def.name.clone()); }
                if let Some(inner) = body.owner_function() { return Some(inner); }
            }
        }
        let mut found = None;
        self.any_child(|child| {
            found = child.owner_function();
            found.is_some()
        });
        found
    }

    /// Combine the owners' rights of all functions this expression reaches.
    pub fn owner_rights(&self) -> OwnerRights {
        let mut rights = OwnerRights::Unneeded;
        let mut visit = |next: OwnerRights| {
            if rights == OwnerRights::Unneeded || matches!(next, OwnerRights::Denied(..)) { rights = next; }
            matches!(rights, OwnerRights::Denied(..))
        };
        if let Self::Call { sql: Some(def), .. } = self {
            if visit(def.owner_rights.clone()) { return rights; }
            if let FunctionBody::Expression(body) = &def.body {
                if visit(body.owner_rights()) { return rights; }
            }
        }
        self.any_child(|child| visit(child.owner_rights()));
        rights
    }

    /// Compile a body whose rights its evaluator checks separately.
    pub fn assume_owner_rights(&mut self) {
        if let Self::Call { sql: Some(def), .. } = self {
            let def = std::sync::Arc::make_mut(def);
            if matches!(def.owner_rights, OwnerRights::Denied(..)) { def.owner_rights = OwnerRights::Granted; }
            if let FunctionBody::Expression(body) = &mut def.body { body.assume_owner_rights(); }
        }
        self.for_each_child_mut(Self::assume_owner_rights);
    }

    /// Immutable built-in operations read neither the session nor any
    /// object whose privileges depend on the effective user. Others, such
    /// as random or concat, can read a user only through a session service.
    fn ignores_role(&self) -> bool {
        use sql_types::postgres::routines::SessionFunction;
        let local = match self {
            Self::Call { function, .. } if matches!(function.implementation(), Some(Implementation::Builtin
                | Implementation::ArrayToString | Implementation::ConcatWithCast
                | Implementation::Session(SessionFunction::Format))) => true,
            Self::Call { sql: Some(_), .. } => false,
            _ => self.local_volatility() == Volatility::Immutable,
        };
        local && self.called_functions().into_iter().all(|oid| oid < Oid::FIRST_USER)
            && !self.any_child(|child| !child.ignores_role())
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
            Self::UnnestArrays => Implementation::Session(SessionFunction::UnnestArrays),
            Self::RangeConstructor(oid) => Implementation::Session(SessionFunction::RangeConstructor(oid)),
            Self::RecordInput(oid) => Implementation::Session(SessionFunction::RecordInput(oid)),
            Self::DomainCast(oid, position) => Implementation::Session(SessionFunction::DomainInput(oid, position)),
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
            Self::JsonRecord { .. } | Self::JsonArray { .. } | Self::RecordInput(_) | Self::DomainCast(..) | Self::EnumCast(_) => Volatility::Stable,
            Self::Sql { .. } | Self::ViewPredicate(_) | Self::NullIf(ComparisonOperator::UserComparison(_)) => Volatility::Volatile,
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
#[serde(into = "(Oid, Option<Oid>, bool, bool)", try_from = "(Oid, Option<Oid>, bool, bool)")]
pub struct ProcedureRef {
    /// The final argument is one array to expand at execution.
    pub variadic_array: bool,
    /// Preserve the SQL spelling of a one-argument timezone call in views.
    pub at_local: bool,
    pub oid: Oid,
    pub operator: Option<Oid>,
    pub null_behavior: NullBehavior,
    pub volatility: Volatility,
}

// Only an aggregate or window expression can name a catalog aggregate.
// Its identity and signature are checked by the stored-query walker on
// the reading snapshot. Scalar calls still require a known entry point.
type StoredCall = (Oid, Option<Oid>, bool, bool);

fn aggregate_identity(identity: StoredCall) -> Result<ProcedureRef, &'static str> {
    if let (oid, None, false, false) = identity {
        if oid >= Oid::FIRST_USER {
            return Ok(ProcedureRef::aggregate(oid, Volatility::Immutable));
        }
    }
    identity.try_into()
}

pub(super) fn decode_aggregate<'de, D: serde::Deserializer<'de>>(d: D)
    -> Result<Option<ProcedureRef>, D::Error> {
    use serde::Deserialize;
    Option::<StoredCall>::deserialize(d)?.map(aggregate_identity)
        .transpose().map_err(serde::de::Error::custom)
}

pub(super) fn decode_window<'de, D: serde::Deserializer<'de>>(d: D)
    -> Result<ProcedureRef, D::Error> {
    use serde::Deserialize;
    aggregate_identity(StoredCall::deserialize(d)?).map_err(serde::de::Error::custom)
}

impl ProcedureRef {
    pub fn aggregate(oid: Oid, volatility: Volatility) -> Self {
        Self {
            oid, operator: None, variadic_array: false, at_local: false,
            null_behavior: NullBehavior::CalledOnNullInput, volatility,
        }
    }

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
pub fn input_collation<'a>(operands: impl IntoIterator<Item = &'a Expr>) -> Option<Oid> {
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
            variadic_array: false,
            at_local: false,
            operator: routine.operator,
            null_behavior: routine.null_behavior,
            volatility: routine.volatility,
        }
    }
}

impl From<ProcedureRef> for (Oid, Option<Oid>, bool, bool) {
    fn from(p: ProcedureRef) -> Self {
        (p.oid, p.operator, p.variadic_array, p.at_local)
    }
}

impl TryFrom<(Oid, Option<Oid>, bool, bool)> for ProcedureRef {
    type Error = &'static str;

    fn try_from((oid, operator, variadic_array, at_local): (Oid, Option<Oid>, bool, bool)) -> Result<Self, Self::Error> {
        // Only identities are serialized. The codec additionally validates
        // the declaration and operator link against the caller's snapshot.
        let function = routine(oid)
            .filter(|function| function.executable)
            .ok_or("unknown or unsupported procedure OID")?;
        if variadic_array && (operator.is_some() || function.variadic == Oid::INVALID) {
            return Err("invalid variadic procedure");
        }
        if at_local && (operator.is_some() || !matches!(oid,
                procedure::TIMEZONE_TIMETZ | procedure::TIMEZONE_TIMESTAMP | procedure::TIMEZONE_TIMESTAMPTZ)) {
            return Err("invalid AT LOCAL procedure");
        }
        Ok(Self { operator, variadic_array, at_local, ..function.into() })
    }
}

/// Only the procedure OID belongs in stored expressions. A fresh binding
/// can also use the volatility declared in the current catalog snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct ComparisonProcedure {
    pub oid: Oid,
    #[serde(skip)]
    volatility: Option<Volatility>,
}

impl SqlFunction {
    pub fn comparison_procedure(&self) -> ComparisonProcedure {
        ComparisonProcedure { oid: self.oid, volatility: Some(self.volatility) }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ComparisonOperator {
    /// Exact comparison for simple CASE, NULLIF and membership. Its semantics need
    /// not coincide with the base type's equality or index strategy.
    UserComparison(ComparisonProcedure),
    /// Preserve the exact operator as well as its executable function.
    NamedComparison { operator: Oid, procedure: ComparisonProcedure },
    HashedMembership { comparison: ComparisonProcedure, equality: Oid, hash: Oid },
    Catalog(ProcedureRef),
    /// Row programs can contain null-safe tests and composite equality
    /// without a pg_operator entry. The codec restricts this representation.
    Native(Comparison),
    /// IS [NOT] TRUE/FALSE is a BooleanTest in PG. Execution uses the
    /// same null-safe equality as DISTINCT, but simplification differs.
    BooleanTest,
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
    pub(crate) fn volatility(self) -> Volatility {
        let operator = self.operator.volatility();
        self.cast.map_or(operator, |cast| {
            operator.max(Function::CatalogCast { cast, context: Coercion::Implicit }.volatility())
        })
    }

    pub fn is_immutable(self) -> bool {
        self.operator.is_immutable()
            && self.cast.is_none_or(|cast| Function::CatalogCast { cast, context: Coercion::Implicit }.is_immutable())
    }
}

impl ComparisonOperator {
    pub fn operation(self) -> Option<Comparison> {
        match self {
            Self::Catalog(procedure) => {
                procedure.operator?;
                procedure::signature(procedure.oid)?.comparison
            }
            Self::UserComparison(_) | Self::NamedComparison { .. } | Self::HashedMembership { .. } => None,
            Self::Native(operation) => Some(operation),
            Self::BooleanTest => Some(Comparison::NullSafeEq),
        }
    }

    pub(crate) fn volatility(self) -> Volatility {
        match self {
            Self::Catalog(function) => function.volatility,
            Self::UserComparison(procedure)
            | Self::NamedComparison { procedure, .. }
            | Self::HashedMembership { comparison: procedure, .. } => {
                procedure.volatility.unwrap_or(Volatility::Volatile)
            }
            Self::Native(_) | Self::BooleanTest => Volatility::Immutable,
        }
    }

    pub fn is_immutable(self) -> bool {
        // The stronger rewrite checks also require a known implementation.
        match self {
            Self::Catalog(function) => function.volatility == Volatility::Immutable,
            Self::UserComparison(_) | Self::NamedComparison { .. } | Self::HashedMembership { .. } => false,
            Self::Native(_) | Self::BooleanTest => true,
        }
    }
}
