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

//! Select a concrete PostgreSQL signature once, before rewriting expressions.

mod identity;

use query::{Function, Expr, BoundParameter, LiteralForm};
use crate::catalog::Builtins;
use sql_error::{Diagnostic, SqlState};
use ::sql_types::{ColumnDesc, SqlType};
use ::sql_types::postgres::routines::{
    CallName, Cast, Coercion, ProcedureKind, ResultCollation, ResultNullability, Routine,
};
use ::sql_types::postgres::Oid;

fn input(expr: &Expr) -> error::Result<Option<Oid>> {
    if matches!(expr, Expr::Literal(lit) if lit.form == LiteralForm::Text) {
        return Ok(None);
    }
    // Keep unknown literals distinct from registered types that lack kernels.
    expr.sql_type()
        .map(|ty| ty.builtin().ok_or_else(sql_error::unsupported))
        .transpose()
}

fn coercion(
    catalog: &dyn Builtins,
    from: Oid,
    to: Oid,
    context: Coercion,
) -> error::Result<Option<Function>> {
    if from == to {
        return Ok(Some(Function::Cast));
    }
    if let Some(cast) = catalog.cast(from, to)?.filter(|cast| cast.context <= context) {
        return Ok(Some(Function::CatalogCast(cast)));
    }
    // PostgreSQL also permits assignment to strings and explicit conversion
    // from strings through the destination input function.
    let via_io = (context >= Coercion::Assignment && catalog.preference(to)?.0 == b'S')
        || (context == Coercion::Explicit && catalog.preference(from)?.0 == b'S');
    Ok(via_io.then_some(Function::Cast))
}

fn allowed(
    catalog: &dyn Builtins,
    from: Oid,
    to: Oid,
    context: Coercion,
) -> error::Result<bool> {
    Ok(coercion(catalog, from, to, context)?.is_some())
}

/// A viable signature owns its implicit cast edges. Only the winning plan
/// may infer parameters or build conversion nodes.
struct Candidate {
    routine: Routine,
    conversions: Vec<ArgumentConversion>,
}

enum ArgumentConversion {
    Any,
    Exact,
    Unknown,
    Cast(Cast),
}

impl Candidate {
    fn apply(&self, catalog: &dyn Builtins, index: usize, value: Expr) -> error::Result<Expr> {
        let target = self.routine.argument_type(index);
        match self.conversions[index] {
            ArgumentConversion::Any => {
                if let Expr::Parameter(BoundParameter::Prepare { index, sql_type: None }) = &value {
                    catalog.parameter_inference().record_untyped(*index);
                }
                Ok(value)
            }
            ArgumentConversion::Exact => Ok(value),
            ArgumentConversion::Unknown => coerce(catalog, value, &target.sql_type(), Coercion::Implicit),
            ArgumentConversion::Cast(cast) => {
                let result = result_collation(target.sql_type(), std::iter::once(&value))?;
                Ok(call(Function::CatalogCast(cast), vec![value], result))
            }
        }
    }

    fn arguments(&self, catalog: &dyn Builtins, values: Vec<Expr>) -> error::Result<Vec<Expr>> {
        values.into_iter().enumerate()
            .map(|(index, value)| self.apply(catalog, index, value))
            .collect()
    }
}

/// PostgreSQL func_select_candidate evaluates all unknown positions against
/// the same candidate set. A category conflict cancels the entire pass.
fn prefer_unknown_arguments(
    catalog: &dyn Builtins,
    inputs: &[Option<Oid>],
    candidates: &mut Vec<Candidate>,
) -> error::Result<()> {
    let mut keep = vec![true; candidates.len()];
    for (index, input) in inputs.iter().enumerate() {
        if input.is_some() {
            continue;
        }
        let types = candidates
            .iter()
            .map(|candidate| catalog.preference(candidate.routine.argument_type(index)))
            .collect::<error::Result<Vec<_>>>()?;
        let category = if types.iter().any(|t| t.0 == b'S') {
            b'S'
        } else if types.iter().all(|t| t.0 == types[0].0) {
            types[0].0
        } else {
            return Ok(());
        };
        let preferred = types.contains(&(category, true));
        for (retain, preference) in keep.iter_mut().zip(types) {
            *retain &= preference == (category, preferred);
        }
    }
    if keep.iter().any(|&retain| retain) {
        let mut keep = keep.into_iter();
        candidates.retain(|_| keep.next().unwrap());
    }
    Ok(())
}

