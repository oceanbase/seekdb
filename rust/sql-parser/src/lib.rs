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
mod parameterize;
mod prefix;
mod bridge;
mod command;
mod load_data;
mod select_into;
mod ddl;
mod defaults;
mod diagnostic;
mod embedded_sql;
pub mod expression;
mod fts;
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
mod statistics;

pub use bridge::ffi::{
    SqlMode, ScanOptions, LiteralKind, Literal, ValuesPosition,
    ScanResult, NodeKind, Span, ParseDiagnostic, TransactionAccess, TransactionOptions,
    ColumnReference, ExpressionInfo, ExpressionRootFunction, StatementSplits, StackBounds, ParseMode, ParseErrorKind, SearchOccurrence,
    AccountKind, AccountNameForm, AccountIdentity,
    AnalyzeAction, AnalyzeDefinition, AuthenticationKind, AccountLimits, TlsField, TlsMode, TlsRequirement, RoleSelection, Privilege, PrivilegeScope, PrivilegeObject, AccessOptions,
    PrivilegeTarget, ExplainFormat, ExplainDisplay, SetOperator, AliasForm,
    SortDirection, InsertSource,
    JoinKind, JoinCondition, SampleMethod, SampleScope, IndexHintKind,
    BinaryNotation, ExpressionLiteral, UnaryOperator, BinaryOperator, MembershipSource,
    ComparisonQuantifier, AggregateQuantifier, VariableScope, TypeName, GeometryType,
    TypeSyntax, NullTreatment, NthOrigin, FrameUnit, FrameBound, FrameIntervalUnit,
    WeightStringDefinition, WeightStringLevel,
    VectorMetric, FulltextMode, JsonResponse, JsonScalars, JsonWrapper,
    JsonColumnKind, JsonOptions, ParallelPolicy, ReadConsistency, PlanCachePolicy,
    MergeDirection, RoutineDataAccess, ViewCheck, ViewDefinition, TransactionIsolation,
    TransactionSetting, CacheKind, SqlReferenceKind, SqlReference,
    SqlSymbol, SqlSymbolBinding, EmbeddedSql, ParameterMode, ParameterOptions,
    ParameterAction, ParameterError, ParameterOrigin, ParameterLoweringKind, ParameterScalePolicy,
    ParameterRepresentation, ParameterTypeCheck, NumericSignMode, NumericSignResult, ParameterToken,
    ParameterValue, ParameterTokenPolicy, ParameterBindingRecord, ParameterBinding, NumericValue, ParameterLowering, ParameterProjection, ProjectionNames,
    Parameterization, ParameterSql, ParameterClassification, StatementClass, TransactionCommand,
    PlPrefix, StatementInfo, RestoreParameter, RestoredParameter, RestoredSql,
    BatchCompression, TableSelectMode, ColumnGeneration, ColumnPosition,
    PartitionKind,
    TableOrganization, TableRowFormat, TableDefinition, ColumnDefinition,
    IndexParserProperty, IndexParserPropertyKind, VectorIndexParameter,
    LoadDataDefinition, LoadDuplicate, LoadLocation, LoadFormatKind,
    IntoKind,
    ShowFilter, LiteralReference, StatisticsScope, StatisticsSizeKind, StatisticsColumnKind,
};
pub use access::{PrivilegeChangeSyntax, PrivilegeMutation, RoleActivationSyntax, RoleMembershipSyntax, PasswordChangeSyntax, CredentialSyntax, UserCreationInput, UserCreationSyntax, AccountLockSyntax, AccountMutationInput, AccountMutationKind, AccountMutationSyntax, AccountPrincipal};
pub use command::{SessionKillSyntax, TableLockInput, TableLockSyntax, TableLocks, GlobalAssignmentScope, GlobalVariableSyntax, CacheSelector, CacheSyntax, ConfigurationAction, ConfigurationSyntax, FreezeSyntax, FreezeTarget, RoleTransition, RoleTransitionSyntax, TracepointOption};
pub use ddl::{AlterColumnDeclarationSyntax, AlterColumnMutationSyntax, AlterConstraintSyntax, AlterIndexSyntax, AlterPartitionSyntax, PartitionElementSyntax, PartitionSyntax, PartitionValueSyntax, ForeignKeySyntax, ReferenceAction, ReferenceEvent, CheckConstraintSyntax, AlterTableSyntax, CreateTableQuery, CreateTableSyntax};
pub use ddl::{OutlineMutation, OutlineSyntax, OutlineSyntaxSource};
pub use ddl::AlterTableOptionSyntax;
pub use ddl::{TableIndexSource, TableIndexSyntax, CreateIndexSyntax, IndexColumnSyntax, IndexKind, IndexMethod, DatabaseDefinitionSyntax, DatabaseOption, DatabaseRecycleSyntax, DropDatabaseSyntax, DropIndexSyntax, ForkDatabaseSyntax, RecycleObjectSyntax, TableComparisonKind, TableComparisonSyntax, TableMergeStrategy, TableMutationSyntax, TableCopyKind, TableCopySyntax, TableNameSyntax};
pub use routine::{PackageAction, PackageCommandSyntax, PackagePart, CreateTriggerSyntax, TriggerEvent, TriggerOrderSyntax, TriggerSyntax, RoutineCharacteristic, RoutineDefinitionSyntax, RoutineMutationAction, RoutineMutationSyntax, StandaloneRoutineKind};
pub use node::Node;
pub use load_data::{load_format_option, LoadFormatOption, LoadHint, LoadSource};
pub use select_into::{
    ExternalFormatKind, ExternalFormatOption, FileOption, FileOptionKind, FileOutputDefinition,
    external_format_option, file_option,
};
pub use parser::{parse, Parsed};
pub use diagnostic::ParseFailure;
pub use inspect::{expression_root_function, syntax_literals};
pub use batch::{compress_insert, compress_values, restore_parameter_sql};
pub use prefix::{classify_statement, explain_body_offset, normalized_sql_length, is_single_statement, split_sql, fast_parameterization_allowed, transaction_command, insert_outline_hint};
pub use parameterize::{projection_names, resolve_unary, UnaryOperand, UnaryResolution, ParameterEffects, parameterize, classify_parameter_tokens, rewrite_parameter_sql, fold_parameter_in_lists, unchecked_parameter_types};
pub use scan::scan_sql;
pub use fts::{parse_search_query, SearchNode, SearchTree};
pub use embedded_sql::{is_supported_cursor_query, rewrite_cursor_query, embedded_sql_symbols, rewrite_embedded_sql, rewrite_routine_sql, routine_diagnostics_stacked, routine_sql_targets, uses_arithmetic_operands, ParameterDefaultExpression, PlSqlExpression};
pub use lex::{decode_binary_literal, identifier_requires_quotes, normalize_numeric_sign, integer_literal_is_nonnegative};

pub use command::{set_names, setting_assignments, setting_scope, setting_target_value};
pub use ddl::TablePrimaryKey;
pub use query::name_parts;
pub use defaults::{default_expression, default_literal, default_arguments, default_source, DefaultArguments, DefaultExpression, DefaultForm};
mod integer_declaration;
pub use expression::CollectionChildren;
pub use integer_declaration::{
    bind_bit_declaration, bind_integer_declaration, declared_integer_type, type_parameter_integer_part,
    IntegerDeclaration, IntegerDeclarationError, INTEGER_DISPLAY_WIDTH_LIMIT,
};

mod temporal_declaration;
pub use temporal_declaration::{bind_temporal_declaration, TemporalDeclarationError};
mod floating_declaration;
pub use floating_declaration::{floating_declaration, FloatingDeclaration};
mod string_declaration;
pub use string_declaration::{bind_string_declaration, string_declaration_width, StringDeclaration};
