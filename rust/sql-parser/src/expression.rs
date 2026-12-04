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

use crate::bridge::ffi::{
    AggregateQuantifier, BinaryNotation, BinaryOperator, ComparisonQuantifier, ExpressionLiteral,
    FrameBound, FrameIntervalUnit, FrameUnit, FulltextMode, GeometryType, JsonColumnKind, JsonOptions, JsonResponse,
    JsonScalars, JsonWrapper, LiteralKind, LogicalOperand, MembershipSource, NthOrigin, NullTreatment, OdbcAction, TypeName,
    TypeSyntax, UnaryOperator, VariableScope, VectorMetric,
};
use crate::node::{Kind, Node};
use crate::query::{child, list};

#[derive(Clone, Copy)]
pub struct Binary<'a>(&'a Node);

#[derive(Clone, Copy)]
pub struct Unary<'a>(&'a Node);

pub enum CollectionChildren<'a> {
    Array(&'a Node),
    Vector,
    Map { key: &'a Node, value: &'a Node },
    SparseVector,
}

#[derive(Clone, Copy, PartialEq)]
pub enum NumericFunction {
    Abs,
    Sign,
    Ceil,
    Ceiling,
    Floor,
    Sqrt,
    Exp,
    Log2,
    Log10,
    Sin,
    Cos,
    Tan,
    Cot,
    Asin,
    Acos,
    Atan,
    Atan2,
    Degrees,
    Radians,
    Pi,
}

#[derive(Clone, Copy)]
pub enum ScalarFunction {
    Numeric(NumericFunction),
    Round,
    Truncate,
    Power,
    Logarithm,
    Concat,
    ConcatWs,
    StringLength(StringLengthKind),
    StringInteger(StringIntegerFunction),
    Trim(TrimFunction),
    StringEdit(StringEditFunction),
    JsonDocument(JsonDocumentFunction),
    Lower,
    Upper,
    IfNull,
    Coalesce,
    NullIf,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum JsonDocumentFunction {
    Valid,
    Length,
    Type,
    Extract,
    Unquote,
    Set,
    Insert,
    Replace,
    Remove,
    Contains,
    ContainsPath,
    Keys,
    Overlaps,
    MemberOf,
    Array,
    Object,
    ArrayAppend,
    ArrayInsert,
    Depth,
    StorageSize,
    StorageFree,
    Pretty,
    Quote,
    Merge,
    MergePatch,
    MergePreserve,
    Search,
    Query(CastTarget),
    Value(CastTarget),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StringLengthKind {
    Bytes,
    Characters,
    Bits,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StringIntegerFunction {
    Locate,
    Instr,
    Position,
    FindInSet,
    Field,
    Compare,
    Ascii,
    Ord,
    Coercibility,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TrimFunction {
    Trim,
    Left,
    Right,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StringEditFunction {
    Replace,
    Insert,
    Repeat,
    Space,
    LeftPad,
    RightPad,
    Left,
    Right,
    Reverse,
    Substring,
    SubstringIndex,
    Elt,
    MakeSet,
    ExportSet,
    Hex,
    Unhex,
    ConvertBase,
    ToBase64,
    FromBase64,
    Charset,
    CollationName,
    CharacterCodes,
    ConvertCharset,
    WeightString,
}

impl Node {
    pub(crate) fn odbc_escape(action: &str, operand: Self, start: usize, end: usize) -> Result<Self, &'static str> {
        let action = if action.eq_ignore_ascii_case("d") {
            OdbcAction::Date
        } else if action.eq_ignore_ascii_case("t") {
            OdbcAction::Time
        } else if action.eq_ignore_ascii_case("ts") {
            OdbcAction::Timestamp
        } else {
            OdbcAction::Expression
        };
        Self::new(Kind::OdbcEscape, vec![operand]).value(action.repr as u64).expression(start, end)
    }

    pub fn as_binary(&self) -> Option<Binary<'_>> {
        (self.kind == Kind::Binary).then_some(Binary(self))
    }

    pub fn as_unary(&self) -> Option<Unary<'_>> {
        (self.kind == Kind::Unary).then_some(Unary(self))
    }

    pub fn declared_type(&self) -> Option<TypeSyntax<'_>> {
        matches!(self.kind, Kind::DataType | Kind::CollectionType | Kind::EnumType | Kind::SetType)
            .then(|| type_syntax(self))
    }

    pub fn collection_children(&self) -> Option<CollectionChildren<'_>> {
        if self.kind != Kind::CollectionType {
            return None;
        }
        match self.value {
            0 => Some(CollectionChildren::Array(type_element(self))),
            1 => Some(CollectionChildren::Vector),
            2 => Some(CollectionChildren::Map { key: type_key(self), value: type_value(self) }),
            3 => Some(CollectionChildren::SparseVector),
            _ => None,
        }
    }

    pub fn explicit_collation(&self) -> Option<(&Node, &[u8])> {
        let node = self.unparenthesized();
        (node.kind == Kind::SetCollation).then(|| (collation_argument(node), collation_name(node)))
    }

    pub fn as_literal(&self) -> Option<ExpressionLiteral<'_>> {
        is_literal(self).then(|| expression_literal(self))
    }
}

impl<'a> Binary<'a> {
    pub fn operator(self) -> BinaryOperator { binary_operator(self.0) }
    pub fn left(self) -> &'a Node { binary_left(self.0) }
    pub fn right(self) -> &'a Node { binary_right(self.0) }
}

impl<'a> Unary<'a> {
    pub fn operator(self) -> UnaryOperator { unary_operator(self.0) }
    pub fn operand(self) -> &'a Node { unary_operand(self.0) }
}

pub(crate) fn odbc_operand(expression: &Node) -> &Node {
    let mut operand = &expression.children[0];
    while operand.kind == Kind::Parenthesized {
        operand = parenthesized_expression(operand);
    }
    operand
}

pub(crate) fn odbc_action(expression: &Node) -> OdbcAction {
    let operand = odbc_operand(expression);
    if !matches!(operand.kind, Kind::String | Kind::NationalString | Kind::Parameter | Kind::CharsetLiteral) {
        return OdbcAction::Expression;
    }
    match expression.value {
        0 => OdbcAction::Expression,
        1 => OdbcAction::Date,
        2 => OdbcAction::Time,
        3 => OdbcAction::Timestamp,
        _ => unreachable!(),
    }
}

pub(crate) fn is_literal(expression: &Node) -> bool {
    matches!(
        expression.kind,
        Kind::Int
            | Kind::SampleInt
            | Kind::SampleDecimal
            | Kind::Uint
            | Kind::Number
            | Kind::Double
            | Kind::String
            | Kind::NationalString
            | Kind::HexString
            | Kind::BitString
            | Kind::Bool
            | Kind::Null
            | Kind::DefaultNull
            | Kind::DateLiteral
            | Kind::TimeLiteral
            | Kind::TimestampLiteral
            | Kind::Parameter
            | Kind::CharsetLiteral
            | Kind::HiddenInt
            | Kind::HiddenDouble
            | Kind::HiddenString
            | Kind::HiddenNull
            | Kind::DefaultInt
            | Kind::DateUnit
            | Kind::CharsetName
    )
}

