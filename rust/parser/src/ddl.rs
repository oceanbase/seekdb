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

pub use sql_types::postgres::routines::RoutineTarget;
use crate::{
    ast::{ViewCheck, ViewDefinition},
    node::Node,
};

pub(crate) struct View {
    pub recursive: bool,
    pub temporary: bool,
    pub options: Option<Node>,
    pub relation: Node,
    pub definer: Option<Node>,
    pub columns: Vec<Node>,
    pub query: Node,
    pub replace: bool,
    pub alter: bool,
    pub check: u64,
}

impl View {
    pub fn into_node(self) -> Node {
        let mut children = vec![self.relation, self.query];
        if self.recursive { children.push(Node::new(Kind::RecursiveView, vec![])); }
        if self.temporary { children.push(Node::new(Kind::Temporary, vec![])); }
        children.extend(self.options);
        children.extend(self.definer);
        if !self.columns.is_empty() {
            children.push(Node::new(Kind::ColumnList, self.columns));
        }
        if self.replace {
            children.push(Node::new(Kind::Replace, vec![]));
        }
        children.push(Node::new(Kind::ViewCheckOption,
            vec![Node::new(Kind::HiddenInt, vec![]).value(self.check)]));
        Node::new(Kind::CreateView, children).value(u64::from(self.alter))
    }
}

pub(crate) fn view_definition(node: &Node) -> ViewDefinition<'_> {
    ViewDefinition {
        recursive: child(node, Kind::RecursiveView).is_some(),
        temporary: child(node, Kind::Temporary).is_some(),
        options: list(node, Kind::PgRelationOptions),
        relation: child(node, Kind::Relation).unwrap(),
        definer: list(node, Kind::Definer),
        columns: list(node, Kind::ColumnList),
        query: child(node, Kind::Select).unwrap(),
        replace: child(node, Kind::Replace).is_some(),
        alter: node.value != 0,
        check: match child(node, Kind::ViewCheckOption).unwrap().children[0].value {
            0 => ViewCheck::None,
            1 => ViewCheck::Local,
            2 => ViewCheck::Cascaded,
            _ => unreachable!(),
        },
    }
}

impl Node {
    pub fn view_definition(&self) -> Option<ViewDefinition<'_>> {
        (self.kind == Kind::CreateView).then(|| view_definition(self))
    }
}

use crate::ast::{
    AnalyzeAction, AnalyzeDefinition, ColumnDefinition, ColumnGeneration, ColumnPosition,
    JsonStorageDefinition,
    PartitionKind, TableDefinition,
    TableOrganization, TableRowFormat, TableSelectMode,
};
use crate::{
    node::Kind,
    query::{child, list},
};

pub(crate) enum OutlineBody {
    Statement { statement: Node, target: Option<Node> },
    SqlId { value: Node, hint: Node },
}

pub(crate) struct Outline {
    pub kind: Kind,
    pub relation: Node,
    pub body: Option<OutlineBody>,
    pub format: bool,
    pub replace: bool,
}

impl Outline {
    pub fn into_node(self) -> Node {
        let mut children = vec![self.relation];
        match self.body {
            Some(OutlineBody::Statement { statement, target }) => {
                children.push(statement);
                if let Some(target) = target {
                    children.push(Node::new(Kind::OutlineTarget, vec![target]));
                }
            }
            Some(OutlineBody::SqlId { value, hint }) => children.extend([value, hint]),
            None => {}
        }
        Node::new(self.kind, children)
            .value(u64::from(self.format) | (u64::from(self.replace) << 1))
    }
}

pub(crate) fn outline_definition(node: &Node) -> crate::ast::OutlineDefinition<'_> {
    use crate::ast::{OutlineDefinition, OutlineSource};
    let source = if node.kind == Kind::DropOutline {
        OutlineSource::None
    } else if node.children[1].kind == Kind::String {
        OutlineSource::SqlId
    } else {
        OutlineSource::Statement
    };
    OutlineDefinition {
        relation: &node.children[0],
        format: node.value & 1 != 0,
        replace: node.value & 2 != 0,
        source,
        has_target: child(node, Kind::OutlineTarget).is_some(),
        valid_hint: source == OutlineSource::SqlId && !node.children[2].children.is_empty(),
    }
}

pub(crate) fn outline_statement(node: &Node) -> &Node {
    &node.children[1]
}
pub(crate) fn outline_target(node: &Node) -> &Node {
    &child(node, Kind::OutlineTarget).unwrap().children[0]
}
pub(crate) fn outline_sql_id(node: &Node) -> &[u8] {
    node.children[1].text.as_bytes()
}
pub(crate) fn outline_hint(node: &Node) -> &Node {
    &node.children[2]
}

pub enum OutlineSyntaxSource<'a> {
    Query { statement: &'a Node, target: Option<&'a Node> },
    SqlId { id: &'a [u8], hint: &'a Node, valid: bool },
}

pub enum OutlineMutation<'a> {
    Create { replace: bool, source: OutlineSyntaxSource<'a> },
    Alter { source: OutlineSyntaxSource<'a> },
    Drop,
}

pub struct OutlineSyntax<'a> {
    pub name: TableNameSyntax<'a>,
    pub format: bool,
    pub mutation: OutlineMutation<'a>,
}

impl Node {
    pub fn outline_command(&self) -> Option<OutlineSyntax<'_>> {
        if !matches!(self.kind, Kind::CreateOutline | Kind::AlterOutline | Kind::DropOutline) {
            return None;
        }
        let definition = outline_definition(self);
        let query = || OutlineSyntaxSource::Query {
            statement: outline_statement(self),
            target: definition.has_target.then(|| outline_target(self)),
        };
        let mutation = match self.kind {
            Kind::CreateOutline => OutlineMutation::Create {
                replace: definition.replace,
                source: if definition.source == crate::ast::OutlineSource::SqlId {
                    OutlineSyntaxSource::SqlId {
                        id: outline_sql_id(self),
                        hint: outline_hint(self),
                        valid: definition.valid_hint,
                    }
                } else {
                    query()
                },
            },
            Kind::AlterOutline => OutlineMutation::Alter { source: query() },
            Kind::DropOutline => OutlineMutation::Drop,
            _ => unreachable!(),
        };
        Some(OutlineSyntax {
            name: TableNameSyntax::from_relation(definition.relation),
            format: definition.format,
            mutation,
        })
    }
}

pub(crate) struct CreateTable {
    pub inherits: Option<Node>,
    pub storage: Option<Node>,
    pub relation: Node,
    pub elements: Vec<Node>,
    pub options: Vec<Node>,
    pub partition: Option<Node>,
    pub query: Option<TableQuery>,
    pub temporary: bool,
    pub if_not_exists: bool,
}

pub(crate) struct TableQuery {
    pub data: bool,
    pub aliases: Vec<Node>,
    pub query: Node,
    pub modifier: Option<Kind>,
    pub hints: Vec<Node>,
}

impl CreateTable {
    pub fn into_node(self) -> Node {
        let mut children = vec![self.relation];
        children.extend(self.inherits);
        if !self.elements.is_empty() {
            children.push(Node::new(Kind::TableElements, self.elements));
        }
        if !self.options.is_empty() {
            children.push(Node::new(Kind::TableOptions, self.options));
        }
        children.extend(self.partition);
        children.extend(self.storage);
        if let Some(query) = self.query {
            children.push(query.query);
            if !query.data {
                children.push(Node::new(Kind::NoData, vec![]));
            }
            if !query.aliases.is_empty() {
                children.push(Node::new(Kind::ColumnList, query.aliases));
            }
            if !query.hints.is_empty() {
                children.push(Node::new(Kind::Hints, query.hints));
            }
            if let Some(modifier) = query.modifier {
                children.push(Node::new(modifier, vec![]));
            }
        }
        if self.temporary {
            children.push(Node::new(Kind::Temporary, vec![]));
        }
        if self.if_not_exists {
            children.push(Node::new(Kind::IfNotExists, vec![]));
        }
        Node::new(Kind::CreateTable, children)
    }
}

impl Node {
    pub fn key_timing(&self) -> ConstraintTiming {
        ConstraintProperties::parse(&self.children, false).timing.unwrap_or_default()
    }

    pub fn key_property_error(&self) -> Option<(usize, &'static str)> {
        let properties = ConstraintProperties::parse(&self.children, false);
        properties.conflict.or_else(|| self.children.iter().find_map(|node| {
            let message = match node.kind {
                Kind::Enforced => "misplaced ENFORCED clause",
                Kind::NotEnforced => "misplaced NOT ENFORCED clause",
                _ => return None,
            };
            Some((node.span().start, message))
        }))
    }

    pub fn exclusion(&self) -> Option<(IndexMethod, Option<&[u8]>, Vec<IndexColumnSyntax<'_>>, &[Node], Option<&Node>)> {
        (self.kind == Kind::PgExclusion).then(|| (
            if self.value == 1 { IndexMethod::Gist } else { IndexMethod::Default },
            (self.children[0].kind != Kind::Missing).then(|| self.children[0].as_text()),
            index_key_parts(list(self, Kind::IndexColumns)).collect(),
            list(self, Kind::IndexInclude),
            (self.children[1].kind != Kind::Missing).then_some(&self.children[1]),
        ))
    }

    pub fn cluster_table(&self) -> Option<(TableNameSyntax<'_>, Option<&[u8]>)> {
        (self.kind == Kind::ClusterTable).then(|| (
            TableNameSyntax::from_relation(&self.children[0]), self.children.get(1).map(Node::as_text)
        ))
    }

    pub fn replica_identity(&self) -> Option<(&[u8], Option<&[u8]>)> {
        (self.kind == Kind::PgReplicaIdentity).then(|| (self.as_text(), self.children.first().map(Node::as_text)))
    }

    pub fn reindex_relation(&self) -> Option<(TableNameSyntax<'_>, bool)> {
        matches!(self.kind, Kind::ReindexIndex | Kind::ReindexTable)
            .then(|| (TableNameSyntax::from_relation(&self.children[0]), self.value != 0))
    }

    pub fn attach_index(&self) -> Option<(&[Node], bool)> {
        (self.kind == Kind::AttachIndex).then_some((&self.children, self.value != 0))
    }

    pub fn materialized_view(&self) -> Option<(TableNameSyntax<'_>, &Node, &[Node], bool, bool)> {
        (self.kind == Kind::CreateMaterializedView).then(|| (
            TableNameSyntax::from_relation(&self.children[0]), &self.children[1], &self.children[2..],
            self.value & 1 != 0, self.value & 2 != 0,
        ))
    }

    pub fn refresh_materialized_view(&self) -> Option<(TableNameSyntax<'_>, bool, bool)> {
        (self.kind == Kind::RefreshMaterializedView).then(|| (
            TableNameSyntax::from_relation(&self.children[0]), self.value & 1 != 0, self.value & 2 != 0,
        ))
    }

    pub fn reindex_table(&self) -> Option<TableNameSyntax<'_>> {
        (self.kind == Kind::ReindexTable).then(|| TableNameSyntax::from_relation(&self.children[0]))
    }

    pub fn reindex_index(&self) -> Option<(TableNameSyntax<'_>, bool)> {
        (self.kind == Kind::ReindexIndex).then(|| (TableNameSyntax::from_relation(&self.children[0]), self.value != 0))
    }

    pub fn prepared_types(&self) -> Option<&[Node]> {
        let (body, types) = self.children.split_last()?;
        (self.kind == Kind::Prepare && matches!(body.kind,
            Kind::Select | Kind::CreateTable | Kind::Insert | Kind::Update | Kind::Delete | Kind::Merge)).then_some(types)
    }

    pub fn explained_execution(&self) -> Option<(&Node, crate::query::PgExplainOptions)> {
        let [format, query] = self.children.as_slice() else { return None };
        if self.kind != Kind::Explain || query.kind != Kind::Execute {
            return None;
        }
        Some((query, format.pg_explain_options()?))
    }

    pub fn execution_arguments(&self) -> Option<&[Node]> {
        (self.kind == Kind::Execute && (self.value == 1 || self.children.is_empty()))
            .then_some(&self.children)
    }

    pub fn alter_column_compression(&self) -> Option<(&[u8], &[u8])> {
        (self.kind == Kind::PgCompression && self.children.len() == 1).then(|| (self.as_text(), self.children[0].as_text()))
    }

    pub fn alter_column_storage(&self) -> Option<(&[u8], &[u8])> {
        (self.kind == Kind::PgStorage && self.children.len() == 1).then(|| (self.as_text(), self.children[0].as_text()))
    }

    pub fn alter_statistics(&self) -> Option<(&Node, Option<i64>, i64, bool)> {
        if self.kind != Kind::PgStatistics {
            return None;
        }
        let field = &self.children[0];
        let number = (field.kind == Kind::HiddenInt).then_some(field.value as i64);
        Some((field, number, self.children[1].value as i64, self.value != 0))
    }

    pub fn attribute_options(&self) -> Option<(&[u8], bool, &[Node])> {
        (self.kind == Kind::PgAttributeOptions).then_some((self.as_text(), self.value != 0, &self.children))
    }

    pub fn alter_storage_options(&self) -> Option<(bool, &[Node])> {
        (self.kind == Kind::PgRelationOptions).then_some((self.value != 0, &self.children))
    }

    pub fn copy_arguments(&self) -> &[Node] {
        if self.kind == Kind::PgCopyOption { &self.children } else { &[] }
    }

    pub fn pg_copy_query(&self) -> Option<CopyQuerySyntax<'_>> {
        (self.kind == Kind::PgCopyQuery).then(|| CopyQuerySyntax {
            query: &self.children[0],
            options: &self.children[2].children,
            path: (self.children[1].kind != Kind::Missing).then(|| self.children[1].as_text()),
        })
    }

    pub fn pg_copy(&self) -> Option<CopySyntax<'_>> {
        let direction = match self.kind {
            Kind::PgCopyFrom if self.children[1].kind == Kind::Missing => CopyDirection::FromStdin,
            Kind::PgCopyFrom => CopyDirection::FromFile(self.children[1].as_text()),
            Kind::PgCopyTo if self.children[1].kind == Kind::Missing => CopyDirection::ToStdout,
            Kind::PgCopyTo => CopyDirection::ToFile(self.children[1].as_text()),
            _ => return None,
        };
        Some(CopySyntax {
            table: TableNameSyntax::from_relation(&self.children[0]),
            columns: &self.children[4..],
            options: &self.children[3].children,
            filter: self.children[2].children.first(),
            where_offset: self.children[2].start,
            direction,
        })
    }

    pub fn storage_parameter(&self) -> Option<(&[u8], Option<&[u8]>)> {
        (self.kind == Kind::PgRelationOption).then(|| (self.as_text(), self.children.first().map(Node::as_text)))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OnCommit {
    Default,
    Drop,
    DeleteRows,
    PreserveRows,
}

impl Node {
    pub fn on_commit(&self) -> OnCommit {
        match (self.value >> 1) & 3 {
            1 => OnCommit::Drop,
            2 => OnCommit::DeleteRows,
            3 => OnCommit::PreserveRows,
            _ => OnCommit::Default,
        }
    }
}

pub struct CreateTableSyntax<'a> {
    pub on_commit: OnCommit,
    pub inherits: &'a [Node],
    pub storage: &'a [Node],
    pub unlogged: bool,
    pub name: TableNameSyntax<'a>,
    pub elements: &'a [Node],
    pub options: &'a [Node],
    pub hints: &'a [Node],
    pub partition: Option<&'a Node>,
    pub query: Option<CreateTableQuery<'a>>,
    pub temporary: bool,
    pub if_not_exists: bool,
}

pub struct CreateTableQuery<'a> {
    pub data: bool,
    pub aliases: &'a [Node],
    pub statement: &'a Node,
    pub insert_mode: TableSelectMode,
}

impl Node {
    pub fn explained_creation(&self) -> Option<(&Node, crate::query::PgExplainOptions)> {
        let [format, creation] = self.children.as_slice() else { return None };
        if self.kind != Kind::ExplainCreateAs { return None }
        Some((creation, format.pg_explain_options()?))
    }

