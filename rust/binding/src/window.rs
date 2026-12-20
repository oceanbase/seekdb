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
use parser::expression::WindowSpec as ParsedWindowSpec;
use crate::tail::SortInput;
use parser::Node;

use crate::scalar::OperandInput;
use crate::window_frame::{
    self, BoundFrame, BoundFrameOffset, BoundIntervalUnit, ExplicitFrame, FrameError, FrameInput,
};
use crate::{BindingCatalog, BindingContext, ColumnRef, ColumnScope, Expr, Namespace};
use query::{Window, WindowSpec};
use catalog_types::ColumnWidth;

fn frame_error(error: FrameError) -> error::Error {
    crate::diagnostic::window(match error {
        FrameError::Syntax => "invalid window frame",
        FrameError::RangeOrder => "invalid ORDER BY for RANGE frame",
        FrameError::InvalidUse => "invalid use of a window frame",
    })
}

fn range_offset_type(
    catalog: &dyn crate::catalog::Builtins,
    key: sql_types::Oid,
    value: &Expr,
    position: usize,
) -> error::Result<sql_types::Oid> {
    use sql_types::{Oid, postgres::routines::Coercion};
    use sql_error::{Diagnostic, SqlState};
    let key = if matches!(key, Oid::VARCHAR | Oid::NAME) { Oid::TEXT } else { key };
    let unsupported = || format!("RANGE with offset PRECEDING/FOLLOWING is not supported for column type {}",key.display_name());
    let target = match key {
        Oid::INT2 | Oid::INT4 | Oid::INT8 => Oid::INT8,
        Oid::FLOAT4 | Oid::FLOAT8 => Oid::FLOAT8,
        Oid::NUMERIC => Oid::NUMERIC,
        Oid::DATE | Oid::TIMESTAMP | Oid::TIMESTAMPTZ | Oid::INTERVAL | Oid::TIME | Oid::TIME_WITH_TIME_ZONE => Oid::INTERVAL,
        _ => return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED, unsupported()).at_offset(position).into()),
    };
    if let Some(actual) = crate::overload::input(value) {
        if !crate::overload::allowed(catalog, actual, target, Coercion::Implicit)? {
            let mut report = Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                format!("{} and offset type {}", unsupported(),actual.display_name()));
            report.hint = Some("Cast the offset value to an appropriate type.".into());
            return Err(report.at_offset(position).into());
        }
    }
    Ok(target)
}

struct ResolvedWindowSpec {
    explicit: bool,
    keys: WindowSpec,
    frame: BoundFrame,
}

