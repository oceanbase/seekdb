// Copyright (c) 2025 OceanBase.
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

use super::{checks, parse, table_name, DdlStatement, QueryError, Session, Statement, TableReference};
use catalog_metadata::column_history::ColumnKind;
use parser::{CreatePartitionSyntax, PartitionBoundSyntax, PartitionKind};

pub(crate) fn parent_name(source: &[u8]) -> Option<String> {
    let parsed = parser::parse(
        source,
        parser::SqlMode::postgres(),
        parser::ParseMode::Sql,
        parser::StackBounds {
            low: 0,
            high: usize::MAX,
        },
    )
    .ok()?;
    let partition = parsed.root().create_partition()?;
    String::from_utf8(partition.parent.table.as_text().to_vec()).ok()
}

fn validate_bound_expression(node: &parser::Node) -> Result<(), QueryError> {
    use parser::NodeKind;
    if let Some(bad) = node.invalid_stored_operand(false) {
        let (code, message) = match bad.kind() {
            NodeKind::Column => (
                "42703",
                "cannot use column reference in partition bound expression",
            ),
            NodeKind::Select => ("0A000", "cannot use subquery in partition bound"),
            NodeKind::Function => (
                "0A000",
                "set-returning functions are not allowed in partition bound",
            ),
            NodeKind::WindowFunction => ("42P20", "window functions are not allowed in partition bound"),
            _ => ("0A000", "aggregate functions are not allowed in partition bound"),
        };
        let position = if bad.kind() == NodeKind::Select {
            node.span().start
        } else {
            bad.span().start
        };
        return Err(QueryError::semantic(code, message).positioned(position + 1));
    }
    if let Some((value, _)) = node.explicit_collation() {
        if value
            .literal()
            .is_some_and(|v| v.kind == parser::LiteralKind::Integer)
            || sql_engine::compile_index_expression(value, &[])
                .is_some_and(|(ty, _)| matches!(ty, sql_types::SqlType::Integer(_)))
        {
            return Err(
                QueryError::semantic("0A000", "collations are not supported by type integer")
                    .positioned(node.collation_span().unwrap_or(node.span()).start + 1),
            );
        }
    }
    Ok(())
}

pub(super) fn validate_parent(table: &sql_engine::CreateTable<'_>) -> Result<(), QueryError> {
    if table.inheritance.is_some() {
        return Err(QueryError::semantic(
            "0A000",
            "cannot create partitioned table as inheritance child",
        ));
    }
    if table.has_non_inherited_check() {
        return Err(QueryError::semantic(
            "0A000",
            format!(
                "cannot add NO INHERIT constraint to partitioned table {:?}",
                String::from_utf8_lossy(table.target.name)
            ),
        ));
    }
    if let Ok(elements) = table.bind_elements_for_storage::<QueryError>(true) {
        if let Some(key) = elements.partition {
            if matches!(
                elements.columns[key.slot].data_type,
                ColumnKind::Domain(sql_types::DomainType::Point)
            ) {
                return Err(QueryError::semantic("0A000","data type point has no default operator class for access method \"btree\"")
                    .hinted("You must specify a btree operator class or define a default btree operator class for the data type."));
            }
        }
    }
    Ok(())
}