    pub fn create_table(&self) -> Option<CreateTableSyntax<'_>> {
        if self.kind != Kind::CreateTable {
            return None;
        }
        let definition = table_definition(self);
        Some(CreateTableSyntax {
            inherits: list(self, Kind::Inherits),
            storage: list(self, Kind::PgRelationOptions),
            unlogged: self.value & 1 != 0,
            on_commit: self.on_commit(),
            name: TableNameSyntax::from_relation(definition.relation),
            elements: definition.elements,
            options: definition.options,
            hints: definition.hints,
            partition: definition.has_partition.then(|| table_definition_partition(self)),
            query: (definition.select_mode != TableSelectMode::None).then(|| CreateTableQuery {
                statement: table_definition_query(self),
                data: child(self, Kind::NoData).is_none(),
                aliases: list(self, Kind::ColumnList),
                insert_mode: definition.select_mode,
            }),
            temporary: definition.temporary,
            if_not_exists: definition.if_not_exists,
        })
    }
}

pub(crate) fn table_definition(node: &Node) -> TableDefinition<'_> {
    TableDefinition {
        relation: child(node, Kind::Relation).unwrap(),
        elements: list(node, Kind::TableElements),
        options: list(node, Kind::TableOptions),
        hints: list(node, Kind::Hints),
        temporary: child(node, Kind::Temporary).is_some(),
        if_not_exists: child(node, Kind::IfNotExists).is_some(),
        select_mode: if child(node, Kind::Select).is_none() && child(node, Kind::Execute).is_none() {
            TableSelectMode::None
        } else if child(node, Kind::Ignore).is_some() {
            TableSelectMode::Ignore
        } else if child(node, Kind::Replace).is_some() {
            TableSelectMode::Replace
        } else {
            TableSelectMode::Select
        },
        has_partition: child(node, Kind::PartitionOption).is_some(),
    }
}
pub(crate) fn table_definition_query(node: &Node) -> &Node {
    child(node, Kind::Select).or_else(|| child(node, Kind::Execute)).unwrap()
}
pub(crate) fn table_definition_partition(node: &Node) -> &Node {
    &child(node, Kind::PartitionOption).unwrap().children[0]
}
pub enum StatisticsCommand<'a> {
    Create {
        table: TableNameSyntax<'a>,
        name: Option<TableNameSyntax<'a>>,
        kinds: &'a [Node],
        items: &'a [Node],
        if_absent: bool,
    },
    Drop { names: &'a [Node], if_exists: bool, cascade: bool },
    Comment(TableNameSyntax<'a>, Option<&'a [u8]>),
    Target(TableNameSyntax<'a>, i64),
}

impl Node {
    pub fn statistics_command(&self) -> Option<StatisticsCommand<'_>> {
        let name = |index: usize| TableNameSyntax::from_relation(&self.children[index]);
        Some(match self.kind {
            Kind::PgCreateStatistics => StatisticsCommand::Create {
                table: name(0),
                name: (self.children[1].kind != Kind::Missing).then(|| name(1)),
                kinds: &self.children[2].children,
                items: &self.children[3..],
                if_absent: self.value != 0,
            },
            Kind::PgDropStatistics => StatisticsCommand::Drop {
                names: &self.children, if_exists: self.value & 1 != 0, cascade: self.value & 2 != 0,
            },
            Kind::PgCommentStatistics => StatisticsCommand::Comment(name(0),
                (self.children[1].kind != Kind::Missing).then(|| self.children[1].as_text())),
            Kind::PgAlterStatistics => StatisticsCommand::Target(name(0), self.value as i64),
            _ => return None,
        })
    }
}

pub struct LikeClause<'a> {
    pub source: TableNameSyntax<'a>,
    pub defaults: bool,
    pub constraints: bool,
    pub indexes: bool,
    pub generated: bool,
    pub identity: bool,
    pub comments: bool,
    pub statistics: bool,
    pub storage: bool,
    pub compression: bool,
}

impl Node {
    pub fn like_clause(&self) -> Option<LikeClause<'_>> {
        (self.kind == Kind::TableLikeSource).then(|| LikeClause {
            source: TableNameSyntax::from_relation(&self.children[0]),
            defaults: self.value & 1 != 0,
            constraints: self.value & 2 != 0,
            indexes: self.value & 4 != 0,
            generated: self.value & 8 != 0,
            identity: self.value & 16 != 0,
            comments: self.value & 32 != 0,
            statistics: self.value & 64 != 0,
            storage: self.value & 128 != 0,
            compression: self.value & 256 != 0,
        })
    }
}

pub(crate) struct TableLike {
    pub relation: Node,
    pub source: Node,
    pub temporary: bool,
    pub if_not_exists: bool,
}

impl TableLike {
    pub fn into_node(self) -> Node {
        let mut children = vec![self.relation, Node::new(Kind::TableLikeSource, vec![self.source])];
        if self.temporary {
            children.push(Node::new(Kind::Temporary, vec![]));
        }
        if self.if_not_exists {
            children.push(Node::new(Kind::IfNotExists, vec![]));
        }
        Node::new(Kind::CreateTableLike, children)
    }
}

pub(crate) fn table_like_relation(node: &Node) -> &Node {
    child(node, Kind::Relation).unwrap()
}
pub(crate) fn table_like_source(node: &Node) -> &Node {
    &child(node, Kind::TableLikeSource).unwrap().children[0]
}
pub(crate) fn table_like_temporary(node: &Node) -> bool {
    child(node, Kind::Temporary).is_some()
}
pub(crate) fn table_like_if_not_exists(node: &Node) -> bool {
    child(node, Kind::IfNotExists).is_some()
}

pub(crate) struct Column {
    pub name: Node,
    pub data_type: Node,
    pub tail: ColumnTail,
}

#[derive(Default)]
pub(crate) struct ColumnTail {
    pub attributes: Vec<Node>,
    pub generation: Option<GeneratedColumn>,
    pub position: Option<Node>,
    pub collation: Option<Node>,
}

pub(crate) struct GeneratedColumn {
    pub expression: Node,
    pub storage: Option<Node>,
    pub always: bool,
    pub offset: usize,
}

impl ColumnTail {
    // PostgreSQL accepts generation clauses in the attribute list. Keep
    // any second clause for a diagnostic at its own source location.
    pub fn postgres(mut attributes: Vec<Node>, position: Option<Node>, collation: Option<Node>) -> Self {
        let generation = attributes.iter().position(|a| a.kind == Kind::GeneratedColumn).map(|i| {
            let mut clause = attributes.remove(i);
            let offset = clause.span().start;
            let mut children = std::mem::take(&mut clause.children).into_iter();
            GeneratedColumn {
                expression: children.next().expect("generation expression"),
                storage: children.next(),
                always: clause.value != 0,
                offset,
            }
        });
        // Regular columns bind COLLATE alongside the other attributes.
        // Generated columns carry the prefix on their declared type.
        let collation = if generation.is_none() {
            if let Some(clause) = collation { attributes.insert(0, clause); }
            None
        } else {
            collation
        };
        Self { attributes, generation, position, collation }
    }
}

impl Column {
    pub fn into_node(self) -> Node {
        let mut data_type = self.data_type;
        data_type.children.extend(self.tail.collation);
        let mut children = vec![self.name, data_type];
        let attributes: Vec<_> = self.tail.attributes.into_iter()
            .filter(|attr| attr.kind != Kind::Missing)
            .collect();
        if !attributes.is_empty() {
            children.push(Node::new(Kind::ColumnAttributes, attributes));
        }
        if let Some(generation) = self.tail.generation {
            let end = generation.expression.span().end;
            children.push(Node::new(Kind::GeneratedColumn, vec![generation.expression]).at(generation.offset, end));
            children.extend(generation.storage);
            if generation.always {
                children.push(Node::new(Kind::Always, vec![]));
            }
        }
        children.extend(self.tail.position);
        Node::new(Kind::ColumnDefinition, children)
    }
}

fn column_position(node: &Node) -> Option<&Node> {
    node.children.iter().find(|child| {
        matches!(
            child.kind,
            Kind::ColumnFirst | Kind::ColumnBefore | Kind::ColumnAfter
        )
    })
}

impl Node {
    pub fn as_column_definition(&self) -> Option<ColumnDefinition<'_>> {
        (self.kind == Kind::ColumnDefinition).then(|| column_definition(self))
    }
}

pub(crate) fn column_definition(node: &Node) -> ColumnDefinition<'_> {
    ColumnDefinition {
        name: child(node, Kind::Column).unwrap(),
        data_type: node
            .children
            .iter()
            .find(|child| {
                matches!(
                    child.kind,
                    Kind::DataType | Kind::CollectionType | Kind::EnumType | Kind::SetType
                )
            })
            .unwrap(),
        attributes: list(node, Kind::ColumnAttributes),
        generation: if child(node, Kind::GeneratedColumn).is_none() {
            ColumnGeneration::None
        } else if child(node, Kind::StoredColumn).is_some() {
            ColumnGeneration::Stored
        } else {
            ColumnGeneration::Virtual
        },
        position: match column_position(node).map(|position| position.kind) {
            Some(Kind::ColumnFirst) => ColumnPosition::First,
            Some(Kind::ColumnBefore) => ColumnPosition::Before,
            Some(Kind::ColumnAfter) => ColumnPosition::After,
            _ => ColumnPosition::None,
        },
    }
}
impl Node {
    pub fn identity_settings(&self) -> impl Iterator<Item = (Kind, i64)> + '_ {
        self.children.iter().map(|option| (option.kind, option.value as i64))
    }

    pub fn identity_definition(&self) -> Option<(bool, impl Iterator<Item = (Kind, i64)> + '_)> {
        (self.kind == Kind::IdentityColumn).then(|| {
            (self.value != 0, self.identity_settings())
        })
    }

    pub fn partition_generation(&self) -> Option<(ColumnGeneration, &Node)> {
        if self.kind != Kind::GeneratedColumn { return None; }
        let kind = if child(self, Kind::StoredColumn).is_some() {
            ColumnGeneration::Stored
        } else {
            ColumnGeneration::Virtual
        };
        Some((kind, self.children.first()?))
    }

    pub fn generation_offset(&self) -> Option<usize> {
        child(self, Kind::GeneratedColumn).map(|node| node.span().start)
    }

    pub fn generated_always(&self) -> bool {
        child(self, Kind::Always).is_some()
    }

    pub fn generated_expression(&self) -> Option<&Node> {
        child(self, Kind::GeneratedColumn).map(|generated| &generated.children[0])
    }

    pub fn column_timestamp_update_scale(&self) -> Option<i16> {
        (self.kind == Kind::OnUpdate).then(|| {
            crate::expression::call_arguments(column_attribute_expression(self))
                .first()
                .map_or(0, |argument| crate::expression::integer_literal_value(argument) as i16)
        })
    }

    pub fn declared_skip_index(&self) -> Option<(bool, bool)> {
        (self.kind == Kind::ColumnSkipIndex).then(|| {
            (
                child(self, Kind::SkipIndexMinMax).is_some(),
                child(self, Kind::SkipIndexSum).is_some(),
            )
        })
    }

    pub fn column_comment(&self) -> Option<&[u8]> {
        (self.kind == Kind::ColumnComment).then(|| column_attribute_text(self))
    }

    pub fn declared_srid(&self) -> Option<u64> {
        child(self, Kind::Int).filter(|_| self.kind == Kind::Srid).map(|value| value.value)
    }
}

impl Node {
    pub fn column_position_name(&self) -> Option<&[u8]> {
        column_position(self)?.children.first().map(Node::as_text)
    }
}
pub(crate) fn column_attribute_expression(attribute: &Node) -> &Node {
    &attribute.children[0]
}
pub(crate) fn column_attribute_text(attribute: &Node) -> &[u8] {
    if attribute.kind == Kind::Collation {
        attribute.text.as_bytes()
    } else {
        attribute.children[0].text.as_bytes()
    }
}
pub(crate) struct Index {
    pub predicate: Option<Node>,
    pub kind: u64,
    pub name: Option<Node>,
    pub table: Option<Node>,
    pub columns: Vec<Node>,
    pub include: Vec<Node>,
    pub options: Node,
    pub method: Option<Node>,
    pub partition: Option<Node>,
    pub if_not_exists: bool,
    pub hints: Vec<Node>,
}

impl Index {
    pub fn into_node(self) -> Node {
        let kind = if self.table.is_some() { Kind::CreateIndex } else { Kind::Index };
        let mut children = Vec::new();
        if let Some(name) = self.name {
            children.push(Node::new(Kind::IndexName, vec![name]));
        }
        if let Some(table) = self.table {
            children.push(Node::new(Kind::IndexTable, vec![table]));
        }
        children.push(Node::new(Kind::IndexColumns, self.columns));
        if !self.include.is_empty() {
            children.push(Node::new(Kind::IndexInclude, self.include));
        }
        if let Some(predicate) = self.predicate {
            children.push(Node::new(Kind::IndexPredicate, vec![predicate]));
        }
        if self.options.kind != Kind::Missing {
            children.push(self.options);
        }
        children.extend(self.method);
        children.extend(self.partition);
        if self.if_not_exists {
            children.push(Node::new(Kind::IfNotExists, vec![]));
        }
        if !self.hints.is_empty() {
            children.push(Node::new(Kind::Hints, self.hints));
        }
        Node::new(kind, children).value(self.kind)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IndexKind {
    Normal,
    Unique,
    Spatial,
    Fulltext,
    Vector,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IndexMethod {
    Default,
    Hash,
    Brin,
    Gin,
    Gist,
    Spgist,
    Rtree,
}

struct IndexDefinition<'a> {
    columns: &'a [Node],
    options: &'a [Node],
    kind: IndexKind,
    method: IndexMethod,
    has_name: bool,
    has_partition: bool,
    if_not_exists: bool,
}

fn index_definition(node: &Node) -> IndexDefinition<'_> {
    IndexDefinition {
        columns: list(node, Kind::IndexColumns),
        options: node.index_options(),
        kind: match node.value & 7 {
            0 => IndexKind::Normal,
            1 => IndexKind::Unique,
            2 => IndexKind::Spatial,
            3 => IndexKind::Fulltext,
            6 => IndexKind::Vector,
            _ => unreachable!(),
        },
        method: if let Some(method) = child(node, Kind::PgIndexMethod) {
            match method.as_text() {
                b"brin" => IndexMethod::Brin,
                b"gin" => IndexMethod::Gin,
                b"gist" => IndexMethod::Gist,
                b"spgist" => IndexMethod::Spgist,
                b"rtree" => IndexMethod::Rtree,
                _ => unreachable!(),
            }
        } else if child(node, Kind::UsingHash).is_some() {
            IndexMethod::Hash
        } else {
            IndexMethod::Default
        },
        has_name: child(node, Kind::IndexName).is_some(),
        has_partition: child(node, Kind::PartitionOption).is_some(),
        if_not_exists: child(node, Kind::IfNotExists).is_some(),
    }
}
fn index_definition_name(node: &Node) -> &Node {
    &child(node, Kind::IndexName).unwrap().children[0]
}
fn index_definition_table(node: &Node) -> &Node {
    &child(node, Kind::IndexTable).unwrap().children[0]
}
fn index_definition_partition(node: &Node) -> &Node {
    &child(node, Kind::PartitionOption).unwrap().children[0]
}
fn index_column_expression(node: &Node) -> &Node {
    &node.children[0]
}
fn index_column_has_prefix(node: &Node) -> bool {
    node.children[1].kind != Kind::Missing
}
fn index_column_prefix(node: &Node) -> u64 {
    node.children[1].value
}
pub struct TablePrimaryKey<'a> {
    pub include: &'a [Node],
    pub names: &'a [Node],
    pub hash: bool,
    pub comment: Option<&'a [u8]>,
}

impl Node {
    pub fn table_primary_key(&self) -> Option<TablePrimaryKey<'_>> {
        (self.kind == Kind::PrimaryKey).then(|| TablePrimaryKey {
            names: primary_key_columns(self),
            include: list(self, Kind::IndexInclude),
            hash: primary_key_method(self) == IndexMethod::Hash,
            comment: primary_key_has_comment(self).then(|| primary_key_comment(self).as_text()),
        })
    }
}

