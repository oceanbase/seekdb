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
    Completion, Event, Fault, FrameId, Instruction, Program, RequestId, Return, Runtime, SqlReply,
};
use sql_scalar::{
    BinaryOp, BitType, BitwiseOp, CalendarDate, CalendarDateTime, CaseSelector, CollationCoercibility,
    Comparison, DecimalDisplay, DecimalOp, DecimalType, DivisionByZero, EnumSetId, EnumSetInner, EnumSetKind, EnumSetType,
    FloatingDeclarationError, FloatingOperation, FloatingType, FloatingWidth, FractionalSecondsMode,
    FractionalSecondsPrecision, IntegerOperation, IntegerType, IntegerWidth, Node, OverflowPolicy,
    SqlCollation, Temporal, TemporalType,
    SqlType, TextCollation, LobKind, TextLobType, TextType, Truth, Value, BinaryStringType, CharacterType,
};
use std::sync::Arc;

#[cxx::bridge(namespace = "oceanbase::pl::runtime")]
mod ffi {
    unsafe extern "C++" {
        include!("rust/sql_parser.h");
        include!("rust/sql/pl-runtime/include/pl_runtime_procedures.h");
        include!("rust/sql/pl-runtime/include/pl_runtime_system_variables.h");
        include!("rust/sql/pl-runtime/include/pl_runtime_time_zone.h");
        #[namespace = "oceanbase::sql::peg"]
        #[cxx_name = "Node"]
        type SyntaxNode = sql_parser::Node;
        #[namespace = "oceanbase::common"]
        type ObTimeZoneInfo;
        #[namespace = "oceanbase::pl"]
        type NativeSqlPrepareContext;
        #[namespace = "oceanbase::pl"]
        type ObPLBlockNS;
        fn lookup_procedure(context: &NativeSqlPrepareContext, call: &SyntaxNode) -> ProcedureSignatures;
        fn package_name_exists(context: &NativeSqlPrepareContext, name: &[u8]) -> bool;
        fn lookup_package_variable(context: &NativeSqlPrepareContext, name: &[u8]) -> PackageVariable;
        fn lookup_package_cursor(context: &NativeSqlPrepareContext, name: &[u8]) -> PackageCursor;
        fn package_cursor_declared(scope: &ObPLBlockNS, name: &[u8]) -> bool;
        fn overload_cast_supported(source: &RoutineType, target: &RoutineType, source_decimal_int: bool) -> bool;
        fn session_argument_type(context: &NativeSqlPrepareContext, name: &[u8], scope: VariableArgumentScope) -> SqlArgumentType;
        fn sql_argument_type(context: &NativeSqlPrepareContext, sql: &[u8], inputs: &[RoutineType], operand: SqlOperandContext) -> SqlArgumentType;
        fn record_types_compatible(context: &NativeSqlPrepareContext, source: u64, target: u64) -> bool;
        fn local_enum_set(context: &NativeSqlPrepareContext, syntax: &SyntaxNode, name: &[u8]) -> EnumSetDefinition;
        fn system_variable_exists(name: &[u8]) -> bool;
        fn time_zone_offset(zone: &ObTimeZoneInfo, seconds: i64, from_utc: bool, offset: &mut i32) -> TimeZoneLookup;
    }

    #[repr(u8)]
    enum TimeZoneLookup {
        Found,
        InvalidLocalTime,
        Unavailable,
    }

    struct BodyOptions {
        strict: bool,
        no_unsigned_subtraction: bool,
        division_by_zero_is_error: bool,
        div_precision_increment: i64,
        invalid_signal_item_code: i32,
        inactive_resignal: ConditionSpec,
        inactive_stacked_diagnostics: ConditionSpec,
        connection_collation: ScalarKind,
        pad_char_to_full_length: bool,
        truncate_fractional_seconds: bool,
        calendar_dates: bool,
        convert_real_type_to_decimal: bool,
        in_trigger: bool,
        anonymous: bool,
        trigger_row_start: usize,
        in_package: bool,
    }

    struct RoutineParameter {
        name: Vec<u8>,
        ty: RoutineValueType,
        output: bool,
        record_table_id: u64,
    }

    struct RoutineValueType {
        scalar: RoutineType,
        enum_set: EnumSetDefinition,
    }

    enum TriggerRow {
        Old,
        New,
    }

    struct TriggerField {
        row: TriggerRow,
        name: Vec<u8>,
        ty: RoutineType,
        writable: bool,
    }

    struct BoundTriggerField {
        field: usize,
        written: bool,
    }

    enum BodyStatus {
        Unsupported,
        Compiled,
        PrecisionTooLarge,
        ScaleTooLarge,
        ScaleExceedsPrecision,
        DisplayWidthTooLarge,
        InvalidFloatingPrecision,
        FloatingScaleTooLarge,
        TemporalPrecisionTooLarge,
        StringWidthTooLarge,
        InvalidIntegerParameter,
        DuplicateVariable,
        LabelMismatch,
        DuplicateLabel,
        UnknownTarget,
        UnknownSource,
        UnknownSystemVariable,
        AmbiguousPackageCall,
        PositionalAfterNamed,
        RestrictedAutocommit,
        ReturnOutsideFunction,
        NestedRoutineDefinition,
        DuplicateCondition,
        DuplicateCursor,
        UnknownCursor,
        UnknownCondition,
        DuplicateHandler,
        InvalidSignalCondition,
        DuplicateSignalItem,
        BadSqlState,
        DeclarationAfterHandler,
        InvalidProgram,
    }

    enum RoutineTypeKind {
        Absent,
        Signed,
        Unsigned,
        Decimal,
        Varchar,
        Varbinary,
        Char,
        Binary,
        Float,
        Double,
        UnsignedFloat,
        UnsignedDouble,
        Bit,
        Date,
        CalendarDate,
        DateTime,
        CalendarDateTime,
        Time,
        Timestamp,
        Year,
        TinyLob,
        RegularLob,
        MediumLob,
        LongLob,
        Json,
        Geometry,
        EnumSetParameter,
        EnumInner,
        SetInner,
    }

    struct RoutineType {
        kind: RoutineTypeKind,
        width: u8,
        precision: u8,
        scale: u8,
        max_length: u32,
        text_collation: ScalarKind,
    }

    enum ParameterDefaultKind {
        Unsupported,
        Constant,
        SqlExpression,
        VariableExpression,
        StoredFunctionExpression,
    }

    struct CompiledParameterDefault {
        kind: ParameterDefaultKind,
        value: Scalar,
        stored_function_count: usize,
        reads_variables: bool,
    }

    struct SqlArgumentType {
        scalar: RoutineType,
        host_only: bool,
        case_text_level: u8,
        decimal_int: bool,
    }

    #[repr(u8)]
    enum SqlOperandContext {
        Query,
        CallExpression,
        StoredFunction,
        CaseValue,
        ScalarFunction,
    }

    enum SettingScope {
        None,
        User,
        Session,
        Global,
    }

    struct VariableSetting {
        scope: SettingScope,
        name: Vec<u8>,
        is_default: bool,
        decimal_arithmetic: bool,
    }

    enum CallState {
        None,
        Resolved,
        Missing,
        WrongArity,
    }

    enum ProcedureMode {
        In,
        Out,
        InOut,
    }

    enum ParameterDefault {
        None,
        Exact,
        RequiresCast,
    }

    struct ProcedureParameter {
        name: Vec<u8>,
        mode: ProcedureMode,
        ty: RoutineType,
        default_argument: ParameterDefault,
        accepts_old_record: bool,
        accepts_new_record: bool,
        record_table_id: u64,
    }

    enum CallTarget {
        Standalone,
        CurrentPackage,
        CatalogPackage,
    }

    struct ProcedureSignatures {
        state: CallState,
        candidates: Vec<ProcedureSignature>,
    }

    struct ProcedureSignature {
        name: Vec<u8>,
        id: u64,
        version: i64,
        package_id: u64,
        target: CallTarget,
        parameters: Vec<ProcedureParameter>,
    }

    struct ProcedureCall {
        state: CallState,
        id: u64,
        version: i64,
        package_id: u64,
        target: CallTarget,
        output_arguments: Vec<OutputArgument>,
        variable_arguments: Vec<VariableArgument>,
        expression_arguments: Vec<ExpressionArgument>,
        package_arguments: Vec<PackageArgument>,
        record_arguments: Vec<RecordArgument>,
        host_defaults: Vec<usize>,
    }

    struct RecordArgument {
        index: usize,
        parameter: usize,
    }

    struct PackageArgument {
        index: usize,
        slot: usize,
        in_body: bool,
    }

    struct OutputArgument {
        index: usize,
        trigger_field: usize,
        integer_source: RoutineType,
        checked_integer_width: u8,
    }

    struct ExpressionArgument {
        index: usize,
        sql: Vec<u8>,
        input_count: usize,
        is_query: bool,
        offset: usize,
    }

    enum VariableArgumentScope {
        User,
        DefaultSystem,
        SessionSystem,
        GlobalSystem,
    }

    struct VariableArgument {
        index: usize,
        name: Vec<u8>,
        scope: VariableArgumentScope,
        write_back: bool,
    }

    struct PackageVariable {
        slot: usize,
        in_body: bool,
        writable: bool,
        decimal_int: bool,
        ty: RoutineType,
    }

    enum PackageAccess {
        None,
        Read,
        Write,
    }

    enum CursorScope {
        Local,
        Specification,
        Body,
        Unsupported,
    }

    struct PackageCursor {
        scope: CursorScope,
        index: usize,
    }

    enum PackageCursorDeclarationStatus {
        Invalid,
        NameTooLong,
        Duplicate,
        Bound,
    }

