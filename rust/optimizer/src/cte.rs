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

//! Resolve single-use common tables before query blocks are planned separately.
use crate::Unsupported;
use query::{CommonTableExpr, Query, RangeTableEntry, RelationRef, SetInput};

pub(super) fn localize<'sql>(
    block: &mut Query<'sql>,
) -> Result<Vec<RelationRef<'sql>>, Unsupported> {
    let mut unused = Vec::new();
    localize_ctes(block, &mut Vec::new(), &mut unused)?;
    Ok(unused)
}

/// Move each single-use WITH definition to the query block that scans it,
/// before planning separates subqueries from their lexical parents. The
/// binder counts nonempty WITH scopes, not SELECT nesting levels.
fn localize_ctes<'sql>(
    block: &mut Query<'sql>,
    scopes: &mut Vec<Vec<Option<CommonTableExpr<'sql>>>>,
    unused: &mut Vec<RelationRef<'sql>>,
) -> Result<(), Unsupported> {
    super::grouping::prune_source(block, unused);
    let definitions = std::mem::take(&mut block.common_tables);
    let count = definitions.len();
    for (index, mut definition) in definitions.into_iter().enumerate() {
        // A nonrecursive definition only sees its earlier siblings. The
        // first one sees exactly the parent scope, including shadowed names.
        localize_ctes(&mut definition.query, scopes, unused)?;
        if index == 0 {
            scopes.push(Vec::with_capacity(count));
        }
        scopes.last_mut().unwrap().push(Some(definition));
    }
    for relation in &mut block.relations {
        match relation {
            RangeTableEntry::CommonTable { reference, .. } => {
                // Never duplicate a definition: repeated evaluation can
                // change the result of a volatile query.
                let table = scopes
                    .iter_mut()
                    .rev()
                    .nth(reference.levels)
                    .and_then(|scope| scope.get_mut(reference.index))
                    .and_then(Option::take)
                    .ok_or(Unsupported)?;
                reference.levels = 0;
                reference.index = block.common_tables.len();
                block.common_tables.push(table);
            }
            RangeTableEntry::Derived { query, .. } => localize_ctes(query, scopes, unused)?,
            RangeTableEntry::View { query, .. } => localize_ctes(query, &mut Vec::new(), unused)?,
            _ => {}
        }
    }
    for child in &mut block.subqueries {
        localize_ctes(child, scopes, unused)?;
    }
    if let Some(set) = &mut block.set {
        if let SetInput::Compound(branches) = &mut set.input {
            for branch in branches {
                localize_ctes(&mut branch.query, scopes, unused)?;
            }
        }
    }
    if count != 0 {
        for table in scopes.pop().unwrap().into_iter().flatten() {
            collect_unused(table.query, unused);
        }
    }
    Ok(())
}

// Unreferenced definitions are still bound and authorized. Account for
// exactly their base table handles without executing or planning them.
fn collect_unused<'sql>(block: Query<'sql>, unused: &mut Vec<RelationRef<'sql>>) {
    for relation in block.relations {
        match relation {
            RangeTableEntry::Table(table) => unused.push(table),
            RangeTableEntry::Derived { query, .. } | RangeTableEntry::View { query, .. } => {
                collect_unused(*query, unused)
            }
            _ => {}
        }
    }
    for table in block.common_tables {
        collect_unused(table.query, unused);
    }
    for child in block.subqueries {
        collect_unused(child, unused);
    }
    if let Some(set) = block.set {
        if let SetInput::Compound(branches) = set.input {
            for branch in branches {
                collect_unused(branch.query, unused);
            }
        }
    }
}
