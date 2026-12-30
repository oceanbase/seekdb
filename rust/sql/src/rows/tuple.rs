// Copyright (c) 2025 OceanBase.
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

//! Bounds on a leading tuple prefix are conservative. The normal executor
//! filter still checks the complete comparison, including trailing NULLs.
mod boolean;

use super::{Access, BindingId, Oid};
use crate::ReadCatalog;
use physical_plan::TupleSearch;
use query::{CatalogColumnId, ColumnRef, Comparison, Expr, Function, Predicate};
use values::ScalarValue;

// tuple_range encodes each supplied prefix field in ascending order
// with NULLs last. Suffix directions do not affect that prefix.
pub(super) fn default_prefix(
    target: &row_store::IndexTarget,
    codec: &row_store::RowCodec,
    column: u64,
) -> bool {
    target.encoding == row_store::IndexEncoding::Tuple
        && matches!(target.parts.first(), Some(row_store::KeyPart::Column(slot, format))
            if format.order == row_store::KeyOrder::default()
                && codec.columns().get(*slot).is_some_and(|c| c.id == column))
}

// Removing a bpchar typmod preserves equality. Narrowing to another
// width can discard non-space characters, so it cannot use the base key.
fn fixed_char_bound(column: &Expr, value: &Expr) -> Option<(u64, ScalarValue)> {
    let field = match column {
        Expr::Call { function: Function::Cast, operands, return_type, .. }
            if return_type.builtin() == Some(Oid::BPCHAR) && return_type.typmod() == -1 => {
                let [field] = operands.as_ref() else { return None };
                field
            }
        _ => column,
    };
    let Expr::Column(ColumnRef::Column(var)) = field else { return None };
    let ty = &var.column_type.sql_type;
    if ty.builtin() != Some(Oid::BPCHAR) || ty.typmod() <= 4
        || value.sql_type()?.builtin() != Some(Oid::BPCHAR)
        || column.sql_type()?.collation_oid() != ty.collation_oid()
    {
        return None;
    }
    let bytes = crate::select::constant_value(value)?.into_bytes().ok()?;
    let raw = std::str::from_utf8(&bytes).ok()?.trim_end_matches(' ');
    let bound = physical_expr::postgres_input(raw.to_owned(), Oid::BPCHAR, ty.typmod()).ok()?;
    Some((var.catalog_id()?.0, bound))
}

pub(super) enum IndexUse {
    Tuple,
    Ordered,
    Leaf,
    StrictPoint,
}

/// Any permutation of all grouping columns gives adjacent equal rows.
/// Keep the original projection slots so a requested final order can be
/// applied after removing duplicates.
pub(super) fn ordered_index(
    access: &Access<'_>, table: &BindingId, keys: &[u64], required: &[u64], usage: IndexUse,
) -> error::Result<Option<optimizer::physical_planner::OrderedIndex<Oid>>> {
    if table.is_virtual() || access.binding(table)?.selected.as_ref().is_some_and(Vec::is_empty) {
        return Ok(None);
    }
    let enabled = |key| access.settings.is_none_or(|(_, settings)| settings.boolean(key));
    let prefer_index = !enabled(variables::Key::EnableSeqscan);
    let mut relation = access.resolve(table)?;
    let mut convert_leaf = false;
    if matches!(usage, IndexUse::Leaf) {
        let binding = access.binding(table)?;
        if binding.selected.is_none() || !relation.is_partitioned() || relation.has_row_security() {
            return Ok(None);
        }
        let mut leaves = binding.leaves();
        let Some((_, leaf)) = leaves.next() else { return Ok(None) };
        if leaves.next().is_some() { return Ok(None); }
        // Clustered scans use the same leaf-to-parent conversion as a table
        // scan. Secondary covering keys still decode into the parent layout.
        convert_leaf = leaf.converts_partition_row();
        relation = leaf.clone();
    }
    if relation.has_row_security() || relation.has_descendants() || relation.is_partitioned() {
        return Ok(None);
    }
    let codec = relation.codec();
    // A non-unique compact key includes a locator even for a NULL value.
    // Prefer the most recently created of equally narrow paths.
    if keys.is_empty() && required.is_empty() {
        if convert_leaf { return Ok(None); }
        if !enabled(variables::Key::EnableIndexonlyscan) { return Ok(None); }
        let mut candidate = None;
        for index in relation.indexes().iter().filter(|index| !index.partial) {
            let target = relation.index_target(index.oid)?;
            if !target.unique && target.encoding == row_store::IndexEncoding::Signed {
                candidate = Some(candidate.map_or(index.oid, |oid: Oid| oid.max(index.oid)));
            }
        }
        return Ok(candidate.map(|storage| optimizer::physical_planner::OrderedIndex {
            storage, positions: Vec::new(), fetch_heap: false,
        }));
    }
    // Prefer the longest usable prefix, then coverage. On a tie keep
    // the requested key order instead of paying for a permutation.
    let rank = |path: &optimizer::physical_planner::OrderedIndex<Oid>| (
        path.positions.len(),
        !path.fetch_heap,
        path.positions.iter().copied().eq(0..path.positions.len()),
    );
    let mut partial = None;
    if let Some(storage) = relation.primary_index_oid().filter(|_| !relation.is_system()
        && enabled(variables::Key::EnableIndexonlyscan) && !keys.is_empty())
    {
        let keys = relation.leaf_ids(keys)?;
        let required = relation.leaf_ids(required)?;
        let columns = codec.columns();
        let primary = codec.primary_slots();
        let mut positions = Vec::new();
        for &slot in primary.iter().take(keys.len()) {
            let column = &columns[slot];
            if !row_store::KeyFormat::supports_order(&column.column_type.sql_type) { break; }
            let Some(position) = keys.iter().position(|&key| key == column.id) else { break };
            positions.push(position);
        }
        let covered = required.iter().all(|id| primary.iter().any(|&slot| columns[slot].id == *id));
        if covered && positions.len() == keys.len() {
            return Ok(Some(optimizer::physical_planner::OrderedIndex { storage, positions, fetch_heap: false }));
        }
    }
    if convert_leaf { return Ok(None); }
    for index in relation.indexes().iter().filter(|index| !index.partial) {
        let target = relation.index_target(index.oid)?;
        if prefer_index && !target.unique && target.encoding == row_store::IndexEncoding::Signed
            && keys.first() == Some(&target.column)
        {
            let path = optimizer::physical_planner::OrderedIndex {
                storage: index.oid, positions: vec![0], fetch_heap: true,
            };
            if partial.as_ref().is_none_or(|prev| rank(prev) < rank(&path)) {
                partial = Some(path);
            }
        }
        if !enabled(variables::Key::EnableIndexonlyscan) { continue; }
        if !matches!(usage, IndexUse::Tuple) && target.encoding == row_store::IndexEncoding::Signed
            && keys == [target.column] && !codec.has_virtual_columns()
            && required.iter().all(|id| *id == target.column || *id == codec.columns()[codec.primary_slot()].id)
        {
            // A nullable unique index omits NULL rows entirely.
            // A strict comparison never needs a missing NULL entry.
            if matches!(usage, IndexUse::StrictPoint) || !target.unique
                || codec.columns().iter().any(|c| c.id == target.column && c.not_null_for_read) {
                return Ok(Some(optimizer::physical_planner::OrderedIndex {
                    storage: index.oid, positions: vec![0], fetch_heap: false,
                }));
            }
        }
        let (key, fetch_heap) = match target.projected_key(codec, required) {
            Some(key) => (key, false),
            None if prefer_index => {
                let Some(key) = target.projected_key(codec, &[]) else { continue };
                (key, true)
            }
            None => continue,
        };
        let mut permutation = Vec::new();
        for &slot in key.slots().iter().take(keys.len()) {
            let Some(pos) = keys.iter().position(|&id| id == codec.columns()[slot].id) else { break };
            if permutation.contains(&pos) { break; }
            permutation.push(pos);
        }
        let path = optimizer::physical_planner::OrderedIndex { storage: index.oid, positions: permutation, fetch_heap };
        if !fetch_heap && path.positions.len() == keys.len() { return Ok(Some(path)); }
        if prefer_index && !path.positions.is_empty() && partial.as_ref()
            .is_none_or(|prev| rank(prev) < rank(&path))
        {
            partial = Some(path);
        }
    }
    Ok(partial)
}

