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

//! Transaction needs and procedure calls in an expanded query tree.
use crate::{ColumnRef, Expr, Function, Query, RangeTableEntry, SetInput, Source};
use sql_types::postgres::routines::Implementation;
use sql_types::Oid;
use std::collections::BTreeSet;

impl Expr {
    pub fn regclass_constants(&self) -> BTreeSet<Oid> {
        let mut ids = BTreeSet::new();
        self.collect_regclass_constants(&mut ids);
        ids
    }

    fn collect_regclass_constants(&self, ids: &mut BTreeSet<Oid>) -> bool {
        if let Expr::Call {
            function: Function::RegclassLiteral,
            operands,
            ..
        } = self
        {
            if let [Expr::SignedInteger { value, .. }] = operands.as_ref() {
                ids.extend(Oid::try_from(*value));
            }
        }
        self.any_child(|child| child.collect_regclass_constants(ids))
    }

    /// A procedure mentioned as a regproc constant is a dependency, not a
    /// call. Only invoked procedures need EXECUTE from the statement's role.
    pub fn called_function(&self) -> Option<Oid> {
        let (function, operands, return_type) = match self {
            Self::Predicate(p) => return match p.as_ref() {
                crate::Predicate::Compare {
                    operator: crate::ComparisonOperator::NamedComparison { procedure, .. }, ..
                } => Some(*procedure),
                crate::Predicate::Membership {
                    operator: crate::ComparisonOperator::UserComparison(oid)
                        | crate::ComparisonOperator::HashedMembership { comparison: oid, .. }, ..
                } => Some(*oid),
                _ => None,
            },
            // A declared ordered-set aggregate can reuse a built-in
            // execution kernel. Check EXECUTE on the SQL-visible owner.
            Self::Aggregate(aggregate) => return aggregate.ordered_alias.or_else(|| aggregate.function.map(|f| f.oid)),
            Self::Window(window) => return Some(window.alias.unwrap_or(window.function.oid)),
            Self::Call { function, operands, return_type, .. } => (function, operands, return_type),
            _ => return None,
        };
        match *function {
            Function::Procedure(p) | Function::ArrayComparison { procedure: p, .. } => Some(p.oid),
            Function::Sql { oid, .. } => Some(oid),
            Function::CatalogCast { cast, .. } => (cast.function != Oid::INVALID).then_some(cast.function),
            Function::NullIf(crate::ComparisonOperator::Catalog(p)) => Some(p.oid),
            Function::NullIf(crate::ComparisonOperator::UserComparison(oid)) => Some(oid),
            Function::Cast | Function::AssignmentCast => {
                let from = operands.first()?.try_return_type()?.base_type().builtin()?;
                let to = return_type.base_type().builtin()?;
                sql_types::postgres::routines::builtin_cast_function(from, to)
            }
            _ => None,
        }
    }

    pub fn called_functions(&self) -> BTreeSet<Oid> {
        let mut calls = BTreeSet::new();
        self.collect_functions(&mut calls);
        calls
    }

    fn collect_functions(&self, calls: &mut BTreeSet<Oid>) {
        if let Some(oid) = self.called_function() {
            calls.insert(oid);
        }
        if let Self::Call { sql: Some(def), .. } = self {
            if let crate::FunctionBody::Expression(body) = &def.body {
                body.collect_functions(calls);
            }
        }
        if let Self::Predicate(p) = self {
            if let crate::Predicate::Membership {
                operator: crate::ComparisonOperator::HashedMembership { equality, hash, .. }, ..
            } = p.as_ref() {
                calls.extend([*equality, *hash]);
            }
        }
        calls.extend(self.case_functions());
        self.any_child(|expr| {
            expr.collect_functions(calls);
            false
        });
    }

