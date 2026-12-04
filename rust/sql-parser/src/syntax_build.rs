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

//! Owned construction of the parser's canonical syntax tree.
//!
//! The engine supplies bound names and relational policy. This module owns AST
//! layouts, metadata copying, depth limits and construction invariants. Source
//! trees must outlive parameter effects consulted through cloned syntax.

use crate::bridge::ffi::{BinaryOperator, JoinKind};
use crate::node::{Kind, Name, Node, Select, MAX_DEPTH};
use std::collections::HashMap;

pub type BuildResult<T> = Result<T, &'static str>;

#[derive(Clone)]
pub struct Identifier {
    text: String,
    quoted: bool,
}

impl Identifier {
    pub fn new(text: String, quoted: bool) -> BuildResult<Self> {
        if text.is_empty() || text.contains('\0') {
            return Err("nonempty syntax identifier without NUL");
        }
        Ok(Self { text, quoted })
    }

    fn into_name(self) -> Name {
        Name {
            text: self.text,
            quoted: self.quoted,
            start: 0,
            end: 0,
        }
    }

    pub fn into_node(self) -> Node {
        Node::name(self.into_name())
    }

    pub(crate) fn from_node(node: &Node) -> BuildResult<Self> {
        if node.kind != Kind::Ident {
            return Err("identifier syntax required");
        }
        let text =
            std::str::from_utf8(node.text.as_bytes()).map_err(|_| "UTF-8 syntax identifier")?;
        Self::new(text.into(), node.value != 0)
    }
}