    struct PackageCursorDeclaration<'a> {
        status: PackageCursorDeclarationStatus,
        name: &'a [u8],
        query: &'a SyntaxNode,
    }

    struct BoundSql {
        op: StatementOp,
        assignment_to_trigger_field: bool,
        cursor: usize,
        cursor_scope: CursorScope,
        route_position: usize,
        route_sql: Vec<u8>,
        source_offset: usize,
        query_mode: ScalarQueryMode,
        case_host_results: [usize; 2],
        case_text_levels: [u8; 2],
        signal_value: SignalValueKind,
        sql: Vec<u8>,
        inputs: Vec<RoutineType>,
        outputs: Vec<RoutineType>,
        enum_outputs: Vec<EnumSetOutput>,
        user_outputs: Vec<UserVariableOutput>,
        diagnostic_slots: Vec<usize>,
        stacked_diagnostics: bool,
        setting: VariableSetting,
        procedure: ProcedureCall,
        package_access: PackageAccess,
        package_slot: usize,
        package_body: bool,
    }

    enum SignalValueKind {
        None,
        ErrorNumber,
        MessageText,
    }

    struct UserVariableOutput {
        column: usize,
        name: Vec<u8>,
    }

    enum ScalarQueryMode {
        Declared,
        Predicate,
        CaseSelector,
        CaseOperand,
    }

    enum FirstUseError {
        None,
        UnsupportedStatement,
    }

    struct BodyCompilation {
        status: BodyStatus,
        first_use_error: FirstUseError,
        error_offset: usize,
        name: Vec<u8>,
        precision: u64,
        scale: u64,
        program: Box<PreparedRoutine>,
        outputs: Vec<usize>,
        has_return: bool,
        has_handlers: bool,
        has_signal: bool,
        has_deferred_error: bool,
        references_package_state: bool,
        references_session_state: bool,
        sql_commands: Vec<BoundSql>,
        cursor_slots: usize,
        trigger_fields: Vec<BoundTriggerField>,
    }

    enum ScalarKind {
        Null,
        Signed,
        Unsigned,
        Bit,
        Float32,
        Float64,
        Date,
        DateTime,
        CalendarDate,
        CalendarDateTime,
        Timestamp,
        Time,
        Year,
        Binary,
        Decimal,
        Utf8mb4Bin,
        Utf8mb4GeneralCi,
        Utf8mb4UnicodeCi,
        OtherCollationText,
        Json,
        Geometry,
        Enum,
        Set,
        EnumInner,
        SetInner,
    }

    #[derive(Default)]
    struct CalendarFields {
        year: u16,
        month: u8,
        day: u8,
        hour: u8,
        minute: u8,
        second: u8,
        microsecond: u32,
    }

    struct Scalar {
        kind: ScalarKind,
        signed_value: i64,
        unsigned_value: u64,
        float_value: f64,
        zero_date: bool,
        calendar: CalendarFields,
        bytes: Vec<u8>,
        decimal_display_scale: i16,
        has_decimal_display_scale: bool,
        text_collation_id: u16,
        text_coercibility: u8,
    }

    struct EnumSetLabel {
        bytes: Vec<u8>,
    }

    struct EnumSetDefinition {
        kind: ScalarKind,
        collation: ScalarKind,
        labels: Vec<EnumSetLabel>,
    }

    struct EnumSetOutput {
        column: usize,
        definition: EnumSetDefinition,
    }

    enum ExpressionOp {
        Input,
        Constant,
        AddSigned,
        SubSigned,
        MulSigned,
        DivSigned,
        ModSigned,
        AddUnsigned,
        SubUnsigned,
        MulUnsigned,
        DivUnsigned,
        ModUnsigned,
        AddFloating,
        SubFloating,
        MulFloating,
        DivFloating,
        AddDecimal,
        SubDecimal,
        MulDecimal,
        BitAnd,
        BitOr,
        BitXor,
        BitLeftShift,
        BitRightShift,
        InvertBits,
        NegateInteger,
        Eq,
        Ne,
        Lt,
        Le,
        Gt,
        Ge,
        NullSafeEq,
        And,
        Or,
        Xor,
        Not,
        Truth,
        IsNull,
        IsNotNull,
        IsTrue,
        IsFalse,
        IsNotTrue,
        IsNotFalse,
        Between,
        NotBetween,
        In,
        NotIn,
        CastSigned,
        CastUnsigned,
        TryInteger,
        ReinterpretSigned,
        ReinterpretUnsigned,
        AssignDecimal,
        FirstNonNull,
        ByteLength,
        CharacterLength,
        ToDouble,
        ToFloat,
        Sqrt,
        Substring,
        Concat,
        ToUtf8Text,
        SearchedCase,
        SimpleCase,
        CastEnumSet,
        EnumSetToText,
        EnumSetToInner,
    }

    struct ExpressionSpec {
        op: ExpressionOp,
        value: Scalar,
        input: usize,
        operands: Vec<usize>,
        integer_width: u8,
        precision: u8,
        scale: u8,
        strict: bool,
        text_kind: ScalarKind,
        text_coercibility: u8,
        max_bytes: usize,
        case_collation: ScalarKind,
        enum_kind: ScalarKind,
        enum_collation: ScalarKind,
        enum_labels: Vec<EnumSetLabel>,
    }

    enum StatementOp {
        Assign,
        Evaluate,
        Branch,
        Jump,
        ClearDiagnostics,
        ApplyDeferredWarnings,
        Sql,
        SetUserVariableFromQuery,
        SetVariableFromScalar,
        SetSystemVariableFromQuery,
        ScalarQuery,
        ScopedScalar,
        FunctionScalar,
        CaseCompare,
        CachedSessionRead,
        CursorOpen,
        CursorFetch,
        CursorClose,
        Return,
        ReturnVoid,
        EndHandler,
        Raise,
        Signal,
        Resignal,
        ConvertAssignment,
    }

    struct StatementSpec {
        op: StatementOp,
        expression: usize,
        destination: usize,
        sql: u32,
        cursor: usize,
        warning_scope_start: usize,
        warning_boundary: usize,
        bindings: Vec<usize>,
        outputs: Vec<usize>,
    }

    enum StepKind {
        Invalid,
        CheckStatus,
        ClearDiagnostics,
        WarningConsumed,
        HandlerBoundary,
        HandlerExited,
        Sql,
        OrderedCall,
        CallArgument,
        FellThrough,
        ReturnVoid,
        ReturnValue,
        Overflow,
        ValueOutOfRange,
        NumericOverflow,
        StringTooLong,
        ValueTooLong,
        DataTruncated,
        ArithmeticOutOfRange,
        CursorAlreadyOpen,
        CursorNotOpen,
        DivisionByZero,
        InvalidTemporal,
        UnexpectedTimeZoneTransition,
        SqlError,
        CaseNotFound,
        SignalError,
        Warning,
        Cancelled,
    }

    struct StepResult {
        kind: StepKind,
        returned: Scalar,
        values: Vec<Scalar>,
        command: u32,
        ordinal: u64,
        error_code: i32,
        restore_diagnostics: bool,
        consume_warning: bool,
        condition: ConditionSpec,
        overflow_type: Vec<u8>,
        overflow_expression: Vec<u8>,
    }

    struct SqlFailure {
        leave_outputs_unchanged: bool,
        condition: ConditionSpec,
    }

    struct WarningWindow {
        first: u32,
        total: u32,
        reset: bool,
    }

    enum ConditionSeverity {
        Error,
        Warning,
        Note,
    }

    #[derive(Clone)]
    struct ConditionSpec {
        error_code: i32,
        mysql_errno: u32,
        diagnostic_code: i32,
        has_diagnostic_code: bool,
        sqlstate: [u8; 5],
        message: Vec<u8>,
        severity: ConditionSeverity,
        internal: bool,
    }

    struct StackedDiagnostics {
        condition: ConditionSpec,
        count: u32,
    }

    enum FilterKind {
        ErrorNumber,
        SqlState,
        Exception,
        Warning,
        NotFound,
        Others,
    }

    struct HandlerFilter {
        kind: FilterKind,
        number: u32,
        state: [u8; 5],
    }

    struct HandlerSpec {
        start: usize,
        end: usize,
        depth: usize,
        entry: usize,
        body_end: usize,
        resume: usize,
        filters: Vec<HandlerFilter>,
    }

    struct SignalSpec {
        sqlstate: [u8; 5],
        has_sqlstate: bool,
        errno_expression: usize,
        message_expression: usize,
        invalid_item_code: i32,
    }

    extern "Rust" {
        type PreparedRoutine;
        type Runtime;

        fn signed_call_output_fits(width: u8, target_signed: bool, value: i64) -> bool;
        fn unsigned_call_output_fits(width: u8, target_signed: bool, value: u64) -> bool;

        fn compile_body(
            syntax: &SyntaxNode,
            source: &[u8],
            parameters: &[RoutineParameter],
            trigger_fields: &[TriggerField],
            result_type: &RoutineValueType,
            options: BodyOptions,
            context: &NativeSqlPrepareContext,
        ) -> BodyCompilation;
        // C++ consumes the borrowed syntax and name while the parsed statement is live.
        unsafe fn bind_package_cursor_declaration<'a>(
            syntax: &'a SyntaxNode, scope: &ObPLBlockNS, max_name_bytes: usize,
        )
            -> PackageCursorDeclaration<'a>;
        fn compile_parameter_default(
            syntax: &SyntaxNode,
            target: &RoutineValueType,
            source_collation: ScalarKind,
            context: &NativeSqlPrepareContext,
        ) -> CompiledParameterDefault;
        fn equivalent_parameter_defaults(
            left: &SyntaxNode,
            right: &SyntaxNode,
            target: &RoutineValueType,
            source_collation: ScalarKind,
        ) -> bool;
        fn prepare(
            expressions: &[ExpressionSpec],
            statements: &[StatementSpec],
            outputs: &[usize],
            slots: usize,
            handlers: &[HandlerSpec],
            signals: &[SignalSpec],
            raised_conditions: &[ConditionSpec],
        ) -> Box<PreparedRoutine>;
        fn is_valid(self: &PreparedRoutine) -> bool;

        fn new_runtime() -> Box<Runtime>;
        fn admit_call(runtime: &mut Runtime, package: u64, routine: u64, allowed_reentries: usize) -> bool;
        fn release_call(runtime: &mut Runtime, package: u64, routine: u64) -> bool;
        fn enter(
            runtime: &mut Runtime,
            routine: &PreparedRoutine,
            arguments: Vec<Scalar>,
            row_start: usize,
            row_fields: Vec<Scalar>,
        ) -> u64;
        fn step(runtime: &mut Runtime, frame: u64, budget: usize, statement_timestamp: i64) -> StepResult;
        fn step_with_time_zone(
            runtime: &mut Runtime, frame: u64, budget: usize, statement_timestamp: i64, zone: &ObTimeZoneInfo,
        ) -> StepResult;
        fn evaluate_call_argument(
            runtime: &mut Runtime, frame: u64, ordinal: u64, index: usize, statement_timestamp: i64,
        ) -> StepResult;
        fn evaluate_call_argument_with_time_zone(
            runtime: &mut Runtime, frame: u64, ordinal: u64, index: usize, statement_timestamp: i64,
            zone: &ObTimeZoneInfo,
        ) -> StepResult;
        fn capture_handler_warning_count(runtime: &mut Runtime, frame: u64, count: u32) -> StackedDiagnostics;
        fn stacked_diagnostics(runtime: &Runtime, frame: u64, ordinal: u64) -> StackedDiagnostics;
        fn resume(
            runtime: &mut Runtime,
            frame: u64,
            ordinal: u64,
            outputs: Vec<Scalar>,
            failure: SqlFailure,
            diagnostics: Vec<ConditionSpec>,
            warning_window: WarningWindow,
        ) -> StepResult;
        fn prune_warnings(runtime: &mut Runtime, frame: u64, warning_window: WarningWindow);
        fn cancel(runtime: &mut Runtime, frame: u64) -> StepResult;
    }
}

fn bind_package_cursor_declaration<'a>(
    syntax: &'a sql_parser::Node,
    scope: &ffi::ObPLBlockNS,
    max_name_bytes: usize,
) -> ffi::PackageCursorDeclaration<'a> {
    use crate::compiler::PackageCursorDeclaration as Declaration;
    use ffi::PackageCursorDeclarationStatus as Status;

    let (status, name, query) = match crate::compiler::bind_package_cursor_declaration(
        syntax, max_name_bytes, |name| ffi::package_cursor_declared(scope, name),
    ) {
        Declaration::Invalid => (Status::Invalid, &[][..], syntax),
        Declaration::NameTooLong(name) => (Status::NameTooLong, name, syntax),
        Declaration::Duplicate(name) => (Status::Duplicate, name, syntax),
        Declaration::Bound { name, query } => (Status::Bound, name, query),
    };
    ffi::PackageCursorDeclaration { status, name, query }
}

impl ffi::Scalar {
    fn to_native(&self) -> Option<Value> {
        Some(match self.kind {
            ffi::ScalarKind::Null => Value::Null,
            ffi::ScalarKind::Signed => Value::Signed(self.signed_value),
            ffi::ScalarKind::Unsigned => Value::Unsigned(self.unsigned_value),
            ffi::ScalarKind::Bit => Value::Bit(self.unsigned_value),
            ffi::ScalarKind::Float32 => Value::Float32(self.float_value as f32),
            ffi::ScalarKind::Float64 => Value::Float64(self.float_value),
            ffi::ScalarKind::Date => Value::Temporal(Temporal::Date(if self.zero_date {
                None
            } else {
                Some(i32::try_from(self.signed_value).ok()?)
            })),
            ffi::ScalarKind::DateTime => {
                Value::Temporal(Temporal::DateTime((!self.zero_date).then_some(self.signed_value)))
            }
            ffi::ScalarKind::CalendarDate => Value::Temporal(Temporal::CalendarDate(self.calendar.date())),
            ffi::ScalarKind::CalendarDateTime => Value::Temporal(Temporal::CalendarDateTime(CalendarDateTime {
                date: self.calendar.date(),
                hour: self.calendar.hour,
                minute: self.calendar.minute,
                second: self.calendar.second,
                microsecond: self.calendar.microsecond,
            })),
            ffi::ScalarKind::Timestamp => {
                Value::Temporal(Temporal::Timestamp((!self.zero_date).then_some(self.signed_value)))
            }
            ffi::ScalarKind::Time => Value::Temporal(Temporal::Time(self.signed_value)),
            ffi::ScalarKind::Year => Value::Temporal(Temporal::Year(u16::try_from(self.signed_value).ok()?)),
            ffi::ScalarKind::Binary => Value::Binary(Arc::from(self.bytes.as_slice())),
            ffi::ScalarKind::Json => Value::Json(Arc::from(self.bytes.as_slice())),
            ffi::ScalarKind::Geometry => Value::Geometry(Arc::from(self.bytes.as_slice())),
            ffi::ScalarKind::Enum => Value::Enum(u16::try_from(self.unsigned_value).ok()?),
            ffi::ScalarKind::Set => Value::Set(self.unsigned_value),
            kind @ (ffi::ScalarKind::EnumInner | ffi::ScalarKind::SetInner) => {
                Value::EnumSetInner(Arc::new(EnumSetInner {
                    kind: if kind == ffi::ScalarKind::EnumInner { EnumSetKind::Enum } else { EnumSetKind::Set },
                    numeric: self.unsigned_value,
                    label: Arc::from(self.bytes.as_slice()),
                }))
            }
            ffi::ScalarKind::Utf8mb4Bin
            | ffi::ScalarKind::Utf8mb4GeneralCi
            | ffi::ScalarKind::Utf8mb4UnicodeCi
            | ffi::ScalarKind::OtherCollationText => Value::Text(
                Arc::from(self.bytes.as_slice()),
                TextType {
                    collation: native_collation(self.kind)
                        .map_or(SqlCollation::Other(self.text_collation_id), SqlCollation::Native),
                    coercibility: CollationCoercibility::try_from(self.text_coercibility).ok()?,
                },
            ),
            ffi::ScalarKind::Decimal => {
                let display = if self.has_decimal_display_scale {
                    u8::try_from(self.decimal_display_scale)
                        .map_or(DecimalDisplay::UnknownScale, DecimalDisplay::FixedScale)
                } else {
                    DecimalDisplay::Inferred
                };
                Value::Decimal(Arc::new(sql_scalar::Decimal::from_sql_text(&self.bytes).ok()?.with_display(display)))
            }
            _ => return None,
        })
    }
}

