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

//! Lazy probe slots and their attachment to the invocation that owns them.
use super::*;
use physical_plan::{ProbeKind, ScalarApplication, ScalarOutput, ScalarProbe};

#[derive(Clone, Copy, PartialEq)]
pub(in crate::session::explain) struct Name {
    init: bool,
    kind: &'static str,
    number: usize,
}

type Probe = ScalarProbe<BindingId, catalog::Oid>;

impl Name {
    pub(super) fn view_filter(checking: bool, number: usize) -> Self {
        Self {
            init: false,
            kind: if checking { "check" } else { "visible" },
            number,
        }
    }

    pub(in crate::session::explain) fn rule_update() -> Self {
        Self {
            init: false,
            kind: "update",
            number: 1,
        }
    }

    pub(in crate::session::explain) fn conflict_guard() -> Self {
        Self {
            init: false,
            kind: "exists",
            number: 1,
        }
    }

    pub(in crate::session::explain) fn conflict_projection(guard: bool) -> Self {
        Self {
            init: false,
            kind: if guard { "guard" } else { "set" },
            number: 1,
        }
    }

    pub(super) fn scalar(init: bool, number: usize) -> Self {
        Self {
            init,
            kind: "expr",
            number,
        }
    }

    fn allocate(probe: &Probe, number: &mut usize) -> Self {
        let kind = match probe.kind {
            ProbeKind::Scalar(ScalarOutput::MinMax) => "minmax",
            ProbeKind::Scalar(_) | ProbeKind::IntegerLookup { .. } => "expr",
            ProbeKind::Row(_) => "rowcompare",
            ProbeKind::Exists(_) | ProbeKind::IntegerExists { .. } => "exists",
            ProbeKind::Array(_) => "array",
            ProbeKind::StartupFilter => "startup",
            ProbeKind::RowTest { any, .. } => {
                if any {
                    "any"
                } else {
                    "all"
                }
            }
        };
        *number += 1;
        Self {
            init: probe.fixed_for_scan(),
            kind,
            number: *number,
        }
    }

    fn comparison(
        self,
        access: &Access<'_>,
        comparison: &physical_expr::PhysicalExpr,
        any: bool,
        slots: &mut Slots,
        fields: usize,
        outer: Option<&Slots>,
    ) -> Option<Label> {
        // compare_probe_row appends the projected right row to its driver.
        let width = slots.len();
        let title = self.title();
        slots.extend((1..=fields).map(|i| Some(Label::Plain(format!("({title}).col{i}")))));
        let expr = expressions::term(access, comparison, slots, outer, 0)?;
        slots.truncate(width);
        let op = if any { "ANY" } else { "ALL" };
        Some(Label::Plain(format!("({op} {expr})")))
    }

    fn startup(self) -> bool {
        self.kind == "startup"
    }

    pub fn is_init(self) -> bool {
        self.init
    }

    pub fn role(self) -> &'static str {
        if self.init {
            "InitPlan"
        } else {
            "SubPlan"
        }
    }

    pub fn title(self) -> String {
        format!("{} {}_{}", self.role(), self.kind, self.number)
    }

    fn slot(self) -> Label {
        let name = self.title();
        Label::Plain(match self.kind {
            "exists" => format!("EXISTS({name})"),
            "array" => format!("ARRAY({name})"),
            _ => format!("({name}).col1"),
        })
    }
}

fn visit<'a>(todo: &mut Vec<Task<'a>>, probe: &'a Probe) {
    let types = match &probe.kind {
        ProbeKind::Scalar(ScalarOutput::Layout(layout)) | ProbeKind::Exists(Some(layout)) => {
            Some(OutputTypes::Layout(layout))
        }
        ProbeKind::RowTest {
            output: Some(layout),
            ..
        } => Some(OutputTypes::Layout(layout)),
        ProbeKind::Array(oid) => Some(OutputTypes::Element(*oid)),
        ProbeKind::Row(types) => Some(OutputTypes::Row(types)),
        _ => None,
    };
    if let Some(types) = types {
        todo.push(Task::ResolveOutput(types));
    }
    todo.push(Task::Visit(&probe.input));
}

