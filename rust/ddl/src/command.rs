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

//! Lower the parsed statement once per attempt. Execution lives with each object.
mod execute;
mod requirements;
pub use requirements::DatabaseAccess;

use crate::DropBehavior;
pub use crate::view::rule::RowRule;
use crate::table::{alter, columns, create, options};
use crate::index::CreateIndex;
pub use crate::table::create::CreateTable;
pub use crate::table::alter::{AlterTable, AttributeAction};
use crate::types::column_error;
use parser::{Node, NodeKind, TableMutationSyntax, TableNameSyntax, TableReference};

pub fn target_names(nodes: &[Node]) -> Vec<TableReference<'_>> {
    nodes.iter().map(|node| {
        let name = TableNameSyntax::from_relation(node);
        TableReference {
            schema: name.schema.map(Node::as_text),
            name: name.table.as_text(),
        }
    }).collect()
}

pub(crate) fn drop_behavior(node: &Node) -> DropBehavior {
    if node.drop_cascade() {
        DropBehavior::Cascade
    } else {
        DropBehavior::Restrict
    }
}

pub enum TypeNameChange<'a> {
    Rename(&'a str),
    SetSchema(&'a str),
}

pub enum Command<'sql, Q> {
    Policy(parser::TableNameSyntax<'sql>, parser::PolicyAction<'sql>, &'sql [u8]),
    Privileges(parser::RelationPrivileges<'sql>),
    Support(parser::SupportSyntax<'sql>),
    StatementRule(parser::StatementRuleSyntax<'sql>),
    ViewRule(parser::ViewRuleSyntax<'sql>),
    Rule(RowRule<'sql>),
    Maintenance {
        table: Option<TableReference<'sql>>,
        vacuum: bool,
        full: bool,
        analyze: bool,
        columns: Vec<&'sql str>,
    },
    CreateSequence {
        target: TableReference<'sql>,
        ty: Option<&'sql Node>,
        changes: catalog_types::column_history::SequenceChanges,
        owner: Option<(TableReference<'sql>, &'sql str)>,
        if_not_exists: bool,
        unlogged: bool,
    },
    ClusterTable(TableReference<'sql>, Option<&'sql str>),
    ReindexRelation { name: TableReference<'sql>, table: bool, concurrently: bool },
    ReindexSchema(&'sql str),
    AttachIndex { parent: TableReference<'sql>, child: TableReference<'sql>, if_exists: bool },
    TruncateTable {
        tables: Vec<(TableReference<'sql>, bool)>,
        restart: bool,
        cascade: bool,
    },
    CreatePartition {
        on_commit: parser::OnCommit,
        storage: Vec<catalog::RelationOption<'sql>>,
        partition: Option<(&'sql Node, &'sql [Node])>,
        options: &'sql [Node],
        unlogged: bool,
        target: TableReference<'sql>,
        parent: TableReference<'sql>,
        bound: &'sql Node,
    },
    Comment(TableReference<'sql>, catalog::CommentTarget<'sql>, Option<&'sql str>),
    CommentFunction(parser::FunctionReference<'sql>, Option<&'sql str>),
    CommentDomain(TableReference<'sql>, Option<&'sql str>, Option<&'sql str>),
    Cast(parser::CastSyntax<'sql>, DropBehavior),
    BinaryOperator(parser::OperatorSyntax<'sql>, DropBehavior),
    OperatorClass(parser::OperatorClassSyntax<'sql>, DropBehavior),
    Block(Option<&'sql [u8]>, &'sql [u8], parser::Span),
    Trigger(parser::StatementTrigger<'sql>),
    Call(parser::TableNameSyntax<'sql>, &'sql [parser::Node]),
    Function(Vec<parser::FunctionSyntax<'sql>>, DropBehavior),
    CreateRange(TableReference<'sql>, &'sql [Node]),
    CreateBaseType(TableReference<'sql>, &'sql [Node]),
    CreateEnum(TableReference<'sql>, &'sql [Node]),
    AddEnumValue {
        target: TableReference<'sql>,
        label: &'sql str,
        neighbor: Option<(&'sql str, bool)>,
        if_absent: bool,
    },
    RenameEnumValue(TableReference<'sql>, &'sql str, &'sql str),
    AlterDomain(TableReference<'sql>, &'sql Node, DropBehavior),
    CreateDomain(TableReference<'sql>, &'sql Node, &'sql [Node]),
    DropType { targets: Vec<TableReference<'sql>>, behavior: DropBehavior, domain: bool, if_exists: bool },
    CreateComposite(CreateTable<'sql>),
    AlterTypeName {
        target: TableReference<'sql>,
        change: TypeNameChange<'sql>,
        domain: bool,
    },
    CreateTyped(TableReference<'sql>, TableReference<'sql>),
    AlterComposite(TableReference<'sql>, Vec<AttributeAction<'sql>>),
    CreateTable(CreateTable<'sql>),
    AlterSequence {
        target: TableReference<'sql>,
        if_exists: bool,
        ty: Option<&'sql Node>,
        changes: Option<catalog_types::column_history::SequenceChanges>,
        owner: Option<Option<(TableReference<'sql>, &'sql str)>>,
    },
    AlterSequencePersistence {
        target: TableReference<'sql>,
        unlogged: bool,
    },
    RefreshMaterializedView(TableReference<'sql>, bool, bool),
    CreateAs {
        explain: Option<parser::query::PgExplainOptions>,
        materialized: bool,
        on_commit: parser::OnCommit,
        storage: Vec<catalog::RelationOption<'sql>>,
        unlogged: bool,
        target: TableReference<'sql>,
        query: Q,
        aliases: &'sql [Node],
        data: bool,
        if_not_exists: bool,
    },
    AlterViewOptions(TableReference<'sql>, Vec<catalog::RelationOption<'sql>>),
    AlterView {
        target: TableReference<'sql>,
        change: ::catalog::ViewChange<'sql>,
    },
    CreateView {
        options: Vec<catalog::RelationOption<'sql>>,
        replace: bool,
        target: TableReference<'sql>,
        columns: &'sql [Node],
        query: Q,
    },
    AlterTable {
        table: TableReference<'sql>,
        actions: AlterTable<'sql>,
    },
    DropRelations(crate::DropRelations<'sql>),
    CreateExtension { name: &'sql str, schema: Option<&'sql str>, if_absent: bool },
    DropExtension { name: &'sql str, if_exists: bool, behavior: DropBehavior },
    CreateIndex(CreateIndex<'sql>),
    CreateSchema {
        name: &'sql str,
        owner: Option<&'sql str>,
        if_absent: bool,
        elements: &'sql [Node],
        source: &'sql [u8],
    },
    SchemaOwner { name: &'sql str, owner: &'sql str },
    RenameRole { name: &'sql str, dest: &'sql str },
    RenameSchema {
        name: &'sql str,
        dest: &'sql str,
    },
    DropSchema {
        names: Vec<&'sql str>,
        behavior: DropBehavior,
        if_exists: bool,
    },
    Statistics(parser::StatisticsCommand<'sql>),
    DropOwned(Vec<parser::RoleSpec<'sql>>, DropBehavior),
    ReassignOwned(Vec<parser::RoleSpec<'sql>>, parser::RoleSpec<'sql>),
    RoleMembership(parser::RoleMembership<'sql>),
    CommentRole(&'sql str, Option<&'sql str>),
    CreateRole { definition: catalog::RoleDefinition<'sql>, sysid: bool, password: Option<Option<&'sql str>> },
    AlterRole { name: &'sql str, options: catalog::RoleOptions, password: Option<Option<&'sql str>> },
    DropRole {
        names: Vec<&'sql str>,
        if_exists: bool,
    },
    RenameDatabase(&'sql str, &'sql str),
    DatabaseOwner(&'sql str, parser::RoleSpec<'sql>),
    CreateDatabase { name: &'sql str },
    DropDatabase {
        force: bool,
        name: &'sql str,
        if_exists: bool,
    },
}

#[derive(Clone, Copy)]
pub(crate) enum ColumnChange<'sql> {
    Identity { name: &'sql [u8], change: parser::IdentityChange<'sql> },
    Add { name: &'sql [u8], definition: &'sql Node, if_not_exists: bool },
    Drop { name: &'sql [u8], behavior: DropBehavior, if_exists: bool },
    Rename(&'sql [u8], &'sql [u8]),
    Type {
        name: &'sql [u8],
        data_type: &'sql Node,
        collation: Option<&'sql Node>,
        column: &'sql Node,
        using: Option<&'sql Node>,
    },
    Compression { name: &'sql [u8], method: &'sql [u8], only: bool },
    Storage { name: &'sql [u8], strategy: &'sql [u8], only: bool },
    NotNull(&'sql [u8], bool),
    Primary {
        column: &'sql [u8],
        name: Option<&'sql str>,
    },
    Generation { name: &'sql [u8], expression: Option<&'sql Node>, if_exists: bool },
    Default(&'sql [u8], Option<&'sql Node>),
}

/// Resolve the native DDL shape before invoking the catalog publisher.
pub fn prepare<'a, Q>(
    node: &'a Node,
    source: &'a [u8],
    make_query: impl Fn(&'a Node) -> Q,
) -> error::Result<Option<Command<'a, Q>>> {
    if let Some((creation, options)) = node.explained_creation() {
        let mut command = prepare(creation, source, make_query)?;
        let Some(Command::CreateAs { explain, .. }) = &mut command else {
            return Err(sql_error::unsupported());
        };
        *explain = Some(options);
        return Ok(command);
    }
    if let Some(command) = crate::DropRelations::parse(node)? {
        return Ok(Some(Command::DropRelations(command)));
    }
    let ddl = match node.kind() {
        NodeKind::PgCreateStatistics | NodeKind::PgDropStatistics
        | NodeKind::PgCommentStatistics | NodeKind::PgAlterStatistics =>
            Command::Statistics(node.statistics_command().ok_or_else(sql_error::syntax)?),
        NodeKind::PgCreatePublication | NodeKind::PgDropPublication => return Err(sql_error::unsupported()),
        NodeKind::CreatePolicy | NodeKind::RowSecurity | NodeKind::DropPolicy => {
            let (name, action) = node.row_security().ok_or_else(sql_error::syntax)?;
            Command::Policy(name, action, source)
        }
        NodeKind::PgGrant | NodeKind::PgRevoke =>
            Command::Privileges(node.relation_privileges().ok_or_else(sql_error::syntax)?),
        NodeKind::PgGrantMembers | NodeKind::PgRevokeMembers =>
            Command::RoleMembership(node.pg_role_membership().ok_or_else(sql_error::syntax)?),
        NodeKind::PgCreateRole | NodeKind::PgCreateUser | NodeKind::PgAlterRole => {
            let name = std::str::from_utf8(node.as_text())?;
            let syntax = node.role_definition().ok_or_else(sql_error::syntax)?;
            if syntax.replication.is_some() {
                return Err(sql_error::unsupported());
            }
            if syntax.connection_limit.is_some() { return Err(sql_error::unsupported()); }
            let options = catalog::RoleOptions {
                login: syntax.login,
                inherit: syntax.inherit,
                superuser: syntax.superuser,
                createrole: syntax.createrole,
                createdb: syntax.createdb,
                bypassrls: syntax.bypassrls,
                password: None,
            };
            if node.kind() == NodeKind::PgAlterRole {
                Command::AlterRole { name, options, password: syntax.password }
            } else {
                Command::CreateRole {
                    sysid: syntax.sysid, password: syntax.password,
                    definition: catalog::RoleDefinition {
                        name, options, self_grant: Default::default(), admins: syntax.admins, members: syntax.members, parents: syntax.parents,
                    },
                }
            }
        }
        NodeKind::PgDropOwned | NodeKind::PgReassignOwned => {
            let (roles, target) = node.owned_roles().ok_or_else(sql_error::syntax)?;
            match target {
                Some(to) => Command::ReassignOwned(roles, to),
                None => Command::DropOwned(roles, drop_behavior(node)),
            }
        }
        NodeKind::PgDropRole | NodeKind::PgDropRoleIfExists => Command::DropRole {
            names: node.role_names(),
            if_exists: node.kind() == NodeKind::PgDropRoleIfExists,
        },
        NodeKind::AlterPersistence => {
            let (name, unlogged) = node.sequence_persistence().ok_or_else(sql_error::syntax)?;
            let target = TableReference {
                schema: name.schema.map(Node::as_text),
                name: name.table.as_text(),
            };
            Command::AlterSequencePersistence { target, unlogged }
        }
        NodeKind::AlterPartitionMembership => {
            let (parent, child, action) = node.alter_membership().ok_or_else(sql_error::syntax)?;
            let table = TableReference {
                schema: parent.schema.map(Node::as_text),
                name: parent.table.as_text(),
            };
            let child = TableReference {
                schema: child.schema.map(Node::as_text),
                name: child.table.as_text(),
            };
            alter::AlterTable::single(table, alter::AlterTableCmd::Partition { child, action })
        }
        NodeKind::CreatePartition => {
            let (child, parent, bound, unlogged, temporary, options) = node.create_partition().ok_or_else(sql_error::syntax)?;
            check_column_overrides(options, "partitions")?;
            let on_commit = node.on_commit();
            if on_commit != parser::OnCommit::Default && !temporary
                && !child.schema.is_some_and(|schema| schema.as_text() == b"pg_temp")
            {
                return Err(sql_error::Diagnostic::error(sql_error::SqlState::INVALID_TABLE_DEFINITION,
                    "ON COMMIT can only be used on temporary tables").into());
            }
            Command::CreatePartition {
                on_commit,
                storage: options::bind(node.partition_storage(), false, node.partition_by().is_some())?,
                partition: node.partition_by(),
                options,
                unlogged,
                target: create::table_target(child, temporary, unlogged)?,
                parent: TableReference {
                    schema: parent.schema.map(Node::as_text),
                    name: parent.table.as_text(),
                },
                bound,
            }
        }
        NodeKind::CommentFunction => {
            let (function, text) = node.function_comment().ok_or_else(sql_error::syntax)?;
            let text = text.map(std::str::from_utf8).transpose().map_err(|_| sql_error::syntax())?;
            Command::CommentFunction(function, text)
        }
        NodeKind::CommentRelation => {
            let (name, target, text) = node.relation_comment().ok_or_else(sql_error::syntax)?;
            let owner = TableReference { schema: name.schema.map(Node::as_text), name: name.table.as_text() };
            let text = text.map(std::str::from_utf8).transpose().map_err(|_| sql_error::syntax())?;
            let object = match target {
                parser::CommentTarget::Domain => return Ok(Some(Command::CommentDomain(owner, None, text))),
                parser::CommentTarget::DomainConstraint(name) => {
                    return Ok(Some(Command::CommentDomain(owner, Some(name), text)));
                }
                parser::CommentTarget::Role => {
                    if owner.schema.is_some() { return Err(sql_error::syntax()); }
                    return Ok(Some(Command::CommentRole(std::str::from_utf8(owner.name)?, text)));
                }
                parser::CommentTarget::Table => catalog::CommentTarget::Table,
                parser::CommentTarget::View => catalog::CommentTarget::View,
                parser::CommentTarget::Sequence => catalog::CommentTarget::Sequence,
                parser::CommentTarget::Index => catalog::CommentTarget::Index,
                parser::CommentTarget::Trigger(name) => catalog::CommentTarget::Trigger(name),
                parser::CommentTarget::Column(name) => catalog::CommentTarget::Column(name),
                parser::CommentTarget::Constraint(name) => catalog::CommentTarget::Constraint(name),
            };
            Command::Comment(owner, object, text)
        }
        NodeKind::CreateCast | NodeKind::DropCast => {
            Command::Cast(node.cast_ddl().ok_or_else(sql_error::syntax)?, drop_behavior(node))
        }
        NodeKind::CreateOperator | NodeKind::TransferOperator | NodeKind::DropOperator => {
            let syntax = node.binary_operator_ddl().ok_or_else(sql_error::syntax)?;
            if syntax.right.kind() == NodeKind::Missing {
                let mut diagnostic = sql_error::Diagnostic::error(sql_error::SqlState::SYNTAX_ERROR, "missing argument");
                diagnostic.hint = Some("Use NONE to denote the missing argument of a unary operator.".into());
                return Err(diagnostic.at_offset(syntax.right.span().start).into());
            }
            Command::BinaryOperator(syntax, drop_behavior(node))
        }
        NodeKind::TransferOperatorClass | NodeKind::TransferOperatorFamily |
        NodeKind::CreateOperatorFamily | NodeKind::AddOperatorFamily | NodeKind::DropFamilyOperator |
        NodeKind::CreateOperatorClass | NodeKind::DropOperatorClass | NodeKind::DropOperatorFamily => {
            Command::OperatorClass(node.operator_class().ok_or_else(sql_error::syntax)?, drop_behavior(node))
        }
        NodeKind::PgSupportCreate | NodeKind::PgSupportMove | NodeKind::PgSupportDrop | NodeKind::PgAggregateComment => {
            Command::Support(node.support_object().ok_or_else(sql_error::syntax)?)
        }
        NodeKind::PgViewRule => Command::ViewRule(node.view_rule().ok_or_else(sql_error::syntax)?),
        NodeKind::PgRule if node.statement_rule().is_some() => {
            Command::StatementRule(node.statement_rule().ok_or_else(sql_error::syntax)?)
        }
        NodeKind::PgRule => {
            fn table(t: TableNameSyntax<'_>) -> TableReference<'_> {
                TableReference { schema: t.schema.map(Node::as_text), name: t.table.as_text() }
            }
            let (view, target, update, if_exists) = node.pg_rule().ok_or_else(sql_error::syntax)?;
            Command::Rule(RowRule {
                cascade: node.rule_cascade(),
                row_rule: node.row_rule(),
                delete_column: node.delete_rule_column().map(std::str::from_utf8).transpose()?,
                values: node.rule_values(),
                update, if_exists, view: table(view), name: std::str::from_utf8(node.as_text())?, target: target.map(table),
            })
        }
        NodeKind::PgMaintenance => {
            let (name, vacuum, analyze, full, fields) = node.pg_maintenance().ok_or_else(sql_error::syntax)?;
            let table = name.map(|name| TableReference {
                schema: name.schema.map(Node::as_text),
                name: name.table.as_text(),
            });
            let columns = fields.iter().map(|c| std::str::from_utf8(c.as_text())).collect::<Result<_, _>>()?;
            Command::Maintenance { table, vacuum, analyze, full, columns }
        }
        NodeKind::PgCall => {
            let (name, args) = node.pg_call().ok_or_else(sql_error::syntax)?;
            Command::Call(name, args)
        }
        NodeKind::PgDo => Command::Block(node.inline_language(), node.as_text(), node.span()),
        NodeKind::CreateTriggerFunction | NodeKind::CreateStatementTrigger | NodeKind::RenameTrigger | NodeKind::DropStatementTrigger =>
            Command::Trigger(node.statement_trigger().ok_or_else(sql_error::syntax)?),
        NodeKind::CreateSqlFunction | NodeKind::AlterSqlFunction | NodeKind::DropSqlFunction => {
            Command::Function(node.sql_functions().ok_or_else(sql_error::syntax)?, drop_behavior(node))
        }
        NodeKind::CreateTypedTable => {
            let (table, ty, options) = node.create_typed_table().ok_or_else(sql_error::syntax)?;
            check_column_overrides(options, "typed tables")?;
            if options.iter().filter_map(Node::partition_column_options).flatten()
                .any(|attr| attr.kind() == NodeKind::GeneratedColumn) {
                return Err(sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                    "generated columns are not supported on typed tables").into());
            }
            if !options.is_empty() {
                return Err(sql_error::unsupported());
            }
            Command::CreateTyped(
                TableReference { schema: table.schema.map(Node::as_text), name: table.table.as_text() },
                TableReference { schema: ty.schema.map(Node::as_text), name: ty.table.as_text() },
            )
        }
        NodeKind::CreateBaseType | NodeKind::CreateEnum
        | NodeKind::AddEnumValue | NodeKind::RenameEnumValue
        | NodeKind::CreateRange
        | NodeKind::AlterDomain
        | NodeKind::CreateDomain
        | NodeKind::CreateComposite
        | NodeKind::MoveComposite | NodeKind::MoveDomain
        | NodeKind::RenameType | NodeKind::RenameDomain | NodeKind::AlterComposite => {
            let (name, elements) = node.type_statement().ok_or_else(sql_error::syntax)?;
            let target = TableReference {
                schema: name.schema.map(Node::as_text),
                name: name.table.as_text(),
            };
            if matches!(node.kind(), NodeKind::MoveComposite | NodeKind::MoveDomain
                | NodeKind::RenameType | NodeKind::RenameDomain) {
                let dest = std::str::from_utf8(elements[0].as_text())?;
                let change = if matches!(node.kind(), NodeKind::RenameType | NodeKind::RenameDomain) {
                    TypeNameChange::Rename(dest)
                } else {
                    TypeNameChange::SetSchema(dest)
                };
                Command::AlterTypeName {
                    target, change,
                    domain: matches!(node.kind(), NodeKind::MoveDomain | NodeKind::RenameDomain),
                }
            } else if node.kind() == NodeKind::CreateRange {
                Command::CreateRange(target, elements)
            } else if node.kind() == NodeKind::CreateBaseType {
                Command::CreateBaseType(target, elements)
            } else if let Some((if_absent, after)) = node.enum_add_options() {
                let label = std::str::from_utf8(elements[0].as_text())?;
                let neighbor = elements.get(1).map(|n| std::str::from_utf8(n.as_text()))
                    .transpose()?.map(|name| (name, after));
                Command::AddEnumValue { target, label, neighbor, if_absent }
            } else if node.kind() == NodeKind::RenameEnumValue {
                Command::RenameEnumValue(target, std::str::from_utf8(elements[0].as_text())?,
                    std::str::from_utf8(elements[1].as_text())?)
            } else if node.kind() == NodeKind::CreateEnum {
                Command::CreateEnum(target, elements)
            } else if node.kind() == NodeKind::AlterDomain {
                Command::AlterDomain(target, &elements[0], drop_behavior(&elements[0]))
            } else if node.kind() == NodeKind::CreateDomain {
                Command::CreateDomain(target, &elements[0], &elements[1..])
            } else if node.kind() == NodeKind::CreateComposite {
                Command::CreateComposite(CreateTable {
                    on_commit: parser::OnCommit::Default,
                    storage: Vec::new(),
                    inherits: Vec::new(),
                    target,
                    elements,
                    unlogged: false,
                    partition: None,
                    if_not_exists: false,
                })
            } else {
                Command::AlterComposite(target, alter::attributes(elements)?)
            }
        }
        NodeKind::AlterView => {
            use ::catalog::ViewChange;
            let (name, column, dest, schema) = node.alter_view().ok_or_else(sql_error::syntax)?;
            if let Some((column, value)) = node.alter_view_default() {
                return Ok(Some(Command::AlterTable {
                    table: TableReference { schema: name.schema.map(Node::as_text), name: name.table.as_text() },
                    actions: alter::AlterTable {
                        origin: alter::AlterOrigin::View,
                        if_exists: false,
                        only: false,
                        commands: vec![alter::AlterTableCmd::Column(ColumnChange::Default(column, value))],
                    },
                }));
            }
            if let Some((reset, nodes)) = node.alter_view_options() {
                let target = TableReference { schema: name.schema.map(Node::as_text), name: name.table.as_text() };
                return Ok(Some(Command::AlterViewOptions(target, options::bind_alter_options(nodes, reset, true)?)));
            }
            let dest = std::str::from_utf8(dest).map_err(|_| sql_error::syntax())?;
            Command::AlterView {
                target: TableReference {
                    schema: name.schema.map(Node::as_text),
                    name: name.table.as_text(),
                },
                change: match column {
                    Some(column) => ViewChange::RenameColumn(
                        std::str::from_utf8(column).map_err(|_| sql_error::syntax())?,
                        dest,
                    ),
                    None if node.changes_view_owner() => ViewChange::Owner(dest),
                    None if schema => ViewChange::SetSchema(dest),
                    None => ViewChange::Rename(dest),
                },
            }
        }
        NodeKind::CreateView => {
            let view = node.view_definition().ok_or_else(sql_error::unsupported)?;
            if view.alter || !view.definer.is_empty() {
                return Err(sql_error::unsupported());
            }
            let name = TableNameSyntax::from_relation(view.relation);
            Command::CreateView {
                options: options::view_options(&view)?,
                replace: view.replace,
                target: create::table_target(name, view.temporary, false)?,
                columns: view.columns,
                query: make_query(view.query),
            }
        }
        NodeKind::CreateTable => {
            let syntax = node.create_table().ok_or_else(sql_error::unsupported)?;
            if syntax.on_commit != parser::OnCommit::Default && !syntax.temporary
                && !syntax.name.schema.is_some_and(|schema| schema.as_text() == b"pg_temp")
            {
                return Err(sql_error::Diagnostic::error(sql_error::SqlState::INVALID_TABLE_DEFINITION,
                    "ON COMMIT can only be used on temporary tables").into());
            }
            if let Some(as_query) = syntax.query {
                if syntax.partition.is_some()
                    || !syntax.elements.is_empty()
                    || !syntax.inherits.is_empty()
                {
                    return Err(sql_error::unsupported());
                }
                Command::CreateAs {
                    explain: None, materialized: false,
                    on_commit: syntax.on_commit,
                    storage: options::bind(syntax.storage, false, false)?,
                    unlogged: syntax.unlogged,
                    target: create::table_target(syntax.name, syntax.temporary, syntax.unlogged)?,
                    query: make_query(as_query.statement),
                    aliases: as_query.aliases,
                    data: as_query.data,
                    if_not_exists: syntax.if_not_exists,
                }
            } else {
                Command::CreateTable(create::prepare(node)?)
            }
        }
        NodeKind::AlterTable => alter::prepare(node)?,
        NodeKind::ClusterTable => {
            let (name, index) = node.cluster_table().ok_or_else(sql_error::syntax)?;
            Command::ClusterTable(TableReference {
                schema: name.schema.map(Node::as_text),
                name: name.table.as_text(),
            }, index.map(std::str::from_utf8).transpose()?)
        }
        NodeKind::AttachIndex => {
            let (names, if_exists) = node.attach_index().ok_or_else(sql_error::syntax)?;
            let [parent, child] = target_names(names).try_into().map_err(|_| sql_error::syntax())?;
            Command::AttachIndex { parent, child, if_exists }
        }
        NodeKind::CreateMaterializedView => {
            let (name, query, aliases, data, if_not_exists) = node.materialized_view().ok_or_else(sql_error::syntax)?;
            Command::CreateAs {
                explain: None, materialized: true, on_commit: parser::OnCommit::Default, storage: Vec::new(), unlogged: false,
                target: TableReference { schema: name.schema.map(Node::as_text), name: name.table.as_text() },
                query: make_query(query),
                aliases, data, if_not_exists,
            }
        }
        NodeKind::RefreshMaterializedView => {
            let (name, data, concurrently) = node.refresh_materialized_view().ok_or_else(sql_error::syntax)?;
            Command::RefreshMaterializedView(TableReference {
                schema: name.schema.map(Node::as_text), name: name.table.as_text(),
            }, data, concurrently)
        }
        NodeKind::ReindexSchema => Command::ReindexSchema(std::str::from_utf8(node.as_text())?),
        NodeKind::ReindexIndex | NodeKind::ReindexTable => {
            let (name, concurrently) = node.reindex_relation().ok_or_else(sql_error::syntax)?;
            Command::ReindexRelation {
                name: TableReference {
                    schema: name.schema.map(Node::as_text),
                    name: name.table.as_text(),
                },
                table: node.kind() == NodeKind::ReindexTable,
                concurrently,
            }
        }
        NodeKind::TruncateTable => {
            let Some(TableMutationSyntax::Truncate { tables, restart, cascade }) = node.table_mutation() else {
                return Err(sql_error::unsupported());
            };
            Command::TruncateTable {
                tables: tables.into_iter().map(|(name, only)| (TableReference {
                    schema: name.schema.map(Node::as_text),
                    name: name.table.as_text(),
                }, only)).collect(),
                restart,
                cascade,
            }
        }
        NodeKind::CreateSequence | NodeKind::AlterSequence => {
            let (name, optional, unlogged, temporary, entries) = node.sequence_options().ok_or_else(sql_error::syntax)?;
            let mut target = TableReference { schema: name.schema.map(Node::as_text), name: name.table.as_text() };
            if temporary {
                if target.schema.is_some_and(|name| name != b"pg_temp") {
                    return Err(sql_error::Diagnostic::error(sql_error::SqlState::INVALID_TABLE_DEFINITION,
                        "cannot create temporary relation in non-temporary schema").into());
                }
                target.schema = Some(b"pg_temp");
            }
            let owner = match node.sequence_owner().map_err(|_| {
                let mut error = sql_error::Diagnostic::error(
                    sql_error::SqlState::SYNTAX_ERROR, "invalid OWNED BY option",
                );
                error.hint = Some("Specify OWNED BY table.column or OWNED BY NONE.".into());
                error
            })? {
                Some(Some((name, column))) => Some(Some((TableReference {
                    schema: name.schema.map(Node::as_text),
                    name: name.table.as_text(),
                }, std::str::from_utf8(column.as_text())?))),
                Some(None) => Some(None),
                None => None,
            };
            let mut types = node.sequence_types();
            let ty = types.next();
            if types.next().is_some() {
                return Err(column_error(columns::ColumnError::ConflictingAttributes));
            }
            let mut entries = entries.peekable();
            let has_changes = ty.is_some() || entries.peek().is_some();
            let changes = columns::sequence_changes(entries).map_err(column_error)?;
            if node.kind() == NodeKind::AlterSequence {
                Command::AlterSequence { target, ty, if_exists: optional, changes: has_changes.then_some(changes), owner }
            } else {
                Command::CreateSequence {
                    target, if_not_exists: optional, unlogged, owner: owner.flatten(), ty, changes,
                }
            }
        }
        NodeKind::DropType | NodeKind::DropDomain => {
            let (names, if_exists) = node.drop_targets().ok_or_else(sql_error::syntax)?;
            Command::DropType {
                targets: target_names(names),
                domain: node.kind() == NodeKind::DropDomain,
                behavior: drop_behavior(node),
                if_exists,
            }
        }
        NodeKind::CreateForeignDataWrapper | NodeKind::CreateServer
        | NodeKind::DropForeignDataWrapper | NodeKind::DropServer => return Err(sql_error::unsupported()),
        NodeKind::CreateExtension | NodeKind::DropExtension => {
            let (optional, schema) = node.extension_options().ok_or_else(sql_error::syntax)?;
            let name = std::str::from_utf8(node.as_text())?;
            if node.kind() == NodeKind::CreateExtension {
                Command::CreateExtension {
                    name, schema: schema.map(std::str::from_utf8).transpose()?, if_absent: optional,
                }
            } else {
                Command::DropExtension { name, if_exists: optional, behavior: drop_behavior(node) }
            }
        }
        NodeKind::CreateIndex => Command::CreateIndex(
            crate::index::prepare(node).ok_or_else(sql_error::unsupported)?,
        ),
        NodeKind::CreateSchema | NodeKind::RenameSchema | NodeKind::PgSchemaOwner | NodeKind::PgRenameRole => {
            let (name, dest, optional) = node.schema_change().ok_or_else(sql_error::unsupported)?;
            let name = std::str::from_utf8(name).map_err(|_| sql_error::syntax())?;
            match node.kind() {
                NodeKind::CreateSchema => Command::CreateSchema {
                    name,
                    owner: dest.map(std::str::from_utf8).transpose()?,
                    if_absent: optional,
                    elements: node.schema_elements(),
                    source,
                },
                NodeKind::PgSchemaOwner => Command::SchemaOwner {
                    name, owner: std::str::from_utf8(dest.ok_or_else(sql_error::syntax)?)?,
                },
                NodeKind::PgRenameRole => Command::RenameRole {
                    name, dest: std::str::from_utf8(dest.ok_or_else(sql_error::syntax)?)?,
                },
                _ => Command::RenameSchema {
                    name,
                    dest: std::str::from_utf8(dest.ok_or_else(sql_error::syntax)?)
                        .map_err(|_| sql_error::syntax())?,
                },
            }
        }
        NodeKind::DropSchema => {
            let (targets, if_exists) = node.drop_targets().ok_or_else(sql_error::unsupported)?;
            let names = targets
                .iter()
                .map(|n| std::str::from_utf8(n.as_text()).map_err(|_| sql_error::syntax()))
                .collect::<Result<_, _>>()?;
            Command::DropSchema {
                names,
                if_exists,
                behavior: drop_behavior(node),
            }
        }
        NodeKind::PgDatabaseRename => {
            let (name, dest) = node.database_rename().ok_or_else(sql_error::syntax)?;
            Command::RenameDatabase(name, dest)
        }
        NodeKind::PgDatabaseLimit => return Err(sql_error::unsupported()),
        NodeKind::PgDatabaseOwner => {
            let (name, owner) = node.database_owner().ok_or_else(sql_error::syntax)?;
            Command::DatabaseOwner(name, owner)
        }
        NodeKind::CreateTablespace | NodeKind::DropTablespace => return Err(sql_error::unsupported()),
        NodeKind::CreateDatabase => {
            // The catalog bootstraps a fresh UTF-8 database with C locale.
            for (kind, value) in node.database_options() {
                let value = std::str::from_utf8(value).map_err(|_| sql_error::syntax())?;
                match kind {
                    NodeKind::PgEncoding if value.eq_ignore_ascii_case("utf8") || value.eq_ignore_ascii_case("utf-8") => {}
                    NodeKind::PgLcCollate | NodeKind::PgLcCtype if matches!(value, "C" | "POSIX") => {}
                    NodeKind::PgTemplate if value == "template0" => {}
                    _ => return Err(sql_error::unsupported()),
                }
            }
            Command::CreateDatabase { name: std::str::from_utf8(node.as_text())? }
        }
        NodeKind::DropDatabase => {
            let syntax = node.drop_database().ok_or_else(sql_error::unsupported)?;
            Command::DropDatabase {
                force: syntax.force,
                name: std::str::from_utf8(syntax.name).map_err(|_| sql_error::syntax())?,
                if_exists: syntax.if_exists,
            }
        }
        _ => return Ok(None),
    };
    Ok(Some(ddl))
}

fn check_column_overrides(options: &[Node], kind: &str) -> error::Result<()> {
    if options.iter().filter_map(Node::partition_column_options)
        .flatten().any(|attr| attr.kind() == NodeKind::IdentityColumn)
    {
        return Err(sql_error::Diagnostic::error(
            sql_error::SqlState::FEATURE_NOT_SUPPORTED,
            format!("identity columns are not supported on {kind}"),
        ).into());
    }
    Ok(())
}

pub fn table_name<'a>(source: TableReference<'a>) -> error::Result<catalog::TableName<'a>> {
    let table = std::str::from_utf8(source.name).map_err(|_| sql_error::syntax())?;
    let schema = match source.schema {
        Some(name) => std::str::from_utf8(name).map_err(|_| sql_error::syntax())?,
        None => "",
    };
    Ok(catalog::TableName { schema, table })
}