impl ffi::CalendarFields {
    fn date(&self) -> CalendarDate {
        CalendarDate { year: self.year, month: self.month, day: self.day }
    }

    fn set_date(&mut self, date: CalendarDate) {
        self.year = date.year;
        self.month = date.month;
        self.day = date.day;
    }
}

impl From<Value> for ffi::Scalar {
    fn from(value: Value) -> Self {
        let mut scalar = Self {
            kind: ffi::ScalarKind::Null,
            signed_value: 0,
            unsigned_value: 0,
            float_value: 0.0,
            zero_date: false,
            calendar: ffi::CalendarFields::default(),
            bytes: Vec::new(),
            decimal_display_scale: -1,
            has_decimal_display_scale: false,
            text_collation_id: 0,
            text_coercibility: 0,
        };
        match value {
            Value::Null => {}
            Value::Signed(value) => {
                scalar.kind = ffi::ScalarKind::Signed;
                scalar.signed_value = value;
            }
            Value::Unsigned(value) => {
                scalar.kind = ffi::ScalarKind::Unsigned;
                scalar.unsigned_value = value;
            }
            Value::Bit(value) => {
                scalar.kind = ffi::ScalarKind::Bit;
                scalar.unsigned_value = value;
            }
            Value::Float32(value) => {
                scalar.kind = ffi::ScalarKind::Float32;
                scalar.float_value = f64::from(value);
            }
            Value::Float64(value) => {
                scalar.kind = ffi::ScalarKind::Float64;
                scalar.float_value = value;
            }
            Value::Temporal(value) => {
                let (kind, raw) = match value {
                    Temporal::Date(days) => (ffi::ScalarKind::Date, days.map(i64::from)),
                    Temporal::DateTime(micros) => (ffi::ScalarKind::DateTime, micros),
                    Temporal::CalendarDate(date) => {
                        scalar.calendar.set_date(date);
                        (ffi::ScalarKind::CalendarDate, Some(0))
                    }
                    Temporal::CalendarDateTime(datetime) => {
                        scalar.calendar.set_date(datetime.date);
                        scalar.calendar.hour = datetime.hour;
                        scalar.calendar.minute = datetime.minute;
                        scalar.calendar.second = datetime.second;
                        scalar.calendar.microsecond = datetime.microsecond;
                        (ffi::ScalarKind::CalendarDateTime, Some(0))
                    }
                    Temporal::Timestamp(micros) => (ffi::ScalarKind::Timestamp, micros),
                    Temporal::Time(micros) => (ffi::ScalarKind::Time, Some(micros)),
                    Temporal::Year(year) => (ffi::ScalarKind::Year, Some(i64::from(year))),
                };
                scalar.kind = kind;
                scalar.zero_date = raw.is_none();
                scalar.signed_value = raw.unwrap_or(0);
            }
            Value::Binary(value) => {
                scalar.kind = ffi::ScalarKind::Binary;
                scalar.bytes = value.to_vec();
            }
            Value::Json(value) => {
                scalar.kind = ffi::ScalarKind::Json;
                scalar.bytes = value.to_vec();
            }
            Value::Geometry(value) => {
                scalar.kind = ffi::ScalarKind::Geometry;
                scalar.bytes = value.to_vec();
            }
            Value::Enum(value) => {
                scalar.kind = ffi::ScalarKind::Enum;
                scalar.unsigned_value = u64::from(value);
            }
            Value::Set(value) => {
                scalar.kind = ffi::ScalarKind::Set;
                scalar.unsigned_value = value;
            }
            Value::EnumSetInner(value) => {
                scalar.kind = match value.kind {
                    EnumSetKind::Enum => ffi::ScalarKind::EnumInner,
                    EnumSetKind::Set => ffi::ScalarKind::SetInner,
                };
                scalar.unsigned_value = value.numeric;
                scalar.bytes = value.label.to_vec();
            }
            Value::Text(value, ty) => {
                scalar.kind = match ty.collation {
                    SqlCollation::Native(TextCollation::Utf8mb4Bin) => ffi::ScalarKind::Utf8mb4Bin,
                    SqlCollation::Native(TextCollation::Utf8mb4GeneralCi) => ffi::ScalarKind::Utf8mb4GeneralCi,
                    SqlCollation::Native(TextCollation::Utf8mb4UnicodeCi) => ffi::ScalarKind::Utf8mb4UnicodeCi,
                    SqlCollation::Other(id) => {
                        scalar.text_collation_id = id;
                        ffi::ScalarKind::OtherCollationText
                    }
                };
                scalar.bytes = value.to_vec();
                scalar.text_coercibility = ty.coercibility as u8;
            }
            Value::Decimal(value) => {
                scalar.kind = ffi::ScalarKind::Decimal;
                scalar.has_decimal_display_scale = value.display() != DecimalDisplay::Inferred;
                if let DecimalDisplay::FixedScale(scale) = value.display() {
                    scalar.decimal_display_scale = i16::from(scale);
                }
                scalar.bytes = value.to_sql_text().into_bytes();
            }
        }
        scalar
    }
}

fn native_collation(kind: ffi::ScalarKind) -> Option<TextCollation> {
    match kind {
        ffi::ScalarKind::Utf8mb4Bin => Some(TextCollation::Utf8mb4Bin),
        ffi::ScalarKind::Utf8mb4GeneralCi => Some(TextCollation::Utf8mb4GeneralCi),
        ffi::ScalarKind::Utf8mb4UnicodeCi => Some(TextCollation::Utf8mb4UnicodeCi),
        _ => None,
    }
}

fn decode_enum_set_definition(definition: &ffi::EnumSetDefinition) -> Option<EnumSetType> {
    let kind = match definition.kind {
        ffi::ScalarKind::Enum => EnumSetKind::Enum,
        ffi::ScalarKind::Set => EnumSetKind::Set,
        _ => return None,
    };
    let labels = definition.labels.iter().map(|label| Arc::from(label.bytes.as_slice())).collect();
    EnumSetType::new(kind, labels, native_collation(definition.collation)?)
}

fn decode_routine_value_type(
    ty: &ffi::RoutineValueType,
    calendar_dates: bool,
    enum_sets: &mut Vec<EnumSetType>,
) -> Option<SqlType> {
    if ty.enum_set.kind == ffi::ScalarKind::Null {
        return decode_routine_type(&ty.scalar, calendar_dates);
    }
    let definition = decode_enum_set_definition(&ty.enum_set)?;
    let id = EnumSetId(enum_sets.len());
    enum_sets.push(definition);
    Some(SqlType::EnumSet(id))
}

fn expression(spec: &ffi::ExpressionSpec, slots: usize) -> Option<Node> {
    use ffi::ExpressionOp as Op;
    let operands = spec.operands.as_slice();
    let binary = |op| {
        let [left, right] = *operands else {
            return None;
        };
        Some(Node::Binary(op, left, right))
    };
    let unary = |node: fn(usize) -> Node| {
        let [child] = *operands else { return None };
        Some(node(child))
    };
    let text_type = || {
        Some(TextType {
            collation: SqlCollation::Native(native_collation(spec.text_kind)?),
            coercibility: CollationCoercibility::try_from(spec.text_coercibility).ok()?,
        })
    };
    let compare = |operator| {
        binary(native_collation(spec.text_kind).map_or(
            BinaryOp::Compare(operator),
            |collation| BinaryOp::CompareText(operator, collation),
        ))
    };
    let overflow = if spec.strict { OverflowPolicy::Error } else { OverflowPolicy::Clamp };
    let division = if spec.strict { DivisionByZero::Error } else { DivisionByZero::Null };
    match spec.op {
        Op::Input if spec.input < slots && operands.is_empty() => Some(Node::Input(spec.input)),
        Op::Constant if operands.is_empty() => Some(Node::Constant(spec.value.to_native()?)),
        Op::AddSigned => binary(BinaryOp::AddSigned),
        Op::SubSigned => binary(BinaryOp::SubSigned),
        Op::MulSigned => binary(BinaryOp::MulSigned),
        Op::DivSigned => binary(BinaryOp::DivSigned(division)),
        Op::ModSigned => binary(BinaryOp::ModSigned(division)),
        Op::AddUnsigned | Op::SubUnsigned | Op::MulUnsigned | Op::DivUnsigned | Op::ModUnsigned => {
            let operation = match spec.op {
                Op::AddUnsigned => IntegerOperation::Add,
                Op::SubUnsigned => IntegerOperation::Sub,
                Op::MulUnsigned => IntegerOperation::Mul,
                Op::DivUnsigned => IntegerOperation::Div,
                _ => IntegerOperation::Mod,
            };
            binary(BinaryOp::Unsigned(operation, division))
        }
        Op::AddDecimal | Op::SubDecimal | Op::MulDecimal => {
            let operation = match spec.op {
                Op::AddDecimal => DecimalOp::Add,
                Op::SubDecimal => DecimalOp::Sub,
                _ => DecimalOp::Mul,
            };
            binary(BinaryOp::Decimal(operation, DecimalType::new(spec.precision, spec.scale).ok()?))
        }
        Op::AddFloating | Op::SubFloating | Op::MulFloating | Op::DivFloating => {
            let operation = match spec.op {
                Op::AddFloating => FloatingOperation::Add,
                Op::SubFloating => FloatingOperation::Sub,
                Op::MulFloating => FloatingOperation::Mul,
                _ => FloatingOperation::Div,
            };
            binary(BinaryOp::Floating(operation, division))
        }
        Op::BitAnd => binary(BinaryOp::Bitwise(BitwiseOp::And)),
        Op::BitOr => binary(BinaryOp::Bitwise(BitwiseOp::Or)),
        Op::BitXor => binary(BinaryOp::Bitwise(BitwiseOp::Xor)),
        Op::BitLeftShift => binary(BinaryOp::Bitwise(BitwiseOp::LeftShift)),
        Op::BitRightShift => binary(BinaryOp::Bitwise(BitwiseOp::RightShift)),
        Op::InvertBits => unary(Node::InvertBits),
        Op::NegateInteger => unary(Node::NegateInteger),
        Op::TryInteger => unary(Node::TryInteger),
        Op::Eq => compare(Comparison::Eq),
        Op::Ne => compare(Comparison::Ne),
        Op::Lt => compare(Comparison::Lt),
        Op::Le => compare(Comparison::Le),
        Op::Gt => compare(Comparison::Gt),
        Op::Ge => compare(Comparison::Ge),
        Op::NullSafeEq => compare(Comparison::NullSafeEq),
        Op::And => Some(Node::And(operands.to_vec())),
        Op::Or => Some(Node::Or(operands.to_vec())),
        Op::Xor if operands.len() >= 2 => Some(Node::Xor(operands.to_vec())),
        Op::Not => unary(Node::Not),
        Op::Truth => unary(Node::Truth),
        Op::IsNull => unary(Node::IsNull),
        Op::IsNotNull => unary(Node::IsNotNull),
        Op::IsTrue | Op::IsFalse | Op::IsNotTrue | Op::IsNotFalse => {
            let [input] = *operands else { return None };
            Some(Node::IsTruth {
                input,
                expected: Truth::from(matches!(spec.op, Op::IsTrue | Op::IsNotTrue)),
                negated: matches!(spec.op, Op::IsNotTrue | Op::IsNotFalse),
            })
        }
        Op::Between | Op::NotBetween => {
            let [input, lower, upper] = *operands else { return None };
            Some(Node::Between {
                input,
                lower,
                upper,
                collation: native_collation(spec.text_kind),
                fixed_scales: [None; 2],
                negated: spec.op == Op::NotBetween,
            })
        }
        Op::In | Op::NotIn if operands.len() >= 2 => {
            let (input, members) = operands.split_first()?;
            Some(Node::In {
                input: *input,
                members: members.to_vec(),
                collation: native_collation(spec.text_kind),
                fixed_scales: Vec::new(),
                negated: spec.op == Op::NotIn,
            })
        }
        Op::FirstNonNull if !operands.is_empty() => Some(Node::FirstNonNull {
            inputs: operands.to_vec(),
            text_type: text_type(),
        }),
        Op::ByteLength => unary(Node::ByteLength),
        Op::CharacterLength => unary(Node::CharacterLength),
        Op::ToDouble => unary(Node::ToDouble),
        Op::ToFloat => {
            let [input] = *operands else { return None };
            Some(Node::ToFloat { input, overflow })
        }
        Op::Sqrt => unary(Node::Sqrt),
        Op::Substring => {
            let (input, position, length) = match *operands {
                [input, position] => (input, position, None),
                [input, position, length] => (input, position, Some(length)),
                _ => return None,
            };
            Some(Node::Substring {
                input,
                position,
                length,
                text_type: if spec.text_kind == ffi::ScalarKind::Binary {
                    None
                } else {
                    Some(text_type()?)
                },
            })
        }
        Op::SearchedCase | Op::SimpleCase => {
            let (selector, branches) = if spec.op == Op::SimpleCase {
                let (input, branches) = operands.split_first()?;
                let selector = CaseSelector {
                    input: *input,
                    collation: native_collation(spec.case_collation),
                };
                (Some(selector), branches)
            } else {
                (None, operands)
            };
            let (pairs, remainder) = branches.as_chunks::<2>();
            let arms = pairs.iter().map(|&[when, then]| (when, then)).collect::<Vec<_>>();
            (!arms.is_empty()).then(|| Node::Case {
                selector,
                arms,
                otherwise: remainder.first().copied(),
                text_type: text_type(),
                fixed_scales: Vec::new(),
            })
        }
        Op::Concat if !operands.is_empty() => Some(Node::Concat {
            inputs: operands.to_vec(),
            text_type: if spec.text_kind == ffi::ScalarKind::Binary {
                None
            } else {
                Some(text_type()?)
            },
            max_bytes: spec.max_bytes,
        }),
        Op::ToUtf8Text => {
            let [input] = *operands else { return None };
            Some(Node::ToUtf8Text { input, target: text_type()? })
        }
        Op::CastSigned | Op::CastUnsigned => {
            let [input] = *operands else { return None };
            let width = match spec.integer_width {
                8 => IntegerWidth::Bits8,
                16 => IntegerWidth::Bits16,
                24 => IntegerWidth::Bits24,
                32 => IntegerWidth::Bits32,
                64 => IntegerWidth::Bits64,
                _ => return None,
            };
            let target = if spec.op == Op::CastSigned {
                IntegerType::Signed(width)
            } else {
                IntegerType::Unsigned(width)
            };
            Some(Node::CastInteger {
                input,
                target,
                overflow,
            })
        }
        Op::ReinterpretSigned | Op::ReinterpretUnsigned => {
            let [input] = *operands else { return None };
            Some(Node::ReinterpretInteger { input, signed: spec.op == Op::ReinterpretSigned })
        }
        Op::AssignDecimal => {
            let [input] = *operands else { return None };
            Some(Node::AssignDecimal {
                input,
                target: DecimalType::new(spec.precision, spec.scale).ok()?,
                overflow,
            })
        }
        Op::CastEnumSet | Op::EnumSetToText | Op::EnumSetToInner => {
            let [input] = *operands else { return None };
            let kind = match spec.enum_kind {
                ffi::ScalarKind::Enum => EnumSetKind::Enum,
                ffi::ScalarKind::Set => EnumSetKind::Set,
                _ => return None,
            };
            let labels = spec.enum_labels.iter().map(|label| Arc::from(label.bytes.as_slice())).collect();
            let definition = EnumSetType::new(kind, labels, native_collation(spec.enum_collation)?)?;
            Some(match spec.op {
                Op::CastEnumSet => Node::CastEnumSet { input, target: definition, overflow },
                Op::EnumSetToText => Node::EnumSetToText { input, source: definition, text_type: text_type()? },
                _ => Node::EnumSetToInner { input, source: definition },
            })
        }
        _ => None,
    }
}

