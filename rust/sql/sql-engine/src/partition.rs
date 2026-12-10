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

use std::{cmp::Ordering, ops::Range, sync::Arc};

use catalog_metadata::{
    column_history::{ColumnDefinition, ColumnKind},
    name_matches,
};
use parser::{
    BinaryOperator, LiteralKind, Node, NodeKind, PartitionKind, PartitionSyntax, UnaryOperator,
};
use row_data::Value;
use scalar::{BinaryOp, DivisionByZero, InputSlot, PhysicalExpr, PhysicalExprKind};
use sql_types::TextCollation;

use crate::StatementError;

#[derive(Clone)]
pub struct Partitioning {
    outer: Layer,
    inner: Subpartitions,
    count: usize,
}

#[derive(Clone)]
enum Subpartitions {
    None,
    Uniform(Layer),
    Explicit(Vec<(usize, Layer)>),
}

#[derive(Clone)]
struct Layer {
    key: Vec<KeyField>,
    route: Route,
    names: Vec<Vec<u8>>,
    count: usize,
}

#[derive(Clone)]
struct KeyField {
    expression: Arc<PhysicalExpr>,
    kind: KeyKind,
}

#[derive(Clone, Copy)]
enum KeyKind {
    Signed,
    Text(TextCollation),
    Binary,
}

type Tuple = Vec<KeyValue>;

#[derive(Clone)]
enum Route {
    Hash,
    Key,
    Range(Vec<Tuple>),
    List {
        entries: Vec<(Tuple, usize)>,
        default: Option<usize>,
    },
}

#[derive(Clone)]
enum KeyValue {
    Null,
    Signed(i64),
    Text(Arc<[u8]>, TextCollation),
    Binary(Arc<[u8]>),
    Max,
}

impl Partitioning {
    pub fn count(&self) -> usize {
        self.count
    }

    pub fn locate(&self, row: &[Value]) -> Result<Option<usize>, scalar::Error> {
        let Some(parent) = self.outer.locate(row)? else {
            return Ok(None);
        };
        let Some((first, inner)) = self.children(parent) else {
            return Ok(Some(parent));
        };
        Ok(inner.locate(row)?.map(|child| first + child))
    }

    pub fn leaves(&self, name: &[u8]) -> Option<Range<usize>> {
        for parent in 0..self.outer.count {
            let parent_name = self.outer.name(parent);
            if name_matches(false, &parent_name, name) {
                return Some(
                    self.children(parent)
                        .map_or(parent..parent + 1, |(start, child)| {
                            start..start + child.count
                        }),
                );
            }
            if let Some((start, child)) = self.children(parent) {
                for index in 0..child.count {
                    let full_name = match (&self.inner, child.names.get(index)) {
                        (Subpartitions::Explicit(_), Some(name)) => name.clone(),
                        (_, Some(name)) => [&parent_name[..], b"s", name].concat(),
                        (_, None) => [&parent_name[..], format!("sp{index}").as_bytes()].concat(),
                    };
                    if name_matches(false, &full_name, name) {
                        return Some(start + index..start + index + 1);
                    }
                }
            }
        }
        None
    }

    fn children(&self, parent: usize) -> Option<(usize, &Layer)> {
        match &self.inner {
            Subpartitions::None => None,
            Subpartitions::Uniform(layer) => Some((parent * layer.count, layer)),
            Subpartitions::Explicit(layers) => {
                let (offset, layer) = &layers[parent];
                Some((*offset, layer))
            }
        }
    }
}

