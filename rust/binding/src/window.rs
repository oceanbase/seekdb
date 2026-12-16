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

use crate::aggregate::BindAggregate;
use crate::namespace::LookupError;
use crate::scalar::ExpressionScope;
use parser::{expression::WindowSpec as ParsedWindowSpec, query::SortDirection};
use parser::{AggregateQuantifier, Node, NodeKind, NthOrigin, NullTreatment};

use crate::aggregate::{self, AggregateFunction, AggregateInput};
use crate::scalar::{OperandInput, MAX_EXPRESSION_DEPTH};
use crate::window_frame::{
    self, BoundFrame, BoundFrameOffset, BoundIntervalUnit, ExplicitFrame, FrameError, FrameInput,
};
use crate::{BindingCatalog, BindingContext, ColumnRef, ColumnScope, Expr, Namespace, SortKey};
use ::sql_types::{Oid, SqlType};
use catalog_types::ColumnWidth;

pub use query::WindowFunction;

pub(crate) trait BindWindow: Sized {
    fn accepts_arguments(self, count: usize) -> bool;
    fn uses_frame(self) -> bool;
    fn requires_constant(self, index: usize) -> bool;
}

impl BindWindow for WindowFunction {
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

pub use query::Window;

pub use query::WindowSpec;

fn frame_error(error: FrameError) -> error::Error {
    crate::diagnostic::window(match error {
        FrameError::Syntax => "invalid window frame",
        FrameError::RangeOrder => "invalid ORDER BY for RANGE frame",
        FrameError::InvalidUse => "invalid use of a window frame",
    })
}

pub(crate) trait WindowResultType: Sized {
    fn result_type(
        self,
        arguments: &[Expr],
        context: BindingContext<'_>,
    ) -> Option<(SqlType, ColumnWidth)>;
}

impl WindowResultType for WindowFunction {
    fn result_type(
        self,
        arguments: &[Expr],
        context: BindingContext<'_>,
    ) -> Option<(SqlType, ColumnWidth)> {
        let sql_type = match self {
            Self::PercentRank | Self::CumeDist => Oid::FLOAT8.sql_type(),
            Self::Ntile | Self::RowNumber | Self::Rank | Self::DenseRank => Oid::INT8.sql_type(),
            Self::FirstValue | Self::LastValue | Self::NthValue | Self::Lead | Self::Lag => {
                let input = arguments.first()?;
                return Some((input.operand_type()?.clone(), input.width()));
            }
            Self::Aggregate(function) => {
                return aggregate::result_type(function, arguments.first(), context);
            }
        };
        Some((sql_type, ColumnWidth::Default))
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
    keys: WindowSpec,
    frame: BoundFrame,
}

pub(super) struct WindowSpecInput<'sql> {
    reference: Option<&'sql [u8]>,
    partition: Vec<OperandInput<'sql>>,
    order: Vec<(OperandInput<'sql>, bool)>,
    first_sort: Option<&'sql Node>,
    frame: Option<FrameInput<'sql>>,
}

impl<'sql> WindowInput<'sql> {
    pub(crate) fn read(node: &'sql Node, context: BindingContext<'_>, depth: usize) -> Option<Self> {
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

    pub(crate) fn bind(
        &self,
        scope: &Namespace<'_, 'sql>,
        context: BindingContext<'_>,
        location: ColumnScope,
        catalog: &impl BindingCatalog,
    ) -> error::Result<Option<Expr>> {
        if scope.query.is_none() || scope.set_output {
            return Ok(None);
        }
        if !scope.query_windows || !matches!(location, ColumnScope::FieldList | ColumnScope::Order)
        {
            return Err(crate::diagnostic::window("window functions are not allowed here"));
        }
        if !self.function.accepts_arguments(self.argument_count) {
            return Err(crate::diagnostic::window(format!(
                "wrong number of arguments for {}",
                String::from_utf8_lossy(self.name)
            )));
        }
        if self.quantifier != AggregateQuantifier::Default
            && !matches!(self.function, WindowFunction::Aggregate(_))
        {
            return Err(crate::diagnostic::window(format!(
                "invalid argument quantifier for {}",
                String::from_utf8_lossy(self.name)
            )));
        }
        let distinct = self.quantifier == AggregateQuantifier::Distinct;
        if let WindowFunction::Aggregate(function) = self.function {
            function.check_supported(distinct)?;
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
                Ok(Some(Expr::Row(_))) => return Ok(None),
                Ok(Some(argument)) => arguments.push(argument),
                Ok(None) => return Ok(None),
                Err(error) if is_name_error(&error) => {
                    unresolved_name.get_or_insert(error);
                }
                Err(error) => return Err(error),
            }
        }
        if self.nonconstant_position {
            return Err(crate::diagnostic::window("window position must be constant"));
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
            arguments.push(Expr::SignedInteger {
                value: 1,
                length: 1,
                precision: 1,
            });
        }
        let result = if matches!(self.function, WindowFunction::Lead | WindowFunction::Lag)
            && arguments.len() == 3
        {
            let Some(offset_type) = offset_value_type(&arguments) else {
                return Ok(None);
            };
            offset_type
        } else {
            self.function.result_type(&arguments, context)
        };
        let nullable = result.is_none()
            || !matches!(
                self.function,
                WindowFunction::PercentRank
                    | WindowFunction::CumeDist
                    | WindowFunction::RowNumber
                    | WindowFunction::Rank
                    | WindowFunction::DenseRank
            );
        let (return_type, width) = result.unzip();
        let function = query::BoundFunction::Native(self.function);
        Ok(Some(Expr::Window(Box::new(Window {
            function,
            arguments,
            distinct,
            nullable,
            display_width: width.unwrap_or_default(),
            return_type,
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
    arguments: &[Expr],
) -> Option<Option<(SqlType, ColumnWidth)>> {
    let [value, _, default] = arguments else {
        return None;
    };
    let input = |value: &Expr| {
        if crate::set::is_null_output(value) {
            Some(None)
        } else {
            Some(Some((value.operand_type()?.clone(), value.width())))
        }
    };
    let left = input(value)?;
    let right = input(default)?;
    if left
        .iter()
        .chain(&right)
        .any(|(column_type, _)| !column_type.is_decimal() && column_type.integer_width().is_none())
    {
        return None;
    }
    let mut result = crate::set::merge_types(left, right)?;
    if let Some((declaration, _)) = &mut result {
        crate::set::promote_small_integer(declaration);
    }
    Some(result)
}

fn is_name_error(error: &error::Error) -> bool {
    matches!(error.downcast_ref(), Some(LookupError::UnknownColumn(..)
        | LookupError::AmbiguousColumn(..) | LookupError::QualifiedUsingColumn))
}

impl<'sql> WindowSpecInput<'sql> {
    pub(super) fn bind_call(
        &self,
        routine: ::sql_types::postgres::routines::Routine,
        arguments: Vec<Expr>,
        scope: &Namespace<'_, 'sql>,
        context: BindingContext<'_>,
        location: ColumnScope,
        catalog: &impl BindingCatalog,
    ) -> error::Result<Option<Expr>> {
        if !scope.query_windows || scope.set_output
            || !matches!(location, ColumnScope::FieldList | ColumnScope::Order)
        {
            return Err(crate::diagnostic::window("window functions are not allowed here"));
        }
        let Some(specification) = self.bind(None, true, scope, context, location, catalog)? else {
            return Ok(None);
        };
        Ok(Some(Expr::Window(Box::new(Window {
            function: query::BoundFunction::Catalog(routine.into()),
            arguments,
            distinct: false,
            nullable: false,
            display_width: ColumnWidth::Default,
            return_type: Some(routine.result.sql_type()),
            specification: specification.keys,
            frame: specification.frame.shape,
            frame_offsets: specification.frame.offsets,
            frame_written: self.frame.is_some(),
            from_first: true,
            ignore_nulls: false,
        }))))
    }

    pub(super) fn read(
        spec: ParsedWindowSpec<'sql>,
        context: BindingContext<'_>,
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

    pub(super) fn references_column(&self) -> bool {
        self.partition
            .iter()
            .chain(self.order.iter().map(|(key, _)| key))
            .any(OperandInput::references_column)
    }

    fn bind(
        &self,
        name: Option<&[u8]>,
        ignores_frame: bool,
        scope: &Namespace<'_, 'sql>,
        context: BindingContext<'_>,
        location: ColumnScope,
        catalog: &impl BindingCatalog,
    ) -> error::Result<Option<ResolvedWindowSpec>> {
        let mut result = WindowSpec::default();
        let mut inherited_frame = None;
        if let Some(reference) = self.reference {
            let inherited = scope
                .named_windows
                .iter()
                .find(|definition| catalog.identifier_names_equal(reference, definition.name))
                .ok_or_else(|| {
                    crate::diagnostic::window(format!("window {} does not exist", String::from_utf8_lossy(reference)))
                })?;
            if inherited.frame.is_some() && (name.is_some() || self.frame.is_some()) {
                return Err(crate::diagnostic::window(format!(
                    "cannot override frame of window {}",
                    String::from_utf8_lossy(reference)
                )));
            }
            if !self.partition.is_empty() {
                return Err(crate::diagnostic::window("cannot override PARTITION BY of a window"));
            }
            if !self.order.is_empty() && !inherited.specification.order.is_empty() {
                return Err(crate::diagnostic::window(format!(
                    "cannot override ORDER BY of window {}",
                    String::from_utf8_lossy(inherited.name)
                )));
            }
            result = inherited.specification.clone();
            inherited_frame = inherited.frame.as_ref();
        }
        if self.order.iter().any(|(key, _)| {
            matches!(
                key,
                OperandInput::Constant(Expr::SignedInteger { .. })
            )
        }) {
            return Err(crate::diagnostic::window("positional ORDER BY is not allowed in a window definition"));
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

        let bind = |input: &OperandInput<'sql>| -> error::Result<Option<Expr>> {
            let expression = input
                .bind(scope, context, location, catalog)
                .map_err(|error| {
                    match (error, frame) {
                        (error, Err(reason)) if is_name_error(&error) => {
                            // Frame checks run before resolving the names of partition and order keys.
                            frame_error(reason)
                        }
                        (error, _) => error,
                    }
                })?;
            if let Some(value) = &expression {
                if value.has_window(scope) {
                    return Err(match frame {
                        Err(error) => frame_error(error),
                        Ok(_) => crate::diagnostic::window("window function calls cannot be nested"),
                    });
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
            result.order.push(SortKey {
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
                .ok_or_else(crate::diagnostic::invalid_span)?
                .to_vec();
        }
        let frame = frame.map_err(frame_error)?;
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
                                .ok_or_else(crate::diagnostic::invalid_span)?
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
    specification: WindowSpec,
    frame: Option<BoundFrame>,
}

pub(crate) fn named_window_columns(windows: &[NamedWindow<'_>]) -> Vec<ColumnRef> {
    fn collect(expression: &Expr, columns: &mut Vec<ColumnRef>) {
        match expression {
            Expr::Column(value) => columns.push(value.clone()),
            Expr::Arithmetic(arithmetic) => {
                collect(&arithmetic.left, columns);
                collect(&arithmetic.right, columns);
            }
            Expr::Bitwise { operands, .. } | Expr::Round { operands, .. } | Expr::IfNull { operands, .. } | Expr::Coalesce { operands, .. } | Expr::NullIf { operands, .. }
            | Expr::StringEdit { function: parser::expression::StringEditFunction::Substring, operands, .. } => {
                for operand in operands {
                    collect(operand, columns);
                }
            }
            Expr::Case(case) => {
                for value in case.expressions() {
                    collect(value, columns);
                }
            }
            Expr::Negate(value) | Expr::Cast { value, .. } | Expr::Collate { value, .. } => collect(value, columns),
            Expr::Predicate(predicate) => {
                predicate.any_operand(|operand| {
                    collect(operand, columns);
                    false
                });
            }
            Expr::Row(items) => {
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

pub(crate) fn bind_named_windows<'sql>(
    definitions: &'sql [Node],
    scope: &Namespace<'_, 'sql>,
    context: BindingContext<'_>,
    catalog: &impl BindingCatalog,
) -> error::Result<Option<Vec<NamedWindow<'sql>>>> {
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
        return Err(error);
    }
    Ok(Some(windows))
}

fn named_window(node: &Node) -> (&[u8], ParsedWindowSpec<'_>) {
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
) -> (Vec<usize>, Option<error::Error>) {
    let mut order = Vec::new();
    if definitions.len() > 127 {
        return (order, Some(crate::diagnostic::window("too many window definitions")));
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
                    return (order, Some(crate::diagnostic::window("window definition does not exist")));
                };
                match states[parent] {
                    DefinitionState::Pending => {
                        states[parent] = DefinitionState::Visiting;
                        pending.push(parent);
                        continue;
                    }
                    DefinitionState::Visiting => {
                        return (order, Some(crate::diagnostic::window("circular window definition")));
                    }
                    DefinitionState::Ordered => (),
                }
            }
            if order
                .iter()
                .any(|&prior| equal(name, named_window(&definitions[prior]).0))
            {
                return (order, Some(crate::diagnostic::window("window is defined more than once")));
            }
            pending.pop();
            states[index] = DefinitionState::Ordered;
            order.push(index);
        }
    }
    (order, None)
}
