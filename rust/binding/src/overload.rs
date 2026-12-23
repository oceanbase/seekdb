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

//! Apply resolved signatures and construct typed expressions.

mod identity;
mod polymorphic;
pub use identity::{procedure_input, type_input};

mod record;
pub(crate) use record::whole_row;

use query::{Candidate, Function, Expr, BoundParameter, LiteralForm};
use crate::catalog::Builtins;
use sql_function::resolve::{self, ArgumentConversion, FunctionMatch, ResolutionError, ResolvedFunction};
use sql_error::{Diagnostic, SqlState};
use ::sql_types::{ColumnDesc, SqlType};
use ::sql_types::postgres::routines::{
    CallName, Cast, Coercion, Implementation, ProcedureKind, ResultCollation, ResultNullability, Routine,
};
use ::sql_types::postgres::Oid;

fn input(expr: &Expr) -> Option<Oid> {
    match expr {
        Expr::Literal(lit) if lit.form == LiteralForm::Text => None,
        _ => expr.sql_type()?.base_type().builtin(),
    }
}

pub fn can_assign(catalog: &dyn Builtins, from: Oid, to: Oid) -> error::Result<bool> {
    allowed(catalog, from, to, Coercion::Assignment)
}

fn allowed(catalog: &dyn Builtins, from: Oid, to: Oid, context: Coercion) -> error::Result<bool> {
    let rule = if from == to { None } else { catalog.cast(from, to)? };
    allowed_by(catalog, from, to, context, rule)
}

fn allowed_by(
    catalog: &dyn Builtins, from: Oid, to: Oid, context: Coercion, rule: Option<Cast>,
) -> error::Result<bool> {
    if from == to
        || (from == Oid::INT2_VECTOR && to == Oid::INT2_ARRAY)
        || rule.is_some_and(|r| r.context <= context)
    {
        return Ok(true);
    }
    if let (Some(source), Some(target)) = (from.array_element(), to.array_element()) {
        if !matches!(to, Oid::INT2_VECTOR | Oid::OID_VECTOR) {
            let element = catalog.cast(source, target)?;
            if element.is_none_or(|cast| cast.sql_function().is_none()) {
                return allowed_by(catalog, source, target, context, element);
            }
        }
    }
    // PostgreSQL also permits assignment to strings and explicit conversion
    // from strings through the destination input function.
    Ok((context >= Coercion::Assignment && catalog.preference(to)?.0 == b'S')
        || (context == Coercion::Explicit && catalog.preference(from)?.0 == b'S'))
}

fn apply_conversion(
    catalog: &dyn Builtins,
    conversion: ArgumentConversion,
    value: Expr,
) -> error::Result<Expr> {
    match conversion {
        ArgumentConversion::Any => {
            if let Expr::Parameter(BoundParameter::Prepare { index, sql_type: None }) = &value {
                catalog.parameter_inference().record_untyped(*index);
            }
            Ok(value)
        }
        ArgumentConversion::Exact => Ok(value),
        ArgumentConversion::Array(target) | ArgumentConversion::Unknown(target) => coerce(catalog, value, target.sql_type(), Coercion::Implicit),
        ArgumentConversion::Cast(cast) => {
            let result = result_collation(cast.target.sql_type(), std::iter::once(&value))?;
            if cast.sql_function().is_some() {
                return sql_cast(catalog, cast, value, result, Coercion::Implicit);
            }
            checked_call(catalog, Function::CatalogCast { cast, assignment: false }, value, result)
        }
    }
}

fn resolution_error(
    error: ResolutionError<error::Error>,
    name: CallName<'_>,
    inputs: &[Option<Oid>],
) -> error::Error {
    let (state, reason) = match error {
        ResolutionError::Catalog(error) => return error,
        ResolutionError::Unsupported => return sql_error::unsupported(),
        ResolutionError::Undefined => (SqlState::UNDEFINED_FUNCTION, "does not exist"),
        ResolutionError::Ambiguous => (SqlState::AMBIGUOUS_FUNCTION, "is not unique"),
    };
    if let (CallName::Operator(symbol), [left, right], true) = (name, inputs, state == SqlState::UNDEFINED_FUNCTION) {
        let label = |ty: &Option<Oid>| ty.map_or("unknown", Oid::display_name);
        let mut report = Diagnostic::error(
            SqlState::UNDEFINED_FUNCTION,
            format!("operator does not exist: {} {symbol} {}", label(left), label(right)),
        );
        report.detail = Some("No operator of that name accepts the given argument types.".into());
        report.hint = Some("You might need to add explicit type casts.".into());
        return report.into();
    }
    let (kind, name) = match name {
        CallName::Function(name) => ("function", name),
        CallName::Operator(name) => ("operator", name),
    };
    let types = inputs
        .iter()
        .map(|input| input.map_or("unknown", Oid::name))
        .collect::<Vec<_>>()
        .join(", ");
    Diagnostic::error(state, format!("{kind} {name}({types}) {reason}")).into()
}

fn resolve_operator(
    catalog: &dyn Builtins,
    symbol: &str,
    inputs: &[Option<Oid>],
) -> error::Result<ResolvedFunction> {
    let selected = resolve::operator(catalog, symbol, inputs)
        .map_err(|error| resolution_error(error, CallName::Operator(symbol), inputs))?;
    catalog.require_execute(selected.routine.oid)?;
    Ok(selected)
}

pub(crate) fn call(function: Function, operands: Vec<Expr>, result: SqlType) -> error::Result<Expr> {
    let nullable = matches!(function, Function::NullIf(_)) || matches!(
        function.implementation(),
        Some(Implementation::Session(_) | Implementation::ViewDefinition | Implementation::SerialSequence)
    ) || operands.iter().any(|v| v.nullable());

    Ok(Expr::Call { sql: None, function, operands: operands.into(), return_type: result, nullable })
}

