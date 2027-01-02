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

use super::{Kind, Node, Select};

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum MergeMatch {
    Matched,
    BySource,
    ByTarget,
}

pub(crate) enum MergeAction {
    Nothing,
    Update(Vec<Node>),
    Delete,
    Insert(Vec<Node>, Vec<Node>, u64),
}

pub(crate) struct MergeBranch {
    pub category: MergeMatch,
    pub guard: Option<Node>,
    pub action: MergeAction,
}

impl Node {
    fn merge_scope(&self) -> Option<&Self> {
        self.children.last().filter(|n| n.kind == Kind::MergeScope)
    }

    pub fn merge_names(&self) -> &[Self] {
        self.merge_scope().map_or(&[], |scope| &scope.children)
    }

    /// Project the USING join independently of the target. INSERT-only
    /// statements carry it on the left of the generated anti join.
    pub fn merge_joined_source(&self) -> Option<Self> {
        let (action, _) = self.merge_actions()?;
        let source = if action.kind == Kind::Merge {
            let read = action.children.first()?.children.first()?;
            let from = read
                .children
                .iter()
                .find(|node| node.kind == Kind::FromList)?;
            let join = from.children.first()?;
            if join.kind != Kind::JoinedTable {
                return None;
            }
            crate::query::join_left(join)
        } else {
            action.write_sources().first()?
        };
        if source.kind != Kind::JoinedTable && source.as_derived_table().is_none() {
            return None;
        }
        let mut read = Box::<Select>::default();
        read.from = vec![source.copy_subtree()];
        read.projection = vec![Self::projection(Self::new(Kind::Star, vec![]), None)];
        Self::select(read).ok()
    }

    /// Pull an extra scalar projection through a simple FROM subquery.
    /// The caller checks volatility on the original bound expressions.
    /// Require the same range name and qualified references, so copying
    /// into a deeper, table-free SELECT cannot capture a different column.
    pub fn inline_source_scalar(&self) -> Option<Self> {
        let [_, source] = self.as_query()?.sources() else {
            return None;
        };
        let derived = source.as_derived_table()?;
        let alias = derived.alias?.as_text();
        let query = derived.query.as_query()?;
        if derived.lateral
            || derived.joined
            || derived.snapshot.is_some()
            || !derived.columns.is_empty()
            || !query.has_only_projection_source_filter()
            || query.filter().is_some()
        {
            return None;
        }
        let [base] = query.sources() else { return None };
        let table = base.as_named_table()?;
        if table.alias.unwrap_or(table.name).as_text() != alias {
            return None;
        }
        let mut output = query.projections();
        if output.next()?.expression().as_node().kind != Kind::Star {
            return None;
        }
        let extra = output.next()?;
        if output.next().is_some() {
            return None;
        }
        let name = extra.alias()?.as_text();
        let scalar = extra.expression().as_node();
        scalar.scalar_query()?;
        if self.depth.saturating_add(scalar.depth) >= super::MAX_DEPTH {
            return None;
        }
        // Disallow references that could acquire a new outer binding
        // visible only after the target and source are in a common scope.
        let mut check = vec![scalar];
        while let Some(n) = check.pop() {
            if n.kind == Kind::Column && n.column_path().is_some_and(|path| path.len() != 2) {
                return None;
            }
            check.extend(&n.children);
        }
        let mut result = self.copy_subtree();
        let mut pending = Vec::new();
        for node in &mut result.children {
            if node.kind == Kind::FromList {
                node.children[1] = base.copy_subtree();
            } else {
                pending.push(node);
            }
        }
        let mut replaced = false;
        while let Some(n) = pending.pop() {
            if n.kind == Kind::FromList {
                return None;
            }
            if n.kind == Kind::Column {
                let [range, field] = n.column_path()? else {
                    return None;
                };
                if range.as_text() == alias && field.as_text() == name {
                    *n = scalar.copy_subtree();
                    replaced = true;
                }
            } else {
                pending.extend(&mut n.children);
            }
        }
        replaced.then_some(result)
    }

    pub fn simple_merge_equality(&self) -> bool {
        self.merge_scope().is_some_and(|scope| scope.value & 4 != 0)
    }

