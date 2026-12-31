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

use parser::{BinaryOperator, Node};

use crate::namespace::Namespace;
use crate::boolean::offset;
use crate::scalar::{OperandInput, MAX_EXPRESSION_DEPTH};
use crate::type_rules::{bind_comparison, bind_membership_item, bind_membership_subject, bind_range, membership_comparison_type};
use crate::{
    ColumnScope, Expr,
    BindingContext, ColumnRef,
};

pub use query::Comparison;

pub use query::LogicalOperator;

pub use query::Predicate;

pub(crate) fn comparison(operator: BinaryOperator) -> Option<Comparison> {
    Some(match operator {
        BinaryOperator::Equal => Comparison::Eq,
        BinaryOperator::NullSafeEqual => Comparison::NullSafeEq,
        BinaryOperator::NotEqual => Comparison::Ne,
        BinaryOperator::Less => Comparison::Lt,
        BinaryOperator::LessEqual => Comparison::Le,
        BinaryOperator::Greater => Comparison::Gt,
        BinaryOperator::GreaterEqual => Comparison::Ge,
        _ => return None,
    })
}

// Close a parenthesized operand after reading end_input leaves. Inner
// groups have already been reduced to one value on the output stack.
pub(crate) struct LogicalGroup {
    end_input: usize,
    first_output: usize,
}

pub(crate) trait BindPredicate: Sized {
    fn like(
        operands: [Expr; 2],
        escape: Option<Expr>,
        negated: bool,
        binary_pattern: bool,
        insensitive: bool,
        context: BindingContext<'_>,
    ) -> Option<Self>;
    fn null_test(
        operand: Expr, negated: bool, location: ColumnScope, scope: &Namespace<'_, '_>,
        sql_auto_is_null: bool, catalog: &dyn crate::BindingCatalog,
    ) -> error::Result<Self>;
}

impl BindPredicate for Predicate {
    fn like(
        [subject, pattern]: [Expr; 2],
        escape: Option<Expr>,
        negated: bool,
        binary_pattern: bool,
        insensitive: bool,
        context: BindingContext<'_>,
    ) -> Option<Self> {
        let literal = |bytes: &'static [u8]| {
            crate::scalar::text_literal(bytes.into(), context.cast_default_collation, crate::LiteralForm::Text)
        };
        let escape = if let Some(escape) = escape {
            escape
        } else {
            // Binary patterns in this mode require a replacement function.
            let no_backslash_escapes = context.no_backslash_escapes && !context.catalog_types;
            if no_backslash_escapes && binary_pattern {
                return None;
            }
            literal(if no_backslash_escapes { b"" } else { b"\\" })?
        };
        if [&subject, &pattern, &escape].iter().any(|value| value.value_width() != 1) {
            return None;
        }
        let predicate = Self::Like { operands: [subject, pattern, escape], insensitive };
        Some(if negated {
            Self::Not(Expr::Predicate(Box::new(predicate)))
        } else {
            predicate
        })
    }

    fn null_test(
        operand: Expr, negated: bool, location: ColumnScope, scope: &Namespace<'_, '_>,
        sql_auto_is_null: bool, catalog: &dyn crate::BindingCatalog,
    ) -> error::Result<Self> {
        // IS NULL supplies no type, even if a later occurrence of the same
        // parameter acquires one from a comparison.
        if let (Some(types), Expr::Parameter(query::BoundParameter::Prepare { index, sql_type: None })) =
            (catalog.builtins(), &operand)
        {
            types.parameter_inference().record_untyped(*index);
        }
        let column = match &operand {
            Expr::Column(ColumnRef::Column(reference)) if location == ColumnScope::Where && !negated => {
                let table = &scope.tables[reference.relation.0];
                match table.relation {
                    crate::RangeTableEntry::Table(_) => table.columns.iter().find(|column| Some(crate::CatalogColumnId(column.id)) == reference.catalog_id()),
                    _ => None,
                }
            }
            _ => None,
        };
        if column.is_some_and(|column| column.auto_increment) {
            return Ok(Self::AutoIncrementNullTest { operand, match_last_insert_id: sql_auto_is_null });
        }
        // Stored predicates can run without a session or catalog at evaluation time.
        let row_width = match &operand {
            Expr::Call {
                function: query::Function::Record | query::Function::RecordLiteral | query::Function::WholeRow(..),
                operands, ..
            } => Some(operands.len()),
            _ => match operand.sql_type() {
                Some(ty) if ty.base_type().is_composite() => {
                    let types = catalog.builtins().ok_or_else(sql_error::unsupported)?;
                    Some(types.composite_fields(ty.base_type().oid())?.len())
                }
                _ => None,
            },
        };
        Ok(Self::NullTest { operand, negated, row_width })
    }

}

