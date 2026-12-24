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

//! Execute one command inside the caller's transaction. A retry must lower a fresh command.
use super::*;
use catalog_storage::SchemaChange;
use sql_error::{Diagnostic, SqlState};

pub enum Outcome<T> {
    Command(&'static str),
    Index(Option<catalog::Oid>),
    Query(T),
}

pub struct Environment<'a> {
    pub superuser: bool,
    pub current_user: &'a str,
    pub session_user: &'a str,
    pub session_role: catalog::Oid,
    pub current_role: catalog::Oid,
    pub self_grant: Option<&'a str>,
    pub statistics_target: Option<i64>,
}

impl Environment<'_> {
    fn role_name<'a>(&'a self, role: parser::RoleSpec<'a>) -> &'a str {
        match role {
            parser::RoleSpec::Named(name) => name,
            parser::RoleSpec::Current => self.current_user,
            parser::RoleSpec::Session => self.session_user,
        }
    }
}

impl<'db, S: SchemaChange> Ddl<'db, S> {
    pub(super) fn lookup_name<'a>(&'a self, source: TableReference<'a>) -> error::Result<catalog::TableName<'a>> {
        let name = table_name(source)?;
        let snapshot = self.storage.view()?;
        let resolver = self.catalog.resolver(snapshot.as_ref()).with_search_path(self.path);
        resolver.relation(name)?.map(|r| r.name()).ok_or_else(|| catalog::Error::TableNotFound.into())
    }
}

pub fn type_source<'a>(
    resolver: catalog::Resolver<'_, 'a>,
    ty: TableReference<'a>,
) -> error::Result<catalog::TableName<'a>> {
    let name = table_name(ty)?;
    if let Some(relation) = resolver.relation(name)?.filter(|r| r.is_composite()) {
        return Ok(relation.name());
    }
    let schema = (!name.schema.is_empty()).then_some(name.schema);
    if resolver.type_oid(schema, name.table)?.is_none() {
        return Err(Diagnostic::error(
            SqlState::UNDEFINED_OBJECT,
            format!(r#"type "{}" does not exist"#, name.table),
        )
        .into());
    }
    Err(Diagnostic::error(
        SqlState::WRONG_OBJECT_TYPE,
        format!("type {} is not a composite type", name.table),
    )
    .into())
}

fn image_expression(node: &parser::Node) -> Option<catalog::ImageExpression> {
    use parser::BinaryOperator::*;
    use sql_types::postgres::Comparison;
    let image = |value: &parser::Node| match value.column_path()? {
        [name] if name.as_text() == b"old" => Some(true),
        [name] if name.as_text() == b"new" => Some(false),
        _ => None,
    };
    if let Some(old) = image(node) {
        return Some(catalog::ImageExpression::Row { old });
    }
    let (op, left, right) = node.binary_expression()?;
    let op = match op {
        Equal => Comparison::Eq,
        NotEqual => Comparison::Ne,
        Less => Comparison::Lt,
        LessEqual => Comparison::Le,
        Greater => Comparison::Gt,
        GreaterEqual => Comparison::Ge,
        _ => return None,
    };
    let (a, b) = (left.row_expression()?, right.row_expression()?);
    if a.len() != b.len() || a.is_empty() {
        return None;
    }
    let pairs = a
        .iter()
        .zip(b)
        .map(|(x, y)| Some((image(x)?, image(y)?)))
        .collect::<Option<_>>()?;
    Some(catalog::ImageExpression::Compare { op, pairs })
}

pub trait Effects {
    fn on_commit(&mut self, oid: catalog::Oid, action: parser::OnCommit);
    fn fire_truncate(&mut self, oid: catalog::Oid, before: bool) -> error::Result<()>;
    fn role_password(&self, password: Option<Option<&str>>, notices: &mut Notices) -> error::Result<Option<Option<String>>>;
}