pub(super) struct WindowSpecInput<'sql> {
    reference: Option<&'sql [u8]>,
    direct_reference: bool,
    reference_offset: Option<usize>,
    partition: Vec<OperandInput<'sql>>,
    order: Vec<SortInput<OperandInput<'sql>>>,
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
        aggregate_result: Option<sql_types::SqlType>,
        ignore_nulls: bool,
        offset: Option<usize>,
        scope: &Namespace<'_, 'sql>,
        context: BindingContext<'_>,
        location: ColumnScope,
        catalog: &impl BindingCatalog,
    ) -> error::Result<Option<Expr>> {
        if !scope.query_windows || scope.set_output
            || !matches!(location, ColumnScope::FieldList | ColumnScope::Order)
        {
            let clause = match location {
                ColumnScope::Where => "in WHERE",
                ColumnScope::On => "in JOIN conditions",
                ColumnScope::Group => "in GROUP BY",
                ColumnScope::Having | ColumnScope::HavingAggregate => "in HAVING",
                ColumnScope::NamedWindow => "in window definitions",
                ColumnScope::From => "in functions in FROM",
                _ => "here",
            };
            let error = crate::diagnostic::window(format!("window functions are not allowed {clause}"));
            return Err(crate::diagnostic::locate(error, offset));
        }
        use sql_types::postgres::builtins::procedure as proc;
        let ignores_frame = routine.kind == sql_types::postgres::routines::ProcedureKind::Window
            && !matches!(routine.oid, proc::FIRST_VALUE | proc::LAST_VALUE | proc::NTH_VALUE);
        let Some(specification) = self.bind(None, ignores_frame, scope, context, location, catalog)? else {
            return Ok(None);
        };
        let return_type = if let Some(result) = aggregate_result {
            // Preserve the actual array/element type chosen by overload resolution.
            result
        } else if matches!(routine.result, sql_types::Oid::ANYELEMENT | sql_types::Oid::ANYCOMPATIBLE) {
            arguments.first().and_then(Expr::sql_type).ok_or_else(sql_error::unsupported)?
        } else {
            routine.result.sql_type()
        };
        Ok(Some(Expr::Window(Box::new(Window {
            function: routine.into(),
            nullable: crate::overload::nullable(routine, &arguments),
            arguments,
            display_width: ColumnWidth::Default,
            return_type: Some(return_type),
            specification: specification.keys,
            frame: specification.frame.shape,
            frame_offsets: specification.frame.offsets,
            frame_written: specification.explicit,
            reference: self.reference.filter(|_| self.direct_reference).map(<[u8]>::to_vec),
            ignore_nulls,
        }))))
    }

    pub(super) fn read(
        spec: ParsedWindowSpec<'sql>,
        context: BindingContext<'_>,
        depth: usize,
        allow_placeholder: bool,
    ) -> Option<Self> {
        let reference = spec.reference().map(Node::as_text);
        let operand = |node| OperandInput::read_operand(node, context, depth);
        let frame = match spec.frame() {
            Some(frame) => Some(FrameInput::read(frame, context, depth, allow_placeholder)?),
            None => None,
        };
        Some(Self {
            reference,
            direct_reference: spec.direct_reference(),
            reference_offset: spec.reference().map(|node| node.span().start),
            frame,
            partition: spec
                .partition()
                .iter()
                .map(operand)
                .collect::<Option<_>>()?,
            order: spec
                .order()
                .map(|key| Some(SortInput::new(operand(key.expression)?, &key, context)))
                .collect::<Option<_>>()?,
            first_sort: spec.order().next().map(|key| key.expression),
        })
    }

    pub(super) fn references_column(&self) -> bool {
        self.partition
            .iter()
            .chain(self.order.iter().map(|key| &key.value))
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
                    let error = sql_error::Diagnostic::error(sql_error::SqlState::UNDEFINED_OBJECT,
                        format!("window \"{}\" does not exist", String::from_utf8_lossy(reference)));
                    crate::diagnostic::locate(error.into(), self.reference_offset)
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
        if !context.catalog_types && self.order.iter().any(|key| {
            matches!(
                &key.value,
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
                exclusion: frame.shape.exclusion,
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
                        Ok(_) => crate::diagnostic::locate(
                            crate::diagnostic::window("window functions are not allowed in window definitions"),
                            input.call_offset()),
                    });
                }
                if location == ColumnScope::NamedWindow && value.uses_query_scope(scope, false) {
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
        for key in &self.order {
            let Some(expression) = bind(&key.value)? else {
                return Ok(None);
            };
            result.order.push(key.bound(expression));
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
        if let Some(source) = &self.frame {
            if source.shape.unit == parser::FrameUnit::Range && result.order.len() != 1
                && source.offsets.iter().any(Option::is_some)
            {
                return Err(sql_error::Diagnostic::error(sql_error::SqlState::WINDOWING_ERROR,
                    "RANGE with offset PRECEDING/FOLLOWING requires exactly one ORDER BY column")
                    .at_offset(source.position).into());
            }
            if source.shape.unit == parser::FrameUnit::Groups && result.order.is_empty() {
                return Err(sql_error::Diagnostic::error(sql_error::SqlState::WINDOWING_ERROR,
                    "GROUPS mode requires an ORDER BY clause").at_offset(source.position).into());
            }
        }
        let frame = frame.map_err(frame_error)?;
        let mut offsets = [None, None];
        if !ignores_frame {
            if let Some(source) = &self.frame {
                for (index, ((offset, input), unit)) in offsets
                    .iter_mut()
                    .zip(&source.offsets)
                    .zip(source.interval_units).enumerate()
                {
                    if let Some(input) = input {
                        let Some(mut value) = bind(input)? else {
                            return Ok(None);
                        };
                        use sql_types::postgres::routines::Coercion;
                        use sql_types::Oid;
                        let location = source.locations[index];
                        if input.references_column() {
                            let label = match frame.unit {
                                parser::FrameUnit::Rows => "ROWS",
                                parser::FrameUnit::Groups => "GROUPS",
                                parser::FrameUnit::Range => "RANGE",
                            };
                            return Err(sql_error::Diagnostic::error(sql_error::SqlState::INVALID_COLUMN_REFERENCE,
                                format!("argument of {label} must not contain variables")).at_offset(location).into());
                        }
                        let mut implicit_cast = false;
                        if unit.is_none() && context.catalog_types {
                            let builtins = catalog.builtins().ok_or_else(sql_error::unsupported)?;
                            let target = if frame.unit == parser::FrameUnit::Range {
                                let ty = result.order.first().and_then(|key| key.expression.sql_type())
                                    .map(|ty| ty.oid()).ok_or_else(sql_error::unsupported)?;
                                range_offset_type(builtins, ty, &value, location)?
                            } else { Oid::INT8 };
                            implicit_cast = !matches!(value, Expr::Literal(_) | Expr::Null)
                                && value.sql_type().is_some_and(|ty| ty.oid() != target && ty.oid() != Oid::UNKNOWN);
                            value = crate::overload::coerce(builtins, value, target.sql_type(), Coercion::Implicit)?;
                        }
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
                            implicit_cast,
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
            explicit: written || inherited_frame.is_some(),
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
        if let Expr::Column(value) = expression {
            columns.push(value.clone());
        }
        expression.for_each_child(|child| collect(child, columns));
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
                let error = crate::diagnostic::window(format!(
                    "window \"{}\" is already defined", String::from_utf8_lossy(name)));
                return (order, Some(crate::diagnostic::locate(error, Some(definitions[index].span().start))));
            }
            pending.pop();
            states[index] = DefinitionState::Ordered;
            order.push(index);
        }
    }
    (order, None)
}
