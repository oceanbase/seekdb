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

//! Trace the required outputs of a buffered nullable branch through its
//! hash joins. A projected constant crossing the branch boundary becomes
//! nullable even when the original expression had no variables.
use super::*;
use query::{Predicate, Var};

type Rows = Vec<String>;
type Condition = plan::JoinCondition<super::super::BindingId, sql_types::Oid>;

pub(in super::super) struct Labels {
    first: Range,
    guard: Range,
    probe: Range,
    last: Range,
    derived: Derived,
    output: String,
    filter: String,
    member: String,
    joined: String,
    probe_key: String,
    final_key: String,
}

struct Derived {
    input: Range,
    other: Option<Range>,
    fields: Rows,
    result: Rows,
    key: String,
    value: String,
    comparison: Option<[String; 2]>,
}

fn equality<'a>(q: &'a Query<'_>, id: SourceId) -> Option<(SourceId, SourceId, &'a Var, &'a Var)> {
    let Source::Join {
        kind: JoinKind::Left,
        left,
        right,
        conditions,
        ..
    } = q.sources.get(id)?
    else {
        return None;
    };
    let [Predicate::Compare {
        left: Expr::Column(ColumnRef::Column(x)),
        right: Expr::Column(ColumnRef::Column(y)),
        operator,
        ..
    }] = conditions.as_slice()
    else {
        return None;
    };
    if codegen::key_comparison(*operator) != Some(query::Comparison::Eq) {
        return None;
    }
    let (a, b) = if x.relation.0 < y.relation.0 {
        (x, y)
    } else {
        (y, x)
    };
    Some((*left, *right, a, b))
}

fn ordinal(v: &Var) -> Option<usize> {
    let ColumnIdentity::Output(i) = v.identity else {
        return None;
    };
    Some(i.0)
}
fn output(v: &[String]) -> String {
    format!("  Output: {}", v.join(", "))
}
fn scan(path: String, fields: &[String]) -> Rows {
    let mut rows = vec![path];
    if !fields.is_empty() {
        rows.push(output(fields));
    }
    rows
}
fn buffer(kind: &str, input: Rows, fields: &[String]) -> Rows {
    let mut lines = scan(kind.into(), fields);
    child(&mut lines, input);
    lines
}

fn hash(
    method: &JoinMethod,
    c: &Condition,
    mut lhs: Rows,
    mut rhs: Rows,
    mut key: [String; 2],
    inputs: [&[String]; 2],
    fields: &[String],
) -> Option<Rows> {
    let reverse = match method {
        JoinMethod::Hash { outer, .. } if outer.len() == 1 => false,
        JoinMethod::HashPairs {
            keys, build_left, ..
        } if keys.len() == 1 => *build_left,
        _ => return None,
    };
    if c.left_nulls.is_some() || c.lateral || !c.on_probes.is_empty() {
        return None;
    }
    if reverse {
        std::mem::swap(&mut lhs, &mut rhs);
        key.swap(0, 1);
    }
    let title = match c.output {
        JoinOutput::Matches => "Hash Join",
        JoinOutput::PreserveLeft { .. } if reverse => "Hash Right Join",
        JoinOutput::PreserveLeft { .. } => "Hash Left Join",
        _ => return None,
    };
    let mut rows = vec![
        title.into(),
        output(fields),
        format!("  Hash Cond: ({} = {})", key[0], key[1]),
    ];
    child(&mut rows, lhs);
    child(
        &mut rows,
        buffer("Hash", rhs, inputs[usize::from(!reverse)]),
    );
    Some(rows)
}

impl Derived {
    fn capture(
        r: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        key: &Var,
        value: &Var,
    ) -> Option<Self> {
        let (entry, tail) = q.relations.split_first()?;
        let term = |e: &Expr| r.plan_term(None, q, e, true).ok();
        let a = &q.projection.get(ordinal(key)?)?.expression;
        let b = &q.projection.get(ordinal(value)?)?.expression;
        if !matches!(a, Expr::Column(_)) || b.depends_on_row() || !b.is_immutable() {
            return None;
        }
        let key = term(a)?;
        let value = term(b)?;
        let fields = q
            .projection
            .iter()
            .filter(
                |p| matches!(&p.expression,Expr::Column(ColumnRef::Column(v)) if v.relation.0==0),
            )
            .map(|p| term(&p.expression))
            .collect::<Option<_>>()?;
        let comparison = match q.filter.as_slice() {
            [] => None,
            [Predicate::Compare {
                left,
                right,
                operator,
                ..
            }] if codegen::key_comparison(*operator) == Some(query::Comparison::Eq) => {
                Some([term(left)?, term(right)?])
            }
            _ => return None,
        };
        let other = match tail {
            [] => None,
            [e] => Some(Range::new(e)?),
            _ => return None,
        };
        let result = vec![key.clone(), value.clone()];
        Some(Self {
            input: Range::new(entry)?,
            other,
            fields,
            result,
            key,
            value,
            comparison,
        })
    }

