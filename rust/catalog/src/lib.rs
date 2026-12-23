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

use catalog_types::native_table::VersionedColumns;
use catalog_storage::{Edit, View};
use storage_row::TabletId;
use std::num::NonZeroU64;

pub use edit::{NativeExtension, NATIVE_EXTENSIONS, unique_index_name, RangeSpec, RoleDefinition, RoleOptions, MemberOptions, MembershipChange, MembershipNotice, MembershipRequest, GrantWarning, PrivilegeChange, SequenceAccess, AclKind, ColumnAccess};
mod bootstrap;
pub use bootstrap::UnloggedRelation;
mod cache;
mod integrity;
#[cfg(test)]
mod races;
pub use cache::Cache;
mod dependency;
pub use dependency::ObjectAddress;
use dependency::{DependencyEdge, DependencyKind};
mod directory;
mod temporary;
pub use temporary::TemporaryNamespace;
use temporary::temporary_schema;
mod settings;
pub use settings::LoginDefaults;
pub use directory::{AdmissionGuard, Connection, Directory};
pub mod partition;
mod descriptor;
pub use descriptor::{is_system_column, CMIN_COLUMN, CMAX_COLUMN, ROWID_ATTRIBUTE, ROWID_COLUMN, ROWID_NAME, TABLE_OID_COLUMN, TABLE_OID_NAME, XMAX_COLUMN, XMIN_COLUMN, XMIN_NAME};
mod edit;
mod records;
pub use records::{AggregateFinalModify, TypeDefinition};
pub const RELATION_CATALOG: Oid = <records::Class as records::Record>::DEF.oid;
mod opclass;
pub use opclass::{IndexAccess, IndexMethod, RECORD_IMAGE_OPS, TEXT_PATTERN_OPS};
mod resolve;
pub use resolve::{BlockFunction, ILiteralOutput, Resolver, SearchPath, ResolvedRelation, ScanDefinition, ScanSource};
mod storage;
use records::*;
use storage::*;

pub use edit::{
    ForeignObject, DomainCheck, DomainValidation, SchemaObject, SupportDefinition, SupportKind, PublicationOptions, PublicationTable,
    AffectedExpressions, RevisionDependencies, AttributeEdit, AttributeOperation, FamilyChange, OperatorClassDefinition, OperatorOptions, CatalogEdit, CheckInheritance, CommentTarget, NewRelation,
    take_clustered_primary, ClusterEdit, ColumnTarget, ConstraintTarget, ValidationTarget, DatabaseDrop, DependencyClosure, DropBehavior,
    FunctionChange, FunctionDefinition, AggregateSpec, TransitionSpec, IndexBuild, PartitionKeyRebuild, InheritedCheck, InlineIndex, ReplicaIdentity, CopiedCheck, LikeOptions, Parents, TableCopy, LockedTree, PartitionEdit,
    PersistenceChange, RecordChange, RecordIndexes, TruncateTargets, MaintenanceTarget, StatisticsSample, StatisticsDefinition, StoredCheck, StoredIndex, StoredStatistics, TableChange,
    RelationOption, AttributeSetting, AttributeChange, AttributeColumn, TableDefinition, TableEdit, ViewChange,
};
mod relation;
mod sequence;
pub use sequence::{SequenceCounter, SequenceSession, SEQUENCE_FIELDS};
mod index_keys;
mod foreign_key;
pub use foreign_key::{ConstraintTiming, ForeignKey, ForeignKeySpec, ReferenceAction, ReferenceEvents, ReferenceFailure};
pub use index_keys::{ColumnKey, InferenceKey, IndexExpression, IndexPart, compile_index_predicate, compile_parts};
mod rule;
pub use rule::{StatementAction, StatementRule, ViewRule, RuleOutput, ImageExpression, InsertField, InsertProjection, RowRule, RuleTarget, RuleStep, RuleInsert, RuleUpdate, RulePath};
mod view;
pub use view::{SystemView, ViewCheckOption, ViewColumn, ViewMapping};
pub use catalog_types::Oid;
pub use relation::{PolicyCheck, PolicyDecision, Index, IndexDescriptor, LogicalIndex, Relation, RelationDescriptor, TriggerChange, TriggerDefinition, TriggerDescriptor, TriggerEvent, TriggerProgram, TriggerTiming};
mod expression;
pub use expression::{Check, CheckState, RowExpressionCompiler};

/// A user-visible dependency. Internal members are represented by their
/// owner, so the immediate reference may differ from the original DROP root.
#[derive(Debug)]
pub struct Dependent {
    pub object: String,
    pub via: Option<String>,
}