pub(crate) fn expression_literal(expression: &Node) -> ExpressionLiteral<'_> {
    let literal = if expression.kind == Kind::CharsetLiteral {
        &expression.children[1]
    } else {
        expression
    };
    let kind = match literal.kind {
        Kind::Int | Kind::HiddenInt | Kind::DefaultInt | Kind::DateUnit | Kind::SampleInt => {
            LiteralKind::Integer
        }
        Kind::Uint => LiteralKind::Unsigned,
        Kind::Number | Kind::SampleDecimal => LiteralKind::Decimal,
        Kind::Double | Kind::HiddenDouble => LiteralKind::Float,
        Kind::String | Kind::HiddenString | Kind::CharsetName => LiteralKind::String,
        Kind::NationalString => LiteralKind::NationalString,
        Kind::HexString | Kind::BitString => LiteralKind::Binary,
        Kind::Bool => LiteralKind::Boolean,
        Kind::Null | Kind::DefaultNull | Kind::HiddenNull => LiteralKind::Null,
        Kind::DateLiteral => LiteralKind::Date,
        Kind::TimeLiteral => LiteralKind::Time,
        Kind::TimestampLiteral => LiteralKind::Timestamp,
        Kind::Parameter => LiteralKind::Placeholder,
        _ => unreachable!(),
    };
    let first_part = child(literal, Kind::StringColumnName);
    ExpressionLiteral {
        kind,
        integer: literal.value,
        text: literal.text.as_bytes(),
        charset: if expression.kind == Kind::CharsetLiteral {
            expression.children[0].text.as_str()
        } else {
            ""
        },
        binary_notation: match literal.kind {
            Kind::HexString => BinaryNotation::Hex,
            Kind::BitString => BinaryNotation::Bit,
            _ => BinaryNotation::None,
        },
        hidden: matches!(
            literal.kind,
            Kind::HiddenInt
                | Kind::HiddenDouble
                | Kind::HiddenString
                | Kind::HiddenNull
                | Kind::DateUnit
                | Kind::CharsetName
        ),
        concatenated: first_part.is_some(),
        first_part_length: first_part.map_or(literal.text.len(), |part| part.text.len()),
        date_unit: if literal.kind == Kind::DateUnit {
            literal.text.as_str()
        } else {
            ""
        },
    }
}

pub fn integer_literal_value(literal: &Node) -> u64 {
    literal.value
}
pub fn placeholder_index(parameter: &Node) -> usize {
    parameter.value as usize
}
pub fn parenthesized_expression(expression: &Node) -> &Node {
    &expression.children[0]
}
pub(crate) fn unary_operator(expression: &Node) -> UnaryOperator {
    expression.unary_operator()
}
pub(crate) fn unary_operand(expression: &Node) -> &Node {
    &expression.children[0]
}
pub(crate) fn binary_operator(expression: &Node) -> BinaryOperator {
    expression.binary_operator()
}
pub(crate) fn binary_left(expression: &Node) -> &Node {
    &expression.children[0]
}
pub(crate) fn binary_right(expression: &Node) -> &Node {
    &expression.children[1]
}
pub(crate) fn logical_operands(expression: &Node) -> Vec<LogicalOperand<'_>> {
    let operator = binary_operator(expression);
    let mut operands = Vec::new();
    let mut pending = vec![expression];
    while let Some(mut node) = pending.pop() {
        while node.kind == Kind::Parenthesized {
            node = parenthesized_expression(node);
        }
        if node.kind == Kind::Binary && binary_operator(node) == operator {
            pending.push(binary_right(node));
            pending.push(binary_left(node));
        } else {
            operands.push(LogicalOperand { node });
        }
    }
    operands
}

pub(crate) fn like_has_escape(expression: &Node) -> bool {
    expression.children.len() == 3
}
pub(crate) fn like_escape(expression: &Node) -> &Node {
    &expression.children[2]
}

pub struct LikeSyntax<'a> {
    pub subject: &'a Node,
    pub pattern: &'a Node,
    pub escape: Option<&'a Node>,
    pub negated: bool,
    pub binary_pattern: bool,
}

impl Node {
    pub fn like_expression(&self) -> Option<LikeSyntax<'_>> {
        let node = self.unparenthesized();
        let (operator, subject, pattern) = node.binary_expression()?;
        let negated = match operator {
            BinaryOperator::Like => false,
            BinaryOperator::NotLike => true,
            _ => return None,
        };
        Some(LikeSyntax {
            subject,
            pattern,
            escape: like_has_escape(node).then(|| like_escape(node)),
            negated,
            binary_pattern: pattern.kind == Kind::Cast
                && type_syntax(cast_target(pattern)).name == TypeName::VarBinary,
        })
    }
}

pub fn predicate_negated(expression: &Node) -> bool {
    expression.value != 0
}
pub fn predicate_subject(expression: &Node) -> &Node {
    &expression.children[0]
}
pub fn between_lower(expression: &Node) -> &Node {
    &expression.children[1]
}
pub fn between_upper(expression: &Node) -> &Node {
    &expression.children[2]
}
pub fn is_test(expression: &Node) -> &Node {
    &expression.children[1]
}
pub fn membership_source(expression: &Node) -> MembershipSource {
    if expression.children[1].kind == Kind::Select {
        MembershipSource::Query
    } else {
        MembershipSource::Expressions
    }
}
pub fn membership_expressions(expression: &Node) -> &[Node] {
    &expression.children[1].children
}
pub(crate) fn membership_query(expression: &Node) -> &Node {
    &expression.children[1]
}
pub(crate) fn quantified_comparison(expression: &Node) -> ComparisonQuantifier {
    if expression.kind == Kind::All {
        ComparisonQuantifier::All
    } else {
        ComparisonQuantifier::Any
    }
}
pub(crate) fn quantified_query(expression: &Node) -> &Node {
    &expression.children[0]
}
pub(crate) fn exists_query(expression: &Node) -> &Node {
    &expression.children[0]
}

pub(crate) fn is_call_expression(expression: &Node) -> bool {
    child(expression, Kind::CallArguments).is_some()
}

impl Node {
    pub fn default_value_column(&self) -> Option<&Node> {
        let expression = self.unparenthesized();
        if expression.kind != Kind::DefaultValue {
            return None;
        }
        let [column] = call_arguments(expression) else {
            return None;
        };
        (column.kind == Kind::Column).then_some(column)
    }

    pub fn inserted_value_column(&self) -> Option<&Node> {
        let expression = self.unparenthesized();
        if expression.kind != Kind::Function
            || !is_call_expression(expression)
            || !call_qualifiers(expression).is_empty()
            || !call_name(expression).eq_ignore_ascii_case("values")
        {
            return None;
        }
        let [column] = call_arguments(expression) else {
            return None;
        };
        (column.kind == Kind::Column).then_some(column)
    }
}
pub fn call_name(call: &Node) -> &str {
    if let Some(name) = child(call, Kind::CallName) {
        return name.children.last().unwrap().text.as_str();
    }
    match call.kind {
        Kind::GroupConcat => "group_concat",
        Kind::ArrayLiteral => "array",
        Kind::ArrayMembership => "array_contains",
        Kind::MapLiteral => "map",
        Kind::ArrayAgg => "array_agg",
        Kind::ArrayMap => "array_map",
        Kind::ArrayFilter => "array_filter",
        Kind::ArrayFirst => "array_first",
        Kind::ArraySortBy => "array_sortby",
        Kind::VectorDistance => "vector_distance",
        Kind::VectorSimilarity => "vector_similarity",
        Kind::Point => "point",
        Kind::FirstValue => "first_value",
        Kind::LastValue => "last_value",
        Kind::NthValue => "nth_value",
        Kind::Lead => "lead",
        Kind::Lag => "lag",
        _ => unreachable!(),
    }
}
pub fn call_qualifiers(call: &Node) -> &[Node] {
    child(call, Kind::CallName).map_or(&[], |name| &name.children[..name.children.len() - 1])
}
pub(crate) fn call_arguments(mut call: &Node) -> &[Node] {
    loop {
        call = match call.kind {
            Kind::Parenthesized => parenthesized_expression(call),
            Kind::OdbcEscape => odbc_operand(call),
            _ => return list(call, Kind::CallArguments),
        };
    }
}
pub(crate) fn weight_string_definition(call: &Node) -> crate::bridge::ffi::WeightStringDefinition<'_> {
    let cast_type = child(call, Kind::WeightStringType);
    crate::bridge::ffi::WeightStringDefinition {
        length: cast_type.map_or(&[], |node| node.children.as_slice()),
        binary: cast_type.is_some_and(|node| node.value != 0),
        levels: list(call, Kind::WeightStringLevels),
    }
}
pub(crate) fn weight_string_level(level: &Node) -> crate::bridge::ffi::WeightStringLevel<'_> {
    crate::bridge::ffi::WeightStringLevel {
        numbers: &level.children,
        descending: level.value & 1 != 0,
        reverse: level.value & 2 != 0,
    }
}
pub(crate) fn aggregate_quantifier(aggregate: &Node) -> AggregateQuantifier {
    if child(aggregate, Kind::Distinct).is_some() {
        AggregateQuantifier::Distinct
    } else if child(aggregate, Kind::All).is_some() {
        AggregateQuantifier::All
    } else {
        AggregateQuantifier::Default
    }
}

