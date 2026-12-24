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

//! Expand stored definitions and virtual columns in the caller's scope.

use query::Query;

mod generated;
pub use generated::{expand_virtuals, expand_write, nullable_inputs};

/// Expand each range-table entry independently, keeping the outer scope
/// and projection intact. Siblings may reference the same view.
pub fn expand<E>(
    block: &mut Query<'_>,
    resolve: &mut impl FnMut(
        &query::RelationRef<'_>,
        &[query::codec::Oid],
    ) -> Result<Option<Box<Query<'static>>>, E>,
) -> Result<(), E> {
    expand_block(block, resolve, &mut Vec::new())
}

fn expand_block<E>(
    block: &mut Query<'_>,
    resolve: &mut impl FnMut(
        &query::RelationRef<'_>,
        &[query::codec::Oid],
    ) -> Result<Option<Box<Query<'static>>>, E>,
    path: &mut Vec<query::codec::Oid>,
) -> Result<(), E> {
    use query::{RangeTableEntry as Entry, SetInput};
    for mut entry in std::mem::take(&mut block.relations) {
        match &mut entry {
            Entry::Table(table) => {
                if let Some(mut child) = resolve(table, path)? {
                    path.push(table.id);
                    expand_block(&mut child, resolve, path)?;
                    path.pop();
                    let Entry::Table(table) = entry else {
                        unreachable!()
                    };
                    entry = Entry::View {
                        table,
                        query: child,
                    };
                }
            }
            Entry::Derived { query, .. } => expand_block(query, resolve, path)?,
            _ => {}
        }
        block.relations.push(entry);
    }
    for child in &mut block.subqueries {
        expand_block(child, resolve, path)?;
    }
    for cte in &mut block.common_tables {
        expand_block(&mut cte.query, resolve, path)?;
    }
    if let Some(set) = &mut block.set {
        match &mut set.input {
            SetInput::Compound(branches) => {
                for branch in branches {
                    expand_block(&mut branch.query, resolve, path)?;
                }
            }
            SetInput::Recursive(branches, _) => {
                // The working relation has no storage of its own. Resolve
                // and authorize the real inputs of both arms as usual.
                for branch in branches.iter_mut() {
                    expand_block(branch, resolve, path)?;
                }
            }
            SetInput::Values { .. } => {}
        }
    }
    Ok(())
}
