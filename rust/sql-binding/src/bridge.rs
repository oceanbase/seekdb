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

use sql_parser::expression::{CastTarget, StringCastKind, TemporalCastKind};
use sql_types::{IntegerType::{Signed, Unsigned}, IntegerWidth::{Bits8, Bits16, Bits24, Bits32, Bits64}};
use crate::types::ScalarType;
use crate::core_history::CoreSchemaHistory;
use crate::native_connection::{NativeConnection, complete_native_login, new_native_connection};
use crate::native_catalog::{native_login_candidates, native_login_policy};
use crate::values::values_column_name;
use crate::{
    bind_statement as bind_native_statement,
    catalog::{CatalogSnapshot, Column, ColumnType, ColumnVisibility, RelationLookup, Table, TableName},
    integral_literal_precision, ArithmeticOperator, AssignmentValue, BindError, BoundParameter,
    BoundStatement, BoundTail, ColumnRef, ColumnScope, Comparison, Expression, LogicalOperator,
    OrderParameter, ParameterFacts, ParameterLookup, ParameterType, Predicate, ProjectionTemplate,
    QueryContext, Source, StatementContext, TemporalConversionError, TemporalConverter, TemporalKind,
    TemporalValue, ValueRef,
};

fn core_schema_history(upper: i64) -> Box<CoreSchemaHistory> {
    Box::new(CoreSchemaHistory::as_of(upper))
}

impl CoreSchemaHistory {
    fn retain_revision(&mut self, table: u64, column: u64, version: i64, deleted: bool, slot: &mut usize) -> bool {
        if let Some(index) = self.retain(table, column, version, deleted) {
            *slot = index;
            true
        } else {
            false
        }
    }
}

#[cxx::bridge(namespace = "oceanbase::sql::binding")]
pub(crate) mod ffi {
    enum NativeConnectionCode {
        Ok,
        AccessDenied,
        UnknownDatabase,
        CatalogChanged,
        Syntax,
        Unsupported,
        NoDatabase,
        UnknownTable,
        UnknownColumn,
        TableAccessDenied,
        PasswordExpired,
        OutOfRange,
        NullKey,
        TooManyStatements,
        UnknownStatement,
        Internal,
        Engine,
    }

    struct NativeConnectionResult {
        code: NativeConnectionCode,
        engine_error: i32,
        statement_id: u32,
        count: u16,
        affected_rows: u64,
        matched_rows: u64,
    }

    #[derive(Clone)]
    struct NativePointColumn {
        database: Vec<u8>,
        table: Vec<u8>,
        original_table: Vec<u8>,
        name: Vec<u8>,
        original_name: Vec<u8>,
        size: u32,
        nullable: bool,
    }

    #[derive(Clone, Copy, Default)]
    struct NativePointParameter {
        mysql_type: u16,
        type_flags: u8,
        present: bool,
    }

    enum NativeKeyKind {
        Null,
        Signed,
        Unsigned,
    }

    struct NativeKeyValue {
        kind: NativeKeyKind,
        value: u64,
    }

    #[derive(Clone)]
    struct NativePointLayout {
        key: NativeStorageColumn,
        payload: NativeStorageColumn,
    }

    #[derive(Clone)]
    struct NativeStorageColumn {
        id: u64,
        data_type: NativeColumnType,
        size: u32,
        precision: i16,
        scale: i16,
        descending: bool,
        autoincrement: bool,
        nullable_for_read: bool,
        nullable_for_write: bool,
        skip_index_attr: u64,
        has_original_default: bool,
        original_default: Vec<u8>,
        has_current_default: bool,
        current_default_is_expression: bool,
        current_default: Vec<u8>,
    }

    struct NativePointRow {
        found: bool,
        is_null: bool,
        payload: Vec<u8>,
    }

    extern "Rust" {
        type CoreSchemaHistory;
        fn core_schema_history(upper: i64) -> Box<CoreSchemaHistory>;
        fn includes_version(self: &CoreSchemaHistory, version: i64) -> bool;
        fn retain_revision(self: &mut CoreSchemaHistory, table: u64, column: u64, version: i64,
                           deleted: bool, slot: &mut usize) -> bool;
        fn visible_tables(self: &CoreSchemaHistory) -> Vec<usize>;
        fn visible_columns(self: &CoreSchemaHistory) -> Vec<usize>;

        fn native_login_candidates(source: &NativeCatalog, version: i64, name: &[u8],
            candidates: &mut Vec<NativeLoginKey>) -> NativeConnectionResult;
        fn native_login_policy(source: &NativeCatalog, version: i64,
            policy: &mut NativeLoginPolicy) -> NativeConnectionResult;
        fn complete_native_login(source: &NativeCatalog, version: i64, user: u64, policy: &NativeLoginPolicy,
            password_changed_at: i64, now: i64, roles: &mut Vec<u64>) -> NativeConnectionResult;

        type NativeConnection;
        fn new_native_connection(tenant: u64, connection: u32, user: u64, roles: &[u64]) -> Box<NativeConnection>;
        fn native_in_transaction(self: &NativeConnection) -> bool;
        fn native_use_database(self: &mut NativeConnection, name: &[u8]) -> NativeConnectionResult;
        fn native_query(
            self: &mut NativeConnection, sql: &[u8], timeout_us: u64, low: usize, high: usize,
        ) -> NativeConnectionResult;
        fn native_prepare(
            self: &mut NativeConnection, sql: &[u8], low: usize, high: usize,
            columns: &mut Vec<NativePointColumn>,
        ) -> NativeConnectionResult;
        fn native_point_parameter(self: &NativeConnection, id: u32, meta: &mut NativePointParameter)
            -> NativeConnectionResult;
        fn native_point_select(
            self: &mut NativeConnection, id: u32, key: NativeKeyValue,
            meta: NativePointParameter, columns: &mut Vec<NativePointColumn>, row: &mut NativePointRow,
        ) -> NativeConnectionResult;
        fn native_close_statement(self: &mut NativeConnection, id: u32);
        fn native_disconnect(self: &mut NativeConnection) -> NativeConnectionResult;
    }

    struct NativeCatalogStamp {
        tenant_id: u64,
        version: i64,
        case_mode: i32,
    }

    struct NativeDatabaseDefinition {
        id: u64,
        version: i64,
        name: Vec<u8>,
        recycled: bool,
    }

    struct NativeTableDefinition {
        id: u64,
        version: i64,
        name: Vec<u8>,
        ordinary: bool,
        hidden: bool,
        recycled: bool,
        index: bool,
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum NativeColumnType {
        Other,
        Signed32,
        Signed64,
        Varbinary,
    }

    #[derive(Clone)]
    struct NativeColumnDefinition {
        id: i64,
        name: Vec<u8>,
        data_type: NativeColumnType,
        size: u32,
        key_position: i64,
        nullable: bool,
        visible: bool,
        generated: bool,
        not_null_relied: bool,
        not_null_validated: bool,
        not_null_enabled: bool,
        storage: NativeStorageColumn,
    }

    struct NativeColumnHistory {
        version: i64,
        deleted: bool,
        column: NativeColumnDefinition,
    }

    enum NativeRelationKind {
        Constraint,
        ForeignKey,
        Trigger,
    }

    struct NativeRelationHistory {
        id: i64,
        version: i64,
        deleted: bool,
        source_table: i64,
        target_table: i64,
    }

    struct NativeTableStorageFacts {
        version: i64,
        tablet_id: u64,
        partitioned: bool,
        index_organized: bool,
        secondary_index_count: i64,
    }

    struct NativeGrant {
        database: Vec<u8>,
        table: Vec<u8>,
        privileges: u8,
    }

    struct NativeAccountRevision {
        id: i64,
        version: i64,
        deleted: bool,
        locked: bool,
        is_role: bool,
        privileges: u8,
    }

    struct NativeLoginName {
        id: i64,
        version: i64,
        deleted: bool,
        name: Vec<u8>,
    }

    struct NativeLoginKey {
        id: u64,
        version: i64,
    }

    #[repr(u8)]
    enum LoginSetting { ActivateAllRoles = 1, InitConnect, PasswordLifetime, InvitedNodes }

    struct NativeLoginSetting {
        setting: LoginSetting,
        version: i64,
        deleted: bool,
        value: Vec<u8>,
    }

    struct NativeLoginPolicy {
        invited_nodes: Vec<u8>,
        activate_all_roles: bool,
        requires_init_connect: bool,
        password_lifetime_days: u16,
    }

    struct NativeRoleRevision {
        id: i64,
        version: i64,
        deleted: bool,
        disabled: bool,
    }

    struct NativePrincipal {
        accounts: Vec<NativeAccountRevision>,
        roles: Vec<NativeRoleRevision>,
        grants: Vec<NativeGrant>,
    }

    unsafe extern "C++" {
        include!("rust/sql-binding/include/native_catalog.h");

        type NativeCatalog;
        fn native_catalog_stamp(stamp: &mut NativeCatalogStamp) -> i32;
        fn open_native_catalog(stamp: &mut NativeCatalogStamp, code: &mut i32) -> UniquePtr<NativeCatalog>;
        fn databases(self: Pin<&mut NativeCatalog>, out: &mut Vec<NativeDatabaseDefinition>) -> i32;
        fn tables(
            self: Pin<&mut NativeCatalog>,
            database_id: u64,
            out: &mut Vec<NativeTableDefinition>,
        ) -> i32;
        fn column_history(
            self: &NativeCatalog,
            table_id: u64,
            out: &mut Vec<NativeColumnHistory>,
        ) -> i32;
        fn table_storage_facts(
            self: Pin<&mut NativeCatalog>,
            table_id: u64,
            out: &mut NativeTableStorageFacts,
        ) -> i32;
        fn relation_history(
            self: &NativeCatalog,
            kind: NativeRelationKind,
            table_id: u64,
            out: &mut Vec<NativeRelationHistory>,
        ) -> i32;
        fn login_names(self: &NativeCatalog, out: &mut Vec<NativeLoginName>) -> i32;
        fn login_settings(self: &NativeCatalog, out: &mut Vec<NativeLoginSetting>) -> i32;
        fn account_history(self: &NativeCatalog, id: u64, out: &mut Vec<NativeAccountRevision>) -> i32;
        fn role_history(self: &NativeCatalog, id: u64, out: &mut Vec<NativeRoleRevision>) -> i32;
        fn principal(self: Pin<&mut NativeCatalog>, id: u64, out: &mut NativePrincipal) -> i32;
    }

    unsafe extern "C++" {
        include!("rust/sql-binding/include/native_transaction.h");

        type NativeTransaction;
        type NativeScanRow;
        fn start_native_transaction(
            connection_id: u32,
            timeout_us: i64,
            code: &mut i32,
        ) -> UniquePtr<NativeTransaction>;
        fn start_statement(self: Pin<&mut NativeTransaction>) -> i32;
        fn finish_statement(self: Pin<&mut NativeTransaction>, succeeded: bool) -> i32;
        fn commit(self: Pin<&mut NativeTransaction>) -> i32;
        fn rollback(self: Pin<&mut NativeTransaction>) -> i32;
        fn insert(
            self: Pin<&mut NativeTransaction>,
            table_id: u64,
            catalog_version: i64,
            table_version: i64,
            tablet_id: u64,
            layout: &NativePointLayout,
            key: i64,
            has_payload: bool,
            payload: &[u8],
        ) -> i32;
        fn update(
            self: Pin<&mut NativeTransaction>,
            table_id: u64,
            catalog_version: i64,
            table_version: i64,
            tablet_id: u64,
            layout: &NativePointLayout,
            key: i64,
            has_payload: bool,
            payload: &[u8],
            matched: &mut i64,
            changed: &mut bool,
        ) -> i32;
        fn get(
            self: Pin<&mut NativeTransaction>,
            table_id: u64,
            catalog_version: i64,
            table_version: i64,
            tablet_id: u64,
            layout: &NativePointLayout,
            key: i64,
            code: &mut i32,
        ) -> UniquePtr<NativeScanRow>;
        fn key(self: &NativeScanRow) -> i64;
        fn payload_is_null(self: &NativeScanRow) -> bool;
        fn payload(self: &NativeScanRow) -> &[u8];
    }

    enum ExpressionKind {
        Null,
        Default,
        SignedInteger,
        UnsignedInteger,
        TextLiteral,
        DecimalLiteral,
        DoubleLiteral,
        Column,
        InsertedValue,
        InsertSelectColumn,
        InsertedSelectValue,
        Coalesced,
        PrepareParameter,
        Parameter,
        Operation,
        Boolean,
        OutputColumn,
        OuterColumn,
        OuterCoalesced,
        OuterOutput,
        Subquery,
        Window,
        DateUnit,
        HexLiteral,
        IntroducedHexLiteral,
        TemporalLiteral,
        InvalidTemporalLiteral,
        ZeroDate,
        UserVariable,
        LambdaParameter,
    }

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

    enum BindStatus {
        Bound,
        Unsupported,
        InvalidSourceSpan,
        MissingParameter,
        ViewVariable,
        JsonValueDefaultNull,
        NoDatabase,
        SafeUpdatesRequiresFilter,
        MissingTable,
        UnknownColumn,
        AmbiguousColumn,
        DuplicateTable,
        UnknownDeleteTarget,
        NonUpdatableUpdateTarget,
        NonUpdatableDeleteTarget,
        DuplicateWriteColumn,
        DuplicateDerivedColumn,
        DerivedColumnCount,
        CommonTableColumnCount,
        RecursiveCteRequiresUnion,
        RecursiveCteRequiresAnchor,
        RecursiveCteMultipleBranches,
        RecursiveCteOneReference,
        RecursiveCteNestedReference,
        RecursiveCteDistinct,
        RecursiveCteInvalidBranch,
        RecursiveCteJoin,
        SetColumnCount,
        ValuesTargetColumnCount,
        EmptyValuesRow,
        UnnestColumnCount,
        TooManyValuesColumns,
        GeneratedValuesTarget,
        SetOrderTable,
        SubqueryColumnCount,
        NoTablesUsed,
        DuplicateStar,
        UnknownStarTable,
        QualifiedUsingColumn,
        UnsupportedNaturalJoinSource,
        InvalidAggregate,
        DistinctNotAllowed,
        DuplicateLambdaParameter,
        LambdaArgumentCount,
        MapArgumentCount,
        InvalidGroupKey,
        NestedGroupRow,
        ConflictingSelectQuantifiers,
        MisplacedFoundRows,
        UndeclaredIntoVariable,
        UnsupportedPreparedIntoVariable,
        InappropriateInto,
        ViewInto,
        InvalidWindowPlacement,
        InvalidWindowUse,
        WindowFrameSyntax,
        WindowRangeOrder,
        PositionalWindowOrder,
        WindowArgumentCount,
        WindowArgumentQuantifier,
        NonConstantWindowPosition,
        TooManyNamedWindows,
        MissingWindowDefinition,
        CyclicWindowDefinition,
        DuplicateWindowDefinition,
        UnknownWindowDefinition,
        InheritedWindowPartition,
        InheritedWindowFrame,
        InheritedWindowOrder,
        CatalogError,
        TemporalConversionError,
        InvalidView,
        RecursiveView,
    }

    enum LookupStatus {
        Table,
        View,
        Missing,
        Unsupported,
        Error,
    }

    enum ColumnScope {
        FieldList,
        From,
        Where,
        On,
        Group,
        Having,
        Order,
        NamedWindow,
    }

    enum OrderParameterMode {
        Unsupported,
        Prepare,
        Constant,
    }

    enum IntoVariableMode {
        Procedural,
        Text,
        Prepared,
    }

    enum SourceKind {
        Table,
        Inner,
        Straight,
        Left,
        Right,
        Full,
    }

    enum OperationKind {
        DefaultColumn,
        Add,
        Subtract,
        Multiply,
        Divide,
        IntegerDivide,
        Modulo,
        IsNull,
        IsNotNull,
        AutoIncrementIsNull,
        EqualLastInsertId,
        Equal,
        NullSafeEqual,
        NotEqual,
        Less,
        LessEqual,
        Greater,
        GreaterEqual,
        And,
        Or,
        Xor,
        Not,
        Between,
        NotBetween,
        Like,
        In,
        NotIn,
        Truth,
        MatchAgainst,
        MatchAgainstBoolean,
        MatchAgainstPhrase,
        ElasticMatch,
        MatchScore,
        Row,
        Exists,
        NotExists,
        Any,
        All,
        RowNumber,
        Rank,
        DenseRank,
        PercentRank,
        CumeDist,
        Ntile,
        NthValue,
        Lead,
        Lag,
        Stddev,
        StddevPop,
        StddevSamp,
        Variance,
        VarPop,
        VarSamp,
        AggregateBitAnd,
        AggregateBitOr,
        AggregateBitXor,
        Count,
        Sum,
        Avg,
        Min,
        Max,
        Case,
        ArgumentCase,
        Substring,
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
        Round,
        Truncate,
        Power,
        Logarithm,
        Concat,
        ConcatOperator,
        ConcatWs,
        Lower,
        Upper,
        Length,
        CharLength,
        BitLength,
        Locate,
        Instr,
        Position,
        FindInSet,
        Field,
        Strcmp,
        Ascii,
        Ord,
        Coercibility,
        JsonValid,
        JsonLength,
        JsonType,
        JsonExtract,
        JsonUnquote,
        JsonSet,
        JsonInsert,
        JsonReplace,
        JsonRemove,
        JsonContains,
        JsonContainsPath,
        JsonKeys,
        JsonOverlaps,
        JsonMemberOf,
        JsonArray,
        JsonObject,
        JsonArrayAppend,
        JsonArrayInsert,
        JsonDepth,
        JsonStorageSize,
        JsonStorageFree,
        JsonPretty,
        JsonQuote,
        JsonMerge,
        JsonMergePatch,
        JsonMergePreserve,
        JsonSearch,
        JsonQuery,
        JsonValue,
        Trim,
        Ltrim,
        Rtrim,
        StringReplace,
        StringInsert,
        StringRepeat,
        StringSpace,
        Lpad,
        Rpad,
        StringLeft,
        StringRight,
        StringReverse,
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
        SetCollation,
        IfNull,
        Coalesce,
        NullIf,
        ArrayAgg,
        ArrayMap,
        ArrayFilter,
        ArrayFirst,
        ArraySortBy,
        ArrayConstruct,
        MapConstruct,
        MapKeys,
        MapValues,
        ArrayLength,
        ArrayCardinality,
        ArraySum,
        ArrayAverage,
        ArrayMin,
        ArrayMax,
        ArrayContains,
        ArrayMembership,
        ArrayElementAt,
        ArrayPosition,
        ArrayToString,
        ArrayConcat,
        ArrayDistinct,
        ArrayCompact,
        ArraySort,
        ArraySlice,
        ArrayAppend,
        ArrayPrepend,
        ArrayRemove,
        ArrayOverlaps,
        ArrayContainsAll,
        ArrayDifference,
        ArrayRange,
        ArrayUnion,
        ArrayIntersect,
        ArrayExcept,
        VectorL1Distance,
        VectorL2Distance,
        VectorL2Squared,
        VectorCosineDistance,
        VectorInnerProduct,
        VectorNegativeInnerProduct,
        VectorL2Similarity,
        VectorCosineSimilarity,
        VectorInnerProductSimilarity,
        VectorDistance,
        VectorSimilarity,
        VectorDimensions,
        VectorNorm,
        CastSigned,
        CastUnsigned,
        CastDecimal,
        CastDate,
        CastDateTime,
        CastTime,
        CastYear,
        CastFloat,
        CastDouble,
        CastString,
        CastBinaryOperator,
        CastJson,
        BitAnd,
        BitOr,
        BitXor,
        BitShiftLeft,
        BitShiftRight,
        BitNot,
        Negate,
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

    struct CatalogColumn {
        id: u64,
        name: Vec<u8>,
        hidden: bool,
        invisible: bool,
        not_null_for_read: bool,
        auto_increment: bool,
        generated: bool,
        ty: TypeFacts,
    }

    struct TypeFacts {
        scalar: CatalogScalar,
        nullable: bool,
        precision: i16,
        scale: i16,
        length: i32,
        length_in_characters: bool,
        collation: u16,
        collection_width: u32,
        array_depth: u8,
        map_key_scalar: CatalogScalar,
        map_key_width: u32,
    }

    enum ParameterStatus {
        Prepare,
        Null,
        Scalar,
        Missing,
        Unsupported,
    }

    struct ParameterFact {
        status: ParameterStatus,
        ty: TypeFacts,
    }

