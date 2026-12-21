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

use crate::ast::{
    AliasForm, IndexHintKind, InsertSource,
    JoinCondition, JoinKind, ParallelPolicy, SampleMethod, SampleScope, SetOperator,
};
pub use crate::ast::{NullPlacement, SortDirection};
use crate::node::{Kind, Node};
use crate::AstExpr;

#[derive(Clone, Copy)]
pub struct Query<'a>(&'a Node);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IdentityOverride {
    System,
    User,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExplainFormat {
    AnalyzeCostsOff,
    CostsOff { verbose: bool },
    Json { verbose: bool, analyze: bool, buffers: bool },
    Access,
    Extended,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ConflictSelect {
    Unlocked,
    Update,
    NoKeyUpdate,
    Share,
    KeyShare,
}

pub enum LockClause<'a> {
    KeyShare,
    KeyShareNoWait,
    KeyShareSkipLocked,
    Share,
    ShareNoWait,
    ShareSkipLocked,
    NoKeyUpdate,
    NoKeyUpdateNoWait,
    NoKeyUpdateSkipLocked,
    Wait,
    NoWait,
    SkipLocked,
    Duration(&'a str),
}

pub struct SortKey<'a> {
    pub comparison: sql_types::query::SortComparison,
    pub expression: &'a Node,
    pub direction: SortDirection,
    pub nulls: NullPlacement,
}

pub struct Grouping<'a>(&'a Node);

impl<'a> Grouping<'a> {
    pub fn keys(&self) -> impl Iterator<Item = SortKey<'a>> {
        grouping_keys(self.0).map(sort_key)
    }

    /// Sizes refer to consecutive slices of keys(), before key deduplication.
    pub fn set_factors(&self) -> Option<Vec<(bool, Vec<usize>)>> {
        child(self.0, Kind::GroupingSets)?;
        Some(self.0.children.iter().map(|sets| (
            sets.value != 0, sets.children.iter().map(|set| set.children.len()).collect()
        )).collect())
    }

    pub fn distinct(&self) -> bool {
        self.0.value != 0
    }

    pub fn rollup(&self) -> bool {
        grouping_with_rollup(self.0)
    }
}

pub struct Limit<'a> {
    pub ties_at: Option<usize>,
    pub count: Option<&'a Node>,
    pub offset: Option<&'a Node>,
}

pub struct Delete<'a> {
    syntax: &'a Node,
}

#[derive(Clone, Copy)]
pub struct Projection<'a>(&'a Node);

#[derive(Clone, Copy)]
pub struct JsonTable<'a> {
    pub syntax: &'a Node,
    pub document: &'a Node,
    pub path: &'a Node,
    pub alias: Option<&'a Node>,
}

#[derive(Clone, Copy)]
pub struct NamedTable<'a> {
    pub only: bool,
    pub schema: Option<&'a Node>,
    pub name: &'a Node,
    pub alias: Option<&'a Node>,
    pub columns: &'a [Node],
    pub index_hints: &'a [Node],
    pub sampling: Option<&'a Node>,
    pub snapshot: Option<&'a Node>,
    pub partitions: &'a [Node],
}

pub struct SamplingClause<'a> {
    pub method: SampleMethod,
    pub scope: SampleScope,
    pub percent: &'a Node,
    pub seed: Option<&'a Node>,
}

pub struct DerivedTable<'a> {
    pub joined: bool,
    pub query: &'a Node,
    pub alias: Option<&'a Node>,
    pub columns: &'a [Node],
    pub snapshot: Option<&'a Node>,
    pub lateral: bool,
}

pub struct UnnestTable<'a> {
    pub arguments: &'a [Node],
    pub alias: Option<&'a Node>,
    pub columns: &'a [Node],
}

pub struct GeneratorTable<'a> {
    pub function_source: bool,
    pub ordinality: bool,
    pub columns: &'a [Node],
    pub argument: &'a Node,
    pub alias: Option<&'a Node>,
    pub name: &'a [u8],
}

pub struct HybridSearchTable<'a> {
    pub source: &'a Node,
    pub alias: Option<&'a Node>,
}

#[derive(Clone, Copy)]
pub struct WithClause<'a>(Option<&'a Node>);

impl<'a> WithClause<'a> {
    pub fn definitions(self) -> impl ExactSizeIterator<Item = CommonTable<'a>> {
        self.0.map_or(&[][..], |with| with.children.as_slice()).iter().map(|cte| CommonTable {
            materialized: cte.value == 1,
            inline_requested: cte.value == 2,
            name: cte_name(cte),
            columns: cte_columns(cte),
            query: cte_query(cte),
            search: child(cte, Kind::SearchClause).map(|n| SearchClause {
                offset: n.start, breadth: n.value != 0,
                keys: &n.children[0].children, sequence: &n.children[1],
            }),
            cycle: child(cte, Kind::CycleClause).map(|n| CycleClause {
                offset: n.start, keys: &n.children[0].children,
                mark: &n.children[1], path: &n.children[2], values: n.children.get(3),
            }),
        })
    }

    pub fn is_recursive(self) -> bool {
        self.0.is_some_and(|with| with.value != 0)
    }
}

pub enum ConflictTarget<'a> {
    Columns(&'a [Node]),
    Constraint(&'a [u8]),
}

#[derive(Clone, Copy)]
pub struct SearchClause<'a> {
    pub offset: usize,
    pub breadth: bool,
    pub keys: &'a [Node],
    pub sequence: &'a Node,
}

#[derive(Clone, Copy)]
pub struct CycleClause<'a> {
    pub offset: usize,
    pub keys: &'a [Node],
    pub mark: &'a Node,
    pub path: &'a Node,
    pub values: Option<&'a Node>,
}

pub struct CommonTable<'a> {
    pub search: Option<SearchClause<'a>>,
    pub cycle: Option<CycleClause<'a>>,
    pub materialized: bool,
    pub inline_requested: bool,
    pub name: &'a Node,
    pub columns: &'a [Node],
    pub query: &'a Node,
}

impl CommonTable<'_> {
    /// Carry the parent's generated columns through joins and projection.
    /// During iteration these columns are addressable by name but omitted
    /// from star expansion, so the original UNION width is unchanged.
    pub fn traversal_step(&self, step: &Node) -> Option<Node> {
        fn source<'a>(table: &'a Node, name: &[u8]) -> Option<&'a Node> {
            if let Some(join) = table.as_joined_table() {
                return source(join.left, name).or_else(|| source(join.right, name));
            }
            let item = table.as_named_query_table()?;
            (item.schema.is_none() && item.name.as_text() == name)
                .then_some(item.alias.unwrap_or(item.name))
        }
        let parent = step.as_query()?.sources().iter()
            .find_map(|table| source(table, self.name.as_text()))?;
        let mut result = step.copy_subtree();
        for key in self.search.map(|s| s.sequence).into_iter()
            .chain(self.cycle.into_iter().flat_map(|c| [c.mark, c.path])) {
            let column = Node::new(Kind::Column, vec![parent.copy_subtree(), key.copy_subtree()]);
            if let Some(group) = result.children.iter_mut().find(|node| node.kind == Kind::GroupBy) {
                let list = group.children.first_mut().filter(|n| n.kind == Kind::SortList)?;
                list.children.push(Node::new(Kind::SortKey, vec![column.copy_subtree()]));
            }
            result.children.iter_mut().find(|n| n.kind == Kind::ProjectList)?
                .children.push(Node::projection(column, None));
        }
        Some(result)
    }
}

pub struct SetQuery<'a> {
    pub operator: SetOperator,
    pub operands: &'a [Node],
}

#[derive(Clone, Copy)]
pub struct RelationName<'a> {
    pub schema: Option<&'a Node>,
    pub name: &'a Node,
}

impl<'a> RelationName<'a> {
    fn from_node(relation: &'a Node) -> Self {
        Self {
            schema: relation_has_schema(relation).then(|| relation_schema(relation)),
            name: relation_name(relation),
        }
    }
}

pub struct JoinedTable<'a> {
    pub using_alias: Option<&'a Node>,
    pub kind: JoinKind,
    pub left: &'a Node,
    pub right: &'a Node,
    pub constraint: JoinConstraint<'a>,
}