impl Node {
    pub fn unqualified_function(&self) -> Option<(&str, &[Node])> {
        let call = self.unparenthesized();
        if call.kind != Kind::Function || aggregate_quantifier(call) != AggregateQuantifier::Default {
            return None;
        }
        let [name] = child(call, Kind::CallName)?.children.as_slice() else { return None };
        (name.value == 0).then(|| (name.text.as_str(), call_arguments(call)))
    }

    pub fn map_literal_entries(&self) -> Option<&[Node]> {
        let call = self.unparenthesized();
        (call.kind == Kind::MapLiteral).then(|| call_arguments(call))
    }

    pub fn array_literal_elements(&self) -> Option<&[Node]> {
        let call = self.unparenthesized();
        (call.kind == Kind::ArrayLiteral).then(|| call_arguments(call))
    }

    pub fn array_lambda_call(&self) -> Option<(Kind, &Node, &[Node])> {
        let call = self.unparenthesized();
        matches!(call.kind, Kind::ArrayMap | Kind::ArrayFilter | Kind::ArrayFirst | Kind::ArraySortBy)
            .then(|| (call.kind, collection_lambda(call), call_arguments(call)))
    }

    pub fn lambda_signature(&self) -> (&[Node], &Node) {
        (lambda_parameters(self), lambda_body(self))
    }

    pub fn lambda_parameter(&self, name: &[u8]) -> Option<usize> {
        lambda_parameters(self).iter().position(|parameter| parameter.as_text() == name)
    }

    pub fn lambda_body_references_column(&self) -> bool {
        let mut pending = vec![(self, lambda_body(self))];
        while let Some((lambda, expression)) = pending.pop() {
            if let Some(path) = expression.column_path() {
                if !matches!(path, [name] if lambda.lambda_parameter(name.as_text()).is_some()) {
                    return true;
                }
            } else if expression.as_query().is_some() || expression.scalar_query().is_some() {
                continue;
            } else if expression.kind == Kind::Lambda {
                pending.push((expression, lambda_body(expression)));
            } else {
                pending.extend(expression.children.iter().map(|child| (lambda, child)));
            }
        }
        false
    }

    pub fn has_duplicate_lambda_parameters(&self) -> bool {
        let parameters = lambda_parameters(self);
        parameters.iter().enumerate().any(|(index, parameter)| {
            parameters[..index].iter().any(|previous| previous.as_text() == parameter.as_text())
        })
    }

    pub fn array_membership_operands(&self) -> Option<&[Node]> {
        let call = self.unparenthesized();
        (call.kind == Kind::ArrayMembership).then(|| call_arguments(call))
    }

    pub fn vector_metric_call(&self) -> Option<(bool, &[Node], VectorMetric)> {
        let call = self.unparenthesized();
        matches!(call.kind, Kind::VectorDistance | Kind::VectorSimilarity)
            .then(|| (call.kind == Kind::VectorSimilarity, call_arguments(call), vector_metric(call)))
    }

    pub fn charset_function(&self) -> Option<(StringEditFunction, &[Node], &Node)> {
        let (name, arguments) = self.unqualified_function()?;
        let (charset, values) = arguments.split_last()?;
        let function = if name.eq_ignore_ascii_case("char") && !values.is_empty() {
            StringEditFunction::CharacterCodes
        } else if name.eq_ignore_ascii_case("convert") && values.len() == 1 {
            StringEditFunction::ConvertCharset
        } else {
            return None;
        };
        Some((function, values, charset))
    }

    pub fn function_charset(&self) -> Option<&[u8]> {
        if !matches!(self.kind, Kind::CharsetName | Kind::String) {
            return None;
        }
        let literal = expression_literal(self);
        let name = literal.text;
        (!literal.concatenated && !name.is_empty() && name.iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')).then_some(name)
    }

    pub fn weight_string_options(&self) -> crate::WeightStringDefinition<'_> {
        weight_string_definition(self.unparenthesized())
    }

