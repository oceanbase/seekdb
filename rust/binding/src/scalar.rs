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
use crate::array::BindArray;
use crate::map::BindMap;
use crate::vector::BindVector;
use std::borrow::Cow;

use sql_types::cast::{CastTarget, StringCastKind, TemporalCastKind};
use sql_types::{DecimalType, FractionalSecondsPrecision, IntegerType::{self, Signed, Unsigned}, IntegerWidth::{Bits32, Bits64}};
use parser::expression::{
    JsonDocumentFunction, NumericFunction, ScalarFunction, StringEditFunction, StringIntegerFunction,
    StringLengthKind, TrimFunction,
};
use parser::{BinaryOperator, LiteralKind, Node, NodeKind};

use crate::aggregate::AggregateInput;
use crate::type_rules::merge_string_collation;
use crate::case::CaseInput;
use crate::grouping::bind_column_reference;
use crate::namespace::{bind_column, bind_catalog_column, bind_outer_column, bind_subquery, FulltextMatches, Namespace};
use crate::predicate::PredicateInput;
use crate::tail::{catalog_output_column, OutputReference};
use crate::types::{ColumnType, ScalarType, BINARY_COLLATION, UTF8MB4_GENERAL_CI};
use crate::window::WindowInput;
use crate::{
    integral_literal_precision, ordinary_column_path, Arithmetic, ArithmeticOperator, BitwiseOperator,
    BoundParameter, BoundTemporalLiteral, ColumnScope, Expr, LiteralForm, ParameterLookup,
    BindingContext, TemporalConversionError, TemporalKind, TemporalValue, ColumnRef,
};

const UTF8MB4_BIN_COLLATION: u16 = 46;
const UTF8MB4_UNICODE_CI: u16 = 224;
pub(crate) const MAX_EXPRESSION_DEPTH: usize = 64;

pub(crate) enum NameCaseCollation {
    Catalog,
    Unknown,
    Binary,
    General,
    Elide,
}

impl NameCaseCollation {
    pub(crate) fn catalog_name(self, spelling: &[u8]) -> Option<&[u8]> {
        match self {
            Self::Catalog => Some(spelling),
            Self::Binary => Some(b"utf8mb4_bin"),
            Self::General => Some(b"utf8mb4_general_ci"),
            Self::Unknown | Self::Elide => None,
        }
    }
}

pub(crate) fn name_case_collation(
    name: &[u8],
    case_sensitive: Option<bool>,
    system_view: bool,
) -> NameCaseCollation {
    if !name.eq_ignore_ascii_case(b"utf8mb4_name_case") {
        return NameCaseCollation::Catalog;
    }
    match case_sensitive {
        None => NameCaseCollation::Unknown,
        Some(true) => NameCaseCollation::Binary,
        Some(false) if system_view => NameCaseCollation::Elide,
        Some(false) => NameCaseCollation::General,
    }
}

pub use query::CastOutput;

pub(crate) fn cast_target_collation(
    target: CastTarget,
    charset: &[u8],
    context: BindingContext<'_>,
    catalog: &impl crate::CatalogSnapshot,
) -> Option<u16> {
    match target {
        CastTarget::Json => Some(UTF8MB4_BIN_COLLATION),
        CastTarget::String { kind: StringCastKind::Char, .. } => {
            if charset.is_empty() {
                Some(context.cast_default_collation)
            } else {
                catalog.charset_collation(charset)
            }
        }
        _ => Some(BINARY_COLLATION),
    }
}

fn decimal_cast_type(decimal: DecimalType, compact: bool, nullable: bool) -> ColumnType {
    ColumnType {
        scalar: if compact { ScalarType::CompactDecimal } else { ScalarType::Decimal },
        nullable,
        precision: i16::from(decimal.precision()),
        scale: i16::from(decimal.scale()),
        length: i32::from(decimal.precision()),
        length_in_characters: false,
        collation: BINARY_COLLATION,
    }
}

#[derive(Clone, Copy)]
pub(crate) enum DefaultColumnScope<'a> {
    Disabled,
    Statement,
    Projection(&'a dyn Fn() -> bool),
}

impl DefaultColumnScope<'_> {
    fn allows_binding(self, scalar: ScalarType) -> bool {
        match self {
            Self::Disabled => false,
            Self::Statement => true,
            // The host materializes a TIMESTAMP default as a constant before
            // another clause resolves its projection alias.
            Self::Projection(allowed) => scalar == ScalarType::Timestamp || allowed(),
        }
    }
}