pub(crate) fn primary_key_columns(node: &Node) -> &[Node] {
    &node.children[0].children
}
fn primary_key_method(node: &Node) -> IndexMethod {
    if node.children[1].kind == Kind::UsingHash {
        IndexMethod::Hash
    } else {
        IndexMethod::Default
    }
}

pub(crate) struct Partition {
    pub kind: Kind,
    pub expression: Node,
    pub start: usize,
    pub end: usize,
    pub count: Option<Node>,
    pub elements: Option<Node>,
    pub subpartition: Option<Node>,
    pub template: bool,
}

impl Partition {
    pub fn into_node(self) -> Node {
        let mut children = vec![Node::new(Kind::PartitionExpression, vec![self.expression])];
        let count = self.count.map(|count| Node::new(Kind::PartitionCount, vec![count]));
        if matches!(self.kind, Kind::HashPartition | Kind::KeyPartition) {
            children.extend(count);
            children.extend(self.elements);
            children.extend(self.subpartition);
        } else {
            children.extend(self.elements);
            children.extend(self.subpartition);
            children.extend(count);
        }
        Node::new(self.kind, children).value(u64::from(self.template)).at(self.start, self.end)
    }
}

fn subpartition(node: &Node) -> Option<&Node> {
    node.children.iter().find(|child| matches!(child.kind,
        Kind::HashPartition | Kind::KeyPartition | Kind::RangePartition |
        Kind::RangeColumnsPartition | Kind::ListPartition | Kind::ListColumnsPartition))
}

fn partition_elements(node: &Node) -> &[Node] {
    node.children.iter().find(|child| matches!(child.kind,
        Kind::Partitions | Kind::HashSubpartitions | Kind::RangeSubpartitions | Kind::ListSubpartitions))
        .map_or(&[], |elements| &elements.children)
}

pub enum PartitionDatumSyntax {
    Min,
    Max,
}
pub enum PartitionBoundSyntax<'a> {
    Range(&'a [Node], &'a [Node]),
    List(&'a [Node]),
    Default,
    Hash(u64, u64),
}

pub struct PartitionSyntax<'a> {
    pub kind: PartitionKind,
    pub expression: &'a Node,
    pub elements: &'a [Node],
    pub count: Option<u64>,
    pub subpartition: Option<&'a Node>,
    pub template: bool,
    pub span: crate::Span,
}

impl PartitionSyntax<'_> {
    pub fn implicit_key(&self) -> bool {
        matches!(self.kind, PartitionKind::Key)
            && crate::expression::call_arguments(self.expression).is_empty()
    }
}

impl Node {
    pub fn partition(&self) -> Option<PartitionSyntax<'_>> {
        let kind = match self.kind {
            Kind::HashPartition => PartitionKind::Hash,
            Kind::KeyPartition => PartitionKind::Key,
            Kind::RangePartition => PartitionKind::Range,
            Kind::RangeColumnsPartition => PartitionKind::RangeColumns,
            Kind::ListPartition => PartitionKind::List,
            Kind::ListColumnsPartition => PartitionKind::ListColumns,
            _ => return None,
        };
        Some(PartitionSyntax {
            kind,
            expression: &child(self, Kind::PartitionExpression)?.children[0],
            elements: partition_elements(self),
            count: child(self, Kind::PartitionCount).map(|count| count.children[0].value),
            subpartition: subpartition(self),
            template: self.value != 0,
            span: self.span(),
        })
    }

    pub fn has_individual_subpartitions(&self) -> bool {
        !partition_elements(self).is_empty()
    }
}

pub(crate) struct PartitionEntry {
    pub kind: Kind,
    pub name: Node,
    pub values: Node,
    pub engine: Option<Node>,
    pub subpartitions: Option<Node>,
}

impl PartitionEntry {
    pub fn into_node(self) -> Node {
        let mut children = vec![self.name];
        if self.values.kind != Kind::Missing {
            children.push(self.values);
        }
        children.extend(self.engine);
        children.extend(self.subpartitions);
        Node::new(self.kind, children)
    }
}

pub struct PartitionElementSyntax<'a> {
    pub kind: PartitionKind,
    pub name: &'a [u8],
    pub engine: Option<&'a [u8]>,
    pub values: &'a [Node],
    pub default_value: bool,
    pub subpartitions: &'a [Node],
}

pub struct PartitionValueSyntax<'a> {
    pub expression: &'a Node,
    pub row: Option<&'a [Node]>,
}

impl Node {
    pub fn partition_value(&self) -> PartitionValueSyntax<'_> {
        let mut scalar = self;
        while scalar.kind == Kind::Parenthesized {
            scalar = crate::expression::parenthesized_expression(scalar);
        }
        let row = matches!(scalar.kind, Kind::ExprList | Kind::ValueVector)
            .then(|| crate::query::row_elements(scalar));
        PartitionValueSyntax { expression: scalar, row }
    }

    pub fn partition_element(&self) -> Option<PartitionElementSyntax<'_>> {
        let kind = match self.kind {
            Kind::HashPartitionElement => PartitionKind::Hash,
            Kind::RangePartitionElement => PartitionKind::Range,
            Kind::ListPartitionElement => PartitionKind::List,
            _ => return None,
        };
        let relation = child(self, Kind::Relation)?;
        let default_value = child(self, Kind::Default);
        let values = child(self, Kind::ExprList);
        Some(PartitionElementSyntax {
            kind,
            name: crate::query::relation_name(relation).as_text(),
            engine: list(self, Kind::Engine).first().map(Node::as_text),
            values: values.map_or(&[], |node| &node.children),
            default_value: default_value.is_some(),
            subpartitions: partition_elements(self),
        })
    }
}
#[derive(Clone,Copy)]
pub struct CheckConstraintSyntax<'a> {
    pub no_inherit: bool,
    pub not_valid: bool,
    pub name: Option<&'a [u8]>,
    pub expression: &'a Node,
    pub enforced: bool,
    pub duplicate_enforcement: Option<usize>,
}

impl Node {
    pub fn check_constraint(&self) -> Option<CheckConstraintSyntax<'_>> {
        let [name, expression, state] = self.children.as_slice() else { return None };
        if self.kind != Kind::CheckConstraint {
            return None;
        }
        let name = name.children.first().filter(|node| node.kind != Kind::Missing);
        Some(CheckConstraintSyntax {
            no_inherit: state.value != 0,
            not_valid: self.value == 2,
            name: name.map(Node::as_text),
            expression,
            enforced: state.kind == Kind::Enforced,
            duplicate_enforcement: state.children.first().map(|node| node.span().start),
        })
    }
}
#[derive(Clone, Copy, Default)]
pub enum ConstraintTiming {
    #[default]
    Immediate,
    Deferrable,
    Deferred,
}

#[derive(Default)]
struct ConstraintProperties {
    timing: Option<ConstraintTiming>,
    enforced: Option<bool>,
    conflict: Option<(usize, &'static str)>,
}

impl ConstraintProperties {
    fn parse(nodes: &[Node], alter: bool) -> Self {
        let mut result = Self::default();
        let mut deferrable = None;
        let mut deferred = None;
        for property in nodes {
            let (slot, value, duplicate) = match property.kind {
                Kind::ConstraintTiming => (&mut deferrable, property.value != 0,
                    "multiple DEFERRABLE/NOT DEFERRABLE clauses not allowed"),
                Kind::ConstraintInitially => (&mut deferred, property.value != 0,
                    "multiple INITIALLY IMMEDIATE/DEFERRED clauses not allowed"),
                Kind::Enforced | Kind::NotEnforced => (&mut result.enforced, property.kind == Kind::Enforced,
                    "multiple ENFORCED/NOT ENFORCED clauses not allowed"),
                _ => continue,
            };
            if slot.is_some_and(|old| !alter || old != value) {
                let message = if alter { "conflicting constraint properties" } else { duplicate };
                result.conflict = Some((property.span().start, message));
                break;
            }
            *slot = Some(value);
            if deferred == Some(true) && deferrable == Some(false) {
                result.conflict = Some((property.span().start,
                    "constraint declared INITIALLY DEFERRED must be DEFERRABLE"));
                break;
            }
        }
        result.timing = match (deferrable, deferred) {
            (None, None) => None,
            (_, Some(true)) => Some(ConstraintTiming::Deferred),
            (Some(true), _) => Some(ConstraintTiming::Deferrable),
            _ => Some(ConstraintTiming::Immediate),
        };
        result
    }
}

pub(crate) struct ForeignKey {
    pub properties: Vec<Node>,
    pub match_full: bool,
    pub columns: Vec<Node>,
    pub parent: Node,
    pub parent_columns: Vec<Node>,
    pub actions: Vec<Node>,
    pub constraint: Option<Node>,
    pub index_name: Option<Node>,
}

impl ForeignKey {
    pub fn into_node(self) -> Node {
        let mut children = vec![
            Node::new(Kind::ColumnList, self.columns),
            Node::new(Kind::ForeignKeyParent, vec![self.parent, Node::new(Kind::ColumnList, self.parent_columns)]).value(self.match_full.into()),
        ];
        if !self.actions.is_empty() {
            children.push(Node::new(Kind::ReferenceOptions, self.actions));
        }
        children.extend(self.constraint.filter(|name| name.children[0].kind != Kind::Missing));
        children.extend(self.index_name);
        children.extend(self.properties);
        Node::new(Kind::ForeignKey, children)
    }
}

#[derive(Clone, Copy)]
pub enum ReferenceEvent {
    Update,
    Delete,
}

#[derive(Clone, Copy)]
pub enum ReferenceAction {
    Restrict,
    Cascade,
    SetNull,
    NoAction,
    SetDefault,
}

pub struct ForeignKeySyntax<'a> {
    pub conflicting_property: Option<(usize, &'static str)>,
    pub enforced: bool,
    pub timing: ConstraintTiming,
    pub match_full: bool,
    pub not_valid: bool,
    pub parent: TableNameSyntax<'a>,
    pub name: Option<&'a [u8]>,
    columns: &'a [Node],
    parent_columns: &'a [Node],
    actions: &'a [Node],
}

impl Node {
    pub fn foreign_key(&self) -> Option<ForeignKeySyntax<'_>> {
        if self.kind != Kind::ForeignKey {
            return None;
        }
        let parent = child(self, Kind::ForeignKeyParent)?;
        let properties = ConstraintProperties::parse(&self.children, false);
        Some(ForeignKeySyntax {
            conflicting_property: properties.conflict,
            enforced: properties.enforced.unwrap_or(true),
            timing: properties.timing.unwrap_or(ConstraintTiming::Immediate),
            match_full: parent.value != 0,
            not_valid: self.value != 0,
            parent: TableNameSyntax::from_relation(child(parent, Kind::Relation)?),
            name: child(self, Kind::CheckConstraint).map(|name| name.children[0].as_text()),
            columns: list(self, Kind::ColumnList),
            parent_columns: list(parent, Kind::ColumnList),
            actions: list(self, Kind::ReferenceOptions),
        })
    }
}

impl<'a> ForeignKeySyntax<'a> {
    pub fn columns(&self) -> impl Iterator<Item = &'a [u8]> {
        self.columns.iter().map(Node::as_text)
    }

    pub fn parent_columns(&self) -> impl Iterator<Item = &'a [u8]> {
        self.parent_columns.iter().map(Node::as_text)
    }

    pub fn actions(&self) -> impl ExactSizeIterator<Item = (ReferenceEvent, ReferenceAction, usize, &'a [Node])> + '_ {
        self.actions.iter().map(|node| {
            let event = if node.value != 0 {
                ReferenceEvent::Delete
            } else {
                ReferenceEvent::Update
            };
            let action = match node.children[0].kind {
                Kind::Restrict => ReferenceAction::Restrict,
                Kind::Cascade => ReferenceAction::Cascade,
                Kind::SetNull => ReferenceAction::SetNull,
                Kind::NoAction => ReferenceAction::NoAction,
                Kind::SetDefault => ReferenceAction::SetDefault,
                _ => unreachable!(),
            };
            (event, action, node.start, node.children[0].children.as_slice())
        })
    }
}

fn table_option_value(node: &Node) -> &Node {
    &node.children[0]
}
fn table_option_text(node: &Node) -> &[u8] {
    if node.kind == Kind::Collation {
        node.text.as_bytes()
    } else {
        node.children[0].text.as_bytes()
    }
}
impl Node {
    pub fn unique_nulls_not_distinct(&self) -> bool {
        self.kind == Kind::UniqueKey && self.value != 0
    }

    pub fn index_options(&self) -> &[Node] {
        list(self, Kind::TableOptions)
    }

    pub fn index_option_global(&self) -> bool {
        self.children[0].value != 0
    }

    pub fn index_storing_names(&self) -> impl Iterator<Item = &[u8]> {
        self.children.iter().map(Node::as_text)
    }

    pub fn index_parser_name(&self) -> &[u8] {
        table_option_text(self)
    }

    pub fn index_parser_properties(&self) -> impl Iterator<Item = crate::IndexParserProperty<'_>> {
        use crate::IndexParserPropertyKind as Property;
        self.children.iter().map(|node| {
            let kind = match node.kind {
                Kind::ParserMinTokenSize => Property::MinTokenSize,
                Kind::ParserMaxTokenSize => Property::MaxTokenSize,
                Kind::ParserNgramTokenSize => Property::NgramTokenSize,
                Kind::ParserMinNgramSize => Property::MinNgramSize,
                Kind::ParserMaxNgramSize => Property::MaxNgramSize,
                Kind::ParserStopwordTable => Property::StopwordTable,
                Kind::ParserDictTable => Property::DictTable,
                Kind::ParserQuantifierTable => Property::QuantifierTable,
                Kind::ParserIkMode => Property::IkMode,
                _ => unreachable!("parser property"),
            };
            crate::IndexParserProperty {
                kind,
                number: node.children[0].value as i64,
                text: table_option_text(node),
            }
        })
    }

    pub fn index_visible(&self) -> bool {
        self.value == 0
    }
}

fn table_option_charset(node: &Node) -> &Node {
    &node.children[0]
}
impl Node {
    pub fn numeric_table_option(&self) -> Option<(u64, bool)> {
        matches!(
            self.kind,
            Kind::ProgressiveMergeNum | Kind::AutoIncrementCacheSize | Kind::MicroIndexClustered
                | Kind::Parallel | Kind::BlockSize | Kind::TabletSize | Kind::PctFree
                | Kind::LobInrowThreshold
        ).then(|| {
            let value = table_option_value(self);
            let unsigned = matches!(value.kind(), Kind::Int | Kind::Uint | Kind::SampleInt);
            (value.value, unsigned)
        })
    }

    pub fn table_option_string(&self) -> Option<&[u8]> {
        matches!(self.kind, Kind::SemistructEncodingType | Kind::Compression | Kind::TableMode)
            .then(|| table_option_text(self))
    }

    pub fn table_auto_increment_seed(&self) -> Option<&[u8]> {
        (self.kind == Kind::TableAutoIncrement).then(|| table_option_text(self))
    }

    pub fn table_option_comment(&self) -> Option<&[u8]> {
        (self.kind == Kind::ColumnComment).then(|| table_option_text(self))
    }

    pub fn storage_chunk_value(&self) -> Option<&Node> {
        (self.kind == Kind::StorageChunk).then(|| table_option_value(self))
    }

    pub fn json_storage(&self) -> Option<JsonStorageDefinition<'_>> {
        (self.kind == Kind::JsonStorage).then(|| JsonStorageDefinition {
            column: &self.children[0],
            chunks: &self.children[1..],
        })
    }

    pub fn table_option_engine(&self) -> Option<&Node> {
        (self.kind == Kind::Engine).then(|| table_option_value(self))
    }

    pub fn table_row_format(&self) -> Option<TableRowFormat> {
        (self.kind == Kind::StoreFormat).then(|| match self.children[0].value {
            1 => TableRowFormat::Redundant,
            2 => TableRowFormat::Compact,
            3 => TableRowFormat::Dynamic,
            4 => TableRowFormat::Compressed,
            5 => TableRowFormat::Condensed,
            _ => unreachable!(),
        })
    }
}