pub(super) fn schedule_on<'a>(
    todo: &mut Vec<Task<'a>>,
    condition: &'a physical_plan::JoinCondition<BindingId, catalog::Oid>,
) {
    if !condition.on_probes.is_empty() {
        todo.push(Task::LeaveOuter);
        for probe in condition.on_probes.iter().rev() {
            visit(todo, probe);
        }
        todo.push(Task::EnterPair(condition.parent_width));
    }
}

// qualify() evaluates lazy probes over the parent prefix and this
// candidate pair. Only ON expressions can address their result slots.
pub(super) fn qualify(
    access: &Access<'_>,
    probes: &[Probe],
    children: Vec<Input>,
    row: &mut Slots,
    number: &mut usize,
) -> Option<Vec<Edge>> {
    let mut edges = Vec::with_capacity(probes.len());
    let mut values = Vec::with_capacity(probes.len());
    for (probe, child) in probes.iter().zip(children) {
        let name = Name::allocate(probe, number);
        values.push(Some(match &probe.kind {
            ProbeKind::Row(types) => Label::ProbeRow(format!("({})", name.title()), types.len()),
            ProbeKind::RowTest {
                comparison, any, ..
            } => name.comparison(access, comparison, *any, row, child.slots.len(), None)?,
            ProbeKind::Scalar(_) | ProbeKind::Array(_) | ProbeKind::Exists(_) => name.slot(),
            // These strategies are specific to ScalarApply.
            ProbeKind::IntegerExists { .. }
            | ProbeKind::IntegerLookup { .. }
            | ProbeKind::StartupFilter => return None,
        }));
        edges.push(Edge {
            child: child.id,
            role: Role::Attached(name),
        });
    }
    row.extend(values);
    Some(edges)
}

pub(super) struct Application<'a> {
    owner: &'a Node,
    values: Option<String>,
    plan: ScalarApplication<'a, BindingId, catalog::Oid>,
    images: Option<Slots>,
    names: Vec<Name>,
    attachments: Vec<(Name, &'a ScalarProbe<BindingId, catalog::Oid>)>,
}

impl<'a> Application<'a> {
    pub fn schedule(
        owner: &'a Node,
        plan: ScalarApplication<'a, BindingId, catalog::Oid>,
        images: Option<Slots>,
        todo: &mut Vec<Task<'a>>,
        desc: &mut Description<'a>,
    ) -> Option<()> {
        // A pulled-up VALUES scan can own correlated filter probes directly.
        // Allocate the range name first, then emit the scan after its subplans.
        let (values, images) = match plan.outer {
            Node::Values { rows } if !plan.filters.is_empty() && plan.probes.iter()
                .all(|p| !p.fixed_for_scan() && matches!(p.kind, ProbeKind::Scalar(_))) => {
                let (alias, slots) = desc.value_columns(plan.outer, rows.first()?.len(), None);
                (Some(alias), Some(slots))
            }
            _ => (None, images),
        };
        let number = &mut desc.subplans;
        let shared = ScalarProbe::shared_slots(plan.probes);
        let mut names = Vec::with_capacity(plan.probes.len());
        let mut attachments = Vec::new();
        for (i, probe) in plan.probes.iter().enumerate() {
            if let Some(index) = shared
                .as_ref()
                .map(|map| map[i])
                .filter(|index| *index != i)
            {
                names.push(*names.get(index)?);
                continue;
            }
            let name = Name::allocate(probe, number);
            names.push(name);
            attachments.push((name, probe));
        }
        // BindOuter uses the driver row in lazy probes and the ancestor
        // row in startup probes. Keep each group in physical slot order.
        attachments.sort_by_key(|(name, _)| name.startup());
        let local = attachments.partition_point(|(name, _)| !name.startup());
        let outer = plan.outer;
        todo.push(Task::Apply(Self {
            owner,
            values,
            plan,
            images: images.clone(),
            names,
            attachments: attachments.clone(),
        }));
        for (group, leave) in [
            (&attachments[local..], false),
            (&attachments[..local], true),
        ] {
            if leave {
                todo.push(Task::LeaveOuter);
            }
            for (_, probe) in group.iter().rev() {
                visit(todo, probe);
            }
        }
        if let Some(slots) = images {
            todo.push(Task::BoundOuter(slots));
        } else if matches!(outer, Node::OneRow) {
            todo.push(Task::BoundOuter(Vec::new()));
        } else {
            todo.push(Task::EnterOuter(0));
            todo.push(Task::Visit(outer));
        }
        Some(())
    }

