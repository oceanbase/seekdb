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

//! ACL, membership and policy edits with their object and role locks.
use crate::Ddl;
use catalog::TableName;

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub(super) fn set_row_security(&self, table: catalog::TableName<'_>, enabled: bool) -> error::Result<()> {
        self.execute(|edit| Ok(edit.set_row_security(table, enabled)?))
    }

    pub(super) fn force_row_security(&self, table: catalog::TableName<'_>, forced: bool) -> error::Result<()> {
        self.execute(|edit| Ok(edit.force_row_security(table, forced)?))
    }

    pub(super) fn create_policy(&self, table: catalog::TableName<'_>, name: &str, roles: &[catalog::Oid], command: &str, permissive: bool,
        using: Option<query::Expr>, check: Option<catalog::PolicyCheck<'_>>) -> error::Result<()> {
        self.execute(|edit| Ok(edit.create_policy(table, name, roles, command, permissive, using, check)?))
    }

    pub(super) fn drop_policy(&self, table: catalog::TableName<'_>, name: &str, if_exists: bool) -> error::Result<()> {
        self.execute(|edit| {
            let root = match edit.policy_for_drop(table, name) {
                Err(catalog::Error::MissingMember("policy", _)) if if_exists => return Ok(()),
                result => result?,
            };
            self.delete_objects(&edit, &[root], catalog::DropBehavior::Restrict, &mut [])
        })
    }

    pub(super) fn change_relation_privileges(
        &self, mut names: Vec<TableName<'_>>, grantees: &[&str],
        rights: Option<sql_types::postgres::acl::Privileges>,
        columns: &[(&str, sql_types::postgres::acl::Privileges)], change: catalog::PrivilegeChange, explicit: bool,
    ) -> error::Result<Vec<catalog::GrantWarning>> {
        self.catalog.pin_roles(&self.storage)?;
        names.sort_unstable_by_key(|name| (name.schema, name.table));
        names.dedup_by_key(|name| (name.schema, name.table));
        self.execute(|catalog| {
            let mut warnings = Vec::new();
            for name in names {
                warnings.extend(catalog.change_relation_privileges(name, grantees, rights, columns, change, explicit)?);
            }
            Ok(warnings)
        })
    }

    fn with_grant_targets<T>(
        &self,
        resolve: impl FnOnce(catalog::Resolver<'_, '_>) -> error::Result<Vec<catalog::Oid>>,
        apply: impl FnOnce(&catalog::CatalogEdit<'_>, &[catalog::Oid]) -> error::Result<T>,
    ) -> error::Result<T> {
        self.execute_with_role_dependencies(|catalog| {
            let ids = resolve(catalog.resolver())?;
            apply(&catalog, &ids)
        })
    }

    pub(super) fn change_function_privileges(
        &self, kind: &'static str, grantees: &[&str], modes: Option<sql_types::postgres::acl::Privileges>,
        change: catalog::PrivilegeChange,
        resolve: impl FnOnce(catalog::Resolver<'_, '_>) -> error::Result<Vec<catalog::Oid>>,
    ) -> error::Result<Vec<String>> {
        self.with_grant_targets(resolve, |catalog, ids| {
            Ok(catalog.change_function_privileges(kind, ids, grantees, modes, change)?)
        })
    }

    pub(super) fn change_type_privileges(
        &self, domain: bool, grantees: &[&str], modes: Option<sql_types::postgres::acl::Privileges>,
        change: catalog::PrivilegeChange,
        resolve: impl FnOnce(catalog::Resolver<'_, '_>) -> error::Result<Vec<catalog::Oid>>,
    ) -> error::Result<Vec<String>> {
        self.with_grant_targets(resolve, |catalog, ids| {
            Ok(catalog.change_type_privileges(ids, domain, grantees, modes, change)?)
        })
    }

    pub(super) fn change_scope_privileges(
        &self, kind: catalog::AclKind, names: &[&str], grantees: &[&str],
        modes: Option<sql_types::postgres::acl::Privileges>, change: catalog::PrivilegeChange,
    ) -> error::Result<Vec<String>> {
        self.execute_with_role_dependencies(|edit| {
            Ok(edit.change_scope_privileges(kind, names, grantees, modes, change)?)
        })
    }

    pub(super) fn alter_default_privileges(
        &self, owners: &[&str], schemas: &[&str], kind: catalog::AclKind, grantees: &[&str],
        modes: Option<sql_types::postgres::acl::Privileges>, change: catalog::PrivilegeChange,
    ) -> error::Result<()> {
        // Object creation still takes the shared settings lock to read defaults.
        // Wait for selected default ACL rows before trying the writer lock.
        self.storage.with_savepoint(|| {
            let snapshot = self.storage.view()?;
            let edit = self.catalog_edit(snapshot.as_ref())?;
            self.catalog.lock_drop_targets(&self.storage, || edit.lock_default_acls(owners, schemas, kind))?;
            self.execute(|catalog| Ok(catalog.alter_default_privileges(owners, schemas, kind, grantees, modes, change)?))
        })
    }

    pub(super) fn change_memberships(
        &self, request: catalog::MembershipRequest<'_>,
    ) -> error::Result<Vec<catalog::MembershipNotice>> {
        self.storage.with_savepoint(|| self.catalog.change_memberships(&self.storage, self.actor, request))
    }

    pub(crate) fn change_owner(&self, name: catalog::TableName<'_>, expected: catalog::RelationVersion, to: &str) -> error::Result<()> {
        self.execute_with_role_dependencies(|catalog| Ok(catalog.change_owner(name, expected, to)?))
    }
}
