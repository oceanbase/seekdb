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

//! Compare the cost of returning a prefix of the aligned join paths.
use super::*;
use executor::plan::{HeapFetch, IndexSearch, ScanAccess, SortKey, TupleSearch};

pub(in super::super) struct Request {
    keys: [u64; 2],
    predicate: Predicate,
    inner_key: Expr,
    order: Option<SortKey>,
    demand: f32,
    kind: JoinKind,
}

impl Request {
    pub(in super::super) fn choose(
        node: &LogicalPlan<'_>,
        spec: &ProjectionSpec<'_>,
        limit: optimizer::RowLimit,
    ) -> Option<Self> {
        let count = limit.count?;
        let LogicalPlan::Join {
            left,
            right,
            kind,
            conditions,
            on_probes,
            lock: None,
        } = node
        else {
            return None;
        };
        if count == 0
            || !matches!(kind, JoinKind::Inner | JoinKind::Left)
            || !on_probes.is_empty()
            || spec.distinct
            || !spec.group_keys.is_empty()
            || !spec.having.is_empty()
            || spec.lock.is_some()
            || plain_scan(left)? != 0
            || plain_scan(right)? != 1
        {
            return None;
        }
        let pred = match (conditions.as_slice(), spec.filter.as_slice()) {
            ([p], []) => p,
            ([], [p]) if *kind == JoinKind::Inner => p,
            _ => return None,
        };
        let [a, b] = projected::levels::equality(pred)?;
        let ty = &a.column_type.sql_type;
        if ty != &b.column_type.sql_type
            || !(ty.is_signed_integer()
                || matches!(ty.oid(), sql_types::Oid::VARCHAR | sql_types::Oid::TEXT))
        {
            return None;
        }
        let keys = [a.catalog_id()?.0, b.catalog_id()?.0];
        let ordered = !spec.order.is_empty();
        for entry in &spec.projection {
            let Expr::Column(ColumnRef::Column(var)) = &entry.expression else {
                return None;
            };
            if ordered && *keys.get(var.relation.0)? != var.catalog_id()?.0 {
                return None;
            }
        }
        let order = match spec.order.as_slice() {
            [] => None,
            [sort]
                if a.column_type.sql_type.is_signed_integer()
                    && sort.nulls_first == sort.descending
                    && matches!(sort.comparison, sql_types::query::SortComparison::Default) =>
            {
                let Expr::Column(ColumnRef::Column(var)) = (match &sort.expression {
                    Expr::OutputRef { index, .. } => &spec.projection.get(index.0)?.expression,
                    e => e,
                }) else {
                    return None;
                };
                if var.relation.0 != 0 || var.catalog_id()?.0 != keys[0] {
                    return None;
                }
                Some(SortKey {
                    comparison: sort.comparison,
                    slot: InputSlot(0),
                    descending: sort.descending,
                    nulls_first: sort.nulls_first,
                })
            }
            _ => return None,
        };
        Some(Self {
            keys,
            predicate: pred.clone(),
            inner_key: Expr::Column(ColumnRef::Column(b.clone())),
            order,
            demand: count.saturating_add(limit.offset) as f32,
            kind: *kind,
        })
    }

