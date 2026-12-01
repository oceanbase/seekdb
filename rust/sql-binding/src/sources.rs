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

use std::ops::Range;

use sql_parser::{
    query::{JoinConstraint, NamedTable},
    JoinKind, Node,
};

use crate::predicate::{Conditions, Predicate};
use crate::{
    append_relation, read_relations, BindError, CatalogSnapshot, ColumnScope, QueryContext,
    RelationId, ScopedTable,
};

#[derive(Clone, Copy)]
pub struct SourceId(pub usize);

pub struct Sources {
    pub nodes: Vec<(SourceId, Source)>,
    pub roots: Vec<SourceId>,
}

pub enum Source {
    Table(RelationId),
    Join {
        kind: JoinKind,
        left: SourceId,
        right: SourceId,
        conditions: Vec<Predicate>,
    },
}

pub(crate) struct SourceInput<'sql> {
    names: Vec<NamedTable<'sql>>,
    nodes: Vec<(SourceId, SourceInputNode<'sql>)>,
    roots: Vec<SourceId>,
}

pub(crate) struct BoundFrom<'sql> {
    pub(crate) scope: Vec<ScopedTable<'sql>>,
    pub(crate) sources: Sources,
}

enum SourceInputNode<'sql> {
    Table,
    Join {
        kind: JoinKind,
        left: SourceId,
        right: SourceId,
        tables: Range<usize>,
        right_start: usize,
        conditions: Conditions<'sql>,
    },
}

enum Visit<'sql> {
    Enter(&'sql Node),
    FinishJoin(SourceId, JoinKind, Conditions<'sql>),
}

struct Subtree {
    id: SourceId,
    first_table: usize,
}

impl<'sql> SourceInput<'sql> {
    pub(crate) fn read(roots: &'sql [Node]) -> Option<Self> {
        let mut input = Self {
            names: Vec::new(),
            nodes: Vec::new(),
            roots: Vec::with_capacity(roots.len()),
        };
        let mut next_id = 0;
        let mut pending = Vec::new();
        let mut completed = Vec::new();
        for root in roots {
            pending.push(Visit::Enter(root));
            while let Some(visit) = pending.pop() {
                match visit {
                    Visit::Enter(node) => {
                        let id = SourceId(next_id);
                        next_id += 1;
                        if let Some(table) = node.as_named_table() {
                            completed.push(Subtree {
                                id,
                                first_table: input.names.len(),
                            });
                            input.names.push(table);
                            input.nodes.push((id, SourceInputNode::Table));
                        } else {
                            let join = node.as_joined_table()?;
                            let conditions = match join.constraint {
                                JoinConstraint::None => Conditions::default(),
                                JoinConstraint::On(node) => Conditions::read(Some(node))?,
                                JoinConstraint::Using(_) | JoinConstraint::Natural => return None,
                            };
                            pending.push(Visit::FinishJoin(id, join.kind, conditions));
                            pending.push(Visit::Enter(join.right));
                            pending.push(Visit::Enter(join.left));
                        }
                    }
                    Visit::FinishJoin(id, kind, conditions) => {
                        let right = completed.pop().expect("right join input");
                        let left = completed.pop().expect("left join input");
                        input.nodes.push((
                            id,
                            SourceInputNode::Join {
                                kind,
                                left: left.id,
                                right: right.id,
                                tables: left.first_table..input.names.len(),
                                right_start: right.first_table,
                                conditions,
                            },
                        ));
                        completed.push(Subtree {
                            id,
                            first_table: left.first_table,
                        });
                    }
                }
            }
            input.roots.push(completed.pop().expect("FROM root").id);
        }
        Some(input)
    }

    pub(crate) fn bind<C: CatalogSnapshot>(
        self,
        context: QueryContext<'_>,
        catalog: &mut C,
    ) -> Result<Option<BoundFrom<'sql>>, BindError<C::Error>> {
        let count = self.names.len();
        let Some(mut lookups) = read_relations(self.names, context, catalog) else {
            return Ok(None);
        };
        let mut scope = Vec::with_capacity(count);
        let mut nodes = Vec::with_capacity(self.nodes.len());
        for (id, node) in self.nodes {
            let source = match node {
                SourceInputNode::Table => {
                    let (source, lookup) = lookups.next().expect("catalog lookup for FROM table");
                    let Some(relation) = append_relation(&mut scope, source, lookup, context)?
                    else {
                        return Ok(None);
                    };
                    Source::Table(relation)
                }
                SourceInputNode::Join {
                    kind,
                    left,
                    right,
                    tables,
                    right_start,
                    conditions,
                } => {
                    let Some(conditions) =
                        conditions.bind(&scope[tables.clone()], context, ColumnScope::On)?
                    else {
                        return Ok(None);
                    };
                    let nullable = match kind {
                        JoinKind::Left => right_start..tables.end,
                        JoinKind::Right => tables.start..right_start,
                        JoinKind::Full => tables,
                        _ => 0..0,
                    };
                    for table in &mut scope[nullable] {
                        table.null_extended = true;
                    }
                    Source::Join {
                        kind,
                        left,
                        right,
                        conditions,
                    }
                }
            };
            nodes.push((id, source));
        }
        Ok(Some(BoundFrom {
            scope,
            sources: Sources {
                nodes,
                roots: self.roots,
            },
        }))
    }
}