    pub fn weight_level(&self) -> crate::WeightStringLevel<'_> {
        weight_string_level(self)
    }

    pub fn scalar_function(&self) -> Option<(ScalarFunction, &str, &[Node])> {
        use NumericFunction::*;
        use ScalarFunction::*;

        const FUNCTIONS: &[(&str, usize, usize, ScalarFunction)] = &[
            ("abs", 1, 1, Numeric(Abs)),
            ("sign", 1, 1, Numeric(Sign)),
            ("ceil", 1, 1, Numeric(Ceil)),
            ("ceiling", 1, 1, Numeric(Ceiling)),
            ("floor", 1, 1, Numeric(Floor)),
            ("sqrt", 1, 1, Numeric(Sqrt)),
            ("exp", 1, 1, Numeric(Exp)),
            ("log2", 1, 1, Numeric(Log2)),
            ("log10", 1, 1, Numeric(Log10)),
            ("sin", 1, 1, Numeric(Sin)),
            ("cos", 1, 1, Numeric(Cos)),
            ("tan", 1, 1, Numeric(Tan)),
            ("cot", 1, 1, Numeric(Cot)),
            ("asin", 1, 1, Numeric(Asin)),
            ("acos", 1, 1, Numeric(Acos)),
            ("atan", 1, 2, Numeric(Atan)),
            ("atan2", 1, 2, Numeric(Atan2)),
            ("degrees", 1, 1, Numeric(Degrees)),
            ("radians", 1, 1, Numeric(Radians)),
            ("pi", 0, 0, Numeric(Pi)),
            ("round", 1, 2, Round),
            ("truncate", 2, 2, Truncate),
            ("pow", 2, 2, Power),
            ("power", 2, 2, Power),
            ("log", 1, 2, Logarithm),
            ("ln", 1, 1, Logarithm),
            ("concat", 1, usize::MAX, Concat),
            ("concat_ws", 2, usize::MAX, ConcatWs),
            ("lower", 1, 1, Lower),
            ("lcase", 1, 1, Lower),
            ("upper", 1, 1, Upper),
            ("ucase", 1, 1, Upper),
            ("length", 1, 1, StringLength(StringLengthKind::Bytes)),
            ("octet_length", 1, 1, StringLength(StringLengthKind::Bytes)),
            ("char_length", 1, 1, StringLength(StringLengthKind::Characters)),
            ("character_length", 1, 1, StringLength(StringLengthKind::Characters)),
            ("bit_length", 1, 1, StringLength(StringLengthKind::Bits)),
            ("locate", 2, 3, StringInteger(StringIntegerFunction::Locate)),
            ("instr", 2, 2, StringInteger(StringIntegerFunction::Instr)),
            ("position", 2, 2, StringInteger(StringIntegerFunction::Position)),
            ("find_in_set", 2, 2, StringInteger(StringIntegerFunction::FindInSet)),
            ("field", 2, usize::MAX, StringInteger(StringIntegerFunction::Field)),
            ("strcmp", 2, 2, StringInteger(StringIntegerFunction::Compare)),
            ("ascii", 1, 1, StringInteger(StringIntegerFunction::Ascii)),
            ("ord", 1, 1, StringInteger(StringIntegerFunction::Ord)),
            ("coercibility", 1, 1, StringInteger(StringIntegerFunction::Coercibility)),
            ("trim", 1, 3, Trim(TrimFunction::Trim)),
            ("ltrim", 1, 1, Trim(TrimFunction::Left)),
            ("rtrim", 1, 1, Trim(TrimFunction::Right)),
            ("replace", 3, 3, StringEdit(StringEditFunction::Replace)),
            ("insert", 4, 4, StringEdit(StringEditFunction::Insert)),
            ("repeat", 2, 2, StringEdit(StringEditFunction::Repeat)),
            ("space", 1, 1, StringEdit(StringEditFunction::Space)),
            ("lpad", 3, 3, StringEdit(StringEditFunction::LeftPad)),
            ("rpad", 3, 3, StringEdit(StringEditFunction::RightPad)),
            ("left", 2, 2, StringEdit(StringEditFunction::Left)),
            ("right", 2, 2, StringEdit(StringEditFunction::Right)),
            ("reverse", 1, 1, StringEdit(StringEditFunction::Reverse)),
            ("substr", 2, 3, StringEdit(StringEditFunction::Substring)),
            ("substring_index", 3, 3, StringEdit(StringEditFunction::SubstringIndex)),
            ("json_valid", 1, 1, JsonDocument(JsonDocumentFunction::Valid)),
            ("json_length", 1, 2, JsonDocument(JsonDocumentFunction::Length)),
            ("json_type", 1, 1, JsonDocument(JsonDocumentFunction::Type)),
            ("json_extract", 2, usize::MAX, JsonDocument(JsonDocumentFunction::Extract)),
            ("json_unquote", 1, 1, JsonDocument(JsonDocumentFunction::Unquote)),
            ("json_set", 3, usize::MAX, JsonDocument(JsonDocumentFunction::Set)),
            ("json_insert", 3, usize::MAX, JsonDocument(JsonDocumentFunction::Insert)),
            ("json_replace", 3, usize::MAX, JsonDocument(JsonDocumentFunction::Replace)),
            ("json_remove", 2, usize::MAX, JsonDocument(JsonDocumentFunction::Remove)),
            ("json_contains", 2, 3, JsonDocument(JsonDocumentFunction::Contains)),
            ("json_contains_path", 3, usize::MAX, JsonDocument(JsonDocumentFunction::ContainsPath)),
            ("json_keys", 1, 2, JsonDocument(JsonDocumentFunction::Keys)),
            ("json_overlaps", 2, 2, JsonDocument(JsonDocumentFunction::Overlaps)),
            ("json_member_of", 2, 2, JsonDocument(JsonDocumentFunction::MemberOf)),
            ("json_array", 0, usize::MAX, JsonDocument(JsonDocumentFunction::Array)),
            ("json_object", 0, usize::MAX, JsonDocument(JsonDocumentFunction::Object)),
            ("json_array_append", 3, usize::MAX, JsonDocument(JsonDocumentFunction::ArrayAppend)),
            ("json_array_insert", 3, usize::MAX, JsonDocument(JsonDocumentFunction::ArrayInsert)),
            ("json_depth", 1, 1, JsonDocument(JsonDocumentFunction::Depth)),
            ("json_storage_size", 1, 1, JsonDocument(JsonDocumentFunction::StorageSize)),
            ("json_storage_free", 1, 1, JsonDocument(JsonDocumentFunction::StorageFree)),
            ("json_pretty", 1, 1, JsonDocument(JsonDocumentFunction::Pretty)),
            ("json_quote", 1, 1, JsonDocument(JsonDocumentFunction::Quote)),
            ("json_merge", 2, usize::MAX, JsonDocument(JsonDocumentFunction::Merge)),
            ("json_merge_patch", 2, usize::MAX, JsonDocument(JsonDocumentFunction::MergePatch)),
            ("json_merge_preserve", 2, usize::MAX, JsonDocument(JsonDocumentFunction::MergePreserve)),
            ("json_search", 3, usize::MAX, JsonDocument(JsonDocumentFunction::Search)),
            ("elt", 2, usize::MAX, StringEdit(StringEditFunction::Elt)),
            ("make_set", 2, usize::MAX, StringEdit(StringEditFunction::MakeSet)),
            ("export_set", 3, 5, StringEdit(StringEditFunction::ExportSet)),
            ("hex", 1, 1, StringEdit(StringEditFunction::Hex)),
            ("unhex", 1, 1, StringEdit(StringEditFunction::Unhex)),
            ("conv", 3, 3, StringEdit(StringEditFunction::ConvertBase)),
            ("to_base64", 1, 1, StringEdit(StringEditFunction::ToBase64)),
            ("from_base64", 1, 1, StringEdit(StringEditFunction::FromBase64)),
            ("charset", 1, 1, StringEdit(StringEditFunction::Charset)),
            ("collation", 1, 1, StringEdit(StringEditFunction::CollationName)),
            ("ifnull", 2, 2, IfNull),
            ("coalesce", 1, usize::MAX, Coalesce),
            ("nullif", 2, 2, NullIf),
        ];
        let (name, arguments) = self.unqualified_function()?;
        FUNCTIONS.iter().find_map(|&(spelling, min, max, function)| {
            let count = arguments.len();
            if !name.eq_ignore_ascii_case(spelling) || !(min..=max).contains(&count) {
                return None;
            }
            let supported = match function {
                Trim(TrimFunction::Trim) => count <= 1 || arguments[0].kind == Kind::DefaultInt,
                JsonDocument(JsonDocumentFunction::Object) => count % 2 == 0,
                JsonDocument(JsonDocumentFunction::ArrayAppend | JsonDocumentFunction::ArrayInsert) => count % 2 == 1,
                _ => true,
            };
            supported.then_some((function, name, arguments))
        })
    }

    pub fn match_against(&self) -> Option<(FulltextMode, &[Node], &Node)> {
        let node = self.unparenthesized();
        (node.kind == Kind::MatchAgainst)
            .then(|| (fulltext_mode(node), fulltext_columns(node), fulltext_search(node)))
    }

    pub fn elastic_match(&self) -> Option<(&[Node], &Node, &Node)> {
        let node = self.unparenthesized();
        (node.kind == Kind::ElasticMatch)
            .then(|| (fulltext_columns(node), fulltext_search(node), fulltext_options(node)))
    }

    pub fn weighted_match_column(&self) -> Option<(&Node, &Node)> {
        (self.kind == Kind::MatchColumn)
            .then(|| (fulltext_column_reference(self), fulltext_column_boost(self)))
    }

    pub fn is_match_score(&self) -> bool {
        self.unparenthesized().kind == Kind::MatchScore
    }

    pub fn aggregate_call(&self) -> (Kind, &[Node], AggregateQuantifier) {
        let node = self.unparenthesized();
        (node.kind(), call_arguments(node), aggregate_quantifier(node))
    }

    pub fn aggregate_sort_keys(&self) -> impl ExactSizeIterator<Item = crate::query::SortKey<'_>> {
        aggregate_order(self.unparenthesized()).iter().map(crate::query::sort_key)
    }

    pub fn window_call(&self) -> Option<(&Node, WindowSpec<'_>)> {
        let node = self.unparenthesized();
        (node.kind == Kind::WindowFunction)
            .then(|| (window_function(node), WindowSpec(window_definition(node))))
    }

    pub fn window_modifiers(&self) -> (NullTreatment, NthOrigin) {
        (window_null_treatment(self), window_nth_origin(self))
    }

    pub fn call_name(&self) -> &str {
        call_name(self)
    }

    pub fn named_window(&self) -> Option<(&[u8], WindowSpec<'_>)> {
        (self.kind == Kind::NamedWindow)
            .then(|| (named_window_name(self).as_text(), WindowSpec(named_window_definition(self))))
    }
}
pub(crate) fn aggregate_order(aggregate: &Node) -> &[Node] {
    list(aggregate, Kind::Order)
}
pub(crate) fn aggregate_has_separator(aggregate: &Node) -> bool {
    child(aggregate, Kind::Separator).is_some()
}
pub(crate) fn aggregate_separator(aggregate: &Node) -> &Node {
    &child(aggregate, Kind::Separator).unwrap().children[0]
}