impl Node {
    pub fn table_encoding_option(&self) -> Option<DatabaseOption<'_>> {
        match self.kind {
            Kind::TableCharset => Some(DatabaseOption::Charset(table_option_charset(self))),
            Kind::Collation => Some(DatabaseOption::Collation(self)),
            _ => None,
        }
    }

    pub fn table_organization(&self) -> Option<TableOrganization> {
        (self.kind == Kind::Organization).then(|| {
            if self.children[0].kind == Kind::OrganizationIndex {
                TableOrganization::Index
            } else {
                TableOrganization::Heap
            }
        })
    }
}

pub(crate) fn database_name(node: &Node) -> &Node {
    &node.children[if matches!(node.kind, Kind::CreateDatabase | Kind::DropDatabase) {
        1
    } else {
        0
    }]
}
pub struct DropDatabaseSyntax<'a> {
    pub force: bool,
    pub name: &'a [u8],
    pub if_exists: bool,
}

impl Node {
    pub fn use_database(&self) -> Option<&[u8]> {
        (self.kind == Kind::UseDatabase).then(|| database_name(self).as_text())
    }

    pub fn partition_column(&self) -> Option<(&Node, Option<&Node>, Option<TableNameSyntax<'_>>)> {
        if self.kind != Kind::PgPartitionElement {
            return None;
        }
        let expr = &self.children[0];
        let class = self.children.get(1).map(TableNameSyntax::from_relation);
        if expr.kind == Kind::SetCollation {
            Some((crate::expression::collation_argument(expr),
                Some(crate::expression::collation_specification(expr)), class))
        } else {
            Some((expr, None, class))
        }
    }

    pub fn pg_partition_key(&self) -> Option<(&Self, &[Node])> {
        (self.kind == Kind::PgPartitionKey).then_some((self, self.children.as_slice()))
    }

    /// The owner is separate from the numeric sequence options. An empty
    /// list of names denotes an explicit OWNED BY NONE.
    pub fn sequence_owner(&self) -> Result<Option<Option<(TableNameSyntax<'_>, &Node)>>, ()> {
        let mut owners = self.children.iter().filter(|n| n.kind == Kind::SequenceOwnedBy);
        let Some(owner) = owners.next() else { return Ok(None) };
        if owners.next().is_some() {
            return Err(());
        }
        match owner.children.as_slice() {
            [] => Ok(Some(None)),
            [rel, col] => Ok(Some(Some((TableNameSyntax::from_relation(rel), col)))),
            _ => Err(()),
        }
    }

    pub fn table_persistence(&self) -> Option<bool> {
        (self.kind == Kind::AlterPersistence && self.children.is_empty()).then_some(self.value != 0)
    }

    pub fn sequence_persistence(&self) -> Option<(TableNameSyntax<'_>, bool)> {
        let [name] = self.children.as_slice() else { return None };
        (self.kind == Kind::AlterPersistence).then(|| (TableNameSyntax::from_relation(name), self.value != 0))
    }

    pub fn alter_membership(
        &self,
    ) -> Option<(TableNameSyntax<'_>, TableNameSyntax<'_>, PartitionAction<'_>)> {
        (self.kind == Kind::AlterPartitionMembership).then(|| {
            (
                TableNameSyntax::from_relation(&self.children[0]),
                TableNameSyntax::from_relation(&self.children[1]),
                match self.value {
                    1 => PartitionAction::Concurrent,
                    2 => PartitionAction::Finalize,
                    _ => self.children.get(2).map_or(PartitionAction::Detach, PartitionAction::Attach),
                },
            )
        })
    }

    pub fn partition_column_options(&self) -> Option<&[Node]> {
        (self.kind == Kind::PgPartitionColumn).then_some(self.children.as_slice())
    }

    pub fn partition_by(&self) -> Option<(&Self, &[Node])> {
        child(self, Kind::PartitionOption)?.children.first()?.pg_partition_key()
    }

    pub fn partition_storage(&self) -> &[Node] {
        list(self, Kind::PgRelationOptions)
    }

    pub fn create_partition(&self) -> Option<(TableNameSyntax<'_>, TableNameSyntax<'_>, &Node, bool, bool, &[Node])> {
        (self.kind == Kind::CreatePartition).then(|| {
            (
                TableNameSyntax::from_relation(&self.children[0]),
                TableNameSyntax::from_relation(&self.children[1]),
                &self.children[2],
                self.value & 1 != 0,
                self.children[4].kind == Kind::Temporary,
                &self.children[6..],
            )
        })
    }

    pub fn partition_bound(&self) -> Option<PartitionBoundSyntax<'_>> {
        use PartitionBoundSyntax::*;
        if self.kind != Kind::PgPartitionBound {
            return None;
        }
        Some(match self.value {
            0 => Default,
            1 => Range(&self.children[0].children, &self.children[1].children),
            2 => List(&self.children[0].children),
            3 => Hash(self.children[0].value, self.children[1].value),
            _ => return None,
        })
    }
    pub fn partition_datum(&self) -> Option<PartitionDatumSyntax> {
        use PartitionDatumSyntax::*;
        if self.kind != Kind::PgPartitionDatum {
            return None;
        }
        Some(match self.value {
            1 => Min,
            2 => Max,
            _ => return None,
        })
    }

    pub fn create_typed_table(&self) -> Option<(TableNameSyntax<'_>, TableNameSyntax<'_>, &[Node])> {
        (self.kind == Kind::CreateTypedTable).then(|| (
            TableNameSyntax::from_relation(&self.children[0]),
            TableNameSyntax::from_relation(&self.children[1]),
            &self.children[2..],
        ))
    }

    pub fn table_of(&self) -> Option<Option<TableNameSyntax<'_>>> {
        (self.kind == Kind::TableOf).then(|| self.children.first().map(TableNameSyntax::from_relation))
    }

    pub fn composite_action(&self) -> Option<&Node> {
        if self.kind != Kind::CompositeAction { return None }
        self.children.first()
    }

    pub fn range_option(&self) -> Option<RangeOption<'_>> {
        Some(match self.kind {
            Kind::RangeSubtype => RangeOption::Subtype(&self.children[0]),
            Kind::RangeSubtypeDiff => RangeOption::SubtypeDiff(TableNameSyntax::from_relation(&self.children[0])),
            Kind::RangeOperatorClass => RangeOption::OperatorClass(TableNameSyntax::from_relation(&self.children[0])),
            Kind::RangeCollation => RangeOption::Collation(TableNameSyntax::from_relation(&self.children[0])),
            Kind::MultirangeName => RangeOption::Multirange(TableNameSyntax::from_relation(&self.children[0])),
            _ => return None,
        })
    }

    pub fn enum_add_options(&self) -> Option<(bool, bool)> {
        (self.kind == Kind::AddEnumValue).then_some((self.value & 1 != 0, self.value & 2 != 0))
    }

    pub fn type_statement(&self) -> Option<(TableNameSyntax<'_>, &[Node])> {
        matches!(
            self.kind,
            Kind::CreateEnum | Kind::CreateBaseType | Kind::AddEnumValue | Kind::RenameEnumValue
                | Kind::CreateRange
                | Kind::CreateDomain
                | Kind::AlterDomain
                | Kind::CreateComposite
                | Kind::AlterComposite | Kind::MoveComposite | Kind::MoveDomain
                | Kind::RenameType | Kind::RenameDomain
        )
        .then(|| {
            (
                TableNameSyntax::from_relation(&self.children[0]),
                &self.children[1..],
            )
        })
    }

    pub fn alter_view_default(&self) -> Option<(&[u8], Option<&Node>)> {
        (self.kind == Kind::AlterView && self.value == 4).then(|| {
            (self.children[1].as_text(), self.children.get(2).filter(|n| n.kind != Kind::Missing))
        })
    }

    pub fn alter_view_options(&self) -> Option<(bool, &[Node])> {
        if self.kind != Kind::AlterView { return None; }
        self.children.get(1)?.alter_storage_options()
    }

    pub fn changes_view_owner(&self) -> bool {
        self.kind == Kind::AlterView && self.value == 5
    }

    pub fn alter_view(&self) -> Option<(TableNameSyntax<'_>, Option<&[u8]>, &[u8], bool)> {
        (self.kind == Kind::AlterView).then(|| {
            (
                TableNameSyntax::from_relation(&self.children[0]),
                (self.value == 1).then(|| self.children[1].as_text()),
                self.children.last().unwrap().as_text(),
                self.value == 2,
            )
        })
    }

    pub fn publication_targets(&self) -> (bool, bool) {
        (self.value & 1 != 0, self.value & 2 != 0)
    }

    pub fn publication_tables(&self) -> impl Iterator<Item = (TableNameSyntax<'_>, &[Node])> {
        self.children.iter().filter(|m| m.kind == Kind::PgPublicationTable)
            .map(|m| (TableNameSyntax::from_relation(&m.children[0]), &m.children[1..]))
    }

    pub fn publication_schemas(&self) -> impl Iterator<Item = &[u8]> {
        self.children.iter().filter(|m| m.kind == Kind::PgPublicationSchema).map(Node::as_text)
    }

    pub fn publication_options(&self) -> impl Iterator<Item = &Node> {
        self.children.iter().filter(|m| m.kind == Kind::PgRelationOption)
    }

    pub fn dropped_publications(&self) -> impl Iterator<Item = &[u8]> {
        self.children.iter().map(Node::as_text)
    }

    pub fn drop_publication_if_exists(&self) -> bool {
        self.kind == Kind::PgDropPublication && self.value != 0
    }

    pub fn constraint_using_index(&self) -> Option<(&[u8], Option<&[u8]>, bool)> {
        (self.kind == Kind::PgUsingIndex).then(|| (
            self.as_text(), self.children.first().map(Node::as_text), self.value != 0,
        ))
    }

    pub fn foreign_server(&self) -> Option<&[u8]> {
        child(self, Kind::ForeignServerName).map(Node::as_text)
    }

    pub fn drop_foreign_table(&self) -> bool {
        self.kind == Kind::DropTable && self.value & 4 != 0
    }

    pub fn server_wrapper(&self) -> Option<&[u8]> {
        (self.kind == Kind::CreateServer).then(|| self.children[0].as_text())
    }

    pub fn drop_foreign_if_exists(&self) -> bool {
        matches!(self.kind, Kind::DropForeignDataWrapper | Kind::DropServer) && self.value & 1 != 0
    }

    pub fn extension_options(&self) -> Option<(bool, Option<&[u8]>)> {
        matches!(self.kind, Kind::CreateExtension | Kind::DropExtension).then(|| {
            (self.value & 1 != 0, self.children.first().filter(|n| n.kind != Kind::Missing).map(Node::as_text))
        })
    }

    pub fn schema_change(&self) -> Option<(&[u8], Option<&[u8]>, bool)> {
        matches!(self.kind,Kind::CreateSchema|Kind::RenameSchema|Kind::PgSchemaOwner|Kind::PgRenameRole)
            .then(|| (self.children[0].as_text(),self.children.get(1).filter(|n| n.kind != Kind::Missing).map(Node::as_text), self.value & 1 != 0))
    }

    pub fn schema_elements(&self) -> &[Node] {
        if self.kind == Kind::CreateSchema { &self.children[2..] } else { &[] }
    }

    pub fn schema_element_target(&self) -> Option<TableNameSyntax<'_>> {
        Some(match self.kind {
            Kind::CreateSequence => TableNameSyntax::from_relation(&self.children[0]),
            Kind::CreateTable => self.create_table()?.name,
            Kind::CreatePartition => self.create_partition()?.0,
            Kind::CreateIndex => self.create_index()?.table,
            Kind::CreateView => TableNameSyntax::from_relation(self.view_definition()?.relation),
            Kind::CreateStatementTrigger => match self.statement_trigger()? {
                StatementTrigger::Create { table, .. } => table,
                _ => return None,
            },
            _ => return None,
        })
    }

    pub fn sequence_types(&self) -> impl Iterator<Item = &Node> {
        self.children.iter().filter(|n| n.kind == Kind::SequenceType).map(|n| &n.children[0])
    }

    pub fn sequence_options(&self) -> Option<(TableNameSyntax<'_>, bool, bool, bool, impl Iterator<Item = (Kind, i64)> + '_)> {
        matches!(self.kind, Kind::CreateSequence | Kind::AlterSequence).then(|| (
            TableNameSyntax::from_relation(&self.children[0]),
            self.value & 1 != 0, self.value & 2 != 0, self.value & 4 != 0,
            self.children[1..].iter().filter(|n| !matches!(n.kind, Kind::SequenceOwnedBy | Kind::SequenceType)).map(|n| (n.kind, n.value as i64)),
        ))
    }

    pub fn drop_targets(&self) -> Option<(&[Node], bool)> {
        matches!(self.kind, Kind::DropNamedIndex | Kind::DropSchema | Kind::DropSequence
            | Kind::DropDomain | Kind::DropType)
            .then(|| (&self.children[..], self.value & 1 != 0))
    }

    pub fn drop_index_concurrently(&self) -> bool {
        self.kind == Kind::DropNamedIndex && self.value & 4 != 0
    }

    pub fn drop_cascade(&self) -> bool {
        self.value & 2 != 0
    }

    pub fn tablespace_location(&self) -> Option<&[u8]> {
        (self.kind == Kind::CreateTablespace).then(|| self.children[0].as_text())
    }

    pub fn drop_tablespace_if_exists(&self) -> bool {
        self.kind == Kind::DropTablespace && self.value != 0
    }

    pub fn drop_database(&self) -> Option<DropDatabaseSyntax<'_>> {
        (self.kind == Kind::DropDatabase).then(|| DropDatabaseSyntax {
            force: self.value != 0,
            name: database_name(self).as_text(),
            if_exists: drop_if_exists(self),
        })
    }
}

pub enum DatabaseDefinitionSyntax<'a> {
    Create { name: &'a [u8], if_not_exists: bool, options: &'a [Node] },
    Alter { name: Option<&'a [u8]>, options: &'a [Node] },
}

pub enum DatabaseOption<'a> {
    Encoding(&'a str),
    LcCollate(&'a str),
    LcCtype(&'a str),
    Template(&'a str),
    ReadOnly(bool),
    Charset(&'a Node),
    Collation(&'a Node),
}

impl DatabaseDefinitionSyntax<'_> {
    pub fn options(&self) -> impl Iterator<Item = DatabaseOption<'_>> {
        let options = match self {
            Self::Create { options, .. } | Self::Alter { options, .. } => options,
        };
        options.iter().map(|option| match option.kind {
            Kind::PgEncoding => DatabaseOption::Encoding(option.text.as_str()),
            Kind::PgLcCollate => DatabaseOption::LcCollate(option.text.as_str()),
            Kind::PgLcCtype => DatabaseOption::LcCtype(option.text.as_str()),
            Kind::PgTemplate => DatabaseOption::Template(option.text.as_str()),
            Kind::Charset => DatabaseOption::Charset(option),
            Kind::Collation => DatabaseOption::Collation(option),
            Kind::ReadOnly => DatabaseOption::ReadOnly(true),
            Kind::ReadWrite => DatabaseOption::ReadOnly(false),
            _ => unreachable!("unexpected CREATE or ALTER DATABASE option"),
        })
    }
}

impl Node {
    pub fn database_definition(&self) -> Option<DatabaseDefinitionSyntax<'_>> {
        match self.kind {
            Kind::CreateDatabase => Some(DatabaseDefinitionSyntax::Create {
                name: database_name(self).as_text(),
                if_not_exists: database_if_not_exists(self),
                options: database_options(self),
            }),
            Kind::AlterDatabase => Some(DatabaseDefinitionSyntax::Alter {
                name: database_has_name(self).then(|| database_name(self).as_text()),
                options: database_options(self),
            }),
            _ => None,
        }
    }
}

pub(crate) fn database_has_name(node: &Node) -> bool {
    database_name(node).kind != Kind::Missing
}
pub(crate) fn database_options(node: &Node) -> &[Node] {
    list(node, Kind::DatabaseOptions)
}
pub(crate) fn database_if_not_exists(node: &Node) -> bool {
    node.children[0].kind == Kind::IfNotExists
}
pub(crate) fn drop_if_exists(node: &Node) -> bool {
    child(node, Kind::IfExists).is_some()
}
pub(crate) fn drop_temporary(node: &Node) -> bool {
    child(node, Kind::Temporary).is_some()
}
pub(crate) fn drop_relations(node: &Node) -> &[Node] {
    if matches!(node.kind, Kind::DropView | Kind::DropMaterializedView) {
        &node.children[2].children
    } else {
        list(node, Kind::TableList)
    }
}
pub struct TableNameSyntax<'a> {
    pub table: &'a Node,
    pub schema: Option<&'a Node>,
}

impl<'a> TableNameSyntax<'a> {
    pub fn from_relation(relation: &'a Node) -> Self {
        use crate::query::{relation_schema, relation_has_schema, relation_name};
        Self {
            table: relation_name(relation),
            schema: relation_has_schema(relation).then(|| relation_schema(relation)),
        }
    }
}

pub struct CreateIndexSyntax<'a> {
    pub only: bool,
    pub concurrently: bool,
    pub include: &'a [Node],
    pub predicate: Option<&'a Node>,
    pub name: Option<TableNameSyntax<'a>>,
    pub table: TableNameSyntax<'a>,
    pub kind: IndexKind,
    pub nulls_not_distinct: bool,
    pub method: IndexMethod,
    pub if_not_exists: bool,
    pub partition: Option<&'a Node>,
    pub hints: &'a [Node],
    options: &'a [Node],
    columns: &'a [Node],
}