// PostgreSQL resolves row membership as a disjunction of row equalities.
// Keep each comparison scalar so mixed types, collations and NULL fields
// behave the same in stored expressions and in ordinary query predicates.
fn row_membership(
    catalog: &dyn crate::catalog::Builtins,
    subject: &[Expr],
    values: Vec<Expr>,
    negated: bool,
) -> error::Result<Option<Predicate>> {
    let (comparison, inner, outer) = if negated {
        (Comparison::Ne, LogicalOperator::Or, LogicalOperator::And)
    } else {
        (Comparison::Eq, LogicalOperator::And, LogicalOperator::Or)
    };
    let mut rows = Vec::with_capacity(values.len());
    for value in values {
        let Expr::Row(fields) = value else { return Ok(None) };
        if subject.len() != fields.len() {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::SYNTAX_ERROR,
                "unequal number of entries in row expressions").into());
        }
        let mut operands = Vec::with_capacity(fields.len());
        for (mut left, mut right) in subject.iter().cloned().zip(fields) {
            crate::type_rules::explicit_collation([&left, &right])?;
            let operator = crate::overload::comparison(catalog, comparison, &mut left, &mut right)?;
            operands.push(Expr::Predicate(Box::new(Predicate::Compare {
                operator,
                comparison_type: crate::type_rules::postgres_comparison_type(&left, &right),
                left,
                right,
            })));
        }
        rows.push(Expr::Predicate(Box::new(Predicate::Logical { operator: inner, operands })));
    }
    Ok(Some(Predicate::Logical { operator: outer, operands: rows }))
}

pub(crate) enum QuantifiedOperator<'sql> {
    Comparison(Comparison),
    Membership(Comparison),
    Named(Option<&'sql str>, &'sql str),
}

