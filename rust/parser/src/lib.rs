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
mod node;
pub mod numeric;
mod parser;
pub mod query;
pub mod routine;
mod scan;

pub use ast::{
    SqlMode, ScanOptions, LiteralKind, Literal, ValuesPosition,
    ScanResult, NodeKind, Span, ParseDiagnostic, TransactionAccess, ColumnReference, ExpressionInfo, ExpressionRootFunction, StatementSplits, StackBounds, ParseMode, ParseErrorKind,
    AccountKind, AccountNameForm, AccountIdentity,
    AnalyzeAction, AnalyzeDefinition, AuthenticationKind, AccountLimits, TlsField, TlsMode, TlsOption, TlsRequirement, RoleSelection, Privilege, PrivilegeScope, PrivilegeObject, AccessOptions,
    PrivilegeTarget, SetOperator, AliasForm,
    SortDirection, InsertSource,
    JoinKind, JoinCondition, SampleMethod, SampleScope, IndexHintKind,
    BinaryNotation, ExpressionLiteral, UnaryOperator, BinaryOperator, MembershipSource,
    AggregateQuantifier, VariableScope, TypeName, GeometryType,
    TypeSyntax, NullTreatment, NthOrigin, FrameUnit, FrameBound, FrameIntervalUnit,
    WeightStringDefinition, WeightStringLevel,
    VectorMetric, FulltextMode, JsonResponse, JsonScalars, JsonWrapper,
    JsonColumnKind, JsonOptions, JsonStorageDefinition, ParallelPolicy, ReadConsistency, RoutineDataAccess, ViewCheck, ViewDefinition, TransactionIsolation,
    TransactionSetting, CacheKind, SqlReferenceKind, SqlReference,
    SqlSymbol, SqlSymbolBinding, EmbeddedSql, ParameterError, NumericSignMode, NumericSignResult,
    StatementClass, TransactionCommand,
    PlPrefix, StatementInfo, RestoreParameter, RestoredParameter, RestoredSql,
    BatchCompression, TableSelectMode, ColumnGeneration, ColumnPosition,
    PartitionKind,
    TableOrganization, TableRowFormat, TableDefinition, ColumnDefinition,
    IndexParserProperty, IndexParserPropertyKind, VectorIndexParameter,
    LoadDuplicate, LoadLocation, LoadFormatKind,
    IntoKind,
    LiteralReference, };
pub use access::{PrivilegeChangeSyntax, PrivilegeEntry, PrivilegeTargetSyntax, PrivilegeMutation, RoleActivationSyntax, RoleMembershipSyntax, PasswordChangeSyntax, CredentialSyntax, UserCreationInput, UserCreationSyntax, AccountLockSyntax, AccountMutationInput, AccountMutationKind, AccountMutationSyntax, AccountPrincipal};
pub use command::{RelationLock, RelationLockMode, SessionKillSyntax, TableLockInput, TableLockSyntax, TableLocks, GlobalAssignmentScope, GlobalVariableSyntax, CacheSelector, CacheSyntax, ConfigurationAction, ConfigurationSyntax, FreezeSyntax, FreezeTarget, RoleTransition, RoleTransitionSyntax, TracepointOption};
pub use query::IdentityOverride;
pub use ddl::{IdentityChange, AlterColumnDeclarationSyntax, AlterColumnMutationSyntax, AlterConstraintSyntax, ConstraintTiming, AlterIndexSyntax, AlterPartitionSyntax, PartitionElementSyntax, PartitionSyntax, PartitionValueSyntax, ForeignKeySyntax, ReferenceAction, ReferenceEvent, CheckConstraintSyntax, AlterTableSyntax, CreateTableQuery, CreateTableSyntax};
pub use ddl::{OutlineMutation, OutlineSyntax, OutlineSyntaxSource};
pub use ddl::AlterTableOptionSyntax;
pub use ddl::{CommentTarget, CopyDirection, CopySyntax, TableIndexSource, TableIndexSyntax, CreateIndexSyntax, IndexColumnSyntax, IndexKind, IndexMethod, DatabaseDefinitionSyntax, DatabaseOption, DatabaseRecycleSyntax, DropDatabaseSyntax, DropIndexSyntax, ForkDatabaseSyntax, RecycleObjectSyntax, TableComparisonKind, TableComparisonSyntax, TableMergeStrategy, TableMutationSyntax, TableCopyKind, TableCopySyntax, TableNameSyntax};
pub use routine::{PackageAction, PackageCommandSyntax, PackagePart, CreateTriggerSyntax, TriggerEvent, TriggerOrderSyntax, TriggerSyntax, RoutineCharacteristic, RoutineDefinitionSyntax, RoutineMutationAction, RoutineMutationSyntax, StandaloneRoutineKind};
pub use node::Node;
pub use load_data::{load_format_option, LoadFormatOption, LoadHint, LoadSource};
pub use select_into::{
    ExternalFormatKind, ExternalFormatOption, FileOption, FileOptionKind, FileOutputDefinition,
    external_format_option, file_option,
};
pub use grammar::{ScalarBody, scalar_body, RecordBody, record_body, postgres_object_name, trigger_program, row_trigger_inserts, transition_loop, TransitionLoop, anonymous_block, BlockStatement};
pub use ddl::{PartitionAction, StatementTrigger, SupportCommand, SupportSyntax};
pub use parser::{parse, Parsed};
pub use diagnostic::ParseFailure;
pub use inspect::{
    expression_root_function, generated_column_metadata, inspect_expression, syntax_literals,
    GeneratedColumnMetadata, GeneratedColumnReferences, GeneratedColumnRole,
};
pub use batch::{compress_insert, compress_values, restore_parameter_sql};
pub use prefix::{classify_statement, explain_body_offset, normalized_sql_length, is_single_statement, split_sql, fast_parameterization_allowed, transaction_command, insert_outline_hint, kill_query_target};
pub use literal_context::{LiteralContext, LiteralContextError, literal_contexts};
pub use numeric::{UnaryOperand, UnaryResolution};
pub use scan::scan_sql;
pub use embedded_sql::{is_supported_cursor_query, rewrite_cursor_query, embedded_sql_symbols, rewrite_embedded_sql, rewrite_routine_sql, routine_diagnostics_stacked, routine_sql_targets, uses_arithmetic_operands, ParameterDefaultExpression, PlSqlExpression};
pub use lex::{decode_binary_literal, identifier_requires_quotes, normalize_numeric_sign, integer_literal_is_nonnegative};

pub use command::{ShowWarnings, set_names, setting_assignments, setting_scope, setting_target_value};
pub use ddl::{LikeClause, TablePrimaryKey, TableRenameSyntax};
pub use ddl::{OperatorSyntax, OperatorAction, OperatorClassSyntax, OperatorClassAction, MemberSyntax, MemberObject};
pub use ddl::{FunctionSyntax, SqlBodySyntax, FunctionVolatility};
pub use query::name_parts;
pub use defaults::{default_expression, default_literal, default_arguments, default_source, DefaultArguments, DefaultExpression, DefaultForm};
pub use expression::{AstExpr, CollectionChildren};
mod type_declaration;
mod type_parameter;
pub use type_parameter::{saturating_decimal_prefix, type_parameter_integer_part, IntegerDeclarationError};
mod temporal_declaration;
pub use temporal_declaration::temporal_declaration;
pub use ddl::{PartitionBoundSyntax,PartitionDatumSyntax};