impl Session {
    pub(super) fn create_partition(
        &mut self,
        child: CreatePartitionSyntax<'_>,
        source: &[u8],
        declared: &[u8],
    ) -> Result<(), QueryError> {
        match child.bound {
            PartitionBoundSyntax::List([]) => {
                return Err(QueryError::semantic("42601", "syntax error at or near \")\"")
                    .positioned(child.bound_span.end + 1))
            }
            PartitionBoundSyntax::TupleRange(lower, upper) => {
                for node in lower.iter().chain(upper) {
                    validate_bound_expression(node)?;
                }
            }
            PartitionBoundSyntax::List(values) => {
                for node in values {
                    validate_bound_expression(node)?;
                }
            }
            PartitionBoundSyntax::Range(lower, upper) => {
                for node in lower.into_iter().chain(upper) {
                    validate_bound_expression(node)?;
                }
            }
            PartitionBoundSyntax::Hash { .. } | PartitionBoundSyntax::Default => {}
        }
        let reference = TableReference {
            database: child.parent.database.map(parser::Node::as_text),
            name: child.parent.table.as_text(),
        };
        let selected = self.database.clone();
        let name = table_name(selected.as_bytes(), reference)?;
        let access = self.read_access(name.database.as_bytes())?;
        let parent = self
            .instance
            .find_table(&access.snapshot, name)
            .map_err(QueryError::storage)?
            .ok_or_else(|| {
                QueryError::semantic("42P01", format!("relation {:?} does not exist", name.table))
            })?;
        let parsed = parse(&parent.definition, self.compile_settings())?;
        let Statement::Ddl {
            command: DdlStatement::CreateTable(schema),
            ..
        } = parsed.classify::<QueryError>().map_err(QueryError::plan)?
        else {
            return Err(QueryError::InvalidRow);
        };
        let Some(key) = schema.partition_key() else {
            return Err(QueryError::semantic(
                "0A000",
                format!("{:?} is not partitioned", name.table),
            ));
        };
        if schema.temporary != child.temporary {
            let reason = if schema.temporary {
                "cannot create a permanent relation as partition of temporary relation"
            } else {
                "cannot create a temporary relation as partition of permanent relation"
            };
            let parent=parent_name(declared).unwrap_or_else(||name.table.to_owned());
            return Err(QueryError::semantic("0A000", format!("{reason} {parent:?}")));
        }
        let mut seen = std::collections::HashSet::new();
        for (column, _) in child.overrides() {
            let label = String::from_utf8_lossy(column);
            if !seen.insert(column) {
                return Err(QueryError::semantic(
                    "42701",
                    format!("column {label:?} specified more than once"),
                ));
            }
            if schema.column_type_node(column).is_none() {
                return Err(QueryError::semantic(
                    "42703",
                    format!("column {label:?} does not exist"),
                ));
            }
        }
        if let Some(key) = child.partition_key() {
            for term in key.key_expressions() {
                if let Some([column]) = term.partition_term().0.column_path() {
                    if schema.column_type_node(column.as_text()).is_none() {
                        let label = String::from_utf8_lossy(column.as_text());
                        return Err(QueryError::semantic(
                            "42703",
                            format!("column {label:?} named in partition key does not exist"),
                        )
                        .positioned(column.span().start + 1));
                    }
                }
            }
        }
        match (key.kind, child.bound) {
            (PartitionKind::Hash, PartitionBoundSyntax::Default) => {
                return Err(QueryError::semantic(
                    "0A000",
                    "a hash-partitioned table may not have a default partition",
                ))
            }
            (PartitionKind::Hash, PartitionBoundSyntax::Hash { .. })
            | (
                PartitionKind::Range,
                PartitionBoundSyntax::Range(..)
                | PartitionBoundSyntax::TupleRange(..)
                | PartitionBoundSyntax::Default,
            )
            | (PartitionKind::List, PartitionBoundSyntax::List(_) | PartitionBoundSyntax::Default) => {}
            (kind @ (PartitionKind::Range | PartitionKind::List | PartitionKind::Hash), _) => {
                let strategy = if kind == PartitionKind::Range {
                    "range"
                } else if kind == PartitionKind::Hash {
                    "hash"
                } else {
                    "list"
                };
                return Err(QueryError::semantic(
                    "0A000",
                    format!("invalid bound specification for a {strategy} partition"),
                )
                .positioned(child.bound_span.start + 1));
            }
            _ => return Err(QueryError::Unsupported),
        }
        // Freeze statement-time bounds in the catalog so loading a partition
        // after restart uses the same interval as the original validation.
        let nodes: Vec<_> = match child.bound {
            PartitionBoundSyntax::TupleRange(lower, upper) => lower.iter().chain(upper).collect(),
            PartitionBoundSyntax::List(values) => values.iter().collect(),
            PartitionBoundSyntax::Range(a, b) => a.into_iter().chain(b).collect(),
            PartitionBoundSyntax::Hash { .. } | PartitionBoundSyntax::Default => vec![],
        };
        let mut frozen = None;
        let clock = sql_engine::StatementTime::capture();
        for node in nodes.into_iter().rev() {
            let Some((_, precision)) = node.statement_timestamp() else {
                continue;
            };
            if precision > 6 {
                return Err(QueryError::Unsupported);
            }
            let micros = clock
                .evaluation(None)
                .statement_timestamp
                .ok_or(QueryError::InvalidRow)?;
            let unit = 10i64.pow(6 - precision as u32);
            let dt = row_data::CalendarDateTime::from_epoch(Some((micros + unit / 2) / unit * unit))
                .ok_or(QueryError::InvalidRow)?;
            let literal = format!(
                "'{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:06}'",
                dt.date.year, dt.date.month, dt.date.day, dt.hour, dt.minute, dt.second, dt.microsecond
            );
            let span = node.span();
            frozen
                .get_or_insert_with(|| source.to_vec())
                .splice(span.start..span.end, literal.bytes());
        }
        let source = frozen.as_deref().unwrap_or(source);
        let parsed_bound;
        let child = if frozen.is_some() {
            parsed_bound = parse(source, self.compile_settings())?;
            parsed_bound.create_partition().ok_or(QueryError::InvalidRow)?
        } else {
            child
        };
        access.table(reference)?.validate_partition(&access, &child)?;
        // A partition inherits column declarations, including their original
        // type parameters and defaults. Use AST spans so quoted commas survive.
        let mut definition = if child.temporary {
            b"CREATE TEMP TABLE \"".to_vec()
        } else {
            b"CREATE TABLE \"".to_vec()
        };
        for &byte in child.name.table.as_text() {
            if byte == b'"' {
                definition.push(byte);
            }
            definition.push(byte);
        }
        definition.extend_from_slice(b"\" (");
        for (i, span) in schema.column_spans().enumerate() {
            if i != 0 {
                definition.push(b',');
            }
            definition.extend_from_slice(
                parent
                    .definition
                    .get(span.start..span.end)
                    .ok_or(QueryError::InvalidRow)?,
            );
        }
        definition.push(b')');
        for (name, attributes) in child.overrides() {
            use parser::NodeKind;
            use sql_engine::ColumnAttribute;
            for node in attributes {
                let change = match node.kind() {
                    NodeKind::NotNull => ColumnAttribute::NotNull(true),
                    NodeKind::ColumnDefault => ColumnAttribute::Default(Some(node)),
                    NodeKind::Collation if matches!(node.as_text(), b"POSIX" | b"C" | b"default") => continue,
                    _ => return Err(QueryError::Unsupported),
                };
                definition = super::column_attribute::revise_definition(&definition, name, change, source)?;
            }
        }
        let mut definition =
            checks::partition_checks(definition, source, &parent.definition, &mut self.notices)?;
        if let Some(key) = child.subpartition {
            let span = key.span();
            definition.push(b' ');
            definition.extend_from_slice(source.get(span.start..span.end).ok_or(QueryError::Syntax)?);
        }
        let parsed = parse(&definition, self.compile_settings())?;
        let Statement::Ddl {
            command: DdlStatement::CreateTable(schema),
            ..
        } = parsed.classify::<QueryError>().map_err(QueryError::plan)?
        else {
            return Err(QueryError::InvalidRow);
        };
        if schema.is_partitioned() {
            self.validate_partition_key(&schema)?;
        }
        self.publish_table(schema, &definition, source)?;
        Ok(())
    }
}

