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

use crate::{
    Address, CursorAction, Handler, Instruction, Matcher, Program, SignalOperands, SignalTarget,
    Slot, WarningScope,
};
use sql_decimal::{Decimal, DecimalArithmeticType, DecimalDisplay, DecimalType, DeclarationError};
use sql_types::declaration::{
    FloatingDeclaration, IntegerDeclaration, IntegerDeclarationInput, StringDeclaration,
    TemporalDeclarationError, INTEGER_DISPLAY_WIDTH_LIMIT,
};
use parser::{
    decode_binary_literal,
    embedded_sql_symbols,
    expression::{
        between_lower, between_upper, case_arms, case_condition, case_else, case_has_else,
        case_has_operand, case_operand, case_result, is_test, membership_expressions,
        membership_source, named_argument_name, named_argument_value, parenthesized_expression, placeholder_index,
        predicate_negated, predicate_subject, type_syntax, variable_name, variable_scope,
    },
    is_supported_cursor_query,
    query::{assignment_target, assignment_value, name_is_wildcard, name_parts, trigger_field_reference,
        trigger_field_references, TriggerRow},
    rewrite_cursor_query, rewrite_routine_sql, routine_diagnostics_stacked,
    routine::{
        block_declarations, block_end_label, block_has_end_label, block_label, block_statements,
        case_branches, condition_declaration_value, condition_error_code, condition_is_sqlstate,
        condition_name, condition_sqlstate, control_alternative, control_body, control_condition,
        control_has_alternative, cursor_fetch_targets, cursor_name, cursor_query,
        declaration_default, declaration_has_default, declaration_names, declaration_type, do_expressions,
        handler_body, handler_conditions, handler_continues, labeled_body, loop_target,
        return_expression, routine_call_arguments, routine_needs_record_access, routine_sql_statement,
        signal_condition,
        signal_has_condition, signal_item_expression, signal_item_name, signal_items,
    },
    routine_sql_targets, setting_assignments, setting_scope, BinaryOperator, EmbeddedSql,
    IntegerDeclarationError, LiteralKind, MembershipSource, Node, NodeKind, PlSqlExpression, SqlSymbolBinding,
    TypeName, UnaryOperator,
};
use scalar::{
    BinaryOp, BinaryStringType, BitType, BitwiseOp, CaseSelector, CharacterAssignment, CharacterType,
    CollationCoercibility, Comparison, DateRepresentation, DecimalOp, DivisionByZero, EnumSetId, EnumSetType, FloatingDeclarationError,
    FloatingOperation, FloatingType, FloatingWidth, FractionalSecondsMode, FractionalSecondsPrecision, IntegerOperation,
    IntegerType, IntegerWidth, PhysicalExpr, PhysicalExprKind as Expr, OverflowPolicy,
    LogicalType, LogicalTypeId as Id, Temporal, TemporalType, TextCollation, LobKind, TextLobType, TextType, Truth, Value,
};
use std::{collections::{HashMap, HashSet}, ops::Range, sync::Arc};

type SqlArgumentTypeResolver<'a> = dyn Fn(&[u8], &[LogicalType], SqlOperandContext) -> Option<SqlArgumentType> + 'a;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SqlOperandContext {
    Query,
    CallExpression,
    StoredFunction,
    CaseValue,
    ScalarFunction,
}

#[derive(Clone)]
pub enum SqlArgumentType {
    Scalar(LogicalType),
    /// The SQL host supplies the storage class for overload ranking and owns the value.
    DecimalInt,
    /// A SQL value handled by the host without a Rust operand type.
    HostOnly,
}

#[derive(Clone, Copy)]
pub struct CompileOptions<'a> {
    pub overflow: OverflowPolicy,
    pub no_unsigned_subtraction: bool,
    pub division_by_zero: DivisionByZero,
    pub div_precision_increment: Option<u8>,
    pub invalid_signal_item_code: i32,
    pub deferred_condition: &'a dyn Fn(DeferredStatementError) -> crate::Condition,
    pub connection_collation: Option<TextCollation>,
    pub local_enum_set: &'a dyn Fn(&Node, &[u8]) -> Option<EnumSetType>,
    /// Definitions referenced by the incoming signature's EnumSet IDs.
    pub signature_enum_sets: &'a [EnumSetType],
    pub pad_char_to_full_length: bool,
    pub fractional_seconds_mode: FractionalSecondsMode,
    pub date_representation: DateRepresentation,
    pub convert_real_type_to_decimal: bool,
    pub system_variable_exists: fn(&[u8]) -> bool,
    pub session_argument_type: &'a dyn Fn(&[u8], VariableArgumentScope) -> Option<SqlArgumentType>,
    pub sql_argument_type: &'a SqlArgumentTypeResolver<'a>,
    pub in_trigger: bool,
    pub procedure_lookup: &'a dyn Fn(&Node) -> ProcedureLookup,
    pub package_scope: Option<PackageScope<'a>>,
    pub record_parameters: &'a [RecordParameter<'a>],
    pub record_types_compatible: &'a dyn Fn(u64, u64) -> bool,
}

pub struct RecordParameter<'a> {
    pub position: usize,
    pub name: &'a [u8],
    pub table_id: u64,
}

pub enum DeferredStatementError {
    InactiveResignal,
    InactiveStackedDiagnostics,
}

#[derive(Clone, Copy)]
pub struct PackageScope<'a> {
    pub name_exists: &'a dyn Fn(&[u8]) -> bool,
    pub variable: &'a dyn Fn(&[u8]) -> Option<PackageVariable>,
    pub cursor: &'a dyn Fn(&[u8]) -> PackageCursorLookup,
    pub can_cast: &'a dyn Fn(SqlArgumentType, LogicalType) -> bool,
}

#[derive(Clone, Copy)]
pub struct PackageCursor {
    pub index: usize,
    pub in_body: bool,
}

pub enum PackageCursorLookup {
    Missing,
    Unsupported,
    Found(PackageCursor),
}

pub(crate) enum PackageCursorDeclaration<'a> {
    Invalid,
    NameTooLong(&'a [u8]),
    Duplicate(&'a [u8]),
    Bound { name: &'a [u8], query: &'a Node },
}

pub(crate) fn bind_package_cursor_declaration<'a>(
    syntax: &'a Node,
    max_name_bytes: usize,
    exists: impl FnOnce(&[u8]) -> bool,
) -> PackageCursorDeclaration<'a> {
    let Some((name, query)) = cursor_declaration(syntax) else {
        return PackageCursorDeclaration::Invalid;
    };
    if name.len() > max_name_bytes {
        PackageCursorDeclaration::NameTooLong(name)
    } else if exists(name) {
        PackageCursorDeclaration::Duplicate(name)
    } else {
        PackageCursorDeclaration::Bound { name, query }
    }
}

fn cursor_declaration(node: &Node) -> Option<(&[u8], &Node)> {
    if node.kind() != NodeKind::PlCursor {
        return None;
    }
    Some((cursor_identifier(node)?, cursor_query(node)))
}

fn cursor_identifier(node: &Node) -> Option<&[u8]> {
    let name = cursor_name(node);
    (name.kind() == NodeKind::Ident).then(|| name.as_text())
}

fn scoped_cursor_name(name: &[u8]) -> Option<&[u8]> {
    // Cursor lookup in the server's C locale folds only ASCII bytes.
    (!name.is_empty() && name.len() <= 64 && !name.contains(&0)).then_some(name)
}

fn refers_to_package_function(node: &Node, scope: PackageScope<'_>) -> bool {
    use parser::expression::{call_name, call_qualifiers};
    node.kind() == NodeKind::Function
        && ((scope.name_exists)(call_name(node).as_bytes())
            || call_qualifiers(node).iter().any(|qualifier| (scope.name_exists)(qualifier.as_text())))
}

#[derive(Clone)]
pub struct PackageVariable {
    pub index: usize,
    pub in_body: bool,
    pub logical_type: LogicalType,
    pub writable: bool,
    pub decimal_int: bool,
}

pub struct Parameter<'a> {
    pub name: &'a [u8],
    pub logical_type: LogicalType,
    pub output: bool,
}

#[derive(Debug)]
pub enum CompileError {
    Declaration {
        name: Vec<u8>,
        precision: u64,
        scale: u64,
        error: DeclarationError,
    },
    DisplayWidthTooLarge { name: Vec<u8>, limit: u64 },
    FloatingDeclaration {
        name: Vec<u8>,
        scale: Option<u64>,
        error: FloatingDeclarationError,
    },
    TemporalPrecisionTooLarge { name: Vec<u8>, precision: u64 },
    StringWidthTooLarge {
        name: Vec<u8>,
        limit: u32,
    },
    InvalidIntegerParameter(Vec<u8>),
    DuplicateVariable(Vec<u8>),
    LabelMismatch(Vec<u8>),
    DuplicateLabel,
    UnknownTarget(Vec<u8>),
    UnknownSource(Vec<u8>),
    UnknownSystemVariable { name: Vec<u8>, offset: usize },
    AmbiguousPackageCall { name: Vec<u8>, offset: usize },
    PositionalAfterNamed { offset: usize },
    RestrictedAutocommit,
    ReturnOutsideFunction,
    NestedRoutineDefinition,
    DuplicateCondition(Vec<u8>),
    DuplicateCursor(Vec<u8>),
    UnknownCursor(Vec<u8>),
    UnknownCondition(Vec<u8>),
    DuplicateHandler,
    InvalidSignalCondition,
    DuplicateSignalItem(&'static str),
    BadSqlState(Vec<u8>),
    DeclarationAfterHandler,
    Unsupported,
    InvalidProgram,
}

fn physical_expr(kind: Expr) -> Result<Arc<PhysicalExpr>, CompileError> {
    PhysicalExpr::try_new(kind).map_err(|_| CompileError::Unsupported)
}

pub struct CompiledBody {
    pub program: Result<Program, FirstUseError>,
    pub outputs: Vec<Slot>,
    pub has_return: bool,
    pub has_handlers: bool,
    pub has_signal: bool,
    pub has_deferred_error: bool,
    pub references_package_state: bool,
    pub references_session_state: bool,
    pub sql_commands: Vec<BoundSql>,
    pub enum_sets: Vec<EnumSetType>,
    pub cursor_slots: usize,
    pub trigger_fields: Vec<BoundTriggerField>,
}

pub struct TriggerField<'a> {
    pub row: TriggerRow,
    pub name: &'a [u8],
    pub logical_type: LogicalType,
    pub writable: bool,
}