    #[derive(Default)]
    struct ProjectionTemplateBinding {
        present: bool,
        name: Vec<u8>,
        questions: Vec<usize>,
        parameters: Vec<usize>,
        negative_parameters: Vec<usize>,
        escaped_string: bool,
        null_literal: bool,
    }

    struct TableFacts {
        status: LookupStatus,
        error: i32,
        id: u64,
        version: i64,
        has_triggers: bool,
        columns: Vec<CatalogColumn>,
        view_sql: Vec<u8>,
    }

    struct TableRequest<'a> {
        database: &'a [u8],
        name: &'a [u8],
    }

    #[derive(Default)]
    struct TableBinding {
        id: u64,
        version: i64,
        database: Vec<u8>,
        name: Vec<u8>,
        alias: Vec<u8>,
        database_explicit: bool,
        index_hints: Vec<TableIndexHint>,
        sampling: SamplingBinding,
        snapshot: Vec<ExpressionBinding>,
        partitions: PartitionBinding,
        working_table: bool,
        values_table_index: usize,
        generator_index: usize,
        unnest_index: usize,
        json_table_index: usize,
        view: bool,
        derived_index: usize,
        hybrid_search: bool,
        lateral: bool,
        anonymous_id: i64,
        cte_level: usize,
        cte_index: usize,
    }

    struct TableIndexHint {
        name: Vec<u8>,
        exclude: bool,
    }

    enum SamplingStatus {
        Absent,
        Bound,
        InvalidNumber,
        InvalidSeed,
        SeedOverflow,
        PercentageOutOfRange,
    }

    struct SamplingBinding {
        status: SamplingStatus,
        method: SampleMethod,
        scope: SampleScope,
        percent: f64,
        seed: i64,
        warn_seed_range: bool,
    }

    enum VectorQueryOptionStatus {
        Bound,
        InvalidArgument,
        Duplicate,
        InvalidNumber,
        RefineKOutOfRange,
        DropRatioOutOfRange,
    }

    struct VectorQueryOptionsBinding {
        status: VectorQueryOptionStatus,
        has_ef_search: bool,
        ef_search: i32,
        has_refine_k: bool,
        refine_k: f32,
        has_drop_ratio_search: bool,
        drop_ratio_search: f32,
        has_similarity: bool,
        similarity: f32,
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

    struct ApproximateBinding {
        enabled: bool,
        sort: ApproximateSortBinding,
        options: VectorQueryOptionsBinding,
    }

    struct AccessPathHint {
        kind: NodeKind,
        query_block: Vec<u8>,
        table_query_block: Vec<u8>,
        database: Vec<u8>,
        database_explicit: bool,
        table: Vec<u8>,
        index: Vec<u8>,
        index_prefix: i64,
    }

    struct QueryHintBinding {
        is_timeout: bool,
        timeout: i64,
        access_path: AccessPathHint,
    }

    struct UnnestColumn<'sql> {
        argument: &'sql Node,
        name: &'sql [u8],
    }

    struct UnnestBinding<'sql> {
        status: BindStatus,
        name: &'sql [u8],
        columns: Vec<UnnestColumn<'sql>>,
    }

    enum HybridSearchArgumentKind {
        Text,
        NumericText,
        UserVariable,
        Null,
        InvalidType,
        Constant,
    }

    struct HybridSearchArgumentBinding<'sql> {
        kind: HybridSearchArgumentKind,
        bytes: &'sql [u8],
    }

    enum JsonTableName {
        Valid,
        Missing,
        TrailingSpace,
        Duplicate,
    }

    struct JsonTableColumnBinding<'sql> {
        syntax: &'sql Node,
        id: i32,
        parent: i32,
        output: usize,
        end: usize,
        kind: JsonColumnKind,
        name: &'sql [u8],
        name_quoted: bool,
        name_status: JsonTableName,
    }

    struct ValuesColumnBinding {
        type_cell: usize,
        precision: i16,
        length: i32,
        nullable: bool,
    }

    struct ValuesTableBinding {
        columns: Vec<ValuesColumnBinding>,
        cells: Vec<ExpressionBinding>,
        generated_name: Vec<u8>,
        generated_id: i64,
    }

    struct BoundUnnestColumn {
        name: Vec<u8>,
        argument: ExpressionBinding,
    }

    struct JsonTableSourceBinding {
        document: ExpressionBinding,
        definition: Box<JsonTableDefinition>,
    }

    struct UnnestSourceBinding {
        columns: Vec<BoundUnnestColumn>,
    }

    struct GeneratorBinding {
        name: Vec<u8>,
        argument: ExpressionBinding,
        generated_id: i64,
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

    struct ValuesLayout<'sql> {
        rows: &'sql [Node],
        width: usize,
        diagnostic: Diagnostic,
    }

    struct Diagnostic {
        status: BindStatus,
        catalog_error: i32,
        database: Vec<u8>,
        name: Vec<u8>,
        scope: ColumnScope,
    }

    struct NamedWindowPlan {
        order: Vec<usize>,
        diagnostic: Diagnostic,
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

    enum QueryLockMode {
        Absent,
        Wait,
        SkipLocked,
        InvalidFraction,
        DurationOverflow,
    }

    struct QueryLockBinding {
        mode: QueryLockMode,
        wait_us: i64,
    }

    struct StatementBinding {
        diagnostic: Diagnostic,
        filter_diagnostic: Diagnostic,
        tail_diagnostic: Diagnostic,
        assignments: Vec<AssignmentBinding>,
        output_target: Vec<OutputTargetBinding>,
        operations: Vec<OperationBinding>,
        aggregate_order: Vec<AggregateOrderBinding>,
        windows: Vec<WindowBinding>,
        operands: Vec<ExpressionBinding>,
        named_window_column_count: usize,
        literal_bytes: Vec<u8>,
        relations: Vec<TableBinding>,
        projection: Vec<Projection>,
        projection_templates: Vec<ProjectionTemplateBinding>,
        write_columns: Vec<u64>,
        delete_targets: Vec<usize>,
        insert_source: Vec<InsertSourceBinding>,
        has_aggregate: bool,
        recursive_set: bool,
        set_operator: SetOperator,
        select_options: SelectOptionsBinding,
        query_lock: QueryLockBinding,
        filter: Vec<OperationBinding>,
        sources: Vec<SourceBinding>,
        from: Vec<usize>,
        order: Vec<OrderBinding>,
        limit: Vec<LimitValueBinding>,
        approximate: ApproximateBinding,
        grouping: Vec<QueryGrouping>,
        derived: Vec<DerivedBinding>,
        subqueries: Vec<StatementBinding>,
        value_tables: Vec<ValuesTableBinding>,
        generators: Vec<GeneratorBinding>,
        unnest_sources: Vec<UnnestSourceBinding>,
        json_tables: Vec<JsonTableSourceBinding>,
        common_tables: Vec<CommonTableBinding>,
        set_branches: Vec<SetBranchBinding>,
        values_count: usize,
        query_block_name: Vec<u8>,
        query_hints: Vec<QueryHintBinding>,
        enable_hidden_rowid: bool,
        set_values_name: Vec<u8>,
        set_values_id: i64,
    }

    struct WindowFrame {
        unit: FrameUnit,
        start: FrameBound,
        end: FrameBound,
    }

    struct WindowFrameResult {
        status: BindStatus,
        frame: WindowFrame,
    }

    enum Aggregation { None, All, Distinct }

    struct WindowBinding {
        function: OperationKind,
        frame: WindowFrame,
        frame_written: bool,
        from_first: bool,
        ignore_nulls: bool,
        aggregation: Aggregation,
        start_interval_unit: FrameIntervalUnit,
        end_interval_unit: FrameIntervalUnit,
        argument_count: usize,
        first_argument: usize,
        partition: Vec<ExpressionBinding>,
        order: Vec<OrderBinding>,
        sort_text: Vec<u8>,
    }

    struct SelectOptionsBinding {
        distinct: bool,
        straight_join: bool,
        calc_found_rows: bool,
    }

    struct SelectOptionsResult {
        status: BindStatus,
        options: SelectOptionsBinding,
    }

    struct IntoVariable {
        name: Vec<u8>,
    }

    struct OutputTargetBinding {
        diagnostic: Diagnostic,
        variables: Vec<IntoVariable>,
        file: Vec<FileOutputBinding>,
    }

    struct FileOutputBinding {
        dumpfile: bool,
        has_charset: bool,
        charset: Vec<u8>,
        fields: Vec<FileFieldBinding>,
        optionally_enclosed: bool,
        invalid_delimiter: bool,
        options: Vec<FileSettingBinding>,
        csv: Vec<CsvSettingBinding>,
    }

    enum FileSettingKind {
        Single,
        MaxSize,
        BufferSize,
    }

    enum FileSizeKind {
        Bytes,
        Capacity,
        InvalidInteger,
        Negative,
    }

    struct FileSettingBinding {
        kind: FileSettingKind,
        size: FileSizeKind,
        integer: i64,
        text: Vec<u8>,
    }

    enum CsvSettingKind {
        Encoding,
        Defaults,
        FieldTerminator,
        LineTerminator,
        Escape,
        Enclosure,
        NullIf,
        SkipHeader,
        ParseHeader,
        SkipBlankLines,
        TrimSpace,
        EmptyFieldAsNull,
        IgnoreLastEmptyColumn,
        Compression,
        Hex,
        Base64,
        FileExtension,
        UnknownFormat,
        MissingFormatType,
        InvalidSkipHeader,
        SkipParseHeaderConflict,
        UnknownBinaryFormat,
        FileExtensionSeparator,
    }

    struct CsvValueBinding {
        expression: *const Node,
    }

    struct CsvSettingBinding {
        kind: CsvSettingKind,
        text: Vec<u8>,
        integer: u64,
        // These nodes borrow the query until the host evaluates the FORMAT constant.
        expression: *const Node,
        origin: *const Node,
        values: Vec<CsvValueBinding>,
    }

    enum FileFieldKind {
        Name,
        FieldTerminated,
        Enclosed,
        Escaped,
        LineTerminated,
    }

    struct FileFieldBinding {
        kind: FileFieldKind,
        parameter: i64,
        bytes: Vec<u8>,
        binary: bool,
    }

    enum InsertSourceKind {
        Unbound,
        Rows,
        Assignments,
    }

    struct DecimalTarget {
        id: u64,
        precision: u8,
        scale: u8,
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

    struct InsertSourceBinding {
        kind: InsertSourceKind,
        decimal_targets: Vec<DecimalTarget>,
        column_order: Vec<usize>,
        row_ends: Vec<usize>,
        values: Vec<ExpressionBinding>,
        diagnostic: Diagnostic,
        duplicate_update: Vec<WriteAssignmentsBinding>,
        query_columns: Vec<ExpressionBinding>,
    }

    struct WriteAssignmentsBinding {
        assignments: Vec<AssignmentBinding>,
        diagnostic: Diagnostic,
    }

    struct DerivedBinding {
        query: StatementBinding,
        column_aliases: Vec<DerivedColumnAlias>,
    }

    struct CommonTableBinding {
        name: Vec<u8>,
        query: DerivedBinding,
    }

    struct SetBranchBinding {
        query: StatementBinding,
        pull_up: bool,
    }

    struct DerivedColumnAlias {
        name: Vec<u8>,
    }

    struct GroupWarning {
        column: Vec<u8>,
        scope: ColumnScope,
    }

    struct QueryGrouping {
        present: bool,
        rollup: bool,
        explicit_direction: bool,
        keys: Vec<OrderBinding>,
        having: Vec<OperationBinding>,
        warnings: Vec<GroupWarning>,
    }

    struct AggregateOrderBinding {
        operation: usize,
        keys: Vec<OrderBinding>,
    }

    struct OrderBinding {
        expression: ExpressionBinding,
        descending: bool,
        nulls_first: bool,
    }

    struct LimitValueBinding {
        expression: ExpressionBinding,
        cast_signed: bool,
    }

    struct AssignmentBinding {
        target: ExpressionBinding,
        value: ExpressionBinding,
        rejects_generated_write: bool,
    }

    struct SourceBinding {
        id: usize,
        kind: SourceKind,
        table: usize,
        left: usize,
        right: usize,
        conditions: Vec<OperationBinding>,
        keys: Vec<JoinKeyBinding>,
    }

    struct JoinKeyBinding {
        name: Vec<u8>,
        coalesced: bool,
        index: usize,
        left: ExpressionBinding,
        right: ExpressionBinding,
    }

    #[derive(Clone, Copy)]
    struct ExpressionBinding {
        kind: ExpressionKind,
        levels: u8,
        literal_collation: u16,
        relation: usize,
        integer: u64,
        length: i16,
        precision: i16,
        temporal_kind: TemporalLiteralKind,
        temporal_scale: i16,
    }

    struct OperationBinding {
        kind: OperationKind,
        aggregation: Aggregation,
        target_collation: u16,
        cast_accuracy: u32,
        cast_target_kind: OperationKind,
        function_name_offset: usize,
        function_name_length: usize,
        left: ExpressionBinding,
        right: ExpressionBinding,
        first_operand: usize,
        operand_count: usize,
    }

    struct Projection {
        expression: ExpressionBinding,
        source_name: Vec<u8>,
        display_name: Vec<u8>,
        from_star: bool,
        explicit_alias: bool,
        template_index: usize,
    }

    struct Context {
        decimal_literals: bool,
        sql_auto_is_null: bool,
        infer_decimal_integer: bool,
        min_integer_precision: i16,
        no_unsigned_subtraction: bool,
        div_precision_increment: i16,
        inlist_rewrite_threshold: usize,
        case_sensitive_table_names: bool,
        lowercase_table_names: bool,
        safe_updates: bool,
        allow_union_values: bool,
        initial_subquery_id: i64,
        initial_anonymous_view_id: i64,
        max_query_block_name_len: usize,
        values_source_max_columns: usize,
        allow_into: bool,
        restrict_nested_into: bool,
        into_variable_mode: IntoVariableMode,
        allow_found_rows: bool,
        connection_collation: u16,
        utf8_connection: bool,
        order_parameter: OrderParameterMode,
        mysql_dates: bool,
        cast_default_collation: u16,
        view_definition: bool,
        system_view: bool,
        hidden_rowid_visible: bool,
        allow_stored_rowid_hint: bool,
        sql_mode: u64,
        max_allowed_packet: i64,
        no_backslash_escapes: bool,
    }

    struct ParseInput<'a> {
        original_sql: &'a [u8],
        effects: *const ParameterEffects,
        insert: *const Node,
        view_mode: SqlMode,
        view_stack: StackBounds,
        creating_view: TableRequest<'a>,
    }

    struct ValuesTargetColumn<'a> {
        table: &'a [u8],
        name: &'a [u8],
        generated: bool,
    }

    struct LoadColumnFacts<'a> {
        id: u64,
        name: &'a [u8],
        hidden: bool,
        invisible: bool,
        virtual_generated: bool,
    }

    struct PartitionName {
        bytes: Vec<u8>,
    }

    #[derive(Default)]
    struct PartitionBinding {
        names: Vec<PartitionName>,
        ids: Vec<u64>,
        error: i32,
        failed_name: Vec<u8>,
    }

    struct LoadColumnLookup {
        id: u64,
        found: bool,
        hidden: bool,
        generated: bool,
    }

    enum LoadHintWarningKind { TimeoutTruncated, InvalidLogLevel, Unused }

    struct LoadHintWarning {
        kind: LoadHintWarningKind,
        detail: i32,
    }

    enum LoadSourceStatus { Bound, InvalidStatement, InvalidRowCount, LocalDisabled, MultipleClientFiles, MissingFile, SessionError }
    enum LoadPathKind { Client, ServerFiles, ServerPattern }

    struct LoadPath<'sql> {
        bytes: &'sql [u8],
    }

    struct LoadSourceBinding<'sql> {
        status: LoadSourceStatus,
        kind: LoadPathKind,
        filename: &'sql [u8],
        paths: Vec<LoadPath<'sql>>,
        duplicate: LoadDuplicate,
        skip_rows: i64,
    }

    struct LoadSeparator {
        kind: LoadFormatKind,
        bytes: Vec<u8>,
    }

    struct LoadFormatBinding {
        valid: bool,
        optionally_enclosed: bool,
        non_ascii: bool,
        separators: Vec<LoadSeparator>,
    }

    struct LoadHintsBinding<'a> {
        timeout: i64,
        parallel_threads: i64,
        batch_size: i64,
        batch_buffer: &'a [u8],
        log_level: &'a [u8],
        gather_statistics: bool,
        no_gather_statistics: bool,
        warnings: Vec<LoadHintWarning>,
    }

    enum LoadFieldKind {
        Column,
        Variable,
        Ignore,
    }

    struct LoadFieldBinding {
        kind: LoadFieldKind,
        column_id: u64,
        name: Vec<u8>,
    }

    enum LoadFieldsStatus {
        Bound,
        MalformedField,
        EmptyColumnName,
        UnknownColumn,
        UnknownQualifiedColumn,
        DuplicateColumn,
        GeneratedAssignment,
    }

    struct LoadFieldsBinding {
        status: LoadFieldsStatus,
        name: Vec<u8>,
        fields: Vec<LoadFieldBinding>,
    }

    struct LoadAssignmentTargetBinding {
        status: LoadFieldsStatus,
        column_id: u64,
        name: Vec<u8>,
    }

    struct LoadValueContext {
        decimal_literals: bool,
        mysql_dates: bool,
        utf8_connection: bool,
        case_sensitive_table_names: bool,
        collation: u16,
        min_integer_precision: i16,
        sql_mode: u64,
        no_backslash_escapes: bool,
    }

    struct LikeEscapePlan<'a> {
        text: &'a [u8],
        replace_with: &'a [u8],
    }

    struct JsonQueryPlan<'a> {
        arguments: [u64; 10],
        asis: bool,
        document: &'a Node,
        path: &'a Node,
        target: &'a Node,
        has_document: bool,
        has_path: bool,
        invalid_quantifier: &'a [u8],
    }

    struct JsonValueOptionPlan {
        before_empty: [u64; 3],
        on_error: u64,
        mismatch_defaults: [u64; 2],
        default_null: bool,
    }

    enum NameCaseCollation {
        Catalog,
        Unknown,
        Binary,
        General,
        Elide,
    }

    enum WeightOptionsStatus {
        Ready,
        IntegerRequired,
        ZeroLength,
        BinaryLevels,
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

    struct WeightOptionsBinding {
        status: WeightOptionsStatus,
        weights: u64,
        flags: u64,
        binary: u64,
    }

    enum StoredExpressionKind {
        Check,
        GeneratedInteger,
        GeneratedText,
        DefaultInteger,
        DefaultText,
    }

    struct StoredExpressionContext {
        no_backslash_escapes: bool,
        kind: StoredExpressionKind,
        relation: usize,
        decimal_literals: bool,
        infer_decimal_integer: bool,
        min_integer_precision: i16,
        no_unsigned_subtraction: bool,
        div_precision_increment: i16,
        collation: u16,
        utf8_connection: bool,
    }

    struct ScalarBinding {
        diagnostic: Diagnostic,
        expression: ExpressionBinding,
        operations: Vec<OperationBinding>,
        operands: Vec<ExpressionBinding>,
        literal_bytes: Vec<u8>,
    }

    unsafe extern "C++" {
        include!("rust/sql_parser.h");
        #[namespace = "oceanbase::sql::peg"]
        type Node = sql_parser::Node;
        #[namespace = "oceanbase::sql::peg"]
        type ParameterEffects = sql_parser::ParameterEffects;
        #[namespace = "oceanbase::sql::peg"]
        type SetOperator = sql_parser::SetOperator;
        #[namespace = "oceanbase::sql::peg"]
        type NodeKind = sql_parser::NodeKind;
        #[namespace = "oceanbase::sql::peg"]
        type SampleMethod = sql_parser::SampleMethod;
        #[namespace = "oceanbase::sql::peg"]
        type SampleScope = sql_parser::SampleScope;
        #[namespace = "oceanbase::sql::peg"]
        type JsonColumnKind = sql_parser::JsonColumnKind;
        #[namespace = "oceanbase::sql::peg"]
        type LoadFormatKind = sql_parser::LoadFormatKind;
        #[namespace = "oceanbase::sql::peg"]
        type LoadDuplicate = sql_parser::LoadDuplicate;
        #[namespace = "oceanbase::sql::peg"]
        type FrameUnit = sql_parser::FrameUnit;
        #[namespace = "oceanbase::sql::peg"]
        type FrameBound = sql_parser::FrameBound;
        #[namespace = "oceanbase::sql::peg"]
        type FrameIntervalUnit = sql_parser::FrameIntervalUnit;
        #[namespace = "oceanbase::sql::peg"]
        type SqlMode = sql_parser::SqlMode;
        #[namespace = "oceanbase::sql::peg"]
        type StackBounds = sql_parser::StackBounds;

        include!("rust/sql-binding/include/catalog_reader.h");
        type CatalogReader;
        fn has_stored_function(self: &CatalogReader, database: &[u8], name: &[u8]) -> bool;
        fn read_table_partition_ids(self: &CatalogReader, id: u64, name: &[u8], ids: &mut Vec<u64>) -> i32;
        type TableSchemaReader;
        fn find_column(self: &TableSchemaReader, name: &[u8]) -> LoadColumnLookup;
        fn read_partition_ids(self: &TableSchemaReader, name: &[u8], ids: &mut Vec<u64>) -> i32;
        fn fold_identifier(name: &mut [u8]) -> usize;
        fn load_qualifier_matches(qualifier: &[u8], database: &[u8]) -> bool;
        fn identifier_names_equal(left: &[u8], right: &[u8]) -> bool;
        fn charset_collation(name: &[u8]) -> u16;
        fn explicit_collation(name: &[u8], source_collation: u16) -> u16;
        fn read_tables(
            self: Pin<&mut CatalogReader>,
            names: &[TableRequest<'_>],
            persistent_only: bool,
            include_hidden_rowid: bool,
        ) -> Vec<TableFacts>;
        fn generate_hybrid_query(self: &CatalogReader, source: &Node) -> Vec<u8>;
        fn read_parameter(self: &CatalogReader, index: usize) -> ParameterFact;
        fn read_projection_template(
            self: &CatalogReader,
            projection: &Node,
        ) -> ProjectionTemplateBinding;

        include!("rust/sql-binding/include/temporal_converter.h");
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
        fn plan_weight_string_options(node: &Node) -> WeightOptionsBinding;
        unsafe fn plan_implicit_like_escape<'a>(node: &'a Node, no_backslash_escapes: bool) -> LikeEscapePlan<'a>;
        unsafe fn plan_json_query<'a>(node: &'a Node) -> JsonQueryPlan<'a>;
        fn plan_json_value_options(node: &Node) -> JsonValueOptionPlan;
        fn plan_name_case_collation(
            name: &[u8], known_case_mode: bool, case_sensitive: bool, system_view: bool,
        ) -> NameCaseCollation;
        fn into_placement_error(nested: bool, view_definition: bool) -> Diagnostic;
        fn into_variable_error(name: &[u8], prepared: bool) -> Diagnostic;

        fn fold_identifier_name(name: &[u8]) -> Vec<u8>;

        fn assign_insert_decimal(
            coefficient: &[u8],
            scale: u8,
            precision: u8,
            target_scale: u8,
            clamp: bool,
        ) -> DecimalAssignmentResult;
        fn assign_smallint(input: u64, input_unsigned: bool, target_unsigned: bool) -> SmallintAssignmentResult;

        fn plan_named_windows(definitions: &[Node]) -> NamedWindowPlan;

        fn canonical_window_frame(
            frame: WindowFrame,
            has_frame: bool,
            between: bool,
            written: bool,
            order_keys: usize,
            ignores_frame: bool,
        ) -> WindowFrameResult;

        fn integral_literal_precision(
            token_length: i16,
            infer_decimal_integer: bool,
            arithmetic: bool,
            minimum: i16,
        ) -> i16;

        unsafe fn bind_statement(
            syntax: &Node,
            input: ParseInput<'_>,
            insert_target: TableFacts,
            default_database: &[u8],
            context: Context,
            values_target: &[ValuesTargetColumn<'_>],
            reader: Pin<&mut CatalogReader>,
        ) -> StatementBinding;

        // The query and its effects remain live until C++ lowers this destination.
        unsafe fn bind_file_destination(
            query: &Node,
            effects: *const ParameterEffects,
        ) -> Vec<FileOutputBinding>;

        fn bind_query_options(syntax: &[Node], allow_found_rows: bool) -> SelectOptionsResult;
        fn bind_table_index_hints(hints: &[Node]) -> Vec<TableIndexHint>;
        fn bind_sampling(syntax: &Node) -> SamplingBinding;
        fn approximate_query_has_valid_shape(syntax: &Node) -> bool;
        fn bind_vector_query_options(syntax: &Node) -> VectorQueryOptionsBinding;
        fn classify_resolved_approximate_sort(
            order_count: usize, function: ApproximateFunction, operands: &[ApproximateOperand],
        ) -> ApproximateSortBinding;
        fn classify_collection_column(type_name: &[u8]) -> CollectionColumnType;
        fn vector_metric_code(syntax: &Node) -> i64;
        unsafe fn bind_query_block_name<'sql>(hints: &'sql [Node], maximum_length: usize) -> &'sql [u8];
        fn bind_access_path_hint(hint: &Node, maximum_length: usize) -> AccessPathHint;
        fn bind_query_lock(query: &Node) -> QueryLockBinding;
        fn classify_string_width(width: i64) -> StringWidthClass;
        fn export_set_width(on_width: i32, off_width: i32, separator_width: i32) -> i32;
        fn unhex_declared_width(width: i32) -> i32;
        fn base64_result_layout(payload_width: i64, character_width: i64, encode: bool) -> Base64ResultLayout;
        fn character_code_precision(is_ord: bool) -> i16;
        fn character_constructor_width(value_count: usize) -> i32;
        fn collation_label_width(character_width: i64) -> i32;
        fn substring_declared_width(width: i64, start: i64, count: i64) -> i64;
        fn decoded_padding_width(source: &[u8], padding: &[u8], count: i64, packet_limit: i64, binary: bool) -> i64;
        unsafe fn bind_unnest<'sql>(table: &'sql Node) -> UnnestBinding<'sql>;
        unsafe fn bind_hybrid_search_argument<'sql>(syntax: &'sql Node) -> HybridSearchArgumentBinding<'sql>;
        type JsonTableDefinition;
        fn bound_json_table_path(definition: &JsonTableDefinition) -> &Node;
        unsafe fn bound_json_table_columns<'sql>(definition: &'sql JsonTableDefinition) -> Vec<JsonTableColumnBinding<'sql>>;
        unsafe fn bind_json_table_columns<'sql>(table: &'sql Node) -> Vec<JsonTableColumnBinding<'sql>>;
        fn allocate_source_name(kind: GeneratedSourceKind, last_id: i64,
                                occupied: &[OccupiedSourceName<'_>]) -> GeneratedSourceName;
        fn bind_partitions(nodes: &[Node], table: &TableSchemaReader) -> PartitionBinding;
        fn values_column_name(index: usize) -> Vec<u8>;
        // The accepted rows borrow the parser tree while the host materializes their cells.
        unsafe fn bind_values_table_rows<'sql>(rows: &'sql [Node], row_alias: bool, target_width: usize,
                                               max_columns: usize) -> ValuesLayout<'sql>;
        unsafe fn bind_values_insert_rows<'sql>(rows: &'sql [Node], columns: usize, mapped: usize,
                                                max_columns: usize) -> ValuesLayout<'sql>;
        // Filename and path slices borrow the statement until the resolver copies them.
        unsafe fn bind_load_source<'sql>(statement: &'sql Node, enabled: bool, client_capable: bool,
                                         session_error: i32) -> LoadSourceBinding<'sql>;
        fn bind_load_format(statement: &Node, no_default_escape: bool) -> LoadFormatBinding;
        fn bind_load_hints(nodes: &[Node], maximum_timeout: i64) -> LoadHintsBinding<'_>;
        fn bind_load_input_fields(
            inputs: &[Node],
            columns: &[LoadColumnFacts<'_>],
            database: &[u8],
            lowercase_qualifiers: bool,
            include_hidden: bool,
            reader: &TableSchemaReader,
        ) -> LoadFieldsBinding;
        fn bind_load_set_target(
            target: &Node,
            table: &[u8],
            lowercase_qualifiers: bool,
            include_hidden: bool,
            reader: &TableSchemaReader,
        ) -> LoadAssignmentTargetBinding;
        fn bind_load_rhs(
            value: &Node,
            mode: LoadValueContext,
            reader: Pin<&mut CatalogReader>,
        ) -> ScalarBinding;
        fn bind_stored_expression(
            value: &Node, table: TableFacts, mode: StoredExpressionContext, reader: Pin<&mut CatalogReader>,
        ) -> ScalarBinding;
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

fn plan_weight_string_options(node: &sql_parser::Node) -> ffi::WeightOptionsBinding {
    use crate::weight_string::WeightOptionError;
    use ffi::WeightOptionsStatus as Status;
    let status = match crate::weight_string::options(node) {
        Ok(options) => return ffi::WeightOptionsBinding {
            status: Status::Ready, weights: options.weights, flags: options.flags, binary: options.binary,
        },
        Err(WeightOptionError::IntegerRequired) => Status::IntegerRequired,
        Err(WeightOptionError::ZeroLength) => Status::ZeroLength,
        Err(WeightOptionError::BinaryLevels) => Status::BinaryLevels,
    };
    ffi::WeightOptionsBinding { status, weights: 0, flags: 0, binary: 0 }
}

fn plan_implicit_like_escape(node: &sql_parser::Node, no_backslash_escapes: bool) -> ffi::LikeEscapePlan<'_> {
    let binary_pattern = node.like_expression().is_some_and(|like| like.binary_pattern);
    let plan = crate::predicate::implicit_like_escape(no_backslash_escapes, binary_pattern);
    ffi::LikeEscapePlan { text: plan.text, replace_with: plan.replace_with.unwrap_or_default() }
}

