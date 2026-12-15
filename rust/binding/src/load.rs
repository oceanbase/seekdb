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

use crate::arithmetic::NumericSigns;
use crate::arithmetic::BindArithmeticOperator;
use crate::scalar::BindBitwise;
use crate::case::BindCase;
use crate::predicate::{comparison, logical_operands, BindPredicate};
use std::{borrow::Cow, collections::HashSet};

use parser::{LoadFormatKind, Node, NodeKind};

use crate::{
    scalar::{cast_target_collation, MAX_EXPRESSION_DEPTH},
    Arithmetic, ArithmeticOperator, BitwiseOperator, CaseExpr, CastOutput, CatalogSnapshot,
    ColumnScope, Comparison, Expr, Namespace, OperandInput, ParameterFacts,
    Predicate, BindingContext,
};

/// Explicit byte separators override the executor's CSV defaults.
#[derive(Default)]
pub struct LoadFileFormat {
    pub separators: Vec<(LoadFormatKind, Vec<u8>)>,
    pub optionally_enclosed: bool,
    pub non_ascii: bool,
}

impl LoadFileFormat {
    pub fn bind(statement: &Node, no_default_escape: bool) -> Option<Self> {
        use LoadFormatKind as Kind;
        let mut format = Self::default();
        if no_default_escape {
            format.separators.push((Kind::Escaped, Vec::new()));
        }
        for option in statement.load_format_options()? {
            let bytes = crate::output::file_literal_bytes(&option.value.literal()?);
            let kind = if option.kind == Kind::OptionallyEnclosed {
                format.optionally_enclosed = true;
                Kind::Enclosed
            } else {
                option.kind
            };
            if let Some((_, previous)) = format.separators.iter_mut().find(|(key, _)| *key == kind) {
                *previous = bytes;
            } else {
                format.separators.push((kind, bytes));
            }
        }
        for (kind, bytes) in &format.separators {
            let limit = if matches!(*kind, Kind::Escaped | Kind::Enclosed) { 1 } else { 50 };
            if bytes.len() > limit { return None; }
            format.non_ascii |= !bytes.is_ascii();
        }
        Some(format)
    }
}

/// Binds SET values before the load executor supplies the file column types.
/// A value of `None` leaves the expression to the existing scalar resolver.
pub fn bind_load_set_value<C: CatalogSnapshot + ParameterFacts>(
    input: &Node,
    context: BindingContext<'_>,
    catalog: &C,
) -> error::Result<Option<Expr>> {
    bind_set_value(input, context, catalog, 0).map_err(crate::namespace::finish_lookup)
}

