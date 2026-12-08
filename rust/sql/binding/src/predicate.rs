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
use crate::types::ScalarType;
use crate::{
    BindError, ColumnScope, Expression,
    QueryContext, ValueRef,
};

pub use bound_statement::Comparison;

pub use bound_statement::LogicalOperator;

pub use bound_statement::Predicate;

pub(crate) fn comparison(operator: BinaryOperator) -> Option<Comparison> {
    Some(match operator {
        BinaryOperator::Equal => Comparison::Equal,
        BinaryOperator::NullSafeEqual => Comparison::NullSafeEqual,
        BinaryOperator::NotEqual => Comparison::NotEqual,
        BinaryOperator::Less => Comparison::Less,
        BinaryOperator::LessEqual => Comparison::LessEqual,
        BinaryOperator::Greater => Comparison::Greater,
        BinaryOperator::GreaterEqual => Comparison::GreaterEqual,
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
        operands: [Expression; 2],
        escape: Option<Expression>,
        negated: bool,
        binary_pattern: bool,
        context: QueryContext<'_>,
    ) -> Option<Self>;
    fn null_test(
        operand: Expression, negated: bool, location: ColumnScope, scope: &Namespace<'_, '_>,
        sql_auto_is_null: bool,
    ) -> Self;
}

impl BindPredicate for Predicate {
    fn like(
        [subject, mut pattern]: [Expression; 2],
        escape: Option<Expression>,
        negated: bool,
        binary_pattern: bool,
        context: QueryContext<'_>,
    ) -> Option<Self> {
        let literal = |bytes: &'static [u8]| {
            crate::scalar::text_literal(bytes.into(), context.cast_default_collation,
                context.utf8_connection, crate::LiteralForm::Text)
        };
        let escape = if let Some(escape) = escape {
            escape
        } else {
            let ImplicitLikeEscape { text, replace_with } = implicit_like_escape(context.no_backslash_escapes, binary_pattern);
            let escape = literal(text)?;
            if let Some(replacement) = replace_with {
                pattern = Expression::StringEdit {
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
            Self::Not(Expression::Predicate(Box::new(predicate)))
        } else {
            predicate
        })
    }

    fn null_test(
        operand: Expression, negated: bool, location: ColumnScope, scope: &Namespace<'_, '_>,
        sql_auto_is_null: bool,
    ) -> Self {
        let column = match &operand {
            Expression::Column(ValueRef::Column(reference)) if location == ColumnScope::Where && !negated => {
                let table = &scope.tables[reference.relation.0];
                match table.relation {
                    crate::BoundRelation::Table(_) => table.columns.iter().find(|column| column.id == reference.id),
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
            operator: Comparison::Equal, left: operand, right: Expression::TemporalLiteral(zero),
        };
        Self::Logical {
            operator: LogicalOperator::Or,
            operands: vec![Expression::Predicate(Box::new(null)), Expression::Predicate(Box::new(equal))],
        }
    }

}

pub(crate) enum PredicateInput<'sql> {
    NullTest(OperandInput<'sql>, bool),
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
    pub(crate) fn read(node: &'sql Node, context: QueryContext<'_>, depth: usize) -> Option<Self> {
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
                if negated { Comparison::NotEqual } else { Comparison::Equal },
                OperandInput::read_membership_operand(subject, context, depth + 1)?,
                query, !negated,
            ));
        }
        if let Some((subject, negated)) = node.null_test() {
            return Some(Self::NullTest(read(subject)?, negated));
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
            Self::NullTest(operand, _) | Self::Not(operand) | Self::Truth(operand) => test(operand),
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

    pub(crate) fn bind<E>(
        &self,
        scope: &Namespace<'_, 'sql>,
        context: QueryContext<'_>,
        location: ColumnScope,
        parameters: &impl crate::BindingCatalog<Error = E>,
    ) -> Result<Option<Predicate>, BindError<E>> {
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
            Self::Truth(value) => Predicate::Truth(bind!(value)),
            Self::Not(value) => {
                let value = bind!(value);
                if let Expression::Predicate(test) = &value {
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
                let Some(left) = subject.bind_comparison_operand(scope, context, location, parameters)? else {
                    return Ok(None);
                };
                let Some(query) = crate::namespace::bind_subquery(
                    syntax, scope, context, location, parameters, crate::QueryUse::Set, Some(left.value_width()),
                )? else { return Ok(None); };
                Predicate::Compare {
                    operator: *operator,
                    left,
                    right: Expression::Quantified { query: Box::new(query), any: *any },
                }
            }
            Self::Compare(operator, [left, right]) => {
                let row_comparison = matches!(left, OperandInput::Subquery(_) | OperandInput::Row(_))
                    && matches!(right, OperandInput::Subquery(_) | OperandInput::Row(_));
                let (left, right) = if row_comparison {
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
                if !comparable_expressions(&left, &right) {
                    return Ok(None);
                }
                Predicate::Compare {
                    operator: *operator,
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
                let subject = bind!(subject);
                let mut values = Vec::with_capacity(list.len());
                for input in list {
                    let value = bind!(input);
                    if !comparable_membership_operands(&subject, &value) {
                        return Ok(None);
                    }
                    values.push(value);
                }
                if context.defer_predicate_rewrite {
                    Predicate::Membership { subject, values, negated: *negated }
                } else {
                    Predicate::membership(subject, values, *negated)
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
                let (subject, lower, upper) = (bind!(subject), bind!(lower), bind!(upper));
                if !comparable_expressions(&subject, &lower)
                    || !comparable_expressions(&subject, &upper)
                {
                    return Ok(None);
                }
                if context.defer_predicate_rewrite {
                    Predicate::Between { subject, lower, upper, negated: *negated }
                } else {
                    Predicate::between(subject, lower, upper, *negated)
                }
            }
        };
        Ok(Some(predicate))
    }
}

fn comparable_membership_operands(left: &Expression, right: &Expression) -> bool {
    match (left, right) {
        (Expression::Row(left), Expression::Row(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| comparable_expressions(left, right))
        }
        (Expression::Row(_), _) | (_, Expression::Row(_)) => false,
        _ => comparable_expressions(left, right),
    }
}

#[derive(Default)]
pub(crate) struct Conditions<'sql>(Vec<PredicateInput<'sql>>);

impl<'sql> Conditions<'sql> {
    pub(crate) fn read(node: Option<&'sql Node>, context: QueryContext<'_>) -> Option<Self> {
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

    pub(crate) fn bind<E>(
        &self,
        scope: &Namespace<'_, 'sql>,
        context: QueryContext<'_>,
        location: ColumnScope,
        parameters: &impl crate::BindingCatalog<Error = E>,
    ) -> Result<Option<Vec<Predicate>>, BindError<E>> {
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
                        Expression::Predicate(predicate) => *predicate,
                        operand => Predicate::Truth(operand),
                    }));
                }
                predicate => result.push(predicate),
            }
        }
        Ok(Some(result))
    }
}

