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
use catalog_metadata::Column;
use parser::{LiteralKind, Node, PartitionBoundSyntax};
use sql_types::column::ScalarType;

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Min,
    Null,
    Integer(i64),
    Text(Vec<u8>),
    Tuple(Vec<Key>),
    Max,
}

impl Access<'_> {
    pub(crate) fn select_tableoid(
        &self,
        target: crate::compiler::TableReference<'_>,
        query: crate::compiler::QuerySource<'_>,
    ) -> Result<crate::session::SettingsResult, QueryError> {
        use executor::ScanReader;
        let table = self.table(target)?;
        let storage = self.prepare(&table)?;
        let mut cursor = storage.cursor(super::Lookup::Base(executor::ScanBounds::Full));
        let mut rows = Vec::new();
        while let Some((at, row)) = cursor.next_row()? {
            let name = table.partitions[at.partition]
                .child
                .as_ref()
                .map_or(&table.name, |c| &c.name);
            let mut values = row.values().to_vec();
            values.push(crate::settings_view::text(name.as_str()));
            rows.push(values);
        }
        let mut columns = table.columns.clone();
        for (slot, column) in columns.iter_mut().enumerate() {
            column.id = slot as u64;
        }
        columns.push(Column {
            id: columns.len() as u64,
            name: b"tableoid".to_vec(),
            visibility: catalog_metadata::ColumnVisibility::Visible,
            not_null_for_read: true,
            auto_increment: false,
            generated: false,
            ty: crate::settings_view::text_type(false),
        });
        crate::settings_view::select_rows(self.database, query, self.database, target.name, columns, rows)
    }
}