fn regex_probe(predicate: &Predicate) -> Option<(&Expr, String)> {
    let Predicate::Truth(Expr::Call { function, operands, .. }) = predicate else { return None };
    if !matches!(function.implementation(), Some(sql_types::postgres::routines::Implementation::Regex {
        insensitive: false, negate: false,
    })) {
        return None;
    }
    let [field, pattern] = operands.as_ref() else { return None };
    let bytes = crate::select::constant_value(pattern)?.into_bytes().ok()?;
    Some((field, std::str::from_utf8(&bytes).ok()?.to_owned()))
}

fn name_bound(predicate: &Predicate) -> Option<(u64, Vec<ScalarValue>)> {
    use crate::system_view::text;
    let (Expr::Column(ColumnRef::Column(var)), pattern) = regex_probe(predicate)? else { return None };
    if var.column_type.sql_type.builtin() != Some(Oid::NAME) { return None; }
    let (mut prefix, exact) = sql_function::regexp_prefix(&pattern)?;
    let mut bound = vec![text(&prefix)];
    if !exact {
        let last = prefix.pop()?;
        prefix.push(char::from_u32(last as u32 + 1)?);
        bound.push(text(prefix));
    }
    Some((var.catalog_id()?.0, bound))
}

// Set-column coercion can add a binary-compatible text relabel. Never
// remove casts that change the input type, typmod, or collation.
fn text_key(expr: &Expr) -> Option<&Expr> {
    let ty = expr.try_return_type()?;
    if ty.oid() != Oid::TEXT || !matches!(ty.collation_oid(),
        Oid::DEFAULT_COLLATION | Oid::C_COLLATION | Oid::POSIX_COLLATION) {
        return None;
    }
    if let Expr::Call { function: Function::Cast, operands, .. } = expr {
        if let [input] = operands.as_ref() {
            // The storage-only LOB size is not part of a PostgreSQL type.
            if input.try_return_type().is_some_and(|source| {
                source.oid() == ty.oid() && source.typmod() == ty.typmod()
                    && source.collation_oid() == ty.collation_oid()
            }) {
                return Some(input);
            }
        }
    }
    Some(expr)
}

pub(crate) fn text_equality(predicate: &Predicate) -> Option<(&Expr, ScalarValue)> {
    let Predicate::Compare { left, right, operator, .. } = predicate else { return None };
    if optimizer::access::key_comparison(*operator) != Some(Comparison::Eq) { return None; }
    let key = text_key(left)?;
    let bound = crate::select::constant_value(right)?;
    bound.as_bytes().ok()??;
    Some((key, bound))
}

/// MIN/MAX ignores NULLs. An index omitting exactly those entries
/// covers the aggregate even though it cannot cover a general scan.
pub(super) fn extremum_leaves(
    access: &Access<'_>, table: &BindingId, column: u64,
) -> error::Result<Vec<optimizer::physical_planner::ExtremumPath<BindingId, Oid>>> {
    use row_store::{IndexEncoding, KeyOrder, KeyPart};
    if table.is_virtual() || access.settings.is_some_and(|(_, s)|
        !s.boolean(variables::Key::EnableIndexscan) || !s.boolean(variables::Key::EnableIndexonlyscan)) {
        return Ok(Vec::new());
    }
    let relation = access.resolve(table)?;
    if !relation.has_descendants() || relation.has_row_security() { return Ok(Vec::new()); }
    let resolver = access.resolver()?;
    let mut paths = Vec::new();
    for (slot, leaf) in access.binding(table)?.leaves() {
        let id = leaf.leaf_ids(&[column])?[0];
        let codec = leaf.codec();
        let mut best = leaf.primary_index_oid().filter(|_| {
            codec.columns()[codec.primary_slot()].id == id
                && codec.columns()[codec.primary_slot()].column_type.sql_type.is_signed_integer()
        }).map(|oid| (oid, KeyOrder::default()));
        for index in leaf.indexes() {
            let target = leaf.index_target(index.oid)?;
            let order = match (target.encoding, target.parts.as_slice()) {
                (IndexEncoding::Signed, []) if target.column == id => KeyOrder::default(),
                (IndexEncoding::Tuple, [KeyPart::Column(pos, format)])
                    if leaf.codec().columns().get(*pos).is_some_and(|c| c.id == id) => format.order,
                _ => continue,
            };
            if index.partial {
                let Some(Expr::Predicate(test)) = resolver.index_predicate(index.oid)? else { continue };
                let Predicate::NullTest { operand: Expr::Column(ColumnRef::Column(v)), negated: true, row_width: None } = *test
                    else { continue };
                if v.catalog_id() != Some(CatalogColumnId(id)) { continue; }
            }
            best = Some((index.oid, order));
            break;
        }
        let Some((index, order)) = best else { return Ok(Vec::new()) };
        paths.push((slot, index, order));
    }
    let mut bindings = access.bindings.borrow_mut();
    Ok(paths.into_iter().map(|(slot, index, order)| {
        let id = BindingId { version: table.version, source: super::ScanSource::Stored(bindings.len()) };
        bindings.push(super::Binding { table: relation.clone(), selected: Some(vec![slot]), partition_locks: None });
        optimizer::physical_planner::ExtremumPath { table: id, index, descending: order.descending, nulls_first: order.nulls_first }
    }).collect())
}

/// Keep the parent row shape for the executor, but compare index
/// expressions in each leaf's own column namespace.
pub(super) fn ordered_leaves(
    access: &Access<'_>, table: &BindingId, expr: &Expr,
) -> error::Result<Vec<(BindingId, Option<Oid>)>> {
    if table.is_virtual() || access.settings.is_some_and(|(_, s)| !s.boolean(variables::Key::EnableIndexscan)) {
        return Ok(Vec::new());
    }
    let relation = access.resolve(table)?;
    if relation.has_row_security() || relation.is_partitioned() {
        return Ok(Vec::new());
    }
    let expr = match text_key(expr) {
        Some(key) => key,
        None if expr.try_return_type().is_some_and(|ty| ty.is_signed_integer()) => expr,
        _ => return Ok(Vec::new()),
    };
    let resolver = access.resolver()?;
    let mut paths = Vec::new();
    for (slot, leaf) in access.binding(table)?.leaves() {
        let mut key = expr.clone();
        let mut valid = true;
        key.substitute_columns(&mut |mut var, levels| {
            let Some(id) = var.catalog_id().filter(|_| levels == 0 && !var.generated) else {
                valid = false;
                return None;
            };
            let Ok(ids) = leaf.leaf_ids(&[id.0]).map(|v| v[0]) else {
                valid = false;
                return None;
            };
            var.identity = query::ColumnIdentity::Catalog(CatalogColumnId(ids));
            Some(Expr::Column(ColumnRef::Column(var)))
        });
        if !valid { return Ok(Vec::new()); }
        let primary = &leaf.codec().columns()[leaf.codec().primary_slot()];
        let mut path = leaf.primary_index_oid().filter(|_| {
            matches!(&key, Expr::Column(ColumnRef::Column(v)) if v.catalog_id() == Some(CatalogColumnId(primary.id)))
                && row_store::KeyFormat::supports_order(&primary.column_type.sql_type)
        });
        for index in leaf.indexes().iter().filter(|i| !i.partial) {
            let target = leaf.index_target(index.oid)?;
            let matches = match target.encoding {
                row_store::IndexEncoding::Tuple => resolver.single_index_key_matches(index.oid, &key)?,
                row_store::IndexEncoding::Signed => {
                    matches!(&key, Expr::Column(ColumnRef::Column(v)) if v.catalog_id() == Some(CatalogColumnId(target.column)))
                        && (!target.unique || leaf.codec().columns().iter().any(|c| c.id == target.column && c.not_null_for_read))
                }
                _ => false,
            };
            if matches {
                path = Some(index.oid);
                break;
            }
        }
        paths.push((slot, path));
    }
    let mut bindings = access.bindings.borrow_mut();
    Ok(paths.into_iter().map(|(slot, path)| {
        let id = BindingId { version: table.version, source: super::ScanSource::Stored(bindings.len()) };
        bindings.push(super::Binding { table: relation.clone(), selected: Some(vec![slot]), partition_locks: None });
        (id, path)
    }).collect())
}

pub(crate) fn signed_bound(predicate: &Predicate) -> Option<(u64, Comparison, i64)> {
    let Predicate::Compare { left: Expr::Column(ColumnRef::Column(var)),
        operator, right: Expr::SignedInteger { value, .. }, .. } = predicate else { return None };
    let comparison @ (Comparison::Lt | Comparison::Le | Comparison::Gt | Comparison::Ge) =
        optimizer::access::key_comparison(*operator)? else { return None };
    if !var.column_type.sql_type.is_signed_integer() { return None; }
    Some((var.catalog_id()?.0, comparison, *value))
}

