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

//! Equality joins against a projected Result. The actual join direction
//! decides whether the index is a full scan or a lookup.
use super::*;

pub(in super::super) struct Labels {
    table: Range,
    kind: JoinKind,
    field: String,
    qualified: String,
    row: Vec<String>,
    key: usize,
    reversed: bool,
    output: Option<Vec<String>>,
}

impl Labels {
    pub(in super::super) fn capture(
        r: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        verbose: bool,
    ) -> Option<Self> {
        let [base, RangeTableEntry::Derived {
            query: row,
            lateral: false,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        if !row.relations.is_empty()
            || !row.filter.is_empty()
            || !q.order.is_empty()
            || q.grouping.is_some()
        {
            return None;
        }
        let (kind, conditions) = match q.sources.single_root() {
            Some(Source::Join {
                kind, conditions, ..
            }) if q.filter.is_empty() => (*kind, conditions),
            None if q.sources.roots.len() == 2 => (JoinKind::Inner, &q.filter),
            _ => return None,
        };
        let [query::Predicate::Compare {
            left,
            right,
            operator,
            ..
        }] = conditions.as_slice()
        else {
            return None;
        };
        if codegen::key_comparison(*operator) != Some(query::Comparison::Eq) {
            return None;
        }
        let reversed = matches!(left,Expr::Column(ColumnRef::Column(c)) if c.relation.0==1);
        let (col, rhs) = if reversed {
            (right, left)
        } else {
            (left, right)
        };
        let Expr::Column(ColumnRef::Column(v)) = rhs else {
            return None;
        };
        let ColumnIdentity::Output(key) = v.identity else {
            return None;
        };
        if v.relation.0 != 1 || !v.column_type.sql_type.is_signed_integer() {
            return None;
        }
        let row = row
            .projection
            .iter()
            .map(|p| r.result_term(row, &p.expression).ok())
            .collect::<Option<Vec<_>>>()?;
        row.get(key.0)?.parse::<i64>().ok()?;
        let qualified = r.plan_term(None, q, col, true).ok()?;
        let mut output = verbose.then(Vec::new);
        for p in &q.projection {
            let value = match &p.expression {
                expr if expr == col => qualified.clone(),
                Expr::Column(ColumnRef::Column(c)) if c.relation.0 == 1 => {
                    let ColumnIdentity::Output(i) = c.identity else {
                        return None;
                    };
                    format!("({})", row.get(i.0)?)
                }
                _ => return None,
            };
            if let Some(out) = &mut output {
                out.push(value)
            }
        }
        Some(Self {
            table: Range::new(base)?,
            kind,
            field: r.plan_term(None, q, col, false).ok()?,
            qualified,
            row,
            key: key.0,
            reversed,
            output,
        })
    }
    pub(in super::super) fn render(self, access: &Access<'_>, root: &Node) -> Option<Vec<String>> {
        let Node::Join {
            outer,
            inner: Inner::Query(inner),
            method,
            condition,
        } = project(root)
        else {
            return None;
        };
        let lookup = matches!(self.kind, JoinKind::Right | JoinKind::Inner);
        let (scan, row) = if lookup {
            (&inner.root, outer.as_ref())
        } else {
            (outer.as_ref(), &inner.root)
        };
        let (Node::OneRow, items) = singleton::items(row)? else {
            return None;
        };
        let ProjectionItem::Constant(value) = items.get(self.key)? else {
            return None;
        };
        let key = value.as_i64().ok()??.to_string();
        if self.row.len() != items.len() || self.row[self.key] != key {
            return None;
        }
        let name = match (self.kind, method, condition.output) {
            (
                JoinKind::Left,
                JoinMethod::NestedLoop { probe: None },
                JoinOutput::PreserveLeft { .. },
            ) if condition.reuse == InnerReuse::Materialize => "Nested Loop Left Join",
            (
                JoinKind::Right,
                JoinMethod::NestedLoop { probe: None },
                JoinOutput::PreserveLeft { .. },
            ) => "Nested Loop Left Join",
            (JoinKind::Inner, JoinMethod::NestedLoop { probe: None }, JoinOutput::Matches) => {
                "Nested Loop"
            }
            (JoinKind::Full, JoinMethod::Merge { .. }, JoinOutput::PreserveLeft { .. })
                if condition.left_nulls.is_some() =>
            {
                "Merge Full Join"
            }
            _ => return None,
        };
        let verbose = self.output.is_some();
        let mut lines = vec![name.to_string()];
        let mut table = vec![self.table.scan_path(access, scan, verbose, lookup)?];
        let mut result = vec!["Result".to_string()];
        let field = &self.qualified;
        if let Some(output) = self.output {
            lines.push(format!("  Output: {}", output.join(", ")));
            table.push(format!("  Output: {field}"));
            result.push(format!("  Output: {}", self.row.join(", ")));
        }
        if lookup {
            let cond = if verbose {
                format!("{field} = ({key})")
            } else {
                format!("{} = {key}", self.field)
            };
            table.push(format!("  Index Cond: ({cond})"));
            child(&mut lines, result);
            child(&mut lines, table);
        } else {
            let mut wrapper = if self.kind == JoinKind::Full {
                lines.push(format!("  Merge Cond: ({field} = ({key}))"));
                vec!["Sort".into(), format!("  Sort Key: ({key})")]
            } else {
                let cond = if self.reversed {
                    format!("{key} = {field}")
                } else {
                    format!("{field} = {key}")
                };
                lines.push(format!("  Join Filter: ({cond})"));
                vec!["Materialize".into()]
            };
            child(&mut lines, table);
            child(&mut wrapper, result);
            child(&mut lines, wrapper);
        }
        Some(lines)
    }
}

// Single-row inputs folded into either side of a full join keep their
// output positions below null extension. Read the value from the projection.
struct Restricted {
    range: Range,
    field: String,
    leading: bool,
    key: usize,
    count: usize,
}

impl Restricted {
    fn capture(r: catalog::Resolver<'_, '_>, entry: &RangeTableEntry<'_>) -> Option<Self> {
        let RangeTableEntry::Derived { query: q, .. } = entry else {
            return None;
        };
        let [a, b] = q.relations.as_slice() else {
            return None;
        };
        let Source::Join {
            kind: JoinKind::Inner,
            conditions,
            ..
        } = q.sources.single_root()?
        else {
            return None;
        };
        let [query::Predicate::Compare {
            left,
            right,
            operator,
            ..
        }] = conditions.as_slice()
        else {
            return None;
        };
        if codegen::key_comparison(*operator) != Some(query::Comparison::Eq) || !q.filter.is_empty()
        {
            return None;
        }
        let (table, row, leading) = match (a, b) {
            (table, RangeTableEntry::Derived { query, .. }) => (table, query, false),
            (RangeTableEntry::Derived { query, .. }, table) => (table, query, true),
            _ => return None,
        };
        if !row.relations.is_empty() || !row.filter.is_empty() {
            return None;
        }
        let (col, v) = match (left, right) {
            (e, Expr::Column(ColumnRef::Column(v))) if v.relation.0 == usize::from(!leading) => {
                (e, v)
            }
            (Expr::Column(ColumnRef::Column(v)), e) if v.relation.0 == usize::from(!leading) => {
                (e, v)
            }
            _ => return None,
        };
        let ColumnIdentity::Output(i) = v.identity else {
            return None;
        };
        if !matches!(col,Expr::Column(ColumnRef::Column(c)) if c.relation.0==usize::from(leading)) {
            return None;
        }
        Some(Self {
            range: Range::new(table)?,
            field: r.plan_term(None, q, col, false).ok()?,
            leading,
            key: i.0,
            count: row.projection.len(),
        })
    }
    fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Filter { input, predicates } = project(node) else {
            return None;
        };
        if predicates.len() != 1 {
            return None;
        }
        let (scan, items) = singleton::items(input)?;
        let offset = if self.leading {
            0
        } else {
            items.len().checked_sub(self.count)?
        };
        let ProjectionItem::Constant(v) = items.get(offset + self.key)? else {
            return None;
        };
        let bound = v.as_i64().ok()??;
        Some(vec![
            self.range.path(access, scan, false)?,
            format!("  Filter: ({} = {bound})", self.field),
        ])
    }
}

pub(in crate::session::explain) struct Full(Restricted, Restricted);
impl Full {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [a, b] = q.relations.as_slice() else {
            return None;
        };
        if !matches!(
            q.sources.single_root()?,
            Source::Join {
                kind: JoinKind::Full,
                ..
            }
        ) || !q.filter.is_empty()
        {
            return None;
        }
        Some(Self(Restricted::capture(r, a)?, Restricted::capture(r, b)?))
    }
    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Join {
            outer,
            inner: Inner::Query(rhs),
            method: JoinMethod::ConstantFull { matches: true },
            condition,
        } = node
        else {
            return None;
        };
        if condition.left_nulls.is_none()
            || !matches!(condition.output, JoinOutput::PreserveLeft { .. })
        {
            return None;
        }
        let left = self.0.render(access, outer)?;
        let right = self.1.render(access, &rhs.root)?;
        Some(scope::join(
            "Merge Full Join",
            None,
            left,
            scope::wrap("Materialize", right),
        ))
    }
}