    pub fn merge_assignment_query(&self) -> Option<(Self, Vec<&[u8]>, usize)> {
        if self.merge_scope()?.value & 8 == 0 || self.merge_returns_rows() {
            return None;
        }
        let (update, [insert]) = self.merge_actions()? else {
            return None;
        };
        let [target] = crate::query::query_sources(update) else {
            return None;
        };
        let [source] = update.write_sources() else {
            return None;
        };
        target.as_named_table()?;
        source.as_named_table()?;
        let mut query = Box::<Select>::default();
        query.from = vec![target.copy_subtree(), source.copy_subtree()];
        query.filter = Some(crate::query::query_filter(update)?.copy_subtree());
        let mut columns = Vec::new();
        for assignment in crate::query::query_assignments(update) {
            let field = crate::query::assignment_target(assignment);
            let value = crate::query::assignment_value(assignment);
            let [name] = field.column_path()? else {
                return None;
            };
            columns.push(name.as_text());
            query
                .projection
                .push(Self::projection(value.copy_subtree(), None));
        }
        let split = columns.len();
        for field in crate::query::insert_columns(insert.children.get(1)?) {
            let [name] = field.column_path()? else {
                return None;
            };
            columns.push(name.as_text());
        }
        query.projection.extend(
            crate::query::query_projection(insert.insert_select()?)
                .iter()
                .map(Self::copy_subtree),
        );
        if split == 0 || split == columns.len() || columns.len() != query.projection.len() {
            return None;
        }
        Some((Self::select(query).ok()?, columns, split))
    }

    pub fn merge_returns_rows(&self) -> bool {
        self.merge_scope().is_some_and(|scope| scope.value & 1 != 0)
    }

    pub fn unreachable_merge_action(&self) -> bool {
        self.merge_scope().is_some_and(|scope| scope.value & 2 != 0)
    }

    pub fn merge_system_column(&self) -> Option<(&[u8], usize)> {
        self.merge_scope()
            .filter(|n| !n.as_text().is_empty())
            .map(|n| (n.as_text(), n.start))
    }

    fn merge_body(&self) -> &[Self] {
        &self.children[..self.children.len() - usize::from(self.merge_scope().is_some())]
    }

    pub fn merge_actions(&self) -> Option<(&Self, &[Self])> {
        let (first, mut rest) = self.merge_body().split_first()?;
        if self.merge_match_query().is_some() {
            rest = &rest[..rest.len() - 1];
        }
        (self.kind == Kind::Merge
            && matches!(first.kind, Kind::Update | Kind::Delete | Kind::Merge))
        .then_some((first, rest))
    }

    /// A separate projection chooses the first true WHEN for each
    /// matched join row. Its result is a one-based action number, or
    /// zero for DO NOTHING or no qualifying branch.
    pub fn merge_match_query(&self) -> Option<&Self> {
        self.merge_body().last().filter(|node| {
            self.kind == Kind::Merge && self.merge_body().len() > 1 && node.kind == Kind::Select
        })
    }