pub struct CaseExpression<'a>(&'a Node);

impl Node {
    pub fn case_expression(&self) -> Option<CaseExpression<'_>> {
        let node = self.unparenthesized();
        match node.kind {
            Kind::Case => Some(CaseExpression(node)),
            Kind::If if aggregate_quantifier(node) == AggregateQuantifier::Default
                && call_arguments(node).len() == 3 => Some(CaseExpression(node)),
            _ => None,
        }
    }
}

impl<'a> CaseExpression<'a> {
    pub fn operand(&self) -> Option<&'a Node> {
        (self.0.kind == Kind::Case && case_has_operand(self.0)).then(|| case_operand(self.0))
    }

    pub fn arms(&self) -> impl ExactSizeIterator<Item = (&'a Node, &'a Node)> {
        let (arms, if_result) = if self.0.kind == Kind::If {
            let arguments = call_arguments(self.0);
            (&arguments[..1], Some(&arguments[1]))
        } else {
            (case_arms(self.0), None)
        };
        arms.iter().map(move |arm| match if_result {
            Some(result) => (arm, result),
            None => (case_condition(arm), case_result(arm)),
        })
    }

    pub fn otherwise(&self) -> Option<&'a Node> {
        if self.0.kind == Kind::If {
            Some(&call_arguments(self.0)[2])
        } else {
            case_has_else(self.0).then(|| case_else(self.0))
        }
    }
}

