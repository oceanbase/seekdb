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

use sql_types::{IntegerType::{Signed, Unsigned}, IntegerWidth::{Bits8, Bits16, Bits24, Bits32, Bits64}};
use crate::types::ScalarType;
use crate::values::values_column_name;
use crate::{
    integral_literal_precision, TemporalConversionError, TemporalConverter, TemporalKind, TemporalValue,
};

#[cxx::bridge(namespace = "oceanbase::sql::binding")]
pub(crate) mod ffi {
    enum TemporalLiteralKind {
        Date,
        Time,
        DateTime,
        MysqlDate,
        MysqlDateTime,
    }

    enum TemporalConversionStatus {
        Value,
        InvalidValue,
        Error,
    }

    struct TemporalConversion {
        status: TemporalConversionStatus,
        value: i64,
        scale: i16,
        error: i32,
    }

    enum CatalogScalar {
        Signed8,
        Signed16,
        Signed24,
        Signed32,
        Signed64,
        Unsigned8,
        Unsigned16,
        Unsigned24,
        Unsigned32,
        Unsigned64,
        Float32,
        Float64,
        UnsignedFloat32,
        UnsignedFloat64,
        Decimal,
        UnsignedDecimal,
        CompactDecimal,
        DateTime,
        Timestamp,
        Date,
        Time,
        Year,
        MysqlDate,
        MysqlDateTime,
        Character,
        Varchar,
        TinyText,
        Text,
        MediumText,
        LongText,
        Bit,
        Json,
        HexString,
        DenseVector,
        SparseVector,
        Unsupported,
        Enum,
        Set,
    }

    struct CollectionColumnType {
        scalar: CatalogScalar,
        collection_width: u32,
        array_depth: u8,
        map_key_scalar: CatalogScalar,
        map_key_width: u32,
    }

    enum ApproximateFunction {
        Unsupported,
        Distance,
        InnerProduct,
    }

    enum ApproximateOperand {
        Constant,
        Column,
        Unsupported,
        Missing,
    }

    enum ApproximateSortStatus {
        NeedsResolvedExpression,
        Bound,
        MultipleOrderItems,
        UnsupportedFunction,
        UnsupportedOperand,
        MissingOperand,
        MissingConstant,
    }

    struct ApproximateSortBinding {
        status: ApproximateSortStatus,
        operand_prefix: usize,
        can_use_index: bool,
    }

    enum GeneratedSourceKind {
        View,
        Temp,
        AnonymousView,
        Function,
        Values,
    }

