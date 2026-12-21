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

//! Positive membership against a single materialized key. Plan both sides
//! before opening either scan. Only a declared order survives the CTE fence.
use super::*;
use crate::rows::BindingId;
use crate::select::ReadCatalog;
use catalog::Oid;
use executor::plan::{
    AggregateExpr, IndexSearch, Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput,
    PhysicalPlan, PrimaryKeySelection, PrimaryScan, Projection, ProjectionItem, ScanAccess,
    SortKey, SubqueryTest, TupleSearch,
};
use scalar::InputSlot;
use sql_types::postgres::identifier::quote;
type Node = PhysicalNode<BindingId, Oid>;

pub(in crate::session::write) fn candidate(query: QuerySource<'_>) -> bool {
    let clause = query.node.with_clause();
    let mut defs = clause.definitions();
    if clause.is_recursive() || defs.len() != 1 {
        return false;
    }
    let Some(def) = defs.next() else { return false };
    // A data-modifying definition is always materialized, even when the
    // optional SELECT materialization flag is absent.
    if (!def.materialized && def.query.as_query().is_some()) || def.query.has_command_with() {
        return false;
    }
    let Some(body) = query.node.as_query() else {
        return false;
    };
    if body.sources().len() != 1 || body.projections().len() != 1 {
        return false;
    }
    let Some((_, sub, false)) = body
        .filter()
        .and_then(|f| f.as_node().membership_subquery())
    else {
        return false;
    };
    let Some(sub) = sub.as_query() else {
        return false;
    };
    matches!(sub.sources(),[entry] if entry.as_named_query_table().is_some_and(|t| t.name.as_text()==def.name.as_text()))
}

struct Path {
    index: Oid,
    scan: String,
    key: String,
    range: String,
    rows: f32,
}

fn ident(bytes: &[u8]) -> Option<String> {
    Some(quote(std::str::from_utf8(bytes).ok()?.to_owned()))
}

impl Path {
    fn find(
        access: &Access<'_>,
        syntax: &parser::Node,
        node: &Node,
        slot: InputSlot,
    ) -> Option<Self> {
        let Node::Scan {
            table,
            access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
        } = node
        else {
            return None;
        };
        let rel = access.resolve(table).ok()?;
        let column = rel.codec().columns().get(slot.0)?;
        let key = ident(&column.name)?;
        let index = access
            .covering_index(table, &[column.id], &[column.id])
            .ok()??;
        if index.fetch_heap || index.positions != [0] {
            return None;
        }
        let info = rel.indexes().iter().find(|i| i.oid == index.storage)?;
        let index_name = ident(&info.name)?;
        let [entry] = syntax.as_query()?.sources() else {
            return None;
        };
        let table_name = entry.as_named_query_table()?;
        let name = quote(rel.name.clone());
        let range = table_name
            .alias
            .map(|a| ident(a.as_text()))
            .unwrap_or(Some(name.clone()))?;
        let label = if range == name {
            name
        } else {
            format!("{name} {range}")
        };
        let rows = access
            .resolver()
            .ok()?
            .estimated_rows(table.version.oid)
            .ok()?
            .unwrap_or(1000.0);
        Some(Self {
            index: index.storage,
            key,
            range,
            rows,
            scan: format!("Index Only Scan using {index_name} on {label}"),
        })
    }

    fn full_scan(&self) -> ScanAccess<Oid> {
        ScanAccess::Secondary {
            index: self.index,
            key: IndexSearch::Tuple(TupleSearch {
                heap: None,
                comparison: scalar::Comparison::Eq,
                bound: Vec::new(),
                bitmap: false,
            }),
        }
    }
}

fn projection(node: &Node) -> Option<(&Node, InputSlot, bool)> {
    let (node, ordered) = match node {
        Node::Sort { input, keys, .. } if matches!(keys.as_slice(),[key] if !key.descending && !key.nulls_first && key.slot.0==0) => {
            (input.as_ref(), true)
        }
        _ => (node, false),
    };
    let Node::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    } = node
    else {
        return None;
    };
    let [ProjectionItem::Forward(slot)] = items.as_slice() else {
        return None;
    };
    Some((input, *slot, ordered))
}

