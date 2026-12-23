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

mod access;
mod batch;
mod block;
mod cursor;
pub use cursor::{CursorCommand, CursorMotion};
mod budget;
mod literal_context;
mod prefix;
mod ast;
mod command;
mod load_data;
mod select_into;
mod ddl;
mod defaults;
mod diagnostic;
mod embedded_sql;
pub mod expression;
// PEG adds framework arguments to rules with explicit parsing state.
#[allow(clippy::too_many_arguments)]
mod grammar;
mod inspect;
pub use inspect::embedded_sql_references;
mod lex;
mod unicode;
mod node;
pub mod numeric;
mod parser;
pub mod query;
pub mod routine;
mod scan;

pub use access::{
    AccountLockSyntax, AccountMutationInput, AccountMutationKind, AccountMutationSyntax, AccountPrincipal,
    CredentialSyntax, PasswordChangeSyntax, PrivilegeChangeSyntax, PrivilegeEntry, PrivilegeMutation,
    PrivilegeTargetSyntax, RoleActivationSyntax, RoleMembershipSyntax, UserCreationInput, UserCreationSyntax,
};
pub use ast::{
    AccessOptions, AccountIdentity, AccountKind, AccountLimits, AccountNameForm, AggregateQuantifier,
    AliasForm, AnalyzeAction, AnalyzeDefinition, AuthenticationKind, BatchCompression, BinaryNotation,
    BinaryOperator, CacheKind, ColumnDefinition, ColumnGeneration, ColumnPosition, ColumnReference,
    EmbeddedSql, ExpressionInfo, ExpressionLiteral, ExpressionRootFunction, FrameBound, FrameIntervalUnit,
    FrameUnit, FulltextMode, GeometryType, IndexHintKind, IndexParserProperty, IndexParserPropertyKind,
    InsertSource, IntoKind, JoinCondition, JoinKind, JsonColumnKind, JsonOptions, JsonResponse, JsonScalars,
    JsonStorageDefinition, JsonWrapper, Literal, LiteralKind, LiteralReference, LoadDuplicate,
    LoadFormatKind, LoadLocation, MembershipSource, NodeKind, NumericSignMode,
    NumericSignResult, ParallelPolicy, ParameterError, ParseDiagnostic, ParseErrorKind, ParseMode,
    PartitionKind, PlPrefix, Privilege, PrivilegeObject, PrivilegeScope, PrivilegeTarget, ReadConsistency,
    RestoreParameter, RestoredParameter, RestoredSql, RoleSelection, RoutineDataAccess, SampleMethod,
    SampleScope, ScanOptions, ScanResult, SetOperator, SortDirection, Span, SqlMode, SqlReference,
    SqlReferenceKind, SqlSymbol, SqlSymbolBinding, StackBounds, StatementClass, StatementInfo,
    StatementSplits, TableDefinition, TableOrganization, TableRowFormat, TableSelectMode, TlsField, TlsMode,
    TlsOption, TlsRequirement, TransactionAccess, TransactionCommand, TransactionIsolation,
    TransactionSetting, TypeName, TypeSyntax, UnaryOperator, ValuesPosition, VariableScope,
    VectorIndexParameter, VectorMetric, ViewCheck, ViewDefinition, WeightStringDefinition, WeightStringLevel,
};
pub use batch::{compress_insert, compress_values, restore_parameter_sql};
pub use command::{
    CacheSelector, CacheSyntax, ConfigurationAction, ConfigurationSyntax, FreezeSyntax, FreezeTarget,
    GlobalAssignmentScope, GlobalVariableSyntax, RelationLock, RelationLockMode, RoleTransition,
    RoleTransitionSyntax, SessionKillSyntax, TableLockInput, TableLockSyntax, TableLocks, TracepointOption,
};
pub use ddl::{AlterTableOptionSyntax, RangeOption, StatementRuleSyntax, ViewRuleSyntax};
pub use ddl::{
    AlterColumnDeclarationSyntax, AlterColumnMutationSyntax, AlterConstraintSyntax, AlterIndexSyntax,
    AlterPartitionSyntax, AlterTableSyntax, CheckConstraintSyntax, ConstraintTiming, CreateTableQuery,
    CreateTableSyntax, OnCommit, ForeignKeySyntax, IdentityChange, PartitionElementSyntax, PartitionSyntax,
    PartitionValueSyntax, ReferenceAction, ReferenceEvent,
};
pub use ddl::{
    CommentTarget, RoleSpec, RoleDefinition, RoleMembership, FunctionTargets, FunctionReference, GrantTarget, RelationPrivileges, CopyDirection, CopyQuerySyntax, CopySyntax, CreateIndexSyntax, DatabaseDefinitionSyntax, DatabaseOption,
    DatabaseRecycleSyntax, DropDatabaseSyntax, DropIndexSyntax, ForkDatabaseSyntax, IndexColumnSyntax,
    IndexKind, IndexMethod, RecycleObjectSyntax, TableComparisonKind, TableComparisonSyntax, TableCopyKind,
    TableCopySyntax, TableIndexSource, TableIndexSyntax, TableMergeStrategy, TableMutationSyntax,
    TableNameSyntax,
};
pub use ddl::{OutlineMutation, OutlineSyntax, OutlineSyntaxSource};
pub use ddl::{
    PartitionAction, PartitionBoundSyntax, PartitionDatumSyntax, ConstraintTrigger, StatementTrigger, TriggerBody, TransitionName, SupportCommand,
    SupportSyntax,
};
pub use diagnostic::ParseFailure;
pub use embedded_sql::{
    embedded_sql_symbols, is_supported_cursor_query, rewrite_cursor_query, rewrite_embedded_sql,
    rewrite_routine_sql, routine_diagnostics_stacked, routine_sql_targets, uses_arithmetic_operands,
    ParameterDefaultExpression, PlSqlExpression,
};
pub use block::{
    block_query_command, Block, BlockAction, BlockAssignmentExpr, BlockDeclaration, BlockDeclarationKind,
    BlockExpr, BlockForSource, BlockInto, BlockLoop, BlockLoopKind, BlockName, BlockStatement, BlockVariable,
    BlockHandler, BlockCondition, CursorAction, CursorArgument, CursorDeclaration,
    CursorDirection, CursorOpen, CursorParameter, CursorRef, CursorSource,
    BlockTypeModifier, BlockVariableType, RaiseField, RaiseLevel, RaiseOption, RaiseSource, VariableConflict,
};
pub use grammar::{
    routine_commands, RoutineCommand, anonymous_block, block_row_query, postgres_object_name, postgres_type_name, record_body, scalar_body,
    BlockStatement, BlockTarget, PostgresTypeName, RaiseLevel, RecordBody, ScalarBody,
};
pub use inspect::{
    expression_root_function, generated_column_metadata, inspect_expression, syntax_literals,
    GeneratedColumnMetadata, GeneratedColumnReferences, GeneratedColumnRole,
};
pub use lex::{
    decode_binary_literal, identifier_requires_quotes, postgres_identifier_requires_quotes, integer_literal_is_nonnegative, normalize_numeric_sign,
};
pub use literal_context::{literal_contexts, LiteralContext, LiteralContextError};
pub use load_data::{load_format_option, LoadFormatOption, LoadHint, LoadSource};
pub use node::{ConflictImage, Node};
pub use numeric::{UnaryOperand, UnaryResolution};
pub use parser::{parse, LocalName, MissingRecordField, Parsed};
pub use prefix::{
    classify_statement, explain_body_offset, fast_parameterization_allowed, insert_outline_hint,
    is_single_statement, kill_query_target, normalized_sql_length, split_sql, transaction_command,
};
pub use query::IdentityOverride;
pub use routine::{
    CreateTriggerSyntax, PackageAction, PackageCommandSyntax, PackagePart, RoutineCharacteristic,
    RoutineDefinitionSyntax, RoutineMutationAction, RoutineMutationSyntax, StandaloneRoutineKind,
    TriggerEvent, TriggerOrderSyntax, TriggerSyntax,
};
pub use scan::scan_sql;
pub use select_into::{
    external_format_option, file_option, ExternalFormatKind, ExternalFormatOption, FileOption,
    FileOptionKind, FileOutputDefinition,
};

pub use command::{ShowWarnings, set_names, setting_assignments, setting_scope, setting_target_value};
pub use ddl::{StatisticsCommand, LikeClause, TablePrimaryKey, TableRenameSyntax};
pub use ddl::{CastAction, CastSyntax};
pub use ddl::{PolicyAction, OperatorSyntax, OperatorAction, OperatorClassSyntax, OperatorClassAction, MemberSyntax, MemberObject};
pub use ddl::{RoutineTarget, FunctionAlter, FunctionSyntax, SqlBodySyntax, FunctionVolatility};
pub use query::name_parts;
pub use defaults::{default_expression, default_literal, default_arguments, default_source, DefaultArguments, DefaultExpression, DefaultForm};
pub use expression::{AstExpr, CollectionChildren};
mod type_declaration;
mod type_parameter;
pub use type_parameter::{saturating_decimal_prefix, type_parameter_integer_part, IntegerDeclarationError};