pub enum JoinConstraint<'a> {
    None,
    On(&'a Node),
    Using(&'a [Node]),
    Natural,
}

impl Node {
    pub fn optimizer_parameter(&self) -> Option<(&[u8], &Node)> {
        if self.kind != Kind::OptParam {
            return None;
        }
        Some((hint_parameter_name(self).literal()?.text, hint_parameter_value(self)))
    }

    pub fn table_relation(&self) -> Option<RelationName<'_>> {
        let source = self.children.first()?;
        (self.kind == Kind::Table && source.kind == Kind::Relation)
            .then(|| RelationName::from_node(source))
    }

    pub fn as_query(&self) -> Option<Query<'_>> {
        (self.kind == Kind::Select).then_some(Query(self))
    }

    pub fn explained_select(&self) -> Option<(&Node, ExplainFormat)> {
        match (self.kind, self.children.as_slice()) {
            (Kind::Explain, [query]) if query.kind == Kind::Select => Some((query, ExplainFormat::Access)),
            (Kind::Explain, [format, query]) if query.kind == Kind::Merge && format.kind == Kind::ExplainPgAnalyzeCostsOff =>
                Some((query, ExplainFormat::AnalyzeCostsOff)),
            (Kind::Explain, [format, query]) if query.kind == Kind::Insert && format.kind == Kind::ExplainPgJsonCostsOff =>
                Some((query, ExplainFormat::Json { verbose: false, analyze: false, buffers: false })),
            (Kind::Explain, [format, query]) if matches!(query.kind, Kind::Delete | Kind::Insert | Kind::Update | Kind::Merge)
                && matches!(format.kind, Kind::ExplainCostsOff | Kind::ExplainVerboseCostsOff) =>
                Some((query, ExplainFormat::CostsOff { verbose: format.kind == Kind::ExplainVerboseCostsOff })),
            (Kind::Explain, [format, query]) if query.kind == Kind::Select => match format.kind {
                Kind::ExplainPgAnalyzeCostsOff => Some((query, ExplainFormat::AnalyzeCostsOff)),
                Kind::ExplainCostsOff | Kind::ExplainVerboseCostsOff => Some((query,
                    ExplainFormat::CostsOff { verbose: format.kind == Kind::ExplainVerboseCostsOff })),
                Kind::ExplainPgJson | Kind::ExplainPgVerboseJson | Kind::ExplainPgAnalyzeJson
                | Kind::ExplainPgBuffersJson => Some((query, ExplainFormat::Json {
                    verbose: format.kind == Kind::ExplainPgVerboseJson,
                    analyze: matches!(format.kind, Kind::ExplainPgAnalyzeJson | Kind::ExplainPgBuffersJson),
                    buffers: format.kind == Kind::ExplainPgBuffersJson,
                })),
                Kind::ExplainTraditional => Some((query, ExplainFormat::Access)),
                Kind::ExplainExtended => Some((query, ExplainFormat::Extended)),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn with_clause(&self) -> WithClause<'_> {
        WithClause(if self.kind == Kind::WithClause { Some(self) } else { child(self, Kind::WithClause) })
    }

    // A standalone EXISTS projection has no outer relations or siblings.
    // Its recursive work tables can be bound for the duration of this query
    // without making them visible to unrelated expressions or FROM items.
    fn recursive_exists(&self) -> Option<&Self> {
        if self.kind != Kind::Select || self.children.len() != 1 { return None; }
        let [item] = query_projection(self) else { return None };
        let mut value = projection_expression(item).unparenthesized();
        if value.kind == Kind::Cast {
            value = crate::expression::cast_argument(value);
        }
        value.exists_query().filter(|query| query.with_clause().is_recursive())
    }

    pub fn materialized_with_clause(&self) -> WithClause<'_> {
        self.recursive_exists().unwrap_or(self).with_clause()
    }

    // Inline planning moves each definition into one consumer. Share rows
    // for repeated reads (including later CTEs) and lateral references
    // across a join boundary. A nested WITH can shadow an outer name.
    fn shared_cte_input<'a>(&'a self, visible: &'a [Self], seen: &mut std::collections::HashSet<&'a [u8]>) -> bool {
        self.any_cte_input(|name, lateral| {
            visible.iter().any(|cte| cte_name(cte).as_text() == name)
                && (lateral || !seen.insert(name))
        })
    }

    /// Names read by this query body, excluding shadowed names and
    /// definitions inside its own WITH list.
    pub fn cte_inputs(&self) -> Vec<&[u8]> {
        let mut inputs = Vec::new();
        self.any_cte_input(|name, _| {
            inputs.push(name);
            false
        });
        inputs
    }

    // A read-only definition is demanded by the main body or by a later
    // demanded definition. A data-changing definition always runs.
    pub fn required_ctes(&self) -> Vec<bool> {
        let Some(clause) = self.materialized_with_clause().0 else { return Vec::new() };
        if self.materialized_with_clause().is_recursive() {
            return vec![true; clause.children.len()];
        }
        let mut referenced = std::collections::HashSet::new();
        let mut record = |name, _| {
            referenced.insert(name);
            false
        };
        self.any_cte_input(&mut record);
        let mut required = vec![false; clause.children.len()];
        for (i, cte) in clause.children.iter().enumerate().rev() {
            let body = cte_query(cte);
            if body.kind != Kind::Select || referenced.contains(cte_name(cte).as_text()) {
                required[i] = true;
                body.any_cte_input(|name, _| {
                    referenced.insert(name);
                    false
                });
            }
        }
        required
    }

    fn any_cte_input<'a>(&'a self, mut visit: impl FnMut(&'a [u8], bool) -> bool) -> bool {
        // Consumers request inputs in query order, including across UNION arms.
        let mut pending: Vec<_> = self.children.iter().rev().filter(|n| n.kind != Kind::WithClause)
            .map(|n| (n, false, 0)).collect();
        let mut shadowed = Vec::new();
        while let Some((node, lateral, depth)) = pending.pop() {
            shadowed.truncate(depth);
            if node.kind == Kind::Relation {
                let relation = RelationName::from_node(node);
                let name = relation.name.as_text();
                if relation.schema.is_none() && !shadowed.contains(&name) && visit(name, lateral) {
                    return true;
                }
                continue;
            }
            if node.kind == Kind::Select {
                shadowed.extend(node.with_clause().definitions().map(|cte| cte.name.as_text()));
            }
            let lateral = lateral || table_lateral(node);
            pending.extend(node.children.iter().rev().map(|n| (n, lateral, shadowed.len())));
        }
        false
    }

    /// Inline INSERT planning pushes a leading WITH into the SELECT.
    /// Rewrite restrictions apply to a command WITH, never to the
    /// SELECT's own WITH in INSERT INTO t WITH ... SELECT ...
    pub fn has_command_with(&self) -> bool {
        self.with_clause().0.is_some()
            || child(self, Kind::InsertQuery).is_some_and(|source| source.value != 0)
    }

    // Both the joined source and its RETURNING projection can bind a
    // single read-only passthrough definition in their own namespaces.
    pub(crate) fn simple_write_source(&self) -> bool {
        if self.kind != Kind::Update || self.with_clause().is_recursive() { return false; }
        let mut definitions = self.with_clause().definitions();
        let Some(def) = definitions.next() else { return false };
        if definitions.next().is_some() || def.materialized || !def.columns.is_empty() { return false; }
        let Some(q) = def.query.as_query() else { return false };
        let [projection] = query_projection(def.query) else { return false };
        let [base] = q.sources() else { return false };
        let [source] = self.write_sources() else { return false };
        q.has_only_projection_source_filter() && q.filter().is_none()
            && matches!(projection_expression(projection).wildcard_path(), Some([]))
            && base.as_named_query_table().is_some_and(|r| r.sampling.is_none() && r.snapshot.is_none())
            && source.as_named_query_table().is_some_and(|r| r.schema.is_none() && r.name.as_text()==def.name.as_text())
    }

    pub fn requires_cte_materialization(&self) -> bool {
        if self.materialized_with_clause().is_recursive() { return true; }
        let Some(clause) = self.with_clause().0 else { return false };
        let mut seen = std::collections::HashSet::new();
        // A subquery in the write body can refer back to the outer WITH
        // definitions. They must be accessible below that query boundary.
        matches!(self.kind, Kind::Merge | Kind::Insert)
            || matches!(self.kind, Kind::Update | Kind::Delete)
            && (self.children.iter().any(|n| n.kind != Kind::WithClause && n.contains_subquery())
                || child(self, Kind::WriteSources).is_some() && child(self, Kind::Returning).is_some()
                    && !self.simple_write_source())
            || self.kind == Kind::Select && self.shared_cte_input(&clause.children, &mut seen)
            || clause.children.iter().enumerate().any(|(i, cte)| {
                let body = cte_query(cte);
                // A nonrecursive definition can only read earlier siblings.
                cte.value == 1 || matches!(body.kind, Kind::Insert | Kind::Delete | Kind::Update | Kind::Merge)
                    || i > 0 && body.shared_cte_input(&clause.children[..i], &mut seen)
            })
    }

    /// A repeated read in a sole non-lateral derived table may need a
    /// materialization shared by both arms of a set operation. Move only
    /// read definitions, and never widen their scope over sibling queries.
    pub fn lift_shared_definitions(&self) -> Option<Node> {
        if self.with_clause().0.is_some() || self.children.iter()
            .any(|n| n.kind != Kind::FromList && n.contains_subquery()) { return None; }
        let [source] = query_sources(self) else { return None };
        let table = source.as_derived_table()?;
        let clause = table.query.with_clause();
        if table.lateral || clause.is_recursive() || !table.query.requires_cte_materialization()
            || clause.definitions().any(|d| d.query.as_query().is_none() || d.inline_requested)
        { return None; }
        let mut result = self.copy_subtree();
        let from = result.children.iter_mut().find(|n| n.kind == Kind::FromList)?;
        let derived = &mut from.children.first_mut()?.children;
        *derived.first_mut()? = table.query.without_with_clause();
        result.children.push(clause.0?.copy_subtree());
        Some(result)
    }

    /// Unqualified table references visible outside this syntax subtree.
    /// A nonrecursive name shadows an enclosing definition only AFTER
    /// its own body, while a recursive list is visible as a whole.
    pub fn free_relations(&self) -> Vec<&Node> {
        fn visit<'a>(n: &'a Node, shadow: &mut Vec<&'a [u8]>, out: &mut Vec<&'a Node>) {
            if n.kind == Kind::Table {
                if let Some(r) = n.table_relation() {
                    if r.schema.is_none() && !shadow.contains(&r.name.as_text()) {
                        out.push(r.name);
                    }
                }
            }
            let depth = shadow.len();
            let clause = n.with_clause();
            if clause.is_recursive() {
                shadow.extend(clause.definitions().map(|c| c.name.as_text()));
            }
            for c in clause.definitions() {
                visit(c.query, shadow, out);
                if !clause.is_recursive() { shadow.push(c.name.as_text()); }
            }
            for part in &n.children {
                if part.kind != Kind::WithClause { visit(part, shadow, out); }
            }
            shadow.truncate(depth);
        }
        let mut result = Vec::new();
        visit(self, &mut Vec::new(), &mut result);
        result
    }

    /// Keep the same source locations and parameter numbers when a binding
    /// decision adds a materialization fence.
    pub fn materialize_definition(&self) -> Option<Self> {
        let mut node = self.copy_subtree();
        let clause = node.children.iter_mut().find(|n| n.kind == Kind::WithClause)?;
        let [definition] = &mut clause.children[..] else { return None };
        definition.value = 1;
        Some(node)
    }

    // A SELECT of literals has no free identifiers that could be captured
    // at a deeper query level, and no effects that require materialization.
    fn literal_definition(&self) -> bool {
        let Some(cte) = self.with_clause().definitions().next() else { return false };
        cte.query.kind == Kind::Select && cte.query.children.len() == 1
            && !query_projection(cte.query).is_empty()
            && query_projection(cte.query).iter().all(|item|
                crate::expression::is_literal(projection_expression(item).unparenthesized()))
    }

    pub fn inline_shared_literals(&self) -> Option<Self> {
        self.literal_definition().then(|| self.inline_shared_definition())?
    }

    /// Copy a safe NOT MATERIALIZED input at each direct reference. Binding
    /// each copy independently gives self joins separate scan handles. Never
    /// move a definition into a scope where its table names could be captured.
    pub fn inline_shared_definition(&self) -> Option<Self> {
        let mut definitions = self.with_clause().definitions();
        let cte = definitions.next()?;
        if definitions.next().is_some() || !cte.inline_requested || self.with_clause().is_recursive()
            || self.as_query()?.lock().is_some() { return None; }
        let name = cte.name.as_text();
        let mut remaining = self.cte_inputs().into_iter().filter(|n| *n == name).count();
        if remaining < 2 { return None; }
        let mut node = self.without_with_clause();
        let nested = self.literal_definition();
        let mut pending = if nested {
            vec![&mut node]
        } else {
            node.children.iter_mut().find(|n| n.kind == Kind::FromList)?
                .children.iter_mut().collect()
        };
        while let Some(table) = pending.pop() {
            let Some(relation) = table.table_relation() else {
                if nested {
                    // Leave nested WITH visibility and row locks to the binder.
                    if table.kind == Kind::WithClause || table.as_query().is_some_and(|q| q.lock().is_some()) {
                        return None;
                    }
                    pending.extend(&mut table.children);
                }
                continue;
            };
            if relation.schema.is_some() || relation.name.as_text() != name { continue; }
            if table.children[1..].iter().any(|n| n.kind != Kind::TableAlias) { return None; }
            table.children[0] = cte.query.copy_subtree();
            if table.children.len() == 1 {
                table.children.push(Node::new(Kind::TableAlias, vec![cte.name.copy_subtree()]));
            }
            if !cte.columns.is_empty() {
                table.children.push(Node::new(Kind::DerivedColumns,
                    cte.columns.iter().map(Node::copy_subtree).collect()));
            }
            remaining = remaining.checked_sub(1)?;
        }
        (remaining == 0).then_some(node)
    }

    pub fn without_with_clause(&self) -> Self {
        let mut node = self.copy_subtree();
        if self.recursive_exists().is_some() {
            let mut stack = vec![&mut node];
            while let Some(expr) = stack.pop() {
                if expr.kind == Kind::Exists {
                    expr.children[0].children.retain(|child| child.kind != Kind::WithClause);
                    break;
                }
                stack.extend(&mut expr.children);
            }
        } else {
            node.children.retain(|child| child.kind != Kind::WithClause);
        }
        node
    }

    pub fn as_delete(&self) -> Option<Delete<'_>> {
        if self.kind != Kind::Delete
            || !self.children.iter().all(|node| {
                matches!(
                    node.kind,
                    Kind::WithClause | Kind::FromList | Kind::DeleteTargets | Kind::Where | Kind::Order | Kind::Limit | Kind::CommaLimit
                ) || is_timeout_hint_clause(node)
            })
        {
            return None;
        }
        Some(Delete { syntax: self })
    }

    pub fn array_assignment_target(&self) -> Option<(&Node, &[Node])> {
        if let (Kind::ArrayTarget, [column, path @ ..]) = (self.kind, self.children.as_slice()) {
            Some((column, path))
        } else {
            None
        }
    }

    pub fn joined_update(&self) -> Option<Update<'_>> {
        self.joined_write_target()?;
        (self.kind == Kind::Update).then_some(Update { syntax: self })
    }

    pub fn as_update(&self) -> Option<Update<'_>> {
        if self.kind != Kind::Update
            || !self.children.iter().all(|node| {
                matches!(node.kind,
                    Kind::WithClause | Kind::FromList | Kind::AssignList | Kind::Where | Kind::Order | Kind::Limit | Kind::CommaLimit | Kind::Ignore
                ) || is_timeout_hint_clause(node)
            })
        {
            return None;
        }
        Some(Update { syntax: self })
    }

    pub fn simple_insert_target(&self) -> Option<(NamedTable<'_>, &[Node])> {
        if self.kind != Kind::Insert
            || !self.children.iter().all(|child| {
                matches!(
                    child.kind,
                    Kind::InsertTarget
                        | Kind::InsertColumns
                        | Kind::InsertRows
                        | Kind::InsertQuery
                        | Kind::InsertAliasedRows
                        | Kind::InsertAssignments
                        | Kind::Replace
                        | Kind::Ignore
                        | Kind::DuplicateKeyAssignments
                        | Kind::OnConflictDoNothing
                ) || is_timeout_hint_clause(child)
            })
        {
            return None;
        }
        let table = insert_target(self).as_named_query_table()?;
        if !table.index_hints.is_empty() || table.sampling.is_some() || table.snapshot.is_some() {
            return None;
        }
        table.alias.is_none().then(|| (table, insert_columns(self)))
    }

    /// A single default row, optionally exposing one RETURNING expression.
    pub fn default_insert(&self) -> Option<(NamedTable<'_>, Option<&Node>)> {
        if self.kind != Kind::Insert || self.children.iter().any(|node| !matches!(node.kind,
            Kind::InsertTarget | Kind::InsertRows | Kind::WithClause | Kind::Returning)) {
            return None;
        }
        let mut rows = self.insert_value_rows()?;
        if rows.len() != 1 || !rows.next()?.is_empty() { return None; }
        let table = insert_target(self).as_named_query_table()?;
        let output = match child(self, Kind::Returning) {
            None => None,
            Some(items) => {
                let [item] = items.children.as_slice() else { return None };
                Some(projection_expression(item))
            }
        };
        Some((table, output))
    }

    pub fn insert_value_rows(&self) -> Option<impl ExactSizeIterator<Item = &[Node]>> {
        let rows = child(self, Kind::InsertRows)?;
        Some(rows.children.iter().map(row_elements))
    }

    pub fn identity_override(&self) -> Option<IdentityOverride> {
        match (self.kind, self.value) {
            (Kind::Insert, 1) => Some(IdentityOverride::System),
            (Kind::Insert, 2) => Some(IdentityOverride::User),
            _ => None,
        }
    }

    pub fn plain_values_target(&self) -> Option<(NamedTable<'_>, &[Node])> {
        if !self.children.iter().all(|child| {
            matches!(child.kind, Kind::InsertTarget | Kind::InsertColumns | Kind::InsertRows | Kind::OnConflictDoNothing)
                || is_timeout_hint_clause(child)
        }) {
            return None;
        }
        let (table, columns) = self.simple_insert_target()?;
        table.partitions.is_empty().then_some((table, columns))
    }

    pub fn insert_set_assignments(&self) -> Option<impl ExactSizeIterator<Item = (&Node, &Node)>> {
        let assignments = child(self, Kind::InsertAssignments)?;
        Some(assignments.children.iter().map(assignment_pair))
    }

    pub fn on_conflict_do_nothing(&self) -> bool {
        child(self, Kind::OnConflictDoNothing).is_some()
    }

    pub fn insert_source_kind(&self) -> InsertSource {
        insert_source(self)
    }

    pub fn insert_select(&self) -> Option<&Node> {
        let source = child(self, Kind::InsertQuery)?;
        source.children.first()
    }

    pub fn insert_duplicate_assignments(&self) -> Option<impl ExactSizeIterator<Item = (&Node, &Node)>> {
        let assignments = child(self, Kind::DuplicateKeyAssignments)?;
        Some(assignments.children.iter().map(assignment_pair))
    }

    pub fn insert_values_alias(&self) -> Option<DerivedTable<'_>> {
        let source = child(self, Kind::InsertAliasedRows)?;
        let [table] = query_sources(&source.children[0]) else {
            return None;
        };
        table.as_derived_table()
    }

    pub fn as_named_table(&self) -> Option<NamedTable<'_>> {
        self.as_named_query_table()
            .filter(|table| table.index_hints.is_empty() && table.sampling.is_none()
                && table.snapshot.is_none() && table.partitions.is_empty() && table.columns.is_empty())
    }

    pub fn as_named_query_table(&self) -> Option<NamedTable<'_>> {
        if self.kind != Kind::Table {
            return None;
        }
        let [relation, attributes @ ..] = self.children.as_slice() else {
            return None;
        };
        if relation.kind != Kind::Relation
            || !attributes.iter().all(|node| matches!(node.kind,
                Kind::TableAlias | Kind::DerivedColumns | Kind::TableIndexHints | Kind::Sample | Kind::Snapshot | Kind::UsePartition))
        {
            return None;
        }
        Some(NamedTable {
            only: self.value & 1 != 0,
            schema: relation_has_schema(relation).then(|| relation_schema(relation)),
            name: relation_name(relation),
            alias: table_has_alias(self).then(|| table_alias(self)),
            columns: table_columns(self),
            index_hints: table_index_hints(self),
            sampling: child(self, Kind::Sample),
            snapshot: child(self, Kind::Snapshot).map(|node| &node.children[0]),
            partitions: table_partitions(self),
        })
    }

    pub fn as_values_rows(&self) -> Option<&[Node]> {
        let [source] = self.children.as_slice() else { return None };
        (self.kind == Kind::Table && source.kind == Kind::Values).then(|| values_rows(source))
    }

    pub fn as_generator_table(&self) -> Option<GeneratorTable<'_>> {
        use crate::expression::{aggregate_quantifier, call_arguments, call_name, call_qualifiers, is_call_expression};

        if self.kind != Kind::TableCollection {
            return None;
        }
        let call = collection_table_expression(self).unparenthesized();
        if self.value != 0 {
            let name = if is_call_expression(call) {
                call_name(call)
            } else if let Some([name]) = call.column_path() {
                std::str::from_utf8(name.as_text()).ok()?
            } else {
                return None;
            };
            return Some(GeneratorTable {
                function_source: true,
                ordinality: self.value == 2,
                columns: child(self, Kind::DerivedColumns).map_or(&[], |n| &n.children),
                argument: call,
                alias: table_has_alias(self).then(|| table_alias(self)),
                name: name.as_bytes(),
            });
        }
        if call.kind != Kind::Function || !is_call_expression(call) || !call_qualifiers(call).is_empty()
            || !call_name(call).eq_ignore_ascii_case("generator")
            || aggregate_quantifier(call) != crate::AggregateQuantifier::Default
        {
            return None;
        }
        let [argument] = call_arguments(call) else { return None };
        Some(GeneratorTable {
            function_source: false,
            ordinality: false,
            columns: &[],
            argument,
            alias: table_has_alias(self).then(|| table_alias(self)),
            name: call_name(call).as_bytes(),
        })
    }

    pub fn as_json_table(&self) -> Option<JsonTable<'_>> {
        (self.kind == Kind::JsonTable).then(|| JsonTable {
            syntax: self,
            document: crate::expression::json_document(self),
            path: crate::expression::json_path(self),
            alias: table_has_alias(self).then(|| table_alias(self)),
        })
    }

    pub fn as_hybrid_search_table(&self) -> Option<HybridSearchTable<'_>> {
        let source = child(self, Kind::HybridSearchTable)?;
        Some(HybridSearchTable {
            source,
            alias: table_has_alias(self).then(|| table_alias(self)),
        })
    }

    pub fn as_unnest_table(&self) -> Option<UnnestTable<'_>> {
        (self.kind == Kind::UnnestTable).then(|| UnnestTable {
            arguments: unnest_arguments(self),
            alias: table_has_alias(self).then(|| table_alias(self)),
            columns: table_columns(self),
        })
    }

    pub fn as_derived_table(&self) -> Option<DerivedTable<'_>> {
        if self.kind != Kind::Table {
            return None;
        }
        let [query, attributes @ ..] = self.children.as_slice() else {
            return None;
        };
        if query.kind != Kind::Select
            || !attributes.iter().all(|node| {
                matches!(node.kind, Kind::TableAlias | Kind::DerivedColumns | Kind::ParenthesizedTable | Kind::Snapshot | Kind::Lateral)
            })
        {
            return None;
        }
        Some(DerivedTable {
            joined: self.value != 0,
            query,
            alias: table_has_alias(self).then(|| table_alias(self)),
            columns: table_columns(self),
            snapshot: child(self, Kind::Snapshot).map(|node| &node.children[0]),
            lateral: table_lateral(self),
        })
    }

    pub fn as_joined_table(&self) -> Option<JoinedTable<'_>> {
        if self.kind != Kind::JoinedTable {
            return None;
        }
        Some(JoinedTable {
            using_alias: table_has_alias(self).then(|| table_alias(self)),
            kind: join_kind(self),
            left: join_left(self),
            right: join_right(self),
            constraint: match join_condition(self) {
                JoinCondition::None => JoinConstraint::None,
                JoinCondition::On => JoinConstraint::On(join_predicate(self)),
                JoinCondition::Using => JoinConstraint::Using(join_columns(self)),
                JoinCondition::Natural => JoinConstraint::Natural,
            },
        })
    }

    pub fn has_lateral_source(&self) -> bool {
        let mut pending = vec![self];
        while let Some(node) = pending.pop() {
            if table_lateral(node) {
                return true;
            }
            if node.kind == Kind::JoinedTable {
                pending.push(join_right(node));
                pending.push(join_left(node));
            }
        }
        false
    }
}