    fn render(&self, access: &Access<'_>, root: &Node) -> Option<Rows> {
        let mut n = project(root);
        if let Node::Filter { input, predicates } = n {
            if predicates.len() != 1 || self.comparison.is_none() {
                return None;
            }
            n = input;
        }
        let Some(other) = &self.other else {
            return Some(scan(self.input.path(access, n, true)?, &self.result));
        };
        let Node::Join {
            outer,
            inner: Inner::Table(table),
            condition,
            method,
        } = n
        else {
            return None;
        };
        let lhs = scan(self.input.path(access, outer, true)?, &self.fields);
        let right = other.scan(access, table, true)?;
        if let Some(pair) = &self.comparison {
            hash(
                method,
                condition,
                lhs,
                scan(right, &pair[1..]),
                pair.clone(),
                [&self.fields, &pair[1..]],
                &self.result,
            )
        } else {
            if !matches!(method, JoinMethod::NestedLoop { probe: None })
                || !condition.predicates.is_empty()
                || condition.reuse != InnerReuse::Materialize
            {
                return None;
            }
            let mut rows = vec!["Nested Loop".to_owned(), output(&self.result)];
            child(&mut rows, lhs);
            child(&mut rows, buffer("Materialize", vec![right], &[]));
            Some(rows)
        }
    }
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let entry = |id: SourceId, v: &Var| {
            let Source::Table(i) = q.sources.get(id)? else {
                return None;
            };
            (*i == v.relation).then(|| q.relations.get(i.0)).flatten()
        };
        let [target] = q.projection.as_slice() else {
            return None;
        };
        if !q.filter.is_empty() || !q.order.is_empty() || q.grouping.is_some() {
            return None;
        }
        let (prefix, last, z, end) = equality(q, q.sources.root_id()?)?;
        let (first, branch, x, constant) = equality(q, prefix)?;
        let (guard, pair, member, value) = equality(q, branch)?;
        let (probe, source, c, key) = equality(q, pair)?;
        if constant.relation != member.relation
            || value.relation != key.relation
            || z.relation != c.relation
        {
            return None;
        }
        let first = entry(first, x)?;
        let RangeTableEntry::Derived { query: b, .. } = entry(guard, member)? else {
            return None;
        };
        let probe = entry(probe, c)?;
        let RangeTableEntry::Derived { query: d, .. } = entry(source, key)? else {
            return None;
        };
        let last = entry(last, end)?;
        let field = |v: &Var| {
            r.plan_term(None, q, &Expr::Column(ColumnRef::Column(v.clone())), true)
                .ok()
        };
        let output = r.plan_term(None, q, &target.expression, true).ok()?;
        if output != field(x)? {
            return None;
        }
        let [base] = b.relations.as_slice() else {
            return None;
        };
        let guard = &b.projection.get(ordinal(constant)?)?.expression;
        if guard.depends_on_row() || !guard.is_immutable() {
            return None;
        }
        let filter = format!("({output} = {})", r.plan_term(None, b, guard, true).ok()?);
        let member = r
            .plan_term(
                None,
                b,
                &b.projection.get(ordinal(member)?)?.expression,
                true,
            )
            .ok()?;
        Some(Self {
            first: Range::new(first)?,
            guard: Range::new(base)?,
            probe: Range::new(probe)?,
            last: Range::new(last)?,
            derived: Derived::capture(r, d, key, value)?,
            output,
            filter,
            member,
            joined: field(z)?,
            probe_key: field(c)?,
            final_key: field(end)?,
        })
    }
    pub(in super::super) fn render(self, access: &Access<'_>, n: &Node) -> Option<Rows> {
        let Node::Join {
            outer,
            inner: Inner::Table(table),
            condition,
            method,
        } = n
        else {
            return None;
        };
        let (driver, side, c) = singleton::nested(outer)?;
        if c.reuse != InnerReuse::Materialize
            || c.predicates.len() != 1
            || !matches!(c.output, JoinOutput::PreserveLeft { .. })
        {
            return None;
        }
        let Node::Join {
            outer: b,
            inner: Inner::Query(pair),
            condition: middle,
            method: upper,
        } = side
        else {
            return None;
        };
        let Node::Join {
            outer: p,
            inner: Inner::Query(d),
            condition: lower,
            method: bottom,
        } = &pair.root
        else {
            return None;
        };
        let child_rows = self.derived.render(access, &d.root)?;
        let value = format!("({})", self.derived.value);
        let probe = scan(
            self.probe.path(access, p, true)?,
            &[self.probe_key.clone(), self.joined.clone()],
        );
        let pair = hash(
            bottom,
            lower,
            probe,
            child_rows,
            [self.probe_key.clone(), self.derived.key.clone()],
            [
                &[self.probe_key, self.joined.clone()],
                &[self.derived.key, value.clone()],
            ],
            &[self.joined.clone(), value.clone()],
        )?;
        let guard = scan(
            self.guard.path(access, project(b), true)?,
            std::slice::from_ref(&self.member),
        );
        let side = hash(
            upper,
            middle,
            guard,
            pair,
            [self.member.clone(), value.clone()],
            [&[self.member], &[self.joined.clone(), value]],
            std::slice::from_ref(&self.joined),
        )?;
        let mut prefix = vec![
            "Nested Loop Left Join".to_owned(),
            output(&[self.output.clone(), self.joined.clone()]),
            format!("  Join Filter: {}", self.filter),
        ];
        child(
            &mut prefix,
            scan(
                self.first.path(access, driver, true)?,
                std::slice::from_ref(&self.output),
            ),
        );
        child(
            &mut prefix,
            buffer("Materialize", side, std::slice::from_ref(&self.joined)),
        );
        let rhs = scan(
            self.last.scan(access, table, true)?,
            std::slice::from_ref(&self.final_key),
        );
        hash(
            method,
            condition,
            prefix,
            rhs,
            [self.joined.clone(), self.final_key.clone()],
            [&[self.output.clone(), self.joined], &[self.final_key]],
            &[self.output],
        )
    }
}
