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

//! An input can use the rows offered by its caller, never the columns
//! requested by the candidate itself. Most operators borrow the same scope.

use super::super::probe::ProbeMethod;
use super::{expression, inherit};
use crate::logical_optimizer::InputBinding;
use crate::path::{OuterColumn, OuterFrame};
use crate::{LogicalOperator, ScalarProbe, Statistics, SubqueryTest, Unsupported};
use query::{CatalogColumnId, ColumnIdentity, OutputOrdinal, RelationIndex};
use std::rc::Rc;

#[derive(Clone, Copy, Default)]
pub(in crate::physical_planner) struct Context<'a, 'sql> {
    pub available: Option<&'a Rc<OuterFrame>>,
    // Previous FROM items become a parent row only on a lateral edge.
    prefix: Option<&'a Prefix<'a, 'sql>>,
    outputs: usize,
}

#[derive(Default)]
pub(in crate::physical_planner) struct Bindings {
    // Sibling probes share one frame. Nested probes can have different
    // parent rows at the same depth, so remember the frame per bound edge.
    parents: Vec<Rc<OuterFrame>>,
    next: usize,
    pub required: Vec<OuterColumn>,
}

// Borrow the left operands. Only a consumer that binds a parent row
// needs their columns, even in a deeply nested FROM clause.
pub(in crate::physical_planner) struct Prefix<'a, 'sql> {
    parent: Context<'a, 'sql>,
    left: &'a LogicalOperator<'sql>,
    ranges: usize,
}

impl<'a, 'sql> Context<'a, 'sql> {
    pub fn preceding_ranges(self) -> usize {
        self.prefix.map_or(0, |prefix| prefix.ranges)
    }

    pub fn append(self, left: &'a LogicalOperator<'sql>, ranges: usize) -> Prefix<'a, 'sql> {
        Prefix { parent: self, left, ranges }
    }

    pub fn after(self, prefix: &'a Prefix<'a, 'sql>) -> Self {
        Self {
            prefix: Some(prefix),
            ..self
        }
    }

    fn preceding<C: Statistics>(self, catalog: &C) -> Result<Row, C::Error> {
        let Some(prefix) = self.prefix else {
            return Ok(Row::default());
        };
        let mut row = prefix.parent.preceding(catalog)?;
        row.append(catalog, prefix.left)?;
        Ok(row)
    }

    pub fn block(self) -> Self {
        Self {
            available: self.available,
            ..Default::default()
        }
    }

    pub fn project(self, columns: usize) -> Self {
        Self {
            outputs: columns,
            ..self
        }
    }

    fn push(self, row: Row) -> Rc<OuterFrame> {
        Rc::new(OuterFrame {
            parent: self.available.cloned(),
            columns: row.columns,
            outputs: self.outputs,
        })
    }

    pub fn inputs<C: Statistics>(
        self,
        catalog: &C,
        node: &LogicalOperator<'_>,
    ) -> Result<Bindings, C::Error> {
        use LogicalOperator::*;
        let mut bindings = Bindings::default();
        let (probes, row) = match node {
            Join {
                left,
                right,
                on_probes,
                ..
            } if !on_probes.is_empty() => {
                let mut row = self.preceding(catalog)?;
                row.append(catalog, left)?;
                row.append(catalog, right)?;
                (on_probes, row)
            }
            Inline { lateral: true, .. } => {
                bindings.parents.push(self.push(self.preceding(catalog)?));
                return Ok(bindings);
            }
            FunctionScan { probes, .. } if !probes.is_empty() => (probes, self.preceding(catalog)?),
            ScalarApply { outer, probes, .. } if !probes.is_empty() => {
                (probes, Row::from_input(catalog, outer)?)
            }
            SubqueryFilter {
                predicates,
                test,
                outer,
                ..
            } => {
                let mut local = Vec::new();
                for predicate in predicates {
                    predicate.for_each_child(|expr| expression(&mut local, expr));
                }
                if let SubqueryTest::Quantified { right, .. } = test.as_ref() {
                    expression(&mut local, right);
                }
                if !local.is_empty() {
                    let frame = self.push(Row::from_input(catalog, outer)?);
                    check(&mut bindings.required, &frame, &local, 1)?;
                }
                return Ok(bindings);
            }
            _ => return Ok(bindings),
        };
        bindings.probes(catalog, probes, self.push(row), 1)?;
        Ok(bindings)
    }
}

impl Bindings {
    pub fn child<'a, 'sql>(
        &'a mut self,
        inherited: Context<'a, 'sql>,
        binding: InputBinding,
    ) -> Result<Context<'a, 'sql>, Unsupported> {
        Ok(match binding {
            InputBinding::Independent => Context::default(),
            InputBinding::Inherit => inherited,
            InputBinding::Parents(_) => {
                let frame = self.parents.get(self.next).ok_or(Unsupported)?;
                self.next += 1;
                Context {
                    available: Some(frame),
                    ..Default::default()
                }
            }
        })
    }

