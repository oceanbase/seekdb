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

use sql_parser::{AggregateQuantifier, FrameUnit, Node, NodeKind};
use sql_parser::{expression::WindowSpec, query::SortDirection};

use crate::scalar::{MAX_EXPRESSION_DEPTH, OperandInput};
use crate::types::{ColumnType, ScalarType};
use crate::window_frame::{self, ExplicitFrame, Frame, FrameError};
use crate::{
    BindError, BindingCatalog, BoundOrder, ColumnScope, Expression, Namespace, QueryContext,
    ValueRef,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WindowFunction {
    RowNumber,
    Rank,
    DenseRank,
    PercentRank,
    CumeDist,
    Ntile,
}

impl WindowFunction {
    fn argument_count(self) -> usize {
        usize::from(self == Self::Ntile)
    }
}

#[derive(Clone, PartialEq)]
pub struct Window {
    pub function: WindowFunction,
    pub arguments: Vec<Expression>,
    pub specification: BoundWindowSpec,
    pub frame: Frame,
    pub frame_written: bool,
}

#[derive(Clone, Default, PartialEq)]
pub struct BoundWindowSpec {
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
    TooManyDefinitions,
    MissingDefinition,
    CyclicDefinition,
    DuplicateDefinition,
    UnknownDefinition(Vec<u8>),
    InheritedFrame(Vec<u8>),
    Frame(FrameError),
    InheritedPartition,
    InheritedOrder { name: Vec<u8>, parent: Vec<u8> },
}

impl Window {
    pub(crate) fn expressions(&self) -> impl Iterator<Item = &Expression> {
        self.arguments
            .iter()
            .chain(&self.specification.partition)
            .chain(self.specification.order.iter().map(|key| &key.expression))
    }

    pub(crate) fn ty(&self) -> ColumnType {
        let (scalar, precision, scale, length, nullable) = match self.function {
            WindowFunction::PercentRank | WindowFunction::CumeDist => {
                (ScalarType::Float64, -1, -1, -1, false)
            }
            WindowFunction::Ntile => (ScalarType::Signed64, 20, 0, 20, true),
            WindowFunction::RowNumber | WindowFunction::Rank | WindowFunction::DenseRank => {
                (ScalarType::Unsigned64, 20, 0, 20, false)
            }
        };
        ColumnType {
            scalar,
            nullable,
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
    argument_count: usize,
    arguments: Vec<OperandInput<'sql>>,
    quantifier: AggregateQuantifier,
    specification: WindowSpecInput<'sql>,
}

struct ResolvedWindowSpec {
    keys: BoundWindowSpec,
    frame: Frame,
}

struct WindowSpecInput<'sql> {
    reference: Option<&'sql [u8]>,
    partition: Vec<OperandInput<'sql>>,
    order: Vec<(OperandInput<'sql>, bool)>,
    first_sort: Option<&'sql Node>,
    frame: Option<ExplicitFrame>,
}

impl<'sql> WindowInput<'sql> {
    pub(crate) fn read(node: &'sql Node, context: QueryContext<'_>, depth: usize) -> Option<Self> {
        let (call, spec) = node.window_call()?;
        if depth >= MAX_EXPRESSION_DEPTH {
            return None;
        }
        let (kind, arguments, quantifier) = call.aggregate_call();
        let function = match kind {
            NodeKind::RowNumber => WindowFunction::RowNumber,
            NodeKind::Rank => WindowFunction::Rank,
            NodeKind::DenseRank => WindowFunction::DenseRank,
            NodeKind::PercentRank => WindowFunction::PercentRank,
            NodeKind::CumeDist => WindowFunction::CumeDist,
            NodeKind::Ntile => WindowFunction::Ntile,
            _ => return None,
        };
        let argument_count = arguments.len();
        let mut inputs = Vec::new();
        if argument_count == function.argument_count() && quantifier == AggregateQuantifier::Default
        {
            for argument in arguments {
                let argument = OperandInput::read_nested(argument, context, false, depth + 1)?;
                if !is_constant_argument(&argument) {
                    return None;
                }
                inputs.push(argument);
            }
        }
        Some(Self {
            function,
            name: call.call_name().as_bytes(),
            argument_count,
            arguments: inputs,
            quantifier,
            specification: WindowSpecInput::read(spec, context, depth + 1)?,
        })
    }

    pub(crate) fn references_column(&self) -> bool {
        self.specification.references_column()
    }

    pub(crate) fn bind<E>(
        &self,
        scope: &Namespace<'_, 'sql>,
        context: QueryContext<'_>,
        location: ColumnScope,
        catalog: &impl BindingCatalog<Error = E>,
    ) -> Result<Option<Expression>, BindError<E>> {
        if scope.query.is_none() || scope.set_output {
            return Ok(None);
        }
        if !scope.query_windows || !matches!(location, ColumnScope::FieldList | ColumnScope::Order)
        {
            return Err(BindError::Window(WindowError::InvalidPlacement));
        }
        if self.argument_count != self.function.argument_count() {
            return Err(BindError::Window(WindowError::ArgumentCount(
                self.name.to_vec(),
            )));
        }
        if self.quantifier != AggregateQuantifier::Default {
            return Err(BindError::Window(WindowError::ArgumentQuantifier(
                self.name.to_vec(),
            )));
        }
        let mut arguments = Vec::with_capacity(self.arguments.len());
        for argument in &self.arguments {
            let Some(argument) = argument.bind(scope, context, location, catalog)? else {
                return Ok(None);
            };
            arguments.push(argument);
        }
        let Some(specification) = self
            .specification
            .bind(None, scope, context, location, catalog)?
        else {
            return Ok(None);
        };
        Ok(Some(Expression::Window(Box::new(Window {
            function: self.function,
            arguments,
            specification: specification.keys,
            frame: specification.frame,
            frame_written: self.specification.frame.is_some(),
        }))))
    }
}

fn is_constant_argument(argument: &OperandInput<'_>) -> bool {
    match argument {
        OperandInput::Constant(_) | OperandInput::Parameter(_) => true,
        OperandInput::Arithmetic(_, operands) => operands.iter().all(is_constant_argument),
        _ => false,
    }
}

impl<'sql> WindowSpecInput<'sql> {
    fn read(spec: WindowSpec<'sql>, context: QueryContext<'_>, depth: usize) -> Option<Self> {
        let reference = spec.reference().map(Node::as_text);
        if reference.is_some_and(|name| !name.is_ascii()) {
            return None;
        }
        let operand = |node| OperandInput::read_nested(node, context, false, depth);
        let frame = match spec.frame() {
            Some(frame) => Some(window_frame::read_literal_frame(frame)?),
            None => None,
        };
        Some(Self {
            reference,
            frame,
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

    fn references_column(&self) -> bool {
        self.partition
            .iter()
            .chain(self.order.iter().map(|(key, _)| key))
            .any(OperandInput::references_column)
    }

    fn bind<E>(
        &self,
        name: Option<&[u8]>,
        scope: &Namespace<'_, 'sql>,
        context: QueryContext<'_>,
        location: ColumnScope,
        catalog: &impl BindingCatalog<Error = E>,
    ) -> Result<Option<ResolvedWindowSpec>, BindError<E>> {
        let mut result = BoundWindowSpec::default();
        let mut inherited_frame = None;
        if let Some(reference) = self.reference {
            let inherited = scope
                .named_windows
                .iter()
                .find(|definition| reference.eq_ignore_ascii_case(definition.name))
                .ok_or_else(|| {
                    BindError::Window(WindowError::UnknownDefinition(reference.to_vec()))
                })?;
            if inherited.frame.is_some() && (name.is_some() || self.frame.is_some()) {
                return Err(BindError::Window(WindowError::InheritedFrame(
                    reference.to_vec(),
                )));
            }
            if !self.partition.is_empty() {
                return Err(BindError::Window(WindowError::InheritedPartition));
            }
            if !self.order.is_empty() && !inherited.specification.order.is_empty() {
                return Err(BindError::Window(WindowError::InheritedOrder {
                    name: name.unwrap_or(b"<unnamed window>").to_vec(),
                    parent: inherited.name.to_vec(),
                }));
            }
            result = inherited.specification.clone();
            inherited_frame = inherited.frame;
        }
        if self.order.iter().any(|(key, _)| {
            matches!(
                key,
                OperandInput::Constant(Expression::SignedInteger { .. })
            )
        }) {
            return Err(BindError::Window(WindowError::PositionalOrder));
        }
        let written = self.frame.is_some();
        let explicit = self.frame.or(inherited_frame.map(|frame| ExplicitFrame {
            unit: frame.unit,
            start: frame.start,
            end: Some(frame.end),
        }));
        let frame = window_frame::normalize(
            explicit,
            written,
            result.order.len() + self.order.len(),
            name.is_none(),
        );

        let bind = |input: &OperandInput<'sql>| -> Result<Option<Expression>, BindError<E>> {
            let expression = input
                .bind(scope, context, location, catalog)
                .map_err(|error| {
                    match (error, frame) {
                        (
                            BindError::UnknownColumn(..)
                            | BindError::AmbiguousColumn(..)
                            | BindError::QualifiedUsingColumn,
                            Err(frame_error),
                        ) => {
                            // Frame checks run before resolving the names of partition and order keys.
                            BindError::Window(WindowError::Frame(frame_error))
                        }
                        (error, _) => error,
                    }
                })?;
            if let Some(value) = &expression {
                if value.has_window(scope) {
                    let error = frame
                        .err()
                        .map_or(WindowError::InvalidUse, WindowError::Frame);
                    return Err(BindError::Window(error));
                }
                if location == ColumnScope::NamedWindow && value.uses_query_scope(scope) {
                    return Ok(None);
                }
            }
            Ok(expression)
        };
        for key in &self.partition {
            let Some(expression) = bind(key)? else {
                return Ok(None);
            };
            result.partition.push(expression);
        }
        for (key, descending) in &self.order {
            let Some(expression) = bind(key)? else {
                return Ok(None);
            };
            result.order.push(BoundOrder {
                expression,
                descending: *descending,
                nulls_first: !descending,
            });
        }
        if let Some(node) = self.first_sort {
            let span = node.span();
            let sql = scope
                .query
                .expect("window requires a query block")
                .original_sql;
            result.sort_text = sql
                .get(span.start..span.end)
                .ok_or(BindError::InvalidSourceSpan)?
                .to_vec();
        }
        let frame = frame.map_err(|error| BindError::Window(WindowError::Frame(error)))?;
        if name.is_some()
            && written
            && frame.unit == FrameUnit::Range
            && (window_frame::is_offset(frame.start) || window_frame::is_offset(frame.end))
        {
            return Ok(None);
        }
        Ok(Some(ResolvedWindowSpec {
            keys: result,
            frame,
        }))
    }
}

pub(crate) struct NamedWindow<'sql> {
    name: &'sql [u8],
    specification: BoundWindowSpec,
    frame: Option<Frame>,
}

pub(crate) fn named_window_columns(windows: &[NamedWindow<'_>]) -> Vec<ValueRef> {
    fn collect(expression: &Expression, columns: &mut Vec<ValueRef>) {
        match expression {
            Expression::Column(value) => columns.push(*value),
            Expression::Arithmetic(arithmetic) => {
                collect(&arithmetic.left, columns);
                collect(&arithmetic.right, columns);
            }
            Expression::Predicate(predicate) => {
                predicate.any_operand(|operand| {
                    collect(operand, columns);
                    false
                });
            }
            Expression::Row(items) => {
                for item in items {
                    collect(item, columns);
                }
            }
            _ => (),
        }
    }
    let mut columns = Vec::new();
    for window in windows {
        let spec = &window.specification;
        for key in &spec.partition {
            collect(key, &mut columns);
        }
        for key in &spec.order {
            collect(&key.expression, &mut columns);
        }
    }
    columns
}

pub(crate) fn bind_named_windows<'sql, E>(
    definitions: &'sql [Node],
    scope: &Namespace<'_, 'sql>,
    context: QueryContext<'_>,
    catalog: &impl BindingCatalog<Error = E>,
) -> Result<Option<Vec<NamedWindow<'sql>>>, BindError<E>> {
    let (order, error) = named_window_order(definitions, <[u8]>::eq_ignore_ascii_case);
    let mut windows = Vec::with_capacity(order.len());
    for index in order {
        let (name, spec) = named_window(&definitions[index]);
        let Some(input) = WindowSpecInput::read(spec, context, 0) else {
            return Ok(None);
        };
        let names = Namespace {
            named_windows: &windows,
            query_aggregates: false,
            ..*scope
        };
        let Some(specification) = input.bind(
            Some(name),
            &names,
            context,
            ColumnScope::NamedWindow,
            catalog,
        )?
        else {
            return Ok(None);
        };
        windows.push(NamedWindow {
            name,
            specification: specification.keys,
            frame: input.frame.is_some().then_some(specification.frame),
        });
    }
    if let Some(error) = error {
        return Err(BindError::Window(error));
    }
    Ok(Some(windows))
}

pub(crate) fn native_window_names(definitions: &[Node]) -> bool {
    definitions.iter().all(|definition| {
        let (name, spec) = named_window(definition);
        name.is_ascii()
            && spec
                .reference()
                .is_none_or(|reference| reference.as_text().is_ascii())
    })
}

fn named_window(node: &Node) -> (&[u8], WindowSpec<'_>) {
    node.named_window()
        .expect("WINDOW definitions contain named windows")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DefinitionState {
    Pending,
    Visiting,
    Ordered,
}

pub(crate) fn named_window_order(
    definitions: &[Node],
    equal: impl Fn(&[u8], &[u8]) -> bool,
) -> (Vec<usize>, Option<WindowError>) {
    let mut order = Vec::new();
    if definitions.len() > 127 {
        return (order, Some(WindowError::TooManyDefinitions));
    }
    let mut states = vec![DefinitionState::Pending; definitions.len()];
    let mut pending = Vec::new();
    for start in 0..definitions.len() {
        if states[start] == DefinitionState::Ordered {
            continue;
        }
        pending.push(start);
        states[start] = DefinitionState::Visiting;
        while let Some(&index) = pending.last() {
            let (name, spec) = named_window(&definitions[index]);
            if let Some(reference) = spec.reference() {
                let reference = reference.as_text();
                let Some(parent) = definitions
                    .iter()
                    .position(|node| equal(reference, named_window(node).0))
                else {
                    return (order, Some(WindowError::MissingDefinition));
                };
                match states[parent] {
                    DefinitionState::Pending => {
                        states[parent] = DefinitionState::Visiting;
                        pending.push(parent);
                        continue;
                    }
                    DefinitionState::Visiting => {
                        return (order, Some(WindowError::CyclicDefinition));
                    }
                    DefinitionState::Ordered => (),
                }
            }
            if order
                .iter()
                .any(|&prior| equal(name, named_window(&definitions[prior]).0))
            {
                return (order, Some(WindowError::DuplicateDefinition));
            }
            pending.pop();
            states[index] = DefinitionState::Ordered;
            order.push(index);
        }
    }
    (order, None)
}
