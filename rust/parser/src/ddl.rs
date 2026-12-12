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

use crate::{
    ast::{ViewCheck, ViewDefinition},
    node::Node,
};

pub(crate) struct View {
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
    pub fn domain_definition(&self) -> Option<(Option<crate::Span>, bool)> {
        match self.kind {
            Kind::CreateDomain => Some((Some(self.children.first()?.span()), false)),
            Kind::DropDomain => Some((None, self.value != 0)),
            _ => None,
        }
    }

    pub fn composite_operand(&self) -> Option<&Node> {
        if matches!(self.kind, Kind::CreateComposite | Kind::DropComposite) {
            self.children.first()
        } else {
            None
        }
    }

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
    pub relation: Node,
    pub elements: Vec<Node>,
    pub options: Vec<Node>,
    pub partition: Option<Node>,
    pub query: Option<TableQuery>,
    pub temporary: bool,
    pub unlogged: bool,
    pub if_not_exists: bool,
}

pub(crate) struct TableQuery {
    pub query: Node,
    pub modifier: Option<Kind>,
    pub hints: Vec<Node>,
}

impl CreateTable {
    pub fn into_node(self) -> Node {
        let mut children = vec![self.relation];
        if !self.elements.is_empty() {
            children.push(Node::new(Kind::TableElements, self.elements));
        }
        if !self.options.is_empty() {
            children.push(Node::new(Kind::TableOptions, self.options));
        }
        children.extend(self.partition);
        if let Some(query) = self.query {
            children.push(query.query);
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
        if self.unlogged {
            children.push(Node::new(Kind::Unlogged, vec![]));
        }
        if self.if_not_exists {
            children.push(Node::new(Kind::IfNotExists, vec![]));
        }
        Node::new(Kind::CreateTable, children)
    }
}

#[derive(Clone,Copy)]
pub enum PartitionBoundSyntax<'a> {
    Hash { modulus: u64, remainder: u64 },
    List(&'a [Node]),
    Range(Option<&'a Node>, Option<&'a Node>),
    TupleRange(&'a [Node], &'a [Node]),
    Default,
}

pub struct CreatePartitionSyntax<'a> {
    pub temporary: bool,
    pub name: TableNameSyntax<'a>,
    pub parent: TableNameSyntax<'a>,
    pub bound: PartitionBoundSyntax<'a>,
    pub bound_span: crate::Span,
    pub first_value: usize,
    pub subpartition: Option<&'a Node>,
    overrides: &'a [Node],
}

impl CreatePartitionSyntax<'_> {
    pub fn partition_key(&self) -> Option<PartitionSyntax<'_>> {
        self.subpartition?.children.first()?.partition()
    }

    pub fn checks(&self) -> impl Iterator<Item = &Node> {
        self.overrides.iter().filter(|item| item.kind == Kind::CheckConstraint)
    }

    pub fn overrides(&self) -> impl Iterator<Item = (&[u8], &[Node])> {
        self.overrides.iter().filter(|item| item.kind == Kind::ColumnDefinition).map(|item| (item.children[0].as_text(), item.children[1].children.as_slice()))
    }
}

impl Node {
    pub fn attach_default(&self) -> Option<(TableNameSyntax<'_>,TableNameSyntax<'_>)> {
        if self.kind != Kind::AttachDefault {return None;}
        Some((TableNameSyntax::from_relation(&self.children[0]),TableNameSyntax::from_relation(&self.children[1])))
    }

    pub fn create_partition(&self) -> Option<CreatePartitionSyntax<'_>> {
        if self.kind != Kind::CreatePartition {
            return None;
        }
        let bound = &self.children[3];
        Some(CreatePartitionSyntax {
            temporary: self.value != 0,
            name: TableNameSyntax::from_relation(&self.children[0]),
            parent: TableNameSyntax::from_relation(&self.children[1]),
            overrides: &self.children[2].children,
            bound_span: bound.span(),
            first_value: bound.children.first().map_or(bound.start, |node|node.start),
            subpartition: self.children.get(4),
            bound: match (bound.kind, bound.children.as_slice()) {
                (Kind::HashPartitionElement, [m,r]) if m.kind == Kind::Int && r.kind == Kind::Int =>
                    PartitionBoundSyntax::Hash { modulus: m.value, remainder: r.value },
                (Kind::ListPartitionElement, values) => PartitionBoundSyntax::List(values),
                (Kind::RangePartitionElement, [lower, upper]) if lower.kind != Kind::ExprList => PartitionBoundSyntax::Range(
                    (lower.kind != Kind::Missing).then_some(lower), (upper.kind != Kind::Missing).then_some(upper)),
                (Kind::RangePartitionElement, [lower, upper]) =>
                    PartitionBoundSyntax::TupleRange(&lower.children, &upper.children),
                (Kind::Default, []) => PartitionBoundSyntax::Default,
                _ => return None,
            },
        })
    }
}