fn select(
    catalog: &dyn Builtins,
    name: CallName<'_>,
    inputs: &[Option<Oid>],
    candidates: Vec<Routine>,
) -> error::Result<Candidate> {
    let mut best = (0, 0);
    let mut matches = Vec::new();
    'candidate: for &routine in &candidates {
        if !routine.accepts_arity(inputs.len()) {
            return Err(sql_error::unsupported());
        }
        // A fixed signature in the same namespace hides an identical
        // expansion of a variadic function (e.g. jsonb_delete).
        if routine.expands_variadic() && candidates.iter().any(|other| {
            !other.expands_variadic() && other.args.len() == inputs.len()
                && other.args.iter().enumerate().all(|(i, &ty)| ty == routine.argument_type(i))
        }) {
            continue;
        }
        let mut score = (0, 0);
        let mut conversions = Vec::with_capacity(inputs.len());
        for (index, &source) in inputs.iter().enumerate() {
            let target = routine.argument_type(index);
            conversions.push(match source {
                _ if target == Oid::ANY => ArgumentConversion::Any,
                None => ArgumentConversion::Unknown,
                Some(from) if from == target => {
                    score.0 += 1;
                    ArgumentConversion::Exact
                }
                Some(from) => {
                    let Some(Function::CatalogCast(cast)) = coercion(catalog, from, target, Coercion::Implicit)? else {
                        continue 'candidate;
                    };
                    if catalog.preference(target)? == (catalog.preference(from)?.0, true) {
                        score.1 += 1;
                    }
                    ArgumentConversion::Cast(cast)
                }
            });
        }
        if score > best {
            matches.clear();
            best = score;
        }
        if score == best {
            matches.push(Candidate { routine, conversions });
        }
    }
    if matches.len() > 1 && inputs.contains(&None) {
        prefer_unknown_arguments(catalog, inputs, &mut matches)?;
    }
    if matches.len() > 1 && inputs.contains(&None) {
        if let Some(known) = inputs.iter().flatten().copied().next() {
            if inputs.iter().flatten().all(|t| *t == known) {
                let mut viable = Vec::new();
                'outer: for (position, candidate) in matches.iter().enumerate() {
                    for (index, source) in inputs.iter().enumerate() {
                        if source.is_some() {
                            continue; // already validated when building this candidate
                        }
                        let arg = candidate.routine.argument_type(index);
                        if arg != Oid::ANY && !allowed(catalog, known, arg, Coercion::Implicit)? {
                            continue 'outer;
                        }
                    }
                    viable.push(position);
                }
                if let [winner] = viable.as_slice() {
                    matches = vec![matches.swap_remove(*winner)];
                }
            }
        }
    }
    if matches.len() == 1 {
        let selected = matches.pop().unwrap();
        let only = selected.routine;
        // A declaration contributes to type resolution even without a kernel.
        // Only the winning signature must be executable.
        if !only.executable
            || !only.result.supports_value()
            || only.args.iter().any(|argument| !argument.supports_value())
        {
            return Err(sql_error::unsupported());
        }
        return Ok(selected);
    }
    let (kind, name) = match name {
        CallName::Function(n) => ("function", n),
        CallName::Operator(n) => ("operator", n),
    };
    let types = inputs
        .iter()
        .map(|t| t.map_or("unknown", Oid::name))
        .collect::<Vec<_>>()
        .join(", ");
    let (state, reason) = if matches.is_empty() {
        (SqlState::UNDEFINED_FUNCTION, "does not exist")
    } else {
        (SqlState::AMBIGUOUS_FUNCTION, "is not unique")
    };
    Err(Diagnostic::error(state, format!("{kind} {name}({types}) {reason}")).into())
}

fn call(function: Function, operands: Vec<Expr>, return_type: SqlType) -> Expr {
    let nullable = matches!(function, Function::NullIf(_)) || operands.iter().any(Expr::nullable);
    Expr::Call {
        function,
        operands: operands.into(),
        return_type,
        nullable,
    }
}