fn cast_descriptor(target: CastTarget, collation: u16) -> (ffi::OperationKind, u32, u16) {
    use ffi::OperationKind as Kind;
    let numeric_accuracy = |kind, precision: i16, scale: i16| {
        let accuracy = u32::from(precision as u16) | (u32::from(scale as u16) << 16);
        (kind, accuracy, 0)
    };
    match target {
        CastTarget::Integer(Signed(_)) => numeric_accuracy(Kind::CastSigned, 0, 0),
        CastTarget::Integer(Unsigned(_)) => numeric_accuracy(Kind::CastUnsigned, 0, 0),
        CastTarget::Decimal { ty: decimal, zero_precision } => numeric_accuracy(
            Kind::CastDecimal,
            if zero_precision { 0 } else { i16::from(decimal.precision()) },
            i16::from(decimal.scale()),
        ),
        CastTarget::Float { precision } => numeric_accuracy(Kind::CastFloat, i16::from(precision), -1),
        CastTarget::Double => numeric_accuracy(Kind::CastDouble, -1, -1),
        CastTarget::Json => numeric_accuracy(Kind::CastJson, 0, 0),
        CastTarget::Temporal { kind, scale } => {
            let kind = match kind {
                TemporalCastKind::Date => Kind::CastDate,
                TemporalCastKind::DateTime => Kind::CastDateTime,
                TemporalCastKind::Time => Kind::CastTime,
                TemporalCastKind::Year => Kind::CastYear,
            };
            numeric_accuracy(kind, 0, scale)
        }
        CastTarget::String { length, kind } => (
            if kind == StringCastKind::BinaryOperator { Kind::CastBinaryOperator } else { Kind::CastString },
            length as u32,
            if kind == StringCastKind::Binary { crate::types::BINARY_COLLATION } else { collation },
        ),
    }
}

fn plan_json_query(node: &sql_parser::Node) -> ffi::JsonQueryPlan<'_> {
    let arguments = crate::scalar::json_query_options(node);
    let source = sql_parser::expression::json_query_source(node);
    ffi::JsonQueryPlan {
        asis: arguments[5] != 0, arguments,
        document: source.document.unwrap_or(node), path: source.path.unwrap_or(node), target: source.target,
        has_document: source.document.is_some(), has_path: source.path.is_some(),
        invalid_quantifier: source.invalid_quantifier.map_or(&[], str::as_bytes),
    }
}

fn plan_json_value_options(node: &sql_parser::Node) -> ffi::JsonValueOptionPlan {
    let ([truncate, ascii, on_empty, on_error, mismatch, mismatch_type], default_null) =
        crate::scalar::json_value_options(node);
    ffi::JsonValueOptionPlan {
        before_empty: [truncate, ascii, on_empty], on_error,
        mismatch_defaults: [mismatch, mismatch_type], default_null,
    }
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

fn bind_load_rhs(
    value: &sql_parser::Node,
    mode: ffi::LoadValueContext,
    reader: core::pin::Pin<&mut ffi::CatalogReader>,
) -> ffi::ScalarBinding {
    let converter = RuntimeTemporalConverter::new(mode.sql_mode);
    let context = QueryContext {
        decimal_literals: mode.decimal_literals,
        infer_decimal_integer: mode.decimal_literals,
        no_backslash_escapes: mode.no_backslash_escapes,
        mysql_dates: mode.mysql_dates,
        min_integer_precision: mode.min_integer_precision,
        connection_collation: mode.collation,
        cast_default_collation: mode.collation,
        utf8_connection: mode.utf8_connection,
        case_sensitive_table_names: mode.case_sensitive_table_names,
        temporal_converter: Some(&converter),
        ..QueryContext::default()
    };
    let catalog = Catalog(std::cell::RefCell::new(reader));
    let (diagnostic, expression) = match crate::bind_load_set_value(value, context, &catalog) {
        Ok(Some(expression)) => (empty_diagnostic(ffi::BindStatus::Bound), expression),
        Ok(None) => (empty_diagnostic(ffi::BindStatus::Unsupported), Expression::Null),
        Err(error) => (diagnostic(error), Expression::Null),
    };
    encode_scalar_binding(diagnostic, expression)
}

fn bind_stored_expression(
    value: &sql_parser::Node,
    table: ffi::TableFacts,
    mode: ffi::StoredExpressionContext,
    reader: core::pin::Pin<&mut ffi::CatalogReader>,
) -> ffi::ScalarBinding {
    let context = QueryContext {
        decimal_literals: mode.decimal_literals,
        infer_decimal_integer: mode.infer_decimal_integer,
        no_backslash_escapes: mode.no_backslash_escapes,
        min_integer_precision: mode.min_integer_precision,
        no_unsigned_subtraction: mode.no_unsigned_subtraction,
        div_precision_increment: mode.div_precision_increment,
        connection_collation: mode.collation,
        cast_default_collation: mode.collation,
        utf8_connection: mode.utf8_connection,
        unicode_column_names: true,
        identifier_names_equal,
        ..QueryContext::default()
    };
    let catalog = Catalog(std::cell::RefCell::new(reader));
    use crate::constraint::StoredExpression;
    let kind = match mode.kind {
        ffi::StoredExpressionKind::Check => Some(StoredExpression::Check),
        ffi::StoredExpressionKind::GeneratedInteger => Some(StoredExpression::GeneratedInteger),
        ffi::StoredExpressionKind::GeneratedText => Some(StoredExpression::GeneratedText),
        ffi::StoredExpressionKind::DefaultInteger => Some(StoredExpression::DefaultInteger),
        ffi::StoredExpressionKind::DefaultText => Some(StoredExpression::DefaultText),
        _ => None,
    };
    let expression = kind.and_then(|kind| {
        let table = if matches!(kind, StoredExpression::DefaultInteger | StoredExpression::DefaultText) {
            None
        } else if let Ok(RelationLookup::Table(table)) = table_lookup(table) {
            Some(table)
        } else {
            return None;
        };
        crate::constraint::bind_stored_expression(value, table, mode.relation, kind, context, &catalog)
    });
    match expression {
        Some(expression) => encode_scalar_binding(empty_diagnostic(ffi::BindStatus::Bound), expression),
        None => encode_scalar_binding(empty_diagnostic(ffi::BindStatus::Unsupported), Expression::Null),
    }
}

fn encode_scalar_binding(diagnostic: ffi::Diagnostic, expression: Expression) -> ffi::ScalarBinding {
    let mut program = EncodedExpressions::default();
    let expression = program.expression(expression);
    ffi::ScalarBinding {
        diagnostic,
        expression,
        operations: program.operations,
        operands: program.operands,
        literal_bytes: program.literal_bytes,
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

use crate::sources::{JsonTableColumn, JsonTableDefinition, JsonTableName};

fn json_table_column_binding<'a, S, N>(
    column: &JsonTableColumn<S, N>,
    syntax: &'a sql_parser::Node,
    name: &'a [u8],
) -> ffi::JsonTableColumnBinding<'a> {
    ffi::JsonTableColumnBinding {
        syntax, id: column.id, parent: column.parent, output: column.output,
        end: column.end, kind: column.kind, name, name_quoted: column.name_quoted,
        name_status: match column.name_status {
            JsonTableName::Valid => ffi::JsonTableName::Valid,
            JsonTableName::Missing => ffi::JsonTableName::Missing,
            JsonTableName::TrailingSpace => ffi::JsonTableName::TrailingSpace,
            JsonTableName::Duplicate => ffi::JsonTableName::Duplicate,
        },
    }
}

fn bind_json_table_columns(table: &sql_parser::Node) -> Vec<ffi::JsonTableColumnBinding<'_>> {
    crate::sources::bind_json_table_columns(table, ffi::identifier_names_equal)
        .iter()
        .map(|column| json_table_column_binding(column, column.syntax, column.name))
        .collect()
}

fn bound_json_table_path(definition: &JsonTableDefinition) -> &sql_parser::Node {
    &definition.path
}

fn bound_json_table_columns(definition: &JsonTableDefinition) -> Vec<ffi::JsonTableColumnBinding<'_>> {
    definition.columns.iter()
        .map(|column| json_table_column_binding(column, &column.syntax, &column.name))
        .collect()
}

fn bind_unnest(node: &sql_parser::Node) -> ffi::UnnestBinding<'_> {
    let mut result = ffi::UnnestBinding { status: ffi::BindStatus::Unsupported, name: &[], columns: Vec::new() };
    if let Some(table) = node.as_unnest_table() {
        if let Some(bound) = crate::sources::BoundUnnest::bind(table) {
            result.status = ffi::BindStatus::Bound;
            result.name = bound.name();
            result.columns = bound.columns().map(|(argument, name)| ffi::UnnestColumn { argument, name }).collect();
        } else {
            result.status = ffi::BindStatus::UnnestColumnCount;
        }
    }
    result
}

fn bind_hybrid_search_argument(node: &sql_parser::Node) -> ffi::HybridSearchArgumentBinding<'_> {
    use crate::sources::HybridSearchArgument;
    use ffi::HybridSearchArgumentKind as Kind;
    let (kind, bytes) = match crate::sources::bind_hybrid_search_argument(node) {
        HybridSearchArgument::Text(bytes) => (Kind::Text, bytes),
        HybridSearchArgument::NumericText(bytes) => (Kind::NumericText, bytes),
        HybridSearchArgument::UserVariable(bytes) => (Kind::UserVariable, bytes),
        HybridSearchArgument::Null => (Kind::Null, &[][..]),
        HybridSearchArgument::InvalidType => (Kind::InvalidType, &[][..]),
        HybridSearchArgument::Constant => (Kind::Constant, &[][..]),
    };
    ffi::HybridSearchArgumentBinding { kind, bytes }
}

fn bind_partitions(nodes: &[sql_parser::Node], table: &ffi::TableSchemaReader) -> ffi::PartitionBinding {
    let result = crate::PartitionSelection::bind(nodes, folded_identifier, |name| {
        let mut ids = Vec::new();
        match table.read_partition_ids(name, &mut ids) {
            0 => Ok(ids),
            error => Err(error),
        }
    });
    match result {
        Ok(selection) => encode_partition_selection(selection),
        Err((failed_name, error)) => ffi::PartitionBinding {
            names: Vec::new(), ids: Vec::new(), error, failed_name,
        },
    }
}

fn encode_partition_selection(selection: crate::PartitionSelection) -> ffi::PartitionBinding {
    ffi::PartitionBinding {
        names: selection.names.into_iter().map(|bytes| ffi::PartitionName { bytes }).collect(),
        ids: selection.ids,
        ..Default::default()
    }
}

impl ffi::Aggregation {
    fn from_distinct(distinct: bool) -> Self {
        if distinct { Self::Distinct } else { Self::All }
    }
}

fn identifier_names_equal(left: &[u8], right: &[u8]) -> bool {
    if left.is_ascii() && right.is_ascii() {
        left.eq_ignore_ascii_case(right)
    } else {
        ffi::identifier_names_equal(left, right)
    }
}

fn fold_identifier_name(name: &[u8]) -> Vec<u8> {
    if name.is_ascii() {
        name.to_ascii_lowercase()
    } else {
        folded_identifier(name)
    }
}

fn folded_identifier(name: &[u8]) -> Vec<u8> {
    let mut folded = name.to_vec();
    let length = ffi::fold_identifier(&mut folded);
    folded.truncate(length);
    folded
}

