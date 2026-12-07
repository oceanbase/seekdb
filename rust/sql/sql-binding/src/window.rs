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

use sql_types::{IntegerType::{Signed, Unsigned}, IntegerWidth::Bits64};
use sql_parser::{AggregateQuantifier, Node, NodeKind, NthOrigin, NullTreatment};
use sql_parser::{expression::WindowSpec, query::SortDirection};

use crate::aggregate::{self, AggregateFunction, AggregateInput};
use crate::scalar::{MAX_EXPRESSION_DEPTH, OperandInput};
use crate::types::{ColumnType, ScalarType};
use crate::window_frame::{
    self, BoundFrame, BoundFrameOffset, BoundIntervalUnit, ExplicitFrame, Frame, FrameError,
    FrameInput,
};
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
    FirstValue,
    LastValue,
    NthValue,
    Lead,
    Lag,
    Aggregate(AggregateFunction),
}

impl WindowFunction {
    fn accepts_arguments(self, count: usize) -> bool {
        match self {
            Self::Ntile | Self::FirstValue | Self::LastValue => count == 1,
            Self::NthValue => count == 2,
            Self::Lead | Self::Lag => (1..=3).contains(&count),
            Self::Aggregate(_) => true,
            _ => count == 0,
        }
    }

    fn uses_frame(self) -> bool {
        matches!(
            self,
            Self::FirstValue | Self::LastValue | Self::NthValue | Self::Aggregate(_)
        )
    }

    fn requires_constant(self, index: usize) -> bool {
        self == Self::Ntile || (self == Self::NthValue && index == 1)
    }
}

#[derive(Clone, PartialEq)]
pub struct Window {
    pub function: WindowFunction,
    pub arguments: Vec<Expression>,
    pub(crate) distinct: bool,
    ty: Option<ColumnType>,
    pub specification: BoundWindowSpec,
    pub frame: Frame,
    pub(crate) frame_offsets: [Option<Box<BoundFrameOffset>>; 2],
    pub frame_written: bool,
    pub from_first: bool,
    pub ignore_nulls: bool,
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
    NonConstantPosition,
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
    pub(crate) fn ty(&self) -> Option<ColumnType> {
        self.ty
    }

    pub(crate) fn expressions(&self) -> impl Iterator<Item = &Expression> {
        self.arguments
            .iter()
            .chain(&self.specification.partition)
            .chain(self.specification.order.iter().map(|key| &key.expression))
            .chain(
                self.frame_offsets
                    .iter()
                    .flatten()
                    .map(|offset| &offset.value),
            )
    }
}

impl WindowFunction {
    fn result_type(
        self,
        arguments: &[Expression],
        context: QueryContext<'_>,
    ) -> Option<ColumnType> {
        let (scalar, precision, scale, length, nullable) = match self {
            Self::PercentRank | Self::CumeDist => (ScalarType::Float64, -1, -1, -1, false),
            Self::Ntile => (ScalarType::Integer(Signed(Bits64)), 20, 0, 20, true),
            Self::FirstValue | Self::LastValue | Self::NthValue | Self::Lead | Self::Lag => {
                let mut ty = arguments.first()?.scalar_type()?;
                ty.nullable = true;
                return Some(ty);
            }
            Self::Aggregate(function) => {
                return aggregate::result_type(function, arguments.first(), context);
            }
            Self::RowNumber | Self::Rank | Self::DenseRank => {
                (ScalarType::Integer(Unsigned(Bits64)), 20, 0, 20, false)
            }
        };
        Some(ColumnType {
            scalar,
            nullable,
            precision,
            scale,
            length,
            length_in_characters: false,
            collation: 63,
        })
    }
}

pub(crate) struct WindowInput<'sql> {
    function: WindowFunction,
    name: &'sql [u8],
    argument_count: usize,
    arguments: Vec<OperandInput<'sql>>,
    quantifier: AggregateQuantifier,
    specification: WindowSpecInput<'sql>,
    from_first: bool,
    ignore_nulls: bool,
    nonconstant_position: bool,
}

