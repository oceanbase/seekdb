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

//! Freeze slot declarations after physical rewrites and before creating
//! execution state. Storage descriptions do not open scans or read values.

use crate::PlanBuildError;
use physical_plan::{
    AggregateExpr, Inner, JoinCondition, JoinMethod, JoinOutput, Operator, OperatorKind,
    PhysicalPlan, ProbeKind, Projection, ProjectionItem, ScalarOutput, ScalarProbe, WindowInput,
    WindowValue,
};
use sql_types::{ColumnDesc, Oid, RowLayout, SqlType};
use std::sync::Arc;

type Layout = Arc<RowLayout>;
type Result<T> = std::result::Result<T, PlanBuildError>;

fn invalid() -> PlanBuildError {
    PlanBuildError::Evaluation(physical_expr::Error::InvalidProgram)
}

fn column(input: &RowLayout, index: usize) -> Result<ColumnDesc> {
    input.column(index).cloned().ok_or_else(invalid)
}

fn nullable(declaration: &SqlType) -> ColumnDesc {
    ColumnDesc::new(declaration.clone(), true)
}

fn layout(columns: impl IntoIterator<Item = ColumnDesc>) -> Layout {
    Arc::new(RowLayout::new(columns.into_iter().collect()))
}

// A multidimensional array has the same OID as its one-dimensional form.
fn array_result(element: Oid) -> Result<SqlType> {
    if element.is_true_array() {
        Ok(element.sql_type())
    } else {
        Ok(element.array_type().ok_or_else(invalid)?.sql_type())
    }
}

fn aggregate(expression: &AggregateExpr, input: &RowLayout) -> Result<ColumnDesc> {
    use sql_types::postgres::builtins::procedure::OrderedSet as OrderedKind;
    use AggregateExpr::*;
    let declaration = match expression {
        OrderedSet(call) => {
            let result = match call.kind {
                OrderedKind::Rank | OrderedKind::DenseRank => Oid::INT8,
                OrderedKind::PercentRank | OrderedKind::CumeDist => Oid::FLOAT8,
                _ if !call.multiple => return Ok(nullable(&column(input, call.start.0)?.sql_type)),
                _ => call.element,
            };
            if call.multiple {
                result.array_type().ok_or_else(invalid)?
            } else {
                result
            }
            .sql_type()
        }
        Ordered { call, layout, .. } => return aggregate(call, layout),
        SharedFinal { program, .. } | User { program, .. } => program
            .finish
            .as_ref()
            .unwrap_or(&program.step)
            .result_type()
            .clone(),
        Call(call) => match call.result_oid() {
            Oid::ANYELEMENT | Oid::ANYCOMPATIBLE | Oid::ANYARRAY => {
                column(input, call.unary_input().ok_or_else(invalid)?.0)?.sql_type
            }
            oid if oid.is_builtin() => oid.sql_type(),
            _ => return Err(invalid()),
        },
        Grouping(_) => Oid::INT4.sql_type(),
        GroupKey(slot) | Dependent(slot) | Extremum { slot, .. } => column(input, slot.0)?.sql_type,
        CountAll | Count(_) | CountDistinct(_) => {
            return Ok(ColumnDesc::new(Oid::INT8.sql_type(), false))
        }
        JsonAgg { kind, .. } => if kind.binary { Oid::JSONB } else { Oid::JSON }.sql_type(),
        ArrayAgg { element, .. } | CombineArray { element, .. } => array_result(*element)?,
        StringAgg { slot, .. } => {
            // The aggregate is unbounded even when its argument is a
            // length-constrained literal or a varchar column.
            match column(input, slot.0)?.sql_type.base_type().oid() {
                Oid::BYTEA => Oid::BYTEA.sql_type(),
                _ => Oid::TEXT.sql_type(),
            }
        }
        PartialString { .. } | PartialArray { .. } => Oid::BYTEA.sql_type(),
        CombineString(_) => Oid::TEXT.sql_type(),
        NumericSum(_) => Oid::NUMERIC.sql_type(),
        Sum { result_type, .. } => result_type.clone(),
    };
    Ok(ColumnDesc::new(declaration, true))
}