    pub(in super::super) fn apply<C: PlanCatalog>(
        self,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
        slots: &[Vec<u64>],
        columns: &[ColumnDesc],
        spec: &mut ProjectionSpec<'_>,
    ) -> Result<bool, C::Error> {
        let [l, r] = slots else { return Ok(false) };
        if l.len() + r.len() != columns.len() {
            return Ok(false);
        }
        let Node::Join {
            outer,
            inner: Inner::Table(right),
            condition,
            ..
        } = root
        else {
            return Ok(false);
        };
        let Node::Scan { table: left, .. } = outer.as_ref() else {
            return Ok(false);
        };
        if condition.lateral || condition.left_nulls.is_some() {
            return Ok(false);
        }
        let [a, b] = self.keys;
        let (Some(x), Some(y)) = (
            l.iter().position(|id| *id == a),
            r.iter().position(|id| *id == b),
        ) else {
            return Ok(false);
        };
        let pairs = catalog.aligned_partitions([left, right], self.keys, i64::MIN..=i64::MAX)?;
        if pairs.is_empty() {
            return Ok(false);
        }
        let mut paths = Vec::new();
        let mut costs = Costs::default();
        let mut indexed = catalog.index_scans_enabled();
        for [(left, n), (right, m)] in pairs {
            let (ndv, point) = catalog.leaf_key(&right, b)?;
            let distinct = ndv.unwrap_or(m.min(200.)).max(1.);
            let reuse = catalog.memoize_enabled() && distinct < n;
            costs.add(n.max(1.), m.max(1.), distinct, reuse);
            let indexes = if self.order.is_some() {
                let (Some(first), Some(second)) = (
                    catalog.leaf_covering_index(&left, &[a])?,
                    catalog.leaf_covering_index(&right, &[b])?,
                ) else {
                    return Ok(false);
                };
                if first.fetch_heap
                    || second.fetch_heap
                    || first.positions != [0]
                    || second.positions != [0]
                {
                    return Ok(false);
                }
                Some((Some(first.storage), second.storage))
            } else {
                match point {
                    Some(index) => Some((None, index)),
                    None => catalog
                        .parameter_index(&right, &self.inner_key)?
                        .filter(|(_, position)| *position == 0)
                        .map(|(index, _)| (None, index)),
                }
            };
            indexed &= indexes.is_some();
            paths.push((left, right, indexes, reuse));
        }
        let choice = costs.choose(
            self.demand,
            indexed,
            catalog.join_methods().hash,
            self.order.is_some(),
        );
        if self.order.is_some() && choice != Choice::Lookup {
            return Ok(false);
        }
        let output = condition.output;
        let mut children = Vec::new();
        let rhs = &columns[l.len()..];
        let key = InputSlot(x);
        for (left, right, indexes, reuse) in paths {
            let seq = |table| outer_node(Inner::Table(table));
            let (outer, inner, reuse, predicates) = match choice {
                Choice::Hash => {
                    children.push(computed::chain::hash(
                        seq(left),
                        seq(right),
                        rhs.to_vec(),
                        l.len(),
                        (key, InputSlot(y)),
                        false,
                        self.kind,
                    ));
                    continue;
                }
                Choice::Materialize => (
                    seq(left),
                    seq(right),
                    InnerReuse::Materialize,
                    vec![Lowering::join(vec![l, r]).predicate(&self.predicate)?],
                ),
                Choice::Lookup => {
                    let Some((first, index)) = indexes else {
                        return Ok(false);
                    };
                    let outer = if let Some(index) = first {
                        let backward = self.order.is_some_and(|k| k.descending);
                        Node::Scan {
                            table: left,
                            access: ScanAccess::Secondary {
                                index,
                                key: IndexSearch::Tuple(TupleSearch {
                                    bound: vec![],
                                    comparison: scalar::Comparison::Eq,
                                    bitmap: false,
                                    heap: Some(if backward {
                                        HeapFetch::CoveredBackward
                                    } else {
                                        HeapFetch::CoveredPrefix
                                    }),
                                }),
                            },
                        }
                    } else {
                        seq(left)
                    };
                    let inner = Node::Scan {
                        table: right,
                        access: ScanAccess::Secondary {
                            index,
                            key: IndexSearch::OuterTuple {
                                slots: vec![key],
                                covered: self.order.is_some(),
                            },
                        },
                    };
                    let policy = if reuse {
                        InnerReuse::Memoize {
                            slot: key,
                            column: a,
                        }
                    } else {
                        InnerReuse::Scan
                    };
                    (outer, inner, policy, vec![])
                }
            };
            children.push(Node::Join {
                outer: Box::new(outer),
                inner: Inner::Query(Box::new(PhysicalPlan {
                    root: inner,
                    output: RowLayout::new(rhs.to_vec()),
                })),
                method: JoinMethod::NestedLoop { probe: None },
                condition: JoinCondition {
                    output,
                    left_nulls: None,
                    reuse,
                    predicates,
                    lateral: choice == Choice::Lookup,
                    parent_width: 0,
                    on_probes: vec![],
                },
            });
        }
        *root = if let Some(mut sort) = self.order {
            sort.slot = key;
            spec.order.clear();
            merge(children, sort, &RowLayout::new(columns.to_vec()))
        } else {
            Node::Append { children }
        };
        spec.filter.clear();
        Ok(true)
    }
}

fn merge<T, I>(mut children: Vec<Node<T, I>>, sort: SortKey, layout: &RowLayout) -> Node<T, I> {
    while children.len() > 1 {
        let mut iter = children.into_iter();
        children = vec![];
        while let Some(a) = iter.next() {
            children.push(match iter.next() {
                None => a,
                Some(b) => Node::MergeAppend {
                    children: Box::new([a, b]),
                    keys: vec![sort],
                    input_layout: layout.clone().into(),
                },
            })
        }
    }
    children.pop().unwrap()
}

#[derive(Default)]
struct Costs {
    rows: f32,
    material: f32,
    lookup: f32,
    hash: f32,
    startup: f32,
}
#[derive(PartialEq)]
enum Choice {
    Materialize,
    Lookup,
    Hash,
}
impl Costs {
    // A materialized inner path pays the comparison cost on every
    // candidate pair. A cached point path pays for distinct probes and
    // then copies hits. The first hash table is built before any output.
    fn add(&mut self, n: f32, m: f32, distinct: f32, reuse: bool) {
        let rows = n * m / distinct;
        if self.rows == 0. {
            self.startup = 1. + 0.0225 * m;
        }
        self.rows += rows;
        self.material += 2. + 0.01 * (n + m) + 0.015 * n * m;
        let probes = if reuse { distinct } else { n };
        self.lookup += 1. + 0.01 * n + 0.28 * probes + 0.02 * rows;
        self.hash += 2. + 0.0225 * m + 0.0125 * n + 0.01125 * rows;
    }
    fn choose(&self, demand: f32, indexed: bool, hash: bool, ordered: bool) -> Choice {
        let fraction = (demand / self.rows).min(1.);
        let sort = if ordered {
            self.rows * 0.005 * demand.max(2.).log2()
        } else {
            0.
        };
        // Sorting consumes the full input even for a bounded result.
        let share = if ordered { 1. } else { fraction };
        let material = self.material * share + sort;
        let build = if hash {
            self.startup + (self.hash - self.startup) * share + sort
        } else {
            f32::INFINITY
        };
        let lookup = 0.15 + self.lookup * fraction;
        if indexed && lookup < build.min(material) {
            Choice::Lookup
        } else if build < material {
            Choice::Hash
        } else {
            Choice::Materialize
        }
    }
}