// Compare a sequential scan with a bitmap of matching heap locators.
// Charge one random fetch per hit (capped by the estimated heap size)
// plus the index descent. Keep all restrictions for executor rechecks.
fn signed_bitmap(
    access: &Access<'_>, relation: &catalog::Relation, filter: &[Predicate],
) -> error::Result<Option<(Oid, TupleSearch)>> {
    for predicate in filter {
        let Some((id, comparison, value)) = signed_bound(predicate) else { continue };
        for index in relation.indexes().iter().filter(|i| !i.partial && i.column == id) {
            if relation.index_target(index.oid)?.encoding != row_store::IndexEncoding::Signed { continue; }
            let resolver = access.resolver()?;
            let Some(rows) = resolver.estimated_rows(relation.oid())? else { continue };
            let Some(fraction) = resolver.integer_range_fraction(relation.oid(), id, value, comparison)?
                else { continue };
            let width = 28 + 4 * relation.codec().layout().len();
            let pages = (f64::from(rows) * width as f64 / 8192.0).ceil();
            let hits = (fraction * f64::from(rows)).max(1.0);
            if 2.0 + access.random_page_cost() * hits.min(pages) < pages {
                return Ok(Some((index.oid, TupleSearch {
                    heap: None, comparison, bitmap: true, bound: vec![ScalarValue::bigint(value)],
                })));
            }
        }
    }
    Ok(None)
}

// Recheck the complete comparison after fetching the union of the point
// probes. In particular, a NULL element cannot make an equality ANY true.
fn array_bitmap(
    access: &Access<'_>, relation: &catalog::Relation, filter: &[Predicate],
) -> error::Result<Option<(Oid, TupleSearch)>> {
    use row_store::{IndexEncoding, KeyPart};
    let mut arrays = filter.iter().enumerate().filter_map(|(slot, p)| match p {
        Predicate::Truth(Expr::Call {
            function: Function::ArrayComparison { procedure, all: false }, operands, ..
        }) => Some((slot, procedure, operands)),
        _ => None,
    });
    let Some((slot, procedure, operands)) = arrays.next() else { return Ok(None) };
    if arrays.next().is_some() { return Ok(None); }
    let [Expr::Column(ColumnRef::Column(var)), Expr::Literal(array)] = operands.as_ref()
        else { return Ok(None) };
    let Some(CatalogColumnId(id)) = var.catalog_id() else { return Ok(None) };
    let ty = var.column_type.sql_type.oid();
    let array_type = array.return_type.oid();
    let signed = matches!(ty, Oid::INT2 | Oid::INT4 | Oid::INT8)
        && matches!(array_type.array_element(), Some(Oid::INT2 | Oid::INT4 | Oid::INT8));
    let name = ty == Oid::NAME && matches!(array_type.array_element(), Some(Oid::TEXT | Oid::NAME));
    if !(signed || name)
        || optimizer::access::key_comparison(query::ComparisonOperator::Catalog(*procedure)) != Some(Comparison::Eq)
    {
        return Ok(None);
    }
    for index in relation.logical_indexes().filter(|i| !i.partial && i.column == id) {
        let unique = if relation.primary_index_oid() == Some(index.oid) {
            if !signed || !relation.codec().compact_primary() { continue; }
            true
        } else {
            let target = relation.index_target(index.oid)?;
            match (target.encoding, target.parts.as_slice()) {
                (IndexEncoding::Signed, []) if signed => {}
                (IndexEncoding::Tuple, [KeyPart::Column(slot, format)])
                    if (name || signed && array_type.array_element() == Some(ty))
                        && format.order == Default::default() && relation.codec().columns()[*slot].id == id => {}
                _ => continue,
            }
            target.unique
        };
        let resolver = access.resolver()?;
        let stats = resolver.estimated_groups(relation.oid(), id)?
            .zip(resolver.estimated_rows(relation.oid())?);
        let Some(values) = std::str::from_utf8(&array.bytes).ok()
            .and_then(|raw| sql_types::postgres::Array::parse(raw, array_type))
            else { continue };
        let keys = values.elements.into_iter().flatten().collect::<std::collections::BTreeSet<_>>();
        if keys.is_empty() { continue; }
        if let Some((groups, rows)) = stats {
            let width = 28 + resolver.estimated_payload(relation.oid())?;
            let pages = (f64::from(rows) * width as f64 / 8192.).ceil();
            let hits = f64::from(rows / groups.max(1.)) * keys.len() as f64;
            if 2. + access.random_page_cost() * hits.min(pages) >= pages { continue; }
        } else {
            // A unique point has at most one heap hit. Use the same
            // initial ten pages as an unmeasured fixed-width heap scan.
            if !signed || !unique || filter.len() == 1 || 2. + access.random_page_cost() * keys.len() as f64 > 10. {
                continue;
            }
        }
        let Some(bound) = keys.into_iter().map(|value| {
            if signed {
                Some(ScalarValue::bigint(value.parse().ok()?))
            } else {
                ScalarValue::from_bytes(&Oid::TEXT.sql_type(), value.as_bytes()).ok()
            }
        }).collect::<Option<Vec<_>>>() else { continue };
        return Ok(Some((index.oid, TupleSearch {
            heap: Some(physical_plan::HeapFetch::BitmapRecheck { predicate: slot, points: true }),
            comparison: Comparison::Eq, bitmap: true, bound,
        })));
    }
    Ok(None)
}

// As for a bitmap range, charge a descent and one random heap page per
// hit. With no statistics leave the decision to the other scan paths.
fn prefer_partial_scan(
    access: &Access<'_>, table: Oid, column: CatalogColumnId, comparison: Comparison, value: i64,
) -> error::Result<bool> {
    let resolver = access.resolver()?;
    let Some(rows) = resolver.estimated_rows(table)? else { return Ok(false) };
    let Some(fraction) = resolver.integer_range_fraction(table, column.0, value, comparison)?
        else { return Ok(false) };
    use optimizer::physical_planner::cost;
    let rows = f64::from(rows);
    let hits = (rows * fraction).max(1.0);
    let pages = cost::heap_pages(rows, resolver.estimated_payload(table)?);
    if pages <= 1.0 { return Ok(false); }
    // Uniform locators can hit an already visited page. Compare both page
    // reads and the work of checking each tuple on a full scan.
    let fetched = pages * (1.0 - (1.0 - 1.0 / pages).powf(hits));
    let cpu = cost::CPU_TUPLE_COST + cost::CPU_OPERATOR_COST;
    Ok(2.0 + access.random_page_cost() * fetched + hits * cpu < pages + rows * cpu)
}