    fn matched_join(
        table: &Self,
        source: &Self,
        predicate: &Self,
        branches: &[MergeBranch],
    ) -> Result<Option<Self>, &'static str> {
        let mut matched = 0;
        let mut action = 0;
        let mut arms = Vec::new();
        let mut otherwise = Self::number("0", 0, 0)?;
        for branch in branches {
            let changes_target =
                matches!(branch.action, MergeAction::Update(_) | MergeAction::Delete);
            action += usize::from(changes_target);
            if branch.category != MergeMatch::Matched {
                continue;
            }
            matched += usize::from(changes_target);
            let value = if changes_target { action } else { 0 };
            let value = Self::number(&value.to_string(), 0, 0)?;
            if let Some(guard) = &branch.guard {
                arms.push(Self::new(Kind::When, vec![guard.copy_subtree(), value]));
            } else {
                otherwise = value;
            }
        }
        // Even a read-only MERGE must bind and evaluate its WHEN conditions.
        let read_only = branches.iter().all(|branch| {
            branch.category == MergeMatch::Matched && matches!(branch.action, MergeAction::Nothing)
        });
        if matched < 2 && !read_only {
            return Ok(None);
        }
        let choose = if arms.is_empty() {
            otherwise
        } else {
            Self::new(
                Kind::Case,
                vec![
                    Self::optional(None),
                    Self::new(Kind::WhenList, arms),
                    otherwise,
                ],
            )
            .expression(0, 0)?
        };
        let mut read = Box::<Select>::default();
        read.from = vec![table.copy_subtree(), source.copy_subtree()];
        read.filter = Some(predicate.copy_subtree());
        read.projection = vec![
            Self::projection(Self::number("1", 0, 0)?, None),
            Self::projection(choose, None),
        ];
        Ok(Some(Self::select(read)?))
    }

    pub fn merge_read(&self) -> Option<&Self> {
        self.children
            .first()
            .filter(|node| self.kind == Kind::Merge && node.kind == Kind::Select)
    }

    pub fn missing_merge_source(&self) -> bool {
        self.children.iter().any(|n| n.kind == Kind::JoinOn) && self.is_merge_action()
    }

    pub(crate) fn merge(
        target: Self,
        table: Self,
        source: Self,
        predicate: Self,
        branches: Vec<MergeBranch>,
        output: Option<Vec<Self>>,
    ) -> Result<Self, &'static str> {
        // Keep relation names and WHEN diagnostics outside the generated
        // action queries. The latter have different visible namespaces.
        let names = crate::query::table_qualifier_names;
        let mut labels = names(std::slice::from_ref(&table));
        labels.extend(names(std::slice::from_ref(&source)));
        let mut scope = Self::new(
            Kind::MergeScope,
            labels.into_iter().map(Self::copy_subtree).collect(),
        )
        .value(output.is_some().into());
        if matches!(predicate.binary_expression(), Some((super::ast::BinaryOperator::Equal, l, r))
            if l.column_path().is_some() && r.column_path().is_some())
            && !branches
                .iter()
                .any(|b| matches!(b.action, MergeAction::Nothing))
        {
            scope.value |= 4;
        }
        if matches!(branches.as_slice(), [
            MergeBranch { category: MergeMatch::Matched, guard: None, action: MergeAction::Update(_) },
            MergeBranch { category: MergeMatch::ByTarget, guard: None, action: MergeAction::Insert(columns, values, 0) }
        ] if !columns.is_empty() && columns.len() == values.len() && !values.iter().any(|v| v.kind == Kind::Default))
        {
            scope.value |= 8;
        }
        for guard in branches.iter().filter_map(|branch| branch.guard.as_ref()) {
            if let Some(node) = guard.find_column_reference(|path| {
                path.last().is_some_and(|name| {
                    matches!(
                        name.as_text(),
                        b"_rowid" | b"xmin" | b"xmax" | b"cmin" | b"cmax"
                    )
                })
            }) {
                let path = node.column_path().ok_or("invalid column reference")?;
                scope = scope
                    .bytes(path.last().unwrap().as_text().to_vec())
                    .at(path[0].start, path[0].end);
                break;
            }
        }
        // The action binder places the target first. PostgreSQL expands
        // a bare MERGE RETURNING * in source, then target, order.
        let output = output.map(|items| {
            let mut projections = Vec::new();
            for item in items {
                if item.children.first().is_some_and(|e| e.kind == Kind::Star) {
                    let names =
                        |node| crate::query::table_qualifier_names(std::slice::from_ref(node));
                    let mut sources = names(&source);
                    let targets = names(&table);
                    if !sources.is_empty() && !targets.is_empty() {
                        sources.extend(targets);
                        for name in sources {
                            let fields = Self::new(
                                Kind::Column,
                                vec![name.copy_subtree(), Self::new(Kind::Star, vec![])],
                            );
                            projections.push(Self::projection(fields, None));
                        }
                        continue;
                    }
                }
                projections.push(item);
            }
            projections
        });
        let matched_join = Self::matched_join(&table, &source, &predicate, &branches)?;
        let mut prior: [Option<Node>; 3] = [None, None, None];
        let mut unconditional = [false; 3];
        let mut actions = Vec::new();
        let mut inserts = Vec::new();
        for MergeBranch {
            category,
            guard,
            action,
        } in branches
        {
            let index = category as usize;
            if unconditional[index] {
                scope.value |= 2;
                break;
            }
            unconditional[index] = guard.is_none();
            let previous = prior[index].take();
            // A NULL condition, like FALSE, leaves the candidate available
            // for the next WHEN of the same match category.
            let condition = match (previous.as_ref(), guard.as_ref()) {
                (Some(left), Some(right)) => Some(Self::binary(
                    "and".into(),
                    left.copy_subtree(),
                    right.copy_subtree(),
                )?),
                (None, Some(right)) => Some(right.copy_subtree()),
                (left, None) => left.map(Self::copy_subtree),
            };
            if let Some(guard) = guard {
                let skip = Self::new(
                    Kind::Is,
                    vec![guard, Self::new(Kind::Bool, vec![]).value(1)],
                )
                .value(1);
                prior[index] = Some(if let Some(left) = previous {
                    Self::binary("and".into(), left, skip)?
                } else {
                    skip
                });
            }
            let on = || Self::new(Kind::JoinOn, vec![predicate.copy_subtree()]);
            let mut parts = vec![Self::new(Kind::FromList, vec![table.copy_subtree()])];
            let kind = match action {
                MergeAction::Nothing => continue,
                MergeAction::Insert(columns, values, overriding) => {
                    if category != MergeMatch::ByTarget {
                        return Err("unexpected INSERT action");
                    }
                    let join = crate::query::joined_table(
                        Kind::AntiJoin,
                        source.copy_subtree(),
                        table.copy_subtree(),
                        on(),
                    )?;
                    let mut insert = Self::merge_insert(
                        target.copy_subtree(),
                        join,
                        condition,
                        columns,
                        values,
                        overriding,
                    )?;
                    if let Some(items) = &output {
                        insert
                            .children
                            .push(Self::new(Kind::InsertTarget, vec![table.copy_subtree()]));
                        insert
                            .children
                            .push(Self::new(Kind::WriteSources, vec![source.copy_subtree()]));
                        insert.children.push(Self::merge_returning(items, "INSERT"));
                    }
                    inserts.push(insert);
                    continue;
                }
                MergeAction::Update(values) => {
                    parts.push(Self::new(Kind::AssignList, values));
                    Kind::Update
                }
                MergeAction::Delete => Kind::Delete,
            };
            parts.push(Self::new(Kind::WriteSources, vec![source.copy_subtree()]).value(1));
            let filter = match category {
                MergeMatch::Matched => Some(if let Some(condition) = condition {
                    Self::binary("and".into(), predicate.copy_subtree(), condition)?
                } else {
                    predicate.copy_subtree()
                }),
                MergeMatch::BySource => {
                    parts.push(on());
                    condition
                }
                MergeMatch::ByTarget => return Err("unexpected matched action"),
            };
            if let Some(filter) = filter {
                parts.push(Self::new(Kind::Where, vec![filter]));
            }
            if let Some(items) = &output {
                parts.push(Self::merge_returning(
                    items,
                    if kind == Kind::Update {
                        "UPDATE"
                    } else {
                        "DELETE"
                    },
                ));
            }
            actions.push(Self::new(kind, parts));
        }
        actions.extend(inserts);
        if actions.is_empty() {
            if output.is_some() {
                return Err("RETURNING without a merge action");
            }
            if let Some(read) = matched_join {
                return Ok(Self::new(Kind::Merge, vec![read, scope]));
            }
            let mut read = Box::<Select>::default();
            read.from = vec![table, source];
            read.filter = Some(predicate);
            read.projection
                .push(Self::projection(Self::number("1", 0, 0)?, None));
            actions.push(Self::select(read)?);
        }
        actions.extend(matched_join);
        actions.push(scope);
        Ok(Self::new(Kind::Merge, actions))
    }

    // Keep the origin of the generated literal on its existing metadata
    // word. A user-written string with the same bytes has no such origin.
    const MERGE_ACTION_VALUE: u64 = 1 << 63;

    pub fn is_merge_action_value(&self) -> bool {
        let node = self.unparenthesized();
        node.kind == Kind::String && node.value == Self::MERGE_ACTION_VALUE
    }

    // Each action has a fixed result for merge_action(). Bind it as text in
    // that action's projection, including when nested in a larger expression.
    fn merge_returning(items: &[Self], action: &str) -> Self {
        let call = |n: &Self| matches!(n.function_call(), Some(([], "merge_action", [])));
        let mut output = Vec::new();
        for item in items {
            let mut projected = item.copy_subtree();
            let label = call(&projected.children[0]);
            let mut pending = vec![&mut projected];
            while let Some(node) = pending.pop() {
                if call(node) {
                    *node = Self::new(Kind::String, vec![])
                        .value(Self::MERGE_ACTION_VALUE)
                        .bytes(action.as_bytes().to_vec())
                        .at(node.start, node.end);
                } else {
                    pending.extend(&mut node.children);
                }
            }
            if label {
                let name = Self::new(Kind::Ident, vec![]).text("merge_action".into());
                projected = Self::projection(projected.children.remove(0), Some(name));
            }
            output.push(projected);
        }
        Self::new(Kind::Returning, output)
    }

    fn merge_insert(
        target: Self,
        join: Self,
        filter: Option<Self>,
        columns: Vec<Self>,
        values: Vec<Self>,
        overriding: u64,
    ) -> Result<Self, &'static str> {
        let mut candidates = Box::<Select>::default();
        candidates.from.push(join);
        candidates.filter = filter;
        let mut assignments = Vec::with_capacity(values.len());
        for value in values {
            if value.kind == Kind::Default {
                assignments.push(value);
            } else {
                assignments.push(Self::new(Kind::MergeInput, vec![]));
                candidates.projection.push(Self::projection(value, None));
            }
        }
        // An all-default action still needs one invocation per candidate.
        if candidates.projection.is_empty() {
            // This column has no assignment target to infer an unknown type from.
            candidates
                .projection
                .push(Self::projection(Self::number("1", 0, 0)?, None));
        }
        let query = Self::new(Kind::InsertQuery, vec![Self::select(candidates)?]);
        let row = Self::new(Kind::ValueVector, assignments);
        let insert = Self::insert(
            Self::table(target, None)?,
            None,
            columns,
            Self::new(Kind::ValueList, vec![row]),
        )?
        .value(overriding);
        Ok(Self::new(Kind::Merge, vec![query, insert]))
    }

    pub fn is_merge_action(&self) -> bool {
        self.kind == Kind::Merge
            || self
                .children
                .iter()
                .any(|n| n.kind == Kind::WriteSources && n.value != 0)
    }
}