pub(crate) fn null_if(catalog: &dyn Builtins, mut values: Vec<Expr>) -> error::Result<Expr> {
    let [left, right] = values.as_mut_slice() else { return Err(sql_error::unsupported()) };
    // NULLIF returns the left argument after operator coercion, including a
    // varchar-to-text relabel that an index predicate can usually elide.
    let op = bind_comparison(catalog, ::sql_types::postgres::Comparison::Eq, left, right, false)?;
    let result = left.sql_type().ok_or_else(sql_error::unsupported)?;
    Ok(call(Function::NullIf(op), values, result))
}

pub(crate) fn collate(catalog: &dyn Builtins, mut value: Expr, name: &[u8]) -> error::Result<Expr> {
    let name = match charset::TextCollation::from_sql_name(name) {
        Some(rule) => rule.sql_name(),
        None => std::str::from_utf8(name).map_err(|_| sql_error::syntax())?,
    };
    let oid = catalog.collation_oid(name)?.ok_or_else(sql_error::unsupported)?;
    if matches!(value, Expr::Null | Expr::Parameter(BoundParameter::Prepare { sql_type: None, .. })) {
        value = coerce(catalog, value, &Oid::TEXT.sql_type(), Coercion::Implicit)?;
    }
    let target = value.sql_type().and_then(|ty| ty.with_collation_oid(oid))
        .ok_or_else(|| Diagnostic::error(
            SqlState::DATATYPE_MISMATCH,
            "collations are not supported by this type",
        ))?;
    Ok(Expr::Collate {
        value: Box::new(value),
        target,
    })
}

/// A collatable result inherits its inputs' collation. Explicit COLLATE wins,
/// and a nondefault column collation takes precedence over the database default.
fn result_collation<'a>(
    result: SqlType,
    inputs: impl Iterator<Item = &'a Expr> + Clone,
) -> error::Result<SqlType> {
    if result.collation_oid() == Oid::INVALID {
        return Ok(result);
    }
    let collation = crate::type_rules::explicit_collation(inputs.clone())?.or_else(|| {
        inputs.filter_map(Expr::sql_type)
            .map(|ty| ty.collation_oid())
            .find(|oid| !matches!(*oid, Oid::INVALID | Oid::DEFAULT_COLLATION))
    });
    match collation {
        Some(oid) => result.with_collation_oid(oid).ok_or_else(sql_error::unsupported),
        None => Ok(result),
    }
}

/// As in select_common_type, ignore unknowns until a typed expression
/// selects a category. A one-way implicit cast can advance the candidate.
pub(crate) fn common<'a>(
    catalog: &dyn Builtins,
    values: impl IntoIterator<Item = &'a mut Expr>,
    construct: &str,
) -> error::Result<ColumnDesc> {
    let mut values: Vec<_> = values.into_iter().collect();
    let mut candidate = None;
    let mut nullable = false;
    let mismatch = || {
        Diagnostic::error(
            if construct == "IN" {
                SqlState::UNDEFINED_FUNCTION
            } else {
                SqlState::DATATYPE_MISMATCH
            },
            format!("{construct} types cannot be matched"),
        )
    };
    for expr in &values {
        nullable |= expr.nullable();
        let Some(next) = input(expr)? else { continue };
        let Some(current) = candidate else {
            candidate = Some(next);
            continue;
        };
        if current == next {
            continue;
        }
        let (category, preferred) = catalog.preference(current)?;
        if category != catalog.preference(next)?.0 {
            return Err(mismatch().into());
        }
        if !preferred
            && allowed(catalog, current, next, Coercion::Implicit)?
            && !allowed(catalog, next, current, Coercion::Implicit)?
        {
            candidate = Some(next);
        }
    }
    let target = candidate.unwrap_or(Oid::TEXT);
    let first = values.first().and_then(|v| v.sql_type());
    // Collation is selected independently. Different input collations alone
    // do not discard a common varchar length.
    let preserve = values.iter().all(|v| {
        let ty = v.sql_type();
        ty == first || first.as_ref().is_some_and(|expected| {
            ty.and_then(|ty| ty.with_collation_oid(expected.collation_oid())).as_ref() == Some(expected)
        })
    });
    let result = first.filter(|_| preserve).unwrap_or_else(|| target.sql_type());
    let result = result_collation(result, values.iter().map(|v| &**v))?;
    for expr in &mut values {
        if let Some(from) = input(expr)? {
            if !allowed(catalog, from, target, Coercion::Implicit)? {
                return Err(mismatch().into());
            }
        }
        let value = std::mem::replace(*expr, Expr::Null);
        **expr = coerce(catalog, value, &result, Coercion::Implicit)?;
        if expr.sql_type().as_ref() != Some(&result) {
            let value = std::mem::replace(*expr, Expr::Null);
            **expr = call(Function::Cast, vec![value], result.clone());
        }
    }
    Ok(ColumnDesc::new(result, nullable))
}