struct ResolvedWindowSpec {
    keys: BoundWindowSpec,
    frame: BoundFrame,
}

struct WindowSpecInput<'sql> {
    reference: Option<&'sql [u8]>,
    partition: Vec<OperandInput<'sql>>,
    order: Vec<(OperandInput<'sql>, bool)>,
    first_sort: Option<&'sql Node>,
    frame: Option<FrameInput<'sql>>,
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
            NodeKind::FirstValue => WindowFunction::FirstValue,
            NodeKind::LastValue => WindowFunction::LastValue,
            NodeKind::NthValue => WindowFunction::NthValue,
            NodeKind::Lead => WindowFunction::Lead,
            NodeKind::Lag => WindowFunction::Lag,
            _ => {
                let aggregate = AggregateInput::read(call, context, depth)?;
                if aggregate.function == AggregateFunction::ArrayAgg {
                    return None;
                }
                return Some(Self {
                    function: WindowFunction::Aggregate(aggregate.function),
                    name: call.call_name().as_bytes(),
                    argument_count: arguments.len(),
                    arguments: aggregate.arguments,
                    quantifier,
                    specification: WindowSpecInput::read(spec, context, depth + 1, true)?,
                    from_first: true,
                    ignore_nulls: false,
                    nonconstant_position: false,
                });
            }
        };
        let argument_count = arguments.len();
        let mut inputs = Vec::new();
        let mut nonconstant_position = false;
        if function.accepts_arguments(argument_count) && quantifier == AggregateQuantifier::Default
        {
            for (index, argument) in arguments.iter().enumerate() {
                let argument = OperandInput::read_nested(argument, context, false, depth + 1)?;
                if function.requires_constant(index) && !argument.is_constant() {
                    if function != WindowFunction::NthValue
                        || !matches!(argument, OperandInput::Column(_))
                    {
                        return None;
                    }
                    nonconstant_position = true;
                }
                inputs.push(argument);
            }
        }
        let (nulls, origin) = call.window_modifiers();
        Some(Self {
            function,
            name: call.call_name().as_bytes(),
            nonconstant_position,
            from_first: function != WindowFunction::LastValue && origin != NthOrigin::Last,
            ignore_nulls: nulls == NullTreatment::Ignore,
            argument_count,
            arguments: inputs,
            quantifier,
            specification: WindowSpecInput::read(spec, context, depth + 1, function.uses_frame())?,
        })
    }

    pub(crate) fn references_column(&self) -> bool {
        self.specification.references_column()
            || self.arguments.iter().any(OperandInput::references_column)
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
        if !self.function.accepts_arguments(self.argument_count) {
            return Err(BindError::Window(WindowError::ArgumentCount(
                self.name.to_vec(),
            )));
        }
        if self.quantifier != AggregateQuantifier::Default
            && !matches!(self.function, WindowFunction::Aggregate(_))
        {
            return Err(BindError::Window(WindowError::ArgumentQuantifier(
                self.name.to_vec(),
            )));
        }
        let distinct = self.quantifier == AggregateQuantifier::Distinct;
        if let WindowFunction::Aggregate(function) = self.function {
            function.check_distinct(distinct)?;
        }
        if distinct
            && matches!(
                self.function,
                WindowFunction::Aggregate(
                    AggregateFunction::Count | AggregateFunction::Sum | AggregateFunction::Avg
                )
            )
            && (self.specification.frame.is_some()
                || !self.specification.order.is_empty()
                || self.specification.reference.is_some_and(|reference| {
                    scope.named_windows.iter().any(|window| {
                        catalog.identifier_names_equal(reference, window.name)
                            && !window.specification.order.is_empty()
                    })
                }))
        {
            return Ok(None);
        }
        let inputs = Namespace {
            query_windows: false,
            ..*scope
        };
        let mut arguments = Vec::with_capacity(self.arguments.len());
        let mut unresolved_name = None;
        for argument in &self.arguments {
            match argument.bind(&inputs, context, location, catalog) {
                Ok(Some(Expression::Row(_))) => return Ok(None),
                Ok(Some(argument)) => arguments.push(argument),
                Ok(None) => return Ok(None),
                Err(error) if is_name_error(&error) => {
                    unresolved_name.get_or_insert(error);
                }
                Err(error) => return Err(error),
            }
        }
        if self.nonconstant_position {
            return Err(BindError::Window(WindowError::NonConstantPosition));
        }
        let specification = self.specification.bind(
            None,
            !self.function.uses_frame(),
            scope,
            context,
            location,
            catalog,
        );
        let specification = match (specification, unresolved_name) {
            (Ok(None), _) => return Ok(None),
            (Ok(Some(_)), Some(error)) => return Err(error),
            (Err(error), Some(first)) if is_name_error(&error) => return Err(first),
            (Err(error), _) => return Err(error),
            (Ok(Some(specification)), None) => specification,
        };
        if matches!(
            self.function,
            WindowFunction::FirstValue | WindowFunction::LastValue
        ) {
            arguments.push(Expression::SignedInteger {
                value: 1,
                length: 1,
                precision: 1,
            });
        }
        let ty = if matches!(self.function, WindowFunction::Lead | WindowFunction::Lag)
            && arguments.len() == 3
        {
            let Some(ty) = offset_value_type(&arguments, context.connection_collation) else {
                return Ok(None);
            };
            ty
        } else {
            self.function.result_type(&arguments, context)
        };
        Ok(Some(Expression::Window(Box::new(Window {
            function: self.function,
            arguments,
            distinct,
            ty,
            specification: specification.keys,
            frame: specification.frame.shape,
            frame_offsets: specification.frame.offsets,
            frame_written: self.specification.frame.is_some(),
            from_first: self.from_first,
            ignore_nulls: self.ignore_nulls,
        }))))
    }
}