fn filter(root: &mut Node) -> Option<&mut Node> {
    let Node::Aggregate {
        keys, input, sets, ..
    } = root
    else {
        return None;
    };
    if !keys.is_empty() || !sets.is_empty() {
        return None;
    }
    let Node::Projection {
        input,
        expressions: Projection::Prefix(0),
    } = input.as_mut()
    else {
        return None;
    };
    Some(input)
}

enum Strategy {
    Hash,
    Merge,
    Probe,
}

pub(super) struct Choice {
    name: String,
    field: String,
    producer: String,
    write: bool,
    outer: Path,
    strategy: Strategy,
}

impl Choice {
    fn build(
        source: &Access<'_>,
        scope: &Access<'_>,
        query: QuerySource<'_>,
        common: &CommonRows,
        producer: &mut Operation,
        main: &mut Operation,
    ) -> Option<Self> {
        let def = query.node.with_clause().definitions().next()?;
        let name = ident(&common.name)?;
        let [column] = common.columns.as_slice() else {
            return None;
        };
        let field = ident(&column.name)?;
        let Operation::Read(plan) = main else {
            return None;
        };
        let node = filter(plan.root_mut())?;
        let Node::SubqueryFilter {
            outer,
            inner: Inner::Table(table),
            predicates,
            test:
                SubqueryTest::Quantified {
                    comparison,
                    any: true,
                    membership: Some((left, right)),
                    ..
                },
        } = node
        else {
            return None;
        };
        if !predicates.is_empty() || right.0 != 0 || table.common_slot() != Some(0) {
            return None;
        }
        let path = Path::find(scope, query.node, outer, *left)?;
        let Node::Scan { table: base, .. } = outer.as_ref() else {
            return None;
        };
        let enabled = |key| scope.settings.is_none_or(|(_, s)| s.boolean(key));
        let (strategy, label) = match producer {
            Operation::Read(read) => {
                let (scan, slot, ordered) = projection(read.root())?;
                let input = Path::find(source, def.query, scan, slot)?;
                // Probe both covering paths in key order when available.
                // Hashing avoids a sort when the producer has no pathkeys.
                let hash = enabled(variables::Key::EnableHashjoin);
                let ordered_merge = ordered && enabled(variables::Key::EnableMergejoin);
                // Compare a traversal per materialized key to scanning
                // the preserved side. Duplicates can only reduce probes.
                let probes = input.rows.max(1.0) * (path.rows.max(2.0).log2() + 1.0);
                let strategy = if probes < path.rows
                    && enabled(variables::Key::EnableNestloop)
                    && enabled(variables::Key::EnableHashagg)
                {
                    Strategy::Probe
                } else if ordered_merge {
                    Strategy::Merge
                } else if hash {
                    Strategy::Hash
                } else {
                    return None;
                };
                let root = read.root_mut();
                if ordered {
                    let Node::Sort { input, .. } = mem::replace(root, Node::OneRow) else {
                        unreachable!()
                    };
                    *root = *input;
                }
                let Node::Projection { input: child, .. } = root else {
                    unreachable!()
                };
                let Node::Scan { access, .. } = child.as_mut() else {
                    unreachable!()
                };
                *access = input.full_scan();
                (strategy, input.scan)
            }
            Operation::Write { plan, merge: false }
                if enabled(variables::Key::EnableNestloop)
                    && enabled(variables::Key::EnableHashagg)
                    && path.rows > 1.0 =>
            {
                let expr = def.query.default_insert()?.1?;
                expr.column_path()?;
                let ModifyTarget::Table(id) = &plan.target.table else {
                    return None;
                };
                let rel = source.resolve(id).ok()?;
                if rel.has_rules || !plan.target.views.is_empty() {
                    return None;
                }
                (
                    Strategy::Probe,
                    format!("Insert on {}", quote(rel.name.clone())),
                )
            }
            _ => return None,
        };
        let mut condition = JoinCondition {
            reuse: InnerReuse::Scan,
            on_probes: Vec::new(),
            lateral: false,
            parent_width: 0,
            predicates: vec![comparison.clone()],
            output: JoinOutput::Semi,
            left_nulls: None,
        };
        *node = match strategy {
            Strategy::Probe => {
                // Reverse the join after eliminating repeated search keys.
                // Index hits preserve all duplicates from the original outer.
                condition.output = JoinOutput::Matches;
                condition.predicates.clear();
                let distinct = Node::Aggregate {
                    hashed: true,
                    input: Box::new(Node::Scan {
                        table: *table,
                        access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
                    }),
                    input_layout: sql_types::RowLayout::new(vec![column.descriptor.clone()]).into(),
                    keys: vec![SortKey {
                        slot: *right,
                        descending: false,
                        nulls_first: false,
                        comparison: Default::default(),
                    }],
                    sets: Vec::new(),
                    expressions: vec![AggregateExpr::GroupKey(*right)],
                };
                condition.lateral = true;
                let probe = Node::Scan {
                    table: *base,
                    access: ScanAccess::Secondary {
                        index: path.index,
                        key: IndexSearch::Outer {
                            slot: *right,
                            position: 0,
                            covered: true,
                        },
                    },
                };
                Node::Join {
                    condition,
                    outer: Box::new(distinct),
                    inner: Inner::Query(Box::new(PhysicalPlan {
                        root: probe,
                        output: scope.resolve(base).ok()?.codec().layout().clone(),
                    })),
                    method: JoinMethod::NestedLoop { probe: None },
                }
            }
            _ => {
                let method = match strategy {
                    Strategy::Hash => JoinMethod::Hash {
                        outer: vec![*left],
                        inner: *right,
                    },
                    _ => JoinMethod::Merge {
                        keys: vec![(*left, *right)],
                    },
                };
                Node::Join {
                    outer: Box::new(Node::Scan {
                        table: *base,
                        access: path.full_scan(),
                    }),
                    inner: Inner::Table(*table),
                    method,
                    condition,
                }
            }
        };
        Some(Self {
            name,
            field,
            producer: label,
            write: matches!(producer, Operation::Write { .. }),
            outer: path,
            strategy,
        })
    }