fn bind_set_value<C: CatalogSnapshot + ParameterFacts>(
    input: &Node,
    context: BindingContext<'_>,
    catalog: &C,
    depth: usize,
) -> error::Result<Option<Expr>> {
    if depth >= MAX_EXPRESSION_DEPTH {
        return Ok(None);
    }
    if let Some(name) = input.user_variable_reference() {
        return Ok(Some(Expr::UserVariable(name.to_vec())));
    }
    if let Some((value, options)) = crate::weight_string::WeightString::read(input) {
        let Some(value) = bind_set_value(value, context, catalog, depth + 1)? else { return Ok(None) };
        return Ok(options.bind(value, None));
    }
    if let Some(parser::expression::CharsetFunction { function, values, charset }) = input.charset_function() {
        let mut operands = Vec::with_capacity(values.len() + 1);
        for value in values {
            let Some(value) = bind_set_value(value, context, catalog, depth + 1)? else { return Ok(None) };
            operands.push(value);
        }
        return Ok(crate::scalar::bind_charset_function(function, operands, charset, catalog, None));
    }
    if let Some(((target, charset), document, path, arguments)) = crate::scalar::json_query_input(input) {
        let Some(collation) = crate::scalar::cast_target_collation(target, charset, context, catalog) else {
            return Ok(None);
        };
        let Some(document) = bind_set_value(document, context, catalog, depth + 1)? else { return Ok(None) };
        let Some(path) = bind_set_value(path, context, catalog, depth + 1)? else { return Ok(None) };
        let mut operands = vec![document, path];
        operands.extend(arguments.map(crate::scalar::json_option_integer));
        return Ok(crate::scalar::json_returning(
            parser::expression::JsonDocumentFunction::Query,
            target,
            "json_query",
            operands.into_boxed_slice(),
            collation,
        ));
    }
    if let Some(input) = crate::scalar::json_value_input(input) {
        use crate::scalar::{JsonValueArgument, JsonValueInput};
        let JsonValueInput::Call { target, charset, arguments } = input else {
            return if depth == 0 { Err(sql_error::unsupported()) } else { Ok(None) };
        };
        let Some(collation) = crate::scalar::cast_target_collation(target, charset, context, catalog) else {
            return Ok(None);
        };
        let mut operands = Vec::with_capacity(arguments.len());
        for argument in arguments {
            let value = match argument {
                JsonValueArgument::Sql(node) => bind_set_value(node, context, catalog, depth + 1)?,
                JsonValueArgument::Constant(value) => Some(value.map_or(Expr::Null, crate::scalar::json_option_integer)),
            };
            let Some(value) = value else { return Ok(None) };
            operands.push(value);
        }
        return Ok(crate::scalar::json_returning(
            parser::expression::JsonDocumentFunction::Value,
            target,
            "json_value",
            operands.into_boxed_slice(),
            collation,
        ));
    }
    if let Some((function, name, arguments)) = input.scalar_function() {
        use parser::expression::ScalarFunction;
        let mut operands = Vec::with_capacity(arguments.len());
        for argument in arguments {
            let Some(value) = bind_set_value(argument, context, catalog, depth + 1)? else {
                return Ok(None);
            };
            operands.push(value);
        }
        let operands = operands.into_boxed_slice();
        // The LOAD executor supplies the file variable types after resolution.
        return Ok(Some(match function {
            ScalarFunction::Numeric(function) => Expr::Numeric {
                function,
                name: name.as_bytes().into(),
                operands,
                return_type: None,
                nullable: true,
                precision: -1,
            },
            ScalarFunction::Round => Expr::Round {
                name: name.as_bytes().into(),
                operands,
                return_type: None,
                nullable: true,
                precision: -1,
            },
            ScalarFunction::Truncate => Expr::Truncate {
                operands,
                return_type: None,
                nullable: true,
                precision: -1,
            },
            ScalarFunction::Power => Expr::Power {
                name: name.as_bytes().into(),
                operands,
                return_type: None,
                nullable: true,
                precision: -1,
            },
            ScalarFunction::Logarithm => crate::scalar::logarithm(name, operands.into_vec(), None),
            ScalarFunction::StringEdit(function) => Expr::StringEdit {
                function,
                name: name.as_bytes().into(),
                operands,
                return_type: None,
                nullable: true,
                length: -1,
            },
            ScalarFunction::Trim(function) => Expr::Trim {
                function,
                name: name.as_bytes().into(),
                operands,
                return_type: None,
                nullable: true,
                length: -1,
            },
            ScalarFunction::StringLength(kind) => Expr::StringLength {
                kind,
                name: name.as_bytes().into(),
                operands,
                return_type: None,
                nullable: true,
                precision: -1,
            },
            ScalarFunction::StringInteger(function) => Expr::StringInteger {
                function,
                name: name.as_bytes().into(),
                operands,
                return_type: None,
                nullable: true,
                precision: -1,
            },
            ScalarFunction::JsonDocument(function) => {
                let Some(value) = crate::scalar::json_document(function, name, operands) else {
                    return Ok(None);
                };
                value
            }
            ScalarFunction::Lower | ScalarFunction::Upper => Expr::CaseConversion {
                uppercase: matches!(function, ScalarFunction::Upper),
                name: name.as_bytes().into(),
                operands,
                return_type: None,
                nullable: true,
                length: -1,
            },
            ScalarFunction::Concat => Expr::Concat {
                syntax: crate::ConcatSyntax::Function(name).own_names(),
                operands,
                return_type: None,
                nullable: true,
                length: -1,
            },
            ScalarFunction::ConcatWs => Expr::Concat {
                syntax: crate::ConcatSyntax::WithSeparator(name).own_names(),
                operands,
                return_type: None,
                nullable: true,
                length: -1,
            },
            ScalarFunction::IfNull => Expr::IfNull {
                name: name.as_bytes().into(),
                operands,
                return_type: None,
                nullable: true,
                display_width: catalog_types::ColumnWidth::Default,
            },
            ScalarFunction::Coalesce => Expr::Coalesce {
                operands,
                return_type: None,
                nullable: true,
                display_width: catalog_types::ColumnWidth::Default,
            },
            ScalarFunction::NullIf => Expr::NullIf {
                name: name.as_bytes().into(),
                operands,
                return_type: None,
                nullable: true,
                display_width: catalog_types::ColumnWidth::Default,
            },
        }));
    }
    if let Some(case) = input.case_expression() {
        let value = CaseExpr::bind_parts(case.operand(), case.arms(), case.otherwise(), |node| {
            bind_set_value(node, context, catalog, depth + 1)
        })?;
        return Ok(value.map(|case| Expr::Case(Box::new(case))));
    }
    if let Some((value, negated)) = input.null_test() {
        return Ok(bind_set_value(value, context, catalog, depth + 1)?.map(|operand| {
            Expr::Predicate(Box::new(Predicate::NullTest { operand, negated }))
        }));
    }
    if let Some(value) = input.logical_negation() {
        return Ok(bind_set_value(value, context, catalog, depth + 1)?.map(|operand| {
            Expr::Predicate(Box::new(Predicate::Not(operand)))
        }));
    }
    if let Some(like) = input.like_expression() {
        let Some(subject) = bind_set_value(like.subject, context, catalog, depth + 1)? else {
            return Ok(None);
        };
        let Some(pattern) = bind_set_value(like.pattern, context, catalog, depth + 1)? else {
            return Ok(None);
        };
        let escape = if let Some(syntax) = like.escape {
            let Some(value) = bind_set_value(syntax, context, catalog, depth + 1)? else {
                return Ok(None);
            };
            Some(value)
        } else {
            None
        };
        let result = Predicate::like([subject, pattern], escape, like.negated, like.binary_pattern, context);
        return Ok(result.map(|predicate| Expr::Predicate(Box::new(predicate))));
    }
    if let Some((subject, lower, upper, negated)) = input.between_expression() {
        let Some(subject) = bind_set_value(subject, context, catalog, depth + 1)? else {
            return Ok(None);
        };
        let Some(lower) = bind_set_value(lower, context, catalog, depth + 1)? else {
            return Ok(None);
        };
        let Some(upper) = bind_set_value(upper, context, catalog, depth + 1)? else {
            return Ok(None);
        };
        let comparison_types = [
            crate::type_rules::comparison_type(&subject, &lower),
            crate::type_rules::comparison_type(&subject, &upper),
        ];
        let operators = crate::comparison::bounds(catalog, &subject, &lower, &upper)?;
        let predicate = Predicate::between(subject, lower, upper, comparison_types, operators, negated);
        return Ok(Some(Expr::Predicate(Box::new(predicate))));
    }
    if let Some((subject, values, negated)) = input.membership_list() {
        if values.is_empty() {
            return Ok(None);
        }
        let Some(subject) = bind_set_value(subject, context, catalog, depth + 1)? else {
            return Ok(None);
        };
        let mut operands = Vec::with_capacity(values.len());
        for value in values {
            let Some(value) = bind_set_value(value, context, catalog, depth + 1)? else {
                return Ok(None);
            };
            operands.push(value);
        }
        let Some(comparison_type) = crate::type_rules::membership_comparison_type(&subject, &operands) else { return Ok(None) };
        let operator = crate::comparison::membership(catalog, negated, &subject, &operands)?;
        let predicate = Predicate::membership(subject, operands, comparison_type, operator, negated);
        return Ok(Some(Expr::Predicate(Box::new(predicate))));
    }
    if let Some((value, name)) = input.explicit_collation() {
        let Some(value) = bind_set_value(value, context, catalog, depth + 1)? else {
            return Ok(None);
        };
        let Some(collation) = charset::TextCollation::from_sql_name(name) else {
            return Ok(None);
        };
        if value.operand_type().and_then(::types::LogicalType::text_collation)
            .is_some_and(|rule| rule.charset() != collation.charset()) {
            return Ok(None);
        }
        return Ok(Some(Expr::Collate {
            value: Box::new(value),
            target: query::CollationTarget::Deferred(collation),
        }));
    }
    if let Some((operand, target, charset)) = crate::scalar::scalar_cast(input) {
        let Some(value) = bind_set_value(operand, context, catalog, depth + 1)? else {
            return Ok(None);
        };
        let Some(collation) = cast_target_collation(target, charset, context, catalog)
        else {
            return Ok(None);
        };
        return Ok(Some(Expr::Cast {
            value: Box::new(value),
            output: CastOutput::Deferred {
                syntax: target,
                collation,
            },
        }));
    }
    if let Some(signs) = input.numeric_signs() {
        use parser::UnaryOperand;
        let operand = match signs.operand {
            UnaryOperand::Resolve(node) => bind_set_value(node, context, catalog, depth + 1)?,
            UnaryOperand::MinimumInteger(span) => i16::try_from(span.len()).ok().map(|length| {
                Expr::SignedInteger {
                    value: i64::MIN,
                    length,
                    precision: crate::integral_literal_precision(
                        length, context.infer_decimal_integer, false, context.min_integer_precision,
                    ),
                }
            }),
            UnaryOperand::Literal { kind, integer, text } => {
                crate::scalar::numeric_literal(kind, integer, text, context, false)
            }
        };
        return Ok(operand.map(|value| value.with_numeric_signs(signs.negations)));
    }
    if let Some(value) = input.bitwise_negation() {
        return Ok(
            bind_set_value(value, context, catalog, depth + 1)?.map(|operand| Expr::Bitwise {
                operator: BitwiseOperator::Not,
                operands: Box::new([operand]),
                return_type: None,
                nullable: true,
            }),
        );
    }
    if let Some((operator, left, right)) = input.binary_expression() {
        if let Some((operator, inputs)) = logical_operands(operator, left, right) {
            let mut operands = Vec::new();
            for input in inputs {
                let Some(operand) = bind_set_value(input, context, catalog, depth + 1)? else {
                    return Ok(None);
                };
                operands.push(operand);
            }
            return Ok(Some(Expr::Predicate(Box::new(Predicate::Logical { operator, operands }))));
        }
        enum Operator {
            Arithmetic(ArithmeticOperator),
            Bitwise(BitwiseOperator),
            Comparison(Comparison),
            Concat,
        }
        let operator = match (
            ArithmeticOperator::from_syntax(operator),
            BitwiseOperator::from_binary(operator),
            comparison(operator),
        ) {
            (Some(operator), _, _) => Operator::Arithmetic(operator),
            (_, Some(operator), _) => Operator::Bitwise(operator),
            (_, _, Some(operator)) => Operator::Comparison(operator),
            _ if operator == parser::BinaryOperator::Concat => Operator::Concat,
            _ => return Ok(None),
        };
        let Some(left) = bind_set_value(left, context, catalog, depth + 1)? else {
            return Ok(None);
        };
        let Some(right) = bind_set_value(right, context, catalog, depth + 1)? else {
            return Ok(None);
        };
        let value = match operator {
            Operator::Arithmetic(operator) => Expr::Arithmetic(Box::new(Arithmetic {
                operator,
                left,
                right,
                return_type: None,
                nullable: true,
                precision: -1,
            })),
            Operator::Bitwise(operator) => Expr::Bitwise {
                operator,
                operands: Box::new([left, right]),
                return_type: None,
                nullable: true,
            },
            Operator::Comparison(operator) => {
                let operator = crate::comparison::resolve(catalog, operator, &left, &right)?;
                let comparison_type = crate::type_rules::comparison_type(&left, &right);
                Expr::Predicate(Box::new(Predicate::Compare {
                    operator,
                    comparison_type,
                    left,
                    right,
                }))
            }
            Operator::Concat => Expr::Concat {
                syntax: crate::ConcatSyntax::Operator,
                operands: Box::new([left, right]),
                return_type: None,
                nullable: true,
                length: -1,
            },
        };
        return Ok(Some(value));
    }
    match OperandInput::read(input, context) {
        Some(value @ (OperandInput::Constant(_) | OperandInput::TemporalLiteral(..))) => value
            .bind(
                &Namespace::from_tables(&[]),
                context,
                ColumnScope::FieldList,
                catalog,
            ),
        _ => Ok(None),
    }
}

