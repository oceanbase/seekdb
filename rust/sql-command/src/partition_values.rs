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

use sql_parser::{Node, NodeKind};

pub(crate) enum Value<'a> {
    Scalar { expression: &'a Node, key: usize },
    Maximum,
}

pub(crate) enum Error {
    RangeWidth,
    NullRange,
    RangeRow,
    ListShape,
}

#[derive(Default)]
pub(crate) struct Plan<'a> {
    pub values: Vec<Value<'a>>,
    pub group_ends: Vec<usize>,
    pub list_group_count: usize,
    pub default_list: bool,
    // Apply successful groups before returning a shape error. The scalar
    // binder may report an earlier error in one of those groups.
    pub error: Option<Error>,
}

impl<'a> Plan<'a> {
    pub(crate) fn range(values: &'a [Node], key_count: usize) -> Self {
        if values.len() != key_count {
            return Self {
                error: Some(Error::RangeWidth),
                ..Self::default()
            };
        }
        let mut plan = Self {
            values: Vec::with_capacity(values.len()),
            ..Self::default()
        };
        for (key, expression) in values.iter().enumerate() {
            let value = match expression.partition_value().expression.kind() {
                NodeKind::Null => {
                    plan.error = Some(Error::NullRange);
                    break;
                }
                NodeKind::ExprList => {
                    plan.error = Some(Error::RangeRow);
                    break;
                }
                NodeKind::MaxValue => Value::Maximum,
                _ => Value::Scalar { expression, key },
            };
            plan.values.push(value);
        }
        plan
    }

    pub(crate) fn list(values: &'a [Node], default_list: bool, key_count: usize) -> Self {
        if default_list {
            return Self {
                default_list: true,
                ..Self::default()
            };
        }
        let is_tuple =
            |value: &Node| value.partition_value().expression.kind() == NodeKind::ExprList;
        let tuples = values.first().is_some_and(is_tuple);
        if !tuples && key_count > 1 {
            if values.len() != key_count {
                return Self {
                    error: Some(Error::ListShape),
                    ..Self::default()
                };
            }
            return Self {
                values: bindings(values).collect(),
                group_ends: vec![values.len()],
                list_group_count: 1,
                ..Self::default()
            };
        }

        let mut plan = Self {
            list_group_count: values.len(),
            ..Self::default()
        };
        for value in values {
            let value = value.partition_value();
            if (value.expression.kind() == NodeKind::ExprList) != tuples {
                plan.error = Some(Error::ListShape);
                break;
            }
            match value.row {
                Some(row) if row.len() == key_count => plan.values.extend(bindings(row)),
                Some(_) => {
                    plan.error = Some(Error::ListShape);
                    break;
                }
                None => plan.values.push(Value::Scalar {
                    expression: value.expression,
                    key: 0,
                }),
            };
            plan.group_ends.push(plan.values.len());
        }
        plan
    }
}

fn bindings(values: &[Node]) -> impl Iterator<Item = Value<'_>> {
    values
        .iter()
        .enumerate()
        .map(|(key, expression)| Value::Scalar { expression, key })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sql_parser::{parse, ParseMode, SqlMode, StackBounds};

    #[test]
    fn keeps_bindable_values_before_a_later_shape_error() {
        let parsed = parse(
            b"CREATE TABLE t (a INT, b INT) PARTITION BY LIST COLUMNS(a,b) (PARTITION p VALUES IN ((missing, 2), 3))",
            SqlMode::default(),
            ParseMode::Sql,
            StackBounds { low: 0, high: usize::MAX },
        )
        .unwrap_or_else(|_| panic!("test SQL must parse"));
        let table = parsed.root().create_table().unwrap();
        let partition = table.partition.unwrap().partition().unwrap();
        let element = partition.elements[0].partition_element().unwrap();
        let plan = Plan::list(element.values, element.default_value, 2);
        assert!(matches!(plan.error, Some(Error::ListShape)));
        assert_eq!(plan.group_ends, [2]);
        assert!(
            matches!(plan.values[0], Value::Scalar { expression, key: 0 } if expression.kind() == NodeKind::Column)
        );
        assert!(matches!(plan.values[1], Value::Scalar { key: 1, .. }));
    }
}
