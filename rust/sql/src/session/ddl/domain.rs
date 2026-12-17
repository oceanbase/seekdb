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
        default: Option<&parser::Node>,
        checks: &[parser::Node],
    ) -> error::Result<()> {
        let name = resolver.creation_target(table_name(target)?)?;
        // The domain depends on its declared base type. Creating it
        // does not materialize a column or require a table codec.
        let declared = if let Some(oid) = crate::ddl::declared_type_oid(resolver, base)? {
            let row = resolver
                .type_definition(oid)?
                .ok_or(catalog::Error::InvalidCatalog)?;
            (row.typtype == "d" || row.typelem != catalog::Oid::INVALID)
                .then(|| resolver.resolve_type(oid, -1, row.typcollation))
                .transpose()?
        } else {
            None
        };
        let ty = if let Some(ty) = declared {
            ty
        } else {
            let mut column = binding::ddl::bind_column_type(1, target.name, base, true, true)
                .map_err(crate::ddl::column_error)?;
            crate::ddl::resolve_column_type(resolver, base, &mut column)?;
            let declared = column.sql_type.ok_or_else(sql_error::unsupported)?;
            // PostgreSQL stores the base OID, typmod and collation. The LOB
            // storage tier of a table column is not part of a domain type.
            resolver.resolve_type(declared.oid(), declared.typmod(), declared.collation_oid())?
        };
        let default = default.filter(|n| n.kind() != parser::NodeKind::Null || ty.is_domain());
        if !ty.supports_value() && (default.is_some() || !checks.is_empty()) {
            return Err(sql_error::unsupported());
        }
        let default = default
            .map(|expr| {
                let scope = catalog_types::Table {
                    id: catalog::Oid::INVALID,
                    schema: name.schema.as_bytes().to_vec(),
                    version: std::num::NonZeroU64::MIN,
                    has_triggers: false,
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
                let program = codegen::row_assignment(&value, &[], ty.clone())
                    .map_err(|_| sql_error::unsupported())?;
                if expr.literal().is_some() {
                    program.evaluate(&[])?;
                }
                Ok::<_, error::Error>(value)
            })
            .transpose()?;

        let checks = checks
            .iter()
            .map(|node| {
                if node.kind() == parser::NodeKind::NotNull {
                    return Ok(catalog::DomainCheck { name: None, expression: None, validated: true });
                }
                let check = node.check_constraint().ok_or_else(sql_error::syntax)?;
                self.bind_domain_check(name, resolver, &ty, check)
            })
            .collect::<error::Result<Vec<_>>>()?;
        ddl.create_domain(name, ty, default, checks)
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
        match action.alter_constraint() {
            Some(AddCheck(check)) => {
                let check = self.bind_domain_check(name, resolver, &ty, check)?;
                ddl.add_domain_check(oid, check)
            }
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
        let scope = catalog_types::Table {
            id: catalog::Oid::INVALID,
            schema: name.schema.as_bytes().to_vec(),
            version: std::num::NonZeroU64::MIN,
            has_triggers: false,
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

        let expression = self.bind_row_expression(
            name,
            resolver,
            scope,
            check.expression,
            ddl::ExpressionUse::Check,
        )?;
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
}