pub struct IndexColumnSyntax<'a> {
    pub exclusion_operator: &'a [u8],
    pub collation: Option<&'a Node>,
    pub class: Option<TableNameSyntax<'a>>,
    pub expression: &'a Node,
    pub plain_name: Option<&'a [u8]>,
    pub prefix: Option<u64>,
    pub explicit_direction: bool,
    pub descending: bool,
    pub nulls_first: bool,
}

impl Node {
    /// Inference elements have index syntax, but describe equality rather
    /// than ordering, and cannot carry operator class parameters.
    pub fn inference_element(&self) -> Result<IndexColumnSyntax<'_>, &'static str> {
        if self.children.iter().any(|n| n.kind == Kind::PgRelationOptions) {
            return Err("operator class options are not allowed in ON CONFLICT clause");
        }
        if index_column_has_direction(self) {
            return Err("ASC/DESC is not allowed in ON CONFLICT clause");
        }
        if self.value != 0 {
            return Err("NULLS FIRST/LAST is not allowed in ON CONFLICT clause");
        }
        Ok(index_key_parts(std::slice::from_ref(self)).next().expect("one inference element"))
    }
}

fn index_key_parts(columns: &[Node]) -> impl ExactSizeIterator<Item = IndexColumnSyntax<'_>> {
    columns.iter().map(|column| {
        let expression = index_column_expression(column);
        IndexColumnSyntax {
            exclusion_operator: column.as_text(),
            class: column.children.get(3).filter(|n| n.kind != Kind::Collation).map(TableNameSyntax::from_relation),
            collation: column.children.get(3..).and_then(|nodes| nodes.iter().find(|n| n.kind == Kind::Collation)),
            expression,
            plain_name: (expression.kind == Kind::Ident).then(|| expression.as_text()),
            prefix: index_column_has_prefix(column).then(|| index_column_prefix(column)),
            explicit_direction: index_column_has_direction(column) || column.value != 0,
            descending: column.children[2].kind == Kind::Desc,
            nulls_first: match column.value {
                1 => true,
                2 => false,
                _ => column.children[2].kind == Kind::Desc,
            },
        }
    })
}

pub struct TableIndexSyntax<'a> {
    pub timing: ConstraintTiming,
    pub property_error: Option<(usize, &'static str)>,
    pub include: &'a [Node],
    pub name: Option<&'a [u8]>,
    pub kind: IndexKind,
    pub nulls_not_distinct: bool,
    pub method: IndexMethod,
    pub partition: Option<&'a Node>,
    pub options: &'a [Node],
    columns: &'a [Node],
}

fn explicit_index_scope(options: &[Node]) -> Option<bool> {
    options.iter().rev().find(|option| option.kind == Kind::IndexScope).map(Node::index_option_global)
}

impl<'a> TableIndexSyntax<'a> {
    pub fn explicit_global(&self) -> Option<bool> {
        explicit_index_scope(self.options)
    }

    pub fn columns(&self) -> impl ExactSizeIterator<Item = IndexColumnSyntax<'a>> {
        index_key_parts(self.columns)
    }
}

pub enum TableIndexSource<'a> {
    Explicit(TableIndexSyntax<'a>),
    PrimaryKey(&'a [Node]),
    Column { name: &'a Node, primary: bool },
}

impl<'a> CreateIndexSyntax<'a> {
    pub fn options(&self) -> &'a [Node] {
        self.options
    }

    pub fn explicit_global(&self) -> Option<bool> {
        explicit_index_scope(self.options)
    }

    pub fn has_block_size(&self) -> bool {
        self.options.iter().any(|option| option.kind == Kind::BlockSize)
    }

    pub fn columns(&self) -> impl ExactSizeIterator<Item = IndexColumnSyntax<'a>> {
        index_key_parts(self.columns)
    }
}

impl Node {
    fn table_index(&self) -> TableIndexSyntax<'_> {
        let definition = index_definition(self);
        TableIndexSyntax {
            timing: self.key_timing(), property_error: self.key_property_error(),
            include: list(self, Kind::IndexInclude),
            name: definition.has_name.then(|| index_definition_name(self).as_text()),
            kind: definition.kind,
            nulls_not_distinct: self.value & 8 != 0,
            method: definition.method,
            partition: definition.has_partition.then(|| index_definition_partition(self)),
            options: definition.options,
            columns: definition.columns,
        }
    }

    pub fn index_addition(&self) -> Option<TableIndexSyntax<'_>> {
        (self.kind == Kind::IndexAdd).then(|| self.table_index())
    }

    pub fn table_index_source(&self) -> Option<TableIndexSource<'_>> {
        match self.kind {
            Kind::Index => Some(TableIndexSource::Explicit(self.table_index())),
            Kind::PrimaryKey => Some(TableIndexSource::PrimaryKey(primary_key_columns(self))),
            Kind::ColumnDefinition => {
                let definition = column_definition(self);
                let name = crate::query::name_parts(definition.name).last()?;
                let primary = definition.attributes.iter().any(|attr| attr.kind == Kind::ColumnPrimaryKey);
                Some(TableIndexSource::Column { name, primary })
            }
            _ => None,
        }
    }

    pub fn create_index(&self) -> Option<CreateIndexSyntax<'_>> {
        if self.kind != Kind::CreateIndex {
            return None;
        }
        let definition = index_definition(self);
        Some(CreateIndexSyntax {
            only: self.value & 32 != 0,
            concurrently: self.value & 16 != 0,
            include: list(self, Kind::IndexInclude),
            predicate: list(self, Kind::IndexPredicate).first(),
            name: definition.has_name.then(|| TableNameSyntax::from_relation(index_definition_name(self))),
            table: TableNameSyntax::from_relation(index_definition_table(self)),
            kind: definition.kind,
            nulls_not_distinct: self.value & 8 != 0,
            method: definition.method,
            if_not_exists: definition.if_not_exists,
            partition: definition.has_partition.then(|| index_definition_partition(self)),
            hints: list(self, Kind::Hints),
            options: definition.options,
            columns: definition.columns,
        })
    }
}

pub enum TableCopyKind {
    Like { temporary: bool, if_not_exists: bool },
    Fork,
}

pub struct TableCopySyntax<'a> {
    pub source: TableNameSyntax<'a>,
    pub destination: TableNameSyntax<'a>,
    pub kind: TableCopyKind,
}

impl Node {
    pub fn table_copy(&self) -> Option<TableCopySyntax<'_>> {
        let (source, destination, kind) = match self.kind {
            Kind::CreateTableLike => (
                table_like_source(self),
                table_like_relation(self),
                TableCopyKind::Like {
                    temporary: table_like_temporary(self),
                    if_not_exists: table_like_if_not_exists(self),
                },
            ),
            Kind::ForkTable => (fork_source(self), fork_destination(self), TableCopyKind::Fork),
            _ => return None,
        };
        Some(TableCopySyntax {
            source: TableNameSyntax::from_relation(source),
            destination: TableNameSyntax::from_relation(destination),
            kind,
        })
    }
}

pub struct ForkDatabaseSyntax<'a> {
    pub source: &'a [u8],
    pub destination: &'a [u8],
}

impl Node {
    pub fn fork_database(&self) -> Option<ForkDatabaseSyntax<'_>> {
        (self.kind == Kind::ForkDatabase).then(|| ForkDatabaseSyntax {
            source: fork_source(self).as_text(),
            destination: fork_destination(self).as_text(),
        })
    }
}

pub(crate) fn fork_source(node: &Node) -> &Node {
    &node.children[1]
}
pub(crate) fn fork_destination(node: &Node) -> &Node {
    &node.children[0]
}
pub enum TableMergeStrategy {
    Fail,
    Theirs,
    Ours,
}

pub enum TableComparisonKind {
    Diff,
    Merge(TableMergeStrategy),
}

pub struct TableComparisonSyntax<'a> {
    pub incoming: TableNameSyntax<'a>,
    pub current: TableNameSyntax<'a>,
    pub kind: TableComparisonKind,
}

impl Node {
    pub fn table_comparison(&self) -> Option<TableComparisonSyntax<'_>> {
        let kind = match self.kind {
            Kind::MergeTable => TableComparisonKind::Merge(match self.value {
                0 => TableMergeStrategy::Fail,
                1 => TableMergeStrategy::Theirs,
                2 => TableMergeStrategy::Ours,
                _ => unreachable!(),
            }),
            Kind::DiffTable => TableComparisonKind::Diff,
            _ => return None,
        };
        Some(TableComparisonSyntax {
            incoming: TableNameSyntax::from_relation(&self.children[0]),
            current: TableNameSyntax::from_relation(&self.children[1]),
            kind,
        })
    }
}

pub struct TableRenameSyntax<'a>(&'a [Node]);

impl TableRenameSyntax<'_> {
    pub fn pairs(&self) -> impl Iterator<Item = (TableNameSyntax<'_>, TableNameSyntax<'_>)> {
        self.0.iter().map(|action| (
            TableNameSyntax::from_relation(rename_source(action)),
            TableNameSyntax::from_relation(rename_destination(action)),
        ))
    }
}

pub enum TableMutationSyntax<'a> {
    Drop {
        relations: &'a [Node],
        view: bool,
        temporary: bool,
        if_exists: bool,
    },
    Truncate {
        tables: Vec<(TableNameSyntax<'a>, bool)>,
        restart: bool,
        cascade: bool,
    },
    Rename(TableRenameSyntax<'a>),
    Optimize(&'a [Node]),
}

impl Node {
    pub fn table_mutation(&self) -> Option<TableMutationSyntax<'_>> {
        match self.kind {
            Kind::DropView | Kind::DropMaterializedView | Kind::DropTable => Some(TableMutationSyntax::Drop {
                relations: drop_relations(self),
                view: self.kind == Kind::DropView,
                temporary: self.kind == Kind::DropTable && drop_temporary(self),
                if_exists: drop_if_exists(self),
            }),
            Kind::TruncateTable => Some(TableMutationSyntax::Truncate {
                tables: self.children.iter().map(|n| (TableNameSyntax::from_relation(n), n.value != 0)).collect(),
                restart: self.value & 1 != 0,
                cascade: self.value & 2 != 0,
            }),
            Kind::OptimizeTable => Some(TableMutationSyntax::Optimize(optimize_relations(self))),
            Kind::RenameTables => Some(TableMutationSyntax::Rename(TableRenameSyntax(rename_actions(self)))),
            _ => None,
        }
    }
}

pub(crate) fn rename_actions(node: &Node) -> &[Node] {
    &node.children
}
pub(crate) fn rename_source(node: &Node) -> &Node {
    &node.children[0]
}
pub(crate) fn rename_destination(node: &Node) -> &Node {
    &node.children[1]
}
pub struct DropIndexSyntax<'a> {
    pub index: &'a Node,
    pub table: TableNameSyntax<'a>,
}

impl Node {
    pub fn drop_index(&self) -> Option<DropIndexSyntax<'_>> {
        (self.kind == Kind::DropIndex).then(|| DropIndexSyntax {
            index: drop_index_name(self),
            table: TableNameSyntax::from_relation(drop_index_relation(self)),
        })
    }
}

pub(crate) fn drop_index_name(node: &Node) -> &Node {
    &node.children[0]
}
pub(crate) fn drop_index_relation(node: &Node) -> &Node {
    &node.children[1]
}
fn alter_table_relation(node: &Node) -> &Node {
    &node.children[0]
}
pub struct AlterTableSyntax<'a> {
    pub only: bool,
    pub if_exists: bool,
    pub name: TableNameSyntax<'a>,
    pub actions: &'a [Node],
    pub hints: &'a [Node],
}

impl Node {
    pub fn alter_table(&self) -> Option<AlterTableSyntax<'_>> {
        (self.kind == Kind::AlterTable).then(|| AlterTableSyntax {
            only: self.value != 0,
            name: TableNameSyntax::from_relation(alter_table_relation(self)),
            actions: alter_table_actions(self),
            if_exists: self.children[2].kind == Kind::IfExists,
            hints: crate::query::query_hints(self),
        })
    }
}

fn alter_table_actions(node: &Node) -> &[Node] {
    &node.children[1].children
}
pub enum AlterColumnDeclarationSyntax<'a> {
    Add { definitions: &'a [Node], json_storage: Option<&'a Node>, if_not_exists: bool },
    Modify(&'a [Node]),
    Change { original: &'a Node, definition: &'a Node },
}