pub(crate) fn bind<E>(
    node: &Node,
    columns: &[ColumnDefinition],
) -> Result<Partitioning, StatementError<E>> {
    let syntax = node.partition().ok_or(StatementError::Unsupported)?;
    let outer = bind_layer(&syntax, syntax.elements, columns)?;
    let (inner, count) = match syntax.subpartition {
        Some(node) => {
            let sub = node.partition().ok_or(StatementError::Unsupported)?;
            let has_overrides = syntax
                .elements
                .iter()
                .any(Node::has_individual_subpartitions);
            if has_overrides {
                if sub.template || sub.count.is_some() {
                    return Err(StatementError::Unsupported);
                }
                let mut count = 0_usize;
                let mut layers = Vec::with_capacity(syntax.elements.len());
                for parent in syntax.elements {
                    let entry = parent
                        .partition_element()
                        .ok_or(StatementError::Unsupported)?;
                    if entry.subpartitions.is_empty() {
                        return Err(StatementError::Unsupported);
                    }
                    let layer = bind_layer(&sub, entry.subpartitions, columns)?;
                    let start = count;
                    count = count
                        .checked_add(layer.count)
                        .ok_or(StatementError::Unsupported)?;
                    layers.push((start, layer));
                }
                // Individually named subpartitions share the partition namespace.
                let names = outer.names.iter()
                    .chain(layers.iter().flat_map(|(_, layer)| &layer.names))
                    .map(Vec::as_slice);
                if !unique_names(names) {
                    return Err(StatementError::Unsupported);
                }
                (Subpartitions::Explicit(layers), count)
            } else {
                let layer = bind_layer(&sub, sub.elements, columns)?;
                let count = outer
                    .count
                    .checked_mul(layer.count)
                    .ok_or(StatementError::Unsupported)?;
                (Subpartitions::Uniform(layer), count)
            }
        }
        None => (Subpartitions::None, outer.count),
    };
    Ok(Partitioning {
        outer,
        inner,
        count,
    })
}

fn bind_layer<E>(
    syntax: &PartitionSyntax<'_>,
    entries: &[Node],
    columns: &[ColumnDefinition],
) -> Result<Layer, StatementError<E>> {
    let expressions = syntax.expressions();
    let has_primary = columns
        .iter()
        .any(|column| column.visible && column.key_position != 0);
    let primary_columns = has_primary.then(|| {
        let mut keys = columns
            .iter()
            .enumerate()
            .filter(|(_, column)| column.visible && column.key_position != 0)
            .collect::<Vec<_>>();
        keys.sort_by_key(|(_, column)| column.key_position);
        keys
    });

    let key = match syntax.kind {
        PartitionKind::Hash | PartitionKind::Range | PartitionKind::List => {
            let [expression] = expressions else {
                return Err(StatementError::Unsupported);
            };
            let expression = bind_signed(expression, columns, has_primary, 0)?;
            vec![KeyField {
                expression,
                kind: KeyKind::Signed,
            }]
        }
        PartitionKind::Key if expressions.is_empty() => {
            let primary = primary_columns.ok_or(StatementError::Unsupported)?;
            primary
                .into_iter()
                .map(|(slot, column)| bind_column(slot, column, true))
                .collect::<Result<Vec<_>, _>>()?
        }
        _ => expressions
            .iter()
            .map(|node| {
                let [name] = parser::name_parts(node) else {
                    return Err(StatementError::Unsupported);
                };
                let (slot, column) = resolve_column(name.as_text(), columns, has_primary)?;
                bind_column(slot, column, syntax.kind == PartitionKind::Key)
            })
            .collect::<Result<Vec<_>, _>>()?,
    };
    if key.is_empty() {
        return Err(StatementError::Unsupported);
    }

    let count = if entries.is_empty() {
        let count = syntax.count.unwrap_or(1);
        usize::try_from(count)
            .ok()
            .filter(|&n| n != 0)
            .ok_or(StatementError::Unsupported)?
    } else {
        if syntax
            .count
            .is_some_and(|count| count != entries.len() as u64)
        {
            return Err(StatementError::Unsupported);
        }
        entries.len()
    };
    let entries = entries
        .iter()
        .map(|node| node.partition_element().ok_or(StatementError::Unsupported))
        .collect::<Result<Vec<_>, _>>()?;
    let names = entries.iter().map(|entry| entry.name.to_vec()).collect::<Vec<_>>();
    if !unique_names(names.iter().map(Vec::as_slice))
        || entries.iter().any(|entry| {
            entry.engine.is_some_and(|engine| {
                !engine.eq_ignore_ascii_case(b"InnoDB") && !engine.eq_ignore_ascii_case(b"MyISAM")
            })
        })
    {
        return Err(StatementError::Unsupported);
    }
    let route = match syntax.kind {
        PartitionKind::Hash => Route::Hash,
        PartitionKind::Key => Route::Key,
        PartitionKind::Range | PartitionKind::RangeColumns => {
            let bounds = entries
                .iter()
                .map(|entry| bind_tuple(entry.values, &key, true))
                .collect::<Result<Vec<_>, _>>()?;
            if bounds.is_empty()
                || bounds
                    .windows(2)
                    .any(|pair| tuple_cmp(&pair[0], &pair[1]) != Ordering::Less)
            {
                return Err(StatementError::Unsupported);
            }
            Route::Range(bounds)
        }
        PartitionKind::List | PartitionKind::ListColumns => {
            let mut tuples = Vec::new();
            let mut default = None;
            for (index, entry) in entries.iter().enumerate() {
                if entry.default_value {
                    if default.replace(index).is_some() {
                        return Err(StatementError::Unsupported);
                    }
                } else {
                    for value in entry.values {
                        let value = value.partition_value();
                        let nodes = value
                            .row
                            .unwrap_or_else(|| std::slice::from_ref(value.expression));
                        tuples.push((bind_tuple(nodes, &key, false)?, index));
                    }
                }
            }
            tuples.sort_by(|(left, _), (right, _)| tuple_cmp(left, right));
            if tuples
                .windows(2)
                .any(|pair| tuple_cmp(&pair[0].0, &pair[1].0) == Ordering::Equal)
            {
                return Err(StatementError::Unsupported);
            }
            Route::List {
                entries: tuples,
                default,
            }
        }
    };
    Ok(Layer {
        key,
        route,
        names,
        count,
    })
}

