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
use crate::logical_plan::scope::{Definition, Operand, Scope, SetInput};
use crate::Unsupported;

pub(crate) fn localize<'sql>(
    block: &mut Scope<'sql>,
) -> Result<Vec<crate::ScanBinding<'sql>>, Unsupported> {
    let mut unused = Vec::new();
    localize_ctes(block, &mut Vec::new(), 0, &mut unused)?;
    Ok(unused)
}

/// Move each single-use WITH definition to the query block that scans it,
/// before planning separates subqueries from their lexical parents. The
/// binder counts nonempty WITH scopes, not SELECT nesting levels.
fn localize_ctes<'sql>(
    block: &mut Scope<'sql>,
    scopes: &mut Vec<(usize, Vec<Option<Definition<'sql>>>)>,
    depth: usize,
    unused: &mut Vec<crate::ScanBinding<'sql>>,
) -> Result<(), Unsupported> {
    let definitions = std::mem::take(&mut block.definitions);
    let count = definitions.len();
    for (index, mut definition) in definitions.into_iter().enumerate() {
        // A nonrecursive definition only sees its earlier siblings. The
        // first one sees exactly the parent scope, including shadowed names.
        localize_ctes(&mut definition.plan, scopes, depth, unused)?;
        if index == 0 {
            scopes.push((depth, Vec::with_capacity(count)));
        }
        scopes.last_mut().unwrap().1.push(Some(definition));
    }
    for relation in &mut block.input.operands {
        match relation {
            Operand::CommonTable { reference, .. } => {
                // Never duplicate a definition: repeated evaluation can
                // change the result of a volatile query.
                let (origin, entries) = scopes.iter_mut().rev().nth(reference.levels).ok_or(Unsupported)?;
                let mut table = entries.get_mut(reference.index).and_then(Option::take).ok_or(Unsupported)?;
                if depth > *origin {
                    rebase(&mut table.plan, depth - *origin);
                }
                reference.levels = 0;
                reference.index = block.definitions.len();
                block.definitions.push(table);
            }
            Operand::Derived { query, lateral, .. } => localize_ctes(query, scopes, depth + usize::from(*lateral), unused)?,
            Operand::View { query, .. } => localize_ctes(query, &mut Vec::new(), 0, unused)?,
            _ => {}
        }
    }
    for child in &mut block.apply {
        localize_ctes(child, scopes, depth + 1, unused)?;
    }
    if let Some(set) = &mut block.input.set {
        if let SetInput::Compound(branches) = &mut set.input {
            for branch in branches {
                localize_ctes(branch, scopes, depth, unused)?;
            }
        }
    }
    if count != 0 {
        for table in scopes.pop().unwrap().1.into_iter().flatten() {
            collect_unused(table.plan, unused);
        }
    }
    Ok(())
}

// Unreferenced definitions are still bound and authorized. Account for
// exactly their base table handles without executing or planning them.
fn collect_unused<'sql>(block: Scope<'sql>, unused: &mut Vec<crate::ScanBinding<'sql>>) {
    for relation in block.input.operands {
        match relation {
            Operand::Scan(table) => unused.push(table),
            Operand::Derived { query, .. } | Operand::View { query, .. } => {
                collect_unused(*query, unused)
            }
            _ => {}
        }
    }
    for table in block.definitions {
        collect_unused(table.plan, unused);
    }
    for child in block.apply {
        collect_unused(child, unused);
    }
    if let Some(set) = block.input.set {
        if let SetInput::Compound(branches) = set.input {
            for branch in branches {
                collect_unused(branch, unused);
            }
        }
    }
}

/// A plain derived projection need not run scalar sublinks whose outputs
/// the caller ignores. Preserve slot numbers with typed nulls. Keep the
/// original bindings for authorization and the plans of materialized WITH
/// definitions that had consumers before projection pruning.
pub fn prune_scalar_outputs<'sql>(
    outer: &mut Scope<'sql>,
    unused: &mut Vec<crate::ScanBinding<'sql>>,
) -> Option<Vec<usize>> {
    use query::{ColumnIdentity, ColumnRef, Expr, Function, SubqueryKind};
    let [Operand::Derived { query, .. }] = outer.input.operands.as_mut_slice() else { return None };
    if query.apply.is_empty() || outer.input.set.is_some() || !outer.predicates.is_empty()
        || outer.group.is_some() || !outer.order.is_empty() || !outer.having.is_empty()
        || !outer.apply.is_empty() || query.output.distinct || query.input.set.is_some()
        || query.group.is_some() || !query.order.is_empty() || !query.having.is_empty()
        || !query.predicates.is_empty() || query.locks_rows()
        || !query.input.operands.iter().all(|r| matches!(r, Operand::Scan(_)))
    {
        return None;
    }
    let mut needed = vec![false; query.output.columns.len()];
    for item in &outer.output.columns {
        let Expr::Column(ColumnRef::Column(var)) = &item.expression else { return None };
        let ColumnIdentity::Output(index) = var.identity else { return None };
        *needed.get_mut(index.0)? = true;
    }
    // Only discard the subquery array as a whole. A surviving scalar
    // reference would require translating all its sibling probe indexes.
    let mut removed = vec![false; query.apply.len()];
    let mut slots = Vec::new();
    for (slot, target) in query.output.columns.iter().enumerate() {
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
    for sub in &query.apply {
        if !sub.definitions.is_empty() || !sub.apply.is_empty() || sub.input.set.is_some() { return None; }
        for source in &sub.input.operands {
            match source {
                Operand::CommonTable { reference, .. } if reference.levels == 0 => {
                    let def = query.definitions.get(reference.index)?;
                    if def.materialized {
                        if !def.plan.input.operands.iter().all(|r| matches!(r, Operand::Scan(_)))
                            || !def.plan.apply.is_empty() || def.plan.input.set.is_some() { return None; }
                        keep.insert(reference.index);
                    }
                }
                Operand::Scan(_) => {}
                _ => return None,
            }
        }
    }
    for (i, ty) in slots {
        query.output.columns[i].expression = Expr::Call {
            function: Function::Cast, sql: None, operands: Box::new([Expr::Null]),
            return_type: ty, nullable: true,
        };
    }
    for sub in std::mem::take(&mut query.apply) { collect_unused(sub, unused); }
    Some(keep.into_iter().collect())
}

/// CTE definitions inherit the defining SELECT's parents. Moving a
/// definition into a nested reader inserts additional parameter frames.
/// References bound wholly inside the definition retain their depth.
fn rebase(q: &mut Scope<'_>, added: usize) {
    use query::Expr;
    fn lift(expr: &mut Expr, local: usize, added: usize) {
        match expr {
            Expr::OuterColumn { levels, .. } | Expr::OuterOutput { levels, .. } => {
                if *levels > local { *levels += added; }
            }
            _ => expr.for_each_child_mut(|e| lift(e, local, added)),
        }
    }
    super::visit_scoped_expressions(q, 0, |expr, depth| lift(expr, depth, added));
}