fn window(value: &WindowValue, input: &RowLayout) -> Result<ColumnDesc> {
    use WindowValue::*;
    Ok(match value {
        RowNumber | Rank | DenseRank => ColumnDesc::new(Oid::INT8.sql_type(), false),
        PercentRank | CumeDist => ColumnDesc::new(Oid::FLOAT8.sql_type(), false),
        Ntile(_) => nullable(&Oid::INT4.sql_type()),
        Lag(slot) => nullable(&column(input, slot.0)?.sql_type),
        Offset { value, .. } | First(value) | Last(value) | Nth(value, _) => match value {
            WindowInput::Column { slot, .. } => nullable(&column(input, slot.0)?.sql_type),
            WindowInput::Deferred { expression, .. } => nullable(expression.result_type()),
        },
    })
}

fn window_output(
    input: &RowLayout,
    expressions: impl Iterator<Item = (usize, Result<ColumnDesc>)>,
) -> Result<Layout> {
    let mut columns = input
        .columns()
        .iter()
        .cloned()
        .map(Some)
        .collect::<Vec<_>>();
    for (index, expression) in expressions {
        if index >= columns.len() {
            columns.resize(index + 1, None);
        }
        columns[index] = Some(expression?);
    }
    Ok(layout(
        columns
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .ok_or_else(invalid)?,
    ))
}

fn project(projection: &Projection, input: &RowLayout) -> Result<Layout> {
    Ok(match projection {
        Projection::Prefix(width) => layout(
            input
                .columns()
                .get(..*width)
                .ok_or_else(invalid)?
                .iter()
                .cloned(),
        ),
        Projection::Expressions { items, .. } => {
            let mut columns = Vec::with_capacity(items.len());
            for item in items {
                columns.push(match item {
                    ProjectionItem::Forward(slot) => column(input, slot.0)?,
                    ProjectionItem::Constant(_, declaration) => declaration.clone(),
                    ProjectionItem::Compute { result_type, .. } => nullable(result_type),
                });
            }
            layout(columns)
        }
    })
}

fn join<T, I>(
    outer: &RowLayout,
    inner: &RowLayout,
    method: Option<&JoinMethod>,
    condition: &JoinCondition<T, I>,
) -> Layout {
    if matches!(
        method,
        Some(JoinMethod::HashRightSemi { .. } | JoinMethod::MergeRightAnti { .. })
    ) {
        return layout(inner.columns().iter().cloned());
    }
    if matches!(method, Some(JoinMethod::CountedHash { .. })) {
        // Each matching occurrence produces one zero-column row. The
        // enclosing COUNT(*) owns the single integer result.
        return layout([]);
    }
    let mut columns = outer.columns().to_vec();
    if condition.left_nulls.is_some() {
        for column in &mut columns {
            column.nullable = true;
        }
    }
    match condition.output {
        JoinOutput::Semi | JoinOutput::Anti => (),
        JoinOutput::Matches => columns.extend_from_slice(inner.columns()),
        JoinOutput::PreserveLeft { null_width } => columns.extend(
            inner
                .columns()
                .iter()
                .take(null_width)
                .map(|c| nullable(&c.sql_type)),
        ),
    }
    layout(columns)
}

pub fn bind_output<T, I>(
    root: &mut Operator<T, I>,
    output: &RowLayout,
    describe: impl Fn(&T, Option<&[usize]>, bool) -> Result<RowLayout>,
) -> Result<()> {
    let slots = physical_plan::scan_slots(root);
    let mut binder = Binder {
        describe: &describe,
        outer: None,
        images: true,
    };
    binder.node(root, Some(Arc::new(output.clone())), slots.as_deref())?;
    Ok(())
}

