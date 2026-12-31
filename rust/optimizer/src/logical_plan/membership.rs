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

//! Preserve the evaluation order of IN lists containing subqueries.

use super::*;
use std::collections::BTreeMap;

// Subquery indices refer to the owning block. Keep its original entries
// intact and reserve a new slot for each additional use of the left side.
pub(super) struct Lists<'a, 'sql> {
    children: &'a [Query<'sql>],
    pub(super) copies: Vec<usize>,
}

impl<'a, 'sql> Lists<'a, 'sql> {
    pub(super) fn new(children: &'a [Query<'sql>]) -> Self {
        Self { children, copies: Vec::new() }
    }

    fn original(&self, index: usize) -> Option<usize> {
        if index < self.children.len() {
            Some(index)
        } else {
            self.copies.get(index - self.children.len()).copied()
        }
    }

    fn independent(&self, expr: &Expr) -> bool {
        match expr {
            Expr::Column(_) => false,
            Expr::Subquery { index, .. } => self.original(*index)
                .is_some_and(|slot| independent_probe(&self.children[slot], 0)),
            _ => !expr.any_child(|arg| !self.independent(arg)),
        }
    }

    fn reindex(&mut self, expr: &mut Expr, slots: &mut BTreeMap<usize, usize>) -> Result<(), Unsupported> {
        if let Expr::Subquery { index, .. } = expr {
            let original = self.original(*index).ok_or(Unsupported)?;
            *index = *slots.entry(*index).or_insert_with(|| {
                let next = self.children.len() + self.copies.len();
                self.copies.push(original);
                next
            });
            Ok(())
        } else {
            expr.try_for_each_child_mut(|arg| self.reindex(arg, slots))
        }
    }

    pub(super) fn expression(&mut self, expr: &mut Expr) -> Result<(), Unsupported> {
        if let Expr::Predicate(predicate) = expr {
            self.predicate(predicate)
        } else {
            expr.try_for_each_child_mut(|arg| self.expression(arg))
        }
    }

    // Independent comparisons can reject all rows before a correlated
    // probe is evaluated. For simple correlated SELECT expressions,
    // try the cheaper targets first, preserving order for equal costs.
    fn filter_cost(&self, expr: &Expr) -> (bool, usize) {
        fn calls(expr: &Expr) -> usize {
            let mut count = usize::from(matches!(expr, Expr::Call { .. }));
            expr.for_each_child(|child| count += calls(child));
            count
        }
        if self.independent(expr) && !expr.is_volatile() {
            return (false, 0);
        }
        let Expr::Predicate(p) = expr else { return (true, 0) };
        let Predicate::Compare { right: Expr::Subquery { index, .. }, .. } = p.as_ref()
            else { return (true, 0) };
        let cost = self.original(*index)
            .and_then(|i| self.children.get(i))
            .filter(|q| q.relations.is_empty() && q.set.is_none())
            .map(|q| q.projection.iter().map(|t| calls(&t.expression)).sum())
            .unwrap_or_default();
        (true, cost)
    }

    // A top-level WHERE or HAVING conjunct rejects NULL immediately.
    // A projected AND must retain unknown until a later false can decide it.
    pub(super) fn conditions(&mut self, terms: &mut Vec<Predicate>) -> Result<(), Unsupported> {
        if !terms.iter().any(|p| matches!(p, Predicate::Membership { negated: true, .. })) {
            return terms.iter_mut().try_for_each(|p| self.predicate(p));
        }
        let mut expanded = Vec::with_capacity(terms.len());
        for mut term in terms.drain(..) {
            let negated_list = matches!(term, Predicate::Membership { negated: true, .. });
            self.predicate(&mut term)?;
            match term {
                Predicate::Logical { operator: query::LogicalOperator::And, mut operands } if negated_list => {
                    operands.sort_by_cached_key(|expr| self.filter_cost(expr));
                    for operand in operands {
                        let Expr::Predicate(predicate) = operand else { return Err(Unsupported) };
                        expanded.push(*predicate);
                    }
                }
                other => expanded.push(other),
            }
        }
        *terms = expanded;
        Ok(())
    }

    pub(super) fn predicate(&mut self, predicate: &mut Predicate) -> Result<(), Unsupported> {
        predicate.try_for_each_child_mut(|expr| self.expression(expr))?;
        let Predicate::Membership { subject, values, operator, comparison_type, negated } = predicate else {
            return Ok(());
        };
        let subject_probes = subject.contains_subquery();
        if values.len() < 2 || (!subject_probes && !values.iter().any(Expr::contains_subquery))
            || matches!(operator, query::ComparisonOperator::Native(_))
        {
            return Ok(());
        }
        // PostgreSQL forms a single array test from two or more independent
        // members. Otherwise retain the whole list in its original order.
        let count = values.iter().filter(|expr| self.independent(expr)).count();
        let array = count > 1 && values.iter().filter_map(Expr::try_return_type)
            .find(|ty| !ty.is_null()).is_some_and(|ty| ty.base_type().oid().array_type().is_some());
        if array && count == values.len() {
            return Ok(());
        }
        let comparisons = if array { values.len() - count + 1 } else { values.len() };
        Budget(MAX_NODES / comparisons).expression(subject)?;
        let mut operands = Vec::with_capacity(comparisons);
        if array {
            let group = values.extract_if(.., |value| self.independent(value)).collect();
            operands.push(Expr::Predicate(Box::new(Predicate::membership(
                subject.clone(), group, *comparison_type, *operator, *negated,
            ))));
        }
        for right in values.drain(..) {
            let mut left = subject.clone();
            if subject_probes && !operands.is_empty() {
                self.reindex(&mut left, &mut BTreeMap::new())?;
            }
            operands.push(Expr::Predicate(Box::new(Predicate::Compare {
                operator: *operator, comparison_type: *comparison_type, left, right,
            })));
        }
        let operator = if *negated { query::LogicalOperator::And } else { query::LogicalOperator::Or };
        *predicate = Predicate::Logical { operator, operands };
        Ok(())
    }
}