pub fn column_type(result: SqlType, nullable: bool) -> error::Result<ColumnDesc> {
    Ok(ColumnDesc { sql_type: result, nullable })
}

pub(crate) fn null_if(catalog: &dyn Builtins, mut values: Vec<Expr>) -> error::Result<Expr> {
    let [left, right] = values.as_mut_slice() else {
        return Err(sql_error::unsupported());
    };
    let op = bind_comparison(catalog, sql_types::postgres::Comparison::Eq, left, right, false)?;
    let result = left.sql_type().ok_or_else(sql_error::unsupported)?;
    call(Function::NullIf(op), values, result)
}

pub(crate) fn collate(
    catalog: &dyn Builtins,
    mut value: Expr,
    name: &[u8],
    offset: usize,
) -> error::Result<Expr> {
    let name = name.strip_prefix(b"pg_catalog.").unwrap_or(name);
    let name = match charset::TextCollation::from_sql_name(name) {
        Some(rule) => rule.sql_name(),
        None => std::str::from_utf8(name).map_err(|_| sql_error::syntax())?,
    };
    let oid = catalog.collation_oid(name)?.ok_or_else(|| {
        Diagnostic::error(SqlState::UNDEFINED_OBJECT, format!("collation \"{name}\" does not exist"))
    })?;
    if matches!(value, Expr::Null | Expr::Parameter(BoundParameter::Prepare { sql_type: None, .. })) {
        value = coerce(catalog, value, Oid::TEXT.sql_type(), Coercion::Implicit)?;
    }
    let source = value.sql_type().ok_or_else(sql_error::unsupported)?;
    let target = source.with_collation_oid(oid).ok_or_else(|| {
        let name = source.builtin().map_or("this type", |ty| ty.display_name());
        Diagnostic::error(SqlState::DATATYPE_MISMATCH, format!("collations are not supported by type {name}"))
            .at_offset(offset)
    })?;
    Ok(Expr::Collate { value: Box::new(value), target })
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
        inputs
            .filter_map(Expr::sql_type)
            .map(|ty| ty.collation_oid())
            .find(|oid| !matches!(*oid, Oid::INVALID | Oid::DEFAULT_COLLATION))
    });
    match collation {
        Some(oid) => result.with_collation_oid(oid).ok_or_else(sql_error::unsupported),
        None => Ok(result),
    }
}

fn common_type(
    catalog: &dyn Builtins, types: impl Iterator<Item = Oid>, construct: &str,
) -> error::Result<Oid> {
    let mut candidate = None;
    let mismatch = || {
        Diagnostic::error(
            if construct == "IN" { SqlState::UNDEFINED_FUNCTION } else { SqlState::DATATYPE_MISMATCH },
            format!("{construct} types cannot be matched"),
        )
    };
    for next in types {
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
    Ok(candidate.unwrap_or(Oid::TEXT))
}

/// As in select_common_type, ignore unknowns until a typed expression
/// selects a category. A one-way implicit cast can advance the candidate.
pub(crate) fn common<'a>(
    catalog: &dyn Builtins,
    values: impl IntoIterator<Item = &'a mut Expr>,
    construct: &str,
) -> error::Result<ColumnDesc> {
    let mut values: Vec<_> = values.into_iter().collect();
    let nullable = values.iter().any(|expr| expr.nullable());
    let target = common_type(catalog, values.iter().filter_map(|expr| input(expr)), construct)?;
    let mismatch = || Diagnostic::error(
        if construct == "IN" { SqlState::UNDEFINED_FUNCTION } else { SqlState::DATATYPE_MISMATCH },
        format!("{construct} types cannot be matched"),
    );
    let first = values.first().and_then(|v| v.sql_type());
    // Collation is selected independently. Different input collations alone
    // do not discard a common varchar length.
    let preserve = values.iter().all(|v| {
        let ty = v.sql_type();
        ty == first
            || first.as_ref().is_some_and(|expected| {
                ty.and_then(|ty| ty.with_collation_oid(expected.collation_oid())).as_ref() == Some(expected)
            })
    });
    let result = first.filter(|_| preserve).unwrap_or_else(|| target.sql_type());
    let result = result_collation(result, values.iter().map(|v| &**v))?;
    for expr in &mut values {
        if let Some(from) = input(expr) {
            if !allowed(catalog, from, target, Coercion::Implicit)? {
                return Err(mismatch().into());
            }
        }
        let value = std::mem::replace(*expr, Expr::Null);
        **expr = coerce(catalog, value, result.clone(), Coercion::Implicit)?;
        if expr.sql_type() != Some(result.clone()) {
            let value = std::mem::replace(*expr, Expr::Null);
            **expr = call(Function::Cast, vec![value], result.clone())?;
        }
    }
    column_type(result, nullable)
}

pub(crate) fn object_literal(oid: sql_types::postgres::Oid, target: SqlType) -> error::Result<Expr> {
    let number = Expr::SignedInteger { value: oid.into(), length: 10, precision: 10 };
    let function = if target.builtin() == Some(Oid::REGCLASS) {
        Function::RegclassLiteral
    } else if target.builtin() == Some(Oid::REGPROC) && oid != sql_types::postgres::Oid::INVALID {
        Function::RegprocLiteral
    } else {
        Function::Cast
    };
    call(function, vec![number], target)
}