fn instruction(
    spec: &ffi::StatementSpec,
    signals: &[ffi::SignalSpec],
    raised_conditions: &[ffi::ConditionSpec],
) -> Option<Instruction> {
    use ffi::StatementOp as Op;
    Some(match spec.op {
        Op::Assign => Instruction::Assign {
            slot: spec.destination,
            expression: spec.expression,
        },
        Op::Evaluate => Instruction::Evaluate(spec.expression),
        Op::Branch => Instruction::Branch {
            condition: spec.expression,
            otherwise: spec.destination,
        },
        Op::Jump => Instruction::Jump(spec.destination),
        Op::ClearDiagnostics => Instruction::ClearDiagnostics,
        Op::ApplyDeferredWarnings => Instruction::ApplyDeferredWarnings,
        Op::Sql => Instruction::Sql {
            command: spec.sql,
            bindings: spec.bindings.clone().into_boxed_slice(),
            outputs: spec.outputs.clone().into_boxed_slice(),
        },
        Op::CachedSessionRead => {
            let [output] = spec.outputs.as_slice() else { return None };
            Instruction::CachedSessionRead { command: spec.sql, output: *output }
        }
        Op::CursorOpen | Op::CursorFetch | Op::CursorClose => {
            let action = match spec.op {
                Op::CursorOpen => crate::CursorAction::Open,
                Op::CursorFetch => crate::CursorAction::Fetch,
                Op::CursorClose => crate::CursorAction::Close,
                _ => unreachable!(),
            };
            Instruction::Cursor {
                slot: spec.cursor,
                action,
                command: spec.sql,
                bindings: spec.bindings.clone().into_boxed_slice(),
                outputs: spec.outputs.clone().into_boxed_slice(),
            }
        }
        Op::Return => Instruction::Return(Some(spec.expression)),
        Op::ReturnVoid => Instruction::Return(None),
        Op::EndHandler => Instruction::EndHandler,
        Op::Raise => Instruction::Raise(condition(raised_conditions.get(spec.expression)?.clone())),
        Op::Signal | Op::Resignal => {
            let signal = signals.get(spec.expression)?;
            let state = signal.has_sqlstate.then_some(signal.sqlstate);
            Instruction::SignalFromExpressions(crate::SignalOperands {
                target: if spec.op == Op::Signal {
                    crate::SignalTarget::Signal(state?)
                } else {
                    crate::SignalTarget::Resignal(state)
                },
                mysql_errno: (signal.errno_expression != usize::MAX)
                    .then_some(signal.errno_expression),
                message: (signal.message_expression != usize::MAX)
                    .then_some(signal.message_expression),
                invalid_item_code: signal.invalid_item_code,
            })
        }
        _ => return None,
    })
}

struct PreparedRoutine(Option<Arc<Program>>);

fn decode_routine_type(spec: &ffi::RoutineType, calendar_dates: bool) -> Option<SqlType> {
    use ffi::RoutineTypeKind as Kind;
    Some(match spec.kind {
        Kind::Signed => SqlType::Integer(IntegerType::Signed(IntegerWidth::from_bits(spec.width)?)),
        Kind::Unsigned => SqlType::Integer(IntegerType::Unsigned(IntegerWidth::from_bits(spec.width)?)),
        Kind::Bit => SqlType::Bit(BitType::declare(u64::from(spec.width))?),
        Kind::Date if !calendar_dates => SqlType::Temporal(TemporalType::Date),
        Kind::CalendarDate if calendar_dates => SqlType::Temporal(TemporalType::Date),
        Kind::DateTime if !calendar_dates => SqlType::Temporal(TemporalType::DateTime(
            FractionalSecondsPrecision::new(u64::from(spec.scale))?,
        )),
        Kind::CalendarDateTime if calendar_dates => SqlType::Temporal(TemporalType::DateTime(
            FractionalSecondsPrecision::new(u64::from(spec.scale))?,
        )),
        Kind::Time => SqlType::Temporal(TemporalType::Time(
            FractionalSecondsPrecision::new(u64::from(spec.scale))?,
        )),
        Kind::Timestamp => SqlType::Temporal(TemporalType::Timestamp(
            FractionalSecondsPrecision::new(u64::from(spec.scale))?,
        )),
        Kind::Year => SqlType::Temporal(TemporalType::Year),
        Kind::Decimal => SqlType::Decimal(DecimalType::new(spec.precision, spec.scale).ok()?),
        Kind::Json => SqlType::Json,
        Kind::Geometry => SqlType::Geometry,
        Kind::Float | Kind::Double | Kind::UnsignedFloat | Kind::UnsignedDouble => {
            let width = if matches!(spec.kind, Kind::Float | Kind::UnsignedFloat) {
                FloatingWidth::Single
            } else {
                FloatingWidth::Double
            };
            let unsigned = matches!(spec.kind, Kind::UnsignedFloat | Kind::UnsignedDouble);
            let scale = (spec.scale != u8::MAX).then_some(u64::from(spec.scale));
            SqlType::Floating(FloatingType::declare(width, unsigned, u64::from(spec.precision), scale).ok()?)
        }
        Kind::Varchar | Kind::Char => {
            let ty = CharacterType {
                max_chars: spec.max_length,
                text: TextType::utf8mb4(
                    native_collation(spec.text_collation)?,
                    CollationCoercibility::Implicit,
                ),
            };
            if spec.kind == Kind::Char { SqlType::Char(ty) } else { SqlType::Varchar(ty) }
        }
        Kind::Varbinary | Kind::Binary => {
            let ty = BinaryStringType {
                max_bytes: spec.max_length,
                coercibility: CollationCoercibility::Implicit,
            };
            if spec.kind == Kind::Binary { SqlType::Binary(ty) } else { SqlType::Varbinary(ty) }
        }
        Kind::TinyLob | Kind::RegularLob | Kind::MediumLob | Kind::LongLob => {
            let kind = match spec.kind {
                Kind::TinyLob => LobKind::Tiny,
                Kind::MediumLob => LobKind::Medium,
                Kind::LongLob => LobKind::Long,
                _ => LobKind::Regular,
            };
            if spec.text_collation == ffi::ScalarKind::Binary {
                SqlType::Blob(kind)
            } else {
                SqlType::Text(TextLobType {
                    kind,
                    text: TextType::utf8mb4(native_collation(spec.text_collation)?, CollationCoercibility::Implicit),
                })
            }
        }
        _ => return None,
    })
}

fn call_output_fits(width: u8, target_signed: bool, value: &Value) -> bool {
    IntegerWidth::from_bits(width).is_some_and(|width| {
        let target = if target_signed { IntegerType::Signed(width) } else { IntegerType::Unsigned(width) };
        sql_scalar::cast_integer(target, value, OverflowPolicy::Error).is_ok()
    })
}

fn signed_call_output_fits(width: u8, target_signed: bool, value: i64) -> bool {
    call_output_fits(width, target_signed, &Value::Signed(value))
}

fn unsigned_call_output_fits(width: u8, target_signed: bool, value: u64) -> bool {
    call_output_fits(width, target_signed, &Value::Unsigned(value))
}

fn absent_routine_type() -> ffi::RoutineType {
    ffi::RoutineType {
        kind: ffi::RoutineTypeKind::Absent, width: 0, precision: 0, scale: 0,
        max_length: 0, text_collation: ffi::ScalarKind::Null,
    }
}

fn encode_routine_text_collation(text: TextType) -> ffi::ScalarKind {
    match text.collation {
        SqlCollation::Native(collation) => encode_native_text_collation(collation),
        SqlCollation::Other(_) => ffi::ScalarKind::Null,
    }
}

fn encode_native_text_collation(collation: TextCollation) -> ffi::ScalarKind {
    match collation {
        TextCollation::Utf8mb4Bin => ffi::ScalarKind::Utf8mb4Bin,
        TextCollation::Utf8mb4GeneralCi => ffi::ScalarKind::Utf8mb4GeneralCi,
        TextCollation::Utf8mb4UnicodeCi => ffi::ScalarKind::Utf8mb4UnicodeCi,
    }
}

fn encode_lob_type(kind: LobKind, collation: ffi::ScalarKind) -> ffi::RoutineType {
    use ffi::RoutineTypeKind as Kind;
    ffi::RoutineType {
        kind: match kind {
            LobKind::Tiny => Kind::TinyLob,
            LobKind::Regular => Kind::RegularLob,
            LobKind::Medium => Kind::MediumLob,
            LobKind::Long => Kind::LongLob,
        },
        max_length: kind.max_bytes(),
        text_collation: collation,
        ..absent_routine_type()
    }
}

