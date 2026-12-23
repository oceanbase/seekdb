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

pub mod fragment;
mod cursor;
pub use cursor::{CursorCommand, CursorMotion};
mod budget;
mod prefix;
mod ast;
mod command;
mod ddl;
mod defaults;
mod diagnostic;
pub mod expression;
// PEG adds framework arguments to rules with explicit parsing state.
#[allow(clippy::too_many_arguments)]
mod grammar;
mod lex;
mod unicode;
mod node;
pub mod numeric;
mod parser;
pub mod query;

pub use ast::{
    AggregateQuantifier,
    AliasForm, AnalyzeAction, AnalyzeDefinition, BinaryNotation,
    BinaryOperator, ColumnDefinition, ColumnGeneration, ColumnPosition, ColumnReference,
    ExpressionInfo, ExpressionLiteral, ExpressionRootFunction, FrameBound, FrameIntervalUnit,
    FrameUnit, FulltextMode, GeometryType, IndexHintKind, IndexParserProperty, IndexParserPropertyKind,
    JoinCondition, JoinKind, JsonColumnKind, JsonOptions, JsonResponse, JsonScalars,
    JsonStorageDefinition, JsonWrapper, LiteralKind, LiteralReference,
    MembershipSource, NodeKind,
    ParallelPolicy, ParseDiagnostic, ParseErrorKind, ParseMode,
    PartitionKind, ReadConsistency,
    SampleMethod,
    SampleScope, SetOperator, SortDirection, Span, SqlMode,
    StackBounds,
    StatementSplits, TableDefinition, TableOrganization, TableRowFormat, TableSelectMode,
    TransactionAccess, TransactionCommand, TransactionIsolation,
    TransactionSetting, TypeName, TypeSyntax, UnaryOperator, VariableScope,
    VectorIndexParameter, VectorMetric, ViewCheck, ViewDefinition, WeightStringDefinition, WeightStringLevel,
};
pub use command::{ConfigurationAction, ConfigurationSyntax, RelationLock, RelationLockMode, setting_assignments};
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
pub use grammar::{
    routine_commands, RoutineCommand, anonymous_block, block_row_query, postgres_object_name, postgres_type_name, record_body, scalar_body,
    BlockStatement, BlockTarget, PostgresTypeName, RaiseLevel, RecordBody, ScalarBody,
};
pub use prefix::single_command;
pub use lex::{
    decode_binary_literal,
};
pub use node::{NameConflict, ConflictImage, Node};
pub use numeric::{UnaryOperand, UnaryResolution};
pub use parser::{parse, LocalName, MissingRecordField, Parsed};
pub use prefix::{is_single_statement, normalized_sql_length, split_sql, transaction_command};
pub use query::IdentityOverride;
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