fn sql_call(
    catalog: &dyn Builtins,
    def: std::sync::Arc<query::SqlFunction>,
    values: Vec<Expr>,
) -> error::Result<Expr> {
    catalog.require_execute(def.oid)?;
    let supplied = values.len();
    let mut operands = values.into_iter().zip(&def.args)
        .map(|(value, ty)| coerce(catalog, value, ty.clone(), Coercion::Implicit))
        .collect::<error::Result<Vec<_>>>()?;
    let defaults = def.omitted_arguments(supplied).ok_or_else(sql_error::unsupported)?;
    let body = match &def.body {
        query::FunctionBody::Expression(expr) => Some(expr.as_ref()),
        query::FunctionBody::Block { .. } | query::FunctionBody::Wasm { .. } | query::FunctionBody::SqlSource(_) => None,
    };
    for expr in defaults.iter().chain(body) {
        for oid in expr.called_functions() {
            catalog.require_execute(oid)?;
        }
    }
    operands.extend_from_slice(defaults);
    let result = def.result.clone();
    Ok(Expr::Call {
        function: Function::Sql { oid: def.oid, supplied, operator: None },
        return_type: result,
        operands: operands.into(),
        nullable: true,
        sql: Some(def),
    })
}

// Untyped strings and NULL use the destination input machinery.
fn cast_rule(catalog: &dyn Builtins, value: &Expr, to: Oid) -> error::Result<Option<Cast>> {
    if matches!(value, Expr::Null) || matches!(value, Expr::Literal(l) if l.form == LiteralForm::Text) {
        return Ok(None);
    }
    let Some(ty) = value.sql_type() else { return Ok(None) };
    let from = ty.base_type().oid();
    if from == to || from == Oid::INVALID || from == Oid::RECORD {
        return Ok(None);
    }
    catalog.cast(from, to)
}

fn checked_call(
    catalog: &dyn Builtins,
    function: Function,
    value: Expr,
    target: SqlType,
) -> error::Result<Expr> {
    let expr = call(function, vec![value], target)?;
    if let Some(oid) = expr.called_function() {
        catalog.require_execute(oid)?;
    }
    Ok(expr)
}

fn sql_cast(
    catalog: &dyn Builtins,
    cast: Cast,
    value: Expr,
    target: SqlType,
    context: Coercion,
) -> error::Result<Expr> {
    let function = catalog.cast_function(cast.function)?;
    let mut args = vec![value];
    if function.args.len() >= 2 {
        args.push(Expr::SignedInteger { value: target.typmod().into(), length: 10, precision: 10 });
    }
    if function.args.len() == 3 {
        args.push(Expr::Boolean(context == Coercion::Explicit));
    }
    let converted = sql_call(catalog, function, args)?;
    if target.typmod() != -1 && converted.sql_type().as_ref() != Some(&target) {
        return call(Function::Cast, vec![converted], target);
    }
    Ok(converted)
}

pub(crate) fn coerce(
    catalog: &dyn Builtins,
    mut value: Expr,
    target: SqlType,
    context: Coercion,
) -> error::Result<Expr> {
    if target.is_domain() {
        return coerce(catalog, value, target.base_type().clone(), context);
    }
    let rule = cast_rule(catalog, &value, target.oid())?;
    let rule = rule.filter(|r| r.context <= context);
    if let Some(cast) = rule.filter(|cast| cast.sql_function().is_some()) {
        return sql_cast(catalog, cast, value, target, context);
    }
    if target.range_subtype().is_some() && value.sql_type().as_ref() == Some(&target) {
        return Ok(value);
    }
    if let Some(element) = target.record_element() {
        return record::array(catalog, value, target, element);
    }
    if target.is_named_enum() {
        if value.sql_type().as_ref() == Some(&target) {
            return Ok(value);
        }
        return call(Function::EnumCast(target.oid()), vec![value], target);
    }
    let Some(to) = target.builtin() else {
        return record::cast(catalog, value, target.oid(), context);
    };
    if !to.supports_value() {
        return Err(sql_error::unsupported());
    }
    if to == Oid::REGCLASS_ARRAY {
        if let Expr::Literal(literal) = &mut value {
            if literal.form == LiteralForm::Text {
                let raw = std::str::from_utf8(&literal.bytes).map_err(|_| sql_error::invalid_row())?;
                let ids = crate::catalog::regclass_array_input(raw, |s| catalog.regclass_input(s))?;
                value = crate::scalar::text_literal(
                    ids.into_bytes().into(), literal.return_type.text_collation().ok_or_else(sql_error::invalid_row)?, LiteralForm::Text,
                ).ok_or_else(sql_error::invalid_row)?;
            }
        }
    }
    if matches!(to, Oid::REGTYPE | Oid::REGPROC | Oid::REGPROCEDURE | Oid::REGCLASS) {
        if let Some(oid) = identity::literal(catalog, &value, to)? {
            return object_literal(oid, target);
        }
    }
    if let Expr::Parameter(BoundParameter::Prepare { sql_type, index }) = &mut value {
        if sql_type.is_none() {
            catalog.parameter_inference().infer(*index, &to.sql_type())?;
        }
        sql_type.get_or_insert(to.sql_type());
    }
    if let Some(from) = input(&value) {
        // Anonymous rows use TEXT as their carrier. Keep an explicit cast so
        // predicates on the resulting string do not inspect the row fields.
        if context == Coercion::Explicit && from == Oid::TEXT && to == Oid::TEXT
            && matches!(value, Expr::Call { function: Function::Record, .. })
        {
            return call(Function::Cast, vec![value], target);
        }
        if from == to
            && ((context != Coercion::Explicit && target.typmod() == -1)
                || value.sql_type() == Some(target.clone()))
        {
            return Ok(value);
        }
        if !allowed_by(catalog, from, to, context, rule)? {
            let state = if context == Coercion::Assignment {
                SqlState::DATATYPE_MISMATCH
            } else {
                SqlState::CANNOT_COERCE
            };
            return Err(Diagnostic::error(
                state,
                format!("cannot cast type {} to {}", from.name(), to.name()),
            )
            .into());
        }
    } else if context != Coercion::Explicit && value.sql_type() == Some(target.clone()) {
        return Ok(value);
    }
    let function = if let Some(cast) = rule {
        Function::CatalogCast { cast, assignment: context == Coercion::Assignment && value.sql_type().is_some() }
    } else if context == Coercion::Assignment && value.sql_type().is_some() {
        Function::AssignmentCast
    } else {
        Function::Cast
    };
    // Keep the base conversion and each occurrence's typmod separate.
    if target.typmod() != -1 {
        if input(&value) != Some(to) {
            value = checked_call(catalog, function, value, target.without_typmod())?;
        }
        if let Some(modifier) = catalog.cast(to, to)? {
            return checked_call(catalog, Function::CatalogCast { cast: modifier, assignment: context == Coercion::Assignment }, value, target);
        }
        return call(Function::Cast, vec![value], target);
    }
    checked_call(catalog, function, value, target)
}