/// Partial indexes and expression keys use the tuple encoding even for
/// a single integer column. Keep every restriction for heap rechecks.
fn integer_tuple_search(
    access: &Access<'_>, relation: &catalog::Relation, filter: &[Predicate], prefer_index: bool,
) -> error::Result<Option<(Oid, TupleSearch)>> {
    use optimizer::physical_planner::{equality_key, implies_index_predicate, integer_bound};
    use physical_plan::HeapFetch;

    // Ordinary probes are planned later. They may bind a parameter or
    // enforce additional conditions (e.g. BETWEEN) on the very same key.
    // Never displace them with a newly inferred, possibly wider scan.
    let mut competing = false;
    if relation.indexes().iter().any(|i| i.partial) {
        let keys = optimizer::access::search_keys(filter);
        for index in relation.logical_indexes().filter(|i| !i.partial) {
            competing = if index.primary {
                relation.codec().compact_primary() && !matches!(
                    optimizer::access::primary_access(&keys, Some(index.column)),
                    optimizer::access::PrimaryKeySelection::Full)
            } else {
                equality_key(&keys, index.column).is_some()
                    || (relation.index_target(index.oid)?.encoding == row_store::IndexEncoding::Signed
                        && optimizer::access::signed_range(&keys, index.column).is_some())
            };
            if competing { break; }
        }
    }
    let mut point = None;
    let mut range = None;
    for index in relation.indexes().iter().filter(|i| i.partial || (prefer_index && i.column == 0)) {
        let target = relation.index_target(index.oid)?;
        if target.encoding != row_store::IndexEncoding::Tuple { continue; }
        let resolver = access.resolver()?;
        let exact = if index.partial {
            let Some(Expr::Predicate(mut required)) = resolver.index_predicate(index.oid)? else { continue };
            boolean::simplify(relation, &mut required);
            let guaranteed = matches!(*required, Predicate::Truth(Expr::Boolean(true)));
            let exact = guaranteed || filter.iter().any(|test| same_predicate(test, &required));
            if !exact && !implies_index_predicate(filter, &required) { continue; }
            exact
        } else {
            true
        };
        let mut lower = None;
        let mut upper = None;
        let mut affordable = prefer_index;
        for (slot, predicate) in filter.iter().enumerate() {
            let (key, comparison, value) = match predicate {
                // Preserve the existing equality path for expression indexes.
                Predicate::Compare { left, right: Expr::SignedInteger { value, .. }, operator, .. }
                    if prefer_index && optimizer::access::key_comparison(*operator) == Some(Comparison::Eq)
                        && left.sql_type().is_some_and(|t| t.is_signed_integer()) =>
                    (left, Comparison::Eq, *value),
                _ if index.partial => {
                    let Some((key, comparison, value)) = integer_bound(predicate) else { continue };
                    if !matches!(key.sql_type().and_then(|t| t.builtin()), Some(Oid::INT2 | Oid::INT4 | Oid::INT8)) {
                        continue;
                    }
                    (key, comparison, value)
                }
                _ => continue,
            };
            if !resolver.single_index_key_matches(index.oid, key)? { continue; }
            let selective = if prefer_index { true } else {
                let Expr::Column(ColumnRef::Column(var)) = key else { continue };
                let Some(column) = var.catalog_id() else { continue };
                prefer_partial_scan(access, relation.oid(), column, comparison, value)?
            };
            // An equality is preferable to a range in either conjunct order.
            if comparison == Comparison::Eq {
                if !selective { continue; }
                let probe = (index.oid, TupleSearch {
                    heap: Some(HeapFetch::Condition(slot)), bound: vec![ScalarValue::bigint(value)],
                    comparison, bitmap: false,
                });
                // Preserve existing exact-predicate probes before inferred
                // equalities. A unique tuple probe also visits at most one row.
                let existing = prefer_index && exact && matches!(predicate,
                    Predicate::Compare { right: Expr::SignedInteger { .. }, .. });
                if existing || target.unique { return Ok(Some(probe)); }
                if !competing { point.get_or_insert(probe); }
                break;
            }
            affordable |= selective;
            match comparison {
                Comparison::Ge => lower = Some(lower.map_or((value, slot), |bound| (value, slot).max(bound))),
                Comparison::Le => upper = Some(upper.map_or((value, slot), |bound| (value, slot).min(bound))),
                _ => continue,
            }
        }
        // One selective side suffices, but always apply both available
        // endpoints so a wide range does not cost needless heap lookups.
        if !affordable || competing || range.is_some() { continue; }
        let (heap, comparison, bound) = match (lower, upper) {
            (Some((lo, _)), Some((hi, _))) if lo <= hi => (HeapFetch::BoundedRange,
                Comparison::Ge, vec![ScalarValue::bigint(lo), ScalarValue::bigint(hi)]),
            (Some((lo, slot)), None) => (HeapFetch::Condition(slot), Comparison::Ge, vec![ScalarValue::bigint(lo)]),
            (None, Some((hi, slot))) => (HeapFetch::Condition(slot), Comparison::Le, vec![ScalarValue::bigint(hi)]),
            _ => continue,
        };
        range = Some((index.oid, TupleSearch { heap: Some(heap), bound, comparison, bitmap: false }));
    }
    Ok(point.or(range))
}

// PostgreSQL binds an untyped string compared with name as text here.
// An explicit name literal has the same boundary only if its converted
// bytes and the comparison agree. Do not strip arbitrary casts or COLLATE.
fn same_predicate(left: &Predicate, right: &Predicate) -> bool {
    fn name_bound(test: &Predicate) -> Option<(&Expr, Comparison, ScalarValue)> {
        let Predicate::Compare {
            left: column @ Expr::Column(ColumnRef::Column(_)), right, operator,
            comparison_type: query::ComparisonType::Text(charset::TextCollation::C),
        } = test else { return None };
        if column.sql_type()?.builtin() != Some(Oid::NAME)
            || !matches!(right.sql_type()?.builtin(), Some(Oid::NAME | Oid::TEXT))
            || !matches!(right.sql_type()?.collation_oid(), Oid::C_COLLATION | Oid::DEFAULT_COLLATION)
        {
            return None;
        }
        match right {
            Expr::Literal(literal) if literal.form == query::LiteralForm::Text => {}
            Expr::Call { function: Function::Cast, sql: None, operands, return_type, .. }
                if return_type.builtin() == Some(Oid::NAME) && matches!(operands.as_ref(),
                    [Expr::Literal(literal)] if literal.form == query::LiteralForm::Text) => {}
            _ => return None,
        }
        let value = crate::select::constant_value(right)?;
        value.as_bytes().ok()??;
        Some((column, optimizer::access::key_comparison(*operator)?, value))
    }
    left == right || name_bound(left).is_some_and(|bound| Some(bound) == name_bound(right))
}

// Query => predicate permits a probe. Only the reverse direction permits
// dropping a clause. Require an identical immutable clause and retain
// every bound, including a strict endpoint normalized by integer_bound.
fn refine_partial(
    access: &Access<'_>, relation: &catalog::Relation, index: Oid, key: &mut TupleSearch,
    filter: &mut Vec<Predicate>, output: &[u64], covering: bool,
) -> error::Result<()> {
    use physical_plan::HeapFetch;
    let target = relation.index_target(index)?;
    if target.predicate.is_none() { return Ok(()); }
    let Some(Expr::Predicate(required)) = access.resolver()?.index_predicate(index)? else { return Ok(()) };
    if !required.is_immutable() { return Ok(()); }
    let Some(position) = filter.iter().position(|term| same_predicate(term, &required)) else { return Ok(()) };
    let Some(HeapFetch::Condition(slot)) = &mut key.heap else { return Ok(()) };
    if *slot == position { return Ok(()); }
    filter.remove(position);
    if *slot > position { *slot -= 1; }
    if covering {
        let mut columns = output.iter().copied().collect::<std::collections::BTreeSet<_>>();
        for test in filter {
            test.for_each_child(|expr| expr.read_columns(&mut columns));
        }
        if target.projected_key(relation.codec(), &columns.into_iter().collect::<Vec<_>>()).is_some() {
            key.heap = Some(HeapFetch::CoveredPrefix);
        }
    }
    Ok(())
}

// A complete partial index can itself supply all qualifying rows. Use
// its analyzed population, not the cardinality of the entire relation.
fn partial_walk(
    access: &Access<'_>, relation: &catalog::Relation, filter: &[Predicate],
    output: &[u64], prefer_index: bool,
) -> error::Result<Option<(Oid, TupleSearch)>> {
    use optimizer::physical_planner::cost;
    let [test] = filter else { return Ok(None) };
    if !test.is_immutable() { return Ok(None); }
    for index in relation.indexes().iter().filter(|index| index.partial) {
        let target = relation.index_target(index.oid)?;
        let Some(key) = target.projected_key(relation.codec(), output) else { continue };
        let resolver = access.resolver()?;
        let Some(Expr::Predicate(required)) = resolver.index_predicate(index.oid)? else { continue };
        if !same_predicate(test, &required) { continue; }
        if !prefer_index {
            let Some(rows) = resolver.estimated_rows(relation.oid())? else { continue };
            let Some(entries) = resolver.estimated_rows(index.oid)? else { continue };
            let width = key.slots().iter().map(|&slot| {
                i64::from(relation.codec().columns()[slot].column_type.sql_type.oid().len_bytes())
            }).sum::<i64>();
            let pages = cost::heap_pages(f64::from(rows), resolver.estimated_payload(relation.oid())?);
            if width <= 0 || cost::index_pages_cost(f64::from(entries), width, access.random_page_cost()) >= pages {
                continue;
            }
        }
        return Ok(Some((index.oid, TupleSearch {
            heap: Some(physical_plan::HeapFetch::CoveredPrefix), bound: Vec::new(),
            comparison: Comparison::Eq, bitmap: false,
        })));
    }
    Ok(None)
}

