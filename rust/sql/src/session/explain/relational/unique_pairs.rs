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

//! Labels for a pair of equality joins driven by a unique membership input.
use super::*;
use executor::plan::{IndexSearch, JoinMethod};

pub(in crate::session::explain) struct Labels {
    ranges: [Range; 3],
    targets: Vec<String>,
    sides: [Vec<String>; 2],
    subjects: [String; 2],
    fields: [String; 2],
    keys: [String; 2],
    verbose: bool,
}

fn unproject(mut node: &Node) -> &Node {
    while let Node::Projection { input, .. } = node {
        node = input
    }
    node
}

impl Labels {
    pub(super) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        verbose: bool,
    ) -> Option<Self> {
        let [l, r] = q.relations.as_slice() else {
            return None;
        };
        let [sub] = q.subqueries.as_slice() else {
            return None;
        };
        let [source] = sub.relations.as_slice() else {
            return None;
        };
        let [Predicate::Compare {
            left: Expr::Row(items),
            operator,
            right: Expr::Quantified { any: true, .. },
            ..
        }] = q.filter.as_slice()
        else {
            return None;
        };
        let [x, y] = items.as_slice() else {
            return None;
        };
        let [a, b] = sub.projection.as_slice() else {
            return None;
        };
        if operator.operation() != Some(query::Comparison::Eq)
            || !sub.filter.is_empty()
            || q.grouping.is_some()
        {
            return None;
        }
        let outer = |e| resolver.plan_term(None, q, e, true).ok();
        let inner = |e: &Expr| resolver.plan_term(None, sub, e, true).ok();
        let source_field = |e: &Expr| match e {
            Expr::Column(_) => inner(e),
            Expr::Call { operands, .. } => inner(
                operands
                    .iter()
                    .find(|operand| matches!(operand, Expr::Column(_)))?,
            ),
            _ => None,
        };
        let mut targets = vec![];
        let mut sides = [vec![], vec![]];
        for col in &q.projection {
            let Expr::Column(query::ColumnRef::Column(v)) = &col.expression else {
                return None;
            };
            let name = outer(&col.expression)?;
            targets.push(name.clone());
            sides.get_mut(v.relation.0)?.push(name);
        }
        let subjects = [outer(x)?, outer(y)?];
        for (side, key) in sides.iter_mut().zip(&subjects) {
            if !side.contains(key) {
                side.push(key.clone())
            }
        }
        Some(Self {
            ranges: [Range::new(l)?, Range::new(r)?, Range::new(source)?],
            targets,
            sides,
            subjects,
            verbose,
            keys: [inner(&a.expression)?, inner(&b.expression)?],
            fields: [source_field(&a.expression)?, source_field(&b.expression)?],
        })
    }

    pub(super) fn render(&self, access: &Access<'_>, root: &Node) -> Option<Vec<String>> {
        let mut tree = Tree {
            lines: vec![],
            pad: String::new(),
            verbose: self.verbose,
        };
        let node = if let Node::Sort {
            input,
            keys,
            presorted,
            ..
        } = root
        {
            tree.node(
                if *presorted == 0 {
                    "Sort"
                } else {
                    "Incremental Sort"
                },
                &self.targets,
            );
            tree.attr("Sort Key", &ordered::Labels::keys(&self.targets, keys)?);
            if *presorted > 0 {
                tree.attr(
                    "Presorted Key",
                    &ordered::Labels::keys(&self.targets, keys.get(..*presorted)?)?,
                )
            }
            unproject(input)
        } else {
            root
        };
        let Node::Join {
            outer,
            inner: Inner::Query(child),
            method,
            condition,
        } = node
        else {
            return None;
        };
        match method {
            JoinMethod::NestedLoop { probe: None } if condition.lateral => {
                let Node::Join {
                    outer: unique,
                    inner: Inner::Query(left),
                    method: JoinMethod::Merge { keys },
                    condition: merge,
                } = outer.as_ref()
                else {
                    return None;
                };
                let Node::Distinct {
                    input,
                    keys: distinct,
                    ..
                } = unique.as_ref()
                else {
                    return None;
                };
                if keys.len() != 1 || distinct.len() != 2 || self.keys != self.fields {
                    return None;
                }
                let [x, y] = &self.subjects;
                let [a, b] = &self.keys;
                tree.node("Nested Loop", &self.targets);
                let root = tree.pad.len();
                let mut output = self.sides[0].clone();
                output.push(b.clone());
                tree.node("Merge Join", &output);
                tree.attr("Merge Cond", &format!("({a} = {x})"));
                let sibling = tree.pad.len();
                tree.node("Unique", &self.keys);
                self.ordered(&mut tree, access, input, 2, &self.fields, &self.keys)?;
                tree.pad.truncate(sibling);
                if merge.reuse == InnerReuse::Materialize {
                    tree.node("Materialize", &self.sides[0]);
                }
                self.ordered(
                    &mut tree,
                    access,
                    &left.root,
                    0,
                    &self.sides[0],
                    std::slice::from_ref(x),
                )?;
                tree.pad.truncate(root);
                if let InnerReuse::Memoize { slot, .. } = condition.reuse {
                    tree.node("Memoize", &self.sides[1]);
                    tree.attr("Cache Key", self.fields.get(slot.0)?);
                    tree.attr("Cache Mode", "logical");
                }
                let bound = format!("({y} = {b})");
                let probe = &child.root;
                let Node::Scan {
                    table,
                    access: ScanAccess::Secondary { index, key },
                } = probe
                else {
                    return None;
                };
                match key {
                    IndexSearch::OuterBitmap(_) => {
                        let binding = access.binding(table).ok()?;
                        let (_, leaf) = binding.leaves().next()?;
                        let index = leaf.logical_indexes().find(|i| i.oid == *index)?;
                        let name = quote(String::from_utf8(index.name.to_vec()).ok()?);
                        tree.node(
                            &format!(
                                "Bitmap Heap Scan on {}",
                                self.ranges[1].relation(access, table, self.verbose)?
                            ),
                            &self.sides[1],
                        );
                        tree.attr("Recheck Cond", &bound);
                        tree.node(&format!("Bitmap Index Scan on {name}"), &[]);
                    }
                    IndexSearch::Outer { .. } => tree.node(
                        &self.ranges[1].path(access, probe, self.verbose)?,
                        &self.sides[1],
                    ),
                    _ => return None,
                }
                tree.attr("Index Cond", &bound);
            }
            JoinMethod::Merge { keys }
                if keys.len() == 1 && matches!(**outer, Node::MergeAppend { .. }) =>
            {
                self.partitions(&mut tree, access, outer, &child.root, condition.reuse)?
            }
            JoinMethod::Merge { keys } if keys.len() == 1 => {
                self.computed(&mut tree, access, outer, &child.root)?
            }
            _ => return None,
        }
        Some(tree.lines)
    }

    fn ordered(
        &self,
        tree: &mut Tree,
        access: &Access<'_>,
        input: &Node,
        side: usize,
        output: &[String],
        names: &[String],
    ) -> Option<()> {
        let range = &self.ranges[side];
        if let Node::Gather {
            input,
            keys,
            splits,
            ..
        } = input
        {
            let Node::Sort {
                input, keys: order, ..
            } = input.as_ref()
            else {
                return None;
            };
            if keys.len() != names.len() || order.len() != keys.len() {
                return None;
            }
            tree.node("Gather Merge", output);
            tree.attr("Workers Planned", &(splits.len() + 1).to_string());
            tree.node("Sort", output);
            tree.attr("Sort Key", &names.join(", "));
            let source = if let Node::Aggregate {
                input,
                keys,
                hashed: true,
                ..
            } = input.as_ref()
            {
                tree.node("HashAggregate", output);
                tree.attr("Group Key", &ordered::Labels::keys(output, keys)?);
                input
            } else {
                input
            };
            tree.node(
                &format!(
                    "Parallel {}",
                    range.scan(access, base(source)?, self.verbose)?
                ),
                output,
            );
        } else {
            tree.node(&range.path(access, unproject(input), self.verbose)?, output);
        }
        Some(())
    }

    fn computed(
        &self,
        tree: &mut Tree,
        access: &Access<'_>,
        left: &Node,
        right: &Node,
    ) -> Option<()> {
        let Node::Sort { input, keys, .. } = right else {
            return None;
        };
        let Node::Join {
            outer,
            inner: Inner::Query(child),
            method: JoinMethod::HashPairs {
                build_left: false, ..
            },
            ..
        } = unproject(input)
        else {
            return None;
        };
        let Node::Aggregate {
            input,
            hashed: true,
            keys: group,
            ..
        } = &child.root
        else {
            return None;
        };
        if keys.len() != 1 || group.len() != 2 {
            return None;
        }
        let [x, y] = &self.subjects;
        let [a, b] = &self.keys;
        let first = format!("({a})");
        tree.node("Merge Join", &self.targets);
        tree.attr("Merge Cond", &format!("({x} = {first})"));
        let sibling = tree.pad.len();
        tree.node(
            &self.ranges[0].path(access, left, self.verbose)?,
            &self.sides[0],
        );
        tree.pad.truncate(sibling);
        let mut output = self.sides[1].clone();
        output.extend([self.fields[0].clone(), first.clone()]);
        tree.node("Sort", &output);
        tree.attr("Sort Key", &first);
        *output.last_mut()? = a.clone();
        tree.node("Hash Join", &output);
        tree.attr("Hash Cond", &format!("({y} = {b})"));
        let sibling = tree.pad.len();
        tree.node(
            &self.ranges[1].path(access, outer, self.verbose)?,
            &self.sides[1],
        );
        tree.pad.truncate(sibling);
        tree.node("Hash", &self.fields);
        tree.node("HashAggregate", &self.fields);
        tree.attr("Group Key", &self.keys.join(", "));
        let mut scan = self.fields.to_vec();
        scan.extend(self.keys.clone());
        tree.node(
            &self.ranges[2].scan(access, base(input)?, self.verbose)?,
            &scan,
        );
        Some(())
    }
}

