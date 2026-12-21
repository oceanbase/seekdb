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

//! Resolve single-use common tables before query blocks are planned separately.
use crate::Unsupported;
use query::{CommonTableExpr, Query, RangeTableEntry, RelationRef, SetInput};

pub(super) fn localize<'sql>(
    block: &mut Query<'sql>,
) -> Result<Vec<RelationRef<'sql>>, Unsupported> {
    let mut unused = Vec::new();
    localize_ctes(block, &mut Vec::new(), 0, &mut unused)?;
    Ok(unused)
}

/// Move each single-use WITH definition to the query block that scans it,
/// before planning separates subqueries from their lexical parents. The
/// binder counts nonempty WITH scopes, not SELECT nesting levels.
fn localize_ctes<'sql>(
    block: &mut Query<'sql>,
    scopes: &mut Vec<(usize, Vec<Option<CommonTableExpr<'sql>>>)>,
    depth: usize,
    unused: &mut Vec<RelationRef<'sql>>,
) -> Result<(), Unsupported> {
    super::grouping::prune_source(block, unused);
    let definitions = std::mem::take(&mut block.common_tables);
    let count = definitions.len();
    for (index, mut definition) in definitions.into_iter().enumerate() {
        // A nonrecursive definition only sees its earlier siblings. The
        // first one sees exactly the parent scope, including shadowed names.
        localize_ctes(&mut definition.query, scopes, depth, unused)?;
        if index == 0 {
            scopes.push((depth, Vec::with_capacity(count)));
        }
        scopes.last_mut().unwrap().1.push(Some(definition));
    }
    for relation in &mut block.relations {
        match relation {
            RangeTableEntry::CommonTable { reference, .. } => {
                // Never duplicate a definition: repeated evaluation can
                // change the result of a volatile query.
                let (origin, entries) = scopes.iter_mut().rev().nth(reference.levels).ok_or(Unsupported)?;
                let mut table = entries.get_mut(reference.index).and_then(Option::take).ok_or(Unsupported)?;
                if depth > *origin {
                    rebase(&mut table.query, 0, depth - *origin);
                }
                reference.levels = 0;
                reference.index = block.common_tables.len();
                block.common_tables.push(table);
            }
            RangeTableEntry::Derived { query, lateral, .. } => localize_ctes(query, scopes, depth + usize::from(*lateral), unused)?,
            RangeTableEntry::View { query, .. } => localize_ctes(query, &mut Vec::new(), 0, unused)?,
            _ => {}
        }
    }
    for child in &mut block.subqueries {
        localize_ctes(child, scopes, depth + 1, unused)?;
    }
    if let Some(set) = &mut block.set {
        if let SetInput::Compound(branches) = &mut set.input {
            for branch in branches {
                localize_ctes(&mut branch.query, scopes, depth, unused)?;
            }
        }
    }
    if count != 0 {
        for table in scopes.pop().unwrap().1.into_iter().flatten() {
            collect_unused(table.query, unused);
        }
    }
    Ok(())
}

// Unreferenced definitions are still bound and authorized. Account for
// exactly their base table handles without executing or planning them.
fn collect_unused<'sql>(block: Query<'sql>, unused: &mut Vec<RelationRef<'sql>>) {
    for relation in block.relations {
        match relation {
            RangeTableEntry::Table(table) => unused.push(table),
            RangeTableEntry::Derived { query, .. } | RangeTableEntry::View { query, .. } => {
                collect_unused(*query, unused)
            }
            _ => {}
        }
    }
    for table in block.common_tables {
        collect_unused(table.query, unused);
    }
    for child in block.subqueries {
        collect_unused(child, unused);
    }
    if let Some(set) = block.set {
        if let SetInput::Compound(branches) = set.input {
            for branch in branches {
                collect_unused(branch.query, unused);
            }
        }
    }
}

