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
