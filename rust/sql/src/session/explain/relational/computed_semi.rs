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

//! Deparse the computed subject and its probes from the physical
//! semi join. The extra projection supplies the key, not a user column.
use super::*;
use plan::{Projection, ProjectionItem};
use scalar::{PhysicalExpr, PhysicalExprKind as Kind};

pub(in crate::session::explain) struct Labels {
    left: Range,
    probe: Range,
    right: Range,
    verbose: bool,
}

fn items(node: &Node) -> Option<(&Node, &[ProjectionItem])> {
    let Node::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    } = node
    else {
        return None;
    };
    Some((input, items))
}

fn names(range: &Range, access: &Access<'_>, table: &BindingId) -> Option<Vec<Option<String>>> {
    let binding = access.binding(table).ok()?;
    let (_, leaf) = binding.leaves().next()?;
    leaf.codec()
        .columns()
        .iter()
        .map(|col| {
            if col.visibility == catalog_types::ColumnVisibility::Hidden {
                return Some(None);
            }
            Some(Some(format!(
                "{}.{}",
                quote(range.alias.clone()),
                quote(String::from_utf8(col.name.clone()).ok()?)
            )))
        })
        .collect()
}

fn forward(item: &ProjectionItem) -> Option<usize> {
    let ProjectionItem::Forward(slot) = item else {
        return None;
    };
    Some(slot.0)
}

fn assignment(expr: &PhysicalExpr) -> &PhysicalExpr {
    if let Kind::AssignSqlValue { input, .. } = expr.kind() {
        input
    } else {
        expr
    }
}

impl Labels {
    pub(super) fn capture(q: &Query<'_>, verbose: bool) -> Option<Self> {
        let [lhs] = q.relations.as_slice() else {
            return None;
        };
        let [first, last] = q.subqueries.as_slice() else {
            return None;
        };
        let [probe] = first.relations.as_slice() else {
            return None;
        };
        let [rhs] = last.relations.as_slice() else {
            return None;
        };
        let [Predicate::Compare {
            left: Expr::Case(_),
            right: Expr::Quantified { any: true, .. },
            ..
        }] = q.filter.as_slice()
        else {
            return None;
        };
        Some(Self {
            left: Range::new(lhs)?,
            probe: Range::new(probe)?,
            right: Range::new(rhs)?,
            verbose,
        })
    }

    pub(super) fn render(
        self,
        access: &Access<'_>,
        root: &Node,
        node: &Node,
    ) -> Option<Vec<String>> {
        let Node::SubqueryFilter {
            outer,
            inner: Inner::Table(rhs),
            predicates,
            test:
                SubqueryTest::Quantified {
                    comparison,
                    any: true,
                    membership,
                    ..
                },
        } = node
        else {
            return None;
        };
        if !predicates.is_empty() {
            return None;
        }
        let (applied, projection) = items(outer)?;
        let (ProjectionItem::Compute { expr, .. }, base_items) = projection.split_last()? else {
            return None;
        };
        let width = base_items.len();
        let Kind::NativeCompare(scalar::Comparison::Eq, _, left, right) = comparison.kind() else {
            return None;
        };
        if left.input_slot()?.0 != width {
            return None;
        }
        let right_slot = right.input_slot()?.0.checked_sub(width + 1)?;
        let Node::ScalarApply {
            outer: source,
            probes,
        } = applied
        else {
            return None;
        };
        let [probe] = probes.as_slice() else {
            return None;
        };
        if !probe.independent || !matches!(probe.kind, plan::ProbeKind::Array(_)) {
            return None;
        }
        let (Node::BindOuter { input }, [item]) = items(&probe.input)? else {
            return None;
        };
        let Node::Scan { table, .. } = &**input else {
            return None;
        };
        let probe_slot = forward(item)?.checked_sub(width)?;
        let inner = names(&self.right, access, rhs)?;
        let rhs_key = inner.get(right_slot)?.as_ref()?;
        let probe_key = names(&self.probe, access, table)?
            .get(probe_slot)?
            .clone()?;
        let fields = names(&self.left, access, base(source)?)?;
        let (_, outputs) = items(root)?;
        let output = outputs
            .iter()
            .map(|item| fields.get(forward(item)?)?.clone())
            .collect::<Option<Vec<_>>>()?
            .join(", ");
        let Kind::Case {
            selector: None,
            arms,
            otherwise: Some(other),
            ..
        } = expr.kind()
        else {
            return None;
        };
        let [(when, then)] = arms.as_slice() else {
            return None;
        };
        let Kind::Truth(cond) = when.kind() else {
            return None;
        };
        let Kind::ArrayAccess {
            array,
            key,
            membership: true,
            ..
        } = cond.kind()
        else {
            return None;
        };
        if array.input_slot()?.0 != width {
            return None;
        }
        let term = fields.get(key.input_slot()?.0)?.as_ref()?;
        let result = fields.get(assignment(then).input_slot()?.0)?.as_ref()?;
        let mut null = assignment(other);
        while let Kind::Convert { input, .. } = null.kind() {
            null = input;
        }
        if !matches!(null.kind(),Kind::Constant(v) if v.is_null()) {
            return None;
        }
        let ty = expr.result_type().oid().display_name();
        let condition=format!("(CASE WHEN (ANY ({term} = (hashed SubPlan any_1).col1)) THEN {result} ELSE NULL::{ty} END = {rhs_key})");
        let mut lines = Vec::new();
        let hash = membership.is_some();
        lines.push(
            if hash {
                "Hash Join"
            } else {
                "Nested Loop Semi Join"
            }
            .to_owned(),
        );
        if self.verbose {
            lines.push(format!("  Output: {output}"));
        }
        if hash && self.verbose {
            lines.push("  Inner Unique: true".into());
        }
        let label = if hash { "Hash Cond" } else { "Join Filter" };
        lines.push(format!("  {label}: {condition}"));
        lines.push(format!(
            "  ->  {}",
            self.left.path(access, source, self.verbose)?
        ));
        if self.verbose {
            lines.push(format!(
                "        Output: {}",
                fields.into_iter().flatten().collect::<Vec<_>>().join(", ")
            ));
        }
        let indent = if hash {
            lines.push("  ->  Hash".to_owned());
            if self.verbose {
                lines.push(format!("        Output: {rhs_key}"));
            }
            lines.push("        ->  HashAggregate".to_owned());
            if self.verbose {
                lines.push(format!("              Output: {rhs_key}"));
            }
            lines.push(format!("              Group Key: {rhs_key}"));
            "              "
        } else {
            "  "
        };
        lines.push(format!(
            "{indent}->  {}",
            self.right.scan(access, rhs, self.verbose)?
        ));
        if self.verbose {
            lines.push(format!(
                "{indent}      Output: {}",
                inner.into_iter().flatten().collect::<Vec<_>>().join(", ")
            ));
        }
        lines.push("  SubPlan any_1".to_owned());
        lines.push(format!(
            "    ->  {}",
            self.probe.path(access, input, self.verbose)?
        ));
        if self.verbose {
            lines.push(format!("          Output: {probe_key}"));
        }
        Some(lines)
    }
}