    fn lines(&self) -> Vec<String> {
        let name = &self.name;
        let path = &self.outer;
        let mut lines = vec!["Aggregate".into(), format!("  CTE {name}")];
        lines.push(format!("    ->  {}", self.producer));
        if self.write {
            lines.push("          ->  Result".into());
        }
        let field = format!("{name}.{}", self.field);
        let scan = &path.scan;
        match self.strategy {
            Strategy::Probe => lines.extend([
                "  ->  Nested Loop".into(),
                "        ->  HashAggregate".into(),
                format!("              Group Key: {field}"),
                format!("              ->  CTE Scan on {name}"),
                format!("        ->  {scan}"),
                format!("              Index Cond: ({} = {field})", path.key),
            ]),
            _ => {
                let hash = matches!(self.strategy, Strategy::Hash);
                let method = if hash { "Hash" } else { "Merge" };
                lines.push(format!("  ->  {method} Semi Join"));
                lines.push(format!(
                    "        {method} Cond: ({}.{} = {field})",
                    path.range, path.key
                ));
                lines.push(format!("        ->  {scan}"));
                if hash {
                    lines.push("        ->  Hash".into());
                }
                let indent = if hash { "              " } else { "        " };
                lines.push(format!("{indent}->  CTE Scan on {name}"));
            }
        }
        lines
    }
}

pub(super) fn optimize(
    access: &Access<'_>,
    query: QuerySource<'_>,
    common: &[CommonRows],
    commands: &mut [Command],
) -> Option<Choice> {
    let [first, main] = commands else { return None };
    let [cte] = common else { return None };
    let source = access.with_common(&[]);
    let scope = access.with_common(common);
    source.bindings.replace(mem::take(&mut first.bindings));
    scope.bindings.replace(mem::take(&mut main.bindings));
    let result = Choice::build(
        &source,
        &scope,
        query,
        cte,
        &mut first.operation,
        &mut main.operation,
    );
    first.bindings = source.bindings.take();
    main.bindings = scope.bindings.take();
    result
}

pub(in crate::session) fn explain(
    access: &Access<'_>,
    query: QuerySource<'_>,
    types: Parameters<'_>,
) -> error::Result<Option<Vec<String>>> {
    if !candidate(query) {
        return Ok(None);
    }
    let (common, mut commands, _) = bind_group(access, None, ExecContext::default(), query, types)?;
    Ok(optimize(access, query, &common, &mut commands).map(|choice| choice.lines()))
}