fn merge_leaves<'a>(node: &'a Node, leaves: &mut Vec<&'a Node>) -> Option<()> {
    match node {
        Node::MergeAppend { children, keys, .. } if keys.len() == 1 => {
            for child in children.iter() {
                merge_leaves(child, leaves)?
            }
        }
        Node::IndexNestedLoopJoin(_) => leaves.push(node),
        _ => return None,
    }
    Some(())
}

impl Labels {
    fn partitions(
        &self,
        tree: &mut Tree,
        access: &Access<'_>,
        outer: &Node,
        inner: &Node,
        reuse: InnerReuse,
    ) -> Option<()> {
        let Node::Append { children } = inner else {
            return None;
        };
        let mut leaves = Vec::new();
        merge_leaves(outer, &mut leaves)?;
        if leaves.len() != children.len() || self.fields[0] != self.fields[1] {
            return None;
        }
        let [x, y] = &self.subjects;
        tree.node("Merge Join", &self.targets);
        tree.attr("Merge Cond", &format!("({x} = {y})"));
        let root = tree.pad.len();
        tree.node("Merge Append", &[]);
        tree.attr("Sort Key", x);
        let leaf_range = |side: usize, i: usize| {
            let base = &self.ranges[side];
            Range {
                schema: base.schema.clone(),
                alias: format!("{}_{}", base.alias, i + 1),
            }
        };
        let label = |side: usize, range: &Range, value: &str| {
            let prefix = format!("{}.", quote(self.ranges[side].alias.clone()));
            Some(format!(
                "{}.{}",
                quote(range.alias.clone()),
                value.strip_prefix(&prefix)?
            ))
        };
        let columns = |side: usize, range: &Range| {
            self.sides[side]
                .iter()
                .map(|s| label(side, range, s))
                .collect::<Option<Vec<_>>>()
        };
        let sibling = tree.pad.len();
        for (i, node) in leaves.iter().enumerate() {
            let Node::IndexNestedLoopJoin(join) = node else {
                return None;
            };
            let Node::Distinct { input, keys, .. } = &*join.outer else {
                return None;
            };
            if keys.len() != 1 || join.outer_slot.0 != 0 {
                return None;
            }
            let left = leaf_range(0, i);
            let source = leaf_range(2, i);
            let left_key = label(0, &left, x)?;
            let key = label(2, &source, &self.fields[0])?;
            let names = columns(0, &left)?;
            let mut output = names.clone();
            output.push(key.clone());
            tree.pad.truncate(sibling);
            tree.node("Nested Loop", &output);
            let children = tree.pad.len();
            let keys = std::slice::from_ref(&key);
            tree.node("Unique", keys);
            let scan = if let Node::Sort {
                input, keys: order, ..
            } = &**input
            {
                tree.node("Sort", keys);
                tree.attr("Sort Key", &ordered::Labels::keys(keys, order)?);
                unproject(input)
            } else {
                unproject(input)
            };
            tree.node(&source.path(access, scan, self.verbose)?, keys);
            tree.pad.truncate(children);
            let table = &join.inner.table;
            let binding = access.binding(table).ok()?;
            let (_, leaf) = binding.leaves().next()?;
            let index = leaf.logical_indexes().find(|d| d.oid == join.inner.index)?;
            let name = quote(String::from_utf8(index.name.to_vec()).ok()?);
            tree.node(
                &format!(
                    "Index Scan using {name} on {}",
                    left.relation(access, table, self.verbose)?
                ),
                &names,
            );
            tree.attr("Index Cond", &format!("({left_key} = {key})"));
        }
        tree.pad.truncate(root);
        if reuse == InnerReuse::Materialize {
            tree.node("Materialize", &self.sides[1]);
        }
        tree.node("Append", &[]);
        let sibling = tree.pad.len();
        for (i, scan) in children.iter().enumerate() {
            let right = leaf_range(1, i);
            tree.pad.truncate(sibling);
            tree.node(
                &right.path(access, scan, self.verbose)?,
                &columns(1, &right)?,
            );
        }
        Some(())
    }
}

