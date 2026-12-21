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

//! Track USING aliases through the physical key projections of a
//! partitionwise FULL join. Only join keys have known aliases.
use super::*;

struct Branch {
    lines: Vec<String>,
    fields: Vec<Option<String>>,
}
impl Branch {
    fn term(&self, i: usize) -> Option<String> {
        self.fields.get(i)?.clone()
    }

    fn project(mut self, items: &[ProjectionItem]) -> Option<Self> {
        self.fields = items
            .iter()
            .map(|item| match item {
                ProjectionItem::Forward(i) => Some(self.fields.get(i.0)?.clone()),
                ProjectionItem::Compute { expr, .. } => {
                    Some(Some(predicate(expr, &|i| self.term(i))?))
                }
                _ => None,
            })
            .collect::<Option<_>>()?;
        Some(self)
    }
}

fn branch(
    access: &Access<'_>,
    ranges: &[Range],
    names: &[String],
    number: usize,
    node: &Node,
) -> Option<Branch> {
    if let Some((input, items)) = singleton::items(node) {
        return branch(access, ranges, names, number, input)?.project(items);
    }
    let Node::Join {
        outer,
        inner: Inner::Query(inner),
        condition,
        method:
            JoinMethod::HashPairs {
                keys,
                widths: (x, y),
                build_left: false,
            },
    } = node
    else {
        return None;
    };
    if !matches!(condition.output, JoinOutput::PreserveLeft { .. })
        || condition.left_nulls != Some(*x)
        || keys.len() != names.len()
        || !condition.predicates.is_empty()
    {
        return None;
    }
    let (last, prefix) = ranges.split_last()?;
    let scan = |range: &Range, node: &Node, width: usize, right: bool| {
        let alias = quote(nested::numbered(range, number).alias);
        let mut fields = vec![None; width];
        for ((a, b), name) in keys.iter().zip(names) {
            let slot = if right { b } else { a };
            *fields.get_mut(slot.0)? = Some(format!("{alias}.{name}"));
        }
        Some(Branch {
            lines: leaf(access, range, number, node, 0)?.0,
            fields,
        })
    };
    let mut l = if let [first] = prefix {
        scan(first, outer, *x, false)?
    } else {
        branch(access, prefix, names, number, outer)?
    };
    if l.fields.len() != *x {
        return None;
    }
    let r = scan(last, &inner.root, *y, true)?;
    let tests = keys
        .iter()
        .map(|(a, b)| Some(format!("({} = {})", l.term(a.0)?, r.term(b.0)?)))
        .collect::<Option<Vec<_>>>()?;
    let mut lines = vec![
        "Hash Full Join".into(),
        format!("  Hash Cond: {}", conjunction(&tests)),
    ];
    child(&mut lines, l.lines);
    let mut hash = vec!["Hash".into()];
    child(&mut hash, r.lines);
    child(&mut lines, hash);
    l.fields.extend(r.fields);
    Some(Branch {
        lines,
        fields: l.fields,
    })
}

pub(super) fn render(
    access: &Access<'_>,
    ranges: &[Range],
    names: &[String],
    number: usize,
    node: &Node,
) -> Option<Vec<String>> {
    if names.is_empty() || ranges.len() < 3 || number == 0 {
        return None;
    }
    let (node, tests) = match node {
        Node::Filter { input, predicates } => (input.as_ref(), predicates.as_slice()),
        n => (n, &[][..]),
    };
    let mut b = branch(access, ranges, names, number, node)?;
    if !tests.is_empty() {
        let filters = tests
            .iter()
            .map(|p| predicate(p, &|i| b.term(i)))
            .collect::<Option<Vec<_>>>()?;
        b.lines
            .insert(2, format!("  Filter: {}", conjunction(&filters)));
    }
    Some(b.lines)
}