pub fn case_has_operand(expression: &Node) -> bool {
    expression.children[0].kind != Kind::Missing
}
pub fn case_operand(expression: &Node) -> &Node {
    &expression.children[0]
}
pub fn case_arms(expression: &Node) -> &[Node] {
    list(expression, Kind::WhenList)
}
pub fn case_has_else(expression: &Node) -> bool {
    expression.children[2].kind != Kind::DefaultNull
}
pub fn case_else(expression: &Node) -> &Node {
    &expression.children[2]
}
pub fn case_condition(arm: &Node) -> &Node {
    &arm.children[0]
}
pub fn case_result(arm: &Node) -> &Node {
    &arm.children[1]
}
pub(crate) fn cast_argument(cast: &Node) -> &Node {
    &call_arguments(cast)[0]
}
pub(crate) fn cast_target(cast: &Node) -> &Node {
    &call_arguments(cast)[1]
}
pub(crate) fn cast_ignore(cast: &Node) -> bool {
    cast.value & 1 != 0
}
pub(crate) fn cast_array(cast: &Node) -> bool {
    cast.value & 2 != 0
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CastTarget {
    Integer(sql_types::IntegerType),
    Decimal { ty: sql_types::DecimalType, zero_precision: bool },
    Float { precision: u8 },
    Double,
    Json,
    Temporal { kind: TemporalCastKind, scale: i16 },
    String { length: i32, kind: StringCastKind },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StringCastKind {
    Char,
    Binary,
    BinaryOperator,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TemporalCastKind {
    Date,
    DateTime,
    Time,
    Year,
}

pub struct CastSyntax<'a> {
    pub value: &'a Node,
    pub target: CastTarget,
    pub charset: &'a [u8],
}

impl Node {
    /// An unquoted, unqualified function call without modifiers.
    pub fn unqualified_call(&self) -> Option<(&str, &[Node])> {
        let call = self.unparenthesized();
        if !matches!(call.kind, Kind::Function | Kind::If) || call.children.len() != 2 {
            return None;
        }
        let [name] = child(call, Kind::CallName)?.children.as_slice() else {
            return None;
        };
        if name.value != 0 {
            return None;
        }
        Some((name.text.as_str(), call_arguments(call)))
    }

    pub fn modulo_arguments(&self) -> Option<&[Node; 2]> {
        let (name, arguments) = self.unqualified_call()?;
        if !name.eq_ignore_ascii_case("mod") {
            return None;
        }
        arguments.try_into().ok()
    }

    pub fn scalar_cast(&self) -> Option<CastSyntax<'_>> {
        let (value, syntax) = self.cast_parts()?;
        let (target, charset) = scalar_cast_syntax(syntax)?;
        Some(CastSyntax { value, target, charset })
    }

    fn cast_parts(&self) -> Option<(&Node, TypeSyntax<'_>)> {
        let node = self.unparenthesized();
        if node.kind != Kind::Cast || cast_ignore(node) || cast_array(node) {
            return None;
        }
        let target = cast_target(node);
        (target.kind == Kind::CastType).then(|| (cast_argument(node), type_syntax(target)))
    }

    pub fn integer_cast(&self) -> Option<(&Node, sql_types::IntegerType)> {
        use sql_types::{IntegerType, IntegerWidth::Bits64};

        let (argument, target) = self.cast_parts()?;
        let integer = match target.name {
            TypeName::Signed => IntegerType::Signed(Bits64),
            TypeName::Unsigned => IntegerType::Unsigned(Bits64),
            _ => return None,
        };
        Some((argument, integer))
    }

    pub(crate) fn decimal_cast_argument(&self) -> Option<&Node> {
        let (argument, target) = self.cast_parts()?;
        (target.name == TypeName::Decimal).then_some(argument)
    }

    pub fn temporal_cast(&self) -> Option<(&Node, sql_types::TemporalType)> {
        let (argument, target) = self.cast_parts()?;
        if !matches!(target.name, TypeName::Date | TypeName::DateTime | TypeName::Time) {
            return None;
        }
        let ty = crate::bind_temporal_declaration(&target).ok().flatten()?;
        Some((argument, ty))
    }
}

pub fn scalar_cast_type(target: &Node) -> Option<(CastTarget, &[u8])> {
    (target.kind == Kind::CastType).then(|| type_syntax(target)).and_then(scalar_cast_syntax)
}

fn scalar_cast_syntax(syntax: TypeSyntax<'_>) -> Option<(CastTarget, &[u8])> {
    use sql_types::{DecimalType, IntegerType, IntegerWidth::Bits64};

    if matches!(syntax.name, TypeName::Char | TypeName::Binary | TypeName::VarBinary) {
        let length = match syntax.parameters {
            [] => None,
            [parameter] if matches!(parameter.kind, Kind::Int | Kind::Uint | Kind::HiddenInt) => {
                Some(u32::try_from(parameter.value).ok()?)
            }
            [parameter] if parameter.kind == Kind::Number => {
                let whole = parameter.text.as_str().split_once('.')?.0;
                Some(if whole.is_empty() { 0 } else { whole.parse::<u32>().ok()? })
            }
            _ => return None,
        };
        // The descriptor uses -1 for an omitted length or one beyond its signed range.
        let length = length.and_then(|length| i32::try_from(length).ok()).unwrap_or(-1);
        let kind = match syntax.name {
            TypeName::Char => StringCastKind::Char,
            TypeName::Binary => StringCastKind::Binary,
            _ => StringCastKind::BinaryOperator,
        };
        return Some((CastTarget::String { length, kind }, syntax.charset));
    }
    if syntax.parameters.iter().any(|parameter| !matches!(parameter.kind, Kind::Int | Kind::Uint)) {
        return None;
    }
    let temporal = |kind, scale: u64| CastTarget::Temporal { kind, scale: scale.min(i16::MAX as u64) as i16 };
    let target = match syntax.name {
        TypeName::Signed => CastTarget::Integer(IntegerType::Signed(Bits64)),
        TypeName::Unsigned => CastTarget::Integer(IntegerType::Unsigned(Bits64)),
        TypeName::Decimal => {
            let precision = if syntax.has_precision { syntax.precision } else { 10 };
            let scale = if syntax.has_scale { syntax.scale } else { 0 };
            if precision == 0 && scale != 0 {
                return None;
            }
            let zero_precision = precision == 0;
            let precision = if zero_precision { 10 } else { precision };
            let ty = DecimalType::new(precision.try_into().ok()?, scale.try_into().ok()?).ok()?;
            CastTarget::Decimal { ty, zero_precision }
        }
        TypeName::Float if syntax.precision <= u64::from(f64::MANTISSA_DIGITS) => {
            CastTarget::Float { precision: syntax.precision as u8 }
        }
        TypeName::Double => CastTarget::Double,
        TypeName::Json => CastTarget::Json,
        TypeName::Date => temporal(TemporalCastKind::Date, syntax.length),
        TypeName::DateTime if syntax.scale <= 6 => temporal(TemporalCastKind::DateTime, syntax.scale),
        TypeName::Time if syntax.scale <= 6 => temporal(TemporalCastKind::Time, syntax.scale),
        TypeName::Year => temporal(TemporalCastKind::Year, syntax.length),
        _ => return None,
    };
    Some((target, &[]))
}

pub(crate) fn collation_argument(expression: &Node) -> &Node {
    &call_arguments(expression)[0]
}
pub(crate) fn collation_name(expression: &Node) -> &[u8] {
    collation_specification(expression).text.as_bytes()
}
pub(crate) fn collation_specification(expression: &Node) -> &Node {
    &call_arguments(expression)[1]
}

pub(crate) fn type_parameters(target: &Node) -> &[Node] {
    let count = target
        .children
        .iter()
        .take_while(|node| matches!(node.kind, Kind::Int | Kind::Uint | Kind::Number | Kind::HiddenInt))
        .count();
    &target.children[..count]
}
pub(crate) fn type_charset(target: &Node) -> &[u8] {
    child(target, Kind::Charset).map_or(&[][..], |charset| charset.text.as_bytes())
}
pub(crate) fn type_collation(target: &Node) -> &[u8] {
    child(target, Kind::Collation).map_or(&[][..], |collation| collation.text.as_bytes())
}
pub(crate) fn type_unsigned(target: &Node) -> bool {
    target.kind == Kind::DataType && target.text.as_str() != "geometry" && target.value & 1 != 0
        || target.text.as_str() == "unsigned"
}
pub(crate) fn type_zerofill(target: &Node) -> bool {
    target.kind == Kind::DataType && target.text.as_str() != "geometry" && target.value & 2 != 0
}
pub fn type_syntax(target: &Node) -> TypeSyntax<'_> {
    let name = match target.kind {
        Kind::EnumType => TypeName::Enum,
        Kind::SetType => TypeName::Set,
        Kind::CollectionType => match target.value {
            0 => TypeName::Array,
            1 => TypeName::Vector,
            2 => TypeName::Map,
            3 => TypeName::SparseVector,
            _ => unreachable!(),
        },
        _ => match target.text.as_str() {
            "tinyint" => TypeName::TinyInteger,
            "smallint" => TypeName::SmallInteger,
            "mediumint" => TypeName::MediumInteger,
            "int" => TypeName::Integer,
            "bigint" => TypeName::BigInteger,
            "float" => TypeName::Float,
            "double" => TypeName::Double,
            "decimal" => TypeName::Decimal,
            "bool" | "boolean" => TypeName::Boolean,
            "char" => TypeName::Char,
            "varchar" => TypeName::VarChar,
            "binary" => TypeName::Binary,
            "varbinary" => TypeName::VarBinary,
            "tinytext" => TypeName::TinyText,
            "text" => TypeName::Text,
            "mediumtext" => TypeName::MediumText,
            "longtext" => TypeName::LongText,
            "tinyblob" => TypeName::TinyBlob,
            "blob" => TypeName::Blob,
            "mediumblob" => TypeName::MediumBlob,
            "longblob" => TypeName::LongBlob,
            "string" => TypeName::String,
            "date" => TypeName::Date,
            "time" => TypeName::Time,
            "datetime" => TypeName::DateTime,
            "timestamp" => TypeName::Timestamp,
            "year" => TypeName::Year,
            "json" => TypeName::Json,
            "bit" => TypeName::Bit,
            "geometry" => TypeName::Geometry,
            "signed" => TypeName::Signed,
            "unsigned" => TypeName::Unsigned,
            _ => unreachable!(),
        },
    };
    let parameters = type_parameters(target);
    let first = parameters.first().map_or(0, |parameter| parameter.value);
    let second = parameters.get(1).map_or(0, |parameter| parameter.value);
    let numeric = matches!(name, TypeName::Decimal | TypeName::Float | TypeName::Double);
    let temporal = matches!(
        name,
        TypeName::Time | TypeName::DateTime | TypeName::Timestamp
    );
    let geometry = if name == TypeName::Geometry {
        match target.value {
            0 => GeometryType::Geometry,
            1 => GeometryType::Point,
            2 => GeometryType::LineString,
            3 => GeometryType::Polygon,
            4 => GeometryType::MultiPoint,
            5 => GeometryType::MultiLineString,
            6 => GeometryType::MultiPolygon,
            7 => GeometryType::GeometryCollection,
            _ => unreachable!(),
        }
    } else {
        GeometryType::Geometry
    };
    TypeSyntax {
        name,
        spelling: target.text.as_str(),
        argument_count: parameters.len(),
        parameters,
        has_length: !numeric && !temporal && !parameters.is_empty(),
        length: if !numeric && !temporal { first } else { 0 },
        has_precision: numeric && !parameters.is_empty(),
        precision: if numeric { first } else { 0 },
        has_scale: numeric && parameters.len() == 2 || temporal && !parameters.is_empty(),
        scale: if numeric {
            second
        } else if temporal {
            first
        } else {
            0
        },
        is_unsigned: type_unsigned(target),
        zerofill: type_zerofill(target),
        binary: child(target, Kind::BinaryAttribute).is_some(),
        has_charset: child(target, Kind::Charset).is_some(),
        charset: type_charset(target),
        has_collation: child(target, Kind::Collation).is_some(),
        collation: type_collation(target),
        geometry,
    }
}
pub(crate) fn type_element(target: &Node) -> &Node {
    &target.children[0]
}
pub(crate) fn type_key(target: &Node) -> &Node {
    &target.children[0]
}
pub(crate) fn type_value(target: &Node) -> &Node {
    &target.children[1]
}
impl Node {
    pub fn enum_set_members(&self) -> impl Iterator<Item = std::borrow::Cow<'_, [u8]>> {
        list(self, Kind::StringList).iter().map(|member| {
            let literal = expression_literal(member);
            match literal.binary_notation {
                BinaryNotation::None => std::borrow::Cow::Borrowed(literal.text),
                notation => std::borrow::Cow::Owned(crate::decode_binary_literal(literal.text, notation)),
            }
        })
    }
}
pub fn variable_name(expression: &Node) -> &str {
    if matches!(
        expression.kind,
        Kind::GetUserVariable | Kind::UserAssignment
    ) {
        expression.children[0].text.as_str()
    } else {
        expression.text.as_str()
    }
}
pub fn variable_scope(expression: &Node) -> VariableScope {
    match expression.value {
        0 => VariableScope::Default,
        1 => VariableScope::Global,
        2 => VariableScope::Session,
        _ => unreachable!(),
    }
}
pub(crate) fn variable_assignment_value(expression: &Node) -> &Node {
    &expression.children[1]
}
pub fn named_argument_name(argument: &Node) -> &Node {
    let mut name = &argument.children[0];
    while name.kind == Kind::Parenthesized {
        name = parenthesized_expression(name);
    }
    if name.kind == Kind::Column && !name.is_wildcard() && name.children.len() == 1 {
        &name.children[0]
    } else {
        name
    }
}
pub fn named_argument_value(argument: &Node) -> &Node {
    &argument.children[1]
}