pub struct Update<'a> {
    syntax: &'a Node,
}

impl<'a> Update<'a> {
    pub fn has_only_source_assignments_filter(&self) -> bool {
        self.syntax.children.iter().all(|node| {
            matches!(node.kind, Kind::FromList | Kind::AssignList | Kind::Where)
                || is_timeout_hint_clause(node)
        })
    }

    pub fn sources(&self) -> &'a [Node] {
        query_sources(self.syntax)
    }

    pub fn assignments(&self) -> impl ExactSizeIterator<Item = (&'a Node, &'a Node)> {
        query_assignments(self.syntax).iter().map(assignment_pair)
    }

    pub fn filter(&self) -> Option<AstExpr<'a>> {
        query_has_filter(self.syntax).then(|| AstExpr(query_filter(self.syntax)))
    }

    pub fn order(&self) -> impl ExactSizeIterator<Item = SortKey<'a>> {
        sort_keys(self.syntax)
    }

    pub fn limit(&self) -> Option<Limit<'a>> {
        limit_parts(self.syntax)
    }
}

impl<'a> Delete<'a> {
    pub fn sources(&self) -> &'a [Node] {
        query_sources(self.syntax)
    }

    pub fn targets(&self) -> impl ExactSizeIterator<Item = RelationName<'a>> {
        delete_targets(self.syntax).iter().map(RelationName::from_node)
    }

    pub fn filter(&self) -> Option<AstExpr<'a>> {
        query_has_filter(self.syntax).then(|| AstExpr(query_filter(self.syntax)))
    }

    pub fn order(&self) -> impl ExactSizeIterator<Item = SortKey<'a>> {
        sort_keys(self.syntax)
    }

    pub fn limit(&self) -> Option<Limit<'a>> {
        limit_parts(self.syntax)
    }
}