pub(crate) enum OperandInput<'sql> {
    Column(&'sql [Node]),
    DefaultColumn(&'sql [Node]),
    InsertedColumn(&'sql [Node]),
    Constant(Expr),
    TemporalLiteral(TemporalKind, &'sql [u8]),
    StatementTimestamp { utc: bool, with_zone: bool, precision: FractionalSecondsPrecision },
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
    JsonDocument(JsonDocumentFunction, &'sql str, Box<[Self]>, &'sql [u8]),
    Trim(TrimFunction, &'sql str, Box<[Self]>),
    StringEdit(StringEditFunction, &'sql str, Box<[Self]>),
    CharsetFunction { function: StringEditFunction, values: Box<[Self]>, charset: &'sql [u8] },
    WeightString(Box<Self>, crate::weight_string::WeightString),
    Concat(crate::ConcatSyntax<&'sql str>, Box<[Self]>),
    IfNull(&'sql str, Box<[Self]>),
    Coalesce(Box<[Self]>),
    NullIf(&'sql str, Box<[Self]>),
    MatchAgainst(parser::FulltextMode, &'sql [Node], Box<Self>),
    ElasticMatch { columns: &'sql [Node], search: Box<Self>, options: Box<Self> },
    MatchScore,
    NumericSigns(Box<Self>, usize),
    ArrayLambda(Box<crate::lambda::LambdaInput<'sql>>),
    MapCall(crate::MapFunction, Box<[Self]>),
    ArrayCall(crate::ArrayFunction, Box<[Self]>),
    VectorCall(crate::VectorFunction, parser::VectorMetric, Box<[Self]>),
    Field(Box<Self>, &'sql str),
    Record(Box<[Self]>),
    NamedCast(Box<Self>, Option<&'sql str>, &'sql str, &'sql [Node]),
    QualifiedOperator(&'sql str, &'sql str, Box<[Self]>),
    Call(Option<&'sql str>, &'sql str, Box<[Self]>),
    Cast { value: Box<Self>, target: CastTarget, charset: &'sql [u8] },
    Collate { value: Box<Self>, name: &'sql [u8], offset: usize },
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
        if let Some((utc, precision)) = node.timestamp_with_default_precision(if context.catalog_types { 6 } else { 0 }) {
            let with_zone = context.catalog_types && !utc && !node.is_local_timestamp();
            return Some(Self::StatementTimestamp { utc, with_zone, precision: FractionalSecondsPrecision::new(precision)? });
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
            if let Some(kind) = crate::temporal::literal_kind(literal.kind, context.mysql_dates) {
                return Some(Self::TemporalLiteral(kind, literal.text));
            }
            let charset = if literal.kind == LiteralKind::NationalString && !literal.concatenated && literal.charset.is_empty() {
                "utf8mb4"
            } else {
                literal.charset
            };
            if matches!(literal.kind, LiteralKind::String | LiteralKind::NationalString)
                || (literal.kind == LiteralKind::Binary && !charset.is_empty())
            {
                let (collation, utf8) = match charset {
                    "" => (context.connection_collation, context.utf8_connection),
                    "utf8mb4" => (UTF8MB4_GENERAL_CI, true),
                    "binary" => (BINARY_COLLATION, false),
                    _ => return None,
                };
                let (bytes, form) = if literal.kind == LiteralKind::Binary {
                    (Cow::Owned(parser::decode_binary_literal(literal.text, literal.binary_notation)), LiteralForm::Hex)
                } else {
                    (Cow::Borrowed(literal.text), LiteralForm::Text)
                };
                if context.binary_client && charset.is_empty() && utf8 && !bytes.is_ascii() {
                    let mut rest = bytes.as_ref();
                    let mut length = 0usize;
                    while !rest.is_empty() {
                        let width = sql_types::collation::decode_utf8(rest).map_or(1, |(_, width)| width);
                        rest = &rest[width..];
                        length += 1;
                    }
                    return text_literal_with_length(bytes, collation, form, length).map(Self::Constant);
                }
                return text_literal(bytes, collation, utf8, form).map(Self::Constant);
            }
            if literal.kind == LiteralKind::Binary && literal.charset.is_empty() {
                let bytes = parser::decode_binary_literal(literal.text, literal.binary_notation);
                return Some(Self::Constant(Expr::Literal(Box::new(crate::Literal {
                    form: LiteralForm::Hex,
                    ty: ColumnType {
                        scalar: ScalarType::HexString,
                        nullable: false,
                        precision: -1,
                        scale: 0,
                        length: i32::try_from(bytes.len()).ok()?,
                        length_in_characters: false,
                        collation: BINARY_COLLATION,
                    },
                    bytes: bytes.into_boxed_slice(),
                }))));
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
        if context.catalog_types && node.kind() == NodeKind::CurrentUser {
            return Some(Self::Call(None, "current_user", Box::new([])));
        }
        if let Some(path) = (if context.catalog_types {
            node.column_path().filter(|path| (1..=3).contains(&path.len()))
        } else { ordinary_column_path(node, context.hidden_rowid_visible) })
            .or_else(|| context.unicode_column_names.then(|| crate::unicode_column_path(node, context.hidden_rowid_visible)).flatten())
        {
            if let [name] = path {
                if context.catalog_types && !parser::query::identifier_is_quoted(name) {
                    let function = match name.as_text() {
                        b"current_catalog" => Some("current_database"),
                        b"current_schema" => Some("current_schema"),
                        b"current_user" | b"user" | b"current_role" => Some("current_user"),
                        b"session_user" => Some("session_user"),
                        _ => None,
                    };
                    if let Some(function) = function {
                        return Some(Self::Call(None, function, Box::new([])));
                    }
                }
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
            let value = Self::read_array_operand(value, context, depth + 1)?;
            return Some(Self::WeightString(Box::new(value), options));
        }
        if let Some((function, values, charset)) = node.charset_function() {
            let charset = charset.function_charset()?;
            let values = values.iter()
                .map(|value| Self::read_array_operand(value, context, depth + 1))
                .collect::<Option<Box<[_]>>>()?;
            return Some(Self::CharsetFunction { function, values, charset });
        }
        if let Some(((target, charset), document, path, arguments)) = json_query_input(node) {
            let mut operands = vec![
                Self::read_nested(document, context, false, depth + 1)?,
                Self::read_nested(path, context, false, depth + 1)?,
            ];
            operands.extend(arguments.map(|value| Self::Constant(json_option_integer(value))));
            return Some(Self::JsonDocument(JsonDocumentFunction::Query(target), "json_query", operands.into_boxed_slice(), charset));
        }
        if let Some(input) = json_value_input(node) {
            let JsonValueInput::Call { target, charset, arguments } = input else {
                // Nested calls use the host's expression-wide diagnostic order.
                return (depth == 0).then_some(Self::JsonValueDefaultNull);
            };
            let operands = arguments.into_iter().map(|argument| match argument {
                JsonValueArgument::Sql(node) => Self::read_nested(node, context, false, depth + 1),
                JsonValueArgument::Constant(value) => Some(Self::Constant(value.map_or(Expr::Null, json_option_integer))),
            }).collect::<Option<Box<[_]>>>()?;
            return Some(Self::JsonDocument(JsonDocumentFunction::Value(target), "json_value", operands, charset));
        }
        if let Some((function, name, arguments)) = node.scalar_function() {
            let operands = arguments.iter()
                .map(|arg| match function {
                    ScalarFunction::Round => Self::read_array_operand(arg, context, depth + 1),
                    ScalarFunction::StringEdit(StringEditFunction::Repeat | StringEditFunction::Space
                        | StringEditFunction::Left | StringEditFunction::Right | StringEditFunction::Substring
                        | StringEditFunction::SubstringIndex
                        | StringEditFunction::Elt | StringEditFunction::MakeSet | StringEditFunction::ExportSet
                        | StringEditFunction::Hex | StringEditFunction::Unhex | StringEditFunction::ConvertBase
                        | StringEditFunction::ToBase64 | StringEditFunction::FromBase64)
                    | ScalarFunction::StringInteger(StringIntegerFunction::Locate
                        | StringIntegerFunction::Ascii | StringIntegerFunction::Ord)
                        if arg.as_unary().is_some_and(|unary| {
                            let operand = unary.operand();
                            operand.kind() != NodeKind::Parenthesized && operand.literal().is_some()
                        }) =>
                    {
                        Self::read_array_operand(arg, context, depth + 1)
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
                ScalarFunction::StringInteger(function) => Self::StringInteger(function, name, operands),
                ScalarFunction::JsonDocument(function) => Self::JsonDocument(function, name, operands, &[]),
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
        if let Some(lambda) = crate::lambda::LambdaInput::read(node, context, depth) {
            return Some(Self::ArrayLambda(Box::new(lambda)));
        }
        if let Some((function, arguments)) = crate::MapFunction::read(node) {
            let operands = arguments.iter()
                .map(|argument| Self::read_array_operand(argument, context, depth + 1))
                .collect::<Option<Box<[_]>>>()?;
            return Some(Self::MapCall(function, operands));
        }
        // Catalog calls need PostgreSQL overload resolution even without qualification.
        if let Some((function, arguments)) = crate::ArrayFunction::read(node)
            .filter(|(function, _)| !context.catalog_types || *function != crate::ArrayFunction::ToString)
        {
            let operands = arguments.iter()
                .map(|argument| Self::read_array_operand(argument, context, depth + 1))
                .collect::<Option<Box<[_]>>>()?;
            return Some(Self::ArrayCall(function, operands));
        }
        if let Some((function, arguments, metric)) = crate::VectorFunction::read(node) {
            let operands = arguments.iter()
                .map(|argument| Self::read_nested(argument, context, false, depth + 1))
                .collect::<Option<Box<[_]>>>()?;
            return Some(Self::VectorCall(function, metric, operands));
        }
        if let Some((value, name)) = node.explicit_collation() {
            let value = Self::read_nested(value, context, false, depth + 1)?;
            return Some(Self::Collate { value: Box::new(value), name, offset: node.collation_offset()? });
        }
        if context.catalog_types {
            if let Some((input, name)) = node.record_field() {
                return Some(Self::Field(
                    Box::new(Self::read_nested(input, context, false, depth + 1)?),
                    name,
                ));
            }
            if let Some(values) = node.record_values() {
                return Some(Self::Record(
                    values
                        .iter()
                        .map(|v| Self::read_nested(v, context, false, depth + 1))
                        .collect::<Option<_>>()?,
                ));
            }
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

    pub(crate) fn read_array_operand(node: &'sql Node, context: BindingContext<'_>, depth: usize) -> Option<Self> {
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
            | Self::NullIf(_, operands) | Self::ArrayCall(_, operands) | Self::MapCall(_, operands)
            | Self::VectorCall(_, _, operands) | Self::CharsetFunction { values: operands, .. } =>
                operands.iter().any(Self::references_column),
            Self::ArrayLambda(lambda) => lambda.references_column(),
            Self::Record(values)=>values.iter().any(Self::references_column),
            Self::Field(value,_) | Self::NamedCast(value, ..) | Self::Cast { value, .. } | Self::Collate { value, .. } | Self::FromUnixTime(value) =>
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
        if let (Self::Column([name]), Some(lambda)) = (self, scope.lambda) {
            if let Some(index) = lambda.lambda_parameter(name.as_text()) {
                return Ok(Some(Expr::LambdaParameter(index)));
            }
        }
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
                let supports_default = |column: crate::Var| {
                    !column.generated
                        && context.default_column_scope.allows_binding(column.ty.scalar)
                        && matches!(
                            column.ty.scalar,
                            ScalarType::Integer(_) | ScalarType::Character | ScalarType::Varchar
                                | ScalarType::TinyText | ScalarType::Text
                                | ScalarType::MediumText | ScalarType::LongText
                                | ScalarType::Bit | ScalarType::Enum | ScalarType::Set | ScalarType::Json
                                | ScalarType::Float32 | ScalarType::Float64
                                | ScalarType::UnsignedFloat32 | ScalarType::UnsignedFloat64
                                | ScalarType::Decimal | ScalarType::UnsignedDecimal | ScalarType::CompactDecimal
                                | ScalarType::Date | ScalarType::DateTime | ScalarType::MysqlDate
                                | ScalarType::MysqlDateTime | ScalarType::Time | ScalarType::Year | ScalarType::Timestamp
                        )
                };
                let column = if let Some(duplicate) = scope.duplicate_key {
                    let target = duplicate.bind_target_column(path, scope, context, false, parameters);
                    if matches!(target, Err(LookupError::UnknownColumn(..))) {
                        if let Ok(Some(source)) =
                            duplicate.bind_select_column(path, context, false, parameters, supports_default)
                        {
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
                            Ok(*value)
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
                                Ok(*value)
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
                let row_alias = owner.duplicate_key.is_some_and(|duplicate| duplicate.is_row_alias_column(column));
                if !supports_default(column)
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
                        if let (true, [name], Some(catalog)) = (context.catalog_types, *path, parameters.builtins()) {
                            if let Some(row) = crate::overload::whole_row(scope.tables, name.as_text(), catalog)? {
                                return Ok(Some(row));
                            }
                        }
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
                    let Some(boost) = Self::read_array_operand(boost, context, 0).filter(Self::is_constant) else {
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
            Self::StatementTimestamp { utc, precision, with_zone } => Expr::StatementTimestamp { utc: *utc, with_zone: *with_zone, precision: *precision },
            Self::FromUnixTime(seconds) => {
                let Some(seconds) = seconds.bind(scope, context, location, parameters)? else {
                    return Ok(None);
                };
                use query::ExprType::Resolved;
                use sql_types::SqlType;
                let digits = match seconds.result_type() {
                    Resolved { ty: SqlType::Integer(_) | SqlType::Null, .. } => 0,
                    Resolved { ty: SqlType::Decimal(ty), .. } => ty.scale().min(FractionalSecondsPrecision::MAX),
                    _ => return Ok(None),
                };
                let precision = FractionalSecondsPrecision::new(u64::from(digits)).unwrap();
                Expr::FromUnixTime { seconds: Box::new(seconds), precision }
            }
            Self::UnixTimestamp(None) => Expr::UnixTimestamp { local: None, decimal: None },
            Self::UnixTimestamp(Some(local)) => {
                let Some(local) = local.bind(scope, context, location, parameters)? else {
                    return Ok(None);
                };
                use query::ExprType::Resolved;
                use sql_types::{SqlType, TemporalType};
                let digits = match local.result_type() {
                    Resolved { ty: SqlType::Null, .. } => 0,
                    Resolved { ty: SqlType::Temporal(TemporalType::DateTime(precision) | TemporalType::Timestamp(precision)), .. } =>
                        precision.digits(),
                    _ => return Ok(None),
                };
                let decimal = (digits != 0).then(|| DecimalType::new(12 + digits, digits).unwrap());
                Expr::UnixTimestamp { local: Some(Box::new(local)), decimal }
            }
            Self::TemporalLiteral(kind, text) => {
                let converter = context.temporal_converter.ok_or_else(|| {
                    sql_error::Diagnostic::error(
                        sql_error::SqlState::INVALID_DATETIME_FORMAT,
                        "date or time conversion is unavailable",
                    )
                })?;
                let decoded = converter.convert(*kind, text).map_err(|error| {
                    let report = sql_error::Diagnostic::error(
                        sql_error::SqlState::INVALID_DATETIME_FORMAT, "invalid date or time",
                    );
                    match error {
                        TemporalConversionError::System(code) => report
                            .with_log_detail(format!("temporal conversion failed with code {code}")),
                        TemporalConversionError::Invalid | TemporalConversionError::Unavailable => report,
                    }
                })?;
                let (value, scale) = match decoded {
                    TemporalValue::Valid { value, scale } => (crate::TemporalLiteralValue::Encoded(value), scale),
                    TemporalValue::Invalid => (crate::TemporalLiteralValue::Invalid((*text).into()), 0),
                };
                Expr::TemporalLiteral(BoundTemporalLiteral { kind: *kind, value, scale })
            }
            Self::Parameter(index) => {
                let index = *index;
                let parameter = match parameters.parameter(index) {
                    ParameterLookup::Prepare(logical_type) => BoundParameter::Prepare { index, expected: None, logical_type },
                    ParameterLookup::Value(ty) => BoundParameter::Value { index, ty },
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
            Self::Field(value, name) => {
                let Some(value) = value.bind(scope, context, location, parameters)? else {
                    return Ok(None);
                };
                let ty = value.logical_type().ok_or_else(sql_error::unsupported)?;
                if ty.builtin().is_some() {
                    return Err(sql_error::unsupported());
                }
                let fields = parameters
                    .builtins()
                    .ok_or_else(sql_error::unsupported)?
                    .composite_fields(ty.oid)?;
                let (slot, (_, result)) = fields
                    .into_iter()
                    .enumerate()
                    .find(|(_, (n, _))| n == name)
                    .ok_or_else(|| {
                        sql_error::Diagnostic::error(
                            sql_error::SqlState::UNDEFINED_COLUMN,
                            format!("column {name} does not exist"),
                        )
                    })?;
                return crate::overload::call(query::Function::Field(slot), vec![value], result)
                    .map(Some);
            }
            Self::Record(values) => {
                let mut fields = Vec::new();
                for item in values.iter() {
                    let Some(value) = item.bind(scope, context, location, parameters)? else {
                        return Ok(None);
                    };
                    fields.push(value);
                }
                return crate::overload::call(
                    query::Function::Record,
                    fields,
                    sql_types::postgres::Builtin::Text.type_ref(),
                )
                .map(Some);
            }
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
                if scope.lambda.is_some() && left.value_width() == 1 && right.value_width() == 1 {
                    // The host assigns local variable types when it materializes the array inputs.
                    return Ok(Some(Expr::Arithmetic(Box::new(Arithmetic {
                        operator: *operator, left, right, ty: None,
                    }))));
                }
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
                let integer = Unsigned(Bits64);
                let precision = crate::types::integer_display_precision(integer);
                let nullable = values.iter().any(|value| value.scalar_type().is_none_or(|ty| ty.nullable));
                Expr::Bitwise {
                    operator: *operator,
                    operands: values.into_boxed_slice(),
                    ty: Some(ColumnType {
                        scalar: ScalarType::Integer(integer),
                        nullable,
                        precision,
                        scale: 0,
                        length: i32::from(precision),
                        length_in_characters: false,
                        collation: BINARY_COLLATION,
                    }),
                }
            }
            Self::CharsetFunction { function, values, charset } => {
                let Some(collation) = parameters.charset_collation(charset) else { return Ok(None) };
                let mut operands = Vec::with_capacity(values.len() + 1);
                for value in values {
                    let Some(mut value) = value.bind(scope, context, location, parameters)? else { return Ok(None) };
                    if matches!(function, StringEditFunction::ConvertCharset) {
                        crate::type_rules::bind_string_parameter(&mut value, context.connection_collation);
                    }
                    operands.push(value);
                }
                return Ok(bind_charset_function(*function, operands, charset, collation, Some(context)));
            }
            Self::WeightString(value, options) => {
                let Some(value) = value.bind(scope, context, location, parameters)? else { return Ok(None) };
                return Ok(options.bind(value, Some(context)));
            }
            Self::QualifiedOperator(_, _, operands) | Self::Call(_, _, operands) | Self::Numeric(_, _, operands) | Self::Round(_, operands)
            | Self::Truncate(operands) | Self::Power(_, operands) | Self::Logarithm(_, operands) | Self::IfNull(_, operands)
            | Self::Coalesce(operands) | Self::NullIf(_, operands) | Self::Concat(_, operands) | Self::CaseConversion(_, _, operands) | Self::StringLength(_, _, operands) | Self::StringInteger(_, _, operands) | Self::Trim(_, _, operands) | Self::StringEdit(_, _, operands)
            | Self::JsonDocument(_, _, operands, _) => {
                let returning_collation = match self {
                    Self::JsonDocument(JsonDocumentFunction::Query(target) | JsonDocumentFunction::Value(target), _, _, charset) => {
                        let Some(collation) = cast_target_collation(*target, charset, context, parameters) else {
                            return Ok(None);
                        };
                        collation
                    }
                    _ => 0,
                };
                let mut values = Vec::with_capacity(operands.len());
                for operand in operands {
                    match operand.bind(scope, context, location, parameters) {
                        Ok(Some(value)) => values.push(value),
                        Ok(None) => return Ok(None),
                        Err(ref error)
                            if matches!(self, Self::JsonDocument(
                                JsonDocumentFunction::Contains | JsonDocumentFunction::ContainsPath
                                | JsonDocumentFunction::Keys | JsonDocumentFunction::Overlaps
                                | JsonDocumentFunction::MemberOf | JsonDocumentFunction::Array
                                | JsonDocumentFunction::Object | JsonDocumentFunction::ArrayAppend
                                | JsonDocumentFunction::ArrayInsert | JsonDocumentFunction::Depth
                                | JsonDocumentFunction::StorageSize | JsonDocumentFunction::StorageFree
                                | JsonDocumentFunction::Pretty | JsonDocumentFunction::Quote
                                | JsonDocumentFunction::Merge | JsonDocumentFunction::MergePatch
                                | JsonDocumentFunction::MergePreserve | JsonDocumentFunction::Search
                                | JsonDocumentFunction::Query(_) | JsonDocumentFunction::Value(_), ..))
                                && LookupError::missing(error).is_some_and(|name| {
                                    parameters.has_stored_function(context.default_schema, name)
                                }) =>
                        {
                            // The compatibility resolver can bind a stored function used without parentheses.
                            return Ok(None);
                        }
                        Err(error) => return Err(error),
                    }
                }
                if let Some(catalog) = parameters.builtins() {
                    match self {
                        Self::Coalesce(_) => {
                            let ty = crate::overload::common(catalog, &mut values, "COALESCE")?;
                            return Ok(Some(Expr::Coalesce { operands: values.into(), ty: Some(ty) }));
                        }
                        Self::NullIf(_, _) => {
                            let [l, r] = values.as_mut_slice() else { return Ok(None) };
                            let op = crate::overload::comparison(catalog, crate::Comparison::Eq, l, r)?;
                            return crate::overload::null_if(op, values).map(Some);
                        }
                        Self::Concat(crate::ConcatSyntax::WithSeparator(name), _) => {
                            return crate::overload::function(catalog, name, values).map(Some);
                        }
                        Self::Concat(crate::ConcatSyntax::Operator, _) => {
                            let [left, right] = <[_; 2]>::try_from(values).map_err(|_|sql_error::unsupported())?;
                            return crate::overload::operator(catalog, "||", left, right).map(Some);
                        }
                        Self::QualifiedOperator(schema, symbol, _) => {
                            if let [left, right] = values.as_slice() {
                                if let (Some(l),Some(r)) = (left.logical_type(),right.logical_type()) {
                                    if let Some(def) = catalog.operator_function((!schema.is_empty()).then_some(*schema),symbol,l.oid,r.oid)? {
                                        let result = def.result;
                                        return Ok(Some(query::Expr::Call {
                                            function: query::Function::Sql(def.oid), result,
                                            operands: values.into_boxed_slice(),
                                            ty: crate::column_type(result, true)?, sql: Some(def),
                                        }));
                                    }
                                }
                            }
                            if !catalog.builtin_namespace((!schema.is_empty()).then_some(*schema))? {
                                return Err(sql_error::Diagnostic::error(sql_error::SqlState::UNDEFINED_FUNCTION,
                                    format!("operator {schema}.{symbol} does not exist")).into());
                            }
                            let [left, right] = <[_; 2]>::try_from(values).map_err(|_|sql_error::unsupported())?;
                            return crate::overload::operator(catalog, symbol, left, right).map(Some);
                        }
                        Self::Call(schema, name, _) => {
                            return crate::overload::bind(catalog, *schema,
                                sql_types::postgres::routines::CallName::Function(name), values).map(Some);
                        }
                        Self::Trim(TrimFunction::Trim, _, _) => {
                            // SQL TRIM stores direction first and the input last.
                            let name = if values.len() == 1 {
                                "btrim"
                            } else {
                                let direction = values.remove(0);
                                values.reverse();
                                match direction {
                                    Expr::SignedInteger { value: 0, .. } => "btrim",
                                    Expr::SignedInteger { value: 1, .. } => "ltrim",
                                    Expr::SignedInteger { value: 2, .. } => "rtrim",
                                    _ => return Err(sql_error::unsupported()),
                                }
                            };
                            return crate::overload::function(catalog, name, values).map(Some);
                        }
                        Self::Trim(_, name, _) | Self::Round(name, _)
                        | Self::Numeric(NumericFunction::Abs | NumericFunction::Sign
                            | NumericFunction::Floor | NumericFunction::Ceil | NumericFunction::Ceiling, name, _)
                        | Self::StringEdit(StringEditFunction::Substring, name, _)
                        | Self::CaseConversion(_, name, _) | Self::StringLength(_, name, _) => {
                            return crate::overload::function(catalog, name, values).map(Some);
                        }
                        _ => {}
                    }
                }
                if matches!(self, Self::Call(..) | Self::QualifiedOperator(..)) { return Ok(None) }
                match self {
                    Self::Numeric(function, name, _) => {
                        let ty = match function {
                            NumericFunction::Abs => {
                                crate::type_rules::bind_integer_parameter(&mut values[0]);
                                abs_type(&values[0])
                            }
                            NumericFunction::Sign => sign_type(&values[0]),
                            NumericFunction::Pi => Some(ColumnType {
                                precision: 8, scale: 6, length: 8, ..double_result_type(true)
                            }),
                            NumericFunction::Ceil | NumericFunction::Ceiling | NumericFunction::Floor => {
                                ceil_floor_type(&values[0])
                            }
                            NumericFunction::Sqrt | NumericFunction::Exp
                            | NumericFunction::Log2 | NumericFunction::Log10
                            | NumericFunction::Sin | NumericFunction::Cos | NumericFunction::Tan | NumericFunction::Cot
                            | NumericFunction::Asin | NumericFunction::Acos | NumericFunction::Atan | NumericFunction::Atan2
                            | NumericFunction::Degrees | NumericFunction::Radians => {
                                let nullable = matches!(function, NumericFunction::Exp | NumericFunction::Sin
                                    | NumericFunction::Cos | NumericFunction::Tan | NumericFunction::Cot
                                    | NumericFunction::Asin | NumericFunction::Acos)
                                    || (matches!(function, NumericFunction::Atan | NumericFunction::Atan2) && values.len() == 1)
                                    || values.iter().any(|value| value.scalar_type().is_none_or(|ty| ty.nullable));
                                values.iter().all(|value| value.value_width() == 1).then(|| double_result_type(nullable))
                            }
                        };
                        let Some(ty) = ty else { return Ok(None) };
                        Expr::Numeric {
                            function: *function, name: name.as_bytes().into(),
                            operands: values.into_boxed_slice(), ty: Some(ty),
                        }
                    }
                    Self::Round(name, _) => {
                        for value in &mut values {
                            crate::type_rules::bind_integer_parameter(value);
                        }
                        let Some(ty) = round_type(&values) else { return Ok(None) };
                        Expr::Round { name: name.as_bytes().into(), operands: values.into_boxed_slice(), ty: Some(ty) }
                    }
                    Self::Truncate(_) => {
                        let Some(ty) = truncate_type(&values) else { return Ok(None) };
                        Expr::Truncate { operands: values.into_boxed_slice(), ty }
                    }
                    Self::Power(name, _) | Self::Logarithm(name, _) => {
                        if values.iter().any(|value| value.value_width() != 1) {
                            return Ok(None);
                        }
                        let nullable = values.iter().any(|value| value.scalar_type().is_none_or(|ty| ty.nullable));
                        let ty = double_result_type(nullable);
                        if matches!(self, Self::Logarithm(_, _)) {
                            logarithm(name, values, Some(ty))
                        } else {
                            Expr::Power { name: name.as_bytes().into(), operands: values.into_boxed_slice(), ty: Some(ty) }
                        }
                    }
                    Self::IfNull(name, _) => {
                        let Some(ty) = ifnull_type(&values, context.connection_collation) else { return Ok(None) };
                        Expr::IfNull { name: name.as_bytes().into(), operands: values.into_boxed_slice(), ty }
                    }
                    Self::Coalesce(_) => {
                        let Some(ty) = coalesce_type(&values, context.connection_collation) else { return Ok(None) };
                        Expr::Coalesce { operands: values.into_boxed_slice(), ty }
                    }
                    Self::StringEdit(function, name, _) => {
                        if *function == StringEditFunction::Substring {
                            let [source, positions @ ..] = values.as_mut_slice() else { return Ok(None) };
                            crate::type_rules::bind_string_parameter(source, context.connection_collation);
                            for position in positions {
                                crate::type_rules::bind_integer_parameter(position);
                            }
                        }
                        let Some(ty) = string_edit_type(*function, &values, context) else {
                            return Ok(None);
                        };
                        Expr::StringEdit {
                            function: *function, name: name.as_bytes().into(), operands: values.into_boxed_slice(), ty: Some(ty),
                        }
                    }
                    Self::Trim(function, name, _) => {
                        if values.iter().any(|value| value.value_width() != 1) {
                            return Ok(None);
                        }
                        let Some(ty) = values.last().and_then(|input| string_result_type(input, context.connection_collation))
                            else { return Ok(None) };
                        Expr::Trim {
                            function: *function, name: name.as_bytes().into(), operands: values.into_boxed_slice(), ty: Some(ty),
                        }
                    }
                    Self::StringLength(kind, name, _) => {
                        let [value] = values.as_mut_slice() else { return Ok(None) };
                        let Some(ty) = string_length_type(*kind, value) else { return Ok(None) };
                        crate::type_rules::bind_string_parameter(value, context.connection_collation);
                        Expr::StringLength {
                            kind: *kind, name: name.as_bytes().into(), operands: values.into_boxed_slice(), ty,
                        }
                    }
                    Self::StringInteger(function, name, _) => {
                        let Some(ty) = string_integer_type(*function, &values, context.connection_collation) else {
                            return Ok(None);
                        };
                        Expr::StringInteger {
                            function: *function, name: name.as_bytes().into(), operands: values.into_boxed_slice(), ty: Some(ty),
                        }
                    }
                    Self::JsonDocument(function, name, ..) => {
                        let operands = values.into_boxed_slice();
                        let result = match function {
                            JsonDocumentFunction::Query(_) | JsonDocumentFunction::Value(_) =>
                                json_returning(*function, name, operands, context, returning_collation),
                            _ => json_document(*function, name, operands),
                        };
                        let Some(value) = result else {
                            return Ok(None);
                        };
                        value
                    }
                    Self::CaseConversion(uppercase, name, _) => {
                        let Some(ty) = case_conversion_type(&values[0], context.connection_collation) else {
                            return Ok(None);
                        };
                        Expr::CaseConversion {
                            uppercase: *uppercase, name: name.as_bytes().into(),
                            operands: values.into_boxed_slice(), ty: Some(ty),
                        }
                    }
                    Self::Concat(syntax, _) => {
                        crate::type_rules::explicit_collation(&values)?;
                        let Some(ty) = concat_type(&values, *syntax, context.connection_collation) else { return Ok(None) };
                        if matches!(syntax, crate::ConcatSyntax::Function(_)) {
                            for value in &mut values {
                                crate::type_rules::bind_string_parameter(value, ty.collation);
                            }
                        }
                        Expr::Concat {
                            syntax: syntax.own_names(),
                            operands: values.into_boxed_slice(), ty: Some(ty),
                        }
                    }
                    Self::NullIf(name, _) => {
                        let Some(ty) = nullif_type(&values) else { return Ok(None) };
                        Expr::NullIf { name: name.as_bytes().into(), operands: values.into_boxed_slice(), ty: Some(ty) }
                    }
                    _ => unreachable!(),
                }
            }
            Self::ArrayLambda(lambda) => return lambda.bind(scope, context, location, parameters),
            Self::ArrayCall(_, operands) | Self::MapCall(_, operands) => {
                let mut values = Vec::with_capacity(operands.len());
                for operand in operands {
                    let Some(value) = operand.bind(scope, context, location, parameters)? else {
                        return Ok(None);
                    };
                    if value.value_width() != 1 {
                        return Ok(None);
                    }
                    values.push(value);
                }
                match self {
                    Self::ArrayCall(crate::ArrayFunction::Remove, _) if context.catalog_types => {
                        let catalog = parameters.builtins().ok_or_else(sql_error::unsupported)?;
                        crate::overload::function(catalog, "array_remove", values)?
                    }
                    Self::ArrayCall(crate::ArrayFunction::Construct, _)
                        if context.catalog_types && values.len() == 1 && matches!(values[0], Expr::Subquery { .. }) =>
                    {
                        let mut expr = values.pop().unwrap();
                        let Expr::Subquery { kind, logical_type, .. } = &mut expr else { unreachable!() };
                        if !logical_type.and_then(|ty| ty.builtin()).is_some_and(|ty| ty.category() == "S") {
                            return Err(sql_error::unsupported());
                        }
                        *kind = query::SubqueryKind::Array;
                        *logical_type = Some(sql_types::postgres::Builtin::TextArray.type_ref());
                        expr
                    }
                    Self::ArrayCall(crate::ArrayFunction::ElementAt, _) if context.catalog_types => {
                        let ty = values.first().and_then(Expr::logical_type).and_then(|t| t.builtin())
                            .and_then(sql_types::postgres::Builtin::array_element).ok_or_else(sql_error::unsupported)?;
                        Expr::ArrayCall { function: crate::ArrayFunction::ElementAt,
                            ty: Some(crate::overload::column_type(ty.type_ref(), true)?), operands: values.into() }
                    }
                    Self::ArrayCall(function, _) => crate::array::bind_array_call(*function, values),
                    Self::MapCall(function, _) => {
                        if *function == crate::MapFunction::Construct && values.len() % 2 != 0 {
                            return Err(sql_error::unsupported());
                        }
                        crate::map::bind_map_call(*function, values)
                    }
                    _ => unreachable!(),
                }
            }
            Self::VectorCall(function, metric, operands) => {
                let mut values = Vec::with_capacity(operands.len());
                for operand in operands {
                    let Some(value) = operand.bind(scope, context, location, parameters)? else {
                        return Ok(None);
                    };
                    values.push(value);
                }
                return Ok(crate::vector::bind_vector_call(*function, *metric, values));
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
            Self::Collate { value, name, offset } => {
                let Some(value) = value.bind(scope, context, location, parameters)? else { return Ok(None) };
                if parameters.builtins().is_some() {
                    let name = name.strip_prefix(b"pg_catalog.").unwrap_or(name);
                    if !sql_types::postgres::COLLATIONS.iter().any(|(_, n, _)| n.as_bytes() == name) {
                        return Err(sql_error::Diagnostic::error(sql_error::SqlState::UNDEFINED_OBJECT,
                            format!("collation \"{}\" does not exist", String::from_utf8_lossy(name))).into());
                    }
                    if value.logical_type().is_some_and(|ty| !matches!(ty.builtin(), Some(
                        sql_types::postgres::Builtin::Text | sql_types::postgres::Builtin::Name |
                        sql_types::postgres::Builtin::Varchar | sql_types::postgres::Builtin::Bpchar
                    ))) {
                        let ty = value.logical_type().and_then(|t| t.builtin()).map_or("this type", |t| t.display_name());
                        return Err(sql_error::Diagnostic::error(sql_error::SqlState::DATATYPE_MISMATCH,
                            format!("collations are not supported by type {ty}")).at_offset(*offset).into());
                    }
                    // All supported PostgreSQL collations use bytewise comparison.
                    return Ok(Some(value));
                }
                let alias = name_case_collation(
                    name, Some(context.case_sensitive_table_names), context.system_view,
                );
                if matches!(alias, NameCaseCollation::Elide) {
                    return Ok(Some(value));
                }
                let Some(name) = alias.catalog_name(name) else { return Ok(None) };
                let mut ty = if crate::set::is_null_output(&value) {
                    ColumnType {
                        scalar: ScalarType::Varchar, nullable: true, precision: -1, scale: -1,
                        length: 0, length_in_characters: true, collation: 0,
                    }
                } else {
                    let Some(mut ty) = value.scalar_type() else { return Ok(None) };
                    match ty.scalar {
                        ScalarType::Character | ScalarType::Varchar
                        | ScalarType::TinyText | ScalarType::Text | ScalarType::MediumText | ScalarType::LongText => {}
                        ScalarType::Integer(_) => {
                            let Some(length) = encoding_input_width(&value, context.connection_collation) else {
                                return Ok(None);
                            };
                            ty.length = length;
                            ty.collation = 0;
                        }
                        _ => return Ok(None),
                    }
                    ty
                };
                let Some(collation) = parameters.explicit_collation(name, ty.collation) else { return Ok(None) };
                if !matches!(ty.scalar, ScalarType::Character | ScalarType::Varchar) {
                    ty.length_in_characters = collation != BINARY_COLLATION;
                }
                ty.scalar = ScalarType::Varchar;
                ty.collation = collation;
                ty.nullable = true;
                Expr::Collate { value: Box::new(value), collation, ty: Some(ty) }
            }
            Self::Cast { value, target, charset } => {
                let Some(value) = value.bind(scope, context, location, parameters)? else {
                    return Ok(None);
                };
                if value.value_width() != 1 {
                    return Ok(None);
                }
                let nullable = || value.scalar_type().is_none_or(|ty| ty.nullable);
                let Some(collation) = cast_target_collation(*target, charset, context, parameters) else {
                    return Ok(None);
                };
                let mut length_in_characters = false;
                let (scalar, precision, scale, length, nullable) = match *target {
                    CastTarget::Integer(integer) => {
                        let Some((precision, nullable)) = integer_cast_metadata(&value) else {
                            return Ok(None);
                        };
                        (ScalarType::Integer(integer), precision, 0, i32::from(precision), nullable)
                    }
                    CastTarget::Decimal { ty: decimal, .. } => return Ok(Some(Expr::Cast {
                        output: CastOutput::Known(decimal_cast_type(decimal, context.decimal_literals, nullable())),
                        value: Box::new(value),
                        target: *target,
                    })),
                    CastTarget::Float { precision } => {
                        let scalar = if u32::from(precision) <= f32::MANTISSA_DIGITS {
                            ScalarType::Float32
                        } else {
                            ScalarType::Float64
                        };
                        (scalar, i16::from(precision), -1, 0, nullable())
                    }
                    CastTarget::Double => (ScalarType::Float64, -1, -1, 0, nullable()),
                    CastTarget::Json => {
                        let Some((length, characters)) = inferred_string_cast_length(&value, collation, context) else {
                            return Ok(None);
                        };
                        length_in_characters = characters;
                        (ScalarType::Json, -1, -1, length, nullable())
                    }
                    CastTarget::String { length, .. } => {
                        let (scalar, length) = if length > 0 {
                            string_cast_type(length, collation)
                        } else {
                            let Some((length, characters)) = inferred_string_cast_length(&value, collation, context) else {
                                return Ok(None);
                            };
                            length_in_characters = characters;
                            (ScalarType::Varchar, length)
                        };
                        (scalar, -1, -1, length, nullable())
                    }
                    CastTarget::Temporal { kind, scale } => {
                        let (scalar, precision) = match kind {
                            TemporalCastKind::Date if context.mysql_dates => (ScalarType::MysqlDate, 0),
                            TemporalCastKind::Date => (ScalarType::Date, 0),
                            TemporalCastKind::DateTime if context.mysql_dates => (ScalarType::MysqlDateTime, 0),
                            TemporalCastKind::DateTime => (ScalarType::DateTime, 0),
                            TemporalCastKind::Time => (ScalarType::Time, 0),
                            TemporalCastKind::Year => (ScalarType::Year, 4),
                        };
                        (scalar, precision, scale, 0, nullable())
                    }
                };
                Expr::Cast {
                    value: Box::new(value),
                    target: *target,
                    output: CastOutput::Known(ColumnType {
                        scalar,
                        nullable,
                        precision,
                        scale,
                        length,
                        length_in_characters,
                        collation,
                    }),
                }
            }
            Self::Subquery(query) => {
                return bind_subquery(query, scope, context, location, parameters, crate::QueryUse::Scalar, Some(1));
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
            | Self::Coalesce { operands, .. } | Self::NullIf { operands, .. }
            | Self::ArrayCall { operands, .. } | Self::ArrayLambda { operands, .. }
            | Self::MapCall { operands, .. } | Self::VectorCall { operands, .. } =>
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
            | Self::Coalesce { operands, .. } | Self::NullIf { operands, .. }
            | Self::ArrayCall { operands, .. } | Self::ArrayLambda { operands, .. }
            | Self::MapCall { operands, .. } | Self::VectorCall { operands, .. } =>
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
            | Self::Coalesce { operands, .. } | Self::NullIf { operands, .. }
            | Self::ArrayCall { operands, .. } | Self::ArrayLambda { operands, .. }
            | Self::MapCall { operands, .. } | Self::VectorCall { operands, .. } =>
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

fn nullif_type(operands: &[Expr]) -> Option<ColumnType> {
    let [first, second] = operands else { return None };
    let mut ty = first.scalar_type()?.enum_set_labels();
    if ty.scalar == ScalarType::Untyped
        || (second.scalar_type().is_none() && !crate::set::is_null_output(second))
    {
        return None;
    }
    if matches!(ty.scalar, ScalarType::Float32 | ScalarType::Float64
        | ScalarType::UnsignedFloat32 | ScalarType::UnsignedFloat64) && ty.scale >= 0
    {
        ty.precision = if ty.scale <= 30 { 17 + ty.scale } else { 23 };
    }
    ty.nullable = true;
    Some(ty)
}

fn string_length_type(kind: StringLengthKind, input: &Expr) -> Option<Option<ColumnType>> {
    use ScalarType::*;

    let characters = kind == StringLengthKind::Characters;
    let nullable = if crate::set::is_null_output(input) {
        if characters {
            return Some(None);
        }
        true
    } else if matches!(input, Expr::Parameter(BoundParameter::Prepare { .. })) {
        true
    } else {
        let ty = input.scalar_type().or_else(|| match input {
            Expr::Negate(value) => value.scalar_type(),
            _ => None,
        })?;
        match ty.scalar {
            Varchar | Character | HexString | TinyText | Text | MediumText | LongText | Enum | Set
            | Integer(_) | Decimal | CompactDecimal | UnsignedDecimal
            | Float32 | Float64 | UnsignedFloat32 | UnsignedFloat64 => characters || ty.nullable,
            _ => return None,
        }
    };
    let integer = Signed(Bits64);
    let precision = crate::types::integer_display_precision(integer);
    Some(Some(ColumnType {
        scalar: Integer(integer), nullable, precision, scale: 0, length: i32::from(precision),
        length_in_characters: false, collation: BINARY_COLLATION,
    }))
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
    Expr::SignedInteger { value: value as i64, length: 1, precision: 1 }
}

pub(crate) fn json_query_input(node: &Node) -> Option<((CastTarget, &[u8]), &Node, &Node, [u64; 10])> {
    if node.kind() != NodeKind::JsonQuery {
        return None;
    }
    let source = parser::expression::json_query_source(node);
    let (target, charset) = json_returning_target(source.target)?;
    let options = json_query_options(node);
    let [_, _, _, _, _, asis, _, _, _, multivalue] = options;
    if target != CastTarget::Json && (asis == 0 || multivalue != 0) {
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
    Call { target: CastTarget, charset: &'sql [u8], arguments: [JsonValueArgument<'sql>; 10] },
}

pub(crate) fn scalar_cast(node: &Node) -> Option<(&Node, CastTarget, &[u8])> {
    let (operand, declaration, charset) = node.scalar_cast_declaration()?;
    Some((operand, declaration.bind()?, charset))
}

fn json_returning_target(syntax: &Node) -> Option<(CastTarget, &[u8])> {
    let (declaration, charset) = syntax.scalar_cast_target_declaration()?;
    let target = declaration.bind()?;
    match target {
        CastTarget::Json if returns_json(syntax) => {},
        CastTarget::Integer(_) | CastTarget::Decimal { .. }
        | CastTarget::Float { .. } | CastTarget::Double => {},
        CastTarget::Temporal { scale, .. } if scale <= 6 => {},
        CastTarget::String { kind: StringCastKind::Char | StringCastKind::Binary, .. } => {},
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
    function: JsonDocumentFunction, name: &str, operands: Box<[Expr]>, context: BindingContext<'_>,
    returning_collation: u16,
) -> Option<Expr> {
    if operands.iter().any(|operand| operand.value_width() != 1) {
        return None;
    }
    let mut ty = ColumnType {
        scalar: ScalarType::Json, nullable: true, precision: -1, scale: -1, length: MAX_LONG_TEXT_LENGTH,
        length_in_characters: false, collation: UTF8MB4_BIN_COLLATION,
    };
    let target = match function {
        JsonDocumentFunction::Query(target) | JsonDocumentFunction::Value(target) => target,
        _ => return None,
    };
    let runtime_width = matches!(target, CastTarget::Integer(_) | CastTarget::String { length: ..=0, .. })
        && matches!(operands.first(), Some(Expr::Parameter(_) | Expr::UserVariable(_)));
    // JSON decimal-int materialization diagnoses the explicit zero descriptor.
    let zero_decimal_int = context.decimal_literals
        && matches!(target, CastTarget::Decimal { zero_precision: true, .. });
    if runtime_width || zero_decimal_int {
        return Some(Expr::JsonDocument {
            function, name: name.as_bytes().into(), operands, ty: None, returning_collation,
        });
    }
    match target {
        CastTarget::Json => {},
        CastTarget::Integer(integer) => {
            let document = operands.first()?;
            let precision = if crate::set::is_null_output(document) {
                20
            } else {
                let input = document.scalar_type()?;
                match input.scalar {
                    ScalarType::Json => 1,
                    ScalarType::Character | ScalarType::Varchar | ScalarType::TinyText | ScalarType::Text
                    | ScalarType::MediumText | ScalarType::LongText if input.length >= 0 =>
                        input.length.min(21) as i16,
                    _ => return None,
                }
            };
            ty.scalar = ScalarType::Integer(integer);
            ty.precision = precision;
            ty.scale = 0;
            ty.length = i32::from(precision);
            ty.collation = BINARY_COLLATION;
        }
        CastTarget::Decimal { ty: decimal, .. } => {
            ty = decimal_cast_type(decimal, context.decimal_literals, true);
        }
        CastTarget::String { length, .. } => {
            ty.scalar = ScalarType::Varchar;
            ty.collation = returning_collation;
            ty.length_in_characters = ty.collation != BINARY_COLLATION;
            if length > 0 {
                ty.length = length;
            } else {
                let document = operands.first()?;
                let input = document.scalar_type()?;
                match input.scalar {
                    ScalarType::Json => ty.length = 1,
                    ScalarType::Varchar if matches!(document, Expr::Literal(_)) => {
                        (ty.length, ty.length_in_characters) = inferred_string_cast_length(document, ty.collation, context)?;
                    }
                    ScalarType::Character | ScalarType::Varchar | ScalarType::TinyText | ScalarType::Text
                    | ScalarType::MediumText | ScalarType::LongText => {
                        ty.length = input.length;
                        ty.length_in_characters = input.length_in_characters;
                    }
                    _ if crate::set::is_null_output(document) => ty.length = 0,
                    _ => return None,
                }
            }
        }
        CastTarget::Float { .. } | CastTarget::Double => {
            ty.scalar = if matches!(target, CastTarget::Float { precision } if u32::from(precision) <= f32::MANTISSA_DIGITS) {
                ScalarType::Float32
            } else {
                ScalarType::Float64
            };
            ty.length = 0;
            ty.collation = BINARY_COLLATION;
        }
        CastTarget::Temporal { kind, scale } => {
            ty.scalar = match kind {
                TemporalCastKind::Date if context.mysql_dates => ScalarType::MysqlDate,
                TemporalCastKind::Date => ScalarType::Date,
                TemporalCastKind::DateTime if context.mysql_dates => ScalarType::MysqlDateTime,
                TemporalCastKind::DateTime => ScalarType::DateTime,
                TemporalCastKind::Time => ScalarType::Time,
                TemporalCastKind::Year => ScalarType::Year,
            };
            ty.precision = if kind == TemporalCastKind::Year { 4 } else { 0 };
            ty.scale = scale;
            ty.length = 0;
            ty.collation = BINARY_COLLATION;
        }
    }
    Some(Expr::JsonDocument {
        function, name: name.as_bytes().into(), operands, ty: Some(ty), returning_collation,
    })
}

pub(crate) fn json_document(
    function: JsonDocumentFunction, name: &str, operands: Box<[Expr]>,
) -> Option<Expr> {
    if operands.iter().any(|operand| operand.value_width() != 1) {
        return None;
    }
    let ty = match function {
        JsonDocumentFunction::Extract if operands.iter().any(crate::set::is_null_output) => None,
        JsonDocumentFunction::Valid | JsonDocumentFunction::Length | JsonDocumentFunction::Depth
        | JsonDocumentFunction::StorageSize | JsonDocumentFunction::StorageFree => {
            let precision = crate::types::integer_display_precision(Signed(Bits64));
            Some(ColumnType {
                scalar: ScalarType::Integer(Signed(Bits32)), nullable: true, precision, scale: 0,
                length: i32::from(precision), length_in_characters: false, collation: BINARY_COLLATION,
            })
        }
        JsonDocumentFunction::Type => Some(ColumnType {
            scalar: ScalarType::Varchar, nullable: true, precision: -1, scale: -1,
            length: "UNSIGNED INTEGER".len() as i32, length_in_characters: true, collation: UTF8MB4_BIN_COLLATION,
        }),
        JsonDocumentFunction::Contains | JsonDocumentFunction::ContainsPath
        | JsonDocumentFunction::Overlaps | JsonDocumentFunction::MemberOf => Some(ColumnType {
            scalar: ScalarType::Integer(Signed(Bits32)), nullable: true, precision: 1, scale: 0,
            length: 1, length_in_characters: false, collation: BINARY_COLLATION,
        }),
        JsonDocumentFunction::Unquote | JsonDocumentFunction::Pretty | JsonDocumentFunction::Quote => Some(ColumnType {
            scalar: ScalarType::LongText,
            nullable: true, precision: -1, scale: -1, length: MAX_LONG_TEXT_LENGTH,
            length_in_characters: false, collation: UTF8MB4_BIN_COLLATION,
        }),
        JsonDocumentFunction::Extract | JsonDocumentFunction::Set
        | JsonDocumentFunction::Insert | JsonDocumentFunction::Replace | JsonDocumentFunction::Remove
        | JsonDocumentFunction::Keys | JsonDocumentFunction::Array | JsonDocumentFunction::Object
        | JsonDocumentFunction::ArrayAppend | JsonDocumentFunction::ArrayInsert
        | JsonDocumentFunction::Merge | JsonDocumentFunction::MergePatch
        | JsonDocumentFunction::MergePreserve | JsonDocumentFunction::Search => Some(ColumnType {
            scalar: ScalarType::Json,
            nullable: true, precision: -1, scale: -1, length: MAX_LONG_TEXT_LENGTH,
            length_in_characters: false, collation: UTF8MB4_BIN_COLLATION,
        }),
        JsonDocumentFunction::Query(_) | JsonDocumentFunction::Value(_) => return None,
    };
    Some(Expr::JsonDocument { function, name: name.as_bytes().into(), operands, ty, returning_collation: 0 })
}

fn string_integer_type(
    function: StringIntegerFunction, operands: &[Expr], connection_collation: u16,
) -> Option<ColumnType> {
    if operands.iter().any(|operand| operand.value_width() != 1) {
        return None;
    }
    if function == StringIntegerFunction::Coercibility {
        known_collation_input(&operands[0])?;
        let integer = Signed(Bits64);
        let precision = crate::types::integer_display_precision(integer);
        return Some(ColumnType {
            scalar: ScalarType::Integer(integer), nullable: true, precision, scale: 0,
            length: i32::from(precision), length_in_characters: false, collation: BINARY_COLLATION,
        });
    }
    if matches!(function, StringIntegerFunction::Ascii | StringIntegerFunction::Ord) {
        let input = &operands[0];
        let nullable = if crate::set::is_null_output(input) {
            true
        } else {
            let ty = input.scalar_type()?;
            if !ty.scalar.is_numeric() {
                string_result_type(input, connection_collation)?;
            }
            ty.nullable
        };
        let is_ord = function == StringIntegerFunction::Ord;
        let integer = if is_ord { Signed(Bits64) } else { Signed(Bits32) };
        let precision = character_code_precision(is_ord);
        return Some(ColumnType {
            scalar: ScalarType::Integer(integer), nullable, precision, scale: 0,
            length: i32::from(precision), length_in_characters: false, collation: BINARY_COLLATION,
        });
    }
    if function == StringIntegerFunction::Field {
        let mut collation = None;
        for operand in operands.iter().filter(|operand| !crate::set::is_null_output(operand)) {
            if operand.scalar_type()?.scalar.is_numeric() {
                continue;
            }
            let text = string_result_type(operand, connection_collation)?;
            let current = (text.collation, string_collation_rank(operand));
            collation = Some(match collation {
                Some(previous) => merge_string_collation(previous, current)?,
                None => current,
            });
        }
        return Some(ColumnType {
            scalar: ScalarType::Integer(Signed(Bits64)), nullable: true, precision: 3, scale: 0,
            length: 3, length_in_characters: false, collation: BINARY_COLLATION,
        });
    }
    let first = &operands[0];
    let second = &operands[1];
    string_pair_collation(first, string_result_type(first, connection_collation)?, second, connection_collation)?;
    if let Some(start) = operands.get(2) {
        string_integer_input(start)?;
    }
    let nullable = [first, second].iter().any(|operand| operand.scalar_type().is_none_or(|ty| ty.nullable));
    let integer = match function {
        StringIntegerFunction::FindInSet => Unsigned(Bits64),
        _ => Signed(Bits64),
    };
    let precision = crate::types::integer_display_precision(integer);
    Some(ColumnType {
        scalar: ScalarType::Integer(integer), nullable, precision, scale: 0, length: i32::from(precision),
        length_in_characters: false, collation: BINARY_COLLATION,
    })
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
    charset: &[u8],
    collation: u16,
    context: Option<BindingContext<'_>>,
) -> Option<Expr> {
    let name: &[u8] = match function {
        StringEditFunction::CharacterCodes => b"char",
        StringEditFunction::ConvertCharset => b"convert",
        _ => return None,
    };
    let ty = if let Some(context) = context {
        let (length, nullable) = match function {
            StringEditFunction::CharacterCodes => {
                for operand in &operands {
                    string_integer_input(operand)?;
                }
                let nullable = operands.iter().any(|operand| operand.scalar_type().is_none_or(|ty| ty.nullable));
                (character_constructor_width(operands.len()), nullable)
            }
            StringEditFunction::ConvertCharset => {
                let [value] = operands.as_slice() else { return None };
                (encoding_input_width(value, context.connection_collation)?, true)
            }
            _ => return None,
        };
        Some(ColumnType {
            scalar: ScalarType::Varchar,
            nullable,
            precision: -1,
            scale: -1,
            length,
            length_in_characters: collation != BINARY_COLLATION,
            collation,
        })
    } else {
        None
    };
    operands.push(text_literal(Cow::Borrowed(charset), UTF8MB4_GENERAL_CI, true, LiteralForm::Text)?);
    Some(Expr::StringEdit {
        function,
        name: name.into(),
        operands: operands.into_boxed_slice(),
        ty,
    })
}

fn string_edit_type(
    function: StringEditFunction, operands: &[Expr], context: BindingContext<'_>,
) -> Option<ColumnType> {
    if operands.iter().any(|operand| operand.value_width() != 1) {
        return None;
    }
    let source = &operands[0];
    if matches!(function, StringEditFunction::Charset | StringEditFunction::CollationName) {
        known_collation_input(source)?;
        return Some(ColumnType {
            scalar: ScalarType::Varchar, nullable: true, precision: -1, scale: -1,
            length: collation_label_width(4), length_in_characters: true, collation: UTF8MB4_GENERAL_CI,
        });
    }
    if matches!(function, StringEditFunction::Elt | StringEditFunction::MakeSet | StringEditFunction::ExportSet) {
        return string_choice_type(function, operands, context.connection_collation);
    }
    if matches!(function, StringEditFunction::Hex | StringEditFunction::Unhex | StringEditFunction::ConvertBase
        | StringEditFunction::ToBase64 | StringEditFunction::FromBase64)
    {
        return base_conversion_type(function, operands, context);
    }
    if function == StringEditFunction::Reverse {
        if let Some(ty) = source.scalar_type() {
            match ty.scalar {
                ScalarType::Array { element, depth } => {
                    return Some(crate::array::collection_type(element, depth, ty.nullable));
                }
                ScalarType::DenseVector(dimensions) => {
                    return Some(crate::array::dense_vector_type(dimensions, ty.nullable));
                }
                _ => {}
            }
        }
    }
    let connection_collation = context.connection_collation;
    let output = string_result_type(source, connection_collation)?;
    match function {
        StringEditFunction::Replace => {
            let pattern = string_result_type(&operands[1], connection_collation)?;
            let replacement = string_result_type(&operands[2], connection_collation)?;
            let scalar = if output.scalar == ScalarType::Varchar { ScalarType::Varchar } else { ScalarType::LongText };
            let length = if pattern.length >= replacement.length || pattern.length == 0 {
                output.length
            } else {
                let length = i64::from(output.length / pattern.length) * i64::from(replacement.length)
                    + i64::from(output.length % pattern.length);
                let maximum = if scalar == ScalarType::Varchar { MAX_VARCHAR_LENGTH } else { MAX_LONG_TEXT_LENGTH };
                length.min(i64::from(maximum)) as i32
            };
            Some(ColumnType { scalar, length, ..output })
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
                let right = (replacement_type.collation, string_collation_rank(replacement));
                merge_string_collation(left, right)?.0
            };
            Some(ColumnType {
                scalar: ScalarType::Varchar,
                length: output.length.checked_add(replacement_type.length)?,
                collation,
                length_in_characters: collation != BINARY_COLLATION,
                ..output
            })
        }
        StringEditFunction::Repeat => {
            let null_source = crate::set::is_null_output(source);
            let source_scalar = source.scalar_type().map(|ty| ty.enum_set_labels().scalar);
            let supported_source = source_scalar.is_some_and(|scalar| match scalar {
                ScalarType::Character | ScalarType::Varchar | ScalarType::HexString
                | ScalarType::TinyText | ScalarType::Text | ScalarType::MediumText
                | ScalarType::LongText => true,
                ScalarType::Integer(_) | ScalarType::Decimal | ScalarType::UnsignedDecimal | ScalarType::CompactDecimal => {
                    matches!(source, Expr::Column(_) | Expr::OuterColumn { .. })
                }
                _ => false,
            });
            let source_width = match source {
                Expr::SignedInteger { value, .. } if *value != 0 && *value != i64::MIN => {
                    i32::from(crate::types::integer_display_precision(Signed(Bits64)))
                        + i32::from(*value < 0)
                }
                Expr::UnsignedInteger { .. } => {
                    i32::from(crate::types::integer_display_precision(Unsigned(Bits64)))
                }
                _ if supported_source || null_source => {
                    // Unsigned decimal columns do not reserve a character for the sign.
                    output.length - i32::from(source_scalar == Some(ScalarType::UnsignedDecimal))
                }
                _ => return None,
            };
            let width = match integer_width_input(&operands[1])? {
                WidthInput::Literal(value) => Some(i64::from(source_width).checked_mul(value)?),
                WidthInput::Null => None,
                WidthInput::Dynamic => null_source.then_some(0),
            };
            let (scalar, length) = StringWidthClass::classify(width.unwrap_or(i64::MAX)).result_type();
            Some(ColumnType { scalar, length, ..output })
        }
        StringEditFunction::Space => {
            let width = match integer_width_input(source)? {
                WidthInput::Literal(value) => value,
                WidthInput::Null => 0,
                WidthInput::Dynamic => i64::MAX,
            };
            let (scalar, length) = StringWidthClass::classify(width).result_type();
            Some(ColumnType {
                scalar, length, collation: connection_collation,
                length_in_characters: connection_collation != BINARY_COLLATION, ..output
            })
        }
        StringEditFunction::LeftPad | StringEditFunction::RightPad => {
            let count = integer_width_input(&operands[1])?;
            let padding = &operands[2];
            let collation = string_pair_collation(source, output, padding, connection_collation)?;
            let (scalar, length) = match count {
                WidthInput::Literal(value) if value >= 0 => {
                    let width = literal_padding_width(source, padding, value, collation, context)?;
                    let (scalar, _) = StringWidthClass::classify(width).result_type();
                    (scalar, width.min(i64::from(MAX_VARCHAR_LENGTH)) as i32)
                }
                WidthInput::Literal(_) => return None,
                WidthInput::Null | WidthInput::Dynamic => (ScalarType::LongText, MAX_VARCHAR_LENGTH),
            };
            Some(ColumnType {
                scalar, length, collation,
                length_in_characters: collation != BINARY_COLLATION, ..output
            })
        }
        StringEditFunction::Left => {
            if matches!(context.order_parameter, crate::OrderParameter::Prepare) {
                return None;
            }
            let (scalar, length) = match integer_width_input(&operands[1])? {
                WidthInput::Literal(count) if count > 0 => (ScalarType::Varchar, i32::try_from(count).ok()?),
                WidthInput::Literal(_) | WidthInput::Null | WidthInput::Dynamic => (ScalarType::Character, 0),
            };
            Some(ColumnType { scalar, length, ..output })
        }
        StringEditFunction::Right => {
            integer_width_input(&operands[1])?;
            if source.scalar_type().is_some_and(|ty| ty.scalar == ScalarType::UnsignedDecimal) {
                return None;
            }
            Some(ColumnType { scalar: ScalarType::Varchar, ..output })
        }
        StringEditFunction::Reverse => {
            let (scalar, length) = match output.scalar {
                ScalarType::TinyText => (ScalarType::Varchar, 255),
                ScalarType::Text | ScalarType::MediumText | ScalarType::LongText => {
                    (ScalarType::LongText, MAX_LONG_TEXT_LENGTH / 4)
                }
                _ => (ScalarType::Varchar, output.length),
            };
            Some(ColumnType { scalar, length, ..output })
        }
        StringEditFunction::Substring => substring_type(operands, output, context),
        StringEditFunction::SubstringIndex => {
            integer_width_input(&operands[2])?;
            let collation = string_pair_collation(source, output, &operands[1], connection_collation)?;
            Some(ColumnType {
                scalar: ScalarType::Varchar, collation,
                length_in_characters: collation != BINARY_COLLATION, ..output
            })
        }
        StringEditFunction::Elt | StringEditFunction::MakeSet | StringEditFunction::ExportSet
        | StringEditFunction::Hex | StringEditFunction::Unhex | StringEditFunction::ConvertBase
        | StringEditFunction::ToBase64 | StringEditFunction::FromBase64
        | StringEditFunction::Charset | StringEditFunction::CollationName
        | StringEditFunction::CharacterCodes | StringEditFunction::ConvertCharset
        | StringEditFunction::WeightString => unreachable!(),
    }
}

fn known_collation_input(input: &Expr) -> Option<()> {
    (input.scalar_type().is_some() || crate::set::is_null_output(input)).then_some(())
}

pub(crate) fn collation_label_width(character_width: i64) -> i32 {
    (64 * character_width) as i32
}

fn base_conversion_type(
    function: StringEditFunction, operands: &[Expr], context: BindingContext<'_>,
) -> Option<ColumnType> {
    use ScalarType::*;

    let source = &operands[0];
    let source_scalar = source.scalar_type().map(|ty| ty.scalar);
    let connection_collation = context.connection_collation;
    let (scalar, length, collation) = match function {
        StringEditFunction::Hex => {
            let (scalar, length) = if crate::set::is_null_output(source) {
                (Varchar, MAX_VARCHAR_LENGTH)
            } else if source_scalar.is_some_and(|scalar| {
                scalar.is_numeric() || matches!(scalar, Date | DateTime | Time | Year | Timestamp | MysqlDate | MysqlDateTime)
            }) {
                (Varchar, 300)
            } else {
                let text = string_result_type(source, connection_collation)?;
                match text.scalar {
                    TinyText => (Text, WIDTH_FOR_TEXT_RESULT / 4),
                    Text | MediumText | LongText => (LongText, MAX_LONG_TEXT_LENGTH / 4),
                    _ => (Varchar, text.length.saturating_mul(2).saturating_add(1).min(MAX_VARCHAR_LENGTH)),
                }
            };
            (scalar, length, connection_collation)
        }
        StringEditFunction::Unhex => {
            let (scalar, length) = match source_scalar {
                Some(TinyText) => (Varchar, 383),
                Some(Text | MediumText | LongText) => (LongText, MAX_LONG_TEXT_LENGTH),
                _ => {
                    let width = encoding_input_width(source, connection_collation)?;
                    (Varchar, unhex_declared_width(width))
                }
            };
            (scalar, length, BINARY_COLLATION)
        }
        StringEditFunction::ConvertBase => {
            if !source_scalar.is_some_and(|scalar| scalar.is_numeric() || scalar == Bit) {
                string_result_type(source, connection_collation)?;
            }
            string_integer_input(&operands[1])?;
            string_integer_input(&operands[2])?;
            (Varchar, 64, connection_collation)
        }
        StringEditFunction::ToBase64 | StringEditFunction::FromBase64 => {
            let width = encoding_input_width(source, connection_collation)?;
            let collation = source.scalar_type().map_or(BINARY_COLLATION, |ty| ty.collation);
            let character_width = match collation {
                BINARY_COLLATION => 1,
                UTF8MB4_GENERAL_CI | UTF8MB4_BIN_COLLATION => 4,
                value if context.utf8_connection && value == connection_collation => 4,
                _ => return None,
            };
            let encode = function == StringEditFunction::ToBase64;
            let payload_width = if encode {
                let characters = ((i64::from(width) + 2) / 3) * 4;
                characters + (characters - 1).max(0) / 76
            } else {
                i64::from(width) * 3 / 4
            };
            let (length, lob) = base64_result_layout(payload_width, character_width, encode);
            let scalar = if lob { LongText } else { Varchar };
            let collation = if encode { connection_collation } else { BINARY_COLLATION };
            (scalar, length, collation)
        }
        _ => return None,
    };
    Some(ColumnType {
        scalar, length, collation, nullable: true, precision: -1, scale: -1,
        length_in_characters: collation != BINARY_COLLATION,
    })
}

pub(crate) fn encoding_input_width(source: &Expr, connection_collation: u16) -> Option<i32> {
    use ScalarType::*;

    Some(match source {
        Expr::SignedInteger { value, .. } => {
            i32::from(crate::types::integer_display_precision(Signed(Bits64))) + i32::from(*value < 0)
        }
        Expr::Column(_) | Expr::OuterColumn { .. } => match source.scalar_type()?.scalar {
            Float32 | UnsignedFloat32 => 12,
            Float64 | UnsignedFloat64 => 23,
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
            expected: Some(sql_types::SqlType::Integer(_)), ..
        }))
    {
        return Some(());
    }
    let scalar = exact_numeric_input_type(input)?.scalar;
    (scalar.is_numeric() || matches!(scalar, ScalarType::Character | ScalarType::Varchar | ScalarType::HexString))
        .then_some(())
}

fn string_choice_type(
    function: StringEditFunction, operands: &[Expr], connection_collation: u16,
) -> Option<ColumnType> {
    use ScalarType::*;
    use StringEditFunction::*;

    string_integer_input(&operands[0])?;
    let choices = if function == ExportSet && operands.len() == 5 {
        string_integer_input(&operands[4])?;
        &operands[1..4]
    } else {
        &operands[1..]
    };
    let mut scalar = Varchar;
    let mut collation = None;
    let mut length = 0i32;
    let mut export_lengths = [0, 0, i32::from(choices.len() == 2)];
    for (i, choice) in choices.iter().enumerate() {
        if crate::set::is_null_output(choice) {
            continue;
        }
        let ty = string_result_type(choice, connection_collation)?;
        let current = (ty.collation, string_collation_rank(choice));
        collation = Some(match collation {
            Some(previous) => merge_string_collation(previous, current)?,
            None => current,
        });
        let width = match choice {
            Expr::SignedInteger { value, .. } if *value != i64::MIN => {
                i32::from(crate::types::integer_display_precision(Signed(Bits64))) + i32::from(*value < 0)
            }
            _ => ty.length,
        };
        match function {
            MakeSet => {
                if matches!(ty.scalar, Text | MediumText | LongText) {
                    scalar = LongText;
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
    let collation = collation.map_or(BINARY_COLLATION, |(id, _)| id);
    (length >= 0).then_some(ColumnType {
        scalar, length, collation, nullable: true, precision: -1, scale: -1,
        length_in_characters: collation != BINARY_COLLATION,
    })
}

pub(crate) fn export_set_width(on_width: i32, off_width: i32, separator_width: i32) -> i32 {
    // The operator stores the width in ObLength after computing all 64 bits.
    on_width.max(off_width).wrapping_mul(64).wrapping_add(separator_width.wrapping_mul(63))
}

fn literal_padding_width(
    source: &Expr, padding: &Expr, count: i64, collation: u16, context: BindingContext<'_>,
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
    let binary = collation == BINARY_COLLATION;
    if !binary && (!context.utf8_connection || collation != context.connection_collation) {
        return None;
    }
    decoded_padding_width(&source.bytes, &padding.bytes, count, packet_limit, binary)
}

pub(crate) fn decoded_padding_width(
    source: &[u8], padding: &[u8], count: i64, packet_limit: i64, binary: bool,
) -> Option<i64> {
    if count < 0 || packet_limit <= 0 {
        return None;
    }
    let count = count.min(packet_limit);
    if binary {
        return Some(count);
    }
    let source = std::str::from_utf8(source).ok()?;
    let padding = std::str::from_utf8(padding).ok()?;
    let count = usize::try_from(count).ok()?;
    let source_characters = source.chars().count();
    let width = if count <= source_characters {
        utf8_prefix_bytes(source, count)
    } else if padding.is_empty() {
        count
    } else {
        let remaining = count - source_characters;
        let padding_characters = padding.chars().count();
        let repeated_bytes = (remaining / padding_characters).checked_mul(padding.len())?;
        let trailing_bytes = utf8_prefix_bytes(padding, remaining % padding_characters);
        source.len().checked_add(repeated_bytes)?.checked_add(trailing_bytes)?
    };
    Some(i64::try_from(width).ok()?.min(packet_limit))
}

fn utf8_prefix_bytes(text: &str, characters: usize) -> usize {
    text.char_indices().nth(characters).map_or(text.len(), |(offset, _)| offset)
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
        Expr::Column(_) | Expr::OuterColumn { .. } | Expr::Arithmetic(_) | Expr::Cast { .. }
            if input.scalar_type().is_some_and(|ty| matches!(ty.scalar, ScalarType::Integer(_))) =>
        {
            Some(WidthInput::Dynamic)
        }
        _ => None,
    }
}

fn case_conversion_type(input: &Expr, connection_collation: u16) -> Option<ColumnType> {
    use ScalarType::*;

    let mut ty = string_result_type(input, connection_collation)?;
    ty.scalar = match ty.scalar {
        TinyText => Varchar,
        Text | MediumText | LongText => LongText,
        scalar => scalar,
    };
    Some(ty)
}

fn integer_string_width(ty: ColumnType, integer: IntegerType) -> i32 {
    if ty.precision < 0 {
        i32::from(crate::types::integer_display_precision(integer))
    } else {
        i32::from(ty.precision)
    }
}

fn string_result_type(input: &Expr, connection_collation: u16) -> Option<ColumnType> {
    use ScalarType::*;

    if matches!(input, Expr::Parameter(BoundParameter::Prepare {
        expected: Some(sql_types::SqlType::Varchar(_) | sql_types::SqlType::Varbinary(_)), ..
    })) {
        return Some(crate::type_rules::string_parameter_type(connection_collation));
    }
    let (scalar, length, collation, length_in_characters) = if crate::set::is_null_output(input) {
        (Varchar, 0, BINARY_COLLATION, false)
    } else {
        let ty = input.scalar_type()?.enum_set_labels();
        match ty.scalar {
            Varchar | Character | HexString => (Varchar, ty.length, ty.collation, ty.length_in_characters),
            TinyText | Text | MediumText | LongText => (ty.scalar, ty.length, ty.collation, ty.length_in_characters),
            Integer(integer) => (Varchar, integer_string_width(ty, integer), connection_collation, true),
            Decimal | CompactDecimal | UnsignedDecimal if ty.precision >= 0 && ty.scale >= 0 => {
                let length = i32::from(ty.precision) + i32::from(ty.scale > 0) + 1;
                (Varchar, length, connection_collation, true)
            }
            _ => return None,
        }
    };
    (length >= 0).then_some(ColumnType {
        scalar, length, collation, length_in_characters, nullable: true, precision: -1, scale: -1,
    })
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

    fn result_type(self) -> (ScalarType, i32) {
        match self {
            Self::Varchar => (ScalarType::Varchar, WIDTH_FOR_VARCHAR_RESULT),
            Self::Text => (ScalarType::Text, WIDTH_FOR_TEXT_RESULT / 4),
            Self::LongText => (ScalarType::LongText, MAX_LONG_TEXT_LENGTH / 4),
        }
    }
}

fn string_collation_rank(operand: &Expr) -> Option<u8> {
    const EXPLICIT: u8 = 0;
    const IMPLICIT: u8 = 2;
    const COERCIBLE: u8 = 4;
    const NUMERIC: u8 = 5;
    if operand.collation_coercibility() == sql_types::CollationCoercibility::Explicit {
        return Some(EXPLICIT);
    }
    if matches!(operand, Expr::Parameter(BoundParameter::Prepare { .. })) {
        return Some(COERCIBLE);
    }
    if matches!(exact_numeric_input_type(operand)?.scalar, ScalarType::Integer(_) | ScalarType::Decimal
        | ScalarType::CompactDecimal | ScalarType::UnsignedDecimal)
    {
        return Some(NUMERIC);
    }
    match operand {
        Expr::Column(_) | Expr::OuterColumn { .. } => Some(IMPLICIT),
        Expr::StringEdit { function: StringEditFunction::ConvertCharset, .. } => Some(IMPLICIT),
        Expr::Literal(_)
        | Expr::StringEdit { function: StringEditFunction::CharacterCodes, .. } => Some(COERCIBLE),
        Expr::Concat { .. } | Expr::Case(_) => Some(operand.collation_coercibility() as u8),
        _ => None,
    }
}

fn string_pair_collation(
    left: &Expr, left_type: ColumnType, right: &Expr, connection_collation: u16,
) -> Option<u16> {
    let right_type = string_result_type(right, connection_collation)?;
    if crate::set::is_null_output(left) {
        Some(right_type.collation)
    } else if crate::set::is_null_output(right) {
        Some(left_type.collation)
    } else {
        merge_string_collation(
            (left_type.collation, string_collation_rank(left)),
            (right_type.collation, string_collation_rank(right)),
        ).map(|(collation, _)| collation)
    }
}

fn concat_type(
    operands: &[Expr], syntax: crate::ConcatSyntax<&str>, connection_collation: u16,
) -> Option<ColumnType> {
    use ScalarType::*;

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
        let ty = match operand {
            Expr::Parameter(BoundParameter::Prepare { .. })
                if matches!(syntax, crate::ConcatSyntax::Function(_)) =>
            {
                crate::type_rules::string_parameter_type(connection_collation)
            }
            _ => exact_numeric_input_type(operand)?.enum_set_labels(),
        };
        let width = match ty.scalar {
            Varchar | Character | TinyText | Text | MediumText | LongText | HexString => {
                lob |= matches!(ty.scalar, Text | MediumText | LongText);
                let rank = string_collation_rank(operand);
                text_collation = Some(match text_collation {
                    Some(previous) => merge_string_collation(previous, (ty.collation, rank))?,
                    None => (ty.collation, rank),
                });
                ty.length
            }
            Integer(integer) => {
                numeric = true;
                integer_string_width(ty, integer)
            }
            Decimal | CompactDecimal | UnsignedDecimal if ty.precision >= 0 && ty.scale >= 0 => {
                numeric = true;
                i32::from(ty.precision) + i32::from(ty.scale > 0) + 1
            }
            _ => return None,
        };
        if width < 0 {
            return None;
        }
        // CONCAT_WS reserves the separator width for each argument after the separator.
        let copies = if with_separator && index == 0 { i32::try_from(operands.len() - 1).ok()? } else { 1 };
        length = length.checked_add(width.checked_mul(copies)?)?;
        let byte_width = match operand {
            Expr::Literal(literal) if matches!(literal.form, LiteralForm::Text | LiteralForm::Hex) =>
                i32::try_from(literal.bytes.len()).ok()?,
            _ if ty.length_in_characters => width.checked_mul(4)?,
            _ => width,
        };
        byte_length = byte_length.checked_add(byte_width.checked_mul(copies)?)?;
    }
    let collation = text_collation.map_or(
        if numeric { connection_collation } else { BINARY_COLLATION }, |(collation, _)| collation,
    );
    let length = if collation == BINARY_COLLATION { byte_length } else { length };
    let (scalar, length) = if with_separator {
        (if lob { LongText } else { Varchar }, length)
    } else if lob {
        (LongText, MAX_LONG_TEXT_LENGTH / 4)
    } else {
        (Varchar, if length == 0 { MAX_VARCHAR_LENGTH } else { length.min(MAX_VARCHAR_LENGTH) })
    };
    Some(ColumnType {
        scalar, nullable: true, precision: -1, scale: -1, length,
        length_in_characters: collation != BINARY_COLLATION, collation,
    })
}

pub(crate) fn same_utf8mb4_charset(left: u16, right: u16) -> bool {
    let utf8mb4 = |collation| matches!(collation, UTF8MB4_GENERAL_CI | UTF8MB4_BIN_COLLATION | UTF8MB4_UNICODE_CI);
    utf8mb4(left) && utf8mb4(right)
}

pub(crate) fn conditional_label_type<'a>(
    values: impl Iterator<Item = &'a Expr> + Clone,
    connection_collation: u16,
) -> Option<ColumnType> {
    use ScalarType::*;
    if !values.clone().any(|value| value.scalar_type().is_some_and(|ty| ty.scalar.is_enum_or_set())) {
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
        let ty = value.scalar_type()?;
        nullable |= ty.nullable;
        let width = match ty.scalar {
            Enum | Set | Varchar | Character | HexString | Decimal | CompactDecimal | UnsignedDecimal => ty.length,
            Integer(integer) => i32::from(ty.precision.max(crate::types::integer_display_precision(integer))),
            _ => return None,
        };
        length = length.max(width);
        let next_collation = if ty.scalar.is_numeric() { connection_collation } else { ty.collation };
        let next = (next_collation, string_collation_rank(value));
        collation = Some(match collation {
            Some(previous) => merge_string_collation(previous, next)?,
            None => next,
        });
    }
    let (collation, _) = collation?;
    Some(ColumnType {
        scalar: Varchar, precision: -1, scale: -1, length, nullable,
        length_in_characters: collation != BINARY_COLLATION, collation,
    })
}

fn coalesce_type(operands: &[Expr], connection_collation: u16) -> Option<Option<ColumnType>> {
    use crate::set::is_null_output;
    use ScalarType::{Array, DenseVector, Float32, Float64, Map, SparseVector};
    if let [operand] = operands {
        if let Some(ty) = operand.scalar_type().filter(|ty| ty.scalar.is_enum_or_set()) {
            // A single ENUM or SET argument uses the connection collation and an unknown width.
            return Some(Some(ColumnType {
                length: -1,
                collation: connection_collation,
                length_in_characters: connection_collation != BINARY_COLLATION,
                ..ty.enum_set_labels()
            }));
        }
    }
    let mut ty = if let Some(common) = crate::case::result_type(operands.iter(), connection_collation) {
        let Some(ty) = common else { return Some(None) };
        ty
    } else {
        let types = operands.iter().filter(|operand| !is_null_output(operand))
            .map(Expr::scalar_type);
        let first = types.clone().next()??;
        if matches!(first.scalar, Array { .. } | DenseVector(_) | Map { .. } | SparseVector) {
            if !types.clone().all(|ty| ty.is_some_and(|ty| ty.scalar == first.scalar)) {
                return None;
            }
            first
        } else {
            let mut has_real = false;
            let mut unknown_scale = operands.iter().any(is_null_output);
            for ty in types {
                let ty = ty?;
                if !ty.scalar.is_numeric()
                    || matches!(ty.scalar, ScalarType::UnsignedFloat32 | ScalarType::UnsignedFloat64)
                {
                    return None;
                }
                has_real |= matches!(ty.scalar, Float32 | Float64);
                unknown_scale |= ty.scale == -1;
            }
            if !has_real || !unknown_scale {
                return None;
            }
            ColumnType {
                scalar: Float64, precision: -1, scale: -1, length: -1,
                length_in_characters: false, nullable: true, collation: BINARY_COLLATION,
            }
        }
    };
    ty.nullable = operands.iter().all(|operand| operand.scalar_type().is_none_or(|ty| ty.nullable));
    Some(Some(ty))
}

fn ifnull_type(operands: &[Expr], connection_collation: u16) -> Option<Option<ColumnType>> {
    use crate::set::is_null_output;
    use ScalarType::*;
    let [first, second] = operands else { return None };
    if let Some(mut ty) = conditional_label_type(operands.iter(), connection_collation) {
        ty.nullable = operands.iter().all(|value| value.scalar_type().is_none_or(|ty| ty.nullable));
        return Some(Some(ty));
    }
    let (left, right) = match (is_null_output(first), is_null_output(second)) {
        (true, true) => return Some(None),
        (true, false) | (false, true) => {
            let mut ty = first.scalar_type().or_else(|| second.scalar_type())?;
            ty.scalar = match ty.scalar {
                Integer(Signed(_)) => Integer(Signed(Bits64)),
                Integer(Unsigned(_)) => Integer(Unsigned(Bits64)),
                UnsignedDecimal => Decimal,
                UnsignedFloat32 => Float32,
                UnsignedFloat64 => Float64,
                TinyText | Text | MediumText | LongText => LongText,
                Character => Varchar,
                Untyped | HexString | Enum | Set | Json | Array { .. } | Map { .. } | DenseVector(_) | SparseVector => return None,
                scalar => scalar,
            };
            return Some(Some(ty));
        }
        (false, false) => (first.scalar_type()?, second.scalar_type()?),
    };
    let decimal = |scalar| matches!(scalar, Decimal | UnsignedDecimal | CompactDecimal);
    let text = |scalar| matches!(scalar, TinyText | Text | MediumText | LongText);
    let scalar = match (left.scalar, right.scalar) {
        (l, r) if matches!(l, Array { .. } | Map { .. } | DenseVector(_) | SparseVector) && l == r => l,
        (l, r) if text(l) && text(r) && left.collation == right.collation => LongText,
        (Varchar, Varchar) if left.collation == right.collation
            && left.length_in_characters == right.length_in_characters => Varchar,
        (Integer(l), Integer(r)) if l == r => Integer(l),
        (l, r) if (decimal(l) || l.integer().is_some())
            && (decimal(r) || r.integer().is_some()) && (decimal(l) || decimal(r)) => {
            if l == CompactDecimal || r == CompactDecimal { CompactDecimal } else { Decimal }
        }
        (Float64, Float64 | Integer(_)) | (Integer(_), Float64) => Float64,
        (Float32, Float32) => Float32,
        _ => return None,
    };
    let scale = if left.scale < 0 || right.scale < 0 { -1 } else { left.scale.max(right.scale) };
    let promoted = if scalar == left.scalar { left } else { right };
    let precision = match scalar {
        Decimal | CompactDecimal if scale >= 0 => {
            let integral = (left.precision - left.scale).max(right.precision - right.scale);
            promoted.precision.max(integral + scale).min(81)
        }
        Float32 | Float64 if scale >= 0 => if scale <= 30 { 17 + scale } else { 23 },
        _ => promoted.precision,
    };
    Some(Some(ColumnType {
        scalar, precision, scale, length: left.length.max(right.length),
        nullable: left.nullable && right.nullable, ..promoted
    }))
}

fn double_result_type(nullable: bool) -> ColumnType {
    ColumnType {
        scalar: ScalarType::Float64, nullable, precision: -1, scale: -1, length: -1,
        length_in_characters: false, collation: BINARY_COLLATION,
    }
}

pub(crate) fn logarithm(name: &str, mut operands: Vec<Expr>, ty: Option<ColumnType>) -> Expr {
    if operands.len() == 1 {
        operands.insert(0, Expr::Literal(Box::new(crate::Literal {
            bytes: b"2.718281828459045e0".as_slice().into(),
            form: LiteralForm::Double,
            ty: double_result_type(false),
        })));
    }
    let name = if name.eq_ignore_ascii_case("ln") { "log" } else { name };
    Expr::Logarithm { name: name.as_bytes().into(), operands: operands.into_boxed_slice(), ty }
}

fn abs_type(input: &Expr) -> Option<ColumnType> {
    use ScalarType::*;

    if crate::set::is_null_output(input) {
        return Some(double_result_type(true));
    }
    let source = exact_numeric_input_type(input)?;
    let mut ty = source;
    ty.scalar = match source.scalar {
        Integer(Signed(_)) => Integer(Signed(Bits64)),
        Integer(Unsigned(_)) | Year | Bit => Integer(Unsigned(Bits64)),
        Float32 | Float64 | Date | DateTime | Timestamp | Time | MysqlDate | MysqlDateTime
        | Character | Varchar | TinyText | Text | MediumText | LongText | Json => Float64,
        UnsignedFloat32 | UnsignedFloat64 | HexString => UnsignedFloat64,
        Decimal | UnsignedDecimal | CompactDecimal => source.scalar,
        _ => return None,
    };
    if ty.scalar == Float64 && source.scale != -1 {
        ty.precision = if (0..=30).contains(&source.scale) { 17 + source.scale } else { 23 };
    }
    ty.collation = BINARY_COLLATION;
    ty.length_in_characters = false;
    Some(ty)
}

fn sign_type(mut input: &Expr) -> Option<ColumnType> {
    while let Expr::Negate(inner) = input {
        input = inner;
    }
    let nullable = if crate::set::is_null_output(input) {
        true
    } else {
        let ty = input.scalar_type()?;
        if matches!(ty.scalar, ScalarType::Untyped | ScalarType::Array { .. } | ScalarType::Map { .. }
            | ScalarType::DenseVector(_) | ScalarType::SparseVector)
        {
            return None;
        }
        ty.nullable
    };
    let integer = Signed(Bits64);
    let precision = crate::types::integer_display_precision(integer);
    Some(ColumnType {
        scalar: ScalarType::Integer(integer), nullable, precision, scale: 0,
        length: i32::from(precision), length_in_characters: false, collation: BINARY_COLLATION,
    })
}

fn ceil_floor_type(input: &Expr) -> Option<ColumnType> {
    use ScalarType::*;

    let mut ty = abs_type(input)?;
    ty.scalar = match ty.scalar {
        UnsignedFloat64 => Float64,
        Decimal | UnsignedDecimal | CompactDecimal
            if matches!(input, Expr::Column(ColumnRef::Column(_))
                | Expr::OuterColumn { value: ColumnRef::Column(_), .. }) => {
            if ty.precision < 0 || ty.scale < 0 {
                return None;
            }
            // A fractional value can gain an integral digit when rounded away from zero.
            if (ty.scale > 0 && ty.precision - ty.scale <= 17) || (ty.scale == 0 && ty.precision <= 18) {
                Integer(Signed(Bits64))
            } else if ty.scalar == CompactDecimal {
                CompactDecimal
            } else {
                Decimal
            }
        }
        scalar => scalar,
    };
    ty.scale = 0;
    if ty.scalar == Float64 {
        ty.precision = 17;
        ty.length = 17;
    }
    Some(ty)
}

fn truncate_type(operands: &[Expr]) -> Option<Option<ColumnType>> {
    use ScalarType::*;

    let [input, places] = operands else { return None; };
    if crate::set::is_null_output(input) || crate::set::is_null_output(places) {
        return Some(None);
    }
    let source = input.scalar_type()?;
    if matches!(source.scalar, Untyped | Array { .. } | Map { .. } | DenseVector(_) | SparseVector) {
        return None;
    }
    let places_type = places.scalar_type();
    let scale = match places {
        Expr::SignedInteger { value, .. } => Some((*value).clamp(-1, 30) as i16),
        Expr::UnsignedInteger { value, .. } => Some((*value).min(30) as i16),
        Expr::Negate(value) if matches!(value.as_ref(), Expr::UnsignedInteger { value: 1.., .. }) => Some(-1),
        Expr::Literal(_) | Expr::Boolean(_) | Expr::Parameter(_) => return None,
        _ if source.scalar.is_numeric() && places_type.is_some_and(|ty| ty.scalar.is_numeric()) => None,
        _ => return None,
    };
    let scalar = match source.scalar {
        scalar @ (Decimal | UnsignedDecimal | CompactDecimal) => scalar,
        Integer(Signed(_)) if scale.is_some() => Integer(Signed(Bits64)),
        Integer(Unsigned(_)) | Bit | Year if scale.is_some() => Integer(Unsigned(Bits64)),
        Integer(Unsigned(_)) | Bit | Year | UnsignedFloat32 | UnsignedFloat64 => UnsignedFloat64,
        _ => Float64,
    };
    let (precision, scale) = match (scalar, scale) {
        (_, Some(-1)) => (source.precision - source.scale, 0),
        (Integer(_), _) => (source.precision, source.scale),
        (Float64 | UnsignedFloat64, Some(_)) => (-1, -1),
        (Decimal | UnsignedDecimal | CompactDecimal, Some(scale)) => {
            let precision = source.precision - source.scale + scale;
            (if precision == 0 { 1 } else { precision }, scale)
        }
        (_, None) => (source.precision, source.scale),
        (_, Some(_)) => return None,
    };
    Some(Some(ColumnType {
        scalar, precision, scale,
        nullable: source.nullable || places_type.is_none_or(|ty| ty.nullable),
        length: i32::from(precision), length_in_characters: false, collation: BINARY_COLLATION,
    }))
}

fn exact_numeric_input_type(input: &Expr) -> Option<ColumnType> {
    match input {
        Expr::Parameter(BoundParameter::Prepare { .. }) => {
            let integer = Signed(Bits64);
            let precision = crate::types::integer_display_precision(integer);
            Some(ColumnType {
                scalar: ScalarType::Integer(integer), nullable: true, precision, scale: 0,
                length: i32::from(precision), length_in_characters: false, collation: BINARY_COLLATION,
            })
        }
        Expr::Negate(value) => value.scalar_type(),
        _ => input.scalar_type(),
    }
}

fn round_type(operands: &[Expr]) -> Option<ColumnType> {
    let input = operands.first()?;
    let input_type = exact_numeric_input_type(input);
    let scalar = match input_type.map(|ty| ty.scalar) {
        Some(ScalarType::Integer(Signed(_))) => ScalarType::Integer(Signed(Bits64)),
        Some(ScalarType::Integer(Unsigned(_)) | ScalarType::Year | ScalarType::Bit) => {
            ScalarType::Integer(Unsigned(Bits64))
        }
        Some(scalar @ (ScalarType::Decimal | ScalarType::UnsignedDecimal | ScalarType::CompactDecimal)) => scalar,
        Some(ScalarType::Array { .. } | ScalarType::Map { .. } | ScalarType::DenseVector(_) | ScalarType::SparseVector) => return None,
        Some(_) => ScalarType::Float64,
        None if matches!(input, Expr::Null) => ScalarType::Float64,
        None => return None,
    };
    let scale_input = operands.get(1);
    let requested_scale = match scale_input {
        None | Some(Expr::Null) => Some(0),
        Some(Expr::SignedInteger { value, .. }) => Some((*value).clamp(0, 30) as i16),
        Some(Expr::UnsignedInteger { value, .. }) => Some((*value).min(30) as i16),
        Some(Expr::Negate(value)) if matches!(value.as_ref(), Expr::SignedInteger { .. } | Expr::UnsignedInteger { .. }) => Some(0),
        Some(Expr::Literal(_)) => return None,
        Some(value) if matches!(value, Expr::Parameter(_)) || value.scalar_type().is_some_and(|ty| ty.scalar.is_numeric()) => None,
        _ => return None,
    };
    let (precision, scale) = match scalar {
        ScalarType::Integer(integer) => (crate::types::integer_display_precision(integer), 0),
        ScalarType::Decimal | ScalarType::UnsignedDecimal | ScalarType::CompactDecimal => {
            let ty = input_type?;
            let scale = requested_scale.map_or(ty.scale, |scale| scale.min(ty.scale));
            ((ty.precision - ty.scale + scale + 1).clamp(-1, 65), scale)
        }
        _ => {
            let scale = requested_scale.or_else(|| input_type.map(|ty| ty.scale)).unwrap_or(-1);
            let precision = match scale {
                0..=30 => 17 + scale,
                -1 => -1,
                _ => 23,
            };
            (precision, scale)
        }
    };
    Some(ColumnType {
        scalar, precision, scale, length: i32::from(precision), length_in_characters: false,
        nullable: operands.iter().any(|operand| operand.scalar_type().is_none_or(|ty| ty.nullable)),
        collation: BINARY_COLLATION,
    })
}

fn substring_type(operands: &[Expr], output: ColumnType, context: BindingContext<'_>) -> Option<ColumnType> {
    use ScalarType::*;

    fn literal_position(operand: &Expr) -> Option<Option<i64>> {
        string_integer_input(operand)?;
        Some(match operand {
            Expr::SignedInteger { value, .. } => Some(*value),
            _ => None,
        })
    }

    let start = literal_position(&operands[1])?.unwrap_or(1);
    let count = operands.get(2).map(literal_position).unwrap_or(Some(None))?;
    if !matches!(count, Some(1..=512)) {
        let lob = match output.scalar {
            TinyText => Some((Text, WIDTH_FOR_TEXT_RESULT / 4)),
            Text | MediumText | LongText => Some((LongText, MAX_LONG_TEXT_LENGTH / 4)),
            _ => None,
        };
        if let Some((scalar, length)) = lob {
            return Some(ColumnType { scalar, length, ..output });
        }
    }

    let width = i64::from(output.length);
    let count = count.unwrap_or(width);
    let mut length = substring_declared_width(width, start, count) as i32;
    if let Expr::Literal(literal) = &operands[0] {
        if matches!(literal.form, LiteralForm::Text | LiteralForm::Hex) && length > 0 {
            let bytes = &literal.bytes;
            length = if output.collation == BINARY_COLLATION {
                let (first, end) = literal_substring_range(start, count, i64::try_from(bytes.len()).ok()?);
                end - first
            } else if context.utf8_connection && output.collation == context.connection_collation {
                let text = std::str::from_utf8(bytes).ok()?;
                let (first, end) = literal_substring_range(start, count, i64::try_from(text.chars().count()).ok()?);
                text.chars().skip(first).take(end - first).map(char::len_utf8).sum()
            } else {
                return None;
            }.try_into().ok()?;
        }
    }
    Some(ColumnType { scalar: Varchar, length, ..output })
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

fn literal_substring_range(start: i64, count: i64, char_count: i64) -> (usize, usize) {
    let first = if start >= 0 { start - 1 } else { char_count + start };
    if !(0..char_count).contains(&first) {
        (0, 0)
    } else {
        (first as usize, (first + count.min(char_count - first)) as usize)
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

fn string_cast_type(length: i32, collation: u16) -> (ScalarType, i32) {
    if collation == BINARY_COLLATION {
        return (ScalarType::Varchar, length);
    }
    match length {
        ..=512 => (ScalarType::Varchar, length),
        513..=16_383 => (ScalarType::Text, 16_383),
        16_384..=4_194_303 => (ScalarType::MediumText, 4_194_303),
        _ => (ScalarType::LongText, 134_217_727),
    }
}

fn inferred_string_cast_length(
    value: &Expr,
    collation: u16,
    context: BindingContext<'_>,
) -> Option<(i32, bool)> {
    use ScalarType::*;

    if crate::set::is_null_output(value) {
        return Some((0, false));
    }
    let ty = value.scalar_type()?.enum_set_labels();
    let literal_length = match value {
        Expr::Literal(literal) if literal.form == LiteralForm::Hex && literal.bytes.is_empty() => {
            return Some((-1, false));
        }
        Expr::Literal(literal) if matches!(ty.scalar, Varchar | HexString) => {
            let bytes = &literal.bytes;
            let size = if collation == BINARY_COLLATION {
                bytes.len()
            } else if context.utf8_connection
                && (collation == context.connection_collation || same_utf8mb4_charset(collation, UTF8MB4_BIN_COLLATION))
            {
                std::str::from_utf8(bytes).ok()?.trim_end_matches(' ').chars().count()
            } else {
                return None;
            };
            Some(size)
        }
        Expr::Literal(literal) if ty.scalar == CompactDecimal => {
            let number = sql_decimal::Decimal::from_sql_text(&literal.bytes).ok()?;
            Some(number.to_sql_text().len() + 1)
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
    let length = match ty.scalar {
        Integer(integer) => i32::from(ty.precision.max(crate::types::integer_display_precision(integer))),
        Float32 | UnsignedFloat32 => 12,
        Float64 | UnsignedFloat64 => 23,
        Decimal | UnsignedDecimal | CompactDecimal if ty.precision > 0 => {
            i32::from(ty.precision) + 1 + i32::from(ty.scale > 0)
        }
        Decimal | UnsignedDecimal | CompactDecimal => 11,
        DateTime | MysqlDateTime | Timestamp => 19 + i32::from(ty.scale.max(0)) + i32::from(ty.scale > 0),
        Time => 10 + i32::from(ty.scale.max(0)) + i32::from(ty.scale > 0),
        Date | MysqlDate => 10,
        Year => 4,
        Bit => (i32::from(if ty.scale > 0 { ty.scale } else { 64 }) + 7) / 8,
        Varchar | Character | TinyText | Text | MediumText | LongText | Json | HexString => {
            return Some((ty.length, ty.length_in_characters));
        }
        Untyped | Enum | Set | DenseVector(_) | SparseVector | Array { .. } | Map { .. } => return None,
    };
    Some((length, false))
}

fn integer_cast_metadata(value: &Expr) -> Option<(i16, bool)> {
    if crate::set::is_null_output(value) {
        return Some((0, true));
    }
    let ty = value.scalar_type()?;
    let length = match ty.scalar {
        ScalarType::Integer(integer) => {
            let default = crate::types::integer_display_precision(integer);
            if matches!(value, Expr::SignedInteger { .. } | Expr::UnsignedInteger { .. } | Expr::Boolean(_))
                && ty.precision > 0
            {
                i32::from(ty.precision)
            } else {
                i32::from(ty.precision.max(default))
            }
        }
        ScalarType::Character | ScalarType::Varchar | ScalarType::HexString | ScalarType::Enum | ScalarType::Set => ty.length,
        ScalarType::Decimal | ScalarType::UnsignedDecimal | ScalarType::CompactDecimal
            if ty.precision > 0 && ty.scale >= 0 =>
        {
            let sign = !matches!(value, Expr::Literal(_)) || ty.scalar != ScalarType::UnsignedDecimal;
            i32::from(ty.precision) + i32::from(ty.scale > 0) + i32::from(sign)
        }
        _ => return None,
    };
    Some((i16::try_from(length.min(21)).ok()?, ty.nullable))
}

pub(crate) fn text_literal(text: Cow<'_, [u8]>, collation: u16, utf8: bool, form: LiteralForm) -> Option<Expr> {
    let length = if text.is_ascii() || collation == BINARY_COLLATION {
        text.len()
    } else if utf8 {
        std::str::from_utf8(&text).ok()?.chars().count()
    } else {
        return None;
    };
    text_literal_with_length(text, collation, form, length)
}

fn text_literal_with_length(text: Cow<'_, [u8]>, collation: u16, form: LiteralForm, length: usize) -> Option<Expr> {
    i32::try_from(text.len()).ok()?;
    Some(Expr::Literal(Box::new(crate::Literal {
        bytes: text.into_owned().into_boxed_slice(),
        form,
        ty: ColumnType {
            scalar: ScalarType::Varchar,
            nullable: false,
            precision: -1,
            scale: -1,
            length: i32::try_from(length).ok()?,
            length_in_characters: true,
            collation,
        },
    })))
}

fn decimal_literal(text: &[u8], context: BindingContext<'_>) -> Option<Expr> {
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
        ty: ColumnType {
            scalar: if context.decimal_literals {
                ScalarType::CompactDecimal
            } else {
                ScalarType::Decimal
            },
            nullable: false,
            precision: precision.max(1) as i16,
            scale: fraction.len() as i16,
            length: i32::try_from(text.len()).ok()?,
            length_in_characters: false,
            collation: BINARY_COLLATION,
        },
    })))
}

pub(crate) fn numeric_literal(
    kind: LiteralKind,
    integer: u64,
    text: &[u8],
    context: BindingContext<'_>,
    arithmetic_precision: bool,
) -> Option<Expr> {
    if kind == LiteralKind::Decimal || (kind == LiteralKind::Unsigned && context.catalog_types) {
        return decimal_literal(text, context);
    }
    let length = i16::try_from(text.len()).ok()?;
    if kind == LiteralKind::Float {
        return Some(Expr::Literal(Box::new(crate::Literal {
            form: LiteralForm::Double,
            bytes: text.into(),
            ty: ColumnType {
                scalar: ScalarType::Float64,
                nullable: false,
                precision: -1,
                scale: -1,
                length: i32::from(length),
                length_in_characters: false,
                collation: BINARY_COLLATION,
            },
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