fn bind_values_table_rows(rows: &[sql_parser::Node], row_alias: bool, target_width: usize,
                          max_columns: usize) -> ffi::ValuesLayout<'_> {
    let target = if row_alias { crate::values::RowTarget::RowAlias(target_width) } else { crate::values::RowTarget::Query };
    encode_values_layout(rows, target, max_columns)
}

fn bind_values_insert_rows(rows: &[sql_parser::Node], columns: usize, mapped: usize,
                           max_columns: usize) -> ffi::ValuesLayout<'_> {
    encode_values_layout(rows, crate::values::RowTarget::Insert { columns, mapped }, max_columns)
}

fn encode_values_layout(rows: &[sql_parser::Node], target: crate::values::RowTarget,
                        max_columns: usize) -> ffi::ValuesLayout<'_> {
    let widths = rows.iter().map(|row| sql_parser::query::row_elements(row).len());
    let layout = crate::values::bind_rows(widths, target, max_columns);
    ffi::ValuesLayout {
        rows: &rows[..layout.valid_rows],
        width: layout.width,
        diagnostic: layout.error.map_or_else(|| empty_diagnostic(ffi::BindStatus::Bound), diagnostic),
    }
}

fn bind_load_source(statement: &sql_parser::Node, enabled: bool, client_capable: bool, session_error: i32) -> ffi::LoadSourceBinding<'_> {
    use crate::{BoundLoadSource, LoadPaths, LoadSourceError};
    use ffi::{LoadPath, LoadPathKind, LoadSourceStatus};
    let result = BoundLoadSource::bind(statement, || match session_error {
        0 => Ok(enabled && client_capable),
        code => Err(code),
    });
    match result {
        Ok(bound) => {
            let (kind, paths) = match bound.paths {
                LoadPaths::Client => (LoadPathKind::Client, Vec::new()),
                LoadPaths::ServerPattern(bytes) => (LoadPathKind::ServerPattern, vec![LoadPath { bytes }]),
                LoadPaths::ServerFiles(files) => (LoadPathKind::ServerFiles, files.into_iter().map(|bytes| LoadPath { bytes }).collect()),
            };
            ffi::LoadSourceBinding { status: LoadSourceStatus::Bound, kind, paths, filename: bound.filename,
                duplicate: bound.duplicate, skip_rows: bound.skip_rows }
        }
        Err(error) => ffi::LoadSourceBinding {
            status: match error {
                LoadSourceError::InvalidStatement => LoadSourceStatus::InvalidStatement,
                LoadSourceError::InvalidRowCount => LoadSourceStatus::InvalidRowCount,
                LoadSourceError::LocalDisabled => LoadSourceStatus::LocalDisabled,
                LoadSourceError::MultipleClientFiles => LoadSourceStatus::MultipleClientFiles,
                LoadSourceError::MissingFile => LoadSourceStatus::MissingFile,
                LoadSourceError::Session(_) => LoadSourceStatus::SessionError,
            },
            kind: LoadPathKind::ServerFiles, paths: Vec::new(), filename: &[],
            duplicate: ffi::LoadDuplicate::Stop, skip_rows: 0,
        },
    }
}

fn bind_load_format(statement: &sql_parser::Node, no_default_escape: bool) -> ffi::LoadFormatBinding {
    match crate::LoadFileFormat::bind(statement, no_default_escape) {
        Some(format) => ffi::LoadFormatBinding {
            valid: true, optionally_enclosed: format.optionally_enclosed, non_ascii: format.non_ascii,
            separators: format.separators.into_iter().map(|(kind, bytes)| ffi::LoadSeparator { kind, bytes }).collect(),
        },
        None => ffi::LoadFormatBinding { valid: false, optionally_enclosed: false, non_ascii: false, separators: Vec::new() },
    }
}

fn bind_load_hints(nodes: &[sql_parser::Node], maximum_timeout: i64) -> ffi::LoadHintsBinding<'_> {
    use ffi::LoadHintWarningKind as Kind;
    let hints = crate::bind_load_hints(nodes, maximum_timeout);
    ffi::LoadHintsBinding {
        timeout: hints.timeout,
        parallel_threads: hints.parallel_threads,
        batch_size: hints.batch_size,
        batch_buffer: hints.batch_buffer.unwrap_or_default(),
        log_level: hints.log_level.unwrap_or_default(),
        gather_statistics: hints.gather_statistics,
        no_gather_statistics: hints.no_gather_statistics,
        warnings: hints.warnings.into_iter().map(|warning| {
            let (kind, detail) = match warning {
                crate::LoadHintWarning::TimeoutTruncated => (Kind::TimeoutTruncated, 0),
                crate::LoadHintWarning::InvalidLogLevel(code) => (Kind::InvalidLogLevel, code),
                crate::LoadHintWarning::Unused(kind) => (Kind::Unused, i32::from(kind.repr)),
            };
            ffi::LoadHintWarning { kind, detail }
        }).collect(),
    }
}

fn bind_load_input_fields(
    inputs: &[sql_parser::Node],
    columns: &[ffi::LoadColumnFacts<'_>],
    database: &[u8],
    lowercase_qualifiers: bool,
    include_hidden: bool,
    reader: &ffi::TableSchemaReader,
) -> ffi::LoadFieldsBinding {
    use crate::{BoundLoadField, LoadColumn, LoadFieldScope};
    use ffi::{LoadFieldKind, LoadFieldsStatus};

    let columns: Vec<_> = columns.iter().map(|facts| LoadColumn {
        id: facts.id,
        name: facts.name,
        hidden: facts.hidden,
        invisible: facts.invisible,
        virtual_generated: facts.virtual_generated,
    }).collect();
    let scope = LoadFieldScope { qualifier: database, lowercase_qualifiers, include_hidden };
    let (status, name, fields) = match crate::bind_load_fields(inputs, scope, &columns, reader) {
        Ok(fields) => {
            let fields = fields.into_iter().map(|field| {
                let (kind, column_id, name) = match field {
                    BoundLoadField::Column { id, name } => (LoadFieldKind::Column, id, name),
                    BoundLoadField::Variable(name) => (LoadFieldKind::Variable, 0, name),
                    BoundLoadField::Ignored => (LoadFieldKind::Ignore, 0, &[][..]),
                };
                ffi::LoadFieldBinding { kind, column_id, name: name.to_vec() }
            }).collect();
            (LoadFieldsStatus::Bound, Vec::new(), fields)
        }
        Err(error) => {
            let (status, name) = load_field_error(error);
            (status, name, Vec::new())
        }
    };
    ffi::LoadFieldsBinding { status, name, fields }
}

fn bind_load_set_target(
    target: &sql_parser::Node,
    table: &[u8],
    lowercase_qualifiers: bool,
    include_hidden: bool,
    reader: &ffi::TableSchemaReader,
) -> ffi::LoadAssignmentTargetBinding {
    let scope = crate::LoadFieldScope { qualifier: table, lowercase_qualifiers, include_hidden };
    let (status, column_id, name) = match crate::bind_load_assignment_target(target, scope, reader) {
        Ok(column) => (ffi::LoadFieldsStatus::Bound, column.id, column.name.to_vec()),
        Err(error) => {
            let (status, name) = load_field_error(error);
            (status, 0, name)
        }
    };
    ffi::LoadAssignmentTargetBinding { status, column_id, name }
}

fn load_field_error(error: crate::LoadFieldError<'_>) -> (ffi::LoadFieldsStatus, Vec<u8>) {
    use crate::LoadFieldError;
    use ffi::LoadFieldsStatus;

    match error {
        LoadFieldError::MalformedField => (LoadFieldsStatus::MalformedField, Vec::new()),
        LoadFieldError::EmptyColumnName => (LoadFieldsStatus::EmptyColumnName, Vec::new()),
        LoadFieldError::UnknownColumn => (LoadFieldsStatus::UnknownColumn, Vec::new()),
        LoadFieldError::UnknownQualifiedColumn(name) => (LoadFieldsStatus::UnknownQualifiedColumn, name),
        LoadFieldError::DuplicateColumn(name) => (LoadFieldsStatus::DuplicateColumn, name.to_vec()),
        LoadFieldError::GeneratedAssignment(name) => (LoadFieldsStatus::GeneratedAssignment, name.to_vec()),
    }
}

impl crate::LoadNames for ffi::TableSchemaReader {
    fn find_column(&self, name: &[u8]) -> Option<crate::LoadColumnIdentity> {
        let facts = self.find_column(name);
        facts.found.then_some(crate::LoadColumnIdentity {
            id: facts.id, hidden: facts.hidden, generated: facts.generated,
        })
    }

    fn fold_qualifier(&self, name: &[u8]) -> Vec<u8> {
        folded_identifier(name)
    }

    fn qualifier_matches(&self, qualifier: &[u8], database: &[u8]) -> bool {
        ffi::load_qualifier_matches(qualifier, database)
    }
}

struct Catalog<'a>(std::cell::RefCell<core::pin::Pin<&'a mut ffi::CatalogReader>>);

pub struct RuntimeTemporalConverter {
    sql_mode: u64,
    invalid_temporal: std::cell::Cell<bool>,
}

impl RuntimeTemporalConverter {
    pub fn new(sql_mode: u64) -> Self {
        Self {
            sql_mode,
            invalid_temporal: std::cell::Cell::new(false),
        }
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
            ffi::TemporalConversionStatus::InvalidValue => {
                self.invalid_temporal.set(true);
                Ok(TemporalValue::Invalid)
            }
            _ => Err(TemporalConversionError::System(result.error)),
        }
    }
}