impl<'a> Query<'a> {
    pub fn has_only_projection_source_filter(self) -> bool {
        self.0.children.iter().all(|node| matches!(
            node.kind, Kind::ProjectList | Kind::FromList | Kind::Where
        ))
    }

    pub fn has_only_projection_source_filter_limit(self) -> bool {
        self.0.children.iter().all(|node| matches!(
            node.kind, Kind::ProjectList | Kind::FromList | Kind::Where | Kind::Limit | Kind::CommaLimit | Kind::Hints
        ))
    }

    pub fn has_only_approximate_read_clauses(self) -> bool {
        self.is_approximate() && self.0.children.iter().all(|node| matches!(
            node.kind, Kind::ProjectList | Kind::FromList | Kind::Order | Kind::Approximate
                | Kind::VectorParameters | Kind::Limit | Kind::CommaLimit
        ))
    }

    pub fn has_only_binding_clauses(self, allow_into: bool) -> bool {
        self.0.children.iter().all(|node| {
            matches!(
                node.kind,
                Kind::ProjectList
                    | Kind::SelectOptions
                    | Kind::FromList
                    | Kind::Where
                    | Kind::GroupBy
                    | Kind::Having
                    | Kind::Order
                    | Kind::Approximate
                    | Kind::VectorParameters
                    | Kind::Limit
                    | Kind::CommaLimit
                    | Kind::WithClause
                    | Kind::QueryLock
                    | Kind::NamedWindows
                    | Kind::Hints
                    | Kind::Union
                    | Kind::UnionAll
                    | Kind::Intersect
                    | Kind::IntersectAll
                    | Kind::ExceptAll
                    | Kind::Except
            ) || (allow_into && matches!(node.kind,
                Kind::IntoVariables | Kind::TrailingIntoVariables | Kind::IntoOutfile
                    | Kind::TrailingIntoOutfile | Kind::IntoDumpfile | Kind::TrailingIntoDumpfile))
        })
    }

