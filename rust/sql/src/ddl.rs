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

pub(crate) mod alter;
mod create;
mod options;
pub(crate) use options::{bind_alter_options, partition_options_error};
pub(crate) mod defaults;
pub(crate) mod definition;
pub(crate) use create::CreateTable;
use parser::{DatabaseDefinitionSyntax, Node, NodeKind, TableMutationSyntax, TableNameSyntax};

pub(crate) use binding::ddl::CreateIndex;

use crate::TableReference;
use ::ddl::DropBehavior;

pub(crate) fn target_names(nodes: &[Node]) -> Vec<TableReference<'_>> {
    nodes.iter().map(|node| {
        let name = TableNameSyntax::from_relation(node);
        TableReference {
            schema: name.schema.map(Node::as_text),
            name: name.table.as_text(),
        }
    }).collect()
}

fn drop_behavior(node: &Node) -> DropBehavior {
    if node.drop_cascade() {
        DropBehavior::Cascade
    } else {
        DropBehavior::Restrict
    }
}

pub(crate) enum TypeNameChange<'a> {
    Rename(&'a str),
    SetSchema(&'a str),
}

pub(crate) enum DropKind {
    ForeignTable,
    Sequence,
    View,
    MaterializedView,
    Table,
    Index,
}

pub(crate) enum DdlStatement<'sql> {
    Policy(parser::TableNameSyntax<'sql>, parser::PolicyAction<'sql>, &'sql [u8]),
    Privileges(parser::RelationPrivileges<'sql>),
    Support(parser::SupportSyntax<'sql>),
    StatementRule(parser::StatementRuleSyntax<'sql>),
    ViewRule(parser::ViewRuleSyntax<'sql>),
    Rule {
        cascade: bool,
        row_rule: bool,
        delete_column: Option<&'sql str>,
        values: &'sql [Node],
        if_exists: bool,
        update: bool,
        view: TableReference<'sql>,
        name: &'sql str,
        target: Option<TableReference<'sql>>,
    },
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
    AlterComposite(TableReference<'sql>, Vec<alter::AttributeAction<'sql>>),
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
        query: crate::QuerySource<'sql>,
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
        query: crate::QuerySource<'sql>,
    },
    AlterTable {
        table: TableReference<'sql>,
        actions: alter::AlterTable<'sql>,
    },
    DropRelations {
        concurrently: bool,
        kind: DropKind,
        behavior: DropBehavior,
        relations: Vec<TableReference<'sql>>,
        if_exists: bool,
    },
    CreateForeignObject { name: &'sql str, wrapper: Option<&'sql str> },
    DropForeignObject { kind: catalog::ForeignObject, name: &'sql str, if_exists: bool, behavior: DropBehavior },
    CreateExtension { name: &'sql str, schema: Option<&'sql str>, if_absent: bool },
    DropExtension { name: &'sql str, if_exists: bool, behavior: DropBehavior },
    CreateIndex(CreateIndex<'sql>),
    DropIndex {
        table: TableReference<'sql>,
        name: &'sql [u8],
    },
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
    CreatePublication {
        name: &'sql str,
        tables: Vec<(TableReference<'sql>, Vec<&'sql str>)>,
        schemas: Vec<&'sql str>,
        options: catalog::PublicationOptions,
    },
    DropPublication {
        names: Vec<&'sql str>,
        if_exists: bool,
    },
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
    DatabaseLimit(&'sql str, i32),
    DatabaseOwner(&'sql str, parser::RoleSpec<'sql>),
    CreateTablespace { name: &'sql str, location: &'sql str },
    DropTablespace { name: &'sql str, if_exists: bool },
    CreateDatabase {
        name: &'sql str,
        if_not_exists: bool,
    },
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
pub(crate) fn prepare_ddl<'a>(
    node: &'a Node,
    source: &'a [u8],
    settings: crate::CompileSettings,
) -> error::Result<Option<DdlStatement<'a>>> {
    if let Some((creation, options)) = node.explained_creation() {
        let mut command = prepare_ddl(creation, source, settings)?;
        let Some(DdlStatement::CreateAs { explain, .. }) = &mut command else {
            return Err(sql_error::unsupported());
        };
        *explain = Some(options);
        return Ok(command);
    }
    let ddl = match node.kind() {
        NodeKind::PgCreateStatistics | NodeKind::PgDropStatistics
        | NodeKind::PgCommentStatistics | NodeKind::PgAlterStatistics =>
            DdlStatement::Statistics(node.statistics_command().ok_or_else(sql_error::syntax)?),
        NodeKind::PgCreatePublication => {
            let mut tables = Vec::new();
            for (table, columns) in node.publication_tables() {
                let target = TableReference {
                    schema: table.schema.map(Node::as_text),
                    name: table.table.as_text(),
                };
                let columns = columns.iter().map(|col| std::str::from_utf8(col.as_text()))
                    .collect::<Result<_, _>>()?;
                tables.push((target, columns));
            }
            DdlStatement::CreatePublication {
                name: std::str::from_utf8(node.as_text())?,
                options: options::publication(node)?,
                tables,
                schemas: node.publication_schemas().map(std::str::from_utf8).collect::<Result<_, _>>()?,
            }
        }
        NodeKind::PgDropPublication => DdlStatement::DropPublication {
            names: node.dropped_publications().map(std::str::from_utf8).collect::<Result<_, _>>()?,
            if_exists: node.drop_publication_if_exists(),
        },
        NodeKind::CreatePolicy | NodeKind::RowSecurity | NodeKind::DropPolicy => {
            let (name, action) = node.row_security().ok_or_else(sql_error::syntax)?;
            DdlStatement::Policy(name, action, source)
        }
        NodeKind::PgGrant | NodeKind::PgRevoke =>
            DdlStatement::Privileges(node.relation_privileges().ok_or_else(sql_error::syntax)?),
        NodeKind::PgGrantMembers | NodeKind::PgRevokeMembers =>
            DdlStatement::RoleMembership(node.pg_role_membership().ok_or_else(sql_error::syntax)?),
        NodeKind::PgCreateRole | NodeKind::PgCreateUser | NodeKind::PgAlterRole => {
            let name = std::str::from_utf8(node.as_text())?;
            let syntax = node.role_definition().ok_or_else(sql_error::syntax)?;
            if syntax.connection_limit.is_some_and(|limit| limit < -1) {
                return Err(sql_error::Diagnostic::error(sql_error::SqlState::INVALID_PARAMETER_VALUE,
                    "invalid connection limit").into());
            }
            let options = catalog::RoleOptions {
                connection_limit: syntax.connection_limit,
                login: syntax.login,
                inherit: syntax.inherit,
                superuser: syntax.superuser,
                createrole: syntax.createrole,
                createdb: syntax.createdb,
                replication: syntax.replication,
                bypassrls: syntax.bypassrls,
                password: None,
            };
            if node.kind() == NodeKind::PgAlterRole {
                DdlStatement::AlterRole { name, options, password: syntax.password }
            } else {
                DdlStatement::CreateRole {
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
                Some(to) => DdlStatement::ReassignOwned(roles, to),
                None => DdlStatement::DropOwned(roles, drop_behavior(node)),
            }
        }
        NodeKind::PgDropRole | NodeKind::PgDropRoleIfExists => DdlStatement::DropRole {
            names: node.role_names(),
            if_exists: node.kind() == NodeKind::PgDropRoleIfExists,
        },
        NodeKind::AlterPersistence => {
            let (name, unlogged) = node.sequence_persistence().ok_or_else(sql_error::syntax)?;
            let target = TableReference {
                schema: name.schema.map(Node::as_text),
                name: name.table.as_text(),
            };
            DdlStatement::AlterSequencePersistence { target, unlogged }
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
            DdlStatement::CreatePartition {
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
            DdlStatement::CommentFunction(function, text)
        }
        NodeKind::CommentRelation => {
            let (name, target, text) = node.relation_comment().ok_or_else(sql_error::syntax)?;
            let owner = TableReference { schema: name.schema.map(Node::as_text), name: name.table.as_text() };
            let text = text.map(std::str::from_utf8).transpose().map_err(|_| sql_error::syntax())?;
            let object = match target {
                parser::CommentTarget::Domain => return Ok(Some(DdlStatement::CommentDomain(owner, None, text))),
                parser::CommentTarget::DomainConstraint(name) => {
                    return Ok(Some(DdlStatement::CommentDomain(owner, Some(name), text)));
                }
                parser::CommentTarget::Role => {
                    if owner.schema.is_some() { return Err(sql_error::syntax()); }
                    return Ok(Some(DdlStatement::CommentRole(std::str::from_utf8(owner.name)?, text)));
                }
                parser::CommentTarget::Table => catalog::CommentTarget::Table,
                parser::CommentTarget::View => catalog::CommentTarget::View,
                parser::CommentTarget::Sequence => catalog::CommentTarget::Sequence,
                parser::CommentTarget::Index => catalog::CommentTarget::Index,
                parser::CommentTarget::Trigger(name) => catalog::CommentTarget::Trigger(name),
                parser::CommentTarget::Column(name) => catalog::CommentTarget::Column(name),
                parser::CommentTarget::Constraint(name) => catalog::CommentTarget::Constraint(name),
            };
            DdlStatement::Comment(owner, object, text)
        }
        NodeKind::CreateCast | NodeKind::DropCast => {
            DdlStatement::Cast(node.cast_ddl().ok_or_else(sql_error::syntax)?, drop_behavior(node))
        }
        NodeKind::CreateOperator | NodeKind::TransferOperator | NodeKind::DropOperator => {
            let syntax = node.binary_operator_ddl().ok_or_else(sql_error::syntax)?;
            if syntax.right.kind() == NodeKind::Missing {
                let mut diagnostic = sql_error::Diagnostic::error(sql_error::SqlState::SYNTAX_ERROR, "missing argument");
                diagnostic.hint = Some("Use NONE to denote the missing argument of a unary operator.".into());
                return Err(diagnostic.at_offset(syntax.right.span().start).into());
            }
            DdlStatement::BinaryOperator(syntax, drop_behavior(node))
        }
        NodeKind::TransferOperatorClass | NodeKind::TransferOperatorFamily |
        NodeKind::CreateOperatorFamily | NodeKind::AddOperatorFamily | NodeKind::DropFamilyOperator |
        NodeKind::CreateOperatorClass | NodeKind::DropOperatorClass | NodeKind::DropOperatorFamily => {
            DdlStatement::OperatorClass(node.operator_class().ok_or_else(sql_error::syntax)?, drop_behavior(node))
        }
        NodeKind::PgSupportCreate | NodeKind::PgSupportMove | NodeKind::PgSupportDrop | NodeKind::PgAggregateComment => {
            DdlStatement::Support(node.support_object().ok_or_else(sql_error::syntax)?)
        }
        NodeKind::PgViewRule => DdlStatement::ViewRule(node.view_rule().ok_or_else(sql_error::syntax)?),
        NodeKind::PgRule if node.statement_rule().is_some() => {
            DdlStatement::StatementRule(node.statement_rule().ok_or_else(sql_error::syntax)?)
        }
        NodeKind::PgRule => {
            fn table(t: TableNameSyntax<'_>) -> TableReference<'_> {
                TableReference { schema: t.schema.map(Node::as_text), name: t.table.as_text() }
            }
            let (view, target, update, if_exists) = node.pg_rule().ok_or_else(sql_error::syntax)?;
            DdlStatement::Rule {
                cascade: node.rule_cascade(),
                row_rule: node.row_rule(),
                delete_column: node.delete_rule_column().map(std::str::from_utf8).transpose()?,
                values: node.rule_values(),
                update, if_exists, view: table(view), name: std::str::from_utf8(node.as_text())?, target: target.map(table),
            }
        }
        NodeKind::PgMaintenance => {
            let (name, vacuum, analyze, full, fields) = node.pg_maintenance().ok_or_else(sql_error::syntax)?;
            let table = name.map(|name| TableReference {
                schema: name.schema.map(Node::as_text),
                name: name.table.as_text(),
            });
            let columns = fields.iter().map(|c| std::str::from_utf8(c.as_text())).collect::<Result<_, _>>()?;
            DdlStatement::Maintenance { table, vacuum, analyze, full, columns }
        }
        NodeKind::PgCall => {
            let (name, args) = node.pg_call().ok_or_else(sql_error::syntax)?;
            DdlStatement::Call(name, args)
        }
        NodeKind::PgDo => DdlStatement::Block(node.inline_language(), node.as_text(), node.span()),
        NodeKind::CreateTriggerFunction | NodeKind::CreateStatementTrigger | NodeKind::RenameTrigger | NodeKind::DropStatementTrigger =>
            DdlStatement::Trigger(node.statement_trigger().ok_or_else(sql_error::syntax)?),
        NodeKind::CreateSqlFunction | NodeKind::AlterSqlFunction | NodeKind::DropSqlFunction => {
            DdlStatement::Function(node.sql_functions().ok_or_else(sql_error::syntax)?, drop_behavior(node))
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
            DdlStatement::CreateTyped(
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
                DdlStatement::AlterTypeName {
                    target, change,
                    domain: matches!(node.kind(), NodeKind::MoveDomain | NodeKind::RenameDomain),
                }
            } else if node.kind() == NodeKind::CreateRange {
                DdlStatement::CreateRange(target, elements)
            } else if node.kind() == NodeKind::CreateBaseType {
                DdlStatement::CreateBaseType(target, elements)
            } else if let Some((if_absent, after)) = node.enum_add_options() {
                let label = std::str::from_utf8(elements[0].as_text())?;
                let neighbor = elements.get(1).map(|n| std::str::from_utf8(n.as_text()))
                    .transpose()?.map(|name| (name, after));
                DdlStatement::AddEnumValue { target, label, neighbor, if_absent }
            } else if node.kind() == NodeKind::RenameEnumValue {
                DdlStatement::RenameEnumValue(target, std::str::from_utf8(elements[0].as_text())?,
                    std::str::from_utf8(elements[1].as_text())?)
            } else if node.kind() == NodeKind::CreateEnum {
                DdlStatement::CreateEnum(target, elements)
            } else if node.kind() == NodeKind::AlterDomain {
                DdlStatement::AlterDomain(target, &elements[0], drop_behavior(&elements[0]))
            } else if node.kind() == NodeKind::CreateDomain {
                DdlStatement::CreateDomain(target, &elements[0], &elements[1..])
            } else if node.kind() == NodeKind::CreateComposite {
                DdlStatement::CreateComposite(CreateTable {
                    foreign_server: None,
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
                DdlStatement::AlterComposite(target, alter::attributes(elements)?)
            }
        }
        NodeKind::AlterView => {
            use ::catalog::ViewChange;
            let (name, column, dest, schema) = node.alter_view().ok_or_else(sql_error::syntax)?;
            if let Some((column, value)) = node.alter_view_default() {
                return Ok(Some(DdlStatement::AlterTable {
                    table: TableReference { schema: name.schema.map(Node::as_text), name: name.table.as_text() },
                    actions: alter::AlterTable {
                        origin: alter::AlterOrigin::View,
                        if_exists: false,
                        only: false,
                        commands: vec![alter::AlterTableCmd::Column(crate::ColumnChange::Default(column, value))],
                    },
                }));
            }
            if let Some((reset, nodes)) = node.alter_view_options() {
                let target = TableReference { schema: name.schema.map(Node::as_text), name: name.table.as_text() };
                return Ok(Some(DdlStatement::AlterViewOptions(target, bind_alter_options(nodes, reset, true)?)));
            }
            let dest = std::str::from_utf8(dest).map_err(|_| sql_error::syntax())?;
            DdlStatement::AlterView {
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
            DdlStatement::CreateView {
                options: options::view_options(&view)?,
                replace: view.replace,
                target: create::table_target(name, view.temporary, false)?,
                columns: view.columns,
                query: crate::QuerySource {
                    node: view.query,
                    source,
                    settings,
                },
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
                if !syntax.options.is_empty()
                    || !syntax.hints.is_empty()
                    || syntax.partition.is_some()
                    || !syntax.elements.is_empty()
                    || !syntax.inherits.is_empty()
                    || as_query.insert_mode != parser::TableSelectMode::Select
                {
                    return Err(sql_error::unsupported());
                }
                DdlStatement::CreateAs {
                    explain: None, materialized: false,
                    on_commit: syntax.on_commit,
                    storage: options::bind(syntax.storage, false, false)?,
                    unlogged: syntax.unlogged,
                    target: create::table_target(syntax.name, syntax.temporary, syntax.unlogged)?,
                    query: crate::QuerySource {
                        node: as_query.statement,
                        source,
                        settings,
                    },
                    aliases: as_query.aliases,
                    data: as_query.data,
                    if_not_exists: syntax.if_not_exists,
                }
            } else {
                DdlStatement::CreateTable(create::prepare(node)?)
            }
        }
        NodeKind::AlterTable => alter::prepare(node)?,
        NodeKind::ClusterTable => {
            let (name, index) = node.cluster_table().ok_or_else(sql_error::syntax)?;
            DdlStatement::ClusterTable(TableReference {
                schema: name.schema.map(Node::as_text),
                name: name.table.as_text(),
            }, index.map(std::str::from_utf8).transpose()?)
        }
        NodeKind::AttachIndex => {
            let (names, if_exists) = node.attach_index().ok_or_else(sql_error::syntax)?;
            let [parent, child] = target_names(names).try_into().map_err(|_| sql_error::syntax())?;
            DdlStatement::AttachIndex { parent, child, if_exists }
        }
        NodeKind::CreateMaterializedView => {
            let (name, query, aliases, data, if_not_exists) = node.materialized_view().ok_or_else(sql_error::syntax)?;
            DdlStatement::CreateAs {
                explain: None, materialized: true, on_commit: parser::OnCommit::Default, storage: Vec::new(), unlogged: false,
                target: TableReference { schema: name.schema.map(Node::as_text), name: name.table.as_text() },
                query: crate::QuerySource { node: query, source, settings },
                aliases, data, if_not_exists,
            }
        }
        NodeKind::RefreshMaterializedView => {
            let (name, data, concurrently) = node.refresh_materialized_view().ok_or_else(sql_error::syntax)?;
            DdlStatement::RefreshMaterializedView(TableReference {
                schema: name.schema.map(Node::as_text), name: name.table.as_text(),
            }, data, concurrently)
        }
        NodeKind::ReindexSchema => DdlStatement::ReindexSchema(std::str::from_utf8(node.as_text())?),
        NodeKind::ReindexIndex | NodeKind::ReindexTable => {
            let (name, concurrently) = node.reindex_relation().ok_or_else(sql_error::syntax)?;
            DdlStatement::ReindexRelation {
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
            DdlStatement::TruncateTable {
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
                return Err(column_error(binding::ddl::ColumnError::ConflictingAttributes));
            }
            let mut entries = entries.peekable();
            let has_changes = ty.is_some() || entries.peek().is_some();
            let changes = binding::ddl::sequence_changes(entries).map_err(column_error)?;
            if node.kind() == NodeKind::AlterSequence {
                DdlStatement::AlterSequence { target, ty, if_exists: optional, changes: has_changes.then_some(changes), owner }
            } else {
                DdlStatement::CreateSequence {
                    target, if_not_exists: optional, unlogged, owner: owner.flatten(), ty, changes,
                }
            }
        }
        NodeKind::DropType | NodeKind::DropDomain => {
            let (names, if_exists) = node.drop_targets().ok_or_else(sql_error::syntax)?;
            DdlStatement::DropType {
                targets: target_names(names),
                domain: node.kind() == NodeKind::DropDomain,
                behavior: drop_behavior(node),
                if_exists,
            }
        }
        NodeKind::DropView | NodeKind::DropMaterializedView | NodeKind::DropTable | NodeKind::DropNamedIndex | NodeKind::DropSequence => {
            let (kind, relations, if_exists) = if matches!(node.kind(), NodeKind::DropNamedIndex | NodeKind::DropSequence) {
                let (names, optional) = node.drop_targets().ok_or_else(sql_error::unsupported)?;
                let kind = if node.kind() == NodeKind::DropSequence { DropKind::Sequence } else { DropKind::Index };
                (kind, names, optional)
            } else {
                let Some(TableMutationSyntax::Drop {
                    relations,
                    view,
                    temporary: false,
                    if_exists,
                }) = node.table_mutation()
                else {
                    return Err(sql_error::unsupported());
                };
                (
                    if node.kind() == NodeKind::DropMaterializedView {
                        DropKind::MaterializedView
                    } else if view {
                        DropKind::View
                    } else if node.drop_foreign_table() {
                        DropKind::ForeignTable
                    } else {
                        DropKind::Table
                    },
                    relations,
                    if_exists,
                )
            };
            let relations = target_names(relations);
            DdlStatement::DropRelations {
                concurrently: node.drop_index_concurrently(),
                kind,
                behavior: drop_behavior(node),
                relations,
                if_exists,
            }
        }
        NodeKind::CreateForeignDataWrapper | NodeKind::CreateServer => DdlStatement::CreateForeignObject {
            name: std::str::from_utf8(node.as_text())?,
            wrapper: node.server_wrapper().map(std::str::from_utf8).transpose()?,
        },
        NodeKind::DropForeignDataWrapper | NodeKind::DropServer => DdlStatement::DropForeignObject {
            kind: if node.kind() == NodeKind::DropServer { catalog::ForeignObject::Server } else { catalog::ForeignObject::Wrapper },
            name: std::str::from_utf8(node.as_text())?,
            if_exists: node.drop_foreign_if_exists(),
            behavior: drop_behavior(node),
        },
        NodeKind::CreateExtension | NodeKind::DropExtension => {
            let (optional, schema) = node.extension_options().ok_or_else(sql_error::syntax)?;
            let name = std::str::from_utf8(node.as_text())?;
            if node.kind() == NodeKind::CreateExtension {
                DdlStatement::CreateExtension {
                    name, schema: schema.map(std::str::from_utf8).transpose()?, if_absent: optional,
                }
            } else {
                DdlStatement::DropExtension { name, if_exists: optional, behavior: drop_behavior(node) }
            }
        }
        NodeKind::CreateIndex => DdlStatement::CreateIndex(
            binding::ddl::create_index(node).ok_or_else(sql_error::unsupported)?,
        ),
        NodeKind::DropIndex => {
            let syntax = node.drop_index().ok_or_else(sql_error::unsupported)?;
            DdlStatement::DropIndex {
                table: TableReference {
                    schema: syntax.table.schema.map(Node::as_text),
                    name: syntax.table.table.as_text(),
                },
                name: syntax.index.as_text(),
            }
        }
        NodeKind::CreateSchema | NodeKind::RenameSchema | NodeKind::PgSchemaOwner | NodeKind::PgRenameRole => {
            let (name, dest, optional) = node.schema_change().ok_or_else(sql_error::unsupported)?;
            let name = std::str::from_utf8(name).map_err(|_| sql_error::syntax())?;
            match node.kind() {
                NodeKind::CreateSchema => DdlStatement::CreateSchema {
                    name,
                    owner: dest.map(std::str::from_utf8).transpose()?,
                    if_absent: optional,
                    elements: node.schema_elements(),
                    source,
                },
                NodeKind::PgSchemaOwner => DdlStatement::SchemaOwner {
                    name, owner: std::str::from_utf8(dest.ok_or_else(sql_error::syntax)?)?,
                },
                NodeKind::PgRenameRole => DdlStatement::RenameRole {
                    name, dest: std::str::from_utf8(dest.ok_or_else(sql_error::syntax)?)?,
                },
                _ => DdlStatement::RenameSchema {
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
            DdlStatement::DropSchema {
                names,
                if_exists,
                behavior: drop_behavior(node),
            }
        }
        NodeKind::PgDatabaseRename => {
            let (name, dest) = node.database_rename().ok_or_else(sql_error::syntax)?;
            DdlStatement::RenameDatabase(name, dest)
        }
        NodeKind::PgDatabaseLimit => {
            let (name, limit) = node.database_limit().ok_or_else(sql_error::syntax)?;
            if limit < -1 {
                return Err(sql_error::Diagnostic::error(sql_error::SqlState::INVALID_PARAMETER_VALUE,
                    "invalid connection limit").into());
            }
            DdlStatement::DatabaseLimit(name, limit)
        }
        NodeKind::PgDatabaseOwner => {
            let (name, owner) = node.database_owner().ok_or_else(sql_error::syntax)?;
            DdlStatement::DatabaseOwner(name, owner)
        }
        NodeKind::CreateTablespace => DdlStatement::CreateTablespace {
            name: std::str::from_utf8(node.as_text())?,
            location: std::str::from_utf8(node.tablespace_location().ok_or_else(sql_error::syntax)?)?,
        },
        NodeKind::DropTablespace => DdlStatement::DropTablespace {
            name: std::str::from_utf8(node.as_text())?,
            if_exists: node.drop_tablespace_if_exists(),
        },
        NodeKind::CreateDatabase => {
            let Some(definition @ DatabaseDefinitionSyntax::Create {
                name,
                if_not_exists,
                ..
            }) = node.database_definition()
            else {
                return Err(sql_error::unsupported());
            };
            // All databases in this catalog use UTF-8 with C collation.
            // Validate explicit declarations before the catalog edit.
            binding::ddl::default_text_collation(definition.options())
                .map_err(|_| sql_error::unsupported())?;
            DdlStatement::CreateDatabase {
                name: std::str::from_utf8(name).map_err(|_| sql_error::syntax())?,
                if_not_exists,
            }
        }
        NodeKind::DropDatabase => {
            let syntax = node.drop_database().ok_or_else(sql_error::unsupported)?;
            DdlStatement::DropDatabase {
                force: syntax.force,
                name: std::str::from_utf8(syntax.name).map_err(|_| sql_error::syntax())?,
                if_exists: syntax.if_exists,
            }
        }
        _ => return Ok(None),
    };
    Ok(Some(ddl))
}

pub(crate) fn compile_assignment(
    expression: &query::Expr,
    input: &[u64],
    column: &catalog_types::column_history::ColumnDefinition,
) -> error::Result<std::sync::Arc<scalar::PhysicalExpr>> {
    let target = row_store::RowCodec::column_type(column)?.sql_type;
    codegen::row_assignment(expression, input, target).map_err(|_| sql_error::unsupported())
}

pub(crate) fn column_collation(attributes: &[Node]) -> error::Result<Option<&Node>> {
    let mut clauses = attributes.iter().filter(|attr| attr.kind() == NodeKind::Collation);
    let first = clauses.next();
    if let Some(duplicate) = clauses.next() {
        return Err(sql_error::Diagnostic::error(
            sql_error::SqlState::SYNTAX_ERROR,
            "multiple COLLATE clauses not allowed",
        ).at_offset(duplicate.span().start).into());
    }
    Ok(first)
}

pub(crate) fn resolve_column_declaration(
    resolver: catalog::Resolver<'_, '_>,
    target: &Node,
    attributes: &[Node],
    def: &mut catalog_types::column_history::ColumnDefinition,
) -> error::Result<()> {
    resolve_column_type(resolver, target, def)?;
    for attr in attributes.iter().filter(|attr| attr.kind() == parser::NodeKind::PgStorage) {
        def.storage_strategy = column_storage(def, attr.as_text())?;
    }
    let mut compression = attributes.iter().filter(|attr| attr.kind() == parser::NodeKind::PgCompression);
    if let Some(attr) = compression.next() {
        if let Some(duplicate) = compression.next() {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::SYNTAX_ERROR,
                r#"syntax error at or near "compression""#).at_offset(duplicate.span().start).into());
        }
        def.compression = column_compression(def, attr.as_text())?;
    }
    let Some(clause) = column_collation(attributes)? else {
        return Ok(());
    };
    let ty = def.sql_type.as_mut().ok_or_else(sql_error::unsupported)?;
    resolve_collation(resolver, clause, ty)
}

pub(crate) fn column_compression(
    def: &catalog_types::column_history::ColumnDefinition,
    method: &[u8],
) -> error::Result<Option<catalog_types::column_history::CompressionMethod>> {
    use catalog_types::column_history::CompressionMethod;
    use sql_error::{Diagnostic, SqlState};
    let method = std::str::from_utf8(method)?;
    if let Some(ty) = def.sql_type.as_ref().and_then(|t| t.builtin()) {
        if ty.storage() == "p" {
            return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                format!("column data type {} does not support compression", ty.display_name())).into());
        }
    }
    let value = match method {
        "default" => None,
        "pglz" => Some(CompressionMethod::Pglz),
        "lz4" => return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
            "compression method lz4 not supported").into()),
        _ => return Err(Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE,
            format!(r#"invalid compression method "{method}""#)).into()),
    };
    Ok(value)
}

pub(crate) fn column_storage(
    def: &catalog_types::column_history::ColumnDefinition,
    strategy: &[u8],
) -> error::Result<Option<catalog_types::column_history::StorageStrategy>> {
    use catalog_types::column_history::StorageStrategy;
    use sql_error::{Diagnostic, SqlState};
    let strategy = std::str::from_utf8(strategy)?;
    let value = match strategy.to_ascii_lowercase().as_str() {
        "default" => None,
        "plain" => Some(StorageStrategy::Plain),
        "external" => Some(StorageStrategy::External),
        "extended" => Some(StorageStrategy::Extended),
        "main" => Some(StorageStrategy::Main),
        _ => return Err(Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE,
            format!(r#"invalid storage type "{strategy}""#)).into()),
    };
    if let Some(ty) = def.sql_type.as_ref().and_then(|t| t.builtin()) {
        if ty.storage() == "p" && value.is_some_and(|v| v != StorageStrategy::Plain) {
            return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                format!("column data type {} can only have storage PLAIN", ty.display_name())).into());
        }
    }
    Ok(value)
}

pub(crate) fn resolve_collation(
    resolver: catalog::Resolver<'_, '_>,
    clause: &Node,
    ty: &mut sql_types::SqlType,
) -> error::Result<()> {
    if ty.collation_oid() == catalog::Oid::INVALID {
        let name = ty.builtin().map_or("this type", |t| t.display_name());
        return Err(sql_error::Diagnostic::error(
            sql_error::SqlState::DATATYPE_MISMATCH,
            format!("collations are not supported by type {name}"),
        ).at_offset(clause.span().start).into());
    }
    let label = std::str::from_utf8(clause.as_text()).map_err(|_| sql_error::syntax())?;
    let (schema, name) = label.split_once('.').map_or((None, label), |(ns, n)| (Some(ns), n));
    let oid = resolver.collation_oid(schema, name)?.ok_or_else(|| {
        sql_error::Diagnostic::error(
            sql_error::SqlState::UNDEFINED_OBJECT,
            format!(r#"collation "{label}" for encoding "UTF8" does not exist"#),
        ).at_offset(clause.span().start)
    })?;
    *ty = ty.with_collation_oid(oid).ok_or_else(sql_error::unsupported)?;
    Ok(())
}

pub(crate) fn storage_type(
    ty: sql_types::SqlType,
) -> error::Result<(catalog_types::column_history::ColumnKind, u32)> {
    catalog_types::column_history::ColumnKind::from_type(&ty).ok_or_else(sql_error::unsupported)
}

pub(crate) fn declared_type_oid(
    resolver: catalog::Resolver<'_, '_>,
    target: &Node,
) -> error::Result<Option<catalog::Oid>> {
    let mut base = target;
    while let Some(parser::CollectionChildren::Array(element)) = base.collection_children() {
        base = element;
    }
    let Some((schema, name)) = parser::expression::declared_type_name(base) else {
        if target.collection_children().is_some() {
            return Err(sql_error::unsupported());
        }
        return Ok(None);
    };
    let oid = resolver
        .type_oid(schema, name)?
        .ok_or_else(|| sql_error::Diagnostic::error(
            sql_error::SqlState::UNDEFINED_OBJECT,
            format!("type \"{name}\" does not exist"),
        ).at_offset(target.span().start))?;
    let oid = if target.collection_children().is_some() {
        resolver.array_type_oid(oid)?.ok_or_else(sql_error::unsupported)?
    } else {
        oid
    };
    Ok(Some(oid))
}

pub(crate) fn sequence_width(
    resolver: catalog::Resolver<'_, '_>, ty: &Node,
) -> error::Result<sql_types::IntegerWidth> {
    use sql_types::{IntegerWidth, postgres::Oid};
    match declared_type_oid(resolver, ty)? {
        Some(Oid::INT2) => Ok(IntegerWidth::I16),
        Some(Oid::INT4) => Ok(IntegerWidth::I32),
        Some(Oid::INT8) => Ok(IntegerWidth::I64),
        _ => Err(sql_error::Diagnostic::error(sql_error::SqlState::INVALID_PARAMETER_VALUE,
            "sequence type must be smallint, integer, or bigint").into()),
    }
}

// Object identity lookup reports a missing type without the declaration's source position.
pub(crate) fn identity_type(resolver: catalog::Resolver<'_, '_>, node: &parser::Node) -> error::Result<sql_types::SqlType> {
    resolve_signature_type(resolver, node, true).map_err(|err| match err.downcast::<sql_error::LocatedDiagnostic>() {
        Ok(located) if located.diagnostic.state == sql_error::SqlState::UNDEFINED_OBJECT => located.diagnostic.into(),
        Ok(located) => located.into(),
        Err(err) => err,
    })
}

pub(crate) fn signature_type(resolver: catalog::Resolver<'_, '_>, node: &parser::Node) -> error::Result<sql_types::SqlType> {
    resolve_signature_type(resolver, node, false)
}

fn resolve_signature_type(
    resolver: catalog::Resolver<'_, '_>, node: &parser::Node, aggregate_identity: bool,
) -> error::Result<sql_types::SqlType> {
    if node.kind() == parser::NodeKind::Missing { return Err(sql_error::syntax()); }
    let declared = declared_type_oid(resolver, node)?;
    if aggregate_identity && declared == Some(catalog::Oid::ANY) {
        return Ok(catalog::Oid::ANY.sql_type());
    }
    if let Some(oid @ (catalog::Oid::ANYELEMENT | catalog::Oid::ANYARRAY | catalog::Oid::ANYENUM | catalog::Oid::ANYCOMPATIBLE | catalog::Oid::ANYCOMPATIBLEARRAY)) = declared {
        return Ok(oid.sql_type());
    }
    let mut column = binding::ddl::bind_column_type(1, b"arg", node, true, true)
        .map_err(crate::ddl::column_error)?;
    crate::ddl::resolve_column_type(resolver, node, &mut column)?;
    let ty = column.sql_type.ok_or_else(sql_error::unsupported)?;
    if ty.is_domain() || ty.is_named_enum() { return Ok(ty); }
    if let Some(t) = ty.builtin() {
        if ty.is_domain() && resolver.type_definition(ty.oid())?.is_some_and(|row| row.is_base_definition()) { return Ok(ty); }
        if t.pseudo() || t != ty.oid() { return Err(sql_error::unsupported()); }
        return Ok(t.sql_type());
    }
    if ty.enum_members().is_none() && !ty.is_domain() && ty.record_element().is_none()
        && ty.enum_element().is_none() {
        resolver.composite_fields(ty.oid())?;
    }
    Ok(ty)
}

pub(crate) fn resolve_column_type(
    resolver: catalog::Resolver<'_, '_>,
    target: &Node,
    def: &mut catalog_types::column_history::ColumnDefinition,
) -> error::Result<()> {
    let Some(oid) = declared_type_oid(resolver, target)? else { return Ok(()) };
    if def.storage.virtual_only {
        resolver.check_virtual_type(oid, &def.name)?;
    }
    use catalog_types::column_history::ColumnKind;
    if let Some(ty) = sql_types::postgres::Oid::as_builtin(oid) {
        if !ty.pseudo() && !ty.supports_value() { return Err(sql_error::unsupported()); }
        if ty.pseudo() {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::INVALID_TABLE_DEFINITION,
                format!(
                    "column \"{}\" has pseudo-type {}",
                    String::from_utf8_lossy(&def.name),
                    ty.name()
                ),
            )
            .into());
        }
        if ty == sql_types::Oid::TIMESTAMPTZ && def.data_type == ColumnKind::PgTimestamp {
            def.change_type(ColumnKind::PgTimestampTz, def.size);
        } else if matches!(ty, sql_types::Oid::TEXT | sql_types::Oid::BYTEA) {
            let (kind, width) = storage_type(ty.sql_type())?;
            def.change_type(kind, width);
        } else if def.data_type == ColumnKind::Composite {
            let (kind, width) = ColumnKind::catalog_scalar(ty).ok_or_else(sql_error::unsupported)?;
            def.change_type(kind, width);
            if matches!(ty, sql_types::Oid::VARCHAR_ARRAY | sql_types::Oid::BPCHAR_ARRAY | sql_types::Oid::NUMERIC_ARRAY) {
                let mut element = target;
                while let Some(parser::CollectionChildren::Array(child)) = element.collection_children() {
                    element = child;
                }
                let syntax = parser::expression::type_syntax(element);
                if ty == sql_types::Oid::NUMERIC_ARRAY {
                    if syntax.has_precision {
                        let precision = u16::try_from(syntax.precision).map_err(|_| sql_error::unsupported())?;
                        let scale = if syntax.has_scale { syntax.scale as i64 } else { 0 };
                        let scale = i16::try_from(scale).map_err(|_| sql_error::unsupported())?;
                        let element = sql_types::SqlType::numeric(precision, scale).ok_or_else(sql_error::unsupported)?;
                        def.sql_type = Some(sql_types::SqlType::from_catalog(
                            ty, element.typmod(), ty.default_collation(),
                        ).ok_or_else(sql_error::unsupported)?);
                    }
                    return Ok(());
                }
                let length = match syntax.argument_count {
                    0 if ty == sql_types::Oid::BPCHAR_ARRAY && parser::expression::explicit_type_name(element).is_none() => Some(1),
                    0 => None,
                    1 => Some(u32::try_from(syntax.length).map_err(|_| sql_error::unsupported())?),
                    _ => return Err(sql_error::unsupported()),
                };
                if let Some(length) = length {
                    def.sql_type = Some(ty.declared(length).ok_or_else(sql_error::unsupported)?);
                }
            }
        }
    } else if let Some(domain) = resolver.domain_type(oid)? {
        let (kind, size) = storage_type(domain.clone())?;
        def.change_type(kind, size);
        def.sql_type = Some(domain);
    } else {
        let row = resolver.type_definition(oid)?.ok_or(catalog::Error::InvalidCatalog)?;
        if let Some(ty) = resolver.range_type(oid)? {
            let (kind, size) = storage_type(ty.clone())?;
            def.change_type(kind, size);
            def.sql_type = Some(ty);
            return Ok(());
        }
        if matches!(row.typtype.as_str(), "r" | "m") {
            return Err(sql_error::unsupported());
        }
        if row.typtype == "e" {
            def.change_type(ColumnKind::NamedEnum, 4);
        } else {
            let ty = resolver.resolve_type(oid, -1, catalog::Oid::INVALID)?;
            if !ty.is_composite() && ty.record_element().is_none() {
                return Err(sql_error::unsupported());
            }
            def.change_type(ColumnKind::Composite, u16::MAX.into());
            def.sql_type = Some(ty);
            return Ok(());
        }
        def.sql_type = Some(resolver.resolve_type(oid, -1, catalog::Oid::INVALID)?);
    }
    Ok(())
}

pub(crate) fn check_column_name(name: &[u8]) -> error::Result<()> {
    if catalog::is_system_column(name) {
        return Err(sql_error::Diagnostic::error(
            sql_error::SqlState::DUPLICATE_COLUMN,
            format!(
                "column name \"{}\" conflicts with a system column name",
                String::from_utf8_lossy(name)
            ),
        )
        .into());
    }
    Ok(())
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

pub(crate) fn column_error(error: binding::ddl::ColumnError) -> error::Error {
    use binding::ddl::ColumnError;
    use catalog_types::integer_defaults::DecodeError;
    match error {
        ColumnError::IdentityType => sql_error::Diagnostic::error(
            sql_error::SqlState::INVALID_PARAMETER_VALUE,
            "identity column type must be smallint, integer, or bigint",
        ).into(),
        ColumnError::IdentityOptions(e) => sql_error::Diagnostic::error(
            sql_error::SqlState::INVALID_PARAMETER_VALUE,
            e.to_string(),
        ).into(),
        ColumnError::Unsupported => sql_error::unsupported(),
        ColumnError::UnknownColumn => crate::diagnostic::unknown_column(),
        ColumnError::DuplicateColumn(name) => sql_error::Diagnostic::error(
            sql_error::SqlState::DUPLICATE_COLUMN,
            format!(r#"column "{}" specified more than once"#, String::from_utf8_lossy(&name)),
        ).into(),
        ColumnError::MultiplePrimaryKeys => crate::diagnostic::invalid_definition(),
        ColumnError::ConflictingAttributes => sql_error::syntax(),
        ColumnError::NotNullNames(first, second) => sql_error::Diagnostic::error(
            sql_error::SqlState::SYNTAX_ERROR,
            format!(r#"conflicting not-null constraint names "{first}" and "{second}""#),
        ).into(),
        ColumnError::NotNullInheritance { column, inline } => {
            let what = if inline { "declarations for not-null constraints" } else { "declaration for not-null constraint" };
            sql_error::Diagnostic::error(sql_error::SqlState::SYNTAX_ERROR,
                format!(r#"conflicting NO INHERIT {what} on column "{}""#, String::from_utf8_lossy(&column))).into()
        }
        ColumnError::InvalidBoolean => scalar::Error::InvalidText.into(),
        ColumnError::TypeMismatch => sql_error::Diagnostic::error(
            sql_error::SqlState::DATATYPE_MISMATCH,
            "default expression has incompatible type",
        )
        .into(),
        ColumnError::IntegerDefault(DecodeError::Invalid) => {
            scalar::Error::InvalidIntegerText.into()
        }
        ColumnError::IntegerDefault(DecodeError::OutOfRange) => {
            scalar::Error::IntegerDomainOutOfRange.into()
        }
    }
}