pub(crate) fn window_function(expression: &Node) -> &Node {
    &expression.children[0]
}

#[derive(Clone, Copy)]
pub struct WindowSpec<'a>(pub(crate) &'a Node);

pub struct WindowFrame<'a> {
    pub unit: FrameUnit,
    pub start: FrameEndpoint<'a>,
    pub end: Option<FrameEndpoint<'a>>,
}

pub struct FrameEndpoint<'a> {
    pub kind: FrameBound,
    pub offset: Option<&'a Node>,
    pub interval_unit: Option<&'a Node>,
}

impl<'a> WindowSpec<'a> {
    pub fn reference(self) -> Option<&'a Node> {
        window_has_reference(self.0).then(|| window_reference(self.0))
    }

    pub fn partition(self) -> &'a [Node] {
        window_partition(self.0)
    }

    pub fn order(self) -> impl ExactSizeIterator<Item = crate::query::SortKey<'a>> {
        window_order(self.0).iter().map(crate::query::sort_key)
    }

    pub fn frame(self) -> Option<WindowFrame<'a>> {
        let frame = window_has_frame(self.0).then(|| window_frame(self.0))?;
        let endpoint = |node| {
            let kind = frame_bound(node);
            let has_offset = matches!(kind, FrameBound::Preceding | FrameBound::Following);
            FrameEndpoint {
                kind,
                offset: has_offset.then(|| frame_bound_offset(node)),
                interval_unit: (has_offset && frame_bound_has_unit(node))
                    .then(|| frame_bound_unit(node)),
            }
        };
        Some(WindowFrame {
            unit: frame_unit(frame),
            start: endpoint(frame_start(frame)),
            end: frame_has_end(frame).then(|| endpoint(frame_end(frame))),
        })
    }
}

impl Node {
    pub fn frame_interval_unit(&self) -> Option<FrameIntervalUnit> {
        use FrameIntervalUnit as Unit;
        if self.kind != Kind::DateUnit {
            return None;
        }
        Some(match self.text.as_str() {
            "microsecond" => Unit::Microsecond,
            "second" => Unit::Second,
            "minute" => Unit::Minute,
            "hour" => Unit::Hour,
            "day" => Unit::Day,
            "week" => Unit::Week,
            "month" => Unit::Month,
            "quarter" => Unit::Quarter,
            "year" => Unit::Year,
            "second_microsecond" => Unit::SecondMicrosecond,
            "minute_microsecond" => Unit::MinuteMicrosecond,
            "minute_second" => Unit::MinuteSecond,
            "hour_microsecond" => Unit::HourMicrosecond,
            "hour_second" => Unit::HourSecond,
            "hour_minute" => Unit::HourMinute,
            "day_microsecond" => Unit::DayMicrosecond,
            "day_second" => Unit::DaySecond,
            "day_minute" => Unit::DayMinute,
            "day_hour" => Unit::DayHour,
            "year_month" => Unit::YearMonth,
            _ => return None,
        })
    }
}
pub(crate) fn window_definition(expression: &Node) -> &Node {
    &expression.children[1]
}
pub(crate) fn window_has_reference(window: &Node) -> bool {
    child(window, Kind::Ident).is_some()
}
pub(crate) fn window_reference(window: &Node) -> &Node {
    child(window, Kind::Ident).unwrap()
}
pub(crate) fn window_partition(window: &Node) -> &[Node] {
    child(window, Kind::WindowSpec).map_or(&[], |spec| list(spec, Kind::ExprList))
}
pub(crate) fn window_order(window: &Node) -> &[Node] {
    child(window, Kind::WindowSpec).map_or(&[], |spec| list(spec, Kind::Order))
}
pub(crate) fn window_has_frame(window: &Node) -> bool {
    child(window, Kind::WindowSpec).is_some_and(|spec| child(spec, Kind::WindowFrame).is_some())
}
pub(crate) fn window_frame(window: &Node) -> &Node {
    child(child(window, Kind::WindowSpec).unwrap(), Kind::WindowFrame).unwrap()
}
pub(crate) fn named_window_name(window: &Node) -> &Node {
    &window.children[0]
}
pub(crate) fn named_window_definition(window: &Node) -> &Node {
    &window.children[1]
}
pub(crate) fn window_null_treatment(function: &Node) -> NullTreatment {
    if child(function, Kind::Ignore).is_some() {
        NullTreatment::Ignore
    } else if child(function, Kind::Respect).is_some() {
        NullTreatment::Respect
    } else {
        NullTreatment::Unspecified
    }
}
pub(crate) fn window_nth_origin(function: &Node) -> NthOrigin {
    if child(function, Kind::First).is_some() {
        NthOrigin::First
    } else if child(function, Kind::Last).is_some() {
        NthOrigin::Last
    } else {
        NthOrigin::Unspecified
    }
}
pub(crate) fn frame_unit(frame: &Node) -> FrameUnit {
    if frame.children[0].value == 1 {
        FrameUnit::Rows
    } else {
        FrameUnit::Range
    }
}
pub(crate) fn frame_start(frame: &Node) -> &Node {
    &frame.children[1]
}
pub(crate) fn frame_has_end(frame: &Node) -> bool {
    frame.children.len() == 3
}
pub(crate) fn frame_end(frame: &Node) -> &Node {
    &frame.children[2]
}
pub(crate) fn frame_bound(bound: &Node) -> FrameBound {
    if bound.value == 1 {
        FrameBound::CurrentRow
    } else {
        let unbounded = bound.children[0].text.as_str() == "unbounded";
        let preceding = bound.children[1].value == 1;
        match (unbounded, preceding) {
            (true, true) => FrameBound::UnboundedPreceding,
            (true, false) => FrameBound::UnboundedFollowing,
            (false, true) => FrameBound::Preceding,
            (false, false) => FrameBound::Following,
        }
    }
}
pub(crate) fn frame_bound_offset(bound: &Node) -> &Node {
    &bound.children[0].children[0]
}
pub(crate) fn frame_bound_has_unit(bound: &Node) -> bool {
    bound.children[0].children.len() == 2
}
pub(crate) fn frame_bound_unit(bound: &Node) -> &Node {
    &bound.children[0].children[1]
}
pub(crate) fn lambda_parameters(lambda: &Node) -> &[Node] {
    &lambda.children[0].children
}
pub(crate) fn lambda_parameter_index(lambda: &Node, name: &[u8]) -> i64 {
    lambda.lambda_parameter(name).map_or(-1, |index| index as i64)
}
pub(crate) fn lambda_has_duplicate_parameters(lambda: &Node) -> bool {
    lambda.has_duplicate_lambda_parameters()
}
pub(crate) fn lambda_body(lambda: &Node) -> &Node {
    &lambda.children[1]
}
pub(crate) fn collection_lambda(call: &Node) -> &Node {
    child(call, Kind::Lambda).unwrap()
}
pub(crate) fn vector_metric(call: &Node) -> VectorMetric {
    match child(call, Kind::HiddenInt).map(|metric| metric.value) {
        None => VectorMetric::Unspecified,
        Some(0) => VectorMetric::Cosine,
        Some(1) => VectorMetric::Dot,
        Some(2) => VectorMetric::Euclidean,
        Some(3) => VectorMetric::Manhattan,
        _ => unreachable!(),
    }
}
pub(crate) fn fulltext_columns(expression: &Node) -> &[Node] {
    list(expression, Kind::MatchColumns)
}
pub(crate) fn fulltext_search(expression: &Node) -> &Node {
    &expression.children[1]
}
pub(crate) fn fulltext_options(expression: &Node) -> &Node {
    &expression.children[2]
}
pub(crate) fn fulltext_column_reference(column: &Node) -> &Node {
    if column.kind == Kind::MatchColumn { &column.children[0] } else { column }
}
pub(crate) fn fulltext_column_boost(column: &Node) -> &Node {
    &column.children[1]
}
pub(crate) fn fulltext_mode(expression: &Node) -> FulltextMode {
    match expression.value {
        0 => FulltextMode::Natural,
        1 => FulltextMode::NaturalExpansion,
        2 => FulltextMode::Boolean,
        3 => FulltextMode::Expansion,
        4 => FulltextMode::Phrase,
        _ => unreachable!(),
    }
}