    pub fn into_variables(self) -> Option<&'a [Node]> {
        let target = into(self.0)?;
        matches!(target.kind, Kind::IntoVariables | Kind::TrailingIntoVariables)
            .then(|| list(target, Kind::IntoVariableList))
    }

    pub fn values_list(self) -> bool {
        self.0.value & 2 != 0
    }

    pub fn options(self) -> &'a [Node] {
        query_options(self.0)
    }

    pub fn distinct_on(self) -> impl ExactSizeIterator<Item = SortKey<'a>> {
        self.options().iter().find(|node| node.kind == Kind::Distinct)
            .map_or(&[][..], |node| node.children.as_slice()).iter()
            .map(|expression| SortKey {
                expression, comparison: Default::default(), direction: SortDirection::Unspecified, nulls: NullPlacement::Default,
            })
    }

    pub fn hints(self) -> &'a [Node] {
        query_hints(self.0)
    }

    pub fn named_windows(self) -> &'a [Node] {
        query_windows(self.0)
    }

    pub fn lock_targets(self) -> &'a [Node] {
        child(self.0, Kind::QueryLock).and_then(|lock| child(&lock.children[0], Kind::Names))
            .map_or(&[], |names| names.children.as_slice())
    }

    pub fn lock(self) -> Option<LockClause<'a>> {
        let lock = &child(self.0, Kind::QueryLock)?.children[0];
        Some(match lock.kind {
            Kind::RowShare => match lock.children.first().map(Node::kind) {
                None | Some(Kind::Names) => LockClause::Share,
                Some(Kind::SkipLocked) => LockClause::ShareSkipLocked,
                _ => LockClause::ShareNoWait,
            },
            Kind::NoKeyUpdate => match lock.children.first().map(Node::kind) {
                None | Some(Kind::Names) => LockClause::NoKeyUpdate,
                Some(Kind::SkipLocked) => LockClause::NoKeyUpdateSkipLocked,
                _ => LockClause::NoKeyUpdateNoWait,
            },
            Kind::KeyShare => match lock.children.first().map(Node::kind) {
                None | Some(Kind::Names) => LockClause::KeyShare,
                Some(Kind::SkipLocked) => LockClause::KeyShareSkipLocked,
                _ => LockClause::KeyShareNoWait,
            },
            Kind::SkipLocked => LockClause::SkipLocked,
            _ if lock.value == u64::MAX && lock.text.is_empty() => LockClause::Wait,
            _ if lock.start == lock.end => LockClause::NoWait,
            _ => LockClause::Duration(lock.text.as_str()),
        })
    }

    pub fn has_into(self) -> bool {
        into(self.0).is_some()
    }

    pub fn into_file(self) -> Option<(crate::IntoKind, crate::FileOutputDefinition<'a>)> {
        let kind = crate::select_into::query_into_kind(self.0);
        matches!(kind, crate::IntoKind::Outfile | crate::IntoKind::Dumpfile)
            .then(|| (kind, crate::select_into::file_output_definition(self.0)))
    }

    pub fn projections(self) -> impl ExactSizeIterator<Item = Projection<'a>> + 'a {
        query_projection(self.0).iter().map(Projection)
    }

    pub fn sources(self) -> &'a [Node] {
        query_sources(self.0)
    }

    /// True for the read side of UPDATE FROM and DELETE USING.
    pub fn has_write_target(self) -> bool {
        child(self.0, Kind::FromList).is_some_and(|list| list.value != 0)
    }

    pub fn filter(self) -> Option<AstExpr<'a>> {
        query_has_filter(self.0).then(|| AstExpr(query_filter(self.0)))
    }

    pub fn grouping(self) -> Option<Grouping<'a>> {
        query_has_grouping(self.0).then(|| Grouping(query_grouping(self.0)))
    }

    pub fn having(self) -> Option<AstExpr<'a>> {
        query_has_having(self.0).then(|| AstExpr(query_having(self.0)))
    }

    pub fn order(self) -> impl ExactSizeIterator<Item = SortKey<'a>> {
        sort_keys(self.0)
    }

    pub fn limit(self) -> Option<Limit<'a>> {
        limit_parts(self.0)
    }

    pub fn is_approximate(self) -> bool {
        query_approximate(self.0)
    }

    pub fn vector_parameters(self) -> impl ExactSizeIterator<Item = (&'a str, &'a Node)> {
        query_vector_parameters(self.0)
            .iter()
            .map(|parameter| (vector_parameter_name(parameter), vector_parameter_value(parameter)))
    }

    pub fn with_clause(self) -> WithClause<'a> {
        self.0.with_clause()
    }

    pub fn free_relations(self) -> Vec<&'a Node> { self.0.free_relations() }

    pub fn relations(self) -> impl Iterator<Item = RelationName<'a>> {
        let mut references = new_relation_references(self.0);
        std::iter::from_fn(move || {
            references.advance_relation()
                .then(|| RelationName::from_node(references.relation_reference()))
        })
    }

    pub fn contains_with_clause(self) -> bool {
        let mut pending = vec![self.0];
        while let Some(node) = pending.pop() {
            if node.kind == Kind::WithClause {
                return true;
            }
            pending.extend(&node.children);
        }
        false
    }

    pub fn set_query(self) -> Option<SetQuery<'a>> {
        let operator = query_set_operator(self.0);
        (operator != SetOperator::None).then(|| SetQuery {
            operator,
            operands: query_set_operands(self.0),
        })
    }

    pub fn is_literal_query(self) -> bool {
        let ([projection] | [Node { kind: Kind::SelectOptions, .. }, projection]) =
            self.0.children.as_slice()
        else {
            return false;
        };
        fn literal(mut value: &Node) -> bool {
            while let Some(operand) = value.named_cast().map(|cast| cast.0)
                .or_else(|| value.explicit_collation().map(|collate| collate.0))
            {
                value = operand;
            }
            crate::expression::is_literal(value)
                || value.array_constructor_elements().or_else(|| value.row_expression())
                    .is_some_and(|fields| fields.iter().all(literal))
        }
        projection.kind == Kind::ProjectList
            && self.projections().all(|item| literal(item.expression().as_node()))
    }
}

fn sort_keys(query: &Node) -> impl ExactSizeIterator<Item = SortKey<'_>> {
    query_order(query).iter().map(sort_key)
}