    fn any_column(&self, visit: &mut impl FnMut(&ColumnRef, usize) -> bool) -> bool {
        let used = match self {
            Self::Column(col) => visit(col, 0),
            Self::OuterColumn { value, levels } => visit(value, *levels),
            Self::MatchAgainst { columns, .. } => columns.iter().any(|col| visit(col, 0)),
            Self::ElasticMatch { columns, .. } => columns.iter().any(|(col, _)| visit(col, 0)),
            _ => false,
        };
        used || self.any_child(|expr| expr.any_column(visit))
    }

    pub fn references_local_input(&self) -> bool {
        self.any_column(&mut |_, levels| levels == 0)
    }

    pub fn references_input(&self) -> bool {
        self.any_column(&mut |_, _| true)
    }

    /// Write expressions read the old values in a single target relation.
    pub fn read_columns(&self, ids: &mut BTreeSet<u64>) {
        self.any_column(&mut |col, _| {
            if let ColumnRef::Column(var) = col {
                if let Some(id) = var.catalog_id() {
                    ids.insert(id.0);
                }
            }
            false
        });
    }

    fn case_functions(&self) -> impl Iterator<Item = Oid> + '_ {
        let comparisons = match self {
            Self::Case(case) => case.comparisons.as_slice(),
            _ => &[],
        };
        comparisons.iter().filter_map(|c| match c.operator {
            crate::ComparisonOperator::UserComparison(oid) => Some(oid),
            _ => None,
        })
    }

    /// A procedural call requires a session language handler even in a scalar argument.
    pub fn calls_procedural_function(&self) -> bool {
        if let Self::Call { sql: Some(def), .. } = self {
            if def.uses_block() || matches!(&def.body, crate::FunctionBody::Expression(body)
                if body.calls_procedural_function()) {
                return true;
            }
        }
        self.any_child(Self::calls_procedural_function)
    }

    fn requires_transaction(&self) -> bool {
        use sql_types::postgres::routines::SessionFunction::*;
        // User aggregate callbacks are resolved after this traversal. A
        // transition or finalizer may run a SQL body even over pure VALUES.
        let aggregate = match self {
            Self::Window(w) => Some(w.function.oid),
            Self::Aggregate(a) => a.function.map(|p| p.oid),
            _ => None,
        };
        if aggregate.is_some_and(|oid| sql_types::postgres::builtins::procedure::signature(oid).is_none()) {
            return true;
        }
        // Inlining a scalar SQL body can introduce session operations
        // such as nextval even when all call arguments are constants.
        if let Self::Call { sql: Some(def), .. } = self {
            match &def.body {
                crate::FunctionBody::Expression(body) if !def.uses_block() && !body.requires_transaction() => {}
                _ => return true,
            }
        }
        matches!(self, Self::Call { function, .. }
            if matches!(function.implementation(), Some(Implementation::NextValue |
                Implementation::Session(LoOpen | LoClose | LoRead | LoWrite | LoTruncate | LoGet | LoPut | LoImport | LoExport |
                    LoCreate | LoUnlink | DomainInput(..) | RecordInput(_) | CurrentSchema | MyTempSchema | CurrentXactId(_) | ExportSnapshot | CurrentValue | SetValue | SequenceData | SequenceLastValue |
                    LastValue | AdvisoryLock(_) | TryAdvisoryLock(_) | AdvisoryXactLock(_) |
                    TryAdvisoryXactLock(_)))))
            || self.case_functions().next().is_some()
            || matches!(self, Self::Predicate(p) if matches!(p.as_ref(), crate::Predicate::Compare {
                operator: crate::ComparisonOperator::NamedComparison { .. }, ..
            }))
            || matches!(self, Self::Predicate(p) if matches!(p.as_ref(), crate::Predicate::Membership {
                operator: crate::ComparisonOperator::UserComparison(_) | crate::ComparisonOperator::HashedMembership { .. }, ..
            }))
            || matches!(self, Self::Call { function: Function::NullIf(crate::ComparisonOperator::UserComparison(_)), .. })
            || self.any_child(Self::requires_transaction)
    }
}