impl Node {
    pub fn alter_column_declarations(&self) -> Option<AlterColumnDeclarationSyntax<'_>> {
        use AlterColumnDeclarationSyntax::*;
        match (self.kind, self.children.as_slice()) {
            (Kind::ColumnAdd, [definitions @ .., storage]) if storage.kind == Kind::JsonStorage => {
                Some(Add { definitions, json_storage: Some(storage), if_not_exists: self.value != 0 })
            }
            (Kind::ColumnAdd, definitions) => Some(Add { definitions, json_storage: None, if_not_exists: self.value != 0 }),
            (Kind::ColumnModify, definitions) => Some(Modify(definitions)),
            (Kind::ColumnChange, [original, definition]) => Some(Change { original, definition }),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
pub enum IdentityChange<'a> {
    Add(&'a Node),
    Set(&'a Node),
    Drop { if_exists: bool },
}

pub enum AlterColumnMutationSyntax<'a> {
    Identity { column: &'a Node, change: IdentityChange<'a> },
    Drop { column: &'a Node, cascade: bool, if_exists: bool },
    Rename { original: &'a Node, replacement: &'a Node },
    NotNull { column: &'a Node, enabled: bool },
    Type { column: &'a Node, data_type: &'a Node, collation: Option<&'a Node>, using: Option<&'a Node> },
    Default { column: &'a Node, value: Option<&'a Node> },
    Generation { column: &'a Node, expression: Option<&'a Node>, if_exists: bool },
    Force,
}

impl Node {
    pub fn alter_column_mutation(&self) -> Option<AlterColumnMutationSyntax<'_>> {
        use AlterColumnMutationSyntax::*;
        match (self.kind, self.children.as_slice()) {
            (Kind::ColumnDrop, [column]) => Some(Drop { column, cascade: self.drop_cascade(), if_exists: self.value & 1 != 0 }),
            (Kind::ColumnRename, [original, replacement]) => Some(Rename { original, replacement }),
            (Kind::ColumnAlter, [column]) => Some(NotNull { column, enabled: self.value == 1 }),
            (Kind::ColumnAlter, [column, data_type, clauses @ ..]) if self.value == 1 => {
                let collation = clauses.first().filter(|c| c.kind == Kind::Collation);
                let using = &clauses[usize::from(collation.is_some())..];
                (using.len() <= 1).then(|| Type { column, data_type, collation, using: using.first() })
            }
            (Kind::ColumnAlter, [column, value]) if value.kind == Kind::IdentityColumn =>
                Some(Identity { column, change: IdentityChange::Add(value) }),
            (Kind::ColumnAlter, [column, value]) if value.kind == Kind::IdentitySettings =>
                Some(Identity { column, change: IdentityChange::Set(value) }),
            (Kind::ColumnAlter, [column, value]) if value.kind == Kind::IdentityDrop =>
                Some(Identity { column, change: IdentityChange::Drop { if_exists: value.value != 0 } }),
            (Kind::ColumnAlter, [column, value]) if value.kind == Kind::GeneratedColumn =>
                Some(Generation { column, expression: value.children.first(), if_exists: value.value != 0 }),
            (Kind::ColumnAlter, [column, value]) => Some(Default {
                column,
                value: (value.kind == Kind::ColumnDefault).then_some(value),
            }),
            (Kind::TableForce, []) => Some(Force),
            _ => None,
        }
    }
}
pub enum AlterConstraintSyntax<'a> {
    NotValid(usize),
    Rename(&'a [u8], &'a [u8]),
    AddCheck(CheckConstraintSyntax<'a>),
    Validate(&'a [u8]),
    Properties {
        name: &'a [u8],
        timing: Option<ConstraintTiming>,
        enforced: Option<bool>,
        conflict: Option<(usize, &'static str)>,
    },
    Inheritance(&'a [u8], bool),
    AddForeignKey(ForeignKeySyntax<'a>),
    DropChecks(&'a [Node]),
    DropForeignKey(&'a [u8]),
    DropNamed { name: &'a [u8], if_exists: bool },
    SetEnforcement { name: &'a [u8], check_only: bool, enforced: bool },
}

impl Node {
    pub fn domain_default(&self) -> Option<&Self> {
        (self.kind == Kind::ColumnDefault).then(|| self.children.first()).flatten()
    }

    pub fn not_null_column(&self) -> Option<&[u8]> {
        (self.kind == Kind::NotNull).then(|| self.children.first().map(Node::as_text)).flatten()
    }

    pub fn not_null_no_inherit(&self) -> bool {
        self.kind == Kind::NotNull && self.value & 1 != 0
    }

    pub fn not_null_not_valid(&self) -> bool {
        self.kind == Kind::NotNull && self.value & 2 != 0
    }

    pub fn alter_inheritance(&self) -> Option<(TableNameSyntax<'_>, bool)> {
        (self.kind == Kind::PgInheritance)
            .then(|| (TableNameSyntax::from_relation(&self.children[0]), self.value != 0))
    }

    pub fn alter_constraint(&self) -> Option<AlterConstraintSyntax<'_>> {
        use AlterConstraintSyntax::*;
        match (self.kind, self.children.as_slice()) {
            (Kind::RenameConstraint, [src, dest]) => Some(Rename(src.as_text(), dest.as_text())),
            (Kind::ConstraintInheritance, [name]) => Some(Inheritance(name.as_text(), self.value != 0)),
            (Kind::AlterConstraintProperties, []) => Some(NotValid(self.span().start)),
            (Kind::AlterConstraintProperties, nodes) => {
                let properties = ConstraintProperties::parse(nodes, true);
                Some(Properties {
                    name: self.as_text(),
                    timing: properties.timing,
                    enforced: properties.enforced,
                    conflict: properties.conflict,
                })
            }
            (Kind::ValidateConstraint, [name]) => Some(Validate(name.as_text())),
            (Kind::CheckConstraint, _) => self.check_constraint().map(AddCheck),
            (Kind::ForeignKey, _) => self.foreign_key().map(AddForeignKey),
            (Kind::CheckConstraintDrop, names) => Some(DropChecks(names)),
            (Kind::ForeignKeyDrop, [name]) => Some(DropForeignKey(name.as_text())),
            (Kind::DropConstraint, [name]) => Some(DropNamed { name: name.as_text(), if_exists: self.value & 1 != 0 }),
            (Kind::AlterCheckConstraint, [name, state]) => Some(SetEnforcement {
                name: name.as_text(),
                check_only: self.value != 0,
                enforced: state.kind == Kind::Enforced,
            }),
            _ => None,
        }
    }
}
pub enum AlterPartitionSyntax<'a> {
    Repartition(&'a Node),
    Add(&'a [Node]),
    AddSubpartition { parent: &'a [u8], elements: &'a [Node] },
    Remove { names: &'a [Node], subpartition: bool, truncate: bool },
    Exchange { name: &'a [u8], table: TableNameSyntax<'a> },
}

impl Node {
    pub fn alter_partition_action(&self) -> Option<AlterPartitionSyntax<'_>> {
        use AlterPartitionSyntax::*;
        Some(match self.kind {
            Kind::Repartition => Repartition(&self.children[0]),
            Kind::PartitionAdd => Add(&self.children),
            Kind::SubpartitionAdd => AddSubpartition {
                parent: crate::query::relation_name(&self.children[0]).as_text(),
                elements: &self.children[1].children,
            },
            Kind::PartitionDrop | Kind::PartitionTruncate | Kind::SubpartitionDrop
            | Kind::SubpartitionTruncate => Remove {
                names: &self.children[0].children,
                subpartition: matches!(self.kind, Kind::SubpartitionDrop | Kind::SubpartitionTruncate),
                truncate: matches!(self.kind, Kind::PartitionTruncate | Kind::SubpartitionTruncate),
            },
            Kind::PartitionExchange => Exchange {
                name: self.children[0].as_text(),
                table: TableNameSyntax::from_relation(&self.children[1]),
            },
            _ => return None,
        })
    }
}
pub enum AlterTableOptionSyntax<'a> {
    Rename { to: TableNameSyntax<'a>, index: bool },
    Options(&'a [Node]),
    Convert { charset: &'a [u8], collation: Option<&'a [u8]> },
}

impl Node {
    pub fn alter_table_option(&self) -> Option<AlterTableOptionSyntax<'_>> {
        use AlterTableOptionSyntax::*;
        match (self.kind, self.children.as_slice()) {
            (Kind::TableRename, [relation]) => Some(Rename { to: TableNameSyntax::from_relation(relation), index: self.value != 0 }),
            (Kind::TableOptions, options) => Some(Options(options)),
            (Kind::ConvertTableCharset, [charset, collation]) => Some(Convert {
                charset: charset.as_text(),
                collation: (collation.kind != Kind::Missing).then(|| collation.as_text()),
            }),
            _ => None,
        }
    }
}

pub(crate) fn optimize_relations(node: &Node) -> &[Node] {
    &node.children[0].children
}
impl Node {
    pub fn support_object(&self) -> Option<SupportSyntax<'_>> {
        let command = match self.kind {
            Kind::PgSupportCreate if self.as_text() == b"aggregate" => SupportCommand::Aggregate(
                self.children[1..].iter().map(|option| (option.as_text(), &option.children[0])).collect(),
                self.children[1..].iter().filter(|opt| matches!(opt.as_text(),
                    b"argument" | b"variadic" | b"ordered" | b"ordered_variadic"))
                    .map(|arg| arg.children.get(1).map(Node::as_text).unwrap_or_default()).collect(),
            ),
            Kind::PgSupportCreate if self.as_text() == b"conversion" => SupportCommand::Conversion {
                from: self.children[1].as_text(), to: self.children[2].as_text(),
                proc: TableNameSyntax::from_relation(&self.children[3]),
            },
            Kind::PgSupportCreate => SupportCommand::TextSearch(self.children[1..].iter().map(|n| {
                (n.as_text(), TableNameSyntax::from_relation(&n.children[0]))
            }).collect()),
            Kind::PgAggregateComment => SupportCommand::CommentAggregate(
                self.children[2..].iter().map(|arg| (arg.as_text(), &arg.children[0])).collect(),
                (self.children[1].kind != Kind::Missing).then(|| self.children[1].as_text()),
            ),
            Kind::PgSupportMove if self.as_text() == b"aggregate" => SupportCommand::RenameAggregate(
                self.children[2..].iter().map(|arg| (arg.as_text(), &arg.children[0])).collect(),
                self.children[1].as_text(),
            ),
            Kind::PgSupportMove => SupportCommand::Move(self.children[1].as_text()),
            Kind::PgSupportDrop => SupportCommand::Drop { cascade: self.value & 2 != 0, if_exists: self.value & 4 != 0 },
            _ => return None,
        };
        Some(SupportSyntax { kind: self.as_text(), name: TableNameSyntax::from_relation(&self.children[0]), command })
    }

    pub fn view_rule(&self) -> Option<ViewRuleSyntax<'_>> {
        let [view, action, condition, output] = self.children.as_slice() else { return None };
        (self.kind == Kind::PgViewRule).then(|| ViewRuleSyntax {
            name: self.as_text(), view: TableNameSyntax::from_relation(view),
            replace: self.value & 8 != 0, select: self.value & 4 != 0, instead: self.value & 1 != 0, table_update: self.value & 2 != 0, action,
            condition: (condition.kind != Kind::Missing).then_some(condition),
            output: &output.children,
        })
    }

    pub fn statement_rule(&self) -> Option<StatementRuleSyntax<'_>> {
        if self.kind != Kind::PgRule || self.value & 32 == 0 { return None; }
        let [target, filter, actions @ ..] = self.children.as_slice() else { return None };
        Some(StatementRuleSyntax {
            replace: self.value & 2 != 0,
            name: self.as_text(),
            relation: TableNameSyntax::from_relation(&target.children[0]),
            event: target.kind,
            instead: self.value & 1 != 0,
            condition: (filter.kind != Kind::Missing).then_some(filter),
            actions,
        })
    }

    pub fn rule_action_target(&self) -> Option<TableNameSyntax<'_>> {
        self.children.first().map(TableNameSyntax::from_relation)
    }

    pub fn delete_rule_column(&self) -> Option<&[u8]> {
        (self.kind == Kind::PgRule && self.value & 16 != 0).then(|| self.children[2].as_text())
    }

    pub fn rule_values(&self) -> &[Node] {
        if self.delete_rule_column().is_some() { return &self.children[3..]; }
        if self.value & 8 != 0 {
            &self.children[1..]
        } else {
            self.children.get(2..).unwrap_or_default()
        }
    }

    pub fn row_rule(&self) -> bool {
        self.kind == Kind::PgRule && self.value & 4 != 0
    }

    pub fn rule_cascade(&self) -> bool {
        self.kind == Kind::PgRule && self.children.len() == 1 && self.value & 64 != 0
    }

    pub fn pg_rule(&self) -> Option<(TableNameSyntax<'_>, Option<TableNameSyntax<'_>>, bool, bool)> {
        (self.kind == Kind::PgRule).then(|| (
            TableNameSyntax::from_relation(&self.children[0]),
            self.children.get(1).filter(|_| self.value & 8 == 0).map(TableNameSyntax::from_relation),
            self.value & 1 != 0, self.value & 2 != 0,
        ))
    }

    pub fn pg_maintenance(&self) -> Option<(Option<TableNameSyntax<'_>>, bool, bool, bool, &[Node])> {
        (self.kind == Kind::PgMaintenance).then(|| (
            self.children.first().filter(|n| n.kind != Kind::Missing).map(TableNameSyntax::from_relation),
            self.value & 1 != 0, self.value & 2 != 0, self.value & 4 != 0, &self.children[1..],
        ))
    }

    pub fn analyze_table(&self) -> Option<AnalyzeDefinition<'_>> {
        (self.kind == Kind::Analyze).then(|| analyze_definition(self))
    }

    pub fn histogram_bucket_count(&self) -> Option<u64> {
        (self.kind == Kind::Int).then_some(self.value)
    }
}

pub(crate) fn analyze_definition(node: &Node) -> AnalyzeDefinition<'_> {
    let buckets = child(node, Kind::StatsBucketCount);
    AnalyzeDefinition {
        action: match node.value {
            0 => AnalyzeAction::Gather,
            1 => AnalyzeAction::UpdateHistogram,
            2 => AnalyzeAction::DropHistogram,
            _ => unreachable!(),
        },
        relations: list(node, Kind::TableList),
        columns: list(node, Kind::ColumnList),
        bucket_count: buckets.map_or(&[], |buckets| buckets.children.as_slice()),
    }
}
pub(crate) fn purge_relation(node: &Node) -> &Node {
    &node.children[0]
}

/// Syntax operands for commands targeting a database in the recycle bin.
pub enum DatabaseRecycleSyntax<'a> {
    Restore {
        source: &'a Node,
        target: Option<&'a Node>,
    },
    Purge {
        database: &'a Node,
    },
}

impl Node {
    pub fn database_recycle(&self) -> Option<DatabaseRecycleSyntax<'_>> {
        match self.kind {
            Kind::RestoreDatabase => Some(DatabaseRecycleSyntax::Restore {
                source: &self.children[0],
                target: self.children.get(1),
            }),
            Kind::PurgeDatabase => Some(DatabaseRecycleSyntax::Purge {
                database: &self.children[0],
            }),
            _ => None,
        }
    }
}

pub enum RecycleObjectSyntax<'a> {
    Restore { source: TableNameSyntax<'a>, target: Option<TableNameSyntax<'a>> },
    Purge { name: TableNameSyntax<'a>, index: bool },
    PurgeAll,
}

impl Node {
    pub fn recycle_object(&self) -> Option<RecycleObjectSyntax<'_>> {
        match self.kind {
            Kind::RestoreTable => Some(RecycleObjectSyntax::Restore {
                source: TableNameSyntax::from_relation(restore_table_source(self)),
                target: restore_table_has_target(self)
                    .then(|| TableNameSyntax::from_relation(restore_table_target(self))),
            }),
            Kind::PurgeTable | Kind::PurgeIndex => Some(RecycleObjectSyntax::Purge {
                name: TableNameSyntax::from_relation(purge_relation(self)),
                index: self.kind == Kind::PurgeIndex,
            }),
            Kind::PurgeRecyclebin => Some(RecycleObjectSyntax::PurgeAll),
            _ => None,
        }
    }
}

pub(crate) fn restore_table_source(node: &Node) -> &Node {
    &node.children[0]
}
pub(crate) fn restore_table_has_target(node: &Node) -> bool {
    node.children.len() > 1
}
pub(crate) fn restore_table_target(node: &Node) -> &Node {
    &node.children[1]
}

pub enum AlterIndexSyntax<'a> {
    Drop(&'a [u8]),
    Rename { original: &'a [u8], replacement: &'a [u8] },
    Visibility { name: &'a [u8], visible: bool },
    Parallel { name: &'a [u8], degree: u64 },
    AddPrimary(&'a [Node], Option<&'a [u8]>, &'a [Node]),
    DropPrimary,
}

impl Node {
    pub fn alter_index(&self) -> Option<AlterIndexSyntax<'_>> {
        use AlterIndexSyntax::*;
        match (self.kind, self.children.as_slice()) {
            (Kind::IndexDrop, [name]) => Some(Drop(name.as_text())),
            (Kind::IndexRename, [original, replacement]) => Some(Rename {
                original: original.as_text(),
                replacement: replacement.as_text(),
            }),
            (Kind::IndexVisibility, [name]) => Some(Visibility {
                name: name.as_text(),
                visible: self.index_visible(),
            }),
            (Kind::IndexParallel, [name, degree]) => Some(Parallel {
                name: name.as_text(),
                degree: degree.value,
            }),
            (Kind::PrimaryKey, [columns, options, name, ..]) if options.children.is_empty() =>
                Some(AddPrimary(&columns.children, (name.kind != Kind::Missing).then(|| name.as_text()), list(self, Kind::IndexInclude))),
            (Kind::PrimaryKeyDrop, []) => Some(DropPrimary),
            _ => None,
        }
    }
}

fn index_column_has_direction(node: &Node) -> bool {
    node.children[2].kind != Kind::Missing
}
pub(crate) fn primary_key_has_comment(node: &Node) -> bool {
    node.children
        .get(2)
        .is_some_and(|value| value.kind != Kind::Missing)
}
pub(crate) fn primary_key_comment(node: &Node) -> &Node {
    &node.children[2]
}

pub struct CastSyntax<'a> {
    pub source: &'a Node,
    pub target: &'a Node,
    pub action: CastAction<'a>,
}

pub enum CastAction<'a> {
    WithoutRoutine { binary: bool, context: sql_types::postgres::routines::Coercion },
    Create {
        function: TableNameSyntax<'a>,
        signature: Option<&'a [Node]>,
        context: sql_types::postgres::routines::Coercion,
    },
    Drop { if_exists: bool },
}

pub struct OperatorSyntax<'a> {
    pub name: TableNameSyntax<'a>,
    pub left: Option<&'a Node>,
    pub right: &'a Node,
    pub action: OperatorAction<'a>,
}

pub enum OperatorAction<'a> {
    Create { function: TableNameSyntax<'a>, commutes: bool, merges: bool, restrict: Option<TableNameSyntax<'a>>, negator: Option<TableNameSyntax<'a>> },
    Transfer(&'a [u8]),
    Drop { if_exists: bool },
}

pub struct OperatorClassSyntax<'a> {
    pub name: TableNameSyntax<'a>,
    pub method: &'a [u8],
    pub action: OperatorClassAction<'a>,
}

pub enum OperatorClassAction<'a> {
    CreateFamily,
    AddMembers(Vec<MemberSyntax<'a>>),
    DropOperator { number: u64, left: &'a Node, right: &'a Node },
    Create { input: &'a Node, family: Option<TableNameSyntax<'a>>, default: bool, members: Vec<MemberSyntax<'a>> },
    Transfer { family: bool, dest: &'a [u8] },
    Drop { family: bool, if_exists: bool },
}

pub struct MemberSyntax<'a> {
    pub pair: Option<(&'a Node, &'a Node)>,
    pub number: u64,
    pub left: &'a Node,
    pub right: &'a Node,
    pub object: MemberObject<'a>,
}

pub enum MemberObject<'a> {
    Operator(TableNameSyntax<'a>),
    Function(TableNameSyntax<'a>),
}

pub enum RoleSpec<'a> {
    Named(&'a str),
    Current,
    Session,
}

#[derive(Default)]
pub struct RoleDefinition<'a> {
    pub sysid: bool,
    pub connection_limit: Option<i32>,
    pub login: Option<bool>,
    pub inherit: Option<bool>,
    pub superuser: Option<bool>,
    pub createrole: Option<bool>,
    pub createdb: Option<bool>,
    pub replication: Option<bool>,
    pub bypassrls: Option<bool>,
    pub password: Option<Option<&'a str>>,
    pub admins: Vec<&'a str>,
    pub members: Vec<&'a str>,
    pub parents: Vec<&'a str>,
}

pub struct RoleMembership<'a> {
    pub grant: bool,
    pub group: bool,
    pub cascade: bool,
    pub roles: Vec<&'a str>,
    pub members: Vec<&'a str>,
    pub grantor: Option<RoleSpec<'a>>,
    pub admin: Option<bool>,
    pub inherit: Option<bool>,
    pub set: Option<bool>,
}

impl Node {
    fn role_spec(&self) -> Option<RoleSpec<'_>> {
        match self.kind {
            Kind::Ident => Some(RoleSpec::Named(self.text.as_str())),
            Kind::CurrentUser => Some(RoleSpec::Current),
            Kind::PgSetAuthorization => Some(RoleSpec::Session),
            _ => None,
        }
    }