fn unique_names<'a>(names: impl Iterator<Item = &'a [u8]>) -> bool {
    let mut names = names.collect::<Vec<_>>();
    names.sort_unstable_by(|left, right| {
        sql_types::collation::compare_no_pad(TextCollation::Utf8mb4GeneralCi, left, right)
    });
    names.windows(2).all(|pair| !name_matches(false, pair[0], pair[1]))
}

impl Layer {
    fn name(&self, slot: usize) -> Vec<u8> {
        self.names
            .get(slot)
            .map_or_else(|| format!("p{slot}").into_bytes(), Vec::clone)
    }

    fn locate(&self, row: &[Value]) -> Result<Option<usize>, scalar::Error> {
        if let Route::Hash = self.route {
            let number = match self.key[0].expression.evaluate(row)? {
                Value::Null => 0,
                Value::Signed(value) => value.unsigned_abs(),
                _ => return Err(scalar::Error::TypeMismatch),
            };
            return Ok(Some((number % self.count as u64) as usize));
        }
        let tuple = self
            .key
            .iter()
            .map(|field| {
                field
                    .value(field.expression.evaluate(row)?)
                    .ok_or(scalar::Error::TypeMismatch)
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(match &self.route {
            Route::Key => {
                let mut hash = 0_u64;
                for value in tuple {
                    hash = match value {
                        KeyValue::Null => murmur64a(&0_i32.to_le_bytes(), hash),
                        KeyValue::Signed(value) => murmur64a(&value.to_le_bytes(), hash),
                        _ => return Err(scalar::Error::TypeMismatch),
                    };
                }
                Some(((hash as i64).unsigned_abs() % self.count as u64) as usize)
            }
            Route::Range(bounds) => {
                let index =
                    bounds.partition_point(|bound| tuple_cmp(&tuple, bound) != Ordering::Less);
                (index < self.count).then_some(index)
            }
            Route::List { entries, default } => entries
                .binary_search_by(|(entry, _)| tuple_cmp(entry, &tuple))
                .ok()
                .map(|index| entries[index].1)
                .or(*default),
            Route::Hash => unreachable!("hash partitions are evaluated directly"),
        })
    }
}

fn resolve_column<'col, E>(
    name: &[u8],
    columns: &'col [ColumnDefinition],
    has_primary: bool,
) -> Result<(usize, &'col ColumnDefinition), StatementError<E>> {
    let (slot, column) = columns
        .iter()
        .enumerate()
        .find(|(_, column)| column.visible && name_matches(false, &column.name, name))
        .ok_or(StatementError::UnknownColumn)?;
    if has_primary && column.key_position == 0 {
        return Err(StatementError::Unsupported);
    }
    Ok((slot, column))
}

fn bind_column<E>(
    slot: usize,
    column: &ColumnDefinition,
    key_partition: bool,
) -> Result<KeyField, StatementError<E>> {
    let kind = match column.data_type {
        ColumnKind::Signed(_) => KeyKind::Signed,
        ColumnKind::Char | ColumnKind::Varchar if !key_partition => {
            KeyKind::Text(column.text_collation.ok_or(StatementError::Unsupported)?)
        }
        ColumnKind::Varbinary if !key_partition => KeyKind::Binary,
        _ => return Err(StatementError::Unsupported),
    };
    Ok(KeyField {
        expression: PhysicalExpr::input(InputSlot(slot)),
        kind,
    })
}

fn bind_signed<E>(
    node: &Node,
    columns: &[ColumnDefinition],
    primary: bool,
    depth: usize,
) -> Result<Arc<PhysicalExpr>, StatementError<E>> {
    if depth > 64 {
        return Err(StatementError::Unsupported);
    }
    if let Some([name]) = node.column_path() {
        let (slot, column) = resolve_column(name.as_text(), columns, primary)?;
        if !matches!(column.data_type, ColumnKind::Signed(_)) {
            return Err(StatementError::Unsupported);
        }
        return Ok(PhysicalExpr::input(InputSlot(slot)));
    }
    if let Some(value) = integer_literal(node) {
        return Ok(PhysicalExpr::constant(value));
    }
    let Some((operator, left, right)) = node.binary_expression() else {
        return Err(StatementError::Unsupported);
    };
    let operator = match operator {
        BinaryOperator::Add => BinaryOp::AddSigned,
        BinaryOperator::Subtract => BinaryOp::SubSigned,
        BinaryOperator::Multiply => BinaryOp::MulSigned,
        BinaryOperator::IntegerDivide => BinaryOp::DivSigned(DivisionByZero::Null),
        BinaryOperator::Modulo => BinaryOp::ModSigned(DivisionByZero::Null),
        _ => return Err(StatementError::Unsupported),
    };
    let left = bind_signed(left, columns, primary, depth + 1)?;
    let right = bind_signed(right, columns, primary, depth + 1)?;
    PhysicalExpr::try_new(PhysicalExprKind::Binary(operator, left, right))
        .map_err(StatementError::Evaluation)
}

fn integer_literal(node: &Node) -> Option<Value> {
    if let Some(literal) = node.literal() {
        return match literal.kind {
            LiteralKind::Null => Some(Value::Null),
            LiteralKind::Integer | LiteralKind::Unsigned => {
                i64::try_from(literal.integer).ok().map(Value::Signed)
            }
            _ => None,
        };
    }
    let signed = node.as_unary()?;
    let value = signed.operand().literal()?;
    if !matches!(value.kind, LiteralKind::Integer | LiteralKind::Unsigned) {
        return None;
    }
    let value = i128::from(value.integer);
    let number = match signed.operator() {
        UnaryOperator::Minus => -value,
        UnaryOperator::Plus => value,
        _ => return None,
    };
    i64::try_from(number).ok().map(Value::Signed)
}

impl KeyField {
    fn value(&self, value: Value) -> Option<KeyValue> {
        match (self.kind, value) {
            (_, Value::Null) => Some(KeyValue::Null),
            (KeyKind::Signed, Value::Signed(value)) => Some(KeyValue::Signed(value)),
            (KeyKind::Text(collation), Value::Text(bytes, _)) => {
                Some(KeyValue::Text(bytes, collation))
            }
            (KeyKind::Binary, Value::Binary(bytes)) => Some(KeyValue::Binary(bytes)),
            _ => None,
        }
    }
}

fn bind_tuple<E>(
    nodes: &[Node],
    key: &[KeyField],
    range: bool,
) -> Result<Tuple, StatementError<E>> {
    if nodes.len() != key.len() {
        return Err(StatementError::Unsupported);
    }
    nodes
        .iter()
        .zip(key)
        .map(|(node, field)| {
            if range && node.kind() == NodeKind::MaxValue {
                return Ok(KeyValue::Max);
            }
            if matches!(field.kind, KeyKind::Signed) {
                let program = bind_signed(node, &[], false, 0)?;
                let value = program.evaluate(&[]).map_err(StatementError::Evaluation)?;
                if !range || !value.is_null() {
                    return field.value(value).ok_or(StatementError::Unsupported);
                }
                return Err(StatementError::Unsupported);
            }
            let literal = node.literal().ok_or(StatementError::Unsupported)?;
            match (field.kind, literal.kind) {
                (_, LiteralKind::Null) if !range => Ok(KeyValue::Null),
                (KeyKind::Text(collation), LiteralKind::String) => {
                    Ok(KeyValue::Text(literal.text.into(), collation))
                }
                (KeyKind::Binary, LiteralKind::Binary) => Ok(KeyValue::Binary(
                    parser::decode_binary_literal(literal.text, literal.binary_notation).into(),
                )),
                (KeyKind::Binary, LiteralKind::String) => Ok(KeyValue::Binary(literal.text.into())),
                _ => Err(StatementError::Unsupported),
            }
        })
        .collect()
}

fn tuple_cmp(left: &[KeyValue], right: &[KeyValue]) -> Ordering {
    left.iter()
        .zip(right)
        .map(|(left, right)| match (left, right) {
            (KeyValue::Max, KeyValue::Max) | (KeyValue::Null, KeyValue::Null) => Ordering::Equal,
            (KeyValue::Max, _) | (_, KeyValue::Null) => Ordering::Greater,
            (_, KeyValue::Max) | (KeyValue::Null, _) => Ordering::Less,
            (KeyValue::Signed(left), KeyValue::Signed(right)) => left.cmp(right),
            (KeyValue::Text(left, collation), KeyValue::Text(right, _)) => {
                sql_types::collation::compare(*collation, left, right)
            }
            (KeyValue::Binary(left), KeyValue::Binary(right)) => left.cmp(right),
            _ => unreachable!("each partition field is compared with a constant of its own type"),
        })
        .find(|order| *order != Ordering::Equal)
        .unwrap_or(Ordering::Equal)
}

// KEY partitions use the datum's MurmurHash64A and chain the seed across columns.
fn murmur64a(bytes: &[u8], seed: u64) -> u64 {
    const MULTIPLIER: u64 = 0xc6a4_a793_5bd1_e995;
    let mut hash = seed ^ (bytes.len() as u64).wrapping_mul(MULTIPLIER);
    let mut words = bytes.chunks_exact(8);
    for word in &mut words {
        let word = u64::from_le_bytes(word.try_into().unwrap()).wrapping_mul(MULTIPLIER);
        hash ^= (word ^ (word >> 47)).wrapping_mul(MULTIPLIER);
        hash = hash.wrapping_mul(MULTIPLIER);
    }
    let tail = words.remainder();
    if !tail.is_empty() {
        let mut last = [0; 8];
        last[..tail.len()].copy_from_slice(tail);
        hash ^= u64::from_le_bytes(last);
        hash = hash.wrapping_mul(MULTIPLIER);
    }
    hash = (hash ^ (hash >> 47)).wrapping_mul(MULTIPLIER);
    hash ^ (hash >> 47)
}
