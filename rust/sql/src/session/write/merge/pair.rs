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

//! Join two ordinary relations once before applying MERGE actions. A match
//! on the ON key excludes both rows from the unmatched arms even when no
//! WHEN predicate succeeds.
use super::{Access, Candidate, ExecContext, ScalarValue};
use crate::{rows::BindingId, write::ModifyTarget, CompiledWrite, WriteKind};
use catalog::Relation;
use error::Result;
use query::{ColumnRef, Expr, Predicate};
use std::sync::Arc;

type Program = Arc<scalar::PhysicalExpr>;

#[derive(Clone, Copy, PartialEq)]
enum Category {
    Matched,
    TargetOnly,
    SourceOnly,
}

pub(in crate::session) struct Side {
    pub table: Relation,
    pub alias: Vec<u8>,
    pub key: usize,
}

struct Branch {
    category: Category,
    guards: Vec<Program>,
    fields: Vec<Program>,
    locator: bool,
}

pub(in crate::session::write) struct Arm {
    target: Side,
    source: Side,
    branch: Branch,
}

impl Arm {
    pub(in crate::session::write) fn bind(
        access: &Access<'_>,
        q: &query::Query<'_>,
        target: &CompiledWrite<BindingId>,
        missing_source: bool,
        key_width: usize,
    ) -> Option<Self> {
        if !target.views.is_empty()
            || !q.subqueries.is_empty()
            || !q.common_tables.is_empty()
            || q.relations.len() != 2
            || q.grouping.is_some()
            || q.lock.is_some()
        {
            return None;
        }
        let ModifyTarget::Table(id) = &target.table else {
            return None;
        };
        let insert = matches!(target.kind, WriteKind::Insert);
        let t = usize::from(insert);
        let s = 1 - t;
        let table = access.resolve(id).ok()?;
        let reference = q.relations[s].named_table()?;
        if reference.sampling.is_some()
            || reference.snapshot.is_some()
            || reference.partitions.is_some()
            || table.oid() != q.relations[t].named_table()?.id
        {
            return None;
        }
        let other = access
            .resolver()
            .ok()?
            .stored_relation(reference)
            .ok()?
            .open_for_scan()
            .ok()?;
        if [&table, &other].iter().any(|r| {
            r.is_partitioned()
                || r.has_descendants()
                || r.has_row_security()
                || r.is_system()
                || !r.virtual_columns().is_empty()
                || r.leaf().is_err()
        }) {
            return None;
        }
        let joins = q.sources.nodes.iter().flat_map(|(_, n)| match n {
            query::Source::Join { conditions, .. } => conditions.as_slice(),
            _ => &[],
        });
        let (left, right) = joins.chain(&q.filter).find_map(|p| {
            let Predicate::Compare {
                left: Expr::Column(ColumnRef::Column(a)),
                right: Expr::Column(ColumnRef::Column(b)),
                operator,
                ..
            } = p
            else {
                return None;
            };
            if codegen::key_comparison(*operator) != Some(query::Comparison::Eq)
                || a.relation == b.relation
            {
                return None;
            }
            if a.column_type.sql_type.builtin() != Some(sql_types::Oid::INT4)
                || b.column_type.sql_type.builtin() != Some(sql_types::Oid::INT4)
            {
                return None;
            }
            Some(if a.relation.0 == t { (a, b) } else { (b, a) })
        })?;
        let slot = |r: &Relation, v: &query::Var| {
            let id = v.catalog_id()?.0;
            r.codec().columns().iter().position(|c| c.id == id)
        };
        let width = table.codec().columns().len();
        let layout = vec![0; width + other.codec().columns().len()];
        let compile = |mut expr: Expr| {
            if !expr.is_immutable() || expr.references_outer() {
                return None;
            }
            let mut valid = true;
            expr.substitute_columns(&mut |mut var, level| {
                let pos = if var.relation.0 == t {
                    slot(&table, &var)
                } else {
                    slot(&other, &var).map(|i| i + width)
                };
                let Some(pos) = pos.filter(|_| level == 0) else {
                    valid = false;
                    return None;
                };
                var.identity = query::ColumnIdentity::Output(query::OutputOrdinal(pos));
                var.relation = query::RelationIndex(0);
                Some(Expr::Column(ColumnRef::Column(var)))
            });
            if !valid {
                return None;
            }
            codegen::row_expression(&expr, &layout).ok()
        };
        let category = if insert {
            Category::SourceOnly
        } else if missing_source {
            Category::TargetOnly
        } else {
            Category::Matched
        };
        let locator = key_width == 1 && crate::rows::heap_locator(&table).is_some();
        let guards = q
            .filter
            .iter()
            .map(|p| compile(Expr::Predicate(Box::new(p.clone()))))
            .collect::<Option<_>>()?;
        let fields = q
            .projection
            .iter()
            .skip(usize::from(locator))
            .map(|entry| compile(entry.expression.clone()))
            .collect::<Option<_>>()?;
        Some(Self {
            target: Side {
                key: slot(&table, left)?,
                alias: q.relations[t].visible_name().to_vec(),
                table,
            },
            source: Side {
                key: slot(&other, right)?,
                alias: q.relations[s].visible_name().to_vec(),
                table: other,
            },
            branch: Branch {
                category,
                guards,
                fields,
                locator,
            },
        })
    }
}