/// Two outer attributes can be connected by a unique witness or by
/// eliminating duplicate pairs before merging the first attribute.
pub(in crate::session::explain) struct Witness {
    ranges: [Range; 3],
    targets: Vec<String>,
    terms: [(String, String); 2],
    restriction: String,
    verbose: bool,
}

impl Witness {
    pub(super) fn capture(
        r: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        verbose: bool,
    ) -> Option<Self> {
        use query::ColumnRef;
        let [l, h] = q.relations.as_slice() else {
            return None;
        };
        let [sub] = q.subqueries.as_slice() else {
            return None;
        };
        let [source] = sub.relations.as_slice() else {
            return None;
        };
        let filter = match q.filter.as_slice() {
            [Predicate::Exists { negated: false, .. }, p @ Predicate::Compare { .. }]
            | [p @ Predicate::Compare { .. }, Predicate::Exists { negated: false, .. }] => p,
            _ => return None,
        };
        let [p1, p2] = sub.filter.as_slice() else {
            return None;
        };
        let term = |p: &Predicate| {
            let Predicate::Compare { left, right, .. } = p else {
                return None;
            };
            let (
                Expr::OuterColumn {
                    levels: 1,
                    value: ColumnRef::Column(v),
                },
                inner,
            ) = (match left {
                Expr::OuterColumn { .. } => (left, right),
                _ => (right, left),
            })
            else {
                return None;
            };
            let subject = r
                .plan_term(None, q, &Expr::Column(ColumnRef::Column(v.clone())), true)
                .ok()?;
            let field = r.plan_term(Some(q), sub, inner, true).ok()?;
            Some((v.relation.0, (subject, field)))
        };
        let mut pair = [term(p1)?, term(p2)?];
        pair.sort_by_key(|(i, _)| *i);
        let [(0, a), (1, b)] = pair else { return None };
        let restriction = r
            .plan_term(None, q, &Expr::Predicate(Box::new(filter.clone())), true)
            .ok()?;
        let targets = q
            .projection
            .iter()
            .map(|p| r.plan_term(None, q, &p.expression, true).ok())
            .collect::<Option<_>>()?;
        Some(Self {
            ranges: [Range::new(l)?, Range::new(h)?, Range::new(source)?],
            targets,
            terms: [a, b],
            restriction,
            verbose,
        })
    }