pub(crate) fn explicit_type(
    catalog: &dyn Builtins,
    schema: Option<&str>,
    name: &str,
    modifiers: &[parser::Node],
) -> error::Result<SqlType> {
    let canonical = match name {
        "char" if schema.is_none() => "bpchar",
        "\"char\"" => "char",
        _ => name,
    };
    let oid = catalog.type_oid(schema, canonical)?.ok_or_else(|| {
        Diagnostic::error(SqlState::UNDEFINED_OBJECT, format!("type \"{name}\" does not exist"))
    })?;
    let Some(builtin) = Oid::as_builtin(oid) else {
        if !modifiers.is_empty() {
            return Err(sql_error::unsupported());
        }
        if let Some(domain) = catalog.domain_type(oid)? {
            return Ok(domain);
        }
        if let Some(element) = catalog.record_element(oid)? {
            return SqlType::record_array(oid, element).ok_or_else(sql_error::unsupported);
        }
        if catalog.is_enum(oid)? {
            return catalog.enum_type(oid);
        }
        return SqlType::composite(oid).ok_or_else(sql_error::unsupported);
    };
    if builtin.pseudo() {
        return Err(sql_error::unsupported());
    }
    let invalid = || Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE, "invalid type modifier");
    let sizes = modifiers
        .iter()
        .map(|m| {
            std::str::from_utf8(m.as_text()).ok().and_then(|s| s.parse::<i32>().ok()).ok_or_else(invalid)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let target = match (builtin, sizes.as_slice()) {
        (Oid::TIMESTAMP, [n]) if (0..=6).contains(n) => SqlType::from_catalog(builtin, *n, builtin.default_collation()),
        (Oid::BPCHAR, []) if name == "char" => builtin.declared(1),
        (_, []) => Some(builtin.sql_type()),
        (Oid::VARCHAR | Oid::BPCHAR, [n]) => {
            builtin.declared(u32::try_from(*n).map_err(|_| invalid())?)
        }
        (Oid::NUMERIC | Oid::NUMERIC_ARRAY, [p] | [p, _]) => {
            let precision = u16::try_from(*p).map_err(|_| invalid())?;
            let scale = i16::try_from(sizes.get(1).copied().unwrap_or(0)).map_err(|_| invalid())?;
            SqlType::numeric(precision, scale).and_then(|number| {
                SqlType::from_catalog(builtin, number.typmod(), builtin.default_collation())
            })
        }
        _ => None,
    }.ok_or_else(invalid)?;
    Ok(target)
}

pub(crate) fn explicit(catalog: &dyn Builtins, value: Expr, target: SqlType, offset: usize) -> error::Result<Expr> {
    if let Expr::Literal(literal) = &value {
        if target.oid() == Oid::ACLITEM && literal.form == LiteralForm::Text {
            let raw = std::str::from_utf8(&literal.bytes).map_err(|_| sql_error::invalid_row())?;
            raw.parse::<sql_types::postgres::acl::AclItem>().map_err(|message| {
                Diagnostic::error(SqlState::INVALID_TEXT_REPRESENTATION, message).at_offset(offset)
            })?;
        }
    }
    if target.is_domain() {
        let input = coerce(catalog, value, target.base_type().clone(), Coercion::Explicit)?;
        return call(Function::DomainCast(target.oid()), vec![input], target);
    }
    let target = result_collation(target, std::iter::once(&value))?;
    coerce(catalog, value, target, Coercion::Explicit)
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
            *value = apply_conversion(catalog, selected.conversions[index], std::mem::replace(value, Expr::Null))?;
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
) -> error::Result<ResolvedFunction> {
    let selected = resolve_operator(catalog, operator.symbol(), &signature)?;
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
) -> error::Result<ResolvedFunction> {
    let signature = [input(left), input(right)];
    let mut selected = comparison_candidate(catalog, operator, signature)?;
    if selected.routine.args == [Oid::ANYARRAY, Oid::ANYARRAY] {
        let array = signature[0].or(signature[1]).ok_or_else(sql_error::unsupported)?;
        for (index, source) in signature.iter().enumerate() {
            selected.conversions[index] = if source.is_some() {
                ArgumentConversion::Exact
            } else {
                ArgumentConversion::Unknown(array)
            };
        }
    }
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
    if let (
        Expr::Call { function: Function::Record, operands: a, return_type: at, .. },
        Expr::Call { function: Function::Record, operands: b, return_type: bt, .. },
    ) = (&mut *left, &mut *right) {
        if at.builtin() == Some(Oid::TEXT) && bt.builtin() == Some(Oid::TEXT) {
            if a.len() != b.len() {
                return Err(sql_error::Diagnostic::error(sql_error::SqlState::SYNTAX_ERROR,
                    "unequal number of entries in row expressions").into());
            }
            for (l, r) in a.iter_mut().zip(b.iter_mut()) {
                bind_comparison(catalog, operator, l, r, predicate)?;
            }
            return Ok(query::ComparisonOperator::Native(operator));
        }
    }
    if let (Some(a), Some(b)) = (left.sql_type(), right.sql_type()) {
        if a == b
            && a.is_composite()
            && matches!(operator, sql_types::postgres::Comparison::Eq | sql_types::postgres::Comparison::Ne)
        {
            catalog.composite_fields(a.oid())?;
            return Ok(query::ComparisonOperator::Native(operator));
        }
    }
    let selected = comparison_operands(catalog, operator, left, right, predicate)?;
    for (index, value) in [left, right].into_iter().enumerate() {
        let expr = std::mem::replace(value, Expr::Null);
        *value = apply_conversion(catalog, selected.conversions[index], expr)?;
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
    *other = apply_conversion(catalog, selected.conversions[1], std::mem::replace(other, Expr::Null))?;
    Ok(query::SubjectComparison {
        operator: query::ComparisonOperator::Catalog(selected.routine.into()),
        cast,
    })
}

pub(crate) fn array_constructor(
    catalog: &dyn Builtins, mut values: Vec<Expr>, target: Option<&SqlType>,
) -> error::Result<Expr> {
    let record = values.iter().filter_map(Expr::try_return_type)
        .find(|ty| ty.is_composite()).map(SqlType::oid);
    let return_type = if let Some(array) = target {
        let nested = values.iter().filter_map(Expr::try_return_type)
            .any(|ty| ty.oid().array_element().is_some() || ty.record_element().is_some());
        let element = if nested {
            array.clone()
        } else if let Some(record) = array.record_element() {
            SqlType::composite(record).ok_or_else(sql_error::unsupported)?
        } else {
            let oid = array.oid().array_element().ok_or_else(sql_error::unsupported)?;
            SqlType::from_catalog(oid, array.typmod(), oid.default_collation())
                .ok_or_else(sql_error::unsupported)?
        };
        for item in &mut values {
            let value = std::mem::replace(item, Expr::Null);
            *item = coerce(catalog, value, element.clone(), Coercion::Explicit)?;
        }
        array.clone()
    } else if values.is_empty() {
        let mut report = Diagnostic::error(SqlState::INDETERMINATE_DATATYPE, "cannot determine type of empty array");
        report.hint = Some("Explicitly cast to the desired type, for example ARRAY[]::integer[].".into());
        return Err(report.into());
    } else if let Some(element) = record {
        // Named records have no static built-in array OID. Keep NULLs and
        // unknown literals in the same element type as the typed operands.
        let array = catalog.array_type_oid(element)?.ok_or_else(sql_error::unsupported)?;
        for item in &mut values {
            if item.try_return_type().is_some_and(|ty| ty.oid() == element) {
                continue;
            }
            if !matches!(item, Expr::Null) && !matches!(item, Expr::Literal(lit) if lit.form == LiteralForm::Text) {
                return Err(Diagnostic::error(SqlState::DATATYPE_MISMATCH, "ARRAY types cannot be matched").into());
            }
            let value = std::mem::replace(item, Expr::Null);
            *item = record::cast(catalog, value, element, Coercion::Implicit)?;
        }
        SqlType::record_array(array, element).ok_or_else(sql_error::unsupported)?
    } else {
        let ty = common(catalog, &mut values, "ARRAY")?;
        if ty.sql_type.oid().array_element().is_some() || ty.sql_type.record_element().is_some() {
            ty.sql_type
        } else {
            ty.sql_type.oid().array_type().ok_or_else(sql_error::unsupported)?.sql_type()
        }
    };
    Ok(Expr::Call {
        function: Function::ArrayConstructor,
        operands: values.into(),
        return_type,
        nullable: false,
        sql: None,
    })
}

pub(crate) fn array_comparison(
    catalog: &dyn Builtins,
    symbol: &str,
    all: bool,
    operands: Vec<Expr>,
) -> error::Result<Expr> {
    let [left, array] = <[_; 2]>::try_from(operands).map_err(|_| sql_error::unsupported())?;
    let element = array.sql_type().and_then(|ty| ty.oid().array_element())
        .ok_or_else(|| Diagnostic::error(SqlState::WRONG_OBJECT_TYPE,
            "op ANY/ALL (array) requires array on right side"))?;
    // Resolve the scalar operator once, retaining its coercion of the left operand.
    let probe = call(Function::Cast, vec![Expr::Null], element.sql_type())?;
    let Expr::Call { function: Function::Procedure(procedure), operands, .. } =
        operator(catalog, symbol, left, probe)? else { return Err(sql_error::unsupported()) };
    let [left, pattern] = <[_; 2]>::try_from(operands.into_vec()).map_err(|_| sql_error::unsupported())?;
    if element != Oid::TEXT || pattern.sql_type().map(|ty| ty.oid()) != Some(element)
        || !matches!(Function::Procedure(procedure).implementation(),
            Some(Implementation::Regex { .. }))
    {
        return Err(sql_error::unsupported());
    }
    Ok(Expr::Call {
        function: Function::ArrayComparison { procedure, all },
        operands: Box::new([left, array]),
        return_type: Oid::BOOL.sql_type(),
        nullable: true,
        sql: None,
    })
}

/// GREATEST and LEAST select a common type before comparing values.
/// A named record or enum needs its own ordering, not its text encoding.
pub(crate) fn min_max(
    catalog: &dyn Builtins,
    greatest: bool,
    mut values: Vec<Expr>,
) -> error::Result<Expr> {
    if values.is_empty() {
        return Err(sql_error::syntax());
    }
    if values.iter().filter_map(Expr::sql_type)
        .any(|ty| !ty.is_null() && ty.base_type().builtin().is_none())
    {
        return Err(sql_error::unsupported());
    }
    let name = if greatest { "GREATEST" } else { "LEAST" };
    let return_type = common(catalog, &mut values, name)?.sql_type;
    let base = return_type.base_type();
    if !(base.is_numeric() || base.text_collation().is_some()
        || matches!(base.builtin(), Some(
            Oid::BOOL | Oid::DATE | Oid::TIMESTAMP | Oid::TIMESTAMPTZ | Oid::BYTEA
        )))
    {
        return Err(sql_error::unsupported());
    }
    Ok(Expr::Call {
        function: Function::MinMax { greatest },
        nullable: values.iter().all(Expr::nullable),
        return_type,
        operands: values.into(),
        sql: None,
    })
}

pub(crate) fn unary_operator(catalog: &dyn Builtins, symbol: &str, value: Expr) -> error::Result<Expr> {
    bind_operator(catalog, symbol, vec![value])
}

pub(crate) fn operator(
    catalog: &dyn Builtins,
    name: &str,
    left: Expr,
    right: Expr,
) -> error::Result<Expr> {
    qualified_operator(catalog, None, name, left, right)
}

pub(crate) fn qualified_operator(
    catalog: &dyn Builtins,
    schema: Option<&str>,
    symbol: &str,
    left: Expr,
    right: Expr,
) -> error::Result<Expr> {
    let schema = schema.filter(|name| !name.is_empty());
    if let (Some(lhs), Some(rhs)) = (left.sql_type(), right.sql_type()) {
        if let Some((oid, def)) = catalog.operator_function(schema, symbol, lhs.oid(), rhs.oid())? {
            let mut call = sql_call(catalog, def, vec![left, right])?;
            if let Expr::Call { function: Function::Sql { operator, .. }, .. } = &mut call {
                *operator = Some(oid);
            }
            return Ok(call);
        }
    }
    if !catalog.builtin_namespace(schema)? {
        return Err(Diagnostic::error(
            SqlState::UNDEFINED_FUNCTION,
            format!("operator {}.{symbol} does not exist", schema.unwrap_or_default()),
        ).into());
    }
    bind_operator(catalog, symbol, vec![left, right])
}

pub(super) enum BoundCall {
    Scalar(Expr),
    Aggregate(Routine, Vec<Expr>, SqlType),
    Window(Routine, Vec<Expr>),
}

#[derive(Clone)]
struct Signature {
    candidate: Candidate,
    explicit: bool,
    types: Option<sql_types::postgres::polymorphic::PolymorphicTypes>,
}

impl resolve::Signature for Signature {
    fn builtin(&self) -> Option<Routine> {
        match &self.candidate {
            Candidate::Builtin(routine) => Some(*routine),
            Candidate::Sql(_) => None,
        }
    }

    fn accepts(&self, count: usize) -> bool {
        match &self.candidate {
            Candidate::Builtin(routine) => routine.accepts_arity(count),
            Candidate::Sql(def) => def.omitted_arguments(count).is_some()
                || (self.expands_variadic() && count > def.args.len()),
        }
    }

    fn checked_polymorphic(&self) -> bool {
        self.types.is_some()
    }

    fn expands_variadic(&self) -> bool {
        match &self.candidate {
            Candidate::Builtin(p) => p.expands_variadic(),
            Candidate::Sql(def) => !self.explicit && def.variadic != Oid::INVALID,
        }
    }

    fn input_type(&self, index: usize) -> Oid {
        match &self.candidate {
            Candidate::Builtin(routine) => routine.argument_type(index),
            Candidate::Sql(def) if self.expands_variadic() && index + 1 >= def.args.len() => def.variadic,
            Candidate::Sql(def) => def.args[index].oid(),
        }
    }

    fn category_type(&self, index: usize) -> Oid {
        if self.expands_variadic() {
            self.input_type(index)
        } else {
            self.candidate.category_type(index)
        }
    }
}

fn bind_operator(catalog: &dyn Builtins, symbol: &str, values: Vec<Expr>) -> error::Result<Expr> {
    let inputs = values.iter().map(input).collect::<Vec<_>>();
    let selected = resolve_operator(catalog, symbol, &inputs)?;
    if selected.routine.kind != ProcedureKind::Function {
        return Err(sql_error::unsupported());
    }
    let BoundCall::Scalar(value) = apply_signature(catalog, selected, values, &inputs, &[])? else {
        return Err(sql_error::unsupported());
    };
    Ok(value)
}

pub(crate) fn function(catalog: &dyn Builtins, name: &str, values: Vec<Expr>) -> error::Result<Expr> {
    let syntax = crate::function::CallInput::keyword(name);
    let BoundCall::Scalar(value) = bind_function(catalog, &syntax, values)? else {
        return Err(sql_error::unsupported());
    };
    Ok(value)
}

fn undefined_function(
    catalog: &dyn Builtins,
    syntax: &crate::function::CallInput<'_>,
    inputs: &[Option<Oid>],
    matching_arity: bool,
) -> error::Result<BoundCall> {
    let name = syntax.name;
    let label = syntax.schema.map_or_else(|| name.to_owned(), |schema| format!("{schema}.{name}"));
    let types = inputs.iter().map(|ty| match ty {
        Some(oid) => catalog.type_label(*oid),
        None => Ok("unknown".to_owned()),
    }).collect::<error::Result<Vec<_>>>()?.join(", ");
    let mut report = Diagnostic::error(
        SqlState::UNDEFINED_FUNCTION, format!("function {label}({types}) does not exist"),
    );
    if matching_arity {
        report.detail = Some("No function of that name accepts the given argument types.".into());
        report.hint = Some("You might need to add explicit type casts.".into());
    } else if !catalog.procedure_oids(syntax.schema, name)?.is_empty() {
        report.detail = Some("No function of that name accepts the given number of arguments.".into());
    } else if syntax.schema.is_none() {
        report.detail = Some(if catalog.procedure_name_exists(name)? {
            "A function of that name exists, but it is not in the search_path."
        } else {
            "There is no function of that name."
        }.into());
    }
    Err(match syntax.offset {
        Some(offset) => report.at_offset(offset).into(),
        None => report.into(),
    })
}

pub(super) fn bind_function(
    catalog: &dyn Builtins,
    syntax: &crate::function::CallInput<'_>,
    values: Vec<Expr>,
) -> error::Result<BoundCall> {
    let name = syntax.name;
    let inputs = values.iter().map(|value| {
        value.sql_type().filter(|ty| ty.is_domain() || ty.is_composite() || ty.is_named_enum() || ty.record_element().is_some() || ty.range_subtype().is_some()).map(|ty| ty.oid()).or_else(|| input(value))
    }).collect::<Vec<_>>();
    let mut candidates = Vec::new();
    let visible = catalog.function_candidates(syntax.schema, name, &inputs)?;
    let matching_arity = !visible.is_empty();
    for candidate in visible {
        if let Candidate::Builtin(routine) = &candidate {
            if routine.args.iter().zip(&values).any(|(&target, value)| {
                target == Oid::ANYENUM && !value.try_return_type().is_some_and(SqlType::is_named_enum)
            }) {
                continue;
            }
        }
        let mut signature = Signature { candidate, explicit: syntax.variadic, types: None };
        if signature.check_types(catalog, &inputs, &values)? {
            candidates.push(signature);
        }
    }
    if candidates.is_empty() && matches!(values.len(), 2 | 3) && !syntax.variadic {
        if let Some(oid) = catalog.type_oid(syntax.schema, name)?.filter(|oid| !oid.is_builtin()) {
            if let Some(subtype) = catalog.range_subtype(oid)? {
                let ty = catalog.declaration(subtype)?;
                let mut args = Vec::with_capacity(values.len());
                for (index, expr) in values.into_iter().enumerate() {
                    let target = if index < 2 { ty.clone() } else { Oid::TEXT.sql_type() };
                    if let Some(source) = inputs[index] {
                        if !allowed(catalog, source, target.oid(), Coercion::Implicit)? {
                            return Err(resolution_error(ResolutionError::Undefined, CallName::Function(name), &inputs));
                        }
                    }
                    args.push(coerce(catalog, expr, target, Coercion::Implicit)?);
                }
                return call(Function::RangeConstructor(oid), args, catalog.declaration(oid)?)
                    .map(BoundCall::Scalar);
            }
        }
    }
    if let [Signature { candidate: Candidate::Builtin(proc), .. }] = candidates.as_slice() {
        if proc.implementation == Implementation::ReferentialTrigger {
            return Err(Diagnostic::error(
                SqlState::TRIGGER_PROTOCOL_VIOLATED,
                format!(r#"function "{}" was not called by trigger manager"#, proc.name),
            ).into());
        }
    }
    // Preserve the exact domain signature first. For inexact matches PG
    // resolves a domain argument as its base type (func_get_detail).
    let exact = candidates.iter().any(|candidate| {
        use resolve::Signature as _;
        candidate.accepts(inputs.len()) && inputs.iter().enumerate().all(|(i, ty)| {
            *ty == Some(candidate.input_type(i))
        })
    });
    let mut inputs = inputs;
    if !exact {
        for (ty, value) in inputs.iter_mut().zip(&values) {
            if let Some(domain) = value.sql_type().filter(SqlType::is_domain) {
                *ty = Some(domain.base_type().oid());
            }
        }
    }
    let allow_type_name = !syntax.variadic && syntax.scalar_arguments().is_some() && catalog.builtin_namespace(syntax.schema)?;
    let resolved = match resolve::function_candidates(catalog, name, &inputs, allow_type_name, candidates) {
        Ok(result) => result,
        Err(ResolutionError::Undefined) => return undefined_function(catalog, syntax, &inputs, matching_arity),
        Err(error) => return Err(resolution_error(error, CallName::Function(name), &inputs)),
    };
    let selected = match resolved {
        FunctionMatch::TypeCast(target) => {
            let builtin = target.as_builtin().ok_or_else(sql_error::unsupported)?;
            let target = result_collation(builtin.sql_type(), values.iter())?;
            let value = values.into_iter().next().ok_or_else(sql_error::unsupported)?;
            return coerce(catalog, value, target, Coercion::Explicit).map(BoundCall::Scalar);
        }
        FunctionMatch::Routine(selected) => selected,
    };
    let routine = match selected.routine.candidate {
        Candidate::Builtin(routine) => routine,
        Candidate::Sql(mut def) => {
            if let Some(types) = selected.routine.types {
                polymorphic::specialize(catalog, std::sync::Arc::make_mut(&mut def), types, name)?;
            }
            let mut values = values;
            if !syntax.variadic && def.variadic != Oid::INVALID && values.len() >= def.args.len() {
                let start = def.args.len() - 1;
                let elements = values.split_off(start).into_iter()
                    .map(|expr| {
                        let element = def.polymorphic.resolve(def.variadic);
                        coerce(catalog, expr, catalog.declaration(element)?, Coercion::Implicit)
                    })
                    .collect::<error::Result<Vec<_>>>()?;
                values.push(array_constructor(catalog, elements, None)?);
            }
            return sql_call(catalog, def, values).map(BoundCall::Scalar);
        }
    };
    if routine.kind == ProcedureKind::Procedure {
        return Err(Diagnostic::error(SqlState::WRONG_OBJECT_TYPE, format!("{name} is a procedure")).into());
    }
    catalog.require_execute(routine.oid)?;
    // PostgreSQL's JSON categorization considers explicit casts to JSON
    // for user types, including when the requested output is JSONB.
    let mut values = values;
    if matches!(routine.implementation, Implementation::Session(
        sql_types::postgres::routines::SessionFunction::ToJson(_)
    )) {
        if let [value] = values.as_mut_slice() {
            if let Some(ty) = value.sql_type().filter(|t| t.oid() >= Oid::FIRST_USER) {
                if let Some(cast) = catalog.cast(ty.oid(), Oid::JSON)?.filter(|c| c.sql_function().is_some()) {
                    let arg = std::mem::replace(value, Expr::Null);
                    *value = sql_cast(catalog, cast, arg, Oid::JSON.sql_type(), Coercion::Explicit)?;
                }
            }
        }
    }
    apply_signature(catalog, ResolvedFunction { routine, conversions: selected.conversions }, values, &inputs, syntax.source)
}

fn apply_signature(
    catalog: &dyn Builtins,
    selected: ResolvedFunction,
    values: Vec<Expr>,
    inputs: &[Option<Oid>],
    source: &[parser::Node],
) -> error::Result<BoundCall> {
    let proc = selected.routine;
    crate::type_rules::explicit_collation(&values)?;
    let array_type =
        proc.args
            .iter()
            .zip(inputs)
            .find_map(|(arg, input)| if *arg == Oid::ANYARRAY { *input } else { None });
    let result = match proc.result {
        Oid::ANYARRAY => inputs[0]
            .ok_or_else(|| {
                Diagnostic::error(
                    SqlState::DATATYPE_MISMATCH,
                    "could not determine polymorphic type because input has type unknown",
                )
            })?
            .array_type()
            .ok_or_else(sql_error::unsupported)?,
        Oid::ANYELEMENT if proc.args == [Oid::ANY_RANGE] => {
            let range = inputs[0].ok_or_else(sql_error::unsupported)?;
            catalog.range_subtype(range)?.ok_or_else(sql_error::unsupported)?
        }
        Oid::ANYELEMENT => inputs[0].and_then(Oid::array_element).ok_or_else(sql_error::unsupported)?,
        Oid::ANYCOMPATIBLEARRAY => {
            let elements = proc.args.iter().zip(inputs).filter_map(|(declared, actual)| {
                match *declared {
                    Oid::ANYCOMPATIBLEARRAY => actual.and_then(Oid::array_element),
                    Oid::ANYCOMPATIBLE => *actual,
                    _ => None,
                }
            });
            common_type(catalog, elements, "ARRAY")?.array_type().ok_or_else(sql_error::unsupported)?
        }
        ty => ty,
    };
    let result_type = if result == Oid::ANYENUM {
        values.first().and_then(Expr::sql_type).filter(SqlType::is_named_enum)
            .ok_or_else(sql_error::unsupported)?
    } else {
        match proc.collation {
            ResultCollation::FromArguments => result_collation(result.sql_type(), values.iter())?,
            ResultCollation::Default => result.sql_type(),
        }
    };
    let mut arguments: Vec<_> = values.into_iter().enumerate()
        .map(|(i, value)| {
            let target = &proc.argument_type(i);
            if *target == Oid::ANYCOMPATIBLE {
                let element = result.array_element().ok_or_else(sql_error::unsupported)?;
                coerce(catalog, value, element.sql_type(), Coercion::Implicit)
            } else if *target == Oid::ANYCOMPATIBLEARRAY {
                coerce(catalog, value, result.sql_type(), Coercion::Implicit)
            } else if *target == Oid::ANYELEMENT {
                if value.sql_type().is_none()
                    || matches!(&value, Expr::Literal(l) if l.form == LiteralForm::Text)
                {
                    return Err(Diagnostic::error(
                        SqlState::DATATYPE_MISMATCH,
                        "could not determine polymorphic type because input has type unknown",
                    )
                    .into());
                }
                if matches!(proc.implementation, Implementation::Session(
                    sql_types::postgres::routines::SessionFunction::QuoteLiteralAny
                )) {
                    return coerce(catalog, value, Oid::TEXT.sql_type(), Coercion::Assignment);
                }
                Ok(value)
            } else if *target == Oid::ANYNONARRAY {
                if proc.implementation == Implementation::ConcatWithCast {
                    coerce(catalog, value, Oid::TEXT.sql_type(), Coercion::Assignment)
                } else {
                    Ok(value)
                }
            } else if *target == Oid::ANYARRAY {
                let ty = array_type.ok_or_else(|| {
                    Diagnostic::error(
                        SqlState::DATATYPE_MISMATCH,
                        "could not determine polymorphic type because input has type unknown",
                    )
                })?;
                coerce(catalog, value, ty.sql_type(), Coercion::Implicit)
            } else {
                apply_conversion(catalog, selected.conversions[i], value).map_err(|error| {
                    let Some(argument) = source.get(i).filter(|_| *target == Oid::REGCLASS) else {
                        return error;
                    };
                    match error.downcast::<Diagnostic>() {
                        Ok(report) => report.at_offset(argument.span().start).into(),
                        Err(other) => other,
                    }
                })
            }
        })
        .collect::<error::Result<_>>()?;
    if let Some(default) = proc.default_integer(arguments.len()) {
        let value = Expr::SignedInteger { value: default, length: 1, precision: 1 };
        arguments.push(coerce(catalog, value, proc.argument_type(arguments.len()).sql_type(), Coercion::Implicit)?);
    }
    Ok(match proc.kind {
        ProcedureKind::Aggregate => BoundCall::Aggregate(proc, arguments, result_type),
        ProcedureKind::Window => BoundCall::Window(proc, arguments),
        ProcedureKind::Function => BoundCall::Scalar(Expr::Call {
            function: proc.into(),
            sql: None,
            nullable: nullable(proc, &arguments),
            operands: arguments.into(),
            return_type: result_type,
        }),
        ProcedureKind::Procedure => unreachable!(),
    })
}

pub(super) fn nullable(routine: Routine, arguments: &[Expr]) -> bool {
    match routine.nullability {
        ResultNullability::Never => false,
        ResultNullability::Propagate => arguments.iter().any(Expr::nullable),
        ResultNullability::Always => true,
    }
}