// A nested IN can multiply the left expression and its entire subplan.
// Plan each child once, then charge the actual expanded plans before
// duplicating them. Use the scalar evaluator's limit for copied nodes.
const MAX_NODES: usize = 65_536;

pub(super) fn copy_probes(probes: &mut Vec<ScalarProbe<'_>>, copies: Vec<usize>) -> Result<(), Unsupported> {
    let mut budget = Budget(MAX_NODES);
    for index in copies {
        let probe = probes.get_mut(index).ok_or(Unsupported)?;
        budget.probe(probe)?;
        let copy = probe.clone();
        probes.push(copy);
    }
    Ok(())
}

struct Budget(usize);

impl Budget {
    fn charge(&mut self, nodes: usize) -> Result<(), Unsupported> {
        self.0 = self.0.checked_sub(nodes).ok_or(Unsupported)?;
        Ok(())
    }

    fn expression(&mut self, expr: &Expr) -> Result<(), Unsupported> {
        let bytes = match expr {
            Expr::Literal(value) => value.bytes.len(),
            _ => 0,
        };
        self.charge(1 + bytes / size_of::<Expr>())?;
        expr.try_for_each_child(|child| self.expression(child))
    }

    fn predicates(&mut self, predicates: &[Predicate]) -> Result<(), Unsupported> {
        predicates.iter().try_for_each(|p| p.try_for_each_child(|e| self.expression(e)))
    }

    fn keys(&mut self, keys: &[query::SortKey]) -> Result<(), Unsupported> {
        keys.iter().try_for_each(|k| self.expression(&k.expression))
    }

    fn projection(&mut self, columns: &[query::TargetEntry<'_>]) -> Result<(), Unsupported> {
        columns.iter().try_for_each(|c| self.expression(&c.expression))
    }

    fn test(&mut self, test: &SubqueryTest) -> Result<(), Unsupported> {
        if let SubqueryTest::Quantified { left, right, .. } = test {
            self.expression(left)?;
            self.expression(right)?;
        }
        Ok(())
    }

    fn probe(&mut self, probe: &mut ScalarProbe<'_>) -> Result<(), Unsupported> {
        match probe {
            ScalarProbe::Rows(row) => {
                self.predicates(&row.predicates)?;
                self.expression(&row.target.expression)?;
                self.keys(&row.order)?;
                for (_, child) in &mut row.children { self.probe(child)?; }
                self.plan(&mut row.input)
            }
            ScalarProbe::Query { input, .. } => self.plan(input),
            ScalarProbe::RowTest { input, test, .. } => {
                self.test(test)?;
                self.plan(input)
            }
        }
    }

    // The extra slots need independent execution state (including volatile
    // targets), but copying a plan does not introduce a new SQL range.
    fn plan(&mut self, plan: &mut LogicalPlan<'_>) -> Result<(), Unsupported> {
        use LogicalPlan::*;
        self.charge(1)?;
        match plan {
            OneRow => {}
            Scan { table, .. } => {
                table.shared_binding = true;
            }
            Recursive { traversal, anchor, filter, projection, joined, .. } => {
                if let Some((_, table)) = joined {
                    table.shared_binding = true;
                }
                if let Some((spec, columns)) = traversal {
                    self.projection(columns)?;
                    if let Some((_, values)) = &spec.cycle {
                        for value in values { self.expression(value)?; }
                    }
                }
                self.predicates(filter)?;
                self.projection(projection)?;
                self.plan(&mut anchor.input)?;
            }
            FunctionScan { argument, probes, .. } => {
                self.expression(argument)?;
                for (_, child) in probes { self.probe(child)?; }
            }
            Sample { table, percent, seed, .. } => {
                table.shared_binding = true;
                self.expression(percent)?;
                if let Some(seed) = seed { self.expression(seed)?; }
            }
            Set { branches, .. } => {
                for (branch, _) in branches { self.plan(branch)?; }
            }
            Values { cells } => {
                for cell in cells { self.expression(cell)?; }
            }
            Inline { input, .. } | ScalarSubquery { input } | Distinct { input, .. }
            | Limit { input, .. } => self.plan(input)?,
            ScalarApply { outer, probes } => {
                self.plan(outer)?;
                for (_, child) in probes { self.probe(child)?; }
            }
            SubqueryFilter { outer, inner, predicates, test, .. } => {
                self.plan(outer)?;
                self.plan(inner)?;
                self.predicates(predicates)?;
                self.test(test)?;
            }
            Join { left, right, conditions, on_probes, .. } => {
                self.plan(left)?;
                self.plan(right)?;
                self.predicates(conditions)?;
                for (_, child) in on_probes { self.probe(child)?; }
            }
            Filter { input, predicates } => {
                self.plan(input)?;
                self.predicates(predicates)?;
            }
            Project { input, columns, .. } | Window { input, columns, .. } => {
                self.plan(input)?;
                self.projection(columns)?;
            }
            Aggregate { input, sets, having, keys, columns, .. } => {
                self.plan(input)?;
                for set in sets { self.charge(1 + set.len())?; }
                self.predicates(having)?;
                self.keys(keys)?;
                self.projection(columns)?;
            }
            Order { input, keys } => {
                self.plan(input)?;
                self.keys(keys)?;
            }
            Page { input, limit } => {
                self.plan(input)?;
                for bound in limit.count.iter().chain(&limit.offset) {
                    self.expression(&bound.expression)?;
                }
            }
        }
        Ok(())
    }
}
