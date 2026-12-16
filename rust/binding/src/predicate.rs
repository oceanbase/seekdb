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

pub(crate) fn logical_operands<'sql>(
    operator: BinaryOperator,
    left: &'sql Node,
    right: &'sql Node,
) -> Option<(LogicalOperator, impl Iterator<Item = &'sql Node>)> {
    let logical = match operator {
        BinaryOperator::LogicalAnd => LogicalOperator::And,
        BinaryOperator::LogicalOr => LogicalOperator::Or,
        BinaryOperator::LogicalXor => LogicalOperator::Xor,
        _ => return None,
    };
    let mut pending = vec![right, left];
    let operands = std::iter::from_fn(move || {
        while let Some(node) = pending.pop() {
            if let Some((_, left, right)) = node
                .binary_expression()
                .filter(|(kind, ..)| *kind == operator && logical != LogicalOperator::Xor)
            {
                pending.extend([right, left]);
            } else {
                return Some(node);
            }
        }
        None
    });
    Some((logical, operands))
}

pub(crate) struct ImplicitLikeEscape {
    pub(crate) text: &'static [u8],
    pub(crate) replace_with: Option<&'static [u8]>,
}

pub(crate) fn implicit_like_escape(no_backslash_escapes: bool, binary_pattern: bool) -> ImplicitLikeEscape {
    let text = if no_backslash_escapes { b"".as_slice() } else { b"\\".as_slice() };
    // An omitted ESCAPE in this mode needs the binary-pattern rewrite as well.
    let replace_with = (no_backslash_escapes && binary_pattern).then_some(b"\\\\".as_slice());
    ImplicitLikeEscape { text, replace_with }
}

pub(crate) trait BindPredicate: Sized {
    fn like(
        operands: [Expr; 2],
        escape: Option<Expr>,
        negated: bool,
        binary_pattern: bool,
        context: BindingContext<'_>,
    ) -> Option<Self>;
    fn null_test(
        operand: Expr, negated: bool, location: ColumnScope, scope: &Namespace<'_, '_>,
        sql_auto_is_null: bool,
    ) -> Self;
}

impl BindPredicate for Predicate {
    fn like(
        [subject, mut pattern]: [Expr; 2],
        escape: Option<Expr>,
        negated: bool,
        binary_pattern: bool,
        context: BindingContext<'_>,
    ) -> Option<Self> {
        let literal = |bytes: &'static [u8]| {
            crate::scalar::text_literal(bytes.into(), context.cast_default_collation,
                context.utf8_connection, crate::LiteralForm::Text)
        };
        let escape = if let Some(escape) = escape {
            escape
        } else {
            let ImplicitLikeEscape { text, replace_with } = implicit_like_escape(context.no_backslash_escapes && !context.catalog_types, binary_pattern);
            let escape = literal(text)?;
            if let Some(replacement) = replace_with {
                pattern = Expr::StringEdit {
                    function: parser::expression::StringEditFunction::Replace,
                    name: b"replace".as_slice().into(),
                    operands: Box::new([pattern, escape.clone(), literal(replacement)?]),
                    ty: None,
                };
            }
            escape
        };
        if [&subject, &pattern, &escape].iter().any(|value| value.value_width() != 1) {
            return None;
        }
        let predicate = Self::Like([subject, pattern, escape]);
        Some(if negated {
            Self::Not(Expr::Predicate(Box::new(predicate)))
        } else {
            predicate
        })
    }

    fn null_test(
        operand: Expr, negated: bool, location: ColumnScope, scope: &Namespace<'_, '_>,
        sql_auto_is_null: bool,
    ) -> Self {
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
        let zero = column.filter(|column| column.not_null_for_read)
            .and_then(|column| crate::BoundTemporalLiteral::zero_date(column.ty.scalar));
        let Some(zero) = zero else {
            return if column.is_some_and(|column| column.auto_increment) {
                Self::AutoIncrementNullTest { operand, match_last_insert_id: sql_auto_is_null }
            } else {
                Self::NullTest { operand, negated }
            };
        };
        // Outer joins still need the ordinary null test for null-extended rows.
        let null = Self::NullTest { operand: operand.clone(), negated: false };
        let equal = Self::Compare {
            operator: Comparison::Eq, comparison_type: query::ComparisonType::Value,
            left: operand, right: Expr::TemporalLiteral(zero),
        };
        Self::Logical {
            operator: LogicalOperator::Or,
            operands: vec![Expr::Predicate(Box::new(null)), Expr::Predicate(Box::new(equal))],
        }
    }

}

