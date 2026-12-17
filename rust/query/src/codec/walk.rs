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

//! Walk every scope before storing or returning a definition. Unsupported
//! statement-only features fail the operation instead of losing semantics.
use super::*;
use ::sql_types::postgres::routines::ProcedureKind;
use ::sql_types::Oid as TypeOid;

impl<C: Catalog> Context<'_, C> {
    pub(super) fn query(&mut self, q: &mut Query<'_>) -> Result<(), Error<C::Error>> {
        if q.lock.is_some()
            || q.output_target.is_some()
            || !q.hints.items.is_empty()
            || q.hints.enable_hidden_rowid
            || !q.hints.name.is_empty()
            || q.options.calc_found_rows
        {
            return Err(Error::Unsupported);
        }
        if !valid_sources(&q.sources) {
            return Err(Error::InvalidDefinition);
        }
        self.levels.push(Scope {
            slots: Vec::with_capacity(q.relations.len()),
            targets: q.projection.len(),
            subqueries: q.subqueries.len(),
            cte_widths: Vec::new(),
        });
        // A non-recursive CTE can see earlier definitions, never itself.
        for cte in &mut q.common_tables {
            self.query(&mut cte.query)?;
            let width = cte.query.projection.len();
            if cte.columns.len() != width {
                return Err(Error::InvalidDefinition);
            }
            self.levels.last_mut().unwrap().cte_widths.push(width);
        }
        for entry in &mut q.relations {
            let slot = match entry {
                RangeTableEntry::Table(table) => {
                    self.table(table)?;
                    Slot::Base(table.id)
                }
                RangeTableEntry::Derived { query, .. } => Slot::Output(query.projection.len()),
                RangeTableEntry::Values { column_types, .. } => Slot::Output(column_types.len()),
                RangeTableEntry::CommonTable { reference, .. } => {
                    let width = self
                        .levels
                        .iter()
                        .rev()
                        .filter(|scope| !scope.cte_widths.is_empty())
                        .nth(reference.levels)
                        .and_then(|scope| scope.cte_widths.get(reference.index))
                        .ok_or(Error::InvalidDefinition)?;
                    Slot::Output(*width)
                }
                _ => return Err(Error::Unsupported),
            };
            self.levels.last_mut().unwrap().slots.push(slot);
        }
        for t in &mut q.projection {
            if t.parameter_template.is_some() {
                return Err(Error::Unsupported);
            }
            self.expr(&mut t.expression)?;
        }
        for col in &mut q.named_window_columns {
            self.column(col, 0)?;
        }
        for pred in q.filter.iter_mut().chain(&mut q.having) {
            self.predicate(pred)?;
        }
        for (_, node) in &mut q.sources.nodes {
            match node {
                Source::Join {
                    conditions, keys, ..
                } => {
                    for pred in conditions {
                        self.predicate(pred)?;
                    }
                    for col in keys.iter_mut().filter_map(|k| k.coalesced.as_mut()) {
                        self.column(&mut col.left, 0)?;
                        self.column(&mut col.right, 0)?;
                    }
                }
                Source::Table(index) if index.0 >= q.relations.len() => {
                    return Err(Error::InvalidDefinition)
                }
                Source::Table(_) => {}
            }
        }
        for key in q
            .order
            .iter_mut()
            .chain(q.grouping.iter_mut().flat_map(|g| &mut g.keys))
        {
            self.expr(&mut key.expression)?;
        }
        if let Some(limit) = &mut q.limit {
            self.expr(&mut limit.count.expression)?;
            if let Some(offset) = &mut limit.offset {
                self.expr(&mut offset.expression)?;
            }
        }
        for entry in &mut q.relations {
            match entry {
                RangeTableEntry::Table(_) | RangeTableEntry::CommonTable { .. } => {}
                RangeTableEntry::Derived {
                    query,
                    snapshot: None,
                    hybrid_search: false,
                    ..
                } => self.query(query)?,
                RangeTableEntry::Values { cells, .. } => self.expressions(cells)?,
                _ => return Err(Error::Unsupported),
            }
        }
        for sub in &mut q.subqueries {
            self.query(sub)?;
        }
        if let Some(set) = &mut q.set {
            match &mut set.input {
                SetInput::Compound(branches) => {
                    for b in branches {
                        self.query(&mut b.query)?;
                    }
                }
                SetInput::Values { rows, .. } => self.expressions(rows)?,
                SetInput::Recursive(_) => return Err(Error::Unsupported),
            }
        }
        self.levels.pop();
        Ok(())
    }

    fn call(
        &self,
        procedure: ProcedureRef,
        arguments: &[Expr],
        result: Option<&SqlType>,
        kind: ProcedureKind,
    ) -> Result<(), Error<C::Error>> {
        let routine = self.catalog.resolve_procedure(procedure).map_err(Error::Catalog)?;
        if routine.kind != kind
            || result.map(|ty| ty.oid()) != Some(routine.result)
            || !routine.accepts_arity(arguments.len())
            || arguments.iter().enumerate().any(|(index, arg)| {
                let ty = routine.argument_type(index);
                ty != TypeOid::ANY && arg.sql_type().is_some_and(|input| input.oid() != ty)
            })
        {
            return Err(Error::InvalidDefinition);
        }
        Ok(())
    }

    fn comparison(
        &self,
        operator: ComparisonOperator,
        left: &Expr,
        right: &[Expr],
    ) -> Result<(), Error<C::Error>> {
        self.subject_comparison(operator.into(), left, right)
    }

    fn subject_comparison(
        &self,
        comparison: crate::SubjectComparison,
        left: &Expr,
        right: &[Expr],
    ) -> Result<(), Error<C::Error>> {
        let ComparisonOperator::Catalog(procedure) = comparison.operator else {
            return Err(Error::Unsupported);
        };
        let routine = self.catalog.resolve_procedure(procedure).map_err(Error::Catalog)?;
        if routine.operator.is_none()
            || routine.comparison.is_none()
        {
            return Err(Error::InvalidDefinition);
        }
        let &[lhs, rhs] = routine.args else { return Err(Error::InvalidDefinition) };
        let valid_subject = if let Some(cast) = comparison.cast {
            self.catalog.check_cast(cast).map_err(Error::Catalog)?;
            cast.context == ::sql_types::postgres::routines::Coercion::Implicit
                && left.sql_type().is_some_and(|input| input.oid() == cast.source)
                && cast.target == lhs
        } else {
            left.accepts_comparison_type(lhs)
        };
        if right.is_empty() || !valid_subject
            || !right.iter().all(|value| value.accepts_comparison_type(rhs))
        {
            return Err(Error::InvalidDefinition);
        }
        Ok(())
    }

    fn predicate(&mut self, p: &mut Predicate) -> Result<(), Error<C::Error>> {
        match p {
            Predicate::Compare { operator, left, right, .. } => {
                self.comparison(*operator, left, std::slice::from_ref(right))?;
            }
            Predicate::Between {
                subject,
                lower,
                upper,
                operators,
                ..
            } => {
                self.subject_comparison(operators[0], subject, std::slice::from_ref(lower))?;
                self.subject_comparison(operators[1], subject, std::slice::from_ref(upper))?;
            }
            Predicate::Membership {
                subject, values, operator, ..
            } => {
                self.comparison(*operator, subject, values)?;
            }
            Predicate::AutoIncrementNullTest { .. } => return Err(Error::Unsupported),
            Predicate::Truth(_) | Predicate::Not(_) | Predicate::NullTest { .. }
            | Predicate::Exists { .. } | Predicate::Logical { .. } | Predicate::Like(_) => {}
        }
        p.try_for_each_child_mut(|child| self.expr(child))
    }

    fn expressions(&mut self, values: &mut [Expr]) -> Result<(), Error<C::Error>> {
        values.iter_mut().try_for_each(|e| self.expr(e))
    }

    fn expr(&mut self, expr: &mut Expr) -> Result<(), Error<C::Error>> {
        match expr {
            Expr::Column(c) => return self.column(c, 0),
            Expr::OuterColumn { levels, value } if *levels > 0 => return self.column(value, *levels),
            Expr::Call {
                function,
                operands,
                return_type,
                ..
            } => {
                match *function {
                    Function::Procedure(procedure) => {
                        self.call(procedure, operands, Some(return_type), ProcedureKind::Function)?;
                    }
                    Function::CatalogCast(cast) => {
                        if operands.len() != 1
                            || operands[0].sql_type().map(|ty| ty.oid()) != Some(cast.source)
                            || return_type.oid() != cast.target
                        {
                            return Err(Error::InvalidDefinition);
                        }
                        self.catalog.check_cast(cast).map_err(Error::Catalog)?;
                    }
                    Function::Cast if operands.len() != 1 => {
                        return Err(Error::InvalidDefinition)
                    }
                    Function::NullIf(operator) => {
                        let [left, right] = operands.as_ref() else {
                            return Err(Error::InvalidDefinition);
                        };
                        self.comparison(operator, left, std::slice::from_ref(right))?;
                        if left.sql_type().as_ref() != Some(return_type) {
                            return Err(Error::InvalidDefinition);
                        }
                    }
                    Function::Cast => {}
                }
            }
            Expr::Predicate(p) => return self.predicate(p),
            Expr::Aggregate(a) => {
                self.call(a.function, &a.arguments, a.return_type.as_ref(), ProcedureKind::Aggregate)?;
            }
            Expr::Window(w) => {
                self.call(w.function, &w.arguments, w.return_type.as_ref(), ProcedureKind::Window)?;
            }
            Expr::Case(case) => {
                if case.arms.is_empty() {
                    return Err(Error::InvalidDefinition);
                }
                if let Some(operand) = &case.operand {
                    if case.comparisons.len() != case.arms.len() {
                        return Err(Error::InvalidDefinition);
                    }
                    for (operator, [condition, _]) in case.comparisons.iter().zip(&case.arms) {
                        self.subject_comparison(*operator, operand, std::slice::from_ref(condition))?;
                    }
                } else if !case.comparisons.is_empty() {
                    return Err(Error::InvalidDefinition);
                }
            }
            Expr::Row(_) | Expr::Coalesce { .. }
            | Expr::Collate { .. } | Expr::Quantified { .. } | Expr::ConvertCharset { .. } => {}
            Expr::Null
            | Expr::Boolean(_)
            | Expr::Literal(_)
            | Expr::SignedInteger { .. }
            | Expr::UnsignedInteger { .. } => {}
            Expr::OutputRef { index, .. } if index.0 < self.scope(0)?.targets => {}
            Expr::OuterOutput { index, levels, .. }
                if *levels > 0 && index.0 < self.scope(*levels)?.targets => {}
            Expr::Subquery { index, .. } if *index < self.scope(0)?.subqueries => {}
            Expr::OutputRef { .. }
            | Expr::OuterOutput { .. }
            | Expr::Subquery { .. }
            | Expr::OuterColumn { .. } => return Err(Error::InvalidDefinition),
            _ => return Err(Error::Unsupported),
        }
        expr.try_for_each_child_mut(|child| self.expr(child))
    }
}

/// The FROM tree is stored as a flat list. Consume each node exactly once
/// to catch duplicate IDs, cycles, dangling children and unreachable nodes.
fn valid_sources(sources: &Sources<Predicate>) -> bool {
    let mut nodes: BTreeMap<_, _> = sources
        .nodes
        .iter()
        .map(|(id, node)| (id.0, node))
        .collect();
    if nodes.len() != sources.nodes.len() {
        return false;
    }
    let mut todo = sources.roots.clone();
    while let Some(id) = todo.pop() {
        match nodes.remove(&id.0) {
            Some(Source::Join { left, right, .. }) => todo.extend([*left, *right]),
            Some(Source::Table(_)) => {}
            None => return false,
        }
    }
    nodes.is_empty()
}
