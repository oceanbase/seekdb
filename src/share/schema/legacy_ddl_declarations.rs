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

// Header input for C++ translation units that still contain retired SQL DDL code.
// Bazel only generates declarations from this file. Linking a call without a
// native owner is an error.

#[cxx::bridge(namespace = "oceanbase::sql::command")]
mod ffi {

    #[derive(Clone, Copy)]
    struct ColumnTypeOptions {
        enable_decimal_int: bool,
        convert_real_to_decimal: bool,
        mysql_compatible_dates: bool,
        for_pl: bool,
    }
    enum ForeignKeyStorageClass {
        Float,
        Double,
        DecimalInteger,
        Number,
        String,
        Other,
    }

    struct ForeignKeyStorageColumn {
        code: i32,
        storage_class: ForeignKeyStorageClass,
        collation: i32,
        length: i32,
    }

    struct ForeignKeyStoragePair {
        present: bool,
        child: ForeignKeyStorageColumn,
        parent: ForeignKeyStorageColumn,
    }

    enum ForeignKeyColumnDiagnostic {
        Valid,
        Arity,
        TooManyColumns,
        MissingColumn,
        Incompatible,
        ShortChildColumn,
    }


    enum SelfForeignKeyDiagnostic {
        Valid,
        Empty,
        Overlap,
    }

    struct ForeignKeyActionColumn {
        present: bool,
        id: u64,
        generated: bool,
        nullable: bool,
    }

    struct ForeignKeyGeneratedBase {
        code: i32,
        matched: bool,
    }

    enum ForeignKeySetNullDiagnostic {
        Valid,
        MissingColumn,
        GeneratedColumn,
        NotNullable,
        StoredGeneratedBase,
        CatalogError,
    }

    struct ForeignKeySetNullResult {
        diagnostic: ForeignKeySetNullDiagnostic,
        code: i32,
        slot: usize,
    }

    enum ForeignKeyCatalogOperation {
        Create,
        AlterAdd,
        AlterState,
    }

    enum ForeignKeyCatalogReference {
        Copy,
        Primary,
        Index,
        Invalid,
    }

    enum ForeignKeyCatalogLookup {
        SelfReference,
        StoredId,
        EffectiveName,
    }

    struct ForeignKeyCatalogParent {
        code: i32,
        present: bool,
        temporary: bool,
        has_session: bool,
        recycled: bool,
        same_table_id: bool,
    }

    struct ForeignKeyCatalogName {
        code: i32,
        exists: bool,
    }

    struct ForeignKeyCatalogRequest {
        operation: ForeignKeyCatalogOperation,
        self_reference: bool,
        mock: bool,
        empty_name: bool,
        reference: ForeignKeyCatalogReference,
        inner: bool,
        child_has_session: bool,
    }

    enum ForeignKeyCatalogStatus {
        Parent,
        TrackParent,
        Mock,
        ModifyState,
        ServiceError,
        Unexpected,
        DuplicateName,
        MissingParent,
        HiddenParent,
        RecycledParent,
    }

    struct ForeignKeyCatalogResult {
        code: i32,
        status: ForeignKeyCatalogStatus,
    }

    enum SchemaDependencyKind {
        Table,
        MockParent,
        Unsupported,
    }

    struct SchemaDependencyEntry {
        kind: SchemaDependencyKind,
        id: u64,
        version: i64,
    }

    struct SchemaChangeVersion {
        code: i32,
        version: i64,
    }

    enum ViewReferenceType {
        TableOrView,
        RoutineOrPackage,
        Unsupported,
    }

    struct ViewReferenceEntry {
        kind: ViewReferenceType,
        id: u64,
        internal_pl: bool,
    }

    struct SchemaDependencyVersion {
        id: u64,
        version: i64,
    }

    struct SchemaDependencyBatch {
        code: i32,
        count: usize,
    }

    struct CreateForeignKeyParent {
        id: u64,
        mock: bool,
    }

    struct ReplacedMockChildren {
        code: i32,
        present: bool,
        count: usize,
    }

    struct MockChildPresence {
        code: i32,
        present: bool,
    }

    enum SchemaDependencyStatus {
        Valid,
        ServiceError,
        Allocation,
        Unsupported,
        Conflict,
        MissingMockParent,
    }

    struct SchemaDependencyResult {
        status: SchemaDependencyStatus,
        code: i32,
    }

    struct DdlDatabaseEntry {
        code: i32,
        present: bool,
        id: u64,
        recycle_bin: bool,
    }

    struct DdlDatabaseState {
        code: i32,
        present: bool,
        recycled: bool,
    }

    enum ActiveDdlDatabaseStatus {
        Found,
        ServiceError,
        Missing,
        Recycled,
    }

    struct ActiveDdlDatabaseResult {
        status: ActiveDdlDatabaseStatus,
        code: i32,
        id: u64,
    }