    fn probes<C: Statistics>(
        &mut self,
        catalog: &C,
        probes: &[(usize, ScalarProbe<'_>)],
        frame: Rc<OuterFrame>,
        depth: usize,
    ) -> Result<(), C::Error> {
        for (_, probe) in probes {
            let mut local = Vec::new();
            match probe {
                ScalarProbe::Rows(row) => {
                    self.parents.push(Rc::clone(&frame));
                    expression(&mut local, &row.target.expression);
                    for key in &row.order {
                        expression(&mut local, &key.expression);
                    }
                    for term in &row.predicates {
                        term.for_each_child(|expr| expression(&mut local, expr));
                    }
                    match row.strategy.as_ref().map(|plan| &plan.method) {
                        Some(
                            ProbeMethod::Lookup { key, .. }
                            | ProbeMethod::Array {
                                outer: Some(key), ..
                            },
                        ) => expression(&mut local, key),
                        _ => {}
                    }
                    if !row.children.is_empty() {
                        let nested = Rc::new(OuterFrame {
                            parent: Some(Rc::clone(&frame)),
                            columns: Row::from_input(catalog, &row.input)?.columns,
                            outputs: 0,
                        });
                        self.probes(catalog, &row.children, nested, depth + 1)?;
                    }
                }
                ScalarProbe::RowTest {
                    test, correlated, ..
                } => {
                    if *correlated {
                        self.parents.push(Rc::clone(&frame));
                    }
                    if let SubqueryTest::Quantified { left, right, .. } = test.as_ref() {
                        expression(&mut local, left);
                        for column in &mut local {
                            column.levels += 1;
                        }
                        expression(&mut local, right);
                    }
                }
                ScalarProbe::Query { independent, .. } => {
                    if !independent {
                        self.parents.push(Rc::clone(&frame));
                    }
                }
            }
            check(&mut self.required, &frame, &local, depth)?;
        }
        Ok(())
    }
}

// Tests, targets and ordering owned by a probe are evaluated outside
// its relational input. Check them before removing the local levels.
fn check(
    required: &mut Vec<OuterColumn>,
    available: &OuterFrame,
    local: &[OuterColumn],
    depth: usize,
) -> Result<(), Unsupported> {
    if !local.iter().all(|column| available.contains(column)) {
        return Err(Unsupported);
    }
    inherit(required, local, depth);
    Ok(())
}

// Even a zero-column FROM item occupies a relation index.
#[derive(Default)]
struct Row {
    relations: usize,
    columns: Vec<OuterColumn>,
}

impl Row {
    fn from_input<C: Statistics>(
        catalog: &C,
        input: &LogicalOperator<'_>,
    ) -> Result<Self, C::Error> {
        let mut row = Self::default();
        row.append(catalog, input)?;
        Ok(row)
    }

    fn append<C: Statistics>(
        &mut self,
        catalog: &C,
        node: &LogicalOperator<'_>,
    ) -> Result<(), C::Error> {
        use LogicalOperator::*;
        let (width, view, presence) = match node {
            Filter { input, .. }
            | ScalarApply { outer: input, .. }
            | SubqueryFilter { outer: input, .. } => return self.append(catalog, input),
            Join {
                left, right, kind, ..
            } => {
                self.append(catalog, left)?;
                if *kind != query::JoinKind::Anti {
                    self.append(catalog, right)?;
                }
                return Ok(());
            }
            Scan { table, .. } | Sample { table, .. } => {
                let relation = match node {
                    Scan { relation, .. } => *relation,
                    _ => RelationIndex(self.relations),
                };
                self.columns
                    .extend(catalog.scan_metadata(table)?.column_ids.iter().map(|id| {
                        OuterColumn {
                            levels: 1,
                            relation: Some(relation),
                            column: ColumnIdentity::Catalog(CatalogColumnId(*id)),
                        }
                    }));
                self.relations += 1;
                return Ok(());
            }
            Inline {
                input,
                view,
                row_presence,
                ..
            } => (
                input.output().ok_or(Unsupported)?.len(),
                view.is_some(),
                *row_presence,
            ),
            FunctionScan { columns, .. } => (columns.len(), false, false),
            // Bare VALUES stores a flat list of cells. Its projection owns
            // the output ordinals, and only an Inline exposes a FROM item.
            Values { .. } | OneRow => return Ok(()),
            _ => (node.output().ok_or(Unsupported)?.len(), false, false),
        };
        // View references were bound as catalog columns before expansion.
        // The optional presence marker is introduced later as an output.
        let relation = Some(RelationIndex(self.relations));
        for index in 0..width + usize::from(presence) {
            let column = if view && index < width {
                ColumnIdentity::Catalog(CatalogColumnId(index as u64 + 1))
            } else {
                ColumnIdentity::Output(OutputOrdinal(index))
            };
            self.columns.push(OuterColumn {
                levels: 1,
                relation,
                column,
            });
        }
        self.relations += 1;
        Ok(())
    }
}
