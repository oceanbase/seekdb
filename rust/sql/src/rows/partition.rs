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

use super::{Access, Partition, QueryError, Table, Value};
use parser::{LiteralKind, Node, PartitionBoundSyntax};

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Null,
    Integer(i64),
    Text(Vec<u8>),
}

impl Key {
    fn literal(node: &Node) -> Result<Self, QueryError> {
        if let Some(unary) = node.as_unary() {
            let Self::Integer(value) = Self::literal(unary.operand())? else {
                return Err(QueryError::Unsupported);
            };
            return match unary.operator() {
                parser::UnaryOperator::Minus => value
                    .checked_neg()
                    .map(Self::Integer)
                    .ok_or(QueryError::Unsupported),
                parser::UnaryOperator::Plus => Ok(Self::Integer(value)),
                _ => Err(QueryError::Unsupported),
            };
        }
        let literal = node.literal().ok_or(QueryError::Unsupported)?;
        match literal.kind {
            LiteralKind::Null => Ok(Self::Null),
            LiteralKind::Integer => Ok(Self::Integer(literal.integer as i64)),
            LiteralKind::String => Ok(Self::Text(literal.text.to_vec())),
            _ => Err(QueryError::Unsupported),
        }
    }

    fn from_value(value: &Value) -> Result<Self, QueryError> {
        match value {
            Value::Signed(value) => Ok(Self::Integer(*value)),
            Value::Text(value, _) => Ok(Self::Text(value.to_vec())),
            Value::Null => Ok(Self::Null),
            _ => Err(QueryError::Unsupported),
        }
    }
}

#[derive(Clone)]
enum Bound {
    List(Vec<Key>),
    Range(Option<Key>, Option<Key>),
    Default,
}

impl Bound {
    fn bind(bound: PartitionBoundSyntax<'_>) -> Result<Self, QueryError> {
        Ok(match bound {
            PartitionBoundSyntax::Default => Self::Default,
            PartitionBoundSyntax::List(values) => {
                Self::List(values.iter().map(Key::literal).collect::<Result<_, _>>()?)
            }
            PartitionBoundSyntax::Range(lower, upper) => Self::Range(
                lower.map(Key::literal).transpose()?,
                upper.map(Key::literal).transpose()?,
            ),
        })
    }

    fn contains(&self, key: &Key) -> bool {
        match self {
            Self::List(keys) => keys.contains(key),
            Self::Range(lower, upper) => {
                *key != Key::Null
                    && lower.as_ref().is_none_or(|v| v <= key)
                    && upper.as_ref().is_none_or(|v| key < v)
            }
            Self::Default => false,
        }
    }
}

#[derive(Clone)]
pub(super) struct Routing {
    slot: usize,
    destinations: Vec<(Bound, usize)>,
    default: Option<usize>,
}

impl Table {
    pub(super) fn bind_children(
        &mut self,
        access: &Access<'_>,
        database: &str,
        slot: usize,
    ) -> Result<(), QueryError> {
        let mut destinations = Vec::new();
        let mut default = None;
        let children = access
            .instance
            .list_tables(&access.snapshot, database)
            .map_err(QueryError::storage)?;
        for child in children {
            let Some(source) = child.table.postgres_definition.as_deref() else {
                continue;
            };
            let Ok(parsed) = parser::parse(
                source,
                parser::SqlMode::postgres(),
                parser::ParseMode::Sql,
                parser::StackBounds {
                    low: 0,
                    high: usize::MAX,
                },
            ) else {
                continue;
            };
            let Some(partition) = parsed.root().create_partition() else {
                continue;
            };
            if partition.parent.table.as_text() != self.name.as_bytes() {
                continue;
            }
            let ordinal = self.partitions.len();
            let bound = Bound::bind(partition.bound)?;
            if matches!(bound, Bound::Default) {
                if default.replace(ordinal).is_some() {
                    return Err(QueryError::InvalidRow);
                }
            } else {
                destinations.push((bound, ordinal));
            }
            let statement = sql_engine::parse_statement(
                &child.table.definition,
                sql_engine::StackBounds {
                    low: 0,
                    high: usize::MAX,
                },
                sql_engine::CompileSettings::postgres(),
            )
            .map_err(|_| QueryError::InvalidRow)?;
            let sql_engine::Statement::Ddl {
                command: sql_engine::DdlStatement::CreateTable(create),
                ..
            } = statement.classify::<()>().map_err(|_| QueryError::InvalidRow)?
            else {
                return Err(QueryError::InvalidRow);
            };
            let elements = create
                .bind_elements_for_storage::<()>(true)
                .map_err(|_| QueryError::InvalidRow)?;
            let layout = Self::layout_for(elements.columns)?;
            if elements.partition.is_some()
                || layout.columns.len() != self.columns.len()
                || layout
                    .columns
                    .iter()
                    .zip(&self.columns)
                    .any(|(child, parent)| child.name != parent.name || child.ty.scalar != parent.ty.scalar)
            {
                return Err(QueryError::Unsupported);
            }
            self.partitions.push(Partition {
                target: transaction::WriteTarget {
                    tablet: child.table.tablet,
                    schema_version: Some(child.table.revision),
                },
                plans: super::IndexPlan::load(&child.table.indexes, &self.columns)?,
                indexes: child.table.indexes,
                child: Some(super::ChildPartition {
                    name: child.name,
                    checks: layout.checks(&create)?,
                    required: layout
                        .columns
                        .into_iter()
                        .map(|column| column.not_null_for_read)
                        .collect(),
                }),
            });
        }
        if !destinations.is_empty() || default.is_some() {
            self.routing = Some(Routing {
                slot,
                destinations,
                default,
            });
        }
        Ok(())
    }

    pub(super) fn destination(&self, routing: &Routing, row: &[Value]) -> Result<usize, QueryError> {
        let key = Key::from_value(row.get(routing.slot).ok_or(QueryError::InvalidRow)?)?;
        routing
            .destinations
            .iter()
            .find_map(|(bound, ordinal)| bound.contains(&key).then_some(*ordinal))
            .or(routing.default)
            .ok_or_else(|| {
                let column = String::from_utf8_lossy(&self.columns[routing.slot].name);
                let value = match key {
                    Key::Null => "null".to_owned(),
                    Key::Integer(n) => n.to_string(),
                    Key::Text(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                };
                QueryError::semantic(
                    "23514",
                    format!("no partition of relation {:?} found for row", self.name),
                )
                .detailed(format!(
                    "Partition key of the failing row contains ({column}) = ({value})."
                ))
            })
    }

    pub(crate) fn validate_default(
        &self,
        access: &Access<'_>,
        default: &str,
        slot: usize,
        bound: PartitionBoundSyntax<'_>,
    ) -> Result<(), QueryError> {
        use executor::ScanReader;
        let bound = Bound::bind(bound)?;
        let storage = access.prepare(self)?;
        let mut cursor = storage.cursor(super::Lookup::Base(executor::ScanBounds::Full));
        while let Some((_, row)) = cursor.next_row()? {
            let key = Key::from_value(row.values().get(slot).ok_or(QueryError::InvalidRow)?)?;
            if bound.contains(&key) {
                return Err(QueryError::semantic("23514",
                    format!("updated partition constraint for default partition {default:?} would be violated by some row")));
            }
        }
        Ok(())
    }
}