fn encode_routine_type(ty: SqlType, calendar_dates: bool) -> ffi::RoutineType {
    use ffi::RoutineTypeKind as Kind;
    let mut spec = absent_routine_type();
    match ty {
        SqlType::Integer(ty) => {
            let (kind, width) = match ty {
                IntegerType::Signed(width) => (Kind::Signed, width),
                IntegerType::Unsigned(width) => (Kind::Unsigned, width),
            };
            spec.kind = kind;
            spec.width = width as u8;
        }
        SqlType::Bit(ty) => {
            spec.kind = Kind::Bit;
            spec.width = ty.width();
        }
        SqlType::Temporal(ty) => {
            spec.kind = match ty {
                TemporalType::Date if calendar_dates => Kind::CalendarDate,
                TemporalType::Date => Kind::Date,
                TemporalType::DateTime(_) if calendar_dates => Kind::CalendarDateTime,
                TemporalType::DateTime(_) => Kind::DateTime,
                TemporalType::Time(_) => Kind::Time,
                TemporalType::Timestamp(_) => Kind::Timestamp,
                TemporalType::Year => Kind::Year,
            };
            spec.scale = ty.fractional_seconds().map_or(0, FractionalSecondsPrecision::digits);
        }
        SqlType::Decimal(ty) => {
            spec.kind = Kind::Decimal;
            spec.precision = ty.precision();
            spec.scale = ty.scale();
        }
        SqlType::Floating(ty) => {
            spec.kind = match (ty.width, ty.unsigned) {
                (FloatingWidth::Single, false) => Kind::Float,
                (FloatingWidth::Double, false) => Kind::Double,
                (FloatingWidth::Single, true) => Kind::UnsignedFloat,
                (FloatingWidth::Double, true) => Kind::UnsignedDouble,
            };
            (spec.precision, spec.scale) = ty.fixed_digits().unwrap_or((0, u8::MAX));
        }
        SqlType::Varchar(text) | SqlType::Char(text) => {
            spec.kind = if matches!(ty, SqlType::Char(_)) { Kind::Char } else { Kind::Varchar };
            let ty = text;
            spec.max_length = ty.max_chars;
            spec.text_collation = encode_routine_text_collation(ty.text);
        }
        SqlType::Varbinary(bytes) | SqlType::Binary(bytes) => {
            spec.kind = if matches!(ty, SqlType::Binary(_)) { Kind::Binary } else { Kind::Varbinary };
            spec.max_length = bytes.max_bytes;
        }
        SqlType::Text(ty) => return encode_lob_type(ty.kind, encode_routine_text_collation(ty.text)),
        SqlType::Blob(kind) => return encode_lob_type(kind, ffi::ScalarKind::Binary),
        SqlType::Json => spec.kind = Kind::Json,
        SqlType::Geometry => spec.kind = Kind::Geometry,
        SqlType::EnumSetInner(kind, text) => {
            spec.kind = match kind {
                EnumSetKind::Enum => Kind::EnumInner,
                EnumSetKind::Set => Kind::SetInner,
            };
            spec.text_collation = encode_routine_text_collation(text);
        }
        SqlType::Null | SqlType::EnumSet(_) => {}
    }
    spec
}

fn encode_variable_argument_scope(scope: crate::compiler::VariableArgumentScope) -> ffi::VariableArgumentScope {
    use crate::compiler::VariableArgumentScope as Scope;
    match scope {
        Scope::User => ffi::VariableArgumentScope::User,
        Scope::DefaultSystem => ffi::VariableArgumentScope::DefaultSystem,
        Scope::SessionSystem => ffi::VariableArgumentScope::SessionSystem,
        Scope::GlobalSystem => ffi::VariableArgumentScope::GlobalSystem,
    }
}

fn compile_parameter_default(
    syntax: &sql_parser::Node,
    target: &ffi::RoutineValueType,
    source_collation: ffi::ScalarKind,
    context: &ffi::NativeSqlPrepareContext,
) -> ffi::CompiledParameterDefault {
    use crate::compiler::CompiledParameterDefault as Default;
    use ffi::ParameterDefaultKind;
    use ffi::RoutineTypeKind as Kind;
    use sql_scalar::DateRepresentation;
    let calendar_dates = matches!(target.scalar.kind, Kind::CalendarDate | Kind::CalendarDateTime);
    let dates = if calendar_dates { DateRepresentation::Calendar } else { DateRepresentation::Epoch };
    let value = if target.enum_set.kind != ffi::ScalarKind::Null {
        decode_enum_set_definition(&target.enum_set).and_then(|domain| {
            crate::compiler::compile_enum_set_parameter_default(syntax, domain, native_collation(source_collation))
                .map(Default::Constant)
        })
    } else {
        decode_routine_type(&target.scalar, calendar_dates).and_then(|ty| {
            crate::compiler::compile_parameter_default(
                syntax, ty, native_collation(source_collation).is_some(), dates,
                &|name| ffi::system_variable_exists(name.as_bytes()),
                &|name| ffi::package_name_exists(context, name.as_bytes()),
            )
        })
    };
    let (kind, value, stored_function_count, reads_variables) = match value {
        Some(Default::Constant(value)) => (ParameterDefaultKind::Constant, value, 0, false),
        Some(Default::SqlExpression) => (ParameterDefaultKind::SqlExpression, Value::Null, 0, false),
        Some(Default::VariableExpression) => (ParameterDefaultKind::VariableExpression, Value::Null, 0, true),
        Some(Default::StoredFunctionExpression { count, reads_variables }) =>
            (ParameterDefaultKind::StoredFunctionExpression, Value::Null, count, reads_variables),
        None => (ParameterDefaultKind::Unsupported, Value::Null, 0, false),
    };
    ffi::CompiledParameterDefault { kind, value: value.into(), stored_function_count, reads_variables }
}

fn equivalent_parameter_defaults(
    left: &sql_parser::Node,
    right: &sql_parser::Node,
    target: &ffi::RoutineValueType,
    source_collation: ffi::ScalarKind,
) -> bool {
    if target.enum_set.kind != ffi::ScalarKind::Null {
        return decode_enum_set_definition(&target.enum_set).is_some_and(|domain| {
            crate::compiler::equivalent_enum_set_parameter_defaults(
                left, right, domain, native_collation(source_collation),
            )
        });
    }
    let calendar_dates = matches!(target.scalar.kind,
        ffi::RoutineTypeKind::CalendarDate | ffi::RoutineTypeKind::CalendarDateTime);
    decode_routine_type(&target.scalar, calendar_dates)
        .is_some_and(|ty| crate::compiler::equivalent_parameter_defaults(left, right, ty))
}