/// A plain derived projection need not run scalar sublinks whose outputs
/// the caller ignores. Preserve slot numbers with typed nulls. Keep the
/// original bindings for authorization and the plans of materialized WITH
/// definitions that had consumers before projection pruning.
pub fn prune_scalar_outputs<'sql>(
    outer: &mut Query<'sql>,
    unused: &mut Vec<RelationRef<'sql>>,
) -> Option<Vec<usize>> {
    use query::{ColumnIdentity, ColumnRef, Expr, Function, SubqueryKind};
    let [RangeTableEntry::Derived { query, .. }] = outer.relations.as_mut_slice() else { return None };
    if query.subqueries.is_empty() || outer.set.is_some() || !outer.filter.is_empty()
        || outer.grouping.is_some() || !outer.order.is_empty() || !outer.having.is_empty()
        || !outer.subqueries.is_empty() || query.options.distinct || query.set.is_some()
        || query.grouping.is_some() || !query.order.is_empty() || !query.having.is_empty()
        || !query.filter.is_empty() || query.locks_rows()
        || !query.relations.iter().all(|r| matches!(r, RangeTableEntry::Table(_)))
    {
        return None;
    }
    let mut needed = vec![false; query.projection.len()];
    for item in &outer.projection {
        let Expr::Column(ColumnRef::Column(var)) = &item.expression else { return None };
        let ColumnIdentity::Output(index) = var.identity else { return None };
        *needed.get_mut(index.0)? = true;
    }
    // Only discard the subquery array as a whole. A surviving scalar
    // reference would require translating all its sibling probe indexes.
    let mut removed = vec![false; query.subqueries.len()];
    let mut slots = Vec::new();
    for (slot, target) in query.projection.iter().enumerate() {
        let Expr::Subquery { index, kind: SubqueryKind::Scalar, width: 1, .. } = &target.expression else {
            if !matches!(target.expression, Expr::Column(_) | Expr::Literal(_) | Expr::Null) { return None; }
            continue;
        };
        if needed[slot] { return None; }
        *removed.get_mut(*index)? = true;
        slots.push((slot, target.sql_type.clone().or_else(|| target.expression.sql_type())?));
    }
    if removed.contains(&false) { return None; }
    let mut keep = std::collections::BTreeSet::new();
    for sub in &query.subqueries {
        if !sub.common_tables.is_empty() || !sub.subqueries.is_empty() || sub.set.is_some() { return None; }
        for source in &sub.relations {
            match source {
                RangeTableEntry::CommonTable { reference, .. } if reference.levels == 0 => {
                    let def = query.common_tables.get(reference.index)?;
                    if def.materialized {
                        if !def.query.relations.iter().all(|r| matches!(r, RangeTableEntry::Table(_)))
                            || !def.query.subqueries.is_empty() || def.query.set.is_some() { return None; }
                        keep.insert(reference.index);
                    }
                }
                RangeTableEntry::Table(_) => {}
                _ => return None,
            }
        }
    }
    for (i, ty) in slots {
        query.projection[i].expression = Expr::Call {
            function: Function::Cast, sql: None, operands: Box::new([Expr::Null]),
            return_type: ty, nullable: true,
        };
    }
    for sub in std::mem::take(&mut query.subqueries) { collect_unused(sub, unused); }
    Some(keep.into_iter().collect())
}

/// CTE definitions inherit the defining SELECT's parents. Moving a
/// definition into a nested reader inserts additional parameter frames.
/// References bound wholly inside the definition retain their depth.
fn rebase(q: &mut Query<'_>, local: usize, added: usize) {
    use query::{Expr, Source};
    fn lift(expr: &mut Expr, local: usize, added: usize) {
        match expr {
            Expr::OuterColumn { levels, .. } | Expr::OuterOutput { levels, .. } => {
                if *levels > local { *levels += added; }
            }
            _ => expr.for_each_child_mut(|e| lift(e, local, added)),
        }
    }
    let adjust = |expr: &mut Expr| lift(expr, local, added);
    for entry in &mut q.projection { adjust(&mut entry.expression); }
    for pred in q.filter.iter_mut().chain(&mut q.having) { pred.for_each_child_mut(adjust); }
    for (_, source) in &mut q.sources.nodes {
        if let Source::Join { conditions, .. } = source {
            for pred in conditions { pred.for_each_child_mut(adjust); }
        }
    }
    for key in q.order.iter_mut().chain(q.grouping.iter_mut().flat_map(|g| &mut g.keys)) {
        adjust(&mut key.expression);
    }
    if let Some(limit) = &mut q.limit {
        for bound in limit.count.iter_mut().chain(&mut limit.offset) { adjust(&mut bound.expression); }
    }
    for entry in &mut q.relations {
        match entry {
            RangeTableEntry::Table(table) => {
                if let Some(snapshot) = &mut table.snapshot { adjust(snapshot); }
                if let Some(query::SampleClause::Table { percent, seed, .. }) = &mut table.sampling {
                    adjust(percent);
                    if let Some(seed) = seed { adjust(seed); }
                }
            }
            RangeTableEntry::Derived { query, lateral, snapshot, .. } => {
                if let Some(snapshot) = snapshot { adjust(snapshot); }
                rebase(query, local + usize::from(*lateral), added);
            }
            RangeTableEntry::Values { cells, .. } => cells.iter_mut().for_each(adjust),
            RangeTableEntry::Generator { argument, .. } => adjust(argument),
            RangeTableEntry::JsonTable(table) => adjust(&mut table.document),
            _ => {}
        }
    }
    for sub in &mut q.subqueries { rebase(sub, local + 1, added); }
    for def in &mut q.common_tables { rebase(&mut def.query, local, added); }
    if let Some(set) = &mut q.set {
        match &mut set.input {
            SetInput::Compound(branches) => {
                for branch in branches { rebase(&mut branch.query, local, added); }
            }
            SetInput::Recursive(branches, _) => {
                for branch in branches.iter_mut() { rebase(branch, local, added); }
            }
            SetInput::Values { rows, .. } => rows.iter_mut().for_each(adjust),
        }
    }
}