impl From<String> for Dependent {
    fn from(object: String) -> Self {
        Self { object, via: None }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("catalog transaction failure: {0}")]
    Transaction(#[source] error::transaction::Failure),
    #[error("catalog storage failure: {0}")]
    Storage(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("type \"{0}\" already exists")]
    TypeExists(String),
    #[error("function \"{0}\" already exists with same argument types")]
    FunctionExists(String),
    #[error(r#"function {0}({1}) already exists in schema "{2}""#)]
    FunctionNameConflict(String, String, String),
    #[error("cast from type {0} to type {1} already exists")]
    CastExists(String, String),
    #[error("must be owner of type {0} or type {1}")]
    CastOwnership(String, String),
    #[error("cannot drop {0} because it is required by the database system")]
    SystemCast(String),
    #[error("{0}")]
    InvalidCast(&'static str),
    #[error("cannot change {0} of existing function")]
    InvalidFunctionReplacement(&'static str),
    #[error("cannot change return type of existing function")]
    ChangedOutputColumns(String),
    #[error("cannot remove parameter defaults from existing function")]
    RemoveFunctionDefaults,
    #[error(r#"trigger "{0}" for relation "{1}" already exists"#)]
    TriggerExists(String, String),
    #[error(r#"trigger "{trigger}" prevents table "{table}" from becoming {kind}"#,
        kind = if *.partition { "a partition" } else { "an inheritance child" })]
    TransitionTriggerOnChild { trigger: String, table: String, partition: bool },
    #[error(r#"trigger "{0}" for table "{1}" does not exist"#)]
    MissingTrigger(String, String),
    #[error(r#"trigger "{0}" for relation "{1}" is an internal or a child trigger"#)]
    InheritedTrigger(String, String),
    #[error(r#"trigger "{0}" for relation "{1}" is a constraint trigger"#)]
    ReplaceConstraintTrigger(String, String),
    #[error(r#"cannot rename trigger "{0}" on table "{1}""#)]
    RenameChildTrigger(String, String, String),
    #[error("cannot drop trigger {0} on table {1} because trigger {0} on table {2} requires it")]
    DropChildTrigger(String, String, String),
    #[error(r#"permission denied: "{0}" is a system trigger"#)]
    SystemTrigger(String),
    #[error("function {0} must return type trigger")]
    InvalidTriggerFunction(String),
    #[error(r#"cannot {0} "{1}" because it is being used by active queries in this session"#)]
    ActiveRelation(&'static str, String),
    #[error(r#"cannot {0} "{1}" because it has pending trigger events"#)]
    PendingTriggers(&'static str, String),
    #[error("operator class \"{0}\" for access method \"{1}\" already exists")]
    OperatorClassExists(String, &'static str),
    #[error(r#"data type {0} has no default operator class for access method "{1}""#)]
    NoOperatorClass(&'static str, &'static str),
    #[error("type \"{0}\" does not exist")]
    TypeNotFound(String),
    #[error(r#"enum label "{0}" used more than once"#)]
    DuplicateEnumLabel(String),
    #[error(r#"invalid enum label "{0}""#)]
    InvalidEnumLabel(String),
    #[error(r#"enum label "{0}" already exists"#)]
    EnumLabelExists(String),
    #[error(r#""{0}" is not an existing enum label"#)]
    MissingEnumLabel(String),
    #[error("cannot drop {0} because other objects depend on it")]
    ObjectInUse(String, Vec<Dependent>),
    #[error("could not open relation with OID {0}")]
    CannotOpenRelation(Oid),
    #[error("invalid catalog")]
    InvalidCatalog,
    #[error("ALTER action {action} cannot be performed on relation \"{relation}\"")]
    UnsupportedAlter { action: &'static str, relation: String, kind: &'static str },
    #[error("invalid or overlapping partition bound")]
    InvalidPartition,
    #[error("{0}")]
    PartitionComparison(error::Error),
    #[error("circular inheritance not allowed")]
    InheritanceCycle { child: String, parent: String },
    #[error("relation \"{0}\" would be inherited from more than once")]
    RepeatedParent(String),
    #[error("relation \"{0}\" is not a parent of relation \"{1}\"")]
    NotParent(String, String),
    #[error("{0}")]
    InheritanceMismatch(String),
    #[error(r#"constraint "{constraint}" conflicts with {kind} constraint on child table "{table}""#)]
    InheritanceConflict { constraint: String, kind: &'static str, table: String },
    #[error(r#"constraint "{name}" conflicts with {kind} constraint on relation "{table}""#)]
    CheckConflict { name: String, kind: &'static str, table: String },
    #[error("constraint must be validated on child tables too")]
    OnlyConstraintValidation,
    #[error(r#"cannot create not-null constraint "{name}" on column "{column}" of table "{table}""#)]
    NotNullNameConflict { name: String, column: String, table: String, existing: String },
    #[error("{0}")]
    TypedTable(String),
    #[error("cannot alter type \"{0}\" because it is the type of a typed table")]
    TypedDependents(String),
    #[error("inherited column definitions are incompatible")]
    InvalidColumnDefinition,
    #[error(r#"column "{0}" inherits from generated column of different kind"#)]
    GenerationKind(String, bool),
    #[error(r#"column "{0}" inherits conflicting generation expressions"#)]
    GenerationConflict(String),
    #[error("cannot drop inherited column \"{0}\"")]
    InheritedColumn(String),
    #[error(r#"cannot inherit from temporary relation "{0}""#)]
    TemporaryParent(String),
    #[error(r#"cannot alter inherited column "{0}" of relation "{1}""#)]
    AlterInheritedColumn(String, String),
    #[error(r#"cannot alter inherited constraint "{0}" on relation "{1}""#)]
    AlterInheritedConstraint(String, String),
    #[error(r#"cannot rename inherited column "{0}""#)]
    RenameInheritedColumn(String),
    #[error(r#"inherited column "{0}" must be renamed in child tables too"#)]
    RenameColumnOnly(String),
    #[error("cannot drop inherited constraint \"{0}\" of relation \"{1}\"")]
    InheritedConstraint(String, String),
    #[error("cannot rename inherited constraint \"{0}\"")]
    RenameInheritedConstraint(String),
    #[error("inherited constraint \"{0}\" must be renamed in child tables too")]
    RenameConstraintOnly(String),
    #[error("{0}")]
    PartitionColumnMismatch(String),
    #[error("child table \"{child}\" has different collation for column \"{column}\"")]
    PartitionCollationMismatch { child: String, column: String },
    #[error("table \"{table}\" contains column \"{column}\" not found in parent \"{parent}\"")]
    ExtraPartitionColumn { table: String, column: String, parent: String },
    #[error("{0}")]
    PartitionMembership(String),
    #[error("{0}")]
    DetachConflict(String),
    #[error(r#"cannot complete detaching partition "{0}""#)]
    NoPendingDetach(String),
    #[error("{0}")]
    ForeignKeyPersistence(String),
    #[error("partition constraint would be violated by some row")]
    InvalidPartitionData(Oid),
    #[error("cannot {action} column \"{column}\" because it is part of the partition key of relation \"{relation}\"")]
    PartitionKeyChange { action: &'static str, column: String, relation: String },
    #[error("partition would overlap an existing partition")]
    PartitionOverlap(partition::Conflict),
    #[error("updated partition constraint for default partition would be violated by some row")]
    DefaultPartitionViolation(Oid),
    #[error("\"{0}\" is not partitioned")]
    NotPartitioned(String),
    #[error("cannot add NO INHERIT constraint to partitioned table \"{0}\"")]
    NonInheritableCheck(String),
    #[error("not-null constraints on partitioned tables cannot be NO INHERIT")]
    PartitionNotNull,
    #[error(r#"not-null constraint "{0}" on partitioned table "{1}" cannot be NO INHERIT"#)]
    PartitionNotNullChange(String, String),
    #[error("constraint must be added to child tables too")]
    OnlyPartitionConstraint,
    #[error(r#"cannot change NO INHERIT status of NOT NULL constraint "{0}" on relation "{1}""#)]
    NotNullInheritance(String, String),
    #[error(r#"incompatible NOT VALID constraint "{0}" on relation "{1}""#)]
    UnvalidatedNotNull(String, String),
    #[error(r#"cannot create primary key on column "{column}""#)]
    PrimaryNotNull { column: String, table: String, constraint: String, no_inherit: bool },
    #[error(r#"cannot change NO INHERIT status of NOT NULL constraint "{0}" on relation "{1}""#)]
    SetNotNullInheritance(String, String),
    #[error("cannot {action} a {child_kind} relation as partition of {parent_kind} relation \"{name}\"")]
    PartitionPersistence {
        action: &'static str,
        child_kind: &'static str,
        parent_kind: &'static str,
        name: String,
    },
    #[error("cannot change logged status of {kind} \"{name}\" because it is temporary")]
    TemporaryPersistence { kind: &'static str, name: String },
    #[error("row violates partition constraint")]
    PartitionViolation,
    #[error("no partition of relation \"{table}\" found for row")]
    NoPartition { relation: Oid, table: String, key: String, values: String },
    #[error("catalog identifier space exhausted")]
    IdExhausted,
    #[error("schema already exists")]
    SchemaExists,
    #[error("invalid enum definition")]
    InvalidEnumDefinition,
    #[error("schema does not exist")]
    SchemaNotFound,
    #[error("permission denied for schema")]
    ProtectedSchema,
    #[error(r#"permission denied to create "{0}.{1}""#)]
    ProtectedCreation(String, String),
    #[error("view definition is not supported")]
    UnsupportedView,
    #[error("WITH CHECK OPTION is supported only on automatically updatable views")]
    InvalidViewCheck(&'static str),
    #[error(r#"rule "{0}" for relation "{1}" already exists"#)]
    RuleExists(String, String),
    #[error(r#"rule "{0}" for relation "{1}" does not exist"#)]
    MissingRule(String, String),
    #[error("cannot drop columns from view")]
    DropViewColumns,
    #[error(r#"cannot change name of view column "{0}" to "{1}""#)]
    RenameViewColumn(String, String),
    #[error(r#"cannot change data type of view column "{0}" from {1} to {2}"#)]
    ChangeViewColumnType(String, String, String),
    #[error(r#"cannot change collation of view column "{0}" from "{1}" to "{2}""#)]
    ChangeViewColumnCollation(String, String, String),
    #[error(r#""{0}" is not a {1}"#)]
    WrongRelationKind(String, &'static str),
    #[error(r#""{name}" is not an index"#)]
    NotAnIndex { name: String, child: bool },
    #[error(r#"cannot attach index "{child}" as a partition of index "{parent}""#)]
    IndexAttachment { parent: String, child: String, detail: String, definition: bool },
    #[error("composite type {0} cannot be made a member of itself")]
    RecursiveType(String),
    #[error("column does not exist")]
    MissingColumn,
    #[error(r#"column "{0}" does not exist"#)]
    UndefinedColumn(String),
    #[error(r#"column "{0}" named in key does not exist"#)]
    MissingKeyColumn(String),
    #[error(r#"column "{column}" of relation "{table}" contains null values"#)]
    ExistingNull { schema: String, table: String, column: String },
    #[error(r#"could not create exclusion constraint "{name}""#)]
    GistBuildConflict {
        name: String, schema: String, table: String, columns: Vec<String>,
        first: Vec<String>, second: Vec<String>,
    },
    #[error(r#"could not create exclusion constraint "{name}""#)]
    ExclusionBuildConflict { name: String, schema: String, table: String, key: Option<Vec<(String, Option<Oid>, values::ScalarValue)>> },
    #[error(r#"could not create unique index "{name}""#)]
    IndexBuildConflict { name: String, schema: String, table: String, key: Option<Vec<(String, Option<Oid>, values::ScalarValue)>> },
    #[error(r#"column "{0}" of relation "{1}" does not exist"#)]
    UnknownAttribute(String, String),
    #[error(r#"column number {0} of relation "{1}" does not exist"#)]
    UnknownAttributeNumber(i16, String),
    #[error("cannot refer to non-index column by number")]
    NumberedTableColumn,
    #[error(r#"cannot alter statistics on non-expression column "{0}" of index "{1}""#)]
    IndexColumnStatistics(String, String),
    #[error(r#"cannot alter statistics on included column "{0}" of index "{1}""#)]
    IncludedColumnStatistics(String, String),
    #[error(r#"column "{0}" referenced in foreign key constraint does not exist"#)]
    MissingForeignColumn(String),
    #[error("system columns cannot be used in foreign keys")]
    ForeignSystemColumn,
    #[error(r#"constraint "{0}" of relation "{1}" is not a not-null constraint"#)]
    NotNullRequired(String, String),
    #[error(r#"column "{0}" referenced in ON DELETE SET action must be part of foreign key"#)]
    ForeignActionColumn(String),
    #[error(r#"there is no unique constraint matching given keys for referenced table "{0}""#)]
    InvalidForeignKey(String),
    #[error(r#"cannot use a deferrable {0} for referenced table "{1}""#)]
    DeferredReference(&'static str, String),
    #[error(r#"there is no primary key for referenced table "{0}""#)]
    MissingPrimaryKey(String),
    #[error("number of referencing and referenced columns for foreign key disagree")]
    ForeignKeyArity,
    #[error("invalid ON {0} action for foreign key constraint containing generated column")]
    GeneratedAction(&'static str),
    #[error("foreign key constraints on virtual generated columns are not supported")]
    VirtualForeignKey,
    #[error(r#"foreign key constraint "{constraint}" cannot be implemented"#)]
    IncompatibleForeignKey { constraint: String, columns: Box<(String, String, String, String)> },
    #[error(r#"insert or update on table "{table}" violates foreign key constraint "{constraint}""#)]
    MissingReference {
        schema: std::sync::Arc<str>,
        table: String,
        constraint: String,
        reason: Box<ReferenceFailure>,
    },
    #[error("tables can have at most {0} columns")]
    TooManyColumns(usize),
    #[error("cannot use generated column \"{0}\" in column generation expression")]
    GeneratedReference(String),
    #[error("cannot alter type of a column used by a generated column")]
    GeneratedDependency(String, String),
    #[error(r#"setval: value {value} is out of bounds for sequence "{name}" ({min}..{max})"#)]
    SequenceValue { name: String, value: i64, min: i64, max: i64 },
    #[error("nextval: reached {bound} value of sequence \"{name}\" ({limit})")]
    SequenceLimit { name: String, bound: &'static str, limit: i64 },
    #[error(r#"virtual generated column "{0}" cannot have a domain type"#)]
    VirtualDomain(String),
    #[error(r#"virtual generated column "{0}" cannot have a user-defined type"#)]
    VirtualType(String),
    #[error("indexes on virtual generated columns are not supported")]
    VirtualIndex,
    #[error("unique constraints on virtual generated columns are not supported")]
    VirtualUnique,
    #[error("primary keys on virtual generated columns are not supported")]
    VirtualPrimary,
    #[error("cannot create extended statistics on a single non-virtual column")]
    SingleStatisticsColumn,
    #[error("cannot have more than 8 columns in statistics")]
    StatisticsTooWide,
    #[error("duplicate {0} in statistics definition")]
    DuplicateStatisticsKey(&'static str),
    #[error("cannot specify statistics kinds when building univariate statistics")]
    UnivariateStatisticsKinds,
    #[error(r#"unrecognized statistics kind "{0}""#)]
    UnknownStatisticsKind(String),
    #[error("column already exists")]
    DuplicateColumn,
    #[error("cannot alter type of a column used by a view or rule")]
    ColumnUsedByView(String, String),
    #[error("cannot alter table \"{0}\" because {1} uses its row type")]
    RowTypeInUse(String, String),
    #[error("unexpected object depending on column: table {0}")]
    UnexpectedColumnDependent(String),
    #[error("cannot alter type \"{0}\" because {1} uses it")]
    CompositeTypeInUse(String, String),
    #[error("dependent objects still exist")]
    DependentObjects,
    #[error("cannot drop index {index} because constraint {constraint} on table {table} requires it")]
    ConstraintIndex { index: String, constraint: String, table: String },
    #[error("cannot drop index {0} because index {1} requires it")]
    DependentIndex(String, String),
    #[error(r#"cannot drop partitioned index "{0}" concurrently"#)]
    ConcurrentPartitionIndexDrop(String),
    #[error("database already exists")]
    DatabaseExists,
    #[error("tuple concurrently updated")]
    TupleUpdated,
    #[error("tuple concurrently deleted")]
    TupleDeleted,
    #[error("database does not exist")]
    DatabaseNotFound,
    #[error("role does not exist")]
    RoleNotFound,
    #[error("role {0} was concurrently dropped")]
    ConcurrentRoleDrop(Oid),
    #[error("role \"{0}\" already exists")]
    RoleExists(String),
    #[error(r#"role "{0}" cannot be dropped because some objects depend on it"#)]
    RoleDependencies(String, String),
    #[error("cannot drop role {0} because it is required by the database system")]
    PinnedRole(String),
    #[error("cannot {0} objects owned by role {1} because they are required by the database system")]
    PinnedOwnership(&'static str, String),
    #[error("cannot drop desired object(s) because other objects depend on them")]
    ObjectsInUse(Vec<Dependent>),
    #[error("only superuser can define a leakproof function")]
    LeakproofRequiresSuperuser,
    #[error("permission denied to {0}")]
    RolePermission(String, String),
    #[error("permission denied")]
    RoleCommentDenied(String),
    #[error("current user cannot be dropped")]
    DropCurrentUser,
    #[error(r#"must inherit privileges of role "{0}""#)]
    CannotGrantAs(String),
    #[error(r#"role "pg_database_owner" cannot have explicit members"#)]
    DatabaseOwnerTarget,
    #[error(r#"role "pg_database_owner" cannot be a member of any role"#)]
    DatabaseOwnerMember,
    #[error(r#"role "{0}" is a member of role "{1}""#)]
    MembershipCycle(String, String),
    #[error("ADMIN option cannot be granted back to your own grantor")]
    CircularAdminGrant,
    #[error(r#"unrecognized privilege type: "{0}""#)]
    InvalidRolePrivilege(String),
    #[error(r#"language "{0}" is not trusted"#)]
    UntrustedLanguage(String),
    #[error(r#"must be able to SET ROLE "{0}""#)]
    CannotSetRole(String),
    #[error(r#"foreign-data wrapper "{0}" has no handler"#)]
    MissingForeignHandler(String),
    #[error(r#"publication "{0}" already exists"#)]
    PublicationExists(String),
    #[error(r#"publication "{0}" does not exist"#)]
    PublicationNotFound(String),
    #[error(r#"{0} "{1}" already exists"#)]
    MemberExists(&'static str, String),
    #[error(r#"{0} "{1}" does not exist"#)]
    MissingMember(&'static str, String),
    #[error(r#"cannot use column list for relation "{0}.{1}" in publication "{2}""#)]
    PublicationColumnList(String, String, String),
    #[error(r#"{0} "{1}" is already member of publication "{2}""#)]
    DuplicatePublicationMember(&'static str, String, String),
    #[error("must be owner of {0} {1}")]
    NotOwner(&'static str, String),
    #[error("permission denied for sequence {0}")]
    SequencePermission(String),
    #[error("permission denied for {0} {1}")]
    RelationPermission(&'static str, String),
    #[error("permission denied for function {0}")]
    ReferencePermission(String, String),
    #[error("invalid privilege type {0} for {1}")]
    InvalidRelationPrivilege(&'static str, &'static str),
    #[error("cannot use IN SCHEMA clause when using GRANT/REVOKE ON {0}")]
    DefaultScope(String),
    #[error("large object {0} does not exist")]
    MissingLargeObject(u32),
    #[error("invalid large object offset or length")]
    InvalidLargeObjectRange,
    #[error("duplicate key value violates unique constraint \"pg_largeobject_metadata_oid_index\"")]
    DuplicateLargeObject,
    #[error("grant options can only be granted to roles")]
    PublicGrantOption,
    #[error("grant options cannot be granted back to your own grantor")]
    CircularGrant,
    #[error("dependent privileges exist")]
    DependentPrivileges,
    #[error("permission denied to {0}")]
    PermissionDenied(&'static str),
    #[error("table already exists")]
    TableExists,
    #[error("index already exists")]
    IndexExists,
    #[error(r#"relation "{0}" already exists"#)]
    DuplicateRelation(String),
    #[error(r#"column "{1}" of relation "{0}" already exists"#)]
    ColumnNameCollision(String, String),
    #[error("index does not exist")]
    IndexNotFound,
    #[error(r#"index "{0}" is already associated with a constraint"#)]
    IndexAlreadyOwned(String),
    #[error(r#""{0}" is not a unique index"#)]
    IndexNotUnique(String),
    #[error(r#"index "{0}" column number {1} does not have default sorting behavior"#)]
    IndexNonDefaultOrder(String, usize),
    #[error("primary keys cannot use NULLS NOT DISTINCT indexes")]
    PrimaryNullsNotDistinct,
    #[error("ALTER TABLE / ADD CONSTRAINT USING INDEX is not supported on partitioned tables")]
    PartitionedIndexAdoption,
    #[error(r#"index "{0}" for table "{1}" does not exist"#)]
    MissingTableIndex(String, String),
    #[error(r#""{0}" is not an index for table "{1}""#)]
    WrongTableIndex(String, String),
    #[error(r#"cannot cluster on partial index "{0}""#)]
    PartialClusterIndex(String),
    #[error(r#"there is no previously clustered index for table "{0}""#)]
    NoClusterIndex(String),
    #[error(r#"cannot use non-unique index "{0}" as replica identity"#)]
    ReplicaNotUnique(String),
    #[error(r#"cannot use {0} index "{1}" as replica identity"#)]
    InvalidReplicaIndex(&'static str, String),
    #[error(r#"index "{0}" cannot be used as replica identity because column "{1}" is nullable"#)]
    ReplicaNullable(String, String),
    #[error(r#"constraint "{0}" for domain "{1}" already exists"#)]
    DuplicateDomainConstraint(String, String),
    #[error(r#"constraint "{0}" of domain "{1}" does not exist"#)]
    DomainConstraintNotFound(String, String),
    #[error(r#"column "{0}" of table "{1}" contains values that violate the new constraint"#)]
    InvalidDomainData(String, String),
    #[error(r#"column "{0}" of table "{1}" contains null values"#)]
    NullDomainData(String, String),
    #[error(r#"constraint "{0}" for {1} {2} does not exist"#)]
    MissingCommentConstraint(String, &'static str, String),
    #[error(r#"constraint "{0}" of relation "{1}" does not exist"#)]
    MissingConstraint(String, String),
    #[error(r#"constraint "{0}" of relation "{1}" is not a foreign key constraint"#)]
    NotForeignKey(String, String),
    #[error(r#"cannot alter enforceability of constraint "{0}" of relation "{1}""#)]
    CannotChangeEnforcement(String, String),
    #[error("constraint must be altered on child tables too")]
    AlterConstraintChildren,
    #[error(r#"cannot mark inherited constraint "{0}" as NOT ENFORCED"#)]
    EnforcedParent(String, String),
    #[error(r#"constraint "{0}" conflicts with NOT VALID constraint on child table "{1}""#)]
    UnvalidatedChild(String, String),
    #[error("constraint does not exist")]
    ConstraintNotFound,
    #[error("row for relation \"{table}\" violates check constraint \"{constraint}\"")]
    CheckViolation { table: String, constraint: String },
    #[error("domain {domain} does not allow null values")]
    DomainNull { domain: String, schema: String },
    #[error(r#"value for domain {domain} violates check constraint "{constraint}""#)]
    DomainCheckViolation { schema: String, domain: String, constraint: String },
    #[error(r#"check constraint "{constraint}" of relation "{table}" is violated by some row"#)]
    InvalidCheckData { schema: String, table: String, constraint: String },
    #[error("cannot validate NOT ENFORCED constraint")]
    CheckNotEnforced,
    #[error(r#"cannot alter constraint "{name}" on relation "{table}""#)]
    DerivedForeignKey { name: String, table: String, root: Box<(String, String)> },
    #[error("multiple primary keys are not allowed")]
    MultiplePrimaryKeys,
    #[error(r#"multiple primary keys for table "{0}" are not allowed"#)]
    PartitionPrimaryConflict(String),
    #[error("primary key column must be not null")]
    RequiredByPrimaryKey,
    #[error(r#"column "{0}" is in a primary key"#)]
    PrimaryColumnRequired(String),
    #[error(r#"column "{0}" is in index used as replica identity"#)]
    ReplicaColumnRequired(String),
    #[error("constraint already exists")]
    ConstraintExists,
    #[error(r#"constraint "{0}" for relation "{1}" already exists"#)]
    DuplicateConstraint(String, String),
    #[error("cannot set privileges of array types")]
    ArrayPrivilege,
    #[error("cannot set privileges of multirange types")]
    MultirangePrivilege,
    #[error(r#"duplicate key value violates unique constraint "pg_type_typname_nsp_index""#)]
    ConflictingTypeName(String, Oid),
    #[error(r#"schema "{0}" does not exist"#)]
    MissingSchema(String),
    #[error(r#""{0}" is not a domain"#)]
    NotDomain(String),
    #[error("relation has the wrong type")]
    WrongObjectType,
    #[error("materialized view \"{0}\" has not been populated")]
    UnpopulatedView(String),
    #[error(r#"cannot match partition key to index on column "{0}" using non-equal operator "{1}""#)]
    PartitionKeyOperator(String, &'static str),
    #[error("unsupported {0} constraint with partition key definition")]
    PartitionKeyExpression(&'static str),
    #[error("{0} constraint on partitioned table must include all partitioning columns")]
    PartitionKeyMissing(&'static str, String, String),
    #[error("constraint operation is not supported")]
    UnsupportedConstraint,
    #[error("cannot truncate a table referenced in a foreign key constraint")]
    TruncateReferenced { referencing: String, referenced: String },
    #[error("sequence must have same owner as table it is linked to")]
    SequenceOwnership,
    #[error("cannot change persistence setting twice")]
    ConflictingPersistence,
    #[error(r#"table "{table}" being attached contains an identity column "{column}""#)]
    PartitionIdentity { table: String, column: String },
    #[error("cannot change ownership of identity sequence")]
    IdentitySequenceOwner { sequence: String, table: String },
    #[error("sequence must be in same schema as table it is linked to")]
    SequenceNamespace,
    #[error(r#"sequence cannot be owned by relation "{name}""#)]
    InvalidSequenceOwner { name: String, kind: &'static str },
    #[error(r#""{0}" is not a sequence"#)]
    NotSequence(String),
    #[error("{0}")]
    SequenceBounds(catalog_types::column_history::SequenceError),
    #[error("cannot truncate only a partitioned table")]
    TruncateOnlyParent,
    #[error("table does not exist")]
    TableNotFound,
}
impl From<error::Error> for Error {
    fn from(error: error::Error) -> Self {
        Self::Storage(error.into_boxed())
    }
}
impl From<std::num::TryFromIntError> for Error {
    fn from(_: std::num::TryFromIntError) -> Self {
        Self::InvalidCatalog
    }
}
type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy)]
pub struct ClusterCatalog;

#[derive(Clone, Copy)]
pub struct DatabaseCatalog<'a> {
    compiler: Option<RowExpressionCompiler>,
    cache: Option<&'a Cache>,
    db: DatabaseId,
}

pub const DEFAULT_DATABASE: &str = "test";
const PG_CATALOG: Oid = Oid(11);

pub use catalog_types::change::TableName;

/// The physical layout of a PostgreSQL base type. Fixed external values
/// are stored as bytes and converted only by their declared I/O routines.
pub enum BaseLayout {
    Like { storage: Oid, collatable: bool },
    Fixed { size: i16, alignment: char, modifiers: Option<(Oid, Oid)> },
}

#[derive(Clone)]
pub struct TypeIo {
    pub library: String,
    pub symbol: String,
    pub input: bool,
    pub size: i16,
}

fn check_name(name: &str) -> Result<()> {
    if name.is_empty() || name.as_bytes().contains(&0) {
        return Err(Error::InvalidCatalog);
    }
    Ok(())
}

#[derive(Clone)]
pub struct Table {
    index_owner: Option<String>,
    compiler: Option<RowExpressionCompiler>,
    name: String,
    primary_name: Option<String>,
    primary_index_oid: Option<Oid>,
    pub oid: Oid,
    pub tablet: TabletId,
    pub revision: NonZeroU64,
    schema: VersionedColumns,
    // DDL reindexing can build a descriptor without a live reader. Carry
    // resolved fields with the same catalog snapshot as the column types.
    record_types: Vec<(Oid, Vec<sql_types::SqlType>)>,
    pub indexes: Vec<Index>,
}

pub use catalog_types::change::RelationVersion;

impl Table {
    pub fn version(&self) -> RelationVersion {
        RelationVersion {
            oid: self.oid,
            revision: self.revision,
        }
    }

    pub fn schema(&self) -> &VersionedColumns {
        &self.schema
    }
    pub fn has_clustered_primary(&self) -> bool {
        self.primary_name.is_some()
    }

    pub fn tablets(&self) -> impl Iterator<Item = TabletId> + '_ {
        std::iter::once(self.tablet).chain(self.indexes.iter().map(|i| i.tablet))
    }
    fn next_revision(&self) -> Result<NonZeroU64> {
        self.revision.checked_add(1).ok_or(Error::InvalidCatalog)
    }
    pub fn write_target(&self) -> storage_row::WriteTarget {
        storage_row::WriteTarget {
            tablet: self.tablet,
            schema_version: Some(self.revision),
        }
    }
}

impl ClusterCatalog {
    pub fn database(&self, snapshot: &dyn View, name: &str) -> Result<DatabaseCatalog<'static>> {
        Ok(DatabaseCatalog {
            compiler: None,
            cache: None,
            db: self.shared(snapshot).database(name)?.db,
        })
    }
    fn shared<'s>(&self, snapshot: &'s dyn View) -> Reader<'s> {
        Reader {
            snapshot,
            db: GLOBAL,
            compiler: None,
            cache: None,
        }
    }
    pub fn database_exists(&self, snapshot: &dyn View, name: &str) -> Result<bool> {
        check_name(name)?;
        Ok(self.shared(snapshot).database_by_name(name)?.is_some())
    }
}

/// Collect scoped lock keys once while resolving an implicit SELECT.
/// The snapshot takes ownership of the buffer if all locks are available.
#[derive(Default)]
pub struct StatementReads {
    keys: Vec<NonZeroU64>,
}

impl StatementReads {
    pub fn record(&mut self, catalog: DatabaseCatalog<'_>, oid: Oid) -> Result<()> {
        self.keys.push(catalog.db.relation_lock(oid)?);
        Ok(())
    }

    pub fn into_keys(self) -> Vec<NonZeroU64> {
        self.keys
    }
}

impl Connection {
    pub fn catalog(&self) -> DatabaseCatalog<'_> {
        DatabaseCatalog {
            compiler: None,
            cache: None,
            db: self.db,
        }
    }
}

impl<'a> DatabaseCatalog<'a> {
    pub fn with_expression_compiler(mut self, compiler: RowExpressionCompiler) -> Self {
        self.compiler = Some(compiler);
        self
    }
    pub fn database_oid(self) -> Oid {
        Oid(self.db.0)
    }

    /// Resolve DDL against the selected database, without the session read cache.
    pub fn for_ddl(database: Oid) -> Self {
        Self { db: DatabaseId(database.0), cache: None, compiler: None }
    }

    /// Read-only lookups may share published entries. A transaction with
    /// private catalog writes opts out via the snapshot's cache generation.
    fn reader<'s>(&self, snapshot: &'s dyn View) -> Reader<'s>
    where
        'a: 's,
    {
        Reader { cache: self.cache, ..self.local(snapshot) }
    }

    fn local<'s>(&self, snapshot: &'s dyn View) -> Reader<'s>
    where
        'a: 's,
    {
        Reader {
            db: self.db,
            snapshot,
            compiler: self.compiler,
            cache: None,
        }
    }

    pub fn lock_relation(
        &self,
        tx: &dyn Edit,
        oid: Oid,
        mode: catalog_storage::ObjectLockMode,
        nowait: bool,
    ) -> Result<()> {
        let object = catalog_storage::LockObject {
            kind: catalog_storage::ObjectLockKind::Table,
            id: self.db.relation_lock(oid)?,
        };
        Ok(tx.lock(object, mode, nowait)?)
    }

    pub fn find_table<'n>(
        &self,
        snapshot: &dyn View,
        name: impl Into<TableName<'n>>,
    ) -> Result<Option<Table>> {
        self.resolver(snapshot)
            .relation(name.into())?
            .map(|relation| relation.table())
            .transpose()
    }
}
