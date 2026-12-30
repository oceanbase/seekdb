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

//! Expand stored definitions, automatic view writes and virtual columns in the caller's scope.

use query::{codec::Oid, Query, QueryBlock, RelationRef};
use std::collections::BTreeSet;

mod generated;
mod write;

pub use generated::{expand_virtuals, expand_write, nullable_inputs};
pub use write::{ViewChecks, ViewFilter, ViewProjection, WriteViewError};

pub const MAX_VIEW_DEPTH: usize = 128;

pub enum ViewError {
    Recursion(String),
    Limit,
}

/// Expand views in place. A caller binding a new query can identify its
/// views up front. Stored queries must resolve each source as its owner.
pub fn expand_views<E>(
    query: &mut Query<'_>,
    root_views: Option<&BTreeSet<Oid>>,
    mut resolve: impl FnMut(&mut RelationRef<'_>, Option<Oid>) -> Result<Option<Box<Query<'static>>>, E>,
    fail: impl Fn(ViewError) -> E,
) -> Result<(), E> {
    let mut visited = 0;
    expand_block(query.block_mut(), &mut Vec::new(), &mut |table, path| {
        if path.is_empty() && root_views.is_some_and(|views| !views.contains(&table.id)) {
            return Ok(None);
        }
        // Only ancestors imply recursion. Siblings may reuse the same view.
        if path.contains(&table.id) {
            return Err(fail(ViewError::Recursion(
                String::from_utf8_lossy(&table.name).into_owned(),
            )));
        }
        visited += 1;
        if visited > 4096 {
            return Err(fail(ViewError::Limit));
        }
        let expanded = resolve(table, path.last().copied())?;
        if expanded.is_some() && path.len() >= MAX_VIEW_DEPTH {
            return Err(fail(ViewError::Limit));
        }
        Ok(expanded)
    })
}

fn expand_block<E>(
    block: QueryBlock<'_, '_>,
    path: &mut Vec<Oid>,
    resolve: &mut impl FnMut(&mut RelationRef<'_>, &[Oid]) -> Result<Option<Box<Query<'static>>>, E>,
) -> Result<(), E> {
    use query::RangeTableEntry as Entry;
    for mut entry in std::mem::take(block.relations) {
        match entry {
            Entry::Table(mut table) => {
                entry = if let Some(mut child) = resolve(&mut table, path)? {
                    path.push(table.id);
                    expand_block(child.block_mut(), path, resolve)?;
                    path.pop();
                    Entry::View { table, query: child }
                } else {
                    Entry::Table(table)
                };
            }
            Entry::Derived { ref mut query, .. } => expand_block(query.block_mut(), path, resolve)?,
            _ => {}
        }
        block.relations.push(entry);
    }
    for child in block.nested_queries() {
        expand_block(child.block_mut(), path, resolve)?;
    }
    Ok(())
}