pub(crate) fn coerce(
    catalog: &dyn Builtins,
    mut value: Expr,
    target: &SqlType,
    context: Coercion,
) -> error::Result<Expr> {
    let to = target.builtin().filter(|oid| oid.supports_value()).ok_or_else(sql_error::unsupported)?;
    if matches!(to, Oid::REGTYPE | Oid::REGPROC) {
        if let Some(oid) = identity::literal(catalog, &value, to)? {
            value = Expr::SignedInteger {
                value: oid.into(),
                length: 10,
                precision: 10,
            };
        }
    }
    if let Expr::Parameter(BoundParameter::Prepare {
        sql_type,
        index,
    }) = &mut value
    {
        if sql_type.is_none() {
            // The slot has a base type. Each occurrence can still have its
            // own cast, e.g. $1::numeric(9,2) and $1::numeric(10,3).
            let inferred = to.sql_type();
            catalog.parameter_inference().infer(*index, &inferred)?;
            *sql_type = Some(inferred);
        }
    }
    let source = input(&value)?;
    let function = if let Some(from) = source {
        if from == to
            && ((context != Coercion::Explicit && target.typmod() == -1)
                || value.sql_type().as_ref() == Some(target))
        {
            return Ok(value);
        }
        coercion(catalog, from, to, context)?.ok_or_else(|| {
            let state = if context == Coercion::Assignment {
                SqlState::DATATYPE_MISMATCH
            } else {
                SqlState::CANNOT_COERCE
            };
            Diagnostic::error(state, format!("cannot cast type {} to {}", from.name(), to.name()))
        })?
    } else if context != Coercion::Explicit && value.sql_type().as_ref() == Some(target) {
        return Ok(value);
    } else {
        Function::Cast
    };
    // A base conversion and a length/precision coercion have independent
    // pg_cast entries. The same parameter can have different typmods per use.
    if target.typmod() != -1 {
        if source != Some(to) {
            value = call(function, vec![value], target.without_typmod());
        }
        let modifier = catalog.cast(to, to)?.ok_or_else(sql_error::unsupported)?;
        return Ok(call(Function::CatalogCast(modifier), vec![value], target.clone()));
    }
    Ok(call(function, vec![value], target.clone()))
}