struct AccessScope<'q, 'sql> {
    query: &'q Query<'sql>,
    used: Vec<bool>,
    // Allocate output flags only for join aliases referenced in this scope.
    join_outputs: Vec<Vec<bool>>,
}

impl<'sql> Query<'sql> {
    /// A view can introduce row marks absent from the caller's SQL.
    pub fn locks_rows(&self) -> bool {
        self.lock.is_some() || self.any_child(&mut |q, _| q.locks_rows())
    }

    pub fn requires_transaction(&self) -> bool {
        self.any_root(&mut Expr::requires_transaction)
    }

    pub fn contains_volatile_calls(&self) -> bool {
        self.any_root(&mut Expr::is_volatile)
    }

    pub fn called_functions(&self) -> BTreeSet<Oid> {
        let mut calls = BTreeSet::new();
        self.any_root(&mut |expr| {
            expr.collect_functions(&mut calls);
            false
        });
        calls
    }

    /// Bound regclass constants can introduce dependencies even without FROM.
    pub fn regclass_constants(&self) -> BTreeSet<Oid> {
        let mut ids = BTreeSet::new();
        self.any_root(&mut |expr| expr.collect_regclass_constants(&mut ids));
        ids
    }

    /// Collect named sources in this rule. Nested views have their own
    /// authorization context, so their rules are visited separately.
    pub fn relation_sources(&self, out: &mut Vec<(Oid, bool)>) {
        out.extend(self.relations.iter().filter_map(RangeTableEntry::named_table)
            .map(|table| (table.id, table.only)));
        self.any_child(&mut |query, view| {
            if view.is_none() {
                query.relation_sources(out);
            }
            false
        });
    }

    /// Visit bound column references before the optimizer can fold or
    /// eliminate them. Each stored view starts its own authorization scope.
    pub fn visit_selected_columns(
        &self,
        mut visit: impl FnMut(Option<Oid>, Oid, Option<u64>) -> bool,
    ) -> bool {
        self.visit_scope(None, &mut Vec::new(), false, None, &mut visit)
    }

    /// Visit references to one range, including outer variables bound to it
    /// in subqueries. A self-join has distinct ranges for the same OID.
    pub fn visit_range_columns(&self, range: crate::RelationIndex, mut visit: impl FnMut(&crate::Var)) {
        fn walk(query: &Query<'_>, range: crate::RelationIndex, depth: usize, visit: &mut impl FnMut(&crate::Var)) {
            query.any_local(&mut |expr| expr.any_column(&mut |column, levels| {
                if let ColumnRef::Column(var) = column {
                    if levels == depth && var.relation == range { visit(var); }
                }
                false
            }));
            query.any_child(&mut |child, view| {
                if view.is_none() { walk(child, range, depth + 1, visit); }
                false
            });
        }
        walk(self, range, 0, &mut visit);
    }

    /// The first range entry is the captured target image. It requires
    /// SELECT on referenced columns only. Even a self-reference inside
    /// a subquery is a separate scan with ordinary permission checks.
    pub fn visit_returning_columns(
        &self,
        mut visit: impl FnMut(Option<Oid>, Oid, Option<u64>) -> bool,
    ) -> bool {
        self.visit_scope(None, &mut Vec::new(), true, None, &mut visit)
    }