fn offset_value_type(
    arguments: &[Expression],
    connection_collation: u16,
) -> Option<Option<ColumnType>> {
    let [value, _, default] = arguments else {
        return None;
    };
    if let Some(mut ty) =
        crate::scalar::conditional_label_type([value, default].into_iter(), connection_collation)
    {
        ty.nullable = true;
        return Some(Some(ty));
    }
    let input = |value: &Expression| {
        if crate::set::is_null_output(value) {
            Some(None)
        } else {
            value.scalar_type().map(Some)
        }
    };
    let left = input(value)?;
    let right = input(default)?;
    if left.into_iter().chain(right).any(|ty| {
        !matches!(
            ty.scalar,
            ScalarType::Decimal | ScalarType::UnsignedDecimal | ScalarType::CompactDecimal
        ) && ty.scalar.integer().is_none()
    }) {
        return None;
    }
    let result = crate::set::merge_types(left, right)?;
    let Some(mut ty) = result else {
        return Some(None);
    };
    ty.scalar = crate::set::promote_small_integer(ty.scalar);
    // A compact decimal window result can exceed the set merge precision cap.
    if ty.scalar == ScalarType::CompactDecimal && ty.precision >= 65 && left != right {
        return None;
    }
    ty.nullable = true;
    Some(Some(ty))
}

fn is_name_error<E>(error: &BindError<E>) -> bool {
    matches!(
        error,
        BindError::UnknownColumn(..)
            | BindError::AmbiguousColumn(..)
            | BindError::QualifiedUsingColumn
    )
}

