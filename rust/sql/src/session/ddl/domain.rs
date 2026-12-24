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

use super::{Ddl, Notices, Session};
use crate::rows::table_name;
use catalog::{Resolver, TableName};

impl Session {
    pub(super) fn create_domain(
        &self,
        ddl: &Ddl<'_>,
        resolver: Resolver<'_, '_>,
        target: crate::TableReference<'_>,
        base: &parser::Node,
        attributes: &[parser::Node],
    ) -> error::Result<()> {
        let name = resolver.creation_target(table_name(target)?)?;
        // The domain depends on its declared base type. Creating it
        // does not materialize a column or require a table codec.
        let declared = if let Some(oid) = ::ddl::command::declared_type_oid(resolver, base)? {
            let row = resolver
                .type_definition(oid)?
                .ok_or(catalog::Error::InvalidCatalog)?;
            if row.typtype == "p" {
                return Err(sql_error::Diagnostic::error(sql_error::SqlState::DATATYPE_MISMATCH,
                    format!(r#""{}" is not a valid base type for a domain"#, row.typname))
                    .at_offset(base.span().start).into());
            }
            // Built-in character and numeric arrays need the element typmod
            // from the declaration. Do not replace it with an unbounded OID.
            (row.typtype == "d" || (row.typelem != catalog::Oid::INVALID
                && !matches!(oid, catalog::Oid::BPCHAR_ARRAY | catalog::Oid::VARCHAR_ARRAY | catalog::Oid::NUMERIC_ARRAY)))
                .then(|| resolver.resolve_type(oid, -1, row.typcollation))
                .transpose()?
        } else {
            None
        };
        let ty = if let Some(ty) = declared {
            ty
        } else {
            let mut column = ::ddl::command::columns::bind_column_type(1, target.name, base, true, true)
                .map_err(::ddl::command::column_error)?;
            ::ddl::command::resolve_column_type(resolver, base, &mut column)?;
            let declared = column.sql_type.ok_or_else(sql_error::unsupported)?;
            // PostgreSQL stores the base OID, typmod and collation. The LOB
            // storage tier of a table column is not part of a domain type.
            resolver.resolve_type(declared.oid(), declared.typmod(), declared.collation_oid())?
        };
        use parser::NodeKind as K;
        use sql_error::{Diagnostic, SqlState};
        let mut default = None;
        let mut nullability = None;
        let mut checks = Vec::new();
        for attr in attributes {
            let invalid = SqlState::INVALID_OBJECT_DEFINITION;
            let syntax = SqlState::SYNTAX_ERROR;
            let unsupported = SqlState::FEATURE_NOT_SUPPORTED;
            let (state, message) = match attr.kind() {
                K::ColumnDefault => {
                    if default.is_none() {
                        default = attr.domain_default();
                        continue;
                    }
                    (syntax, "multiple default expressions")
                }
                K::Nullable | K::NotNull => {
                    let not_null = attr.kind() == K::NotNull;
                    match nullability.replace(not_null) {
                        Some(previous) if previous != not_null => (syntax, "conflicting NULL/NOT NULL constraints"),
                        Some(true) => (invalid, "redundant NOT NULL constraint definition"),
                        _ if attr.not_null_no_inherit() => (invalid, "not-null constraints for domains cannot be marked NO INHERIT"),
                        _ => {
                            if not_null { checks.push(attr); }
                            continue;
                        }
                    }
                }
                K::CheckConstraint => {
                    if !attr.check_constraint().ok_or_else(sql_error::syntax)?.no_inherit {
                        checks.push(attr);
                        continue;
                    }
                    (invalid, "check constraints for domains cannot be marked NO INHERIT")
                }
                K::UniqueKey => (syntax, "unique constraints not possible for domains"),
                K::ColumnPrimaryKey => (syntax, "primary key constraints not possible for domains"),
                K::ForeignKey => (syntax, "foreign key constraints not possible for domains"),
                K::IdentityColumn => (unsupported, "specifying GENERATED not supported for domains"),
                K::ConstraintTiming | K::ConstraintInitially =>
                    (unsupported, "specifying constraint deferrability not supported for domains"),
                K::Enforced | K::NotEnforced =>
                    (invalid, "specifying constraint enforceability not supported for domains"),
                K::Collation if ty.collation_oid() == catalog::Oid::INVALID => {
                    return Err(Diagnostic::error(SqlState::DATATYPE_MISMATCH,
                        format!("collations are not supported by type {}", resolver.format_type(ty.oid(), None)?))
                        .at_offset(base.span().start).into());
                }
                _ => return Err(sql_error::unsupported()),
            };
            return Err(Diagnostic::error(state, message).at_offset(attr.span().start).into());
        }
        let default = default.filter(|n| n.kind() != parser::NodeKind::Null || ty.is_domain());
        if !ty.supports_value() && (default.is_some() || !checks.is_empty()) {
            return Err(sql_error::unsupported());
        }
        let default = self.bind_domain_default(name, resolver, &ty, default)?;

        let checks = checks
            .iter()
            .map(|node| {
                if node.kind() == parser::NodeKind::NotNull {
                    let name = std::str::from_utf8(node.as_text())?;
                    let name = (!name.is_empty()).then(|| name.to_owned());
                    return Ok(catalog::DomainCheck { name, expression: None, validated: true });
                }
                let check = node.check_constraint().ok_or_else(sql_error::syntax)?;
                self.bind_domain_check(name, resolver, &ty, check)
            })
            .collect::<error::Result<Vec<_>>>()?;
        ddl.create_domain(name, ty, default, checks)
    }

    fn bind_domain_default(
        &self, name: TableName<'_>, resolver: Resolver<'_, '_>,
        ty: &sql_types::SqlType, default: Option<&parser::Node>,
    ) -> error::Result<Option<query::Expr>> {
        default
            .map(|expr| {
                let scope = catalog_types::Table {
                    id: catalog::Oid::INVALID,
                    schema: name.schema.as_bytes().to_vec(),
                    version: std::num::NonZeroU64::MIN,
                    columns: Vec::new(),
                };
                let value = self.bind_row_expression(
                    name,
                    resolver,
                    scope,
                    expr,
                    ddl::ExpressionUse::Assignment(ty.clone()),
                )?;
                // Verify the expression has an executable assignment. Only
                // literal inputs are evaluated while creating the domain.
                let program = codegen::default_assignment(&value, ty.clone())
                    .map_err(|_| sql_error::unsupported())?;
                if expr.literal().is_some() {
                    program.evaluate(&[])?;
                }
                Ok::<_, error::Error>(value)
            })
            .transpose()
    }

    pub(super) fn alter_domain(
        &self,
        ddl: &Ddl<'_>,
        resolver: Resolver<'_, '_>,
        name: TableName<'_>,
        action: &parser::Node,
        behavior: ddl::DropBehavior,
        notices: &mut Notices,
    ) -> error::Result<()> {
        use parser::AlterConstraintSyntax::*;
        let (schema, ty) = resolver.resolve_domain(name)?;
        let name = TableName { schema: &schema, ..name };
        let oid = ty.oid();
        if action.kind() == parser::NodeKind::ColumnDefault {
            let default = action.domain_default().filter(|n| n.kind() != parser::NodeKind::Null);
            let value = self.bind_domain_default(name, resolver, ty.base_type(), default)?;
            return ddl.change_domain_default(oid, value);
        }
        if action.kind() == parser::NodeKind::NotNull {
            let name = std::str::from_utf8(action.as_text())?;
            return ddl.add_domain_check(oid, catalog::DomainCheck {
                name: (!name.is_empty()).then(|| name.to_owned()),
                expression: None, validated: true,
            });
        }
        if action.kind() == parser::NodeKind::Nullable {
            return ddl.drop_domain_not_null(oid);
        }
        if matches!(action.kind(), parser::NodeKind::Enforced | parser::NodeKind::NotEnforced) {
            let property = if action.kind() == parser::NodeKind::Enforced { "ENFORCED" } else { "NOT ENFORCED" };
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                format!("CHECK constraints cannot be marked {property}")).at_offset(action.span().start).into());
        }
        match action.alter_constraint() {
            Some(AddCheck(check)) => {
                let check = self.bind_domain_check(name, resolver, &ty, check)?;
                ddl.add_domain_check(oid, check)
            }
            Some(Rename(from, to)) => ddl.rename_domain_constraint(
                oid, std::str::from_utf8(from)?, std::str::from_utf8(to)?,
            ),
            Some(Validate(raw)) => ddl.validate_domain_check(oid, std::str::from_utf8(raw)?),
            Some(DropNamed {
                name: raw,
                if_exists,
            }) => {
                let constraint = std::str::from_utf8(raw)?;
                if !ddl.drop_domain_check(oid, constraint, behavior, if_exists)? {
                    notices.push((
                        sql_error::SqlState::SUCCESSFUL_COMPLETION,
                        format!(
                            r#"constraint "{constraint}" of domain "{}" does not exist, skipping"#,
                            name.table
                        ),
                    ));
                }
                Ok(())
            }
            _ => Err(sql_error::syntax()),
        }
    }

