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

use super::*;

pub struct ScanOptions {
    pub mode: SqlMode,
    pub parameterize: bool,
    pub filter_hints: bool,
    pub format: bool,
    pub batch_statement: bool,
    pub preserve_case: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LiteralKind {
    Integer,
    Unsigned,
    Decimal,
    Float,
    String,
    NationalString,
    Binary,
    Boolean,
    Null,
    Date,
    Time,
    Timestamp,
    Placeholder,
}

pub struct Literal {
    pub kind: LiteralKind,
    pub start: usize,
    pub end: usize,
    pub sql_offset: usize,
    pub value: u64,
    pub content_start: usize,
    pub content_end: usize,
    pub concatenated: bool,
    pub first_part_length: usize,
}

pub struct ValuesPosition {
    pub sql_offset: usize,
    pub literal_index: usize,
}

pub struct ScanResult {
    pub sql: Vec<u8>,
    pub literals: Vec<Literal>,
    pub literal_text: Vec<u8>,
    pub parameter_names: Vec<String>,
    pub ordinal_parameters: usize,
    pub values: Vec<ValuesPosition>,
    pub insert_values_offset: usize,
    pub error: String,
    pub error_offset: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TransactionAccess {
    Default,
    ReadOnly,
    ReadWrite,
}

pub struct ColumnReference {
    pub parts: Vec<String>,
    pub wildcard: bool,
}

pub struct ExpressionInfo {
    pub root_kind: NodeKind,
    pub cast_array: bool,
    pub function_name: String,
    pub qualified_function: bool,
    pub columns: Vec<ColumnReference>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExpressionRootFunction {
    JsonQuery,
    Builtin,
    Other,
}

pub struct StatementSplits {
    pub ends: Vec<usize>,
    pub failed: bool,
    pub error_kind: ParseErrorKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SearchOccurrence {
    Optional,
    Required,
    Excluded,
    Alternative,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AccountKind {
    Named,
    Current,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AccountNameForm {
    Identifier,
    String,
}

pub struct AccountIdentity<'a> {
    pub name: &'a [u8],
    pub host: &'a [u8],
    pub name_form: AccountNameForm,
    pub has_host: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AuthenticationKind {
    Absent,
    Plaintext,
    Encoded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RoleSelection {
    Listed,
    All,
    AllExcept,
    None,
    Default,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Privilege {
    Alter,
    Create,
    CreateUser,
    Delete,
    Drop,
    GrantOption,
    Insert,
    Update,
    Select,
    Index,
    CreateView,
    ShowView,
    ShowDatabases,
    Super,
    Process,
    File,
    ReplicationSlave,
    ReplicationClient,
    AlterSystem,
    Execute,
    AlterRoutine,
    CreateRoutine,
    Shutdown,
    Reload,
    LockTables,
    References,
    CreateRole,
    DropRole,
    Trigger,
    Read,
    Write,
    CreateAiModel,
    AlterAiModel,
    DropAiModel,
    AccessAiModel,
    Usage,
    All,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PrivilegeScope {
    Global,
    Database,
    Object,
    WildcardQualifiedObject,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PrivilegeObject {
    Unspecified,
    Table,
    Procedure,
    Function,
}

pub struct AccessOptions {
    pub if_exists: bool,
    pub if_not_exists: bool,
    pub grant_option: bool,
    pub admin_option: bool,
    pub ignore_unknown_user: bool,
}

pub struct AccountLimits<'a> {
    pub connections_per_hour: &'a [Node],
    pub user_connections: &'a [Node],
}

pub struct WeightStringDefinition<'a> {
    pub length: &'a [Node],
    pub binary: bool,
    pub levels: &'a [Node],
}

pub struct WeightStringLevel<'a> {
    pub numbers: &'a [Node],
    pub descending: bool,
    pub reverse: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TlsMode {
    Absent,
    None,
    Ssl,
    X509,
    Specified,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TlsField {
    Cipher,
    Issuer,
    Subject,
}

pub struct TlsOption<'a> {
    pub field: TlsField,
    pub value: &'a [u8],
}

pub struct TlsRequirement<'a> {
    pub mode: TlsMode,
    pub options: Vec<TlsOption<'a>>,
}

pub struct PrivilegeTarget {
    pub scope: PrivilegeScope,
    pub object: PrivilegeObject,
    pub explicit_database: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SetOperator {
    None,
    Union,
    UnionAll,
    Intersect,
    Except,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AliasForm {
    Absent,
    Identifier,
    String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SortDirection {
    Unspecified,
    Ascending,
    Descending,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NullPlacement {
    Default,
    First,
    Last,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InsertSource {
    Rows,
    Query,
    Assignments,
    AliasedRows,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JoinKind {
    Inner,
    Straight,
    Left,
    Right,
    Full,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JoinCondition {
    None,
    On,
    Using,
    Natural,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SampleMethod {
    Row,
    Block,
    Hybrid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SampleScope {
    All,
    Base,
    Incremental,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IndexHintKind {
    Use,
    Force,
    Ignore,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RoutineDataAccess {
    ContainsSql,
    NoSql,
    ReadsSqlData,
    ModifiesSqlData,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ViewCheck {
    None,
    Local,
    Cascaded,
}

pub struct ViewDefinition<'a> {
    pub relation: &'a Node,
    pub definer: &'a [Node],
    pub columns: &'a [Node],
    pub query: &'a Node,
    pub replace: bool,
    pub alter: bool,
    pub check: ViewCheck,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OutlineSource {
    None,
    Statement,
    SqlId,
}

pub struct OutlineDefinition<'a> {
    pub relation: &'a Node,
    pub format: bool,
    pub replace: bool,
    pub source: OutlineSource,
    pub has_target: bool,
    pub valid_hint: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TransactionIsolation {
    Default,
    ReadUncommitted,
    ReadCommitted,
    RepeatableRead,
    Serializable,
}

pub struct TransactionSetting {
    pub scope: VariableScope,
    pub access: TransactionAccess,
    pub isolation: TransactionIsolation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CacheKind {
    Plan,
    Procedure,
    PreparedStatement,
    Library,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SqlReferenceKind {
    Parameter,
    Column,
    Relation,
    Function,
    Projection,
    Into,
}

pub struct SqlReference<'a> {
    pub kind: SqlReferenceKind,
    pub node: &'a Node,
}

pub struct SqlSymbol<'a> {
    pub node: &'a Node,
    pub name: Vec<u8>,
}

pub struct SqlSymbolBinding<'a> {
    pub node: &'a Node,
    pub parameter: i64,
}

pub struct EmbeddedSql<'a> {
    pub parameters_match: bool,
    pub sql: Vec<u8>,
    pub route_sql: Vec<u8>,
    pub bindings: Vec<SqlReference<'a>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IntoKind {
    Absent,
    Variables,
    Outfile,
    Dumpfile,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LoadLocation {
    Server,
    Client,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LoadDuplicate {
    Stop,
    Ignore,
    Replace,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LoadFormatKind {
    FieldTerminated,
    Enclosed,
    OptionallyEnclosed,
    Escaped,
    LineStarting,
    LineTerminated,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AnalyzeAction {
    Gather,
    UpdateHistogram,
    DropHistogram,
}

pub struct AnalyzeDefinition<'a> {
    pub action: AnalyzeAction,
    pub relations: &'a [Node],
    pub columns: &'a [Node],
    pub bucket_count: &'a [Node],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TableSelectMode {
    None,
    Select,
    Ignore,
    Replace,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ColumnGeneration {
    None,
    Virtual,
    Stored,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ColumnPosition {
    None,
    First,
    Before,
    After,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PartitionKind {
    Hash,
    Key,
    Range,
    RangeColumns,
    List,
    ListColumns,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TableOrganization {
    Index,
    Heap,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TableRowFormat {
    Redundant,
    Compact,
    Dynamic,
    Compressed,
    Condensed,
}

pub struct JsonStorageDefinition<'a> {
    pub column: &'a Node,
    pub chunks: &'a [Node],
}

pub struct TableDefinition<'a> {
    pub relation: &'a Node,
    pub elements: &'a [Node],
    pub options: &'a [Node],
    pub hints: &'a [Node],
    pub temporary: bool,
    pub if_not_exists: bool,
    pub select_mode: TableSelectMode,
    pub has_partition: bool,
}

pub struct ColumnDefinition<'a> {
    pub name: &'a Node,
    pub data_type: &'a Node,
    pub attributes: &'a [Node],
    pub generation: ColumnGeneration,
    pub position: ColumnPosition,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IndexParserPropertyKind {
    MinTokenSize,
    MaxTokenSize,
    NgramTokenSize,
    MinNgramSize,
    MaxNgramSize,
    StopwordTable,
    DictTable,
    QuantifierTable,
    IkMode,
}

pub struct IndexParserProperty<'a> {
    pub kind: IndexParserPropertyKind,
    pub number: i64,
    pub text: &'a [u8],
}

pub struct VectorIndexParameter<'a> {
    pub name: &'a str,
    pub text: &'a [u8],
    pub integer: i64,
    pub number: bool,
}

pub struct LiteralReference<'a> {
    pub node: &'a Node,
}
