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

use std::io;

use ::catalog::Error as Catalog;
use error::transaction::Failure;
use physical_expr::AssignmentIssue;
use sql_error::{Diagnostic, SqlState};

/// The client may already have received part of a frame.
#[derive(Debug, thiserror::Error)]
#[error("client output failed: {0}")]
pub struct OutputError(#[source] pub io::Error);

impl From<crate::statement::SyntaxError> for error::Error {
    fn from(error: crate::statement::SyntaxError) -> Self {
        let mut diagnostic = match error.kind {
            parser::ParseErrorKind::Syntax if error.description == "invalid Unicode escape in E string" => {
                let mut report = Diagnostic::error(SqlState::INVALID_ESCAPE_SEQUENCE, "invalid Unicode escape");
                report.hint = Some(r"Unicode escapes must be \uXXXX or \UXXXXXXXX.".into());
                report
            }
            parser::ParseErrorKind::Syntax if error.description == "WITH clause containing a data-modifying statement must be at the top level" => {
                Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED, error.description)
            }
            parser::ParseErrorKind::Syntax if error.description == "views must not contain SELECT INTO" => {
                return Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED, error.description).into();
            }
            parser::ParseErrorKind::Syntax if error.description == "SELECT ... INTO is not allowed here" => {
                Diagnostic::error(SqlState::SYNTAX_ERROR, error.description)
            }
            parser::ParseErrorKind::Syntax | parser::ParseErrorKind::InvalidStringLiteral => {
                let description = error.description;
                let message = match error.token.as_deref() {
                    Some("") if description.starts_with("invalid Unicode ") => description.to_owned(),
                    Some("") => format!("{description} at end of input"),
                    Some(token) => format!(r#"{description} at or near "{token}""#),
                    None => description.to_owned(),
                };
                let mut report = Diagnostic::error(SqlState::SYNTAX_ERROR, message);
                if description == "invalid Unicode escape" {
                    report.hint = Some(r"Unicode escapes must be \XXXX or \+XXXXXX.".into());
                }
                report
            }
            parser::ParseErrorKind::InvalidEncoding => {
                return Diagnostic::error(SqlState::CHARACTER_NOT_IN_REPERTOIRE, error.description).into();
            }
            parser::ParseErrorKind::InvalidEscapeSequence => {
                let mut diagnostic = Diagnostic::error(SqlState::INVALID_ESCAPE_SEQUENCE, error.description);
                diagnostic.hint = Some(r"Unicode escapes must be \uXXXX or \UXXXXXXXX.".into());
                diagnostic
            }
            parser::ParseErrorKind::StackLimit => Diagnostic::error(
                SqlState::PROGRAM_LIMIT_EXCEEDED,
                "parser stack limit exceeded",
            ),
        };
        diagnostic.position = error.position;
        diagnostic.into()
    }
}

pub(crate) fn unknown_column() -> error::Error {
    Diagnostic::error(SqlState::UNDEFINED_COLUMN, "column does not exist").into()
}

pub(crate) fn duplicate_column() -> error::Error {
    Diagnostic::error(SqlState::DUPLICATE_COLUMN, "column already exists").into()
}

pub(crate) fn invalid_definition() -> error::Error {
    Diagnostic::error(
        SqlState::INVALID_TABLE_DEFINITION,
        "invalid table definition",
    )
    .into()
}

pub(crate) fn read_only(command: &str) -> error::Error {
    sql_error::Diagnostic::error(sql_error::SqlState::READ_ONLY_SQL_TRANSACTION,
        format!("cannot execute {command} in a read-only transaction")).into()
}

pub(crate) fn no_transaction() -> error::Error {
    Diagnostic::error(
        SqlState::NO_ACTIVE_SQL_TRANSACTION,
        "no transaction is in progress",
    )
    .into()
}

pub(crate) fn missing_relation(name: &str) -> error::Error {
    Diagnostic::error(
        SqlState::UNDEFINED_TABLE,
        format!("relation \"{name}\" does not exist"),
    )
    .into()
}

pub(crate) fn unknown_variable(name: &[u8]) -> error::Error {
    Diagnostic::error(
        SqlState::UNDEFINED_OBJECT,
        format!(r#"unrecognized configuration parameter "{}""#, String::from_utf8_lossy(name)),
    )
    .into()
}

pub(crate) fn configuration(error: io::Error) -> error::Error {
    if error.kind() == io::ErrorKind::Unsupported {
        return Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED, error.to_string()).into();
    }
    if error.kind() == io::ErrorKind::InvalidInput {
        Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE, error.to_string()).into()
    } else {
        error.into()
    }
}

fn row_failure(error: crate::RowStoreError) -> Result<Diagnostic, error::Error> {
    use crate::RowStoreError::*;
    let state = match error {
        Unsupported => SqlState::FEATURE_NOT_SUPPORTED,
        UnknownColumn => SqlState::UNDEFINED_COLUMN,
        DatumVersionMismatch => return Ok(sql_error::datum_version_report()),
        InvalidRow => SqlState::DATA_EXCEPTION,
        NumericOverflow => SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
        NotNull { .. } => SqlState::NOT_NULL_VIOLATION,
        DuplicateKey { .. } => SqlState::UNIQUE_VIOLATION,
        ExclusionConflict { .. } => SqlState::EXCLUSION_VIOLATION,
        RowTooLarge => SqlState::PROGRAM_LIMIT_EXCEEDED,
        Engine(cause) => return Err(cause),
    };
    Ok(Diagnostic::error(state, error.to_string()))
}

#[cold]
#[inline(never)]
fn catalog_report(catalog: &Catalog, state: SqlState) -> Diagnostic {
    Diagnostic::error(state, catalog.to_string())
}

