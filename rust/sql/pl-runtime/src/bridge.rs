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
use scalar::{
    PhysicalExpr,
    BinaryOp, BitwiseOp, CalendarDate, CalendarDateTime, CaseSelector, CollationCoercibility,
    Comparison, DecimalDisplay, DecimalOp, DecimalType, DivisionByZero, EnumSetInner, EnumSetKind, EnumSetType, FloatingOperation, IntegerOperation, IntegerType, IntegerWidth, PhysicalExprKind, OverflowPolicy,
    SqlCollation, Temporal, TextCollation, TextType, Truth, Value,
};
use std::sync::Arc;

#[cxx::bridge(namespace = "oceanbase::pl::runtime")]
mod ffi {
    unsafe extern "C++" {
        include!("rust/sql/pl-runtime/include/pl_runtime_time_zone.h");
        #[namespace = "oceanbase::common"]
        type ObTimeZoneInfo;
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

    struct StoredTextMode {
        ansi_quotes: bool,
        no_backslash_escapes: bool,
        pipes_as_concat: bool,
        high_not_precedence: bool,
        real_as_float: bool,
    }
    struct StoredStackBounds {
        low: usize,
        high: usize,
    }
    enum StoredTextStatus {
        Ok,
        Empty,
        Invalid,
        StackLimit,
    }
    struct RoutineEnumMember { value: Vec<u8> }
    struct RoutineDisplayText {
        has_parameters: bool,
        is_function: bool,
        enum_members: Vec<RoutineEnumMember>,
        status: StoredTextStatus,
        parameters: Vec<u8>,
        body: Vec<u8>,
        geometry: u32,
        error_start: usize,
        error_end: usize,
        error_source: Vec<u8>,
    }
    struct StoredTriggerText {
        status: StoredTextStatus,
        table_start: usize,
        table_end: usize,
        body_start: usize,
        body_end: usize,
        error_start: usize,
        error_end: usize,
        source: Vec<u8>,
    }
    extern "Rust" {
        fn validate_statistics_method(sql: &[u8], mode: StoredTextMode, bounds: StoredStackBounds) -> StoredTextStatus;
        fn read_routine_display(sql: &[u8], mode: StoredTextMode, bounds: StoredStackBounds) -> RoutineDisplayText;
        fn read_stored_trigger(sql: &[u8], mode: StoredTextMode, bounds: StoredStackBounds) -> StoredTriggerText;
        type PreparedRoutine;
        type Runtime;

        fn signed_call_output_fits(width: u8, target_signed: bool, value: i64) -> bool;
        fn unsigned_call_output_fits(width: u8, target_signed: bool, value: u64) -> bool;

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
                Value::Decimal(Arc::new(scalar::Decimal::from_sql_text(&self.bytes).ok()?.with_display(display)))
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

fn expression(spec: &ffi::ExpressionSpec, slots: usize) -> Option<PhysicalExprKind<usize>> {
    use ffi::ExpressionOp as Op;
    let operands = spec.operands.as_slice();
    let binary = |op| {
        let [left, right] = *operands else {
            return None;
        };
        Some(PhysicalExprKind::Binary(op, left, right))
    };
    let unary = |node: fn(usize) -> PhysicalExprKind<usize>| {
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
        Op::Input if spec.input < slots && operands.is_empty() => Some(PhysicalExprKind::Input(scalar::InputSlot(spec.input))),
        Op::Constant if operands.is_empty() => Some(PhysicalExprKind::Constant(spec.value.to_native()?)),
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
        Op::InvertBits => unary(PhysicalExprKind::InvertBits),
        Op::NegateInteger => unary(PhysicalExprKind::NegateInteger),
        Op::TryInteger => unary(PhysicalExprKind::TryInteger),
        Op::Eq => compare(Comparison::Eq),
        Op::Ne => compare(Comparison::Ne),
        Op::Lt => compare(Comparison::Lt),
        Op::Le => compare(Comparison::Le),
        Op::Gt => compare(Comparison::Gt),
        Op::Ge => compare(Comparison::Ge),
        Op::NullSafeEq => compare(Comparison::NullSafeEq),
        Op::And => Some(PhysicalExprKind::And(operands.to_vec())),
        Op::Or => Some(PhysicalExprKind::Or(operands.to_vec())),
        Op::Xor if operands.len() >= 2 => Some(PhysicalExprKind::Xor(operands.to_vec())),
        Op::Not => unary(PhysicalExprKind::Not),
        Op::Truth => unary(PhysicalExprKind::Truth),
        Op::IsNull => unary(PhysicalExprKind::IsNull),
        Op::IsNotNull => unary(PhysicalExprKind::IsNotNull),
        Op::IsTrue | Op::IsFalse | Op::IsNotTrue | Op::IsNotFalse => {
            let [input] = *operands else { return None };
            Some(PhysicalExprKind::IsTruth {
                input,
                expected: Truth::from(matches!(spec.op, Op::IsTrue | Op::IsNotTrue)),
                negated: matches!(spec.op, Op::IsNotTrue | Op::IsNotFalse),
            })
        }
        Op::Between | Op::NotBetween => {
            let [input, lower, upper] = *operands else { return None };
            Some(PhysicalExprKind::Between {
                input,
                lower,
                upper,
                collations: [native_collation(spec.text_kind); 2],
                fixed_scales: [None; 2],
                negated: spec.op == Op::NotBetween,
            })
        }
        Op::In | Op::NotIn if operands.len() >= 2 => {
            let (input, members) = operands.split_first()?;
            Some(PhysicalExprKind::In {
                input: *input,
                members: members.to_vec(),
                collation: native_collation(spec.text_kind),
                fixed_scales: Vec::new(),
                negated: spec.op == Op::NotIn,
            })
        }
        Op::FirstNonNull if !operands.is_empty() => Some(PhysicalExprKind::FirstNonNull {
            inputs: operands.to_vec(),
            text_type: text_type(),
        }),
        Op::ByteLength => unary(PhysicalExprKind::ByteLength),
        Op::CharacterLength => unary(PhysicalExprKind::CharacterLength),
        Op::ToDouble => unary(PhysicalExprKind::ToDouble),
        Op::ToFloat => {
            let [input] = *operands else { return None };
            Some(PhysicalExprKind::ToFloat { input, overflow })
        }
        Op::Sqrt => unary(PhysicalExprKind::Sqrt),
        Op::Substring => {
            let (input, position, length) = match *operands {
                [input, position] => (input, position, None),
                [input, position, length] => (input, position, Some(length)),
                _ => return None,
            };
            Some(PhysicalExprKind::Substring {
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
            (!arms.is_empty()).then(|| PhysicalExprKind::Case {
                selector,
                arms,
                otherwise: remainder.first().copied(),
                text_type: text_type(),
                fixed_scales: Vec::new(),
            })
        }
        Op::Concat if !operands.is_empty() => Some(PhysicalExprKind::Concat {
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
            Some(PhysicalExprKind::ToUtf8Text { input, target: text_type()? })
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
            Some(PhysicalExprKind::CastInteger {
                input,
                target,
                overflow,
            })
        }
        Op::ReinterpretSigned | Op::ReinterpretUnsigned => {
            let [input] = *operands else { return None };
            Some(PhysicalExprKind::ReinterpretInteger { input, signed: spec.op == Op::ReinterpretSigned })
        }
        Op::AssignDecimal => {
            let [input] = *operands else { return None };
            Some(PhysicalExprKind::AssignDecimal {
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
                Op::CastEnumSet => PhysicalExprKind::CastEnumSet { input, target: definition, overflow },
                Op::EnumSetToText => PhysicalExprKind::EnumSetToText { input, source: definition, text_type: text_type()? },
                _ => PhysicalExprKind::EnumSetToInner { input, source: definition },
            })
        }
        _ => None,
    }
}

fn instruction(
    spec: &ffi::StatementSpec,
    signals: &[ffi::SignalSpec],
    raised_conditions: &[ffi::ConditionSpec],
    expressions: &[Arc<PhysicalExpr>],
) -> Option<Instruction> {
    let expression = |index: usize| expressions.get(index).cloned();
    let bindings = || spec.bindings.iter().map(|&index| expression(index)).collect::<Option<_>>();
    use ffi::StatementOp as Op;
    Some(match spec.op {
        Op::Assign => Instruction::Assign {
            slot: spec.destination,
            expression: expression(spec.expression)?,
        },
        Op::Evaluate => Instruction::Evaluate(expression(spec.expression)?),
        Op::Branch => Instruction::Branch {
            condition: expression(spec.expression)?,
            otherwise: spec.destination,
        },
        Op::Jump => Instruction::Jump(spec.destination),
        Op::ClearDiagnostics => Instruction::ClearDiagnostics,
        Op::ApplyDeferredWarnings => Instruction::ApplyDeferredWarnings,
        Op::Sql => Instruction::Sql {
            command: spec.sql,
            bindings: bindings()?,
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
                bindings: bindings()?,
                outputs: spec.outputs.clone().into_boxed_slice(),
            }
        }
        Op::Return => Instruction::Return(Some(expression(spec.expression)?)),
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
                mysql_errno: if signal.errno_expression == usize::MAX {
                    None
                } else {
                    Some(expression(signal.errno_expression)?)
                },
                message: if signal.message_expression == usize::MAX {
                    None
                } else {
                    Some(expression(signal.message_expression)?)
                },
                invalid_item_code: signal.invalid_item_code,
            })
        }
        _ => return None,
    })
}

struct PreparedRoutine(Option<Arc<Program>>);

fn call_output_fits(width: u8, target_signed: bool, value: &Value) -> bool {
    IntegerWidth::from_bits(width).is_some_and(|width| {
        let target = if target_signed { IntegerType::Signed(width) } else { IntegerType::Unsigned(width) };
        scalar::cast_integer(target, value, OverflowPolicy::Error).is_ok()
    })
}

fn signed_call_output_fits(width: u8, target_signed: bool, value: i64) -> bool {
    call_output_fits(width, target_signed, &Value::Signed(value))
}

fn unsigned_call_output_fits(width: u8, target_signed: bool, value: u64) -> bool {
    call_output_fits(width, target_signed, &Value::Unsigned(value))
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
        let mut roots = Vec::with_capacity(expressions.len());
        for spec in expressions {
            let kind = expression(spec, slots)?
                .try_map_children(|index| roots.get(index).cloned().ok_or(())).ok()?;
            roots.push(PhysicalExpr::try_new(kind).ok()?);
        }
        let instructions = statements
            .iter()
            .map(|spec| instruction(spec, signals, raised_conditions, &roots))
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
        Program::prepare(instructions, outputs.to_vec(), slots)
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
                scalar::Error::Overflow { .. }
                | scalar::Error::UnsignedOverflow { .. }
                | scalar::Error::SignedSubtractOverflow { .. }
                | scalar::Error::MixedIntegerOverflow { .. }
                | scalar::Error::FloatingOverflow { .. }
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
            Event::Complete(Err(Fault::Scalar(scalar::Error::DivisionByZero))) => {
                Self::new(Kind::DivisionByZero)
            }
            Event::Complete(Err(Fault::Scalar(scalar::Error::InvalidTemporal))) => {
                Self::new(Kind::InvalidTemporal)
            }
            Event::Complete(Err(Fault::Scalar(scalar::Error::UnexpectedTimeZoneTransition))) => {
                Self::new(Kind::UnexpectedTimeZoneTransition)
            }
            Event::Complete(Err(Fault::Scalar(scalar::Error::StringTooLong))) => {
                Self::new(Kind::StringTooLong)
            }
            Event::Complete(Err(Fault::Scalar(scalar::Error::ValueTooLong))) => {
                Self::new(Kind::ValueTooLong)
            }
            Event::Complete(Err(Fault::Scalar(scalar::Error::DataTruncated))) => {
                Self::new(Kind::DataTruncated)
            }
            Event::Complete(Err(Fault::Scalar(
                scalar::Error::NegationOverflow | scalar::Error::BitDivisionOutOfRange,
            ))) => {
                Self::new(Kind::ArithmeticOutOfRange)
            }
            Event::Complete(Err(Fault::Scalar(scalar::Error::Decimal(
                scalar::DecimalError::FloatingSourceOutOfRange,
            )))) => Self::new(Kind::NumericOverflow),
            Event::Complete(Err(Fault::Scalar(
                scalar::Error::SignedOutOfRange { .. }
                | scalar::Error::UnsignedOutOfRange { .. }
                | scalar::Error::IntegerDomainOutOfRange
                | scalar::Error::FloatOutOfRange
                | scalar::Error::Decimal(scalar::DecimalError::OutOfRange),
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
        scalar::EvalContext { time_zone: None, statement_timestamp: Some(statement_timestamp), ..scalar::EvalContext::default() },
    )
        .map_or_else(|_| ffi::StepResult::new(ffi::StepKind::Invalid), Into::into)
}

impl ffi::ObTimeZoneInfo {
    fn offset_at(&self, seconds: i64, from_utc: bool) -> Result<i32, row_data::Error> {
        let mut offset = 0;
        match ffi::time_zone_offset(self, seconds, from_utc, &mut offset) {
            ffi::TimeZoneLookup::Found => Ok(offset),
            ffi::TimeZoneLookup::InvalidLocalTime => Err(row_data::Error::InvalidTemporal),
            _ => Err(row_data::Error::TypeMismatch),
        }
    }
}

impl row_data::TimestampTimeZone for ffi::ObTimeZoneInfo {
    fn offset_at_utc(&self, seconds: i64) -> Result<i32, row_data::Error> {
        self.offset_at(seconds, true)
    }

    fn offset_at_local(&self, seconds: i64) -> Result<i32, row_data::Error> {
        self.offset_at(seconds, false)
    }
}

fn step_with_time_zone(
    runtime: &mut Runtime, frame: u64, budget: usize, statement_timestamp: i64, zone: &ffi::ObTimeZoneInfo,
) -> ffi::StepResult {
    runtime.step_with_context(
        FrameId(frame), budget,
        scalar::EvalContext { time_zone: Some(zone), statement_timestamp: Some(statement_timestamp), ..scalar::EvalContext::default() },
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
    time_zone: Option<&dyn scalar::TimestampTimeZone>,
) -> ffi::StepResult {
    let request = RequestId { frame: FrameId(frame), ordinal };
    let context = scalar::EvalContext { time_zone, statement_timestamp: Some(statement_timestamp), ..scalar::EvalContext::default() };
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

fn read_stored_trigger(sql: &[u8], mode: ffi::StoredTextMode, bounds: ffi::StoredStackBounds) -> ffi::StoredTriggerText {
    use ffi::StoredTextStatus as Status;
    let sql = &sql[..parser::normalized_sql_length(sql)];
    let mut result = ffi::StoredTriggerText {
        status: Status::Empty,
        table_start: 0,
        table_end: 0,
        body_start: 0,
        body_end: 0,
        error_start: 0,
        error_end: 0,
        source: Vec::new(),
    };
    if sql.is_empty() {
        return result;
    }
    let (mode, bounds) = stored_parse_options(mode, bounds);
    match parser::parse(sql, mode, parser::ParseMode::Trigger, bounds) {
        Ok(parsed) => {
            let source = parsed.expanded_sql();
            result.source.extend_from_slice(if source.is_empty() { sql } else { source });
            if let Some((table, body)) = parsed.root().stored_trigger_spans() {
                result.table_start = table.start;
                result.table_end = table.end;
                result.body_start = body.start;
                result.body_end = body.end;
                result.status = Status::Ok;
            } else {
                result.status = Status::Invalid;
            }
        }
        Err(error) => {
            result.error_start = error.diagnostic.span.start;
            result.error_end = error.diagnostic.span.end;
            result.source = error.expanded_sql;
            if result.source.is_empty() {
                result.source.extend_from_slice(sql);
            }
            result.status = if error.kind == parser::ParseErrorKind::StackLimit {
                Status::StackLimit
            } else {
                Status::Invalid
            };
        }
    }
    result
}

fn stored_parse_options(mode: ffi::StoredTextMode, bounds: ffi::StoredStackBounds) -> (parser::SqlMode, parser::StackBounds) {
    let mode = parser::SqlMode {
        ansi_quotes: mode.ansi_quotes,
        no_backslash_escapes: mode.no_backslash_escapes,
        pipes_as_concat: mode.pipes_as_concat,
        high_not_precedence: mode.high_not_precedence,
        real_as_float: mode.real_as_float,
    };
    let bounds = parser::StackBounds { low: bounds.low, high: bounds.high };
    (mode, bounds)
}

fn read_routine_display(sql: &[u8], mode: ffi::StoredTextMode, bounds: ffi::StoredStackBounds) -> ffi::RoutineDisplayText {
    use ffi::StoredTextStatus as Status;
    let (mode, bounds) = stored_parse_options(mode, bounds);
    match crate::routine_display::read(sql, mode, bounds) {
        Ok(text) => ffi::RoutineDisplayText {
            has_parameters: text.has_parameters, is_function: text.is_function,
            enum_members: text.enum_members.into_iter().map(|value| ffi::RoutineEnumMember { value }).collect(),
            status: Status::Ok, parameters: text.parameters, body: text.body, geometry: text.geometry,
            error_start: 0, error_end: 0, error_source: Vec::new(),
        },
        Err(error) => ffi::RoutineDisplayText {
            status: if error.kind == parser::ParseErrorKind::StackLimit { Status::StackLimit } else { Status::Invalid },
            has_parameters: false, is_function: false, enum_members: Vec::new(),
            parameters: Vec::new(), body: Vec::new(), geometry: 31,
            error_start: error.diagnostic.span.start, error_end: error.diagnostic.span.end,
            error_source: if error.expanded_sql.is_empty() { sql.to_vec() } else { error.expanded_sql },
        },
    }
}


fn validate_statistics_method(sql: &[u8], mode: ffi::StoredTextMode, bounds: ffi::StoredStackBounds) -> ffi::StoredTextStatus {
    let (mode, bounds) = stored_parse_options(mode, bounds);
    match parser::parse(&sql[..parser::normalized_sql_length(sql)], mode, parser::ParseMode::Statistics, bounds) {
        Ok(_) => ffi::StoredTextStatus::Ok,
        Err(error) if error.kind == parser::ParseErrorKind::StackLimit => ffi::StoredTextStatus::StackLimit,
        Err(_) => ffi::StoredTextStatus::Invalid,
    }
}