pub struct BoundTriggerField {
    /// Index into the field declarations passed to the compiler.
    pub field: usize,
    pub written: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub enum FirstUseError {
    UnsupportedIteration,
    SystemVariableOutput,
}

pub enum CommandKind {
    Sql { user_outputs: Vec<UserVariableOutput> },
    ConvertAssignment { trigger_field: bool, expression_offset: usize },
    SqlValue { offset: usize, mode: QueryMode, is_query: bool, requires_function: bool },
    CaseCompare { host_results: [Option<crate::SqlId>; 2] },
    SignalValue { kind: SignalValueKind, offset: usize, package: Option<PackageVariable>, requires_function: bool },
    Diagnostics { stacked: bool, slots: Vec<Slot> },
    Setting { name: Vec<u8>, scope: SettingScope, is_default: bool, decimal_arithmetic: bool },
    SetUserVariableFromQuery { name: Vec<u8>, offset: usize },
    SetVariableFromExpression { name: Vec<u8>, scope: SettingScope, offset: usize, is_query: bool },
    Call(ProcedureCall),
    ReadPackageVariable(PackageVariable),
    WritePackageVariable(PackageVariable),
    Cursor(CursorAction, Slot),
    PackageCursor(CursorAction, PackageCursor),
}

#[derive(Clone, Copy)]
pub enum SignalValueKind {
    ErrorNumber,
    MessageText,
}

pub struct UserVariableOutput {
    pub column: usize,
    pub name: Vec<u8>,
}

pub enum QueryMode {
    Declared,
    Predicate,
    CaseSelector,
    CaseOperand,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcedureMode {
    In,
    Out,
    InOut,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum ParameterDefault {
    None,
    Exact,
    RequiresCast,
}

pub struct ProcedureParameter {
    pub name: Vec<u8>,
    pub mode: ProcedureMode,
    pub parameter_type: ProcedureParameterType,
    pub default_argument: ParameterDefault,
}

#[derive(Clone)]
pub enum ProcedureParameterType {
    Scalar(LogicalType),
    /// The callee applies its catalog domain to the supplied value.
    EnumSet,
    Record { table_id: u64, accepts_old: bool, accepts_new: bool },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcedureTarget {
    Standalone { id: u64, version: i64 },
    PackageMember { slot: u64 },
    CatalogPackageMember { package: u64, slot: u64, version: i64 },
}

pub enum ProcedureLookup {
    Found { procedure: ProcedureTarget, parameters: Vec<ProcedureParameter> },
    Overloads(Vec<ProcedureSignature>),
    Missing,
    Unsupported,
}

pub struct ProcedureSignature {
    pub name: Vec<u8>,
    pub target: ProcedureTarget,
    pub parameters: Vec<ProcedureParameter>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum CallTypeClass {
    Null,
    Decimal,
    DecimalInt,
    Float,
    Double,
    Signed,
    Unsigned,
    String,
    Lob,
    Json,
    Geometry,
    EnumSet,
    Bit,
    Date,
    DateTime,
    CalendarDateTime,
    Time,
    Year,
    Record,
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum OverloadMatch {
    SameClasses,
    NumericConversion,
    ImplicitCast,
}

enum OverloadOperand<'a> {
    Scalar(SqlArgumentType, CallTypeClass),
    Record(&'a RecordParameter<'a>),
}

impl CallTypeClass {
    fn of(logical_type: &LogicalType, dates: DateRepresentation) -> Self {
        use scalar::LogicalTypeId::*;
        match logical_type.id() {
            Null => Self::Null,
            Decimal => Self::Decimal,
            Float | UnsignedFloat => Self::Float,
            Double | UnsignedDouble => Self::Double,
            TinyInt | SmallInt | MediumInt | Integer | BigInt => Self::Signed,
            UnsignedTinyInt | UnsignedSmallInt | UnsignedMediumInt | UnsignedInteger | UnsignedBigInt => Self::Unsigned,
            Char | Varchar | Binary | Varbinary => Self::String,
            TinyText | Text | MediumText | LongText | TinyBlob | Blob | MediumBlob | LongBlob => Self::Lob,
            Json => Self::Json,
            Geometry => Self::Geometry,
            Enum | Set | EnumInner | SetInner => Self::EnumSet,
            Bit => Self::Bit,
            Date => Self::Date,
            // Epoch DATETIME shares the SQL type class of TIMESTAMP.
            DateTime => match dates {
                DateRepresentation::Epoch => Self::DateTime,
                DateRepresentation::Calendar => Self::CalendarDateTime,
            },
            Timestamp => Self::DateTime,
            Time => Self::Time,
            Year => Self::Year,
        }
    }

    fn numeric_preference(self) -> Option<u8> {
        match self {
            Self::Decimal | Self::DecimalInt => Some(0),
            Self::Float => Some(1),
            Self::Double => Some(2),
            Self::Signed | Self::Unsigned => Some(3),
            _ => None,
        }
    }

    fn match_quality(self, formal: Self) -> OverloadMatch {
        if self == formal {
            OverloadMatch::SameClasses
        } else if self.numeric_preference().is_some() && formal.numeric_preference().is_some() {
            OverloadMatch::NumericConversion
        } else {
            OverloadMatch::ImplicitCast
        }
    }
}

pub enum ProcedureCall {
    Invoke {
        procedure: ProcedureTarget,
        output_arguments: Vec<OutputArgument>,
        variable_arguments: Vec<VariableArgument>,
        expression_arguments: Vec<ExpressionArgument>,
        package_arguments: Vec<PackageArgument>,
        record_arguments: Vec<RecordArgument>,
        host_defaults: Vec<usize>,
    },
    Missing,
    WrongArity { id: u64, version: i64 },
}

pub struct OutputArgument {
    pub index: usize,
    pub trigger_field: Option<usize>,
    pub integer_writeback: Option<IntegerWriteback>,
}

pub struct IntegerWriteback {
    pub source: IntegerType,
    pub checked_width: Option<IntegerWidth>,
}

pub struct ExpressionArgument {
    pub index: usize,
    pub sql: Vec<u8>,
    pub input_count: usize,
    pub is_query: bool,
    pub offset: usize,
}

pub struct PackageArgument {
    pub index: usize,
    pub variable: PackageVariable,
}

pub struct RecordArgument {
    pub index: usize,
    pub parameter: usize,
}

#[derive(Clone, Copy)]
enum RecordOperand<'a> {
    Trigger(TriggerRow),
    Parameter(&'a RecordParameter<'a>),
}

pub struct VariableArgument {
    pub index: usize,
    pub name: Vec<u8>,
    pub scope: VariableArgumentScope,
    pub write_back: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VariableArgumentScope {
    User,
    DefaultSystem,
    SessionSystem,
    GlobalSystem,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SettingScope {
    User,
    Session,
    Global,
}

pub struct BoundSql {
    pub kind: CommandKind,
    pub route_position: Option<Address>,
    /// Catalog text when its symbol slots differ from the execution markers.
    pub route_sql: Vec<u8>,
    pub sql: Vec<u8>,
    pub inputs: Vec<LogicalType>,
    pub outputs: Vec<LogicalType>,
}

const MAX_SCALAR_SOURCE_DEPTH: usize = 60;


#[derive(Clone, Copy)]
enum ArithmeticType {
    Null,
    Integer(IntegerType),
    Decimal(DecimalArithmeticType),
    Floating(FloatingType),
}

impl ArithmeticType {
    fn value_type(self) -> Option<LogicalType> {
        match self {
            Self::Null => None,
            Self::Integer(integer_type) => Some(LogicalType::integer(integer_type)),
            Self::Decimal(decimal_arithmetic_type) => {
                Some(LogicalType::decimal(decimal_arithmetic_type.calculation_type()))
            }
            Self::Floating(floating_type) => Some(LogicalType::floating(floating_type)),
        }
    }

    fn scale(self) -> Option<u8> {
        match self {
            Self::Null | Self::Integer(_) => Some(0),
            Self::Decimal(decimal_arithmetic_type) => Some(decimal_arithmetic_type.sql_scale()),
            Self::Floating(floating_type) => floating_type.scale(),
        }
    }
}

#[derive(Clone, Copy)]
enum StringType {
    Text(CharacterType),
    Binary(BinaryStringType),
}

impl StringType {
    fn from_logical_type(logical_type: &LogicalType) -> Option<Self> {
        logical_type.as_character().map(Self::Text).or_else(|| logical_type.as_binary().map(Self::Binary))
    }

    fn logical_type(self) -> LogicalType {
        match self {
            Self::Text(character_type) => LogicalType::varchar(character_type),
            Self::Binary(binary_string_type) => LogicalType::varbinary(binary_string_type),
        }
    }

    fn text_type(self) -> Option<TextType> {
        match self {
            Self::Text(character_type) => Some(character_type.text),
            Self::Binary(_) => None,
        }
    }

    fn merge(
        self,
        other: Self,
        combine_lengths: impl Fn(u32, u32) -> u32,
    ) -> Result<Self, CompileError> {
        use StringType::{Binary, Text};
        Ok(match (self, other) {
            (Text(left), Text(right)) => Text(CharacterType {
                text: left
                    .text
                    .merge_utf8mb4(right.text)
                    .ok_or(CompileError::Unsupported)?,
                max_chars: combine_lengths(left.max_chars, right.max_chars),
            }),
            (Binary(left), Binary(right)) => Binary(BinaryStringType {
                max_bytes: combine_lengths(left.max_bytes, right.max_bytes),
                coercibility: left.coercibility.min(right.coercibility),
            }),
            (Binary(binary), Text(text)) | (Text(text), Binary(binary))
                if binary.coercibility <= text.text.coercibility =>
            {
                Binary(BinaryStringType {
                    max_bytes: combine_lengths(binary.max_bytes, text.max_chars.saturating_mul(4)),
                    coercibility: binary.coercibility,
                })
            }
            (Binary(binary), Text(text)) | (Text(text), Binary(binary))
                if binary.coercibility == CollationCoercibility::Ignorable =>
            {
                Text(text)
            }
            _ => return Err(CompileError::Unsupported),
        })
    }
}

#[derive(Clone, Copy)]
enum ChoiceType {
    Numeric(ArithmeticType),
    Bit(BitType),
    Temporal(TemporalType),
    String { string_type: StringType, fixed: bool },
}

impl ChoiceType {
    fn value_type(self) -> Option<LogicalType> {
        match self {
            Self::Numeric(arithmetic_type) => arithmetic_type.value_type(),
            Self::Bit(bit_type) => Some(LogicalType::bit(bit_type)),
            Self::Temporal(temporal_type) => Some(LogicalType::temporal(temporal_type)),
            Self::String { string_type, fixed: false } => Some(string_type.logical_type()),
            Self::String { string_type, fixed: true } => Some(match string_type {
                StringType::Text(character_type) => LogicalType::char(character_type),
                StringType::Binary(binary_string_type) => LogicalType::binary(binary_string_type),
            }),
        }
    }

    fn text_type(self) -> Option<TextType> {
        match self {
            Self::String { string_type, .. } => string_type.text_type(),
            Self::Numeric(_) | Self::Bit(_) | Self::Temporal(_) => None,
        }
    }
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum NumericComparison {
    Integer,
    Decimal,
    Double,
}

impl NumericComparison {
    fn for_type(input_type: Option<&LogicalType>) -> Self {
        match input_type {
            Some(logical_type) if logical_type.id() == Id::Decimal => Self::Decimal,
            Some(logical_type) if logical_type.is_floating() => Self::Double,
            _ => Self::Integer,
        }
    }
}

enum Input<'a> {
    Variable(&'a [u8]),
    EnumSetAsDouble(Slot),
    Positional(usize),
    TriggerField(TriggerRow, &'a [u8]),
    Literal(Value),
    DateLiteral,
    String(&'a [u8], u32),
    Collate(Box<Input<'a>>, TextCollation),
    Integer(i128),
    Arithmetic(IntegerOperation, Box<[Input<'a>; 2]>),
    Quotient(Box<[Input<'a>; 2]>),
    Bitwise(BitwiseOp, Box<[Input<'a>; 2]>),
    InvertBits(Box<Input<'a>>),
    Negate(Box<Input<'a>>),
    IntegerCast(IntegerType, Box<Input<'a>>),
    TemporalCast(TemporalType, Box<Input<'a>>),
    StatementTimestamp { utc: bool, precision: FractionalSecondsPrecision },
    Predicate(Box<Predicate<'a>>),
    Choice(Box<Choice<'a>>),
    TextBuiltin(Box<TextBuiltin<'a>>),
}

enum TextBuiltin<'a> {
    Length {
        input: Input<'a>,
        characters: bool,
    },
    Substring {
        input: Input<'a>,
        position: Input<'a>,
        length: Option<Input<'a>>,
    },
    Concat(Vec<Input<'a>>),
}

impl<'a> TextBuiltin<'a> {
    fn decode(node: &'a Node, depth: usize) -> Option<Self> {
        let (name, arguments) = node.unqualified_call()?;
        let decode = |operand| Input::decode_at(operand, depth);
        let characters = name.eq_ignore_ascii_case("char_length")
            || name.eq_ignore_ascii_case("character_length");
        if characters
            || name.eq_ignore_ascii_case("length")
            || name.eq_ignore_ascii_case("octet_length")
        {
            let [input] = arguments else { return None };
            Some(Self::Length {
                input: decode(input)?,
                characters,
            })
        } else if name.eq_ignore_ascii_case("substr") {
            match arguments {
                [input, position] => Some(Self::Substring {
                    input: decode(input)?,
                    position: decode(position)?,
                    length: None,
                }),
                [input, position, length] => Some(Self::Substring {
                    input: decode(input)?,
                    position: decode(position)?,
                    length: Some(decode(length)?),
                }),
                _ => None,
            }
        } else if name.eq_ignore_ascii_case("concat") && !arguments.is_empty() {
            Some(Self::Concat(
                arguments.iter().map(decode).collect::<Option<_>>()?,
            ))
        } else {
            None
        }
    }
}

enum Choice<'a> {
    Case {
        selector: Option<Input<'a>>,
        arms: Vec<[Input<'a>; 2]>,
        otherwise: Option<Input<'a>>,
    },
    FirstNonNull {
        values: Vec<Input<'a>>,
        is_ifnull: bool,
    },
}

impl<'a> Choice<'a> {
    fn decode(node: &'a Node, depth: usize) -> Option<Self> {
        let decode = |operand| Input::decode_at(operand, depth);
        if node.kind() == NodeKind::Case {
            let selector = if case_has_operand(node) {
                Some(decode(case_operand(node))?)
            } else {
                None
            };
            let otherwise = if case_has_else(node) {
                Some(decode(case_else(node))?)
            } else {
                None
            };
            let arms = case_arms(node)
                .iter()
                .map(|arm| Some([decode(case_condition(arm))?, decode(case_result(arm))?]))
                .collect::<Option<Vec<_>>>()?;
            return Some(Self::Case {
                selector,
                arms,
                otherwise,
            });
        }
        let (name, arguments) = node.unqualified_call()?;
        if name.eq_ignore_ascii_case("if") {
            let [condition, yes, no] = arguments else {
                return None;
            };
            return Some(Self::Case {
                selector: None,
                arms: vec![[decode(condition)?, decode(yes)?]],
                otherwise: Some(decode(no)?),
            });
        }
        let is_ifnull = name.eq_ignore_ascii_case("ifnull");
        if (is_ifnull && arguments.len() == 2)
            || (name.eq_ignore_ascii_case("coalesce") && !arguments.is_empty())
        {
            return Some(Self::FirstNonNull {
                values: arguments.iter().map(decode).collect::<Option<_>>()?,
                is_ifnull,
            });
        }
        None
    }
}

enum LogicalOperator {
    And,
    Or,
    Xor,
}

enum Predicate<'a> {
    Compare(Comparison, Input<'a>, Input<'a>),
    Logical(LogicalOperator, [Input<'a>; 2]),
    Not(Input<'a>),
    Is {
        subject: Input<'a>,
        expected: Truth,
        negated: bool,
    },
    Between {
        operands: [Input<'a>; 3],
        negated: bool,
    },
    In {
        subject: Input<'a>,
        members: Vec<Input<'a>>,
        negated: bool,
    },
}

struct Declaration<'a> {
    names: Vec<&'a [u8]>,
    declared_type: DeclaredType<'a>,
    default: Option<RoutineValue<'a>>,
}

enum DeclaredType<'a> {
    Bit(Result<BitType, IntegerDeclarationError<'a>>),
    Temporal(Result<TemporalType, TemporalDeclarationError<'a>>),
    Decimal {
        precision: u64,
        scale: u64,
    },
    Integer(Result<IntegerDeclaration, IntegerDeclarationError<'a>>),
    Floating(Result<FloatingDeclaration, IntegerDeclarationError<'a>>),
    String {
        string_declaration: StringDeclaration,
        collation: Option<TextCollation>,
    },
    TextLob {
        kind: Result<LobKind, u32>,
        collation: Option<TextCollation>,
    },
    Blob(Result<LobKind, u32>),
    Json,
    Geometry,
    EnumSet(&'a Node),
}

enum BlockDeclaration<'a> {
    Local(Declaration<'a>),
    Condition(&'a [u8], &'a Node),
    Cursor(&'a [u8], &'a Node),
    Handler {
        continues: bool,
        conditions: &'a [Node],
        body: Vec<Statement<'a>>,
    },
}

fn native_signal_integer(node: &Node) -> Option<Input<'_>> {
    match Input::decode(node)? {
        value @ (Input::Variable(_) | Input::Literal(Value::Null)) => Some(value),
        Input::Integer(value) if i32::try_from(value).is_ok() => Some(Input::Integer(value)),
        _ => None,
    }
}

fn native_signal_message(node: &Node) -> Option<Value> {
    let literal = node.as_literal()?;
    match literal.kind {
        LiteralKind::String => Some(Value::Binary(Arc::from(literal.text))),
        LiteralKind::Null => Some(Value::Null),
        _ => None,
    }
}

struct SignalStatement<'a> {
    resignal: bool,
    condition: Option<&'a Node>,
    items: &'a [Node],
}

impl<'a> SignalStatement<'a> {
    fn decode(node: &'a Node) -> Self {
        Self {
            resignal: node.kind() == NodeKind::PlResignal,
            condition: signal_has_condition(node).then(|| signal_condition(node)),
            items: signal_items(node),
        }
    }
}

struct Label<'a> {
    start: &'a [u8],
    end: Option<&'a [u8]>,
}

enum LoopCondition<'a> {
    Always,
    While(RoutineValue<'a>),
    Until(RoutineValue<'a>),
}

enum CaseTest<'a> {
    Equal(RoutineValue<'a>),
    Predicate(RoutineValue<'a>),
}

struct CaseStatement<'a> {
    selector: Option<RoutineValue<'a>>,
    arms: Vec<(CaseTest<'a>, Vec<Statement<'a>>)>,
    alternative: Option<Vec<Statement<'a>>>,
}

impl<'a> CaseStatement<'a> {
    fn decode(node: &'a Node, depth: usize) -> Option<Self> {
        let selector = control_condition(node);
        let selector = if selector.kind() == NodeKind::Missing {
            None
        } else {
            Some(RoutineValue::decode_case_operand(selector)?)
        };
        let arms = case_branches(node)
            .iter()
            .map(|arm| {
                let condition = control_condition(arm);
                let test = if selector.is_some() {
                    CaseTest::Equal(RoutineValue::decode_case_operand(condition)?)
                } else {
                    CaseTest::Predicate(RoutineValue::decode_with_function(condition)?)
                };
                Some((test, Statement::decode_list(control_body(arm), depth)?))
            })
            .collect::<Option<_>>()?;
        let alternative = if control_has_alternative(node) {
            Some(Statement::decode_list(control_alternative(node), depth)?)
        } else {
            None
        };
        Some(Self {
            selector,
            arms,
            alternative,
        })
    }
}

struct CallArgument<'a> {
    name: Option<&'a [u8]>,
    operand: CallOperand<'a>,
    sql_probe: Option<SqlOperandContext>,
    syntax: &'a Node,
    offset: usize,
}

enum CallOperand<'a> {
    Scalar(Input<'a>),
    Variable { name: &'a [u8], scope: VariableArgumentScope },
    SqlExpression(PlSqlExpression<'a>),
}

impl CallOperand<'_> {
    fn uses_host_value(&self, mode: ProcedureMode) -> bool {
        match self {
            Self::Variable { scope, .. } => *scope == VariableArgumentScope::User || mode == ProcedureMode::In,
            Self::SqlExpression(_) => mode == ProcedureMode::In,
            Self::Scalar(_) => false,
        }
    }
}

impl<'a> CallArgument<'a> {
    fn decode(argument: &'a Node) -> Option<Self> {
        let (name, value) = if argument.kind() == NodeKind::PlNamedArgument {
            (Some(identifier(named_argument_name(argument))?), named_argument_value(argument))
        } else {
            (None, argument)
        };
        let variable = strip_parentheses(value);
        let scope = match variable.kind() {
            NodeKind::UserVariable | NodeKind::GetUserVariable => Some(VariableArgumentScope::User),
            NodeKind::SystemVariable => Some(match variable_scope(variable) {
                parser::VariableScope::Default => VariableArgumentScope::DefaultSystem,
                parser::VariableScope::Session => VariableArgumentScope::SessionSystem,
                parser::VariableScope::Global => VariableArgumentScope::GlobalSystem,
            }),
            _ => None,
        };
        let (operand, sql_probe) = match scope {
            Some(scope) => (CallOperand::Variable {
                name: host_variable_name(variable, scope == VariableArgumentScope::User)?,
                scope,
            }, None),
            None => {
                if let Some(input) = Input::decode(value) {
                    (CallOperand::Scalar(input), None)
                } else if let Some(expression) = PlSqlExpression::new(value) {
                    if name.is_some() && expression.is_query() {
                        return None;
                    }
                    (CallOperand::SqlExpression(expression), None)
                } else if let Some(expression) = PlSqlExpression::function(value) {
                    (CallOperand::SqlExpression(expression), Some(SqlOperandContext::CallExpression))
                } else {
                    let expression = PlSqlExpression::complete_scalar(value)?;
                    (CallOperand::SqlExpression(expression), Some(SqlOperandContext::ScalarFunction))
                }
            }
        };
        Some(Self { name, operand, sql_probe, syntax: value, offset: argument.span().start })
    }
}

#[derive(Clone, Copy)]
enum AssociatedArgument {
    Supplied(usize),
    Omitted,
}

enum CallAssociation {
    Matched(Vec<AssociatedArgument>),
    WrongArity,
    PositionalAfterNamed,
}

fn associate_call_arguments(
    arguments: &[CallArgument<'_>],
    parameters: &[ProcedureParameter],
) -> CallAssociation {
    if arguments.len() > parameters.len() {
        return CallAssociation::WrongArity;
    }
    let mut actual_by_formal = vec![AssociatedArgument::Omitted; parameters.len()];
    let mut seen_named = false;
    for (actual, argument) in arguments.iter().enumerate() {
        let formal = if let Some(name) = argument.name {
            seen_named = true;
            let Some(index) = parameters.iter().position(|parameter| parameter.name.eq_ignore_ascii_case(name)) else {
                return CallAssociation::WrongArity;
            };
            index
        } else if seen_named {
            return CallAssociation::PositionalAfterNamed;
        } else {
            actual
        };
        if matches!(actual_by_formal[formal], AssociatedArgument::Supplied(_)) {
            return CallAssociation::WrongArity;
        }
        actual_by_formal[formal] = AssociatedArgument::Supplied(actual);
    }
    if actual_by_formal.iter().zip(parameters).any(|(actual, formal)| {
        matches!(actual, AssociatedArgument::Omitted) && formal.default_argument == ParameterDefault::None
    }) {
        CallAssociation::WrongArity
    } else {
        CallAssociation::Matched(actual_by_formal)
    }
}

enum Statement<'a> {
    Block {
        label: Option<Label<'a>>,
        block: Block<'a>,
    },
    Set(Vec<Assignment<'a>>),
    Call(&'a Node, Vec<CallArgument<'a>>),
    Do(Vec<RoutineValue<'a>>),
    Return(RoutineValue<'a>),
    Signal(SignalStatement<'a>),
    Case(CaseStatement<'a>),
    Cursor {
        name: &'a [u8],
        action: CursorAction,
        targets: Vec<&'a [u8]>,
    },
    Sql {
        statement: &'a Node,
        targets: Vec<SqlTarget<'a>>,
    },
    If {
        condition: RoutineValue<'a>,
        body: Vec<Statement<'a>>,
        alternative: Vec<Statement<'a>>,
    },
    Loop {
        label: Option<Label<'a>>,
        condition: LoopCondition<'a>,
        body: Vec<Statement<'a>>,
    },
    LoopControl {
        label: &'a [u8],
        iterate: bool,
    },
}

enum SqlTarget<'a> {
    Local(&'a [u8]),
    UserVariable(&'a [u8]),
}

impl<'a> SqlTarget<'a> {
    fn decode(target: &'a Node) -> Option<Self> {
        match target.kind() {
            NodeKind::UserVariable | NodeKind::GetUserVariable => {
                host_variable_name(target, true).map(Self::UserVariable)
            }
            _ => identifier(target).map(Self::Local),
        }
    }
}

enum Assignment<'a> {
    Unqualified { name: &'a [u8], value: Option<&'a Node> },
    Setting { name: &'a [u8], scope: SettingScope, value: Option<RoutineValue<'a>> },
    TriggerField { row: TriggerRow, name: &'a [u8], value: RoutineValue<'a> },
}

enum RoutineValue<'a> {
    Scalar { input: Input<'a>, syntax: &'a Node },
    Sql { expression: PlSqlExpression<'a>, logical_type: Option<LogicalType> },
}

impl<'a> RoutineValue<'a> {
    fn decode(node: &'a Node) -> Option<Self> {
        Input::decode(node).map(|input| Self::Scalar { input, syntax: node })
            .or_else(|| PlSqlExpression::subquery(node)
                .map(|expression| Self::Sql { expression, logical_type: None }))
    }

    fn decode_with_function(node: &'a Node) -> Option<Self> {
        Self::decode(node).or_else(|| {
            let expression = if node.kind() == NodeKind::SystemVariable {
                PlSqlExpression::new(node)?
            } else {
                PlSqlExpression::function(node)?
            };
            Some(Self::Sql { expression, logical_type: None })
        })
    }

    fn decode_case_operand(node: &'a Node) -> Option<Self> {
        if strip_parentheses(node).kind() == NodeKind::DateLiteral {
            let expression = PlSqlExpression::local_scalar(node)?;
            Some(Self::Sql { expression, logical_type: Some(LogicalType::DATE) })
        } else {
            Self::decode_typed_value(node)
        }
    }

    fn decode_complete_scalar(node: &'a Node) -> Option<Self> {
        let expression = PlSqlExpression::complete_scalar(node)?;
        Some(Self::Sql { expression, logical_type: None })
    }

    fn decode_typed_value(node: &'a Node) -> Option<Self> {
        Self::decode_with_function(node).or_else(|| Self::decode_complete_scalar(node))
    }

    fn decode_setting(node: &'a Node, external: bool) -> Option<Self> {
        let value = if external {
            Self::decode_complete_scalar(node).or_else(|| Self::decode_with_function(node))
        } else {
            Self::decode_typed_value(node)
        };
        value.or_else(|| {
            let expression = PlSqlExpression::new(node)?;
            Some(Self::Sql { expression, logical_type: None })
        })
    }
}

impl<'a> Assignment<'a> {
    fn decode(assignment: &'a Node) -> Option<Self> {
        let target = assignment_target(assignment);
        let value = assignment_value(assignment);
        if let Some((row, name)) = trigger_field_reference(target) {
            let value = RoutineValue::decode(value).or_else(|| {
                let expression = PlSqlExpression::trigger_function(value)?;
                Some(RoutineValue::Sql { expression, logical_type: None })
            })?;
            return Some(Self::TriggerField { row, name, value });
        }
        let is_default = value.kind() == NodeKind::Default && target.kind() != NodeKind::UserVariable;
        let scope = match target.kind() {
            NodeKind::UserVariable => SettingScope::User,
            NodeKind::SystemVariable if setting_scope(assignment) == parser::VariableScope::Global => {
                SettingScope::Global
            }
            NodeKind::SystemVariable => SettingScope::Session,
            _ => return Some(Self::Unqualified {
                name: identifier(target)?,
                value: (!is_default).then_some(value),
            }),
        };
        let name = host_variable_name(target, scope == SettingScope::User)?;
        let value = if is_default {
            None
        } else {
            Some(RoutineValue::decode_setting(value, true)?)
        };
        Some(Self::Setting { name, scope, value })
    }
}

fn host_variable_name(target: &Node, user: bool) -> Option<&[u8]> {
    let name = variable_name(target).as_bytes();
    (!name.is_empty() && name.iter().all(|byte| byte.is_ascii_alphanumeric()
        || matches!(byte, b'_' | b'$')
        || (user && *byte == b'.'))).then_some(name)
}

struct Block<'a> {
    declarations: Vec<BlockDeclaration<'a>>,
    statements: Vec<Statement<'a>>,
}

// Classify the entire body before binding it. A caller can still select the
// existing compiler when any statement is outside this compiler's coverage.
impl<'a> Block<'a> {
    fn decode(node: &'a Node, depth: usize) -> Option<Self> {
        if node.kind() != NodeKind::PlBlock || depth >= 64 {
            return None;
        }
        let declarations = block_declarations(node)
            .iter()
            .map(|node| match node.kind() {
                NodeKind::PlDeclaration => {
                    Some(BlockDeclaration::Local(Declaration::decode(node)?))
                }
                NodeKind::PlCursor => {
                    let (name, query) = cursor_declaration(node)?;
                    is_supported_cursor_query(query)
                        .then_some(BlockDeclaration::Cursor(scoped_cursor_name(name)?, query))
                }
                NodeKind::PlConditionDeclaration => Some(BlockDeclaration::Condition(
                    identifier(condition_name(node))?,
                    condition_declaration_value(node),
                )),
                NodeKind::PlHandler => Some(BlockDeclaration::Handler {
                    continues: handler_continues(node),
                    conditions: handler_conditions(node),
                    body: Statement::decode_list(handler_body(node), depth + 1)?,
                }),
                _ => None,
            })
            .collect::<Option<_>>()?;
        let statements = Statement::decode_list(node, depth + 1)?;
        Some(Self {
            declarations,
            statements,
        })
    }
}

impl<'a> Statement<'a> {
    fn decode_list(node: &'a Node, depth: usize) -> Option<Vec<Self>> {
        if depth >= 64 {
            return None;
        }
        block_statements(node)
            .iter()
            .map(|statement| Self::decode(statement, depth))
            .collect()
    }

    fn decode(statement: &'a Node, depth: usize) -> Option<Self> {
        let (label, statement) = match statement.kind() {
            NodeKind::PlLabeledBlock | NodeKind::PlLabeledControl => {
                let start = identifier(block_label(statement))?;
                let end = if block_has_end_label(statement) {
                    Some(identifier(block_end_label(statement))?)
                } else {
                    None
                };
                (Some(Label { start, end }), labeled_body(statement))
            }
            _ => (None, statement),
        };
        match statement.kind() {
            NodeKind::PlBlock => Some(Self::Block {
                label,
                block: Block::decode(statement, depth)?,
            }),
            NodeKind::PlReturn => Some(Self::Return(RoutineValue::decode_typed_value(return_expression(statement))?)),
            NodeKind::PlDo => Some(Self::Do(do_expressions(statement).iter()
                .map(RoutineValue::decode_with_function).collect::<Option<_>>()?)),
            NodeKind::PlSignal | NodeKind::PlResignal => {
                Some(Self::Signal(SignalStatement::decode(statement)))
            }
            NodeKind::PlSql => {
                let targets = routine_sql_targets(statement)?;
                Some(Self::Sql {
                    statement,
                    targets: targets.iter().map(SqlTarget::decode).collect::<Option<_>>()?,
                })
            }
            NodeKind::VariableSet => {
                let assignments = setting_assignments(statement)
                    .iter()
                    .map(Assignment::decode)
                    .collect::<Option<_>>()?;
                Some(Self::Set(assignments))
            }
            NodeKind::PlCall => Some(Self::Call(
                statement,
                routine_call_arguments(statement).iter().map(CallArgument::decode).collect::<Option<_>>()?,
            )),
            NodeKind::PlOpen | NodeKind::PlFetch | NodeKind::PlClose => {
                let (action, targets) = match statement.kind() {
                    NodeKind::PlOpen => (CursorAction::Open, Vec::new()),
                    NodeKind::PlClose => (CursorAction::Close, Vec::new()),
                    _ => (
                        CursorAction::Fetch,
                        cursor_fetch_targets(statement)
                            .iter()
                            .map(identifier)
                            .collect::<Option<_>>()?,
                    ),
                };
                Some(Self::Cursor {
                    name: scoped_cursor_name(cursor_identifier(statement)?)?,
                    action,
                    targets,
                })
            }
            NodeKind::PlCase => Some(Self::Case(CaseStatement::decode(statement, depth + 1)?)),
            NodeKind::PlIf => {
                let alternative = if control_has_alternative(statement) {
                    Self::decode_list(control_alternative(statement), depth + 1)?
                } else {
                    Vec::new()
                };
                Some(Self::If {
                    condition: RoutineValue::decode_with_function(control_condition(statement))?,
                    body: Self::decode_list(control_body(statement), depth + 1)?,
                    alternative,
                })
            }
            NodeKind::PlWhile | NodeKind::PlLoop | NodeKind::PlRepeat => {
                let condition = match statement.kind() {
                    NodeKind::PlWhile => {
                        LoopCondition::While(RoutineValue::decode_with_function(control_condition(statement))?)
                    }
                    NodeKind::PlRepeat => {
                        LoopCondition::Until(RoutineValue::decode_with_function(control_condition(statement))?)
                    }
                    _ => LoopCondition::Always,
                };
                Some(Self::Loop {
                    label,
                    condition,
                    body: Self::decode_list(control_body(statement), depth + 1)?,
                })
            }
            NodeKind::PlLeave | NodeKind::PlIterate => Some(Self::LoopControl {
                label: identifier(loop_target(statement))?,
                iterate: statement.kind() == NodeKind::PlIterate,
            }),
            _ => None,
        }
    }
}

impl<'a> Declaration<'a> {
    fn decode(node: &'a Node) -> Option<Self> {
        if node.kind() != NodeKind::PlDeclaration {
            return None;
        }
        let node_type = declaration_type(node);
        if !matches!(node_type.kind(), NodeKind::DataType | NodeKind::EnumType | NodeKind::SetType) {
            return None;
        }
        let syntax = type_syntax(node_type);
        let lob = match syntax.name {
            TypeName::TinyText | TypeName::TinyBlob => Some(LobKind::Tiny),
            TypeName::Text | TypeName::Blob => Some(LobKind::Regular),
            TypeName::MediumText | TypeName::MediumBlob => Some(LobKind::Medium),
            TypeName::LongText | TypeName::LongBlob => Some(LobKind::Long),
            _ => None,
        };
        let integer = syntax.integer_declaration()
            .and_then(|input| input.map(IntegerDeclarationInput::bind).transpose());
        let declared_type = match integer {
            Ok(Some(integer_declaration)) => DeclaredType::Integer(Ok(integer_declaration)),
            Err(error) => DeclaredType::Integer(Err(error)),
            Ok(None) if syntax.name == TypeName::Bit && syntax.argument_count <= 1 => {
                DeclaredType::Bit(syntax.bit_width().and_then(|width| {
                    BitType::declare(width).ok_or(IntegerDeclarationError::DisplayWidthTooLarge)
                }))
            }
            Ok(None)
                if syntax.name == TypeName::Decimal && !syntax.is_unsigned && !syntax.zerofill =>
            {
                DeclaredType::Decimal {
                    precision: syntax.precision,
                    scale: syntax.scale,
                }
            }
            Ok(None)
                if matches!(syntax.name, TypeName::Float | TypeName::Double)
                    && !syntax.zerofill =>
            {
                DeclaredType::Floating(syntax.floating_declaration().transpose()?)
            }
            Ok(None) if lob.is_some() => {
                let kind = lob?;
                if syntax.binary || syntax.argument_count > usize::from(kind == LobKind::Regular) {
                    return None;
                }
                let binary = matches!(syntax.name, TypeName::TinyBlob | TypeName::Blob | TypeName::MediumBlob | TypeName::LongBlob);
                let kind = if kind == LobKind::Regular {
                    let width = StringDeclaration::width(syntax.string_length(0));
                    let bytes_per_unit = if binary { 1 } else { 4 };
                    LobKind::from_regular_width(width, std::num::NonZeroU32::new(bytes_per_unit)?)
                } else {
                    Ok(kind)
                };
                if binary {
                    if syntax.has_charset || syntax.has_collation {
                        return None;
                    }
                    DeclaredType::Blob(kind)
                } else {
                    if syntax.has_charset && sql_types::CharacterSet::from_sql_name(syntax.charset) != Some(sql_types::CharacterSet::Utf8mb4) {
                        return None;
                    }
                    let collation = if syntax.has_collation {
                        Some(TextCollation::from_sql_name(syntax.collation)?)
                    } else if syntax.has_charset {
                        Some(TextCollation::Utf8mb4GeneralCi)
                    } else {
                        None
                    };
                    DeclaredType::TextLob { kind, collation }
                }
            }
            Ok(None) if syntax.name == TypeName::Json => DeclaredType::Json,
            Ok(None) if syntax.name == TypeName::Geometry => DeclaredType::Geometry,
            Ok(None) if matches!(syntax.name, TypeName::Enum | TypeName::Set) => {
                DeclaredType::EnumSet(node_type)
            }
            Ok(None) => match syntax.string_declaration().map(|input| input.bind()) {
                Some(string_declaration) => {
                    if syntax.argument_count > 1 || (!string_declaration.fixed && syntax.argument_count != 1) {
                        return None;
                    }
                    let collation = if string_declaration.binary {
                        None
                    } else {
                        if (!string_declaration.fixed && string_declaration.width > 65_535)
                            || syntax.binary
                            || (syntax.has_charset && sql_types::CharacterSet::from_sql_name(syntax.charset) != Some(sql_types::CharacterSet::Utf8mb4))
                        {
                            return None;
                        }
                        if syntax.has_collation {
                            Some(TextCollation::from_sql_name(syntax.collation)?)
                        } else if syntax.has_charset {
                            Some(TextCollation::Utf8mb4GeneralCi)
                        } else {
                            None
                        }
                    };
                    DeclaredType::String { string_declaration, collation }
                }
                None => {
                    let temporal = parser::temporal_declaration(&syntax)
                        .map_err(TemporalDeclarationError::InvalidParameter)
                        .and_then(|declaration| declaration.map(|item| item.bind()
                            .map_err(TemporalDeclarationError::FractionalPrecisionTooLarge)).transpose());
                    DeclaredType::Temporal(temporal.transpose()?)
                }
            },
        };
        let names = declaration_names(node)
            .iter()
            .map(identifier)
            .collect::<Option<_>>()?;
        let default = if declaration_has_default(node) {
            let default = declaration_default(node);
            Some(RoutineValue::decode(default).or_else(|| {
                // DECLARE defaults are parsed as scalar expressions outside PL's SELECT wrapper.
                let expression = PlSqlExpression::new(default).filter(|expression| !expression.is_query())
                    .or_else(|| PlSqlExpression::complete_scalar(default))
                    .or_else(|| PlSqlExpression::function(default))?;
                Some(RoutineValue::Sql { expression, logical_type: None })
            })?)
        } else {
            None
        };
        Some(Self { names, declared_type, default })
    }
}

fn identifier(node: &Node) -> Option<&[u8]> {
    if !matches!(node.kind(), NodeKind::Ident | NodeKind::Column) || name_is_wildcard(node) {
        return None;
    }
    let [name] = name_parts(node) else {
        return None;
    };
    scoped_identifier(name.as_text())
}

fn scoped_identifier(name: &[u8]) -> Option<&[u8]> {
    // Longer PL identifiers belong to the existing identifier diagnostic path.
    (!name.is_empty() && name.len() <= 64 && name.is_ascii()).then_some(name)
}

fn strip_parentheses(mut node: &Node) -> &Node {
    while node.kind() == NodeKind::Parenthesized {
        node = parenthesized_expression(node);
    }
    node
}

impl<'a> Input<'a> {
    fn decode(node: &'a Node) -> Option<Self> {
        Self::decode_at(node, 0)
    }

    fn decode_at(node: &'a Node, depth: usize) -> Option<Self> {
        // Leave room for the enclosing comparison or assignment in the scalar program.
        if depth >= MAX_SCALAR_SOURCE_DEPTH {
            return None;
        }
        let node = strip_parentheses(node);
        if let Some((utc, precision)) = node.statement_timestamp() {
            return Some(Self::StatementTimestamp { utc, precision: FractionalSecondsPrecision::new(precision)? });
        }
        if let Some((operand, name)) = node.explicit_collation() {
            return Some(Self::Collate(
                Box::new(Self::decode_at(operand, depth + 1)?),
                TextCollation::from_sql_name(name)?,
            ));
        }
        if let Some(choice) = Choice::decode(node, depth + 1) {
            return Some(Self::Choice(Box::new(choice)));
        }
        if let Some(builtin) = TextBuiltin::decode(node, depth + 1) {
            return Some(Self::TextBuiltin(Box::new(builtin)));
        }
        if let Some(predicate) = Predicate::decode(node, depth + 1) {
            return Some(Self::Predicate(Box::new(predicate)));
        }
        if let Some([left, right]) = node.modulo_arguments() {
            return Some(Self::Arithmetic(
                IntegerOperation::Mod,
                Box::new([
                    Self::decode_at(left, depth + 1)?,
                    Self::decode_at(right, depth + 1)?,
                ]),
            ));
        }
        if let Some((operand, target)) = node.integer_cast() {
            return Some(Self::IntegerCast(
                target,
                Box::new(Self::decode_at(operand, depth + 1)?),
            ));
        }
        if let Some((operand, declaration)) = node.temporal_cast_syntax() {
            if let Ok(target) = declaration.bind() {
                return Some(Self::TemporalCast(
                    target,
                    Box::new(Self::decode_at(operand, depth + 1)?),
                ));
            }
        }
        if let Some(binary) = node.as_binary() {
            let operands = || {
                Some(Box::new([
                    Self::decode_at(binary.left(), depth + 1)?,
                    Self::decode_at(binary.right(), depth + 1)?,
                ]))
            };
            return Some(match binary.operator() {
                BinaryOperator::Add => Self::Arithmetic(IntegerOperation::Add, operands()?),
                BinaryOperator::Subtract => Self::Arithmetic(IntegerOperation::Sub, operands()?),
                BinaryOperator::Multiply => Self::Arithmetic(IntegerOperation::Mul, operands()?),
                BinaryOperator::IntegerDivide => {
                    Self::Arithmetic(IntegerOperation::Div, operands()?)
                }
                BinaryOperator::Modulo => Self::Arithmetic(IntegerOperation::Mod, operands()?),
                BinaryOperator::Divide => Self::Quotient(operands()?),
                BinaryOperator::BitAnd => Self::Bitwise(BitwiseOp::And, operands()?),
                BinaryOperator::BitOr => Self::Bitwise(BitwiseOp::Or, operands()?),
                BinaryOperator::BitXor => Self::Bitwise(BitwiseOp::Xor, operands()?),
                BinaryOperator::ShiftLeft => Self::Bitwise(BitwiseOp::LeftShift, operands()?),
                BinaryOperator::ShiftRight => Self::Bitwise(BitwiseOp::RightShift, operands()?),
                _ => return None,
            });
        }
        if let Some(name) = identifier(node) {
            return Some(Self::Variable(name));
        }
        if let Some((row, name)) = trigger_field_reference(node) {
            return Some(Self::TriggerField(row, name));
        }
        if node.kind() == NodeKind::Parameter {
            return Some(Self::Positional(placeholder_index(node)));
        }
        let bare_string = node.kind() == NodeKind::String;
        let bare_binary = matches!(node.kind(), NodeKind::HexString | NodeKind::BitString);
        let (node, sign) = match node.as_unary() {
            Some(unary) => {
                let operand = unary.operand();
                match unary.operator() {
                    UnaryOperator::Minus if operand.as_literal().is_some() => (operand, "-"),
                    UnaryOperator::Minus => {
                        return Some(Self::Negate(Box::new(Self::decode_at(
                            operand,
                            depth + 1,
                        )?)));
                    }
                    UnaryOperator::Plus => (operand, ""),
                    UnaryOperator::BitwiseNot => {
                        return Some(Self::InvertBits(Box::new(Self::decode_at(
                            operand,
                            depth + 1,
                        )?)));
                    }
                    _ => return None,
                }
            }
            None => (node, ""),
        };
        let literal = node.as_literal()?;
        let value = match literal.kind {
            LiteralKind::Null if sign.is_empty() => Value::Null,
            LiteralKind::Date if sign.is_empty() => return Some(Self::DateLiteral),
            LiteralKind::String if bare_string => {
                let text = std::str::from_utf8(literal.text).ok()?;
                return Some(Self::String(
                    literal.text,
                    u32::try_from(text.chars().count()).ok()?,
                ));
            }
            LiteralKind::Binary if bare_binary => {
                Value::Binary(decode_binary_literal(literal.text, literal.binary_notation).into())
            }
            LiteralKind::Decimal => {
                let value = std::str::from_utf8(literal.text).ok()?;
                Value::Decimal(Arc::new(
                    Decimal::from_sql_text(format!("{sign}{value}").as_bytes()).ok()?,
                ))
            }
            LiteralKind::Float => {
                let value = std::str::from_utf8(literal.text).ok()?.parse::<f64>().ok()?;
                if !value.is_finite() {
                    return None;
                }
                Value::Float64(if sign.is_empty() { value } else { -value })
            }
            LiteralKind::Integer | LiteralKind::Unsigned | LiteralKind::Boolean => {
                let magnitude = i128::from(literal.integer);
                return Some(Self::Integer(if sign == "-" {
                    -magnitude
                } else {
                    magnitude
                }));
            }
            _ => return None,
        };
        Some(Self::Literal(value))
    }
}

impl<'a> Predicate<'a> {
    fn decode(node: &'a Node, child_depth: usize) -> Option<Self> {
        let decode = |node| Input::decode_at(node, child_depth);
        if let Some(unary) = node.as_unary() {
            if unary.operator() == UnaryOperator::LogicalNot {
                return Some(Self::Not(decode(unary.operand())?));
            }
        }
        match node.kind() {
            NodeKind::Is => {
                let test = is_test(node).as_literal()?;
                let expected = match test.kind {
                    LiteralKind::Null => Truth::Unknown,
                    LiteralKind::Boolean if test.integer == 0 => Truth::False,
                    LiteralKind::Boolean => Truth::True,
                    _ => return None,
                };
                return Some(Self::Is {
                    subject: decode(predicate_subject(node))?,
                    expected,
                    negated: predicate_negated(node),
                });
            }
            NodeKind::Between => {
                return Some(Self::Between {
                    operands: [
                        decode(predicate_subject(node))?,
                        decode(between_lower(node))?,
                        decode(between_upper(node))?,
                    ],
                    negated: predicate_negated(node),
                });
            }
            NodeKind::In if membership_source(node) == MembershipSource::Expressions => {
                let members = membership_expressions(node)
                    .iter()
                    .map(decode)
                    .collect::<Option<Vec<_>>>()?;
                return Some(Self::In {
                    subject: decode(predicate_subject(node))?,
                    members,
                    negated: predicate_negated(node),
                });
            }
            _ => {}
        }
        let binary = node.as_binary()?;
        let logical = match binary.operator() {
            BinaryOperator::LogicalAnd => Some(LogicalOperator::And),
            BinaryOperator::LogicalOr => Some(LogicalOperator::Or),
            BinaryOperator::LogicalXor => Some(LogicalOperator::Xor),
            _ => None,
        };
        if let Some(operation) = logical {
            return Some(Self::Logical(
                operation,
                [decode(binary.left())?, decode(binary.right())?],
            ));
        }
        let comparison = match binary.operator() {
            BinaryOperator::Equal => Comparison::Eq,
            BinaryOperator::NotEqual => Comparison::Ne,
            BinaryOperator::Less => Comparison::Lt,
            BinaryOperator::LessEqual => Comparison::Le,
            BinaryOperator::Greater => Comparison::Gt,
            BinaryOperator::GreaterEqual => Comparison::Ge,
            BinaryOperator::NullSafeEqual => Comparison::NullSafeEq,
            _ => return None,
        };
        Some(Self::Compare(
            comparison,
            decode(binary.left())?,
            decode(binary.right())?,
        ))
    }
}

#[derive(Clone)]
struct Binding {
    slot: Slot,
    logical_type: LogicalType,
}

enum BoundAssignment {
    Scalar(Arc<PhysicalExpr>),
    Host(crate::SqlId, Box<[Arc<PhysicalExpr>]>),
}

struct TriggerBinding {
    local: Binding,
    writable: bool,
    field_index: usize,
}

#[derive(Default)]
struct TriggerBindings {
    by_name: HashMap<(TriggerRow, Vec<u8>), TriggerBinding>,
    fields: Vec<BoundTriggerField>,
}

impl TriggerBindings {
    fn bind(
        syntax: &Node, fields: &[TriggerField<'_>], row_start: Slot,
    ) -> Option<Self> {
        let available = fields.iter().enumerate().map(|(index, field)| {
            ((field.row, field.name.to_ascii_lowercase()), (index, field))
        }).collect::<HashMap<_, _>>();
        let mut bindings = Self::default();
        for (_, row, name) in trigger_field_references(syntax) {
            let key = (row, name.to_ascii_lowercase());
            if let std::collections::hash_map::Entry::Vacant(entry) = bindings.by_name.entry(key) {
                let &(field, declaration) = available.get(entry.key())?;
                let field_index = bindings.fields.len();
                entry.insert(TriggerBinding {
                    local: Binding { slot: row_start + field_index, logical_type: declaration.logical_type.clone() },
                    writable: declaration.writable,
                    field_index,
                });
                bindings.fields.push(BoundTriggerField { field, written: false });
            }
        }
        Some(bindings)
    }

    fn lookup(&self, row: TriggerRow, name: &[u8]) -> Result<&TriggerBinding, CompileError> {
        self.by_name.get(&(row, name.to_ascii_lowercase())).ok_or(CompileError::Unsupported)
    }

    fn write(&mut self, row: TriggerRow, name: &[u8]) -> Result<(Binding, usize), CompileError> {
        let field = self.lookup(row, name)?;
        if row == TriggerRow::Old || !field.writable {
            return Err(CompileError::Unsupported);
        }
        let (target, index) = (field.local.clone(), field.field_index);
        self.fields[index].written = true;
        Ok((target, index))
    }
}

struct BoundSqlExpression {
    sql: Vec<u8>,
    values: Box<[Arc<PhysicalExpr>]>,
    locals: Vec<Binding>,
}

struct BoundSqlValue {
    command: crate::SqlId,
    bindings: Box<[Arc<PhysicalExpr>]>,
    output: Option<LogicalType>,
}

#[derive(Clone)]
struct CaseOperand {
    value: Arc<PhysicalExpr>,
    logical_type: Option<LogicalType>,
    host_result: Option<crate::SqlId>,
}

#[derive(Default)]
struct Scope<'a> {
    variables: HashMap<Vec<u8>, Binding>,
    conditions: HashMap<Vec<u8>, &'a Node>,
    cursors: HashMap<Vec<u8>, CursorBinding>,
}

struct BoundHandler {
    conditions: Box<[Matcher]>,
    protected: Vec<(Range<Address>, Address)>,
    body: Range<Address>,
    depth: usize,
    continues: bool,
    exit: Address,
}

impl BoundHandler {
    fn into_handlers(self) -> impl Iterator<Item = Handler> {
        self.protected
            .into_iter()
            .map(move |(protected, after_statement)| Handler {
                protected,
                depth: self.depth,
                entry: self.body.start,
                body_end: self.body.end,
                resume: if self.continues {
                    after_statement
                } else {
                    self.exit
                },
                conditions: self.conditions.clone(),
            })
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum LabelKind {
    Block,
    Loop,
    HandlerWrappedLoop,
}

struct LabelScope<'a> {
    name: &'a [u8],
    kind: LabelKind,
    leaves: Vec<Address>,
    iterations: Vec<Address>,
}

struct CursorBinding {
    slot: Slot,
    open_command: crate::SqlId,
    bindings: Box<[Arc<PhysicalExpr>]>,
}

struct Binder<'a> {
    scopes: Vec<Scope<'a>>,
    slots: usize,
    instructions: Vec<Instruction>,
    enum_sets: Vec<EnumSetType>,
    options: CompileOptions<'a>,
    return_type: Option<LogicalType>,
    source: &'a [u8],
    sql_commands: Vec<BoundSql>,
    handlers: Vec<BoundHandler>,
    active_handlers: Vec<usize>,
    expanded_set_ranges: Vec<Range<Address>>,
    warning_scopes: Vec<WarningScope>,
    handler_depth: usize,
    labels: Vec<LabelScope<'a>>,
    visible_label_start: usize,
    closed_labels: Vec<(&'a [u8], LabelKind)>,
    first_use_error: Option<FirstUseError>,
    positional_types: &'a [LogicalType],
    trigger: TriggerBindings,
    package_reads: HashMap<Vec<u8>, Binding>,
    references_package_state: bool,
    references_session_state: bool,
    has_deferred_error: bool,
    unbound_package_functions: HashSet<*const Node>,
}

impl<'a> Binder<'a> {
    fn declare(&mut self, name: &[u8], logical_type: LogicalType) -> Result<Binding, CompileError> {
        let scope = &mut self
            .scopes
            .last_mut()
            .ok_or(CompileError::InvalidProgram)?
            .variables;
        let key = name.to_ascii_lowercase();
        if scope.contains_key(&key) {
            return Err(CompileError::DuplicateVariable(name.to_vec()));
        }
        let binding = Binding {
            slot: self.slots,
            logical_type,
        };
        scope.insert(key, binding.clone());
        self.slots += 1;
        Ok(binding)
    }

    fn lookup(&self, name: &[u8]) -> Option<Binding> {
        let key = name.to_ascii_lowercase();
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.variables.get(&key))
            .cloned()
    }

    fn lookup_input(&self, name: &[u8]) -> Option<Binding> {
        self.lookup(name).or_else(|| self.package_reads.get(&name.to_ascii_lowercase()).cloned())
    }

    fn input_type(&self, input: &Input<'_>) -> Result<Option<LogicalType>, CompileError> {
        match input {
            Input::EnumSetAsDouble(_) => Ok(Some(LogicalType::DOUBLE)),
            Input::Literal(Value::Float64(_)) => Ok(Some(LogicalType::DOUBLE)),
            Input::DateLiteral => Ok(Some(LogicalType::DATE)),
            Input::Positional(index) => self.positional_types.get(*index).cloned()
                .map(Some).ok_or(CompileError::Unsupported),
            Input::TriggerField(row, name) => Ok(Some(self.trigger.lookup(*row, name)?.local.logical_type.clone())),
            Input::Variable(name) => self
                .lookup_input(name)
                .map(|binding| Some(binding.logical_type))
                .ok_or_else(|| CompileError::UnknownSource(name.to_vec())),
            Input::Literal(Value::Binary(bytes)) => {
                Ok(Some(LogicalType::varbinary(BinaryStringType {
                    max_bytes: u32::try_from(bytes.len()).map_err(|_| CompileError::Unsupported)?,
                    coercibility: CollationCoercibility::Coercible,
                })))
            }
            Input::String(_, max_chars) => Ok(Some(LogicalType::varchar(CharacterType {
                max_chars: *max_chars,
                text: self.connection_text(CollationCoercibility::Coercible)?,
            }))),
            Input::Collate(operand, collation) => {
                let source = self.input_type(operand)?.ok_or(CompileError::Unsupported)?;
                let mut character_type = source.as_character().ok_or(CompileError::Unsupported)?;
                character_type.text = TextType::utf8mb4(*collation, CollationCoercibility::Explicit);
                Ok(Some(if source.id() == Id::Char {
                    LogicalType::char(character_type)
                } else {
                    LogicalType::varchar(character_type)
                }))
            }
            Input::Arithmetic(operation, operands) => Ok(self
                .arithmetic_operation(*operation, operands)?
                .1
                .value_type()),
            Input::Quotient(operands) => Ok(self.quotient_operation(operands)?.1.value_type()),
            Input::Choice(choice) => Ok(self.choice_type(choice)?.value_type()),
            Input::TextBuiltin(builtin) => self.text_builtin_type(builtin).map(Some),
            Input::Bitwise(..) | Input::InvertBits(_) => Ok(Some(LogicalType::UNSIGNED_BIGINT)),
            Input::Predicate(_) => Ok(Some(LogicalType::BIGINT)),
            Input::Negate(operand) => {
                let input_type = self.input_type(operand)?;
                Ok(Some(match input_type.as_ref().and_then(LogicalType::as_floating) {
                    Some(floating_type) => LogicalType::floating(FloatingType::computed(
                        FloatingWidth::Double, floating_type.scale(),
                    )),
                    _ => LogicalType::BIGINT,
                }))
            }
            Input::IntegerCast(integer_type, _) => Ok(Some(LogicalType::integer(*integer_type))),
            Input::TemporalCast(temporal_type, _) => Ok(Some(LogicalType::temporal(*temporal_type))),
            Input::StatementTimestamp { precision, .. } => Ok(Some(LogicalType::temporal(TemporalType::DateTime(*precision)))),
            _ => Ok(None),
        }
    }

    fn connection_text(
        &self,
        coercibility: CollationCoercibility,
    ) -> Result<TextType, CompileError> {
        self.options
            .connection_collation
            .map(|collation| TextType::utf8mb4(collation, coercibility))
            .ok_or(CompileError::Unsupported)
    }

    fn string_argument_type(&self, input: &Input<'_>) -> Result<Option<StringType>, CompileError> {
        let string_type = match self.choice_operand_type(input)? {
            ChoiceType::String { string_type, .. } => string_type,
            ChoiceType::Numeric(ArithmeticType::Null) => return Ok(None),
            ChoiceType::Numeric(ArithmeticType::Integer(integer_type)) => {
                let max_chars = match integer_type {
                    IntegerType::Signed(width) => (width.unsigned_max() >> 1).ilog10() + 2,
                    IntegerType::Unsigned(width) => width.unsigned_max().ilog10() + 1,
                };
                StringType::Text(CharacterType {
                    max_chars,
                    text: self.connection_text(CollationCoercibility::Numeric)?,
                })
            }
            ChoiceType::Bit(_)
            | ChoiceType::Temporal(_)
            | ChoiceType::Numeric(ArithmeticType::Decimal(_) | ArithmeticType::Floating(_)) => {
                return Err(CompileError::Unsupported)
            }
        };
        Ok(Some(string_type))
    }

    fn text_builtin_type(&self, builtin: &TextBuiltin<'_>) -> Result<LogicalType, CompileError> {
        let result = match builtin {
            TextBuiltin::Length { .. } => return Ok(LogicalType::BIGINT),
            TextBuiltin::Substring { input, .. } => self.string_argument_type(input)?,
            TextBuiltin::Concat(inputs) => {
                let mut result: Option<StringType> = None;
                for input in inputs {
                    if let Some(argument_type) = self.string_argument_type(input)? {
                        result = Some(match result {
                            None => argument_type,
                            Some(previous) => previous.merge(argument_type, |left, right| {
                                left.saturating_add(right)
                                    .min(CharacterType::MAX_BYTES as u32)
                            })?,
                        });
                    }
                }
                result
            }
        };
        // String functions with only untyped NULL operands have binary metadata.
        let mut string_type = result.unwrap_or(StringType::Binary(BinaryStringType {
            max_bytes: 0,
            coercibility: CollationCoercibility::Ignorable,
        }));
        if let StringType::Text(text) = &mut string_type {
            if text.text.coercibility == CollationCoercibility::Numeric {
                text.text.coercibility = CollationCoercibility::Coercible;
            }
        }
        Ok(string_type.logical_type())
    }

    fn bind_string_argument(
        &mut self,
        input: &Input<'_>,
        binary: bool,
    ) -> Result<Arc<PhysicalExpr>, CompileError> {
        if let Some(lob_type) = self.input_type(input)?.filter(|logical_type| logical_type.is_lob()) {
            let value = self.bind_input(input, Some(&lob_type))?;
            return if binary && lob_type.as_text_lob().is_some() {
                physical_expr(Expr::ToBinary(value))
            } else {
                Ok(value)
            };
        }
        let operand_type = self.choice_operand_type(input)?.value_type();
        let convert = match &operand_type {
            Some(logical_type) if logical_type.is_floating() || matches!(logical_type.id(), Id::Decimal | Id::Bit) => {
                return Err(CompileError::Unsupported);
            }
            Some(logical_type) if logical_type.is_integer() => true,
            Some(logical_type) if logical_type.as_character().is_some() => binary,
            _ => false,
        };
        let input = self.bind_input(input, operand_type.as_ref())?;
        if !convert {
            return Ok(input);
        }
        let expression = if binary {
            Expr::ToBinary(input)
        } else {
            let target = self.connection_text(CollationCoercibility::Coercible)?;
            Expr::ToUtf8Text { input, target }
        };
        physical_expr(expression)
    }

    fn bind_text_builtin(
        &mut self,
        builtin: &TextBuiltin<'_>,
        result_type: LogicalType,
    ) -> Result<Expr, CompileError> {
        if let TextBuiltin::Length { input, characters } = builtin {
            let input = self.bind_string_argument(input, false)?;
            return Ok(if *characters {
                Expr::CharacterLength(input)
            } else {
                Expr::ByteLength(input)
            });
        }
        let string_type = StringType::from_logical_type(&result_type).ok_or(CompileError::InvalidProgram)?;
        let binary = matches!(string_type, StringType::Binary(_));
        let text_type = string_type.text_type();
        Ok(match builtin {
            TextBuiltin::Substring {
                input,
                position,
                length,
            } => Expr::Substring {
                input: self.bind_string_argument(input, binary)?,
                position: self.bind_input(position, Some(&LogicalType::BIGINT))?,
                length: length
                    .as_ref()
                    .map(|input| self.bind_input(input, Some(&LogicalType::BIGINT)))
                    .transpose()?,
                text_type,
            },
            TextBuiltin::Concat(inputs) => Expr::Concat {
                inputs: inputs
                    .iter()
                    .map(|input| self.bind_string_argument(input, binary))
                    .collect::<Result<_, _>>()?,
                text_type,
                max_bytes: CharacterType::MAX_BYTES,
            },
            TextBuiltin::Length { .. } => return Err(CompileError::InvalidProgram),
        })
    }

    fn arithmetic_operation(
        &self,
        operation: IntegerOperation,
        operands: &[Input<'_>; 2],
    ) -> Result<(BinaryOp, ArithmeticType), CompileError> {
        let [left_operand, right_operand] = operands;
        let left = self.arithmetic_operand_type(left_operand)?;
        let right = self.arithmetic_operand_type(right_operand)?;
        if matches!(left, ArithmeticType::Floating(_)) || matches!(right, ArithmeticType::Floating(_)) {
            let operation = match operation {
                IntegerOperation::Add => FloatingOperation::Add,
                IntegerOperation::Sub => FloatingOperation::Sub,
                IntegerOperation::Mul => FloatingOperation::Mul,
                _ => return Err(CompileError::Unsupported),
            };
            return Ok(self.floating_operation(operation, left, right));
        }
        if matches!(left, ArithmeticType::Decimal(_)) || matches!(right, ArithmeticType::Decimal(_))
        {
            let left = Self::decimal_arithmetic_type(left_operand, left);
            let right = Self::decimal_arithmetic_type(right_operand, right);
            let (operation, result) = match operation {
                IntegerOperation::Add => (DecimalOp::Add, left.add_sub(right)),
                IntegerOperation::Sub => (DecimalOp::Sub, left.add_sub(right)),
                IntegerOperation::Mul => (DecimalOp::Mul, left.multiply(right)),
                _ => return Err(CompileError::Unsupported),
            };
            let decimal_arithmetic_type = result.map_err(|_| CompileError::Unsupported)?;
            return Ok((
                BinaryOp::Decimal(operation, decimal_arithmetic_type.calculation_type()),
                ArithmeticType::Decimal(decimal_arithmetic_type),
            ));
        }
        let is_unsigned =
            |arithmetic_type| matches!(arithmetic_type, ArithmeticType::Integer(IntegerType::Unsigned(_)));
        let unsigned = match operation {
            IntegerOperation::Mod => is_unsigned(left),
            IntegerOperation::Sub if self.options.no_unsigned_subtraction => false,
            _ => is_unsigned(left) || is_unsigned(right),
        };
        let zero = self.options.division_by_zero;
        if unsigned {
            let operator = if operation == IntegerOperation::Div
                && (self.bit_operand_type(left_operand)?.is_some()
                    || self.bit_operand_type(right_operand)?.is_some())
            {
                BinaryOp::BitDivision(zero)
            } else {
                BinaryOp::Unsigned(operation, zero)
            };
            return Ok((
                operator,
                ArithmeticType::Integer(IntegerType::Unsigned(IntegerWidth::Bits64)),
            ));
        }
        let operation = match operation {
            IntegerOperation::Add => BinaryOp::AddSigned,
            IntegerOperation::Sub => BinaryOp::SubSigned,
            IntegerOperation::Mul => BinaryOp::MulSigned,
            IntegerOperation::Div => BinaryOp::DivSigned(zero),
            IntegerOperation::Mod => BinaryOp::ModSigned(zero),
        };
        Ok((
            operation,
            ArithmeticType::Integer(IntegerType::Signed(IntegerWidth::Bits64)),
        ))
    }

    fn floating_operation(
        &self,
        operation: FloatingOperation,
        left: ArithmeticType,
        right: ArithmeticType,
    ) -> (BinaryOp, ArithmeticType) {
        let scale = left.scale().zip(right.scale()).and_then(|(left, right)| {
            if matches!(operation, FloatingOperation::Div) {
                left.max(right).checked_add(self.options.div_precision_increment?)
            } else {
                Some(left.max(right))
            }
        });
        (
            BinaryOp::Floating(operation, self.options.division_by_zero),
            ArithmeticType::Floating(FloatingType::computed(FloatingWidth::Double, scale)),
        )
    }

    fn quotient_operation(
        &self,
        operands: &[Input<'_>; 2],
    ) -> Result<(BinaryOp, ArithmeticType), CompileError> {
        let [numerator, denominator] = operands;
        let left = self.arithmetic_operand_type(numerator)?;
        let right = self.arithmetic_operand_type(denominator)?;
        if matches!(left, ArithmeticType::Floating(_)) || matches!(right, ArithmeticType::Floating(_)) {
            return Ok(self.floating_operation(FloatingOperation::Div, left, right));
        }
        let left = Self::decimal_arithmetic_type(numerator, left);
        let right = Self::decimal_arithmetic_type(denominator, right);
        let increment = self
            .options
            .div_precision_increment
            .ok_or(CompileError::Unsupported)?;
        let decimal_arithmetic_type = left.divide(right, increment).map_err(|_| CompileError::Unsupported)?;
        Ok((
            BinaryOp::Decimal(
                DecimalOp::DivTruncate(self.options.division_by_zero),
                decimal_arithmetic_type.calculation_type(),
            ),
            ArithmeticType::Decimal(decimal_arithmetic_type),
        ))
    }

    fn arithmetic_operand_type(&self, input: &Input<'_>) -> Result<ArithmeticType, CompileError> {
        match self.choice_operand_type(input)? {
            ChoiceType::Numeric(arithmetic_type) => Ok(arithmetic_type),
            ChoiceType::Bit(_) => Ok(ArithmeticType::Integer(IntegerType::Unsigned(IntegerWidth::Bits64))),
            ChoiceType::String { .. } | ChoiceType::Temporal(_) => Err(CompileError::Unsupported),
        }
    }

    fn bit_operand_type(&self, input: &Input<'_>) -> Result<Option<BitType>, CompileError> {
        if matches!(input, Input::Variable(_) | Input::Choice(_)) {
            if let Some(bit_type) = self.input_type(input)?.as_ref().and_then(LogicalType::as_bit) {
                return Ok(Some(bit_type));
            }
        }
        Ok(None)
    }

    fn decimal_arithmetic_type(input: &Input<'_>, arithmetic_type: ArithmeticType) -> DecimalArithmeticType {
        let digits = match (input, arithmetic_type) {
            (_, ArithmeticType::Decimal(decimal_arithmetic_type)) => return decimal_arithmetic_type,
            (Input::Integer(value), _) => value.unsigned_abs().checked_ilog10().unwrap_or(0) + 1,
            (_, ArithmeticType::Integer(IntegerType::Signed(width))) => {
                (width.unsigned_max() >> 1).ilog10() + 1
            }
            (_, ArithmeticType::Integer(IntegerType::Unsigned(width))) => {
                width.unsigned_max().ilog10() + 1
            }
            (_, ArithmeticType::Null) => 1,
            (_, ArithmeticType::Floating(_)) => unreachable!("floating arithmetic has a separate type"),
        };
        DecimalType::new(digits as u8, 0)
            .expect("integer precision fits DECIMAL")
            .into()
    }

    fn choice_type(&self, choice: &Choice<'_>) -> Result<ChoiceType, CompileError> {
        match choice {
            Choice::Case {
                arms, otherwise, ..
            } => self.merge_choice_types(arms.iter().map(|arm| &arm[1]).chain(otherwise.as_ref()), false),
            Choice::FirstNonNull { values, is_ifnull } => {
                let choice_type = self.merge_choice_types(values.iter(), *is_ifnull)?;
                // IFNULL promotes the string type class to VARCHAR, while COALESCE merges types.
                Ok(match choice_type {
                    ChoiceType::String { string_type, .. } if *is_ifnull => {
                        ChoiceType::String { string_type, fixed: false }
                    }
                    _ => choice_type,
                })
            }
        }
    }

    fn choice_operand_type(&self, input: &Input<'_>) -> Result<ChoiceType, CompileError> {
        let numeric = match input {
            Input::Literal(Value::Decimal(value)) => {
                ArithmeticType::Decimal(value.exact_type().into())
            }
            Input::Arithmetic(operation, operands) => {
                self.arithmetic_operation(*operation, operands)?.1
            }
            Input::Quotient(operands) => self.quotient_operation(operands)?.1,
            Input::Choice(choice) => return self.choice_type(choice),
            _ => {
                let operand_type = match self.input_type(input)? {
                    Some(logical_type) => Some(logical_type),
                    None => self.integer_operand_type(input)?,
                };
                match operand_type {
                    Some(actual) if let Some(character_type) = actual.as_character() => {
                        return Ok(ChoiceType::String {
                            string_type: StringType::Text(character_type),
                            fixed: actual.id() == Id::Char,
                        })
                    }
                    Some(actual) if let Some(binary_string_type) = actual.as_binary() => {
                        return Ok(ChoiceType::String {
                            string_type: StringType::Binary(binary_string_type),
                            fixed: actual.id() == Id::Binary,
                        })
                    }
                    Some(actual) if let Some(decimal_type) = actual.as_decimal() => {
                        ArithmeticType::Decimal(decimal_type.into())
                    }
                    Some(actual) if let Some(integer_type) = actual.as_integer() => {
                        ArithmeticType::Integer(integer_type)
                    }
                    Some(actual) if let Some(floating_type) = actual.as_floating() => {
                        ArithmeticType::Floating(floating_type)
                    }
                    Some(actual) if let Some(bit_type) = actual.as_bit() => return Ok(ChoiceType::Bit(bit_type)),
                    Some(actual) if let Some(temporal_type) = actual.as_temporal() => {
                        return Ok(ChoiceType::Temporal(temporal_type))
                    }
                    None => ArithmeticType::Null,
                    Some(logical_type) if logical_type.id() == Id::Null => ArithmeticType::Null,
                    _ => return Err(CompileError::Unsupported),
                }
            }
        };
        Ok(ChoiceType::Numeric(numeric))
    }

    fn merge_choice_types<'b>(
        &self,
        values: impl Iterator<Item = &'b Input<'b>>,
        is_ifnull: bool,
    ) -> Result<ChoiceType, CompileError> {
        let mut result = ArithmeticType::Null;
        let mut decimal = None;
        let mut string: Option<StringType> = None;
        let mut bit: Option<BitType> = None;
        let mut temporal: Option<TemporalType> = None;
        let mut all_strings_fixed = true;
        let mut floating = None;
        let mut result_scale = Some(0);
        for value in values {
            let operand_type = match self.choice_operand_type(value)? {
                ChoiceType::String { string_type, fixed } => {
                    all_strings_fixed &= fixed;
                    string = Some(match string {
                        Some(previous) => previous.merge(string_type, u32::max)?,
                        None => string_type,
                    });
                    continue;
                }
                ChoiceType::Numeric(arithmetic_type) => arithmetic_type,
                ChoiceType::Bit(bit_type) => {
                    if bit.is_none_or(|previous| previous.width() < bit_type.width()) {
                        bit = Some(bit_type);
                    }
                    continue;
                }
                ChoiceType::Temporal(temporal_type) => {
                    temporal = Some(match temporal {
                        Some(previous) => previous
                            .common_choice_type(temporal_type)
                            .ok_or(CompileError::Unsupported)?,
                        None => temporal_type,
                    });
                    continue;
                }
            };
            result_scale = result_scale.zip(operand_type.scale()).map(|(previous, next)| previous.max(next));
            match operand_type {
                ArithmeticType::Null => continue,
                ArithmeticType::Floating(floating_type) => {
                    if floating.is_none() || floating_type.width == FloatingWidth::Double {
                        floating = Some(floating_type.width);
                    }
                    continue;
                }
                _ => {}
            }
            let bound = Self::decimal_arithmetic_type(value, operand_type);
            result = Self::merge_exact_choice(result, operand_type, &mut decimal, bound)?;
        }
        if let Some(temporal_type) = temporal {
            return if string.is_none()
                && bit.is_none()
                && floating.is_none()
                && matches!(result, ArithmeticType::Null)
            {
                Ok(ChoiceType::Temporal(temporal_type))
            } else {
                Err(CompileError::Unsupported)
            };
        }
        if let Some(bit_type) = bit {
            if string.is_some() {
                return Err(CompileError::Unsupported);
            }
            if floating.is_none() && matches!(result, ArithmeticType::Null) {
                return Ok(ChoiceType::Bit(bit_type));
            }
            if is_ifnull && matches!(result, ArithmeticType::Integer(IntegerType::Signed(_))) {
                // IFNULL uses BIGINT for BIT paired with any signed integer.
                result = ArithmeticType::Integer(IntegerType::Signed(IntegerWidth::Bits64));
            } else {
                let width = IntegerWidth::Bits64;
                let arithmetic_type = ArithmeticType::Integer(IntegerType::Unsigned(width));
                let digits = width.unsigned_max().ilog10() + 1;
                let bound = DecimalType::new(digits as u8, 0).expect("BIGINT fits DECIMAL").into();
                result = Self::merge_exact_choice(result, arithmetic_type, &mut decimal, bound)?;
            }
        }
        if let Some(width) = floating {
            if string.is_some()
                || (is_ifnull && width == FloatingWidth::Single
                    && matches!(result, ArithmeticType::Decimal(_)))
            {
                return Err(CompileError::Unsupported);
            }
            let width = if is_ifnull && matches!(result, ArithmeticType::Null) {
                width
            } else {
                FloatingWidth::Double
            };
            return Ok(ChoiceType::Numeric(ArithmeticType::Floating(FloatingType::computed(
                width, result_scale,
            ))));
        }
        match (string, result) {
            (Some(string_type), ArithmeticType::Null) => Ok(ChoiceType::String {
                string_type,
                fixed: all_strings_fixed,
            }),
            (Some(_), _) => Err(CompileError::Unsupported),
            (None, ArithmeticType::Decimal(_)) => Ok(ChoiceType::Numeric(ArithmeticType::Decimal(
                decimal.ok_or(CompileError::InvalidProgram)?,
            ))),
            (None, arithmetic_type) => Ok(ChoiceType::Numeric(arithmetic_type)),
        }
    }

    fn merge_exact_choice(
        result: ArithmeticType,
        arithmetic_type: ArithmeticType,
        decimal: &mut Option<DecimalArithmeticType>,
        bound: DecimalArithmeticType,
    ) -> Result<ArithmeticType, CompileError> {
        *decimal = Some(match *decimal {
            Some(previous) => bound
                .choice(previous)
                .map_err(|_| CompileError::Unsupported)?,
            None => bound,
        });
        Ok(match (result, arithmetic_type) {
            (ArithmeticType::Null, arithmetic_type) => arithmetic_type,
            (ArithmeticType::Integer(left), ArithmeticType::Integer(right)) => {
                use IntegerType::{Signed, Unsigned};
                match (left, right) {
                    (Signed(left), Signed(right)) => {
                        ArithmeticType::Integer(Signed(if left as u8 >= right as u8 {
                            left
                        } else {
                            right
                        }))
                    }
                    (Unsigned(left), Unsigned(right)) => {
                        ArithmeticType::Integer(Unsigned(if left as u8 >= right as u8 {
                            left
                        } else {
                            right
                        }))
                    }
                    (Signed(_), Unsigned(IntegerWidth::Bits64))
                    | (Unsigned(IntegerWidth::Bits64), Signed(_)) => {
                        ArithmeticType::Decimal(bound)
                    }
                    _ => ArithmeticType::Integer(Signed(IntegerWidth::Bits64)),
                }
            }
            _ => ArithmeticType::Decimal(bound),
        })
    }

    fn bind_choice_value(
        &mut self,
        input: &Input<'_>,
        target: ChoiceType,
    ) -> Result<Arc<PhysicalExpr>, CompileError> {
        let source = self.choice_operand_type(input)?;
        let id = self.bind_input(input, source.value_type().as_ref())?;
        let (source_type, bit) = match source {
            ChoiceType::Numeric(arithmetic_type) => (Some(arithmetic_type), false),
            ChoiceType::Bit(_) => (Some(ArithmeticType::Integer(IntegerType::Unsigned(IntegerWidth::Bits64))), true),
            ChoiceType::String { .. } | ChoiceType::Temporal(_) => (None, false),
        };
        let (Some(source_type), ChoiceType::Numeric(target)) = (source_type, target) else {
            return self.coerce_compatible_value(id, source.value_type().as_ref(), target.value_type().as_ref());
        };
        let convert = match (source_type, target) {
            (source, ArithmeticType::Floating(target)) if target.width == FloatingWidth::Double => {
                return self.widen_to_double(id, source.value_type().as_ref());
            }
            (ArithmeticType::Integer(_), ArithmeticType::Decimal(_)) => Expr::IntegerToDecimal(id),
            (
                ArithmeticType::Integer(IntegerType::Unsigned(_)),
                ArithmeticType::Integer(IntegerType::Signed(_)),
            ) => Expr::ReinterpretInteger {
                input: id,
                signed: true,
            },
            (_, ArithmeticType::Integer(IntegerType::Unsigned(_))) if bit => {
                Expr::ReinterpretInteger { input: id, signed: false }
            }
            _ => return Ok(id),
        };
        physical_expr(convert)
    }

    fn bind_case_operand(
        &mut self,
        input: &Input<'_>,
        choice_type: ChoiceType,
    ) -> Result<Arc<PhysicalExpr>, CompileError> {
        match choice_type {
            ChoiceType::Temporal(_) => self.bind_input(input, self.input_type(input)?.as_ref()),
            ChoiceType::Numeric(ArithmeticType::Floating(_)) => self.bind_numeric_value(input).map(|(id, _)| id),
            _ => self.bind_choice_value(input, choice_type),
        }
    }

    fn has_bit_operand<'b>(
        &self,
        operands: impl IntoIterator<Item = &'b Input<'b>>,
    ) -> Result<bool, CompileError> {
        for operand in operands {
            if self.bit_operand_type(operand)?.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn numeric_comparison_type(&self, input: &Input<'_>) -> Result<Option<LogicalType>, CompileError> {
        let choice_type = self.choice_operand_type(input)?;
        match choice_type {
            ChoiceType::Numeric(_) | ChoiceType::Bit(_) => Ok(choice_type.value_type()),
            ChoiceType::String { .. } | ChoiceType::Temporal(_) => Err(CompileError::Unsupported),
        }
    }

    fn bind_numeric_comparison_value(&mut self, input: &Input<'_>) -> Result<Arc<PhysicalExpr>, CompileError> {
        let logical_type = self.numeric_comparison_type(input)?;
        self.bind_input(input, logical_type.as_ref())
    }

    fn coerce_numeric_comparison(
        &mut self,
        id: Arc<PhysicalExpr>,
        input_type: Option<&LogicalType>,
        domain: NumericComparison,
    ) -> Result<Arc<PhysicalExpr>, CompileError> {
        match domain {
            NumericComparison::Double => self.widen_to_double(id, input_type),
            NumericComparison::Decimal
                if input_type.is_some_and(|logical_type| logical_type.is_integer() || logical_type.id() == Id::Bit) =>
            {
                physical_expr(Expr::IntegerToDecimal(id))
            }
            _ => Ok(id),
        }
    }

    fn numeric_comparison_pair(
        &mut self,
        comparison: Comparison,
        left: (Arc<PhysicalExpr>, Option<&LogicalType>),
        right: (Arc<PhysicalExpr>, Option<&LogicalType>),
        fixed_scale: Option<u8>,
    ) -> Result<(BinaryOp, Arc<PhysicalExpr>, Arc<PhysicalExpr>), CompileError> {
        let domain = NumericComparison::for_type(left.1).max(NumericComparison::for_type(right.1));
        let operator = fixed_scale.map_or(BinaryOp::Compare(comparison), |scale| {
            BinaryOp::CompareFixedDouble(comparison, scale)
        });
        let left = self.coerce_numeric_comparison(left.0, left.1, domain)?;
        let right = self.coerce_numeric_comparison(right.0, right.1, domain)?;
        Ok((operator, left, right))
    }

    fn bind_choice(&mut self, choice: &Choice<'_>, choice_type: ChoiceType) -> Result<Expr, CompileError> {
        match choice {
            Choice::Case {
                selector,
                arms,
                otherwise,
            } => {
                let fixed_scales = if let Some(input) = selector {
                    arms.iter().map(|arm| self.fixed_double_scale(input, &arm[0]))
                        .collect::<Result<Vec<_>, _>>()?
                } else {
                    Vec::new()
                };
                let (selector, selector_type) = if let Some(input) = selector {
                    let comparisons = std::iter::once(input).chain(arms.iter().map(|arm| &arm[0]));
                    let (id, comparison_type) = if self.has_bit_operand(comparisons.clone())? {
                        // Each WHEN chooses its comparison domain against the original selector.
                        (self.bind_numeric_comparison_value(input)?, None)
                    } else {
                        let choice_type = self.merge_choice_types(comparisons, false)?;
                        (self.bind_case_operand(input, choice_type)?, Some(choice_type))
                    };
                    (
                        Some(CaseSelector {
                            input: id,
                            collation: comparison_type.and_then(ChoiceType::text_type).map(|text| text.collation),
                        }),
                        comparison_type,
                    )
                } else {
                    (None, None)
                };
                let arms = arms
                    .iter()
                    .map(|[condition, value]| {
                        Ok((
                            if let Some(selector_type) = selector_type {
                                self.bind_case_operand(condition, selector_type)?
                            } else if selector.is_some() {
                                self.bind_numeric_comparison_value(condition)?
                            } else {
                                self.bind_condition(condition)?
                            },
                            self.bind_choice_value(value, choice_type)?,
                        ))
                    })
                    .collect::<Result<Vec<_>, CompileError>>()?;
                let otherwise = otherwise
                    .as_ref()
                    .map(|value| self.bind_choice_value(value, choice_type))
                    .transpose()?;
                Ok(Expr::Case {
                    selector,
                    arms,
                    otherwise,
                    text_type: choice_type.text_type(),
                    fixed_scales,
                })
            }
            Choice::FirstNonNull { values, .. } => Ok(Expr::FirstNonNull {
                inputs: values
                    .iter()
                    .map(|value| self.bind_choice_value(value, choice_type))
                    .collect::<Result<_, _>>()?,
                text_type: choice_type.text_type(),
            }),
        }
    }

    fn check_input_type(target: Option<&LogicalType>, source: &LogicalType) -> Result<(), CompileError> {
        let Some(target) = target else { return Ok(()) };
        let compatible = match target.id() {
            Id::Null | Id::EnumInner | Id::SetInner => false,
            Id::Float | Id::UnsignedFloat | Id::Double | Id::UnsignedDouble
            | Id::Enum | Id::Set => target == source,
            Id::Char | Id::Varchar | Id::TinyText | Id::Text | Id::MediumText | Id::LongText =>
                source.text_type().is_some(),
            Id::Binary | Id::Varbinary | Id::TinyBlob | Id::Blob | Id::MediumBlob | Id::LongBlob =>
                source.is_binary_string(),
            Id::TinyInt | Id::SmallInt | Id::MediumInt | Id::Integer | Id::BigInt =>
                matches!(source.as_integer(), Some(IntegerType::Signed(_))),
            Id::UnsignedTinyInt | Id::UnsignedSmallInt | Id::UnsignedMediumInt | Id::UnsignedInteger
            | Id::UnsignedBigInt => matches!(source.as_integer(), Some(IntegerType::Unsigned(_))),
            Id::Date | Id::DateTime | Id::Time | Id::Timestamp | Id::Year
            | Id::Json | Id::Geometry | Id::Decimal | Id::Bit => target.id() == source.id(),
        };
        compatible.then_some(()).ok_or(CompileError::Unsupported)
    }

    fn integer_operand_type(&self, input: &Input<'_>) -> Result<Option<LogicalType>, CompileError> {
        match input {
            Input::Integer(value) if i64::try_from(*value).is_ok() => Ok(Some(LogicalType::BIGINT)),
            Input::Integer(value) if u64::try_from(*value).is_ok() => Ok(Some(LogicalType::UNSIGNED_BIGINT)),
            Input::Literal(Value::Null) => Ok(None),
            _ => match self.input_type(input)? {
                Some(logical_type) if logical_type.is_integer() || logical_type.id() == Id::Bit => {
                    Ok(Some(logical_type))
                }
                _ => Err(CompileError::Unsupported),
            },
        }
    }

    fn bind_integer_operand(&mut self, input: &Input<'_>) -> Result<Arc<PhysicalExpr>, CompileError> {
        let logical_type = self.integer_operand_type(input)?;
        self.bind_input(input, logical_type.as_ref())
    }

    fn bind_as_double(&mut self, input: &Input<'_>) -> Result<Arc<PhysicalExpr>, CompileError> {
        let (id, source) = self.bind_numeric_value(input)?;
        self.widen_to_double(id, source.as_ref())
    }

    fn bind_numeric_value(
        &mut self,
        input: &Input<'_>,
    ) -> Result<(Arc<PhysicalExpr>, Option<LogicalType>), CompileError> {
        let source = self.arithmetic_operand_type(input)?.value_type();
        let id = self.bind_arithmetic_input(input, source.as_ref())?;
        Ok((id, source))
    }

    fn bind_arithmetic_input(
        &mut self,
        input: &Input<'_>,
        input_type: Option<&LogicalType>,
    ) -> Result<Arc<PhysicalExpr>, CompileError> {
        if let Some(bit_type) = self.bit_operand_type(input)? {
            let input = self.bind_input(input, Some(&LogicalType::bit(bit_type)))?;
            return physical_expr(Expr::ReinterpretInteger { input, signed: false });
        }
        self.bind_input(input, input_type)
    }

    fn widen_to_double(&mut self, input: Arc<PhysicalExpr>, source: Option<&LogicalType>) -> Result<Arc<PhysicalExpr>, CompileError> {
        if matches!(source.map(LogicalType::id), Some(Id::Double | Id::UnsignedDouble)) {
            Ok(input)
        } else {
            physical_expr(Expr::ToDouble(input))
        }
    }

    fn bind_arithmetic_values(
        &mut self,
        operation: BinaryOp,
        operands: &[Input<'_>; 2],
    ) -> Result<Expr, CompileError> {
        let [left, right] = operands;
        let (left, right) = if matches!(operation, BinaryOp::Floating(..)) {
            (self.bind_as_double(left)?, self.bind_as_double(right)?)
        } else {
            let left_type = self.arithmetic_operand_type(left)?.value_type();
            let right_type = self.arithmetic_operand_type(right)?.value_type();
            (
                self.bind_arithmetic_input(left, left_type.as_ref())?,
                self.bind_arithmetic_input(right, right_type.as_ref())?,
            )
        };
        Ok(Expr::Binary(operation, left, right))
    }

    fn bind_input(
        &mut self,
        input: &Input<'_>,
        target: Option<&LogicalType>,
    ) -> Result<Arc<PhysicalExpr>, CompileError> {
        let expression = match input {
            Input::EnumSetAsDouble(slot) => {
                Self::check_input_type(target, &LogicalType::DOUBLE)?;
                Expr::ToDouble(PhysicalExpr::input(scalar::InputSlot(*slot)))
            }
            Input::Variable(name) => {
                let binding = self
                    .lookup_input(name)
                    .ok_or_else(|| CompileError::UnknownSource(name.to_vec()))?;
                Self::check_input_type(target, &binding.logical_type)?;
                Expr::Input(scalar::InputSlot(binding.slot))
            }
            Input::Positional(index) => {
                let parameter_type = self.positional_types.get(*index).ok_or(CompileError::Unsupported)?;
                Self::check_input_type(target, parameter_type)?;
                Expr::Input(scalar::InputSlot(*index))
            }
            Input::TriggerField(row, name) => {
                let binding = &self.trigger.lookup(*row, name)?.local;
                Self::check_input_type(target, &binding.logical_type)?;
                Expr::Input(scalar::InputSlot(binding.slot))
            }
            Input::DateLiteral => return Err(CompileError::Unsupported),
            Input::Literal(value) => {
                if let Some(input_type) = self.input_type(input)? {
                    Self::check_input_type(target, &input_type)?;
                } else if !value.is_null()
                    && (target.is_some_and(|target_type| target_type.is_integer() || target_type.id() == Id::Bit)
                        || target.and_then(StringType::from_logical_type).is_some())
                {
                    return Err(CompileError::Unsupported);
                }
                Expr::Constant(value.clone())
            }
            Input::String(bytes, _) => {
                let input_type = self.input_type(input)?.filter(|logical_type| logical_type.id() == Id::Varchar)
                    .ok_or(CompileError::InvalidProgram)?;
                let source = input_type.as_character().ok_or(CompileError::InvalidProgram)?;
                Self::check_input_type(target, &input_type)?;
                Expr::Constant(Value::Text(Arc::from(*bytes), source.text))
            }
            Input::Collate(operand, _) => {
                let input_type = self.input_type(input)?.ok_or(CompileError::InvalidProgram)?;
                let source = input_type.as_character().ok_or(CompileError::InvalidProgram)?;
                Self::check_input_type(target, &input_type)?;
                Expr::ToUtf8Text {
                    input: self.bind_input(operand, Some(&input_type))?,
                    target: source.text,
                }
            }
            Input::TextBuiltin(builtin) => {
                let result_type = self.text_builtin_type(builtin)?;
                Self::check_input_type(target, &result_type)?;
                self.bind_text_builtin(builtin, result_type)?
            }
            Input::Predicate(predicate) => {
                Self::check_input_type(target, &LogicalType::BIGINT)?;
                self.bind_predicate(predicate)?
            }
            Input::Choice(choice) => {
                let choice_type = self.choice_type(choice)?;
                if let Some(result_type) = choice_type.value_type() {
                    Self::check_input_type(target, &result_type)?;
                }
                self.bind_choice(choice, choice_type)?
            }
            Input::Arithmetic(operation, operands) => {
                let (operation, arithmetic_type) = self.arithmetic_operation(*operation, operands)?;
                Self::check_input_type(
                    target,
                    &arithmetic_type.value_type().ok_or(CompileError::InvalidProgram)?,
                )?;
                self.bind_arithmetic_values(operation, operands)?
            }
            Input::Quotient(operands) => {
                let (operation, arithmetic_type) = self.quotient_operation(operands)?;
                Self::check_input_type(target, &arithmetic_type.value_type().ok_or(CompileError::InvalidProgram)?)?;
                self.bind_arithmetic_values(operation, operands)?
            }
            Input::Bitwise(operation, operands) => {
                Self::check_input_type(target, &LogicalType::UNSIGNED_BIGINT)?;
                let [left, right] = operands.as_ref();
                let left = self.bind_integer_operand(left)?;
                let right = self.bind_integer_operand(right)?;
                Expr::Binary(BinaryOp::Bitwise(*operation), left, right)
            }
            Input::InvertBits(input) => {
                Self::check_input_type(target, &LogicalType::UNSIGNED_BIGINT)?;
                Expr::InvertBits(self.bind_integer_operand(input)?)
            }
            Input::Negate(operand) => {
                let input_type = self.input_type(input)?.ok_or(CompileError::InvalidProgram)?;
                Self::check_input_type(target, &input_type)?;
                if input_type.is_floating() {
                    Expr::NegateDouble(self.bind_as_double(operand)?)
                } else if self.bit_operand_type(operand)?.is_some() {
                    Expr::NegateInteger(self.bind_input(operand, None)?)
                } else {
                    Expr::NegateInteger(self.bind_input(operand, Some(&LogicalType::BIGINT))?)
                }
            }
            Input::IntegerCast(integer_type, input) => {
                Self::check_input_type(target, &LogicalType::integer(*integer_type))?;
                Expr::ReinterpretInteger {
                    input: self.bind_integer_operand(input)?,
                    signed: matches!(integer_type, IntegerType::Signed(_)),
                }
            }
            Input::TemporalCast(temporal_type, input) => {
                Self::check_input_type(target, &LogicalType::temporal(*temporal_type))?;
                Expr::AssignTemporal {
                    input: self.bind_temporal_input(input, *temporal_type)?,
                    target: *temporal_type,
                    mode: FractionalSecondsMode::Round,
                    dates: self.options.date_representation,
                    overflow: self.options.overflow,
                }
            }
            Input::StatementTimestamp { utc, precision } => {
                Self::check_input_type(target, &LogicalType::temporal(TemporalType::DateTime(*precision)))?;
                Expr::StatementTimestamp { utc: *utc, precision: *precision, dates: self.options.date_representation }
            }
            Input::Integer(value) => Expr::Constant(match target {
                Some(logical_type)
                    if logical_type.is_temporal()
                        || matches!(
                            logical_type.id(),
                            Id::Varchar | Id::Varbinary | Id::Char | Id::Binary | Id::Bit
                        ) =>
                {
                    return Err(CompileError::Unsupported)
                }
                Some(logical_type) if let Some(IntegerType::Signed(_)) = logical_type.as_integer() => {
                    Value::Signed((*value).try_into().map_err(|_| CompileError::Unsupported)?)
                }
                Some(logical_type) if let Some(IntegerType::Unsigned(_)) = logical_type.as_integer() => {
                    Value::Unsigned((*value).try_into().map_err(|_| CompileError::Unsupported)?)
                }
                _ => Value::Decimal(Arc::new(Decimal::from_integer(*value))),
            }),
        };
        physical_expr(expression)
    }

    fn bind_assignment(
        &mut self,
        input: &Input<'_>,
        target: LogicalType,
    ) -> Result<Arc<PhysicalExpr>, CompileError> {
        if let Some(id) = target.as_enum_set() {
            return self.bind_enum_set_assignment(input, id);
        }
        let source = self.input_type(input)?;
        let input_id = match (target.id(), source.as_ref().and_then(LogicalType::as_enum_set)) {
            (_, Some(id)) if target.text_type().is_some() => self.bind_enum_set_text(input, id)?,
            _ if target.is_binary_string() => self.bind_string_argument(input, true)?,
            (Id::Char, _) => self.bind_string_argument(input, false)?,
            _ if target.is_floating() => {
                let (input, source) = self.bind_numeric_assignment_input(input, &target)?;
                if source.as_ref() == Some(&target) {
                    return Ok(input);
                }
                input
            }
            (Id::Decimal, _) if matches!(input, Input::Integer(_)) => {
                self.bind_input(input, Some(&target))?
            }
            _ if target.is_integer() || matches!(target.id(), Id::Decimal | Id::Bit) => {
                self.bind_numeric_assignment_input(input, &target)?.0
            }
            _ if let Some(temporal_type) = target.as_temporal() => self.bind_temporal_input(input, temporal_type)?,
            _ => self.bind_input(input, Some(&target))?,
        };
        let overflow = self.options.overflow;
        let expression = match target.id() {
            Id::Char if let Some(width) = target.as_character() => {
                if source.as_ref() == Some(&target) {
                    // An already resolved CHAR of the same width and collation is copied as is.
                    return Ok(input_id);
                }
                Expr::AssignCharacter {
                    input: input_id,
                    target: width,
                    overflow,
                    assignment: CharacterAssignment::Fixed {
                        pad: self.options.pad_char_to_full_length,
                    },
                }
            }
            _ if let Some(target) = target.as_temporal() => Expr::AssignTemporal {
                input: input_id,
                target,
                mode: self.options.fractional_seconds_mode,
                dates: self.options.date_representation,
                overflow,
            },
            _ => Expr::assignment(input_id, &target, overflow).ok_or(CompileError::Unsupported)?,
        };
        physical_expr(expression)
    }

    fn enum_set(&self, id: EnumSetId) -> Result<EnumSetType, CompileError> {
        id.resolve(&self.enum_sets).cloned().ok_or(CompileError::InvalidProgram)
    }

    fn bind_enum_set_text(&mut self, input: &Input<'_>, id: EnumSetId) -> Result<Arc<PhysicalExpr>, CompileError> {
        let source = self.enum_set(id)?;
        let text_type = TextType::utf8mb4(source.collation(), CollationCoercibility::Implicit);
        let input = self.bind_input(input, Some(&LogicalType::enum_set(id)))?;
        physical_expr(Expr::EnumSetToText { input, source, text_type })
    }

    fn bind_enum_set_assignment(&mut self, input: &Input<'_>, id: EnumSetId) -> Result<Arc<PhysicalExpr>, CompileError> {
        let target = self.enum_set(id)?;
        let input = match self.input_type(input)? {
            Some(source) if let Some(domain) = source.as_enum_set() => {
                if self.enum_set(domain)? == target {
                    return self.bind_input(input, Some(&source));
                }
                self.bind_enum_set_text(input, domain)?
            }
            Some(source) if source.is_integer() || source.as_character().is_some() =>
                self.bind_input(input, Some(&source))?,
            None if matches!(input, Input::Literal(Value::Null)) => return self.bind_input(input, None),
            None if matches!(input, Input::Integer(_)) => self.bind_integer_operand(input)?,
            _ => return Err(CompileError::Unsupported),
        };
        physical_expr(Expr::CastEnumSet { input, target, overflow: self.options.overflow })
    }

    fn bind_temporal_input(
        &mut self,
        input: &Input<'_>,
        target: TemporalType,
    ) -> Result<Arc<PhysicalExpr>, CompileError> {
        let expected = match self.input_type(input)?.as_ref().and_then(LogicalType::as_temporal) {
            Some(source) if target.converts_from_without_context(source)
                || target.converts_using_time_zone(source)
                || target.converts_using_statement_date(source) => source,
            _ => target,
        };
        self.bind_input(input, Some(&LogicalType::temporal(expected)))
    }

    fn bind_numeric_assignment_input(
        &mut self,
        input: &Input<'_>,
        target: &LogicalType,
    ) -> Result<(Arc<PhysicalExpr>, Option<LogicalType>), CompileError> {
        let source = self.input_type(input)?;
        match &source {
            Some(source_type) if source_type.id() == Id::Bit => Ok((self.bind_input(input, source.as_ref())?, source)),
            Some(source_type) if target.id() == Id::Bit
                && source_type.as_binary().is_some_and(|binary| binary.max_bytes <= 8)
                && !matches!(input, Input::Literal(Value::Binary(bytes)) if bytes.is_empty()) =>
            {
                Ok((self.bind_input(input, source.as_ref())?, source))
            }
            Some(source_type) if target.id() == Id::Bit && source_type.is_floating() => Err(CompileError::Unsupported),
            _ => self.bind_numeric_value(input),
        }
    }

    fn bind_local(&mut self, declaration: Declaration<'a>) -> Result<(), CompileError> {
        let before = self.instructions.len();
        let logical_type = match declaration.declared_type {
            DeclaredType::Bit(Ok(bit_type)) => LogicalType::bit(bit_type),
            DeclaredType::Bit(Err(IntegerDeclarationError::DisplayWidthTooLarge)) => {
                return Err(CompileError::DisplayWidthTooLarge {
                    name: declaration.names[0].to_vec(),
                    limit: u64::from(BitType::MAX_WIDTH),
                });
            }
            DeclaredType::Bit(Err(IntegerDeclarationError::InvalidParameter(text)))
            | DeclaredType::Integer(Err(IntegerDeclarationError::InvalidParameter(text)))
            | DeclaredType::Floating(Err(IntegerDeclarationError::InvalidParameter(text))) => {
                return Err(CompileError::InvalidIntegerParameter(text.to_vec()));
            }
            DeclaredType::Temporal(Ok(temporal_type)) => LogicalType::temporal(temporal_type),
            DeclaredType::Temporal(Err(TemporalDeclarationError::FractionalPrecisionTooLarge(precision))) => {
                return Err(CompileError::TemporalPrecisionTooLarge {
                    name: declaration.names[0].to_vec(), precision,
                });
            }
            DeclaredType::Temporal(Err(TemporalDeclarationError::InvalidParameter(error))) => {
                return Err(match error {
                    IntegerDeclarationError::InvalidParameter(value) => {
                        CompileError::InvalidIntegerParameter(value.to_vec())
                    }
                    _ => CompileError::Unsupported,
                });
            }
            DeclaredType::Floating(Err(IntegerDeclarationError::DisplayWidthTooLarge)) => {
                return Err(CompileError::Unsupported);
            }
            DeclaredType::Floating(Ok(floating)) => {
                match floating.scale.filter(|_| self.options.convert_real_type_to_decimal) {
                    Some(scale) => {
                        if floating.unsigned {
                            return Err(CompileError::Unsupported);
                        }
                        LogicalType::decimal(DecimalType::declare(floating.precision, scale).map_err(|error| {
                            CompileError::Declaration {
                                name: declaration.names[0].to_vec(),
                                precision: floating.precision,
                                scale,
                                error,
                            }
                        })?)
                    }
                    None => LogicalType::floating(floating.bind().map_err(|error| CompileError::FloatingDeclaration {
                        name: declaration.names[0].to_vec(),
                        scale: floating.scale,
                        error,
                    })?),
                }
            }
            DeclaredType::Decimal { precision, scale } => {
                LogicalType::decimal(DecimalType::declare(precision, scale).map_err(|error| {
                    CompileError::Declaration {
                        name: declaration.names[0].to_vec(),
                        precision,
                        scale,
                        error,
                    }
                })?)
            }
            DeclaredType::String { string_declaration, collation } => {
                let collation = if string_declaration.binary {
                    None
                } else {
                    Some(collation.or(self.options.connection_collation).ok_or(CompileError::Unsupported)?)
                };
                if let Some(limit) = string_declaration.exceeded_limit() {
                    return Err(CompileError::StringWidthTooLarge {
                        name: declaration.names[0].to_vec(),
                        limit,
                    });
                }
                match collation {
                    Some(collation) => {
                        let character = CharacterType {
                            max_chars: string_declaration.width,
                            text: TextType::utf8mb4(collation, CollationCoercibility::Implicit),
                        };
                        if string_declaration.fixed {
                            LogicalType::char(character)
                        } else {
                            LogicalType::varchar(character)
                        }
                    }
                    None => {
                        let binary = BinaryStringType {
                            max_bytes: string_declaration.width,
                            coercibility: CollationCoercibility::Implicit,
                        };
                        if string_declaration.fixed {
                            LogicalType::binary(binary)
                        } else {
                            LogicalType::varbinary(binary)
                        }
                    }
                }
            }
            DeclaredType::Integer(Ok(declaration)) => LogicalType::integer(declaration.integer_type),
            DeclaredType::TextLob { kind: Ok(kind), collation } => LogicalType::text(TextLobType {
                kind,
                text: TextType::utf8mb4(
                    collation.or(self.options.connection_collation).ok_or(CompileError::Unsupported)?,
                    CollationCoercibility::Implicit,
                ),
            }),
            DeclaredType::Blob(Ok(kind)) => LogicalType::blob(kind),
            DeclaredType::Json => LogicalType::JSON,
            DeclaredType::Geometry => LogicalType::GEOMETRY,
            DeclaredType::EnumSet(syntax) => {
                let definition = (self.options.local_enum_set)(syntax, declaration.names[0])
                    .ok_or(CompileError::Unsupported)?;
                let id = EnumSetId {
                    kind: definition.kind(),
                    index: u32::try_from(self.enum_sets.len()).map_err(|_| CompileError::Unsupported)?,
                };
                self.enum_sets.push(definition);
                LogicalType::enum_set(id)
            }
            DeclaredType::TextLob { kind: Err(limit), .. } | DeclaredType::Blob(Err(limit)) => {
                return Err(CompileError::StringWidthTooLarge {
                    name: declaration.names[0].to_vec(),
                    limit,
                });
            }
            DeclaredType::Integer(Err(IntegerDeclarationError::DisplayWidthTooLarge)) => {
                return Err(CompileError::DisplayWidthTooLarge {
                    name: declaration.names[0].to_vec(),
                    limit: INTEGER_DISPLAY_WIDTH_LIMIT as u64,
                });
            }
        };
        let assignment = match &declaration.default {
            Some(value) => self.bind_assignment_value(value, logical_type.clone(), false)?,
            None => BoundAssignment::Scalar(PhysicalExpr::constant(Value::Null)),
        };
        for name in declaration.names {
            let binding = self.declare(name, logical_type.clone())?;
            self.emit_assignment(&assignment, binding.slot);
        }
        let after = self.instructions.len();
        if after - before > 1 {
            let requests = (before..after).filter(|&index| matches!(self.instructions[index], Instruction::Sql { .. }))
                .collect::<Vec<_>>();
            self.finish_sql_warnings(before, &requests);
        }
        self.protect(before..self.instructions.len(), self.instructions.len());
        Ok(())
    }

    fn bind_block(&mut self, block: Block<'a>) -> Result<(), CompileError> {
        self.scopes.push(Scope::default());
        let depth = self.scopes.len();
        let start = self.instructions.len();
        let enclosing_count = self.active_handlers.len();
        let mut handlers = Vec::new();
        let mut skip_handlers = None;
        let mut declared_cursor = false;
        for declaration in block.declarations {
            match declaration {
                BlockDeclaration::Local(local) if skip_handlers.is_none() && !declared_cursor => {
                    self.bind_local(local)?
                }
                BlockDeclaration::Condition(name, node)
                    if skip_handlers.is_none() && !declared_cursor =>
                {
                    let scope = self.scopes.last_mut().ok_or(CompileError::InvalidProgram)?;
                    if scope
                        .conditions
                        .insert(name.to_ascii_lowercase(), node)
                        .is_some()
                    {
                        return Err(CompileError::DuplicateCondition(name.to_vec()));
                    }
                }
                BlockDeclaration::Cursor(name, query) if skip_handlers.is_none() => {
                    self.declare_cursor(name, query)?;
                    declared_cursor = true;
                }
                BlockDeclaration::Cursor(..) => return Err(CompileError::Unsupported),
                BlockDeclaration::Local(_) | BlockDeclaration::Condition(..)
                    if skip_handlers.is_none() =>
                {
                    return Err(CompileError::Unsupported);
                }
                BlockDeclaration::Handler {
                    continues,
                    conditions,
                    body,
                } => {
                    let declarations_end = *skip_handlers.get_or_insert_with(|| {
                        let position = self.instructions.len();
                        self.instructions.push(Instruction::Jump(0));
                        position
                    });
                    let entry = self.instructions.len();
                    self.scopes.push(Scope::default());
                    self.handler_depth += 1;
                    let visible_label_start = self.visible_label_start;
                    self.visible_label_start = self.labels.len();
                    self.bind_statements(body)?;
                    self.visible_label_start = visible_label_start;
                    self.handler_depth -= 1;
                    self.scopes.pop();
                    self.instructions.push(Instruction::EndHandler);
                    let mut filters = Vec::with_capacity(conditions.len());
                    for condition in conditions {
                        let matcher = self.bind_matcher(condition)?;
                        if filters.contains(&matcher)
                            || handlers.iter().any(|&index: &usize| {
                                self.handlers[index].conditions.contains(&matcher)
                            })
                        {
                            return Err(CompileError::DuplicateHandler);
                        }
                        filters.push(matcher);
                    }
                    let protected = if !continues && start < declarations_end {
                        vec![(start..declarations_end, declarations_end)]
                    } else {
                        Vec::new()
                    };
                    handlers.push(self.handlers.len());
                    self.handlers.push(BoundHandler {
                        conditions: filters.into_boxed_slice(),
                        protected,
                        body: entry..self.instructions.len(),
                        depth,
                        continues,
                        exit: 0,
                    });
                }
                _ => return Err(CompileError::DeclarationAfterHandler),
            }
        }
        if let Some(skip) = skip_handlers {
            self.instructions[skip] = Instruction::Jump(self.instructions.len());
        }
        self.active_handlers.extend(handlers.iter().copied());
        self.bind_statements(block.statements)?;
        self.active_handlers.truncate(enclosing_count);
        for index in handlers {
            self.handlers[index].exit = self.instructions.len();
        }
        self.scopes.pop();
        Ok(())
    }

    fn lookup_condition(&self, name: &[u8]) -> Result<&'a Node, CompileError> {
        let key = name.to_ascii_lowercase();
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.conditions.get(&key).copied())
            .ok_or_else(|| CompileError::UnknownCondition(name.to_vec()))
    }

    fn bind_sqlstate(node: &Node) -> Result<[u8; 5], CompileError> {
        let state = condition_sqlstate(node);
        <[u8; 5]>::try_from(state)
            .ok()
            .filter(|state| {
                !state.starts_with(b"00")
                    && state
                        .iter()
                        .all(|byte| byte.is_ascii_digit() || byte.is_ascii_uppercase())
            })
            .ok_or_else(|| CompileError::BadSqlState(state.to_vec()))
    }

    fn bind_matcher(&self, node: &Node) -> Result<Matcher, CompileError> {
        let node = match node.kind() {
            NodeKind::SqlException => return Ok(Matcher::Exception),
            NodeKind::SqlWarning => return Ok(Matcher::Warning),
            NodeKind::SqlNotFound => return Ok(Matcher::NotFound),
            NodeKind::Ident => self.lookup_condition(node.as_text())?,
            NodeKind::PlCondition => node,
            _ => return Err(CompileError::InvalidProgram),
        };
        if condition_is_sqlstate(node) {
            Self::bind_sqlstate(node).map(Matcher::SqlState)
        } else {
            Ok(Matcher::ErrorNumber(condition_error_code(node) as u32))
        }
    }

    fn bind_signal(&mut self, statement: SignalStatement<'a>) -> Result<(), CompileError> {
        let inactive_resignal = statement.resignal && self.handler_depth == 0;
        if inactive_resignal && statement.condition.is_none() {
            // Without an explicit condition, the legacy diagnostic precedes SET item binding.
            self.emit_deferred_error(DeferredStatementError::InactiveResignal);
            return Ok(());
        }
        let has_attributes = statement.items.iter()
            .any(|item| !matches!(signal_item_name(item), "MYSQL_ERRNO" | "MESSAGE_TEXT"));
        let sqlstate = statement
            .condition
            .map(|node| {
                let node = if node.kind() == NodeKind::Ident {
                    self.lookup_condition(node.as_text())?
                } else {
                    node
                };
                if !condition_is_sqlstate(node) {
                    return Err(CompileError::InvalidSignalCondition);
                }
                Self::bind_sqlstate(node)
            })
            .transpose()?;
        let (mut errno, mut text) = (None, None);
        let mut attributes = HashSet::new();
        for item in statement.items {
            let value = signal_item_expression(item);
            let (destination, name) = match signal_item_name(item) {
                "MYSQL_ERRNO" => (&mut errno, "MYSQL_ERRNO"),
                "MESSAGE_TEXT" => (&mut text, "MESSAGE_TEXT"),
                name => {
                    if !attributes.insert(name) {
                        return Err(CompileError::Unsupported);
                    }
                    self.bind_signal_attribute(value)?;
                    continue;
                }
            };
            if destination.replace(value).is_some() {
                if has_attributes || inactive_resignal {
                    return Err(CompileError::Unsupported);
                }
                return Err(CompileError::DuplicateSignalItem(name));
            }
        }
        if inactive_resignal {
            // An explicit condition caused the legacy resolver to validate the SET items.
            for value in [errno, text].into_iter().flatten() {
                self.bind_signal_attribute(value)?;
            }
            self.emit_deferred_error(DeferredStatementError::InactiveResignal);
            return Ok(());
        }
        let native_errno = if let Some(node) = errno {
            self.signal_integer(node)?
        } else {
            None
        };
        let native_message = text.and_then(native_signal_message);
        let first_request = self.instructions.len();
        let (mysql_errno, message) =
            if (errno.is_none() || native_errno.is_some()) && (text.is_none() || native_message.is_some()) {
                let int32 = LogicalType::INTEGER;
                (
                    native_errno.as_ref().map(|value| self.bind_input(value, Some(&int32))).transpose()?,
                    native_message.map(|value| PhysicalExpr::constant(value)),
                )
            } else {
                // The SQL conversion of MYSQL_ERRNO must finish before MESSAGE_TEXT is read.
                (
                    errno.map(|node| self.bind_signal_value(node, SignalValueKind::ErrorNumber)).transpose()?,
                    text.map(|node| self.bind_signal_value(node, SignalValueKind::MessageText)).transpose()?,
                )
            };
        let requests = first_request..self.instructions.len();

        let target = if statement.resignal {
            SignalTarget::Resignal(sqlstate)
        } else {
            SignalTarget::Signal(sqlstate.ok_or(CompileError::InvalidProgram)?)
        };
        self.instructions
            .push(Instruction::SignalFromExpressions(SignalOperands {
                target,
                mysql_errno,
                message,
                invalid_item_code: self.options.invalid_signal_item_code,
            }));
        self.defer_sql_warnings(first_request, &requests.collect::<Vec<_>>());
        Ok(())
    }

    fn emit_deferred_error(&mut self, error: DeferredStatementError) {
        self.instructions.push(Instruction::Raise((self.options.deferred_condition)(error)));
        self.has_deferred_error = true;
    }

    // The diagnostic executor consumes only MYSQL_ERRNO and MESSAGE_TEXT.
    // Resolve the other attributes for name checking and routine metadata.
    fn bind_signal_attribute(&mut self, node: &Node) -> Result<(), CompileError> {
        match node.kind() {
            NodeKind::UserVariable => {
                host_variable_name(node, true).ok_or(CompileError::Unsupported)?;
                self.references_session_state = true;
            }
            NodeKind::SystemVariable => {
                let name = host_variable_name(node, false).ok_or(CompileError::Unsupported)?;
                let scope = match variable_scope(node) {
                    parser::VariableScope::Default | parser::VariableScope::Session =>
                        VariableArgumentScope::SessionSystem,
                    parser::VariableScope::Global => VariableArgumentScope::GlobalSystem,
                };
                if !(self.options.system_variable_exists)(name)
                    || (self.options.session_argument_type)(name, scope).is_none()
                {
                    return Err(CompileError::Unsupported);
                }
                self.references_session_state = true;
            }
            _ => {
                if let Some(name) = identifier(node) {
                    if self.lookup(name).is_none() {
                        self.options.package_scope.and_then(|scope| (scope.variable)(name))
                            .ok_or(CompileError::Unsupported)?;
                        self.references_package_state = true;
                    }
                } else if let Some((row, name)) = trigger_field_reference(node) {
                    self.trigger.lookup(row, name)?;
                } else if !matches!(Input::decode(node), Some(Input::Literal(_) | Input::Integer(_) | Input::String(..))) {
                    return Err(CompileError::Unsupported);
                }
            }
        }
        Ok(())
    }

    fn signal_integer(&self, node: &'a Node) -> Result<Option<Input<'a>>, CompileError> {
        let Some(input) = native_signal_integer(node) else {
            return Ok(None);
        };
        if matches!(&input, Input::Variable(name) if self.lookup(name).is_none()) {
            return Ok(None);
        }
        if let Some(input_type) = self.input_type(&input)? {
            if !matches!(input_type.as_integer(), Some(IntegerType::Signed(width)) if width != IntegerWidth::Bits64) {
                return Ok(None);
            }
        }
        Ok(Some(input))
    }

    fn bind_signal_value(&mut self, node: &'a Node, kind: SignalValueKind) -> Result<Arc<PhysicalExpr>, CompileError> {
        if node.kind() == NodeKind::SystemVariable && !(self.options.system_variable_exists)(variable_name(node).as_bytes()) {
            return Err(CompileError::Unsupported);
        }
        let unbound_name = identifier(node).filter(|name| self.lookup(name).is_none());
        let package = unbound_name
            .and_then(|name| self.options.package_scope.and_then(|scope| (scope.variable)(name)));
        let (sql, values, inputs, requires_function) = if package.is_some() {
            (Vec::new(), Vec::new().into_boxed_slice(), Vec::new(), false)
        } else if let Some(name) = unbound_name {
            let sql = self.bind_bare_signal_function(name)?;
            (sql, Vec::new().into_boxed_slice(), Vec::new(), true)
        } else {
            let expression = PlSqlExpression::local_scalar(node)
                .or_else(|| PlSqlExpression::new(node))
                .or_else(|| self.options.in_trigger.then(|| PlSqlExpression::trigger_field(node)).flatten())
                .ok_or(CompileError::Unsupported)?;
            let BoundSqlExpression { sql, values, locals } = self.bind_sql_expression(&expression)?;
            (sql, values, locals.into_iter().map(|binding| binding.logical_type).collect(), false)
        };
        let output = match kind {
            SignalValueKind::ErrorNumber => LogicalType::INTEGER,
            SignalValueKind::MessageText => LogicalType::varchar(CharacterType {
                max_chars: 0, text: self.connection_text(CollationCoercibility::Implicit)?,
            }),
        };
        let command = self.add_sql(BoundSql {
            kind: CommandKind::SignalValue { kind, offset: node.span().start, package, requires_function },
            route_position: None,
            route_sql: Vec::new(),
            sql,
            inputs,
            outputs: vec![output],
        })?;
        let slot = self.slots;
        self.slots += 1;
        self.assign_query(command, values, slot);
        Ok(PhysicalExpr::input(scalar::InputSlot(slot)))
    }

    fn bind_bare_signal_function(&self, name: &[u8]) -> Result<Vec<u8>, CompileError> {
        if name.eq_ignore_ascii_case(b"SQLCODE") || name.eq_ignore_ascii_case(b"SQLERRM")
            || self.options.record_parameters.iter().any(|parameter| parameter.name.eq_ignore_ascii_case(name))
        {
            return Err(CompileError::Unsupported);
        }
        // PL tries a stored function after variable lookup. Quote the name so
        // the SQL expression takes the stored-function path for keyword names.
        let mut sql = Vec::with_capacity(name.len() + 4);
        sql.push(b'`');
        for &byte in name {
            sql.push(byte);
            if byte == b'`' {
                sql.push(byte);
            }
        }
        sql.extend_from_slice(b"`()");
        (self.options.sql_argument_type)(&sql, &[], SqlOperandContext::StoredFunction)
            .ok_or(CompileError::Unsupported)?;
        Ok(sql)
    }

    fn protect(&mut self, range: Range<Address>, resume: Address) {
        self.protect_statement(range, resume, true);
    }

    fn protect_statement(&mut self, range: Range<Address>, resume: Address, protect_continue: bool) {
        if !range.is_empty() {
            for &handler in &self.active_handlers {
                let handler = &mut self.handlers[handler];
                if protect_continue || !handler.continues {
                    handler.protected.push((range.clone(), resume));
                }
            }
        }
    }

    fn protect_expanded_sets(&mut self, first: usize) {
        let resume = self.instructions.len();
        for range in self.expanded_set_ranges.drain(first..) {
            for &handler in &self.active_handlers {
                let handler = &mut self.handlers[handler];
                if handler.continues {
                    handler.protected.push((range.clone(), resume));
                }
            }
        }
    }

    fn bind_condition(&mut self, input: &Input<'_>) -> Result<Arc<PhysicalExpr>, CompileError> {
        let input_type = self.input_type(input)?;
        if input_type.as_ref().is_some_and(|logical_type| {
            logical_type.is_temporal() || matches!(logical_type.id(), Id::Json | Id::Geometry | Id::Enum | Id::Set)
        }) || input_type.as_ref().and_then(StringType::from_logical_type).is_some()
        {
            return Err(CompileError::Unsupported);
        }
        self.bind_input(input, None)
    }

    fn bind_control_predicate(
        &mut self, input: &RoutineValue<'a>, warnings: &mut Vec<Address>,
    ) -> Result<Arc<PhysicalExpr>, CompileError> {
        let predicate_type = LogicalType::TINYINT;
        match input {
            RoutineValue::Scalar { input, syntax } => {
                if self.contains_temporal_text_cast(input)? {
                    let expression = PlSqlExpression::local_scalar(syntax).ok_or(CompileError::Unsupported)?;
                    self.eval_sql_value(&expression, predicate_type, QueryMode::Predicate, warnings)
                } else {
                    self.bind_condition(input)
                }
            }
            RoutineValue::Sql { expression: query, .. } => {
                self.eval_sql_value(query, predicate_type, QueryMode::Predicate, warnings)
            }
        }
    }

    fn eval_sql_value(
        &mut self,
        expression: &PlSqlExpression<'a>,
        result_type: LogicalType,
        mode: QueryMode,
        warnings: &mut Vec<Address>,
    ) -> Result<Arc<PhysicalExpr>, CompileError> {
        let BoundSqlValue { command, bindings, .. } = self.bind_sql_value(expression, Some(result_type), mode)?;
        Ok(self.emit_sql_value(command, bindings, warnings))
    }

    fn emit_sql_value(
        &mut self, command: crate::SqlId, bindings: Box<[Arc<PhysicalExpr>]>, warnings: &mut Vec<Address>,
    ) -> Arc<PhysicalExpr> {
        let slot = self.slots;
        self.slots += 1;
        warnings.push(self.instructions.len());
        self.assign_query(command, bindings, slot);
        PhysicalExpr::input(scalar::InputSlot(slot))
    }

    fn finish_sql_warnings(&mut self, start: Address, requests: &[Address]) {
        let end = self.instructions.len();
        self.defer_sql_warnings(start, requests);
        self.protect(end..self.instructions.len(), self.instructions.len());
    }

    fn defer_sql_warnings(&mut self, start: Address, requests: &[Address]) {
        if !requests.is_empty() {
            let end = self.instructions.len();
            self.warning_scopes.extend(requests.iter().map(|&request| WarningScope { request, start, end }));
            self.instructions.push(Instruction::ApplyDeferredWarnings);
        }
    }

    fn finish_set_warnings(&mut self, start: Address) {
        let requests = (start..self.instructions.len())
            .filter(|&index| matches!(self.instructions[index], Instruction::Sql { .. }))
            .collect::<Vec<_>>();
        self.defer_sql_warnings(start, &requests);
    }

    fn comparison_type(
        left: Option<&LogicalType>,
        right: Option<&LogicalType>,
    ) -> Result<Option<LogicalType>, CompileError> {
        if let (Some(left), Some(right)) = (left, right) {
            if let (Some(left), Some(right)) = (left.as_temporal(), right.as_temporal()) {
                return left.common_choice_type(right)
                    .map(|temporal_type| Some(LogicalType::temporal(temporal_type)))
                    .ok_or(CompileError::Unsupported);
            }
            match (
                StringType::from_logical_type(left),
                StringType::from_logical_type(right),
            ) {
                (Some(left), Some(right)) => {
                    return Ok(Some(left.merge(right, u32::max)?.logical_type()))
                }
                (Some(_), None) | (None, Some(_)) => return Err(CompileError::Unsupported),
                (None, None) => {}
            }
        }
        Self::check_comparable(left, right)?;
        if [left, right].into_iter().any(|logical_type| logical_type.is_some_and(LogicalType::is_floating)) {
            return Ok(Some(LogicalType::DOUBLE));
        }
        Ok(left.or(right).cloned())
    }

    fn coerce_compatible_value(
        &mut self,
        input: Arc<PhysicalExpr>,
        source: Option<&LogicalType>,
        target: Option<&LogicalType>,
    ) -> Result<Arc<PhysicalExpr>, CompileError> {
        match (source.map(LogicalType::id), target.and_then(LogicalType::as_temporal)) {
            (Some(Id::Char | Id::Varchar), _) if target.and_then(LogicalType::as_binary).is_some() =>
                physical_expr(Expr::ToBinary(input)),
            (Some(Id::Date | Id::Timestamp), Some(target @ TemporalType::DateTime(_))) => physical_expr(Expr::AssignTemporal {
                input,
                target,
                mode: self.options.fractional_seconds_mode,
                dates: self.options.date_representation,
                overflow: self.options.overflow,
            }),
            _ => Ok(input),
        }
    }

    fn bind_comparison_input(
        &mut self,
        input: &Input<'_>,
        target: Option<&LogicalType>,
    ) -> Result<Arc<PhysicalExpr>, CompileError> {
        if target == Some(&LogicalType::DOUBLE) {
            return self.bind_as_double(input);
        }
        if matches!(target.map(LogicalType::id), Some(Id::Varbinary | Id::Binary | Id::DateTime)) {
            let source = self.input_type(input)?;
            if matches!(source.as_ref().map(LogicalType::id), Some(Id::Varchar | Id::Char | Id::Date | Id::Timestamp)) {
                let id = self.bind_input(input, source.as_ref())?;
                return self.coerce_compatible_value(id, source.as_ref(), target);
            }
        }
        self.bind_input(input, target)
    }

    fn comparison_collation(logical_type: Option<&LogicalType>) -> Result<Option<TextCollation>, CompileError> {
        Ok(logical_type.and_then(LogicalType::as_character).map(|character_type| character_type.text.collation))
    }

    fn fixed_double_scale(&self, left: &Input<'_>, right: &Input<'_>) -> Result<Option<u8>, CompileError> {
        let left_type = self.input_type(left)?;
        let right_type = self.input_type(right)?;
        if ![left_type, right_type].into_iter().any(
            |logical_type| logical_type.as_ref().and_then(LogicalType::as_floating).and_then(FloatingType::scale).is_some(),
        ) {
            return Ok(None);
        }
        let left = self.arithmetic_operand_type(left)?;
        let right = self.arithmetic_operand_type(right)?;
        Ok(left.scale().zip(right.scale()).map(|(left, right)| left.max(right))
            .filter(|&scale| scale <= FloatingType::MAX_SCALE))
    }

    fn floating_comparison(
        &self,
        operation: Comparison,
        left: &Input<'_>,
        right: &Input<'_>,
    ) -> Result<BinaryOp, CompileError> {
        Ok(self.fixed_double_scale(left, right)?.map_or(
            BinaryOp::Compare(operation),
            |scale| BinaryOp::CompareFixedDouble(operation, scale),
        ))
    }

    fn bind_predicate(&mut self, predicate: &Predicate<'_>) -> Result<Expr, CompileError> {
        Ok(match predicate {
            Predicate::Logical(operation, operands) => {
                let children = operands
                    .iter()
                    .map(|operand| self.bind_condition(operand))
                    .collect::<Result<Vec<_>, _>>()?;
                match operation {
                    LogicalOperator::And => Expr::And(children),
                    LogicalOperator::Or => Expr::Or(children),
                    LogicalOperator::Xor => Expr::Xor(children),
                }
            }
            Predicate::Not(subject) => {
                let child = self.bind_condition(subject)?;
                Expr::Not(child)
            }
            Predicate::Is {
                subject,
                expected,
                negated,
            } => {
                let input = if *expected == Truth::Unknown {
                    self.bind_input(subject, None)?
                } else {
                    self.bind_condition(subject)?
                };
                match (expected, negated) {
                    (Truth::Unknown, false) => Expr::IsNull(input),
                    (Truth::Unknown, true) => Expr::IsNotNull(input),
                    _ => Expr::IsTruth {
                        input,
                        expected: *expected,
                        negated: *negated,
                    },
                }
            }
            Predicate::Compare(operation, left, right) => {
                let left_type = self.input_type(left)?;
                let right_type = self.input_type(right)?;
                if [&left_type, &right_type].into_iter().flatten().any(|logical_type| logical_type.id() == Id::Bit) {
                    let scale = self.fixed_double_scale(left, right)?;
                    let left_type = self.numeric_comparison_type(left)?;
                    let right_type = self.numeric_comparison_type(right)?;
                    let left = self.bind_input(left, left_type.as_ref())?;
                    let right = self.bind_input(right, right_type.as_ref())?;
                    let (operator, left, right) = self.numeric_comparison_pair(
                        *operation, (left, left_type.as_ref()), (right, right_type.as_ref()), scale,
                    )?;
                    return Ok(Expr::Binary(operator, left, right));
                }
                let comparison_type = Self::comparison_type(left_type.as_ref(), right_type.as_ref())?;
                if comparison_type == Some(LogicalType::DOUBLE) {
                    return Ok(Expr::Binary(
                        self.floating_comparison(*operation, left, right)?,
                        self.bind_as_double(left)?,
                        self.bind_as_double(right)?,
                    ));
                }
                let operator = Self::comparison_collation(comparison_type.as_ref())?
                    .map_or(BinaryOp::Compare(*operation), |collation| {
                        BinaryOp::CompareText(*operation, collation)
                    });
                let left = self.bind_input(left, left_type.as_ref().or(right_type.as_ref()))?;
                let right = self.bind_input(right, right_type.as_ref().or(left_type.as_ref()))?;
                Expr::Binary(
                    operator,
                    self.coerce_compatible_value(left, left_type.as_ref(), comparison_type.as_ref())?,
                    self.coerce_compatible_value(right, right_type.as_ref(), comparison_type.as_ref())?,
                )
            }
            Predicate::Between { operands, negated } => {
                let [value, lower, upper] = operands;
                if self.has_bit_operand(operands)? {
                    // BETWEEN selects a common domain for the value and both bounds.
                    let types = [
                        self.numeric_comparison_type(value)?,
                        self.numeric_comparison_type(lower)?,
                        self.numeric_comparison_type(upper)?,
                    ];
                    let domain = types.iter().map(|operand| NumericComparison::for_type(operand.as_ref())).max()
                        .unwrap_or(NumericComparison::Integer);
                    let [value_type, lower_type, upper_type] = types;
                    let input = self.bind_input(value, value_type.as_ref())?;
                    let lower_bound = self.bind_input(lower, lower_type.as_ref())?;
                    let upper_bound = self.bind_input(upper, upper_type.as_ref())?;
                    return Ok(Expr::Between {
                        input: self.coerce_numeric_comparison(input, value_type.as_ref(), domain)?,
                        lower: self.coerce_numeric_comparison(lower_bound, lower_type.as_ref(), domain)?,
                        upper: self.coerce_numeric_comparison(upper_bound, upper_type.as_ref(), domain)?,
                        collations: [None; 2],
                        fixed_scales: [
                            self.fixed_double_scale(value, lower)?,
                            self.fixed_double_scale(value, upper)?,
                        ],
                        negated: *negated,
                    });
                }
                let comparison_type = self.compound_comparison_type(operands.iter())?;
                Expr::Between {
                    input: self.bind_comparison_input(value, comparison_type.as_ref())?,
                    lower: self.bind_comparison_input(lower, comparison_type.as_ref())?,
                    upper: self.bind_comparison_input(upper, comparison_type.as_ref())?,
                    collations: [Self::comparison_collation(comparison_type.as_ref())?; 2],
                    fixed_scales: [
                        self.fixed_double_scale(value, lower)?,
                        self.fixed_double_scale(value, upper)?,
                    ],
                    negated: *negated,
                }
            }
            Predicate::In {
                subject,
                members,
                negated,
            } => {
                let comparisons = std::iter::once(subject).chain(members);
                let bit_comparison = self.has_bit_operand(comparisons.clone())?;
                let comparison_type = if bit_comparison { None } else { self.compound_comparison_type(comparisons)? };
                let fixed_scales = if bit_comparison || comparison_type == Some(LogicalType::DOUBLE) {
                    members.iter().map(|member| self.fixed_double_scale(subject, member))
                        .collect::<Result<Vec<_>, _>>()?
                } else {
                    Vec::new()
                };
                let mut bind_member = |input| {
                    if bit_comparison {
                        self.bind_numeric_comparison_value(input)
                    } else if comparison_type == Some(LogicalType::DOUBLE) {
                        self.bind_numeric_value(input).map(|(id, _)| id)
                    } else if comparison_type.as_ref().is_some_and(LogicalType::is_temporal) {
                        self.bind_input(input, self.input_type(input)?.as_ref().or(comparison_type.as_ref()))
                    } else {
                        self.bind_comparison_input(input, comparison_type.as_ref())
                    }
                };
                let input = bind_member(subject)?;
                let members = members
                    .iter()
                    .map(bind_member)
                    .collect::<Result<Vec<_>, _>>()?;
                Expr::In {
                    input,
                    members,
                    collation: Self::comparison_collation(comparison_type.as_ref())?,
                    fixed_scales,
                    negated: *negated,
                }
            }
        })
    }

    fn compound_comparison_type<'b>(
        &self,
        operands: impl IntoIterator<Item = &'b Input<'a>>,
    ) -> Result<Option<LogicalType>, CompileError>
    where
        'a: 'b,
    {
        operands
            .into_iter()
            .try_fold(None, |comparison_type, operand| {
                Self::comparison_type(comparison_type.as_ref(), self.input_type(operand)?.as_ref())
            })
    }

    fn check_comparable(left: Option<&LogicalType>, right: Option<&LogicalType>) -> Result<(), CompileError> {
        if [left, right]
            .into_iter()
            .flatten()
            .any(|logical_type| matches!(logical_type.id(), Id::Json | Id::Geometry | Id::Enum | Id::Set))
        {
            return Err(CompileError::Unsupported);
        }
        let (Some(left), Some(right)) = (left, right) else { return Ok(()) };
        if left.is_temporal() || right.is_temporal()
            || (left.id() == Id::Decimal && right.is_integer())
            || (left.is_integer() && right.id() == Id::Decimal)
        {
            return Err(CompileError::Unsupported);
        }
        Ok(())
    }

    fn bind_case(&mut self, statement: CaseStatement<'a>) -> Result<(), CompileError> {
        let mut checks = Vec::new();
        let start = self.instructions.len();
        let expanded = self.expanded_set_ranges.len();
        let mut warnings = Vec::new();
        let scalar_selector = statement.selector.as_ref().and_then(|selector| match selector {
            RoutineValue::Scalar { input, .. } => Some(input),
            RoutineValue::Sql { .. } => None,
        });
        let mut sql_comparison = false;
        for value in statement.selector.iter().chain(statement.arms.iter().filter_map(|(test, _)| {
            match test {
                CaseTest::Equal(value) => Some(value),
                CaseTest::Predicate(_) => None,
            }
        })) {
            sql_comparison = match value {
                RoutineValue::Sql { .. } => true,
                RoutineValue::Scalar { input, .. } => self.contains_temporal_text_cast(input)?,
            };
            if sql_comparison {
                break;
            }
        }
        let bit_comparison = !sql_comparison && self.has_bit_operand(scalar_selector.into_iter().chain(
            statement.arms.iter().filter_map(|(test, _)| match test {
                CaseTest::Equal(RoutineValue::Scalar { input: value, .. }) => Some(value),
                _ => None,
            }),
        ))?;
        let selector = if sql_comparison {
            let input = statement.selector.as_ref().ok_or(CompileError::InvalidProgram)?;
            let mut selector = self.bind_sql_case_value(input, QueryMode::CaseSelector, &mut warnings)?;
            // Evaluate the selector once, regardless of how many WHEN arms are reached.
            if !matches!(input, RoutineValue::Sql { .. }) {
                let slot = self.slots;
                self.slots += 1;
                self.instructions.push(Instruction::Assign { slot, expression: selector.value });
                selector.value = PhysicalExpr::input(scalar::InputSlot(slot));
            }
            checks.push(start..self.instructions.len());
            Some((selector, false))
        } else if let Some(input) = scalar_selector {
            let mut comparison_type = if bit_comparison {
                self.numeric_comparison_type(input)?
            } else {
                self.input_type(input)?
            };
            if !bit_comparison && comparison_type.is_none() && matches!(input, Input::Integer(_)) {
                for (test, _) in &statement.arms {
                    if let CaseTest::Equal(RoutineValue::Scalar { input: value, .. }) = test {
                        comparison_type = self.input_type(value)?;
                        if comparison_type.as_ref().is_some_and(LogicalType::is_floating) {
                            comparison_type = self.integer_operand_type(input)?;
                        }
                        if comparison_type.is_some() {
                            break;
                        }
                    }
                }
            }
            let expression = self.bind_input(input, comparison_type.as_ref())?;
            let slot = self.slots;
            self.slots += 1;
            checks.push(self.instructions.len()..self.instructions.len() + 1);
            self.instructions
                .push(Instruction::Assign { slot, expression });
            let is_null = matches!(input, Input::Literal(Value::Null));
            Some((CaseOperand {
                value: PhysicalExpr::input(scalar::InputSlot(slot)), logical_type: comparison_type, host_result: None,
            }, is_null))
        } else {
            None
        };

        let mut completed = Vec::with_capacity(statement.arms.len());
        for (test, body) in statement.arms {
            let test_start = self.instructions.len();
            let condition = match test {
                CaseTest::Equal(value) if sql_comparison => {
                    let (selector, _) = selector.as_ref().ok_or(CompileError::InvalidProgram)?;
                    let candidate =
                        self.bind_sql_case_value(&value, QueryMode::CaseOperand, &mut warnings)?;
                    self.bind_sql_case_comparison(selector.clone(), candidate, &mut warnings)?
                }
                CaseTest::Equal(RoutineValue::Scalar { input: value, .. }) => {
                    let (CaseOperand { value: selector, logical_type: selector_type, .. }, is_null) =
                        selector.as_ref().ok_or(CompileError::InvalidProgram)?;
                    if bit_comparison {
                        let input = scalar_selector.ok_or(CompileError::InvalidProgram)?;
                        let scale = self.fixed_double_scale(input, &value)?;
                        let value_type = self.numeric_comparison_type(&value)?;
                        let candidate = self.bind_input(&value, value_type.as_ref())?;
                        let (operator, selector, candidate) = self.numeric_comparison_pair(
                            Comparison::Eq, (selector.clone(), selector_type.as_ref()), (candidate, value_type.as_ref()), scale,
                        )?;
                        physical_expr(Expr::CaseWhenEqual { selector, candidate, operator })?
                    } else {
                        let value_type = self.input_type(&value)?;
                        if selector_type.is_none()
                            && value_type.as_ref().is_some_and(|logical_type| {
                                logical_type.is_integer()
                                    || logical_type.is_temporal()
                                    || StringType::from_logical_type(logical_type).is_some()
                            })
                            && !is_null
                        {
                            return Err(CompileError::Unsupported);
                        }
                        let comparison_type = Self::comparison_type(selector_type.as_ref(), value_type.as_ref())?;
                        let operator = if comparison_type == Some(LogicalType::DOUBLE) {
                            let input = scalar_selector.ok_or(CompileError::InvalidProgram)?;
                            self.floating_comparison(Comparison::Eq, input, &value)?
                        } else {
                            Self::comparison_collation(comparison_type.as_ref())?.map_or(
                                BinaryOp::Compare(Comparison::Eq),
                                |collation| BinaryOp::CompareText(Comparison::Eq, collation),
                            )
                        };
                        // Procedural CASE compares each reached WHEN even when the stored selector is NULL.
                        let (selector, candidate) = if comparison_type == Some(LogicalType::DOUBLE) {
                            (self.widen_to_double(selector.clone(), selector_type.as_ref())?, self.bind_as_double(&value)?)
                        } else {
                            let candidate = self.bind_input(&value, value_type.as_ref().or(selector_type.as_ref()))?;
                            (
                                self.coerce_compatible_value(selector.clone(), selector_type.as_ref(), comparison_type.as_ref())?,
                                self.coerce_compatible_value(candidate, value_type.as_ref(), comparison_type.as_ref())?,
                            )
                        };
                        physical_expr(Expr::CaseWhenEqual {
                            selector,
                            candidate,
                            operator,
                        })?
                    }
                }
                CaseTest::Equal(RoutineValue::Sql { .. }) => return Err(CompileError::InvalidProgram),
                CaseTest::Predicate(predicate) => self.bind_control_predicate(&predicate, &mut warnings)?,
            };
            let branch = self.instructions.len();
            checks.push(test_start..branch + 1);
            self.instructions.push(Instruction::Branch {
                condition: condition.clone(),
                otherwise: 0,
            });
            self.bind_statements(body)?;
            completed.push(self.instructions.len());
            self.instructions.push(Instruction::Jump(0));
            self.instructions[branch] = Instruction::Branch {
                condition,
                otherwise: self.instructions.len(),
            };
        }
        if let Some(body) = statement.alternative {
            self.bind_statements(body)?;
        } else {
            checks.push(self.instructions.len()..self.instructions.len() + 1);
            self.instructions.push(Instruction::CaseNotFound);
        }
        let end = self.instructions.len();
        for address in completed {
            self.instructions[address] = Instruction::Jump(end);
        }
        self.finish_sql_warnings(start, &warnings);
        for range in checks {
            self.protect(range, self.instructions.len());
        }
        self.protect_expanded_sets(expanded);
        Ok(())
    }

    fn bind_sql_case_value(
        &mut self, value: &RoutineValue<'a>, mode: QueryMode, warnings: &mut Vec<Address>,
    ) -> Result<CaseOperand, CompileError> {
        match value {
            RoutineValue::Scalar { input, syntax } => {
                let logical_type = self.scalar_argument_type(input)?;
                let value = if self.contains_temporal_text_cast(input)? {
                    let expression = PlSqlExpression::local_scalar(syntax).ok_or(CompileError::Unsupported)?;
                    self.eval_sql_value(&expression, logical_type.clone(), mode, warnings)?
                } else {
                    self.bind_input(input, Some(&logical_type))?
                };
                Ok(CaseOperand { value, logical_type: Some(logical_type), host_result: None })
            }
            RoutineValue::Sql { expression, logical_type } => {
                let host_type = expression.requires_validation()
                    || expression.expression().kind() == NodeKind::SystemVariable;
                let output = match logical_type {
                    Some(logical_type) => Some(logical_type.clone()),
                    None if host_type => None,
                    None => {
                        let text = self.connection_text(CollationCoercibility::Implicit)?;
                        Some(LogicalType::varchar(CharacterType { max_chars: 0, text }))
                    }
                };
                let BoundSqlValue { command, bindings, output } = self.bind_sql_value(expression, output, mode)?;
                Ok(CaseOperand {
                    value: self.emit_sql_value(command, bindings, warnings),
                    logical_type: output,
                    host_result: host_type.then_some(command),
                })
            }
        }
    }

    fn bind_sql_case_comparison(
        &mut self, selector: CaseOperand, candidate: CaseOperand, warnings: &mut Vec<Address>,
    ) -> Result<Arc<PhysicalExpr>, CompileError> {
        let selector_type = selector.logical_type.ok_or(CompileError::InvalidProgram)?;
        let candidate_type = candidate.logical_type.ok_or(CompileError::InvalidProgram)?;
        if selector.host_result.is_some() || candidate.host_result.is_some() {
            if let (Some(left), Some(right)) = (
                StringType::from_logical_type(&selector_type).and_then(StringType::text_type),
                StringType::from_logical_type(&candidate_type).and_then(StringType::text_type),
            ) {
                // Let the legacy resolver report incompatible SQL collations.
                left.merge_utf8mb4(right).ok_or(CompileError::Unsupported)?;
            }
        }
        let command = self.add_sql(BoundSql {
            kind: CommandKind::CaseCompare { host_results: [selector.host_result, candidate.host_result] },
            route_position: None,
            route_sql: Vec::new(),
            sql: Vec::new(),
            inputs: vec![selector_type, candidate_type],
            outputs: vec![LogicalType::TINYINT],
        })?;
        let slot = self.slots;
        self.slots += 1;
        warnings.push(self.instructions.len());
        self.assign_query(command, Box::new([selector.value, candidate.value]), slot);
        Ok(PhysicalExpr::input(scalar::InputSlot(slot)))
    }

    fn begin_label(&mut self, label: &Label<'a>, kind: LabelKind) -> Result<(), CompileError> {
        if let Some(end) = label.end {
            if !end.eq_ignore_ascii_case(label.start) {
                return Err(CompileError::LabelMismatch(end.to_vec()));
            }
        }
        if self.labels[self.visible_label_start..]
            .iter()
            .any(|scope| scope.name == label.start)
        {
            return Err(CompileError::DuplicateLabel);
        }
        self.labels.push(LabelScope {
            name: label.start,
            kind,
            leaves: Vec::new(),
            iterations: Vec::new(),
        });
        Ok(())
    }

    fn end_label(&mut self, iterate_at: Address) -> Result<(), CompileError> {
        let scope = self.labels.pop().ok_or(CompileError::InvalidProgram)?;
        self.closed_labels.push((scope.name, scope.kind));
        let end = self.instructions.len();
        for address in scope.leaves {
            self.instructions[address] = Instruction::Jump(end);
        }
        for address in scope.iterations {
            self.instructions[address] = Instruction::Jump(iterate_at);
        }
        Ok(())
    }

    fn bind_loop(
        &mut self,
        label: Option<Label<'a>>,
        condition: LoopCondition<'a>,
        body: Vec<Statement<'a>>,
    ) -> Result<(), CompileError> {
        let wrapped = label.is_some() && !matches!(condition, LoopCondition::Always)
            && self.active_handlers.iter().any(|&index| self.handlers[index].continues);
        if let Some(label) = &label {
            let kind = if wrapped {
                LabelKind::HandlerWrappedLoop
            } else {
                LabelKind::Loop
            };
            self.begin_label(label, kind)?;
        }
        let entry = self.instructions.len();
        let mut warnings = Vec::new();
        let mut predicates = Vec::new();
        let expanded = self.expanded_set_ranges.len();
        let while_condition = if let LoopCondition::While(ref predicate) = condition {
            let condition = self.bind_control_predicate(predicate, &mut warnings)?;
            let branch = self.instructions.len();
            self.instructions.push(Instruction::Branch {
                condition,
                otherwise: 0,
            });
            predicates.push(entry..branch + 1);
            Some(branch)
        } else {
            None
        };
        self.bind_statements(body)?;
        let test = self.instructions.len();
        let iterate_at = if let LoopCondition::Until(predicate) = condition {
            let condition = self.bind_control_predicate(&predicate, &mut warnings)?;
            self.instructions.push(Instruction::Branch {
                condition,
                otherwise: entry,
            });
            predicates.push(test..self.instructions.len());
            test
        } else {
            self.instructions.push(Instruction::Jump(entry));
            entry
        };
        if let Some(branch) = while_condition {
            let end = self.instructions.len();
            let Instruction::Branch { otherwise, .. } = &mut self.instructions[branch] else {
                return Err(CompileError::InvalidProgram);
            };
            *otherwise = end;
        }
        if label.is_some() && !wrapped {
            self.end_label(iterate_at)?;
        }
        self.finish_sql_warnings(entry, &warnings);
        if wrapped {
            // The legacy label belongs to the synthetic block outside the
            // loop, so LEAVE bypasses warning handling on normal termination.
            self.end_label(iterate_at)?;
        }
        for range in predicates {
            self.protect(range, self.instructions.len());
        }
        self.protect_expanded_sets(expanded);
        Ok(())
    }

    fn bind_loop_control(&mut self, label: &[u8], iterate: bool) -> Result<(), CompileError> {
        let scope = self.labels[self.visible_label_start..]
            .iter_mut()
            .rev()
            .find(|scope| {
                (!iterate || scope.kind != LabelKind::Block)
                    && label.eq_ignore_ascii_case(scope.name)
            });
        let Some(scope) = scope else {
            // The old resolver sometimes accepts an ended label at CREATE and
            // only the cold compiler rejects the jump. Preserve that boundary.
            if self.closed_labels.iter().any(|(name, kind)| {
                (!iterate || *kind != LabelKind::Block) && label.eq_ignore_ascii_case(name)
            }) {
                return Err(CompileError::Unsupported);
            }
            return Err(CompileError::LabelMismatch(label.to_vec()));
        };
        if iterate && scope.kind == LabelKind::HandlerWrappedLoop {
            // The legacy resolver puts this label on the handler's synthetic
            // block. Its lowering rejects ITERATE at the first CALL.
            self.first_use_error = Some(FirstUseError::UnsupportedIteration);
        }
        let address = self.instructions.len();
        self.instructions.push(Instruction::Jump(0));
        if iterate {
            scope.iterations.push(address);
        } else {
            scope.leaves.push(address);
        }
        Ok(())
    }

    fn bind_statements(&mut self, statements: Vec<Statement<'a>>) -> Result<(), CompileError> {
        for statement in statements {
            let start = self.instructions.len();
            let mut protected_end = None;
            let mut protect_continue = true;
            match statement {
                Statement::Block { label, block } => {
                    if let Some(label) = &label {
                        self.begin_label(label, LabelKind::Block)?;
                    }
                    self.bind_block(block)?;
                    if label.is_some() {
                        self.end_label(0)?;
                    }
                    continue;
                }
                Statement::Loop {
                    label,
                    condition,
                    body,
                } => {
                    self.bind_loop(label, condition, body)?;
                    continue;
                }
                Statement::LoopControl { label, iterate } => {
                    self.bind_loop_control(label, iterate)?
                }
                Statement::Case(statement) => {
                    self.bind_case(statement)?;
                    continue;
                }
                Statement::Signal(statement) => self.bind_signal(statement)?,
                Statement::Cursor {
                    name,
                    action,
                    targets,
                } => self.bind_cursor(name, action, &targets)?,
                Statement::Sql { statement, targets } => self.bind_sql(statement, &targets)?,
                Statement::Call(statement, arguments) => self.bind_call(statement, &arguments)?,
                Statement::Do(values) => {
                    let compound = values.len() > 1;
                    let mut warnings = Vec::new();
                    for value in values {
                        match value {
                            RoutineValue::Scalar { input, .. } => {
                                let expression = self.bind_input(&input, None)?;
                                self.instructions.push(Instruction::Evaluate(expression));
                            }
                            RoutineValue::Sql { expression: query, .. } => {
                                let BoundSqlValue { command, bindings, .. } =
                                    self.bind_sql_value(&query, None, QueryMode::Declared)?;
                                if compound {
                                    warnings.push(self.instructions.len());
                                }
                                self.instructions.push(Instruction::Sql { command, bindings, outputs: Box::new([]) });
                            }
                        }
                    }
                    self.finish_sql_warnings(start, &warnings);
                }
                Statement::Return(input) => {
                    let target = self
                        .return_type.clone()
                        .ok_or(CompileError::ReturnOutsideFunction)?;
                    let assignment = self.bind_assignment_with_package_reads(&input, target, false)?;
                    let request = self.instructions.len();
                    let result = self.assignment_expression(assignment);
                    if self.instructions.len() > request {
                        self.warning_scopes.push(WarningScope { request, start, end: request + 1 });
                    }
                    self.instructions.push(Instruction::Return(Some(result)));
                }
                Statement::Set(assignments) => {
                    if assignments.iter().any(|assignment| matches!(
                        assignment, Assignment::Setting { scope: SettingScope::User, .. }
                    )) {
                        self.instructions.push(Instruction::ClearDiagnostics);
                    }
                    let mut first = self.instructions.len();
                    let mut defer_warnings = assignments.len() > 1;
                    for assignment in assignments {
                        match assignment {
                            Assignment::Unqualified { name, value } => {
                                if let Some(target) = self.lookup(name) {
                                    let value = value.and_then(|syntax| RoutineValue::decode_setting(syntax, false))
                                        .ok_or(CompileError::Unsupported)?;
                                    self.assign_value(target, &value, false)?;
                                } else {
                                    if let Some(variable) = self.options.package_scope.and_then(|scope| (scope.variable)(name)) {
                                        if !variable.writable {
                                            return Err(CompileError::Unsupported);
                                        }
                                        let value = value.and_then(|syntax| RoutineValue::decode_setting(syntax, false))
                                            .ok_or(CompileError::Unsupported)?;
                                        let assignment = self.bind_assignment_with_package_reads(
                                            &value,
                                            variable.logical_type.clone(),
                                            false,
                                        )?;
                                        // Publish conversion warnings after writing the package slot.
                                        defer_warnings |= matches!(assignment, BoundAssignment::Host(..));
                                        let expression = self.assignment_expression(assignment);
                                        let command = self.add_sql(BoundSql {
                                            kind: CommandKind::WritePackageVariable(variable.clone()),
                                            route_position: None, route_sql: Vec::new(), sql: Vec::new(),
                                            inputs: vec![variable.logical_type], outputs: Vec::new(),
                                        })?;
                                        self.instructions.push(Instruction::Sql {
                                            command, bindings: Box::new([expression]), outputs: Box::new([]),
                                        });
                                        continue;
                                    }
                                    if self.options.package_scope.is_some_and(|scope| (scope.name_exists)(name)) {
                                        return Err(CompileError::Unsupported);
                                    }
                                    let value = match value {
                                        Some(syntax) => Some(RoutineValue::decode_setting(syntax, true)
                                            .ok_or(CompileError::Unsupported)?),
                                        None => None,
                                    };
                                    self.bind_setting(name, SettingScope::Session, value.as_ref())?;
                                }
                            }
                            Assignment::Setting { name, scope, value } => {
                                match &value {
                                    Some(RoutineValue::Sql { expression, .. })
                                        if scope == SettingScope::User && expression.is_query() => {
                                        // In PL this SET expands into sibling statements before CONTINUE wraps
                                        // ordinary statements. Block-wide EXIT handlers still cover the group.
                                        protect_continue = false;
                                        if defer_warnings {
                                            self.finish_set_warnings(first);
                                        }
                                        self.bind_user_variable_query(name, expression)?;
                                        first = self.instructions.len();
                                    }
                                    _ => self.bind_setting(name, scope, value.as_ref())?,
                                }
                            }
                            Assignment::TriggerField { row, name, value } => {
                                let (target, _) = self.trigger.write(row, name)?;
                                self.assign_value(target, &value, true)?;
                            }
                        }
                    }
                    if defer_warnings {
                        self.finish_set_warnings(first);
                    }
                    if !protect_continue && self.active_handlers.iter().any(|&index| self.handlers[index].continues) {
                        self.expanded_set_ranges.push(start..self.instructions.len());
                    }
                }
                Statement::If {
                    condition,
                    body,
                    alternative,
                } => {
                    let mut warnings = Vec::new();
                    let expanded = self.expanded_set_ranges.len();
                    let condition = self.bind_control_predicate(&condition, &mut warnings)?;
                    let branch = self.instructions.len();
                    self.instructions.push(Instruction::Branch {
                        condition: condition.clone(),
                        otherwise: 0,
                    });
                    protected_end = Some(self.instructions.len());
                    self.bind_statements(body)?;
                    let skip_alternative = self.instructions.len();
                    self.instructions.push(Instruction::Jump(0));
                    self.instructions[branch] = Instruction::Branch {
                        condition,
                        otherwise: self.instructions.len(),
                    };
                    self.bind_statements(alternative)?;
                    self.instructions[skip_alternative] =
                        Instruction::Jump(self.instructions.len());
                    self.finish_sql_warnings(start, &warnings);
                    self.protect_expanded_sets(expanded);
                }
            }
            let end = self.instructions.len();
            self.protect_statement(start..protected_end.unwrap_or(end), end, protect_continue);
        }
        Ok(())
    }

    fn rewrite_sql(
        &self,
        statement: &'a Node,
        cursor: bool,
    ) -> Result<EmbeddedSql<'a>, CompileError> {
        let span = statement.span();
        if self.source.get(span.start..span.end).is_none() {
            return Err(CompileError::Unsupported);
        }
        let query = routine_sql_statement(statement);
        let diagnostics = routine_diagnostics_stacked(statement).is_some();
        let symbols = self.bind_sql_symbols(query, diagnostics)?;
        if cursor {
            rewrite_cursor_query(statement, self.source, &symbols)
        } else {
            rewrite_routine_sql(statement, self.source, &symbols)
        }
        .ok_or(CompileError::Unsupported)
    }

    fn sql_inputs(
        &mut self,
        rewritten: &EmbeddedSql<'_>,
    ) -> Result<(Box<[Arc<PhysicalExpr>]>, Vec<Binding>), CompileError> {
        rewritten
            .bindings
            .iter()
            .map(|reference| {
                let mut binding = self.sql_input_binding(reference.node)?;
                let input = PhysicalExpr::input(scalar::InputSlot(binding.slot));
                let input = if let Some(id) = binding.logical_type.as_enum_set() {
                    let source = self.enum_set(id)?;
                    let text = TextType::utf8mb4(source.collation(), CollationCoercibility::Implicit);
                    binding.logical_type = LogicalType::enum_set_inner(source.kind(), text);
                    physical_expr(Expr::EnumSetToInner { input, source })?
                } else {
                    input
                };
                Ok((input, binding))
            })
            .collect::<Result<(Vec<_>, Vec<_>), _>>()
            .map(|(bindings, types)| (bindings.into_boxed_slice(), types))
    }

    fn sql_input_binding(&self, node: &Node) -> Result<Binding, CompileError> {
        if node.kind() == NodeKind::Parameter {
            let slot = placeholder_index(node);
            let parameter_type = self.positional_types.get(slot).cloned().ok_or(CompileError::Unsupported)?;
            Ok(Binding { slot, logical_type: parameter_type })
        } else if let Some((row, name)) = trigger_field_reference(node) {
            Ok(self.trigger.lookup(row, name)?.local.clone())
        } else {
            identifier(node).and_then(|name| self.lookup(name)).ok_or(CompileError::Unsupported)
        }
    }

    fn rewrite_sql_expression(&self, expression: &PlSqlExpression<'a>) -> Result<EmbeddedSql<'a>, CompileError> {
        if !expression.is_query() {
            let references = parser::embedded_sql_references(expression.expression());
            for reference in references.into_iter().filter(|reference| reference.kind == parser::SqlReferenceKind::Function) {
                if let Some(qualifier) = parser::expression::call_qualifiers(reference.node).first() {
                    let name = qualifier.as_text();
                    if self.lookup(name).is_some()
                        || self.labels[self.visible_label_start..].iter().any(|label| label.name.eq_ignore_ascii_case(name))
                    {
                        return Err(CompileError::Unsupported);
                    }
                }
            }
        }
        let symbols = self.bind_sql_symbols(expression.expression(), !expression.is_query())?;
        expression.rewrite(self.source, &symbols).ok_or(CompileError::Unsupported)
    }

    fn bind_sql_expression(
        &mut self,
        expression: &PlSqlExpression<'a>,
    ) -> Result<BoundSqlExpression, CompileError> {
        let rewritten = self.rewrite_sql_expression(expression)?;
        let (values, locals) = self.sql_inputs(&rewritten)?;
        Ok(BoundSqlExpression { sql: rewritten.sql, values, locals })
    }

    fn bind_sql_symbols(&self, syntax: &'a Node, locals_only: bool) -> Result<Vec<SqlSymbolBinding<'a>>, CompileError> {
        // Embedded SQL resolves non-local names through SQL, including names shared with package state.
        // A scoped PL scalar still needs the package resolver for those names.
        if let Some(scope) = self.options.package_scope.filter(|_| locals_only) {
            for reference in parser::embedded_sql_references(syntax) {
                if reference.kind == parser::SqlReferenceKind::Column {
                    let parts = name_parts(reference.node);
                    if let Some(first) = parts.first() {
                        let name = first.as_text();
                        if (parts.len() != 1 || self.lookup(name).is_none()) && (scope.name_exists)(name) {
                            return Err(CompileError::Unsupported);
                        }
                    }
                }
            }
        }
        let mut symbols = Vec::new();
        self.bind_trigger_sql_fields(syntax, &mut symbols)?;
        for symbol in embedded_sql_symbols(syntax, self.source) {
            if let Some(binding) = self.lookup(&symbol.name) {
                symbols.push(SqlSymbolBinding {
                    node: symbol.node, parameter: binding.slot as i64,
                });
            } else if locals_only {
                return Err(CompileError::Unsupported);
            }
        }
        Ok(symbols)
    }

    fn bind_trigger_sql_fields(
        &self, syntax: &'a Node, symbols: &mut Vec<SqlSymbolBinding<'a>>,
    ) -> Result<(), CompileError> {
        if self.trigger.fields.is_empty() {
            return Ok(());
        }
        for (node, row, name) in trigger_field_references(syntax) {
            let field = self.trigger.lookup(row, name)?;
            symbols.push(SqlSymbolBinding { node, parameter: field.local.slot as i64 });
        }
        Ok(())
    }

    fn bind_sql_value(
        &mut self, expression: &PlSqlExpression<'a>, output: Option<LogicalType>, mode: QueryMode,
    ) -> Result<BoundSqlValue, CompileError> {
        let syntax = expression.expression();
        if syntax.kind() == NodeKind::SystemVariable
            && !(self.options.system_variable_exists)(variable_name(syntax).as_bytes())
        {
            return Err(CompileError::Unsupported);
        }
        let BoundSqlExpression { sql, values, locals } = self.bind_sql_expression(expression)?;
        let offset = syntax.span().start;
        let inputs = locals.into_iter().map(|binding| binding.logical_type).collect::<Vec<_>>();
        let requires_function = expression.requires_function();
        let case_operand = matches!(mode, QueryMode::CaseSelector | QueryMode::CaseOperand);
        let output = if expression.requires_validation() || (case_operand && syntax.kind() == NodeKind::SystemVariable) {
            // Probing selects the compiler without changing CREATE or first-use diagnostics.
            let context = if case_operand {
                SqlOperandContext::CaseValue
            } else {
                SqlOperandContext::ScalarFunction
            };
            let resolved = self.probe_sql_value(expression, &sql, &inputs, context)?;
            if case_operand {
                let SqlArgumentType::Scalar(argument_type) = resolved else { return Err(CompileError::Unsupported) };
                Some(argument_type)
            } else {
                output
            }
        } else {
            output
        };
        let command = self.add_sql(BoundSql {
            kind: CommandKind::SqlValue {
                offset, mode, is_query: expression.is_query(), requires_function,
            },
            route_position: None,
            route_sql: Vec::new(),
            sql,
            inputs,
            outputs: output.iter().cloned().collect(),
        })?;
        Ok(BoundSqlValue { command, bindings: values, output })
    }

    fn probe_sql_value(
        &mut self, expression: &PlSqlExpression<'a>, sql: &[u8], inputs: &[LogicalType], context: SqlOperandContext,
    ) -> Result<SqlArgumentType, CompileError> {
        let resolved = (self.options.sql_argument_type)(sql, inputs, context)
            .ok_or(CompileError::Unsupported)?;
        self.mark_bound_package_functions(expression);
        Ok(resolved)
    }

    fn mark_bound_package_functions(&mut self, expression: &PlSqlExpression<'a>) {
        if !self.unbound_package_functions.is_empty() {
            for reference in parser::embedded_sql_references(expression.expression()) {
                self.unbound_package_functions.remove(&(reference.node as *const Node));
            }
        }
    }

    fn assign_query(&mut self, command: crate::SqlId, bindings: Box<[Arc<PhysicalExpr>]>, destination: Slot) {
        self.instructions.push(Instruction::Sql { command, bindings, outputs: Box::new([destination]) });
    }

    // Preserve the types of integer subexpressions before an ENUM/SET operand promotes the result.
    // The magnitude bound keeps overflow diagnostics on the SQL expression path when needed.
    fn enum_set_arithmetic(&self, input: &Input<'a>) -> Option<(Input<'a>, u32, bool)> {
        Some(match input {
            Input::Variable(name) => {
                let binding = self.lookup(name)?;
                match binding.logical_type {
                    variable_type if variable_type.as_enum_set().is_some() => {
                        (Input::EnumSetAsDouble(binding.slot), 64, true)
                    }
                    variable_type if let Some(IntegerType::Signed(width)) = variable_type.as_integer() => {
                        (Input::Variable(name), width as u32 - 1, false)
                    }
                    _ => return None,
                }
            }
            Input::Integer(value) => {
                let value = i64::try_from(*value).ok()?;
                let bits = u64::BITS - value.unsigned_abs().saturating_sub(1).leading_zeros();
                (Input::Integer(i128::from(value)), bits, false)
            }
            Input::Literal(Value::Null) => (Input::Literal(Value::Null), 0, false),
            Input::Arithmetic(op @ (IntegerOperation::Add | IntegerOperation::Sub | IntegerOperation::Mul), operands) => {
                let (left, left_bits, left_double) = self.enum_set_arithmetic(&operands[0])?;
                let (right, right_bits, right_double) = self.enum_set_arithmetic(&operands[1])?;
                let bits = if *op == IntegerOperation::Mul { left_bits + right_bits } else { left_bits.max(right_bits) + 1 };
                let double = left_double || right_double;
                if bits >= if double { 1023 } else { 63 } {
                    return None;
                }
                (Input::Arithmetic(*op, Box::new([left, right])), bits, double)
            }
            Input::Choice(choice) => {
                let Choice::FirstNonNull { values, is_ifnull: false } = choice.as_ref() else { return None };
                let mut bits = 0;
                let mut double = false;
                let values = values.iter().map(|value| {
                    let (input, width, floating) = self.enum_set_arithmetic(value)?;
                    bits = bits.max(width);
                    double |= floating;
                    Some(input)
                }).collect::<Option<Vec<_>>>()?;
                (Input::Choice(Box::new(Choice::FirstNonNull { values, is_ifnull: false })), bits, double)
            }
            _ => return None,
        })
    }

    fn uses_enum_set_arithmetic(&self, input: &Input<'_>, syntax: &Node) -> bool {
        matches!(input, Input::Arithmetic(..) | Input::Quotient(_) | Input::Choice(_))
            && matches!(self.input_type(input), Err(CompileError::Unsupported))
            && parser::uses_arithmetic_operands(syntax, |node| {
                identifier(node).and_then(|name| self.lookup(name))
                    .is_some_and(|binding| binding.logical_type.as_enum_set().is_some())
            })
    }

    fn bind_assignment_value(
        &mut self, value: &RoutineValue<'a>, target: LogicalType, trigger_field: bool,
    ) -> Result<BoundAssignment, CompileError> {
        let (input, syntax) = match value {
            RoutineValue::Scalar { input, syntax } => (input, *syntax),
            RoutineValue::Sql { expression: query, .. } => {
                let BoundSqlValue { command, bindings, .. } =
                    self.bind_sql_value(query, Some(target), QueryMode::Declared)?;
                return Ok(BoundAssignment::Host(command, bindings));
            }
        };
        if target.is_integer() && self.uses_enum_set_arithmetic(input, syntax) {
            if let Some((input, _, true)) = self.enum_set_arithmetic(input) {
                return self.bind_assignment(&input, target).map(BoundAssignment::Scalar);
            }
            let expression = PlSqlExpression::validated_local_scalar(syntax).ok_or(CompileError::Unsupported)?;
            let BoundSqlValue { command, bindings, .. } =
                self.bind_sql_value(&expression, Some(target), QueryMode::Declared)?;
            return Ok(BoundAssignment::Host(command, bindings));
        }
        if target.is_lob() && matches!(input, Input::TextBuiltin(_)) {
            let expression = PlSqlExpression::function(syntax).ok_or(CompileError::Unsupported)?;
            let BoundSqlValue { command, bindings, .. } =
                self.bind_sql_value(&expression, Some(target), QueryMode::Declared)?;
            return Ok(BoundAssignment::Host(command, bindings));
        }
        if target.is_temporal()
            && self.contains_temporal_text_cast(input)?
            && self.input_type(input)?.as_ref().is_some_and(LogicalType::is_temporal)
        {
            let expression = PlSqlExpression::local_scalar(syntax).ok_or(CompileError::Unsupported)?;
            let BoundSqlExpression { sql, values, locals } = self.bind_sql_expression(&expression)?;
            let command = self.add_sql(BoundSql {
                kind: CommandKind::ConvertAssignment {
                    trigger_field, expression_offset: syntax.span().start,
                },
                route_position: None,
                route_sql: Vec::new(),
                sql,
                inputs: locals.into_iter().map(|binding| binding.logical_type).collect(),
                outputs: vec![target],
            })?;
            return Ok(BoundAssignment::Host(command, values));
        }
        let conversion = match target.id() {
            _ if target.is_temporal() => match self.input_type(input)? {
                Some(source) if source.as_character().is_some() =>
                    Some((self.bind_input(input, Some(&source))?, source)),
                _ => None,
            },
            Id::Json | Id::Geometry => match self.input_type(input)? {
                Some(source) if source == target => None,
                Some(source) => Some((self.bind_input(input, Some(&source))?, source)),
                None if matches!(input, Input::Literal(Value::Null)) => None,
                None => {
                    let (value, source) = self.bind_numeric_value(input)?;
                    Some((value, source.ok_or(CompileError::Unsupported)?))
                }
            },
            _ => None,
        };
        if let Some((value, source)) = conversion {
            let command = self.add_sql(BoundSql {
                kind: CommandKind::ConvertAssignment {
                    trigger_field,
                    expression_offset: syntax.span().start,
                },
                route_position: None,
                route_sql: Vec::new(),
                sql: Vec::new(),
                inputs: vec![source],
                outputs: vec![target],
            })?;
            return Ok(BoundAssignment::Host(command, Box::new([value])));
        }
        self.bind_assignment(input, target).map(BoundAssignment::Scalar)
    }

    fn contains_temporal_text_cast(&self, input: &Input<'_>) -> Result<bool, CompileError> {
        let children = match input {
            Input::TemporalCast(_, operand) =>
                return Ok(self.input_type(operand)?.as_ref().and_then(LogicalType::as_character).is_some()),
            Input::Predicate(predicate) => match predicate.as_ref() {
                Predicate::Logical(_, operands) => operands.as_slice(),
                Predicate::Not(subject) | Predicate::Is { subject, .. } => std::slice::from_ref(subject),
                Predicate::Compare(_, left, right) => {
                    return Ok(self.contains_temporal_text_cast(left)? || self.contains_temporal_text_cast(right)?);
                }
                Predicate::Between { operands, .. } => operands.as_slice(),
                Predicate::In { subject, members, .. } => {
                    if self.contains_temporal_text_cast(subject)? {
                        return Ok(true);
                    }
                    members.as_slice()
                }
            },
            Input::Choice(choice) => match choice.as_ref() {
                Choice::FirstNonNull { values, .. } => values.as_slice(),
                Choice::Case { selector, arms, otherwise } => {
                    for child in selector.iter().chain(arms.iter().flatten()).chain(otherwise) {
                        if self.contains_temporal_text_cast(child)? {
                            return Ok(true);
                        }
                    }
                    return Ok(false);
                }
            },
            _ => return Ok(false),
        };
        for child in children {
            if self.contains_temporal_text_cast(child)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn emit_assignment(&mut self, assignment: &BoundAssignment, slot: Slot) {
        match assignment {
            BoundAssignment::Scalar(expression) => {
                self.instructions.push(Instruction::Assign { slot, expression: expression.clone() });
            }
            BoundAssignment::Host(command, bindings) => self.assign_query(*command, bindings.clone(), slot),
        }
    }

    fn assign_value(&mut self, target: Binding, value: &RoutineValue<'a>, trigger_field: bool) -> Result<(), CompileError> {
        let assignment = self.bind_assignment_with_package_reads(value, target.logical_type, trigger_field)?;
        self.emit_assignment(&assignment, target.slot);
        Ok(())
    }

    fn bind_assignment_with_package_reads(
        &mut self, value: &RoutineValue<'a>, target: LogicalType, trigger_field: bool,
    ) -> Result<BoundAssignment, CompileError> {
        if let (Some(scope), RoutineValue::Scalar { input, .. }) = (self.options.package_scope, value) {
            self.load_package_operands(input, scope)?;
        }
        let result = self.bind_assignment_value(value, target, trigger_field);
        self.package_reads.clear();
        result
    }

    fn assignment_expression(&mut self, assignment: BoundAssignment) -> Arc<PhysicalExpr> {
        match assignment {
            BoundAssignment::Scalar(expression) => expression,
            BoundAssignment::Host(command, bindings) => {
                let slot = self.slots;
                self.slots += 1;
                self.assign_query(command, bindings, slot);
                PhysicalExpr::input(scalar::InputSlot(slot))
            }
        }
    }

    fn load_package_operands(&mut self, input: &Input<'_>, scope: PackageScope<'_>) -> Result<(), CompileError> {
        match input {
            Input::Variable(name) if self.lookup_input(name).is_none() => {
                if let Some(variable) = (scope.variable)(name) {
                    let command = self.add_sql(BoundSql {
                        kind: CommandKind::ReadPackageVariable(variable.clone()),
                        route_position: None, route_sql: Vec::new(), sql: Vec::new(),
                        inputs: Vec::new(), outputs: vec![variable.logical_type.clone()],
                    })?;
                    let slot = self.slots;
                    self.slots += 1;
                    self.instructions.push(Instruction::Sql {
                        command, bindings: Box::new([]), outputs: Box::new([slot]),
                    });
                    self.package_reads.insert(
                        name.to_ascii_lowercase(),
                        Binding {
                            slot,
                            logical_type: variable.logical_type,
                        },
                    );
                }
            }
            Input::Arithmetic(_, operands) | Input::Quotient(operands) | Input::Bitwise(_, operands) => {
                for operand in operands.iter() {
                    self.load_package_operands(operand, scope)?;
                }
            }
            Input::Negate(operand) | Input::InvertBits(operand) | Input::IntegerCast(_, operand)
            | Input::TemporalCast(_, operand) | Input::Collate(operand, _) => self.load_package_operands(operand, scope)?,
            // Keep reads in conditional and potentially skipped operands on the existing path.
            _ => {}
        }
        Ok(())
    }

    fn sql_outputs(&self, targets: &[&[u8]]) -> Result<Vec<Binding>, CompileError> {
        targets
            .iter()
            .map(|name| self.lookup(name).ok_or(CompileError::Unsupported))
            .collect()
    }

    fn add_sql(&mut self, sql: BoundSql) -> Result<crate::SqlId, CompileError> {
        if sql.inputs.iter().any(|logical_type| logical_type.as_enum_set().is_some()) {
            return Err(CompileError::Unsupported);
        }
        for output_type in &sql.outputs {
            if let Some(id) = output_type.as_enum_set() {
                if !matches!(&sql.kind, CommandKind::Sql { .. } | CommandKind::Call(_)
                    | CommandKind::Cursor(CursorAction::Fetch, _)
                    | CommandKind::PackageCursor(CursorAction::Fetch, _))
                {
                    return Err(CompileError::Unsupported);
                }
                self.enum_set(id)?;
            }
        }
        let command = self
            .sql_commands
            .len()
            .try_into()
            .map_err(|_| CompileError::InvalidProgram)?;
        self.sql_commands.push(sql);
        Ok(command)
    }

    fn scalar_argument_type(&self, input: &Input<'a>) -> Result<LogicalType, CompileError> {
        match input {
            Input::Integer(_) => self.integer_operand_type(input)?,
            Input::Literal(Value::Decimal(value)) => Some(LogicalType::decimal(value.exact_type())),
            Input::Literal(Value::Null) => Some(LogicalType::BIGINT),
            _ => self.input_type(input)?,
        }
        .ok_or(CompileError::Unsupported)
    }

    fn record_match(&self, source: u64, target: u64) -> Option<OverloadMatch> {
        if source == target {
            Some(OverloadMatch::SameClasses)
        } else if (self.options.record_types_compatible)(source, target) {
            Some(OverloadMatch::ImplicitCast)
        } else {
            None
        }
    }

    fn sql_expression_argument_type(
        &self, expression: &PlSqlExpression<'a>, scalar_context: SqlOperandContext,
    ) -> Result<SqlArgumentType, CompileError> {
        let rewritten = self.rewrite_sql_expression(expression)?;
        let inputs = rewritten.bindings.iter().map(|reference| {
            self.sql_input_binding(reference.node).map(|binding| binding.logical_type)
        }).collect::<Result<Vec<_>, _>>()?;
        let context = if expression.is_query() { SqlOperandContext::Query } else { scalar_context };
        (self.options.sql_argument_type)(&rewritten.sql, &inputs, context)
            .ok_or(CompileError::Unsupported)
    }

    fn select_package_overload(
        &self,
        offset: usize,
        candidates: Vec<ProcedureSignature>,
        arguments: &[CallArgument<'a>],
        records: &[Option<RecordOperand<'_>>],
        actual_types: impl Fn(usize) -> (Option<LogicalType>, bool),
        can_cast: &dyn Fn(SqlArgumentType, LogicalType) -> bool,
    ) -> Result<ProcedureSignature, CompileError> {
        let classify = |logical_type: &LogicalType| CallTypeClass::of(logical_type, self.options.date_representation);
        let typed_operand = |argument_type| {
            let class = match &argument_type {
                SqlArgumentType::Scalar(logical_type) => classify(logical_type),
                SqlArgumentType::DecimalInt => CallTypeClass::DecimalInt,
                SqlArgumentType::HostOnly => return Err(CompileError::Unsupported),
            };
            Ok(OverloadOperand::Scalar(argument_type, class))
        };
        let actual_classes = arguments.iter().enumerate().map(|(index, argument)| {
            match records[index] {
                Some(RecordOperand::Parameter(record)) => return Ok(OverloadOperand::Record(record)),
                Some(RecordOperand::Trigger(_)) => return Err(CompileError::Unsupported),
                None => {}
            }
            if let CallOperand::Variable { name, scope } = argument.operand {
                let argument_type = (self.options.session_argument_type)(name, scope).ok_or(CompileError::Unsupported)?;
                return typed_operand(argument_type);
            }
            if let CallOperand::SqlExpression(expression) = &argument.operand {
                return typed_operand(
                    self.sql_expression_argument_type(expression, SqlOperandContext::CallExpression)?,
                );
            }
            let (argument_type, computed) = actual_types(index);
            let actual_type = argument_type.ok_or(CompileError::Unsupported)?;
            let CallOperand::Scalar(input) = &argument.operand else {
                return Err(CompileError::Unsupported);
            };
            match (input, actual_type.id()) {
                (Input::Variable(_) | Input::Integer(_) | Input::String(..), _)
                | (Input::Literal(Value::Decimal(_)) | Input::Arithmetic(..), Id::Decimal) => {}
                _ if computed && actual_type.is_floating() => {}
                (Input::TextBuiltin(builtin), Id::Varchar | Id::Varbinary)
                    if matches!(builtin.as_ref(), TextBuiltin::Concat(_)) => {}
                (Input::TemporalCast(..) | Input::Choice(_), _)
                    if actual_type.is_temporal() && self.contains_temporal_text_cast(input)? => {}
                _ => return Err(CompileError::Unsupported),
            }
            typed_operand(SqlArgumentType::Scalar(actual_type))
        }).collect::<Result<Vec<_>, _>>()?;
        let mut matches = Vec::new();
        for candidate in candidates {
            if candidate
                .parameters
                .iter()
                .any(|formal| matches!(formal.parameter_type, ProcedureParameterType::EnumSet))
            {
                // Domain-aware overload comparison still uses the catalog resolver.
                return Err(CompileError::Unsupported);
            }
            let CallAssociation::Matched(association) = associate_call_arguments(arguments, &candidate.parameters) else {
                continue;
            };
            let classes = candidate.parameters.iter().map(|formal| match &formal.parameter_type {
                ProcedureParameterType::Scalar(logical_type) => classify(logical_type),
                ProcedureParameterType::EnumSet => CallTypeClass::EnumSet,
                ProcedureParameterType::Record { .. } => CallTypeClass::Record,
            }).collect::<Vec<_>>();
            let Some(quality) = association.into_iter().zip(candidate.parameters.iter().zip(&classes))
                .try_fold(OverloadMatch::SameClasses, |rank, (actual, (formal, target_class))| {
                    let AssociatedArgument::Supplied(index) = actual else {
                        // Only an omitted input participates through its registered default.
                        return Some(if formal.default_argument == ParameterDefault::RequiresCast {
                            OverloadMatch::ImplicitCast
                        } else {
                            rank
                        });
                    };
                    match (&actual_classes[index], &formal.parameter_type) {
                        (OverloadOperand::Scalar(source, source_class), ProcedureParameterType::Scalar(target)) => {
                            let quality = source_class.match_quality(*target_class);
                            (quality == OverloadMatch::SameClasses || can_cast(source.clone(), target.clone()))
                                .then(|| rank.max(quality))
                        }
                        (OverloadOperand::Record(source), ProcedureParameterType::Record { table_id, .. })
                            if formal.mode == ProcedureMode::In =>
                            self.record_match(source.table_id, *table_id).map(|quality| rank.max(quality)),
                        _ => None,
                    }
                }) else {
                continue;
            };
            matches.push((candidate, classes, quality));
        }
        let best = matches.iter().map(|(_, _, quality)| *quality).min().ok_or(CompileError::Unsupported)?;
        let name = std::mem::take(&mut matches[0].0.name);
        matches.retain(|(_, _, quality)| *quality == best);
        if (best != OverloadMatch::SameClasses || matches.len() != 1)
            && (0..arguments.len()).any(|index| actual_types(index).1)
        {
            // Keep coercion ranking and ambiguity diagnostics on the existing path for these expressions.
            return Err(CompileError::Unsupported);
        }
        let ambiguous = || CompileError::AmbiguousPackageCall { name, offset };
        if matches.len() == 1 {
            return Ok(matches.swap_remove(0).0);
        }
        if best == OverloadMatch::SameClasses {
            return Err(ambiguous());
        }
        let arity = matches[0].1.len();
        if matches.iter().any(|(_, classes, _)| classes.len() != arity) {
            return Err(CompileError::Unsupported);
        }
        let mut winner = None;
        for index in 0..arity {
            let first_class = matches[0].1[index];
            if matches.iter().all(|(_, classes, _)| classes[index] == first_class) {
                continue;
            }
            // A differing formal class can break a tie only if every candidate is numeric there.
            if matches.iter().any(|(_, classes, _)| classes[index].numeric_preference().is_none()) {
                return Err(ambiguous());
            }
            let preferred = matches.iter().enumerate()
                .min_by_key(|(_, (_, classes, _))| classes[index].numeric_preference())
                .map(|(candidate, _)| candidate).expect("overload candidates");
            if winner.is_some_and(|prev| prev != preferred) {
                return Err(ambiguous());
            }
            winner = Some(preferred);
        }
        winner.map(|index| matches.swap_remove(index).0).ok_or_else(ambiguous)
    }

    fn bind_call(&mut self, statement: &'a Node, arguments: &[CallArgument<'a>]) -> Result<(), CompileError> {
        let lookup = (self.options.procedure_lookup)(statement);
        if matches!(lookup, ProcedureLookup::Unsupported) {
            return Err(CompileError::Unsupported);
        }
        let package_scope = self.options.package_scope;
        let record_operands = arguments.iter().map(|argument| match &argument.operand {
            CallOperand::Scalar(Input::Variable(name)) if self.lookup(name).is_none() => {
                if self.options.in_trigger && name.eq_ignore_ascii_case(b"old") {
                    Some(RecordOperand::Trigger(TriggerRow::Old))
                } else if self.options.in_trigger && name.eq_ignore_ascii_case(b"new") {
                    Some(RecordOperand::Trigger(TriggerRow::New))
                } else {
                    self.options.record_parameters.iter().find(|parameter| parameter.name.eq_ignore_ascii_case(name))
                        .map(RecordOperand::Parameter)
                }
            }
            _ => None,
        }).collect::<Vec<_>>();
        if matches!(lookup, ProcedureLookup::Missing)
            && record_operands.iter().any(|record| matches!(record, Some(RecordOperand::Parameter(_))))
        {
            return Err(CompileError::Unsupported);
        }
        let unique_signature = matches!(&lookup, ProcedureLookup::Found { .. });
        // A session variable has no static type for overload selection.
        let allow_computed = (unique_signature || matches!(&lookup, ProcedureLookup::Overloads(_)))
            && arguments.iter().all(|argument| match argument.operand {
                CallOperand::Scalar(_) => true,
                CallOperand::Variable { scope: VariableArgumentScope::User, .. } => unique_signature,
                _ => false,
            });
        let computed = arguments.iter().map(|argument| {
            let CallOperand::Scalar(input) = &argument.operand else { return None };
            if !allow_computed || !self.uses_enum_set_arithmetic(input, argument.syntax) {
                return None;
            }
            self.enum_set_arithmetic(input).and_then(|(input, _, double)| double.then_some(input))
        }).collect::<Vec<_>>();
        let actuals = arguments.iter().zip(&record_operands).zip(&computed).map(|((argument, record), computed)| match &argument.operand {
            _ if record.is_some() => Ok((None, None)),
            CallOperand::Scalar(input) => {
                if let (Some(scope), Input::Variable(name)) = (package_scope, input) {
                    if self.lookup(name).is_none() {
                        if let Some(variable) = (scope.variable)(name) {
                            return Ok((Some(variable.logical_type.clone()), Some(variable)));
                        }
                    }
                }
                self.scalar_argument_type(computed.as_ref().unwrap_or(input))
                    .map(|logical_type| (Some(logical_type), None))
            }
            CallOperand::SqlExpression(_) => Ok((None, None)),
            CallOperand::Variable { name, scope } => {
                if *scope != VariableArgumentScope::User && !(self.options.system_variable_exists)(name) {
                    return Err(CompileError::UnknownSystemVariable {
                        name: name.to_vec(), offset: argument.offset,
                    });
                }
                Ok((None, None))
            }
        })
            .collect::<Result<Vec<_>, _>>()?;
        let temporal_arguments = arguments.iter().map(|argument| match &argument.operand {
            CallOperand::Scalar(input) if self.contains_temporal_text_cast(input)? => {
                PlSqlExpression::local_scalar(argument.syntax).ok_or(CompileError::Unsupported).map(Some)
            }
            _ => Ok(None),
        }).collect::<Result<Vec<_>, _>>()?;
        let selected_overload = matches!(lookup, ProcedureLookup::Overloads(_));
        let lookup = match lookup {
            ProcedureLookup::Overloads(candidates) => {
                let scope = package_scope.ok_or(CompileError::Unsupported)?;
                let actual_type = |index: usize| {
                    let (argument_type_hint, package_variable) = actuals[index].clone();
                    // DECIMAL stored as DecimalInt has a different host overload class.
                    let effective_type = if package_variable.is_some_and(|variable| variable.decimal_int) {
                        None
                    } else {
                        argument_type_hint
                    };
                    (effective_type, computed[index].is_some())
                };
                let selected = self.select_package_overload(
                    statement.span().start, candidates, arguments, &record_operands, actual_type, scope.can_cast,
                )?;
                ProcedureLookup::Found { procedure: selected.target, parameters: selected.parameters }
            }
            lookup => lookup,
        };
        let mut inputs = Vec::new();
        let mut bindings = Vec::new();
        let mut destinations = Vec::new();
        let mut outputs = Vec::new();
        let mut expression_inputs = Vec::new();
        let mut expression_bindings = Vec::new();
        let mut ordered = false;
        let call = match lookup {
            ProcedureLookup::Unsupported | ProcedureLookup::Overloads(_) => unreachable!(),
            ProcedureLookup::Missing => {
                if arguments.iter().any(|argument| argument.sql_probe.is_some()) {
                    return Err(CompileError::Unsupported);
                }
                ProcedureCall::Missing
            }
            ProcedureLookup::Found { procedure, parameters } => {
                let package_call = package_scope.is_some() || !matches!(procedure, ProcedureTarget::Standalone { .. });
                match associate_call_arguments(arguments, &parameters) {
                    CallAssociation::WrongArity => match procedure {
                        ProcedureTarget::Standalone { id, version } if !package_call
                            && !arguments.iter().any(|argument| argument.sql_probe.is_some()) => {
                            ProcedureCall::WrongArity { id, version }
                        }
                        _ => return Err(CompileError::Unsupported),
                    },
                    CallAssociation::PositionalAfterNamed => {
                        if package_call {
                            return Err(CompileError::Unsupported);
                        }
                        return Err(CompileError::PositionalAfterNamed { offset: statement.span().start });
                    }
                    CallAssociation::Matched(association) => {
                        let has_omitted_argument = association.iter().any(|actual| matches!(actual, AssociatedArgument::Omitted));
                        let host_evaluates_defaults = has_omitted_argument
                            && association.iter().zip(&parameters).any(|(actual, formal)| match *actual {
                                AssociatedArgument::Supplied(index) => actuals[index].1.is_some()
                                    || arguments[index].operand.uses_host_value(formal.mode)
                                    || computed[index].is_some(),
                                AssociatedArgument::Omitted => false,
                            });
                        if !host_evaluates_defaults && has_omitted_argument
                            && arguments.iter().any(|argument| {
                                !matches!(argument.operand, CallOperand::Scalar(
                                    Input::Variable(_) | Input::Literal(_) | Input::Integer(_) | Input::String(..)
                                ))
                            })
                        {
                            // The old lowering could choose host evaluation for these other expressions.
                            return Err(CompileError::Unsupported);
                        }
                        let mut output_arguments = Vec::new();
                        let mut variable_arguments = Vec::new();
                        let mut expression_arguments = Vec::new();
                        let mut package_arguments = Vec::new();
                        let mut record_arguments = Vec::new();
                        let mut host_defaults = Vec::new();
                        let mut clear_diagnostics = false;
                        for (index, (actual, formal)) in association.into_iter().zip(parameters).enumerate() {
                            let AssociatedArgument::Supplied(actual) = actual else {
                                let enum_default = matches!(formal.parameter_type, ProcedureParameterType::EnumSet);
                                if host_evaluates_defaults || enum_default {
                                    host_defaults.push(index);
                                }
                                inputs.push(LogicalType::BIGINT);
                                // The marker selects the callee's default even for a NULL payload.
                                let payload = if enum_default { Value::Null } else { Value::Signed(0) };
                                bindings.push(PhysicalExpr::constant(payload));
                                continue;
                            };
                            let (actual_type, package_variable) = actuals[actual].clone();
                            let operand = &arguments[actual].operand;
                            let enum_formal = matches!(formal.parameter_type, ProcedureParameterType::EnumSet);
                            let formal_type = match (&formal.parameter_type, record_operands[actual]) {
                                (ProcedureParameterType::Scalar(parameter_type), None) => parameter_type.clone(),
                                (ProcedureParameterType::EnumSet, None) => LogicalType::BIGINT,
                                (record_type, operand) => {
                                    let parameter = match (record_type, operand) {
                                        (ProcedureParameterType::Record { accepts_old: true, .. },
                                            Some(RecordOperand::Trigger(TriggerRow::Old))) => 0,
                                        (ProcedureParameterType::Record { accepts_new: true, .. },
                                            Some(RecordOperand::Trigger(TriggerRow::New))) => 1,
                                        (ProcedureParameterType::Record { table_id, .. },
                                            Some(RecordOperand::Parameter(source)))
                                            if self.record_match(source.table_id, *table_id).is_some() =>
                                            source.position,
                                        _ => return Err(CompileError::Unsupported),
                                    };
                                    if formal.mode != ProcedureMode::In {
                                        return Err(CompileError::Unsupported);
                                    }
                                    record_arguments.push(RecordArgument { index, parameter });
                                    // The host replaces the empty scalar slot with its current record.
                                    inputs.push(LogicalType::BIGINT);
                                    bindings.push(PhysicalExpr::constant(Value::Null));
                                    continue;
                                }
                            };
                            if computed[actual].is_some() {
                                // Pass the DOUBLE result as an IN value. The routine converts it to its formal type.
                                if formal.mode != ProcedureMode::In
                                    || !(formal_type.is_integer() || formal_type.is_floating())
                                {
                                    return Err(CompileError::Unsupported);
                                }
                            } else if package_call && !enum_formal && !selected_overload && !operand.uses_host_value(formal.mode) {
                                let Some(resolved_type) = actual_type.as_ref() else { return Err(CompileError::Unsupported) };
                                if !matches!(&arguments[actual].operand, CallOperand::Scalar(Input::Literal(Value::Null))) {
                                    Self::check_input_type(Some(&formal_type), resolved_type)?;
                                }
                            }
                            if let Some(variable) = package_variable {
                                if formal.mode != ProcedureMode::In && !variable.writable {
                                    return Err(CompileError::Unsupported);
                                }
                                // The current call interface evaluates package OUT operands without writing them back.
                                package_arguments.push(PackageArgument { index, variable });
                                inputs.push(formal_type);
                                bindings.push(PhysicalExpr::constant(Value::Null));
                                continue;
                            }
                            let expression = match operand {
                                CallOperand::SqlExpression(expression) => Some(expression),
                                _ => temporal_arguments[actual].as_ref(),
                            };
                            if let Some(expression) = expression {
                                if formal.mode != ProcedureMode::In {
                                    return Err(CompileError::Unsupported);
                                }
                                let package_operand = !expression.is_query() && package_scope.is_some_and(|scope| {
                                    parser::embedded_sql_references(expression.expression()).iter()
                                        .any(|reference| refers_to_package_function(reference.node, scope))
                                });
                                if !selected_overload {
                                    let probe = arguments[actual].sql_probe.or(
                                        package_operand.then_some(SqlOperandContext::CallExpression),
                                    );
                                    if let Some(context) = probe {
                                        self.sql_expression_argument_type(expression, context)?;
                                    }
                                }
                                let BoundSqlExpression { sql, values, locals } = self.bind_sql_expression(expression)?;
                                if package_operand && matches!(operand, CallOperand::SqlExpression(_)) {
                                    self.mark_bound_package_functions(expression);
                                }
                                expression_arguments.push(ExpressionArgument {
                                    index,
                                    sql,
                                    input_count: values.len(),
                                    is_query: expression.is_query(),
                                    offset: arguments[actual].offset,
                                });
                                expression_bindings.extend(values);
                                expression_inputs.extend(locals.into_iter().map(|binding| binding.logical_type));
                                inputs.push(formal_type);
                                bindings.push(PhysicalExpr::constant(Value::Null));
                                clear_diagnostics = true;
                                continue;
                            }
                            let argument = match operand {
                                CallOperand::Scalar(argument) => computed[actual].as_ref().unwrap_or(argument),
                                CallOperand::SqlExpression(_) => unreachable!(),
                                CallOperand::Variable { name, scope } => {
                                    let output = formal.mode != ProcedureMode::In;
                                    let user = *scope == VariableArgumentScope::User;
                                    if output && !user {
                                        // The legacy compiler rejects the destination at first use.
                                        self.first_use_error = Some(FirstUseError::SystemVariableOutput);
                                    }
                                    // The SQL host reads the variable using the expression type bound at compile time.
                                    variable_arguments.push(VariableArgument {
                                        index, name: name.to_vec(), scope: *scope, write_back: output && user,
                                    });
                                    inputs.push(formal_type);
                                    bindings.push(PhysicalExpr::constant(Value::Null));
                                    continue;
                                }
                            };
                            if formal.mode != ProcedureMode::In {
                                let (target, trigger_field) = match argument {
                                    Input::Variable(name) => (self.lookup(name).ok_or(CompileError::InvalidProgram)?, None),
                                    Input::TriggerField(row, name) => {
                                        let (field, index) = self.trigger.write(*row, name)?;
                                        (field, Some(index))
                                    }
                                    _ => return Err(CompileError::Unsupported),
                                };
                                let source = match &formal.parameter_type {
                                    ProcedureParameterType::Scalar(logical_type) if trigger_field.is_none() => {
                                        logical_type.as_integer()
                                    }
                                    _ => None,
                                };
                                let integer_writeback = match (source, target.logical_type.as_integer()) {
                                    (Some(source), Some(target)) => {
                                        let checked_width = match (source, target) {
                                            (IntegerType::Signed(from), IntegerType::Signed(to))
                                            | (IntegerType::Unsigned(from), IntegerType::Unsigned(to)) =>
                                                (from as u8 > to as u8).then_some(to),
                                            (_, IntegerType::Signed(to) | IntegerType::Unsigned(to)) => Some(to),
                                        };
                                        Some(IntegerWriteback { source, checked_width })
                                    }
                                    _ => None,
                                };
                                output_arguments.push(OutputArgument { index, trigger_field, integer_writeback });
                                destinations.push(target.slot);
                                outputs.push(target.logical_type);
                            }
                            if formal.mode == ProcedureMode::Out {
                                inputs.push(formal_type);
                                bindings.push(PhysicalExpr::constant(Value::Null));
                            } else {
                                let resolved_type = actual_type.ok_or(CompileError::InvalidProgram)?;
                                clear_diagnostics |= !matches!(argument,
                                    Input::Variable(_) | Input::Literal(_) | Input::Integer(_) | Input::String(..));
                                if let Some(domain) = resolved_type.as_enum_set() {
                                    if !enum_formal {
                                        return Err(CompileError::Unsupported);
                                    }
                                    let collation = self.enum_set(domain)?.collation();
                                    let text = TextType::utf8mb4(collation, CollationCoercibility::Implicit);
                                    inputs.push(LogicalType::varchar(CharacterType { max_chars: 0, text }));
                                    bindings.push(self.bind_enum_set_text(argument, domain)?);
                                } else {
                                    bindings.push(self.bind_input(argument, Some(&resolved_type))?);
                                    inputs.push(resolved_type);
                                }
                            }
                        }
                        ordered = !expression_arguments.is_empty()
                            || !package_arguments.is_empty()
                            || (clear_diagnostics && !variable_arguments.is_empty());
                        if clear_diagnostics || !host_defaults.is_empty() {
                            self.instructions.push(Instruction::ClearDiagnostics);
                        }
                        ProcedureCall::Invoke {
                            procedure, output_arguments, variable_arguments, expression_arguments, package_arguments,
                            record_arguments, host_defaults,
                        }
                    }
                }
            }
        };
        if !matches!(call, ProcedureCall::Invoke { .. })
            && (temporal_arguments.iter().any(Option::is_some)
                || arguments.iter().any(|argument| matches!(argument.operand, CallOperand::SqlExpression(_))))
        {
            return Err(CompileError::Unsupported);
        }
        // The host requests these local reads only when it reaches their SQL operand.
        inputs.extend(expression_inputs);
        bindings.extend(expression_bindings);
        let command = self.add_sql(BoundSql {
            kind: CommandKind::Call(call), route_position: None, sql: Vec::new(), inputs, outputs,
            route_sql: Vec::new(),
        })?;
        let bindings = bindings.into_boxed_slice();
        let outputs = destinations.into_boxed_slice();
        self.instructions.push(if ordered {
            Instruction::OrderedCall { command, bindings, outputs }
        } else {
            Instruction::Sql { command, bindings, outputs }
        });
        Ok(())
    }

    fn bind_setting(&mut self, name: &[u8], scope: SettingScope, value: Option<&RoutineValue<'a>>) -> Result<(), CompileError> {
        if scope != SettingScope::User {
            if !(self.options.system_variable_exists)(name) {
                return Err(CompileError::UnknownTarget(name.to_vec()));
            }
            if name.eq_ignore_ascii_case(b"autocommit") && (self.return_type.is_some() || self.options.in_trigger) {
                return Err(CompileError::RestrictedAutocommit);
            }
        }
        let mut decimal_arithmetic = false;
        let value = match value {
            Some(RoutineValue::Scalar { input, syntax }) => {
                if matches!(input, Input::Arithmetic(..) | Input::Quotient(..)) {
                    decimal_arithmetic = matches!(input, Input::Arithmetic(..))
                        && self.setting_decimal_operands(input);
                    if !decimal_arithmetic {
                        let expression = PlSqlExpression::local_scalar(syntax).ok_or(CompileError::Unsupported)?;
                        return self.bind_setting_expression(name, scope, &expression);
                    }
                }
                Some(input)
            }
            Some(RoutineValue::Sql { expression, .. }) => {
                return self.bind_setting_expression(name, scope, expression);
            }
            None => None,
        };
        let (bindings, inputs) = match value {
            None => (Box::default(), Vec::new()),
            Some(Input::Literal(Value::Decimal(value))) => {
                let decimal_type = value.exact_type();
                let value = value.as_ref().clone().with_display(DecimalDisplay::FixedScale(decimal_type.scale()));
                let input = PhysicalExpr::constant(Value::Decimal(Arc::new(value)));
                (Box::from([input]), vec![LogicalType::decimal(decimal_type)])
            }
            Some(value) => {
                let argument_type = self.scalar_argument_type(value)?;
                if argument_type.id() == Id::Decimal && !decimal_arithmetic && !matches!(value, Input::Variable(_)) {
                    return Err(CompileError::Unsupported);
                }
                let input = self.bind_input(value, Some(&argument_type))?;
                (Box::from([input]), vec![argument_type])
            }
        };
        let command = self.add_sql(BoundSql {
            kind: CommandKind::Setting { name: name.to_vec(), scope, is_default: value.is_none(), decimal_arithmetic },
            route_position: None,
            route_sql: Vec::new(),
            sql: Vec::new(),
            inputs,
            outputs: Vec::new(),
        })?;
        self.instructions.push(Instruction::Sql { command, bindings, outputs: Box::default() });
        Ok(())
    }

    fn setting_decimal_operands(&self, input: &Input<'_>) -> bool {
        match input {
            Input::Arithmetic(IntegerOperation::Add | IntegerOperation::Sub | IntegerOperation::Mul, operands) => {
                operands.iter().all(|operand| self.setting_decimal_operands(operand))
            }
            Input::Literal(Value::Decimal(value)) => value.exact_type().scale() <= sql_decimal::MAX_SCALE,
            Input::Variable(_) | Input::Positional(_) | Input::TriggerField(..) => {
                matches!(self.input_type(input), Ok(Some(logical_type)) if logical_type.id() == Id::Decimal)
            }
            _ => false,
        }
    }

    fn bind_user_variable_query(&mut self, name: &[u8], query: &PlSqlExpression<'a>) -> Result<(), CompileError> {
        let BoundSqlExpression { sql, values, locals } = self.bind_sql_expression(query)?;
        let command = self.add_sql(BoundSql {
            kind: CommandKind::SetUserVariableFromQuery { name: name.to_vec(), offset: query.expression().span().start },
            route_position: None,
            route_sql: Vec::new(),
            sql,
            inputs: locals.into_iter().map(|binding| binding.logical_type).collect(),
            outputs: Vec::new(),
        })?;
        self.instructions.push(Instruction::Sql { command, bindings: values, outputs: Box::default() });
        Ok(())
    }

    fn bind_setting_expression(
        &mut self, name: &[u8], scope: SettingScope, expression: &PlSqlExpression<'a>,
    ) -> Result<(), CompileError> {
        let BoundSqlExpression { sql, values, locals } = self.bind_sql_expression(expression)?;
        let inputs: Vec<_> = locals.into_iter().map(|binding| binding.logical_type).collect();
        if !expression.is_query() {
            self.probe_sql_value(expression, &sql, &inputs, SqlOperandContext::ScalarFunction)?;
        }
        let command = self.add_sql(BoundSql {
            kind: CommandKind::SetVariableFromExpression {
                name: name.to_vec(), scope, offset: expression.expression().span().start,
                is_query: expression.is_query(),
            },
            route_position: None,
            route_sql: Vec::new(),
            sql,
            inputs,
            outputs: Vec::new(),
        })?;
        self.instructions.push(Instruction::Sql { command, bindings: values, outputs: Box::default() });
        Ok(())
    }

    fn bind_sql(&mut self, statement: &'a Node, targets: &[SqlTarget<'a>]) -> Result<(), CompileError> {
        let diagnostics = routine_diagnostics_stacked(statement);
        if diagnostics == Some(true) && self.handler_depth == 0 {
            // The inactive-handler error precedes resolving the diagnostic targets.
            self.emit_deferred_error(DeferredStatementError::InactiveStackedDiagnostics);
            return Ok(());
        }
        let rewritten = self.rewrite_sql(statement, false)?;
        let (bindings, inputs) = self.sql_inputs(&rewritten)?;
        let (kind, route_position, outputs, destinations) =
            if let Some(stacked) = diagnostics {
                // The host reads and writes the same projection of routine slots.
                let slots: Vec<_> = inputs.iter().map(|binding| binding.slot).collect();
                let destinations = slots.iter().copied().collect();
                (CommandKind::Diagnostics { stacked, slots }, None, Vec::new(), destinations)
            } else {
                let mut user_outputs = Vec::new();
                let mut outputs = Vec::new();
                let mut destinations = Vec::new();
                for (column, target) in targets.iter().enumerate() {
                    match target {
                        SqlTarget::Local(name) => {
                            let binding = self.lookup(name).ok_or(CompileError::Unsupported)?;
                            outputs.push(binding.logical_type);
                            destinations.push(binding.slot);
                        }
                        SqlTarget::UserVariable(name) => {
                            user_outputs.push(UserVariableOutput { column, name: name.to_vec() });
                        }
                    }
                }
                (
                    CommandKind::Sql { user_outputs },
                    Some(self.instructions.len()),
                    outputs,
                    destinations.into_boxed_slice(),
                )
            };
        let command = self.add_sql(BoundSql {
            kind,
            route_position,
            route_sql: rewritten.route_sql,
            sql: rewritten.sql,
            inputs: inputs.into_iter().map(|binding| binding.logical_type).collect(),
            outputs,
        })?;
        self.instructions.push(Instruction::Sql { command, bindings, outputs: destinations });
        Ok(())
    }

    fn declare_cursor(&mut self, name: &[u8], query: &'a Node) -> Result<(), CompileError> {
        let key = name.to_ascii_lowercase();
        let scope = self.scopes.last().ok_or(CompileError::InvalidProgram)?;
        if scope.cursors.contains_key(&key) {
            return Err(CompileError::DuplicateCursor(name.to_vec()));
        }
        if self.lookup(name).is_some() {
            return Err(CompileError::Unsupported);
        }
        let slot = self.slots;
        self.slots += 1;
        let rewritten = self.rewrite_sql(query, true)?;
        let (bindings, inputs) = self.sql_inputs(&rewritten)?;
        let open_command = self.add_sql(BoundSql {
            kind: CommandKind::Cursor(CursorAction::Open, slot),
            route_position: None,
            route_sql: rewritten.route_sql,
            sql: rewritten.sql,
            inputs: inputs.into_iter().map(|binding| binding.logical_type).collect(),
            outputs: Vec::new(),
        })?;
        let scope = self.scopes.last_mut().ok_or(CompileError::InvalidProgram)?;
        scope.cursors.insert(
            key,
            CursorBinding {
                slot,
                open_command,
                bindings,
            },
        );
        Ok(())
    }

    fn bind_cursor(
        &mut self,
        name: &[u8],
        action: CursorAction,
        targets: &[&[u8]],
    ) -> Result<(), CompileError> {
        let key = name.to_ascii_lowercase();
        let cursor = self
            .scopes
            .iter()
            .rev()
            .find_map(|scope| scope.cursors.get(&key));
        let Some(cursor) = cursor else {
            let package = match self.options.package_scope.map(|scope| (scope.cursor)(name)) {
                Some(PackageCursorLookup::Found(cursor)) => cursor,
                Some(PackageCursorLookup::Unsupported) => return Err(CompileError::Unsupported),
                Some(PackageCursorLookup::Missing) | None => return Err(CompileError::UnknownCursor(name.to_vec())),
            };
            let destinations = self.sql_outputs(targets)?;
            let command = self.add_sql(BoundSql {
                kind: CommandKind::PackageCursor(action, package),
                route_position: (action == CursorAction::Open && self.handler_depth == 0)
                    .then_some(self.instructions.len()),
                route_sql: Vec::new(),
                sql: Vec::new(),
                inputs: Vec::new(),
                outputs: destinations.iter().map(|binding| binding.logical_type.clone()).collect(),
            })?;
            self.instructions.push(Instruction::Sql {
                command,
                bindings: Box::default(),
                outputs: destinations.iter().map(|binding| binding.slot).collect(),
            });
            return Ok(());
        };
        let slot = cursor.slot;
        let destinations = self.sql_outputs(targets)?;
        let (command, bindings) = if action == CursorAction::Open {
            if self.handler_depth == 0 {
                // The declaration checks the query, but routing follows the first OPEN.
                self.sql_commands[cursor.open_command as usize]
                    .route_position
                    .get_or_insert(self.instructions.len());
            }
            (cursor.open_command, cursor.bindings.clone())
        } else {
            let command = self.add_sql(BoundSql {
                kind: CommandKind::Cursor(action, slot),
                route_position: None,
                route_sql: Vec::new(),
                sql: Vec::new(),
                inputs: Vec::new(),
                outputs: destinations.iter().map(|binding| binding.logical_type.clone()).collect(),
            })?;
            (command, Box::default())
        };
        self.instructions.push(Instruction::Cursor {
            slot,
            action,
            command,
            bindings,
            outputs: destinations.iter().map(|binding| binding.slot).collect(),
        });
        Ok(())
    }
}

#[derive(Debug, PartialEq)]
pub enum CompiledParameterDefault {
    Constant(Value),
    SqlExpression,
    VariableExpression,
    StoredFunctionExpression { count: usize, reads_variables: bool },
}

/// Recognize equivalent declarations without evaluating their SQL expressions.
pub fn equivalent_parameter_defaults(left: &Node, right: &Node, target: LogicalType) -> bool {
    if parser::expression::equivalent_expressions(left, right) {
        return true;
    }
    // The declared DECIMAL determines the default's display scale. Compare
    // literal numbers only; a computed expression retains its own structure.
    if target.id() != Id::Decimal {
        return false;
    }
    matches!(
        (Input::decode(left), Input::decode(right)),
        (Some(Input::Literal(Value::Decimal(left))), Some(Input::Literal(Value::Decimal(right))))
            if left.compare(&right).is_eq()
    )
}

pub fn compile_parameter_default(
    syntax: &Node,
    target: LogicalType,
    source_is_utf8: bool,
    dates: DateRepresentation,
    system_variable_exists: &dyn Fn(&str) -> bool,
    package_name_exists: &dyn Fn(&str) -> bool,
) -> Option<CompiledParameterDefault> {
    let literal = strip_parentheses(syntax);
    match (target.as_temporal(), literal.kind()) {
        (Some(TemporalType::Timestamp(precision)), NodeKind::String | NodeKind::TimestampLiteral)
            if source_is_utf8 =>
        {
            let literal = literal.as_literal()?;
            if literal.concatenated {
                return None;
            }
            Temporal::parse_canonical_literal(
                literal.text, TemporalType::DateTime(precision), dates, FractionalSecondsMode::Round,
            )?;
            // The prepared SQL expression reads the caller's time zone at execution.
            Some(CompiledParameterDefault::SqlExpression)
        }
        _ => compile_constant_parameter_default(syntax, target, source_is_utf8, dates)
            .map(CompiledParameterDefault::Constant)
            .or_else(|| PlSqlExpression::parameter_default_expression(
                syntax, system_variable_exists, package_name_exists,
            )
                .map(|expression| match expression {
                    parser::ParameterDefaultExpression::Scalar => CompiledParameterDefault::SqlExpression,
                    parser::ParameterDefaultExpression::Variable => CompiledParameterDefault::VariableExpression,
                    parser::ParameterDefaultExpression::StoredFunction { count, reads_variables } =>
                        CompiledParameterDefault::StoredFunctionExpression { count, reads_variables },
                })),
    }
}

pub(crate) fn compile_enum_set_parameter_default(
    syntax: &Node,
    target: EnumSetType,
    source_collation: Option<TextCollation>,
) -> Option<Value> {
    let value = match Input::decode(syntax)? {
        Input::Literal(Value::Null) => return Some(Value::Null),
        Input::String(bytes, _) => {
            let collation = source_collation?;
            Value::Text(Arc::from(bytes), TextType::utf8mb4(collation, CollationCoercibility::Coercible))
        }
        Input::Integer(value) => Value::Unsigned(u64::try_from(value).ok()?),
        _ => return None,
    };
    let input = PhysicalExpr::constant(value);
    PhysicalExpr::try_new(Expr::CastEnumSet { input, target, overflow: OverflowPolicy::Error })
        .ok()?.evaluate(&[]).ok()
}

pub(crate) fn equivalent_enum_set_parameter_defaults(
    left: &Node,
    right: &Node,
    target: EnumSetType,
    source_collation: Option<TextCollation>,
) -> bool {
    compile_enum_set_parameter_default(left, target.clone(), source_collation)
        .zip(compile_enum_set_parameter_default(right, target, source_collation))
        .is_some_and(|(left, right)| left == right)
}

/// Bind a literal parameter default with the routine assignment rules.
pub(crate) fn compile_constant_parameter_default(
    syntax: &Node,
    target: LogicalType,
    source_is_utf8: bool,
    dates: DateRepresentation,
) -> Option<Value> {
    use sql_decimal::{AssignmentContext, AssignmentMode, assign_decimal};

    // Package defaults use the SQL column conversion's rounding, independent of caller mode.
    let temporal = |text, target| Temporal::parse_canonical_literal(
        text, target, dates, FractionalSecondsMode::Round,
    ).map(Value::Temporal);
    let literal = strip_parentheses(syntax);
    match (literal.kind(), target.as_temporal()) {
        (NodeKind::DateLiteral, Some(target @ TemporalType::Date))
        | (NodeKind::TimeLiteral, Some(target @ TemporalType::Time(_))) => {
            return temporal(literal.as_literal()?.text, target);
        }
        _ => {}
    }
    let input = Input::decode(syntax)?;
    // Parameter default constants keep the literal bytes, including for fixed-width types.
    match (input, target.id()) {
        (Input::Literal(Value::Null), _) => Some(Value::Null),
        (Input::String(bytes, _), _) if source_is_utf8 && target.is_temporal() =>
            temporal(bytes, target.as_temporal()?),
        (Input::Integer(year @ (0 | 1901..=2155)), Id::Year) => {
            Some(Value::Temporal(Temporal::Year(year as u16)))
        }
        (Input::String(bytes, chars), Id::Varchar | Id::Char) if source_is_utf8 => {
            let character_type = target.as_character()?;
            (chars <= character_type.max_chars).then(|| Value::Text(Arc::from(bytes), character_type.text))
        }
        (Input::String(bytes, _), Id::Varbinary | Id::Binary) if source_is_utf8 => {
            (bytes.len() <= target.as_binary()?.max_bytes as usize).then(|| Value::Binary(Arc::from(bytes)))
        }
        (Input::Literal(Value::Binary(bytes)), Id::Varbinary | Id::Binary) => {
            (bytes.len() <= target.as_binary()?.max_bytes as usize).then_some(Value::Binary(bytes))
        }
        (Input::Integer(value), _) if let Some(IntegerType::Signed(width)) = target.as_integer() => {
            let sign = i128::from(width.unsigned_max() >> 1) + 1;
            (-sign..sign).contains(&value).then_some(Value::Signed(value as i64))
        }
        (Input::Integer(value), _) if let Some(IntegerType::Unsigned(width)) = target.as_integer() => {
            (0..=i128::from(width.unsigned_max())).contains(&value).then_some(Value::Unsigned(value as u64))
        }
        (input, id) if target.is_floating() || id == Id::Bit => {
            let value = match (input, id) {
                (Input::Integer(value), Id::Bit) => Value::Unsigned(u64::try_from(value).ok()?),
                (Input::Literal(Value::Binary(bytes)), Id::Bit) => Value::Binary(bytes),
                (Input::Integer(value), _) => {
                    if let Ok(value) = i64::try_from(value) {
                        Value::Signed(value)
                    } else {
                        Value::Unsigned(u64::try_from(value).ok()?)
                    }
                }
                (Input::Literal(value @ (Value::Decimal(_) | Value::Float64(_))), _) if target.is_floating() => value,
                _ => return None,
            };
            let input = PhysicalExpr::constant(value);
            PhysicalExpr::try_new(Expr::assignment(input, &target, OverflowPolicy::Error)?)
                .ok()?.evaluate(&[]).ok()
        }
        (input, _) if let Some(target) = target.as_decimal() => {
            let exact = match input {
                Input::Integer(value) => Arc::new(Decimal::from_sql_text(value.to_string().as_bytes()).ok()?),
                Input::Literal(Value::Decimal(value)) => value,
                _ => return None,
            };
            let context = AssignmentContext { mode: AssignmentMode::Strict, warn_on_truncation: true };
            let assigned = assign_decimal(Some(&exact), target, context);
            if assigned.warning.is_some() {
                return None;
            }
            assigned.value.ok()?.map(|value| Value::Decimal(Arc::new(value)))
        }
        _ => None,
    }
}

/// Compile the stored body of a routine whose formal parameters and result type are registered.
/// Returns `None` for bodies outside the currently supported subset.
pub fn compile_routine(
    syntax: &Node,
    source: &[u8],
    parameters: &[Parameter<'_>],
    return_type: Option<LogicalType>,
    options: CompileOptions<'_>,
) -> Result<Option<CompiledBody>, CompileError> {
    // Whole-record CALL operands reference the host store. Other uses need composite expressions.
    if options.record_parameters.iter().any(|record| {
        record.name.is_empty() || !record.name.is_ascii()
            || routine_needs_record_access(syntax, record.name)
    }) {
        return Ok(None);
    }
    compile_body(syntax, source, parameters, &[], return_type, None, options)
}

/// Compile an anonymous body with protocol inputs bound by placeholder ordinal.
pub fn compile_anonymous(
    syntax: &Node,
    source: &[u8],
    positional_types: &[LogicalType],
    options: CompileOptions<'_>,
) -> Result<Option<CompiledBody>, CompileError> {
    compile_body(syntax, source, &[], positional_types, None, None, options)
}

/// Compile a trigger body with typed OLD and NEW fields provided by the catalog.
pub fn compile_trigger(
    syntax: &Node,
    source: &[u8],
    fields: &[TriggerField<'_>],
    row_start: Slot,
    options: CompileOptions<'_>,
) -> Result<Option<CompiledBody>, CompileError> {
    let Some(bindings) = TriggerBindings::bind(syntax, fields, row_start) else { return Ok(None) };
    compile_body(syntax, source, &[], &[], None, Some((row_start, bindings)), options)
}

fn compile_body(
    syntax: &Node,
    source: &[u8],
    parameters: &[Parameter<'_>],
    positional_types: &[LogicalType],
    return_type: Option<LogicalType>,
    trigger: Option<(Slot, TriggerBindings)>,
    options: CompileOptions<'_>,
) -> Result<Option<CompiledBody>, CompileError> {
    if matches!(
        syntax.kind(),
        NodeKind::CreateProcedure | NodeKind::CreateFunction
    ) {
        return Err(CompileError::NestedRoutineDefinition);
    }
    let root = syntax;
    if !matches!(
        root.kind(),
        NodeKind::PlBlock
            | NodeKind::PlReturn
            | NodeKind::PlDo
            | NodeKind::PlSql
            | NodeKind::PlSignal
            | NodeKind::PlResignal
            | NodeKind::VariableSet
            | NodeKind::PlCall
            | NodeKind::PlLabeledBlock
            | NodeKind::PlLabeledControl
            | NodeKind::PlLoop
            | NodeKind::PlRepeat
            | NodeKind::PlWhile
            | NodeKind::PlCase
            | NodeKind::PlStatements
    ) {
        return Ok(None);
    }
    let statement = if root.kind() == NodeKind::PlStatements {
        if options.package_scope.is_none() {
            return Ok(None);
        }
        Statement::decode_list(root, 1).map(|statements| Statement::Block {
            label: None,
            block: Block { declarations: Vec::new(), statements },
        })
    } else {
        Statement::decode(root, 0)
    };
    let Some(statement) = statement else {
        return Ok(None);
    };
    if trigger.is_none() && return_type.is_none()
        && matches!(&statement, Statement::Block { label: None, block }
        if block.declarations.is_empty() && block.statements.is_empty())
    {
        return Ok(None);
    }
    let unbound_package_functions = options.package_scope.filter(|_| trigger.is_none()).map_or_else(
        HashSet::new,
        |scope| parser::embedded_sql_references(syntax).into_iter()
            .filter(|reference| refers_to_package_function(reference.node, scope))
            .map(|reference| reference.node as *const Node)
            .collect(),
    );
    let (first_slot, trigger) = trigger.unwrap_or_else(|| (positional_types.len(), TriggerBindings::default()));
    let mut binder = Binder {
        scopes: vec![Scope::default()],
        slots: first_slot + trigger.fields.len(),
        instructions: Vec::new(),
        enum_sets: options.signature_enum_sets.to_vec(),
        options,
        return_type,
        source,
        sql_commands: Vec::new(),
        handlers: Vec::new(),
        active_handlers: Vec::new(),
        expanded_set_ranges: Vec::new(),
        warning_scopes: Vec::new(),
        handler_depth: 0,
        labels: Vec::new(),
        visible_label_start: 0,
        closed_labels: Vec::new(),
        first_use_error: None,
        positional_types,
        trigger,
        package_reads: HashMap::new(),
        references_package_state: false,
        references_session_state: false,
        has_deferred_error: false,
        unbound_package_functions,
    };
    // Resolve signature domains before local declarations can extend the table.
    for id in parameters.iter().map(|p| &p.logical_type)
        .chain(positional_types)
        .chain(binder.return_type.as_ref())
        .filter_map(LogicalType::as_enum_set)
    {
        id.resolve(options.signature_enum_sets).ok_or(CompileError::InvalidProgram)?;
    }
    let mut outputs = Vec::new();
    let mut record_parameters = options.record_parameters.iter().peekable();
    for parameter in parameters {
        while record_parameters.next_if(|record| record.position == binder.slots).is_some() {
            binder.slots += 1;
        }
        if parameter.name.is_empty() || !parameter.name.is_ascii() {
            return Ok(None);
        }
        let binding = binder.declare(parameter.name, parameter.logical_type.clone())?;
        if parameter.output {
            outputs.push(binding.slot);
        }
    }
    while record_parameters.next_if(|record| record.position == binder.slots).is_some() {
        binder.slots += 1;
    }
    if record_parameters.peek().is_some() {
        return Err(CompileError::InvalidProgram);
    }
    let bound = binder.bind_statements(vec![statement]);
    // Package functions can shadow SQL names. Only accept references that
    // reached the package-aware expression binder.
    if !binder.unbound_package_functions.is_empty() {
        return Ok(None);
    }
    match bound {
        Err(CompileError::Unsupported) => return Ok(None),
        result => result?,
    }
    let has_return = binder
        .instructions
        .iter()
        .any(|instruction| matches!(instruction, Instruction::Return(_)));
    let has_signal = binder.has_deferred_error || binder
        .instructions
        .iter()
        .any(|instruction| matches!(instruction, Instruction::SignalFromExpressions(_)));
    let handlers: Vec<_> = binder
        .handlers
        .into_iter()
        .flat_map(BoundHandler::into_handlers)
        .collect();
    let has_handlers = !handlers.is_empty();
    outputs.extend(binder.trigger.fields.iter().enumerate()
        .filter_map(|(index, field)| field.written.then_some(first_slot + index)));
    let program = Program::prepare(
        binder.instructions,
        outputs.clone(),
        binder.slots,
    )
    .and_then(|program| program.with_handlers(handlers))
    .and_then(|program| program.with_warning_scopes(binder.warning_scopes))
    .map_err(|_| CompileError::InvalidProgram)?;
    let cursor_slots = program.cursor_slots;
    Ok(Some(CompiledBody {
        program: binder.first_use_error.map_or(Ok(program), Err),
        outputs,
        has_return,
        has_handlers,
        has_signal,
        has_deferred_error: binder.has_deferred_error,
        references_package_state: binder.references_package_state,
        references_session_state: binder.references_session_state,
        sql_commands: binder.sql_commands,
        enum_sets: binder.enum_sets,
        cursor_slots,
        trigger_fields: binder.trigger.fields,
    }))
}