pub(crate) fn comparable_columns(left: ValueRef, right: ValueRef) -> bool {
    let (left, right) = (left.ty(), right.ty());
    same_comparison_type(left, right) || enum_set_comparison(left.scalar, right.scalar)
}

pub use bound_statement::same_comparison_type;


fn enum_set_comparison(left: ScalarType, right: ScalarType) -> bool {
    // Explicit predicates use the operator's coercion of labels or numeric values.
    let comparable = |other: ScalarType| {
        other.is_enum_or_set()
            || other.is_numeric()
            || matches!(other, ScalarType::Character | ScalarType::Varchar)
    };
    (left.is_enum_or_set() && comparable(right)) || (right.is_enum_or_set() && comparable(left))
}

fn comparable_expressions(left: &Expression, right: &Expression) -> bool {
    let left_explicit = matches!(left, Expression::Collate { .. });
    let right_explicit = matches!(right, Expression::Collate { .. });
    let (Some(left), Some(right)) = (left.scalar_type(), right.scalar_type()) else {
        return true;
    };
    same_comparison_type(left, right)
        || enum_set_comparison(left.scalar, right.scalar)
        || (left_explicit != right_explicit
            && matches!(left.scalar, ScalarType::Varchar | ScalarType::Character)
            && matches!(right.scalar, ScalarType::Varchar | ScalarType::Character)
            && crate::scalar::same_utf8mb4_charset(left.collation, right.collation))
        || (left.scalar.is_numeric() && right.scalar.is_numeric())
        || (left.scalar == right.scalar && left.collation == right.collation
            && matches!(left.scalar, ScalarType::Varchar | ScalarType::Character))
        || (left.scalar == right.scalar
            && matches!(left.scalar, ScalarType::Time | ScalarType::DateTime | ScalarType::MysqlDateTime | ScalarType::Timestamp))
        || (left.collation == crate::types::BINARY_COLLATION && right.collation == crate::types::BINARY_COLLATION && matches!(
            (left.scalar, right.scalar),
            (ScalarType::HexString, ScalarType::Varchar | ScalarType::Character)
                | (ScalarType::Varchar | ScalarType::Character, ScalarType::HexString)
        ))
}
