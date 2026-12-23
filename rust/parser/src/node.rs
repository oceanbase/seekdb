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

mod merge;
pub(crate) use merge::{MergeAction, MergeBranch, MergeMatch};

use crate::ast;
pub(crate) use ast::NodeKind as Kind;

pub use sql_types::query::NameConflict;

pub(crate) fn valid_function_name(name: &str) -> bool {
    !["any", "some", "value", "unknown", "hybrid_search"]
        .iter().any(|invalid| name.eq_ignore_ascii_case(invalid))
}

#[derive(Clone)]
pub(crate) enum NodeText {
    Text(String),
    Bytes(Vec<u8>),
}

impl NodeText {
    pub(crate) fn as_bytes(&self) -> &[u8] {
        match self { Self::Text(text) => text.as_bytes(), Self::Bytes(bytes) => bytes }
    }

    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Text(text) => text,
            Self::Bytes(_) => panic!("byte-valued node used as syntax text"),
        }
    }

    pub(crate) fn len(&self) -> usize { self.as_bytes().len() }
    pub(crate) fn is_empty(&self) -> bool { self.as_bytes().is_empty() }
}

impl From<String> for NodeText {
    fn from(text: String) -> Self { Self::Text(text) }
}

impl From<&str> for NodeText {
    fn from(text: &str) -> Self { Self::Text(text.into()) }
}

/// Source of a whole row expanded into the conflict action's field order.
#[derive(Clone, Copy)]
pub enum ConflictImage {
    Excluded = 1,
    Target = 2,
}

pub struct Node {
    pub(crate) kind: Kind,
    pub(crate) children: Vec<Node>,
    pub(crate) text: NodeText,
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) value: u64,
    pub(crate) depth: usize,
    pub(crate) operator: Option<Operator>,
}

impl Drop for Node {
    fn drop(&mut self) {
        let mut pending = std::mem::take(&mut self.children);
        while let Some(mut node) = pending.pop() {
            pending.append(&mut node.children);
        }
    }
}

#[derive(Clone)]
pub(crate) enum Operator {
    Unary(ast::UnaryOperator),
    Binary(ast::BinaryOperator),
    Membership(usize),
}

pub(crate) const MAX_DEPTH: usize = 1024;

#[derive(Clone)]
pub(crate) struct Name {
    pub text: String,
    pub quoted: bool,
    pub start: usize,
    pub end: usize,
}

#[derive(Default)]
pub(crate) struct Select {
    pub with: Option<Node>,
    pub parenthesized: bool,
    pub values_list: bool,
    pub set: Option<Node>,
    pub options: Vec<Node>,
    pub projection: Vec<Node>,
    pub into: Option<Node>,
    pub into_end: Option<Node>,
    pub approximate: Option<Node>,
    pub vector_parameters: Option<Node>,
    pub from: Vec<Node>,
    pub filter: Option<Node>,
    pub group_by: Option<Node>,
    pub having: Option<Node>,
    pub order_by: Vec<Node>,
    pub limit: Option<Node>,
    pub lock: Option<Node>,
    pub hints: Vec<Node>,
    pub windows: Vec<Node>,
}

impl Select {
    /// The view name inside its body refers to a local recursive CTE,
    /// including on CREATE OR REPLACE of an existing view.
    pub fn recursive_view(
        self: Box<Self>,
        name: &Name,
        columns: &[Name],
    ) -> Result<Box<Self>, &'static str> {
        if columns.is_empty() {
            return Err("recursive view column list");
        }
        let cte = self.into_cte(name.clone(), columns.to_vec(), true)?;
        let mut outer = Box::<Self>::default();
        outer.with = Some(Node::new(Kind::WithClause, vec![cte]).value(1));
        outer.from.push(Node::table(Node::relation(vec![name.clone()])?, None)?);
        for col in columns {
            let reference = Node::column(vec![col.clone()], false, col.start, col.end)?;
            outer.projection.push(Node::projection(reference, None));
        }
        Ok(outer)
    }

    pub fn into_cte(
        mut self: Box<Self>,
        name: Name,
        columns: Vec<Name>,
        recursive: bool,
    ) -> Result<Node, &'static str> {
        // The final UNION arm is a recursive term, but a VALUES list
        // represents one row per child even inside WITH RECURSIVE.
        if recursive && !self.values_list {
            if let Some(set) = &mut self.set {
                if set.children.len() > 2 {
                    let right = set.children.pop().unwrap();
                    let mut left = Box::<Self>::default();
                    left.set = Some(Node::new(set.kind, std::mem::take(&mut set.children)));
                    let left = Node::select(left)?;
                    set.children = vec![left, right];
                }
            }
        }
        Ok(Node::new(
            Kind::CommonTable,
            vec![
                Node::name(name),
                Node::list(
                    Kind::ColumnList,
                    columns.into_iter().map(Node::name).collect(),
                ),
                Node::select(self)?,
            ],
        ))
    }

    pub fn combine(mut self: Box<Self>, kind: Kind, right: Box<Self>) -> Result<Box<Self>, &'static str> {
        // Only the leftmost SELECT may supply an INTO destination.
        let destination = self.into.take_if(|node| node.kind == Kind::PgIntoTable);
        let right = Node::select(right)?;
        let flatten = matches!(kind, Kind::Union | Kind::UnionAll)
            && !self.parenthesized
            && self.order_by.is_empty()
            && self.limit.is_none()
            && self.set.as_ref().is_some_and(|set| set.kind == kind);
        let children = if flatten {
            let mut children = self.set.take().unwrap().into_children();
            children.push(right);
            children
        } else {
            vec![Node::select(self)?, right]
        };
        let mut combined = Box::<Self>::default();
        combined.into = destination;
        combined.set = Some(Node::new(kind, children));
        Ok(combined)
    }

    pub fn finish(
        mut self: Box<Self>,
        order: Vec<Node>,
        limit: Option<Node>,
        lock: Option<Node>,
        into: Option<Node>,
        approximate: Option<Node>,
        vector_parameters: Option<Node>,
    ) -> Result<Box<Self>, &'static str> {
        if self.parenthesized && (!order.is_empty() || limit.is_some()) {
            let table = Node::table(Node::select(self)?, None)?;
            self = Box::<Self>::default();
            self.parenthesized = true;
            self.projection = vec![Node::new(
                Kind::Projection,
                vec![Node::new(Kind::Star, vec![])],
            )];
            self.from = vec![table];
        }
        if !order.is_empty() {
            self.order_by = order;
        }
        self.limit = limit.or(self.limit);
        self.lock = lock.or(self.lock);
        self.into_end = into.or(self.into_end);
        self.approximate = approximate.or(self.approximate);
        self.vector_parameters = vector_parameters.or(self.vector_parameters);
        Ok(self)
    }
}

impl Node {
    /// Owns a syntax fragment when a bound statement outlives its parsed definition.
    pub fn copy_subtree(&self) -> Self {
        fn shallow(node: &Node) -> Node {
            Node {
                kind: node.kind,
                children: Vec::with_capacity(node.children.len()),
                text: node.text.clone(),
                start: node.start,
                end: node.end,
                value: node.value,
                depth: node.depth,
                operator: node.operator.clone(),
            }
        }

        let mut pending = vec![(shallow(self), self.children.iter())];
        loop {
            let next = pending.last_mut().expect("syntax fragment").1.next();
            if let Some(child) = next {
                pending.push((shallow(child), child.children.iter()));
            } else {
                let (node, _) = pending.pop().expect("syntax fragment");
                if let Some((parent, _)) = pending.last_mut() {
                    parent.children.push(node);
                } else {
                    return node;
                }
            }
        }
    }

    /// Identify a statement shape within this build. Ignore source offsets
    /// and constant values, retaining literal types and parameter numbers.
    pub fn query_id(&self) -> i64 {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut hash = DefaultHasher::new();
        let mut stack = vec![self];
        while let Some(node) = stack.pop() {
            node.kind.hash(&mut hash);
            node.children.len().hash(&mut hash);
            // Membership and comparison operators carry error offsets.
            match &node.operator {
                Some(Operator::Binary(op)) => op.hash(&mut hash),
                Some(Operator::Unary(op)) => op.hash(&mut hash),
                Some(Operator::Membership(_)) | None => {}
            }
            if !crate::expression::is_literal(node) || node.kind == Kind::Parameter {
                match node.kind {
                    Kind::Binary | Kind::Any | Kind::All => {}
                    Kind::ArrayComparison => (node.value & 1).hash(&mut hash),
                    _ => node.value.hash(&mut hash),
                }
                node.as_text().hash(&mut hash);
            }
            stack.extend(node.children.iter().rev());
        }
        match hash.finish() as i64 { 0 => 1, id => id }
    }

    pub fn kind(&self) -> Kind { self.kind }
    pub fn as_text(&self) -> &[u8] { self.text.as_bytes() }
    pub fn span(&self) -> ast::Span { ast::Span { start: self.start, end: self.end } }

    pub fn unparenthesized(&self) -> &Self {
        let mut node = self;
        while node.kind == Kind::Parenthesized {
            node = crate::expression::parenthesized_expression(node);
        }
        node
    }