    struct ForeignKeyDropEntry<'a> {
        name: &'a [u8],
        child: u64,
        column_count: usize,
        mock: bool,
    }

    struct ForeignKeyDropAction<'a> {
        valid: bool,
        name: &'a [u8],
    }

    struct ForeignKeyDropSelection {
        slot: usize,
        mock: bool,
    }

    enum ForeignKeyDropColumnStatus {
        Allowed,
        InvalidAction,
        RetainedForeignKey,
    }

    struct ForeignKeyDropColumnResult {
        status: ForeignKeyDropColumnStatus,
        column: u64,
    }

    enum ForeignKeyProjectionSide {
        Child,
        Parent,
    }

    struct ForeignKeyProjectionColumn {
        present: bool,
        id: u64,
    }

    struct ForeignKeyProjectionResult {
        code: i32,
        missing: bool,
    }

    enum ForeignKeyNameReservation {
        Published,
        Previous,
    }

    enum ForeignKeyNameDiagnostic {
        Bound,
        Empty,
        Duplicate,
    }

    struct ForeignKeyNameResult {
        code: i32,
        diagnostic: ForeignKeyNameDiagnostic,
    }

    struct ForeignKeyNameReservationResult {
        code: i32,
        occupied: bool,
    }

    enum ForeignKeyParentDiagnostic {
        Bound,
        CrossDatabaseMock,
        CannotAdd,
    }

    struct ForeignKeyParentResult {
        code: i32,
        diagnostic: ForeignKeyParentDiagnostic,
    }

    struct ForeignKeyParentLookup {
        code: i32,
        missing: bool,
    }

    struct ForeignKeyParentIndex {
        code: i32,
        matched: bool,
    }

    enum ForeignKeyIndexBinding {
        Resolver,
        SelfUnique,
        SelfPrefix,
    }

    enum ForeignKeyReferenceKind {
        Missing,
        Primary,
        Unique,
        Prefix,
    }

    struct ForeignKeyReferencePlan {
        code: i32,
        kind: ForeignKeyReferenceKind,
        has_id: bool,
        id: u64,
    }

    struct ForeignKeyIndexFacts {
        code: i32,
        present: bool,
        has_id: bool,
        id: u64,
        unique: bool,
        column_count: usize,
    }

    struct ForeignKeyIndexCount {
        code: i32,
        count: usize,
    }

    struct EnumSetMemberFact<'a> {
        bytes: &'a [u8],
        character_count: i32,
        contains_separator: bool,
    }

    enum EnumSetStatus {
        Valid,
        MemberTooLong,
        SetSeparator,
        Duplicate,
        TooMany,
    }

    struct EnumSetValidation {
        status: EnumSetStatus,
        member: usize,
        warnings: Vec<usize>,
        display_length: i32,
    }

    struct TimestampDefaultFacts {
        explicit_defaults: bool,
        generated: bool,
        first: bool,
        declared_nullable: bool,
        has_default: bool,
        default_is_null: bool,
        on_update: bool,
        no_zero_date: bool,
    }

    enum ImplicitTimestampDefault {
        Keep,
        Required,
        Nullable,
        CurrentTimestamp,
        Zero,
        Null,
        InvalidDefault,
    }

    enum TaskWaitMode {
        Observe,
        SchemaChange,
        CancellableSchemaChange,
        RetryingChange,
        IndexDrop,
    }

    enum TaskWaitStatus {
        InvalidTask,
        Pending,
        Completed,
        CompletedSilently,
        Retry,
        Interrupted,
        Standby,
        ShuttingDown,
    }

    struct TaskObservation {
        finished: bool,
        retryable: bool,
    }

    struct TaskWaitResult {
        status: TaskWaitStatus,
        session_error: i32,
    }

    enum RoutineKind {
        Procedure,
        Function,
    }

    enum ViewOperation {
        Create,
        Replace,
        Alter,
    }

    enum IndexForm {
        Normal,
        Unique,
        Spatial,
        Fulltext,
        Vector,
        Multivalue,
        UniqueMultivalue,
    }

    enum IndexDomainDiagnostic {
        Ok,
        InvalidForm,
        MissingColumn,
        SpatialNeedsGeometry,
        SpatialFlavor,
        SpatialKeyCount,
        SpatialPrefix,
        SpatialGenerated,
        SpatialOrder,
        SpatialNullable,
        SpatialExpression,
        FunctionalField,
        InvalidColumn,
        VectorGenerated,
        VectorType,
        VectorDimension,
        VectorParameters,
        FulltextType,
    }

    struct SpatialIndexColumn {
        present: bool,
        geometry: bool,
        key_count: i64,
        prefix: bool,
        virtual_generated: bool,
        explicit_order: bool,
        nullable: bool,
    }

    struct SpatialIndexBinding {
        diagnostic: IndexDomainDiagnostic,
        form: IndexForm,
    }

    enum VectorIndexColumnKind {
        OtherIndex,
        Text,
        Collection,
    }

    struct VectorIndexBinding {
        diagnostic: IndexDomainDiagnostic,
        kind: VectorIndexColumnKind,
    }

    enum IndexKeyExpressionStatus {
        Ok,
        ExplicitMultivalueDirection,
        InvalidForm,
    }

    struct IndexKeyExpression {
        status: IndexKeyExpressionStatus,
        form: IndexForm,
        multivalue: bool,
    }

    enum IndexStorage {
        Unspecified,
        NormalLocal,
        NormalGlobal,
        UniqueLocal,
        UniqueGlobal,
        HeapPrimary,
        SpatialLocal,
        SpatialGlobal,
        FulltextLocal,
        VectorLocal,
        MultivalueLocal,
        UniqueMultivalueLocal,
    }

    enum IndexStorageStatus {
        Allowed,
        Fulltext,
        Multivalue,
        Vector,
        SpatialOnPartitionedTable,
        InvalidForm,
    }

    struct IndexStorageBinding {
        status: IndexStorageStatus,
        storage: IndexStorage,
        build_global_schema: bool,
    }

    struct OrdinaryIndexKey {
        prefix: i32,
        functional: bool,
        column_count: i64,
    }

    enum OrdinaryIndexKeyWrite {
        Prefix,
        Named,
        Expression,
        Append,
        RememberGenerated,
        Publish,
    }

    struct IndexKeyStorageFacts {
        spatial: bool,
        dense_vector_or_spiv_aux: bool,
        fulltext: bool,
        multivalue: bool,
    }

    struct SpatialIndexColumnIds {
        cellid: u64,
        mbr: u64,
    }

    enum IndexKeyStorageWrite {
        BuildSpatial,
        CheckVector,
        BuildVector,
        BuildFulltext,
        BuildMultivalue,
        BuildOrdinary,
    }

    struct IndexColumnRouteFacts {
        check_data_schema: bool,
        valid_data_schema: bool,
        vector: bool,
        text_or_multivalue: bool,
        doc_rowkey: bool,
        rowkey_doc: bool,
        fulltext_words: bool,
        multivalue: bool,
    }

    enum IndexColumnRoute {
        InvalidDataSchema,
        InvalidAuxiliary,
        Ordinary,
        Vector,
        DocRowkey,
        RowkeyDoc,
        Fulltext,
        Multivalue,
    }

    enum IndexColumnRole {
        Key,
        BaseRowkey,
        Storing,
        HiddenStoring,
    }

    enum IndexColumnFinalize {
        RecordKeyCounts,
        AppendShadowPrimaryKeys,
        RecordRowkeyCount,
        AppendHeapPartitionKeys,
        SortById,
    }

    enum IndexColumnDiagnostic {
        MissingKey,
        MissingColumn,
        WrongColumn,
        FunctionalLob,
        FunctionalJson,
        Json,
    }

    struct PhysicalIndexColumn {
        code: i32,
        found: bool,
        forbid_lob: bool,
        functional: bool,
        extension: bool,
        json: bool,
        collection: bool,
        geometry: bool,
    }

    struct OrdinaryIndexColumnLayout {
        unique: bool,
        heap: bool,
        global: bool,
        key_count: usize,
        base_rowkey_count: usize,
        storing_count: usize,
        hidden_storing_count: usize,
    }

    enum IndexColumnWriteAction {
        InvalidColumn,
        DuplicateKey,
        MarkStoring,
        KeepExisting,
        Insert,
    }

    struct IndexGeneratedColumnFacts {
        generated: bool,
        virtual_generated: bool,
        stored_generated: bool,
        fulltext: bool,
        vector: bool,
        spatial: bool,
        multivalue: bool,
        multivalue_array: bool,
    }

    enum IndexColumnDefaultCleanup {
        Preserve,
        ClearVirtual,
        ClearStored,
        ClearValue,
    }

    struct IndexColumnWriteFacts {
        source: IndexGeneratedColumnFacts,
        key: bool,
        rowkey: bool,
        hidden: bool,
        storing: bool,
        position: i64,
        fulltext_table: bool,
        multivalue_table: bool,
        vector_spiv_table: bool,
        word_segment: bool,
        length: i64,
        word_limit: i64,
    }

    struct IndexColumnWritePlan {
        cleanup: IndexColumnDefaultCleanup,
        rowkey_position: i64,
        index_position: i64,
        set_order: bool,
        set_hidden: bool,
        mark_storing: bool,
        copy_spatial_id: bool,
        normalize_auxiliary: bool,
        normalize_vector: bool,
        set_word_length: bool,
        word_length: i64,
    }

    enum IndexShadowSource {
        Partition,
        Subpartition,
        BaseRowkey,
        Dependencies,
    }

    enum IndexShadowError {
        InvalidDataSchema,
        Unexpected,
        MissingColumn,
        WrongColumn,
        Json,
    }

    struct IndexShadowLayout {
        check_data_schema: bool,
        valid_data_schema: bool,
        heap: bool,
        global_unique: bool,
        unique: bool,
        partition: bool,
        subpartition: bool,
        shadow_id_base: u64,
    }

    struct IndexShadowColumn {
        found: bool,
        id: u64,
        forbid_lob: bool,
        extension: bool,
        json: bool,
        generated: bool,
    }

    struct IndexShadowSourceCount {
        code: i32,
        count: usize,
    }

    struct OrdinaryIndexExpression {
        column_reference: bool,
        geometry: bool,
        json: bool,
        collection: bool,
        text: bool,
    }

    enum OrdinaryIndexExpressionStatus {
        Ok,
        Field,
        Geometry,
        Json,
        Lob,
    }

    struct DdlParallelismDegree {
        code: i32,
        degree: u64,
    }

    struct DdlParallelismEnabled {
        code: i32,
        enabled: bool,
    }

    enum GlobalIndexSchemaWrite {
        CopyTable,
        CopyArgument,
        BindKeys,
        BuildColumns,
        PublishSchema,
    }

    struct IndexBuildResult {
        code: i32,
        missing_index: bool,
    }

    struct AlterIndexInterruption {
        code: i32,
        drop_unfinished_index: bool,
    }

    struct IndexBuildObservation {
        code: i32,
        completed: bool,
    }

    enum CreationColumnNameStatus {
        Valid,
        TooMany,
        Invalid,
        InvalidByte,
        TooLong,
        Duplicate,
    }

    struct CreationProjectionName<'a> {
        text: &'a [u8],
    }

    struct CreationProjectionNameCheck {
        status: CreationColumnNameStatus,
        index: usize,
    }

    enum ColumnStorageMetadata {
        EnumSet,
        Collection,
        String,
        Scalar,
    }

    struct ColumnStorageType {
        physical_type: i32,
        charset: i32,
        collation: i32,
        length: i32,
        length_semantics: i32,
        precision: i32,
        scale: i32,
        members: usize,
        metadata: ColumnStorageMetadata,
        ignores_precision: bool,
    }

    struct ColumnTypeComparison {
        code: i32,
        same: bool,
    }

    struct AlterColumnTable {
        supports_alter: bool,
        view: bool,
        system_id: bool,
        has_autoincrement: bool,
        index: bool,
        column_count: usize,
        key_limit: i64,
    }

    struct AlterColumnStorage {
        physical_type: i32,
        charset: i32,
        collation: i32,
        length: i32,
        nullable: bool,
        autoincrement: bool,
        string: bool,
        key_string: bool,
        large_text: bool,
        char_type: bool,
        binary_collation: bool,
        integer: bool,
        geometry: bool,
        geometry_type: i32,
        srid: u32,
        lob_json_or_geometry: bool,
    }

    struct AlterColumnChange {
        source_valid: bool,
        same_table: bool,
        source: AlterColumnStorage,
        destination: AlterColumnStorage,
        names_match: bool,
        integer_widening: bool,
        rowkey: bool,
        heap_rowkey: bool,
    }

    struct AlterColumnKey {
        code: i32,
        rowkey: bool,
        index_key: bool,
        string: bool,
        string_lob: bool,
    }

    enum ColumnRewriteKind {
        Number,
        DecimalInt,
        DateOrYear,
        EnumSet,
        Bit,
        Character,
        TimestampOrDatetime,
        Integer,
        Json,
        Collection,
        Other,
    }

    struct ColumnRewriteStorage {
        column: ColumnStorageType,
        kind: ColumnRewriteKind,
        string: bool,
        temporal_family: bool,
        string_lob: bool,
        lob_storage: bool,
        tiny_text: bool,
        default_number: bool,
        whole_digits: i64,
        number_scale: i64,
        decimal_width: i32,
    }

    struct ColumnRewriteChange {
        source: ColumnRewriteStorage,
        destination: ColumnRewriteStorage,
        max_number_precision: i64,
        integer_widening: bool,
        string_widening: bool,
    }

    enum ColumnRewriteStatus {
        None,
        Charset,
        Collation,
        NonString,
    }

    struct ColumnRewriteResult {
        code: i32,
        offline: bool,
        status: ColumnRewriteStatus,
    }

    enum AlterColumnDependencyKind {
        Number,
        Integer,
        Text,
        Bit,
        Char,
        Varchar,
        Varbinary,
        EnumSet,
        DateTime,
        Timestamp,
        Other,
    }

    struct AlterDependencyStorage {
        column: ColumnStorageType,
        kind: AlterColumnDependencyKind,
        string: bool,
        physical_char: bool,
        physical_varchar: bool,
        metadata_type: i32,
        float_class: bool,
        signed_float: bool,
        accuracy_length: i32,
    }

    struct AlterDependencyChange {
        source: AlterDependencyStorage,
        destination: AlterDependencyStorage,
        column_id: u64,
        rowkey: bool,
        partition_key: bool,
        generated_dependents: bool,
        forbids_key_lob: bool,
        integer_widening: bool,
    }

    struct AlterDependencyIndexes {
        code: i32,
        count: usize,
    }

    struct AlterDependencyIndex {
        code: i32,
        vector: bool,
        builtin_vector: bool,
        rowkey_count: usize,
    }

    struct AlterDependencyIndexKey {
        code: i32,
        id: u64,
        vector_vid: bool,
    }

    enum AlterDependencyStatus {
        Allowed,
        KeyLob,
        VectorType,
        ForeignKeyType,
        ForeignKeyPrecision,
        ForeignKeyFloat,
        ForeignKeyDouble,
        ForeignKeyUnsignedFloat,
        ForeignKeyUnsignedDouble,
        CheckConstraint,
        PrefixIndex,
        ForeignKeyEncoding,
    }

    struct AlterDependencyResult {
        code: i32,
        offline: bool,
        status: AlterDependencyStatus,
    }

    enum ColumnRouteOperation {
        Add,
        Move,
        Other,
    }

    struct ColumnRoutePlacement {
        operation: ColumnRouteOperation,
        first: bool,
        before: bool,
        after: bool,
        before_is_source: bool,
        after_is_source: bool,
    }

    struct ColumnRoutePosition {
        code: i32,
        end: bool,
        hidden: bool,
        source: bool,
        before: bool,
        after: bool,
    }

    struct ColumnRouteFacts {
        heap: bool,
        heap_primary_key_column: bool,
        declare_primary_key: bool,
        has_no_primary_key: bool,
        nullable: bool,
        rowkey: bool,
        old_length: i32,
        new_length: i32,
    }

    struct ColumnRouteBool {
        code: i32,
        value: bool,
    }

    struct ColumnRouteIndexCount {
        code: i32,
        count: usize,
    }

    struct ColumnRouteVectorSize {
        code: i32,
        bytes: i64,
    }

    struct ColumnRouteResult {
        code: i32,
        offline: bool,
        heap_primary_key_error: bool,
    }

    enum ColumnTaskKind {
        Empty,
        Normal,
        AddOnline,
        AddInstant,
        CompoundInstant,
        AddOffline,
        Drop,
        ColumnRedefinition,
        TableRedefinition,
        Modify,
        ModifyAutoincrement,
        AlterPartition,
        Other,
    }

    enum ColumnTaskOperation {
        Add,
        Drop,
        Change,
        Modify,
        Alter,
        Unknown,
    }

    enum ColumnTaskAddKind {
        Online,
        Instant,
        Offline,
        Redefinition,
    }

    enum ColumnTaskError {
        None,
        MissingDrop,
        DropHeapPrimaryKey,
        MissingRowkey,
        MultiplePrimaryKeys,
        GeneratedAutoincrement,
        HeapAutoincrement,
        MultipleAutoincrements,
    }

    struct ColumnTaskAddFacts {
        instant: bool,
        autoincrement: bool,
        primary_key: bool,
        not_null_constraint: bool,
        stored_generated: bool,
        exists: bool,
        action_count: usize,
    }

    struct ColumnTaskActionFact {
        code: i32,
        operation: ColumnTaskOperation,
        same_name: bool,
    }

    struct ColumnTaskAddResult {
        code: i32,
        kind: ColumnTaskAddKind,
    }

    struct ColumnTaskDropFacts {
        exists: bool,
        heap_primary_key: bool,
        lob: bool,
        autoincrement: bool,
    }

    struct ColumnTaskPreflightResult {
        code: i32,
        task: ColumnTaskKind,
        force_inplace: bool,
        invalid_operation: bool,
        missing_drop: bool,
        slot: usize,
    }

    struct ColumnTaskModifyFacts {
        offline: bool,
        primary_key: bool,
        has_rowkey: bool,
        has_primary_key: bool,
        add_autoincrement: bool,
        generated: bool,
        has_autoincrement: bool,
        heap_primary_key: bool,
        old_nullable: bool,
    }

    struct ColumnTaskState {
        task: ColumnTaskKind,
        retry_at_executor: bool,
        lob_drops: u64,
    }

    struct ColumnTaskUpdate {
        state: ColumnTaskState,
        error: ColumnTaskError,
    }

    struct ColumnTaskPromotionFacts {
        original_count: usize,
        action_count: usize,
        lob_drops: u64,
    }

    struct ColumnPromotionStoredAction {
        code: i32,
        operation: ColumnTaskOperation,
        stored_generated: bool,
    }

    struct ColumnPromotionLob {
        code: i32,
        end: bool,
        lob: bool,
    }

    struct ColumnTaskPromotionResult {
        code: i32,
        task: ColumnTaskKind,
        force_inplace: bool,
    }

    enum AlterTableTaskKind {
        Empty,
        Normal,
        AddOnline,
        AddInstant,
        AddOffline,
        CompoundInstant,
        Drop,
        DropInstant,
        ColumnRedefinition,
        ModifyAutoincrement,
        CreateIndex,
        CreateLocalPartitionedIndex,
        Redefinition,
        Modify,
        AddPrimary,
        DropPrimary,
        ReplacePrimary,
        PartitionBy,
        ConvertCharacter,
        ChangeColumnName,
        OtherMetadata,
        OtherSingleTable,
        OtherDoubleTable,
    }

    enum IndexTaskAction {
        Add,
        Drop,
        Rename,
        OtherIndex,
        AddPrimary,
        DropPrimary,
        ReplacePrimary,
        DropForeignKey,
    }

    struct AlterIndexActionFact {
        code: i32,
        action: IndexTaskAction,
        fulltext_or_multivalue: bool,
    }

    struct HeapIndexNameMatches {
        code: i32,
        source: bool,
        destination: bool,
    }

    enum AlterIndexTaskError {
        None,
        Catalog,
        Allocation,
        ReusesSpecialName,
        TooManySpecialIndexes,
        HeapCatalog,
        RenameFromReserved,
        RenameToReserved,
        ReservedName,
        OfflineWithIndex,
        CompoundPrimary,
        PrimaryOnHeap,
        MultiplePrimaryKeys,
    }

    struct AlterIndexTaskResult {
        task: AlterTableTaskKind,
        drops_and_adds: bool,
        error: AlterIndexTaskError,
        code: i32,
        slot: usize,
        previous_slot: usize,
    }

    enum AlterTaskPartition {
        None,
        Edit,
        Repartition,
    }

    enum AlterTaskConstraintAction {
        Add,
        ChangeState,
        Drop,
        Unknown,
    }

    struct AlterTaskConstraints {
        action: AlterTaskConstraintAction,
        only_columns: bool,
        count: usize,
        columns: usize,
    }

    struct AlterTaskConstraint {
        available: bool,
        not_null: bool,
        count: usize,
        has_existing_column: bool,
        column: u64,
        validate: bool,
    }

    struct AlterConstraintColumn {
        available: bool,
        has_original: bool,
        id: u64,
        renamed: bool,
        modify: bool,
        decimal_int: bool,
        numeric_target: bool,
    }

    struct AlterCharacterEncoding {
        charset: i32,
        has_collation: bool,
        collation: i32,
        original_collation: i32,
    }

    struct AlterCharacterColumn {
        available: bool,
        id: u64,
        convertible: bool,
    }

    enum NotNullValidationError {
        None,
        InvalidSchema,
        MixedActions,
    }

    struct NotNullValidationPlan {
        on_new_columns: bool,
        on_existing_columns: bool,
        error: NotNullValidationError,
    }

    enum NotNullDeferralRoute { Inplace, Copy }

    struct NotNullDeferralColumn {
        exists: bool,
        id: u64,
    }

    enum AlterTableTaskError {
        None,
        Catalog,
        LobConflict,
        ConflictingActions,
        ConflictingConstraint,
        CollationMismatch,
        ForeignKeyEncoding,
        InstantDisabled,
        ForceDisabled,
        OptionsConflict,
        ForeignKeyConflict,
        MultivalueCompanion,
        BuildingIndex,
        ChangingDomainIndex,
        SparseIndex,
        AddingConstraint,
        DropAndAddIndexDisabled,
    }

    struct AlterTableTaskFacts {
        column_task: AlterTableTaskKind,
        adds_foreign_key: bool,
        alters_foreign_key: bool,
        alters_options: bool,
        alters_indexes: bool,
        alters_constraints: bool,
        partition: AlterTaskPartition,
        convert: bool,
        original_column_count: usize,
        drops_and_adds_index: bool,
        instant: bool,
        force: bool,
        decreases_lob_threshold: bool,
        other_lob_options: bool,
        column_count: usize,
    }

    enum OfflineAlterStep {
        InvalidateDependencies,
        ApplyPrimaryKey,
        ModifyNotNullValidation,
        MarkAutoincrement,
        GuardForce,
        ApplyColumnChanges,
        CreateHiddenTable,
        CreateBoundHiddenTable,
        ApplyPartitionChanges,
        ApplyConstraints,
        ConvertCharacter,
        LowerLobThreshold,
        StoreSchema,
        StoreAssociatedSchema,
        GuardConflictingTask,
        SubmitSingleTableTask,
        SubmitDoubleTableTask,
    }

    struct OfflineAlterRequest {
        task: AlterTableTaskKind,
        columns: bool,
        rename: bool,
        force: bool,
        partitions: bool,
        applies_constraints: bool,
        convert_character: bool,
        index_count: usize,
    }

    enum OnlineConstraintAction {
        None,
        Add,
        ChangeState,
        Other,
    }

    enum OnlinePartitionAction {
        Other,
        Add,
        Drop,
        Truncate,
        Rename,
        AddSub,
        DropSub,
        TruncateSub,
        RenameSub,
    }

    enum OnlineAlterStep {
        SnapshotValidation,
        DeferForeignKey,
        DeferNotNull,
        HideNewNotNullColumns,
        IncreaseProgressiveRound,
        InvalidateDependencies,
        CheckEmptyIndex,
        LockRename,
        ApplyColumns,
        NormalizeAutoIncrement,
        ApplyOptions,
        BuildRenameDefense,
        LockOptions,
        ApplyForeignKeys,
        RebuildRenameTriggers,
        ApplyIndexes,
        ApplyConstraints,
        ApplyPartitionSchema,
        UpdateAutoIncrement,
        StoreSchema,
        ReplaceMockForeignKeyParent,
        StoreMockForeignKeyParents,
        PreparePartitionTablets,
        DropPartitionTablets,
        CreatePartitionTablets,
        CleanupInstantDrop,
    }

    struct OnlineAlterCommand {
        step: OnlineAlterStep,
        flag: bool,
        partition: OnlinePartitionAction,
    }

    enum OnlineTaskIndexAction {
        Other,
        Add,
        Rebuild,
        Drop,
    }

    struct OnlineTaskIndexEntry {
        code: i32,
        action: OnlineTaskIndexAction,
        supports_empty_table: bool,
    }

    struct OnlineTaskIndexBuild {
        primary: bool,
        vector: bool,
        has_document_rowkey: bool,
    }

    enum OnlineIndexAddKind {
        Ordinary,
        TextOrArray,
        Global,
        Primary,
    }

    struct OnlineIndexAddRequest {
        kind: OnlineIndexAddKind,
        internal: bool,
        table_partitioned: bool,
        index_partitioned: bool,
        has_rowkey: bool,
        without_primary_key: bool,
        indexes: i64,
        index_limit: i64,
        auxiliary_tables: i64,
        auxiliary_limit: i64,
    }

    enum OnlineIndexAddStatus {
        Create,
        SkipPrimary,
        DuplicatePrimary,
        UnsupportedPrimary,
        IndexLimit,
    }

    enum OnlineIndexAddStorage {
        Current,
        GlobalLocalStorage,
        GlobalStorage,
    }

    struct OnlineIndexAddPlan {
        code: i32,
        status: OnlineIndexAddStatus,
        storage: OnlineIndexAddStorage,
    }

    struct OnlineIndexApplicationRequest {
        copy_global_schema: bool,
        index_partitioned: bool,
        empty_table: bool,
        text_or_array: bool,
        fulltext: bool,
    }

    struct OnlineIndexFact {
        code: i32,
        value: bool,
    }

    enum OnlineIndexStep {
        CopyGlobalSchema,
        CopyArgument,
        UseRowkeyDoc,
        GenerateAuxName,
        MarkAvailable,
        BindIndexExpressions,
        LockTable,
        BuildSchema,
        InsertSchema,
        RecordSchemaVersion,
        CreateTablets,
        ObtainSnapshot,
        PublishSchema,
    }

    struct IndexDropRequest {
        index_id: u64,
        unique: bool,
        internal: bool,
        unavailable: bool,
        scheduled: bool,
        foreign_keys: usize,
    }

    enum IndexDropAdmission {
        ReferencedUnique,
        ReferencedIndex,
        Building,
        Scheduled,
        Immediate,
    }

    struct OnlineTaskSchemaVersion {
        code: i32,
        version: i64,
    }

    struct OnlineTaskConstraintId {
        code: i32,
        id: u64,
    }

    struct OnlineForeignKeyObject {
        matched: bool,
        valid_id: bool,
        id: u64,
        external_parent: bool,
        parent_id: u64,
    }

    enum OnlineValidationKind {
        Check,
        NotNull,
        ForeignKey,
    }

    enum OnlineValidationStep {
        BindLockOwner,
        LockParent,
        LockChild,
        RecordTask,
    }

    struct OnlineAlterRequest {
        task: AlterTableTaskKind,
        columns: bool,
        indexes: bool,
        constraint: OnlineConstraintAction,
        partition: OnlinePartitionAction,
        alters_partitions: bool,
        converts_charset: bool,
        rename: bool,
        user_table: bool,
        update_index_options: bool,
    }

    struct OnlineAlterOptions {
        alter_options: bool,
        has_options: bool,
        progressive_merge: bool,
        idempotent: bool,
        has_foreign_key_updates: bool,
        rename: bool,
        auto_increment_option: bool,
        has_auto_increment: bool,
    }

    struct OnlineValidationRequest {
        constraint: OnlineConstraintAction,
        foreign_key_count: usize,
        foreign_key: OnlineForeignKeyFacts,
    }

    struct OnlineForeignKeyFacts {
        checks_enabled: bool,
        needs_validation: bool,
        validates: bool,
        changes_state: bool,
        changes_validation: bool,
    }

    struct OnlineNotNullPlan {
        code: i32,
        existing: bool,
        added: bool,
    }

    struct AlterTableTaskResult {
        task: AlterTableTaskKind,
        error: AlterTableTaskError,
        code: i32,
    }

    enum AlterColumnStatus {
        InvalidArgument,
        InvalidSchema,
        DuplicateName,
        SystemRestriction,
        KeyTooLong,
        SystemName,
        SystemNullability,
        TruncateLob,
        TruncateString,
        ChangeCharType,
        ChangeBinaryLength,
        ChangeToBinary,
        NarrowInteger,
        GeometryType,
        GeometrySrid,
        Encoding,
        NonStringType,
        SecondAutoincrement,
        RowkeyLob,
    }

    struct RowWidthLength {
        code: i32,
        bytes: i64,
    }

    struct HeapIndexCoverageFacts {
        index_schema: bool,
        table_partitioned: bool,
        table_with_primary_key: bool,
        table_without_primary_key: bool,
        local_storage: bool,
        partition_keys_valid: bool,
        partition_key_count: usize,
    }

    struct HeapIndexMember {
        code: i32,
        contains: bool,
    }

    enum HeapIndexCoverageStatus {
        Allowed,
        InvalidArgument,
        MissingColumn,
    }

    struct HeapIndexCoverageResult {
        code: i32,
        status: HeapIndexCoverageStatus,
    }

    enum IndexPartitionStatus {
        Allowed,
        LocalIndex,
        NonGlobalSchema,
        Subpartitions,
        InvalidStorage,
        RangePrefix,
        RangeGenerated,
        MissingIndexColumn,
    }

    struct IndexPartitionResult {
        code: i32,
        status: IndexPartitionStatus,
    }

    struct IndexPartitionFacts {
        has_subpartitions: bool,
        supported_storage: bool,
        partitioned: bool,
        partition_keys: usize,
        subpartition_keys: usize,
        range_partition: bool,
        range_subpartition: bool,
    }

    struct IndexPartitionColumnFact {
        code: i32,
        id: u64,
        position: i64,
        generated: bool,
    }

    struct IndexPartitionDependencyFact {
        code: i32,
        has_dependency: bool,
    }

    enum PartitionCoverageColumnKind {
        PrimaryKey,
        Ordinary,
        Generated,
    }

    struct PartitionCoverageColumn {
        code: i32,
        kind: PartitionCoverageColumnKind,
        dependencies: Vec<u64>,
    }

    struct PrimaryKeyMember {
        code: i32,
        contains: bool,
    }

    struct PartitionCoverageResult {
        code: i32,
        missing_primary_key_column: bool,
    }

    enum HashPartitionNameStatus {
        Written,
        InvalidIndex,
        BufferTooSmall,
    }
    struct HashPartitionNameResult {
        status: HashPartitionNameStatus,
        length: usize,
    }

    enum PartitionNameGroup { Partitions, Template, Children }
    enum PartitionNamePass { Schema, Partitions, Individual }
    enum PartitionNameOperation { Create, Alter, Other }
    enum PartitionNameStatus { Ok, Duplicate, DuplicateChild, DuplicateParent, Limit, MissingLayout }

    struct PartitionNamePosition {
        group: PartitionNameGroup,
        parent: usize,
        index: usize,
    }

    struct PartitionNameOptions {
        operation: PartitionNameOperation,
        limit: usize,
        seed: i64,
        partitioned: bool,
        subpartitioned: bool,
        is_template: bool,
        parents: i64,
        template_children: i64,
        aggregate_count: i64,
        max_count: i64,
    }

    struct PartitionNameCount {
        code: i32,
        count: usize,
    }
    struct PartitionSchemaLayout {
        stored_partitioned: bool,
        stored_composite: bool,
        partitioned: bool,
        composite: bool,
        hash_parents: bool,
        hash_children: bool,
        parents_present: bool,
        template_present: bool,
        parents: i64,
        configured_parents: i64,
        template_children: i64,
        configured_template_children: i64,
    }
    struct PartitionSchemaGroup {
        kind: PartitionNameGroup,
        parent: i64,
    }
    struct PartitionSchemaCount { code: i32, count: i64 }
    struct PartitionSchemaIndex { code: i32, index: i64 }
    enum PartitionSchemaFormatStatus {
        Valid, InvalidLayout, InvalidIndex, HashNameOverflow, TemplateNameOverflow,
    }
    struct PartitionSchemaFormatResult {
        code: i32,
        status: PartitionSchemaFormatStatus,
        generated: bool,
    }
    enum ExchangePartitionLevel { Single, Composite, Other }
    enum ExchangePartitionFamily { Range, List, Other }
    struct ExchangePartitionFacts {
        user_tables: bool,
        incoming_partitioned: bool,
        base_level: ExchangePartitionLevel,
        incoming_level: ExchangePartitionLevel,
        requested_level: ExchangePartitionLevel,
        base_family: ExchangePartitionFamily,
        base_child_family: ExchangePartitionFamily,
        incoming_family: ExchangePartitionFamily,
        matching_family: bool,
        incoming_count: i64,
    }
    struct ExchangePartitionLookup { code: i32, missing: bool, found: bool, children: i64 }
    struct ExchangePartitionPair { code: i32, base_rows: i64, incoming_rows: i64 }
    enum ExchangePartitionStatus {
        Valid, InvalidLayout, TableType, RangeOnly, UseSubpartition, CompositeAndPartitionedOnly,
        RangeOrListOnly, PartitionType, PartitionCount, PartitionKeys, PartitionBounds,
    }
    enum ExchangePartitionRoute { Invalid, ParentAndTable, ChildAndTable, ChildrenAndPartitions }
    struct ExchangePartitionResult {
        code: i32,
        status: ExchangePartitionStatus,
        route: ExchangePartitionRoute,
    }
    enum ExchangeTabletSource { IncomingTable, BaseParent, BaseChild, BaseChildren, IncomingPartitions }
    struct ExchangeTabletTarget {
        base_valid: bool,
        parent_present: bool,
        child_present: bool,
        parent_index_valid: bool,
        child_index_valid: bool,
    }
    enum ExchangeTabletStatus { Valid, InvalidBase, MissingPartition, InvalidIndex }
    struct ExchangeTabletResult { code: i32, status: ExchangeTabletStatus }
    struct ExchangeTableFacts {
        ddl_allowed: bool,
        auxiliary: bool,
        matching_table_kind: bool,
        matching_basic_options: bool,
        matching_compression_and_format: bool,
        matching_storage_options: bool,
        matching_row_store: bool,
        matching_encoding: bool,
        has_foreign_keys: bool,
        has_autoincrement: bool,
        matching_tablet_count: bool,
        incoming_partitioned: bool,
        base_constraints: usize,
        incoming_constraints: usize,
    }
    enum ExchangeDependency {
        BasePartitionTablespace, IncomingPartitionTablespace, Tablespace, Rowkey, Indexes, Lob,
    }
    struct ExchangeColumn { code: i32, end: bool, skip: bool, hidden: bool }
    struct ExchangeColumnPair {
        matching_names: bool,
        matching_mysql_flags: bool,
        both_virtual: bool,
        matching_shape: bool,
        matching_generation: bool,
        both_stored: bool,
    }
    enum ExchangeColumnValue { OriginalDefault, CurrentDefault, ExtendedType, GeneratedExpression }
    struct ExchangeValueEquality { code: i32, equal: bool }
    enum ExchangeCompatibilityStatus {
        Valid, TabletCount, DdlInProgress, Definitions, RowFormat,
        ForeignKeys, Autoincrement, OriginalDefault, GeneratedKind, Allocation,
    }
    struct ExchangeCompatibilityResult { code: i32, status: ExchangeCompatibilityStatus }
    enum ExchangeAuxiliaryKind { LocalIndex, LobMeta, LobPiece, Other }
    struct ExchangeAuxiliaryMember { code: i32, kind: ExchangeAuxiliaryKind }
    struct ExchangeAuxiliaryName<'a> { code: i32, name: &'a [u8] }
    enum ExchangeAuxiliaryStatus { Mapped, InvalidKind, InvalidCatalog, Definitions, Allocation }
    struct ExchangeAuxiliaryResult { code: i32, status: ExchangeAuxiliaryStatus }
    struct ExchangeAuxiliaryStorage {
        code: i32,
        table_id: u64,
        index: bool,
        lob: bool,
        local_storage: bool,
        global_storage: bool,
        available: bool,
    }
    struct ExchangeAuxiliaryScanResult { result: ExchangeAuxiliaryResult, global_indexes: Vec<u64> }
    struct ExchangeGlobalIndexes { base: Vec<u64>, incoming: Vec<u64> }
    enum ExchangeAuxiliaryTabletLayout { Table, Partition, Subpartition }
    enum ExchangeAuxiliaryTabletStatus { Collected, InvalidSource, MissingPartition, DifferentPartition }
    struct ExchangeAuxiliaryTabletResult { code: i32, status: ExchangeAuxiliaryTabletStatus }
    struct ExchangeAuxiliaryPartition { code: i32, present: bool, same_bounds: bool, tablet: u64 }
    struct ExchangeAuxiliaryDataPartition { code: i32, valid_source: bool }
    struct ExchangeMetadataTable {
        tablet_count: usize,
        old_partition_count: usize,
        new_partition_count: usize,
        auxiliary: bool,
    }
    struct ExchangeMetadataFacts {
        base: ExchangeMetadataTable,
        incoming: ExchangeMetadataTable,
        base_subpartitioned: bool,
        incoming_partitioned: bool,
        exchange_partition_ids: bool,
    }
    enum ExchangeMetadataKind {
        LiveOwner, Statistics, DmlMonitor, PartitionDefinition, PrepareHistory,
        RefreshVersion, History, TableAttributes, ProtectWrites,
    }
    enum ExchangeStatisticsLevel { Table, Partition, Subpartition }
    struct ExchangeMetadataWrite {
        kind: ExchangeMetadataKind,
        source_incoming: bool,
        destination_incoming: bool,
        slot: usize,
        level: ExchangeStatisticsLevel,
    }
    struct ExchangeMetadataResult { code: i32, invalid_arguments: bool }

    struct PartitionNameFact {
        code: i32,
        has_name: bool,
        name: Vec<u8>,
    }

    struct PartitionNameSeed {
        code: i32,
        index: i64,
    }

    struct PartitionNameResult {
        code: i32,
        status: PartitionNameStatus,
        name: Vec<u8>,
    }

    enum ProjectionSource {
        None,
        BaseTable,
        OtherTable,
    }

    enum ProjectionWindow {
        Other,
        Rank,
        Distribution,
    }

    struct ProjectionAccuracy {
        decimal: bool,
        precision: i16,
        scale: i16,
    }

    struct ProjectionFact {
        code: i32,
        source: ProjectionSource,
        static_scalar: bool,
        zero_eligible: bool,
        null_type: bool,
        restore_sequence: bool,
        window: ProjectionWindow,
        accuracy: ProjectionAccuracy,
    }

    struct ProjectionSourceDefault {
        code: i32,
        available: bool,
        generated: bool,
        non_null: bool,
    }

    enum ProjectionDefault {
        Preserve,
        Source,
        SignedZero,
        UnsignedZero,
        DoubleZero,
    }

    struct ProjectionTarget {
        code: i32,
        existing: bool,
        columns: usize,
        explicit_nullability: bool,
        check_width: bool,
        text_width: bool,
        geometry_reference: bool,
        hex: bool,
    }

    struct ProjectionNullability {
        code: i32,
        not_null: bool,
    }

    enum ProjectionPlacement {
        Append,
        KeepPosition,
        MoveToEnd,
    }

    enum ProjectionWidth {
        Unchecked,
        String,
        Text,
    }

    enum ProjectionStorage {
        Preserve,
        CopySrs,
        HexAsVarchar,
    }

    struct ProjectionEdit {
        placement: ProjectionPlacement,
        set_nullability: bool,
        nullable: bool,
        default_value: ProjectionDefault,
        width: ProjectionWidth,
        storage: ProjectionStorage,
    }

    struct CreationElementLimits {
        indexes: usize,
        storage: CreationStorageLimits,
    }

    struct CreationStorageLimits {
        row_bytes: i64,
        varchar_bytes: i64,
        lob_handle_bytes: i64,
        key_bytes: i64,
    }

    struct CreationColumnWidth {
        bytes: i64,
        varchar: bool,
        lob: bool,
        lob_max: i64,
    }

    struct CreationStoredColumn {
        code: i32,
        width: CreationColumnWidth,
        collection: bool,
        collection_default: i64,
        rowkey: bool,
        string_lob: bool,
    }

    enum CreationStorageStatus {
        Valid,
        ReadError,
        ColumnLength,
        RowSize,
    }

    struct CreationStorageResult {
        status: CreationStorageStatus,
        code: i32,
        slot: usize,
        max_length: i64,
        data_bytes: i64,
        key_bytes: i64,
    }

    struct CreationColumnFacts {
        code: i32,
        id: u64,
        width: CreationColumnWidth,
        string_key: bool,
        inline_primary: bool,
        explicit_null: bool,
        unique: bool,
        auto_increment: bool,
        timestamp: bool,
        visible: bool,
    }

    struct PrimaryKeyTypeFacts {
        forbid_lob: bool,
        extension: bool,
        json: bool,
        geometry: bool,
        collection: bool,
        generated: bool,
    }

    enum PrimaryKeyDiagnostic {
        WrongType,
        Json,
        Spatial,
        Generated,
        Duplicate,
        TooMany,
        TooLong,
        WrongLength,
        Nullable,
    }

    struct DeclaredPrimaryContext {
        code: i32,
        members: usize,
        rowkeys: usize,
        max_columns: usize,
        max_bytes: i64,
    }

    struct DeclaredPrimaryMember {
        code: i32,
        id: u64,
        column_type: PrimaryKeyTypeFacts,
        already_rowkey: bool,
        string: bool,
        string_lob: bool,
    }

    struct DeclaredPrimaryNullability {
        code: i32,
        explicit_null: bool,
    }

    struct CreationKeyLength {
        code: i32,
        bytes: i64,
    }

    enum IndexKeyDiagnostic {
        Allowed,
        PrefixType,
        PrefixLength,
        GeneratedPrefix,
        TooLong,
        WrongColumn,
        MissingColumn,
        InvalidColumnId,
        FunctionalLob,
        FunctionalJson,
        Json,
        Collection,
    }

    struct InlineIndexWidth {
        total: i64,
        limit: i64,
        bytes: i64,
        column_length: i32,
        prefix: i32,
        declared: bool,
        form: IndexForm,
    }

    struct InlineIndexWidthResult {
        total: i64,
        diagnostic: IndexKeyDiagnostic,
    }

    struct InlineIndexPreparationResult {
        code: i32,
        local_partition: bool,
    }

    struct InlineIndexFact {
        code: i32,
        value: bool,
    }

    enum InlineIndexStorage { Ordinary, Vector, Fulltext, Multivalue }
    enum InlineIndexStep {
        AssignArgument,
        ApplyPartition,
        RaiseLobThreshold,
        AppendVector,
        RememberVectorColumn,
        AppendFulltext,
        AppendMultivalue,
        AppendPartitionResult,
        AppendArgument,
    }

    struct IndexKeyMemberFact {
        available: bool,
        id_matches: bool,
        prefix: i32,
        functional: bool,
        text: bool,
        forbid_lob: bool,
        fulltext: bool,
        blob: bool,
        extension: bool,
        json: bool,
        array_component: bool,
        string: bool,
        string_lob: bool,
        vector: bool,
    }

    struct IndexKeyResult {
        code: i32,
        slot: usize,
        diagnostic: IndexKeyDiagnostic,
    }

    struct CreationUserColumn {
        code: i32,
        present: bool,
    }

    enum CreationColumnKey {
        None,
        Primary,
        HeapPrimary,
    }

    enum CreationTimestampPosition {
        None,
        First,
        Later,
    }

    enum CreationElementStatus {
        Applied,
        Service,
        ColumnLength,
        RowSize,
        DuplicatePrimary,
        MultipleInlinePrimary,
        PrimaryNullable,
        KeyLength,
        InvalidKeyColumn,
        TooManyKeys,
        DuplicateAutoIncrement,
        InvisibleColumns,
        NoUserColumns,
        InvalidElement,
    }

    struct CreationElementResult {
        status: CreationElementStatus,
        code: i32,
        slot: usize,
        max_length: i64,
    }

    struct IndexColumnName<'a> {
        text: &'a [u8],
    }

    struct ForeignKeyValidationSource<'a> {
        database: &'a [u8],
        table: &'a [u8],
        hint: &'a [u8],
    }

    enum ForeignKeyValidationStatus {
        Ready,
        EmptyProjection,
        Allocation,
    }

    struct ForeignKeyValidationQuery {
        status: ForeignKeyValidationStatus,
        sql: Vec<u8>,
    }

    enum ForeignKeyValidationSide { Source, Parent, Child }

    struct ForeignKeyValidationObject {
        code: i32,
        found: bool,
        recycled: bool,
        database_id: u64,
    }

    struct ForeignKeyValidationKey {
        found: bool,
        parent_id: u64,
        child_id: u64,
    }

    enum ForeignKeyValidationCatalogStatus { Ready, CatalogError, TableUnavailable, ForeignKeyMissing, DatabaseMissing }

    struct ForeignKeyValidationBinding {
        code: i32,
        status: ForeignKeyValidationCatalogStatus,
    }

    struct ForeignKeyPublicationPreparation {
        code: i32,
        key_count: usize,
    }

    struct ForeignKeyPublicationResult {
        code: i32,
        invalid_key_count: bool,
    }

    enum IndexNameStatus {
        Ok,
        Invalid,
        TooLong,
        Duplicate,
        Exhausted,
    }

    struct IndexNameResult {
        code: i32,
        status: IndexNameStatus,
        name: Vec<u8>,
    }

    struct IndexNameCatalogFact {
        code: i32,
        present: bool,
    }

    enum IndexNameConflict {
        Ok,
        DuplicateTarget,
        MissingOrigin,
        RepeatedDrop,
        VisibilityChanged,
        RepeatedVisibility,
        AlreadyRecorded,
        Capacity,
    }

    struct IndexAlterNameResult {
        code: i32,
        status: IndexNameConflict,
    }

    enum IndexMetadataKind {
        Visibility,
        Parallelism,
        Rename,
    }

    struct IndexMetadataRequest<'a> {
        kind: IndexMetadataKind,
        source: &'a [u8],
        target: &'a [u8],
    }

    enum IndexMetadataStep {
        BeforeRename,
        CheckRebuild,
        Write,
    }

    struct RemovedMockParentKey {
        code: i32,
        parent: u64,
        id: u64,
    }

    enum MockParentUpdate {
        Version,
        DropParent,
        DropColumns,
    }

    struct MockParentNamedColumn<'a> {
        name: &'a [u8],
        id: u64,
    }

    struct MockParentBindingRequest<'a> {
        alter: bool,
        existing: bool,
        has_original: bool,
        staged: &'a [MockParentNamedColumn<'a>],
        original: &'a [MockParentNamedColumn<'a>],
        requested: &'a [IndexColumnName<'a>],
    }

    enum MockParentBindingStatus {
        Bound,
        DuplicateColumn,
        MissingCatalogColumns,
    }

    enum MockParentBindingOperation {
        CreateParent,
        AddColumns,
        Version,
    }

    struct MockParentColumnBinding {
        id: u64,
        insert: bool,
    }

    struct MockParentBindingResult {
        status: MockParentBindingStatus,
        duplicate_slot: usize,
        operation: MockParentBindingOperation,
        columns: Vec<MockParentColumnBinding>,
    }

    struct MockParentDropKey {
        self_reference: bool,
        child_is_dropping: bool,
        child_is_target: bool,
    }

    struct MockParentDropChild {
        code: i32,
        same_database: bool,
    }

    enum MockParentDropRejection {
        Referenced,
        MultipleTables,
        CrossDatabase,
    }

    struct MockParentDropResult {
        code: i32,
        create_parent: bool,
    }

    struct MockParentReplacementColumn {
        code: i32,
        id: u64,
    }

    struct MockParentReplacementColumns {
        code: i32,
        columns: Vec<u64>,
    }

    struct MockParentReplacementIndex {
        code: i32,
        unique: bool,
        id: u64,
        columns: Vec<u64>,
    }


    struct MockParentReplacementResult {
        code: i32,
        missing_key: bool,
    }

    enum PrimaryMutationKind {
        AddPrimary,
        ReplacePrimary,
        DropPrimary,
        DropForReplacement,
        DropInCompound,
    }

    struct BoundPrimaryMutation<'a> {
        kind: PrimaryMutationKind,
        columns: Vec<IndexColumnName<'a>>,
    }

    struct AlterPrimaryFacts {
        code: i32,
        with_primary: bool,
        without_primary: bool,
        heap: bool,
        implicit_partition_key: bool,
        max_columns: usize,
    }

    struct PrimaryKeyCatalogBool {
        code: i32,
        value: bool,
    }

    struct AlterPrimaryMember {
        code: i32,
        exists: bool,
        column_type: PrimaryKeyTypeFacts,
        duplicate: bool,
    }

    enum PrimaryChangeDiagnostic {
        Allowed,
        AlreadyExists,
        MissingPrimary,
        HeapDrop,
        ImplicitPartitionKey,
        CompoundDrop,
        VectorExtraInfo,
        MissingColumn,
        IndexLimit,
        ForeignKey,
        MissingReplacementKey,
    }

    enum PrimaryExecutionAction {
        Add,
        Replace,
        Drop,
        Other,
    }

    enum StoredCheckKind {
        Missing,
        Check,
        NotNull,
        Other,
    }

    struct StoredCheckFact {
        kind: StoredCheckKind,
        column_count: usize,
        original_column_present: bool,
    }

    enum MovedConstraintStatus {
        Allowed,
        ServiceError,
        DuplicateCheck,
        DuplicateForeignKey,
    }

    struct MovedConstraintAdmission {
        status: MovedConstraintStatus,
        code: i32,
        slot: usize,
    }

    enum CatalogConstraintOperation {
        Add,
        Drop,
        ChangeState,
        Other,
    }

    struct CatalogConstraintEntry<'a> {
        name: &'a [u8],
        has_id: bool,
        id: u64,
        primary: bool,
        check_columns: &'a [u64],
    }

    struct CatalogConstraintLookup {
        code: i32,
        exists: bool,
    }

    enum CatalogConstraintStatus {
        Allowed,
        ServiceError,
        Duplicate,
        Missing,
        DropPrimary,
        ChangePrimaryState,
    }

    struct CatalogConstraintAdmission {
        status: CatalogConstraintStatus,
        code: i32,
        slot: usize,
    }

    struct RetainedCheckForDrop {
        found: bool,
        slot: usize,
        column: u64,
    }

    struct CheckRefillPlan {
        code: i32,
        slots: Vec<usize>,
    }

    struct CheckReferenceCount {
        code: i32,
        count: usize,
    }

    struct CheckCatalogColumn {
        code: i32,
        id: u64,
    }

    struct StoredExpressionColumn {
        name: Vec<u8>,
        start: usize,
        end: usize,
        qualified: bool,
    }
    struct CatalogStackBounds { low: usize, high: usize }
    enum StoredExpressionForm { Check, PartitionKeys }
    enum StoredExpressionStatus { Ok, Syntax, StackLimit, InvalidReference }
    struct StoredExpressionText {
        source: Vec<u8>,
        columns: Vec<StoredExpressionColumn>,
        status: StoredExpressionStatus,
        error_start: usize,
        error_end: usize,
    }
    struct RenamedExpression {
        code: i32,
        renamed: bool,
        text: Vec<u8>,
    }
    struct ColumnRenameReference {
        renamed: bool,
        qualified: bool,
    }

    struct CheckRenameStatus {
        code: i32,
        renamed: bool,
    }

    struct CheckExpressionShape {
        user_function: bool,
        subquery: bool,
        aggregate: bool,
        pseudo_column: bool,
        window_function: bool,
        variable: bool,
    }

    enum CheckShapeDiagnostic {
        Allowed,
        UserFunction,
        Subquery,
        Aggregate,
        PseudoColumn,
        WindowFunction,
        Variable,
    }

    enum DdlDeterminismContext {
        Disabled,
        GeneratedColumn,
        FunctionIndex,
        CheckConstraint,
        Invalid,
    }

    enum DdlExpressionFunction {
        Other,
        User,
        System,
    }

    struct DdlExpressionPurity {
        code: i32,
        impure: bool,
    }

    enum DdlDeterminismStatus {
        Allowed,
        ServiceError,
        InvalidExpression,
        Allocation,
        GeneratedColumn,
        FunctionIndex,
        CheckConstraint,
    }

    struct DdlDeterminismResult {
        status: DdlDeterminismStatus,
        code: i32,
    }

    struct GeneratedSourceShape {
        variables: bool,
        subquery: bool,
        aggregate: bool,
        window: bool,
        user_function: bool,
    }

    enum GeneratedSourceDiagnostic {
        None,
        Variables,
        Subquery,
        Aggregate,
        Window,
        UserFunction,
    }

    struct GeneratedSourceResult {
        diagnostic: GeneratedSourceDiagnostic,
        binding: DdlDeterminismResult,
    }

    struct GeneratedDefaultRewrite {
        code: i32,
        allowed: bool,
    }

    enum StoredDefaultStatus {
        Formalized,
        EngineError,
        UnknownRoutine,
        ColumnReference,
    }

    struct StoredDefaultResult {
        status: StoredDefaultStatus,
        code: i32,
        slot: usize,
    }

    enum StoredDefaultCast {
        Scalar,
        EnumOrSet,
    }

    enum LiteralDefaultTarget {
        EnumOrSet,
        DateTime,
        MySqlDateTime,
        Time,
        DecimalInt,
        Number,
        SizedReal,
        Other,
    }

    struct LiteralDefaultFacts {
        target: LiteralDefaultTarget,
        null: bool,
        same_type: bool,
        string_collation_mismatch: bool,
        current_timestamp: bool,
    }

    enum LiteralDefaultConversion {
        Skip,
        EnumOrSet,
        KeepCurrentTimestamp,
        RejectCurrentTimestamp,
        DecimalInt,
        Number,
        CheckRealAccuracy,
        Scalar,
    }

    enum CheckDefinitionEnforcement {
        Enforced,
        NotEnforced,
    }

    struct BoundCheckFlags {
        generated_name: bool,
        enforcement: CheckDefinitionEnforcement,
    }

    struct CheckDefinitionExpression {
        code: i32,
        present: bool,
    }

    struct CheckDefinitionResult {
        code: i32,
        missing_expression: bool,
    }

    struct ConstraintRollbackFlag {
        modified: bool,
        value: bool,
    }

    struct ConstraintRollbackState {
        enabled: ConstraintRollbackFlag,
        relied: ConstraintRollbackFlag,
        validated: ConstraintRollbackFlag,
    }

    struct CheckRollbackRefresh {
        code: i32,
        present: bool,
        state: ConstraintRollbackState,
    }

    struct ForeignKeyRollbackRefresh {
        code: i32,
        present: bool,
    }

    struct CheckValidationRow {
        code: i32,
        found: bool,
    }

    enum ConstraintDiagnosticTask { CheckOrNotNull, ForeignKey, Other }

    enum ConstraintDiagnosticOutcome { Success, CheckViolation, NotNullViolation, OrphanedChild, EngineError }

    enum ConstraintDiagnosticMessage { Success, CheckName, ForeignKeyName, EngineError }

    enum ConstraintDiagnosticStatus { Reported, NotInitialized, SqlProxyUnavailable, WriteFailed }

    struct ConstraintDiagnosticResult {
        status: ConstraintDiagnosticStatus,
        code: i32,
    }

    enum ConstraintValidationRequest { Check, NotNull, ForeignKey, None }
    enum ConstraintLifecycleStage { Wait, Validate, Publish, Failed, Succeeded, Unknown }

    struct ConstraintLifecycleCodes {
        not_initialized: i32,
        no_schema_service: i32,
        service_stopped: i32,
        missing_source: i32,
        unknown_stage: i32,
    }

    struct ConstraintSourceTable {
        code: i32,
        exists: bool,
    }

    enum ConstraintValidationTransition { Publish, NotInitialized, NoSnapshot, Failed }

    struct ConstraintValidationReply {
        pending: bool,
        code: i32,
    }

    struct ConstraintValidationTiming {
        sent_at: i64,
        timeout: i64,
        now: i64,
    }

    enum ConstraintLockTarget { Table, Peer }

    struct ConstraintLockTable {
        code: i32,
        partitions: i64,
    }

    struct ConstraintLockDependency {
        is_table: bool,
        id: u64,
    }

    enum ConstraintSnapshotAction { Hold, Release }
    enum ConstraintTerminalStage { Failed, Succeeded, Cleanup }
    enum ConstraintSnapshotStatus { Done, NotInitialized, InvalidArgument, Engine }

    struct ConstraintSnapshotCodes {
        table_missing: i32,
        schema_not_ready: i32,
    }

    struct ConstraintSnapshotResult {
        code: i32,
        status: ConstraintSnapshotStatus,
    }

    struct ConstraintSnapshotTable {
        code: i32,
        found: bool,
        has_lob_metadata: bool,
        lob_metadata: u64,
        has_lob_pieces: bool,
        lob_pieces: u64,
    }

    struct ConstraintSnapshotVersion {
        code: i32,
        version: i64,
    }

    enum CheckValidationStatus {
        Valid,
        EngineError,
        MissingPredicate,
        TableNotEmpty,
        CheckViolated,
        InvalidNull,
    }

    struct CheckValidationResult {
        code: i32,
        status: CheckValidationStatus,
    }

    enum CheckPublicationOperation { Add, ChangeState, Other }
    enum CheckPublicationStatus { Ready, Engine, Named, InvalidConstraint, HiddenTableMissing, ConstraintMissing }

    struct CheckPublicationResult {
        code: i32,
        status: CheckPublicationStatus,
    }

    struct CheckPublicationPreparation {
        code: i32,
        count: usize,
    }

    struct CheckPublicationConstraint {
        present: bool,
        id: u64,
        not_null: bool,
        validated: bool,
        changes_validation: bool,
    }

    struct CheckPublicationColumn {
        present: bool,
        id: u64,
    }

    struct CheckPublicationObject {
        code: i32,
        present: bool,
    }

    struct CheckPublicationNullability {
        code: i32,
        nullable: bool,
    }

    struct CheckExpressionReference {
        system_function: bool,
        qualified: bool,
        matches_declared_column: bool,
    }

    struct CheckExpressionColumn {
        available: bool,
        id: u64,
        hidden: bool,
        auto_increment: bool,
    }

    struct CheckExpressionType {
        code: i32,
        integer_literal: bool,
        boolean_operator: bool,
        system_function: bool,
        tinyint_result: bool,
    }

    struct CheckFunctionPurity {
        code: i32,
        impure: bool,
    }

    enum CheckExpressionDiagnostic {
        ImpureFunction,
        QualifiedColumn,
        MissingColumn,
        OtherColumn,
        AutoIncrement,
        NonBoolean,
    }

    struct SkipIndexColumnFacts {
        available: bool,
        indexed: bool,
        virtual_generated: bool,
        forbidden: bool,
        sum: bool,
        sum_supported: bool,
    }

    struct SkipIndexSize {
        code: i32,
        bytes: u64,
    }

    enum SkipIndexDiagnostic {
        None,
        MissingColumn,
        VirtualColumn,
        InvalidType,
        SizeLimit,
    }

    struct SkipIndexCheck {
        code: i32,
        diagnostic: SkipIndexDiagnostic,
    }

    struct PrimaryRoutingColumn {
        available: bool,
        modify: bool,
        declares_primary_key: bool,
    }

    enum PrimaryApplicationPlan {
        Drop,
        Set,
        SetDuringRedefinition,
        InvalidMembers,
        TooManyMembers,
    }

    struct PrimaryExecutionFacts {
        changed_with_primary: bool,
        changed_without_primary: bool,
        original_without_primary: bool,
        original_implicit_partition_key: bool,
        indexes: i64,
        index_limit: i64,
        auxiliary_tables: i64,
        auxiliary_limit: i64,
        foreign_keys: usize,
    }

    struct PrimaryForeignKeyFact {
        references_table: bool,
        child_columns: usize,
    }

    struct PrimaryExecutionCheck {
        code: i32,
        diagnostic: PrimaryChangeDiagnostic,
    }

    enum PartitionFamily {
        Hash,
        Key,
        Range,
        RangeColumns,
        List,
        ListColumns,
        Other,
    }

    enum PartitionColumnType {
        Missing,
        Signed,
        Unsigned,
        Year,
        Bit,
        String,
        HexString,
        DateTime,
        DateOrTime,
        Timestamp,
        Approximate,
        Number,
        UnsignedNumber,
        Decimal,
        MediumText,
        Text,
        Json,
        Collection,
        Other,
    }

    enum PartitionValueClass {
        Signed,
        Unsigned,
        Approximate,
        Number,
        Decimal,
        String,
        Null,
        Other,
    }

    struct PartitionValueTypeFacts {
        key: PartitionColumnType,
        value_class: PartitionValueClass,
        calendar_or_time: bool,
        same_type: bool,
        constant: bool,
    }

    enum PartitionValueTypeAction {
        Accept,
        CastUnsigned,
        IntegerRequired,
        UnsupportedKey,
        WrongValue,
        Unexpected,
    }

    struct ImplicitKeyColumnFact {
        present: bool,
        original_rowkey: bool,
        hidden: bool,
    }

    enum ImplicitKeyStatus {
        Bound,
        MissingSchemaColumn,
        NoPrimaryKey,
    }

    struct ImplicitKeyPlan {
        status: ImplicitKeyStatus,
        slots: Vec<usize>,
    }

    enum ListBoundStatus {
        Valid,
        Unexpected,
        IncompatibleTypes,
        Duplicate,
        DefaultNotLast,
        AppendAfterDefault,
        Storage,
    }

    enum ListGroupRelation {
        Distinct,
        Match,
        Unexpected,
        IncompatibleTypes,
    }

    struct ListExistingRow {
        width: usize,
        starts_with_maximum: bool,
    }

    struct ListAppendResult {
        status: ListBoundStatus,
        storage_code: i32,
    }

    enum RangeBoundMode {
        NewLayout,
        Append,
    }

    struct RangeBoundColumn {
        comparable: bool,
        previous_maximum: bool,
        current_maximum: bool,
    }

    enum RangeBoundStatus {
        Valid,
        WidthMismatch,
        IncompatibleTypes,
        NotIncreasing,
    }

    enum PartitionExpressionClass {
        Operator,
        Builtin,
        Case,
        Aggregate,
        FullText,
        Query,
        Set,
        Alias,
    }

    struct PartitionExpressionFacts<'a> {
        kind: PartitionExpressionClass,
        name: &'a [u8],
        implicit_cast: bool,
        check_operands: bool,
        columns: bool,
        integer_result: bool,
    }

    enum PartitionExpressionCheck {
        Accept,
        Disallowed,
        IntegerRequired,
        Unexpected,
        NoTimestamp,
        DateOrDateTime,
        TimeOrDateTime,
        Timestamp,
        NonCalendar,
        Extract,
    }

    enum PartitionOperand {
        Date,
        DateTime,
        Time,
        Timestamp,
        Other,
    }

    struct PartitionResolvedExpressionFacts {
        references: usize,
        has_subquery: bool,
        has_udf: bool,
        has_in_list: bool,
        has_fulltext: bool,
    }
    struct GeneratedReferenceFacts {
        system_function: bool,
        qualified: bool,
    }
    enum GeneratedReferenceLookup { Table, Resolved }
    struct GeneratedDependencyFacts {
        found: bool,
        hidden: bool,
        generated: bool,
        auto_increment: bool,
        has_column_group: bool,
    }
    enum GeneratedReferenceStatus {
        Bound, InvalidReference, QualifiedColumn, MissingColumn, GeneratedDependency, AutoIncrementDependency,
    }
    struct GeneratedReferenceResult {
        code: i32,
        status: GeneratedReferenceStatus,
        reference: usize,
    }
    struct ResolvedGeneratedReference {
        user_function: bool,
        database_qualified: bool,
        table_qualifier_matches: bool,
    }
    struct ResolvedGeneratedColumn {
        found: bool,
        generated: bool,
    }
    struct ResolvedGeneratedPrecision {
        decimal: bool,
        precision: i32,
    }
    enum ResolvedGeneratedStatus {
        Bound,
        ServiceError,
        UserFunction,
        DatabaseQualifier,
        TableQualifier,
        MissingColumn,
        GeneratedColumn,
        DisallowedGeneratedFunction,
        DisallowedIndexedFunction,
    }
    struct ResolvedGeneratedResult {
        status: ResolvedGeneratedStatus,
        code: i32,
        slot: usize,
    }
    enum GeneratedPurity { Unchecked, GeneratedColumn, FunctionalIndex }
    struct GeneratedFinalizationFacts {
        generated: bool,
        collection: bool,
        infer_type: bool,
        purity: GeneratedPurity,
    }
    struct GeneratedPurityResult { code: i32, pure: bool }
    enum GeneratedFinalizationStatus { Finished, DisallowedGeneratedFunction, DisallowedIndexedFunction }
    struct GeneratedFinalizationResult { code: i32, status: GeneratedFinalizationStatus }
    enum GeneratedResultType { KeepDeclared, Expression, EmptyVarchar }
    enum PartitionKeyBindingMode { Key, Expression, Other }
    struct PartitionKeyReferenceFacts {
        system_function: bool,
        pl_reference: bool,
        qualified: bool,
        column_reference: bool,
    }
    enum PartitionKeyBindingStatus {
        Bound,
        Subquery,
        Constant,
        Udf,
        Fulltext,
        PlReference,
        QualifiedColumn,
        MissingColumn,
        DuplicateColumn,
        Unexpected,
    }
    struct PartitionKeyBindingResult {
        code: i32,
        status: PartitionKeyBindingStatus,
        reference: usize,
    }
    struct AlterKeyFlag { code: i32, value: bool }
    struct AlterKeyTableSource { index: bool, slot: usize }
    enum AlterKeyLevel { Partition, Subpartition }
    enum AlterKeyAdmissionStatus { Allowed, GlobalIndexTypeChange }
    struct AlterKeyAdmissionResult { code: i32, status: AlterKeyAdmissionStatus }
    enum AlterKeyNodeKind { MatchingColumn, OtherColumn, Branch }
    struct AlterKeyNodeFacts { kind: AlterKeyNodeKind, children: usize }
    enum PartitionKeyWrapper { Hash, Key, Other }
    struct PartitionKeyShape { wrapper: PartitionKeyWrapper, arguments: i64 }
    struct PartitionKeyTarget { argument: bool, slot: usize }
    enum PartitionKeyColumnKind { Missing, Expression, Column }
    struct PartitionKeyColumnFacts {
        kind: PartitionKeyColumnKind,
        ty: PartitionColumnType,
        logical_string: bool,
    }
    enum PartitionKeyValidationStage { Create, Rebound }
    enum PartitionKeyValidationStatus { Valid, InvalidShape, UnsupportedExpression, UnsupportedColumn }
    struct PartitionKeyValidationResult {
        code: i32,
        status: PartitionKeyValidationStatus,
        target: PartitionKeyTarget,
    }
    struct PartitionScalarReferenceFacts {
        system_function: bool,
        has_table: bool,
        has_column: bool,
        has_access: bool,
    }
    enum PartitionScalarStatus {
        Bound,
        Subquery,
        UnknownTable,
        UnknownColumn,
        UnknownFunction,
        Udf,
        Fulltext,
        Unexpected,
    }
    struct PartitionScalarResult {
        code: i32,
        status: PartitionScalarStatus,
        reference: usize,
    }
    enum PartitionElementTarget { Parent, ParentWithTemplate, Template, IndividualChild }

    enum DefaultPartitionElementKind { Hash, RangeMax, ListDefault }
    enum DefaultPartitionElementStatus { Generated, InvalidMode, InvalidIndex, NameTooLong }
    struct DefaultPartitionElementResult { code: i32, status: DefaultPartitionElementStatus }

    enum BoundPartitionFunction { Hash, Key, ImplicitKey, Range, RangeColumns, List, ListColumns }
    enum PartitionFunctionStatus { Bound, InvalidFamily, MissingContext }
    struct PartitionFunctionResult {
        code: i32,
        status: PartitionFunctionStatus,
        kind: BoundPartitionFunction,
    }
    enum StoredPartitionFunctionKind { Hash, ExplicitKey, Other }
    struct StoredPartitionFunctionSource { text: Vec<u8>, allocation_failed: bool }

    struct PartitionNameInput<'a> {
        text: &'a [u8],
    }

    enum PartitionRemovalStatus {
        Valid,
        Unpartitioned,
        NotComposite,
        HashPartition,
        HashSubpartition,
        MissingNames,
        Duplicate,
    }
    struct PartitionRemovalResult {
        status: PartitionRemovalStatus,
        duplicate: usize,
    }

    enum CatalogRemovalOperation {
        Drop,
        Truncate,
        DropSubpartition,
        TruncateSubpartition,
    }
    struct CatalogRemovalFacts {
        partitioned: bool,
        composite: bool,
        parent_range_or_list: bool,
        child_range_or_list: bool,
        foreign_key_count: usize,
        has_requested_partitions: bool,
        requested_count: i64,
        existing_count: i64,
    }
    struct CatalogRemovalForeignKey {
        parent: bool,
        child: bool,
    }
    struct CatalogRemovalName<'a> {
        code: i32,
        name: &'a [u8],
    }
    enum CatalogRemovalStatus {
        Valid,
        MissingRequest,
        NotPartitioned,
        RequiresRangeOrList,
        ForeignKey,
        LastPartition,
        UnknownPartition,
    }
    struct CatalogRemovalResult {
        code: i32,
        status: CatalogRemovalStatus,
    }
    enum CatalogAppendFamily { Range, List, Unsupported }
    struct CatalogAppendFacts {
        partitioned: bool,
        composite: bool,
        family: CatalogAppendFamily,
        has_existing: bool,
        has_proposed: bool,
        existing_count: i64,
        proposed_count: i64,
        total: i64,
        limit: i64,
    }
    struct CatalogAppendParent<'a> {
        code: i32,
        name: &'a [u8],
        child_count: i64,
        has_children: bool,
    }
    struct CatalogAppendGroup {
        subpartition: bool,
        existing: i64,
        proposed: i64,
    }
    struct CatalogAppendRangeResult { code: i32, increasing: bool }
    enum CatalogAppendStatus {
        Valid, InvalidLayout, NotPartitioned, RequiresRangeOrList, Limit,
        DuplicateParent, DuplicateChild, UnknownParent, RangeOrder,
    }
    struct CatalogAppendResult {
        code: i32,
        status: CatalogAppendStatus,
        name: Vec<u8>,
    }
    struct CatalogAppendIndex { code: i32, index: i64 }
    struct CatalogAppendExistingParent { code: i32, id: i64, max_child_index: i64 }
    struct CatalogAppendAssignment { parent: i64, children: Vec<i64> }
    struct CatalogAppendIndexPlan {
        code: i32,
        status: CatalogAppendStatus,
        assignments: Vec<CatalogAppendAssignment>,
    }
    enum IdentifierPartitionLevel { Table, Partition, Subpartition, Invalid }
    struct IdentifierFacts {
        level: IdentifierPartitionLevel,
        inner: bool,
        system: bool,
        virtual_or_view: bool,
        parents: i64,
        configured_parents: i64,
    }
    enum IdentifierRoute { Skip, SchemaId, Table, Parents, Children, ParentsThenChildren, Invalid }
    enum IdentifierStatus { Valid, InvalidLayout, InvalidCount }
    struct IdentifierPlan {
        status: IdentifierStatus,
        route: IdentifierRoute,
        count: i64,
    }
    enum IdentifierTarget { SchemaId, Table, Parent, Child }
    struct IdentifierChildren { code: i32, count: i64, has_array: bool, parent_id: i64 }
    struct IdentifierApplyResult { code: i32, status: IdentifierStatus }
    struct CatalogPartitionRoutingResult {
        check: CatalogRemovalResult,
        slots: Vec<i64>,
    }
    struct LocalIndexPartitionContext {
        auxiliary: bool,
        table_ids_match: bool,
        partitioned: bool,
        composite: bool,
        has_parts: bool,
        parents: usize,
    }
    struct LocalIndexPartitionPair {
        code: i32,
        child_layout_matches: bool,
        hash: bool,
        hash_index_matches: bool,
    }
    struct LocalIndexPartitionEquality {
        code: i32,
        matched: bool,
    }
    enum LocalIndexPartitionComparison {
        Equal,
        Different,
        CompareValues,
    }
    enum LocalIndexPartitionStatus {
        Mapped,
        InvalidArgument,
        MissingParts,
        Incompatible,
    }
    struct LocalIndexPartitionResult {
        code: i32,
        status: LocalIndexPartitionStatus,
    }

    struct CatalogSubpartitionParent {
        code: i32,
        id: i64,
        visible_children: usize,
        configured_children: i64,
    }
    struct CatalogSubpartitionRoute {
        parent: usize,
        child: usize,
        group: usize,
    }
    enum SubpartitionRoutingStatus {
        Routed,
        Unknown,
        LastChild,
        OtherParent,
    }
    struct SubpartitionRoutingResult {
        code: i32,
        status: SubpartitionRoutingStatus,
        routes: Vec<CatalogSubpartitionRoute>,
    }

    unsafe extern "C++" {
        include!("share/schema/legacy_ddl_services.h");

        #[namespace = "oceanbase::sql"]
        type ObSQLSessionInfo;


        type DdlWaitAdapter;

        type IndexResolverNames;
        type IndexCatalogNames;
        type IndexMetadataWriter;
        type MockParentRemovalWriter;
        type MockParentDropWriter;
        type MockParentReplacementWriter;

        type OrdinaryIndexKeyWriter;
        type IndexKeyStorageWriter;
        type IndexTableColumnWriter;
        type IndexShadowWriter;

        type GlobalIndexSchemaWriter;

        type AlterIndexObserverAdapter;

        type ForeignKeyColumnReader;
        type StoredForeignKeyCatalog;
        type SchemaChangeCatalog;
        type SchemaDependencyCatalog;
        type ActiveDdlDatabaseCatalog;
        type ForeignKeyDropReader;
        type ForeignKeyProjectionCatalog;
        type ForeignKeyNameCatalog;
        type ForeignKeyBindingCatalog;
        type ForeignKeyIndexCatalog;
        type ForeignKeyActionCatalog;

        type AlterPrimaryKeyWriter;
        type IndexKeyCatalog;
        type PrimaryKeyExecutionCatalog;
        type MovedConstraintCatalog;
        type CreatedConstraintCatalog;
        type CopiedConstraintCatalog;
        type AlterConstraintCatalog;
        type CheckRefillCatalog;
        type CheckRefillWriter;
        type ColumnRenameCatalog;
        type CheckRenameWriter;
        #[namespace = "oceanbase::sql"]
        type ObRawExpr;
        type GeneratedOperatorTreeReader;
        unsafe fn read_generated_operator_child(expr: *mut ObRawExpr, slot: usize) -> *mut ObRawExpr;
        unsafe fn read_generated_operator_policy(expr: *mut ObRawExpr) -> GeneratedPurityResult;
        type CheckExpressionBinder;
        type CheckDefinitionInstaller;
        type CheckRollbackWriter;
        type CheckValidationReader;
        type CheckValidationPublisher;
        type ConstraintDiagnosticWriter;
        type ConstraintLifecycle;
        type ConstraintValidationProgress;
        type ConstraintLockRelease;
        type ConstraintTerminal;
        type ConstraintSnapshot;
        type ConstraintSnapshotWait;
        type ForeignKeyValidationCatalog;
        type ForeignKeyValidationPublisher;
        type ForeignKeyValidationRollback;
        type SkipIndexColumns;
        type PartitionRemovalCatalog;
        type PartitionSchemaFormatCatalog;

        type PartitionScalarBinder;
        type GeneratedReferenceBinder;
        type ResolvedGeneratedExpression;
        type GeneratedSourceBinder;
        type StoredDefaultExpressionBinder;
        type StoredDefaultEvaluator;
        type GeneratedExpressionFinalizer;
        type PartitionKeyReferenceBinder;
        type AlterPartitionKeyCatalog;
        type AlterPartitionKeyExpression;
        type PartitionKeyValidator;
        type DefaultPartitionElementWriter;

        type PartitionFunctionBinder;

        type ExchangePartitionCatalog;
        type ExchangeTabletCatalog;
        type ExchangeCompatibilityCatalog;
        type ExchangeAuxiliaryCatalog;
        type ExchangeAuxiliaryScan;
        type ExchangeGlobalIndexWriter;
        type ExchangeAuxiliaryTabletCatalog;
        type ExchangeMetadataWriter;
        unsafe fn read_exchange_auxiliary_name<'a>(
            catalog: &'a ExchangeAuxiliaryCatalog, incoming: bool, slot: usize,
        ) -> ExchangeAuxiliaryName<'a>;
        type PartitionAppendCatalog;
        type PartitionIdentifierSchema;
        type PartitionIdentifierWriter;
        type LocalIndexPartitionCatalog;
        type SubpartitionRemovalCatalog;

        type CreateTableCompileAdapter;



        type CreateTableElementWriter;

        type CreateTableProjectionWriter;

        type CreationIndexPreparation;
        type CreationIndexMaterialization;
        type ImplicitPartitionKeyReader;
        type PartitionKeyCoverageReader;
        type HeapIndexCoverageReader;
        type ColumnTypeReader;
        type ColumnOrderReader;
        type AlterColumnRouteReader;
        type AddColumnTaskReader;
        type ColumnTaskPreflightReader;
        type ColumnPromotionReader;
        type AlterIndexTaskReader;
        type ConstraintTaskReader;
        type OnlineAlterValidation;
        type OnlineAlterTransaction;
        type OnlineIndexTaskCatalog;
        type OnlineIndexWriter;
        type IndexDropForeignKeys;
        type AlterNotNullDeferral;
        type OfflineAlterTransaction;
        type AlterTableTaskReader;
        type AlterDependencyReader;
        type AlterColumnReader;
        type IndexPartitionKeyReader;
        type ListRowComparison;
        type ListAppendComparison;
        type RangeBoundPair;
        type PartitionNameAdapter;

    }

    struct SqlTextMode {
        ansi_quotes: bool,
        no_backslash_escapes: bool,
        pipes_as_concat: bool,
        high_not_precedence: bool,
        real_as_float: bool,
    }
    extern "Rust" {
        fn bind_global_index_schema(ctx: Pin<&mut GlobalIndexSchemaWriter>) -> i32;
        fn materialize_ordinary_index_keys(ctx: Pin<&mut OrdinaryIndexKeyWriter>, count: usize) -> i32;
        fn materialize_index_key_storage(ctx: Pin<&mut IndexKeyStorageWriter>, facts: IndexKeyStorageFacts) -> i32;
        fn choose_index_column_route(facts: IndexColumnRouteFacts) -> IndexColumnRoute;
        fn assemble_ordinary_index_columns(
            ctx: Pin<&mut IndexTableColumnWriter>, layout: OrdinaryIndexColumnLayout,
        ) -> i32;
        fn choose_index_column_write(present: bool, registered: bool, key: bool, storing: bool) -> IndexColumnWriteAction;
        fn choose_index_column_default_cleanup(facts: IndexGeneratedColumnFacts) -> IndexColumnDefaultCleanup;
        fn plan_physical_index_column_write(facts: IndexColumnWriteFacts) -> IndexColumnWritePlan;
        fn assemble_unique_index_shadow_keys(ctx: Pin<&mut IndexShadowWriter>, facts: IndexShadowLayout) -> i32;
        fn assemble_heap_index_partition_keys(ctx: Pin<&mut IndexShadowWriter>, facts: IndexShadowLayout) -> i32;
        fn validate_ordinary_index_expression(facts: OrdinaryIndexExpression) -> OrdinaryIndexExpressionStatus;

        fn wait_alter_index(
            ctx: Pin<&mut AlterIndexObserverAdapter>,
            has_index: bool,
            if_not_exists: bool,
            can_drop_unfinished_index: bool,
        ) -> IndexBuildResult;

        fn wait_ddl_task(
            ctx: Pin<&mut DdlWaitAdapter>,
            task_id: i64,
            mode: TaskWaitMode,
            retry_at_executor: bool,
        ) -> TaskWaitResult;

        fn effective_ddl_parallelism(hint: u64, table: u64, session: &ObSQLSessionInfo) -> DdlParallelismDegree;
        fn bind_alter_index_layout(declared: IndexForm, effective: IndexForm, global: bool,
            table_partitioned: bool) -> IndexStorageBinding;

        fn bind_spatial_index_column(declared: IndexForm, effective: IndexForm,
            column: SpatialIndexColumn) -> SpatialIndexBinding;
        fn validate_functional_index_key(declared: IndexForm, column_reference: bool,
            inline_index: bool, geometry: bool, collection: bool) -> IndexDomainDiagnostic;
        fn bind_vector_index_column(declared: IndexForm, valid: bool, generated: bool,
            collection: bool, text: bool) -> VectorIndexBinding;
        fn validate_vector_index_options(dense_dimension: bool, dimension: i64, max_dimension: i64,
            has_parameters: bool) -> IndexDomainDiagnostic;
        fn validate_fulltext_index_column(declared: IndexForm, valid: bool, text: bool)
            -> IndexDomainDiagnostic;
        fn bind_index_key_expression(expression: &[u8], max_bytes: usize, form: IndexForm,
            explicit_direction: bool) -> IndexKeyExpression;
        fn validate_index_name(name: &[u8], max_chars: usize, max_bytes: usize) -> IndexNameStatus;
        fn validate_inline_index_name(names: &IndexResolverNames, name: &[u8]) -> IndexNameStatus;
        fn select_resolver_index_name(
            names: &IndexResolverNames, first_column: &[u8], functional: bool, suffix_capacity: usize,
        ) -> IndexNameResult;
        fn select_catalog_index_name(
            names: &IndexCatalogNames, history: &IndexNameHistory,
            first_column: &[u8], suffix_capacity: usize,
        ) -> IndexNameResult;
        type IndexNameHistory;
        fn new_index_name_history(capacity: usize) -> Box<IndexNameHistory>;
        fn check_index_add_name(
            names: &IndexCatalogNames, history: &IndexNameHistory, name: &[u8],
        ) -> IndexAlterNameResult;
        fn prepare_index_drop_name(history: &mut IndexNameHistory, name: &[u8]) -> IndexAlterNameResult;
        fn change_index_metadata(
            names: &IndexCatalogNames, history: &mut IndexNameHistory, writer: Pin<&mut IndexMetadataWriter>,
            request: &IndexMetadataRequest<'_>,
        ) -> IndexAlterNameResult;
        fn remove_mock_parent_keys(writer: Pin<&mut MockParentRemovalWriter>, count: usize) -> i32;
        fn bind_mock_parent_columns(request: &MockParentBindingRequest<'_>) -> MockParentBindingResult;
        fn prepare_mock_parent_for_drop(
            writer: Pin<&mut MockParentDropWriter>, count: usize, is_child: bool,
            foreign_key_checks: bool, multiple_tables: bool,
        ) -> MockParentDropResult;
        fn bind_mock_parent_replacement(
            writer: Pin<&mut MockParentReplacementWriter>, key_count: usize, index_count: usize,
        ) -> MockParentReplacementResult;
        fn validate_foreign_key_column_types(
            reader: Pin<&mut ForeignKeyColumnReader>, child_count: usize, parent_count: usize,
            max_columns: usize, same_table: bool,
        ) -> ForeignKeyColumnDiagnostic;
        fn admit_foreign_key_catalog(
            catalog: Pin<&mut StoredForeignKeyCatalog>, request: &ForeignKeyCatalogRequest,
        ) -> ForeignKeyCatalogResult;
        fn select_foreign_key_to_drop(
            reader: &ForeignKeyDropReader, table: u64, requested: &[u8], key_count: usize,
        ) -> ForeignKeyDropSelection;
        fn admit_foreign_key_column_drop(
            reader: &ForeignKeyDropReader, table: u64, column_count: usize, key_count: usize, action_count: usize,
        ) -> ForeignKeyDropColumnResult;
        fn project_foreign_key_columns(
            catalog: Pin<&mut ForeignKeyProjectionCatalog>, child_count: usize,
            parent_count: usize, mock: bool, first: ForeignKeyProjectionSide,
        ) -> ForeignKeyProjectionResult;
        fn bind_foreign_key_name(
            catalog: Pin<&mut ForeignKeyNameCatalog>, has_name: bool,
            name: &[u8], table: &[u8], stem_limit: usize,
        ) -> ForeignKeyNameResult;
        fn bind_foreign_key_parent(
            catalog: Pin<&mut ForeignKeyBindingCatalog>, same_database: bool, same_table_name: bool, mock: bool,
        ) -> ForeignKeyParentResult;
        fn bind_foreign_key_reference_index(
            catalog: Pin<&mut ForeignKeyIndexCatalog>, mode: ForeignKeyIndexBinding,
            referenced: &[IndexColumnName<'_>],
        ) -> ForeignKeyReferencePlan;
        fn foreign_key_columns_match_key(
            referenced: &[IndexColumnName<'_>], columns: &[IndexColumnName<'_>],
        ) -> bool;
        fn validate_self_foreign_key_columns(
            child: &[IndexColumnName<'_>], parent: &[IndexColumnName<'_>],
        ) -> SelfForeignKeyDiagnostic;
        fn validate_foreign_key_set_null(
            catalog: &ForeignKeyActionCatalog, child_count: usize, on_delete: bool, on_update: bool,
        ) -> ForeignKeySetNullResult;
        fn record_index_add_name(history: &mut IndexNameHistory, name: &[u8]) -> IndexAlterNameResult;
        fn find_duplicate_auxiliary_index_name(names: &[IndexColumnName<'_>]) -> usize;
        fn index_prefix_column(
            length: i32, column_length: i32, string_class: bool, text_class: bool, generated: bool,
        ) -> IndexKeyDiagnostic;

        fn prepare_creation_inline_index(
            writer: Pin<&mut CreationIndexPreparation>, declared: bool, local_partition: bool,
        ) -> InlineIndexPreparationResult;
        fn materialize_creation_inline_index(writer: Pin<&mut CreationIndexMaterialization>, partitioned: bool) -> i32;
        fn inline_index_width(input: InlineIndexWidth) -> InlineIndexWidthResult;
        fn validate_index_key_catalog(
            catalog: &IndexKeyCatalog, columns: usize, byte_limit: i64,
            fulltext_bytes: i64, hybrid_vector: bool,
        ) -> IndexKeyResult;

        fn implicit_timestamp_default(facts: TimestampDefaultFacts) -> ImplicitTimestampDefault;

        fn enum_set_display_length(is_set: bool, character_counts: &[i32], separator_length: i32) -> i32;
        fn validate_enum_set_members(
            members: &[EnumSetMemberFact<'_>],
            is_set: bool,
            separator_length: i32,
            collation: i32,
            strict: bool,
        ) -> EnumSetValidation;

        fn validate_creation_projection_names(
            names: &[CreationProjectionName<'_>],
            max_length: usize,
        ) -> CreationProjectionNameCheck;
        fn apply_creation_projections(writer: Pin<&mut CreateTableProjectionWriter>, count: usize) -> i32;
        fn bind_alteration_primary_key(
            writer: Pin<&mut AlterPrimaryKeyWriter>, mutation: &BoundPrimaryMutation<'_>,
        ) -> i32;
        fn validate_primary_key_execution(
            action: PrimaryExecutionAction, facts: PrimaryExecutionFacts,
            catalog: &PrimaryKeyExecutionCatalog,
        ) -> PrimaryExecutionCheck;
        fn check_table_skip_indexes(
            columns: &SkipIndexColumns, column_count: usize, limit: u64,
        ) -> SkipIndexCheck;
        fn check_expression_shape(shape: CheckExpressionShape) -> CheckShapeDiagnostic;
        fn check_ddl_expression_determinism(
            root: &ObRawExpr, context: DdlDeterminismContext,
        ) -> DdlDeterminismResult;
        fn check_generated_expression_operators(
            reader: Pin<&mut GeneratedOperatorTreeReader>,
        ) -> DdlDeterminismResult;
        fn bind_check_expression(binder: Pin<&mut CheckExpressionBinder>, count: usize, column_level: bool) -> i32;
        fn install_check_definition(
            installer: Pin<&mut CheckDefinitionInstaller>, name: &[u8], generated: bool, enforced: bool,
        ) -> CheckDefinitionResult;
        fn execute_check_rollback(writer: Pin<&mut CheckRollbackWriter>, added: bool, hidden_table: bool) -> i32;
        fn validate_check_scan(
            reader: Pin<&mut CheckValidationReader>, predicate: &[u8],
            empty_table: bool, check: bool, alter_state: bool,
        ) -> CheckValidationResult;
        fn publish_check_validation(
            publisher: Pin<&mut CheckValidationPublisher>, operation: CheckPublicationOperation,
            target_id: u64, hidden_table: bool,
        ) -> CheckPublicationResult;
        fn report_constraint_diagnostic(
            writer: Pin<&mut ConstraintDiagnosticWriter>, task: ConstraintDiagnosticTask,
            outcome: ConstraintDiagnosticOutcome, initialized: bool, sql_proxy_available: bool,
        ) -> ConstraintDiagnosticResult;
        fn advance_constraint_lifecycle(
            task: Pin<&mut ConstraintLifecycle>, initialized: bool, codes: &ConstraintLifecycleCodes,
        ) -> i32;
        fn advance_constraint_validation(
            progress: Pin<&mut ConstraintValidationProgress>, request: ConstraintValidationRequest,
            initialized: bool, snapshot_version: i64,
        ) -> i32;
        fn release_constraint_locks(
            release: Pin<&mut ConstraintLockRelease>, table_id: u64, foreign_key: bool, table_missing_code: i32,
        ) -> i32;
        fn finish_constraint_task(
            task: Pin<&mut ConstraintTerminal>, stage: ConstraintTerminalStage,
            ready: i32, snapshot_version: i64, unexpected_stage: i32,
        ) -> i32;
        fn execute_constraint_snapshot(
            snapshot: Pin<&mut ConstraintSnapshot>, action: ConstraintSnapshotAction,
            table_id: u64, version: i64, initialized: bool, service_available: bool,
            codes: &ConstraintSnapshotCodes,
        ) -> ConstraintSnapshotResult;
        fn wait_for_constraint_snapshot(
            wait: Pin<&mut ConstraintSnapshotWait>, initialized: bool, version: i64,
            not_initialized: i32, discarded: i32,
        ) -> i32;
        fn build_foreign_key_validation_query(
            child: &ForeignKeyValidationSource<'_>, child_columns: &[IndexColumnName<'_>],
            parent: &ForeignKeyValidationSource<'_>, parent_columns: &[IndexColumnName<'_>],
        ) -> ForeignKeyValidationQuery;
        fn bind_foreign_key_validation_catalog(
            catalog: Pin<&mut ForeignKeyValidationCatalog>, source_id: u64, foreign_key_id: i64,
        ) -> ForeignKeyValidationBinding;
        fn publish_foreign_key_validation(
            publisher: Pin<&mut ForeignKeyValidationPublisher>, hidden_table: bool,
        ) -> ForeignKeyPublicationResult;
        fn prepare_foreign_key_validation_rollback(
            rollback: Pin<&mut ForeignKeyValidationRollback>, added: bool, hidden_table: bool,
        ) -> i32;
        fn execute_serial_schema_change(catalog: Pin<&mut SchemaChangeCatalog>) -> i32;
        fn check_create_view_dependencies(
            catalog: Pin<&mut SchemaDependencyCatalog>, dependencies: usize, references: usize,
            max_version: i64,
        ) -> SchemaDependencyResult;
        fn check_create_table_dependencies(
            catalog: Pin<&mut SchemaDependencyCatalog>, dependencies: usize, foreign_keys: usize,
            replace_mock: bool, replacement_id: u64,
        ) -> SchemaDependencyResult;
        fn resolve_active_ddl_database(catalog: Pin<&mut ActiveDdlDatabaseCatalog>) -> ActiveDdlDatabaseResult;
        fn admit_moved_catalog_constraints(
            catalog: Pin<&mut MovedConstraintCatalog>, same_database: bool, temporary: bool,
            checks: usize, foreign_keys: usize,
        ) -> MovedConstraintAdmission;
        fn admit_created_catalog_constraints(
            catalog: Pin<&mut CreatedConstraintCatalog>, count: usize, temporary: bool,
        ) -> CatalogConstraintAdmission;
        fn bind_copied_catalog_constraints(
            catalog: Pin<&mut CopiedConstraintCatalog>, count: usize, temporary: bool,
        ) -> i32;
        fn admit_alter_catalog_constraints(
            catalog: Pin<&mut AlterConstraintCatalog>, operation: CatalogConstraintOperation,
            pending_count: usize, stored_count: usize,
        ) -> CatalogConstraintAdmission;
        fn find_retained_check_for_drop(
            catalog: Pin<&mut AlterConstraintCatalog>, column_count: usize,
            pending_count: usize, stored_count: usize,
        ) -> RetainedCheckForDrop;
        fn plan_new_column_checks(catalog: &CheckRefillCatalog, count: usize) -> CheckRefillPlan;
        fn refill_new_column_checks(writer: Pin<&mut CheckRefillWriter>, slots: &[usize], column_id: u64) -> i32;
        fn refill_table_checks(writer: Pin<&mut CheckRefillWriter>, count: usize) -> i32;
        fn read_catalog_expression(source: &[u8], form: StoredExpressionForm, mode: SqlTextMode, bounds: CatalogStackBounds) -> StoredExpressionText;
        fn rename_expression_columns(catalog: &ColumnRenameCatalog, check: &StoredExpressionText, new_name: &[u8]) -> RenamedExpression;
        fn rewrite_renamed_checks(
            writer: Pin<&mut CheckRenameWriter>, count: usize, drop_count: usize, persist: bool,
        ) -> i32;
        fn plan_primary_key_application(
            action: PrimaryExecutionAction, members: usize, max_members: usize, alters_columns: bool,
        ) -> PrimaryApplicationPlan;
        fn bind_implicit_partition_key(
            reader: &ImplicitPartitionKeyReader, column_count: usize, require_primary_key: bool,
        ) -> ImplicitKeyPlan;
        fn check_index_partition_scope(global: bool, global_schema: bool) -> IndexPartitionStatus;
        fn check_index_partition_coverage(
            reader: &IndexPartitionKeyReader, facts: IndexPartitionFacts,
        ) -> IndexPartitionResult;
        fn check_heap_index_coverage(
            reader: &HeapIndexCoverageReader, facts: HeapIndexCoverageFacts,
        ) -> HeapIndexCoverageResult;
        fn check_alter_column_order(
            reader: Pin<&mut ColumnOrderReader>, placement: &ColumnRoutePlacement, changed: bool,
        ) -> ColumnRouteBool;
        fn select_alter_column_route(
            reader: Pin<&mut AlterColumnRouteReader>, placement: &ColumnRoutePlacement,
            facts: &ColumnRouteFacts, offline: bool,
        ) -> ColumnRouteResult;
        fn classify_add_column_task(
            reader: Pin<&mut AddColumnTaskReader>, facts: &ColumnTaskAddFacts,
            placement: &ColumnRoutePlacement,
        ) -> ColumnTaskAddResult;
        fn preflight_column_tasks(
            reader: &ColumnTaskPreflightReader, count: usize,
        ) -> ColumnTaskPreflightResult;
        fn merge_column_task_add(state: &ColumnTaskState, add: ColumnTaskAddKind) -> ColumnTaskUpdate;
        fn merge_column_task_drop(state: &ColumnTaskState, facts: &ColumnTaskDropFacts) -> ColumnTaskUpdate;
        fn merge_column_task_modify(
            state: &ColumnTaskState, operation: ColumnTaskOperation, facts: &ColumnTaskModifyFacts,
        ) -> ColumnTaskUpdate;
        fn merge_column_task_metadata(state: &ColumnTaskState) -> ColumnTaskUpdate;
        fn promote_column_task(
            reader: Pin<&mut ColumnPromotionReader>, task: ColumnTaskKind,
            facts: &ColumnTaskPromotionFacts,
        ) -> ColumnTaskPromotionResult;
        fn route_alter_index_tasks(
            reader: Pin<&mut AlterIndexTaskReader>, task: AlterTableTaskKind,
            actions: usize, columns: usize, heap: bool,
        ) -> AlterIndexTaskResult;
        fn plan_alter_not_null_validation(reader: &ConstraintTaskReader) -> NotNullValidationPlan;
        fn defer_alter_not_null(
            schema: Pin<&mut AlterNotNullDeferral>, route: NotNullDeferralRoute, invalid_schema_code: i32,
        ) -> i32;
        fn prepare_online_alter_validation(reader: Pin<&mut OnlineAlterValidation>, request: &OnlineValidationRequest) -> i32;
        fn prepare_online_alter_progressive(reader: Pin<&mut OnlineAlterTransaction>, columns: bool) -> i32;
        fn guard_online_alter_drops(has_drops: bool, instant: bool, task: AlterTableTaskKind) -> bool;
        fn execute_online_alter(reader: Pin<&mut OnlineAlterTransaction>, request: &OnlineAlterRequest) -> i32;
        fn prepare_online_index_add(catalog: &OnlineIndexTaskCatalog, request: &OnlineIndexAddRequest) -> OnlineIndexAddPlan;
        fn apply_online_index(writer: Pin<&mut OnlineIndexWriter>, request: &OnlineIndexApplicationRequest) -> i32;
        fn admit_index_drop(keys: &IndexDropForeignKeys, request: &IndexDropRequest) -> IndexDropAdmission;
        fn execute_offline_alter(
            transaction: Pin<&mut OfflineAlterTransaction>, request: &OfflineAlterRequest,
        ) -> i32;
        fn route_alter_table_task(
            reader: Pin<&mut AlterTableTaskReader>, task: AlterTableTaskKind,
            facts: &AlterTableTaskFacts,
        ) -> AlterTableTaskResult;
        fn validate_alter_column_dependencies(
            reader: Pin<&mut AlterDependencyReader>, facts: &AlterDependencyChange, offline: bool,
        ) -> AlterDependencyResult;
        fn select_alter_column_rewrite(reader: &ColumnTypeReader, offline: bool) -> ColumnRewriteResult;
        fn check_same_column_storage_type(
            reader: &ColumnTypeReader, old: &ColumnStorageType, candidate: &ColumnStorageType,
        ) -> ColumnTypeComparison;
        fn check_alter_column_admission(
            reader: Pin<&mut AlterColumnReader>, online: bool, table: &AlterColumnTable, change: &AlterColumnChange,
        ) -> i32;
        fn check_partition_key_coverage(
            reader: &PartitionKeyCoverageReader, partitioned: bool, has_primary_key: bool,
            partition_keys: usize, subpartition_keys: usize,
        ) -> PartitionCoverageResult;

        fn validate_partition_removal(
            names: &[PartitionNameInput<'_>], subpartition: bool, partitioned: bool,
            composite: bool, parent_hash: bool, child_hash: bool,
        ) -> PartitionRemovalResult;
        fn validate_catalog_partition_removal(
            operation: CatalogRemovalOperation, facts: CatalogRemovalFacts, catalog: &PartitionRemovalCatalog,
        ) -> CatalogRemovalResult;
        fn route_catalog_partition_removal(
            catalog: &PartitionRemovalCatalog, requests: i64, existing: i64,
        ) -> CatalogPartitionRoutingResult;
        fn validate_catalog_partition_append(
            catalog: &PartitionAppendCatalog, facts: CatalogAppendFacts, subpartition: bool,
        ) -> CatalogAppendResult;
        fn plan_catalog_partition_append_indexes(
            catalog: &PartitionAppendCatalog, subpartition: bool, composite: bool, requests: i64, existing: i64,
        ) -> CatalogAppendIndexPlan;
        fn plan_partition_identifiers(
            schema: &PartitionIdentifierSchema, facts: IdentifierFacts, objects: bool, children_only: bool,
        ) -> IdentifierPlan;
        fn apply_partition_identifiers(
            writer: Pin<&mut PartitionIdentifierWriter>, route: IdentifierRoute, objects: bool,
            parents: i64, has_parts: bool,
        ) -> IdentifierApplyResult;
        fn format_catalog_partition_schema(
            catalog: Pin<&mut PartitionSchemaFormatCatalog>, capacity: usize, template_only: bool,
        ) -> PartitionSchemaFormatResult;
        fn validate_exchange_partition_catalog(
            catalog: Pin<&mut ExchangePartitionCatalog>, facts: ExchangePartitionFacts,
        ) -> ExchangePartitionResult;
        fn collect_exchange_tablets(
            catalog: Pin<&mut ExchangeTabletCatalog>, route: ExchangePartitionRoute,
        ) -> ExchangeTabletResult;
        fn validate_exchange_compatibility(
            catalog: Pin<&mut ExchangeCompatibilityCatalog>, facts: ExchangeTableFacts, data_table: bool,
        ) -> ExchangeCompatibilityResult;
        fn map_exchange_auxiliary_tables(
            catalog: Pin<&mut ExchangeAuxiliaryCatalog>, base_count: usize, incoming_count: usize,
        ) -> ExchangeAuxiliaryResult;
        fn collect_exchange_auxiliary(
            catalog: Pin<&mut ExchangeAuxiliaryScan>, index_count: usize, has_lob_meta: bool, has_lob_piece: bool,
        ) -> ExchangeAuxiliaryScanResult;
        fn invalidate_exchange_global_indexes(
            writer: Pin<&mut ExchangeGlobalIndexWriter>, plan: &ExchangeGlobalIndexes,
        ) -> i32;
        fn collect_exchange_auxiliary_tablets(
            catalog: Pin<&mut ExchangeAuxiliaryTabletCatalog>, base: ExchangeAuxiliaryTabletLayout,
            incoming: ExchangeAuxiliaryTabletLayout, count: usize,
        ) -> ExchangeAuxiliaryTabletResult;
        fn apply_exchange_metadata(
            writer: Pin<&mut ExchangeMetadataWriter>, facts: ExchangeMetadataFacts,
        ) -> ExchangeMetadataResult;
        fn map_local_index_partition_names(
            catalog: Pin<&mut LocalIndexPartitionCatalog>, context: LocalIndexPartitionContext, subpartition: bool,
        ) -> LocalIndexPartitionResult;
        fn compare_local_index_partition_layout(
            pair: LocalIndexPartitionPair,
        ) -> LocalIndexPartitionComparison;
        fn route_catalog_subpartition_removal(
            catalog: &SubpartitionRemovalCatalog, truncate: bool, requests: usize, parents: usize,
        ) -> SubpartitionRoutingResult;

        fn write_default_added_subpartition_name(parent: &[u8], buffer: &mut [u8]) -> HashPartitionNameResult;
        fn write_hash_partition_name(index: i64, uppercase: bool, individual: bool,
            parent: &[u8], buffer: &mut [u8]) -> HashPartitionNameResult;

        fn bind_resolved_partition_scalar(
            binder: Pin<&mut PartitionScalarBinder>, facts: PartitionResolvedExpressionFacts,
        ) -> PartitionScalarResult;
        fn bind_generated_references(
            binder: Pin<&mut GeneratedReferenceBinder>, references: usize,
        ) -> GeneratedReferenceResult;
        fn bind_resolved_generated_expression(
            binder: Pin<&mut ResolvedGeneratedExpression>, count: usize, rewrite_index: bool,
            purity: GeneratedPurity,
        ) -> ResolvedGeneratedResult;
        fn bind_generated_source_expression(
            binder: Pin<&mut GeneratedSourceBinder>, shape: GeneratedSourceShape,
            references: usize, context: DdlDeterminismContext, has_schema: bool,
        ) -> GeneratedSourceResult;
        fn bind_stored_default_expression(binder: Pin<&mut StoredDefaultExpressionBinder>) -> StoredDefaultResult;
        fn evaluate_stored_default(
            evaluator: Pin<&mut StoredDefaultEvaluator>, enum_or_set: bool, validate: bool,
        ) -> i32;
        fn literal_default_conversion(facts: LiteralDefaultFacts) -> LiteralDefaultConversion;
        fn rounds_temporal_default(same_type: bool, target: LiteralDefaultTarget) -> bool;
        fn bit_literal_default_fits(value: u64, precision: i32) -> bool;
        fn text_literal_default_fits(character_count: i64, declared_length: i64) -> bool;
        fn trimmed_char_default_length(value: &[u8], padding: &[u8]) -> usize;
        fn finish_generated_expression(
            finalizer: Pin<&mut GeneratedExpressionFinalizer>, facts: GeneratedFinalizationFacts,
        ) -> GeneratedFinalizationResult;
        fn generated_result_type(declared: bool, null_expression: bool) -> GeneratedResultType;
        fn bind_resolved_partition_key(
            binder: Pin<&mut PartitionKeyReferenceBinder>,
            facts: PartitionResolvedExpressionFacts, mode: PartitionKeyBindingMode,
        ) -> PartitionKeyBindingResult;
        fn admit_altered_partition_keys(catalog: Pin<&mut AlterPartitionKeyCatalog>) -> AlterKeyAdmissionResult;
        fn rebind_altered_partition_key(expression: Pin<&mut AlterPartitionKeyExpression>) -> i32;
        fn validate_partition_key(
            validator: Pin<&mut PartitionKeyValidator>, family: PartitionFamily, stage: PartitionKeyValidationStage,
        ) -> PartitionKeyValidationResult;

        fn generate_default_partition_elements(
            writer: Pin<&mut DefaultPartitionElementWriter>, kind: DefaultPartitionElementKind,
            target: PartitionElementTarget, count: i64, width: i64, parent_name: &[u8], name_buffer: &mut [u8],
        ) -> DefaultPartitionElementResult;

        fn bind_partition_function(
            binder: Pin<&mut PartitionFunctionBinder>, family: PartitionFamily,
            implicit_key: bool, has_hash_context: bool,
        ) -> PartitionFunctionResult;
        fn stored_partition_function_source(
            text: &[u8], kind: StoredPartitionFunctionKind, inner_table: bool,
        ) -> StoredPartitionFunctionSource;

        fn bind_partition_value_type(family: PartitionFamily, facts: PartitionValueTypeFacts) -> PartitionValueTypeAction;
        fn partition_type_requires_range_columns(column: PartitionColumnType) -> bool;
        fn validate_list_default(group: usize, group_count: usize, width: usize) -> ListBoundStatus;
        fn validate_new_list_row(ctx: &ListRowComparison) -> ListBoundStatus;
        fn validate_append_list_rows(ctx: Pin<&mut ListAppendComparison>, subpartition: bool) -> ListAppendResult;
        fn validate_range_bound_pair(bounds: &RangeBoundPair, mode: RangeBoundMode) -> RangeBoundStatus;
        fn check_partition_expression(facts: &PartitionExpressionFacts<'_>) -> PartitionExpressionCheck;
        fn accepts_partition_operand(check: PartitionExpressionCheck, operand: PartitionOperand, unit: &[u8]) -> bool;
        fn apply_partition_name_policy(
            ctx: Pin<&mut PartitionNameAdapter>, pass: PartitionNamePass, options: &PartitionNameOptions,
        ) -> PartitionNameResult;
        type TableElementOrder;
        fn apply_creation_element_order(
            writer: Pin<&mut CreateTableElementWriter>,
            order: &TableElementOrder,
            heap: bool,
            query_columns: bool,
            has_primary_key: bool,
            limits: CreationElementLimits,
            indexes: &mut Vec<usize>,
        ) -> CreationElementResult;
        fn validate_creation_storage(
            ctx: &CreateTableCompileAdapter,
            column_count: usize,
            inrow_threshold: i64,
            limits: CreationStorageLimits,
        ) -> CreationStorageResult;

        // C++ consumes the diagnostic before moving or dropping the binding.

        // Borrowed fields refer to the bound request owned by the SQL statement.

        // The statement keeps the binding alive for privilege checking.

        // The statement keeps the binding alive for privilege checking.

        // Privilege checking uses these names while the resolved statement still owns the binding.

    }
}