    struct OccupiedSourceName<'sql> {
        name: &'sql [u8],
    }

    struct GeneratedSourceName {
        id: i64,
        name: Vec<u8>,
    }

    enum StringWidthClass {
        Varchar,
        Text,
        LongText,
    }

    struct Base64ResultLayout {
        length: i32,
        lob: bool,
    }

    enum DecimalAssignmentStatus {
        Assigned,
        OutOfRange,
        InvalidTarget,
    }

    struct DecimalAssignmentResult {
        status: DecimalAssignmentStatus,
        bytes: Vec<u8>,
        truncated: bool,
    }

    enum NameCaseCollation {
        Catalog,
        Unknown,
        Binary,
        General,
        Elide,
    }

    enum CheckConstraintKind {
        Expression,
        NotNull,
        Other,
    }

    enum CheckConstraintValidation {
        Unvalidated,
        Validated,
        Other,
    }

    enum DeleteTargetAction {
        Unique,
        UseDefaultDatabase,
        NoDatabase,
        Unknown,
    }

    enum ColumnDefaultMode {
        Declared,
        TypeValue,
        Missing,
    }

    enum TimestampDefaultMode {
        Declared,
        Zero,
        Null,
    }

    enum InsertColumnReferenceDefaultMode {
        Declared,
        TypeValue,
        Timestamp,
        Generated,
    }

    struct InsertDefaultColumnFacts {
        generated: bool,
        required: bool,
        auto_increment: bool,
        hidden_increment: bool,
        has_value: bool,
        has_type: bool,
        enum_type: bool,
    }

    enum OmittedInsertDefaultMode {
        Declared,
        Generated,
        TypeValue,
        WarnAndUseTypeValue,
        Missing,
        MissingType,
    }

    enum CheckConstraintAction {
        Skip,
        DisabledValidated,
        Bind,
    }

    struct CheckConstraintBinding {
        action: CheckConstraintAction,
        optimizer_flags: u8,
    }

    unsafe extern "C++" {
        include!("rust/sql/binding/include/temporal_converter.h");
        fn convert_temporal_literal(
            kind: TemporalLiteralKind,
            text: &[u8],
            sql_mode: u64,
        ) -> TemporalConversion;
    }

    struct SchemaExpressionStackBounds { low: usize, high: usize }
    struct SchemaExpressionSqlMode {
        ansi_quotes: bool,
        no_backslash_escapes: bool,
        pipes_as_concat: bool,
        high_not_precedence: bool,
        real_as_float: bool,
    }
    enum PartitionOp {
        Column, Integer, Unsigned, Decimal, Double, String, NationalString, Binary, Null, Boolean,
        Date, Time, Timestamp, DateUnit, Tuple, Call, Add, Subtract, Multiply, IntegerDivide, Modulo,
        Positive, Negative, LogicalNot, BitwiseNot,
        Divide, BitOr, BitAnd, BitXor, ShiftLeft, ShiftRight, Concat, Equal, NullSafeEqual, NotEqual, Less, LessEqual, Greater, GreaterEqual, LogicalAnd, LogicalOr, LogicalXor,
        SimpleCase, SearchedCase, Is, IsNot, CastSigned, CastUnsigned, CastDecimal, CastFloat, CastDouble,
        CastJson, CastDate, CastTime, CastDateTime, CastYear, CastChar, CastBinary, CastVarBinary,
    }
    #[derive(Default)]
    struct SchemaCastType { length: i32, precision: i16, scale: i16 }
    struct PartitionStep {
        cast: SchemaCastType,
        operation: PartitionOp,
        arity: usize,
        integer: u64,
        value: Vec<u8>,
        charset: String,
    }
    enum PartitionProgramStatus { Ok, Syntax, StackLimit, InvalidExpression, OutOfMemory }
    struct PartitionProgram {
        status: PartitionProgramStatus,
        steps: Vec<PartitionStep>,
    }

    enum GeneratedDependencyStatus { Ok, Syntax, StackLimit, QualifiedColumn, MissingColumn }
    #[repr(u8)]
    enum GeneratedColumnRole {
        Ordinary,
        Multivalue,
        VectorId,
        VectorType,
        Vector,
        VectorScn,
        VectorKey,
        VectorData,
        VectorChunk,
        IvfCenterId,
        IvfCenterVector,
        IvfDataVector,
        IvfMetaId,
        IvfMetaVector,
        IvfPqCenterId,
        IvfPqCenterIds,
        SparseDimension,
        SparseValue,
        WordSegment,
        WordCount,
        DocumentLength,
        Spatial,
    }

    struct GeneratedDependencies {
        role: GeneratedColumnRole,
        columns: Vec<String>,
        function: String,
        json_query: bool,
        status: GeneratedDependencyStatus,
        error_source: Vec<u8>,
        error_start: usize,
        error_end: usize,
    }

    enum IndexExpressionKind {
        Ordinary,
        CastArray,
        JsonQueryScalar,
        JsonQueryArray,
    }

    extern "Rust" {
        fn classify_index_expression(expression: &[u8], max_bytes: usize) -> IndexExpressionKind;
        fn multivalue_array_definition(scalar: &[u8], max_bytes: usize) -> Vec<u8>;
        fn matches_multivalue_array_definition(scalar: &[u8], array: &[u8], max_bytes: usize) -> bool;
        fn generated_dependencies(source: &[u8], bounds: SchemaExpressionStackBounds) -> GeneratedDependencies;
        fn compile_schema_column(source: &[u8], mode: SchemaExpressionSqlMode, bounds: SchemaExpressionStackBounds) -> PartitionProgram;
        fn compile_stored_partition(source: &[u8], explicit_key: bool, mode: SchemaExpressionSqlMode,
                                    bounds: SchemaExpressionStackBounds) -> PartitionProgram;

        fn plan_omitted_insert_default(
            column: InsertDefaultColumnFacts, ddl: bool, strict: bool, ignore: bool,
        ) -> OmittedInsertDefaultMode;
        fn plan_default_function(
            auto_increment: bool, timestamp: bool, enum_type: bool, required: bool, default_is_null: bool,
        ) -> ColumnDefaultMode;
        fn plan_timestamp_default(current_timestamp: bool, required: bool) -> TimestampDefaultMode;
        fn plan_assignment_default(
            auto_increment: bool, timestamp: bool, has_expression: bool,
            enum_type: bool, required: bool, default_is_null: bool, strict: bool,
        ) -> ColumnDefaultMode;
        fn plan_insert_column_reference_default(
            generated: bool, timestamp: bool, auto_increment: bool, required: bool,
        ) -> InsertColumnReferenceDefaultMode;
        fn classify_delete_target(
            matches: usize, qualified: bool, has_default_database: bool,
        ) -> DeleteTargetAction;
        fn plan_check_constraint(
            kind: CheckConstraintKind, enabled: bool, validation: CheckConstraintValidation,
            rely: bool, for_optimizer: bool,
        ) -> CheckConstraintBinding;
        fn plan_name_case_collation(
            name: &[u8], known_case_mode: bool, case_sensitive: bool, system_view: bool,
        ) -> NameCaseCollation;
        fn assign_insert_decimal(
            coefficient: &[u8],
            scale: u8,
            precision: u8,
            target_scale: u8,
            clamp: bool,
        ) -> DecimalAssignmentResult;
        fn integral_literal_precision(
            token_length: i16,
            infer_decimal_integer: bool,
            arithmetic: bool,
            minimum: i16,
        ) -> i16;
        fn classify_resolved_approximate_sort(
            order_count: usize, function: ApproximateFunction, operands: &[ApproximateOperand],
        ) -> ApproximateSortBinding;
        fn classify_collection_column(type_name: &[u8]) -> CollectionColumnType;
        fn classify_string_width(width: i64) -> StringWidthClass;
        fn export_set_width(on_width: i32, off_width: i32, separator_width: i32) -> i32;
        fn unhex_declared_width(width: i32) -> i32;
        fn base64_result_layout(payload_width: i64, character_width: i64, encode: bool) -> Base64ResultLayout;
        fn character_code_precision(is_ord: bool) -> i16;
        fn character_constructor_width(value_count: usize) -> i32;
        fn collation_label_width(character_width: i64) -> i32;
        fn substring_declared_width(width: i64, start: i64, count: i64) -> i64;
        fn decoded_padding_width(source: &[u8], padding: &[u8], count: i64, packet_limit: i64, binary: bool) -> i64;
        fn allocate_source_name(kind: GeneratedSourceKind, last_id: i64,
                                occupied: &[OccupiedSourceName<'_>]) -> GeneratedSourceName;
        fn values_column_name(index: usize) -> Vec<u8>;
    }
}

fn plan_omitted_insert_default(
    column: ffi::InsertDefaultColumnFacts, ddl: bool, strict: bool, ignore: bool,
) -> ffi::OmittedInsertDefaultMode {
    use crate::defaults::{InsertDefaultColumn, OmittedInsertDefault};
    let column = InsertDefaultColumn {
        generated: column.generated,
        required: column.required,
        auto_increment: column.auto_increment,
        hidden_increment: column.hidden_increment,
        has_value: column.has_value,
        enum_type: column.has_type.then_some(column.enum_type),
    };
    match crate::defaults::omitted_insert_default(column, ddl, strict, ignore) {
        OmittedInsertDefault::Declared => ffi::OmittedInsertDefaultMode::Declared,
        OmittedInsertDefault::Generated => ffi::OmittedInsertDefaultMode::Generated,
        OmittedInsertDefault::TypeValue => ffi::OmittedInsertDefaultMode::TypeValue,
        OmittedInsertDefault::WarnAndUseTypeValue => ffi::OmittedInsertDefaultMode::WarnAndUseTypeValue,
        OmittedInsertDefault::Missing => ffi::OmittedInsertDefaultMode::Missing,
        OmittedInsertDefault::MissingType => ffi::OmittedInsertDefaultMode::MissingType,
    }
}

fn plan_default_function(
    auto_increment: bool, timestamp: bool, enum_type: bool, required: bool, default_is_null: bool,
) -> ffi::ColumnDefaultMode {
    column_default_mode(crate::defaults::column_default(
        auto_increment, timestamp, enum_type, required, default_is_null,
    ))
}

fn plan_timestamp_default(current_timestamp: bool, required: bool) -> ffi::TimestampDefaultMode {
    use crate::defaults::TimestampDefault;
    use ffi::TimestampDefaultMode as Mode;
    match crate::defaults::timestamp_default(current_timestamp, required) {
        TimestampDefault::Declared => Mode::Declared,
        TimestampDefault::Zero => Mode::Zero,
        TimestampDefault::Null => Mode::Null,
    }
}

fn plan_assignment_default(
    auto_increment: bool, timestamp: bool, has_expression: bool,
    enum_type: bool, required: bool, default_is_null: bool, strict: bool,
) -> ffi::ColumnDefaultMode {
    column_default_mode(crate::defaults::assignment_default(
        auto_increment, timestamp, has_expression, enum_type, required, default_is_null, strict,
    ))
}

fn column_default_mode(mode: crate::defaults::ColumnDefault) -> ffi::ColumnDefaultMode {
    use crate::defaults::ColumnDefault;
    match mode {
        ColumnDefault::Declared => ffi::ColumnDefaultMode::Declared,
        ColumnDefault::TypeValue => ffi::ColumnDefaultMode::TypeValue,
        ColumnDefault::Missing => ffi::ColumnDefaultMode::Missing,
    }
}

fn plan_insert_column_reference_default(
    generated: bool, timestamp: bool, auto_increment: bool, required: bool,
) -> ffi::InsertColumnReferenceDefaultMode {
    use crate::defaults::InsertColumnReferenceDefault;
    use ffi::InsertColumnReferenceDefaultMode as Mode;
    match crate::defaults::insert_column_reference_default(generated, timestamp, auto_increment, required) {
        InsertColumnReferenceDefault::Declared => Mode::Declared,
        InsertColumnReferenceDefault::TypeValue => Mode::TypeValue,
        InsertColumnReferenceDefault::Timestamp => Mode::Timestamp,
        InsertColumnReferenceDefault::Generated => Mode::Generated,
    }
}

fn classify_delete_target(
    matches: usize, qualified: bool, has_default_database: bool,
) -> ffi::DeleteTargetAction {
    use crate::delete::DeleteTargetAction;
    match crate::delete::classify_delete_target(matches, qualified, has_default_database) {
        DeleteTargetAction::Unique => ffi::DeleteTargetAction::Unique,
        DeleteTargetAction::UseDefaultDatabase => ffi::DeleteTargetAction::UseDefaultDatabase,
        DeleteTargetAction::NoDatabase => ffi::DeleteTargetAction::NoDatabase,
        DeleteTargetAction::Unknown => ffi::DeleteTargetAction::Unknown,
    }
}

fn plan_check_constraint(
    kind: ffi::CheckConstraintKind,
    enabled: bool,
    validation: ffi::CheckConstraintValidation,
    rely: bool,
    for_optimizer: bool,
) -> ffi::CheckConstraintBinding {
    use crate::constraint::{CheckKind, CheckPlan, Validation};
    let kind = match kind {
        ffi::CheckConstraintKind::Expression => CheckKind::Expression,
        ffi::CheckConstraintKind::NotNull => CheckKind::NotNull,
        _ => CheckKind::Other,
    };
    let validation = match validation {
        ffi::CheckConstraintValidation::Unvalidated => Validation::Unvalidated,
        ffi::CheckConstraintValidation::Validated => Validation::Validated,
        _ => Validation::Other,
    };
    use ffi::CheckConstraintAction as Action;
    let (action, optimizer_flags) = match crate::constraint::plan_check(kind, enabled, validation, rely, for_optimizer) {
        CheckPlan::Skip => (Action::Skip, 0),
        CheckPlan::DisabledValidated => (Action::DisabledValidated, 0),
        CheckPlan::Bind { optimizer_flags } => (Action::Bind, optimizer_flags),
    };
    ffi::CheckConstraintBinding { action, optimizer_flags }
}

fn plan_name_case_collation(
    name: &[u8],
    known_case_mode: bool,
    case_sensitive: bool,
    system_view: bool,
) -> ffi::NameCaseCollation {
    use crate::scalar::NameCaseCollation;
    match crate::scalar::name_case_collation(name, known_case_mode.then_some(case_sensitive), system_view) {
        NameCaseCollation::Catalog => ffi::NameCaseCollation::Catalog,
        NameCaseCollation::Unknown => ffi::NameCaseCollation::Unknown,
        NameCaseCollation::Binary => ffi::NameCaseCollation::Binary,
        NameCaseCollation::General => ffi::NameCaseCollation::General,
        NameCaseCollation::Elide => ffi::NameCaseCollation::Elide,
    }
}

fn allocate_source_name(
    kind: ffi::GeneratedSourceKind,
    last_id: i64,
    occupied: &[ffi::OccupiedSourceName<'_>],
) -> ffi::GeneratedSourceName {
    use crate::sources::GeneratedSourceKind;
    let kind = match kind {
        ffi::GeneratedSourceKind::View => GeneratedSourceKind::View,
        ffi::GeneratedSourceKind::Temp => GeneratedSourceKind::Temp,
        ffi::GeneratedSourceKind::AnonymousView => GeneratedSourceKind::AnonymousView,
        ffi::GeneratedSourceKind::Function => GeneratedSourceKind::Function,
        ffi::GeneratedSourceKind::Values => GeneratedSourceKind::Values,
        _ => return ffi::GeneratedSourceName { id: last_id, name: Vec::new() },
    };
    match kind.allocate(last_id, |candidate| {
        occupied.iter().any(|item| item.name.eq_ignore_ascii_case(candidate))
    }) {
        Some((id, name)) => ffi::GeneratedSourceName { id, name },
        None => ffi::GeneratedSourceName { id: last_id, name: Vec::new() },
    }
}

pub struct RuntimeTemporalConverter {
    sql_mode: u64,
}

impl RuntimeTemporalConverter {
    pub fn new(sql_mode: u64) -> Self {
        Self { sql_mode }
    }
}

impl From<TemporalKind> for ffi::TemporalLiteralKind {
    fn from(kind: TemporalKind) -> Self {
        match kind {
            TemporalKind::Date => Self::Date,
            TemporalKind::Time => Self::Time,
            TemporalKind::DateTime => Self::DateTime,
            TemporalKind::MysqlDate => Self::MysqlDate,
            TemporalKind::MysqlDateTime => Self::MysqlDateTime,
        }
    }
}

impl TemporalConverter for RuntimeTemporalConverter {
    fn convert(&self, kind: TemporalKind, text: &[u8]) -> Result<TemporalValue, TemporalConversionError> {
        let result = ffi::convert_temporal_literal(kind.into(), text, self.sql_mode);
        match result.status {
            ffi::TemporalConversionStatus::Value => Ok(TemporalValue::Valid {
                value: result.value,
                scale: result.scale,
            }),
            ffi::TemporalConversionStatus::InvalidValue => Ok(TemporalValue::Invalid),
            _ => Err(TemporalConversionError::System(result.error)),
        }
    }
}

fn assign_insert_decimal(
    coefficient: &[u8],
    scale: u8,
    precision: u8,
    target_scale: u8,
    clamp: bool,
) -> ffi::DecimalAssignmentResult {
    use sql_decimal::{AssignmentContext, AssignmentMode, Decimal, DecimalType, assign_decimal};
    use ffi::DecimalAssignmentStatus;
    let Ok(target) = DecimalType::new(precision, target_scale) else {
        return ffi::DecimalAssignmentResult {
            status: DecimalAssignmentStatus::InvalidTarget,
            bytes: Vec::new(),
            truncated: false,
        };
    };
    let input = Decimal::from_storage_coefficient(coefficient, scale);
    let assigned = assign_decimal(Some(&input), target, AssignmentContext {
        mode: if clamp { AssignmentMode::Clamp } else { AssignmentMode::Strict },
        warn_on_truncation: true,
    });
    let (status, bytes) = match assigned.value {
        Ok(Some(value)) => (DecimalAssignmentStatus::Assigned, value.storage_coefficient()),
        _ => (DecimalAssignmentStatus::OutOfRange, Vec::new()),
    };
    ffi::DecimalAssignmentResult { status, bytes, truncated: assigned.warning.is_some() }
}

fn classify_string_width(width: i64) -> ffi::StringWidthClass {
    use crate::scalar::StringWidthClass;

    match StringWidthClass::classify(width) {
        StringWidthClass::Varchar => ffi::StringWidthClass::Varchar,
        StringWidthClass::Text => ffi::StringWidthClass::Text,
        StringWidthClass::LongText => ffi::StringWidthClass::LongText,
    }
}

fn decoded_padding_width(source: &[u8], padding: &[u8], count: i64, packet_limit: i64, binary: bool) -> i64 {
    crate::scalar::decoded_padding_width(source, padding, count, packet_limit, binary).unwrap_or(-1)
}

fn export_set_width(on_width: i32, off_width: i32, separator_width: i32) -> i32 {
    crate::scalar::export_set_width(on_width, off_width, separator_width)
}

fn character_code_precision(is_ord: bool) -> i16 {
    crate::scalar::character_code_precision(is_ord)
}

fn character_constructor_width(value_count: usize) -> i32 {
    crate::scalar::character_constructor_width(value_count)
}

fn collation_label_width(character_width: i64) -> i32 {
    crate::scalar::collation_label_width(character_width)
}

fn unhex_declared_width(width: i32) -> i32 {
    crate::scalar::unhex_declared_width(width)
}

fn base64_result_layout(payload_width: i64, character_width: i64, encode: bool) -> ffi::Base64ResultLayout {
    let (length, lob) = crate::scalar::base64_result_layout(payload_width, character_width, encode);
    ffi::Base64ResultLayout { length, lob }
}

fn substring_declared_width(width: i64, start: i64, count: i64) -> i64 {
    crate::scalar::substring_declared_width(width, start, count)
}

fn encode_collection_element(element: crate::types::ArrayElement) -> (ffi::CatalogScalar, u32) {
    use crate::types::ArrayElement;
    use ffi::CatalogScalar as Scalar;
    let scalar = match element {
        ArrayElement::Varchar(width) => return (Scalar::Varchar, width),
        ArrayElement::Vector(dimensions) => return (Scalar::DenseVector, u32::from(dimensions)),
        ArrayElement::Integer(Signed(Bits8)) => Scalar::Signed8,
        ArrayElement::Integer(Signed(Bits16)) => Scalar::Signed16,
        ArrayElement::Integer(Signed(Bits24)) => Scalar::Signed24,
        ArrayElement::Integer(Signed(Bits32)) => Scalar::Signed32,
        ArrayElement::Integer(Signed(Bits64)) => Scalar::Signed64,
        ArrayElement::Integer(Unsigned(Bits8)) => Scalar::Unsigned8,
        ArrayElement::Integer(Unsigned(Bits16)) => Scalar::Unsigned16,
        ArrayElement::Integer(Unsigned(Bits24)) => Scalar::Unsigned24,
        ArrayElement::Integer(Unsigned(Bits32)) => Scalar::Unsigned32,
        ArrayElement::Integer(Unsigned(Bits64)) => Scalar::Unsigned64,
        ArrayElement::Float32 => Scalar::Float32,
        ArrayElement::Float64 => Scalar::Float64,
        ArrayElement::UnsignedFloat32 => Scalar::UnsignedFloat32,
        ArrayElement::UnsignedFloat64 => Scalar::UnsignedFloat64,
    };
    (scalar, 0)
}

fn classify_collection_column(type_name: &[u8]) -> ffi::CollectionColumnType {
    use ffi::CatalogScalar as Scalar;
    let (scalar, collection_width, array_depth, key) = match crate::types::collection_column_type(type_name) {
        Some(ScalarType::DenseVector(dimensions)) => (Scalar::DenseVector, u32::from(dimensions), 0, None),
        Some(ScalarType::SparseVector) => (Scalar::SparseVector, 0, 0, None),
        Some(ScalarType::Array { element, depth }) => {
            let (scalar, width) = encode_collection_element(element);
            (scalar, width, depth, None)
        }
        Some(ScalarType::Map { key, value, value_depth }) => {
            let (scalar, width) = encode_collection_element(value);
            (scalar, width, value_depth, Some(key))
        }
        _ => (Scalar::Unsupported, 0, 0, None),
    };
    let (map_key_scalar, map_key_width) = key.map_or((Scalar::Unsupported, 0), encode_collection_element);
    ffi::CollectionColumnType { scalar, collection_width, array_depth, map_key_scalar, map_key_width }
}

fn encode_approximate_sort(sort: Option<crate::vector::ApproximateSort>) -> ffi::ApproximateSortBinding {
    use crate::vector::ApproximateSortStatus as Status;
    use ffi::ApproximateSortStatus as Encoded;
    let Some(sort) = sort else {
        return ffi::ApproximateSortBinding {
            status: Encoded::NeedsResolvedExpression,
            operand_prefix: 0,
            can_use_index: false,
        };
    };
    ffi::ApproximateSortBinding {
        status: match sort.status {
            Status::Bound => Encoded::Bound,
            Status::MultipleOrderItems => Encoded::MultipleOrderItems,
            Status::UnsupportedFunction => Encoded::UnsupportedFunction,
            Status::UnsupportedOperand => Encoded::UnsupportedOperand,
            Status::MissingOperand => Encoded::MissingOperand,
            Status::MissingConstant => Encoded::MissingConstant,
        },
        operand_prefix: sort.operand_prefix,
        can_use_index: sort.can_use_index,
    }
}

fn classify_resolved_approximate_sort(
    order_count: usize,
    function: ffi::ApproximateFunction,
    operands: &[ffi::ApproximateOperand],
) -> ffi::ApproximateSortBinding {
    use crate::vector::{ApproximateFunction, ApproximateOperand};
    let function = match function {
        ffi::ApproximateFunction::Distance => ApproximateFunction::Distance,
        ffi::ApproximateFunction::InnerProduct => ApproximateFunction::InnerProduct,
        _ => ApproximateFunction::Unsupported,
    };
    let operands = operands.iter().map(|operand| match *operand {
        ffi::ApproximateOperand::Constant => ApproximateOperand::Constant,
        ffi::ApproximateOperand::Column => ApproximateOperand::Column,
        ffi::ApproximateOperand::Unsupported => ApproximateOperand::Unsupported,
        _ => ApproximateOperand::Missing,
    });
    encode_approximate_sort(Some(crate::vector::classify_approximate_sort(order_count, function, operands)))
}

impl From<ffi::SchemaExpressionSqlMode> for parser::SqlMode {
    fn from(mode: ffi::SchemaExpressionSqlMode) -> Self {
        Self {
            ansi_quotes: mode.ansi_quotes,
            no_backslash_escapes: mode.no_backslash_escapes,
            pipes_as_concat: mode.pipes_as_concat,
            high_not_precedence: mode.high_not_precedence,
            real_as_float: mode.real_as_float,
        }
    }
}

impl From<ffi::SchemaExpressionStackBounds> for parser::StackBounds {
    fn from(bounds: ffi::SchemaExpressionStackBounds) -> Self {
        Self { low: bounds.low, high: bounds.high }
    }
}

impl From<crate::schema_expression::Op> for ffi::PartitionOp {
    fn from(op: crate::schema_expression::Op) -> Self {
        use crate::schema_expression::Op;
        match op {
            Op::Column => Self::Column,
            Op::Integer => Self::Integer,
            Op::Unsigned => Self::Unsigned,
            Op::Decimal => Self::Decimal,
            Op::Double => Self::Double,
            Op::String => Self::String,
            Op::NationalString => Self::NationalString,
            Op::Binary => Self::Binary,
            Op::Null => Self::Null,
            Op::Boolean => Self::Boolean,
            Op::Date => Self::Date,
            Op::Time => Self::Time,
            Op::Timestamp => Self::Timestamp,
            Op::DateUnit => Self::DateUnit,
            Op::Tuple => Self::Tuple,
            Op::Call => Self::Call,
            Op::Add => Self::Add,
            Op::Subtract => Self::Subtract,
            Op::Multiply => Self::Multiply,
            Op::IntegerDivide => Self::IntegerDivide,
            Op::Modulo => Self::Modulo,
            Op::Positive => Self::Positive,
            Op::Negative => Self::Negative,
            Op::LogicalNot => Self::LogicalNot,
            Op::BitwiseNot => Self::BitwiseNot,
            Op::Divide => Self::Divide,
            Op::BitOr => Self::BitOr,
            Op::BitAnd => Self::BitAnd,
            Op::BitXor => Self::BitXor,
            Op::ShiftLeft => Self::ShiftLeft,
            Op::ShiftRight => Self::ShiftRight,
            Op::Concat => Self::Concat,
            Op::Equal => Self::Equal,
            Op::NullSafeEqual => Self::NullSafeEqual,
            Op::NotEqual => Self::NotEqual,
            Op::Less => Self::Less,
            Op::LessEqual => Self::LessEqual,
            Op::Greater => Self::Greater,
            Op::GreaterEqual => Self::GreaterEqual,
            Op::LogicalAnd => Self::LogicalAnd,
            Op::LogicalOr => Self::LogicalOr,
            Op::LogicalXor => Self::LogicalXor,
            Op::SimpleCase => Self::SimpleCase,
            Op::SearchedCase => Self::SearchedCase,
            Op::Is => Self::Is,
            Op::IsNot => Self::IsNot,
            Op::CastSigned => Self::CastSigned,
            Op::CastUnsigned => Self::CastUnsigned,
            Op::CastDecimal => Self::CastDecimal,
            Op::CastFloat => Self::CastFloat,
            Op::CastDouble => Self::CastDouble,
            Op::CastJson => Self::CastJson,
            Op::CastDate => Self::CastDate,
            Op::CastTime => Self::CastTime,
            Op::CastDateTime => Self::CastDateTime,
            Op::CastYear => Self::CastYear,
            Op::CastChar => Self::CastChar,
            Op::CastBinary => Self::CastBinary,
            Op::CastVarBinary => Self::CastVarBinary,
        }
    }
}

fn schema_expression_program(
    result: Result<Vec<crate::schema_expression::PartitionStep>, crate::schema_expression::Error>,
) -> ffi::PartitionProgram {
    use crate::schema_expression::Error;
    use ffi::PartitionProgramStatus as Status;

    let steps = match result {
        Ok(steps) => steps,
        Err(error) => {
            let status = match error {
                Error::Syntax => Status::Syntax,
                Error::StackLimit => Status::StackLimit,
                Error::InvalidExpression => Status::InvalidExpression,
                Error::OutOfMemory => Status::OutOfMemory,
            };
            return ffi::PartitionProgram { status, steps: Vec::new() };
        }
    };
    ffi::PartitionProgram {
        status: Status::Ok,
        steps: steps.into_iter().map(|step| ffi::PartitionStep {
            cast: ffi::SchemaCastType {
                length: step.cast.length,
                precision: step.cast.precision,
                scale: step.cast.scale,
            },
            operation: step.operation.into(),
            arity: step.arity,
            integer: step.integer,
            value: step.value,
            charset: step.charset,
        }).collect(),
    }
}

fn compile_schema_column(
    source: &[u8],
    mode: ffi::SchemaExpressionSqlMode,
    bounds: ffi::SchemaExpressionStackBounds,
) -> ffi::PartitionProgram {
    schema_expression_program(
        crate::schema_expression::compile_schema_column(source, mode.into(), bounds.into()),
    )
}

fn compile_stored_partition(
    source: &[u8],
    explicit_key: bool,
    mode: ffi::SchemaExpressionSqlMode,
    bounds: ffi::SchemaExpressionStackBounds,
) -> ffi::PartitionProgram {
    schema_expression_program(crate::schema_expression::compile_stored_partition(
        source, explicit_key, mode.into(), bounds.into(),
    ))
}

fn generated_dependencies(source: &[u8], bounds: ffi::SchemaExpressionStackBounds) -> ffi::GeneratedDependencies {
    use ffi::GeneratedDependencyStatus as Status;
    use parser::ExpressionRootFunction;
    use parser::{GeneratedColumnReferences as References, GeneratedColumnRole as Role};
    let mut result = ffi::GeneratedDependencies {
        role: ffi::GeneratedColumnRole::Ordinary,
        columns: Vec::new(), function: String::new(), json_query: false, status: Status::Ok,
        error_source: Vec::new(), error_start: 0, error_end: 0,
    };
    match parser::inspect_expression(source, Default::default(), bounds.into()) {
        Ok(info) => {
            let metadata = parser::generated_column_metadata(&info);
            result.role = match metadata.role {
                Role::Ordinary => ffi::GeneratedColumnRole::Ordinary,
                Role::Multivalue => ffi::GeneratedColumnRole::Multivalue,
                Role::VectorId => ffi::GeneratedColumnRole::VectorId,
                Role::VectorType => ffi::GeneratedColumnRole::VectorType,
                Role::Vector => ffi::GeneratedColumnRole::Vector,
                Role::VectorScn => ffi::GeneratedColumnRole::VectorScn,
                Role::VectorKey => ffi::GeneratedColumnRole::VectorKey,
                Role::VectorData => ffi::GeneratedColumnRole::VectorData,
                Role::VectorChunk => ffi::GeneratedColumnRole::VectorChunk,
                Role::IvfCenterId => ffi::GeneratedColumnRole::IvfCenterId,
                Role::IvfCenterVector => ffi::GeneratedColumnRole::IvfCenterVector,
                Role::IvfDataVector => ffi::GeneratedColumnRole::IvfDataVector,
                Role::IvfMetaId => ffi::GeneratedColumnRole::IvfMetaId,
                Role::IvfMetaVector => ffi::GeneratedColumnRole::IvfMetaVector,
                Role::IvfPqCenterId => ffi::GeneratedColumnRole::IvfPqCenterId,
                Role::IvfPqCenterIds => ffi::GeneratedColumnRole::IvfPqCenterIds,
                Role::SparseDimension => ffi::GeneratedColumnRole::SparseDimension,
                Role::SparseValue => ffi::GeneratedColumnRole::SparseValue,
                Role::WordSegment => ffi::GeneratedColumnRole::WordSegment,
                Role::WordCount => ffi::GeneratedColumnRole::WordCount,
                Role::DocumentLength => ffi::GeneratedColumnRole::DocumentLength,
                Role::Spatial => ffi::GeneratedColumnRole::Spatial,
            };
            result.status = match metadata.references {
                References::Valid => Status::Ok,
                References::Qualified => Status::QualifiedColumn,
                References::WildcardOrMissing => Status::MissingColumn,
            };
            match parser::expression_root_function(&info) {
                ExpressionRootFunction::JsonQuery => result.json_query = true,
                ExpressionRootFunction::Builtin => result.function = info.function_name,
                ExpressionRootFunction::Other => {}
            }
            if matches!(result.status, Status::Ok) {
                result.columns = info.columns.into_iter()
                    .filter_map(|column| column.parts.into_iter().next())
                    .collect();
            }
        }
        Err(error) => {
            result.status = if error.kind == parser::ParseErrorKind::StackLimit { Status::StackLimit } else { Status::Syntax };
            result.error_start = error.diagnostic.span.start;
            result.error_end = error.diagnostic.span.end;
            result.error_source = error.expanded_sql;
        }
    }
    result
}

fn classify_index_expression(expression: &[u8], max_bytes: usize) -> ffi::IndexExpressionKind {
    use crate::index_expression::IndexExpressionKind;
    match crate::index_expression::classify_index_expression(expression, max_bytes) {
        IndexExpressionKind::Ordinary => ffi::IndexExpressionKind::Ordinary,
        IndexExpressionKind::CastArray => ffi::IndexExpressionKind::CastArray,
        IndexExpressionKind::JsonQueryScalar => ffi::IndexExpressionKind::JsonQueryScalar,
        IndexExpressionKind::JsonQueryArray => ffi::IndexExpressionKind::JsonQueryArray,
    }
}

fn multivalue_array_definition(scalar: &[u8], max_bytes: usize) -> Vec<u8> {
    crate::index_expression::multivalue_array_definition(scalar, max_bytes).unwrap_or_default()
}

fn matches_multivalue_array_definition(scalar: &[u8], array: &[u8], max_bytes: usize) -> bool {
    crate::index_expression::matches_multivalue_array_definition(scalar, array, max_bytes)
}
