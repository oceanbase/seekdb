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

use crate::account_lock::{
    self, Account, AccountCatalog, AccountFact, AccountFacts, AccountLock, AccountLockService,
    LockError, LockOutcome,
};
use crate::account_management::{
    self, AccountMutation, AccountMutationCatalog, AccountMutationError, AccountMutationService,
    AccountRecord, AccountSnapshot, AccountWrite, CatalogAccount, DropKind, Rename,
};
use crate::analyze_table::{
    AnalyzeBindError, AnalyzeCatalog, AnalyzeService, AnalyzeTable, TableFact as AnalyzeTableFact,
};
use crate::cache::{self, CacheCatalog, CacheCommand, CacheEviction, CacheLimits, CacheService};
use crate::configuration::{
    self, Configuration, ConfigurationService, ConfigurationValues, Parameter, ParameterUpdate,
    ResolvedSetting,
};
use crate::constraint_snapshot::{self, SnapshotPhase, SnapshotWaitError};
use crate::database::{
    BindError, DatabaseBindError, DatabaseCommand, DatabaseOutcome, DropDatabaseCatalog,
    DropDatabaseFacts, DropDatabaseService, ForkDatabaseNames, ForkDatabaseService, ForkNameRules,
    ForkSubmission, RecycleDatabaseService,
};
use crate::database_definition::{
    DatabaseEncoding, DefinitionCatalog, DefinitionError, DefinitionService, EncodingKind, EncodingLookupResult,
    EncodingOption,
};
use crate::ddl_history::{is_table_ddl_operation, TableChangeFilter};
use crate::ddl_parallelism::{self, ParallelHint};
use crate::ddl_wait::{
    wait_for_task, DdlTaskId, DdlTaskObserver, TaskCompletion, UnknownStatus, WaitOutcome,
    WaitPolicy,
};
use crate::index_build::{
    self, AlterIndexObserver, BuildError, BuildSubmission, CreateIndexService, CreatedIndex,
    IndexBuildInterruption,
};
use crate::index_definition::{
    self, CreateIndexCommand, IndexDefinitionError, IndexDefinitionService, IndexFlavor,
    GlobalIndexError, GlobalIndexSchemaStep, GlobalIndexTarget, IndexExpressionKind,
    IndexFinalization, IndexLayout, IndexStorage, IndexTable, InlinePrimaryKey,
    TableIndex, TableIndexError, TableIndexPlacement,
};
use crate::index_name::IndexNameHistory;
use crate::index_drop::{self, DropIndex, DropIndexCatalog, DropIndexFacts};
use crate::object_privileges::{
    Action, Names, Object, ObjectFact, PrivilegeBindError, PrivilegeCatalog, PrivilegeChange,
    PrivilegeService, PrivilegeSet, RevocableMember, Scope, Target,
};
use crate::outline_command::{
    OutlineBindError, OutlineCatalog, OutlineChange, OutlineCommand, OutlineContent,
    OutlineExecutionError, OutlineName, OutlineService, Signature,
};
use crate::package_command::{
    PackageCatalog, PackageChange, PackageCommand, PackageDefinition, PackageService,
};
use crate::password_change::{
    PasswordBindError, PasswordCatalog, PasswordChange, PasswordService, PasswordWriteResult,
};
use crate::recycle_objects::{
    self, RecycleBatch, RecycleCatalog, RecycleService, RecycledType, ResolvedRecycleName,
};
use crate::role_activation::{
    AccountLookup as RoleLookup, ActivationScope, MemberRoles, RoleAccount, RoleActivation,
    RoleActivationError, RoleActivationService, RoleCatalog, SessionRole,
};
use crate::role_membership::{
    MembershipCatalog, MembershipChange, MembershipError, MembershipService,
};
use crate::routine_definition::{
    BindError as RoutineDefinitionError, CreateRoutine, RoutineActor, RoutineCreationService,
    RoutineDefiner, RoutineDefinitionCapability, RoutineOutcome, RoutineSubmission,
};
use crate::routine_mutation::{
    BindError as RoutineBindError, RoutineCatalog, RoutineMutation, RoutineMutationService,
    RoutineName, RoutineTarget,
};
use crate::session_management::{
    KillActor, KillFailure, KillMode, KillTarget, SessionKill, SessionKillService,
    TableLockCommand, TableLockError, TableLockMode, TableLockService, TableLockTarget,
};
use crate::storage_admin::{self, StorageOutcome, StorageService, Tracepoint};
use crate::system_variables::{GlobalVariableUpdate, VariableUpdateService};
use crate::table_alteration::{
    AddedIndex, AlterBindError, AlterDefinitionCompiler, AlterTableService,
    AlterationError, ConstraintChanges, ConstraintFact, ConstraintKind, ConstraintLookup,
    ConstraintMatches, ConstraintNameError, ConstraintValidation, EncodingApplication, ForeignKeyFact, IndexAction,
    IndexMutation, PreparedAlteration, PrimaryKeyDrop, SubmittedAlteration, TableAlteration,
    VisibleColumns,
};
use crate::table_comparison::{
    self, Column, ComparisonCatalog, ComparisonFacts, MergeError, MergeSession, TableComparison,
};
use crate::table_copy::{
    self, LikeOptions, TableCopy, TableCopyCatalog, TableCopyFacts, TableCopyService, TableName,
    Tables,
};
use crate::foreign_key::{Action as ReferenceAction, ActionError, ForeignKeyDeclaration};
use crate::partition_definition::{CountError, PartitionChange, PartitionDefinition, PartitionElements, PartitionLevel, PartitionRemoval, SubpartitionLayout};
use crate::table_creation::{
    CreateTableService, CreationError, DefinitionTarget, InsertMode, PublishError,
    PublishedTable, StagingIdentity, TableCreation, TableCreationBindError,
    TableDefinitionCompiler, TableElementEffect, TableElementPlan,
};
use crate::table_mutation::{
    self, DropContext, DropTables, DropType, NameListRules, RenameContext, RenameTable,
    RenameTables, Submission, Submitted, TableMutation, TableMutationCatalog, TableMutationService,
};
use crate::task::{TaskCancellationService, TaskIdError, TaskIdentifier};
use crate::trigger_binding::{
    DropTarget, TriggerBindError, TriggerCatalog, TriggerCommand, TriggerOrdering,
};
use crate::trigger_lifecycle::{
    self, TriggerCreationService, TriggerOutcome, TriggerVersions, TriggerWriteError,
};
use crate::user_creation::{
    Credential, LimitKind, NewUser, TlsPolicy, UserCreation, UserCreationError,
    UserCreationService, UserIdentityService,
};
use crate::view_definition::{
    ViewBindError, ViewChange, ViewColumnFacts, ViewCommand, ViewDefinitionService, ViewService,
};
use crate::{ManagementBindError, ManagementCommand, ManagementError, MergeService};
use sql_parser::PackagePart;
use sql_parser::PrivilegeObject;
use sql_parser::{
    AccountMutationKind, AccountMutationSyntax, AccountPrincipal, ConfigurationAction,
    ConfigurationSyntax, CreateIndexSyntax, ForkDatabaseSyntax, GlobalAssignmentScope, IndexColumnSyntax,
    IndexKind, IndexMethod, Node, TableComparisonKind, TableComparisonSyntax, TableCopyKind,
    TableCopySyntax, TableIndexSyntax, TableNameSyntax,
};
use sql_parser::{
    RoutineCharacteristic, RoutineMutationAction, RoutineMutationSyntax, StandaloneRoutineKind,
};
use std::num::NonZeroU64;
use std::pin::Pin;
use std::time::Duration;

fn table_change_filter(tables: &[u64]) -> Box<TableChangeFilter> {
    Box::new(TableChangeFilter::new(tables))
}

#[cxx::bridge(namespace = "oceanbase::sql::command")]
mod ffi {
    struct ExistingCheckName {
        text: Vec<u8>,
    }
    struct ColumnCheckNames {
        code: i32,
        names: Vec<ExistingCheckName>,
    }
    enum ForeignKeyStatus {
        Bound,
        InvalidOptions,
        SetDefault,
    }
    enum ForeignKeyAction {
        Restrict,
        Cascade,
        SetNull,
        NoAction,
    }
    struct ForeignKeyColumn<'a> {
        text: &'a [u8],
    }
    struct BoundForeignKey<'a> {
        status: ForeignKeyStatus,
        parent: TableNameInput<'a>,
        has_name: bool,
        name: &'a [u8],
        columns: Vec<ForeignKeyColumn<'a>>,
        parent_columns: Vec<ForeignKeyColumn<'a>>,
        on_update: ForeignKeyAction,
        on_delete: ForeignKeyAction,
    }
    enum ColumnNameStatus {
        Bound,
        WrongDatabase,
        WrongTable,
        Invalid,
        TooLong,
        Missing,
    }
    struct BoundColumnName<'a> {
        status: ColumnNameStatus,
        text: &'a [u8],
    }
    enum ColumnTypeKind {
        Other,
        Integer,
        Float,
        Double,
        Decimal,
        UnsignedDecimal,
        DecimalInt,
        Date,
        DateTime,
        MySqlDate,
        MySqlDateTime,
        Time,
        Timestamp,
        Year,
        Bit,
        Char,
        Varchar,
        TinyText,
        Text,
        MediumText,
        LongText,
        Enum,
        Set,
        Json,
        Geometry,
        Collection,
        CollectionUnsupported,
        CollectionVarcharLength,
        InvalidCollection,
        CharacterLengthTooLarge,
        InvalidParameter,
        DisplayWidthTooLarge,
        InvalidFloatingPrecision,
        PrecisionTooLarge,
        ScaleTooLarge,
        ScaleExceedsPrecision,
    }
    #[derive(Clone, Copy)]
    struct ColumnTypeOptions {
        enable_decimal_int: bool,
        convert_real_to_decimal: bool,
        mysql_compatible_dates: bool,
        for_pl: bool,
    }
    enum IntegerColumnSize {
        Tiny,
        Small,
        Medium,
        Regular,
        Big,
    }
    struct CharacterTypeInput<'a> {
        present: bool,
        set_length: bool,
        length: i32,
        has_charset: bool,
        charset: &'a [u8],
        has_collation: bool,
        collation: &'a [u8],
        binary_encoding: bool,
        binary_collation: bool,
        string_lob: bool,
        length_error_limit: i32,
    }
    struct BoundColumnType<'a> {
        kind: ColumnTypeKind,
        integer_size: IntegerColumnSize,
        is_unsigned: bool,
        precision: i16,
        scale: i16,
        limit: i64,
        zerofill: bool,
        parameter: &'a [u8],
        character: CharacterTypeInput<'a>,
        geometry_subtype: u8,
    }
    enum ColumnNullability {
        Pending,
        Implicit,
        Nullable,
        Required,
        Conflicting,
    }
    struct BoundEnumSetMember<'a> {
        text: &'a [u8],
        binary: Vec<u8>,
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

    struct ReplacementColumnLayout {
        code: i32,
        present: bool,
        child_count: usize,
        parent_count: usize,
        same_table: bool,
    }

    enum ReplacementColumnStatus {
        Valid,
        ServiceError,
        MissingChild,
        InvalidCatalog,
        ColumnError,
    }

    struct ReplacementColumnResult {
        code: i32,
        status: ReplacementColumnStatus,
        column: ForeignKeyColumnDiagnostic,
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

    enum CreateLikeSide {
        Source,
        Destination,
    }

    struct CreateLikeTable {
        code: i32,
        present: bool,
        id: u64,
        version: i64,
    }

    struct CreateLikeSource {
        code: i32,
        present: bool,
        recycled: bool,
        base_table: bool,
        internal: bool,
    }

    enum CreateLikeStatus {
        Ready,
        ServiceError,
        MissingDatabase,
        Recycled,
        MissingSource,
        InconsistentSource,
        WrongSource,
        Occupied,
    }

    struct CreateLikeResult {
        status: CreateLikeStatus,
        code: i32,
        side: CreateLikeSide,
        database: u64,
        has_existing: bool,
        existing_id: u64,
        existing_version: i64,
    }

    struct ViewMockParent {
        code: i32,
        present: bool,
    }

    enum ViewTargetKind {
        UserView,
        SystemView,
        Other,
    }

    struct ViewTargetLookup {
        code: i32,
        present: bool,
        id: u64,
        kind: ViewTargetKind,
    }

    enum ViewNameStatus {
        Ready,
        ServiceError,
        Occupied,
        Missing,
        WrongObject,
        SystemViewDisabled,
    }

    struct ViewNameResult {
        status: ViewNameStatus,
        code: i32,
        has_existing: bool,
        id: u64,
    }

    struct ViewGenerationId {
        code: i32,
        id: u64,
    }

    struct ViewCatalogCount {
        code: i32,
        count: usize,
    }

    enum ViewTriggerState {
        Missing,
        Recycled,
        Live,
    }

    struct ViewTriggerLookup {
        code: i32,
        state: ViewTriggerState,
    }

    struct ViewDependentId {
        present: bool,
        id: u64,
    }

    enum ViewDependentState {
        Missing,
        Invalid,
        Live,
    }

    struct ViewDependentLookup {
        code: i32,
        state: ViewDependentState,
    }

    enum ViewGenerationStatus {
        Ready,
        ServiceError,
        Conflict,
        RecycledTrigger,
    }

    struct ViewGenerationResult {
        status: ViewGenerationStatus,
        code: i32,
    }

    struct ViewPrivilegeGroups {
        grantable: bool,
        plain: bool,
    }

    struct ViewDefinitionState {
        code: i32,
        has_errors: bool,
    }

    struct ViewCatalogVersion {
        code: i32,
        version: i64,
    }

    enum ViewPersistenceStatus {
        Ready,
        ServiceError,
        InvalidDefinition,
        InvalidSchemaVersion,
    }

    struct ViewPersistenceResult {
        status: ViewPersistenceStatus,
        code: i32,
    }

    struct PrefetchDatabaseId {
        code: i32,
        present: bool,
        id: u64,
    }

    struct PrefetchDatabaseState {
        code: i32,
        present: bool,
        recycled: bool,
    }

    struct PrefetchTable {
        code: i32,
        present: bool,
        id: u64,
        version: i64,
        internal: bool,
        temporary: bool,
    }

    struct PrefetchParent {
        same_database: bool,
        same_table: bool,
        mock: bool,
    }

    enum PrefetchStatus {
        Ready,
        ServiceError,
        MissingDatabase,
        InconsistentDatabase,
        RecycledDatabase,
        TableExists,
        MissingParent,
        ConcurrentParent,
    }

    struct PrefetchResult {
        status: PrefetchStatus,
        code: i32,
        slot: usize,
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

    enum DefaultLiteralKind {
        Date,
        Time,
        Timestamp,
    }

    enum DefaultTemporalKind {
        Date,
        MySqlDate,
        Time,
        DateTime,
    }

    struct DefaultTemporalResult {
        code: i32,
        wrong_value: bool,
        kind: DefaultTemporalKind,
        value: i64,
        scale: i16,
    }

    struct DefaultFloatResult {
        code: i32,
        value: f64,
    }

    enum DefaultBindStatus {
        Valid,
        IllegalType,
        InvalidPoint,
        InvalidSign,
        Unsupported,
        Service,
    }

    enum DefaultDiagnostic {
        None,
        ColumnReference,
        Concatenation,
        Date,
        Time,
        Timestamp,
    }

    enum DefaultValueKind {
        Keep,
        Signed,
        Unsigned,
        Boolean,
        Null,
        Float,
        Text,
        Binary,
        Decimal,
        Date,
        MySqlDate,
        Time,
        DateTime,
        CurrentTimestamp,
        Expression,
    }

    struct BoundDefaultValue<'a> {
        status: DefaultBindStatus,
        code: i32,
        diagnostic: DefaultDiagnostic,
        kind: DefaultValueKind,
        integer: i64,
        unsigned_value: u64,
        float_value: f64,
        scale: i16,
        text: &'a [u8],
        owned_text: Vec<u8>,
        expression_start: usize,
        expression_end: usize,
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

    struct ScalarOptionContext {
        create_table: bool,
        alter_table: bool,
        index: bool,
        user_table: bool,
        has_session: bool,
        pctfree_limit: i32,
        lob_threshold_max: i64,
    }

    struct TableCompressorName<'a> {
        text: &'a [u8],
    }

    enum ScalarOptionStatus {
        Unhandled,
        Apply,
        UnsignedRequired,
        InvalidArgument,
        Unsupported,
        BlockSize,
        InvalidConfig,
        NotAllowed,
        ParseSql,
        InvalidEngine,
        InvalidAutoIncrement,
        UnsupportedTableMode,
        Unexpected,
    }

    enum ScalarOptionEffect {
        None,
        SemistructEncoding,
        ProgressiveMerge,
        MicroIndex,
        Parallel,
        BlockSize,
        TabletSize,
        PctFree,
        AutoIncrementCache,
        AutoIncrement,
        Comment,
        LobThreshold,
        ReadOnly,
        Organization,
        EngineWarning,
        Compression,
        RowFormat,
        TableMode,
    }

    enum TableMode {
        Normal,
        Queuing,
        Moderate,
        Super,
        Extreme,
    }

    struct BoundScalarOption<'a> {
        status: ScalarOptionStatus,
        effect: ScalarOptionEffect,
        value: i64,
        seed: u64,
        text: &'a [u8],
        spelling_start: usize,
        spelling_end: usize,
        row_format: TableRowFormat,
        table_mode: TableMode,
    }

    #[derive(Clone, Copy)]
    struct StorageChunkLimits {
        min_bytes: u64,
        max_bytes: u64,
    }

    struct TableOptionFacts {
        code: i32,
        scalar: ScalarOptionContext,
        chunk: StorageChunkLimits,
    }

    struct CreationKeyLayout {
        heap: bool,
        has_physical_primary: bool,
        tablet_sequence_mode: bool,
    }

    struct CreationStorageFacts {
        code: i32,
        tablet_size: i64,
        progressive_merge_num: i64,
        explicit_format: bool,
        explicit_compressor: bool,
        max_compressor_buffer: usize,
        has_lob_threshold: bool,
        lob_threshold: i64,
        session_lob_threshold: i64,
        min_lob_threshold: i64,
        max_lob_threshold: i64,
        auto_increment_cache: i64,
        semistruct_encoding: bool,
    }

    enum CreationCompression {
        Explicit,
        Configured,
        NameTooLong,
        Unknown,
    }

    struct CreationStorageOptions<'a> {
        tablet_size: i64,
        progressive_merge_num: i64,
        use_default_format: bool,
        default_format: &'a [u8],
        compression: CreationCompression,
        compressor_name: &'a [u8],
        lob_threshold: i64,
        valid_lob_threshold: bool,
        set_auto_increment_cache: bool,
        auto_increment_cache: i64,
        semistruct_supported: bool,
    }

    enum StorageChunkStatus {
        Valid,
        JsonRequired,
        InvalidText,
        UnsignedRequired,
        Bounds,
        Unexpected,
    }

    struct BoundJsonStorage<'a> {
        column: &'a [u8],
        status: StorageChunkStatus,
        chunk_bytes: u64,
    }

    enum ColumnAttributeStorage {
        Text,
        Json,
        Geometry,
        Collection,
        Other,
    }

    struct ColumnAttributeFacts {
        storage: ColumnAttributeStorage,
        forbid_lob_key: bool,
        udt: bool,
        default_timestamp: bool,
        update_timestamp: bool,
        scale: i16,
        numeric_auto_increment: bool,
        skip_index_forbidden: bool,
        skip_sum_supported: bool,
        collation_supported: bool,
        chunk_limits: StorageChunkLimits,
        nullable: bool,
        auto_increment: bool,
        skip_sum: bool,
    }

    enum ColumnAttributeAction {
        Null,
        NotNull,
        PrimaryKey,
        Unique,
        AutoIncrement,
        Comment,
        OnUpdate,
        Srid,
        Chunk,
        SkipIndex,
        Collation,
        PublishDefault,
        PublishChecks,
        RequireValue,
    }

    struct ColumnAttributeEffect<'a> {
        action: ColumnAttributeAction,
        text: &'a [u8],
        srid: u64,
        chunk_bytes: u64,
        enabled: bool,
        sum: bool,
    }

    struct PreparedColumnDefault {
        code: i32,
        null: bool,
        current_timestamp: bool,
        scale: i16,
    }

    enum ColumnAttributeStatus {
        Valid,
        Service,
        WrongKey,
        JsonKey,
        SpatialKey,
        InvalidDefault,
        LobDefault,
        InvalidSyntax,
        ColumnSpec,
        OnUpdate,
        InvalidSrid,
        Chunk,
        SkipIndex,
        AmbiguousNullability,
        EmptyCheckName,
        LongCheckName,
        DuplicateCheckName,
        GeneratedPrimaryKey,
        GeneratedCheckOnAlter,
    }

    struct ColumnAttributeResult {
        status: ColumnAttributeStatus,
        code: i32,
        chunk_status: StorageChunkStatus,
        check_name: Vec<u8>,
    }

    struct BoundColumnGeneration {
        present: bool,
        expression_start: usize,
        expression_end: usize,
        stored: bool,
        pad_char: bool,
    }

    enum ColumnVisibility {
        Implicit,
        Visible,
        Invisible,
        Forbidden,
    }

    #[derive(Clone, Copy)]
    struct ColumnDeclarationContext {
        pad_char: bool,
        disallow_invisible: bool,
    }

    struct ColumnBindingFacts {
        code: i32,
        options: ColumnTypeOptions,
        context: ColumnDeclarationContext,
    }

    struct AlterColumnFacts {
        name: TableNameFact,
        binding: ColumnBindingFacts,
        chunk_limits: StorageChunkLimits,
    }

    enum AlterColumnDeclarationKind {
        Add,
        Modify,
        Change,
    }

    struct PlannedAlterColumn<'a> {
        definition: BoundColumnDeclaration<'a>,
        position: ColumnPosition,
        relative_to: &'a [u8],
    }

    struct BoundAlterColumns<'a> {
        kind: AlterColumnDeclarationKind,
        session_status: i32,
        original_name: BoundColumnName<'a>,
        columns: Vec<PlannedAlterColumn<'a>>,
        json_storage: Vec<BoundJsonStorage<'a>>,
    }

    struct BoundColumnDeclaration<'a> {
        name: BoundColumnName<'a>,
        nullability: ColumnNullability,
        ty: BoundColumnType<'a>,
        has_collation_override: bool,
        collation_override: &'a [u8],
        collection_descriptor: Vec<u8>,
        enum_set_members: Vec<BoundEnumSetMember<'a>>,
        generation: BoundColumnGeneration,
        visibility: ColumnVisibility,
        attributes: &'a [Node],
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

    enum PackageBindingStatus {
        Bound,
        WrongStatement,
        CatalogError,
    }

    enum PackageOperation {
        CreateSpecification,
        CreateBody,
        DropSpecification,
        DropBody,
    }

    struct PackageTargetFact {
        code: i32,
        database: Vec<u8>,
        name: Vec<u8>,
    }

    struct PackageAuthorization {
        create_routine: bool,
        alter_routine: bool,
    }

    enum TriggerBindingStatus {
        Bound,
        WrongStatement,
        CatalogError,
        DefinerDenied,
        OrderReference,
        Missing,
    }

    enum TriggerEvent {
        Insert,
        Update,
        Delete,
    }

    struct TriggerHeader<'a> {
        name: &'a Node,
        table: &'a Node,
        definition: &'a Node,
        definer: RoutineDefinerInput<'a>,
        after: bool,
        event: TriggerEvent,
    }

    struct TriggerTableFact {
        code: i32,
        database: Vec<u8>,
        table: Vec<u8>,
    }

    struct TriggerReferenceFact {
        code: i32,
        name: Vec<u8>,
        has_database: bool,
        found: bool,
        same_table_and_event: bool,
    }

    struct TriggerDropFact {
        code: i32,
        database: Vec<u8>,
        name: Vec<u8>,
        table: Vec<u8>,
        exists: bool,
    }

    enum TriggerPublishStatus {
        Applied,
        AlreadyExists,
        ConcurrentChange,
        Failed,
    }

    struct TriggerPublishResult {
        status: TriggerPublishStatus,
        code: i32,
        table_version: i64,
        trigger_version: i64,
    }

    struct TriggerExecutionResult {
        code: i32,
        already_exists: bool,
    }

    enum RoutineDefinitionStatus {
        Bound,
        WrongStatement,
        ServiceError,
        DefinerDenied,
    }

    struct RoutineActorFact {
        code: i32,
        username: Vec<u8>,
        host: Vec<u8>,
        superuser: bool,
        internal: bool,
    }

    struct RoutineDefinerInput<'a> {
        username: &'a [u8],
        host: &'a [u8],
        explicitly_named: bool,
    }

    enum RoutinePart {
        Body,
        ReturnType,
        ParametersAndCharacteristics,
        Dependencies,
    }

    struct RoutineCreateResult {
        code: i32,
        already_exists: bool,
    }

    enum RoutineMutationStatus {
        Bound,
        WrongStatement,
        CatalogError,
        NoDatabase,
        Missing,
    }

    enum RoutineKind {
        Procedure,
        Function,
    }

    enum CharacteristicKind {
        SecurityInvoker,
        SecurityDefiner,
        Comment,
        ContainsSql,
        NoSql,
        ReadsSqlData,
        ModifiesSqlData,
    }

    struct RoutineChange<'a> {
        kind: CharacteristicKind,
        comment: &'a [u8],
    }

    struct RoutineTargetFact {
        code: i32,
        database: Vec<u8>,
        name: Vec<u8>,
        needs_database: bool,
        found: bool,
    }

    struct RoutineDropInput<'a> {
        database: &'a [u8],
        name: &'a [u8],
        kind: RoutineKind,
        if_exists: bool,
    }

    enum ViewOperation {
        Create,
        Replace,
        Alter,
    }

    enum ViewCheckOption {
        None,
        Local,
        Cascaded,
    }

    enum ViewBindingStatus {
        Bound,
        UnexpectedStatement,
        SemanticError,
        WrongColumnCount,
        DuplicateAlias,
    }

    struct ViewAlias {
        normalized: Vec<u8>,
    }

    struct ViewAliasInput<'a> {
        node: &'a Node,
    }

    struct ViewProjection {
        code: i32,
        column_count: usize,
        aliases: Vec<ViewAlias>,
    }

    enum IndexDefinitionStatus {
        Bound,
        UnexpectedStatement,
        SemanticError,
        QualifiedName,
        MultipleVectorColumns,
        GlobalFulltext,
        GlobalMultivalue,
        GlobalVector,
        GlobalSpatialOnPartitionedTable,
        GlobalWrongObject,
        VectorOnView,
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

    enum IndexExpressionKind {
        Ordinary,
        CastArray,
        JsonQueryScalar,
        JsonQueryArray,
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

    struct IndexTableResult {
        code: i32,
        database: Vec<u8>,
        table: Vec<u8>,
        partitioned: bool,
    }

    struct IndexQualifierResult {
        code: i32,
        matches: bool,
    }

    struct IndexColumnInput<'a> {
        expression: &'a Node,
        name: &'a [u8],
        prefix: i32,
        zero_prefix: bool,
        functional: bool,
        explicit_direction: bool,
    }

    enum IndexOptionKind {
        Scalar,
        ValidateTarget,
        Storing,
        ParserName,
        ParserProperties,
        Vector,
        Visibility,
        HashMethod,
    }

    struct BoundIndexOption<'a> {
        kind: IndexOptionKind,
        scalar: BoundScalarOption<'a>,
        flag: bool,
        text: &'a [u8],
        names: Vec<IndexColumnName<'a>>,
        properties: Vec<IndexParserProperty<'a>>,
        parameters: Vec<VectorIndexParameter<'a>>,
        spelling_start: usize,
        spelling_end: usize,
    }

    struct BoundIndexOptions<'a> {
        present: bool,
        has_vector_parameters: bool,
        entries: Vec<BoundIndexOption<'a>>,
    }

    struct IndexOptionsResult {
        code: i32,
        form: IndexForm,
    }

    struct StandaloneIndexKeyStart {
        code: i32,
        form: IndexForm,
        multivalue_expression: bool,
        collection: bool,
    }

    enum StandaloneIndexKeyDiagnostic {
        Collection,
        ZeroPrefix,
        MultivalueDisabled,
        FunctionalVector,
    }

    enum StandaloneIndexKeyDomain {
        Fulltext,
        Vector,
        Spatial,
    }

    struct StandaloneIndexDomainCheck {
        declared: IndexForm,
        domain: StandaloneIndexKeyDomain,
        has_vector_parameters: bool,
        count: usize,
        has_prefix: bool,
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

    struct DdlParallelHint {
        degree: u64,
        has_explicit: bool,
    }

    struct DdlParallelismDegree {
        code: i32,
        degree: u64,
    }

    struct DdlParallelismEnabled {
        code: i32,
        enabled: bool,
    }

    struct IndexBuildLayout {
        storage: IndexStorage,
        global: bool,
        explicit_scope: bool,
    }

    enum IndexFinalizationStep {
        InheritBlockSize,
        VectorMetadata,
        VectorEnvironment,
        CheckSupport,
        TableDependency,
        UdtDependencies,
    }

    struct GlobalIndexTargetResult {
        code: i32,
        allow_system_ddl: bool,
        is_base_table: bool,
    }

    enum GlobalIndexSchemaWrite {
        CopyTable,
        CopyArgument,
        BindKeys,
        BuildColumns,
        PublishSchema,
    }

    struct IndexBuildSubmission {
        code: i32,
        task_id: i64,
        index_id: u64,
        catalog_version: i64,
        has_index: bool,
        retry_at_executor: bool,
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

    enum UserCreationStatus {
        Bound,
        WrongStatement,
        CatalogError,
        InvalidHourlyLimit,
        InvalidUserLimit,
        EmptyName,
        InvalidHash,
        LongName,
        DuplicateCipher,
        DuplicateIssuer,
        DuplicateSubject,
    }

    struct UserIdentityFact {
        code: i32,
        name: Vec<u8>,
        host: Vec<u8>,
    }

    struct NewUserInput<'a> {
        account: AccountLookup<'a>,
        password: &'a [u8],
        encrypt: bool,
    }

    enum UserTlsMode {
        Absent,
        None,
        Ssl,
        X509,
        Specified,
    }

    struct UserTlsInput<'a> {
        mode: UserTlsMode,
        cipher: &'a [u8],
        issuer: &'a [u8],
        subject: &'a [u8],
    }

    enum AlterIndexAction {
        AddObserved,
        AddInternal,
        Drop,
        Other,
    }

    enum AlterConstraintMode {
        None,
        Add,
        ChangeState,
    }

    enum AlterConstraintKind {
        Check,
        NotNull,
        Unknown,
    }

    struct PreparedAlterationFact {
        code: i32,
        update_global_indexes: bool,
        drop_or_truncate_partition: bool,
        constraints: AlterConstraintMode,
        has_foreign_key: bool,
        modify_fk_state: bool,
        modify_fk_validation: bool,
        foreign_key_validated: bool,
    }

    struct AlterConstraintFact {
        kind: AlterConstraintKind,
        validated: bool,
        modify_validation: bool,
        column_count: usize,
        valid_column: bool,
    }

    struct AlterIndexActions {
        code: i32,
        actions: Vec<AlterIndexAction>,
    }

    struct AlterationSubmissionFact {
        code: i32,
        tasks: Vec<i64>,
        primary_task: i64,
        retry: bool,
        verify_indexes: bool,
        rebuild: bool,
        instant_drop_with_lob: bool,
        index_results: usize,
    }

    struct CreationColumnNameLimits {
        columns: usize,
        length: usize,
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

    struct SchemaColumnCounts {
        rowkey: i64,
        index: i64,
        partition: i64,
        subpartition: i64,
    }

    struct SchemaColumnLayout {
        base_valid: bool,
        view: bool,
        virtual_table: bool,
        internal_width_limits: bool,
        index_table: bool,
        virtual_columns_unstored: bool,
        storage_index: bool,
        column_array_present: bool,
        counts: SchemaColumnCounts,
        max_index_columns: i64,
        max_partition_columns: i64,
        max_used_column_id: u64,
        max_temporary_column_id: u64,
        varchar_limit: i64,
        fulltext_word_bytes: i64,
        lob_inrow_bytes: i64,
        user_row_bytes: i64,
        user_rowkey_bytes: i64,
        internal_rowkey_bytes: i64,
    }

    enum SchemaColumnType {
        Varchar,
        Lob,
        Other,
    }

    struct SchemaColumnFacts {
        present: bool,
        id: u64,
        rowkey_position: bool,
        rowkey: bool,
        indexed: bool,
        user_index_key: bool,
        partition_key: bool,
        subpartition_key: bool,
        hidden: bool,
        shadow: bool,
        stored: bool,
        fulltext: bool,
        declared_length: i64,
        column_type: SchemaColumnType,
        lob_limit: i64,
    }

    enum SchemaColumnStatus {
        Allowed,
        BaseSchema,
        RowkeyCount,
        NoPrimaryKey,
        IndexCount,
        PartitionCount,
        MissingColumnArray,
        MissingColumn,
        ColumnId,
        VarcharLength,
        LobLength,
        RowWidth,
        RowkeyWidth,
        RowkeyMismatch,
        IndexMismatch,
        PartitionMismatch,
    }

    struct SchemaColumnResult {
        code: i32,
        status: SchemaColumnStatus,
        slot: usize,
        amount: i64,
        limit: i64,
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

    enum RowWidthCheck {
        Add,
        Replace,
        Complete,
    }

    struct RowWidthLayout {
        view: bool,
        virtual_columns_unstored: bool,
        storage_index: bool,
        internal_table: bool,
        user_limit: i64,
        fulltext_word_bytes: i64,
        lob_rowkey_bytes: i64,
        lob_inrow_threshold: i64,
    }

    struct RowWidthColumn {
        code: i32,
        stored: bool,
        fulltext: bool,
        variable_width: bool,
        rowkey: bool,
        string_lob: bool,
        lob_storage: bool,
    }

    struct RowWidthLength {
        code: i32,
        bytes: i64,
    }

    struct RowWidthResult {
        code: i32,
        oversized: bool,
        row_bytes: i64,
        rowkey_bytes: i64,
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

    struct CreationPrimaryKey<'a> {
        columns: Vec<IndexColumnName<'a>>,
        hash: bool,
        has_comment: bool,
        comment: &'a [u8],
    }

    struct CreationElementPlan<'a> {
        has_declarations: bool,
        query_columns: bool,
        columns: Vec<BoundColumnDeclaration<'a>>,
        column_session_status: i32,
        primary_keys: Vec<CreationPrimaryKey<'a>>,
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

    enum InlineKeySource { Named, Generated, Multivalue }

    struct InlineKeyStart {
        code: i32,
        multivalue: bool,
    }

    struct InlineKeyColumn {
        code: i32,
        length: i32,
        prefix: i32,
        collection: bool,
        forbid_lob: bool,
        hidden: bool,
        measure_width: bool,
    }

    struct InlineKeyBuildResult {
        code: i32,
        diagnostic: IndexKeyDiagnostic,
        zero_prefix: bool,
        functional: bool,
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

    struct CreationTargetFact {
        code: i32,
        name: TableNameFact,
        protected_database: bool,
    }

    enum DispatchRoute {
        None = 0,
        CreateTableOrView,
        AlterTable,
        TableMutation,
        GlobalVariables,
        CreateIndex,
        TableCopy,
        TableMerge,
        Database,
        CreateUser,
        RoleActivation,
        AccountManagement,
        PasswordChange,
        AccountLock,
        RoleMembership,
        PrivilegeChange,
        Management,
        SessionKill,
        TableLock,
        Outline,
        CreateRoutine,
        RoutineMutation,
        Package,
        Trigger,
        Analyze,
    }

    enum SessionTerminationMode {
        Query,
        Connection,
    }

    struct KillSessionId {
        code: i32,
        session_id: u32,
    }

    struct KillSessionActor {
        code: i32,
        identified: bool,
        login_user: u64,
        super_privilege: bool,
    }

    struct KillSessionTarget {
        code: i32,
        identified: bool,
        owner: u64,
        internal: bool,
    }

    struct SessionKillResult {
        code: i32,
        denied: bool,
    }

    enum SessionTableLockMode {
        Read,
        Write,
    }

    struct SessionTableLockTarget {
        table_id: u64,
        mode: SessionTableLockMode,
    }

    struct CompiledTableLock {
        code: i32,
        table_id: u64,
    }

    enum VariableUpdateScope {
        Global,
        Session,
    }

    enum AlterDefinitionStatus {
        Bound,
        NotAlterTable,
        CompilerError,
        UnknownClause,
        ColumnsAndPartitions,
        InvisibleColumnsOnly,
        ForeignKeyWithOtherActions,
        CheckWithOtherActions,
        RenameToMockParentWithOtherActions,
        AmbiguousConstraintDrop,
        AmbiguousConstraintEnforcement,
        UnsupportedConstraintEnforcement,
        MissingConstraint,
        MissingCheck,
        EmptyCheckName,
        LongCheckName,
        DuplicateCheckName,
    }

    struct AlterEncodingState {
        code: i32,
        set: bool,
    }

    struct AlterEncodingId {
        code: i32,
        id: u16,
    }

    enum ConstraintLookupKind {
        Drop,
        Enforcement,
    }

    struct AlterConstraintMatches {
        code: i32,
        check: bool,
        foreign_key: bool,
    }

    struct AlterCheckResult {
        code: i32,
        found: bool,
    }

    struct AlterVisibility {
        code: i32,
        visible: bool,
        invisible: bool,
        hidden_generated: bool,
    }

    struct AlterConstraintChanges {
        foreign_keys: bool,
        checks_added_or_modified: bool,
    }
    struct AlterDependencyCount { code: i32, count: usize }
    enum AlterDependencyKind { Other, Drop, Generated }
    struct AlterDependencyColumn<'a> { code: i32, kind: AlterDependencyKind, text: &'a [u8] }
    struct AlterGeneratedInspection { code: i32, info: ExpressionInfo }
    enum AlterDependencyDiagnostic { Unexpected, MissingColumnName, UnknownBuiltin, DroppedColumn }

    struct AlterOptionsFact {
        code: i32,
        mock_parent: bool,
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

    struct CreateBaseResult {
        code: i32,
        explicit_identity: bool,
    }

    enum CopyBaseSourceKind {
        UserTable,
        SystemTable,
        SystemView,
        Other,
    }

    enum CopyBaseTargetKind {
        Keep,
        UserTable,
        UserView,
        Temporary,
    }

    struct CopyBaseSchemaFacts {
        code: i32,
        constraints: usize,
        kind: CopyBaseSourceKind,
    }

    struct CopyBaseIdentity {
        code: i32,
        has_constraints: bool,
    }

    struct CopyAuxiliaryCount {
        code: i32,
        count: usize,
    }

    struct CopyStoredIndex {
        code: i32,
        present: bool,
        recycled: bool,
        available: bool,
    }

    struct CopyIndexRoleFacts {
        code: i32,
        shared: bool,
        domain: bool,
        component: bool,
    }

    enum CopyAuxIndexRole {
        Shared,
        Domain,
        Component,
        Ordinary,
    }

    struct CopyAuxiliaryResult {
        code: i32,
        missing_index: bool,
    }

    struct CreateTabletFacts {
        has_tablet: bool,
        global_index: bool,
    }

    enum CreateGlobalIndexFamily {
        Ordinary,
        FullText,
        Other,
    }

    struct CreateAuxIndexFacts {
        family: CreateGlobalIndexFamily,
        table_partitioned: bool,
        index_partitioned: bool,
    }

    enum CreateAuxIndexLayout {
        Build,
        BuildLocalStorage,
        UseResolvedColumns,
    }

    struct CreateAuxLobFacts {
        code: i32,
        has_columns: bool,
        has_auxiliary: bool,
    }

    struct CreateKeyAdmission {
        code: i32,
        mock: bool,
    }

    struct MockStagingPresence {
        code: i32,
        found: bool,
        valid: bool,
    }

    enum MockStagingStatus {
        Valid,
        ServiceError,
        MissingPrevious,
        InvalidMock,
    }

    struct MockStagingResult {
        code: i32,
        status: MockStagingStatus,
    }

    enum MockPublicationOperation {
        Insert,
        Alter,
        Replace,
        Unsupported,
    }

    struct MockPublicationEntry {
        code: i32,
        present: bool,
        operation: MockPublicationOperation,
    }

    struct MockPublicationChildren {
        code: i32,
        present: bool,
        count: usize,
    }

    struct MockPublicationVersionTarget {
        code: i32,
        present: bool,
        id: u64,
        offline_ddl_allowed: bool,
    }

    enum MockPublicationStatus {
        Valid,
        ServiceError,
        MissingSchema,
        Unsupported,
    }

    struct MockPublicationResult {
        code: i32,
        status: MockPublicationStatus,
    }

    struct MockParentReplacementResult {
        code: i32,
        missing_key: bool,
    }

    struct CreationIndex<'a> {
        declared: bool,
        columns: Vec<IndexColumnInput<'a>>,
        implicit_columns: Vec<IndexColumnName<'a>>,
        table_primary: bool,
        column_primary: bool,
        form: IndexForm,
        global: bool,
        scope_specified: bool,
        local_with_partition: bool,
        hash_method: bool,
        has_name: bool,
        name: &'a [u8],
        options: BoundIndexOptions<'a>,
        has_partition: bool,
        partition: BoundPartition<'a>,
    }

    struct BoundAlterIndex<'a> {
        form: IndexForm,
        global: bool,
        local_with_partition: bool,
        hash_method: bool,
        has_name: bool,
        name: &'a [u8],
        columns: Vec<IndexColumnInput<'a>>,
        options: BoundIndexOptions<'a>,
        has_partition: bool,
        partition: BoundPartition<'a>,
    }

    enum IndexMutationKind {
        Drop,
        Rename,
        Visibility,
        Parallel,
    }

    struct BoundIndexMutation<'a> {
        kind: IndexMutationKind,
        name: &'a [u8],
        new_name: &'a [u8],
        visible: bool,
        degree: i64,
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

    struct CheckRenameReference {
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
    enum PartitionCountStatus {
        Valid,
        MissingElements,
        Mismatch,
        Zero,
        Limit,
    }
    struct SubpartitionPreparation {
        mark_two_levels: bool,
        set_template: bool,
        use_template: bool,
        bind_individual: bool,
    }
    enum SubpartitionFamily {
        Hash,
        Range,
        List,
        Unknown,
    }
    enum SubpartitionElementsAction {
        Hash,
        Range,
        List,
        DefaultHash,
        DefaultRange,
        DefaultList,
        Skip,
        Invalid,
        UnexpectedValuesIn,
        RequiresValuesIn,
    }
    struct SubpartitionElementsPlan {
        action: SubpartitionElementsAction,
        count: i64,
        value_width: i64,
    }
    enum AddedPartitionAction {
        SingleLevel,
        ReuseTemplate,
        ExplicitChildren,
        DefaultChild,
        MissingElements,
        NotComposite,
        MixedChildren,
    }
    struct AddedPartitionPlan {
        action: AddedPartitionAction,
        template_valid: bool,
        default_hash_count: i64,
    }
    enum PartitionElementKind {
        Hash,
        Range,
        List,
    }

    struct BoundPartitionElement<'a> {
        kind: PartitionElementKind,
        name: &'a [u8],
        supported_engine: bool,
        values: &'a [Node],
        default_value: bool,
        subpartitions: Vec<BoundPartitionElement<'a>>,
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

    struct CreationGeneratedPartitionKey {
        code: i32,
        generated: bool,
        column_id: u64,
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
    enum PartitionElementBindingStatus {
        Bound, InvalidMode, RangeWidth, NullRange, RangeRow, ListShape,
        TemplateWithChildren, HashTemplateWithChildren,
    }
    struct PartitionElementBindingResult { code: i32, status: PartitionElementBindingStatus }
    enum DefaultPartitionElementKind { Hash, RangeMax, ListDefault }
    enum DefaultPartitionElementStatus { Generated, InvalidMode, InvalidIndex, NameTooLong }
    struct DefaultPartitionElementResult { code: i32, status: DefaultPartitionElementStatus }
    enum PartitionKeyExpressionStatus { Bound, EmptyList, TooManyFields, NestedRow, GeneratedWithUdf, Duplicate }
    struct PartitionKeyExpressionResult { code: i32, status: PartitionKeyExpressionStatus, key: usize }
    struct PartitionKeyExpressionFact { code: i32, generated_with_udf: bool }
    enum BoundPartitionFunction { Hash, Key, ImplicitKey, Range, RangeColumns, List, ListColumns }
    enum PartitionFunctionStatus { Bound, InvalidFamily, MissingContext }
    struct PartitionFunctionResult {
        code: i32,
        status: PartitionFunctionStatus,
        kind: BoundPartitionFunction,
    }
    enum StoredPartitionFunctionKind { Hash, ExplicitKey, Other }
    struct StoredPartitionFunctionSource { text: Vec<u8>, allocation_failed: bool }

    struct BoundPartitionLevel<'a> {
        family: PartitionFamily,
        expression: &'a Node,
        elements: Vec<BoundPartitionElement<'a>>,
        span_start: usize,
        span_end: usize,
        count_status: PartitionCountStatus,
        count: i64,
        has_individual_hash_count: bool,
        individual_hash_count: i64,
        implicit_key: bool,
    }
    struct BoundPartition<'a> {
        levels: Vec<BoundPartitionLevel<'a>>,
        subpartition: SubpartitionPreparation,
        max_count: i64,
    }

    enum PartitionChangeKind {
        Repartition,
        Add,
        AddSubpartition,
        Drop,
        DropSubpartition,
        Truncate,
        TruncateSubpartition,
        Exchange,
    }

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

    struct BoundPartitionChange<'a> {
        kind: PartitionChangeKind,
        partition: BoundPartition<'a>,
        elements: Vec<BoundPartitionElement<'a>>,
        parent: &'a [u8],
        names: Vec<PartitionNameInput<'a>>,
        exchange_name: &'a [u8],
        exchange_table: TableNameInput<'a>,
    }

    enum TableCreationStatus {
        Bound,
        NotCreateTable,
        TemporaryPartitioned,
        Temporary,
        CompilerError,
        ColumnName,
        MissingColumns,
        InvalidPartition,
        ProtectedDatabase,
        UnknownCharset,
        UnknownCollation,
        CollationMismatch,
        EmptyCheckName,
        LongCheckName,
        DuplicateCheckName,
        InvalidIndexSource,
        TooManyIndexColumns,
        MultipleVectorColumns,
        QueryParameters,
        QueryNotInitialized,
    }

    struct CreationQueryEnvironment {
        has_parameters: bool,
        prepare_protocol: bool,
        initialized: bool,
    }

    enum CreationInsertMode {
        NotAQuery,
        Insert,
        IgnoreDuplicates,
        ReplaceDuplicates,
    }

    struct StagingSessionFact {
        code: i32,
        session_id: u32,
        timestamp_us: i64,
    }

    struct CreatedTableFact {
        code: i32,
        id: u64,
        version: i64,
        has_version: bool,
        did_nothing: bool,
    }

    struct StagingPopulationFact {
        code: i32,
        affected_rows: i64,
    }

    struct StagingPublicationFact {
        code: i32,
        retry: bool,
    }

    enum AnalyzeBindStatus {
        Bound,
        WrongStatement,
        CatalogError,
        BadBucketCount,
        DuplicateTable,
    }

    struct AnalyzeTableFact {
        code: i32,
        name: TableNameFact,
        database_id: u64,
        table_id: u64,
    }

    struct AnalyzePartitionFact {
        code: i32,
        subpartition_histograms: bool,
    }

    struct AnalyzeColumnInput<'a> {
        name: &'a [u8],
    }

    enum OutlineBindStatus {
        Create,
        Alter,
        Drop,
        WrongStatement,
        CatalogError,
        InvalidHint,
    }

    enum OutlineExecutionStatus {
        Done,
        ServiceError,
        ParameterInSource,
        SignatureMismatch,
        EmptyAlter,
    }

    struct OutlineExecutionResult {
        status: OutlineExecutionStatus,
        code: i32,
    }

    struct OutlineSourceFact {
        code: i32,
        bytes: Vec<u8>,
        parameter: bool,
    }

    struct OutlineTargetInput<'a> {
        database: &'a [u8],
        name: &'a [u8],
        format: bool,
    }

    struct OutlineContentInput<'a> {
        sql: &'a [u8],
        target: &'a [u8],
        sql_id: &'a [u8],
        signature: &'a [u8],
        hint: &'a [u8],
    }

    enum AccessScope {
        Global,
        Database,
        Table,
        Routine,
    }

    enum AccessObject {
        Invalid,
        Wildcard,
        Table,
        Index,
        Procedure,
        Function,
    }

    enum PrivilegeBindStatus {
        Grant,
        Revoke,
        RevokeWarning,
        WrongStatement,
        CatalogError,
        QualifiedWildcard,
        InvalidPrivilege,
        DbScope,
        ObjectScope,
        MissingTable,
        LongName,
        EmptyName,
        InvalidHash,
        UnknownRevokeMember,
        RevokeRootGlobally,
    }

    struct AccessNameFact {
        code: i32,
        database: Vec<u8>,
        name: Vec<u8>,
    }

    struct AccessObjectFact {
        code: i32,
        kind: AccessObject,
        id: u64,
    }

    struct AccessMemberFact {
        code: i32,
        found: bool,
        root: bool,
        id: u64,
    }

    struct AccessCatalogOptions {
        name: Vec<u8>,
        may_create_implicitly: bool,
        allow_missing_table: bool,
    }

    struct AccessTargetInput<'a> {
        scope: AccessScope,
        kind: AccessObject,
        database: &'a [u8],
        name: &'a [u8],
        id: u64,
    }

    struct AccessColumnInput<'a> {
        name: &'a [u8],
        mask: i64,
    }

    struct AccessActorFact {
        code: i32,
        name: Vec<u8>,
        host: Vec<u8>,
    }

    struct AccessActorInput<'a> {
        name: &'a [u8],
        host: &'a [u8],
    }

    struct MembershipMemberFact {
        code: i32,
        found: bool,
        id: u64,
    }

    enum RoleMembershipStatus {
        Bound,
        WrongStatement,
        CatalogError,
        UnknownAccount,
        WarnUnknown,
        Circular,
        EmptyRoles,
        RoleListFull,
    }

    enum RoleCatalogState {
        Found,
        Missing,
        Empty,
    }

    struct RoleCatalogEntry {
        code: i32,
        state: RoleCatalogState,
        id: u64,
        name: Vec<u8>,
        host: Vec<u8>,
        granted: Vec<u64>,
    }

    enum RoleActivationStatus {
        Bound,
        WrongStatement,
        CatalogError,
        UnknownAccount,
        MissingMember,
        MissingRole,
        MissingSessionRole,
        RoleNotGranted,
    }

    struct RoleDiagnostic {
        name: Vec<u8>,
        host: Vec<u8>,
        member_name: Vec<u8>,
        member_host: Vec<u8>,
    }

    struct SessionRoleFact {
        id: u64,
        default_enabled: bool,
    }

    struct SessionRoles {
        code: i32,
        roles: Vec<SessionRoleFact>,
    }

    enum DefaultRoleSelection {
        All,
        None,
        Listed,
    }

    struct PasswordUpdate<'a> {
        account: AccountLookup<'a>,
        password: &'a [u8],
        tls: UserTlsInput<'a>,
        connections_per_hour: u64,
        user_connections: u64,
        modifies_limits: bool,
    }

    struct PasswordWrite {
        code: i32,
        encoding_failed: bool,
    }

    struct UserConnectionLimits {
        connections_per_hour: u32,
        user_connections: u32,
    }

    enum AccountMutationMode {
        CreateRole,
        Drop,
        Rename,
    }

    enum CatalogAccountKind {
        Missing,
        Ordinary,
        Reserved,
        System,
        Invalid,
    }

    struct MutationAccountInput<'a> {
        account: AccountLookup<'a>,
        string_form: bool,
    }

    struct MutationAccountRecord {
        identity_code: i32,
        name: Vec<u8>,
        host: Vec<u8>,
        reserved_restore_name: bool,
        catalog_code: i32,
        kind: CatalogAccountKind,
    }

    struct MutationAccountSnapshot {
        actor_is_system: bool,
        actor_is_valid: bool,
        inner_session: bool,
        accounts: Vec<MutationAccountRecord>,
    }

    struct RenamePair<'a> {
        source: AccountLookup<'a>,
        destination: AccountLookup<'a>,
    }

    struct AccountWriteResult {
        adapter_code: i32,
        service_code: i32,
        failed: Vec<i64>,
    }

    enum AccountMutationStatus {
        Done,
        Unexpected,
        InvalidArgument,
        CatalogError,
        ReservedAccount,
        SystemAccount,
        EmptyRole,
        AccountFailure,
    }

    struct AccountWarning {
        message: Vec<u8>,
    }

    struct AccountMutationResult {
        status: AccountMutationStatus,
        service_code: i32,
        detail: Vec<u8>,
        warnings: Vec<AccountWarning>,
    }

    struct AccountLookup<'a> {
        current: bool,
        name: &'a [u8],
        host: &'a [u8],
    }

    struct AccountCatalogEntry {
        service_code: i32,
        system: bool,
        current_name: Vec<u8>,
        current_host: Vec<u8>,
    }

    struct AccountCatalogSnapshot {
        actor_is_system: bool,
        entries: Vec<AccountCatalogEntry>,
    }

    struct AccountUpdateResult {
        adapter_error: i32,
        all_failed: bool,
        failed: Vec<i64>,
    }

    enum AccountLockStatus {
        Done,
        InternalError,
        ServiceError,
        EmptyName,
        SystemAccount,
        AccountFailure,
        InvalidFailureIndex,
    }

    struct AccountLockDiagnostic<'a> {
        status: AccountLockStatus,
        service_code: i32,
        detail: &'a [u8],
    }

    struct AccountLockResult {
        status: AccountLockStatus,
        service_code: i32,
        detail: Vec<u8>,
    }

    struct CacheLimitsResult {
        code: i32,
        sql_id: usize,
        key_value_name: usize,
    }

    struct CacheNumberResult {
        code: i32,
        value: u64,
    }

    struct CacheDatabaseInput<'a> {
        name: &'a [u8],
    }

    struct CacheDatabaseResult {
        code: i32,
        ids: Vec<u64>,
    }

    enum CacheAction {
        Plans,
        PlanSql,
        Procedures,
        ProcedureSql,
        ProcedureSchema,
        ProceduresInDatabase,
        PreparedStatements,
        Library,
        LibraryNamespace,
        KeyValue,
        DagWarnings,
    }

    struct CacheExecution<'a> {
        action: CacheAction,
        database: u64,
        text: &'a [u8],
        value: u64,
    }

    struct ConfigurationValue {
        code: i32,
        name: Vec<u8>,
        value: Vec<u8>,
        value_capacity: usize,
        comment_capacity: usize,
    }

    struct ConfigurationWrite<'a> {
        name: &'a [u8],
        value: &'a [u8],
        comment: &'a [u8],
        reset: bool,
    }

    enum TransitionOperation {
        Standby,
        Primary,
        Failover,
    }

    struct FreezeResult {
        code: i32,
        pending: bool,
    }

    struct TracepointRequest<'a> {
        number: i64,
        name: &'a [u8],
        occurrence: i64,
        frequency: i64,
        error: i64,
        condition: i64,
    }

    enum ManagementBindStatus {
        Bound,
        WrongStatement,
        EmptyTaskId,
        ManualIoCalibrationUnsupported,
        InvalidTablet,
        MixedTracepointSelectors,
        InvalidTracepointNumber,
        ConfigurationError,
        UnknownParameter,
        InvalidOrganization,
        ConfigTextTooLong,
        CacheResolutionError,
        CacheNamespaceScope,
        CacheFilterScope,
        CacheDatabaseScope,
        InvalidCacheSqlId,
        EmptyCacheName,
        CacheNameTooLong,
    }

    enum ManagementStatus {
        ServiceResult,
        InvalidTaskId,
        TaskIdTooLong,
        MajorFreezePending,
    }

    struct ManagementResult {
        status: ManagementStatus,
        service_code: i32,
    }

    struct ComparisonColumn {
        name: Vec<u8>,
        primary_key: bool,
        generated: bool,
    }

    struct ComparisonSnapshot {
        code: i32,
        current: TableNameFact,
        incoming: TableNameFact,
        identical_columns: bool,
        columns: Vec<ComparisonColumn>,
    }

    enum ComparisonStatus {
        Bound,
        WrongStatement,
        CatalogError,
        DifferentColumns,
        MissingPrimaryKey,
    }

    struct MergeResult {
        code: i32,
        affected_rows: i64,
        conflicts: i64,
    }

    struct MergeRows {
        code: i32,
        rows: i64,
    }

    struct DropIndexCatalogEntry {
        code: i32,
        table: TableNameFact,
        foreign_key_index: Vec<u8>,
        needed_for_foreign_key: bool,
        has_replacement: bool,
    }

    struct RecycleName {
        code: i32,
        name: TableNameFact,
        reserved_database: bool,
    }

    struct RecycleDatabaseId {
        code: i32,
        id: u64,
    }

    struct RecyclePurgeBatch {
        cutoff_us: i64,
        size: i64,
    }

    struct RecyclePurgeWork {
        code: i32,
        available: bool,
    }

    struct RecyclePurgeCount {
        code: i32,
        rows: i64,
    }

    enum TableMutationStatus {
        Bound,
        WrongStatement,
        CatalogError,
        DuplicateTable,
        TooManyTables,
        ProtectedRestoreDestination,
        NoCurrentDatabase,
        PurgeTableFromAnotherDatabase,
        PurgeIndexFromAnotherDatabase,
        EmptyPurgeName,
        NeededForForeignKey,
    }

    enum TablePrivilege {
        Drop,
        Index,
        RenameFrom,
        RenameTo,
        Optimize,
    }

    enum DropObjectType {
        Table,
        TemporaryTable,
        View,
    }

    struct MutationPrivilege<'a> {
        database: &'a [u8],
        table: &'a [u8],
        privilege: TablePrivilege,
    }

    struct DropTableOptions {
        kind: DropObjectType,
        if_exists: bool,
        recycle: bool,
        case_mode: i8,
    }

    struct OptimizeCatalogContext {
        code: i32,
        case_mode: i8,
        comparable_names: bool,
        max_tables: usize,
    }

    struct DropCatalogContext {
        code: i32,
        recycle: bool,
        case_mode: i8,
        comparable_names: bool,
        max_tables: usize,
    }

    struct RenameCatalogContext {
        lock_session: u32,
        session_creation: i64,
    }

    struct TableMutationName {
        code: i32,
        name: TableNameFact,
    }

    struct TableMutationPair {
        code: i32,
        source: TableNameFact,
        destination: TableNameFact,
        source_id: u64,
    }

    struct RenameItem<'a> {
        source: TableNameInput<'a>,
        destination: TableNameInput<'a>,
        source_id: u64,
    }

    struct RenameOptions {
        lock_session: u32,
        session_creation: i64,
        high_priority: bool,
    }

    struct MutationSubmission {
        code: i32,
        schema_id: u64,
        task_id: i64,
        schema_version: i64,
    }

    struct TableNameInput<'a> {
        table: &'a [u8],
        database: &'a [u8],
        has_database: bool,
    }

    struct TableNameFact {
        table: Vec<u8>,
        database: Vec<u8>,
    }

    struct ResolvedTablePair {
        code: i32,
        source: TableNameFact,
        destination: TableNameFact,
        same_table: bool,
        protected_destination: bool,
        defining_user: u64,
    }

    struct TablePair<'a> {
        available: bool,
        source_database: &'a [u8],
        source_table: &'a [u8],
        destination_database: &'a [u8],
        destination_table: &'a [u8],
    }

    struct TableLikeOptions {
        temporary: bool,
        if_not_exists: bool,
        defining_user: u64,
    }

    enum TableCopyStatus {
        Bound,
        WrongStatement,
        CatalogError,
        ProtectedDestination,
        SameTable,
    }

    struct DatabaseNameResult {
        code: i32,
        source: Vec<u8>,
        destination: Vec<u8>,
    }

    struct DefinitionName {
        code: i32,
        name: Vec<u8>,
    }

    struct EncodingLookup<'a> {
        is_charset: bool,
        text: &'a [u8],
    }

    struct EncodingNameFact {
        found: bool,
        supported: bool,
        charset: u16,
        collation: u16,
    }

    struct EncodingFact {
        code: i32,
        found: bool,
        charset: u16,
        collation: u16,
    }

    struct DefinitionOptions {
        change_encoding: bool,
        charset: u16,
        collation: u16,
        change_read_only: bool,
        read_only: bool,
    }

    struct DefinitionConflict {
        previous_charset: u16,
        next_charset: u16,
    }

    struct DatabaseDropFacts {
        code: i32,
        name: Vec<u8>,
        to_recyclebin: bool,
        server_collation: Vec<u8>,
    }

    struct DropResult {
        code: i32,
        affected_rows: i64,
    }

    struct CurrentDatabaseMatch {
        code: i32,
        matches: bool,
    }

    struct DatabaseExecution {
        code: i32,
        update_affected_rows: bool,
        affected_rows: i64,
    }

    struct ForkResult {
        code: i32,
        schema_id: u64,
        first_task_id: i64,
    }

    struct ForkPrivilegeInput<'a> {
        source: &'a [u8],
        destination: &'a [u8],
        available: bool,
    }

    enum DatabaseBindStatus {
        Bound,
        WrongStatement,
        IdentifierTooLong,
        EmptyPurgeName,
        NameRulesError,
        UnknownCharset,
        UnknownCollation,
        ConflictingCharsets,
        CollationMismatch,
    }

    unsafe extern "C++" {
        include!("rust/sql_parser.h");
        include!("rust/sql-command/include/command_services.h");

        #[namespace = "oceanbase::sql::peg"]
        type Node = sql_parser::Node;
        #[namespace = "oceanbase::sql::peg"]
        type TableRowFormat = sql_parser::TableRowFormat;
        #[namespace = "oceanbase::sql::peg"]
        type ColumnPosition = sql_parser::ColumnPosition;
        #[namespace = "oceanbase::sql::peg"]
        type IndexParserProperty<'a> = sql_parser::IndexParserProperty<'a>;
        #[namespace = "oceanbase::sql::peg"]
        type VectorIndexParameter<'a> = sql_parser::VectorIndexParameter<'a>;
        #[namespace = "oceanbase::sql::peg"]
        type Privilege = sql_parser::Privilege;
        #[namespace = "oceanbase::sql::peg"]
        type PrivilegeObject = sql_parser::PrivilegeObject;
        #[namespace = "oceanbase::sql::peg"]
        type ExpressionInfo = sql_parser::ExpressionInfo;

        #[namespace = "oceanbase::sql"]
        type ObExecContext;

        #[namespace = "oceanbase::sql"]
        type ObSQLSessionInfo;
        fn forced_ddl_parallelism(session: &ObSQLSessionInfo) -> DdlParallelismDegree;
        fn ddl_parallelism_enabled(session: &ObSQLSessionInfo) -> DdlParallelismEnabled;

        #[namespace = "oceanbase::sql"]
        type ObResolverParams;

        type ColumnAttributeAdapter;
        fn apply_column_attribute(ctx: Pin<&mut ColumnAttributeAdapter>, effect: ColumnAttributeEffect<'_>) -> i32;
        fn column_literal_context(ctx: &ColumnAttributeAdapter) -> &DefaultLiteralContext;
        fn prepare_column_default(ctx: Pin<&mut ColumnAttributeAdapter>, value: &BoundDefaultValue<'_>) -> PreparedColumnDefault;
        fn stored_column_default_is_null(ctx: &ColumnAttributeAdapter) -> bool;
        fn existing_column_checks(ctx: &ColumnAttributeAdapter) -> ColumnCheckNames;
        fn generate_column_check_name(ctx: &ColumnAttributeAdapter) -> DefinitionName;
        fn apply_column_check(
            ctx: Pin<&mut ColumnAttributeAdapter>, expression: &Node,
            name: &[u8], generated: bool, enforced: bool,
        ) -> i32;

        type DefaultLiteralContext;
        fn default_temporal(ctx: &DefaultLiteralContext, kind: DefaultLiteralKind, text: &[u8]) -> DefaultTemporalResult;
        fn default_float(text: &[u8]) -> DefaultFloatResult;
        fn default_date_unit(name: &[u8], fallback: i64) -> i64;

        fn compare_enum_set_members(collation: i32, left: &[u8], right: &[u8]) -> i32;

        type ComparisonCatalogAdapter;
        fn read_comparison_catalog(
            ctx: &ComparisonCatalogAdapter,
            incoming: TableNameInput<'_>,
            current: TableNameInput<'_>,
            merge: bool,
        ) -> ComparisonSnapshot;

        type MergeSessionAdapter;
        fn merge_in_transaction(session: &MergeSessionAdapter) -> bool;
        fn merge_start_transaction(session: Pin<&mut MergeSessionAdapter>) -> i32;
        fn merge_commit(session: Pin<&mut MergeSessionAdapter>) -> i32;
        fn merge_rollback(session: Pin<&mut MergeSessionAdapter>) -> i32;
        fn merge_count_conflicts(session: Pin<&mut MergeSessionAdapter>, sql: &[u8]) -> MergeRows;
        fn merge_write(session: Pin<&mut MergeSessionAdapter>, sql: &[u8]) -> MergeRows;

        type TableMutationCatalogAdapter;
        fn read_drop_index(
            ctx: &TableMutationCatalogAdapter,
            table: TableNameInput<'_>,
            index: &[u8],
        ) -> DropIndexCatalogEntry;
        fn submit_drop_index(
            ctx: &ObExecContext,
            table: TableNameInput<'_>,
            index: &[u8],
            ddl_sql: &[u8],
        ) -> MutationSubmission;
        fn wait_for_index_drop(ctx: &ObExecContext, task_id: i64) -> i32;

        fn read_recycle_name(
            ctx: &TableMutationCatalogAdapter,
            name: TableNameInput<'_>,
            allow_missing_database: bool,
        ) -> RecycleName;
        fn recycle_current_database(ctx: &TableMutationCatalogAdapter) -> Vec<u8>;
        fn read_recycle_database_id(
            ctx: &TableMutationCatalogAdapter,
            name: &[u8],
        ) -> RecycleDatabaseId;
        fn read_recycled_index_id(ctx: &TableMutationCatalogAdapter, name: &[u8]) -> u64;
        fn read_recycle_purge_batch() -> RecyclePurgeBatch;
        fn restore_recycled_table(
            ctx: &ObExecContext,
            source: TableNameInput<'_>,
            destination: TableNameInput<'_>,
            ddl_sql: &[u8],
        ) -> i32;
        fn purge_recycled_table(
            ctx: &ObExecContext,
            name: &[u8],
            database_id: u64,
            ddl_sql: &[u8],
        ) -> i32;
        fn purge_recycled_index(
            ctx: &ObExecContext,
            name: &[u8],
            database_id: u64,
            index_id: u64,
            ddl_sql: &[u8],
        ) -> i32;
        fn has_recycle_purge_work(batch: RecyclePurgeBatch) -> RecyclePurgeWork;
        fn purge_recycle_batch(
            ctx: &ObExecContext,
            batch: RecyclePurgeBatch,
            ddl_sql: &[u8],
        ) -> RecyclePurgeCount;

        fn optimize_table_context(ctx: &TableMutationCatalogAdapter) -> OptimizeCatalogContext;
        fn drop_table_context(ctx: &TableMutationCatalogAdapter) -> DropCatalogContext;
        fn read_mutation_table(
            ctx: &TableMutationCatalogAdapter,
            name: TableNameInput<'_>,
            truncate: bool,
        ) -> TableMutationName;
        fn read_rename_pair(
            ctx: &TableMutationCatalogAdapter,
            source: TableNameInput<'_>,
            destination: TableNameInput<'_>,
        ) -> TableMutationPair;
        fn read_rename_context(ctx: &TableMutationCatalogAdapter) -> RenameCatalogContext;
        fn write_optimize_tables(
            ctx: &ObExecContext,
            names: &[TableNameInput<'_>],
            mode: i8,
            ddl_sql: &[u8],
        ) -> i32;
        fn submit_drop_tables(
            ctx: &ObExecContext,
            names: &[TableNameInput<'_>],
            options: DropTableOptions,
            ddl_sql: &[u8],
        ) -> MutationSubmission;
        fn submit_truncate_table(
            ctx: &ObExecContext,
            name: TableNameInput<'_>,
            ddl_sql: &[u8],
        ) -> MutationSubmission;
        fn rename_tables(
            ctx: &ObExecContext,
            pairs: &[RenameItem<'_>],
            options: RenameOptions,
            ddl_sql: &[u8],
        ) -> i32;
        fn wait_for_table_change(ctx: &ObExecContext, task_id: i64) -> i32;

        type TableCopyCatalogAdapter;
        fn resolve_copy_tables(
            ctx: &TableCopyCatalogAdapter,
            source: TableNameInput<'_>,
            destination: TableNameInput<'_>,
            like: bool,
        ) -> ResolvedTablePair;
        fn create_table_like(
            ctx: &ObExecContext,
            names: TablePair<'_>,
            options: TableLikeOptions,
            ddl_sql: &[u8],
        ) -> i32;
        fn submit_fork_table(
            ctx: &ObExecContext,
            names: TablePair<'_>,
            ddl_sql: &[u8],
        ) -> ForkResult;

        type DdlWaitAdapter;
        fn observe_ddl_task(
            ctx: Pin<&mut DdlWaitAdapter>,
            task_id: i64,
            retry_task: bool,
        ) -> TaskObservation;
        fn ddl_writes_blocked() -> bool;
        fn ddl_session_interruption(ctx: &DdlWaitAdapter, index_drop: bool) -> i32;
        fn request_ddl_cancel(ctx: &DdlWaitAdapter) -> bool;
        fn ddl_runtime_stopping(ctx: &DdlWaitAdapter) -> bool;
        fn pause_ddl_poll(interval_us: u64);

        fn read_package_target(
            ctx: &ObResolverParams,
            syntax: &Node,
            creating: bool,
        ) -> PackageTargetFact;
        type PackageApplyAdapter;
        fn write_package_definition(ctx: Pin<&mut PackageApplyAdapter>) -> i32;
        fn drop_bound_package(
            ctx: &PackageApplyAdapter,
            database: &[u8],
            name: &[u8],
            body: bool,
        ) -> i32;

        type TriggerDefinitionAdapter;
        fn begin_trigger_definition(ctx: Pin<&mut TriggerDefinitionAdapter>) -> RoutineActorFact;
        fn prepare_trigger_header(
            ctx: Pin<&mut TriggerDefinitionAdapter>,
            header: TriggerHeader<'_>,
        ) -> TriggerTableFact;
        fn prepare_trigger_order(
            ctx: Pin<&mut TriggerDefinitionAdapter>,
            reference: &Node,
            follows: bool,
        ) -> TriggerReferenceFact;
        fn compile_trigger_body(ctx: Pin<&mut TriggerDefinitionAdapter>, body: &Node) -> i32;
        fn read_trigger_drop_target(
            ctx: Pin<&mut TriggerDefinitionAdapter>,
            name: &Node,
        ) -> TriggerDropFact;

        type TriggerApplyAdapter;
        fn publish_trigger(ctx: Pin<&mut TriggerApplyAdapter>) -> TriggerPublishResult;
        fn analyze_trigger_dependencies(ctx: Pin<&mut TriggerApplyAdapter>)
            -> TriggerPublishResult;
        fn publish_trigger_dependencies(
            ctx: Pin<&mut TriggerApplyAdapter>,
            table_version: i64,
            trigger_version: i64,
        ) -> TriggerPublishResult;
        fn drop_bound_trigger(
            ctx: &TriggerApplyAdapter,
            database: &[u8],
            name: &[u8],
            if_exists: bool,
        ) -> i32;

        type RoutineDefinitionAdapter;
        fn begin_routine_definition(ctx: Pin<&mut RoutineDefinitionAdapter>) -> RoutineActorFact;
        fn prepare_routine_header(
            ctx: Pin<&mut RoutineDefinitionAdapter>,
            kind: RoutineKind,
            name: &Node,
            definer: RoutineDefinerInput<'_>,
            internal: bool,
        ) -> i32;
        fn enter_routine_database(ctx: Pin<&mut RoutineDefinitionAdapter>) -> i32;
        fn compile_routine_part(
            ctx: Pin<&mut RoutineDefinitionAdapter>,
            part: RoutinePart,
            syntax: &Node,
        ) -> i32;
        fn restore_routine_database(ctx: Pin<&mut RoutineDefinitionAdapter>) -> i32;

        type RoutineCreationAdapter;
        fn publish_routine(ctx: Pin<&mut RoutineCreationAdapter>) -> RoutineCreateResult;

        type RoutineCatalogAdapter;
        fn read_routine_target(
            ctx: Pin<&mut RoutineCatalogAdapter>,
            qualified_name: &Node,
            kind: RoutineKind,
            alter: bool,
        ) -> RoutineTargetFact;
        fn prepare_routine_alter(
            ctx: Pin<&mut RoutineCatalogAdapter>,
            changes: &[RoutineChange<'_>],
        ) -> i32;

        type RoutineApplyAdapter;
        fn drop_standalone_routine(ctx: &RoutineApplyAdapter, request: RoutineDropInput<'_>)
            -> i32;
        fn alter_standalone_routine(ctx: Pin<&mut RoutineApplyAdapter>) -> i32;

        type ViewDefinitionAdapter;
        fn prepare_view_target(
            ctx: Pin<&mut ViewDefinitionAdapter>,
            table: TableNameInput<'_>,
            operation: ViewOperation,
        ) -> i32;
        fn resolve_view_projection(
            ctx: Pin<&mut ViewDefinitionAdapter>,
            query: &Node,
            aliases: &[ViewAliasInput<'_>],
        ) -> ViewProjection;
        fn assemble_view_schema(
            ctx: Pin<&mut ViewDefinitionAdapter>,
            generate_aliases: bool,
            check: ViewCheckOption,
            needs_drop_privilege: bool,
        ) -> i32;

        type ViewSubmissionAdapter;
        fn write_view_schema(ctx: Pin<&mut ViewSubmissionAdapter>, operation: ViewOperation)
            -> i32;

        type IndexDefinitionAdapter;
        fn load_index_table(
            ctx: Pin<&mut IndexDefinitionAdapter>,
            table: TableNameInput<'_>,
            form: IndexForm,
        ) -> IndexTableResult;
        fn compare_index_qualifier(
            ctx: &IndexDefinitionAdapter,
            qualifier: &[u8],
        ) -> IndexQualifierResult;
        fn lower_index_name(ctx: Pin<&mut IndexDefinitionAdapter>, name: &[u8]) -> i32;
        fn index_name_character_width(bytes: &[u8]) -> usize;
        fn index_name_byte_is_space(byte: u8) -> bool;
        type IndexResolverNames;
        fn resolver_index_name_exists(names: &IndexResolverNames, candidate: &[u8]) -> bool;
        type IndexCatalogNames;
        fn read_catalog_index_name(names: &IndexCatalogNames, candidate: &[u8]) -> IndexNameCatalogFact;
        type IndexMetadataWriter;
        fn apply_index_metadata_step(writer: Pin<&mut IndexMetadataWriter>, step: IndexMetadataStep) -> i32;
        type MockParentRemovalWriter;
        fn read_removed_mock_parent_key(writer: &MockParentRemovalWriter, slot: usize) -> RemovedMockParentKey;
        fn load_mock_parent_for_removal(writer: Pin<&mut MockParentRemovalWriter>, parent: u64) -> i32;
        fn read_mock_parent_keys(writer: &MockParentRemovalWriter, slot: usize) -> Vec<u64>;
        fn retain_mock_parent_keys(writer: Pin<&mut MockParentRemovalWriter>, slot: usize, keys: &[usize]) -> i32;
        fn read_mock_parent_columns(writer: &MockParentRemovalWriter, slot: usize) -> Vec<u64>;
        fn read_mock_parent_key_columns(writer: &MockParentRemovalWriter, slot: usize, key: usize) -> Vec<u64>;
        fn stage_mock_parent_update(
            writer: Pin<&mut MockParentRemovalWriter>, slot: usize, update: MockParentUpdate, columns: &[usize],
        ) -> i32;
        type MockParentDropWriter;
        fn read_mock_parent_drop_key(writer: &MockParentDropWriter, slot: usize) -> MockParentDropKey;
        fn lookup_mock_parent_drop_child(writer: Pin<&mut MockParentDropWriter>, slot: usize) -> MockParentDropChild;
        fn reject_mock_parent_drop(writer: &MockParentDropWriter, reason: MockParentDropRejection) -> i32;
        fn begin_mock_parent_for_drop(writer: Pin<&mut MockParentDropWriter>) -> i32;
        fn add_mock_parent_drop_key(writer: Pin<&mut MockParentDropWriter>, slot: usize) -> i32;
        fn read_mock_parent_drop_columns(writer: &MockParentDropWriter, slot: usize) -> Vec<u64>;
        fn add_mock_parent_drop_column(writer: Pin<&mut MockParentDropWriter>, column: u64) -> i32;
        type CreateBaseCatalog;
        fn prepare_create_base_partitions(catalog: Pin<&mut CreateBaseCatalog>) -> i32;
        fn admit_create_base_constraints(catalog: Pin<&mut CreateBaseCatalog>) -> i32;
        fn reserve_create_base_ids(catalog: Pin<&mut CreateBaseCatalog>, count: usize) -> i32;
        fn install_create_base_identity(catalog: Pin<&mut CreateBaseCatalog>) -> i32;
        fn install_create_base_constraint(catalog: Pin<&mut CreateBaseCatalog>, slot: usize) -> i32;
        type CreateSchemaCatalog;
        fn lock_create_dictionary(catalog: Pin<&mut CreateSchemaCatalog>, slot: usize) -> i32;
        fn stamp_create_schema_version(catalog: Pin<&mut CreateSchemaCatalog>, slot: usize) -> i32;
        fn create_schema_is_vector_delta(catalog: &CreateSchemaCatalog, slot: usize) -> bool;
        fn add_create_vector_jobs(catalog: Pin<&mut CreateSchemaCatalog>, slot: usize) -> i32;
        fn write_create_schema_batch(catalog: Pin<&mut CreateSchemaCatalog>) -> i32;
        type CreateTabletCatalog;
        fn read_create_tablet_facts(catalog: &CreateTabletCatalog, slot: usize) -> CreateTabletFacts;
        fn collect_create_local_tablet(catalog: Pin<&mut CreateTabletCatalog>, slot: usize) -> i32;
        fn queue_create_global_tablet(catalog: Pin<&mut CreateTabletCatalog>, slot: usize) -> i32;
        fn collect_create_origin_version(catalog: Pin<&mut CreateTabletCatalog>, slot: usize) -> i32;
        fn write_create_origin_versions(catalog: Pin<&mut CreateTabletCatalog>) -> i32;
        fn queue_create_local_tablets(catalog: Pin<&mut CreateTabletCatalog>) -> i32;
        fn execute_create_tablets(catalog: Pin<&mut CreateTabletCatalog>) -> i32;
        type CopyBaseCatalog;
        fn clone_copy_base_schema(catalog: Pin<&mut CopyBaseCatalog>) -> CopyBaseSchemaFacts;
        fn reserve_copy_base_ids(catalog: Pin<&mut CopyBaseCatalog>, count: usize) -> i32;
        fn install_copy_base_identity(catalog: Pin<&mut CopyBaseCatalog>) -> CopyBaseIdentity;
        fn bind_copy_base_constraints(catalog: Pin<&mut CopyBaseCatalog>) -> i32;
        fn set_copy_base_kind(catalog: Pin<&mut CopyBaseCatalog>, kind: CopyBaseTargetKind);
        fn publish_copy_base_schema(catalog: Pin<&mut CopyBaseCatalog>) -> i32;
        type CopyAuxiliaryCatalog;
        fn load_copy_aux_indexes(catalog: Pin<&mut CopyAuxiliaryCatalog>) -> CopyAuxiliaryCount;
        fn copy_schema_has_lob(catalog: &CopyAuxiliaryCatalog) -> bool;
        fn reserve_copy_aux_ids(catalog: Pin<&mut CopyAuxiliaryCatalog>, count: usize) -> i32;
        fn lookup_copy_aux_index(catalog: Pin<&mut CopyAuxiliaryCatalog>, slot: usize) -> CopyStoredIndex;
        fn prepare_copy_aux_index(catalog: Pin<&mut CopyAuxiliaryCatalog>) -> CopyIndexRoleFacts;
        fn append_copy_aux_index(catalog: Pin<&mut CopyAuxiliaryCatalog>, role: CopyAuxIndexRole) -> i32;
        fn assemble_copy_domain_indexes(catalog: Pin<&mut CopyAuxiliaryCatalog>) -> i32;
        fn build_copy_aux_lob(catalog: Pin<&mut CopyAuxiliaryCatalog>) -> i32;
        type CreateAuxiliaryCatalog;
        fn read_create_aux_lob(catalog: &CreateAuxiliaryCatalog) -> CreateAuxLobFacts;
        fn reserve_create_aux_ids(catalog: Pin<&mut CreateAuxiliaryCatalog>, count: usize) -> i32;
        fn read_create_aux_index(catalog: &CreateAuxiliaryCatalog, slot: usize) -> CreateAuxIndexFacts;
        fn build_create_aux_index(catalog: Pin<&mut CreateAuxiliaryCatalog>, slot: usize, layout: CreateAuxIndexLayout) -> i32;
        fn build_create_aux_lob(catalog: Pin<&mut CreateAuxiliaryCatalog>, from_index: bool) -> i32;
        type CreateForeignKeyGenerator;
        fn reserve_created_foreign_keys(generator: Pin<&mut CreateForeignKeyGenerator>, count: usize) -> i32;
        fn admit_created_foreign_key_slot(generator: Pin<&mut CreateForeignKeyGenerator>, slot: usize) -> CreateKeyAdmission;
        fn stage_created_foreign_key_mock(generator: Pin<&mut CreateForeignKeyGenerator>) -> i32;
        fn bind_created_foreign_key_columns(generator: Pin<&mut CreateForeignKeyGenerator>) -> i32;
        fn append_created_child_key(generator: Pin<&mut CreateForeignKeyGenerator>) -> i32;
        fn append_created_mock_key(generator: Pin<&mut CreateForeignKeyGenerator>) -> i32;
        fn collect_created_mock_parents(generator: Pin<&mut CreateForeignKeyGenerator>) -> i32;
        fn replace_created_mock_parent(generator: Pin<&mut CreateForeignKeyGenerator>, id: u64) -> CreateKeyAdmission;
        fn append_created_mock_replacement(generator: Pin<&mut CreateForeignKeyGenerator>) -> i32;
        type CreateMockStagingCatalog;
        fn read_previous_create_mock(catalog: Pin<&mut CreateMockStagingCatalog>, id: u64) -> MockStagingPresence;
        fn find_staged_create_mock(catalog: Pin<&mut CreateMockStagingCatalog>) -> MockStagingPresence;
        fn allocate_create_mock(catalog: Pin<&mut CreateMockStagingCatalog>) -> i32;
        fn clone_previous_create_mock(catalog: Pin<&mut CreateMockStagingCatalog>) -> i32;
        fn initialize_new_create_mock(catalog: Pin<&mut CreateMockStagingCatalog>) -> i32;
        fn register_create_mock(catalog: Pin<&mut CreateMockStagingCatalog>) -> i32;
        fn bind_staged_create_mock(catalog: Pin<&mut CreateMockStagingCatalog>) -> i32;
        type MockPublicationCatalog;
        fn prepare_mock_publication(catalog: Pin<&mut MockPublicationCatalog>, slot: usize) -> MockPublicationEntry;
        fn insert_published_mock(catalog: Pin<&mut MockPublicationCatalog>, slot: usize) -> i32;
        fn alter_published_mock(catalog: Pin<&mut MockPublicationCatalog>, slot: usize) -> i32;
        fn replace_published_mock(
            catalog: Pin<&mut MockPublicationCatalog>, slot: usize, previous: u64,
        ) -> MockPublicationChildren;
        fn read_mock_publication_child(
            catalog: Pin<&mut MockPublicationCatalog>, slot: usize, child: usize,
        ) -> MockPublicationVersionTarget;
        fn refresh_mock_publication_version(
            catalog: Pin<&mut MockPublicationCatalog>, id: u64, offline_ddl_allowed: bool,
        ) -> i32;
        type MockParentReplacementWriter;
        fn read_replacement_foreign_key(
            writer: &MockParentReplacementWriter, slot: usize,
        ) -> Vec<u64>;
        fn lookup_replacement_column(
            writer: &MockParentReplacementWriter, column: u64,
        ) -> MockParentReplacementColumn;
        fn read_replacement_primary_key(
            writer: &MockParentReplacementWriter,
        ) -> MockParentReplacementColumns;
        fn read_replacement_index(
            writer: &MockParentReplacementWriter, slot: usize,
        ) -> MockParentReplacementIndex;
        fn stage_replacement_foreign_key(
            writer: Pin<&mut MockParentReplacementWriter>, slot: usize,
            columns: &[u64], unique: bool, index_id: u64,
        ) -> i32;
        fn begin_standalone_index_key(
            ctx: Pin<&mut IndexDefinitionAdapter>,
            column: &IndexColumnInput<'_>,
        ) -> StandaloneIndexKeyStart;
        fn set_standalone_multivalue_storage(ctx: Pin<&mut IndexDefinitionAdapter>);
        fn validate_standalone_vector_type(ctx: &IndexDefinitionAdapter) -> i32;
        fn check_standalone_index_key_catalog(ctx: &IndexDefinitionAdapter) -> i32;
        fn standalone_multivalue_enabled() -> bool;
        fn check_standalone_index_key_domain(
            ctx: Pin<&mut IndexDefinitionAdapter>,
            column: &IndexColumnInput<'_>,
            input: StandaloneIndexDomainCheck,
        ) -> i32;
        fn append_standalone_index_key(ctx: Pin<&mut IndexDefinitionAdapter>, prefix: i32) -> i32;
        fn finish_standalone_vector_key(ctx: Pin<&mut IndexDefinitionAdapter>) -> i32;
        fn report_standalone_index_key_error(
            ctx: &IndexDefinitionAdapter, diagnostic: StandaloneIndexKeyDiagnostic,
        ) -> i32;
        type OrdinaryIndexKeyWriter;
        fn begin_ordinary_index_key(ctx: Pin<&mut OrdinaryIndexKeyWriter>, slot: usize) -> OrdinaryIndexKey;
        fn ordinary_index_schema_column_count(ctx: &OrdinaryIndexKeyWriter) -> i64;
        fn write_ordinary_index_key(ctx: Pin<&mut OrdinaryIndexKeyWriter>, step: OrdinaryIndexKeyWrite) -> i32;
        type IndexKeyStorageWriter;
        fn index_key_max_column_id(ctx: &IndexKeyStorageWriter) -> u64;
        fn spatial_index_column_ids(ctx: &IndexKeyStorageWriter) -> SpatialIndexColumnIds;
        fn remember_spatial_index_column(ctx: Pin<&mut IndexKeyStorageWriter>, slot: usize) -> i32;
        fn write_index_key_storage(ctx: Pin<&mut IndexKeyStorageWriter>, step: IndexKeyStorageWrite) -> i32;
        type IndexTableColumnWriter;
        fn read_physical_index_column(
            ctx: Pin<&mut IndexTableColumnWriter>, role: IndexColumnRole, slot: usize,
        ) -> PhysicalIndexColumn;
        fn append_physical_index_column(
            ctx: Pin<&mut IndexTableColumnWriter>, role: IndexColumnRole, rowkey: bool,
        ) -> i32;
        fn finalize_physical_index_columns(
            ctx: Pin<&mut IndexTableColumnWriter>, step: IndexColumnFinalize,
        ) -> i32;
        fn report_physical_index_column_error(
            ctx: &IndexTableColumnWriter, role: IndexColumnRole, diagnostic: IndexColumnDiagnostic,
        ) -> i32;
        type IndexShadowWriter;
        fn load_index_shadow_source(ctx: Pin<&mut IndexShadowWriter>, source: IndexShadowSource) -> IndexShadowSourceCount;
        fn prepare_index_shadow_name(ctx: Pin<&mut IndexShadowWriter>, slot: usize) -> i32;
        fn read_index_shadow_column(ctx: Pin<&mut IndexShadowWriter>, slot: usize, dependency: bool) -> IndexShadowColumn;
        fn clone_index_shadow_column(ctx: Pin<&mut IndexShadowWriter>) -> i32;
        fn set_index_shadow_attributes(ctx: Pin<&mut IndexShadowWriter>, id: u64) -> i32;
        fn index_shadow_max_column_id(ctx: &IndexShadowWriter) -> u64;
        fn set_index_shadow_max_column_id(ctx: Pin<&mut IndexShadowWriter>, id: u64);
        fn index_shadow_column_is_registered(ctx: &IndexShadowWriter) -> bool;
        fn append_index_shadow_column(ctx: Pin<&mut IndexShadowWriter>, draft: bool, rowkey: bool) -> i32;
        fn index_shadow_error_code(error: IndexShadowError) -> i32;
        fn lower_index_definition_options(
            ctx: Pin<&mut IndexDefinitionAdapter>,
            options: &BoundIndexOptions<'_>,
            use_hash: bool,
        ) -> IndexOptionsResult;
        fn apply_index_build_layout(ctx: Pin<&mut IndexDefinitionAdapter>, layout: IndexBuildLayout) -> i32;
        fn lookup_global_index_target(ctx: Pin<&mut IndexDefinitionAdapter>) -> GlobalIndexTargetResult;
        fn with_global_index_schema(ctx: Pin<&mut IndexDefinitionAdapter>) -> i32;
        type GlobalIndexSchemaWriter;
        fn write_global_index_schema(
            ctx: Pin<&mut GlobalIndexSchemaWriter>, step: GlobalIndexSchemaWrite,
        ) -> i32;
        fn apply_index_build_partition(ctx: Pin<&mut IndexDefinitionAdapter>, partition: &BoundPartition<'_>) -> i32;
        fn set_index_build_existence(ctx: Pin<&mut IndexDefinitionAdapter>, if_not_exists: bool);
        fn apply_index_build_hint(ctx: Pin<&mut IndexDefinitionAdapter>, hint: DdlParallelHint) -> i32;
        fn index_build_is_vector(ctx: &IndexDefinitionAdapter) -> bool;
        fn index_build_is_view(ctx: &IndexDefinitionAdapter) -> bool;
        fn apply_index_finalization(ctx: Pin<&mut IndexDefinitionAdapter>, step: IndexFinalizationStep) -> i32;

        type CreateIndexAdapter;
        fn submit_index_build(ctx: Pin<&mut CreateIndexAdapter>) -> IndexBuildSubmission;
        fn assign_index_identity(ctx: Pin<&mut CreateIndexAdapter>, index_id: u64, version: i64);
        fn wait_for_created_index(
            ctx: &CreateIndexAdapter,
            task_id: i64,
            retry_at_executor: bool,
        ) -> i32;

        type AlterIndexObserverAdapter;
        fn alter_index_interruption(ctx: &AlterIndexObserverAdapter) -> AlterIndexInterruption;
        fn observe_alter_index(ctx: &AlterIndexObserverAdapter) -> IndexBuildObservation;
        fn drop_unfinished_index(ctx: Pin<&mut AlterIndexObserverAdapter>);

        fn resolve_login_account(
            ctx: Pin<&mut ObResolverParams>,
            account: &Node,
        ) -> UserIdentityFact;
        fn check_account_password(ctx: Pin<&mut ObResolverParams>, password: &[u8]) -> i32;
        type DispatchAdapter;
        fn dispatch_create_table_or_view(ctx: Pin<&mut DispatchAdapter>) -> i32;
        fn dispatch_alter_table(ctx: Pin<&mut DispatchAdapter>) -> i32;
        fn dispatch_table_mutation(ctx: Pin<&mut DispatchAdapter>) -> i32;
        fn dispatch_global_variables(ctx: Pin<&mut DispatchAdapter>) -> i32;
        fn dispatch_create_index(ctx: Pin<&mut DispatchAdapter>) -> i32;
        fn dispatch_table_copy(ctx: Pin<&mut DispatchAdapter>) -> i32;
        fn dispatch_table_merge(ctx: Pin<&mut DispatchAdapter>) -> i32;
        fn dispatch_database(ctx: Pin<&mut DispatchAdapter>) -> i32;
        fn dispatch_create_user(ctx: Pin<&mut DispatchAdapter>) -> i32;
        fn dispatch_role_activation(ctx: Pin<&mut DispatchAdapter>) -> i32;
        fn dispatch_account_management(ctx: Pin<&mut DispatchAdapter>) -> i32;
        fn dispatch_password_change(ctx: Pin<&mut DispatchAdapter>) -> i32;
        fn dispatch_account_lock(ctx: Pin<&mut DispatchAdapter>) -> i32;
        fn dispatch_role_membership(ctx: Pin<&mut DispatchAdapter>) -> i32;
        fn dispatch_privilege_change(ctx: Pin<&mut DispatchAdapter>) -> i32;
        fn dispatch_management(ctx: Pin<&mut DispatchAdapter>) -> i32;
        fn dispatch_session_kill(ctx: Pin<&mut DispatchAdapter>) -> i32;
        fn dispatch_table_lock(ctx: Pin<&mut DispatchAdapter>) -> i32;
        fn dispatch_outline(ctx: Pin<&mut DispatchAdapter>) -> i32;
        fn dispatch_create_routine(ctx: Pin<&mut DispatchAdapter>) -> i32;
        fn dispatch_routine_mutation(ctx: Pin<&mut DispatchAdapter>) -> i32;
        fn dispatch_package(ctx: Pin<&mut DispatchAdapter>) -> i32;
        fn dispatch_trigger(ctx: Pin<&mut DispatchAdapter>) -> i32;
        fn dispatch_analyze(ctx: Pin<&mut DispatchAdapter>) -> i32;

        type SessionKillCompiler;
        fn compile_session_kill_target(ctx: Pin<&mut SessionKillCompiler>, target: &Node) -> i32;
        type SessionKillAdapter;
        fn evaluate_session_kill_id(ctx: Pin<&mut SessionKillAdapter>) -> KillSessionId;
        fn read_session_kill_actor(ctx: Pin<&mut SessionKillAdapter>) -> KillSessionActor;
        fn pin_session_kill_target(
            ctx: Pin<&mut SessionKillAdapter>,
            session_id: u32,
        ) -> KillSessionTarget;
        fn terminate_bound_session(
            ctx: Pin<&mut SessionKillAdapter>,
            mode: SessionTerminationMode,
        ) -> i32;

        type TableLockCompiler;
        fn compile_table_lock_target(
            ctx: Pin<&mut TableLockCompiler>,
            table: &Node,
        ) -> CompiledTableLock;
        type TableLockAdapter;
        fn apply_session_table_locks(
            ctx: Pin<&mut TableLockAdapter>,
            targets: &[SessionTableLockTarget],
        ) -> i32;
        fn release_session_table_locks(ctx: Pin<&mut TableLockAdapter>) -> i32;

        type VariableUpdateAdapter;
        fn apply_variable_update(
            ctx: Pin<&mut VariableUpdateAdapter>,
            index: usize,
            scope: VariableUpdateScope,
        ) -> i32;
        fn finish_variable_update(ctx: Pin<&mut VariableUpdateAdapter>) -> i32;

        type AlterTableCompileAdapter;
        fn resolve_alteration_target(
            ctx: Pin<&mut AlterTableCompileAdapter>,
            name: TableNameInput<'_>,
        ) -> TableMutationName;
        fn begin_alteration_actions(ctx: Pin<&mut AlterTableCompileAdapter>) -> i32;
        fn apply_alteration_rename(
            ctx: Pin<&mut AlterTableCompileAdapter>, name: TableNameInput<'_>,
        ) -> i32;
        fn begin_alteration_table_options(ctx: Pin<&mut AlterTableCompileAdapter>) -> TableOptionFacts;
        fn begin_alteration_conversion(ctx: Pin<&mut AlterTableCompileAdapter>);
        fn read_alteration_default_encoding(
            ctx: &AlterTableCompileAdapter, charset: bool,
        ) -> AlterEncodingState;
        fn lookup_alteration_encoding(charset: bool, name: &[u8]) -> AlterEncodingId;
        fn apply_alteration_encoding(
            ctx: Pin<&mut AlterTableCompileAdapter>, charset: bool, id: u16, conversion: bool,
        ) -> i32;
        fn apply_alteration_scalar_option(
            ctx: Pin<&mut AlterTableCompileAdapter>, option: &BoundScalarOption<'_>,
        ) -> i32;
        fn apply_alteration_json_storage(
            ctx: Pin<&mut AlterTableCompileAdapter>, option: &BoundJsonStorage<'_>,
        ) -> i32;
        fn register_alteration_constraint_action(ctx: Pin<&mut AlterTableCompileAdapter>);
        fn existing_alteration_checks(ctx: &AlterTableCompileAdapter) -> Vec<ExistingCheckName>;
        fn generate_alteration_check_name(ctx: &AlterTableCompileAdapter) -> DefinitionName;
        fn apply_alteration_check(
            ctx: Pin<&mut AlterTableCompileAdapter>, expression: &Node,
            name: &[u8], generated: bool, enforced: bool,
        ) -> i32;
        fn apply_alteration_foreign_key(ctx: Pin<&mut AlterTableCompileAdapter>, key: &BoundForeignKey<'_>) -> i32;
        type ForeignKeyColumnReader;
        fn foreign_key_columns_share_name(reader: &ForeignKeyColumnReader, slot: usize) -> bool;
        fn read_foreign_key_column_pair(
            reader: Pin<&mut ForeignKeyColumnReader>, slot: usize,
        ) -> ForeignKeyStoragePair;
        type ReplacementColumnReader;
        fn load_replacement_child(
            reader: Pin<&mut ReplacementColumnReader>, foreign_key: usize,
        ) -> ReplacementColumnLayout;
        fn replacement_has_child_column(reader: &ReplacementColumnReader, slot: usize) -> bool;
        fn replacement_has_parent_name(reader: &ReplacementColumnReader, slot: usize) -> bool;
        fn replacement_columns_share_name(reader: &ReplacementColumnReader, slot: usize) -> bool;
        fn read_replacement_column_pair(
            reader: Pin<&mut ReplacementColumnReader>, slot: usize,
        ) -> ForeignKeyStoragePair;
        type StoredForeignKeyCatalog;
        fn lookup_foreign_key_catalog_name(catalog: Pin<&mut StoredForeignKeyCatalog>) -> ForeignKeyCatalogName;
        fn bind_foreign_key_catalog_reference(
            catalog: Pin<&mut StoredForeignKeyCatalog>, reference: ForeignKeyCatalogReference,
        ) -> i32;
        fn lookup_foreign_key_catalog_parent(
            catalog: Pin<&mut StoredForeignKeyCatalog>, lookup: ForeignKeyCatalogLookup,
        ) -> ForeignKeyCatalogParent;
        type SchemaChangeCatalog;
        fn check_schema_change_ready(catalog: Pin<&mut SchemaChangeCatalog>) -> i32;
        fn initialize_schema_change(catalog: Pin<&mut SchemaChangeCatalog>) -> i32;
        fn read_schema_change_version(catalog: Pin<&mut SchemaChangeCatalog>) -> SchemaChangeVersion;
        fn start_schema_change(catalog: Pin<&mut SchemaChangeCatalog>, version: i64) -> i32;
        fn check_schema_change(catalog: Pin<&mut SchemaChangeCatalog>) -> i32;
        fn generate_schema_change(catalog: Pin<&mut SchemaChangeCatalog>) -> i32;
        fn write_schema_change(catalog: Pin<&mut SchemaChangeCatalog>) -> i32;
        fn schema_change_started(catalog: &SchemaChangeCatalog) -> bool;
        fn before_schema_change_commit(catalog: Pin<&mut SchemaChangeCatalog>) -> i32;
        fn end_schema_change(catalog: Pin<&mut SchemaChangeCatalog>, commit: bool) -> i32;
        fn publish_schema_change(catalog: Pin<&mut SchemaChangeCatalog>) -> i32;
        fn adjust_schema_change_result(catalog: Pin<&mut SchemaChangeCatalog>, code: i32) -> i32;
        type SchemaDependencyCatalog;
        fn read_schema_dependency(catalog: &SchemaDependencyCatalog, slot: usize) -> SchemaDependencyEntry;
        fn read_view_reference(catalog: &SchemaDependencyCatalog, slot: usize) -> ViewReferenceEntry;
        fn load_schema_dependency_versions(
            catalog: Pin<&mut SchemaDependencyCatalog>, kind: SchemaDependencyKind, ids: &[u64],
        ) -> SchemaDependencyBatch;
        fn read_schema_dependency_version(
            catalog: &SchemaDependencyCatalog, kind: SchemaDependencyKind, slot: usize,
        ) -> SchemaDependencyVersion;
        fn read_create_foreign_key_parent(catalog: &SchemaDependencyCatalog, slot: usize) -> CreateForeignKeyParent;
        fn load_replaced_mock_children(catalog: Pin<&mut SchemaDependencyCatalog>, id: u64) -> ReplacedMockChildren;
        fn read_replaced_mock_child(catalog: Pin<&mut SchemaDependencyCatalog>, slot: usize) -> MockChildPresence;
        type ActiveDdlDatabaseCatalog;
        fn lookup_active_ddl_database(catalog: Pin<&mut ActiveDdlDatabaseCatalog>) -> DdlDatabaseEntry;
        fn read_active_ddl_database(catalog: Pin<&mut ActiveDdlDatabaseCatalog>, id: u64) -> DdlDatabaseState;
        type CreateLikeCatalog;
        fn create_like_database_catalog(
            catalog: Pin<&mut CreateLikeCatalog>, side: CreateLikeSide,
        ) -> Pin<&mut ActiveDdlDatabaseCatalog>;
        fn lookup_create_like_table(
            catalog: Pin<&mut CreateLikeCatalog>, side: CreateLikeSide, database: u64,
        ) -> CreateLikeTable;
        fn read_create_like_source(catalog: Pin<&mut CreateLikeCatalog>, id: u64) -> CreateLikeSource;
        type ViewNameCatalog;
        fn lookup_view_mock_parent(catalog: Pin<&mut ViewNameCatalog>) -> ViewMockParent;
        fn lookup_view_target(catalog: Pin<&mut ViewNameCatalog>) -> ViewTargetLookup;
        fn may_replace_system_view(catalog: &ViewNameCatalog) -> bool;
        type ViewGenerationCatalog;
        fn allocate_view_identity(catalog: Pin<&mut ViewGenerationCatalog>) -> ViewGenerationId;
        fn stage_view_schema(catalog: Pin<&mut ViewGenerationCatalog>, id: u64) -> i32;
        fn expand_view_definition(catalog: Pin<&mut ViewGenerationCatalog>) -> i32;
        fn load_view_privileges(catalog: Pin<&mut ViewGenerationCatalog>, id: u64) -> ViewCatalogCount;
        fn stage_view_privilege(catalog: Pin<&mut ViewGenerationCatalog>, slot: usize) -> i32;
        fn view_trigger_count(catalog: &ViewGenerationCatalog) -> usize;
        fn load_view_trigger(catalog: Pin<&mut ViewGenerationCatalog>, slot: usize) -> ViewTriggerLookup;
        fn stage_view_trigger(catalog: Pin<&mut ViewGenerationCatalog>) -> i32;
        fn view_dependent_count(catalog: &ViewGenerationCatalog) -> usize;
        fn view_dependent_id(catalog: &ViewGenerationCatalog, slot: usize) -> ViewDependentId;
        fn load_dependent_view(catalog: Pin<&mut ViewGenerationCatalog>, id: u64) -> ViewDependentLookup;
        fn stage_dependent_view(catalog: Pin<&mut ViewGenerationCatalog>) -> i32;
        type ViewPersistenceCatalog;
        fn view_write_trigger_count(catalog: &ViewPersistenceCatalog) -> ViewCatalogCount;
        fn remove_view_trigger(catalog: Pin<&mut ViewPersistenceCatalog>, slot: usize) -> i32;
        fn view_write_dependent_count(catalog: &ViewPersistenceCatalog) -> ViewCatalogCount;
        fn invalidate_view_dependent(catalog: Pin<&mut ViewPersistenceCatalog>, slot: usize) -> i32;
        fn view_write_old_privilege_count(catalog: &ViewPersistenceCatalog) -> ViewCatalogCount;
        fn remove_view_privilege(catalog: Pin<&mut ViewPersistenceCatalog>, slot: usize) -> i32;
        fn remove_original_view(catalog: Pin<&mut ViewPersistenceCatalog>) -> i32;
        fn create_catalog_view(catalog: Pin<&mut ViewPersistenceCatalog>) -> i32;
        fn view_write_dependency_count(catalog: &ViewPersistenceCatalog) -> ViewCatalogCount;
        fn insert_view_dependency(catalog: Pin<&mut ViewPersistenceCatalog>, slot: usize) -> i32;
        fn view_write_new_privilege_count(catalog: &ViewPersistenceCatalog) -> ViewCatalogCount;
        fn retarget_view_privilege(catalog: Pin<&mut ViewPersistenceCatalog>, slot: usize) -> ViewPrivilegeGroups;
        fn restore_view_privilege(catalog: Pin<&mut ViewPersistenceCatalog>, slot: usize, grantable: bool) -> i32;
        fn view_definition_state(catalog: &ViewPersistenceCatalog) -> ViewDefinitionState;
        fn view_catalog_last_version(catalog: Pin<&mut ViewPersistenceCatalog>) -> ViewCatalogVersion;
        fn record_view_original_version(catalog: Pin<&mut ViewPersistenceCatalog>, version: i64) -> i32;
        type CreatePrefetchCatalog;
        fn read_prefetch_database_id(catalog: Pin<&mut CreatePrefetchCatalog>, slot: usize) -> PrefetchDatabaseId;
        fn read_prefetch_database_state(catalog: Pin<&mut CreatePrefetchCatalog>, database: u64) -> PrefetchDatabaseState;
        fn read_prefetch_table(catalog: Pin<&mut CreatePrefetchCatalog>, slot: usize, database: u64) -> PrefetchTable;
        fn read_prefetch_mock_parent(catalog: Pin<&mut CreatePrefetchCatalog>, slot: usize, database: u64) -> PrefetchDatabaseId;
        fn read_prefetch_parent(catalog: &CreatePrefetchCatalog, slot: usize) -> PrefetchParent;
        fn set_prefetch_child_database(catalog: Pin<&mut CreatePrefetchCatalog>, database: u64);
        fn set_prefetch_existing_table(catalog: Pin<&mut CreatePrefetchCatalog>, id: u64, version: i64);
        fn set_prefetch_parent(catalog: Pin<&mut CreatePrefetchCatalog>, slot: usize, database: u64, has_table: bool, table: u64);
        type ForeignKeyDropReader;
        fn read_foreign_key_drop_entry(reader: &ForeignKeyDropReader, slot: usize) -> ForeignKeyDropEntry<'_>;
        fn read_foreign_key_drop_child_column(reader: &ForeignKeyDropReader, key: usize, slot: usize) -> u64;
        fn read_foreign_key_drop_action(reader: &ForeignKeyDropReader, slot: usize) -> ForeignKeyDropAction<'_>;
        fn read_foreign_key_dropped_column(reader: &ForeignKeyDropReader, slot: usize) -> u64;
        fn catalog_constraint_names_equal(left: &[u8], right: &[u8]) -> bool;
        type ForeignKeyProjectionCatalog;
        fn read_foreign_key_projection_column(
            catalog: &ForeignKeyProjectionCatalog, side: ForeignKeyProjectionSide, slot: usize,
        ) -> ForeignKeyProjectionColumn;
        fn append_foreign_key_projection_column(
            catalog: Pin<&mut ForeignKeyProjectionCatalog>, side: ForeignKeyProjectionSide, id: u64,
        ) -> i32;
        type ForeignKeyNameCatalog;
        fn foreign_key_name_timestamp() -> i64;
        fn publish_and_reserve_foreign_key_name(
            catalog: Pin<&mut ForeignKeyNameCatalog>,
            name: &[u8], reservation: ForeignKeyNameReservation,
        ) -> ForeignKeyNameReservationResult;
        type ForeignKeyBindingCatalog;
        fn bind_self_foreign_key_parent(catalog: Pin<&mut ForeignKeyBindingCatalog>) -> i32;
        fn lookup_foreign_key_parent(catalog: Pin<&mut ForeignKeyBindingCatalog>) -> ForeignKeyParentLookup;
        fn read_foreign_key_checks(catalog: &ForeignKeyBindingCatalog) -> bool;
        fn mark_foreign_key_mock_parent(catalog: Pin<&mut ForeignKeyBindingCatalog>);
        fn foreign_key_child_is_user_table(catalog: &ForeignKeyBindingCatalog) -> bool;
        fn foreign_key_parent_is_user_table(catalog: &ForeignKeyBindingCatalog) -> bool;
        fn track_foreign_key_mock_parent(catalog: Pin<&mut ForeignKeyBindingCatalog>) -> i32;
        fn validate_bound_foreign_key_types(catalog: &ForeignKeyBindingCatalog) -> i32;
        fn select_bound_foreign_key_index(catalog: Pin<&mut ForeignKeyBindingCatalog>) -> ForeignKeyParentIndex;
        fn track_foreign_key_named_parent(catalog: Pin<&mut ForeignKeyBindingCatalog>) -> i32;
        fn validate_bound_foreign_key_actions(catalog: &ForeignKeyBindingCatalog) -> i32;
        type ForeignKeyIndexCatalog;
        fn read_foreign_key_primary_key(catalog: Pin<&mut ForeignKeyIndexCatalog>) -> ForeignKeyIndexFacts;
        fn count_foreign_key_indexes(catalog: Pin<&mut ForeignKeyIndexCatalog>) -> ForeignKeyIndexCount;
        fn read_foreign_key_index(
            catalog: Pin<&mut ForeignKeyIndexCatalog>, slot: usize, unique_only: bool,
        ) -> ForeignKeyIndexFacts;
        fn foreign_key_index_column(catalog: &ForeignKeyIndexCatalog, slot: usize) -> &[u8];
        fn foreign_key_column_names_equal(left: &[u8], right: &[u8]) -> bool;
        type ForeignKeyActionCatalog;
        fn read_foreign_key_action_column(catalog: &ForeignKeyActionCatalog, slot: usize) -> ForeignKeyActionColumn;
        fn read_foreign_key_generated_base(catalog: &ForeignKeyActionCatalog, column: u64) -> ForeignKeyGeneratedBase;
        fn drop_alteration_foreign_key(ctx: Pin<&mut AlterTableCompileAdapter>, name: &[u8]) -> i32;
        fn drop_alteration_check(ctx: Pin<&mut AlterTableCompileAdapter>, name: &[u8]) -> AlterCheckResult;
        fn change_alteration_check_enforcement(
            ctx: Pin<&mut AlterTableCompileAdapter>, name: &[u8], enforced: bool,
        ) -> AlterCheckResult;
        fn lookup_alteration_constraint(
            ctx: &AlterTableCompileAdapter, name: &[u8], lookup: ConstraintLookupKind,
        ) -> AlterConstraintMatches;
        fn register_alteration_index_addition(ctx: Pin<&mut AlterTableCompileAdapter>);
        fn apply_alteration_index_mutation(
            ctx: Pin<&mut AlterTableCompileAdapter>,
            mutation: &BoundIndexMutation<'_>,
        ) -> i32;
        fn apply_alteration_primary_key(
            ctx: Pin<&mut AlterTableCompileAdapter>, mutation: &BoundPrimaryMutation<'_>,
        ) -> i32;
        type AlterPrimaryKeyWriter;
        fn read_alteration_primary_facts(writer: &AlterPrimaryKeyWriter) -> AlterPrimaryFacts;
        fn read_alteration_primary_vector_info(writer: &AlterPrimaryKeyWriter) -> PrimaryKeyCatalogBool;
        fn begin_alteration_primary_key(writer: Pin<&mut AlterPrimaryKeyWriter>, replace: bool) -> i32;
        fn prepare_alteration_primary_member(
            writer: Pin<&mut AlterPrimaryKeyWriter>, name: &[u8],
        ) -> AlterPrimaryMember;
        fn append_alteration_primary_member(writer: Pin<&mut AlterPrimaryKeyWriter>) -> i32;
        fn submit_alteration_primary_key(writer: Pin<&mut AlterPrimaryKeyWriter>) -> i32;
        fn submit_alteration_primary_drop(writer: Pin<&mut AlterPrimaryKeyWriter>) -> i32;
        fn report_alteration_primary_error(
            writer: &AlterPrimaryKeyWriter, diagnostic: PrimaryChangeDiagnostic,
        ) -> i32;
        fn report_alteration_primary_column_error(
            writer: &AlterPrimaryKeyWriter, diagnostic: PrimaryKeyDiagnostic,
        ) -> i32;
        type IndexKeyCatalog;
        fn read_index_key_member(catalog: &IndexKeyCatalog, slot: usize) -> IndexKeyMemberFact;
        fn read_index_key_bytes(catalog: &IndexKeyCatalog, slot: usize) -> CreationKeyLength;
        type PrimaryKeyExecutionCatalog;
        fn read_execution_primary_vector_info(catalog: &PrimaryKeyExecutionCatalog) -> PrimaryKeyCatalogBool;
        fn read_execution_primary_foreign_key(
            catalog: &PrimaryKeyExecutionCatalog, index: usize,
        ) -> PrimaryForeignKeyFact;
        fn read_execution_primary_child_rowkey(
            catalog: &PrimaryKeyExecutionCatalog, foreign_key: usize, column: usize,
        ) -> PrimaryKeyCatalogBool;
        type MovedConstraintCatalog;
        fn lookup_moved_constraint_name(
            catalog: Pin<&mut MovedConstraintCatalog>, foreign_key: bool, slot: usize,
        ) -> CatalogConstraintLookup;
        type CreatedConstraintCatalog;
        fn created_constraint_name_is_empty(catalog: &CreatedConstraintCatalog, slot: usize) -> bool;
        fn lookup_created_constraint_name(
            catalog: Pin<&mut CreatedConstraintCatalog>, slot: usize,
        ) -> CatalogConstraintLookup;
        type CopiedConstraintCatalog;
        fn generate_copied_constraint_name(catalog: Pin<&mut CopiedConstraintCatalog>, slot: usize) -> i32;
        fn copied_constraint_matches_previous(catalog: &CopiedConstraintCatalog, slot: usize) -> bool;
        fn lookup_copied_constraint_name(catalog: Pin<&mut CopiedConstraintCatalog>) -> CatalogConstraintLookup;
        fn apply_copied_constraint(catalog: Pin<&mut CopiedConstraintCatalog>, slot: usize) -> i32;
        type AlterConstraintCatalog;
        fn read_alter_constraint_entry(
            catalog: &AlterConstraintCatalog, pending: bool, slot: usize,
        ) -> CatalogConstraintEntry<'_>;
        fn read_dropped_check_column(catalog: &AlterConstraintCatalog, slot: usize) -> u64;
        fn lookup_alter_constraint_name(
            catalog: Pin<&mut AlterConstraintCatalog>, slot: usize,
        ) -> CatalogConstraintLookup;
        fn apply_alter_constraint_identity(
            catalog: Pin<&mut AlterConstraintCatalog>, pending: usize, stored: usize,
        );
        type CheckRefillCatalog;
        type CheckRefillWriter;
        fn read_stored_check(catalog: &CheckRefillCatalog, slot: usize) -> StoredCheckFact;
        fn stored_check_kind(writer: &CheckRefillWriter, slot: usize) -> StoredCheckKind;
        fn read_stored_check_references(writer: Pin<&mut CheckRefillWriter>, slot: usize) -> CheckReferenceCount;
        fn check_references_new_column(writer: &CheckRefillWriter) -> bool;
        fn find_stored_check_column(writer: &CheckRefillWriter, reference: usize) -> CheckCatalogColumn;
        fn store_stored_check_ids(writer: Pin<&mut CheckRefillWriter>, slot: usize, ids: &[u64]) -> i32;
        fn refill_stored_not_null(writer: Pin<&mut CheckRefillWriter>, slot: usize) -> i32;
        type CheckRenameCatalog;
        fn read_check_rename_reference(catalog: &CheckRenameCatalog, slot: usize) -> CheckRenameReference;
        fn bind_check_rename_column(catalog: &CheckRenameCatalog, slot: usize) -> i32;
        type CheckRenameWriter;
        fn stored_check_has_expression(writer: &CheckRenameWriter, slot: usize) -> bool;
        fn stored_check_matches_drop(writer: &CheckRenameWriter, slot: usize, dropped: usize) -> bool;
        fn rebuild_renamed_check(writer: Pin<&mut CheckRenameWriter>, slot: usize) -> CheckRenameStatus;
        fn apply_renamed_check(writer: Pin<&mut CheckRenameWriter>, slot: usize) -> i32;
        fn persist_renamed_check(writer: &CheckRenameWriter, slot: usize) -> i32;
        #[namespace = "oceanbase::sql"]
        type ObRawExpr;
        fn read_ddl_expression_arity(expr: &ObRawExpr) -> i64;
        fn read_ddl_expression_child(expr: &ObRawExpr, slot: usize) -> *const ObRawExpr;
        fn classify_ddl_expression_function(expr: &ObRawExpr) -> DdlExpressionFunction;
        fn read_ddl_system_function_purity(expr: &ObRawExpr) -> DdlExpressionPurity;
        type GeneratedOperatorTreeReader;
        fn generated_operator_root(reader: &GeneratedOperatorTreeReader) -> *mut ObRawExpr;
        unsafe fn read_generated_operator_child(expr: *mut ObRawExpr, slot: usize) -> *mut ObRawExpr;
        unsafe fn read_generated_operator_policy(expr: *mut ObRawExpr) -> GeneratedPurityResult;
        type CheckExpressionBinder;
        type CheckDefinitionInstaller;
        fn initialize_check_definition(installer: Pin<&mut CheckDefinitionInstaller>, name: &[u8]) -> i32;
        fn bind_new_check_definition(installer: Pin<&mut CheckDefinitionInstaller>) -> CheckDefinitionExpression;
        fn publish_check_definition(installer: Pin<&mut CheckDefinitionInstaller>, flags: &BoundCheckFlags) -> i32;
        type CheckRollbackWriter;
        fn prepare_check_rollback(writer: Pin<&mut CheckRollbackWriter>, added: bool) -> i32;
        fn refresh_check_rollback(writer: Pin<&mut CheckRollbackWriter>) -> CheckRollbackRefresh;
        fn drop_added_check_rollback(writer: Pin<&mut CheckRollbackWriter>) -> i32;
        fn restore_check_rollback(
            writer: Pin<&mut CheckRollbackWriter>, enabled: ConstraintRollbackFlag,
            relied: ConstraintRollbackFlag, validated: ConstraintRollbackFlag,
        ) -> i32;
        fn before_submit_check_rollback(writer: Pin<&mut CheckRollbackWriter>);
        fn submit_check_rollback(writer: Pin<&mut CheckRollbackWriter>) -> i32;
        type CheckValidationReader;
        fn prepare_check_validation(reader: Pin<&mut CheckValidationReader>, predicate: &[u8]) -> i32;
        fn before_check_validation_query(reader: Pin<&mut CheckValidationReader>);
        fn query_check_validation(reader: Pin<&mut CheckValidationReader>) -> CheckValidationRow;
        type CheckValidationPublisher;
        fn copy_check_validation_publication(
            publisher: Pin<&mut CheckValidationPublisher>, assign_id: bool, id: u64,
        ) -> CheckPublicationPreparation;
        fn select_check_publication_constraint(
            publisher: Pin<&mut CheckValidationPublisher>, slot: usize,
        ) -> CheckPublicationConstraint;
        fn prepare_check_publication_timeout(publisher: &CheckValidationPublisher) -> i32;
        fn publish_hidden_check_validation(publisher: Pin<&mut CheckValidationPublisher>) -> CheckPublicationObject;
        fn prepare_named_check_publication(publisher: Pin<&mut CheckValidationPublisher>) -> CheckPublicationColumn;
        fn mark_check_publication_column_not_null(publisher: Pin<&mut CheckValidationPublisher>, id: u64) -> i32;
        fn refresh_named_check_publication(publisher: Pin<&mut CheckValidationPublisher>) -> CheckPublicationObject;
        fn read_check_publication_nullability(publisher: &CheckValidationPublisher, id: u64) -> CheckPublicationNullability;
        fn before_named_check_publication(publisher: &CheckValidationPublisher);
        fn publish_named_check_validation(publisher: Pin<&mut CheckValidationPublisher>) -> i32;
        type ConstraintDiagnosticWriter;
        fn prepare_constraint_diagnostic(
            writer: Pin<&mut ConstraintDiagnosticWriter>, task: ConstraintDiagnosticTask,
        ) -> i32;
        fn write_constraint_admin_diagnostic(writer: Pin<&mut ConstraintDiagnosticWriter>, success: bool) -> i32;
        fn write_constraint_client_diagnostic(
            writer: Pin<&mut ConstraintDiagnosticWriter>, message: ConstraintDiagnosticMessage,
        ) -> i32;
        fn submit_constraint_diagnostic(writer: &ConstraintDiagnosticWriter) -> i32;
        type ConstraintLifecycle;
        fn constraint_schema_service_available(task: &ConstraintLifecycle) -> bool;
        fn constraint_ddl_service_started(task: &ConstraintLifecycle) -> bool;
        fn stop_constraint_lifecycle_retry(task: Pin<&mut ConstraintLifecycle>);
        fn refresh_constraint_lifecycle_status(task: Pin<&mut ConstraintLifecycle>) -> i32;
        fn refresh_constraint_lifecycle_schema(task: Pin<&mut ConstraintLifecycle>) -> i32;
        fn read_constraint_source_table(task: &ConstraintLifecycle) -> ConstraintSourceTable;
        fn may_retry_constraint_catalog(task: &ConstraintLifecycle, code: i32) -> bool;
        fn mark_constraint_catalog_failure(task: Pin<&mut ConstraintLifecycle>, code: i32);
        fn read_constraint_lifecycle_stage(task: &ConstraintLifecycle) -> ConstraintLifecycleStage;
        fn run_constraint_wait_stage(task: Pin<&mut ConstraintLifecycle>) -> i32;
        fn run_constraint_validation_stage(task: Pin<&mut ConstraintLifecycle>) -> i32;
        fn read_constraint_publication_kind(task: &ConstraintLifecycle) -> ConstraintValidationRequest;
        fn publish_constraint_stage(task: Pin<&mut ConstraintLifecycle>, kind: ConstraintValidationRequest) -> i32;
        fn after_constraint_publication(task: &ConstraintLifecycle);
        fn finish_constraint_publication(task: Pin<&mut ConstraintLifecycle>, code: i32) -> i32;
        fn run_constraint_failure_stage(task: Pin<&mut ConstraintLifecycle>) -> i32;
        fn run_constraint_success_stage(task: Pin<&mut ConstraintLifecycle>) -> i32;
        type ConstraintValidationProgress;
        fn read_constraint_validation_reply(progress: &ConstraintValidationProgress) -> ConstraintValidationReply;
        fn record_constraint_validation_result(progress: Pin<&mut ConstraintValidationProgress>, code: i32);
        fn may_retry_constraint_validation(progress: Pin<&mut ConstraintValidationProgress>, code: i32) -> bool;
        fn reset_constraint_validation_retry(progress: Pin<&mut ConstraintValidationProgress>);
        fn read_constraint_validation_timing(progress: &ConstraintValidationProgress) -> ConstraintValidationTiming;
        fn clear_constraint_validation_request(progress: Pin<&mut ConstraintValidationProgress>);
        fn submit_constraint_validation_request(
            progress: Pin<&mut ConstraintValidationProgress>, request: ConstraintValidationRequest,
        ) -> i32;
        fn after_constraint_validation_submit(progress: &ConstraintValidationProgress);
        fn persist_constraint_validation_transition(
            progress: Pin<&mut ConstraintValidationProgress>, transition: ConstraintValidationTransition, code: i32,
        ) -> i32;
        type ConstraintLockRelease;
        fn open_constraint_lock_catalog(release: Pin<&mut ConstraintLockRelease>) -> i32;
        fn read_constraint_lock_table(
            release: Pin<&mut ConstraintLockRelease>, target: ConstraintLockTarget, id: u64,
        ) -> ConstraintLockTable;
        fn count_constraint_lock_dependencies(release: &ConstraintLockRelease) -> usize;
        fn read_constraint_lock_dependency(release: &ConstraintLockRelease, slot: usize) -> ConstraintLockDependency;
        fn prepare_constraint_lock_timeout(release: Pin<&mut ConstraintLockRelease>, partition_count: i64) -> i32;
        fn begin_constraint_lock_release(release: Pin<&mut ConstraintLockRelease>) -> i32;
        fn prepare_constraint_lock_owner(release: Pin<&mut ConstraintLockRelease>) -> i32;
        fn unlock_constraint_table(release: Pin<&mut ConstraintLockRelease>, target: ConstraintLockTarget) -> i32;
        fn end_constraint_lock_release(release: Pin<&mut ConstraintLockRelease>, commit: bool) -> i32;
        type ConstraintTerminal;
        fn rollback_terminal_constraint(task: Pin<&mut ConstraintTerminal>) -> i32;
        fn after_terminal_constraint_rollback(task: Pin<&mut ConstraintTerminal>);
        fn cleanup_terminal_constraint(task: Pin<&mut ConstraintTerminal>) -> i32;
        fn release_terminal_constraint_snapshot(task: Pin<&mut ConstraintTerminal>, version: i64) -> i32;
        fn release_terminal_constraint_locks(task: Pin<&mut ConstraintTerminal>) -> i32;
        fn report_terminal_constraint(task: Pin<&mut ConstraintTerminal>) -> i32;
        fn after_terminal_constraint_report(task: Pin<&mut ConstraintTerminal>);
        fn remove_terminal_constraint_record(task: Pin<&mut ConstraintTerminal>) -> i32;
        fn stop_terminal_constraint_retry(task: Pin<&mut ConstraintTerminal>);
        fn notify_terminal_constraint_parent(task: Pin<&mut ConstraintTerminal>);
        type ConstraintSnapshot;
        fn open_constraint_snapshot_catalog(snapshot: Pin<&mut ConstraintSnapshot>) -> i32;
        fn read_constraint_snapshot_table(
            snapshot: Pin<&mut ConstraintSnapshot>, table_id: u64,
        ) -> ConstraintSnapshotTable;
        fn append_constraint_snapshot_tablets(snapshot: Pin<&mut ConstraintSnapshot>, table_id: u64) -> i32;
        fn convert_constraint_snapshot_version(snapshot: Pin<&mut ConstraintSnapshot>, version: i64) -> i32;
        fn constraint_snapshot_service_ready(snapshot: &ConstraintSnapshot) -> bool;
        fn acquire_constraint_snapshot(snapshot: Pin<&mut ConstraintSnapshot>) -> i32;
        fn release_constraint_snapshot_tablets(snapshot: Pin<&mut ConstraintSnapshot>, version: i64) -> i32;
        type ConstraintSnapshotWait;
        fn constraint_snapshot_wait_ready(wait: &ConstraintSnapshotWait) -> bool;
        fn init_constraint_snapshot_wait(wait: Pin<&mut ConstraintSnapshotWait>) -> i32;
        fn poll_constraint_snapshot(wait: Pin<&mut ConstraintSnapshotWait>) -> ConstraintSnapshotVersion;
        fn after_constraint_snapshot_wait(wait: &ConstraintSnapshotWait);
        fn begin_constraint_snapshot_wait(wait: Pin<&mut ConstraintSnapshotWait>) -> i32;
        fn persist_constraint_snapshot(
            wait: Pin<&mut ConstraintSnapshotWait>, version: i64,
        ) -> ConstraintSnapshotVersion;
        fn hold_waited_constraint_snapshot(wait: Pin<&mut ConstraintSnapshotWait>, version: i64) -> i32;
        fn reset_constraint_snapshot_wait(wait: Pin<&mut ConstraintSnapshotWait>);
        fn finish_constraint_snapshot_wait(wait: Pin<&mut ConstraintSnapshotWait>, commit: bool) -> i32;
        fn record_waited_constraint_snapshot(wait: Pin<&mut ConstraintSnapshotWait>, version: i64);
        fn transition_constraint_snapshot_wait(
            wait: Pin<&mut ConstraintSnapshotWait>, validate: bool, code: i32,
        ) -> i32;
        type ForeignKeyValidationCatalog;
        fn read_foreign_key_validation_table(
            catalog: Pin<&mut ForeignKeyValidationCatalog>, side: ForeignKeyValidationSide, id: u64,
        ) -> ForeignKeyValidationObject;
        fn read_foreign_key_validation_database(
            catalog: Pin<&mut ForeignKeyValidationCatalog>, side: ForeignKeyValidationSide, id: u64,
        ) -> ForeignKeyValidationObject;
        fn read_foreign_key_validation_key(
            catalog: Pin<&mut ForeignKeyValidationCatalog>, id: i64,
        ) -> ForeignKeyValidationKey;
        type ForeignKeyValidationPublisher;
        fn prepare_foreign_key_publication(
            publisher: Pin<&mut ForeignKeyValidationPublisher>,
        ) -> ForeignKeyPublicationPreparation;
        fn prepare_foreign_key_publication_timeout(publisher: &ForeignKeyValidationPublisher) -> i32;
        fn before_foreign_key_publication(publisher: &ForeignKeyValidationPublisher);
        fn mark_foreign_key_validated(publisher: Pin<&mut ForeignKeyValidationPublisher>);
        fn refresh_foreign_key_publication_name(publisher: Pin<&mut ForeignKeyValidationPublisher>) -> i32;
        fn publish_named_foreign_key_validation(publisher: Pin<&mut ForeignKeyValidationPublisher>) -> i32;
        fn publish_hidden_foreign_key_validation(publisher: Pin<&mut ForeignKeyValidationPublisher>) -> i32;
        type ForeignKeyValidationRollback;
        fn copy_foreign_key_validation_rollback(rollback: Pin<&mut ForeignKeyValidationRollback>) -> i32;
        fn refresh_foreign_key_rollback_name(
            rollback: Pin<&mut ForeignKeyValidationRollback>,
        ) -> ForeignKeyRollbackRefresh;
        fn read_foreign_key_rollback_state(rollback: &ForeignKeyValidationRollback) -> ConstraintRollbackState;
        fn prepare_foreign_key_rollback_drop(rollback: Pin<&mut ForeignKeyValidationRollback>) -> i32;
        fn restore_foreign_key_rollback_flags(
            rollback: Pin<&mut ForeignKeyValidationRollback>, enabled: ConstraintRollbackFlag,
            relied: ConstraintRollbackFlag, validated: ConstraintRollbackFlag,
        ) -> i32;
        fn before_foreign_key_rollback_timeout(rollback: &ForeignKeyValidationRollback);
        fn prepare_foreign_key_rollback_timeout(rollback: &ForeignKeyValidationRollback) -> i32;
        fn mark_foreign_key_rollback_internal(rollback: Pin<&mut ForeignKeyValidationRollback>);
        fn read_check_reference(binder: &CheckExpressionBinder, slot: usize) -> CheckExpressionReference;
        fn check_function_purity(binder: Pin<&mut CheckExpressionBinder>, slot: usize) -> CheckFunctionPurity;
        fn link_check_function_argument(binder: Pin<&mut CheckExpressionBinder>, previous: usize) -> i32;
        fn bind_check_function(binder: Pin<&mut CheckExpressionBinder>, slot: usize) -> i32;
        fn select_check_column(binder: Pin<&mut CheckExpressionBinder>, slot: usize) -> CheckExpressionColumn;
        fn bind_selected_check_column(binder: Pin<&mut CheckExpressionBinder>, slot: usize) -> i32;
        fn publish_check_column_ids(binder: Pin<&mut CheckExpressionBinder>, ids: &[u64]) -> i32;
        fn formalize_check_expression(binder: Pin<&mut CheckExpressionBinder>) -> CheckExpressionType;
        fn store_check_expression(binder: Pin<&mut CheckExpressionBinder>) -> i32;
        fn publish_check_references(binder: Pin<&mut CheckExpressionBinder>) -> i32;
        fn report_check_expression_error(binder: &CheckExpressionBinder, diagnostic: CheckExpressionDiagnostic,
            slot: usize) -> i32;
        type SkipIndexColumns;
        fn read_skip_index_column(columns: &SkipIndexColumns, slot: usize) -> SkipIndexColumnFacts;
        fn read_skip_index_size(columns: &SkipIndexColumns, slot: usize) -> SkipIndexSize;
        type PartitionRemovalCatalog;
        type PartitionSchemaFormatCatalog;
        type PartitionKeyExpressionBinder;
        type PartitionElementWriter;
        type PartitionScalarBinder;
        fn read_partition_scalar_reference(binder: &PartitionScalarBinder, slot: usize) -> PartitionScalarReferenceFacts;
        fn replace_partition_scalar_function(binder: Pin<&mut PartitionScalarBinder>, slot: usize) -> i32;
        fn formalize_partition_scalar(binder: Pin<&mut PartitionScalarBinder>) -> i32;
        fn validate_partition_scalar_functions(binder: Pin<&mut PartitionScalarBinder>) -> i32;
        fn validate_partition_scalar_type(binder: Pin<&mut PartitionScalarBinder>) -> i32;
        type GeneratedReferenceBinder;
        type ResolvedGeneratedExpression;
        type GeneratedSourceBinder;
        fn apply_generated_source_name(binder: Pin<&mut GeneratedSourceBinder>, slot: usize);
        fn read_generated_source_root(binder: &GeneratedSourceBinder) -> *const ObRawExpr;
        fn resolve_generated_source_defaults(binder: Pin<&mut GeneratedSourceBinder>) -> GeneratedDefaultRewrite;
        type StoredDefaultExpressionBinder;
        fn first_stored_default_access_count(binder: &StoredDefaultExpressionBinder) -> i64;
        fn stored_default_access_is_routine(binder: &StoredDefaultExpressionBinder, slot: usize) -> bool;
        fn formalize_stored_default(binder: Pin<&mut StoredDefaultExpressionBinder>) -> i32;
        type StoredDefaultEvaluator;
        fn bind_stored_default_source(evaluator: Pin<&mut StoredDefaultEvaluator>, convert_schema_text: bool) -> i32;
        fn transform_stored_default(evaluator: Pin<&mut StoredDefaultEvaluator>) -> i32;
        fn evaluate_stored_default_value(evaluator: Pin<&mut StoredDefaultEvaluator>) -> i32;
        fn cast_stored_default_value(evaluator: Pin<&mut StoredDefaultEvaluator>, target: StoredDefaultCast, validate: bool) -> i32;
        fn validate_stored_default_assignment(evaluator: Pin<&mut StoredDefaultEvaluator>) -> i32;
        fn stored_default_source_is_empty(evaluator: &StoredDefaultEvaluator) -> bool;
        fn store_stored_default_expression(evaluator: Pin<&mut StoredDefaultEvaluator>, empty_literal: bool) -> i32;
        fn publish_stored_default_value(evaluator: Pin<&mut StoredDefaultEvaluator>) -> i32;
        fn read_resolved_generated_reference(binder: &ResolvedGeneratedExpression, slot: usize) -> ResolvedGeneratedReference;
        fn lookup_resolved_generated_column(binder: Pin<&mut ResolvedGeneratedExpression>, slot: usize,
            source: GeneratedReferenceLookup) -> ResolvedGeneratedColumn;
        fn bind_resolved_generated_column(binder: Pin<&mut ResolvedGeneratedExpression>, slot: usize) -> i32;
        fn formalize_resolved_generated_expression(binder: Pin<&mut ResolvedGeneratedExpression>) -> i32;
        fn erase_resolved_generated_casts(binder: Pin<&mut ResolvedGeneratedExpression>) -> i32;
        fn read_resolved_generated_precision(binder: &ResolvedGeneratedExpression) -> ResolvedGeneratedPrecision;
        fn cap_resolved_generated_precision(binder: Pin<&mut ResolvedGeneratedExpression>, precision: u8);
        fn validate_resolved_generated_functions(binder: Pin<&mut ResolvedGeneratedExpression>) -> GeneratedPurityResult;
        fn read_generated_reference(binder: &GeneratedReferenceBinder, slot: usize) -> GeneratedReferenceFacts;
        fn lookup_generated_dependency(binder: Pin<&mut GeneratedReferenceBinder>, slot: usize,
            source: GeneratedReferenceLookup) -> GeneratedDependencyFacts;
        fn write_generated_dependency(binder: Pin<&mut GeneratedReferenceBinder>, slot: usize) -> i32;
        fn add_generated_dependency_group(binder: Pin<&mut GeneratedReferenceBinder>) -> i32;
        fn mark_generated_dependency_source(binder: Pin<&mut GeneratedReferenceBinder>);
        type GeneratedExpressionFinalizer;
        fn formalize_generated_source(finalizer: Pin<&mut GeneratedExpressionFinalizer>) -> i32;
        fn resolve_generated_collection_target(finalizer: Pin<&mut GeneratedExpressionFinalizer>) -> i32;
        fn erase_generated_operand_casts(finalizer: Pin<&mut GeneratedExpressionFinalizer>) -> i32;
        fn prepare_generated_validation_expression(finalizer: Pin<&mut GeneratedExpressionFinalizer>,
            use_declared_cast: bool) -> i32;
        fn formalize_generated_validation_expression(finalizer: Pin<&mut GeneratedExpressionFinalizer>) -> i32;
        fn check_generated_function_purity(finalizer: Pin<&mut GeneratedExpressionFinalizer>) -> GeneratedPurityResult;
        fn extract_generated_local_variables(finalizer: Pin<&mut GeneratedExpressionFinalizer>) -> i32;
        fn serialize_generated_source(finalizer: Pin<&mut GeneratedExpressionFinalizer>) -> i32;
        fn validate_serialized_generated_source(finalizer: Pin<&mut GeneratedExpressionFinalizer>) -> i32;
        type PartitionKeyReferenceBinder;
        fn read_partition_key_reference(binder: &PartitionKeyReferenceBinder, slot: usize) -> PartitionKeyReferenceFacts;
        fn replace_partition_key_function(binder: Pin<&mut PartitionKeyReferenceBinder>, slot: usize) -> i32;
        fn partition_key_column_matches(binder: &PartitionKeyReferenceBinder, reference: usize, bound: usize) -> bool;
        fn lookup_partition_key_column(binder: Pin<&mut PartitionKeyReferenceBinder>, slot: usize) -> bool;
        fn write_partition_key_column(binder: Pin<&mut PartitionKeyReferenceBinder>, slot: usize) -> i32;
        fn reuse_partition_key_column(binder: Pin<&mut PartitionKeyReferenceBinder>, reference: usize, bound: usize) -> i32;
        fn validate_bound_partition_key(binder: Pin<&mut PartitionKeyReferenceBinder>) -> i32;
        fn formalize_bound_partition_key(binder: Pin<&mut PartitionKeyReferenceBinder>) -> i32;
        type AlterPartitionKeyCatalog;
        fn altered_partition_key_same_type(catalog: &AlterPartitionKeyCatalog) -> AlterKeyFlag;
        fn read_altered_partition_key_indexes(catalog: Pin<&mut AlterPartitionKeyCatalog>) -> PartitionSchemaCount;
        fn read_altered_partition_key_table(catalog: Pin<&mut AlterPartitionKeyCatalog>, source: AlterKeyTableSource) -> AlterKeyFlag;
        fn retain_altered_partition_key_table(catalog: Pin<&mut AlterPartitionKeyCatalog>) -> i32;
        fn find_altered_partition_key_column(catalog: Pin<&mut AlterPartitionKeyCatalog>, slot: usize) -> bool;
        fn altered_partition_key_membership(catalog: &AlterPartitionKeyCatalog, level: AlterKeyLevel) -> AlterKeyFlag;
        fn altered_partition_key_on_global_index(catalog: &AlterPartitionKeyCatalog) -> bool;
        fn check_altered_partition_key(catalog: Pin<&mut AlterPartitionKeyCatalog>, level: AlterKeyLevel) -> i32;
        type AlterPartitionKeyExpression;
        fn read_altered_key_node(expression: &AlterPartitionKeyExpression) -> AlterKeyNodeFacts;
        fn write_altered_key_column(expression: Pin<&mut AlterPartitionKeyExpression>) -> i32;
        fn enter_altered_key_argument(expression: Pin<&mut AlterPartitionKeyExpression>, slot: usize) -> i32;
        fn leave_altered_key_argument(expression: Pin<&mut AlterPartitionKeyExpression>);
        type PartitionKeyValidator;
        fn read_partition_key_shape(validator: &PartitionKeyValidator) -> PartitionKeyShape;
        fn read_partition_key_column(validator: &PartitionKeyValidator, target: PartitionKeyTarget) -> PartitionKeyColumnFacts;
        fn check_partition_key_functions(validator: Pin<&mut PartitionKeyValidator>, target: PartitionKeyTarget) -> i32;
        fn formalize_partition_key_target(validator: Pin<&mut PartitionKeyValidator>, target: PartitionKeyTarget) -> i32;
        fn check_partition_key_operands(validator: Pin<&mut PartitionKeyValidator>, target: PartitionKeyTarget) -> i32;
        type DefaultPartitionElementWriter;
        fn set_default_partition_count(writer: Pin<&mut DefaultPartitionElementWriter>, count: i64);
        fn append_default_hash_partition(writer: Pin<&mut DefaultPartitionElementWriter>, ordinal: i64, name: &[u8]) -> i32;
        fn begin_default_partition_value(writer: Pin<&mut DefaultPartitionElementWriter>, list: bool) -> i32;
        fn append_default_partition_maximum(writer: Pin<&mut DefaultPartitionElementWriter>) -> i32;
        fn append_default_value_partition(writer: Pin<&mut DefaultPartitionElementWriter>, ordinal: i64) -> i32;
        fn write_partition_element_name(writer: Pin<&mut PartitionElementWriter>, slot: usize) -> i32;
        fn write_partition_scalar(writer: Pin<&mut PartitionElementWriter>, expression: &Node, key: usize) -> i32;
        fn write_partition_maximum(writer: Pin<&mut PartitionElementWriter>) -> i32;
        fn begin_partition_value_row(writer: Pin<&mut PartitionElementWriter>) -> i32;
        fn reserve_partition_value_row(writer: Pin<&mut PartitionElementWriter>, capacity: usize) -> i32;
        fn append_partition_value_group(writer: Pin<&mut PartitionElementWriter>) -> i32;
        fn finish_partition_value_row(writer: Pin<&mut PartitionElementWriter>) -> i32;
        fn append_partition_element(writer: Pin<&mut PartitionElementWriter>, set_ordinal: bool, ordinal: usize) -> i32;
        fn bind_partition_element_children(writer: Pin<&mut PartitionElementWriter>, slot: usize) -> i32;
        fn finish_partition_elements(writer: Pin<&mut PartitionElementWriter>, count: usize);
        type PartitionFunctionBinder;
        fn store_partition_function_expression(binder: Pin<&mut PartitionFunctionBinder>, lowercase: bool) -> i32;
        fn bind_partition_function_keys(binder: Pin<&mut PartitionFunctionBinder>, kind: BoundPartitionFunction) -> i32;
        fn apply_partition_function_keys(binder: Pin<&mut PartitionFunctionBinder>) -> i32;
        fn resolve_partition_key_expression(
            binder: Pin<&mut PartitionKeyExpressionBinder>, node: &Node,
        ) -> PartitionKeyExpressionFact;
        fn retain_partition_key_expression(binder: Pin<&mut PartitionKeyExpressionBinder>) -> i32;
        fn partition_expression_key_count(binder: &PartitionKeyExpressionBinder) -> usize;
        fn partition_expression_keys_equal(binder: &PartitionKeyExpressionBinder, left: usize, right: usize) -> bool;
        type ExchangePartitionCatalog;
        type ExchangeTabletCatalog;
        type ExchangeCompatibilityCatalog;
        type ExchangeAuxiliaryCatalog;
        type ExchangeAuxiliaryScan;
        type ExchangeGlobalIndexWriter;
        fn read_exchange_index_storage(
            catalog: Pin<&mut ExchangeAuxiliaryScan>, slot: usize,
        ) -> ExchangeAuxiliaryStorage;
        fn read_exchange_lob_storage(
            catalog: Pin<&mut ExchangeAuxiliaryScan>, meta: bool,
        ) -> ExchangeAuxiliaryStorage;
        fn retain_exchange_auxiliary(catalog: Pin<&mut ExchangeAuxiliaryScan>) -> i32;
        fn invalidate_exchange_global_index(
            writer: Pin<&mut ExchangeGlobalIndexWriter>, incoming: bool, table_id: u64,
        ) -> i32;
        type ExchangeAuxiliaryTabletCatalog;
        type ExchangeMetadataWriter;
        fn exchange_metadata_schemas_valid(writer: &ExchangeMetadataWriter) -> bool;
        fn write_exchange_metadata(writer: Pin<&mut ExchangeMetadataWriter>, write: ExchangeMetadataWrite) -> i32;
        fn read_exchange_auxiliary_table_tablet(catalog: &ExchangeAuxiliaryTabletCatalog, incoming: bool) -> u64;
        fn locate_exchange_auxiliary_data_partition(
            catalog: Pin<&mut ExchangeAuxiliaryTabletCatalog>, incoming: bool, slot: usize, child: bool,
        ) -> ExchangeAuxiliaryDataPartition;
        fn read_exchange_auxiliary_parent(catalog: Pin<&mut ExchangeAuxiliaryTabletCatalog>) -> ExchangeAuxiliaryPartition;
        fn read_exchange_auxiliary_child(catalog: &ExchangeAuxiliaryTabletCatalog) -> ExchangeAuxiliaryPartition;
        fn append_exchange_auxiliary_tablet_pair(
            catalog: Pin<&mut ExchangeAuxiliaryTabletCatalog>, base: u64, incoming: u64,
        ) -> i32;
        fn read_exchange_auxiliary_member(
            catalog: &ExchangeAuxiliaryCatalog, incoming: bool, slot: usize,
        ) -> ExchangeAuxiliaryMember;
        unsafe fn read_exchange_auxiliary_name<'a>(
            catalog: &'a ExchangeAuxiliaryCatalog, incoming: bool, slot: usize,
        ) -> ExchangeAuxiliaryName<'a>;
        fn check_exchange_auxiliary_index(
            catalog: Pin<&mut ExchangeAuxiliaryCatalog>, base: usize, incoming: usize,
        ) -> i32;
        fn record_exchange_auxiliary_pair(
            catalog: Pin<&mut ExchangeAuxiliaryCatalog>, base: usize, incoming: usize,
        ) -> i32;
        fn check_exchange_dependency(catalog: &ExchangeCompatibilityCatalog, dependency: ExchangeDependency) -> i32;
        fn next_exchange_column(catalog: Pin<&mut ExchangeCompatibilityCatalog>, incoming: bool) -> ExchangeColumn;
        fn read_exchange_column_pair(catalog: &ExchangeCompatibilityCatalog) -> ExchangeColumnPair;
        fn compare_exchange_column_value(
            catalog: &ExchangeCompatibilityCatalog, value: ExchangeColumnValue,
        ) -> ExchangeValueEquality;
        fn check_exchange_constraint_slot(catalog: &ExchangeCompatibilityCatalog, incoming: bool, slot: usize) -> i32;
        fn compare_exchange_constraint(catalog: &ExchangeCompatibilityCatalog, base: usize, incoming: usize) -> bool;
        fn lookup_exchange_parent(catalog: Pin<&mut ExchangePartitionCatalog>) -> ExchangePartitionLookup;
        fn lookup_exchange_child(catalog: Pin<&mut ExchangePartitionCatalog>) -> ExchangePartitionLookup;
        fn exchange_partition_keys_equal(catalog: &ExchangePartitionCatalog) -> bool;
        fn exchange_partition_has_bounds(catalog: &ExchangePartitionCatalog) -> bool;
        fn read_exchange_partition_pair(catalog: &ExchangePartitionCatalog, slot: i64) -> ExchangePartitionPair;
        fn exchange_range_bounds_equal(catalog: &ExchangePartitionCatalog, slot: i64) -> bool;
        fn exchange_list_rows_equal(catalog: &ExchangePartitionCatalog, slot: i64, row: i64) -> bool;
        fn read_exchange_tablet_target(catalog: &ExchangeTabletCatalog) -> ExchangeTabletTarget;
        fn append_exchange_tablets(catalog: Pin<&mut ExchangeTabletCatalog>, source: ExchangeTabletSource) -> i32;
        fn read_format_partition_layout(catalog: &PartitionSchemaFormatCatalog) -> PartitionSchemaLayout;
        fn read_format_leaf_count(catalog: &PartitionSchemaFormatCatalog) -> PartitionSchemaCount;
        fn read_format_child_count(catalog: &PartitionSchemaFormatCatalog, parent: i64) -> PartitionSchemaCount;
        fn reserve_format_partitions(
            catalog: Pin<&mut PartitionSchemaFormatCatalog>, group: PartitionSchemaGroup, count: i64,
        ) -> i32;
        fn add_format_partition(
            catalog: Pin<&mut PartitionSchemaFormatCatalog>, group: PartitionSchemaGroup,
            template_index: i64, name: &[u8],
        ) -> i32;
        fn read_format_partition_name(
            catalog: &PartitionSchemaFormatCatalog, group: PartitionSchemaGroup, slot: i64,
        ) -> CatalogRemovalName<'_>;
        fn read_format_partition_index(
            catalog: &PartitionSchemaFormatCatalog, group: PartitionSchemaGroup, slot: i64,
        ) -> PartitionSchemaIndex;
        fn write_format_partition_index(
            catalog: Pin<&mut PartitionSchemaFormatCatalog>, group: PartitionSchemaGroup,
            slot: i64, index: i64,
        ) -> i32;
        fn mark_format_template_valid(catalog: Pin<&mut PartitionSchemaFormatCatalog>);
        type PartitionAppendCatalog;
        type PartitionIdentifierSchema;
        type PartitionIdentifierWriter;
        fn read_identifier_leaves(schema: &PartitionIdentifierSchema) -> i64;
        fn read_identifier_children(
            writer: &PartitionIdentifierWriter, parent: i64,
        ) -> IdentifierChildren;
        fn assign_partition_identifier(
            writer: Pin<&mut PartitionIdentifierWriter>, target: IdentifierTarget, parent: i64, child: i64,
        ) -> i32;
        fn read_append_parent(
            catalog: &PartitionAppendCatalog, proposed: bool, slot: i64,
        ) -> CatalogAppendParent<'_>;
        fn read_append_child(
            catalog: &PartitionAppendCatalog, proposed: bool, parent: i64, slot: i64,
        ) -> CatalogRemovalName<'_>;
        fn compare_append_range(
            catalog: &PartitionAppendCatalog, group: CatalogAppendGroup,
            previous_proposed: bool, previous: i64, next: i64,
        ) -> CatalogAppendRangeResult;
        fn check_append_list(catalog: &PartitionAppendCatalog, group: CatalogAppendGroup) -> i32;
        fn read_append_max_parent_index(catalog: &PartitionAppendCatalog) -> CatalogAppendIndex;
        fn read_append_existing_parent_indexes(
            catalog: &PartitionAppendCatalog, slot: i64,
        ) -> CatalogAppendExistingParent;
        fn read_append_proposed_child_index(
            catalog: &PartitionAppendCatalog, parent: i64, child: i64,
        ) -> CatalogAppendIndex;
        type LocalIndexPartitionCatalog;
        fn local_index_partition_child_count(catalog: &LocalIndexPartitionCatalog, parent: usize) -> PartitionNameCount;
        fn select_local_index_parent(
            catalog: Pin<&mut LocalIndexPartitionCatalog>, parent: usize, subpartition: bool, child: usize,
        ) -> LocalIndexPartitionPair;
        fn select_local_index_child(catalog: Pin<&mut LocalIndexPartitionCatalog>) -> LocalIndexPartitionPair;
        fn local_index_partition_values_match(
            catalog: &LocalIndexPartitionCatalog, child: bool,
        ) -> LocalIndexPartitionEquality;
        fn apply_local_index_partition_name(catalog: Pin<&mut LocalIndexPartitionCatalog>, child: bool) -> i32;
        type SubpartitionRemovalCatalog;
        fn read_subpartition_removal_request(
            catalog: &SubpartitionRemovalCatalog, index: usize,
        ) -> CatalogRemovalName<'_>;
        fn read_subpartition_removal_parent(
            catalog: &SubpartitionRemovalCatalog, index: usize,
        ) -> CatalogSubpartitionParent;
        fn read_subpartition_removal_child(
            catalog: &SubpartitionRemovalCatalog, parent: usize, child: usize,
        ) -> CatalogRemovalName<'_>;
        fn read_removal_foreign_key(catalog: &PartitionRemovalCatalog, index: usize) -> CatalogRemovalForeignKey;
        fn read_removal_partition_name(
            catalog: &PartitionRemovalCatalog, requested: bool, index: i64,
        ) -> CatalogRemovalName<'_>;
        fn apply_alteration_partition_change(
            ctx: Pin<&mut AlterTableCompileAdapter>,
            change: &BoundPartitionChange<'_>,
        ) -> i32;
        fn read_alteration_column_facts(
            ctx: &AlterTableCompileAdapter,
            modifying: bool,
        ) -> AlterColumnFacts;
        fn apply_alteration_columns(
            ctx: Pin<&mut AlterTableCompileAdapter>,
            plan: &BoundAlterColumns<'_>,
        ) -> i32;
        fn read_alteration_column_target(ctx: &AlterTableCompileAdapter) -> TableNameFact;
        fn alteration_default_context(ctx: &AlterTableCompileAdapter) -> &DefaultLiteralContext;
        fn register_alteration_column_drop(ctx: Pin<&mut AlterTableCompileAdapter>) -> i32;
        fn apply_alteration_column_rename(
            ctx: Pin<&mut AlterTableCompileAdapter>,
            original: &BoundColumnName<'_>,
            replacement: &BoundColumnName<'_>,
        ) -> i32;
        fn apply_alteration_column_default(
            ctx: Pin<&mut AlterTableCompileAdapter>,
            column: &BoundColumnName<'_>,
            value: &[BoundDefaultValue<'_>],
        ) -> i32;
        fn apply_alteration_force_columns(ctx: Pin<&mut AlterTableCompileAdapter>) -> i32;
        fn check_alteration_skip_indexes(ctx: Pin<&mut AlterTableCompileAdapter>) -> i32;
        fn apply_alteration_drop_column(
            ctx: Pin<&mut AlterTableCompileAdapter>,
            column: &BoundColumnName<'_>,
        ) -> i32;
        fn compile_alteration_add_index(
            ctx: Pin<&mut AlterTableCompileAdapter>,
            index: &BoundAlterIndex<'_>,
        ) -> i32;
        fn alteration_column_visibility(ctx: Pin<&mut AlterTableCompileAdapter>)
            -> AlterVisibility;
        fn alteration_constraint_changes(ctx: &AlterTableCompileAdapter) -> AlterConstraintChanges;
        fn read_alter_dependency_count(ctx: &AlterTableCompileAdapter) -> AlterDependencyCount;
        fn read_alter_dependency_column<'a>(ctx: &'a AlterTableCompileAdapter, slot: usize) -> AlterDependencyColumn<'a>;
        fn inspect_alter_generated_expression(ctx: &AlterTableCompileAdapter, source: &[u8]) -> AlterGeneratedInspection;
        fn alter_generated_builtin_exists(name: &[u8]) -> bool;
        fn report_alter_dependency_error(error: AlterDependencyDiagnostic, name: &[u8]) -> i32;
        fn use_alteration_inplace_algorithm(ctx: Pin<&mut AlterTableCompileAdapter>);
        fn finalize_alteration_options(ctx: Pin<&mut AlterTableCompileAdapter>)
            -> AlterOptionsFact;
        fn pin_alteration_dependencies(ctx: Pin<&mut AlterTableCompileAdapter>) -> i32;
        fn apply_alteration_parallel_hint(ctx: Pin<&mut AlterTableCompileAdapter>, hint: DdlParallelHint)
            -> i32;
        fn finish_alteration_definition(ctx: Pin<&mut AlterTableCompileAdapter>) -> i32;

        type AlterTableExecutionAdapter;
        fn prepare_alter_table(ctx: Pin<&mut AlterTableExecutionAdapter>)
            -> PreparedAlterationFact;
        fn alter_constraint_facts(ctx: &AlterTableExecutionAdapter) -> Vec<AlterConstraintFact>;
        fn omit_constraint_validation(ctx: Pin<&mut AlterTableExecutionAdapter>, constraint: usize);
        fn read_alter_index_actions(ctx: Pin<&mut AlterTableExecutionAdapter>)
            -> AlterIndexActions;
        fn submit_alteration(
            ctx: Pin<&mut AlterTableExecutionAdapter>,
            order: &[usize],
        ) -> AlterationSubmissionFact;
        fn submit_partition_exchange(
            ctx: Pin<&mut AlterTableExecutionAdapter>,
        ) -> AlterationSubmissionFact;
        fn wait_alter_task(
            ctx: Pin<&mut AlterTableExecutionAdapter>,
            task: i64,
            retry: bool,
            cancellable: bool,
        ) -> i32;
        fn refresh_alter_schema(ctx: Pin<&mut AlterTableExecutionAdapter>) -> i32;
        fn observe_alter_added_index(
            ctx: Pin<&mut AlterTableExecutionAdapter>,
            action: usize,
            result: usize,
        ) -> i32;
        fn observe_alter_partition_index(
            ctx: Pin<&mut AlterTableExecutionAdapter>,
            result: usize,
        ) -> i32;
        fn discard_alter_added_index(
            ctx: Pin<&mut AlterTableExecutionAdapter>,
            action: usize,
            result: usize,
        ) -> i32;
        fn observe_failed_alter_index(ctx: Pin<&mut AlterTableExecutionAdapter>);

        type CreateTableCompileAdapter;
        fn resolve_creation_target(
            ctx: Pin<&mut CreateTableCompileAdapter>,
            name: TableNameInput<'_>,
        ) -> CreationTargetFact;
        fn initialize_creation_schema(
            ctx: Pin<&mut CreateTableCompileAdapter>,
            name: TableNameInput<'_>,
        ) -> i32;
        fn read_creation_database_encoding(ctx: &CreateTableCompileAdapter) -> EncodingFact;
        fn creation_has_physical_primary(ctx: &CreateTableCompileAdapter) -> bool;
        fn begin_creation_options(
            ctx: Pin<&mut CreateTableCompileAdapter>,
            charset: u16,
            collation: u16,
            layout: &CreationKeyLayout,
        ) -> TableOptionFacts;
        fn apply_creation_scalar_option(
            ctx: Pin<&mut CreateTableCompileAdapter>, bound: &BoundScalarOption<'_>,
        ) -> i32;
        fn apply_creation_json_storage(
            ctx: Pin<&mut CreateTableCompileAdapter>, bound: &BoundJsonStorage<'_>,
        ) -> i32;
        fn read_creation_storage_options(ctx: &CreateTableCompileAdapter) -> CreationStorageFacts;
        fn apply_creation_storage_options(
            ctx: Pin<&mut CreateTableCompileAdapter>, options: &CreationStorageOptions<'_>,
        ) -> i32;
        fn creation_storage_column(ctx: &CreateTableCompileAdapter, slot: usize) -> CreationStoredColumn;
        fn read_creation_column_facts(ctx: &CreateTableCompileAdapter) -> ColumnBindingFacts;
        fn creation_column_name_limits() -> CreationColumnNameLimits;
        fn creation_column_name_chars(name: &[u8]) -> usize;
        fn creation_column_name_hash(name: &[u8]) -> u64;
        fn creation_column_names_equal(left: &[u8], right: &[u8]) -> bool;
        fn apply_creation_elements(
            ctx: Pin<&mut CreateTableCompileAdapter>,
            plan: &CreationElementPlan<'_>,
            order: &TableElementOrder,
            heap_organized: bool,
            charset: u16,
            collation: u16,
            indexes: &mut Vec<usize>,
        ) -> i32;
        type CreateTableElementWriter;
        fn prepare_creation_column(
            writer: Pin<&mut CreateTableElementWriter>, slot: usize,
        ) -> CreationColumnFacts;
        fn preserve_creation_generated_default(writer: Pin<&mut CreateTableElementWriter>, slot: usize) -> i32;
        fn creation_column_key_length(writer: &CreateTableElementWriter, slot: usize) -> CreationKeyLength;
        fn apply_creation_column_key(
            writer: Pin<&mut CreateTableElementWriter>, slot: usize, key: CreationColumnKey,
        ) -> i32;
        fn publish_creation_column(
            writer: Pin<&mut CreateTableElementWriter>, slot: usize, timestamp: CreationTimestampPosition,
        ) -> i32;
        fn publish_creation_hidden_columns(writer: Pin<&mut CreateTableElementWriter>) -> i32;
        fn creation_user_column(writer: &CreateTableElementWriter) -> CreationUserColumn;
        fn declared_primary_context(writer: &CreateTableElementWriter, slot: usize) -> DeclaredPrimaryContext;
        fn read_declared_primary_member(
            writer: &CreateTableElementWriter, key: usize, slot: usize,
        ) -> DeclaredPrimaryMember;
        fn install_declared_primary_member(
            writer: Pin<&mut CreateTableElementWriter>, id: u64, position: usize, measure: bool,
        ) -> CreationKeyLength;
        fn finish_declared_primary_member(
            writer: Pin<&mut CreateTableElementWriter>, id: u64, record_rowkey: bool,
        ) -> DeclaredPrimaryNullability;
        fn apply_declared_primary_options(writer: Pin<&mut CreateTableElementWriter>, key: usize) -> i32;
        fn report_declared_primary_error(
            writer: &CreateTableElementWriter, key: usize, slot: usize, error: PrimaryKeyDiagnostic,
        ) -> i32;
        fn finalize_creation_column_ids(
            writer: Pin<&mut CreateTableElementWriter>, has_auto_increment: bool, auto_increment: u64,
        );
        fn read_creation_query_environment(ctx: &CreateTableCompileAdapter) -> CreationQueryEnvironment;
        fn compile_creation_select(
            ctx: Pin<&mut CreateTableCompileAdapter>,
            query: &Node,
            specified_columns: bool,
        ) -> i32;
        fn project_creation_select(ctx: Pin<&mut CreateTableCompileAdapter>) -> i32;
        type CreateTableProjectionWriter;
        type CreationIndexKeyWriter;
        fn begin_creation_index_key(writer: Pin<&mut CreationIndexKeyWriter>, slot: usize) -> InlineKeyStart;
        fn bind_creation_index_key(
            writer: Pin<&mut CreationIndexKeyWriter>, slot: usize, source: InlineKeySource, prefix: i32,
        ) -> i32;
        fn check_creation_vector_key(writer: Pin<&mut CreationIndexKeyWriter>) -> i32;
        fn read_creation_index_key_column(writer: &CreationIndexKeyWriter) -> InlineKeyColumn;
        fn check_creation_index_key_domain(writer: Pin<&mut CreationIndexKeyWriter>, slot: usize) -> i32;
        fn measure_creation_index_key(writer: &CreationIndexKeyWriter) -> RowWidthLength;
        fn append_creation_index_key(writer: Pin<&mut CreationIndexKeyWriter>, first: bool) -> i32;
        type CreationIndexPreparation;
        fn resolve_inline_index_name(writer: Pin<&mut CreationIndexPreparation>) -> i32;
        fn apply_inline_index_options(writer: Pin<&mut CreationIndexPreparation>) -> i32;
        fn generate_inline_index_argument(writer: Pin<&mut CreationIndexPreparation>) -> InlineIndexFact;
        fn apply_inline_index_method(writer: Pin<&mut CreationIndexPreparation>);
        type CreationIndexMaterialization;
        fn read_inline_index_storage(writer: &CreationIndexMaterialization) -> InlineIndexStorage;
        fn prepare_inline_vector_argument(writer: Pin<&mut CreationIndexMaterialization>) -> InlineIndexFact;
        fn apply_inline_index_step(writer: Pin<&mut CreationIndexMaterialization>, step: InlineIndexStep) -> i32;
        fn read_projection(writer: Pin<&mut CreateTableProjectionWriter>, slot: usize) -> ProjectionFact;
        fn read_projection_source_default(writer: Pin<&mut CreateTableProjectionWriter>) -> ProjectionSourceDefault;
        fn apply_projection_default(writer: Pin<&mut CreateTableProjectionWriter>, value: ProjectionDefault) -> i32;
        fn apply_projection_type(writer: Pin<&mut CreateTableProjectionWriter>, null_as_binary: bool,
            accuracy: &ProjectionAccuracy) -> i32;
        fn read_projection_target(writer: Pin<&mut CreateTableProjectionWriter>) -> ProjectionTarget;
        fn read_projection_nullability(writer: &CreateTableProjectionWriter, top_scope: bool) -> ProjectionNullability;
        fn publish_projection(writer: Pin<&mut CreateTableProjectionWriter>, edit: &ProjectionEdit) -> i32;
        type ImplicitPartitionKeyReader;
        fn read_implicit_key_column(reader: &ImplicitPartitionKeyReader, slot: usize) -> ImplicitKeyColumnFact;
        type PartitionKeyCoverageReader;
        type HeapIndexCoverageReader;
        type SchemaColumnReader;
        fn read_schema_column(reader: &SchemaColumnReader, slot: usize) -> SchemaColumnFacts;
        fn measure_schema_varchar(reader: &SchemaColumnReader, slot: usize) -> RowWidthLength;
        fn warn_schema_column_id(reader: &SchemaColumnReader, slot: usize);
        type ColumnTypeReader;
        fn compare_column_member(reader: &ColumnTypeReader, position: usize) -> bool;
        fn compare_collection_type(reader: &ColumnTypeReader) -> ColumnTypeComparison;
        type ColumnOrderReader;
        fn read_next_column_position(reader: Pin<&mut ColumnOrderReader>) -> ColumnRoutePosition;
        fn column_order_after_is_tail(reader: &ColumnOrderReader) -> bool;
        type AlterColumnRouteReader;
        fn alter_route_order_reader(reader: Pin<&mut AlterColumnRouteReader>) -> Pin<&mut ColumnOrderReader>;
        fn read_alter_route_schema_rewrite(reader: Pin<&mut AlterColumnRouteReader>) -> ColumnRouteBool;
        fn read_alter_route_has_vector(reader: &AlterColumnRouteReader) -> ColumnRouteBool;
        fn read_alter_route_index_count(reader: Pin<&mut AlterColumnRouteReader>) -> ColumnRouteIndexCount;
        fn load_alter_route_vector_index(reader: Pin<&mut AlterColumnRouteReader>, slot: usize) -> ColumnRouteBool;
        fn read_alter_route_vector_size(reader: &AlterColumnRouteReader) -> ColumnRouteVectorSize;
        type AddColumnTaskReader;
        fn read_add_column_task_peer(reader: &AddColumnTaskReader, slot: usize) -> ColumnTaskActionFact;
        fn add_column_task_order(reader: Pin<&mut AddColumnTaskReader>) -> Pin<&mut ColumnOrderReader>;
        type ColumnTaskPreflightReader;
        fn read_column_task_action(reader: &ColumnTaskPreflightReader, slot: usize) -> ColumnTaskActionFact;
        fn read_column_task_add(reader: &ColumnTaskPreflightReader, slot: usize) -> ColumnTaskAddResult;
        fn read_column_task_drop(reader: &ColumnTaskPreflightReader, slot: usize) -> ColumnTaskDropFacts;
        fn read_column_task_drop_instant() -> bool;
        type ColumnPromotionReader;
        fn check_column_promotion_service(reader: &ColumnPromotionReader) -> i32;
        fn load_column_promotion_indexes(reader: Pin<&mut ColumnPromotionReader>) -> ColumnRouteIndexCount;
        fn load_column_promotion_drops(reader: Pin<&mut ColumnPromotionReader>) -> ColumnRouteIndexCount;
        fn select_column_promotion_index(reader: Pin<&mut ColumnPromotionReader>, slot: usize) -> i32;
        fn read_column_promotion_index_drop(reader: &ColumnPromotionReader, slot: usize) -> ColumnRouteBool;
        fn read_column_promotion_stored(reader: &ColumnPromotionReader, slot: usize) -> ColumnRouteBool;
        fn read_column_promotion_stored_action(reader: &ColumnPromotionReader, slot: usize) -> ColumnPromotionStoredAction;
        fn read_column_promotion_partition_key(reader: &ColumnPromotionReader, slot: usize) -> ColumnRouteBool;
        fn read_column_promotion_lob(reader: Pin<&mut ColumnPromotionReader>) -> ColumnPromotionLob;
        type AlterIndexTaskReader;
        fn read_alter_index_action(reader: &AlterIndexTaskReader, slot: usize) -> AlterIndexActionFact;
        fn read_alter_index_drop_kind(reader: Pin<&mut AlterIndexTaskReader>, slot: usize) -> ColumnRouteBool;
        fn alter_index_reuses_dropped_name(reader: &AlterIndexTaskReader, drop_slot: usize, rename_slot: usize) -> bool;
        fn prepare_alter_heap_names(reader: Pin<&mut AlterIndexTaskReader>, slot: usize) -> ColumnRouteIndexCount;
        fn compare_alter_heap_names(reader: Pin<&mut AlterIndexTaskReader>, action_slot: usize, index_slot: usize) -> HeapIndexNameMatches;
        fn read_alter_index_column(reader: &AlterIndexTaskReader, slot: usize) -> PrimaryRoutingColumn;
        type ConstraintTaskReader;
        fn read_alter_task_constraints(reader: &ConstraintTaskReader) -> AlterTaskConstraints;
        fn read_alter_task_constraint(reader: &ConstraintTaskReader, slot: usize) -> AlterTaskConstraint;
        type OnlineAlterValidation;
        type OnlineAlterTransaction;
        type OnlineIndexTaskCatalog;
        type OnlineIndexWriter;
        type IndexDropForeignKeys;
        fn read_drop_index_reference(keys: &IndexDropForeignKeys, slot: usize) -> u64;
        fn check_online_index_task_conflict(catalog: &OnlineIndexTaskCatalog) -> i32;
        fn read_online_index_docid(writer: &OnlineIndexWriter) -> OnlineIndexFact;
        fn lookup_online_index_rowkey_doc(writer: Pin<&mut OnlineIndexWriter>) -> OnlineIndexFact;
        fn online_index_has_tablets(writer: &OnlineIndexWriter) -> bool;
        fn apply_online_index_step(writer: Pin<&mut OnlineIndexWriter>, step: OnlineIndexStep, flag: bool) -> i32;
        fn read_online_not_null_plan(reader: Pin<&mut OnlineAlterValidation>) -> OnlineNotNullPlan;
        type AlterNotNullDeferral;
        fn prepare_inplace_not_null_deferral(schema: Pin<&mut AlterNotNullDeferral>) -> NotNullDeferralColumn;
        fn count_deferred_constraints(schema: &AlterNotNullDeferral) -> usize;
        fn read_deferred_constraint_column(schema: &AlterNotNullDeferral, slot: usize) -> NotNullDeferralColumn;
        fn count_deferral_columns(schema: &AlterNotNullDeferral) -> usize;
        fn read_deferral_column(schema: &AlterNotNullDeferral, slot: usize) -> NotNullDeferralColumn;
        fn clear_not_null_validation(schema: Pin<&mut AlterNotNullDeferral>, slot: usize);
        fn prepare_online_validation_step(reader: Pin<&mut OnlineAlterValidation>, step: OnlineAlterStep) -> i32;
        fn read_online_runtime_options(reader: &OnlineAlterTransaction) -> OnlineAlterOptions;
        fn read_online_empty_index_fast_path(reader: &OnlineAlterTransaction) -> bool;
        fn read_online_copied_fk_count(reader: &OnlineAlterTransaction) -> usize;
        fn read_online_index_task_count(reader: &OnlineAlterTransaction) -> usize;
        fn read_online_index_task_action(reader: &OnlineAlterTransaction, slot: usize) -> OnlineTaskIndexEntry;
        fn read_online_index_task_build(reader: &OnlineAlterTransaction, slot: usize) -> OnlineTaskIndexBuild;
        fn read_online_task_schema_version(reader: &OnlineAlterTransaction) -> OnlineTaskSchemaVersion;
        fn store_online_index_version(reader: Pin<&mut OnlineAlterTransaction>, slot: usize, version: i64) -> i32;
        fn collect_online_index_tablets(reader: Pin<&mut OnlineAlterTransaction>, increments: bool) -> i32;
        fn online_indexes_applied_by_alter(reader: &OnlineAlterTransaction) -> bool;
        fn submit_online_index_build(reader: Pin<&mut OnlineAlterTransaction>, slot: usize, use_snapshot: bool) -> i32;
        fn submit_online_index_drop(reader: Pin<&mut OnlineAlterTransaction>, slot: usize) -> i32;
        fn online_copied_constraints(reader: &OnlineAlterTransaction) -> &ConstraintTaskReader;
        fn record_online_constraint_response(reader: Pin<&mut OnlineAlterTransaction>) -> OnlineTaskConstraintId;
        fn read_online_copied_not_null_plan(reader: Pin<&mut OnlineAlterTransaction>) -> OnlineNotNullPlan;
        fn record_online_validation_version(reader: Pin<&mut OnlineAlterTransaction>);
        fn read_online_copied_foreign_key(reader: &OnlineAlterTransaction) -> OnlineForeignKeyFacts;
        fn read_online_foreign_key_object_count(reader: &OnlineAlterTransaction) -> usize;
        fn match_online_foreign_key_object(reader: &OnlineAlterTransaction, slot: usize) -> OnlineForeignKeyObject;
        fn prepare_online_validation_parent(reader: Pin<&mut OnlineAlterTransaction>, id: u64) -> i32;
        fn create_online_validation_task(reader: Pin<&mut OnlineAlterTransaction>, kind: OnlineValidationKind, id: u64) -> i32;
        fn apply_online_validation_step(reader: Pin<&mut OnlineAlterTransaction>, step: OnlineValidationStep) -> i32;
        fn compare_online_progressive_columns(reader: &OnlineAlterTransaction) -> ColumnRouteBool;
        fn apply_online_alter_step(reader: Pin<&mut OnlineAlterTransaction>, command: &OnlineAlterCommand) -> i32;
        type OfflineAlterTransaction;
        fn read_offline_primary_key_action(transaction: &OfflineAlterTransaction, slot: usize) -> ColumnRouteBool;
        fn read_offline_not_null_validation(transaction: Pin<&mut OfflineAlterTransaction>) -> ColumnRouteBool;
        fn read_offline_lob_threshold_decrease(transaction: &OfflineAlterTransaction) -> bool;
        fn apply_offline_alter_step(transaction: Pin<&mut OfflineAlterTransaction>, step: OfflineAlterStep) -> i32;
        type AlterTableTaskReader;
        fn alter_task_constraint_reader(reader: &AlterTableTaskReader) -> &ConstraintTaskReader;
        fn read_alter_constraint_column(reader: &AlterTableTaskReader, slot: usize) -> AlterConstraintColumn;
        fn read_alter_character_encoding(reader: &AlterTableTaskReader) -> AlterCharacterEncoding;
        fn apply_alter_default_collation(reader: Pin<&mut AlterTableTaskReader>, charset: i32) -> i32;
        fn valid_alter_character_collation(charset: i32, collation: i32) -> bool;
        fn read_alter_character_column(reader: &AlterTableTaskReader, slot: usize) -> AlterCharacterColumn;
        fn alter_character_column_in_foreign_key(reader: &AlterTableTaskReader, id: u64) -> bool;
        fn alter_character_column_in_partition_key(reader: &AlterTableTaskReader, id: u64) -> ColumnRouteBool;
        fn read_alter_task_has_lob(reader: &AlterTableTaskReader) -> ColumnRouteBool;
        fn check_alter_task_foreign_keys(reader: &AlterTableTaskReader, task: AlterTableTaskKind) -> i32;
        fn read_alter_task_unused_columns(reader: &AlterTableTaskReader) -> ColumnRouteBool;
        fn read_alter_task_building_index(reader: Pin<&mut AlterTableTaskReader>) -> ColumnRouteBool;
        fn read_alter_task_companion_drop(reader: &AlterTableTaskReader, slot: usize) -> ColumnRouteBool;
        fn read_alter_task_sparse_index(reader: Pin<&mut AlterTableTaskReader>) -> ColumnRouteBool;
        fn read_alter_task_domain_index_change(reader: &AlterTableTaskReader) -> ColumnRouteBool;
        fn read_alter_task_adding_constraint(reader: &AlterTableTaskReader) -> ColumnRouteBool;
        fn read_alter_task_drop_and_add_index_enabled() -> bool;
        type AlterDependencyReader;
        fn alter_dependency_types(reader: &AlterDependencyReader) -> &ColumnTypeReader;
        fn refresh_alter_dependency_indexes(reader: Pin<&mut AlterDependencyReader>) -> AlterDependencyIndexes;
        fn load_alter_dependency_index(reader: Pin<&mut AlterDependencyReader>, slot: usize) -> AlterDependencyIndex;
        fn read_alter_dependency_vector_key(reader: &AlterDependencyReader, slot: usize) -> AlterDependencyIndexKey;
        fn read_alter_dependency_cascade(reader: &AlterDependencyReader, id: u64, source: u64) -> ColumnTypeComparison;
        fn read_alter_dependency_index_member(reader: Pin<&mut AlterDependencyReader>, id: u64) -> ColumnTypeComparison;
        fn read_alter_dependency_fk(reader: &AlterDependencyReader, id: u64) -> bool;
        fn read_alter_dependency_check(reader: &AlterDependencyReader, id: u64) -> bool;
        fn read_alter_dependency_prefix(reader: &AlterDependencyReader) -> ColumnTypeComparison;
        fn read_alter_dependency_triggers(reader: &AlterDependencyReader) -> i32;
        type AlterColumnReader;
        fn alter_column_types(reader: &AlterColumnReader) -> &ColumnTypeReader;
        fn read_column_rewrite_change(reader: &ColumnTypeReader) -> ColumnRewriteChange;
        fn column_rewrite_error(status: ColumnRewriteStatus) -> i32;
        fn alter_column_name_in_use(reader: &AlterColumnReader) -> bool;
        fn alter_column_require_non_null(reader: Pin<&mut AlterColumnReader>);
        fn read_alter_column_key(reader: &AlterColumnReader, slot: usize) -> AlterColumnKey;
        fn measure_alter_column_key(reader: &AlterColumnReader, slot: usize) -> RowWidthLength;
        fn alter_column_row_width(reader: &AlterColumnReader) -> i32;
        fn report_alter_column_error(reader: &AlterColumnReader, status: AlterColumnStatus, limit: i64) -> i32;
        type RowWidthReader;
        fn read_row_width_column(reader: &RowWidthReader, slot: usize) -> RowWidthColumn;
        fn read_row_width_length(reader: &RowWidthReader, slot: usize, for_change: bool) -> RowWidthLength;
        fn read_heap_index_member(reader: &HeapIndexCoverageReader, slot: usize) -> HeapIndexMember;
        fn read_partition_coverage_column(
            reader: &PartitionKeyCoverageReader, subpartition: bool, slot: usize,
        ) -> PartitionCoverageColumn;
        fn read_primary_key_member(reader: &PartitionKeyCoverageReader, column_id: u64) -> PrimaryKeyMember;
        type IndexPartitionKeyReader;
        fn read_index_partition_column(
            reader: &IndexPartitionKeyReader, subpartition: bool, slot: usize,
        ) -> IndexPartitionColumnFact;
        fn read_first_index_partition_dependency(
            reader: &IndexPartitionKeyReader, column_id: u64,
        ) -> IndexPartitionDependencyFact;
        type ListRowComparison;
        fn list_comparison_group_count(ctx: &ListRowComparison) -> usize;
        fn compare_list_group(ctx: &ListRowComparison, group: usize) -> ListGroupRelation;
        type ListAppendComparison;
        fn list_append_group_count(ctx: &ListAppendComparison, proposed: bool) -> usize;
        fn list_append_row_count(ctx: &ListAppendComparison, proposed: bool, group: usize) -> i64;
        fn list_existing_row(ctx: &ListAppendComparison, group: usize, row: usize) -> ListExistingRow;
        fn remember_list_row(ctx: Pin<&mut ListAppendComparison>, group: usize, row: usize) -> i32;
        fn matches_existing_list_row(ctx: &ListAppendComparison, group: usize, row: usize) -> bool;
        type RangeBoundPair;
        fn range_bound_width(bounds: &RangeBoundPair) -> i64;
        fn range_bound_column(bounds: &RangeBoundPair, slot: usize) -> RangeBoundColumn;
        fn compare_range_bound_rows(bounds: &RangeBoundPair) -> i32;
        fn compare_range_bound_columns(bounds: &RangeBoundPair, slot: usize) -> i32;
        type PartitionNameAdapter;
        fn partition_names_equal(left: &[u8], right: &[u8]) -> bool;
        fn partition_name_count(ctx: &PartitionNameAdapter, group: PartitionNameGroup, parent: usize) -> PartitionNameCount;
        fn read_partition_name(ctx: &PartitionNameAdapter, slot: &PartitionNamePosition) -> PartitionNameFact;
        fn partition_name_seed(ctx: &PartitionNameAdapter) -> PartitionNameSeed;
        fn write_partition_name(ctx: Pin<&mut PartitionNameAdapter>, slot: &PartitionNamePosition, name: &[u8]) -> i32;
        fn apply_creation_partition_layout(ctx: Pin<&mut CreateTableCompileAdapter>, partition: &BoundPartition<'_>) -> i32;
        fn creation_primary_partition_key_count(ctx: &CreateTableCompileAdapter) -> usize;
        fn read_creation_generated_partition_key(ctx: &CreateTableCompileAdapter, slot: usize) -> CreationGeneratedPartitionKey;
        fn rebind_creation_generated_partition_key(ctx: Pin<&mut CreateTableCompileAdapter>, column_id: u64) -> i32;
        fn check_creation_partition_coverage(ctx: Pin<&mut CreateTableCompileAdapter>) -> i32;
        fn complete_creation_schema(
            ctx: Pin<&mut CreateTableCompileAdapter>,
            if_not_exists: bool,
            add_tablet_sequence: bool,
        ) -> i32;
        fn begin_creation_indexes(ctx: Pin<&mut CreateTableCompileAdapter>) -> usize;
        fn apply_creation_index(ctx: Pin<&mut CreateTableCompileAdapter>, index: &CreationIndex<'_>) -> i32;
        fn finish_creation_indexes(ctx: Pin<&mut CreateTableCompileAdapter>, validate: bool) -> i32;
        fn apply_creation_foreign_key(ctx: Pin<&mut CreateTableCompileAdapter>, key: &BoundForeignKey<'_>) -> i32;
        fn existing_creation_checks(ctx: &CreateTableCompileAdapter) -> Vec<ExistingCheckName>;
        fn generate_creation_check_name(ctx: &CreateTableCompileAdapter) -> DefinitionName;
        fn apply_creation_check(ctx: Pin<&mut CreateTableCompileAdapter>, expression: &Node,
            name: &[u8], generated: bool, enforced: bool) -> i32;
        fn retain_creation_partitions(ctx: Pin<&mut CreateTableCompileAdapter>) -> i32;
        fn apply_creation_parallel_hint(ctx: Pin<&mut CreateTableCompileAdapter>, hint: DdlParallelHint) -> i32;

        type CreateTableExecutionAdapter;
        fn prepare_table_write(ctx: Pin<&mut CreateTableExecutionAdapter>) -> i32;
        fn release_table_definition_snapshot(ctx: Pin<&mut CreateTableExecutionAdapter>) -> i32;
        fn write_created_table(ctx: Pin<&mut CreateTableExecutionAdapter>) -> CreatedTableFact;
        fn begin_create_staging(ctx: Pin<&mut CreateTableExecutionAdapter>) -> StagingSessionFact;
        fn prepare_create_staging(ctx: Pin<&mut CreateTableExecutionAdapter>, name: &[u8]) -> i32;
        fn refresh_created_table(ctx: Pin<&mut CreateTableExecutionAdapter>, version: i64) -> i32;
        fn populate_created_table(
            ctx: Pin<&mut CreateTableExecutionAdapter>,
        ) -> StagingPopulationFact;
        fn before_created_table_publication(ctx: Pin<&mut CreateTableExecutionAdapter>);
        fn publish_created_table(
            ctx: Pin<&mut CreateTableExecutionAdapter>,
        ) -> StagingPublicationFact;
        fn check_created_table_retry(ctx: Pin<&mut CreateTableExecutionAdapter>) -> i32;
        fn drop_create_staging(ctx: Pin<&mut CreateTableExecutionAdapter>);
        fn is_create_table_duplicate(code: i32) -> bool;
        fn set_created_table_rows(ctx: Pin<&mut CreateTableExecutionAdapter>, rows: i64);
        fn record_create_staging(ctx: Pin<&mut CreateTableExecutionAdapter>, code: i32);
        fn restore_create_query(ctx: Pin<&mut CreateTableExecutionAdapter>) -> i32;

        type AnalyzeBindAdapter;
        type AnalyzeExecutionAdapter;
        fn analyze_parallel_degree(ctx: &AnalyzeBindAdapter, degree: &mut u64) -> i32;
        fn default_analyze_buckets() -> u64;
        fn read_analyze_table(
            ctx: Pin<&mut AnalyzeBindAdapter>,
            name: TableNameInput<'_>,
        ) -> AnalyzeTableFact;
        fn load_analyze_column_stats(
            ctx: Pin<&mut AnalyzeBindAdapter>,
            name: TableNameInput<'_>,
            database_id: u64,
            table_id: u64,
        ) -> i32;
        fn load_analyze_partition_stats(
            ctx: Pin<&mut AnalyzeBindAdapter>,
            index: usize,
        ) -> AnalyzePartitionFact;
        fn use_analyze_default_columns(
            ctx: Pin<&mut AnalyzeBindAdapter>,
            index: usize,
            subpartition_histograms: bool,
        ) -> i32;
        fn select_analyze_histogram(
            ctx: Pin<&mut AnalyzeBindAdapter>,
            columns: &[AnalyzeColumnInput<'_>],
            buckets: u64,
        ) -> i32;
        fn prune_analyze_columns(ctx: Pin<&mut AnalyzeBindAdapter>) -> i32;
        fn check_analyze_writable(ctx: &AnalyzeExecutionAdapter) -> i32;
        fn commit_before_analyze(ctx: Pin<&mut AnalyzeExecutionAdapter>) -> i32;
        fn cancel_automatic_analyze(ctx: Pin<&mut AnalyzeExecutionAdapter>) -> i32;
        fn prepare_analyze_stats(
            ctx: Pin<&mut AnalyzeExecutionAdapter>,
            degree: u64,
            rows: u64,
        ) -> i32;
        fn delete_analyze_histogram(ctx: Pin<&mut AnalyzeExecutionAdapter>) -> i32;
        fn begin_analyze_gather(ctx: Pin<&mut AnalyzeExecutionAdapter>, count: usize) -> i32;
        fn gather_analyze_stats(ctx: Pin<&mut AnalyzeExecutionAdapter>, index: usize) -> i32;
        fn finish_analyze_gather(ctx: Pin<&mut AnalyzeExecutionAdapter>, failed: usize, code: i32);

        type OutlineBindAdapter;
        type OutlineExecutionAdapter;
        fn resolve_outline_target(
            ctx: Pin<&mut OutlineBindAdapter>,
            explicit_db: bool,
            database: &[u8],
            name: &[u8],
        ) -> AccessNameFact;
        fn bind_outline_query(ctx: Pin<&mut OutlineBindAdapter>, node: &Node) -> i32;
        fn read_outline_source(ctx: Pin<&mut OutlineBindAdapter>, node: &Node)
            -> OutlineSourceFact;
        fn outline_signature(
            ctx: Pin<&mut OutlineExecutionAdapter>,
            sql: &[u8],
            format: bool,
            filter_hints: bool,
        ) -> OutlineSourceFact;
        fn render_outline_plan(ctx: Pin<&mut OutlineExecutionAdapter>) -> OutlineSourceFact;
        fn release_outline_schema(ctx: Pin<&mut OutlineExecutionAdapter>, retained: bool) -> i32;
        fn write_outline_create(
            ctx: Pin<&mut OutlineExecutionAdapter>,
            target: OutlineTargetInput<'_>,
            replace: bool,
            content: OutlineContentInput<'_>,
        ) -> i32;
        fn write_outline_alter(
            ctx: Pin<&mut OutlineExecutionAdapter>,
            target: OutlineTargetInput<'_>,
            content: OutlineContentInput<'_>,
        ) -> i32;
        fn write_outline_drop(
            ctx: Pin<&mut OutlineExecutionAdapter>,
            target: OutlineTargetInput<'_>,
        ) -> i32;

        fn access_catalog_options(ctx: &ObResolverParams) -> AccessCatalogOptions;
        fn select_privilege_names(
            ctx: Pin<&mut ObResolverParams>,
            scope: AccessScope,
            explicit_db: bool,
            database: &[u8],
            name: &[u8],
        ) -> AccessNameFact;
        fn normalize_privilege_names(
            ctx: Pin<&mut ObResolverParams>,
            database: &[u8],
            name: &[u8],
        ) -> AccessNameFact;
        fn lookup_privilege_object(
            ctx: Pin<&mut ObResolverParams>,
            kind: PrivilegeObject,
            database: &[u8],
            name: &[u8],
            granting: bool,
        ) -> AccessObjectFact;
        fn check_privilege_table(
            ctx: Pin<&mut ObResolverParams>,
            database: &[u8],
            table: &[u8],
            exists: &mut bool,
        ) -> i32;
        fn resolve_privilege_member(
            ctx: Pin<&mut ObResolverParams>,
            spec: &Node,
            grant: bool,
        ) -> UserIdentityFact;
        fn lookup_revocable_member(
            ctx: Pin<&mut ObResolverParams>,
            account: AccountLookup<'_>,
        ) -> AccessMemberFact;
        fn check_revocable_member(ctx: Pin<&mut ObResolverParams>, id: u64) -> i32;
        fn check_revoke_all_authorization(ctx: Pin<&mut ObResolverParams>) -> i32;
        fn encode_access_privilege(privilege: Privilege, scope: AccessScope) -> i64;
        fn read_access_actor(ctx: &ObExecContext) -> AccessActorFact;
        fn apply_object_grant(
            ctx: &ObExecContext,
            target: AccessTargetInput<'_>,
            mask: i64,
            columns: &[AccessColumnInput<'_>],
            members: &[NewUserInput<'_>],
            auto_create: bool,
            ddl_sql: &[u8],
        ) -> i32;
        fn apply_global_revoke(
            ctx: &ObExecContext,
            mask: i64,
            all: bool,
            member: u64,
            ddl_sql: &[u8],
        ) -> i32;
        fn apply_database_revoke(
            ctx: &ObExecContext,
            db: &[u8],
            mask: i64,
            member: u64,
            ddl_sql: &[u8],
        ) -> i32;
        fn apply_table_revoke(
            ctx: &ObExecContext,
            target: AccessTargetInput<'_>,
            mask: i64,
            columns: &[AccessColumnInput<'_>],
            actor: AccessActorInput<'_>,
            member: u64,
            ddl_sql: &[u8],
        ) -> i32;
        fn apply_routine_revoke(
            ctx: &ObExecContext,
            target: AccessTargetInput<'_>,
            mask: i64,
            actor: AccessActorInput<'_>,
            member: u64,
            ddl_sql: &[u8],
        ) -> i32;

        fn resolve_membership_member(
            ctx: Pin<&mut ObResolverParams>,
            spec: &Node,
        ) -> RoleCatalogEntry;
        fn lookup_membership_member(
            ctx: Pin<&mut ObResolverParams>,
            name: AccountLookup<'_>,
            revoke: bool,
        ) -> MembershipMemberFact;
        fn lookup_membership_role(ctx: Pin<&mut ObResolverParams>, spec: &Node)
            -> RoleCatalogEntry;
        fn revoke_role_limit() -> usize;
        fn require_membership_context(ctx: Pin<&mut ObResolverParams>) -> i32;
        fn authorize_role_membership(ctx: Pin<&mut ObResolverParams>, roles: &[u64]) -> i32;
        fn grant_role_membership(
            ctx: &ObExecContext,
            roles: &[AccountLookup<'_>],
            members: &[AccountLookup<'_>],
            admin_option: bool,
            ddl_sql: &[u8],
        ) -> i32;
        fn revoke_role_membership(
            ctx: &ObExecContext,
            roles: &[u64],
            member: u64,
            ddl_sql: &[u8],
        ) -> i32;

        fn role_activation_actor(ctx: &ObResolverParams) -> u64;
        fn read_role_session_member(ctx: &ObResolverParams) -> RoleCatalogEntry;
        fn lookup_default_role_member(
            ctx: Pin<&mut ObResolverParams>,
            spec: &Node,
            alter_user: bool,
        ) -> RoleCatalogEntry;
        fn lookup_activation_role(ctx: Pin<&mut ObResolverParams>, spec: &Node)
            -> RoleCatalogEntry;
        fn check_default_role_authorization(ctx: Pin<&mut ObResolverParams>, external: bool)
            -> i32;
        fn read_session_role_defaults(ctx: &ObExecContext) -> SessionRoles;
        fn use_session_roles(ctx: &ObExecContext, roles: &[u64]) -> i32;
        fn write_default_roles(
            ctx: &ObExecContext,
            members: &[u64],
            selection: DefaultRoleSelection,
            roles: &[u64],
            ddl_sql: &[u8],
        ) -> i32;

        fn resolve_password_account(
            ctx: Pin<&mut ObResolverParams>,
            account: &Node,
        ) -> UserIdentityFact;
        fn read_password_actor(ctx: &ObResolverParams) -> UserIdentityFact;
        fn check_password_target(
            ctx: Pin<&mut ObResolverParams>,
            account: AccountLookup<'_>,
        ) -> i32;
        fn write_account_password(ctx: &ObExecContext, change: PasswordUpdate<'_>)
            -> PasswordWrite;
        fn clear_password_expiration(ctx: &ObExecContext, username: &[u8]);

        fn create_login_accounts(
            ctx: &ObExecContext,
            users: &[NewUserInput<'_>],
            tls: UserTlsInput<'_>,
            limits: UserConnectionLimits,
            if_not_exists: bool,
            ddl_sql: &[u8],
        ) -> AccountWriteResult;

        fn read_mutation_accounts(
            ctx: &ObResolverParams,
            accounts: &[MutationAccountInput<'_>],
            mode: AccountMutationMode,
        ) -> MutationAccountSnapshot;
        fn create_roles(
            ctx: &ObExecContext,
            roles: &[AccountLookup<'_>],
            if_not_exists: bool,
        ) -> i32;
        fn drop_accounts(
            ctx: &ObExecContext,
            accounts: &[AccountLookup<'_>],
            role: bool,
        ) -> AccountWriteResult;
        fn rename_accounts(ctx: &ObExecContext, accounts: &[RenamePair<'_>]) -> AccountWriteResult;

        fn read_account_catalog(
            ctx: &ObResolverParams,
            accounts: &[AccountLookup<'_>],
        ) -> AccountCatalogSnapshot;
        fn apply_account_lock(
            ctx: &ObExecContext,
            accounts: &[AccountLookup<'_>],
            locked: bool,
        ) -> AccountUpdateResult;

        fn cache_limits(ctx: &ObResolverParams, needs_session: bool) -> CacheLimitsResult;
        fn resolve_cache_namespace(name: &[u8]) -> CacheNumberResult;
        fn resolve_cache_schema_id(syntax: &Node) -> CacheNumberResult;
        fn read_cache_databases(names: &[CacheDatabaseInput<'_>]) -> CacheDatabaseResult;
        fn evict_cache(request: CacheExecution<'_>) -> i32;

        fn read_configuration_value(
            ctx: Pin<&mut ObResolverParams>,
            name: &[u8],
            value: &Node,
        ) -> ConfigurationValue;
        fn read_configuration_reset(name: &[u8]) -> ConfigurationValue;
        fn write_configuration(ctx: &ObExecContext, updates: &[ConfigurationWrite<'_>]) -> i32;

        fn minor_freeze(ctx: &ObExecContext, tablet_id: u64) -> i32;
        fn major_freeze(ctx: &ObExecContext) -> FreezeResult;
        fn tablet_major_freeze(ctx: &ObExecContext, tablet_id: u64) -> i32;
        fn transition_role(operation: TransitionOperation, verify: bool) -> i32;
        fn set_tracepoint(ctx: &ObExecContext, request: TracepointRequest<'_>) -> i32;

        fn suspend_merge(ctx: &ObExecContext) -> i32;
        fn resume_merge(ctx: &ObExecContext) -> i32;
        fn clear_merge_error(ctx: &ObExecContext) -> i32;
        fn cancel_task(ctx: &ObExecContext, id: &[u8]) -> i32;
        fn normalize_fork_databases(
            ctx: &ObResolverParams,
            source: &[u8],
            destination: &[u8],
        ) -> DatabaseNameResult;
        fn normalize_definition_name(
            ctx: &ObResolverParams,
            name: &[u8],
            use_current: bool,
            existing: bool,
        ) -> DefinitionName;
        fn read_encoding_options(options: &[EncodingLookup<'_>]) -> Vec<EncodingNameFact>;
        fn read_server_encoding(ctx: &ObResolverParams) -> EncodingFact;
        fn submit_create_database(
            ctx: &ObExecContext,
            name: &[u8],
            if_not_exists: bool,
            options: DefinitionOptions,
            ddl_sql: &[u8],
        ) -> i32;
        fn submit_alter_database(
            ctx: &ObExecContext,
            name: &[u8],
            options: DefinitionOptions,
            ddl_sql: &[u8],
        ) -> i32;
        fn current_database_is(ctx: &ObExecContext, name: &[u8]) -> bool;
        fn update_session_database_encoding(ctx: &ObExecContext, collation: u16) -> i32;
        fn read_drop_database_facts(ctx: &ObResolverParams, name: &[u8]) -> DatabaseDropFacts;
        fn submit_drop_database(
            ctx: &ObExecContext,
            name: &[u8],
            if_exists: bool,
            to_recyclebin: bool,
            ddl_sql: &[u8],
        ) -> DropResult;
        fn drop_database_matches_current(ctx: &ObExecContext, name: &[u8]) -> CurrentDatabaseMatch;
        fn clear_current_database(ctx: &ObExecContext, collation: &[u8]) -> i32;
        fn submit_fork_database(
            ctx: &ObExecContext,
            source: &[u8],
            destination: &[u8],
            ddl_sql: &[u8],
        ) -> ForkResult;
        fn restore_recycled_database(
            ctx: &ObExecContext,
            source: &[u8],
            target: &[u8],
            ddl_sql: &[u8],
        ) -> i32;
        fn purge_recycled_database(ctx: &ObExecContext, database: &[u8], ddl_sql: &[u8]) -> i32;
    }

    extern "Rust" {
        type TableChangeFilter;
        fn table_change_filter(tables: &[u64]) -> Box<TableChangeFilter>;
        fn matches(self: &TableChangeFilter, code: i64, table: u64) -> bool;
        fn is_table_ddl_operation(code: i64) -> bool;

        type PackageBinding;
        fn bind_package_command(statement: &Node, ctx: &ObResolverParams) -> Box<PackageBinding>;
        fn package_status(self: &PackageBinding) -> PackageBindingStatus;
        fn package_error_code(self: &PackageBinding) -> i32;
        fn package_operation(self: &PackageBinding) -> PackageOperation;
        fn package_database(self: &PackageBinding) -> &[u8];
        fn package_name(self: &PackageBinding) -> &[u8];
        fn package_needs_replace(self: &PackageBinding) -> bool;
        fn package_invoker_rights(self: &PackageBinding) -> bool;
        fn package_has_bad_label(self: &PackageBinding) -> bool;
        fn package_bad_label(self: &PackageBinding) -> &[u8];
        fn package_authorization(self: &PackageBinding) -> PackageAuthorization;
        fn execute_package(self: &PackageBinding, ctx: Pin<&mut PackageApplyAdapter>) -> i32;

        type TriggerBinding;
        fn bind_trigger_definition(
            syntax: &Node,
            ctx: Pin<&mut TriggerDefinitionAdapter>,
        ) -> Box<TriggerBinding>;
        fn trigger_status(self: &TriggerBinding) -> TriggerBindingStatus;
        fn trigger_error_code(self: &TriggerBinding) -> i32;
        fn trigger_order_name(self: &TriggerBinding) -> &[u8];
        fn trigger_has_base_table(self: &TriggerBinding) -> bool;
        fn trigger_base_database(self: &TriggerBinding) -> &[u8];
        fn trigger_base_table(self: &TriggerBinding) -> &[u8];
        fn execute_trigger(
            self: &TriggerBinding,
            ctx: Pin<&mut TriggerApplyAdapter>,
        ) -> TriggerExecutionResult;

        type RoutineDefinitionBinding;
        fn bind_create_routine(
            statement: &Node,
            ctx: Pin<&mut RoutineDefinitionAdapter>,
        ) -> Box<RoutineDefinitionBinding>;
        fn routine_definition_status(self: &RoutineDefinitionBinding) -> RoutineDefinitionStatus;
        fn routine_definition_code(self: &RoutineDefinitionBinding) -> i32;
        fn execute_create_routine(
            self: &RoutineDefinitionBinding,
            ctx: Pin<&mut RoutineCreationAdapter>,
        ) -> RoutineCreateResult;

        type RoutineMutationBinding;
        fn bind_routine_mutation(
            statement: &Node,
            ctx: Pin<&mut RoutineCatalogAdapter>,
        ) -> Box<RoutineMutationBinding>;
        fn routine_status(self: &RoutineMutationBinding) -> RoutineMutationStatus;
        fn routine_catalog_code(self: &RoutineMutationBinding) -> i32;
        fn routine_database(self: &RoutineMutationBinding) -> &[u8];
        fn routine_name(self: &RoutineMutationBinding) -> &[u8];
        fn routine_kind(self: &RoutineMutationBinding) -> RoutineKind;
        fn execute_routine_mutation(
            self: &RoutineMutationBinding,
            ctx: Pin<&mut RoutineApplyAdapter>,
        ) -> i32;

        type ViewBinding;
        fn bind_view_statement(
            statement: &Node,
            ctx: Pin<&mut ViewDefinitionAdapter>,
        ) -> Box<ViewBinding>;
        fn view_status(self: &ViewBinding) -> ViewBindingStatus;
        fn view_error_code(self: &ViewBinding) -> i32;
        fn duplicate_alias(self: &ViewBinding) -> &[u8];
        fn execute_view(self: &ViewBinding, ctx: Pin<&mut ViewSubmissionAdapter>) -> i32;

        type CreateIndexBinding;
        fn bind_index_definition(
            syntax: &Node,
            ctx: Pin<&mut IndexDefinitionAdapter>,
        ) -> Box<CreateIndexBinding>;
        fn index_definition_status(self: &CreateIndexBinding) -> IndexDefinitionStatus;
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
        fn index_definition_code(self: &CreateIndexBinding) -> i32;
        fn index_database(self: &CreateIndexBinding) -> &[u8];
        fn index_table(self: &CreateIndexBinding) -> &[u8];
        fn execute_index_build(
            self: &CreateIndexBinding,
            ctx: Pin<&mut CreateIndexAdapter>,
            system_index: bool,
        ) -> IndexBuildResult;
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

        fn dispatch_command(route: DispatchRoute, ctx: Pin<&mut DispatchAdapter>) -> i32;

        type SessionKillBinding;
        fn bind_session_kill(
            statement: &Node,
            compiler: Pin<&mut SessionKillCompiler>,
        ) -> Box<SessionKillBinding>;
        fn kill_bind_status(self: &SessionKillBinding) -> i32;
        fn execute_session_kill(
            self: &SessionKillBinding,
            ctx: Pin<&mut SessionKillAdapter>,
        ) -> SessionKillResult;

        type TableLockBinding;
        fn bind_table_lock(
            statement: &Node,
            enabled: bool,
            compiler: Pin<&mut TableLockCompiler>,
        ) -> Box<TableLockBinding>;
        fn table_lock_bind_status(self: &TableLockBinding) -> i32;
        fn execute_table_lock(
            self: &TableLockBinding,
            enabled: bool,
            ctx: Pin<&mut TableLockAdapter>,
        ) -> i32;

        type GlobalVariableBinding;
        fn bind_global_variables(statement: &Node) -> Box<GlobalVariableBinding>;
        fn has_global_assignments(self: &GlobalVariableBinding) -> bool;
        fn global_variables_require_privilege(self: &GlobalVariableBinding) -> bool;
        fn execute_global_variables(
            self: &GlobalVariableBinding,
            count: usize,
            ctx: Pin<&mut VariableUpdateAdapter>,
        ) -> i32;

        type TableAlterationBinding;
        fn bind_table_alteration(
            statement: &Node,
            compiler: Pin<&mut AlterTableCompileAdapter>,
            compressors: &[TableCompressorName<'_>],
        ) -> Box<TableAlterationBinding>;
        fn alteration_status(self: &TableAlterationBinding) -> AlterDefinitionStatus;
        fn alteration_constraint_name(self: &TableAlterationBinding) -> &[u8];
        fn alteration_compiler_code(self: &TableAlterationBinding) -> i32;
        fn alteration_database(self: &TableAlterationBinding) -> &[u8];
        fn alteration_table(self: &TableAlterationBinding) -> &[u8];
        fn execute_table_alteration(
            self: &TableAlterationBinding,
            ctx: Pin<&mut AlterTableExecutionAdapter>,
        ) -> i32;

        fn effective_ddl_parallelism(hint: u64, table: u64, session: &ObSQLSessionInfo) -> DdlParallelismDegree;
        fn bind_alter_index_layout(declared: IndexForm, effective: IndexForm, global: bool,
            table_partitioned: bool) -> IndexStorageBinding;
        fn bind_inline_index_layout(
            index: &CreationIndex<'_>, effective_form: IndexForm, table_partitioned: bool,
            heap_organized: bool, has_heap_primary: bool,
        ) -> IndexStorageBinding;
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
        fn classify_index_expression(expression: &[u8], max_bytes: usize) -> IndexExpressionKind;
        fn bind_index_key_expression(expression: &[u8], max_bytes: usize, form: IndexForm,
            explicit_direction: bool) -> IndexKeyExpression;
        fn multivalue_array_definition(scalar: &[u8], max_bytes: usize) -> Vec<u8>;
        fn matches_multivalue_array_definition(scalar: &[u8], array: &[u8], max_bytes: usize) -> bool;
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
        fn generate_create_base_schema(
            catalog: Pin<&mut CreateBaseCatalog>, has_explicit_identity: bool, constraints: usize,
        ) -> CreateBaseResult;
        fn persist_create_schemas(catalog: Pin<&mut CreateSchemaCatalog>, schemas: usize) -> i32;
        fn persist_create_tablets(catalog: Pin<&mut CreateTabletCatalog>, schemas: usize) -> i32;
        fn clone_create_like_base_schema(catalog: Pin<&mut CopyBaseCatalog>, temporary: bool) -> i32;
        fn copy_create_auxiliary_schemas(catalog: Pin<&mut CopyAuxiliaryCatalog>) -> CopyAuxiliaryResult;
        fn generate_create_auxiliary_schemas(catalog: Pin<&mut CreateAuxiliaryCatalog>, indexes: usize) -> i32;
        fn generate_created_foreign_keys(generator: Pin<&mut CreateForeignKeyGenerator>, count: usize,
            has_replacement: bool, replacement: u64) -> i32;
        fn stage_create_mock_parent(
            catalog: Pin<&mut CreateMockStagingCatalog>, is_mock: bool, had_previous: bool, previous: u64,
        ) -> MockStagingResult;
        fn publish_created_mock_parents(
            catalog: Pin<&mut MockPublicationCatalog>, count: usize, has_replacement: bool,
            replacement: u64, parent: u64,
        ) -> MockPublicationResult;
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
        fn check_mock_replacement_columns(
            reader: Pin<&mut ReplacementColumnReader>, foreign_keys: usize, max_columns: usize,
        ) -> ReplacementColumnResult;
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
        fn build_creation_index_keys(
            writer: Pin<&mut CreationIndexKeyWriter>, columns: &[IndexColumnInput<'_>],
            form: IndexForm, limit: i64, invalid_form: i32,
        ) -> InlineKeyBuildResult;
        fn prepare_creation_inline_index(
            writer: Pin<&mut CreationIndexPreparation>, declared: bool, local_partition: bool,
        ) -> InlineIndexPreparationResult;
        fn materialize_creation_inline_index(writer: Pin<&mut CreationIndexMaterialization>, partitioned: bool) -> i32;
        fn inline_index_width(input: InlineIndexWidth) -> InlineIndexWidthResult;
        fn validate_index_key_catalog(
            catalog: &IndexKeyCatalog, columns: usize, byte_limit: i64,
            fulltext_bytes: i64, hybrid_vector: bool,
        ) -> IndexKeyResult;
        unsafe fn bind_column_name<'a>(
            reference: &'a Node, database: &[u8], table: &[u8],
        ) -> BoundColumnName<'a>;
        fn apply_normal_column_attributes(
            attributes: &[Node], ctx: Pin<&mut ColumnAttributeAdapter>, facts: ColumnAttributeFacts,
        ) -> ColumnAttributeResult;
        fn apply_generated_column_attributes(
            attributes: &[Node], ctx: Pin<&mut ColumnAttributeAdapter>, create: bool,
        ) -> ColumnAttributeResult;
        fn implicit_timestamp_default(facts: TimestampDefaultFacts) -> ImplicitTimestampDefault;

        unsafe fn bind_default_value<'a>(
            node: &'a Node, context: &DefaultLiteralContext,
        ) -> BoundDefaultValue<'a>;

        unsafe fn bind_enum_set_members<'a>(node: &'a Node) -> Vec<BoundEnumSetMember<'a>>;
        fn enum_set_display_length(is_set: bool, character_counts: &[i32], separator_length: i32) -> i32;
        fn validate_enum_set_members(
            members: &[EnumSetMemberFact<'_>],
            is_set: bool,
            separator_length: i32,
            collation: i32,
            strict: bool,
        ) -> EnumSetValidation;

        unsafe fn bind_column_type<'a>(
            node: &'a Node, options: ColumnTypeOptions,
        ) -> BoundColumnType<'a>;

        type TableCreationBinding;
        fn bind_table_creation(
            statement: &Node,
            compiler: Pin<&mut CreateTableCompileAdapter>,
            compressors: &[TableCompressorName<'_>],
        ) -> Box<TableCreationBinding>;
        fn creation_status(self: &TableCreationBinding) -> TableCreationStatus;
        fn creation_compiler_code(self: &TableCreationBinding) -> i32;
        fn creation_diagnostic_name(self: &TableCreationBinding) -> &[u8];
        fn creation_column_name_status(self: &TableCreationBinding) -> CreationColumnNameStatus;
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
        fn admit_create_like(catalog: Pin<&mut CreateLikeCatalog>, if_not_exists: bool) -> CreateLikeResult;
        fn admit_create_view_name(
            catalog: Pin<&mut ViewNameCatalog>, allow_replacement: bool, require_existing: bool,
        ) -> ViewNameResult;
        fn generate_view_schema(
            catalog: Pin<&mut ViewGenerationCatalog>, replacing: bool, original_id: u64,
        ) -> ViewGenerationResult;
        fn persist_view_schema(catalog: Pin<&mut ViewPersistenceCatalog>, replacing: bool) -> ViewPersistenceResult;
        fn prefetch_create_catalog(
            catalog: Pin<&mut CreatePrefetchCatalog>, temporary: bool, inner: bool, parents: usize,
        ) -> PrefetchResult;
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
        fn bind_check_rename_references(catalog: &CheckRenameCatalog, count: usize) -> CheckRenameStatus;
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
        fn check_schema_row_width(
            reader: &RowWidthReader, check: RowWidthCheck, layout: RowWidthLayout, count: usize,
        ) -> RowWidthResult;
        fn validate_schema_columns(
            reader: &SchemaColumnReader, layout: &SchemaColumnLayout, count: usize, count_varchar_bytes: bool,
        ) -> SchemaColumnResult;
        fn check_partition_key_coverage(
            reader: &PartitionKeyCoverageReader, partitioned: bool, has_primary_key: bool,
            partition_keys: usize, subpartition_keys: usize,
        ) -> PartitionCoverageResult;
        fn plan_subpartition_elements(family: SubpartitionFamily, elements: &[BoundPartitionElement<'_>],
            hash_count: i64, key_width: i64, alter_add: bool) -> SubpartitionElementsPlan;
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
        fn plan_added_partition_layout(elements: &[BoundPartitionElement<'_>], single_level: bool,
            has_template: bool, template_valid: bool, hash_children: bool) -> AddedPartitionPlan;
        fn write_default_added_subpartition_name(parent: &[u8], buffer: &mut [u8]) -> HashPartitionNameResult;
        fn write_hash_partition_name(index: i64, uppercase: bool, individual: bool,
            parent: &[u8], buffer: &mut [u8]) -> HashPartitionNameResult;
        fn preflight_partition_names(elements: &[BoundPartitionElement<'_>], limit: usize) -> PartitionNameResult;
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
        fn bind_partition_elements(
            writer: Pin<&mut PartitionElementWriter>, elements: &[BoundPartitionElement<'_>],
            family: PartitionElementKind, target: PartitionElementTarget, key_count: usize,
        ) -> PartitionElementBindingResult;
        fn generate_default_partition_elements(
            writer: Pin<&mut DefaultPartitionElementWriter>, kind: DefaultPartitionElementKind,
            target: PartitionElementTarget, count: i64, width: i64, parent_name: &[u8], name_buffer: &mut [u8],
        ) -> DefaultPartitionElementResult;
        fn bind_partition_key_expressions(
            binder: Pin<&mut PartitionKeyExpressionBinder>, node: &Node, field_limit: usize, check_duplicates: bool,
        ) -> PartitionKeyExpressionResult;
        fn bind_partition_function(
            binder: Pin<&mut PartitionFunctionBinder>, family: PartitionFamily,
            implicit_key: bool, has_hash_context: bool,
        ) -> PartitionFunctionResult;
        fn stored_partition_function_source(
            text: &[u8], kind: StoredPartitionFunctionKind, inner_table: bool,
        ) -> StoredPartitionFunctionSource;
        fn stored_partition_function_body(node: &Node) -> &Node;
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
        fn creation_database(self: &TableCreationBinding) -> &[u8];
        fn creation_table(self: &TableCreationBinding) -> &[u8];
        fn creation_insert_mode(self: &TableCreationBinding) -> CreationInsertMode;
        fn execute_table_creation(
            self: &TableCreationBinding,
            ctx: Pin<&mut CreateTableExecutionAdapter>,
        ) -> i32;

        type AnalyzeBinding;
        fn bind_analyze_table(
            statement: &Node,
            ctx: Pin<&mut AnalyzeBindAdapter>,
        ) -> Box<AnalyzeBinding>;
        fn analyze_status(self: &AnalyzeBinding) -> AnalyzeBindStatus;
        fn analyze_code(self: &AnalyzeBinding) -> i32;
        fn analyze_duplicate_table(self: &AnalyzeBinding) -> &[u8];
        fn analyze_table_count(self: &AnalyzeBinding) -> usize;
        fn analyze_table_database(self: &AnalyzeBinding, index: usize) -> &[u8];
        fn analyzed_table(self: &AnalyzeBinding, index: usize) -> &[u8];
        fn execute_analyze(self: &AnalyzeBinding, ctx: Pin<&mut AnalyzeExecutionAdapter>) -> i32;

        type OutlineBinding;
        fn bind_outline(statement: &Node, ctx: Pin<&mut OutlineBindAdapter>)
            -> Box<OutlineBinding>;
        fn outline_bind_status(self: &OutlineBinding) -> OutlineBindStatus;
        fn outline_bind_code(self: &OutlineBinding) -> i32;
        fn outline_bound_database(self: &OutlineBinding) -> &[u8];
        fn execute_outline(
            self: &OutlineBinding,
            ctx: Pin<&mut OutlineExecutionAdapter>,
        ) -> OutlineExecutionResult;

        type PrivilegeChangeBinding;
        fn bind_privilege_change(
            statement: &Node,
            ctx: Pin<&mut ObResolverParams>,
            max_name_len: usize,
        ) -> Box<PrivilegeChangeBinding>;
        fn privilege_bind_status(self: &PrivilegeChangeBinding) -> PrivilegeBindStatus;
        fn privilege_bind_code(self: &PrivilegeChangeBinding) -> i32;
        fn privilege_error_detail(self: &PrivilegeChangeBinding) -> AccessNameFact;
        fn access_scope(self: &PrivilegeChangeBinding) -> AccessScope;
        fn access_object(self: &PrivilegeChangeBinding) -> AccessObject;
        fn access_database(self: &PrivilegeChangeBinding) -> &[u8];
        fn access_name(self: &PrivilegeChangeBinding) -> &[u8];
        fn access_mask(self: &PrivilegeChangeBinding) -> i64;
        fn access_column_count(self: &PrivilegeChangeBinding) -> usize;
        fn access_column(self: &PrivilegeChangeBinding, index: usize) -> &[u8];
        fn access_column_mask(self: &PrivilegeChangeBinding, index: usize) -> i64;
        fn access_create_user_privilege(self: &PrivilegeChangeBinding) -> bool;
        fn access_revoke_all(self: &PrivilegeChangeBinding) -> bool;
        fn access_revoked_members(self: &PrivilegeChangeBinding) -> &[u64];
        fn execute_privilege_change(
            self: &PrivilegeChangeBinding,
            ctx: &ObExecContext,
            ddl_sql: &[u8],
        ) -> i32;

        type RoleMembershipBinding;
        fn bind_role_membership(
            statement: &Node,
            ctx: Pin<&mut ObResolverParams>,
        ) -> Box<RoleMembershipBinding>;
        fn role_membership_status(self: &RoleMembershipBinding) -> RoleMembershipStatus;
        fn role_membership_code(self: &RoleMembershipBinding) -> i32;
        fn role_membership_diagnostic(self: &RoleMembershipBinding) -> RoleDiagnostic;
        fn execute_role_membership(
            self: &RoleMembershipBinding,
            ctx: &ObExecContext,
            ddl_sql: &[u8],
        ) -> i32;

        type RoleActivationBinding;
        fn bind_role_activation(
            statement: &Node,
            ctx: Pin<&mut ObResolverParams>,
        ) -> Box<RoleActivationBinding>;
        fn role_activation_status(self: &RoleActivationBinding) -> RoleActivationStatus;
        fn role_activation_code(self: &RoleActivationBinding) -> i32;
        fn role_activation_diagnostic(self: &RoleActivationBinding) -> RoleDiagnostic;
        fn session_role_activation(self: &RoleActivationBinding) -> bool;
        fn execute_role_activation(
            self: &RoleActivationBinding,
            ctx: &ObExecContext,
            ddl_sql: &[u8],
        ) -> i32;

        type PasswordChangeBinding;
        fn bind_password_change(
            statement: &Node,
            ctx: Pin<&mut ObResolverParams>,
        ) -> Box<PasswordChangeBinding>;
        fn password_status(self: &PasswordChangeBinding) -> UserCreationStatus;
        fn password_catalog_code(self: &PasswordChangeBinding) -> i32;
        fn password_for_current_account(self: &PasswordChangeBinding) -> bool;
        fn execute_password_change(self: &PasswordChangeBinding, ctx: &ObExecContext) -> i32;

        type UserCreationBinding;
        fn bind_create_user(
            statement: &Node,
            ctx: Pin<&mut ObResolverParams>,
            max_name_len: usize,
        ) -> Box<UserCreationBinding>;
        fn user_creation_status(self: &UserCreationBinding) -> UserCreationStatus;
        fn user_creation_code(self: &UserCreationBinding) -> i32;
        fn user_creation_detail(self: &UserCreationBinding) -> &[u8];
        fn execute_create_user(
            self: &UserCreationBinding,
            ctx: &ObExecContext,
            ddl_sql: &[u8],
        ) -> AccountMutationResult;

        type AccountMutationBinding;
        fn bind_account_mutation(
            statement: &Node,
            ctx: &ObResolverParams,
            max_name_len: usize,
        ) -> Box<AccountMutationBinding>;
        fn status(self: &AccountMutationBinding) -> AccountMutationStatus;
        fn catalog_error(self: &AccountMutationBinding) -> i32;
        fn execute_account_mutation(
            self: &AccountMutationBinding,
            ctx: &ObExecContext,
        ) -> AccountMutationResult;

        type AccountLockBinding;
        fn bind_account_lock(statement: &Node, ctx: &ObResolverParams) -> Box<AccountLockBinding>;
        // C++ consumes the diagnostic before moving or dropping the binding.
        unsafe fn diagnostic<'a>(self: &'a AccountLockBinding) -> AccountLockDiagnostic<'a>;
        fn execute_account_lock(
            self: &AccountLockBinding,
            ctx: &ObExecContext,
        ) -> AccountLockResult;

        type TableMutationBinding;
        fn bind_table_mutation(
            statement: &Node,
            ctx: &TableMutationCatalogAdapter,
        ) -> Box<TableMutationBinding>;
        fn status(self: &TableMutationBinding) -> TableMutationStatus;
        fn catalog_error(self: &TableMutationBinding) -> i32;
        fn duplicate_table(self: &TableMutationBinding) -> &[u8];
        fn foreign_key_index(self: &TableMutationBinding) -> &[u8];
        fn mutation_table(self: &TableMutationBinding) -> &[u8];
        // Borrowed fields refer to the bound request owned by the SQL statement.
        unsafe fn table_mutation_privileges<'a>(
            self: &'a TableMutationBinding,
        ) -> Vec<MutationPrivilege<'a>>;
        fn execute_table_mutation(
            self: &TableMutationBinding,
            ctx: &ObExecContext,
            ddl_sql: &[u8],
        ) -> MutationSubmission;

        type TableComparisonBinding;
        fn bind_table_comparison(
            statement: &Node,
            ctx: &ComparisonCatalogAdapter,
        ) -> Box<TableComparisonBinding>;
        fn status(self: &TableComparisonBinding) -> ComparisonStatus;
        fn catalog_error(self: &TableComparisonBinding) -> i32;
        fn diff_sql(self: &TableComparisonBinding) -> &[u8];
        // The statement keeps the binding alive for privilege checking.
        unsafe fn merge_privileges<'a>(self: &'a TableComparisonBinding) -> TablePair<'a>;
        fn execute_table_merge(
            self: &TableComparisonBinding,
            session: Pin<&mut MergeSessionAdapter>,
        ) -> MergeResult;

        type TableCopyBinding;
        fn bind_table_copy(
            statement: &Node,
            ctx: &TableCopyCatalogAdapter,
        ) -> Box<TableCopyBinding>;
        fn status(self: &TableCopyBinding) -> TableCopyStatus;
        fn catalog_error(self: &TableCopyBinding) -> i32;
        fn rejected_table(self: &TableCopyBinding) -> &[u8];
        fn causes_implicit_commit(self: &TableCopyBinding) -> bool;
        // The statement keeps the binding alive for privilege checking.
        unsafe fn table_copy_privileges<'a>(self: &'a TableCopyBinding) -> TablePair<'a>;
        fn execute_table_copy(self: &TableCopyBinding, ctx: &ObExecContext, ddl_sql: &[u8]) -> i32;

        type DatabaseBinding;
        fn bind_database(
            statement: &Node,
            max_name_len: usize,
            ctx: &ObResolverParams,
        ) -> Box<DatabaseBinding>;
        fn name_rules_error(self: &DatabaseBinding) -> i32;
        // Privilege checking uses these names while the resolved statement still owns the binding.
        unsafe fn fork_privileges<'a>(self: &'a DatabaseBinding) -> ForkPrivilegeInput<'a>;
        fn status(self: &DatabaseBinding) -> DatabaseBindStatus;
        fn rejected_name(self: &DatabaseBinding) -> &[u8];
        fn database_name(self: &DatabaseBinding) -> &[u8];
        fn charset_conflict(self: &DatabaseBinding) -> DefinitionConflict;
        fn execute_database(
            self: &DatabaseBinding,
            ctx: &ObExecContext,
            ddl_sql: &[u8],
        ) -> DatabaseExecution;

        type ManagementBinding;
        fn bind_management(
            statement: &Node,
            ctx: Pin<&mut ObResolverParams>,
        ) -> Box<ManagementBinding>;
        fn status(self: &ManagementBinding) -> ManagementBindStatus;
        fn adapter_error(self: &ManagementBinding) -> i32;
        fn execute_management(
            self: &ManagementBinding,
            ctx: &ObExecContext,
            trace_capacity: usize,
        ) -> ManagementResult;
    }
}

const ERR_UNEXPECTED: i32 = -4016;

enum ManagementDiagnostic {
    Core(ManagementBindError),
    Configuration(configuration::BindError<i32>),
    Cache(cache::BindError<i32>),
}

struct ManagementBinding(Result<Option<ManagementCommand>, ManagementDiagnostic>);

fn bind_management(
    statement: &Node,
    mut ctx: Pin<&mut ffi::ObResolverParams>,
) -> Box<ManagementBinding> {
    let request = match Configuration::bind(statement, &mut ConfigurationAdapter(ctx.as_mut())) {
        Ok(Some(configuration)) => Ok(Some(ManagementCommand::Configuration(configuration))),
        Ok(None) => match CacheCommand::bind(statement, &CacheCatalogAdapter(&ctx)) {
            Ok(Some(cache)) => Ok(Some(ManagementCommand::Cache(cache))),
            Ok(None) => ManagementCommand::bind(statement).map_err(ManagementDiagnostic::Core),
            Err(error) => Err(ManagementDiagnostic::Cache(error)),
        },
        Err(error) => Err(ManagementDiagnostic::Configuration(error)),
    };
    Box::new(ManagementBinding(request))
}

struct ConfigurationAdapter<'a>(Pin<&'a mut ffi::ObResolverParams>);

impl ConfigurationValues for ConfigurationAdapter<'_> {
    type Error = i32;

    fn resolve_option(&mut self, option: &ConfigurationSyntax<'_>) -> Result<ResolvedSetting, i32> {
        let result = match option.action {
            ConfigurationAction::Set { value, .. } => {
                ffi::read_configuration_value(self.0.as_mut(), option.name, value)
            }
            ConfigurationAction::Reset => ffi::read_configuration_reset(option.name),
        };
        service_result(result.code)?;
        Ok(ResolvedSetting {
            name: result.name.into_boxed_slice(),
            value: result.value.into_boxed_slice(),
            value_capacity: result.value_capacity,
            comment_capacity: result.comment_capacity,
        })
    }
}

struct ManagementServiceAdapter<'a>(&'a ffi::ObExecContext);

struct CacheCatalogAdapter<'a>(&'a ffi::ObResolverParams);

impl CacheCatalog for CacheCatalogAdapter<'_> {
    type Error = i32;

    fn limits(&self, needs_session: bool) -> Result<CacheLimits, Self::Error> {
        let result = ffi::cache_limits(self.0, needs_session);
        service_result(result.code)?;
        Ok(CacheLimits {
            sql_id: result.sql_id,
            key_value_name: result.key_value_name,
        })
    }

    fn namespace(&self, name: &[u8]) -> Result<u32, Self::Error> {
        let result = ffi::resolve_cache_namespace(name);
        service_result(result.code)?;
        Ok(result.value as u32)
    }

    fn schema_id(&self, syntax: &Node) -> Result<u64, Self::Error> {
        let result = ffi::resolve_cache_schema_id(syntax);
        service_result(result.code)?;
        Ok(result.value)
    }

    fn databases(&self, names: &[&[u8]]) -> Result<Vec<u64>, Self::Error> {
        let inputs: Vec<_> = names
            .iter()
            .map(|name| ffi::CacheDatabaseInput { name })
            .collect();
        let result = ffi::read_cache_databases(&inputs);
        service_result(result.code)?;
        Ok(result.ids)
    }
}

impl CacheService for ManagementServiceAdapter<'_> {
    type Error = i32;

    fn evict(&mut self, eviction: CacheEviction<'_>) -> Result<(), Self::Error> {
        use ffi::CacheAction as Action;
        use CacheEviction::*;
        let (action, database, text, value) = match eviction {
            Plans => (Action::Plans, None, &[][..], 0),
            PlanSql { database, sql_id } => (Action::PlanSql, database, sql_id, 0),
            Procedures => (Action::Procedures, None, &[][..], 0),
            ProcedureSql { database, sql_id } => (Action::ProcedureSql, database, sql_id, 0),
            ProcedureSchema {
                database,
                schema_id,
            } => (Action::ProcedureSchema, database, &[][..], schema_id),
            ProceduresInDatabase(database) => {
                (Action::ProceduresInDatabase, Some(database), &[][..], 0)
            }
            PreparedStatements => (Action::PreparedStatements, None, &[][..], 0),
            Library(Some(namespace)) => (Action::LibraryNamespace, None, &[][..], namespace.into()),
            Library(None) => (Action::Library, None, &[][..], 0),
            KeyValue(name) => (Action::KeyValue, None, name.unwrap_or_default(), 0),
            DagWarnings => (Action::DagWarnings, None, &[][..], 0),
        };
        service_result(ffi::evict_cache(ffi::CacheExecution {
            action,
            database: database.unwrap_or(u64::MAX),
            text,
            value,
        }))
    }
}

impl ConfigurationService for ManagementServiceAdapter<'_> {
    type Error = i32;

    fn update(&mut self, parameters: &[Parameter]) -> Result<(), i32> {
        let updates: Vec<_> = parameters
            .iter()
            .map(|parameter| match &parameter.update {
                ParameterUpdate::Set { value, comment } => ffi::ConfigurationWrite {
                    name: &parameter.name,
                    value,
                    comment,
                    reset: false,
                },
                ParameterUpdate::Reset { default_value } => ffi::ConfigurationWrite {
                    name: &parameter.name,
                    value: default_value,
                    comment: &[],
                    reset: true,
                },
            })
            .collect();
        service_result(ffi::write_configuration(self.0, &updates))
    }
}

impl StorageService for ManagementServiceAdapter<'_> {
    type Error = i32;

    fn minor_freeze(&mut self, tablet: Option<NonZeroU64>) -> Result<(), i32> {
        service_result(ffi::minor_freeze(self.0, tablet.map_or(0, NonZeroU64::get)))
    }

    fn major_freeze(&mut self) -> Result<StorageOutcome, i32> {
        let result = ffi::major_freeze(self.0);
        service_result(result.code)?;
        Ok(if result.pending {
            StorageOutcome::MajorFreezePending
        } else {
            StorageOutcome::Done
        })
    }

    fn tablet_major_freeze(&mut self, tablet: NonZeroU64) -> Result<(), i32> {
        service_result(ffi::tablet_major_freeze(self.0, tablet.get()))
    }

    fn transition_role(
        &mut self,
        transition: sql_parser::RoleTransition,
        verify: bool,
    ) -> Result<(), i32> {
        use sql_parser::RoleTransition;
        let operation = match transition {
            RoleTransition::ToStandby => ffi::TransitionOperation::Standby,
            RoleTransition::ToPrimary => ffi::TransitionOperation::Primary,
            RoleTransition::FailoverToPrimary => ffi::TransitionOperation::Failover,
        };
        service_result(ffi::transition_role(operation, verify))
    }

    fn set_tracepoint(&mut self, request: &Tracepoint) -> Result<(), i32> {
        service_result(ffi::set_tracepoint(
            self.0,
            ffi::TracepointRequest {
                number: request.number,
                name: &request.name,
                occurrence: request.occurrence,
                frequency: request.frequency,
                error: request.error,
                condition: request.condition,
            },
        ))
    }
}

impl MergeService for ManagementServiceAdapter<'_> {
    type Error = i32;

    fn suspend_merge(&mut self) -> Result<(), i32> {
        service_result(ffi::suspend_merge(self.0))
    }

    fn resume_merge(&mut self) -> Result<(), i32> {
        service_result(ffi::resume_merge(self.0))
    }

    fn clear_merge_error(&mut self) -> Result<(), i32> {
        service_result(ffi::clear_merge_error(self.0))
    }
}

impl TaskCancellationService for ManagementServiceAdapter<'_> {
    type Error = i32;

    fn cancel_task(&mut self, id: TaskIdentifier<'_>) -> Result<(), i32> {
        service_result(ffi::cancel_task(self.0, id.as_bytes()))
    }
}

fn service_result(code: i32) -> Result<(), i32> {
    if code == 0 {
        Ok(())
    } else {
        Err(code)
    }
}

impl ManagementBinding {
    fn status(&self) -> ffi::ManagementBindStatus {
        match &self.0 {
            Ok(Some(_)) => ffi::ManagementBindStatus::Bound,
            Err(ManagementDiagnostic::Configuration(error)) => match error {
                configuration::BindError::Values(_) => {
                    ffi::ManagementBindStatus::ConfigurationError
                }
                configuration::BindError::ValueTooLong => {
                    ffi::ManagementBindStatus::ConfigTextTooLong
                }
                configuration::BindError::UnknownParameter => {
                    ffi::ManagementBindStatus::UnknownParameter
                }
                configuration::BindError::InvalidOrganization => {
                    ffi::ManagementBindStatus::InvalidOrganization
                }
            },
            Err(ManagementDiagnostic::Cache(error)) => {
                use ffi::ManagementBindStatus as Status;
                match error {
                    cache::BindError::Catalog(_) => Status::CacheResolutionError,
                    cache::BindError::NamespaceScope => Status::CacheNamespaceScope,
                    cache::BindError::FilterScope => Status::CacheFilterScope,
                    cache::BindError::DatabaseScope => Status::CacheDatabaseScope,
                    cache::BindError::InvalidSqlId => Status::InvalidCacheSqlId,
                    cache::BindError::EmptyCacheName => Status::EmptyCacheName,
                    cache::BindError::CacheNameTooLong => Status::CacheNameTooLong,
                }
            }
            Ok(None) => ffi::ManagementBindStatus::WrongStatement,
            Err(ManagementDiagnostic::Core(ManagementBindError::EmptyTaskId)) => {
                ffi::ManagementBindStatus::EmptyTaskId
            }
            Err(ManagementDiagnostic::Core(
                ManagementBindError::ManualIoCalibrationUnsupported,
            )) => ffi::ManagementBindStatus::ManualIoCalibrationUnsupported,
            Err(ManagementDiagnostic::Core(ManagementBindError::Storage(error))) => match error {
                storage_admin::BindError::InvalidTablet => ffi::ManagementBindStatus::InvalidTablet,
                storage_admin::BindError::MixedTracepointSelectors => {
                    ffi::ManagementBindStatus::MixedTracepointSelectors
                }
                storage_admin::BindError::InvalidTracepointNumber => {
                    ffi::ManagementBindStatus::InvalidTracepointNumber
                }
            },
        }
    }

    fn adapter_error(&self) -> i32 {
        match self.0 {
            Err(ManagementDiagnostic::Configuration(configuration::BindError::Values(code)))
            | Err(ManagementDiagnostic::Cache(cache::BindError::Catalog(code))) => code,
            _ => ERR_UNEXPECTED,
        }
    }

    fn execute_management(
        &self,
        ctx: &ffi::ObExecContext,
        trace_capacity: usize,
    ) -> ffi::ManagementResult {
        use ffi::ManagementStatus;
        let result = match &self.0 {
            Ok(Some(command)) => {
                command.execute(&mut ManagementServiceAdapter(ctx), trace_capacity)
            }
            _ => Err(ManagementError::Service(ERR_UNEXPECTED)),
        };
        let (status, service_code) = match result {
            Ok(StorageOutcome::Done) => (ManagementStatus::ServiceResult, 0),
            Ok(StorageOutcome::MajorFreezePending) => (ManagementStatus::MajorFreezePending, 0),
            Err(ManagementError::Service(code)) => (ManagementStatus::ServiceResult, code),
            Err(ManagementError::TaskId(TaskIdError::Invalid)) => {
                (ManagementStatus::InvalidTaskId, 0)
            }
            Err(ManagementError::TaskId(TaskIdError::TooLong)) => {
                (ManagementStatus::TaskIdTooLong, 0)
            }
        };
        ffi::ManagementResult {
            status,
            service_code,
        }
    }
}

struct TableMutationBinding(Result<Option<TableMutation>, table_mutation::BindError<i32>>);

struct MutationTableCatalog<'a>(&'a ffi::TableMutationCatalogAdapter);

impl TableMutationCatalog for MutationTableCatalog<'_> {
    type Error = i32;

    fn optimize_context(&mut self) -> Result<NameListRules, i32> {
        let result = ffi::optimize_table_context(self.0);
        service_result(result.code)?;
        Ok(NameListRules {
            case_mode: result.case_mode,
            comparable_names: result.comparable_names,
            max_tables: result.max_tables,
        })
    }

    fn drop_context(&mut self) -> Result<DropContext, i32> {
        let context = ffi::drop_table_context(self.0);
        service_result(context.code)?;
        Ok(DropContext {
            recycle: context.recycle,
            case_mode: context.case_mode,
            comparable_names: context.comparable_names,
            max_tables: context.max_tables,
        })
    }

    fn named_table(&mut self, name: TableNameSyntax<'_>) -> Result<TableName, i32> {
        let result = ffi::read_mutation_table(self.0, table_name_input(&name), false);
        service_result(result.code)?;
        Ok(table_name_fact(result.name))
    }

    fn truncate_target(&mut self, name: TableNameSyntax<'_>) -> Result<TableName, i32> {
        let result = ffi::read_mutation_table(self.0, table_name_input(&name), true);
        service_result(result.code)?;
        Ok(table_name_fact(result.name))
    }

    fn rename_pair(
        &mut self,
        source: TableNameSyntax<'_>,
        destination: TableNameSyntax<'_>,
    ) -> Result<RenameTable, i32> {
        let pair = ffi::read_rename_pair(
            self.0,
            table_name_input(&source),
            table_name_input(&destination),
        );
        service_result(pair.code)?;
        Ok(RenameTable {
            source: table_name_fact(pair.source),
            destination: table_name_fact(pair.destination),
            source_id: valid_object_id(pair.source_id),
        })
    }

    fn rename_context(&mut self) -> RenameContext {
        let context = ffi::read_rename_context(self.0);
        RenameContext {
            lock_session: context.lock_session,
            session_creation: context.session_creation,
        }
    }
}

impl DropIndexCatalog for MutationTableCatalog<'_> {
    type Error = i32;

    fn drop_index_facts(
        &mut self,
        syntax: sql_parser::DropIndexSyntax<'_>,
    ) -> Result<DropIndexFacts, i32> {
        let result = ffi::read_drop_index(
            self.0,
            table_name_input(&syntax.table),
            syntax.index.as_text(),
        );
        service_result(result.code)?;
        Ok(DropIndexFacts {
            table: table_name_fact(result.table),
            foreign_key_index: result
                .needed_for_foreign_key
                .then(|| result.foreign_key_index.into_boxed_slice()),
            has_replacement: result.has_replacement,
        })
    }
}

impl RecycleCatalog for MutationTableCatalog<'_> {
    type Error = i32;

    fn resolve_name(
        &mut self,
        name: TableNameSyntax<'_>,
        allow_missing_database: bool,
    ) -> Result<ResolvedRecycleName, i32> {
        let result =
            ffi::read_recycle_name(self.0, table_name_input(&name), allow_missing_database);
        service_result(result.code)?;
        Ok(ResolvedRecycleName {
            name: table_name_fact(result.name),
            reserved_database: result.reserved_database,
        })
    }

    fn current_database(&self) -> Box<[u8]> {
        ffi::recycle_current_database(self.0).into_boxed_slice()
    }

    fn database_id(&mut self, name: &[u8]) -> Result<u64, i32> {
        let result = ffi::read_recycle_database_id(self.0, name);
        service_result(result.code)?;
        Ok(result.id)
    }

    fn recycled_index_id(&mut self, name: &[u8]) -> Option<u64> {
        valid_object_id(ffi::read_recycled_index_id(self.0, name))
    }

    fn purge_batch(&self) -> RecycleBatch {
        let batch = ffi::read_recycle_purge_batch();
        RecycleBatch {
            cutoff_us: batch.cutoff_us,
            size: batch.size,
        }
    }
}

fn bind_table_mutation(
    statement: &Node,
    ctx: &ffi::TableMutationCatalogAdapter,
) -> Box<TableMutationBinding> {
    Box::new(TableMutationBinding(TableMutation::bind(
        statement,
        &mut MutationTableCatalog(ctx),
    )))
}

fn valid_object_id(id: u64) -> Option<u64> {
    (id != u64::MAX).then_some(id)
}

fn bound_table(name: &TableName) -> ffi::TableNameInput<'_> {
    ffi::TableNameInput {
        table: &name.table,
        database: &name.database,
        has_database: true,
    }
}

fn table_submission(result: ffi::MutationSubmission) -> Submitted<i32> {
    Submitted {
        submission: Submission {
            schema_id: valid_object_id(result.schema_id),
            task: DdlTaskId::new(result.task_id),
            schema_version: result.schema_version,
        },
        result: service_result(result.code),
    }
}

struct MutationTableService<'a> {
    ctx: &'a ffi::ObExecContext,
    ddl_sql: &'a [u8],
}

impl TableMutationService for MutationTableService<'_> {
    type Error = i32;

    fn drop_tables(&mut self, request: &DropTables) -> Submitted<i32> {
        let names: Vec<_> = request.names.iter().map(bound_table).collect();
        let options = ffi::DropTableOptions {
            kind: match request.kind {
                DropType::Table => ffi::DropObjectType::Table,
                DropType::TemporaryTable => ffi::DropObjectType::TemporaryTable,
                DropType::View => ffi::DropObjectType::View,
            },
            if_exists: request.if_exists,
            recycle: request.recycle,
            case_mode: request.case_mode,
        };
        table_submission(ffi::submit_drop_tables(
            self.ctx,
            &names,
            options,
            self.ddl_sql,
        ))
    }

    fn truncate_table(&mut self, table: &TableName) -> Submitted<i32> {
        table_submission(ffi::submit_truncate_table(
            self.ctx,
            bound_table(table),
            self.ddl_sql,
        ))
    }

    fn drop_index(&mut self, request: &DropIndex) -> Submitted<i32> {
        table_submission(ffi::submit_drop_index(
            self.ctx,
            bound_table(&request.table),
            &request.index,
            self.ddl_sql,
        ))
    }

    fn wait_for_index_drop(&mut self, task: Option<DdlTaskId>) -> Result<(), i32> {
        service_result(ffi::wait_for_index_drop(
            self.ctx,
            task.map_or(0, DdlTaskId::get),
        ))
    }

    fn optimize_tables(&mut self, names: &[TableName], case_mode: i8) -> Result<(), i32> {
        let names: Vec<_> = names.iter().map(bound_table).collect();
        service_result(ffi::write_optimize_tables(
            self.ctx,
            &names,
            case_mode,
            self.ddl_sql,
        ))
    }

    fn rename_tables(&mut self, request: &RenameTables) -> Result<(), i32> {
        let pairs: Vec<_> = request
            .pairs
            .iter()
            .map(|pair| ffi::RenameItem {
                source: bound_table(&pair.source),
                destination: bound_table(&pair.destination),
                source_id: pair.source_id.unwrap_or(u64::MAX),
            })
            .collect();
        let options = ffi::RenameOptions {
            lock_session: request.lock_session,
            session_creation: request.session_creation,
            high_priority: request.high_priority,
        };
        service_result(ffi::rename_tables(self.ctx, &pairs, options, self.ddl_sql))
    }

    fn wait_for_table_change(&mut self, task: DdlTaskId) -> Result<(), i32> {
        service_result(ffi::wait_for_table_change(self.ctx, task.get()))
    }
}

impl RecycleService for MutationTableService<'_> {
    type Error = i32;

    fn restore(&mut self, from: &TableName, to: Option<&TableName>) -> Result<(), i32> {
        let to = to.map(bound_table).unwrap_or(ffi::TableNameInput {
            table: &[],
            database: &[],
            has_database: false,
        });
        service_result(ffi::restore_recycled_table(
            self.ctx,
            bound_table(from),
            to,
            self.ddl_sql,
        ))
    }

    fn purge_table(&mut self, name: &[u8], database_id: u64) -> Result<(), i32> {
        service_result(ffi::purge_recycled_table(
            self.ctx,
            name,
            database_id,
            self.ddl_sql,
        ))
    }

    fn purge_index(
        &mut self,
        name: &[u8],
        database_id: u64,
        index_id: Option<u64>,
    ) -> Result<(), i32> {
        service_result(ffi::purge_recycled_index(
            self.ctx,
            name,
            database_id,
            index_id.unwrap_or(u64::MAX),
            self.ddl_sql,
        ))
    }

    fn has_purge_work(&mut self, batch: &RecycleBatch) -> Result<bool, i32> {
        let result = ffi::has_recycle_purge_work(ffi::RecyclePurgeBatch {
            cutoff_us: batch.cutoff_us,
            size: batch.size,
        });
        service_result(result.code)?;
        Ok(result.available)
    }

    fn purge_batch(&mut self, batch: &RecycleBatch) -> Result<i64, i32> {
        let result = ffi::purge_recycle_batch(
            self.ctx,
            ffi::RecyclePurgeBatch {
                cutoff_us: batch.cutoff_us,
                size: batch.size,
            },
            self.ddl_sql,
        );
        service_result(result.code)?;
        Ok(result.rows)
    }
}

impl TableMutationBinding {
    fn status(&self) -> ffi::TableMutationStatus {
        use ffi::TableMutationStatus as Status;
        use table_mutation::BindError;
        match self.0 {
            Ok(Some(_)) => Status::Bound,
            Ok(None) => Status::WrongStatement,
            Err(BindError::Catalog(_)) => Status::CatalogError,
            Err(BindError::DuplicateTable(_)) => Status::DuplicateTable,
            Err(BindError::TooManyTables) => Status::TooManyTables,
            Err(BindError::IndexDrop(index_drop::BindError::Catalog(_))) => Status::CatalogError,
            Err(BindError::IndexDrop(index_drop::BindError::NeededForForeignKey(_))) => {
                Status::NeededForForeignKey
            }
            Err(BindError::Recycle(ref error)) => match error {
                recycle_objects::BindError::Catalog(_) => Status::CatalogError,
                recycle_objects::BindError::ProtectedRestoreDestination => {
                    Status::ProtectedRestoreDestination
                }
                recycle_objects::BindError::NoCurrentDatabase => Status::NoCurrentDatabase,
                recycle_objects::BindError::DifferentDatabase(RecycledType::Table) => {
                    Status::PurgeTableFromAnotherDatabase
                }
                recycle_objects::BindError::DifferentDatabase(RecycledType::Index) => {
                    Status::PurgeIndexFromAnotherDatabase
                }
                recycle_objects::BindError::EmptyPurgeName => Status::EmptyPurgeName,
            },
        }
    }

    fn catalog_error(&self) -> i32 {
        match self.0 {
            Err(
                table_mutation::BindError::Catalog(code)
                | table_mutation::BindError::IndexDrop(index_drop::BindError::Catalog(code))
                | table_mutation::BindError::Recycle(recycle_objects::BindError::Catalog(code)),
            ) => code,
            _ => ERR_UNEXPECTED,
        }
    }

    fn duplicate_table(&self) -> &[u8] {
        match &self.0 {
            Err(table_mutation::BindError::DuplicateTable(table)) => table,
            _ => &[],
        }
    }

    fn foreign_key_index(&self) -> &[u8] {
        match &self.0 {
            Err(table_mutation::BindError::IndexDrop(
                index_drop::BindError::NeededForForeignKey(name),
            )) => name,
            _ => &[],
        }
    }

    fn mutation_table(&self) -> &[u8] {
        match &self.0 {
            Ok(Some(TableMutation::Truncate(table))) => &table.table,
            _ => &[],
        }
    }

    fn table_mutation_privileges(&self) -> Vec<ffi::MutationPrivilege<'_>> {
        use table_mutation::Privilege;
        let mut privileges = Vec::new();
        if let Ok(Some(request)) = &self.0 {
            request.privileges(|name, privilege| {
                let privilege = match privilege {
                    Privilege::Drop => ffi::TablePrivilege::Drop,
                    Privilege::Index => ffi::TablePrivilege::Index,
                    Privilege::RenameFrom => ffi::TablePrivilege::RenameFrom,
                    Privilege::Optimize => ffi::TablePrivilege::Optimize,
                    Privilege::RenameTo => ffi::TablePrivilege::RenameTo,
                };
                privileges.push(ffi::MutationPrivilege {
                    database: &name.database,
                    table: &name.table,
                    privilege,
                });
            });
        }
        privileges
    }

    fn execute_table_mutation(
        &self,
        ctx: &ffi::ObExecContext,
        ddl_sql: &[u8],
    ) -> ffi::MutationSubmission {
        let mut result = ffi::MutationSubmission {
            code: ERR_UNEXPECTED,
            schema_id: u64::MAX,
            task_id: 0,
            schema_version: 0,
        };
        if let Ok(Some(request)) = &self.0 {
            let outcome = request.execute(&mut MutationTableService { ctx, ddl_sql });
            if let Some(submission) = outcome.submission {
                result.schema_id = submission.schema_id.unwrap_or(u64::MAX);
                result.task_id = submission.task.map_or(0, DdlTaskId::get);
                result.schema_version = submission.schema_version;
            }
            result.code = outcome.result.err().unwrap_or(0);
        }
        result
    }
}

struct TableComparisonBinding(Result<Option<TableComparison>, table_comparison::BindError<i32>>);

struct ComparisonAdapter<'a>(&'a ffi::ComparisonCatalogAdapter);

impl ComparisonCatalog for ComparisonAdapter<'_> {
    type Error = i32;
    fn comparison_facts(
        &mut self,
        syntax: &TableComparisonSyntax<'_>,
    ) -> Result<ComparisonFacts, Self::Error> {
        let result = ffi::read_comparison_catalog(
            self.0,
            table_name_input(&syntax.incoming),
            table_name_input(&syntax.current),
            matches!(syntax.kind, TableComparisonKind::Merge(_)),
        );
        service_result(result.code)?;
        Ok(ComparisonFacts {
            current: table_name_fact(result.current),
            incoming: table_name_fact(result.incoming),
            identical_columns: result.identical_columns,
            columns: result
                .columns
                .into_iter()
                .map(|column| Column {
                    name: column.name.into_boxed_slice(),
                    primary_key: column.primary_key,
                    generated: column.generated,
                })
                .collect(),
        })
    }
}

fn bind_table_comparison(
    statement: &Node,
    ctx: &ffi::ComparisonCatalogAdapter,
) -> Box<TableComparisonBinding> {
    Box::new(TableComparisonBinding(TableComparison::bind(
        statement,
        &mut ComparisonAdapter(ctx),
    )))
}

struct MergeAdapter<'a>(Pin<&'a mut ffi::MergeSessionAdapter>);

impl MergeSession for MergeAdapter<'_> {
    type Error = i32;

    fn in_transaction(&self) -> bool {
        ffi::merge_in_transaction(&self.0)
    }

    fn start(&mut self) -> Result<(), i32> {
        service_result(ffi::merge_start_transaction(self.0.as_mut()))
    }

    fn commit(&mut self) -> Result<(), i32> {
        service_result(ffi::merge_commit(self.0.as_mut()))
    }

    fn rollback(&mut self) -> Result<(), i32> {
        service_result(ffi::merge_rollback(self.0.as_mut()))
    }

    fn count_conflicts(&mut self, sql: &[u8]) -> Result<i64, i32> {
        let result = ffi::merge_count_conflicts(self.0.as_mut(), sql);
        service_result(result.code)?;
        Ok(result.rows)
    }

    fn write(&mut self, sql: &[u8]) -> Result<i64, i32> {
        let result = ffi::merge_write(self.0.as_mut(), sql);
        service_result(result.code)?;
        Ok(result.rows)
    }
}

impl TableComparisonBinding {
    fn status(&self) -> ffi::ComparisonStatus {
        use ffi::ComparisonStatus as Status;
        use table_comparison::BindError;
        match self.0 {
            Ok(Some(_)) => Status::Bound,
            Ok(None) => Status::WrongStatement,
            Err(BindError::Catalog(_)) => Status::CatalogError,
            Err(BindError::DifferentColumns) => Status::DifferentColumns,
            Err(BindError::MissingPrimaryKey) => Status::MissingPrimaryKey,
        }
    }

    fn catalog_error(&self) -> i32 {
        match self.0 {
            Err(table_comparison::BindError::Catalog(code)) => code,
            _ => ERR_UNEXPECTED,
        }
    }

    fn diff_sql(&self) -> &[u8] {
        match &self.0 {
            Ok(Some(TableComparison::Diff(sql))) => sql,
            _ => &[],
        }
    }

    fn merge_privileges(&self) -> ffi::TablePair<'_> {
        match &self.0 {
            Ok(Some(TableComparison::Merge(command))) => {
                table_pair(Some((&command.incoming, &command.current)))
            }
            _ => table_pair(None),
        }
    }

    fn execute_table_merge(&self, session: Pin<&mut ffi::MergeSessionAdapter>) -> ffi::MergeResult {
        let mut result = ffi::MergeResult {
            code: 0,
            affected_rows: 0,
            conflicts: 0,
        };
        match &self.0 {
            Ok(Some(TableComparison::Merge(command))) => {
                match command.execute(&mut MergeAdapter(session)) {
                    Ok(rows) => result.affected_rows = rows,
                    Err(MergeError::Service(code)) => result.code = code,
                    Err(MergeError::Conflicts(count)) => result.conflicts = count,
                }
            }
            _ => result.code = ERR_UNEXPECTED,
        }
        result
    }
}

fn table_name_input<'a>(name: &TableNameSyntax<'a>) -> ffi::TableNameInput<'a> {
    ffi::TableNameInput {
        table: name.table.as_text(),
        database: name.database.map_or(&[], |name| name.as_text()),
        has_database: name.database.is_some(),
    }
}

fn table_name_fact(name: ffi::TableNameFact) -> TableName {
    TableName {
        database: name.database.into_boxed_slice(),
        table: name.table.into_boxed_slice(),
    }
}

struct TableCopyBinding(Result<Option<TableCopy>, table_copy::BindError<i32>>);

struct TableCatalog<'a>(&'a ffi::TableCopyCatalogAdapter);

impl TableCopyCatalog for TableCatalog<'_> {
    type Error = i32;

    fn resolve_tables(&mut self, syntax: &TableCopySyntax<'_>) -> Result<TableCopyFacts, i32> {
        let result = ffi::resolve_copy_tables(
            self.0,
            table_name_input(&syntax.source),
            table_name_input(&syntax.destination),
            matches!(syntax.kind, TableCopyKind::Like { .. }),
        );
        service_result(result.code)?;
        Ok(TableCopyFacts {
            tables: Tables {
                source: table_name_fact(result.source),
                destination: table_name_fact(result.destination),
            },
            same_table: result.same_table,
            protected_destination: result.protected_destination,
            defining_user: result.defining_user,
        })
    }
}

fn bind_table_copy(statement: &Node, ctx: &ffi::TableCopyCatalogAdapter) -> Box<TableCopyBinding> {
    Box::new(TableCopyBinding(TableCopy::bind(
        statement,
        &mut TableCatalog(ctx),
    )))
}

fn table_pair<'a>(tables: Option<(&'a TableName, &'a TableName)>) -> ffi::TablePair<'a> {
    ffi::TablePair {
        available: tables.is_some(),
        source_database: tables.map_or(&[], |(source, _)| &source.database),
        source_table: tables.map_or(&[], |(source, _)| &source.table),
        destination_database: tables.map_or(&[], |(_, destination)| &destination.database),
        destination_table: tables.map_or(&[], |(_, destination)| &destination.table),
    }
}

struct TableService<'a> {
    ctx: &'a ffi::ObExecContext,
    ddl_sql: &'a [u8],
}

impl TableCopyService for TableService<'_> {
    type Error = i32;

    fn create_like(&mut self, tables: &Tables, options: LikeOptions) -> Result<(), i32> {
        service_result(ffi::create_table_like(
            self.ctx,
            table_pair(Some((&tables.source, &tables.destination))),
            ffi::TableLikeOptions {
                temporary: options.temporary,
                if_not_exists: options.if_not_exists,
                defining_user: options.defining_user,
            },
            self.ddl_sql,
        ))
    }

    fn submit_fork(&mut self, tables: &Tables) -> Result<table_copy::ForkSubmission, i32> {
        let result = ffi::submit_fork_table(
            self.ctx,
            table_pair(Some((&tables.source, &tables.destination))),
            self.ddl_sql,
        );
        service_result(result.code)?;
        Ok(table_copy::ForkSubmission {
            table_id: result.schema_id,
            task: DdlTaskId::new(result.first_task_id),
        })
    }
}

impl TableCopyBinding {
    fn status(&self) -> ffi::TableCopyStatus {
        use ffi::TableCopyStatus as Status;
        use table_copy::BindError;
        match self.0 {
            Ok(Some(_)) => Status::Bound,
            Ok(None) => Status::WrongStatement,
            Err(BindError::Catalog(_)) => Status::CatalogError,
            Err(BindError::ProtectedDestination) => Status::ProtectedDestination,
            Err(BindError::SameTable(_)) => Status::SameTable,
        }
    }

    fn catalog_error(&self) -> i32 {
        match self.0 {
            Err(table_copy::BindError::Catalog(code)) => code,
            _ => ERR_UNEXPECTED,
        }
    }

    fn rejected_table(&self) -> &[u8] {
        match &self.0 {
            Err(table_copy::BindError::SameTable(table)) => table,
            _ => &[],
        }
    }

    fn causes_implicit_commit(&self) -> bool {
        match &self.0 {
            Ok(Some(request)) => request.causes_implicit_commit(),
            _ => false,
        }
    }

    fn table_copy_privileges(&self) -> ffi::TablePair<'_> {
        table_pair(
            self.0
                .as_ref()
                .ok()
                .and_then(|request| request.as_ref())
                .map(|request| (&request.tables.source, &request.tables.destination)),
        )
    }

    fn execute_table_copy(&self, ctx: &ffi::ObExecContext, ddl_sql: &[u8]) -> i32 {
        match &self.0 {
            Ok(Some(request)) => request
                .execute(&mut TableService { ctx, ddl_sql })
                .err()
                .unwrap_or(0),
            _ => ERR_UNEXPECTED,
        }
    }
}

struct DatabaseBinding(Result<Option<DatabaseCommand>, DatabaseBindError<i32>>);

struct DatabaseCatalogAdapter<'a>(&'a ffi::ObResolverParams);

impl ForkNameRules for DatabaseCatalogAdapter<'_> {
    type Error = i32;

    fn normalize(&mut self, syntax: ForkDatabaseSyntax<'_>) -> Result<ForkDatabaseNames, i32> {
        let result = ffi::normalize_fork_databases(self.0, syntax.source, syntax.destination);
        service_result(result.code)?;
        Ok(ForkDatabaseNames {
            source: result.source.into_boxed_slice(),
            destination: result.destination.into_boxed_slice(),
        })
    }
}

impl DropDatabaseCatalog for DatabaseCatalogAdapter<'_> {
    type Error = i32;

    fn drop_facts(&mut self, name: &[u8]) -> Result<DropDatabaseFacts, i32> {
        let result = ffi::read_drop_database_facts(self.0, name);
        service_result(result.code)?;
        Ok(DropDatabaseFacts {
            name: result.name.into_boxed_slice(),
            to_recyclebin: result.to_recyclebin,
            server_collation: result.server_collation.into_boxed_slice(),
        })
    }
}

fn lookup_encoding_options(options: &[EncodingOption<'_>]) -> Vec<EncodingLookupResult> {
    let lookups: Vec<_> = options
        .iter()
        .map(|option| ffi::EncodingLookup {
            is_charset: matches!(option.kind, EncodingKind::Charset),
            text: option.text,
        })
        .collect();
    ffi::read_encoding_options(&lookups)
        .into_iter()
        .map(|fact| {
            if !fact.found {
                EncodingLookupResult::Unknown
            } else if !fact.supported {
                EncodingLookupResult::Unsupported
            } else {
                EncodingLookupResult::Available(DatabaseEncoding {
                    charset: fact.charset, collation: fact.collation,
                })
            }
        })
        .collect()
}

impl DefinitionCatalog for DatabaseCatalogAdapter<'_> {
    type Error = i32;

    fn definition_name(&mut self, name: Option<&[u8]>, existing: bool) -> Result<Box<[u8]>, i32> {
        let result = ffi::normalize_definition_name(
            self.0,
            name.unwrap_or_default(),
            name.is_none(),
            existing,
        );
        service_result(result.code)?;
        Ok(result.name.into_boxed_slice())
    }

    fn encoding_options(
        &mut self,
        options: &[EncodingOption<'_>],
    ) -> Vec<Result<Option<DatabaseEncoding>, i32>> {
        lookup_encoding_options(options).into_iter().map(|fact| match fact {
            EncodingLookupResult::Unknown => Ok(None),
            EncodingLookupResult::Unsupported => Err(ERR_UNEXPECTED),
            EncodingLookupResult::Available(encoding) => Ok(Some(encoding)),
        }).collect()
    }

    fn server_encoding(&mut self) -> Result<DatabaseEncoding, i32> {
        let fact = ffi::read_server_encoding(self.0);
        service_result(fact.code)?;
        Ok(DatabaseEncoding {
            charset: fact.charset,
            collation: fact.collation,
        })
    }
}

fn bind_database(
    statement: &Node,
    max_name_len: usize,
    ctx: &ffi::ObResolverParams,
) -> Box<DatabaseBinding> {
    Box::new(DatabaseBinding(DatabaseCommand::bind(
        statement,
        max_name_len,
        &mut DatabaseCatalogAdapter(ctx),
    )))
}

struct DatabaseServiceAdapter<'a> {
    ctx: &'a ffi::ObExecContext,
    ddl_sql: &'a [u8],
}

impl RecycleDatabaseService for DatabaseServiceAdapter<'_> {
    type Error = i32;

    fn restore_recycled_database(
        &mut self,
        source: &[u8],
        target: Option<&[u8]>,
    ) -> Result<(), i32> {
        service_result(ffi::restore_recycled_database(
            self.ctx,
            source,
            target.unwrap_or_default(),
            self.ddl_sql,
        ))
    }

    fn purge_recycled_database(&mut self, database: &[u8]) -> Result<(), i32> {
        service_result(ffi::purge_recycled_database(
            self.ctx,
            database,
            self.ddl_sql,
        ))
    }
}

impl ForkDatabaseService for DatabaseServiceAdapter<'_> {
    type Error = i32;

    fn submit_fork_database(&mut self, names: &ForkDatabaseNames) -> Result<ForkSubmission, i32> {
        let result =
            ffi::submit_fork_database(self.ctx, &names.source, &names.destination, self.ddl_sql);
        service_result(result.code)?;
        Ok(ForkSubmission {
            database_id: result.schema_id,
            first_task: DdlTaskId::new(result.first_task_id),
        })
    }
}

impl DropDatabaseService for DatabaseServiceAdapter<'_> {
    type Error = i32;

    fn drop_database(
        &mut self,
        name: &[u8],
        if_exists: bool,
        to_recyclebin: bool,
    ) -> Result<i64, i32> {
        let result =
            ffi::submit_drop_database(self.ctx, name, if_exists, to_recyclebin, self.ddl_sql);
        service_result(result.code)?;
        Ok(result.affected_rows)
    }

    fn current_database_matches(&mut self, name: &[u8]) -> Result<bool, i32> {
        let result = ffi::drop_database_matches_current(self.ctx, name);
        service_result(result.code)?;
        Ok(result.matches)
    }

    fn clear_current_database(&mut self, server_collation: &[u8]) -> Result<(), i32> {
        service_result(ffi::clear_current_database(self.ctx, server_collation))
    }
}

fn definition_options(
    encoding: Option<DatabaseEncoding>,
    read_only: Option<bool>,
) -> ffi::DefinitionOptions {
    ffi::DefinitionOptions {
        change_encoding: encoding.is_some(),
        charset: encoding.map_or(0, |value| value.charset),
        collation: encoding.map_or(0, |value| value.collation),
        change_read_only: read_only.is_some(),
        read_only: read_only.unwrap_or_default(),
    }
}

impl DefinitionService for DatabaseServiceAdapter<'_> {
    type Error = i32;

    fn create_database(
        &mut self,
        name: &[u8],
        if_not_exists: bool,
        encoding: DatabaseEncoding,
        read_only: bool,
    ) -> Result<(), i32> {
        service_result(ffi::submit_create_database(
            self.ctx,
            name,
            if_not_exists,
            definition_options(Some(encoding), Some(read_only)),
            self.ddl_sql,
        ))
    }

    fn alter_database(
        &mut self,
        name: &[u8],
        encoding: Option<DatabaseEncoding>,
        read_only: Option<bool>,
    ) -> Result<(), i32> {
        service_result(ffi::submit_alter_database(
            self.ctx,
            name,
            definition_options(encoding, read_only),
            self.ddl_sql,
        ))
    }

    fn current_database_is(&mut self, name: &[u8]) -> bool {
        ffi::current_database_is(self.ctx, name)
    }

    fn update_session_encoding(&mut self, encoding: DatabaseEncoding) -> Result<(), i32> {
        service_result(ffi::update_session_database_encoding(
            self.ctx,
            encoding.collation,
        ))
    }
}

impl DatabaseBinding {
    fn database_name(&self) -> &[u8] {
        match &self.0 {
            Ok(Some(DatabaseCommand::Drop(command))) => command.name(),
            Ok(Some(DatabaseCommand::Definition(command))) => command.name(),
            _ => &[],
        }
    }

    fn name_rules_error(&self) -> i32 {
        match self.0 {
            Err(
                DatabaseBindError::NameRules(code)
                | DatabaseBindError::Definition(DefinitionError::Catalog(code)),
            ) => code,
            _ => ERR_UNEXPECTED,
        }
    }

    fn fork_privileges(&self) -> ffi::ForkPrivilegeInput<'_> {
        match &self.0 {
            Ok(Some(DatabaseCommand::Fork(names))) => ffi::ForkPrivilegeInput {
                source: &names.source,
                destination: &names.destination,
                available: true,
            },
            _ => ffi::ForkPrivilegeInput {
                source: &[],
                destination: &[],
                available: false,
            },
        }
    }

    fn status(&self) -> ffi::DatabaseBindStatus {
        match self.0 {
            Ok(Some(_)) => ffi::DatabaseBindStatus::Bound,
            Ok(None) => ffi::DatabaseBindStatus::WrongStatement,
            Err(DatabaseBindError::Syntax(BindError::IdentifierTooLong { .. })) => {
                ffi::DatabaseBindStatus::IdentifierTooLong
            }
            Err(DatabaseBindError::Syntax(BindError::EmptyPurgeName)) => {
                ffi::DatabaseBindStatus::EmptyPurgeName
            }
            Err(
                DatabaseBindError::NameRules(_)
                | DatabaseBindError::Definition(DefinitionError::Catalog(_)),
            ) => ffi::DatabaseBindStatus::NameRulesError,
            Err(DatabaseBindError::Definition(DefinitionError::MissingFacts)) => {
                ffi::DatabaseBindStatus::WrongStatement
            }
            Err(DatabaseBindError::Definition(DefinitionError::UnknownEncoding {
                kind, ..
            })) => match kind {
                EncodingKind::Charset => ffi::DatabaseBindStatus::UnknownCharset,
                EncodingKind::Collation => ffi::DatabaseBindStatus::UnknownCollation,
            },
            Err(DatabaseBindError::Definition(DefinitionError::ConflictingCharsets { .. })) => {
                ffi::DatabaseBindStatus::ConflictingCharsets
            }
            Err(DatabaseBindError::Definition(DefinitionError::CollationMismatch { .. })) => {
                ffi::DatabaseBindStatus::CollationMismatch
            }
        }
    }

    fn rejected_name(&self) -> &[u8] {
        match &self.0 {
            Err(
                DatabaseBindError::Syntax(BindError::IdentifierTooLong { name, .. })
                | DatabaseBindError::Definition(DefinitionError::UnknownEncoding { name, .. }),
            ) => name,
            _ => &[],
        }
    }

    fn charset_conflict(&self) -> ffi::DefinitionConflict {
        match self.0 {
            Err(DatabaseBindError::Definition(DefinitionError::ConflictingCharsets {
                previous,
                next,
                ..
            })) => ffi::DefinitionConflict {
                previous_charset: previous,
                next_charset: next,
            },
            _ => ffi::DefinitionConflict {
                previous_charset: 0,
                next_charset: 0,
            },
        }
    }

    fn execute_database(&self, ctx: &ffi::ObExecContext, ddl_sql: &[u8]) -> ffi::DatabaseExecution {
        let outcome = match &self.0 {
            Ok(Some(command)) => command.execute(&mut DatabaseServiceAdapter { ctx, ddl_sql }),
            _ => Err(ERR_UNEXPECTED),
        };
        let (code, affected_rows) = match outcome {
            Ok(DatabaseOutcome::AffectedRows(rows)) => (0, Some(rows)),
            Ok(_) => (0, None),
            Err(code) => (code, None),
        };
        ffi::DatabaseExecution {
            code,
            update_affected_rows: affected_rows.is_some(),
            affected_rows: affected_rows.unwrap_or_default(),
        }
    }
}

struct AccountMutationBinding(Result<Option<AccountMutation>, account_management::BindError<i32>>);

struct MutationCatalog<'a>(&'a ffi::ObResolverParams);

fn account_lookup(principal: AccountPrincipal<'_>) -> ffi::AccountLookup<'_> {
    match principal {
        AccountPrincipal::Current => ffi::AccountLookup {
            current: true,
            name: &[],
            host: &[],
        },
        AccountPrincipal::Named { name, host } => ffi::AccountLookup {
            current: false,
            name,
            host: host.unwrap_or(account_lock::DEFAULT_HOST),
        },
    }
}

impl AccountMutationCatalog for MutationCatalog<'_> {
    type Error = i32;

    fn read_accounts(&mut self, syntax: &AccountMutationSyntax<'_>) -> AccountSnapshot<i32> {
        let input: Vec<_> = syntax
            .accounts
            .iter()
            .map(|input| ffi::MutationAccountInput {
                account: account_lookup(input.principal),
                string_form: input.string_form,
            })
            .collect();
        let mode = match syntax.kind {
            AccountMutationKind::CreateRole { .. } => ffi::AccountMutationMode::CreateRole,
            AccountMutationKind::Drop { .. } => ffi::AccountMutationMode::Drop,
            AccountMutationKind::Rename => ffi::AccountMutationMode::Rename,
        };
        let snapshot = ffi::read_mutation_accounts(self.0, &input, mode);
        let accounts = snapshot
            .accounts
            .into_iter()
            .map(|entry| {
                use ffi::CatalogAccountKind as Kind;
                let identity = service_result(entry.identity_code).map(|()| Account {
                    name: entry.name.into_boxed_slice(),
                    host: entry.host.into_boxed_slice(),
                });
                let catalog = service_result(entry.catalog_code).and(match entry.kind {
                    Kind::Missing => Ok(CatalogAccount::Missing),
                    Kind::Ordinary => Ok(CatalogAccount::Ordinary),
                    Kind::Reserved => Ok(CatalogAccount::Reserved),
                    Kind::System => Ok(CatalogAccount::System),
                    Kind::Invalid => Ok(CatalogAccount::Invalid),
                    _ => Err(ERR_UNEXPECTED),
                });
                AccountRecord {
                    identity,
                    reserved_restore_name: entry.reserved_restore_name,
                    catalog,
                }
            })
            .collect();
        AccountSnapshot {
            actor_is_system: snapshot.actor_is_system,
            actor_is_valid: snapshot.actor_is_valid,
            inner_session: snapshot.inner_session,
            accounts,
        }
    }
}

fn bind_account_mutation(
    statement: &Node,
    ctx: &ffi::ObResolverParams,
    max_name_len: usize,
) -> Box<AccountMutationBinding> {
    Box::new(AccountMutationBinding(AccountMutation::bind(
        statement,
        &mut MutationCatalog(ctx),
        max_name_len,
    )))
}

fn bound_account(account: &Account) -> ffi::AccountLookup<'_> {
    ffi::AccountLookup {
        current: false,
        name: &account.name,
        host: &account.host,
    }
}

struct MutationService<'a>(&'a ffi::ObExecContext);

impl AccountMutationService for MutationService<'_> {
    type Error = i32;

    fn create_roles(&mut self, roles: &[Account], if_not_exists: bool) -> Result<(), i32> {
        let roles: Vec<_> = roles.iter().map(bound_account).collect();
        service_result(ffi::create_roles(self.0, &roles, if_not_exists))
    }

    fn drop_accounts(
        &mut self,
        accounts: &[Account],
        kind: DropKind,
    ) -> Result<AccountWrite<i32>, i32> {
        let input: Vec<_> = accounts.iter().map(bound_account).collect();
        let result = ffi::drop_accounts(self.0, &input, matches!(kind, DropKind::Role));
        service_result(result.adapter_code)?;
        Ok(AccountWrite {
            outcome: service_result(result.service_code),
            failed: result.failed,
        })
    }

    fn rename_accounts(&mut self, accounts: &[Rename]) -> Result<AccountWrite<i32>, i32> {
        let input: Vec<_> = accounts
            .iter()
            .map(|pair| ffi::RenamePair {
                source: bound_account(&pair.source),
                destination: bound_account(&pair.destination),
            })
            .collect();
        let result = ffi::rename_accounts(self.0, &input);
        service_result(result.adapter_code)?;
        Ok(AccountWrite {
            outcome: service_result(result.service_code),
            failed: result.failed,
        })
    }
}

impl AccountMutationBinding {
    fn status(&self) -> ffi::AccountMutationStatus {
        use account_management::BindError;
        use ffi::AccountMutationStatus as Status;
        match self.0 {
            Ok(Some(_)) => Status::Done,
            Ok(None) | Err(BindError::InvalidCatalog) => Status::Unexpected,
            Err(BindError::InvalidArgument) => Status::InvalidArgument,
            Err(BindError::Catalog(_)) => Status::CatalogError,
            Err(BindError::ReservedAccount) => Status::ReservedAccount,
            Err(BindError::SystemAccount) => Status::SystemAccount,
            Err(BindError::EmptyRole) => Status::EmptyRole,
        }
    }

    fn catalog_error(&self) -> i32 {
        match self.0 {
            Err(account_management::BindError::Catalog(code)) => code,
            _ => ERR_UNEXPECTED,
        }
    }

    fn execute_account_mutation(&self, ctx: &ffi::ObExecContext) -> ffi::AccountMutationResult {
        use ffi::AccountMutationStatus as Status;
        let mut result = ffi::AccountMutationResult {
            status: Status::Unexpected,
            service_code: 0,
            detail: Vec::new(),
            warnings: Vec::new(),
        };
        if let Ok(Some(command)) = &self.0 {
            result.status = match command.execute(&mut MutationService(ctx)) {
                Ok(warnings) => {
                    result.warnings = warnings
                        .into_iter()
                        .map(|message| ffi::AccountWarning { message })
                        .collect();
                    Status::Done
                }
                Err(AccountMutationError::Service(code)) => {
                    result.service_code = code;
                    Status::CatalogError
                }
                Err(AccountMutationError::InvalidFailureIndex) => Status::InvalidArgument,
                Err(AccountMutationError::Failed(message)) => {
                    result.detail = message;
                    Status::AccountFailure
                }
            };
        }
        result
    }
}

struct AccountCatalogAdapter<'a>(&'a ffi::ObResolverParams);

impl AccountCatalog for AccountCatalogAdapter<'_> {
    type Error = i32;

    fn read_accounts(
        &mut self,
        principals: &[AccountPrincipal<'_>],
    ) -> Result<AccountFacts<i32>, i32> {
        let lookups: Vec<_> = principals.iter().copied().map(account_lookup).collect();
        let snapshot = ffi::read_account_catalog(self.0, &lookups);
        if snapshot.entries.len() != lookups.len() {
            return Err(ERR_UNEXPECTED);
        }
        let targets = snapshot
            .entries
            .into_iter()
            .zip(lookups)
            .map(|(entry, lookup)| {
                service_result(entry.service_code)?;
                let current = lookup.current.then(|| Account {
                    name: entry.current_name.into_boxed_slice(),
                    host: entry.current_host.into_boxed_slice(),
                });
                Ok(AccountFact {
                    current,
                    system: entry.system,
                })
            })
            .collect();
        Ok(AccountFacts {
            actor_is_system: snapshot.actor_is_system,
            targets,
        })
    }
}

struct AccountLockAdapter<'a>(&'a ffi::ObExecContext);

impl AccountLockService for AccountLockAdapter<'_> {
    type Error = i32;

    fn change_lock(
        &mut self,
        accounts: &[Account],
        locked: bool,
    ) -> Result<LockOutcome, Self::Error> {
        let accounts: Vec<_> = accounts.iter().map(bound_account).collect();
        let result = ffi::apply_account_lock(self.0, &accounts, locked);
        service_result(result.adapter_error)?;
        if result.all_failed {
            Ok(LockOutcome::AllFailed)
        } else {
            // An index that cannot fit in usize is invalid for any account list.
            Ok(LockOutcome::FailedAccounts(
                result
                    .failed
                    .iter()
                    .map(|&index| usize::try_from(index).unwrap_or(usize::MAX))
                    .collect(),
            ))
        }
    }
}

struct AccountLockBinding(Result<Option<AccountLock>, account_lock::BindError<i32>>);

fn bind_account_lock(statement: &Node, ctx: &ffi::ObResolverParams) -> Box<AccountLockBinding> {
    Box::new(AccountLockBinding(AccountLock::bind(
        statement,
        &mut AccountCatalogAdapter(ctx),
    )))
}

impl AccountLockBinding {
    fn diagnostic(&self) -> ffi::AccountLockDiagnostic<'_> {
        use account_lock::BindError;
        use ffi::AccountLockStatus as Status;
        let (status, service_code, detail) = match &self.0 {
            Ok(Some(_)) => (Status::Done, 0, &[][..]),
            Ok(None) | Err(BindError::MissingFacts) => (Status::InternalError, 0, &[][..]),
            Err(BindError::Catalog(code)) => (Status::ServiceError, *code, &[][..]),
            Err(BindError::EmptyName(host)) => (Status::EmptyName, 0, host.as_ref()),
            Err(BindError::SystemAccount) => (Status::SystemAccount, 0, &[][..]),
        };
        ffi::AccountLockDiagnostic {
            status,
            service_code,
            detail,
        }
    }

    fn execute_account_lock(&self, ctx: &ffi::ObExecContext) -> ffi::AccountLockResult {
        use ffi::AccountLockStatus as Status;
        let (status, service_code, detail) = match &self.0 {
            Ok(Some(request)) => match request.execute(&mut AccountLockAdapter(ctx)) {
                Ok(()) => (Status::Done, 0, Vec::new()),
                Err(LockError::Service(code)) => (Status::ServiceError, code, Vec::new()),
                Err(LockError::AccountFailure(message)) => (Status::AccountFailure, 0, message),
                Err(LockError::InvalidAccountIndex) => (Status::InvalidFailureIndex, 0, Vec::new()),
            },
            _ => (Status::InternalError, 0, Vec::new()),
        };
        ffi::AccountLockResult {
            status,
            service_code,
            detail,
        }
    }
}

struct TaskWaitAdapter<'a>(Pin<&'a mut ffi::DdlWaitAdapter>, ffi::TaskWaitMode);

impl DdlTaskObserver for TaskWaitAdapter<'_> {
    // The C++ catalog adapter retains the row for formatting and forwarding
    // its diagnostic in the existing SQL protocol.
    type Completion = ();
    type Interruption = i32;

    fn observe(&mut self, task: DdlTaskId, policy: WaitPolicy) -> Option<TaskCompletion<()>> {
        let observation = ffi::observe_ddl_task(
            self.0.as_mut(),
            task.get(),
            matches!(policy, WaitPolicy::RetryingChange),
        );
        observation.finished.then_some(TaskCompletion {
            result: (),
            retryable: observation.retryable,
        })
    }

    fn write_blocked(&mut self) -> bool {
        ffi::ddl_writes_blocked()
    }

    fn session_interruption(&mut self) -> Option<i32> {
        service_result(ffi::ddl_session_interruption(
            &self.0,
            self.1 == ffi::TaskWaitMode::IndexDrop,
        ))
        .err()
    }

    fn cancel(&mut self) -> bool {
        ffi::request_ddl_cancel(&self.0)
    }

    fn shutting_down(&mut self) -> bool {
        ffi::ddl_runtime_stopping(&self.0)
    }

    fn wait_for_update(&mut self, interval: Duration) {
        ffi::pause_ddl_poll(interval.as_micros() as u64);
    }
}

fn wait_ddl_task(
    ctx: Pin<&mut ffi::DdlWaitAdapter>,
    task_id: i64,
    mode: ffi::TaskWaitMode,
    retry_at_executor: bool,
) -> ffi::TaskWaitResult {
    use ffi::{TaskWaitMode as Mode, TaskWaitStatus as Status};
    let mut result = ffi::TaskWaitResult {
        status: Status::InvalidTask,
        session_error: 0,
    };
    let Some(task_id) = DdlTaskId::new(task_id) else {
        return result;
    };
    let policy = match mode {
        Mode::Observe => WaitPolicy::Observe,
        Mode::SchemaChange => WaitPolicy::SchemaChange {
            cancel_on_interrupt: false,
            retry_at_executor,
        },
        Mode::CancellableSchemaChange => WaitPolicy::SchemaChange {
            cancel_on_interrupt: true,
            retry_at_executor,
        },
        Mode::RetryingChange => WaitPolicy::RetryingChange,
        Mode::IndexDrop => WaitPolicy::IndexDrop,
        _ => return result,
    };
    result.status = match wait_for_task(task_id, policy, &mut TaskWaitAdapter(ctx, mode)) {
        WaitOutcome::Pending => Status::Pending,
        WaitOutcome::Completed {
            forward_diagnostic: true,
            ..
        } => Status::Completed,
        WaitOutcome::Completed {
            forward_diagnostic: false,
            ..
        } => Status::CompletedSilently,
        WaitOutcome::Retry => Status::Retry,
        WaitOutcome::Interrupted(error) => {
            result.session_error = error;
            Status::Interrupted
        }
        WaitOutcome::Unknown(UnknownStatus::Standby) => Status::Standby,
        WaitOutcome::Unknown(UnknownStatus::ShuttingDown) => Status::ShuttingDown,
    };
    result
}

struct IndexBuildAdapter<'a>(Pin<&'a mut ffi::CreateIndexAdapter>);

impl CreateIndexService for IndexBuildAdapter<'_> {
    type Error = i32;

    fn submit(&mut self) -> Result<BuildSubmission, Self::Error> {
        let submission = ffi::submit_index_build(self.0.as_mut());
        service_result(submission.code)?;
        Ok(BuildSubmission {
            index: CreatedIndex {
                id: submission.has_index.then_some(submission.index_id),
                catalog_version: submission.catalog_version,
            },
            task_id: submission.task_id,
            retry_at_executor: submission.retry_at_executor,
        })
    }

    fn assign_catalog_identity(&mut self, index: CreatedIndex) {
        ffi::assign_index_identity(
            self.0.as_mut(),
            index.id.unwrap_or(u64::MAX),
            index.catalog_version,
        );
    }

    fn wait_for_build(&mut self, task_id: i64, retry_at_executor: bool) -> Result<(), Self::Error> {
        service_result(ffi::wait_for_created_index(
            &self.0,
            task_id,
            retry_at_executor,
        ))
    }
}

struct AlterIndexAdapter<'a>(Pin<&'a mut ffi::AlterIndexObserverAdapter>);

impl AlterIndexObserver for AlterIndexAdapter<'_> {
    type Error = i32;

    fn interruption(&mut self) -> Option<IndexBuildInterruption<Self::Error>> {
        let interruption = ffi::alter_index_interruption(&self.0);
        (interruption.code != 0).then_some(IndexBuildInterruption {
            error: interruption.code,
            drop_unfinished_index: interruption.drop_unfinished_index,
        })
    }

    fn poll_completion(&mut self) -> Result<bool, Self::Error> {
        let observation = ffi::observe_alter_index(&self.0);
        service_result(observation.code).map(|()| observation.completed)
    }

    fn drop_unfinished_index(&mut self) {
        ffi::drop_unfinished_index(self.0.as_mut());
    }

    fn wait_for_update(&mut self, interval: Duration) {
        ffi::pause_ddl_poll(interval.as_micros() as u64);
    }
}

fn index_build_result(result: Result<(), BuildError<i32>>) -> ffi::IndexBuildResult {
    match result {
        Ok(()) => ffi::IndexBuildResult {
            code: 0,
            missing_index: false,
        },
        Err(BuildError::Service(code)) => ffi::IndexBuildResult {
            code,
            missing_index: false,
        },
        Err(BuildError::MissingIndex) => ffi::IndexBuildResult {
            code: 0,
            missing_index: true,
        },
    }
}

fn wait_alter_index(
    ctx: Pin<&mut ffi::AlterIndexObserverAdapter>,
    has_index: bool,
    if_not_exists: bool,
    can_drop_unfinished_index: bool,
) -> ffi::IndexBuildResult {
    index_build_result(index_build::wait_index_from_alter(
        &mut AlterIndexAdapter(ctx),
        has_index,
        if_not_exists,
        can_drop_unfinished_index,
    ))
}

fn index_form(kind: IndexKind) -> ffi::IndexForm {
    match kind {
        IndexKind::Normal => ffi::IndexForm::Normal,
        IndexKind::Unique => ffi::IndexForm::Unique,
        IndexKind::Spatial => ffi::IndexForm::Spatial,
        IndexKind::Fulltext => ffi::IndexForm::Fulltext,
        IndexKind::Vector => ffi::IndexForm::Vector,
    }
}

impl From<IndexFlavor> for ffi::IndexForm {
    fn from(flavor: IndexFlavor) -> Self {
        match flavor {
            IndexFlavor::Normal => Self::Normal,
            IndexFlavor::Unique => Self::Unique,
            IndexFlavor::Spatial => Self::Spatial,
            IndexFlavor::Fulltext => Self::Fulltext,
            IndexFlavor::Vector => Self::Vector,
            IndexFlavor::Multivalue => Self::Multivalue,
            IndexFlavor::UniqueMultivalue => Self::UniqueMultivalue,
        }
    }
}

fn index_flavor(form: ffi::IndexForm) -> Option<IndexFlavor> {
    match form {
        ffi::IndexForm::Normal => Some(IndexFlavor::Normal),
        ffi::IndexForm::Unique => Some(IndexFlavor::Unique),
        ffi::IndexForm::Spatial => Some(IndexFlavor::Spatial),
        ffi::IndexForm::Fulltext => Some(IndexFlavor::Fulltext),
        ffi::IndexForm::Vector => Some(IndexFlavor::Vector),
        ffi::IndexForm::Multivalue => Some(IndexFlavor::Multivalue),
        ffi::IndexForm::UniqueMultivalue => Some(IndexFlavor::UniqueMultivalue),
        _ => None,
    }
}

impl From<crate::index_domain::Diagnostic> for ffi::IndexDomainDiagnostic {
    fn from(diagnostic: crate::index_domain::Diagnostic) -> Self {
        use crate::index_domain::Diagnostic::*;
        match diagnostic {
            MissingColumn => Self::MissingColumn,
            SpatialNeedsGeometry => Self::SpatialNeedsGeometry,
            SpatialFlavor => Self::SpatialFlavor,
            SpatialKeyCount => Self::SpatialKeyCount,
            SpatialPrefix => Self::SpatialPrefix,
            SpatialGenerated => Self::SpatialGenerated,
            SpatialOrder => Self::SpatialOrder,
            SpatialNullable => Self::SpatialNullable,
            SpatialExpression => Self::SpatialExpression,
            FunctionalField => Self::FunctionalField,
            InvalidColumn => Self::InvalidColumn,
            VectorGenerated => Self::VectorGenerated,
            VectorType => Self::VectorType,
            VectorDimension => Self::VectorDimension,
            VectorParameters => Self::VectorParameters,
            FulltextType => Self::FulltextType,
        }
    }
}

fn bind_spatial_index_column(
    declared: ffi::IndexForm, effective: ffi::IndexForm, column: ffi::SpatialIndexColumn,
) -> ffi::SpatialIndexBinding {
    let rejected = |diagnostic| ffi::SpatialIndexBinding { diagnostic, form: effective };
    let (Some(declared), Some(effective)) = (index_flavor(declared), index_flavor(effective)) else {
        return rejected(ffi::IndexDomainDiagnostic::InvalidForm);
    };
    let column = column.present.then_some(crate::index_domain::SpatialColumn {
        geometry: column.geometry, key_count: column.key_count, prefix: column.prefix,
        virtual_generated: column.virtual_generated, explicit_order: column.explicit_order,
        nullable: column.nullable,
    });
    match crate::index_domain::spatial_column(declared, effective, column) {
        Ok(flavor) => ffi::SpatialIndexBinding { diagnostic: ffi::IndexDomainDiagnostic::Ok, form: flavor.into() },
        Err(error) => rejected(error.into()),
    }
}

fn validate_functional_index_key(
    declared: ffi::IndexForm, column_reference: bool, inline_index: bool, geometry: bool, collection: bool,
) -> ffi::IndexDomainDiagnostic {
    let Some(declared) = index_flavor(declared) else {
        return ffi::IndexDomainDiagnostic::InvalidForm;
    };
    crate::index_domain::functional_key(declared, column_reference, inline_index.then_some((geometry, collection)))
        .map_or_else(Into::into, |()| ffi::IndexDomainDiagnostic::Ok)
}

fn bind_vector_index_column(
    declared: ffi::IndexForm, valid: bool, generated: bool, collection: bool, text: bool,
) -> ffi::VectorIndexBinding {
    use crate::index_domain::VectorColumn;
    use ffi::{IndexDomainDiagnostic as Diagnostic, VectorIndexColumnKind as Kind};
    let rejected = |diagnostic| ffi::VectorIndexBinding { diagnostic, kind: Kind::OtherIndex };
    let Some(declared) = index_flavor(declared) else {
        return rejected(Diagnostic::InvalidForm);
    };
    let kind = match crate::index_domain::vector_column(declared, valid, generated, collection, text) {
        Ok(VectorColumn::OtherIndex) => Kind::OtherIndex,
        Ok(VectorColumn::Text) => Kind::Text,
        Ok(VectorColumn::Collection) => Kind::Collection,
        Err(error) => return rejected(error.into()),
    };
    ffi::VectorIndexBinding { diagnostic: Diagnostic::Ok, kind }
}

fn validate_vector_index_options(
    dense_dimension: bool, dimension: i64, max_dimension: i64, has_parameters: bool,
) -> ffi::IndexDomainDiagnostic {
    crate::index_domain::vector_options(dense_dimension.then_some(dimension), max_dimension, has_parameters)
        .map_or_else(Into::into, |()| ffi::IndexDomainDiagnostic::Ok)
}

fn validate_fulltext_index_column(declared: ffi::IndexForm, valid: bool, text: bool) -> ffi::IndexDomainDiagnostic {
    let Some(declared) = index_flavor(declared) else {
        return ffi::IndexDomainDiagnostic::InvalidForm;
    };
    crate::index_domain::fulltext_column(declared, valid, text)
        .map_or_else(Into::into, |()| ffi::IndexDomainDiagnostic::Ok)
}

fn classify_index_expression(expression: &[u8], max_bytes: usize) -> ffi::IndexExpressionKind {
    match index_definition::classify_index_expression(expression, max_bytes) {
        IndexExpressionKind::Ordinary => ffi::IndexExpressionKind::Ordinary,
        IndexExpressionKind::CastArray => ffi::IndexExpressionKind::CastArray,
        IndexExpressionKind::JsonQueryScalar => ffi::IndexExpressionKind::JsonQueryScalar,
        IndexExpressionKind::JsonQueryArray => ffi::IndexExpressionKind::JsonQueryArray,
    }
}

fn bind_index_key_expression(
    expression: &[u8],
    max_bytes: usize,
    form: ffi::IndexForm,
    explicit_direction: bool,
) -> ffi::IndexKeyExpression {
    use ffi::IndexKeyExpressionStatus as Status;
    let rejected = |status| ffi::IndexKeyExpression { status, form, multivalue: false };
    let Some(flavor) = index_flavor(form) else {
        return rejected(Status::InvalidForm);
    };
    match index_definition::bind_index_key_expression(expression, max_bytes, flavor, explicit_direction) {
        Ok(bound) => ffi::IndexKeyExpression {
            status: Status::Ok,
            form: bound.flavor.into(),
            multivalue: bound.kind.is_multivalue(),
        },
        Err(_) => rejected(Status::ExplicitMultivalueDirection),
    }
}

fn multivalue_array_definition(scalar: &[u8], max_bytes: usize) -> Vec<u8> {
    index_definition::multivalue_array_definition(scalar, max_bytes).unwrap_or_default()
}

fn matches_multivalue_array_definition(scalar: &[u8], array: &[u8], max_bytes: usize) -> bool {
    index_definition::matches_multivalue_array_definition(scalar, array, max_bytes)
}

impl From<IndexStorage> for ffi::IndexStorage {
    fn from(storage: IndexStorage) -> Self {
        match storage {
            IndexStorage::NormalLocal => Self::NormalLocal,
            IndexStorage::NormalGlobal => Self::NormalGlobal,
            IndexStorage::UniqueLocal => Self::UniqueLocal,
            IndexStorage::UniqueGlobal => Self::UniqueGlobal,
            IndexStorage::HeapPrimary => Self::HeapPrimary,
            IndexStorage::SpatialLocal => Self::SpatialLocal,
            IndexStorage::SpatialGlobal => Self::SpatialGlobal,
            IndexStorage::FulltextLocal => Self::FulltextLocal,
            IndexStorage::VectorLocal => Self::VectorLocal,
            IndexStorage::MultivalueLocal => Self::MultivalueLocal,
            IndexStorage::UniqueMultivalueLocal => Self::UniqueMultivalueLocal,
        }
    }
}

fn bind_inline_index_layout(
    index: &ffi::CreationIndex<'_>,
    effective_form: ffi::IndexForm,
    table_partitioned: bool,
    heap_organized: bool,
    has_heap_primary: bool,
) -> ffi::IndexStorageBinding {
    let Some(flavor) = index_flavor(effective_form) else {
        return index_layout_result(None);
    };
    let primary = if index.table_primary {
        InlinePrimaryKey::Table
    } else if index.column_primary {
        InlinePrimaryKey::Column { heap_organized, has_heap_primary }
    } else {
        InlinePrimaryKey::None
    };
    index_layout_result(Some(index_definition::bind_inline_index(flavor, index.global, table_partitioned, primary)))
}

fn bind_alter_index_layout(
    declared: ffi::IndexForm, effective: ffi::IndexForm, global: bool, table_partitioned: bool,
) -> ffi::IndexStorageBinding {
    let (Some(declared), Some(effective)) = (index_flavor(declared), index_flavor(effective)) else {
        return index_layout_result(None);
    };
    index_layout_result(Some(index_definition::bind_alter_index_storage(declared, effective, global, table_partitioned)))
}

fn index_layout_result(result: Option<Result<IndexStorage, GlobalIndexError>>) -> ffi::IndexStorageBinding {
    use ffi::IndexStorageStatus as Status;
    let rejected = |status| ffi::IndexStorageBinding {
        status,
        storage: ffi::IndexStorage::Unspecified,
        build_global_schema: false,
    };
    let Some(result) = result else {
        return rejected(Status::InvalidForm);
    };
    match result {
        Ok(storage) => ffi::IndexStorageBinding {
            status: Status::Allowed,
            storage: storage.into(),
            build_global_schema: storage.needs_inline_global_schema(),
        },
        Err(GlobalIndexError::Fulltext) => rejected(Status::Fulltext),
        Err(GlobalIndexError::Multivalue) => rejected(Status::Multivalue),
        Err(GlobalIndexError::Vector) => rejected(Status::Vector),
        Err(GlobalIndexError::SpatialOnPartitionedTable) => rejected(Status::SpatialOnPartitionedTable),
    }
}

impl From<crate::index_key::Diagnostic> for ffi::IndexKeyDiagnostic {
    fn from(error: crate::index_key::Diagnostic) -> Self {
        use crate::index_key::Diagnostic::*;
        match error {
            PrefixType => Self::PrefixType,
            PrefixLength => Self::PrefixLength,
            GeneratedPrefix => Self::GeneratedPrefix,
            TooLong => Self::TooLong,
            WrongColumn => Self::WrongColumn,
            MissingColumn => Self::MissingColumn,
            InvalidColumnId => Self::InvalidColumnId,
            FunctionalLob => Self::FunctionalLob,
            FunctionalJson => Self::FunctionalJson,
            Json => Self::Json,
            Collection => Self::Collection,
        }
    }
}

impl From<crate::index_name::Diagnostic> for ffi::IndexNameStatus {
    fn from(diagnostic: crate::index_name::Diagnostic) -> Self {
        use crate::index_name::Diagnostic;
        match diagnostic {
            Diagnostic::Invalid => Self::Invalid,
            Diagnostic::TooLong => Self::TooLong,
            Diagnostic::Duplicate => Self::Duplicate,
            Diagnostic::Exhausted => Self::Exhausted,
        }
    }
}

fn validate_index_name(name: &[u8], max_chars: usize, max_bytes: usize) -> ffi::IndexNameStatus {
    crate::index_name::validate(name, max_chars, max_bytes,
        ffi::index_name_character_width, ffi::index_name_byte_is_space)
        .err().map_or(ffi::IndexNameStatus::Ok, Into::into)
}

fn validate_inline_index_name(names: &ffi::IndexResolverNames, name: &[u8]) -> ffi::IndexNameStatus {
    crate::index_name::inline_explicit(name, ffi::resolver_index_name_exists(names, name))
        .err().map_or(ffi::IndexNameStatus::Ok, Into::into)
}

fn index_name_result(result: Result<Vec<u8>, crate::index_name::NameError<i32>>) -> ffi::IndexNameResult {
    use crate::index_name::NameError;
    let (code, status, name) = match result {
        Ok(name) => (0, ffi::IndexNameStatus::Ok, name),
        Err(NameError::Lookup(code)) => (code, ffi::IndexNameStatus::Ok, Vec::new()),
        Err(NameError::Diagnostic(status)) => (0, status.into(), Vec::new()),
    };
    ffi::IndexNameResult { code, status, name }
}

fn select_resolver_index_name(
    names: &ffi::IndexResolverNames,
    first_column: &[u8],
    functional: bool,
    suffix_capacity: usize,
) -> ffi::IndexNameResult {
    index_name_result(crate::index_name::generate(first_column, functional, suffix_capacity,
        |_, candidate| Ok(ffi::resolver_index_name_exists(names, candidate))))
}

fn select_catalog_index_name(
    names: &ffi::IndexCatalogNames,
    history: &IndexNameHistory,
    first_column: &[u8],
    suffix_capacity: usize,
) -> ffi::IndexNameResult {
    index_name_result(crate::index_name::generate(first_column, false, suffix_capacity, |kind, candidate| {
        let present = catalog_index_present(names, candidate)?;
        Ok(history.generated_candidate_occupied(kind, candidate, present))
    }))
}

fn catalog_index_present(names: &ffi::IndexCatalogNames, name: &[u8]) -> Result<bool, i32> {
    let facts = ffi::read_catalog_index_name(names, name);
    service_result(facts.code)?;
    Ok(facts.present)
}

fn new_index_name_history(capacity: usize) -> Box<IndexNameHistory> {
    Box::new(IndexNameHistory::new(capacity, ffi::creation_column_name_hash, ffi::creation_column_names_equal))
}

fn index_alter_name_result(result: Result<(), crate::index_name::Conflict>) -> ffi::IndexAlterNameResult {
    use crate::index_name::Conflict;
    use ffi::IndexNameConflict as Status;
    let status = match result {
        Ok(()) => Status::Ok,
        Err(Conflict::DuplicateTarget) => Status::DuplicateTarget,
        Err(Conflict::MissingOrigin) => Status::MissingOrigin,
        Err(Conflict::RepeatedDrop) => Status::RepeatedDrop,
        Err(Conflict::VisibilityChanged) => Status::VisibilityChanged,
        Err(Conflict::RepeatedVisibility) => Status::RepeatedVisibility,
        Err(Conflict::AlreadyRecorded) => Status::AlreadyRecorded,
        Err(Conflict::Capacity) => Status::Capacity,
    };
    ffi::IndexAlterNameResult { code: 0, status }
}

fn index_alter_service_error(code: i32) -> ffi::IndexAlterNameResult {
    ffi::IndexAlterNameResult { code, status: ffi::IndexNameConflict::Ok }
}

fn check_index_add_name(
    names: &ffi::IndexCatalogNames, history: &IndexNameHistory, name: &[u8],
) -> ffi::IndexAlterNameResult {
    match catalog_index_present(names, name) {
        Ok(present) => index_alter_name_result(history.check_add(name, present)),
        Err(code) => index_alter_service_error(code),
    }
}

fn prepare_index_drop_name(history: &mut IndexNameHistory, name: &[u8]) -> ffi::IndexAlterNameResult {
    index_alter_name_result(history.prepare_drop(name))
}

fn change_index_metadata(
    names: &ffi::IndexCatalogNames,
    history: &mut IndexNameHistory,
    mut writer: Pin<&mut ffi::IndexMetadataWriter>,
    request: &ffi::IndexMetadataRequest<'_>,
) -> ffi::IndexAlterNameResult {
    use crate::index_name::{MetadataChange, MetadataError, MetadataStep};
    use ffi::{IndexMetadataKind as Kind, IndexMetadataStep as Step};
    let change = match request.kind {
        Kind::Visibility => MetadataChange::Visibility(request.source),
        Kind::Parallelism => MetadataChange::Parallelism(request.source),
        Kind::Rename => MetadataChange::Rename { source: request.source, target: request.target },
        _ => return index_alter_service_error(ERR_UNEXPECTED),
    };
    let result = history.change_metadata(change, |name| catalog_index_present(names, name), |step| {
        let step = match step {
            MetadataStep::BeforeRename => Step::BeforeRename,
            MetadataStep::CheckRebuild => Step::CheckRebuild,
            MetadataStep::Write => Step::Write,
        };
        service_result(ffi::apply_index_metadata_step(writer.as_mut(), step))
    });
    match result {
        Ok(()) => index_alter_name_result(Ok(())),
        Err(MetadataError::Name(conflict)) => index_alter_name_result(Err(conflict)),
        Err(MetadataError::Service(code)) => index_alter_service_error(code),
    }
}

fn record_index_add_name(history: &mut IndexNameHistory, name: &[u8]) -> ffi::IndexAlterNameResult {
    index_alter_name_result(history.record_add(name))
}

struct MockParentRemoval<'a>(Pin<&'a mut ffi::MockParentRemovalWriter>);

impl crate::mock_fk_parent::Catalog for MockParentRemoval<'_> {
    type Error = i32;

    fn removed_key(&self, slot: usize) -> Result<crate::mock_fk_parent::RemovedKey, i32> {
        let key = ffi::read_removed_mock_parent_key(&self.0, slot);
        service_result(key.code)?;
        Ok(crate::mock_fk_parent::RemovedKey { parent: key.parent, id: key.id })
    }

    fn load_parent(&mut self, parent: u64) -> Result<(), i32> {
        service_result(ffi::load_mock_parent_for_removal(self.0.as_mut(), parent))
    }

    fn original_keys(&self, slot: usize) -> Vec<u64> {
        ffi::read_mock_parent_keys(&self.0, slot)
    }

    fn retain_keys(&mut self, slot: usize, keys: &[usize]) -> Result<(), i32> {
        service_result(ffi::retain_mock_parent_keys(self.0.as_mut(), slot, keys))
    }

    fn original_columns(&self, slot: usize) -> Vec<u64> {
        ffi::read_mock_parent_columns(&self.0, slot)
    }

    fn key_columns(&self, slot: usize, key: usize) -> Vec<u64> {
        ffi::read_mock_parent_key_columns(&self.0, slot, key)
    }

    fn stage_update(&mut self, slot: usize, update: crate::mock_fk_parent::Update) -> Result<(), i32> {
        use crate::mock_fk_parent::Update;
        use ffi::MockParentUpdate as Wire;
        let (kind, columns): (_, &[_]) = match &update {
            Update::Version(columns) => (Wire::Version, columns),
            Update::DropParent => (Wire::DropParent, &[]),
            Update::DropColumns(columns) => (Wire::DropColumns, columns),
        };
        service_result(ffi::stage_mock_parent_update(self.0.as_mut(), slot, kind, columns))
    }
}

fn remove_mock_parent_keys(writer: Pin<&mut ffi::MockParentRemovalWriter>, count: usize) -> i32 {
    use crate::mock_fk_parent::{self, RemovalError};
    match mock_fk_parent::remove_keys(&mut MockParentRemoval(writer), count) {
        Ok(()) => 0,
        Err(RemovalError::Catalog(code)) => code,
        Err(RemovalError::MissingColumn(_)) => ERR_UNEXPECTED,
    }
}

fn bind_mock_parent_columns(request: &ffi::MockParentBindingRequest<'_>) -> ffi::MockParentBindingResult {
    use crate::mock_fk_parent::{self, BindError, BindMode, BindingOperation, NamedColumn};
    use ffi::{MockParentBindingOperation as Operation, MockParentBindingStatus as Status};

    let mode = if request.alter { BindMode::AlterTable } else { BindMode::CreateTable };
    fn column<'a>(column: &ffi::MockParentNamedColumn<'a>) -> NamedColumn<'a> {
        NamedColumn { name: column.name, id: column.id }
    }
    let staged: Vec<_> = request.staged.iter().map(column).collect();
    let original: Option<Vec<_>> = request.has_original.then(|| request.original.iter().map(column).collect());
    match mock_fk_parent::bind_columns(
        mode, request.existing, &staged, original.as_deref(),
        request.requested.iter().map(|item| item.text),
    ) {
        Ok(plan) => ffi::MockParentBindingResult {
            status: Status::Bound,
            duplicate_slot: 0,
            operation: match plan.operation {
                BindingOperation::CreateParent => Operation::CreateParent,
                BindingOperation::AddColumns => Operation::AddColumns,
                BindingOperation::Version => Operation::Version,
            },
            columns: plan.columns.into_iter().map(|column| ffi::MockParentColumnBinding {
                id: column.id,
                insert: column.insert,
            }).collect(),
        },
        Err(error) => {
            let (status, duplicate_slot) = match error {
                BindError::DuplicateColumn(slot) => (Status::DuplicateColumn, slot),
                BindError::MissingCatalogColumns => (Status::MissingCatalogColumns, 0),
            };
            ffi::MockParentBindingResult { status, duplicate_slot, operation: Operation::Version, columns: Vec::new() }
        }
    }
}

struct MockParentDrop<'a>(Pin<&'a mut ffi::MockParentDropWriter>);

impl crate::mock_fk_parent::DropCatalog for MockParentDrop<'_> {
    type Error = i32;

    fn key(&self, slot: usize) -> crate::mock_fk_parent::DropKey {
        let key = ffi::read_mock_parent_drop_key(&self.0, slot);
        crate::mock_fk_parent::DropKey {
            self_reference: key.self_reference,
            child_is_dropping: key.child_is_dropping,
            child_is_target: key.child_is_target,
        }
    }

    fn lookup_child(&mut self, slot: usize) -> Result<bool, i32> {
        let child = ffi::lookup_mock_parent_drop_child(self.0.as_mut(), slot);
        service_result(child.code).map(|()| child.same_database)
    }

    fn reject(&self, reason: crate::mock_fk_parent::DropRejection) -> i32 {
        use crate::mock_fk_parent::DropRejection;
        use ffi::MockParentDropRejection as Wire;
        let wire = match reason {
            DropRejection::Referenced => Wire::Referenced,
            DropRejection::MultipleTables => Wire::MultipleTables,
            DropRejection::CrossDatabase => Wire::CrossDatabase,
        };
        ffi::reject_mock_parent_drop(&self.0, wire)
    }

    fn begin_parent(&mut self) -> Result<(), i32> {
        service_result(ffi::begin_mock_parent_for_drop(self.0.as_mut()))
    }

    fn add_key(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::add_mock_parent_drop_key(self.0.as_mut(), slot))
    }

    fn key_columns(&self, slot: usize) -> Vec<u64> {
        ffi::read_mock_parent_drop_columns(&self.0, slot)
    }

    fn add_column(&mut self, column: u64) -> Result<(), i32> {
        service_result(ffi::add_mock_parent_drop_column(self.0.as_mut(), column))
    }
}

fn prepare_mock_parent_for_drop(
    writer: Pin<&mut ffi::MockParentDropWriter>,
    count: usize,
    is_child: bool,
    foreign_key_checks: bool,
    multiple_tables: bool,
) -> ffi::MockParentDropResult {
    match crate::mock_fk_parent::prepare_parent_for_drop(
        &mut MockParentDrop(writer), count, is_child, foreign_key_checks, multiple_tables,
    ) {
        Ok(create_parent) => ffi::MockParentDropResult { code: 0, create_parent },
        Err(code) => ffi::MockParentDropResult { code, create_parent: false },
    }
}

struct MockParentReplacement<'a>(Pin<&'a mut ffi::MockParentReplacementWriter>);

impl crate::mock_fk_parent::ReplacementCatalog for MockParentReplacement<'_> {
    type Error = i32;

    fn referenced_columns(&self, slot: usize) -> Vec<u64> {
        ffi::read_replacement_foreign_key(&self.0, slot)
    }

    fn real_column(&self, column: u64) -> Result<u64, i32> {
        let result = ffi::lookup_replacement_column(&self.0, column);
        service_result(result.code).map(|()| result.id)
    }

    fn primary_columns(&self) -> Result<Vec<u64>, i32> {
        let result = ffi::read_replacement_primary_key(&self.0);
        service_result(result.code).map(|()| result.columns)
    }

    fn unique_key(&self, slot: usize) -> Result<Option<crate::mock_fk_parent::UniqueKey>, i32> {
        let result = ffi::read_replacement_index(&self.0, slot);
        service_result(result.code).map(|()| {
            result.unique.then_some(crate::mock_fk_parent::UniqueKey {
                id: result.id,
                columns: result.columns,
            })
        })
    }

    fn stage(
        &mut self,
        slot: usize,
        columns: &[u64],
        reference: crate::mock_fk_parent::ReplacementReference,
    ) -> Result<(), i32> {
        use crate::mock_fk_parent::ReplacementReference;
        let (unique, index_id) = match reference {
            ReplacementReference::Primary => (false, 0),
            ReplacementReference::Unique(id) => (true, id),
        };
        service_result(ffi::stage_replacement_foreign_key(
            self.0.as_mut(), slot, columns, unique, index_id,
        ))
    }
}

struct CreateBaseSchema<'a>(Pin<&'a mut ffi::CreateBaseCatalog>);

impl crate::table_creation::BaseSchemaCatalog for CreateBaseSchema<'_> {
    type Error = i32;

    fn prepare_partition_schema(&mut self) -> Result<(), i32> {
        service_result(ffi::prepare_create_base_partitions(self.0.as_mut()))
    }

    fn admit_check_names(&mut self) -> Result<(), i32> {
        service_result(ffi::admit_create_base_constraints(self.0.as_mut()))
    }

    fn reserve_identities(&mut self, count: usize) -> Result<(), i32> {
        service_result(ffi::reserve_create_base_ids(self.0.as_mut(), count))
    }

    fn install_table_identity(&mut self) -> Result<(), i32> {
        service_result(ffi::install_create_base_identity(self.0.as_mut()))
    }

    fn install_constraint(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::install_create_base_constraint(self.0.as_mut(), slot))
    }
}

fn generate_create_base_schema(
    catalog: Pin<&mut ffi::CreateBaseCatalog>, has_explicit_identity: bool, constraints: usize,
) -> ffi::CreateBaseResult {
    use crate::table_creation::{generate_base_schema, BaseSchemaError};
    let (code, explicit_identity) = match generate_base_schema(
        &mut CreateBaseSchema(catalog), has_explicit_identity, constraints,
    ) {
        Ok(()) => (0, false),
        Err(BaseSchemaError::Catalog(code)) => (code, false),
        Err(BaseSchemaError::ExplicitIdentity) => (0, true),
    };
    ffi::CreateBaseResult { code, explicit_identity }
}

struct CreateSchemaWriter<'a>(Pin<&'a mut ffi::CreateSchemaCatalog>);

impl crate::create_persistence::SchemaWriter for CreateSchemaWriter<'_> {
    type Error = i32;

    fn lock_dictionary(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::lock_create_dictionary(self.0.as_mut(), slot))
    }

    fn stamp_version(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::stamp_create_schema_version(self.0.as_mut(), slot))
    }

    fn is_vector_delta(&self, slot: usize) -> bool {
        ffi::create_schema_is_vector_delta(&self.0, slot)
    }

    fn add_vector_jobs(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::add_create_vector_jobs(self.0.as_mut(), slot))
    }

    fn write_batch(&mut self) -> Result<(), i32> {
        service_result(ffi::write_create_schema_batch(self.0.as_mut()))
    }
}

fn persist_create_schemas(catalog: Pin<&mut ffi::CreateSchemaCatalog>, schemas: usize) -> i32 {
    crate::create_persistence::persist_schemas(&mut CreateSchemaWriter(catalog), schemas).err().unwrap_or(0)
}

struct CreateTabletWriter<'a>(Pin<&'a mut ffi::CreateTabletCatalog>);

impl crate::create_persistence::TabletWriter for CreateTabletWriter<'_> {
    type Error = i32;

    fn tablet_facts(&self, slot: usize) -> crate::create_persistence::TabletFacts {
        let facts = ffi::read_create_tablet_facts(&self.0, slot);
        crate::create_persistence::TabletFacts {
            has_tablet: facts.has_tablet,
            global_index: facts.global_index,
        }
    }

    fn add_local(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::collect_create_local_tablet(self.0.as_mut(), slot))
    }

    fn queue_global(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::queue_create_global_tablet(self.0.as_mut(), slot))
    }

    fn add_origin_version(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::collect_create_origin_version(self.0.as_mut(), slot))
    }

    fn write_origin_versions(&mut self) -> Result<(), i32> {
        service_result(ffi::write_create_origin_versions(self.0.as_mut()))
    }

    fn queue_local(&mut self) -> Result<(), i32> {
        service_result(ffi::queue_create_local_tablets(self.0.as_mut()))
    }

    fn execute(&mut self) -> Result<(), i32> {
        service_result(ffi::execute_create_tablets(self.0.as_mut()))
    }
}

fn persist_create_tablets(catalog: Pin<&mut ffi::CreateTabletCatalog>, schemas: usize) -> i32 {
    crate::create_persistence::persist_tablets(&mut CreateTabletWriter(catalog), schemas).err().unwrap_or(0)
}

struct LikeBaseSchema<'a>(Pin<&'a mut ffi::CopyBaseCatalog>);

impl crate::table_copy::CopyBaseCatalog for LikeBaseSchema<'_> {
    type Error = i32;

    fn clone_schema(&mut self) -> Result<crate::table_copy::CopyBaseFacts, i32> {
        use crate::table_copy::{CopyBaseFacts, CopyBaseSource};
        use ffi::CopyBaseSourceKind as Wire;
        let facts = ffi::clone_copy_base_schema(self.0.as_mut());
        service_result(facts.code)?;
        Ok(CopyBaseFacts {
            constraints: facts.constraints,
            source: match facts.kind {
                Wire::UserTable => CopyBaseSource::UserTable,
                Wire::SystemTable => CopyBaseSource::SystemTable,
                Wire::SystemView => CopyBaseSource::SystemView,
                _ => CopyBaseSource::Other,
            },
        })
    }

    fn reserve_ids(&mut self, count: usize) -> Result<(), i32> {
        service_result(ffi::reserve_copy_base_ids(self.0.as_mut(), count))
    }

    fn install_identity(&mut self) -> Result<bool, i32> {
        let result = ffi::install_copy_base_identity(self.0.as_mut());
        service_result(result.code).map(|()| result.has_constraints)
    }

    fn copy_constraints(&mut self) -> Result<(), i32> {
        service_result(ffi::bind_copy_base_constraints(self.0.as_mut()))
    }

    fn set_kind(&mut self, kind: crate::table_copy::CopyBaseKind) {
        use crate::table_copy::CopyBaseKind;
        use ffi::CopyBaseTargetKind as Wire;
        let kind = match kind {
            CopyBaseKind::Keep => Wire::Keep,
            CopyBaseKind::UserTable => Wire::UserTable,
            CopyBaseKind::UserView => Wire::UserView,
            CopyBaseKind::Temporary => Wire::Temporary,
        };
        ffi::set_copy_base_kind(self.0.as_mut(), kind);
    }

    fn publish(&mut self) -> Result<(), i32> {
        service_result(ffi::publish_copy_base_schema(self.0.as_mut()))
    }
}

fn clone_create_like_base_schema(catalog: Pin<&mut ffi::CopyBaseCatalog>, temporary: bool) -> i32 {
    crate::table_copy::copy_base_schema(&mut LikeBaseSchema(catalog), temporary).err().unwrap_or(0)
}

struct CopyAuxiliaries<'a>(Pin<&'a mut ffi::CopyAuxiliaryCatalog>);

impl crate::create_auxiliary::CopyAuxiliaryCatalog for CopyAuxiliaries<'_> {
    type Error = i32;

    fn load_indexes(&mut self) -> Result<usize, i32> {
        let facts = ffi::load_copy_aux_indexes(self.0.as_mut());
        service_result(facts.code).map(|()| facts.count)
    }

    fn has_lob_columns(&self) -> bool {
        ffi::copy_schema_has_lob(&self.0)
    }

    fn reserve_ids(&mut self, count: usize) -> Result<(), i32> {
        service_result(ffi::reserve_copy_aux_ids(self.0.as_mut(), count))
    }

    fn lookup_index(&mut self, slot: usize) -> Result<Option<crate::create_auxiliary::StoredIndex>, i32> {
        let index = ffi::lookup_copy_aux_index(self.0.as_mut(), slot);
        service_result(index.code)?;
        Ok(index.present.then_some(crate::create_auxiliary::StoredIndex {
            recycled: index.recycled, available: index.available,
        }))
    }

    fn copy_index(&mut self) -> Result<crate::create_auxiliary::IndexRoleFacts, i32> {
        let facts = ffi::prepare_copy_aux_index(self.0.as_mut());
        service_result(facts.code)?;
        Ok(crate::create_auxiliary::IndexRoleFacts {
            shared: facts.shared, domain: facts.domain, component: facts.component,
        })
    }

    fn append_index(&mut self, role: crate::create_auxiliary::CopyIndexRole) -> Result<(), i32> {
        use crate::create_auxiliary::CopyIndexRole;
        use ffi::CopyAuxIndexRole as Wire;
        let role = match role {
            CopyIndexRole::Shared => Wire::Shared,
            CopyIndexRole::Domain => Wire::Domain,
            CopyIndexRole::Component => Wire::Component,
            CopyIndexRole::Ordinary => Wire::Ordinary,
        };
        service_result(ffi::append_copy_aux_index(self.0.as_mut(), role))
    }

    fn assemble_domain_indexes(&mut self) -> Result<(), i32> {
        service_result(ffi::assemble_copy_domain_indexes(self.0.as_mut()))
    }

    fn build_lob(&mut self) -> Result<(), i32> {
        service_result(ffi::build_copy_aux_lob(self.0.as_mut()))
    }
}

fn copy_create_auxiliary_schemas(catalog: Pin<&mut ffi::CopyAuxiliaryCatalog>) -> ffi::CopyAuxiliaryResult {
    use crate::create_auxiliary::{copy_auxiliaries, CopyAuxiliaryError};
    let (code, missing_index) = match copy_auxiliaries(&mut CopyAuxiliaries(catalog)) {
        Ok(()) => (0, false),
        Err(CopyAuxiliaryError::Service(code)) => (code, false),
        Err(CopyAuxiliaryError::MissingIndex) => (0, true),
    };
    ffi::CopyAuxiliaryResult { code, missing_index }
}

struct CreateAuxiliaries<'a>(Pin<&'a mut ffi::CreateAuxiliaryCatalog>);

impl crate::create_auxiliary::Catalog for CreateAuxiliaries<'_> {
    type Error = i32;

    fn lob_facts(&self) -> Result<crate::create_auxiliary::LobFacts, i32> {
        let facts = ffi::read_create_aux_lob(&self.0);
        service_result(facts.code)?;
        Ok(crate::create_auxiliary::LobFacts {
            has_columns: facts.has_columns,
            has_auxiliary: facts.has_auxiliary,
        })
    }

    fn reserve_ids(&mut self, count: usize) -> Result<(), i32> {
        service_result(ffi::reserve_create_aux_ids(self.0.as_mut(), count))
    }

    fn index_facts(&self, slot: usize) -> crate::create_auxiliary::IndexFacts {
        use crate::create_auxiliary::{GlobalIndexFamily, IndexFacts};
        use ffi::CreateGlobalIndexFamily as Wire;
        let facts = ffi::read_create_aux_index(&self.0, slot);
        IndexFacts {
            family: match facts.family {
                Wire::Ordinary => GlobalIndexFamily::Ordinary,
                Wire::FullText => GlobalIndexFamily::FullText,
                _ => GlobalIndexFamily::Other,
            },
            table_partitioned: facts.table_partitioned,
            index_partitioned: facts.index_partitioned,
        }
    }

    fn build_index(&mut self, slot: usize, layout: crate::create_auxiliary::IndexLayout) -> Result<(), i32> {
        use crate::create_auxiliary::IndexLayout;
        use ffi::CreateAuxIndexLayout as Wire;
        let layout = match layout {
            IndexLayout::Build => Wire::Build,
            IndexLayout::BuildLocalStorage => Wire::BuildLocalStorage,
            IndexLayout::UseResolvedColumns => Wire::UseResolvedColumns,
        };
        service_result(ffi::build_create_aux_index(self.0.as_mut(), slot, layout))
    }

    fn build_lob(&mut self, build: crate::create_auxiliary::LobBuild) -> Result<(), i32> {
        service_result(ffi::build_create_aux_lob(
            self.0.as_mut(), build == crate::create_auxiliary::LobBuild::Discovered,
        ))
    }
}

fn generate_create_auxiliary_schemas(catalog: Pin<&mut ffi::CreateAuxiliaryCatalog>, indexes: usize) -> i32 {
    crate::create_auxiliary::generate(&mut CreateAuxiliaries(catalog), indexes).err().unwrap_or(0)
}

struct CreateForeignKeys<'a>(Pin<&'a mut ffi::CreateForeignKeyGenerator>);

impl crate::foreign_key::CreateGeneration for CreateForeignKeys<'_> {
    type Error = i32;

    fn reserve_keys(&mut self, count: usize) -> Result<(), i32> {
        service_result(ffi::reserve_created_foreign_keys(self.0.as_mut(), count))
    }

    fn admit(&mut self, slot: usize) -> Result<bool, i32> {
        let result = ffi::admit_created_foreign_key_slot(self.0.as_mut(), slot);
        service_result(result.code).map(|()| result.mock)
    }

    fn stage_mock(&mut self) -> Result<(), i32> {
        service_result(ffi::stage_created_foreign_key_mock(self.0.as_mut()))
    }

    fn bind_columns(&mut self) -> Result<(), i32> {
        service_result(ffi::bind_created_foreign_key_columns(self.0.as_mut()))
    }

    fn append_child_key(&mut self) -> Result<(), i32> {
        service_result(ffi::append_created_child_key(self.0.as_mut()))
    }

    fn append_mock_key(&mut self) -> Result<(), i32> {
        service_result(ffi::append_created_mock_key(self.0.as_mut()))
    }

    fn collect_mock_parents(&mut self) -> Result<(), i32> {
        service_result(ffi::collect_created_mock_parents(self.0.as_mut()))
    }

    fn prepare_replacement(&mut self, id: u64) -> Result<bool, i32> {
        let result = ffi::replace_created_mock_parent(self.0.as_mut(), id);
        service_result(result.code).map(|()| result.mock)
    }

    fn append_replacement(&mut self) -> Result<(), i32> {
        service_result(ffi::append_created_mock_replacement(self.0.as_mut()))
    }
}

fn generate_created_foreign_keys(generator: Pin<&mut ffi::CreateForeignKeyGenerator>, count: usize,
    has_replacement: bool, replacement: u64) -> i32 {
    crate::foreign_key::generate_create_keys(
        &mut CreateForeignKeys(generator), count, has_replacement.then_some(replacement),
    ).err().unwrap_or(0)
}

struct MockStaging<'a>(Pin<&'a mut ffi::CreateMockStagingCatalog>);

impl crate::mock_fk_parent::CreateStaging for MockStaging<'_> {
    type Error = i32;

    fn read_previous(&mut self, id: u64) -> Result<bool, i32> {
        let result = ffi::read_previous_create_mock(self.0.as_mut(), id);
        service_result(result.code).map(|()| result.found)
    }

    fn lookup_staged(&mut self) -> Result<crate::mock_fk_parent::StagingLookup, i32> {
        use crate::mock_fk_parent::StagingLookup;
        let result = ffi::find_staged_create_mock(self.0.as_mut());
        service_result(result.code)?;
        Ok(match (result.found, result.valid) {
            (false, _) => StagingLookup::Absent,
            (true, true) => StagingLookup::Pending,
            (true, false) => StagingLookup::Invalid,
        })
    }

    fn allocate(&mut self) -> Result<(), i32> {
        service_result(ffi::allocate_create_mock(self.0.as_mut()))
    }

    fn clone_previous(&mut self) -> Result<(), i32> {
        service_result(ffi::clone_previous_create_mock(self.0.as_mut()))
    }

    fn initialize_new(&mut self) -> Result<(), i32> {
        service_result(ffi::initialize_new_create_mock(self.0.as_mut()))
    }

    fn register(&mut self) -> Result<(), i32> {
        service_result(ffi::register_create_mock(self.0.as_mut()))
    }

    fn bind_columns(&mut self) -> Result<(), i32> {
        service_result(ffi::bind_staged_create_mock(self.0.as_mut()))
    }
}

fn stage_create_mock_parent(
    catalog: Pin<&mut ffi::CreateMockStagingCatalog>, is_mock: bool, had_previous: bool, previous: u64,
) -> ffi::MockStagingResult {
    use crate::mock_fk_parent::{stage_created_parent, StagingError};
    use ffi::MockStagingStatus as Status;
    let (status, code) = match stage_created_parent(
        &mut MockStaging(catalog), is_mock, had_previous.then_some(previous),
    ) {
        Ok(()) => (Status::Valid, 0),
        Err(StagingError::Catalog(code)) => (Status::ServiceError, code),
        Err(StagingError::MissingPrevious) => (Status::MissingPrevious, 0),
        Err(StagingError::InvalidMock) => (Status::InvalidMock, 0),
    };
    ffi::MockStagingResult { code, status }
}

struct MockPublication<'a>(Pin<&'a mut ffi::MockPublicationCatalog>);

impl crate::mock_fk_parent::PublicationCatalog for MockPublication<'_> {
    type Error = i32;

    fn prepare(&mut self, slot: usize) -> Result<Option<crate::mock_fk_parent::PublicationOperation>, i32> {
        use crate::mock_fk_parent::PublicationOperation;
        use ffi::MockPublicationOperation as Wire;
        let entry = ffi::prepare_mock_publication(self.0.as_mut(), slot);
        service_result(entry.code)?;
        Ok(entry.present.then_some(match entry.operation {
            Wire::Insert => PublicationOperation::Insert,
            Wire::Alter => PublicationOperation::Alter,
            Wire::Replace => PublicationOperation::Replace,
            _ => PublicationOperation::Unsupported,
        }))
    }

    fn insert(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::insert_published_mock(self.0.as_mut(), slot))
    }

    fn alter(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::alter_published_mock(self.0.as_mut(), slot))
    }

    fn replace(&mut self, slot: usize, previous: u64) -> Result<Option<usize>, i32> {
        let replaced = ffi::replace_published_mock(self.0.as_mut(), slot, previous);
        service_result(replaced.code).map(|()| replaced.present.then_some(replaced.count))
    }

    fn child_version(&mut self, slot: usize, child: usize) -> Result<Option<crate::mock_fk_parent::VersionTarget>, i32> {
        let target = ffi::read_mock_publication_child(self.0.as_mut(), slot, child);
        service_result(target.code)?;
        Ok(target.present.then_some(crate::mock_fk_parent::VersionTarget {
            id: target.id, offline_ddl_allowed: target.offline_ddl_allowed,
        }))
    }

    fn refresh_version(&mut self, table: crate::mock_fk_parent::VersionTarget) -> Result<(), i32> {
        service_result(ffi::refresh_mock_publication_version(
            self.0.as_mut(), table.id, table.offline_ddl_allowed,
        ))
    }
}

fn publish_created_mock_parents(
    catalog: Pin<&mut ffi::MockPublicationCatalog>, count: usize, has_replacement: bool,
    replacement: u64, parent: u64,
) -> ffi::MockPublicationResult {
    use crate::mock_fk_parent::{publish, PublicationError};
    use ffi::MockPublicationStatus as Status;
    let (status, code) = match publish(
        &mut MockPublication(catalog), count, has_replacement.then_some(replacement), parent,
    ) {
        Ok(()) => (Status::Valid, 0),
        Err(PublicationError::Catalog(code)) => (Status::ServiceError, code),
        Err(PublicationError::MissingSchema) => (Status::MissingSchema, 0),
        Err(PublicationError::Unsupported) => (Status::Unsupported, 0),
    };
    ffi::MockPublicationResult { code, status }
}

fn bind_mock_parent_replacement(
    writer: Pin<&mut ffi::MockParentReplacementWriter>,
    key_count: usize,
    index_count: usize,
) -> ffi::MockParentReplacementResult {
    use crate::mock_fk_parent::{self, ReplacementError};
    let (code, missing_key) = match mock_fk_parent::bind_replacement(
        &mut MockParentReplacement(writer), key_count, index_count,
    ) {
        Ok(()) => (0, false),
        Err(ReplacementError::NoMatchingKey) => (0, true),
        Err(ReplacementError::Catalog(code)) => (code, false),
    };
    ffi::MockParentReplacementResult { code, missing_key }
}

struct ForeignKeyColumns<'a>(Pin<&'a mut ffi::ForeignKeyColumnReader>);

impl crate::foreign_key::ColumnCatalog for ForeignKeyColumns<'_> {
    fn same_name(&self, slot: usize) -> bool {
        ffi::foreign_key_columns_share_name(&self.0, slot)
    }

    fn column_pair(&mut self, slot: usize) -> Option<(crate::foreign_key::StorageColumn, crate::foreign_key::StorageColumn)> {
        foreign_key_storage_pair(ffi::read_foreign_key_column_pair(self.0.as_mut(), slot))
    }
}

fn foreign_key_storage_pair(pair: ffi::ForeignKeyStoragePair) -> Option<(crate::foreign_key::StorageColumn, crate::foreign_key::StorageColumn)> {
    use crate::foreign_key::{StorageClass, StorageColumn};
    use ffi::ForeignKeyStorageClass as Wire;
    fn column(value: ffi::ForeignKeyStorageColumn) -> StorageColumn {
        StorageColumn {
            code: value.code,
            class: match value.storage_class {
                Wire::Float => StorageClass::Float,
                Wire::Double => StorageClass::Double,
                Wire::DecimalInteger => StorageClass::DecimalInteger,
                Wire::Number => StorageClass::Number,
                Wire::String => StorageClass::String,
                _ => StorageClass::Other,
            },
            collation: value.collation,
            length: value.length,
        }
    }
    pair.present.then(|| (column(pair.child), column(pair.parent)))
}

fn validate_foreign_key_column_types(
    reader: Pin<&mut ffi::ForeignKeyColumnReader>,
    child_count: usize,
    parent_count: usize,
    max_columns: usize,
    same_table: bool,
) -> ffi::ForeignKeyColumnDiagnostic {
    foreign_key_column_diagnostic(crate::foreign_key::validate_columns(
        &mut ForeignKeyColumns(reader), child_count, parent_count, max_columns, same_table,
    ))
}

fn foreign_key_column_diagnostic(
    result: Result<(), crate::foreign_key::ColumnError>,
) -> ffi::ForeignKeyColumnDiagnostic {
    use crate::foreign_key::ColumnError;
    use ffi::ForeignKeyColumnDiagnostic as Wire;
    match result {
        Ok(()) => Wire::Valid,
        Err(ColumnError::Arity) => Wire::Arity,
        Err(ColumnError::TooManyColumns) => Wire::TooManyColumns,
        Err(ColumnError::MissingColumn) => Wire::MissingColumn,
        Err(ColumnError::Incompatible) => Wire::Incompatible,
        Err(ColumnError::ShortChildColumn) => Wire::ShortChildColumn,
    }
}

struct ReplacementColumns<'a>(Pin<&'a mut ffi::ReplacementColumnReader>);

impl crate::foreign_key::ColumnCatalog for ReplacementColumns<'_> {
    fn same_name(&self, slot: usize) -> bool {
        ffi::replacement_columns_share_name(&self.0, slot)
    }

    fn column_pair(&mut self, slot: usize) -> Option<(crate::foreign_key::StorageColumn, crate::foreign_key::StorageColumn)> {
        foreign_key_storage_pair(ffi::read_replacement_column_pair(self.0.as_mut(), slot))
    }
}

impl crate::foreign_key::ReplacementColumnCatalog for ReplacementColumns<'_> {
    type Error = i32;

    fn load_child(&mut self, foreign_key: usize) -> Result<Option<crate::foreign_key::StoredColumnLayout>, i32> {
        let layout = ffi::load_replacement_child(self.0.as_mut(), foreign_key);
        service_result(layout.code)?;
        Ok(layout.present.then_some(crate::foreign_key::StoredColumnLayout {
            child_count: layout.child_count, parent_count: layout.parent_count, same_table: layout.same_table,
        }))
    }

    fn has_stored_child_column(&self, slot: usize) -> bool {
        ffi::replacement_has_child_column(&self.0, slot)
    }

    fn has_stored_parent_name(&self, slot: usize) -> bool {
        ffi::replacement_has_parent_name(&self.0, slot)
    }
}

fn check_mock_replacement_columns(
    reader: Pin<&mut ffi::ReplacementColumnReader>, foreign_keys: usize, max_columns: usize,
) -> ffi::ReplacementColumnResult {
    use crate::foreign_key::{check_replacement_columns, ReplacementColumnError as Error};
    use ffi::ReplacementColumnStatus as Status;
    let (status, code, column) = match check_replacement_columns(
        &mut ReplacementColumns(reader), foreign_keys, max_columns,
    ) {
        Ok(()) => (Status::Valid, 0, Ok(())),
        Err(Error::Service(code)) => (Status::ServiceError, code, Ok(())),
        Err(Error::MissingChild) => (Status::MissingChild, 0, Ok(())),
        Err(Error::InvalidCatalog) => (Status::InvalidCatalog, 0, Ok(())),
        Err(Error::Columns(error)) => (Status::ColumnError, 0, Err(error)),
    };
    ffi::ReplacementColumnResult { code, status, column: foreign_key_column_diagnostic(column) }
}

struct ForeignKeyCatalog<'a>(Pin<&'a mut ffi::StoredForeignKeyCatalog>);

impl crate::foreign_key::CatalogAdmission for ForeignKeyCatalog<'_> {
    type Error = i32;

    fn name_exists(&mut self) -> Result<bool, i32> {
        let result = ffi::lookup_foreign_key_catalog_name(self.0.as_mut());
        service_result(result.code).map(|()| result.exists)
    }

    fn bind_reference(&mut self, reference: crate::foreign_key::CatalogReference) -> Result<(), i32> {
        use crate::foreign_key::CatalogReference;
        use ffi::ForeignKeyCatalogReference as Wire;
        let wire = match reference {
            CatalogReference::Copy => Wire::Copy,
            CatalogReference::Primary => Wire::Primary,
            CatalogReference::Index => Wire::Index,
            CatalogReference::Invalid => Wire::Invalid,
        };
        service_result(ffi::bind_foreign_key_catalog_reference(self.0.as_mut(), wire))
    }

    fn lookup_parent(
        &mut self,
        lookup: crate::foreign_key::CatalogParentLookup,
    ) -> Result<Option<crate::foreign_key::CatalogParent>, i32> {
        use crate::foreign_key::{CatalogParent, CatalogParentLookup};
        use ffi::ForeignKeyCatalogLookup as Wire;
        let lookup = match lookup {
            CatalogParentLookup::SelfReference => Wire::SelfReference,
            CatalogParentLookup::StoredId => Wire::StoredId,
            CatalogParentLookup::EffectiveName => Wire::EffectiveName,
        };
        let parent = ffi::lookup_foreign_key_catalog_parent(self.0.as_mut(), lookup);
        service_result(parent.code).map(|()| {
            parent.present.then_some(CatalogParent {
                temporary: parent.temporary,
                has_session: parent.has_session,
                recycled: parent.recycled,
                same_table_id: parent.same_table_id,
            })
        })
    }
}

fn admit_foreign_key_catalog(
    catalog: Pin<&mut ffi::StoredForeignKeyCatalog>,
    request: &ffi::ForeignKeyCatalogRequest,
) -> ffi::ForeignKeyCatalogResult {
    use crate::foreign_key::{CatalogAdmissionError, CatalogOperation, CatalogReference, CatalogRequest, CatalogTarget};
    use ffi::ForeignKeyCatalogOperation as Operation;
    use ffi::ForeignKeyCatalogReference as Reference;
    use ffi::ForeignKeyCatalogStatus as Status;

    let operation = match request.operation {
        Operation::Create => CatalogOperation::Create,
        Operation::AlterAdd => CatalogOperation::AlterAdd,
        Operation::AlterState => CatalogOperation::AlterState,
        _ => return ffi::ForeignKeyCatalogResult { code: 0, status: Status::Unexpected },
    };
    let reference = match request.reference {
        Reference::Primary => CatalogReference::Primary,
        Reference::Index => CatalogReference::Index,
        _ => CatalogReference::Invalid,
    };
    let request = CatalogRequest {
        operation,
        reference,
        self_reference: request.self_reference,
        mock: request.mock,
        empty_name: request.empty_name,
        inner: request.inner,
        child_has_session: request.child_has_session,
    };
    let (code, status) = match crate::foreign_key::admit_catalog_foreign_key(&mut ForeignKeyCatalog(catalog), request) {
        Ok(CatalogTarget::Parent) => (0, Status::Parent),
        Ok(CatalogTarget::TrackParent) => (0, Status::TrackParent),
        Ok(CatalogTarget::Mock) => (0, Status::Mock),
        Ok(CatalogTarget::ModifyState) => (0, Status::ModifyState),
        Err(CatalogAdmissionError::Service(code)) => (code, Status::ServiceError),
        Err(CatalogAdmissionError::Unexpected) => (0, Status::Unexpected),
        Err(CatalogAdmissionError::DuplicateName) => (0, Status::DuplicateName),
        Err(CatalogAdmissionError::MissingParent) => (0, Status::MissingParent),
        Err(CatalogAdmissionError::HiddenParent) => (0, Status::HiddenParent),
        Err(CatalogAdmissionError::RecycledParent) => (0, Status::RecycledParent),
    };
    ffi::ForeignKeyCatalogResult { code, status }
}

impl crate::foreign_key::DropCatalog for ffi::ForeignKeyDropReader {
    fn key(&self, slot: usize) -> crate::foreign_key::DropKey<'_> {
        let key = ffi::read_foreign_key_drop_entry(self, slot);
        crate::foreign_key::DropKey {
            name: key.name,
            child: key.child,
            column_count: key.column_count,
            mock: key.mock,
        }
    }

    fn child_column(&self, key: usize, slot: usize) -> u64 {
        ffi::read_foreign_key_drop_child_column(self, key, slot)
    }

    fn drop_action(&self, slot: usize) -> Option<&[u8]> {
        let action = ffi::read_foreign_key_drop_action(self, slot);
        action.valid.then_some(action.name)
    }

    fn names_equal(&self, left: &[u8], right: &[u8]) -> bool {
        ffi::catalog_constraint_names_equal(left, right)
    }
}

fn select_foreign_key_to_drop(
    reader: &ffi::ForeignKeyDropReader,
    table: u64,
    requested: &[u8],
    key_count: usize,
) -> ffi::ForeignKeyDropSelection {
    let (slot, mock) =
        crate::foreign_key::select_drop_key(reader, table, requested, key_count).unwrap_or((usize::MAX, false));
    ffi::ForeignKeyDropSelection { slot, mock }
}

fn admit_foreign_key_column_drop(
    reader: &ffi::ForeignKeyDropReader,
    table: u64,
    column_count: usize,
    key_count: usize,
    action_count: usize,
) -> ffi::ForeignKeyDropColumnResult {
    use crate::foreign_key::DropColumnError;
    use ffi::ForeignKeyDropColumnStatus as Status;
    let columns = (0..column_count).map(|slot| ffi::read_foreign_key_dropped_column(reader, slot));
    let (status, column) = match crate::foreign_key::admit_drop_columns(reader, table, columns, key_count, action_count) {
        Ok(()) => (Status::Allowed, 0),
        Err(DropColumnError::InvalidAction) => (Status::InvalidAction, 0),
        Err(DropColumnError::RetainedForeignKey(column)) => (Status::RetainedForeignKey, column),
    };
    ffi::ForeignKeyDropColumnResult { status, column }
}

impl From<crate::foreign_key::ProjectionSide> for ffi::ForeignKeyProjectionSide {
    fn from(side: crate::foreign_key::ProjectionSide) -> Self {
        use crate::foreign_key::ProjectionSide;
        match side {
            ProjectionSide::Child => Self::Child,
            ProjectionSide::Parent => Self::Parent,
        }
    }
}

struct ForeignKeyProjection<'a>(Pin<&'a mut ffi::ForeignKeyProjectionCatalog>);

impl crate::foreign_key::ColumnProjection for ForeignKeyProjection<'_> {
    type Error = i32;

    fn column_id(&self, side: crate::foreign_key::ProjectionSide, slot: usize) -> Option<u64> {
        let column = ffi::read_foreign_key_projection_column(&self.0, side.into(), slot);
        column.present.then_some(column.id)
    }

    fn append_column_id(&mut self, side: crate::foreign_key::ProjectionSide, id: u64) -> Result<(), i32> {
        service_result(ffi::append_foreign_key_projection_column(self.0.as_mut(), side.into(), id))
    }
}

fn project_foreign_key_columns(
    catalog: Pin<&mut ffi::ForeignKeyProjectionCatalog>,
    child_count: usize,
    parent_count: usize,
    mock: bool,
    first: ffi::ForeignKeyProjectionSide,
) -> ffi::ForeignKeyProjectionResult {
    use crate::foreign_key::{ProjectionError, ProjectionSide};
    let first = match first {
        ffi::ForeignKeyProjectionSide::Parent => ProjectionSide::Parent,
        _ => ProjectionSide::Child,
    };
    let (code, missing) = match crate::foreign_key::project_columns(
        &mut ForeignKeyProjection(catalog), child_count, (!mock).then_some(parent_count), first,
    ) {
        Ok(()) => (0, false),
        Err(ProjectionError::MissingColumn) => (0, true),
        Err(ProjectionError::Catalog(code)) => (code, false),
    };
    ffi::ForeignKeyProjectionResult { code, missing }
}

struct ForeignKeyNames<'a>(Pin<&'a mut ffi::ForeignKeyNameCatalog>);

impl crate::foreign_key::NameCatalog for ForeignKeyNames<'_> {
    type Error = i32;

    fn timestamp(&mut self) -> i64 {
        ffi::foreign_key_name_timestamp()
    }

    fn publish_and_reserve(
        &mut self,
        candidate: &[u8],
        reservation: crate::foreign_key::NameReservation,
    ) -> Result<bool, i32> {
        use crate::foreign_key::NameReservation;
        let reservation = match reservation {
            NameReservation::Published => ffi::ForeignKeyNameReservation::Published,
            NameReservation::Previous => ffi::ForeignKeyNameReservation::Previous,
        };
        let result = ffi::publish_and_reserve_foreign_key_name(self.0.as_mut(), candidate, reservation);
        service_result(result.code).map(|()| result.occupied)
    }
}

fn bind_foreign_key_name(
    catalog: Pin<&mut ffi::ForeignKeyNameCatalog>,
    has_name: bool,
    name: &[u8],
    table: &[u8],
    stem_limit: usize,
) -> ffi::ForeignKeyNameResult {
    use crate::foreign_key::NameBindingError;
    use ffi::ForeignKeyNameDiagnostic as Diagnostic;
    let (code, diagnostic) = match crate::foreign_key::bind_name(
        &mut ForeignKeyNames(catalog), has_name.then_some(name), table, stem_limit,
    ) {
        Ok(()) => (0, Diagnostic::Bound),
        Err(NameBindingError::Empty) => (0, Diagnostic::Empty),
        Err(NameBindingError::Duplicate) => (0, Diagnostic::Duplicate),
        Err(NameBindingError::Catalog(code)) => (code, Diagnostic::Bound),
    };
    ffi::ForeignKeyNameResult { code, diagnostic }
}

struct ForeignKeyParents<'a>(Pin<&'a mut ffi::ForeignKeyBindingCatalog>);

impl crate::foreign_key::ParentCatalog for ForeignKeyParents<'_> {
    type Error = i32;

    fn bind_self_parent(&mut self) -> Result<(), i32> {
        service_result(ffi::bind_self_foreign_key_parent(self.0.as_mut()))
    }

    fn lookup_named_parent(&mut self) -> Result<(), crate::foreign_key::ParentLookupError<i32>> {
        use crate::foreign_key::ParentLookupError;
        let result = ffi::lookup_foreign_key_parent(self.0.as_mut());
        service_result(result.code).map_err(|code| {
            if result.missing {
                ParentLookupError::Missing(code)
            } else {
                ParentLookupError::Catalog(code)
            }
        })
    }

    fn foreign_key_checks(&self) -> bool {
        ffi::read_foreign_key_checks(&self.0)
    }

    fn mark_mock_parent(&mut self) {
        ffi::mark_foreign_key_mock_parent(self.0.as_mut());
    }

    fn child_is_user_table(&self) -> bool {
        ffi::foreign_key_child_is_user_table(&self.0)
    }

    fn parent_is_user_table(&self) -> bool {
        ffi::foreign_key_parent_is_user_table(&self.0)
    }

    fn track_mock_parent(&mut self) -> Result<(), i32> {
        service_result(ffi::track_foreign_key_mock_parent(self.0.as_mut()))
    }

    fn validate_column_types(&mut self) -> Result<(), i32> {
        service_result(ffi::validate_bound_foreign_key_types(&self.0))
    }

    fn bind_parent_index(&mut self) -> Result<bool, i32> {
        let result = ffi::select_bound_foreign_key_index(self.0.as_mut());
        service_result(result.code).map(|()| result.matched)
    }

    fn track_named_parent(&mut self) -> Result<(), i32> {
        service_result(ffi::track_foreign_key_named_parent(self.0.as_mut()))
    }

    fn validate_referential_action(&self) -> Result<(), i32> {
        service_result(ffi::validate_bound_foreign_key_actions(&self.0))
    }
}

fn bind_foreign_key_parent(
    catalog: Pin<&mut ffi::ForeignKeyBindingCatalog>,
    same_database: bool,
    same_table_name: bool,
    mock: bool,
) -> ffi::ForeignKeyParentResult {
    use crate::foreign_key::{self, ParentBindingError};
    use ffi::ForeignKeyParentDiagnostic as Diagnostic;
    let (code, diagnostic) = match foreign_key::bind_parent(
        &mut ForeignKeyParents(catalog), same_database, same_table_name, mock,
    ) {
        Ok(()) => (0, Diagnostic::Bound),
        Err(ParentBindingError::Catalog(code)) => (code, Diagnostic::Bound),
        Err(ParentBindingError::CrossDatabaseMock) => (0, Diagnostic::CrossDatabaseMock),
        Err(ParentBindingError::CannotAdd) => (0, Diagnostic::CannotAdd),
    };
    ffi::ForeignKeyParentResult { code, diagnostic }
}

struct ForeignKeyIndexes<'a>(Pin<&'a mut ffi::ForeignKeyIndexCatalog>);

fn foreign_key_index_facts(fact: ffi::ForeignKeyIndexFacts) -> crate::foreign_key::ReferenceIndex {
    crate::foreign_key::ReferenceIndex {
        id: fact.has_id.then_some(fact.id),
        unique: fact.unique,
        column_count: fact.column_count,
    }
}

impl crate::foreign_key::IndexCatalog for ForeignKeyIndexes<'_> {
    type Error = i32;

    fn primary(&mut self) -> Result<crate::foreign_key::ReferenceIndex, i32> {
        let fact = ffi::read_foreign_key_primary_key(self.0.as_mut());
        service_result(fact.code).map(|()| foreign_key_index_facts(fact))
    }

    fn index_count(&mut self) -> Result<usize, i32> {
        let result = ffi::count_foreign_key_indexes(self.0.as_mut());
        service_result(result.code).map(|()| result.count)
    }

    fn index(&mut self, slot: usize, unique_only: bool) -> Result<Option<crate::foreign_key::ReferenceIndex>, i32> {
        let fact = ffi::read_foreign_key_index(self.0.as_mut(), slot, unique_only);
        service_result(fact.code).map(|()| fact.present.then(|| foreign_key_index_facts(fact)))
    }

    fn column(&self, slot: usize) -> &[u8] {
        ffi::foreign_key_index_column(&self.0, slot)
    }
}

fn bind_foreign_key_reference_index(
    catalog: Pin<&mut ffi::ForeignKeyIndexCatalog>,
    mode: ffi::ForeignKeyIndexBinding,
    referenced: &[ffi::IndexColumnName<'_>],
) -> ffi::ForeignKeyReferencePlan {
    use crate::foreign_key::{self, IndexBinding, Reference};
    use ffi::{ForeignKeyIndexBinding as Wire, ForeignKeyReferenceKind as Kind};

    let mode = match mode {
        Wire::Resolver => IndexBinding::Resolver,
        Wire::SelfUnique => IndexBinding::SelfUnique,
        Wire::SelfPrefix => IndexBinding::SelfPrefix,
        _ => return ffi::ForeignKeyReferencePlan {
            code: ERR_UNEXPECTED, kind: Kind::Missing, has_id: false, id: 0,
        },
    };
    let referenced: Vec<_> = referenced.iter().map(|name| name.text).collect();
    let (code, kind, id) = match foreign_key::bind_reference_index(
        &mut ForeignKeyIndexes(catalog), mode, &referenced, ffi::foreign_key_column_names_equal,
    ) {
        Ok(Some(Reference::Primary)) => (0, Kind::Primary, None),
        Ok(Some(Reference::Unique(id))) => (0, Kind::Unique, id),
        Ok(Some(Reference::Prefix(id))) => (0, Kind::Prefix, id),
        Ok(None) => (0, Kind::Missing, None),
        Err(code) => (code, Kind::Missing, None),
    };
    ffi::ForeignKeyReferencePlan { code, kind, has_id: id.is_some(), id: id.unwrap_or(0) }
}

fn foreign_key_columns_match_key(
    referenced: &[ffi::IndexColumnName<'_>],
    columns: &[ffi::IndexColumnName<'_>],
) -> bool {
    if referenced.len() != columns.len() {
        return false;
    }
    let referenced: Vec<_> = referenced.iter().map(|name| name.text).collect();
    crate::foreign_key::matches_prefix(
        &referenced, columns.iter().map(|name| name.text), ffi::foreign_key_column_names_equal,
    )
}

fn validate_self_foreign_key_columns(
    child: &[ffi::IndexColumnName<'_>],
    parent: &[ffi::IndexColumnName<'_>],
) -> ffi::SelfForeignKeyDiagnostic {
    use crate::foreign_key::{self, SelfReferenceError};
    use ffi::SelfForeignKeyDiagnostic as Wire;
    let child: Vec<_> = child.iter().map(|column| column.text).collect();
    let parent: Vec<_> = parent.iter().map(|column| column.text).collect();
    match foreign_key::validate_self_reference(&child, &parent) {
        Ok(()) => Wire::Valid,
        Err(SelfReferenceError::Empty) => Wire::Empty,
        Err(SelfReferenceError::Overlap) => Wire::Overlap,
    }
}

struct ForeignKeyActions<'a>(&'a ffi::ForeignKeyActionCatalog);

impl crate::foreign_key::ActionCatalog for ForeignKeyActions<'_> {
    type Error = i32;

    fn child_column(&self, slot: usize) -> Option<crate::foreign_key::ActionColumn> {
        let facts = ffi::read_foreign_key_action_column(self.0, slot);
        facts.present.then_some(crate::foreign_key::ActionColumn {
            id: facts.id,
            generated: facts.generated,
            nullable: facts.nullable,
        })
    }

    fn stored_generated_base(&self, column: u64) -> Result<bool, i32> {
        let facts = ffi::read_foreign_key_generated_base(self.0, column);
        service_result(facts.code).map(|()| facts.matched)
    }
}

fn validate_foreign_key_set_null(
    catalog: &ffi::ForeignKeyActionCatalog,
    child_count: usize,
    on_delete: bool,
    on_update: bool,
) -> ffi::ForeignKeySetNullResult {
    use crate::foreign_key::{self, SetNullError};
    use ffi::ForeignKeySetNullDiagnostic as Wire;
    let (diagnostic, code, slot) = match foreign_key::validate_set_null(
        &ForeignKeyActions(catalog), child_count, on_delete, on_update,
    ) {
        Ok(()) => (Wire::Valid, 0, 0),
        Err(SetNullError::MissingColumn) => (Wire::MissingColumn, 0, 0),
        Err(SetNullError::GeneratedColumn) => (Wire::GeneratedColumn, 0, 0),
        Err(SetNullError::NotNullable(slot)) => (Wire::NotNullable, 0, slot),
        Err(SetNullError::StoredGeneratedBase) => (Wire::StoredGeneratedBase, 0, 0),
        Err(SetNullError::Catalog(code)) => (Wire::CatalogError, code, 0),
    };
    ffi::ForeignKeySetNullResult { diagnostic, code, slot }
}

fn find_duplicate_auxiliary_index_name(names: &[ffi::IndexColumnName<'_>]) -> usize {
    crate::index_name::first_duplicate(names.iter().map(|name| name.text),
        ffi::creation_column_name_hash, ffi::creation_column_names_equal).unwrap_or(names.len())
}

fn index_prefix_column(
    length: i32,
    column_length: i32,
    string_class: bool,
    text_class: bool,
    generated: bool,
) -> ffi::IndexKeyDiagnostic {
    crate::index_key::check_prefix(length, column_length, string_class, text_class, generated)
        .err().map_or(ffi::IndexKeyDiagnostic::Allowed, Into::into)
}

struct CreationIndexKeyWire<'a>(Pin<&'a mut ffi::CreationIndexKeyWriter>);

impl crate::index_key::InlineKeyWriter for CreationIndexKeyWire<'_> {
    type Error = i32;

    fn begin(&mut self, slot: usize) -> Result<bool, i32> {
        let started = ffi::begin_creation_index_key(self.0.as_mut(), slot);
        service_result(started.code)?;
        Ok(started.multivalue)
    }

    fn bind(&mut self, slot: usize, source: crate::index_key::InlineKeySource, prefix: i32) -> Result<(), i32> {
        use crate::index_key::InlineKeySource;
        use ffi::InlineKeySource as Wire;
        let source = match source {
            InlineKeySource::Named => Wire::Named,
            InlineKeySource::Generated => Wire::Generated,
            InlineKeySource::Multivalue => Wire::Multivalue,
        };
        service_result(ffi::bind_creation_index_key(self.0.as_mut(), slot, source, prefix))
    }

    fn check_vector(&mut self) -> Result<(), i32> {
        service_result(ffi::check_creation_vector_key(self.0.as_mut()))
    }

    fn column(&self) -> Result<crate::index_key::InlineKeyColumn, i32> {
        let column = ffi::read_creation_index_key_column(&self.0);
        service_result(column.code)?;
        Ok(crate::index_key::InlineKeyColumn {
            length: column.length, prefix: column.prefix, collection: column.collection,
            forbid_lob: column.forbid_lob, hidden: column.hidden, measure_width: column.measure_width,
        })
    }

    fn check_domain(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::check_creation_index_key_domain(self.0.as_mut(), slot))
    }

    fn byte_length(&self) -> Result<i64, i32> {
        let length = ffi::measure_creation_index_key(&self.0);
        service_result(length.code)?;
        Ok(length.bytes)
    }

    fn append(&mut self, first: bool) -> Result<(), i32> {
        service_result(ffi::append_creation_index_key(self.0.as_mut(), first))
    }
}

fn build_creation_index_keys(
    writer: Pin<&mut ffi::CreationIndexKeyWriter>, columns: &[ffi::IndexColumnInput<'_>],
    form: ffi::IndexForm, limit: i64, invalid_form: i32,
) -> ffi::InlineKeyBuildResult {
    use crate::index_key::{build_inline_keys, InlineKeyError, InlineKeyPart};

    let mut result = ffi::InlineKeyBuildResult {
        code: 0, diagnostic: ffi::IndexKeyDiagnostic::Allowed, zero_prefix: false, functional: false,
    };
    if let Some(flavor) = index_flavor(form).filter(|flavor| {
        !matches!(flavor, IndexFlavor::Multivalue | IndexFlavor::UniqueMultivalue)
    }) {
        let parts = columns.iter().map(|column| InlineKeyPart {
            functional: column.functional, prefix: column.prefix, zero_prefix: column.zero_prefix,
        });
        match build_inline_keys(&mut CreationIndexKeyWire(writer), flavor, limit, parts) {
            Ok(functional) => result.functional = functional,
            Err(InlineKeyError::Engine(code)) => result.code = code,
            Err(InlineKeyError::Key(error)) => result.diagnostic = error.into(),
            Err(InlineKeyError::ZeroPrefix) => result.zero_prefix = true,
        }
    } else {
        result.code = invalid_form;
    }
    result
}

struct CreationIndexPreparationWire<'a>(Pin<&'a mut ffi::CreationIndexPreparation>);

impl crate::index_definition::InlineIndexPreparation for CreationIndexPreparationWire<'_> {
    type Error = i32;

    fn resolve_name(&mut self) -> Result<(), i32> {
        service_result(ffi::resolve_inline_index_name(self.0.as_mut()))
    }

    fn apply_options(&mut self) -> Result<(), i32> {
        service_result(ffi::apply_inline_index_options(self.0.as_mut()))
    }

    fn generate_argument(&mut self) -> Result<bool, i32> {
        let argument = ffi::generate_inline_index_argument(self.0.as_mut());
        service_result(argument.code)?;
        Ok(argument.value)
    }

    fn apply_index_method(&mut self) {
        ffi::apply_inline_index_method(self.0.as_mut());
    }
}

fn prepare_creation_inline_index(
    writer: Pin<&mut ffi::CreationIndexPreparation>, declared: bool, local_partition: bool,
) -> ffi::InlineIndexPreparationResult {
    use crate::index_definition::{prepare_inline_index, InlineIndexPreparationError};
    let (code, local_partition) = match prepare_inline_index(
        &mut CreationIndexPreparationWire(writer), declared, local_partition,
    ) {
        Ok(()) => (0, false),
        Err(InlineIndexPreparationError::Engine(code)) => (code, false),
        Err(InlineIndexPreparationError::LocalPartition) => (0, true),
    };
    ffi::InlineIndexPreparationResult { code, local_partition }
}

struct CreationIndexMaterializationWire<'a>(Pin<&'a mut ffi::CreationIndexMaterialization>);

impl crate::index_definition::InlineIndexMaterialization for CreationIndexMaterializationWire<'_> {
    type Error = i32;

    fn apply(&mut self, step: crate::index_definition::InlineIndexStep) -> Result<(), i32> {
        use crate::index_definition::InlineIndexStep::*;
        use ffi::InlineIndexStep as Wire;
        let step = match step {
            AssignArgument => Wire::AssignArgument,
            ApplyPartition => Wire::ApplyPartition,
            RaiseLobThreshold => Wire::RaiseLobThreshold,
            AppendVector => Wire::AppendVector,
            RememberVectorColumn => Wire::RememberVectorColumn,
            AppendFulltext => Wire::AppendFulltext,
            AppendMultivalue => Wire::AppendMultivalue,
            AppendPartitionResult => Wire::AppendPartitionResult,
            AppendArgument => Wire::AppendArgument,
        };
        service_result(ffi::apply_inline_index_step(self.0.as_mut(), step))
    }

    fn storage(&self) -> crate::index_definition::InlineIndexStorage {
        use crate::index_definition::InlineIndexStorage;
        use ffi::InlineIndexStorage as Wire;
        match ffi::read_inline_index_storage(&self.0) {
            Wire::Vector => InlineIndexStorage::Vector,
            Wire::Fulltext => InlineIndexStorage::Fulltext,
            Wire::Multivalue => InlineIndexStorage::Multivalue,
            _ => InlineIndexStorage::Ordinary,
        }
    }

    fn prepare_vector(&mut self) -> Result<bool, i32> {
        let argument = ffi::prepare_inline_vector_argument(self.0.as_mut());
        service_result(argument.code)?;
        Ok(argument.value)
    }
}

fn materialize_creation_inline_index(
    writer: Pin<&mut ffi::CreationIndexMaterialization>, partitioned: bool,
) -> i32 {
    crate::index_definition::materialize_inline_index(&mut CreationIndexMaterializationWire(writer), partitioned)
        .err().unwrap_or(0)
}

fn inline_index_width(input: ffi::InlineIndexWidth) -> ffi::InlineIndexWidthResult {
    use crate::index_key::{inline_width, InlineWidth};

    let width = InlineWidth {
        total: input.total,
        limit: input.limit,
        bytes: input.bytes,
        column_length: input.column_length,
        prefix: input.prefix,
        flavor: if input.declared { index_flavor(input.form) } else { None },
    };
    match inline_width(width) {
        Ok(total) => ffi::InlineIndexWidthResult { total, diagnostic: ffi::IndexKeyDiagnostic::Allowed },
        Err(error) => ffi::InlineIndexWidthResult { total: input.total, diagnostic: error.into() },
    }
}

impl crate::index_key::KeyCatalog for ffi::IndexKeyCatalog {
    type Error = i32;

    fn member(&self, slot: usize) -> Option<crate::index_key::KeyMember> {
        let facts = ffi::read_index_key_member(self, slot);
        facts.available.then_some(crate::index_key::KeyMember {
            id_matches: facts.id_matches,
            prefix: facts.prefix,
            functional: facts.functional,
            text: facts.text,
            forbid_lob: facts.forbid_lob,
            fulltext: facts.fulltext,
            blob: facts.blob,
            extension: facts.extension,
            json: facts.json,
            array_component: facts.array_component,
            string: facts.string,
            string_lob: facts.string_lob,
            vector: facts.vector,
        })
    }

    fn byte_length(&self, slot: usize) -> Result<i64, i32> {
        let width = ffi::read_index_key_bytes(self, slot);
        service_result(width.code)?;
        Ok(width.bytes)
    }
}

fn validate_index_key_catalog(
    catalog: &ffi::IndexKeyCatalog,
    columns: usize,
    byte_limit: i64,
    fulltext_bytes: i64,
    hybrid_vector: bool,
) -> ffi::IndexKeyResult {
    use crate::index_key::{validate_key, KeyContext, KeyError};

    let context = KeyContext { columns, byte_limit, fulltext_bytes, hybrid_vector };
    let allowed = ffi::IndexKeyDiagnostic::Allowed;
    match validate_key(context, catalog) {
        Ok(()) => ffi::IndexKeyResult { code: 0, slot: 0, diagnostic: allowed },
        Err(KeyError::Service(code)) => ffi::IndexKeyResult { code, slot: 0, diagnostic: allowed },
        Err(KeyError::Member { slot, diagnostic }) =>
            ffi::IndexKeyResult { code: 0, slot, diagnostic: diagnostic.into() },
    }
}

impl From<ParallelHint> for ffi::DdlParallelHint {
    fn from(hint: ParallelHint) -> Self {
        Self { degree: hint.degree, has_explicit: hint.explicit }
    }
}

fn effective_ddl_parallelism(hint: u64, table: u64, session: &ffi::ObSQLSessionInfo) -> ffi::DdlParallelismDegree {
    let resolved = ddl_parallelism::effective_degree(hint, table, || {
        let forced = ffi::forced_ddl_parallelism(session);
        service_result(forced.code).map(|()| forced.degree)
    }, || {
        let enabled = ffi::ddl_parallelism_enabled(session);
        service_result(enabled.code).map(|()| enabled.enabled)
    });
    match resolved {
        Ok(degree) => ffi::DdlParallelismDegree { code: 0, degree },
        Err(code) => ffi::DdlParallelismDegree { code, degree: 1 },
    }
}

fn encode_index_options(options: crate::index_options::IndexOptions<'_>) -> ffi::BoundIndexOptions<'_> {
    use crate::index_options::IndexOption;
    use ffi::IndexOptionKind as Kind;
    ffi::BoundIndexOptions {
        present: options.present,
        has_vector_parameters: options.has_vector_parameters,
        entries: options.entries.into_iter().map(|entry| {
            let mut bound = ffi::BoundIndexOption {
                kind: Kind::Scalar,
                scalar: encode_scalar_table_option(Ok(None)),
                flag: false,
                text: &[],
                names: Vec::new(),
                properties: Vec::new(),
                parameters: Vec::new(),
                spelling_start: 0,
                spelling_end: 0,
            };
            bound.kind = match entry {
                IndexOption::Scalar(scalar) => {
                    bound.scalar = encode_scalar_table_option(scalar);
                    Kind::Scalar
                }
                IndexOption::ValidateTarget => Kind::ValidateTarget,
                IndexOption::Storing(names) => {
                    bound.names = names.into_iter().map(|text| ffi::IndexColumnName { text }).collect();
                    Kind::Storing
                }
                IndexOption::ParserName(name) => {
                    bound.text = name;
                    Kind::ParserName
                }
                IndexOption::ParserProperties(properties) => {
                    bound.properties = properties;
                    Kind::ParserProperties
                }
                IndexOption::Vector { parameters, spelling } => {
                    bound.parameters = parameters;
                    bound.spelling_start = spelling.start;
                    bound.spelling_end = spelling.end;
                    Kind::Vector
                }
                IndexOption::Visibility { visible } => {
                    bound.flag = visible;
                    Kind::Visibility
                }
                IndexOption::HashMethod => Kind::HashMethod,
            };
            bound
        }).collect(),
    }
}

fn index_column_input<'a>(column: &IndexColumnSyntax<'a>) -> ffi::IndexColumnInput<'a> {
    let prefix = column.prefix.unwrap_or_default() as i32;
    ffi::IndexColumnInput {
        expression: column.expression,
        name: column.plain_name.unwrap_or_default(),
        prefix,
        zero_prefix: column.prefix.is_some() && prefix == 0,
        functional: column.plain_name.is_none(),
        explicit_direction: column.explicit_direction,
    }
}

struct IndexDefinitionCapability<'a, 'syntax> {
    ctx: Pin<&'a mut ffi::IndexDefinitionAdapter>,
    syntax: &'a CreateIndexSyntax<'syntax>,
}

impl crate::index_key::StandaloneKeyWriter for IndexDefinitionCapability<'_, '_> {
    type Error = i32;

    fn begin(&mut self, part: &IndexColumnSyntax<'_>) -> Result<crate::index_key::StandaloneKeyStart, i32> {
        let start = ffi::begin_standalone_index_key(self.ctx.as_mut(), &index_column_input(part));
        service_result(start.code)?;
        Ok(crate::index_key::StandaloneKeyStart {
            flavor: index_flavor(start.form).expect("standalone key capability validates form"),
            multivalue_expression: start.multivalue_expression,
            collection: start.collection,
        })
    }

    fn set_multivalue_storage(&mut self) {
        ffi::set_standalone_multivalue_storage(self.ctx.as_mut());
    }

    fn validate_vector_type(&mut self) -> Result<(), i32> {
        service_result(ffi::validate_standalone_vector_type(&self.ctx))
    }

    fn check_catalog(&mut self) -> Result<(), i32> {
        service_result(ffi::check_standalone_index_key_catalog(&self.ctx))
    }

    fn multivalue_enabled(&self) -> bool {
        ffi::standalone_multivalue_enabled()
    }

    fn check_domain(
        &mut self,
        part: &IndexColumnSyntax<'_>,
        declared: IndexFlavor,
        domain: crate::index_key::StandaloneKeyDomain,
    ) -> Result<(), i32> {
        use crate::index_key::StandaloneKeyDomain;
        use ffi::StandaloneIndexKeyDomain as Domain;
        let (domain, has_vector_parameters, count, has_prefix) = match domain {
            StandaloneKeyDomain::Fulltext => (Domain::Fulltext, false, 0, false),
            StandaloneKeyDomain::Vector { has_parameters } => (Domain::Vector, has_parameters, 0, false),
            StandaloneKeyDomain::Spatial { count, has_prefix } => (Domain::Spatial, false, count, has_prefix),
        };
        service_result(ffi::check_standalone_index_key_domain(
            self.ctx.as_mut(),
            &index_column_input(part),
            ffi::StandaloneIndexDomainCheck {
                declared: declared.into(), domain, has_vector_parameters, count, has_prefix,
            },
        ))
    }

    fn append(&mut self, prefix: i32) -> Result<(), i32> {
        service_result(ffi::append_standalone_index_key(self.ctx.as_mut(), prefix))
    }

    fn finish_vector(&mut self) -> Result<(), i32> {
        service_result(ffi::finish_standalone_vector_key(self.ctx.as_mut()))
    }

    fn diagnose(&self, diagnostic: crate::index_key::StandaloneKeyDiagnostic) -> i32 {
        use crate::index_key::StandaloneKeyDiagnostic;
        use ffi::StandaloneIndexKeyDiagnostic as Diagnostic;
        let diagnostic = match diagnostic {
            StandaloneKeyDiagnostic::Collection => Diagnostic::Collection,
            StandaloneKeyDiagnostic::ZeroPrefix => Diagnostic::ZeroPrefix,
            StandaloneKeyDiagnostic::MultivalueDisabled => Diagnostic::MultivalueDisabled,
            StandaloneKeyDiagnostic::FunctionalVector => Diagnostic::FunctionalVector,
        };
        ffi::report_standalone_index_key_error(&self.ctx, diagnostic)
    }
}

impl IndexDefinitionService for IndexDefinitionCapability<'_, '_> {
    type Error = i32;

    fn target(&mut self) -> Result<IndexTable, Self::Error> {
        let target = ffi::load_index_table(
            self.ctx.as_mut(),
            table_name_input(&self.syntax.table),
            index_form(self.syntax.kind),
        );
        service_result(target.code)?;
        Ok(IndexTable {
            database: target.database.into_boxed_slice(),
            table: target.table.into_boxed_slice(),
            partitioned: target.partitioned,
        })
    }

    fn qualifier_matches(&mut self, qualifier: &[u8]) -> Result<bool, Self::Error> {
        let result = ffi::compare_index_qualifier(&self.ctx, qualifier);
        service_result(result.code)?;
        Ok(result.matches)
    }

    fn name(&mut self, name: &[u8]) -> Result<(), Self::Error> {
        service_result(ffi::lower_index_name(self.ctx.as_mut(), name))
    }

    fn columns_and_options(&mut self) -> Result<IndexFlavor, Self::Error> {
        let syntax = self.syntax;
        let declared = index_flavor(index_form(syntax.kind)).expect("CREATE INDEX syntax has an index form");
        let options = encode_index_options(crate::index_options::IndexOptions::bind(syntax.options(), false));
        crate::index_key::build_standalone_keys(self, declared, syntax.columns(), options.has_vector_parameters)?;
        let result = ffi::lower_index_definition_options(
            self.ctx.as_mut(),
            &options,
            syntax.method == IndexMethod::Hash,
        );
        service_result(result.code)?;
        Ok(index_flavor(result.form).expect("index layout capability validates form"))
    }

    fn apply_layout(&mut self, layout: IndexLayout) -> Result<(), Self::Error> {
        service_result(ffi::apply_index_build_layout(
            self.ctx.as_mut(),
            ffi::IndexBuildLayout {
                storage: layout.storage.into(),
                global: layout.global,
                explicit_scope: layout.explicit_placement,
            },
        ))
    }

    fn global_target(&mut self) -> Result<GlobalIndexTarget, Self::Error> {
        let facts = ffi::lookup_global_index_target(self.ctx.as_mut());
        service_result(facts.code)?;
        Ok(GlobalIndexTarget {
            allow_system_ddl: facts.allow_system_ddl,
            is_base_table: facts.is_base_table,
        })
    }

    fn build_global_schema(&mut self) -> Result<(), Self::Error> {
        service_result(ffi::with_global_index_schema(self.ctx.as_mut()))
    }

    fn apply_parallel_hint(&mut self, hint: ParallelHint) -> Result<(), Self::Error> {
        service_result(ffi::apply_index_build_hint(self.ctx.as_mut(), hint.into()))
    }

    fn is_vector(&self) -> bool {
        ffi::index_build_is_vector(&self.ctx)
    }

    fn is_view(&self) -> bool {
        ffi::index_build_is_view(&self.ctx)
    }

    fn finalize(&mut self, step: IndexFinalization<'_>) -> Result<(), Self::Error> {
        use ffi::IndexFinalizationStep as Step;
        let step = match step {
            IndexFinalization::Partition(node) => {
                let partition = bind_optional_partition(Some(node));
                return service_result(ffi::apply_index_build_partition(self.ctx.as_mut(), &partition));
            }
            IndexFinalization::Existence(if_not_exists) => {
                ffi::set_index_build_existence(self.ctx.as_mut(), if_not_exists);
                return Ok(());
            }
            IndexFinalization::InheritBlockSize => Step::InheritBlockSize,
            IndexFinalization::VectorMetadata => Step::VectorMetadata,
            IndexFinalization::VectorEnvironment => Step::VectorEnvironment,
            IndexFinalization::CheckSupport => Step::CheckSupport,
            IndexFinalization::TableDependency => Step::TableDependency,
            IndexFinalization::UdtDependencies => Step::UdtDependencies,
        };
        service_result(ffi::apply_index_finalization(self.ctx.as_mut(), step))
    }
}

fn bind_global_index_schema(mut ctx: Pin<&mut ffi::GlobalIndexSchemaWriter>) -> i32 {
    use ffi::GlobalIndexSchemaWrite as Write;
    index_definition::build_global_index_schema(|step| {
        let wire = match step {
            GlobalIndexSchemaStep::CopyTable => Write::CopyTable,
            GlobalIndexSchemaStep::CopyArgument => Write::CopyArgument,
            GlobalIndexSchemaStep::BindKeys => Write::BindKeys,
            GlobalIndexSchemaStep::BuildColumns => Write::BuildColumns,
            GlobalIndexSchemaStep::PublishSchema => Write::PublishSchema,
        };
        service_result(ffi::write_global_index_schema(ctx.as_mut(), wire))
    })
    .err()
    .unwrap_or(0)
}

impl crate::index_key::OrdinaryKeyWriter for Pin<&mut ffi::OrdinaryIndexKeyWriter> {
    type Error = i32;

    fn begin(&mut self, slot: usize) -> crate::index_key::OrdinaryKey {
        let key = ffi::begin_ordinary_index_key(self.as_mut(), slot);
        crate::index_key::OrdinaryKey {
            prefix: key.prefix, functional: key.functional, column_count: key.column_count,
        }
    }

    fn column_count(&self) -> i64 {
        ffi::ordinary_index_schema_column_count(self)
    }

    fn apply(&mut self, step: crate::index_key::OrdinaryKeyStep) -> Result<(), i32> {
        use crate::index_key::OrdinaryKeyStep::*;
        use ffi::OrdinaryIndexKeyWrite as Write;
        let step = match step {
            Prefix => Write::Prefix,
            Named => Write::Named,
            Expression => Write::Expression,
            Append => Write::Append,
            RememberGenerated => Write::RememberGenerated,
            Publish => Write::Publish,
        };
        service_result(ffi::write_ordinary_index_key(self.as_mut(), step))
    }
}

fn materialize_ordinary_index_keys(mut ctx: Pin<&mut ffi::OrdinaryIndexKeyWriter>, count: usize) -> i32 {
    crate::index_key::materialize_ordinary_keys(&mut ctx, count).err().unwrap_or(0)
}

impl crate::index_key::KeyStorageWriter for Pin<&mut ffi::IndexKeyStorageWriter> {
    type Error = i32;

    fn max_column_id(&self) -> u64 {
        ffi::index_key_max_column_id(self)
    }

    fn spatial_column_ids(&self) -> [u64; 2] {
        let ids = ffi::spatial_index_column_ids(self);
        [ids.cellid, ids.mbr]
    }

    fn remember_spatial_column(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::remember_spatial_index_column(self.as_mut(), slot))
    }

    fn apply(&mut self, step: crate::index_key::KeyStorageStep) -> Result<(), i32> {
        use crate::index_key::KeyStorageStep::*;
        use ffi::IndexKeyStorageWrite as Write;
        let step = match step {
            BuildSpatial => Write::BuildSpatial,
            CheckVector => Write::CheckVector,
            BuildVector => Write::BuildVector,
            BuildFulltext => Write::BuildFulltext,
            BuildMultivalue => Write::BuildMultivalue,
            BuildOrdinary => Write::BuildOrdinary,
        };
        service_result(ffi::write_index_key_storage(self.as_mut(), step))
    }
}

fn materialize_index_key_storage(mut ctx: Pin<&mut ffi::IndexKeyStorageWriter>, facts: ffi::IndexKeyStorageFacts) -> i32 {
    crate::index_key::materialize_key_storage(&mut ctx, crate::index_key::KeyStorageFacts {
        spatial: facts.spatial,
        dense_vector_or_spiv_aux: facts.dense_vector_or_spiv_aux,
        fulltext: facts.fulltext,
        multivalue: facts.multivalue,
    }).err().unwrap_or(0)
}

fn choose_index_column_route(facts: ffi::IndexColumnRouteFacts) -> ffi::IndexColumnRoute {
    use crate::index_columns::{self, Layout, RouteError};
    use ffi::IndexColumnRoute as Route;
    match index_columns::layout(index_columns::RouteFacts {
        check_data_schema: facts.check_data_schema,
        valid_data_schema: facts.valid_data_schema,
        vector: facts.vector,
        text_or_multivalue: facts.text_or_multivalue,
        doc_rowkey: facts.doc_rowkey,
        rowkey_doc: facts.rowkey_doc,
        fulltext_words: facts.fulltext_words,
        multivalue: facts.multivalue,
    }) {
        Ok(Layout::Ordinary) => Route::Ordinary,
        Ok(Layout::Vector) => Route::Vector,
        Ok(Layout::DocRowkey) => Route::DocRowkey,
        Ok(Layout::RowkeyDoc) => Route::RowkeyDoc,
        Ok(Layout::Fulltext) => Route::Fulltext,
        Ok(Layout::Multivalue) => Route::Multivalue,
        Err(RouteError::InvalidDataSchema) => Route::InvalidDataSchema,
        Err(RouteError::InvalidAuxiliary) => Route::InvalidAuxiliary,
    }
}

impl From<crate::index_columns::Role> for ffi::IndexColumnRole {
    fn from(role: crate::index_columns::Role) -> Self {
        use crate::index_columns::Role::*;
        match role {
            Key => Self::Key,
            BaseRowkey => Self::BaseRowkey,
            Storing => Self::Storing,
            HiddenStoring => Self::HiddenStoring,
        }
    }
}

impl crate::index_columns::ColumnWriter for Pin<&mut ffi::IndexTableColumnWriter> {
    type Error = i32;

    fn read(
        &mut self, role: crate::index_columns::Role, slot: usize,
    ) -> Result<Option<crate::index_columns::Column>, i32> {
        let column = ffi::read_physical_index_column(self.as_mut(), role.into(), slot);
        service_result(column.code)?;
        Ok(column.found.then_some(crate::index_columns::Column {
            forbid_lob: column.forbid_lob,
            functional: column.functional,
            extension: column.extension,
            json: column.json,
            collection: column.collection,
            geometry: column.geometry,
        }))
    }

    fn append(&mut self, role: crate::index_columns::Role, rowkey: bool) -> Result<(), i32> {
        service_result(ffi::append_physical_index_column(self.as_mut(), role.into(), rowkey))
    }

    fn finalize(&mut self, step: crate::index_columns::Finalize) -> Result<(), i32> {
        use crate::index_columns::Finalize::*;
        use ffi::IndexColumnFinalize as Step;
        let step = match step {
            RecordKeyCounts => Step::RecordKeyCounts,
            AppendShadowPrimaryKeys => Step::AppendShadowPrimaryKeys,
            RecordRowkeyCount => Step::RecordRowkeyCount,
            AppendHeapPartitionKeys => Step::AppendHeapPartitionKeys,
            SortById => Step::SortById,
        };
        service_result(ffi::finalize_physical_index_columns(self.as_mut(), step))
    }

    fn diagnose(&self, role: crate::index_columns::Role, diagnostic: crate::index_columns::Diagnostic) -> i32 {
        use crate::index_columns::Diagnostic::*;
        use ffi::IndexColumnDiagnostic as Status;
        let status = match diagnostic {
            MissingKey => Status::MissingKey,
            MissingColumn => Status::MissingColumn,
            WrongColumn => Status::WrongColumn,
            FunctionalLob => Status::FunctionalLob,
            FunctionalJson => Status::FunctionalJson,
            Json => Status::Json,
        };
        ffi::report_physical_index_column_error(self, role.into(), status)
    }
}

fn assemble_ordinary_index_columns(mut ctx: Pin<&mut ffi::IndexTableColumnWriter>, layout: ffi::OrdinaryIndexColumnLayout) -> i32 {
    crate::index_columns::assemble(&mut ctx, crate::index_columns::OrdinaryLayout {
        unique: layout.unique,
        heap: layout.heap,
        global: layout.global,
        key_count: layout.key_count,
        base_rowkey_count: layout.base_rowkey_count,
        storing_count: layout.storing_count,
        hidden_storing_count: layout.hidden_storing_count,
    }).err().unwrap_or(0)
}

fn choose_index_column_write(present: bool, registered: bool, key: bool, storing: bool) -> ffi::IndexColumnWriteAction {
    use crate::index_columns::WriteAction::*;
    use ffi::IndexColumnWriteAction as Action;
    match crate::index_columns::write_action(present, registered, key, storing) {
        InvalidColumn => Action::InvalidColumn,
        DuplicateKey => Action::DuplicateKey,
        MarkStoring => Action::MarkStoring,
        KeepExisting => Action::KeepExisting,
        Insert => Action::Insert,
    }
}

impl From<ffi::IndexGeneratedColumnFacts> for crate::index_columns::GeneratedColumnFacts {
    fn from(facts: ffi::IndexGeneratedColumnFacts) -> Self {
        Self {
            generated: facts.generated,
            virtual_generated: facts.virtual_generated,
            stored_generated: facts.stored_generated,
            fulltext: facts.fulltext,
            vector: facts.vector,
            spatial: facts.spatial,
            multivalue: facts.multivalue,
            multivalue_array: facts.multivalue_array,
        }
    }
}

impl From<crate::index_columns::DefaultCleanup> for ffi::IndexColumnDefaultCleanup {
    fn from(cleanup: crate::index_columns::DefaultCleanup) -> Self {
        use crate::index_columns::DefaultCleanup::*;
        match cleanup {
            Preserve => Self::Preserve,
            ClearVirtual => Self::ClearVirtual,
            ClearStored => Self::ClearStored,
            ClearValue => Self::ClearValue,
        }
    }
}

fn choose_index_column_default_cleanup(facts: ffi::IndexGeneratedColumnFacts) -> ffi::IndexColumnDefaultCleanup {
    crate::index_columns::default_cleanup(&facts.into()).into()
}

fn plan_physical_index_column_write(facts: ffi::IndexColumnWriteFacts) -> ffi::IndexColumnWritePlan {
    let plan = crate::index_columns::plan_column_write(crate::index_columns::ColumnWriteFacts {
        source: facts.source.into(),
        key: facts.key,
        rowkey: facts.rowkey,
        hidden: facts.hidden,
        storing: facts.storing,
        position: facts.position,
        fulltext_table: facts.fulltext_table,
        multivalue_table: facts.multivalue_table,
        vector_spiv_table: facts.vector_spiv_table,
        word_segment: facts.word_segment,
        length: facts.length,
        word_limit: facts.word_limit,
    });
    ffi::IndexColumnWritePlan {
        cleanup: plan.cleanup.into(),
        rowkey_position: plan.rowkey_position,
        index_position: plan.index_position,
        set_order: plan.set_order,
        set_hidden: plan.set_hidden,
        mark_storing: plan.mark_storing,
        copy_spatial_id: plan.copy_spatial_id,
        normalize_auxiliary: plan.normalize_auxiliary,
        normalize_vector: plan.normalize_vector,
        set_word_length: plan.word_length.is_some(),
        word_length: plan.word_length.unwrap_or_default(),
    }
}

impl From<ffi::IndexShadowLayout> for crate::index_columns::ShadowLayout {
    fn from(facts: ffi::IndexShadowLayout) -> Self {
        Self {
            check_data_schema: facts.check_data_schema,
            valid_data_schema: facts.valid_data_schema,
            heap: facts.heap,
            global_unique: facts.global_unique,
            unique: facts.unique,
            partition: facts.partition,
            subpartition: facts.subpartition,
            shadow_id_base: facts.shadow_id_base,
        }
    }
}

impl crate::index_columns::ShadowWriter for Pin<&mut ffi::IndexShadowWriter> {
    type Error = i32;

    fn load(&mut self, source: crate::index_columns::ShadowSource) -> Result<usize, i32> {
        use crate::index_columns::ShadowSource::*;
        use ffi::IndexShadowSource as Source;
        let wire = match source {
            Partition => Source::Partition,
            Subpartition => Source::Subpartition,
            BaseRowkey => Source::BaseRowkey,
            Dependencies => Source::Dependencies,
        };
        let loaded = ffi::load_index_shadow_source(self.as_mut(), wire);
        service_result(loaded.code)?;
        Ok(loaded.count)
    }

    fn prepare_name(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::prepare_index_shadow_name(self.as_mut(), slot))
    }

    fn read(&mut self, slot: usize, dependency: bool) -> Option<crate::index_columns::ShadowColumn> {
        let column = ffi::read_index_shadow_column(self.as_mut(), slot, dependency);
        column.found.then_some(crate::index_columns::ShadowColumn {
            id: column.id,
            forbid_lob: column.forbid_lob,
            extension: column.extension,
            json: column.json,
            generated: column.generated,
        })
    }

    fn clone_column(&mut self) -> Result<(), i32> {
        service_result(ffi::clone_index_shadow_column(self.as_mut()))
    }

    fn set_shadow_attributes(&mut self, id: u64) -> Result<(), i32> {
        service_result(ffi::set_index_shadow_attributes(self.as_mut(), id))
    }

    fn max_column_id(&self) -> u64 {
        ffi::index_shadow_max_column_id(self)
    }

    fn set_max_column_id(&mut self, id: u64) {
        ffi::set_index_shadow_max_column_id(self.as_mut(), id);
    }

    fn registered(&self) -> bool {
        ffi::index_shadow_column_is_registered(self)
    }

    fn append(&mut self, draft: bool, rowkey: bool) -> Result<(), i32> {
        service_result(ffi::append_index_shadow_column(self.as_mut(), draft, rowkey))
    }

    fn diagnose(&self, error: crate::index_columns::ShadowError) -> i32 {
        use crate::index_columns::ShadowError::*;
        use ffi::IndexShadowError as Error;
        ffi::index_shadow_error_code(match error {
            InvalidDataSchema => Error::InvalidDataSchema,
            Unexpected => Error::Unexpected,
            MissingColumn => Error::MissingColumn,
            WrongColumn => Error::WrongColumn,
            Json => Error::Json,
        })
    }
}

fn assemble_unique_index_shadow_keys(mut ctx: Pin<&mut ffi::IndexShadowWriter>, facts: ffi::IndexShadowLayout) -> i32 {
    crate::index_columns::assemble_unique_shadow_keys(&mut ctx, facts.into()).err().unwrap_or(0)
}

fn assemble_heap_index_partition_keys(mut ctx: Pin<&mut ffi::IndexShadowWriter>, facts: ffi::IndexShadowLayout) -> i32 {
    crate::index_columns::assemble_heap_partition_keys(&mut ctx, facts.into()).err().unwrap_or(0)
}

fn validate_ordinary_index_expression(facts: ffi::OrdinaryIndexExpression) -> ffi::OrdinaryIndexExpressionStatus {
    use crate::index_key::{OrdinaryExpressionError, OrdinaryExpressionFacts};
    use ffi::OrdinaryIndexExpressionStatus as Status;
    match crate::index_key::validate_ordinary_expression(OrdinaryExpressionFacts {
        column_reference: facts.column_reference,
        geometry: facts.geometry,
        json: facts.json,
        collection: facts.collection,
        text: facts.text,
    }) {
        Ok(()) => Status::Ok,
        Err(OrdinaryExpressionError::Field) => Status::Field,
        Err(OrdinaryExpressionError::Geometry) => Status::Geometry,
        Err(OrdinaryExpressionError::Json) => Status::Json,
        Err(OrdinaryExpressionError::Lob) => Status::Lob,
    }
}

struct CreateIndexBinding(Result<Option<CreateIndexCommand>, IndexDefinitionError<i32>>);

fn bind_index_definition(
    statement: &Node,
    ctx: Pin<&mut ffi::IndexDefinitionAdapter>,
) -> Box<CreateIndexBinding> {
    let result = statement.create_index().map(|syntax| {
        index_definition::bind_create_index(
            &mut IndexDefinitionCapability { ctx, syntax: &syntax },
            &syntax,
        )
    });
    Box::new(CreateIndexBinding(result.transpose()))
}

impl CreateIndexBinding {
    fn index_definition_status(&self) -> ffi::IndexDefinitionStatus {
        use ffi::IndexDefinitionStatus as Status;
        use IndexDefinitionError::*;
        match &self.0 {
            Ok(Some(_)) => Status::Bound,
            Ok(None) => Status::UnexpectedStatement,
            Err(Semantic(_)) => Status::SemanticError,
            Err(QualifiedName) => Status::QualifiedName,
            Err(MultipleVectorColumns) => Status::MultipleVectorColumns,
            Err(GlobalFulltext) => Status::GlobalFulltext,
            Err(GlobalMultivalue) => Status::GlobalMultivalue,
            Err(GlobalVector) => Status::GlobalVector,
            Err(GlobalSpatialOnPartitionedTable) => Status::GlobalSpatialOnPartitionedTable,
            Err(GlobalWrongObject) => Status::GlobalWrongObject,
            Err(VectorOnView) => Status::VectorOnView,
        }
    }

    fn index_definition_code(&self) -> i32 {
        match self.0 {
            Err(IndexDefinitionError::Semantic(code)) => code,
            _ => 0,
        }
    }

    fn index_database(&self) -> &[u8] {
        match &self.0 {
            Ok(Some(command)) => &command.target.database,
            _ => &[],
        }
    }

    fn index_table(&self) -> &[u8] {
        match &self.0 {
            Ok(Some(command)) => &command.target.table,
            _ => &[],
        }
    }

    fn execute_index_build(
        &self,
        ctx: Pin<&mut ffi::CreateIndexAdapter>,
        system_index: bool,
    ) -> ffi::IndexBuildResult {
        let Ok(Some(command)) = &self.0 else {
            return index_build_result(Err(BuildError::Service(ERR_UNEXPECTED)));
        };
        index_build_result(index_build::build_index(
            &mut IndexBuildAdapter(ctx),
            system_index,
            command.if_not_exists,
        ))
    }
}

impl From<ViewChange> for ffi::ViewOperation {
    fn from(change: ViewChange) -> Self {
        match change {
            ViewChange::Create => Self::Create,
            ViewChange::Replace => Self::Replace,
            ViewChange::Alter => Self::Alter,
        }
    }
}

struct ViewDefinitionCapability<'a, 'syntax> {
    ctx: Pin<&'a mut ffi::ViewDefinitionAdapter>,
    syntax: &'a sql_parser::ViewDefinition<'syntax>,
}

impl ViewDefinitionService for ViewDefinitionCapability<'_, '_> {
    type Error = i32;

    fn bind_target(&mut self, change: ViewChange) -> Result<(), Self::Error> {
        let name = TableNameSyntax::from_relation(self.syntax.relation);
        service_result(ffi::prepare_view_target(
            self.ctx.as_mut(),
            table_name_input(&name),
            change.into(),
        ))
    }

    fn bind_query(&mut self) -> Result<ViewColumnFacts, Self::Error> {
        let aliases: Vec<_> = self
            .syntax
            .columns
            .iter()
            .map(|node| ffi::ViewAliasInput { node })
            .collect();
        let fact = ffi::resolve_view_projection(self.ctx.as_mut(), self.syntax.query, &aliases);
        service_result(fact.code)?;
        Ok(ViewColumnFacts {
            projected: fact.column_count,
            normalized_aliases: fact
                .aliases
                .into_iter()
                .map(|alias| alias.normalized.into_boxed_slice())
                .collect(),
        })
    }

    fn assemble_schema(
        &mut self,
        generate_aliases: bool,
        check: sql_parser::ViewCheck,
        needs_drop_privilege: bool,
    ) -> Result<(), Self::Error> {
        let check_option = match check {
            sql_parser::ViewCheck::None => ffi::ViewCheckOption::None,
            sql_parser::ViewCheck::Local => ffi::ViewCheckOption::Local,
            sql_parser::ViewCheck::Cascaded => ffi::ViewCheckOption::Cascaded,
            _ => unreachable!("validated view check option"),
        };
        service_result(ffi::assemble_view_schema(
            self.ctx.as_mut(),
            generate_aliases,
            check_option,
            needs_drop_privilege,
        ))
    }
}

struct ViewBinding(Result<Option<ViewCommand>, ViewBindError<i32>>);

fn bind_view_statement(
    statement: &Node,
    ctx: Pin<&mut ffi::ViewDefinitionAdapter>,
) -> Box<ViewBinding> {
    Box::new(ViewBinding(
        statement
            .view_definition()
            .map(|syntax| {
                ViewCommand::bind(
                    &syntax,
                    &mut ViewDefinitionCapability {
                        ctx,
                        syntax: &syntax,
                    },
                )
            })
            .transpose(),
    ))
}

struct ViewSubmission<'a>(Pin<&'a mut ffi::ViewSubmissionAdapter>);

impl ViewService for ViewSubmission<'_> {
    type Error = i32;

    fn create_view(&mut self, change: ViewChange) -> Result<(), Self::Error> {
        service_result(ffi::write_view_schema(self.0.as_mut(), change.into()))
    }
}

impl ViewBinding {
    fn view_status(&self) -> ffi::ViewBindingStatus {
        use ffi::ViewBindingStatus as Status;
        match &self.0 {
            Ok(Some(_)) => Status::Bound,
            Ok(None) => Status::UnexpectedStatement,
            Err(ViewBindError::Semantic(_)) => Status::SemanticError,
            Err(ViewBindError::WrongColumnCount) => Status::WrongColumnCount,
            Err(ViewBindError::DuplicateAlias(_)) => Status::DuplicateAlias,
        }
    }

    fn view_error_code(&self) -> i32 {
        match self.0 {
            Err(ViewBindError::Semantic(code)) => code,
            _ => 0,
        }
    }

    fn duplicate_alias(&self) -> &[u8] {
        match &self.0 {
            Err(ViewBindError::DuplicateAlias(name)) => name,
            _ => &[],
        }
    }

    fn execute_view(&self, ctx: Pin<&mut ffi::ViewSubmissionAdapter>) -> i32 {
        match &self.0 {
            Ok(Some(command)) => command.execute(&mut ViewSubmission(ctx)).err().unwrap_or(0),
            _ => ERR_UNEXPECTED,
        }
    }
}

impl From<StandaloneRoutineKind> for ffi::RoutineKind {
    fn from(kind: StandaloneRoutineKind) -> Self {
        match kind {
            StandaloneRoutineKind::Procedure => Self::Procedure,
            StandaloneRoutineKind::Function => Self::Function,
        }
    }
}

struct RoutineCatalogCapability<'a>(Pin<&'a mut ffi::RoutineCatalogAdapter>);

impl RoutineCatalog for RoutineCatalogCapability<'_> {
    type Error = i32;

    fn target(&mut self, syntax: &RoutineMutationSyntax<'_>) -> Result<RoutineTarget, i32> {
        let resolved = ffi::read_routine_target(
            self.0.as_mut(),
            syntax.name,
            syntax.kind.into(),
            matches!(&syntax.action, RoutineMutationAction::Alter { .. }),
        );
        service_result(resolved.code)?;
        Ok(RoutineTarget {
            name: RoutineName {
                database: resolved.database.into_boxed_slice(),
                name: resolved.name.into_boxed_slice(),
            },
            needs_database: resolved.needs_database,
            found: resolved.found,
        })
    }

    fn prepare_alter(&mut self, characteristics: &[RoutineCharacteristic<'_>]) -> Result<(), i32> {
        use ffi::CharacteristicKind as Kind;
        let changes: Vec<_> = characteristics
            .iter()
            .map(|characteristic| {
                let (kind, comment): (_, &[u8]) = match *characteristic {
                    RoutineCharacteristic::SecurityInvoker(true) => {
                        (Kind::SecurityInvoker, &[][..])
                    }
                    RoutineCharacteristic::SecurityInvoker(false) => {
                        (Kind::SecurityDefiner, &[][..])
                    }
                    RoutineCharacteristic::Comment(text) => (Kind::Comment, text),
                    RoutineCharacteristic::DataAccess(data) => (
                        match data {
                            sql_parser::RoutineDataAccess::ContainsSql => Kind::ContainsSql,
                            sql_parser::RoutineDataAccess::NoSql => Kind::NoSql,
                            sql_parser::RoutineDataAccess::ReadsSqlData => Kind::ReadsSqlData,
                            sql_parser::RoutineDataAccess::ModifiesSqlData => Kind::ModifiesSqlData,
                            _ => unreachable!("validated data access"),
                        },
                        &[],
                    ),
                };
                ffi::RoutineChange { kind, comment }
            })
            .collect();
        service_result(ffi::prepare_routine_alter(self.0.as_mut(), &changes))
    }
}

struct RoutineApplyCapability<'a>(Pin<&'a mut ffi::RoutineApplyAdapter>);

impl RoutineMutationService for RoutineApplyCapability<'_> {
    type Error = i32;

    fn drop_routine(
        &mut self,
        name: &RoutineName,
        kind: StandaloneRoutineKind,
        if_exists: bool,
    ) -> Result<(), i32> {
        service_result(ffi::drop_standalone_routine(
            &self.0,
            ffi::RoutineDropInput {
                database: &name.database,
                name: &name.name,
                kind: kind.into(),
                if_exists,
            },
        ))
    }

    fn alter_routine(&mut self) -> Result<(), i32> {
        service_result(ffi::alter_standalone_routine(self.0.as_mut()))
    }
}

struct RoutineMutationBinding(Result<Option<RoutineMutation>, RoutineBindError<i32>>);

fn bind_routine_mutation(
    statement: &Node,
    ctx: Pin<&mut ffi::RoutineCatalogAdapter>,
) -> Box<RoutineMutationBinding> {
    Box::new(RoutineMutationBinding(RoutineMutation::bind(
        statement,
        &mut RoutineCatalogCapability(ctx),
    )))
}

impl RoutineMutationBinding {
    fn routine_status(&self) -> ffi::RoutineMutationStatus {
        use ffi::RoutineMutationStatus as Status;
        match &self.0 {
            Ok(Some(_)) => Status::Bound,
            Ok(None) => Status::WrongStatement,
            Err(RoutineBindError::Catalog(_)) => Status::CatalogError,
            Err(RoutineBindError::NoDatabase) => Status::NoDatabase,
            Err(RoutineBindError::Missing(..)) => Status::Missing,
        }
    }

    fn routine_catalog_code(&self) -> i32 {
        match self.0 {
            Err(RoutineBindError::Catalog(code)) => code,
            _ => ERR_UNEXPECTED,
        }
    }

    fn target_name(&self) -> Option<&RoutineName> {
        match &self.0 {
            Ok(Some(command)) => Some(&command.name),
            Err(RoutineBindError::Missing(_, name)) => Some(name),
            _ => None,
        }
    }

    fn routine_database(&self) -> &[u8] {
        self.target_name().map_or(&[], |target| &target.database)
    }

    fn routine_name(&self) -> &[u8] {
        self.target_name().map_or(&[], |target| &target.name)
    }

    fn routine_kind(&self) -> ffi::RoutineKind {
        match &self.0 {
            Ok(Some(command)) => command.kind.into(),
            Err(RoutineBindError::Missing(kind, _)) => (*kind).into(),
            _ => ffi::RoutineKind::Procedure,
        }
    }

    fn execute_routine_mutation(&self, ctx: Pin<&mut ffi::RoutineApplyAdapter>) -> i32 {
        match &self.0 {
            Ok(Some(command)) => command
                .execute(&mut RoutineApplyCapability(ctx))
                .err()
                .unwrap_or(0),
            _ => ERR_UNEXPECTED,
        }
    }
}

struct RoutineDefinitionWire<'a, 'statement> {
    ctx: Pin<&'a mut ffi::RoutineDefinitionAdapter>,
    statement: &'statement Node,
}

impl RoutineDefinitionCapability for RoutineDefinitionWire<'_, '_> {
    type Error = i32;

    fn begin(&mut self) -> Result<RoutineActor, i32> {
        let actor = ffi::begin_routine_definition(self.ctx.as_mut());
        service_result(actor.code)?;
        Ok(RoutineActor {
            username: actor.username.into_boxed_slice(),
            host: actor.host.into_boxed_slice(),
            superuser: actor.superuser,
            internal: actor.internal,
        })
    }

    fn bind_header(
        &mut self,
        kind: StandaloneRoutineKind,
        name: &Node,
        definer: RoutineDefiner<'_>,
        internal: bool,
    ) -> Result<(), i32> {
        service_result(ffi::prepare_routine_header(
            self.ctx.as_mut(),
            kind.into(),
            name,
            ffi::RoutineDefinerInput {
                username: definer.username,
                host: definer.host,
                explicitly_named: definer.explicitly_named,
            },
            internal,
        ))
    }

    fn enter_definition_database(&mut self) -> Result<(), i32> {
        service_result(ffi::enter_routine_database(self.ctx.as_mut()))
    }

    fn store_body_source(&mut self) -> Result<(), i32> {
        service_result(ffi::compile_routine_part(
            self.ctx.as_mut(),
            ffi::RoutinePart::Body,
            self.statement,
        ))
    }

    fn compile_return_type(&mut self, datatype: &Node) -> Result<(), i32> {
        service_result(ffi::compile_routine_part(
            self.ctx.as_mut(),
            ffi::RoutinePart::ReturnType,
            datatype,
        ))
    }

    fn compile_parameters_and_characteristics(&mut self) -> Result<(), i32> {
        service_result(ffi::compile_routine_part(
            self.ctx.as_mut(),
            ffi::RoutinePart::ParametersAndCharacteristics,
            self.statement,
        ))
    }

    fn analyze_body_dependencies(&mut self) -> Result<(), i32> {
        service_result(ffi::compile_routine_part(
            self.ctx.as_mut(),
            ffi::RoutinePart::Dependencies,
            self.statement,
        ))
    }

    fn restore_database(&mut self) -> Result<(), i32> {
        service_result(ffi::restore_routine_database(self.ctx.as_mut()))
    }
}

struct RoutineCreationWire<'a>(Pin<&'a mut ffi::RoutineCreationAdapter>);

impl RoutineCreationService for RoutineCreationWire<'_> {
    type Error = i32;

    fn submit(&mut self) -> RoutineSubmission<i32> {
        let result = ffi::publish_routine(self.0.as_mut());
        if result.already_exists {
            RoutineSubmission::AlreadyExists(result.code)
        } else if result.code == 0 {
            RoutineSubmission::Created
        } else {
            RoutineSubmission::Failed(result.code)
        }
    }
}

struct RoutineDefinitionBinding(Result<Option<CreateRoutine>, RoutineDefinitionError<i32>>);

fn bind_create_routine(
    statement: &Node,
    ctx: Pin<&mut ffi::RoutineDefinitionAdapter>,
) -> Box<RoutineDefinitionBinding> {
    Box::new(RoutineDefinitionBinding(CreateRoutine::bind(
        statement,
        &mut RoutineDefinitionWire { ctx, statement },
    )))
}

impl RoutineDefinitionBinding {
    fn routine_definition_status(&self) -> ffi::RoutineDefinitionStatus {
        use ffi::RoutineDefinitionStatus as Status;
        match self.0 {
            Ok(Some(_)) => Status::Bound,
            Ok(None) => Status::WrongStatement,
            Err(RoutineDefinitionError::Capability(_)) => Status::ServiceError,
            Err(RoutineDefinitionError::DefinerDenied) => Status::DefinerDenied,
        }
    }

    fn routine_definition_code(&self) -> i32 {
        match self.0 {
            Err(RoutineDefinitionError::Capability(code)) => code,
            _ => ERR_UNEXPECTED,
        }
    }

    fn execute_create_routine(
        &self,
        ctx: Pin<&mut ffi::RoutineCreationAdapter>,
    ) -> ffi::RoutineCreateResult {
        let result = match &self.0 {
            Ok(Some(command)) => command.execute(&mut RoutineCreationWire(ctx)),
            _ => Err(ERR_UNEXPECTED),
        };
        match result {
            Ok(outcome) => ffi::RoutineCreateResult {
                code: 0,
                already_exists: matches!(outcome, RoutineOutcome::Existing),
            },
            Err(code) => ffi::RoutineCreateResult {
                code,
                already_exists: false,
            },
        }
    }
}

struct TriggerCatalogWire<'a>(Pin<&'a mut ffi::TriggerDefinitionAdapter>);

impl TriggerCatalog for TriggerCatalogWire<'_> {
    type Error = i32;

    fn begin_creation(&mut self) -> Result<RoutineActor, i32> {
        let actor = ffi::begin_trigger_definition(self.0.as_mut());
        service_result(actor.code)?;
        Ok(RoutineActor {
            username: actor.username.into_boxed_slice(),
            host: actor.host.into_boxed_slice(),
            superuser: actor.superuser,
            internal: actor.internal,
        })
    }

    fn prepare_definition(
        &mut self,
        syntax: &sql_parser::CreateTriggerSyntax<'_>,
        definer: RoutineDefiner<'_>,
    ) -> Result<TableName, i32> {
        use sql_parser::TriggerEvent;
        let event = match syntax.event {
            TriggerEvent::Insert => ffi::TriggerEvent::Insert,
            TriggerEvent::Update => ffi::TriggerEvent::Update,
            TriggerEvent::Delete => ffi::TriggerEvent::Delete,
        };
        let result = ffi::prepare_trigger_header(
            self.0.as_mut(),
            ffi::TriggerHeader {
                name: syntax.name,
                table: syntax.table,
                definition: syntax.definition,
                definer: ffi::RoutineDefinerInput {
                    username: definer.username,
                    host: definer.host,
                    explicitly_named: definer.explicitly_named,
                },
                after: syntax.after,
                event,
            },
        );
        service_result(result.code)?;
        Ok(TableName {
            database: result.database.into_boxed_slice(),
            table: result.table.into_boxed_slice(),
        })
    }

    fn order(&mut self, order: sql_parser::TriggerOrderSyntax<'_>) -> Result<TriggerOrdering, i32> {
        let fact = ffi::prepare_trigger_order(self.0.as_mut(), order.reference, order.follows);
        service_result(fact.code)?;
        Ok(TriggerOrdering {
            database_qualified: fact.has_database,
            reference_present: fact.found,
            same_table_and_event: fact.same_table_and_event,
            reference_name: fact.name.into_boxed_slice(),
        })
    }

    fn compile_body(&mut self, body: &Node) -> Result<(), i32> {
        service_result(ffi::compile_trigger_body(self.0.as_mut(), body))
    }

    fn drop_target(&mut self, name: &Node) -> Result<DropTarget, i32> {
        let result = ffi::read_trigger_drop_target(self.0.as_mut(), name);
        service_result(result.code)?;
        Ok(DropTarget {
            base_table: result.exists.then(|| TableName {
                database: result.database.clone().into_boxed_slice(),
                table: result.table.into_boxed_slice(),
            }),
            name: RoutineName {
                database: result.database.into_boxed_slice(),
                name: result.name.into_boxed_slice(),
            },
        })
    }
}

struct TriggerApplyWire<'a>(Pin<&'a mut ffi::TriggerApplyAdapter>);

fn trigger_versions(
    result: ffi::TriggerPublishResult,
) -> Result<TriggerVersions, TriggerWriteError<i32>> {
    use ffi::TriggerPublishStatus as Status;
    match result.status {
        Status::Applied => Ok(TriggerVersions {
            table: result.table_version,
            trigger: result.trigger_version,
        }),
        Status::AlreadyExists => Err(TriggerWriteError::AlreadyExists(result.code)),
        Status::ConcurrentChange => Err(TriggerWriteError::ConcurrentChange(result.code)),
        Status::Failed => Err(TriggerWriteError::Failed(result.code)),
        _ => Err(TriggerWriteError::Failed(ERR_UNEXPECTED)),
    }
}

impl TriggerCreationService for TriggerApplyWire<'_> {
    type Error = i32;

    fn publish(&mut self) -> Result<TriggerVersions, TriggerWriteError<i32>> {
        trigger_versions(ffi::publish_trigger(self.0.as_mut()))
    }

    fn analyze_dependencies(&mut self) -> Result<(), TriggerWriteError<i32>> {
        trigger_versions(ffi::analyze_trigger_dependencies(self.0.as_mut())).map(|_| ())
    }

    fn publish_dependencies(
        &mut self,
        versions: TriggerVersions,
    ) -> Result<(), TriggerWriteError<i32>> {
        trigger_versions(ffi::publish_trigger_dependencies(
            self.0.as_mut(),
            versions.table,
            versions.trigger,
        ))
        .map(|_| ())
    }
}

struct TriggerBinding(Result<Option<TriggerCommand>, TriggerBindError<i32>>);

fn bind_trigger_definition(
    statement: &Node,
    ctx: Pin<&mut ffi::TriggerDefinitionAdapter>,
) -> Box<TriggerBinding> {
    Box::new(TriggerBinding(TriggerCommand::bind(
        statement,
        &mut TriggerCatalogWire(ctx),
    )))
}

impl TriggerBinding {
    fn trigger_status(&self) -> ffi::TriggerBindingStatus {
        use ffi::TriggerBindingStatus as Status;
        match &self.0 {
            Ok(Some(_)) => Status::Bound,
            Ok(None) => Status::WrongStatement,
            Err(TriggerBindError::Catalog(_)) => Status::CatalogError,
            Err(TriggerBindError::DefinerDenied) => Status::DefinerDenied,
            Err(TriggerBindError::OrderReference(_)) => Status::OrderReference,
            Err(TriggerBindError::Missing) => Status::Missing,
        }
    }

    fn trigger_error_code(&self) -> i32 {
        match self.0 {
            Err(TriggerBindError::Catalog(code)) => code,
            _ => ERR_UNEXPECTED,
        }
    }

    fn trigger_order_name(&self) -> &[u8] {
        match &self.0 {
            Err(TriggerBindError::OrderReference(name)) => name,
            _ => &[],
        }
    }

    fn trigger_privilege_target(&self) -> Option<&TableName> {
        match &self.0 {
            Ok(Some(TriggerCommand::Create(command))) => Some(&command.base_table),
            Ok(Some(TriggerCommand::Drop(command))) => command.target.base_table.as_ref(),
            _ => None,
        }
    }

    fn trigger_has_base_table(&self) -> bool {
        self.trigger_privilege_target().is_some()
    }

    fn trigger_base_database(&self) -> &[u8] {
        self.trigger_privilege_target()
            .map_or(&[], |table| &table.database)
    }

    fn trigger_base_table(&self) -> &[u8] {
        self.trigger_privilege_target()
            .map_or(&[], |table| &table.table)
    }

    fn execute_trigger(
        &self,
        ctx: Pin<&mut ffi::TriggerApplyAdapter>,
    ) -> ffi::TriggerExecutionResult {
        let result = match &self.0 {
            Ok(Some(TriggerCommand::Create(command))) => {
                trigger_lifecycle::create_trigger(&mut TriggerApplyWire(ctx), command.if_not_exists)
                    .map(|outcome| matches!(outcome, TriggerOutcome::Existing))
            }
            Ok(Some(TriggerCommand::Drop(command))) => {
                let name = &command.target.name;
                service_result(ffi::drop_bound_trigger(
                    &ctx,
                    &name.database,
                    &name.name,
                    command.if_exists,
                ))
                .map(|()| false)
            }
            _ => Err(ERR_UNEXPECTED),
        };
        match result {
            Ok(already_exists) => ffi::TriggerExecutionResult {
                code: 0,
                already_exists,
            },
            Err(code) => ffi::TriggerExecutionResult {
                code,
                already_exists: false,
            },
        }
    }
}

struct PackageCatalogWire<'a>(&'a ffi::ObResolverParams);

impl PackageCatalog for PackageCatalogWire<'_> {
    type Error = i32;

    fn name(&self, name: &Node, creating: bool) -> Result<RoutineName, i32> {
        let fact = ffi::read_package_target(self.0, name, creating);
        service_result(fact.code)?;
        Ok(RoutineName {
            database: fact.database.into_boxed_slice(),
            name: fact.name.into_boxed_slice(),
        })
    }
}

struct PackageApplyWire<'a>(Pin<&'a mut ffi::PackageApplyAdapter>);

impl PackageService for PackageApplyWire<'_> {
    type Error = i32;

    fn publish_definition(&mut self) -> Result<(), i32> {
        service_result(ffi::write_package_definition(self.0.as_mut()))
    }

    fn drop_package(&mut self, target: &RoutineName, part: PackagePart) -> Result<(), i32> {
        service_result(ffi::drop_bound_package(
            &self.0,
            &target.database,
            &target.name,
            part == PackagePart::Body,
        ))
    }
}

struct PackageBinding(Result<Option<PackageCommand>, i32>);

fn bind_package_command(statement: &Node, ctx: &ffi::ObResolverParams) -> Box<PackageBinding> {
    Box::new(PackageBinding(PackageCommand::bind(
        statement,
        &PackageCatalogWire(ctx),
    )))
}

impl PackageBinding {
    fn package_status(&self) -> ffi::PackageBindingStatus {
        use ffi::PackageBindingStatus as Status;
        match self.0 {
            Ok(Some(_)) => Status::Bound,
            Ok(None) => Status::WrongStatement,
            Err(_) => Status::CatalogError,
        }
    }

    fn package_error_code(&self) -> i32 {
        match self.0 {
            Err(code) => code,
            _ => ERR_UNEXPECTED,
        }
    }

    fn command(&self) -> Option<&PackageCommand> {
        self.0.as_ref().ok().and_then(Option::as_ref)
    }

    fn definition(&self) -> Option<&PackageDefinition> {
        match self.command().map(|command| &command.change) {
            Some(PackageChange::Create(definition)) => Some(definition),
            _ => None,
        }
    }

    fn package_operation(&self) -> ffi::PackageOperation {
        use ffi::PackageOperation as Operation;
        let Some(command) = self.command() else {
            return Operation::DropSpecification;
        };
        match (&command.change, command.part) {
            (PackageChange::Create(_), PackagePart::Specification) => {
                Operation::CreateSpecification
            }
            (PackageChange::Create(_), PackagePart::Body) => Operation::CreateBody,
            (PackageChange::Drop, PackagePart::Specification) => Operation::DropSpecification,
            (PackageChange::Drop, PackagePart::Body) => Operation::DropBody,
        }
    }

    fn package_database(&self) -> &[u8] {
        self.command()
            .map_or(&[], |command| &command.target.database)
    }

    fn package_name(&self) -> &[u8] {
        self.command().map_or(&[], |command| &command.target.name)
    }

    fn package_needs_replace(&self) -> bool {
        self.definition()
            .is_some_and(|definition| definition.replace)
    }

    fn package_invoker_rights(&self) -> bool {
        self.definition()
            .is_some_and(|definition| definition.invoker_rights)
    }

    fn package_has_bad_label(&self) -> bool {
        self.definition()
            .is_some_and(|definition| definition.mismatched_label.is_some())
    }

    fn package_bad_label(&self) -> &[u8] {
        self.definition()
            .and_then(|definition| definition.mismatched_label.as_deref())
            .unwrap_or_default()
    }

    fn package_authorization(&self) -> ffi::PackageAuthorization {
        let privileges = self.command().map(PackageCommand::privileges);
        ffi::PackageAuthorization {
            create_routine: privileges
                .as_ref()
                .is_some_and(|rights| rights.create_routine),
            alter_routine: privileges.is_some_and(|rights| rights.alter_routine),
        }
    }

    fn execute_package(&self, ctx: Pin<&mut ffi::PackageApplyAdapter>) -> i32 {
        match self.command() {
            Some(command) => command
                .execute(&mut PackageApplyWire(ctx))
                .err()
                .unwrap_or(0),
            _ => ERR_UNEXPECTED,
        }
    }
}

struct UserCreationCatalog<'a>(Pin<&'a mut ffi::ObResolverParams>);

impl UserIdentityService for UserCreationCatalog<'_> {
    type Error = i32;

    fn resolve(&mut self, account: &Node) -> Result<Account, i32> {
        let fact = ffi::resolve_login_account(self.0.as_mut(), account);
        service_result(fact.code)?;
        Ok(Account {
            name: fact.name.into_boxed_slice(),
            host: fact.host.into_boxed_slice(),
        })
    }

    fn check_password(&mut self, password: &[u8]) -> Result<(), i32> {
        service_result(ffi::check_account_password(self.0.as_mut(), password))
    }
}

fn user_tls_input(tls: &TlsPolicy) -> ffi::UserTlsInput<'_> {
    use ffi::UserTlsMode;
    use sql_parser::TlsMode;
    let mode = match tls.mode {
        TlsMode::Absent => UserTlsMode::Absent,
        TlsMode::None => UserTlsMode::None,
        TlsMode::Ssl => UserTlsMode::Ssl,
        TlsMode::X509 => UserTlsMode::X509,
        TlsMode::Specified => UserTlsMode::Specified,
        _ => unreachable!("validated account TLS mode"),
    };
    ffi::UserTlsInput {
        mode,
        cipher: tls.cipher.as_deref().unwrap_or_default(),
        issuer: tls.issuer.as_deref().unwrap_or_default(),
        subject: tls.subject.as_deref().unwrap_or_default(),
    }
}

struct AlterTableServiceWire<'a>(Pin<&'a mut ffi::AlterTableExecutionAdapter>);

fn alteration_submission(fact: ffi::AlterationSubmissionFact) -> Result<SubmittedAlteration, i32> {
    service_result(fact.code)?;
    Ok(SubmittedAlteration {
        tasks: fact.tasks,
        primary_task: fact.primary_task,
        retry: fact.retry,
        verify_indexes: fact.verify_indexes,
        rebuild: fact.rebuild,
        instant_drop_with_lob: fact.instant_drop_with_lob,
        index_results: fact.index_results,
    })
}

impl AlterTableService for AlterTableServiceWire<'_> {
    type Error = i32;

    fn prepare(&mut self) -> Result<PreparedAlteration, i32> {
        let fact = ffi::prepare_alter_table(self.0.as_mut());
        service_result(fact.code)?;
        let constraints = match fact.constraints {
            ffi::AlterConstraintMode::None => ConstraintValidation::None,
            ffi::AlterConstraintMode::Add => ConstraintValidation::Add,
            ffi::AlterConstraintMode::ChangeState => ConstraintValidation::ChangeState,
            _ => return Err(ERR_UNEXPECTED),
        };
        Ok(PreparedAlteration {
            update_global_indexes: fact.update_global_indexes,
            drop_or_truncate_partition: fact.drop_or_truncate_partition,
            constraints,
            foreign_key: fact.has_foreign_key.then_some(ForeignKeyFact {
                modify_state: fact.modify_fk_state,
                modify_validation: fact.modify_fk_validation,
                validated: fact.foreign_key_validated,
            }),
        })
    }

    fn constraints(&mut self) -> Vec<ConstraintFact> {
        ffi::alter_constraint_facts(&self.0)
            .into_iter()
            .map(|fact| ConstraintFact {
                kind: match fact.kind {
                    ffi::AlterConstraintKind::Check => ConstraintKind::Check,
                    ffi::AlterConstraintKind::NotNull => ConstraintKind::NotNull,
                    _ => ConstraintKind::Unknown,
                },
                validated: fact.validated,
                modify_validation: fact.modify_validation,
                column_count: fact.column_count,
                valid_column: fact.valid_column,
            })
            .collect()
    }

    fn mark_validation_unneeded(&mut self, constraint: usize) {
        ffi::omit_constraint_validation(self.0.as_mut(), constraint);
    }

    fn index_actions(&mut self) -> Result<Vec<IndexAction>, i32> {
        let fact = ffi::read_alter_index_actions(self.0.as_mut());
        service_result(fact.code)?;
        fact.actions
            .into_iter()
            .map(|action| match action {
                ffi::AlterIndexAction::AddObserved => Ok(IndexAction::Add(AddedIndex::Observed)),
                ffi::AlterIndexAction::AddInternal => {
                    Ok(IndexAction::Add(AddedIndex::InternalBuild))
                }
                ffi::AlterIndexAction::Drop => Ok(IndexAction::Drop),
                ffi::AlterIndexAction::Other => Ok(IndexAction::Other),
                _ => Err(ERR_UNEXPECTED),
            })
            .collect()
    }

    fn submit_alteration(&mut self, order: &[usize]) -> Result<SubmittedAlteration, i32> {
        alteration_submission(ffi::submit_alteration(self.0.as_mut(), order))
    }

    fn exchange_partition(&mut self) -> Result<SubmittedAlteration, i32> {
        alteration_submission(ffi::submit_partition_exchange(self.0.as_mut()))
    }

    fn wait(&mut self, task: i64, retry: bool, cancellable: bool) -> Result<(), i32> {
        service_result(ffi::wait_alter_task(
            self.0.as_mut(),
            task,
            retry,
            cancellable,
        ))
    }

    fn refresh_schema(&mut self) -> Result<(), i32> {
        service_result(ffi::refresh_alter_schema(self.0.as_mut()))
    }

    fn check_own_index(&mut self, action: usize, result: usize) -> Result<(), i32> {
        service_result(ffi::observe_alter_added_index(
            self.0.as_mut(),
            action,
            result,
        ))
    }

    fn check_partition_index(&mut self, result: usize) -> Result<(), i32> {
        service_result(ffi::observe_alter_partition_index(self.0.as_mut(), result))
    }

    fn drop_added_index(&mut self, action: usize, result: usize) -> Result<(), i32> {
        service_result(ffi::discard_alter_added_index(
            self.0.as_mut(),
            action,
            result,
        ))
    }

    fn observe_failed_index(&mut self) {
        ffi::observe_failed_alter_index(self.0.as_mut());
    }
}

fn dispatch_command(route: ffi::DispatchRoute, ctx: Pin<&mut ffi::DispatchAdapter>) -> i32 {
    use ffi::DispatchRoute;

    match route {
        DispatchRoute::CreateTableOrView => ffi::dispatch_create_table_or_view(ctx),
        DispatchRoute::AlterTable => ffi::dispatch_alter_table(ctx),
        DispatchRoute::TableMutation => ffi::dispatch_table_mutation(ctx),
        DispatchRoute::GlobalVariables => ffi::dispatch_global_variables(ctx),
        DispatchRoute::CreateIndex => ffi::dispatch_create_index(ctx),
        DispatchRoute::TableCopy => ffi::dispatch_table_copy(ctx),
        DispatchRoute::TableMerge => ffi::dispatch_table_merge(ctx),
        DispatchRoute::Database => ffi::dispatch_database(ctx),
        DispatchRoute::CreateUser => ffi::dispatch_create_user(ctx),
        DispatchRoute::RoleActivation => ffi::dispatch_role_activation(ctx),
        DispatchRoute::AccountManagement => ffi::dispatch_account_management(ctx),
        DispatchRoute::PasswordChange => ffi::dispatch_password_change(ctx),
        DispatchRoute::AccountLock => ffi::dispatch_account_lock(ctx),
        DispatchRoute::RoleMembership => ffi::dispatch_role_membership(ctx),
        DispatchRoute::PrivilegeChange => ffi::dispatch_privilege_change(ctx),
        DispatchRoute::Management => ffi::dispatch_management(ctx),
        DispatchRoute::SessionKill => ffi::dispatch_session_kill(ctx),
        DispatchRoute::TableLock => ffi::dispatch_table_lock(ctx),
        DispatchRoute::Outline => ffi::dispatch_outline(ctx),
        DispatchRoute::CreateRoutine => ffi::dispatch_create_routine(ctx),
        DispatchRoute::RoutineMutation => ffi::dispatch_routine_mutation(ctx),
        DispatchRoute::Package => ffi::dispatch_package(ctx),
        DispatchRoute::Trigger => ffi::dispatch_trigger(ctx),
        DispatchRoute::Analyze => ffi::dispatch_analyze(ctx),
        _ => ERR_UNEXPECTED,
    }
}

struct SessionKillBinding(Result<Option<SessionKill>, i32>);

fn bind_session_kill(
    statement: &Node,
    compiler: Pin<&mut ffi::SessionKillCompiler>,
) -> Box<SessionKillBinding> {
    Box::new(SessionKillBinding(SessionKill::bind(statement, |target| {
        service_result(ffi::compile_session_kill_target(compiler, target))
    })))
}

struct SessionKillWire<'a>(Pin<&'a mut ffi::SessionKillAdapter>);

impl SessionKillService for SessionKillWire<'_> {
    type Error = i32;

    fn evaluate_session_id(&mut self) -> Result<u32, i32> {
        let fact = ffi::evaluate_session_kill_id(self.0.as_mut());
        service_result(fact.code)?;
        Ok(fact.session_id)
    }

    fn actor(&mut self) -> Result<KillActor, i32> {
        let fact = ffi::read_session_kill_actor(self.0.as_mut());
        service_result(fact.code)?;
        Ok(KillActor {
            login_user: fact.identified.then_some(fact.login_user),
            super_privilege: fact.super_privilege,
        })
    }

    fn pin_target(&mut self, session_id: u32) -> Result<KillTarget, i32> {
        let fact = ffi::pin_session_kill_target(self.0.as_mut(), session_id);
        service_result(fact.code)?;
        Ok(KillTarget {
            owner: fact.identified.then_some(fact.owner),
            internal: fact.internal,
        })
    }

    fn terminate(&mut self, mode: KillMode) -> Result<(), i32> {
        service_result(ffi::terminate_bound_session(
            self.0.as_mut(),
            match mode {
                KillMode::Query => ffi::SessionTerminationMode::Query,
                KillMode::Connection => ffi::SessionTerminationMode::Connection,
            },
        ))
    }
}

impl SessionKillBinding {
    fn kill_bind_status(&self) -> i32 {
        match self.0 {
            Ok(Some(_)) => 0,
            Ok(None) => ERR_UNEXPECTED,
            Err(code) => code,
        }
    }

    fn execute_session_kill(
        &self,
        service: Pin<&mut ffi::SessionKillAdapter>,
    ) -> ffi::SessionKillResult {
        let result = match &self.0 {
            Ok(Some(command)) => command.execute(&mut SessionKillWire(service)),
            _ => Err(KillFailure::Service(ERR_UNEXPECTED)),
        };
        match result {
            Ok(()) => ffi::SessionKillResult {
                code: 0,
                denied: false,
            },
            Err(KillFailure::Service(code)) => ffi::SessionKillResult {
                code,
                denied: false,
            },
            Err(KillFailure::Denied) => ffi::SessionKillResult {
                code: 0,
                denied: true,
            },
        }
    }
}

struct TableLockBinding(Result<Option<TableLockCommand>, i32>);

fn bind_table_lock(
    statement: &Node,
    enabled: bool,
    mut compiler: Pin<&mut ffi::TableLockCompiler>,
) -> Box<TableLockBinding> {
    Box::new(TableLockBinding(TableLockCommand::bind(
        statement,
        enabled,
        |table| {
            let fact = ffi::compile_table_lock_target(compiler.as_mut(), table);
            service_result(fact.code)?;
            Ok(fact.table_id)
        },
    )))
}

struct TableLockWire<'a>(Pin<&'a mut ffi::TableLockAdapter>);

impl TableLockService for TableLockWire<'_> {
    type Error = i32;

    fn lock(&mut self, targets: &[TableLockTarget]) -> Result<(), i32> {
        let targets: Vec<_> = targets
            .iter()
            .map(|target| ffi::SessionTableLockTarget {
                table_id: target.table_id,
                mode: match target.mode {
                    TableLockMode::Read => ffi::SessionTableLockMode::Read,
                    TableLockMode::Write => ffi::SessionTableLockMode::Write,
                },
            })
            .collect();
        service_result(ffi::apply_session_table_locks(self.0.as_mut(), &targets))
    }

    fn unlock(&mut self) -> Result<(), i32> {
        service_result(ffi::release_session_table_locks(self.0.as_mut()))
    }
}

impl TableLockBinding {
    fn table_lock_bind_status(&self) -> i32 {
        match self.0 {
            Ok(Some(_)) => 0,
            Ok(None) => ERR_UNEXPECTED,
            Err(code) => code,
        }
    }

    fn execute_table_lock(&self, enabled: bool, service: Pin<&mut ffi::TableLockAdapter>) -> i32 {
        match &self.0 {
            Ok(Some(command)) => match command.execute(enabled, &mut TableLockWire(service)) {
                Ok(()) => 0,
                Err(TableLockError::Service(code)) => code,
                Err(TableLockError::Unbound) => ERR_UNEXPECTED,
            },
            _ => ERR_UNEXPECTED,
        }
    }
}

struct GlobalVariableBinding(Option<GlobalVariableUpdate>);

fn bind_global_variables(statement: &Node) -> Box<GlobalVariableBinding> {
    Box::new(GlobalVariableBinding(GlobalVariableUpdate::bind(statement)))
}

struct VariableUpdateWire<'a>(Pin<&'a mut ffi::VariableUpdateAdapter>);

impl VariableUpdateService for VariableUpdateWire<'_> {
    type Error = i32;

    fn apply(&mut self, index: usize, scope: GlobalAssignmentScope) -> Result<(), i32> {
        let scope = match scope {
            GlobalAssignmentScope::Global => ffi::VariableUpdateScope::Global,
            GlobalAssignmentScope::Session => ffi::VariableUpdateScope::Session,
        };
        service_result(ffi::apply_variable_update(self.0.as_mut(), index, scope))
    }

    fn finish(&mut self) -> Result<(), i32> {
        service_result(ffi::finish_variable_update(self.0.as_mut()))
    }
}

impl GlobalVariableBinding {
    fn has_global_assignments(&self) -> bool {
        self.0.is_some()
    }

    fn global_variables_require_privilege(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(GlobalVariableUpdate::administrative)
    }

    fn execute_global_variables(
        &self,
        count: usize,
        ctx: Pin<&mut ffi::VariableUpdateAdapter>,
    ) -> i32 {
        match &self.0 {
            Some(request) if count == request.assignment_count() => request
                .execute(&mut VariableUpdateWire(ctx))
                .err()
                .unwrap_or_default(),
            _ => ERR_UNEXPECTED,
        }
    }
}

struct AlterDefinitionWire<'a>(Pin<&'a mut ffi::AlterTableCompileAdapter>);

impl AlterDefinitionCompiler for AlterDefinitionWire<'_> {
    type Error = i32;

    fn target(&mut self, name: TableNameSyntax<'_>) -> Result<TableName, i32> {
        let fact = ffi::resolve_alteration_target(self.0.as_mut(), table_name_input(&name));
        service_result(fact.code)?;
        Ok(table_name_fact(fact.name))
    }

    fn begin_actions(&mut self) -> Result<(), i32> {
        service_result(ffi::begin_alteration_actions(self.0.as_mut()))
    }

    fn rename_table(&mut self, name: TableNameSyntax<'_>) -> Result<(), i32> {
        service_result(ffi::apply_alteration_rename(self.0.as_mut(), table_name_input(&name)))
    }

    fn begin_table_options(&mut self) -> (crate::scalar_table_option::Context, crate::storage_chunk::Limits) {
        let facts = ffi::begin_alteration_table_options(self.0.as_mut());
        (facts.scalar.into(), facts.chunk.into())
    }

    fn begin_conversion(&mut self) {
        ffi::begin_alteration_conversion(self.0.as_mut())
    }

    fn default_encoding_is_set(&self, kind: EncodingKind) -> Result<bool, i32> {
        let fact = ffi::read_alteration_default_encoding(
            self.0.as_ref().get_ref(), matches!(kind, EncodingKind::Charset));
        service_result(fact.code)?;
        Ok(fact.set)
    }

    fn lookup_encoding(&self, kind: EncodingKind, name: &[u8]) -> Result<u16, i32> {
        let fact = ffi::lookup_alteration_encoding(matches!(kind, EncodingKind::Charset), name);
        service_result(fact.code)?;
        Ok(fact.id)
    }

    fn apply_encoding(&mut self, kind: EncodingKind, id: u16, application: EncodingApplication) -> Result<(), i32> {
        service_result(ffi::apply_alteration_encoding(self.0.as_mut(),
            matches!(kind, EncodingKind::Charset), id, matches!(application, EncodingApplication::Conversion)))
    }

    fn apply_scalar_option(&mut self, option: crate::scalar_table_option::Binding<'_>) -> Result<(), i32> {
        service_result(ffi::apply_alteration_scalar_option(self.0.as_mut(), &encode_scalar_table_option(option)))
    }

    fn apply_json_storage(&mut self, option: crate::storage_chunk::JsonStorage<'_>) -> Result<(), i32> {
        service_result(ffi::apply_alteration_json_storage(self.0.as_mut(), &encode_json_storage(option)))
    }

    fn register_constraint_action(&mut self) {
        ffi::register_alteration_constraint_action(self.0.as_mut())
    }

    fn existing_check_names(&self) -> Vec<Box<[u8]>> {
        ffi::existing_alteration_checks(self.0.as_ref().get_ref()).into_iter()
            .map(|name| name.text.into_boxed_slice()).collect()
    }

    fn generate_check_name(&mut self) -> Result<Box<[u8]>, i32> {
        let next = ffi::generate_alteration_check_name(self.0.as_ref().get_ref());
        service_result(next.code)?;
        Ok(next.name.into_boxed_slice())
    }

    fn add_check(&mut self, check: &crate::check_constraint::CheckConstraint<'_>) -> Result<(), i32> {
        service_result(ffi::apply_alteration_check(self.0.as_mut(), check.expression,
            &check.name, check.generated, check.enforced))
    }

    fn add_foreign_key(&mut self, key: &ForeignKeyDeclaration<'_>) -> Result<(), i32> {
        service_result(ffi::apply_alteration_foreign_key(self.0.as_mut(), &foreign_key_wire(key)))
    }

    fn drop_foreign_key(&mut self, name: &[u8]) -> Result<(), i32> {
        service_result(ffi::drop_alteration_foreign_key(self.0.as_mut(), name))
    }

    fn drop_check(&mut self, name: &[u8]) -> Result<bool, i32> {
        let result = ffi::drop_alteration_check(self.0.as_mut(), name);
        service_result(result.code)?;
        Ok(result.found)
    }

    fn set_check_enforcement(&mut self, name: &[u8], enforced: bool) -> Result<bool, i32> {
        let result = ffi::change_alteration_check_enforcement(self.0.as_mut(), name, enforced);
        service_result(result.code)?;
        Ok(result.found)
    }

    fn lookup_constraint(
        &self,
        name: &[u8],
        lookup: ConstraintLookup,
    ) -> Result<ConstraintMatches, i32> {
        let lookup = match lookup {
            ConstraintLookup::Drop => ffi::ConstraintLookupKind::Drop,
            ConstraintLookup::Enforcement => ffi::ConstraintLookupKind::Enforcement,
        };
        let facts = ffi::lookup_alteration_constraint(self.0.as_ref().get_ref(), name, lookup);
        service_result(facts.code)?;
        Ok(ConstraintMatches { check: facts.check, foreign_key: facts.foreign_key })
    }

    fn register_index_addition(&mut self) {
        ffi::register_alteration_index_addition(self.0.as_mut())
    }

    fn apply_index_mutation(&mut self, mutation: IndexMutation<'_>) -> Result<(), i32> {
        use ffi::{IndexMutationKind as Kind, PrimaryMutationKind as Primary};

        let mut bound = ffi::BoundIndexMutation {
            kind: Kind::Drop,
            name: &[],
            new_name: &[],
            visible: false,
            degree: 0,
        };
        match mutation {
            IndexMutation::Drop(name) => bound.name = name,
            IndexMutation::Rename { original, replacement } => {
                bound.kind = Kind::Rename;
                bound.name = original;
                bound.new_name = replacement;
            }
            IndexMutation::Visibility { name, visible } => {
                bound.kind = Kind::Visibility;
                bound.name = name;
                bound.visible = visible;
            }
            IndexMutation::Parallel { name, degree } => {
                bound.kind = Kind::Parallel;
                bound.name = name;
                bound.degree = degree.unwrap_or(0);
            }
            IndexMutation::SetPrimary { columns, replace } => {
                let primary = ffi::BoundPrimaryMutation {
                    kind: if replace { Primary::ReplacePrimary } else { Primary::AddPrimary },
                    columns: columns.into_iter().map(|text| ffi::IndexColumnName { text }).collect(),
                };
                return service_result(ffi::apply_alteration_primary_key(self.0.as_mut(), &primary));
            }
            IndexMutation::DropPrimary(mode) => {
                let primary = ffi::BoundPrimaryMutation {
                    kind: match mode {
                        PrimaryKeyDrop::Drop => Primary::DropPrimary,
                        PrimaryKeyDrop::Replacement => Primary::DropForReplacement,
                        PrimaryKeyDrop::UnsupportedCompound => Primary::DropInCompound,
                    },
                    columns: Vec::new(),
                };
                return service_result(ffi::apply_alteration_primary_key(self.0.as_mut(), &primary));
            }
        }
        service_result(ffi::apply_alteration_index_mutation(self.0.as_mut(), &bound))
    }

    fn apply_partition_change(&mut self, change: PartitionChange<'_>) -> Result<(), i32> {
        use ffi::PartitionChangeKind as Kind;
        let mut bound = ffi::BoundPartitionChange {
            kind: Kind::Repartition,
            partition: partition_wire(None),
            elements: Vec::new(),
            parent: &[],
            names: Vec::new(),
            exchange_name: &[],
            exchange_table: ffi::TableNameInput { table: &[], database: &[], has_database: false },
        };
        match change {
            PartitionChange::Repartition(definition) => {
                bound.partition = partition_wire(definition.as_ref());
            }
            PartitionChange::Add(elements) => {
                bound.kind = Kind::Add;
                bound.elements = partition_elements_wire(elements);
            }
            PartitionChange::AddSubpartition { parent, elements } => {
                bound.kind = Kind::AddSubpartition;
                bound.parent = parent;
                bound.elements = partition_elements_wire(elements);
            }
            PartitionChange::Remove { names, operation } => {
                bound.kind = match operation {
                    PartitionRemoval::Drop => Kind::Drop,
                    PartitionRemoval::DropSubpartition => Kind::DropSubpartition,
                    PartitionRemoval::Truncate => Kind::Truncate,
                    PartitionRemoval::TruncateSubpartition => Kind::TruncateSubpartition,
                };
                bound.names = names.into_iter().map(|text| ffi::PartitionNameInput { text }).collect();
            }
            PartitionChange::Exchange { name, table } => {
                bound.kind = Kind::Exchange;
                bound.exchange_name = name;
                bound.exchange_table = table_name_input(&table);
            }
        }
        service_result(ffi::apply_alteration_partition_change(self.0.as_mut(), &bound))
    }

    fn apply_column_declarations(
        &mut self,
        columns: sql_parser::AlterColumnDeclarationSyntax<'_>,
    ) -> Result<(), i32> {
        use ffi::AlterColumnDeclarationKind as Kind;
        use sql_parser::AlterColumnDeclarationSyntax as Syntax;

        let (kind, definitions, original, storage) = match columns {
            Syntax::Add { definitions, json_storage } => (Kind::Add, definitions, None, json_storage),
            Syntax::Modify(definitions) => (Kind::Modify, definitions, None, None),
            Syntax::Change { original, definition } => {
                (Kind::Change, std::slice::from_ref(definition), Some(original), None)
            }
        };
        let facts = ffi::read_alteration_column_facts(self.0.as_ref().get_ref(), kind == Kind::Modify);
        let database = &facts.name.database;
        let table = &facts.name.table;
        let original_name = original.map_or_else(
            || column_name_result(Err(crate::column_definition::ColumnNameError::Missing)),
            |name| bind_column_name(name, database, table),
        );
        let columns = definitions.iter().map(|node| {
            let definition = bind_column_declaration(node, database, table, facts.binding.options, facts.binding.context);
            let position = node.as_column_definition()
                .map_or(sql_parser::ColumnPosition::None, |syntax| syntax.position);
            ffi::PlannedAlterColumn {
                definition,
                position,
                relative_to: node.column_position_name().unwrap_or_default(),
            }
        }).collect();
        let plan = ffi::BoundAlterColumns {
            kind,
            session_status: facts.binding.code,
            original_name,
            columns,
            json_storage: storage.into_iter().map(|node| bind_json_storage(node, facts.chunk_limits)).collect(),
        };
        service_result(ffi::apply_alteration_columns(self.0.as_mut(), &plan))
    }

    fn register_column_drop(&mut self) -> Result<(), i32> {
        service_result(ffi::register_alteration_column_drop(self.0.as_mut()))
    }

    fn rename_column(&mut self, original: &Node, replacement: &Node) -> Result<(), i32> {
        let target = ffi::read_alteration_column_target(self.0.as_ref().get_ref());
        let original = bind_column_name(original, &target.database, &target.table);
        let replacement = bind_column_name(replacement, &target.database, &target.table);
        service_result(ffi::apply_alteration_column_rename(self.0.as_mut(), &original, &replacement))
    }

    fn change_column_default(&mut self, column: &Node, value: Option<&Node>) -> Result<(), i32> {
        let target = ffi::read_alteration_column_target(self.0.as_ref().get_ref());
        let column = bind_column_name(column, &target.database, &target.table);
        let value = value.map(|node| {
            bind_default_value(node, ffi::alteration_default_context(self.0.as_ref().get_ref()))
        });
        service_result(ffi::apply_alteration_column_default(self.0.as_mut(), &column, value.as_slice()))
    }

    fn force_columns(&mut self) -> Result<(), i32> {
        service_result(ffi::apply_alteration_force_columns(self.0.as_mut()))
    }

    fn check_skip_indexes(&mut self) -> Result<(), i32> {
        service_result(ffi::check_alteration_skip_indexes(self.0.as_mut()))
    }

    fn drop_column(&mut self, column: &Node) -> Result<(), i32> {
        let target = ffi::read_alteration_column_target(self.0.as_ref().get_ref());
        let column = bind_column_name(column, &target.database, &target.table);
        service_result(ffi::apply_alteration_drop_column(self.0.as_mut(), &column))
    }

    fn add_index(&mut self, syntax: TableIndexSyntax<'_>) -> Result<(), i32> {
        let placement = TableIndexPlacement::bind(&syntax);
        let index = ffi::BoundAlterIndex {
            form: index_form(syntax.kind),
            global: placement.global,
            local_with_partition: placement.local_with_partition,
            hash_method: syntax.method == IndexMethod::Hash,
            has_name: syntax.name.is_some(),
            name: syntax.name.unwrap_or_default(),
            columns: syntax.columns().map(|column| index_column_input(&column)).collect(),
            options: encode_index_options(crate::index_options::IndexOptions::bind(syntax.options, true)),
            has_partition: syntax.partition.is_some(),
            partition: bind_optional_partition(syntax.partition),
        };
        service_result(ffi::compile_alteration_add_index(self.0.as_mut(), &index))
    }

    fn column_visibility(&mut self) -> Result<VisibleColumns, i32> {
        let fact = ffi::alteration_column_visibility(self.0.as_mut());
        service_result(fact.code)?;
        Ok(VisibleColumns {
            visible: fact.visible,
            invisible: fact.invisible,
            hidden_generated: fact.hidden_generated,
        })
    }

    fn constraint_changes(&self) -> ConstraintChanges {
        let fact = ffi::alteration_constraint_changes(&self.0);
        ConstraintChanges {
            foreign_keys: fact.foreign_keys,
            checks_added_or_modified: fact.checks_added_or_modified,
        }
    }

    fn check_columns(&mut self) -> Result<(), i32> {
        use crate::table_alteration::{AlterDependencyError as Error, check_altered_generated_dependencies};
        use ffi::AlterDependencyDiagnostic as Diagnostic;

        let (diagnostic, name) = match check_altered_generated_dependencies(self) {
            Ok(()) => return Ok(()),
            Err(Error::Catalog(code)) => return Err(code),
            Err(Error::InvalidExpression | Error::QualifiedColumn) => (Diagnostic::Unexpected, &[][..]),
            Err(Error::MissingColumnName) => (Diagnostic::MissingColumnName, &[][..]),
            Err(Error::UnknownBuiltin) => (Diagnostic::UnknownBuiltin, &[][..]),
            Err(Error::DroppedColumn(name)) => (Diagnostic::DroppedColumn, name),
        };
        service_result(ffi::report_alter_dependency_error(diagnostic, name))
    }

    fn use_inplace_algorithm(&mut self) {
        ffi::use_alteration_inplace_algorithm(self.0.as_mut());
    }

    fn finalize_table_options(&mut self) -> Result<bool, i32> {
        let fact = ffi::finalize_alteration_options(self.0.as_mut());
        service_result(fact.code)?;
        Ok(fact.mock_parent)
    }

    fn pin_schema_dependencies(&mut self) -> Result<(), i32> {
        service_result(ffi::pin_alteration_dependencies(self.0.as_mut()))
    }

    fn apply_parallel_hint(&mut self, hint: ParallelHint) -> Result<(), i32> {
        service_result(ffi::apply_alteration_parallel_hint(self.0.as_mut(), hint.into()))
    }

    fn finish_definition(&mut self) -> Result<(), i32> {
        service_result(ffi::finish_alteration_definition(self.0.as_mut()))
    }
}

impl crate::table_alteration::AlterDependencyCatalog for AlterDefinitionWire<'_> {
    type Error = i32;

    fn count(&self) -> Result<usize, i32> {
        let facts = ffi::read_alter_dependency_count(self.0.as_ref().get_ref());
        service_result(facts.code).map(|()| facts.count)
    }

    fn column(&self, slot: usize) -> Result<crate::table_alteration::AlterDependencyColumn<'_>, i32> {
        use crate::table_alteration::AlterDependencyColumn;
        use ffi::AlterDependencyKind as Kind;

        let column = ffi::read_alter_dependency_column(self.0.as_ref().get_ref(), slot);
        service_result(column.code)?;
        Ok(match column.kind {
            Kind::Drop => AlterDependencyColumn::Drop(column.text),
            Kind::Generated => AlterDependencyColumn::Generated(column.text),
            _ => AlterDependencyColumn::Other,
        })
    }

    fn inspect(&self, source: &[u8]) -> Result<sql_parser::ExpressionInfo, i32> {
        let inspected = ffi::inspect_alter_generated_expression(self.0.as_ref().get_ref(), source);
        service_result(inspected.code).map(|()| inspected.info)
    }

    fn builtin_exists(&self, name: &[u8]) -> bool {
        ffi::alter_generated_builtin_exists(name)
    }
}

struct TableAlterationBinding(Result<Option<TableAlteration>, AlterBindError<i32>>);

fn bind_table_alteration(
    statement: &Node,
    compiler: Pin<&mut ffi::AlterTableCompileAdapter>,
    compressors: &[ffi::TableCompressorName<'_>],
) -> Box<TableAlterationBinding> {
    Box::new(TableAlterationBinding(TableAlteration::bind(
        statement,
        &mut AlterDefinitionWire(compiler),
        compressors.iter().map(|name| name.text),
    )))
}

impl TableAlterationBinding {
    fn alteration_status(&self) -> ffi::AlterDefinitionStatus {
        use ffi::AlterDefinitionStatus as Status;
        use crate::check_constraint::CheckError;
        match &self.0 {
            Ok(Some(_)) => Status::Bound,
            Ok(None) => Status::NotAlterTable,
            Err(AlterBindError::Compiler(_) | AlterBindError::Check(CheckError::NameService(_))) => Status::CompilerError,
            Err(AlterBindError::Check(CheckError::EmptyName)) => Status::EmptyCheckName,
            Err(AlterBindError::Check(CheckError::LongName)) => Status::LongCheckName,
            Err(AlterBindError::Check(CheckError::DuplicateName(_))) => Status::DuplicateCheckName,
            Err(AlterBindError::ConstraintName(kind, _)) => match kind {
                ConstraintNameError::AmbiguousDrop => Status::AmbiguousConstraintDrop,
                ConstraintNameError::AmbiguousEnforcement => Status::AmbiguousConstraintEnforcement,
                ConstraintNameError::UnsupportedEnforcement => Status::UnsupportedConstraintEnforcement,
                ConstraintNameError::Missing => Status::MissingConstraint,
                ConstraintNameError::MissingCheck => Status::MissingCheck,
            },
            Err(AlterBindError::UnknownClause) => Status::UnknownClause,
            Err(AlterBindError::ColumnsAndPartitions) => Status::ColumnsAndPartitions,
            Err(AlterBindError::InvisibleColumnsOnly) => Status::InvisibleColumnsOnly,
            Err(AlterBindError::ForeignKeyWithOtherActions) => Status::ForeignKeyWithOtherActions,
            Err(AlterBindError::CheckWithOtherActions) => Status::CheckWithOtherActions,
            Err(AlterBindError::RenameToMockParentWithOtherActions) => {
                Status::RenameToMockParentWithOtherActions
            }
        }
    }

    fn alteration_compiler_code(&self) -> i32 {
        match self.0 {
            Err(AlterBindError::Compiler(code) |
                AlterBindError::Check(crate::check_constraint::CheckError::NameService(code))) => code,
            _ => ERR_UNEXPECTED,
        }
    }

    fn alteration_constraint_name(&self) -> &[u8] {
        match &self.0 {
            Err(AlterBindError::ConstraintName(_, name) |
                AlterBindError::Check(crate::check_constraint::CheckError::DuplicateName(name))) => name,
            _ => &[],
        }
    }

    fn alteration_database(&self) -> &[u8] {
        match &self.0 {
            Ok(Some(command)) => &command.name.database,
            _ => &[],
        }
    }

    fn alteration_table(&self) -> &[u8] {
        match &self.0 {
            Ok(Some(command)) => &command.name.table,
            _ => &[],
        }
    }

    fn execute_table_alteration(&self, ctx: Pin<&mut ffi::AlterTableExecutionAdapter>) -> i32 {
        let Ok(Some(command)) = &self.0 else {
            return ERR_UNEXPECTED;
        };
        match command.execute(&mut AlterTableServiceWire(ctx)) {
            Ok(()) => 0,
            Err(AlterationError::Service(code)) => code,
            Err(_) => ERR_UNEXPECTED,
        }
    }
}

struct TableDefinitionWire<'a>(Pin<&'a mut ffi::CreateTableCompileAdapter>);

struct TableElementOrder(Vec<(usize, TableElementEffect)>);

struct TableElementWire<'a>(Pin<&'a mut ffi::CreateTableElementWriter>);

impl From<ffi::PrimaryKeyTypeFacts> for crate::primary_key::TypeFacts {
    fn from(facts: ffi::PrimaryKeyTypeFacts) -> Self {
        Self {
            forbid_lob: facts.forbid_lob,
            extension: facts.extension,
            json: facts.json,
            geometry: facts.geometry,
            collection: facts.collection,
            generated: facts.generated,
        }
    }
}

impl From<crate::primary_key::Diagnostic> for ffi::PrimaryKeyDiagnostic {
    fn from(error: crate::primary_key::Diagnostic) -> Self {
        use crate::primary_key::Diagnostic;
        match error {
            Diagnostic::WrongType => Self::WrongType,
            Diagnostic::Json => Self::Json,
            Diagnostic::Spatial => Self::Spatial,
            Diagnostic::Generated => Self::Generated,
            Diagnostic::Duplicate => Self::Duplicate,
            Diagnostic::TooMany => Self::TooMany,
            Diagnostic::TooLong => Self::TooLong,
            Diagnostic::WrongLength => Self::WrongLength,
            Diagnostic::Nullable => Self::Nullable,
        }
    }
}

impl From<crate::primary_key::AlterDiagnostic> for ffi::PrimaryChangeDiagnostic {
    fn from(error: crate::primary_key::AlterDiagnostic) -> Self {
        use crate::primary_key::AlterDiagnostic;
        match error {
            AlterDiagnostic::AlreadyExists => Self::AlreadyExists,
            AlterDiagnostic::MissingPrimary => Self::MissingPrimary,
            AlterDiagnostic::HeapDrop => Self::HeapDrop,
            AlterDiagnostic::ImplicitPartitionKey => Self::ImplicitPartitionKey,
            AlterDiagnostic::CompoundDrop => Self::CompoundDrop,
            AlterDiagnostic::VectorExtraInfo => Self::VectorExtraInfo,
            AlterDiagnostic::MissingColumn => Self::MissingColumn,
            AlterDiagnostic::IndexLimit => Self::IndexLimit,
            AlterDiagnostic::ForeignKey => Self::ForeignKey,
            AlterDiagnostic::MissingReplacementKey => Self::MissingReplacementKey,
        }
    }
}

impl ffi::PrimaryKeyCatalogBool {
    fn into_result(self) -> Result<bool, i32> {
        service_result(self.code)?;
        Ok(self.value)
    }
}

struct AlterPrimaryWire<'a>(Pin<&'a mut ffi::AlterPrimaryKeyWriter>);

impl crate::primary_key::AlterWriter for AlterPrimaryWire<'_> {
    type Error = i32;

    fn has_vector_extra_info(&self) -> Result<bool, i32> {
        ffi::read_alteration_primary_vector_info(&self.0).into_result()
    }

    fn begin_key(&mut self, replace: bool) -> Result<(), i32> {
        service_result(ffi::begin_alteration_primary_key(self.0.as_mut(), replace))
    }

    fn prepare_member(&mut self, name: &[u8]) -> Result<Option<crate::primary_key::AlterMember>, i32> {
        let member = ffi::prepare_alteration_primary_member(self.0.as_mut(), name);
        service_result(member.code)?;
        Ok(member.exists.then_some(crate::primary_key::AlterMember {
            column_type: member.column_type.into(),
            duplicate: member.duplicate,
        }))
    }

    fn append_member(&mut self) -> Result<(), i32> {
        service_result(ffi::append_alteration_primary_member(self.0.as_mut()))
    }

    fn submit_key(&mut self) -> Result<(), i32> {
        service_result(ffi::submit_alteration_primary_key(self.0.as_mut()))
    }

    fn drop_key(&mut self) -> Result<(), i32> {
        service_result(ffi::submit_alteration_primary_drop(self.0.as_mut()))
    }
}

fn bind_alteration_primary_key(
    writer: Pin<&mut ffi::AlterPrimaryKeyWriter>,
    mutation: &ffi::BoundPrimaryMutation<'_>,
) -> i32 {
    use crate::primary_key::{self, AlterAction, AlterError};
    use ffi::PrimaryMutationKind as Kind;

    let action = match mutation.kind {
        Kind::AddPrimary => AlterAction::Add,
        Kind::ReplacePrimary => AlterAction::Replace,
        Kind::DropPrimary => AlterAction::Drop,
        Kind::DropForReplacement => AlterAction::DropForReplacement,
        Kind::DropInCompound => AlterAction::DropInCompound,
        _ => return ERR_UNEXPECTED,
    };
    let facts = ffi::read_alteration_primary_facts(&writer);
    if facts.code != 0 {
        return facts.code;
    }
    let context = primary_key::AlterContext {
        with_primary: facts.with_primary,
        without_primary: facts.without_primary,
        heap: facts.heap,
        implicit_partition_key: facts.implicit_partition_key,
        max_columns: facts.max_columns,
    };
    let mut writer = AlterPrimaryWire(writer);
    match primary_key::alter(context, action, mutation.columns.iter().map(|column| column.text), &mut writer) {
        Ok(()) => 0,
        Err(AlterError::Service(code)) => code,
        Err(AlterError::Column(error)) => ffi::report_alteration_primary_column_error(&writer.0, error.into()),
        Err(AlterError::Operation(error)) => ffi::report_alteration_primary_error(&writer.0, error.into()),
    }
}

impl crate::primary_key::ExecutionCatalog for ffi::PrimaryKeyExecutionCatalog {
    type Error = i32;

    fn has_vector_extra_info(&self) -> Result<bool, i32> {
        ffi::read_execution_primary_vector_info(self).into_result()
    }

    fn foreign_key(&self, index: usize) -> crate::primary_key::ForeignKey {
        let fact = ffi::read_execution_primary_foreign_key(self, index);
        crate::primary_key::ForeignKey {
            references_table: fact.references_table,
            child_columns: fact.child_columns,
        }
    }

    fn child_column_is_rowkey(&self, foreign_key: usize, column: usize) -> Result<bool, i32> {
        ffi::read_execution_primary_child_rowkey(self, foreign_key, column).into_result()
    }
}

impl TryFrom<ffi::PrimaryExecutionAction> for crate::primary_key::ChangeAction {
    type Error = ();

    fn try_from(action: ffi::PrimaryExecutionAction) -> Result<Self, ()> {
        use ffi::PrimaryExecutionAction as Action;
        match action {
            Action::Add => Ok(Self::Add),
            Action::Replace => Ok(Self::Replace),
            Action::Drop => Ok(Self::Drop),
            _ => Err(()),
        }
    }
}

fn validate_primary_key_execution(
    action: ffi::PrimaryExecutionAction,
    facts: ffi::PrimaryExecutionFacts,
    catalog: &ffi::PrimaryKeyExecutionCatalog,
) -> ffi::PrimaryExecutionCheck {
    use crate::primary_key::{self, AlterError, ChangeAction as Action, ExecutionChange};
    use ffi::PrimaryChangeDiagnostic as Diagnostic;

    let from_service = |code| ffi::PrimaryExecutionCheck { code, diagnostic: Diagnostic::Allowed };
    let Ok(action) = Action::try_from(action) else {
        return from_service(ERR_UNEXPECTED);
    };
    let change = match action {
        Action::Add => ExecutionChange::Add {
            with_primary: facts.changed_with_primary,
            indexes: facts.indexes,
            index_limit: facts.index_limit,
            auxiliary_tables: facts.auxiliary_tables,
            auxiliary_limit: facts.auxiliary_limit,
        },
        Action::Replace => ExecutionChange::Replace {
            without_primary: facts.changed_without_primary,
        },
        Action::Drop => ExecutionChange::Drop {
            without_primary: facts.original_without_primary,
            implicit_partition_key: facts.original_implicit_partition_key,
            foreign_keys: facts.foreign_keys,
        },
    };
    match primary_key::validate_execution(change, catalog) {
        Ok(()) => from_service(0),
        Err(AlterError::Service(code)) => from_service(code),
        Err(AlterError::Column(_)) => from_service(ERR_UNEXPECTED),
        Err(AlterError::Operation(error)) => ffi::PrimaryExecutionCheck { code: 0, diagnostic: error.into() },
    }
}

fn native_stored_check_kind(kind: ffi::StoredCheckKind) -> Option<crate::check_constraint::StoredKind> {
    use crate::check_constraint::StoredKind;
    match kind {
        ffi::StoredCheckKind::Check => Some(StoredKind::Check),
        ffi::StoredCheckKind::NotNull => Some(StoredKind::NotNull),
        ffi::StoredCheckKind::Other => Some(StoredKind::Other),
        _ => None,
    }
}

impl From<crate::schema_dependency::Kind> for ffi::SchemaDependencyKind {
    fn from(kind: crate::schema_dependency::Kind) -> Self {
        use crate::schema_dependency::Kind;
        match kind {
            Kind::Table => Self::Table,
            Kind::MockParent => Self::MockParent,
            Kind::Unsupported => Self::Unsupported,
        }
    }
}

struct SchemaChangeWire<'a>(Pin<&'a mut ffi::SchemaChangeCatalog>);

impl crate::serial_create::SchemaChange for SchemaChangeWire<'_> {
    type Error = i32;

    fn check_ready(&mut self) -> Result<(), i32> {
        service_result(ffi::check_schema_change_ready(self.0.as_mut()))
    }

    fn initialize(&mut self) -> Result<(), i32> {
        service_result(ffi::initialize_schema_change(self.0.as_mut()))
    }

    fn local_schema_version(&mut self) -> Result<i64, i32> {
        let version = ffi::read_schema_change_version(self.0.as_mut());
        service_result(version.code).map(|()| version.version)
    }

    fn begin(&mut self, schema_version: i64) -> Result<(), i32> {
        service_result(ffi::start_schema_change(self.0.as_mut(), schema_version))
    }

    fn check_schemas(&mut self) -> Result<(), i32> {
        service_result(ffi::check_schema_change(self.0.as_mut()))
    }

    fn generate_schemas(&mut self) -> Result<(), i32> {
        service_result(ffi::generate_schema_change(self.0.as_mut()))
    }

    fn write_schemas(&mut self) -> Result<(), i32> {
        service_result(ffi::write_schema_change(self.0.as_mut()))
    }

    fn transaction_started(&self) -> bool {
        ffi::schema_change_started(&self.0)
    }

    fn before_commit(&mut self) -> Result<(), i32> {
        service_result(ffi::before_schema_change_commit(self.0.as_mut()))
    }

    fn end(&mut self, commit: bool) -> Result<(), i32> {
        service_result(ffi::end_schema_change(self.0.as_mut(), commit))
    }

    fn publish(&mut self) -> Result<(), i32> {
        service_result(ffi::publish_schema_change(self.0.as_mut()))
    }

    fn adjust_result(&mut self, result: Result<(), i32>) -> Result<(), i32> {
        service_result(ffi::adjust_schema_change_result(self.0.as_mut(), result.err().unwrap_or_default()))
    }
}

fn execute_serial_schema_change(catalog: Pin<&mut ffi::SchemaChangeCatalog>) -> i32 {
    crate::serial_create::execute_schema_change(&mut SchemaChangeWire(catalog))
        .err()
        .unwrap_or_default()
}

struct SchemaDependencyWire<'a>(Pin<&'a mut ffi::SchemaDependencyCatalog>);

impl crate::schema_dependency::Versions for SchemaDependencyWire<'_> {
    type Error = i32;

    fn dependency(&self, slot: usize) -> crate::schema_dependency::Dependency {
        use crate::schema_dependency::{Dependency, Kind};
        use ffi::SchemaDependencyKind as Wire;
        let row = ffi::read_schema_dependency(&self.0, slot);
        let kind = match row.kind {
            Wire::Table => Kind::Table,
            Wire::MockParent => Kind::MockParent,
            _ => Kind::Unsupported,
        };
        Dependency { kind, id: row.id, version: row.version }
    }

    fn load(&mut self, kind: crate::schema_dependency::Kind, ids: &[u64]) -> Result<usize, i32> {
        let result = ffi::load_schema_dependency_versions(self.0.as_mut(), kind.into(), ids);
        service_result(result.code).map(|()| result.count)
    }

    fn version(&self, kind: crate::schema_dependency::Kind, slot: usize) -> crate::schema_dependency::Version {
        let row = ffi::read_schema_dependency_version(&self.0, kind.into(), slot);
        crate::schema_dependency::Version { id: row.id, version: row.version }
    }
}

impl crate::schema_dependency::CreateTableCatalog for SchemaDependencyWire<'_> {
    fn foreign_key_parent(&self, slot: usize) -> crate::schema_dependency::ForeignKeyParent {
        let parent = ffi::read_create_foreign_key_parent(&self.0, slot);
        crate::schema_dependency::ForeignKeyParent { id: parent.id, mock: parent.mock }
    }

    fn load_mock_parent(&mut self, id: u64) -> Result<Option<usize>, i32> {
        let result = ffi::load_replaced_mock_children(self.0.as_mut(), id);
        service_result(result.code).map(|()| result.present.then_some(result.count))
    }

    fn mock_child_exists(&mut self, slot: usize) -> Result<bool, i32> {
        let result = ffi::read_replaced_mock_child(self.0.as_mut(), slot);
        service_result(result.code).map(|()| result.present)
    }
}

fn schema_dependency_result(
    result: Result<(), crate::schema_dependency::DependencyError<i32>>,
) -> ffi::SchemaDependencyResult {
    use crate::schema_dependency::DependencyError;
    use ffi::SchemaDependencyStatus as Status;

    let (status, code) = match result {
        Ok(()) => (Status::Valid, 0),
        Err(DependencyError::Service(code)) => (Status::ServiceError, code),
        Err(DependencyError::Allocation) => (Status::Allocation, 0),
        Err(DependencyError::Unsupported) => (Status::Unsupported, 0),
        Err(DependencyError::Conflict) => (Status::Conflict, 0),
        Err(DependencyError::MissingMockParent) => (Status::MissingMockParent, 0),
    };
    ffi::SchemaDependencyResult { status, code }
}

impl crate::schema_dependency::ViewVersions for SchemaDependencyWire<'_> {
    type Error = i32;

    fn reference(&self, slot: usize) -> crate::schema_dependency::ViewReference {
        use crate::schema_dependency::{ViewReference, ViewReferenceKind as Kind};
        use ffi::ViewReferenceType as Wire;

        let entry = ffi::read_view_reference(&self.0, slot);
        let kind = match entry.kind {
            Wire::TableOrView => Kind::TableOrView,
            Wire::RoutineOrPackage => Kind::RoutineOrPackage,
            _ => Kind::Unsupported,
        };
        ViewReference { id: entry.id, kind, internal_pl: entry.internal_pl }
    }

    fn load_table_versions(&mut self, ids: &[u64]) -> Result<usize, i32> {
        use crate::schema_dependency::{Kind, Versions};
        self.load(Kind::Table, ids)
    }

    fn table_version(&self, slot: usize) -> i64 {
        use crate::schema_dependency::{Kind, Versions};
        self.version(Kind::Table, slot).version
    }
}

fn check_create_view_dependencies(
    catalog: Pin<&mut ffi::SchemaDependencyCatalog>, dependencies: usize, references: usize,
    max_version: i64,
) -> ffi::SchemaDependencyResult {
    schema_dependency_result(crate::schema_dependency::check_create_view(
        &mut SchemaDependencyWire(catalog), dependencies, references, max_version,
    ))
}

fn check_create_table_dependencies(
    catalog: Pin<&mut ffi::SchemaDependencyCatalog>, dependencies: usize, foreign_keys: usize,
    replace_mock: bool, replacement_id: u64,
) -> ffi::SchemaDependencyResult {
    schema_dependency_result(crate::schema_dependency::check_create_table(
        &mut SchemaDependencyWire(catalog), dependencies, foreign_keys,
        replace_mock.then_some(replacement_id),
    ))
}

struct ActiveDatabaseWire<'a>(Pin<&'a mut ffi::ActiveDdlDatabaseCatalog>);

impl crate::create_catalog::ActiveDatabase for ActiveDatabaseWire<'_> {
    type Error = i32;

    fn lookup(&mut self) -> Result<Option<crate::create_catalog::DatabaseEntry>, i32> {
        let entry = ffi::lookup_active_ddl_database(self.0.as_mut());
        service_result(entry.code)?;
        Ok(entry.present.then_some(crate::create_catalog::DatabaseEntry {
            id: entry.id, recycle_bin: entry.recycle_bin,
        }))
    }

    fn recycled(&mut self, id: u64) -> Result<Option<bool>, i32> {
        let state = ffi::read_active_ddl_database(self.0.as_mut(), id);
        service_result(state.code).map(|()| state.present.then_some(state.recycled))
    }
}

fn resolve_active_ddl_database(catalog: Pin<&mut ffi::ActiveDdlDatabaseCatalog>) -> ffi::ActiveDdlDatabaseResult {
    use crate::create_catalog::{active_database, DatabaseError};
    use ffi::ActiveDdlDatabaseStatus as Status;
    let (status, code, id) = match active_database(&mut ActiveDatabaseWire(catalog)) {
        Ok(id) => (Status::Found, 0, id),
        Err(DatabaseError::Service(code)) => (Status::ServiceError, code, 0),
        Err(DatabaseError::Missing) => (Status::Missing, 0, 0),
        Err(DatabaseError::Recycled) => (Status::Recycled, 0, 0),
    };
    ffi::ActiveDdlDatabaseResult { status, code, id }
}

impl From<crate::create_catalog::CopySide> for ffi::CreateLikeSide {
    fn from(side: crate::create_catalog::CopySide) -> Self {
        match side {
            crate::create_catalog::CopySide::Source => Self::Source,
            crate::create_catalog::CopySide::Destination => Self::Destination,
        }
    }
}

struct LikeCatalogWire<'a>(Pin<&'a mut ffi::CreateLikeCatalog>);

impl crate::create_catalog::CopyCatalog for LikeCatalogWire<'_> {
    type Error = i32;

    fn database(&mut self, side: crate::create_catalog::CopySide) -> Result<u64, crate::create_catalog::DatabaseError<i32>> {
        let catalog = ffi::create_like_database_catalog(self.0.as_mut(), side.into());
        crate::create_catalog::active_database(&mut ActiveDatabaseWire(catalog))
    }

    fn table(&mut self, side: crate::create_catalog::CopySide, database: u64) -> Result<Option<crate::create_catalog::OccupiedTable>, i32> {
        let table = ffi::lookup_create_like_table(self.0.as_mut(), side.into(), database);
        service_result(table.code)?;
        Ok(table.present.then_some(crate::create_catalog::OccupiedTable { id: table.id, version: table.version }))
    }

    fn source(&mut self, id: u64) -> Result<Option<crate::create_catalog::CopySource>, i32> {
        let source = ffi::read_create_like_source(self.0.as_mut(), id);
        service_result(source.code)?;
        Ok(source.present.then_some(crate::create_catalog::CopySource {
            recycled: source.recycled, base_table: source.base_table, internal: source.internal,
        }))
    }
}

fn admit_create_like(catalog: Pin<&mut ffi::CreateLikeCatalog>, if_not_exists: bool) -> ffi::CreateLikeResult {
    use crate::create_catalog::{admit_copy, CopyError, DatabaseError};
    use ffi::{CreateLikeSide, CreateLikeStatus as Status};
    let mut result = ffi::CreateLikeResult {
        status: Status::Ready, code: 0, side: CreateLikeSide::Source,
        database: 0, has_existing: false, existing_id: 0, existing_version: 0,
    };
    result.status = match admit_copy(&mut LikeCatalogWire(catalog), if_not_exists) {
        Ok(id) => {
            result.database = id;
            Status::Ready
        }
        Err(CopyError::Service(code) | CopyError::Database(_, DatabaseError::Service(code))) => {
            result.code = code;
            Status::ServiceError
        }
        Err(CopyError::Database(side, DatabaseError::Missing)) => {
            result.side = side.into();
            Status::MissingDatabase
        }
        Err(CopyError::Database(_, DatabaseError::Recycled) | CopyError::RecycledSource) => Status::Recycled,
        Err(CopyError::MissingSource) => Status::MissingSource,
        Err(CopyError::InconsistentSource) => Status::InconsistentSource,
        Err(CopyError::WrongSourceType) => Status::WrongSource,
        Err(CopyError::Occupied(table)) => {
            if let Some(table) = table {
                result.has_existing = true;
                result.existing_id = table.id;
                result.existing_version = table.version;
            }
            Status::Occupied
        }
    };
    result
}

struct ViewNameCatalogWire<'a>(Pin<&'a mut ffi::ViewNameCatalog>);

impl crate::create_catalog::ViewNameCatalog for ViewNameCatalogWire<'_> {
    type Error = i32;

    fn has_mock_parent(&mut self) -> Result<bool, i32> {
        let found = ffi::lookup_view_mock_parent(self.0.as_mut());
        service_result(found.code)?;
        Ok(found.present)
    }

    fn existing_target(&mut self) -> Result<Option<(u64, crate::create_catalog::ViewTargetKind)>, i32> {
        use crate::create_catalog::ViewTargetKind;

        let target = ffi::lookup_view_target(self.0.as_mut());
        service_result(target.code)?;
        let kind = match target.kind {
            ffi::ViewTargetKind::UserView => ViewTargetKind::UserView,
            ffi::ViewTargetKind::SystemView => ViewTargetKind::SystemView,
            _ => ViewTargetKind::Other,
        };
        Ok(target.present.then_some((target.id, kind)))
    }

    fn may_replace_system_view(&self) -> bool {
        ffi::may_replace_system_view(self.0.as_ref().get_ref())
    }
}

fn admit_create_view_name(
    catalog: Pin<&mut ffi::ViewNameCatalog>,
    allow_replacement: bool,
    require_existing: bool,
) -> ffi::ViewNameResult {
    use crate::create_catalog::{admit_view_name, ViewNameError};
    use ffi::ViewNameStatus as Status;

    let result = admit_view_name(
        &mut ViewNameCatalogWire(catalog),
        allow_replacement,
        require_existing,
    );
    let (status, code, existing) = match result {
        Ok(existing) => (Status::Ready, 0, existing),
        Err(ViewNameError::Service(code)) => (Status::ServiceError, code, None),
        Err(ViewNameError::Occupied) => (Status::Occupied, 0, None),
        Err(ViewNameError::Missing) => (Status::Missing, 0, None),
        Err(ViewNameError::WrongObject) => (Status::WrongObject, 0, None),
        Err(ViewNameError::SystemViewDisabled) => (Status::SystemViewDisabled, 0, None),
    };
    ffi::ViewNameResult {
        status,
        code,
        has_existing: existing.is_some(),
        id: existing.unwrap_or_default(),
    }
}

struct ViewGenerationWire<'a>(Pin<&'a mut ffi::ViewGenerationCatalog>);

impl crate::view_generation::ViewGenerationCatalog for ViewGenerationWire<'_> {
    type Error = i32;

    fn allocate_identity(&mut self) -> Result<u64, i32> {
        let identity = ffi::allocate_view_identity(self.0.as_mut());
        service_result(identity.code).map(|()| identity.id)
    }

    fn stage_view(&mut self, id: u64) -> Result<(), i32> {
        service_result(ffi::stage_view_schema(self.0.as_mut(), id))
    }

    fn expand_definition(&mut self) -> Result<(), i32> {
        service_result(ffi::expand_view_definition(self.0.as_mut()))
    }

    fn load_privileges(&mut self, original: u64) -> Result<usize, i32> {
        let privileges = ffi::load_view_privileges(self.0.as_mut(), original);
        service_result(privileges.code).map(|()| privileges.count)
    }

    fn stage_privilege(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::stage_view_privilege(self.0.as_mut(), slot))
    }

    fn trigger_count(&self) -> usize {
        ffi::view_trigger_count(&self.0)
    }

    fn load_trigger(&mut self, slot: usize) -> Result<crate::view_generation::ReplacementTrigger, i32> {
        use crate::view_generation::ReplacementTrigger as State;
        use ffi::ViewTriggerState as Wire;

        let trigger = ffi::load_view_trigger(self.0.as_mut(), slot);
        service_result(trigger.code)?;
        Ok(match trigger.state {
            Wire::Live => State::Live,
            Wire::Recycled => State::Recycled,
            _ => State::Missing,
        })
    }

    fn stage_trigger(&mut self) -> Result<(), i32> {
        service_result(ffi::stage_view_trigger(self.0.as_mut()))
    }

    fn dependent_count(&self) -> usize {
        ffi::view_dependent_count(&self.0)
    }

    fn dependent_view_id(&self, slot: usize) -> Option<u64> {
        let dependent = ffi::view_dependent_id(&self.0, slot);
        dependent.present.then_some(dependent.id)
    }

    fn load_dependent_view(&mut self, id: u64) -> Result<crate::view_generation::DependentView, i32> {
        use crate::view_generation::DependentView as State;
        use ffi::ViewDependentState as Wire;

        let view = ffi::load_dependent_view(self.0.as_mut(), id);
        service_result(view.code)?;
        Ok(match view.state {
            Wire::Live => State::Live,
            Wire::Invalid => State::Invalid,
            _ => State::Missing,
        })
    }

    fn stage_dependent_view(&mut self) -> Result<(), i32> {
        service_result(ffi::stage_dependent_view(self.0.as_mut()))
    }
}

fn generate_view_schema(
    catalog: Pin<&mut ffi::ViewGenerationCatalog>, replacing: bool, original_id: u64,
) -> ffi::ViewGenerationResult {
    use crate::view_generation::{generate_view, ViewGenerationError as Error};
    use ffi::ViewGenerationStatus as Status;

    let (status, code) = match generate_view(
        &mut ViewGenerationWire(catalog),
        replacing.then_some(original_id),
    ) {
        Ok(()) => (Status::Ready, 0),
        Err(Error::Service(code)) => (Status::ServiceError, code),
        Err(Error::Conflict) => (Status::Conflict, 0),
        Err(Error::RecycledTrigger) => (Status::RecycledTrigger, 0),
    };
    ffi::ViewGenerationResult { status, code }
}

struct ViewPersistenceWire<'a>(Pin<&'a mut ffi::ViewPersistenceCatalog>);

impl crate::view_persistence::ViewPersistenceCatalog for ViewPersistenceWire<'_> {
    type Error = i32;

    fn trigger_count(&mut self) -> Result<usize, i32> {
        let result = ffi::view_write_trigger_count(&self.0);
        service_result(result.code).map(|()| result.count)
    }

    fn remove_trigger(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::remove_view_trigger(self.0.as_mut(), slot))
    }

    fn dependent_count(&mut self) -> Result<usize, i32> {
        let result = ffi::view_write_dependent_count(&self.0);
        service_result(result.code).map(|()| result.count)
    }

    fn invalidate_dependent(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::invalidate_view_dependent(self.0.as_mut(), slot))
    }

    fn old_privilege_count(&mut self) -> Result<usize, i32> {
        let result = ffi::view_write_old_privilege_count(&self.0);
        service_result(result.code).map(|()| result.count)
    }

    fn remove_privilege(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::remove_view_privilege(self.0.as_mut(), slot))
    }

    fn remove_original(&mut self) -> Result<(), i32> {
        service_result(ffi::remove_original_view(self.0.as_mut()))
    }

    fn create_view(&mut self) -> Result<(), i32> {
        service_result(ffi::create_catalog_view(self.0.as_mut()))
    }

    fn new_dependency_count(&mut self) -> Result<usize, i32> {
        let result = ffi::view_write_dependency_count(&self.0);
        service_result(result.code).map(|()| result.count)
    }

    fn insert_dependency(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::insert_view_dependency(self.0.as_mut(), slot))
    }

    fn new_privilege_count(&mut self) -> Result<usize, i32> {
        let result = ffi::view_write_new_privilege_count(&self.0);
        service_result(result.code).map(|()| result.count)
    }

    fn retarget_privilege(&mut self, slot: usize) -> crate::view_persistence::PrivilegeGroups {
        let groups = ffi::retarget_view_privilege(self.0.as_mut(), slot);
        crate::view_persistence::PrivilegeGroups { grantable: groups.grantable, plain: groups.plain }
    }

    fn restore_privilege(
        &mut self, slot: usize, option: crate::view_persistence::PrivilegeOption,
    ) -> Result<(), i32> {
        let grantable = option == crate::view_persistence::PrivilegeOption::Grantable;
        service_result(ffi::restore_view_privilege(self.0.as_mut(), slot, grantable))
    }

    fn definition_has_errors(&mut self) -> Result<bool, i32> {
        let result = ffi::view_definition_state(&self.0);
        service_result(result.code).map(|()| result.has_errors)
    }

    fn last_schema_version(&mut self) -> Result<i64, i32> {
        let result = ffi::view_catalog_last_version(self.0.as_mut());
        service_result(result.code).map(|()| result.version)
    }

    fn record_original_version(&mut self, version: i64) -> Result<(), i32> {
        service_result(ffi::record_view_original_version(self.0.as_mut(), version))
    }
}

fn persist_view_schema(
    catalog: Pin<&mut ffi::ViewPersistenceCatalog>, replacing: bool,
) -> ffi::ViewPersistenceResult {
    use crate::view_persistence::{persist_view, ViewPersistenceError as Error};
    use ffi::ViewPersistenceStatus as Status;

    let (status, code) = match persist_view(&mut ViewPersistenceWire(catalog), replacing) {
        Ok(()) => (Status::Ready, 0),
        Err(Error::Service(code)) => (Status::ServiceError, code),
        Err(Error::InvalidDefinition) => (Status::InvalidDefinition, 0),
        Err(Error::InvalidSchemaVersion) => (Status::InvalidSchemaVersion, 0),
    };
    ffi::ViewPersistenceResult { status, code }
}

fn prefetch_slot(subject: crate::create_catalog::Subject) -> usize {
    use crate::create_catalog::Subject;
    match subject {
        Subject::Child => usize::MAX,
        Subject::Parent(slot) => slot,
    }
}

struct CreatePrefetchWire<'a>(Pin<&'a mut ffi::CreatePrefetchCatalog>);

impl crate::create_catalog::CatalogPrefetch for CreatePrefetchWire<'_> {
    type Error = i32;

    fn database_id(&mut self, subject: crate::create_catalog::Subject) -> Result<Option<u64>, i32> {
        let result = ffi::read_prefetch_database_id(self.0.as_mut(), prefetch_slot(subject));
        service_result(result.code).map(|()| result.present.then_some(result.id))
    }

    fn database_recycled(&mut self, database: u64) -> Result<Option<bool>, i32> {
        let result = ffi::read_prefetch_database_state(self.0.as_mut(), database);
        service_result(result.code).map(|()| result.present.then_some(result.recycled))
    }

    fn table(&mut self, subject: crate::create_catalog::Subject, database: u64)
        -> Result<Option<crate::create_catalog::Table>, i32>
    {
        let result = ffi::read_prefetch_table(self.0.as_mut(), prefetch_slot(subject), database);
        service_result(result.code).map(|()| result.present.then_some(crate::create_catalog::Table {
            id: result.id,
            version: result.version,
            internal: result.internal,
            temporary: result.temporary,
        }))
    }

    fn mock_parent(&mut self, slot: usize, database: u64) -> Result<Option<u64>, i32> {
        let result = ffi::read_prefetch_mock_parent(self.0.as_mut(), slot, database);
        service_result(result.code).map(|()| result.present.then_some(result.id))
    }

    fn parent_request(&self, slot: usize) -> crate::create_catalog::Parent {
        let result = ffi::read_prefetch_parent(&self.0, slot);
        crate::create_catalog::Parent {
            same_database: result.same_database,
            same_table: result.same_table,
            mock: result.mock,
        }
    }

    fn set_child_database(&mut self, database: u64) {
        ffi::set_prefetch_child_database(self.0.as_mut(), database);
    }

    fn set_existing_table(&mut self, table: crate::create_catalog::Table) {
        ffi::set_prefetch_existing_table(self.0.as_mut(), table.id, table.version);
    }

    fn set_parent(&mut self, slot: usize, database: u64, table: Option<u64>) {
        ffi::set_prefetch_parent(self.0.as_mut(), slot, database, table.is_some(), table.unwrap_or(0));
    }
}

fn prefetch_create_catalog(
    catalog: Pin<&mut ffi::CreatePrefetchCatalog>, temporary: bool, inner: bool, parents: usize,
) -> ffi::PrefetchResult {
    use crate::create_catalog::{prefetch, PrefetchError};
    use ffi::PrefetchStatus as Status;

    let (status, code, slot) = match prefetch(&mut CreatePrefetchWire(catalog), temporary, inner, parents) {
        Ok(()) => (Status::Ready, 0, 0),
        Err(PrefetchError::Service(code)) => (Status::ServiceError, code, 0),
        Err(PrefetchError::MissingDatabase(subject)) => (Status::MissingDatabase, 0, prefetch_slot(subject)),
        Err(PrefetchError::InconsistentDatabase) => (Status::InconsistentDatabase, 0, 0),
        Err(PrefetchError::RecycledDatabase) => (Status::RecycledDatabase, 0, 0),
        Err(PrefetchError::TableExists) => (Status::TableExists, 0, 0),
        Err(PrefetchError::MissingParent(slot)) => (Status::MissingParent, 0, slot),
        Err(PrefetchError::ConcurrentParent) => (Status::ConcurrentParent, 0, 0),
    };
    ffi::PrefetchResult { status, code, slot }
}

fn admit_moved_catalog_constraints(
    mut catalog: Pin<&mut ffi::MovedConstraintCatalog>,
    same_database: bool,
    temporary: bool,
    checks: usize,
    foreign_keys: usize,
) -> ffi::MovedConstraintAdmission {
    use crate::check_constraint::{admit_constraint_move, ConstraintNamespace, MoveNameError};
    use ffi::MovedConstraintStatus as Status;

    let result = admit_constraint_move(same_database, temporary, checks, foreign_keys, |namespace, slot| {
        let result = ffi::lookup_moved_constraint_name(
            catalog.as_mut(), namespace == ConstraintNamespace::ForeignKey, slot,
        );
        service_result(result.code).map(|()| result.exists)
    });
    let (status, code, slot) = match result {
        Ok(()) => (Status::Allowed, 0, 0),
        Err(MoveNameError::Service(code)) => (Status::ServiceError, code, 0),
        Err(MoveNameError::Duplicate(ConstraintNamespace::Check, slot)) => (Status::DuplicateCheck, 0, slot),
        Err(MoveNameError::Duplicate(ConstraintNamespace::ForeignKey, slot)) => (Status::DuplicateForeignKey, 0, slot),
    };
    ffi::MovedConstraintAdmission { status, code, slot }
}

struct CreatedConstraintWire<'a>(Pin<&'a mut ffi::CreatedConstraintCatalog>);

impl crate::check_constraint::CreatedConstraintReader for CreatedConstraintWire<'_> {
    type Error = i32;

    fn name_is_empty(&self, slot: usize) -> bool {
        ffi::created_constraint_name_is_empty(&self.0, slot)
    }

    fn database_name_exists(&mut self, slot: usize) -> Result<bool, i32> {
        let result = ffi::lookup_created_constraint_name(self.0.as_mut(), slot);
        service_result(result.code).map(|()| result.exists)
    }
}

fn admit_created_catalog_constraints(
    catalog: Pin<&mut ffi::CreatedConstraintCatalog>,
    count: usize,
    temporary: bool,
) -> ffi::CatalogConstraintAdmission {
    use crate::check_constraint::{admit_created_constraint_names, CreatedNameError};
    use ffi::CatalogConstraintStatus as Status;

    let (status, code, slot) = match admit_created_constraint_names(
        &mut CreatedConstraintWire(catalog), count, temporary,
    ) {
        Ok(()) => (Status::Allowed, 0, 0),
        Err(CreatedNameError::Missing) => (Status::Missing, 0, 0),
        Err(CreatedNameError::Duplicate(slot)) => (Status::Duplicate, 0, slot),
        Err(CreatedNameError::Service(code)) => (Status::ServiceError, code, 0),
    };
    ffi::CatalogConstraintAdmission { status, code, slot }
}

struct CopiedConstraintWire<'a>(Pin<&'a mut ffi::CopiedConstraintCatalog>);

impl crate::check_constraint::CopiedConstraintWriter for CopiedConstraintWire<'_> {
    type Error = i32;

    fn generate_name(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::generate_copied_constraint_name(self.0.as_mut(), slot))
    }

    fn matches_previous(&self, slot: usize) -> bool {
        ffi::copied_constraint_matches_previous(&self.0, slot)
    }

    fn database_name_exists(&mut self) -> Result<bool, i32> {
        let result = ffi::lookup_copied_constraint_name(self.0.as_mut());
        service_result(result.code).map(|()| result.exists)
    }

    fn apply_copy(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::apply_copied_constraint(self.0.as_mut(), slot))
    }
}

fn bind_copied_catalog_constraints(
    catalog: Pin<&mut ffi::CopiedConstraintCatalog>,
    count: usize,
    temporary: bool,
) -> i32 {
    crate::check_constraint::bind_copied_constraints(&mut CopiedConstraintWire(catalog), count, temporary)
        .err().unwrap_or(0)
}

struct AlterConstraintWire<'a>(Pin<&'a mut ffi::AlterConstraintCatalog>);

impl<'a> From<ffi::CatalogConstraintEntry<'a>> for crate::check_constraint::CatalogConstraint<'a> {
    fn from(entry: ffi::CatalogConstraintEntry<'a>) -> Self {
        Self {
            name: entry.name,
            id: entry.has_id.then_some(entry.id),
            primary: entry.primary,
            check_columns: entry.check_columns,
        }
    }
}

impl crate::check_constraint::AlterCatalog for AlterConstraintWire<'_> {
    type Error = i32;

    fn pending(&self, slot: usize) -> crate::check_constraint::CatalogConstraint<'_> {
        ffi::read_alter_constraint_entry(&self.0, true, slot).into()
    }

    fn stored(&self, slot: usize) -> crate::check_constraint::CatalogConstraint<'_> {
        ffi::read_alter_constraint_entry(&self.0, false, slot).into()
    }

    fn names_equal(&self, left: &[u8], right: &[u8]) -> bool {
        ffi::catalog_constraint_names_equal(left, right)
    }

    fn database_name_exists(&mut self, slot: usize) -> Result<bool, i32> {
        let result = ffi::lookup_alter_constraint_name(self.0.as_mut(), slot);
        service_result(result.code).map(|()| result.exists)
    }

    fn bind_existing(&mut self, pending: usize, stored: usize) {
        ffi::apply_alter_constraint_identity(self.0.as_mut(), pending, stored);
    }
}

fn admit_alter_catalog_constraints(
    catalog: Pin<&mut ffi::AlterConstraintCatalog>,
    operation: ffi::CatalogConstraintOperation,
    pending_count: usize,
    stored_count: usize,
) -> ffi::CatalogConstraintAdmission {
    use crate::check_constraint::{admit_alter_constraints, AlterCatalogError, CatalogOperation};
    use ffi::{CatalogConstraintOperation as Operation, CatalogConstraintStatus as Status};

    let operation = match operation {
        Operation::Add => CatalogOperation::Add,
        Operation::Drop => CatalogOperation::Drop,
        Operation::ChangeState => CatalogOperation::ChangeState,
        _ => CatalogOperation::Other,
    };
    let (status, code, slot) = match admit_alter_constraints(
        &mut AlterConstraintWire(catalog), operation, pending_count, stored_count,
    ) {
        Ok(()) => (Status::Allowed, 0, 0),
        Err(AlterCatalogError::Service(code)) => (Status::ServiceError, code, 0),
        Err(AlterCatalogError::Duplicate(slot)) => (Status::Duplicate, 0, slot),
        Err(AlterCatalogError::Missing) => (Status::Missing, 0, 0),
        Err(AlterCatalogError::DropPrimary) => (Status::DropPrimary, 0, 0),
        Err(AlterCatalogError::ChangePrimaryState) => (Status::ChangePrimaryState, 0, 0),
    };
    ffi::CatalogConstraintAdmission { status, code, slot }
}

fn find_retained_check_for_drop(
    catalog: Pin<&mut ffi::AlterConstraintCatalog>,
    column_count: usize,
    pending_count: usize,
    stored_count: usize,
) -> ffi::RetainedCheckForDrop {
    let wire = AlterConstraintWire(catalog);
    let columns = (0..column_count).map(|slot| ffi::read_dropped_check_column(&wire.0, slot));
    match crate::check_constraint::retained_check_for_drop(&wire, columns, pending_count, stored_count) {
        Some((slot, column)) => ffi::RetainedCheckForDrop { found: true, slot, column },
        None => ffi::RetainedCheckForDrop { found: false, slot: 0, column: 0 },
    }
}

fn plan_new_column_checks(catalog: &ffi::CheckRefillCatalog, count: usize) -> ffi::CheckRefillPlan {
    use crate::check_constraint::{new_column_checks, StoredConstraint};
    let constraints = (0..count).map(|slot| {
        let fact = ffi::read_stored_check(catalog, slot);
        native_stored_check_kind(fact.kind).map(|kind| StoredConstraint {
            kind,
            column_count: fact.column_count,
            original_column_present: fact.original_column_present,
        })
    });
    match new_column_checks(constraints) {
        Ok(slots) => ffi::CheckRefillPlan { code: 0, slots },
        Err(_) => ffi::CheckRefillPlan { code: ERR_UNEXPECTED, slots: Vec::new() },
    }
}

struct CheckRefillWire<'a>(Pin<&'a mut ffi::CheckRefillWriter>);

impl crate::check_constraint::CatalogRefill for CheckRefillWire<'_> {
    type Error = i32;

    fn kind(&self, slot: usize) -> Option<crate::check_constraint::StoredKind> {
        native_stored_check_kind(ffi::stored_check_kind(self.0.as_ref().get_ref(), slot))
    }

    fn read_references(&mut self, slot: usize) -> Result<usize, i32> {
        let result = ffi::read_stored_check_references(self.0.as_mut(), slot);
        service_result(result.code).map(|()| result.count)
    }

    fn references_new_column(&self) -> bool {
        ffi::check_references_new_column(self.0.as_ref().get_ref())
    }

    fn column_id(&self, reference: usize) -> Result<u64, i32> {
        let result = ffi::find_stored_check_column(self.0.as_ref().get_ref(), reference);
        service_result(result.code).map(|()| result.id)
    }

    fn store_column_ids(&mut self, slot: usize, ids: &[u64]) -> Result<(), i32> {
        service_result(ffi::store_stored_check_ids(self.0.as_mut(), slot, ids))
    }

    fn refill_not_null(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::refill_stored_not_null(self.0.as_mut(), slot))
    }
}

fn check_catalog_error(error: crate::check_constraint::CatalogError<i32>) -> i32 {
    use crate::check_constraint::CatalogError;
    match error {
        CatalogError::Service(code) => code,
        CatalogError::InvalidReference => ERR_UNEXPECTED,
    }
}

fn refill_new_column_checks(writer: Pin<&mut ffi::CheckRefillWriter>, slots: &[usize], column_id: u64) -> i32 {
    crate::check_constraint::refill_new_column(&mut CheckRefillWire(writer), slots, column_id)
        .map_or_else(check_catalog_error, |()| 0)
}

fn refill_table_checks(writer: Pin<&mut ffi::CheckRefillWriter>, count: usize) -> i32 {
    crate::check_constraint::refill_table(&mut CheckRefillWire(writer), count)
        .map_or_else(check_catalog_error, |()| 0)
}

fn bind_check_rename_references(catalog: &ffi::CheckRenameCatalog, count: usize) -> ffi::CheckRenameStatus {
    use crate::check_constraint::{bind_renamed_check, RenameReference};
    let references = (0..count).map(|slot| {
        let fact = ffi::read_check_rename_reference(catalog, slot);
        RenameReference { renamed: fact.renamed, qualified: fact.qualified }
    });
    match bind_renamed_check(references, |slot| service_result(ffi::bind_check_rename_column(catalog, slot))) {
        Ok(renamed) => ffi::CheckRenameStatus { code: 0, renamed },
        Err(error) => ffi::CheckRenameStatus { code: check_catalog_error(error), renamed: false },
    }
}

struct CheckRenameWire<'a>(Pin<&'a mut ffi::CheckRenameWriter>);

impl crate::check_constraint::RenameChecks for CheckRenameWire<'_> {
    type Error = i32;

    fn has_expression(&self, slot: usize) -> bool {
        ffi::stored_check_has_expression(self.0.as_ref().get_ref(), slot)
    }

    fn matches_drop(&self, slot: usize, dropped: usize) -> bool {
        ffi::stored_check_matches_drop(self.0.as_ref().get_ref(), slot, dropped)
    }

    fn rebuild(&mut self, slot: usize) -> Result<bool, i32> {
        let result = ffi::rebuild_renamed_check(self.0.as_mut(), slot);
        service_result(result.code).map(|()| result.renamed)
    }

    fn apply_expression(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::apply_renamed_check(self.0.as_mut(), slot))
    }

    fn persist_expression(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::persist_renamed_check(self.0.as_ref().get_ref(), slot))
    }
}

fn rewrite_renamed_checks(
    writer: Pin<&mut ffi::CheckRenameWriter>,
    count: usize,
    drop_count: usize,
    persist: bool,
) -> i32 {
    crate::check_constraint::rewrite_renamed_checks(&mut CheckRenameWire(writer), count, drop_count, persist)
        .map_or_else(|code| code, |()| 0)
}

fn check_expression_shape(shape: ffi::CheckExpressionShape) -> ffi::CheckShapeDiagnostic {
    use crate::check_constraint::{ExpressionShape, ShapeError};
    use ffi::CheckShapeDiagnostic as Diagnostic;
    match (ExpressionShape {
        user_function: shape.user_function,
        subquery: shape.subquery,
        aggregate: shape.aggregate,
        pseudo_column: shape.pseudo_column,
        window_function: shape.window_function,
        variable: shape.variable,
    }).validate() {
        Ok(()) => Diagnostic::Allowed,
        Err(ShapeError::UserFunction) => Diagnostic::UserFunction,
        Err(ShapeError::Subquery) => Diagnostic::Subquery,
        Err(ShapeError::Aggregate) => Diagnostic::Aggregate,
        Err(ShapeError::PseudoColumn) => Diagnostic::PseudoColumn,
        Err(ShapeError::WindowFunction) => Diagnostic::WindowFunction,
        Err(ShapeError::Variable) => Diagnostic::Variable,
    }
}

// C++ owns every node and retains the expression tree for this synchronous check.
struct DdlExpressionWire<'a>(&'a ffi::ObRawExpr);

impl<'a> crate::expression_determinism::ExpressionTree for DdlExpressionWire<'a> {
    type Handle = Option<&'a ffi::ObRawExpr>;
    type Error = i32;

    fn child_count(&self, expression: Self::Handle) -> Option<i64> {
        expression.map(ffi::read_ddl_expression_arity)
    }

    fn child(&self, expression: Self::Handle, slot: usize) -> Self::Handle {
        let child = ffi::read_ddl_expression_child(expression?, slot);
        // C++ keeps the descendants alive and immutable for the root's borrow.
        unsafe { child.as_ref() }
    }
}

impl crate::expression_determinism::DeterminismTree for DdlExpressionWire<'_> {
    fn function(&self, expression: Self::Handle) -> crate::expression_determinism::Function {
        use crate::expression_determinism::Function;
        use ffi::DdlExpressionFunction as Wire;

        match expression.map(ffi::classify_ddl_expression_function) {
            Some(Wire::User) => Function::User,
            Some(Wire::System) => Function::System,
            _ => Function::Other,
        }
    }

    fn system_function_is_impure(&self, expression: Self::Handle) -> Result<bool, i32> {
        expression.map_or(Ok(false), |expr| {
            let purity = ffi::read_ddl_system_function_purity(expr);
            service_result(purity.code).map(|()| purity.impure)
        })
    }
}

fn check_ddl_expression_determinism(
    root: &ffi::ObRawExpr, context: ffi::DdlDeterminismContext,
) -> ffi::DdlDeterminismResult {
    use crate::expression_determinism::{check_determinism, Error};

    let Some(context) = ddl_determinism_context(context) else {
        return ddl_determinism_result(Err(Error::InvalidExpression));
    };
    let mut tree = DdlExpressionWire(root);
    let root = Some(tree.0);
    ddl_determinism_result(check_determinism(&mut tree, root, context))
}

fn ddl_determinism_context(
    context: ffi::DdlDeterminismContext,
) -> Option<crate::expression_determinism::Context> {
    use crate::expression_determinism::Context;
    use ffi::DdlDeterminismContext as Wire;
    Some(match context {
        Wire::Disabled => Context::Disabled,
        Wire::GeneratedColumn => Context::GeneratedColumn,
        Wire::FunctionIndex => Context::FunctionIndex,
        Wire::CheckConstraint => Context::CheckConstraint,
        _ => return None,
    })
}

struct GeneratedOperatorWire<'a>(Pin<&'a mut ffi::GeneratedOperatorTreeReader>);

#[derive(Clone, Copy)]
struct GeneratedOperatorNode<'a>(
    *mut ffi::ObRawExpr,
    std::marker::PhantomData<&'a ffi::GeneratedOperatorTreeReader>,
);

impl<'a> crate::expression_determinism::ExpressionTree for GeneratedOperatorWire<'a> {
    type Handle = GeneratedOperatorNode<'a>;
    type Error = i32;

    fn child_count(&self, expression: Self::Handle) -> Option<i64> {
        // The borrowed reader owns access to the arena for the duration of this walk.
        // The temporary shared borrow ends before the next operator call can mutate a node.
        unsafe { expression.0.as_ref() }.map(ffi::read_ddl_expression_arity)
    }

    fn child(&self, expression: Self::Handle, slot: usize) -> Self::Handle {
        // A non-null node came from this reader and the accessor checks the slot.
        let child = if expression.0.is_null() {
            std::ptr::null_mut()
        } else {
            unsafe { ffi::read_generated_operator_child(expression.0, slot) }
        };
        GeneratedOperatorNode(child, std::marker::PhantomData)
    }
}

impl crate::expression_determinism::GeneratedOperatorTree for GeneratedOperatorWire<'_> {
    fn is_system_function(&self, expression: Self::Handle) -> bool {
        // The shared node borrow is confined to classification.
        unsafe { expression.0.as_ref() }.is_some_and(|expr| {
            ffi::classify_ddl_expression_function(expr) == ffi::DdlExpressionFunction::System
        })
    }

    fn operator_is_allowed(&mut self, expression: Self::Handle) -> Result<bool, i32> {
        if expression.0.is_null() {
            return Ok(false);
        }
        // The reader serializes access. No Rust references to a node remain live
        // when C++ initializes that node's operator, even if the DAG shares it.
        let result = unsafe { ffi::read_generated_operator_policy(expression.0) };
        service_result(result.code).map(|()| result.pure)
    }
}

fn check_generated_expression_operators(
    reader: Pin<&mut ffi::GeneratedOperatorTreeReader>,
) -> ffi::DdlDeterminismResult {
    let mut tree = GeneratedOperatorWire(reader);
    let root = GeneratedOperatorNode(ffi::generated_operator_root(&tree.0), std::marker::PhantomData);
    ddl_determinism_result(crate::expression_determinism::check_generated_operators(&mut tree, root))
}

fn ddl_determinism_result(
    result: Result<(), crate::expression_determinism::Error<i32>>,
) -> ffi::DdlDeterminismResult {
    use crate::expression_determinism::Error;
    use ffi::DdlDeterminismStatus as Status;

    let (status, code) = match result {
        Ok(()) => (Status::Allowed, 0),
        Err(Error::Service(code)) => (Status::ServiceError, code),
        Err(Error::InvalidExpression) => (Status::InvalidExpression, 0),
        Err(Error::Allocation) => (Status::Allocation, 0),
        Err(Error::GeneratedColumn) => (Status::GeneratedColumn, 0),
        Err(Error::FunctionIndex) => (Status::FunctionIndex, 0),
        Err(Error::CheckConstraint) => (Status::CheckConstraint, 0),
    };
    ffi::DdlDeterminismResult { status, code }
}

struct CheckExpressionWire<'a>(Pin<&'a mut ffi::CheckExpressionBinder>);

impl crate::check_constraint::ExpressionBinder for CheckExpressionWire<'_> {
    type Error = i32;

    fn reference(&self, slot: usize) -> crate::check_constraint::Reference {
        let facts = ffi::read_check_reference(self.0.as_ref().get_ref(), slot);
        crate::check_constraint::Reference {
            system_function: facts.system_function,
            qualified: facts.qualified,
            matches_declared_column: facts.matches_declared_column,
        }
    }

    fn function_is_impure(&mut self, slot: usize) -> Result<bool, i32> {
        let facts = ffi::check_function_purity(self.0.as_mut(), slot);
        service_result(facts.code).map(|()| facts.impure)
    }

    fn link_function_argument(&mut self, previous: usize) -> Result<(), i32> {
        service_result(ffi::link_check_function_argument(self.0.as_mut(), previous))
    }

    fn bind_function(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::bind_check_function(self.0.as_mut(), slot))
    }

    fn select_column(&mut self, slot: usize) -> Option<crate::check_constraint::Column> {
        let facts = ffi::select_check_column(self.0.as_mut(), slot);
        facts.available.then_some(crate::check_constraint::Column {
            id: facts.id,
            hidden: facts.hidden,
            auto_increment: facts.auto_increment,
        })
    }

    fn bind_selected_column(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::bind_selected_check_column(self.0.as_mut(), slot))
    }

    fn publish_column_ids(&mut self, ids: &[u64]) -> Result<(), i32> {
        service_result(ffi::publish_check_column_ids(self.0.as_mut(), ids))
    }

    fn formalize(&mut self) -> Result<crate::check_constraint::ExpressionType, i32> {
        let facts = ffi::formalize_check_expression(self.0.as_mut());
        service_result(facts.code).map(|()| crate::check_constraint::ExpressionType {
            integer_literal: facts.integer_literal,
            boolean_operator: facts.boolean_operator,
            system_function: facts.system_function,
            tinyint_result: facts.tinyint_result,
        })
    }

    fn store_expression(&mut self) -> Result<(), i32> {
        service_result(ffi::store_check_expression(self.0.as_mut()))
    }

    fn publish_references(&mut self) -> Result<(), i32> {
        service_result(ffi::publish_check_references(self.0.as_mut()))
    }
}

struct CheckDefinitionWire<'a>(Pin<&'a mut ffi::CheckDefinitionInstaller>);

impl crate::check_constraint::DefinitionWriter for CheckDefinitionWire<'_> {
    type Error = i32;

    fn initialize(&mut self, name: &[u8]) -> Result<(), i32> {
        service_result(ffi::initialize_check_definition(self.0.as_mut(), name))
    }

    fn bind_expression(&mut self) -> Result<bool, i32> {
        let result = ffi::bind_new_check_definition(self.0.as_mut());
        service_result(result.code).map(|()| result.present)
    }

    fn publish(&mut self, flags: crate::check_constraint::DefinitionFlags) -> Result<(), i32> {
        use crate::check_constraint::Enforcement;
        let enforcement = match flags.enforcement {
            Enforcement::Enforced => ffi::CheckDefinitionEnforcement::Enforced,
            Enforcement::NotEnforced => ffi::CheckDefinitionEnforcement::NotEnforced,
        };
        service_result(ffi::publish_check_definition(
            self.0.as_mut(),
            &ffi::BoundCheckFlags { generated_name: flags.generated_name, enforcement },
        ))
    }
}

fn install_check_definition(
    installer: Pin<&mut ffi::CheckDefinitionInstaller>, name: &[u8], generated: bool, enforced: bool,
) -> ffi::CheckDefinitionResult {
    use crate::check_constraint::{install_definition, InstallError};
    let (code, missing_expression) = match install_definition(&mut CheckDefinitionWire(installer), name, generated, enforced) {
        Ok(()) => (0, false),
        Err(InstallError::Engine(code)) => (code, false),
        Err(InstallError::MissingExpression) => (0, true),
    };
    ffi::CheckDefinitionResult { code, missing_expression }
}

struct CheckRollbackWire<'a>(Pin<&'a mut ffi::CheckRollbackWriter>);

impl From<ffi::ConstraintRollbackFlag> for crate::check_constraint::ChangedFlag {
    fn from(flag: ffi::ConstraintRollbackFlag) -> Self {
        Self { modified: flag.modified, current: flag.value }
    }
}

impl From<Option<bool>> for ffi::ConstraintRollbackFlag {
    fn from(value: Option<bool>) -> Self {
        Self { modified: value.is_some(), value: value.unwrap_or(false) }
    }
}

impl From<ffi::ConstraintRollbackState> for crate::check_constraint::ConstraintRollbackState {
    fn from(state: ffi::ConstraintRollbackState) -> Self {
        Self { enabled: state.enabled.into(), relied: state.relied.into(), validated: state.validated.into() }
    }
}

impl crate::check_constraint::CheckRollbackService for CheckRollbackWire<'_> {
    type Error = i32;

    fn prepare(&mut self, added: bool) -> Result<(), i32> {
        service_result(ffi::prepare_check_rollback(self.0.as_mut(), added))
    }

    fn refresh(&mut self) -> Result<Option<crate::check_constraint::ConstraintRollbackState>, i32> {
        let state = ffi::refresh_check_rollback(self.0.as_mut());
        service_result(state.code)?;
        Ok(state.present.then_some(state.state.into()))
    }

    fn drop_added(&mut self) -> Result<(), i32> {
        service_result(ffi::drop_added_check_rollback(self.0.as_mut()))
    }

    fn restore_state(&mut self, enabled: Option<bool>, relied: Option<bool>, validated: Option<bool>) -> Result<(), i32> {
        service_result(ffi::restore_check_rollback(
            self.0.as_mut(), enabled.into(), relied.into(), validated.into(),
        ))
    }

    fn before_submit(&mut self) {
        ffi::before_submit_check_rollback(self.0.as_mut());
    }

    fn submit(&mut self) -> Result<(), i32> {
        service_result(ffi::submit_check_rollback(self.0.as_mut()))
    }
}

fn execute_check_rollback(writer: Pin<&mut ffi::CheckRollbackWriter>, added: bool, hidden_table: bool) -> i32 {
    crate::check_constraint::execute_check_rollback(&mut CheckRollbackWire(writer), added, hidden_table)
        .map_or_else(|code| code, |()| 0)
}

struct ConstraintDiagnosticWire<'a>(Pin<&'a mut ffi::ConstraintDiagnosticWriter>);

impl crate::constraint_diagnostic::DiagnosticWriter for ConstraintDiagnosticWire<'_> {
    type Error = i32;

    fn prepare(&mut self, task: crate::constraint_diagnostic::ConstraintTask) -> Result<(), i32> {
        use crate::constraint_diagnostic::ConstraintTask;
        use ffi::ConstraintDiagnosticTask as Wire;
        let task = match task {
            ConstraintTask::CheckOrNotNull => Wire::CheckOrNotNull,
            ConstraintTask::ForeignKey => Wire::ForeignKey,
            ConstraintTask::Other => Wire::Other,
        };
        service_result(ffi::prepare_constraint_diagnostic(self.0.as_mut(), task))
    }

    fn write_admin(&mut self, success: bool) -> Result<(), i32> {
        service_result(ffi::write_constraint_admin_diagnostic(self.0.as_mut(), success))
    }

    fn write_client(&mut self, message: crate::constraint_diagnostic::ClientMessage) -> Result<(), i32> {
        use crate::constraint_diagnostic::ClientMessage;
        use ffi::ConstraintDiagnosticMessage as Wire;
        let message = match message {
            ClientMessage::Success => Wire::Success,
            ClientMessage::CheckName => Wire::CheckName,
            ClientMessage::ForeignKeyName => Wire::ForeignKeyName,
            ClientMessage::EngineError => Wire::EngineError,
        };
        service_result(ffi::write_constraint_client_diagnostic(self.0.as_mut(), message))
    }

    fn submit(&mut self) -> Result<(), i32> {
        service_result(ffi::submit_constraint_diagnostic(&self.0))
    }
}

fn report_constraint_diagnostic(
    writer: Pin<&mut ffi::ConstraintDiagnosticWriter>, task: ffi::ConstraintDiagnosticTask,
    outcome: ffi::ConstraintDiagnosticOutcome, initialized: bool, sql_proxy_available: bool,
) -> ffi::ConstraintDiagnosticResult {
    use crate::constraint_diagnostic::{report, ConstraintTask, Outcome, ReportError};
    use ffi::{ConstraintDiagnosticOutcome as WireOutcome, ConstraintDiagnosticStatus as Status, ConstraintDiagnosticTask as WireTask};

    let task = match task {
        WireTask::CheckOrNotNull => ConstraintTask::CheckOrNotNull,
        WireTask::ForeignKey => ConstraintTask::ForeignKey,
        _ => ConstraintTask::Other,
    };
    let outcome = match outcome {
        WireOutcome::Success => Outcome::Success,
        WireOutcome::CheckViolation => Outcome::CheckViolation,
        WireOutcome::NotNullViolation => Outcome::NotNullViolation,
        WireOutcome::OrphanedChild => Outcome::OrphanedChild,
        _ => Outcome::EngineError,
    };
    let (status, code) = match report(
        &mut ConstraintDiagnosticWire(writer), task, outcome, initialized, sql_proxy_available,
    ) {
        Ok(()) => (Status::Reported, 0),
        Err(ReportError::NotInitialized) => (Status::NotInitialized, 0),
        Err(ReportError::SqlProxyUnavailable) => (Status::SqlProxyUnavailable, 0),
        Err(ReportError::Write(code)) => (Status::WriteFailed, code),
    };
    ffi::ConstraintDiagnosticResult { status, code }
}

impl From<crate::constraint_validation_task::ValidationRequest> for ffi::ConstraintValidationRequest {
    fn from(request: crate::constraint_validation_task::ValidationRequest) -> Self {
        use crate::constraint_validation_task::ValidationRequest;
        match request {
            ValidationRequest::Check => Self::Check,
            ValidationRequest::NotNull => Self::NotNull,
            ValidationRequest::ForeignKey => Self::ForeignKey,
        }
    }
}

fn decode_constraint_request(request: ffi::ConstraintValidationRequest)
    -> Option<crate::constraint_validation_task::ValidationRequest>
{
    use crate::constraint_validation_task::ValidationRequest;
    use ffi::ConstraintValidationRequest as Wire;
    match request {
        Wire::Check => Some(ValidationRequest::Check),
        Wire::NotNull => Some(ValidationRequest::NotNull),
        Wire::ForeignKey => Some(ValidationRequest::ForeignKey),
        _ => None,
    }
}

struct ConstraintLifecycleWire<'a> {
    task: Pin<&'a mut ffi::ConstraintLifecycle>,
    codes: &'a ffi::ConstraintLifecycleCodes,
}

impl ConstraintLifecycleWire<'_> {
    fn code(&self, error: &crate::constraint_lifecycle::TaskError<i32>) -> i32 {
        use crate::constraint_lifecycle::TaskError::*;
        match *error {
            NotInitialized => self.codes.not_initialized,
            NoSchemaService => self.codes.no_schema_service,
            ServiceStopped => self.codes.service_stopped,
            MissingSource => self.codes.missing_source,
            UnknownStage => self.codes.unknown_stage,
            Engine(code) => code,
        }
    }
}

impl crate::constraint_lifecycle::Lifecycle for ConstraintLifecycleWire<'_> {
    type Error = i32;

    fn schema_service_available(&self) -> bool {
        ffi::constraint_schema_service_available(&self.task)
    }

    fn ddl_service_started(&self) -> bool {
        ffi::constraint_ddl_service_started(&self.task)
    }

    fn stop_retrying(&mut self) {
        ffi::stop_constraint_lifecycle_retry(self.task.as_mut());
    }

    fn refresh_status(&mut self) -> Result<(), i32> {
        service_result(ffi::refresh_constraint_lifecycle_status(self.task.as_mut()))
    }

    fn refresh_schema_version(&mut self) -> Result<(), i32> {
        service_result(ffi::refresh_constraint_lifecycle_schema(self.task.as_mut()))
    }

    fn source_table_exists(&mut self) -> Result<bool, i32> {
        let source = ffi::read_constraint_source_table(&self.task);
        service_result(source.code)?;
        Ok(source.exists)
    }

    fn may_retry(&self, error: &crate::constraint_lifecycle::TaskError<i32>) -> bool {
        ffi::may_retry_constraint_catalog(&self.task, self.code(error))
    }

    fn mark_failed(&mut self, error: &crate::constraint_lifecycle::TaskError<i32>) {
        let code = self.code(error);
        ffi::mark_constraint_catalog_failure(self.task.as_mut(), code);
    }

    fn stage(&self) -> crate::constraint_lifecycle::Stage {
        use crate::constraint_lifecycle::Stage;
        use ffi::ConstraintLifecycleStage as Wire;
        match ffi::read_constraint_lifecycle_stage(&self.task) {
            Wire::Wait => Stage::Wait,
            Wire::Validate => Stage::Validate,
            Wire::Publish => Stage::Publish,
            Wire::Failed => Stage::Failed,
            Wire::Succeeded => Stage::Succeeded,
            _ => Stage::Unknown,
        }
    }

    fn wait(&mut self) -> Result<(), i32> {
        service_result(ffi::run_constraint_wait_stage(self.task.as_mut()))
    }

    fn validate(&mut self) -> Result<(), i32> {
        service_result(ffi::run_constraint_validation_stage(self.task.as_mut()))
    }

    fn publication_kind(&self) -> Option<crate::constraint_validation_task::ValidationRequest> {
        decode_constraint_request(ffi::read_constraint_publication_kind(&self.task))
    }

    fn publish(&mut self, kind: crate::constraint_validation_task::ValidationRequest) -> Result<(), i32> {
        service_result(ffi::publish_constraint_stage(self.task.as_mut(), kind.into()))
    }

    fn after_publication(&mut self) {
        ffi::after_constraint_publication(&self.task);
    }

    fn finish_publication(&mut self, outcome: Result<(), i32>) -> Result<(), i32> {
        service_result(ffi::finish_constraint_publication(self.task.as_mut(), outcome.err().unwrap_or(0)))
    }

    fn fail(&mut self) -> Result<(), i32> {
        service_result(ffi::run_constraint_failure_stage(self.task.as_mut()))
    }

    fn succeed(&mut self) -> Result<(), i32> {
        service_result(ffi::run_constraint_success_stage(self.task.as_mut()))
    }
}

fn advance_constraint_lifecycle(
    task: Pin<&mut ffi::ConstraintLifecycle>, initialized: bool, codes: &ffi::ConstraintLifecycleCodes,
) -> i32 {
    let mut wire = ConstraintLifecycleWire { task, codes };
    crate::constraint_lifecycle::advance(&mut wire, initialized)
        .map_or_else(|error| wire.code(&error), |()| 0)
}

struct ConstraintValidationWire<'a>(Pin<&'a mut ffi::ConstraintValidationProgress>);

impl crate::constraint_validation_task::ValidationTask for ConstraintValidationWire<'_> {
    fn reply(&self) -> Option<Result<(), i32>> {
        let reply = ffi::read_constraint_validation_reply(&self.0);
        (!reply.pending).then_some(service_result(reply.code))
    }

    fn record_result(&mut self, result: Result<(), i32>) {
        ffi::record_constraint_validation_result(self.0.as_mut(), result.err().unwrap_or(0));
    }

    fn may_retry(&mut self, code: i32) -> bool {
        ffi::may_retry_constraint_validation(self.0.as_mut(), code)
    }

    fn reset_for_retry(&mut self) {
        ffi::reset_constraint_validation_retry(self.0.as_mut());
    }

    fn request_timing(&self) -> crate::constraint_validation_task::RequestTiming {
        let timing = ffi::read_constraint_validation_timing(&self.0);
        crate::constraint_validation_task::RequestTiming {
            sent_at: timing.sent_at, timeout: timing.timeout, now: timing.now,
        }
    }

    fn clear_request_time(&mut self) {
        ffi::clear_constraint_validation_request(self.0.as_mut());
    }

    fn submit(&mut self, request: crate::constraint_validation_task::ValidationRequest) -> Result<(), i32> {
        service_result(ffi::submit_constraint_validation_request(self.0.as_mut(), request.into()))
    }

    fn after_submit(&mut self) {
        ffi::after_constraint_validation_submit(&self.0);
    }

    fn transition(&mut self, transition: crate::constraint_validation_task::Transition) -> Result<(), i32> {
        use crate::constraint_validation_task::Transition;
        use ffi::ConstraintValidationTransition as Wire;
        let (transition, code) = match transition {
            Transition::Publish => (Wire::Publish, 0),
            Transition::NotInitialized => (Wire::NotInitialized, 0),
            Transition::NoSnapshot => (Wire::NoSnapshot, 0),
            Transition::Failed(code) => (Wire::Failed, code),
        };
        service_result(ffi::persist_constraint_validation_transition(self.0.as_mut(), transition, code))
    }
}

fn advance_constraint_validation(
    progress: Pin<&mut ffi::ConstraintValidationProgress>, request: ffi::ConstraintValidationRequest,
    initialized: bool, snapshot_version: i64,
) -> i32 {
    use crate::constraint_validation_task::advance;
    advance(&mut ConstraintValidationWire(progress), decode_constraint_request(request), initialized, snapshot_version)
        .map_or_else(|code| code, |()| 0)
}

struct ConstraintLockWire<'a> {
    release: Pin<&'a mut ffi::ConstraintLockRelease>,
    table_missing_code: i32,
}

impl ConstraintLockWire<'_> {
    fn status(&self, code: i32) -> Result<(), crate::constraint_cleanup::LockError<i32>> {
        use crate::constraint_cleanup::LockError::{Engine, TableMissing};
        service_result(code).map_err(|code| {
            if code == self.table_missing_code { TableMissing } else { Engine(code) }
        })
    }
}

impl From<crate::constraint_cleanup::LockTarget> for ffi::ConstraintLockTarget {
    fn from(target: crate::constraint_cleanup::LockTarget) -> Self {
        use crate::constraint_cleanup::LockTarget;
        match target {
            LockTarget::Table => Self::Table,
            LockTarget::Peer => Self::Peer,
        }
    }
}

impl crate::constraint_cleanup::LockRelease for ConstraintLockWire<'_> {
    type Error = i32;

    fn open_catalog(&mut self) -> Result<(), crate::constraint_cleanup::LockError<i32>> {
        let code = ffi::open_constraint_lock_catalog(self.release.as_mut());
        self.status(code)
    }

    fn read_table(
        &mut self, target: crate::constraint_cleanup::LockTarget, id: u64,
    ) -> Result<i64, crate::constraint_cleanup::LockError<i32>> {
        let table = ffi::read_constraint_lock_table(self.release.as_mut(), target.into(), id);
        self.status(table.code)?;
        Ok(table.partitions)
    }

    fn dependency_count(&self) -> usize {
        ffi::count_constraint_lock_dependencies(&self.release)
    }

    fn table_dependency(&self, slot: usize) -> Option<u64> {
        let dependency = ffi::read_constraint_lock_dependency(&self.release, slot);
        dependency.is_table.then_some(dependency.id)
    }

    fn prepare_timeout(&mut self, partition_count: i64) -> Result<(), crate::constraint_cleanup::LockError<i32>> {
        let code = ffi::prepare_constraint_lock_timeout(self.release.as_mut(), partition_count);
        self.status(code)
    }

    fn begin(&mut self) -> Result<(), crate::constraint_cleanup::LockError<i32>> {
        let code = ffi::begin_constraint_lock_release(self.release.as_mut());
        self.status(code)
    }

    fn prepare_owner(&mut self) -> Result<(), crate::constraint_cleanup::LockError<i32>> {
        let code = ffi::prepare_constraint_lock_owner(self.release.as_mut());
        self.status(code)
    }

    fn unlock(&mut self, target: crate::constraint_cleanup::LockTarget) -> Result<(), crate::constraint_cleanup::LockError<i32>> {
        let code = ffi::unlock_constraint_table(self.release.as_mut(), target.into());
        self.status(code)
    }

    fn end(&mut self, commit: bool) -> Result<(), crate::constraint_cleanup::LockError<i32>> {
        let code = ffi::end_constraint_lock_release(self.release.as_mut(), commit);
        self.status(code)
    }
}

fn release_constraint_locks(
    release: Pin<&mut ffi::ConstraintLockRelease>, table_id: u64, foreign_key: bool, table_missing_code: i32,
) -> i32 {
    use crate::constraint_cleanup::{release_locks, LockError};
    match release_locks(&mut ConstraintLockWire { release, table_missing_code }, table_id, foreign_key) {
        Ok(()) => 0,
        Err(LockError::Engine(code)) => code,
        Err(LockError::TableMissing) => table_missing_code,
    }
}

struct ConstraintTerminalWire<'a>(Pin<&'a mut ffi::ConstraintTerminal>);

impl crate::constraint_cleanup::TerminalTask for ConstraintTerminalWire<'_> {
    type Error = i32;

    fn rollback(&mut self) -> Result<(), i32> {
        service_result(ffi::rollback_terminal_constraint(self.0.as_mut()))
    }

    fn after_rollback(&mut self) {
        ffi::after_terminal_constraint_rollback(self.0.as_mut());
    }

    fn cleanup(&mut self) -> Result<(), i32> {
        service_result(ffi::cleanup_terminal_constraint(self.0.as_mut()))
    }

    fn release_snapshot(&mut self, version: i64) -> Result<(), i32> {
        service_result(ffi::release_terminal_constraint_snapshot(self.0.as_mut(), version))
    }

    fn release_locks(&mut self) -> Result<(), i32> {
        service_result(ffi::release_terminal_constraint_locks(self.0.as_mut()))
    }

    fn report_result(&mut self) -> Result<(), i32> {
        service_result(ffi::report_terminal_constraint(self.0.as_mut()))
    }

    fn after_report(&mut self) {
        ffi::after_terminal_constraint_report(self.0.as_mut());
    }

    fn remove_record(&mut self) -> Result<(), i32> {
        service_result(ffi::remove_terminal_constraint_record(self.0.as_mut()))
    }

    fn stop_retrying(&mut self) {
        ffi::stop_terminal_constraint_retry(self.0.as_mut());
    }

    fn notify_parent(&mut self) {
        ffi::notify_terminal_constraint_parent(self.0.as_mut());
    }
}

fn finish_constraint_task(
    task: Pin<&mut ffi::ConstraintTerminal>, stage: ffi::ConstraintTerminalStage,
    ready: i32, snapshot_version: i64, unexpected_stage: i32,
) -> i32 {
    use crate::constraint_cleanup::{finish_task, TerminalStage};

    let stage = match stage {
        ffi::ConstraintTerminalStage::Failed => TerminalStage::Failed,
        ffi::ConstraintTerminalStage::Succeeded => TerminalStage::Succeeded,
        ffi::ConstraintTerminalStage::Cleanup => TerminalStage::Cleanup,
        _ => return unexpected_stage,
    };
    finish_task(&mut ConstraintTerminalWire(task), stage, service_result(ready), snapshot_version)
        .err().unwrap_or(0)
}

struct ConstraintSnapshotWire<'a> {
    snapshot: Pin<&'a mut ffi::ConstraintSnapshot>,
    codes: &'a ffi::ConstraintSnapshotCodes,
}

impl ConstraintSnapshotWire<'_> {
    fn status(&self, code: i32) -> Result<(), crate::constraint_snapshot::SnapshotError<i32>> {
        use crate::constraint_snapshot::SnapshotError::{Engine, SchemaNotReady, TableMissing};

        service_result(code).map_err(|code| {
            if code == self.codes.table_missing {
                TableMissing
            } else if code == self.codes.schema_not_ready {
                SchemaNotReady
            } else {
                Engine(code)
            }
        })
    }
}

impl crate::constraint_snapshot::TabletCatalog for ConstraintSnapshotWire<'_> {
    type Error = i32;

    fn open_catalog(&mut self) -> Result<(), crate::constraint_snapshot::SnapshotError<i32>> {
        let code = ffi::open_constraint_snapshot_catalog(self.snapshot.as_mut());
        self.status(code)
    }

    fn table(&mut self, id: u64) -> Result<Option<crate::constraint_snapshot::LobTables>, crate::constraint_snapshot::SnapshotError<i32>> {
        let table = ffi::read_constraint_snapshot_table(self.snapshot.as_mut(), id);
        self.status(table.code)?;
        Ok(table.found.then_some(crate::constraint_snapshot::LobTables {
            metadata: table.has_lob_metadata.then_some(table.lob_metadata),
            pieces: table.has_lob_pieces.then_some(table.lob_pieces),
        }))
    }

    fn append_tablets(&mut self, id: u64) -> Result<(), crate::constraint_snapshot::SnapshotError<i32>> {
        let code = ffi::append_constraint_snapshot_tablets(self.snapshot.as_mut(), id);
        self.status(code)
    }
}

impl crate::constraint_snapshot::SnapshotHold for ConstraintSnapshotWire<'_> {
    fn convert_version(&mut self, version: i64) -> Result<(), crate::constraint_snapshot::SnapshotError<i32>> {
        let code = ffi::convert_constraint_snapshot_version(self.snapshot.as_mut(), version);
        self.status(code)
    }

    fn service_ready(&self) -> bool {
        ffi::constraint_snapshot_service_ready(&self.snapshot)
    }

    fn acquire(&mut self) -> Result<(), crate::constraint_snapshot::SnapshotError<i32>> {
        let code = ffi::acquire_constraint_snapshot(self.snapshot.as_mut());
        self.status(code)
    }

}

impl crate::constraint_snapshot::SnapshotRelease for ConstraintSnapshotWire<'_> {
    fn release(&mut self, version: i64) -> Result<(), crate::constraint_snapshot::SnapshotError<i32>> {
        let code = ffi::release_constraint_snapshot_tablets(self.snapshot.as_mut(), version);
        self.status(code)
    }
}

fn execute_constraint_snapshot(
    snapshot: Pin<&mut ffi::ConstraintSnapshot>, action: ffi::ConstraintSnapshotAction,
    table_id: u64, version: i64, initialized: bool, service_available: bool,
    codes: &ffi::ConstraintSnapshotCodes,
) -> ffi::ConstraintSnapshotResult {
    use crate::constraint_snapshot::{hold_snapshot, release_snapshot, SnapshotError as Error};
    use ffi::{ConstraintSnapshotAction as Action, ConstraintSnapshotStatus as Status};

    let mut wire = ConstraintSnapshotWire { snapshot, codes };
    let result = match action {
        Action::Hold => hold_snapshot(&mut wire, table_id, version, initialized, service_available),
        Action::Release => release_snapshot(&mut wire, table_id, version, initialized),
        _ => Err(Error::InvalidArgument),
    };
    let (status, code) = match result {
        Ok(()) => (Status::Done, 0),
        Err(Error::NotInitialized) => (Status::NotInitialized, 0),
        Err(Error::InvalidArgument) => (Status::InvalidArgument, 0),
        Err(Error::TableMissing) => (Status::Engine, codes.table_missing),
        Err(Error::SchemaNotReady) => (Status::Engine, codes.schema_not_ready),
        Err(Error::Engine(code)) => (Status::Engine, code),
    };
    ffi::ConstraintSnapshotResult { status, code }
}

struct ConstraintSnapshotWaitWire<'a> {
    wait: Pin<&'a mut ffi::ConstraintSnapshotWait>,
    not_initialized: i32,
    discarded: i32,
}

impl ConstraintSnapshotWaitWire<'_> {
    fn status(&self, code: i32) -> Result<(), SnapshotWaitError<i32>> {
        use constraint_snapshot::SnapshotWaitError::{Discarded, Engine};
        if code == 0 {
            Ok(())
        } else if code == self.discarded {
            Err(Discarded)
        } else {
            Err(Engine(code))
        }
    }

    fn version(&self, reply: ffi::ConstraintSnapshotVersion)
        -> Result<i64, SnapshotWaitError<i32>>
    {
        self.status(reply.code)?;
        Ok(reply.version)
    }
}

impl constraint_snapshot::SnapshotWait for ConstraintSnapshotWaitWire<'_> {
    type Error = i32;

    fn wait_context_ready(&self) -> bool {
        ffi::constraint_snapshot_wait_ready(&self.wait)
    }

    fn init_wait_context(&mut self) -> Result<(), SnapshotWaitError<i32>> {
        let code = ffi::init_constraint_snapshot_wait(self.wait.as_mut());
        self.status(code)
    }

    fn poll_snapshot(&mut self) -> Result<i64, SnapshotWaitError<i32>> {
        let reply = ffi::poll_constraint_snapshot(self.wait.as_mut());
        self.version(reply)
    }

    fn after_wait(&mut self) {
        ffi::after_constraint_snapshot_wait(&self.wait);
    }

    fn begin(&mut self) -> Result<(), SnapshotWaitError<i32>> {
        let code = ffi::begin_constraint_snapshot_wait(self.wait.as_mut());
        self.status(code)
    }

    fn persist_if_absent(&mut self, version: i64)
        -> Result<i64, SnapshotWaitError<i32>>
    {
        let reply = ffi::persist_constraint_snapshot(self.wait.as_mut(), version);
        self.version(reply)
    }

    fn hold(&mut self, version: i64) -> Result<(), SnapshotWaitError<i32>> {
        let code = ffi::hold_waited_constraint_snapshot(self.wait.as_mut(), version);
        self.status(code)
    }

    fn reset_wait_context(&mut self) {
        ffi::reset_constraint_snapshot_wait(self.wait.as_mut());
    }

    fn finish(&mut self, commit: bool) -> Result<(), SnapshotWaitError<i32>> {
        let code = ffi::finish_constraint_snapshot_wait(self.wait.as_mut(), commit);
        self.status(code)
    }

    fn record_version(&mut self, version: i64) {
        ffi::record_waited_constraint_snapshot(self.wait.as_mut(), version);
    }

    fn transition(
        &mut self, phase: SnapshotPhase,
        outcome: Result<(), SnapshotWaitError<i32>>,
    ) -> Result<(), i32> {
        let code = match outcome {
            Ok(()) => 0,
            Err(SnapshotWaitError::NotInitialized) => self.not_initialized,
            Err(SnapshotWaitError::Discarded) => self.discarded,
            Err(SnapshotWaitError::Engine(code)) => code,
        };
        match ffi::transition_constraint_snapshot_wait(self.wait.as_mut(), phase == SnapshotPhase::Validate, code) {
            0 => Ok(()),
            code => Err(code),
        }
    }
}

fn wait_for_constraint_snapshot(
    wait: Pin<&mut ffi::ConstraintSnapshotWait>, initialized: bool, version: i64,
    not_initialized: i32, discarded: i32,
) -> i32 {
    let mut wire = ConstraintSnapshotWaitWire { wait, not_initialized, discarded };
    constraint_snapshot::wait_for_snapshot(&mut wire, initialized, version).err().unwrap_or(0)
}

struct CheckPublicationWire<'a>(Pin<&'a mut ffi::CheckValidationPublisher>);

impl crate::check_constraint::ValidationPublisher for CheckPublicationWire<'_> {
    type Error = i32;

    fn prepare(&mut self, added_id: Option<u64>) -> Result<usize, i32> {
        let copy = ffi::copy_check_validation_publication(self.0.as_mut(), added_id.is_some(), added_id.unwrap_or(0));
        service_result(copy.code)?;
        Ok(copy.count)
    }

    fn constraint(&mut self, slot: usize) -> Option<crate::check_constraint::PublicationConstraint> {
        let item = ffi::select_check_publication_constraint(self.0.as_mut(), slot);
        item.present.then_some(crate::check_constraint::PublicationConstraint {
            id: item.id, not_null: item.not_null, validated: item.validated, changes_validation: item.changes_validation,
        })
    }

    fn prepare_timeout(&mut self) -> Result<(), i32> {
        service_result(ffi::prepare_check_publication_timeout(&self.0))
    }

    fn publish_hidden(&mut self) -> Result<bool, i32> {
        let result = ffi::publish_hidden_check_validation(self.0.as_mut());
        service_result(result.code)?;
        Ok(result.present)
    }

    fn named_column(&mut self) -> Option<u64> {
        let column = ffi::prepare_named_check_publication(self.0.as_mut());
        column.present.then_some(column.id)
    }

    fn mark_column_not_null(&mut self, id: u64) -> Result<(), i32> {
        service_result(ffi::mark_check_publication_column_not_null(self.0.as_mut(), id))
    }

    fn refresh_named(&mut self) -> Result<bool, i32> {
        let result = ffi::refresh_named_check_publication(self.0.as_mut());
        service_result(result.code)?;
        Ok(result.present)
    }

    fn is_column_nullable(&mut self, id: u64) -> Result<bool, i32> {
        let result = ffi::read_check_publication_nullability(&self.0, id);
        service_result(result.code)?;
        Ok(result.nullable)
    }

    fn before_named_publish(&mut self) {
        ffi::before_named_check_publication(&self.0);
    }

    fn publish_named(&mut self) -> Result<(), i32> {
        service_result(ffi::publish_named_check_validation(self.0.as_mut()))
    }
}

fn publish_check_validation(
    publisher: Pin<&mut ffi::CheckValidationPublisher>, operation: ffi::CheckPublicationOperation,
    target_id: u64, hidden_table: bool,
) -> ffi::CheckPublicationResult {
    use crate::check_constraint::{publish_validation, PublicationError, ValidationOperation};
    use ffi::{CheckPublicationOperation as Wire, CheckPublicationStatus as Status};
    let operation = match operation {
        Wire::Add => ValidationOperation::Add,
        Wire::ChangeState => ValidationOperation::ChangeState,
        _ => ValidationOperation::Other,
    };
    let (status, code) = match publish_validation(&mut CheckPublicationWire(publisher), operation, target_id, hidden_table) {
        Ok(()) => (Status::Ready, 0),
        Err(PublicationError::Service(code)) => (Status::Engine, code),
        Err(PublicationError::Named(code)) => (Status::Named, code),
        Err(PublicationError::InvalidConstraint) => (Status::InvalidConstraint, 0),
        Err(PublicationError::HiddenTableMissing) => (Status::HiddenTableMissing, 0),
        Err(PublicationError::ConstraintMissing) => (Status::ConstraintMissing, 0),
    };
    ffi::CheckPublicationResult { status, code }
}

struct CheckValidationWire<'a>(Pin<&'a mut ffi::CheckValidationReader>);

impl crate::check_constraint::ValidationProbe for CheckValidationWire<'_> {
    type Error = i32;

    fn prepare(&mut self, predicate: &[u8]) -> Result<(), i32> {
        service_result(ffi::prepare_check_validation(self.0.as_mut(), predicate))
    }

    fn before_query(&mut self) {
        ffi::before_check_validation_query(self.0.as_mut());
    }

    fn found_violation(&mut self) -> Result<bool, i32> {
        let row = ffi::query_check_validation(self.0.as_mut());
        service_result(row.code).map(|()| row.found)
    }
}

fn validate_check_scan(
    reader: Pin<&mut ffi::CheckValidationReader>, predicate: &[u8],
    empty_table: bool, check: bool, alter_state: bool,
) -> ffi::CheckValidationResult {
    use crate::check_constraint::{validate_constraint, validation_kind, ValidationError};
    use ffi::CheckValidationStatus as Status;

    let kind = validation_kind(empty_table, check, alter_state);
    let (status, code) = match validate_constraint(&mut CheckValidationWire(reader), kind, predicate) {
        Ok(()) => (Status::Valid, 0),
        Err(ValidationError::Engine(code)) => (Status::EngineError, code),
        Err(ValidationError::MissingPredicate) => (Status::MissingPredicate, 0),
        Err(ValidationError::TableNotEmpty) => (Status::TableNotEmpty, 0),
        Err(ValidationError::CheckViolated) => (Status::CheckViolated, 0),
        Err(ValidationError::InvalidNull) => (Status::InvalidNull, 0),
    };
    ffi::CheckValidationResult { code, status }
}

impl AsRef<[u8]> for ffi::IndexColumnName<'_> {
    fn as_ref(&self) -> &[u8] {
        self.text
    }
}

impl From<crate::foreign_key::ValidationSide> for ffi::ForeignKeyValidationSide {
    fn from(side: crate::foreign_key::ValidationSide) -> Self {
        use crate::foreign_key::ValidationSide;
        match side {
            ValidationSide::Source => Self::Source,
            ValidationSide::Parent => Self::Parent,
            ValidationSide::Child => Self::Child,
        }
    }
}

struct ForeignKeyValidationWire<'a>(Pin<&'a mut ffi::ForeignKeyValidationCatalog>);

impl crate::foreign_key::ValidationCatalog for ForeignKeyValidationWire<'_> {
    type Error = i32;

    fn table(
        &mut self, side: crate::foreign_key::ValidationSide, id: u64,
    ) -> Result<Option<crate::foreign_key::ValidationTable>, i32> {
        let fact = ffi::read_foreign_key_validation_table(self.0.as_mut(), side.into(), id);
        service_result(fact.code)?;
        Ok(fact.found.then_some(crate::foreign_key::ValidationTable {
            database_id: fact.database_id,
            recycled: fact.recycled,
        }))
    }

    fn database(&mut self, side: crate::foreign_key::ValidationSide, id: u64) -> Result<Option<bool>, i32> {
        let fact = ffi::read_foreign_key_validation_database(self.0.as_mut(), side.into(), id);
        service_result(fact.code)?;
        Ok(fact.found.then_some(fact.recycled))
    }

    fn foreign_key(&mut self, id: i64) -> Result<Option<crate::foreign_key::ValidationEndpoints>, i32> {
        let fact = ffi::read_foreign_key_validation_key(self.0.as_mut(), id);
        Ok(fact.found.then_some(crate::foreign_key::ValidationEndpoints {
            parent_id: fact.parent_id,
            child_id: fact.child_id,
        }))
    }
}

fn bind_foreign_key_validation_catalog(
    catalog: Pin<&mut ffi::ForeignKeyValidationCatalog>, source_id: u64, foreign_key_id: i64,
) -> ffi::ForeignKeyValidationBinding {
    use crate::foreign_key::{bind_validation_catalog, ValidationCatalogError as Error};
    use ffi::ForeignKeyValidationCatalogStatus as Status;

    let (status, code) = match bind_validation_catalog(&mut ForeignKeyValidationWire(catalog), source_id, foreign_key_id) {
        Ok(()) => (Status::Ready, 0),
        Err(Error::Catalog(code)) => (Status::CatalogError, code),
        Err(Error::TableUnavailable) => (Status::TableUnavailable, 0),
        Err(Error::ForeignKeyMissing) => (Status::ForeignKeyMissing, 0),
        Err(Error::DatabaseMissing) => (Status::DatabaseMissing, 0),
    };
    ffi::ForeignKeyValidationBinding { code, status }
}

struct ForeignKeyPublicationWire<'a>(Pin<&'a mut ffi::ForeignKeyValidationPublisher>);

impl crate::foreign_key::ValidationPublisher for ForeignKeyPublicationWire<'_> {
    type Error = i32;

    fn prepare(&mut self) -> Result<usize, i32> {
        let prepared = ffi::prepare_foreign_key_publication(self.0.as_mut());
        service_result(prepared.code)?;
        Ok(prepared.key_count)
    }

    fn prepare_timeout(&mut self) -> Result<(), i32> {
        service_result(ffi::prepare_foreign_key_publication_timeout(&self.0))
    }

    fn before_update(&mut self) {
        ffi::before_foreign_key_publication(&self.0);
    }

    fn mark_validated(&mut self) {
        ffi::mark_foreign_key_validated(self.0.as_mut());
    }

    fn refresh_table_name(&mut self) -> Result<(), i32> {
        service_result(ffi::refresh_foreign_key_publication_name(self.0.as_mut()))
    }

    fn publish_named(&mut self) -> Result<(), i32> {
        service_result(ffi::publish_named_foreign_key_validation(self.0.as_mut()))
    }

    fn publish_hidden(&mut self) -> Result<(), i32> {
        service_result(ffi::publish_hidden_foreign_key_validation(self.0.as_mut()))
    }
}

fn publish_foreign_key_validation(
    publisher: Pin<&mut ffi::ForeignKeyValidationPublisher>, hidden_table: bool,
) -> ffi::ForeignKeyPublicationResult {
    use crate::foreign_key::{publish_validation, ValidationPublicationError};

    let (code, invalid_key_count) = match publish_validation(&mut ForeignKeyPublicationWire(publisher), hidden_table) {
        Ok(()) => (0, false),
        Err(ValidationPublicationError::InvalidKeyCount) => (0, true),
        Err(ValidationPublicationError::Service(code)) => (code, false),
    };
    ffi::ForeignKeyPublicationResult { code, invalid_key_count }
}

struct ForeignKeyRollbackWire<'a>(Pin<&'a mut ffi::ForeignKeyValidationRollback>);

impl crate::foreign_key::ValidationRollback for ForeignKeyRollbackWire<'_> {
    type Error = i32;

    fn prepare(&mut self) -> Result<(), i32> {
        service_result(ffi::copy_foreign_key_validation_rollback(self.0.as_mut()))
    }

    fn refresh_table_name(&mut self) -> Result<bool, i32> {
        let refreshed = ffi::refresh_foreign_key_rollback_name(self.0.as_mut());
        service_result(refreshed.code)?;
        Ok(refreshed.present)
    }

    fn state(&self) -> crate::check_constraint::ConstraintRollbackState {
        ffi::read_foreign_key_rollback_state(&self.0).into()
    }

    fn prepare_drop(&mut self) -> Result<(), i32> {
        service_result(ffi::prepare_foreign_key_rollback_drop(self.0.as_mut()))
    }

    fn restore_state(&mut self, enabled: Option<bool>, relied: Option<bool>, validated: Option<bool>) -> Result<(), i32> {
        service_result(ffi::restore_foreign_key_rollback_flags(
            self.0.as_mut(), enabled.into(), relied.into(), validated.into(),
        ))
    }

    fn before_timeout(&mut self) {
        ffi::before_foreign_key_rollback_timeout(&self.0);
    }

    fn prepare_timeout(&mut self) -> Result<(), i32> {
        service_result(ffi::prepare_foreign_key_rollback_timeout(&self.0))
    }

    fn mark_internal(&mut self) {
        ffi::mark_foreign_key_rollback_internal(self.0.as_mut());
    }
}

fn prepare_foreign_key_validation_rollback(
    rollback: Pin<&mut ffi::ForeignKeyValidationRollback>, added: bool, hidden_table: bool,
) -> i32 {
    crate::foreign_key::prepare_validation_rollback(&mut ForeignKeyRollbackWire(rollback), added, hidden_table)
        .map_or_else(|code| code, |()| 0)
}

fn build_foreign_key_validation_query(
    child: &ffi::ForeignKeyValidationSource<'_>, child_columns: &[ffi::IndexColumnName<'_>],
    parent: &ffi::ForeignKeyValidationSource<'_>, parent_columns: &[ffi::IndexColumnName<'_>],
) -> ffi::ForeignKeyValidationQuery {
    use crate::foreign_key::{foreign_key_validation_query, ValidationQueryError, ValidationRelation};
    use ffi::ForeignKeyValidationStatus as Status;

    let (status, sql) = match foreign_key_validation_query(
        &ValidationRelation { database: child.database, table: child.table, hint: child.hint, columns: child_columns },
        &ValidationRelation { database: parent.database, table: parent.table, hint: parent.hint, columns: parent_columns },
    ) {
        Ok(sql) => (Status::Ready, sql),
        Err(ValidationQueryError::EmptyProjection) => (Status::EmptyProjection, Vec::new()),
        Err(ValidationQueryError::Allocation) => (Status::Allocation, Vec::new()),
    };
    ffi::ForeignKeyValidationQuery { status, sql }
}

fn bind_check_expression(binder: Pin<&mut ffi::CheckExpressionBinder>, count: usize, column_level: bool) -> i32 {
    use crate::check_constraint::{bind_expression, ExpressionError};
    use ffi::CheckExpressionDiagnostic as Diagnostic;

    let mut binder = CheckExpressionWire(binder);
    match bind_expression(&mut binder, count, column_level) {
        Ok(()) => 0,
        Err((slot, error)) => {
            let diagnostic = match error {
                ExpressionError::Service(code) => return code,
                ExpressionError::ImpureFunction => Diagnostic::ImpureFunction,
                ExpressionError::QualifiedColumn => Diagnostic::QualifiedColumn,
                ExpressionError::MissingColumn => Diagnostic::MissingColumn,
                ExpressionError::OtherColumn => Diagnostic::OtherColumn,
                ExpressionError::AutoIncrement => Diagnostic::AutoIncrement,
                ExpressionError::NonBoolean => Diagnostic::NonBoolean,
            };
            ffi::report_check_expression_error(binder.0.as_ref().get_ref(), diagnostic, slot)
        }
    }
}

fn check_table_skip_indexes(
    columns: &ffi::SkipIndexColumns,
    column_count: usize,
    limit: u64,
) -> ffi::SkipIndexCheck {
    use crate::column_attributes::{validate_skip_indexes, SkipIndexColumn, SkipIndexError};
    use ffi::SkipIndexDiagnostic as Diagnostic;

    let facts = (0..column_count).map(|slot| {
        let facts = ffi::read_skip_index_column(columns, slot);
        facts.available.then_some(if facts.indexed {
            SkipIndexColumn::Indexed {
                virtual_generated: facts.virtual_generated,
                forbidden: facts.forbidden,
                sum: facts.sum,
                sum_supported: facts.sum_supported,
            }
        } else {
            SkipIndexColumn::Unindexed
        })
    });
    let result = validate_skip_indexes(facts, limit, |slot| {
        let size = ffi::read_skip_index_size(columns, slot);
        service_result(size.code).map(|()| size.bytes)
    });
    let diagnostic = match result {
        Ok(()) => Diagnostic::None,
        Err(SkipIndexError::MissingColumn) => Diagnostic::MissingColumn,
        Err(SkipIndexError::VirtualColumn) => Diagnostic::VirtualColumn,
        Err(SkipIndexError::InvalidType) => Diagnostic::InvalidType,
        Err(SkipIndexError::SizeLimit) => Diagnostic::SizeLimit,
        Err(SkipIndexError::Storage(code)) => return ffi::SkipIndexCheck { code, diagnostic: Diagnostic::None },
    };
    ffi::SkipIndexCheck { code: 0, diagnostic }
}

fn plan_primary_key_application(
    action: ffi::PrimaryExecutionAction,
    members: usize,
    max_members: usize,
    alters_columns: bool,
) -> ffi::PrimaryApplicationPlan {
    use crate::primary_key::{self, Application, ApplicationError, ChangeAction};
    use ffi::PrimaryApplicationPlan as Plan;

    let Ok(action) = ChangeAction::try_from(action) else {
        return Plan::InvalidMembers;
    };
    match primary_key::plan_application(action, members, max_members, alters_columns) {
        Ok(Application::Drop) => Plan::Drop,
        Ok(Application::Set) => Plan::Set,
        Ok(Application::SetDuringRedefinition) => Plan::SetDuringRedefinition,
        Err(ApplicationError::InvalidMembers) => Plan::InvalidMembers,
        Err(ApplicationError::TooManyMembers) => Plan::TooManyMembers,
    }
}

struct DeclaredPrimaryWire<'a> {
    writer: Pin<&'a mut ffi::CreateTableElementWriter>,
    key: usize,
}

impl crate::primary_key::Writer for DeclaredPrimaryWire<'_> {
    type Error = i32;

    fn member(&self, slot: usize) -> Result<crate::primary_key::Member, i32> {
        let member = ffi::read_declared_primary_member(&self.writer, self.key, slot);
        service_result(member.code)?;
        Ok(crate::primary_key::Member {
            id: member.id,
            column_type: member.column_type.into(),
            already_rowkey: member.already_rowkey,
            string: member.string,
            string_lob: member.string_lob,
        })
    }

    fn install(&mut self, id: u64, position: Option<usize>, measure: bool) -> Result<i64, i32> {
        let result = ffi::install_declared_primary_member(self.writer.as_mut(), id, position.unwrap_or(0), measure);
        service_result(result.code)?;
        Ok(result.bytes)
    }

    fn finish_member(&mut self, id: u64, record_rowkey: bool) -> Result<bool, i32> {
        let result = ffi::finish_declared_primary_member(self.writer.as_mut(), id, record_rowkey);
        service_result(result.code)?;
        Ok(result.explicit_null)
    }

    fn apply_options(&mut self) -> Result<(), i32> {
        service_result(ffi::apply_declared_primary_options(self.writer.as_mut(), self.key))
    }
}

impl From<ffi::CreationStorageLimits> for crate::table_elements::StorageLimits {
    fn from(limits: ffi::CreationStorageLimits) -> Self {
        Self {
            row_bytes: limits.row_bytes,
            varchar_bytes: limits.varchar_bytes,
            lob_handle_bytes: limits.lob_handle_bytes,
            key_bytes: limits.key_bytes,
        }
    }
}

impl From<ffi::CreationColumnWidth> for crate::table_elements::ColumnWidth {
    fn from(width: ffi::CreationColumnWidth) -> Self {
        Self {
            bytes: width.bytes,
            varchar: width.varchar,
            lob_max: width.lob.then_some(width.lob_max),
        }
    }
}

fn validate_creation_storage(
    ctx: &ffi::CreateTableCompileAdapter,
    column_count: usize,
    inrow_threshold: i64,
    limits: ffi::CreationStorageLimits,
) -> ffi::CreationStorageResult {
    use crate::table_elements::{validate_storage, StorageColumn, StorageError, StorageKey};
    use ffi::CreationStorageStatus as Status;
    let columns = (0..column_count).map(|slot| {
        let facts = ffi::creation_storage_column(ctx, slot);
        service_result(facts.code)?;
        let key = match (facts.rowkey, facts.string_lob) {
            (true, true) => StorageKey::LobRowKey,
            (true, false) => StorageKey::RowKey,
            (false, _) => StorageKey::Data,
        };
        Ok(StorageColumn {
            width: facts.width.into(),
            collection_default: facts.collection.then_some(facts.collection_default),
            key,
        })
    });
    let mut response = ffi::CreationStorageResult {
        status: Status::Valid, code: 0, slot: 0, max_length: 0, data_bytes: 0, key_bytes: 0,
    };
    response.status = match validate_storage(columns, inrow_threshold, limits.into()) {
        Ok(()) => Status::Valid,
        Err(StorageError::Read(code)) => { response.code = code; Status::ReadError }
        Err(StorageError::ColumnLength { slot, max }) => {
            response.slot = slot;
            response.max_length = max;
            Status::ColumnLength
        }
        Err(StorageError::RowSize { data_bytes, key_bytes }) => {
            response.data_bytes = data_bytes;
            response.key_bytes = key_bytes;
            Status::RowSize
        }
    };
    response
}

impl crate::table_elements::Writer for TableElementWire<'_> {
    type Error = i32;

    fn prepare_column(&mut self, slot: usize) -> Result<crate::table_elements::Column, i32> {
        let facts = ffi::prepare_creation_column(self.0.as_mut(), slot);
        service_result(facts.code)?;
        Ok(crate::table_elements::Column {
            id: facts.id,
            width: facts.width.into(),
            string_key: facts.string_key,
            inline_primary: facts.inline_primary,
            explicit_null: facts.explicit_null,
            unique: facts.unique,
            auto_increment: facts.auto_increment,
            timestamp: facts.timestamp,
            visible: facts.visible,
        })
    }

    fn preserve_generated_default(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::preserve_creation_generated_default(self.0.as_mut(), slot))
    }

    fn column_key_bytes(&self, slot: usize) -> Result<i64, i32> {
        let length = ffi::creation_column_key_length(self.0.as_ref().get_ref(), slot);
        service_result(length.code)?;
        Ok(length.bytes)
    }

    fn apply_column_key(&mut self, slot: usize, key: crate::table_elements::ColumnKey) -> Result<(), i32> {
        use crate::table_elements::ColumnKey;
        use ffi::CreationColumnKey as Wire;
        let key = match key {
            ColumnKey::None => Wire::None,
            ColumnKey::Primary => Wire::Primary,
            ColumnKey::HeapPrimary => Wire::HeapPrimary,
        };
        service_result(ffi::apply_creation_column_key(self.0.as_mut(), slot, key))
    }

    fn publish_column(&mut self, slot: usize, timestamp: crate::table_elements::TimestampPosition) -> Result<(), i32> {
        use crate::table_elements::TimestampPosition;
        use ffi::CreationTimestampPosition as Wire;
        let timestamp = match timestamp {
            TimestampPosition::None => Wire::None,
            TimestampPosition::First => Wire::First,
            TimestampPosition::Later => Wire::Later,
        };
        service_result(ffi::publish_creation_column(self.0.as_mut(), slot, timestamp))
    }

    fn publish_hidden_columns(&mut self) -> Result<(), i32> {
        service_result(ffi::publish_creation_hidden_columns(self.0.as_mut()))
    }

    fn has_user_column(&self) -> Result<bool, i32> {
        let result = ffi::creation_user_column(self.0.as_ref().get_ref());
        service_result(result.code)?;
        Ok(result.present)
    }

    fn apply_table_primary(&mut self, slot: usize, heap: bool) -> Result<(), i32> {
        use crate::primary_key::{apply, Context, Error, Layout};

        let ctx = ffi::declared_primary_context(&self.0, slot);
        service_result(ctx.code)?;
        let context = Context {
            members: ctx.members,
            rowkeys: ctx.rowkeys,
            max_columns: ctx.max_columns,
            max_bytes: ctx.max_bytes,
            layout: if heap { Layout::Heap } else { Layout::Index },
        };
        let result = apply(context, &mut DeclaredPrimaryWire { writer: self.0.as_mut(), key: slot });
        match result {
            Ok(()) => Ok(()),
            Err(Error::Service(code)) => Err(code),
            Err(Error::Member { slot: member, diagnostic }) => {
                service_result(ffi::report_declared_primary_error(&self.0, slot, member, diagnostic.into()))
            }
        }
    }

    fn finish_columns(&mut self, auto_increment: Option<u64>) {
        ffi::finalize_creation_column_ids(
            self.0.as_mut(), auto_increment.is_some(), auto_increment.unwrap_or_default(),
        );
    }
}

fn apply_creation_element_order(
    writer: Pin<&mut ffi::CreateTableElementWriter>,
    order: &TableElementOrder,
    heap: bool,
    query_columns: bool,
    has_primary_key: bool,
    limits: ffi::CreationElementLimits,
    indexes: &mut Vec<usize>,
) -> ffi::CreationElementResult {
    use crate::table_elements::{self, Error};
    use ffi::CreationElementStatus as Status;
    let result = table_elements::apply(
        order.0.iter().copied(),
        table_elements::Pass { heap, query_columns, has_primary_key },
        table_elements::Limits {
            indexes: limits.indexes,
            storage: limits.storage.into(),
        },
        indexes,
        &mut TableElementWire(writer),
    );
    let mut response = ffi::CreationElementResult {
        status: Status::Applied, code: 0, slot: 0, max_length: 0,
    };
    response.status = match result {
        Ok(()) => Status::Applied,
        Err(Error::Service(code)) => { response.code = code; Status::Service }
        Err(Error::ColumnLength { slot, max }) => {
            response.slot = slot;
            response.max_length = max;
            Status::ColumnLength
        }
        Err(Error::RowSize) => Status::RowSize,
        Err(Error::DuplicatePrimary) => Status::DuplicatePrimary,
        Err(Error::MultipleInlinePrimary) => Status::MultipleInlinePrimary,
        Err(Error::PrimaryNullable) => Status::PrimaryNullable,
        Err(Error::KeyLength) => Status::KeyLength,
        Err(Error::InvalidKeyColumn(slot)) => { response.slot = slot; Status::InvalidKeyColumn }
        Err(Error::TooManyKeys) => Status::TooManyKeys,
        Err(Error::DuplicateAutoIncrement) => Status::DuplicateAutoIncrement,
        Err(Error::InvisibleColumns) => Status::InvisibleColumns,
        Err(Error::NoUserColumns) => Status::NoUserColumns,
        Err(Error::InvalidElement) => Status::InvalidElement,
    };
    response
}

fn creation_column_collation() -> crate::table_creation::ColumnNameCollation {
    crate::table_creation::ColumnNameCollation {
        character_count: ffi::creation_column_name_chars,
        hash: ffi::creation_column_name_hash,
        equal: ffi::creation_column_names_equal,
    }
}

impl crate::partition_keys::CreationPartitionChecks for TableDefinitionWire<'_> {
    type Error = i32;

    fn primary_partition_key_count(&self) -> usize {
        ffi::creation_primary_partition_key_count(&self.0)
    }

    fn generated_key(&self, slot: usize) -> Result<Option<u64>, i32> {
        let fact = ffi::read_creation_generated_partition_key(&self.0, slot);
        service_result(fact.code)?;
        Ok(fact.generated.then_some(fact.column_id))
    }

    fn rebind_generated_key(&mut self, column_id: u64) -> Result<(), i32> {
        service_result(ffi::rebind_creation_generated_partition_key(self.0.as_mut(), column_id))
    }

    fn check_primary_key_coverage(&mut self) -> Result<(), i32> {
        service_result(ffi::check_creation_partition_coverage(self.0.as_mut()))
    }
}

impl TableDefinitionCompiler for TableDefinitionWire<'_> {
    type Error = i32;

    fn target(&mut self, name: TableNameSyntax<'_>) -> Result<DefinitionTarget, i32> {
        let fact = ffi::resolve_creation_target(self.0.as_mut(), table_name_input(&name));
        service_result(fact.code)?;
        Ok(DefinitionTarget {
            name: table_name_fact(fact.name),
            protected: fact.protected_database,
        })
    }

    fn initialize(&mut self, target: &TableName) -> Result<(), i32> {
        service_result(ffi::initialize_creation_schema(
            self.0.as_mut(),
            bound_table(target),
        ))
    }

    fn encoding_options(&mut self, options: &[EncodingOption<'_>]) -> Vec<EncodingLookupResult> {
        lookup_encoding_options(options)
    }

    fn database_encoding(&mut self) -> Result<DatabaseEncoding, i32> {
        let fact = ffi::read_creation_database_encoding(self.0.as_ref().get_ref());
        service_result(fact.code)?;
        Ok(DatabaseEncoding { charset: fact.charset, collation: fact.collation })
    }

    fn column_name_limits(&self) -> (usize, usize) {
        let limits = ffi::creation_column_name_limits();
        (limits.columns, limits.length)
    }

    fn column_name_collation(&self) -> crate::table_creation::ColumnNameCollation {
        creation_column_collation()
    }

    fn apply_element_plan(
        &mut self,
        plan: TableElementPlan<'_>,
        target: &TableName,
        organization: sql_parser::TableOrganization,
        encoding: DatabaseEncoding,
        indexes: &mut Vec<usize>,
    ) -> Result<(), i32> {
        let (columns, column_session_status) = if plan.columns.is_empty() {
            (Vec::new(), 0)
        } else {
            let facts = ffi::read_creation_column_facts(self.0.as_ref().get_ref());
            let columns = plan.columns.into_iter().map(|column| {
                bind_column_declaration(
                    column.declaration, &target.database, &target.table, facts.options, facts.context,
                )
            }).collect();
            (columns, facts.code)
        };
        let wire = ffi::CreationElementPlan {
            has_declarations: plan.has_declarations,
            query_columns: plan.query_columns,
            columns,
            column_session_status,
            primary_keys: plan.primary_keys.into_iter().map(|key| ffi::CreationPrimaryKey {
                columns: key.names.iter().map(|node| ffi::IndexColumnName { text: node.as_text() }).collect(),
                hash: key.hash,
                has_comment: key.comment.is_some(),
                comment: key.comment.unwrap_or_default(),
            }).collect(),
        };
        service_result(ffi::apply_creation_elements(
            self.0.as_mut(), &wire, &TableElementOrder(plan.effects),
            organization == sql_parser::TableOrganization::Heap, encoding.charset, encoding.collation, indexes,
        ))
    }

    fn query_environment(&self) -> crate::table_creation::QueryEnvironment {
        let facts = ffi::read_creation_query_environment(&self.0);
        crate::table_creation::QueryEnvironment {
            has_parameters: facts.has_parameters,
            prepare_protocol: facts.prepare_protocol,
            initialized: facts.initialized,
        }
    }

    fn compile_select(&mut self, query: &Node, specified_columns: bool) -> Result<(), i32> {
        service_result(ffi::compile_creation_select(
            self.0.as_mut(),
            query,
            specified_columns,
        ))
    }

    fn project_select(&mut self) -> Result<(), i32> {
        service_result(ffi::project_creation_select(self.0.as_mut()))
    }

    fn has_physical_primary(&self) -> bool {
        ffi::creation_has_physical_primary(&self.0)
    }

    fn begin_options(&mut self, encoding: DatabaseEncoding, layout: crate::table_storage::KeyLayout)
        -> Result<(crate::scalar_table_option::Context, crate::storage_chunk::Limits), i32> {
        let layout = ffi::CreationKeyLayout {
            heap: layout.heap,
            has_physical_primary: layout.has_physical_primary,
            tablet_sequence_mode: layout.needs_tablet_sequence(),
        };
        let facts = ffi::begin_creation_options(self.0.as_mut(), encoding.charset, encoding.collation, &layout);
        service_result(facts.code)?;
        Ok((facts.scalar.into(), facts.chunk.into()))
    }

    fn apply_scalar_option(&mut self, bound: crate::scalar_table_option::Binding<'_>) -> Result<(), i32> {
        let wire = encode_scalar_table_option(bound);
        service_result(ffi::apply_creation_scalar_option(self.0.as_mut(), &wire))
    }

    fn apply_json_storage(&mut self, bound: crate::storage_chunk::JsonStorage<'_>) -> Result<(), i32> {
        let wire = encode_json_storage(bound);
        service_result(ffi::apply_creation_json_storage(self.0.as_mut(), &wire))
    }

    fn storage_facts(&self) -> Result<crate::table_storage::Facts, i32> {
        let facts = ffi::read_creation_storage_options(&self.0);
        service_result(facts.code)?;
        Ok(crate::table_storage::Facts {
            tablet_size: (facts.tablet_size != -1).then_some(facts.tablet_size),
            progressive_merge_num: (facts.progressive_merge_num != 0).then_some(facts.progressive_merge_num),
            explicit_format: facts.explicit_format,
            explicit_compressor: facts.explicit_compressor,
            max_compressor_buffer: facts.max_compressor_buffer,
            lob_threshold: facts.has_lob_threshold.then_some(facts.lob_threshold),
            session_lob_threshold: facts.session_lob_threshold,
            lob_bounds: facts.min_lob_threshold..=facts.max_lob_threshold,
            auto_increment_cache: (facts.auto_increment_cache != 0).then_some(facts.auto_increment_cache),
            semistruct_encoding: facts.semistruct_encoding,
        })
    }

    fn apply_storage(&mut self, storage: crate::table_storage::Storage<'_>) -> Result<(), i32> {
        use crate::table_storage::Compression;
        use ffi::CreationCompression;
        let (compression, compressor_name) = match storage.compression {
            Compression::Explicit => (CreationCompression::Explicit, &[][..]),
            Compression::Configured(name) => (CreationCompression::Configured, name),
            Compression::NameTooLong => (CreationCompression::NameTooLong, &[][..]),
            Compression::Unknown => (CreationCompression::Unknown, &[][..]),
        };
        let (valid_lob_threshold, lob_threshold) = match storage.lob_threshold {
            Ok(value) => (true, value),
            Err(value) => (false, value),
        };
        let options = ffi::CreationStorageOptions {
            tablet_size: storage.tablet_size,
            progressive_merge_num: storage.progressive_merge_num,
            use_default_format: storage.default_format.is_some(),
            default_format: storage.default_format.as_deref().unwrap_or_default().as_bytes(),
            compression,
            compressor_name,
            lob_threshold,
            valid_lob_threshold,
            set_auto_increment_cache: storage.auto_increment_cache.is_some(),
            auto_increment_cache: storage.auto_increment_cache.unwrap_or_default(),
            semistruct_supported: storage.semistruct_supported,
        };
        service_result(ffi::apply_creation_storage_options(self.0.as_mut(), &options))
    }

    fn bind_partition(&mut self, partition: Option<&PartitionDefinition<'_>>) -> Result<(), i32> {
        service_result(ffi::apply_creation_partition_layout(self.0.as_mut(), &partition_wire(partition)))?;
        if partition.is_some() {
            crate::partition_keys::validate_creation_partition_keys(self)?;
        }
        Ok(())
    }

    fn complete_schema(&mut self, if_not_exists: bool, add_tablet_sequence: bool) -> Result<(), i32> {
        service_result(ffi::complete_creation_schema(
            self.0.as_mut(),
            if_not_exists,
            add_tablet_sequence,
        ))
    }

    fn begin_indexes(&mut self) -> usize {
        ffi::begin_creation_indexes(self.0.as_mut())
    }

    fn apply_index(&mut self, index: &TableIndex<'_>) -> Result<(), i32> {
        let default_placement = TableIndexPlacement::DEFAULT;
        let mut wire = ffi::CreationIndex {
            declared: false,
            columns: Vec::new(),
            implicit_columns: Vec::new(),
            table_primary: false,
            column_primary: false,
            form: ffi::IndexForm::Unique,
            global: default_placement.global,
            scope_specified: default_placement.specified,
            local_with_partition: default_placement.local_with_partition,
            hash_method: false,
            has_name: false,
            name: &[],
            options: encode_index_options(crate::index_options::IndexOptions::default()),
            has_partition: false,
            partition: partition_wire(None),
        };
        match index {
            TableIndex::Explicit { syntax, columns, placement } => {
                wire.declared = true;
                wire.columns = columns.iter().map(index_column_input).collect();
                wire.form = index_form(syntax.kind);
                wire.global = placement.global;
                wire.scope_specified = placement.specified;
                wire.local_with_partition = placement.local_with_partition;
                wire.hash_method = syntax.method == IndexMethod::Hash;
                wire.has_name = syntax.name.is_some();
                wire.name = syntax.name.unwrap_or_default();
                wire.options = encode_index_options(crate::index_options::IndexOptions::bind(syntax.options, false));
                wire.has_partition = syntax.partition.is_some();
                wire.partition = bind_optional_partition(syntax.partition);
            }
            TableIndex::PrimaryKey(columns) => {
                wire.table_primary = true;
                wire.implicit_columns = columns.iter().map(|column|
                    ffi::IndexColumnName { text: column.as_text() }).collect();
            }
            TableIndex::Column { name, primary } => {
                wire.column_primary = *primary;
                wire.implicit_columns.push(ffi::IndexColumnName { text: name });
            }
        }
        service_result(ffi::apply_creation_index(self.0.as_mut(), &wire))
    }

    fn finish_indexes(&mut self, validate: bool) -> Result<(), i32> {
        service_result(ffi::finish_creation_indexes(self.0.as_mut(), validate))
    }

    fn apply_foreign_key(&mut self, key: &ForeignKeyDeclaration<'_>) -> Result<(), i32> {
        service_result(ffi::apply_creation_foreign_key(self.0.as_mut(), &foreign_key_wire(key)))
    }

    fn existing_check_names(&self) -> Vec<Box<[u8]>> {
        ffi::existing_creation_checks(self.0.as_ref().get_ref()).into_iter()
            .map(|name| name.text.into_boxed_slice()).collect()
    }

    fn generate_check_name(&mut self) -> Result<Box<[u8]>, i32> {
        let next = ffi::generate_creation_check_name(self.0.as_ref().get_ref());
        service_result(next.code)?;
        Ok(next.name.into_boxed_slice())
    }

    fn apply_check(&mut self, check: &crate::check_constraint::CheckConstraint<'_>) -> Result<(), i32> {
        service_result(ffi::apply_creation_check(self.0.as_mut(), check.expression,
            &check.name, check.generated, check.enforced))
    }

    fn retain_partition_expressions(&mut self) -> Result<(), i32> {
        service_result(ffi::retain_creation_partitions(self.0.as_mut()))
    }

    fn apply_parallel_hint(&mut self, hint: ParallelHint) -> Result<(), i32> {
        service_result(ffi::apply_creation_parallel_hint(self.0.as_mut(), hint.into()))
    }
}

struct CreateTableServiceWire<'a>(Pin<&'a mut ffi::CreateTableExecutionAdapter>);

fn table_creation_result(result: &Result<(), CreationError<i32>>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(CreationError::Catalog(code)) => *code,
        Err(CreationError::MissingSchemaVersion) => ERR_UNEXPECTED,
    }
}

impl CreateTableService for CreateTableServiceWire<'_> {
    type Error = i32;

    fn prepare_table(&mut self) -> Result<(), i32> {
        service_result(ffi::prepare_table_write(self.0.as_mut()))
    }

    fn release_schema(&mut self) -> Result<(), i32> {
        service_result(ffi::release_table_definition_snapshot(self.0.as_mut()))
    }

    fn create(&mut self) -> Result<PublishedTable, i32> {
        let fact = ffi::write_created_table(self.0.as_mut());
        service_result(fact.code)?;
        Ok(PublishedTable {
            id: valid_object_id(fact.id),
            schema_version: fact.has_version.then_some(fact.version),
            did_nothing: fact.did_nothing,
        })
    }

    fn begin_staging(&mut self) -> Result<StagingIdentity, i32> {
        let fact = ffi::begin_create_staging(self.0.as_mut());
        service_result(fact.code)?;
        Ok(StagingIdentity {
            session: fact.session_id,
            timestamp_us: fact.timestamp_us,
        })
    }

    fn prepare_staging(&mut self, name: &[u8]) -> Result<(), i32> {
        service_result(ffi::prepare_create_staging(self.0.as_mut(), name))
    }

    fn refresh_schema(&mut self, version: i64) -> Result<(), i32> {
        service_result(ffi::refresh_created_table(self.0.as_mut(), version))
    }

    fn populate(&mut self) -> Result<i64, i32> {
        let fact = ffi::populate_created_table(self.0.as_mut());
        service_result(fact.code)?;
        Ok(fact.affected_rows)
    }

    fn before_publish(&mut self) {
        ffi::before_created_table_publication(self.0.as_mut());
    }

    fn publish(&mut self) -> Result<(), PublishError<i32>> {
        let fact = ffi::publish_created_table(self.0.as_mut());
        if fact.retry {
            Err(PublishError::Busy)
        } else {
            service_result(fact.code).map_err(PublishError::Service)
        }
    }

    fn recheck_retry(&mut self) -> Result<(), i32> {
        service_result(ffi::check_created_table_retry(self.0.as_mut()))
    }

    fn cleanup_staging(&mut self) {
        ffi::drop_create_staging(self.0.as_mut());
    }

    fn is_duplicate_table(&self, error: &i32) -> bool {
        ffi::is_create_table_duplicate(*error)
    }

    fn set_affected_rows(&mut self, rows: i64) {
        ffi::set_created_table_rows(self.0.as_mut(), rows);
    }

    fn record_staging(&mut self, result: &Result<(), CreationError<i32>>) {
        ffi::record_create_staging(self.0.as_mut(), table_creation_result(result));
    }

    fn restore_query(&mut self) -> Result<(), i32> {
        service_result(ffi::restore_create_query(self.0.as_mut()))
    }
}

struct TableCreationBinding(Result<Option<TableCreation>, TableCreationBindError<i32>>);

fn partition_elements_wire(elements: PartitionElements<'_>) -> Vec<ffi::BoundPartitionElement<'_>> {
    use ffi::PartitionElementKind as Kind;
    use sql_parser::PartitionKind;

    elements.iter().map(|entry| {
        let kind = match entry.syntax.kind {
            PartitionKind::Hash => Kind::Hash,
            PartitionKind::Range => Kind::Range,
            PartitionKind::List => Kind::List,
            _ => unreachable!("partition element has a supported kind"),
        };
        ffi::BoundPartitionElement {
            kind,
            name: entry.syntax.name,
            supported_engine: entry.supported_engine,
            values: entry.syntax.values,
            default_value: entry.syntax.default_value,
            subpartitions: partition_elements_wire(entry.subpartitions()),
        }
    }).collect()
}

fn stored_partition_function_source(
    text: &[u8], kind: ffi::StoredPartitionFunctionKind, inner_table: bool,
) -> ffi::StoredPartitionFunctionSource {
    use crate::partition_keys::{StoredFunctionKind, stored_function_source};
    use ffi::StoredPartitionFunctionKind as Wire;
    let kind = match kind {
        Wire::Hash => StoredFunctionKind::Hash,
        Wire::ExplicitKey => StoredFunctionKind::ExplicitKey,
        _ => StoredFunctionKind::Other,
    };
    match stored_function_source(text, kind, inner_table) {
        Ok(text) => ffi::StoredPartitionFunctionSource { text, allocation_failed: false },
        Err(_) => ffi::StoredPartitionFunctionSource { text: Vec::new(), allocation_failed: true },
    }
}

fn stored_partition_function_body(node: &Node) -> &Node {
    node.partition_value().expression
}

fn partition_function_wire(kind: crate::partition_keys::FunctionType) -> ffi::BoundPartitionFunction {
    use crate::partition_keys::FunctionType;
    use ffi::BoundPartitionFunction as Wire;
    match kind {
        FunctionType::Hash => Wire::Hash,
        FunctionType::Key => Wire::Key,
        FunctionType::ImplicitKey => Wire::ImplicitKey,
        FunctionType::Range => Wire::Range,
        FunctionType::RangeColumns => Wire::RangeColumns,
        FunctionType::List => Wire::List,
        FunctionType::ListColumns => Wire::ListColumns,
    }
}

struct PartitionFunctionWire<'a>(Pin<&'a mut ffi::PartitionFunctionBinder>);

impl crate::partition_keys::FunctionBinder for PartitionFunctionWire<'_> {
    type Error = i32;

    fn store_expression(&mut self, lowercase: bool) -> Result<(), i32> {
        service_result(ffi::store_partition_function_expression(self.0.as_mut(), lowercase))
    }

    fn bind_keys(&mut self, kind: crate::partition_keys::FunctionType) -> Result<(), i32> {
        service_result(ffi::bind_partition_function_keys(self.0.as_mut(), partition_function_wire(kind)))
    }

    fn apply_keys(&mut self) -> Result<(), i32> {
        service_result(ffi::apply_partition_function_keys(self.0.as_mut()))
    }
}

fn bind_partition_function(
    binder: Pin<&mut ffi::PartitionFunctionBinder>, family: ffi::PartitionFamily,
    implicit_key: bool, has_hash_context: bool,
) -> ffi::PartitionFunctionResult {
    use crate::partition_keys::{FunctionBindingError, bind_function};
    use ffi::{BoundPartitionFunction as Kind, PartitionFunctionStatus as Status};

    let (code, status, kind) = match bind_function(
        &mut PartitionFunctionWire(binder), partition_family(family), implicit_key, has_hash_context,
    ) {
        Ok(kind) => (0, Status::Bound, partition_function_wire(kind)),
        Err(FunctionBindingError::Binding(code)) => (code, Status::Bound, Kind::Hash),
        Err(FunctionBindingError::InvalidFamily) => (0, Status::InvalidFamily, Kind::Hash),
        Err(FunctionBindingError::MissingContext) => (0, Status::MissingContext, Kind::Hash),
    };
    ffi::PartitionFunctionResult { code, status, kind }
}

struct PartitionKeyExpressionWire<'a>(Pin<&'a mut ffi::PartitionKeyExpressionBinder>);

impl crate::partition_keys::ExpressionBinder for PartitionKeyExpressionWire<'_> {
    type Error = i32;

    fn resolve(&mut self, node: &Node) -> Result<bool, i32> {
        let fact = ffi::resolve_partition_key_expression(self.0.as_mut(), node);
        service_result(fact.code).map(|()| fact.generated_with_udf)
    }

    fn retain(&mut self) -> Result<(), i32> {
        service_result(ffi::retain_partition_key_expression(self.0.as_mut()))
    }

    fn key_count(&self) -> usize {
        ffi::partition_expression_key_count(&self.0)
    }

    fn keys_equal(&self, left: usize, right: usize) -> bool {
        ffi::partition_expression_keys_equal(&self.0, left, right)
    }
}

fn bind_partition_key_expressions(
    binder: Pin<&mut ffi::PartitionKeyExpressionBinder>, node: &Node, field_limit: usize, check_duplicates: bool,
) -> ffi::PartitionKeyExpressionResult {
    use crate::partition_keys::{ExpressionListError, bind_expression_list};
    use ffi::PartitionKeyExpressionStatus as Status;

    let (code, status, key) = match bind_expression_list(
        &mut PartitionKeyExpressionWire(binder), node, field_limit, check_duplicates,
    ) {
        Ok(()) => (0, Status::Bound, 0),
        Err(ExpressionListError::Bind(code)) => (code, Status::Bound, 0),
        Err(ExpressionListError::EmptyList) => (0, Status::EmptyList, 0),
        Err(ExpressionListError::TooManyFields) => (0, Status::TooManyFields, 0),
        Err(ExpressionListError::NestedRow) => (0, Status::NestedRow, 0),
        Err(ExpressionListError::GeneratedWithUdf) => (0, Status::GeneratedWithUdf, 0),
        Err(ExpressionListError::Duplicate(key)) => (0, Status::Duplicate, key),
    };
    ffi::PartitionKeyExpressionResult { code, status, key }
}

struct StoredDefaultWire<'a>(Pin<&'a mut ffi::StoredDefaultExpressionBinder>);

struct StoredEvaluationWire<'a>(Pin<&'a mut ffi::StoredDefaultEvaluator>);

impl crate::column_default::DefaultEvaluator for StoredEvaluationWire<'_> {
    type Error = i32;

    fn bind_source(&mut self, convert_schema_text: bool) -> Result<(), i32> {
        service_result(ffi::bind_stored_default_source(self.0.as_mut(), convert_schema_text))
    }

    fn transform(&mut self) -> Result<(), i32> {
        service_result(ffi::transform_stored_default(self.0.as_mut()))
    }

    fn evaluate(&mut self) -> Result<(), i32> {
        service_result(ffi::evaluate_stored_default_value(self.0.as_mut()))
    }

    fn cast(&mut self, target: crate::column_default::CastTarget, validate: bool) -> Result<(), i32> {
        let target = match target {
            crate::column_default::CastTarget::Scalar => ffi::StoredDefaultCast::Scalar,
            crate::column_default::CastTarget::EnumOrSet => ffi::StoredDefaultCast::EnumOrSet,
        };
        service_result(ffi::cast_stored_default_value(self.0.as_mut(), target, validate))
    }

    fn validate_assignment(&mut self) -> Result<(), i32> {
        service_result(ffi::validate_stored_default_assignment(self.0.as_mut()))
    }

    fn source_is_empty_literal(&self) -> bool {
        ffi::stored_default_source_is_empty(&self.0)
    }

    fn store_expression(&mut self, empty_literal: bool) -> Result<(), i32> {
        service_result(ffi::store_stored_default_expression(self.0.as_mut(), empty_literal))
    }

    fn publish_value(&mut self) -> Result<(), i32> {
        service_result(ffi::publish_stored_default_value(self.0.as_mut()))
    }
}

impl From<ffi::LiteralDefaultTarget> for crate::column_default::LiteralTarget {
    fn from(target: ffi::LiteralDefaultTarget) -> Self {
        use ffi::LiteralDefaultTarget as T;
        match target {
            T::EnumOrSet => Self::EnumOrSet,
            T::DateTime => Self::DateTime,
            T::MySqlDateTime => Self::MySqlDateTime,
            T::Time => Self::Time,
            T::DecimalInt => Self::DecimalInt,
            T::Number => Self::Number,
            T::SizedReal => Self::SizedReal,
            _ => Self::Other,
        }
    }
}

fn literal_default_conversion(facts: ffi::LiteralDefaultFacts) -> ffi::LiteralDefaultConversion {
    use crate::column_default::{literal_conversion, LiteralConversion, LiteralFacts};
    use ffi::LiteralDefaultConversion as C;

    match literal_conversion(LiteralFacts {
        target: facts.target.into(),
        null: facts.null,
        same_type: facts.same_type,
        string_collation_mismatch: facts.string_collation_mismatch,
        current_timestamp: facts.current_timestamp,
    }) {
        LiteralConversion::Skip => C::Skip,
        LiteralConversion::EnumOrSet => C::EnumOrSet,
        LiteralConversion::KeepCurrentTimestamp => C::KeepCurrentTimestamp,
        LiteralConversion::RejectCurrentTimestamp => C::RejectCurrentTimestamp,
        LiteralConversion::DecimalInt => C::DecimalInt,
        LiteralConversion::Number => C::Number,
        LiteralConversion::CheckRealAccuracy => C::CheckRealAccuracy,
        LiteralConversion::Scalar => C::Scalar,
    }
}

fn rounds_temporal_default(same_type: bool, target: ffi::LiteralDefaultTarget) -> bool {
    crate::column_default::rounds_temporal_literal(same_type, target.into())
}

fn bit_literal_default_fits(value: u64, precision: i32) -> bool {
    crate::column_default::bit_default_fits(value, precision)
}

fn text_literal_default_fits(character_count: i64, declared_length: i64) -> bool {
    crate::column_default::text_default_fits(character_count, declared_length)
}

fn trimmed_char_default_length(value: &[u8], padding: &[u8]) -> usize {
    crate::column_default::trim_char_padding(value, padding).len()
}

fn evaluate_stored_default(
    evaluator: Pin<&mut ffi::StoredDefaultEvaluator>, enum_or_set: bool, validate: bool,
) -> i32 {
    use crate::column_default::{evaluate_stored_default, CastTarget, Evaluation};

    let target = if enum_or_set { CastTarget::EnumOrSet } else { CastTarget::Scalar };
    let evaluation = if validate { Evaluation::Validate { target } } else { Evaluation::Materialize { target } };
    evaluate_stored_default(&mut StoredEvaluationWire(evaluator), evaluation)
        .map_or_else(|code| code, |()| 0)
}

impl crate::column_default::StoredDefaultBinder for StoredDefaultWire<'_> {
    type Error = i32;

    fn first_reference_arity(&self) -> Option<usize> {
        usize::try_from(ffi::first_stored_default_access_count(&self.0)).ok()
    }

    fn access_is_routine(&self, slot: usize) -> bool {
        ffi::stored_default_access_is_routine(&self.0, slot)
    }

    fn formalize(&mut self) -> Result<(), i32> {
        service_result(ffi::formalize_stored_default(self.0.as_mut()))
    }
}

fn bind_stored_default_expression(
    binder: Pin<&mut ffi::StoredDefaultExpressionBinder>,
) -> ffi::StoredDefaultResult {
    use crate::column_default::{bind_stored_default, StoredDefaultError};
    use ffi::StoredDefaultStatus as Status;

    let (status, code, slot) = match bind_stored_default(&mut StoredDefaultWire(binder)) {
        Ok(()) => (Status::Formalized, 0, 0),
        Err(StoredDefaultError::Engine(code)) => (Status::EngineError, code, 0),
        Err(StoredDefaultError::UnknownRoutine(slot)) => (Status::UnknownRoutine, 0, slot),
        Err(StoredDefaultError::ColumnReference) => (Status::ColumnReference, 0, 0),
    };
    ffi::StoredDefaultResult { status, code, slot }
}

struct GeneratedSourceWire<'a>(Pin<&'a mut ffi::GeneratedSourceBinder>);

impl crate::generated_column::SourceBinder for GeneratedSourceWire<'_> {
    type Error = crate::expression_determinism::Error<i32>;

    fn apply_reference_name(&mut self, slot: usize) {
        ffi::apply_generated_source_name(self.0.as_mut(), slot);
    }

    fn check_determinism(&mut self, context: crate::expression_determinism::Context) -> Result<(), Self::Error> {
        let root = ffi::read_generated_source_root(&self.0);
        // C++ keeps the arena alive for this call. The binder is only borrowed
        // immutably here, and rewriting resumes after this reference is dropped.
        let root = unsafe { root.as_ref() }.ok_or(Self::Error::InvalidExpression)?;
        crate::expression_determinism::check_determinism(&mut DdlExpressionWire(root), Some(root), context)
    }

    fn resolve_special_expressions(&mut self) -> Result<bool, Self::Error> {
        let result = ffi::resolve_generated_source_defaults(self.0.as_mut());
        service_result(result.code).map(|()| result.allowed).map_err(Self::Error::Service)
    }
}

fn bind_generated_source_expression(
    binder: Pin<&mut ffi::GeneratedSourceBinder>, shape: ffi::GeneratedSourceShape,
    references: usize, context: ffi::DdlDeterminismContext, has_schema: bool,
) -> ffi::GeneratedSourceResult {
    use crate::expression_determinism::Error as Binding;
    use crate::generated_column::{bind_generated_source, SourceError, SourceShape};
    use ffi::GeneratedSourceDiagnostic as Diagnostic;

    let Some(context) = ddl_determinism_context(context) else {
        return ffi::GeneratedSourceResult {
            diagnostic: Diagnostic::None,
            binding: ddl_determinism_result(Err(Binding::InvalidExpression)),
        };
    };
    let (diagnostic, result) = match bind_generated_source(
        &mut GeneratedSourceWire(binder),
        SourceShape {
            variables: shape.variables, subquery: shape.subquery, aggregate: shape.aggregate,
            window: shape.window, user_function: shape.user_function,
        },
        references, context, has_schema,
    ) {
        Ok(()) => (Diagnostic::None, Ok(())),
        Err(SourceError::Engine(error)) => (Diagnostic::None, Err(error)),
        Err(SourceError::Variables) => (Diagnostic::Variables, Ok(())),
        Err(SourceError::Subquery) => (Diagnostic::Subquery, Ok(())),
        Err(SourceError::Aggregate) => (Diagnostic::Aggregate, Ok(())),
        Err(SourceError::Window) => (Diagnostic::Window, Ok(())),
        Err(SourceError::UserFunction) => (Diagnostic::UserFunction, Ok(())),
        Err(SourceError::DisallowedGeneratedFunction) => (Diagnostic::None, Err(Binding::GeneratedColumn)),
        Err(SourceError::DisallowedIndexedFunction) => (Diagnostic::None, Err(Binding::FunctionIndex)),
    };
    ffi::GeneratedSourceResult { diagnostic, binding: ddl_determinism_result(result) }
}

struct ResolvedGeneratedWire<'a>(Pin<&'a mut ffi::ResolvedGeneratedExpression>);

impl crate::generated_column::ResolvedReferenceCatalog for ResolvedGeneratedWire<'_> {
    type Error = i32;

    fn reference(&self, slot: usize) -> crate::generated_column::ResolvedReference {
        let reference = ffi::read_resolved_generated_reference(&self.0, slot);
        crate::generated_column::ResolvedReference {
            user_function: reference.user_function,
            database_qualified: reference.database_qualified,
            table_qualifier_matches: reference.table_qualifier_matches,
        }
    }

    fn lookup(
        &mut self, slot: usize, source: crate::generated_column::Lookup,
    ) -> Option<crate::generated_column::ResolvedColumn> {
        use crate::generated_column::Lookup;
        let source = match source {
            Lookup::Table => ffi::GeneratedReferenceLookup::Table,
            Lookup::Resolved => ffi::GeneratedReferenceLookup::Resolved,
        };
        let column = ffi::lookup_resolved_generated_column(self.0.as_mut(), slot, source);
        column.found.then_some(crate::generated_column::ResolvedColumn { generated: column.generated })
    }

    fn bind_column(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::bind_resolved_generated_column(self.0.as_mut(), slot))
    }
}

impl crate::generated_column::ResolvedExpressionCatalog for ResolvedGeneratedWire<'_> {
    fn formalize(&mut self) -> Result<(), i32> {
        service_result(ffi::formalize_resolved_generated_expression(self.0.as_mut()))
    }

    fn erase_operand_casts(&mut self) -> Result<(), i32> {
        service_result(ffi::erase_resolved_generated_casts(self.0.as_mut()))
    }

    fn decimal_precision(&self) -> Option<i32> {
        let result = ffi::read_resolved_generated_precision(&self.0);
        result.decimal.then_some(result.precision)
    }

    fn cap_decimal_precision(&mut self, precision: u8) {
        ffi::cap_resolved_generated_precision(self.0.as_mut(), precision);
    }

    fn validate_generated_functions(&mut self) -> Result<bool, i32> {
        let result = ffi::validate_resolved_generated_functions(self.0.as_mut());
        service_result(result.code).map(|()| result.pure)
    }
}

fn bind_resolved_generated_expression(
    binder: Pin<&mut ffi::ResolvedGeneratedExpression>, count: usize, rewrite_index: bool,
    purity: ffi::GeneratedPurity,
) -> ffi::ResolvedGeneratedResult {
    use crate::generated_column::{bind_resolved_expression, Purity, ResolvedReferenceError as Error};
    use ffi::ResolvedGeneratedStatus as Status;

    let purity = match purity {
        ffi::GeneratedPurity::GeneratedColumn => Purity::GeneratedColumn,
        ffi::GeneratedPurity::FunctionalIndex => Purity::FunctionalIndex,
        _ => Purity::Unchecked,
    };
    let (status, code, slot) = match bind_resolved_expression(
        &mut ResolvedGeneratedWire(binder), count, rewrite_index, purity,
    ) {
        Ok(()) => (Status::Bound, 0, 0),
        Err(Error::Service(code)) => (Status::ServiceError, code, 0),
        Err(Error::UserFunction) => (Status::UserFunction, 0, 0),
        Err(Error::DatabaseQualifier(slot)) => (Status::DatabaseQualifier, 0, slot),
        Err(Error::TableQualifier(slot)) => (Status::TableQualifier, 0, slot),
        Err(Error::MissingColumn(slot)) => (Status::MissingColumn, 0, slot),
        Err(Error::GeneratedColumn) => (Status::GeneratedColumn, 0, 0),
        Err(Error::DisallowedGeneratedFunction) => (Status::DisallowedGeneratedFunction, 0, 0),
        Err(Error::DisallowedIndexedFunction) => (Status::DisallowedIndexedFunction, 0, 0),
    };
    ffi::ResolvedGeneratedResult { status, code, slot }
}

struct GeneratedReferenceWire<'a>(Pin<&'a mut ffi::GeneratedReferenceBinder>);

impl crate::generated_column::DependencyBinder for GeneratedReferenceWire<'_> {
    type Error = i32;

    fn reference(&self, slot: usize) -> crate::generated_column::Reference {
        let facts = ffi::read_generated_reference(self.0.as_ref().get_ref(), slot);
        crate::generated_column::Reference { system_function: facts.system_function, qualified: facts.qualified }
    }

    fn lookup(
        &mut self, slot: usize, source: crate::generated_column::Lookup,
    ) -> Option<crate::generated_column::Dependency> {
        use crate::generated_column::{Dependency, Lookup};
        use ffi::GeneratedReferenceLookup as Source;

        let source = match source {
            Lookup::Table => Source::Table,
            Lookup::Resolved => Source::Resolved,
        };
        let facts = ffi::lookup_generated_dependency(self.0.as_mut(), slot, source);
        facts.found.then_some(Dependency {
            hidden: facts.hidden,
            generated: facts.generated,
            auto_increment: facts.auto_increment,
            has_column_group: facts.has_column_group,
        })
    }

    fn bind_column(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::write_generated_dependency(self.0.as_mut(), slot))
    }

    fn add_column_group(&mut self) -> Result<(), i32> {
        service_result(ffi::add_generated_dependency_group(self.0.as_mut()))
    }

    fn mark_source_column(&mut self) {
        ffi::mark_generated_dependency_source(self.0.as_mut());
    }
}

fn bind_generated_references(
    binder: Pin<&mut ffi::GeneratedReferenceBinder>, references: usize,
) -> ffi::GeneratedReferenceResult {
    use crate::generated_column::{ReferenceError as Error, bind_dependencies};
    use ffi::GeneratedReferenceStatus as Status;

    let (code, status, reference) = match bind_dependencies(&mut GeneratedReferenceWire(binder), references) {
        Ok(()) => (0, Status::Bound, 0),
        Err(Error::Engine(code)) => (code, Status::Bound, 0),
        Err(Error::InvalidReference(slot)) => (0, Status::InvalidReference, slot),
        Err(Error::QualifiedColumn(slot)) => (0, Status::QualifiedColumn, slot),
        Err(Error::MissingColumn(slot)) => (0, Status::MissingColumn, slot),
        Err(Error::GeneratedDependency) => (0, Status::GeneratedDependency, 0),
        Err(Error::AutoIncrementDependency) => (0, Status::AutoIncrementDependency, 0),
    };
    ffi::GeneratedReferenceResult { code, status, reference }
}

struct GeneratedExpressionWire<'a>(Pin<&'a mut ffi::GeneratedExpressionFinalizer>);

impl crate::generated_column::ExpressionFinalizer for GeneratedExpressionWire<'_> {
    type Error = i32;

    fn formalize_source(&mut self) -> Result<(), i32> {
        service_result(ffi::formalize_generated_source(self.0.as_mut()))
    }

    fn resolve_collection_target(&mut self) -> Result<(), i32> {
        service_result(ffi::resolve_generated_collection_target(self.0.as_mut()))
    }

    fn erase_operand_casts(&mut self) -> Result<(), i32> {
        service_result(ffi::erase_generated_operand_casts(self.0.as_mut()))
    }

    fn prepare_validation_expression(&mut self, use_declared_cast: bool) -> Result<(), i32> {
        service_result(ffi::prepare_generated_validation_expression(self.0.as_mut(), use_declared_cast))
    }

    fn formalize_validation_expression(&mut self) -> Result<(), i32> {
        service_result(ffi::formalize_generated_validation_expression(self.0.as_mut()))
    }

    fn is_pure(&mut self) -> Result<bool, i32> {
        let result = ffi::check_generated_function_purity(self.0.as_mut());
        service_result(result.code).map(|()| result.pure)
    }

    fn extract_local_variables(&mut self) -> Result<(), i32> {
        service_result(ffi::extract_generated_local_variables(self.0.as_mut()))
    }

    fn serialize_source(&mut self) -> Result<(), i32> {
        service_result(ffi::serialize_generated_source(self.0.as_mut()))
    }

    fn validate_serialized_source(&mut self) -> Result<(), i32> {
        service_result(ffi::validate_serialized_generated_source(self.0.as_mut()))
    }
}

fn finish_generated_expression(
    finalizer: Pin<&mut ffi::GeneratedExpressionFinalizer>,
    facts: ffi::GeneratedFinalizationFacts,
) -> ffi::GeneratedFinalizationResult {
    use crate::generated_column::{Finalization, FinalizationError as Error, Purity, finish_expression};
    use ffi::{GeneratedFinalizationStatus as Status, GeneratedPurity as Check};

    let facts = Finalization {
        generated: facts.generated,
        collection: facts.collection,
        infer_type: facts.infer_type,
        purity: match facts.purity {
            Check::GeneratedColumn => Purity::GeneratedColumn,
            Check::FunctionalIndex => Purity::FunctionalIndex,
            _ => Purity::Unchecked,
        },
    };
    let (code, status) = match finish_expression(&mut GeneratedExpressionWire(finalizer), facts) {
        Ok(()) => (0, Status::Finished),
        Err(Error::Engine(code)) => (code, Status::Finished),
        Err(Error::DisallowedGeneratedFunction) => (0, Status::DisallowedGeneratedFunction),
        Err(Error::DisallowedIndexedFunction) => (0, Status::DisallowedIndexedFunction),
    };
    ffi::GeneratedFinalizationResult { code, status }
}

fn generated_result_type(declared: bool, null_expression: bool) -> ffi::GeneratedResultType {
    use crate::generated_column::{self, InferredType};
    use ffi::GeneratedResultType as Type;

    match generated_column::generated_result_type(declared, null_expression) {
        InferredType::KeepDeclared => Type::KeepDeclared,
        InferredType::Expression => Type::Expression,
        InferredType::EmptyVarchar => Type::EmptyVarchar,
    }
}

struct PartitionScalarWire<'a>(Pin<&'a mut ffi::PartitionScalarBinder>);

impl crate::partition_values::ScalarExpressionBinder for PartitionScalarWire<'_> {
    type Error = i32;

    fn reference(&self, slot: usize) -> crate::partition_values::ScalarReferenceFacts {
        let facts = ffi::read_partition_scalar_reference(self.0.as_ref().get_ref(), slot);
        crate::partition_values::ScalarReferenceFacts {
            system_function: facts.system_function,
            has_table: facts.has_table,
            has_column: facts.has_column,
            has_access: facts.has_access,
        }
    }

    fn replace_system_function(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::replace_partition_scalar_function(self.0.as_mut(), slot))
    }

    fn formalize(&mut self) -> Result<(), i32> {
        service_result(ffi::formalize_partition_scalar(self.0.as_mut()))
    }

    fn validate_functions(&mut self) -> Result<(), i32> {
        service_result(ffi::validate_partition_scalar_functions(self.0.as_mut()))
    }

    fn validate_type(&mut self) -> Result<(), i32> {
        service_result(ffi::validate_partition_scalar_type(self.0.as_mut()))
    }
}

fn bind_resolved_partition_scalar(
    binder: Pin<&mut ffi::PartitionScalarBinder>,
    facts: ffi::PartitionResolvedExpressionFacts,
) -> ffi::PartitionScalarResult {
    use crate::partition_values::{ScalarExpressionError as Error, ResolvedExpressionFacts, ScalarReferenceError, bind_scalar_expression};
    use ffi::PartitionScalarStatus as Status;

    let facts = ResolvedExpressionFacts::from(facts);
    let (code, status, reference) = match bind_scalar_expression(&mut PartitionScalarWire(binder), &facts) {
        Ok(()) => (0, Status::Bound, 0),
        Err(Error::Engine(code)) => (code, Status::Bound, 0),
        Err(Error::Subquery) => (0, Status::Subquery, 0),
        Err(Error::Reference(slot, error)) => {
            let status = match error {
                ScalarReferenceError::UnknownTable => Status::UnknownTable,
                ScalarReferenceError::UnknownColumn => Status::UnknownColumn,
                ScalarReferenceError::UnknownFunction => Status::UnknownFunction,
                ScalarReferenceError::MissingName => Status::Unexpected,
            };
            (0, status, slot)
        }
        Err(Error::Udf) => (0, Status::Udf, 0),
        Err(Error::Fulltext) => (0, Status::Fulltext, 0),
        Err(Error::InList) => (0, Status::Unexpected, 0),
    };
    ffi::PartitionScalarResult { code, status, reference }
}

impl From<ffi::PartitionResolvedExpressionFacts> for crate::partition_values::ResolvedExpressionFacts {
    fn from(facts: ffi::PartitionResolvedExpressionFacts) -> Self {
        Self {
            references: facts.references,
            has_subquery: facts.has_subquery,
            has_udf: facts.has_udf,
            has_in_list: facts.has_in_list,
            has_fulltext: facts.has_fulltext,
        }
    }
}

struct PartitionKeyReferenceWire<'a>(Pin<&'a mut ffi::PartitionKeyReferenceBinder>);

impl crate::partition_keys::KeyExpressionBinding for PartitionKeyReferenceWire<'_> {
    type Error = i32;

    fn reference(&self, slot: usize) -> crate::partition_keys::KeyReferenceFacts {
        let facts = ffi::read_partition_key_reference(self.0.as_ref().get_ref(), slot);
        crate::partition_keys::KeyReferenceFacts {
            system_function: facts.system_function,
            pl_reference: facts.pl_reference,
            qualified: facts.qualified,
            column_reference: facts.column_reference,
        }
    }

    fn replace_system_function(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::replace_partition_key_function(self.0.as_mut(), slot))
    }

    fn column_matches(&self, reference: usize, bound: usize) -> bool {
        ffi::partition_key_column_matches(self.0.as_ref().get_ref(), reference, bound)
    }

    fn lookup_column(&mut self, slot: usize) -> bool {
        ffi::lookup_partition_key_column(self.0.as_mut(), slot)
    }

    fn write_column(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::write_partition_key_column(self.0.as_mut(), slot))
    }

    fn reuse_column(&mut self, reference: usize, bound: usize) -> Result<(), i32> {
        service_result(ffi::reuse_partition_key_column(self.0.as_mut(), reference, bound))
    }

    fn validate(&mut self) -> Result<(), i32> {
        service_result(ffi::validate_bound_partition_key(self.0.as_mut()))
    }

    fn formalize(&mut self) -> Result<(), i32> {
        service_result(ffi::formalize_bound_partition_key(self.0.as_mut()))
    }
}

fn bind_resolved_partition_key(
    binder: Pin<&mut ffi::PartitionKeyReferenceBinder>,
    facts: ffi::PartitionResolvedExpressionFacts,
    mode: ffi::PartitionKeyBindingMode,
) -> ffi::PartitionKeyBindingResult {
    use crate::partition_keys::{KeyExpressionError as Error, KeyExpressionMode, bind_key_expression};
    use ffi::{PartitionKeyBindingMode as Mode, PartitionKeyBindingStatus as Status};

    let mode = match mode {
        Mode::Key => KeyExpressionMode::Key,
        Mode::Expression => KeyExpressionMode::Expression,
        _ => KeyExpressionMode::Other,
    };
    let (code, status, reference) = match bind_key_expression(
        &mut PartitionKeyReferenceWire(binder), &facts.into(), mode,
    ) {
        Ok(()) => (0, Status::Bound, 0),
        Err(Error::Engine(code)) => (code, Status::Bound, 0),
        Err(Error::Subquery) => (0, Status::Subquery, 0),
        Err(Error::Constant) => (0, Status::Constant, 0),
        Err(Error::Udf) => (0, Status::Udf, 0),
        Err(Error::Fulltext) => (0, Status::Fulltext, 0),
        Err(Error::PlReference) => (0, Status::PlReference, 0),
        Err(Error::QualifiedColumn(slot)) => (0, Status::QualifiedColumn, slot),
        Err(Error::MissingColumn(slot)) => (0, Status::MissingColumn, slot),
        Err(Error::DuplicateColumn(slot)) => (0, Status::DuplicateColumn, slot),
        Err(Error::InList | Error::InvalidReference) => (0, Status::Unexpected, 0),
    };
    ffi::PartitionKeyBindingResult { code, status, reference }
}

struct AlterPartitionKeyCatalogWire<'a>(Pin<&'a mut ffi::AlterPartitionKeyCatalog>);

fn alter_key_level(level: crate::partition_keys::Level) -> ffi::AlterKeyLevel {
    match level {
        crate::partition_keys::Level::Partition => ffi::AlterKeyLevel::Partition,
        crate::partition_keys::Level::Subpartition => ffi::AlterKeyLevel::Subpartition,
    }
}

impl crate::partition_keys::AlterKeyCatalog for AlterPartitionKeyCatalogWire<'_> {
    type Error = i32;

    fn same_type(&self) -> Result<bool, i32> {
        let fact = ffi::altered_partition_key_same_type(self.0.as_ref().get_ref());
        service_result(fact.code).map(|()| fact.value)
    }

    fn index_count(&mut self) -> Result<usize, i32> {
        let fact = ffi::read_altered_partition_key_indexes(self.0.as_mut());
        service_result(fact.code).map(|()| fact.count as usize)
    }

    fn read_table(&mut self, table: crate::partition_keys::AlterKeyTable) -> Result<bool, i32> {
        use crate::partition_keys::AlterKeyTable;

        let source = match table {
            AlterKeyTable::Primary => ffi::AlterKeyTableSource { index: false, slot: 0 },
            AlterKeyTable::Index(slot) => ffi::AlterKeyTableSource { index: true, slot },
        };
        let fact = ffi::read_altered_partition_key_table(self.0.as_mut(), source);
        service_result(fact.code).map(|()| fact.value)
    }

    fn retain_table(&mut self) -> Result<(), i32> {
        service_result(ffi::retain_altered_partition_key_table(self.0.as_mut()))
    }

    fn find_column(&mut self, slot: usize) -> bool {
        ffi::find_altered_partition_key_column(self.0.as_mut(), slot)
    }

    fn is_key(&self, level: crate::partition_keys::Level) -> Result<bool, i32> {
        let fact = ffi::altered_partition_key_membership(self.0.as_ref().get_ref(), alter_key_level(level));
        service_result(fact.code).map(|()| fact.value)
    }

    fn global_index(&self) -> bool {
        ffi::altered_partition_key_on_global_index(self.0.as_ref().get_ref())
    }

    fn validate(&mut self, level: crate::partition_keys::Level) -> Result<(), i32> {
        service_result(ffi::check_altered_partition_key(self.0.as_mut(), alter_key_level(level)))
    }
}

fn admit_altered_partition_keys(
    catalog: Pin<&mut ffi::AlterPartitionKeyCatalog>,
) -> ffi::AlterKeyAdmissionResult {
    use crate::partition_keys::{AlterKeyError as Error, validate_altered_partition_keys};
    use ffi::AlterKeyAdmissionStatus as Status;

    let (code, status) = match validate_altered_partition_keys(&mut AlterPartitionKeyCatalogWire(catalog)) {
        Ok(()) => (0, Status::Allowed),
        Err(Error::Catalog(code)) => (code, Status::Allowed),
        Err(Error::GlobalIndexTypeChange) => (0, Status::GlobalIndexTypeChange),
    };
    ffi::AlterKeyAdmissionResult { code, status }
}

struct AlterPartitionKeyExpressionWire<'a>(Pin<&'a mut ffi::AlterPartitionKeyExpression>);

impl crate::partition_keys::AlterKeyExpression for AlterPartitionKeyExpressionWire<'_> {
    type Error = i32;

    fn node(&self) -> crate::partition_keys::AlterKeyNode {
        use crate::partition_keys::AlterKeyNode;
        use ffi::AlterKeyNodeKind as Kind;

        let facts = ffi::read_altered_key_node(self.0.as_ref().get_ref());
        match facts.kind {
            Kind::MatchingColumn => AlterKeyNode::Column { matches: true },
            Kind::OtherColumn => AlterKeyNode::Column { matches: false },
            _ => AlterKeyNode::Children(facts.children),
        }
    }

    fn apply_column(&mut self) -> Result<(), i32> {
        service_result(ffi::write_altered_key_column(self.0.as_mut()))
    }

    fn enter(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::enter_altered_key_argument(self.0.as_mut(), slot))
    }

    fn leave(&mut self) {
        ffi::leave_altered_key_argument(self.0.as_mut());
    }
}

fn rebind_altered_partition_key(expression: Pin<&mut ffi::AlterPartitionKeyExpression>) -> i32 {
    crate::partition_keys::rebind_altered_key(&mut AlterPartitionKeyExpressionWire(expression))
        .err().unwrap_or_default()
}

struct PartitionKeyValidationWire<'a>(Pin<&'a mut ffi::PartitionKeyValidator>);

fn partition_key_target(target: crate::partition_keys::KeyTarget) -> ffi::PartitionKeyTarget {
    use crate::partition_keys::KeyTarget;

    match target {
        KeyTarget::Root => ffi::PartitionKeyTarget { argument: false, slot: 0 },
        KeyTarget::Argument(slot) => ffi::PartitionKeyTarget { argument: true, slot },
    }
}

impl crate::partition_keys::KeyValidation for PartitionKeyValidationWire<'_> {
    type Error = i32;

    fn shape(&self) -> crate::partition_keys::KeyShape {
        use crate::partition_keys::{KeyShape, KeyWrapper};
        use ffi::PartitionKeyWrapper as Wrapper;

        let shape = ffi::read_partition_key_shape(self.0.as_ref().get_ref());
        let wrapper = match shape.wrapper {
            Wrapper::Hash => KeyWrapper::Hash,
            Wrapper::Key => KeyWrapper::Key,
            _ => KeyWrapper::Other,
        };
        KeyShape { wrapper, arguments: shape.arguments }
    }

    fn column(&self, target: crate::partition_keys::KeyTarget) -> crate::partition_keys::KeyColumn {
        use crate::partition_keys::KeyColumn;
        use ffi::PartitionKeyColumnKind as Kind;

        let facts = ffi::read_partition_key_column(self.0.as_ref().get_ref(), partition_key_target(target));
        match facts.kind {
            Kind::Expression => KeyColumn::Expression,
            Kind::Column => match partition_column_type(facts.ty) {
                Some(ty) => KeyColumn::Column { ty, logical_string: facts.logical_string },
                None => KeyColumn::Missing,
            },
            _ => KeyColumn::Missing,
        }
    }

    fn check_functions(&mut self, target: crate::partition_keys::KeyTarget) -> Result<(), i32> {
        service_result(ffi::check_partition_key_functions(self.0.as_mut(), partition_key_target(target)))
    }

    fn formalize(&mut self, target: crate::partition_keys::KeyTarget) -> Result<(), i32> {
        service_result(ffi::formalize_partition_key_target(self.0.as_mut(), partition_key_target(target)))
    }

    fn check_operands(&mut self, target: crate::partition_keys::KeyTarget) -> Result<(), i32> {
        service_result(ffi::check_partition_key_operands(self.0.as_mut(), partition_key_target(target)))
    }
}

fn validate_partition_key(
    validator: Pin<&mut ffi::PartitionKeyValidator>,
    family: ffi::PartitionFamily,
    stage: ffi::PartitionKeyValidationStage,
) -> ffi::PartitionKeyValidationResult {
    use crate::partition_keys::{KeyTarget, KeyValidationError as Error, KeyValidationStage, validate_key};
    use ffi::{PartitionKeyValidationStage as Stage, PartitionKeyValidationStatus as Status};

    let stage = match stage {
        Stage::Create => KeyValidationStage::Create,
        Stage::Rebound => KeyValidationStage::Rebound,
        _ => return ffi::PartitionKeyValidationResult {
            code: 0, status: Status::InvalidShape, target: partition_key_target(KeyTarget::Root),
        },
    };
    let (code, status, target) = match validate_key(
        &mut PartitionKeyValidationWire(validator), partition_family(family), stage,
    ) {
        Ok(()) => (0, Status::Valid, KeyTarget::Root),
        Err(Error::Engine(code)) => (code, Status::Valid, KeyTarget::Root),
        Err(Error::InvalidShape) => (0, Status::InvalidShape, KeyTarget::Root),
        Err(Error::UnsupportedExpression) => (0, Status::UnsupportedExpression, KeyTarget::Root),
        Err(Error::UnsupportedColumn(target)) => (0, Status::UnsupportedColumn, target),
    };
    ffi::PartitionKeyValidationResult { code, status, target: partition_key_target(target) }
}

struct PartitionElementWire<'a>(Pin<&'a mut ffi::PartitionElementWriter>);

impl crate::partition_values::ElementWriter for PartitionElementWire<'_> {
    type Error = i32;

    fn name(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::write_partition_element_name(self.0.as_mut(), slot))
    }

    fn scalar(&mut self, expression: &ffi::Node, key: usize) -> Result<(), i32> {
        service_result(ffi::write_partition_scalar(self.0.as_mut(), expression, key))
    }

    fn maximum(&mut self) -> Result<(), i32> {
        service_result(ffi::write_partition_maximum(self.0.as_mut()))
    }

    fn begin_row(&mut self) -> Result<(), i32> {
        service_result(ffi::begin_partition_value_row(self.0.as_mut()))
    }

    fn reserve_row(&mut self, capacity: usize) -> Result<(), i32> {
        service_result(ffi::reserve_partition_value_row(self.0.as_mut(), capacity))
    }

    fn append_row_group(&mut self) -> Result<(), i32> {
        service_result(ffi::append_partition_value_group(self.0.as_mut()))
    }

    fn finish_row(&mut self) -> Result<(), i32> {
        service_result(ffi::finish_partition_value_row(self.0.as_mut()))
    }

    fn append(&mut self, ordinal: Option<usize>) -> Result<(), i32> {
        service_result(ffi::append_partition_element(self.0.as_mut(), ordinal.is_some(), ordinal.unwrap_or_default()))
    }

    fn children(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::bind_partition_element_children(self.0.as_mut(), slot))
    }

    fn finish(&mut self, count: usize) {
        ffi::finish_partition_elements(self.0.as_mut(), count);
    }
}

fn partition_element_target(target: ffi::PartitionElementTarget) -> Option<crate::partition_values::ElementTarget> {
    use crate::partition_values::ElementTarget;
    use ffi::PartitionElementTarget as Target;
    match target {
        Target::Parent => Some(ElementTarget::Parent),
        Target::ParentWithTemplate => Some(ElementTarget::ParentWithTemplate),
        Target::Template => Some(ElementTarget::Template),
        Target::IndividualChild => Some(ElementTarget::IndividualChild),
        _ => None,
    }
}

fn bind_partition_elements(
    writer: Pin<&mut ffi::PartitionElementWriter>, elements: &[ffi::BoundPartitionElement<'_>],
    family: ffi::PartitionElementKind, target: ffi::PartitionElementTarget, key_count: usize,
) -> ffi::PartitionElementBindingResult {
    use crate::partition_values::{Element, ElementBindingError as Error, ElementFamily, bind_elements};
    use ffi::{PartitionElementBindingStatus as Status, PartitionElementKind as Kind};

    let family = match family {
        Kind::Hash => ElementFamily::Hash,
        Kind::Range => ElementFamily::Range,
        Kind::List => ElementFamily::List,
        _ => return ffi::PartitionElementBindingResult { code: 0, status: Status::InvalidMode },
    };
    let Some(target) = partition_element_target(target) else {
        return ffi::PartitionElementBindingResult { code: 0, status: Status::InvalidMode };
    };
    let elements = elements.iter().map(|element| Element {
        family: if element.kind == Kind::Range { ElementFamily::Range } else { ElementFamily::List },
        values: element.values,
        default_value: element.default_value,
        has_children: !element.subpartitions.is_empty(),
    });
    let (code, status) = match bind_elements(&mut PartitionElementWire(writer), elements, family, target, key_count) {
        Ok(()) => (0, Status::Bound),
        Err(Error::Write(code)) => (code, Status::Bound),
        Err(Error::RangeWidth) => (0, Status::RangeWidth),
        Err(Error::NullRange) => (0, Status::NullRange),
        Err(Error::RangeRow) => (0, Status::RangeRow),
        Err(Error::ListShape) => (0, Status::ListShape),
        Err(Error::TemplateWithChildren) => (0, Status::TemplateWithChildren),
        Err(Error::HashTemplateWithChildren) => (0, Status::HashTemplateWithChildren),
    };
    ffi::PartitionElementBindingResult { code, status }
}

struct DefaultPartitionElementWire<'a>(Pin<&'a mut ffi::DefaultPartitionElementWriter>);

impl crate::partition_values::DefaultElementWriter for DefaultPartitionElementWire<'_> {
    type Error = i32;

    fn set_count(&mut self, count: i64) {
        ffi::set_default_partition_count(self.0.as_mut(), count);
    }

    fn append_hash(&mut self, ordinal: i64, name: &[u8]) -> Result<(), i32> {
        service_result(ffi::append_default_hash_partition(self.0.as_mut(), ordinal, name))
    }

    fn begin_value(&mut self, list: bool) -> Result<(), i32> {
        service_result(ffi::begin_default_partition_value(self.0.as_mut(), list))
    }

    fn append_maximum(&mut self) -> Result<(), i32> {
        service_result(ffi::append_default_partition_maximum(self.0.as_mut()))
    }

    fn append_value(&mut self, ordinal: i64) -> Result<(), i32> {
        service_result(ffi::append_default_value_partition(self.0.as_mut(), ordinal))
    }
}

fn generate_default_partition_elements(
    writer: Pin<&mut ffi::DefaultPartitionElementWriter>, kind: ffi::DefaultPartitionElementKind,
    target: ffi::PartitionElementTarget, count: i64, width: i64, parent_name: &[u8], name_buffer: &mut [u8],
) -> ffi::DefaultPartitionElementResult {
    use crate::partition_names::HashNameError;
    use crate::partition_values::{DefaultElementError as Error, DefaultElementKind, generate_default_elements};
    use ffi::{DefaultPartitionElementKind as Kind, DefaultPartitionElementStatus as Status};

    let kind = match kind {
        Kind::Hash => DefaultElementKind::Hash,
        Kind::RangeMax => DefaultElementKind::Range { width },
        Kind::ListDefault => DefaultElementKind::List,
        _ => return ffi::DefaultPartitionElementResult { code: 0, status: Status::InvalidMode },
    };
    let Some(target) = partition_element_target(target) else {
        return ffi::DefaultPartitionElementResult { code: 0, status: Status::InvalidMode };
    };
    let (code, status) = match generate_default_elements(
        &mut DefaultPartitionElementWire(writer), kind, target, count, parent_name, name_buffer,
    ) {
        Ok(()) => (0, Status::Generated),
        Err(Error::Write(code)) => (code, Status::Generated),
        Err(Error::Name(HashNameError::InvalidIndex)) => (0, Status::InvalidIndex),
        Err(Error::Name(HashNameError::BufferTooSmall)) => (0, Status::NameTooLong),
    };
    ffi::DefaultPartitionElementResult { code, status }
}

fn partition_family(family: ffi::PartitionFamily) -> crate::partition_values::Family {
    use crate::partition_values::Family;
    use ffi::PartitionFamily as Method;

    match family {
        Method::Hash => Family::Hash,
        Method::Key => Family::Key,
        Method::Range => Family::Range,
        Method::List => Family::List,
        Method::RangeColumns => Family::RangeColumns,
        Method::ListColumns => Family::ListColumns,
        _ => Family::Other,
    }
}

fn partition_column_type(
    column: ffi::PartitionColumnType,
) -> Option<crate::partition_values::ColumnType> {
    use crate::partition_values::ColumnType;
    use ffi::PartitionColumnType as Wire;

    Some(match column {
        Wire::Missing => return None,
        Wire::Signed => ColumnType::Signed,
        Wire::Unsigned => ColumnType::Unsigned,
        Wire::Year => ColumnType::Year,
        Wire::Bit => ColumnType::Bit,
        Wire::String => ColumnType::String,
        Wire::HexString => ColumnType::HexString,
        Wire::DateTime => ColumnType::DateTime,
        Wire::DateOrTime => ColumnType::DateOrTime,
        Wire::Timestamp => ColumnType::Timestamp,
        Wire::Approximate => ColumnType::Approximate,
        Wire::Number => ColumnType::Number,
        Wire::UnsignedNumber => ColumnType::UnsignedNumber,
        Wire::Decimal => ColumnType::Decimal,
        Wire::MediumText => ColumnType::MediumText,
        Wire::Text => ColumnType::Text,
        Wire::Json => ColumnType::Json,
        Wire::Collection => ColumnType::Collection,
        _ => ColumnType::Other,
    })
}

fn partition_type_requires_range_columns(column: ffi::PartitionColumnType) -> bool {
    partition_column_type(column)
        .is_some_and(crate::partition_values::ColumnType::requires_range_columns)
}

fn bind_implicit_partition_key(
    reader: &ffi::ImplicitPartitionKeyReader,
    column_count: usize,
    require_primary_key: bool,
) -> ffi::ImplicitKeyPlan {
    use crate::partition_keys::{bind_implicit_key, ImplicitKeyColumn, ImplicitKeyError};
    use ffi::ImplicitKeyStatus as Status;

    let columns = (0..column_count).map(|slot| {
        let fact = ffi::read_implicit_key_column(reader, slot);
        fact.present.then_some(ImplicitKeyColumn {
            original_rowkey: fact.original_rowkey,
            hidden: fact.hidden,
        })
    });
    let (status, slots) = match bind_implicit_key(columns, require_primary_key) {
        Ok(slots) => (Status::Bound, slots),
        Err(ImplicitKeyError::MissingSchemaColumn) => (Status::MissingSchemaColumn, Vec::new()),
        Err(ImplicitKeyError::NoPrimaryKey) => (Status::NoPrimaryKey, Vec::new()),
    };
    ffi::ImplicitKeyPlan { status, slots }
}

fn list_bound_result<E>(result: Result<(), crate::partition_list_membership::Error<E>>) -> ffi::ListBoundStatus {
    use crate::partition_list_membership::Error;
    use ffi::ListBoundStatus as Status;

    match result {
        Ok(()) => Status::Valid,
        Err(Error::Unexpected) => Status::Unexpected,
        Err(Error::IncompatibleTypes) => Status::IncompatibleTypes,
        Err(Error::Duplicate) => Status::Duplicate,
        Err(Error::DefaultNotLast) => Status::DefaultNotLast,
        Err(Error::AppendAfterDefault) => Status::AppendAfterDefault,
        Err(Error::Storage(_)) => Status::Storage,
    }
}

fn validate_list_default(group: usize, group_count: usize, width: usize) -> ffi::ListBoundStatus {
    list_bound_result(crate::partition_list_membership::validate_default(group, group_count, width))
}

fn validate_new_list_row(ctx: &ffi::ListRowComparison) -> ffi::ListBoundStatus {
    use crate::partition_list_membership::{validate_new_row, Error};
    use ffi::ListGroupRelation as Relation;

    let groups = (0..ffi::list_comparison_group_count(ctx)).map(|group| {
        match ffi::compare_list_group(ctx, group) {
            Relation::Distinct => Ok(false),
            Relation::Match => Ok(true),
            Relation::IncompatibleTypes => Err(Error::IncompatibleTypes),
            _ => Err(Error::Unexpected),
        }
    });
    list_bound_result(validate_new_row(groups))
}

struct ListAppendWire<'a>(Pin<&'a mut ffi::ListAppendComparison>);

impl crate::partition_list_membership::AppendRows for ListAppendWire<'_> {
    type StorageError = i32;

    fn group_count(&self, proposed: bool) -> usize {
        ffi::list_append_group_count(&self.0, proposed)
    }

    fn row_count(&self, proposed: bool, group: usize) -> Option<usize> {
        usize::try_from(ffi::list_append_row_count(&self.0, proposed, group)).ok()
    }

    fn existing_row(&self, group: usize, row: usize) -> crate::partition_list_membership::ExistingRow {
        let facts = ffi::list_existing_row(&self.0, group, row);
        crate::partition_list_membership::ExistingRow {
            width: facts.width,
            starts_with_maximum: facts.starts_with_maximum,
        }
    }

    fn remember_existing(&mut self, group: usize, row: usize) -> Result<(), i32> {
        service_result(ffi::remember_list_row(self.0.as_mut(), group, row))
    }

    fn contains_proposed(&self, group: usize, row: usize) -> bool {
        ffi::matches_existing_list_row(&self.0, group, row)
    }
}

fn validate_append_list_rows(ctx: Pin<&mut ffi::ListAppendComparison>, subpartition: bool) -> ffi::ListAppendResult {
    use crate::partition_list_membership::{validate_append, Error};

    let result = validate_append(&mut ListAppendWire(ctx), subpartition);
    let storage_code = match &result {
        Err(Error::Storage(code)) => *code,
        _ => 0,
    };
    ffi::ListAppendResult { status: list_bound_result(result), storage_code }
}

impl crate::partition_bound_order::AdjacentBounds for ffi::RangeBoundPair {
    fn width(&self) -> Option<usize> {
        usize::try_from(ffi::range_bound_width(self)).ok()
    }

    fn column(&self, slot: usize) -> crate::partition_bound_order::Column {
        let column = ffi::range_bound_column(self, slot);
        crate::partition_bound_order::Column {
            comparable: column.comparable,
            previous_maximum: column.previous_maximum,
            current_maximum: column.current_maximum,
        }
    }

    fn compare_rows(&self) -> std::cmp::Ordering {
        ffi::compare_range_bound_rows(self).cmp(&0)
    }

    fn compare_columns(&self, slot: usize) -> std::cmp::Ordering {
        ffi::compare_range_bound_columns(self, slot).cmp(&0)
    }
}

fn validate_range_bound_pair(bounds: &ffi::RangeBoundPair, mode: ffi::RangeBoundMode) -> ffi::RangeBoundStatus {
    use crate::partition_bound_order::{validate, Error, Mode};
    use ffi::{RangeBoundMode as Wire, RangeBoundStatus as Status};

    let mode = match mode {
        Wire::NewLayout => Mode::NewLayout,
        Wire::Append => Mode::Append,
        _ => return Status::WidthMismatch,
    };
    match validate(mode, bounds) {
        Ok(()) => Status::Valid,
        Err(Error::Width) => Status::WidthMismatch,
        Err(Error::IncompatibleTypes) => Status::IncompatibleTypes,
        Err(Error::NotIncreasing) => Status::NotIncreasing,
    }
}

fn check_partition_expression(facts: &ffi::PartitionExpressionFacts<'_>) -> ffi::PartitionExpressionCheck {
    use crate::partition_expression::{check, Check, Expression, Stage};
    use ffi::{PartitionExpressionCheck as Wire, PartitionExpressionClass as Kind};

    let stage = if facts.check_operands {
        Stage::Operands { columns: facts.columns, integer_result: facts.integer_result }
    } else {
        Stage::Functions
    };
    let expression = match facts.kind {
        Kind::Operator => Expression::Operator(facts.name),
        Kind::Builtin => Expression::Builtin { name: facts.name, implicit_cast: facts.implicit_cast },
        Kind::Case => Expression::Case,
        Kind::Aggregate => Expression::Aggregate,
        Kind::FullText => Expression::FullText,
        Kind::Query => Expression::Query,
        Kind::Set => Expression::Set,
        Kind::Alias => Expression::Alias,
        _ => return Wire::Unexpected,
    };
    match check(stage, expression) {
        Check::Accept => Wire::Accept,
        Check::Disallowed => Wire::Disallowed,
        Check::IntegerRequired => Wire::IntegerRequired,
        Check::Unexpected => Wire::Unexpected,
        Check::NoTimestamp => Wire::NoTimestamp,
        Check::DateOrDateTime => Wire::DateOrDateTime,
        Check::TimeOrDateTime => Wire::TimeOrDateTime,
        Check::Timestamp => Wire::Timestamp,
        Check::NonCalendar => Wire::NonCalendar,
        Check::Extract => Wire::Extract,
    }
}

fn accepts_partition_operand(
    check: ffi::PartitionExpressionCheck,
    operand: ffi::PartitionOperand,
    unit: &[u8],
) -> bool {
    use crate::partition_expression::{accepts_operand, Check, Operand};
    use ffi::{PartitionExpressionCheck as Rule, PartitionOperand as Wire};

    let check = match check {
        Rule::NoTimestamp => Check::NoTimestamp,
        Rule::DateOrDateTime => Check::DateOrDateTime,
        Rule::TimeOrDateTime => Check::TimeOrDateTime,
        Rule::Timestamp => Check::Timestamp,
        Rule::NonCalendar => Check::NonCalendar,
        Rule::Extract => Check::Extract,
        _ => return false,
    };
    let operand = match operand {
        Wire::Date => Operand::Date,
        Wire::DateTime => Operand::DateTime,
        Wire::Time => Operand::Time,
        Wire::Timestamp => Operand::Timestamp,
        _ => Operand::Other,
    };
    accepts_operand(check, operand, unit)
}

fn bind_partition_value_type(
    family: ffi::PartitionFamily,
    facts: ffi::PartitionValueTypeFacts,
) -> ffi::PartitionValueTypeAction {
    use crate::partition_values::{value_type_action, TypeAction, ValueClass, ValueType};
    use ffi::{PartitionValueClass as Class, PartitionValueTypeAction as Action};

    let value = ValueType {
        class: match facts.value_class {
            Class::Signed => ValueClass::Signed,
            Class::Unsigned => ValueClass::Unsigned,
            Class::Approximate => ValueClass::Approximate,
            Class::Number => ValueClass::Number,
            Class::Decimal => ValueClass::Decimal,
            Class::String => ValueClass::String,
            Class::Null => ValueClass::Null,
            _ => ValueClass::Other,
        },
        calendar_or_time: facts.calendar_or_time,
        same_type: facts.same_type,
        constant: facts.constant,
    };
    match value_type_action(
        partition_family(family),
        partition_column_type(facts.key),
        value,
    ) {
        TypeAction::Accept => Action::Accept,
        TypeAction::CastUnsigned => Action::CastUnsigned,
        TypeAction::IntegerRequired => Action::IntegerRequired,
        TypeAction::UnsupportedKey => Action::UnsupportedKey,
        TypeAction::WrongValue => Action::WrongValue,
        TypeAction::Unexpected => Action::Unexpected,
    }
}

fn partition_level_wire<'a>(level: &PartitionLevel<'a>) -> ffi::BoundPartitionLevel<'a> {
    use ffi::{PartitionCountStatus as Status, PartitionFamily as Family};
    use sql_parser::PartitionKind;
    let family = match level.syntax.kind {
        PartitionKind::Hash => Family::Hash,
        PartitionKind::Key => Family::Key,
        PartitionKind::Range => Family::Range,
        PartitionKind::RangeColumns => Family::RangeColumns,
        PartitionKind::List => Family::List,
        PartitionKind::ListColumns => Family::ListColumns,
        _ => unreachable!("partition syntax has a supported kind"),
    };
    let count_status = match level.count {
        Ok(_) => Status::Valid,
        Err(CountError::MissingElements) => Status::MissingElements,
        Err(CountError::Mismatch) => Status::Mismatch,
        Err(CountError::Zero) => Status::Zero,
        Err(CountError::Limit) => Status::Limit,
    };
    ffi::BoundPartitionLevel {
        family,
        expression: level.syntax.expression,
        elements: partition_elements_wire(level.elements()),
        span_start: level.syntax.span.start,
        span_end: level.syntax.span.end,
        count_status,
        count: level.count.unwrap_or_default(),
        has_individual_hash_count: level.individual_hash_count.is_some(),
        individual_hash_count: level.individual_hash_count.unwrap_or_default(),
        implicit_key: level.syntax.implicit_key(),
    }
}

fn partition_wire<'a>(definition: Option<&PartitionDefinition<'a>>) -> ffi::BoundPartition<'a> {
    let mut levels = Vec::new();
    let (layout, max_count) = if let Some(definition) = definition {
        levels.push(partition_level_wire(&definition.primary));
        levels.extend(definition.secondary.as_ref().map(partition_level_wire));
        (definition.subpartition_layout, definition.max_count)
    } else {
        (SubpartitionLayout::None, 0)
    };
    let plan = layout.preparation();
    let subpartition = ffi::SubpartitionPreparation {
        mark_two_levels: plan.mark_two_levels,
        set_template: plan.use_template.is_some(),
        use_template: plan.use_template.unwrap_or_default(),
        bind_individual: plan.bind_individual,
    };
    ffi::BoundPartition { levels, subpartition, max_count }
}

fn plan_subpartition_elements(
    family: ffi::SubpartitionFamily, elements: &[ffi::BoundPartitionElement<'_>],
    hash_count: i64, key_width: i64, alter_add: bool,
) -> ffi::SubpartitionElementsPlan {
    use crate::partition_definition::{self, SubpartitionElementsPlan as Plan, SubpartitionFamily as Family};
    use ffi::SubpartitionElementsAction as Action;
    let family = match family {
        ffi::SubpartitionFamily::Hash => Some(Family::Hash),
        ffi::SubpartitionFamily::Range => Some(Family::Range),
        ffi::SubpartitionFamily::List => Some(Family::List),
        _ => None,
    };
    let first = elements.first().and_then(|element| match element.kind {
        ffi::PartitionElementKind::Hash => Some(Family::Hash),
        ffi::PartitionElementKind::Range => Some(Family::Range),
        ffi::PartitionElementKind::List => Some(Family::List),
        _ => None,
    });
    if !elements.is_empty() && first.is_none() {
        return ffi::SubpartitionElementsPlan { action: Action::Invalid, count: 0, value_width: 0 };
    }
    let (action, count, value_width) = match
        partition_definition::plan_subpartition_elements(family, first, hash_count, key_width, alter_add)
    {
        Plan::Hash => (Action::Hash, 0, 0),
        Plan::Range => (Action::Range, 0, 0),
        Plan::List => (Action::List, 0, 0),
        Plan::DefaultHash(count) => (Action::DefaultHash, count, 0),
        Plan::DefaultRange(width) => (Action::DefaultRange, 1, width),
        Plan::DefaultList => (Action::DefaultList, 1, 1),
        Plan::Skip => (Action::Skip, 0, 0),
        Plan::Invalid => (Action::Invalid, 0, 0),
        Plan::UnexpectedValuesIn => (Action::UnexpectedValuesIn, 0, 0),
        Plan::RequiresValuesIn => (Action::RequiresValuesIn, 0, 0),
    };
    ffi::SubpartitionElementsPlan { action, count, value_width }
}

impl crate::partition_definition::SubpartitionRemovalCatalog for ffi::SubpartitionRemovalCatalog {
    type Error = i32;

    fn requested_name(&self, index: usize) -> Result<&[u8], Self::Error> {
        let fact = ffi::read_subpartition_removal_request(self, index);
        service_result(fact.code).map(|()| fact.name)
    }

    fn parent(&self, index: usize) -> Result<crate::partition_definition::SubpartitionRemovalParent, Self::Error> {
        let fact = ffi::read_subpartition_removal_parent(self, index);
        service_result(fact.code)?;
        Ok(crate::partition_definition::SubpartitionRemovalParent {
            id: fact.id,
            visible_children: fact.visible_children,
            configured_children: fact.configured_children,
        })
    }

    fn child_name(&self, parent: usize, child: usize) -> Result<&[u8], Self::Error> {
        let fact = ffi::read_subpartition_removal_child(self, parent, child);
        service_result(fact.code).map(|()| fact.name)
    }
}

fn route_catalog_subpartition_removal(
    catalog: &ffi::SubpartitionRemovalCatalog, truncate: bool, requests: usize, parents: usize,
) -> ffi::SubpartitionRoutingResult {
    use crate::partition_definition::{self, SubpartitionRemoval, SubpartitionRouteError as Error};
    use ffi::SubpartitionRoutingStatus as Status;
    let operation = if truncate { SubpartitionRemoval::Truncate } else { SubpartitionRemoval::Drop };
    let result = partition_definition::route_subpartition_removal(
        operation, requests, parents, catalog, ffi::creation_column_names_equal,
    );
    let (code, status, routes) = match result {
        Ok(routes) => (0, Status::Routed, routes.into_iter().map(|route| ffi::CatalogSubpartitionRoute {
            parent: route.parent, child: route.child, group: route.group,
        }).collect()),
        Err(Error::Read(code)) => (code, Status::Routed, Vec::new()),
        Err(Error::Unknown) => (0, Status::Unknown, Vec::new()),
        Err(Error::LastChild) => (0, Status::LastChild, Vec::new()),
        Err(Error::OtherParent) => (0, Status::OtherParent, Vec::new()),
    };
    ffi::SubpartitionRoutingResult { code, status, routes }
}

struct LocalIndexPartitionWire<'a>(Pin<&'a mut ffi::LocalIndexPartitionCatalog>);

impl crate::partition_definition::LocalIndexPartitionCatalog for LocalIndexPartitionWire<'_> {
    type Error = i32;

    fn child_count(&self, parent: usize) -> Result<usize, i32> {
        let fact = ffi::local_index_partition_child_count(&self.0, parent);
        service_result(fact.code).map(|()| fact.count)
    }

    fn select_parent(&mut self, parent: usize, child: Option<usize>)
        -> Result<crate::partition_definition::LocalIndexPartitionPair, i32>
    {
        local_index_partition_pair(ffi::select_local_index_parent(
            self.0.as_mut(), parent, child.is_some(), child.unwrap_or_default(),
        ))
    }

    fn select_child(&mut self) -> Result<crate::partition_definition::LocalIndexPartitionPair, i32> {
        local_index_partition_pair(ffi::select_local_index_child(self.0.as_mut()))
    }

    fn values_match(&self, child: bool) -> Result<bool, i32> {
        let fact = ffi::local_index_partition_values_match(&self.0, child);
        service_result(fact.code).map(|()| fact.matched)
    }

    fn apply_name(&mut self, child: bool) -> Result<(), i32> {
        service_result(ffi::apply_local_index_partition_name(self.0.as_mut(), child))
    }
}

fn local_index_partition_pair(
    pair: ffi::LocalIndexPartitionPair,
) -> Result<crate::partition_definition::LocalIndexPartitionPair, i32> {
    service_result(pair.code)?;
    Ok(crate::partition_definition::LocalIndexPartitionPair {
        child_layout_matches: pair.child_layout_matches,
        hash: pair.hash,
        hash_index_matches: pair.hash_index_matches,
    })
}

fn compare_local_index_partition_layout(pair: ffi::LocalIndexPartitionPair) -> ffi::LocalIndexPartitionComparison {
    use crate::partition_definition::LocalIndexPartitionComparison as Comparison;
    use ffi::LocalIndexPartitionComparison as Result;
    match local_index_partition_pair(pair).map(|pair| pair.comparison()) {
        Ok(Comparison::Equal) => Result::Equal,
        Ok(Comparison::CompareValues) => Result::CompareValues,
        Ok(Comparison::Different) | Err(_) => Result::Different,
    }
}

fn map_local_index_partition_names(
    catalog: Pin<&mut ffi::LocalIndexPartitionCatalog>, context: ffi::LocalIndexPartitionContext, subpartition: bool,
) -> ffi::LocalIndexPartitionResult {
    use crate::partition_definition::{self, LocalIndexPartitionContext, LocalIndexPartitionError as Error};
    use ffi::LocalIndexPartitionStatus as Status;
    let context = LocalIndexPartitionContext {
        auxiliary: context.auxiliary,
        table_ids_match: context.table_ids_match,
        partitioned: context.partitioned,
        composite: context.composite,
        has_parts: context.has_parts,
        parents: context.parents,
    };
    let (code, status) = match partition_definition::map_local_index_partitions(
        &mut LocalIndexPartitionWire(catalog), context, subpartition,
    ) {
        Ok(()) => (0, Status::Mapped),
        Err(Error::InvalidArgument) => (0, Status::InvalidArgument),
        Err(Error::MissingParts) => (0, Status::MissingParts),
        Err(Error::Incompatible) => (0, Status::Incompatible),
        Err(Error::Catalog(code)) => (code, Status::Mapped),
    };
    ffi::LocalIndexPartitionResult { code, status }
}

fn append_group_wire(group: crate::partition_append::Group) -> ffi::CatalogAppendGroup {
    use crate::partition_append::Group;
    match group {
        Group::Partitions => ffi::CatalogAppendGroup { subpartition: false, existing: 0, proposed: 0 },
        Group::Children { existing, proposed } => ffi::CatalogAppendGroup { subpartition: true, existing, proposed },
    }
}

impl crate::partition_append::Catalog for ffi::PartitionAppendCatalog {
    type Error = i32;

    fn parent(&self, proposed: bool, slot: i64) -> Result<crate::partition_append::Parent<'_>, i32> {
        let fact = ffi::read_append_parent(self, proposed, slot);
        service_result(fact.code)?;
        Ok(crate::partition_append::Parent { name: fact.name, child_count: fact.child_count, has_children: fact.has_children })
    }

    fn child(&self, proposed: bool, parent: i64, slot: i64) -> Result<&[u8], i32> {
        let fact = ffi::read_append_child(self, proposed, parent, slot);
        service_result(fact.code).map(|()| fact.name)
    }

    fn range_pair(
        &self, group: crate::partition_append::Group, previous_proposed: bool, previous: i64, next: i64,
    ) -> Result<bool, i32> {
        let result = ffi::compare_append_range(self, append_group_wire(group), previous_proposed, previous, next);
        service_result(result.code).map(|()| result.increasing)
    }

    fn list_values(&self, group: crate::partition_append::Group) -> Result<(), i32> {
        service_result(ffi::check_append_list(self, append_group_wire(group)))
    }
}

impl crate::partition_append::IndexCatalog for ffi::PartitionAppendCatalog {
    fn max_parent_index(&self) -> Result<i64, i32> {
        let fact = ffi::read_append_max_parent_index(self);
        service_result(fact.code).map(|()| fact.index)
    }

    fn existing_parent_indexes(&self, slot: i64) -> Result<crate::partition_append::ExistingParent, i32> {
        let fact = ffi::read_append_existing_parent_indexes(self, slot);
        service_result(fact.code)?;
        Ok(crate::partition_append::ExistingParent { id: fact.id, max_child_index: fact.max_child_index })
    }

    fn proposed_child_index(&self, parent: i64, child: i64) -> Result<i64, i32> {
        let fact = ffi::read_append_proposed_child_index(self, parent, child);
        service_result(fact.code).map(|()| fact.index)
    }
}

struct ExchangePartitionWire<'a>(Pin<&'a mut ffi::ExchangePartitionCatalog>);

impl crate::partition_exchange::Catalog for ExchangePartitionWire<'_> {
    type Error = i32;

    fn lookup_parent(&mut self) -> Result<Option<i64>, crate::partition_exchange::Lookup<i32>> {
        use crate::partition_exchange::Lookup;
        let fact = ffi::lookup_exchange_parent(self.0.as_mut());
        if fact.missing {
            return Err(Lookup::Missing(fact.code));
        }
        service_result(fact.code).map_err(Lookup::Catalog)?;
        Ok(fact.found.then_some(fact.children))
    }

    fn lookup_child(&mut self) -> Result<bool, i32> {
        let fact = ffi::lookup_exchange_child(self.0.as_mut());
        service_result(fact.code).map(|()| fact.found)
    }

    fn keys_equal(&self) -> bool { ffi::exchange_partition_keys_equal(&self.0) }
    fn has_bounds(&self) -> bool { ffi::exchange_partition_has_bounds(&self.0) }

    fn pair(&self, slot: i64) -> Result<crate::partition_exchange::Pair, i32> {
        let fact = ffi::read_exchange_partition_pair(&self.0, slot);
        service_result(fact.code)?;
        Ok(crate::partition_exchange::Pair { base_rows: fact.base_rows, incoming_rows: fact.incoming_rows })
    }

    fn range_equal(&self, slot: i64) -> bool { ffi::exchange_range_bounds_equal(&self.0, slot) }
    fn list_row_equal(&self, slot: i64, row: i64) -> bool { ffi::exchange_list_rows_equal(&self.0, slot, row) }
}

fn validate_exchange_partition_catalog(
    catalog: Pin<&mut ffi::ExchangePartitionCatalog>, facts: ffi::ExchangePartitionFacts,
) -> ffi::ExchangePartitionResult {
    use crate::partition_exchange::{self, Error, Facts, Family, Level, Route};
    use ffi::{ExchangePartitionFamily as WireFamily, ExchangePartitionLevel as WireLevel, ExchangePartitionStatus as Status};
    use ffi::ExchangePartitionRoute as WireRoute;
    let level = |level| match level {
        WireLevel::Single => Level::Single,
        WireLevel::Composite => Level::Composite,
        _ => Level::Other,
    };
    let family = |family| match family {
        WireFamily::Range => Family::Range,
        WireFamily::List => Family::List,
        _ => Family::Other,
    };
    let result = partition_exchange::validate(&mut ExchangePartitionWire(catalog), Facts {
        user_tables: facts.user_tables,
        incoming_partitioned: facts.incoming_partitioned,
        base_level: level(facts.base_level),
        incoming_level: level(facts.incoming_level),
        requested_level: level(facts.requested_level),
        base_family: family(facts.base_family),
        base_child_family: family(facts.base_child_family),
        incoming_family: family(facts.incoming_family),
        matching_family: facts.matching_family,
        incoming_count: facts.incoming_count,
    });
    let (code, status) = match result {
        Ok(_) => (0, Status::Valid),
        Err(Error::Catalog(code)) => (code, Status::Valid),
        Err(Error::InvalidLayout) => (0, Status::InvalidLayout),
        Err(Error::TableType) => (0, Status::TableType),
        Err(Error::RangeOnly) => (0, Status::RangeOnly),
        Err(Error::UseSubpartition) => (0, Status::UseSubpartition),
        Err(Error::CompositeAndPartitionedOnly) => (0, Status::CompositeAndPartitionedOnly),
        Err(Error::RangeOrListOnly) => (0, Status::RangeOrListOnly),
        Err(Error::PartitionType) => (0, Status::PartitionType),
        Err(Error::PartitionCount) => (0, Status::PartitionCount),
        Err(Error::PartitionKeys) => (0, Status::PartitionKeys),
        Err(Error::PartitionBounds) => (0, Status::PartitionBounds),
    };
    let route = match result {
        Ok(Route::ParentAndTable) => WireRoute::ParentAndTable,
        Ok(Route::ChildAndTable) => WireRoute::ChildAndTable,
        Ok(Route::ChildrenAndPartitions) => WireRoute::ChildrenAndPartitions,
        Err(_) => WireRoute::Invalid,
    };
    ffi::ExchangePartitionResult { code, status, route }
}

struct ExchangeCompatibilityWire<'a>(Pin<&'a mut ffi::ExchangeCompatibilityCatalog>);

impl crate::partition_exchange_compatibility::Catalog for ExchangeCompatibilityWire<'_> {
    type Error = i32;

    fn check_dependency(&self, dependency: crate::partition_exchange_compatibility::Dependency) -> Result<(), i32> {
        use crate::partition_exchange_compatibility::Dependency;
        use ffi::ExchangeDependency as Wire;
        let dependency = match dependency {
            Dependency::BasePartitionTablespace => Wire::BasePartitionTablespace,
            Dependency::IncomingPartitionTablespace => Wire::IncomingPartitionTablespace,
            Dependency::Tablespace => Wire::Tablespace,
            Dependency::Rowkey => Wire::Rowkey,
            Dependency::Indexes => Wire::Indexes,
            Dependency::Lob => Wire::Lob,
        };
        service_result(ffi::check_exchange_dependency(&self.0, dependency))
    }

    fn next_column(&mut self, incoming: bool) -> Result<Option<crate::partition_exchange_compatibility::Column>, i32> {
        let fact = ffi::next_exchange_column(self.0.as_mut(), incoming);
        service_result(fact.code)?;
        Ok((!fact.end).then_some(crate::partition_exchange_compatibility::Column {
            skip: fact.skip, hidden: fact.hidden,
        }))
    }

    fn column_pair(&self) -> crate::partition_exchange_compatibility::ColumnPair {
        let pair = ffi::read_exchange_column_pair(&self.0);
        crate::partition_exchange_compatibility::ColumnPair {
            matching_names: pair.matching_names, matching_mysql_flags: pair.matching_mysql_flags,
            both_virtual: pair.both_virtual, matching_shape: pair.matching_shape,
            matching_generation: pair.matching_generation, both_stored: pair.both_stored,
        }
    }

    fn equal_value(&self, value: crate::partition_exchange_compatibility::Value) -> Result<bool, i32> {
        use crate::partition_exchange_compatibility::Value;
        use ffi::ExchangeColumnValue as Wire;
        let value = match value {
            Value::OriginalDefault => Wire::OriginalDefault,
            Value::CurrentDefault => Wire::CurrentDefault,
            Value::ExtendedType => Wire::ExtendedType,
            Value::GeneratedExpression => Wire::GeneratedExpression,
        };
        let result = ffi::compare_exchange_column_value(&self.0, value);
        service_result(result.code).map(|()| result.equal)
    }

    fn check_constraint_slot(&self, incoming: bool, slot: usize) -> Result<(), i32> {
        service_result(ffi::check_exchange_constraint_slot(&self.0, incoming, slot))
    }

    fn constraint_equal(&self, base: usize, incoming: usize) -> bool {
        ffi::compare_exchange_constraint(&self.0, base, incoming)
    }
}

fn validate_exchange_compatibility(
    catalog: Pin<&mut ffi::ExchangeCompatibilityCatalog>, facts: ffi::ExchangeTableFacts, data_table: bool,
) -> ffi::ExchangeCompatibilityResult {
    use crate::partition_exchange_compatibility::{self, Error, TableFacts};
    use ffi::ExchangeCompatibilityStatus as Status;
    let facts = TableFacts {
        ddl_allowed: facts.ddl_allowed, auxiliary: facts.auxiliary,
        matching_table_kind: facts.matching_table_kind, matching_basic_options: facts.matching_basic_options,
        matching_compression_and_format: facts.matching_compression_and_format,
        matching_storage_options: facts.matching_storage_options, matching_row_store: facts.matching_row_store,
        matching_encoding: facts.matching_encoding, has_foreign_keys: facts.has_foreign_keys,
        has_autoincrement: facts.has_autoincrement, matching_tablet_count: facts.matching_tablet_count,
        incoming_partitioned: facts.incoming_partitioned,
        base_constraints: facts.base_constraints, incoming_constraints: facts.incoming_constraints,
    };
    let (code, status) = match partition_exchange_compatibility::validate(
        &mut ExchangeCompatibilityWire(catalog), facts, data_table,
    ) {
        Ok(()) => (0, Status::Valid),
        Err(Error::Catalog(code)) => (code, Status::Valid),
        Err(Error::TabletCount) => (0, Status::TabletCount),
        Err(Error::DdlInProgress) => (0, Status::DdlInProgress),
        Err(Error::Definitions) => (0, Status::Definitions),
        Err(Error::RowFormat) => (0, Status::RowFormat),
        Err(Error::ForeignKeys) => (0, Status::ForeignKeys),
        Err(Error::Autoincrement) => (0, Status::Autoincrement),
        Err(Error::OriginalDefault) => (0, Status::OriginalDefault),
        Err(Error::GeneratedKind) => (0, Status::GeneratedKind),
        Err(Error::Allocation) => (0, Status::Allocation),
    };
    ffi::ExchangeCompatibilityResult { code, status }
}

struct ExchangeAuxiliaryWire<'a>(Pin<&'a mut ffi::ExchangeAuxiliaryCatalog>);

impl crate::partition_exchange::AuxiliaryCatalog for ExchangeAuxiliaryWire<'_> {
    type Error = i32;

    fn kind(&self, incoming: bool, slot: usize) -> Result<crate::partition_exchange::AuxiliaryKind, i32> {
        use crate::partition_exchange::AuxiliaryKind;
        use ffi::ExchangeAuxiliaryKind as Wire;
        let member = ffi::read_exchange_auxiliary_member(&self.0, incoming, slot);
        service_result(member.code)?;
        Ok(match member.kind {
            Wire::LocalIndex => AuxiliaryKind::LocalIndex,
            Wire::LobMeta => AuxiliaryKind::LobMeta,
            Wire::LobPiece => AuxiliaryKind::LobPiece,
            _ => AuxiliaryKind::Other,
        })
    }

    fn index_name(&self, incoming: bool, slot: usize) -> Result<&[u8], i32> {
        // The bytes borrow immutable table schemas pinned by the caller's schema guard.
        let result = unsafe { ffi::read_exchange_auxiliary_name(&self.0, incoming, slot) };
        service_result(result.code).map(|()| result.name)
    }

    fn check_index(&mut self, base: usize, incoming: usize) -> Result<(), i32> {
        service_result(ffi::check_exchange_auxiliary_index(self.0.as_mut(), base, incoming))
    }

    fn record(&mut self, base: usize, incoming: usize) -> Result<(), i32> {
        service_result(ffi::record_exchange_auxiliary_pair(self.0.as_mut(), base, incoming))
    }
}

fn exchange_auxiliary_result(
    result: Result<(), crate::partition_exchange::AuxiliaryError<i32>>,
) -> ffi::ExchangeAuxiliaryResult {
    use crate::partition_exchange::AuxiliaryError;
    use ffi::ExchangeAuxiliaryStatus as Status;
    let (code, status) = match result {
        Ok(()) => (0, Status::Mapped),
        Err(AuxiliaryError::Catalog(code)) => (code, Status::Mapped),
        Err(AuxiliaryError::InvalidKind) => (0, Status::InvalidKind),
        Err(AuxiliaryError::InvalidCatalog) => (0, Status::InvalidCatalog),
        Err(AuxiliaryError::Definitions) => (0, Status::Definitions),
        Err(AuxiliaryError::Allocation) => (0, Status::Allocation),
    };
    ffi::ExchangeAuxiliaryResult { code, status }
}

fn map_exchange_auxiliary_tables(
    catalog: Pin<&mut ffi::ExchangeAuxiliaryCatalog>, base_count: usize, incoming_count: usize,
) -> ffi::ExchangeAuxiliaryResult {
    exchange_auxiliary_result(crate::partition_exchange::map_auxiliary_tables(
        &mut ExchangeAuxiliaryWire(catalog), base_count, incoming_count,
    ))
}

struct ExchangeAuxiliaryScanWire<'a>(Pin<&'a mut ffi::ExchangeAuxiliaryScan>);

fn exchange_auxiliary_storage(fact: ffi::ExchangeAuxiliaryStorage)
    -> Result<crate::partition_exchange::AuxiliaryStorage, i32>
{
    service_result(fact.code)?;
    Ok(crate::partition_exchange::AuxiliaryStorage {
        table_id: fact.table_id, index: fact.index, lob: fact.lob, local_storage: fact.local_storage,
        global_storage: fact.global_storage, available: fact.available,
    })
}

impl crate::partition_exchange::AuxiliaryScan for ExchangeAuxiliaryScanWire<'_> {
    type Error = i32;

    fn read_index(&mut self, slot: usize) -> Result<crate::partition_exchange::AuxiliaryStorage, i32> {
        exchange_auxiliary_storage(ffi::read_exchange_index_storage(self.0.as_mut(), slot))
    }

    fn read_lob(&mut self, meta: bool) -> Result<crate::partition_exchange::AuxiliaryStorage, i32> {
        exchange_auxiliary_storage(ffi::read_exchange_lob_storage(self.0.as_mut(), meta))
    }

    fn retain(&mut self) -> Result<(), i32> {
        service_result(ffi::retain_exchange_auxiliary(self.0.as_mut()))
    }
}

fn collect_exchange_auxiliary(
    catalog: Pin<&mut ffi::ExchangeAuxiliaryScan>, index_count: usize, has_lob_meta: bool, has_lob_piece: bool,
) -> ffi::ExchangeAuxiliaryScanResult {
    use crate::partition_exchange::collect_exchange_indexes;
    let (result, global_indexes) = match collect_exchange_indexes(
        &mut ExchangeAuxiliaryScanWire(catalog), index_count, has_lob_meta, has_lob_piece,
    ) {
        Ok(global_indexes) => (Ok(()), global_indexes),
        Err(error) => (Err(error), Vec::new()),
    };
    ffi::ExchangeAuxiliaryScanResult { result: exchange_auxiliary_result(result), global_indexes }
}

fn invalidate_exchange_global_indexes(
    mut writer: Pin<&mut ffi::ExchangeGlobalIndexWriter>, plan: &ffi::ExchangeGlobalIndexes,
) -> i32 {
    crate::partition_exchange::invalidate_exchange_indexes(&plan.base, &plan.incoming, |incoming, table_id| {
        service_result(ffi::invalidate_exchange_global_index(writer.as_mut(), incoming, table_id))
    }).err().unwrap_or(0)
}

struct ExchangeAuxiliaryTabletWire<'a>(Pin<&'a mut ffi::ExchangeAuxiliaryTabletCatalog>);

fn exchange_auxiliary_partition(
    fact: ffi::ExchangeAuxiliaryPartition,
) -> Result<Option<crate::partition_exchange::AuxiliaryPartition>, i32> {
    service_result(fact.code)?;
    Ok(fact.present.then_some(crate::partition_exchange::AuxiliaryPartition {
        tablet: fact.tablet,
        same_bounds: fact.same_bounds,
    }))
}

impl crate::partition_exchange::AuxiliaryTabletCatalog for ExchangeAuxiliaryTabletWire<'_> {
    type Error = i32;

    fn table_tablet(&self, incoming: bool) -> u64 {
        ffi::read_exchange_auxiliary_table_tablet(&self.0, incoming)
    }

    fn locate_data_partition(&mut self, incoming: bool, slot: usize, child: bool) -> Result<bool, i32> {
        let fact = ffi::locate_exchange_auxiliary_data_partition(self.0.as_mut(), incoming, slot, child);
        service_result(fact.code).map(|()| fact.valid_source)
    }

    fn auxiliary_parent(&mut self) -> Result<Option<crate::partition_exchange::AuxiliaryPartition>, i32> {
        exchange_auxiliary_partition(ffi::read_exchange_auxiliary_parent(self.0.as_mut()))
    }

    fn auxiliary_child(&self) -> Result<Option<crate::partition_exchange::AuxiliaryPartition>, i32> {
        exchange_auxiliary_partition(ffi::read_exchange_auxiliary_child(&self.0))
    }

    fn append_pair(&mut self, base: u64, incoming: u64) -> Result<(), i32> {
        service_result(ffi::append_exchange_auxiliary_tablet_pair(self.0.as_mut(), base, incoming))
    }
}

fn collect_exchange_auxiliary_tablets(
    catalog: Pin<&mut ffi::ExchangeAuxiliaryTabletCatalog>, base: ffi::ExchangeAuxiliaryTabletLayout,
    incoming: ffi::ExchangeAuxiliaryTabletLayout, count: usize,
) -> ffi::ExchangeAuxiliaryTabletResult {
    use crate::partition_exchange::{AuxiliaryTabletError, AuxiliaryTabletLayout, collect_auxiliary_tablets};
    use ffi::{ExchangeAuxiliaryTabletLayout as Wire, ExchangeAuxiliaryTabletStatus as Status};
    let layout = |value| match value {
        Wire::Table => Some(AuxiliaryTabletLayout::Table),
        Wire::Partition => Some(AuxiliaryTabletLayout::Partition),
        Wire::Subpartition => Some(AuxiliaryTabletLayout::Subpartition),
        _ => None,
    };
    let (Some(base), Some(incoming)) = (layout(base), layout(incoming)) else {
        return ffi::ExchangeAuxiliaryTabletResult { code: 0, status: Status::InvalidSource };
    };
    let (code, status) = match collect_auxiliary_tablets(
        &mut ExchangeAuxiliaryTabletWire(catalog), base, incoming, count,
    ) {
        Ok(()) => (0, Status::Collected),
        Err(AuxiliaryTabletError::Catalog(code)) => (code, Status::Collected),
        Err(AuxiliaryTabletError::InvalidSource) => (0, Status::InvalidSource),
        Err(AuxiliaryTabletError::MissingPartition) => (0, Status::MissingPartition),
        Err(AuxiliaryTabletError::DifferentPartition) => (0, Status::DifferentPartition),
    };
    ffi::ExchangeAuxiliaryTabletResult { code, status }
}

struct ExchangeMetadataWire<'a>(Pin<&'a mut ffi::ExchangeMetadataWriter>);

impl crate::partition_exchange::MetadataWriter for ExchangeMetadataWire<'_> {
    type Error = i32;

    fn schemas_valid(&self) -> bool {
        ffi::exchange_metadata_schemas_valid(&self.0)
    }

    fn apply(&mut self, write: crate::partition_exchange::MetadataWrite) -> Result<(), i32> {
        use crate::partition_exchange::{MetadataSide, MetadataWrite::*, StatisticsLevel};
        use ffi::{ExchangeMetadataKind as Kind, ExchangeStatisticsLevel as Level};

        let (kind, source, destination, slot, level) = match write {
            LiveOwner(source, destination, slot) => (Kind::LiveOwner, source, destination, slot, Level::Table),
            Statistics(source, destination, slot, level) => {
                let level = match level {
                    StatisticsLevel::Table => Level::Table,
                    StatisticsLevel::Partition => Level::Partition,
                    StatisticsLevel::Subpartition => Level::Subpartition,
                };
                (Kind::Statistics, source, destination, slot, level)
            }
            DmlMonitor(source, destination, slot) => (Kind::DmlMonitor, source, destination, slot, Level::Table),
            PartitionDefinition(side) => (Kind::PartitionDefinition, side, side, 0, Level::Table),
            PrepareHistory(source, destination, slot) => (Kind::PrepareHistory, source, destination, slot, Level::Table),
            RefreshVersion(side) => (Kind::RefreshVersion, side, side, 0, Level::Table),
            History(side) => (Kind::History, side, side, 0, Level::Table),
            TableAttributes(side) => (Kind::TableAttributes, side, side, 0, Level::Table),
            ProtectWrites(source, destination) => (Kind::ProtectWrites, source, destination, 0, Level::Table),
        };
        service_result(ffi::write_exchange_metadata(self.0.as_mut(), ffi::ExchangeMetadataWrite {
            kind, source_incoming: source == MetadataSide::Incoming,
            destination_incoming: destination == MetadataSide::Incoming, slot, level,
        }))
    }
}

fn apply_exchange_metadata(
    writer: Pin<&mut ffi::ExchangeMetadataWriter>, facts: ffi::ExchangeMetadataFacts,
) -> ffi::ExchangeMetadataResult {
    use crate::partition_exchange::{MetadataError, MetadataFacts, MetadataTable, apply_metadata};

    let table = |facts: ffi::ExchangeMetadataTable| MetadataTable {
        tablet_count: facts.tablet_count,
        old_partition_count: facts.old_partition_count,
        new_partition_count: facts.new_partition_count,
        auxiliary: facts.auxiliary,
    };
    let (code, invalid_arguments) = match apply_metadata(&mut ExchangeMetadataWire(writer), MetadataFacts {
        base: table(facts.base), incoming: table(facts.incoming),
        base_subpartitioned: facts.base_subpartitioned,
        incoming_partitioned: facts.incoming_partitioned,
        exchange_partition_ids: facts.exchange_partition_ids,
    }) {
        Ok(()) => (0, false),
        Err(MetadataError::Write(code)) => (code, false),
        Err(MetadataError::InvalidArguments) => (0, true),
    };
    ffi::ExchangeMetadataResult { code, invalid_arguments }
}

struct ExchangeTabletWire<'a>(Pin<&'a mut ffi::ExchangeTabletCatalog>);

impl crate::partition_exchange::TabletCatalog for ExchangeTabletWire<'_> {
    type Error = i32;

    fn base_target(&self) -> crate::partition_exchange::TabletTarget {
        let fact = ffi::read_exchange_tablet_target(&self.0);
        crate::partition_exchange::TabletTarget {
            base_valid: fact.base_valid,
            parent_present: fact.parent_present,
            child_present: fact.child_present,
            parent_index_valid: fact.parent_index_valid,
            child_index_valid: fact.child_index_valid,
        }
    }

    fn append(&mut self, source: crate::partition_exchange::TabletSource) -> Result<(), i32> {
        use crate::partition_exchange::TabletSource;
        use ffi::ExchangeTabletSource as Wire;
        let source = match source {
            TabletSource::IncomingTable => Wire::IncomingTable,
            TabletSource::BaseParent => Wire::BaseParent,
            TabletSource::BaseChild => Wire::BaseChild,
            TabletSource::BaseChildren => Wire::BaseChildren,
            TabletSource::IncomingPartitions => Wire::IncomingPartitions,
        };
        service_result(ffi::append_exchange_tablets(self.0.as_mut(), source))
    }
}

fn collect_exchange_tablets(
    catalog: Pin<&mut ffi::ExchangeTabletCatalog>, route: ffi::ExchangePartitionRoute,
) -> ffi::ExchangeTabletResult {
    use crate::partition_exchange::{self, Route, TabletError as Error};
    use ffi::{ExchangePartitionRoute as Wire, ExchangeTabletStatus as Status};
    let route = match route {
        Wire::ParentAndTable => Route::ParentAndTable,
        Wire::ChildAndTable => Route::ChildAndTable,
        Wire::ChildrenAndPartitions => Route::ChildrenAndPartitions,
        _ => return ffi::ExchangeTabletResult { code: 0, status: Status::InvalidIndex },
    };
    let (code, status) = match partition_exchange::collect_tablets(&mut ExchangeTabletWire(catalog), route) {
        Ok(()) => (0, Status::Valid),
        Err(Error::Catalog(code)) => (code, Status::Valid),
        Err(Error::InvalidBase) => (0, Status::InvalidBase),
        Err(Error::MissingPartition) => (0, Status::MissingPartition),
        Err(Error::InvalidIndex) => (0, Status::InvalidIndex),
    };
    ffi::ExchangeTabletResult { code, status }
}

fn partition_format_group(group: crate::partition_schema_format::Group) -> ffi::PartitionSchemaGroup {
    use crate::partition_schema_format::Group;
    use ffi::PartitionNameGroup as Wire;
    let (kind, parent) = match group {
        Group::Parents => (Wire::Partitions, 0),
        Group::Template => (Wire::Template, 0),
        Group::Children(parent) => (Wire::Children, parent),
    };
    ffi::PartitionSchemaGroup { kind, parent }
}

struct PartitionFormatWire<'a>(Pin<&'a mut ffi::PartitionSchemaFormatCatalog>);

impl crate::partition_schema_format::Catalog for PartitionFormatWire<'_> {
    type Error = i32;

    fn layout(&self) -> crate::partition_schema_format::Layout {
        let facts = ffi::read_format_partition_layout(&self.0);
        crate::partition_schema_format::Layout {
            stored_partitioned: facts.stored_partitioned, stored_composite: facts.stored_composite,
            partitioned: facts.partitioned, composite: facts.composite,
            hash_parents: facts.hash_parents, hash_children: facts.hash_children,
            parents_present: facts.parents_present, template_present: facts.template_present,
            parents: facts.parents, configured_parents: facts.configured_parents,
            template_children: facts.template_children, configured_template_children: facts.configured_template_children,
        }
    }

    fn leaf_count(&self) -> Result<i64, i32> {
        let fact = ffi::read_format_leaf_count(&self.0);
        service_result(fact.code).map(|()| fact.count)
    }

    fn child_count(&self, parent: i64) -> Result<i64, i32> {
        let fact = ffi::read_format_child_count(&self.0, parent);
        service_result(fact.code).map(|()| fact.count)
    }

    fn reserve(&mut self, group: crate::partition_schema_format::Group, count: i64) -> Result<(), i32> {
        service_result(ffi::reserve_format_partitions(self.0.as_mut(), partition_format_group(group), count))
    }

    fn add_named(&mut self, group: crate::partition_schema_format::Group, template_index: i64, name: &[u8])
        -> Result<(), i32>
    {
        service_result(ffi::add_format_partition(self.0.as_mut(), partition_format_group(group), template_index, name))
    }

    fn name(&self, group: crate::partition_schema_format::Group, slot: i64) -> Result<&[u8], i32> {
        let fact = ffi::read_format_partition_name(&self.0, partition_format_group(group), slot);
        service_result(fact.code).map(|()| fact.name)
    }

    fn index(&self, group: crate::partition_schema_format::Group, slot: i64) -> Result<i64, i32> {
        let fact = ffi::read_format_partition_index(&self.0, partition_format_group(group), slot);
        service_result(fact.code).map(|()| fact.index)
    }

    fn set_index(&mut self, group: crate::partition_schema_format::Group, slot: i64, index: i64) -> Result<(), i32> {
        service_result(ffi::write_format_partition_index(self.0.as_mut(), partition_format_group(group), slot, index))
    }

    fn mark_template_valid(&mut self) {
        ffi::mark_format_template_valid(self.0.as_mut());
    }
}

fn format_catalog_partition_schema(
    catalog: Pin<&mut ffi::PartitionSchemaFormatCatalog>, capacity: usize, template_only: bool,
) -> ffi::PartitionSchemaFormatResult {
    use crate::partition_schema_format::{self, Error};
    use ffi::PartitionSchemaFormatStatus as Status;
    let (code, status, generated) = match partition_schema_format::format(
        &mut PartitionFormatWire(catalog), capacity, template_only,
    ) {
        Ok(generated) => (0, Status::Valid, generated),
        Err(Error::Storage(code)) => (code, Status::Valid, false),
        Err(Error::InvalidLayout) => (0, Status::InvalidLayout, false),
        Err(Error::InvalidIndex) => (0, Status::InvalidIndex, false),
        Err(Error::HashNameOverflow) => (0, Status::HashNameOverflow, false),
        Err(Error::TemplateNameOverflow) => (0, Status::TemplateNameOverflow, false),
    };
    ffi::PartitionSchemaFormatResult { code, status, generated }
}

fn plan_partition_identifiers(
    schema: &ffi::PartitionIdentifierSchema, facts: ffi::IdentifierFacts, objects: bool, children_only: bool,
) -> ffi::IdentifierPlan {
    use crate::partition_identifiers::{self, Error, Facts, Level, Request, Route};
    use ffi::{IdentifierPartitionLevel as WireLevel, IdentifierRoute as Wire, IdentifierStatus as Status};
    let facts = Facts {
        level: match facts.level {
            WireLevel::Table => Level::Table,
            WireLevel::Partition => Level::Partition,
            WireLevel::Subpartition => Level::Subpartition,
            _ => Level::Invalid,
        },
        inner: facts.inner,
        system: facts.system,
        virtual_or_view: facts.virtual_or_view,
        parents: facts.parents,
        configured_parents: facts.configured_parents,
    };
    let request = if objects { Request::Objects { children_only } } else { Request::Tablets };
    let (status, route, count) = match partition_identifiers::plan(facts, request, || ffi::read_identifier_leaves(schema)) {
        Ok(plan) => (Status::Valid, match plan.route {
            Route::Skip => Wire::Skip,
            Route::SchemaId => Wire::SchemaId,
            Route::Table => Wire::Table,
            Route::Parents => Wire::Parents,
            Route::Children => Wire::Children,
            Route::ParentsThenChildren => Wire::ParentsThenChildren,
            Route::Invalid => Wire::Invalid,
        }, plan.count),
        Err(Error::InvalidCount) => (Status::InvalidCount, Wire::Skip, 0),
        Err(_) => (Status::InvalidLayout, Wire::Skip, 0),
    };
    ffi::IdentifierPlan { status, route, count }
}

struct IdentifierWriterWire<'a>(Pin<&'a mut ffi::PartitionIdentifierWriter>);

impl crate::partition_identifiers::Writer for IdentifierWriterWire<'_> {
    type Error = i32;

    fn children(&self, parent: i64) -> Result<crate::partition_identifiers::Children, i32> {
        let fact = ffi::read_identifier_children(&self.0, parent);
        service_result(fact.code)?;
        Ok(crate::partition_identifiers::Children {
            count: fact.count, has_array: fact.has_array, parent_id: fact.parent_id,
        })
    }

    fn write(&mut self, target: crate::partition_identifiers::Target) -> Result<(), i32> {
        use crate::partition_identifiers::Target;
        use ffi::IdentifierTarget as Wire;
        let (target, parent, child) = match target {
            Target::SchemaId => (Wire::SchemaId, 0, 0),
            Target::Table => (Wire::Table, 0, 0),
            Target::Parent(parent) => (Wire::Parent, parent, 0),
            Target::Child { parent, slot } => (Wire::Child, parent, slot),
        };
        service_result(ffi::assign_partition_identifier(self.0.as_mut(), target, parent, child))
    }
}

fn apply_partition_identifiers(
    writer: Pin<&mut ffi::PartitionIdentifierWriter>, route: ffi::IdentifierRoute, objects: bool,
    parents: i64, has_parts: bool,
) -> ffi::IdentifierApplyResult {
    use crate::partition_identifiers::{self, Error, Request, Route};
    use ffi::{IdentifierRoute as Wire, IdentifierStatus as Status};
    let route = match route {
        Wire::Skip => Route::Skip,
        Wire::SchemaId => Route::SchemaId,
        Wire::Table => Route::Table,
        Wire::Parents => Route::Parents,
        Wire::Children => Route::Children,
        Wire::ParentsThenChildren => Route::ParentsThenChildren,
        _ => Route::Invalid,
    };
    let request = if objects { Request::Objects { children_only: false } } else { Request::Tablets };
    let (code, status) = match partition_identifiers::apply(
        &mut IdentifierWriterWire(writer), route, request, parents, has_parts,
    ) {
        Ok(()) => (0, Status::Valid),
        Err(Error::Write(code)) => (code, Status::Valid),
        Err(_) => (0, Status::InvalidLayout),
    };
    ffi::IdentifierApplyResult { code, status }
}

fn plan_catalog_partition_append_indexes(
    catalog: &ffi::PartitionAppendCatalog, subpartition: bool, composite: bool, requests: i64, existing: i64,
) -> ffi::CatalogAppendIndexPlan {
    use crate::partition_append::{self, Error, IndexLayout};
    use ffi::CatalogAppendStatus as Status;
    let layout = if subpartition {
        IndexLayout::ExistingParents { requests, existing }
    } else {
        IndexLayout::NewParents { requests, composite }
    };
    let result = partition_append::plan_indexes(catalog, layout, ffi::creation_column_names_equal);
    let (code, status, assignments) = match result {
        Ok(assignments) => (0, Status::Valid, assignments.into_iter().map(|assignment| ffi::CatalogAppendAssignment {
            parent: assignment.parent,
            children: assignment.children,
        }).collect()),
        Err(Error::Catalog(code)) => (code, Status::Valid, Vec::new()),
        Err(Error::UnknownParent) => (0, Status::UnknownParent, Vec::new()),
        Err(_) => (0, Status::InvalidLayout, Vec::new()),
    };
    ffi::CatalogAppendIndexPlan { code, status, assignments }
}

fn validate_catalog_partition_append(
    catalog: &ffi::PartitionAppendCatalog, facts: ffi::CatalogAppendFacts, subpartition: bool,
) -> ffi::CatalogAppendResult {
    use crate::partition_append::{self, Error, Facts, Family};
    use ffi::CatalogAppendStatus as Status;
    let result = partition_append::validate(
        catalog,
        Facts {
            partitioned: facts.partitioned,
            composite: facts.composite,
            family: match facts.family {
                ffi::CatalogAppendFamily::Range => Family::Range,
                ffi::CatalogAppendFamily::List => Family::List,
                _ => Family::Unsupported,
            },
            has_existing: facts.has_existing,
            has_proposed: facts.has_proposed,
            existing_count: facts.existing_count,
            proposed_count: facts.proposed_count,
            total: facts.total,
            limit: facts.limit,
        },
        subpartition,
        ffi::creation_column_names_equal,
    );
    let (code, status, name) = match result {
        Ok(()) => (0, Status::Valid, Vec::new()),
        Err(Error::Catalog(code)) => (code, Status::Valid, Vec::new()),
        Err(Error::InvalidLayout) => (0, Status::InvalidLayout, Vec::new()),
        Err(Error::NotPartitioned) => (0, Status::NotPartitioned, Vec::new()),
        Err(Error::RequiresRangeOrList) => (0, Status::RequiresRangeOrList, Vec::new()),
        Err(Error::Limit) => (0, Status::Limit, Vec::new()),
        Err(Error::DuplicateParent(name)) => (0, Status::DuplicateParent, name),
        Err(Error::DuplicateChild(name)) => (0, Status::DuplicateChild, name),
        Err(Error::UnknownParent) => (0, Status::UnknownParent, Vec::new()),
        Err(Error::RangeOrder) => (0, Status::RangeOrder, Vec::new()),
    };
    ffi::CatalogAppendResult { code, status, name }
}

fn catalog_partition_removal_name(
    catalog: &ffi::PartitionRemovalCatalog, source: crate::partition_definition::RemovalNameSource, index: i64,
) -> Result<&[u8], i32> {
    use crate::partition_definition::RemovalNameSource;
    let fact = ffi::read_removal_partition_name(catalog, matches!(source, RemovalNameSource::Requested), index);
    service_result(fact.code).map(|()| fact.name)
}

fn catalog_partition_removal_result(
    result: Result<(), crate::partition_definition::CatalogRemovalError<i32>>,
) -> ffi::CatalogRemovalResult {
    use crate::partition_definition::CatalogRemovalError as Error;
    use ffi::CatalogRemovalStatus as Status;
    let status = match result {
        Ok(()) => Status::Valid,
        Err(Error::Read(code)) => return ffi::CatalogRemovalResult { code, status: Status::Valid },
        Err(Error::MissingRequest) => Status::MissingRequest,
        Err(Error::NotPartitioned) => Status::NotPartitioned,
        Err(Error::RequiresRangeOrList) => Status::RequiresRangeOrList,
        Err(Error::ForeignKey) => Status::ForeignKey,
        Err(Error::LastPartition) => Status::LastPartition,
        Err(Error::UnknownPartition) => Status::UnknownPartition,
    };
    ffi::CatalogRemovalResult { code: 0, status }
}

fn route_catalog_partition_removal(
    catalog: &ffi::PartitionRemovalCatalog, requests: i64, existing: i64,
) -> ffi::CatalogPartitionRoutingResult {
    let mut slots = Vec::new();
    let result = crate::partition_definition::visit_catalog_partition_targets(
        requests, existing, |source, index| catalog_partition_removal_name(catalog, source, index),
        ffi::creation_column_names_equal, |slot| slots.push(slot),
    );
    if result.is_err() {
        slots.clear();
    }
    ffi::CatalogPartitionRoutingResult { check: catalog_partition_removal_result(result), slots }
}

fn validate_catalog_partition_removal(
    operation: ffi::CatalogRemovalOperation, facts: ffi::CatalogRemovalFacts, catalog: &ffi::PartitionRemovalCatalog,
) -> ffi::CatalogRemovalResult {
    use crate::partition_definition::{self, RemovalCatalogFacts};
    use ffi::CatalogRemovalOperation as Operation;
    use ffi::CatalogRemovalStatus as Status;
    let operation = match operation {
        Operation::Drop => PartitionRemoval::Drop,
        Operation::Truncate => PartitionRemoval::Truncate,
        Operation::DropSubpartition => PartitionRemoval::DropSubpartition,
        Operation::TruncateSubpartition => PartitionRemoval::TruncateSubpartition,
        _ => return ffi::CatalogRemovalResult { code: 0, status: Status::MissingRequest },
    };
    let result = partition_definition::validate_catalog_removal(
        operation,
        RemovalCatalogFacts {
            partitioned: facts.partitioned,
            composite: facts.composite,
            parent_range_or_list: facts.parent_range_or_list,
            child_range_or_list: facts.child_range_or_list,
            has_requested_partitions: facts.has_requested_partitions,
            requested_count: facts.requested_count,
            existing_count: facts.existing_count,
        },
        (0..facts.foreign_key_count).map(|index| {
            let key = ffi::read_removal_foreign_key(catalog, index);
            (key.parent, key.child)
        }),
        |source, index| catalog_partition_removal_name(catalog, source, index),
        ffi::creation_column_names_equal,
    );
    catalog_partition_removal_result(result)
}

fn validate_partition_removal(
    names: &[ffi::PartitionNameInput<'_>], subpartition: bool, partitioned: bool,
    composite: bool, parent_hash: bool, child_hash: bool,
) -> ffi::PartitionRemovalResult {
    use crate::partition_definition::{self, RemovalError as Error, RemovalLayout as Layout};
    use ffi::PartitionRemovalStatus as Status;
    let layout = if !partitioned {
        Layout::Unpartitioned
    } else if composite {
        Layout::Composite { parent_hash, child_hash }
    } else {
        Layout::SingleLevel { hash: parent_hash }
    };
    let (status, duplicate) = match partition_definition::validate_partition_removal(
        layout, subpartition, names, |name| name.text, ffi::creation_column_names_equal,
    ) {
        Ok(()) => (Status::Valid, 0),
        Err(Error::Unpartitioned) => (Status::Unpartitioned, 0),
        Err(Error::NotComposite) => (Status::NotComposite, 0),
        Err(Error::HashPartition) => (Status::HashPartition, 0),
        Err(Error::HashSubpartition) => (Status::HashSubpartition, 0),
        Err(Error::MissingNames) => (Status::MissingNames, 0),
        Err(Error::Duplicate(index)) => (Status::Duplicate, index),
    };
    ffi::PartitionRemovalResult { status, duplicate }
}

fn plan_added_partition_layout(
    elements: &[ffi::BoundPartitionElement<'_>], single_level: bool,
    has_template: bool, template_valid: bool, hash_children: bool,
) -> ffi::AddedPartitionPlan {
    use crate::partition_definition::{self, AddedPartitionLayout as Layout, AddedPartitionLayoutError as Error};
    use ffi::AddedPartitionAction as Action;

    let (action, template_valid, default_hash_count) = match partition_definition::plan_added_partition_layout(
        elements.iter().map(|element| !element.subpartitions.is_empty()),
        single_level, has_template, template_valid, hash_children,
    ) {
        Ok(Layout::SingleLevel) => (Action::SingleLevel, false, 0),
        Ok(Layout::ReuseTemplate { valid }) => (Action::ReuseTemplate, valid, 0),
        Ok(Layout::ExplicitChildren { template_valid }) => (Action::ExplicitChildren, template_valid, 0),
        Ok(Layout::DefaultChild { template_valid, hash_count }) => {
            (Action::DefaultChild, template_valid, hash_count.unwrap_or_default())
        }
        Err(Error::MissingElements) => (Action::MissingElements, false, 0),
        Err(Error::NotComposite) => (Action::NotComposite, false, 0),
        Err(Error::MixedChildren) => (Action::MixedChildren, false, 0),
    };
    ffi::AddedPartitionPlan { action, template_valid, default_hash_count }
}

fn bind_optional_partition(node: Option<&Node>) -> ffi::BoundPartition<'_> {
    let definition = node.and_then(|node| PartitionDefinition::bind(node, config::config::max_partition_num()));
    partition_wire(definition.as_ref())
}

fn foreign_key_wire<'a>(key: &ForeignKeyDeclaration<'a>) -> ffi::BoundForeignKey<'a> {
    use ffi::ForeignKeyStatus as Status;
    fn action_wire(action: ReferenceAction) -> ffi::ForeignKeyAction {
        match action {
            ReferenceAction::Restrict => ffi::ForeignKeyAction::Restrict,
            ReferenceAction::Cascade => ffi::ForeignKeyAction::Cascade,
            ReferenceAction::SetNull => ffi::ForeignKeyAction::SetNull,
            ReferenceAction::NoAction => ffi::ForeignKeyAction::NoAction,
        }
    }
    let (status, update, delete) = match &key.actions {
        Ok(actions) => (Status::Bound, actions.update, actions.delete),
        Err(error) => {
            let status = match error {
                ActionError::InvalidOptions => Status::InvalidOptions,
                ActionError::SetDefault => Status::SetDefault,
            };
            (status, ReferenceAction::Restrict, ReferenceAction::Restrict)
        }
    };
    ffi::BoundForeignKey {
        status,
        parent: table_name_input(&key.parent),
        has_name: key.name.is_some(),
        name: key.name.unwrap_or_default(),
        columns: key.columns.iter().map(|text| ffi::ForeignKeyColumn { text }).collect(),
        parent_columns: key.parent_columns.iter().map(|text| ffi::ForeignKeyColumn { text }).collect(),
        on_update: action_wire(update),
        on_delete: action_wire(delete),
    }
}

fn bind_column_name<'a>(
    reference: &'a Node,
    database: &[u8],
    table: &[u8],
) -> ffi::BoundColumnName<'a> {
    column_name_result(crate::column_definition::bind_column_name(reference, database, table))
}

fn column_name_result<'a>(
    result: Result<&'a [u8], crate::column_definition::ColumnNameError<'a>>,
) -> ffi::BoundColumnName<'a> {
    use crate::column_definition::ColumnNameError;
    use ffi::ColumnNameStatus as Status;
    let (status, text) = match result {
        Ok(name) => (Status::Bound, name),
        Err(ColumnNameError::WrongDatabase(db)) => (Status::WrongDatabase, db),
        Err(ColumnNameError::WrongTable(table)) => (Status::WrongTable, table),
        Err(ColumnNameError::Invalid(name)) => (Status::Invalid, name),
        Err(ColumnNameError::TooLong(name)) => (Status::TooLong, name),
        Err(ColumnNameError::Missing) => (Status::Missing, &[][..]),
    };
    ffi::BoundColumnName { status, text }
}

impl<'a> ffi::BoundColumnType<'a> {
    fn other() -> Self {
        Self {
            kind: ffi::ColumnTypeKind::Other,
            integer_size: ffi::IntegerColumnSize::Regular,
            is_unsigned: false,
            precision: 0,
            scale: 0,
            limit: 0,
            zerofill: false,
            parameter: &[],
            geometry_subtype: 0,
            character: ffi::CharacterTypeInput {
                present: false,
                set_length: false,
                length: 0,
                has_charset: false,
                charset: &[],
                has_collation: false,
                collation: &[],
                binary_encoding: false,
                binary_collation: false,
                string_lob: false,
                length_error_limit: 0,
            },
        }
    }

    fn integer(ty: crate::column_definition::IntegerColumnType) -> Self {
        use ffi::IntegerColumnSize as Size;
        use sql_types::{IntegerType, IntegerWidth};
        let (width, is_unsigned) = match ty.ty {
            IntegerType::Signed(width) => (width, false),
            IntegerType::Unsigned(width) => (width, true),
        };
        Self {
            kind: ffi::ColumnTypeKind::Integer,
            integer_size: match width {
                IntegerWidth::Bits8 => Size::Tiny,
                IntegerWidth::Bits16 => Size::Small,
                IntegerWidth::Bits24 => Size::Medium,
                IntegerWidth::Bits32 => Size::Regular,
                IntegerWidth::Bits64 => Size::Big,
            },
            is_unsigned,
            precision: ty.display_width,
            zerofill: ty.zerofill,
            ..Self::other()
        }
    }

    fn from_type(ty: crate::column_definition::ColumnType<'a>) -> Self {
        use crate::column_definition::{CharacterStorage, ColumnType, DecimalStorage, TemporalStorage};
        use ffi::ColumnTypeKind as Kind;
        match ty {
            ColumnType::Integer(ty) => Self::integer(ty),
            ColumnType::Decimal(ty) => Self {
                kind: match ty.storage {
                    DecimalStorage::Signed => Kind::Decimal,
                    DecimalStorage::Unsigned => Kind::UnsignedDecimal,
                    DecimalStorage::DecimalInt => Kind::DecimalInt,
                },
                precision: i16::from(ty.ty.precision()),
                scale: i16::from(ty.ty.scale()),
                zerofill: ty.zerofill,
                ..Self::other()
            },
            ColumnType::Floating(ty) => Self {
                kind: if ty.double_precision { Kind::Double } else { Kind::Float },
                is_unsigned: ty.unsigned,
                precision: ty.precision,
                scale: ty.scale,
                zerofill: ty.zerofill,
                ..Self::other()
            },
            ColumnType::Temporal(ty) => Self {
                kind: match ty.storage {
                    TemporalStorage::Date => Kind::Date,
                    TemporalStorage::DateTime => Kind::DateTime,
                    TemporalStorage::MySqlDate => Kind::MySqlDate,
                    TemporalStorage::MySqlDateTime => Kind::MySqlDateTime,
                    TemporalStorage::Time => Kind::Time,
                    TemporalStorage::Timestamp => Kind::Timestamp,
                    TemporalStorage::Year => Kind::Year,
                },
                precision: ty.precision,
                scale: ty.scale,
                ..Self::other()
            },
            ColumnType::Bit(ty) => Self {
                kind: Kind::Bit,
                precision: i16::from(ty.width()),
                ..Self::other()
            },
            ColumnType::Character(ty) => Self {
                kind: match ty.storage {
                    CharacterStorage::Char => Kind::Char,
                    CharacterStorage::Varchar => Kind::Varchar,
                    CharacterStorage::TinyText => Kind::TinyText,
                    CharacterStorage::Text => Kind::Text,
                    CharacterStorage::MediumText => Kind::MediumText,
                    CharacterStorage::LongText => Kind::LongText,
                    CharacterStorage::Enum => Kind::Enum,
                    CharacterStorage::Set => Kind::Set,
                },
                character: ffi::CharacterTypeInput {
                    present: true,
                    set_length: ty.length.is_some(),
                    length: ty.length.unwrap_or_default(),
                    has_charset: ty.charset.is_some(),
                    charset: ty.charset.unwrap_or_default(),
                    has_collation: ty.collation.is_some(),
                    collation: ty.collation.unwrap_or_default(),
                    binary_encoding: ty.binary_encoding,
                    binary_collation: ty.binary_collation,
                    string_lob: ty.string_lob,
                    length_error_limit: ty.length_error_limit.unwrap_or_default(),
                },
                ..Self::other()
            },
            ColumnType::Json => Self { kind: Kind::Json, ..Self::other() },
            ColumnType::Geometry(subtype) => Self {
                kind: Kind::Geometry,
                geometry_subtype: subtype.repr,
                ..Self::other()
            },
            ColumnType::Collection => Self { kind: Kind::Collection, ..Self::other() },
        }
    }

    fn error(error: crate::column_definition::ColumnTypeError<'a>) -> Self {
        use crate::column_definition::{ColumnTypeError, DISPLAY_WIDTH_LIMIT, FLOATING_SCALE_LIMIT};
        use ffi::ColumnTypeKind as Kind;
        use sql_decimal::DeclarationError;
        match error {
            ColumnTypeError::InvalidParameter(parameter) => Self {
                kind: Kind::InvalidParameter,
                parameter,
                ..Self::other()
            },
            ColumnTypeError::DisplayWidthTooLarge => Self {
                kind: Kind::DisplayWidthTooLarge,
                limit: i64::from(DISPLAY_WIDTH_LIMIT),
                ..Self::other()
            },
            ColumnTypeError::CharacterLengthTooLarge(limit) => Self {
                kind: Kind::CharacterLengthTooLarge,
                limit: i64::from(limit),
                ..Self::other()
            },
            ColumnTypeError::BitWidthTooLarge => Self {
                kind: Kind::DisplayWidthTooLarge,
                limit: i64::from(sql_types::BitType::MAX_WIDTH),
                ..Self::other()
            },
            ColumnTypeError::TemporalScaleTooLarge(precision) => Self {
                kind: Kind::PrecisionTooLarge,
                precision,
                limit: i64::from(sql_types::FractionalSecondsPrecision::MAX),
                ..Self::other()
            },
            ColumnTypeError::FloatingScaleTooLarge(scale) => Self {
                kind: Kind::ScaleTooLarge,
                scale,
                limit: i64::from(FLOATING_SCALE_LIMIT),
                ..Self::other()
            },
            ColumnTypeError::InvalidFloatingPrecision => Self {
                kind: Kind::InvalidFloatingPrecision,
                ..Self::other()
            },
            ColumnTypeError::Collection(error) => {
                use crate::collection_definition::{CollectionError, MAX_VARCHAR_ELEMENT_LENGTH};
                let detail: &[u8] = match error {
                    CollectionError::UnsupportedElement => &[],
                    CollectionError::CollectionKey => b"map key in colloction type is",
                    CollectionError::BinaryElement => b"array element in binary type",
                    CollectionError::Depth => b"ARRAY DEPTH exceeds the maximum allowed(6)",
                    CollectionError::VectorDimension => b"vector column dim less or equal to zero or larger than 16000 is",
                    CollectionError::VarcharLength => return Self {
                        kind: Kind::CollectionVarcharLength,
                        limit: i64::from(MAX_VARCHAR_ELEMENT_LENGTH),
                        ..Self::other()
                    },
                    CollectionError::InvalidSyntax => return Self {
                        kind: Kind::InvalidCollection,
                        ..Self::other()
                    },
                };
                Self { kind: Kind::CollectionUnsupported, parameter: detail, ..Self::other() }
            }
            ColumnTypeError::InvalidDeclaration(error, precision, scale) => Self {
                kind: match error {
                    DeclarationError::PrecisionTooLarge => Kind::PrecisionTooLarge,
                    DeclarationError::ScaleTooLarge => Kind::ScaleTooLarge,
                    DeclarationError::ScaleExceedsPrecision => Kind::ScaleExceedsPrecision,
                },
                precision: precision.min(i16::MAX as u64) as i16,
                scale: scale.min(i16::MAX as u64) as i16,
                limit: match error {
                    DeclarationError::PrecisionTooLarge => i64::from(sql_decimal::MAX_PRECISION),
                    DeclarationError::ScaleTooLarge => i64::from(sql_decimal::MAX_SCALE),
                    DeclarationError::ScaleExceedsPrecision => 0,
                },
                ..Self::other()
            },
        }
    }
}

impl From<ffi::ColumnTypeOptions> for crate::column_definition::ColumnTypeOptions {
    fn from(options: ffi::ColumnTypeOptions) -> Self {
        Self {
            enable_decimal_int: options.enable_decimal_int,
            convert_real_to_decimal: options.convert_real_to_decimal,
            mysql_compatible_dates: options.mysql_compatible_dates,
            for_pl: options.for_pl,
        }
    }
}

impl From<ffi::ScalarOptionContext> for crate::scalar_table_option::Context {
    fn from(facts: ffi::ScalarOptionContext) -> Self {
        Self {
            create_table: facts.create_table, alter_table: facts.alter_table, index: facts.index,
            user_table: facts.user_table, has_session: facts.has_session, pctfree_limit: facts.pctfree_limit,
            lob_threshold_max: facts.lob_threshold_max,
        }
    }
}

fn encode_scalar_table_option(bound: crate::scalar_table_option::Binding<'_>) -> ffi::BoundScalarOption<'_> {
    use crate::scalar_table_option::{Effect, Error, TableMode};
    use ffi::{ScalarOptionEffect as Action, ScalarOptionStatus as Status};
    let mut result = ffi::BoundScalarOption {
        status: Status::Unhandled,
        effect: Action::None,
        value: 0,
        seed: 0,
        text: &[],
        spelling_start: 0,
        spelling_end: 0,
        row_format: sql_parser::TableRowFormat::Dynamic,
        table_mode: ffi::TableMode::Normal,
    };
    let (effect, value) = match bound {
        Ok(Some(bound)) => bound,
        Ok(None) => return result,
        Err(error) => {
            result.status = match error {
                Error::UnsignedRequired => Status::UnsignedRequired,
                Error::InvalidArgument(message) => {
                    result.text = message;
                    Status::InvalidArgument
                }
                Error::Unsupported(message) => {
                    result.text = message.as_bytes();
                    Status::Unsupported
                }
                Error::BlockSize => Status::BlockSize,
                Error::InvalidConfig => Status::InvalidConfig,
                Error::NotAllowed => Status::NotAllowed,
                Error::ParseSql => Status::ParseSql,
                Error::InvalidEngine(spelling) => {
                    result.spelling_start = spelling.start;
                    result.spelling_end = spelling.end;
                    Status::InvalidEngine
                }
                Error::InvalidAutoIncrement => Status::InvalidAutoIncrement,
                Error::UnsupportedTableMode(name) => {
                    result.text = name;
                    Status::UnsupportedTableMode
                }
                Error::Unexpected => Status::Unexpected,
            };
            return result;
        }
    };
    result.status = Status::Apply;
    result.value = value;
    result.effect = match effect {
        Effect::SemistructEncoding => Action::SemistructEncoding,
        Effect::ProgressiveMerge => Action::ProgressiveMerge,
        Effect::MicroIndex => Action::MicroIndex,
        Effect::Parallel => Action::Parallel,
        Effect::BlockSize => Action::BlockSize,
        Effect::TabletSize => Action::TabletSize,
        Effect::PctFree => Action::PctFree,
        Effect::AutoIncrementCache => Action::AutoIncrementCache,
        Effect::AutoIncrement(seed) => {
            result.seed = seed;
            Action::AutoIncrement
        }
        Effect::Comment(text) => {
            result.text = text;
            Action::Comment
        }
        Effect::LobThreshold => Action::LobThreshold,
        Effect::ReadOnly => Action::ReadOnly,
        Effect::Organization => Action::Organization,
        Effect::EngineWarning(name) => {
            result.text = name;
            Action::EngineWarning
        }
        Effect::Compression(name) => {
            result.text = name;
            Action::Compression
        }
        Effect::RowFormat(format) => {
            result.row_format = format;
            Action::RowFormat
        }
        Effect::TableMode(mode) => {
            result.table_mode = match mode {
                TableMode::Normal => ffi::TableMode::Normal,
                TableMode::Queuing => ffi::TableMode::Queuing,
                TableMode::Moderate => ffi::TableMode::Moderate,
                TableMode::Super => ffi::TableMode::Super,
                TableMode::Extreme => ffi::TableMode::Extreme,
            };
            Action::TableMode
        }
    };
    result
}

impl From<ffi::StorageChunkLimits> for crate::storage_chunk::Limits {
    fn from(limits: ffi::StorageChunkLimits) -> Self {
        Self { min_bytes: limits.min_bytes, max_bytes: limits.max_bytes }
    }
}

fn storage_chunk_status(error: crate::storage_chunk::Error) -> ffi::StorageChunkStatus {
    use crate::storage_chunk::Error;
    use ffi::StorageChunkStatus as Status;
    match error {
        Error::JsonRequired => Status::JsonRequired,
        Error::InvalidText => Status::InvalidText,
        Error::UnsignedRequired => Status::UnsignedRequired,
        Error::Bounds => Status::Bounds,
    }
}

fn bind_json_storage(node: &Node, limits: ffi::StorageChunkLimits) -> ffi::BoundJsonStorage<'_> {
    use ffi::StorageChunkStatus as Status;
    let Some(storage) = crate::storage_chunk::bind_json_storage(node, limits.into()) else {
        return ffi::BoundJsonStorage { column: &[], status: Status::Unexpected, chunk_bytes: 0 };
    };
    encode_json_storage(storage)
}

fn encode_json_storage(storage: crate::storage_chunk::JsonStorage<'_>) -> ffi::BoundJsonStorage<'_> {
    use ffi::StorageChunkStatus as Status;
    let (status, chunk_bytes) = match storage.chunk_size {
        Ok(bytes) => (Status::Valid, bytes),
        Err(error) => (storage_chunk_status(error), 0),
    };
    ffi::BoundJsonStorage { column: storage.column, status, chunk_bytes }
}

struct ColumnAttributeWire<'a> {
    ctx: Pin<&'a mut ffi::ColumnAttributeAdapter>,
}

impl crate::column_attributes::ColumnWriter for ColumnAttributeWire<'_> {
    type Error = i32;

    fn apply(&mut self, action: crate::column_attributes::Action<'_>) -> Result<(), i32> {
        use crate::column_attributes::Action;
        use ffi::ColumnAttributeAction as Wire;
        let mut effect = ffi::ColumnAttributeEffect {
            action: Wire::PublishChecks,
            text: &[],
            srid: 0,
            chunk_bytes: 0,
            enabled: false,
            sum: false,
        };
        effect.action = match action {
            Action::Null { nullable } => {
                effect.enabled = nullable;
                Wire::Null
            }
            Action::NotNull => Wire::NotNull,
            Action::PrimaryKey => Wire::PrimaryKey,
            Action::Unique => Wire::Unique,
            Action::AutoIncrement => Wire::AutoIncrement,
            Action::Comment(text) => {
                effect.text = text;
                Wire::Comment
            }
            Action::OnUpdate => Wire::OnUpdate,
            Action::Srid(srid) => {
                effect.srid = srid;
                Wire::Srid
            }
            Action::Chunk(bytes) => {
                effect.chunk_bytes = bytes;
                Wire::Chunk
            }
            Action::SkipIndex { min_max, sum } => {
                effect.enabled = min_max;
                effect.sum = sum;
                Wire::SkipIndex
            }
            Action::Collation(text) => {
                effect.text = text;
                Wire::Collation
            }
            Action::PublishDefault => Wire::PublishDefault,
            Action::PublishChecks => Wire::PublishChecks,
            Action::RequireValue => Wire::RequireValue,
        };
        service_result(ffi::apply_column_attribute(self.ctx.as_mut(), effect))
    }

    fn prepare_default(&mut self, syntax: &Node) -> Result<crate::column_attributes::DefaultValue, i32> {
        let bound = bind_default_value(syntax, ffi::column_literal_context(self.ctx.as_ref().get_ref()));
        let fact = ffi::prepare_column_default(self.ctx.as_mut(), &bound);
        service_result(fact.code)?;
        Ok(crate::column_attributes::DefaultValue {
            null: fact.null,
            timestamp_scale: fact.current_timestamp.then_some(fact.scale),
        })
    }

    fn stored_default_is_null(&self) -> bool {
        ffi::stored_column_default_is_null(self.ctx.as_ref().get_ref())
    }

    fn existing_check_names(&self) -> Result<Vec<Box<[u8]>>, i32> {
        let result = ffi::existing_column_checks(self.ctx.as_ref().get_ref());
        service_result(result.code)?;
        Ok(result.names.into_iter().map(|name| name.text.into_boxed_slice()).collect())
    }

    fn generate_check_name(&mut self) -> Result<Box<[u8]>, i32> {
        let result = ffi::generate_column_check_name(self.ctx.as_ref().get_ref());
        service_result(result.code)?;
        Ok(result.name.into_boxed_slice())
    }

    fn apply_check(&mut self, check: &crate::check_constraint::CheckConstraint<'_>) -> Result<(), i32> {
        service_result(ffi::apply_column_check(
            self.ctx.as_mut(), check.expression, &check.name, check.generated, check.enforced,
        ))
    }
}

fn apply_normal_column_attributes(
    attributes: &[Node],
    ctx: Pin<&mut ffi::ColumnAttributeAdapter>,
    facts: ffi::ColumnAttributeFacts,
) -> ffi::ColumnAttributeResult {
    use crate::column_attributes::{self, Capabilities, InitialState, Storage};
    use ffi::ColumnAttributeStorage as Wire;
    let capabilities = Capabilities {
        storage: match facts.storage {
            Wire::Text => Storage::Text,
            Wire::Json => Storage::Json,
            Wire::Geometry => Storage::Geometry,
            Wire::Collection => Storage::Collection,
            _ => Storage::Other,
        },
        forbid_lob_key: facts.forbid_lob_key,
        udt: facts.udt,
        default_timestamp: facts.default_timestamp,
        update_timestamp: facts.update_timestamp,
        scale: facts.scale,
        numeric_auto_increment: facts.numeric_auto_increment,
        skip_index_forbidden: facts.skip_index_forbidden,
        skip_sum_supported: facts.skip_sum_supported,
        collation_supported: facts.collation_supported,
        chunk_limits: facts.chunk_limits.into(),
    };
    let initial = InitialState { nullable: facts.nullable, auto_increment: facts.auto_increment, skip_sum: facts.skip_sum };
    column_attribute_result(column_attributes::bind(
        attributes, capabilities, initial, &mut ColumnAttributeWire { ctx },
    ))
}

fn apply_generated_column_attributes(
    attributes: &[Node],
    ctx: Pin<&mut ffi::ColumnAttributeAdapter>,
    create: bool,
) -> ffi::ColumnAttributeResult {
    column_attribute_result(crate::column_attributes::apply_generated(
        attributes, create, &mut ColumnAttributeWire { ctx },
    ))
}

fn column_attribute_result(
    result: Result<(), crate::column_attributes::Error<i32>>,
) -> ffi::ColumnAttributeResult {
    use crate::check_constraint::CheckError;
    use crate::column_attributes::Error;
    use ffi::ColumnAttributeStatus as Status;
    let mut output = ffi::ColumnAttributeResult {
        status: Status::InvalidSyntax,
        code: 0,
        chunk_status: ffi::StorageChunkStatus::Valid,
        check_name: Vec::new(),
    };
    output.status = match result {
        Ok(()) => Status::Valid,
        Err(Error::Service(code) | Error::Check(CheckError::NameService(code))) => {
            output.code = code;
            Status::Service
        }
        Err(Error::Check(CheckError::EmptyName)) => Status::EmptyCheckName,
        Err(Error::Check(CheckError::LongName)) => Status::LongCheckName,
        Err(Error::Check(CheckError::DuplicateName(name))) => {
            output.check_name = name.into_vec();
            Status::DuplicateCheckName
        }
        Err(Error::InvalidCheck) => {
            output.code = ERR_UNEXPECTED;
            Status::Service
        }
        Err(Error::WrongKey) => Status::WrongKey,
        Err(Error::JsonKey) => Status::JsonKey,
        Err(Error::SpatialKey) => Status::SpatialKey,
        Err(Error::InvalidDefault) => Status::InvalidDefault,
        Err(Error::LobDefault) => Status::LobDefault,
        Err(Error::InvalidSyntax) => Status::InvalidSyntax,
        Err(Error::ColumnSpec) => Status::ColumnSpec,
        Err(Error::OnUpdate) => Status::OnUpdate,
        Err(Error::InvalidSrid) => Status::InvalidSrid,
        Err(Error::Chunk(error)) => {
            output.chunk_status = storage_chunk_status(error);
            Status::Chunk
        }
        Err(Error::SkipIndex) => Status::SkipIndex,
        Err(Error::AmbiguousNullability) => Status::AmbiguousNullability,
        Err(Error::GeneratedPrimaryKey) => Status::GeneratedPrimaryKey,
        Err(Error::GeneratedCheckOnAlter) => Status::GeneratedCheckOnAlter,
    };
    output
}

struct DefaultLiteralWire<'a> {
    context: &'a ffi::DefaultLiteralContext,
    temporal_diagnostic: Option<(ffi::DefaultDiagnostic, Vec<u8>)>,
}

impl crate::column_default::LiteralServices for DefaultLiteralWire<'_> {
    fn temporal(
        &mut self, kind: crate::column_default::TemporalInput, text: &[u8],
    ) -> Result<crate::column_default::TemporalValue, i32> {
        use crate::column_default::{TemporalInput, TemporalValue};
        use ffi::{DefaultDiagnostic as Detail, DefaultLiteralKind as Input, DefaultTemporalKind as Output};
        let (kind, diagnostic) = match kind {
            TemporalInput::Date => (Input::Date, Detail::Date),
            TemporalInput::Time => (Input::Time, Detail::Time),
            TemporalInput::Timestamp => (Input::Timestamp, Detail::Timestamp),
        };
        let result = ffi::default_temporal(self.context, kind, text);
        if result.wrong_value {
            self.temporal_diagnostic = Some((diagnostic, text.to_vec()));
        }
        service_result(result.code)?;
        Ok(match result.kind {
            Output::Date => TemporalValue::Date(result.value as i32),
            Output::MySqlDate => TemporalValue::MySqlDate(result.value as i32),
            Output::Time => TemporalValue::Time(result.value, result.scale),
            Output::DateTime => TemporalValue::DateTime(result.value, result.scale),
            _ => unreachable!("default temporal result"),
        })
    }

    fn float(&mut self, text: &[u8]) -> Result<f64, i32> {
        let result = ffi::default_float(text);
        service_result(result.code)?;
        Ok(result.value)
    }

    fn date_unit(&mut self, name: &[u8], fallback: i64) -> i64 {
        ffi::default_date_unit(name, fallback)
    }
}

fn implicit_timestamp_default(facts: ffi::TimestampDefaultFacts) -> ffi::ImplicitTimestampDefault {
    use crate::column_default::{
        self, DeclaredTimestampDefault as Declared, ImplicitTimestampDefault as Effective,
        TimestampDefaultContext,
    };
    use ffi::ImplicitTimestampDefault as Wire;
    let declared_default = if !facts.has_default {
        Declared::Implicit
    } else if facts.default_is_null {
        Declared::Null
    } else {
        Declared::Value
    };
    match column_default::implicit_timestamp_default(TimestampDefaultContext {
        explicit_defaults: facts.explicit_defaults,
        generated: facts.generated,
        first: facts.first,
        declared_nullable: facts.declared_nullable,
        declared_default,
        on_update: facts.on_update,
        no_zero_date: facts.no_zero_date,
    }) {
        Effective::Keep => Wire::Keep,
        Effective::Required => Wire::Required,
        Effective::Nullable => Wire::Nullable,
        Effective::CurrentTimestamp => Wire::CurrentTimestamp,
        Effective::Zero => Wire::Zero,
        Effective::Null => Wire::Null,
        Effective::InvalidDefault => Wire::InvalidDefault,
    }
}

fn bind_default_value<'a>(node: &'a Node, context: &ffi::DefaultLiteralContext) -> ffi::BoundDefaultValue<'a> {
    use crate::column_default::{self, Diagnostic, Error, TemporalValue, Value};
    use ffi::{DefaultBindStatus as Status, DefaultDiagnostic as Detail, DefaultValueKind as Kind};
    let mut result = ffi::BoundDefaultValue {
        status: Status::Valid,
        code: 0,
        diagnostic: Detail::None,
        kind: Kind::Keep,
        integer: 0,
        unsigned_value: 0,
        float_value: 0.0,
        scale: 0,
        text: &[],
        owned_text: Vec::new(),
        expression_start: 0,
        expression_end: 0,
    };
    let mut services = DefaultLiteralWire { context, temporal_diagnostic: None };
    let bound = match column_default::bind(node, &mut services) {
        Ok(value) => value,
        Err(failure) => {
            result.status = match failure.error {
                Error::IllegalType => Status::IllegalType,
                Error::InvalidPoint => Status::InvalidPoint,
                Error::InvalidSign => Status::InvalidSign,
                Error::Unsupported => Status::Unsupported,
                Error::Service(code) => {
                    result.code = code;
                    Status::Service
                }
            };
            result.diagnostic = match failure.diagnostic {
                Some(Diagnostic::ColumnReference) => Detail::ColumnReference,
                Some(Diagnostic::Concatenation) => Detail::Concatenation,
                None => Detail::None,
            };
            if let Some((diagnostic, text)) = services.temporal_diagnostic {
                result.diagnostic = diagnostic;
                result.owned_text = text;
            }
            return result;
        }
    };
    if let Some(span) = bound.expression {
        result.kind = Kind::Expression;
        result.expression_start = span.start;
        result.expression_end = span.end;
        return result;
    }
    match bound.value {
        Value::Keep => {},
        Value::Signed(value) => {
            result.kind = Kind::Signed;
            result.integer = value;
        }
        Value::Unsigned(value) => {
            result.kind = Kind::Unsigned;
            result.unsigned_value = value;
        }
        Value::Boolean(value) => {
            result.kind = Kind::Boolean;
            result.integer = i64::from(value);
        }
        Value::Null => result.kind = Kind::Null,
        Value::Float(value) => {
            result.kind = Kind::Float;
            result.float_value = value;
        }
        Value::Text(value) => result.set_text(Kind::Text, value),
        Value::Binary(value) => result.set_text(Kind::Binary, value),
        Value::Decimal(value) => result.set_text(Kind::Decimal, value),
        Value::Temporal(value) => {
            let (kind, integer, scale) = match value {
                TemporalValue::Date(value) => (Kind::Date, i64::from(value), 0),
                TemporalValue::MySqlDate(value) => (Kind::MySqlDate, i64::from(value), 0),
                TemporalValue::Time(value, scale) => (Kind::Time, value, scale),
                TemporalValue::DateTime(value, scale) => (Kind::DateTime, value, scale),
            };
            result.kind = kind;
            result.integer = integer;
            result.scale = scale;
        }
        Value::CurrentTimestamp(scale, _) => {
            result.kind = Kind::CurrentTimestamp;
            result.scale = scale;
        }
        Value::Expression => unreachable!("default expression has source"),
    }
    result
}

impl<'a> ffi::BoundDefaultValue<'a> {
    fn set_text(&mut self, kind: ffi::DefaultValueKind, value: std::borrow::Cow<'a, [u8]>) {
        self.kind = kind;
        match value {
            std::borrow::Cow::Borrowed(value) => self.text = value,
            std::borrow::Cow::Owned(value) => self.owned_text = value,
        }
    }
}

fn bound_enum_set_member(member: std::borrow::Cow<'_, [u8]>) -> ffi::BoundEnumSetMember<'_> {
    match member {
        std::borrow::Cow::Borrowed(text) => ffi::BoundEnumSetMember { text, binary: Vec::new() },
        std::borrow::Cow::Owned(binary) => ffi::BoundEnumSetMember { text: &[], binary },
    }
}

fn bind_enum_set_members(node: &Node) -> Vec<ffi::BoundEnumSetMember<'_>> {
    node.enum_set_members().map(bound_enum_set_member).collect()
}

fn enum_set_display_length(is_set: bool, character_counts: &[i32], separator_length: i32) -> i32 {
    crate::enum_set_definition::display_length(is_set, character_counts.iter().copied(), separator_length)
}

fn validate_enum_set_members(
    members: &[ffi::EnumSetMemberFact<'_>],
    is_set: bool,
    separator_length: i32,
    collation: i32,
    strict: bool,
) -> ffi::EnumSetValidation {
    use crate::enum_set_definition::{self, Error, Kind, Member};
    use ffi::EnumSetStatus as Status;
    let members: Vec<_> = members.iter().map(|member| Member {
        bytes: member.bytes,
        character_count: member.character_count,
        contains_separator: member.contains_separator,
    }).collect();
    let kind = if is_set { Kind::Set } else { Kind::Enum };
    let validation = enum_set_definition::validate(kind, &members, separator_length, strict,
        |left, right| ffi::compare_enum_set_members(collation, left, right).cmp(&0));
    let (status, member, display_length) = match validation.result {
        Ok(length) => (Status::Valid, 0, length),
        Err(Error::MemberTooLong) => (Status::MemberTooLong, 0, 0),
        Err(Error::SetSeparator(index)) => (Status::SetSeparator, index, 0),
        Err(Error::Duplicate(index)) => (Status::Duplicate, index, 0),
        Err(Error::TooMany) => (Status::TooMany, 0, 0),
    };
    ffi::EnumSetValidation { status, member, warnings: validation.warnings, display_length }
}

fn bind_column_type(node: &Node, options: ffi::ColumnTypeOptions) -> ffi::BoundColumnType<'_> {
    use crate::column_definition::ColumnType;
    match ColumnType::bind(node, options.into()) {
        Ok(Some(ty)) => ffi::BoundColumnType::from_type(ty),
        Ok(None) => ffi::BoundColumnType::other(),
        Err(error) => ffi::BoundColumnType::error(error),
    }
}

fn bind_column_declaration<'a>(
    node: &'a Node,
    database: &[u8],
    table: &[u8],
    options: ffi::ColumnTypeOptions,
    context: ffi::ColumnDeclarationContext,
) -> ffi::BoundColumnDeclaration<'a> {
    use crate::column_definition::{
        bind_generated_column, bind_visibility, ColumnDeclaration, ColumnDeclarationError, ColumnNullability,
        ColumnVisibility,
    };
    let mut result = ffi::BoundColumnDeclaration {
        name: column_name_result(Ok(&[])),
        nullability: ffi::ColumnNullability::Pending,
        ty: ffi::BoundColumnType::other(),
        has_collation_override: false,
        collation_override: &[],
        collection_descriptor: Vec::new(),
        enum_set_members: Vec::new(),
        generation: ffi::BoundColumnGeneration {
            present: false,
            expression_start: 0,
            expression_end: 0,
            stored: false,
            pad_char: false,
        },
        visibility: ffi::ColumnVisibility::Implicit,
        attributes: &[],
    };
    match ColumnDeclaration::bind(node, database, table, options.into()) {
        Ok(bound) => {
            let definition = node.as_column_definition().expect("bound column definition");
            result.visibility = match bind_visibility(definition.attributes, context.disallow_invisible) {
                ColumnVisibility::Implicit => ffi::ColumnVisibility::Implicit,
                ColumnVisibility::Visible => ffi::ColumnVisibility::Visible,
                ColumnVisibility::Invisible => ffi::ColumnVisibility::Invisible,
                ColumnVisibility::Forbidden => ffi::ColumnVisibility::Forbidden,
            };
            if let Some(generated) = bind_generated_column(node, &definition, context.pad_char) {
                result.generation = ffi::BoundColumnGeneration {
                    present: true,
                    expression_start: generated.expression.start,
                    expression_end: generated.expression.end,
                    stored: generated.stored,
                    pad_char: generated.pad_char,
                };
            }
            if result.generation.present || bound.nullability.is_none() {
                result.attributes = definition.attributes;
            }
            result.name = column_name_result(Ok(bound.name));
            result.nullability = match bound.nullability {
                Some(ColumnNullability::Implicit) => ffi::ColumnNullability::Implicit,
                Some(ColumnNullability::Nullable) => ffi::ColumnNullability::Nullable,
                Some(ColumnNullability::Required) => ffi::ColumnNullability::Required,
                None => ffi::ColumnNullability::Pending,
            };
            result.has_collation_override = bound.collation_override.is_some();
            result.collation_override = bound.collation_override.unwrap_or_default();
            result.enum_set_members = bound.enum_set_members.into_iter().map(bound_enum_set_member).collect();
            result.collection_descriptor = bound.collection_descriptor.map_or_else(Vec::new, String::into_bytes);
            result.ty = bound.ty.map_or_else(ffi::BoundColumnType::other, ffi::BoundColumnType::from_type);
        }
        Err(ColumnDeclarationError::Name(error)) => {
            result.name = column_name_result(Err(error));
        }
        Err(ColumnDeclarationError::ConflictingNullability(name)) => {
            result.name = column_name_result(Ok(name));
            result.nullability = ffi::ColumnNullability::Conflicting;
        }
        Err(ColumnDeclarationError::Type(name, error)) => {
            result.name = column_name_result(Ok(name));
            result.ty = ffi::BoundColumnType::error(error);
        }
    }
    result
}

fn bind_table_creation(
    statement: &Node,
    compiler: Pin<&mut ffi::CreateTableCompileAdapter>,
    compressors: &[ffi::TableCompressorName<'_>],
) -> Box<TableCreationBinding> {
    Box::new(TableCreationBinding(TableCreation::bind(
        statement,
        &mut TableDefinitionWire(compiler),
        compressors.iter().map(|name| name.text),
    )))
}

fn creation_column_status(
    error: crate::table_creation::ColumnNameError,
) -> ffi::CreationColumnNameStatus {
    use crate::table_creation::ColumnNameError as Error;
    use ffi::CreationColumnNameStatus as Status;
    match error {
        Error::TooMany => Status::TooMany,
        Error::Invalid => Status::Invalid,
        Error::InvalidByte => Status::InvalidByte,
        Error::TooLong => Status::TooLong,
        Error::Duplicate => Status::Duplicate,
    }
}

fn validate_creation_projection_names(
    names: &[ffi::CreationProjectionName<'_>],
    max_length: usize,
) -> ffi::CreationProjectionNameCheck {
    use crate::table_creation::{validate_column_names, ColumnNames};
    let (index, status) = match validate_column_names(
        names.iter().map(|name| name.text),
        ColumnNames::Projection,
        max_length,
        creation_column_collation(),
    ) {
        Ok(()) => (0, ffi::CreationColumnNameStatus::Valid),
        Err((index, error)) => (index, creation_column_status(error)),
    };
    ffi::CreationProjectionNameCheck { status, index }
}

#[path = "table_projection.rs"]
mod table_projection;

fn apply_creation_projections(
    writer: Pin<&mut ffi::CreateTableProjectionWriter>,
    count: usize,
) -> i32 {
    table_projection::apply(writer, count).err().unwrap_or(0)
}

impl From<crate::partition_keys::IndexPartitionDiagnostic> for ffi::IndexPartitionStatus {
    fn from(diagnostic: crate::partition_keys::IndexPartitionDiagnostic) -> Self {
        use crate::partition_keys::IndexPartitionDiagnostic::*;
        match diagnostic {
            LocalIndex => Self::LocalIndex,
            NonGlobalSchema => Self::NonGlobalSchema,
            Subpartitions => Self::Subpartitions,
            InvalidStorage => Self::InvalidStorage,
            RangePrefix => Self::RangePrefix,
            RangeGenerated => Self::RangeGenerated,
            MissingIndexColumn => Self::MissingIndexColumn,
        }
    }
}

fn check_index_partition_scope(global: bool, global_schema: bool) -> ffi::IndexPartitionStatus {
    crate::partition_keys::validate_index_partition_scope(global, global_schema)
        .map_or_else(Into::into, |()| ffi::IndexPartitionStatus::Allowed)
}

fn check_index_partition_coverage(
    reader: &ffi::IndexPartitionKeyReader, facts: ffi::IndexPartitionFacts,
) -> ffi::IndexPartitionResult {
    use crate::partition_keys::{self, IndexPartitionColumn, IndexPartitionError, Level};
    let facts = partition_keys::IndexPartitionFacts {
        has_subpartitions: facts.has_subpartitions,
        supported_storage: facts.supported_storage,
        partitioned: facts.partitioned,
        partition_keys: facts.partition_keys,
        subpartition_keys: facts.subpartition_keys,
        range_partition: facts.range_partition,
        range_subpartition: facts.range_subpartition,
    };
    let result = partition_keys::validate_index_partition_coverage(
        facts,
        |level, slot| {
            let column = ffi::read_index_partition_column(reader, matches!(level, Level::Subpartition), slot);
            service_result(column.code)?;
            Ok(IndexPartitionColumn { id: column.id, position: column.position, generated: column.generated })
        },
        |column_id| {
            let dependency = ffi::read_first_index_partition_dependency(reader, column_id);
            service_result(dependency.code)?;
            Ok(dependency.has_dependency)
        },
    );
    use ffi::IndexPartitionStatus as Status;
    match result {
        Ok(()) => ffi::IndexPartitionResult { code: 0, status: Status::Allowed },
        Err(IndexPartitionError::Read(code)) => ffi::IndexPartitionResult { code, status: Status::Allowed },
        Err(IndexPartitionError::Diagnostic(status)) => ffi::IndexPartitionResult { code: 0, status: status.into() },
    }
}

struct SchemaColumnCatalog<'a>(&'a ffi::SchemaColumnReader);

impl crate::schema_columns::Reader for SchemaColumnCatalog<'_> {
    type Error = i32;

    fn column(&self, slot: usize) -> Option<crate::schema_columns::Column> {
        use crate::schema_columns::{Column, ColumnType};
        let fact = ffi::read_schema_column(self.0, slot);
        fact.present.then_some(Column {
            id: fact.id,
            rowkey_position: fact.rowkey_position,
            rowkey: fact.rowkey,
            indexed: fact.indexed,
            user_index_key: fact.user_index_key,
            partition_key: fact.partition_key,
            subpartition_key: fact.subpartition_key,
            hidden: fact.hidden,
            shadow: fact.shadow,
            stored: fact.stored,
            fulltext: fact.fulltext,
            declared_length: fact.declared_length,
            column_type: match fact.column_type {
                ffi::SchemaColumnType::Varchar => ColumnType::Varchar,
                ffi::SchemaColumnType::Lob => ColumnType::Lob { maximum: fact.lob_limit },
                _ => ColumnType::Other,
            },
        })
    }

    fn varchar_bytes(&self, slot: usize) -> Result<i64, i32> {
        let length = ffi::measure_schema_varchar(self.0, slot);
        service_result(length.code).map(|()| length.bytes)
    }

    fn warn_column_id(&self, slot: usize) {
        ffi::warn_schema_column_id(self.0, slot);
    }
}

fn validate_schema_columns(
    reader: &ffi::SchemaColumnReader,
    layout: &ffi::SchemaColumnLayout,
    count: usize,
    count_varchar_bytes: bool,
) -> ffi::SchemaColumnResult {
    use crate::schema_columns::{self, ColumnCounts, Error, Invalid, Layout};
    use ffi::SchemaColumnStatus as Status;

    let layout = Layout {
        base_valid: layout.base_valid,
        view: layout.view,
        virtual_table: layout.virtual_table,
        internal_width_limits: layout.internal_width_limits,
        index_table: layout.index_table,
        virtual_columns_unstored: layout.virtual_columns_unstored,
        storage_index: layout.storage_index,
        column_array_present: layout.column_array_present,
        counts: ColumnCounts {
            rowkey: layout.counts.rowkey, index: layout.counts.index,
            partition: layout.counts.partition, subpartition: layout.counts.subpartition,
        },
        max_index_columns: layout.max_index_columns,
        max_partition_columns: layout.max_partition_columns,
        max_used_column_id: layout.max_used_column_id,
        max_temporary_column_id: layout.max_temporary_column_id,
        varchar_limit: layout.varchar_limit,
        fulltext_word_bytes: layout.fulltext_word_bytes,
        lob_inrow_bytes: layout.lob_inrow_bytes,
        user_row_bytes: layout.user_row_bytes,
        user_rowkey_bytes: layout.user_rowkey_bytes,
        internal_rowkey_bytes: layout.internal_rowkey_bytes,
    };
    match schema_columns::validate(&SchemaColumnCatalog(reader), &layout, count, count_varchar_bytes) {
        Ok(()) => ffi::SchemaColumnResult { code: 0, status: Status::Allowed, slot: 0, amount: 0, limit: 0 },
        Err(Error::Read(code)) => ffi::SchemaColumnResult { code, status: Status::Allowed, slot: 0, amount: 0, limit: 0 },
        Err(Error::Invalid { slot, reason }) => {
            let (status, amount, limit) = match reason {
                Invalid::BaseSchema => (Status::BaseSchema, 0, 0),
                Invalid::RowkeyCount => (Status::RowkeyCount, 0, 0),
                Invalid::NoPrimaryKey => (Status::NoPrimaryKey, 0, 0),
                Invalid::IndexCount => (Status::IndexCount, 0, 0),
                Invalid::PartitionCount => (Status::PartitionCount, 0, 0),
                Invalid::MissingColumnArray => (Status::MissingColumnArray, 0, 0),
                Invalid::MissingColumn => (Status::MissingColumn, 0, 0),
                Invalid::ColumnId => (Status::ColumnId, 0, 0),
                Invalid::VarcharLength => (Status::VarcharLength, 0, 0),
                Invalid::LobLength { maximum } => (Status::LobLength, 0, maximum),
                Invalid::RowWidth { bytes, limit } => (Status::RowWidth, bytes, limit),
                Invalid::RowkeyWidth { bytes, limit } => (Status::RowkeyWidth, bytes, limit),
                Invalid::RowkeyMismatch { actual } => (Status::RowkeyMismatch, actual, 0),
                Invalid::IndexMismatch { actual } => (Status::IndexMismatch, actual, 0),
                Invalid::PartitionMismatch { actual } => (Status::PartitionMismatch, actual, 0),
            };
            ffi::SchemaColumnResult { code: 0, status, slot, amount, limit }
        }
    }
}

struct ColumnTypeMetadata<'a>(&'a ffi::ColumnTypeReader);

impl crate::column_storage_type::CompareMetadata for ColumnTypeMetadata<'_> {
    type Error = i32;

    fn same_member(&self, position: usize) -> bool {
        ffi::compare_column_member(self.0, position)
    }

    fn same_collection(&self) -> Result<bool, i32> {
        let result = ffi::compare_collection_type(self.0);
        service_result(result.code).map(|()| result.same)
    }
}

fn column_storage_type(fact: &ffi::ColumnStorageType) -> crate::column_storage_type::Column {
    use crate::column_storage_type::{Column, Metadata};
    use ffi::ColumnStorageMetadata as Storage;

    Column {
        physical_type: fact.physical_type,
        charset: fact.charset,
        collation: fact.collation,
        length: fact.length,
        length_semantics: fact.length_semantics,
        precision: fact.precision,
        scale: fact.scale,
        members: fact.members,
        metadata: match fact.metadata {
            Storage::EnumSet => Metadata::EnumSet,
            Storage::Collection => Metadata::Collection,
            Storage::String => Metadata::String,
            _ => Metadata::Scalar { ignores_precision: fact.ignores_precision },
        },
    }
}

fn classify_column_rewrite(reader: &ffi::ColumnTypeReader, offline: bool, select: bool) -> ffi::ColumnRewriteResult {
    use crate::alter_column_rewrite::{Change, Failure, Kind, NumberRange, Reason, Storage};
    use crate::column_storage_type::EncodingChange;
    use ffi::{ColumnRewriteKind as Wire, ColumnRewriteStatus as Status};

    let facts = ffi::read_column_rewrite_change(reader);
    let storage = |fact: &ffi::ColumnRewriteStorage| Storage {
        column: column_storage_type(&fact.column),
        kind: match fact.kind {
            Wire::Number => Kind::Number,
            Wire::DecimalInt => Kind::DecimalInt,
            Wire::DateOrYear => Kind::DateOrYear,
            Wire::EnumSet => Kind::EnumSet,
            Wire::Bit => Kind::Bit,
            Wire::Character => Kind::Character,
            Wire::TimestampOrDatetime => Kind::TimestampOrDatetime,
            Wire::Integer => Kind::Integer,
            Wire::Json => Kind::Json,
            Wire::Collection => Kind::Collection,
            _ => Kind::Other,
        },
        string: fact.string,
        temporal_family: fact.temporal_family,
        string_lob: fact.string_lob,
        lob_storage: fact.lob_storage,
        tiny_text: fact.tiny_text,
        number: (!fact.default_number).then_some(NumberRange {
            whole_digits: fact.whole_digits,
            scale: fact.number_scale,
        }),
        decimal_width: fact.decimal_width,
    };
    let change = Change {
        source: storage(&facts.source),
        destination: storage(&facts.destination),
        max_number_precision: facts.max_number_precision,
        integer_widening: facts.integer_widening,
        string_widening: facts.string_widening,
    };
    let compare = ColumnTypeMetadata(reader);
    let result = if select { change.select_mode(&compare, offline) } else { change.classify(&compare, offline) };
    let (offline, status, code) = match result {
        Ok(offline) => (offline, Status::None, 0),
        Err(Failure { offline, reason }) => {
            let (status, code) = match reason {
                Reason::Encoding(EncodingChange::Charset) => (Status::Charset, 0),
                Reason::Encoding(EncodingChange::Collation) => (Status::Collation, 0),
                Reason::NonString => (Status::NonString, 0),
                Reason::Metadata(code) => (Status::None, code),
            };
            (offline, status, code)
        }
    };
    ffi::ColumnRewriteResult { code, offline, status }
}

fn select_alter_column_rewrite(reader: &ffi::ColumnTypeReader, offline: bool) -> ffi::ColumnRewriteResult {
    classify_column_rewrite(reader, offline, true)
}

fn check_same_column_storage_type(
    reader: &ffi::ColumnTypeReader,
    old: &ffi::ColumnStorageType,
    new: &ffi::ColumnStorageType,
) -> ffi::ColumnTypeComparison {
    let old = column_storage_type(old);
    let new = column_storage_type(new);
    let (code, same) = match crate::column_storage_type::exactly_same(&old, &new, &ColumnTypeMetadata(reader)) {
        Ok(same) => (0, same),
        Err(code) => (code, false),
    };
    ffi::ColumnTypeComparison { code, same }
}

struct ColumnOrderCatalog<'a>(Pin<&'a mut ffi::ColumnOrderReader>);

impl crate::alter_column_route::ColumnOrder for ColumnOrderCatalog<'_> {
    type Error = i32;

    fn next_column(&mut self) -> Result<Option<crate::alter_column_route::Column>, i32> {
        let result = ffi::read_next_column_position(self.0.as_mut());
        service_result(result.code)?;
        Ok((!result.end).then_some(crate::alter_column_route::Column {
            hidden: result.hidden,
            source: result.source,
            before: result.before,
            after: result.after,
        }))
    }

    fn after_is_tail(&self) -> bool {
        ffi::column_order_after_is_tail(&self.0)
    }
}

fn route_placement(placement: &ffi::ColumnRoutePlacement) -> crate::alter_column_route::Placement {
    use crate::alter_column_route::{Operation, Placement};
    use ffi::ColumnRouteOperation as Wire;

    Placement {
        operation: match placement.operation {
            Wire::Add => Operation::Add,
            Wire::Move => Operation::Move,
            _ => Operation::Other,
        },
        first: placement.first,
        before: placement.before,
        after: placement.after,
        before_is_source: placement.before_is_source,
        after_is_source: placement.after_is_source,
    }
}

fn check_alter_column_order(
    reader: Pin<&mut ffi::ColumnOrderReader>,
    placement: &ffi::ColumnRoutePlacement,
    mut changed: bool,
) -> ffi::ColumnRouteBool {
    use crate::alter_column_route::{self, Error};

    let code = match alter_column_route::changes_order(
        &mut ColumnOrderCatalog(reader), &route_placement(placement), &mut changed,
    ) {
        Ok(()) => 0,
        Err(Error::Catalog(code)) => code,
        Err(_) => ERR_UNEXPECTED,
    };
    ffi::ColumnRouteBool { code, value: changed }
}

struct AlterRouteCatalog<'a> {
    reader: Pin<&'a mut ffi::AlterColumnRouteReader>,
    placement: crate::alter_column_route::Placement,
}

impl crate::alter_column_route::Catalog for AlterRouteCatalog<'_> {
    type Error = i32;

    fn changes_order(&mut self) -> Result<bool, crate::alter_column_route::Error<i32>> {
        let reader = ffi::alter_route_order_reader(self.reader.as_mut());
        let mut changed = false;
        crate::alter_column_route::changes_order(&mut ColumnOrderCatalog(reader), &self.placement, &mut changed)?;
        Ok(changed)
    }

    fn schema_rewrites(&mut self) -> Result<bool, i32> {
        let result = ffi::read_alter_route_schema_rewrite(self.reader.as_mut());
        service_result(result.code).map(|()| result.value)
    }

    fn has_vector_index(&self) -> Result<bool, i32> {
        let result = ffi::read_alter_route_has_vector(&self.reader);
        service_result(result.code).map(|()| result.value)
    }

    fn vector_indexes(&mut self) -> Result<usize, i32> {
        let result = ffi::read_alter_route_index_count(self.reader.as_mut());
        service_result(result.code).map(|()| result.count)
    }

    fn load_vector_index(&mut self, slot: usize) -> Result<bool, i32> {
        let result = ffi::load_alter_route_vector_index(self.reader.as_mut(), slot);
        service_result(result.code).map(|()| result.value)
    }

    fn vector_extra_size(&self) -> Result<i64, i32> {
        let result = ffi::read_alter_route_vector_size(&self.reader);
        service_result(result.code).map(|()| result.bytes)
    }
}

fn select_alter_column_route(
    reader: Pin<&mut ffi::AlterColumnRouteReader>,
    placement: &ffi::ColumnRoutePlacement,
    facts: &ffi::ColumnRouteFacts,
    mut offline: bool,
) -> ffi::ColumnRouteResult {
    use crate::alter_column_route::{self, Error, Route};

    let route = Route {
        heap: facts.heap,
        heap_primary_key_column: facts.heap_primary_key_column,
        declare_primary_key: facts.declare_primary_key,
        has_no_primary_key: facts.has_no_primary_key,
        nullable: facts.nullable,
        rowkey: facts.rowkey,
        old_length: facts.old_length,
        new_length: facts.new_length,
    };
    let mut catalog = AlterRouteCatalog { reader, placement: route_placement(placement) };
    let (code, heap_primary_key_error) = match alter_column_route::select(&mut catalog, &route, &mut offline) {
        Ok(()) => (0, false),
        Err(Error::Catalog(code)) => (code, false),
        Err(Error::InvalidPlacement) => (ERR_UNEXPECTED, false),
        Err(Error::HeapPrimaryKey) => (0, true),
    };
    ffi::ColumnRouteResult { code, offline, heap_primary_key_error }
}

fn column_task_operation(operation: ffi::ColumnTaskOperation) -> crate::alter_column_tasks::Operation {
    use crate::alter_column_tasks::Operation;
    use ffi::ColumnTaskOperation as Wire;

    match operation {
        Wire::Add => Operation::Add,
        Wire::Drop => Operation::Drop,
        Wire::Change => Operation::Change,
        Wire::Modify => Operation::Modify,
        Wire::Alter => Operation::Alter,
        _ => Operation::Unknown,
    }
}

struct AddColumnTaskCatalog<'a> {
    reader: Pin<&'a mut ffi::AddColumnTaskReader>,
    placement: crate::alter_column_route::Placement,
}

impl crate::alter_column_tasks::AddCatalog for AddColumnTaskCatalog<'_> {
    type Error = i32;

    fn peer(&self, slot: usize) -> Result<crate::alter_column_tasks::AddPeer, i32> {
        let peer = ffi::read_add_column_task_peer(&self.reader, slot);
        service_result(peer.code)?;
        Ok(crate::alter_column_tasks::AddPeer {
            operation: column_task_operation(peer.operation),
            same_name: peer.same_name,
        })
    }

    fn changes_order(&mut self) -> Result<bool, i32> {
        use crate::alter_column_route::{self, Error};

        let mut changed = false;
        let reader = ffi::add_column_task_order(self.reader.as_mut());
        match alter_column_route::changes_order(&mut ColumnOrderCatalog(reader), &self.placement, &mut changed) {
            Ok(()) => Ok(changed),
            Err(Error::Catalog(code)) => Err(code),
            Err(_) => Err(ERR_UNEXPECTED),
        }
    }
}

fn classify_add_column_task(
    reader: Pin<&mut ffi::AddColumnTaskReader>,
    facts: &ffi::ColumnTaskAddFacts,
    placement: &ffi::ColumnRoutePlacement,
) -> ffi::ColumnTaskAddResult {
    use crate::alter_column_tasks::{self, AddColumn, AddTask};
    use ffi::ColumnTaskAddKind as Wire;

    let column = AddColumn {
        instant: facts.instant,
        autoincrement: facts.autoincrement,
        primary_key: facts.primary_key,
        not_null_constraint: facts.not_null_constraint,
        stored_generated: facts.stored_generated,
        exists: facts.exists,
        action_count: facts.action_count,
    };
    let mut catalog = AddColumnTaskCatalog { reader, placement: route_placement(placement) };
    let kind = match alter_column_tasks::classify_add(&mut catalog, &column) {
        Ok(AddTask::Online) => Wire::Online,
        Ok(AddTask::Instant) => Wire::Instant,
        Ok(AddTask::Offline) => Wire::Offline,
        Ok(AddTask::Redefinition) => Wire::Redefinition,
        Err(code) => return ffi::ColumnTaskAddResult { code, kind: Wire::Online },
    };
    ffi::ColumnTaskAddResult { code: 0, kind }
}

struct ColumnTaskPreflight<'a>(&'a ffi::ColumnTaskPreflightReader);

impl crate::alter_column_tasks::PreflightCatalog for ColumnTaskPreflight<'_> {
    type Error = i32;

    fn action(&self, slot: usize) -> Result<crate::alter_column_tasks::Operation, i32> {
        let action = ffi::read_column_task_action(self.0, slot);
        service_result(action.code).map(|()| column_task_operation(action.operation))
    }

    fn add_task(&self, slot: usize) -> Result<crate::alter_column_tasks::AddTask, i32> {
        let add = ffi::read_column_task_add(self.0, slot);
        service_result(add.code).map(|()| column_task_add_kind(add.kind))
    }

    fn dropped_column(&self, slot: usize) -> Option<bool> {
        let column = ffi::read_column_task_drop(self.0, slot);
        column.exists.then_some(column.autoincrement)
    }

    fn drop_instant_enabled(&self) -> bool {
        ffi::read_column_task_drop_instant()
    }
}

fn preflight_column_tasks(
    reader: &ffi::ColumnTaskPreflightReader,
    count: usize,
) -> ffi::ColumnTaskPreflightResult {
    use crate::alter_column_tasks::{self, PreflightError};

    let catalog = ColumnTaskPreflight(reader);
    let mut result = ffi::ColumnTaskPreflightResult {
        code: 0, task: ffi::ColumnTaskKind::Empty, force_inplace: false,
        invalid_operation: false, missing_drop: false, slot: 0,
    };
    let status = alter_column_tasks::preflight_add(&catalog, count).and_then(|task| {
        result.task = column_task_kind(task);
        alter_column_tasks::preflight_drop(&catalog, count, &mut result.force_inplace)
    });
    match status {
        Ok(()) => {}
        Err(PreflightError::Catalog(code)) => result.code = code,
        Err(PreflightError::UnknownOperation) => result.invalid_operation = true,
        Err(PreflightError::MissingDrop(slot)) => {
            result.missing_drop = true;
            result.slot = slot;
        }
    }
    result
}

fn column_task_add_kind(kind: ffi::ColumnTaskAddKind) -> crate::alter_column_tasks::AddTask {
    use crate::alter_column_tasks::AddTask;
    use ffi::ColumnTaskAddKind as Wire;

    match kind {
        Wire::Online => AddTask::Online,
        Wire::Instant => AddTask::Instant,
        Wire::Offline => AddTask::Offline,
        _ => AddTask::Redefinition,
    }
}

fn column_task_kind(kind: crate::alter_column_tasks::Task) -> ffi::ColumnTaskKind {
    use crate::alter_column_tasks::Task;
    use ffi::ColumnTaskKind as Wire;

    match kind {
        Task::Empty => Wire::Empty,
        Task::Normal => Wire::Normal,
        Task::AddOnline => Wire::AddOnline,
        Task::AddInstant => Wire::AddInstant,
        Task::CompoundInstant => Wire::CompoundInstant,
        Task::AddOffline => Wire::AddOffline,
        Task::Drop => Wire::Drop,
        Task::ColumnRedefinition => Wire::ColumnRedefinition,
        Task::TableRedefinition => Wire::TableRedefinition,
        Task::Modify => Wire::Modify,
        Task::ModifyAutoincrement => Wire::ModifyAutoincrement,
        Task::AlterPartition => Wire::AlterPartition,
        Task::Other => Wire::Other,
    }
}

fn native_column_task_kind(kind: ffi::ColumnTaskKind) -> crate::alter_column_tasks::Task {
    use crate::alter_column_tasks::Task;
    use ffi::ColumnTaskKind as Wire;

    match kind {
        Wire::Empty => Task::Empty,
        Wire::Normal => Task::Normal,
        Wire::AddOnline => Task::AddOnline,
        Wire::AddInstant => Task::AddInstant,
        Wire::CompoundInstant => Task::CompoundInstant,
        Wire::AddOffline => Task::AddOffline,
        Wire::Drop => Task::Drop,
        Wire::ColumnRedefinition => Task::ColumnRedefinition,
        Wire::TableRedefinition => Task::TableRedefinition,
        Wire::Modify => Task::Modify,
        Wire::ModifyAutoincrement => Task::ModifyAutoincrement,
        Wire::AlterPartition => Task::AlterPartition,
        _ => Task::Other,
    }
}

fn column_task_state(state: &ffi::ColumnTaskState) -> crate::alter_column_tasks::State {
    crate::alter_column_tasks::State {
        task: native_column_task_kind(state.task),
        retry_at_executor: state.retry_at_executor,
        lob_drops: state.lob_drops,
    }
}

fn column_task_update(
    state: crate::alter_column_tasks::State,
    error: Result<(), crate::alter_column_tasks::Error>,
) -> ffi::ColumnTaskUpdate {
    use crate::alter_column_tasks::Error;
    use ffi::ColumnTaskError as Wire;

    ffi::ColumnTaskUpdate {
        state: ffi::ColumnTaskState {
            task: column_task_kind(state.task),
            retry_at_executor: state.retry_at_executor,
            lob_drops: state.lob_drops,
        },
        error: match error {
            Ok(()) => Wire::None,
            Err(Error::MissingDrop) => Wire::MissingDrop,
            Err(Error::DropHeapPrimaryKey) => Wire::DropHeapPrimaryKey,
            Err(Error::MissingRowkey) => Wire::MissingRowkey,
            Err(Error::MultiplePrimaryKeys) => Wire::MultiplePrimaryKeys,
            Err(Error::GeneratedAutoincrement) => Wire::GeneratedAutoincrement,
            Err(Error::HeapAutoincrement) => Wire::HeapAutoincrement,
            Err(Error::MultipleAutoincrements) => Wire::MultipleAutoincrements,
        },
    }
}

fn merge_column_task_add(state: &ffi::ColumnTaskState, add: ffi::ColumnTaskAddKind) -> ffi::ColumnTaskUpdate {
    let mut state = column_task_state(state);
    state.add(column_task_add_kind(add));
    column_task_update(state, Ok(()))
}

fn merge_column_task_drop(state: &ffi::ColumnTaskState, facts: &ffi::ColumnTaskDropFacts) -> ffi::ColumnTaskUpdate {
    let mut state = column_task_state(state);
    let result = state.drop(crate::alter_column_tasks::DropColumn {
        exists: facts.exists, heap_primary_key: facts.heap_primary_key, lob: facts.lob,
    });
    column_task_update(state, result)
}

fn merge_column_task_modify(
    state: &ffi::ColumnTaskState,
    operation: ffi::ColumnTaskOperation,
    facts: &ffi::ColumnTaskModifyFacts,
) -> ffi::ColumnTaskUpdate {
    let mut state = column_task_state(state);
    let result = state.modify(column_task_operation(operation), crate::alter_column_tasks::ModifyColumn {
        offline: facts.offline,
        primary_key: facts.primary_key,
        has_rowkey: facts.has_rowkey,
        has_primary_key: facts.has_primary_key,
        add_autoincrement: facts.add_autoincrement,
        generated: facts.generated,
        has_autoincrement: facts.has_autoincrement,
        heap_primary_key: facts.heap_primary_key,
        old_nullable: facts.old_nullable,
    });
    column_task_update(state, result)
}

fn merge_column_task_metadata(state: &ffi::ColumnTaskState) -> ffi::ColumnTaskUpdate {
    let mut state = column_task_state(state);
    state.metadata_only(crate::alter_column_tasks::Operation::Alter);
    column_task_update(state, Ok(()))
}

fn column_route_bool(result: ffi::ColumnRouteBool) -> Result<bool, i32> {
    service_result(result.code).map(|()| result.value)
}

struct AlterTaskCatalog<'a>(Pin<&'a mut ffi::AlterTableTaskReader>);

impl crate::alter_table_tasks::Catalog for AlterTaskCatalog<'_> {
    type Error = i32;

    fn has_lob(&self) -> Result<bool, i32> {
        column_route_bool(ffi::read_alter_task_has_lob(&self.0))
    }

    fn drop_instant_enabled(&self) -> bool {
        ffi::read_column_task_drop_instant()
    }

    fn foreign_keys(&self, task: crate::alter_table_tasks::Task) -> Result<(), i32> {
        let code = ffi::check_alter_task_foreign_keys(&self.0, alter_table_task_kind(task));
        service_result(code)
    }

    fn has_unused_columns(&self) -> Result<bool, i32> {
        column_route_bool(ffi::read_alter_task_unused_columns(&self.0))
    }

    fn building_index(&mut self) -> Result<bool, i32> {
        column_route_bool(ffi::read_alter_task_building_index(self.0.as_mut()))
    }

    fn drops_multivalue_companion(&self, slot: usize) -> Result<bool, i32> {
        column_route_bool(ffi::read_alter_task_companion_drop(&self.0, slot))
    }

    fn has_sparse_index(&mut self) -> Result<bool, i32> {
        column_route_bool(ffi::read_alter_task_sparse_index(self.0.as_mut()))
    }

    fn changes_domain_index(&self) -> Result<bool, i32> {
        column_route_bool(ffi::read_alter_task_domain_index_change(&self.0))
    }

    fn adding_constraint(&self) -> Result<bool, i32> {
        column_route_bool(ffi::read_alter_task_adding_constraint(&self.0))
    }

    fn drop_and_add_index_enabled(&self) -> bool {
        ffi::read_alter_task_drop_and_add_index_enabled()
    }
}

fn alter_task_constraints(reader: &ffi::ConstraintTaskReader) -> crate::alter_category_tasks::Constraints {
    use crate::alter_category_tasks::{ConstraintAction, Constraints};
    use ffi::AlterTaskConstraintAction as Wire;
    let facts = ffi::read_alter_task_constraints(reader);
    Constraints {
        action: match facts.action {
            Wire::Add => ConstraintAction::Add,
            Wire::ChangeState => ConstraintAction::ChangeState,
            Wire::Drop => ConstraintAction::Drop,
            _ => ConstraintAction::Unknown,
        },
        only_columns: facts.only_columns,
        count: facts.count,
        columns: facts.columns,
    }
}

fn alter_task_constraint(reader: &ffi::ConstraintTaskReader, slot: usize) -> Option<crate::alter_category_tasks::Constraint> {
    use crate::alter_category_tasks::Constraint;
    let fact = ffi::read_alter_task_constraint(reader, slot);
    fact.available.then_some({
        if fact.not_null {
            Constraint::NotNull {
                count: fact.count,
                column: fact.has_existing_column.then_some(fact.column),
                validate: fact.validate,
            }
        } else {
            Constraint::Other
        }
    })
}

fn plan_alter_not_null_validation(reader: &ffi::ConstraintTaskReader) -> ffi::NotNullValidationPlan {
    use crate::alter_category_tasks::{self, NotNullValidation, ValidationError};
    use ffi::NotNullValidationError as Wire;
    let mut plan = NotNullValidation::default();
    let error = match alter_category_tasks::not_null_validation(&alter_task_constraints(reader),
            |slot| alter_task_constraint(reader, slot), &mut plan) {
        Ok(()) => Wire::None,
        Err(ValidationError::InvalidSchema) => Wire::InvalidSchema,
        Err(ValidationError::MixedActions) => Wire::MixedActions,
    };
    ffi::NotNullValidationPlan {
        on_new_columns: plan.on_new_columns,
        on_existing_columns: plan.on_existing_columns,
        error,
    }
}

struct NotNullDeferralWire<'a>(Pin<&'a mut ffi::AlterNotNullDeferral>);

impl crate::alter_category_tasks::NotNullDeferral for NotNullDeferralWire<'_> {
    fn prepare_inplace(&mut self) -> Option<u64> {
        let column = ffi::prepare_inplace_not_null_deferral(self.0.as_mut());
        column.exists.then_some(column.id)
    }

    fn constraint_count(&self) -> usize {
        ffi::count_deferred_constraints(&self.0)
    }

    fn constraint_column(&self, slot: usize) -> Option<u64> {
        let column = ffi::read_deferred_constraint_column(&self.0, slot);
        column.exists.then_some(column.id)
    }

    fn column_count(&self) -> usize {
        ffi::count_deferral_columns(&self.0)
    }

    fn column_id(&self, slot: usize) -> Option<u64> {
        let column = ffi::read_deferral_column(&self.0, slot);
        column.exists.then_some(column.id)
    }

    fn clear_validation(&mut self, slot: usize) {
        ffi::clear_not_null_validation(self.0.as_mut(), slot);
    }
}

fn defer_alter_not_null(
    schema: Pin<&mut ffi::AlterNotNullDeferral>, route: ffi::NotNullDeferralRoute, invalid_schema_code: i32,
) -> i32 {
    use crate::alter_category_tasks::{defer_not_null, DeferralRoute};
    let route = match route {
        ffi::NotNullDeferralRoute::Inplace => DeferralRoute::Inplace,
        ffi::NotNullDeferralRoute::Copy => DeferralRoute::Copy,
        _ => return invalid_schema_code,
    };
    defer_not_null(&mut NotNullDeferralWire(schema), route).map_or(invalid_schema_code, |()| 0)
}

impl crate::alter_category_tasks::ConstraintCatalog for AlterTaskCatalog<'_> {
    fn constraint(&self, slot: usize) -> Option<crate::alter_category_tasks::Constraint> {
        alter_task_constraint(ffi::alter_task_constraint_reader(&self.0), slot)
    }

    fn column(&self, slot: usize) -> Option<crate::alter_category_tasks::ConstraintColumn> {
        use crate::alter_category_tasks::ConstraintColumn;
        let fact = ffi::read_alter_constraint_column(&self.0, slot);
        fact.available.then_some(if fact.has_original {
            ConstraintColumn::Existing {
                id: fact.id,
                renamed: fact.renamed,
                modify: fact.modify,
                decimal_int: fact.decimal_int,
                numeric_target: fact.numeric_target,
            }
        } else {
            ConstraintColumn::New
        })
    }
}

impl crate::alter_category_tasks::CharacterCatalog for AlterTaskCatalog<'_> {
    type Error = i32;

    fn encoding(&self) -> crate::alter_category_tasks::Encoding {
        let value = ffi::read_alter_character_encoding(&self.0);
        crate::alter_category_tasks::Encoding {
            charset: value.charset,
            collation: value.has_collation.then_some(value.collation),
            original_collation: value.original_collation,
        }
    }

    fn apply_default_collation(&mut self, charset: i32) -> i32 {
        ffi::apply_alter_default_collation(self.0.as_mut(), charset)
    }

    fn valid_collation(&self, charset: i32, collation: i32) -> bool {
        ffi::valid_alter_character_collation(charset, collation)
    }

    fn column(&self, slot: usize) -> Option<crate::alter_category_tasks::CharacterColumn> {
        let fact = ffi::read_alter_character_column(&self.0, slot);
        fact.available.then_some(crate::alter_category_tasks::CharacterColumn {
            id: fact.id,
            convertible: fact.convertible,
        })
    }

    fn in_foreign_key(&self, id: u64) -> bool {
        ffi::alter_character_column_in_foreign_key(&self.0, id)
    }

    fn in_partition_key(&self, id: u64) -> Result<bool, i32> {
        column_route_bool(ffi::alter_character_column_in_partition_key(&self.0, id))
    }
}

struct AlterIndexTaskCatalog<'a>(Pin<&'a mut ffi::AlterIndexTaskReader>);

impl crate::alter_index_tasks::Catalog for AlterIndexTaskCatalog<'_> {
    type Error = i32;

    fn action(&self, slot: usize) -> Result<crate::alter_index_tasks::Action, i32> {
        use crate::{alter_index_tasks::Action, primary_key::ChangeAction};
        use ffi::IndexTaskAction as Wire;
        let fact = ffi::read_alter_index_action(&self.0, slot);
        service_result(fact.code)?;
        Ok(match fact.action {
            Wire::Add => Action::Add { fulltext_or_multivalue: fact.fulltext_or_multivalue },
            Wire::Drop => Action::Drop,
            Wire::Rename => Action::Rename,
            Wire::OtherIndex => Action::OtherIndex,
            Wire::AddPrimary => Action::Primary(ChangeAction::Add),
            Wire::DropPrimary => Action::Primary(ChangeAction::Drop),
            Wire::ReplacePrimary => Action::Primary(ChangeAction::Replace),
            Wire::DropForeignKey => Action::DropForeignKey,
            _ => return Err(ERR_UNEXPECTED),
        })
    }

    fn drops_special_index(&mut self, slot: usize) -> Result<bool, i32> {
        column_route_bool(ffi::read_alter_index_drop_kind(self.0.as_mut(), slot))
    }

    fn reuses_dropped_name(&self, drop_slot: usize, rename_slot: usize) -> bool {
        ffi::alter_index_reuses_dropped_name(&self.0, drop_slot, rename_slot)
    }

    fn prepare_heap_names(&mut self, slot: usize) -> Result<usize, i32> {
        let result = ffi::prepare_alter_heap_names(self.0.as_mut(), slot);
        service_result(result.code).map(|()| result.count)
    }

    fn heap_name_matches(
        &mut self,
        action_slot: usize,
        index_slot: usize,
    ) -> Result<crate::alter_index_tasks::HeapNameMatches, i32> {
        let result = ffi::compare_alter_heap_names(self.0.as_mut(), action_slot, index_slot);
        service_result(result.code)?;
        Ok(crate::alter_index_tasks::HeapNameMatches {
            source: result.source,
            destination: result.destination,
        })
    }

    fn column_change(&self, slot: usize) -> Result<crate::primary_key::ColumnChange, i32> {
        let column = ffi::read_alter_index_column(&self.0, slot);
        column.available.then_some(crate::primary_key::ColumnChange {
            modify: column.modify,
            declares_primary_key: column.declares_primary_key,
        }).ok_or(ERR_UNEXPECTED)
    }
}

fn route_alter_index_tasks(
    reader: Pin<&mut ffi::AlterIndexTaskReader>,
    task: ffi::AlterTableTaskKind,
    actions: usize,
    columns: usize,
    heap: bool,
) -> ffi::AlterIndexTaskResult {
    use crate::alter_index_tasks::{self, Error, State};
    use ffi::AlterIndexTaskError as Wire;
    let mut state = State { task: native_alter_table_task(task), drops_and_adds: false };
    let mut result = ffi::AlterIndexTaskResult {
        task,
        drops_and_adds: false,
        slot: 0,
        previous_slot: actions,
        code: 0,
        error: Wire::None,
    };
    if let Err((slot, error)) = alter_index_tasks::route(&mut AlterIndexTaskCatalog(reader), &mut state, actions, columns, heap) {
        result.slot = slot;
        result.error = match error {
            Error::Catalog(code) => {
                result.code = code;
                Wire::Catalog
            }
            Error::Allocation => Wire::Allocation,
            Error::ReusesSpecialName => Wire::ReusesSpecialName,
            Error::TooManySpecialIndexes => Wire::TooManySpecialIndexes,
            Error::HeapCatalog => Wire::HeapCatalog,
            Error::RenameFromReserved => Wire::RenameFromReserved,
            Error::RenameToReserved => Wire::RenameToReserved,
            Error::ReservedName => Wire::ReservedName,
            Error::OfflineWithIndex => Wire::OfflineWithIndex,
            Error::CompoundPrimary(previous) => {
                result.previous_slot = previous.unwrap_or(actions);
                Wire::CompoundPrimary
            }
            Error::PrimaryOnHeap => Wire::PrimaryOnHeap,
            Error::MultiplePrimaryKeys => Wire::MultiplePrimaryKeys,
        };
    }
    result.task = alter_table_task_kind(state.task);
    result.drops_and_adds = state.drops_and_adds;
    result
}

fn alter_table_task_kind(task: crate::alter_table_tasks::Task) -> ffi::AlterTableTaskKind {
    use crate::alter_table_tasks::{Task, Work};
    use ffi::AlterTableTaskKind as Wire;
    match task {
        Task::Empty => Wire::Empty,
        Task::Normal => Wire::Normal,
        Task::AddInstant => Wire::AddInstant,
        Task::AddOnline => Wire::AddOnline,
        Task::CompoundInstant => Wire::CompoundInstant,
        Task::AddOffline => Wire::AddOffline,
        Task::Drop => Wire::Drop,
        Task::DropInstant => Wire::DropInstant,
        Task::ModifyAutoincrement => Wire::ModifyAutoincrement,
        Task::CreateLocalPartitionedIndex => Wire::CreateLocalPartitionedIndex,
        Task::CreateIndex => Wire::CreateIndex,
        Task::ColumnRedefinition => Wire::ColumnRedefinition,
        Task::Redefinition => Wire::Redefinition,
        Task::Modify => Wire::Modify,
        Task::AddPrimary => Wire::AddPrimary,
        Task::DropPrimary => Wire::DropPrimary,
        Task::ReplacePrimary => Wire::ReplacePrimary,
        Task::ChangeColumnName => Wire::ChangeColumnName,
        Task::ConvertCharacter => Wire::ConvertCharacter,
        Task::PartitionBy => Wire::PartitionBy,
        Task::Other(Work::Metadata) => Wire::OtherMetadata,
        Task::Other(Work::SingleTable) => Wire::OtherSingleTable,
        Task::Other(Work::DoubleTable) => Wire::OtherDoubleTable,
    }
}

fn native_alter_table_task(kind: ffi::AlterTableTaskKind) -> crate::alter_table_tasks::Task {
    use crate::alter_table_tasks::{Task, Work};
    use ffi::AlterTableTaskKind as Wire;
    match kind {
        Wire::Empty => Task::Empty,
        Wire::Normal => Task::Normal,
        Wire::AddInstant => Task::AddInstant,
        Wire::AddOnline => Task::AddOnline,
        Wire::CompoundInstant => Task::CompoundInstant,
        Wire::AddOffline => Task::AddOffline,
        Wire::Drop => Task::Drop,
        Wire::DropInstant => Task::DropInstant,
        Wire::ModifyAutoincrement => Task::ModifyAutoincrement,
        Wire::CreateLocalPartitionedIndex => Task::CreateLocalPartitionedIndex,
        Wire::CreateIndex => Task::CreateIndex,
        Wire::ColumnRedefinition => Task::ColumnRedefinition,
        Wire::Redefinition => Task::Redefinition,
        Wire::Modify => Task::Modify,
        Wire::AddPrimary => Task::AddPrimary,
        Wire::DropPrimary => Task::DropPrimary,
        Wire::ReplacePrimary => Task::ReplacePrimary,
        Wire::ChangeColumnName => Task::ChangeColumnName,
        Wire::ConvertCharacter => Task::ConvertCharacter,
        Wire::PartitionBy => Task::PartitionBy,
        Wire::OtherSingleTable => Task::Other(Work::SingleTable),
        Wire::OtherDoubleTable => Task::Other(Work::DoubleTable),
        _ => Task::Other(Work::Metadata),
    }
}

fn online_constraint(action: ffi::OnlineConstraintAction) -> crate::alter_online_execution::ConstraintAction {
    use crate::alter_online_execution::ConstraintAction;
    use ffi::OnlineConstraintAction as Wire;
    match action {
        Wire::None => ConstraintAction::None,
        Wire::Add => ConstraintAction::Add,
        Wire::ChangeState => ConstraintAction::ChangeState,
        _ => ConstraintAction::Other,
    }
}

fn online_partition(action: ffi::OnlinePartitionAction) -> crate::alter_online_execution::Partition {
    use crate::alter_online_execution::Partition;
    use ffi::OnlinePartitionAction as Wire;
    match action {
        Wire::Add => Partition::Add,
        Wire::Drop => Partition::Drop,
        Wire::Truncate => Partition::Truncate,
        Wire::Rename => Partition::Rename,
        Wire::AddSub => Partition::AddSub,
        Wire::DropSub => Partition::DropSub,
        Wire::TruncateSub => Partition::TruncateSub,
        Wire::RenameSub => Partition::RenameSub,
        _ => Partition::Other,
    }
}

fn online_partition_wire(action: crate::alter_online_execution::Partition) -> ffi::OnlinePartitionAction {
    use crate::alter_online_execution::Partition;
    use ffi::OnlinePartitionAction as Wire;
    match action {
        Partition::Add => Wire::Add,
        Partition::Drop => Wire::Drop,
        Partition::Truncate => Wire::Truncate,
        Partition::Rename => Wire::Rename,
        Partition::AddSub => Wire::AddSub,
        Partition::DropSub => Wire::DropSub,
        Partition::TruncateSub => Wire::TruncateSub,
        Partition::RenameSub => Wire::RenameSub,
        Partition::Other => Wire::Other,
    }
}

fn online_foreign_key(facts: &ffi::OnlineForeignKeyFacts) -> crate::alter_online_execution::ForeignKey {
    crate::alter_online_execution::ForeignKey {
        checks_enabled: facts.checks_enabled,
        needs_validation: facts.needs_validation,
        validates: facts.validates,
        changes_state: facts.changes_state,
        changes_validation: facts.changes_validation,
    }
}

struct OnlineValidation<'a>(Pin<&'a mut ffi::OnlineAlterValidation>);

impl crate::alter_online_execution::ValidationPreparation for OnlineValidation<'_> {
    type Error = i32;

    fn not_null_plan(&mut self) -> Result<crate::alter_online_execution::Nullability, i32> {
        use crate::alter_online_execution::Nullability;
        let plan = ffi::read_online_not_null_plan(self.0.as_mut());
        service_result(plan.code)?;
        Ok(if plan.existing {
            Nullability::ExistingColumns
        } else if plan.added {
            Nullability::NewColumns
        } else {
            Nullability::NoValidation
        })
    }

    fn prepare(&mut self, step: crate::alter_online_execution::Step) -> Result<(), i32> {
        let command = online_alter_command(step).ok_or(ERR_UNEXPECTED)?;
        service_result(ffi::prepare_online_validation_step(self.0.as_mut(), command.step))
    }
}

fn prepare_online_alter_validation(
    reader: Pin<&mut ffi::OnlineAlterValidation>, request: &ffi::OnlineValidationRequest,
) -> i32 {
    let fk = (request.foreign_key_count == 1).then(|| online_foreign_key(&request.foreign_key));
    crate::alter_online_execution::prepare_validation(
        online_constraint(request.constraint), request.foreign_key_count, fk, &mut OnlineValidation(reader),
    ).err().unwrap_or(0)
}

struct OnlineAlterPlan<'a>(Pin<&'a mut ffi::OnlineAlterTransaction>);

impl crate::alter_online_execution::Transaction for OnlineAlterPlan<'_> {
    type Error = i32;

    fn options(&self) -> crate::alter_online_execution::Options {
        let facts = ffi::read_online_runtime_options(&self.0);
        crate::alter_online_execution::Options {
            alter_options: facts.alter_options,
            has_options: facts.has_options,
            progressive_merge: facts.progressive_merge,
            idempotent: facts.idempotent,
            has_foreign_key_updates: facts.has_foreign_key_updates,
            rename: facts.rename,
            auto_increment_option: facts.auto_increment_option,
            has_auto_increment: facts.has_auto_increment,
        }
    }

    fn empty_index_fast_path(&self) -> bool {
        ffi::read_online_empty_index_fast_path(&self.0)
    }

    fn copied_foreign_keys(&self) -> usize {
        ffi::read_online_copied_fk_count(&self.0)
    }

    fn apply(&mut self, step: crate::alter_online_execution::Step) -> Result<(), i32> {
        use crate::alter_online_execution::Step;
        use crate::alter_online_submission as submission;

        match step {
            Step::CheckEmptyIndex if !submission::all_indexes_support_empty_table(self)? => Ok(()),
            Step::StoreIndexSchemaVersions => submission::store_index_versions(self),
            Step::SubmitIndexTasks { include_increments, include_decrements } => {
                submission::submit_index_tasks(self, include_increments, include_decrements)
            }
            Step::RecordConstraintValidation => submission::validate_constraint(self),
            Step::RecordForeignKeyValidation => submission::validate_foreign_key(self)
                .map_err(|error| match error {
                    submission::ValidationError::Catalog(code) => code,
                    submission::ValidationError::InvalidForeignKeyCount
                    | submission::ValidationError::MissingForeignKey => ERR_UNEXPECTED,
                }),
            _ => {
                let command = online_alter_command(step).ok_or(ERR_UNEXPECTED)?;
                service_result(ffi::apply_online_alter_step(self.0.as_mut(), &command))
            }
        }
    }
}

impl crate::alter_online_submission::IndexTasks for OnlineAlterPlan<'_> {
    type Error = i32;

    fn index_count(&self) -> usize {
        ffi::read_online_index_task_count(&self.0)
    }

    fn index_action(&self, slot: usize) -> Result<crate::alter_online_submission::IndexAction, i32> {
        use crate::alter_online_submission::IndexAction;
        use ffi::OnlineTaskIndexAction as Wire;
        let entry = ffi::read_online_index_task_action(&self.0, slot);
        service_result(entry.code)?;
        Ok(match entry.action {
            Wire::Add => IndexAction::Add { supports_empty_table: entry.supports_empty_table },
            Wire::Rebuild => IndexAction::Rebuild,
            Wire::Drop => IndexAction::Drop,
            _ => IndexAction::Other,
        })
    }

    fn last_schema_version(&self) -> Result<i64, i32> {
        let version = ffi::read_online_task_schema_version(&self.0);
        service_result(version.code)?;
        Ok(version.version)
    }

    fn store_index_version(&mut self, slot: usize, version: i64) -> Result<(), i32> {
        service_result(ffi::store_online_index_version(self.0.as_mut(), slot, version))
    }

    fn collect_tablets(&mut self, increments: bool) -> Result<(), i32> {
        service_result(ffi::collect_online_index_tablets(self.0.as_mut(), increments))
    }

    fn index_build(&self, slot: usize) -> crate::alter_online_submission::IndexBuild {
        let fact = ffi::read_online_index_task_build(&self.0, slot);
        crate::alter_online_submission::IndexBuild {
            primary: fact.primary,
            vector: fact.vector,
            has_document_rowkey: fact.has_document_rowkey,
        }
    }

    fn indexes_applied_by_alter(&self) -> bool {
        ffi::online_indexes_applied_by_alter(&self.0)
    }

    fn build_index(&mut self, slot: usize, use_snapshot: bool) -> Result<(), i32> {
        service_result(ffi::submit_online_index_build(self.0.as_mut(), slot, use_snapshot))
    }

    fn drop_index(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::submit_online_index_drop(self.0.as_mut(), slot))
    }
}

impl crate::alter_online_submission::ValidationTasks for OnlineAlterPlan<'_> {
    type Error = i32;

    fn constraint_count(&self) -> usize {
        ffi::read_alter_task_constraints(ffi::online_copied_constraints(&self.0)).count
    }

    fn constraint_needs_validation(&self, slot: usize) -> Result<bool, i32> {
        let fact = ffi::read_alter_task_constraint(ffi::online_copied_constraints(&self.0), slot);
        fact.available.then_some(fact.validate).ok_or(ERR_UNEXPECTED)
    }

    fn record_constraint_response(&mut self) -> Result<u64, i32> {
        let response = ffi::record_online_constraint_response(self.0.as_mut());
        service_result(response.code)?;
        Ok(response.id)
    }

    fn validates_new_not_null_column(&mut self) -> Result<bool, i32> {
        let plan = ffi::read_online_copied_not_null_plan(self.0.as_mut());
        service_result(plan.code)?;
        Ok(plan.added)
    }

    fn record_schema_version(&mut self) {
        ffi::record_online_validation_version(self.0.as_mut());
    }

    fn copied_foreign_key_count(&self) -> usize {
        ffi::read_online_copied_fk_count(&self.0)
    }

    fn copied_foreign_key(&self) -> crate::alter_online_execution::ForeignKey {
        online_foreign_key(&ffi::read_online_copied_foreign_key(&self.0))
    }

    fn foreign_key_object_count(&self) -> usize {
        ffi::read_online_foreign_key_object_count(&self.0)
    }

    fn matching_foreign_key(&self, slot: usize) -> Option<crate::alter_online_submission::ForeignKeyObject> {
        let fact = ffi::match_online_foreign_key_object(&self.0, slot);
        fact.matched.then_some(crate::alter_online_submission::ForeignKeyObject {
            id: fact.valid_id.then_some(fact.id),
            parent_to_lock: fact.external_parent.then_some(fact.parent_id),
        })
    }

    fn prepare_parent(&mut self, id: u64) -> Result<(), i32> {
        service_result(ffi::prepare_online_validation_parent(self.0.as_mut(), id))
    }

    fn create_task(&mut self, kind: crate::alter_online_submission::ValidationKind, id: u64) -> Result<(), i32> {
        use crate::alter_online_submission::ValidationKind;
        let kind = match kind {
            ValidationKind::Check => ffi::OnlineValidationKind::Check,
            ValidationKind::NotNull => ffi::OnlineValidationKind::NotNull,
            ValidationKind::ForeignKey => ffi::OnlineValidationKind::ForeignKey,
        };
        service_result(ffi::create_online_validation_task(self.0.as_mut(), kind, id))
    }

    fn bind_lock_owner(&mut self) -> Result<(), i32> {
        service_result(ffi::apply_online_validation_step(self.0.as_mut(), ffi::OnlineValidationStep::BindLockOwner))
    }

    fn lock_parent(&mut self) -> Result<(), i32> {
        service_result(ffi::apply_online_validation_step(self.0.as_mut(), ffi::OnlineValidationStep::LockParent))
    }

    fn lock_child(&mut self) -> Result<(), i32> {
        service_result(ffi::apply_online_validation_step(self.0.as_mut(), ffi::OnlineValidationStep::LockChild))
    }

    fn record_task(&mut self) -> Result<(), i32> {
        service_result(ffi::apply_online_validation_step(self.0.as_mut(), ffi::OnlineValidationStep::RecordTask))
    }
}

fn online_alter_command(step: crate::alter_online_execution::Step) -> Option<ffi::OnlineAlterCommand> {
    use crate::alter_online_execution::Step;
    use ffi::OnlineAlterStep as Wire;

    let mut command = ffi::OnlineAlterCommand {
        step: Wire::CheckEmptyIndex,
        flag: false,
        partition: ffi::OnlinePartitionAction::Other,
    };
    command.step = match step {
        Step::SnapshotValidation => Wire::SnapshotValidation,
        Step::DeferForeignKey => Wire::DeferForeignKey,
        Step::DeferNotNull => Wire::DeferNotNull,
        Step::HideNewNotNullColumns => Wire::HideNewNotNullColumns,
        Step::IncreaseProgressiveRound => Wire::IncreaseProgressiveRound,
        Step::InvalidateDependencies => Wire::InvalidateDependencies,
        Step::CheckEmptyIndex => Wire::CheckEmptyIndex,
        Step::LockRename => Wire::LockRename,
        Step::ApplyColumns => Wire::ApplyColumns,
        Step::NormalizeAutoIncrement => Wire::NormalizeAutoIncrement,
        Step::ApplyOptions(update) => {
            command.flag = update;
            Wire::ApplyOptions
        }
        Step::BuildRenameDefense => Wire::BuildRenameDefense,
        Step::LockOptions(strict) => {
            command.flag = strict;
            Wire::LockOptions
        }
        Step::ApplyForeignKeys => Wire::ApplyForeignKeys,
        Step::RebuildRenameTriggers => Wire::RebuildRenameTriggers,
        Step::ApplyIndexes => Wire::ApplyIndexes,
        Step::ApplyConstraints => Wire::ApplyConstraints,
        Step::ApplyPartitionSchema => Wire::ApplyPartitionSchema,
        Step::UpdateAutoIncrement => Wire::UpdateAutoIncrement,
        Step::StoreSchema { partitions, operation } => {
            command.flag = partitions;
            command.partition = online_partition_wire(operation);
            Wire::StoreSchema
        }
        Step::ReplaceMockForeignKeyParent => Wire::ReplaceMockForeignKeyParent,
        Step::StoreMockForeignKeyParents => Wire::StoreMockForeignKeyParents,
        Step::PreparePartitionTablets => Wire::PreparePartitionTablets,
        Step::DropPartitionTablets => Wire::DropPartitionTablets,
        Step::CreatePartitionTablets(enforce_limit) => {
            command.flag = enforce_limit;
            Wire::CreatePartitionTablets
        }
        Step::CleanupInstantDrop => Wire::CleanupInstantDrop,
        Step::StoreIndexSchemaVersions
        | Step::SubmitIndexTasks { .. }
        | Step::RecordConstraintValidation
        | Step::RecordForeignKeyValidation => return None,
    };
    Some(command)
}

fn prepare_online_index_add(
    catalog: &ffi::OnlineIndexTaskCatalog,
    request: &ffi::OnlineIndexAddRequest,
) -> ffi::OnlineIndexAddPlan {
    use crate::alter_online_index::{self, Admission, Kind, Layout};
    use ffi::{OnlineIndexAddKind as WireKind, OnlineIndexAddStatus as Status};

    let request = alter_online_index::Request {
        kind: match request.kind {
            WireKind::TextOrArray => Kind::TextOrArray,
            WireKind::Global => Kind::Global,
            WireKind::Primary => Kind::Primary,
            _ => Kind::Ordinary,
        },
        internal: request.internal,
        table_partitioned: request.table_partitioned,
        index_partitioned: request.index_partitioned,
        has_rowkey: request.has_rowkey,
        without_primary_key: request.without_primary_key,
        indexes: request.indexes,
        index_limit: request.index_limit,
        auxiliary_tables: request.auxiliary_tables,
        auxiliary_limit: request.auxiliary_limit,
    };
    let (storage, admission) = alter_online_index::prepare(&request, || {
        service_result(ffi::check_online_index_task_conflict(catalog))
    });
    let storage = match storage {
        Layout::Current => ffi::OnlineIndexAddStorage::Current,
        Layout::GlobalLocalStorage => ffi::OnlineIndexAddStorage::GlobalLocalStorage,
        Layout::GlobalStorage => ffi::OnlineIndexAddStorage::GlobalStorage,
    };
    let (code, status) = match admission {
        Admission::Create => (0, Status::Create),
        Admission::SkipPrimary => (0, Status::SkipPrimary),
        Admission::DuplicatePrimary => (0, Status::DuplicatePrimary),
        Admission::UnsupportedPrimary => (0, Status::UnsupportedPrimary),
        Admission::IndexLimit => (0, Status::IndexLimit),
        Admission::Conflict(code) => (code, Status::Create),
    };
    ffi::OnlineIndexAddPlan { code, status, storage }
}

struct OnlineIndexApplication<'a>(Pin<&'a mut ffi::OnlineIndexWriter>);

impl crate::alter_online_index::Application for OnlineIndexApplication<'_> {
    type Error = i32;

    fn uses_tablet_sequence(&self) -> Result<bool, i32> {
        let fact = ffi::read_online_index_docid(&self.0);
        service_result(fact.code)?;
        Ok(fact.value)
    }

    fn has_rowkey_doc(&mut self) -> Result<bool, i32> {
        let fact = ffi::lookup_online_index_rowkey_doc(self.0.as_mut());
        service_result(fact.code)?;
        Ok(fact.value)
    }

    fn has_tablets(&self) -> bool {
        ffi::online_index_has_tablets(&self.0)
    }

    fn apply(&mut self, step: crate::alter_online_index::Step) -> Result<(), i32> {
        use crate::alter_online_index::Step;
        use ffi::OnlineIndexStep as Wire;
        let (step, flag) = match step {
            Step::CopyGlobalSchema => (Wire::CopyGlobalSchema, false),
            Step::CopyArgument => (Wire::CopyArgument, false),
            Step::UseRowkeyDoc => (Wire::UseRowkeyDoc, false),
            Step::GenerateAuxName => (Wire::GenerateAuxName, false),
            Step::MarkAvailable => (Wire::MarkAvailable, false),
            Step::BindIndexExpressions => (Wire::BindIndexExpressions, false),
            Step::LockTable => (Wire::LockTable, false),
            Step::BuildSchema { infer_columns } => (Wire::BuildSchema, infer_columns),
            Step::InsertSchema => (Wire::InsertSchema, false),
            Step::RecordSchemaVersion => (Wire::RecordSchemaVersion, false),
            Step::CreateTablets { table_empty } => (Wire::CreateTablets, table_empty),
            Step::ObtainSnapshot => (Wire::ObtainSnapshot, false),
            Step::PublishSchema => (Wire::PublishSchema, false),
        };
        service_result(ffi::apply_online_index_step(self.0.as_mut(), step, flag))
    }
}

fn apply_online_index(
    writer: Pin<&mut ffi::OnlineIndexWriter>, request: &ffi::OnlineIndexApplicationRequest,
) -> i32 {
    use crate::alter_online_index::{self, ApplicationRequest};
    let request = ApplicationRequest {
        copy_global_schema: request.copy_global_schema,
        index_partitioned: request.index_partitioned,
        empty_table: request.empty_table,
        text_or_array: request.text_or_array,
        fulltext: request.fulltext,
    };
    alter_online_index::apply_index(&mut OnlineIndexApplication(writer), request).err().unwrap_or(0)
}

fn admit_index_drop(
    keys: &ffi::IndexDropForeignKeys, request: &ffi::IndexDropRequest,
) -> ffi::IndexDropAdmission {
    use crate::index_drop::{admit_drop, DropAdmission, DropRequest};

    let facts = DropRequest {
        index_id: request.index_id,
        unique: request.unique,
        internal: request.internal,
        unavailable: request.unavailable,
        scheduled: request.scheduled,
    };
    let references = (0..request.foreign_keys).map(|slot| ffi::read_drop_index_reference(keys, slot));
    match admit_drop(facts, references) {
        DropAdmission::ReferencedUnique => ffi::IndexDropAdmission::ReferencedUnique,
        DropAdmission::ReferencedIndex => ffi::IndexDropAdmission::ReferencedIndex,
        DropAdmission::Building => ffi::IndexDropAdmission::Building,
        DropAdmission::Scheduled => ffi::IndexDropAdmission::Scheduled,
        DropAdmission::Immediate => ffi::IndexDropAdmission::Immediate,
    }
}

fn execute_online_alter(reader: Pin<&mut ffi::OnlineAlterTransaction>, request: &ffi::OnlineAlterRequest) -> i32 {
    use crate::alter_online_execution::{self, Request};
    alter_online_execution::execute(&mut OnlineAlterPlan(reader), Request {
        task: native_alter_table_task(request.task),
        columns: request.columns,
        indexes: request.indexes,
        constraint: online_constraint(request.constraint),
        partition: online_partition(request.partition),
        alters_partitions: request.alters_partitions,
        converts_charset: request.converts_charset,
        rename: request.rename,
        user_table: request.user_table,
        update_index_options: request.update_index_options,
    }).err().unwrap_or(0)
}

fn guard_online_alter_drops(has_drops: bool, instant: bool, task: ffi::AlterTableTaskKind) -> bool {
    crate::alter_online_execution::guard_drop_columns(has_drops, instant, native_alter_table_task(task))
}

fn prepare_online_alter_progressive(reader: Pin<&mut ffi::OnlineAlterTransaction>, columns: bool) -> i32 {
    use crate::alter_online_execution::{self, Step, Transaction};
    let mut plan = OnlineAlterPlan(reader);
    let facts = plan.options();
    match alter_online_execution::progressive_round(columns, facts.alter_options, facts.progressive_merge,
            || column_route_bool(ffi::compare_online_progressive_columns(&plan.0))) {
        Ok(true) => plan.apply(Step::IncreaseProgressiveRound).err().unwrap_or(0),
        Ok(false) => 0,
        Err(error) => error,
    }
}

struct OfflineAlterPlan<'a>(Pin<&'a mut ffi::OfflineAlterTransaction>);

impl crate::alter_offline_execution::Transaction for OfflineAlterPlan<'_> {
    type Error = i32;

    fn primary_key_action(&self, slot: usize) -> Result<bool, i32> {
        column_route_bool(ffi::read_offline_primary_key_action(&self.0, slot))
    }

    fn needs_not_null_validation(&mut self) -> Result<bool, i32> {
        column_route_bool(ffi::read_offline_not_null_validation(self.0.as_mut()))
    }

    fn decreases_lob_threshold(&self) -> bool {
        ffi::read_offline_lob_threshold_decrease(&self.0)
    }

    fn apply(&mut self, step: crate::alter_offline_execution::Step) -> Result<(), i32> {
        use crate::alter_offline_execution::Step;
        use ffi::OfflineAlterStep as Wire;
        let step = match step {
            Step::InvalidateDependencies => Wire::InvalidateDependencies,
            Step::ApplyPrimaryKey => Wire::ApplyPrimaryKey,
            Step::ModifyNotNullValidation => Wire::ModifyNotNullValidation,
            Step::MarkAutoincrement => Wire::MarkAutoincrement,
            Step::GuardForce => Wire::GuardForce,
            Step::ApplyColumnChanges => Wire::ApplyColumnChanges,
            Step::CreateHiddenTable { bind_tablets: true } => Wire::CreateBoundHiddenTable,
            Step::CreateHiddenTable { bind_tablets: false } => Wire::CreateHiddenTable,
            Step::ApplyPartitionChanges => Wire::ApplyPartitionChanges,
            Step::ApplyConstraints => Wire::ApplyConstraints,
            Step::ConvertCharacter => Wire::ConvertCharacter,
            Step::LowerLobThreshold => Wire::LowerLobThreshold,
            Step::StoreSchema { associate_hidden: true } => Wire::StoreAssociatedSchema,
            Step::StoreSchema { associate_hidden: false } => Wire::StoreSchema,
            Step::GuardConflictingTask => Wire::GuardConflictingTask,
            Step::SubmitSingleTableTask => Wire::SubmitSingleTableTask,
            Step::SubmitDoubleTableTask => Wire::SubmitDoubleTableTask,
        };
        service_result(ffi::apply_offline_alter_step(self.0.as_mut(), step))
    }
}

fn execute_offline_alter(
    transaction: Pin<&mut ffi::OfflineAlterTransaction>,
    request: &ffi::OfflineAlterRequest,
) -> i32 {
    use crate::alter_offline_execution::{self, Error, Request};
    let request = Request {
        task: native_alter_table_task(request.task),
        columns: request.columns,
        rename: request.rename,
        force: request.force,
        partitions: request.partitions,
        applies_constraints: request.applies_constraints,
        convert_character: request.convert_character,
        index_count: request.index_count,
    };
    match alter_offline_execution::execute(&mut OfflineAlterPlan(transaction), &request) {
        Ok(()) => 0,
        Err(Error::Transaction(code)) => code,
        Err(Error::InvalidTask) => ERR_UNEXPECTED,
    }
}

fn route_alter_table_task(
    reader: Pin<&mut ffi::AlterTableTaskReader>,
    task: ffi::AlterTableTaskKind,
    facts: &ffi::AlterTableTaskFacts,
) -> ffi::AlterTableTaskResult {
    use crate::alter_table_tasks::{self, Error, Request};
    use ffi::AlterTableTaskError as Wire;
    let mut task = native_alter_table_task(task);
    let request = Request {
        column_task: native_alter_table_task(facts.column_task),
        adds_foreign_key: facts.adds_foreign_key,
        alters_foreign_key: facts.alters_foreign_key,
        alters_options: facts.alters_options,
        alters_indexes: facts.alters_indexes,
        alters_constraints: facts.alters_constraints,
        drops_and_adds_index: facts.drops_and_adds_index,
        instant: facts.instant,
        force: facts.force,
        decreases_lob_threshold: facts.decreases_lob_threshold,
        other_lob_options: facts.other_lob_options,
        column_count: facts.column_count,
    };
    use crate::alter_category_tasks::{self, Error as CategoryError, Partition};
    let mut catalog = AlterTaskCatalog(reader);
    let partition = match facts.partition {
        ffi::AlterTaskPartition::Repartition => Some(Partition::Repartition),
        ffi::AlterTaskPartition::Edit => Some(Partition::Edit),
        _ => None,
    };
    let constraints = facts.alters_constraints.then(|| {
        alter_task_constraints(ffi::alter_task_constraint_reader(&catalog.0))
    });
    if let Err(error) = alter_category_tasks::route(&mut catalog, &mut task, partition,
            constraints.as_ref(), facts.convert.then_some(facts.original_column_count)) {
        let (error, code) = match error {
            CategoryError::Catalog(code) => (Wire::Catalog, code),
            CategoryError::InvalidSchema => (Wire::Catalog, ERR_UNEXPECTED),
            CategoryError::ConflictingActions => (Wire::ConflictingActions, 0),
            CategoryError::ConflictingConstraint => (Wire::ConflictingConstraint, 0),
            CategoryError::CollationMismatch => (Wire::CollationMismatch, 0),
            CategoryError::ForeignKeyEncoding => (Wire::ForeignKeyEncoding, 0),
        };
        return ffi::AlterTableTaskResult { task: alter_table_task_kind(task), error, code };
    }
    let (error, code) = match alter_table_tasks::route(&mut catalog, &request, &mut task) {
        Ok(()) => (Wire::None, 0),
        Err(Error::Catalog(code)) => (Wire::Catalog, code),
        Err(Error::LobConflict) => (Wire::LobConflict, 0),
        Err(Error::InstantDisabled) => (Wire::InstantDisabled, 0),
        Err(Error::ForceDisabled) => (Wire::ForceDisabled, 0),
        Err(Error::OptionsConflict) => (Wire::OptionsConflict, 0),
        Err(Error::ForeignKeyConflict) => (Wire::ForeignKeyConflict, 0),
        Err(Error::MultivalueCompanion) => (Wire::MultivalueCompanion, 0),
        Err(Error::BuildingIndex) => (Wire::BuildingIndex, 0),
        Err(Error::ChangingDomainIndex) => (Wire::ChangingDomainIndex, 0),
        Err(Error::SparseIndex) => (Wire::SparseIndex, 0),
        Err(Error::AddingConstraint) => (Wire::AddingConstraint, 0),
        Err(Error::DropAndAddIndexDisabled) => (Wire::DropAndAddIndexDisabled, 0),
    };
    ffi::AlterTableTaskResult { task: alter_table_task_kind(task), error, code }
}

struct ColumnPromotionCatalog<'a>(Pin<&'a mut ffi::ColumnPromotionReader>);

impl crate::alter_column_tasks::PromotionCatalog for ColumnPromotionCatalog<'_> {
    type Error = i32;

    fn check_service(&self) -> Result<(), i32> {
        service_result(ffi::check_column_promotion_service(&self.0))
    }

    fn load_indexes(&mut self) -> Result<usize, i32> {
        let result = ffi::load_column_promotion_indexes(self.0.as_mut());
        service_result(result.code).map(|()| result.count)
    }

    fn load_dropped_columns(&mut self) -> Result<usize, i32> {
        let result = ffi::load_column_promotion_drops(self.0.as_mut());
        service_result(result.code).map(|()| result.count)
    }

    fn select_index(&mut self, slot: usize) -> Result<(), i32> {
        service_result(ffi::select_column_promotion_index(self.0.as_mut(), slot))
    }

    fn index_contains_dropped_column(&self, slot: usize) -> Result<bool, i32> {
        let result = ffi::read_column_promotion_index_drop(&self.0, slot);
        service_result(result.code).map(|()| result.value)
    }

    fn drop_instant_enabled(&self) -> bool {
        ffi::read_column_task_drop_instant()
    }

    fn original_has_stored_column(&self, slot: usize) -> Result<bool, i32> {
        let result = ffi::read_column_promotion_stored(&self.0, slot);
        service_result(result.code).map(|()| result.value)
    }

    fn stored_action(&self, slot: usize) -> Result<crate::alter_column_tasks::StoredAction, i32> {
        let result = ffi::read_column_promotion_stored_action(&self.0, slot);
        service_result(result.code)?;
        Ok(crate::alter_column_tasks::StoredAction {
            stored_generated: result.stored_generated,
            operation: column_task_operation(result.operation),
        })
    }

    fn modifies_partition_key(&self, slot: usize) -> Result<bool, i32> {
        let result = ffi::read_column_promotion_partition_key(&self.0, slot);
        service_result(result.code).map(|()| result.value)
    }

    fn next_lob_column(&mut self) -> Result<Option<bool>, i32> {
        let result = ffi::read_column_promotion_lob(self.0.as_mut());
        service_result(result.code).map(|()| (!result.end).then_some(result.lob))
    }
}

fn promote_column_task(
    reader: Pin<&mut ffi::ColumnPromotionReader>,
    task: ffi::ColumnTaskKind,
    facts: &ffi::ColumnTaskPromotionFacts,
) -> ffi::ColumnTaskPromotionResult {
    use crate::alter_column_tasks::{self, PromotionError, PromotionFacts};

    let mut task = native_column_task_kind(task);
    let facts = PromotionFacts {
        original_count: facts.original_count,
        action_count: facts.action_count,
        lob_drops: facts.lob_drops,
    };
    let (code, force_inplace) = match alter_column_tasks::promote(&mut ColumnPromotionCatalog(reader), &facts, &mut task) {
        Ok(force_inplace) => (0, force_inplace),
        Err(PromotionError::Catalog(code)) => (code, false),
        Err(PromotionError::UnexpectedStoredAction) => (ERR_UNEXPECTED, false),
    };
    ffi::ColumnTaskPromotionResult { code, task: column_task_kind(task), force_inplace }
}

struct AlterDependencyCatalog<'a>(Pin<&'a mut ffi::AlterDependencyReader>);

impl crate::column_storage_type::CompareMetadata for AlterDependencyCatalog<'_> {
    type Error = i32;

    fn same_member(&self, position: usize) -> bool {
        ColumnTypeMetadata(ffi::alter_dependency_types(&self.0)).same_member(position)
    }

    fn same_collection(&self) -> Result<bool, i32> {
        ColumnTypeMetadata(ffi::alter_dependency_types(&self.0)).same_collection()
    }
}

impl crate::alter_column_dependencies::Catalog for AlterDependencyCatalog<'_> {
    fn refresh_indexes(&mut self) -> Result<usize, i32> {
        let result = ffi::refresh_alter_dependency_indexes(self.0.as_mut());
        service_result(result.code).map(|()| result.count)
    }

    fn load_index(&mut self, slot: usize) -> Result<crate::alter_column_dependencies::Index, i32> {
        let index = ffi::load_alter_dependency_index(self.0.as_mut(), slot);
        service_result(index.code)?;
        Ok(crate::alter_column_dependencies::Index {
            vector: index.vector,
            builtin_vector: index.builtin_vector,
            rowkey_count: index.rowkey_count,
        })
    }

    fn vector_key(&self, slot: usize) -> Result<crate::alter_column_dependencies::IndexKey, i32> {
        let key = ffi::read_alter_dependency_vector_key(&self.0, slot);
        service_result(key.code)?;
        Ok(crate::alter_column_dependencies::IndexKey { id: key.id, vector_vid: key.vector_vid })
    }

    fn data_column_depends_on(&self, id: u64, source: u64) -> Result<bool, i32> {
        let result = ffi::read_alter_dependency_cascade(&self.0, id, source);
        service_result(result.code).map(|()| result.same)
    }

    fn index_contains(&mut self, id: u64) -> Result<bool, i32> {
        let result = ffi::read_alter_dependency_index_member(self.0.as_mut(), id);
        service_result(result.code).map(|()| result.same)
    }

    fn foreign_key(&self, id: u64) -> bool {
        ffi::read_alter_dependency_fk(&self.0, id)
    }

    fn check_constraint(&self, id: u64) -> bool {
        ffi::read_alter_dependency_check(&self.0, id)
    }

    fn prefix_index_depends_on_source(&self) -> Result<bool, i32> {
        let result = ffi::read_alter_dependency_prefix(&self.0);
        service_result(result.code).map(|()| result.same)
    }

    fn read_triggers(&self) -> Result<(), i32> {
        service_result(ffi::read_alter_dependency_triggers(&self.0))
    }
}

fn validate_alter_column_dependencies(
    reader: Pin<&mut ffi::AlterDependencyReader>,
    facts: &ffi::AlterDependencyChange,
    mut offline: bool,
) -> ffi::AlterDependencyResult {
    use crate::alter_column_dependencies::{self, Change, Error, FloatType, Kind, Storage};
    use ffi::{AlterColumnDependencyKind as Wire, AlterDependencyStatus as Status};

    let storage = |fact: &ffi::AlterDependencyStorage| Storage {
        column: column_storage_type(&fact.column),
        kind: match fact.kind {
            Wire::Number => Kind::Number,
            Wire::Integer => Kind::Integer,
            Wire::Text => Kind::Text,
            Wire::Bit => Kind::Bit,
            Wire::Char => Kind::Char,
            Wire::Varchar => Kind::Varchar,
            Wire::Varbinary => Kind::Varbinary,
            Wire::EnumSet => Kind::EnumSet,
            Wire::DateTime => Kind::DateTime,
            Wire::Timestamp => Kind::Timestamp,
            _ => Kind::Other,
        },
        string: fact.string,
        physical_char: fact.physical_char,
        physical_varchar: fact.physical_varchar,
        metadata_type: fact.metadata_type,
        float_class: fact.float_class,
        signed_float: fact.signed_float,
        accuracy_length: fact.accuracy_length,
    };
    let change = Change {
        source: storage(&facts.source),
        destination: storage(&facts.destination),
        column_id: facts.column_id,
        rowkey: facts.rowkey,
        partition_key: facts.partition_key,
        generated_dependents: facts.generated_dependents,
        forbids_key_lob: facts.forbids_key_lob,
        integer_widening: facts.integer_widening,
    };
    let result = alter_column_dependencies::validate(&mut AlterDependencyCatalog(reader), &change, &mut offline);
    let status = match result {
        Ok(()) => Status::Allowed,
        Err(Error::Catalog(code)) => return ffi::AlterDependencyResult { code, offline, status: Status::Allowed },
        Err(Error::KeyLob) => Status::KeyLob,
        Err(Error::VectorType) => Status::VectorType,
        Err(Error::ForeignKeyType) => Status::ForeignKeyType,
        Err(Error::ForeignKeyPrecision(None)) => Status::ForeignKeyPrecision,
        Err(Error::ForeignKeyPrecision(Some(FloatType { double, signed }))) => match (double, signed) {
            (false, true) => Status::ForeignKeyFloat,
            (true, true) => Status::ForeignKeyDouble,
            (false, false) => Status::ForeignKeyUnsignedFloat,
            (true, false) => Status::ForeignKeyUnsignedDouble,
        },
        Err(Error::CheckConstraint) => Status::CheckConstraint,
        Err(Error::PrefixIndex) => Status::PrefixIndex,
        Err(Error::ForeignKeyEncoding) => Status::ForeignKeyEncoding,
    };
    ffi::AlterDependencyResult { code: 0, offline, status }
}

struct AlterColumnCatalog<'a>(Pin<&'a mut ffi::AlterColumnReader>);

impl crate::alter_column_admission::Catalog for AlterColumnCatalog<'_> {
    type Error = i32;

    fn validate_conversion(&self) -> Result<(), i32> {
        let result = classify_column_rewrite(ffi::alter_column_types(&self.0), false, false);
        service_result(result.code)?;
        if result.status == ffi::ColumnRewriteStatus::None {
            Ok(())
        } else {
            service_result(ffi::column_rewrite_error(result.status))
        }
    }

    fn name_in_use(&self) -> bool {
        ffi::alter_column_name_in_use(&self.0)
    }

    fn require_non_null(&mut self) {
        ffi::alter_column_require_non_null(self.0.as_mut());
    }

    fn key_column(&self, slot: usize) -> Result<crate::alter_column_admission::KeyColumn, i32> {
        let fact = ffi::read_alter_column_key(&self.0, slot);
        service_result(fact.code)?;
        Ok(crate::alter_column_admission::KeyColumn {
            rowkey: fact.rowkey,
            index_key: fact.index_key,
            string: fact.string,
            string_lob: fact.string_lob,
        })
    }

    fn key_width(&self, slot: usize) -> Result<i64, i32> {
        let result = ffi::measure_alter_column_key(&self.0, slot);
        service_result(result.code).map(|()| result.bytes)
    }

    fn check_row_width(&self) -> Result<(), i32> {
        service_result(ffi::alter_column_row_width(&self.0))
    }

    fn system_restriction(&self, restriction: crate::alter_column_admission::Restriction) {
        ffi::report_alter_column_error(&self.0, alter_column_status(restriction), 0);
    }
}

fn alter_column_status(restriction: crate::alter_column_admission::Restriction) -> ffi::AlterColumnStatus {
    use crate::alter_column_admission::Restriction;
    use ffi::AlterColumnStatus as Status;

    match restriction {
        Restriction::SystemName => Status::SystemName,
        Restriction::SystemNullability => Status::SystemNullability,
        Restriction::TruncateLob => Status::TruncateLob,
        Restriction::TruncateString => Status::TruncateString,
        Restriction::ChangeCharType => Status::ChangeCharType,
        Restriction::ChangeBinaryLength => Status::ChangeBinaryLength,
        Restriction::ChangeToBinary => Status::ChangeToBinary,
        Restriction::NarrowInteger => Status::NarrowInteger,
        Restriction::GeometryType => Status::GeometryType,
        Restriction::GeometrySrid => Status::GeometrySrid,
        Restriction::Encoding => Status::Encoding,
        Restriction::NonStringType => Status::NonStringType,
        Restriction::SecondAutoincrement => Status::SecondAutoincrement,
        Restriction::RowkeyLob => Status::RowkeyLob,
    }
}

fn check_alter_column_admission(
    reader: Pin<&mut ffi::AlterColumnReader>,
    online: bool,
    table: &ffi::AlterColumnTable,
    change: &ffi::AlterColumnChange,
) -> i32 {
    use crate::alter_column_admission::{self, Change, Column, Error, Mode, Table};
    use ffi::AlterColumnStatus as Status;

    let mode = if online { Mode::Online } else { Mode::Offline };
    let table = Table {
        supports_alter: table.supports_alter,
        view: table.view,
        system_id: table.system_id,
        has_autoincrement: table.has_autoincrement,
        index: table.index,
        column_count: table.column_count,
        key_limit: table.key_limit,
    };
    let column = |source: &ffi::AlterColumnStorage| Column {
        physical_type: source.physical_type,
        charset: source.charset,
        collation: source.collation,
        length: source.length,
        nullable: source.nullable,
        autoincrement: source.autoincrement,
        string: source.string,
        key_string: source.key_string,
        large_text: source.large_text,
        char_type: source.char_type,
        binary_collation: source.binary_collation,
        integer: source.integer,
        geometry: source.geometry,
        geometry_type: source.geometry_type,
        srid: source.srid,
        lob_json_or_geometry: source.lob_json_or_geometry,
    };
    let change = Change {
        source_valid: change.source_valid,
        same_table: change.same_table,
        source: column(&change.source),
        destination: column(&change.destination),
        names_match: change.names_match,
        integer_widening: change.integer_widening,
        rowkey: change.rowkey,
        heap_rowkey: change.heap_rowkey,
    };
    let mut catalog = AlterColumnCatalog(reader);
    let (status, limit) = match alter_column_admission::admit(&mut catalog, mode, &table, &change) {
        Ok(()) => return 0,
        Err(Error::Catalog(code)) => return code,
        Err(Error::InvalidArgument) => (Status::InvalidArgument, 0),
        Err(Error::InvalidSchema) => (Status::InvalidSchema, 0),
        Err(Error::DuplicateName) => (Status::DuplicateName, 0),
        Err(Error::KeyTooLong(limit)) => (Status::KeyTooLong, limit),
        Err(Error::SystemRestriction) => (Status::SystemRestriction, 0),
        Err(Error::Unsupported(restriction)) => (alter_column_status(restriction), 0),
    };
    ffi::report_alter_column_error(&catalog.0, status, limit)
}

struct SchemaRowWidth<'a>(&'a ffi::RowWidthReader);

impl crate::row_width::Reader for SchemaRowWidth<'_> {
    type Error = i32;

    fn column(&self, slot: usize) -> Result<crate::row_width::Column, i32> {
        let fact = ffi::read_row_width_column(self.0, slot);
        service_result(fact.code)?;
        Ok(crate::row_width::Column {
            stored: fact.stored,
            fulltext: fact.fulltext,
            variable_width: fact.variable_width,
            rowkey: fact.rowkey,
            string_lob: fact.string_lob,
            lob_storage: fact.lob_storage,
        })
    }

    fn byte_length(&self, slot: usize, for_change: bool) -> Result<i64, i32> {
        let fact = ffi::read_row_width_length(self.0, slot, for_change);
        service_result(fact.code).map(|()| fact.bytes)
    }
}

fn check_schema_row_width(
    reader: &ffi::RowWidthReader,
    check: ffi::RowWidthCheck,
    layout: ffi::RowWidthLayout,
    count: usize,
) -> ffi::RowWidthResult {
    use crate::row_width::{self, Check, Error, TableLayout};

    let check = match check {
        ffi::RowWidthCheck::Add => Check::Add,
        ffi::RowWidthCheck::Replace => Check::Replace,
        ffi::RowWidthCheck::Complete => Check::Complete,
        _ => return ffi::RowWidthResult {
            code: ERR_UNEXPECTED, oversized: false, row_bytes: 0, rowkey_bytes: 0,
        },
    };
    let layout = TableLayout {
        view: layout.view,
        virtual_columns_unstored: layout.virtual_columns_unstored,
        storage_index: layout.storage_index,
        internal_table: layout.internal_table,
        user_limit: layout.user_limit,
        fulltext_word_bytes: layout.fulltext_word_bytes,
        lob_rowkey_bytes: layout.lob_rowkey_bytes,
        lob_inrow_threshold: layout.lob_inrow_threshold,
    };
    let (code, oversized, row_bytes, rowkey_bytes) =
        match row_width::validate(&SchemaRowWidth(reader), check, layout, count) {
            Ok(()) => (0, false, 0, 0),
            Err(Error::Read(code)) => (code, false, 0, 0),
            Err(Error::TooWide { row, rowkey }) => (0, true, row, rowkey),
        };
    ffi::RowWidthResult { code, oversized, row_bytes, rowkey_bytes }
}

fn check_heap_index_coverage(
    reader: &ffi::HeapIndexCoverageReader,
    facts: ffi::HeapIndexCoverageFacts,
) -> ffi::HeapIndexCoverageResult {
    use crate::partition_keys::{validate_heap_index_coverage, HeapIndexCoverage, HeapIndexCoverageError};
    use ffi::HeapIndexCoverageStatus as Status;

    let coverage = HeapIndexCoverage {
        index_schema: facts.index_schema,
        table_partitioned: facts.table_partitioned,
        table_with_primary_key: facts.table_with_primary_key,
        table_without_primary_key: facts.table_without_primary_key,
        local_storage: facts.local_storage,
        partition_keys_valid: facts.partition_keys_valid,
        partition_key_count: facts.partition_key_count,
    };
    let result = validate_heap_index_coverage(coverage, |slot| {
        let member = ffi::read_heap_index_member(reader, slot);
        service_result(member.code).map(|()| member.contains)
    });
    let (code, status) = match result {
        Ok(()) => (0, Status::Allowed),
        Err(HeapIndexCoverageError::InvalidArgument) => (0, Status::InvalidArgument),
        Err(HeapIndexCoverageError::Read(code)) => (code, Status::Allowed),
        Err(HeapIndexCoverageError::MissingColumn) => (0, Status::MissingColumn),
    };
    ffi::HeapIndexCoverageResult { code, status }
}

fn check_partition_key_coverage(
    reader: &ffi::PartitionKeyCoverageReader,
    partitioned: bool,
    has_primary_key: bool,
    partition_keys: usize,
    subpartition_keys: usize,
) -> ffi::PartitionCoverageResult {
    use crate::partition_keys::{validate_primary_key_coverage, Column, CoverageError, Level};
    use ffi::PartitionCoverageColumnKind as Kind;

    let result = validate_primary_key_coverage(
        partitioned,
        has_primary_key,
        partition_keys,
        subpartition_keys,
        |level, slot| {
            let fact = ffi::read_partition_coverage_column(reader, matches!(level, Level::Subpartition), slot);
            service_result(fact.code)?;
            Ok(match fact.kind {
                Kind::PrimaryKey => Column::PrimaryKey,
                Kind::Generated => Column::Generated(fact.dependencies),
                _ => Column::Ordinary,
            })
        },
        |column_id| {
            let member = ffi::read_primary_key_member(reader, column_id);
            service_result(member.code)?;
            Ok(member.contains)
        },
    );
    let (code, missing_primary_key_column) = match result {
        Ok(()) => (0, false),
        Err(CoverageError::Read(code)) => (code, false),
        Err(CoverageError::MissingPrimaryKeyColumn) => (0, true),
    };
    ffi::PartitionCoverageResult { code, missing_primary_key_column }
}

fn write_hash_partition_name(
    index: i64, uppercase: bool, individual: bool, parent: &[u8], buffer: &mut [u8],
) -> ffi::HashPartitionNameResult {
    use crate::partition_names::{self, HashNameError};
    use ffi::HashPartitionNameStatus as Status;
    let (status, length) = match partition_names::write_hash_name(index, uppercase, individual.then_some(parent), buffer) {
        Ok(length) => (Status::Written, length),
        Err(HashNameError::InvalidIndex) => (Status::InvalidIndex, 0),
        Err(HashNameError::BufferTooSmall) => (Status::BufferTooSmall, 0),
    };
    ffi::HashPartitionNameResult { status, length }
}

fn write_default_added_subpartition_name(parent: &[u8], buffer: &mut [u8]) -> ffi::HashPartitionNameResult {
    write_hash_partition_name(0, false, true, parent, buffer)
}

fn partition_name_collation() -> crate::partition_names::Collation {
    crate::partition_names::Collation {
        hash: ffi::creation_column_name_hash,
        equal: ffi::partition_names_equal,
    }
}

fn partition_name_result(result: Result<(), crate::partition_names::Error<i32>>) -> ffi::PartitionNameResult {
    use crate::partition_names::Error;
    use ffi::PartitionNameStatus as Status;
    let mut response = ffi::PartitionNameResult { code: 0, status: Status::Ok, name: Vec::new() };
    match result {
        Ok(()) => (),
        Err(Error::ReadOrWrite(code)) => response.code = code,
        Err(Error::Duplicate(name)) => {
            response.status = Status::Duplicate;
            response.name = name;
        }
        Err(Error::DuplicateChild(name)) => {
            response.status = Status::DuplicateChild;
            response.name = name;
        }
        Err(Error::DuplicateParent) => response.status = Status::DuplicateParent,
        Err(Error::Limit) => response.status = Status::Limit,
        Err(Error::MissingLayout) => response.status = Status::MissingLayout,
    }
    response
}

fn preflight_partition_names(elements: &[ffi::BoundPartitionElement<'_>], limit: usize) -> ffi::PartitionNameResult {
    partition_name_result(crate::partition_names::preflight(
        elements.iter().map(|element| element.name), limit, partition_name_collation(),
    ))
}

struct PartitionNameWire<'a>(Pin<&'a mut ffi::PartitionNameAdapter>);

fn partition_name_group(group: crate::partition_names::Group) -> (ffi::PartitionNameGroup, usize) {
    use crate::partition_names::Group;
    use ffi::PartitionNameGroup as Wire;
    match group {
        Group::Partitions => (Wire::Partitions, 0),
        Group::Template => (Wire::Template, 0),
        Group::Children(parent) => (Wire::Children, parent),
    }
}

impl From<crate::partition_names::Slot> for ffi::PartitionNamePosition {
    fn from(slot: crate::partition_names::Slot) -> Self {
        let (group, parent) = partition_name_group(slot.group);
        Self { group, parent, index: slot.index }
    }
}

impl crate::partition_names::Catalog for PartitionNameWire<'_> {
    type Error = i32;

    fn count(&self, group: crate::partition_names::Group) -> Result<usize, i32> {
        let (group, parent) = partition_name_group(group);
        let fact = ffi::partition_name_count(&self.0, group, parent);
        service_result(fact.code)?;
        Ok(fact.count)
    }

    fn read(&self, slot: crate::partition_names::Slot) -> Result<Option<Vec<u8>>, i32> {
        let fact = ffi::read_partition_name(&self.0, &slot.into());
        service_result(fact.code)?;
        Ok(fact.has_name.then_some(fact.name))
    }

    fn current_max_partition_index(&self) -> Result<i64, i32> {
        let seed = ffi::partition_name_seed(&self.0);
        service_result(seed.code)?;
        Ok(seed.index)
    }

    fn set(&mut self, slot: crate::partition_names::Slot, name: &[u8]) -> Result<(), i32> {
        service_result(ffi::write_partition_name(self.0.as_mut(), &slot.into(), name))
    }
}

fn apply_partition_name_policy(
    ctx: Pin<&mut ffi::PartitionNameAdapter>, pass: ffi::PartitionNamePass, options: &ffi::PartitionNameOptions,
) -> ffi::PartitionNameResult {
    use crate::partition_names::{Count, Error, Group, Layout, Naming, Operation, Subpartitions};
    use ffi::{PartitionNameOperation as WireOperation, PartitionNamePass as Pass};
    let naming = Naming {
        limit: options.limit,
        first_generated: options.seed,
        collation: partition_name_collation(),
        operation: match options.operation {
            WireOperation::Create => Operation::Create,
            WireOperation::Alter => Operation::Alter,
            _ => Operation::Other,
        },
    };
    let mut catalog = PartitionNameWire(ctx);
    let result = match pass {
        Pass::Schema => naming.finalize(&mut catalog, Layout {
            count: if options.is_template {
                Count::Template { parents: options.parents, children: options.template_children }
            } else {
                Count::Aggregate(options.aggregate_count)
            },
            partitioned: options.partitioned,
            subpartitions: match (options.subpartitioned, options.is_template) {
                (false, _) => Subpartitions::None,
                (true, true) => Subpartitions::Template,
                (true, false) => Subpartitions::Individual,
            },
        }, options.max_count),
        Pass::Partitions => naming.level(&mut catalog, Group::Partitions),
        Pass::Individual if !options.is_template => naming.individual(&mut catalog),
        _ => Err(Error::MissingLayout),
    };
    partition_name_result(result)
}

impl TableCreationBinding {
    fn creation_status(&self) -> ffi::TableCreationStatus {
        use ffi::TableCreationStatus as Status;
        use crate::check_constraint::CheckError;
        use crate::table_creation::QueryAdmissionError;
        match self.0 {
            Ok(Some(_)) => Status::Bound,
            Ok(None) => Status::NotCreateTable,
            Err(TableCreationBindError::TemporaryPartitioned) => Status::TemporaryPartitioned,
            Err(TableCreationBindError::Temporary) => Status::Temporary,
            Err(TableCreationBindError::Compiler(_)) => Status::CompilerError,
            Err(TableCreationBindError::ColumnName(_, _)) => Status::ColumnName,
            Err(TableCreationBindError::UnknownEncoding(EncodingKind::Charset, _)) => Status::UnknownCharset,
            Err(TableCreationBindError::UnknownEncoding(EncodingKind::Collation, _)) => Status::UnknownCollation,
            Err(TableCreationBindError::CollationMismatch) => Status::CollationMismatch,
            Err(TableCreationBindError::MissingEncodingFact) => Status::CompilerError,
            Err(TableCreationBindError::Check(CheckError::NameService(_))) => Status::CompilerError,
            Err(TableCreationBindError::Check(CheckError::EmptyName)) => Status::EmptyCheckName,
            Err(TableCreationBindError::Check(CheckError::LongName)) => Status::LongCheckName,
            Err(TableCreationBindError::Check(CheckError::DuplicateName(_))) => Status::DuplicateCheckName,
            Err(TableCreationBindError::Index(TableIndexError::InvalidSource)) => Status::InvalidIndexSource,
            Err(TableCreationBindError::Index(TableIndexError::TooManyColumns)) => Status::TooManyIndexColumns,
            Err(TableCreationBindError::Index(TableIndexError::MultipleVectorColumns)) => Status::MultipleVectorColumns,
            Err(TableCreationBindError::MissingColumns) => Status::MissingColumns,
            Err(TableCreationBindError::InvalidPartition) => Status::InvalidPartition,
            Err(TableCreationBindError::ProtectedDatabase) => Status::ProtectedDatabase,
            Err(TableCreationBindError::Query(QueryAdmissionError::Parameters)) => Status::QueryParameters,
            Err(TableCreationBindError::Query(QueryAdmissionError::NotInitialized)) => Status::QueryNotInitialized,
        }
    }

    fn creation_compiler_code(&self) -> i32 {
        match self.0 {
            Err(TableCreationBindError::Compiler(code))
            | Err(TableCreationBindError::Check(crate::check_constraint::CheckError::NameService(code))) => code,
            _ => ERR_UNEXPECTED,
        }
    }

    fn creation_diagnostic_name(&self) -> &[u8] {
        match &self.0 {
            Err(TableCreationBindError::UnknownEncoding(_, name))
            | Err(TableCreationBindError::ColumnName(_, name))
            | Err(TableCreationBindError::Check(crate::check_constraint::CheckError::DuplicateName(name))) => name,
            _ => &[],
        }
    }

    fn creation_column_name_status(&self) -> ffi::CreationColumnNameStatus {
        match self.0 {
            Err(TableCreationBindError::ColumnName(error, _)) => creation_column_status(error),
            _ => ffi::CreationColumnNameStatus::Valid,
        }
    }

    fn creation_database(&self) -> &[u8] {
        self.0
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .map_or(&[], |c| &c.name.database)
    }

    fn creation_table(&self) -> &[u8] {
        self.0
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .map_or(&[], |c| &c.name.table)
    }

    fn creation_insert_mode(&self) -> ffi::CreationInsertMode {
        use ffi::CreationInsertMode as Mode;
        match &self.0 {
            Ok(Some(command)) => match command.query {
                None => Mode::NotAQuery,
                Some(InsertMode::Insert) => Mode::Insert,
                Some(InsertMode::IgnoreDuplicates) => Mode::IgnoreDuplicates,
                Some(InsertMode::ReplaceDuplicates) => Mode::ReplaceDuplicates,
            },
            _ => Mode::NotAQuery,
        }
    }

    fn execute_table_creation(&self, ctx: Pin<&mut ffi::CreateTableExecutionAdapter>) -> i32 {
        match &self.0 {
            Ok(Some(command)) => {
                table_creation_result(&command.execute(&mut CreateTableServiceWire(ctx)))
            }
            _ => ERR_UNEXPECTED,
        }
    }
}

struct AnalyzeCatalogWire<'a>(Pin<&'a mut ffi::AnalyzeBindAdapter>);

impl AnalyzeCatalog for AnalyzeCatalogWire<'_> {
    type Error = i32;

    fn parallel_degree(&self) -> Result<u64, i32> {
        let mut degree = 1;
        service_result(ffi::analyze_parallel_degree(&self.0, &mut degree))?;
        Ok(degree)
    }

    fn default_buckets(&self) -> u64 {
        ffi::default_analyze_buckets()
    }

    fn lookup_table(&mut self, syntax: TableNameSyntax<'_>) -> Result<AnalyzeTableFact, i32> {
        let fact = ffi::read_analyze_table(self.0.as_mut(), table_name_input(&syntax));
        service_result(fact.code)?;
        Ok(AnalyzeTableFact {
            name: table_name_fact(fact.name),
            database_id: fact.database_id,
            id: fact.table_id,
        })
    }

    fn load_column_stats(&mut self, table: &AnalyzeTableFact) -> Result<(), i32> {
        service_result(ffi::load_analyze_column_stats(
            self.0.as_mut(),
            bound_table(&table.name),
            table.database_id,
            table.id,
        ))
    }

    fn load_partition_stats(&mut self, index: usize) -> Result<bool, i32> {
        let fact = ffi::load_analyze_partition_stats(self.0.as_mut(), index);
        service_result(fact.code)?;
        Ok(fact.subpartition_histograms)
    }

    fn use_default_columns(
        &mut self,
        index: usize,
        subpartition_histograms: bool,
    ) -> Result<(), i32> {
        service_result(ffi::use_analyze_default_columns(
            self.0.as_mut(),
            index,
            subpartition_histograms,
        ))
    }

    fn select_histogram_columns(&mut self, columns: &[&[u8]], buckets: u64) -> Result<(), i32> {
        let columns: Vec<_> = columns
            .iter()
            .map(|name| ffi::AnalyzeColumnInput { name })
            .collect();
        service_result(ffi::select_analyze_histogram(
            self.0.as_mut(),
            &columns,
            buckets,
        ))
    }

    fn keep_requested_columns(&mut self) -> Result<(), i32> {
        service_result(ffi::prune_analyze_columns(self.0.as_mut()))
    }
}

struct AnalyzeServiceWire<'a>(Pin<&'a mut ffi::AnalyzeExecutionAdapter>);

impl AnalyzeService for AnalyzeServiceWire<'_> {
    type Error = i32;

    fn check_writable(&mut self) -> Result<(), i32> {
        service_result(ffi::check_analyze_writable(&self.0))
    }

    fn commit(&mut self) -> Result<(), i32> {
        service_result(ffi::commit_before_analyze(self.0.as_mut()))
    }

    fn cancel_automatic_gather(&mut self) -> Result<(), i32> {
        service_result(ffi::cancel_automatic_analyze(self.0.as_mut()))
    }

    fn prepare_statistics(&mut self, degree: u64, sample_rows: Option<u64>) -> Result<(), i32> {
        service_result(ffi::prepare_analyze_stats(
            self.0.as_mut(),
            degree,
            sample_rows.unwrap_or_default(),
        ))
    }

    fn drop_histogram(&mut self) -> Result<(), i32> {
        service_result(ffi::delete_analyze_histogram(self.0.as_mut()))
    }

    fn start_gather(&mut self, table_count: usize) -> Result<(), i32> {
        service_result(ffi::begin_analyze_gather(self.0.as_mut(), table_count))
    }

    fn gather(&mut self, index: usize) -> Result<(), i32> {
        service_result(ffi::gather_analyze_stats(self.0.as_mut(), index))
    }

    fn finish_gather(&mut self, failed: usize, result: &Result<(), i32>) {
        ffi::finish_analyze_gather(
            self.0.as_mut(),
            failed,
            result.as_ref().err().copied().unwrap_or(0),
        );
    }
}

struct AnalyzeBinding(Result<Option<AnalyzeTable>, AnalyzeBindError<i32>>);

fn bind_analyze_table(
    statement: &Node,
    ctx: Pin<&mut ffi::AnalyzeBindAdapter>,
) -> Box<AnalyzeBinding> {
    Box::new(AnalyzeBinding(AnalyzeTable::bind(
        statement,
        &mut AnalyzeCatalogWire(ctx),
    )))
}

impl AnalyzeBinding {
    fn command(&self) -> Option<&AnalyzeTable> {
        self.0.as_ref().ok().and_then(Option::as_ref)
    }

    fn analyze_status(&self) -> ffi::AnalyzeBindStatus {
        use ffi::AnalyzeBindStatus as Status;
        match self.0 {
            Ok(Some(_)) => Status::Bound,
            Ok(None) => Status::WrongStatement,
            Err(AnalyzeBindError::Catalog(_)) => Status::CatalogError,
            Err(AnalyzeBindError::BadBucketCount) => Status::BadBucketCount,
            Err(AnalyzeBindError::DuplicateTable(_)) => Status::DuplicateTable,
        }
    }

    fn analyze_code(&self) -> i32 {
        match self.0 {
            Err(AnalyzeBindError::Catalog(code)) => code,
            _ => ERR_UNEXPECTED,
        }
    }

    fn analyze_duplicate_table(&self) -> &[u8] {
        match &self.0 {
            Err(AnalyzeBindError::DuplicateTable(name)) => name,
            _ => &[],
        }
    }

    fn analyze_table_count(&self) -> usize {
        self.command().map_or(0, |command| command.tables.len())
    }

    fn analyze_table_database(&self, index: usize) -> &[u8] {
        self.command()
            .and_then(|command| command.tables.get(index))
            .map_or(&[], |name| &name.database)
    }

    fn analyzed_table(&self, index: usize) -> &[u8] {
        self.command()
            .and_then(|command| command.tables.get(index))
            .map_or(&[], |name| &name.table)
    }

    fn execute_analyze(&self, ctx: Pin<&mut ffi::AnalyzeExecutionAdapter>) -> i32 {
        match self.command() {
            Some(command) => command
                .execute(&mut AnalyzeServiceWire(ctx))
                .err()
                .unwrap_or(0),
            None => ERR_UNEXPECTED,
        }
    }
}

struct OutlineCatalogWire<'a>(Pin<&'a mut ffi::OutlineBindAdapter>);

impl OutlineCatalog for OutlineCatalogWire<'_> {
    type Error = i32;

    fn resolve_name(&mut self, name: TableNameSyntax<'_>) -> Result<OutlineName, i32> {
        let fact = ffi::resolve_outline_target(
            self.0.as_mut(),
            name.database.is_some(),
            name.database.map_or(&[], Node::as_text),
            name.table.as_text(),
        );
        service_result(fact.code)?;
        Ok(OutlineName {
            database: fact.database.into_boxed_slice(),
            name: fact.name.into_boxed_slice(),
        })
    }

    fn bind_query(&mut self, node: &Node) -> Result<(), i32> {
        service_result(ffi::bind_outline_query(self.0.as_mut(), node))
    }

    fn original_sql(&mut self, node: &Node) -> Result<Box<[u8]>, i32> {
        let fact = ffi::read_outline_source(self.0.as_mut(), node);
        service_result(fact.code)?;
        Ok(fact.bytes.into_boxed_slice())
    }
}

struct OutlineServiceWire<'a>(Pin<&'a mut ffi::OutlineExecutionAdapter>);

fn outline_target(name: &OutlineName, format: bool) -> ffi::OutlineTargetInput<'_> {
    ffi::OutlineTargetInput {
        database: &name.database,
        name: &name.name,
        format,
    }
}

fn outline_content<'a>(content: &'a OutlineContent<'_>) -> ffi::OutlineContentInput<'a> {
    ffi::OutlineContentInput {
        sql: content.sql,
        target: content.target,
        sql_id: content.id,
        signature: &content.signature,
        hint: &content.hint,
    }
}

impl OutlineService for OutlineServiceWire<'_> {
    type Error = i32;

    fn signature(
        &mut self,
        sql: &[u8],
        format: bool,
        filter_hints: bool,
    ) -> Result<Signature, i32> {
        let fact = ffi::outline_signature(self.0.as_mut(), sql, format, filter_hints);
        service_result(fact.code)?;
        Ok(Signature {
            text: fact.bytes.into_boxed_slice(),
            parameter: fact.parameter,
        })
    }

    fn render(&mut self) -> Result<Vec<u8>, i32> {
        let fact = ffi::render_outline_plan(self.0.as_mut());
        service_result(fact.code)?;
        Ok(fact.bytes)
    }

    fn release_schema(&mut self, retained: bool) -> Result<(), i32> {
        service_result(ffi::release_outline_schema(self.0.as_mut(), retained))
    }

    fn create(
        &mut self,
        name: &OutlineName,
        format: bool,
        replace: bool,
        content: OutlineContent<'_>,
    ) -> Result<(), i32> {
        service_result(ffi::write_outline_create(
            self.0.as_mut(),
            outline_target(name, format),
            replace,
            outline_content(&content),
        ))
    }

    fn alter(
        &mut self,
        name: &OutlineName,
        format: bool,
        content: OutlineContent<'_>,
    ) -> Result<(), i32> {
        service_result(ffi::write_outline_alter(
            self.0.as_mut(),
            outline_target(name, format),
            outline_content(&content),
        ))
    }

    fn drop(&mut self, name: &OutlineName, format: bool) -> Result<(), i32> {
        service_result(ffi::write_outline_drop(
            self.0.as_mut(),
            outline_target(name, format),
        ))
    }
}

struct OutlineBinding(Result<Option<OutlineCommand>, OutlineBindError<i32>>);

fn bind_outline(statement: &Node, ctx: Pin<&mut ffi::OutlineBindAdapter>) -> Box<OutlineBinding> {
    Box::new(OutlineBinding(OutlineCommand::bind(
        statement,
        &mut OutlineCatalogWire(ctx),
    )))
}

impl OutlineBinding {
    fn outline_bind_status(&self) -> ffi::OutlineBindStatus {
        use ffi::OutlineBindStatus as Status;
        match &self.0 {
            Ok(Some(request)) => match request.change {
                OutlineChange::Create { .. } => Status::Create,
                OutlineChange::Alter { .. } => Status::Alter,
                OutlineChange::Drop => Status::Drop,
            },
            Ok(None) => Status::WrongStatement,
            Err(OutlineBindError::Catalog(_)) => Status::CatalogError,
            Err(OutlineBindError::InvalidHint) => Status::InvalidHint,
        }
    }

    fn outline_bind_code(&self) -> i32 {
        match self.0 {
            Err(OutlineBindError::Catalog(code)) => code,
            _ => ERR_UNEXPECTED,
        }
    }

    fn outline_bound_database(&self) -> &[u8] {
        self.0
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .map_or(&[], |command| &command.name.database)
    }

    fn execute_outline(
        &self,
        ctx: Pin<&mut ffi::OutlineExecutionAdapter>,
    ) -> ffi::OutlineExecutionResult {
        use ffi::OutlineExecutionStatus as Status;
        let (status, code) = if let Ok(Some(command)) = &self.0 {
            match command.execute(&mut OutlineServiceWire(ctx)) {
                Ok(()) => (Status::Done, 0),
                Err(OutlineExecutionError::Service(code)) => (Status::ServiceError, code),
                Err(OutlineExecutionError::ParameterInSource) => (Status::ParameterInSource, 0),
                Err(OutlineExecutionError::SignatureMismatch) => (Status::SignatureMismatch, 0),
                Err(OutlineExecutionError::EmptyAlter) => (Status::EmptyAlter, 0),
            }
        } else {
            (Status::ServiceError, ERR_UNEXPECTED)
        };
        ffi::OutlineExecutionResult { status, code }
    }
}

struct PrivilegeCatalogWire<'a> {
    ctx: Pin<&'a mut ffi::ObResolverParams>,
    options: ffi::AccessCatalogOptions,
}

fn access_scope(scope: Scope) -> ffi::AccessScope {
    match scope {
        Scope::Global => ffi::AccessScope::Global,
        Scope::Database => ffi::AccessScope::Database,
        Scope::Table => ffi::AccessScope::Table,
        Scope::Routine => ffi::AccessScope::Routine,
    }
}

fn access_object(object: Object) -> ffi::AccessObject {
    match object {
        Object::Invalid => ffi::AccessObject::Invalid,
        Object::Wildcard => ffi::AccessObject::Wildcard,
        Object::Table => ffi::AccessObject::Table,
        Object::Index => ffi::AccessObject::Index,
        Object::Procedure => ffi::AccessObject::Procedure,
        Object::Function => ffi::AccessObject::Function,
    }
}

fn access_names(fact: ffi::AccessNameFact) -> Result<Names, i32> {
    service_result(fact.code)?;
    Ok(Names {
        database: fact.database.into_boxed_slice(),
        object: fact.name.into_boxed_slice(),
    })
}

impl PrivilegeCatalog for PrivilegeCatalogWire<'_> {
    type Error = i32;

    fn actor_name(&self) -> &[u8] {
        &self.options.name
    }

    fn may_create_implicitly(&self) -> bool {
        self.options.may_create_implicitly
    }

    fn allow_missing_table(&self) -> bool {
        self.options.allow_missing_table
    }

    fn select_names(
        &mut self,
        scope: Scope,
        database: Option<&[u8]>,
        object: &[u8],
    ) -> Result<Names, i32> {
        access_names(ffi::select_privilege_names(
            self.ctx.as_mut(),
            access_scope(scope),
            database.is_some(),
            database.unwrap_or_default(),
            object,
        ))
    }

    fn normalize_names(&mut self, names: &Names) -> Result<Names, i32> {
        access_names(ffi::normalize_privilege_names(
            self.ctx.as_mut(),
            &names.database,
            &names.object,
        ))
    }

    fn resolve_object(
        &mut self,
        kind: PrivilegeObject,
        names: &Names,
        granting: bool,
    ) -> Result<ObjectFact, i32> {
        let fact = ffi::lookup_privilege_object(
            self.ctx.as_mut(),
            kind,
            &names.database,
            &names.object,
            granting,
        );
        service_result(fact.code)?;
        let kind = match fact.kind {
            ffi::AccessObject::Invalid => Object::Invalid,
            ffi::AccessObject::Wildcard => Object::Wildcard,
            ffi::AccessObject::Table => Object::Table,
            ffi::AccessObject::Index => Object::Index,
            ffi::AccessObject::Procedure => Object::Procedure,
            ffi::AccessObject::Function => Object::Function,
            _ => return Err(ERR_UNEXPECTED),
        };
        Ok(ObjectFact {
            kind,
            id: (fact.id != u64::MAX).then_some(fact.id),
        })
    }

    fn table_exists(&mut self, names: &Names) -> Result<bool, i32> {
        let mut exists = false;
        service_result(ffi::check_privilege_table(
            self.ctx.as_mut(),
            &names.database,
            &names.object,
            &mut exists,
        ))?;
        Ok(exists)
    }

    fn grant_member(&mut self, spec: &Node) -> Result<Account, i32> {
        self.resolve_member(spec, true)
    }

    fn revoke_member(&mut self, spec: &Node) -> Result<Account, i32> {
        self.resolve_member(spec, false)
    }

    fn check_password(&mut self, password: &[u8]) -> Result<(), i32> {
        service_result(ffi::check_account_password(self.ctx.as_mut(), password))
    }

    fn check_grant_account(&mut self, account: &Account) -> Result<(), i32> {
        service_result(ffi::check_password_target(
            self.ctx.as_mut(),
            bound_account(account),
        ))
    }

    fn check_revoke_account(&mut self, id: u64) -> Result<(), i32> {
        service_result(ffi::check_revocable_member(self.ctx.as_mut(), id))
    }

    fn check_revoke_all_privilege(&mut self) -> Result<(), i32> {
        service_result(ffi::check_revoke_all_authorization(self.ctx.as_mut()))
    }

    fn find_revoke_member(&mut self, account: &Account) -> Result<Option<RevocableMember>, i32> {
        let fact = ffi::lookup_revocable_member(self.ctx.as_mut(), bound_account(account));
        service_result(fact.code)?;
        Ok(fact.found.then_some(RevocableMember {
            id: fact.id,
            root: fact.root,
        }))
    }
}

impl PrivilegeCatalogWire<'_> {
    fn resolve_member(&mut self, spec: &Node, granting: bool) -> Result<Account, i32> {
        let fact = ffi::resolve_privilege_member(self.ctx.as_mut(), spec, granting);
        service_result(fact.code)?;
        Ok(Account {
            name: fact.name.into_boxed_slice(),
            host: fact.host.into_boxed_slice(),
        })
    }
}

struct PrivilegeExecutionWire<'a> {
    ctx: &'a ffi::ObExecContext,
    ddl_sql: &'a [u8],
    mask: i64,
}

fn access_target(target: &Target) -> ffi::AccessTargetInput<'_> {
    ffi::AccessTargetInput {
        scope: access_scope(target.scope),
        kind: access_object(target.object.kind),
        database: &target.names.database,
        name: &target.names.object,
        id: target.object.id.unwrap_or(u64::MAX),
    }
}

fn access_columns(selection: &PrivilegeSet) -> Vec<ffi::AccessColumnInput<'_>> {
    selection
        .columns
        .iter()
        .map(|column| ffi::AccessColumnInput {
            name: &column.name,
            mask: ffi::encode_access_privilege(column.privilege, ffi::AccessScope::Table),
        })
        .collect()
}

impl PrivilegeService for PrivilegeExecutionWire<'_> {
    type Error = i32;
    type Revoker = Option<ffi::AccessActorFact>;

    fn grant(
        &mut self,
        target: &Target,
        selection: &PrivilegeSet,
        members: &[NewUser],
        may_create_implicitly: bool,
    ) -> Result<(), i32> {
        let members: Vec<_> = members.iter().map(new_user_input).collect();
        let columns = access_columns(selection);
        service_result(ffi::apply_object_grant(
            self.ctx,
            access_target(target),
            self.mask,
            &columns,
            &members,
            may_create_implicitly,
            self.ddl_sql,
        ))
    }

    fn prepare_revoke(&mut self, target: &Target) -> Result<Self::Revoker, i32> {
        if matches!(target.scope, Scope::Table | Scope::Routine) {
            let actor = ffi::read_access_actor(self.ctx);
            service_result(actor.code)?;
            Ok(Some(actor))
        } else {
            Ok(None)
        }
    }

    fn revoke(
        &mut self,
        actor: &Self::Revoker,
        target: &Target,
        selection: &PrivilegeSet,
        all: bool,
        member: u64,
    ) -> Result<(), i32> {
        let actor = actor.as_ref().map_or_else(
            || ffi::AccessActorInput {
                name: &[],
                host: &[],
            },
            |actor| ffi::AccessActorInput {
                name: &actor.name,
                host: &actor.host,
            },
        );
        let code = match target.scope {
            Scope::Global => {
                ffi::apply_global_revoke(self.ctx, self.mask, all, member, self.ddl_sql)
            }
            Scope::Database => ffi::apply_database_revoke(
                self.ctx,
                &target.names.database,
                self.mask,
                member,
                self.ddl_sql,
            ),
            Scope::Table => ffi::apply_table_revoke(
                self.ctx,
                access_target(target),
                self.mask,
                &access_columns(selection),
                actor,
                member,
                self.ddl_sql,
            ),
            Scope::Routine => ffi::apply_routine_revoke(
                self.ctx,
                access_target(target),
                self.mask,
                actor,
                member,
                self.ddl_sql,
            ),
        };
        service_result(code)
    }
}

struct PrivilegeChangeBinding {
    result: Result<Option<PrivilegeChange>, PrivilegeBindError<i32>>,
    mask: i64,
}

fn bind_privilege_change(
    statement: &Node,
    ctx: Pin<&mut ffi::ObResolverParams>,
    max_name_len: usize,
) -> Box<PrivilegeChangeBinding> {
    let options = ffi::access_catalog_options(&ctx);
    let mut catalog = PrivilegeCatalogWire { ctx, options };
    let result = PrivilegeChange::bind(statement, &mut catalog, max_name_len);
    let mask = match &result {
        Ok(Some(change)) => change
            .selection
            .privileges
            .iter()
            .fold(0, |mask, privilege| {
                mask | ffi::encode_access_privilege(*privilege, access_scope(change.target.scope))
            }),
        _ => 0,
    };
    Box::new(PrivilegeChangeBinding { result, mask })
}

impl PrivilegeChangeBinding {
    fn command(&self) -> Option<&PrivilegeChange> {
        self.result.as_ref().ok().and_then(Option::as_ref)
    }

    fn privilege_bind_status(&self) -> ffi::PrivilegeBindStatus {
        use ffi::PrivilegeBindStatus as Status;
        use PrivilegeBindError::*;
        match &self.result {
            Ok(Some(request)) => match &request.action {
                Action::Grant { .. } => Status::Grant,
                Action::Revoke {
                    missing: Some(_), ..
                } => Status::RevokeWarning,
                Action::Revoke { .. } => Status::Revoke,
            },
            Ok(None) => Status::WrongStatement,
            Err(Catalog(_)) => Status::CatalogError,
            Err(QualifiedWildcard) => Status::QualifiedWildcard,
            Err(InvalidPrivilege) => Status::InvalidPrivilege,
            Err(DbScope) => Status::DbScope,
            Err(ObjectScope) => Status::ObjectScope,
            Err(MissingTable(_)) => Status::MissingTable,
            Err(LongName(_)) => Status::LongName,
            Err(EmptyName(_)) => Status::EmptyName,
            Err(InvalidHash) => Status::InvalidHash,
            Err(UnknownRevokeMember(_)) => Status::UnknownRevokeMember,
            Err(RevokeRootGlobally) => Status::RevokeRootGlobally,
        }
    }

    fn privilege_bind_code(&self) -> i32 {
        match self.result {
            Err(PrivilegeBindError::Catalog(code)) => code,
            _ => ERR_UNEXPECTED,
        }
    }

    fn privilege_error_detail(&self) -> ffi::AccessNameFact {
        use PrivilegeBindError::*;
        let (database, name): (&[u8], &[u8]) = match &self.result {
            Err(MissingTable(names)) => (&names.database, &names.object),
            Err(LongName(name)) | Err(EmptyName(name)) => (&[], name),
            Err(UnknownRevokeMember(account)) => (&account.host, &account.name),
            Ok(Some(PrivilegeChange {
                action:
                    Action::Revoke {
                        missing: Some(account),
                        ..
                    },
                ..
            })) => (&account.host, &account.name),
            _ => (&[], &[]),
        };
        ffi::AccessNameFact {
            code: 0,
            database: database.to_vec(),
            name: name.to_vec(),
        }
    }

    fn access_scope(&self) -> ffi::AccessScope {
        self.command()
            .map_or(ffi::AccessScope::Global, |c| access_scope(c.target.scope))
    }

    fn access_object(&self) -> ffi::AccessObject {
        self.command().map_or(ffi::AccessObject::Invalid, |c| {
            access_object(c.target.object.kind)
        })
    }

    fn access_database(&self) -> &[u8] {
        self.command().map_or(&[], |c| &c.target.names.database)
    }

    fn access_name(&self) -> &[u8] {
        self.command().map_or(&[], |c| &c.target.names.object)
    }

    fn access_mask(&self) -> i64 {
        self.mask
    }

    fn access_column_count(&self) -> usize {
        self.command().map_or(0, |c| c.selection.columns.len())
    }

    fn access_column(&self, index: usize) -> &[u8] {
        self.command()
            .and_then(|c| c.selection.columns.get(index))
            .map_or(&[], |c| &c.name)
    }

    fn access_column_mask(&self, index: usize) -> i64 {
        self.command()
            .and_then(|c| c.selection.columns.get(index))
            .map_or(0, |c| {
                ffi::encode_access_privilege(c.privilege, ffi::AccessScope::Table)
            })
    }

    fn access_create_user_privilege(&self) -> bool {
        matches!(
            self.command().map(|c| &c.action),
            Some(Action::Grant {
                requires_create_user: true,
                ..
            })
        )
    }

    fn access_revoke_all(&self) -> bool {
        matches!(
            self.command().map(|c| &c.action),
            Some(Action::Revoke { all: true, .. })
        )
    }

    fn access_revoked_members(&self) -> &[u64] {
        match self.command().map(|c| &c.action) {
            Some(Action::Revoke { members, .. }) => members,
            _ => &[],
        }
    }

    fn execute_privilege_change(&self, ctx: &ffi::ObExecContext, ddl_sql: &[u8]) -> i32 {
        match self.command() {
            Some(command) => command
                .execute(&mut PrivilegeExecutionWire {
                    ctx,
                    ddl_sql,
                    mask: self.mask,
                })
                .err()
                .unwrap_or(0),
            _ => ERR_UNEXPECTED,
        }
    }
}

struct RoleCatalogWire<'a>(Pin<&'a mut ffi::ObResolverParams>);

fn role_lookup<T>(
    fact: ffi::RoleCatalogEntry,
    found: impl FnOnce(RoleAccount, Vec<u64>) -> T,
) -> Result<RoleLookup<T>, i32> {
    service_result(fact.code)?;
    let account = Account {
        name: fact.name.into_boxed_slice(),
        host: fact.host.into_boxed_slice(),
    };
    match fact.state {
        ffi::RoleCatalogState::Found => Ok(RoleLookup::Found(found(
            RoleAccount {
                id: fact.id,
                account,
            },
            fact.granted,
        ))),
        ffi::RoleCatalogState::Missing => Ok(RoleLookup::Missing(account)),
        ffi::RoleCatalogState::Empty => Ok(RoleLookup::Empty(account)),
        _ => Err(ERR_UNEXPECTED),
    }
}

fn member_roles(fact: ffi::RoleCatalogEntry) -> Result<RoleLookup<MemberRoles>, i32> {
    role_lookup(fact, |member, granted| MemberRoles { member, granted })
}

fn role_account(fact: ffi::RoleCatalogEntry) -> Result<RoleLookup<RoleAccount>, i32> {
    role_lookup(fact, |role, _| role)
}

fn role_diagnostic(account: Option<&Account>, member: Option<&Account>) -> ffi::RoleDiagnostic {
    ffi::RoleDiagnostic {
        name: account.map_or_else(Vec::new, |account| account.name.to_vec()),
        host: account.map_or_else(Vec::new, |account| account.host.to_vec()),
        member_name: member.map_or_else(Vec::new, |member| member.name.to_vec()),
        member_host: member.map_or_else(Vec::new, |member| member.host.to_vec()),
    }
}

impl RoleCatalog for RoleCatalogWire<'_> {
    type Error = i32;

    fn actor(&self) -> u64 {
        ffi::role_activation_actor(&self.0)
    }

    fn session_member(&mut self) -> Result<MemberRoles, i32> {
        match member_roles(ffi::read_role_session_member(&self.0))? {
            RoleLookup::Found(member) => Ok(member),
            _ => Err(ERR_UNEXPECTED),
        }
    }

    fn default_member(
        &mut self,
        spec: &Node,
        alter_user: bool,
    ) -> Result<RoleLookup<MemberRoles>, i32> {
        member_roles(ffi::lookup_default_role_member(
            self.0.as_mut(),
            spec,
            alter_user,
        ))
    }

    fn role(&mut self, spec: &Node) -> Result<RoleLookup<RoleAccount>, i32> {
        role_account(ffi::lookup_activation_role(self.0.as_mut(), spec))
    }

    fn check_default_role_privilege(&mut self, external: bool) -> Result<(), i32> {
        service_result(ffi::check_default_role_authorization(
            self.0.as_mut(),
            external,
        ))
    }
}

struct RoleCommandWire<'a> {
    ctx: &'a ffi::ObExecContext,
    ddl_sql: &'a [u8],
}

impl RoleActivationService for RoleCommandWire<'_> {
    type Error = i32;

    fn session_roles(&mut self) -> Result<Vec<SessionRole>, i32> {
        let result = ffi::read_session_role_defaults(self.ctx);
        service_result(result.code)?;
        Ok(result
            .roles
            .into_iter()
            .map(|role| SessionRole {
                id: role.id,
                default_enabled: role.default_enabled,
            })
            .collect())
    }

    fn set_session_roles(&mut self, roles: &[u64]) -> Result<(), i32> {
        service_result(ffi::use_session_roles(self.ctx, roles))
    }

    fn set_default_roles(
        &mut self,
        members: &[u64],
        selection: sql_parser::RoleSelection,
        roles: &[u64],
    ) -> Result<(), i32> {
        use ffi::DefaultRoleSelection as WireSelection;
        use sql_parser::RoleSelection;
        let selection = match selection {
            RoleSelection::All => WireSelection::All,
            RoleSelection::None => WireSelection::None,
            RoleSelection::Listed => WireSelection::Listed,
            _ => return Err(ERR_UNEXPECTED),
        };
        service_result(ffi::write_default_roles(
            self.ctx,
            members,
            selection,
            roles,
            self.ddl_sql,
        ))
    }
}

struct RoleActivationBinding(Result<Option<RoleActivation>, RoleActivationError<i32>>);

fn bind_role_activation(
    statement: &Node,
    ctx: Pin<&mut ffi::ObResolverParams>,
) -> Box<RoleActivationBinding> {
    Box::new(RoleActivationBinding(RoleActivation::bind(
        statement,
        &mut RoleCatalogWire(ctx),
    )))
}

impl RoleActivationBinding {
    fn role_activation_status(&self) -> ffi::RoleActivationStatus {
        use ffi::RoleActivationStatus as Status;
        use RoleActivationError::*;
        match &self.0 {
            Ok(Some(_)) => Status::Bound,
            Ok(None) => Status::WrongStatement,
            Err(Catalog(_)) => Status::CatalogError,
            Err(UnknownAccount(_)) => Status::UnknownAccount,
            Err(MissingMember(_)) => Status::MissingMember,
            Err(MissingRole(_)) => Status::MissingRole,
            Err(MissingSessionRole(_)) => Status::MissingSessionRole,
            Err(RoleNotGranted { .. }) => Status::RoleNotGranted,
        }
    }

    fn role_activation_code(&self) -> i32 {
        match self.0 {
            Err(RoleActivationError::Catalog(code)) => code,
            _ => ERR_UNEXPECTED,
        }
    }

    fn role_activation_diagnostic(&self) -> ffi::RoleDiagnostic {
        use RoleActivationError::*;
        let (account, member) = match &self.0 {
            Err(
                UnknownAccount(account)
                | MissingMember(account)
                | MissingRole(account)
                | MissingSessionRole(account),
            ) => (Some(account), None),
            Err(RoleNotGranted { role, member }) => (Some(role), Some(member)),
            _ => (None, None),
        };
        role_diagnostic(account, member)
    }

    fn session_role_activation(&self) -> bool {
        matches!(&self.0, Ok(Some(request)) if matches!(request.scope, ActivationScope::Session))
    }

    fn execute_role_activation(&self, ctx: &ffi::ObExecContext, ddl_sql: &[u8]) -> i32 {
        match &self.0 {
            Ok(Some(request)) => request
                .execute(&mut RoleCommandWire { ctx, ddl_sql })
                .err()
                .unwrap_or(0),
            _ => ERR_UNEXPECTED,
        }
    }
}

impl MembershipCatalog for RoleCatalogWire<'_> {
    type Error = i32;

    fn member_names(&mut self, nodes: &[Node]) -> Result<Vec<Account>, i32> {
        nodes
            .iter()
            .map(|spec| {
                let account = ffi::resolve_membership_member(self.0.as_mut(), spec);
                service_result(account.code)?;
                Ok(Account {
                    name: account.name.into_boxed_slice(),
                    host: account.host.into_boxed_slice(),
                })
            })
            .collect()
    }

    fn grant_member(&mut self, name: &Account) -> Result<Option<u64>, i32> {
        let fact = ffi::lookup_membership_member(self.0.as_mut(), bound_account(name), false);
        service_result(fact.code)?;
        Ok(fact.found.then_some(fact.id))
    }

    fn revoke_member(&mut self, name: &Account) -> Result<Option<u64>, i32> {
        let fact = ffi::lookup_membership_member(self.0.as_mut(), bound_account(name), true);
        service_result(fact.code)?;
        Ok(fact.found.then_some(fact.id))
    }

    fn role(&mut self, spec: &Node) -> Result<RoleLookup<RoleAccount>, i32> {
        role_account(ffi::lookup_membership_role(self.0.as_mut(), spec))
    }

    fn revoke_role_limit(&self) -> usize {
        ffi::revoke_role_limit()
    }

    fn require_sql_context(&mut self) -> Result<(), i32> {
        service_result(ffi::require_membership_context(self.0.as_mut()))
    }

    fn authorize(&mut self, roles: &[u64]) -> Result<(), i32> {
        service_result(ffi::authorize_role_membership(self.0.as_mut(), roles))
    }
}

impl MembershipService for RoleCommandWire<'_> {
    type Error = i32;

    fn grant_roles(
        &mut self,
        roles: &[Account],
        members: &[Account],
        admin_option: bool,
    ) -> Result<(), i32> {
        let roles: Vec<_> = roles.iter().map(bound_account).collect();
        let members: Vec<_> = members.iter().map(bound_account).collect();
        service_result(ffi::grant_role_membership(
            self.ctx,
            &roles,
            &members,
            admin_option,
            self.ddl_sql,
        ))
    }

    fn revoke_roles(&mut self, roles: &[u64], member: u64) -> Result<(), i32> {
        service_result(ffi::revoke_role_membership(
            self.ctx,
            roles,
            member,
            self.ddl_sql,
        ))
    }
}

struct RoleMembershipBinding(Result<Option<MembershipChange>, MembershipError<i32>>);

fn bind_role_membership(
    statement: &Node,
    ctx: Pin<&mut ffi::ObResolverParams>,
) -> Box<RoleMembershipBinding> {
    Box::new(RoleMembershipBinding(MembershipChange::bind(
        statement,
        &mut RoleCatalogWire(ctx),
    )))
}

impl RoleMembershipBinding {
    fn role_membership_status(&self) -> ffi::RoleMembershipStatus {
        use ffi::RoleMembershipStatus as Status;
        use MembershipError::*;
        match &self.0 {
            Ok(Some(MembershipChange::WarnUnknown(_))) => Status::WarnUnknown,
            Ok(Some(_)) => Status::Bound,
            Ok(None) => Status::WrongStatement,
            Err(Catalog(_)) => Status::CatalogError,
            Err(UnknownAccount(_)) => Status::UnknownAccount,
            Err(Circular { .. }) => Status::Circular,
            Err(EmptyRoles) => Status::EmptyRoles,
            Err(RoleListFull) => Status::RoleListFull,
        }
    }

    fn role_membership_code(&self) -> i32 {
        match self.0 {
            Err(MembershipError::Catalog(code)) => code,
            _ => ERR_UNEXPECTED,
        }
    }

    fn role_membership_diagnostic(&self) -> ffi::RoleDiagnostic {
        match &self.0 {
            Err(MembershipError::UnknownAccount(account))
            | Ok(Some(MembershipChange::WarnUnknown(account))) => {
                role_diagnostic(Some(account), None)
            }
            Err(MembershipError::Circular { role, member }) => {
                role_diagnostic(Some(role), Some(member))
            }
            _ => role_diagnostic(None, None),
        }
    }

    fn execute_role_membership(&self, ctx: &ffi::ObExecContext, ddl_sql: &[u8]) -> i32 {
        match &self.0 {
            Ok(Some(request)) => request
                .execute(&mut RoleCommandWire { ctx, ddl_sql })
                .err()
                .unwrap_or(0),
            _ => ERR_UNEXPECTED,
        }
    }
}

struct PasswordCatalogWire<'a>(Pin<&'a mut ffi::ObResolverParams>);

impl PasswordCatalog for PasswordCatalogWire<'_> {
    type Error = i32;

    fn normalize(&mut self, account: &Node) -> Result<Account, i32> {
        let fact = ffi::resolve_password_account(self.0.as_mut(), account);
        service_result(fact.code)?;
        Ok(Account {
            name: fact.name.into_boxed_slice(),
            host: fact.host.into_boxed_slice(),
        })
    }

    fn active_account(&mut self) -> Result<Account, i32> {
        let fact = ffi::read_password_actor(&self.0);
        service_result(fact.code)?;
        Ok(Account {
            name: fact.name.into_boxed_slice(),
            host: fact.host.into_boxed_slice(),
        })
    }

    fn check_target(&mut self, account: &Account) -> Result<(), i32> {
        service_result(ffi::check_password_target(
            self.0.as_mut(),
            bound_account(account),
        ))
    }

    fn check_password(&mut self, password: &[u8]) -> Result<(), i32> {
        service_result(ffi::check_account_password(self.0.as_mut(), password))
    }
}

struct PasswordWriteWire<'a>(&'a ffi::ObExecContext);

impl PasswordService for PasswordWriteWire<'_> {
    type Error = i32;

    fn write(&mut self, change: &PasswordChange) -> PasswordWriteResult<i32> {
        let limits = &change.limits;
        let write = ffi::write_account_password(
            self.0,
            ffi::PasswordUpdate {
                account: bound_account(&change.account),
                password: &change.password,
                tls: user_tls_input(&change.tls),
                connections_per_hour: limits.connections_per_hour.map_or(u64::MAX, u64::from),
                user_connections: limits.user_connections.map_or(u64::MAX, u64::from),
                modifies_limits: limits.connections_per_hour.is_some()
                    || limits.user_connections.is_some(),
            },
        );
        if write.code == 0 {
            PasswordWriteResult::Applied
        } else if write.encoding_failed {
            PasswordWriteResult::EncodingError(write.code)
        } else {
            PasswordWriteResult::ServiceError(write.code)
        }
    }

    fn clear_expiration_for_session(&mut self, username: &[u8]) {
        ffi::clear_password_expiration(self.0, username);
    }
}

struct PasswordChangeBinding(Result<Option<PasswordChange>, PasswordBindError<i32>>);

fn bind_password_change(
    statement: &Node,
    ctx: Pin<&mut ffi::ObResolverParams>,
) -> Box<PasswordChangeBinding> {
    Box::new(PasswordChangeBinding(PasswordChange::bind(
        statement,
        &mut PasswordCatalogWire(ctx),
    )))
}

impl PasswordChangeBinding {
    fn password_status(&self) -> ffi::UserCreationStatus {
        use ffi::UserCreationStatus as Status;
        use sql_parser::TlsField;
        match &self.0 {
            Ok(Some(_)) => Status::Bound,
            Ok(None) => Status::WrongStatement,
            Err(PasswordBindError::Catalog(_)) => Status::CatalogError,
            Err(PasswordBindError::InvalidLimit(LimitKind::ConnectionsPerHour)) => {
                Status::InvalidHourlyLimit
            }
            Err(PasswordBindError::InvalidLimit(LimitKind::UserConnections)) => {
                Status::InvalidUserLimit
            }
            Err(PasswordBindError::EmptyName) => Status::EmptyName,
            Err(PasswordBindError::DuplicateTls(TlsField::Cipher)) => Status::DuplicateCipher,
            Err(PasswordBindError::DuplicateTls(TlsField::Issuer)) => Status::DuplicateIssuer,
            Err(PasswordBindError::DuplicateTls(TlsField::Subject)) => Status::DuplicateSubject,
            Err(PasswordBindError::DuplicateTls(_)) => Status::WrongStatement,
        }
    }

    fn password_catalog_code(&self) -> i32 {
        match self.0 {
            Err(PasswordBindError::Catalog(code)) => code,
            _ => ERR_UNEXPECTED,
        }
    }

    fn password_for_current_account(&self) -> bool {
        matches!(&self.0, Ok(Some(command)) if command.current_account_only)
    }

    fn execute_password_change(&self, ctx: &ffi::ObExecContext) -> i32 {
        match &self.0 {
            Ok(Some(command)) => command
                .execute(&mut PasswordWriteWire(ctx))
                .err()
                .unwrap_or(0),
            _ => ERR_UNEXPECTED,
        }
    }
}

fn new_user_input(user: &NewUser) -> ffi::NewUserInput<'_> {
    let (password, encrypt) = match &user.credential {
        Credential::Absent => (&[][..], false),
        Credential::Plaintext(text) => (text.as_ref(), true),
        Credential::Encoded(text) => (text.as_ref(), false),
    };
    ffi::NewUserInput {
        account: bound_account(&user.account),
        password,
        encrypt,
    }
}

struct UserCreationWriter<'a> {
    execution: &'a ffi::ObExecContext,
    ddl_sql: &'a [u8],
}

impl UserCreationService for UserCreationWriter<'_> {
    type Error = i32;

    fn create(&mut self, request: &UserCreation) -> Result<AccountWrite<i32>, i32> {
        let users: Vec<_> = request.accounts.iter().map(new_user_input).collect();
        let write = ffi::create_login_accounts(
            self.execution,
            &users,
            user_tls_input(&request.tls),
            ffi::UserConnectionLimits {
                connections_per_hour: request.limits.connections_per_hour.unwrap_or_default(),
                user_connections: request.limits.user_connections.unwrap_or_default(),
            },
            request.if_not_exists,
            self.ddl_sql,
        );
        service_result(write.adapter_code)?;
        Ok(AccountWrite {
            outcome: service_result(write.service_code),
            failed: write.failed,
        })
    }
}

struct UserCreationBinding(Result<Option<UserCreation>, UserCreationError<i32>>);

fn bind_create_user(
    statement: &Node,
    ctx: Pin<&mut ffi::ObResolverParams>,
    max_name_len: usize,
) -> Box<UserCreationBinding> {
    Box::new(UserCreationBinding(UserCreation::bind(
        statement,
        &mut UserCreationCatalog(ctx),
        max_name_len,
    )))
}

impl UserCreationBinding {
    fn user_creation_status(&self) -> ffi::UserCreationStatus {
        use ffi::UserCreationStatus as Status;
        use sql_parser::TlsField;
        use UserCreationError::*;
        match &self.0 {
            Ok(Some(_)) => Status::Bound,
            Ok(None) => Status::WrongStatement,
            Err(Service(_)) => Status::CatalogError,
            Err(InvalidLimit(LimitKind::ConnectionsPerHour)) => Status::InvalidHourlyLimit,
            Err(InvalidLimit(LimitKind::UserConnections)) => Status::InvalidUserLimit,
            Err(EmptyName(_)) => Status::EmptyName,
            Err(InvalidHash) => Status::InvalidHash,
            Err(LongName(_)) => Status::LongName,
            Err(DuplicateTls(TlsField::Cipher)) => Status::DuplicateCipher,
            Err(DuplicateTls(TlsField::Issuer)) => Status::DuplicateIssuer,
            Err(DuplicateTls(TlsField::Subject)) => Status::DuplicateSubject,
            Err(DuplicateTls(_)) => Status::WrongStatement,
        }
    }

    fn user_creation_code(&self) -> i32 {
        match self.0 {
            Err(UserCreationError::Service(code)) => code,
            _ => ERR_UNEXPECTED,
        }
    }

    fn user_creation_detail(&self) -> &[u8] {
        match &self.0 {
            Err(UserCreationError::EmptyName(host)) => host,
            Err(UserCreationError::LongName(name)) => name,
            _ => &[],
        }
    }

    fn execute_create_user(
        &self,
        execution: &ffi::ObExecContext,
        ddl_sql: &[u8],
    ) -> ffi::AccountMutationResult {
        use ffi::AccountMutationStatus as Status;
        let mut result = ffi::AccountMutationResult {
            status: Status::Unexpected,
            service_code: 0,
            detail: Vec::new(),
            warnings: Vec::new(),
        };
        if let Ok(Some(request)) = &self.0 {
            result.status = match request.execute(&mut UserCreationWriter { execution, ddl_sql }) {
                Ok(()) => Status::Done,
                Err(AccountMutationError::Service(code)) => {
                    result.service_code = code;
                    Status::CatalogError
                }
                Err(AccountMutationError::InvalidFailureIndex) => Status::InvalidArgument,
                Err(AccountMutationError::Failed(message)) => {
                    result.detail = message;
                    Status::AccountFailure
                }
            };
        }
        result
    }
}
