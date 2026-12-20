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

//! Prove which grouping columns are determined by retained keys.
use super::{LogicalPlan, PlanCatalog, ProjectionSpec};
use query::{ColumnRef, Comparison, Expr, JoinKind, Predicate, Var};

fn column(e: &Expr) -> Option<&Var> {
    match e {
        Expr::Column(ColumnRef::Column(var)) => Some(var),
        _ => None,
    }
}

pub(super) fn reduce<C: PlanCatalog>(
    node: &LogicalPlan<'_>,
    catalog: &C,
    spec: &mut ProjectionSpec<'_>,
) -> Result<(), C::Error> {
    let vars = spec
        .group_keys
        .iter()
        .map(|k| match &k.expression {
            Expr::OutputRef { index, .. } => column(&spec.projection.get(index.0)?.expression),
            e => column(e),
        })
        .collect::<Option<Vec<_>>>();
    let Some(vars) = vars else { return Ok(()) };
    let mut drop = Vec::new();
    let mut visit = |scan: &LogicalPlan<'_>| -> Result<(), C::Error> {
        let LogicalPlan::Scan {
            relation, table, ..
        } = scan
        else {
            return Ok(());
        };
        let fields = vars
            .iter()
            .enumerate()
            .filter_map(|(pos, var)| {
                if var.relation != *relation {
                    return None;
                }
                Some((pos, var.catalog_id()?.0))
            })
            .collect::<Vec<_>>();
        if fields.len() > 1 {
            let ids = fields.iter().map(|(_, id)| *id).collect::<Vec<_>>();
            if let Some(key) = catalog.grouping_key(table, &ids)? {
                drop.extend(
                    fields
                        .iter()
                        .filter(|(_, id)| !key.contains(id))
                        .map(|(pos, _)| *pos),
                );
            }
        }
        Ok(())
    };
    match node {
        LogicalPlan::Scan { .. } => visit(node)?,
        LogicalPlan::Join {
            left,
            right,
            kind,
            conditions,
            ..
        } => {
            // A NULL-extended row need not have a matching base row.
            if !matches!(kind, JoinKind::Right | JoinKind::Full) {
                visit(left)?;
            }
            if !matches!(kind, JoinKind::Left | JoinKind::Full) {
                visit(right)?;
            }
            if matches!(kind, JoinKind::Inner | JoinKind::Straight) {
                for cond in conditions {
                    let Predicate::Compare {
                        operator,
                        left,
                        right,
                        ..
                    } = cond
                    else {
                        continue;
                    };
                    if super::access::key_comparison(*operator) != Some(Comparison::Eq) {
                        continue;
                    }
                    let (Some(a), Some(b)) = (column(left), column(right)) else {
                        continue;
                    };
                    if a.column_type.sql_type != b.column_type.sql_type {
                        continue;
                    }
                    let (Some(i), Some(j)) = (
                        vars.iter().position(|v| *v == a),
                        vars.iter().position(|v| *v == b),
                    ) else {
                        continue;
                    };
                    if i != j && !drop.contains(&i) && !drop.contains(&j) {
                        drop.push(i.max(j));
                    }
                }
            }
        }
        _ => return Ok(()),
    }
    if drop.len() < vars.len() {
        spec.hash_group = true;
        spec.dependent_keys = drop;
    }
    Ok(())
}