struct Binder<'a, T> {
    images: bool,
    outer: Option<Layout>,
    describe: &'a dyn Fn(&T, Option<&[usize]>, bool) -> Result<RowLayout>,
}

impl<T> Binder<'_, T> {
    fn correlated(&self, outer: Layout) -> Binder<'_, T> {
        Binder {
            describe: self.describe,
            outer: Some(outer),
            images: false,
        }
    }

    fn join_input<I>(
        &mut self,
        inner: &mut Inner<T, I>,
        left: &Layout,
        condition: &JoinCondition<T, I>,
    ) -> Result<Layout> {
        if !condition.lateral && condition.reuse != physical_plan::InnerReuse::Empty {
            return self.inner(inner);
        }
        let columns = self.join_prefix(condition.parent_width, left)?;
        self.correlated(layout(columns)).inner(inner)
    }

    fn join_prefix(&self, width: usize, left: &RowLayout) -> Result<Vec<ColumnDesc>> {
        let mut columns = Vec::new();
        if width != 0 {
            columns.extend_from_slice(
                self.outer
                    .as_ref()
                    .and_then(|outer| outer.columns().get(..width))
                    .ok_or_else(invalid)?,
            );
        }
        columns.extend_from_slice(left.columns());
        Ok(columns)
    }

    fn on_probes<I>(
        &self,
        condition: &mut JoinCondition<T, I>,
        left: &RowLayout,
        right: &RowLayout,
    ) -> Result<()> {
        if !condition.on_probes.is_empty() {
            let mut columns = self.join_prefix(condition.parent_width, left)?;
            columns.extend_from_slice(right.columns());
            self.correlated(layout(columns))
                .probes(&mut condition.on_probes, self.outer.clone())?;
        }
        Ok(())
    }

    fn subplan<I>(&mut self, plan: &mut PhysicalPlan<T, I>) -> Result<Layout> {
        // Inner readers use Inputs::subquery, dropping the enclosing
        // selection. Image columns only exist on the outer write target.
        let mut nested = Binder {
            describe: self.describe,
            outer: self.outer.clone(),
            images: false,
        };
        nested.node(&mut plan.root, Some(Arc::new(plan.output.clone())), None)
    }

    fn inner<I>(&mut self, inner: &mut Inner<T, I>) -> Result<Layout> {
        match inner {
            Inner::Table(table) => Ok(Arc::new((self.describe)(table, None, self.images)?)),
            Inner::Query(plan) => self.subplan(plan),
        }
    }

    fn probes<I>(
        &mut self,
        probes: &mut [ScalarProbe<T, I>],
        ancestor: Option<Layout>,
    ) -> Result<Vec<ColumnDesc>> {
        let mut columns = Vec::new();
        for probe in probes {
            let declared = match &probe.kind {
                ProbeKind::Scalar(ScalarOutput::Layout(output))
                | ProbeKind::Exists(Some(output)) => Some(Arc::new(output.clone())),
                ProbeKind::RowTest {
                    output: Some(output),
                    ..
                } => Some(Arc::new((**output).clone())),
                _ => None,
            };
            // Cache::start evaluates the startup gate before a local
            // row exists, so BindOuter receives just the ancestor values.
            let input = if matches!(probe.kind, ProbeKind::StartupFilter) {
                Binder {
                    describe: self.describe,
                    outer: ancestor.clone(),
                    images: false,
                }
                .node(&mut probe.input, declared, None)?
            } else {
                self.node(&mut probe.input, declared, None)?
            };
            match &probe.kind {
                ProbeKind::Scalar(_) => columns.push(nullable(&column(&input, 0)?.sql_type)),
                ProbeKind::IntegerLookup { output, .. } => {
                    columns.push(nullable(&column(&input, output.0)?.sql_type))
                }
                ProbeKind::Row(fields) => {
                    // A row subquery occupies one record slot, regardless of arity.
                    let fields = fields
                        .iter()
                        .enumerate()
                        .map(|(index, field)| (format!("f{}", index + 1), field.clone()))
                        .collect();
                    columns.push(nullable(
                        &SqlType::anonymous_record(fields).ok_or_else(invalid)?,
                    ));
                }
                ProbeKind::Array { result, .. } => columns.push(nullable(result)),
                ProbeKind::Exists(_)
                | ProbeKind::IntegerExists { .. }
                | ProbeKind::RowTest { .. }
                | ProbeKind::StartupFilter => columns.push(nullable(&Oid::BOOL.sql_type())),
            }
        }
        Ok(columns)
    }

    fn node<I>(
        &mut self,
        node: &mut Operator<T, I>,
        expected: Option<Layout>,
        slots: Option<&[usize]>,
    ) -> Result<Layout> {
        use OperatorKind::*;
        let output = match &mut node.kind {
            OneRow => layout([]),
            Scan {
                access:
                    physical_plan::ScanAccess::Secondary {
                        key: physical_plan::IndexSearch::Endpoint(_),
                        ..
                    },
                ..
            } => expected.clone().ok_or_else(invalid)?,
            Scan { table, .. } => Arc::new((self.describe)(table, slots, self.images)?),
            Filter { input, .. } if matches!(input.kind, OneRow) => {
                // A pruned lateral branch keeps its declared width only above
                // the false gate. OneRow always produces a zero-column row.
                self.node(input, None, None)?;
                node.output.clone()
            }
            Filter { input, .. } | Limit { input, .. } | LockRows { input, .. } => {
                self.node(input, expected.clone(), slots)?
            }
            Gather { input, .. } => {
                // Workers and suspended branches each start a new scan selection.
                // A surrounding join may have cleared its own selection, which
                // would add unused system columns to the bound scan layout.
                let selected = physical_plan::scan_slots(input);
                self.node(input, expected.clone(), selected.as_deref())?
            }
            Sample { input, .. } => self.node(input, expected.clone(), None)?,
            BindOuter { input } => {
                let input = self.node(input, None, slots)?;
                let outer = self.outer.as_ref().ok_or_else(invalid)?;
                layout(outer.columns().iter().chain(input.columns()).cloned())
            }
            Page { input, ties, .. } => {
                // A late ProjectSet can remove sort-only columns. The
                // boundary keys refer to its current output slots.
                let output = self.node(input, expected.clone(), slots)?;
                if let Some((bound, _)) = ties {
                    *bound = output.clone();
                }
                output
            }
            SetOp {
                input,
                input_layout,
                keys,
                ..
            } => {
                // INTERSECT/EXCEPT consume the private source flag. Only
                // the grouping keys are visible on the outgoing edge.
                *input_layout = self.node(input, Some(input_layout.clone()), slots)?;
                layout(
                    keys.iter()
                        .map(|key| column(input_layout, key.slot.0))
                        .collect::<Result<Vec<_>>>()?,
                )
            }
            Sort {
                input,
                input_layout,
                ..
            }
            | Distinct {
                input,
                input_layout,
                ..
            } => {
                *input_layout = self.node(
                    input,
                    expected.clone().or_else(|| Some(input_layout.clone())),
                    slots,
                )?;
                input_layout.clone()
            }
            Values { rows } if rows.is_empty() => node.output.clone(),
            Values { rows } => layout(
                rows.first()
                    .into_iter()
                    .flat_map(|row| row.iter().map(|expr| nullable(expr.result_type()))),
            ),
            Images { .. } => expected.clone().ok_or_else(invalid)?,
            ScalarSubquery {
                input,
                result_type,
                replaces_minmax,
            } => {
                let output = layout([nullable(result_type)]);
                // An index endpoint returns one signed value. The index
                // accessor widens it to i64, the SQL result retains its width.
                self.node(input, replaces_minmax.then(|| output.clone()), slots)?;
                output
            }
            Projection { input, expressions } => {
                let input = self.node(input, None, slots)?;
                project(expressions, &input)?
            }
            ProjectSet { input, targets } => {
                self.node(input, None, slots)?;
                layout(targets.iter().map(|expr| nullable(expr.result_type())))
            }
            Append { children } | ValueRows { children } => {
                let mut common = expected.clone();
                for child in children {
                    let selected;
                    let branch = if matches!(
                        child.kind,
                        Scan {
                            access: physical_plan::ScanAccess::Table(_),
                            ..
                        }
                    ) {
                        slots
                    } else {
                        selected = physical_plan::scan_slots(child);
                        selected.as_deref()
                    };
                    let child_layout = self.node(child, common.clone(), branch)?;
                    common.get_or_insert(child_layout);
                }
                common.unwrap_or_else(|| layout([]))
            }
            MergeAppend {
                children,
                input_layout,
                ..
            } => {
                for child in children.iter_mut() {
                    let selected = physical_plan::scan_slots(child);
                    self.node(child, Some(input_layout.clone()), selected.as_deref())?;
                }
                input_layout.clone()
            }
            Recursive { input, .. } => {
                // SEARCH and CYCLE append fields to the operator, not the seed.
                self.node(input, Some(input.output.clone()), None)?;
                node.output.clone()
            }
            Aggregate {
                input,
                input_layout,
                expressions,
                ..
            } => {
                *input_layout = self.node(input, Some(input_layout.clone()), slots)?;
                layout(
                    expressions
                        .iter()
                        .map(|expr| aggregate(expr, input_layout))
                        .collect::<Result<Vec<_>>>()?,
                )
            }
            WindowRows {
                input,
                input_layout,
                outputs,
                ..
            } => {
                *input_layout = self.node(input, Some(input_layout.clone()), slots)?;
                window_output(
                    input_layout,
                    outputs
                        .iter()
                        .map(|(slot, value)| (slot.0, window(value, input_layout))),
                )?
            }
            WindowAggregates {
                input,
                input_layout,
                outputs,
                expressions,
                ..
            } => {
                *input_layout = self.node(input, Some(input_layout.clone()), slots)?;
                window_output(
                    input_layout,
                    outputs
                        .iter()
                        .zip(expressions.iter())
                        .map(|(slot, expr)| (slot.0, aggregate(expr, input_layout))),
                )?
            }
            FunctionScan {
                input,
                functions,
                ordinality,
            } => {
                if let Some(input) = input {
                    self.node(input, None, None)?;
                }
                // The catalog supplied field types before the argument
                // projection replaced subqueries by slots. Keep that exact
                // declaration, including nullable padding for ROWS FROM.
                let width = functions
                    .iter()
                    .map(|function| function.width)
                    .sum::<usize>()
                    + usize::from(*ordinality);
                if width != node.output.len() {
                    return Err(invalid());
                }
                node.output.clone()
            }
            ScalarApply { outer, probes } => {
                let outer = self.node(outer, None, slots)?;
                layout(
                    outer.columns().iter().cloned().chain(
                        self.correlated(outer.clone())
                            .probes(probes, self.outer.clone())?,
                    ),
                )
            }
            SubqueryFilter { outer, inner, .. } => {
                self.inner(inner)?;
                self.node(outer, expected.clone(), slots)?
            }
            Join {
                outer,
                inner,
                method,
                condition,
            } => {
                let left = self.node(outer, None, None)?;
                let right = self.join_input(inner, &left, condition)?;
                self.on_probes(condition, &left, &right)?;
                join(&left, &right, Some(method), condition)
            }
            IndexNestedLoopJoin(index) => {
                let left = self.node(&mut index.outer, None, slots)?;
                let right = (self.describe)(&index.inner.table, None, self.images)?;
                self.on_probes(&mut index.condition, &left, &right)?;
                join(&left, &right, None, &index.condition)
            }
        };
        node.output = expected.unwrap_or(output);
        Ok(node.output.clone())
    }
}
