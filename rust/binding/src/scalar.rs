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

use crate::namespace::LookupError;
use crate::arithmetic::NumericSigns;
use crate::arithmetic::BindArithmeticOperator;
use crate::arithmetic::BindArithmetic;
use std::borrow::Cow;

use ::types::cast::{CastSyntax, CastTarget, StringCastKind, TemporalCastKind};
use ::types::LogicalType;
use charset::TextCollation;
use parser::expression::{
    JsonDocumentFunction, NumericFunction, ScalarFunction, StringEditFunction,
    StringIntegerFunction, StringLengthKind, TrimFunction,
};
use parser::{BinaryOperator, LiteralKind, Node, NodeKind};

use crate::aggregate::AggregateInput;
use crate::case::CaseInput;
use crate::grouping::bind_column_reference;
use crate::namespace::{
    bind_catalog_column, bind_column, bind_outer_column, bind_subquery, FulltextMatches, Namespace,
};
use crate::predicate::PredicateInput;
use crate::tail::{catalog_output_column, OutputReference};
use crate::type_rules::merge_string_collation;
use crate::types::{self, string_collation, ColumnWidth, StringShape};
use crate::window::WindowInput;
use crate::{
    integral_literal_precision, ordinary_column_path, Arithmetic, ArithmeticOperator, BitwiseOperator,
    BoundParameter, BoundTemporalLiteral, ColumnScope, Expr, LiteralForm, ParameterLookup,
    BindingContext, TemporalConversionError, TemporalKind, TemporalValue, ColumnRef,
};
use ::types::{IntegerWidth, LobSize};

pub(crate) const MAX_EXPRESSION_DEPTH: usize = 64;

pub use query::CastOutput;

/// Outer None rejects an unsupported charset. A valid cast may produce
/// bytes or a non-string type, both of which carry no text collation.
pub(crate) fn cast_target_collation(
    target: CastSyntax,
    charset: &[u8],
    context: BindingContext<'_>,
    catalog: &impl crate::CatalogSnapshot,
) -> Option<Option<TextCollation>> {
    match target {
        CastSyntax::Json => Some(Some(TextCollation::DEFAULT)),
        CastSyntax::String {
            kind: StringCastKind::Char,
            ..
        } => {
            if charset.is_empty() {
                Some(Some(context.cast_default_collation))
            } else {
                catalog.charset_collation(charset).map(Some)
            }
        }
        _ => Some(None),
    }
}

fn temporal_cast_type(kind: TemporalCastKind, scale: i16) -> Option<LogicalType> {
    match kind {
        TemporalCastKind::Date => Some(LogicalType::DATE),
        TemporalCastKind::DateTime => LogicalType::datetime(scale.try_into().ok()?),
        TemporalCastKind::Time => LogicalType::time(scale.try_into().ok()?),
        TemporalCastKind::Year => Some(LogicalType::YEAR),
    }
}

fn decimal_cast_type(precision: u8, scale: u8) -> (LogicalType, ColumnWidth) {
    let declaration = LogicalType::decimal(precision, scale).expect("bound DECIMAL cast");
    (declaration, ColumnWidth::Length(precision.into()))
}

#[derive(Clone, Copy)]
pub(crate) enum DefaultColumnScope<'a> {
    Disabled,
    Statement,
    Projection(&'a dyn Fn() -> bool),
}

impl DefaultColumnScope<'_> {
    fn allows_binding(self, declaration: &LogicalType) -> bool {
        match self {
            Self::Disabled => false,
            Self::Statement => true,
            // The host materializes a TIMESTAMP default as a constant before
            // another clause resolves its projection alias.
            Self::Projection(allowed) => declaration.is_timestamp() || allowed(),
        }
    }
}

