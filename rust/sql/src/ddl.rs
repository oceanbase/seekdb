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

use parser::{AlterColumnDeclarationSyntax, AlterColumnMutationSyntax, AlterTableOptionSyntax, DatabaseDefinitionSyntax, IndexKind, IndexMethod, Node, NodeKind, TableIndexSource, TableMutationSyntax, TableNameSyntax};

pub use binding::ddl::CreateIndex;
use catalog_metadata::column_history::{ColumnDefinition, ColumnKind};

use crate::{StatementError, TableReference};

#[derive(Clone, Copy)]
pub enum ColumnAttribute<'a> {
    NotNull(bool),
    Default(Option<&'a Node>),
}

pub struct RecordProjection<'a> {
    pub name: &'a [u8],
    pub relation: Option<&'a [u8]>,
    pub literal: &'a [u8],
    pub integer: bool,
}

pub enum DdlStatement<'sql> {
    AttachDefault { parent: TableReference<'sql>, child: TableReference<'sql> },
    Domain { name: &'sql [u8], base: Option<parser::Span>, cascade: bool },
    CreateComposite(CreateTable<'sql>),
    DropComposite(TableReference<'sql>),
    CreateView { table: TableReference<'sql>, replace: bool, projections: Vec<RecordProjection<'sql>> },
    DropView { table: TableReference<'sql>, if_exists: bool },
    TablePersistence { table: TableReference<'sql>, unlogged: bool },
    IndexStatistics { name: &'sql [u8], column: u64, position: usize, target: i128 },
    CommentTable { table: TableReference<'sql>, comment: Option<&'sql [u8]> },
    CreateTable(CreateTable<'sql>),
    ChangeColumn {
        table: TableReference<'sql>,
        column: &'sql [u8],
        addition: Option<&'sql Node>,
        if_exists: bool,
        conditional: bool,
    },
    AlterChecks {
        table: TableReference<'sql>,
        actions: &'sql [Node],
        if_exists: bool,
    },
    AlterColumnAttribute {
        table: TableReference<'sql>,
        column: &'sql [u8],
        attribute: ColumnAttribute<'sql>,
        if_exists: bool,
    },
    AlterColumnType {
        table: TableReference<'sql>,
        column: &'sql [u8],
        data_type: &'sql Node,
    },
    DropTables { relations: Vec<TableReference<'sql>>, if_exists: bool },
    CreateIndex(CreateIndex<'sql>),
    DropIndex { table: TableReference<'sql>, name: &'sql [u8] },
    CreateDatabase { name: &'sql [u8], if_not_exists: bool },
    DropDatabase { name: &'sql [u8], if_exists: bool },
}

pub enum ColumnChange<'sql> {
    Add(ColumnDefinition),
    Drop(&'sql [u8]),
}

/// Resolve the native DDL shape before invoking the catalog publisher.
pub(crate) fn prepare_ddl<E>(node: &Node) -> Result<Option<DdlStatement<'_>>, StatementError<E>> {
    let ddl = match node.kind() {
        NodeKind::CreateView => {
            let view = node.view_definition().ok_or(StatementError::Syntax)?;
            let query = view.query.as_query().ok_or(StatementError::Unsupported)?;
            if view.alter || !view.definer.is_empty() || !matches!(view.check, parser::ViewCheck::None)
                || !query.has_only_projection_source_filter() || !query.sources().is_empty() || query.filter().is_some()
                || !view.columns.is_empty() && view.columns.len() != query.projections().len() {
                return Err(StatementError::Unsupported);
            }
            let mut projections = Vec::new();
            for (slot, projection) in query.projections().enumerate() {
                let expr = projection.expression().as_node();
                let (literal, relation, integer) = if let Some((literal, target)) = expr.relation_cast() {
                    (literal, Some(target), false)
                } else {
                    let literal = expr.as_literal().ok_or(StatementError::Unsupported)?;
                    match literal.kind {
                        parser::LiteralKind::String => (literal.text, None, false),
                        parser::LiteralKind::Integer | parser::LiteralKind::Unsigned => (literal.text, None, true),
                        _ => return Err(StatementError::Unsupported),
                    }
                };
                let name = view.columns.get(slot).or_else(|| projection.alias()).map(Node::as_text)
                    .or(relation).unwrap_or(b"?column?");
                projections.push(RecordProjection { name, relation, literal, integer });
            }
            let name = TableNameSyntax::from_relation(view.relation);
            DdlStatement::CreateView {
                table: TableReference { database: name.database.map(Node::as_text), name: name.table.as_text() },
                projections, replace: view.replace,
            }
        }
        NodeKind::DropView => {
            let Some(TableMutationSyntax::Drop { relations: [relation], view: true, if_exists, .. }) =
                node.table_mutation() else { return Err(StatementError::Unsupported) };
            let name = TableNameSyntax::from_relation(relation);
            DdlStatement::DropView {
                table: TableReference { database: name.database.map(Node::as_text), name: name.table.as_text() },
                if_exists,
            }
        }
        NodeKind::TablePersistence => {
            let (name, unlogged) = node.table_persistence().ok_or(StatementError::Syntax)?;
            DdlStatement::TablePersistence {
                table: TableReference { database: name.database.map(Node::as_text), name: name.table.as_text() },
                unlogged,
            }
        }
        NodeKind::IndexStatistics => {
            let (name, column, position, target) = node.index_statistics().ok_or(StatementError::Syntax)?;
            DdlStatement::IndexStatistics { name, column, position, target }
        }
        NodeKind::CommentTable => {
            let (name, comment) = node.table_comment().ok_or(StatementError::Syntax)?;
            DdlStatement::CommentTable {
                table: TableReference { database: name.database.map(Node::as_text), name: name.table.as_text() },
                comment: comment.filter(|text| !text.is_empty()),
            }
        }
        NodeKind::AttachDefault => {
            let (parent,child)=node.attach_default().ok_or(StatementError::Syntax)?;
            DdlStatement::AttachDefault {
                parent:TableReference{ database:parent.database.map(Node::as_text),name:parent.table.as_text() },
                child:TableReference{ database:child.database.map(Node::as_text),name:child.table.as_text() },
            }
        }
        NodeKind::CreateDomain | NodeKind::DropDomain => {
            let (base, cascade) = node.domain_definition().ok_or(StatementError::Syntax)?;
            DdlStatement::Domain { name: node.as_text(), base, cascade }
        }
        NodeKind::DropComposite => {
            let name = TableNameSyntax::from_relation(node.composite_operand().ok_or(StatementError::Syntax)?);
            DdlStatement::DropComposite(TableReference {
                database: name.database.map(Node::as_text), name: name.table.as_text(),
            })
        }
        NodeKind::CreateTable | NodeKind::CreateComposite => {
            let composite = node.composite_operand();
            let node = composite.unwrap_or(node);
            let ddl = binding::ddl::create_table(node).map_err(|error| match error {
                binding::ddl::CreateTableError::Unsupported => StatementError::Unsupported,
                binding::ddl::CreateTableError::InvalidEngine => StatementError::Syntax,
            })?;
            let syntax = ddl.syntax;
            let definition = CreateTable {
                target: TableReference {
                    database: syntax.name.database.map(Node::as_text),
                    name: syntax.name.table.as_text(),
                },
                if_not_exists: syntax.if_not_exists,
                temporary: syntax.temporary,
                unlogged: syntax.unlogged,
                inheritance: syntax.inheritance,
                ignored_engines: ddl.ignored_engines,
                options: syntax.options,
                elements: syntax.elements,
                partition: syntax.partition,
                query: syntax.query,
                execute: node.table_execute(),
            };
            if composite.is_some() { DdlStatement::CreateComposite(definition) }
            else { DdlStatement::CreateTable(definition) }
        }
        NodeKind::AlterTable => {
            let syntax = node.alter_table().ok_or(StatementError::Unsupported)?;
            if !syntax.actions.is_empty() && syntax.actions.iter().all(|action| matches!(
                action.alter_constraint(), Some(parser::AlterConstraintSyntax::AddCheck(_)
                    | parser::AlterConstraintSyntax::Rename { .. } | parser::AlterConstraintSyntax::DropNamed(_)
                    | parser::AlterConstraintSyntax::Validate(_))
            )) {
                return Ok(Some(DdlStatement::AlterChecks {
                    table: TableReference { database: syntax.name.database.map(Node::as_text), name: syntax.name.table.as_text() },
                    actions: syntax.actions, if_exists: syntax.if_exists,
                }));
            }
            let [action] = syntax.actions else { return Err(StatementError::Unsupported); };
            let change = match (action.alter_column_declarations(), action.alter_column_mutation()) {
                (Some(parser::AlterColumnDeclarationSyntax::Add { definitions: [field], json_storage: None }), _)
                    if field.span().end > field.span().start => {
                    Some((field.as_column_definition().ok_or(StatementError::Unsupported)?.name, Some(field)))
                }
                (_, Some(parser::AlterColumnMutationSyntax::Drop(column))) => Some((column, None)),
                _ => None,
            };
            if let Some((column, addition)) = change {
                let [name] = parser::name_parts(column) else { return Err(StatementError::Unsupported); };
                return Ok(Some(DdlStatement::ChangeColumn {
                    table: TableReference { database: syntax.name.database.map(Node::as_text), name: syntax.name.table.as_text() },
                    column: name.as_text(), addition, conditional: action.conditional_column_change(), if_exists: syntax.if_exists,
                }));
            }
            if let Some(mutation) = action.alter_column_mutation() {
                use parser::AlterColumnMutationSyntax::*;
                let (column, attribute) = match mutation {
                    NotNull { column, required } => (column, ColumnAttribute::NotNull(required)),
                    Default { column, value } => (column, ColumnAttribute::Default(value)),
                    _ => return Err(StatementError::Unsupported),
                };
                let [name] = parser::name_parts(column) else { return Err(StatementError::Unsupported); };
                return Ok(Some(DdlStatement::AlterColumnAttribute {
                    table: TableReference {
                        database: syntax.name.database.map(Node::as_text),
                        name: syntax.name.table.as_text(),
                    },
                    column: name.as_text(),
                    attribute,
                    if_exists: syntax.if_exists,
                }));
            }
            if syntax.if_exists || !action.is_postgres_column_type_change() {
                return Err(StatementError::Unsupported);
            }
            let Some(parser::AlterColumnDeclarationSyntax::Modify([definition])) =
                action.alter_column_declarations()
            else {
                return Err(StatementError::Unsupported);
            };
            let column = definition.as_column_definition().ok_or(StatementError::Unsupported)?;
            let [name] = parser::name_parts(column.name) else { return Err(StatementError::Unsupported); };
            DdlStatement::AlterColumnType {
                table: TableReference {
                    database: syntax.name.database.map(Node::as_text),
                    name: syntax.name.table.as_text(),
                },
                column: name.as_text(),
                data_type: column.data_type,
            }
        }
        NodeKind::AlterTable => {
            let alter = node.alter_table().ok_or(StatementError::Unsupported)?;
            let [action] = alter.actions else {
                return Err(StatementError::Unsupported);
            };
            if !alter.hints.is_empty() {
                return Err(StatementError::Unsupported);
            }
            let database = alter.name.database.map(Node::as_text);
            let table = TableReference { database, name: alter.name.table.as_text() };
            if let Some(AlterTableOptionSyntax::Rename(to)) = action.alter_table_option() {
                if to.database.is_some() {
                    return Err(StatementError::Unsupported);
                }
                DdlStatement::RenameTable {
                    from: table,
                    to: TableReference { database, name: to.table.as_text() },
                }
            } else if let Some(AlterColumnDeclarationSyntax::Add {
                definitions: [definition], json_storage: None,
            }) = action.alter_column_declarations() {
                let column = binding::ddl::bind_added_column(definition)
                    .map_err(|_| StatementError::Unsupported)?;
                DdlStatement::AlterColumn { table, change: ColumnChange::Add(column) }
            } else if let Some(AlterColumnMutationSyntax::Drop { column, cascade: false }) = action.alter_column_mutation() {
                let [name] = parser::name_parts(column) else {
                    return Err(StatementError::Unsupported);
                };
                DdlStatement::AlterColumn { table, change: ColumnChange::Drop(name.as_text()) }
            } else {
                return Err(StatementError::Unsupported);
            }
        }
        NodeKind::DropTable => {
            let Some(TableMutationSyntax::Drop { relations, view: false, temporary: false, if_exists }) =
                node.table_mutation()
            else {
                return Err(StatementError::Unsupported);
            };
            let relations = relations.iter().map(|relation| {
                let name = TableNameSyntax::from_relation(relation);
                TableReference { database: name.database.map(Node::as_text), name: name.table.as_text() }
            }).collect();
            DdlStatement::DropTables { relations, if_exists }
        }
        NodeKind::CreateIndex => DdlStatement::CreateIndex(
            binding::ddl::create_index(node).ok_or(StatementError::Unsupported)?,
        ),
        NodeKind::DropIndex => {
            let syntax = node.drop_index().ok_or(StatementError::Unsupported)?;
            DdlStatement::DropIndex {
                table: TableReference {
                    database: syntax.table.database.map(Node::as_text),
                    name: syntax.table.table.as_text(),
                },
                name: syntax.index.as_text(),
            }
        }
        NodeKind::CreateDatabase => {
            let Some(DatabaseDefinitionSyntax::Create { name, if_not_exists, options }) =
                node.database_definition()
            else {
                return Err(StatementError::Unsupported);
            };
            if !options.is_empty() {
                return Err(StatementError::Unsupported);
            }
            DdlStatement::CreateDatabase { name, if_not_exists }
        }
        NodeKind::DropDatabase => {
            let syntax = node.drop_database().ok_or(StatementError::Unsupported)?;
            DdlStatement::DropDatabase { name: syntax.name, if_exists: syntax.if_exists }
        }
        _ => return Ok(None),
    };
    Ok(Some(ddl))
}

/// Lower a constant partition predicate using the comparison and collation
/// rules shared with CHECK, without any table columns in scope.
pub fn compile_partition_predicate(node: &Node) -> Option<std::sync::Arc<scalar::PhysicalExpr>> {
    let catalog = crate::catalog::Snapshot::new(|_: &catalog_metadata::TableName<'_>| {
        Ok::<_, ()>(catalog_metadata::RelationLookup::Missing)
    }, false);
    let context = crate::CompileSettings::postgres().binding(b"", false);
    let bound = binding::ddl::bind_check(node, &[], context, &catalog)?;
    if !matches!(bound,bound_statement::BoundExpr::Predicate(_)) {return None;}
    codegen::lower_stored_expression(&bound, &[]).ok()
}

pub fn compile_index_expression(
    node: &Node, columns: &[catalog_metadata::Column],
) -> Option<(sql_types::SqlType, std::sync::Arc<scalar::PhysicalExpr>)> {
    let catalog = crate::catalog::Snapshot::new(|_: &catalog_metadata::TableName<'_>| {
        Ok::<_, ()>(catalog_metadata::RelationLookup::Missing)
    }, false);
    let context = crate::CompileSettings::postgres().binding(b"", false);
    let bound = binding::ddl::bind_index_expression(node, columns, context, &catalog)?;
    let bound_statement::BoundExprType::Resolved { ty, .. } = bound.result_type() else { return None };
    let ids = columns.iter().map(|column| column.id).collect::<Vec<_>>();
    Some((ty, codegen::lower_stored_expression(&bound, &ids).ok()?))
}

pub struct CreateTable<'sql> {
    pub target: TableReference<'sql>,
    pub if_not_exists: bool,
    pub temporary: bool,
    pub unlogged: bool,
    pub ignored_engines: Vec<&'sql [u8]>,
    pub options: &'sql [Node],
    pub inheritance: Option<(parser::Span, &'sql [Node])>,
    elements: &'sql [Node],
    partition: Option<&'sql Node>,
    pub query: Option<parser::CreateTableQuery<'sql>>,
    pub execute: Option<&'sql [u8]>,
}

#[derive(Clone)]
pub struct CheckConstraint {
    pub name: String,
    pub validated: bool,
    enforced: bool,
    expression: std::sync::Arc<scalar::PhysicalExpr>,
}

impl CheckConstraint {
    pub fn accepts(&self, row: &[row_data::Value]) -> Result<bool, scalar::Error> {
        // SQL CHECK rejects FALSE and accepts UNKNOWN.
        Ok(!self.enforced || !matches!(self.expression.evaluate(row)?, row_data::Value::Signed(0) | row_data::Value::Unsigned(0)))
    }
}

pub struct CreateTableElements {
    pub columns: Vec<ColumnDefinition>,
    pub indexes: Vec<InlineIndex>,
    pub partition: Option<HashPartition>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HashPartition {
    pub slot: usize,
    pub count: usize,
    pub hash: bool,
    pub whole_row: bool,
}

impl HashPartition {
    fn bind<E>(node: &Node, columns: &[ColumnDefinition], table: &[u8]) -> Result<Self, StatementError<E>> {
        let partition = node.partition().ok_or(StatementError::Unsupported)?;
        if !partition.elements.is_empty() || partition.subpartition.is_some() {
            return Err(StatementError::Unsupported);
        }
        // Counted hash partitions are physical tablets. A declarative hash
        // parent routes through the modulus and remainder of its children.
        let hash = partition.kind == parser::PartitionKind::Hash && partition.count.is_some();
        let whole_row = partition.kind == parser::PartitionKind::List && match partition.key_expressions() {
            [key] if key.row_cast().is_some() => key.row_cast().is_some_and(|(items,target)| {
                target == table && items.len() == columns.len() && items.iter().zip(columns).all(|(item,field)|
                    matches!(item.column_path(), Some([name]) if name.as_text() == field.name))
            }),
            [_] => partition.declared_column() == Some(table) && !columns.iter().any(|c| c.name == table),
            _ => false,
        };
        let slot = if whole_row && !columns.is_empty() {
            0
        } else if let Some(name) = partition.hash_column().or_else(|| partition.declared_column()) {
            columns.iter().position(|column| catalog_metadata::name_matches(false, &column.name, name))
                .ok_or(StatementError::UnknownColumn)?
        } else if partition.kind == parser::PartitionKind::Range {
            let first = partition.key_expressions().first().ok_or(StatementError::Unsupported)?;
            columns.iter().position(|column| first.references_unqualified_column(&|name|
                catalog_metadata::name_matches(false, &column.name, name))).ok_or(StatementError::Unsupported)?
        } else {
            return Err(StatementError::Unsupported);
        };
        if (hash && !matches!(columns[slot].data_type, ColumnKind::Signed(_)))
            || columns.iter().enumerate().any(|(i, column)| column.key_position != 0 && i != slot)
        {
            return Err(StatementError::Unsupported);
        }
        let count = if hash { partition.count.ok_or(StatementError::Unsupported)? } else { 1 };
        if !(1..=65_536).contains(&count) {
            return Err(StatementError::InvalidArgument);
        }
        Ok(Self { slot, count: count as usize, hash, whole_row })
    }
}

pub struct InlineIndex {
    pub name: Vec<u8>,
    pub slot: usize,
}

impl<'sql> CreateTable<'sql> {
    pub fn invalid_default(&self) -> Option<&Node> {
        self.elements.iter().filter_map(Node::as_column_definition)
            .flat_map(|column| column.attributes).find_map(Node::invalid_default_operand)
    }

    pub fn row_types(&self) -> impl Iterator<Item = (usize, &'sql [u8], &'sql [u8])> + '_ {
        self.elements.iter().filter_map(Node::as_column_definition).enumerate().filter_map(|(slot, column)| {
            let [name] = parser::name_parts(column.name) else { return None };
            (column.data_type.kind() == NodeKind::RelationType)
                .then(|| (slot, name.as_text(), column.data_type.as_text()))
        })
    }


    pub fn query_source(&self, source: &'sql [u8], settings: crate::CompileSettings) -> Option<crate::QuerySource<'sql>> {
        self.query.as_ref().map(|query| crate::QuerySource {
            node: query.statement,
            source,
            settings,
        })
    }

    pub fn bind_checks<E>(&self, columns: &[catalog_metadata::Column]) -> Result<Vec<CheckConstraint>, StatementError<E>> {
        let catalog = crate::catalog::Snapshot::new(|_: &catalog_metadata::TableName<'_>| {
            Ok::<_, ()>(catalog_metadata::RelationLookup::Missing)
        }, false);
        let context = crate::CompileSettings::default().binding(self.target.database.unwrap_or_default(), false);
        let ids = columns.iter().map(|column| column.id).collect::<Vec<_>>();
        let mut checks = Vec::<CheckConstraint>::new();
        for element in self.elements {
            let nodes = element.as_column_definition().map_or(std::slice::from_ref(element), |column| column.attributes);
            for check in nodes.iter().filter_map(Node::check_constraint) {
                let bound = binding::ddl::bind_check(check.expression, columns, context, &catalog)
                    .ok_or(StatementError::Unsupported)?;
                let expression = codegen::lower_stored_expression(&bound, &ids).map_err(|_| StatementError::Unsupported)?;
                let name = if let Some(name) = check.name {
                    String::from_utf8_lossy(name).into_owned()
                } else {
                    let mut base = String::from_utf8_lossy(self.target.name).into_owned();
                    if let Some(column) = columns.iter().find(|column| check.expression.references_unqualified_column(
                        &|name| catalog_metadata::name_matches(false, &column.name, name))) {
                        base.push('_');
                        base.push_str(&String::from_utf8_lossy(&column.name));
                    }
                    base.push_str("_check");
                    let mut name = base.clone();
                    let mut suffix = 1;
                    while checks.iter().any(|check| check.name == name) {
                        name = format!("{base}{suffix}");
                        suffix += 1;
                    }
                    name
                };
                if checks.iter().any(|check| check.name == name) {
                    return Err(StatementError::InvalidArgument);
                }
                checks.push(CheckConstraint { name, expression, enforced: check.enforced, validated: check.enforced && check.not_valid.is_none() });
            }
        }
        Ok(checks)
    }

    pub fn unknown_partition_strategy(&self) -> Option<&Node> {
        self.partition.and_then(Node::unknown_partition_strategy)
    }

    pub fn column_type_node(&self, name: &[u8]) -> Option<&Node> {
        self.elements.iter().filter_map(Node::as_column_definition)
            .find(|column| matches!(parser::name_parts(column.name), [field] if field.as_text() == name))
            .map(|column|column.data_type)
    }

    pub fn partition_key(&self) -> Option<parser::PartitionSyntax<'_>> {
        self.partition.and_then(Node::partition)
    }

    pub fn named_types(&self) -> impl Iterator<Item=&Node> + '_ {
        self.elements.iter().filter_map(Node::as_column_definition)
            .map(|column| column.data_type).filter(|ty|ty.kind()==NodeKind::RelationType)
    }

    pub fn column_spans(&self) -> impl Iterator<Item=parser::Span> + '_ {
        self.elements.iter().filter(|n| n.as_column_definition().is_some()).map(Node::span)
    }

    pub fn has_non_inherited_check(&self) -> bool {
        self.elements.iter().filter_map(Node::check_constraint).any(|check| check.no_inherit)
    }

    pub fn has_hash_partition_count(&self) -> bool {
        self.partition.and_then(Node::partition).is_some_and(|part|
            part.kind == parser::PartitionKind::Hash && part.count.is_some())
    }

    pub fn is_partitioned(&self) -> bool {
        self.partition.is_some()
    }

    /// Bind column and inline index declarations after the caller authorizes the target.
    pub fn bind_elements<E>(&self) -> Result<CreateTableElements, StatementError<E>> {
        self.bind_elements_for_storage(false)
    }

    pub fn bind_elements_for_storage<E>(&self, allow_lobs: bool) -> Result<CreateTableElements, StatementError<E>> {
        let (indexes, elements): (Vec<_>, Vec<_>) = self.elements.iter()
            .partition(|element| matches!(element.table_index_source(), Some(TableIndexSource::Explicit(_))));
        let columns = elements.into_iter().filter(|element| element.check_constraint().is_none());
        let columns = binding::ddl::bind_columns_with_lobs(columns, allow_lobs, true).map_err(|error| match error {
            binding::ddl::ColumnError::Unsupported => StatementError::Unsupported,
            binding::ddl::ColumnError::UnknownColumn => StatementError::UnknownColumn,
        })?;
        let indexes = bind_inline_indexes(&indexes, &columns)?;
        let partition = self.partition.map(|node| HashPartition::bind(node, &columns, self.target.name)).transpose()?;
        Ok(CreateTableElements { columns, indexes, partition })
    }
}

fn bind_inline_indexes<E>(elements: &[&Node], columns: &[ColumnDefinition]) -> Result<Vec<InlineIndex>, StatementError<E>> {
    use catalog_metadata::name_matches;

    let mut indexes = Vec::<InlineIndex>::new();
    for element in elements {
        let Some(TableIndexSource::Explicit(index)) = element.table_index_source() else {
            return Err(StatementError::Unsupported);
        };
        let name = index.name.filter(|name| !name.is_empty() && name.len() <= 64 && !name.contains(&0))
            .ok_or(StatementError::Unsupported)?;
        let mut keys = index.columns();
        let key = keys.next().ok_or(StatementError::Unsupported)?;
        if index.kind != IndexKind::Normal || index.method != IndexMethod::Default
            || index.partition.is_some() || !index.options.is_empty() || keys.len() != 0
            || key.prefix.is_some() || key.explicit_direction
        {
            return Err(StatementError::Unsupported);
        }
        if indexes.iter().any(|other| name_matches(false, &other.name, name)) {
            return Err(StatementError::DuplicateIndex);
        }
        let column = key.plain_name.ok_or(StatementError::Unsupported)?;
        let slot = columns.iter().position(|item| name_matches(false, &item.name, column))
            .ok_or(StatementError::UnknownColumn)?;
        if columns[slot].key_position != 0 || !columns[slot].data_type.supports_native_index_key() {
            return Err(StatementError::Unsupported);
        }
        indexes.push(InlineIndex { name: name.to_vec(), slot });
    }
    Ok(indexes)
}
