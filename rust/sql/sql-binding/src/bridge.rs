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

    enum SmallintAssignmentStatus {
        Assigned,
        OutOfRange,
        Invalid,
    }

    struct SmallintAssignmentResult {
        value: i32,
        status: SmallintAssignmentStatus,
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
        include!("rust/sql/sql-binding/include/temporal_converter.h");
        fn convert_temporal_literal(
            kind: TemporalLiteralKind,
            text: &[u8],
            sql_mode: u64,
        ) -> TemporalConversion;
    }

    extern "Rust" {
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
        fn assign_smallint(input: u64, input_unsigned: bool, target_unsigned: bool) -> SmallintAssignmentResult;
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

fn assign_smallint(input: u64, input_unsigned: bool, target_unsigned: bool) -> ffi::SmallintAssignmentResult {
    use ffi::SmallintAssignmentStatus as Status;
    use sql_scalar::{OverflowPolicy, Value, cast_integer};

    let input = if input_unsigned { Value::Unsigned(input) } else { Value::Signed(input as i64) };
    let target = if target_unsigned { Unsigned(Bits16) } else { Signed(Bits16) };
    let Ok(assigned) = cast_integer(target, &input, OverflowPolicy::Clamp) else {
        return ffi::SmallintAssignmentResult { value: 0, status: Status::Invalid };
    };
    let input_value = match input {
        Value::Signed(value) => i128::from(value),
        Value::Unsigned(value) => i128::from(value),
        _ => return ffi::SmallintAssignmentResult { value: 0, status: Status::Invalid },
    };
    let value = match assigned {
        Value::Signed(value) => value as i32,
        Value::Unsigned(value) => value as i32,
        _ => return ffi::SmallintAssignmentResult { value: 0, status: Status::Invalid },
    };
    let status = if i128::from(value) == input_value { Status::Assigned } else { Status::OutOfRange };
    ffi::SmallintAssignmentResult { value, status }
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