fn compile_body(
    syntax: &sql_parser::Node,
    source: &[u8],
    parameters: &[ffi::RoutineParameter],
    trigger_fields: &[ffi::TriggerField],
    result_type: &ffi::RoutineValueType,
    options: ffi::BodyOptions,
    context: &ffi::NativeSqlPrepareContext,
) -> ffi::BodyCompilation {
    use crate::compiler::{
        compile_anonymous, compile_routine, compile_trigger, CommandKind, CompileError, CompileOptions,
        FirstUseError, Parameter, ParameterDefault, TriggerField,
        ProcedureCall, ProcedureLookup, ProcedureMode, ProcedureParameter, ProcedureSignature, ProcedureTarget,
        ProcedureParameterType, RecordParameter,
    };
    use ffi::BodyStatus;
    use sql_decimal::DeclarationError;

    let mut result = ffi::BodyCompilation {
        status: BodyStatus::Unsupported,
        first_use_error: ffi::FirstUseError::None,
        error_offset: 0,
        name: Vec::new(),
        precision: 0,
        scale: 0,
        program: Box::new(PreparedRoutine(None)),
        outputs: Vec::new(),
        has_return: false,
        has_handlers: false,
        has_signal: false,
        has_deferred_error: false,
        references_package_state: false,
        references_session_state: false,
        sql_commands: Vec::new(),
        cursor_slots: 0,
        trigger_fields: Vec::new(),
    };
    let calendar_dates = options.calendar_dates;
    let mut signature_enum_sets = Vec::new();
    let mut record_parameters = Vec::new();
    let mut scalar_parameters = Vec::new();
    for (position, parameter) in parameters.iter().enumerate() {
        if parameter.record_table_id != 0 {
            if !options.in_package || options.anonymous || parameter.output {
                return result;
            }
            record_parameters.push(RecordParameter {
                position, name: &parameter.name, table_id: parameter.record_table_id,
            });
        } else {
            let Some(ty) = decode_routine_value_type(&parameter.ty, calendar_dates, &mut signature_enum_sets)
            else { return result };
            scalar_parameters.push(Parameter { name: &parameter.name, ty, output: parameter.output });
        }
    }
    let return_type = if result_type.scalar.kind == ffi::RoutineTypeKind::Absent
        && result_type.enum_set.kind == ffi::ScalarKind::Null
    {
        None
    } else if let Some(ty) = decode_routine_value_type(result_type, calendar_dates, &mut signature_enum_sets) {
        Some(ty)
    } else {
        return result;
    };
    let procedure_lookup = |node: &sql_parser::Node| {
        let signatures = ffi::lookup_procedure(context, node);
        if signatures.state == ffi::CallState::Missing {
            return ProcedureLookup::Missing;
        }
        if signatures.state != ffi::CallState::Resolved {
            return ProcedureLookup::Unsupported;
        }
        let candidates = signatures.candidates.into_iter().map(|signature| {
            let parameters = signature.parameters.into_iter().map(|parameter| {
                let mode = match parameter.mode {
                    ffi::ProcedureMode::In => ProcedureMode::In,
                    ffi::ProcedureMode::Out => ProcedureMode::Out,
                    ffi::ProcedureMode::InOut => ProcedureMode::InOut,
                    _ => return None,
                };
                let default_argument = match parameter.default_argument {
                    ffi::ParameterDefault::None => ParameterDefault::None,
                    ffi::ParameterDefault::Exact => ParameterDefault::Exact,
                    ffi::ParameterDefault::RequiresCast => ParameterDefault::RequiresCast,
                    _ => return None,
                };
                let ty = if parameter.record_table_id != 0 {
                    ProcedureParameterType::Record {
                        table_id: parameter.record_table_id,
                        accepts_old: parameter.accepts_old_record,
                        accepts_new: parameter.accepts_new_record,
                    }
                } else if parameter.ty.kind == ffi::RoutineTypeKind::EnumSetParameter {
                    ProcedureParameterType::EnumSet
                } else {
                    ProcedureParameterType::Scalar(decode_routine_type(&parameter.ty, calendar_dates)?)
                };
                Some(ProcedureParameter {
                    name: parameter.name,
                    mode,
                    ty,
                    default_argument,
                })
            }).collect::<Option<Vec<_>>>()?;
            let target = match signature.target {
                ffi::CallTarget::Standalone => ProcedureTarget::Standalone { id: signature.id, version: signature.version },
                ffi::CallTarget::CurrentPackage => ProcedureTarget::PackageMember { slot: signature.id },
                ffi::CallTarget::CatalogPackage => ProcedureTarget::CatalogPackageMember {
                    package: signature.package_id, slot: signature.id, version: signature.version,
                },
                _ => return None,
            };
            Some(ProcedureSignature { name: signature.name, target, parameters })
        }).collect::<Option<Vec<_>>>();
        match candidates {
            Some(mut candidates) if candidates.len() == 1 => {
                let signature = candidates.pop().expect("single procedure candidate");
                ProcedureLookup::Found { procedure: signature.target, parameters: signature.parameters }
            }
            Some(candidates) if !candidates.is_empty() => ProcedureLookup::Overloads(candidates),
            _ => ProcedureLookup::Unsupported,
        }
    };
    let anonymous = options.anonymous;
    let trigger_row_start = options.trigger_row_start;
    let package_name_exists = |name: &[u8]| ffi::package_name_exists(context, name);
    let package_variable = |name: &[u8]| {
        let variable = ffi::lookup_package_variable(context, name);
        Some(crate::compiler::PackageVariable {
            index: variable.slot,
            in_body: variable.in_body,
            ty: decode_routine_type(&variable.ty, calendar_dates)?,
            writable: variable.writable,
            decimal_int: variable.decimal_int,
        })
    };
    let package_cursor = |name: &[u8]| {
        use crate::compiler::PackageCursorLookup;
        let cursor = ffi::lookup_package_cursor(context, name);
        match cursor.scope {
            ffi::CursorScope::Local => PackageCursorLookup::Missing,
            ffi::CursorScope::Specification | ffi::CursorScope::Body => PackageCursorLookup::Found(
                crate::compiler::PackageCursor {
                    index: cursor.index,
                    in_body: cursor.scope == ffi::CursorScope::Body,
                },
            ),
            _ => PackageCursorLookup::Unsupported,
        }
    };
    use crate::compiler::SqlArgumentType;
    let can_cast = |source, target| {
        let (source, decimal_int) = match source {
            SqlArgumentType::Scalar(ty) => (encode_routine_type(ty, calendar_dates), false),
            SqlArgumentType::DecimalInt => (absent_routine_type(), true),
            SqlArgumentType::HostOnly => return false,
        };
        ffi::overload_cast_supported(&source, &encode_routine_type(target, calendar_dates), decimal_int)
    };
    let decode_sql_argument = |ty: ffi::SqlArgumentType| {
        if ty.host_only {
            return Some(SqlArgumentType::HostOnly);
        }
        if ty.decimal_int {
            return Some(SqlArgumentType::DecimalInt);
        }
        let mut scalar = decode_routine_type(&ty.scalar, calendar_dates)?;
        if ty.case_text_level != u8::MAX {
            if let SqlType::Char(text) | SqlType::Varchar(text) = &mut scalar {
                text.text.coercibility = CollationCoercibility::try_from(ty.case_text_level).ok()?;
            }
        }
        Some(SqlArgumentType::Scalar(scalar))
    };
    let session_argument_type = |name: &[u8], scope|
        decode_sql_argument(ffi::session_argument_type(context, name, encode_variable_argument_scope(scope)));
    let sql_argument_type = |sql: &[u8], inputs: &[SqlType], operand| {
        use crate::compiler::SqlOperandContext;
        let inputs: Vec<_> = inputs.iter().map(|&ty| encode_routine_type(ty, calendar_dates)).collect();
        let operand = match operand {
            SqlOperandContext::Query => ffi::SqlOperandContext::Query,
            SqlOperandContext::CallExpression => ffi::SqlOperandContext::CallExpression,
            SqlOperandContext::StoredFunction => ffi::SqlOperandContext::StoredFunction,
            SqlOperandContext::CaseValue => ffi::SqlOperandContext::CaseValue,
            SqlOperandContext::ScalarFunction => ffi::SqlOperandContext::ScalarFunction,
        };
        decode_sql_argument(ffi::sql_argument_type(context, sql, &inputs, operand))
    };
    let record_types_compatible = |source, target| ffi::record_types_compatible(context, source, target);
    let local_enum_set = |syntax: &sql_parser::Node, name: &[u8]| {
        decode_enum_set_definition(&ffi::local_enum_set(context, syntax, name))
    };
    let deferred_condition = |error| {
        use crate::compiler::DeferredStatementError::*;
        condition(match error {
            InactiveResignal => options.inactive_resignal.clone(),
            InactiveStackedDiagnostics => options.inactive_stacked_diagnostics.clone(),
        })
    };
    let options = CompileOptions {
        convert_real_type_to_decimal: options.convert_real_type_to_decimal,
        overflow: if options.strict { OverflowPolicy::Error } else { OverflowPolicy::Clamp },
        no_unsigned_subtraction: options.no_unsigned_subtraction,
        division_by_zero: if options.division_by_zero_is_error { DivisionByZero::Error } else { DivisionByZero::Null },
        div_precision_increment: u8::try_from(options.div_precision_increment).ok(),
        invalid_signal_item_code: options.invalid_signal_item_code,
        deferred_condition: &deferred_condition,
        connection_collation: native_collation(options.connection_collation),
        local_enum_set: &local_enum_set,
        signature_enum_sets: &signature_enum_sets,
        pad_char_to_full_length: options.pad_char_to_full_length,
        fractional_seconds_mode: if options.truncate_fractional_seconds {
            FractionalSecondsMode::Truncate
        } else {
            FractionalSecondsMode::Round
        },
        date_representation: if calendar_dates {
            sql_scalar::DateRepresentation::Calendar
        } else {
            sql_scalar::DateRepresentation::Epoch
        },
        system_variable_exists: ffi::system_variable_exists,
        session_argument_type: &session_argument_type,
        sql_argument_type: &sql_argument_type,
        in_trigger: options.in_trigger,
        procedure_lookup: &procedure_lookup,
        package_scope: options.in_package.then_some(crate::compiler::PackageScope {
            name_exists: &package_name_exists, variable: &package_variable, cursor: &package_cursor, can_cast: &can_cast,
        }),
        record_parameters: &record_parameters,
        record_types_compatible: &record_types_compatible,
    };
    let compiled = if trigger_row_start > 0 {
        use sql_parser::query::TriggerRow;
        let fields = trigger_fields.iter().map(|field| {
            Some(TriggerField {
                row: match field.row {
                    ffi::TriggerRow::Old => TriggerRow::Old,
                    ffi::TriggerRow::New => TriggerRow::New,
                    _ => return None,
                },
                name: &field.name,
                ty: decode_routine_type(&field.ty, calendar_dates)?,
                writable: field.writable,
            })
        }).collect::<Option<Vec<_>>>();
        let Some(fields) = fields else { return result; };
        compile_trigger(syntax, source, &fields, trigger_row_start, options)
    } else if anonymous {
        let positional_types = scalar_parameters.iter().map(|parameter| parameter.ty).collect::<Vec<_>>();
        compile_anonymous(syntax, source, &positional_types, options)
    } else {
        compile_routine(syntax, source, &scalar_parameters, return_type, options)
    };
    result.status = match compiled {
        Ok(None) | Err(CompileError::Unsupported) => BodyStatus::Unsupported,
        Ok(Some(body)) => {
            result.sql_commands = body.sql_commands.into_iter().map(|query| {
                use crate::CursorAction;
                use crate::compiler::SettingScope;
                use ffi::StatementOp as Op;
                let mut setting = ffi::VariableSetting {
                    scope: ffi::SettingScope::None, name: Vec::new(), is_default: false, decimal_arithmetic: false,
                };
                let mut call = ffi::ProcedureCall {
                    state: ffi::CallState::None, id: 0, version: 0, output_arguments: Vec::new(),
                    package_id: 0, target: ffi::CallTarget::Standalone,
                    variable_arguments: Vec::new(), expression_arguments: Vec::new(),
                    package_arguments: Vec::new(),
                    record_arguments: Vec::new(),
                    host_defaults: Vec::new(),
                };
                let mut source_offset = 0;
                let mut assignment_to_trigger_field = false;
                let mut query_mode = ffi::ScalarQueryMode::Declared;
                let mut case_host_results = [usize::MAX; 2];
                let mut case_text_levels = [u8::MAX; 2];
                let mut signal_value = ffi::SignalValueKind::None;
                let mut user_outputs = Vec::new();
                let mut package_access = ffi::PackageAccess::None;
                let mut package_slot = 0;
                let mut package_body = false;
                let cursor_scope = match &query.kind {
                    CommandKind::PackageCursor(_, package) if package.in_body => ffi::CursorScope::Body,
                    CommandKind::PackageCursor(..) => ffi::CursorScope::Specification,
                    _ => ffi::CursorScope::Local,
                };
                let (op, cursor, diagnostic_slots, stacked_diagnostics) = match query.kind {
                    CommandKind::Sql { user_outputs: targets } => {
                        user_outputs = targets.into_iter().map(|target| ffi::UserVariableOutput {
                            column: target.column, name: target.name,
                        }).collect();
                        (Op::Sql, 0, Vec::new(), false)
                    }
                    CommandKind::SqlValue { offset, mode, is_query, requires_function } => {
                        source_offset = offset;
                        use crate::compiler::QueryMode as Mode;
                        query_mode = match mode {
                            Mode::Declared => ffi::ScalarQueryMode::Declared,
                            Mode::Predicate => ffi::ScalarQueryMode::Predicate,
                            Mode::CaseSelector => ffi::ScalarQueryMode::CaseSelector,
                            Mode::CaseOperand => ffi::ScalarQueryMode::CaseOperand,
                        };
                        let op = match (is_query, requires_function) {
                            (true, _) => Op::ScalarQuery,
                            (_, true) => Op::FunctionScalar,
                            _ => Op::ScopedScalar,
                        };
                        (op, 0, Vec::new(), false)
                    }
                    CommandKind::CaseCompare { host_results } => {
                        case_host_results = host_results.map(|result| {
                            result.map_or(usize::MAX, |command| command as usize)
                        });
                        if host_results.iter().any(Option::is_some) {
                            for (&ty, level) in query.inputs.iter().zip(&mut case_text_levels) {
                                *level = match ty {
                                    SqlType::Char(ty) | SqlType::Varchar(ty) => ty.text.coercibility as u8,
                                    SqlType::Binary(ty) | SqlType::Varbinary(ty) => ty.coercibility as u8,
                                    _ => u8::MAX,
                                };
                            }
                        }
                        (Op::CaseCompare, 0, Vec::new(), false)
                    }
                    CommandKind::SignalValue { kind, offset, package, requires_function } => {
                        use crate::compiler::SignalValueKind;
                        source_offset = offset;
                        signal_value = match kind {
                            SignalValueKind::ErrorNumber => ffi::SignalValueKind::ErrorNumber,
                            SignalValueKind::MessageText => ffi::SignalValueKind::MessageText,
                        };
                        if let Some(variable) = package {
                            package_access = ffi::PackageAccess::Read;
                            package_slot = variable.index;
                            package_body = variable.in_body;
                        }
                        (if requires_function { Op::FunctionScalar } else { Op::Sql }, 0, Vec::new(), false)
                    }
                    CommandKind::ConvertAssignment { trigger_field, expression_offset } => {
                        assignment_to_trigger_field = trigger_field;
                        source_offset = expression_offset;
                        (Op::ConvertAssignment, 0, Vec::new(), false)
                    }
                    CommandKind::Setting { name, scope, is_default, decimal_arithmetic } => {
                        setting = ffi::VariableSetting {
                            scope: match scope {
                                SettingScope::User => ffi::SettingScope::User,
                                SettingScope::Session => ffi::SettingScope::Session,
                                SettingScope::Global => ffi::SettingScope::Global,
                            },
                            name,
                            is_default,
                            decimal_arithmetic,
                        };
                        (Op::Sql, 0, Vec::new(), false)
                    }
                    CommandKind::SetUserVariableFromQuery { name, offset } => {
                        setting.scope = ffi::SettingScope::User;
                        setting.name = name;
                        source_offset = offset;
                        (Op::SetUserVariableFromQuery, 0, Vec::new(), false)
                    }
                    CommandKind::SetVariableFromExpression { name, scope, offset, is_query } => {
                        let scope = match scope {
                            SettingScope::User => ffi::SettingScope::User,
                            SettingScope::Session => ffi::SettingScope::Session,
                            SettingScope::Global => ffi::SettingScope::Global,
                        };
                        setting.scope = scope;
                        setting.name = name;
                        source_offset = offset;
                        (if is_query { Op::SetSystemVariableFromQuery } else { Op::SetVariableFromScalar },
                         0, Vec::new(), false)
                    }
                    CommandKind::Diagnostics { stacked, slots } => (Op::Sql, 0, slots, stacked),
                    CommandKind::ReadPackageVariable(variable) | CommandKind::WritePackageVariable(variable) => {
                        package_access = if matches!(query.kind, CommandKind::ReadPackageVariable(_)) {
                            ffi::PackageAccess::Read
                        } else {
                            ffi::PackageAccess::Write
                        };
                        package_slot = variable.index;
                        package_body = variable.in_body;
                        (Op::Sql, 0, Vec::new(), false)
                    }
                    CommandKind::Call(procedure) => {
                        match procedure {
                            ProcedureCall::Invoke {
                                procedure, output_arguments, variable_arguments, expression_arguments, package_arguments,
                                record_arguments, host_defaults,
                            } => {
                                call.state = ffi::CallState::Resolved;
                                match procedure {
                                    ProcedureTarget::Standalone { id, version } => {
                                        call.id = id;
                                        call.version = version;
                                    }
                                    ProcedureTarget::PackageMember { slot } => {
                                        call.id = slot;
                                        call.target = ffi::CallTarget::CurrentPackage;
                                    }
                                    ProcedureTarget::CatalogPackageMember { package, slot, version } => {
                                        call.id = slot;
                                        call.version = version;
                                        call.package_id = package;
                                        call.target = ffi::CallTarget::CatalogPackage;
                                    }
                                }
                                call.output_arguments = output_arguments.into_iter().map(|argument| {
                                    let (integer_source, checked_integer_width) = argument.integer_writeback.map_or_else(
                                        || (absent_routine_type(), 0),
                                        |writeback| (
                                            encode_routine_type(SqlType::Integer(writeback.source), calendar_dates),
                                            writeback.checked_width.map_or(0, |width| width as u8),
                                        ),
                                    );
                                    ffi::OutputArgument {
                                        index: argument.index,
                                        trigger_field: argument.trigger_field.unwrap_or(usize::MAX),
                                        integer_source,
                                        checked_integer_width,
                                    }
                                }).collect();
                                call.expression_arguments = expression_arguments.into_iter().map(|argument| ffi::ExpressionArgument {
                                    index: argument.index,
                                    sql: argument.sql,
                                    input_count: argument.input_count,
                                    is_query: argument.is_query,
                                    offset: argument.offset,
                                }).collect();
                                call.variable_arguments = variable_arguments.into_iter().map(|argument| ffi::VariableArgument {
                                    index: argument.index,
                                    name: argument.name,
                                    scope: encode_variable_argument_scope(argument.scope),
                                    write_back: argument.write_back,
                                }).collect();
                                call.package_arguments = package_arguments.into_iter().map(|argument| ffi::PackageArgument {
                                    index: argument.index,
                                    slot: argument.variable.index,
                                    in_body: argument.variable.in_body,
                                }).collect();
                                call.record_arguments = record_arguments.into_iter().map(|argument| ffi::RecordArgument {
                                    index: argument.index,
                                    parameter: argument.parameter,
                                }).collect();
                                call.host_defaults = host_defaults;
                            }
                            ProcedureCall::Missing => call.state = ffi::CallState::Missing,
                            ProcedureCall::WrongArity { id, version } => {
                                call.state = ffi::CallState::WrongArity;
                                call.id = id;
                                call.version = version;
                            }
                        }
                        (Op::Sql, 0, Vec::new(), false)
                    }
                    CommandKind::Cursor(action, slot)
                    | CommandKind::PackageCursor(action, crate::compiler::PackageCursor { index: slot, .. }) => {
                        let op = match action {
                            CursorAction::Open => Op::CursorOpen,
                            CursorAction::Fetch => Op::CursorFetch,
                            CursorAction::Close => Op::CursorClose,
                        };
                        (op, slot, Vec::new(), false)
                    }
                };
                let enum_outputs = query.outputs.iter().enumerate().filter_map(|(column, ty)| {
                    let SqlType::EnumSet(id) = *ty else { return None };
                    // add_sql checks that every enum output has a resolved domain.
                    let domain = &body.enum_sets[id.0];
                    Some(ffi::EnumSetOutput {
                        column,
                        definition: ffi::EnumSetDefinition {
                            kind: match domain.kind() {
                                EnumSetKind::Enum => ffi::ScalarKind::Enum,
                                EnumSetKind::Set => ffi::ScalarKind::Set,
                            },
                            collation: encode_native_text_collation(domain.collation()),
                            labels: domain.labels().iter().map(|label| ffi::EnumSetLabel {
                                bytes: label.to_vec(),
                            }).collect(),
                        },
                    })
                }).collect();
                ffi::BoundSql {
                    op, assignment_to_trigger_field, cursor, cursor_scope,
                    route_position: query.route_position.unwrap_or(usize::MAX),
                    route_sql: query.route_sql, source_offset, query_mode, case_host_results, case_text_levels,
                    signal_value, sql: query.sql,
                    inputs: query.inputs.into_iter().map(|ty| encode_routine_type(ty, calendar_dates)).collect(),
                    outputs: query.outputs.into_iter().map(|ty| encode_routine_type(ty, calendar_dates)).collect(),
                    enum_outputs,
                    user_outputs,
                    diagnostic_slots,
                    stacked_diagnostics,
                    setting,
                    procedure: call,
                    package_access,
                    package_slot,
                    package_body,
                }
            }).collect();
            result.cursor_slots = body.cursor_slots;
            result.trigger_fields = body.trigger_fields.into_iter().map(|field| ffi::BoundTriggerField {
                field: field.field, written: field.written,
            }).collect();
            match body.program {
                Ok(program) => result.program.0 = Some(Arc::new(program)),
                Err(FirstUseError::UnsupportedIteration | FirstUseError::SystemVariableOutput) => {
                    result.first_use_error = ffi::FirstUseError::UnsupportedStatement;
                }
            }
            result.outputs = body.outputs;
            result.has_return = body.has_return;
            result.has_handlers = body.has_handlers;
            result.has_signal = body.has_signal;
            result.has_deferred_error = body.has_deferred_error;
            result.references_package_state = body.references_package_state;
            result.references_session_state = body.references_session_state;
            BodyStatus::Compiled
        }
        Err(CompileError::Declaration { name, precision, scale, error }) => {
            result.name = name;
            result.precision = precision;
            result.scale = scale;
            match error {
                DeclarationError::PrecisionTooLarge => BodyStatus::PrecisionTooLarge,
                DeclarationError::ScaleTooLarge => BodyStatus::ScaleTooLarge,
                DeclarationError::ScaleExceedsPrecision => BodyStatus::ScaleExceedsPrecision,
            }
        }
        Err(CompileError::DisplayWidthTooLarge { name, limit }) => {
            result.name = name;
            result.precision = limit;
            BodyStatus::DisplayWidthTooLarge
        }
        Err(CompileError::FloatingDeclaration { name, scale, error }) => {
            result.name = name;
            match error {
                FloatingDeclarationError::BinaryPrecision => BodyStatus::InvalidFloatingPrecision,
                FloatingDeclarationError::DisplayWidth => {
                    result.precision = u64::from(u8::MAX);
                    BodyStatus::DisplayWidthTooLarge
                }
                FloatingDeclarationError::ScaleTooLarge => {
                    result.scale = scale.unwrap_or(0);
                    BodyStatus::FloatingScaleTooLarge
                }
                FloatingDeclarationError::ScaleExceedsPrecision => BodyStatus::ScaleExceedsPrecision,
            }
        }
        Err(CompileError::StringWidthTooLarge { name, limit }) => {
            result.name = name;
            result.precision = u64::from(limit);
            BodyStatus::StringWidthTooLarge
        }
        Err(CompileError::TemporalPrecisionTooLarge { name, precision }) => {
            result.name = name;
            result.precision = precision;
            BodyStatus::TemporalPrecisionTooLarge
        }
        Err(CompileError::InvalidIntegerParameter(text)) => {
            result.name = text;
            BodyStatus::InvalidIntegerParameter
        }
        Err(CompileError::DuplicateVariable(name)) => {
            result.name = name;
            BodyStatus::DuplicateVariable
        }
        Err(CompileError::LabelMismatch(name)) => {
            result.name = name;
            BodyStatus::LabelMismatch
        }
        Err(CompileError::DuplicateLabel) => BodyStatus::DuplicateLabel,
        Err(CompileError::UnknownTarget(name)) => {
            result.name = name;
            BodyStatus::UnknownTarget
        }
        Err(CompileError::UnknownSource(name)) => {
            result.name = name;
            BodyStatus::UnknownSource
        }
        Err(CompileError::UnknownSystemVariable { name, offset }) => {
            result.name = name;
            result.error_offset = offset;
            BodyStatus::UnknownSystemVariable
        }
        Err(CompileError::AmbiguousPackageCall { name, offset }) => {
            result.name = name;
            result.error_offset = offset;
            BodyStatus::AmbiguousPackageCall
        }
        Err(CompileError::PositionalAfterNamed { offset }) => {
            result.error_offset = offset;
            BodyStatus::PositionalAfterNamed
        }
        Err(CompileError::RestrictedAutocommit) => BodyStatus::RestrictedAutocommit,
        Err(CompileError::InvalidProgram) => BodyStatus::InvalidProgram,
        Err(CompileError::ReturnOutsideFunction) => BodyStatus::ReturnOutsideFunction,
        Err(CompileError::NestedRoutineDefinition) => BodyStatus::NestedRoutineDefinition,
        Err(CompileError::DuplicateCursor(name)) => {
            result.name = name;
            BodyStatus::DuplicateCursor
        }
        Err(CompileError::UnknownCursor(name)) => {
            result.name = name;
            BodyStatus::UnknownCursor
        }
        Err(CompileError::DuplicateCondition(name)) => {
            result.name = name;
            BodyStatus::DuplicateCondition
        }
        Err(CompileError::UnknownCondition(name)) => {
            result.name = name;
            BodyStatus::UnknownCondition
        }
        Err(CompileError::BadSqlState(state)) => {
            result.name = state;
            BodyStatus::BadSqlState
        }
        Err(CompileError::InvalidSignalCondition) => BodyStatus::InvalidSignalCondition,
        Err(CompileError::DuplicateSignalItem(name)) => {
            result.name = name.as_bytes().to_vec();
            BodyStatus::DuplicateSignalItem
        }
        Err(CompileError::DuplicateHandler) => BodyStatus::DuplicateHandler,
        Err(CompileError::DeclarationAfterHandler) => BodyStatus::DeclarationAfterHandler,
    };
    result
}