#[derive(Default)]
pub struct BoundLoadHints<'sql> {
    pub timeout: i64,
    pub parallel_threads: i64,
    pub batch_size: i64,
    pub batch_buffer: Option<&'sql [u8]>,
    pub log_level: Option<&'sql [u8]>,
    pub gather_statistics: bool,
    pub no_gather_statistics: bool,
    pub warnings: Vec<LoadHintWarning>,
}

pub enum LoadHintWarning {
    TimeoutTruncated,
    InvalidLogLevel(i32),
    Unused(NodeKind),
}

pub fn bind_load_hints(
    nodes: &[Node],
    maximum_timeout: i64,
    validate_log_level: impl Fn(&[u8]) -> Result<(), i32>,
) -> BoundLoadHints<'_> {
    use parser::LoadHint;
    let mut hints = BoundLoadHints::default();
    for node in nodes {
        match node.load_hint() {
            LoadHint::Timeout(value) => {
                if value > maximum_timeout {
                    hints.warnings.push(LoadHintWarning::TimeoutTruncated);
                }
                hints.timeout = value.min(maximum_timeout);
            }
            LoadHint::LogLevel(level) if !level.eq_ignore_ascii_case(b"disabled") => {
                match validate_log_level(level) {
                    Ok(()) => hints.log_level = Some(level),
                    Err(code) => hints.warnings.push(LoadHintWarning::InvalidLogLevel(code)),
                }
            }
            LoadHint::BatchSize(size, buffer) => {
                hints.batch_size = size;
                if buffer.is_some() {
                    hints.batch_buffer = buffer;
                }
            }
            LoadHint::Parallel(degree) => hints.parallel_threads = degree,
            LoadHint::GatherStatistics(true) => hints.gather_statistics = true,
            LoadHint::GatherStatistics(false) => hints.no_gather_statistics = true,
            LoadHint::Unused(kind) => hints.warnings.push(LoadHintWarning::Unused(kind)),
            LoadHint::Ignored | LoadHint::LogLevel(_) => {}
        }
    }
    hints
}