    pub fn finish(
        self,
        desc: &mut Description<'a>,
        access: &Access<'_>,
        inputs: &mut Vec<Input>,
        outer: Option<&Slots>,
    ) -> Option<Input> {
        let values_filter = self.values.is_some();
        let start = inputs.len().checked_sub(self.attachments.len())?;
        let mut startup = Vec::new();
        let mut comparisons = std::collections::BTreeMap::new();
        let mut children = Vec::with_capacity(self.attachments.len());
        let attached = inputs.split_off(start);
        // A RETURNING projection reads the writer's batch directly.
        // The row image supplies a scope, not an additional scan.
        let (mut driver, mut slots) = if let Some(images) = self.images {
            (vec![], images)
        } else if matches!(self.plan.outer, Node::OneRow) {
            (vec![], Vec::new())
        } else {
            let input = inputs.pop()?;
            (vec![input.id], input.slots)
        };
        for ((name, probe), child) in self.attachments.into_iter().zip(attached) {
            use physical_plan::ExistsStrategy;
            let mut id = child.id;
            let label = |slot: physical_expr::InputSlot| child.slots.get(slot.0)?.as_ref()?.text();
            match &probe.kind {
                ProbeKind::StartupFilter => startup.push(name.slot().text()?.to_owned()),
                ProbeKind::IntegerLookup {
                    key,
                    inner,
                    output,
                    first_only,
                } => {
                    let key = expressions::term(access, key, &slots, outer, 0)?;
                    let op = Operator::Probe {
                        kind: "Scalar Lookup",
                        strategy: if *first_only {
                            "First Match"
                        } else {
                            "Single Row"
                        },
                        condition: format!("({} = {key})", label(*inner)?),
                        cache: None,
                    };
                    id = desc.step(op, Source::Probes(&probe.input), vec![id]);
                    if desc.verbose {
                        desc.steps[id.0].output.push(label(*output)?.to_owned());
                    }
                }
                ProbeKind::IntegerExists {
                    outer,
                    inner,
                    strategy,
                } => {
                    let key = slots.get(outer.0)?.as_ref()?.text()?;
                    let strategy = match strategy {
                        ExistsStrategy::Rescan => "Rescan",
                        ExistsStrategy::HashInner => {
                            id = desc.step(Operator::Hash, Source::Hash(&probe.input), vec![id]);
                            if desc.verbose {
                                desc.steps[id.0].output.push(label(*inner)?.to_owned());
                            }
                            "Hash Inner"
                        }
                        ExistsStrategy::HashOuter => {
                            if driver.is_empty() && matches!(self.plan.outer, Node::Images { .. }) {
                                driver.push(desc.step(
                                    Operator::Result,
                                    Source::Node(self.plan.outer),
                                    vec![],
                                ));
                            }
                            let input = driver.first_mut()?;
                            let hash =
                                desc.step(Operator::Hash, Source::Hash(self.owner), vec![*input]);
                            desc.forward_output(hash, *input);
                            *input = hash;
                            "Hash Outer"
                        }
                    };
                    let op = Operator::Probe {
                        kind: "Exists Probe",
                        strategy,
                        condition: format!("({} = {key})", label(*inner)?),
                        cache: None,
                    };
                    id = desc.step(op, Source::Probes(&probe.input), vec![id]);
                }
                ProbeKind::Scalar(_)
                | ProbeKind::Row(_)
                | ProbeKind::Exists(_)
                | ProbeKind::Array(_) => {}
                ProbeKind::RowTest {
                    comparison,
                    any,
                    materialize,
                    ..
                } => {
                    comparisons.insert(
                        name.number,
                        name.comparison(
                            access,
                            comparison,
                            *any,
                            &mut slots,
                            child.slots.len(),
                            outer,
                        )?,
                    );
                    if *materialize {
                        id = desc.step(
                            Operator::Materialize,
                            Source::Probes(&probe.input),
                            vec![id],
                        );
                        desc.forward_output(id, child.id);
                    }
                }
            }
            children.push(Edge {
                child: id,
                role: Role::Attached(name),
            });
        }
        slots.extend(
            self.names
                .into_iter()
                .zip(self.plan.probes)
                .map(|(name, probe)| {
                    Some(match &probe.kind {
                        ProbeKind::Row(types) => {
                            Label::ProbeRow(format!("({})", name.title()), types.len())
                        }
                        ProbeKind::RowTest { .. } => comparisons.remove(&name.number)?,
                        ProbeKind::Scalar(_) if values_filter || matches!(self.plan.outer, Node::Images { .. }) => {
                            Label::Plain(format!("({})", name.title()))
                        }
                        _ => name.slot(),
                    })
                }),
        );
        let filter = expressions::predicates(access, self.plan.filters, &slots, outer)?;
        if let Some(projection) = self.plan.projection {
            slots = expressions::project(access, projection, slots, outer)?.0;
        }
        let out = desc.push(
            if let Some(alias) = self.values {
                Operator::Values(alias)
            } else if !self.plan.probes.is_empty()
                && self
                    .plan
                    .probes
                    .iter()
                    .all(|p| matches!(p.kind, ProbeKind::Scalar(ScalarOutput::MinMax)))
            {
                Operator::ReplacedAggregate("MinMaxAggregate")
            } else if startup.is_empty() {
                Operator::Result
            } else {
                Operator::Gate(startup.join(" AND "))
            },
            Source::Node(self.owner),
            driver,
            slots,
        );
        let step = &mut desc.steps[out.id.0];
        // InitPlans precede the driving input in both formats. Keep
        // the executor's slot numbering and order within each group.
        attach(step, children);
        step.filter = filter;
        if desc.verbose {
            desc.describe_output(out.id, &out.slots);
        }
        Some(out)
    }
}