/// Select a contiguous leading prefix in declared key order. Keep all SQL
/// predicates for recheck, including strict inequalities at either endpoint.
fn clustered_search(
    table: &catalog::Relation, filter: &[Predicate], order: &[u64],
) -> Option<(Oid, TupleSearch)> {
    let oid = table.primary_index_oid()?;
    let codec = table.codec();
    if table.has_descendants() || table.is_partitioned() || table.is_system() { return None; }
    let slots = codec.primary_slots();
    if !slots.iter().map(|&s| codec.columns()[s].id).take(order.len()).eq(order.iter().copied()) {
        return None;
    }
    if slots.iter().take(order.len()).any(|&slot|
        !row_store::KeyFormat::supports_order(&codec.columns()[slot].column_type.sql_type)) {
        return None;
    }
    let mut bound = Vec::new();
    let mut comparison = Comparison::Eq;
    let mut condition = None;
    for &slot in slots {
        let column = &codec.columns()[slot];
        let mut part = None;
        for (position, predicate) in filter.iter().enumerate() {
            let Predicate::Compare { left, right, operator, .. } = predicate else { continue };
            let (var, literal, reversed) = match (left, right) {
                (Expr::Column(ColumnRef::Column(var)), expr) => (var, expr, false),
                (expr, Expr::Column(ColumnRef::Column(var))) => (var, expr, true),
                _ => continue,
            };
            if var.catalog_id() != Some(CatalogColumnId(column.id)) { continue; }
            let ty = &column.column_type.sql_type;
            if !literal.sql_type().is_some_and(|other| other.oid() == ty.oid()
                || other.is_signed_integer() && ty.is_signed_integer()) { continue; }
            let Some(op) = optimizer::access::key_comparison(*operator) else { continue };
            let cmp = match op {
                Comparison::Eq => Comparison::Eq,
                Comparison::Lt | Comparison::Le if !reversed => Comparison::Le,
                Comparison::Gt | Comparison::Ge if reversed => Comparison::Le,
                Comparison::Gt | Comparison::Ge | Comparison::Lt | Comparison::Le => Comparison::Ge,
                _ => continue,
            };
            if cmp != Comparison::Eq && !row_store::KeyFormat::supports_order(ty) { continue; }
            let Some(value) = crate::select::constant_value(literal).filter(|v| !v.is_null()) else { continue };
            part = Some((position, value, cmp));
            if cmp == Comparison::Eq { break; }
        }
        let Some((position, value, cmp)) = part else { break };
        condition.get_or_insert(position);
        bound.push(value);
        comparison = cmp;
        if cmp != Comparison::Eq { break; }
    }
    let heap = match condition {
        Some(position) => physical_plan::HeapFetch::Condition(position),
        None if !order.is_empty() => physical_plan::HeapFetch::Ordered,
        None => return None,
    };
    Some((oid, TupleSearch { heap: Some(heap), bound, comparison, bitmap: false }))
}

// Only normalize the index key. Containment in projections and filters must
// still evaluate its element, even for an empty or unbounded range.
fn range_bound(access: &Access<'_>, expr: &Expr, ty: Oid) -> Option<ScalarValue> {
    use sql_types::postgres::builtins::procedure;

    let constant = |arg: &Expr| {
        let target = arg.try_return_type()?;
        let calendar = target.oid().is_calendar_range()
            || matches!(target.oid(), Oid::DATE | Oid::TIMESTAMP | Oid::TIMESTAMPTZ);
        if !calendar || matches!(arg, Expr::Literal(_) | Expr::Null) {
            return crate::select::constant_value(arg);
        }
        // Interpret calendar text in the execution session. Leave computed
        // dates and timestamps to the executor.
        let Expr::Call { function: Function::Cast, operands, .. } = arg else { return None };
        match &operands[..] {
            [Expr::Null] => Some(ScalarValue::NULL),
            [Expr::Literal(lit)] if matches!(lit.form, query::LiteralForm::Text) => {
                let (_, settings) = access.settings?;
                let text = std::str::from_utf8(&lit.bytes).ok()?;
                crate::temporal::Input::new(settings, access.transaction_micros?)
                    .parse(text, target).ok()
            }
            _ => None,
        }
    };
    let value = match expr {
        Expr::Call { function, operands, .. }
            if matches!(function, Function::RangeConstructor(_))
                || matches!(function, Function::Procedure(p)
                    if procedure::signature(p.oid).is_some_and(|sig| sig.result.is_range())) =>
        {
            let args = operands.iter().map(constant).collect::<Option<Vec<_>>>()?;
            sql_function::construct_range(ty, ty.range_family()?.subtype, &args).ok()?
        }
        _ => constant(expr)?,
    };
    (!value.is_null()).then_some(value)
}

fn range_search(
    access: &Access<'_>, table: &BindingId, filters: &[Predicate], covering: bool,
) -> error::Result<Option<(Oid, TupleSearch)>> {
    let [Predicate::Truth(Expr::Call {function:Function::Procedure(op), operands, ..})] = filters else {
        return Ok(None);
    };
    let [expr, bound] = &operands[..] else {return Ok(None)};
    if !sql_function::RangeProbe::supports(op.oid) { return Ok(None) }
    let Some(ty) = bound.try_return_type().map(|t| t.oid()) else { return Ok(None) };
    if ty.range_family().is_none() || expr.try_return_type().map(|t| t.oid()) != Some(ty) {
        return Ok(None);
    }
    let relation = access.resolve(table)?;
    if relation.has_descendants() || relation.is_partitioned() || relation.is_system() {
        return Ok(None);
    }
    let Some(index) = access.resolver()?.range_index(relation.oid(), expr)? else {return Ok(None)};
    let target = relation.index_target(index)?;
    if target.encoding != row_store::IndexEncoding::Tuple || target.parts.len() != 1
        || target.key_format(0).order != row_store::KeyOrder::default() {return Ok(None)}
    let covered_slot = match target.parts.as_slice() {
        [row_store::KeyPart::Column(slot, _)] if covering => Some(*slot),
        _ => None,
    };
    let Some(value) = range_bound(access, bound, ty) else { return Ok(None) };
    Ok(Some((index, TupleSearch {
        heap: Some(physical_plan::HeapFetch::Range {
            operator: op.oid, ty, predicate: 0, covered_slot,
        }),
        comparison: Comparison::Eq, bound: vec![value], bitmap: false,
    })))
}