pub(crate) fn sort_key(sort: &Node) -> SortKey<'_> {
    SortKey {
        expression: sort_expression(sort),
        comparison: match sort.as_text() {
            b"pattern" => sql_types::query::SortComparison::TextPattern,
            b"image" => sql_types::query::SortComparison::RecordImage,
            _ => sql_types::query::SortComparison::Default,
        },
        direction: sort_direction(sort),
        nulls: sort_null_placement(sort),
    }
}

fn limit_parts(query: &Node) -> Option<Limit<'_>> {
    query_has_limit(query).then(|| {
        let limit = query_limit(query);
        Limit {
            ties_at: limit.value.checked_sub(1).map(|n| n as usize),
            count: limit_count(limit),
            offset: limit_has_offset(limit).then(|| limit_offset(limit)),
        }
    })
}

impl<'a> Projection<'a> {
    pub fn node(self) -> &'a Node {
        self.0
    }

    pub fn expression(self) -> AstExpr<'a> {
        AstExpr(projection_expression(self.0))
    }

    pub fn alias(self) -> Option<&'a Node> {
        (projection_alias_form(self.0) != AliasForm::Absent).then(|| projection_alias(self.0))
    }
}

pub(crate) struct RelationReferences<'a> {
    pending: Vec<&'a Node>,
    current: Option<&'a Node>,
}

fn new_relation_references(query: &Node) -> RelationReferences<'_> {
    RelationReferences {
        pending: vec![query],
        current: None,
    }
}

impl<'a> RelationReferences<'a> {
    pub(crate) fn advance_relation(&mut self) -> bool {
        while let Some(node) = self.pending.pop() {
            self.pending.extend(node.children.iter().rev());
            if node.kind == Kind::Relation {
                self.current = Some(node);
                return true;
            }
        }
        self.current = None;
        false
    }

    pub(crate) fn relation_reference(&self) -> &'a Node {
        self.current.unwrap()
    }
}

pub(crate) fn child(node: &Node, kind: Kind) -> Option<&Node> {
    node.children.iter().find(|child| child.kind == kind)
}

pub(crate) fn list(node: &Node, kind: Kind) -> &[Node] {
    child(node, kind).map_or(&[], |child| child.children.as_slice())
}

fn required(node: &Node, kind: Kind) -> &Node {
    child(node, kind).unwrap()
}

pub(crate) fn explain_statement(explain: &Node) -> &Node {
    explain.children.last().unwrap()
}
pub(crate) fn explain_has_statement_id(explain: &Node) -> bool {
    child(explain, Kind::ExplainStatementId).is_some()
}
pub(crate) fn explain_statement_id(explain: &Node) -> &Node {
    &required(explain, Kind::ExplainStatementId).children[0]
}
pub fn identifier_is_quoted(identifier: &Node) -> bool {
    identifier.value != 0
}

pub(crate) fn query_options(query: &Node) -> &[Node] {
    list(query, Kind::SelectOptions)
}
pub(crate) fn query_projection(query: &Node) -> &[Node] {
    list(query, Kind::ProjectList)
}
pub(crate) fn query_sources(query: &Node) -> &[Node] {
    list(query, Kind::FromList)
}
pub(crate) fn query_has_filter(query: &Node) -> bool {
    child(query, Kind::Where).is_some()
}
pub(crate) fn query_filter(query: &Node) -> &Node {
    &required(query, Kind::Where).children[0]
}
pub(crate) fn query_has_grouping(query: &Node) -> bool {
    child(query, Kind::GroupBy).is_some()
}
pub(crate) fn query_grouping(query: &Node) -> &Node {
    required(query, Kind::GroupBy)
}
pub(crate) fn query_has_having(query: &Node) -> bool {
    child(query, Kind::Having).is_some()
}
pub(crate) fn query_having(query: &Node) -> &Node {
    &required(query, Kind::Having).children[0]
}
pub(crate) fn query_windows(query: &Node) -> &[Node] {
    list(query, Kind::NamedWindows)
}
pub(crate) fn query_order(query: &Node) -> &[Node] {
    list(query, Kind::Order)
}
fn limit(query: &Node) -> Option<&Node> {
    query
        .children
        .iter()
        .find(|child| matches!(child.kind, Kind::Limit | Kind::CommaLimit))
}
pub(crate) fn query_has_limit(query: &Node) -> bool {
    limit(query).is_some()
}
pub(crate) fn query_limit(query: &Node) -> &Node {
    limit(query).unwrap()
}
pub(crate) fn query_has_lock(query: &Node) -> bool {
    child(query, Kind::QueryLock).is_some()
}
pub(crate) fn query_lock(query: &Node) -> &Node {
    &required(query, Kind::QueryLock).children[0]
}
pub(crate) fn query_hints(query: &Node) -> &[Node] {
    list(query, Kind::Hints)
}

fn is_timeout_hint_clause(node: &Node) -> bool {
    node.kind == Kind::Hints && node.children.len() == 1
        && node.children[0].positive_timeout_us().is_some()
}

impl Node {
    pub fn positive_timeout_us(&self) -> Option<u64> {
        if self.kind != Kind::QueryTimeout {
            return None;
        }
        let value = crate::expression::integer_literal_value(hint_timeout(self));
        (1..=i64::MAX as u64).contains(&value).then_some(value)
    }

    pub fn write_timeout_us(&self) -> Option<u64> {
        query_hints(self).iter().find_map(Self::positive_timeout_us)
    }
}
pub(crate) fn query_ctes(query: &Node) -> &[Node] {
    list(query, Kind::WithClause)
}
fn set(query: &Node) -> Option<&Node> {
    query.children.iter().find(|child| {
        matches!(
            child.kind,
            Kind::Union | Kind::UnionAll | Kind::Intersect | Kind::IntersectAll | Kind::Except | Kind::ExceptAll
        )
    })
}
pub(crate) fn query_set_operator(query: &Node) -> SetOperator {
    match set(query).map(|set| set.kind) {
        None => SetOperator::None,
        Some(Kind::Union) => SetOperator::Union,
        Some(Kind::UnionAll) => SetOperator::UnionAll,
        Some(Kind::IntersectAll) => SetOperator::IntersectAll,
        Some(Kind::ExceptAll) => SetOperator::ExceptAll,
        Some(Kind::Intersect) => SetOperator::Intersect,
        Some(Kind::Except) => SetOperator::Except,
        _ => unreachable!(),
    }
}
pub(crate) fn query_set_operands(query: &Node) -> &[Node] {
    set(query).map_or(&[], |set| set.children.as_slice())
}
pub(crate) fn into(query: &Node) -> Option<&Node> {
    query.children.iter().find(|child| {
        matches!(
            child.kind,
            Kind::IntoVariables | Kind::TrailingIntoVariables
                | Kind::IntoOutfile | Kind::TrailingIntoOutfile
                | Kind::IntoDumpfile | Kind::TrailingIntoDumpfile
        )
    })
}
pub(crate) fn query_into_variables(query: &Node) -> &[Node] {
    into(query).map_or(&[], |into| list(into, Kind::IntoVariableList))
}
pub(crate) fn query_approximate(query: &Node) -> bool {
    child(query, Kind::Approximate).is_some()
}
pub(crate) fn query_vector_parameters(query: &Node) -> &[Node] {
    list(query, Kind::VectorParameters)
}
pub(crate) fn vector_parameter_name(parameter: &Node) -> &str {
    parameter.children[0].text.as_str()
}
pub(crate) fn vector_parameter_value(parameter: &Node) -> &Node {
    &parameter.children[1]
}
pub(crate) fn query_assignments(query: &Node) -> &[Node] {
    list(query, Kind::AssignList)
}
pub(crate) fn delete_targets(query: &Node) -> &[Node] {
    list(query, Kind::DeleteTargets)
}