impl Session {
    pub(super) fn attach_default(
        &mut self,
        parent: TableReference<'_>,
        child: TableReference<'_>,
    ) -> Result<(), QueryError> {
        self.with_schema_change(|session, tx| {
            let database = session.database.as_bytes();
            let parent_name = table_name(database, parent)?;
            let child_name = table_name(database, child)?;
            if parent_name.database != child_name.database || parent_name.table == child_name.table {
                return Err(QueryError::Unsupported);
            }
            let instance = &session.instance;
            let snapshot = instance
                .engine()
                .snapshot(Some(tx))
                .map_err(QueryError::Transaction)?;
            let lookup = |name| {
                instance
                    .find_table(&snapshot, name)
                    .map_err(QueryError::storage)?
                    .ok_or(QueryError::UnknownTable)
            };
            let base = lookup(parent_name)?;
            let candidate = lookup(child_name)?;
            let settings = session.compile_settings();
            let parsed = parse(&base.definition, settings)?;
            let Statement::Ddl {
                command: DdlStatement::CreateTable(schema),
                ..
            } = parsed.classify::<QueryError>().map_err(QueryError::plan)?
            else {
                return Err(QueryError::InvalidRow);
            };
            if !schema
                .partition_key()
                .is_some_and(|key| key.declared_column().is_some())
            {
                return Err(QueryError::semantic(
                    "0A000",
                    format!("{:?} is not partitioned", parent_name.table),
                ));
            }
            let physical = parse(&candidate.definition, settings)?;
            let Statement::Ddl {
                command: DdlStatement::CreateTable(target),
                ..
            } = physical.classify::<QueryError>().map_err(QueryError::plan)?
            else {
                return Err(QueryError::InvalidRow);
            };
            if target.is_partitioned()
                || target.temporary != schema.temporary
                || target.unlogged != schema.unlogged
            {
                return Err(QueryError::Unsupported);
            }
            if candidate
                .postgres_definition
                .as_deref()
                .is_some_and(|source| parse(source, settings).is_ok_and(|p| p.create_partition().is_some()))
            {
                return Err(QueryError::semantic(
                    "42809",
                    format!("{:?} is already a partition", child_name.table),
                ));
            }
            let access = super::Access {
                instance,
                snapshot,
                database,
            };
            let parent_table = access.table(parent)?;
            let child_table = access.table(child)?;
            parent_table.check_default_candidate(&child_table)?;
            let quote = |name: &str| format!("\"{}\"", name.replace('"', "\"\""));
            let original = format!(
                "CREATE TABLE {} PARTITION OF {} DEFAULT",
                quote(child_name.table),
                quote(parent_name.table)
            );
            instance
                .revise_table_definitions(
                    Some(tx),
                    child_name,
                    candidate.revision,
                    &candidate.definition,
                    original.as_bytes(),
                )
                .map_err(QueryError::storage)?;
            session.validate_rows(tx, &candidate, &child_table, |row| {
                parent_table.check_default_row(row)
            })
        })
    }
}