#[derive(Default)]
pub(in crate::session) struct JoinStats {
    pub inputs: [Option<(usize, usize)>; 2],
    pub joined: u64,
    pub inserted: u64,
    pub updated: u64,
    pub deleted: u64,
    pub returned: usize,
}

pub(in crate::session) struct PairJoin {
    pub stats: JoinStats,
    pub target: Side,
    pub source: Side,
    pub hash: bool,
    pub source_outer: bool,
    pub preserve_outer: bool,
    pub preserve_inner: bool,
    branches: Vec<Branch>,
}

impl PairJoin {
    pub(super) fn plan(access: &Access<'_>, arms: Vec<Arm>) -> Result<Option<Self>> {
        let resolver = access.resolver()?;
        let mut arms = arms.into_iter();
        let Some(Arm {
            target,
            source,
            branch,
        }) = arms.next()
        else {
            return Ok(None);
        };
        let mut branches = vec![branch];
        for arm in arms {
            if (
                target.table.oid(),
                target.key,
                source.table.oid(),
                source.key,
            ) != (
                arm.target.table.oid(),
                arm.target.key,
                arm.source.table.oid(),
                arm.source.key,
            ) {
                return Ok(None);
            }
            branches.push(arm.branch);
        }
        let keep_target = branches.iter().any(|a| a.category == Category::TargetOnly);
        let keep_source = branches.iter().any(|a| a.category == Category::SourceOnly);
        let enabled = |key| {
            access
                .settings
                .is_none_or(|(_, settings)| settings.boolean(key))
        };
        let merge = enabled(variables::Key::EnableMergejoin);
        let hash = enabled(variables::Key::EnableHashjoin);
        if !merge && !hash {
            return Ok(None);
        }
        let target_rows = resolver.estimated_rows(target.table.oid())?;
        let source_rows = resolver.estimated_rows(source.table.oid())?;
        // Prefer a small, measured build side. With no stats, sort both
        // inputs for duplicate groups and keep the preserved input outer.
        let hash = hash && (!merge || target_rows.is_some() || source_rows.is_some());
        let source_outer = if hash {
            target_rows.unwrap_or(f32::MAX) < source_rows.unwrap_or(f32::MAX)
        } else {
            keep_source && !keep_target
        };
        let (preserve_outer, preserve_inner) = if source_outer {
            (keep_source, keep_target)
        } else {
            (keep_target, keep_source)
        };
        Ok(Some(Self {
            stats: JoinStats::default(),
            target,
            source,
            hash,
            source_outer,
            preserve_outer,
            preserve_inner,
            branches,
        }))
    }