pub struct LoadColumn<'a> {
    pub id: u64,
    pub name: &'a [u8],
    pub hidden: bool,
    pub invisible: bool,
    pub virtual_generated: bool,
}

pub struct LoadColumnIdentity {
    pub id: u64,
    pub hidden: bool,
    pub generated: bool,
}

/// Reads column identities from the target snapshot and applies its identifier rules.
pub trait LoadNames {
    fn find_column(&self, name: &[u8]) -> Option<LoadColumnIdentity>;
    fn fold_qualifier(&self, name: &[u8]) -> Vec<u8>;
    fn qualifier_matches(&self, qualifier: &[u8], schema: &[u8]) -> bool;
}

#[derive(Clone, Copy)]
pub struct LoadFieldScope<'a> {
    pub qualifier: &'a [u8],
    pub lowercase_qualifiers: bool,
    pub include_hidden: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum BoundLoadField<'a> {
    Column { id: u64, name: &'a [u8] },
    Variable(&'a [u8]),
    Ignored,
}

#[derive(Debug, PartialEq, Eq)]
pub struct BoundLoadColumn<'a> {
    pub id: u64,
    pub name: &'a [u8],
}

#[derive(Debug, PartialEq, Eq)]
pub enum LoadFieldError<'a> {
    MalformedField,
    EmptyColumnName,
    UnknownColumn,
    UnknownQualifiedColumn(Vec<u8>),
    DuplicateColumn(&'a [u8]),
    GeneratedAssignment(&'a [u8]),
}

pub fn bind_load_fields<'a>(
    inputs: &'a [Node],
    scope: LoadFieldScope<'a>,
    columns: &[LoadColumn<'a>],
    names: &impl LoadNames,
) -> Result<Vec<BoundLoadField<'a>>, LoadFieldError<'a>> {
    if inputs.is_empty() {
        let fields = columns
            .iter()
            .filter(|column| !column.hidden && !column.invisible)
            .map(|column| {
                if column.virtual_generated {
                    BoundLoadField::Ignored
                } else {
                    BoundLoadField::Column {
                        id: column.id,
                        name: column.name,
                    }
                }
            })
            .collect();
        return Ok(fields);
    }
    let mut fields = Vec::with_capacity(inputs.len());
    let mut assigned = HashSet::new();
    for input in inputs {
        if input.kind() == NodeKind::UserVariable {
            fields.push(BoundLoadField::Variable(input.as_text()));
            continue;
        }
        // LOAD DATA's input-list qualifiers currently match the target schema.
        let (column, name) = bind_column(input, scope, names, |part, schema| {
            names.qualifier_matches(part, schema)
        })?;
        if !assigned.insert(column.id) {
            return Err(LoadFieldError::DuplicateColumn(name));
        }
        fields.push(BoundLoadField::Column {
            id: column.id,
            name,
        });
    }
    Ok(fields)
}

pub fn bind_load_assignment_target<'a>(
    target: &'a Node,
    scope: LoadFieldScope<'_>,
    names: &impl LoadNames,
) -> Result<BoundLoadColumn<'a>, LoadFieldError<'a>> {
    // SET follows the existing exact comparison against the table name.
    let (column, name) = bind_column(target, scope, names, |part, table| part == table)?;
    if column.generated {
        return Err(LoadFieldError::GeneratedAssignment(name));
    }
    Ok(BoundLoadColumn {
        id: column.id,
        name,
    })
}