impl Session {
    pub(super) fn validate_partition_key(
        &self,
        table: &sql_engine::CreateTable<'_>,
    ) -> Result<(), QueryError> {
        use parser::NodeKind;
        if let Some(name) = table.unknown_partition_strategy() {
            return Err(QueryError::semantic(
                "0A000",
                format!(
                    "unrecognized partitioning strategy {:?}",
                    String::from_utf8_lossy(name.as_text())
                ),
            )
            .positioned(name.span().start + 1));
        }
        let Some(partition) = table.partition_key() else {
            return Ok(());
        };
        if !matches!(
            partition.kind,
            PartitionKind::List | PartitionKind::Range | PartitionKind::Hash
        ) || partition.count.is_some()
        {
            return Ok(());
        }
        let keys = partition.key_expressions();
        if partition.kind == PartitionKind::List && keys.len() != 1 {
            return Err(QueryError::semantic(
                "0A000",
                "cannot use \"list\" partition strategy with more than one column",
            ));
        }
        for (i, term) in keys.iter().enumerate() {
            let (expr, opclass) = term.partition_term();
            if let Some(node) = expr.invalid_stored_operand(true) {
                let message = match node.kind() {
                    NodeKind::Select => "cannot use subquery in partition key expression",
                    NodeKind::WindowFunction => {
                        "window functions are not allowed in partition key expressions"
                    }
                    NodeKind::Function => {
                        "set-returning functions are not allowed in partition key expressions"
                    }
                    _ => "aggregate functions are not allowed in partition key expressions",
                };
                return Err(QueryError::semantic("0A000", message));
            }
            let pseudo = if expr.row_expression().is_some() {
                Some("record")
            } else if expr
                .literal()
                .is_some_and(|v| v.kind == parser::LiteralKind::String)
            {
                Some("unknown")
            } else {
                None
            };
            if let Some(ty) = pseudo {
                return Err(QueryError::semantic(
                    "42804",
                    format!("partition key column {} has pseudo-type {ty}", i + 1),
                ));
            }
            if let Some([column]) = expr.column_path() {
                let name = column.as_text();
                let ty = table.column_type_node(name);
                if let Some(opclass) = opclass {
                    if ty.and_then(parser::Node::declared_type).is_some_and(|ty| {
                        ty.name == parser::TypeName::Geometry && ty.geometry == parser::GeometryType::Point
                    }) {
                        return Err(QueryError::semantic(
                            "42704",
                            format!(
                                "operator class {:?} does not exist for access method \"btree\"",
                                String::from_utf8_lossy(opclass.as_text())
                            ),
                        ));
                    }
                }
                if ty.is_none() && name != table.target.name && table.inheritance.is_none() {
                    let label = String::from_utf8_lossy(name);
                    let error = if matches!(
                        name,
                        b"xmin" | b"xmax" | b"cmin" | b"cmax" | b"ctid" | b"tableoid"
                    ) {
                        QueryError::semantic(
                            "0A000",
                            format!("cannot use system column {label:?} in partition key"),
                        )
                    } else {
                        QueryError::semantic(
                            "42703",
                            format!("column {label:?} named in partition key does not exist"),
                        )
                    };
                    return Err(error.positioned(column.span().start + 1));
                }
            }
            if let Some((name, _)) = expr.unqualified_function() {
                if let Some(function) = self.functions.get(name) {
                    if function.returns_setof {
                        return Err(QueryError::semantic(
                            "0A000",
                            "set-returning functions are not allowed in partition key expressions",
                        ));
                    }
                    if function.mutable {
                        return Err(QueryError::semantic(
                            "42P17",
                            "functions in partition key expression must be marked IMMUTABLE",
                        ));
                    }
                }
            }
            if !expr.references_unqualified_column(&|_| true)
                && (expr.literal().is_some() || expr.unqualified_function().is_some())
            {
                return Err(QueryError::semantic(
                    "0A000",
                    "cannot use constant expression as partition key",
                ));
            }
        }
        Ok(())
    }
}
