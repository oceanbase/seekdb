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

//! Estimate the selected physical path from catalog statistics and the
//! same page and CPU charges used by the optimizer. Never open an input cursor.
use physical_plan::OperatorKind;
use super::{Description, Evidence, Node, Operator, ReadPlan, Source, Step, TablePath};
use crate::{rows::Access, SelectColumn};
use optimizer::physical_planner::cost::{heap_pages, CPU_OPERATOR_COST, CPU_TUPLE_COST};
use physical_plan::{IndexSearch, Projection, ProjectionItem, ScanAccess};
use physical_expr::InputSlot;
use sql_types::{ColumnDesc, RowLayout};

#[derive(Clone, Copy)]
pub(super) struct Estimate {
    pub startup: f64,
    pub total: f64,
    pub rows: u64,
    pub width: i64,
}

fn width(column: &ColumnDesc) -> Option<i64> {
    let bytes = column.sql_type.oid().len_bytes();
    (bytes > 0).then_some(i64::from(bytes))
}

fn output_width(columns: &[SelectColumn]) -> Option<i64> {
    columns.iter().map(|c| width(&c.descriptor)).sum()
}

impl Estimate {
    fn sequential(
        access: &Access<'_>,
        table: &catalog::Relation,
        output: Option<&[SelectColumn]>,
    ) -> Option<Self> {
        let resolver = access.resolver().ok()?;
        let mut fixed = 0;
        let mut variable = false;
        let columns = table
            .codec()
            .columns()
            .iter()
            .filter(|c| c.visibility != catalog_types::ColumnVisibility::Hidden);
        for column in columns.clone() {
            match width(&column.column_type) {
                Some(bytes) => fixed += bytes,
                None => variable = true,
            }
        }
        let rows = match resolver.estimated_rows(table.oid()).ok()? {
            Some(n) if n.is_finite() => n,
            None if !variable => crate::select::initial_heap_rows(fixed),
            _ => return None,
        };
        let payload = if variable {
            let bytes = resolver.estimated_payload(table.oid()).ok()?;
            // The catalog sums only attributes with statistics. A sum
            // covering just the fixed fields says nothing about varlena.
            (bytes > fixed).then_some(bytes)?
        } else {
            fixed
        };
        // Analyzed payload describes the entire heap tuple. It cannot
        // supply a width for a subset of variable-length attributes.
        let projected = match output {
            Some(output) => output_width(output).or_else(|| {
                let original = output.iter().map(|c| &c.original_name);
                columns.map(|c| &c.name).eq(original).then_some(payload)
            })?,
            None => payload,
        };
        let rows = f64::from(rows);
        Some(Self {
            startup: 0.0,
            total: heap_pages(rows, payload) + rows * CPU_TUPLE_COST,
            rows: rows.round() as u64,
            width: projected,
        })
    }

    // A forwarding projection is folded into its producer. Window result
    // slots are typed NULLs until the owning layer fills them.
    fn project(&mut self, input: &Node, layout: &RowLayout) -> Option<()> {
        if let Node { kind: OperatorKind::Projection { expressions, .. }, .. } = input {
            let mut bytes = 0;
            for (index, column) in layout.columns().iter().enumerate() {
                if let Projection::Expressions { items, .. } = expressions {
                    if matches!(items.get(index)?, ProjectionItem::Constant(v, _) if v.is_null()) {
                        continue;
                    }
                }
                bytes += width(column)?;
            }
            self.width = bytes;
        }
        Some(())
    }

    fn window(
        mut self,
        layout: &RowLayout,
        keys: usize,
        outputs: impl Iterator<Item = InputSlot>,
    ) -> Option<Self> {
        let mut operations = keys;
        for slot in outputs {
            self.width += width(layout.column(slot.0)?)?;
            operations += 1;
        }
        // Charge each partition/peer comparison and transition per row.
        // As in scan path comparisons, this models CPU and excludes spill.
        self.total += self.rows as f64 * (CPU_TUPLE_COST + operations as f64 * CPU_OPERATOR_COST);
        Some(self)
    }
}