    fn bind_domain_check(
        &self,
        name: TableName<'_>,
        resolver: Resolver<'_, '_>,
        ty: &sql_types::SqlType,
        check: parser::CheckConstraintSyntax<'_>,
    ) -> error::Result<catalog::DomainCheck> {
        if !check.enforced || check.no_inherit || check.duplicate_enforcement.is_some() {
            return Err(sql_error::unsupported());
        }
        let expression = self.bind_domain_predicate(name, resolver, ty, check.expression)?;
        Ok(catalog::DomainCheck {
            name: check
                .name
                .map(std::str::from_utf8)
                .transpose()?
                .map(str::to_owned),
            expression: Some(expression),
            validated: !check.not_valid,
        })
    }

    pub(super) fn bind_domain_predicate(
        &self, name: TableName<'_>, resolver: Resolver<'_, '_>, ty: &sql_types::SqlType,
        expression: &parser::Node,
    ) -> error::Result<query::Expr> {
        let scope = catalog_types::Table {
            id: catalog::Oid::INVALID,
            schema: name.schema.as_bytes().to_vec(),
            version: std::num::NonZeroU64::MIN,
            columns: vec![catalog_types::Column {
                id: 1,
                name: b"value".to_vec(),
                width: catalog_types::ColumnWidth::Default,
                visibility: catalog_types::ColumnVisibility::Visible,
                not_null_for_read: false,
                generated: false,
                auto_increment: false,
                column_type: binding::column_type(ty.base_type().clone(), true)?,
            }],
        };

        self.bind_row_expression(name, resolver, scope, expression, ddl::ExpressionUse::Check)
    }
}