impl<'a> Description<'a> {
    pub(super) fn scalar_result(&mut self, owner: &'a Node, child: Id, minmax: bool) -> Input {
        self.subplans += 1;
        let name = Name {
            init: true,
            kind: if minmax { "minmax" } else { "expr" },
            number: self.subplans,
        };
        let out = self.push(
            if minmax {
                Operator::ReplacedAggregate("MinMaxAggregate")
            } else {
                Operator::Result
            },
            Source::Node(owner),
            vec![],
            vec![Some(name.slot())],
        );
        let step = &mut self.steps[out.id.0];
        step.children.push(Edge {
            child,
            role: Role::Attached(name),
        });
        if self.verbose {
            step.output.push(format!("({}).col1", name.title()));
        }
        out
    }
}

impl<'a> Description<'a> {
    pub(super) fn membership(
        &mut self,
        access: &Access<'_>,
        node: &'a Node,
        mut left: Input,
        right: Input,
        outer: Option<&Slots>,
    ) -> Option<Input> {
        use physical_plan::SubqueryTest;
        let Node::SubqueryFilter {
            inner,
            predicates,
            test,
            ..
        } = node
        else {
            return None;
        };
        let keys = test.builds_keys();
        let buffered = matches!(inner, Inner::Table(_)) && test.materializes(predicates.len());
        let mut child = right.id;
        if matches!(inner, Inner::Query(_)) {
            // prepare() drains the query before reading the driver. The
            // materialized cursor can be reopened without rerunning it.
            child = self.step(
                Operator::Materialize,
                Source::MembershipRead(node),
                vec![child],
            );
        } else if buffered {
            child = self.step(Operator::Materialize, Source::Probes(node), vec![child]);
        }
        if keys {
            child = self.step(Operator::Hash, Source::Hash(node), vec![child]);
        }

        // The executor binds both WHERE and the quantified comparison
        // against one concatenated row. Only the driver survives the test.
        let width = left.slots.len();
        left.slots.extend(right.slots);
        let mut restrictions = Vec::new();
        let mut local = Vec::new();
        for (i, p) in predicates.iter().enumerate() {
            let expr = expressions::term(access, p, &left.slots, outer, 0)?;
            if buffered && matches!(test, SubqueryTest::Exists { local, .. } if local.contains(&i))
            {
                local.push(expr);
            } else {
                restrictions.push(expr);
            }
        }
        if buffered {
            let scan = &mut self.steps[right.id.0];
            self.evidence[right.id.0].source = if local.is_empty() {
                Source::InnerBuild(node)
            } else {
                Source::FilteredBuild(node)
            };
            scan.filter = local;
        }
        self.subplans += 1;
        let kind = match test {
            SubqueryTest::Exists { .. } => "exists",
            SubqueryTest::Quantified { any: true, .. } => "any",
            SubqueryTest::Quantified { any: false, .. } => "all",
        };
        let name = Name {
            init: false,
            kind,
            number: self.subplans,
        };
        let test = match test {
            SubqueryTest::Exists { negated, .. } => {
                let exists = format!("EXISTS({})", name.title());
                if *negated {
                    format!("(NOT {exists})")
                } else {
                    exists
                }
            }
            SubqueryTest::Quantified {
                comparison, any, ..
            } => {
                let op = if *any { "ANY" } else { "ALL" };
                let expr = if let SubqueryTest::Quantified {
                    text: Some(probe), ..
                } = test
                {
                    let rhs = left.slots.get(width + probe.inner.0)?.as_ref()?.text()?;
                    let keys = probe
                        .keys
                        .iter()
                        .map(|(expr, reversed)| {
                            let lhs = expressions::term(access, expr, &left.slots, outer, 0)?;
                            Some(if *reversed {
                                format!("({rhs} = {lhs})")
                            } else {
                                format!("({lhs} = {rhs})")
                            })
                        })
                        .collect::<Option<Vec<_>>>()?;
                    match keys.as_slice() {
                        [] => return None,
                        [one] => one.clone(),
                        _ => format!("({})", keys.join(" AND ")),
                    }
                } else {
                    expressions::term(access, comparison, &left.slots, outer, 0)?
                };
                format!("({op} {expr})")
            }
        };
        left.slots.truncate(width);
        left.id = self.step(
            Operator::Membership {
                restrictions,
                prefilter: buffered.then_some(right.id),
            },
            Source::Node(node),
            vec![left.id],
        );
        let step = &mut self.steps[left.id.0];
        step.children.push(Edge {
            child,
            role: Role::Attached(name),
        });
        step.filter.push(test);
        if self.verbose {
            step.output = expressions::visible_output(&left.slots)?;
        }
        Some(left)
    }
}

pub(super) fn attach(step: &mut Step, children: Vec<Edge>) {
    if children.is_empty() {
        return;
    }
    step.children.extend(children);
    step.children.sort_by_key(|edge| match edge.role {
        Role::Attached(name) if name.init => 0,
        Role::Attached(_) => 2,
        _ => 1,
    });
}