    pub fn database_rename(&self) -> Option<(&str, &str)> {
        let [name, dest] = self.children.as_slice() else { return None };
        (self.kind == Kind::PgDatabaseRename).then_some((name.text.as_str(), dest.text.as_str()))
    }

    pub fn database_limit(&self) -> Option<(&str, i32)> {
        let [name] = self.children.as_slice() else { return None };
        (self.kind == Kind::PgDatabaseLimit).then_some((name.text.as_str(), self.value as i32))
    }

    pub fn database_owner(&self) -> Option<(&str, RoleSpec<'_>)> {
        let [name, owner] = self.children.as_slice() else { return None };
        (self.kind == Kind::PgDatabaseOwner).then_some((name.text.as_str(), owner.role_spec()?))
    }

    pub fn owned_roles(&self) -> Option<(Vec<RoleSpec<'_>>, Option<RoleSpec<'_>>)> {
        let (roles, to) = match self.kind {
            Kind::PgDropOwned => (self, None),
            Kind::PgReassignOwned => {
                let [roles, target] = self.children.as_slice() else { return None };
                (roles, Some(target.role_spec()?))
            }
            _ => return None,
        };
        Some((roles.children.iter().map(Node::role_spec).collect::<Option<_>>()?, to))
    }

    pub fn role_names(&self) -> Vec<&str> {
        self.children.iter().map(|n| n.text.as_str()).collect()
    }

    pub fn role_definition(&self) -> Option<RoleDefinition<'_>> {
        let mut syntax = RoleDefinition::default();
        for item in &self.children {
            match item.kind {
                Kind::Password => {
                    let password = item.children.first().map(|node| std::str::from_utf8(node.as_text())).transpose().ok()?;
                    if syntax.password.replace(password).is_some() { return None; }
                }
                Kind::Privilege if item.text.as_str() == "sysid" => syntax.sysid = true,
                Kind::Privilege if item.text.as_str() == "connection limit" => {
                    if syntax.connection_limit.replace(item.value as i32).is_some() { return None; }
                }
                Kind::Roles => syntax.admins.extend(item.role_names()),
                Kind::Users => syntax.members.extend(item.role_names()),
                Kind::ListedRoles => syntax.parents.extend(item.role_names()),
                Kind::Privilege => {
                    let field = match item.text.as_str() {
                        "login" => &mut syntax.login,
                        "inherit" => &mut syntax.inherit,
                        "superuser" => &mut syntax.superuser,
                        "createrole" => &mut syntax.createrole,
                        "createdb" => &mut syntax.createdb,
                        "replication" => &mut syntax.replication,
                        "bypassrls" => &mut syntax.bypassrls,
                        _ => return None,
                    };
                    if field.replace(item.value != 0).is_some() { return None; }
                }
                _ => return None,
            }
        }
        if self.kind == Kind::PgCreateUser {
            syntax.login.get_or_insert(true);
        }
        Some(syntax)
    }

    pub fn pg_role_membership(&self) -> Option<RoleMembership<'_>> {
        if !matches!(self.kind, Kind::PgGrantMembers | Kind::PgRevokeMembers) {
            return None;
        }
        let [roles, members, options, by] = self.children.as_slice() else { return None };
        let mut syntax = RoleMembership {
            grant: self.kind == Kind::PgGrantMembers,
            group: self.value & 1 != 0,
            cascade: self.value & 2 != 0,
            roles: roles.role_names(),
            members: members.role_names(),
            grantor: by.role_spec(),
            admin: None, inherit: None, set: None,
        };
        for item in &options.children {
            let field = match item.text.as_str() {
                "admin" => &mut syntax.admin,
                "inherit" => &mut syntax.inherit,
                "set" => &mut syntax.set,
                _ => return None,
            };
            if field.replace(item.value != 0).is_some() {
                return None;
            }
        }
        Some(syntax)
    }
}

pub struct FunctionReference<'a> {
    pub name: TableNameSyntax<'a>,
    // An omitted signature requires a unique name. Empty parentheses
    // explicitly identify a function with zero arguments.
    pub args: Option<Vec<&'a Node>>,
}

pub enum FunctionTargets<'a> {
    Named(Vec<FunctionReference<'a>>),
    InSchemas(Vec<&'a str>),
}

pub enum GrantTarget<'a> {
    Functions(RoutineTarget, FunctionTargets<'a>),
    Types { domain: bool, names: Vec<TableNameSyntax<'a>> },
    Relations { sequence: bool, schemas: Vec<&'a str>, names: Vec<TableNameSyntax<'a>> },
    Scope { kind: &'a str, names: Vec<&'a str> },
    Defaults { kind: &'a str, owners: Vec<RoleSpec<'a>>, schemas: Vec<&'a str> },
}

pub struct RelationPrivileges<'a> {
    pub grant: bool,
    pub grant_option: bool,
    pub cascade: bool,
    pub target: GrantTarget<'a>,
    pub grantor: Option<RoleSpec<'a>>,
    pub privileges: Vec<&'a str>,
    pub column_privileges: Vec<(&'a str, Vec<&'a str>)>,
    pub grantees: Vec<&'a str>,
}

impl Node {
    fn function_reference(&self) -> FunctionReference<'_> {
        let args = &self.children[1];
        FunctionReference {
            name: TableNameSyntax::from_relation(&self.children[0]),
            args: (args.kind != Kind::Missing).then(||
                args.children.iter().filter(|arg| arg.value != 1).map(|arg| &arg.children[0]).collect()),
        }
    }

    pub fn function_comment(&self) -> Option<(FunctionReference<'_>, Option<&[u8]>)> {
        if self.kind != Kind::CommentFunction { return None; }
        let text = &self.children[1];
        Some((self.children[0].function_reference(), (text.kind != Kind::Missing).then(|| text.as_text())))
    }

    pub fn relation_privileges(&self) -> Option<RelationPrivileges<'_>> {
        if !matches!(self.kind, Kind::PgGrant | Kind::PgRevoke) { return None; }
        let [rights, objects, users, by] = self.children.as_slice() else { return None };
        let kind = objects.text.as_str();
        let target = if objects.kind == Kind::PgDefaultPrivileges {
            let mut owners = Vec::new();
            let mut schemas = Vec::new();
            for option in &objects.children {
                match option.kind {
                    Kind::TableList if schemas.is_empty() => schemas = option.role_names(),
                    Kind::Roles if owners.is_empty() => {
                        owners = option.children.iter().map(Node::role_spec).collect::<Option<_>>()?;
                    }
                    _ => return None,
                }
            }
            GrantTarget::Defaults { kind, owners, schemas }
        } else if matches!(kind, "function" | "routine" | "procedure" | "functions" | "procedures" | "routines") {
            let label = match kind {
                "procedure" | "procedures" => RoutineTarget::Procedure,
                "routine" | "routines" => RoutineTarget::Routine,
                _ => RoutineTarget::Function,
            };
            if kind.ends_with('s') {
                GrantTarget::Functions(label, FunctionTargets::InSchemas(objects.role_names()))
            } else {
                GrantTarget::Functions(label, FunctionTargets::Named(objects.children.iter().map(Node::function_reference).collect()))
            }
        } else if matches!(kind, "schema" | "database" | "large object" | "language") {
            GrantTarget::Scope { kind, names: objects.role_names() }
        } else if matches!(kind, "type" | "domain") {
            GrantTarget::Types {
                domain: kind == "domain",
                names: objects.children.iter().map(TableNameSyntax::from_relation).collect(),
            }
        } else if matches!(kind, "tables" | "sequences") {
            GrantTarget::Relations {
                sequence: kind == "sequences", schemas: objects.role_names(), names: Vec::new(),
            }
        } else {
            GrantTarget::Relations {
                schemas: Vec::new(),
                sequence: matches!(kind, "sequence" | "sequences"),
                names: objects.children.iter().map(TableNameSyntax::from_relation).collect(),
            }
        };
        Some(RelationPrivileges {
            grant: self.kind == Kind::PgGrant,
            grant_option: users.value & 1 != 0,
            cascade: users.value & 2 != 0,
            grantor: by.role_spec(),
            target,
            privileges: rights.children.iter().filter(|n| n.children.is_empty()).map(|n| n.text.as_str()).collect(),
            column_privileges: rights.children.iter().filter(|n| !n.children.is_empty())
                .map(|n| (n.text.as_str(), n.role_names())).collect(),
            grantees: users.children.iter().map(|n| {
                if n.value == 0 && n.text.as_str() == "public" { "" } else { n.text.as_str() }
            }).collect(),
        })
    }
}

pub enum CommentTarget<'a> {
    Role,
    Domain,
    Table,
    View,
    Sequence,
    Column(&'a str),
    Index,
    Trigger(&'a str),
    Constraint(&'a str),
    DomainConstraint(&'a str),
}

impl Node {
    pub fn relation_comment(&self) -> Option<(TableNameSyntax<'_>, CommentTarget<'_>, Option<&[u8]>)> {
        if self.kind != Kind::CommentRelation { return None; }
        let mut nodes = self.children.iter();
        let owner = TableNameSyntax::from_relation(nodes.next()?);
        let target = match self.value {
            0 => CommentTarget::Table,
            6 => CommentTarget::View,
            7 => CommentTarget::Trigger(std::str::from_utf8(nodes.next()?.as_text()).ok()?),
            4 => CommentTarget::Sequence,
            1 => CommentTarget::Column(std::str::from_utf8(nodes.next()?.as_text()).ok()?),
            2 => CommentTarget::Index,
            8 => CommentTarget::Domain,
            9 => CommentTarget::Role,
            5 => CommentTarget::DomainConstraint(std::str::from_utf8(nodes.next()?.as_text()).ok()?),
            3 => CommentTarget::Constraint(std::str::from_utf8(nodes.next()?.as_text()).ok()?),
            _ => return None,
        };
        Some((owner, target, nodes.next().map(Node::as_text)))
    }

    pub fn cast_ddl(&self) -> Option<CastSyntax<'_>> {
        let action = match self.kind {
            Kind::CreateCast if self.children.len() == 2 => CastAction::WithoutRoutine { binary: self.value & 4 != 0, context: match self.value & 3 {
                0 => sql_types::postgres::routines::Coercion::Explicit,
                1 => sql_types::postgres::routines::Coercion::Assignment,
                2 => sql_types::postgres::routines::Coercion::Implicit,
                _ => return None,
            }},
            Kind::CreateCast => CastAction::Create {
                function: TableNameSyntax::from_relation(&self.children[2]),
                signature: self.children.get(3).map(|args| args.children.as_slice()),
                context: match self.value {
                    0 => sql_types::postgres::routines::Coercion::Explicit,
                    1 => sql_types::postgres::routines::Coercion::Assignment,
                    2 => sql_types::postgres::routines::Coercion::Implicit,
                    _ => return None,
                },
            },
            Kind::DropCast => CastAction::Drop { if_exists: self.children.len() == 3 },
            _ => return None,
        };
        Some(CastSyntax { source: &self.children[0], target: &self.children[1], action })
    }

    pub fn binary_operator_ddl(&self) -> Option<OperatorSyntax<'_>> {
        let action = match self.kind {
            Kind::CreateOperator => OperatorAction::Create {
                function: TableNameSyntax::from_relation(&self.children[3]),
                commutes: self.value & 1 != 0,
                merges: self.value & 2 != 0,
                restrict: self.children.get(5).filter(|n| n.kind != Kind::Missing).map(TableNameSyntax::from_relation),
                negator: self.children.get(4).filter(|n| n.kind != Kind::Missing).map(TableNameSyntax::from_relation),
            },
            Kind::TransferOperator => OperatorAction::Transfer(self.children[3].as_text()),
            Kind::DropOperator => OperatorAction::Drop { if_exists: self.value & 4 != 0 },
            _ => return None,
        };
        Some(OperatorSyntax { name: TableNameSyntax::from_relation(&self.children[0]),
            left: (self.children[1].kind != Kind::Missing).then_some(&self.children[1]), right: &self.children[2], action })
    }

    pub fn operator_class<'a>(&'a self) -> Option<OperatorClassSyntax<'a>> {
        let member = |m: &'a Node| {
            let (object, types) = if m.kind == Kind::OperatorMember {
                (MemberObject::Operator(TableNameSyntax::from_relation(&m.children[0])), &m.children[1..])
            } else {
                (MemberObject::Function(TableNameSyntax::from_relation(&m.children[2])), &m.children[..2])
            };
            MemberSyntax { number: m.value, object,
                pair: m.children.get(3).zip(m.children.get(4)),
                left: types.first().unwrap_or(&self.children[2]),
                right: types.get(1).unwrap_or(&self.children[2]) }
        };
        let action = match self.kind {
            Kind::CreateOperatorFamily => OperatorClassAction::CreateFamily,
            Kind::AddOperatorFamily => OperatorClassAction::AddMembers(self.children[2..].iter().map(member).collect()),
            Kind::DropFamilyOperator => OperatorClassAction::DropOperator {
                number: self.value, left: &self.children[2], right: &self.children[3],
            },
            Kind::CreateOperatorClass => OperatorClassAction::Create {
                input: &self.children[2],
                family: (self.children[3].kind != Kind::Missing).then(|| TableNameSyntax::from_relation(&self.children[3])),
                default: self.value != 0,
                members: self.children[4..].iter().map(member).collect(),
            },
            Kind::TransferOperatorClass | Kind::TransferOperatorFamily => OperatorClassAction::Transfer {
                family: self.kind == Kind::TransferOperatorFamily, dest: self.children[2].as_text(),
            },
            Kind::DropOperatorClass | Kind::DropOperatorFamily => OperatorClassAction::Drop {
                family: self.kind == Kind::DropOperatorFamily,
                if_exists: self.children.len() > 2,
            },
            _ => return None,
        };
        Some(OperatorClassSyntax {
            name: TableNameSyntax::from_relation(&self.children[0]),
            method: self.children[1].as_text(),
            action,
        })
    }
}

