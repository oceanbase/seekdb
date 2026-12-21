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

//! Display a materialized independent relation inside a partitioned join.
use super::*;
use executor::plan::{IndexSearch, ScanAccess};
use sql_types::Oid;

fn term(e: &scalar::PhysicalExpr, field: &impl Fn(usize) -> Option<String>) -> Option<String> {
    match e.kind() {
        Kind::Convert { input } => {
            let name = match e.result_type().builtin()? {
                Oid::VARCHAR => "character varying",
                Oid::TEXT => "text",
                _ => return None,
            };
            Some(format!("({})::{name}", term(input, field)?))
        }
        Kind::FirstNonNull { inputs, .. } => {
            let values = inputs
                .iter()
                .map(|i| term(i, field))
                .collect::<Option<Vec<_>>>()?;
            Some(format!("COALESCE({})", values.join(", ")))
        }
        _ => predicate(e, field),
    }
}

fn filter(e: &scalar::PhysicalExpr, field: &impl Fn(usize) -> Option<String>) -> Option<String> {
    let Kind::Call {
        function,
        arguments,
        ..
    } = e.kind()
    else {
        return None;
    };
    let [a, b] = arguments.as_ref() else {
        return None;
    };
    let arg = |e: &scalar::PhysicalExpr| {
        let text = term(e, field)?;
        Some(if e.result_type().builtin() == Some(Oid::VARCHAR) {
            format!("({text})::text")
        } else {
            text
        })
    };
    Some(format!(
        "({} {} {})",
        arg(a)?,
        function.comparison()?.symbol(),
        arg(b)?
    ))
}

pub(super) fn render(access: &Access<'_>, ranges: &[Range], root: &Node) -> Option<Vec<String>> {
    let [a, b, c, d] = ranges else { return None };
    let (prefix, lookup, last) = singleton::nested(root)?;
    let Node::Join {
        outer: pairs,
        inner: Inner::Table(driver),
        condition: join,
        method: JoinMethod::NestedLoop { probe: None },
    } = prefix
    else {
        return None;
    };
    let source = access.resolve(driver).ok()?;
    if !last.lateral
        || !last.predicates.is_empty()
        || last.output != JoinOutput::Matches
        || join.lateral
        || join.reuse != InnerReuse::Materialize
        || join.output != JoinOutput::Matches
    {
        return None;
    }
    let (Node::Append { children }, Node::Append { children: scans }) = (pairs.as_ref(), lookup)
    else {
        return None;
    };
    let Node::Join {
        outer,
        inner: Inner::Query(inner),
        method: JoinMethod::HashPairs { widths: (x, z), .. },
        ..
    } = children.first()?
    else {
        return None;
    };
    let column = |s: usize| {
        let (range, scan, slot) = if s < *x {
            (a, outer.as_ref(), s)
        } else if s < x + z {
            (c, &inner.root, s - x)
        } else {
            let name = quote(
                String::from_utf8(source.codec().columns().get(s - x - z)?.name.clone()).ok()?,
            );
            return Some(format!("{}.{name}", quote(d.alias.clone())));
        };
        Some(format!(
            "{}.{}",
            quote(range.alias.clone()),
            ordered::input_name(access, scan, slot)?
        ))
    };
    let tests = join
        .predicates
        .iter()
        .map(|p| filter(p, &column))
        .collect::<Option<Vec<_>>>()?;
    let pair_ranges = [a, c].map(|v| Range {
        schema: v.schema.clone(),
        alias: v.alias.clone(),
    });
    let mut append = vec!["Append".into()];
    for (i, pair) in children.iter().enumerate() {
        child(&mut append, subtree(access, &pair_ranges, i + 1, pair)?);
    }
    let mut middle = vec![
        "Nested Loop".into(),
        format!("  Join Filter: {}", conjunction(&tests)),
    ];
    child(&mut middle, append);
    child(
        &mut middle,
        scope::wrap("Materialize", vec![d.scan(access, driver, false)?]),
    );
    let mut indexes = vec!["Append".into()];
    for (i, scan) in scans.iter().enumerate() {
        let Node::Scan {
            access:
                ScanAccess::Secondary {
                    index,
                    key:
                        IndexSearch::Outer {
                            slot,
                            position: 0,
                            covered: true,
                        },
                },
            ..
        } = scan
        else {
            return None;
        };
        let key = access
            .resolver()
            .ok()?
            .index_definition(*index, 1, true)
            .ok()??;
        let range = nested::numbered(b, i + 1);
        child(
            &mut indexes,
            vec![
                range.path(access, scan, false)?,
                format!("  Index Cond: ({key} = {})", column(slot.0)?),
            ],
        );
    }
    let mut lines = vec!["Nested Loop".into()];
    child(&mut lines, middle);
    child(&mut lines, indexes);
    Some(lines)
}
