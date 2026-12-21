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
        let inner = |e:&Expr| resolver.plan_term(None, sub, e, true).ok();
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
                        let index = leaf.indexes().iter().find(|i| i.oid == *index)?;
                        let name = quote(String::from_utf8(index.name.clone()).ok()?);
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
