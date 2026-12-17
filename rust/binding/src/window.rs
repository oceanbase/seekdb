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

use crate::namespace::LookupError;
use crate::scalar::ExpressionScope;
use parser::{expression::WindowSpec as ParsedWindowSpec, query::SortDirection};
use parser::Node;

use crate::scalar::OperandInput;
use crate::window_frame::{
    self, BoundFrame, BoundFrameOffset, BoundIntervalUnit, ExplicitFrame, FrameError, FrameInput,
};
use crate::{BindingCatalog, BindingContext, ColumnRef, ColumnScope, Expr, Namespace, SortKey};
use query::{Window, WindowSpec};
use catalog_types::ColumnWidth;

fn frame_error(error: FrameError) -> error::Error {
    crate::diagnostic::window(match error {
        FrameError::Syntax => "invalid window frame",
        FrameError::RangeOrder => "invalid ORDER BY for RANGE frame",
        FrameError::InvalidUse => "invalid use of a window frame",
    })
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
            function: routine.into(),
            arguments,
            nullable: false,
            display_width: ColumnWidth::Default,
            return_type: Some(routine.result.sql_type()),
            specification: specification.keys,
            frame: specification.frame.shape,
            frame_offsets: specification.frame.offsets,
            frame_written: self.frame.is_some(),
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