impl Step {
    fn estimate(
        &self,
        access: &Access<'_>,
        evidence: &Evidence<'_>,
        prior: &mut [Self],
        output: Option<&[SelectColumn]>,
        consumer: Option<&Node>,
    ) -> Option<Estimate> {
        // Do not report unfiltered cardinality for a restriction whose
        // selectivity is unknown, or charge the wrong input for a probe.
        if !self.filter.is_empty() {
            return None;
        }
        let node = match evidence.source {
            Source::Node(node) => node,
            _ => return None,
        };
        match (&self.op, node) {
            // The Filter rechecks the same equality used for the prefix.
            // Its selectivity is already included in the chosen path.
            (
                Operator::Scan {
                    index: Some(index),
                    parallel: false,
                    ..
                },
                Node { kind: OperatorKind::Scan {
                    table,
                    access: ScanAccess::Secondary {
                        key: IndexSearch::ParameterPrefix { bitmap: true, rows, index_cost, cost, .. },
                        ..
                    },
                }, .. },
            ) if index.bitmap && index.condition_slot.is_some() => {
                let [edge] = self.children.as_slice() else {
                    return None;
                };
                let child = prior.get_mut(edge.child.0)?;
                if !matches!(child.op, Operator::BitmapIndex { .. }) {
                    return None;
                }
                let matches = rows.round() as u64;
                child.estimate = Some(Estimate {
                    startup: 0.0,
                    total: *index_cost,
                    rows: matches,
                    width: 0,
                });
                let projected = output.and_then(output_width).or_else(|| {
                    let binding = access.binding(table).ok()?;
                    let mut leaves = binding.leaves();
                    let (_, leaf) = leaves.next()?;
                    if leaves.next().is_some() {
                        return None;
                    }
                    Some(Estimate::sequential(access, leaf, output)?.width)
                })?;
                Some(Estimate {
                    // Collect all locators before visiting the first heap page.
                    startup: index_cost + rows * CPU_OPERATOR_COST,
                    total: *cost,
                    rows: matches,
                    width: projected,
                })
            }
            _ if evidence.filtered_by.is_some() => None,
            (
                Operator::Scan {
                    path: TablePath::Sequential,
                    index: None,
                    parallel: false,
                    ..
                },
                Node { kind: OperatorKind::Scan { table, .. }, .. },
            ) => {
                let binding = access.binding(table).ok()?;
                let mut leaves = binding.leaves();
                let (_, leaf) = leaves.next()?;
                if leaves.next().is_some() {
                    return None;
                }
                Estimate::sequential(access, leaf, output)
            }
            (Operator::Result, Node { kind: OperatorKind::Projection { input, expressions }, .. }) => {
                let computed = match expressions {
                    Projection::Prefix(_) => 0,
                    Projection::Expressions { items, .. } => items
                        .iter()
                        .filter(|item| matches!(item, ProjectionItem::Compute { .. }))
                        .count(),
                };
                let mut estimate = match (input.as_ref(), self.children.as_slice()) {
                    (Node { kind: OperatorKind::OneRow, .. }, []) => Estimate {
                        startup: 0.0,
                        total: 0.0,
                        rows: 1,
                        width: output_width(output?)?,
                    },
                    (_, [edge]) => {
                        let mut child = prior.get(edge.child.0)?.estimate?;
                        if let Some(columns) = output {
                            child.width = output_width(columns)?;
                        } else {
                            // A unary parent immediately follows its child in
                            // postorder. Accept only this projection's layout.
                            let (source, layout) = match consumer? {
                                Node { kind: OperatorKind::Sort {
                                    input,
                                    input_layout,
                                    ..
                                }, .. }
                                | Node { kind: OperatorKind::WindowAggregates {
                                    input,
                                    input_layout,
                                    ..
                                }, .. }
                                | Node { kind: OperatorKind::WindowRows {
                                    input,
                                    input_layout,
                                    ..
                                }, .. } => (input, input_layout),
                                _ => return None,
                            };
                            if !std::ptr::eq(source.as_ref(), node) {
                                return None;
                            }
                            child.project(node, layout)?;
                        }
                        child
                    }
                    _ => return None,
                };
                estimate.total +=
                    estimate.rows as f64 * (CPU_TUPLE_COST + computed as f64 * CPU_OPERATOR_COST);
                Some(estimate)
            }
            _ => {
                let [edge] = self.children.as_slice() else {
                    return None;
                };
                let child = prior.get_mut(edge.child.0)?.estimate.as_mut()?;
                let mut estimate = match (&self.op, node) {
                    (
                        Operator::Sort { presorted: 0, .. },
                        Node { kind: OperatorKind::Sort {
                            input,
                            input_layout,
                            ..
                        }, .. },
                    ) => {
                        child.project(input, input_layout)?;
                        // Codegen's full sort charges two operations per
                        // comparison and one per retrieved tuple.
                        let rows = (child.rows as f64).max(2.0);
                        let startup = child.total + 2.0 * CPU_OPERATOR_COST * rows * rows.log2();
                        Some(Estimate {
                            startup,
                            total: startup + CPU_OPERATOR_COST * rows,
                            ..*child
                        })
                    }
                    (
                        Operator::Window { run, .. },
                        Node { kind: OperatorKind::WindowAggregates {
                            input,
                            input_layout,
                            partition,
                            peers,
                            outputs,
                            ..
                        }, .. },
                    ) if run.is_empty() => {
                        child.project(input, input_layout)?;
                        child.window(
                            input_layout,
                            partition.len() + peers.len(),
                            outputs.iter().copied(),
                        )
                    }
                    (
                        Operator::Window { run, .. },
                        Node { kind: OperatorKind::WindowRows {
                            input,
                            input_layout,
                            partition,
                            peers,
                            outputs,
                            frame,
                            ..
                        }, .. },
                    ) if run.is_empty() => {
                        child.project(input, input_layout)?;
                        let framed = frame.iter().flat_map(|f| f.outputs.iter().copied());
                        child.window(
                            input_layout,
                            partition.len() + peers.len(),
                            outputs.iter().map(|(slot, _)| *slot).chain(framed),
                        )
                    }
                    _ => None,
                }?;
                if let Some(output) = output {
                    estimate.width = output_width(output)?;
                }
                Some(estimate)
            }
        }
    }
}

impl Description<'_> {
    pub(in crate::session) fn estimate(&mut self, access: &Access<'_>, plan: &ReadPlan) {
        let count = self.steps.len();
        for (index, evidence) in self.evidence.iter().enumerate() {
            let (prior, rest) = self.steps.split_at_mut(index);
            let step = &mut rest[0];
            let output = (index + 1 == count).then_some(plan.columns());
            let consumer = self
                .evidence
                .get(index + 1)
                .and_then(|next| match next.source {
                    Source::Node(node) => Some(node),
                    _ => None,
                });
            step.estimate = step.estimate(access, evidence, prior, output, consumer);
        }
        // Preserve full precision while accumulating ancestor costs.
        // TEXT and JSON expose the same two decimal places.
        for estimate in self
            .steps
            .iter_mut()
            .filter_map(|step| step.estimate.as_mut())
        {
            estimate.startup = (estimate.startup * 100.0).round() / 100.0;
            estimate.total = (estimate.total * 100.0).round() / 100.0;
        }
    }
}
