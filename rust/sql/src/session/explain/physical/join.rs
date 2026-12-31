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

//! Join keys, logical output columns and physical input order have
//! distinct layouts. Resolve keys before exchanging the displayed ports.
use physical_plan::OperatorKind;
use super::*;

// HashPairs describes logical left/right rows. EXPLAIN presents the
// probe input first, so building the left input reverses the labels.
fn hash_pair_type(output: physical_plan::JoinOutput, right_preserved: bool, build_left: bool) -> &'static str {
    use physical_plan::JoinOutput::*;
    match (output, right_preserved, build_left) {
        (Matches, false, _) => "Inner",
        (PreserveLeft { .. }, true, _) => "Full",
        (PreserveLeft { .. }, false, false) | (Matches, true, true) => "Left",
        (PreserveLeft { .. }, false, true) | (Matches, true, false) => "Right",
        (Semi, _, false) => "Semi",
        (Semi, _, true) => "Right Semi",
        (Anti, _, false) => "Anti",
        (Anti, _, true) => "Right Anti",
    }
}

// Proofs only survive a projection when the relevant keys are forwarded.
// A partial match on a composite key does not establish inner uniqueness.
pub(super) enum Proof {
    Base(BindingId, Vec<Option<u64>>),
    Unique(Vec<usize>),
}

impl Proof {
    pub(super) fn prepend(&mut self, width: usize) {
        match self {
            Self::Base(_, columns) => {
                columns.splice(..0, std::iter::repeat_n(None, width));
            }
            Self::Unique(keys) => keys.iter_mut().for_each(|key| *key += width),
        }
    }

    pub(super) fn project(mut self, projection: &physical_plan::Projection) -> Option<Self> {
        use physical_plan::{Projection, ProjectionItem};
        match (&mut self, projection) {
            (Self::Base(_, cols), Projection::Prefix(n)) => cols.truncate(*n),
            (Self::Base(_, cols), Projection::Expressions { items, .. }) => {
                *cols = items
                    .iter()
                    .map(|item| match item {
                        ProjectionItem::Forward(slot) => cols[slot.0],
                        _ => None,
                    })
                    .collect();
            }
            (Self::Unique(keys), Projection::Prefix(n)) => {
                if keys.iter().any(|key| key >= n) {
                    return None;
                }
            }
            (Self::Unique(keys), Projection::Expressions { items, .. }) => {
                for key in keys {
                    *key = items.iter().position(
                        |item| matches!(item, ProjectionItem::Forward(slot) if slot.0 == *key),
                    )?;
                }
            }
        }
        Some(self)
    }

    fn covers(&self, access: &Access<'_>, slots: impl Iterator<Item = usize>) -> Option<bool> {
        match self {
            Self::Base(table, cols) => {
                let columns = slots
                    .filter_map(|s| cols.get(s).copied().flatten())
                    .collect::<Vec<_>>();
                Some(
                    !columns.is_empty()
                        && access
                            .resolver()
                            .ok()?
                            .strict_join_key(table.version.oid, false, &columns)
                            .ok()?,
                )
            }
            Self::Unique(keys) => {
                let slots = slots.collect::<Vec<_>>();
                Some(keys.iter().all(|key| slots.contains(key)))
            }
        }
    }
}

pub(super) fn is_merge(method: &JoinMethod) -> bool {
    use JoinMethod::*;
    match method {
        Merge { .. }
        | MergeDescending { .. }
        | MergeFromRight { .. }
        | OrderedFull { .. }
        | RecordMerge { .. }
        | MergeUsing { .. }
        | MergeRightAnti { .. }
        | ConstantFull { .. } => true,
        NestedLoop { .. }
        | PartitionLoop { .. }
        | Hash { .. }
        | ParameterizedHash { .. }
        | RecordHash { .. }
        | HashPairs { .. }
        | HashRightSemi { .. }
        | CountedHash { .. } => false,
    }
}

fn coalesced(slots: &Slots, keys: &[physical_expr::InputSlot]) -> Option<String> {
    let terms = keys
        .iter()
        .map(|key| slots.get(key.0)?.as_ref()?.text())
        .collect::<Option<Vec<_>>>()?;
    match terms.as_slice() {
        [] => None,
        [one] => Some((*one).to_owned()),
        _ => Some(format!("COALESCE({})", terms.join(", "))),
    }
}

