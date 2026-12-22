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

use crate::session::ReadPlan;
use query::{ColumnRef, Expr, RangeTableEntry, Source};
use sql_types::postgres::identifier::quote;

pub(super) struct Output {
    targets: Vec<String>,
    inputs: Vec<Vec<String>>,
}

impl Output {
    pub(super) fn bind(
        query: &query::Query<'_>,
        columns: &[catalog_types::Column],
    ) -> Option<Self> {
        if !query.filter.is_empty() {
            return None;
        }
        let keys = match query.sources.single_root()? {
            Source::Table(_) => &[][..],
            Source::Join {
                kind: query::JoinKind::Full,
                keys,
                ..
            } => keys.as_slice(),
            _ => return None,
        };
        let mut inputs = Vec::new();
        let ident = |s: &[u8]| quote(String::from_utf8_lossy(s).into_owned());
        for relation in &query.relations {
            let RangeTableEntry::Table(table) = relation else {
                return None;
            };
            let range = ident(table.alias.as_deref().unwrap_or(&table.name));
            inputs.push(
                columns
                    .iter()
                    .map(|c| {
                        let name = ident(&c.name);
                        if query.relations.len() == 1 {
                            name
                        } else {
                            format!("{range}.{name}")
                        }
                    })
                    .collect::<Vec<_>>(),
            );
        }
        let column = |reference: &ColumnRef| {
            let ColumnRef::Column(var) = reference else {
                return None;
            };
            let id = var.catalog_id()?.0;
            let slot = columns.iter().position(|c| c.id == id)?;
            inputs.get(var.relation.0)?.get(slot).cloned()
        };
        let mut targets = Vec::new();
        for target in &query.projection {
            targets.push(match &target.expression {
                Expr::Column(ColumnRef::Coalesced { index, .. }) => {
                    let key = keys
                        .iter()
                        .filter_map(|key| key.coalesced.as_ref())
                        .find(|key| key.index == *index)?;
                    format!("COALESCE({}, {})", column(&key.left)?, column(&key.right)?)
                }
                Expr::Column(reference) => column(reference)?,
                _ => return None,
            });
        }
        Some(Self { targets, inputs })
    }

    pub(super) fn describe(self, plan: &ReadPlan, verbose: bool) -> Option<Vec<String>> {
        let mut lines = Vec::new();
        if plan
            .sequential_scan()
            .is_some_and(|scan| scan.is_transition())
        {
            lines.push("Named Tuplestore Scan".to_owned());
            if verbose {
                lines.push(format!("  Output: {}", self.targets.join(", ")));
            }
            return Some(lines);
        }
        let ((left, a), (right, b)) = plan.full_hash_join()?;
        if !left.is_transition() || !right.is_transition() {
            return None;
        }
        let [outer, inner] = self.inputs.as_slice() else {
            return None;
        };
        lines.push("Hash Full Join".to_owned());
        if verbose {
            lines.push(format!("  Output: {}", self.targets.join(", ")));
        }
        lines.push(format!(
            "  Hash Cond: ({} = {})",
            outer.get(a)?,
            inner.get(b)?
        ));
        lines.push("  ->  Named Tuplestore Scan".to_owned());
        if verbose {
            lines.push(format!("        Output: {}", outer.join(", ")));
        }
        lines.push("  ->  Hash".to_owned());
        if verbose {
            lines.push(format!("        Output: {}", inner.join(", ")));
        }
        lines.push("        ->  Named Tuplestore Scan".to_owned());
        if verbose {
            lines.push(format!("              Output: {}", inner.join(", ")));
        }
        Some(lines)
    }
}