#[derive(Default)]
pub struct QueryParts {
    pub projections: Vec<Node>,
    pub sources: Vec<Node>,
    pub filter: Option<Node>,
    pub ctes: Vec<Node>,
    pub recursive: bool,
    pub set: Option<Node>,
    pub serial: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphDirection {
    Out,
    In,
    Both,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphPathMode {
    Walk,
    Trail,
    Simple,
    Acyclic,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FeedbackOptions {
    pub lower: u16,
    pub upper: u16,
    pub direction: GraphDirection,
    pub path_mode: GraphPathMode,
}

fn require_kind(node: &Node, kind: Kind) -> BuildResult<()> {
    if node.kind == kind {
        Ok(())
    } else {
        Err("invalid constructed syntax role")
    }
}

fn source(node: &Node) -> bool {
    matches!(node.kind, Kind::Table | Kind::JoinedTable)
}

pub fn select(parts: QueryParts) -> BuildResult<Node> {
    if parts
        .projections
        .iter()
        .any(|node| node.kind != Kind::Projection)
        || parts.sources.iter().any(|node| !source(node))
        || parts.ctes.iter().any(|node| node.kind != Kind::CommonTable)
    {
        return Err("invalid query clause syntax");
    }
    if parts
        .set
        .as_ref()
        .is_some_and(|node| !matches!(node.kind, Kind::UnionAll | Kind::GraphFeedbackLoop))
    {
        return Err("constructed query set operation");
    }
    let mut query = Box::<Select>::default();
    query.projection = parts.projections;
    query.from = parts.sources;
    query.filter = parts.filter;
    query.set = parts.set;
    if !parts.ctes.is_empty() {
        query.with =
            Some(Node::new(Kind::WithClause, parts.ctes).value(u64::from(parts.recursive)));
    }
    if parts.serial {
        query.hints.push(Node::new(Kind::NoParallel, vec![]));
    }
    Node::select(query)
}

pub fn integer(value: i64) -> Node {
    let magnitude = value.unsigned_abs();
    let literal = Node::new(
        if magnitude <= i64::MAX as u64 {
            Kind::Int
        } else {
            Kind::Uint
        },
        vec![],
    )
    .text(magnitude.to_string())
    .value(magnitude);
    if value < 0 {
        // Use the same representation as parsed negative numeric expressions.
        Node::unary("-", literal, 0).expect("one-level constructed integer")
    } else {
        literal
    }
}

pub fn boolean(value: bool) -> Node {
    Node::new(Kind::Bool, vec![]).value(u64::from(value))
}
pub fn null() -> Node {
    Node::new(Kind::Null, vec![])
}
pub fn bytes(value: Vec<u8>) -> Node {
    Node::new(Kind::String, vec![]).bytes(value)
}
pub fn missing() -> Node {
    Node::missing()
}

pub fn column(qualifier: Identifier, name: Identifier) -> BuildResult<Node> {
    Node::column(vec![qualifier.into_name(), name.into_name()], false, 0, 0)
}

pub fn binary(op: BinaryOperator, left: Node, right: Node) -> BuildResult<Node> {
    let spelling = match op {
        BinaryOperator::Add => "+",
        BinaryOperator::Subtract => "-",
        BinaryOperator::Multiply => "*",
        BinaryOperator::Divide => "/",
        BinaryOperator::IntegerDivide => "div",
        BinaryOperator::Modulo => "%",
        BinaryOperator::BitOr => "|",
        BinaryOperator::BitAnd => "&",
        BinaryOperator::BitXor => "^",
        BinaryOperator::ShiftLeft => "<<",
        BinaryOperator::ShiftRight => ">>",
        BinaryOperator::Concat => "concat",
        BinaryOperator::Equal => "=",
        BinaryOperator::NullSafeEqual => "<=>",
        BinaryOperator::NotEqual => "!=",
        BinaryOperator::Less => "<",
        BinaryOperator::LessEqual => "<=",
        BinaryOperator::Greater => ">",
        BinaryOperator::GreaterEqual => ">=",
        BinaryOperator::LogicalAnd => "and",
        BinaryOperator::LogicalOr => "or",
        BinaryOperator::LogicalXor => "xor",
        BinaryOperator::Like => "like",
        BinaryOperator::NotLike => "not like",
        BinaryOperator::Regexp => "regexp",
        BinaryOperator::NotRegexp => "not regexp",
        _ => return Err("unknown constructed binary operator"),
    };
    Node::binary(spelling.into(), left, right).map(|node| node.at(0, 0))
}

pub fn call(name: Identifier, arguments: Vec<Node>) -> BuildResult<Node> {
    Node::call(vec![name.into_name()], None, arguments, None, false, 0, 0)
}

pub fn projection(expression: Node, alias: Option<Identifier>) -> Node {
    Node::projection(expression, alias.map(Identifier::into_node))
}

pub fn relation(
    database: Option<Identifier>,
    name: Identifier,
    alias: Option<Identifier>,
    index: Option<Identifier>,
) -> BuildResult<Node> {
    let mut names: Vec<Name> = database.into_iter().map(Identifier::into_name).collect();
    names.push(name.into_name());
    let mut table = Node::table(Node::relation(names)?, alias.map(Identifier::into_name))?;
    if let Some(index) = index {
        let hint = Node::new(
            Kind::TableIndexHint,
            vec![
                Node::new(Kind::Use, vec![]),
                Node::new(Kind::Names, vec![index.into_node()]),
            ],
        );
        table
            .children
            .push(Node::new(Kind::TableIndexHints, vec![hint]));
    }
    Ok(table)
}

pub fn derived(query: Node, alias: Identifier) -> BuildResult<Node> {
    require_kind(&query, Kind::Select)?;
    Node::table(query, Some(alias.into_name()))
}

pub fn join(kind: JoinKind, left: Node, right: Node, condition: Node) -> BuildResult<Node> {
    if !source(&left) || !source(&right) {
        return Err("constructed joins require table sources");
    }
    let kind = match kind {
        JoinKind::Inner => Kind::InnerJoin,
        JoinKind::Straight => Kind::StraightJoin,
        JoinKind::Left => Kind::LeftJoin,
        JoinKind::Right => Kind::RightJoin,
        JoinKind::Full => Kind::FullJoin,
        _ => return Err("unknown constructed join kind"),
    };
    crate::query::joined_table(kind, left, right, Node::new(Kind::JoinOn, vec![condition]))
}

pub fn rank(dense: bool, partition: Vec<Node>, ordering: Vec<Node>) -> BuildResult<Node> {
    let mut clauses = Vec::new();
    if !partition.is_empty() {
        clauses.push(Node::new(Kind::ExprList, partition));
    }
    if !ordering.is_empty() {
        clauses.push(Node::new(
            Kind::Order,
            ordering
                .into_iter()
                .map(|expression| {
                    Node::new(
                        Kind::SortKey,
                        vec![expression, Node::new(Kind::Asc, vec![])],
                    )
                })
                .collect(),
        ));
    }
    let window = Node::new(Kind::Window, vec![Node::new(Kind::WindowSpec, clauses)]);
    let function = Node::callable(
        if dense {
            Kind::DenseRank
        } else {
            Kind::RowNumber
        },
        vec![],
    );
    Node::new(Kind::WindowFunction, vec![function, window]).expression(0, 0)
}

pub fn cte(name: Identifier, columns: Vec<Identifier>, query: Node) -> BuildResult<Node> {
    require_kind(&query, Kind::Select)?;
    Ok(Node::new(
        Kind::CommonTable,
        vec![
            name.into_node(),
            Node::list(
                Kind::ColumnList,
                columns.into_iter().map(Identifier::into_node).collect(),
            ),
            query,
        ],
    ))
}

pub fn union_all(queries: Vec<Node>) -> BuildResult<Node> {
    if queries.len() < 2 || queries.iter().any(|node| node.kind != Kind::Select) {
        return Err("UNION ALL requires at least two queries");
    }
    Ok(Node::new(Kind::UnionAll, queries))
}

pub fn feedback(anchor: Node, step: Node, options: FeedbackOptions) -> BuildResult<Node> {
    require_kind(&anchor, Kind::Select)?;
    require_kind(&step, Kind::Select)?;
    if options.lower > options.upper {
        return Err("invalid graph feedback bounds");
    }
    let packed = u64::from(options.lower)
        | (u64::from(options.upper) << 16)
        | ((options.direction as u64) << 32)
        | ((options.path_mode as u64) << 40);
    Ok(Node::new(Kind::GraphFeedbackLoop, vec![anchor, step]).value(packed))
}

pub fn feedback_options(query: &Node) -> BuildResult<FeedbackOptions> {
    let node = if query.kind == Kind::GraphFeedbackLoop {
        query
    } else {
        require_kind(query, Kind::Select)?;
        query
            .children
            .iter()
            .find(|node| node.kind == Kind::GraphFeedbackLoop)
            .ok_or("query has no graph feedback operation")?
    };
    let direction = match (node.value >> 32) & 0xff {
        0 => GraphDirection::Out,
        1 => GraphDirection::In,
        2 => GraphDirection::Both,
        _ => return Err("invalid graph feedback direction"),
    };
    let path_mode = match (node.value >> 40) & 0xff {
        0 => GraphPathMode::Walk,
        1 => GraphPathMode::Trail,
        2 => GraphPathMode::Simple,
        3 => GraphPathMode::Acyclic,
        _ => return Err("invalid graph feedback path mode"),
    };
    Ok(FeedbackOptions {
        lower: node.value as u16,
        upper: (node.value >> 16) as u16,
        direction,
        path_mode,
    })
}

pub fn children(node: &Node) -> &[Node] {
    &node.children
}

/// Rebuild an existing envelope, retaining its source span and binding identity.
/// Replacement expressions are supplied through new owned children, never by
/// exposing the parser's mutable storage or child positions to an engine caller.
pub fn rebuild(node: &Node, children: Vec<Node>) -> BuildResult<Node> {
    if children.len() != node.children.len() {
        return Err("reconstructed syntax must preserve child roles");
    }
    let old_depth = node
        .children
        .iter()
        .map(|child| child.depth)
        .max()
        .unwrap_or(0);
    let new_depth = children.iter().map(|child| child.depth).max().unwrap_or(0)
        + node.depth.saturating_sub(old_depth);
    if new_depth >= MAX_DEPTH {
        return Err("constructed syntax depth below 1024 levels");
    }
    let mut rebuilt = node.copy_with_children(children);
    rebuilt.depth = new_depth;
    Ok(rebuilt)
}

#[derive(Default)]
pub struct Substitutions {
    by_identity: HashMap<usize, Node>,
}

impl Substitutions {
    /// Source addresses are equality tokens only. They are never dereferenced.
    /// Source syntax remains borrowed by the caller until rewrite returns.
    pub fn insert(&mut self, source: &Node, replacement: Node) {
        self.by_identity.insert(source.identity_key(), replacement);
    }
}

pub fn rewrite(root: &Node, replacements: &Substitutions) -> BuildResult<Node> {
    let mut pending = vec![(root, false)];
    let mut completed = Vec::new();
    while let Some((node, visited)) = pending.pop() {
        if let Some(replacement) = replacements.by_identity.get(&node.identity_key()) {
            completed.push(replacement.clone_syntax());
        } else if visited {
            let children = completed.split_off(completed.len() - node.children.len());
            completed.push(rebuild(node, children)?);
        } else {
            pending.push((node, true));
            pending.extend(node.children.iter().rev().map(|child| (child, false)));
        }
    }
    completed.pop().ok_or("syntax rewrite has no root")
}

// CXX adapter storage. Native consumers construct QueryParts and Vec<Node> directly.
#[derive(Default)]
pub struct SyntaxList(pub(crate) Vec<Node>);
#[derive(Default)]
pub struct QueryBuilder(pub(crate) QueryParts);

pub(crate) fn copied(list: &SyntaxList) -> Vec<Node> {
    list.0.iter().map(Node::clone_syntax).collect()
}

pub fn project_list(nodes: Vec<Node>) -> BuildResult<Node> {
    if nodes.iter().any(|node| node.kind != Kind::Projection) {
        return Err("projection list requires projections");
    }
    Ok(Node::new(Kind::ProjectList, nodes))
}
pub fn source_list(nodes: Vec<Node>) -> BuildResult<Node> {
    if nodes.iter().any(|node| !source(node)) {
        return Err("FROM list requires table sources");
    }
    Ok(Node::new(Kind::FromList, nodes))
}
pub fn expression_list(nodes: Vec<Node>) -> Node {
    Node::new(Kind::ExprList, nodes)
}
pub fn cte_list(nodes: Vec<Node>, recursive: bool) -> BuildResult<Node> {
    if nodes.iter().any(|node| node.kind != Kind::CommonTable) {
        return Err("WITH list requires CTE definitions");
    }
    Ok(Node::new(Kind::WithClause, nodes).value(u64::from(recursive)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{expression, query};

    fn name(text: &str) -> Identifier {
        Identifier::new(text.into(), false).unwrap()
    }

    #[test]
    fn constructed_queries_follow_parser_accessors() {
        let table = relation(
            Some(name("db")),
            name("edges"),
            Some(name("e")),
            Some(name("src_idx")),
        )
        .unwrap();
        assert_eq!(
            query::relation_name(query::table_source(&table)).as_text(),
            b"edges"
        );
        assert_eq!(
            query::index_hint_names(&query::table_index_hints(&table)[0])[0].as_text(),
            b"src_idx"
        );
        let filter = binary(
            BinaryOperator::Equal,
            column(name("e"), name("src")).unwrap(),
            integer(7),
        )
        .unwrap();
        let query = select(QueryParts {
            sources: vec![table],
            filter: Some(filter),
            serial: true,
            projections: vec![projection(bytes(vec![0, 255, 39]), Some(name("payload")))],
            ..QueryParts::default()
        })
        .unwrap();
        assert_eq!(query::query_sources(&query).len(), 1);
        assert!(query::query_has_filter(&query));
        assert!(query::query_hints(&query)[0].kind() == Kind::NoParallel);
        let value = query::projection_expression(&query::query_projection(&query)[0]);
        assert_eq!(expression::expression_literal(value).text, &[0, 255, 39]);
    }

    #[test]
    fn constructed_windows_and_feedback_preserve_roles() {
        let rank = rank(true, vec![integer(1)], vec![integer(2)]).unwrap();
        assert!(expression::window_function(&rank).kind() == Kind::DenseRank);
        let window = expression::window_definition(&rank);
        assert_eq!(expression::window_partition(window).len(), 1);
        assert_eq!(expression::window_order(window).len(), 1);
        let options = FeedbackOptions {
            lower: 0,
            upper: 16,
            direction: GraphDirection::Both,
            path_mode: GraphPathMode::Acyclic,
        };
        let set = feedback(
            select(QueryParts::default()).unwrap(),
            select(QueryParts::default()).unwrap(),
            options,
        )
        .unwrap();
        let query = select(QueryParts {
            set: Some(set),
            ..QueryParts::default()
        })
        .unwrap();
        assert!(query::query_set_operator(&query) == crate::SetOperator::GraphFeedbackLoop);
        assert_eq!(query::query_set_operands(&query).len(), 2);
        assert_eq!(feedback_options(&query).unwrap(), options);
    }

    #[test]
    fn substitutions_replace_only_the_selected_instance() {
        let root = binary(BinaryOperator::Add, integer(1), integer(1)).unwrap();
        let mut substitutions = Substitutions::default();
        substitutions.insert(&root.children[0], integer(9));
        let copied = root.clone_syntax();
        let result = rewrite(&copied, &substitutions).unwrap();
        assert_eq!(expression::integer_literal_value(&result.children[0]), 9);
        assert_eq!(expression::integer_literal_value(&result.children[1]), 1);
        assert_eq!(
            result.children[1].identity_key(),
            root.children[1].identity_key()
        );
        assert_eq!(result.identity_key(), root.identity_key());
    }
}
