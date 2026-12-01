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

use sql_parser::{BinaryOperator, Node};

use crate::namespace::{bind_column, Namespace};
use crate::{ordinary_column_path, BindError, ColumnScope, QueryContext, ValueRef};

#[derive(Clone, Copy)]
pub enum Comparison {
    Equal,
    NullSafeEqual,
    NotEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
}

pub enum Predicate {
    NullTest {
        column: ValueRef,
        negated: bool,
    },
    Compare {
        operator: Comparison,
        left: ValueRef,
        right: ValueRef,
    },
}

enum PredicateInput<'sql> {
    NullTest {
        path: &'sql [Node],
        negated: bool,
    },
    Compare {
        operator: Comparison,
        left: &'sql [Node],
        right: &'sql [Node],
    },
}

#[derive(Default)]
pub(crate) struct Conditions<'sql>(Vec<PredicateInput<'sql>>);

impl<'sql> Conditions<'sql> {
    pub(crate) fn read(node: Option<&'sql Node>) -> Option<Self> {
        let mut conditions = Vec::new();
        let mut pending = Vec::new();
        pending.extend(node);
        while let Some(node) = pending.pop() {
            if let Some((subject, negated)) = node.null_test() {
                conditions.push(PredicateInput::NullTest {
                    path: ordinary_column_path(subject)?,
                    negated,
                });
            } else {
                let (operator, left, right) = node.binary_expression()?;
                let operator = match operator {
                    BinaryOperator::LogicalAnd => {
                        pending.push(right);
                        pending.push(left);
                        continue;
                    }
                    BinaryOperator::Equal => Comparison::Equal,
                    BinaryOperator::NullSafeEqual => Comparison::NullSafeEqual,
                    BinaryOperator::NotEqual => Comparison::NotEqual,
                    BinaryOperator::Less => Comparison::Less,
                    BinaryOperator::LessEqual => Comparison::LessEqual,
                    BinaryOperator::Greater => Comparison::Greater,
                    BinaryOperator::GreaterEqual => Comparison::GreaterEqual,
                    _ => return None,
                };
                conditions.push(PredicateInput::Compare {
                    operator,
                    left: ordinary_column_path(left)?,
                    right: ordinary_column_path(right)?,
                });
            }
        }
        Some(Self(conditions))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn bind<E>(
        &self,
        scope: &Namespace<'_, '_>,
        context: QueryContext<'_>,
        location: ColumnScope,
    ) -> Result<Option<Vec<Predicate>>, BindError<E>> {
        let mut result = Vec::with_capacity(self.0.len());
        for input in &self.0 {
            let predicate = match input {
                PredicateInput::NullTest { path, negated } => Predicate::NullTest {
                    column: bind_column(path, scope, context, location)?,
                    negated: *negated,
                },
                PredicateInput::Compare {
                    operator,
                    left,
                    right,
                } => {
                    let left = bind_column(left, scope, context, location)?;
                    let right = bind_column(right, scope, context, location)?;
                    if !comparable(left, right) {
                        return Ok(None);
                    }
                    Predicate::Compare {
                        operator: *operator,
                        left,
                        right,
                    }
                }
            };
            result.push(predicate);
        }
        Ok(Some(result))
    }
}

pub(crate) fn comparable(left: ValueRef, right: ValueRef) -> bool {
    let left = left.ty();
    let right = right.ty();
    left.scalar == right.scalar
        && left.collation == right.collation
        && left.scale == right.scale
        && left.length_in_characters == right.length_in_characters
}