pub struct CreateTableSyntax<'a> {
    pub inheritance: Option<(crate::Span, &'a [Node])>,
    pub name: TableNameSyntax<'a>,
    pub elements: &'a [Node],
    pub options: &'a [Node],
    pub hints: &'a [Node],
    pub partition: Option<&'a Node>,
    pub query: Option<CreateTableQuery<'a>>,
    pub temporary: bool,
    pub unlogged: bool,
    pub if_not_exists: bool,
}

pub struct CreateTableQuery<'a> {
    pub statement: &'a Node,
    pub insert_mode: TableSelectMode,
}

impl Node {
    pub fn table_execute(&self) -> Option<&[u8]> {
        child(self, Kind::Execute).map(Node::as_text)
    }

    pub fn create_table(&self) -> Option<CreateTableSyntax<'_>> {
        if self.kind != Kind::CreateTable {
            return None;
        }
        let definition = table_definition(self);
        Some(CreateTableSyntax {
            inheritance: child(self, Kind::Inherits).map(|node| (node.span(), node.children.as_slice())),
            name: TableNameSyntax::from_relation(definition.relation),
            elements: definition.elements,
            options: definition.options,
            hints: definition.hints,
            partition: definition.has_partition.then(|| table_definition_partition(self)),
            query: (definition.select_mode != TableSelectMode::None).then(|| CreateTableQuery {
                statement: table_definition_query(self),
                insert_mode: definition.select_mode,
            }),
            temporary: definition.temporary,
            unlogged: definition.unlogged,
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
        unlogged: child(node, Kind::Unlogged).is_some(),
        if_not_exists: child(node, Kind::IfNotExists).is_some(),
        select_mode: if child(node, Kind::Select).is_none() {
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
    child(node, Kind::Select).unwrap()
}
pub(crate) fn table_definition_partition(node: &Node) -> &Node {
    &child(node, Kind::PartitionOption).unwrap().children[0]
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
}

impl Column {
    pub fn into_node(self) -> Node {
        let mut data_type = self.data_type;
        data_type.children.extend(self.tail.collation);
        let mut children = vec![self.name, data_type];
        let last_default = self.tail.attributes.iter().rposition(|attr| attr.kind == Kind::ColumnDefault);
        let attributes: Vec<_> = self.tail.attributes.into_iter().enumerate()
            .filter_map(|(index, attr)| {
                (attr.kind != Kind::Missing
                    && (attr.kind != Kind::ColumnDefault || Some(index) == last_default)).then_some(attr)
            }).collect();
        if !attributes.is_empty() {
            children.push(Node::new(Kind::ColumnAttributes, attributes));
        }
        if let Some(generation) = self.tail.generation {
            children.push(Node::new(
                Kind::GeneratedColumn,
                vec![generation.expression],
            ));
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
                    Kind::RelationType | Kind::DataType | Kind::CollectionType | Kind::EnumType | Kind::SetType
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
    pub fn storage_parameters(&self) -> impl Iterator<Item = (&Node, Option<&Node>)> {
        self.children.iter().filter(|item| item.kind == Kind::Assignment)
            .map(|item| (&item.children[0], item.children.get(1)))
    }

    pub fn is_false_literal(&self) -> bool {
        self.kind == Kind::Bool && self.value == 0
    }

    // Visit arguments before the enclosing aggregate so a column reference
    // in an argument gets its own source location. SELECT introduces a scope.
    pub fn invalid_default_operand(&self) -> Option<&Node> {
        if self.kind != Kind::ColumnDefault { return None; }
        self.invalid_stored_operand(false)
    }

    pub fn invalid_stored_operand(&self, allow_columns: bool) -> Option<&Node> {
        let mut pending = vec![(self, false)];
        while let Some((node, visited)) = pending.pop() {
            if matches!(node.kind, Kind::Select | Kind::WindowFunction) || (!allow_columns && node.kind == Kind::Column) {
                return Some(node);
            }
            if !visited {
                pending.push((node, true));
                pending.extend(node.children.iter().rev().map(|child| (child, false)));
            } else if matches!(node.kind, Kind::Count | Kind::Sum | Kind::Min | Kind::Max | Kind::Avg
                | Kind::JsonArrayAgg | Kind::JsonObjectAgg | Kind::Stddev | Kind::StddevPop | Kind::StddevSamp
                | Kind::Variance | Kind::VarPop | Kind::VarSamp | Kind::BitAnd | Kind::BitOr | Kind::BitXor)
                || node.kind == Kind::Function && node.call_name().eq_ignore_ascii_case("generate_series")
            {
                return Some(node);
            }
        }
        None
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

    pub fn persistence_clause(&self) -> Option<crate::Span> {
        child(self, Kind::TablePersistence).map(Node::span)
    }

    pub fn table_persistence(&self) -> Option<(TableNameSyntax<'_>, bool)> {
        (self.kind == Kind::TablePersistence && !self.children.is_empty())
            .then(|| (TableNameSyntax::from_relation(&self.children[0]), self.value != 0))
    }

    pub fn index_statistics(&self) -> Option<(&[u8], u64, usize, i128)> {
        if self.kind != Kind::IndexStatistics { return None; }
        let column = &self.children[1];
        let target = i128::from(self.children[2].value);
        Some((self.children[0].as_text(), column.value, column.span().start + 1,
            if self.value == 0 { target } else { -target }))
    }

    pub fn table_comment(&self) -> Option<(TableNameSyntax<'_>, Option<&[u8]>)> {
        if self.kind != Kind::CommentTable { return None; }
        let value = &self.children[1];
        Some((TableNameSyntax::from_relation(&self.children[0]),
            (value.kind != Kind::Missing).then(|| value.as_text())))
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
    pub kind: u64,
    pub name: Option<Node>,
    pub table: Option<Node>,
    pub columns: Vec<Node>,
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
        kind: match node.value {
            0 => IndexKind::Normal,
            1 => IndexKind::Unique,
            2 => IndexKind::Spatial,
            3 => IndexKind::Fulltext,
            6 => IndexKind::Vector,
            _ => unreachable!(),
        },
        method: if child(node, Kind::UsingHash).is_some() {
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
    pub names: &'a [Node],
    pub hash: bool,
    pub comment: Option<&'a [u8]>,
}

impl Node {
    pub fn table_primary_key(&self) -> Option<TablePrimaryKey<'_>> {
        (self.kind == Kind::PrimaryKey).then(|| TablePrimaryKey {
            names: primary_key_columns(self),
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
    pub fn key_expressions(&self) -> &[Node] {
        if matches!(self.kind, PartitionKind::Hash | PartitionKind::Key) {
            crate::expression::call_arguments(self.expression)
        } else {
            &self.expression.children
        }
    }

    pub fn hash_column(&self) -> Option<&[u8]> {
        if self.kind != PartitionKind::Hash {
            return None;
        }
        let [argument] = crate::expression::call_arguments(self.expression) else { return None };
        let [column] = argument.column_path()? else { return None };
        Some(column.as_text())
    }

    pub fn declared_column(&self) -> Option<&[u8]> {
        if !matches!(self.kind, PartitionKind::Range | PartitionKind::List) {
            return None;
        }
        let [argument] = self.expression.children.as_slice() else { return None };
        let [column] = argument.column_path()? else { return None };
        Some(column.as_text())
    }

    pub fn implicit_key(&self) -> bool {
        matches!(self.kind, PartitionKind::Key)
            && crate::expression::call_arguments(self.expression).is_empty()
    }
}

impl Node {
    pub fn partition_term(&self) -> (&Node, Option<&Node>) {
        if self.kind == Kind::PartitionOperatorClass {
            (&self.children[0], Some(&self.children[1]))
        } else {
            (self, None)
        }
    }

    pub fn unknown_partition_strategy(&self) -> Option<&Node> {
        (self.kind == Kind::UnknownPartitionStrategy).then(|| &self.children[0])
    }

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
pub struct CheckConstraintSyntax<'a> {
    pub name_span: Option<crate::Span>,
    pub name: Option<&'a [u8]>,
    pub expression: &'a Node,
    pub enforced: bool,
    pub not_valid: Option<crate::Span>,
    pub no_inherit: bool,
}

impl Node {
    pub fn check_constraint(&self) -> Option<CheckConstraintSyntax<'_>> {
        let [name, expression, state] = self.children.as_slice() else { return None };
        if self.kind != Kind::CheckConstraint {
            return None;
        }
        let name = name.children.first().filter(|node| node.kind != Kind::Missing);
        Some(CheckConstraintSyntax {
            name_span: name.map(Node::span),
            name: name.map(Node::as_text),
            expression,
            enforced: state.kind == Kind::Enforced,
            not_valid: (state.end > state.start).then(|| state.span()),
            no_inherit: state.value != 0,
        })
    }
}
pub(crate) struct ForeignKey {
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
            Node::new(Kind::ForeignKeyParent, vec![self.parent, Node::new(Kind::ColumnList, self.parent_columns)]),
        ];
        if !self.actions.is_empty() {
            children.push(Node::new(Kind::ReferenceOptions, self.actions));
        }
        children.extend(self.constraint.filter(|name| name.children[0].kind != Kind::Missing));
        children.extend(self.index_name);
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
        Some(ForeignKeySyntax {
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

    pub fn actions(&self) -> impl ExactSizeIterator<Item = (ReferenceEvent, ReferenceAction)> + '_ {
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
            (event, action)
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
    pub name: &'a [u8],
    pub if_exists: bool,
}

impl Node {
    pub fn use_database(&self) -> Option<&[u8]> {
        (self.kind == Kind::UseDatabase).then(|| database_name(self).as_text())
    }

    pub fn drop_database(&self) -> Option<DropDatabaseSyntax<'_>> {
        (self.kind == Kind::DropDatabase).then(|| DropDatabaseSyntax {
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
    if node.kind == Kind::DropView {
        &node.children[2].children
    } else {
        list(node, Kind::TableList)
    }
}
pub struct TableNameSyntax<'a> {
    pub table: &'a Node,
    pub database: Option<&'a Node>,
}

impl<'a> TableNameSyntax<'a> {
    pub fn from_relation(relation: &'a Node) -> Self {
        use crate::query::{relation_database, relation_has_database, relation_name};
        Self {
            table: relation_name(relation),
            database: relation_has_database(relation).then(|| relation_database(relation)),
        }
    }
}

pub struct CreateIndexSyntax<'a> {
    pub name: TableNameSyntax<'a>,
    pub table: TableNameSyntax<'a>,
    pub kind: IndexKind,
    pub method: IndexMethod,
    pub if_not_exists: bool,
    pub partition: Option<&'a Node>,
    pub hints: &'a [Node],
    options: &'a [Node],
    columns: &'a [Node],
}

pub struct IndexColumnSyntax<'a> {
    pub expression: &'a Node,
    pub plain_name: Option<&'a [u8]>,
    pub prefix: Option<u64>,
    pub explicit_direction: bool,
}

fn index_key_parts(columns: &[Node]) -> impl ExactSizeIterator<Item = IndexColumnSyntax<'_>> {
    columns.iter().map(|column| {
        let expression = index_column_expression(column);
        IndexColumnSyntax {
            expression,
            plain_name: (expression.kind == Kind::Ident).then(|| expression.as_text()),
            prefix: index_column_has_prefix(column).then(|| index_column_prefix(column)),
            explicit_direction: index_column_has_direction(column),
        }
    })
}

pub struct TableIndexSyntax<'a> {
    pub name: Option<&'a [u8]>,
    pub kind: IndexKind,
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
            name: definition.has_name.then(|| index_definition_name(self).as_text()),
            kind: definition.kind,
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
            name: TableNameSyntax::from_relation(index_definition_name(self)),
            table: TableNameSyntax::from_relation(index_definition_table(self)),
            kind: definition.kind,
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
    Truncate(TableNameSyntax<'a>),
    Rename(TableRenameSyntax<'a>),
    Optimize(&'a [Node]),
}

impl Node {
    pub fn table_mutation(&self) -> Option<TableMutationSyntax<'_>> {
        match self.kind {
            Kind::DropView | Kind::DropTable => Some(TableMutationSyntax::Drop {
                relations: drop_relations(self),
                view: self.kind == Kind::DropView,
                temporary: self.kind == Kind::DropTable && drop_temporary(self),
                if_exists: drop_if_exists(self),
            }),
            Kind::TruncateTable => Some(TableMutationSyntax::Truncate(
                TableNameSyntax::from_relation(truncate_relation(self)),
            )),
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
pub(crate) fn truncate_relation(node: &Node) -> &Node {
    &node.children[0]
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
    pub if_exists: bool,
    pub name: TableNameSyntax<'a>,
    pub actions: &'a [Node],
    pub hints: &'a [Node],
}

impl Node {
    pub fn alter_table(&self) -> Option<AlterTableSyntax<'_>> {
        (self.kind == Kind::AlterTable).then(|| AlterTableSyntax {
            if_exists: self.value != 0,
            name: TableNameSyntax::from_relation(alter_table_relation(self)),
            actions: alter_table_actions(self),
            hints: crate::query::query_hints(self),
        })
    }

    pub fn is_postgres_column_type_change(&self) -> bool {
        self.kind == Kind::ColumnModify && self.value == 1
    }
}

fn alter_table_actions(node: &Node) -> &[Node] {
    &node.children[1].children
}
pub enum AlterColumnDeclarationSyntax<'a> {
    Add { definitions: &'a [Node], json_storage: Option<&'a Node> },
    Modify(&'a [Node]),
    Change { original: &'a Node, definition: &'a Node },
}

impl Node {
    pub fn conditional_column_change(&self) -> bool {
        match self.kind {
            Kind::ColumnAdd => self.value == 1,
            Kind::ColumnDrop => self.value & 4 != 0,
            _ => false,
        }
    }

    pub fn alter_column_declarations(&self) -> Option<AlterColumnDeclarationSyntax<'_>> {
        use AlterColumnDeclarationSyntax::*;
        match (self.kind, self.children.as_slice()) {
            (Kind::ColumnAdd, [definitions @ .., storage]) if storage.kind == Kind::JsonStorage => {
                Some(Add { definitions, json_storage: Some(storage) })
            }
            (Kind::ColumnAdd, definitions) => Some(Add { definitions, json_storage: None }),
            (Kind::ColumnModify, definitions) => Some(Modify(definitions)),
            (Kind::ColumnChange, [original, definition]) => Some(Change { original, definition }),
            _ => None,
        }
    }
}

pub enum AlterColumnMutationSyntax<'a> {
    Drop { column: &'a Node, cascade: bool },
    Rename { original: &'a Node, replacement: &'a Node },
    NotNull { column: &'a Node, required: bool },
    Default { column: &'a Node, value: Option<&'a Node> },
    Force,
}

impl Node {
    pub fn alter_column_mutation(&self) -> Option<AlterColumnMutationSyntax<'_>> {
        use AlterColumnMutationSyntax::*;
        match (self.kind, self.children.as_slice()) {
            (Kind::ColumnDrop, [column]) => Some(Drop { column, cascade: self.value == 2 }),
            (Kind::ColumnRename, [original, replacement]) => Some(Rename { original, replacement }),
            (Kind::ColumnAlter, [column, value]) if value.kind == Kind::NotNull => {
                Some(NotNull { column, required: value.value == 0 })
            }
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
    AddCheck(CheckConstraintSyntax<'a>),
    AddForeignKey(ForeignKeySyntax<'a>),
    DropChecks(&'a [Node]),
    DropForeignKey(&'a [u8]),
    DropNamed(&'a [u8]),
    Rename { name: &'a [u8], replacement: &'a Node, only: bool },
    Validate(&'a [u8]),
    SetEnforcement { name: &'a [u8], check_only: bool, enforced: bool },
}

impl Node {
    pub fn alter_constraint(&self) -> Option<AlterConstraintSyntax<'_>> {
        use AlterConstraintSyntax::*;
        match (self.kind, self.children.as_slice()) {
            (Kind::CheckConstraint, _) => self.check_constraint().map(AddCheck),
            (Kind::ForeignKey, _) => self.foreign_key().map(AddForeignKey),
            (Kind::CheckConstraintDrop, names) => Some(DropChecks(names)),
            (Kind::ForeignKeyDrop, [name]) => Some(DropForeignKey(name.as_text())),
            (Kind::RenameConstraint, [name, replacement]) =>
                Some(Rename { name: name.as_text(), replacement, only: self.value != 0 }),
            (Kind::DropConstraint, [name]) => Some(DropNamed(name.as_text())),
            (Kind::ValidateConstraint, [name]) => Some(Validate(name.as_text())),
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
    Rename(TableNameSyntax<'a>),
    Options(&'a [Node]),
    Convert { charset: &'a [u8], collation: Option<&'a [u8]> },
}

impl Node {
    pub fn alter_table_option(&self) -> Option<AlterTableOptionSyntax<'_>> {
        use AlterTableOptionSyntax::*;
        match (self.kind, self.children.as_slice()) {
            (Kind::TableRename, [relation]) => Some(Rename(TableNameSyntax::from_relation(relation))),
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
    AddPrimary(&'a [Node]),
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
            (Kind::PrimaryKey, [columns, ..]) => Some(AddPrimary(&columns.children)),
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