pub trait Expressions {
    fn write_target<'a>(&self, action: &'a Node) -> error::Result<(TableReference<'a>, catalog::TriggerEvent)>;
    fn rule_key(&self, relation: &catalog::Relation, id: u64, insert: bool) -> bool;
    fn stored_domain_predicate(&self, name: catalog::TableName<'_>, resolver: catalog::Resolver<'_, '_>, ty: &sql_types::SqlType, sql: &str) -> error::Result<query::Expr>;
    fn validate_default(&self, value: &query::Expr, ty: &sql_types::SqlType, literal: bool) -> error::Result<()>;
    fn bind_domain_predicate(&self, name: catalog::TableName<'_>, resolver: catalog::Resolver<'_, '_>, ty: &sql_types::SqlType, expression: &Node) -> error::Result<query::Expr>;
    fn validate_input(&self, value: String, ty: sql_types::Oid) -> error::Result<()>;
    fn table(&self, target: TableReference<'_>) -> error::Result<catalog::Relation>;
    fn view_metadata(&self, relation: &catalog::ResolvedRelation<'_, '_>) -> error::Result<catalog_types::Table>;
    fn bind_row_expression(&self, name: catalog::TableName<'_>, resolver: catalog::Resolver<'_, '_>, table: catalog_types::Table, node: &Node, usage: crate::ExpressionUse) -> error::Result<query::Expr>;
    fn resolve_types(&self, table: &CreateTable<'_>, resolver: catalog::Resolver<'_, '_>, bound: &mut definition::TableElements<'_>, schema: &str) -> error::Result<()>;
}

pub trait Queries<'sql, Q> {
    type Output;
    fn query_source(&self, node: &'sql Node, source: &'sql [u8]) -> Q;
    fn nested(&mut self, command: Command<'sql, Q>, notices: &mut Notices) -> error::Result<()>;
    fn policy_query<'a>(&self, resolver: catalog::Resolver<'_, '_>, node: &'a Node, source: &'a [u8]) -> error::Result<query::Query<'a>>;
    fn create_view(&self, target: TableReference<'_>, columns: &[Node], query: Q, replace: bool, options: &[catalog::RelationOption<'_>], notices: &mut Notices) -> error::Result<()>;
    fn refresh_materialized_view(&self, name: catalog::TableName<'_>, data: bool, concurrently: bool) -> error::Result<()>;
    fn create_as(&mut self, target: TableReference<'_>, query: Q, aliases: &[Node], data: bool, materialized: bool, if_not_exists: bool, unlogged: bool, storage: &[catalog::RelationOption<'_>], explain: Option<parser::query::PgExplainOptions>, notices: &mut Notices) -> error::Result<Self::Output>;
}

pub trait Routines {
    fn validate_io(&self, io: &catalog::TypeIo) -> error::Result<()>;
    fn bind_trigger_condition(&self, resolver: catalog::Resolver<'_, '_>, schema: &str, expr: &Node, input: Option<(catalog_types::Table, &[u8])>) -> error::Result<query::Expr>;
    fn validate_native_trigger(&self, library: &str, symbol: &str) -> error::Result<()>;
    fn validate_trigger(&self, resolver: catalog::Resolver<'_, '_>, language: &[u8], source: &[u8]) -> error::Result<()>;
    fn run_inline(&mut self, language: Option<&[u8]>, source: &[u8], span: parser::Span, notices: &mut Notices) -> error::Result<()>;
    fn call_procedure(&self, name: parser::TableNameSyntax<'_>, args: &[Node], notices: &mut Notices) -> error::Result<()>;
    fn function_ddl(&self, resolver: catalog::Resolver<'_, '_>, syntax: parser::FunctionSyntax<'_>, behavior: DropBehavior, notices: &mut Notices) -> error::Result<&'static str>;
}

pub trait Definitions {
    fn alter_typed_table(&self, target: TableReference<'_>, changes: alter::AlterTable<'_>, notices: &mut Notices) -> error::Result<()>;
    fn table_expressions<'a>(&'a self, owner: catalog::TableName<'a>, resolver: catalog::Resolver<'a, 'a>, generated: Vec<(&'a [u8], &'a Node)>, checks: Vec<parser::CheckConstraintSyntax<'a>>) -> error::Result<crate::TableExpressions<'a>>;
    fn serial_column(&self, name: catalog::TableName<'_>, unlogged: bool, column: &mut catalog_types::column_history::ColumnDefinition) -> error::Result<catalog::Oid>;
    fn prepare_partition_key<'a>(&'a self, name: catalog::TableName<'a>, unlogged: bool, partition: Option<(&'a Node, &'a [Node])>) -> error::Result<Option<crate::PartitionKey<'a>>>;
    fn create_extension(&self, name: &str, schema: Option<&str>, if_absent: bool, notices: &mut Notices) -> error::Result<()>;
    fn alter_table(&mut self, target: TableReference<'_>, actions: alter::AlterTable<'_>, notices: &mut Notices) -> error::Result<()>;
    fn create_partition(&mut self, parent: catalog::TableName<'_>, target: catalog::TableName<'_>, bound: &Node, unlogged: bool, options: &[Node], partition: Option<(&Node, &[Node])>, storage: &[catalog::RelationOption<'_>], notices: &mut Notices) -> error::Result<()>;
    fn create_index(&self, index: CreateIndex<'_>, kind: crate::IndexKind, notices: &mut Notices) -> error::Result<Option<catalog::Oid>>;
}

impl<'sql, Q> Command<'sql, Q> {
    pub fn execute<S, R>(self, ddl: &Ddl<'_, S>, env: Environment<'_>, runtime: &mut R, notices: &mut Notices)
        -> error::Result<Outcome<R::Output>>
    where
        S: SchemaChange,
        R: Effects + Expressions + Queries<'sql, Q> + Routines + Definitions,
    {
        use Command::*;
        let plan_only = self.plan_only();
        let action = self.on_commit();
        let lookup = |target| -> error::Result<Option<catalog::Oid>> {
            let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
            Ok(resolver.relation(table_name(target)?)?.map(|table| table.oid()))
        };
        let mut register = None;
        if let Some((target, if_not_exists, action @ (parser::OnCommit::Drop | parser::OnCommit::DeleteRows))) = action {
            if !if_not_exists || lookup(target)?.is_none() {
                register = Some((target, action));
            }
        }
        let register_action = |runtime: &mut R| -> error::Result<()> {
            if let Some((target, action)) = register {
                runtime.on_commit(lookup(target)?.ok_or_else(sql_error::invalid_row)?, action);
            }
            Ok(())
        };
        let tag = match self {
            Statistics(command) => statistics::execute(runtime, ddl, command, notices)?,
            Policy(target, action, source) => {
                let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                let relation = resolver.relation(opclass::object_name(&target)?)?.ok_or(catalog::Error::TableNotFound)?;
                let name = relation.name();
                match action {
                    parser::PolicyAction::Enable(enabled) => {
                        ddl.set_row_security(name, enabled)?;
                        "ALTER TABLE"
                    }
                    parser::PolicyAction::Force(forced) => {
                        ddl.force_row_security(name, forced)?;
                        "ALTER TABLE"
                    }
                    parser::PolicyAction::Drop(policy) => {
                        ddl.drop_policy(name, std::str::from_utf8(policy)?)?;
                        "DROP POLICY"
                    }
                    parser::PolicyAction::Create { name: policy, roles, using, check, command, permissive } => {
                        if matches!(command, "r" | "d") && check.is_some() {
                            return Err(sql_error::Diagnostic::error(sql_error::SqlState::SYNTAX_ERROR,
                                "WITH CHECK cannot be applied to SELECT or DELETE").into());
                        }
                        if command == "a" && using.is_some() {
                            return Err(sql_error::Diagnostic::error(sql_error::SqlState::SYNTAX_ERROR,
                                "only WITH CHECK expression allowed for INSERT").into());
                        }
                        let table = relation.open()?;
                        let mut ids = Vec::new();
                        for role in roles {
                            let user = std::str::from_utf8(role.as_text())?;
                            ids.push(if user == "public" { catalog::Oid::INVALID } else { resolver.role_id(user)? });
                        }
                        if ids.is_empty() { ids.push(catalog::Oid::INVALID); }
                        let bind = |node| runtime.bind_row_expression(name, resolver, table.metadata(), node, crate::ExpressionUse::Policy);
                        let query;
                        let check = if let Some(node) = check.filter(|n| n.contains_subquery()) {
                            query = node.policy_query(target).ok_or_else(sql_error::unsupported)?;
                            let tree = runtime.policy_query(resolver, &query, source)?;
                            Some(catalog::PolicyCheck::Query(Box::new(tree)))
                        } else {
                            check.map(bind).transpose()?.map(catalog::PolicyCheck::Expression)
                        };
                        ddl.create_policy(name, std::str::from_utf8(policy)?, &ids, command, permissive,
                            using.map(bind).transpose()?, check)?;
                        "CREATE POLICY"
                    }
                }
            }
            Privileges(syntax) => {
                use sql_types::postgres::acl::Privileges as Modes;
                let mut columns = Vec::new();
                if !syntax.column_privileges.is_empty() {
                    if !matches!(syntax.target, parser::GrantTarget::Relations { sequence: false, .. }) {
                        return Err(sql_error::unsupported());
                    }
                    for (mode, names) in syntax.column_privileges {
                        let right = if mode == "all" { Modes::COLUMN }
                            else { Modes::from_name(mode).ok_or_else(sql_error::unsupported)? };
                        columns.extend(names.into_iter().map(|name| (name, right)));
                    }
                }
                let rights = if syntax.privileges.as_slice() == ["all"] {
                    // Resolve ALL per target. A grant can list tables and sequences.
                    None
                } else {
                    let mut rights = Modes::default();
                    for mode in syntax.privileges {
                        rights = rights.union(Modes::from_name(mode).ok_or_else(sql_error::unsupported)?);
                    }
                    Some(rights)
                };
                let grantor = match syntax.grantor {
                    Some(role) => Some(ddl.catalog.resolver(ddl.storage.view()?.as_ref()).with_search_path(ddl.path).role_id(env.role_name(role))?),
                    None => None,
                };
                let change = if syntax.grant {
                    catalog::PrivilegeChange::Grant { with_option: syntax.grant_option, grantor }
                } else {
                    catalog::PrivilegeChange::Revoke { option_only: syntax.grant_option, cascade: syntax.cascade, grantor }
                };
                let tag = if syntax.grant { "GRANT" } else { "REVOKE" };
                let grantees = &syntax.grantees.into_iter().map(|role| env.role_name(role)).collect::<Vec<_>>();
                match syntax.target {
                    parser::GrantTarget::Relations { sequence, schemas, names: targets } => {
                        let mut names = Vec::new();
                        for target in targets {
                            let table = parser::TableReference {
                                schema: target.schema.map(parser::Node::as_text), name: target.table.as_text(),
                            };
                            names.push(ddl.lookup_name(table)?);
                        }
                        let expanded = if schemas.is_empty() { Vec::new() } else {
                            ddl.catalog.resolver(ddl.storage.view()?.as_ref()).with_search_path(ddl.path).relations_in_schemas(&schemas, sequence)?
                        };
                        for (schema, table) in &expanded {
                            names.push(catalog::TableName { schema, table });
                        }
                        let warnings = ddl.change_relation_privileges(names, grantees, rights, &columns, change, sequence)?;
                        for warning in warnings {
                            use sql_error::SqlState;
                            match warning {
                                catalog::GrantWarning::Sequence(name) => notices.warning(SqlState::INVALID_GRANT_OPERATION,
                                    format!(r#"sequence "{name}" only supports USAGE, SELECT, and UPDATE privileges"#)),
                                catalog::GrantWarning::Restricted { relation, column, empty } => {
                                    let (code, action) = if syntax.grant {
                                        (SqlState::PRIVILEGE_NOT_GRANTED, "were granted")
                                    } else {
                                        (SqlState::PRIVILEGE_NOT_REVOKED, "could be revoked")
                                    };
                                    let amount = if empty { "no" } else { "not all" };
                                    let object = match column {
                                        None => format!(r#""{relation}""#),
                                        Some(col) => format!(r#"column "{col}" of relation "{relation}""#),
                                    };
                                    notices.warning(code, format!("{amount} privileges {action} for {object}"));
                                }
                            }
                        }
                        tag
                    }
                    parser::GrantTarget::Functions(kind, target) => {
                        let warnings = ddl.change_function_privileges(kind.label(), grantees, rights, change, |resolver| {
                            match target {
                                parser::FunctionTargets::Named(names) => names.into_iter()
                                    .map(|name| crate::command::routine::grant_function(resolver, name, kind, notices))
                                    .collect(),
                                parser::FunctionTargets::InSchemas(schemas) => Ok(resolver.functions_in_schemas(&schemas, kind)?),
                            }
                        })?;
                        notices.privilege_warnings(syntax.grant, warnings);
                        tag
                    }
                    parser::GrantTarget::Types { domain, names } => {
                        let warnings = ddl.change_type_privileges(domain, grantees, rights, change, |resolver| {
                            names.into_iter().map(|name| {
                                let schema = name.schema.map(|s| std::str::from_utf8(s.as_text())).transpose()?;
                                let label = std::str::from_utf8(name.table.as_text())?;
                                Ok(resolver.type_oid(schema, label)?
                                    .ok_or_else(|| catalog::Error::TypeNotFound(label.into()))?)
                            }).collect()
                        })?;
                        notices.privilege_warnings(syntax.grant, warnings);
                        tag
                    }
                    parser::GrantTarget::Scope { kind, names } => {
                        let warnings = ddl.change_scope_privileges(acl_kind(kind)?, &names, grantees, rights, change)?;
                        notices.privilege_warnings(syntax.grant, warnings);
                        tag
                    }
                    parser::GrantTarget::Defaults { kind, owners, schemas } => {
                        let owners = owners.into_iter().map(|r| env.role_name(r)).collect::<Vec<_>>();
                        ddl.alter_default_privileges(&owners, &schemas, acl_kind(kind)?, grantees, rights, change)?;
                        "ALTER DEFAULT PRIVILEGES"
                    }
                }
            }
            RoleMembership(syntax) => {
                let options = catalog::MemberOptions {
                    admin: syntax.admin, inherit: syntax.inherit, set: syntax.set,
                };
                let change = if syntax.grant {
                    catalog::MembershipChange::Grant(options)
                } else {
                    catalog::MembershipChange::Revoke { options, cascade: syntax.cascade }
                };
                let grantor = syntax.grantor.map(|role| env.role_name(role));
                let request = catalog::MembershipRequest {
                    roles: &syntax.roles, members: &syntax.members, change, grantor, group: syntax.group,
                };
                for notice in ddl.change_memberships(request)? {
                    match notice {
                        catalog::MembershipNotice::AlreadyGranted(message) =>
                            notices.push((sql_error::SqlState::SUCCESSFUL_COMPLETION, message)),
                        catalog::MembershipNotice::NotGranted(message) =>
                            notices.warning(sql_error::SqlState::WARNING, message),
                    }
                }
                if syntax.group { "ALTER ROLE" } else if syntax.grant { "GRANT ROLE" } else { "REVOKE ROLE" }
            }
            CommentRole(name, text) => {
                ddl.comment_role(name, text)?;
                "COMMENT"
            }
            CreateRole { mut definition, sysid, password } => {
                definition.options.password = runtime.role_password(password, notices)?;
                if sysid {
                    notices.push((sql_error::SqlState::SUCCESSFUL_COMPLETION, "SYSID can no longer be specified".into()));
                }
                if let Some(options) = env.self_grant {
                    for option in options.split(',').map(str::trim) {
                        match option {
                            "set" => definition.self_grant.set = Some(true),
                            "inherit" => definition.self_grant.inherit = Some(true),
                            _ => {}
                        }
                    }
                }
                ddl.create_role(definition)?;
                "CREATE ROLE"
            }
            AlterRole { name, mut options, password } => {
                options.password = runtime.role_password(password, notices)?;
                ddl.alter_role(name, options)?;
                "ALTER ROLE"
            }
            DropOwned(roles, behavior) => {
                let roles = roles.into_iter().map(|r| env.role_name(r)).collect::<Vec<_>>();
                report_dropped(ddl.drop_owned(&roles, behavior, ddl.path)?, notices);
                "DROP OWNED"
            }
            ReassignOwned(roles, target) => {
                let roles = roles.into_iter().map(|r| env.role_name(r)).collect::<Vec<_>>();
                ddl.reassign_owned(&roles, env.role_name(target))?;
                "REASSIGN OWNED"
            }
            DropRole { names, if_exists } => {
                let session = env.session_role;
                for name in ddl.drop_roles(session, &names, if_exists, ddl.path)? {
                    notices.push((sql_error::SqlState::SUCCESSFUL_COMPLETION,
                        format!(r#"role "{name}" does not exist, skipping"#)));
                }
                "DROP ROLE"
            }
            RenameDatabase(name, dest) => {
                ddl.rename_database(name, dest)?;
                "ALTER DATABASE"
            }
            DatabaseOwner(name, owner) => {
                ddl.change_database_owner(name, env.role_name(owner))?;
                "ALTER DATABASE"
            }
            CreateDatabase { name } => {
                ddl.create_database(name)?;
                "CREATE DATABASE"
            }
            DropDatabase { name, if_exists, .. } => {
                if name == catalog::DEFAULT_DATABASE {
                    return Err(sql_error::unsupported());
                }
                if let Err(error) = ddl.drop_database(name) {
                    if !matches!(error.downcast_ref(), Some(catalog::Error::DatabaseNotFound)) {
                        return Err(error);
                    }
                    missing_object("database", name, sql_error::SqlState::INVALID_CATALOG_NAME, if_exists, notices)?;
                }
                "DROP DATABASE"
            }
            CreateSequence { target, ty, changes, if_not_exists, unlogged, owner } => {
                let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                let name = resolver.creation_target(table_name(target)?)?;
                let width = ty.map(|node| crate::command::sequence_width(resolver, node))
                    .transpose()?.unwrap_or(sql_types::IntegerWidth::I64);
                let ty = sql_types::SqlType::integer(width).ok_or_else(sql_error::syntax)?.oid();
                if resolver.builtin_type(ty.name())? != Some(ty) {
                    return Err(catalog::Error::InvalidCatalog.into());
                }
                let options = changes.apply(catalog_types::column_history::ColumnKind::Signed(width), None)
                    .map_err(|e| crate::command::column_error(crate::command::columns::ColumnError::IdentityOptions(e)))?;
                match ddl.create_sequence(name, ty, options, unlogged) {
                    Err(e) if matches!(e.downcast_ref(), Some(catalog::Error::TableExists)) => {
                        relation_exists(name.table, if_not_exists, notices)?;
                    }
                    other => {
                        other?;
                        if let Some((table, column)) = owner {
                            ddl.alter_sequence_owner(name, Some((ddl.lookup_name(table)?, column)))?;
                        }
                    }
                }
                "CREATE SEQUENCE"
            }
            CreateSchema { name, if_absent, elements, source, .. } => {
                let name = if name.is_empty() { env.current_user } else { name };
                schema::create(runtime, ddl, name, if_absent, elements, source, notices)?;
                "CREATE SCHEMA"
            }
            SchemaOwner { name, owner } => {
                ddl.change_schema_owner(name, owner)?;
                "ALTER SCHEMA"
            }
            RenameRole { name, dest } => {
                ddl.rename_role(env.session_role, name, dest)?;
                "ALTER ROLE"
            }
            RenameSchema { name, dest } => {
                ddl.rename_schema(name, dest)?;
                "ALTER SCHEMA"
            }
            DropSchema {
                names,
                behavior,
                if_exists,
            } => {
                let (missing, dropped) = ddl.drop_schemas(names, behavior, if_exists, ddl.path)?;
                for name in missing {
                    missing_object("schema", name, sql_error::SqlState::INVALID_SCHEMA_NAME, if_exists, notices)?;
                }
                report_dropped(dropped, notices);
                "DROP SCHEMA"
            }
            AlterViewOptions(target, changes) => {
                ddl.alter_view_options(ddl.lookup_name(target)?, &changes)?;
                "ALTER VIEW"
            }
            AlterView { target, change } => {
                ddl.alter_view(ddl.lookup_name(target)?, change)?;
                "ALTER VIEW"
            }
            CreateView {
                options, replace,
                target,
                columns,
                query,
            } => {
                runtime.create_view(target, columns, query, replace, &options, notices)?;
                "CREATE VIEW"
            }
            AlterSequence { target, ty, changes, if_exists, owner } => {
                let result = ddl.lookup_name(target).and_then(|name| {
                    if let Some(mut changes) = changes {
                        if let Some(ty) = ty {
                            changes.width = Some(crate::command::sequence_width(ddl.catalog.resolver(ddl.storage.view()?.as_ref()).with_search_path(ddl.path), ty)?);
                        }
                        ddl.alter_sequence(name, &changes)?;
                    }
                    Ok(name)
                });
                match result {
                    Err(e) if if_exists && matches!(e.find::<catalog::Error>(), Some(catalog::Error::TableNotFound)) => {
                        missing_relation(notices, target.name);
                    }
                    result => {
                        let name = result?;
                        if let Some(owner) = owner {
                            let owner = match owner {
                                Some((table, column)) => Some((ddl.lookup_name(table)?, column)),
                                None => None,
                            };
                            ddl.alter_sequence_owner(name, owner)?;
                        }
                    }
                }
                "ALTER SEQUENCE"
            }
            AlterSequencePersistence { target, unlogged } => {
                ddl.set_sequence_persistence(ddl.lookup_name(target)?, unlogged)?;
                "ALTER SEQUENCE"
            }
            RefreshMaterializedView(target, data, concurrently) => {
                runtime.refresh_materialized_view(ddl.lookup_name(target)?, data, concurrently)?;
                "REFRESH MATERIALIZED VIEW"
            }
            CreateAs {
                explain,
                materialized,
                on_commit: _,
                storage,
                target,
                query,
                aliases,
                data,
                if_not_exists,
                unlogged,
            } => {
                let reply = runtime.create_as(target, query, aliases, data, materialized, if_not_exists, unlogged, &storage, explain, notices)?;
                if !plan_only { register_action(runtime)?; }
                return Ok(Outcome::Query(reply));
            }
            CreatePartition {
                on_commit: _,
                storage,
                partition,
                options,
                unlogged,
                target,
                parent,
                bound,
            } => {
                runtime.create_partition(ddl.lookup_name(parent)?, table_name(target)?, bound, unlogged, options, partition, &storage, notices)?;
                register_action(runtime)?;
                "CREATE TABLE"
            }
            Support(syntax) => {
                let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                support::execute(ddl, resolver, |value, ty| runtime.validate_input(value, ty), syntax, ddl.path, notices)?
            }
            StatementRule(rule) => {
                rule::create_statement_rule(runtime, ddl, rule)?;
                "CREATE RULE"
            }
            ViewRule(rule) => {
                rule::create_view_rule(runtime, ddl, rule)?;
                "CREATE RULE"
            }
            Rule { update, view, name, target, if_exists, values, row_rule, delete_column, cascade } => {
                let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                if let Some(owner) = member_owner(resolver, table_name(view)?, if_exists, notices)? {
                    if row_rule && update && target.is_some() && resolver.relation(owner)?.is_some_and(|r| r.is_view()) {
                        let target = target.map(|table| ddl.lookup_name(table)).transpose()?;
                        let images = values.iter().map(|node| image_expression(node))
                            .collect::<Option<Vec<_>>>().ok_or_else(sql_error::unsupported)?;
                        ddl.create_insert_rule(owner, name, target.ok_or_else(sql_error::invalid_row)?, true, vec![], images)?;
                    } else if row_rule {
                        let relation = resolver.relation(owner)?.ok_or(catalog::Error::TableNotFound)?;
                        let source = if relation.is_view() {
                            runtime.view_metadata(&relation)?
                        } else {
                            runtime.table(view)?.metadata()
                        };
                        let dest = target.map(|t| runtime.table(t)).transpose()?;
                        let columns = dest.as_ref().map(|relation| relation.metadata());
                        let mut fields = Vec::new();
                        for (idx, expr) in values.iter().enumerate() {
                            let old = delete_column.is_some() || update && expr.find_row_reference(b"old", |_| true).is_some();
                            let image = catalog::TableName { schema: owner.schema, table: if old { "old" } else { "new" } };
                            let usage = if let Some(columns) = &columns {
                                let column = if let Some(field) = delete_column {
                                    let col = columns.columns.iter().find(|c| c.name == field.as_bytes())
                                        .ok_or_else(|| sql_error::undefined_column(field.as_bytes()))?;
                                    if !col.column_type.sql_type.is_signed_integer() { return Err(sql_error::unsupported()); }
                                    col
                                } else {
                                    columns.columns.get(idx).ok_or_else(sql_error::unsupported)?
                                };
                                crate::ExpressionUse::Assignment(column.column_type.sql_type.clone())
                            } else {
                                crate::ExpressionUse::Filter
                            };
                            let value = runtime.bind_row_expression(image, resolver, source.clone(), expr, usage)?;
                            fields.push((old, value));
                        }
                        let dest = dest.as_ref().map(|t| catalog::TableName { schema: &t.schema_name, table: &t.name });
                        if relation.is_view() && !update && delete_column.is_none() {
                            let table = dest.ok_or_else(sql_error::unsupported)?;
                            let columns = columns.ok_or_else(sql_error::unsupported)?;
                            let assignments = columns.columns.iter().zip(fields)
                                .map(|(column, (_, value))| (column.id, value)).collect();
                            ddl.create_view_rule(owner, name, table, false, catalog::ViewRule {
                                exists_alias: None,
                                event: catalog::TriggerEvent::Insert, instead: false,
                                target: resolver.relation(table)?.ok_or(catalog::Error::TableNotFound)?.oid(),
                                key: None, new_keys: Vec::new(), assignments, condition: None, output: catalog::RuleOutput::None,
                            })?;
                        } else {
                            ddl.create_row_rule(owner, name, dest, update, delete_column, fields, None)?;
                        }
                    } else {
                        let target = target.map(|table| ddl.lookup_name(table)).transpose()?;
                        let mut expressions = Vec::new();
                        if !values.is_empty() {
                            let table = runtime.table(view)?;
                            let metadata = table.metadata();
                            let new = catalog::TableName { schema: owner.schema, table: "new" };
                            for (idx, expr) in values.iter().enumerate() {
                                let column = metadata.columns.get(idx).ok_or_else(sql_error::unsupported)?;
                                expressions.push(runtime.bind_row_expression(
                                    new, resolver, metadata.clone(), expr,
                                    crate::ExpressionUse::Assignment(column.column_type.sql_type.clone()),
                                )?);
                            }
                        }
                        let result = match target {
                            Some(dest) => ddl.create_insert_rule(owner, name, dest, update, expressions, vec![]),
                            None => ddl.drop_rule(owner, name, if cascade {
                                catalog::DropBehavior::Cascade
                            } else {
                                catalog::DropBehavior::Restrict
                            }),
                        };
                        if let Err(error) = result {
                            if let (Some(e @ catalog::Error::MissingRule(..)), true) = (error.downcast_ref(), if_exists) {
                                notices.push((sql_error::SqlState::SUCCESSFUL_COMPLETION, format!("{e}, skipping")));
                            } else {
                                return Err(error);
                            }
                        }
                    }
                }
                if row_rule || target.is_some() { "CREATE RULE" } else { "DROP RULE" }
            }
            Maintenance { table, vacuum, analyze, full, columns } => {
                let Some(target) = env.statistics_target else {
                    return Err(catalog::Error::InvalidCatalog.into());
                };
                let mut maintain = |name: catalog::TableName<'_>| -> error::Result<()> {
                    if full {
                        ddl.vacuum_full(name, &columns)?;
                    }
                    if !ddl.maintain_table(name, &columns, analyze.then_some(target))? {
                        let operation = if vacuum { "vacuum" } else { "analyze" };
                        notices.warning(sql_error::SqlState::WARNING,
                            format!(r#"permission denied to {operation} "{}", skipping it"#, name.table));
                    }
                    Ok(())
                };
                if let Some(table) = table {
                    maintain(ddl.lookup_name(table)?)?;
                } else {
                    let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                    for (schema, table) in resolver.maintenance_tables(env.current_role)? {
                        maintain(catalog::TableName { schema: &schema, table: &table })?;
                    }
                }
                if vacuum { "VACUUM" } else { "ANALYZE" }
            }
            Comment(target, object, text) => {
                let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                let name = table_name(target)?;
                let relation = resolver.relation(name)?
                    .ok_or_else(|| sql_error::missing_relation(name.table))?;
                ddl.comment(relation.name(), object, text)?;
                "COMMENT"
            }
            CommentFunction(reference, text) => {
                let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                let oid = crate::command::routine::function_reference(resolver, reference, notices)?;
                ddl.alter_function(oid, catalog::FunctionChange::CommentFunction(text))?;
                "COMMENT"
            }
            CommentDomain(target, constraint, text) => {
                let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                let (_, ty) = resolver.resolve_domain(table_name(target)?)?;
                ddl.comment_domain(ty.oid(), constraint, text)?;
                "COMMENT"
            }
            Cast(syntax, behavior) => {
                let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                cast::execute(ddl, resolver, syntax, behavior, notices)?
            }
            BinaryOperator(syntax, behavior) => {
                let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                opclass::binary_operator(ddl, resolver, syntax, behavior, notices)?
            }
            OperatorClass(syntax, behavior) => {
                let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                opclass::execute(ddl, resolver, syntax, behavior, notices)?
            }
            Block(language, source, span) => {
                runtime.run_inline(language, source, span, notices)?;
                "DO"
            }
            Trigger(syntax) => {
                let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                trigger::execute(runtime, env.superuser, ddl, resolver, syntax, notices)?
            }
            Call(name, args) => {
                runtime.call_procedure(name, args, notices)?;
                "CALL"
            }
            Function(functions, behavior) => {
                let mut tag = None;
                for syntax in functions {
                    let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                    tag = Some(runtime.function_ddl(resolver, syntax, behavior, notices)?);
                }
                tag.ok_or_else(sql_error::syntax)?
            }
            CreateRange(target, options) => {
                let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                let name = resolver.creation_target(table_name(target)?)?;
                ddl.create_range(name, range::bind(resolver, options)?)?;
                "CREATE TYPE"
            }
            CreateBaseType(target, options) => {
                let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                let name = resolver.creation_target(table_name(target)?)?;
                if options.is_empty() {
                    ddl.create_shell(name)?;
                } else if options[0].storage_parameter().is_some() {
                    routine::complete_fixed_type(runtime, ddl, resolver, name, options)?;
                } else {
                    let id = resolver.type_oid(Some(name.schema),name.table)?.ok_or_else(sql_error::unsupported)?;
                    let function = |node: &parser::Node, arg| -> error::Result<_> {
                        let relation = parser::TableNameSyntax::from_relation(node);
                        let function = opclass::object_name(&relation)?;
                        resolver.function_oid((!function.schema.is_empty()).then_some(function.schema),function.table,&[arg])?
                            .ok_or_else(sql_error::unsupported)
                    };
                    let input = function(&options[0], catalog::Oid::CSTRING)?;
                    let output = function(&options[1],id)?;
                    let storage = routine::signature_type(resolver,&options[2])?.oid();
                    ddl.complete_base_type(id,input,output,catalog::BaseLayout::Like { storage, collatable: options.len() == 4 })?;
                }
                "CREATE TYPE"
            }
            AddEnumValue { target, label, neighbor, if_absent } => {
                let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                let name = table_name(target)?;
                let oid = resolver.type_oid((!name.schema.is_empty()).then_some(name.schema), name.table)?
                    .ok_or_else(|| catalog::Error::TypeNotFound(name.table.into()))?;
                if ddl.add_enum_value(oid, label, neighbor, if_absent)?.is_none() {
                    notices.push((sql_error::SqlState::SUCCESSFUL_COMPLETION,
                        format!(r#"enum label "{label}" already exists, skipping"#)));
                }
                "ALTER TYPE"
            }
            RenameEnumValue(target, old, new) => {
                let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                let name = table_name(target)?;
                let oid = resolver.type_oid((!name.schema.is_empty()).then_some(name.schema), name.table)?
                    .ok_or_else(|| catalog::Error::TypeNotFound(name.table.into()))?;
                ddl.rename_enum_value(oid, old, new)?;
                "ALTER TYPE"
            }
            CreateEnum(target, labels) => {
                let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                let labels = labels.iter().map(|label| std::str::from_utf8(label.as_text()))
                    .collect::<Result<Vec<_>, _>>()?;
                ddl.create_enum(resolver.creation_target(table_name(target)?)?, &labels)?;
                "CREATE TYPE"
            }
            CreateDomain(target, base, attributes) => {
                let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                domain::create_domain(runtime, ddl, resolver, target, base, attributes)?;
                "CREATE DOMAIN"
            }
            AlterDomain(target, action, behavior) => {
                let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                domain::alter_domain(runtime, ddl, resolver, table_name(target)?, action, behavior, notices)?;
                "ALTER DOMAIN"
            }
            DropType { targets, behavior, if_exists, domain } => {
                let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                let mut oids = Vec::with_capacity(targets.len());
                for target in targets {
                    if let Some(oid) = type_drop::resolve(resolver, table_name(target)?, domain, if_exists, notices)? {
                        oids.push(oid);
                    }
                }
                let dropped = ddl.drop_types(oids, behavior, domain, ddl.path)?;
                report_dropped(dropped, notices);
                if domain { "DROP DOMAIN" } else { "DROP TYPE" }
            }
            CreateComposite(table) => {
                let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                let name = resolver.creation_target(table_name(table.target)?)?;
                let mut bound = table.bind_elements()?;
                runtime.resolve_types(&table, resolver, &mut bound, name.schema)?;
                if !bound.indexes.is_empty()
                    || !bound.checks.is_empty()
                    || bound.columns.iter().any(|c| {
                        c.key_position != 0 || !c.nullable || c.storage.has_current_default
                    })
                {
                    return Err(sql_error::unsupported());
                }
                ddl.create_composite(
                    name,
                    &catalog_types::native_table::VersionedColumns::initial(bound.columns),
                )?;
                "CREATE TYPE"
            }
            AlterTypeName { target, change, domain } => {
                use crate::command::TypeNameChange;
                let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                let name = table_name(target)?;
                let source = (!name.schema.is_empty()).then_some(name.schema);
                let oid = resolver.type_oid(source, name.table)?
                    .ok_or_else(|| catalog::Error::TypeNotFound(name.table.into()))?;
                let row = resolver.type_definition(oid)?.ok_or(catalog::Error::InvalidCatalog)?;
                if domain && row.typtype != "d" {
                    return Err(catalog::Error::NotDomain(name.table.into()).into());
                }
                match change {
                    TypeNameChange::Rename(dest) => {
                        if row.typelem != catalog::Oid::INVALID || (row.typtype == "c"
                            && !resolver.relation(name)?.is_some_and(|r| r.is_composite() && r.oid() == row.typrelid))
                        {
                            let label = resolver.format_type(oid, None)?;
                            let (message, hint) = if row.typelem != catalog::Oid::INVALID {
                                let element = resolver.format_type(row.typelem, None)?;
                                (format!("cannot alter array type {label}"),
                                 format!("You can alter type {element}, which will alter the array type as well."))
                            } else {
                                (format!("{label} is a table's row type"), "Use ALTER TABLE instead.".into())
                            };
                            let mut error = sql_error::Diagnostic::error(sql_error::SqlState::WRONG_OBJECT_TYPE, message);
                            error.hint = Some(hint);
                            return Err(error.into());
                        }
                        ddl.rename_type(oid, domain, dest)?;
                    }
                    TypeNameChange::SetSchema(schema) => {
                        let object = if row.typtype == "c" {
                            catalog::SchemaObject::Composite(type_source(resolver, target)?)
                        } else {
                            catalog::SchemaObject::ScalarType { oid, domain }
                        };
                        ddl.transfer(object, schema)?;
                    }
                }
                if domain { "ALTER DOMAIN" } else { "ALTER TYPE" }
            }
            CreateTyped(target, ty) => {
                let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                let table = resolver.creation_target(table_name(target)?)?;
                ddl.create_typed_table(table, type_source(resolver, ty)?)?;
                "CREATE TABLE"
            }
            AlterComposite(target, actions) => {
                composite::alter_composite(runtime, ddl, target, actions, notices)?;
                "ALTER TYPE"
            }
            CreateTable(table) => {
                table::create_table(runtime, ddl, table, notices, None)?;
                register_action(runtime)?;
                "CREATE TABLE"
            }
            ClusterTable(table, index) => {
                ddl.cluster_table(ddl.lookup_name(table)?, index)?;
                "CLUSTER"
            }
            AttachIndex { parent, child, if_exists } => {
                match ddl.lookup_name(parent) {
                    Err(error) if if_exists && matches!(error.downcast_ref(), Some(catalog::Error::TableNotFound)) => {
                        missing_relation(notices, parent.name);
                    }
                    Err(error) if matches!(error.downcast_ref(), Some(catalog::Error::TableNotFound)) => {
                        return Err(sql_error::missing_relation(&String::from_utf8_lossy(parent.name)));
                    }
                    result => {
                        let parent = result?;
                        let child = ddl.lookup_name(child).map_err(|error| {
                            if matches!(error.downcast_ref(), Some(catalog::Error::TableNotFound)) {
                                sql_error::missing_relation(&String::from_utf8_lossy(child.name))
                            } else {
                                error
                            }
                        })?;
                        ddl.attach_index(parent, child)?;
                    }
                }
                "ALTER INDEX"
            }
            ReindexSchema(schema) => {
                ddl.reindex_schema(schema)?;
                "REINDEX"
            }
            ReindexRelation { name: relation, table, concurrently } => {
                let name = ddl.lookup_name(relation).map_err(|error| {
                    if matches!(error.downcast_ref(), Some(catalog::Error::TableNotFound)) {
                        sql_error::missing_relation(&String::from_utf8_lossy(relation.name))
                    } else {
                        error
                    }
                })?;
                if table {
                    ddl.reindex_table(name, concurrently)?;
                } else {
                    ddl.reindex(name, concurrently)?;
                }
                "REINDEX"
            }
            TruncateTable { tables, restart, cascade } => {
                let names = tables.into_iter()
                    .map(|(table, only)| ddl.lookup_name(table).map(|name| (name, only)))
                    .collect::<error::Result<Vec<_>>>()?;
                for name in ddl.truncate_tables(&names, restart, cascade, |oid, before| {
                    runtime.fire_truncate(oid, before)
                })? {
                    notices.push((sql_error::SqlState::SUCCESSFUL_COMPLETION,
                        format!(r#"truncate cascades to table "{name}""#)));
                }
                "TRUNCATE TABLE"
            }
            AlterTable { table, actions } => {
                use crate::command::alter::AlterTableCmd;
                let index = matches!(actions.commands.first(),
                    Some(AlterTableCmd::Attribute(catalog::AttributeChange { index: true, .. })
                        | AlterTableCmd::Rename { index: true, .. }));
                let view = actions.origin == crate::command::alter::AlterOrigin::View;
                runtime.alter_table(table, actions, notices)?;
                if index { "ALTER INDEX" } else if view { "ALTER VIEW" } else { "ALTER TABLE" }
            }
            CreateExtension { name, schema, if_absent } => {
                runtime.create_extension(name, schema, if_absent, notices)?;
                "CREATE EXTENSION"
            }
            DropExtension { name, if_exists, behavior } => {
                if let Some(objects) = ddl.drop_extension(name, behavior, ddl.path)? {
                    report_dropped(objects, notices);
                } else {
                    if !if_exists {
                        return Err(sql_error::Diagnostic::error(sql_error::SqlState::UNDEFINED_OBJECT,
                            format!(r#"extension "{name}" does not exist"#)).into());
                    }
                    notices.push((sql_error::SqlState::UNDEFINED_OBJECT,
                        format!(r#"extension "{name}" does not exist, skipping"#)));
                }
                "DROP EXTENSION"
            }
            CreateIndex(index) => {
                let kind = if index.nulls_not_distinct {
                    crate::IndexKind::UniqueNullsNotDistinct
                } else if index.unique {
                    crate::IndexKind::Unique
                } else {
                    crate::IndexKind::Ordinary
                };
                let build = runtime.create_index(index, kind, notices)?;
                return Ok(Outcome::Index(build));
            }
            DropRelations(drop) => {
                let objects = drop.execute(ddl, |message| {
                    notices.push((sql_error::SqlState::SUCCESSFUL_COMPLETION, message));
                })?;
                report_dropped(objects, notices);
                drop.tag()
            }
        };
        Ok(Outcome::Command(tag))
    }
}