impl PreparedRoutine {
    fn is_valid(&self) -> bool {
        self.0.is_some()
    }
}

fn prepare(
    expressions: &[ffi::ExpressionSpec],
    statements: &[ffi::StatementSpec],
    outputs: &[usize],
    slots: usize,
    handlers: &[ffi::HandlerSpec],
    signals: &[ffi::SignalSpec],
    raised_conditions: &[ffi::ConditionSpec],
) -> Box<PreparedRoutine> {
    let program = (|| {
        let nodes = expressions
            .iter()
            .map(|spec| expression(spec, slots))
            .collect::<Option<_>>()?;
        let expressions = sql_scalar::Program::prepare(nodes).ok()?;
        let instructions = statements
            .iter()
            .map(|spec| instruction(spec, signals, raised_conditions))
            .collect::<Option<_>>()?;
        let handlers = handlers.iter().map(handler).collect::<Option<_>>()?;
        let warning_scopes = statements
            .iter()
            .enumerate()
            .filter(|(_, spec)| spec.warning_boundary != 0)
            .map(|(request, spec)| crate::WarningScope {
                request,
                start: spec.warning_scope_start,
                end: spec.warning_boundary,
            })
            .collect();
        Program::prepare(instructions, expressions, outputs.to_vec(), slots)
            .ok()
            .and_then(|program| program.with_handlers(handlers).ok())
            .and_then(|program| program.with_warning_scopes(warning_scopes).ok())
            .map(Arc::new)
    })();
    Box::new(PreparedRoutine(program))
}