pub(crate) enum PredicateInput<'sql> {
    NullTest(OperandInput<'sql>, bool),
    RowNullTest(&'sql [Node], bool),
    BooleanTest(OperandInput<'sql>, Option<bool>, bool, usize),
    Compare(Comparison, [OperandInput<'sql>; 2], Option<usize>),
    Like {
        operands: [OperandInput<'sql>; 2],
        escape: Option<OperandInput<'sql>>,
        negated: bool,
        binary_pattern: bool,
        insensitive: bool,
        position: usize,
    },
    Logical(LogicalOperator, Vec<(OperandInput<'sql>, usize)>, Vec<LogicalGroup>),
    Not(OperandInput<'sql>, Option<usize>),
    Between([OperandInput<'sql>; 3], bool, bool),
    Membership(OperandInput<'sql>, Vec<OperandInput<'sql>>, bool, Option<usize>),
    Exists(&'sql Node),
    QueryComparison(QuantifiedOperator<'sql>, OperandInput<'sql>, &'sql Node, bool, Option<usize>),
    Truth(OperandInput<'sql>, usize),
}

impl<'sql> PredicateInput<'sql> {
    pub(crate) fn read(node: &'sql Node, context: BindingContext<'_>, depth: usize) -> Option<Self> {
        if depth >= MAX_EXPRESSION_DEPTH {
            return None;
        }
        let read = |operand| OperandInput::read_operand(operand, context, depth + 1);
        if let Some(like) = node.like_expression() {
            return Some(Self::Like {
                operands: [read(like.subject)?, read(like.pattern)?],
                escape: match like.escape {
                    Some(escape) => Some(read(escape)?),
                    None => None,
                },
                negated: like.negated,
                binary_pattern: like.binary_pattern,
                position: offset(node),
                insensitive: like.insensitive,
            });
        }
        if let Some(query) = node.exists_query() {
            return Some(Self::Exists(query));
        }
        if let Some((subject, query, negated)) = node.membership_subquery() {
            return Some(Self::QueryComparison(
                QuantifiedOperator::Membership(if negated { Comparison::Ne } else { Comparison::Eq }),
                OperandInput::read_membership_operand(subject, context, depth + 1)?,
                query, !negated, node.membership_offset(),
            ));
        }
        if let Some((subject, negated)) = node.null_test() {
            if context.catalog_types {
                if let Some(path) = subject.row_wildcard().filter(|path| !path.is_empty()) {
                    return Some(Self::RowNullTest(path, negated));
                }
            }
            return Some(Self::NullTest(read(subject)?, negated));
        }
        if context.catalog_types {
            if let Some((subject, expected, negated)) = node.boolean_test() {
                return Some(Self::BooleanTest(read(subject)?, Some(expected), negated, offset(subject)));
            }
            if node.kind() == parser::NodeKind::Is && parser::expression::is_test(node).kind() == parser::NodeKind::DefaultNull {
                let subject = parser::expression::predicate_subject(node);
                return Some(Self::BooleanTest(read(subject)?, None,
                    parser::expression::predicate_negated(node), offset(subject)));
            }
        }
        if let Some(operand) = node.logical_negation() {
            let distinct = context.catalog_types
                && matches!(
                    operand.binary_expression(),
                    Some((BinaryOperator::NullSafeEqual, ..))
                );
            return Some(Self::Not(
                read(operand)?,
                (!distinct).then(|| offset(operand)),
            ));
        }
        if let Some((subject, lower, upper, negated)) = node.between_expression() {
            return Some(Self::Between(
                [read(subject)?, read(lower)?, read(upper)?],
                negated, parser::expression::between_symmetric(node),
            ));
        }
        if let Some((subject, values, negated)) = node.membership_list() {
            let read = |operand| OperandInput::read_membership_operand(operand, context, depth + 1);
            let values = values.iter().map(read).collect::<Option<Vec<_>>>()?;
            let subject = read(subject)?;
            return (!values.is_empty()).then_some(Self::Membership(subject, values, negated, node.membership_offset()));
        }
        if let Some((schema, symbol, [left, right])) = node.qualified_operator() {
            let (query, any, offset) = right.quantified_subquery()?;
            return Some(Self::QueryComparison(
                QuantifiedOperator::Named((!schema.is_empty()).then_some(schema), symbol),
                OperandInput::read_membership_operand(left, context, depth + 1)?,
                query, any, Some(offset),
            ));
        }
        let (operator, left, right) = node.binary_expression()?;
        let logical = match operator {
            BinaryOperator::LogicalAnd => Some(LogicalOperator::And),
            BinaryOperator::LogicalOr => Some(LogicalOperator::Or),
            BinaryOperator::LogicalXor => Some(LogicalOperator::Xor),
            _ => None,
        };
        if let Some(logical) = logical {
            // The parser balances ordinary chains. PostgreSQL extends a
            // left-hand subchain but retains explicit groups on the right.
            // Read all leaves at the same depth, recording group boundaries
            // in postorder instead of recursing through every parenthesis.
            enum Step<'a> {
                Visit(&'a Node, bool),
                Close(usize),
            }
            let mut pending = vec![Step::Visit(right, false), Step::Visit(left, true)];
            let mut operands = Vec::new();
            let mut groups = Vec::new();
            let mut outputs = 0;
            while let Some(step) = pending.pop() {
                match step {
                    Step::Close(first_output) => {
                        groups.push(LogicalGroup { end_input: operands.len(), first_output });
                        outputs = first_output + 1;
                    }
                    Step::Visit(node, first) => {
                        if let Some((_, left, right)) = node.binary_expression()
                            .filter(|(kind, ..)| *kind == operator && logical != LogicalOperator::Xor)
                        {
                            let nested = context.preserve_boolean_groups && !first
                                && node.kind() == parser::NodeKind::Parenthesized;
                            if nested { pending.push(Step::Close(outputs)); }
                            pending.extend([Step::Visit(right, false), Step::Visit(left, first || nested)]);
                        } else {
                            operands.push((read(node)?, offset(node)));
                            outputs += 1;
                        }
                    }
                }
            }
            return Some(Self::Logical(logical, operands, groups));
        }
        let comparison = comparison(operator)?;
        if let Some((query, any, offset)) = right.quantified_subquery() {
            Some(Self::QueryComparison(
                QuantifiedOperator::Comparison(comparison), OperandInput::read_membership_operand(left, context, depth + 1)?,
                query, any, Some(offset),
            ))
        } else if comparison != Comparison::NullSafeEq
            && (left.scalar_query().is_some() || right.scalar_query().is_some())
        {
            let operand = |node| OperandInput::read_membership_operand(node, context, depth + 1);
            Some(Self::Compare(comparison, [operand(left)?, operand(right)?], node.binary_operator_offset()))
        } else {
            Some(Self::Compare(comparison, [read(left)?, read(right)?], node.binary_operator_offset()))
        }
    }

    pub(crate) fn any_operand(&self, test: impl Fn(&OperandInput<'sql>) -> bool) -> bool {
        match self {
            Self::RowNullTest(path, _) => test(&OperandInput::Column(path)),
            Self::BooleanTest(operand, ..) | Self::NullTest(operand, _) | Self::Not(operand, _) | Self::Truth(operand, _) => test(operand),
            Self::Compare(_, operands, _) => operands.iter().any(test),
            Self::Like { operands, escape, .. } => operands.iter().any(&test) || escape.iter().any(test),
            Self::Logical(_, operands, _) => operands.iter().any(|(arg, _)| test(arg)),
            Self::Between(operands, ..) => operands.iter().any(test),
            Self::Membership(subject, values, ..) => test(subject) || values.iter().any(test),
            Self::Exists(_) => false,
            Self::QueryComparison(_, subject, _, _, _) => test(subject),
        }
    }

    pub(crate) fn references_column(&self) -> bool {
        self.any_operand(OperandInput::references_column)
    }

    pub(crate) fn membership_size(&self) -> usize {
        match self {
            Self::Membership(_, values, ..) => values.len(),
            Self::Logical(_, operands, _) => operands.iter().map(|(arg, _)| arg.membership_size()).sum(),
            _ => 0,
        }
    }

    pub(crate) fn bind(
        &self,
        scope: &Namespace<'_, 'sql>,
        context: BindingContext<'_>,
        location: ColumnScope,
        parameters: &dyn crate::BindingCatalog,
    ) -> error::Result<Option<Predicate>> {
        macro_rules! bind {
            ($expr:expr) => {
                match $expr.bind(scope, context, location, parameters)? {
                    Some(value) => value,
                    None => return Ok(None),
                }
            };
        }
        let boolean = |expr: Expr, label: &str, position: usize| {
            match parameters.builtins() {
                Some(catalog) => crate::boolean::coerce(catalog, expr, label, position),
                None => Ok(expr),
            }
        };
        let predicate = match self {
            Self::RowNullTest(path, negated) => {
                // Row IS NULL and IS NOT NULL both require every field to
                // satisfy the test. A mix of nulls and values matches neither.
                let test = |column| Expr::Predicate(Box::new(Predicate::NullTest {
                    operand: Expr::Column(column), negated: *negated, row_width: None,
                }));
                let operands: Vec<_> = {
                    let Some(table) = crate::namespace::qualified_table(path, scope, context)? else {
                        return Ok(None);
                    };
                    table.columns.iter().filter(|c| c.visibility == crate::ColumnVisibility::Visible)
                        .map(|c| test(ColumnRef::Column(table.column_ref(c)))).collect()
                };
                if operands.is_empty() { return Ok(None); }
                Predicate::Logical { operator: LogicalOperator::And, operands }
            }
            Self::NullTest(value, negated) => {
                Predicate::null_test(bind!(value), *negated, location, scope, context.sql_auto_is_null, parameters)?
            }
            Self::BooleanTest(value, expected, negated, pos) => {
                let label = match (expected, negated) {
                    (Some(true), false) => "IS TRUE",
                    (Some(true), true) => "IS NOT TRUE",
                    (Some(false), false) => "IS FALSE",
                    (Some(false), true) => "IS NOT FALSE",
                    (None, false) => "IS UNKNOWN",
                    (None, true) => "IS NOT UNKNOWN",
                };
                let left = boolean(bind!(value), label, *pos)?;
                let Some(expected) = expected else {
                    return Ok(Some(Predicate::null_test(left, *negated, location, scope, context.sql_auto_is_null, parameters)?));
                };
                let test = Predicate::Compare {
                    operator: query::ComparisonOperator::BooleanTest,
                    comparison_type: query::ComparisonType::Value,
                    left,
                    right: Expr::Boolean(*expected),
                };
                if *negated { Predicate::Not(Expr::Predicate(Box::new(test))) } else { test }
            }
            Self::Truth(value, pos) => match boolean(bind!(value), condition_label(location), *pos)? {
                Expr::Predicate(predicate) => *predicate,
                value => Predicate::Truth(value),
            },
            Self::Not(value, pos) => {
                let value = bind!(value);
                let value = match pos {
                    Some(pos) => boolean(value, "NOT", *pos)?,
                    None => value,
                };
                if let Expr::Predicate(test) = &value {
                    if let Predicate::Exists { query, negated } = test.as_ref() {
                        return Ok(Some(Predicate::Exists { query: query.clone(), negated: !negated }));
                    }
                }
                Predicate::Not(value)
            }
            Self::Exists(syntax) => {
                let Some(query) = crate::namespace::bind_subquery(
                    syntax, scope, context, location, parameters, crate::QueryUse::Exists, None,
                )? else { return Ok(None); };
                Predicate::Exists { query, negated: false }
            }
            Self::QueryComparison(operator, subject, syntax, any, offset) => {
                let Some(mut left) = subject.bind_comparison_operand(scope, context, location, parameters)? else {
                    return Ok(None);
                };
                let Some(mut query) = crate::namespace::bind_subquery(
                    syntax, scope, context, location, parameters, crate::QueryUse::Set,
                    (!context.catalog_types).then(|| left.value_width()),
                )? else { return Ok(None); };
                if query.value_width() != left.value_width() {
                    let message = if query.value_width() < left.value_width() {
                        "subquery has too few columns"
                    } else {
                        "subquery has too many columns"
                    };
                    let error = sql_error::Diagnostic::error(sql_error::SqlState::SYNTAX_ERROR, message);
                    return Err(crate::diagnostic::locate(error.into(), *offset));
                }
                // A one-field ROW compares its field with the only output
                // column. That field may itself be a composite value.
                if let Expr::Row(fields) = &mut left {
                    if fields.len() == 1 {
                        left = fields.remove(0);
                    }
                }
                let operator = match operator {
                    QuantifiedOperator::Named(schema, symbol) => {
                        let Some(catalog) = parameters.builtins() else { return Ok(None) };
                        let (Some(a), Some(b)) = (left.sql_type(), query.sql_type()) else { return Ok(None) };
                        let Some((operator, query::Candidate::Sql(def))) =
                            catalog.operator_function(*schema, symbol, a.oid(), b.oid())? else { return Ok(None) };
                        if def.returns_set || def.result.oid() != sql_types::Oid::BOOL { return Ok(None); }
                        catalog.require_execute(def.oid)?;
                        query::ComparisonOperator::NamedComparison { operator, procedure: def.comparison_procedure() }
                    }
                    QuantifiedOperator::Comparison(op) | QuantifiedOperator::Membership(op) => match parameters.builtins() {
                        Some(catalog) if left.value_width() == 1 && *op != Comparison::NullSafeEq => {
                            // NOT IN first resolves the equality of the original
                            // IN test, before lowering to its negated ALL form.
                            if matches!(operator, QuantifiedOperator::Membership(Comparison::Ne)) {
                                crate::overload::comparison(catalog, Comparison::Eq, &mut left, &mut query)
                                    .map_err(|err| crate::diagnostic::locate(err, *offset))?;
                            }
                            crate::overload::comparison(catalog, *op, &mut left, &mut query)
                                .map_err(|err| crate::diagnostic::locate(err, *offset))?
                        }
                        Some(catalog) if matches!(left, Expr::Row(_)) => {
                            // Keep a common catalog procedure when possible.
                            // For mixed builtins the row executor compares each
                            // field in its own domain. Ordered rows still require
                            // orderable fields for lexicographic comparison.
                            let Expr::Row(fields) = &mut left else { unreachable!() };
                            let Expr::Subquery { index, .. } = &query else { return Ok(None) };
                            let Some(frame) = scope.query else { return Ok(None) };
                            let children = frame.state.subqueries.borrow();
                            let output = &children[*index].projection;
                            let mut common = None;
                            let mut uniform = true;
                            let mut native = true;
                            let mut needs_declaration = false;
                            for (field, target) in fields.iter_mut().zip(output) {
                                let declared = target.sql_type.as_ref().filter(|ty| !ty.base_type().oid().is_builtin());
                                if let Some(ty) = declared {
                                    needs_declaration = true;
                                    if crate::operand::input(field).is_none() {
                                        *field = crate::overload::coerce(catalog, std::mem::replace(field, Expr::Null),
                                            ty.clone(), sql_types::postgres::routines::Coercion::Implicit)?;
                                    }
                                }
                                let pair = [field.sql_type(), target.sql_type.clone()].map(|t| t.map(|t| t.oid()));
                                let selected = crate::overload::comparison_routine(catalog, *op, pair)?;
                                let procedure = query::ProcedureRef::from(selected);
                                let integers = pair.iter().all(|ty| matches!(ty,
                                    Some(sql_types::Oid::INT2 | sql_types::Oid::INT4 | sql_types::Oid::INT8)));
                                let booleans = matches!(op, Comparison::Eq | Comparison::Ne)
                                    && pair == [Some(sql_types::Oid::BOOL); 2];
                                native &= (integers || booleans || (declared.is_some() && pair[0] == pair[1]))
                                    && procedure.operator.and_then(sql_types::postgres::builtins::operator)
                                        .is_some_and(|o| o.procedure.oid == procedure.oid && o.procedure.comparison == Some(*op));
                                uniform &= common.replace(procedure).is_none_or(|prev| prev == procedure);
                            }
                            // A polymorphic procedure alone does not identify the
                            // concrete type needed to compare each field.
                            if uniform && !needs_declaration {
                                query::ComparisonOperator::Catalog(common.ok_or_else(sql_error::unsupported)?)
                            } else if native {
                                query::ComparisonOperator::Native(*op)
                            } else {
                                return Ok(None);
                            }
                        }
                        _ => crate::comparison::resolve(parameters, *op, &left, &query)?,
                    },
                };
                Predicate::Compare {
                    operator,
                    comparison_type: query::ComparisonType::Value,
                    left,
                    right: Expr::Quantified { query: Box::new(query), any: *any },
                }
            }
            Self::Compare(operator, [left, right], offset) => {
                let row_comparison = matches!(left, OperandInput::Subquery(_) | OperandInput::Row(_))
                    && matches!(right, OperandInput::Subquery(_) | OperandInput::Row(_));
                let (mut left, mut right) = if row_comparison {
                    let Some(left) = left.bind_comparison_operand(scope, context, location, parameters)? else {
                        return Ok(None);
                    };
                    let Some(right) = right.bind_comparison_operand(scope, context, location, parameters)? else {
                        return Ok(None);
                    };
                    if matches!((&left,&right),(Expr::Row(a),Expr::Row(b)) if a.is_empty() && b.is_empty())
                    {
                        let error = sql_error::Diagnostic::error(
                            sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                            "cannot compare rows of zero length",
                        );
                        return Err(crate::diagnostic::locate(error.into(), *offset));
                    }
                    if let (Some(catalog), Expr::Row(fields), Expr::Subquery { index, .. }) =
                        (parameters.builtins(), &left, &right)
                    {
                        let Some(frame) = scope.query else { return Ok(None) };
                        let children = frame.state.subqueries.borrow();
                        let output = &children[*index].projection;
                        if fields.len() != output.len() {
                            let count = if output.len() > fields.len() { "many" } else { "few" };
                            return Err(crate::diagnostic::locate(sql_error::Diagnostic::error(
                                sql_error::SqlState::SYNTAX_ERROR, format!("subquery has too {count} columns"),
                            ).into(), *offset));
                        }
                        let Expr::Row(fields) = left else { unreachable!() };
                        let (left, right) = if fields.len() == 1 {
                            (fields.into_iter().next().unwrap(), right)
                        } else {
                            // The subplan runs once. Field references read the same
                            // result slot, including a NULL slot for an empty result.
                            let mut row = right;
                            let Expr::Subquery { width, return_type, .. } = &mut row else { unreachable!() };
                            let types = output.iter().map(|column| {
                                column.sql_type.clone().or_else(|| column.expression.sql_type())
                                    .ok_or_else(sql_error::unsupported)
                            }).collect::<error::Result<Vec<_>>>()?;
                            *width = 1;
                            *return_type = sql_types::SqlType::anonymous_record(types.iter().enumerate()
                                .map(|(i, ty)| (format!("f{}", i + 1), ty.clone())).collect());
                            let values = types.into_iter().enumerate().map(|(i, ty)|
                                crate::overload::call(query::Function::Field(i), vec![row.clone()], ty)
                            ).collect::<error::Result<Vec<_>>>()?;
                            (crate::overload::anonymous_record(fields)?, crate::overload::anonymous_record(values)?)
                        };
                        return catalog_comparison(catalog, *operator, left, right)
                            .map_err(|err| crate::diagnostic::locate(err, *offset)).map(Some);
                    }
                    if left.value_width() != right.value_width() {
                        return Ok(None);
                    }
                    (left, right)
                } else {
                    (bind!(left), bind!(right))
                };
                // A bare NULL in IS [NOT] DISTINCT FROM denotes a scalar null
                // test. Typed nulls continue through operator resolution.
                if !row_comparison && *operator == Comparison::NullSafeEq
                    && (matches!(left, Expr::Null) || matches!(right, Expr::Null))
                    && [&left, &right].iter().all(|v| !matches!(v, Expr::Row(_))
                        && !v.try_return_type().is_some_and(|t|
                            t.base_type().is_composite() || t.base_type().oid() == sql_types::Oid::RECORD)) {
                    let operand = if matches!(left, Expr::Null) { right } else { left };
                    return Ok(Some(Predicate::NullTest { operand, negated: false, row_width: None }));
                }
                if let Some(catalog) = parameters.builtins().filter(|_| !row_comparison) {
                    if *operator != Comparison::NullSafeEq {
                        return catalog_comparison(catalog, *operator, left, right)
                            .map_err(|err| crate::diagnostic::locate_comparison(err, *offset)).map(Some);
                    }
                    crate::overload::distinct_operands(catalog, &mut left, &mut right)
                        .map_err(|err| crate::diagnostic::locate(err, *offset))?;
                }
                crate::type_rules::explicit_collation([&left, &right])?;
                let Some(comparison_type) = bind_comparison(&mut left, &mut right) else { return Ok(None) };
                Predicate::Compare {
                    operator: crate::comparison::resolve(parameters, *operator, &left, &right)?,
                    comparison_type,
                    left,
                    right,
                }
            }
            Self::Logical(operator, values, groups) => {
                let mut operands = Vec::with_capacity(values.len());
                let label = match operator {
                    LogicalOperator::And => "AND",
                    LogicalOperator::Or => "OR",
                    LogicalOperator::Xor => "XOR",
                };
                let mut groups = groups.iter().peekable();
                for (index, (value, pos)) in values.iter().enumerate() {
                    operands.push(boolean(bind!(value), label, *pos)?);
                    while let Some(group) = groups.next_if(|group| group.end_input == index + 1) {
                        let nested = operands.split_off(group.first_output);
                        operands.push(Expr::Predicate(Box::new(Predicate::Logical {
                            operator: *operator,
                            operands: nested,
                        })));
                    }
                }
                Predicate::Logical {
                    operator: *operator,
                    operands,
                }
            }
            Self::Membership(subject, list, negated, pos) => {
                let mut subject = bind!(subject);
                let mut values = Vec::with_capacity(list.len());
                for input in list {
                    let value = bind!(input);
                    crate::type_rules::explicit_collation([&subject, &value])?;
                    values.push(value);
                }
                if let (Some(catalog), Expr::Row(fields)) = (parameters.builtins(), &subject) {
                    return row_membership(catalog, fields, values, *negated);
                }
                crate::type_rules::explicit_collation(std::iter::once(&subject).chain(&values))?;
                let op = if *negated { Comparison::Ne } else { Comparison::Eq };
                let operator = if let Some(catalog) = parameters.builtins() {
                    let Some(operator) =
                        crate::overload::membership(catalog, op, &mut subject, &mut values)
                            .map_err(|err| crate::diagnostic::locate_comparison(err, *pos))?
                    else {
                        let mut comparisons = values.into_iter().map(|item| {
                            catalog_comparison(catalog, op, subject.clone(), item)
                                .map_err(|err| crate::diagnostic::locate(err, *pos))
                        });
                        if comparisons.len() == 1 {
                            let comparison = comparisons.next().unwrap()?;
                            // The stored-query codec validates the original IN
                            // before the rewrite pass simplifies a singleton.
                            return Ok(Some(match comparison {
                                Predicate::Compare { operator, comparison_type, left, right }
                                    if context.defer_predicate_rewrite => Predicate::Membership {
                                        operator, comparison_type, subject: left, values: vec![right], negated: *negated,
                                    },
                                other => other,
                            }));
                        }
                        let operands = comparisons.map(|p| p.map(|p| Expr::Predicate(Box::new(p))))
                            .collect::<error::Result<Vec<_>>>()?;
                        let operator = if *negated { LogicalOperator::And } else { LogicalOperator::Or };
                        return Ok(Some(Predicate::Logical { operator, operands }));
                    };
                    operator
                } else {
                    for item in &mut values {
                        if !bind_membership_item(&subject, item) {
                            return Ok(None);
                        }
                    }
                    bind_membership_subject(&mut subject, &values);
                    query::ComparisonOperator::Native(op)
                };
                let Some(comparison_type) = membership_comparison_type(&subject, &values) else { return Ok(None) };
                if context.defer_predicate_rewrite {
                    Predicate::Membership { subject, values, comparison_type, operator, negated: *negated }
                } else {
                    Predicate::membership(subject, values, comparison_type, operator, *negated)
                }
            }
            Self::Like { operands: [subject, pattern], escape, negated, binary_pattern, insensitive, .. } => {
                let operands = [bind!(subject), bind!(pattern)];
                let escape = match escape {
                    Some(escape) => Some(bind!(escape)),
                    None => None,
                };
                let (operands, escape) = if let Some(catalog) = parameters.builtins() {
                    let symbol = match (*negated, *insensitive) {
                        (false, false) => "~~",
                        (true, false) => "!~~",
                        (false, true) => "~~*",
                        (true, true) => "!~~*",
                    };
                    let call = crate::overload::like_operator(catalog, symbol, operands, escape)?;
                    // Index probes are valid only for the matching built-in operator.
                    match call {
                        Expr::Call { function: query::Function::Procedure(proc), operands, .. }
                            if proc.operator.and_then(sql_types::postgres::builtins::procedure::operator)
                                .is_some_and(|op| op.name.symbol() == symbol) => {
                            let pair = operands.into_vec().try_into().map_err(|_| sql_error::unsupported())?;
                            (pair, None)
                        }
                        other => return Ok(Some(Predicate::Truth(other))),
                    }
                } else {
                    (operands, escape)
                };
                return Ok(Predicate::like(operands, escape, *negated, *binary_pattern, *insensitive, context));
            }
            Self::Between([subject, lower, upper_input], negated, symmetric) => {
                let mut subject = bind!(subject);
                let mut lower = bind!(lower);
                let [first, second] = if *negated {
                    [Comparison::Lt, Comparison::Gt]
                } else {
                    [Comparison::Ge, Comparison::Le]
                };
                let (upper, operators, comparison_types) = if let Some(catalog) = parameters.builtins() {
                    if *symmetric {
                        let upper = bind!(upper_input);
                        // Each direction resolves its own comparison operators. This
                        // also preserves SQL three-valued logic with NULL bounds.
                        let pair = |lo: Expr, hi: Expr| -> error::Result<Expr> {
                            let a = catalog_comparison(catalog, first, subject.clone(), lo)?;
                            let b = catalog_comparison(catalog, second, subject.clone(), hi)?;
                            Ok(Expr::Predicate(Box::new(Predicate::Logical {
                                operator: if *negated { LogicalOperator::Or } else { LogicalOperator::And },
                                operands: vec![Expr::Predicate(Box::new(a)), Expr::Predicate(Box::new(b))],
                            })))
                        };
                        return Ok(Some(Predicate::Logical {
                            operator: if *negated { LogicalOperator::And } else { LogicalOperator::Or },
                            operands: vec![pair(lower.clone(), upper.clone())?, pair(upper, lower)?],
                        }));
                    }
                    // Row bounds need field-wise resolution, just like a pair
                    // of ordinary row comparisons. Each occurrence of an
                    // unknown literal can acquire a different target type.
                    if matches!(subject, Expr::Null | Expr::Call { function: query::Function::Record, .. })
                        || matches!(&subject, Expr::Literal(literal) if literal.form == query::LiteralForm::Text)
                    {
                        let left = catalog_comparison(catalog, first, subject.clone(), lower)?;
                        let right = catalog_comparison(catalog, second, subject, bind!(upper_input))?;
                        return Ok(Some(Predicate::Logical {
                            operator: if *negated { LogicalOperator::Or } else { LogicalOperator::And },
                            operands: vec![Expr::Predicate(Box::new(left)), Expr::Predicate(Box::new(right))],
                        }));
                    }
                    let lower_operator = if matches!(&subject, Expr::Parameter(
                        query::BoundParameter::Prepare { sql_type: None, .. }
                    )) {
                        // Parameter inference by the first comparison is visible
                        // when binding the upper bound.
                        crate::overload::comparison(catalog, first, &mut subject, &mut lower)?.into()
                    } else {
                        crate::overload::subject_comparison(catalog, first, &subject, &mut lower)?
                    };
                    let mut upper = bind!(upper_input);
                    let operators = [
                        lower_operator,
                        crate::overload::subject_comparison(catalog, second, &subject, &mut upper)?,
                    ];
                    let types = [
                        crate::type_rules::postgres_comparison_type(&subject, &lower),
                        crate::type_rules::postgres_comparison_type(&subject, &upper),
                    ];
                    (upper, operators, types)
                } else {
                    let mut upper = bind!(upper_input);
                    crate::type_rules::explicit_collation([&subject, &lower, &upper])?;
                    let Some(types) = bind_range(&mut subject, &mut lower, &mut upper) else { return Ok(None) };
                    let operators = [
                        query::ComparisonOperator::Native(first).into(),
                        query::ComparisonOperator::Native(second).into(),
                    ];
                    (upper, operators, types)
                };
                if context.defer_predicate_rewrite {
                    Predicate::Between { subject, lower, upper, comparison_types, operators, negated: *negated }
                } else {
                    Predicate::between(subject, lower, upper, comparison_types, operators, *negated)
                }
            }
        };
        Ok(Some(predicate))
    }
}

fn catalog_comparison(
    catalog: &dyn crate::catalog::Builtins,
    comparison: Comparison,
    mut left: Expr,
    mut right: Expr,
) -> error::Result<Predicate> {
    crate::type_rules::explicit_collation([&left, &right])?;
    if let Some(def) = crate::overload::exact_comparison(catalog, comparison, &left, &right)? {
        return Ok(Predicate::Truth(crate::overload::sql_call(catalog, def, vec![left, right])?));
    }
    let operator = crate::overload::comparison(catalog, comparison, &mut left, &mut right)?;
    Ok(Predicate::Compare {
        operator,
        comparison_type: crate::type_rules::postgres_comparison_type(&left, &right),
        left,
        right,
    })
}

#[derive(Default)]
pub(crate) struct Conditions<'sql>(Vec<PredicateInput<'sql>>);

fn condition_label(location: ColumnScope) -> &'static str {
    match location {
        ColumnScope::On => "JOIN/ON",
        ColumnScope::Having => "HAVING",
        _ => "WHERE",
    }
}

impl<'sql> Conditions<'sql> {
    pub(crate) fn read(node: Option<&'sql Node>, context: BindingContext<'_>) -> Option<Self> {
        let mut conditions = Vec::new();
        let mut pending = Vec::new();
        pending.extend(node);
        while let Some(node) = pending.pop() {
            if let Some((BinaryOperator::LogicalAnd, left, right)) = node.binary_expression().filter(|_| !context.catalog_types) {
                pending.extend([right, left]);
                continue;
            }
            let input = if let Some(input) = PredicateInput::read(node, context, 0) {
                input
            } else {
                PredicateInput::Truth(OperandInput::read(node, context)?, offset(node))
            };
            conditions.push(input);
        }
        Some(Self(conditions))
    }

    pub(crate) fn references_column(&self) -> bool {
        self.0.iter().any(PredicateInput::references_column)
    }

    pub(crate) fn bind(
        &self,
        scope: &Namespace<'_, 'sql>,
        context: BindingContext<'_>,
        location: ColumnScope,
        parameters: &dyn crate::BindingCatalog,
    ) -> error::Result<Option<Vec<Predicate>>> {
        if location == ColumnScope::Where {
            let size: usize = self.0.iter().map(PredicateInput::membership_size).sum();
            if size != 0 && size >= context.inlist_rewrite_threshold {
                return Ok(None);
            }
        }
        // A boolean grouping key supplies one value to HAVING, possibly
        // NULL in a subtotal. Keep it intact when splitting conjunctions.
        let is_group_key = |predicate: &Predicate| {
            context.catalog_types && location == ColumnScope::Having
                && scope.grouping.is_some_and(|group| group.keys.iter().any(|key| {
                    matches!(scope.target(&key.expression), Expr::Predicate(test) if test.as_ref() == predicate)
                }))
        };
        let mut result = Vec::with_capacity(self.0.len());
        for input in &self.0 {
            let Some(predicate) = input.bind(scope, context, location, parameters)? else {
                return Ok(None);
            };
            // An overloaded pattern operator can return any scalar type.
            // Only a condition imposes a boolean result.
            let predicate = match (input, predicate, parameters.builtins()) {
                (PredicateInput::Like { position, .. }, Predicate::Truth(expr), Some(catalog)) =>
                    Predicate::Truth(crate::boolean::coerce(catalog, expr, condition_label(location), *position)?),
                (_, predicate, _) => predicate,
            };
            if context.defer_predicate_rewrite && !context.catalog_types {
                result.push(predicate);
                continue;
            }
            match predicate {
                predicate if is_group_key(&predicate) => {
                    result.push(Predicate::Truth(Expr::Predicate(Box::new(predicate))));
                }
                Predicate::Logical {
                    operator: LogicalOperator::And,
                    mut operands,
                } => {
                    // Expose every conjunct (including join equalities) in
                    // source order, stopping at a grouped subtree at any depth.
                    operands.reverse();
                    while let Some(operand) = operands.pop() {
                        match operand {
                            Expr::Predicate(predicate) if !is_group_key(&predicate) => match *predicate {
                                Predicate::Logical { operator: LogicalOperator::And, operands: nested } => {
                                    operands.extend(nested.into_iter().rev());
                                }
                                other => result.push(other),
                            },
                            other => result.push(Predicate::Truth(other)),
                        }
                    }
                }
                predicate => result.push(predicate),
            }
        }
        Ok(Some(result))
    }
}
