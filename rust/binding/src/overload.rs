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
pub use identity::{procedure_input, type_input};

mod record;
pub(crate) use record::{bind_json_rows, whole_row};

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
    // Ordinary arrays store canonical element text with bounds and NULLs.
    // Vectors have a different external representation.
    if to == Oid::TEXT_ARRAY && !matches!(from, Oid::INT2_VECTOR | Oid::OID_VECTOR) {
        if let Some(element) = from.array_element() {
            return allowed(catalog, element, Oid::TEXT, context);
        }
    }
    // Array conversions obey the cast context of their elements.
    if matches!(to, Oid::INT2_ARRAY | Oid::INT4_ARRAY | Oid::INT8_ARRAY)
        && matches!(from, Oid::TEXT_ARRAY | Oid::INT2_ARRAY | Oid::INT4_ARRAY | Oid::INT8_ARRAY)
    {
        if let (Some(source), Some(target)) = (from.array_element(), to.array_element()) {
            return allowed(catalog, source, target, context);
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
        ArgumentConversion::Unknown(target) => coerce(catalog, value, target.sql_type(), Coercion::Implicit),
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
    candidates: Vec<Candidate>,
) -> error::Result<Candidate> {
    // The numeric subset alone cannot disambiguate two unknown operands.
    if matches!(name, CallName::Operator("+" | "-" | "*" | "/")) && inputs == [None, None] {
        return Err(Diagnostic::error(SqlState::AMBIGUOUS_FUNCTION, "operator is not unique").into());
    }
    let mut best = (0, 0);
    let mut matches = Vec::new();
    'candidate: for proc in candidates {
        let mut array_type = None;
        let mut score = (0, 0);
        for (i, &source) in inputs.iter().enumerate() {
            let target = proc.category_type(i);
            let Some(source) = source else {
                // For array || unknown PostgreSQL assumes two arrays.
                if target == Oid::ANYCOMPATIBLE && matches!(name, CallName::Operator(_)) {
                    continue 'candidate;
                }
                continue;
            };
            if target == Oid::ANYCOMPATIBLE {
                if source.category() == "A" { continue 'candidate; }
                if let Some(array) = inputs.iter().flatten().find_map(|ty| ty.array_element()) {
                    if source != array && !allowed(catalog, source, array, Coercion::Implicit)? {
                        continue 'candidate;
                    }
                } else if matches!(name, CallName::Operator(_)) {
                    continue 'candidate;
                }
                continue;
            }
            if target == Oid::ANYARRAY {
                if source.category() != "A" || array_type.is_some_and(|ty| ty != source) {
                    continue 'candidate;
                }
                if let Candidate::Builtin(routine) = &proc {
                    use sql_types::postgres::Comparison::{Ge, Gt, Le, Lt};
                    if matches!(routine.implementation, Implementation::Compare(Ge | Gt | Le | Lt))
                        && !sql_types::postgres::Array::supports_order(source)
                    {
                        continue 'candidate;
                    }
                }
                array_type = Some(source);
                continue;
            }
            if matches!(target, Oid::ANY | Oid::ANYELEMENT)
                || (target == Oid::ANYNONARRAY && source.category() != "A")
                || (target == Oid::ANYCOMPATIBLEARRAY && source.category() == "A")
            {
                continue;
            }
            if source == target {
                score.0 += 1;
            } else if !allowed(catalog, source, target, Coercion::Implicit)? {
                continue 'candidate;
            } else if catalog.preference(target)? == (catalog.preference(source)?.0, true) {
                score.1 += 1;
            }
        }
        if score > best {
            matches.clear();
            best = score;
        }
        if score == best {
            matches.push(proc);
        }
    }
    // For unknown arguments prefer the string category, otherwise require
    // agreement. Within that category prefer its preferred type.
    for (i, input) in inputs.iter().enumerate() {
        if matches.len() <= 1 || input.is_some() {
            continue;
        }
        let types = matches
            .iter()
            .map(|p| catalog.preference(p.category_type(i)))
            .collect::<error::Result<Vec<_>>>()?;
        let category = if types.iter().any(|t| t.0 == b'S') {
            b'S'
        } else if types.iter().all(|t| t.0 == types[0].0) {
            types[0].0
        } else {
            continue;
        };
        let preferred = types.contains(&(category, true));
        let mut it = types.into_iter();
        matches.retain(|_| it.next() == Some((category, preferred)));
    }
    if matches.len() > 1 && inputs.contains(&None) {
        if let Some(known) = inputs.iter().flatten().copied().next() {
            if inputs.iter().flatten().all(|t| *t == known) {
                let mut viable = Vec::new();
                'outer: for p in &matches {
                    for i in 0..inputs.len() {
                        let arg = p.category_type(i);
                        if !allowed(catalog, known, arg, Coercion::Implicit)? {
                            continue 'outer;
                        }
                    }
                    viable.push(p.clone());
                }
                if let [only] = viable.as_slice() {
                    return Ok(only.clone());
                }
            }
        }
    }
    if let [only] = matches.as_slice() {
        return Ok(only.clone());
    }
    if let (CallName::Operator(symbol), [left, right], true) = (name, inputs, matches.is_empty()) {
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
        Some(Implementation::Session(_) | Implementation::ViewDefinition | Implementation::SerialSequence
            | Implementation::JsonField { .. })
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
            if construct == "IN" { SqlState::UNDEFINED_FUNCTION } else { SqlState::DATATYPE_MISMATCH },
            format!("{construct} types cannot be matched"),
        )
    };
    for expr in &values {
        nullable |= expr.nullable();
        let Some(next) = input(expr) else { continue };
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
    let mut operands = values
        .into_iter()
        .zip(&def.args)
        .map(|(v, ty)| coerce(catalog, v, ty.clone(), Coercion::Implicit))
        .collect::<error::Result<Vec<_>>>()?;
    let defaults = def.omitted_arguments(supplied).ok_or_else(sql_error::unsupported)?;
    let body = match &def.body {
        query::FunctionBody::Expression(expr) => Some(expr.as_ref()),
        query::FunctionBody::Block { .. } => None,
    };
    for expr in defaults.iter().chain(body) {
        for oid in expr.called_functions() {
            catalog.require_execute(oid)?;
        }
    }
    operands.extend_from_slice(defaults);
    let result = def.result.clone();
    Ok(Expr::Call {
        function: Function::Sql { oid: def.oid, supplied },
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

pub(crate) fn cast_type_oid(catalog: &dyn Builtins, schema: Option<&str>, name: &str) -> error::Result<Oid> {
    let canonical = match name {
        "char" if schema.is_none() => "bpchar",
        "\"char\"" => "char",
        _ => name,
    };
    catalog.type_oid(schema, canonical)?.ok_or_else(|| {
        Diagnostic::error(SqlState::UNDEFINED_OBJECT, format!("type \"{name}\" does not exist")).into()
    })
}

pub(crate) fn explicit(
    catalog: &dyn Builtins,
    value: Expr,
    schema: Option<&str>,
    name: &str,
    modifiers: &[parser::Node],
) -> error::Result<Expr> {
    let oid = cast_type_oid(catalog, schema, name)?;
    let Some(builtin) = Oid::as_builtin(oid) else {
        if !modifiers.is_empty() {
            return Err(sql_error::unsupported());
        }
        if let Some(domain) = catalog.domain_type(oid)? {
            let input = coerce(catalog, value, domain.base_type().clone(), Coercion::Explicit)?;
            return call(Function::DomainCast(oid), vec![input], domain);
        }
        if let Some(element) = catalog.record_element(oid)? {
            let target = SqlType::record_array(oid, element).ok_or_else(sql_error::unsupported)?;
            return record::array(catalog, value, target, element);
        }
        if catalog.is_enum(oid)? {
            let result = catalog.enum_type(oid)?;
            return call(Function::EnumCast(oid), vec![value], result);
        }
        let target = SqlType::composite(oid).ok_or_else(sql_error::unsupported)?;
        return coerce(catalog, value, target, Coercion::Explicit);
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
    let typmod = match (builtin, sizes.as_slice()) {
        (Oid::TIMESTAMP | Oid::TIMESTAMPTZ, [n]) if (0..=6).contains(n) => *n,
        (Oid::BPCHAR, []) if name == "char" => 5,
        (_, []) => -1,
        (Oid::VARCHAR | Oid::BPCHAR, [n]) if (1..=10_485_760).contains(n) => n + 4,
        (Oid::NUMERIC, [p] | [p, _]) if (1..=65).contains(p) => {
            let scale = sizes.get(1).copied().unwrap_or(0);
            if scale > 30 || scale > *p {
                return Err(invalid().into());
            }
            (p << 16) + scale + 4
        }
        (Oid::NUMERIC, [p] | [p, _]) => {
            let precision = u16::try_from(*p).map_err(|_| invalid())?;
            let scale = i16::try_from(sizes.get(1).copied().unwrap_or(0)).map_err(|_| invalid())?;
            SqlType::numeric(precision, scale)
        }
        _ => None,
    }.ok_or_else(invalid)?;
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

pub(crate) fn array_constructor(catalog: &dyn Builtins, mut values: Vec<Expr>) -> error::Result<Expr> {
    let record = values.iter().filter_map(Expr::try_return_type)
        .find(|ty| ty.is_composite()).map(SqlType::oid);
    let return_type = if let Some(element) = record {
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
        ty.sql_type.oid().array_type().ok_or_else(sql_error::unsupported)?.sql_type()
    };
    Ok(Expr::Call {
        function: Function::ArrayConstructor,
        operands: values.into(),
        return_type,
        nullable: false,
        sql: None,
    })
}

pub(crate) fn infer_array_member(
    catalog: &dyn Builtins,
    array: &mut Expr,
    member: &mut Expr,
) -> error::Result<()> {
    infer_comparison_array(catalog, array, member)?;
    if input(member).is_none() {
        let element = array.sql_type().and_then(|ty| ty.oid().array_element())
            .ok_or_else(|| Diagnostic::error(SqlState::WRONG_OBJECT_TYPE,
                "op ANY/ALL (array) requires array on right side"))?;
        *member = coerce(catalog, std::mem::replace(member, Expr::Null), element.sql_type(), Coercion::Implicit)?;
    }
    Ok(())
}

fn infer_comparison_array(
    catalog: &dyn Builtins,
    array: &mut Expr,
    left: &Expr,
) -> error::Result<()> {
    if matches!(array, Expr::Null | Expr::Parameter(BoundParameter::Prepare { sql_type: None, .. }))
        || matches!(array, Expr::Literal(lit) if lit.form == LiteralForm::Text)
    {
        let element = input(left).unwrap_or(Oid::TEXT);
        let ty = element.array_type().ok_or_else(sql_error::unsupported)?;
        *array = coerce(catalog, std::mem::replace(array, Expr::Null), ty.sql_type(), Coercion::Implicit)?;
    }
    Ok(())
}

pub(crate) fn array_comparison(
    catalog: &dyn Builtins,
    symbol: &str,
    all: bool,
    operands: Vec<Expr>,
) -> error::Result<Expr> {
    let [left, mut array] = <[_; 2]>::try_from(operands).map_err(|_| sql_error::unsupported())?;
    infer_comparison_array(catalog, &mut array, &left)?;
    let element = array.sql_type().and_then(|ty| ty.oid().array_element())
        .ok_or_else(|| Diagnostic::error(SqlState::WRONG_OBJECT_TYPE,
            "op ANY/ALL (array) requires array on right side"))?;
    // Resolve the scalar operator once, retaining its coercion of the left operand.
    let mut probe = call(Function::Cast, vec![Expr::Null], element.sql_type())?;
    if all && symbol == "<>" {
        // For strict equality, x <> ALL(a) is NOT (x = ANY(a)), including
        // empty arrays and unknown results caused by null elements.
        let mut value = left;
        comparison(catalog, sql_types::postgres::Comparison::Ne, &mut value, &mut probe)?;
        if !matches!(element, Oid::TEXT | Oid::UUID | Oid::INT2 | Oid::INT4 | Oid::INT8)
            || probe.sql_type().map(|ty| ty.oid()) != Some(element) {
            return Err(sql_error::unsupported());
        }
        let member = call(Function::ArrayMember, vec![array, value], Oid::BOOL.sql_type())?;
        return Ok(Expr::Predicate(Box::new(query::Predicate::Not(member))));
    }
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
        if let Some(def) = catalog.operator_function(schema, symbol, lhs.oid(), rhs.oid())? {
            return sql_call(catalog, def, vec![left, right]);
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
struct Signature(Candidate);

impl resolve::Signature for Signature {
    fn builtin(&self) -> Option<Routine> {
        match &self.0 {
            Candidate::Builtin(routine) => Some(*routine),
            Candidate::Sql(_) => None,
        }
    }

    fn accepts(&self, count: usize) -> bool {
        match &self.0 {
            Candidate::Builtin(routine) => routine.accepts_arity(count),
            Candidate::Sql(def) => def.omitted_arguments(count).is_some(),
        }
    }

    fn input_type(&self, index: usize) -> Oid {
        match &self.0 {
            Candidate::Builtin(routine) => routine.argument_type(index),
            Candidate::Sql(def) => def.args[index].oid(),
        }
    }

    fn category_type(&self, index: usize) -> Oid {
        self.0.category_type(index)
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

pub(super) fn bind_function(
    catalog: &dyn Builtins,
    syntax: &crate::function::CallInput<'_>,
    values: Vec<Expr>,
) -> error::Result<Expr> {
    bind_at(catalog, schema, name, values, &[])
}

fn interval_arguments(values: Vec<Expr>, source: &[parser::Node]) -> error::Result<Vec<Expr>> {
    const NAMES: [&str; 7] = ["years", "months", "weeks", "days", "hours", "mins", "secs"];
    let mut slots = vec![None; NAMES.len()];
    let mut named = false;
    for (i, value) in values.into_iter().enumerate() {
        let slot = if let Some((name, _)) = source.get(i).and_then(parser::Node::named_argument) {
            named = true;
            NAMES.iter().position(|n| n.as_bytes() == name)
        } else {
            if named {
                return Err(Diagnostic::error(SqlState::SYNTAX_ERROR,
                    "positional argument cannot follow named argument").into());
            }
            Some(i)
        };
        let Some(slot) = slot.filter(|i| *i < NAMES.len()) else {
            return Err(Diagnostic::error(SqlState::UNDEFINED_FUNCTION,
                "function make_interval with the given arguments does not exist").into());
        };
        if slots[slot].replace(value).is_some() {
            return Err(Diagnostic::error(SqlState::SYNTAX_ERROR,
                format!(r#"argument name "{}" used more than once"#, NAMES[slot])).into());
        }
    }
    Ok(slots.into_iter().map(|item| item.unwrap_or(Expr::SignedInteger {
        value: 0, length: 1, precision: 1,
    })).collect())
}

pub(crate) fn bind_at(
    catalog: &dyn Builtins,
    schema: Option<&str>,
    name: CallName<'_>,
    values: Vec<Expr>,
    source: &[parser::Node],
) -> error::Result<Expr> {
    let values = if matches!(schema, None | Some("pg_catalog")) && matches!(name, CallName::Function("make_interval")) {
        interval_arguments(values, source)?
    } else {
        if source.iter().any(|node| node.named_argument().is_some()) {
            return Err(sql_error::unsupported());
        }
        let mut values = values;
        if matches!(schema, None | Some("pg_catalog"))
            && matches!(name, CallName::Function("jsonb_set")) && values.len() == 3
        {
            values.push(Expr::Boolean(true));
        }
        values
    };
    if let (None, CallName::Function(label @ ("greatest" | "least"))) = (schema, name) {
        if values.is_empty() { return Err(sql_error::syntax()); }
        let mut values = values;
        let greatest = label == "greatest";
        let ty = common(catalog, &mut values, if greatest { "GREATEST" } else { "LEAST" })?;
        let nullable = values.iter().all(|value| value.nullable());
        return Ok(Expr::Call {
            sql: None, function: Function::Extremum { greatest }, operands: values.into(),
            return_type: ty.sql_type, nullable,
        });
    }
    let inputs: Vec<_> = values.iter().map(input).collect();
    let candidates = match name {
        CallName::Function(name) => {
            let mut candidates = catalog.function_candidates(schema, name, &inputs)?;
            for candidate in &candidates {
                let valid = match candidate {
                    Candidate::Sql(f) => (f.args.len() - f.defaults.len()..=f.args.len()).contains(&values.len()),
                    Candidate::Builtin(p) => {
                        (p.args.len() == values.len() || p.variadic_any())
                            && p.result.is_builtin()
                            && p.args.iter().all(|arg| arg.is_builtin())
                    }
                };
                if !valid {
                    return Err(sql_error::unsupported());
                }
            }
            candidates.retain(|candidate| {
                values.iter().enumerate().all(|(i, v)| {
                    let actual = v.sql_type().filter(|t| t.base_type().builtin().is_none());
                    match candidate {
                        Candidate::Sql(f) if f.args[i].builtin().is_none() => {
                            actual.is_some_and(|t| t.oid() == f.args[i].oid()) || matches!(v, Expr::Null)
                        }
                        Candidate::Sql(_) => actual.is_none(),
                        Candidate::Builtin(p) => {
                            actual.is_none()
                                || matches!(
                                    p.parameter(i),
                                    Oid::ANY | Oid::ANYELEMENT | Oid::ANYNONARRAY | Oid::RECORD
                                )
                        }
                    }
                })
            });
            candidates
        }
        CallName::Operator(_) => {
            catalog.candidates(name, &inputs)?.into_iter().map(Candidate::Builtin).collect()
        }
    };
    // Exact pg_proc signatures precede the type-name form of a cast.
    if let (CallName::Function(name), [input]) = (name, inputs.as_slice()) {
        let exact = candidates.iter().any(|p| Some(p.category_type(0)) == *input);
        if !exact && catalog.builtin_namespace(schema)? {
            if let Some(ty) = catalog.lookup_type(name)?.filter(|ty| !ty.pseudo()) {
                let ty = ty.as_builtin().ok_or_else(sql_error::unsupported)?;
                return coerce(
                    catalog,
                    values.into_iter().next().unwrap(),
                    ty.sql_type(),
                    Coercion::Explicit,
                );
            }
        }
    }
    let proc = match select(catalog, name, &inputs, candidates)? {
        Candidate::Builtin(p) => p,
        Candidate::Sql(def) => {
            // Expand only after overload resolution. Defaults are bound
            // expressions evaluated at each call, not cached scalar results.
            let missing = def.args.len() - values.len();
            let operands = values.into_iter()
                .chain(def.defaults[def.defaults.len() - missing..].iter().cloned())
                .zip(&def.args)
                .map(|(v, ty)| coerce(catalog, v, ty.clone(), Coercion::Implicit))
                .collect::<error::Result<_>>()?;
            let result = def.result.clone();
            return Ok(Expr::Call {
                function: Function::Sql(def.oid),
                return_type: result,
                operands,
                nullable: true,
                sql: Some(def),
            });
        }
    };
    if proc.implementation == Implementation::ReferentialTrigger {
        return Err(Diagnostic::error(
            SqlState::TRIGGER_PROTOCOL_VIOLATED,
            format!(r#"function "{}" was not called by trigger manager"#, proc.name),
        )
        .into());
    }
    if proc.implementation == Implementation::TypeOf {
        let source = inputs[0].unwrap_or(Oid::UNKNOWN);
        if source == Oid::UNKNOWN && matches!(values[0], Expr::Parameter(_)) {
            return Err(Diagnostic::error(
                SqlState::TRIGGER_PROTOCOL_VIOLATED,
                format!(r#"function "{}" was not called by trigger manager"#, proc.name),
            ).into());
        }
    }
    let allow_type_name = syntax.scalar_arguments().is_some() && catalog.builtin_namespace(syntax.schema)?;
    let resolved = resolve::function_candidates(catalog, name, &inputs, allow_type_name, candidates)
        .map_err(|error| resolution_error(error, CallName::Function(name), &inputs))?;
    let selected = match resolved {
        FunctionMatch::TypeCast(target) => {
            let builtin = target.as_builtin().ok_or_else(sql_error::unsupported)?;
            let target = result_collation(builtin.sql_type(), values.iter())?;
            let value = values.into_iter().next().ok_or_else(sql_error::unsupported)?;
            return coerce(catalog, value, target, Coercion::Explicit).map(BoundCall::Scalar);
        }
        FunctionMatch::Routine(selected) => selected,
    };
    let routine = match selected.routine.0 {
        Candidate::Builtin(routine) => routine,
        Candidate::Sql(def) => return sql_call(catalog, def, values).map(BoundCall::Scalar),
    };
    if routine.kind == ProcedureKind::Procedure {
        return Err(Diagnostic::error(SqlState::WRONG_OBJECT_TYPE, format!("{name} is a procedure")).into());
    }
    catalog.require_execute(routine.oid)?;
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
    // A compatible array argument need not also be the result type.
    // Only the polymorphic arguments participate (not e.g. a start index).
    let compatible_array = if proc.args.contains(&Oid::ANYCOMPATIBLEARRAY) {
        let mut arrays = proc.args.iter().zip(&inputs)
            .filter_map(|(arg, ty)| (*arg == Oid::ANYCOMPATIBLEARRAY).then_some(*ty).flatten());
        let ty = arrays.next().or_else(|| proc.args.iter().zip(&inputs).find_map(|(arg, ty)| {
            if *arg == Oid::ANYCOMPATIBLE { ty.and_then(Oid::array_type) } else { None }
        })).unwrap_or(Oid::TEXT_ARRAY);
        if arrays.any(|other| other != ty) { return Err(sql_error::unsupported()); }
        Some(ty)
    } else {
        None
    };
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
        Oid::ANYELEMENT => inputs[0].and_then(Oid::array_element).ok_or_else(sql_error::unsupported)?,
        Oid::ANYCOMPATIBLEARRAY => compatible_array.ok_or_else(sql_error::unsupported)?,
        ty => ty,
    };
    let result_type = result_collation(result.sql_type(), values.iter())?;
    let operands = values
        .into_iter()
        .enumerate()
        .map(|(i, value)| {
            let target = &proc.parameter(i);
            if *target == Oid::ANY {
                match value {
                    Expr::Parameter(BoundParameter::Prepare { index, sql_type: None }) => Err(Diagnostic::error(
                        SqlState::INDETERMINATE_DATATYPE,
                        format!("could not determine data type of parameter ${}", index + 1),
                    ).into()),
                    Expr::Null => coerce(catalog, value, Oid::TEXT.sql_type(), Coercion::Implicit),
                    _ => Ok(value),
                }
            } else if *target == Oid::ANYCOMPATIBLE {
                let element = compatible_array.and_then(Oid::array_element).ok_or_else(sql_error::unsupported)?;
                coerce(catalog, value, element.sql_type(), Coercion::Implicit)
            } else if *target == Oid::ANYCOMPATIBLEARRAY {
                let array = compatible_array.ok_or_else(sql_error::unsupported)?;
                coerce(catalog, value, array.sql_type(), Coercion::Implicit)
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
    if proc.implementation.is_aggregate() {
        return Ok(Expr::Aggregate(Box::new(query::Aggregate {
            filter: None,
            function: match proc.implementation {
                Implementation::StringAgg => query::AggregateFunction::StringAgg,
                Implementation::JsonbObjectAgg => query::AggregateFunction::JsonbObjectAgg,
                Implementation::JsonbAgg => query::AggregateFunction::JsonbAgg,
                Implementation::BoolAnd => query::AggregateFunction::BoolAnd,
                Implementation::BoolOr => query::AggregateFunction::BoolOr,
                Implementation::Every => query::AggregateFunction::Every,
                Implementation::ArrayAgg => query::AggregateFunction::ArrayAgg,
                _ => unreachable!("classified aggregate"),
            },
            distinct: false,
            arguments: operands,
            order: Vec::new(),
            return_type: Some(result_type),
            nullable: true,
            display_width: catalog_types::ColumnWidth::Default,
        })));
    }
}