pub(super) fn choose(
    access: &Access<'_>,
    table: &BindingId,
    filter: &mut Vec<Predicate>,
    output: Option<&[u64]>,
    order: &[u64],
    bounded: bool,
) -> error::Result<Option<(Oid, TupleSearch)>> {
    // Constraint exclusion can leave a nonpartitioned table with no
    // readable leaf. An index probe needs exactly one.
    if table.is_virtual() || access.binding(table)?.selected.as_ref().is_some_and(Vec::is_empty)
        || access.resolve(table)?.has_row_security() {
        return Ok(None);
    }
    let enabled = |key| access.settings.is_none_or(|(_, settings)| settings.boolean(key));
    if enabled(variables::Key::EnableIndexscan) {
        let relation = access.resolve(table)?;
        // The ordinary signed point/range path can bind prepared parameters
        // without materializing a tuple bound.
        if !relation.codec().compact_primary() || !order.is_empty() || !enabled(variables::Key::EnableSeqscan) {
            if let Some(path) = clustered_search(&relation, filter, order) {
                return Ok(Some(path));
            }
        }
    }
    let bitmap = enabled(variables::Key::EnableBitmapscan);
    let covering = enabled(variables::Key::EnableIndexscan) && enabled(variables::Key::EnableIndexonlyscan);
    if order.is_empty() && enabled(variables::Key::EnableIndexscan) && !enabled(variables::Key::EnableSeqscan) {
        if let Some(path) = range_search(access, table, filter, covering)? {
            return Ok(Some(path));
        }
    }
    if bitmap && !bounded && !filter.is_empty() {
        let relation = access.resolve(table)?;
        if !relation.has_descendants() && !relation.is_partitioned() {
            if let Some(path) = array_bitmap(access, &relation, filter)? {
                // Bitmap scans return heap order. Decline an ordered path
                // and let the caller request an explicit sort.
                return Ok(order.is_empty().then_some(path));
            }
        }
    }
    if !order.is_empty() {
        let relation = access.resolve(table)?;
        if !enabled(variables::Key::EnableIndexscan) || relation.has_descendants() || relation.is_partitioned()
        {
            return Ok(None);
        }
        let codec = relation.codec();
        for index in relation.indexes().iter().filter(|index| !index.partial) {
            let target = relation.index_target(index.oid)?;
            // An ordered scan can stop after the requested prefix.
            // Compact unique keys omit NULLs and cannot supply every row.
            if bounded || !filter.is_empty() {
                let matches = match target.encoding {
                    row_store::IndexEncoding::Signed => !target.unique && order == [target.column],
                    row_store::IndexEncoding::Tuple => target.parts.iter().take(order.len()).map(|part| {
                        if let row_store::KeyPart::Column(slot, format) = part {
                            if format.order == Default::default()
                                && row_store::KeyFormat::supports_order(&codec.columns()[*slot].column_type.sql_type)
                            {
                                return Some(codec.columns()[*slot].id);
                            }
                        }
                        None
                    }).eq(order.iter().copied().map(Some)),
                    _ => false,
                };
                if matches {
                    return Ok(Some((index.oid, TupleSearch {
                        heap: Some(physical_plan::HeapFetch::Ordered),
                        bound: Vec::new(), comparison: Comparison::Eq, bitmap: false,
                    })));
                }
                continue;
            }
            if !covering || enabled(variables::Key::EnableSeqscan) { continue; }
            let Some(key) = target.covering_key(codec) else { continue };
            if key.slots().iter().map(|&slot| codec.columns()[slot].id).take(order.len()).eq(order.iter().copied()) {
                return Ok(Some((index.oid, TupleSearch {
                    heap: None, bound: Vec::new(), comparison: Comparison::Eq, bitmap: false,
                })));
            }
        }
        return Ok(None);
    }
    if enabled(variables::Key::EnableIndexscan) {
        let relation = access.resolve(table)?;
        if !relation.has_descendants() && !relation.is_partitioned() {
            for (slot, predicate) in filter.iter().enumerate() {
                if let Some((column, bound)) = name_bound(predicate) {
                    for index in relation.indexes().iter().filter(|i| !i.partial && i.column == column) {
                        if relation.index_target(index.oid)?.encoding == row_store::IndexEncoding::NamePrefix {
                            return Ok(Some((index.oid, TupleSearch {
                                heap: Some(physical_plan::HeapFetch::NamePrefix(slot)), bound,
                                comparison: Comparison::Eq, bitmap: false,
                            })));
                        }
                    }
                }
                let Predicate::Compare { left, right, operator, .. } = predicate else { continue };
                if optimizer::access::key_comparison(*operator) != Some(Comparison::Eq) { continue; }
                let Some((column, value)) = fixed_char_bound(left, right)
                    .or_else(|| fixed_char_bound(right, left)) else { continue };
                for index in relation.indexes().iter().filter(|i| !i.partial && i.column == column) {
                    let target = relation.index_target(index.oid)?;
                    if target.unique && default_prefix(target, relation.codec(), column) {
                        return Ok(Some((index.oid, TupleSearch {
                            heap: Some(physical_plan::HeapFetch::Condition(slot)), bound: vec![value],
                            comparison: Comparison::Eq, bitmap: false,
                        })));
                    }
                }
            }
        }
    }
    if !enabled(variables::Key::EnableSeqscan) && enabled(variables::Key::EnableIndexscan) {
        let relation = access.resolve(table)?;
        if !relation.has_descendants() && !relation.is_partitioned() {
            // Tuple scans use inclusive bounds. Leave the original predicates
            // in place to recheck strict comparisons and any opposite bound.
            for (slot, predicate) in filter.iter().enumerate() {
                let Predicate::Compare { left, right, operator, .. } = predicate else { continue };
                let Some(op) = optimizer::access::key_comparison(*operator) else { continue };
                let (var, value, reversed) = match (left, right) {
                    (Expr::Column(ColumnRef::Column(var)), expr) => (var, expr, false),
                    (expr, Expr::Column(ColumnRef::Column(var))) => (var, expr, true),
                    _ => continue,
                };
                let Some(ty) = var.column_type.sql_type.builtin().filter(|t| row_store::integer_array(*t))
                    else { continue };
                if value.sql_type().and_then(|v| v.builtin()) != Some(ty) { continue; }
                let Some(column) = var.catalog_id() else { continue };
                let comparison = match op {
                    Comparison::Eq => Comparison::Eq,
                    Comparison::Lt | Comparison::Le if !reversed => Comparison::Le,
                    Comparison::Gt | Comparison::Ge if reversed => Comparison::Le,
                    Comparison::Lt | Comparison::Le | Comparison::Gt | Comparison::Ge => Comparison::Ge,
                    _ => continue,
                };
                for index in relation.indexes().iter().filter(|i| !i.partial && i.column == column.0) {
                    let target = relation.index_target(index.oid)?;
                    if !default_prefix(target, relation.codec(), column.0) { continue; }
                    let Some(constant) = crate::select::constant_value(value).filter(|v| !v.is_null())
                        else { continue };
                    return Ok(Some((index.oid, TupleSearch {
                        heap: Some(physical_plan::HeapFetch::Condition(slot)),
                        bound: vec![constant], comparison, bitmap: false,
                    })));
                }
            }
            let resolver = access.resolver()?;
            // Tuple indexes store the full C-collated text, including the
            // empty string. Expression indexes still need the original row.
            for (slot, predicate) in filter.iter().enumerate() {
                let Some((expr, bound)) = text_equality(predicate) else { continue };
                if let (Some(oid), Expr::Column(ColumnRef::Column(var))) =
                    (relation.primary_index_oid(), expr)
                {
                    let codec = relation.codec();
                    if var.catalog_id() == Some(CatalogColumnId(codec.columns()[codec.primary_slot()].id)) {
                        return Ok(Some((oid, TupleSearch {
                            heap: (!covering).then_some(physical_plan::HeapFetch::Condition(slot)),
                            bound: vec![bound], comparison: Comparison::Eq, bitmap: false,
                        })));
                    }
                }
                for index in relation.indexes().iter().filter(|i| !i.partial) {
                    let target = relation.index_target(index.oid)?;
                    if target.encoding != row_store::IndexEncoding::Tuple
                        || !resolver.single_index_key_matches(index.oid, expr)? { continue; }
                    let covered = covering && target.covering_key(relation.codec()).is_some();
                    return Ok(Some((index.oid, TupleSearch {
                        heap: (!covered).then_some(physical_plan::HeapFetch::Condition(slot)),
                        bound: vec![bound], comparison: Comparison::Eq, bitmap: false,
                    })));
                }
            }
        }
    }
    if enabled(variables::Key::EnableIndexscan) && !filter.is_empty() {
        let relation = access.resolve(table)?;
        if !relation.has_descendants() && !relation.is_partitioned() {
            let prefer_index = !enabled(variables::Key::EnableSeqscan);
            if output.is_some() {
                if let Some(path) = boolean::probe(access, &relation, filter, prefer_index)? {
                    return Ok(Some(path));
                }
            }
            if let Some((index, mut key)) = integer_tuple_search(access, &relation, filter, prefer_index)? {
                if let Some(output) = output {
                    refine_partial(access, &relation, index, &mut key, filter, output, covering)?;
                }
                return Ok(Some((index, key)));
            }
            if let Some(output) = output.filter(|_| covering) {
                if let Some(path) = partial_walk(access, &relation, filter, output, prefer_index)? {
                    filter.clear();
                    return Ok(Some(path));
                }
            }
        }
    }
    if !bitmap && !covering {
        return Ok(None);
    }
    if bitmap && !filter.is_empty() {
        let relation = access.resolve(table)?;
        if !relation.has_descendants() && !relation.is_partitioned() {
            if !enabled(variables::Key::EnableIndexscan) && !bounded
                && relation.indexes().iter().any(|index| index.partial)
            {
                let prefer_index = !enabled(variables::Key::EnableSeqscan);
                if let Some((index, mut key)) = integer_tuple_search(access, &relation, filter, prefer_index)? {
                    let target = relation.index_target(index)?;
                    if target.predicate.is_some() && key.comparison == Comparison::Eq
                        && default_prefix(target, relation.codec(), target.column)
                    {
                        // Tuple point scans produce locators. Keep the entire
                        // original filter for the heap recheck, even on a hit.
                        use physical_plan::HeapFetch;
                        let recheck = match access.resolver()?.index_predicate(index)? {
                            Some(Expr::Predicate(required)) =>
                                filter.iter().position(|test| same_predicate(test, &required)),
                            _ => None,
                        };
                        key.heap = Some(recheck.map_or(HeapFetch::BitmapPoints, |predicate| {
                            HeapFetch::BitmapRecheck { predicate, points: true }
                        }));
                        key.bitmap = true;
                        return Ok(Some((index, key)));
                    }
                }
            }
            if let Some(path) = signed_bitmap(access, &relation, filter)? {
                return Ok(Some(path));
            }
        }
    }
    let candidate = if bitmap && filter.len() == 1 { bitmap_probe(&filter[0]) } else { None };
    if let Some(probe) = candidate {
        let binding = access.binding(table)?;
        let mut leaves = binding.leaves();
        if let (Some((_, leaf)), None) = (leaves.next(), leaves.next()) {
            let column = leaf.leaf_ids(&[probe.column.0])?[0];
            for index in leaf.indexes().iter().filter(|i| !i.partial && i.column == column) {
                let encoding = leaf.index_target(index.oid)?.encoding;
                if matches!((encoding, probe.array),
                    (row_store::IndexEncoding::IntArray, true)
                    | (row_store::IndexEncoding::TextPrefix, false))
                {
                    return Ok(Some((index.oid, TupleSearch {
                        heap: Some(physical_plan::HeapFetch::BitmapRecheck { predicate: 0, points: false }),
                        bound: vec![probe.bound], comparison: Comparison::Eq, bitmap: true,
                    })));
                }
            }
        }
    }
    if bitmap && filter.iter().any(|p| matches!(p, Predicate::Like { .. })) {
        let relation = access.resolve(table)?;
        if !relation.has_descendants() && !relation.is_partitioned() {
            for index in relation.indexes().iter().filter(|i| !i.partial) {
                let target = relation.index_target(index.oid)?;
                if target.encoding != row_store::IndexEncoding::Trigram { continue; }
                let Some(collation) = target.key_collation(0) else { continue };
                if let Some((slot, hash)) = trigram_probe(access.resolver()?, index, collation, filter)? {
                    return Ok(Some((index.oid, TupleSearch {
                        heap: Some(physical_plan::HeapFetch::BitmapRecheck { predicate: slot, points: false }),
                        bound: vec![ScalarValue::integer(hash)],
                        comparison: Comparison::Eq,
                        bitmap: true,
                    })));
                }
            }
        }
    }
    if bitmap && filter.iter().any(|p| path_probe(p).is_some()) {
        let relation = access.resolve(table)?;
        if !relation.has_descendants() && !relation.is_partitioned() {
            for index in relation.indexes().iter().filter(|i| !i.partial) {
                let encoding = relation.index_target(index.oid)?.encoding;
                if let Some((slot, bound)) = jsonb_probe(access.resolver()?, index, encoding, filter)? {
                    return Ok(Some((index.oid, TupleSearch {
                        heap: Some(physical_plan::HeapFetch::BitmapRecheck { predicate: slot, points: false }),
                        bound: vec![bound],
                        comparison: Comparison::Eq,
                        bitmap: true,
                    })));
                }
            }
        }
    }
    let row = match filter.as_slice() {
        [Predicate::Compare {
            left:
                Expr::Call {
                    function: Function::Record,
                    operands: fields,
                    ..
                },
            right:
                Expr::Call {
                    function: Function::Record,
                    operands: values,
                    ..
                },
            operator,
            ..
        }] if fields.len() == values.len() => match optimizer::access::key_comparison(*operator) {
            Some(operation @ (Comparison::Lt | Comparison::Le | Comparison::Gt | Comparison::Ge)) =>
                Some((fields, values, operation)),
            _ => None,
        },
        _ => None,
    };
    if row.is_none()
        && (filter.len() < 2
            || !filter.iter().all(|p| {
                matches!(
                    p,
                    Predicate::Compare { operator, .. }
                        if optimizer::access::key_comparison(*operator) == Some(Comparison::Eq)
                )
            }))
    {
        return Ok(None);
    }
    let relation = access.resolve(table)?;
    if relation.has_descendants() || relation.is_partitioned() {
        return Ok(None);
    }
    let prefer_index = access.settings.is_some_and(|(_, settings)| {
        matches!(
            settings.get(variables::Key::EnableSeqscan),
            Some(variables::Value::Bool(false))
        )
    });
    let codec = relation.codec();
    let matches = |expr: &Expr, slot: usize| {
        matches!(expr, Expr::Column(ColumnRef::Column(var))
        if var.catalog_id() == Some(CatalogColumnId(codec.columns()[slot].id)))
    };
    let row_bound = |slots: &[usize]| {
        if let Some((fields, values, op)) = row {
            let mut bound = Vec::new();
            for ((field, value), &slot) in fields.iter().zip(values.iter()).zip(slots) {
                if !matches(field, slot) {
                    break;
                }
                let Expr::SignedInteger { value, .. } = value else {
                    break;
                };
                if !codec.columns()[slot]
                    .column_type
                    .sql_type
                    .is_signed_integer()
                {
                    break;
                }
                bound.push(ScalarValue::bigint(*value));
            }
            if bound.len() < 2 { return None; }
            let comparison = match op {
                Comparison::Lt | Comparison::Le => Comparison::Le,
                _ => Comparison::Ge,
            };
            return Some(TupleSearch {
                heap: None, bound, comparison, bitmap: bitmap && (!prefer_index || !covering),
            });
        }
        None
    };
    if let Some(oid) = relation.primary_index_oid().filter(|_| enabled(variables::Key::EnableIndexscan)) {
        if let Some(mut search) = row_bound(codec.primary_slots()) {
            search.bitmap = false;
            search.heap = Some(physical_plan::HeapFetch::Condition(0));
            return Ok(Some((oid, search)));
        }
    }
    for index in relation.indexes().iter().filter(|i| !i.partial) {
        let target = relation.index_target(index.oid)?;
        let Some(key) = target.covering_key(codec) else { continue };
        let slots = key.slots();
        if let Some(search) = row_bound(slots) {
            return Ok(Some((index.oid, search)));
        }
        if filter.len() != slots.len() {
            continue;
        }
        let bound = slots
            .iter()
            .map(|&slot| {
                let ty = &codec.columns()[slot].column_type.sql_type;
                filter.iter().find_map(|p| {
                    let Predicate::Compare { left, right, .. } = p else {
                        return None;
                    };
                    if !matches(left, slot) {
                        return None;
                    }
                    match right {
                        Expr::SignedInteger { value, .. } if ty.is_signed_integer() => {
                            Some(ScalarValue::bigint(*value))
                        }
                        Expr::Literal(lit)
                            if ty.builtin() == Some(sql_types::Oid::NAME)
                                && matches!(lit.form, query::LiteralForm::Text) =>
                        {
                            ScalarValue::from_bytes(ty, &lit.bytes).ok()
                        }
                        _ => None,
                    }
                })
            })
            .collect::<Option<Vec<_>>>();
        if let Some(bound) = bound {
            return Ok(Some((
                index.oid,
                TupleSearch {
                    heap: None,
                    bound,
                    comparison: Comparison::Eq,
                    bitmap: !covering,
                },
            )));
        }
    }
    Ok(None)
}