impl<'a> Description<'a> {
    fn merge_inputs(
        &mut self,
        node: &'a Node,
        method: &JoinMethod,
        left: &mut Input,
        right: &mut Input,
        pairs: &[(physical_expr::InputSlot, physical_expr::InputSlot)],
        keys: &mut Vec<String>,
    ) -> Option<()> {
        use JoinMethod::*;
        match method {
            // OrderedFull consumes already ordered streams. RightAnti
            // advances just enough exclusion keys for each candidate.
            OrderedFull { .. } | MergeRightAnti { .. } => return Some(()),
            ConstantFull { .. } => {
                let source = right.id;
                right.id = self.step(
                    Operator::Materialize,
                    Source::MergeInput(node, 1),
                    vec![source],
                );
                if self.verbose {
                    self.forward_output(right.id, source);
                }
                return Some(());
            }
            _ => {}
        }
        let (mut lhs, mut rhs) = (Vec::new(), Vec::new());
        if let MergeUsing { left: a, right: b } = method {
            let x = coalesced(&left.slots, a)?;
            let y = coalesced(&right.slots, b)?;
            keys.push(format!("({x} = {y})"));
            lhs.push(x);
            rhs.push(y);
        } else {
            let direction = if matches!(method, MergeDescending { .. }) {
                " DESC"
            } else {
                ""
            };
            for (l, r) in pairs {
                lhs.push(format!(
                    "{}{direction}",
                    left.slots.get(l.0)?.as_ref()?.text()?
                ));
                rhs.push(format!(
                    "{}{direction}",
                    right.slots.get(r.0)?.as_ref()?.text()?
                ));
            }
        }
        if lhs.is_empty() {
            return None;
        }
        for (side, (input, keys)) in [(left, lhs), (right, rhs)].into_iter().enumerate() {
            input.id = self.step(
                Operator::MergeOrder { keys, runs: None },
                Source::MergeInput(node, side),
                vec![input.id],
            );
        }
        Some(())
    }

    fn skip_inner(
        &mut self,
        node: &'a Node,
        inner: &Inner<BindingId, catalog::Oid>,
        output: JoinOutput,
        right: &mut Input,
    ) -> Option<()> {
        // The executor prepares an empty row buffer, even
        // for a volatile subquery. Only the cursor probes
        // execute. A retained physical subtree stays unopened.
        let JoinOutput::PreserveLeft { null_width } = output else {
            return None;
        };
        match inner {
            Inner::Table(_) => {
                let step = &mut self.steps[right.id.0];
                if let Operator::Scan { alias, .. }
                | Operator::Transition { alias, .. }
                | Operator::Cte { alias, .. }
                | Operator::WorkTable { alias, .. } = &step.op
                {
                    step.op = Operator::EmptyScan(alias.clone());
                }
            }
            Inner::Query(plan) => {
                if plan.output.len() != null_width {
                    return None;
                }
                let step = &mut self.steps[right.id.0];
                if matches!(step.op, Operator::EmptyJoin(_)) {
                    self.evidence[right.id.0].source = Source::Probes(node);
                } else {
                    right.id = self.step(
                        Operator::Gate("false".into()),
                        Source::Probes(node),
                        vec![right.id],
                    );
                }
                if self.verbose {
                    self.steps[right.id.0].output = expressions::visible_output(&right.slots)?;
                }
            }
        }
        if right.slots.len() != null_width {
            return None;
        }
        Some(())
    }