pub(crate) enum PredicateInput<'sql> {
    NullTest(OperandInput<'sql>, bool),
    BooleanTest(OperandInput<'sql>, bool, bool),
    Compare(Comparison, [OperandInput<'sql>; 2]),
    Like {
        operands: [OperandInput<'sql>; 2],
        escape: Option<OperandInput<'sql>>,
        negated: bool,
        binary_pattern: bool,
    },
    Logical(LogicalOperator, Vec<OperandInput<'sql>>),
    Not(OperandInput<'sql>),
    Between([OperandInput<'sql>; 3], bool),
    Membership(OperandInput<'sql>, Vec<OperandInput<'sql>>, bool),
    Exists(&'sql Node),
    QueryComparison(Comparison, OperandInput<'sql>, &'sql Node, bool),
    Truth(OperandInput<'sql>),
}

impl<'sql> PredicateInput<'sql> {
    pub(crate) fn read(node: &'sql Node, context: BindingContext<'_>, depth: usize) -> Option<Self> {
        if depth >= MAX_EXPRESSION_DEPTH {
            return None;
        }
        let read = |operand| OperandInput::read_nested(operand, context, false, depth + 1);
        if let Some(like) = node.like_expression() {
            return Some(Self::Like {
                operands: [read(like.subject)?, read(like.pattern)?],
                escape: match like.escape {
                    Some(escape) => Some(read(escape)?),
                    None => None,
                },
                negated: like.negated,
                binary_pattern: like.binary_pattern,
            });
        }
        if let Some(query) = node.exists_query() {
            return Some(Self::Exists(query));
        }
        if let Some((subject, query, negated)) = node.membership_subquery() {
            return Some(Self::QueryComparison(
                if negated { Comparison::Ne } else { Comparison::Eq },
                OperandInput::read_membership_operand(subject, context, depth + 1)?,
                query, !negated,
            ));
        }
        if let Some((subject, negated)) = node.null_test() {
            return Some(Self::NullTest(read(subject)?, negated));
        }
        if context.catalog_types {
            if let Some((subject, expected, negated)) = node.boolean_test() {
                return Some(Self::BooleanTest(read(subject)?, expected, negated));
            }
            if node.kind() == parser::NodeKind::Is && parser::expression::is_test(node).kind() == parser::NodeKind::DefaultNull {
                return Some(Self::NullTest(read(parser::expression::predicate_subject(node))?, parser::expression::predicate_negated(node)));
            }
        }
        if let Some(operand) = node.logical_negation() {
            return Some(Self::Not(read(operand)?));
        }
        if let Some((subject, lower, upper, negated)) = node.between_expression() {
            return Some(Self::Between(
                [read(subject)?, read(lower)?, read(upper)?],
                negated,
            ));
        }
        if let Some((subject, values, negated)) = node.membership_list() {
            let read = |operand| OperandInput::read_membership_operand(operand, context, depth + 1);
            let values = values.iter().map(read).collect::<Option<Vec<_>>>()?;
            let subject = read(subject)?;
            return (!values.is_empty()).then_some(Self::Membership(subject, values, negated));
        }
        let (operator, left, right) = node.binary_expression()?;
        if let Some((logical, inputs)) = logical_operands(operator, left, right) {
            let operands = inputs.map(read).collect::<Option<Vec<_>>>()?;
            return Some(Self::Logical(logical, operands));
        }
        let comparison = comparison(operator)?;
        if let Some((query, any)) = right.quantified_subquery() {
            Some(Self::QueryComparison(
                comparison, OperandInput::read_membership_operand(left, context, depth + 1)?,
                query, any,
            ))
        } else if left.scalar_query().is_some() || right.scalar_query().is_some() {
            let operand = |node| OperandInput::read_membership_operand(node, context, depth + 1);
            Some(Self::Compare(comparison, [operand(left)?, operand(right)?]))
        } else {
            Some(Self::Compare(comparison, [read(left)?, read(right)?]))
        }
    }

    pub(crate) fn any_operand(&self, test: impl Fn(&OperandInput<'sql>) -> bool) -> bool {
        match self {
            Self::BooleanTest(operand, ..) | Self::NullTest(operand, _) | Self::Not(operand) | Self::Truth(operand) => test(operand),
            Self::Compare(_, operands) => operands.iter().any(test),
            Self::Like { operands, escape, .. } => operands.iter().any(&test) || escape.iter().any(test),
            Self::Logical(_, operands) => operands.iter().any(test),
            Self::Between(operands, _) => operands.iter().any(test),
            Self::Membership(subject, values, _) => test(subject) || values.iter().any(test),
            Self::Exists(_) => false,
            Self::QueryComparison(_, subject, _, _) => test(subject),
        }
    }

    pub(crate) fn references_column(&self) -> bool {
        self.any_operand(OperandInput::references_column)
    }

    pub(crate) fn membership_size(&self) -> usize {
        match self {
            Self::Membership(_, values, _) => values.len(),
            Self::Logical(_, operands) => operands.iter().map(OperandInput::membership_size).sum(),
            _ => 0,
        }
    }

    pub(crate) fn bind(
        &self,
        scope: &Namespace<'_, 'sql>,
        context: BindingContext<'_>,
        location: ColumnScope,
        parameters: &impl crate::BindingCatalog,
    ) -> error::Result<Option<Predicate>> {
        macro_rules! bind {
            ($expr:expr) => {
                match $expr.bind(scope, context, location, parameters)? {
                    Some(value) => value,
                    None => return Ok(None),
                }
            };
        }
        let predicate = match self {
            Self::NullTest(value, negated) => {
                Predicate::null_test(bind!(value), *negated, location, scope, context.sql_auto_is_null)
            }
            Self::BooleanTest(value, expected, negated) => {
                let left = bind!(value);
                if let Some(actual) = left.logical_type().and_then(|ty| ty.builtin()) {
                    if actual != sql_types::postgres::Builtin::Bool {
                        let test = if *expected { "TRUE" } else { "FALSE" };
                        let not = if *negated { " NOT" } else { "" };
                        return Err(sql_error::Diagnostic::error(sql_error::SqlState::DATATYPE_MISMATCH,
                            format!("argument of IS{not} {test} must be type boolean, not type {}", actual.display_name())).into());
                    }
                }
                let test = Predicate::Compare {
                    operator: Comparison::NullSafeEq,
                    comparison_type: query::ComparisonType::Value,
                    left,
                    right: Expr::Boolean(*expected),
                };
                if *negated { Predicate::Not(Expr::Predicate(Box::new(test))) } else { test }
            }
            Self::Truth(value) => Predicate::Truth(bind!(value)),
            Self::Not(value) => {
                let value = bind!(value);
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
            Self::QueryComparison(operator, subject, syntax, any) => {
                let Some(mut left) = subject.bind_comparison_operand(scope, context, location, parameters)? else {
                    return Ok(None);
                };
                let Some(mut query) = crate::namespace::bind_subquery(
                    syntax, scope, context, location, parameters, crate::QueryUse::Set, Some(left.value_width()),
                )? else { return Ok(None); };
                let operator = match parameters.builtins() {
                    Some(catalog) if left.value_width() == 1 && *operator != Comparison::NullSafeEq => {
                        crate::overload::comparison(catalog, *operator, &mut left, &mut query)?
                    }
                    _ => crate::comparison::resolve(parameters, *operator, &left, &query)?,
                };
                Predicate::Compare {
                    operator,
                    comparison_type: query::ComparisonType::Value,
                    left,
                    right: Expr::Quantified { query: Box::new(query), any: *any },
                }
            }
            Self::Compare(operator, [left, right]) => {
                let row_comparison = matches!(left, OperandInput::Subquery(_) | OperandInput::Row(_))
                    && matches!(right, OperandInput::Subquery(_) | OperandInput::Row(_));
                let (mut left, mut right) = if row_comparison {
                    let Some(left) = left.bind_comparison_operand(scope, context, location, parameters)? else {
                        return Ok(None);
                    };
                    let Some(right) = right.bind_comparison_operand(scope, context, location, parameters)? else {
                        return Ok(None);
                    };
                    if left.value_width() != right.value_width() {
                        return Ok(None);
                    }
                    (left, right)
                } else {
                    (bind!(left), bind!(right))
                };
                crate::type_rules::explicit_collation([&left, &right])?;
                let (operator, comparison_type) = match parameters.builtins() {
                    Some(catalog) if !row_comparison && *operator != Comparison::NullSafeEq => {
                        let op = crate::overload::comparison(catalog, *operator, &mut left, &mut right)?;
                        (op, crate::type_rules::postgres_comparison_type(&left, &right))
                    }
                    _ => {
                        let Some(ty) = bind_comparison(&mut left, &mut right) else { return Ok(None) };
                        (crate::comparison::resolve(parameters, *operator, &left, &right)?, ty)
                    }
                };
                Predicate::Compare {
                    operator,
                    comparison_type,
                    left,
                    right,
                }
            }
            Self::Logical(operator, values) => {
                let mut operands = Vec::with_capacity(values.len());
                for value in values {
                    operands.push(bind!(value));
                }
                Predicate::Logical {
                    operator: *operator,
                    operands,
                }
            }
            Self::Membership(subject, list, negated) => {
                let mut subject = bind!(subject);
                let mut values = Vec::with_capacity(list.len());
                for input in list {
                    let mut value = bind!(input);
                    crate::type_rules::explicit_collation([&subject, &value])?;
                    if parameters.builtins().is_none() && !bind_membership_item(&subject, &mut value) {
                        return Ok(None);
                    }
                    values.push(value);
                }
                crate::type_rules::explicit_collation(std::iter::once(&subject).chain(&values))?;
                let operator = if let Some(catalog) = parameters.builtins() {
                    let op = if *negated { Comparison::Ne } else { Comparison::Eq };
                    if let [item] = values.as_mut_slice() {
                        crate::overload::comparison(catalog, op, &mut subject, item)?
                    } else {
                        crate::overload::common(catalog, std::iter::once(&mut subject).chain(&mut values), "IN")?;
                        crate::comparison::membership(parameters, *negated, &subject, &values)?
                    }
                } else {
                    bind_membership_subject(&mut subject, &values);
                    crate::comparison::membership(parameters, *negated, &subject, &values)?
                };
                let comparison_type = parameters.builtins()
                    .and_then(|_| crate::type_rules::postgres_text_comparison(&subject))
                    .unwrap_or_else(|| membership_comparison_type(&subject, &values));
                if context.defer_predicate_rewrite {
                    Predicate::Membership { subject, values, comparison_type, operator, negated: *negated }
                } else {
                    Predicate::membership(subject, values, comparison_type, operator, *negated)
                }
            }
            Self::Like { operands: [subject, pattern], escape, negated, binary_pattern } => {
                let operands = [bind!(subject), bind!(pattern)];
                let escape = match escape {
                    Some(escape) => Some(bind!(escape)),
                    None => None,
                };
                return Ok(Predicate::like(operands, escape, *negated, *binary_pattern, context));
            }
            Self::Between([subject, lower, upper], negated) => {
                let (mut subject, mut lower, mut upper) = (bind!(subject), bind!(lower), bind!(upper));
                crate::type_rules::explicit_collation([&subject, &lower, &upper])?;
                let (operators, comparison_types) = if let Some(catalog) = parameters.builtins() {
                    let lo = crate::overload::comparison(catalog, Comparison::Ge, &mut subject, &mut lower)?;
                    let hi = crate::overload::comparison(catalog, Comparison::Le, &mut subject, &mut upper)?;
                    ([lo,hi], [crate::type_rules::postgres_comparison_type(&subject,&lower),
                        crate::type_rules::postgres_comparison_type(&subject,&upper)])
                } else {
                    let Some(types) = bind_range(&mut subject, &mut lower, &mut upper) else {return Ok(None)};
                    (crate::comparison::bounds(parameters, &subject, &lower, &upper)?, types)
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

#[derive(Default)]
pub(crate) struct Conditions<'sql>(Vec<PredicateInput<'sql>>);

impl<'sql> Conditions<'sql> {
    pub(crate) fn read(node: Option<&'sql Node>, context: BindingContext<'_>) -> Option<Self> {
        let mut conditions = Vec::new();
        let mut pending = Vec::new();
        pending.extend(node);
        while let Some(node) = pending.pop() {
            if let Some((BinaryOperator::LogicalAnd, left, right)) = node.binary_expression() {
                pending.extend([right, left]);
                continue;
            }
            let input = if let Some(input) = PredicateInput::read(node, context, 0) {
                input
            } else {
                PredicateInput::Truth(OperandInput::read(node, context)?)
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
        parameters: &impl crate::BindingCatalog,
    ) -> error::Result<Option<Vec<Predicate>>> {
        if location == ColumnScope::Where {
            let size: usize = self.0.iter().map(PredicateInput::membership_size).sum();
            if size != 0 && size >= context.inlist_rewrite_threshold {
                return Ok(None);
            }
        }
        let mut result = Vec::with_capacity(self.0.len());
        for input in &self.0 {
            let Some(predicate) = input.bind(scope, context, location, parameters)? else {
                return Ok(None);
            };
            if context.defer_predicate_rewrite {
                result.push(predicate);
                continue;
            }
            match predicate {
                Predicate::Logical {
                    operator: LogicalOperator::And,
                    operands,
                } => {
                    result.extend(operands.into_iter().map(|operand| match operand {
                        Expr::Predicate(predicate) => *predicate,
                        operand => Predicate::Truth(operand),
                    }));
                }
                predicate => result.push(predicate),
            }
        }
        Ok(Some(result))
    }
}