    pub fn literal(&self) -> Option<ast::ExpressionLiteral<'_>> {
        let node = self.unparenthesized();
        crate::expression::is_literal(node).then(|| crate::expression::expression_literal(node))
    }

    pub(crate) fn parameter_candidate(column: Self, parameter: Self, mode: NameConflict<'_>) -> Self {
        let mut candidate = Self::new(Kind::ParameterCandidate, vec![column, parameter]);
        candidate.start = candidate.children[0].start;
        candidate.end = candidate.children[0].end;
        candidate.value = match mode {
            NameConflict::PreferParameter => 0,
            NameConflict::PreferColumn => 1,
            NameConflict::Error(detail) => {
                candidate.text = detail.into();
                2
            }
        };
        candidate
    }

    pub fn external_parameter(&self) -> Option<(usize, &[Self], NameConflict<'_>)> {
        let node = self.unparenthesized();
        if node.kind != Kind::ParameterCandidate { return None; }
        let [column, parameter] = node.children.as_slice() else { return None };
        let mode = match node.value {
            0 => NameConflict::PreferParameter,
            1 => NameConflict::PreferColumn,
            _ => NameConflict::Error(node.text.as_str()),
        };
        Some((parameter.value as usize, column.column_path()?, mode))
    }

    pub fn column_path(&self) -> Option<&[Self]> {
        let node = self.unparenthesized();
        (node.kind == Kind::Column && !node.is_wildcard()).then(|| crate::query::name_parts(node))
    }

    pub fn find_row_reference(&self, relation: &[u8], matches: impl Fn(&[u8]) -> bool) -> Option<(&Self, Option<&Self>)> {
        let mut pending = vec![self];
        while let Some(node) = pending.pop() {
            if let Some(path) = node.column_path().or_else(|| node.wildcard_path()) {
                match path {
                    [row, field] if row.as_text() == relation && matches(field.as_text()) => return Some((row, Some(field))),
                    [row] if row.as_text() == relation => return Some((row, None)),
                    _ => (),
                }
            }
            pending.extend(node.children.iter().rev());
        }
        None
    }

    /// OLD and NEW are rule pseudo-relations. Local FROM names in a
    /// query block shadow them, including in correlated child queries.
    pub fn references_rule_image(&self, image: &[u8]) -> bool {
        if self.kind == Kind::Select && crate::query::query_sources(self).iter().any(|table| {
            table.as_named_table().is_some_and(|source| source.alias.unwrap_or(source.name).as_text() == image)
                || table.as_derived_table().and_then(|source| source.alias).is_some_and(|a| a.as_text() == image)
        }) {
            return false;
        }
        if let Some(path) = self.column_path().or_else(|| self.wildcard_path()) {
            return path.first().is_some_and(|name| name.as_text() == image);
        }
        self.children.iter().any(|n| n.references_rule_image(image))
    }

    pub fn references_unqualified_column(&self, matches: &impl Fn(&[u8]) -> bool) -> bool {
        self.find_column_reference(|path| matches!(path, [name] if matches(name.as_text()))).is_some()
    }

    /// Find the first reference in source order, retaining its byte position
    /// for diagnostics.
    pub fn find_column_reference(&self, matches: impl Fn(&[Self]) -> bool) -> Option<&Self> {
        let mut pending = vec![self];
        while let Some(node) = pending.pop() {
            if node.kind == Kind::Column {
                if node.column_path().is_some_and(&matches) {
                    return Some(node);
                }
            } else {
                pending.extend(node.children.iter().rev());
            }
        }
        None
    }

    pub fn user_variable_reference(&self) -> Option<&[u8]> {
        let node = self.unparenthesized();
        (node.kind == Kind::GetUserVariable)
            .then(|| crate::expression::variable_name(node).as_bytes())
    }

    pub fn boolean_test(&self) -> Option<(&Self, bool, bool)> {
        let node = self.unparenthesized();
        if node.kind != Kind::Is { return None; }
        let test = crate::expression::is_test(node);
        (test.kind == Kind::Bool).then(|| (
            crate::expression::predicate_subject(node),
            test.value != 0,
            crate::expression::predicate_negated(node),
        ))
    }

    pub fn null_test(&self) -> Option<(&Self, bool)> {
        let node = self.unparenthesized();
        match node.kind {
            Kind::Is if crate::expression::is_test(node).kind == Kind::Null => Some((
                crate::expression::predicate_subject(node),
                crate::expression::predicate_negated(node),
            )),
            Kind::IsNull if crate::expression::aggregate_quantifier(node) == ast::AggregateQuantifier::Default => {
                let [subject] = crate::expression::call_arguments(node) else { return None; };
                Some((subject, false))
            }
            _ => None,
        }
    }

    pub fn arithmetic_operator_offset(&self) -> Option<usize> {
        let node = self.unparenthesized();
        (node.kind == Kind::Binary && node.value != 0).then_some(node.value as usize)
    }

    pub fn binary_expression(&self) -> Option<(ast::BinaryOperator, &Self, &Self)> {
        let node = self.unparenthesized();
        (node.kind == Kind::Binary).then(|| {
            (
                node.binary_operator(),
                crate::expression::binary_left(node),
                crate::expression::binary_right(node),
            )
        })
    }

    pub fn numeric_signs(&self) -> Option<crate::UnaryResolution<'_>> {
        let node = self.unparenthesized();
        let unary = node.as_unary()?;
        matches!(unary.operator(), ast::UnaryOperator::Plus | ast::UnaryOperator::Minus)
            .then(|| crate::numeric::resolve_unary(node))
    }

    pub fn logical_negation(&self) -> Option<&Self> {
        self.negated_operand(ast::UnaryOperator::LogicalNot)
    }

    pub fn bitwise_negation(&self) -> Option<&Self> {
        self.negated_operand(ast::UnaryOperator::BitwiseNot)
    }

    fn negated_operand(&self, operator: ast::UnaryOperator) -> Option<&Self> {
        let node = self.unparenthesized();
        (node.kind == Kind::Unary && node.unary_operator() == operator)
            .then(|| crate::expression::unary_operand(node))
    }

    pub fn between_expression(&self) -> Option<(&Self, &Self, &Self, bool)> {
        let node = self.unparenthesized();
        (node.kind == Kind::Between).then(|| (
            crate::expression::predicate_subject(node),
            crate::expression::between_lower(node),
            crate::expression::between_upper(node),
            crate::expression::predicate_negated(node),
        ))
    }

    pub fn membership_offset(&self) -> Option<usize> {
        match self.unparenthesized().operator {
            Some(Operator::Membership(pos)) => Some(pos),
            _ => None,
        }
    }

    pub fn membership_list(&self) -> Option<(&Self, &[Self], bool)> {
        let node = self.unparenthesized();
        (node.kind == Kind::In && crate::expression::membership_source(node) == ast::MembershipSource::Expressions)
            .then(|| (
                crate::expression::predicate_subject(node),
                crate::expression::membership_expressions(node),
                crate::expression::predicate_negated(node),
            ))
    }

    pub fn contains_query_lock(&self) -> bool {
        let mut pending = vec![self];
        while let Some(node) = pending.pop() {
            if node.kind == Kind::QueryLock { return true; }
            pending.extend(&node.children);
        }
        false
    }

    pub fn subquery_offset(&self) -> Option<usize> {
        let mut pending = vec![self];
        while let Some(node) = pending.pop() {
            if let Some(Operator::Membership(pos)) = node.operator {
                if node.membership_subquery().is_some() { return Some(pos); }
            }
            if let Some((_, _, offset)) = node.quantified_subquery() { return Some(offset); }
            if matches!(node.kind, Kind::Exists | Kind::Select) { return Some(node.start); }
            pending.extend(node.children.iter().rev());
        }
        None
    }

    /// Bind the candidate row in the outer namespace, leaving correlated
    /// names and shadowing to normal SELECT resolution.
    pub fn policy_query(&self, target: crate::TableNameSyntax<'_>) -> Option<Self> {
        let mut read = Box::<Select>::default();
        let mut relation = Self::new(Kind::Relation, vec![
            target.schema.map_or_else(Self::missing, Self::copy_subtree),
            target.table.copy_subtree(),
        ]);
        relation.text = target.table.text.clone();
        read.from.push(Self::table(relation, None).ok()?);
        read.projection.push(Self::projection(Self::number("1", 0, 0).ok()?, None));
        read.filter = Some(self.copy_subtree());
        Self::select(read).ok()
    }

    pub fn contains_subquery(&self) -> bool {
        let mut pending = vec![self];
        while let Some(node) = pending.pop() {
            if node.kind == Kind::Select { return true; }
            pending.extend(&node.children);
        }
        false
    }

    pub fn scalar_query(&self) -> Option<&Self> {
        let node = self.unparenthesized();
        (node.kind == Kind::Select).then_some(node)
    }

    pub fn exists_query(&self) -> Option<&Self> {
        let node = self.unparenthesized();
        (node.kind == Kind::Exists).then(|| crate::expression::exists_query(node))
    }

    pub fn membership_subquery(&self) -> Option<(&Self, &Self, bool)> {
        let node = self.unparenthesized();
        (node.kind == Kind::In
            && crate::expression::membership_source(node) == ast::MembershipSource::Query)
            .then(|| (crate::expression::predicate_subject(node),
                crate::expression::membership_query(node),
                crate::expression::predicate_negated(node)))
    }

    pub fn quantified_subquery(&self) -> Option<(&Self, bool, usize)> {
        let node = self.unparenthesized();
        matches!(node.kind, Kind::Any | Kind::All)
            .then(|| (crate::expression::quantified_query(node), node.kind == Kind::Any, node.value as usize))
    }

    pub fn conflict_image(&self) -> Option<ConflictImage> {
        let node = self.unparenthesized();
        if node.kind != Kind::ExprList {return None;}
        match node.value {
            1 => Some(ConflictImage::Excluded),
            2 => Some(ConflictImage::Target),
            _ => None,
        }
    }

    pub fn row_expression(&self) -> Option<&[Self]> {
        let node = self.unparenthesized();
        matches!(node.kind, Kind::ExprList | Kind::ValueVector).then(|| crate::query::row_elements(node))
    }

    pub fn row_wildcard(&self) -> Option<&[Self]> {
        self.unparenthesized().wildcard_path()
    }

    /// Resolve one attribute of a qualified star, retaining its source span.
    pub fn wildcard_field(&self, name: &str) -> Option<Self> {
        let mut path = self.wildcard_path()?.iter().map(Self::copy_subtree).collect::<Vec<_>>();
        path.push(Self::name(Name { text: name.into(), quoted: true, start: self.start, end: self.end }));
        Some(Self::new(Kind::Column, path).at(self.start, self.end))
    }

    pub fn wildcard_path(&self) -> Option<&[Self]> {
        let node = self.unparenthesized();
        match node.kind {
            Kind::Star => Some(&[]),
            Kind::Column if node.is_wildcard() => Some(crate::query::name_parts(node)),
            _ => None,
        }
    }

    fn reads_user_variable(&self) -> bool {
        let mut pending = vec![self];
        while let Some(node) = pending.pop() {
            if node.kind == Kind::GetUserVariable {
                return true;
            }
            pending.extend(&node.children);
        }
        false
    }

    pub(crate) fn into_children(mut self) -> Vec<Self> {
        std::mem::take(&mut self.children)
    }

    pub(crate) fn with_kind(mut self, kind: Kind) -> Self {
        self.kind = kind;
        self
    }

    pub(crate) fn pl_expression(self) -> Result<Self, &'static str> {
        if !self.reads_user_variable() {
            return Ok(self);
        }
        let (start, end) = (self.start, self.end);
        let alias = Self::new(Kind::Ident, vec![]).text("SUBQUERY".into());
        let projection = Self::new(
            Kind::Projection,
            vec![Self::new(Kind::Alias, vec![self, alias])],
        );
        let mut query = Box::<Select>::default();
        query.projection = vec![projection];
        let mut query = Self::select(query)?;
        query.kind = Kind::PlSubquery;
        Ok(query.at(start, end))
    }

    fn setting_identifier(&self) -> Option<&str> {
        let mut value = self;
        while value.kind == Kind::Parenthesized {
            value = crate::expression::parenthesized_expression(value);
        }
        if value.kind == Kind::Column && !value.is_wildcard() {
            if let [name] = crate::query::name_parts(value) {
                return Some(name.text.as_str());
            }
        }
        None
    }

    pub(crate) fn setting_value(variable: &Self, mut value: Self) -> Self {
        if variable.kind != Kind::UserVariable {
            if let Some(name) = value.setting_identifier() {
                value = Self::new(Kind::String, vec![])
                    .text(name.into())
                    .at(value.start, value.end);
            }
        }
        value
    }

    pub(crate) fn routine_setting_value(variable: &Self, value: Self) -> Result<Self, &'static str> {
        let off = value.setting_identifier().is_some_and(|name| name.eq_ignore_ascii_case("off"));
        let mut value = if variable.kind == Kind::SystemVariable
            || (variable.kind != Kind::UserVariable && off)
        {
            Self::setting_value(variable, value)
        } else {
            value
        };
        if off && value.kind == Kind::String {
            value.text = "OFF".into();
        }
        value.pl_expression()
    }

    pub(crate) fn optional(node: Option<Self>) -> Self {
        node.unwrap_or_else(Self::missing)
    }

    pub(crate) fn list(kind: Kind, children: Vec<Self>) -> Self {
        if children.is_empty() {
            Self::missing()
        } else {
            Self::new(kind, children)
        }
    }

    pub(crate) fn where_clause(value: Option<Self>) -> Self {
        Self::optional(value.map(|value| Self::new(Kind::Where, vec![value])))
    }

    pub fn update_assignments(&self) -> impl Iterator<Item = (&Self, &Self)> {
        self.children.iter().filter(|l| l.kind == Kind::AssignList)
            .flat_map(|l| &l.children)
            .map(|item| (crate::query::assignment_target(item), crate::query::assignment_value(item)))
    }

    pub fn write_sources(&self) -> &[Self] {
        self.children.iter().find(|n| n.kind == Kind::WriteSources).map_or(&[], |n| n.children.as_slice())
    }

    pub fn joined_write_target(&self) -> Option<crate::query::NamedTable<'_>> {
        // A physical row's tableoid is supplied by the scan of the actual
        // leaf. Reuse the scan-and-route plan to preserve it through writes.
        let needs_scan = |n: &Self| n.kind == Kind::WriteSources
            || matches!(n.kind, Kind::AssignList | Kind::Where)
                && (n.contains_subquery() || n.find_column_reference(|path|
                    path.last().is_some_and(|column| column.as_text() == b"tableoid")).is_some());
        if !matches!(self.kind, Kind::Update | Kind::Delete) || !self.children.iter().any(needs_scan)
            || !self.children.iter().all(|n| matches!(n.kind,
                Kind::FromList | Kind::AssignList | Kind::WriteSources | Kind::JoinOn | Kind::Where | Kind::WithClause)) {
            return None;
        }
        let [target] = crate::query::query_sources(self) else { return None };
        target.as_named_table()
    }

    /// Project the old target key and all RHS expressions from the same join
    /// row. Internal parameters belong only to the single-row write plan.
    pub fn joined_write_plans(&self, keys: &[&str], nulls_not_distinct: bool, internal_locator: bool) -> Option<(Self, Self)> {
        let table = self.joined_write_target()?;
        let parameter = |i: usize| Self::new(Kind::Parameter, vec![])
            .text(format!("${}", i + 1)).value(i as u64);
        let mut read = Box::<Select>::default();
        read.with = self.children.iter().find(|n| n.kind == Kind::WithClause).map(Self::copy_subtree);
        let mut condition = None;
        for (slot, key) in keys.iter().enumerate() {
            let ident = Self::new(Kind::Ident, vec![]).text((*key).to_owned()).value(1);
            let column = Self::new(Kind::Column, vec![
                table.alias.unwrap_or(table.name).copy_subtree(), ident,
            ]);
            // An internal row locator is filled after binding the user query.
            // It is never a name the caller can reference or select.
            let key = if internal_locator { Self::number("1", 0, 0).ok()? } else { column.copy_subtree() };
            read.projection.push(Self::projection(key, None));
            let op = if nulls_not_distinct { "<=>" } else { "=" };
            let test = Self::binary(op.into(), column, parameter(slot)).ok()?;
            condition = Some(match condition {
                None => test,
                Some(left) => Self::binary("and".into(), left, test).ok()?,
            });
        }
        let assignments = self.project_assignments(&mut read, keys.len())?;
        let target = self.children.iter().find(|n| n.kind == Kind::FromList)?;
        let sources = self.children.iter().find(|n| n.kind == Kind::WriteSources);
        if let Some(on) = self.children.iter().find(|n| n.kind == Kind::JoinOn) {
            let join = crate::query::joined_table(Kind::AntiJoin, target.children.first()?.copy_subtree(),
                sources?.children.first()?.copy_subtree(), on.copy_subtree()).ok()?;
            read.from.push(join);
        } else {
            read.from.extend(target.children.iter().map(Self::copy_subtree));
            if let Some(sources) = sources {
                read.from.extend(sources.children.iter().map(Self::copy_subtree));
            }
        }
        if crate::query::query_has_filter(self) {
            read.filter = Some(crate::query::query_filter(self).copy_subtree());
        }
        // A triggered view carries OLD directly from the join. There is
        // no key lookup, and a DELETE may have no user projections.
        if read.projection.is_empty() {
            read.projection.push(Self::projection(Self::number("1", 0, 0).ok()?, None));
        }
        let mut write = vec![target.copy_subtree()];
        if self.kind == Kind::Update {
            write.push(Self::new(Kind::AssignList, assignments));
        }
        if let Some(condition) = condition {
            write.push(Self::new(Kind::Where, vec![condition]));
        }
        let mut select = Self::select(read).ok()?;
        if sources.is_some() && !self.children.iter().any(|n| n.kind == Kind::JoinOn) {
            // The target is visible to SET and WHERE, but cannot supply
            // lateral parameters while binding FROM or USING.
            select.children.iter_mut().find(|n| n.kind == Kind::FromList)?.value = 1;
        }
        Some((select, Self::new(self.kind, write)))
    }

    /// Read the submitted NEW image from the original view and FROM
    /// sources. The first key_width fields identify the destination rows,
    /// which can be different from the rows that supplied the image.
    pub fn new_image_plans(&self, fields: &[&[u8]], key_width: usize) -> Option<(Self, Self)> {
        if self.kind != Kind::Update
            || key_width == 0
            || key_width > fields.len()
            || self.children.iter().any(|n| {
                !matches!(
                    n.kind,
                    Kind::FromList
                        | Kind::AssignList
                        | Kind::WriteSources
                        | Kind::Where
                        | Kind::WithClause
                )
            })
        {
            return None;
        }
        let target = self.children.iter().find(|n| n.kind == Kind::FromList)?;
        let table = target.children.first()?.as_named_table()?;
        let alias = table.alias.unwrap_or(table.name);
        let mut read = Box::<Select>::default();
        read.with = self
            .children
            .iter()
            .find(|n| n.kind == Kind::WithClause)
            .map(Self::copy_subtree);
        read.from.extend(
            target
                .children
                .iter()
                .chain(self.write_sources())
                .map(Self::copy_subtree),
        );
        if crate::query::query_has_filter(self) {
            read.filter = Some(crate::query::query_filter(self).copy_subtree());
        }
        let mut names = fields.to_vec();
        let mut values = Vec::new();
        for (column, value) in self.update_assignments() {
            let [name] = column.column_path()? else {
                return None;
            };
            if value.kind == Kind::Default || values.iter().any(|&(k, _)| k == name.as_text()) {
                return None;
            }
            if !names.contains(&name.as_text()) {
                names.push(name.as_text())
            }
            values.push((name.as_text(), value));
        }
        let mut assignments = Vec::new();
        let mut condition = None;
        for (slot, name) in names.into_iter().enumerate() {
            let ident = Self::new(Kind::Ident, vec![])
                .text(std::str::from_utf8(name).ok()?.to_owned())
                .value(1);
            let source = || {
                Self::new(
                    Kind::Column,
                    vec![alias.copy_subtree(), ident.copy_subtree()],
                )
            };
            let value = values
                .iter()
                .find(|(k, _)| *k == name)
                .map_or_else(source, |(_, v)| v.copy_subtree());
            read.projection.push(Self::projection(value, None));
            let parameter = || {
                Self::new(Kind::Parameter, vec![])
                    .text(format!("${}", slot + 1))
                    .value(slot as u64)
            };
            if slot < key_width {
                let test = Self::binary("=".into(), source(), parameter()).ok()?;
                condition = Some(match condition {
                    Some(prev) => Self::binary("and".into(), prev, test).ok()?,
                    None => test,
                });
            }
            let column = Self::new(Kind::Column, vec![ident]);
            assignments.push(Self::new(Kind::Assignment, vec![column, parameter()]));
        }
        let write = Self::new(
            Kind::Update,
            vec![
                target.copy_subtree(),
                Self::new(Kind::AssignList, assignments),
                Self::new(Kind::Where, vec![condition?]),
            ],
        );
        Some((Self::select(read).ok()?, write))
    }

    fn project_assignments(&self, read: &mut Select, mut slot: usize) -> Option<Vec<Self>> {
        let mut assignments = Vec::new();
        let parameter = |i: usize| Self::new(Kind::Parameter, vec![])
            .text(format!("${}", i + 1)).value(i as u64);
        for (column, value) in self.update_assignments() {
            if let Some(columns) = column.row_expression() {
                if value.kind == Kind::Select {
                    // One scalar subquery delivers a nullable row. Project
                    // it once, then read fields from that single input slot.
                    let mut query = value.copy_subtree();
                    let list = query.children.iter_mut().find(|n| n.kind == Kind::ProjectList)?;
                    let fields = list.children.iter()
                        .map(|item| crate::query::projection_expression(item).copy_subtree()).collect();
                    list.children = vec![Self::projection(Self::new(Kind::ExprList, fields), None)];
                    read.projection.push(Self::projection(query, None));
                    for (i, target) in columns.iter().enumerate() {
                        let name = Self::new(Kind::Ident, vec![]).text(format!("f{}", i + 1));
                        let field = Self::new(Kind::FieldSelect, vec![parameter(slot), name]);
                        assignments.push(Self::new(Kind::Assignment, vec![target.copy_subtree(), field]));
                    }
                    slot += 1;
                } else {
                    for field in value.row_expression()? {
                        read.projection.push(Self::projection(field.copy_subtree(), None));
                    }
                    for target in columns {
                        assignments.push(Self::new(Kind::Assignment, vec![target.copy_subtree(), parameter(slot)]));
                        slot += 1;
                    }
                }
            } else if value.kind == Kind::Default {
                assignments.push(Self::new(Kind::Assignment, vec![column.copy_subtree(), value.copy_subtree()]));
            } else {
                read.projection.push(Self::projection(value.copy_subtree(), None));
                assignments.push(Self::new(Kind::Assignment, vec![column.copy_subtree(), parameter(slot)]));
                slot += 1;
            }
        }
        Some(assignments)
    }

    /// Supply the conflicting tuple as the only outer row. Its columns
    /// participate in normal SQL name resolution and can be shadowed by
    /// tables inside the assignment query.
    fn conflict_input(&self, offset: usize, names: &[&[u8]]) -> Option<Box<Select>> {
        let [source] = crate::query::query_sources(self) else { return None };
        let table = source.as_named_table()?;
        let alias = table.alias.unwrap_or(table.name).copy_subtree();
        let mut read = Box::<Select>::default();
        let mut row = Box::<Select>::default();
        for (i, name) in names.iter().enumerate() {
            let column = Self::new(Kind::Ident, vec![]).text(std::str::from_utf8(name).ok()?.to_owned()).value(1);
            let param = Self::new(Kind::Parameter, vec![])
                .text(format!("${}", offset + i + 1)).value((offset + i) as u64);
            row.projection.push(Self::projection(param, Some(column)));
        }
        read.from.push(Self::new(Kind::Table, vec![Self::select(row).ok()?,
            Self::new(Kind::TableAlias, vec![alias])]));
        Some(read)
    }

    pub fn conflict_guard_query(&self, offset: usize, names: &[&[u8]]) -> Option<Self> {
        let mut read = self.conflict_input(offset, names)?;
        read.projection.push(Self::projection(Self::number("1", 0, 0).ok()?, None));
        read.filter = Some(crate::query::query_filter(self).copy_subtree());
        Self::select(read).ok()
    }

    pub fn conflict_projection(&self, offset: usize, names: &[&[u8]]) -> Option<(Self, Self)> {
        let mut read = self.conflict_input(offset, names)?;
        let assignments = self.project_assignments(&mut read, offset)?;
        let mut write = self.copy_subtree();
        write.children.iter_mut().find(|n| n.kind == Kind::AssignList)?.children = assignments;
        Some((Self::select(read).ok()?, write))
    }

    fn aliased_target(&self) -> Self {
        let mut table = self.children[0].copy_subtree();
        if let Some(alias) = self.children.get(1) {
            table.children.push(alias.copy_subtree());
        }
        table
    }

    /// Bind RETURNING as a projection over the write target. Its input is
    /// supplied by the writer, so evaluating it never re-reads the table.
    /// Extra names in a RETURNING projection are qualified-only aliases.
    pub fn returning_image(&self) -> Option<(&[u8], bool)> {
        (self.kind == Kind::Table && self.value & 2 != 0)
            .then(|| (crate::query::table_alias(self).as_text(), self.value & 4 != 0))
    }

    pub fn returning_aliases(&self) -> impl Iterator<Item = (bool, &[u8], usize)> {
        self.children.iter().filter(|n| n.kind == Kind::Returning)
            .flat_map(|items| items.children.iter().filter(|n| n.kind == Kind::ReturningAlias))
            .map(|n| (n.value == 1, n.children[0].as_text(), n.start))
    }

    /// Give a stored UPDATE a range table even without a RETURNING list.
    /// Its SET targets supply the initial projection for name resolution.
    pub fn update_scope(&self) -> Option<Self> {
        let update = self.as_update()?;
        let mut read = Box::<Select>::default();
        read.from = self.children.iter().find(|n| n.kind == Kind::FromList)?
            .children.iter().map(Self::copy_subtree).collect();
        read.projection = update.assignments().map(|(target, _)| Self::projection(target.copy_subtree(), None)).collect();
        Self::select(read).ok()
    }

    /// An independent INSERT replacement inherits the DELETE qualification.
    /// The old range contributes rows only when the qualification needs it.
    pub fn replace_delete_with_insert(&self, action: &Self) -> Option<Self> {
        if self.kind != Kind::Delete || action.kind != Kind::Insert || !self.write_sources().is_empty() {
            return None;
        }
        let mut insert = if let Some(predicate) = self.children.iter().find(|n| n.kind == Kind::Where) {
            if predicate.contains_subquery() { return None; }
            let mut insert = action.project_insert_row()?;
            let query = insert.children.iter_mut().find(|n| n.kind == Kind::InsertQuery)?.children.first_mut()?;
            if predicate.find_column_reference(|_| true).is_some() {
                let from = self.children.iter().find(|n| n.kind == Kind::FromList)?;
                query.children.push(from.copy_subtree());
            }
            query.children.push(predicate.copy_subtree());
            insert
        } else {
            action.copy_subtree()
        };
        insert.children.extend(self.children.iter().filter(|n| n.kind == Kind::Returning).map(Self::copy_subtree));
        Some(insert)
    }

    /// MERGE keeps RETURNING on its actions, other writes on the root.
    pub fn has_returning(&self) -> bool {
        self.merge_returns_rows() || self.children.iter().any(|node| node.kind == Kind::Returning)
    }

    pub fn returning_projection(&self) -> Option<(Self, Self)> {
        let items = self.children.iter().find(|n| n.kind == Kind::Returning)?;
        let target = self.children.iter().find(|n| matches!(n.kind, Kind::InsertTarget | Kind::FromList))?;
        let mut read = Box::<Select>::default();
        if self.simple_write_source() {
            read.with = self.children.iter().find(|n| n.kind == Kind::WithClause).map(Self::copy_subtree);
        }
        read.from = if target.kind == Kind::InsertTarget {
            vec![target.aliased_target()]
        } else {
            target.children.iter().map(Self::copy_subtree).collect()
        };
        if let Some(sources) = self.children.iter().find(|n| n.kind == Kind::WriteSources) {
            read.from.extend(sources.children.iter().map(Self::copy_subtree));
        }
        for (new, default) in [(false, "old"), (true, "new")] {
            let image = self.returning_aliases().find(|(kind, _, _)| *kind == new)
                .map(|(_, name, _)| std::str::from_utf8(name).ok()).unwrap_or(Some(default))?;
            let mut nodes = vec![items];
            let mut used = false;
            while let Some(node) = nodes.pop() {
                // A subquery can declare its own aliases named old or new.
                if node.kind == Kind::Select && crate::query::query_qualifier_names(node)
                    .iter().any(|name| name.as_text() == image.as_bytes()) {
                    continue;
                }
                if node.kind == Kind::Column && matches!(node.children.len(), 1 | 2)
                    && node.children[0].as_text() == image.as_bytes() {
                    used = true;
                    break;
                }
                nodes.extend(&node.children);
            }
            if !used || read.from.iter().filter_map(Self::as_named_table)
                .any(|t| t.alias.unwrap_or(t.name).as_text() == image.as_bytes()) {
                continue;
            }
            let mut alias = read.from.first()?.copy_subtree();
            alias.children.retain(|part| part.kind != Kind::TableAlias);
            let name = Self::new(Kind::Ident, vec![]).text(image.into()).value(1);
            alias.children.push(Self::new(Kind::TableAlias, vec![name]));
            alias.value |= if new { 6 } else { 2 };
            read.from.push(alias);
        }
        read.projection = items.children.iter().filter(|n| n.kind != Kind::ReturningAlias)
            .map(Self::copy_subtree).collect();
        let mut write = self.copy_subtree();
        write.children.retain(|n| n.kind != Kind::Returning);
        Some((write, Self::select(read).ok()?))
    }

    pub fn cursor_query(&self) -> Option<&Self> {
        self.children.first().filter(|_| self.kind == Kind::PgDeclareCursor)
    }

    pub(crate) const CURSOR_HOLD: u64 = 4;

    pub(crate) const CURSOR_BINARY: u64 = 8;

    pub fn cursor_binary(&self) -> bool {
        self.kind == Kind::PgDeclareCursor && self.value & Self::CURSOR_BINARY != 0
    }

    pub fn cursor_hold(&self) -> bool {
        self.kind == Kind::PgDeclareCursor && self.value & Self::CURSOR_HOLD != 0
    }

    pub fn cursor_scroll(&self) -> Option<bool> {
        let scroll = self.value & !(Self::CURSOR_HOLD | Self::CURSOR_BINARY);
        (self.kind == Kind::PgDeclareCursor && scroll != 0).then_some(scroll == 1)
    }

    pub fn move_only(&self) -> bool {
        matches!(self.kind, Kind::PgMoveCursor | Kind::PgMoveBackward)
    }

    pub fn fetch_backward(&self) -> bool {
        matches!(self.kind, Kind::PgFetchBackward | Kind::PgMoveBackward)
    }

    pub fn fetch_count(&self) -> Option<u64> {
        (self.move_only() || matches!(self.kind, Kind::PgFetchCursor | Kind::PgFetchBackward)).then_some(self.value)
    }

    pub fn current_of(&self) -> Option<&[u8]> {
        let filter = self.children.iter().find(|node| node.kind == Kind::Where)?.children.first()?;
        (filter.kind == Kind::PgCurrentOf).then(|| filter.as_text())
    }

    /// Carry a physical identity through a non-grouped cursor projection.
    pub fn with_cursor_column(&self, key: &str) -> Option<Self> {
        let query = self.as_query()?;
        if !query.options().is_empty() || query.grouping().is_some() || query.sources().len() != 1 {
            return None;
        }
        let mut read = self.copy_subtree();
        let targets = read.children.iter_mut().find(|n| n.kind == Kind::ProjectList)?;
        let name = Self::new(Kind::Ident, vec![]).text(key.to_owned()).value(1);
        targets.children.push(Self::projection(Self::new(Kind::Column, vec![name]), None));
        Some(read)
    }

    pub fn positioned_write(&self, key: &str, value: i64) -> Option<Self> {
        self.positioned_write_on(key, value, None)
    }

    /// Keep the mutation and its RETURNING metadata when the positioned row is gone.
    pub fn missing_current_row(&self) -> Option<Self> {
        self.current_of()?;
        let mut write = self.copy_subtree();
        let filter = write.children.iter_mut().find(|node| node.kind == Kind::Where)?;
        filter.children[0] = Self::new(Kind::Bool, vec![]).value(0);
        Some(write)
    }

    pub fn positioned_write_on(&self, key: &str, value: i64, source_oid: Option<u32>) -> Option<Self> {
        self.current_of()?;
        let mut write = self.copy_subtree();
        let filter = write.children.iter_mut().find(|node| node.kind == Kind::Where)?;
        let name = Self::new(Kind::Ident, vec![]).text(key.to_owned()).value(1);
        let column = Self::new(Kind::Column, vec![name]);
        let value = Self::number(&value.to_string(), 0, 0).ok()?;
        let mut predicate = Self::binary("=".into(), column, value).ok()?;
        if let Some(oid) = source_oid {
            let name = Self::new(Kind::Ident, vec![]).text("tableoid".to_owned()).value(1);
            let column = Self::new(Kind::Column, vec![name]);
            let value = Self::number(&oid.to_string(), 0, 0).ok()?;
            let source = Self::binary("=".into(), column, value).ok()?;
            predicate = Self::binary("and".into(), predicate, source).ok()?;
        }
        filter.children[0] = predicate;
        Some(write)
    }

    /// Separate target inference from the ordinary INSERT binding path.
    pub fn conflict_target(&self) -> Option<(crate::query::ConflictTarget<'_>, Self)> {
        use crate::query::ConflictTarget;
        let clause = self.children.iter().find(|n| n.kind == Kind::ConflictTarget)?;
        let mut insert = self.copy_subtree();
        insert.children.retain(|n| n.kind != Kind::ConflictTarget);
        let key = &clause.children[0];
        let target = if key.kind == Kind::Ident {
            ConflictTarget::Constraint(key.as_text())
        } else {
            ConflictTarget::Columns(&key.children)
        };
        Some((target, insert))
    }

    pub fn insert_target_alias(&self) -> Option<&[u8]> {
        let target = self.children.iter().find(|node| node.kind == Kind::InsertTarget)?;
        target.children.get(1)?.children.first().map(Node::as_text)
    }

    pub fn conflict_select(&self) -> bool {
        self.children.iter().any(|n| n.kind == Kind::ConflictTarget && n.value != 0)
    }

    pub fn conflict_clause(&self) -> Option<&Self> {
        self.children.iter().find(|node| node.kind == Kind::ConflictTarget)
    }

    pub fn inference_location(&self) -> Option<usize> {
        Some(self.conflict_clause()?.children.first()?.start)
    }

    pub fn conflict_filter(&self) -> Option<&Self> {
        self.conflict_clause()?.children.iter().find(|n| n.kind == Kind::Where)?.children.first()
    }

    pub fn conflict_lock(&self) -> Option<crate::query::ConflictSelect> {
        use crate::query::ConflictSelect::*;
        match self.conflict_clause()?.value {
            1 => Some(Unlocked),
            2 => Some(Update),
            3 => Some(NoKeyUpdate),
            4 => Some(Share),
            5 => Some(KeyShare),
            _ => None,
        }
    }

    pub fn conflict_update(&self) -> bool {
        self.children.iter().any(|n| n.kind == Kind::ConflictTarget && n.value == 0
            && n.children.iter().any(|c| c.kind == Kind::AssignList))
    }

    pub fn conflict_predicate(&self) -> Option<&Self> {
        let clause = self.children.iter().find(|n| n.kind == Kind::ConflictTarget)?;
        clause.children.iter().find(|n| n.kind == Kind::ConflictPredicate)?.children.first()
    }

    /// Bind EXCLUDED fields as typed parameters of a separate UPDATE plan.
    /// The target row keeps its regular UPDATE namespace.
    pub fn conflict_action(&self, columns: &[&[u8]], visible: impl Fn(usize) -> bool, keys: &[usize], expressions: &[&Self], nulls_not_distinct: bool, partial: bool) -> Option<Option<(Self, usize, Option<Self>)>> {
        let clause = self.children.iter().find(|n| n.kind == Kind::ConflictTarget)?;
        let Some(list) = clause.children.iter().find(|n| n.kind == Kind::AssignList) else {
            return Some(None);
        };
        let mut assignments = list.copy_subtree();
        let parameter = |slot: usize| Self::new(Kind::Parameter, vec![])
            .text(format!("${}", slot + 1)).value(slot as u64);
        // Bind EXCLUDED, then the incoming expression keys. Keep the
        // command parameters in a disjoint suffix in their original order.
        let internal = columns.len() + expressions.len();
        let mut external = 0;
        let mut guard = clause.children.iter().find(|n| n.kind == Kind::Where).map(Self::copy_subtree);
        let table = self.children.iter().find(|n| n.kind == Kind::InsertTarget)?.aliased_target();
        let target = if crate::query::table_has_alias(&table) {
            crate::query::table_alias(&table)
        } else {
            table.as_named_query_table()?.name
        };
        // Expand a qualified star in a multi-column assignment before
        // converting its fields to parameters. A bare row stays one value.
        let mut items = Vec::new();
        for item in assignments.into_children() {
            let [lhs, rhs] = item.children.as_slice() else { return None };
            if let (Some(names), Some(values)) = (lhs.row_expression(), rhs.row_expression()) {
                let mut expanded = Vec::new();
                for value in values {
                    if let Some([row]) = value.wildcard_path().filter(|path|
                        matches!(path, [row] if row.as_text() == b"excluded" || row.as_text() == target.as_text()))
                    {
                        for (slot, field) in columns.iter().enumerate() {
                            if visible(slot) {
                                let name = Self::new(Kind::Ident, vec![]).text(std::str::from_utf8(field).ok()?.to_owned()).value(1);
                                expanded.push(Self::new(Kind::Column, vec![row.copy_subtree(), name]));
                            }
                        }
                    } else {
                        expanded.push(value.copy_subtree());
                    }
                }
                if names.len() != expanded.len() { return None; }
                items.extend(names.iter().zip(expanded).map(|(name, value)|
                    Self::new(Kind::Assignment, vec![name.copy_subtree(), value])));
            } else {
                items.push(item);
            }
        }
        assignments = Self::new(Kind::AssignList, items);
        let mut todo: Vec<_> = assignments.children.iter_mut()
            .filter_map(|item| item.children.get_mut(1)).collect();
        todo.extend(guard.as_mut());
        while let Some(node) = todo.pop() {
            if node.kind == Kind::Parameter {
                let slot = node.value as usize;
                external = external.max(slot + 1);
                *node = parameter(internal + slot);
                continue;
            }
            // Whole rows use the exposed relation's field order, including
            // computed view columns. Never expose the physical row locator.
            let whole = node.wildcard_path().or_else(|| node.column_path().filter(|path|
                matches!(path, [row] if !columns.iter().enumerate()
                    .any(|(slot, &name)| visible(slot) && name == row.as_text()))));
            if let Some([row]) = whole {
                let excluded = row.as_text() == b"excluded";
                if excluded || row.as_text() == target.as_text() {
                    let mut fields = Vec::new();
                    for (slot, name) in columns.iter().enumerate().filter(|(slot, _)| visible(*slot)) {
                        fields.push(if excluded {
                            parameter(slot)
                        } else {
                            let name = Self::new(Kind::Ident, vec![]).text(std::str::from_utf8(name).ok()?.to_owned()).value(1);
                            Self::new(Kind::Column, vec![name])
                        });
                    }
                    let image = if excluded { ConflictImage::Excluded } else { ConflictImage::Target };
                    *node = Self::new(Kind::ExprList, fields).value(image as u64);
                    continue;
                }
            }
            if let Some([qualifier, field]) = node.column_path() {
                if qualifier.as_text() == b"excluded" {
                    *node = parameter(columns.iter().position(|&name| name == field.as_text())?);
                    continue;
                }
            }
            todo.extend(&mut node.children);
        }
        let mut predicate = None;
        let mut terms = Vec::with_capacity(keys.len() + expressions.len());
        for &slot in keys {
            let name = Self::new(Kind::Ident, vec![]).text(std::str::from_utf8(columns[slot]).ok()?.to_owned()).value(1);
            terms.push((Self::new(Kind::Column, vec![name]), slot));
        }
        terms.extend(expressions.iter().enumerate().map(|(i, expr)| (expr.copy_subtree(), columns.len() + i)));
        for (column, slot) in terms {
            let op = if nulls_not_distinct { "<=>" } else { "=" };
            let test = Self::binary(op.into(), column, parameter(slot)).ok()?;
            predicate = Some(match predicate {
                None => test,
                Some(left) => Self::binary("and".into(), left, test).ok()?,
            });
        }
        let mut predicate = predicate?;
        if partial {
            predicate = Self::binary("and".into(), predicate, self.conflict_predicate()?.copy_subtree()).ok()?;
        }
        let from = Self::new(Kind::FromList, vec![table]);
        // A read-only conflict action binds just a target and a filter.
        // Its scan is consumed directly and never invokes a row mutation.
        if self.conflict_select() {
            let guard = guard.map(|condition| Self::new(Kind::Delete, vec![from.copy_subtree(), condition]));
            return Some(Some((Self::new(Kind::Delete, vec![from, Self::new(Kind::Where, vec![predicate])]), external, guard)));
        }
        let guard = guard.map(|condition| Self::new(Kind::Update,
            vec![from.copy_subtree(), assignments.copy_subtree(), condition]));
        Some(Some((Self::new(Kind::Update, vec![
            from, assignments, Self::new(Kind::Where, vec![predicate]),
        ]), external, guard)))
    }

    /// A set-returning expression in a single VALUES tuple has the
    /// cardinality of a SELECT target list. The binder determines which
    /// function overload was selected before requesting this projection.
    pub fn project_insert_row(&self) -> Option<Self> {
        let mut insert = self.copy_subtree();
        let slot = insert.children.iter().position(|node| node.kind == Kind::InsertRows)?;
        let rows = std::mem::take(&mut insert.children[slot].children);
        if rows.len() != 1 { return None; }
        let columns = insert.children.iter_mut().find(|n| n.kind == Kind::InsertColumns)
            .map(|n| n.children.as_mut_slice()).unwrap_or_default();
        insert.children[slot] = Self::project_values(columns, rows).ok()?;
        Some(insert)
    }

    fn project_values(columns: &mut [Self], mut rows: Vec<Self>) -> Result<Self, &'static str> {
        let mut input = Box::<Select>::default();
        let mut project = |node: &mut Self| {
            let slot = input.projection.len();
            let placeholder = Self::new(Kind::InsertInput, vec![]).value(slot as u64)
                .at(node.start, node.end);
            let value = std::mem::replace(node, placeholder);
            input.projection.push(Self::projection(value, None));
        };
        for column in columns {
            if column.kind == Kind::ArrayTarget {
                for key in &mut column.children[1..] {
                    if key.kind == Kind::ArraySlice {
                        for bound in &mut key.children { project(bound); }
                    } else if key.kind != Kind::Ident {
                        project(key);
                    }
                }
            }
        }
        for value in rows.iter_mut().flat_map(|row| &mut row.children) {
            if value.kind != Kind::Default {
                project(value);
            }
        }
        Ok(Self::new(Kind::InsertQuery, vec![
            Self::select(input)?, Self::new(Kind::InsertRows, rows),
        ]))
    }

    /// Reuse the VALUES assignment path for one row produced by a SELECT.
    /// Input slots are internal and independent of SQL parameter numbers.
    pub fn insert_parameter_row(&self, width: usize) -> Option<Self> {
        let parameter = |slot: usize| {
            Self::new(Kind::Parameter, vec![]).text(format!("${}", slot + 1)).value(slot as u64)
        };
        if self.kind == Kind::Merge {
            let mut insert = self.children.get(1)?.copy_subtree();
            let rows = insert.children.iter_mut().find(|n| n.kind == Kind::InsertRows)?;
            let mut slot = 0;
            for value in &mut rows.children.first_mut()?.children {
                if value.kind == Kind::MergeInput {
                    *value = parameter(slot);
                    slot += 1;
                }
            }
            return (width == slot.max(1)).then_some(insert);
        }
        let slot = self.children.iter().position(|n| n.kind == Kind::InsertQuery)?;
        if let Some(rows) = self.children[slot].children.get(1) {
            // Projected VALUES retain their row boundaries and DEFAULT
            // entries. Only internal slots receive the query results.
            let mut insert = self.copy_subtree();
            insert.children[slot] = rows.copy_subtree();
            let mut pending: Vec<_> = insert.children.iter_mut()
                .filter(|n| matches!(n.kind, Kind::InsertRows | Kind::InsertColumns)).collect();
            let mut used = 0;
            while let Some(item) = pending.pop() {
                if item.kind == Kind::InsertInput {
                    let slot = item.value as usize;
                    if slot >= width { return None; }
                    *item = parameter(slot).at(item.start, item.end);
                    used += 1;
                } else {
                    pending.extend(&mut item.children);
                }
            }
            return (used == width).then_some(insert);
        }
        let parameters = (0..width).map(parameter).collect();
        let mut children = self.children.iter().filter(|n| n.kind != Kind::InsertQuery)
            .map(Self::copy_subtree).collect::<Vec<_>>();
        children.insert(slot, Self::new(Kind::InsertRows, vec![Self::new(Kind::ValueVector, parameters)]));
        Some(Self::new(self.kind, children).value(self.value).at(self.start, self.end))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn insert(
        replace: bool,
        ignore: bool,
        table: Self,
        target_alias: Option<Name>,
        mut columns: Vec<Self>,
        values: Self,
        row_alias: Option<(Name, Vec<Name>)>,
        assignments: Vec<Self>,
        hints: Vec<Self>,
    ) -> Result<Self, &'static str> {
        let source = if let Some((alias, names)) = row_alias {
            let rows = if values.kind == Kind::AssignList {
                let mut row = Vec::new();
                for assignment in values.into_children() {
                    let mut parts = assignment.into_children().into_iter();
                    columns.push(parts.next().unwrap());
                    row.push(parts.next().unwrap());
                }
                vec![Self::new(Kind::ValueVector, row)]
            } else {
                values.into_children()
            };
            let mut inner = Box::<Select>::default();
            inner.projection = vec![Self::projection(Self::new(Kind::Star, vec![]), None)];
            inner.from = vec![Self::table(
                Self::new(Kind::Values, vec![Self::new(Kind::ValuesRows, rows)]),
                None,
            )?];
            let mut table = Self::table(Self::select(inner)?, Some(alias))?;
            if !names.is_empty() {
                table.children.push(Self::new(
                    Kind::DerivedColumns,
                    names.into_iter().map(Self::name).collect(),
                ));
            }
            let mut outer = Box::<Select>::default();
            outer.projection = vec![Self::projection(Self::new(Kind::Star, vec![]), None)];
            outer.from = vec![table];
            Self::new(Kind::InsertAliasedRows, vec![Self::select(outer)?])
        } else {
            match values.kind {
                // Use a single query input to enforce scalar subquery
                // cardinality. The assignment plan still owns defaults
                // and all VALUES rows, including repeated target columns.
                Kind::ValueList if values.contains_subquery() || columns.iter().any(Self::contains_subquery) => {
                    Self::project_values(&mut columns, values.into_children())?
                }
                Kind::ValueList => Self::new(Kind::InsertRows, values.into_children()),
                Kind::AssignList => Self::new(Kind::InsertAssignments, values.into_children()),
                Kind::Select if values.children.iter().all(|child|
                    matches!(child.kind, Kind::ProjectList | Kind::FromList))
                    && crate::query::query_sources(&values).len() == 1
                    && crate::query::table_source(&crate::query::query_sources(&values)[0]).kind == Kind::Values => {
                    let mut from = values.into_children().into_iter()
                        .find(|child| child.kind == Kind::FromList).unwrap();
                    let mut table = from.children.pop().unwrap();
                    let mut source = table.children.remove(0);
                    let rows = source.children.pop().unwrap().into_children();
                    Self::new(Kind::InsertRows, rows)
                }
                Kind::Select => Self::new(Kind::InsertQuery, vec![values]),
                _ => unreachable!(),
            }
        };
        let mut target = vec![table];
        if let Some(alias) = target_alias {
            target.push(Self::new(Kind::TableAlias, vec![Self::name(alias)]));
        }
        let mut children = vec![Self::new(Kind::InsertTarget, target), source];
        if !columns.is_empty() {
            children.push(Self::new(Kind::InsertColumns, columns));
        }
        if !assignments.is_empty() {
            children.push(Self::new(Kind::DuplicateKeyAssignments, assignments));
        }
        if !hints.is_empty() {
            children.push(Self::new(Kind::Hints, hints));
        }
        if replace {
            children.push(Self::new(Kind::Replace, vec![]));
        }
        if ignore {
            children.push(Self::new(Kind::Ignore, vec![]));
        }
        Ok(Self::new(Kind::Insert, children))
    }

    pub(crate) fn data_type(
        name: &str,
        parameters: Vec<Self>,
        unsigned: Option<bool>,
        zerofill: bool,
        start: usize,
        end: usize,
    ) -> Result<Self, &'static str> {
        let numeric = matches!(
            name,
            "tinyint"
                | "smallint"
                | "mediumint"
                | "int"
                | "bigint"
                | "float"
                | "double"
                | "decimal"
        );
        let max_parameters = if matches!(name, "float" | "double" | "decimal") {
            2
        } else {
            1
        };
        if parameters.len() > max_parameters
            || (name == "double" && parameters.len() == 1)
            || (name == "varbinary" && parameters.is_empty())
            || (matches!(name, "bool" | "boolean" | "date" | "json") && !parameters.is_empty())
            || (matches!(
                name,
                "tinytext"
                    | "tinyblob"
                    | "mediumtext"
                    | "mediumblob"
                    | "longtext"
                    | "longblob"
                    | "string"
            ) && !parameters.is_empty())
            || (!numeric && (unsigned.is_some() || zerofill))
        {
            return Err("invalid data type parameters");
        }
        Ok(Self::new(Kind::DataType, parameters)
            .text(name.into())
            .value(u64::from(unsigned.unwrap_or(false)) | (u64::from(zerofill) << 1))
            .at(start, end))
    }

    pub(crate) fn new(kind: Kind, children: Vec<Self>) -> Self {
        let depth = children.iter().map(|child| child.depth).max().unwrap_or(0);
        Self {
            kind,
            children,
            text: NodeText::Text(String::new()),
            start: 0,
            end: 0,
            value: 0,
            depth,
            operator: None,
        }
    }

    pub(crate) fn missing() -> Self {
        Self::new(Kind::Missing, vec![])
    }

    pub(crate) fn text(mut self, text: String) -> Self {
        self.text = NodeText::Text(text);
        self
    }
    pub(crate) fn bytes(mut self, bytes: Vec<u8>) -> Self {
        self.text = NodeText::Bytes(bytes);
        self
    }
    pub(crate) fn value(mut self, value: u64) -> Self {
        self.value = value;
        self
    }
    pub(crate) fn at(mut self, start: usize, end: usize) -> Self {
        self.start = start;
        self.end = end;
        self
    }

    pub(crate) fn expression(mut self, start: usize, end: usize) -> Result<Self, &'static str> {
        if self.depth >= MAX_DEPTH {
            return Err("expression depth below 1024 levels");
        }
        self.depth += 1;
        Ok(self.at(start, end))
    }

    pub(crate) fn name(name: Name) -> Self {
        Self::new(Kind::Ident, vec![])
            .text(name.text)
            .value(u64::from(name.quoted))
            .at(name.start, name.end)
    }

    /// Base-prefixed PostgreSQL literals are integers, including when their
    /// magnitude needs a numeric slot. Keep the span of the original token.
    pub(crate) fn radix_integer(
        radix: u32, digits: &[u8], start: usize, end: usize,
    ) -> Result<Self, &'static str> {
        let normalized: Vec<_> = digits.iter().copied().filter(|&b| b != b'_').collect();
        let magnitude = num_bigint::BigUint::parse_bytes(&normalized, radix)
            .ok_or("integer digit")?;
        Self::number(&magnitude.to_string(), start, end)
    }

    pub(crate) fn number(text: &str, start: usize, end: usize) -> Result<Self, &'static str> {
        let mut value = 0;
        let kind = if text.contains(['e', 'E']) {
            Kind::Double
        } else if let Ok(integer) = text.parse::<u64>() {
            value = integer;
            if integer <= i64::MAX as u64 {
                Kind::Int
            } else {
                Kind::Uint
            }
        } else {
            Kind::Number
        };
        Self::new(kind, vec![])
            .text(text.into())
            .value(value)
            .expression(start, end)
    }

    pub(crate) fn column(
        names: Vec<Name>,
        star: bool,
        start: usize,
        end: usize,
    ) -> Result<Self, &'static str> {
        let count = names.len() + usize::from(star);
        if count > 3 {
            return Err("column names have at most three parts");
        }
        let mut children: Vec<_> = names.into_iter().map(Self::name).collect();
        if star {
            children.push(Self::new(Kind::Star, vec![]).at(end - 1, end));
        }
        Self::new(Kind::Column, children).expression(start, end)
    }

    pub(crate) fn unary(op: &str, value: Self, start: usize) -> Result<Self, &'static str> {
        let end = value.end;
        if op == "binary" {
            let target = Self::new(Kind::CastType, vec![])
                .text("varbinary".into())
                .at(start, start + 6);
            return Self::call(
                vec![Name {
                    text: "cast".into(),
                    quoted: false,
                    start,
                    end: start + 6,
                }],
                None,
                vec![value, target],
                None,
                false,
                start,
                end,
            );
        }
        let operator = match op {
            "+" => ast::UnaryOperator::Plus,
            "-" => ast::UnaryOperator::Minus,
            "!" | "not" => ast::UnaryOperator::LogicalNot,
            "~" => ast::UnaryOperator::BitwiseNot,
            "@" => ast::UnaryOperator::Absolute,
            "|/" => ast::UnaryOperator::SquareRoot,
            "||/" => ast::UnaryOperator::CubeRoot,
            _ => unreachable!(),
        };
        let mut node = Self::new(Kind::Unary, vec![value]).text(op.into());
        node.operator = Some(Operator::Unary(operator));
        node.expression(start, end)
    }

    pub(crate) fn binary(op: String, left: Self, right: Self) -> Result<Self, &'static str> {
        let (start, end) = (left.start, right.end);
        Self::binary_operands(op, vec![left, right]).expression(start, end)
    }

    pub(crate) fn caret(postgres: bool, left: Self, right: Self) -> Result<Self, &'static str> {
        let (start, end) = (left.start, right.end);
        let op = if postgres { ast::BinaryOperator::Power } else { ast::BinaryOperator::BitXor };
        Self::binary_node("^".into(), vec![left, right], op).expression(start, end)
    }

    pub(crate) fn binary_operands(op: String, operands: Vec<Self>) -> Self {
        let operator = match op.as_str() {
            "+" => ast::BinaryOperator::Add,
            "-" => ast::BinaryOperator::Subtract,
            "*" => ast::BinaryOperator::Multiply,
            "/" => ast::BinaryOperator::Divide,
            "div" => ast::BinaryOperator::IntegerDivide,
            "%" | "mod" => ast::BinaryOperator::Modulo,
            "|" => ast::BinaryOperator::BitOr,
            "&" => ast::BinaryOperator::BitAnd,
            "<<" => ast::BinaryOperator::ShiftLeft,
            ">>" => ast::BinaryOperator::ShiftRight,
            "concat" => ast::BinaryOperator::Concat,
            "=" => ast::BinaryOperator::Equal,
            "<=>" => ast::BinaryOperator::NullSafeEqual,
            "!=" | "<>" => ast::BinaryOperator::NotEqual,
            "<" => ast::BinaryOperator::Less,
            "<=" => ast::BinaryOperator::LessEqual,
            ">" => ast::BinaryOperator::Greater,
            ">=" => ast::BinaryOperator::GreaterEqual,
            "and" => ast::BinaryOperator::LogicalAnd,
            "or" => ast::BinaryOperator::LogicalOr,
            "xor" => ast::BinaryOperator::LogicalXor,
            "like" => ast::BinaryOperator::Like,
            "not like" => ast::BinaryOperator::NotLike,
            "ilike" => ast::BinaryOperator::ILike,
            "not ilike" => ast::BinaryOperator::NotILike,
            "regexp" => ast::BinaryOperator::Regexp,
            "not regexp" => ast::BinaryOperator::NotRegexp,
            _ => unreachable!(),
        };
        Self::binary_node(op, operands, operator)
    }

    fn binary_node(op: String, operands: Vec<Self>, operator: ast::BinaryOperator) -> Self {
        let mut node = Self::new(Kind::Binary, operands).text(op);
        node.operator = Some(Operator::Binary(operator));
        node
    }

    pub(crate) fn unary_operator(&self) -> ast::UnaryOperator {
        match self.operator {
            Some(Operator::Unary(operator)) => operator,
            _ => unreachable!(),
        }
    }

    pub(crate) fn binary_operator(&self) -> ast::BinaryOperator {
        match self.operator {
            Some(Operator::Binary(operator)) => operator,
            _ => unreachable!(),
        }
    }

    pub(crate) fn is_wildcard(&self) -> bool {
        self.kind == Kind::Star
            || (self.kind == Kind::Column
                && self
                    .children
                    .last()
                    .is_some_and(|child| child.kind == Kind::Star))
    }

    /// Preserve the written name and syntax. PostgreSQL overload resolution
    /// determines the kind of the call after its arguments have types.
    pub(crate) fn named_function(
        name: Vec<Name>,
        modifier: Option<Kind>,
        arguments: Vec<Self>,
        window: Option<Self>,
        start: usize,
        end: usize,
    ) -> Result<Self, &'static str> {
        if name.len() > 3 {
            return Err("qualified function call");
        }
        if modifier.is_some() && arguments.is_empty() {
            return Err("function argument after ALL or DISTINCT");
        }
        let mut arguments = arguments;
        let variadic = if let Some(last) = arguments.last_mut().filter(|arg| arg.kind == Kind::Variadic) {
            *last = last.children.pop().ok_or("variadic argument")?;
            true
        } else {
            false
        };
        let mut call = Self::new(Kind::Function, vec![
            Self::new(Kind::CallName, name.into_iter().map(Self::name).collect()),
            Self::new(Kind::CallArguments, arguments).value(variadic.into()),
        ]);
        call.children.extend(modifier.map(|kind| Self::new(kind, vec![])));
        match window {
            Some(window) => Self::new(Kind::WindowFunction, vec![call, window]),
            None => call,
        }.expression(start, end)
    }

    pub(crate) fn call(
        mut name: Vec<Name>,
        modifier: Option<Kind>,
        arguments: Vec<Self>,
        window: Option<Self>,
        followed_by_over: bool,
        start: usize,
        end: usize,
    ) -> Result<Self, &'static str> {
        if modifier.is_some() && arguments.is_empty() {
            return Err("function argument after ALL or DISTINCT");
        }
        if name.len() > 1 {
            return Self::named_function(name, modifier, arguments, window, start, end);
        }
        let mut name = name.pop().unwrap();
        let function = if !name.quoted {
            name.text.to_ascii_lowercase()
        } else {
            String::new()
        };
        if matches!(function.as_str(),
            "ascii" | "date" | "day" | "year" | "time" | "month" | "quarter"
                | "second" | "minute" | "microsecond" | "hour" | "timestamp" | "week"
                | "dump" | "version" | "user" | "database"
                | "coalesce" | "repeat" | "row_count" | "reverse" | "right" | "left"
                | "replace" | "insert" | "truncate" | "format" | "normal" | "password"
                | "ai" | "model" | "if" | "isnull")
        {
            name.text.clone_from(&function);
        }
        if !valid_function_name(&function) {
            return Err("invalid function name");
        }
        if function == "cast" && (arguments.len() != 2
            || !matches!(arguments[1].kind, Kind::CastType | Kind::DataType)) {
            return Err("CAST requires an expression and AS type");
        }
        if matches!(function.as_str(), "substr" | "substring") {
            return Err("substring syntax");
        }
        let kind = match function.as_str() {
            "cast" => Kind::Cast,
            "linestring" => Kind::LineString,
            "polygon" => Kind::Polygon,
            "multipoint" => Kind::MultiPoint,
            "multilinestring" => Kind::MultiLineString,
            "multipolygon" => Kind::MultiPolygon,
            "geometrycollection" | "geomcollection" => Kind::GeometryCollection,
            "percentile_cont" => Kind::PercentileCont,
            "if" => Kind::If,
            "isnull" => Kind::IsNull,
            "now" | "current_timestamp" | "localtime" | "localtimestamp" => Kind::CurrentTimestamp,
            "curtime" | "current_time" => Kind::CurrentTime,
            "curdate" | "current_date" => Kind::CurrentDate,
            "utc_timestamp" => Kind::UtcTimestamp,
            "utc_time" => Kind::UtcTime,
            "utc_date" => Kind::UtcDate,
            "sysdate" => Kind::Sysdate,
            "current_user" => Kind::CurrentUser,
            _ => Kind::Function,
        };
        if matches!(function.as_str(), "substr" | "substring") {
            name.text = "substr".into();
        } else if function == "schema" {
            name.text = "database".into();
        } else if matches!(function.as_str(), "session_user" | "system_user") {
            name.text = "user".into();
        }
        let timestamp = matches!(
            kind,
            Kind::CurrentTimestamp
                | Kind::CurrentTime
                | Kind::UtcTimestamp
                | Kind::UtcTime
                | Kind::Sysdate
        );
        if timestamp {
            name.text = match kind {
                Kind::CurrentTimestamp if matches!(function.as_str(), "localtimestamp" | "current_timestamp") => function.as_str(),
                Kind::CurrentTimestamp => "now",
                Kind::CurrentTime => "current_time",
                _ => function.as_str(),
            }.into();
        }
        // MySQL requires OVER for these unqualified, unquoted names. Keep
        // the syntax check separate from the catalog's function classification.
        let window_required = matches!(
            function.as_str(),
            "row_number" | "rank" | "dense_rank" | "percent_rank" | "cume_dist" | "ntile"
                | "first_value" | "last_value" | "nth_value" | "lead" | "lag"
        );
        if window.is_none() && (window_required || followed_by_over) {
            return Err("OVER clause");
        }
        let mut function = Self::named_call(kind, Self::name(name), arguments);
        if let Some(modifier) = modifier {
            function.children.push(Self::new(modifier, vec![]));
        }
        match window {
            Some(window) => Self::new(Kind::WindowFunction, vec![function, window]),
            None => function,
        }
        .expression(start, end)
    }

    pub(crate) fn callable(kind: Kind, arguments: Vec<Self>) -> Self {
        Self::new(kind, vec![Self::new(Kind::CallArguments, arguments)])
    }

    pub(crate) fn named_call(kind: Kind, name: Self, arguments: Vec<Self>) -> Self {
        Self::new(
            kind,
            vec![
                Self::new(Kind::CallName, vec![name]),
                Self::new(Kind::CallArguments, arguments),
            ],
        )
    }

    pub(crate) fn relation(names: Vec<Name>) -> Result<Self, &'static str> {
        if names.len() > 2 {
            return Err("table names have at most two parts");
        }
        let text = names.last().unwrap().text.clone();
        let mut children: Vec<_> = (names.len()..2).map(|_| Self::missing()).collect();
        children.extend(names.into_iter().map(Self::name));
        Ok(Self::new(Kind::Relation, children).text(text))
    }

    pub(crate) fn table(source: Self, alias: Option<Name>) -> Result<Self, &'static str> {
        let mut children = vec![source];
        if let Some(alias) = alias {
            children.push(Self::new(Kind::TableAlias, vec![Self::name(alias)]));
        }
        Ok(Self::new(Kind::Table, children))
    }

    pub(crate) fn projection(mut value: Self, alias: Option<Self>) -> Self {
        let (start, end) = (value.start, value.end);
        if let Some(mut alias) = alias {
            let text = alias.text.as_bytes().to_vec();
            alias.text = NodeText::Bytes(text.clone());
            let string = alias.kind == Kind::String;
            let span = if string {
                (alias.start, alias.end)
            } else {
                (start, end)
            };
            alias.kind = Kind::Ident;
            alias.children.clear();
            value = Self::new(
                if string {
                    Kind::StringAlias
                } else {
                    Kind::Alias
                },
                vec![value, alias],
            )
            .bytes(text)
            .at(span.0, span.1);
        }
        Self::new(Kind::Projection, vec![value]).at(start, end)
    }

    pub(crate) fn select(query: Box<Select>) -> Result<Self, &'static str> {
        if query.into.is_some() && query.into_end.is_some() {
            return Err("one INTO clause");
        }
        let mut children = Vec::new();
        if !query.options.is_empty() {
            children.push(Self::new(Kind::SelectOptions, query.options));
        }
        if !query.projection.is_empty() {
            children.push(Self::new(Kind::ProjectList, query.projection));
        }
        children.extend(query.into);
        if !query.from.is_empty() {
            children.push(Self::new(Kind::FromList, query.from));
        }
        if let Some(filter) = query.filter {
            children.push(Self::new(Kind::Where, vec![filter]));
        }
        children.extend(query.group_by);
        if let Some(having) = query.having {
            children.push(Self::new(Kind::Having, vec![having]));
        }
        if !query.windows.is_empty() {
            children.push(Self::new(Kind::NamedWindows, query.windows));
        }
        children.extend(query.set);
        if !query.order_by.is_empty() {
            children.push(Self::new(Kind::Order, query.order_by));
        }
        children.extend(query.limit);
        if let Some(lock) = query.lock {
            children.push(Self::new(Kind::QueryLock, vec![lock]));
        }
        if !query.hints.is_empty() {
            children.push(Self::new(Kind::Hints, query.hints));
        }
        if let Some(into) = query.into_end {
            let kind = match into.kind {
                Kind::IntoVariables => Kind::TrailingIntoVariables,
                Kind::IntoOutfile => Kind::TrailingIntoOutfile,
                Kind::IntoDumpfile => Kind::TrailingIntoDumpfile,
                _ => unreachable!(),
            };
            children.push(into.with_kind(kind));
        }
        children.extend(query.approximate);
        children.extend(query.vector_parameters);
        children.extend(query.with);
        Self::new(Kind::Select, children).value(u64::from(query.parenthesized) | (u64::from(query.values_list) << 1)).expression(0, 0)
    }
}