    pub(super) fn join(
        &mut self,
        access: &Access<'_>,
        origins: &Origins,
        node: &'a Node,
        inputs: &mut Vec<Input>,
        outer: Option<&Slots>,
        consumer: Option<OutputTypes<'_>>,
        parallel: bool,
    ) -> Option<Input> {
        let condition = match node {
            Node { kind: OperatorKind::Join { condition, .. }, .. } => condition,
            Node { kind: OperatorKind::IndexNestedLoopJoin(join), .. } => &join.condition,
            _ => return None,
        };
        let attached = inputs.split_off(inputs.len().checked_sub(condition.on_probes.len())?);
        let mut right = inputs.pop()?;
        let mut left = inputs.pop()?;
        for label in left.slots.iter_mut().chain(&mut right.slots).flatten() {
            if matches!(label, Label::Parameter(_)) {
                label.at_join();
            }
        }
        let (condition, pairs, build_left, materialize) = match node {
            PhysicalOperator { kind: OperatorKind::Join {
                inner: Inner::Table(id),
                method: JoinMethod::NestedLoop { probe: Some(probe) },
                condition,
                ..
            }, .. } => {
                // join_where opens a primary-key cursor for each non-null
                // probe. Its bounds use the clustered column of the leaf.
                let binding = access.binding(id).ok()?;
                let mut leaves = binding.leaves();
                let (_, table) = leaves.next()?;
                if leaves.next().is_some() {
                    return None;
                }
                let (name, column) = table.primary_probe_key()?;
                let relation = origins.relation(id)?;
                let slot = relation.index_slot(table, column)?;
                let labels = if self.verbose { &right.slots } else { &relation.columns };
                let key = labels.get(slot)?.as_ref()?.text()?;
                let value = left.slots.get(probe.0)?.as_ref()?.text()?;
                let Operator::Scan { index, disabled, .. } = &mut self.steps[right.id.0].op else {
                    return None;
                };
                *index = Some(Index {
                    name: name.to_owned(),
                    condition: Some(format!("({key} = {value})")),
                    ..Index::default()
                });
                *disabled = index::disabled(access, index.as_ref());
                (condition, vec![(*probe, physical_expr::InputSlot(slot))], false, false)
            }
            PhysicalOperator { kind: OperatorKind::Join {
                inner,
                method,
                condition,
                ..
            }, .. } => {
                // An eliminated inner subtree can leave only its layout
                // and a false gate. Hash keys still address that layout.
                if let (Inner::Query(plan), JoinOutput::PreserveLeft { null_width }) =
                    (inner, condition.output)
                {
                    let origin = match &plan.root {
                        Node { kind: OperatorKind::Filter { predicates, .. }, .. } if predicates.len() == 1 => {
                            origins.empty_joins.iter().find(|origin| {
                                origin.gate.as_ptr() == std::sync::Arc::as_ptr(&predicates[0])
                            })
                        }
                        _ => None,
                    };
                    if let Some(Eliminated {
                        lateral: Some(projection),
                        slots,
                        ..
                    }) = origin
                    {
                        // The erased BindOuter prefixed the local row with the
                        // driver. Retain the actual projected order for NULL
                        // extension, including repeated references to the driver.
                        let mut row = left
                            .slots
                            .iter()
                            .map(|slot| slot.as_ref().map(Label::parameter))
                            .collect::<Slots>();
                        row.extend_from_slice(slots);
                        right.slots = expressions::project(access, projection, row, outer)?.0;
                        if right.slots.len() != null_width {
                            return None;
                        }
                        OutputTypes::Layout(&plan.output).resolve(access, &mut right.slots)?;
                        if self.verbose {
                            self.describe_output(right.id, &right.slots);
                        }
                    } else if right.slots.is_empty()
                        && null_width != 0
                        && plan.output.len() == null_width
                        && (condition.reuse == InnerReuse::Empty
                            || matches!(&self.steps[right.id.0].op, Operator::EmptyJoin(_))
                            || matches!(&self.steps[right.id.0].op, Operator::Gate(test) if test == "false"))
                    {
                        let origin = origin.filter(|o| o.slots.len() == null_width);
                        right.slots = if let Some(origin) = origin {
                            origin.slots.clone()
                        } else {
                            (0..null_width)
                                .map(|slot| {
                                    let oid = plan.output.column(slot)?.sql_type.oid();
                                    Some(Label::Literal(format!("NULL::{}", oid.display_name())))
                                })
                                .collect()
                        };
                        if self.verbose {
                            self.steps[right.id.0].output =
                                expressions::visible_output(&right.slots)?;
                        }
                    }
                }
                let (pairs, build_left) = match method {
                    JoinMethod::NestedLoop { probe: None } | JoinMethod::PartitionLoop { .. }
                    | JoinMethod::ParameterizedHash { .. } | JoinMethod::RecordHash { .. } => (Vec::new(), false),
                    JoinMethod::Merge { keys } | JoinMethod::MergeDescending { keys } => {
                        (keys.clone(), false)
                    }
                    JoinMethod::MergeFromRight { keys } | JoinMethod::OrderedFull { keys, .. } => {
                        (keys.clone(), true)
                    }
                    JoinMethod::RecordMerge { left, right, .. } => (vec![(*left, *right)], false),
                    JoinMethod::MergeRightAnti {
                        exclusion,
                        candidate,
                    } => (vec![(*exclusion, *candidate)], false),
                    JoinMethod::MergeUsing { .. } | JoinMethod::ConstantFull { .. } => {
                        (vec![], false)
                    }
                    JoinMethod::Hash { outer, inner } => {
                        (outer.iter().map(|key| (*key, *inner)).collect(), false)
                    }
                    // The counted build projects just its key into slot zero.
                    JoinMethod::CountedHash { probe } if right.slots.len() == 1 =>
                        (vec![(*probe, physical_expr::InputSlot(0))], false),
                    JoinMethod::HashPairs {
                        keys,
                        build_left,
                        widths,
                    } if *widths == (left.slots.len(), right.slots.len()) => {
                        (keys.clone(), *build_left)
                    }
                    JoinMethod::HashRightSemi { keys, widths }
                        if *widths == (left.slots.len(), right.slots.len()) =>
                    {
                        (keys.clone(), false)
                    }
                    _ => return None,
                };
                let materialize = match inner {
                    _ if condition.reuse == InnerReuse::Empty => {
                        self.skip_inner(node, inner, condition.output, &mut right)?;
                        false
                    }
                    Inner::Query(_) if condition.lateral || condition.reuse == InnerReuse::Rescan => false,
                    Inner::Query(plan) if plan.root.parameterized_function().is_some() => {
                        // Prepared::Function opens its cursor inside join_where.
                        // It does not call instantiate on the inner root.
                        self.evidence[right.id.0].source = Source::Probes(node);
                        false
                    }
                    Inner::Query(_) => true,
                    Inner::Table(_) => {
                        condition.left_nulls.is_some()
                            || matches!(
                                condition.reuse,
                                InnerReuse::Materialize | InnerReuse::Filtered { .. }
                            )
                    }
                };
                (condition, pairs, build_left, materialize)
            }
            PhysicalOperator { kind: OperatorKind::IndexNestedLoopJoin(join), .. } => {
                let binding = access.binding(&join.inner.table).ok()?;
                let mut leaves = binding.leaves();
                let (_, table) = leaves.next()?;
                if leaves.next().is_some() {
                    return None;
                }
                let selected = table
                    .logical_indexes()
                    .find(|i| i.oid == join.inner.index)?;
                let column = selected.column;
                let relation = origins.relation(&join.inner.table)?;
                let slot = relation.index_slot(table, column);
                let Operator::Scan {
                    index, disabled, ..
                } = &mut self.steps[right.id.0].op
                else {
                    return None;
                };
                let key = if let Some(slot) = slot {
                    let labels = if self.verbose {
                        &right.slots
                    } else {
                        &relation.columns
                    };
                    labels.get(slot)?.as_ref()?.text()?.to_owned()
                } else if matches!(
                    table.index_target(join.inner.index).ok()?.parts.first(),
                    Some(row_store::KeyPart::Expression(..))
                ) {
                    let resolver = access.resolver().ok()?;
                    let columns = relation
                        .ids
                        .iter()
                        .zip(&relation.columns)
                        .filter_map(|(&id, label)| label.is_some().then_some(id))
                        .collect::<Vec<_>>();
                    if !resolver
                        .can_read_columns(relation.id.version.oid, &columns)
                        .ok()?
                    {
                        return None;
                    }
                    resolver
                        .index_definition(join.inner.index, 1, true)
                        .ok()??
                } else {
                    return None;
                };
                let outer = left.slots.get(join.outer_slot.0)?.as_ref()?;
                let outer = match outer {
                    Label::Value(name, ty)
                        if slot.is_some()
                            && table
                                .codec()
                                .columns()
                                .iter()
                                .find(|f| f.id == column)?
                                .column_type
                                .sql_type
                                .oid()
                                != *ty =>
                    {
                        format!("({name})::{}", ty.display_name())
                    }
                    _ => outer.text()?.to_owned(),
                };
                let mut search = format!("({key} = {outer})");
                if let Some(suffix) = join.suffix {
                    // Packed catalog probes bind a constant second key in
                    // addition to the first key supplied by the outer row.
                    let name = *table.catalog_index_keys(join.inner.index)?.get(1)?;
                    let field = table
                        .codec()
                        .columns()
                        .iter()
                        .find(|c| c.name == name.as_bytes())?;
                    let labels = if self.verbose {
                        &right.slots
                    } else {
                        &relation.columns
                    };
                    let key = labels
                        .get(relation.index_slot(table, field.id)?)?
                        .as_ref()?
                        .text()?;
                    search = format!("({search} AND ({key} = {suffix}))");
                }
                *index = Some(Index {
                    name: std::str::from_utf8(selected.name).ok()?.to_owned(),
                    covering: false,
                    backward: false,
                    condition: Some(search),
                    ..Index::default()
                });
                *disabled = index::disabled(access, index.as_ref());
                (
                    &join.condition,
                    slot.map(|s| (join.outer_slot, physical_expr::InputSlot(s)))
                        .into_iter()
                        .collect(),
                    false,
                    false,
                )
            }
            _ => return None,
        };
        // with_lookup probes one build column for each alternative
        // outer value. HashPairs instead builds one composite key.
        let alternatives = pairs.len() > 1
            && matches!(
                node,
                Node { kind: OperatorKind::Join {
                    method: JoinMethod::Hash { .. },
                    ..
                }, .. }
            );
        let returns_right = matches!(
            node,
            PhysicalOperator { kind: OperatorKind::Join {
                method: JoinMethod::HashRightSemi { .. } | JoinMethod::MergeRightAnti { .. },
                ..
            }, .. }
        );
        // The retained left row is the leading output prefix, even
        // when the build and probe ports are exchanged for display.
        if !returns_right && pairs.iter().any(|(l, _)| {
            matches!(left.slots.get(l.0), Some(Some(label @ Label::Constant(_))) if label.text().is_none())
        }) {
            consumer?.resolve(access, &mut left.slots)?;
        }
        let mut keys = Vec::new();
        for (l, r) in &pairs {
            let a = left.slots.get(l.0)?.as_ref()?.text()?;
            let b = right.slots.get(r.0)?.as_ref()?.text()?;
            keys.push(if build_left || alternatives {
                format!("({b} = {a})")
            } else {
                format!("({a} = {b})")
            });
        }
        if alternatives {
            keys = vec![format!("({})", keys.join(" OR "))];
        }
        let mut algorithm = match node {
            PhysicalOperator { kind: OperatorKind::IndexNestedLoopJoin(_), .. }
            | PhysicalOperator { kind: OperatorKind::Join {
                method: JoinMethod::NestedLoop { .. } | JoinMethod::PartitionLoop { .. },
                ..
            }, .. } => Algorithm::NestedLoop {
                ordered_lookup: None,
            },
            PhysicalOperator { kind: OperatorKind::Join { method, .. }, .. } if is_merge(method) => {
                self.merge_inputs(node, method, &mut left, &mut right, &pairs, &mut keys)?;
                Algorithm::Merge(keys)
            }
            PhysicalOperator { kind: OperatorKind::Join { method: JoinMethod::ParameterizedHash { .. } | JoinMethod::RecordHash { .. }, .. }, .. } => Algorithm::Hash(Vec::new()),
            _ if parallel && !keys.is_empty() => Algorithm::ParallelHash(keys),
            _ if !keys.is_empty() => Algorithm::Hash(keys),
            _ => return None,
        };
        let cached = if condition.lateral {
            let key = |slot: physical_expr::InputSlot| {
                Some(left.slots.get(slot.0)?.as_ref()?.text()?.to_owned())
            };
            let (keys, mode) = match condition.reuse {
                InnerReuse::Scan => (vec![], "binary"),
                InnerReuse::Memoize { slot, .. } => (vec![key(slot)?], "logical"),
                InnerReuse::MemoizePair { slots: [a, b] } => (vec![key(a)?, key(b)?], "binary"),
                InnerReuse::MemoizeBinary { first, second } => {
                    let mut keys = vec![key(first)?];
                    if let Some(second) = second {
                        keys.push(key(second)?);
                    }
                    (keys, "binary")
                }
                InnerReuse::Rescan | InnerReuse::CheckNonEmpty | InnerReuse::EagerAggregate | InnerReuse::ScalarHash
                | InnerReuse::Materialize | InnerReuse::Filtered { .. } | InnerReuse::Empty => {
                    return None
                }
            };
            (!keys.is_empty()).then_some(Operator::Memoize {
                keys,
                mode,
                cache: None,
            })
        } else {
            None
        };
        // Do not reconstruct restricted scan columns from slot labels.
        // Only forward a complete, already authorized pair of layouts.
        let show_output = self.verbose
            && [&left, &right].iter().all(|input| {
                self.output_width(input.id) == expressions::visible(&input.slots).count()
            });
        let width = left.slots.len();
        left.slots.extend(right.slots);
        // qualify() prepends only the referenced ancestor prefix to ON.
        let prefix = condition.parent_width;
        let mut prefixed;
        let (slots, edges) = if prefix == 0 && condition.on_probes.is_empty() {
            (&left.slots, Vec::new())
        } else {
            prefixed = outer.map_or(&[][..], Vec::as_slice).get(..prefix)?.to_vec();
            prefixed.extend_from_slice(&left.slots);
            let edges = subplan::qualify(
                access,
                &condition.on_probes,
                attached,
                &mut prefixed,
                &mut self.subplans,
            )?;
            (&prefixed, edges)
        };
        let mut prefilter = None;
        let residual = match node {
            PhysicalOperator { kind: OperatorKind::Join { method: JoinMethod::ParameterizedHash { .. } | JoinMethod::RecordHash { .. }, .. }, .. } => {
                // Expression keys use the first ON term in its original scope.
                // Other predicates remain filters.
                let (key, rest) = condition.predicates.split_first()?;
                let Algorithm::Hash(keys) = &mut algorithm else { return None };
                keys.push(expressions::term(access, key, slots, outer, 0)?);
                expressions::predicates(access, rest, slots, outer)?
            }
            PhysicalOperator { kind: OperatorKind::Join {
                condition:
                    physical_plan::JoinCondition {
                        reuse: InnerReuse::Filtered { outer_width },
                        ..
                    },
                ..
            }, .. } => {
                // Prepared::reuse receives just the inner row. Its input
                // indices still include the outer offset from lowering.
                let mut bound = vec![None; *outer_width];
                bound.extend_from_slice(&left.slots[width..]);
                self.steps[right.id.0].filter =
                    expressions::predicates(access, &condition.predicates, &bound, outer)?;
                prefilter = Some(right.id);
                Vec::new()
            }
            PhysicalOperator { kind: OperatorKind::Join {
                method: JoinMethod::ConstantFull { matches },
                ..
            }, .. } => {
                if *matches {
                    vec![]
                } else {
                    vec!["false".into()]
                }
            }
            _ => expressions::residual(
                access,
                &condition.predicates,
                slots,
                outer,
                expressions::JoinKeys {
                    prefix,
                    width,
                    pairs: &pairs,
                    alternatives,
                    using: match node {
                        PhysicalOperator { kind: OperatorKind::Join {
                            method: JoinMethod::MergeUsing { left, right },
                            ..
                        }, .. } => Some((left, right)),
                        _ => None,
                    },
                },
            )?,
        };
        for label in left.slots.iter_mut().flatten() {
            label.at_join();
        }
        if matches!(node, Node { kind: OperatorKind::Join { method: JoinMethod::CountedHash { .. }, .. }, .. }) {
            // Counts::probe emits one empty tuple per matching pair.
            left.slots.clear();
        } else if returns_right {
            left.slots.drain(..width);
        } else if matches!(condition.output, JoinOutput::Semi | JoinOutput::Anti) {
            left.slots.truncate(width);
        }
        let kind = hash_pair_type(
            condition.output,
            condition.left_nulls.is_some(),
            build_left || returns_right,
        );
        let (probe, build) = if build_left {
            (right.id, left.id)
        } else {
            (left.id, right.id)
        };
        let proof = if build_left { left.proof } else { right.proof };
        // Distinct outer values can match multiple rows even on a unique key.
        let unique = if let Some(proof) = proof.filter(|_| !alternatives) {
            let slots = pairs
                .iter()
                .copied()
                .chain(
                    condition
                        .predicates
                        .iter()
                        .filter_map(|test| expressions::equality(test, prefix, width)),
                )
                .map(|(l, r)| if build_left { l.0 } else { r.0 });
            proof.covers(access, slots)?
        } else {
            false
        };
        let inner = match &algorithm {
            Algorithm::Merge(_) => build,
            Algorithm::Hash(_) => self.step(Operator::Hash, Source::Hash(node), vec![build]),
            Algorithm::ParallelHash(_) => self.step(Operator::ParallelHash, Source::Hash(node), vec![build]),
            Algorithm::NestedLoop { .. } if materialize => {
                self.step(Operator::Materialize, Source::Probes(node), vec![build])
            }
            Algorithm::NestedLoop { .. } => match cached {
                Some(op) => self.step(op, Source::Probes(node), vec![build]),
                None => build,
            },
        };
        if self.verbose && inner.0 != build.0 {
            self.forward_output(inner, build);
        }
        let disabled = access.settings.is_some_and(|(_, settings)| {
            use variables::Key;
            !settings.boolean(match algorithm {
                Algorithm::Hash(_) | Algorithm::ParallelHash(_) => Key::EnableHashjoin,
                Algorithm::NestedLoop { .. } => Key::EnableNestloop,
                Algorithm::Merge(_) => Key::EnableMergejoin,
            })
        });
        let joined = self.push(
            Operator::Join {
                disabled,
                kind,
                algorithm,
                residual,
                prefilter,
                unique,
                rejected: None,
            },
            Source::Node(node),
            vec![probe, inner],
            left.slots,
        );
        subplan::attach(&mut self.steps[joined.id.0], edges);
        if show_output {
            self.describe_output(joined.id, &joined.slots);
        }
        Some(joined)
    }
}