pub(crate) fn explicit(
    catalog: &dyn Builtins,
    value: Expr,
    schema: Option<&str>,
    name: &str,
    modifiers: &[parser::Node],
) -> error::Result<Expr> {
    let canonical = match name {
        "char" if schema.is_none() => "bpchar",
        "\"char\"" => "char",
        _ => name,
    };
    let oid = catalog.type_oid(schema, canonical)?.ok_or_else(|| {
        Diagnostic::error(
            SqlState::UNDEFINED_OBJECT,
            format!("type \"{name}\" does not exist"),
        )
    })?;
    let builtin = oid.as_builtin().ok_or_else(sql_error::unsupported)?;
    if builtin.pseudo() {
        return Err(sql_error::unsupported());
    }
    let invalid = || Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE, "invalid type modifier");
    let sizes = modifiers
        .iter()
        .map(|m| {
            std::str::from_utf8(m.as_text())
                .ok()
                .and_then(|s| s.parse::<i32>().ok())
                .ok_or_else(invalid)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let target = match (builtin, sizes.as_slice()) {
        (Oid::BPCHAR, []) if name == "char" => builtin.declared(1),
        (_, []) => Some(builtin.sql_type()),
        (Oid::VARCHAR | Oid::BPCHAR, [n]) => {
            builtin.declared(u32::try_from(*n).map_err(|_| invalid())?)
        }
        (Oid::NUMERIC, [p] | [p, _]) => {
            let precision = u16::try_from(*p).map_err(|_| invalid())?;
            let scale = i16::try_from(sizes.get(1).copied().unwrap_or(0)).map_err(|_| invalid())?;
            SqlType::numeric(precision, scale)
        }
        _ => None,
    }.ok_or_else(invalid)?;
    let target = result_collation(target, std::iter::once(&value))?;
    coerce(catalog, value, &target, Coercion::Explicit)
}

pub(crate) fn comparison(
    catalog: &dyn Builtins,
    op: ::sql_types::postgres::Comparison,
    left: &mut Expr,
    right: &mut Expr,
) -> error::Result<query::ComparisonOperator> {
    bind_comparison(catalog, op, left, right, true)
}

pub(crate) fn membership(
    catalog: &dyn Builtins,
    operator: query::Comparison,
    subject: &mut Expr,
    values: &mut [Expr],
) -> error::Result<query::ComparisonOperator> {
    if let [item] = values {
        return comparison(catalog, operator, subject, item);
    }
    // The common list type can differ from the winning operator's inputs
    // (e.g. regtype compared by oideq). Keep its conversions on every operand.
    let column = common(catalog, std::iter::once(&mut *subject).chain(&mut *values), "IN")?;
    let source = Some(column.sql_type.oid());
    let selected = comparison_candidate(catalog, operator, [source; 2])?;
    let apply = |index, value: &mut Expr| -> error::Result<()> {
        if !value.comparison_relabel(source, selected.routine.argument_type(index), false) {
            *value = selected.apply(catalog, index, std::mem::replace(value, Expr::Null))?;
        }
        Ok(())
    };
    apply(0, subject)?;
    for item in values {
        apply(1, item)?;
    }
    Ok(query::ComparisonOperator::Catalog(selected.routine.into()))
}

pub(crate) fn comparison_routine(
    catalog: &dyn Builtins,
    operator: query::Comparison,
    signature: [Option<Oid>; 2],
) -> error::Result<Routine> {
    Ok(comparison_candidate(catalog, operator, signature)?.routine)
}

fn comparison_candidate(
    catalog: &dyn Builtins,
    operator: query::Comparison,
    signature: [Option<Oid>; 2],
) -> error::Result<Candidate> {
    let name = CallName::Operator(operator.symbol());
    let selected = select(catalog, name, &signature, catalog.candidates(name, &signature)?)?;
    if selected.routine.operator.is_none() || selected.routine.comparison.is_none() {
        return Err(sql_error::unsupported());
    }
    Ok(selected)
}

fn comparison_operands(
    catalog: &dyn Builtins,
    operator: query::Comparison,
    left: &Expr,
    right: &Expr,
    predicate: bool,
) -> error::Result<Candidate> {
    let signature = [input(left)?, input(right)?];
    let mut selected = comparison_candidate(catalog, operator, signature)?;
    // The catalog represents VARCHAR BINARY as VARCHAR. Keep the original
    // bytes of direct column operands when comparing them with CHAR.
    let stored = |value: &Expr| matches!(value,
        Expr::Column(query::ColumnRef::Column(var)) if var.catalog_id().is_some()
    );
    let stored_pair = stored(left) && stored(right);
    for (index, value) in [left, right].into_iter().enumerate() {
        let target = selected.routine.argument_type(index);
        if predicate && value.comparison_relabel(signature[index], target, stored_pair) {
            selected.conversions[index] = ArgumentConversion::Exact;
        }
    }
    Ok(selected)
}

fn bind_comparison(
    catalog: &dyn Builtins,
    operator: query::Comparison,
    left: &mut Expr,
    right: &mut Expr,
    predicate: bool,
) -> error::Result<query::ComparisonOperator> {
    let selected = comparison_operands(catalog, operator, left, right, predicate)?;
    for (index, value) in [left, right].into_iter().enumerate() {
        let expr = std::mem::replace(value, Expr::Null);
        *value = selected.apply(catalog, index, expr)?;
    }
    Ok(query::ComparisonOperator::Catalog(selected.routine.into()))
}

/// Select against the original typed subject, keeping only the conversion
/// for this comparison. A later bound must not observe a widened first value.
pub(super) fn subject_comparison(
    catalog: &dyn Builtins,
    operator: query::Comparison,
    subject: &Expr,
    other: &mut Expr,
) -> error::Result<query::SubjectComparison> {
    crate::type_rules::explicit_collation([subject, other])?;
    let selected = comparison_operands(catalog, operator, subject, other, true)?;
    let cast = match selected.conversions[0] {
        ArgumentConversion::Exact => None,
        ArgumentConversion::Cast(cast) => Some(cast),
        _ => return Err(sql_error::unsupported()),
    };
    *other = selected.apply(catalog, 1, std::mem::replace(other, Expr::Null))?;
    Ok(query::SubjectComparison {
        operator: query::ComparisonOperator::Catalog(selected.routine.into()),
        cast,
    })
}

pub(crate) fn unary_operator(catalog: &dyn Builtins, symbol: &str, value: Expr) -> error::Result<Expr> {
    FunctionResolver(catalog).operator(symbol, vec![value])
}

pub(crate) fn operator(
    catalog: &dyn Builtins,
    name: &str,
    left: Expr,
    right: Expr,
) -> error::Result<Expr> {
    FunctionResolver(catalog).operator(name, vec![left, right])
}

pub(super) enum ResolvedCall {
    Scalar(Expr),
    Aggregate(Routine, Vec<Expr>),
    Window(Routine, Vec<Expr>),
}

pub(super) struct FunctionResolver<'catalog>(pub(super) &'catalog dyn Builtins);