pub(crate) enum OperandInput<'sql> {
    Column(&'sql [Node]),
    DefaultColumn(&'sql [Node]),
    InsertedColumn(&'sql [Node]),
    Constant(Expr),
    TemporalLiteral(TemporalKind, &'sql [u8]),
    StatementTimestamp {
        utc: bool,
        precision: u8,
    },
    FromUnixTime(Box<Self>),
    UnixTimestamp(Option<Box<Self>>),
    Parameter(usize),
    ViewVariable,
    JsonValueDefaultNull,
    Arithmetic(ArithmeticOperator, Box<[Self; 2]>),
    Bitwise(BitwiseOperator, Box<[Self]>),
    Numeric(NumericFunction, &'sql str, Box<[Self]>),
    Round(&'sql str, Box<[Self]>),
    Truncate(Box<[Self]>),
    Power(&'sql str, Box<[Self]>),
    Logarithm(&'sql str, Box<[Self]>),
    CaseConversion(bool, &'sql str, Box<[Self]>),
    StringLength(StringLengthKind, &'sql str, Box<[Self]>),
    StringInteger(StringIntegerFunction, &'sql str, Box<[Self]>),
    JsonDocument(
        JsonDocumentFunction,
        &'sql str,
        Box<[Self]>,
        Option<(CastSyntax, &'sql [u8])>,
    ),
    Trim(TrimFunction, &'sql str, Box<[Self]>),
    StringEdit(StringEditFunction, &'sql str, Box<[Self]>),
    CharsetFunction {
        function: StringEditFunction,
        values: Box<[Self]>,
        charset: Option<&'sql [u8]>,
    },
    WeightString(Box<Self>, crate::weight_string::WeightString),
    Concat(crate::ConcatSyntax<&'sql str>, Box<[Self]>),
    IfNull(&'sql str, Box<[Self]>),
    Coalesce(Box<[Self]>),
    NullIf(&'sql str, Box<[Self]>),
    MatchAgainst(parser::FulltextMode, &'sql [Node], Box<Self>),
    ElasticMatch {
        columns: &'sql [Node],
        search: Box<Self>,
        options: Box<Self>,
    },
    MatchScore,
    NumericSigns(Box<Self>, usize),
    NamedCast(Box<Self>, Option<&'sql str>, &'sql str, &'sql [Node]),
    QualifiedOperator(&'sql str, &'sql str, Box<[Self]>),
    Call(Option<&'sql str>, &'sql str, Box<[Self]>),
    Cast {
        value: Box<Self>,
        target: CastSyntax,
        charset: &'sql [u8],
    },
    Collate {
        value: Box<Self>,
        name: &'sql [u8],
    },
    Case(Box<CaseInput<'sql>>),
    Aggregate(AggregateInput<'sql>),
    Window(WindowInput<'sql>),
    Predicate(Box<PredicateInput<'sql>>),
    Row(Vec<Self>),
    Subquery(&'sql Node),
}

impl<'sql> OperandInput<'sql> {
    pub(crate) fn read(node: &'sql Node, context: BindingContext<'_>) -> Option<Self> {
        Self::read_nested(node, context, false, 0)
    }

    /// A PostgreSQL row constructor is one output column. Keep tuple predicate
    /// parsing separate so row-width checks still apply to comparisons.
    pub(crate) fn read_projection(
        node: &'sql Node,
        context: BindingContext<'_>,
        depth: usize,
    ) -> Option<Self> {
        if context.catalog_types {
            if let Some(row) = node.row_expression() {
                if depth >= MAX_EXPRESSION_DEPTH {
                    return None;
                }
                let fields = row.iter()
                    .map(|field| Self::read_projection(field, context, depth + 1))
                    .collect::<Option<Vec<_>>>()?;
                return Some(Self::Row(fields));
            }
        }
        Self::read_nested(node, context, false, depth)
    }

    pub(crate) fn read_membership_operand(
        node: &'sql Node,
        context: BindingContext<'_>,
        depth: usize,
    ) -> Option<Self> {
        if let Some(row) = node.row_expression() {
            let items = row
                .iter()
                .map(|item| Self::read_nested(item, context, false, depth))
                .collect::<Option<Vec<_>>>()?;
            Some(Self::Row(items))
        } else {
            Self::read_nested(node, context, false, depth)
        }
    }

    pub(crate) fn read_nested(
        node: &'sql Node,
        context: BindingContext<'_>,
        arithmetic_precision: bool,
        depth: usize,
    ) -> Option<Self> {
        if context.view_definition
            && ((!context.catalog_types && node.kind() == NodeKind::Parameter)
                || matches!(node.kind(), NodeKind::GetUserVariable | NodeKind::SystemVariable))
        {
            return Some(Self::ViewVariable);
        }
        if let Some((utc, precision)) = node.statement_timestamp() {
            return Some(Self::StatementTimestamp {
                utc,
                precision: ::types::LogicalType::check_fractional_seconds(precision)?,
            });
        }
        if let Some((name, args)) = node.unqualified_function() {
            if name.eq_ignore_ascii_case("from_unixtime") {
                let [seconds] = args else { return None };
                let seconds = Self::read_nested(seconds, context, false, depth + 1)?;
                return Some(Self::FromUnixTime(Box::new(seconds)));
            }
            if name.eq_ignore_ascii_case("unix_timestamp") {
                return match args {
                    [] => Some(Self::UnixTimestamp(None)),
                    [local] => {
                        let local = Self::read_nested(local, context, false, depth + 1)?;
                        Some(Self::UnixTimestamp(Some(Box::new(local))))
                    }
                    _ => None,
                };
            }
        }
        if let Some(literal) = node.literal() {
            if literal.kind == LiteralKind::Placeholder {
                return Some(Self::Parameter(literal.integer as usize));
            }
            if literal.hidden {
                return None;
            }
            if literal.kind == LiteralKind::Null && literal.integer == 0 {
                return Some(Self::Constant(Expr::Null));
            }
            if literal.kind == LiteralKind::Boolean {
                return Some(Self::Constant(Expr::Boolean(literal.integer == 1)));
            }
            if let Some(kind) = crate::temporal::literal_kind(literal.kind) {
                return Some(Self::TemporalLiteral(kind, literal.text));
            }
            let charset = if literal.kind == LiteralKind::NationalString && !literal.concatenated && literal.charset.is_empty() {
                crate::types::NATIONAL_CHARSET.sql_name()
            } else {
                literal.charset
            };
            if matches!(literal.kind, LiteralKind::String | LiteralKind::NationalString)
                || (literal.kind == LiteralKind::Binary && !charset.is_empty())
            {
                let collation = match charset {
                    "" => Some(context.connection_collation),
                    name => Some(charset::CharacterSet::from_sql_name(name.as_bytes())?.default_collation()),
                };
                let (bytes, form) = if literal.kind == LiteralKind::Binary {
                    (Cow::Owned(parser::decode_binary_literal(literal.text, literal.binary_notation)), LiteralForm::Hex)
                } else {
                    (Cow::Borrowed(literal.text), LiteralForm::Text)
                };
                return text_literal(bytes, collation, form).map(Self::Constant);
            }
            if literal.kind == LiteralKind::Binary && literal.charset.is_empty() {
                let bytes = parser::decode_binary_literal(literal.text, literal.binary_notation);
                return Some(Self::Constant(Expr::Literal(Box::new(
                    crate::Literal {
                        form: LiteralForm::Hex,
                        return_type: LogicalType::varbinary(bytes.len().try_into().ok()?),
                        bytes: bytes.into_boxed_slice(),
                    },
                ))));
            }
            return numeric_literal(
                literal.kind,
                literal.integer,
                literal.text,
                context,
                arithmetic_precision,
            )
            .map(Self::Constant);
        }
        if let Some(path) = (if context.catalog_types {
            node.column_path().filter(|path| (1..=3).contains(&path.len()))
        } else { ordinary_column_path(node, context.hidden_rowid_visible) })
            .or_else(|| context.unicode_column_names.then(|| crate::unicode_column_path(node, context.hidden_rowid_visible)).flatten())
        {
            if context.catalog_types && matches!(path, [name]
                if name.as_text() == b"current_schema" && !parser::query::identifier_is_quoted(name)) {
                return Some(Self::Call(None, "current_schema", Box::new([])));
            }
            return Some(Self::Column(path));
        }
        if let Some(column) = node.default_value_column()
            .filter(|_| !matches!(context.default_column_scope, DefaultColumnScope::Disabled))
        {
            return ordinary_column_path(column, false)
                .or_else(|| context.unicode_column_names.then(|| crate::unicode_column_path(column, false)).flatten())
                .map(Self::DefaultColumn);
        }
        if context.allow_inserted_values {
            if let Some(column) = node.inserted_value_column() {
                return ordinary_column_path(column, false)
                    .or_else(|| context.unicode_column_names.then(|| crate::unicode_column_path(column, false)).flatten())
                    .map(Self::InsertedColumn);
            }
        }
        if let Some(query) = node.scalar_query() {
            return Some(Self::Subquery(query));
        }
        if depth >= MAX_EXPRESSION_DEPTH {
            return None;
        }
        if let Some(signs) = node.numeric_signs() {
            use parser::UnaryOperand;
            let operand = match signs.operand {
                UnaryOperand::Resolve(operand) => Self::read_nested(operand, context, arithmetic_precision, depth + 1)?,
                UnaryOperand::MinimumInteger(span) => {
                    let length = i16::try_from(span.len()).ok()?;
                    Self::Constant(Expr::SignedInteger {
                        value: i64::MIN,
                        length,
                        precision: crate::integral_literal_precision(
                            length, context.infer_decimal_integer, arithmetic_precision, context.min_integer_precision,
                        ),
                    })
                }
                UnaryOperand::Literal { kind, integer, text } => Self::Constant(
                    numeric_literal(kind, integer, text, context, arithmetic_precision)?,
                ),
            };
            return Some(Self::NumericSigns(Box::new(operand), signs.negations));
        }
        if let Some((mode, columns, search)) = node.match_against() {
            use parser::FulltextMode;
            if !matches!(mode, FulltextMode::Natural | FulltextMode::Boolean | FulltextMode::Phrase) {
                return None;
            }
            let search = Self::read_nested(search, context, false, depth + 1)?;
            return search.is_constant().then(|| Self::MatchAgainst(mode, columns, Box::new(search)));
        }
        if let Some((columns, search, options)) = node.elastic_match() {
            let search = Self::read_nested(search, context, false, depth + 1)?;
            let options = Self::read_nested(options, context, false, depth + 1)?;
            return (search.is_constant() && options.is_constant()).then(|| Self::ElasticMatch {
                columns, search: Box::new(search), options: Box::new(options),
            });
        }
        if node.is_match_score() {
            return Some(Self::MatchScore);
        }
        if let Some((value, options)) = crate::weight_string::WeightString::read(node) {
            let value = Self::read_operand(value, context, depth + 1)?;
            return Some(Self::WeightString(Box::new(value), options));
        }
        if let Some(parser::expression::CharsetFunction { function, values, charset }) = node.charset_function() {
            let values = values.iter()
                .map(|value| Self::read_operand(value, context, depth + 1))
                .collect::<Option<Box<[_]>>>()?;
            return Some(Self::CharsetFunction { function, values, charset });
        }
        if let Some(((target, charset), document, path, arguments)) = json_query_input(node) {
            let mut operands = vec![
                Self::read_nested(document, context, false, depth + 1)?,
                Self::read_nested(path, context, false, depth + 1)?,
            ];
            operands.extend(arguments.map(|value| Self::Constant(json_option_integer(value))));
            return Some(Self::JsonDocument(
                JsonDocumentFunction::Query,
                "json_query",
                operands.into_boxed_slice(),
                Some((target, charset)),
            ));
        }
        if let Some(input) = json_value_input(node) {
            let JsonValueInput::Call {
                target,
                charset,
                arguments,
            } = input
            else {
                // Nested calls use the host's expression-wide diagnostic order.
                return (depth == 0).then_some(Self::JsonValueDefaultNull);
            };
            let operands = arguments
                .into_iter()
                .map(|argument| match argument {
                    JsonValueArgument::Sql(node) => {
                        Self::read_nested(node, context, false, depth + 1)
                    }
                    JsonValueArgument::Constant(value) => Some(Self::Constant(
                        value.map_or(Expr::Null, json_option_integer),
                    )),
                })
                .collect::<Option<Box<[_]>>>()?;
            return Some(Self::JsonDocument(
                JsonDocumentFunction::Value,
                "json_value",
                operands,
                Some((target, charset)),
            ));
        }
        if let Some((function, name, arguments)) = node.scalar_function() {
            let operands = arguments
                .iter()
                .map(|arg| match function {
                    ScalarFunction::Round => Self::read_operand(arg, context, depth + 1),
                    ScalarFunction::StringEdit(
                        StringEditFunction::Repeat
                        | StringEditFunction::Space
                        | StringEditFunction::Left
                        | StringEditFunction::Right
                        | StringEditFunction::Substring
                        | StringEditFunction::SubstringIndex
                        | StringEditFunction::Elt
                        | StringEditFunction::MakeSet
                        | StringEditFunction::ExportSet
                        | StringEditFunction::Hex
                        | StringEditFunction::Unhex
                        | StringEditFunction::ConvertBase
                        | StringEditFunction::ToBase64
                        | StringEditFunction::FromBase64,
                    )
                    | ScalarFunction::StringInteger(
                        StringIntegerFunction::Locate
                        | StringIntegerFunction::Ascii
                        | StringIntegerFunction::Ord,
                    ) if arg.as_unary().is_some_and(|unary| {
                        let operand = unary.operand();
                        operand.kind() != NodeKind::Parenthesized && operand.literal().is_some()
                    }) =>
                    {
                        Self::read_operand(arg, context, depth + 1)
                    }
                    _ => Self::read_nested(arg, context, false, depth + 1),
                })
                .collect::<Option<Box<[_]>>>()?;
            return Some(match function {
                ScalarFunction::Numeric(function) => Self::Numeric(function, name, operands),
                ScalarFunction::Round => Self::Round(name, operands),
                ScalarFunction::Truncate => Self::Truncate(operands),
                ScalarFunction::Power => Self::Power(name, operands),
                ScalarFunction::Logarithm => Self::Logarithm(name, operands),
                ScalarFunction::StringEdit(function) => Self::StringEdit(function, name, operands),
                ScalarFunction::Trim(function) => Self::Trim(function, name, operands),
                ScalarFunction::StringLength(kind) => Self::StringLength(kind, name, operands),
                ScalarFunction::StringInteger(function) => {
                    Self::StringInteger(function, name, operands)
                }
                ScalarFunction::JsonDocument(function) => {
                    Self::JsonDocument(function, name, operands, None)
                }
                ScalarFunction::Lower | ScalarFunction::Upper => {
                    Self::CaseConversion(matches!(function, ScalarFunction::Upper), name, operands)
                }
                ScalarFunction::Concat => Self::Concat(crate::ConcatSyntax::Function(name), operands),
                ScalarFunction::ConcatWs => Self::Concat(crate::ConcatSyntax::WithSeparator(name), operands),
                ScalarFunction::IfNull => Self::IfNull(name, operands),
                ScalarFunction::Coalesce => Self::Coalesce(operands),
                ScalarFunction::NullIf => Self::NullIf(name, operands),
            });
        }
        if let Some((value, name)) = node.explicit_collation() {
            let value = Self::read_nested(value, context, false, depth + 1)?;
            return Some(Self::Collate { value: Box::new(value), name });
        }
        if let Some((value, schema, name, params)) = node.named_cast().filter(|_| context.catalog_types) {
            let operand = Self::read_nested(value, context, false, depth + 1)?;
            return Some(Self::NamedCast(Box::new(operand), schema, name, params));
        }
        if let Some((operand, target, charset)) = scalar_cast(node) {
            let value = Self::read_nested(operand, context, false, depth + 1)?;
            return Some(Self::Cast { value: Box::new(value), target, charset });
        }
        if let Some(case) = CaseInput::read(node, context, depth) {
            return Some(Self::Case(Box::new(case)));
        }
        if let Some(aggregate) = AggregateInput::read(node, context, depth) {
            return Some(Self::Aggregate(aggregate));
        }
        if let Some(window) = WindowInput::read(node, context, depth) {
            return Some(Self::Window(window));
        }
        if let Some((schema, symbol, args)) = node.qualified_operator() {
            let operands = args.iter().map(|a| Self::read_nested(a, context, false, depth+1))
                .collect::<Option<Box<[_]>>>()?;
            return Some(Self::QualifiedOperator(schema, symbol, operands));
        }
        if let Some((schema, name, args)) = node.function_call() {
            let schema = match schema {
                [] => None,
                [ns] if context.catalog_types => Some(std::str::from_utf8(ns.as_text()).ok()?),
                _ => return None,
            };
            let operands = args.iter().map(|a| Self::read_nested(a, context, false, depth+1))
                .collect::<Option<Box<[_]>>>()?;
            return Some(Self::Call(schema, name, operands));
        }
        if let Some(predicate) = PredicateInput::read(node, context, depth) {
            return Some(Self::Predicate(Box::new(predicate)));
        }
        if let Some(value) = node.bitwise_negation() {
            let value = Self::read_nested(value, context, false, depth + 1)?;
            return Some(Self::Bitwise(BitwiseOperator::Not, Box::new([value])));
        }
        let (operator, left, right) = node.binary_expression()?;
        if operator == BinaryOperator::Concat {
            let left = Self::read_nested(left, context, false, depth + 1)?;
            let right = Self::read_nested(right, context, false, depth + 1)?;
            return Some(Self::Concat(crate::ConcatSyntax::Operator, Box::new([left, right])));
        }
        if let Some(operator) = BitwiseOperator::from_binary(operator) {
            let left = Self::read_nested(left, context, false, depth + 1)?;
            let right = Self::read_nested(right, context, false, depth + 1)?;
            return Some(Self::Bitwise(operator, Box::new([left, right])));
        }
        let operator = ArithmeticOperator::from_syntax(operator)?;
        let precision = operator.adjusts_literal_precision();
        let left = Self::read_nested(left, context, precision, depth + 1)?;
        let right = Self::read_nested(right, context, precision, depth + 1)?;
        Some(Self::Arithmetic(operator, Box::new([left, right])))
    }

    pub(crate) fn read_operand(node: &'sql Node, context: BindingContext<'_>, depth: usize) -> Option<Self> {
        Self::read_nested(node, context, false, depth)
    }

    pub(crate) fn is_constant(&self) -> bool {
        match self {
            Self::Constant(_) | Self::TemporalLiteral(..) | Self::Parameter(_) => true,
            Self::Arithmetic(_, operands) => operands.iter().all(Self::is_constant),
            Self::Bitwise(_, operands) => operands.iter().all(Self::is_constant),
            Self::NumericSigns(operand, _) | Self::Collate { value: operand, .. } => operand.is_constant(),
            _ => false,
        }
    }

    pub(crate) fn references_column(&self) -> bool {
        match self {
            Self::Column(_) | Self::DefaultColumn(_) | Self::InsertedColumn(_) | Self::MatchAgainst(..)
            | Self::ElasticMatch { .. } | Self::MatchScore => true,
            Self::Arithmetic(_, operands) => operands.iter().any(Self::references_column),
            Self::QualifiedOperator(_, _, operands) | Self::Call(_, _, operands) | Self::Bitwise(_, operands) | Self::Numeric(_, _, operands)
            | Self::Round(_, operands) | Self::Truncate(operands) | Self::Power(_, operands)
            | Self::Logarithm(_, operands) | Self::Concat(_, operands) | Self::CaseConversion(_, _, operands) | Self::StringLength(_, _, operands) | Self::StringInteger(_, _, operands) | Self::Trim(_, _, operands) | Self::StringEdit(_, _, operands)
            | Self::JsonDocument(_, _, operands, _)
            | Self::IfNull(_, operands) | Self::Coalesce(operands)
            | Self::NullIf(_, operands)
            | Self::CharsetFunction { values: operands, .. } =>
                operands.iter().any(Self::references_column),
            Self::NamedCast(value, ..) | Self::Cast { value, .. } | Self::Collate { value, .. } | Self::FromUnixTime(value) =>
                value.references_column(),
            Self::NumericSigns(value, _) | Self::WeightString(value, _) => value.references_column(),
            Self::UnixTimestamp(local) => local.as_deref().is_some_and(Self::references_column),
            Self::Case(case) => case.references_column(),
            Self::Aggregate(aggregate) => aggregate.references_column(),
            Self::Window(window) => window.references_column(),
            Self::Predicate(predicate) => predicate.references_column(),
            Self::Row(items) => items.iter().any(Self::references_column),
            _ => false,
        }
    }

    pub(crate) fn membership_size(&self) -> usize {
        match self {
            Self::Predicate(predicate) => predicate.membership_size(),
            _ => 0,
        }
    }

    pub(crate) fn bind(
        &self,
        scope: &Namespace<'_, 'sql>,
        context: BindingContext<'_>,
        location: ColumnScope,
        parameters: &impl crate::BindingCatalog,
    ) -> error::Result<Option<Expr>> {
        let value = match self {
            Self::DefaultColumn(path) => {
                if matches!(context.default_column_scope, DefaultColumnScope::Disabled)
                    || scope.set_output || context.view_definition
                    || !matches!(
                        location,
                        ColumnScope::FieldList | ColumnScope::Where | ColumnScope::On
                            | ColumnScope::Order | ColumnScope::Group
                            | ColumnScope::Having | ColumnScope::HavingAggregate
                    )
                {
                    return Ok(None);
                }
                let supports_default = |column: &crate::Var| {
                    let declaration = &column.column_type.logical_type;
                    !column.generated
                        && context.default_column_scope.allows_binding(declaration)
                        && (declaration.is_numeric()
                            || declaration.is_text()
                            || declaration.is_bit()
                            || declaration.is_enum_or_set()
                            || declaration.is_json()
                            || declaration.is_temporal())
                };
                let column = if let Some(duplicate) = scope.duplicate_key {
                    let target =
                        duplicate.bind_target_column(path, scope, context, false, parameters);
                    if matches!(target, Err(LookupError::UnknownColumn(..))) {
                        if let Ok(Some(source)) = duplicate.bind_select_column(
                            path,
                            context,
                            false,
                            parameters,
                            supports_default,
                        ) {
                            return Ok(Some(Expr::DefaultColumn(Box::new(source))));
                        }
                    }
                    target
                } else if matches!(location, ColumnScope::Group | ColumnScope::Having | ColumnScope::HavingAggregate) {
                    match bind_column_reference(path, scope, context, location, parameters) {
                        Ok(Some(reference)) => {
                            let Expr::Column(value) = scope.target(&reference) else {
                                return Ok(None);
                            };
                            Ok(value.clone())
                        }
                        Err(error) => match error.downcast::<LookupError>() {
                            Ok(lookup) => Err(lookup),
                            Err(_) => return Ok(None),
                        },
                        _ => return Ok(None),
                    }
                } else if location == ColumnScope::Order {
                    let reference = bind_catalog_column(path, scope, context, location, parameters);
                    if let (Err(LookupError::UnknownColumn(..)), [name]) = (&reference, *path) {
                        match catalog_output_column(scope, name.as_text(), location, parameters) {
                            Ok(OutputReference::Found(output)) => {
                                let Expr::Column(value) = scope.target(&output) else {
                                    return Ok(None);
                                };
                                Ok(value.clone())
                            }
                            Ok(OutputReference::Missing) => reference,
                            _ => return Ok(None),
                        }
                    } else {
                        reference
                    }
                } else if context.unicode_column_names {
                    bind_catalog_column(path, scope, context, location, parameters)
                } else {
                    bind_column(path, scope, context, location)
                };
                let (column, outer_levels) = match column {
                    Ok(ColumnRef::Column(column)) => (column, 0),
                    Err(error @ LookupError::UnknownColumn(..)) => {
                        let Ok(Some(Expr::OuterColumn { levels, value: ColumnRef::Column(column) })) =
                            bind_outer_column(path, scope, context, location, error, parameters)
                        else {
                            return Ok(None);
                        };
                        (column, levels)
                    }
                    _ => return Ok(None),
                };
                let mut owner = scope;
                for _ in 0..outer_levels {
                    let Some(parent) = owner.query.and_then(|frame| frame.parent) else {
                        return Ok(None);
                    };
                    owner = parent.namespace;
                }
                let row_alias = owner.duplicate_key.is_some_and(|duplicate| duplicate.is_row_alias_column(&column));
                if !supports_default(&column)
                    || (!row_alias && !owner.tables.iter().any(|table| {
                        table.id == column.relation
                            && matches!(
                                table.relation,
                                crate::RangeTableEntry::Table(_)
                                    | crate::RangeTableEntry::Derived { .. }
                                    | crate::RangeTableEntry::View { .. }
                                    | crate::RangeTableEntry::CommonTable { .. }
                            )
                    }))
                {
                    return Ok(None);
                }
                let value = ColumnRef::Column(column);
                let argument = if outer_levels == 0 {
                    Expr::Column(value)
                } else {
                    Expr::OuterColumn { levels: outer_levels, value }
                };
                Expr::DefaultColumn(Box::new(argument))
            }
            Self::InsertedColumn(path) => {
                let Some(duplicate) = scope.duplicate_key else {
                    return Ok(None);
                };
                return duplicate.bind_column(path, scope, context, true, parameters);
            }
            Self::Column(path) if matches!(
                location, ColumnScope::Group | ColumnScope::Having | ColumnScope::HavingAggregate
            ) => {
                return match bind_column_reference(path, scope, context, location, parameters) {
                    Err(error) if LookupError::missing(&error).is_some() => {
                        bind_outer_column(path, scope, context, location, error, parameters)
                    }
                    result => result,
                };
            }
            Self::Column(path) => {
                if let Some(duplicate) = scope.duplicate_key {
                    return duplicate.bind_column(path, scope, context, false, parameters);
                }
                let column = if context.unicode_column_names || location == ColumnScope::Order {
                    bind_catalog_column(path, scope, context, location, parameters)
                } else {
                    bind_column(path, scope, context, location)
                };
                match column {
                    Ok(column) => Expr::Column(column),
                    Err(error @ LookupError::UnknownColumn(..)) => {
                        if let (ColumnScope::Order, [name]) = (location, *path) {
                            match catalog_output_column(scope, name.as_text(), location, parameters)? {
                                OutputReference::Found(expression) => return Ok(Some(expression)),
                                OutputReference::NeedsParameterEquality => return Ok(None),
                                OutputReference::Missing => (),
                            }
                        }
                        if location == ColumnScope::Order && scope.query.is_some_and(|frame| frame.parent.is_some())
                            && path.iter().any(|name| !name.as_text().is_ascii())
                        {
                            return Ok(None);
                        }
                        return bind_outer_column(path, scope, context, location, error, parameters);
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            Self::Constant(value) => value.clone(),
            Self::MatchAgainst(mode, columns, search) => {
                if matches!(location, ColumnScope::From | ColumnScope::NamedWindow)
                    || (*mode == parser::FulltextMode::Phrase
                        && !matches!(location, ColumnScope::Where | ColumnScope::Having))
                {
                    return Ok(None);
                }
                if scope.query.is_some_and(|frame| !frame.register_fulltext(FulltextMatches::Against)) {
                    return Ok(None);
                }
                let mut references = Vec::with_capacity(columns.len());
                for node in *columns {
                    let Some(value) = bind_match_column(node, scope, context, location, parameters)? else {
                        return Ok(None);
                    };
                    references.push(value);
                }
                let Some(search) = search.bind(scope, context, location, parameters)? else {
                    return Ok(None);
                };
                Expr::MatchAgainst { mode: *mode, columns: references.into(), search: Box::new(search) }
            }
            Self::ElasticMatch { columns, search, options } => {
                if location != ColumnScope::Where
                    || !scope.query.is_some_and(|frame| frame.register_fulltext(FulltextMatches::Elastic))
                {
                    return Ok(None);
                }
                let mut bound_columns = Vec::with_capacity(columns.len());
                for column in *columns {
                    let Some((node, boost)) = column.weighted_match_column() else { return Ok(None) };
                    let Some(column) = bind_match_column(node, scope, context, location, parameters)? else {
                        return Ok(None);
                    };
                    let Some(boost) = Self::read_operand(boost, context, 0).filter(Self::is_constant) else {
                        return Ok(None);
                    };
                    let Some(boost) = boost.bind(scope, context, location, parameters)? else {
                        return Ok(None);
                    };
                    bound_columns.push((column, boost));
                }
                let Some(search) = search.bind(scope, context, location, parameters)? else { return Ok(None) };
                let Some(options) = options.bind(scope, context, location, parameters)? else { return Ok(None) };
                Expr::ElasticMatch { columns: bound_columns.into(), search: Box::new(search), options: Box::new(options) }
            }
            Self::MatchScore => {
                if matches!(location, ColumnScope::From | ColumnScope::Where | ColumnScope::On | ColumnScope::NamedWindow)
                    || !scope.query.is_some_and(|frame| frame.fulltext.get() == FulltextMatches::Elastic)
                {
                    return Ok(None);
                }
                Expr::MatchScore
            }
            Self::StatementTimestamp { utc, precision } => Expr::StatementTimestamp {
                utc: *utc,
                return_type: LogicalType::datetime((*precision).into()).unwrap(),
            },
            Self::FromUnixTime(seconds) => {
                let Some(seconds) = seconds.bind(scope, context, location, parameters)? else {
                    return Ok(None);
                };
                use ::types::LogicalType;
                let digits = match seconds.try_return_type() {
                    Some(logical_type)
                        if logical_type.is_integer() || logical_type == &LogicalType::NULL =>
                    {
                        0
                    }
                    Some(logical_type) if let Some(decimal) = logical_type.decimal_parts() => {
                        decimal
                            .1
                            .min(::types::LogicalType::MAX_FRACTIONAL_SECONDS)
                    }
                    _ => return Ok(None),
                };
                let precision =
                    ::types::LogicalType::check_fractional_seconds(u64::from(digits)).unwrap();
                Expr::FromUnixTime {
                    seconds: Box::new(seconds),
                    return_type: LogicalType::datetime(precision.into()).unwrap(),
                }
            }
            Self::UnixTimestamp(None) => Expr::UnixTimestamp {
                local: None,
                return_type: LogicalType::I64,
            },
            Self::UnixTimestamp(Some(local)) => {
                let Some(local) = local.bind(scope, context, location, parameters)? else {
                    return Ok(None);
                };
                use ::types::{LogicalType};
                let digits = match local.try_return_type() {
                    Some(logical_type) if logical_type == &LogicalType::NULL => 0,
                    Some(logical_type)
                        if (logical_type.is_datetime() || logical_type.is_timestamp())
                            && let Some(precision) =
                                logical_type.fractional_seconds_precision() =>
                    {
                        precision
                    }
                    _ => return Ok(None),
                };
                let decimal =
                    (digits != 0).then(|| LogicalType::decimal(12 + digits, digits).unwrap());
                Expr::UnixTimestamp {
                    local: Some(Box::new(local)),
                    return_type: decimal.unwrap_or(LogicalType::I64),
                }
            }
            Self::TemporalLiteral(kind, text) => {
                let converter = context.temporal_converter.ok_or_else(sql_error::unsupported)?;
                let TemporalValue { value, scale } = converter.convert(*kind, text).map_err(|error| {
                    use sql_error::{Diagnostic, SqlState};
                    match error {
                        TemporalConversionError::Unavailable => sql_error::unsupported(),
                        TemporalConversionError::OutOfRange => Diagnostic::error(
                            SqlState::DATETIME_FIELD_OVERFLOW, "date or time field out of range").into(),
                        TemporalConversionError::InvalidFormat => Diagnostic::error(
                            SqlState::INVALID_DATETIME_FORMAT, "invalid date or time").into(),
                        TemporalConversionError::System(code) => Diagnostic::error(
                            SqlState::INTERNAL_ERROR, "date or time conversion failed")
                            .with_log_detail(format!("temporal conversion failed with code {code}")).into(),
                    }
                })?;
                let return_type = match kind {
                    TemporalKind::Date => LogicalType::DATE,
                    TemporalKind::Time => LogicalType::time(scale.into()).ok_or_else(sql_error::unsupported)?,
                    TemporalKind::DateTime => {
                        LogicalType::datetime(scale.into()).ok_or_else(sql_error::unsupported)?
                    }
                };
                Expr::TemporalLiteral(BoundTemporalLiteral {
                    kind: *kind,
                    value,
                    return_type,
                })
            }
            Self::Parameter(index) => {
                let index = *index;
                let parameter = match parameters.parameter(index) {
                    ParameterLookup::Prepare(logical_type) => BoundParameter::Prepare { index, logical_type },
                    ParameterLookup::Value(parameter_type) => BoundParameter::Value { index, parameter_type },
                    ParameterLookup::Missing if context.catalog_types && context.view_definition => {
                        return Err(sql_error::Diagnostic::error(
                            sql_error::SqlState::UNDEFINED_PARAMETER,
                            format!("there is no parameter ${}", index + 1),
                        ).into());
                    }
                    ParameterLookup::Missing => return Err(sql_error::invalid_parameters()),
                    ParameterLookup::Unsupported => return Ok(None),
                };
                Expr::Parameter(parameter)
            }
            Self::ViewVariable => return Err(sql_error::unsupported()),
            Self::JsonValueDefaultNull => return Err(sql_error::unsupported()),
            Self::NamedCast(value, schema, name, modifiers) => {
                let Some(value) = value.bind(scope, context, location, parameters)? else { return Ok(None) };
                let Some(catalog) = parameters.builtins() else { return Ok(None) };
                return crate::overload::explicit(catalog, value, *schema, name, modifiers).map(Some);
            }
            Self::Arithmetic(operator, operands) => {
                let [left, right] = &**operands;
                let Some(left) = left.bind(scope, context, location, parameters)? else {
                    return Ok(None);
                };
                let Some(right) = right.bind(scope, context, location, parameters)? else {
                    return Ok(None);
                };
                if let Some(catalog) = parameters.builtins() {
                    if let Some(symbol) = crate::overload::symbol(*operator) {
                        return crate::overload::operator(catalog, symbol, left, right).map(Some);
                    }
                }
                return Ok(Arithmetic::bind(*operator, left, right, context));
            }
            Self::Bitwise(operator, operands) => {
                let mut values = Vec::with_capacity(operands.len());
                for operand in operands {
                    let Some(value) = operand.bind(scope, context, location, parameters)? else {
                        return Ok(None);
                    };
                    values.push(value);
                }
                if values.iter().any(|value| value.value_width() != 1) {
                    return Ok(None);
                }
                let nullable = values.iter().any(Expr::nullable);
                Expr::Bitwise {
                    operator: *operator,
                    operands: values.into_boxed_slice(),
                    nullable,
                    return_type: Some(LogicalType::U64),
                }
            }
            Self::CharsetFunction {
                function,
                values,
                charset,
            } => {
                let mut operands = Vec::with_capacity(values.len() + 1);
                for value in values {
                    let Some(mut value) = value.bind(scope, context, location, parameters)? else {
                        return Ok(None);
                    };
                    if matches!(function, StringEditFunction::ConvertCharset) {
                        crate::type_rules::bind_string_parameter(
                            &mut value,
                            Some(context.connection_collation),
                        );
                    }
                    operands.push(value);
                }
                return Ok(bind_charset_function(
                    *function,
                    operands,
                    *charset,
                    parameters,
                    Some(context),
                ));
            }
            Self::WeightString(value, options) => {
                let Some(value) = value.bind(scope, context, location, parameters)? else {
                    return Ok(None);
                };
                return Ok(options.bind(value, Some(context)));
            }
            Self::QualifiedOperator(_, _, operands) | Self::Call(_, _, operands)
            | Self::Numeric(_, _, operands)
            | Self::Round(_, operands)
            | Self::Truncate(operands)
            | Self::Power(_, operands)
            | Self::Logarithm(_, operands)
            | Self::IfNull(_, operands)
            | Self::Coalesce(operands)
            | Self::NullIf(_, operands)
            | Self::Concat(_, operands)
            | Self::CaseConversion(_, _, operands)
            | Self::StringLength(_, _, operands)
            | Self::StringInteger(_, _, operands)
            | Self::Trim(_, _, operands)
            | Self::StringEdit(_, _, operands)
            | Self::JsonDocument(_, _, operands, _) => {
                let returning_collation = match self {
                    Self::JsonDocument(_, _, _, Some((target, charset))) => {
                        let Some(collation) =
                            cast_target_collation(*target, charset, context, parameters)
                        else {
                            return Ok(None);
                        };
                        collation
                    }
                    _ => None,
                };
                let mut values = Vec::with_capacity(operands.len());
                for operand in operands {
                    match operand.bind(scope, context, location, parameters) {
                        Ok(Some(value)) => values.push(value),
                        Ok(None) => return Ok(None),
                        Err(error) => return Err(error),
                    }
                }
                if let Some(catalog) = parameters.builtins() {
                    match self {
                        Self::Coalesce(_) => {
                            let ty = crate::overload::common(catalog, &mut values, "COALESCE")?;
                            return Ok(Some(Expr::Coalesce { operands: values.into(), return_type: Some(ty.logical_type), nullable: ty.nullable, display_width: catalog_types::ColumnWidth::Default }));
                        }
                        Self::NullIf(_, _) => {
                            return crate::overload::null_if(catalog, values).map(Some);
                        }
                        Self::Concat(crate::ConcatSyntax::Operator, _) => {
                            let [left, right] = <[_; 2]>::try_from(values).map_err(|_|sql_error::unsupported())?;
                            return crate::overload::operator(catalog, "||", left, right).map(Some);
                        }
                        Self::QualifiedOperator(schema, symbol, _) => {
                            if !catalog.builtin_namespace(Some(schema))? {
                                return Err(sql_error::Diagnostic::error(sql_error::SqlState::UNDEFINED_FUNCTION,
                                    format!("operator {schema}.{symbol} does not exist")).into());
                            }
                            let [left, right] = <[_; 2]>::try_from(values).map_err(|_|sql_error::unsupported())?;
                            return crate::overload::operator(catalog, symbol, left, right).map(Some);
                        }
                        Self::Call(schema, name, _) => {
                            if !catalog.builtin_namespace(*schema)? {
                                return Err(sql_error::Diagnostic::error(sql_error::SqlState::UNDEFINED_FUNCTION,
                                    format!("function {name} does not exist")).into());
                            }
                            return crate::overload::function(catalog, name, values).map(Some);
                        }
                        Self::Round(name, _)
                        | Self::Numeric(NumericFunction::Abs | NumericFunction::Sign
                            | NumericFunction::Floor | NumericFunction::Ceil | NumericFunction::Ceiling, name, _)
                        | Self::CaseConversion(_, name, _) | Self::StringLength(_, name, _) => {
                            return crate::overload::function(catalog, name, values).map(Some);
                        }
                        _ => {}
                    }
                }
                if matches!(self, Self::Call(..) | Self::QualifiedOperator(..)) { return Ok(None) }
                match self {
                    Self::Numeric(function, name, _) => {
                        let candidate_type = match function {
                            NumericFunction::Abs
                                if matches!(values.first(), Some(Expr::Null)) =>
                            {
                                Some((LogicalType::NULL, -1, true))
                            }
                            NumericFunction::Abs => {
                                crate::type_rules::bind_integer_parameter(&mut values[0]);
                                abs_type(&values[0])
                            }
                            NumericFunction::Sign => sign_type(&values[0]),
                            NumericFunction::Pi => numeric_result(LogicalType::F64, 8, 6, true),
                            NumericFunction::Ceil
                            | NumericFunction::Ceiling
                            | NumericFunction::Floor => ceil_floor_type(&values[0]),
                            NumericFunction::Sqrt
                            | NumericFunction::Exp
                            | NumericFunction::Log2
                            | NumericFunction::Log10
                            | NumericFunction::Sin
                            | NumericFunction::Cos
                            | NumericFunction::Tan
                            | NumericFunction::Cot
                            | NumericFunction::Asin
                            | NumericFunction::Acos
                            | NumericFunction::Atan
                            | NumericFunction::Atan2
                            | NumericFunction::Degrees
                            | NumericFunction::Radians => {
                                let nullable = matches!(
                                    function,
                                    NumericFunction::Exp
                                        | NumericFunction::Sin
                                        | NumericFunction::Cos
                                        | NumericFunction::Tan
                                        | NumericFunction::Cot
                                        | NumericFunction::Asin
                                        | NumericFunction::Acos
                                ) || (matches!(
                                    function,
                                    NumericFunction::Atan | NumericFunction::Atan2
                                ) && values.len() == 1)
                                    || values.iter().any(|value| {
                                        value.operand_type().is_none() || value.nullable()
                                    });
                                values
                                    .iter()
                                    .all(|value| value.value_width() == 1)
                                    .then(|| double_result_type(nullable))
                            }
                        };
                        let Some((return_type, precision, nullable)) = candidate_type else {
                            return Ok(None);
                        };
                        Expr::Numeric {
                            function: *function,
                            name: name.as_bytes().into(),
                            operands: values.into_boxed_slice(),
                            nullable,
                            precision,
                            return_type: Some(return_type),
                        }
                    }
                    Self::Round(name, _) => {
                        for value in &mut values {
                            crate::type_rules::bind_integer_parameter(value);
                        }
                        let Some((return_type, precision, nullable)) = round_type(&values) else {
                            return Ok(None);
                        };
                        Expr::Round {
                            name: name.as_bytes().into(),
                            operands: values.into_boxed_slice(),
                            nullable,
                            precision,
                            return_type: Some(return_type),
                        }
                    }
                    Self::Truncate(_) => {
                        let Some(result) = truncate_type(&values) else {
                            return Ok(None);
                        };
                        let (return_type, precision, nullable) = result
                            .map_or((None, -1, true), |(declaration, width, nullable)| {
                                (Some(declaration), width, nullable)
                            });
                        Expr::Truncate {
                            operands: values.into_boxed_slice(),
                            nullable,
                            precision,
                            return_type,
                        }
                    }
                    Self::Power(name, _) | Self::Logarithm(name, _) => {
                        if values.iter().any(|value| value.value_width() != 1) {
                            return Ok(None);
                        }
                        let nullable = values
                            .iter()
                            .any(|value| value.operand_type().is_none() || value.nullable());

                        if matches!(self, Self::Logarithm(_, _)) {
                            logarithm(name, values, Some(nullable))
                        } else {
                            let (return_type, precision, nullable) = double_result_type(nullable);
                            Expr::Power {
                                name: name.as_bytes().into(),
                                operands: values.into_boxed_slice(),
                                nullable,
                                precision,
                                return_type: Some(return_type),
                            }
                        }
                    }
                    Self::IfNull(name, _) => {
                        let Some(result) = ifnull_type(&values, context.connection_collation)
                        else {
                            return Ok(None);
                        };
                        let (return_type, display_width, nullable) = result.map_or(
                            (None, ColumnWidth::Default, true),
                            |(declaration, width, nullable)| (Some(declaration), width, nullable),
                        );
                        Expr::IfNull {
                            name: name.as_bytes().into(),
                            operands: values.into_boxed_slice(),
                            nullable,
                            display_width,
                            return_type,
                        }
                    }
                    Self::Coalesce(_) => {
                        let Some(result) = coalesce_type(&values, context.connection_collation)
                        else {
                            return Ok(None);
                        };
                        let (return_type, display_width, nullable) = result.map_or(
                            (None, ColumnWidth::Default, true),
                            |(declaration, width, nullable)| (Some(declaration), width, nullable),
                        );
                        Expr::Coalesce {
                            operands: values.into_boxed_slice(),
                            nullable,
                            display_width,
                            return_type,
                        }
                    }
                    Self::StringEdit(function, name, _) => {
                        if *function == StringEditFunction::Substring {
                            let [source, positions @ ..] = values.as_mut_slice() else { return Ok(None) };
                            crate::type_rules::bind_string_parameter(source, Some(context.connection_collation));
                            for position in positions {
                                crate::type_rules::bind_integer_parameter(position);
                            }
                        }
                        let Some(result) = string_edit_type(*function, &values, context) else {
                            return Ok(None);
                        };
                        let Some(return_type) = result.declaration() else {
                            return Ok(None);
                        };
                        Expr::StringEdit {
                            function: *function,
                            name: name.as_bytes().into(),
                            operands: values.into_boxed_slice(),
                            nullable: true,
                            length: result.length,
                            return_type: Some(return_type),
                        }
                    }
                    Self::Trim(function, name, _) => {
                        if values.iter().any(|value| value.value_width() != 1) {
                            return Ok(None);
                        }
                        let Some(result) = values.last().and_then(|input| {
                            string_result_type(input, context.connection_collation)
                        }) else {
                            return Ok(None);
                        };
                        let Some(return_type) = result.declaration() else {
                            return Ok(None);
                        };
                        Expr::Trim {
                            function: *function,
                            name: name.as_bytes().into(),
                            operands: values.into_boxed_slice(),
                            nullable: true,
                            length: result.length,
                            return_type: Some(return_type),
                        }
                    }
                    Self::StringLength(kind, name, _) => {
                        let [value] = values.as_mut_slice() else {
                            return Ok(None);
                        };
                        let Some(result) = string_length_type(*kind, value) else {
                            return Ok(None);
                        };
                        crate::type_rules::bind_string_parameter(
                            value,
                            Some(context.connection_collation),
                        );
                        let (return_type, precision, nullable) = result
                            .map_or((None, -1, true), |(declaration, width, nullable)| {
                                (Some(declaration), width, nullable)
                            });
                        Expr::StringLength {
                            kind: *kind,
                            name: name.as_bytes().into(),
                            operands: values.into_boxed_slice(),
                            nullable,
                            precision,
                            return_type,
                        }
                    }
                    Self::StringInteger(function, name, _) => {
                        let Some(result) =
                            string_integer_type(*function, &values, context.connection_collation)
                        else {
                            return Ok(None);
                        };
                        let (return_type, precision, nullable) = result;
                        Expr::StringInteger {
                            function: *function,
                            name: name.as_bytes().into(),
                            operands: values.into_boxed_slice(),
                            nullable,
                            precision,
                            return_type: Some(return_type),
                        }
                    }
                    Self::JsonDocument(function, name, _, returning) => {
                        let operands = values.into_boxed_slice();
                        let result = match returning {
                            Some((target, _)) => json_returning(
                                *function,
                                *target,
                                name,
                                operands,
                                returning_collation,
                            ),
                            _ => json_document(*function, name, operands),
                        };
                        let Some(value) = result else {
                            return Ok(None);
                        };
                        value
                    }
                    Self::CaseConversion(uppercase, name, _) => {
                        let Some(result) =
                            case_conversion_type(&values[0], context.connection_collation)
                        else {
                            return Ok(None);
                        };
                        let Some(return_type) = result.declaration() else {
                            return Ok(None);
                        };
                        Expr::CaseConversion {
                            uppercase: *uppercase,
                            name: name.as_bytes().into(),
                            operands: values.into_boxed_slice(),
                            nullable: true,
                            length: result.length,
                            return_type: Some(return_type),
                        }
                    }
                    Self::Concat(syntax, _) => {
                        let Some(result) =
                            concat_type(&values, *syntax, context.connection_collation)
                        else {
                            return Ok(None);
                        };
                        if matches!(syntax, crate::ConcatSyntax::Function(_)) {
                            for value in &mut values {
                                crate::type_rules::bind_string_parameter(value, result.collation);
                            }
                        }
                        let Some(return_type) = result.declaration() else {
                            return Ok(None);
                        };
                        Expr::Concat {
                            syntax: syntax.own_names(),
                            operands: values.into_boxed_slice(),
                            nullable: true,
                            length: result.length,
                            return_type: Some(return_type),
                        }
                    }
                    Self::NullIf(name, _) => {
                        let Some((return_type, display_width)) = nullif_type(&values) else {
                            return Ok(None);
                        };
                        Expr::NullIf {
                            name: name.as_bytes().into(),
                            operands: values.into_boxed_slice(),
                            nullable: true,
                            display_width,
                            return_type: Some(return_type),
                        }
                    }
                    _ => unreachable!(),
                }
            }
            Self::NumericSigns(value, negations) => {
                let Some(mut value) = value.bind(scope,context,location,parameters)? else {return Ok(None)};
                if let Some(catalog) = parameters.builtins() {
                    if !matches!(value, Expr::SignedInteger { .. } | Expr::Literal(_)) {
                        for _ in 0..*negations { value = crate::overload::negate(catalog,value)?; }
                        return Ok(Some(value));
                    }
                }
                return Ok(Some(value.with_numeric_signs(*negations)));
            }
            Self::Aggregate(aggregate) => return aggregate.bind(scope, context, location, parameters),
            Self::Window(window) => return window.bind(scope, context, location, parameters),
            Self::Case(case) => return case.bind(scope, context, location, parameters),
            Self::Collate { value, name } => {
                let Some(value) = value.bind(scope, context, location, parameters)? else { return Ok(None) };
                if let Some(catalog) = parameters.builtins() {
                    return crate::overload::collate(catalog, value, name).map(Some);
                }
                let Some(collation) = TextCollation::from_sql_name(name) else {
                    return Ok(None);
                };
                let length = if crate::set::is_null_output(&value) {
                    0
                } else {
                    let Some(input) = value.operand_type() else {
                        return Ok(None);
                    };
                    if input.is_integer() {
                        let Some(width) = encoding_input_width(&value, context.connection_collation)
                        else {
                            return Ok(None);
                        };
                        width
                    } else if input.text_collation().is_some_and(|r| r.charset() == collation.charset()) {
                        value.length()
                    } else {
                        return Ok(None);
                    }
                };
                let Some(return_type) =
                    types::string(StringShape::Varying, length, Some(collation))
                else {
                    return Ok(None);
                };
                Expr::Collate {
                    value: Box::new(value),
                    target: query::CollationTarget::Known(return_type),
                }
            }
            Self::Cast {
                value,
                target,
                charset,
            } => {
                let Some(value) = value.bind(scope, context, location, parameters)? else {
                    return Ok(None);
                };
                if value.value_width() != 1 {
                    return Ok(None);
                }
                let mut nullable = value.operand_type().is_none() || value.nullable();
                let Some(collation) = cast_target_collation(*target, charset, context, parameters)
                else {
                    return Ok(None);
                };
                let (return_type, width) = match *target {
                    CastSyntax::Integer(integer) => {
                        let Some((precision, may_be_null)) = integer_cast_metadata(&value) else {
                            return Ok(None);
                        };
                        nullable = may_be_null;
                        (
                            LogicalType::integer(integer),
                            ColumnWidth::declared(precision, precision.into()),
                        )
                    }
                    CastSyntax::Decimal {
                        precision, scale, ..
                    } => decimal_cast_type(precision, scale),
                    CastSyntax::Float { precision } => {
                        let logical_type = if u32::from(precision) <= f32::MANTISSA_DIGITS {
                            LogicalType::F32
                        } else {
                            LogicalType::F64
                        };
                        (logical_type, ColumnWidth::declared(precision.into(), 0))
                    }
                    CastSyntax::Double => (LogicalType::F64, ColumnWidth::Default),
                    CastSyntax::Json => {
                        let Some((length, _)) =
                            inferred_string_cast_length(&value, collation)
                        else {
                            return Ok(None);
                        };
                        (LogicalType::JSON, ColumnWidth::Length(length))
                    }
                    CastSyntax::String { length, .. } => {
                        let (id, length) = if length > 0 {
                            string_cast_type(length, collation)
                        } else {
                            let Some((length, _)) = inferred_string_cast_length(&value, collation) else {
                                return Ok(None);
                            };
                            (StringShape::Varying, length)
                        };
                        let Some(output) = types::string(id, length, collation) else {
                            return Ok(None);
                        };
                        (output, ColumnWidth::Length(length))
                    }
                    CastSyntax::Temporal { kind, scale } => {
                        let Some(output) = temporal_cast_type(kind, scale) else {
                            return Ok(None);
                        };
                        (output, ColumnWidth::Default)
                    }
                };
                Expr::Cast {
                    value: Box::new(value),
                    output: CastOutput::Known {
                        target: target.target(),
                        width,
                        nullable,
                        return_type,
                    },
                }
            }
            Self::Subquery(query) => {
                return bind_subquery(
                    query,
                    scope,
                    context,
                    location,
                    parameters,
                    crate::QueryUse::Scalar,
                    Some(1),
                );
            }
            Self::Predicate(predicate) => {
                return predicate
                    .bind(scope, context, location, parameters)
                    .map(|result| {
                        result.map(|predicate| Expr::Predicate(Box::new(predicate)))
                    });
            }
            Self::Row(items) => {
                let mut row = Vec::with_capacity(items.len());
                for item in items {
                    let Some(value) = item.bind(scope, context, location, parameters)? else {
                        return Ok(None);
                    };
                    row.push(value);
                }
                Expr::Row(row)
            }
        };
        Ok(Some(value))
    }

    pub(crate) fn bind_comparison_operand(
        &self,
        scope: &Namespace<'_, 'sql>,
        context: BindingContext<'_>,
        location: ColumnScope,
        parameters: &impl crate::BindingCatalog,
    ) -> error::Result<Option<Expr>> {
        if let Self::Subquery(query) = self {
            bind_subquery(query, scope, context, location, parameters, crate::QueryUse::Scalar, None)
        } else {
            self.bind(scope, context, location, parameters)
        }
    }
}

pub(crate) trait ExpressionScope: Sized {
    fn uses_query_scope(&self, scope: &Namespace<'_, '_>) -> bool;
    fn has_aggregate(&self, scope: &Namespace<'_, '_>) -> bool;
    fn has_window(&self, scope: &Namespace<'_, '_>) -> bool;
}

impl ExpressionScope for Expr {
    fn uses_query_scope(&self, scope: &Namespace<'_, '_>) -> bool {
        match scope.target(self) {
            Self::OuterColumn { .. } | Self::OuterOutput { .. } |
            Self::Subquery { .. } | Self::Quantified { .. } => true,
            Self::DefaultColumn(column) => column.uses_query_scope(scope),
            Self::Arithmetic(operation) => operation.left.uses_query_scope(scope) || operation.right.uses_query_scope(scope),
            Self::Case(case) => case.expressions().any(|value| value.uses_query_scope(scope)),
            Self::Bitwise { operands, .. }
            | Self::Numeric { operands, .. } | Self::Round { operands, .. }
            | Self::Truncate { operands, .. } | Self::Power { operands, .. }
            | Self::Logarithm { operands, .. } | Self::IfNull { operands, .. } | Self::Concat { operands, .. } | Self::Call { operands, .. } | Self::CaseConversion { operands, .. } | Self::StringLength { operands, .. } | Self::StringInteger { operands, .. } | Self::Trim { operands, .. } | Self::StringEdit { operands, .. }
            | Self::JsonDocument { operands, .. }
            | Self::Coalesce { operands, .. } | Self::NullIf { operands, .. } =>
                operands.iter().any(|value| value.uses_query_scope(scope)),
            Self::Negate(value) | Self::Cast { value, .. } | Self::Collate { value, .. }
            | Self::FromUnixTime { seconds: value, .. } => value.uses_query_scope(scope),
            Self::UnixTimestamp { local, .. } => local.as_deref().is_some_and(|value| value.uses_query_scope(scope)),
            Self::Window(window) => window.expressions().any(|value| value.uses_query_scope(scope)),
            Self::Predicate(test) => test.any_operand(|expr| expr.uses_query_scope(scope)),
            Self::Row(items) => items.iter().any(|expr| expr.uses_query_scope(scope)),
            _ => false,
        }
    }

    fn has_aggregate(&self, scope: &Namespace<'_, '_>) -> bool {
        match scope.target(self) {
            Self::Aggregate(_) => true,
            Self::Window(window) => window.expressions().any(|value| value.has_aggregate(scope)),
            Self::Arithmetic(expression) => {
                expression.left.has_aggregate(scope) || expression.right.has_aggregate(scope)
            }
            Self::Case(case) => case.expressions().any(|value| value.has_aggregate(scope)),
            Self::Bitwise { operands, .. }
            | Self::Numeric { operands, .. } | Self::Round { operands, .. }
            | Self::Truncate { operands, .. } | Self::Power { operands, .. }
            | Self::Logarithm { operands, .. } | Self::IfNull { operands, .. } | Self::Concat { operands, .. } | Self::Call { operands, .. } | Self::CaseConversion { operands, .. } | Self::StringLength { operands, .. } | Self::StringInteger { operands, .. } | Self::Trim { operands, .. } | Self::StringEdit { operands, .. }
            | Self::JsonDocument { operands, .. }
            | Self::Coalesce { operands, .. } | Self::NullIf { operands, .. } =>
                operands.iter().any(|value| value.has_aggregate(scope)),
            Self::Negate(value) | Self::Cast { value, .. } | Self::Collate { value, .. }
            | Self::FromUnixTime { seconds: value, .. } => value.has_aggregate(scope),
            Self::UnixTimestamp { local, .. } => local.as_deref().is_some_and(|value| value.has_aggregate(scope)),
            Self::Predicate(predicate) => predicate.any_operand(|value| value.has_aggregate(scope)),
            Self::Row(items) => items.iter().any(|value| value.has_aggregate(scope)),
            _ => false,
        }
    }

    fn has_window(&self, scope: &Namespace<'_, '_>) -> bool {
        match scope.target(self) {
            Self::Window(_) => true,
            Self::Arithmetic(value) => value.left.has_window(scope) || value.right.has_window(scope),
            Self::Case(case) => case.expressions().any(|value| value.has_window(scope)),
            Self::Bitwise { operands, .. }
            | Self::Numeric { operands, .. } | Self::Round { operands, .. }
            | Self::Truncate { operands, .. } | Self::Power { operands, .. }
            | Self::Logarithm { operands, .. } | Self::IfNull { operands, .. } | Self::Concat { operands, .. } | Self::Call { operands, .. } | Self::CaseConversion { operands, .. } | Self::StringLength { operands, .. } | Self::StringInteger { operands, .. } | Self::Trim { operands, .. } | Self::StringEdit { operands, .. }
            | Self::JsonDocument { operands, .. }
            | Self::Coalesce { operands, .. } | Self::NullIf { operands, .. } =>
                operands.iter().any(|value| value.has_window(scope)),
            Self::Negate(value) | Self::Cast { value, .. } | Self::Collate { value, .. }
            | Self::FromUnixTime { seconds: value, .. } => value.has_window(scope),
            Self::UnixTimestamp { local, .. } => local.as_deref().is_some_and(|value| value.has_window(scope)),
            Self::Predicate(predicate) => predicate.any_operand(|value| value.has_window(scope)),
            Self::Row(items) => items.iter().any(|value| value.has_window(scope)),
            _ => false,
        }
    }

}

fn bind_match_column<'sql>(
    node: &'sql Node,
    scope: &Namespace<'_, 'sql>,
    context: BindingContext<'_>,
    location: ColumnScope,
    parameters: &impl crate::BindingCatalog,
) -> error::Result<Option<crate::ColumnRef>> {
    let Some(path) = ordinary_column_path(node, false) else { return Ok(None) };
    match OperandInput::Column(path).bind(scope, context, location, parameters)? {
        Some(Expr::Column(value @ crate::ColumnRef::Column(_))) => Ok(Some(value)),
        _ => Ok(None),
    }
}

fn nullif_type(operands: &[Expr]) -> Option<(LogicalType, ColumnWidth)> {
    let [first, second] = operands else {
        return None;
    };
    if second.operand_type().is_none() && !crate::set::is_null_output(second) {
        return None;
    }
    let declaration = first.operand_type()?;
    let result = types::label_string(declaration).unwrap_or_else(|| declaration.clone());
    let width = if result.is_floating() && result.scale() >= 0 {
        let precision = if result.scale() <= 30 {
            17 + result.scale()
        } else {
            23
        };
        ColumnWidth::declared(precision, first.length())
    } else {
        first.width()
    };
    Some((result, width))
}

fn string_length_type(
    kind: StringLengthKind,
    input: &Expr,
) -> Option<Option<(LogicalType, i16, bool)>> {
    let characters = kind == StringLengthKind::Characters;
    let nullable = if crate::set::is_null_output(input) {
        if characters {
            return Some(
                input
                    .try_return_type()
                    .filter(|declaration| declaration.is_null())
                    .map(|_| (LogicalType::NULL, -1, true)),
            );
        }
        true
    } else if matches!(input, Expr::Parameter(BoundParameter::Prepare { .. })) {
        true
    } else {
        let input_type = input.operand_type().or_else(|| match input {
            Expr::Negate(value) => value.operand_type(),
            _ => None,
        })?;
        let logical_type = input_type;
        if !logical_type.is_binary_string()
            && logical_type.text_collation().is_none()
            && !input_type.is_enum_or_set()
            && !input_type.is_numeric()
        {
            return None;
        }
        characters || input.nullable()
    };
    let integer = IntegerWidth::I64;
    let precision = crate::types::integer_display_precision(integer);
    Some(Some((LogicalType::integer(integer), precision, nullable)))
}

pub(crate) fn json_query_options(node: &parser::Node) -> [u64; 10] {
    use parser::{JsonResponse, JsonScalars, JsonWrapper, NodeKind};
    if node.kind() == NodeKind::Cast {
        // CAST AS ARRAY uses JSON_QUERY with ASIS, WITHOUT ARRAY WRAPPER, and ERROR ON ERROR.
        return [0, 2, 0, 0, 1, 1, 0, 1, 1, 0];
    }
    let options = parser::expression::json_options(node);
    let scalars = match options.scalars {
        JsonScalars::Allow => 0,
        JsonScalars::Disallow => 1,
        _ => 2,
    };
    let wrapper = match options.wrapper {
        JsonWrapper::Without => 0,
        JsonWrapper::WithoutArray => 1,
        JsonWrapper::With => 2,
        JsonWrapper::WithArray => 3,
        JsonWrapper::Unconditional => 4,
        JsonWrapper::Conditional => 5,
        JsonWrapper::UnconditionalArray => 6,
        JsonWrapper::ConditionalArray => 7,
        _ => 8,
    };
    let response = |response| match response {
        JsonResponse::Error => 0,
        JsonResponse::Null => 1,
        JsonResponse::Empty => 2,
        JsonResponse::EmptyArray => 3,
        JsonResponse::EmptyObject => 4,
        _ => 5,
    };
    let mismatch = match options.on_mismatch {
        JsonResponse::Error => 0,
        JsonResponse::Null => 1,
        JsonResponse::Dot => 3,
        _ => 2,
    };
    [
        options.truncate.into(), scalars, options.pretty.into(), options.ascii.into(), wrapper,
        options.asis.into(), response(options.on_error), response(options.on_empty), mismatch,
        options.multivalue.into(),
    ]
}

pub(crate) fn json_value_options(node: &parser::Node) -> ([u64; 6], bool) {
    use parser::expression::{json_empty_default, json_error_default, json_options};
    use parser::{JsonResponse, LiteralKind};
    let options = json_options(node);
    let response = |response| match response {
        JsonResponse::Error => 0,
        JsonResponse::Null => 1,
        JsonResponse::Default => 2,
        _ => 3,
    };
    let has_null_default = |response, default: &parser::Node| {
        response == JsonResponse::Default
            && default.as_literal().is_some_and(|literal| literal.kind == LiteralKind::Null)
    };
    let default_null = has_null_default(options.on_empty, json_empty_default(node))
        || has_null_default(options.on_error, json_error_default(node));
    // The grammar has no JSON_VALUE mismatch clauses. Emit the engine's two defaults.
    ([options.truncate.into(), options.ascii.into(), response(options.on_empty),
      response(options.on_error), 3, 3], default_null)
}

fn returns_json(target: &Node) -> bool {
    if target.kind() != NodeKind::CastType {
        return false;
    }
    let syntax = parser::expression::type_syntax(target);
    syntax.name == parser::TypeName::Json && syntax.parameters.is_empty()
        && !syntax.has_charset && !syntax.has_collation
}

pub(crate) fn json_option_integer(value: u64) -> Expr {
    Expr::SignedInteger {
        value: value as i64,
        length: 1,
        precision: 1,
    }
}

pub(crate) fn json_query_input(
    node: &Node,
) -> Option<((CastSyntax, &[u8]), &Node, &Node, [u64; 10])> {
    if node.kind() != NodeKind::JsonQuery {
        return None;
    }
    let source = parser::expression::json_query_source(node);
    let (target, charset) = json_returning_target(source.target)?;
    let options = json_query_options(node);
    let [_, _, _, _, _, asis, _, _, _, multivalue] = options;
    if target != CastSyntax::Json && (asis == 0 || multivalue != 0) {
        return None;
    }
    let path = source.path?;
    let text = path.as_literal()?.text;
    if !text.is_empty() && json::Path::parse_mysql(text).is_err() {
        return None;
    }
    Some(((target, charset), source.document?, path, options))
}

pub(crate) enum JsonValueArgument<'sql> {
    Sql(&'sql Node),
    Constant(Option<u64>),
}

pub(crate) enum JsonValueInput<'sql> {
    DefaultNull,
    Call {
        target: CastSyntax,
        charset: &'sql [u8],
        arguments: [JsonValueArgument<'sql>; 10],
    },
}

pub(crate) fn scalar_cast(node: &Node) -> Option<(&Node, CastSyntax, &[u8])> {
    let (operand, declaration, charset) = node.scalar_cast_declaration()?;
    Some((operand, declaration.bind()?, charset))
}

fn json_returning_target(syntax: &Node) -> Option<(CastSyntax, &[u8])> {
    let (declaration, charset) = syntax.scalar_cast_target_declaration()?;
    let target = declaration.bind()?;
    match target {
        CastSyntax::Json if returns_json(syntax) => {}
        CastSyntax::Integer(_)
        | CastSyntax::Decimal { .. }
        | CastSyntax::Float { .. }
        | CastSyntax::Double => {}
        CastSyntax::Temporal { scale, .. } if scale <= 6 => {}
        CastSyntax::String {
            kind: StringCastKind::Char | StringCastKind::Binary,
            ..
        } => {}
        _ => return None,
    }
    Some((target, charset))
}

pub(crate) fn json_value_input(node: &Node) -> Option<JsonValueInput<'_>> {
    use parser::expression::{json_document, json_empty_default, json_error_default, json_path, json_returning};
    use JsonValueArgument::{Constant, Sql};
    if node.kind() != NodeKind::JsonValue {
        return None;
    }
    let ([truncate, ascii, on_empty, on_error, mismatch, mismatch_type], default_null) = json_value_options(node);
    if default_null {
        // This diagnostic takes precedence over errors in the target and operands.
        return Some(JsonValueInput::DefaultNull);
    }
    let (target, charset) = json_returning_target(json_returning(node))?;
    let default = |option, node| if option == 2 { Sql(node) } else { Constant(None) };
    let integer = |value| Constant(Some(value));
    let arguments = [
        Sql(json_document(node)), Sql(json_path(node)), integer(truncate), integer(ascii),
        integer(on_empty), default(on_empty, json_empty_default(node)), integer(on_error),
        default(on_error, json_error_default(node)), integer(mismatch), integer(mismatch_type),
    ];
    Some(JsonValueInput::Call { target, charset, arguments })
}

pub(crate) fn json_returning(
    function: JsonDocumentFunction,
    target: CastSyntax,
    name: &str,
    operands: Box<[Expr]>,
    returning_collation: Option<TextCollation>,
) -> Option<Expr> {
    if operands.iter().any(|operand| operand.value_width() != 1) {
        return None;
    }
    let runtime_width = matches!(
        target,
        CastSyntax::Integer(_) | CastSyntax::String { length: ..=0, .. }
    ) && matches!(
        operands.first(),
        Some(Expr::Parameter(_) | Expr::UserVariable(_))
    );
    if runtime_width {
        return Some(Expr::JsonDocument {
            function,
            name: name.as_bytes().into(),
            operands,
            output: CastOutput::Deferred {
                syntax: target,
                collation: returning_collation,
            },
        });
    }
    let (return_type, display_width) = match target {
        CastSyntax::Json => (LogicalType::JSON, ColumnWidth::Length(MAX_LONG_TEXT_LENGTH)),
        CastSyntax::Integer(integer) => {
            let document = operands.first()?;
            let precision = if crate::set::is_null_output(document) {
                20
            } else {
                let input = document.operand_type()?;
                match input {
                    _ if input.is_json() => 1,
                    _ if input.is_text() && document.length() >= 0 => {
                        document.length().min(21) as i16
                    }
                    _ => return None,
                }
            };
            (
                LogicalType::integer(integer),
                ColumnWidth::declared(precision, precision.into()),
            )
        }
        CastSyntax::Decimal {
            precision, scale, ..
        } => decimal_cast_type(precision, scale),
        CastSyntax::String { length, .. } => {
            let length = if length > 0 {
                length
            } else {
                let document = operands.first()?;
                let input = document.operand_type()?;
                match input {
                    _ if input.is_json() => 1,
                    _ if input.is_varchar() && matches!(document, Expr::Literal(_)) => {
                        inferred_string_cast_length(document, returning_collation)?.0
                    }
                    _ if input.text_collation().is_some() => document.length(),
                    _ if crate::set::is_null_output(document) => 0,
                    _ => return None,
                }
            };
            (
                types::string(StringShape::Varying, length, returning_collation)?,
                ColumnWidth::Default,
            )
        }
        CastSyntax::Float { precision } if u32::from(precision) <= f32::MANTISSA_DIGITS => {
            (LogicalType::F32, ColumnWidth::Default)
        }
        CastSyntax::Float { .. } | CastSyntax::Double => (LogicalType::F64, ColumnWidth::Default),
        CastSyntax::Temporal { kind, scale } => {
            (temporal_cast_type(kind, scale)?, ColumnWidth::Default)
        }
    };
    Some(Expr::JsonDocument {
        function,
        name: name.as_bytes().into(),
        operands,
        output: CastOutput::Known {
            target: target.target(),
            return_type,
            width: display_width,
            nullable: true,
        },
    })
}

pub(crate) fn json_document(
    function: JsonDocumentFunction, name: &str, operands: Box<[Expr]>,
) -> Option<Expr> {
    if operands.iter().any(|operand| operand.value_width() != 1) {
        return None;
    }
    let result = match function {
        JsonDocumentFunction::Extract if operands.iter().any(crate::set::is_null_output) => None,
        JsonDocumentFunction::Valid
        | JsonDocumentFunction::Length
        | JsonDocumentFunction::Depth
        | JsonDocumentFunction::StorageSize
        | JsonDocumentFunction::StorageFree => {
            let precision = crate::types::integer_display_precision(IntegerWidth::I64);
            Some((
                LogicalType::I32,
                ColumnWidth::declared(precision, precision.into()),
            ))
        }
        JsonDocumentFunction::Type => Some((
            LogicalType::varchar("UNSIGNED INTEGER".len() as u32, TextCollation::DEFAULT),
            ColumnWidth::Default,
        )),
        JsonDocumentFunction::Contains
        | JsonDocumentFunction::ContainsPath
        | JsonDocumentFunction::Overlaps
        | JsonDocumentFunction::MemberOf => Some((LogicalType::I32, ColumnWidth::declared(1, 1))),
        JsonDocumentFunction::Unquote
        | JsonDocumentFunction::Pretty
        | JsonDocumentFunction::Quote => Some((
            LogicalType::text(LobSize::Long, TextCollation::DEFAULT),
            ColumnWidth::Length(MAX_LONG_TEXT_LENGTH),
        )),
        JsonDocumentFunction::Extract
        | JsonDocumentFunction::Set
        | JsonDocumentFunction::Insert
        | JsonDocumentFunction::Replace
        | JsonDocumentFunction::Remove
        | JsonDocumentFunction::Keys
        | JsonDocumentFunction::Array
        | JsonDocumentFunction::Object
        | JsonDocumentFunction::ArrayAppend
        | JsonDocumentFunction::ArrayInsert
        | JsonDocumentFunction::Merge
        | JsonDocumentFunction::MergePatch
        | JsonDocumentFunction::MergePreserve
        | JsonDocumentFunction::Search => {
            Some((LogicalType::JSON, ColumnWidth::Length(MAX_LONG_TEXT_LENGTH)))
        }
        JsonDocumentFunction::Query | JsonDocumentFunction::Value => return None,
    };
    let (return_type, width) = result.unwrap_or((LogicalType::NULL, ColumnWidth::Default));
    Some(Expr::JsonDocument {
        function,
        name: name.as_bytes().into(),
        operands,
        output: CastOutput::Known {
            target: CastTarget::Standard,
            return_type,
            width,
            nullable: true,
        },
    })
}

fn string_integer_type(
    function: StringIntegerFunction,
    operands: &[Expr],
    connection_collation: TextCollation,
) -> Option<(LogicalType, i16, bool)> {
    if operands.iter().any(|operand| operand.value_width() != 1) {
        return None;
    }
    if function == StringIntegerFunction::Coercibility {
        known_collation_input(&operands[0])?;
        let integer = IntegerWidth::I64;
        let precision = crate::types::integer_display_precision(integer);
        return Some((LogicalType::integer(integer), precision, true));
    }
    if matches!(function, StringIntegerFunction::Ascii | StringIntegerFunction::Ord) {
        let input = &operands[0];
        let nullable = if crate::set::is_null_output(input) {
            true
        } else {
            let input_type = input.operand_type()?;
            if !input_type.is_numeric() {
                string_result_type(input, connection_collation)?;
            }
            input.nullable()
        };
        let is_ord = function == StringIntegerFunction::Ord;
        let integer = if is_ord {
            IntegerWidth::I64
        } else {
            IntegerWidth::I32
        };
        let precision = character_code_precision(is_ord);
        return Some((LogicalType::integer(integer), precision, nullable));
    }
    if function == StringIntegerFunction::Field {
        let mut collation = None;
        for operand in operands
            .iter()
            .filter(|operand| !crate::set::is_null_output(operand))
        {
            if operand.operand_type()?.is_numeric() {
                continue;
            }
            let text = string_result_type(operand, connection_collation)?;
            let current = (text.collation, string_collation_rank(operand));
            collation = Some(match collation {
                Some(previous) => merge_string_collation(previous, current)?,
                None => current,
            });
        }
        return Some((LogicalType::I64, 3, true));
    }
    let first = &operands[0];
    let second = &operands[1];
    string_pair_collation(first, &string_result_type(first, connection_collation)?, second, connection_collation)?;
    if let Some(start) = operands.get(2) {
        string_integer_input(start)?;
    }
    let nullable = [first, second]
        .iter()
        .any(|operand| operand.operand_type().is_none() || operand.nullable());
    let integer = match function {
        StringIntegerFunction::FindInSet => IntegerWidth::U64,
        _ => IntegerWidth::I64,
    };
    let precision = crate::types::integer_display_precision(integer);
    Some((LogicalType::integer(integer), precision, nullable))
}

pub(crate) fn character_code_precision(is_ord: bool) -> i16 {
    if is_ord { 21 } else { 3 }
}

pub(crate) fn character_constructor_width(value_count: usize) -> i32 {
    const BYTES_PER_CODE: i32 = 4;
    i32::try_from(value_count).unwrap_or(i32::MAX).saturating_mul(BYTES_PER_CODE)
}

pub(crate) fn bind_charset_function(
    function: StringEditFunction,
    mut operands: Vec<Expr>,
    charset: Option<&[u8]>,
    catalog: &impl crate::CatalogSnapshot,
    context: Option<BindingContext<'_>>,
) -> Option<Expr> {
    let name: &[u8] = match function {
        StringEditFunction::CharacterCodes => b"char",
        StringEditFunction::ConvertCharset => b"convert",
        _ => return None,
    };
    let collation = match charset {
        Some(name) => Some(catalog.charset_collation(name)?),
        // CHAR(n, ...) constructs raw bytes unless USING explicitly requests text.
        None if function == StringEditFunction::CharacterCodes => None,
        None => return None,
    };
    let (return_type, nullable) = if let Some(context) = context {
        let (length, nullable) = match function {
            StringEditFunction::CharacterCodes => {
                for operand in &operands {
                    string_integer_input(operand)?;
                }
                let nullable = operands
                    .iter()
                    .any(|operand| operand.operand_type().is_none() || operand.nullable());
                (character_constructor_width(operands.len()), nullable)
            }
            StringEditFunction::ConvertCharset => {
                let [value] = operands.as_slice() else { return None };
                (encoding_input_width(value, context.connection_collation)?, true)
            }
            _ => return None,
        };
        (
            types::string(StringShape::Varying, length, collation),
            nullable,
        )
    } else {
        (None, true)
    };
    if let Some(charset) = charset {
        operands.push(text_literal(
            Cow::Borrowed(charset), Some(TextCollation::DEFAULT), LiteralForm::Text,
        )?);
    }
    Some(Expr::StringEdit {
        function,
        name: name.into(),
        operands: operands.into_boxed_slice(),
        nullable,
        length: -1,
        return_type,
    })
}

/// Intermediate string bounds let nested width calculations run without
/// allocating a declaration for every input. Only a bound result owns one.
#[derive(Clone, Copy)]
struct StringBounds {
    shape: StringShape,
    length: i32,
    collation: Option<TextCollation>,
}

impl StringBounds {
    fn new(shape: StringShape, length: i32, collation: Option<TextCollation>) -> Option<Self> {
        if length < 0 && !matches!(shape, StringShape::Lob(_)) {
            return None;
        }
        Some(Self {
            shape,
            length,
            collation,
        })
    }

    fn declaration(self) -> Option<LogicalType> {
        types::string(self.shape, self.length, self.collation)
    }
}

fn string_edit_type(
    function: StringEditFunction,
    operands: &[Expr],
    context: BindingContext<'_>,
) -> Option<StringBounds> {
    if operands.iter().any(|operand| operand.value_width() != 1) {
        return None;
    }
    let source = &operands[0];
    if matches!(
        function,
        StringEditFunction::Charset | StringEditFunction::CollationName
    ) {
        known_collation_input(source)?;
        return StringBounds::new(
            StringShape::Varying,
            collation_label_width(TextCollation::DEFAULT.charset().max_bytes_per_char().into()),
            Some(TextCollation::DEFAULT),
        );
    }
    if matches!(
        function,
        StringEditFunction::Elt | StringEditFunction::MakeSet | StringEditFunction::ExportSet
    ) {
        return string_choice_type(function, operands, context.connection_collation);
    }
    if matches!(
        function,
        StringEditFunction::Hex
            | StringEditFunction::Unhex
            | StringEditFunction::ConvertBase
            | StringEditFunction::ToBase64
            | StringEditFunction::FromBase64
    ) {
        return base_conversion_type(function, operands, context);
    }
    let connection_collation = context.connection_collation;
    let output = string_result_type(source, connection_collation)?;
    match function {
        StringEditFunction::Replace => {
            let pattern = string_result_type(&operands[1], connection_collation)?;
            let replacement = string_result_type(&operands[2], connection_collation)?;
            let scalar = if output.shape == StringShape::Varying {
                StringShape::Varying
            } else {
                StringShape::Lob(LobSize::Long)
            };
            let length = if pattern.length >= replacement.length || pattern.length == 0 {
                output.length
            } else {
                let length = i64::from(output.length / pattern.length)
                    * i64::from(replacement.length)
                    + i64::from(output.length % pattern.length);
                let maximum = if scalar == StringShape::Varying {
                    MAX_VARCHAR_LENGTH
                } else {
                    MAX_LONG_TEXT_LENGTH
                };
                length.min(i64::from(maximum)) as i32
            };
            StringBounds::new(scalar, length, output.collation)
        }
        StringEditFunction::Insert => {
            let replacement = &operands[3];
            let replacement_type = string_result_type(replacement, connection_collation)?;
            let collation = if crate::set::is_null_output(source) {
                replacement_type.collation
            } else if crate::set::is_null_output(replacement) {
                output.collation
            } else {
                let left = (output.collation, string_collation_rank(source));
                let right = (
                    replacement_type.collation,
                    string_collation_rank(replacement),
                );
                merge_string_collation(left, right)?.0
            };
            StringBounds::new(
                StringShape::Varying,
                output.length.checked_add(replacement_type.length)?,
                collation,
            )
        }
        StringEditFunction::Repeat => {
            let null_source = crate::set::is_null_output(source);
            let supported_source = source.operand_type().is_some_and(|input| {
                input.is_text()
                    || input.is_varbinary()
                    || input.is_enum_or_set()
                    || ((input.is_integer() || input.is_decimal())
                        && matches!(source, Expr::Column(_) | Expr::OuterColumn { .. }))
            });
            let source_width = match source {
                Expr::SignedInteger { value, .. } if *value != 0 && *value != i64::MIN => {
                    i32::from(crate::types::integer_display_precision(IntegerWidth::I64))
                        + i32::from(*value < 0)
                }
                Expr::UnsignedInteger { .. } => {
                    i32::from(crate::types::integer_display_precision(IntegerWidth::U64))
                }
                _ if supported_source || null_source => output.length,
                _ => return None,
            };
            let width = match integer_width_input(&operands[1])? {
                WidthInput::Literal(value) => Some(i64::from(source_width).checked_mul(value)?),
                WidthInput::Null => None,
                WidthInput::Dynamic => null_source.then_some(0),
            };
            let (scalar, length) =
                StringWidthClass::classify(width.unwrap_or(i64::MAX)).result_type(output.collation);
            StringBounds::new(scalar, length, output.collation)
        }
        StringEditFunction::Space => {
            let width = match integer_width_input(source)? {
                WidthInput::Literal(value) => value,
                WidthInput::Null => 0,
                WidthInput::Dynamic => i64::MAX,
            };
            let (scalar, length) = StringWidthClass::classify(width).result_type(Some(connection_collation));
            StringBounds::new(scalar, length, Some(connection_collation))
        }
        StringEditFunction::LeftPad | StringEditFunction::RightPad => {
            let count = integer_width_input(&operands[1])?;
            let padding = &operands[2];
            let collation = string_pair_collation(source, &output, padding, connection_collation)?;
            let (scalar, length) = match count {
                WidthInput::Literal(value) if value >= 0 => {
                    let width = literal_padding_width(source, padding, value, collation, context)?;
                    let (scalar, _) = StringWidthClass::classify(width).result_type(collation);
                    (scalar, width.min(i64::from(MAX_VARCHAR_LENGTH)) as i32)
                }
                WidthInput::Literal(_) => return None,
                WidthInput::Null | WidthInput::Dynamic => {
                    (StringShape::Lob(LobSize::Long), MAX_VARCHAR_LENGTH)
                }
            };
            StringBounds::new(scalar, length, collation)
        }
        StringEditFunction::Left => {
            if matches!(context.order_parameter, crate::OrderParameter::Prepare) {
                return None;
            }
            let (scalar, length) = match integer_width_input(&operands[1])? {
                WidthInput::Literal(count) if count > 0 => {
                    (StringShape::Varying, i32::try_from(count).ok()?)
                }
                WidthInput::Literal(_) | WidthInput::Null | WidthInput::Dynamic => {
                    (StringShape::Fixed, 0)
                }
            };
            StringBounds::new(scalar, length, output.collation)
        }
        StringEditFunction::Right => {
            integer_width_input(&operands[1])?;
            StringBounds::new(StringShape::Varying, output.length, output.collation)
        }
        StringEditFunction::Reverse => {
            let (scalar, length) = match output.shape {
                StringShape::Lob(LobSize::Tiny) if output.collation.is_some() => {
                    (StringShape::Varying, 255)
                }
                StringShape::Lob(_) if output.collation.is_some() => (
                    StringShape::Lob(LobSize::Long),
                    MAX_LONG_TEXT_LENGTH / string_unit(output.collation),
                ),
                _ => (StringShape::Varying, output.length),
            };
            StringBounds::new(scalar, length, output.collation)
        }
        StringEditFunction::Substring => substring_type(operands, output),
        StringEditFunction::SubstringIndex => {
            integer_width_input(&operands[2])?;
            let collation =
                string_pair_collation(source, &output, &operands[1], connection_collation)?;
            StringBounds::new(StringShape::Varying, output.length, collation)
        }
        StringEditFunction::Elt
        | StringEditFunction::MakeSet
        | StringEditFunction::ExportSet
        | StringEditFunction::Hex
        | StringEditFunction::Unhex
        | StringEditFunction::ConvertBase
        | StringEditFunction::ToBase64
        | StringEditFunction::FromBase64
        | StringEditFunction::Charset
        | StringEditFunction::CollationName
        | StringEditFunction::CharacterCodes
        | StringEditFunction::ConvertCharset
        | StringEditFunction::WeightString => unreachable!(),
    }
}

fn known_collation_input(input: &Expr) -> Option<()> {
    (input.operand_type().is_some() || crate::set::is_null_output(input)).then_some(())
}

pub(crate) fn collation_label_width(character_width: i64) -> i32 {
    (64 * character_width) as i32
}

fn base_conversion_type(
    function: StringEditFunction,
    operands: &[Expr],
    context: BindingContext<'_>,
) -> Option<StringBounds> {
    let source = &operands[0];
    let source_scalar = source.operand_type();
    let connection_collation = context.connection_collation;
    let (scalar, length, collation) = match function {
        StringEditFunction::Hex => {
            let (scalar, length) = if crate::set::is_null_output(source) {
                (StringShape::Varying, MAX_VARCHAR_LENGTH)
            } else if source_scalar
                .is_some_and(|scalar| scalar.is_numeric() || scalar.is_temporal())
            {
                (StringShape::Varying, 300)
            } else {
                let text = string_result_type(source, connection_collation)?;
                match text.shape {
                    StringShape::Lob(LobSize::Tiny) if text.collation.is_some() => (
                        StringShape::Lob(LobSize::Normal),
                        WIDTH_FOR_TEXT_RESULT / string_unit(Some(connection_collation)),
                    ),
                    StringShape::Lob(_) if text.collation.is_some() => (
                        StringShape::Lob(LobSize::Long),
                        MAX_LONG_TEXT_LENGTH / string_unit(Some(connection_collation)),
                    ),
                    _ => (
                        StringShape::Varying,
                        text.length
                            .saturating_mul(2)
                            .saturating_add(1)
                            .min(MAX_VARCHAR_LENGTH),
                    ),
                }
            };
            (scalar, length, Some(connection_collation))
        }
        StringEditFunction::Unhex => {
            let (scalar, length) = match source_scalar {
                Some(input) if input.is_text_lob() && input.lob_size() == Some(LobSize::Tiny) => {
                    (StringShape::Varying, 383)
                }
                Some(input) if input.is_text_lob() => {
                    (StringShape::Lob(LobSize::Long), MAX_LONG_TEXT_LENGTH)
                }
                _ => {
                    let width = encoding_input_width(source, connection_collation)?;
                    (StringShape::Varying, unhex_declared_width(width))
                }
            };
            (scalar, length, None)
        }
        StringEditFunction::ConvertBase => {
            if !source_scalar.is_some_and(|scalar| scalar.is_numeric() || scalar.is_bit()) {
                string_result_type(source, connection_collation)?;
            }
            string_integer_input(&operands[1])?;
            string_integer_input(&operands[2])?;
            (StringShape::Varying, 64, Some(connection_collation))
        }
        StringEditFunction::ToBase64 | StringEditFunction::FromBase64 => {
            let width = encoding_input_width(source, connection_collation)?;
            let character_width = i64::from(encoding_unit_width(source)?);
            let encode = function == StringEditFunction::ToBase64;
            let payload_width = if encode {
                let characters = ((i64::from(width) + 2) / 3) * 4;
                characters + (characters - 1).max(0) / 76
            } else {
                i64::from(width) * 3 / 4
            };
            let (length, lob) = base64_result_layout(payload_width, character_width, encode);
            let scalar = if lob {
                StringShape::Lob(LobSize::Long)
            } else {
                StringShape::Varying
            };
            let collation = encode.then_some(connection_collation);
            (scalar, length, collation)
        }
        _ => return None,
    };
    StringBounds::new(scalar, length, collation)
}

/// Width for encoding functions after SQL display conversion. A numeric
/// display digit and an opaque byte both cost one byte, for different reasons.
pub(crate) fn encoding_unit_width(input: &Expr) -> Option<u8> {
    if crate::set::is_null_output(input) {
        return Some(1); // empty payload
    }
    let declaration = input.operand_type()?;
    if let Some(unit) = declaration.max_bytes_per_unit() {
        Some(unit)
    } else if declaration.is_numeric() || declaration.is_temporal() {
        Some(1)
    } else {
        Some(string_collation(declaration)?.charset().max_bytes_per_char())
    }
}

pub(crate) fn encoding_input_width(
    source: &Expr,
    connection_collation: TextCollation,
) -> Option<i32> {
    Some(match source {
        Expr::SignedInteger { value, .. } => {
            i32::from(crate::types::integer_display_precision(IntegerWidth::I64))
                + i32::from(*value < 0)
        }
        Expr::Column(_) | Expr::OuterColumn { .. } => match source.operand_type()? {
            input if input.is_f32() => 12,
            input if input.is_f64() => 23,
            _ => string_result_type(source, connection_collation)?.length,
        },
        _ => string_result_type(source, connection_collation)?.length,
    })
}

pub(crate) fn base64_result_layout(payload_width: i64, character_width: i64, encode: bool) -> (i32, bool) {
    const MAX_BLOB_WIDTH: i64 = 16_777_216;
    const MYSQL_VARCHAR_LIMIT: i64 = 65_535;

    let width = payload_width * character_width;
    let width = if encode { width.max(0) } else { width };
    let width = width.min(MAX_BLOB_WIDTH) / character_width * character_width;
    (width as i32, width >= MYSQL_VARCHAR_LIMIT)
}

pub(crate) fn unhex_declared_width(width: i32) -> i32 {
    width / 2 + width % 2
}

fn string_integer_input(input: &Expr) -> Option<()> {
    if crate::set::is_null_output(input)
        || matches!(input, Expr::Parameter(BoundParameter::Prepare {
            logical_type: Some(expected_type), ..
        }) if expected_type.is_integer())
    {
        return Some(());
    }
    let scalar = exact_numeric_input_type(input)?;
    (scalar.is_numeric() || scalar.is_char() || scalar.is_varchar() || scalar.is_varbinary())
        .then_some(())
}

fn string_choice_type(
    function: StringEditFunction,
    operands: &[Expr],
    connection_collation: TextCollation,
) -> Option<StringBounds> {
    use StringEditFunction::*;

    string_integer_input(&operands[0])?;
    let choices = if function == ExportSet && operands.len() == 5 {
        string_integer_input(&operands[4])?;
        &operands[1..4]
    } else {
        &operands[1..]
    };
    let mut scalar = StringShape::Varying;
    let mut collation = None;
    let mut length = 0i32;
    let mut export_lengths = [0, 0, i32::from(choices.len() == 2)];
    for (i, choice) in choices.iter().enumerate() {
        if crate::set::is_null_output(choice) {
            continue;
        }
        let result = string_result_type(choice, connection_collation)?;
        let current = (result.collation, string_collation_rank(choice));
        collation = Some(match collation {
            Some(previous) => merge_string_collation(previous, current)?,
            None => current,
        });
        let width = match choice {
            Expr::SignedInteger { value, .. } if *value != i64::MIN => {
                i32::from(crate::types::integer_display_precision(IntegerWidth::I64))
                    + i32::from(*value < 0)
            }
            _ => result.length,
        };
        match function {
            MakeSet => {
                if result.collation.is_some()
                    && matches!(
                        result.shape,
                        StringShape::Lob(LobSize::Normal | LobSize::Medium | LobSize::Long)
                    )
                {
                    scalar = StringShape::Lob(LobSize::Long);
                }
                length = length.checked_add(width)?;
            }
            ExportSet => export_lengths[i] = width,
            _ => length = length.max(width),
        }
    }
    if function == ExportSet {
        length = export_set_width(export_lengths[0], export_lengths[1], export_lengths[2]);
    }
    let collation = collation.and_then(|(rule, _)| rule);
    (length >= 0).then_some(StringBounds::new(scalar, length, collation)?)
}

pub(crate) fn export_set_width(on_width: i32, off_width: i32, separator_width: i32) -> i32 {
    // The operator stores the width in ObLength after computing all 64 bits.
    on_width.max(off_width).wrapping_mul(64).wrapping_add(separator_width.wrapping_mul(63))
}

fn literal_padding_width(
    source: &Expr, padding: &Expr, count: i64, collation: Option<TextCollation>, context: BindingContext<'_>,
) -> Option<i64> {
    let packet_limit = context.max_allowed_packet?;
    let count = count.min(packet_limit);
    if matches!(source, Expr::Column(_) | Expr::OuterColumn { .. }) {
        return Some(count);
    }
    let (Expr::Literal(source), Expr::Literal(padding)) = (source, padding) else { return None };
    if !matches!(source.form, LiteralForm::Text | LiteralForm::Hex)
        || !matches!(padding.form, LiteralForm::Text | LiteralForm::Hex)
    {
        return None;
    }
    decoded_padding_width(&source.bytes, &padding.bytes, count, packet_limit, collation)
}

pub(crate) fn decoded_padding_width(
    source: &[u8], padding: &[u8], count: i64, packet_limit: i64, collation: Option<TextCollation>,
) -> Option<i64> {
    if count < 0 || packet_limit <= 0 {
        return None;
    }
    let count = count.min(packet_limit);
    let Some(rule) = collation else { return Some(count) };
    let cs = rule.charset();
    let count = usize::try_from(count).ok()?;
    let (prefix, source_characters) = cs.prefix_by_chars(source, count).ok()?;
    let width = if count <= source_characters {
        prefix
    } else if padding.is_empty() {
        count
    } else {
        let remaining = count - source_characters;
        let padding_characters = cs.char_count(padding).ok()?;
        let repeated_bytes = (remaining / padding_characters).checked_mul(padding.len())?;
        let trailing_bytes = cs.prefix_by_chars(padding, remaining % padding_characters).ok()?.0;
        source.len().checked_add(repeated_bytes)?.checked_add(trailing_bytes)?
    };
    Some(i64::try_from(width).ok()?.min(packet_limit))
}

enum WidthInput {
    Literal(i64),
    Null,
    Dynamic,
}

fn integer_width_input(input: &Expr) -> Option<WidthInput> {
    match input {
        Expr::SignedInteger { value, .. } => Some(WidthInput::Literal(*value)),
        input if crate::set::is_null_output(input) => Some(WidthInput::Null),
        Expr::Column(_)
        | Expr::OuterColumn { .. }
        | Expr::Arithmetic(_)
        | Expr::Cast { .. }
            if input
                .operand_type()
                .is_some_and(|input_type| input_type.is_integer()) =>
        {
            Some(WidthInput::Dynamic)
        }
        _ => None,
    }
}

fn case_conversion_type(input: &Expr, connection_collation: TextCollation) -> Option<StringBounds> {
    let result = string_result_type(input, connection_collation)?;
    let id = match result.shape {
        StringShape::Lob(LobSize::Tiny) => StringShape::Varying,
        StringShape::Lob(_) => StringShape::Lob(LobSize::Long),
        _ => return Some(result),
    };
    StringBounds::new(id, result.length, result.collation)
}

fn integer_string_width(precision: i16, integer: IntegerWidth) -> i32 {
    if precision < 0 {
        i32::from(crate::types::integer_display_precision(integer))
    } else {
        i32::from(precision)
    }
}

fn string_result_type(input: &Expr, connection_collation: TextCollation) -> Option<StringBounds> {
    if let Expr::Parameter(BoundParameter::Prepare {
        logical_type: Some(expected),
        ..
    }) = input
    {
        if expected.is_varchar() || expected.is_varbinary() {
            return StringBounds::new(
                StringShape::Varying,
                i32::from(u16::MAX),
                expected.text_collation(),
            );
        }
    }
    let (scalar, length, collation) = if crate::set::is_null_output(input) {
        (StringShape::Varying, 0, None)
    } else {
        let declaration = input.operand_type()?;
        let labels = types::label_string(declaration);
        let input_type = labels.as_ref().unwrap_or(declaration);
        match input_type {
            _ if input_type.is_char()
                || input_type.is_varchar()
                || input_type.is_fixed_binary()
                || input_type.is_varbinary() =>
            {
                (
                    StringShape::Varying,
                    input.width().length(input_type),
                    string_collation(input_type),
                )
            }
            _ if let Some(size) = input_type.lob_size() => (
                StringShape::Lob(size),
                input.width().length(input_type),
                string_collation(input_type),
            ),
            id if let Some(integer) = id.integer_width() => (
                StringShape::Varying,
                integer_string_width(input.precision(), integer),
                Some(connection_collation),
            ),
            _ if input_type.is_decimal() && input.precision() >= 0 && input_type.scale() >= 0 => {
                let length = i32::from(input.precision()) + i32::from(input_type.scale() > 0) + 1;
                (StringShape::Varying, length, Some(connection_collation))
            }
            _ => return None,
        }
    };
    (length >= 0).then_some(StringBounds::new(scalar, length, collation)?)
}

// StringBounds uses None only for a resolved byte string.
fn string_unit(collation: Option<TextCollation>) -> i32 {
    match collation {
        Some(rule) => rule.charset().max_bytes_per_char().into(),
        None => 1,
    }
}

const MAX_VARCHAR_LENGTH: i32 = 1_048_576;
const WIDTH_FOR_VARCHAR_RESULT: i32 = 512;
const WIDTH_FOR_TEXT_RESULT: i32 = 65_535;
const MAX_LONG_TEXT_LENGTH: i32 = 512 * 1024 * 1024 - 1;

pub(crate) enum StringWidthClass {
    Varchar,
    Text,
    LongText,
}

impl StringWidthClass {
    pub(crate) fn classify(width: i64) -> Self {
        if width <= i64::from(WIDTH_FOR_VARCHAR_RESULT) {
            Self::Varchar
        } else if width <= i64::from(WIDTH_FOR_TEXT_RESULT) {
            Self::Text
        } else {
            Self::LongText
        }
    }

    fn result_type(self, collation: Option<TextCollation>) -> (StringShape, i32) {
        match self {
            Self::Varchar => (StringShape::Varying, WIDTH_FOR_VARCHAR_RESULT),
            Self::Text => (
                StringShape::Lob(LobSize::Normal),
                WIDTH_FOR_TEXT_RESULT / string_unit(collation),
            ),
            Self::LongText => (
                StringShape::Lob(LobSize::Long),
                MAX_LONG_TEXT_LENGTH / string_unit(collation),
            ),
        }
    }
}

fn string_collation_rank(operand: &Expr) -> Option<u8> {
    use ::types::CollationCoercibility::{Explicit, Implicit, Coercible, Numeric};
    if operand.collation_coercibility() == ::types::CollationCoercibility::Explicit {
        return Some(Explicit as u8);
    }
    if matches!(
        operand,
        Expr::Parameter(BoundParameter::Prepare { .. })
    ) {
        return Some(Coercible as u8);
    }
    if exact_numeric_input_type(operand)?.is_numeric() {
        return Some(Numeric as u8);
    }
    match operand {
        Expr::Column(_) | Expr::OuterColumn { .. } => Some(Implicit as u8),
        Expr::StringEdit {
            function: StringEditFunction::ConvertCharset,
            ..
        } => Some(Implicit as u8),
        Expr::Literal(_)
        | Expr::StringEdit {
            function: StringEditFunction::CharacterCodes,
            ..
        } => Some(Coercible as u8),
        Expr::Concat { .. } | Expr::Case(_) => {
            Some(operand.collation_coercibility() as u8)
        }
        _ => None,
    }
}

fn string_pair_collation(
    left: &Expr,
    left_type: &StringBounds,
    right: &Expr,
    connection_collation: TextCollation,
) -> Option<Option<TextCollation>> {
    let right_type = string_result_type(right, connection_collation)?;
    if crate::set::is_null_output(left) {
        Some(right_type.collation)
    } else if crate::set::is_null_output(right) {
        Some(left_type.collation)
    } else {
        merge_string_collation(
            (left_type.collation, string_collation_rank(left)),
            (right_type.collation, string_collation_rank(right)),
        )
        .map(|(collation, _)| collation)
    }
}

fn concat_type(
    operands: &[Expr],
    syntax: crate::ConcatSyntax<&str>,
    connection_collation: TextCollation,
) -> Option<StringBounds> {
    let mut length = 0i32;
    let mut byte_length = 0i32;
    let mut lob = false;
    let mut numeric = false;
    let mut text_collation = None;
    let with_separator = matches!(syntax, crate::ConcatSyntax::WithSeparator(_));
    for (index, operand) in operands.iter().enumerate() {
        if crate::set::is_null_output(operand) {
            continue;
        }
        let parameter;
        let labels;
        let operand_type = match operand {
            Expr::Parameter(BoundParameter::Prepare { .. })
                if matches!(syntax, crate::ConcatSyntax::Function(_)) =>
            {
                parameter = crate::type_rules::string_parameter_type(Some(connection_collation))?;
                &parameter
            }
            _ => {
                let input = exact_numeric_input_type(operand)?;
                labels = types::label_string(input);
                labels.as_ref().unwrap_or(input)
            }
        };
        let display = numeric_input_width(operand);
        let precision = display.precision(operand_type);
        let width = match operand_type {
            _ if operand_type.text_collation().is_some() || operand_type.is_binary_string() => {
                lob |= matches!(
                    operand_type.lob_size(),
                    Some(LobSize::Normal | LobSize::Medium | LobSize::Long)
                );
                let rank = string_collation_rank(operand);
                text_collation = Some(match text_collation {
                    Some(previous) => {
                        merge_string_collation(previous, (string_collation(operand_type), rank))?
                    }
                    None => (string_collation(operand_type), rank),
                });
                display.length(operand_type)
            }
            id if let Some(integer) = id.integer_width() => {
                numeric = true;
                integer_string_width(precision, integer)
            }
            _ if operand_type.is_decimal() && precision >= 0 && operand_type.scale() >= 0 => {
                numeric = true;
                // DECIMAL(p,p) prints a leading zero, e.g. -0.20.
                i32::from(precision)
                    + i32::from(operand_type.scale() > 0)
                    + i32::from(precision == operand_type.scale())
                    + 1
            }
            _ => return None,
        };
        if width < 0 {
            return None;
        }
        // CONCAT_WS reserves the separator width for each argument after the separator.
        let copies = if with_separator && index == 0 {
            i32::try_from(operands.len() - 1).ok()?
        } else {
            1
        };
        length = length.checked_add(width.checked_mul(copies)?)?;
        let byte_width = match operand {
            Expr::Literal(literal)
                if matches!(literal.form, LiteralForm::Text | LiteralForm::Hex) =>
            {
                i32::try_from(literal.bytes.len()).ok()?
            }
            _ if operand_type.max_chars().is_some() => width.checked_mul(i32::from(operand_type.max_bytes_per_unit()?))?,
            _ => width,
        };
        byte_length = byte_length.checked_add(byte_width.checked_mul(copies)?)?;
    }
    let collation = text_collation.map_or(
        numeric.then_some(connection_collation), |(collation, _)| collation,
    );
    let length = if collation.is_none() { byte_length } else { length };
    let (scalar, length) = if with_separator {
        (
            if lob {
                StringShape::Lob(LobSize::Long)
            } else {
                StringShape::Varying
            },
            length,
        )
    } else if lob {
        (
            StringShape::Lob(LobSize::Long),
            MAX_LONG_TEXT_LENGTH / string_unit(collation),
        )
    } else {
        (
            StringShape::Varying,
            if length == 0 {
                MAX_VARCHAR_LENGTH
            } else {
                length.min(MAX_VARCHAR_LENGTH)
            },
        )
    };
    StringBounds::new(scalar, length, collation)
}

pub(crate) fn conditional_label_type<'a>(
    values: impl Iterator<Item = &'a Expr> + Clone,
    connection_collation: TextCollation,
) -> Option<(LogicalType, bool)> {
    if !values.clone().any(|value| {
        value
            .operand_type()
            .is_some_and(|column_type| column_type.is_enum_or_set())
    }) {
        return None;
    }
    let mut nullable = false;
    let mut length = 0;
    let mut collation = None;
    for value in values {
        if crate::set::is_null_output(value) {
            nullable = true;
            continue;
        }
        let operand_type = value.operand_type()?;
        nullable |= value.nullable();
        let width = match operand_type {
            _ if operand_type.is_enum_or_set()
                || operand_type.is_varchar()
                || operand_type.is_char()
                || operand_type.is_varbinary()
                || operand_type.is_decimal() =>
            {
                value.length()
            }
            id if let Some(integer) = id.integer_width() => i32::from(
                value
                    .precision()
                    .max(crate::types::integer_display_precision(integer)),
            ),
            _ => return None,
        };
        length = length.max(width);
        let next_collation = if operand_type.is_numeric() {
            Some(connection_collation)
        } else {
            string_collation(operand_type)
        };
        let next = (next_collation, string_collation_rank(value));
        collation = Some(match collation {
            Some(previous) => merge_string_collation(previous, next)?,
            None => next,
        });
    }
    let (collation, _) = collation?;
    Some((
        types::string(StringShape::Varying, length, collation)?,
        nullable,
    ))
}

fn coalesce_type(
    operands: &[Expr],
    connection_collation: TextCollation,
) -> Option<Option<(LogicalType, ColumnWidth, bool)>> {
    use crate::set::is_null_output;
    if let [operand] = operands {
        if let Some(operand_type) = operand
            .operand_type()
            .filter(|column_type| column_type.is_enum_or_set())
        {
            // A single ENUM or SET argument uses the connection collation and an unknown width.
            let labels = types::label_string(operand_type)?;
            let length = ColumnWidth::Default.length(&labels);
            return Some(Some((
                types::string(StringShape::Varying, length, Some(connection_collation))?,
                ColumnWidth::Default,
                true,
            )));
        }
    }
    let (declaration, width, _) = if let Some(common) =
        crate::case::result_type(operands.iter(), connection_collation)
    {
        let Some(common_type) = common else {
            return Some(None);
        };
        common_type
    } else {
        let types = operands
            .iter()
            .filter(|operand| !is_null_output(operand))
            .map(Expr::operand_type);
        let mut has_real = false;
        let mut unknown_scale = operands.iter().any(is_null_output);
        for optional_type in types {
            let candidate_column_type = optional_type?;
            if !candidate_column_type.is_numeric() || candidate_column_type.is_unsigned_float() {
                return None;
            }
            has_real |= candidate_column_type.is_floating();
            unknown_scale |= candidate_column_type.scale() == -1;
        }
        if !has_real || !unknown_scale {
            return None;
        }
        (LogicalType::F64, ColumnWidth::Default, true)
    };
    let nullable = operands.iter().all(Expr::nullable);
    Some(Some((declaration, width, nullable)))
}

fn ifnull_type(
    operands: &[Expr],
    connection_collation: TextCollation,
) -> Option<Option<(LogicalType, ColumnWidth, bool)>> {
    use crate::set::is_null_output;
    let [first, second] = operands else {
        return None;
    };
    let nullable = first.nullable() && second.nullable();
    if let Some((labels, _)) = conditional_label_type(operands.iter(), connection_collation) {
        return Some(Some((labels, ColumnWidth::Default, nullable)));
    }
    let (left, right) = match (is_null_output(first), is_null_output(second)) {
        (true, true) => return Some(None),
        (true, false) | (false, true) => {
            let input = if is_null_output(first) { second } else { first };
            let declaration = input.operand_type()?;
            let result = if declaration.is_signed_integer()
                && declaration.integer_bits() != Some(64)
            {
                LogicalType::I64
            } else if declaration.is_unsigned_integer() {
                LogicalType::U64
            } else if declaration.is_unsigned_float() {
                let base = if declaration.is_f32() {
                    LogicalType::F32
                } else {
                    LogicalType::F64
                };
                types::number(base, input.precision(), declaration.scale())?
            } else if declaration.is_text_lob() && declaration.lob_size() != Some(LobSize::Long) {
                LogicalType::text(LobSize::Long, string_collation(declaration)?)
            } else if declaration.is_char() {
                types::string(
                    StringShape::Varying,
                    input.length(),
                    string_collation(declaration),
                )?
            } else if declaration.is_null() || declaration.is_enum_or_set() || declaration.is_json()
            {
                return None;
            } else {
                declaration.clone()
            };
            return Some(Some((result, input.width(), input.nullable())));
        }
        (false, false) => (first.operand_type()?, second.operand_type()?),
    };
    let length = first.length().max(second.length());
    if left.is_text_lob() && right.is_text_lob() && left.collation() == right.collation() {
        return Some(Some((
            LogicalType::text(LobSize::Long, left.collation()?),
            ColumnWidth::Length(length),
            nullable,
        )));
    }
    if (left.is_varchar() && right.is_varchar() && left.text_collation() == right.text_collation())
        || (left.is_varbinary() && right.is_varbinary())
    {
        let result = types::string(StringShape::Varying, length, string_collation(left))?;
        return Some(Some((result, ColumnWidth::Length(length), nullable)));
    }
    let (base, promoted) = if let Some(width) = left
        .integer_width()
        .filter(|&width| Some(width) == right.integer_width())
    {
        (LogicalType::integer(width), first)
    } else if (left.is_decimal() && (right.is_decimal() || right.is_integer()))
        || (right.is_decimal() && left.is_integer())
    {
        (
            LogicalType::NUMERIC,
            if left.is_decimal() { first } else { second },
        )
    } else if left.is_unsigned_float() || right.is_unsigned_float() {
        return None;
    } else if (left.is_f64() && (right.is_f64() || right.is_integer()))
        || (right.is_f64() && left.is_integer())
    {
        (LogicalType::F64, if left.is_f64() { first } else { second })
    } else if left.is_f32() && right.is_f32() {
        (LogicalType::F32, first)
    } else {
        return None;
    };
    let scale = if left.scale() < 0 || right.scale() < 0 {
        -1
    } else {
        left.scale().max(right.scale())
    };
    let precision = match &base {
        _ if base.is_decimal() && scale >= 0 => {
            let integral =
                (first.precision() - left.scale()).max(second.precision() - right.scale());
            promoted.precision().max(integral + scale).min(81)
        }
        _ if base.is_floating() && scale >= 0 => {
            if scale <= 30 {
                17 + scale
            } else {
                23
            }
        }
        _ => promoted.precision(),
    };
    let declaration = types::number(base, precision, scale)?;
    let width = ColumnWidth::declared(precision, precision.into());
    Some(Some((declaration, width, nullable)))
}

fn numeric_result(
    base: LogicalType,
    precision: i16,
    scale: i16,
    nullable: bool,
) -> Option<(LogicalType, i16, bool)> {
    Some((types::number(base, precision, scale)?, precision, nullable))
}

fn double_result_type(nullable: bool) -> (LogicalType, i16, bool) {
    (LogicalType::F64, -1, nullable)
}

pub(crate) fn logarithm(
    name: &str,
    mut operands: Vec<Expr>,
    nullable: Option<bool>,
) -> Expr {
    if operands.len() == 1 {
        operands.insert(
            0,
            Expr::Literal(Box::new(crate::Literal {
                bytes: b"2.718281828459045e0".as_slice().into(),
                form: LiteralForm::Double,
                return_type: LogicalType::F64,
            })),
        );
    }
    let name = if name.eq_ignore_ascii_case("ln") {
        "log"
    } else {
        name
    };
    Expr::Logarithm {
        name: name.as_bytes().into(),
        operands: operands.into_boxed_slice(),
        nullable: nullable.unwrap_or(true),
        precision: -1,
        return_type: nullable.map(|_| LogicalType::F64),
    }
}

fn abs_type(input: &Expr) -> Option<(LogicalType, i16, bool)> {
    if crate::set::is_null_output(input) {
        return Some(double_result_type(true));
    }
    let source = exact_numeric_input_type(input)?;
    let id = match source {
        _ if source.is_signed_integer() => LogicalType::I64,
        _ if source.is_unsigned_integer() || source.is_year() || source.is_bit() => {
            LogicalType::U64
        }
        _ if source.is_unsigned_float() || source.is_varbinary() => LogicalType::UNSIGNED_F64,
        _ if source.is_floating()
            || source.is_temporal()
            || source.is_text()
            || source.is_json() =>
        {
            LogicalType::F64
        }
        _ if source.is_decimal() => LogicalType::NUMERIC,
        _ => return None,
    };
    let precision = if id == LogicalType::F64 && source.scale() != -1 {
        if (0..=30).contains(&source.scale()) {
            17 + source.scale()
        } else {
            23
        }
    } else {
        numeric_input_width(input).precision(source)
    };
    numeric_result(id, precision, source.scale(), input.nullable())
}

fn sign_type(mut input: &Expr) -> Option<(LogicalType, i16, bool)> {
    while let Expr::Negate(inner) = input {
        input = inner;
    }
    let nullable = if crate::set::is_null_output(input) {
        true
    } else {
        let input_type = input.operand_type()?;
        if input_type.is_null() {
            return None;
        }
        input.nullable()
    };
    let integer = IntegerWidth::I64;
    let precision = crate::types::integer_display_precision(integer);
    Some((LogicalType::integer(integer), precision, nullable))
}

fn ceil_floor_type(input: &Expr) -> Option<(LogicalType, i16, bool)> {
    let (declaration, precision, nullable) = abs_type(input)?;
    let id = match &declaration {
        _ if declaration.is_unsigned_float() => LogicalType::F64,
        _ if declaration.is_decimal()
            && matches!(
                input,
                Expr::Column(ColumnRef::Column(_))
                    | Expr::OuterColumn {
                        value: ColumnRef::Column(_),
                        ..
                    }
            ) =>
        {
            if precision < 0 || declaration.scale() < 0 {
                return None;
            }
            // A fractional value can gain an integral digit when rounded away from zero.
            if (declaration.scale() > 0 && precision - declaration.scale() <= 17)
                || (declaration.scale() == 0 && precision <= 18)
            {
                LogicalType::I64
            } else {
                LogicalType::NUMERIC
            }
        }
        _ => declaration,
    };
    let precision = if id.is_f64() { 17 } else { precision };
    numeric_result(id, precision, 0, nullable)
}

fn truncate_type(operands: &[Expr]) -> Option<Option<(LogicalType, i16, bool)>> {
    let [input, places] = operands else {
        return None;
    };
    if crate::set::is_null_output(input) || crate::set::is_null_output(places) {
        return Some(None);
    }
    let source = input.operand_type()?;
    if source.is_null() {
        return None;
    }
    let places_type = places.operand_type();
    let scale = match places {
        Expr::SignedInteger { value, .. } => Some((*value).clamp(-1, 30) as i16),
        Expr::UnsignedInteger { value, .. } => Some((*value).min(30) as i16),
        Expr::Negate(value)
            if matches!(value.as_ref(), Expr::UnsignedInteger { value: 1.., .. }) =>
        {
            Some(-1)
        }
        Expr::Literal(_) | Expr::Boolean(_) | Expr::Parameter(_) => return None,
        _ if source.is_numeric()
            && places_type
                .as_ref()
                .is_some_and(|scale_type| scale_type.is_numeric()) =>
        {
            None
        }
        _ => return None,
    };
    let scalar = match source {
        _ if source.is_decimal() => LogicalType::NUMERIC,
        _ if source.is_signed_integer() && scale.is_some() => LogicalType::I64,
        _ if source.is_unsigned_integer() || source.is_bit() || source.is_year() => {
            if scale.is_some() {
                LogicalType::U64
            } else {
                LogicalType::UNSIGNED_F64
            }
        }
        _ if source.is_unsigned_float() => LogicalType::UNSIGNED_F64,
        _ => LogicalType::F64,
    };
    let (precision, scale) = match (&scalar, scale) {
        (_, Some(-1)) => (
            numeric_input_width(input).precision(source) - source.scale(),
            0,
        ),
        (id, _) if id.is_integer() => {
            (numeric_input_width(input).precision(source), source.scale())
        }
        (base, Some(_)) if base.is_f64() => (-1, -1),
        (base, Some(scale)) if base.is_decimal() => {
            let precision = numeric_input_width(input).precision(source) - source.scale() + scale;
            (if precision == 0 { 1 } else { precision }, scale)
        }
        (_, None) => (numeric_input_width(input).precision(source), source.scale()),
        (_, Some(_)) => return None,
    };
    Some(Some(numeric_result(
        scalar,
        precision,
        scale,
        input.nullable() || places_type.is_none() || places.nullable(),
    )?))
}

fn exact_numeric_input_type(input: &Expr) -> Option<&LogicalType> {
    static I64: LogicalType = LogicalType::I64;
    match input {
        Expr::Parameter(BoundParameter::Prepare { .. }) => Some(&I64),
        Expr::Negate(value) => value.operand_type(),
        _ => input.operand_type(),
    }
}

fn numeric_input_width(input: &Expr) -> ColumnWidth {
    match input {
        Expr::Negate(value) => value.width(),
        _ => input.width(),
    }
}

fn round_type(operands: &[Expr]) -> Option<(LogicalType, i16, bool)> {
    let input = operands.first()?;
    let input_type = exact_numeric_input_type(input);
    let scalar = match input_type {
        Some(id) if id.is_signed_integer() => LogicalType::I64,
        Some(id) if id.is_unsigned_integer() || id.is_bit() || id.is_year() => LogicalType::U64,
        Some(input) if input.is_decimal() => LogicalType::NUMERIC,
        Some(_) => LogicalType::F64,
        None if matches!(input, Expr::Null) => LogicalType::F64,
        None => return None,
    };
    let scale_input = operands.get(1);
    let requested_scale = match scale_input {
        None | Some(Expr::Null) => Some(0),
        Some(Expr::SignedInteger { value, .. }) => Some((*value).clamp(0, 30) as i16),
        Some(Expr::UnsignedInteger { value, .. }) => Some((*value).min(30) as i16),
        Some(Expr::Negate(value)) if matches!(value.as_ref(), Expr::SignedInteger { .. } | Expr::UnsignedInteger { .. }) => Some(0),
        Some(Expr::Literal(_)) => return None,
        Some(value)
            if matches!(value, Expr::Parameter(_))
                || value
                    .operand_type()
                    .is_some_and(|column_type| column_type.is_numeric()) =>
        {
            None
        }
        _ => return None,
    };
    let (precision, scale) = match &scalar {
        id if let Some(integer) = id.integer_width() => {
            (crate::types::integer_display_precision(integer), 0)
        }
        _ if scalar.is_decimal() => {
            let column_type = input_type?;
            let scale =
                requested_scale.map_or(column_type.scale(), |scale| scale.min(column_type.scale()));
            (
                (numeric_input_width(input).precision(column_type) - column_type.scale()
                    + scale
                    + 1)
                .clamp(-1, 65),
                scale,
            )
        }
        _ => {
            let scale = requested_scale
                .or_else(|| input_type.map(|column_type| column_type.scale()))
                .unwrap_or(-1);
            let precision = match scale {
                0..=30 => 17 + scale,
                -1 => -1,
                _ => 23,
            };
            (precision, scale)
        }
    };
    if matches!(input, Expr::Null) {
        return Some((LogicalType::NULL, -1, true));
    }
    numeric_result(
        scalar,
        precision,
        scale,
        operands
            .iter()
            .any(|operand| operand.operand_type().is_none() || operand.nullable()),
    )
}

fn substring_type(operands: &[Expr], output: StringBounds) -> Option<StringBounds> {
    fn literal_position(operand: &Expr) -> Option<Option<i64>> {
        string_integer_input(operand)?;
        Some(match operand {
            Expr::SignedInteger { value, .. } => Some(*value),
            _ => None,
        })
    }

    let start = literal_position(&operands[1])?.unwrap_or(1);
    let count = operands
        .get(2)
        .map(literal_position)
        .unwrap_or(Some(None))?;
    if !matches!(count, Some(1..=512)) {
        let lob = match output.shape {
            StringShape::Lob(LobSize::Tiny) => Some((
                StringShape::Lob(LobSize::Normal),
                WIDTH_FOR_TEXT_RESULT / string_unit(output.collation),
            )),
            StringShape::Lob(_) => Some((
                StringShape::Lob(LobSize::Long),
                MAX_LONG_TEXT_LENGTH / string_unit(output.collation),
            )),
            _ => None,
        };
        if let Some((scalar, length)) = lob {
            return StringBounds::new(scalar, length, output.collation);
        }
    }

    let width = i64::from(output.length);
    let count = count.unwrap_or(width);
    let mut length = substring_declared_width(width, start, count) as i32;
    if let Expr::Literal(literal) = &operands[0] {
        if matches!(literal.form, LiteralForm::Text | LiteralForm::Hex) && length > 0 {
            let bytes = &literal.bytes;
            use ::types::substring::Unit;
            let unit = match output.collation {
                Some(rule) => Unit::Characters(rule.charset()),
                None => Unit::Bytes,
            };
            // Literal descriptors historically report the selected byte width.
            length = unit.range(bytes, start, count).ok()?.len().try_into().ok()?;
        }
    }
    StringBounds::new(StringShape::Varying, length, output.collation)
}

pub(crate) fn substring_declared_width(width: i64, start: i64, count: i64) -> i64 {
    if width <= 0 || count <= 0 || start > width {
        0
    } else if start > 0 {
        count.min(width - start + 1)
    } else {
        width
    }
}

pub(crate) trait BindBitwise: Sized {
    fn from_binary(operator: BinaryOperator) -> Option<Self>;
}

impl BindBitwise for BitwiseOperator {
    fn from_binary(operator: BinaryOperator) -> Option<Self> {
        Some(match operator {
            BinaryOperator::BitAnd => Self::And,
            BinaryOperator::BitOr => Self::Or,
            BinaryOperator::BitXor => Self::Xor,
            BinaryOperator::ShiftLeft => Self::ShiftLeft,
            BinaryOperator::ShiftRight => Self::ShiftRight,
            _ => return None,
        })
    }
}

fn string_cast_type(length: i32, collation: Option<TextCollation>) -> (StringShape, i32) {
    if collation.is_none() {
        return (StringShape::Varying, length);
    }
    let unit = string_unit(collation);
    let text = WIDTH_FOR_TEXT_RESULT / unit;
    let medium = (16_777_216 - 1) / unit;
    match length {
        ..=WIDTH_FOR_VARCHAR_RESULT => (StringShape::Varying, length),
        n if n <= text => (StringShape::Lob(LobSize::Normal), text),
        n if n <= medium => (StringShape::Lob(LobSize::Medium), medium),
        _ => (StringShape::Lob(LobSize::Long), MAX_LONG_TEXT_LENGTH / unit),
    }
}

fn inferred_string_cast_length(
    value: &Expr,
    collation: Option<TextCollation>,
) -> Option<(i32, bool)> {
    if crate::set::is_null_output(value) {
        return Some((0, false));
    }
    let input = value.operand_type()?;
    let labels = types::label_string(input);
    let column_type = labels.as_ref().unwrap_or(input);
    let literal_length = match value {
        Expr::Literal(literal) if literal.form == LiteralForm::Hex && literal.bytes.is_empty() => {
            return Some((-1, false));
        }
        Expr::Literal(literal) if column_type.is_varchar() || column_type.is_varbinary() => {
            let bytes = &literal.bytes;
            let size = match collation {
                None => bytes.len(),
                Some(rule) => {
                    let cs = rule.charset();
                    cs.char_count(cs.trim_end_spaces(bytes)).ok()?
                }
            };
            Some(size)
        }
        Expr::Literal(_) => return None,
        Expr::TemporalLiteral(literal) => return Some((literal.string_length(), true)),
        Expr::SignedInteger { value, .. } => Some(value.to_string().len()),
        Expr::UnsignedInteger { value, .. } => Some(value.to_string().len()),
        Expr::Boolean(_) => Some(1),
        _ => None,
    };
    if let Some(length) = literal_length {
        return Some((i32::try_from(length).ok()?, true));
    }
    let length = match column_type {
        id if let Some(integer) = id.integer_width() => i32::from(
            value
                .precision()
                .max(crate::types::integer_display_precision(integer)),
        ),
        input if input.is_f32() => 12,
        input if input.is_f64() => 23,
        _ if column_type.is_decimal() && value.precision() > 0 => {
            i32::from(value.precision()) + 1 + i32::from(column_type.scale() > 0)
        }
        _ if column_type.is_decimal() => 11,
        _ if column_type.is_datetime() || column_type.is_timestamp() => {
            19 + i32::from(column_type.scale().max(0)) + i32::from(column_type.scale() > 0)
        }
        _ if column_type.is_time() => {
            10 + i32::from(column_type.scale().max(0)) + i32::from(column_type.scale() > 0)
        }
        _ if column_type.is_date() => 10,
        _ if column_type.is_year() => 4,
        _ if column_type.is_bit() => {
            (i32::from(if column_type.scale() > 0 {
                column_type.scale()
            } else {
                64
            }) + 7)
                / 8
        }
        _ if column_type.is_text() || column_type.is_binary_string() || column_type.is_json() => {
            return Some((
                value.width().length(column_type),
                column_type.max_chars().is_some(),
            ));
        }
        _ => return None,
    };
    Some((length, false))
}

fn integer_cast_metadata(value: &Expr) -> Option<(i16, bool)> {
    if crate::set::is_null_output(value) {
        return Some((0, true));
    }
    let column_type = value.operand_type()?;
    let length = match column_type {
        id if let Some(integer) = id.integer_width() => {
            let default = crate::types::integer_display_precision(integer);
            if matches!(
                value,
                Expr::SignedInteger { .. }
                    | Expr::UnsignedInteger { .. }
                    | Expr::Boolean(_)
            ) && value.precision() > 0
            {
                i32::from(value.precision())
            } else {
                i32::from(value.precision().max(default))
            }
        }
        _ if column_type.is_char()
            || column_type.is_varchar()
            || column_type.is_varbinary()
            || column_type.is_enum_or_set() =>
        {
            value.width().length(column_type)
        }
        _ if column_type.is_decimal() && value.precision() > 0 && column_type.scale() >= 0 => {
            i32::from(value.precision()) + i32::from(column_type.scale() > 0) + 1
        }
        _ => return None,
    };
    Some((i16::try_from(length.min(21)).ok()?, value.nullable()))
}

pub(crate) fn text_literal(text: Cow<'_, [u8]>, collation: Option<TextCollation>, form: LiteralForm) -> Option<Expr> {
    let length = match collation {
        Some(rule) => rule.charset().char_count(&text).ok()?,
        None => text.len(),
    };
    i32::try_from(text.len()).ok()?;
    Some(Expr::Literal(Box::new(crate::Literal {
        bytes: text.into_owned().into_boxed_slice(),
        form,
        return_type: types::string(StringShape::Varying, i32::try_from(length).ok()?, collation)?,
    })))
}

fn decimal_literal(text: &[u8]) -> Option<Expr> {
    let digits = text
        .strip_prefix(b"-")
        .or_else(|| text.strip_prefix(b"+"))
        .unwrap_or(text);
    let mut parts = digits.splitn(2, |&byte| byte == b'.');
    let whole = parts.next()?;
    let fraction = parts.next().unwrap_or_default();
    if (whole.is_empty() && fraction.is_empty())
        || !whole.iter().chain(fraction).all(u8::is_ascii_digit)
    {
        return None;
    }
    let whole_digits = whole.iter().skip_while(|&&byte| byte == b'0').count();
    let precision = whole_digits + fraction.len();
    if precision > 65 || fraction.len() > 30 {
        return None;
    }
    Some(Expr::Literal(Box::new(crate::Literal {
        bytes: text.into(),
        form: LiteralForm::Decimal,
        return_type: LogicalType::decimal(precision.max(1) as u8, fraction.len() as u8).ok()?,
    })))
}

pub(crate) fn numeric_literal(
    kind: LiteralKind,
    integer: u64,
    text: &[u8],
    context: BindingContext<'_>,
    arithmetic_precision: bool,
) -> Option<Expr> {
    if kind == LiteralKind::Decimal {
        return decimal_literal(text);
    }
    let length = i16::try_from(text.len()).ok()?;
    if kind == LiteralKind::Float {
        return Some(Expr::Literal(Box::new(crate::Literal {
            form: LiteralForm::Double,
            bytes: text.into(),
            return_type: LogicalType::F64,
        })));
    }
    let precision = integral_literal_precision(
        length,
        context.infer_decimal_integer,
        arithmetic_precision,
        context.min_integer_precision,
    );
    match kind {
        LiteralKind::Integer => Some(Expr::SignedInteger {
            value: integer as i64,
            length,
            precision,
        }),
        LiteralKind::Unsigned => Some(Expr::UnsignedInteger {
            value: integer,
            length,
            precision,
        }),
        _ => None,
    }
}