fn handler(spec: &ffi::HandlerSpec) -> Option<crate::Handler> {
    use crate::Matcher;
    use ffi::FilterKind as Kind;
    let conditions = spec
        .filters
        .iter()
        .map(|filter| {
            Some(match filter.kind {
                Kind::ErrorNumber => Matcher::ErrorNumber(filter.number),
                Kind::SqlState => Matcher::SqlState(filter.state),
                Kind::Exception => Matcher::Exception,
                Kind::Warning => Matcher::Warning,
                Kind::NotFound => Matcher::NotFound,
                Kind::Others => Matcher::Others,
                _ => return None,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some(crate::Handler {
        protected: spec.start..spec.end,
        depth: spec.depth,
        entry: spec.entry,
        body_end: spec.body_end,
        resume: spec.resume,
        conditions: conditions.into_boxed_slice(),
    })
}

fn condition(spec: ffi::ConditionSpec) -> crate::Condition {
    let severity = match spec.severity {
        ffi::ConditionSeverity::Warning => crate::Severity::Warning,
        ffi::ConditionSeverity::Note => crate::Severity::Note,
        _ => crate::Severity::Error,
    };
    crate::Condition {
        code: spec.error_code,
        mysql_errno: spec.mysql_errno,
        diagnostic_code: spec.has_diagnostic_code.then_some(spec.diagnostic_code),
        sqlstate: spec.sqlstate,
        message: spec.message.into_boxed_slice(),
        severity,
        internal: spec.internal,
    }
}

impl From<crate::Condition> for ffi::ConditionSpec {
    fn from(condition: crate::Condition) -> Self {
        Self {
            error_code: condition.code,
            mysql_errno: condition.mysql_errno,
            diagnostic_code: condition.diagnostic_code.unwrap_or_default(),
            has_diagnostic_code: condition.diagnostic_code.is_some(),
            sqlstate: condition.sqlstate,
            message: condition.message.into_vec(),
            severity: match condition.severity {
                crate::Severity::Error => ffi::ConditionSeverity::Error,
                crate::Severity::Warning => ffi::ConditionSeverity::Warning,
                crate::Severity::Note => ffi::ConditionSeverity::Note,
            },
            internal: condition.internal,
        }
    }
}

fn new_runtime() -> Box<Runtime> {
    Box::default()
}

fn admit_call(runtime: &mut Runtime, package: u64, routine: u64, allowed_reentries: usize) -> bool {
    runtime.admit_call(package, routine, allowed_reentries)
}

fn release_call(runtime: &mut Runtime, package: u64, routine: u64) -> bool {
    runtime.release_call(package, routine)
}

fn enter(
    runtime: &mut Runtime,
    routine: &PreparedRoutine,
    arguments: Vec<ffi::Scalar>,
    row_start: usize,
    row_fields: Vec<ffi::Scalar>,
) -> u64 {
    let Some(program) = &routine.0 else { return 0 };
    let Some(mut inputs) = arguments
        .iter()
        .map(ffi::Scalar::to_native)
        .collect::<Option<Vec<_>>>()
    else {
        return 0;
    };
    if !row_fields.is_empty() {
        if row_start < inputs.len() || row_start.saturating_add(row_fields.len()) > program.slots {
            return 0;
        }
        let Some(fields) = row_fields.iter().map(ffi::Scalar::to_native).collect::<Option<Vec<_>>>()
        else {
            return 0;
        };
        inputs.resize(row_start, Value::Null);
        inputs.extend(fields);
    }
    runtime.enter(program.clone(), inputs).map_or(0, |id| id.0)
}

impl ffi::StepResult {
    fn new(kind: ffi::StepKind) -> Self {
        Self {
            kind,
            returned: Value::Null.into(),
            values: Vec::new(),
            command: 0,
            ordinal: 0,
            error_code: 0,
            restore_diagnostics: false,
            consume_warning: false,
            condition: ffi::ConditionSpec {
                error_code: 0,
                mysql_errno: 0,
                diagnostic_code: 0,
                has_diagnostic_code: false,
                sqlstate: [0; 5],
                message: Vec::new(),
                severity: ffi::ConditionSeverity::Error,
                internal: false,
            },
            overflow_type: Vec::new(),
            overflow_expression: Vec::new(),
        }
    }
}

impl From<Event> for ffi::StepResult {
    fn from(event: Event) -> Self {
        use ffi::StepKind as Kind;
        match event {
            Event::CheckStatus => Self::new(Kind::CheckStatus),
            Event::ClearDiagnostics => Self::new(Kind::ClearDiagnostics),
            Event::WarningConsumed => Self::new(Kind::WarningConsumed),
            Event::HandlerBoundary => Self::new(Kind::HandlerBoundary),
            Event::HandlerExited => Self::new(Kind::HandlerExited),
            Event::Warning(condition) => Self {
                condition: condition.into(),
                ..Self::new(Kind::Warning)
            },
            Event::Sql(request) => Self {
                values: request.bindings.into_iter().map(Into::into).collect(),
                command: request.command,
                ordinal: request.id.ordinal,
                ..Self::new(if request.ordered { Kind::OrderedCall } else { Kind::Sql })
            },
            Event::Complete(Ok(Completion { returned, outputs, restore_diagnostics, consume_warning })) => {
                let mut result = match returned {
                    Return::FellThrough => Self::new(Kind::FellThrough),
                    Return::Procedure => Self::new(Kind::ReturnVoid),
                    Return::Value(value) => Self {
                        returned: value.into(),
                        ..Self::new(Kind::ReturnValue)
                    },
                };
                result.values = outputs.into_iter().map(Into::into).collect();
                result.restore_diagnostics = restore_diagnostics;
                result.consume_warning = consume_warning;
                result
            }
            Event::Complete(Err(Fault::Scalar(error @ (
                sql_scalar::Error::Overflow { .. }
                | sql_scalar::Error::UnsignedOverflow { .. }
                | sql_scalar::Error::SignedSubtractOverflow { .. }
                | sql_scalar::Error::MixedIntegerOverflow { .. }
                | sql_scalar::Error::FloatingOverflow { .. }
            )))) => {
                let (ty, expression) = crate::conditions::scalar_overflow(error)
                    .expect("arithmetic overflow has an expression");
                let mut overflow_type = ty.as_bytes().to_vec();
                overflow_type.push(0);
                let mut overflow_expression = expression.into_bytes();
                overflow_expression.push(0);
                Self {
                    overflow_type,
                    overflow_expression,
                    ..Self::new(Kind::Overflow)
                }
            }
            Event::Complete(Err(Fault::Scalar(sql_scalar::Error::DivisionByZero))) => {
                Self::new(Kind::DivisionByZero)
            }
            Event::Complete(Err(Fault::Scalar(sql_scalar::Error::InvalidTemporal))) => {
                Self::new(Kind::InvalidTemporal)
            }
            Event::Complete(Err(Fault::Scalar(sql_scalar::Error::UnexpectedTimeZoneTransition))) => {
                Self::new(Kind::UnexpectedTimeZoneTransition)
            }
            Event::Complete(Err(Fault::Scalar(sql_scalar::Error::StringTooLong))) => {
                Self::new(Kind::StringTooLong)
            }
            Event::Complete(Err(Fault::Scalar(sql_scalar::Error::ValueTooLong))) => {
                Self::new(Kind::ValueTooLong)
            }
            Event::Complete(Err(Fault::Scalar(sql_scalar::Error::DataTruncated))) => {
                Self::new(Kind::DataTruncated)
            }
            Event::Complete(Err(Fault::Scalar(
                sql_scalar::Error::NegationOverflow | sql_scalar::Error::BitDivisionOutOfRange,
            ))) => {
                Self::new(Kind::ArithmeticOutOfRange)
            }
            Event::Complete(Err(Fault::Scalar(sql_scalar::Error::Decimal(
                sql_scalar::DecimalError::FloatingSourceOutOfRange,
            )))) => Self::new(Kind::NumericOverflow),
            Event::Complete(Err(Fault::Scalar(
                sql_scalar::Error::SignedOutOfRange { .. }
                | sql_scalar::Error::UnsignedOutOfRange { .. }
                | sql_scalar::Error::IntegerDomainOutOfRange
                | sql_scalar::Error::FloatOutOfRange
                | sql_scalar::Error::Decimal(sql_scalar::DecimalError::OutOfRange),
            ))) => {
                Self::new(Kind::ValueOutOfRange)
            }
            Event::Complete(Err(Fault::Sql(condition))) => Self {
                error_code: condition.code,
                ..Self::new(Kind::SqlError)
            },
            Event::Complete(Err(Fault::Signal(condition))) => Self {
                condition: condition.into(),
                ..Self::new(Kind::SignalError)
            },
            Event::Complete(Err(Fault::CaseNotFound)) => Self::new(Kind::CaseNotFound),
            Event::Complete(Err(Fault::Cancelled)) => Self::new(Kind::Cancelled),
            Event::Complete(Err(Fault::Cursor(crate::CursorError::AlreadyOpen))) => {
                Self::new(Kind::CursorAlreadyOpen)
            }
            Event::Complete(Err(Fault::Cursor(crate::CursorError::NotOpen))) => {
                Self::new(Kind::CursorNotOpen)
            }
            Event::Complete(Err(Fault::Scalar(_) | Fault::InvalidProgram)) => {
                Self::new(Kind::Invalid)
            }
        }
    }
}

fn step(runtime: &mut Runtime, frame: u64, budget: usize, statement_timestamp: i64) -> ffi::StepResult {
    runtime.step_with_context(
        FrameId(frame), budget,
        sql_scalar::TemporalContext { time_zone: None, statement_timestamp: Some(statement_timestamp) },
    )
        .map_or_else(|_| ffi::StepResult::new(ffi::StepKind::Invalid), Into::into)
}

impl ffi::ObTimeZoneInfo {
    fn offset_at(&self, seconds: i64, from_utc: bool) -> Result<i32, sql_scalar::Error> {
        let mut offset = 0;
        match ffi::time_zone_offset(self, seconds, from_utc, &mut offset) {
            ffi::TimeZoneLookup::Found => Ok(offset),
            ffi::TimeZoneLookup::InvalidLocalTime => Err(sql_scalar::Error::InvalidTemporal),
            _ => Err(sql_scalar::Error::TypeMismatch),
        }
    }
}

impl sql_scalar::TimestampTimeZone for ffi::ObTimeZoneInfo {
    fn offset_at_utc(&self, seconds: i64) -> Result<i32, sql_scalar::Error> {
        self.offset_at(seconds, true)
    }

    fn offset_at_local(&self, seconds: i64) -> Result<i32, sql_scalar::Error> {
        self.offset_at(seconds, false)
    }
}

fn step_with_time_zone(
    runtime: &mut Runtime, frame: u64, budget: usize, statement_timestamp: i64, zone: &ffi::ObTimeZoneInfo,
) -> ffi::StepResult {
    runtime.step_with_context(
        FrameId(frame), budget,
        sql_scalar::TemporalContext { time_zone: Some(zone), statement_timestamp: Some(statement_timestamp) },
    )
        .map_or_else(|_| ffi::StepResult::new(ffi::StepKind::Invalid), Into::into)
}

fn evaluate_call_argument(
    runtime: &mut Runtime, frame: u64, ordinal: u64, index: usize, statement_timestamp: i64,
) -> ffi::StepResult {
    evaluate_ordered_argument(runtime, frame, ordinal, index, statement_timestamp, None)
}

fn evaluate_call_argument_with_time_zone(
    runtime: &mut Runtime, frame: u64, ordinal: u64, index: usize, statement_timestamp: i64,
    zone: &ffi::ObTimeZoneInfo,
) -> ffi::StepResult {
    evaluate_ordered_argument(runtime, frame, ordinal, index, statement_timestamp, Some(zone))
}

fn evaluate_ordered_argument(
    runtime: &mut Runtime, frame: u64, ordinal: u64, index: usize, statement_timestamp: i64,
    time_zone: Option<&dyn sql_scalar::TimestampTimeZone>,
) -> ffi::StepResult {
    let request = RequestId { frame: FrameId(frame), ordinal };
    let context = sql_scalar::TemporalContext { time_zone, statement_timestamp: Some(statement_timestamp) };
    match runtime.evaluate_call_argument(request, index, context) {
        Ok(Ok(value)) => ffi::StepResult {
            returned: value.into(),
            ..ffi::StepResult::new(ffi::StepKind::CallArgument)
        },
        Ok(Err(event)) => event.into(),
        Err(_) => ffi::StepResult::new(ffi::StepKind::Invalid),
    }
}

fn capture_handler_warning_count(runtime: &mut Runtime, frame: u64, count: u32) -> ffi::StackedDiagnostics {
    diagnostics_snapshot(runtime.capture_handler_warning_count(FrameId(frame), count).ok())
}

fn stacked_diagnostics(runtime: &Runtime, frame: u64, ordinal: u64) -> ffi::StackedDiagnostics {
    diagnostics_snapshot(runtime.stacked_diagnostics(RequestId { frame: FrameId(frame), ordinal }).ok().flatten())
}

fn diagnostics_snapshot(snapshot: Option<crate::StackedDiagnostics<'_>>) -> ffi::StackedDiagnostics {
    match snapshot {
        Some(stacked) => ffi::StackedDiagnostics {
            condition: stacked.condition.clone().into(),
            count: stacked.count,
        },
        None => ffi::StackedDiagnostics {
            condition: ffi::StepResult::new(ffi::StepKind::Invalid).condition,
            count: 0,
        },
    }
}

fn resume(
    runtime: &mut Runtime,
    frame: u64,
    ordinal: u64,
    outputs: Vec<ffi::Scalar>,
    failure: ffi::SqlFailure,
    diagnostics: Vec<ffi::ConditionSpec>,
    warning_window: ffi::WarningWindow,
) -> ffi::StepResult {
    let Some(values) = outputs
        .iter()
        .map(ffi::Scalar::to_native)
        .collect::<Option<_>>()
    else {
        return ffi::StepResult::new(ffi::StepKind::Invalid);
    };
    let reply = if failure.leave_outputs_unchanged {
        SqlReply::Unchanged(Some(condition(failure.condition)))
    } else if failure.condition.error_code == 0 {
        if diagnostics.is_empty() {
            SqlReply::Values(values)
        } else {
            SqlReply::Warnings {
                values,
                conditions: diagnostics.into_iter().map(condition).collect(),
            }
        }
    } else {
        SqlReply::Failure {
            condition: condition(failure.condition),
            written: values,
        }
    };
    let request = RequestId {
        frame: FrameId(frame),
        ordinal,
    };
    match runtime.resume(request, reply, warning_window.into()) {
        Ok(Some(event)) => event.into(),
        Ok(None) => ffi::StepResult::new(ffi::StepKind::CheckStatus),
        Err(_) => ffi::StepResult::new(ffi::StepKind::Invalid),
    }
}

impl From<ffi::WarningWindow> for crate::WarningWindow {
    fn from(window: ffi::WarningWindow) -> Self {
        Self {
            first: window.first,
            total: window.total,
            reset: window.reset,
        }
    }
}

fn prune_warnings(runtime: &mut Runtime, frame: u64, warning_window: ffi::WarningWindow) {
    let _ = runtime.prune_warnings(FrameId(frame), warning_window.into());
}

fn cancel(runtime: &mut Runtime, frame: u64) -> ffi::StepResult {
    runtime
        .cancel(FrameId(frame))
        .map_or_else(|_| ffi::StepResult::new(ffi::StepKind::Invalid), Into::into)
}
