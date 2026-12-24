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

use query::{Query, SetInput};

mod generated;
pub mod write;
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
    use query::RangeTableEntry as Entry;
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
    for child in nested_queries(block) {
        expand_block(child, resolve, path)?;
    }
    Ok(())
}

/// View and virtual column expansion visit the same non-relation children.
/// Each pass handles range-table entries itself because opening a view
/// changes the authorization path and entering a relation changes scope.
fn nested_queries<'a, 'sql>(block: &'a mut Query<'sql>) -> impl Iterator<Item = &'a mut Query<'sql>> {
    let (compound, recursive): (&mut [_], &mut [_]) = match block.set.as_deref_mut().map(|set| &mut set.input) {
        Some(SetInput::Compound(branches)) => (branches.as_mut_slice(), &mut []),
        Some(SetInput::Recursive(branches, _)) => (&mut [], &mut branches[..]),
        Some(SetInput::Values { .. }) | None => (&mut [], &mut []),
    };
    block
        .subqueries
        .iter_mut()
        .chain(block.common_tables.iter_mut().map(|cte| &mut cte.query))
        .chain(compound.iter_mut().map(|branch| &mut branch.query))
        .chain(recursive)
}

pub enum Failure {
    Recursion,
    Limit,
}

/// Shared rewrite policy. Each invocation owns its expansion budget.
pub struct Rewriter<E> {
    fail: fn(Failure) -> E,
}

impl<E> Rewriter<E> {
    pub const fn new(fail: fn(Failure) -> E) -> Self {
        Self { fail }
    }

    fn visit<K: PartialEq>(&self, path: &[K], key: &K, visited: &mut usize) -> Result<(), E> {
        if path.contains(key) {
            return Err((self.fail)(Failure::Recursion));
        }
        *visited += 1;
        if path.len() >= 32 || *visited > 4096 {
            return Err((self.fail)(Failure::Limit));
        }
        Ok(())
    }
}
