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

//! Bind the scans of an inner equijoin for an INSTEAD OF trigger.
use super::{Access, Privileges, Relation};
use catalog::{Oid, ResolvedRelation};
use error::Result;
use query::{ColumnRef, Expr, Predicate, RangeTableEntry, Source};

pub(crate) struct JoinedView {
    pub left: Relation,
    pub right: Relation,
    pub inherited: bool,
    pub keys: [usize; 2],
    pub columns: Vec<(usize, usize)>,
    pub filter: Option<std::sync::Arc<physical_expr::PhysicalExpr>>,
}

impl JoinedView {
    // Only move a built-in comparison with a constant below the inner join.
    // Keep the original qualification for the mutation's recheck.
    pub fn push_filter(&mut self, predicates: &[Predicate]) -> Result<()> {
        let [test @ Predicate::Compare { operator, left, right, .. }] = predicates else { return Ok(()) };
        if optimizer::access::key_comparison(*operator).is_none() || crate::select::constant_value(right).is_none() {
            return Ok(());
        }
        let Some((0, id)) = column(left) else { return Ok(()) };
        let Some(&(0, slot)) = self.columns.get((id as usize).wrapping_sub(1)) else { return Ok(()) };
        let ids = self.left.codec().columns().iter().map(|c| c.id).collect::<Vec<_>>();
        let mut test = test.clone();
        if let Predicate::Compare { left: Expr::Column(ColumnRef::Column(var)), .. } = &mut test {
            var.identity = query::ColumnIdentity::Catalog(query::CatalogColumnId(ids[slot]));
            self.filter = Some(plan_builder::build_row_expression(&Expr::Predicate(Box::new(test)), &ids)?);
        }
        Ok(())
    }
}

fn column(expr: &Expr) -> Option<(usize, u64)> {
    let Expr::Column(ColumnRef::Column(var)) = expr else { return None };
    Some((var.relation.0, var.catalog_id()?.0))
}

impl Access<'_> {
    pub(super) fn joined_view(&self, view: &ResolvedRelation<'_, '_>) -> Result<Option<Box<JoinedView>>> {
        let query = view.view_query()?;
        let [RangeTableEntry::Table(a), RangeTableEntry::Table(b)] = query.relations.as_slice()
            else { return Ok(None) };
        let Some(Source::Join { kind: query::JoinKind::Inner, conditions, .. }) = query.sources.single_root()
            else { return Ok(None) };
        if query.options.distinct || !query.filter.is_empty() || query.grouping.is_some() || query.limit.is_some()
            || !query.order.is_empty() || !query.having.is_empty() || query.set.is_some() || a.id == b.id
            || a.alias.is_some() || b.alias.is_some() || a.sampling.is_some() || b.sampling.is_some() {
            return Ok(None);
        }
        let [Predicate::Compare { operator, left, right, .. }] = conditions.as_slice() else { return Ok(None) };
        if optimizer::access::key_comparison(*operator) != Some(query::Comparison::Eq) { return Ok(None); }
        let (first, second) = match (column(left), column(right)) {
            (Some((0, x)), Some((1, y))) | (Some((1, y)), Some((0, x))) => (x, y),
            _ => return Ok(None),
        };
        let Some(fields) = query.projection.iter().map(|t| column(&t.expression)).collect::<Option<Vec<_>>>()
            else { return Ok(None) };
        let resolver = self.resolver()?;
        let open = |r: &query::RelationRef<'_>| -> Result<_> {
            use engine::ObjectLockMode::AccessShare;
            let name = catalog::TableName { schema: std::str::from_utf8(&r.schema)?, table: std::str::from_utf8(&r.name)? };
            self.locked_relation(name, AccessShare, false, |relation| {
                if relation.oid() != r.id || relation.revision()? != r.version {
                    return Err(catalog::Error::Transaction(error::transaction::Failure::StaleSchema).into());
                }
                if relation.is_view() || relation.is_system() || relation.is_partitioned_table() || relation.has_ordinary_children()? {
                    return Ok(None);
                }
                let actor = self.actor()?;
                relation.authorize(actor, Some(view.oid()), Privileges::SELECT)?;
                let policy = relation.policy_actor(actor, Some(view.oid()))?;
                let table = resolver.secure_rows(relation.open_for_data(resolver)?, policy, self.row_security())?;
                Ok(Some((table, relation.inheritance_target() && !r.only)))
            }).map(|result| result.flatten())
        };
        let Some((left, inherited)) = open(a)? else { return Ok(None) };
        let Some((right, _)) = open(b)? else { return Ok(None) };
        let tables = [&left, &right];
        let slot = |i: usize, id: u64| tables.get(i)?.codec().columns().iter().position(|c| c.id == id);
        let (Some(x), Some(y)) = (slot(0, first), slot(1, second)) else { return Ok(None) };
        let ty = &left.codec().columns()[x].column_type.sql_type;
        if *ty != right.codec().columns()[y].column_type.sql_type
            || !(ty.is_signed_integer() || ty.oid() == Oid::TEXT) { return Ok(None); }
        let Some(columns) = fields.into_iter().map(|(i, id)| Some((i, slot(i, id)?))).collect::<Option<Vec<_>>>()
            else { return Ok(None) };
        Ok(Some(Box::new(JoinedView { left, right, inherited, keys: [x, y], columns, filter: None })))
    }
}
