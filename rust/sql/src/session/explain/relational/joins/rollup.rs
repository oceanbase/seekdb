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

//! Grouping sets sort their keys inside the executor. Describe the
//! projected record at the scan, null-extension and grouping boundaries.
use super::super::{quote, whole_row};
use super::*;
use executor::plan::{AggregateExpr, ProjectionItem as Item};
use scalar::PhysicalExprKind as Kind;

pub(in crate::session::explain) struct Labels {
    driver: Range,
    lookup: Range,
    row: String,
    aggregate: String,
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [driver, RangeTableEntry::Derived {
            query: child,
            joined: true,
            ..
        }, RangeTableEntry::Derived {
            lateral: true,
            query: s,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        let [lookup, RangeTableEntry::Derived { query: literal, .. }] = child.relations.as_slice()
        else {
            return None;
        };
        let [key, agg] = q.projection.as_slice() else {
            return None;
        };
        if !literal.relations.is_empty()
            || !s.relations.is_empty()
            || q.filter.len() != 1
            || q.grouping.as_ref()?.sets.len() != 2
            || !q.having.is_empty()
            || !q.order.is_empty()
            || !matches!(&key.expression,Expr::Column(ColumnRef::Column(v)) if v.relation.0==2)
            || !matches!(agg.expression, Expr::Aggregate(_))
        {
            return None;
        }
        Some(Self {
            driver: Range::new(driver)?,
            lookup: Range::new(lookup)?,
            row: whole_row::lateral::fields(r, q, child)?,
            aggregate: r.plan_term(None, q, &agg.expression, true).ok()?,
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Aggregate {
            hashed: false,
            keys,
            sets,
            expressions,
            input,
            input_layout,
        } = node
        else {
            return None;
        };
        let [group, empty] = sets.as_slice() else {
            return None;
        };
        if group.key_count != 1
            || empty.key_count != 0
            || keys.len() != 1
            || plan::hash_group_keys(sets, input_layout, expressions)
            || !matches!(
                expressions.as_slice(),
                [AggregateExpr::GroupKey(_), AggregateExpr::Call(_)]
            )
        {
            return None;
        }
        let (Node::Filter { input, predicates }, [Item::Forward(slot)]) = singleton::items(input)?
        else {
            return None;
        };
        let [test] = predicates.as_slice() else {
            return None;
        };
        let Kind::IsNotNull(cast) = test.kind() else {
            return None;
        };
        let Kind::Convert { input: record } = cast.kind() else {
            return None;
        };
        if record.input_slot() != Some(*slot) || cast.result_type().oid() != sql_types::Oid::TEXT {
            return None;
        }
        let Node::Join {
            outer,
            inner: Inner::Query(side),
            method:
                JoinMethod::Hash {
                    outer: probe,
                    inner: key,
                },
            condition,
        } = input.as_ref()
        else {
            return None;
        };
        if !matches!(condition.output, JoinOutput::PreserveLeft { .. })
            || condition.left_nulls.is_some()
            || condition.predicates.len() != 1
        {
            return None;
        }
        let [probe] = probe.as_slice() else {
            return None;
        };
        let (source, items) = singleton::items(&side.root)?;
        if !matches!(items.last()?,Item::Compute{expr,..} if matches!(expr.kind(),Kind::Record{..}))
        {
            return None;
        }
        let Item::Forward(field) = items.get(key.0)? else {
            return None;
        };
        let left = format!(
            "{}.{}",
            quote(self.driver.alias.clone()),
            ordered::input_name(access, outer, probe.0)?
        );
        let right = format!(
            "{}.{}",
            quote(self.lookup.alias.clone()),
            ordered::input_name(access, source, field.0)?
        );
        let value = format!("({})", self.row);
        let mut hash = vec!["Hash".into(), format!("  Output: {right}, {value}")];
        child(
            &mut hash,
            vec![
                self.lookup.path(access, project(source), true)?,
                format!("  Output: {right}, {}", self.row),
            ],
        );
        let mut join = vec![
            "Hash Left Join".into(),
            format!("  Output: {value}"),
            format!("  Hash Cond: ({left} = {right})"),
            format!("  Filter: (({value})::text IS NOT NULL)"),
        ];
        child(&mut join, parameterized::scan(&self.driver, access, outer)?);
        child(&mut join, hash);
        let mut sort = vec![
            "Sort".into(),
            format!("  Output: {value}"),
            format!("  Sort Key: {value}"),
        ];
        child(&mut sort, join);
        let mut group = vec![
            "GroupAggregate".into(),
            format!("  Output: {value}, {}", self.aggregate),
            format!("  Group Key: {value}"),
            "  Group Key: ()".into(),
        ];
        child(&mut group, sort);
        Some(group)
    }
}