impl Origins {
    // The bindings disappear during lowering. Keep only the names from
    // the replaced physical inputs, in outer/inner order.
    pub(super) fn join_inputs(&self, root: &Node) -> Option<(Vec<String>, Slots)> {
        use physical_plan::{Projection, ProjectionItem};
        enum Branch<'a> {
            Plan(&'a Node),
            Table(&'a BindingId),
            Project(usize, &'a Projection),
        }
        let mut aliases = Aliases::default();
        let mut names = Vec::new();
        let mut slots = Slots::new();
        let mut contiguous = true;
        let mut pending = vec![Branch::Plan(root)];
        while let Some(item) = pending.pop() {
            let table = match item {
                Branch::Table(table) | Branch::Plan(Node { kind: OperatorKind::Scan { table, .. }, .. }) => table,
                Branch::Plan(Node { kind: OperatorKind::Join {
                    outer,
                    inner,
                    condition,
                    ..
                }, .. }) => {
                    contiguous &= !matches!(condition.output, JoinOutput::Semi | JoinOutput::Anti);
                    pending.push(match inner {
                        Inner::Table(table) => Branch::Table(table),
                        Inner::Query(plan) => Branch::Plan(&plan.root),
                    });
                    pending.push(Branch::Plan(outer.as_ref()));
                    continue;
                }
                Branch::Plan(Node { kind: OperatorKind::IndexNestedLoopJoin(join), .. }) => {
                    pending.push(Branch::Table(&join.inner.table));
                    pending.push(Branch::Plan(&join.outer));
                    continue;
                }
                Branch::Plan(Node { kind: OperatorKind::OneRow, .. }) => continue,
                Branch::Plan(Node { kind: OperatorKind::Projection { input, expressions }, .. }) => {
                    pending.push(Branch::Project(slots.len(), expressions));
                    pending.push(Branch::Plan(input));
                    continue;
                }
                Branch::Project(start, projection) => {
                    if contiguous {
                        let input = slots.split_off(start);
                        match projection {
                            Projection::Prefix(n) => slots.extend_from_slice(input.get(..*n)?),
                            Projection::Expressions { items, .. } => {
                                for item in items {
                                    slots.push(match item {
                                        ProjectionItem::Forward(slot) => input.get(slot.0)?.clone(),
                                        ProjectionItem::Constant(..)
                                        | ProjectionItem::Compute { .. } => None,
                                    });
                                }
                            }
                        }
                    }
                    continue;
                }
                Branch::Plan(node) => {
                    contiguous &= matches!(
                        node,
                        Node { kind: OperatorKind::Filter { .. }, .. } | Node { kind: OperatorKind::Sort { .. }, .. } | Node { kind: OperatorKind::Limit { .. }, .. }
                    );
                    pending.push(Branch::Plan(node.unary_input()?));
                    continue;
                }
            };
            let relation = self.relation(table)?;
            let alias = aliases.allocate(&relation.alias, 0);
            if contiguous {
                slots.extend(relation.slots(&alias, true));
            }
            names.push(alias);
        }
        if !contiguous {
            slots.clear();
        }
        Some((names, slots))
    }
}
