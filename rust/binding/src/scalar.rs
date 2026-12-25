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
    WholeRow(&'sql [Node]),
    Constant(Expr),
    NumericOverflow(usize),
    BitString(&'sql [u8], bool, usize),
    Parameter(usize),
    ParameterCandidate { path: &'sql [Node], index: usize, mode: parser::NameConflict<'sql> },
    ViewVariable,
    BinaryOperator {
        schema: Option<&'sql str>,
        symbol: &'sql str,
        offset: Option<usize>,
        positions: [usize; 2],
        operands: Box<[Self; 2]>,
    },
    UnaryOperator(&'static str, Box<Self>),
    ConvertCharset {
        value: Box<Self>,
        charset: &'sql [u8],
    },
    Field(Box<Self>, &'sql str, usize),
    Record(Box<[Self]>),
    Temporal(crate::TemporalKind, &'sql [u8]),
    StatementTimestamp { keyword: bool, explicit_precision: bool, utc: bool, with_zone: bool, precision: sql_types::FractionalSecondsPrecision },
    Array(query::Function, usize, Box<[Self]>),
    Subscript(&'sql Node, &'sql [Node], Box<[Self]>),
    ArrayComparison(&'sql str, bool, usize, Box<[Self]>),
    ArraySubquery(Box<Self>),
    MinMax(bool, Box<[Self]>),
    Coalesce(Box<[Self]>, &'sql [Node]),
    NullIf(Box<[Self]>),
    MatchAgainst(parser::FulltextMode, &'sql [Node], Box<Self>),
    ElasticMatch {
        columns: &'sql [Node],
        search: Box<Self>,
        options: Box<Self>,
    },
    MatchScore,
    NamedCast(Box<Self>, Option<&'sql str>, &'sql str, &'sql [Node], usize, Option<usize>, Option<usize>),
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

    /// Membership checks compare each input field against a subquery column.
    /// Other contexts treat a ROW constructor as one record value.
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
            if let Some((base, axes)) = node.array_subscripts() {
                let mut values = vec![read(base)?];
                for axis in axes {
                    if let Some((lo, hi)) = axis.slice_bounds() {
                        for bound in lo.into_iter().chain(hi) { values.push(read(bound)?); }
                    } else {
                        values.push(read(axis)?);
                    }
                }
                return Some(Self::Subscript(base, axes, values.into_boxed_slice()));
            }
            if let Some((elements, absent, result)) = node.json_array() {
                let returning = match result {
                    Some("json") => Oid::JSON,
                    Some("jsonb") => Oid::JSONB,
                    Some("text") => Oid::TEXT,
                    Some("bytea") => Oid::BYTEA,
                    None => Oid::INVALID,
                    _ => return None,
                };
                return Some(Self::Array(
                    query::Function::JsonArray { absent, returning }, crate::boolean::offset(node),
                    elements.iter().map(read).collect::<Option<_>>()?,
                ));
            }
            if let Some(elements) = node.array_constructor_elements() {
                return Some(Self::Array(
                    query::Function::ArrayConstructor, crate::boolean::offset(node),
                    elements.iter().map(read).collect::<Option<_>>()?,
                ));
            }
            if let Some((op, all, pos, [value, array])) = node.array_comparison() {
                return Some(Self::ArrayComparison(op, all, pos, Box::new([read(value)?, read(array)?])));
            }
            if let Some([value, array]) = node.array_membership_operands() {
                return Some(Self::Array(
                    query::Function::ArrayMember, crate::boolean::offset(node),
                    Box::new([read(array)?, read(value)?]),
                ));
            }
            if let Some((name, args)) = node.unqualified_function() {
                if name.eq_ignore_ascii_case("element_at") && args.len() >= 2 {
                    return Some(Self::Array(
                        query::Function::ArrayElement, crate::boolean::offset(node),
                        args.iter().map(read).collect::<Option<_>>()?,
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
                keyword: !node.is_now_call(),
                explicit_precision: node.timestamp_with_default_precision(7).is_some_and(|(_, p)| p != 7),
                utc,
                with_zone,
                precision: sql_types::FractionalSecondsPrecision::new(precision)?,
            });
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
            return crate::function::CallInput::read(call, crate::boolean::offset(node), context, depth);
        }

        if let Some((index, path, mode)) = node.external_parameter() {
            return Some(Self::ParameterCandidate { path, index, mode });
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
            if context.catalog_types && literal.postgres_bit_string {
                return Some(Self::BitString(literal.text,
                    literal.binary_notation == parser::BinaryNotation::Hex, node.span().start));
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
            if context.catalog_types && literal.kind == LiteralKind::Decimal {
                return decimal_literal(literal.text, true).map(Self::Constant);
            }
            if context.catalog_types && literal.kind == LiteralKind::Float {
                let text = match expand_exponent(literal.text) {
                    Ok(text) => text,
                    Err(()) => return Some(Self::NumericOverflow(node.span().start)),
                };
                return decimal_literal(&text, true).map(Self::Constant);
            }
            return numeric_literal(literal.kind, literal.integer, literal.text).map(Self::Constant);
        }
        if context.catalog_types && node.kind() == NodeKind::CurrentUser {
            return Some(Self::Call(Box::new(crate::function::CallInput::keyword("current_user"))));
        }
        if context.catalog_types && depth > 0 {
            if let Some(path) = node.wildcard_path().filter(|p| p.len() == 1) {
                return Some(Self::WholeRow(path));
            }
        }
        if let Some(path) = (if context.catalog_types {
            node.column_path().filter(|path| (1..=3).contains(&path.len()))
        } else { ordinary_column_path(node, context.hidden_rowid_visible) })
            .or_else(|| context.unicode_column_names.then(|| crate::unicode_column_path(node, context.hidden_rowid_visible)).flatten())
        {
            if let [name] = path {
                if context.catalog_types && !parser::query::identifier_is_quoted(name) {
                    let function = match name.as_text() {
                        b"current_catalog" => Some("current_catalog"),
                        b"current_schema" => Some("current_schema"),
                        b"current_user" => Some("current_user"),
                        b"user" => Some("user"),
                        b"current_role" => Some("current_role"),
                        b"system_user" => Some("system_user"),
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
        if let Some((symbol, operand)) = node.numeric_prefix().or_else(|| {
            node.bitwise_negation().filter(|_| context.catalog_types).map(|operand| ("~", operand))
        }) {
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
        if let Some((value, name)) = node.explicit_collation() {
            let value = Self::read_operand(value, context, depth + 1)?;
            return Some(Self::Collate { value: Box::new(value), name, offset: node.collation_offset()? });
        }
        if context.catalog_types {
            if let Some((input, name)) = node.record_field() {
                return Some(Self::Field(
                    Box::new(Self::read_operand(input, context, depth + 1)?),
                    name,
                    input.span().start,
                ));
            }
            if let Some(values) = node.row_expression() {
                return Some(Self::Record(
                    values
                        .iter()
                        .map(|v| Self::read_operand(v, context, depth + 1))
                        .collect::<Option<_>>()?,
                ));
            }
        }
        if let Some((value, schema, name, params)) = node.named_cast() {
            let value_node_offset = value.span().start;
            if context.catalog_types && matches!(schema, None | Some("pg_catalog"))
                && matches!(name, "int" | "integer" | "int4" | "int8" | "bigint")
            {
                if let Some(lit) = value.literal().filter(|lit| lit.kind == LiteralKind::Binary) {
                    let bytes = parser::decode_binary_literal(lit.text, lit.binary_notation);
                    let bits = if matches!(lit.binary_notation, parser::BinaryNotation::Hex) { 4 } else { 1 };
                    let wide = matches!(name, "int8" | "bigint");
                    if lit.text.len() * bits > if wide { 64 } else { 32 } {
                        return None;
                    }
                    let number = bytes.into_iter().fold(0i64, |n, b| (n << 8) | i64::from(b));
                    let value = if wide { number } else { i64::from(number as i32) };
                    let length = value.to_string().len() as i16;
                    let arg = Self::Constant(Expr::SignedInteger { value, length, precision: length });
                    return Some(Self::NamedCast(Box::new(arg), schema, name, params, value_node_offset, node.cast_offset(), node.cast_type_offset()));
                }
            }
            let operand = Self::read_operand(value, context, depth + 1)?;
            return Some(Self::NamedCast(Box::new(operand), schema, name, params, crate::boolean::offset(value), node.cast_offset(), node.cast_type_offset()));
        }
        if let Some(case) = CaseInput::read(node, context, depth) {
            return Some(Self::Case(Box::new(case)));
        }
        let (schema, symbol, left, right) = if let Some((schema, symbol, args)) = node.qualified_operator() {
            let [left, right] = args else { return None };
            if right.quantified_subquery().is_some() {
                return Some(Self::Predicate(Box::new(PredicateInput::read(node, context, depth)?)));
            }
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
                BinaryOperator::Power => "^",
                BinaryOperator::Concat => "||",
                _ => return None,
            };
            (None, symbol, left, right)
        };
        let positions = [left.span().start, right.span().start];
        let left = Self::read_operand(left, context, depth + 1)?;
        let right = Self::read_operand(right, context, depth + 1)?;
        Some(Self::BinaryOperator { schema, symbol, positions, offset: node.binary_operator_offset(), operands: Box::new([left, right]) })
    }

    pub(crate) fn is_constant(&self) -> bool {
        match self {
            Self::Constant(_) | Self::BitString(..) | Self::Parameter(_) => true,
            Self::BinaryOperator { schema: None, symbol, operands, .. } if *symbol != "||" => {
                operands.iter().all(Self::is_constant)
            }
            Self::UnaryOperator(_, operand) | Self::Collate { value: operand, .. } => operand.is_constant(),
            _ => false,
        }
    }

    pub(crate) fn references_column(&self) -> bool {
        match self {
            Self::ParameterCandidate { .. } | Self::WholeRow(_) | Self::Column(_) | Self::MatchAgainst(..)
            | Self::ElasticMatch { .. } | Self::MatchScore => true,
            Self::BinaryOperator { operands, .. } => operands.iter().any(Self::references_column),
            Self::ArrayComparison(_, _, _, operands) | Self::Array(_, _, operands) | Self::Subscript(_, _, operands) | Self::MinMax(_, operands)
            | Self::Coalesce(operands, _) | Self::NullIf(operands) => operands.iter().any(Self::references_column),
            Self::Record(values) => values.iter().any(Self::references_column),
            Self::StatementTimestamp { .. } | Self::Temporal(..) => false,
            Self::ArraySubquery(value) | Self::Field(value, ..) | Self::NamedCast(value, ..) | Self::UnaryOperator(_, value) | Self::ConvertCharset { value, .. }
            | Self::Collate { value, .. } => value.references_column(),
            Self::Case(case) => case.references_column(),
            Self::Call(call) => call.references_column(),
            Self::Predicate(predicate) => predicate.references_column(),
            Self::Row(items) => items.iter().any(Self::references_column),
            Self::Constant(_) | Self::BitString(..) | Self::NumericOverflow(_) | Self::Parameter(_) | Self::ViewVariable | Self::Subquery(_) => false,
        }
    }

    pub(crate) fn membership_size(&self) -> usize {
        match self {
            Self::Predicate(predicate) => predicate.membership_size(),
            _ => 0,
        }
    }

    fn bind_array_input(
        &self,
        scope: &Namespace<'_, 'sql>,
        context: BindingContext<'_>,
        location: ColumnScope,
        parameters: &dyn crate::BindingCatalog,
        target: &sql_types::SqlType,
    ) -> error::Result<Option<Expr>> {
        let Self::Array(query::Function::ArrayConstructor, _, items) = self else {
            return self.bind(scope, context, location, parameters);
        };
        let Some(catalog) = parameters.builtins() else { return Ok(None) };
        let element = if let Some(oid) = target.record_element() {
            catalog.declaration(oid)?
        } else {
            let oid = target.oid().array_element().ok_or_else(sql_error::unsupported)?;
            sql_types::SqlType::from_catalog(oid, target.typmod(), oid.default_collation())
                .ok_or_else(sql_error::unsupported)?
        };
        let mut operands = Vec::with_capacity(items.len());
        for item in items.iter() {
            let Some(expr) = item.bind_array_input(scope, context, location, parameters, target)? else {
                return Ok(None);
            };
            let nested = expr.try_return_type().is_some_and(|ty| {
                ty.oid().is_true_array() || ty.record_element().is_some()
            });
            let destination = if nested { target } else { &element };
            operands.push(crate::overload::coerce(
                catalog, expr, destination.clone(), sql_types::postgres::routines::Coercion::Explicit,
            )?);
        }
        Ok(Some(Expr::Call {
            function: query::Function::ArrayConstructor,
            operands: operands.into(),
            return_type: target.clone(),
            nullable: false,
            sql: None,
        }))
    }

    pub(crate) fn bind(
        &self,
        scope: &Namespace<'_, 'sql>,
        context: BindingContext<'_>,
        location: ColumnScope,
        parameters: &dyn crate::BindingCatalog,
    ) -> error::Result<Option<Expr>> {
        let value = match self {
            Self::WholeRow(path) => {
                let Some(catalog) = parameters.builtins() else {return Ok(None)};
                let mut current = scope;
                let mut depth = 0;
                loop {
                    if let Some(row) = crate::namespace::using_row(current, &path[0], depth, context)? {
                        return Ok(Some(row));
                    }
                    if let Some(row) = crate::namespace::whole_row_at(current, &path[0], catalog, depth)? {
                        return Ok(Some(row));
                    }
                    let Some(parent) = current.query.and_then(|q|q.parent) else {break};
                    current = parent.namespace;
                    depth += 1;
                }
                return Err(crate::namespace::missing_from_entry(path,scope,context));
            }
            Self::Column(path) if location == ColumnScope::Group
                || (!context.catalog_types && matches!(location, ColumnScope::Having | ColumnScope::HavingAggregate)) => {
                return match bind_column_reference(path, scope, context, location, parameters) {
                    Err(error) if LookupError::missing(&error).is_some() => {
                        bind_outer_column(path, scope, context, location, error, parameters)
                    }
                    result => result,
                };
            }
            Self::Column(path) => {
                let column = if context.unicode_column_names || location == ColumnScope::Order {
                    bind_catalog_column(path, scope, context, location, parameters)
                } else {
                    bind_column(path, scope, context, location)
                };
                match column {
                    Ok(column) => Expr::Column(column),
                    Err(error @ LookupError::MissingField(..)) => {
                        if let (true, [range, field], Some(catalog)) = (context.catalog_types, *path, parameters.builtins()) {
                            let name = std::str::from_utf8(field.as_text())?;
                            if catalog.procedure_name_exists(name)? {
                                if let Some(row) = crate::namespace::whole_row_at(scope, range, catalog, 0)? {
                                    if let Some(call) = field_routine(catalog, name, row, field.span().start)? {
                                        return Ok(Some(call));
                                    }
                                }
                            }
                        }
                        return Err(error.into());
                    }
                    Err(error @ LookupError::UnknownColumn(..)) => {
                        if let (true, [name], Some(catalog)) = (context.catalog_types, *path, parameters.builtins()) {
                            if let Some(row) = crate::namespace::using_row(scope, name, 0, context)? {
                                return Ok(Some(row));
                            }
                            if let Some(row) = crate::namespace::whole_row_at(scope, name, catalog, 0)? {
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
            Self::BitString(bytes, hex, pos) => {
                let digits = std::str::from_utf8(bytes).map_err(|_| sql_error::invalid_row())?;
                let raw = format!("{}{digits}", if *hex { 'x' } else { 'b' });
                let value = match sql_function::conversion::postgres_input(raw, Oid::BIT, -1) {
                    Ok(value) => value,
                    Err(sql_function::FunctionError::Function(report)) => return Err(report.at_offset(*pos).into()),
                    Err(_) => return Err(sql_error::invalid_row().into()),
                };
                let bytes = value.as_bytes().ok().flatten().ok_or_else(sql_error::invalid_row)?;
                Expr::Literal(Box::new(crate::Literal {
                    form: LiteralForm::Bit,
                    return_type: Oid::BIT.sql_type(),
                    bytes: bytes.into(),
                }))
            }
            Self::NumericOverflow(pos) => return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "value overflows numeric format",
            ).at_offset(*pos).into()),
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
                    || !scope.query.is_some_and(|frame| frame.state.fulltext.get() == FulltextMatches::Elastic)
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
            Self::StatementTimestamp { utc, with_zone, precision, keyword, explicit_precision } =>
                Expr::StatementTimestamp { utc:*utc, with_zone:*with_zone, precision:*precision,
                    keyword:*keyword, explicit_precision:*explicit_precision },
            Self::ParameterCandidate { path, index, mode } => {
                if *mode == parser::NameConflict::PreferParameter {
                    return Self::Parameter(*index).bind(scope, context, location, parameters);
                }
                let input = Namespace {
                    output: if location == ColumnScope::Order { None } else { scope.output },
                    ..*scope
                };
                match Self::Column(path).bind(&input, context, location, parameters) {
                    Ok(Some(column)) if *mode == parser::NameConflict::PreferColumn => return Ok(Some(column)),
                    Ok(Some(_)) => {
                        let name = path.iter().map(|n| String::from_utf8_lossy(n.as_text())).collect::<Vec<_>>().join(".");
                        let mut report = sql_error::Diagnostic::error(sql_error::SqlState::AMBIGUOUS_COLUMN,
                            format!(r#"column reference "{name}" is ambiguous"#));
                        if let parser::NameConflict::Error(detail) = mode {
                            report.detail = Some((*detail).into());
                        }
                        return Err(report.at_offset(path[0].span().start).into());
                    }
                    Ok(None) => return Ok(None),
                    // A qualified PL record field may have no matching FROM
                    // entry. Only a resolved parameter candidate can fall back.
                    Err(error) if matches!(error.downcast_ref::<LookupError>(),
                        Some(LookupError::UnknownColumn(..) | LookupError::MissingTable(..) | LookupError::MissingField(..)))
                        || error.downcast_ref::<sql_error::LocatedDiagnostic>().is_some_and(|e|
                            e.diagnostic.state == sql_error::SqlState::UNDEFINED_COLUMN
                                || (path.len() > 1 && e.diagnostic.state == sql_error::SqlState::UNDEFINED_TABLE)) =>
                        return Self::Parameter(*index).bind(scope, context, location, parameters),
                    Err(error) => return Err(error),
                }
            }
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
            Self::Field(value, name, offset) => {
                let Some(value) = value.bind(scope, context, location, parameters)? else {
                    return Ok(None);
                };
                let ty = value.sql_type().ok_or_else(sql_error::unsupported)?;
                if ty.oid() == Oid::RECORD && matches!(&value, Expr::Call { sql: Some(f), .. } if f.routine_call().is_some() && !f.returns_set) {
                    let (slot, (_, result)) = value.output_fields().into_iter().enumerate()
                        .find(|(_, (field, _))| field == name)
                        .ok_or_else(|| sql_error::Diagnostic::error(
                            sql_error::SqlState::UNDEFINED_COLUMN,
                            format!(r#"could not identify column "{name}" in record data type"#),
                        ).at_offset(*offset))?;
                    let ty = parameters.builtins().ok_or_else(sql_error::unsupported)?.declaration(result)?;
                    return crate::overload::call(query::Function::Field(slot), vec![value], ty).map(Some);
                }
                if ty.builtin().is_some() || ty.record_element().is_some() {
                    let catalog = parameters.builtins().ok_or_else(sql_error::unsupported)?;
                    // SQL field notation also admits unary routines and type
                    // conversions. Preserve the field diagnostic on a miss.
                    if let Some(call) = field_routine(catalog, name, value, *offset)? {
                        return Ok(Some(call));
                    }
                    let label = catalog.type_label(ty.oid())?;
                    return Err(sql_error::Diagnostic::error(sql_error::SqlState::WRONG_OBJECT_TYPE,
                        format!("column notation .{name} applied to type {label}, which is not a composite type"))
                        .at_offset(*offset).into());
                }
                let type_label = if ty.is_composite() {
                    Some(
                        parameters
                            .builtins()
                            .ok_or_else(sql_error::unsupported)?
                            .type_label(ty.oid())?,
                    )
                } else {
                    None
                };
                let missing = || {
                    let message = if let Some(label) = &type_label {
                        format!(r#"column "{name}" not found in data type {label}"#)
                    } else if ty.record_fields().is_some() {
                        format!("could not identify column \"{name}\" in record data type")
                    } else {
                        format!("column {name} does not exist")
                    };
                    sql_error::Diagnostic::error(sql_error::SqlState::UNDEFINED_COLUMN, message)
                        .at_offset(*offset)
                };
                let fields = if let Some(fields) = ty.record_fields() {
                    // A selected record field has no named row type. PostgreSQL
                    // cannot resolve another field on it during parse analysis.
                    if matches!(value, Expr::Call { function: query::Function::Field(_), .. }) {
                        return Err(missing().into());
                    }
                    fields.to_vec()
                } else {
                    parameters.builtins().ok_or_else(sql_error::unsupported)?.composite_fields(ty.base_type().oid())?
                };
                let Some((slot, (_, result))) = fields.into_iter().enumerate().find(|(_, (n, _))| n == name) else {
                    let catalog = parameters.builtins().ok_or_else(sql_error::unsupported)?;
                    if let Some(call) = field_routine(catalog, name, value, *offset)? {
                        return Ok(Some(call));
                    }
                    return Err(missing().into());
                };
                return crate::overload::call(query::Function::Field(slot), vec![value], result)
                    .map(Some);
            }
            Self::ArraySubquery(input) => {
                let Some(mut expr) = input.bind(scope, context, location, parameters)? else { return Ok(None) };
                let Expr::Subquery { kind, return_type, .. } = &mut expr else { return Err(sql_error::unsupported()) };
                let element = return_type.as_ref().ok_or_else(sql_error::unsupported)?.oid();
                let array = element.is_true_array().then_some(element).or_else(|| element.array_type())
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
                    // Only an explicit range.* argument expands here.
                    // ROW(range) retains the composite as one field.
                    if matches!(item, Self::WholeRow(_)) {
                        if let Expr::Call {
                            function: query::Function::Record | query::Function::WholeRow(..),
                            operands, ..
                        } = value {
                            fields.extend(operands.into_vec());
                            continue;
                        }
                    }
                    fields.push(value);
                }
                return crate::overload::anonymous_record(fields).map(Some);
            }
            Self::NamedCast(value, schema, name, modifiers, offset, cast_offset, type_offset) => {
                let Some(catalog) = parameters.builtins() else { return Ok(None) };
                // An explicit target supplies the element type before unknown
                // literals and parameters default to text, even for ARRAY[].
                if matches!(&**value, Self::Array(query::Function::ArrayConstructor, _, _)) {
                    let oid = crate::overload::cast_type_oid(catalog, *schema, name)?;
                    // Vector casts also supply an element type. The constructor
                    // validates their stricter length and null constraints.
                    let target = if oid.array_element().is_some() {
                        let sizes = modifiers.iter().map(|m| {
                            std::str::from_utf8(m.as_text()).ok().and_then(|s| s.parse::<i32>().ok())
                                .ok_or_else(|| sql_error::Diagnostic::error(
                                    sql_error::SqlState::INVALID_PARAMETER_VALUE, "invalid type modifier",
                                ))
                        }).collect::<Result<Vec<_>, _>>()?;
                        Some(crate::overload::builtin_declaration(oid, name, &sizes)?)
                    } else if !oid.is_builtin() && modifiers.is_empty() {
                        catalog.named_array_type(oid)?
                    } else {
                        None
                    };
                    if let Some(target) = target {
                        return value.bind_array_input(scope, context, location, parameters, &target)
                            .map_err(|err| crate::diagnostic::locate(err, *cast_offset));
                    }
                }
                let Some(value) = value.bind(scope, context, location, parameters)? else { return Ok(None) };
                return crate::overload::explicit(catalog, value, *schema, name, modifiers, *offset, *type_offset, context.temporal_converter)
                    .map_err(|err| crate::diagnostic::locate(err, *cast_offset)).map(Some);
            }
            Self::BinaryOperator { schema, symbol, offset, positions, operands } => {
                let [left, right] = &**operands;
                let Some(left) = left.bind(scope, context, location, parameters)? else {
                    return Ok(None);
                };
                let Some(right) = right.bind(scope, context, location, parameters)? else {
                    return Ok(None);
                };
                let Some(catalog) = parameters.builtins() else {
                    return Ok(None);
                };
                crate::overload::qualified_operator(
                    catalog, *schema, symbol, left, right, positions,
                )
                .map_err(|err| crate::diagnostic::locate_comparison(err, *offset))?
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
            Self::ArrayComparison(_, _, _, operands) | Self::Array(_, _, operands) | Self::Subscript(_, _, operands) | Self::MinMax(_, operands)
            | Self::Coalesce(operands, _) | Self::NullIf(operands) => {
                let Some(catalog) = parameters.builtins() else { return Ok(None) };
                let mut values = Vec::with_capacity(operands.len());
                for operand in operands {
                    let Some(value) = operand.bind(scope, context, location, parameters)? else {
                        return Ok(None);
                    };
                    if matches!(self, Self::Coalesce(..)) {
                        crate::srf::Placement::Conditional("COALESCE")
                            .check(&value, operand.call_offset())?;
                    }
                    values.push(value);
                }
                match self {
                    Self::MinMax(greatest, _) => return crate::overload::min_max(catalog, *greatest, values).map(Some),
                    Self::Array(query::Function::JsonArray { absent, returning }, _, _) => {
                        let returning = if *returning != Oid::INVALID { *returning }
                            else if values.iter().any(|v| v.sql_type().and_then(|t| t.builtin()) == Some(Oid::JSONB)) { Oid::JSONB }
                            else { Oid::JSON };
                        let mut value = Expr::Call {
                            function: query::Function::JsonArray { absent: *absent, returning },
                            operands: values.into(), return_type: returning.sql_type(), sql: None, nullable: false,
                        };
                        crate::overload::bind_json_rows(scope.tables, &mut value)?;
                        return Ok(Some(value));
                    }
                    Self::Array(query::Function::ArrayConstructor, offset, _) => {
                        return crate::overload::array_constructor(catalog, values, *offset).map(Some);
                    }
                    Self::ArrayComparison(op, all, pos, _) => {
                        return crate::overload::array_comparison(catalog, op, *all, values)
                            .map_err(|err| crate::diagnostic::locate(err, Some(*pos))).map(Some);
                    }
                    Self::Subscript(base, axes, _) => {
                        return crate::subscript::read(catalog, base, axes, values).map(Some);
                    }
                    Self::Array(function, _, _) => {
                        if let Some(element) = values[0].sql_type().and_then(|ty| ty.enum_element().cloned()) {
                            if matches!(function, query::Function::ArrayMember) {
                                values.swap(0, 1);
                                return crate::overload::array_comparison(catalog, "=", false, values).map(Some);
                            }
                            return crate::overload::call(*function, values, element).map(Some);
                        }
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
                    _ => {}
                }
                if matches!(self, Self::NullIf(_)) {
                    return crate::overload::null_if(catalog, values).map(Some);
                }
                let Self::Coalesce(_, source) = self else { return Err(sql_error::unsupported()) };
                let ty = crate::overload::common_at(catalog, &mut values.iter_mut().collect::<Vec<_>>(),
                    "COALESCE", |i| source.get(i).map(crate::boolean::offset))?;
                Expr::Coalesce {
                    operands: values.into(),
                    return_type: ty.sql_type,
                    nullable: ty.nullable,
                }
            }
            Self::Call(call) => {
                let Some(mut value) = call.bind(scope, context, location, parameters)? else { return Ok(None) };
                crate::overload::bind_json_rows(scope.tables, &mut value)?;
                return Ok(Some(value));
            }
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
                        result.map(|predicate| match predicate {
                            query::Predicate::Truth(expr) => expr,
                            test => Expr::Predicate(Box::new(test)),
                        })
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
        parameters: &dyn crate::BindingCatalog,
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
            Self::OuterColumn { .. } | Self::OuterOutput { .. }
            | Self::Quantified { .. } => true,
            Self::Subquery { .. } => !allow_subqueries,
            expr => expr.any_child(|child| child.uses_query_scope(scope, allow_subqueries)),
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
    parameters: &dyn crate::BindingCatalog,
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
        Expr::UnsignedInteger { value, .. } => return decimal_literal(format!("-{value}").as_bytes(), true),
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

// SQL exponent literals denote numeric in PostgreSQL. Move the point in
// decimal digits, retaining the scale instead of rounding through float8.
fn expand_exponent(text: &[u8]) -> Result<Vec<u8>, ()> {
    let (mantissa, exponent) = std::str::from_utf8(text).map_err(|_| ())?
        .split_once(['e', 'E']).ok_or(())?;
    let exponent = exponent.parse::<i32>().map_err(|_| ())?;
    let unsigned = mantissa.trim_start_matches(['-', '+']);
    let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
    let scale = i32::try_from(fraction.len()).map_err(|_| ())?.checked_sub(exponent).ok_or(())?;
    let digits = [whole, fraction].concat();
    let significant = digits.trim_start_matches('0');
    // Numeric stores the base-10000 weight in a signed 16-bit word and
    // the display scale in 14 bits. Check bounds before adding zeros.
    if scale > 16383 || (!significant.is_empty() && significant.len() as i64 - i64::from(scale) > 131072) {
        return Err(());
    }
    let mut result = Vec::new();
    if mantissa.starts_with('-') {
        result.push(b'-');
    }
    if scale <= 0 {
        if significant.is_empty() {
            result.push(b'0');
        } else {
            result.extend_from_slice(significant.as_bytes());
            result.resize(result.len() + scale.unsigned_abs() as usize, b'0');
        }
    } else {
        let scale = scale as usize;
        let split = significant.len().saturating_sub(scale);
        result.extend_from_slice(if split == 0 { b"0" } else { &significant.as_bytes()[..split] });
        result.push(b'.');
        result.resize(result.len() + scale.saturating_sub(significant.len()), b'0');
        result.extend_from_slice(&significant.as_bytes()[split..]);
    }
    Ok(result)
}

fn decimal_literal(text: &[u8], postgres: bool) -> Option<Expr> {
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
    if !postgres && precision > usize::from(SqlType::MAX_DECIMAL_PRECISION) {
        return None;
    }
    let return_type = if postgres && (fraction.len() > usize::from(SqlType::MAX_DECIMAL_SCALE)
        || precision > usize::from(SqlType::MAX_DECIMAL_PRECISION)) {
        Oid::NUMERIC.sql_type()
    } else {
        SqlType::decimal(precision.max(1) as u8, fraction.len() as u8).ok()?
    };
    Some(Expr::Literal(Box::new(crate::Literal {
        bytes: text.into(),
        form: LiteralForm::Decimal,
        return_type,
    })))
}

fn numeric_literal(kind: LiteralKind, integer: u64, text: &[u8]) -> Option<Expr> {
    if kind == LiteralKind::Decimal {
        return decimal_literal(text, false);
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

// A field lookup takes precedence over a unary routine. Preserve the
// original column diagnostic when neither interpretation binds.
fn field_routine(
    catalog: &dyn crate::catalog::Builtins, name: &str, row: Expr, offset: usize,
) -> error::Result<Option<Expr>> {
    match crate::overload::function(catalog, name, vec![row]) {
        Ok(call) => Ok(Some(call)),
        Err(error) => match error.downcast::<sql_error::Diagnostic>() {
            Ok(report) if report.state == sql_error::SqlState::UNDEFINED_FUNCTION => Ok(None),
            Ok(report) => Err(report.at_offset(offset).into()),
            Err(error) => Err(error),
        },
    }
}