/// A bound on one literal trigram is lossy. Match the entire subject,
/// including its function and arguments, and leave the LIKE filter intact.
fn trigram_probe(
    resolver: catalog::Resolver<'_, '_>,
    index: &catalog::IndexDescriptor,
    collation: Oid,
    predicates: &[Predicate],
) -> error::Result<Option<(usize, i32)>> {
    for (slot, predicate) in predicates.iter().enumerate() {
        let Predicate::Like { operands: args @ [subject, pattern, escape], .. } = predicate else {
            continue;
        };
        if query::input_collation(&args[..2]) != Some(collation) { continue; }
        let text = |value| crate::select::constant_value(value)?.into_bytes().ok();
        let (Some(pattern), Some(escape)) = (text(pattern), text(escape)) else { continue };
        let (Ok(pattern), Ok(escape)) = (std::str::from_utf8(&pattern), std::str::from_utf8(&escape)) else { continue };
        let Some(hash) = row_store::like_trigram(pattern, escape, collation) else { continue };
        let matches = match subject {
            Expr::Column(ColumnRef::Column(var)) => var.catalog_id() == Some(CatalogColumnId(index.column)),
            _ if index.column == 0 => resolver.index_keys_match(index.oid, &[], std::slice::from_ref(subject))?,
            _ => false,
        };
        if matches {
            return Ok(Some((slot, hash)));
        }
    }
    Ok(None)
}

struct BitmapProbe {
    column: CatalogColumnId,
    array: bool,
    bound: ScalarValue,
}