    fn visit_scope<'q>(
        &'q self,
        via: Option<Oid>,
        levels: &mut Vec<AccessScope<'q, 'sql>>,
        returning: bool,
        outputs: Option<Vec<bool>>,
        visit: &mut impl FnMut(Option<Oid>, Oid, Option<u64>) -> bool,
    ) -> bool {
        // References in correlated subqueries can mark an outer alias.
        // An OID alone cannot distinguish the two inputs of a self join.
        let mut used = vec![false; self.relations.len()];
        if returning && !used.is_empty() {
            used[0] = true;
        }
        levels.push(AccessScope { query: self, used, join_outputs: Vec::new() });
        let mut column = |col: &ColumnRef, depth: usize| {
            let ColumnRef::Column(var) = col else {
                return false;
            };
            let Some(scope) = levels.iter_mut().rev().nth(depth) else {
                return true;
            };
            let Some(entry) = scope.query.relations.get(var.relation.0) else {
                return true;
            };
            match entry {
                RangeTableEntry::Table(table) | RangeTableEntry::View { table, .. } => {
                    scope.used[var.relation.0] = true;
                    var.catalog_id().is_none_or(|id| visit(via, table.id, Some(id.0)))
                }
                RangeTableEntry::Derived { joined: true, query, .. } => {
                    let crate::ColumnIdentity::Output(slot) = var.identity else { return true };
                    if slot.0 >= query.projection.len() { return true; }
                    scope.join_outputs.resize_with(scope.query.relations.len(), Vec::new);
                    let selected = &mut scope.join_outputs[var.relation.0];
                    selected.resize(query.projection.len(), false);
                    selected[slot.0] = true;
                    false
                }
                _ => false,
            }
        };
        let stop = self.named_window_columns.iter().any(|c| column(c, 0))
            || self.sources.nodes.iter().any(|(_, node)| {
                matches!(node, Source::Join { keys, .. } if keys.iter()
                    .filter_map(|k| k.coalesced.as_ref())
                    .any(|k| column(&k.left, 0) || column(&k.right, 0)))
            })
            || self.projection.iter().enumerate().any(|(slot, item)| {
                outputs.as_ref().is_none_or(|selected| selected.get(slot) == Some(&true))
                    && item.expression.any_column(&mut column)
            })
            || self.any_non_projection(&mut |e| e.any_column(&mut column))
            || self.any_non_range_child(&mut |child, _| child.visit_scope(via, levels, false, None, visit))
            // A join alias is represented by an implicit SELECT *. Its output
            // list describes the visible row, not a request to read every field.
            // Visit LATERAL consumers first so they can mark earlier ranges.
            || self.relations.iter().enumerate().rev().any(|(index, entry)| match entry {
                RangeTableEntry::Derived { query, joined, .. } => {
                    // None visits every column. An unreferenced join visits none.
                    let selected = joined.then(|| levels.last_mut().expect("current query scope")
                        .join_outputs.get_mut(index).map(std::mem::take).unwrap_or_default());
                    query.visit_scope(via, levels, false, selected, visit)
                }
                RangeTableEntry::View { query, table } =>
                    query.visit_scope(Some(table.id), &mut Vec::new(), false, None, visit),
                _ => false,
            });
        let used = levels.pop().expect("current query scope").used;
        stop || self.relations.iter().zip(used).any(|(entry, referenced)| {
            !referenced && match entry {
                RangeTableEntry::Table(t) | RangeTableEntry::View { table: t, .. } =>
                    visit(via, t.id, None),
                _ => false,
            }
        })
    }

    /// Check the semantic contract across all scopes, including stored
    /// views, before and after a rewrite. The codec checks nodes in place.
    pub fn has_valid_conditions(&self) -> bool {
        fn invalid(expr: &Expr) -> bool {
            !expr.valid_condition_inputs() || expr.any_child(invalid)
        }
        self.filter.iter().chain(&self.having).all(crate::Predicate::valid_condition_inputs)
            && self.sources.nodes.iter().all(|(_, source)| match source {
                Source::Join { conditions, .. } => conditions.iter().all(crate::Predicate::valid_condition_inputs),
                _ => true,
            })
            && !self.any_local(&mut invalid)
            && !self.any_child(&mut |query, _| !query.has_valid_conditions())
    }

    pub fn visit_expressions(&self, visit: &mut dyn FnMut(&Expr)) {
        self.any_root(&mut |expr| {
            visit(expr);
            false
        });
    }

    fn any_root(&self, test: &mut impl FnMut(&Expr) -> bool) -> bool {
        self.any_local(test) || self.any_child(&mut |q, _| q.any_root(test))
    }

    pub(crate) fn any_local(&self, test: &mut impl FnMut(&Expr) -> bool) -> bool {
        self.projection
            .iter()
            .any(|col| test(&col.expression))
            || self.any_non_projection(test)
    }

    fn any_non_projection(&self, test: &mut impl FnMut(&Expr) -> bool) -> bool {
        self.filter.iter().chain(&self.having).any(|p| p.any_child(&mut *test))
            || self.sources.nodes.iter().any(|(_, source)| {
                matches!(source,
                Source::Join { conditions, .. } if conditions.iter().any(|p| p.any_child(&mut *test)))
            })
            || self
                .order
                .iter()
                .chain(self.grouping.iter().flat_map(|g| &g.keys))
                .any(|key| test(&key.expression))
            || self.limit.as_ref().is_some_and(|limit| {
                limit.count.as_ref().is_some_and(|v| test(&v.expression))
                    || limit
                        .offset
                        .as_ref()
                        .is_some_and(|v| test(&v.expression))
            })
            || self.relations.iter().any(|entry| match entry {
                RangeTableEntry::Table(t) | RangeTableEntry::View { table: t, .. } =>
                    t.snapshot.as_deref().is_some_and(&mut *test),
                RangeTableEntry::Derived { snapshot, .. } => snapshot.as_deref().is_some_and(&mut *test),
                RangeTableEntry::Values { cells, .. } => cells.iter().any(&mut *test),
                RangeTableEntry::JsonTable(table) => test(&table.document),
                RangeTableEntry::Generator { argument, .. } => test(argument),
                _ => false,
            })
            || self.set.as_ref().is_some_and(|set| {
                matches!(&set.input, SetInput::Values { rows, .. } if rows.iter().any(&mut *test))
            })
    }

    fn any_child<'q>(&'q self, test: &mut impl FnMut(&'q Self, Option<Oid>) -> bool) -> bool {
        self.any_non_range_child(test)
            || self.relations.iter().any(|entry| match entry {
                RangeTableEntry::Derived { query, .. } => test(query, None),
                RangeTableEntry::View { query, table } => test(query, Some(table.id)),
                _ => false,
            })
    }

    fn any_non_range_child<'q>(&'q self, test: &mut impl FnMut(&'q Self, Option<Oid>) -> bool) -> bool {
        self.subqueries.iter().any(|q| test(q, None))
            || self.common_tables.iter().any(|cte| test(&cte.query, None))
            || self.set.as_ref().is_some_and(|set| match &set.input {
                SetInput::Compound(branches) => {
                    branches.iter().any(|branch| test(&branch.query, None))
                }
                SetInput::Recursive(branches, _) => branches.iter().any(|q| test(q, None)),
                SetInput::Values { .. } => false,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordered_set_access_uses_the_declared_aggregate() {
        use sql_types::postgres::{builtins::procedure::PERCENTILE_DISC, routines::Volatility};
        let aggregate = |ordered_alias| Expr::Aggregate(Box::new(crate::Aggregate {
            ordered_alias,
            function: Some(crate::ProcedureRef::aggregate(PERCENTILE_DISC, Volatility::Immutable)),
            filter: None,
            distinct: false,
            arguments: vec![Expr::Null],
            order: Vec::new(),
            return_type: Some(Oid::INT4.sql_type()),
            nullable: true,
            display_width: catalog_types::ColumnWidth::Default,
        }));
        assert_eq!(aggregate(None).called_function(), Some(PERCENTILE_DISC));
        assert_eq!(aggregate(Some(Oid::FIRST_USER)).called_function(), Some(Oid::FIRST_USER));
    }
}
