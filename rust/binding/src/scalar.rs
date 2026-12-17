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

use std::borrow::Cow;

use ::sql_types::{IntegerWidth, Oid, SqlType};
use charset::TextCollation;
use parser::{BinaryOperator, LiteralKind, Node, NodeKind};

use crate::case::CaseInput;
use crate::grouping::bind_column_reference;
use crate::namespace::{
    bind_catalog_column, bind_column, bind_outer_column, bind_subquery, FulltextMatches, LookupError,
    Namespace,
};
use crate::predicate::PredicateInput;
use crate::tail::{catalog_output_column, OutputReference};
use crate::types;
use crate::{
    ordinary_column_path, BindingContext, BoundParameter, ColumnScope, Expr, LiteralForm,
    ParameterLookup,
};

pub(crate) const MAX_EXPRESSION_DEPTH: usize = 64;

pub(crate) enum OperandInput<'sql> {
    Column(&'sql [Node]),
    InsertedColumn(&'sql [Node]),
    Constant(Expr),
    Parameter(usize),
    ViewVariable,
    BinaryOperator {
        schema: Option<&'sql str>,
        symbol: &'sql str,
        operands: Box<[Self; 2]>,
    },
    UnaryOperator(&'static str, Box<Self>),
    ConvertCharset {
        value: Box<Self>,
        charset: &'sql [u8],
    },
    Field(Box<Self>, &'sql str),
    Record(Box<[Self]>),
    Temporal(crate::TemporalKind, &'sql [u8]),
    StatementTimestamp { utc: bool, with_zone: bool, precision: sql_types::FractionalSecondsPrecision },
    Array(query::Function, Box<[Self]>),
    ArrayComparison(&'sql str, bool, Box<[Self]>),
    ArraySubquery(Box<Self>),
    MinMax(bool, Box<[Self]>),
    Coalesce(Box<[Self]>),
    NullIf(Box<[Self]>),
    MatchAgainst(parser::FulltextMode, &'sql [Node], Box<Self>),
    ElasticMatch {
        columns: &'sql [Node],
        search: Box<Self>,
        options: Box<Self>,
    },
    MatchScore,
    NamedCast(Box<Self>, Option<&'sql str>, &'sql str, &'sql [Node]),
    Call(Box<crate::function::CallInput<'sql>>),
    Collate {
        value: Box<Self>,
        name: &'sql [u8],offset:usize,
    },
    Case(Box<CaseInput<'sql>>),
    Predicate(Box<PredicateInput<'sql>>),
    Row(Vec<Self>),
    Subquery(&'sql Node),
}

impl<'sql> OperandInput<'sql> {
    pub(crate) fn read(node: &'sql Node, context: BindingContext<'_>) -> Option<Self> {
        Self::read_operand(node, context, 0)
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
        Self::read_operand(node, context, depth)
    }

    pub(crate) fn read_membership_operand(
        node: &'sql Node,
        context: BindingContext<'_>,
        depth: usize,
    ) -> Option<Self> {
        if let Some(row) = node.row_expression() {
            let items = row
                .iter()
                .map(|item| Self::read_operand(item, context, depth))
                .collect::<Option<Vec<_>>>()?;
            Some(Self::Row(items))
        } else {
            Self::read_operand(node, context, depth)
        }
    }

    pub(crate) fn read_operand(
        node: &'sql Node,
        context: BindingContext<'_>,
        depth: usize,
    ) -> Option<Self> {
        if context.view_definition
            && ((!context.catalog_types && node.kind() == NodeKind::Parameter)
                || matches!(node.kind(), NodeKind::GetUserVariable | NodeKind::SystemVariable))
        {
            return Some(Self::ViewVariable);
        }
        if context.catalog_types {
            if depth >= MAX_EXPRESSION_DEPTH {
                return None;
            }
            let read = |arg| Self::read_operand(arg, context, depth + 1);
            if let Some(elements) = node.array_constructor_elements() {
                return Some(Self::Array(
                    query::Function::ArrayConstructor,
                    elements.iter().map(read).collect::<Option<_>>()?,
                ));
            }
            if let Some((op, all, [value, array])) = node.array_comparison() {
                return Some(Self::ArrayComparison(op, all, Box::new([read(value)?, read(array)?])));
            }
            if let Some([value, array]) = node.array_membership_operands() {
                return Some(Self::Array(
                    query::Function::ArrayMember,
                    Box::new([read(array)?, read(value)?]),
                ));
            }
            if let Some((name, [array, key])) = node.unqualified_function() {
                if name.eq_ignore_ascii_case("element_at") {
                    return Some(Self::Array(
                        query::Function::ArrayElement,
                        Box::new([read(array)?, read(key)?]),
                    ));
                }
            }
            if let Some([input]) = node.array_literal_elements() {
                return Some(Self::ArraySubquery(Box::new(read(input)?)));
            }
        }
        if let Some((utc, precision)) =
            node.timestamp_with_default_precision(if context.catalog_types { 6 } else { 0 })
        {
            context.temporal_converter?;
            let with_zone = context.catalog_types && !utc && !node.is_local_timestamp();
            return Some(Self::StatementTimestamp {
                utc,
                with_zone,
                precision: sql_types::FractionalSecondsPrecision::new(precision)?,
            });
        }
        if context.allow_inserted_values {
            if let Some(column) = node.inserted_value_column() {
                return ordinary_column_path(column, false)
                    .or_else(|| context.unicode_column_names.then(|| crate::unicode_column_path(column, false)).flatten())
                    .map(Self::InsertedColumn);
            }
        }
        // The character set after USING is an identifier.
        if let Some((value, charset)) = node.convert_charset() {
            if depth >= MAX_EXPRESSION_DEPTH {
                return None;
            }
            let value = Self::read_operand(value, context, depth + 1)?;
            return Some(Self::ConvertCharset { value: Box::new(value), charset });
        }
        if let Some(call) = node.function_syntax() {
            return crate::function::CallInput::read(call, context, depth);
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
            if matches!(
                literal.kind,
                LiteralKind::Date | LiteralKind::Time | LiteralKind::Timestamp
            ) {
                context.temporal_converter?;
                return Some(Self::Temporal(match literal.kind{LiteralKind::Date=>crate::TemporalKind::Date,LiteralKind::Timestamp=>crate::TemporalKind::DateTime,_=>return None},literal.text));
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
                    "" => context.connection_collation,
                    name => charset::CharacterSet::from_sql_name(name.as_bytes())?.default_collation(),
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
                        return_type: SqlType::varbinary(bytes.len().try_into().ok()?),
                        bytes: bytes.into_boxed_slice(),
                    },
                ))));
            }
            return numeric_literal(literal.kind, literal.integer, literal.text).map(Self::Constant);
        }
        if context.catalog_types && node.kind() == NodeKind::CurrentUser {
            return Some(Self::Call(Box::new(crate::function::CallInput::keyword("current_user"))));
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
                        return Some(Self::Call(Box::new(crate::function::CallInput::keyword(function))));
                    }
                }
            }
            return Some(Self::Column(path));
        }
        if let Some(query) = node.scalar_query() {
            return Some(Self::Subquery(query));
        }
        if depth >= MAX_EXPRESSION_DEPTH {
            return None;
        }
        if let Some((symbol, operand)) = node.numeric_prefix() {
            let operand = Self::read_operand(operand, context, depth + 1)?;
            if let ("-", Self::Constant(value)) = (symbol, &operand) {
                if let Some(negative) = negative_literal(value) {
                    return Some(Self::Constant(negative));
                }
            }
            return Some(Self::UnaryOperator(symbol, Box::new(operand)));
        }
        if let Some((mode, columns, search)) = node.match_against() {
            use parser::FulltextMode;
            if !matches!(mode, FulltextMode::Natural | FulltextMode::Boolean | FulltextMode::Phrase) {
                return None;
            }
            let search = Self::read_operand(search, context, depth + 1)?;
            return search.is_constant().then(|| Self::MatchAgainst(mode, columns, Box::new(search)));
        }
        if let Some((columns, search, options)) = node.elastic_match() {
            let search = Self::read_operand(search, context, depth + 1)?;
            let options = Self::read_operand(options, context, depth + 1)?;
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
        if let Some((function, name, arguments)) = node.scalar_function().filter(|(function, _, _)| {
            !context.catalog_types || !matches!(function,
                ScalarFunction::Power | ScalarFunction::StringEdit(
                    StringEditFunction::Left | StringEditFunction::Right
                    | StringEditFunction::Repeat | StringEditFunction::LeftPad | StringEditFunction::RightPad))
        }) {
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
            let value = Self::read_operand(value, context, depth + 1)?;
            return Some(Self::Collate { value: Box::new(value), name, offset: node.collation_offset()? });
        }
        if context.catalog_types {
            if let Some((input, name)) = node.record_field() {
                return Some(Self::Field(
                    Box::new(Self::read_operand(input, context, depth + 1)?),
                    name,
                ));
            }
            if let Some(values) = node.record_values() {
                return Some(Self::Record(
                    values
                        .iter()
                        .map(|v| Self::read_operand(v, context, depth + 1))
                        .collect::<Option<_>>()?,
                ));
            }
        }
        if let Some((value, schema, name, params)) = node.named_cast() {
            let operand = Self::read_operand(value, context, depth + 1)?;
            return Some(Self::NamedCast(Box::new(operand), schema, name, params));
        }
        if let Some(case) = CaseInput::read(node, context, depth) {
            return Some(Self::Case(Box::new(case)));
        }
        let (schema, symbol, left, right) = if let Some((schema, symbol, args)) = node.qualified_operator() {
            let [left, right] = args else { return None };
            (Some(schema), symbol, left, right)
        } else {
            if let Some(predicate) = PredicateInput::read(node, context, depth) {
                return Some(Self::Predicate(Box::new(predicate)));
            }
            let (operator, left, right) = node.binary_expression()?;
            let symbol = match operator {
                BinaryOperator::Add => "+",
                BinaryOperator::Subtract => "-",
                BinaryOperator::Multiply => "*",
                BinaryOperator::Divide => "/",
                BinaryOperator::Modulo => "%",
                BinaryOperator::Concat => "||",
                _ => return None,
            };
            let operands = args.iter().map(|a| {
                let value = a.named_argument().map_or(a, |(_, value)| value);
                Self::read_nested(value, context, false, depth+1)
            }).collect::<Option<Box<[_]>>>()?;
            return Some(Self::Call(schema, name, operands, args));
        }
        if let Some(predicate) = PredicateInput::read(node, context, depth) {
            return Some(Self::Predicate(Box::new(predicate)));
        }
        let (operator, left, right) = node.binary_expression()?;
        if operator == BinaryOperator::Concat {
            let left = Self::read_nested(left, context, false, depth + 1)?;
            let right = Self::read_nested(right, context, false, depth + 1)?;
            return Some(Self::Concat(crate::ConcatSyntax::Operator, Box::new([left, right])));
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
            Self::Constant(_) | Self::Parameter(_) => true,
            Self::BinaryOperator { schema: None, symbol, operands } if *symbol != "||" => {
                operands.iter().all(Self::is_constant)
            }
            Self::UnaryOperator(_, operand) | Self::Collate { value: operand, .. } => operand.is_constant(),
            _ => false,
        }
    }

    pub(crate) fn references_column(&self) -> bool {
        match self {
            Self::Column(_) | Self::InsertedColumn(_) | Self::MatchAgainst(..)
            | Self::ElasticMatch { .. } | Self::MatchScore => true,
            Self::BinaryOperator { operands, .. } => operands.iter().any(Self::references_column),
            Self::ArrayComparison(_, _, operands) | Self::Array(_, operands) | Self::MinMax(_, operands)
            | Self::Coalesce(operands) | Self::NullIf(operands) => operands.iter().any(Self::references_column),
            Self::Record(values) => values.iter().any(Self::references_column),
            Self::StatementTimestamp { .. } | Self::Temporal(..) => false,
            Self::ArraySubquery(value) | Self::Field(value, _) | Self::NamedCast(value, ..) | Self::UnaryOperator(_, value) | Self::ConvertCharset { value, .. }
            | Self::Collate { value, .. } => value.references_column(),
            Self::Case(case) => case.references_column(),
            Self::Call(call) => call.references_column(),
            Self::Predicate(predicate) => predicate.references_column(),
            Self::Row(items) => items.iter().any(Self::references_column),
            Self::Constant(_) | Self::Parameter(_) | Self::ViewVariable | Self::Subquery(_) => false,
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
            Self::Temporal(kind,bytes)=>{
                let converter=context.temporal_converter.ok_or_else(sql_error::unsupported)?;
                let Ok(crate::TemporalValue::Valid{value,scale})=converter.convert(*kind,bytes) else{
                    return Err(sql_error::Diagnostic::error(sql_error::SqlState::DATETIME_FIELD_OVERFLOW,"date/time field value out of range").into())
                };
                let ty=if *kind==crate::TemporalKind::Date{sql_types::Oid::DATE.sql_type()}else{sql_types::SqlType::from_catalog(sql_types::Oid::TIMESTAMP,i32::from(scale),sql_types::Oid::INVALID).ok_or_else(sql_error::unsupported)?};
                Expr::Literal(Box::new(query::Literal{bytes:value.to_le_bytes().into(),return_type:ty,form:query::LiteralForm::Temporal}))
            }
            Self::StatementTimestamp{utc,with_zone,precision}=>Expr::StatementTimestamp{utc:*utc,with_zone:*with_zone,precision:*precision},
            Self::Parameter(index) => {
                let index = *index;
                let parameter = match parameters.parameter(index) {
                    ParameterLookup::Prepare(sql_type) => BoundParameter::Prepare { index, sql_type },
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
            Self::Field(value, name) => {
                let Some(value) = value.bind(scope, context, location, parameters)? else {
                    return Ok(None);
                };
                let ty = value.sql_type().ok_or_else(sql_error::unsupported)?;
                if ty.builtin().is_some() {
                    return Err(sql_error::unsupported());
                }
                let fields = parameters
                    .builtins()
                    .ok_or_else(sql_error::unsupported)?
                    .composite_fields(ty.oid())?;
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
            Self::ArraySubquery(input) => {
                let Some(mut expr) = input.bind(scope, context, location, parameters)? else { return Ok(None) };
                let Expr::Subquery { kind, return_type, .. } = &mut expr else { return Err(sql_error::unsupported()) };
                let element = return_type.as_ref().ok_or_else(sql_error::unsupported)?.oid();
                let array = element.array_type()
                    .or_else(|| (element.category() == "S").then_some(sql_types::Oid::TEXT_ARRAY))
                    .ok_or_else(sql_error::unsupported)?;
                *kind = query::SubqueryKind::Array;
                *return_type = Some(array.sql_type());
                return Ok(Some(expr));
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
                    sql_types::postgres::Oid::TEXT.sql_type(),
                )
                .map(Some);
            }
            Self::NamedCast(value, schema, name, modifiers) => {
                let Some(catalog) = parameters.builtins() else { return Ok(None) };
                // An explicit target supplies the element type before unknown
                // literals and parameters default to text, even for ARRAY[].
                if let (Self::Array(query::Function::ArrayConstructor, items), []) =
                    (&**value, modifiers.as_ref())
                {
                    let oid = crate::overload::cast_type_oid(catalog, *schema, name)?;
                    if let Some(element) = oid.as_builtin().and_then(|ty| ty.array_element()) {
                        use sql_types::postgres::routines::Coercion;
                        let mut operands = Vec::with_capacity(items.len());
                        for item in items.iter() {
                            let Some(expr) = item.bind(scope, context, location, parameters)? else {
                                return Ok(None);
                            };
                            operands.push(crate::overload::coerce(
                                catalog, expr, element.sql_type(), Coercion::Explicit,
                            )?);
                        }
                        return Ok(Some(Expr::Call {
                            function: query::Function::ArrayConstructor,
                            operands: operands.into(),
                            return_type: oid.sql_type(),
                            nullable: false,
                            sql: None,
                        }));
                    }
                }
                let Some(value) = value.bind(scope, context, location, parameters)? else { return Ok(None) };
                return crate::overload::explicit(catalog, value, *schema, name, modifiers).map(Some);
            }
            Self::BinaryOperator { schema, symbol, operands } => {
                let [left, right] = &**operands;
                let Some(left) = left.bind(scope, context, location, parameters)? else {
                    return Ok(None);
                };
                let Some(right) = right.bind(scope, context, location, parameters)? else {
                    return Ok(None);
                };
                let Some(catalog) = parameters.builtins() else { return Ok(None) };
                crate::overload::qualified_operator(catalog, *schema, symbol, left, right)?
            }
            Self::UnaryOperator(symbol, value) => {
                let Some(value) = value.bind(scope, context, location, parameters)? else {
                    return Ok(None);
                };
                let Some(catalog) = parameters.builtins() else { return Ok(None) };
                crate::overload::unary_operator(catalog, symbol, value)?
            }
            Self::ConvertCharset { value, charset } => {
                let Some(mut value) = value.bind(scope, context, location, parameters)? else {
                    return Ok(None);
                };
                let Some(collation) = parameters.charset_collation(charset) else {
                    return Ok(None);
                };
                crate::type_rules::bind_string_parameter(&mut value, context.connection_collation);
                let Some(width) = encoding_input_width(&value) else {
                    return Ok(None);
                };
                Expr::ConvertCharset {
                    value: Box::new(value),
                    return_type: SqlType::varchar(width, collation),
                }
            }
            Self::ArrayComparison(_, _, operands) | Self::Array(_, operands) | Self::MinMax(_, operands)
            | Self::Coalesce(operands) | Self::NullIf(operands) => {
                let Some(catalog) = parameters.builtins() else { return Ok(None) };
                let mut values = Vec::with_capacity(operands.len());
                for operand in operands {
                    let Some(value) = operand.bind(scope, context, location, parameters)? else {
                        return Ok(None);
                    };
                    values.push(value);
                }
                if let Some(catalog) = parameters.builtins() {
                    match self {
                        Self::Coalesce(_) => {
                            let ty = crate::overload::common(catalog, &mut values, "COALESCE")?;
                            return Ok(Some(Expr::Coalesce { operands: values.into(), return_type: Some(ty.sql_type), nullable: ty.nullable, display_width: catalog_types::ColumnWidth::Default }));
                        }
                        Self::NullIf(_, _) => {
                            return crate::overload::null_if(catalog, values).map(Some);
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
                                if let (Some(l),Some(r)) = (left.sql_type(),right.sql_type()) {
                                    if let Some(def) = catalog.operator_function((!schema.is_empty()).then_some(*schema),symbol,l.oid(),r.oid())? {
                                        let result = def.result.clone();
                                        return Ok(Some(query::Expr::Call {
                                            function: query::Function::Sql(def.oid),return_type:result,
                                            operands: values.into_boxed_slice(),
                                            nullable:true, sql: Some(def),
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
                        Self::Array(query::Function::ArrayConstructor, _) => {
                            if values.is_empty() {
                                return Err(sql_error::Diagnostic::error(sql_error::SqlState::INDETERMINATE_DATATYPE,
                                    "cannot determine type of empty array").into());
                            }
                            let ty = crate::overload::common(catalog, &mut values, "ARRAY")?;
                            let array = ty.sql_type.oid().array_type().ok_or_else(sql_error::unsupported)?;
                            return Ok(Some(Expr::Call {
                                function: query::Function::ArrayConstructor,
                                operands: values.into(),
                                return_type: array.sql_type(),
                                nullable: false,
                                sql: None,
                            }));
                        }
                        Self::ArrayComparison(op, all, _) => {
                            return crate::overload::array_comparison(catalog, op, *all, values).map(Some);
                        }
                        Self::Array(function, _) => {
                            if matches!(function, query::Function::ArrayMember) {
                                let (array, left) = values.split_at_mut(1);
                                crate::overload::infer_array_member(catalog, &mut array[0], &mut left[0])?;
                            }
                            let element = values[0].sql_type().and_then(|ty| ty.oid().array_element())
                                .ok_or_else(sql_error::unsupported)?;
                            let result = if matches!(function, query::Function::ArrayMember) {
                                sql_types::Oid::BOOL
                            } else {
                                element
                            };
                            return crate::overload::call(*function, values, result.sql_type()).map(Some);
                        }
                        Self::Call(schema, name, _, args) => {
                            let mut value = crate::overload::bind_at(catalog, *schema,
                                sql_types::postgres::routines::CallName::Function(name), values, args)?;
                            crate::overload::bind_json_rows(scope.tables, catalog, &mut value)?;
                            return Ok(Some(value));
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
                        | Self::StringEdit(StringEditFunction::Substring | StringEditFunction::Replace, name, _)
                        | Self::CaseConversion(_, name, _) | Self::StringLength(_, name, _) => {
                            return crate::overload::function(catalog, name, values).map(Some);
                        }
                        _ => {}
                    }
                }
                if matches!(self, Self::Call(..) | Self::QualifiedOperator(..)) { return Ok(None) }
                match self {
                    Self::MinMax(greatest, _) => return crate::overload::min_max(catalog, *greatest, values).map(Some),
                    Self::Array(query::Function::ArrayConstructor, _) => {
                        return crate::overload::array_constructor(catalog, values).map(Some);
                    }
                    Self::ArrayComparison(op, all, _) => {
                        return crate::overload::array_comparison(catalog, op, *all, values).map(Some);
                    }
                    Self::Array(function, _) => {
                        let element = values[0].sql_type().and_then(|ty| ty.oid().array_element())
                            .ok_or_else(sql_error::unsupported)?;
                        let result = if matches!(function, query::Function::ArrayMember) {
                            sql_types::Oid::BOOL
                        } else {
                            element
                        };
                        return crate::overload::call(*function, values, result.sql_type()).map(Some);
                    }
                    _ => {}
                }
                if matches!(self, Self::NullIf(_)) {
                    return crate::overload::null_if(catalog, values).map(Some);
                }
                let ty = crate::overload::common(catalog, &mut values, "COALESCE")?;
                Expr::Coalesce {
                    operands: values.into(),
                    return_type: ty.sql_type,
                    nullable: ty.nullable,
                }
            }
            Self::Call(call) => return call.bind(scope, context, location, parameters),
            Self::Case(case) => return case.bind(scope, context, location, parameters),
            Self::Collate { value, name, offset } => {
                let Some(value) = value.bind(scope, context, location, parameters)? else { return Ok(None) };
                if let Some(catalog) = parameters.builtins() {
                    return crate::overload::collate(catalog, value, name, *offset).map(Some);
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
                        let Some(width) = encoding_input_width(&value) else {
                            return Ok(None);
                        };
                        width
                    } else if input.text_collation().is_some_and(|r| r.charset() == collation.charset()) {
                        let Ok(width) = u32::try_from(value.length()) else {
                            return Ok(None);
                        };
                        width
                    } else {
                        return Ok(None);
                    }
                };
                Expr::Collate {
                    value: Box::new(value),
                    target: SqlType::varchar(length, collation),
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
    fn uses_query_scope(&self, scope: &Namespace<'_, '_>, allow_subqueries: bool) -> bool;
    fn has_aggregate(&self, scope: &Namespace<'_, '_>) -> bool;
    fn has_window(&self, scope: &Namespace<'_, '_>) -> bool;
}

impl ExpressionScope for Expr {
    fn uses_query_scope(&self, scope: &Namespace<'_, '_>, allow_subqueries: bool) -> bool {
        match scope.target(self) {
            Self::OuterColumn { .. } | Self::OuterOutput { .. } | Self::Quantified { .. } => true,
            Self::Subquery { .. } => !allow_subqueries,
            Self::DefaultColumn(column) => column.uses_query_scope(scope, allow_subqueries),
            Self::Arithmetic(operation) => operation.left.uses_query_scope(scope, allow_subqueries) || operation.right.uses_query_scope(scope, allow_subqueries),
            Self::Case(case) => case.expressions().any(|value| value.uses_query_scope(scope, allow_subqueries)),
            Self::Bitwise { operands, .. }
            | Self::Numeric { operands, .. } | Self::Round { operands, .. }
            | Self::Truncate { operands, .. } | Self::Power { operands, .. }
            | Self::Logarithm { operands, .. } | Self::IfNull { operands, .. } | Self::Concat { operands, .. } | Self::Call { operands, .. } | Self::CaseConversion { operands, .. } | Self::StringLength { operands, .. } | Self::StringInteger { operands, .. } | Self::Trim { operands, .. } | Self::StringEdit { operands, .. }
            | Self::JsonDocument { operands, .. }
            | Self::Coalesce { operands, .. } | Self::NullIf { operands, .. } =>
                operands.iter().any(|value| value.uses_query_scope(scope, allow_subqueries)),
            Self::Negate(value) | Self::Cast { value, .. } | Self::Collate { value, .. } => value.uses_query_scope(scope, allow_subqueries),
            Self::Window(window) => window.expressions().any(|value| value.uses_query_scope(scope, allow_subqueries)),
            Self::Predicate(test) => test.any_operand(|expr| expr.uses_query_scope(scope, allow_subqueries)),
            Self::Row(items) => items.iter().any(|expr| expr.uses_query_scope(scope, allow_subqueries)),
            _ => false,
        }
    }

    fn has_aggregate(&self, scope: &Namespace<'_, '_>) -> bool {
        match scope.target(self) {
            Self::Aggregate(_) => true,
            expr => expr.any_child(|child| child.has_aggregate(scope)),
        }
    }

    fn has_window(&self, scope: &Namespace<'_, '_>) -> bool {
        match scope.target(self) {
            Self::Window(_) => true,
            expr => expr.any_child(|child| child.has_window(scope)),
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

/// Width after converting the input to its SQL display representation.
fn encoding_input_width(input: &Expr) -> Option<u32> {
    if crate::set::is_null_output(input) {
        return Some(0);
    }
    let declaration = input.operand_type()?;
    let length = match input {
        Expr::SignedInteger { value, .. } => {
            i32::from(types::integer_display_precision(IntegerWidth::I64)) + i32::from(*value < 0)
        }
        Expr::Parameter(BoundParameter::Prepare { .. })
            if declaration.is_varchar() || declaration.is_varbinary() => i32::from(u16::MAX),
        Expr::Column(_) | Expr::OuterColumn { .. } if declaration.is_f32() => 12,
        Expr::Column(_) | Expr::OuterColumn { .. } if declaration.is_f64() => 23,
        _ if declaration.is_char() || declaration.is_varchar()
            || declaration.is_varbinary() || declaration.lob_size().is_some() => input.length(),
        _ if let Some(integer) = declaration.integer_width() => {
            let precision = input.precision();
            i32::from(if precision < 0 { types::integer_display_precision(integer) } else { precision })
        }
        _ if declaration.is_decimal() && input.precision() >= 0 && declaration.scale() >= 0 => {
            i32::from(input.precision()) + i32::from(declaration.scale() > 0) + 1
        }
        _ => return None,
    };
    length.try_into().ok()
}

pub(crate) fn text_literal(text: Cow<'_, [u8]>, collation: TextCollation, form: LiteralForm) -> Option<Expr> {
    let length = collation.charset().char_count(&text).ok()?;
    i32::try_from(text.len()).ok()?;
    Some(Expr::Literal(Box::new(crate::Literal {
        bytes: text.into_owned().into_boxed_slice(),
        form,
        return_type: SqlType::varchar(length.try_into().ok()?, collation),
    })))
}

// PostgreSQL folds minus into an immediately adjacent numeric constant before
// choosing int4, int8 or numeric. A cast or unary plus ends that literal.
fn negative_literal(value: &Expr) -> Option<Expr> {
    Some(match *value {
        Expr::SignedInteger { value, length, precision } => match value.checked_neg() {
            Some(value) => Expr::SignedInteger { value, length, precision },
            None => Expr::UnsignedInteger { value: value.unsigned_abs(), length, precision },
        },
        Expr::UnsignedInteger { value, length, precision } if value == i64::MIN.unsigned_abs() => {
            Expr::SignedInteger { value: i64::MIN, length, precision }
        }
        Expr::UnsignedInteger { value, .. } => return decimal_literal(format!("-{value}").as_bytes()),
        Expr::Literal(ref literal) if matches!(literal.form, LiteralForm::Decimal | LiteralForm::Double) => {
            let bytes = match literal.bytes.strip_prefix(b"-") {
                Some(digits) => digits.into(),
                None => [b"-".as_slice(), &literal.bytes].concat().into_boxed_slice(),
            };
            Expr::Literal(Box::new(crate::Literal {
                bytes, form: literal.form, return_type: literal.return_type.clone(),
            }))
        }
        _ => return None,
    })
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
        return_type: SqlType::decimal(precision.max(1) as u8, fraction.len() as u8).ok()?,
    })))
}

fn numeric_literal(kind: LiteralKind, integer: u64, text: &[u8]) -> Option<Expr> {
    if kind == LiteralKind::Decimal {
        return decimal_literal(text);
    }
    let length = i16::try_from(text.len()).ok()?;
    if kind == LiteralKind::Float {
        return Some(Expr::Literal(Box::new(crate::Literal {
            form: LiteralForm::Double,
            bytes: text.into(),
            return_type: Oid::FLOAT8.sql_type(),
        })));
    }
    match kind {
        LiteralKind::Integer => Some(Expr::SignedInteger {
            value: integer as i64,
            length,
            precision: length,
        }),
        LiteralKind::Unsigned => Some(Expr::UnsignedInteger {
            value: integer,
            length,
            precision: length,
        }),
        _ => None,
    }
}