fn bitmap_probe(predicate: &Predicate) -> Option<BitmapProbe> {
    use sql_types::postgres::builtins::procedure;
    let (field, query, array) = match predicate {
        Predicate::Compare { operator, left, right, .. }
            if optimizer::access::key_comparison(*operator) == Some(Comparison::Eq)
                && left.try_return_type()?.oid() == Oid::TEXT => (left, right, false),
        Predicate::Truth(Expr::Call { function: Function::Procedure(p), operands, .. })
            if p.oid == procedure::ARRAYCONTAINS => {
                let [field, value] = &operands[..] else { return None };
                if field.try_return_type()?.oid() != Oid::INT4_ARRAY {
                    return None;
                }
                (field, value, true)
            }
        _ => return None,
    };
    let Expr::Column(ColumnRef::Column(var)) = field else { return None };
    let value = crate::select::constant_value(query)?;
    let text = std::str::from_utf8(value.as_bytes().ok()??).ok()?;
    // Containment implies membership of every non-null search element.
    // One posting list suffices when the executor rechecks containment.
    let bound = if array {
        let items = sql_types::postgres::Array::parse(text, Oid::INT4_ARRAY)?;
        ScalarValue::integer(items.elements.iter().flatten().next()?.parse().ok()?)
    } else {
        value
    };
    Some(BitmapProbe { column: var.catalog_id()?, array, bound })
}

struct PathProbe<'a> {
    field: &'a Expr,
    document: String,
    operator: &'static str,
}

fn path_probe(predicate: &Predicate) -> Option<PathProbe<'_>> {
    use sql_types::postgres::builtins::procedure;
    let Predicate::Truth(Expr::Call { function: query::Function::Procedure(function), operands, .. }) = predicate else {
        return None;
    };
    let [a, b] = &operands[..] else { return None };
    let (field, query, operator) = match function.oid {
        procedure::JSONB_CONTAINS => (a, b, "@>"),
        procedure::JSONB_CONTAINED => (b, a, "@>"),
        procedure::JSONB_EXISTS => (a, b, "?"),
        procedure::JSONB_PATH_EXISTS_OPR => (a, b, "@?"),
        procedure::JSONB_PATH_MATCH_OPR => (a, b, "@@"),
        _ => return None,
    };
    let bytes = crate::select::constant_value(query)?.into_bytes().ok()?;
    Some(PathProbe {
        field,
        document: std::str::from_utf8(&bytes).ok()?.to_owned(),
        operator,
    })
}

impl PathProbe<'_> {
    fn bound(&self, encoding: row_store::IndexEncoding) -> Option<ScalarValue> {
        use row_store::IndexEncoding;
        let derived;
        let required = match self.operator {
            "@?" | "@@" => {
                derived = json::postgres::jsonpath::required_document(&self.document, self.operator == "@?")?;
                &derived
            }
            "?" if encoding == IndexEncoding::JsonbOps => {
                return Some(ScalarValue::binary(serde_json::to_vec(&self.document).ok()?.into()));
            }
            "@>" => &self.document,
            _ => return None,
        };
        // A single necessary entry bounds the scan. Recheck the full predicate
        // against the heap tuple to enforce structure and all other clauses.
        match encoding {
            IndexEncoding::JsonbPath => json::postgres::path_keys(required).ok()?.into_iter().next().map(ScalarValue::integer),
            IndexEncoding::JsonbOps => json::postgres::entries(required).ok()?.into_iter().next()
                .map(|entry| ScalarValue::binary(entry.into_bytes().into())),
            _ => None,
        }
    }
}

fn jsonb_probe(
    resolver: catalog::Resolver<'_, '_>,
    index: &catalog::IndexDescriptor,
    encoding: row_store::IndexEncoding,
    predicates: &[Predicate],
) -> error::Result<Option<(usize, ScalarValue)>> {
    if !matches!(encoding, row_store::IndexEncoding::JsonbPath | row_store::IndexEncoding::JsonbOps) {
        return Ok(None);
    }
    for (slot, predicate) in predicates.iter().enumerate() {
        let Some(probe) = path_probe(predicate) else { continue };
        let matches = match probe.field {
            Expr::Column(ColumnRef::Column(var)) => var.catalog_id() == Some(CatalogColumnId(index.column)),
            field if index.column == 0 => resolver.index_keys_match(index.oid, &[], std::slice::from_ref(field))?,
            _ => false,
        };
        if matches {
            if let Some(bound) = probe.bound(encoding) {
                return Ok(Some((slot, bound)));
            }
        }
    }
    Ok(None)
}

/// Match a single int4 key against a constant ANY array. For a monotone
/// comparison its extreme non-null element defines the exact WHERE range.
fn array_range(test: &Predicate) -> Option<(u64, Comparison, Vec<i64>)> {
    let Predicate::Truth(Expr::Call {
        function, operands, ..
    }) = test
    else {
        return None;
    };
    let [a, b] = operands.as_ref() else {
        return None;
    };
    let (field, array, op) = match function {
        Function::ArrayMember => (b, a, Comparison::Eq),
        Function::ArrayComparison {
            procedure,
            all: false,
        } => (
            a,
            b,
            optimizer::access::key_comparison(query::ComparisonOperator::Catalog(*procedure))?,
        ),
        _ => return None,
    };
    let Expr::Column(ColumnRef::Column(v)) = field else {
        return None;
    };
    if v.column_type.sql_type.builtin() != Some(Oid::INT4) {
        return None;
    }
    let Expr::Call {
        function: Function::ArrayConstructor,
        operands: values,
        ..
    } = array
    else {
        return None;
    };
    let values = values
        .iter()
        .map(|value| match value {
            Expr::SignedInteger { value, .. } => i32::try_from(*value).ok().map(i64::from),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    Some((v.catalog_id()?.0, op, values))
}

/// Both the partial predicate and any ordered bound are enforced by the
/// scan. Decline the path if even one local condition would be lost.
pub(super) fn partial_join(
    access: &Access<'_>,
    table: &BindingId,
    key: u64,
    filters: &[Predicate],
) -> error::Result<Option<(Oid, physical_plan::IndexSearch)>> {
    use physical_plan::{HeapFetch, IndexSearch};
    use row_store::{IndexEncoding, KeyPart};
    if table.is_virtual() || filters.is_empty() || filters.len() > 2 {
        return Ok(None);
    }
    let relation = access.resolve(table)?;
    if relation.has_descendants()
        || relation.has_row_security()
        || relation.is_partitioned()
        || relation.codec().has_virtual_columns()
    {
        return Ok(None);
    }
    let resolver = access.resolver()?;
    for index in relation.indexes().iter().filter(|i| i.partial) {
        let target = relation.index_target(index.oid)?;
        let signed = match (target.encoding, target.parts.as_slice()) {
            (IndexEncoding::Signed, []) if target.column == key && !target.unique => true,
            (IndexEncoding::Tuple, [KeyPart::Column(slot, format)])
                if format.order == Default::default()
                    && relation
                        .codec()
                        .columns()
                        .get(*slot)
                        .is_some_and(|c| c.id == key) =>
            {
                false
            }
            _ => continue,
        };
        let Some(Expr::Predicate(required)) = resolver.index_predicate(index.oid)? else {
            continue;
        };
        let Some(pos) = filters.iter().position(|p| p == &*required) else {
            continue;
        };
        let mut search = TupleSearch {
            bound: Vec::new(),
            heap: Some(HeapFetch::Ordered),
            comparison: Comparison::Eq,
            bitmap: false,
        };
        if filters.len() == 2 {
            let Some((column, op, values)) = array_range(&filters[1 - pos]) else {
                continue;
            };
            if column != key || values.is_empty() {
                continue;
            }
            let extreme = match op {
                Comparison::Eq if values.len() == 1 => values[0],
                Comparison::Ge => *values.iter().min().unwrap(),
                Comparison::Le => *values.iter().max().unwrap(),
                _ => continue,
            };
            let value = ScalarValue::bigint(extreme);
            if signed {
                let key = match op {
                    Comparison::Eq => IndexSearch::Point(value),
                    Comparison::Ge => IndexSearch::SignedRange {
                        lower: extreme,
                        upper: i64::MAX,
                    },
                    Comparison::Le => IndexSearch::SignedRange {
                        lower: i64::MIN,
                        upper: extreme,
                    },
                    _ => unreachable!(),
                };
                return Ok(Some((index.oid, key)));
            }
            search.bound.push(value);
            search.comparison = op;
        }
        return Ok(Some((index.oid, IndexSearch::Tuple(search))));
    }
    Ok(None)
}
