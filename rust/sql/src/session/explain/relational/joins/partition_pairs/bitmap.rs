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

use super::*;
use executor::plan::ScanAccess;

pub(super) fn render(
    access: &Access<'_>,
    ranges: &[Range],
    number: usize,
    join: &Node,
) -> Option<Vec<String>> {
    let [driver, target] = ranges else {
        return None;
    };
    let Node::Join {
        outer,
        inner: Inner::Query(inner),
        condition,
        method: JoinMethod::NestedLoop { probe: None },
    } = join
    else {
        return None;
    };
    let Node::Scan {
        table,
        access: ScanAccess::BitmapProbes {
            intersection,
            paths,
        },
    } = &inner.root
    else {
        return None;
    };
    let scan = match outer.as_ref() {
        Node::Filter { input, .. } => input.as_ref(),
        n => n,
    };
    let Node::Scan { table: left, .. } = scan else {
        return None;
    };
    let width = scan_width(&access.resolve(left).ok()?);
    let value = |slot| Some(leaf(access, driver, number, outer, slot)?.1);
    let route = predicate(condition.predicates.first()?, &|s| {
        if s < width {
            value(s)
        } else {
            ordered::input_name(access, &inner.root, s - width)
        }
    })?;
    let mut index_lines = vec![if *intersection {
        "BitmapAnd"
    } else {
        "BitmapOr"
    }
    .to_owned()];
    let mut keys = Vec::new();
    let binding = access.binding(table).ok()?;
    let (_, part) = binding.leaves().next()?;
    let resolver = access.resolver().ok()?;
    for (index, expr) in paths {
        let idx = part.logical_indexes().find(|i| i.oid == *index)?;
        let name = quote(String::from_utf8(idx.name.to_vec()).ok()?);
        let column = resolver.index_definition(*index, 1, true).ok()??;
        let key = format!("({column} = {})", predicate(expr, &value)?);
        child(
            &mut index_lines,
            vec![
                format!("Bitmap Index Scan on {name}"),
                format!("  Index Cond: {key}"),
            ],
        );
        keys.push(key);
    }
    let relation = nested::numbered(target, number).relation(access, table, false)?;
    let recheck = keys.join(if *intersection { " AND " } else { " OR " });
    let mut heap = vec![
        format!("Bitmap Heap Scan on {relation}"),
        format!("  Recheck Cond: ({recheck})"),
        format!("  Filter: {route}"),
    ];
    child(&mut heap, index_lines);
    Some(scope::join(
        "Nested Loop Anti Join",
        None,
        leaf(access, driver, number, outer, 0)?.0,
        heap,
    ))
}