pub(crate) fn projection_expression(projection: &Node) -> &Node {
    let expression = &projection.children[0];
    if matches!(expression.kind, Kind::Alias | Kind::StringAlias) {
        &expression.children[0]
    } else {
        expression
    }
}
pub(crate) fn projection_alias_form(projection: &Node) -> AliasForm {
    match projection.children[0].kind {
        Kind::Alias => AliasForm::Identifier,
        Kind::StringAlias => AliasForm::String,
        _ => AliasForm::Absent,
    }
}
pub(crate) fn projection_alias(projection: &Node) -> &Node {
    &projection.children[0].children[1]
}
pub(crate) fn grouping_keys(grouping: &Node) -> impl Iterator<Item = &Node> {
    grouping.children.iter().flat_map(|node| match node.kind {
        Kind::GroupingSets => node.children.as_slice(),
        Kind::SortList => std::slice::from_ref(node),
        _ => &[],
    }).flat_map(|list| list.children.iter())
}
pub(crate) fn grouping_with_rollup(grouping: &Node) -> bool {
    child(grouping, Kind::Rollup).is_some()
}
pub(crate) fn sort_expression(sort: &Node) -> &Node {
    &sort.children[0]
}
pub(crate) fn sort_direction(sort: &Node) -> SortDirection {
    match sort.children.get(1).map(|direction| direction.kind) {
        Some(Kind::Asc) => SortDirection::Ascending,
        Some(Kind::Desc) => SortDirection::Descending,
        _ => SortDirection::Unspecified,
    }
}
pub(crate) fn sort_null_placement(sort: &Node) -> NullPlacement {
    match sort.value {
        1 => NullPlacement::First,
        2 => NullPlacement::Last,
        _ => NullPlacement::Default,
    }
}
pub(crate) fn limit_count(limit: &Node) -> Option<&Node> {
    let count = &limit.children[usize::from(limit.kind == Kind::CommaLimit)];
    (count.kind != Kind::Missing).then_some(count)
}
pub(crate) fn limit_has_offset(limit: &Node) -> bool {
    limit.children.len() == 2
}
pub(crate) fn limit_offset(limit: &Node) -> &Node {
    &limit.children[usize::from(limit.kind == Kind::Limit)]
}
pub(crate) fn cte_name(cte: &Node) -> &Node {
    required(cte, Kind::Ident)
}
pub(crate) fn cte_columns(cte: &Node) -> &[Node] {
    list(cte, Kind::ColumnList)
}
pub(crate) fn cte_query(cte: &Node) -> &Node {
    &cte.children[2]
}
pub fn assignment_target(assignment: &Node) -> &Node {
    &assignment.children[0]
}
pub fn assignment_value(assignment: &Node) -> &Node {
    &assignment.children[1]
}

fn assignment_pair(assignment: &Node) -> (&Node, &Node) {
    (assignment_target(assignment), assignment_value(assignment))
}
pub(crate) fn insert_target(insert: &Node) -> &Node {
    &required(insert, Kind::InsertTarget).children[0]
}
pub(crate) fn insert_columns(insert: &Node) -> &[Node] {
    list(insert, Kind::InsertColumns)
}
pub(crate) fn insert_source(insert: &Node) -> InsertSource {
    if child(insert, Kind::InsertRows).is_some() {
        InsertSource::Rows
    } else if child(insert, Kind::InsertQuery).is_some() {
        InsertSource::Query
    } else if child(insert, Kind::InsertAliasedRows).is_some() {
        InsertSource::AliasedRows
    } else {
        InsertSource::Assignments
    }
}
pub(crate) fn insert_query(insert: &Node) -> &Node {
    &child(insert, Kind::InsertQuery)
        .unwrap_or_else(|| required(insert, Kind::InsertAliasedRows)).children[0]
}
pub(crate) fn insert_rows(insert: &Node) -> &[Node] {
    list(insert, Kind::InsertRows)
}
pub(crate) fn insert_assignments(insert: &Node) -> &[Node] {
    list(insert, Kind::InsertAssignments)
}
pub(crate) fn insert_on_duplicate(insert: &Node) -> &[Node] {
    list(insert, Kind::DuplicateKeyAssignments)
}
pub fn row_elements(row: &Node) -> &[Node] {
    &row.children
}

pub fn name_parts(name: &Node) -> &[Node] {
    if name.kind == Kind::Ident {
        return std::slice::from_ref(name);
    }
    let name = child(name, Kind::CallName).unwrap_or(name);
    let first = name
        .children
        .iter()
        .position(|part| part.kind == Kind::Ident)
        .unwrap_or(name.children.len());
    let count = name.children[first..]
        .iter()
        .take_while(|part| part.kind == Kind::Ident)
        .count();
    &name.children[first..first + count]
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum TriggerRow {
    Old,
    New,
}

pub fn trigger_field_reference(node: &Node) -> Option<(TriggerRow, &[u8])> {
    if node.kind != Kind::Column || name_is_wildcard(node) {
        return None;
    }
    let [row, name] = name_parts(node) else { return None };
    let row = row.as_text();
    let row = if row.eq_ignore_ascii_case(b"old") {
        TriggerRow::Old
    } else if row.eq_ignore_ascii_case(b"new") {
        TriggerRow::New
    } else {
        return None;
    };
    Some((row, name.as_text()))
}

pub fn trigger_field_references(root: &Node) -> Vec<(&Node, TriggerRow, &[u8])> {
    let mut pending = vec![root];
    let mut fields = Vec::new();
    while let Some(node) = pending.pop() {
        if let Some((row, name)) = trigger_field_reference(node) {
            fields.push((node, row, name));
        }
        pending.extend(node.children.iter().rev());
    }
    fields
}
pub fn name_is_wildcard(name: &Node) -> bool {
    name.is_wildcard()
}
pub(crate) fn relation_has_schema(relation: &Node) -> bool {
    name_parts(relation).len() == 2
}
pub(crate) fn relation_schema(relation: &Node) -> &Node {
    &name_parts(relation)[0]
}
pub(crate) fn relation_name(relation: &Node) -> &Node {
    name_parts(relation).last().unwrap()
}
pub(crate) fn table_source(table: &Node) -> &Node {
    &table.children[0]
}
fn table_alias_node(table: &Node) -> Option<&Node> {
    child(table, Kind::TableAlias)
}
pub(crate) fn table_has_alias(table: &Node) -> bool {
    table_alias_node(table).is_some()
}
pub(crate) fn table_alias(table: &Node) -> &Node {
    &table_alias_node(table).unwrap().children[0]
}

pub(crate) fn query_qualifier_names(query: &Node) -> Vec<&Node> {
    table_qualifier_names(query_sources(query))
}

pub(crate) fn table_qualifier_names(from: &[Node]) -> Vec<&Node> {
    let mut tables: Vec<_> = from.iter().rev().collect();
    let mut names = Vec::new();
    while let Some(table) = tables.pop() {
        if table_has_alias(table) {
            names.push(table_alias(table));
        } else if table.kind == Kind::JoinedTable {
            tables.extend([join_right(table), join_left(table)]);
        } else if table.kind == Kind::Table && table_source(table).kind == Kind::Relation {
            names.push(relation_name(table_source(table)));
        }
    }
    names
}
pub(crate) fn table_columns(table: &Node) -> &[Node] {
    list(table, Kind::DerivedColumns)
}
pub(crate) fn table_lateral(table: &Node) -> bool {
    child(table, Kind::Lateral).is_some()
}
pub(crate) fn table_parenthesized(table: &Node) -> bool {
    child(table, Kind::ParenthesizedTable).is_some()
}
pub(crate) fn table_partitions(table: &Node) -> &[Node] {
    child(table, Kind::UsePartition).map_or(&[], |partition| list(partition, Kind::Names))
}
pub(crate) fn table_index_hints(table: &Node) -> &[Node] {
    list(table, Kind::TableIndexHints)
}
pub(crate) fn table_has_sample(table: &Node) -> bool {
    child(table, Kind::Sample).is_some()
}
pub(crate) fn table_sample(table: &Node) -> &Node {
    required(table, Kind::Sample)
}
pub(crate) fn table_has_snapshot(table: &Node) -> bool {
    child(table, Kind::Snapshot).is_some()
}
pub(crate) fn table_snapshot(table: &Node) -> &Node {
    &required(table, Kind::Snapshot).children[0]
}
pub fn is_table_sample(sample: &Node) -> bool {
    sample.kind == Kind::Sample && sample.value == 1
}

pub fn sampling_clause(sample: &Node) -> SamplingClause<'_> {
    let method = match sample.children[0].value {
        1 => SampleMethod::Row,
        2 => SampleMethod::Block,
        3 => SampleMethod::Hybrid,
        _ => unreachable!(),
    };
    let scope = match sample.children[3].kind {
        Kind::All => SampleScope::All,
        Kind::SampleBase => SampleScope::Base,
        Kind::SampleIncremental => SampleScope::Incremental,
        _ => unreachable!(),
    };
    let seed = &sample.children[2];
    SamplingClause {
        method,
        scope,
        percent: &sample.children[1],
        seed: (seed.kind != Kind::Missing).then_some(seed),
    }
}
pub fn index_hint_kind(hint: &Node) -> IndexHintKind {
    match hint.children[0].kind {
        Kind::Use => IndexHintKind::Use,
        Kind::Force => IndexHintKind::Force,
        Kind::Ignore => IndexHintKind::Ignore,
        _ => unreachable!(),
    }
}
pub fn index_hint_names(hint: &Node) -> &[Node] {
    list(hint, Kind::Names)
}
pub(crate) fn joined_table(kind: Kind, left: Node, right: Node, mut condition: Node) -> Result<Node, &'static str> {
    let mut children = vec![Node::new(kind, vec![]), left, right];
    if condition.kind == Kind::ColumnList && condition.children.last().is_some_and(|n| n.kind == Kind::TableAlias) {
        children.extend(condition.children.pop());
    }
    if condition.kind != Kind::Missing {
        children.push(condition);
    }
    Node::new(Kind::JoinedTable, children).expression(0, 0)
}