    pub(super) fn render(&self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let mut tree = Tree {
            lines: vec![],
            pad: String::new(),
            verbose: self.verbose,
        };
        let [(x, a), (y, b)] = &self.terms;
        let [l, r, w] = &self.ranges;
        let output = [x.clone(), b.clone()];
        let keys = [a.clone(), b.clone()];
        let probe = |n: &Node, expected| matches!(unproject(n),Node::Scan{access:ScanAccess::Secondary{key:IndexSearch::Outer{slot,position:0,covered:true},..},..} if slot.0==expected);
        let first_scan = |t: &mut Tree, n: &Node| {
            let scan = unproject(n);
            if !matches!(scan,Node::Scan{access:ScanAccess::Secondary{key:IndexSearch::Tuple(q),..},..} if q.comparison==scalar::Comparison::Lt && q.bound.len()==1)
            {
                return None;
            }
            t.node(
                &l.scan_path(access, scan, self.verbose, true)?,
                std::slice::from_ref(x),
            );
            t.attr("Index Cond", &self.restriction);
            Some(())
        };
        let Node::Join {
            outer,
            inner: Inner::Query(last),
            condition,
            method: JoinMethod::NestedLoop { probe: None },
        } = node
        else {
            return None;
        };
        if !condition.lateral || !probe(&last.root, 1) {
            return None;
        }
        tree.node("Nested Loop", &self.targets);
        let root = tree.pad.len();
        let Node::Join {
            outer,
            inner: Inner::Query(child),
            method,
            condition,
        } = unproject(outer)
        else {
            return None;
        };
        match method {
            JoinMethod::Merge { keys: merge } if merge.len() == 1 && !condition.lateral => {
                let Node::Distinct {
                    input,
                    keys: distinct,
                    ..
                } = &**outer
                else {
                    return None;
                };
                if distinct.len() != 2 {
                    return None;
                }
                tree.node("Merge Join", &output);
                tree.attr("Merge Cond", &format!("({a} = {x})"));
                let sibling = tree.pad.len();
                tree.node("Unique", &keys);
                tree.node(&w.path(access, unproject(input), self.verbose)?, &keys);
                tree.pad.truncate(sibling);
                first_scan(&mut tree, &child.root)?;
            }
            JoinMethod::NestedLoop { probe: None }
                if condition.lateral && probe(&child.root, 0) =>
            {
                tree.node("Nested Loop", &output);
                let sibling = tree.pad.len();
                first_scan(&mut tree, outer)?;
                tree.pad.truncate(sibling);
                tree.node(
                    &w.path(access, unproject(&child.root), self.verbose)?,
                    &keys,
                );
                tree.attr("Index Cond", &format!("({a} = {x})"));
            }
            _ => return None,
        }
        tree.pad.truncate(root);
        tree.node(
            &r.path(access, unproject(&last.root), self.verbose)?,
            std::slice::from_ref(y),
        );
        tree.attr("Index Cond", &format!("({y} = {b})"));
        Some(tree.lines)
    }
}