    pub(super) fn candidates(
        &mut self,
        access: &Access<'_>,
        control: ExecContext<'_>,
        params: &[ScalarValue],
        eval: scalar::EvalContext<'_>,
    ) -> Result<Vec<Candidate>> {
        let mut retained = 0;
        let mut scan = |index: usize, side: &Side| -> Result<Vec<Keyed>> {
            let start = retained;
            let read = access.instance.engine().read(
                side.table.leaf()?.base.tablet,
                &access.snapshot,
                None,
            )?;
            let mut rows = row_store::scan(side.table.codec(), &read, None, None)?;
            let mut input = Vec::new();
            while let Some(row) = rows.advance()? {
                control.check()?;
                let row = row.into_values();
                let key = row[side.key]
                    .as_i64()
                    .map_err(scalar::Error::from)?
                    .map(|n| n as i32);
                control.account_rows(&mut retained, std::slice::from_ref(&row))?;
                control.account_bytes(&mut retained, std::mem::size_of::<Keyed>())?;
                input.push(Keyed { key, row });
            }
            self.stats.inputs[index] = Some((input.len(), retained - start));
            Ok(input)
        };
        let (outer, inner) = if self.source_outer {
            (&self.source, &self.target)
        } else {
            (&self.target, &self.source)
        };
        let mut left = scan(0, outer)?;
        let mut right = if left.is_empty() && !self.preserve_inner {
            Vec::new()
        } else {
            scan(1, inner)?
        };
        let mut out = Vec::new();
        let null_target = vec![ScalarValue::NULL; self.target.table.codec().columns().len()];
        let null_source = vec![ScalarValue::NULL; self.source.table.codec().columns().len()];
        if self.hash {
            let links = bucket_count(right.len()) + right.len();
            control.account_bytes(
                &mut retained,
                links * std::mem::size_of::<Option<usize>>() + right.len().div_ceil(8),
            )?;
        }
        let mut joined = 0;
        let mut emit = |outer: Option<&Keyed>, inner: Option<&Keyed>| -> Result<()> {
            control.check()?;
            joined += 1;
            let (target, source) = if self.source_outer {
                (inner, outer)
            } else {
                (outer, inner)
            };
            let category = match (target, source) {
                (None, _) => Category::SourceOnly,
                (_, None) => Category::TargetOnly,
                _ => Category::Matched,
            };
            let t = target.map_or(&null_target, |r| &r.row);
            let s = source.map_or(&null_source, |r| &r.row);
            let row = values::Row::from_values([t.as_slice(), s.as_slice()].concat());
            for (action, branch) in self.branches.iter().enumerate() {
                if branch.category != category
                    || !scalar::matches_filter(&branch.guards, &row, params, eval)?
                {
                    continue;
                }
                let mut fields = Vec::new();
                if branch.locator {
                    fields.push(t[0].clone());
                }
                for expr in &branch.fields {
                    fields.push(expr.evaluate_row_with_parameters(&row, params, eval)?);
                }
                control.account_rows(&mut retained, std::slice::from_ref(&fields))?;
                control.account_bytes(&mut retained, std::mem::size_of::<Candidate>())?;
                out.push(Candidate { action, fields });
                break;
            }
            Ok(())
        };
        if self.hash {
            self.hash_join(&left, &right, &mut emit)?;
        } else {
            self.merge_join(&mut left, &mut right, &mut emit)?;
        }
        self.stats.joined = joined;
        Ok(out)
    }

    fn hash_join(&self, left: &[Keyed], right: &[Keyed], emit: &mut Emit<'_>) -> Result<()> {
        let count = bucket_count(right.len());
        let bucket = |n: i32| sql_types::postgres::hash_int4(n) as usize & (count - 1);
        let mut heads = vec![None; count];
        let mut next = Vec::with_capacity(right.len());
        let mut used = vec![false; right.len()];
        for (i, item) in right.iter().enumerate() {
            next.push(item.key.and_then(|key| heads[bucket(key)].replace(i)));
        }
        for item in left {
            let mut found = false;
            if let Some(key) = item.key {
                let mut link = heads[bucket(key)];
                while let Some(i) = link {
                    link = next[i];
                    if right[i].key != Some(key) {
                        continue;
                    }
                    found = true;
                    used[i] = true;
                    emit(Some(item), Some(&right[i]))?;
                }
            }
            if !found && self.preserve_outer {
                emit(Some(item), None)?;
            }
        }
        if self.preserve_inner {
            for mut link in heads {
                while let Some(i) = link {
                    link = next[i];
                    if !used[i] {
                        emit(None, Some(&right[i]))?;
                    }
                }
            }
            for item in right.iter().filter(|r| r.key.is_none()) {
                emit(None, Some(item))?;
            }
        }
        Ok(())
    }

    fn merge_join(
        &self,
        left: &mut [Keyed],
        right: &mut [Keyed],
        emit: &mut Emit<'_>,
    ) -> Result<()> {
        let key = |row: &Keyed| (row.key.is_none(), row.key);
        left.sort_unstable_by_key(key);
        right.sort_unstable_by_key(key);
        let mut j = 0;
        let mut matched_end = 0;
        for l in left.iter() {
            while j < right.len() && key(&right[j]) < key(l) {
                if self.preserve_inner && j >= matched_end {
                    emit(None, Some(&right[j]))?;
                }
                j += 1;
            }
            let mut k = j;
            while l.key.is_some() && k < right.len() && l.key == right[k].key {
                emit(Some(l), Some(&right[k]))?;
                k += 1;
            }
            if k == j && self.preserve_outer {
                emit(Some(l), None)?;
            }
            matched_end = k;
        }
        if self.preserve_inner {
            for r in &right[matched_end..] {
                emit(None, Some(r))?;
            }
        }
        Ok(())
    }
}

fn bucket_count(rows: usize) -> usize {
    rows.max(1024).next_power_of_two()
}

struct Keyed {
    key: Option<i32>,
    row: Vec<ScalarValue>,
}
type Emit<'a> = dyn FnMut(Option<&Keyed>, Option<&Keyed>) -> Result<()> + 'a;
