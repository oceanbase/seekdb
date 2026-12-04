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

//! CXX representation adapters for the native owned syntax constructors.
use crate::bridge::ffi::{BinaryOperator, FeedbackSyntax, JoinKind};
use crate::node::{Kind, Node};
use crate::syntax_build::{self as core, BuildResult, GraphDirection, GraphPathMode, Identifier};
pub(crate) use core::{QueryBuilder, Substitutions as SyntaxSubstitutions, SyntaxList};

fn boxed(value: BuildResult<Node>) -> BuildResult<Box<Node>> {
    value.map(Box::new)
}
fn identifier_bytes(name: &[u8], quoted: bool) -> BuildResult<Identifier> {
    Identifier::new(
        std::str::from_utf8(name)
            .map_err(|_| "UTF-8 syntax identifier")?
            .into(),
        quoted,
    )
}
fn optional_name(node: &Node) -> BuildResult<Option<Identifier>> {
    if node.kind == Kind::Missing {
        Ok(None)
    } else {
        Identifier::from_node(node).map(Some)
    }
}

pub(crate) fn build_list() -> Box<SyntaxList> {
    Box::default()
}
pub(crate) fn build_list_push(list: &mut SyntaxList, node: &Node) {
    list.0.push(node.clone_syntax());
}
pub(crate) fn build_list_size(list: &SyntaxList) -> usize {
    list.0.len()
}
pub(crate) fn build_clone(node: &Node) -> Box<Node> {
    Box::new(node.clone_syntax())
}
pub(crate) fn build_children(node: &Node) -> &[Node] {
    core::children(node)
}
pub(crate) fn build_origin_key(node: &Node) -> usize {
    node.identity_key()
}
pub(crate) fn build_rebuild(node: &Node, children: &SyntaxList) -> BuildResult<Box<Node>> {
    boxed(core::rebuild(node, core::copied(children)))
}
pub(crate) fn build_substitutions() -> Box<SyntaxSubstitutions> {
    Box::default()
}
pub(crate) fn build_substitute(
    replacements: &mut SyntaxSubstitutions,
    source: &Node,
    replacement: &Node,
) {
    replacements.insert(source, replacement.clone_syntax());
}
pub(crate) fn build_rewrite(
    root: &Node,
    replacements: &SyntaxSubstitutions,
) -> BuildResult<Box<Node>> {
    boxed(core::rewrite(root, replacements))
}
pub(crate) fn build_identifier(name: &[u8], quoted: bool) -> BuildResult<Box<Node>> {
    Ok(Box::new(identifier_bytes(name, quoted)?.into_node()))
}
pub(crate) fn build_integer(value: i64) -> Box<Node> {
    Box::new(core::integer(value))
}
pub(crate) fn build_boolean(value: bool) -> Box<Node> {
    Box::new(core::boolean(value))
}
pub(crate) fn build_null() -> Box<Node> {
    Box::new(core::null())
}
pub(crate) fn build_bytes(value: &[u8]) -> Box<Node> {
    Box::new(core::bytes(value.to_vec()))
}
pub(crate) fn build_missing() -> Box<Node> {
    Box::new(core::missing())
}
pub(crate) fn build_column(qualifier: &Node, name: &Node) -> BuildResult<Box<Node>> {
    boxed(core::column(
        Identifier::from_node(qualifier)?,
        Identifier::from_node(name)?,
    ))
}
pub(crate) fn build_binary(
    op: BinaryOperator,
    left: &Node,
    right: &Node,
) -> BuildResult<Box<Node>> {
    boxed(core::binary(op, left.clone_syntax(), right.clone_syntax()))
}
pub(crate) fn build_call(name: &[u8], arguments: &SyntaxList) -> BuildResult<Box<Node>> {
    boxed(core::call(
        identifier_bytes(name, false)?,
        core::copied(arguments),
    ))
}
pub(crate) fn build_projection(expression: &Node, alias: &Node) -> BuildResult<Box<Node>> {
    Ok(Box::new(core::projection(
        expression.clone_syntax(),
        optional_name(alias)?,
    )))
}
pub(crate) fn build_relation(
    database: &Node,
    name: &Node,
    alias: &Node,
    index: &Node,
) -> BuildResult<Box<Node>> {
    boxed(core::relation(
        optional_name(database)?,
        Identifier::from_node(name)?,
        optional_name(alias)?,
        optional_name(index)?,
    ))
}
pub(crate) fn build_derived(query: &Node, alias: &Node) -> BuildResult<Box<Node>> {
    boxed(core::derived(
        query.clone_syntax(),
        Identifier::from_node(alias)?,
    ))
}
pub(crate) fn build_join(
    kind: JoinKind,
    left: &Node,
    right: &Node,
    condition: &Node,
) -> BuildResult<Box<Node>> {
    boxed(core::join(
        kind,
        left.clone_syntax(),
        right.clone_syntax(),
        condition.clone_syntax(),
    ))
}
pub(crate) fn build_rank(
    dense_rank: bool,
    partition: &SyntaxList,
    ordering: &SyntaxList,
) -> BuildResult<Box<Node>> {
    boxed(core::rank(
        dense_rank,
        core::copied(partition),
        core::copied(ordering),
    ))
}
pub(crate) fn build_cte(name: &Node, columns: &SyntaxList, query: &Node) -> BuildResult<Box<Node>> {
    let columns = columns
        .0
        .iter()
        .map(Identifier::from_node)
        .collect::<BuildResult<Vec<_>>>()?;
    boxed(core::cte(
        Identifier::from_node(name)?,
        columns,
        query.clone_syntax(),
    ))
}
pub(crate) fn build_union_all(queries: &SyntaxList) -> BuildResult<Box<Node>> {
    boxed(core::union_all(core::copied(queries)))
}
pub(crate) fn build_feedback(
    anchor: &Node,
    step: &Node,
    options: FeedbackSyntax,
) -> BuildResult<Box<Node>> {
    let direction = match options.direction {
        0 => GraphDirection::Out,
        1 => GraphDirection::In,
        2 => GraphDirection::Both,
        _ => return Err("invalid graph feedback direction"),
    };
    let path_mode = match options.path_mode {
        0 => GraphPathMode::Walk,
        1 => GraphPathMode::Trail,
        2 => GraphPathMode::Simple,
        3 => GraphPathMode::Acyclic,
        _ => return Err("invalid graph feedback path mode"),
    };
    boxed(core::feedback(
        anchor.clone_syntax(),
        step.clone_syntax(),
        core::FeedbackOptions {
            lower: options.lower,
            upper: options.upper,
            direction,
            path_mode,
        },
    ))
}
pub(crate) fn query_feedback(query: &Node) -> FeedbackSyntax {
    let options = core::feedback_options(query).expect("validated graph feedback query");
    FeedbackSyntax {
        lower: options.lower,
        upper: options.upper,
        direction: options.direction as u8,
        path_mode: options.path_mode as u8,
    }
}
pub(crate) fn build_project_list(nodes: &SyntaxList) -> BuildResult<Box<Node>> {
    boxed(core::project_list(core::copied(nodes)))
}
pub(crate) fn build_source_list(nodes: &SyntaxList) -> BuildResult<Box<Node>> {
    boxed(core::source_list(core::copied(nodes)))
}
pub(crate) fn build_expression_list(nodes: &SyntaxList) -> Box<Node> {
    Box::new(core::expression_list(core::copied(nodes)))
}
pub(crate) fn build_cte_list(nodes: &SyntaxList, recursive: bool) -> BuildResult<Box<Node>> {
    boxed(core::cte_list(core::copied(nodes), recursive))
}
pub(crate) fn build_query() -> Box<QueryBuilder> {
    Box::default()
}
pub(crate) fn build_query_projects(query: &mut QueryBuilder, nodes: &SyntaxList) {
    query.0.projections = core::copied(nodes);
}
pub(crate) fn build_query_sources(query: &mut QueryBuilder, nodes: &SyntaxList) {
    query.0.sources = core::copied(nodes);
}
pub(crate) fn build_query_filter(query: &mut QueryBuilder, filter: &Node) {
    query.0.filter = (filter.kind != Kind::Missing).then(|| filter.clone_syntax());
}
pub(crate) fn build_query_ctes(query: &mut QueryBuilder, nodes: &SyntaxList, recursive: bool) {
    query.0.ctes = core::copied(nodes);
    query.0.recursive = recursive;
}
pub(crate) fn build_query_set(query: &mut QueryBuilder, set: &Node) {
    query.0.set = (set.kind != Kind::Missing).then(|| set.clone_syntax());
}
pub(crate) fn build_query_serial(query: &mut QueryBuilder) {
    query.0.serial = true;
}
pub(crate) fn build_select(query: Box<QueryBuilder>) -> BuildResult<Box<Node>> {
    boxed(core::select(query.0))
}