fn bind_column<'a>(
    input: &'a Node,
    scope: LoadFieldScope<'_>,
    names: &impl LoadNames,
    matches: impl Fn(&[u8], &[u8]) -> bool,
) -> Result<(LoadColumnIdentity, &'a [u8]), LoadFieldError<'a>> {
    let Some((name, qualifiers)) = input.column_path().and_then(<[_]>::split_last) else {
        return Err(LoadFieldError::MalformedField);
    };
    let name = name.as_text();
    let qualifiers: Vec<_> = qualifiers
        .iter()
        .map(|part| {
            let name = part.as_text();
            if scope.lowercase_qualifiers && !name.is_empty() {
                Cow::Owned(names.fold_qualifier(name))
            } else {
                Cow::Borrowed(name)
            }
        })
        .collect();
    if qualifiers
        .iter()
        .any(|part| !part.is_empty() && !matches(part, scope.qualifier))
    {
        let mut qualified = Vec::new();
        if qualifiers.last().is_some_and(|part| !part.is_empty()) {
            for part in qualifiers.iter().filter(|part| !part.is_empty()) {
                qualified.extend_from_slice(part);
                qualified.push(b'.');
            }
        }
        qualified.extend_from_slice(name);
        return Err(LoadFieldError::UnknownQualifiedColumn(qualified));
    }
    if name.is_empty() {
        return Err(LoadFieldError::EmptyColumnName);
    }
    let column = names
        .find_column(name)
        .filter(|column| scope.include_hidden || !column.hidden || column.generated)
        .ok_or(LoadFieldError::UnknownColumn)?;
    Ok((column, name))
}