impl Key {
    fn record(values: &[Value], record: &super::record::Record) -> Result<Self, QueryError> {
        let fields = values
            .iter()
            .zip(&record.fields)
            .map(|(value, column)| Self::from_value(value, column))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self::Tuple(fields))
    }

    fn display(&self) -> String {
        match self {
            Self::Min => "MINVALUE".into(),
            Self::Max => "MAXVALUE".into(),
            Self::Null => "null".into(),
            Self::Integer(n) => n.to_string(),
            Self::Text(t) => String::from_utf8_lossy(t).into_owned(),
            Self::Tuple(keys) => keys.iter().map(Self::display).collect::<Vec<_>>().join(", "),
        }
    }

    fn literal(node: &Node) -> Result<Self, QueryError> {
        if let Some((operand, ty)) = node.cast_parts() {
            if ty.name != parser::TypeName::Integer {
                return Err(QueryError::Unsupported);
            }
            let value = match Self::literal(operand)? {
                Self::Integer(n) => {
                    i32::try_from(n).map_err(|_| QueryError::semantic("22003", "integer out of range"))?
                }
                Self::Text(bytes) => std::str::from_utf8(&bytes)
                    .ok()
                    .and_then(|s| s.trim().parse().ok())
                    .ok_or_else(|| QueryError::semantic("22P02", "invalid input syntax for type integer"))?,
                Self::Null => return Ok(Self::Null),
                _ => return Err(QueryError::Unsupported),
            };
            return Ok(Self::Integer(i64::from(value)));
        }
        if let Some(("to_char", [number, pattern])) = node.unqualified_function() {
            let Self::Integer(n) = Self::literal(number)? else {
                return Err(QueryError::Unsupported);
            };
            let mask = pattern
                .literal()
                .filter(|l| l.kind == LiteralKind::String)
                .ok_or(QueryError::Unsupported)?
                .text;
            if mask.is_empty() || !mask.iter().all(|byte| matches!(byte, b'9' | b'0')) {
                return Err(QueryError::Unsupported);
            }
            let digits = n.unsigned_abs().to_string();
            let mut text = vec![if n < 0 { b'-' } else { b' ' }];
            if digits.len() > mask.len() {
                text.resize(mask.len() + 1, b'#');
            } else {
                let mut zero = false;
                for &byte in &mask[..mask.len() - digits.len()] {
                    zero |= byte == b'0';
                    text.push(if zero { b'0' } else { b' ' });
                }
                text.extend_from_slice(digits.as_bytes());
            }
            return Ok(Self::Text(text));
        }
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
        if let Some((_, expr)) = crate::compiler::compile_index_expression(node, &[]) {
            return match expr.evaluate(&[]).map_err(QueryError::Evaluation)? {
                Value::Signed(n) => Ok(Self::Integer(n)),
                Value::Unsigned(n) => i64::try_from(n)
                    .map(Self::Integer)
                    .map_err(|_| QueryError::Unsupported),
                Value::Null => Ok(Self::Null),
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

    fn typed(node: &Node, column: &Column) -> Result<Self, QueryError> {
        let node = node.explicit_collation().map_or(node, |(value, _)| value);
        let boolean = column.ty.scalar == ScalarType::Domain(sql_types::DomainType::Boolean);
        if boolean && node.literal().is_some_and(|v| v.kind == LiteralKind::Boolean) {
            return Ok(Self::Text(
                if node.is_false_literal() { b"f" } else { b"t" }.to_vec(),
            ));
        }
        if boolean && node.binary_expression().is_some() {
            if let Some(predicate) = crate::compiler::compile_partition_predicate(node) {
                return match predicate.evaluate(&[]).map_err(QueryError::Evaluation)? {
                    Value::Signed(v) => Ok(Self::Text(if v == 0 { b"f" } else { b"t" }.to_vec())),
                    Value::Null => Ok(Self::Null),
                    _ => Err(QueryError::Unsupported),
                };
            }
        }
        let key = Self::literal(node)?;
        match (key, column.ty.scalar) {
            (Key::Null, _) => Ok(Key::Null),
            (key, ScalarType::Domain(sql_types::DomainType::Money)) => {
                let cents = match key {
                    Key::Integer(n) => n.checked_mul(100),
                    Key::Text(s) => std::str::from_utf8(&s).ok().and_then(sql_types::money_cents),
                    _ => None,
                };
                cents
                    .map(Key::Integer)
                    .ok_or_else(|| QueryError::semantic("22P02", "invalid monetary amount"))
            }
            (Key::Integer(_), _) if boolean => Err(QueryError::semantic(
                "42804",
                format!(
                    "specified value cannot be cast to type boolean for column {:?}",
                    String::from_utf8_lossy(&column.name)
                ),
            )
            .positioned(node.span().start + 1)),
            (Key::Text(text), ScalarType::Date) => {
                match row_data::Temporal::parse_canonical_literal(
                    &text,
                    sql_types::TemporalType::Date,
                    row_data::DateRepresentation::Epoch,
                    row_data::FractionalSecondsMode::Round,
                ) {
                    Some(row_data::Temporal::Date(Some(days))) => Ok(Self::Integer(i64::from(days))),
                    _ => Err(QueryError::semantic("22007", "invalid date partition bound")),
                }
            }
            (Key::Text(text), ScalarType::MysqlDateTime | ScalarType::DateTime) => {
                match row_data::Temporal::parse_canonical_literal(
                    &text,
                    sql_types::TemporalType::DateTime(sql_types::FractionalSecondsPrecision::new(6).unwrap()),
                    row_data::DateRepresentation::Epoch,
                    row_data::FractionalSecondsMode::Round,
                ) {
                    Some(row_data::Temporal::DateTime(Some(value))) => Ok(Self::Integer(value)),
                    _ => Err(QueryError::semantic("22007", "invalid timestamp partition bound")),
                }
            }
            (Key::Text(text), ScalarType::Integer(_)) => {
                let s = std::str::from_utf8(&text).map_err(|_| QueryError::InvalidRow)?;
                s.trim().parse::<i64>().map(Self::Integer).map_err(|_| {
                    QueryError::semantic("22P02", format!("invalid input syntax for type integer: {s:?}"))
                        .positioned(node.span().start + 1)
                })
            }
            (key, _) => Ok(key),
        }
    }

    fn from_value(value: &Value, column: &Column) -> Result<Self, QueryError> {
        if let Value::Text(bytes, _) = value {
            if column.ty.scalar == ScalarType::Domain(sql_types::DomainType::Money) {
                return std::str::from_utf8(bytes)
                    .ok()
                    .and_then(sql_types::money_cents)
                    .map(Self::Integer)
                    .ok_or(QueryError::InvalidRow);
            }
        }
        match value {
            Value::Temporal(row_data::Temporal::Date(Some(days))) => Ok(Self::Integer(i64::from(*days))),
            Value::Temporal(row_data::Temporal::DateTime(Some(value))) => Ok(Self::Integer(*value)),
            Value::Signed(value) => Ok(Self::Integer(*value)),
            Value::Text(value, _) => Ok(Self::Text(value.to_vec())),
            Value::Null => Ok(Self::Null),
            _ => Err(QueryError::Unsupported),
        }
    }
}

#[derive(Clone)]
enum Bound {
    Hash { modulus: u64, remainder: u64 },
    List(Vec<Key>),
    Range(Option<Key>, Option<Key>),
    Default,
}

impl Bound {
    fn bind(bound: PartitionBoundSyntax<'_>, terms: &[Term]) -> Result<Self, QueryError> {
        let column = &terms.first().ok_or(QueryError::Unsupported)?.column;
        let width_error = |side| {
            QueryError::semantic(
                "42P17",
                format!("{side} must specify exactly one value per partitioning column"),
            )
        };
        let tuple = |nodes: &[Node]| -> Result<Option<Key>, QueryError> {
            let mut keys = Vec::new();
            for (node, term) in nodes.iter().zip(terms) {
                let key = match node.kind() {
                    parser::NodeKind::MinValue => Key::Min,
                    parser::NodeKind::MaxValue => Key::Max,
                    _ => Key::typed(node, &term.column)?,
                };
                if key == Key::Null {
                    return Err(QueryError::semantic(
                        "0A000",
                        "cannot specify NULL in range bound",
                    ));
                }
                if keys
                    .last()
                    .is_some_and(|prev| matches!(prev, Key::Min | Key::Max) && prev != &key)
                {
                    return Err(QueryError::semantic(
                        "42P17",
                        "inconsistent unbounded range suffix",
                    ));
                }
                keys.push(key);
            }
            Ok(Some(Key::Tuple(keys)))
        };
        Ok(match bound {
            PartitionBoundSyntax::TupleRange(a, b) => {
                if a.len() != terms.len() {
                    return Err(width_error("FROM"));
                }
                if b.len() != terms.len() {
                    return Err(width_error("TO"));
                }
                Self::Range(tuple(a)?, tuple(b)?)
            }
            PartitionBoundSyntax::Range(..) if terms.len() != 1 => return Err(width_error("FROM")),
            PartitionBoundSyntax::Hash { modulus, remainder } => {
                if modulus == 0 || modulus > i32::MAX as u64 {
                    return Err(QueryError::semantic(
                        "22023",
                        "modulus for hash partition must be an integer value greater than zero",
                    ));
                }
                if remainder >= modulus {
                    return Err(QueryError::semantic(
                        "22023",
                        "remainder for hash partition must be less than modulus",
                    ));
                }
                Self::Hash { modulus, remainder }
            }
            PartitionBoundSyntax::Default => Self::Default,
            PartitionBoundSyntax::List(values) => Self::List(
                values
                    .iter()
                    .map(|node| {
                        if let Some(record) = &terms[0].record {
                            let raw = if let Some((raw, ty)) = node.relation_cast() {
                                if ty != terms[0].label.as_bytes() {
                                    return Err(QueryError::semantic("42804", "partition row type mismatch"));
                                }
                                raw
                            } else {
                                node.literal()
                                    .filter(|v| v.kind == LiteralKind::String)
                                    .ok_or(QueryError::Unsupported)?
                                    .text
                            };
                            let mut values = Vec::new();
                            record.visit_fields(raw, &mut |field| values.push(field))?;
                            Key::record(&values, record)
                        } else {
                            Key::typed(node, column)
                        }
                    })
                    .collect::<Result<_, _>>()?,
            ),
            PartitionBoundSyntax::Range(lower, upper) => Self::Range(
                lower.map(|node| Key::typed(node, column)).transpose()?,
                upper.map(|node| Key::typed(node, column)).transpose()?,
            ),
        })
    }

    fn contains(&self, key: &Key) -> bool {
        match self {
            Self::Hash { modulus, remainder } => {
                let bucket = match key {
                    Key::Null => 0,
                    Key::Min | Key::Max | Key::Tuple(_) => return false,
                    // Use the same signed modulo as counted hash tablets.
                    Key::Integer(n) => n.rem_euclid(*modulus as i64) as u64,
                    // Stable FNV-1a over stored bytes, independent of process seeds.
                    Key::Text(bytes) => {
                        bytes.iter().fold(0xcbf29ce484222325u64, |hash, byte| {
                            (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
                        }) % modulus
                    }
                };
                bucket == *remainder
            }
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
    relation: String,
    nested: std::collections::BTreeMap<usize, Routing>,
    terms: Vec<Term>,
    destinations: Vec<(Bound, usize)>,
    default: Option<usize>,
}

#[derive(Clone)]
struct Term {
    column: Column,
    slot: usize,
    expression: Option<std::sync::Arc<scalar::PhysicalExpr>>,
    record: Option<super::record::Record>,
    label: String,
}

impl Term {
    fn direct(column: &Column, slot: usize) -> Self {
        Self {
            column: column.clone(),
            slot,
            expression: None,
            record: None,
            label: String::from_utf8_lossy(&column.name).into_owned(),
        }
    }

    fn compile(
        access: &Access<'_>,
        create: &crate::compiler::CreateTable<'_>,
        source: &[u8],
        columns: &[Column],
        slot: usize,
    ) -> Result<Vec<Self>, QueryError> {
        let key = create.partition_key().ok_or(QueryError::InvalidRow)?;
        if key.kind != parser::PartitionKind::Range {
            return Ok(vec![Self::direct(&columns[slot], slot)]);
        }
        key.key_expressions()
            .iter()
            .map(|term| {
                let (expr, _) = term.partition_term();
                let expr = expr.explicit_collation().map_or(expr, |(value, _)| value);
                if let Some([name]) = expr.column_path() {
                    let i = columns
                        .iter()
                        .position(|c| c.name == name.as_text())
                        .ok_or(QueryError::Unsupported)?;
                    return Ok(Self::direct(&columns[i], i));
                }
                let inlined = access.bind_partition_function(expr)?;
                let (ty, expression) = crate::compiler::compile_index_expression(inlined.as_ref().unwrap_or(expr), columns)
                    .ok_or(QueryError::Unsupported)?;
                let mut column = columns[slot].clone();
                column.ty.scalar = match ty {
                    sql_types::SqlType::Integer(integer) => ScalarType::Integer(integer),
                    sql_types::SqlType::Varchar(_) | sql_types::SqlType::Text(_) => {
                        crate::settings_view::text_type(false).scalar
                    }
                    _ => return Err(QueryError::Unsupported),
                };
                let text = |node: &Node| {
                    let span = node.span();
                    String::from_utf8_lossy(&source[span.start..span.end])
                        .trim()
                        .to_owned()
                };
                let label = match expr.binary_expression() {
                    Some((parser::BinaryOperator::Add, left, right)) => {
                        format!("({} + {})", text(left), text(right))
                    }
                    _ => text(expr),
                };
                Ok(Self {
                    column,
                    slot,
                    expression: Some(expression),
                    record: None,
                    label,
                })
            })
            .collect()
    }

    fn evaluate(terms: &[Self], row: &[Value]) -> Result<Key, QueryError> {
        if let Some(record) = terms.first().and_then(|term| term.record.as_ref()) {
            return Key::record(row, record);
        }
        let mut keys = Vec::with_capacity(terms.len());
        for term in terms {
            let value = match &term.expression {
                Some(expr) => &expr.evaluate(row).map_err(QueryError::Evaluation)?,
                None => row.get(term.slot).ok_or(QueryError::InvalidRow)?,
            };
            let key = Key::from_value(value, &term.column)?;
            if key == Key::Null || terms.len() == 1 {
                return Ok(key);
            }
            keys.push(key);
        }
        Ok(Key::Tuple(keys))
    }
}

impl Table {
    pub(super) fn bind_children(
        &mut self,
        access: &Access<'_>,
        database: &str,
        partition: crate::compiler::HashPartition,
        create: &crate::compiler::CreateTable<'_>,
        source: &[u8],
    ) -> Result<(), QueryError> {
        let mut terms = Term::compile(access, create, source, &self.columns, partition.slot)?;
        if partition.whole_row {
            terms[0].record = Some(access.record(0, create.target.name)?);
            terms[0].label = self.name.clone();
        }
        let mut nested = std::collections::BTreeMap::new();
        let mut destinations = Vec::new();
        let mut default = None;
        let children = access
            .instance
            .list_tables(&access.snapshot, database)
            .map_err(QueryError::catalog)?;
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
            let bound = Bound::bind(partition.bound, &terms)?;
            if matches!(bound, Bound::Default) {
                if default.replace(ordinal).is_some() {
                    return Err(QueryError::InvalidRow);
                }
            } else {
                destinations.push((bound, ordinal));
            }
            let statement = crate::compiler::parse_statement(
                &child.table.definition,
                crate::compiler::StackBounds {
                    low: 0,
                    high: usize::MAX,
                },
                crate::compiler::CompileSettings::postgres(),
            )
            .map_err(|_| QueryError::InvalidRow)?;
            let crate::compiler::Statement::Ddl {
                command: crate::compiler::DdlStatement::CreateTable(create),
                ..
            } = statement.classify::<()>().map_err(|_| QueryError::InvalidRow)?
            else {
                return Err(QueryError::InvalidRow);
            };
            let elements = create
                .bind_elements_for_storage::<()>(true)
                .map_err(|_| QueryError::InvalidRow)?;
            let layout = Self::layout_for(elements.columns)?;
            if layout.columns.len() != self.columns.len()
                || layout
                    .columns
                    .iter()
                    .zip(&self.columns)
                    .any(|(child, parent)| child.name != parent.name || child.ty.scalar != parent.ty.scalar)
            {
                return Err(QueryError::Unsupported);
            }
            let subtree = if let Some(partition) = elements.partition {
                if partition.hash {
                    return Err(QueryError::Unsupported);
                }
                Some(access.table(crate::compiler::TableReference {
                    database: Some(database.as_bytes()),
                    name: child.name.as_bytes(),
                })?)
            } else {
                None
            };
            self.partitions.push(Partition {
                target: engine::WriteTarget {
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
            if let Some(subtree) = subtree {
                // The child's own tablet occupies ordinal. Descendant ordinals
                // remain relative to it, in the same order as its scan targets.
                nested.insert(ordinal, subtree.routing.ok_or(QueryError::InvalidRow)?);
                self.partitions.extend(subtree.partitions.into_iter().skip(1));
            }
        }
        self.routing = Some(Routing {
            relation: self.name.clone(),
            nested,
            terms,
            destinations,
            default,
        });
        Ok(())
    }

    pub(super) fn destination(&self, routing: &Routing, row: &[Value]) -> Result<usize, QueryError> {
        let key = Term::evaluate(&routing.terms, row)?;
        let ordinal = routing
            .destinations
            .iter()
            .find_map(|(bound, ordinal)| bound.contains(&key).then_some(*ordinal))
            .or(routing.default)
            .ok_or_else(|| {
                let column = routing
                    .terms
                    .iter()
                    .map(|t| t.label.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                let value = key.display();
                QueryError::semantic(
                    "23514",
                    format!("no partition of relation {:?} found for row", routing.relation),
                )
                .detailed(format!(
                    "Partition key of the failing row contains ({column}) = ({value})."
                ))
            })?;
        if let Some(child) = routing.nested.get(&ordinal) {
            return Ok(ordinal + self.destination(child, row)?);
        }
        Ok(ordinal)
    }

    pub(crate) fn check_default_candidate(&self, child: &Table) -> Result<(), QueryError> {
        if self.routing.as_ref().is_some_and(|r| r.default.is_some()) {
            return Err(QueryError::semantic(
                "42P17",
                "partitioned table already has a default partition",
            ));
        }
        if self.columns.len() != child.columns.len()
            || self.columns.iter().zip(&child.columns).any(|(a, b)| {
                a.name != b.name || a.ty.scalar != b.ty.scalar || a.not_null_for_read && !b.not_null_for_read
            })
        {
            return Err(QueryError::semantic(
                "42804",
                "partition columns do not match parent table",
            ));
        }
        Ok(())
    }

    pub(crate) fn check_default_row(&self, row: &[Value]) -> Result<(), QueryError> {
        for check in &self.checks {
            if !check.accepts(row).map_err(QueryError::Evaluation)? {
                return Err(QueryError::semantic(
                    "23514",
                    "partition row violates parent check constraint",
                ));
            }
        }
        if let Some(routing) = &self.routing {
            let key = Term::evaluate(&routing.terms, row)?;
            if routing.destinations.iter().any(|(bound, _)| bound.contains(&key)) {
                return Err(QueryError::semantic(
                    "23514",
                    "partition constraint is violated by some row",
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn validate_partition(
        &self,
        access: &Access<'_>,
        child: &parser::CreatePartitionSyntax<'_>,
    ) -> Result<(), QueryError> {
        let name = String::from_utf8_lossy(child.name.table.as_text());
        let routing = self.routing.as_ref().ok_or(QueryError::InvalidRow)?;
        let bound = Bound::bind(child.bound, &routing.terms)?;
        if let Bound::Range(lower, upper) = &bound {
            if lower.as_ref() == Some(&Key::Null) || upper.as_ref() == Some(&Key::Null) {
                return Err(QueryError::semantic(
                    "0A000",
                    "cannot specify NULL in range bound",
                ));
            }
            if let (Some(a), Some(b)) = (lower, upper) {
                if a >= b {
                    let show = Key::display;
                    return Err(QueryError::semantic(
                        "42P17",
                        format!("empty range bound specified for partition {name:?}"),
                    )
                    .detailed(format!(
                        "Specified lower bound ({}) is greater than or equal to upper bound ({}).",
                        show(a),
                        show(b)
                    ))
                    .positioned(child.first_value + 1));
                }
            }
        }
        let child_name = |i: usize| {
            self.partitions[i]
                .child
                .as_ref()
                .map(|c| c.name.as_str())
                .ok_or(QueryError::InvalidRow)
        };
        if let Some(i) = routing.default {
            let default = child_name(i)?;
            if matches!(bound, Bound::Default) {
                return Err(QueryError::semantic(
                    "42P17",
                    format!("partition {name:?} conflicts with existing default partition {default:?}"),
                )
                .positioned(child.bound_span.start + 1));
            }
            access
                .table(crate::compiler::TableReference {
                    database: None,
                    name: default.as_bytes(),
                })?
                .validate_default_terms(access, default, &routing.terms, &bound)?;
        }
        if let Bound::Hash { modulus, .. } = bound {
            let existing = routing.destinations.iter().filter_map(|(part, i)| match part {
                Bound::Hash {
                    modulus: m,
                    remainder: r,
                } => Some((*m, *r, *i)),
                _ => None,
            });
            let smaller = existing.clone().filter(|(m, _, _)| *m < modulus).max();
            let larger = existing.filter(|(m, _, _)| *m > modulus).min();
            for (other, _, i) in smaller.into_iter().chain(larger) {
                if modulus.max(other) % modulus.min(other) != 0 {
                    let reason = if modulus > other {
                        "not divisible by"
                    } else {
                        "not a factor of"
                    };
                    let relation = child_name(i)?;
                    return Err(QueryError::semantic("42P17",
                        "every hash partition modulus must be a factor of the next larger modulus")
                        .detailed(format!("The new modulus {modulus} is {reason} {other}, the modulus of existing partition {relation:?}.")));
                }
            }
        }
        for (existing, i) in &routing.destinations {
            let mut pos = child.first_value;
            let overlaps = match (&bound, existing) {
                (
                    Bound::Hash {
                        modulus: a,
                        remainder: x,
                    },
                    Bound::Hash {
                        modulus: b,
                        remainder: y,
                    },
                ) => {
                    pos = child.bound_span.start;
                    let base = a.min(b);
                    x % base == y % base
                }
                (Bound::List(keys), _) => keys.iter().any(|key| existing.contains(key)),
                (Bound::Range(a, b), Bound::Range(c, d)) => {
                    if let PartitionBoundSyntax::TupleRange(values, _) = child.bound {
                        if let Some(last) = values
                            .iter()
                            .take_while(|v| {
                                !matches!(v.kind(), parser::NodeKind::MinValue | parser::NodeKind::MaxValue)
                            })
                            .last()
                        {
                            pos = last.span().start;
                        }
                    }
                    if let (Some(lo), Some(hi), Some(x), Some(y)) = (a, b, c, d) {
                        if lo <= x && hi >= y {
                            if let PartitionBoundSyntax::Range(_, Some(to)) = child.bound {
                                pos = to.span().start;
                            }
                        }
                    }
                    a.as_ref().zip(d.as_ref()).is_none_or(|(lo, hi)| lo < hi)
                        && c.as_ref().zip(b.as_ref()).is_none_or(|(lo, hi)| lo < hi)
                }
                _ => false,
            };
            if overlaps {
                let other = child_name(*i)?;
                return Err(QueryError::semantic(
                    "42P17",
                    format!("partition {name:?} would overlap partition {other:?}"),
                )
                .positioned(pos + 1));
            }
        }
        Ok(())
    }

    fn validate_default_terms(
        &self,
        access: &Access<'_>,
        default: &str,
        terms: &[Term],
        bound: &Bound,
    ) -> Result<(), QueryError> {
        use executor::ScanReader;
        let storage = access.prepare(self)?;
        let mut cursor = storage.cursor(super::Lookup::Base(executor::ScanBounds::Full));
        while let Some((_, row)) = cursor.next_row()? {
            let key = Term::evaluate(terms, row.values())?;
            if bound.contains(&key) {
                return Err(QueryError::semantic("23514",
                    format!("updated partition constraint for default partition {default:?} would be violated by some row")));
            }
        }
        Ok(())
    }
}