pub(crate) fn associate_join(kind: Kind, left: Node, mut right: Node, condition: Node) -> Result<Node, &'static str> {
    if matches!(kind, Kind::InnerJoin | Kind::StraightJoin)
        && condition.kind == Kind::Missing
        && right.kind == Kind::JoinedTable
        && !table_parenthesized(&right)
    {
        let right_left = std::mem::replace(&mut right.children[1], Node::missing());
        right.children[1] = associate_join(kind, left, right_left, condition)?;
        Node::new(Kind::JoinedTable, right.into_children()).expression(0, 0)
    } else {
        joined_table(kind, left, right, condition)
    }
}

pub(crate) fn join_kind(join: &Node) -> JoinKind {
    match join.children[0].kind {
        Kind::InnerJoin => JoinKind::Inner,
        Kind::AntiJoin => JoinKind::Anti,
        Kind::StraightJoin => JoinKind::Straight,
        Kind::LeftJoin => JoinKind::Left,
        Kind::RightJoin => JoinKind::Right,
        Kind::FullJoin => JoinKind::Full,
        _ => unreachable!(),
    }
}
pub(crate) fn join_left(join: &Node) -> &Node {
    &join.children[1]
}
pub(crate) fn join_right(join: &Node) -> &Node {
    &join.children[2]
}
pub(crate) fn join_condition(join: &Node) -> JoinCondition {
    if child(join, Kind::JoinOn).is_some() {
        JoinCondition::On
    } else if child(join, Kind::ColumnList).is_some() {
        JoinCondition::Using
    } else if child(join, Kind::NaturalJoin).is_some() {
        JoinCondition::Natural
    } else {
        JoinCondition::None
    }
}
pub(crate) fn join_predicate(join: &Node) -> &Node {
    &required(join, Kind::JoinOn).children[0]
}
pub(crate) fn join_columns(join: &Node) -> &[Node] {
    list(join, Kind::ColumnList)
}
pub(crate) fn values_rows(values: &Node) -> &[Node] {
    list(values, Kind::ValuesRows)
}
pub(crate) fn unnest_arguments(table: &Node) -> &[Node] {
    list(table, Kind::ExprList)
}
pub(crate) fn collection_table_expression(table: &Node) -> &Node {
    &table.children[0]
}

fn query_block(hint: &Node) -> Option<&Node> {
    if matches!(
        hint.kind,
        Kind::QbName
            | Kind::Leading
            | Kind::Ordered
            | Kind::PqDistribute
            | Kind::PqDistributeWindow
            | Kind::JoinFilter
            | Kind::NoJoinFilter
            | Kind::PartJoinFilter
            | Kind::NoPartJoinFilter
            | Kind::PqMap
            | Kind::PqSet
            | Kind::PqSubquery
            | Kind::PqGroupBy
            | Kind::PqDistinct
            | Kind::TableParallel
            | Kind::TableDynamicSampling
            | Kind::FullScan
            | Kind::UseDas
            | Kind::NoUseDas
            | Kind::IndexScan
            | Kind::NoIndex
            | Kind::IndexAsc
            | Kind::IndexDesc
            | Kind::UnionMerge
            | Kind::UseNl
            | Kind::NoUseNl
            | Kind::UseNlMaterialization
            | Kind::NoUseNlMaterialization
            | Kind::UseHash
            | Kind::NoUseHash
            | Kind::UseMerge
            | Kind::NoUseMerge
            | Kind::UseConcat
            | Kind::NoExpand
            | Kind::MergeView
            | Kind::NoMergeView
            | Kind::SemiToInner
            | Kind::EliminateJoin
            | Kind::NoEliminateJoin
            | Kind::LeftToAnti
            | Kind::NoLeftToAnti
            | Kind::PlaceGroupBy
            | Kind::NoPlaceGroupBy
            | Kind::WindowMagic
            | Kind::NoWindowMagic
            | Kind::Materialize
            | Kind::CoalesceSubqueries
            | Kind::CountToExists
            | Kind::NoCountToExists
    ) || hint.children.len() == 1
    {
        hint.children
            .first()
            .filter(|node| node.kind == Kind::Ident)
    } else {
        None
    }
}
pub fn hint_query_block(hint: &Node) -> &Node {
    query_block(hint).unwrap()
}

pub struct AccessPathHint<'sql> {
    pub kind: Kind,
    pub query_block: Option<&'sql [u8]>,
    pub table_query_block: Option<&'sql [u8]>,
    pub schema: Option<&'sql [u8]>,
    pub table: &'sql [u8],
    pub index: Option<(&'sql [u8], i64)>,
}

pub fn access_path_hint(hint: &Node) -> Option<AccessPathHint<'_>> {
    let index = match hint.kind {
        Kind::FullScan | Kind::UseDas | Kind::NoUseDas => None,
        Kind::IndexScan | Kind::NoIndex | Kind::IndexAsc | Kind::IndexDesc => Some((
            hint_index_name(hint).as_text(),
            if hint_has_index_prefix(hint) { hint_index_prefix(hint).value as i64 } else { -1 },
        )),
        _ => return None,
    };
    let table = &hint_tables(hint)[0];
    let relation = hint_table_relation(table);
    Some(AccessPathHint {
        kind: hint.kind,
        query_block: query_block(hint).map(Node::as_text),
        table_query_block: hint_table_has_query_block(table).then(|| hint_table_query_block(table).as_text()),
        schema: relation_has_schema(relation).then(|| relation_schema(relation).as_text()),
        table: relation_name(relation).as_text(),
        index,
    })
}

pub(crate) fn hint_tables(hint: &Node) -> &[Node] {
    if matches!(hint.kind, Kind::HintTables | Kind::JoinHintTables) {
        return &hint.children;
    }
    if let Some(tables) = child(hint, Kind::JoinHintTables) {
        return &tables.children;
    }
    if let Some(table) = hint
        .children
        .iter()
        .find(|node| matches!(node.kind, Kind::HintRelation | Kind::HintTables))
    {
        return std::slice::from_ref(table);
    }
    &[]
}
pub(crate) fn hint_table_relation(table: &Node) -> &Node {
    &table.children[0]
}
pub(crate) fn hint_table_has_query_block(table: &Node) -> bool {
    table.children[1].kind != Kind::Missing
}
pub(crate) fn hint_table_query_block(table: &Node) -> &Node {
    &table.children[1]
}
impl Node {
    pub fn explicit_parallel_hint_degree(&self) -> Option<i64> {
        (self.kind == Kind::Parallel && hint_parallel_policy(self) == ParallelPolicy::Explicit)
            .then(|| hint_parallel_degree(self).value as i64)
    }
}

pub(crate) fn hint_parallel_policy(hint: &Node) -> ParallelPolicy {
    match hint.value {
        0 => ParallelPolicy::Explicit,
        1 => ParallelPolicy::Manual,
        2 => ParallelPolicy::Automatic,
        _ => unreachable!(),
    }
}
pub(crate) fn hint_parallel_degree(hint: &Node) -> &Node {
    hint.children.last().unwrap()
}
pub fn hint_timeout(hint: &Node) -> &Node {
    &hint.children[0]
}
pub(crate) fn hint_log_level(hint: &Node) -> &[u8] {
    hint.children[0].text.as_bytes()
}
pub(crate) fn hint_load_batch_size(hint: &Node) -> &Node {
    &hint.children[0]
}
pub(crate) fn hint_index_name(hint: &Node) -> &Node {
    &hint.children[2]
}
pub(crate) fn hint_has_index_prefix(hint: &Node) -> bool {
    hint.children[3].kind != Kind::Missing
}
pub(crate) fn hint_index_prefix(hint: &Node) -> &Node {
    &hint.children[3]
}
pub(crate) fn hint_parameter_name(hint: &Node) -> &Node {
    &hint.children[0]
}
pub(crate) fn hint_parameter_value(hint: &Node) -> &Node {
    &hint.children[1]
}
impl Node {
    pub fn index_vector_parameters(&self) -> impl Iterator<Item = crate::VectorIndexParameter<'_>> {
        self.children.iter().map(|parameter| {
            let value = vector_parameter_value(parameter);
            crate::VectorIndexParameter {
                name: vector_parameter_name(parameter),
                text: value.as_text(),
                integer: value.as_literal().map_or(0, |literal| literal.integer as i64),
                number: value.kind == Kind::Number,
            }
        })
    }
}

pub(crate) fn hybrid_search_table(table: &Node) -> &Node {
    &table.children[0]
}

pub(crate) fn hybrid_search_parameters(table: &Node) -> &Node {
    &table.children[1]
}