impl FunctionResolver<'_> {
    fn operator(&self, symbol: &str, values: Vec<Expr>) -> error::Result<Expr> {
        match self.resolve(CallName::Operator(symbol), values, false)? {
            ResolvedCall::Scalar(value) => Ok(value),
            _ => Err(sql_error::unsupported()),
        }
    }

    pub(super) fn function(
        &self,
        syntax: &crate::function::CallInput<'_>,
        values: Vec<Expr>,
    ) -> error::Result<ResolvedCall> {
        self.resolve(CallName::Function(syntax.name), values, syntax.scalar_arguments().is_some())
    }

    /// Both call syntaxes use the same overload selection and materialize
    /// only the winning signature's conversions.
    fn resolve(
        &self,
        name: CallName<'_>,
        values: Vec<Expr>,
        allow_type_name: bool,
    ) -> error::Result<ResolvedCall> {
        let catalog = self.0;
        let inputs = values.iter().map(input).collect::<error::Result<Vec<_>>>()?;
        let candidates = catalog.candidates(name, &inputs)?;
        // An exact pg_proc signature precedes the type-name form of a cast.
        if let (CallName::Function(name), [input]) = (name, inputs.as_slice()) {
            let exact = candidates.iter().any(|candidate| candidate.args.first().copied() == *input);
            if allow_type_name && !exact {
                if let Some(target) = catalog.lookup_type(name)?.filter(|target| !target.pseudo()) {
                    let builtin = target.as_builtin().ok_or_else(sql_error::unsupported)?;
                    let target = result_collation(builtin.sql_type(), values.iter())?;
                    return coerce(catalog, values.into_iter().next().unwrap(), &target, Coercion::Explicit)
                        .map(ResolvedCall::Scalar);
                }
            }
        }
        let selected = select(catalog, name, &inputs, candidates)?;
        let routine = selected.routine;
        if routine.kind == ProcedureKind::Procedure {
            let CallName::Function(name) = name else { return Err(sql_error::unsupported()) };
            return Err(Diagnostic::error(SqlState::WRONG_OBJECT_TYPE, format!("{name} is a procedure")).into());
        }
        crate::type_rules::explicit_collation(&values)?;
        let arguments = selected.arguments(catalog, values)?;
        Ok(match routine.kind {
            ProcedureKind::Aggregate => ResolvedCall::Aggregate(routine, arguments),
            ProcedureKind::Window => ResolvedCall::Window(routine, arguments),
            ProcedureKind::Function => {
                let result = routine.result.sql_type();
                let return_type = match routine.collation {
                    ResultCollation::FromArguments => result_collation(result, arguments.iter())?,
                    ResultCollation::Default => result,
                };
                ResolvedCall::Scalar(Expr::Call {
                    function: routine.into(),
                    nullable: nullable(routine, &arguments),
                    operands: arguments.into(),
                    return_type,
                })
            }
            ProcedureKind::Procedure => unreachable!(),
        })
    }
}

pub(super) fn nullable(routine: Routine, arguments: &[Expr]) -> bool {
    match routine.nullability {
        ResultNullability::Never => false,
        ResultNullability::Propagate => arguments.iter().any(Expr::nullable),
        ResultNullability::Always => true,
    }
}
