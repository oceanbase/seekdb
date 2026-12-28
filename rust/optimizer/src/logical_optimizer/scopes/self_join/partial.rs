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

//! Retain an identity proof even when other inputs cannot be collapsed.
//! Put the restricted survivor first, then connected scans before products.
use super::*;

pub(super) fn finish<'s>(
    q: &mut Scope<'s>,
    discarded: &mut Vec<crate::ScanBinding<'s>>,
    pair: (usize, usize),
    required: &[u64],
    proof: Vec<Predicate>,
) {
    let (removed, driver) = pair;
    // A surviving, independent EXISTS input must never be converted to
    // a product. It must itself be the alias proved identical to a parent.
    let witness = matches!(q.apply.as_slice(), [_]) && driver == q.input.operands.len();
    if q.locks_rows()
        || q.group.is_some()
        || !q.having.is_empty()
        || !witness && (!q.apply.is_empty() || !q.predicates.is_empty())
        || !q.input.operands.iter().all(|r| base(r).is_some())
        || !q.output.columns.iter().all(|p| field(&p.expression).is_some())
    {
        return;
    }
    let mut local = vec![];
    let mut edges = vec![];
    let mut connected = vec![];
    for mut p in proof {
        if matches!(p, Predicate::Truth(Expr::Boolean(true))) {
            continue;
        }
        let Some((a, b)) = equality(&p).and_then(|(x, y)| field(x).zip(field(y))) else {
            return;
        };
        let (a, b) = (a.relation.0, b.relation.0);
        match (a == driver, b == driver) {
            (true, true) => local.push(p),
            (false, false) => return,
            _ => {
                let sibling = if a == driver { b } else { a };
                if !connected.contains(&sibling) {
                    connected.push(sibling)
                }
                if a == driver {
                    if let Predicate::Compare { left, right, .. } = &mut p {
                        if left.sql_type() == right.sql_type() {
                            std::mem::swap(left, right);
                        }
                    }
                }
                edges.push((sibling, p));
            }
        }
    }
    let filters = residuals(required, local);
    if filters.is_empty()
        || !filters
            .iter()
            .all(|p| matches!(p, Predicate::NullTest { negated: true, .. }))
    {
        return;
    }
    if witness {
        let mut child = q.apply.pop().unwrap();
        q.input.operands.append(&mut child.input.operands);
    }
    let mut order = vec![driver];
    order.extend(connected);
    for i in 0..q.input.operands.len() {
        if i != removed && !order.contains(&i) {
            order.push(i)
        }
    }
    let mut map = vec![0; q.input.operands.len()];
    for (i, &old) in order.iter().enumerate() {
        map[old] = i;
    }
    // References to the removed scan use the surviving driver at slot zero.
    let rebind = |e: &mut Expr| {
        e.substitute_columns(&mut |mut v, level| {
            if level != 0 {
                return None;
            }
            v.relation.0 = map[v.relation.0];
            Some(Expr::Column(ColumnRef::Column(v)))
        })
    };
    for t in &mut q.output.columns {
        rebind(&mut t.expression)
    }
    let mut nodes = vec![(SourceId(0), Source::Table(RelationIndex(0)))];
    let mut root = SourceId(0);
    for (i, &id) in order.iter().enumerate().skip(1) {
        let right = SourceId(nodes.len());
        nodes.push((right, Source::Table(RelationIndex(i))));
        let conditions = edges
            .extract_if(.., |(other, _)| *other == id)
            .map(|(_, mut p)| {
                p.for_each_child_mut(rebind);
                p
            })
            .collect();
        let join = Source::Join {
            left: root,
            right,
            kind: JoinKind::Inner,
            keys: vec![],
            conditions,
            using_alias: None,
        };
        root = SourceId(nodes.len());
        nodes.push((root, join));
    }
    let mut entries: Vec<_> = q.input.operands.drain(..).map(Some).collect();
    q.input.operands = order
        .into_iter()
        .map(|i| entries[i].take().unwrap())
        .collect();
    let Some(Operand::Scan(t)) = entries[removed].take() else {
        unreachable!()
    };
    discarded.push(t);
    q.predicates = filters;
    q.input.joins.nodes = nodes;
    q.input.joins.roots = vec![root];
}