impl<'sql> WindowSpecInput<'sql> {
    fn read(
        spec: WindowSpec<'sql>,
        context: QueryContext<'_>,
        depth: usize,
        allow_placeholder: bool,
    ) -> Option<Self> {
        let reference = spec.reference().map(Node::as_text);
        let operand = |node| OperandInput::read_nested(node, context, false, depth);
        let frame = match spec.frame() {
            Some(frame) => Some(FrameInput::read(frame, context, depth, allow_placeholder)?),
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
        ignores_frame: bool,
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
                .find(|definition| catalog.identifier_names_equal(reference, definition.name))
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
            inherited_frame = inherited.frame.as_ref();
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
        let explicit = self
            .frame
            .as_ref()
            .map(|frame| frame.shape)
            .or(inherited_frame.map(|frame| ExplicitFrame {
                unit: frame.shape.unit,
                start: frame.shape.start,
                end: Some(frame.shape.end),
            }));
        let frame = window_frame::normalize(
            explicit,
            written,
            result.order.len() + self.order.len(),
            ignores_frame,
        );

        let bind = |input: &OperandInput<'sql>| -> Result<Option<Expression>, BindError<E>> {
            let expression = input
                .bind(scope, context, location, catalog)
                .map_err(|error| {
                    match (error, frame) {
                        (error, Err(frame_error)) if is_name_error(&error) => {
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
        let mut offsets = [None, None];
        if !ignores_frame {
            if let Some(source) = &self.frame {
                for ((offset, input), unit) in offsets
                    .iter_mut()
                    .zip(&source.offsets)
                    .zip(source.interval_units)
                {
                    if let Some(input) = input {
                        let Some(value) = bind(input)? else {
                            return Ok(None);
                        };
                        let interval_unit = if let Some(node) = unit {
                            let Some(unit) = node.frame_interval_unit() else {
                                return Ok(None);
                            };
                            let sql = scope
                                .query
                                .expect("window requires a query block")
                                .original_sql;
                            let span = node.span();
                            let spelling = sql
                                .get(span.start..span.end)
                                .ok_or(BindError::InvalidSourceSpan)?
                                .to_vec();
                            Some(Box::new(BoundIntervalUnit { unit, spelling }))
                        } else {
                            None
                        };
                        *offset = Some(Box::new(BoundFrameOffset {
                            value,
                            interval_unit,
                        }));
                    }
                }
            } else if let Some(inherited) = inherited_frame {
                offsets = inherited.offsets.clone();
            }
        }
        Ok(Some(ResolvedWindowSpec {
            keys: result,
            frame: BoundFrame {
                shape: frame,
                offsets,
            },
        }))
    }
}

pub(crate) struct NamedWindow<'sql> {
    name: &'sql [u8],
    specification: BoundWindowSpec,
    frame: Option<BoundFrame>,
}

pub(crate) fn named_window_columns(windows: &[NamedWindow<'_>]) -> Vec<ValueRef> {
    fn collect(expression: &Expression, columns: &mut Vec<ValueRef>) {
        match expression {
            Expression::Column(value) => columns.push(*value),
            Expression::Arithmetic(arithmetic) => {
                collect(&arithmetic.left, columns);
                collect(&arithmetic.right, columns);
            }
            Expression::Bitwise { operands, .. } | Expression::Round { operands, .. } | Expression::IfNull { operands, .. } | Expression::Coalesce { operands, .. } | Expression::NullIf { operands, .. }
            | Expression::StringEdit { function: sql_parser::expression::StringEditFunction::Substring, operands, .. }
            | Expression::ArrayCall { operands, .. }
            | Expression::MapCall { operands, .. }
            | Expression::ArrayLambda { operands, .. }
            | Expression::VectorCall { operands, .. } => {
                for operand in operands {
                    collect(operand, columns);
                }
            }
            Expression::Case(case) => {
                for value in case.expressions() {
                    collect(value, columns);
                }
            }
            Expression::Negate(value) | Expression::Cast { value, .. } | Expression::Collate { value, .. } => collect(value, columns),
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
    let (order, error) = named_window_order(definitions, |left, right| {
        catalog.identifier_names_equal(left, right)
    });
    let mut windows = Vec::with_capacity(order.len());
    for index in order {
        let (name, spec) = named_window(&definitions[index]);
        let Some(input) = WindowSpecInput::read(spec, context, 0, true) else {
            return Ok(None);
        };
        let names = Namespace {
            named_windows: &windows,
            query_aggregates: false,
            ..*scope
        };
        let Some(specification) = input.bind(
            Some(name),
            false,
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
