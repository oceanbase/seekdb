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

use query::{codec::Oid, BoundMerge, BoundStatement, Query, QueryBlock, RelationRef};
use std::collections::BTreeSet;

mod generated;
pub mod write;
pub use generated::{expand_virtuals, expand_write, nullable_inputs};

/// The SQL adapter provides the lookup appropriate for each command.
/// No catalog, session, or physical plan type crosses this boundary.
type ViewLookup<'a, E> = dyn FnMut(&RelationRef<'_>, Option<Oid>) -> Result<Option<Box<Query<'static>>>, E> + 'a;

type ActionLookup<'a, T, A, E> = dyn FnMut(&T, Option<&query::Expr>, A) -> Result<write::Event<T, A>, E> + 'a;

pub struct Read<'a, 'q, 'sql, E> {
    pub query: &'q mut Query<'sql>,
    /// Restrict lookups in the original query to known views. Stored
    /// queries must resolve every relation under their owner's privileges.
    pub root_views: Option<&'a BTreeSet<Oid>>,
    pub resolve: &'a mut ViewLookup<'a, E>,
}

pub struct Write<'a, T, A, E> {
    pub event: write::Event<T, A>,
    pub fire: &'a mut ActionLookup<'a, T, A, E>,
}

pub type Input<'a, 'q, 'sql, E, T = (), A = ()> =
    BoundStatement<Read<'a, 'q, 'sql, E>, Write<'a, T, A, E>, BoundMerge<T>>;
pub type Product<'a, 'sql, T> = BoundStatement<&'a mut Query<'sql>, write::Product<T>, BoundMerge<T>>;

impl<E> Rewriter<E> {
    /// A SELECT keeps its original scope. Rule expansion can suppress a
    /// write or emit several commands. MERGE keeps its arms together.
    pub fn rewrite<'a, 'sql, T, A>(&self, input: Input<'_, 'a, 'sql, E, T, A>) -> Result<Vec<Product<'a, 'sql, T>>, E> {
        match input {
            Input::Select(Read { query, root_views, resolve }) => {
                let mut visited = 0;
                expand_block(query.block_mut(), &mut Vec::new(), &mut |table, path| {
                    if path.is_empty() && root_views.is_some_and(|views| !views.contains(&table.id)) {
                        return Ok(None);
                    }
                    self.visit(ExpansionKind::View, path, &table.id, &mut visited)?;
                    resolve(table, path.last().copied())
                })?;
                Ok(vec![Product::Select(query)])
            }
            Input::Write(Write { event, fire }) => {
                Ok(self.write(event, fire)?.into_iter().map(Product::Write).collect())
            }
            Input::Merge(merge) => Ok(vec![Product::Merge(merge)]),
        }
    }
}

fn expand_block<E>(
    block: QueryBlock<'_, '_>,
    path: &mut Vec<Oid>,
    resolve: &mut impl FnMut(&RelationRef<'_>, &[Oid]) -> Result<Option<Box<Query<'static>>>, E>,
) -> Result<(), E> {
    use query::RangeTableEntry as Entry;
    for mut entry in std::mem::take(block.relations) {
        match entry {
            Entry::Table(table) => {
                entry = if let Some(mut child) = resolve(&table, path)? {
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

pub enum ExpansionKind {
    View,
    Rule,
}

pub enum Failure {
    InvalidViewColumn,
    Recursion(ExpansionKind),
    Limit(ExpansionKind),
}

/// Shared rewrite policy. Each invocation owns its expansion budget.
pub struct Rewriter<E> {
    fail: fn(Failure) -> E,
}

impl<E> Rewriter<E> {
    pub const fn new(fail: fn(Failure) -> E) -> Self {
        Self { fail }
    }

    fn visit<K: PartialEq>(&self, kind: ExpansionKind, path: &[K], key: &K, visited: &mut usize) -> Result<(), E> {
        if path.contains(key) {
            return Err((self.fail)(Failure::Recursion(kind)));
        }
        *visited += 1;
        if path.len() >= 32 || *visited > 4096 {
            return Err((self.fail)(Failure::Limit(kind)));
        }
        Ok(())
    }
}