/// Called after retry and rollback. Only explicit transport failures escape
/// as connection errors. All other unrecognized details stay in server logs.
pub fn into_diagnostic(error: error::Error) -> Result<Diagnostic, io::Error> {
    let error = match error.downcast::<crate::RowStoreError>() {
        Ok(row) => match row_failure(row) {
            Ok(report) => return Ok(report),
            Err(cause) => cause,
        },
        Err(error) => error,
    };
    // Keep the original allocation and source chain for ordinary catalog errors.
    let error = if matches!(error.downcast_ref::<Catalog>(), Some(Catalog::PartitionComparison(_))) {
        let Ok(Catalog::PartitionComparison(cause)) = error.downcast::<Catalog>() else {
            unreachable!("partition comparison was just identified")
        };
        cause
    } else {
        error
    };
    let error = match error.downcast::<Diagnostic>() {
        Ok(diagnostic) => return Ok(diagnostic),
        Err(error) => error,
    };
    let error = match error.downcast::<OutputError>() {
        Ok(OutputError(output)) => return Err(output),
        Err(error) => error,
    };
    if let Some(reason) = error.downcast_ref::<sql_function::ExecutionInterruption>() {
        return Ok(physical_expr::interruption_diagnostic(*reason));
    }
    if let Some(assignment) = error.downcast_ref::<physical_expr::AssignmentDiagnostic>() {
        return Ok(assignment.diagnostic());
    }
    if let Some(failure) = engine::transaction_failure(&error) {
        let report = transaction(failure);
        return Ok(if failure == Failure::CommitUnknown {
            report.with_log_detail(error.to_string())
        } else {
            report
        });
    }
    if let Some(catalog) = error.downcast_ref::<Catalog>() {
        let state = match catalog {
            Catalog::ColumnUsedByView(rule, column)
            | Catalog::ColumnUsedByRoutine(rule, column) => {
                let mut report = catalog_report(catalog, SqlState::FEATURE_NOT_SUPPORTED);
                report.detail = Some(format!(r#"{rule} depends on column "{column}"."#));
                return Ok(report);
            }
            Catalog::InheritanceCycle { child, parent } => {
                let mut report = catalog_report(catalog, SqlState::DUPLICATE_TABLE);
                report.detail = Some(format!(r#""{parent}" is already a child of "{child}"."#));
                return Ok(report);
            }
            Catalog::NotParent(..) => Some(SqlState::UNDEFINED_TABLE),
            Catalog::InheritanceConflict { .. } | Catalog::CheckConflict { .. } => Some(SqlState::INVALID_OBJECT_DEFINITION),
            Catalog::OnlyConstraintValidation => Some(SqlState::INVALID_TABLE_DEFINITION),
            Catalog::InheritanceMismatch(_) => Some(SqlState::DATATYPE_MISMATCH),
            Catalog::RepeatedParent(_) | Catalog::DuplicateRelation(_) | Catalog::IndexExists | Catalog::TableExists => Some(SqlState::DUPLICATE_TABLE),
            Catalog::MissingMember("database", _) => Some(SqlState::INVALID_CATALOG_NAME),
            Catalog::MissingMember("schema", _) => Some(SqlState::INVALID_SCHEMA_NAME),
            Catalog::InvalidLargeObjectRange => Some(SqlState::INVALID_PARAMETER_VALUE),
            Catalog::DuplicateLargeObject => Some(SqlState::UNIQUE_VIOLATION),
            Catalog::MissingLargeObject(_) | Catalog::MissingMember(..) => Some(SqlState::UNDEFINED_OBJECT),
            Catalog::PartitionKeyOperator(..) => Some(SqlState::FEATURE_NOT_SUPPORTED),
            Catalog::PartitionKeyExpression(kind) => {
                let mut report = catalog_report(catalog, SqlState::FEATURE_NOT_SUPPORTED);
                report.detail = Some(format!("{kind} constraints cannot be used when partition keys include expressions."));
                return Ok(report);
            }
            Catalog::PartitionKeyMissing(kind, table, key) => {
                let mut report = catalog_report(catalog, SqlState::FEATURE_NOT_SUPPORTED);
                report.detail = Some(format!(
                    r#"{kind} constraint on table "{table}" lacks column "{key}" which is part of the partition key."#
                ));
                return Ok(report);
            }
            Catalog::MemberExists(..) | Catalog::RoleExists(_) => Some(SqlState::DUPLICATE_OBJECT),
            Catalog::ArrayPrivilege | Catalog::MultirangePrivilege => {
                let mut report = catalog_report(catalog, SqlState::INVALID_GRANT_OPERATION);
                let owner = if matches!(catalog, Catalog::ArrayPrivilege) { "element" } else { "range" };
                report.hint = Some(format!("Set the privileges of the {owner} type instead."));
                return Ok(report);
            }
            Catalog::MultirangeNameExists(_, range) => {
                let mut report = Diagnostic::error(SqlState::DUPLICATE_OBJECT, catalog.to_string());
                report.detail = Some(format!(r#"Failed while creating a multirange type for type "{range}"."#));
                report.hint = Some(r#"You can manually specify a multirange type name using the "multirange_type_name" attribute."#.into());
                return Ok(report);
            }
            Catalog::ConflictingTypeName(name, ns) => {
                let mut report = catalog_report(catalog, SqlState::UNIQUE_VIOLATION);
                report.detail = Some(format!("Key (typname, typnamespace)=({name}, {}) already exists.", ns.0));
                return Ok(report);
            }
            Catalog::NotDomain(_) => Some(SqlState::WRONG_OBJECT_TYPE),
            Catalog::DefaultScope(_) | Catalog::PublicGrantOption | Catalog::CircularGrant | Catalog::InvalidRelationPrivilege(..) => Some(SqlState::INVALID_GRANT_OPERATION),
            Catalog::MembershipCycle(..) | Catalog::CircularAdminGrant => Some(SqlState::INVALID_GRANT_OPERATION),
            Catalog::InvalidRolePrivilege(_) => Some(SqlState::INVALID_PARAMETER_VALUE),
            Catalog::UntrustedLanguage(_) => {
                let mut report = catalog_report(catalog, SqlState::WRONG_OBJECT_TYPE);
                report.detail = Some("GRANT and REVOKE are not allowed on untrusted languages, because only superusers can use untrusted languages.".into());
                return Ok(report);
            }
            Catalog::DropCurrentUser => Some(SqlState::OBJECT_IN_USE),
            Catalog::RoleCommentDenied(detail) | Catalog::RoleDependencies(_, detail) | Catalog::RolePermission(_, detail) => {
                let code = if matches!(catalog, Catalog::RoleDependencies(..)) {
                    SqlState::DEPENDENT_OBJECTS_STILL_EXIST
                } else {
                    SqlState::INSUFFICIENT_PRIVILEGE
                };
                let mut report = catalog_report(catalog, code);
                report.detail = Some(detail.clone());
                return Ok(report);
            }
            Catalog::DependentPrivileges => {
                let mut report = catalog_report(catalog, SqlState::DEPENDENT_OBJECTS_STILL_EXIST);
                report.hint = Some("Use CASCADE to revoke them too.".into());
                return Ok(report);
            }
            Catalog::LeakproofRequiresSuperuser => Some(SqlState::INSUFFICIENT_PRIVILEGE),
            Catalog::ReferencePermission(_, context) => {
                let mut report = catalog_report(catalog, SqlState::INSUFFICIENT_PRIVILEGE);
                report.context = Some(context.clone());
                return Ok(report);
            }
            Catalog::CannotGrantAs(_) | Catalog::CannotSetRole(_) | Catalog::NotOwner(..) | Catalog::SequencePermission(_) | Catalog::RelationPermission(..) | Catalog::PermissionDenied(_) => Some(SqlState::INSUFFICIENT_PRIVILEGE),
            Catalog::DeferredReference(..) | Catalog::MissingForeignHandler(_) | Catalog::IndexAlreadyOwned(_) => Some(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE),
            Catalog::PrimaryNullsNotDistinct => Some(SqlState::INVALID_TABLE_DEFINITION),
            Catalog::PartitionedIndexAdoption => Some(SqlState::FEATURE_NOT_SUPPORTED),
            Catalog::IndexNotUnique(_) | Catalog::IndexNonDefaultOrder(..) | Catalog::WrongTableIndex(..) => Some(SqlState::WRONG_OBJECT_TYPE),
            Catalog::NoClusterIndex(_) => Some(SqlState::UNDEFINED_OBJECT),
            Catalog::PartialClusterIndex(_) => Some(SqlState::FEATURE_NOT_SUPPORTED),
            Catalog::MissingTableIndex(..) | Catalog::IndexNotFound | Catalog::RoleNotFound
            | Catalog::ConcurrentRoleDrop(_) => Some(SqlState::UNDEFINED_OBJECT),
            Catalog::TableNotFound => Some(SqlState::UNDEFINED_TABLE),
            Catalog::DatabaseExists => Some(SqlState::DUPLICATE_DATABASE),
            Catalog::CannotOpenRelation(_) | Catalog::TupleUpdated | Catalog::TupleDeleted => Some(SqlState::INTERNAL_ERROR),
            Catalog::DatabaseNotFound => Some(SqlState::INVALID_CATALOG_NAME),
            Catalog::IdExhausted => Some(SqlState::PROGRAM_LIMIT_EXCEEDED),
            Catalog::SchemaExists => Some(SqlState::DUPLICATE_SCHEMA),
            Catalog::SchemaNotFound | Catalog::MissingSchema(_) => Some(SqlState::INVALID_SCHEMA_NAME),
            Catalog::ProtectedCreation(..) => {
                let mut report = catalog_report(catalog, SqlState::INSUFFICIENT_PRIVILEGE);
                report.detail = Some("System catalog modifications are currently disallowed.".into());
                return Ok(report);
            }
            Catalog::ProtectedSchema => Some(SqlState::INSUFFICIENT_PRIVILEGE),
            Catalog::ExtraPartitionColumn { .. } => {
                let mut report = catalog_report(catalog, SqlState::DATATYPE_MISMATCH);
                report.detail = Some("The new partition may contain only the columns present in parent.".into());
                return Ok(report);
            }
            Catalog::ForeignKeyPersistence(_) => Some(SqlState::INVALID_TABLE_DEFINITION),
            Catalog::DetachConflict(_) => Some(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE),
            Catalog::NoPendingDetach(_) => {
                let mut report = catalog_report(catalog, SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE);
                report.detail = Some("There's no pending concurrent detach.".into());
                return Ok(report);
            }
            Catalog::PartitionMembership(_) => Some(SqlState::WRONG_OBJECT_TYPE),
            Catalog::InvalidPartitionData(_) => Some(SqlState::CHECK_VIOLATION),
            Catalog::PartitionCollationMismatch { .. } => Some(SqlState::COLLATION_MISMATCH),
            Catalog::PartitionColumnMismatch(_) => Some(SqlState::DATATYPE_MISMATCH),
            Catalog::RenameInheritedColumn(_) | Catalog::RenameColumnOnly(_)
            | Catalog::RenameInheritedConstraint(_) | Catalog::RenameConstraintOnly(_) | Catalog::NonInheritableCheck(_) | Catalog::InheritedConstraint(..) | Catalog::InheritedColumn(_) | Catalog::AlterInheritedColumn(..) | Catalog::AlterInheritedConstraint(..) | Catalog::TemporaryParent(_) | Catalog::InvalidColumnDefinition | Catalog::InvalidPartition | Catalog::PartitionKeyChange { .. } => Some(SqlState::INVALID_TABLE_DEFINITION),
            Catalog::PartitionOverlap(_) | Catalog::NotPartitioned(_) => Some(SqlState::INVALID_OBJECT_DEFINITION),
            // Only the writer with the active authorization context may
            // attach the partition key and values.
            Catalog::NoPartition { .. } => Some(SqlState::CHECK_VIOLATION),
            Catalog::InvalidCheckData { schema, table, constraint } => {
                let mut report = catalog_report(catalog, SqlState::CHECK_VIOLATION);
                report.schema = Some(schema.clone());
                report.table = Some(table.clone());
                report.constraint = Some(constraint.clone());
                return Ok(report);
            }
            Catalog::NullDomainData(..) => Some(SqlState::NOT_NULL_VIOLATION),
            Catalog::DomainCheckViolation { schema, domain, constraint } => {
                let mut report = catalog_report(catalog, SqlState::CHECK_VIOLATION);
                report.schema = Some(schema.clone());
                report.datatype = Some(domain.clone());
                report.constraint = Some(constraint.clone());
                return Ok(report);
            }
            Catalog::DomainNull { domain, schema } => {
                let mut report = catalog_report(catalog, SqlState::NOT_NULL_VIOLATION);
                report.schema = Some(schema.clone());
                report.datatype = Some(domain.clone());
                return Ok(report);
            }
            Catalog::InvalidDomainData(..) | Catalog::PartitionViolation | Catalog::DefaultPartitionViolation(_) | Catalog::CheckViolation { .. } => Some(SqlState::CHECK_VIOLATION),
            Catalog::OnlyPartitionConstraint => {
                let mut report = catalog_report(catalog, SqlState::INVALID_TABLE_DEFINITION);
                report.hint = Some("Do not specify the ONLY keyword.".into());
                return Ok(report);
            }
            Catalog::PartitionNotNullChange(..) | Catalog::PartitionNotNull => Some(SqlState::FEATURE_NOT_SUPPORTED),
            Catalog::NotNullNameConflict { existing, .. } => {
                let mut report = catalog_report(catalog, SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE);
                report.detail = Some(format!(r#"A not-null constraint named "{existing}" already exists for this column."#));
                return Ok(report);
            }
            Catalog::SetNotNullInheritance(..) => Some(SqlState::FEATURE_NOT_SUPPORTED),
            Catalog::DerivedForeignKey { name, root, .. } => {
                let mut report = catalog_report(catalog, SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE);
                let (constraint, relation) = &**root;
                report.detail = Some(format!(
                    r#"Constraint "{name}" is derived from constraint "{constraint}" of relation "{relation}"."#
                ));
                report.hint = Some("You may alter the constraint it derives from instead.".into());
                return Ok(report);
            }
            Catalog::CheckNotEnforced => Some(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE),
            Catalog::NotNullInheritance(..) | Catalog::UnvalidatedNotNull(..) | Catalog::PrimaryNotNull { .. } => {
                let mut report = catalog_report(catalog, SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE);
                let inherit = matches!(catalog,
                    Catalog::NotNullInheritance(..) | Catalog::PrimaryNotNull { no_inherit: true, .. });
                if let Catalog::PrimaryNotNull { column, constraint, table, .. } = catalog {
                    let status = if inherit { "NO INHERIT" } else { "NOT VALID" };
                    report.detail = Some(format!(
                        r#"The constraint "{constraint}" on column "{column}" of table "{table}", marked {status}, is incompatible with a primary key."#,
                    ));
                }
                report.hint = Some(if inherit {
                    "You might need to make the existing constraint inheritable using ALTER TABLE ... ALTER CONSTRAINT ... INHERIT."
                } else {
                    "You might need to validate it using ALTER TABLE ... VALIDATE CONSTRAINT."
                }.into());
                return Ok(report);
            }
            Catalog::MissingTrigger(..) | Catalog::MissingRule(..) => Some(SqlState::UNDEFINED_OBJECT),
            Catalog::DropChildTrigger(name, _, parent) => {
                let mut report = catalog_report(catalog, SqlState::DEPENDENT_OBJECTS_STILL_EXIST);
                report.hint = Some(format!("You can drop trigger {name} on table {parent} instead."));
                return Ok(report);
            }
            Catalog::TransitionTriggerOnChild { partition, .. } => {
                let mut report = catalog_report(catalog, SqlState::FEATURE_NOT_SUPPORTED);
                report.detail = Some(if *partition {
                    "ROW triggers with transition tables are not supported on partitions."
                } else {
                    "ROW triggers with transition tables are not supported in inheritance hierarchies."
                }.into());
                return Ok(report);
            }
            Catalog::RenameChildTrigger(_, _, parent) => {
                let mut report = catalog_report(catalog, SqlState::FEATURE_NOT_SUPPORTED);
                report.hint = Some(format!(r#"Rename the trigger on the partitioned table "{parent}" instead."#));
                return Ok(report);
            }
            Catalog::TriggerExists(..) | Catalog::InheritedTrigger(..) | Catalog::ReplaceConstraintTrigger(..)
            | Catalog::RuleExists(..) => Some(SqlState::DUPLICATE_OBJECT),
            Catalog::CastExists(..) => Some(SqlState::DUPLICATE_OBJECT),
            Catalog::SystemTrigger(_) | Catalog::CastOwnership(..) => Some(SqlState::INSUFFICIENT_PRIVILEGE),
            Catalog::SystemCast(_) => Some(SqlState::DEPENDENT_OBJECTS_STILL_EXIST),
            Catalog::InvalidCast(_) | Catalog::InvalidTriggerFunction(_) => Some(SqlState::INVALID_OBJECT_DEFINITION),
            Catalog::ChangedInputName(_, signature) => {
                let mut report =
                    Diagnostic::error(SqlState::INVALID_FUNCTION_DEFINITION, catalog.to_string());
                report.hint = Some(format!("Use DROP FUNCTION {signature} first."));
                return Ok(report);
            }
            Catalog::ChangedOutputColumns(signature) => {
                let mut report = catalog_report(catalog, SqlState::INVALID_FUNCTION_DEFINITION);
                report.detail = Some("Row type defined by OUT parameters is different.".into());
                report.hint = Some(format!("Use DROP FUNCTION {signature} first."));
                return Ok(report);
            }
            Catalog::ActiveRelation(..) | Catalog::PendingTriggers(..) => Some(SqlState::OBJECT_IN_USE),
            Catalog::InvalidFunctionReplacement(_) | Catalog::RemoveFunctionDefaults => Some(SqlState::INVALID_FUNCTION_DEFINITION),
            Catalog::FunctionExists(_) | Catalog::FunctionNameConflict(..) => Some(SqlState::DUPLICATE_FUNCTION),
            Catalog::NoOperatorClass(..) => {
                let mut report = catalog_report(catalog, SqlState::UNDEFINED_OBJECT);
                report.hint = Some("You must specify an operator class for the index or define a default operator class for the data type.".into());
                return Ok(report);
            }
            Catalog::TypeExists(_) | Catalog::OperatorClassExists(..) => Some(SqlState::DUPLICATE_OBJECT),
            Catalog::InvalidEnumDefinition|Catalog::InvalidEnumLabel(_) => {
                let mut report = catalog_report(catalog, SqlState::INVALID_NAME);
                report.detail = Some("Labels must be 63 bytes or less.".into());
                return Ok(report);
            }
            Catalog::MissingEnumLabel(_) => Some(SqlState::INVALID_PARAMETER_VALUE),
            Catalog::EnumLabelExists(_) | Catalog::DuplicateEnumLabel(_) => Some(SqlState::DUPLICATE_OBJECT),
            Catalog::TypeNotFound(_) => Some(SqlState::UNDEFINED_OBJECT),
            Catalog::ObjectInUse(_, objects) | Catalog::ObjectsInUse(objects) => {
                let name = match catalog {
                    Catalog::ObjectInUse(name, _) => name.as_str(),
                    _ => "desired object(s)",
                };
                let mut report = catalog_report(catalog, SqlState::DEPENDENT_OBJECTS_STILL_EXIST);
                report.detail = Some(
                    objects
                        .iter()
                        .map(|dep| format!("{} depends on {}", dep.object, dep.via.as_deref().unwrap_or(name)))
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
                report.hint =
                    Some("Use DROP ... CASCADE to drop the dependent objects too.".into());
                return Ok(report);
            }
            Catalog::ConcurrentPartitionIndexDrop(_) => Some(SqlState::FEATURE_NOT_SUPPORTED),
            Catalog::DependentIndex(_, parent) => {
                let mut report = catalog_report(catalog, SqlState::DEPENDENT_OBJECTS_STILL_EXIST);
                report.hint = Some(format!("You can drop index {parent} instead."));
                return Ok(report);
            }
            Catalog::ConstraintIndex { constraint, table, .. } => {
                let mut report = catalog_report(catalog, SqlState::DEPENDENT_OBJECTS_STILL_EXIST);
                report.hint = Some(format!(
                    "You can drop constraint {constraint} on table {table} instead."
                ));
                return Ok(report);
            }
            Catalog::TruncateReferenced { referencing, referenced } => {
                let mut report = catalog_report(catalog, SqlState::FEATURE_NOT_SUPPORTED);
                report.detail = Some(format!(r#"Table "{referencing}" references "{referenced}"."#));
                report.hint = Some(format!(r#"Truncate table "{referencing}" at the same time, or use TRUNCATE ... CASCADE."#));
                return Ok(report);
            }
            Catalog::SequenceBounds(_) => Some(SqlState::INVALID_PARAMETER_VALUE),
            Catalog::ConflictingPersistence => Some(SqlState::FEATURE_NOT_SUPPORTED),
            Catalog::GenerationKind(_, parent_virtual) => {
                let mut report = catalog_report(catalog, SqlState::DATATYPE_MISMATCH);
                let (parent, child) = if *parent_virtual { ("VIRTUAL", "STORED") } else { ("STORED", "VIRTUAL") };
                report.detail = Some(format!("Parent column is {parent}, child column is {child}."));
                return Ok(report);
            }
            Catalog::GenerationConflict(_) => {
                let mut report = catalog_report(catalog, SqlState::INVALID_COLUMN_DEFINITION);
                report.hint = Some("To resolve the conflict, specify a generation expression explicitly.".into());
                return Ok(report);
            }
            Catalog::PartitionIdentity { .. } => {
                let mut report = catalog_report(catalog, SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE);
                report.detail = Some("The new partition may not contain an identity column.".into());
                return Ok(report);
            }
            Catalog::IdentitySequenceOwner { sequence, table } => {
                let mut report = catalog_report(catalog, SqlState::FEATURE_NOT_SUPPORTED);
                report.detail = Some(format!(r#"Sequence "{sequence}" is linked to table "{table}"."#));
                return Ok(report);
            }
            Catalog::SequenceOwnership | Catalog::SequenceNamespace => Some(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE),
            Catalog::TruncateOnlyParent => {
                let mut report = catalog_report(catalog, SqlState::WRONG_OBJECT_TYPE);
                report.hint = Some("Do not specify the ONLY keyword, or use TRUNCATE ONLY on the partitions directly.".into());
                return Ok(report);
            }
            Catalog::TypedDependents(_) => {
                let mut report = catalog_report(catalog, SqlState::DEPENDENT_OBJECTS_STILL_EXIST);
                report.hint = Some("Use ALTER ... CASCADE to alter the typed tables too.".into());
                return Ok(report);
            }
            Catalog::DependentObjects | Catalog::PinnedRole(_) | Catalog::PinnedOwnership(..) => Some(SqlState::DEPENDENT_OBJECTS_STILL_EXIST),
            Catalog::NotForeignKey(..) => Some(SqlState::WRONG_OBJECT_TYPE),
            Catalog::CannotChangeEnforcement(..) => {
                let mut report = catalog_report(catalog, SqlState::WRONG_OBJECT_TYPE);
                report.hint = Some("Only foreign key and check constraints can change enforceability.".into());
                return Ok(report);
            }
            Catalog::AlterConstraintChildren => {
                let mut report = catalog_report(catalog, SqlState::INVALID_TABLE_DEFINITION);
                report.hint = Some("Do not specify the ONLY keyword.".into());
                return Ok(report);
            }
            Catalog::EnforcedParent(_, parent) => {
                let mut report = catalog_report(catalog, SqlState::INVALID_OBJECT_DEFINITION);
                report.detail = Some(format!(r#"The matching constraint on parent table "{parent}" is ENFORCED."#));
                return Ok(report);
            }
            Catalog::UnvalidatedChild(_, child) => {
                let mut report = catalog_report(catalog, SqlState::INVALID_OBJECT_DEFINITION);
                report.hint = Some(format!(r#"You may need to use ALTER TABLE ... VALIDATE CONSTRAINT on table "{child}" first."#));
                return Ok(report);
            }
            Catalog::MissingConstraint(..) | Catalog::ConstraintNotFound | Catalog::MissingCommentConstraint(..) | Catalog::DomainConstraintNotFound(..) => Some(SqlState::UNDEFINED_OBJECT),
            Catalog::PartitionPrimaryConflict(_) | Catalog::MultiplePrimaryKeys | Catalog::RequiredByPrimaryKey | Catalog::ReplicaColumnRequired(_) | Catalog::PrimaryColumnRequired(_) => {
                Some(SqlState::INVALID_TABLE_DEFINITION)
            }
            Catalog::ConstraintExists | Catalog::DuplicateConstraint(..) | Catalog::DuplicateDomainConstraint(..) => Some(SqlState::DUPLICATE_OBJECT),
            Catalog::InvalidViewCheck(reason) => {
                let mut report = catalog_report(catalog, SqlState::FEATURE_NOT_SUPPORTED);
                report.hint = Some((*reason).into());
                return Ok(report);
            }
            Catalog::RenameViewColumn(..) => {
                let mut report = catalog_report(catalog, SqlState::INVALID_TABLE_DEFINITION);
                report.hint = Some("Use ALTER VIEW ... RENAME COLUMN ... to change name of view column instead.".into());
                return Ok(report);
            }
            Catalog::DropViewColumns | Catalog::ChangeViewColumnType(..)
            | Catalog::ChangeViewColumnCollation(..) | Catalog::RecursiveType(_) => Some(SqlState::INVALID_TABLE_DEFINITION),
            Catalog::NotAnIndex { child: true, .. } => Some(SqlState::INVALID_OBJECT_DEFINITION),
            Catalog::NotAnIndex { .. } | Catalog::WrongRelationKind(..) => Some(SqlState::WRONG_OBJECT_TYPE),
            Catalog::IndexAttachment { detail, definition, .. } => {
                let state = if *definition { SqlState::INVALID_OBJECT_DEFINITION }
                    else { SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE };
                let mut report = catalog_report(catalog, state);
                report.detail = Some(detail.clone());
                return Ok(report);
            }
            Catalog::MissingForeignColumn(_) | Catalog::UndefinedColumn(_) | Catalog::MissingColumn | Catalog::UnknownAttribute(..) | Catalog::UnknownAttributeNumber(..) =>
                Some(SqlState::UNDEFINED_COLUMN),
            Catalog::NumberedTableColumn | Catalog::IncludedColumnStatistics(..) => Some(SqlState::FEATURE_NOT_SUPPORTED),
            Catalog::IndexColumnStatistics(..) => {
                let mut report = catalog_report(catalog, SqlState::FEATURE_NOT_SUPPORTED);
                report.hint = Some("Alter statistics on table column instead.".into());
                return Ok(report);
            }
            Catalog::SequenceValue { .. } => Some(SqlState::NUMERIC_VALUE_OUT_OF_RANGE),
            Catalog::SequenceLimit { .. } => Some(SqlState::SEQUENCE_GENERATOR_LIMIT_EXCEEDED),
            Catalog::GeneratedReference(_) => Some(SqlState::INVALID_OBJECT_DEFINITION),
            Catalog::VirtualDomain(_) => Some(SqlState::FEATURE_NOT_SUPPORTED),
            Catalog::VirtualType(_) => {
                let mut report = catalog_report(catalog, SqlState::FEATURE_NOT_SUPPORTED);
                report.detail = Some("Virtual generated columns that make use of user-defined types are not yet supported.".into());
                return Ok(report);
            }
            Catalog::GeneratedAction(_) => Some(SqlState::SYNTAX_ERROR),
            Catalog::GeneratedDependency(source, generated) => {
                let mut report = catalog_report(catalog, SqlState::FEATURE_NOT_SUPPORTED);
                report.detail = Some(format!(r#"Column "{source}" is used by generated column "{generated}"."#));
                return Ok(report);
            }
            Catalog::VirtualForeignKey | Catalog::VirtualIndex | Catalog::VirtualUnique | Catalog::VirtualPrimary => Some(SqlState::FEATURE_NOT_SUPPORTED),
            Catalog::TooManyColumns(_) => Some(SqlState::TOO_MANY_COLUMNS),
            Catalog::IncompatibleForeignKey { columns, .. } => {
                let mut report = catalog_report(catalog, SqlState::DATATYPE_MISMATCH);
                let (source, target, left, right) = &**columns;
                report.detail = Some(format!(
                    r#"Key columns "{source}" of the referencing table and "{target}" of the referenced table are of incompatible types: {} and {}."#,
                    left, right
                ));
                return Ok(report);
            }
            Catalog::ExistingNull { schema, table, column } => {
                let mut report = catalog_report(catalog, SqlState::NOT_NULL_VIOLATION);
                report.schema = Some(schema.clone());
                report.table = Some(table.clone());
                report.column = Some(column.clone());
                return Ok(report);
            }
            Catalog::MissingKeyColumn(_) => Some(SqlState::UNDEFINED_COLUMN),
            Catalog::GistBuildConflict { name, schema, table, columns, first, second } => {
                let mut report = catalog_report(catalog, SqlState::EXCLUSION_VIOLATION);
                report.constraint = Some(name.clone());
                report.schema = Some(schema.clone());
                report.table = Some(table.clone());
                let names = columns.join(", ");
                report.detail = Some(format!("Key {} conflicts with key {}.",
                    exclusion_key(&names, first), exclusion_key(&names, second)));
                return Ok(report);
            }
            Catalog::ExclusionBuildConflict { name, schema, table, key } => {
                let mut report = catalog_report(catalog, SqlState::EXCLUSION_VIOLATION);
                report.constraint = Some(name.clone());
                report.schema = (!schema.is_empty()).then(|| schema.clone());
                report.table = Some(table.clone());
                report.detail = key.as_deref().and_then(stored_key)
                    .map(|key| format!("{key} conflicts with key {}.", key.trim_start_matches("Key ")));
                return Ok(report);
            }
            Catalog::IndexBuildConflict { name, schema, table, key } => {
                let mut report = catalog_report(catalog, SqlState::UNIQUE_VIOLATION);
                report.constraint = Some(name.clone());
                report.schema = (!schema.is_empty()).then(|| schema.clone());
                report.table = Some(table.clone());
                report.detail = key.as_deref().and_then(stored_key)
                    .map(|key| format!("{key} is duplicated."));
                return Ok(report);
            }
            Catalog::MissingReference { schema, table, constraint, reason } => {
                use ::catalog::ReferenceFailure;
                let mut report = catalog_report(catalog, SqlState::FOREIGN_KEY_VIOLATION);
                report.schema = Some(schema.to_string());
                report.table = Some(table.clone());
                report.constraint = Some(constraint.clone());
                report.detail = match reason.as_ref() {
                    ReferenceFailure::Removal { partition, key } => {
                        report.message = format!(r#"removing partition "{partition}" violates foreign key constraint "{constraint}""#);
                        let text = key.as_ref().and_then(|cols| stored_key(cols)).unwrap_or_else(|| "Key".into());
                        Some(format!(r#"{text} is still referenced from table "{table}"."#))
                    }
                    ReferenceFailure::PartialNull => Some("MATCH FULL does not allow mixing of null and nonnull key values.".into()),
                    ReferenceFailure::Missing { parent, key: None } =>
                        Some(format!(r#"Key is not present in table "{parent}"."#)),
                    ReferenceFailure::Missing { parent, key: Some(columns) } => stored_key(columns)
                        .map(|key| format!(r#"{key} is not present in table "{parent}"."#)),
                };
                return Ok(report);
            }
            Catalog::ForeignActionColumn(_) | Catalog::ForeignSystemColumn | Catalog::InvalidForeignKey(_) | Catalog::MissingPrimaryKey(_) | Catalog::ForeignKeyArity => Some(SqlState::INVALID_FOREIGN_KEY),
            Catalog::SingleStatisticsColumn => {
                let mut report = catalog_report(catalog, SqlState::INVALID_OBJECT_DEFINITION);
                report.detail = Some("Univariate statistics are already built for each individual non-virtual table column.".into());
                return Ok(report);
            }
            Catalog::StatisticsTooWide => Some(SqlState::TOO_MANY_COLUMNS),
            Catalog::UnivariateStatisticsKinds => Some(SqlState::FEATURE_NOT_SUPPORTED),
            Catalog::UnknownStatisticsKind(_) => Some(SqlState::SYNTAX_ERROR),
            Catalog::ColumnNameCollision(..) | Catalog::DuplicateStatisticsKey(_) | Catalog::DuplicateColumn => Some(SqlState::DUPLICATE_COLUMN),
            Catalog::UnsupportedAlter { kind, .. } | Catalog::InvalidSequenceOwner { kind, .. } => {
                let mut report = catalog_report(catalog, SqlState::WRONG_OBJECT_TYPE);
                report.detail = Some(format!("This operation is not supported for {kind}."));
                return Ok(report);
            }
            Catalog::TemporaryPersistence { .. } => Some(SqlState::INVALID_TABLE_DEFINITION),
            Catalog::UnpopulatedView(_) => Some(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE),
            Catalog::TypedTable(_) | Catalog::PartitionPersistence { .. } | Catalog::NotNullRequired(..) | Catalog::WrongObjectType | Catalog::NotSequence(_) => Some(SqlState::WRONG_OBJECT_TYPE),
            Catalog::UnexpectedColumnDependent(_) => Some(SqlState::INTERNAL_ERROR),
            Catalog::DatabaseOwnerTarget | Catalog::DatabaseOwnerMember | Catalog::RowTypeInUse(..) | Catalog::CompositeTypeInUse(..) | Catalog::UnsupportedView | Catalog::UnsupportedRoutineSecurity | Catalog::UnsupportedConstraint => Some(SqlState::FEATURE_NOT_SUPPORTED),
            Catalog::InvalidCatalog
            | Catalog::PartitionComparison(_)
            | Catalog::Storage(_)
            | Catalog::Transaction(_) => None,
        };
        if let Some(state) = state {
            return Ok(catalog_report(catalog, state));
        }
    }

    let report = if error.find::<error::resource::DiskFull>().is_some()
        || error
            .find::<io::Error>()
            .is_some_and(|e| e.kind() == io::ErrorKind::StorageFull)
    {
        Diagnostic::error(SqlState::DISK_FULL, "no space left on device")
    } else {
        Diagnostic::error(SqlState::INTERNAL_ERROR, "internal error")
    };
    Ok(report.with_log_detail(error.to_string()))
}

fn transaction(failure: Failure) -> Diagnostic {
    use Failure::*;
    let (state, message) = match failure {
        InvalidSavepoint => (
            SqlState::INVALID_SAVEPOINT_SPECIFICATION,
            "savepoint does not exist",
        ),
        ReadOnly => (
            SqlState::READ_ONLY_SQL_TRANSACTION,
            "transaction is read only",
        ),
        DuplicateKey { .. } => (SqlState::UNIQUE_VIOLATION, "duplicate key"),
        StatementTimedOut => (SqlState::QUERY_CANCELED, "canceling statement due to statement timeout"),
        Cancelled => (
            SqlState::QUERY_CANCELED,
            "canceling statement due to user request",
        ),
        TimedOut => return Diagnostic::transaction_timeout(),
        Conflict => (SqlState::LOCK_NOT_AVAILABLE, "row lock conflict"),
        StaleSchema | StaleWrite => (
            SqlState::SERIALIZATION_FAILURE,
            "transaction snapshot was invalidated",
        ),
        Serialization => (
            SqlState::SERIALIZATION_FAILURE,
            "could not serialize access due to read/write dependencies among transactions",
        ),
        Deadlock => (SqlState::DEADLOCK_DETECTED, "deadlock detected"),
        CommitUnknown => (
            SqlState::STATEMENT_COMPLETION_UNKNOWN,
            "transaction commit outcome is unknown",
        ),
        RollbackRequired => (
            SqlState::IN_FAILED_SQL_TRANSACTION,
            "current transaction is aborted, commands ignored until end of transaction block",
        ),
    };
    Diagnostic::error(state, message)
}

/// Map visible names to whether the actor may also read the old value.
/// A failing input can show a supplied value, but unique-key diagnostics
/// require SELECT on the entire key. Column IDs may differ on a partition.
#[derive(Clone, Default)]
pub(crate) enum RowDetails {
    #[default]
    Hidden,
    All,
    Columns(std::sync::Arc<std::collections::BTreeMap<Vec<u8>, bool>>),
}

impl RowDetails {
    pub(crate) fn restricted(
        access: &catalog::ColumnAccess, columns: &[catalog_types::Column],
        modified: impl Iterator<Item = u64>,
    ) -> Self {
        let modified = modified.collect::<std::collections::BTreeSet<_>>();
        let visible = columns.iter().filter_map(|column| {
            let read = access.allows(column.id, sql_types::postgres::acl::Privileges::SELECT);
            (read || modified.contains(&column.id)).then(|| (column.name.clone(), read))
        }).collect();
        Self::Columns(std::sync::Arc::new(visible))
    }

    fn can_read(&self, name: &[u8]) -> bool {
        match self {
            Self::All => true,
            Self::Hidden => false,
            Self::Columns(columns) => columns.get(name) == Some(&true),
        }
    }
}

/// A partition can have a different physical column order. Describe the
/// tuple in the statement target's order, keeping the leaf in the error.
pub(crate) fn failing_row(details: &RowDetails, style: sql_types::postgres::DateStyle, table: &catalog::Relation, row: &[values::ScalarValue]) -> Option<String> {
    let columns = table.codec().columns();
    let slots: Vec<_> = (0..columns.len()).collect();
    let order = table.leaf_slots(&slots).ok()?;
    failing_fields(details, style, columns, row, order.iter().copied(), Some(table))
}

pub(crate) fn failing_fields(
    details: &RowDetails, style: sql_types::postgres::DateStyle, columns: &[catalog_types::Column],
    row: &[values::ScalarValue], order: impl Iterator<Item = usize>, table: Option<&catalog::Relation>,
) -> Option<String> {
    let mut values = Vec::new();
    let mut names = Vec::new();
    for slot in order {
        let column = columns.get(slot)?;
        if column.visibility != catalog_types::ColumnVisibility::Visible {
            continue;
        }
        match details {
            RowDetails::Hidden => return None,
            RowDetails::Columns(columns) => {
                if !columns.contains_key(&column.name) { continue; }
                names.push(String::from_utf8_lossy(&column.name));
            }
            RowDetails::All => {}
        }
        let value = row.get(slot)?;
        let text = if table.is_some_and(|t| t.virtual_columns().contains(column.id)) {
            "virtual".to_owned()
        } else {
            let ty = diagnostic_type(&column.column_type.sql_type)?;
            let text = physical_expr::diagnostic_value(value, ty).ok()?;
            if ty == sql_types::Oid::DATE { style.format(text) } else { text }
        };
        values.push(text);
    }
    if values.is_empty() { return None; }
    let prefix = if names.is_empty() { String::new() } else { format!("({}) = ", names.join(", ")) };
    Some(format!("Failing row contains {prefix}({}).", values.join(", ")))
}

pub(crate) fn check_failure(
    details: &RowDetails,
    style: sql_types::postgres::DateStyle,
    error: error::Error,
    table: &catalog::Relation,
    row: &[values::ScalarValue],
) -> error::Error {
    let mut report = match error.downcast_ref() {
        Some(catalog::Error::CheckViolation { constraint, .. }) => {
            let mut report = Diagnostic::error(SqlState::CHECK_VIOLATION,
                format!(r#"new row for relation "{}" violates check constraint "{constraint}""#, table.name));
            report.constraint = Some(constraint.clone());
            report
        }
        Some(catalog::Error::PartitionViolation) => Diagnostic::error(SqlState::CHECK_VIOLATION,
            format!(r#"new row for relation "{}" violates partition constraint"#, table.name)),
        _ => return error,
    };
    report.detail = failing_row(details, style, table, row);
    report.schema = Some(table.schema_name.to_string());
    report.table = Some(table.name.clone());
    report.into()
}

fn stored_key(columns: &[(String, Option<sql_types::postgres::Oid>, values::ScalarValue)]) -> Option<String> {
    let names = columns.iter().map(|(name, _, _)| name.as_str()).collect::<Vec<_>>().join(", ");
    let values = columns.iter().map(|(_, ty, v)| physical_expr::diagnostic_value(v, (*ty)?).ok()).collect::<Option<Vec<_>>>()?;
    Some(format!("Key ({names})=({})", values.join(", ")))
}

fn exclusion_key(columns: &str, fields: &[String]) -> String {
    let values = fields.join(", ");
    format!("({columns})=({values})")
}

// Domain values use their base type's output. Named records and record
// arrays already carry their PostgreSQL text representation.
fn diagnostic_type(ty: &sql_types::SqlType) -> Option<sql_types::Oid> {
    let base = ty.base_type();
    base.builtin().or_else(|| {
        (base.is_composite() || base.record_element().is_some()).then_some(sql_types::Oid::TEXT)
    })
}

pub(crate) fn key_description<'a>(
    table: &catalog::Relation,
    fields: impl Iterator<Item = (usize, &'a values::ScalarValue)>,
) -> Option<String> {
    let mut names = Vec::new();
    let mut values = Vec::new();
    for (slot, value) in fields {
        let col = table.codec().columns().get(slot)?;
        names.push(String::from_utf8_lossy(&col.name));
        let ty = col.column_type.sql_type.base_type();
        values.push(if ty.is_named_enum() && !value.is_null() {
            value.view(ty).ok()?.named_enum_label().ok()?.to_owned()
        } else {
            physical_expr::diagnostic_value(value, diagnostic_type(ty)?).ok()?
        });
    }
    Some(format!("Key ({})=({})", names.join(", "), values.join(", ")))
}

pub(crate) fn write_failure(
    details: &RowDetails,
    style: sql_types::postgres::DateStyle,
    error: crate::RowStoreError,
    table: &catalog::Relation,
    row: &[values::ScalarValue],
) -> error::Error {
    use crate::RowStoreError;
    let mut diagnostic = match error {
        RowStoreError::NotNull { slot } => {
            let column = String::from_utf8_lossy(&table.codec().columns()[slot].name);
            let mut report = Diagnostic::error(
                    SqlState::NOT_NULL_VIOLATION,
                    format!(
                        "null value in column \"{column}\" of relation \"{}\" violates not-null constraint",
                        table.name
                    ),
                );
            report.column = Some(column.into_owned());
            report.detail = failing_row(details, style, table, row);
            report
        }
        RowStoreError::DuplicateKey { tablet } | RowStoreError::ExclusionConflict { tablet, .. } => {
            let Some((constraint, slots)) = table.unique_key(tablet) else {
                return error.into();
            };
            let exclusion = table.index_for_tablet(tablet).is_some_and(|i| i.exclusion);
            let mut report = if exclusion {
                Diagnostic::error(SqlState::EXCLUSION_VIOLATION,
                    format!(r#"conflicting key value violates exclusion constraint "{constraint}""#))
            } else {
                Diagnostic::error(SqlState::UNIQUE_VIOLATION,
                    format!(r#"duplicate key value violates unique constraint "{constraint}""#))
            };
            report.constraint = Some(constraint);
            let visible = slots.as_ref().is_some_and(|slots| slots.iter().all(|&i| {
                details.can_read(&table.codec().columns()[i].name)
            }));
            if let RowStoreError::ExclusionConflict { attempted, existing, .. } = &error {
                if visible || matches!(details, RowDetails::All) {
                    if let Some(index) = table.index_for_tablet(tablet) {
                        let columns = index.exclusion_fields.join(", ");
                        let key=|fields:&[String]|{
                            let mut fields=fields.to_vec();
                            if let Some(slots)=&slots {
                                for (field,&slot) in fields.iter_mut().zip(slots){
                                    let ty=&table.codec().columns()[slot].column_type.sql_type;
                                    if ty.oid()==sql_types::Oid::TS_RANGE{
                                        if let Some(s)=sql_types::postgres::range::timestamp::format(field,style){*field=s;}
                                    }
                                }
                            }
                            exclusion_key(&columns,&fields)
                        };
                        report.detail = Some(format!("Key {} conflicts with existing key {}.",
                            key(attempted),key(existing)));
                    }
                }
            } else if let Some(slots) = slots.filter(|_| visible) {
                report.detail = key_description(table, slots.iter().map(|&i| (i, &row[i])))
                    .map(|key| if exclusion {
                        format!("{key} conflicts with existing key {}.", key.trim_start_matches("Key "))
                    } else { format!("{key} already exists.") });
            } else if matches!(details, RowDetails::All) {
                report.detail = table.index_for_tablet(tablet).and_then(|index| {
                    let (label, ty) = index.expression_key.as_ref()?;
                    let target = table.index_target(index.oid).ok()?;
                    let [row_store::KeyPart::Expression(expr, _)] = target.parts.as_slice() else { return None };
                    let value = expr.evaluate(row).ok()?;
                    let text = physical_expr::diagnostic_value(&value, *ty).ok()?;
                    Some(format!("Key ({label})=({text}) already exists."))
                });
            }
            report
        }
        RowStoreError::Engine(error) => return error,
        other => return other.into(),
    };
    diagnostic.schema = Some(table.schema_name.to_string());
    diagnostic.table = Some(table.name.to_string());
    diagnostic.into()
}

pub(crate) fn deferred_arbiter(table: &catalog::Relation, index: &catalog::IndexDescriptor) -> error::Error {
    let mut report = Diagnostic::error(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
        "ON CONFLICT does not support deferrable unique constraints/exclusion constraints as arbiters");
    report.schema = Some(table.schema_name.to_string());
    report.table = Some(table.name.to_string());
    report.constraint = Some(String::from_utf8_lossy(&index.name).into_owned());
    report.into()
}

pub(crate) fn duplicate_index(table: &catalog::Relation, name: &[u8]) -> error::Error {
    let constraint = String::from_utf8_lossy(name);
    let mut diagnostic = Diagnostic::error(
        SqlState::UNIQUE_VIOLATION,
        format!("could not create unique index \"{constraint}\""),
    );
    diagnostic.schema = Some(table.schema_name.to_string());
    diagnostic.table = Some(table.name.to_string());
    diagnostic.constraint = Some(constraint.into_owned());
    diagnostic.into()
}

pub(crate) fn with_assignment_target(error: error::Error, table: &catalog::Relation) -> error::Error {
    with_assignment_columns(error, &table.name, table.codec().columns())
}

pub(crate) fn with_assignment_columns(
    error: error::Error, name: &str, columns: &[catalog_types::Column],
) -> error::Error {
    let Some(assignment) = error.downcast_ref::<physical_expr::AssignmentDiagnostic>() else {
        return error;
    };
    let Some(column) = columns
        .iter()
        .find(|c| c.id == assignment.site.column)
    else {
        return error;
    };
    let mut diagnostic = assignment.diagnostic();
    diagnostic.table = Some(name.to_string());
    diagnostic.column = Some(String::from_utf8_lossy(&column.name).into_owned());
    let base = column.column_type.sql_type.base_type();
    if let (AssignmentIssue::TooLong, Some(length)) = (assignment.issue, base.max_chars()) {
        let type_name = match base {
            declaration if declaration.is_varchar() => Some("character varying"),
            declaration if declaration.is_char() => Some("character"),
            _ => None,
        };
        if let Some(type_name) = type_name {
            diagnostic.message = format!("value too long for type {type_name}({length})");
        }
    }
    diagnostic.into()
}
pub(crate) fn parallel_write(command: &str) -> error::Error {
    Diagnostic::error(
        SqlState::INVALID_TRANSACTION_STATE,
        format!("cannot execute {command} during a parallel operation"),
    ).into()
}
