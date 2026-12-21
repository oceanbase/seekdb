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

//! Resolve a chain of preserved hash inputs against the slots of the
//! preceding append and its parameterized projection.
use super::*;
use sql_types::postgres::identifier::quote;
use std::collections::BTreeMap;

fn field(range: &Range, name: &[u8]) -> Option<String> {
    Some(format!(
        "{}.{}",
        quote(range.alias.clone()),
        quote(std::str::from_utf8(name).ok()?.to_owned())
    ))
}

impl Labels {
    pub(super) fn hash_chain(
        &self,
        access: &Access<'_>,
        mut node: &Node,
        probe_range: &Range,
        ranges: &[Range],
        output: &str,
    ) -> Option<Vec<String>> {
        let mut steps = Vec::new();
        for range in ranges.iter().rev() {
            let Node::Join {
                outer,
                inner: Inner::Table(table),
                method:
                    JoinMethod::HashPairs {
                        keys,
                        build_left: false,
                        widths,
                    },
                condition: c,
            } = node
            else {
                return None;
            };
            if c.left_nulls != Some(widths.0)
                || !matches!(c.output, JoinOutput::Matches)
                || c.lateral
                || !c.on_probes.is_empty()
                || keys.len() != c.predicates.len()
            {
                return None;
            }
            steps.push((range, table, keys, widths.0));
            node = outer;
        }
        let (prefix, probe, c) = nested(node)?;
        let InnerReuse::Memoize { slot, .. } = c.reuse else {
            return None;
        };
        if !c.lateral
            || !matches!(c.output, JoinOutput::Matches)
            || c.left_nulls.is_some()
            || !c.predicates.iter().all(|p| always_true(p))
            || !c.on_probes.is_empty()
        {
            return None;
        }
        let (Node::BindOuter { input }, [Item::Compute { expr, .. }]) = items(probe)? else {
            return None;
        };
        let Kind::FirstNonNull { inputs, .. } = expr.kind() else {
            return None;
        };
        let [forward, local] = inputs.as_slice() else {
            return None;
        };
        let width = slot.0 + 1;
        if forward.input_slot()? != slot || steps.last()?.3 != width + 1 {
            return None;
        }
        let column = ordered::input_name(access, input, local.input_slot()?.0.checked_sub(width)?)?;
        let key = format!("({})", self.terms.first()?);
        let value = format!(
            "COALESCE({key}, {}.{column})",
            quote(probe_range.alias.clone())
        );
        let (left, _, join) = nested(prefix)?;
        let [qual] = join.predicates.as_slice() else {
            return None;
        };
        let Kind::Call {
            function,
            arguments,
            ..
        } = qual.kind()
        else {
            return None;
        };
        let [lhs, rhs] = arguments.as_ref() else {
            return None;
        };
        let a = lhs.input_slot()?.0;
        if a >= slot.0 || rhs.input_slot()? != slot {
            return None;
        }
        let col = format!(
            "{}.{}",
            quote(self.outer.alias.clone()),
            ordered::input_name(access, left, a)?
        );
        let qual = format!("({col} {} {key})", function.comparison()?.symbol());
        let prefix = self.append(access, prefix, &format!("{col}, {key}"), false, Some(qual))?;
        let mut memo = vec![
            "Memoize".into(),
            format!("  Output: ({value})"),
            format!("  Cache Key: {key}"),
            "  Cache Mode: binary".into(),
        ];
        child(
            &mut memo,
            vec![
                probe_range.scan(access, base(input)?, true)?,
                format!("  Output: {value}"),
            ],
        );
        let mut lines = vec!["Nested Loop".into(), format!("  Output: {col}, ({value})")];
        child(&mut lines, prefix);
        child(&mut lines, memo);
        let mut fields = BTreeMap::from([(a, col), (width, format!("({value})"))]);
        while let Some((range, table, keys, start)) = steps.pop() {
            let binding = access.binding(table).ok()?;
            let cols = binding.table.codec().columns();
            let mut build = Vec::new();
            let mut terms = Vec::new();
            for (l, r) in keys {
                let v = field(range, &cols.get(r.0)?.name)?;
                terms.push(format!("({} = {v})", fields.get(&l.0)?));
                if fields.insert(start + r.0, v.clone()).is_none() {
                    build.push(v);
                }
            }
            let names = build.join(", ");
            let mut hash = vec!["Hash".into(), format!("  Output: {names}")];
            child(
                &mut hash,
                vec![
                    range.scan(access, table, true)?,
                    format!("  Output: {names}"),
                ],
            );
            let target = match steps.last() {
                None => output.to_owned(),
                Some((_, _, next, _)) => {
                    let mut names = Vec::new();
                    for (l, _) in *next {
                        let name = fields.get(&l.0)?;
                        if !names.contains(name) {
                            names.push(name.clone());
                        }
                    }
                    names.join(", ")
                }
            };
            let mut parent = vec![
                "Hash Right Join".into(),
                format!("  Output: {target}"),
                format!("  Hash Cond: {}", conjunction(&terms)),
            ];
            child(&mut parent, lines);
            child(&mut parent, hash);
            lines = parent;
        }
        Some(lines)
    }
}