impl CatalogSnapshot for Catalog<'_> {
    type Error = i32;

    fn has_stored_function(&self, database: &[u8], name: &[u8]) -> bool {
        self.0.borrow().has_stored_function(database, name)
    }

    fn identifier_names_equal(&self, left: &[u8], right: &[u8]) -> bool {
        identifier_names_equal(left, right)
    }

    fn charset_collation(&self, name: &[u8]) -> Option<u16> {
        let collation = ffi::charset_collation(name);
        (collation != 0).then_some(collation)
    }

    fn explicit_collation(&self, name: &[u8], source_collation: u16) -> Option<u16> {
        let collation = ffi::explicit_collation(name, source_collation);
        (collation != 0).then_some(collation)
    }

    fn fold_partition_name(&self, name: &[u8]) -> Vec<u8> {
        folded_identifier(name)
    }

    fn read_partition_ids(&self, table: u64, name: &[u8]) -> Option<Vec<u64>> {
        let mut ids = Vec::new();
        (self.0.borrow().read_table_partition_ids(table, name, &mut ids) == 0).then_some(ids)
    }

    fn read_tables(&self, names: &[TableName<'_>]) -> Vec<Result<RelationLookup, Self::Error>> {
        self.lookup_tables(names, false, false)
    }

    fn read_view_tables(
        &self, names: &[TableName<'_>], include_hidden_rowid: bool,
    ) -> Vec<Result<RelationLookup, Self::Error>> {
        self.lookup_tables(names, true, include_hidden_rowid)
    }

    fn read_hybrid_tables(&self, names: &[TableName<'_>]) -> Vec<Result<RelationLookup, Self::Error>> {
        self.lookup_tables(names, false, true)
    }

    fn generate_hybrid_query(&self, source: &sql_parser::Node) -> Option<Vec<u8>> {
        let sql = self.0.borrow().generate_hybrid_query(source);
        (!sql.is_empty()).then_some(sql)
    }
}

impl Catalog<'_> {
    fn lookup_tables(&self, names: &[TableName<'_>], persistent_only: bool, include_hidden_rowid: bool) -> Vec<Result<RelationLookup, i32>> {
        let requests: Vec<_> = names
            .iter()
            .map(|name| ffi::TableRequest {
                database: name.database,
                name: name.name,
            })
            .collect();
        self.0
            .borrow_mut()
            .as_mut()
            .read_tables(&requests, persistent_only, include_hidden_rowid)
            .into_iter()
            .map(table_lookup)
            .collect()
    }
}

fn table_lookup(facts: ffi::TableFacts) -> Result<RelationLookup, i32> {
    Ok(match facts.status {
        ffi::LookupStatus::Table => RelationLookup::Table(Table {
            id: facts.id,
            version: facts.version,
            has_triggers: facts.has_triggers,
            columns: facts
                .columns
                .into_iter()
                .map(|column| Column {
                    id: column.id,
                    name: column.name,
                    visibility: if column.hidden {
                        ColumnVisibility::Hidden
                    } else if column.invisible {
                        ColumnVisibility::Invisible
                    } else {
                        ColumnVisibility::Visible
                    },
                    not_null_for_read: column.not_null_for_read,
                    auto_increment: column.auto_increment,
                    generated: column.generated,
                    ty: column_type(column.ty),
                })
                .collect(),
        }),
        ffi::LookupStatus::View => RelationLookup::View(crate::catalog::View {
            id: facts.id,
            version: facts.version,
            definition: facts.view_sql,
        }),
        ffi::LookupStatus::Missing => RelationLookup::Missing,
        ffi::LookupStatus::Unsupported => RelationLookup::Unsupported,
        _ => return Err(facts.error),
    })
}

fn decode_catalog_scalar(scalar: ffi::CatalogScalar, width: u32) -> ScalarType {
    match scalar {
        ffi::CatalogScalar::Signed8 => ScalarType::Integer(Signed(Bits8)),
        ffi::CatalogScalar::Signed16 => ScalarType::Integer(Signed(Bits16)),
        ffi::CatalogScalar::Signed24 => ScalarType::Integer(Signed(Bits24)),
        ffi::CatalogScalar::Signed32 => ScalarType::Integer(Signed(Bits32)),
        ffi::CatalogScalar::Signed64 => ScalarType::Integer(Signed(Bits64)),
        ffi::CatalogScalar::Unsigned8 => ScalarType::Integer(Unsigned(Bits8)),
        ffi::CatalogScalar::Unsigned16 => ScalarType::Integer(Unsigned(Bits16)),
        ffi::CatalogScalar::Unsigned24 => ScalarType::Integer(Unsigned(Bits24)),
        ffi::CatalogScalar::Unsigned32 => ScalarType::Integer(Unsigned(Bits32)),
        ffi::CatalogScalar::Unsigned64 => ScalarType::Integer(Unsigned(Bits64)),
        ffi::CatalogScalar::Float32 => ScalarType::Float32,
        ffi::CatalogScalar::Float64 => ScalarType::Float64,
        ffi::CatalogScalar::UnsignedFloat32 => ScalarType::UnsignedFloat32,
        ffi::CatalogScalar::UnsignedFloat64 => ScalarType::UnsignedFloat64,
        ffi::CatalogScalar::Decimal => ScalarType::Decimal,
        ffi::CatalogScalar::UnsignedDecimal => ScalarType::UnsignedDecimal,
        ffi::CatalogScalar::CompactDecimal => ScalarType::CompactDecimal,
        ffi::CatalogScalar::DateTime => ScalarType::DateTime,
        ffi::CatalogScalar::Timestamp => ScalarType::Timestamp,
        ffi::CatalogScalar::Date => ScalarType::Date,
        ffi::CatalogScalar::Time => ScalarType::Time,
        ffi::CatalogScalar::Year => ScalarType::Year,
        ffi::CatalogScalar::MysqlDate => ScalarType::MysqlDate,
        ffi::CatalogScalar::MysqlDateTime => ScalarType::MysqlDateTime,
        ffi::CatalogScalar::Character => ScalarType::Character,
        ffi::CatalogScalar::Varchar => ScalarType::Varchar,
        ffi::CatalogScalar::TinyText => ScalarType::TinyText,
        ffi::CatalogScalar::Text => ScalarType::Text,
        ffi::CatalogScalar::MediumText => ScalarType::MediumText,
        ffi::CatalogScalar::LongText => ScalarType::LongText,
        ffi::CatalogScalar::Bit => ScalarType::Bit,
        ffi::CatalogScalar::Enum => ScalarType::Enum,
        ffi::CatalogScalar::Set => ScalarType::Set,
        ffi::CatalogScalar::Json => ScalarType::Json,
        ffi::CatalogScalar::HexString => ScalarType::HexString,
        ffi::CatalogScalar::DenseVector => ScalarType::DenseVector(width as u16),
        ffi::CatalogScalar::SparseVector => ScalarType::SparseVector,
        _ => unreachable!("catalog reader emits a supported scalar type"),
    }
}

fn decode_collection_element(scalar: ScalarType, width: u32) -> crate::types::ArrayElement {
    use crate::types::ArrayElement;
    match scalar {
        ScalarType::Integer(kind) => ArrayElement::Integer(kind),
        ScalarType::Float32 => ArrayElement::Float32,
        ScalarType::Float64 => ArrayElement::Float64,
        ScalarType::UnsignedFloat32 => ArrayElement::UnsignedFloat32,
        ScalarType::UnsignedFloat64 => ArrayElement::UnsignedFloat64,
        ScalarType::Varchar => ArrayElement::Varchar(width),
        ScalarType::DenseVector(dimensions) => ArrayElement::Vector(dimensions),
        _ => unreachable!("catalog reader emits a supported collection element"),
    }
}

fn column_type(fact: ffi::TypeFacts) -> ColumnType {
    let scalar = decode_catalog_scalar(fact.scalar, fact.collection_width);
    let scalar = if fact.map_key_scalar != ffi::CatalogScalar::Unsupported {
        let key = decode_catalog_scalar(fact.map_key_scalar, fact.map_key_width);
        ScalarType::Map {
            key: decode_collection_element(key, fact.map_key_width),
            value: decode_collection_element(scalar, fact.collection_width),
            value_depth: fact.array_depth,
        }
    } else if fact.array_depth != 0 {
        ScalarType::Array {
            element: decode_collection_element(scalar, fact.collection_width),
            depth: fact.array_depth,
        }
    } else {
        scalar
    };
    ColumnType {
        scalar,
        nullable: fact.nullable,
        precision: fact.precision,
        scale: fact.scale,
        length: fact.length,
        length_in_characters: fact.length_in_characters,
        collation: fact.collation,
    }
}

impl ParameterFacts for Catalog<'_> {
    fn parameter(&self, index: usize) -> ParameterLookup {
        let fact = self.0.borrow().as_ref().get_ref().read_parameter(index);
        match fact.status {
            ffi::ParameterStatus::Prepare => ParameterLookup::Prepare,
            ffi::ParameterStatus::Null => ParameterLookup::Value(ParameterType::Null),
            ffi::ParameterStatus::Scalar => {
                ParameterLookup::Value(ParameterType::Scalar(column_type(fact.ty)))
            }
            ffi::ParameterStatus::Missing => ParameterLookup::Missing,
            _ => ParameterLookup::Unsupported,
        }
    }

    fn projection_template(&self, projection: &sql_parser::Node) -> Option<ProjectionTemplate> {
        let template = self
            .0
            .borrow()
            .as_ref()
            .get_ref()
            .read_projection_template(projection);
        template.present.then_some(ProjectionTemplate {
            name: template.name,
            questions: template.questions,
            parameters: template.parameters,
            negative_parameters: template.negative_parameters,
            escaped_string: template.escaped_string,
            null_literal: template.null_literal,
        })
    }
}

fn empty_diagnostic(status: ffi::BindStatus) -> ffi::Diagnostic {
    ffi::Diagnostic {
        status,
        catalog_error: 0,
        database: Vec::new(),
        name: Vec::new(),
        scope: ffi::ColumnScope::FieldList,
    }
}

fn into_placement_error(nested: bool, view_definition: bool) -> ffi::Diagnostic {
    crate::output::into_placement_error(nested, view_definition)
        .map_or_else(|| empty_diagnostic(ffi::BindStatus::Bound), diagnostic)
}

fn into_variable_error(name: &[u8], prepared: bool) -> ffi::Diagnostic {
    diagnostic(crate::IntoVariableError::new(name, prepared).bind_error())
}

fn diagnostic(error: BindError<i32>) -> ffi::Diagnostic {
    use ffi::BindStatus;
    let mut diagnostic = empty_diagnostic(BindStatus::Unsupported);
    diagnostic.status = match error {
        BindError::InvalidView { database, name } => {
            diagnostic.database = database;
            diagnostic.name = name;
            BindStatus::InvalidView
        }
        BindError::RecursiveView { database, name } => {
            diagnostic.database = database;
            diagnostic.name = name;
            BindStatus::RecursiveView
        }
        BindError::InvalidSourceSpan => BindStatus::InvalidSourceSpan,
        BindError::MissingParameter => BindStatus::MissingParameter,
        BindError::ViewVariable => BindStatus::ViewVariable,
        BindError::JsonValueDefaultNull => BindStatus::JsonValueDefaultNull,
        BindError::UndeclaredIntoVariable(name) => {
            diagnostic.name = name;
            BindStatus::UndeclaredIntoVariable
        }
        BindError::UnsupportedPreparedIntoVariable => BindStatus::UnsupportedPreparedIntoVariable,
        BindError::InappropriateInto => BindStatus::InappropriateInto,
        BindError::ViewInto => BindStatus::ViewInto,
        BindError::NoDatabase => BindStatus::NoDatabase,
        BindError::SafeUpdatesRequiresFilter => BindStatus::SafeUpdatesRequiresFilter,
        BindError::MissingTable { database, name } => {
            diagnostic.database = database;
            diagnostic.name = name;
            BindStatus::MissingTable
        }
        BindError::UnknownColumn(name, scope) => {
            diagnostic.name = name;
            diagnostic.scope = scope.into();
            BindStatus::UnknownColumn
        }
        BindError::AmbiguousColumn(name, scope) => {
            diagnostic.name = name;
            diagnostic.scope = scope.into();
            BindStatus::AmbiguousColumn
        }
        BindError::UnknownDeleteTarget(name) => {
            diagnostic.name = name;
            BindStatus::UnknownDeleteTarget
        }
        BindError::NonUpdatableUpdateTarget(name) => {
            diagnostic.name = name;
            BindStatus::NonUpdatableUpdateTarget
        }
        BindError::NonUpdatableDeleteTarget(name) => {
            diagnostic.name = name;
            BindStatus::NonUpdatableDeleteTarget
        }
        BindError::DuplicateTable(name) => {
            diagnostic.name = name;
            BindStatus::DuplicateTable
        }
        BindError::DuplicateWriteColumn(name) => {
            diagnostic.name = name;
            BindStatus::DuplicateWriteColumn
        }
        BindError::DuplicateDerivedColumn(name) => {
            diagnostic.name = name;
            BindStatus::DuplicateDerivedColumn
        }
        BindError::DerivedColumnCount => BindStatus::DerivedColumnCount,
        BindError::CommonTableColumnCount => BindStatus::CommonTableColumnCount,
        BindError::RecursiveCteRequiresUnion => BindStatus::RecursiveCteRequiresUnion,
        BindError::RecursiveCteRequiresAnchor => BindStatus::RecursiveCteRequiresAnchor,
        BindError::RecursiveCteMultipleBranches => BindStatus::RecursiveCteMultipleBranches,
        BindError::RecursiveCteOneReference => BindStatus::RecursiveCteOneReference,
        BindError::RecursiveCteNestedReference => BindStatus::RecursiveCteNestedReference,
        BindError::RecursiveCteDistinct => BindStatus::RecursiveCteDistinct,
        BindError::RecursiveCteInvalidBranch => BindStatus::RecursiveCteInvalidBranch,
        BindError::RecursiveCteJoin => BindStatus::RecursiveCteJoin,
        BindError::SetColumnCount => BindStatus::SetColumnCount,
        BindError::EmptyValuesRow => BindStatus::EmptyValuesRow,
        BindError::TooManyValuesColumns => BindStatus::TooManyValuesColumns,
        BindError::ValuesTargetColumnCount(row) => {
            diagnostic.catalog_error = row as i32;
            BindStatus::ValuesTargetColumnCount
        }
        BindError::GeneratedValuesTarget { table, column } => {
            diagnostic.database = table;
            diagnostic.name = column;
            BindStatus::GeneratedValuesTarget
        }
        BindError::SetOrderTable(table) => {
            diagnostic.name = table;
            BindStatus::SetOrderTable
        }
        BindError::SubqueryColumnCount(width) => {
            diagnostic.catalog_error = width as i32;
            BindStatus::SubqueryColumnCount
        }
        BindError::NoTablesUsed => BindStatus::NoTablesUsed,
        BindError::DuplicateStar => BindStatus::DuplicateStar,
        BindError::UnknownStarTable(name) => {
            diagnostic.name = name;
            BindStatus::UnknownStarTable
        }
        BindError::QualifiedUsingColumn => BindStatus::QualifiedUsingColumn,
        BindError::UnsupportedNaturalJoinSource => BindStatus::UnsupportedNaturalJoinSource,
        BindError::InvalidAggregate => BindStatus::InvalidAggregate,
        BindError::DistinctNotAllowed => BindStatus::DistinctNotAllowed,
        BindError::DuplicateLambdaParameter => BindStatus::DuplicateLambdaParameter,
        BindError::LambdaArgumentCount => BindStatus::LambdaArgumentCount,
        BindError::MapArgumentCount => BindStatus::MapArgumentCount,
        BindError::UnnestColumnCount => BindStatus::UnnestColumnCount,
        BindError::InvalidGroupKey(name) => {
            diagnostic.name = name;
            BindStatus::InvalidGroupKey
        }
        BindError::NestedGroupRow => BindStatus::NestedGroupRow,
        BindError::SelectOptions(error) => select_options_status(error),
        BindError::Window(error) => {
            use crate::WindowError;
            match error {
                WindowError::InvalidPlacement => BindStatus::InvalidWindowPlacement,
                WindowError::InvalidUse => BindStatus::InvalidWindowUse,
                WindowError::PositionalOrder => BindStatus::PositionalWindowOrder,
                WindowError::ArgumentCount(name) => {
                    diagnostic.name = name;
                    BindStatus::WindowArgumentCount
                }
                WindowError::ArgumentQuantifier(name) => {
                    diagnostic.name = name;
                    BindStatus::WindowArgumentQuantifier
                }
                WindowError::NonConstantPosition => BindStatus::NonConstantWindowPosition,
                WindowError::TooManyDefinitions => BindStatus::TooManyNamedWindows,
                WindowError::MissingDefinition => BindStatus::MissingWindowDefinition,
                WindowError::CyclicDefinition => BindStatus::CyclicWindowDefinition,
                WindowError::DuplicateDefinition => BindStatus::DuplicateWindowDefinition,
                WindowError::UnknownDefinition(name) => {
                    diagnostic.name = name;
                    BindStatus::UnknownWindowDefinition
                }
                WindowError::Frame(error) => window_frame_status(error),
                WindowError::InheritedFrame(name) => {
                    diagnostic.name = name;
                    BindStatus::InheritedWindowFrame
                }
                WindowError::InheritedPartition => BindStatus::InheritedWindowPartition,
                WindowError::InheritedOrder { name, parent } => {
                    diagnostic.name = name;
                    diagnostic.database = parent;
                    BindStatus::InheritedWindowOrder
                }
            }
        }
        BindError::Catalog(code) => {
            diagnostic.catalog_error = code;
            BindStatus::CatalogError
        }
        BindError::TemporalConversion(error) => {
            if let TemporalConversionError::System(code) = error {
                diagnostic.catalog_error = code;
            }
            BindStatus::TemporalConversionError
        }
    };
    diagnostic
}

fn plan_named_windows(definitions: &[sql_parser::Node]) -> ffi::NamedWindowPlan {
    let (order, error) = crate::window::named_window_order(definitions, ffi::identifier_names_equal);
    let diagnostic = error.map_or_else(
        || empty_diagnostic(ffi::BindStatus::Bound),
        |error| diagnostic(BindError::Window(error)),
    );
    ffi::NamedWindowPlan { order, diagnostic }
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

fn window_frame_status(error: crate::window_frame::FrameError) -> ffi::BindStatus {
    use crate::window_frame::FrameError;
    match error {
        FrameError::Syntax => ffi::BindStatus::WindowFrameSyntax,
        FrameError::RangeOrder => ffi::BindStatus::WindowRangeOrder,
        FrameError::InvalidUse => ffi::BindStatus::InvalidWindowUse,
    }
}

fn canonical_window_frame(
    frame: ffi::WindowFrame,
    has_frame: bool,
    between: bool,
    written: bool,
    order_keys: usize,
    ignores_frame: bool,
) -> ffi::WindowFrameResult {
    use crate::window_frame::{ExplicitFrame, normalize};
    let explicit = has_frame.then_some(ExplicitFrame {
        unit: frame.unit,
        start: frame.start,
        end: between.then_some(frame.end),
    });
    match normalize(explicit, written, order_keys, ignores_frame) {
        Ok(frame) => ffi::WindowFrameResult {
            status: ffi::BindStatus::Bound,
            frame: frame.into(),
        },
        Err(error) => ffi::WindowFrameResult {
            status: window_frame_status(error),
            frame,
        },
    }
}

impl From<crate::window_frame::Frame> for ffi::WindowFrame {
    fn from(frame: crate::window_frame::Frame) -> Self {
        Self {
            unit: frame.unit,
            start: frame.start,
            end: frame.end,
        }
    }
}

unsafe fn bind_statement(
    syntax: &sql_parser::Node,
    input: ffi::ParseInput<'_>,
    insert_target: ffi::TableFacts,
    default_database: &[u8],
    modes: ffi::Context,
    values_target: &[ffi::ValuesTargetColumn<'_>],
    reader: core::pin::Pin<&mut ffi::CatalogReader>,
) -> ffi::StatementBinding {
    let values_target: Vec<_> = values_target
        .iter()
        .map(|column| crate::ValuesTargetColumn {
            table: column.table,
            name: column.name,
            generated: column.generated,
        })
        .collect();
    let temporal_converter = RuntimeTemporalConverter::new(modes.sql_mode);
    let view_definitions = (input.view_stack.low < input.view_stack.high)
        .then(|| crate::ViewDefinitions::new(input.view_mode, input.view_stack));
    let generated_source_sequence = core::cell::Cell::new(modes.initial_subquery_id);
    let anonymous_view_sequence = core::cell::Cell::new(modes.initial_anonymous_view_id);
    let context = StatementContext {
        query: QueryContext {
            decimal_literals: modes.decimal_literals,
            mysql_dates: modes.mysql_dates,
            sql_auto_is_null: modes.sql_auto_is_null,
            temporal_converter: Some(&temporal_converter),
            view_definitions: view_definitions.as_ref(),
            creating_view: (!input.creating_view.name.is_empty()).then_some(TableName {
                database: input.creating_view.database, name: input.creating_view.name,
            }),
            infer_decimal_integer: modes.infer_decimal_integer,
            min_integer_precision: modes.min_integer_precision,
            no_unsigned_subtraction: modes.no_unsigned_subtraction,
            no_backslash_escapes: modes.no_backslash_escapes,
            div_precision_increment: modes.div_precision_increment,
            inlist_rewrite_threshold: modes.inlist_rewrite_threshold,
            unicode_column_names: false,
            order_parameter: match modes.order_parameter {
                ffi::OrderParameterMode::Prepare => OrderParameter::Prepare,
                ffi::OrderParameterMode::Constant => OrderParameter::Constant,
                _ => OrderParameter::Unsupported,
            },
            // SAFETY: The caller borrows the parser effects for this binding request.
            parameterization: unsafe { input.effects.as_ref() },
            default_database,
            case_sensitive_table_names: modes.case_sensitive_table_names,
            lowercase_table_names: modes.lowercase_table_names,
            identifier_names_equal,
            fold_identifier: fold_identifier_name,
            allow_union_values: modes.allow_union_values,
            generated_source_sequence: Some(&generated_source_sequence),
            anonymous_view_sequence: Some(&anonymous_view_sequence),
            max_query_block_name_len: modes.max_query_block_name_len,
            values_source_max_columns: modes.values_source_max_columns,
            allow_inserted_values: false,
            default_column_scope: crate::scalar::DefaultColumnScope::Statement,
            allow_into: modes.allow_into && syntax.kind() == sql_parser::NodeKind::Select,
            into_restriction: if modes.restrict_nested_into {
                crate::IntoRestriction::Nested
            } else {
                crate::IntoRestriction::None
            },
            into_variables: match modes.into_variable_mode {
                ffi::IntoVariableMode::Text => crate::output::IntoVariables::Text,
                ffi::IntoVariableMode::Prepared => crate::output::IntoVariables::Prepared,
                _ => crate::output::IntoVariables::Procedural,
            },
            allow_found_rows: modes.allow_found_rows,
            view_definition: modes.view_definition,
            system_view: modes.system_view,
            hidden_rowid_visible: modes.hidden_rowid_visible,
            allow_stored_rowid_hint: modes.allow_stored_rowid_hint,
            values_target: &values_target,
            connection_collation: modes.connection_collation,
            cast_default_collation: modes.cast_default_collation,
            utf8_connection: modes.utf8_connection,
            max_allowed_packet: (modes.max_allowed_packet > 0).then_some(modes.max_allowed_packet),
        },
        safe_updates: modes.safe_updates,
    };
    let catalog = Catalog(std::cell::RefCell::new(reader));
    // SAFETY: The caller borrows the enclosing INSERT syntax for this request.
    let mut insert = unsafe { input.insert.as_ref() }.map(|syntax| crate::insert::InsertSelect {
        syntax,
        target: table_lookup(insert_target).ok(),
        update: None,
    });
    let select = insert.as_ref().and_then(|insert| insert.syntax.insert_select());
    let bound = if let (Some(insert), Some(select)) = (&mut insert, select) {
        crate::bind_root_query(select, input.original_sql, context.query, &catalog, Some(insert))
            .map(|query| query.map(BoundStatement::Query))
    } else {
        bind_native_statement(syntax, input.original_sql, context, &catalog)
    };
    match bound {
        Ok(Some(statement)) => {
            let mut result = encode_with_insert_update(statement, insert.and_then(|insert| insert.update));
            if temporal_converter.invalid_temporal.get() {
                // A later binding error can discard the earlier invalid literal in the same clause.
                for diagnostic in [&mut result.filter_diagnostic, &mut result.tail_diagnostic] {
                    if !matches!(diagnostic.status, ffi::BindStatus::Bound
                        | ffi::BindStatus::Unsupported | ffi::BindStatus::TemporalConversionError)
                    {
                        *diagnostic = empty_diagnostic(ffi::BindStatus::Unsupported);
                    }
                }
            }
            result
        }
        Ok(None) => empty_binding(),
        // The resolver's expression lowering can report the invalid value before a later bind error.
        Err(error)
            if temporal_converter.invalid_temporal.get()
                && !matches!(error, BindError::TemporalConversion(_)) => empty_binding(),
        Err(error) => ffi::StatementBinding {
            diagnostic: diagnostic(error),
            ..empty_binding()
        },
    }
}

fn select_options_status(error: crate::SelectOptionError) -> ffi::BindStatus {
    match error {
        crate::SelectOptionError::ConflictingQuantifiers => ffi::BindStatus::ConflictingSelectQuantifiers,
        crate::SelectOptionError::MisplacedFoundRows => ffi::BindStatus::MisplacedFoundRows,
    }
}

fn encode_select_options(options: crate::SelectOptions) -> ffi::SelectOptionsBinding {
    ffi::SelectOptionsBinding {
        distinct: options.distinct,
        straight_join: options.straight_join,
        calc_found_rows: options.calc_found_rows,
    }
}

fn encode_query_lock(lock: Option<crate::QueryLock>) -> ffi::QueryLockBinding {
    use crate::QueryLock;
    use ffi::QueryLockMode as Mode;
    let (mode, wait_us) = match lock {
        None => (Mode::Absent, 0),
        Some(QueryLock::DefaultWait) => (Mode::Wait, -1),
        Some(QueryLock::WaitMicros(micros)) => (Mode::Wait, micros),
        Some(QueryLock::SkipLocked) => (Mode::SkipLocked, 0),
        Some(QueryLock::InvalidFraction) => (Mode::InvalidFraction, 0),
        Some(QueryLock::DurationOverflow) => (Mode::DurationOverflow, 0),
    };
    ffi::QueryLockBinding { mode, wait_us }
}

fn bind_query_lock(query: &sql_parser::Node) -> ffi::QueryLockBinding {
    encode_query_lock(query.as_query().and_then(crate::lock::bind_query_lock))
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

fn bind_query_options(syntax: &[sql_parser::Node], allow_found_rows: bool) -> ffi::SelectOptionsResult {
    let (status, options) = match crate::bind_select_options(syntax, allow_found_rows) {
        Ok(options) => (ffi::BindStatus::Bound, options),
        Err(error) => (select_options_status(error), crate::SelectOptions::default()),
    };
    ffi::SelectOptionsResult { status, options: encode_select_options(options) }
}

fn bind_query_block_name(hints: &[sql_parser::Node], maximum_length: usize) -> &[u8] {
    crate::options::query_block_name(hints, maximum_length)
}

fn bind_access_path_hint(hint: &sql_parser::Node, maximum_length: usize) -> ffi::AccessPathHint {
    crate::options::bind_access_path_hint(hint, maximum_length)
        .map_or_else(empty_access_path_hint, encode_access_path_hint)
}

fn empty_access_path_hint() -> ffi::AccessPathHint {
    ffi::AccessPathHint {
        kind: sql_parser::NodeKind::Missing,
        query_block: Vec::new(),
        table_query_block: Vec::new(),
        database: Vec::new(),
        database_explicit: false,
        table: Vec::new(),
        index: Vec::new(),
        index_prefix: -1,
    }
}

fn encode_access_path_hint(bound: sql_parser::query::AccessPathHint<'_>) -> ffi::AccessPathHint {
    let (index, index_prefix) = bound.index.unwrap_or((&[], -1));
    ffi::AccessPathHint {
        kind: bound.kind,
        query_block: bound.query_block.unwrap_or_default().to_vec(),
        table_query_block: bound.table_query_block.unwrap_or_default().to_vec(),
        database: bound.database.unwrap_or_default().to_vec(),
        database_explicit: bound.database.is_some(),
        table: bound.table.to_vec(),
        index: index.to_vec(),
        index_prefix,
    }
}

fn bind_table_index_hints(hints: &[sql_parser::Node]) -> Vec<ffi::TableIndexHint> {
    encode_table_index_hints(crate::options::bind_table_index_hints(hints))
}

impl Default for ffi::SamplingBinding {
    fn default() -> Self {
        Self {
            status: ffi::SamplingStatus::Absent,
            method: sql_parser::SampleMethod::Row,
            scope: sql_parser::SampleScope::All,
            percent: 0.0,
            seed: -1,
            warn_seed_range: false,
        }
    }
}

fn bind_sampling(syntax: &sql_parser::Node) -> ffi::SamplingBinding {
    use crate::options::SamplingError;
    use ffi::SamplingStatus;
    match crate::options::bind_sampling(syntax) {
        Ok(sampling) => encode_sampling(sampling),
        Err(error) => ffi::SamplingBinding {
            status: match error {
                SamplingError::InvalidNumber => SamplingStatus::InvalidNumber,
                SamplingError::InvalidSeed => SamplingStatus::InvalidSeed,
                SamplingError::SeedOverflow => SamplingStatus::SeedOverflow,
                SamplingError::PercentageOutOfRange => SamplingStatus::PercentageOutOfRange,
            },
            ..Default::default()
        },
    }
}

fn approximate_query_has_valid_shape(syntax: &sql_parser::Node) -> bool {
    syntax.as_query().is_none_or(crate::approximate_query_has_valid_shape)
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

fn vector_metric_code(syntax: &sql_parser::Node) -> i64 {
    syntax.vector_metric_call().and_then(|(_, _, metric)| crate::vector::metric_code(metric))
        .unwrap_or(-1)
}

fn bind_vector_query_options(syntax: &sql_parser::Node) -> ffi::VectorQueryOptionsBinding {
    encode_vector_query_options(syntax.as_query().ok_or(crate::VectorQueryOptionError::InvalidArgument)
        .and_then(crate::bind_vector_query_options))
}

fn encode_vector_query_options(
    bound: Result<crate::VectorQueryOptions, crate::VectorQueryOptionError>,
) -> ffi::VectorQueryOptionsBinding {
    use crate::VectorQueryOptionError as Error;
    use ffi::VectorQueryOptionStatus as Status;

    let (options, status) = match bound {
        Ok(options) => (options, Status::Bound),
        Err(error) => (crate::VectorQueryOptions::default(), match error {
            Error::InvalidArgument => Status::InvalidArgument,
            Error::Duplicate => Status::Duplicate,
            Error::InvalidNumber => Status::InvalidNumber,
            Error::RefineKOutOfRange => Status::RefineKOutOfRange,
            Error::DropRatioOutOfRange => Status::DropRatioOutOfRange,
        }),
    };
    ffi::VectorQueryOptionsBinding {
        status,
        has_ef_search: options.ef_search.is_some(),
        ef_search: options.ef_search.unwrap_or_default(),
        has_refine_k: options.refine_k.is_some(),
        refine_k: options.refine_k.unwrap_or_default(),
        has_drop_ratio_search: options.drop_ratio_search.is_some(),
        drop_ratio_search: options.drop_ratio_search.unwrap_or_default(),
        has_similarity: options.similarity.is_some(),
        similarity: options.similarity.unwrap_or_default(),
    }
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

fn encode_approximate(approximate: Option<crate::vector::BoundApproximate>) -> ffi::ApproximateBinding {
    match approximate {
        Some(approximate) => ffi::ApproximateBinding {
            enabled: true,
            sort: encode_approximate_sort(approximate.sort),
            options: encode_vector_query_options(approximate.options),
        },
        None => ffi::ApproximateBinding {
            enabled: false,
            sort: encode_approximate_sort(None),
            options: encode_vector_query_options(Ok(crate::VectorQueryOptions::default())),
        },
    }
}

fn encode_sampling(sampling: crate::options::Sampling) -> ffi::SamplingBinding {
    ffi::SamplingBinding {
        status: ffi::SamplingStatus::Bound,
        method: sampling.method,
        scope: sampling.scope,
        percent: sampling.percent,
        seed: sampling.seed.unwrap_or(-1),
        warn_seed_range: sampling.seed_outside_documented_range(),
    }
}

fn encode_table_index_hints(hints: Option<crate::options::TableIndexHints<'_>>) -> Vec<ffi::TableIndexHint> {
    let Some(hints) = hints else { return Vec::new() };
    hints.names.into_iter().map(|name| ffi::TableIndexHint {
        name: name.to_vec(),
        exclude: hints.exclude,
    }).collect()
}

fn empty_binding() -> ffi::StatementBinding {
    use ffi::BindStatus;
    ffi::StatementBinding {
        diagnostic: empty_diagnostic(BindStatus::Unsupported),
        filter_diagnostic: empty_diagnostic(BindStatus::Unsupported),
        tail_diagnostic: empty_diagnostic(BindStatus::Unsupported),
        assignments: Vec::new(),
        output_target: Vec::new(),
        operations: Vec::new(),
        aggregate_order: Vec::new(),
        windows: Vec::new(),
        operands: Vec::new(),
        named_window_column_count: 0,
        literal_bytes: Vec::new(),
        relations: Vec::new(),
        generators: Vec::new(),
        unnest_sources: Vec::new(),
        json_tables: Vec::new(),
        projection: Vec::new(),
        projection_templates: Vec::new(),
        write_columns: Vec::new(),
        delete_targets: Vec::new(),
        insert_source: Vec::new(),
        has_aggregate: false,
        recursive_set: false,
        set_operator: sql_parser::SetOperator::None,
        select_options: encode_select_options(crate::SelectOptions::default()),
        query_lock: encode_query_lock(None),
        filter: Vec::new(),
        sources: Vec::new(),
        from: Vec::new(),
        order: Vec::new(),
        limit: Vec::new(),
        approximate: encode_approximate(None),
        grouping: Vec::new(),
        derived: Vec::new(),
        subqueries: Vec::new(),
        value_tables: Vec::new(),
        common_tables: Vec::new(),
        set_branches: Vec::new(),
        values_count: 0,
        query_block_name: Vec::new(),
        query_hints: Vec::new(),
        enable_hidden_rowid: false,
        set_values_name: Vec::new(),
        set_values_id: 0,
    }
}

fn encode_derived(query: crate::BoundQuery<'_>, aliases: Vec<&[u8]>) -> ffi::DerivedBinding {
    ffi::DerivedBinding {
        query: encode_statement(BoundStatement::Query(query)),
        column_aliases: aliases.into_iter().map(|name| ffi::DerivedColumnAlias {
            name: name.to_vec(),
        }).collect(),
    }
}

unsafe fn bind_file_destination(
    query: &sql_parser::Node,
    effects: *const sql_parser::ParameterEffects,
) -> Vec<ffi::FileOutputBinding> {
    query.as_query().and_then(|query| query.into_file())
        .and_then(|(kind, file)| {
            // SAFETY: C++ borrows the active parser's effects during lowering.
            crate::output::bind_file(kind, file, unsafe { effects.as_ref() })
        })
        .map(encode_file_output).into_iter().collect()
}

fn encode_output_target(target: crate::OutputTarget<'_>) -> ffi::OutputTargetBinding {
    use ffi::BindStatus;
    use crate::OutputTarget;
    let mut output = ffi::OutputTargetBinding {
        diagnostic: empty_diagnostic(BindStatus::Bound),
        variables: Vec::new(),
        file: Vec::new(),
    };
    match target {
        OutputTarget::Variables(names) => {
            output.variables = names.into_iter().map(|name| ffi::IntoVariable { name }).collect();
        }
        OutputTarget::File(file) => output.file.push(encode_file_output(*file)),
        OutputTarget::InvalidVariable(error) => output.diagnostic = diagnostic(error.bind_error()),
    }
    output
}

fn encode_file_output(file: crate::FileOutput<'_>) -> ffi::FileOutputBinding {
    use crate::FileFieldKind;
    ffi::FileOutputBinding {
        dumpfile: file.dumpfile,
        has_charset: file.charset.is_some(),
        charset: file.charset.unwrap_or_default(),
        fields: file.fields.into_iter().map(|field| ffi::FileFieldBinding {
            kind: match field.kind {
                FileFieldKind::Name => ffi::FileFieldKind::Name,
                FileFieldKind::FieldTerminated => ffi::FileFieldKind::FieldTerminated,
                FileFieldKind::Enclosed => ffi::FileFieldKind::Enclosed,
                FileFieldKind::Escaped => ffi::FileFieldKind::Escaped,
                FileFieldKind::LineTerminated => ffi::FileFieldKind::LineTerminated,
            },
            parameter: field.parameter.map_or(-1, |index| index as i64),
            bytes: field.bytes,
            binary: field.binary,
        }).collect(),
        optionally_enclosed: file.optionally_enclosed,
        invalid_delimiter: file.invalid_delimiter,
        options: file.options.into_iter().map(encode_file_setting).collect(),
        csv: file.csv.into_iter().map(encode_csv_setting).collect(),
    }
}

fn encode_file_setting(setting: crate::output::FileSetting<'_>) -> ffi::FileSettingBinding {
    use crate::output::{FileSetting, FileSize};
    use ffi::{FileSettingKind as Kind, FileSizeKind};
    let (kind, size) = match setting {
        FileSetting::Single(single) => (Kind::Single, FileSize::Bytes(i64::from(single))),
        FileSetting::MaxSize(size) => (Kind::MaxSize, size),
        FileSetting::BufferSize(size) => (Kind::BufferSize, size),
    };
    let (size, integer, text) = match size {
        FileSize::Bytes(bytes) => (FileSizeKind::Bytes, bytes, Vec::new()),
        FileSize::Capacity(text) => (FileSizeKind::Capacity, 0, text.to_vec()),
        FileSize::InvalidInteger => (FileSizeKind::InvalidInteger, 0, Vec::new()),
        FileSize::Negative => (FileSizeKind::Negative, 0, Vec::new()),
    };
    ffi::FileSettingBinding { kind, size, integer, text }
}

fn encode_csv_setting(setting: crate::output::CsvSetting<'_>) -> ffi::CsvSettingBinding {
    use crate::output::{CsvError, CsvSetting};
    use ffi::CsvSettingKind as Kind;
    use std::ptr::null;
    let (kind, text, integer, value) = match setting {
        CsvSetting::Encoding(name) => (Kind::Encoding, name, 0, None),
        CsvSetting::Defaults => (Kind::Defaults, &[][..], 0, None),
        CsvSetting::FieldTerminator(value) => (Kind::FieldTerminator, &[][..], 0, Some(value)),
        CsvSetting::LineTerminator(value) => (Kind::LineTerminator, &[][..], 0, Some(value)),
        CsvSetting::Escape(value) => (Kind::Escape, &[][..], 0, Some(value)),
        CsvSetting::Enclosure { value, optional } => (Kind::Enclosure, &[][..], optional.into(), Some(value)),
        CsvSetting::NullIf { values, origin } => {
            return ffi::CsvSettingBinding {
                kind: Kind::NullIf,
                text: Vec::new(),
                integer: 0,
                expression: null(),
                origin,
                values: values.iter().map(|expression| ffi::CsvValueBinding { expression }).collect(),
            };
        }
        CsvSetting::SkipHeader(lines) => (Kind::SkipHeader, &[][..], lines, None),
        CsvSetting::ParseHeader(value) => (Kind::ParseHeader, &[][..], value.into(), None),
        CsvSetting::SkipBlankLines(value) => (Kind::SkipBlankLines, &[][..], value.into(), None),
        CsvSetting::TrimSpace(value) => (Kind::TrimSpace, &[][..], value.into(), None),
        CsvSetting::EmptyFieldAsNull(value) => (Kind::EmptyFieldAsNull, &[][..], value.into(), None),
        CsvSetting::IgnoreLastEmptyColumn(value) => (Kind::IgnoreLastEmptyColumn, &[][..], value.into(), None),
        CsvSetting::Compression(name) => (Kind::Compression, name, 0, None),
        CsvSetting::Hex => (Kind::Hex, &[][..], 0, None),
        CsvSetting::Base64 => (Kind::Base64, &[][..], 0, None),
        CsvSetting::FileExtension(extension) => (Kind::FileExtension, extension, 0, None),
        CsvSetting::Error(error) => match error {
            CsvError::UnknownFormat(name) => (Kind::UnknownFormat, name, 0, None),
            CsvError::MissingFormatType => (Kind::MissingFormatType, &[][..], 0, None),
            CsvError::InvalidSkipHeader => (Kind::InvalidSkipHeader, &[][..], 0, None),
            CsvError::SkipParseHeaderConflict => (Kind::SkipParseHeaderConflict, &[][..], 0, None),
            CsvError::UnknownBinaryFormat(name) => (Kind::UnknownBinaryFormat, name, 0, None),
            CsvError::FileExtensionSeparator => (Kind::FileExtensionSeparator, &[][..], 0, None),
        },
    };
    let (expression, origin) = value.map_or((null(), null()), |value| {
        (value.expression as *const _, value.origin as *const _)
    });
    ffi::CsvSettingBinding { kind, text: text.to_vec(), integer, expression, origin, values: Vec::new() }
}

fn encode_common_tables(definitions: Vec<crate::BoundCommonTable<'_>>) -> Vec<ffi::CommonTableBinding> {
    definitions.into_iter().map(|definition| ffi::CommonTableBinding {
        name: definition.name.to_vec(),
        query: encode_derived(definition.query, definition.column_aliases),
    }).collect()
}

fn encode_statement(statement: BoundStatement<'_, i32>) -> ffi::StatementBinding {
    encode_with_insert_update(statement, None)
}

fn encode_with_insert_update(
    statement: BoundStatement<'_, i32>,
    insert_update: Option<crate::insert::InsertSelectUpdate<i32>>,
) -> ffi::StatementBinding {
    use crate::BoundRelation;
    use ffi::BindStatus;
    let mut result = empty_binding();
    let mut expressions = EncodedExpressions::default();
    if let BoundStatement::Query(query) = &statement {
        expressions.operands = query.named_window_columns.iter()
            .map(|column| expressions.expression(Expression::Column(*column)))
            .collect();
        result.named_window_column_count = expressions.operands.len();
    }
    if let Some(update) = insert_update {
        result.insert_source.push(ffi::InsertSourceBinding {
            duplicate_update: vec![expressions.write_assignments(update.assignments)],
            query_columns: update.columns.into_iter().map(|column| {
                expressions.expression(Expression::Column(ValueRef::Column(column)))
            }).collect(),
            ..empty_insert_source(ffi::InsertSourceKind::Unbound)
        });
    }
    let mut values = Vec::new();
    let (relations, projection, filter) = match statement {
        BoundStatement::Query(query) => {
            result.select_options = encode_select_options(query.options);
            result.approximate = encode_approximate(query.approximate);
            result.query_block_name = query.hints.name;
            result.enable_hidden_rowid = query.hints.enable_hidden_rowid;
            result.query_hints = query.hints.items.into_iter().map(|hint| match hint {
                crate::options::QueryHint::Timeout(timeout) => ffi::QueryHintBinding {
                    is_timeout: true,
                    timeout,
                    access_path: empty_access_path_hint(),
                },
                crate::options::QueryHint::AccessPath(access_path) => ffi::QueryHintBinding {
                    is_timeout: false,
                    timeout: 0,
                    access_path: encode_access_path_hint(access_path),
                },
            }).collect();
            result.query_lock = encode_query_lock(query.lock);
            result.output_target.extend(query.output_target.map(encode_output_target));
            if let Some(set) = query.set {
                result.set_operator = set.operator;
                match set.input {
                    crate::SetInput::Compound(branches) => {
                        result.set_branches = branches.into_iter().map(|branch| ffi::SetBranchBinding {
                            query: encode_statement(BoundStatement::Query(branch.query)),
                            pull_up: branch.pull_up,
                        }).collect();
                    }
                    crate::SetInput::Recursive(branches) => {
                        result.recursive_set = true;
                        result.set_branches = (*branches).into_iter().map(|query| ffi::SetBranchBinding {
                            query: encode_statement(BoundStatement::Query(query)),
                            pull_up: false,
                        }).collect();
                    }
                    crate::SetInput::Values { rows, generated } => {
                        values = rows;
                        if let Some((id, name)) = generated {
                            result.set_values_name = name;
                            result.set_values_id = id;
                        }
                    }
                }
            }
            result.common_tables = encode_common_tables(query.common_tables);
            result.subqueries = query.subqueries.into_iter()
                .map(|child| encode_statement(BoundStatement::Query(child))).collect();
            if query.grouping.is_some() || !query.having.is_empty() {
                let (keys, present, rollup, explicit_direction) = match query.grouping {
                    Some(group) => (
                        expressions.order(group.keys),
                        true,
                        group.rollup,
                        group.explicit_direction,
                    ),
                    None => (Vec::new(), false, false, false),
                };
                result.grouping.push(ffi::QueryGrouping {
                    present,
                    rollup,
                    explicit_direction,
                    keys,
                    having: query.having.into_iter().map(|test| expressions.predicate(test)).collect(),
                    warnings: query.warnings.into_iter().map(|warning| ffi::GroupWarning {
                        column: warning.column,
                        scope: warning.location.into(),
                    }).collect(),
                });
            }
            expressions.tail(
                BoundTail {
                    order: query.order,
                    limit: query.limit,
                },
                &mut result,
            );
            expressions.sources(query.sources, &mut result);
            (query.relations, query.projection, query.filter)
        }
        BoundStatement::Delete(delete) => {
            result.delete_targets = delete.targets.into_iter().map(|target| target.0).collect();
            result.common_tables = encode_common_tables(delete.from.common_tables);
            expressions.sources(delete.from.sources, &mut result);
            result.subqueries = delete.from.subqueries.into_iter().map(|query| {
                encode_statement(BoundStatement::Query(query))
            }).collect();
            let filter = expressions.write_clauses(delete.filter, delete.tail, &mut result);
            (delete.from.relations, Vec::new(), filter)
        }
        BoundStatement::Update(update) => {
            result.assignments = update.assignments.into_iter()
                .map(|assignment| expressions.assignment(assignment)).collect();
            result.common_tables = encode_common_tables(update.from.common_tables);
            expressions.sources(update.from.sources, &mut result);
            result.subqueries = update.from.subqueries.into_iter().map(|query| {
                encode_statement(BoundStatement::Query(query))
            }).collect();
            let filter = expressions.write_clauses(update.filter, update.tail, &mut result);
            (update.from.relations, Vec::new(), filter)
        }
        BoundStatement::Insert(insert) => {
            result.write_columns = insert.columns.into_iter().map(|column| column.id).collect();
            let mut source = match insert.source {
                Some(crate::BoundInsertSource::Rows(rows)) => {
                    expressions.insert_rows(rows)
                }
                Some(crate::BoundInsertSource::Assignments(source)) => {
                    let bound = expressions.write_assignments(source);
                    result.assignments = bound.assignments;
                    ffi::InsertSourceBinding {
                        diagnostic: bound.diagnostic,
                        ..empty_insert_source(ffi::InsertSourceKind::Assignments)
                    }
                }
                None => empty_insert_source(ffi::InsertSourceKind::Unbound),
            };
            if let Some(duplicate) = insert.duplicate_update {
                source.duplicate_update.push(expressions.write_assignments(duplicate));
            }
            if source.kind != ffi::InsertSourceKind::Unbound || !source.duplicate_update.is_empty() {
                result.insert_source.push(source);
            }
            (vec![insert.relation], Vec::new(), Vec::new())
        }
    };
    result.filter = filter
        .into_iter()
        .map(|predicate| expressions.predicate(predicate))
        .collect();
    result.relations = relations
        .into_iter()
        .map(|relation| match relation {
            BoundRelation::Table(table) => ffi::TableBinding {
                id: table.id,
                version: table.version,
                database: table.database,
                name: table.name,
                alias: table.alias.unwrap_or_default().to_vec(),
                database_explicit: table.database_explicit,
                index_hints: encode_table_index_hints(table.index_hints),
                sampling: table.sampling.map_or_else(Default::default, encode_sampling),
                snapshot: table.snapshot.into_iter().map(|value| expressions.expression(*value)).collect(),
                partitions: table.partitions.map_or_else(Default::default, |selection| encode_partition_selection(*selection)),
                ..Default::default()
            },
            BoundRelation::Values { column_types, cells, generated } => {
                let (generated_id, generated_name) = generated.unwrap_or_default();
                result.value_tables.push(ffi::ValuesTableBinding {
                    generated_id, generated_name,
                    columns: column_types.into_iter().map(|column| ffi::ValuesColumnBinding {
                        type_cell: column.type_cell, precision: column.ty.precision,
                        length: column.ty.length, nullable: column.ty.nullable,
                    }).collect(),
                    cells: cells.into_iter().map(|cell| expressions.expression(cell)).collect(),
                });
                ffi::TableBinding { values_table_index: result.value_tables.len(), ..Default::default() }
            }
            BoundRelation::JsonTable(source) => {
                result.json_tables.push(ffi::JsonTableSourceBinding {
                    document: expressions.expression(source.document),
                    definition: Box::new(JsonTableDefinition {
                        path: source.path.copy_subtree(),
                        columns: source.columns.into_iter().map(JsonTableColumn::into_owned).collect(),
                    }),
                });
                ffi::TableBinding {
                    json_table_index: result.json_tables.len(), alias: source.name.to_vec(), ..Default::default()
                }
            }
            BoundRelation::Unnest { name, columns } => {
                let columns = columns.into_iter().map(|(name, argument)| ffi::BoundUnnestColumn {
                    name: name.to_vec(),
                    argument: expressions.expression(argument),
                }).collect();
                result.unnest_sources.push(ffi::UnnestSourceBinding { columns });
                ffi::TableBinding {
                    unnest_index: result.unnest_sources.len(), alias: name.to_vec(), ..Default::default()
                }
            }
            BoundRelation::Generator { argument, alias, name, generated_id } => {
                result.generators.push(ffi::GeneratorBinding {
                    name: name.to_vec(), argument: expressions.expression(argument),
                    generated_id: generated_id.unwrap_or_default(),
                });
                ffi::TableBinding {
                    generator_index: result.generators.len(), alias: alias.to_vec(), ..Default::default()
                }
            }
            BoundRelation::Derived { query, alias, anonymous_id, column_aliases, snapshot, hybrid_search, lateral } => {
                result.derived.push(encode_derived(*query, column_aliases));
                ffi::TableBinding {
                    alias: alias.into_owned(),
                    derived_index: result.derived.len(),
                    hybrid_search,
                    lateral,
                    anonymous_id: anonymous_id.unwrap_or_default(),
                    snapshot: snapshot.into_iter().map(|value| expressions.expression(*value)).collect(),
                    ..Default::default()
                }
            }
            BoundRelation::View { table, query } => {
                result.derived.push(encode_derived(*query, Vec::new()));
                ffi::TableBinding {
                    id: table.id,
                    version: table.version,
                    database: table.database,
                    name: table.name,
                    alias: table.alias.unwrap_or_default().to_vec(),
                    database_explicit: table.database_explicit,
                    index_hints: encode_table_index_hints(table.index_hints),
                    sampling: table.sampling.map_or_else(Default::default, encode_sampling),
                    snapshot: table.snapshot.into_iter().map(|value| expressions.expression(*value)).collect(),
                    view: true,
                    derived_index: result.derived.len(),
                    ..Default::default()
                }
            }
            BoundRelation::CommonTable { reference, name, alias } => ffi::TableBinding {
                name: name.to_vec(),
                alias: alias.unwrap_or_default().to_vec(),
                cte_level: reference.levels,
                cte_index: reference.index + 1,
                ..Default::default()
            },
            BoundRelation::WorkingTable { database, name, alias } => ffi::TableBinding {
                database,
                name,
                alias: alias.unwrap_or_default().to_vec(),
                working_table: true,
                ..Default::default()
            },
        })
        .collect();
    result.projection = projection
        .into_iter()
        .map(|column| {
            let template_index = if let Some(template) = column.parameter_template {
                result
                    .projection_templates
                    .push(ffi::ProjectionTemplateBinding {
                        present: true,
                        name: template.name,
                        questions: template.questions,
                        parameters: template.parameters,
                        negative_parameters: template.negative_parameters,
                        escaped_string: template.escaped_string,
                        null_literal: template.null_literal,
                    });
                result.projection_templates.len()
            } else {
                0
            };
            ffi::Projection {
                expression: expressions.expression(column.expression),
                source_name: column.source_name.into_owned(),
                display_name: column.display_name.into_owned(),
                from_star: column.from_star,
                explicit_alias: column.explicit_alias,
                template_index,
            }
        })
        .collect();
    result.values_count = values.len();
    let values: Vec<_> = values.into_iter().map(|value| expressions.expression(value)).collect();
    expressions.operands.extend(values);
    result.operations = expressions.operations;
    result.aggregate_order = expressions.aggregate_order;
    result.windows = expressions.windows;
    result.operands = expressions.operands;
    result.literal_bytes = expressions.literal_bytes;
    result.has_aggregate = expressions.has_aggregate;
    result.diagnostic.status = BindStatus::Bound;
    result
}

impl From<ColumnScope> for ffi::ColumnScope {
    fn from(scope: ColumnScope) -> Self {
        match scope {
            ColumnScope::FieldList => Self::FieldList,
            ColumnScope::From => Self::From,
            ColumnScope::Where => Self::Where,
            ColumnScope::On => Self::On,
            ColumnScope::Group => Self::Group,
            ColumnScope::Having | ColumnScope::HavingAggregate => Self::Having,
            ColumnScope::Order => Self::Order,
            ColumnScope::NamedWindow => Self::NamedWindow,
        }
    }
}

#[derive(Default)]
struct EncodedExpressions {
    operations: Vec<ffi::OperationBinding>,
    aggregate_order: Vec<ffi::AggregateOrderBinding>,
    windows: Vec<ffi::WindowBinding>,
    operands: Vec<ffi::ExpressionBinding>,
    literal_bytes: Vec<u8>,
    has_aggregate: bool,
}

fn empty_insert_source(kind: ffi::InsertSourceKind) -> ffi::InsertSourceBinding {
    ffi::InsertSourceBinding {
        kind,
        decimal_targets: Vec::new(),
        column_order: Vec::new(),
        row_ends: Vec::new(),
        values: Vec::new(),
        diagnostic: empty_diagnostic(ffi::BindStatus::Bound),
        duplicate_update: Vec::new(),
        query_columns: Vec::new(),
    }
}

impl EncodedExpressions {
    fn sources(&mut self, sources: crate::Sources, result: &mut ffi::StatementBinding) {
        result.from = sources.roots.into_iter().map(|id| id.0).collect();
        result.sources = sources
            .nodes
            .into_iter()
            .map(|(id, node)| match node {
                Source::Table(table) => ffi::SourceBinding {
                    id: id.0,
                    kind: ffi::SourceKind::Table,
                    table: table.0,
                    left: 0,
                    right: 0,
                    conditions: Vec::new(),
                    keys: Vec::new(),
                },
                Source::Join {
                    kind,
                    left,
                    right,
                    conditions,
                    keys,
                } => ffi::SourceBinding {
                    id: id.0,
                    kind: match kind {
                        sql_parser::JoinKind::Inner => ffi::SourceKind::Inner,
                        sql_parser::JoinKind::Straight => ffi::SourceKind::Straight,
                        sql_parser::JoinKind::Left => ffi::SourceKind::Left,
                        sql_parser::JoinKind::Right => ffi::SourceKind::Right,
                        sql_parser::JoinKind::Full => ffi::SourceKind::Full,
                        _ => unreachable!("parser produced a join kind"),
                    },
                    table: 0,
                    left: left.0,
                    right: right.0,
                    conditions: conditions
                        .into_iter()
                        .map(|predicate| self.predicate(predicate))
                        .collect(),
                    keys: keys
                        .into_iter()
                        .map(|key| {
                            let mut binding = ffi::JoinKeyBinding {
                                name: key.name,
                                coalesced: false,
                                index: 0,
                                left: self.expression(Expression::Null),
                                right: self.expression(Expression::Null),
                            };
                            if let Some(merged) = key.coalesced {
                                binding.coalesced = true;
                                binding.index = merged.index;
                                binding.left =
                                    self.expression(Expression::Column(merged.left));
                                binding.right =
                                    self.expression(Expression::Column(merged.right));
                            }
                            binding
                        })
                        .collect(),
                },
            })
            .collect();
    }

    fn write_clauses(
        &mut self,
        filter: Result<Option<Vec<crate::Predicate>>, BindError<i32>>,
        tail: Result<Option<BoundTail>, BindError<i32>>,
        result: &mut ffi::StatementBinding,
    ) -> Vec<crate::Predicate> {
        match tail {
            Ok(Some(tail)) => self.tail(tail, result),
            Ok(None) => (),
            Err(error) => result.tail_diagnostic = diagnostic(error),
        }
        match filter {
            Ok(Some(conditions)) => {
                result.filter_diagnostic.status = ffi::BindStatus::Bound;
                conditions
            }
            Ok(None) => Vec::new(),
            Err(error) => {
                result.filter_diagnostic = diagnostic(error);
                Vec::new()
            }
        }
    }

    fn aggregate_operation(function: crate::AggregateFunction) -> ffi::OperationKind {
        use crate::AggregateFunction;
        match function {
            AggregateFunction::Count => ffi::OperationKind::Count,
            AggregateFunction::ArrayAgg => ffi::OperationKind::ArrayAgg,
            AggregateFunction::Sum => ffi::OperationKind::Sum,
            AggregateFunction::Avg => ffi::OperationKind::Avg,
            AggregateFunction::Min => ffi::OperationKind::Min,
            AggregateFunction::Max => ffi::OperationKind::Max,
            AggregateFunction::Stddev => ffi::OperationKind::Stddev,
            AggregateFunction::StddevPop => ffi::OperationKind::StddevPop,
            AggregateFunction::StddevSamp => ffi::OperationKind::StddevSamp,
            AggregateFunction::Variance => ffi::OperationKind::Variance,
            AggregateFunction::VarPop => ffi::OperationKind::VarPop,
            AggregateFunction::VarSamp => ffi::OperationKind::VarSamp,
            AggregateFunction::BitAnd => ffi::OperationKind::AggregateBitAnd,
            AggregateFunction::BitOr => ffi::OperationKind::AggregateBitOr,
            AggregateFunction::BitXor => ffi::OperationKind::AggregateBitXor,
        }
    }

    fn window(&mut self, window: crate::Window) -> usize {
        let function = match window.function {
            crate::WindowFunction::RowNumber => ffi::OperationKind::RowNumber,
            crate::WindowFunction::Rank => ffi::OperationKind::Rank,
            crate::WindowFunction::DenseRank => ffi::OperationKind::DenseRank,
            crate::WindowFunction::PercentRank => ffi::OperationKind::PercentRank,
            crate::WindowFunction::CumeDist => ffi::OperationKind::CumeDist,
            crate::WindowFunction::Ntile => ffi::OperationKind::Ntile,
            crate::WindowFunction::FirstValue | crate::WindowFunction::LastValue
            | crate::WindowFunction::NthValue => ffi::OperationKind::NthValue,
            crate::WindowFunction::Lead => ffi::OperationKind::Lead,
            crate::WindowFunction::Lag => ffi::OperationKind::Lag,
            crate::WindowFunction::Aggregate(function) => Self::aggregate_operation(function),
        };
        let argument_count = window.arguments.len();
        let mut operands = window.arguments;
        let interval_units = window.frame_offsets.each_ref().map(|offset| {
            offset.as_ref().and_then(|offset| offset.interval_unit.as_ref())
                .map_or(ffi::FrameIntervalUnit::Absent, |unit| unit.unit)
        });
        for offset in window.frame_offsets.into_iter().flatten() {
            operands.push(offset.value);
            if let Some(unit) = offset.interval_unit {
                operands.push(Expression::DateUnit(unit.spelling));
            }
        }
        let first_argument = self.push_operands(operands);
        let crate::BoundWindowSpec { partition, order, sort_text, .. } = window.specification;
        let partition = partition.into_iter().map(|key| self.expression(key)).collect();
        let order = self.order(order);
        let index = self.windows.len();
        self.windows.push(ffi::WindowBinding {
            function,
            frame: window.frame.into(),
            frame_written: window.frame_written,
            argument_count,
            from_first: window.from_first,
            ignore_nulls: window.ignore_nulls,
            aggregation: match window.function {
                crate::WindowFunction::Aggregate(_) => ffi::Aggregation::from_distinct(window.distinct),
                _ => ffi::Aggregation::None,
            },
            start_interval_unit: interval_units[0],
            end_interval_unit: interval_units[1],
            first_argument,
            partition,
            order,
            sort_text,
        });
        index
    }

    fn write_assignments(&mut self, source: crate::InsertAssignments<i32>) -> ffi::WriteAssignmentsBinding {
        ffi::WriteAssignmentsBinding {
            assignments: source.assignments.into_iter().map(|assignment| self.assignment(assignment)).collect(),
            diagnostic: source.error.map_or_else(|| empty_diagnostic(ffi::BindStatus::Bound), diagnostic),
        }
    }

    fn assignment(&mut self, assignment: crate::BoundAssignment) -> ffi::AssignmentBinding {
        ffi::AssignmentBinding {
            rejects_generated_write: assignment.rejects_generated_write(),
            target: self.expression(Expression::Column(ValueRef::Column(assignment.target))),
            value: self.assignment_value(assignment.value),
        }
    }

    fn assignment_value(&mut self, value: AssignmentValue) -> ffi::ExpressionBinding {
        match value {
            AssignmentValue::Default => ffi::ExpressionBinding {
                kind: ffi::ExpressionKind::Default,
                ..self.expression(Expression::Null)
            },
            AssignmentValue::Scalar(expression) => self.expression(expression),
        }
    }

    fn insert_rows(&mut self, source: crate::InsertRows<i32>) -> ffi::InsertSourceBinding {
        use crate::InsertRow;
        let mut result = ffi::InsertSourceBinding {
            column_order: source.column_order,
            decimal_targets: source.decimal_targets.into_iter().map(|target| ffi::DecimalTarget {
                id: target.id,
                precision: target.ty.precision(),
                scale: target.ty.scale(),
            }).collect(),
            row_ends: Vec::with_capacity(source.rows.len()),
            ..empty_insert_source(ffi::InsertSourceKind::Rows)
        };
        for row in source.rows {
            let values = match row {
                InsertRow::Defaults => Vec::new(),
                InsertRow::Values(values) => values,
                InsertRow::Error { prefix, error } => {
                    result.diagnostic = diagnostic(error);
                    prefix
                }
            };
            result.values.extend(values.into_iter().map(|value| self.assignment_value(value)));
            result.row_ends.push(result.values.len());
        }
        result
    }

    fn expression(&mut self, expression: Expression) -> ffi::ExpressionBinding {
        use ffi::ExpressionKind;
        let mut levels = 0;
        let mut literal_collation = 0;
        let mut temporal_kind = ffi::TemporalLiteralKind::Date;
        let mut temporal_scale = 0;
        let (kind, relation, integer, length, precision) = match expression {
            Expression::OutputColumn { index, .. } => {
                (ExpressionKind::OutputColumn, index, 0, 0, 0)
            }
            Expression::Boolean(value) => (ExpressionKind::Boolean, 0, u64::from(value), 1, 1),
            Expression::Null => (ExpressionKind::Null, 0, 0, 0, 0),
            Expression::DateUnit(spelling) => {
                let offset = self.literal_bytes.len();
                let length = spelling.len() as u64;
                self.literal_bytes.extend(spelling);
                (ExpressionKind::DateUnit, offset, length, 0, 0)
            }
            Expression::UserVariable(name) => {
                let offset = self.literal_bytes.len();
                let length = name.len() as u64;
                self.literal_bytes.extend(name);
                (ExpressionKind::UserVariable, offset, length, 0, 0)
            }
            Expression::Literal(literal) => {
                use crate::LiteralForm;
                let kind = match literal.form {
                    LiteralForm::Text => ExpressionKind::TextLiteral,
                    LiteralForm::Hex if literal.ty.scalar == crate::types::ScalarType::HexString => ExpressionKind::HexLiteral,
                    LiteralForm::Hex => ExpressionKind::IntroducedHexLiteral,
                    LiteralForm::Decimal => ExpressionKind::DecimalLiteral,
                    LiteralForm::Double => ExpressionKind::DoubleLiteral,
                };
                literal_collation = literal.ty.collation;
                let offset = self.literal_bytes.len();
                let length = literal.bytes.len() as u64;
                self.literal_bytes.extend_from_slice(&literal.bytes);
                (kind, offset, length, 0, 0)
            }
            Expression::TemporalLiteral(literal) => {
                temporal_kind = literal.kind.into();
                temporal_scale = literal.scale;
                match literal.value {
                    crate::TemporalLiteralValue::Encoded(value) => (ExpressionKind::TemporalLiteral, 0, value as u64, 0, 0),
                    crate::TemporalLiteralValue::ZeroDate => (ExpressionKind::ZeroDate, 0, 0, 0, 0),
                    crate::TemporalLiteralValue::Invalid(text) => {
                        let offset = self.literal_bytes.len();
                        let length = text.len() as u64;
                        self.literal_bytes.extend_from_slice(&text);
                        (ExpressionKind::InvalidTemporalLiteral, offset, length, 0, 0)
                    }
                }
            }
            Expression::Parameter(BoundParameter::Prepare { index }) => {
                (ExpressionKind::PrepareParameter, 0, index as u64, 0, 0)
            }
            Expression::Parameter(BoundParameter::Value { index, .. }) => {
                (ExpressionKind::Parameter, 0, index as u64, 0, 0)
            }
            Expression::Column(ValueRef::Column(ColumnRef {
                relation, id, ty, ..
            })) => (ExpressionKind::Column, relation.0, id, 0, ty.precision),
            Expression::InsertedValue(ColumnRef { relation, id, ty, .. }) => {
                (ExpressionKind::InsertedValue, relation.0, id, 0, ty.precision)
            }
            Expression::DefaultColumn(argument) => {
                let operation = self.operation(
                    ffi::OperationKind::DefaultColumn,
                    *argument,
                    Expression::Null,
                    Vec::new(),
                );
                return self.push_operation(operation);
            }
            Expression::InsertSelectColumn { index, inserted_value, .. } => (
                if inserted_value { ExpressionKind::InsertedSelectValue } else { ExpressionKind::InsertSelectColumn },
                index, 0, 0, 0,
            ),
            Expression::Column(ValueRef::Coalesced { index, ty }) => {
                (ExpressionKind::Coalesced, index, 0, 0, ty.precision)
            }
            Expression::OuterColumn { levels: depth, value } => {
                levels = depth as u8;
                match value {
                    ValueRef::Column(column) => (ExpressionKind::OuterColumn, column.relation.0, column.id, 0, 0),
                    ValueRef::Coalesced { index, .. } => (ExpressionKind::OuterCoalesced, index, 0, 0, 0),
                }
            }
            Expression::OuterOutput { levels: depth, index, .. } => {
                levels = depth as u8;
                (ExpressionKind::OuterOutput, index, 0, 0, 0)
            }
            Expression::Subquery { index, set, .. } => {
                (ExpressionKind::Subquery, index, u64::from(set), 0, 0)
            }
            Expression::Quantified { query, any } => {
                let kind = if any { ffi::OperationKind::Any } else { ffi::OperationKind::All };
                let binding = self.operation(kind, *query, Expression::Null, Vec::new());
                return self.push_operation(binding);
            }
            Expression::SignedInteger {
                value,
                length,
                precision,
            } => (
                ExpressionKind::SignedInteger,
                0,
                value as u64,
                length,
                precision,
            ),
            Expression::UnsignedInteger {
                value,
                length,
                precision,
            } => (ExpressionKind::UnsignedInteger, 0, value, length, precision),
            Expression::Negate(value) => {
                let binding = self.operation(ffi::OperationKind::Negate, *value, Expression::Null, Vec::new());
                return self.push_operation(binding);
            }
            Expression::Arithmetic(operation) => {
                let kind = match operation.operator {
                    ArithmeticOperator::Add => ffi::OperationKind::Add,
                    ArithmeticOperator::Subtract => ffi::OperationKind::Subtract,
                    ArithmeticOperator::Multiply => ffi::OperationKind::Multiply,
                    ArithmeticOperator::Divide => ffi::OperationKind::Divide,
                    ArithmeticOperator::IntegerDivide => ffi::OperationKind::IntegerDivide,
                    ArithmeticOperator::Modulo => ffi::OperationKind::Modulo,
                };
                let binding = self.operation(kind, operation.left, operation.right, Vec::new());
                return self.push_operation(binding);
            }
            Expression::Case(case) => {
                let kind = if case.operand.is_some() {
                    ffi::OperationKind::ArgumentCase
                } else {
                    ffi::OperationKind::Case
                };
                let binding = self.operation(
                    kind,
                    case.operand.unwrap_or(Expression::Null),
                    case.otherwise,
                    case.arms.into_iter().flatten().collect(),
                );
                return self.push_operation(binding);
            }
            Expression::Coalesce { operands, .. } => {
                let binding = self.operation(ffi::OperationKind::Coalesce, Expression::Null, Expression::Null, operands.into_vec());
                return self.push_operation(binding);
            }
            Expression::Truncate { operands, .. } => {
                let binding = self.operation(ffi::OperationKind::Truncate, Expression::Null, Expression::Null, operands.into_vec());
                return self.push_operation(binding);
            }
            Expression::Concat { syntax: crate::ConcatSyntax::Operator, operands, .. } => {
                let [left, right]: [Expression; 2] = operands.into_vec().try_into().ok().expect("binary concat");
                let binding = self.operation(ffi::OperationKind::ConcatOperator, left, right, Vec::new());
                return self.push_operation(binding);
            }
            value @ (Expression::Numeric { .. } | Expression::Round { .. } | Expression::Power { .. }
                | Expression::Logarithm { .. }
                | Expression::Concat { .. } | Expression::CaseConversion { .. } | Expression::StringLength { .. } | Expression::Trim { .. } | Expression::StringEdit { .. }
                | Expression::StringInteger { .. }
                | Expression::JsonDocument { .. }
                | Expression::IfNull { .. } | Expression::NullIf { .. }) => {
                let mut returning = None;
                let (kind, name, operands) = match value {
                    Expression::Numeric { function, name, operands, .. } => {
                        use sql_parser::expression::NumericFunction;
                        let kind = match function {
                            NumericFunction::Abs => ffi::OperationKind::Abs,
                            NumericFunction::Sign => ffi::OperationKind::Sign,
                            NumericFunction::Ceil => ffi::OperationKind::Ceil,
                            NumericFunction::Ceiling => ffi::OperationKind::Ceiling,
                            NumericFunction::Floor => ffi::OperationKind::Floor,
                            NumericFunction::Sqrt => ffi::OperationKind::Sqrt,
                            NumericFunction::Exp => ffi::OperationKind::Exp,
                            NumericFunction::Log2 => ffi::OperationKind::Log2,
                            NumericFunction::Log10 => ffi::OperationKind::Log10,
                            NumericFunction::Sin => ffi::OperationKind::Sin,
                            NumericFunction::Cos => ffi::OperationKind::Cos,
                            NumericFunction::Tan => ffi::OperationKind::Tan,
                            NumericFunction::Cot => ffi::OperationKind::Cot,
                            NumericFunction::Asin => ffi::OperationKind::Asin,
                            NumericFunction::Acos => ffi::OperationKind::Acos,
                            NumericFunction::Atan => ffi::OperationKind::Atan,
                            NumericFunction::Atan2 => ffi::OperationKind::Atan2,
                            NumericFunction::Degrees => ffi::OperationKind::Degrees,
                            NumericFunction::Radians => ffi::OperationKind::Radians,
                            NumericFunction::Pi => ffi::OperationKind::Pi,
                        };
                        (kind, name, operands)
                    }
                    Expression::Round { name, operands, .. } => (ffi::OperationKind::Round, name, operands),
                    Expression::Power { name, operands, .. } => (ffi::OperationKind::Power, name, operands),
                    Expression::Logarithm { name, operands, .. } => (ffi::OperationKind::Logarithm, name, operands),
                    Expression::StringEdit { function, name, operands, .. } => {
                        use sql_parser::expression::StringEditFunction;
                        let kind = match function {
                            StringEditFunction::Replace => ffi::OperationKind::StringReplace,
                            StringEditFunction::Insert => ffi::OperationKind::StringInsert,
                            StringEditFunction::Repeat => ffi::OperationKind::StringRepeat,
                            StringEditFunction::Space => ffi::OperationKind::StringSpace,
                            StringEditFunction::LeftPad => ffi::OperationKind::Lpad,
                            StringEditFunction::RightPad => ffi::OperationKind::Rpad,
                            StringEditFunction::Left => ffi::OperationKind::StringLeft,
                            StringEditFunction::Right => ffi::OperationKind::StringRight,
                            StringEditFunction::Reverse => ffi::OperationKind::StringReverse,
                            StringEditFunction::Substring => ffi::OperationKind::Substring,
                            StringEditFunction::SubstringIndex => ffi::OperationKind::SubstringIndex,
                            StringEditFunction::Elt => ffi::OperationKind::Elt,
                            StringEditFunction::MakeSet => ffi::OperationKind::MakeSet,
                            StringEditFunction::ExportSet => ffi::OperationKind::ExportSet,
                            StringEditFunction::Hex => ffi::OperationKind::Hex,
                            StringEditFunction::Unhex => ffi::OperationKind::Unhex,
                            StringEditFunction::ConvertBase => ffi::OperationKind::ConvertBase,
                            StringEditFunction::ToBase64 => ffi::OperationKind::ToBase64,
                            StringEditFunction::FromBase64 => ffi::OperationKind::FromBase64,
                            StringEditFunction::Charset => ffi::OperationKind::Charset,
                            StringEditFunction::CollationName => ffi::OperationKind::CollationName,
                            StringEditFunction::CharacterCodes => ffi::OperationKind::CharacterCodes,
                            StringEditFunction::ConvertCharset => ffi::OperationKind::ConvertCharset,
                            StringEditFunction::WeightString => ffi::OperationKind::WeightString,
                        };
                        (kind, name, operands)
                    }
                    Expression::Trim { function, name, operands, .. } => {
                        use sql_parser::expression::TrimFunction;
                        let kind = match function {
                            TrimFunction::Trim => ffi::OperationKind::Trim,
                            TrimFunction::Left => ffi::OperationKind::Ltrim,
                            TrimFunction::Right => ffi::OperationKind::Rtrim,
                        };
                        (kind, name, operands)
                    }
                    Expression::StringLength { kind, name, operands, .. } => {
                        use sql_parser::expression::StringLengthKind;
                        let kind = match kind {
                            StringLengthKind::Bytes => ffi::OperationKind::Length,
                            StringLengthKind::Characters => ffi::OperationKind::CharLength,
                            StringLengthKind::Bits => ffi::OperationKind::BitLength,
                        };
                        (kind, name, operands)
                    }
                    Expression::StringInteger { function, name, operands, .. } => {
                        use sql_parser::expression::StringIntegerFunction;
                        let kind = match function {
                            StringIntegerFunction::Locate => ffi::OperationKind::Locate,
                            StringIntegerFunction::Instr => ffi::OperationKind::Instr,
                            StringIntegerFunction::Position => ffi::OperationKind::Position,
                            StringIntegerFunction::FindInSet => ffi::OperationKind::FindInSet,
                            StringIntegerFunction::Field => ffi::OperationKind::Field,
                            StringIntegerFunction::Compare => ffi::OperationKind::Strcmp,
                            StringIntegerFunction::Ascii => ffi::OperationKind::Ascii,
                            StringIntegerFunction::Ord => ffi::OperationKind::Ord,
                            StringIntegerFunction::Coercibility => ffi::OperationKind::Coercibility,
                        };
                        (kind, name, operands)
                    }
                    Expression::JsonDocument { function, name, operands, returning_collation, .. } => {
                        use sql_parser::expression::JsonDocumentFunction;
                        let kind = match function {
                            JsonDocumentFunction::Valid => ffi::OperationKind::JsonValid,
                            JsonDocumentFunction::Length => ffi::OperationKind::JsonLength,
                            JsonDocumentFunction::Type => ffi::OperationKind::JsonType,
                            JsonDocumentFunction::Extract => ffi::OperationKind::JsonExtract,
                            JsonDocumentFunction::Unquote => ffi::OperationKind::JsonUnquote,
                            JsonDocumentFunction::Set => ffi::OperationKind::JsonSet,
                            JsonDocumentFunction::Insert => ffi::OperationKind::JsonInsert,
                            JsonDocumentFunction::Replace => ffi::OperationKind::JsonReplace,
                            JsonDocumentFunction::Remove => ffi::OperationKind::JsonRemove,
                            JsonDocumentFunction::Contains => ffi::OperationKind::JsonContains,
                            JsonDocumentFunction::ContainsPath => ffi::OperationKind::JsonContainsPath,
                            JsonDocumentFunction::Keys => ffi::OperationKind::JsonKeys,
                            JsonDocumentFunction::Overlaps => ffi::OperationKind::JsonOverlaps,
                            JsonDocumentFunction::MemberOf => ffi::OperationKind::JsonMemberOf,
                            JsonDocumentFunction::Array => ffi::OperationKind::JsonArray,
                            JsonDocumentFunction::Object => ffi::OperationKind::JsonObject,
                            JsonDocumentFunction::ArrayAppend => ffi::OperationKind::JsonArrayAppend,
                            JsonDocumentFunction::ArrayInsert => ffi::OperationKind::JsonArrayInsert,
                            JsonDocumentFunction::Depth => ffi::OperationKind::JsonDepth,
                            JsonDocumentFunction::StorageSize => ffi::OperationKind::JsonStorageSize,
                            JsonDocumentFunction::StorageFree => ffi::OperationKind::JsonStorageFree,
                            JsonDocumentFunction::Pretty => ffi::OperationKind::JsonPretty,
                            JsonDocumentFunction::Quote => ffi::OperationKind::JsonQuote,
                            JsonDocumentFunction::Merge => ffi::OperationKind::JsonMerge,
                            JsonDocumentFunction::MergePatch => ffi::OperationKind::JsonMergePatch,
                            JsonDocumentFunction::MergePreserve => ffi::OperationKind::JsonMergePreserve,
                            JsonDocumentFunction::Search => ffi::OperationKind::JsonSearch,
                            JsonDocumentFunction::Query(target) => {
                                returning = Some((target, returning_collation));
                                ffi::OperationKind::JsonQuery
                            }
                            JsonDocumentFunction::Value(target) => {
                                returning = Some((target, returning_collation));
                                ffi::OperationKind::JsonValue
                            }
                        };
                        (kind, name, operands)
                    }
                    Expression::CaseConversion { uppercase, name, operands, .. } => {
                        (if uppercase { ffi::OperationKind::Upper } else { ffi::OperationKind::Lower }, name, operands)
                    }
                    Expression::Concat { syntax: crate::ConcatSyntax::Function(name), operands, .. } => {
                        (ffi::OperationKind::Concat, name, operands)
                    }
                    Expression::Concat { syntax: crate::ConcatSyntax::WithSeparator(name), operands, .. } => {
                        (ffi::OperationKind::ConcatWs, name, operands)
                    }
                    Expression::IfNull { name, operands, .. } => (ffi::OperationKind::IfNull, name, operands),
                    Expression::NullIf { name, operands, .. } => (ffi::OperationKind::NullIf, name, operands),
                    _ => unreachable!(),
                };
                if let Some((target, collation)) = returning {
                    let mut operands = operands.into_vec().into_iter();
                    let document = operands.next().expect("bound JSON document");
                    let path = operands.next().expect("bound JSON path");
                    let mut binding = self.operation(kind, document, path, operands.collect());
                    (binding.cast_target_kind, binding.cast_accuracy, binding.target_collation) =
                        cast_descriptor(target, collation);
                    return self.push_operation(binding);
                }
                let mut binding = self.operation(kind, Expression::Null, Expression::Null, operands.into_vec());
                binding.function_name_offset = self.literal_bytes.len();
                binding.function_name_length = name.len();
                self.literal_bytes.extend_from_slice(&name);
                return self.push_operation(binding);
            }
            Expression::MatchAgainst { mode, columns, search } => {
                use sql_parser::FulltextMode;
                let kind = match mode {
                    FulltextMode::Natural => ffi::OperationKind::MatchAgainst,
                    FulltextMode::Boolean => ffi::OperationKind::MatchAgainstBoolean,
                    FulltextMode::Phrase => ffi::OperationKind::MatchAgainstPhrase,
                    _ => unreachable!("unsupported match mode is not bound"),
                };
                let operation = self.operation(
                    kind, *search, Expression::Null,
                    columns.into_vec().into_iter().map(Expression::Column).collect(),
                );
                return self.push_operation(operation);
            }
            Expression::ElasticMatch { columns, search, options } => {
                let operands = columns.into_vec().into_iter()
                    .flat_map(|(column, boost)| [Expression::Column(column), boost]).collect();
                let operation = self.operation(ffi::OperationKind::ElasticMatch, *search, *options, operands);
                return self.push_operation(operation);
            }
            Expression::MatchScore => {
                let operation = self.operation(
                    ffi::OperationKind::MatchScore, Expression::Null, Expression::Null, Vec::new(),
                );
                return self.push_operation(operation);
            }
            Expression::LambdaParameter(index) => (ExpressionKind::LambdaParameter, index, 0, 0, 0),
            Expression::ArrayLambda { function, operands, .. } => {
                use crate::lambda::LambdaFunction;
                use ffi::OperationKind as Kind;
                let kind = match function {
                    LambdaFunction::Map => Kind::ArrayMap,
                    LambdaFunction::Filter => Kind::ArrayFilter,
                    LambdaFunction::First => Kind::ArrayFirst,
                    LambdaFunction::SortBy => Kind::ArraySortBy,
                };
                let mut operands = operands.into_vec().into_iter();
                let body = operands.next().expect("bound lambda body");
                let bound = self.operation(kind, body, Expression::Null, operands.collect());
                return self.push_operation(bound);
            }
            Expression::MapCall { function, operands, .. } => {
                use crate::MapFunction;
                use ffi::OperationKind as Kind;
                let kind = match function {
                    MapFunction::Construct => Kind::MapConstruct,
                    MapFunction::Keys => Kind::MapKeys,
                    MapFunction::Values => Kind::MapValues,
                };
                let bound = self.operation(kind, Expression::Null, Expression::Null, operands.into_vec());
                return self.push_operation(bound);
            }
            Expression::ArrayCall { function, operands, .. } => {
                use crate::ArrayFunction as Function;
                use ffi::OperationKind as Kind;
                let kind = match function {
                    Function::Construct => Kind::ArrayConstruct,
                    Function::Length => Kind::ArrayLength,
                    Function::Cardinality => Kind::ArrayCardinality,
                    Function::Sum => Kind::ArraySum,
                    Function::Average => Kind::ArrayAverage,
                    Function::Min => Kind::ArrayMin,
                    Function::Max => Kind::ArrayMax,
                    Function::Contains => Kind::ArrayContains,
                    Function::Membership => Kind::ArrayMembership,
                    Function::ElementAt => Kind::ArrayElementAt,
                    Function::Position => Kind::ArrayPosition,
                    Function::ToString => Kind::ArrayToString,
                    Function::Concat => Kind::ArrayConcat,
                    Function::Distinct => Kind::ArrayDistinct,
                    Function::Compact => Kind::ArrayCompact,
                    Function::Sort => Kind::ArraySort,
                    Function::Slice => Kind::ArraySlice,
                    Function::Append => Kind::ArrayAppend,
                    Function::Prepend => Kind::ArrayPrepend,
                    Function::Remove => Kind::ArrayRemove,
                    Function::Overlaps => Kind::ArrayOverlaps,
                    Function::ContainsAll => Kind::ArrayContainsAll,
                    Function::Difference => Kind::ArrayDifference,
                    Function::Range => Kind::ArrayRange,
                    Function::Union => Kind::ArrayUnion,
                    Function::Intersect => Kind::ArrayIntersect,
                    Function::Except => Kind::ArrayExcept,
                };
                let bound = self.operation(kind, Expression::Null, Expression::Null, operands.into_vec());
                return self.push_operation(bound);
            }
            Expression::VectorCall { function, operands, .. } => {
                use crate::VectorFunction as Function;
                use ffi::OperationKind as Kind;
                let kind = match function {
                    Function::L1Distance => Kind::VectorL1Distance,
                    Function::L2Distance => Kind::VectorL2Distance,
                    Function::L2Squared => Kind::VectorL2Squared,
                    Function::CosineDistance => Kind::VectorCosineDistance,
                    Function::InnerProduct => Kind::VectorInnerProduct,
                    Function::NegativeInnerProduct => Kind::VectorNegativeInnerProduct,
                    Function::L2Similarity => Kind::VectorL2Similarity,
                    Function::CosineSimilarity => Kind::VectorCosineSimilarity,
                    Function::InnerProductSimilarity => Kind::VectorInnerProductSimilarity,
                    Function::Distance => Kind::VectorDistance,
                    Function::Similarity => Kind::VectorSimilarity,
                    Function::Dimensions => Kind::VectorDimensions,
                    Function::Norm => Kind::VectorNorm,
                };
                let bound = self.operation(kind, Expression::Null, Expression::Null, operands.into_vec());
                return self.push_operation(bound);
            }
            Expression::Bitwise { operator, operands, .. } => {
                use crate::BitwiseOperator;
                use ffi::OperationKind as Kind;
                let kind = match operator {
                    BitwiseOperator::And => Kind::BitAnd,
                    BitwiseOperator::Or => Kind::BitOr,
                    BitwiseOperator::Xor => Kind::BitXor,
                    BitwiseOperator::ShiftLeft => Kind::BitShiftLeft,
                    BitwiseOperator::ShiftRight => Kind::BitShiftRight,
                    BitwiseOperator::Not => Kind::BitNot,
                };
                let mut operands = operands.into_vec().into_iter();
                let left = operands.next().expect("bitwise expression has an operand");
                let right = operands.next().unwrap_or(Expression::Null);
                let binding = self.operation(kind, left, right, Vec::new());
                return self.push_operation(binding);
            }
            Expression::Collate { value, collation, .. } => {
                let mut binding = self.operation(ffi::OperationKind::SetCollation, *value, Expression::Null, Vec::new());
                binding.target_collation = collation;
                return self.push_operation(binding);
            }
            Expression::Cast { value, target, output } => {
                let (kind, accuracy, collation) = cast_descriptor(target, output.collation());
                let mut binding = self.operation(kind, *value, Expression::Null, Vec::new());
                binding.cast_accuracy = accuracy;
                binding.target_collation = collation;
                return self.push_operation(binding);
            }
            Expression::Aggregate(aggregate) => {
                self.has_aggregate = true;
                let kind = Self::aggregate_operation(aggregate.function);
                let mut binding = self.operation(kind, Expression::Null, Expression::Null, aggregate.arguments);
                binding.aggregation = ffi::Aggregation::from_distinct(aggregate.distinct);
                let expression = self.push_operation(binding);
                if !aggregate.order.is_empty() {
                    let order = ffi::AggregateOrderBinding { operation: expression.relation, keys: self.order(aggregate.order) };
                    self.aggregate_order.push(order);
                }
                return expression;
            }
            Expression::Window(window) => {
                let index = self.window(*window);
                (ExpressionKind::Window, index, 0, 0, 0)
            }
            Expression::Predicate(predicate) => {
                let binding = self.predicate(*predicate);
                return self.push_operation(binding);
            }
            Expression::Row(items) => {
                let binding = self.operation(
                    ffi::OperationKind::Row,
                    Expression::Null,
                    Expression::Null,
                    items,
                );
                return self.push_operation(binding);
            }
        };
        ffi::ExpressionBinding {
            kind,
            levels,
            literal_collation,
            relation,
            integer,
            length,
            precision,
            temporal_kind,
            temporal_scale,
        }
    }

    fn tail(&mut self, tail: BoundTail, result: &mut ffi::StatementBinding) {
        result.tail_diagnostic.status = ffi::BindStatus::Bound;
        result.order = self.order(tail.order);
        if let Some(limit) = tail.limit {
            result.limit = std::iter::once(limit.count)
                .chain(limit.offset)
                .map(|value| ffi::LimitValueBinding {
                    expression: self.expression(value.expression),
                    cast_signed: value.cast_signed,
                })
                .collect();
        }
    }

    fn order(&mut self, order: Vec<crate::BoundOrder>) -> Vec<ffi::OrderBinding> {
        order
            .into_iter()
            .map(|key| ffi::OrderBinding {
                expression: self.expression(key.expression),
                descending: key.descending,
                nulls_first: key.nulls_first,
            })
            .collect()
    }

    fn push_operation(&mut self, binding: ffi::OperationBinding) -> ffi::ExpressionBinding {
        let reference = ffi::ExpressionBinding {
            kind: ffi::ExpressionKind::Operation,
            levels: 0,
            literal_collation: 0,
            relation: self.operations.len(),
            integer: 0,
            length: 0,
            precision: 0,
            temporal_kind: ffi::TemporalLiteralKind::Date,
            temporal_scale: 0,
        };
        self.operations.push(binding);
        reference
    }

    fn push_operands(&mut self, operands: Vec<Expression>) -> usize {
        let first = self.operands.len();
        if !operands.is_empty() {
            let placeholder = self.expression(Expression::Null);
            self.operands.resize(first + operands.len(), placeholder);
            for (index, operand) in operands.into_iter().enumerate() {
                let encoded = self.expression(operand);
                self.operands[first + index] = encoded;
            }
        }
        first
    }

    fn operation(
        &mut self,
        kind: ffi::OperationKind,
        left: Expression,
        right: Expression,
        extra: Vec<Expression>,
    ) -> ffi::OperationBinding {
        let left = self.expression(left);
        let right = self.expression(right);
        let operand_count = extra.len();
        let first_operand = self.push_operands(extra);
        ffi::OperationBinding {
            kind,
            aggregation: ffi::Aggregation::None,
            target_collation: 0,
            cast_accuracy: 0,
            cast_target_kind: kind,
            function_name_offset: 0,
            function_name_length: 0,
            left,
            right,
            first_operand,
            operand_count,
        }
    }

    fn predicate(&mut self, predicate: Predicate) -> ffi::OperationBinding {
        use ffi::OperationKind as K;
        use Expression::Null;
        let (kind, left, right, extra) = match predicate {
            Predicate::NullTest { operand, negated } => (
                if negated { K::IsNotNull } else { K::IsNull },
                operand,
                Null,
                Vec::new(),
            ),
            Predicate::AutoIncrementNullTest { operand, match_last_insert_id } => (
                if match_last_insert_id { K::EqualLastInsertId } else { K::AutoIncrementIsNull },
                operand,
                Null,
                Vec::new(),
            ),
            Predicate::Not(operand) => (K::Not, operand, Null, Vec::new()),
            Predicate::Truth(operand) => (K::Truth, operand, Null, Vec::new()),
            Predicate::Compare {
                operator,
                left,
                right,
            } => (
                match operator {
                    Comparison::Equal => K::Equal,
                    Comparison::NullSafeEqual => K::NullSafeEqual,
                    Comparison::NotEqual => K::NotEqual,
                    Comparison::Less => K::Less,
                    Comparison::LessEqual => K::LessEqual,
                    Comparison::Greater => K::Greater,
                    Comparison::GreaterEqual => K::GreaterEqual,
                },
                left,
                right,
                Vec::new(),
            ),
            Predicate::Logical { operator, operands } => (
                match operator {
                    LogicalOperator::And => K::And,
                    LogicalOperator::Or => K::Or,
                    LogicalOperator::Xor => K::Xor,
                },
                Null,
                Null,
                operands,
            ),
            Predicate::Like(operands) => (K::Like, Null, Null, Vec::from(operands)),
            Predicate::Between {
                subject,
                lower,
                upper,
                negated,
            } => (
                if negated { K::NotBetween } else { K::Between },
                subject,
                lower,
                vec![upper],
            ),
            Predicate::Membership {
                subject,
                values,
                negated,
            } => (
                if negated { K::NotIn } else { K::In },
                subject,
                Null,
                values,
            ),
            Predicate::Exists { query, negated } => (
                if negated { K::NotExists } else { K::Exists },
                query, Null, Vec::new(),
            ),
        };
        self.operation(kind, left, right, extra)
    }
}