#[derive(Clone, Copy)]
pub enum PartitionAction<'a> {
    Attach(&'a Node),
    Detach,
    Concurrent,
    Finalize,
}

pub enum PolicyAction<'a> {
    Enable(bool),
    Force(bool),
    Drop(&'a [u8]),
    Create { command: &'static str, permissive: bool, name: &'a [u8], roles: &'a [Node], using: Option<&'a Node>, check: Option<&'a Node> },
}

impl Node {
    pub fn row_security(&self) -> Option<(TableNameSyntax<'_>, PolicyAction<'_>)> {
        let action = match self.kind {
            Kind::RowSecurity if self.value >= 2 => PolicyAction::Force(self.value == 3),
            Kind::RowSecurity => PolicyAction::Enable(self.value != 0),
            Kind::DropPolicy => PolicyAction::Drop(self.children[1].as_text()),
            Kind::CreatePolicy => PolicyAction::Create {
                command: match self.value & 7 { 0 => "*", 1 => "r", 2 => "w", 3 => "a", 4 => "d", _ => return None },
                permissive: self.value & 8 == 0,
                name: self.children[1].as_text(), roles: &self.children[2].children,
                using: self.children.get(3).filter(|n| n.kind != Kind::Missing),
                check: self.children.get(4).filter(|n| n.kind != Kind::Missing),
            },
            _ => return None,
        };
        Some((TableNameSyntax::from_relation(&self.children[0]), action))
    }
}

pub enum TransitionName<'a> {
    Old(&'a [u8]),
    New(&'a [u8]),
    Row,
}

pub struct ConstraintTrigger<'a> {
    pub from: Option<TableNameSyntax<'a>>,
    pub timing: ConstraintTiming,
    pub conflict: Option<(usize, &'static str)>,
    pub unsupported: Option<(usize, &'static str)>,
}

pub enum TriggerBody<'a> {
    Block { language: &'a [u8], source: &'a [u8] },
    Native { library: &'a [u8], symbol: Option<&'a [u8]> },
}

pub enum StatementTrigger<'a> {
    Rename { name: &'a [u8], table: TableNameSyntax<'a>, dest: &'a [u8] },
    Function { name: TableNameSyntax<'a>, body: TriggerBody<'a>, replace: bool, definer: bool },
    Create { constraint: Option<ConstraintTrigger<'a>>, replace: bool, name: &'a [u8], table: TableNameSyntax<'a>, function: TableNameSyntax<'a>, event: i64, columns: &'a [Node], references: Vec<TransitionName<'a>>, condition: Option<(&'a [u8], &'a Node)>, arguments: &'a [Node] },
    Drop { name: &'a [u8], table: TableNameSyntax<'a>, if_exists: bool },
}

// The low seven bits carry PostgreSQL's tgtype event mask.
pub(crate) const TRIGGER_REPLACE: u64 = 1 << 7;

impl Node {
    pub fn trigger_mode(&self) -> Option<(sql_types::postgres::TriggerMode, Option<&[u8]>, bool)> {
        if self.kind != Kind::AlterTriggerMode { return None; }
        let mode = sql_types::postgres::TriggerMode::from_code(std::str::from_utf8(self.as_text()).ok()?)?;
        Some((mode, self.children.first().map(Node::as_text), self.value != 0))
    }

    pub fn inline_language(&self) -> Option<&[u8]> {
        debug_assert!(self.kind == Kind::PgDo);
        self.children.first().map(Node::as_text)
    }

    pub fn statement_trigger(&self) -> Option<StatementTrigger<'_>> {
        let relation = |i: usize| TableNameSyntax::from_relation(&self.children[i]);
        Some(match self.kind {
            Kind::CreateTriggerFunction => StatementTrigger::Function {
                name: relation(0), replace: self.value & 1 != 0, definer: self.value & 2 != 0,
                body: if self.value & 4 == 0 {
                    TriggerBody::Block { language: self.children[2].as_text(), source: self.children[1].as_text() }
                } else {
                    TriggerBody::Native { library: self.children[1].as_text(), symbol: self.children.get(2).map(Node::as_text) }
                },
            },
            Kind::CreateStatementTrigger => StatementTrigger::Create {
                name: self.children[0].as_text(), table: relation(1), function: relation(2),
                replace: self.value & TRIGGER_REPLACE != 0, event: (self.value & !TRIGGER_REPLACE) as i64,
                references: self.children[3].children.iter().map(|entry| match entry.value {
                    0 => TransitionName::Old(entry.as_text()),
                    1 => TransitionName::New(entry.as_text()),
                    _ => TransitionName::Row,
                }).collect(),
                columns: &self.children[4].children,
                condition: (self.children[5].kind == Kind::Where).then(|| (self.children[5].as_text(), &self.children[5].children[0])),
                constraint: (self.children[7].kind == Kind::ConstraintTiming).then(|| {
                    let nodes = &self.children[7].children;
                    let props = ConstraintProperties::parse(nodes, true);
                    ConstraintTrigger {
                        from: (self.children[6].kind != Kind::Missing).then(|| relation(6)),
                        timing: props.timing.unwrap_or_default(),
                        conflict: props.conflict,
                        unsupported: nodes.iter().find_map(|property| {
                            let name = match property.kind {
                                Kind::ConstraintNoInherit => "NO INHERIT",
                                Kind::ConstraintNotValid => "NOT VALID",
                                Kind::NotEnforced => "NOT ENFORCED",
                                _ => return None,
                            };
                            Some((property.span().start, name))
                        }),
                    }
                }),
                arguments: &self.children[8].children,
            },
            Kind::RenameTrigger => StatementTrigger::Rename {
                name: self.children[0].as_text(), table: relation(1), dest: self.children[2].as_text(),
            },
            Kind::DropStatementTrigger => StatementTrigger::Drop {
                name: self.children[0].as_text(), table: relation(1), if_exists: self.children.len() > 2,
            },
            _ => return None,
        })
    }
}

pub enum FunctionAlter<'a> {
    Rename(&'a str),
    Strict(bool),
    Volatility(FunctionVolatility),
    SetSchema(&'a [u8]),
    Owner(&'a [u8]),
    Security(bool),
}

pub struct FunctionSyntax<'a> {
    parameters: &'a [Node],
    pub target: RoutineTarget,
    pub omitted_signature: bool,
    pub alter: Option<FunctionAlter<'a>>,
    pub name: TableNameSyntax<'a>,
    pub args: Vec<(Option<&'a [u8]>, &'a Node)>,
    pub body: Option<SqlBodySyntax<'a>>,
    pub if_exists: bool,
}

impl<'a> FunctionSyntax<'a> {
    pub fn parameter_types(&self) -> impl Iterator<Item = (&'a Node, bool, bool)> {
        self.parameters.iter().map(|arg| (&arg.children[0], arg.value != 1, matches!(arg.value, 1 | 3)))
    }
}

pub struct SqlBodySyntax<'a> {
    pub security_definer: bool,
    pub errors_only: bool,
    pub settings: &'a [Node],
    pub cost: Option<&'a [u8]>,
    pub leakproof: bool,
    pub defaults: Vec<Option<&'a Node>>,
    pub variadic: Option<usize>,
    pub standard: bool,
    pub atomic: bool,
    pub source_offset: usize,
    pub outputs: Vec<(&'a [u8], &'a Node)>,
    pub replace: bool,
    pub strict: bool,
    pub plpgsql: bool,
    pub internal: bool,
    pub window: bool,
    pub language_c: bool,
    pub symbol: Option<&'a [u8]>,
    pub parallel: &'static str,
    pub source: &'a [u8],
    pub source_span: crate::Span,
    pub language: Option<&'a [u8]>,
    pub output_bindings: Vec<(usize, bool)>,
    pub result: &'a Node,
    pub returns_set: bool,
    pub volatility: FunctionVolatility,
}

pub enum FunctionVolatility {
    Immutable,
    Stable,
    Volatile,
}

impl Node {
    pub fn pg_call(&self) -> Option<(TableNameSyntax<'_>, &[Node])> {
        (self.kind == Kind::PgCall).then(|| (TableNameSyntax::from_relation(&self.children[0]), self.children[1].children.as_slice()))
    }

    pub fn column_type_reference(&self) -> Option<(Option<&str>, &str, &str)> {
        if self.kind != Kind::ColumnTypeReference {
            return None;
        }
        match self.children.as_slice() {
            [table, column] => Some((None, table.text.as_str(), column.text.as_str())),
            [schema, table, column] => Some((Some(schema.text.as_str()), table.text.as_str(), column.text.as_str())),
            _ => None,
        }
    }

    pub fn sql_functions(&self) -> Option<Vec<FunctionSyntax<'_>>> {
        if self.kind == Kind::DropSqlFunction {
            self.children.iter().map(Self::sql_function).collect()
        } else {
            Some(vec![self.sql_function()?])
        }
    }

    fn sql_function(&self) -> Option<FunctionSyntax<'_>> {
        if !matches!(self.kind, Kind::CreateSqlFunction | Kind::AlterSqlFunction | Kind::DropSqlFunction) {
            return None;
        }
        Some(FunctionSyntax {
            parameters: &self.children[1].children,
            target: match self.as_text() {
                b"procedure" => RoutineTarget::Procedure,
                b"routine" => RoutineTarget::Routine,
                b"aggregate" => RoutineTarget::Aggregate,
                _ => RoutineTarget::Function,
            },
            omitted_signature: self.children[1].kind == Kind::Missing,
            alter: (self.kind == Kind::AlterSqlFunction).then(|| match self.value {
                9 => FunctionAlter::Rename(self.children[2].text.as_str()),
                2 => FunctionAlter::SetSchema(self.children[2].as_text()),
                3 => FunctionAlter::Owner(self.children[2].as_text()),
                4 | 5 => FunctionAlter::Security(self.value == 5),
                6 => FunctionAlter::Volatility(FunctionVolatility::Immutable),
                7 => FunctionAlter::Volatility(FunctionVolatility::Stable),
                8 => FunctionAlter::Volatility(FunctionVolatility::Volatile),
                _ => FunctionAlter::Strict(self.value != 0),
            }),
            name: TableNameSyntax::from_relation(&self.children[0]),
            args: self.children[1].children.iter().filter(|arg| arg.value != 1).map(|arg| {
                (arg.children.get(1).filter(|n| n.kind != Kind::Missing).map(Node::as_text), &arg.children[0])
            }).collect(),
            body: (self.kind == Kind::CreateSqlFunction).then(|| SqlBodySyntax {
                variadic: self.children[1].children.iter().filter(|arg| arg.value != 1).position(|arg| arg.value == 2),
                defaults: self.children[1].children.iter().filter(|arg| arg.value != 1)
                    .map(|arg| arg.children.get(2)).collect(),
                standard: self.children[3].value != 0,
                atomic: self.children[3].value == 2,
                security_definer: self.value & (1 << 13) != 0,
                errors_only: self.value & (1 << 14) != 0,
                source_offset: self.children[3].start,
                language: match self.value {
                    v if v & 16 != 0 => Some(self.children[3].children.first().map_or(&b"plpgsql"[..], Node::as_text)),
                    v if v & 128 != 0 => Some(b"internal"),
                    v if v & 256 != 0 => Some(b"c"),
                    _ => Some(b"sql"),
                },
                output_bindings: self.children[1].children.iter().enumerate()
                    .filter_map(|(i, arg)| matches!(arg.value, 1 | 3).then_some((i, arg.value == 3))).collect(),
                outputs: self.children[1].children.iter().filter(|arg| matches!(arg.value, 1 | 3))
                    .map(|arg| (arg.children[1].as_text(), &arg.children[0])).collect(),
                replace: self.value & 64 != 0,
                source: self.children[3].as_text(),
                source_span: self.children[3].span(),
                result: &self.children[2],
                returns_set: self.value & 1 != 0,
                plpgsql: self.value & 16 != 0,
                internal: self.value & 128 != 0,
                window: self.value & 4096 != 0,
                language_c: self.value & 256 != 0,
                symbol: (self.value & 256 != 0).then(|| self.children[3].children.first().map(Node::as_text)).flatten(),
                parallel: match (self.value >> 10) & 3 { 1 => "s", 2 => "r", _ => "u" },
                leakproof: self.value & 512 != 0,
                cost: self.children.get(4).filter(|n| n.kind != Kind::SetParameter).map(Node::as_text),
                settings: &self.children[self.children.iter().position(|n| n.kind == Kind::SetParameter)
                    .unwrap_or(self.children.len())..],
                strict: self.value & 32 != 0,
                volatility: match (self.value >> 1) & 7 {
                    2 => FunctionVolatility::Immutable,
                    3 => FunctionVolatility::Stable,
                    _ => FunctionVolatility::Volatile,
                },
            }),
            if_exists: self.kind == Kind::DropSqlFunction && self.value != 0,
        })
    }
}

pub enum CopyDirection<'a> {
    FromStdin,
    FromFile(&'a [u8]),
    ToStdout,
    ToFile(&'a [u8]),
}

pub struct CopyQuerySyntax<'a> {
    pub query: &'a Node,
    pub path: Option<&'a [u8]>,
    pub options: &'a [Node],
}

pub struct CopySyntax<'a> {
    pub table: TableNameSyntax<'a>,
    pub columns: &'a [Node],
    pub direction: CopyDirection<'a>,
    pub where_offset: usize,
    pub filter: Option<&'a Node>,
    pub options: &'a [Node],
}

pub struct SupportSyntax<'a> {
    pub name: TableNameSyntax<'a>,
    pub kind: &'a [u8],
    pub command: SupportCommand<'a>,
}

pub enum SupportCommand<'a> {
    CommentAggregate(Vec<(&'a [u8], &'a Node)>, Option<&'a [u8]>),
    RenameAggregate(Vec<(&'a [u8], &'a Node)>, &'a [u8]),
    Aggregate(Vec<(&'a [u8], &'a Node)>, Vec<&'a [u8]>),
    Conversion { from: &'a [u8], to: &'a [u8], proc: TableNameSyntax<'a> },
    TextSearch(Vec<(&'a [u8], TableNameSyntax<'a>)>),
    Move(&'a [u8]),
    Drop { cascade: bool, if_exists: bool },
}

pub enum RangeOption<'a> {
    SubtypeDiff(TableNameSyntax<'a>),
    Subtype(&'a Node),
    OperatorClass(TableNameSyntax<'a>),
    Collation(TableNameSyntax<'a>),
    Multirange(TableNameSyntax<'a>),
}

pub struct StatementRuleSyntax<'a> {
    pub replace: bool,
    pub name: &'a [u8],
    pub relation: TableNameSyntax<'a>,
    pub event: Kind,
    pub instead: bool,
    pub condition: Option<&'a Node>,
    pub actions: &'a [Node],
}

pub struct ViewRuleSyntax<'a> {
    pub replace: bool,
    pub select: bool,
    pub table_update: bool,
    pub name: &'a [u8],
    pub view: TableNameSyntax<'a>,
    pub instead: bool,
    pub action: &'a Node,
    pub condition: Option<&'a Node>,
    pub output: &'a [Node],
}
