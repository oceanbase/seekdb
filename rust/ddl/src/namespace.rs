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

use super::Ddl;

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub fn set_row_security(&self, table: catalog::TableName<'_>, enabled: bool) -> error::Result<()> {
        self.execute(|edit| Ok(edit.set_row_security(table, enabled)?))
    }

    pub fn force_row_security(&self, table: catalog::TableName<'_>, forced: bool) -> error::Result<()> {
        self.execute(|edit| Ok(edit.force_row_security(table, forced)?))
    }

    pub fn create_policy(&self, table: catalog::TableName<'_>, name: &str, roles: &[catalog::Oid], command: &str, permissive: bool,
        using: Option<query::Expr>, check: Option<catalog::PolicyCheck<'_>>) -> error::Result<()> {
        self.execute(|edit| Ok(edit.create_policy(table, name, roles, command, permissive, using, check)?))
    }

    pub fn drop_policy(&self, table: catalog::TableName<'_>, name: &str) -> error::Result<()> {
        self.execute(|edit| {
            let root = edit.policy_for_drop(table, name)?;
            self.delete_objects(&edit, &[root], catalog::DropBehavior::Restrict, &mut [])
        })
    }

    pub fn create_support(&self, name: catalog::TableName<'_>, definition: catalog::SupportDefinition) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_support(name, definition)?))
    }

    pub fn drop_support(&self, kind: catalog::SupportKind, oid: catalog::Oid,
        behavior: catalog::DropBehavior, path: catalog::SearchPath<'_>,
    ) -> error::Result<Vec<String>> {
        self.execute(|catalog| {
            let root = catalog.support_for_drop(kind, oid)?;
            self.delete_with_notices(&catalog, &[root], behavior, &mut [], path)
        })
    }

    pub fn transfer(&self, object: catalog::SchemaObject<'_>, schema: &str) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.transfer(object, schema)?))
    }

    pub fn create_schema(&self, name: &str, if_absent: bool) -> error::Result<()> {
        self.execute(|catalog| {
            catalog
                .create_schema(name, if_absent)
                .map_err(error::Error::from)
        })
    }

    pub fn rename_type(&self, oid: catalog::Oid, domain: bool, dest: &str) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.rename_type(oid, domain, dest)?))
    }

    pub fn rename_schema(&self, name: &str, dest: &str) -> error::Result<()> {
        self.execute(|catalog| {
            catalog
                .rename_schema(name, dest)
                .map_err(error::Error::from)
        })
    }

    pub fn drop_schemas<'a>(
        &self,
        mut names: Vec<&'a str>,
        behavior: catalog::DropBehavior,
        if_exists: bool,
        path: catalog::SearchPath<'_>,
    ) -> error::Result<(Vec<&'a str>, Vec<String>)> {
        let mut ordered = names.clone();
        ordered.sort_unstable();
        ordered.dedup();
        self.execute(|catalog| {
            let mut locked = std::collections::BTreeMap::new();
            let mut missing = std::collections::BTreeSet::new();
            for name in ordered {
                match catalog.lock_schema_for_drop(name) {
                    Err(catalog::Error::SchemaNotFound) => { missing.insert(name); }
                    value => { locked.insert(name, value?); }
                }
            }
            // Locks are acquired by name. Dependency traversal follows
            // the original target list, including for unsorted names.
            let roots = names.iter().filter_map(|name| locked.remove(name)).collect::<Vec<_>>();
            names.retain(|name| missing.contains(name));
            if let Some(name) = names.first().filter(|_| !if_exists) {
                return Err(catalog::Error::MissingSchema((*name).into()).into());
            }
            let dropped = self.delete_with_notices(&catalog, &roots, behavior, &mut [], path)?;
            Ok((names, dropped))
        })
    }

    pub fn create_foreign_object(&self, name: &str, wrapper: Option<&str>) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.create_foreign_object(name, wrapper)?))
    }

    pub fn drop_foreign_object(
        &self, kind: catalog::ForeignObject, name: &str, behavior: catalog::DropBehavior, path: catalog::SearchPath<'_>,
    ) -> error::Result<Option<Vec<String>>> {
        self.execute(|catalog| {
            let Some(root) = catalog.lock_foreign_object(kind, name)? else { return Ok(None) };
            self.delete_with_notices(&catalog, &[root], behavior, &mut [], path).map(Some)
        })
    }

    pub fn create_publication(
        &self,
        name: &str,
        tables: &[catalog::PublicationTable<'_>],
        schemas: &[&str],
        options: catalog::PublicationOptions,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.create_publication(name, tables, schemas, options)?))
    }

    pub fn drop_publications<'a>(
        &self,
        names: &[&'a str],
        if_exists: bool,
    ) -> error::Result<Vec<&'a str>> {
        self.execute(|catalog| {
            let mut roots = Vec::new();
            let mut skipped = Vec::new();
            for &name in names {
                match catalog.lock_publication_for_drop(name)? {
                    Some(root) => roots.push(root),
                    None if if_exists => skipped.push(name),
                    None => return Err(catalog::Error::PublicationNotFound(name.into()).into()),
                }
            }
            if !roots.is_empty() {
                self.delete_objects(&catalog, &roots, catalog::DropBehavior::Restrict, &mut [])?;
            }
            Ok(skipped)
        })
    }

    pub fn create_role(&self, definition: catalog::RoleDefinition<'_>) -> error::Result<()> {
        self.catalog.lock_settings(&self.storage)?;
        self.execute_cluster(|catalog| Ok(catalog.create_role(self.actor, definition)?))
    }

    pub fn alter_role(&self, name: &str, options: catalog::RoleOptions) -> error::Result<()> {
        self.catalog.lock_settings(&self.storage)?;
        self.execute_cluster(|catalog| Ok(catalog.alter_role(self.actor, name, options)?))
    }

    pub fn drop_roles<'a>(&self, session: catalog::Oid, names: &[&'a str], if_exists: bool, path: catalog::SearchPath<'_>)
        -> error::Result<Vec<&'a str>> {
        self.catalog.lock_settings(&self.storage)?;
        self.execute_cluster(|catalog| Ok(catalog.drop_roles(self.actor, session, names, if_exists, self.catalog.database_oid(), path)?))
    }

    pub fn reassign_owned(&self, roles: &[&str], to: &str) -> error::Result<()> {
        self.catalog.lock_settings(&self.storage)?;
        self.execute(|catalog| Ok(catalog.reassign_owned(roles, to)?))
    }

    pub fn drop_owned(
        &self, roles: &[&str], behavior: catalog::DropBehavior, path: catalog::SearchPath<'_>,
    ) -> error::Result<Vec<String>> {
        self.catalog.lock_settings(&self.storage)?;
        self.execute(|catalog| {
            let roots = catalog.prepare_drop_owned(roles)?;
            // A CASCADE may remove a relation whose ACL was just rewritten.
            // Read the staged ACL and its dependencies in the same savepoint.
            self.with_catalog(|catalog| {
                self.delete_with_notices(&catalog, &roots, behavior, &mut [], path)
            })
        })
    }

    // Waiting for the role lock can outlive a concurrent DROP or a
    // replacement of the same name. Bind targets only after that wait.
    fn with_grant_targets<T>(
        &self,
        resolve: impl FnOnce(catalog::Resolver<'_, '_>) -> error::Result<Vec<catalog::Oid>>,
        apply: impl FnOnce(&catalog::CatalogEdit<'_>, &[catalog::Oid]) -> error::Result<T>,
    ) -> error::Result<T> {
        self.catalog.lock_settings(&self.storage)?;
        self.execute(|catalog| {
            let ids = resolve(catalog.resolver())?;
            apply(&catalog, &ids)
        })
    }

    pub fn change_function_privileges(
        &self, grantees: &[&str], modes: Option<sql_types::postgres::acl::Privileges>,
        change: catalog::PrivilegeChange,
        resolve: impl FnOnce(catalog::Resolver<'_, '_>) -> error::Result<Vec<catalog::Oid>>,
    ) -> error::Result<Vec<String>> {
        self.with_grant_targets(resolve, |catalog, ids| {
            Ok(catalog.change_function_privileges(ids, grantees, modes, change)?)
        })
    }

    pub fn change_type_privileges(
        &self, domain: bool, grantees: &[&str], modes: Option<sql_types::postgres::acl::Privileges>,
        change: catalog::PrivilegeChange,
        resolve: impl FnOnce(catalog::Resolver<'_, '_>) -> error::Result<Vec<catalog::Oid>>,
    ) -> error::Result<()> {
        self.with_grant_targets(resolve, |catalog, ids| {
            Ok(catalog.change_type_privileges(ids, domain, grantees, modes, change)?)
        })
    }

    pub fn change_scope_privileges(
        &self, kind: catalog::AclKind, names: &[&str], grantees: &[&str],
        modes: Option<sql_types::postgres::acl::Privileges>, change: catalog::PrivilegeChange,
    ) -> error::Result<()> {
        self.catalog.lock_settings(&self.storage)?;
        self.execute(|catalog| Ok(catalog.change_scope_privileges(kind, names, grantees, modes, change)?))
    }

    pub fn alter_default_privileges(
        &self, owners: &[&str], schemas: &[&str], kind: catalog::AclKind, grantees: &[&str],
        modes: Option<sql_types::postgres::acl::Privileges>, change: catalog::PrivilegeChange,
    ) -> error::Result<()> {
        self.catalog.lock_settings(&self.storage)?;
        self.execute(|catalog| Ok(catalog.alter_default_privileges(owners, schemas, kind, grantees, modes, change)?))
    }

    pub fn change_memberships(
        &self, roles: &[&str], members: &[&str], change: catalog::MembershipChange,
        grantor: Option<&str>, group: bool,
    ) -> error::Result<Vec<catalog::MembershipNotice>> {
        // Take the shared-catalog writer lock before the snapshot. This
        // serializes concurrent cycle checks even across different databases.
        self.catalog.lock_settings(&self.storage)?;
        self.execute_cluster(|catalog| Ok(catalog.change_memberships(
            self.actor, roles, members, change, grantor, group,
        )?))
    }

    pub fn change_owner(&self, name: catalog::TableName<'_>, expected: catalog::RelationVersion, to: &str) -> error::Result<()> {
        self.catalog.lock_settings(&self.storage)?;
        self.execute(|catalog| Ok(catalog.change_owner(name, expected, to)?))
    }

    pub fn create_tablespace(&self, name: &str) -> error::Result<()> {
        self.catalog.lock_settings(&self.storage)?;
        self.execute_cluster(|catalog| Ok(catalog.create_tablespace(self.actor, name)?))
    }

    pub fn drop_tablespace(&self, name: &str) -> error::Result<bool> {
        self.catalog.lock_settings(&self.storage)?;
        self.execute_cluster(|catalog| Ok(catalog.drop_tablespace(self.actor, name)?))
    }

    pub fn create_database(&self, name: &str) -> error::Result<()> {
        self.execute_cluster(|catalog| {
            catalog
                .stage_create_database(name)
                .map_err(error::Error::from)
        })
    }

    pub fn alter_defaults(&self, database: Option<&str>, role: Option<&str>,
        key: Option<&str>, value: Option<&str>) -> error::Result<()> {
        self.catalog.lock_settings(&self.storage)?;
        self.execute_cluster(|catalog| Ok(catalog.alter_defaults(database, role, key, value)?))
    }

    pub fn drop_database(&self, name: &str) -> error::Result<()> {
        self.catalog.lock_settings(&self.storage)?;
        self.execute_cluster(|catalog| {
            let drop = catalog.prepare_drop_database(name)?;
            // Retire the entire database, including its private metadata.
            // Its layout and sequence records need no individual tombstones.
            self.storage.retire(drop.tablets())?;
            catalog
                .stage_drop_database(drop)
                .map_err(error::Error::from)
        })
    }
}
