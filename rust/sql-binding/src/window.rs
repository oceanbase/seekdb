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

use sql_parser::query::SortDirection;
use sql_parser::{AggregateQuantifier, Node, NodeKind};

use crate::scalar::{MAX_EXPRESSION_DEPTH, OperandInput};
use crate::types::{ColumnType, ScalarType};
use crate::{
    BindError, BindingCatalog, BoundOrder, ColumnScope, Expression, Namespace, QueryContext,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WindowFunction {
    RowNumber,
    Rank,
    DenseRank,
    PercentRank,
    CumeDist,
}

#[derive(Clone, PartialEq)]
pub struct Window {
    pub function: WindowFunction,
    pub partition: Vec<Expression>,
    pub order: Vec<BoundOrder>,
    pub sort_text: Vec<u8>,
}

#[derive(Debug)]
pub enum WindowError {
    InvalidPlacement,
    InvalidUse,
    PositionalOrder,
    ArgumentCount(Vec<u8>),
    ArgumentQuantifier(Vec<u8>),
}

impl Window {
    pub(crate) fn expressions(&self) -> impl Iterator<Item = &Expression> {
        self.partition
            .iter()
            .chain(self.order.iter().map(|key| &key.expression))
    }

    pub(crate) fn ty(&self) -> ColumnType {
        let fractional = matches!(
            self.function,
            WindowFunction::PercentRank | WindowFunction::CumeDist
        );
        let (scalar, precision, scale, length) = if fractional {
            (ScalarType::Float64, -1, -1, -1)
        } else {
            (ScalarType::Unsigned64, 20, 0, 20)
        };
        ColumnType {
            scalar,
            nullable: false,
            precision,
            scale,
            length,
            length_in_characters: false,
            collation: 63,
        }
    }
}

pub(crate) struct WindowInput<'sql> {
    function: WindowFunction,
    name: &'sql [u8],
    has_arguments: bool,
    quantifier: AggregateQuantifier,
    partition: Vec<OperandInput<'sql>>,
    order: Vec<(OperandInput<'sql>, bool)>,
    first_sort: Option<&'sql Node>,
}

impl<'sql> WindowInput<'sql> {
    pub(crate) fn read(node: &'sql Node, context: QueryContext<'_>, depth: usize) -> Option<Self> {
        let (call, spec) = node.window_call()?;
        if depth >= MAX_EXPRESSION_DEPTH || spec.reference().is_some() || spec.has_frame() {
            return None;
        }
        let (kind, arguments, quantifier) = call.aggregate_call();
        let function = match kind {
            NodeKind::RowNumber => WindowFunction::RowNumber,
            NodeKind::Rank => WindowFunction::Rank,
            NodeKind::DenseRank => WindowFunction::DenseRank,
            NodeKind::PercentRank => WindowFunction::PercentRank,
            NodeKind::CumeDist => WindowFunction::CumeDist,
            _ => return None,
        };
        let operand = |node| OperandInput::read_nested(node, context, false, depth + 1);
        Some(Self {
            function,
            name: call.call_name().as_bytes(),
            has_arguments: !arguments.is_empty(),
            quantifier,
            partition: spec
                .partition()
                .iter()
                .map(operand)
                .collect::<Option<_>>()?,
            order: spec
                .order()
                .map(|key| {
                    Some((
                        operand(key.expression)?,
                        key.direction == SortDirection::Descending,
                    ))
                })
                .collect::<Option<_>>()?,
            first_sort: spec.order().next().map(|key| key.expression),
        })
    }

    pub(crate) fn references_column(&self) -> bool {
        self.partition
            .iter()
            .chain(self.order.iter().map(|(key, _)| key))
            .any(OperandInput::references_column)
    }

    pub(crate) fn bind<E>(
        &self,
        scope: &Namespace<'_, 'sql>,
        context: QueryContext<'_>,
        location: ColumnScope,
        catalog: &impl BindingCatalog<Error = E>,
    ) -> Result<Option<Expression>, BindError<E>> {
        let Some(frame) = scope.query else {
            return Ok(None);
        };
        if scope.set_output {
            return Ok(None);
        }
        if !scope.query_windows || !matches!(location, ColumnScope::FieldList | ColumnScope::Order)
        {
            return Err(BindError::Window(WindowError::InvalidPlacement));
        }
        if self.has_arguments {
            return Err(BindError::Window(WindowError::ArgumentCount(
                self.name.to_vec(),
            )));
        }
        if self.quantifier != AggregateQuantifier::Default {
            return Err(BindError::Window(WindowError::ArgumentQuantifier(
                self.name.to_vec(),
            )));
        }
        if self.order.iter().any(|(key, _)| {
            matches!(
                key,
                OperandInput::Constant(Expression::SignedInteger { .. })
            )
        }) {
            return Err(BindError::Window(WindowError::PositionalOrder));
        }
        let mut partition = Vec::with_capacity(self.partition.len());
        for key in &self.partition {
            let Some(expression) = key.bind(scope, context, location, catalog)? else {
                return Ok(None);
            };
            if expression.has_window(scope) {
                return Err(BindError::Window(WindowError::InvalidUse));
            }
            partition.push(expression);
        }
        let mut order = Vec::with_capacity(self.order.len());
        for (key, descending) in &self.order {
            let Some(expression) = key.bind(scope, context, location, catalog)? else {
                return Ok(None);
            };
            if expression.has_window(scope) {
                return Err(BindError::Window(WindowError::InvalidUse));
            }
            order.push(BoundOrder {
                expression,
                descending: *descending,
                nulls_first: !descending,
            });
        }
        let sort_text = if let Some(node) = self.first_sort {
            let span = node.span();
            frame
                .original_sql
                .get(span.start..span.end)
                .ok_or(BindError::InvalidSourceSpan)?
                .to_vec()
        } else {
            Vec::new()
        };
        Ok(Some(Expression::Window(Box::new(Window {
            function: self.function,
            partition,
            order,
            sort_text,
        }))))
    }
}