pub fn json_document(expression: &Node) -> &Node {
    &expression.children[0]
}
pub fn json_path(expression: &Node) -> &Node {
    if expression.kind == Kind::JsonColumn {
        &expression.children[if expression.value == 5 { 0 } else { 3 }]
    } else {
        &expression.children[1]
    }
}
pub fn json_returning(expression: &Node) -> &Node {
    &expression.children[2]
}

pub struct JsonQuerySource<'a> {
    pub document: Option<&'a Node>,
    pub path: Option<&'a Node>,
    pub target: &'a Node,
    pub invalid_quantifier: Option<&'a str>,
}

pub fn json_query_source(node: &Node) -> JsonQuerySource<'_> {
    if node.kind == Kind::JsonQuery {
        return JsonQuerySource {
            document: Some(json_document(node)),
            path: Some(json_path(node)),
            target: json_returning(node),
            invalid_quantifier: None,
        };
    }

    fn is_call(node: &Node, name: &str, count: usize) -> bool {
        node.kind == Kind::Function && call_qualifiers(node).is_empty()
            && call_name(node).eq_ignore_ascii_case(name) && call_arguments(node).len() == count
    }

    fn invalid_quantifier(node: &Node) -> Option<&str> {
        (aggregate_quantifier(node) != AggregateQuantifier::Default).then(|| call_name(node))
    }

    let mut operand = cast_argument(node).unparenthesized();
    let unquoted = is_call(operand, "json_unquote", 1);
    let mut quantifier = None;
    if unquoted {
        quantifier = invalid_quantifier(operand);
        operand = call_arguments(operand)[0].unparenthesized();
    }
    let (document, path) = if operand.kind == Kind::Column && !unquoted {
        (Some(operand), None)
    } else if operand.kind == Kind::JsonValue {
        (Some(json_document(operand)), Some(json_path(operand)))
    } else if is_call(operand, "json_extract", 2) {
        quantifier = quantifier.or_else(|| invalid_quantifier(operand));
        let arguments = call_arguments(operand);
        (Some(&arguments[0]), Some(&arguments[1]))
    } else {
        (None, None)
    };
    JsonQuerySource { document, path, target: cast_target(node), invalid_quantifier: quantifier }
}

fn response(value: u64, query: bool) -> JsonResponse {
    match (query, value) {
        (_, 0) => JsonResponse::Error,
        (_, 1) => JsonResponse::Null,
        (false, 2) => JsonResponse::Default,
        (false, 3) => JsonResponse::Unspecified,
        (true, 2) => JsonResponse::Empty,
        (true, 3) => JsonResponse::EmptyArray,
        (true, 4) => JsonResponse::EmptyObject,
        (true, 5) => JsonResponse::Unspecified,
        _ => unreachable!(),
    }
}
pub fn json_options(expression: &Node) -> JsonOptions {
    let mut options = JsonOptions {
        truncate: false,
        ascii: false,
        pretty: false,
        asis: false,
        multivalue: false,
        scalars: JsonScalars::Unspecified,
        wrapper: JsonWrapper::Unspecified,
        on_error: JsonResponse::Unspecified,
        on_empty: JsonResponse::Unspecified,
        on_mismatch: JsonResponse::Unspecified,
    };
    if expression.kind == Kind::JsonQuery {
        let values = &expression.children;
        options.truncate = values[3].value != 0;
        options.scalars = match values[4].value {
            0 => JsonScalars::Allow,
            1 => JsonScalars::Disallow,
            2 => JsonScalars::Unspecified,
            _ => unreachable!(),
        };
        options.pretty = values[5].value != 0;
        options.ascii = values[6].value != 0;
        options.wrapper = match values[7].value {
            0 => JsonWrapper::Without,
            1 => JsonWrapper::WithoutArray,
            2 => JsonWrapper::With,
            3 => JsonWrapper::WithArray,
            4 => JsonWrapper::Unconditional,
            5 => JsonWrapper::Conditional,
            6 => JsonWrapper::UnconditionalArray,
            7 => JsonWrapper::ConditionalArray,
            8 => JsonWrapper::Unspecified,
            _ => unreachable!(),
        };
        options.asis = values[8].value != 0;
        options.on_error = response(values[9].value, true);
        options.on_empty = response(values[10].value, true);
        options.on_mismatch = match values[11].value {
            0 => JsonResponse::Error,
            1 => JsonResponse::Null,
            2 => JsonResponse::Unspecified,
            3 => JsonResponse::Dot,
            _ => unreachable!(),
        };
        options.multivalue = values[12].value != 0;
    } else if expression.kind == Kind::JsonValue {
        options.truncate = expression.children[3].value != 0;
        options.ascii = expression.children[4].value != 0;
        options.on_empty = response(expression.children[5].value, false);
        options.on_error = response(expression.children[7].value, false);
    } else if expression.kind == Kind::JsonColumn && expression.value == 4 {
        let values = &expression.children[4].children;
        options.on_empty = response(values[0].value, false);
        options.on_error = response(values[2].value, false);
    }
    options
}
pub(crate) fn json_error_clause(expression: &Node) -> &Node {
    match expression.kind {
        Kind::JsonQuery => &expression.children[9],
        Kind::JsonValue => &expression.children[7],
        Kind::JsonColumn => &expression.children[4].children[2],
        _ => unreachable!(),
    }
}
pub(crate) fn json_empty_clause(expression: &Node) -> &Node {
    match expression.kind {
        Kind::JsonQuery => &expression.children[10],
        Kind::JsonValue => &expression.children[5],
        Kind::JsonColumn => &expression.children[4].children[0],
        _ => unreachable!(),
    }
}
pub(crate) fn json_mismatch_clause(expression: &Node) -> &Node {
    &expression.children[11]
}
pub fn json_error_default(expression: &Node) -> &Node {
    if expression.kind == Kind::JsonColumn {
        &expression.children[4].children[3]
    } else {
        &expression.children[8]
    }
}
pub fn json_empty_default(expression: &Node) -> &Node {
    if expression.kind == Kind::JsonColumn {
        &expression.children[4].children[1]
    } else {
        &expression.children[6]
    }
}
pub fn json_table_columns(table: &Node) -> &[Node] {
    &table.children[3].children
}
pub fn json_column_kind(column: &Node) -> JsonColumnKind {
    match column.value {
        1 => JsonColumnKind::Ordinality,
        2 => JsonColumnKind::Exists,
        4 => JsonColumnKind::Value,
        5 => JsonColumnKind::Nested,
        _ => unreachable!(),
    }
}
pub fn json_column_name(column: &Node) -> &Node {
    &column.children[0]
}
pub fn json_column_type(column: &Node) -> &Node {
    &column.children[1]
}
pub fn json_nested_columns(column: &Node) -> &[Node] {
    &column.children[1].children
}

pub fn equivalent_expressions(left: &Node, right: &Node) -> bool {
    let left = if left.kind == Kind::Parenthesized {
        parenthesized_expression(left)
    } else {
        left
    };
    let right = if right.kind == Kind::Parenthesized {
        parenthesized_expression(right)
    } else {
        right
    };
    if left.kind == Kind::Parenthesized || right.kind == Kind::Parenthesized {
        return equivalent_expressions(left, right);
    }
    left.kind == right.kind
        && left.text.as_bytes() == right.text.as_bytes()
        && left.value == right.value
        && left.children.len() == right.children.len()
        && left
            .children
            .iter()
            .zip(&right.children)
            .all(|(a, b)| equivalent_expressions(a, b))
}
