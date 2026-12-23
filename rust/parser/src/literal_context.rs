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

use crate::ast::*;
use crate::expression::*;
use crate::ddl::{outline_definition, outline_statement, outline_target};
use crate::inspect::syntax_literals;
use crate::node::{Kind, Node};
use crate::numeric::{negative_operand, NegativeOperand, UnaryPath};
use crate::query::*;
use crate::select_into::{query_into_kind, file_output_definition, output_metadata};
use crate::routine::routine_call_arguments;

/// How a scanned literal relates to its surrounding AST nodes.
#[derive(Clone, Copy)]
pub enum LiteralContext {
    Ordinary,
    Excluded,
    UnaryMinus,
    Subtraction { unsigned: bool },
}

#[derive(Debug)]
pub enum LiteralContextError {
    Unsupported,
    ExcludedPlaceholder,
}

type Result<T> = std::result::Result<T, LiteralContextError>;

#[derive(Clone, Copy, Default)]
struct Scope<'a> {
    excluded: bool,
    subtraction: Option<(&'a Node, &'a Node)>,
}

impl Scope<'_> {
    fn excluded(self) -> Self {
        Self { excluded: true, ..self }
    }
}

struct Occurrence<'a> {
    literal: &'a Node,
    context: LiteralContext,
    source_begin: usize,
    unary_expression: bool,
}

#[derive(Default)]
struct Collector<'a> {
    literals: Vec<Occurrence<'a>>,
    exclusions: Vec<&'a Node>,
}

fn numeric(kind: LiteralKind) -> bool {
    matches!(
        kind,
        LiteralKind::Integer | LiteralKind::Unsigned | LiteralKind::Decimal | LiteralKind::Float
    )
}

impl<'a> Collector<'a> {
    fn literal(
        &mut self,
        node: &'a Node,
        expression: &'a Node,
        scope: Scope<'a>,
        unary_minus: bool,
    ) {
        if expression_literal(node).hidden {
            if scope.excluded && node.start < node.end {
                self.exclusions.push(node);
            }
            return;
        }
        let subtraction = scope.subtraction
            .filter(|(_, operand)| std::ptr::eq(*operand, node));
        let source_begin = subtraction.map_or(expression.start, |(parent, _)| binary_left(parent).end);
        let context = if scope.excluded {
            LiteralContext::Excluded
        } else if subtraction.is_some() {
            LiteralContext::Subtraction { unsigned: node.kind == Kind::Uint }
        } else if unary_minus {
            LiteralContext::UnaryMinus
        } else {
            LiteralContext::Ordinary
        };
        self.literals.push(Occurrence {
            literal: node, context, source_begin, unary_expression: expression.kind == Kind::Unary,
        });
    }

    fn exclude(&mut self, node: &'a Node) {
        if node.kind == Kind::JsonColumn && json_column_kind(node) == JsonColumnKind::Nested {
            self.exclude(json_path(node));
            for column in json_nested_columns(node) {
                self.exclude(column);
            }
            return;
        }
        for reference in syntax_literals(node) {
            self.literal(
                reference.node,
                reference.node,
                Scope::default().excluded(),
                false,
            );
        }
        if node.kind == Kind::JsonColumn && json_column_kind(node) == JsonColumnKind::Value {
            self.exclude(json_error_clause(node));
            self.exclude(json_empty_clause(node));
        }
        if node.start < node.end {
            self.exclusions.push(node);
        }
    }

    fn list(&mut self, nodes: &'a [Node], scope: Scope<'a>) -> Result<()> {
        for node in nodes {
            self.collect(node, scope)?;
        }
        Ok(())
    }

    fn query(&mut self, node: &'a Node, scope: Scope<'a>) -> Result<()> {
        for cte in query_ctes(node) {
            self.collect(cte_query(cte), scope)?;
        }
        match node.kind {
            Kind::Select | Kind::PlSubquery => {
                self.list(query_set_operands(node), scope)?;
                for projection in query_projection(node) {
                    self.collect(projection_expression(projection), scope)?;
                    if projection_alias_form(projection) == AliasForm::String {
                        self.exclude(projection_alias(projection));
                    }
                }
                if query_has_grouping(node) {
                    for key in grouping_keys(query_grouping(node)) {
                        self.collect(sort_expression(key), scope.excluded())?;
                    }
                }
                if query_has_having(node) {
                    self.collect(query_having(node), scope)?;
                }
                for named in query_windows(node) {
                    self.exclude(named);
                }
            }
            Kind::Insert | Kind::Replace => {
                match insert_source(node) {
                    InsertSource::Query | InsertSource::AliasedRows => self.collect(insert_query(node), scope)?,
                    InsertSource::Rows => {
                        for row in insert_rows(node) {
                            self.list(row_elements(row), scope)?;
                        }
                    }
                    _ => {
                        for assignment in insert_assignments(node) {
                            self.collect(assignment_value(assignment), scope)?;
                        }
                    }
                }
                for assignment in insert_on_duplicate(node) {
                    self.collect(assignment_value(assignment), scope)?;
                }
            }
            Kind::Update => {
                for assignment in query_assignments(node) {
                    self.collect(assignment_value(assignment), scope)?;
                }
            }
            _ => {}
        }
        if matches!(query_into_kind(node), IntoKind::Outfile | IntoKind::Dumpfile) {
            self.collect(file_output_definition(node).filename, scope)?;
            if let Some(metadata) = output_metadata(node) {
                self.exclude(metadata);
            }
        }
        for source in query_sources(node) {
            self.table(source, scope)?;
        }
        if query_has_filter(node) {
            self.collect(query_filter(node), scope)?;
        }
        let order = query_order(node);
        let vector_order = order.len() == 1 && {
            let expression = sort_expression(&order[0]);
            expression.kind == Kind::Function
                && matches!(
                    call_name(expression).to_ascii_lowercase().as_str(),
                    "l2_distance"
                        | "negative_inner_product"
                        | "cosine_distance"
                        | "semantic_distance"
                        | "semantic_vector_distance"
                )
        };
        for key in order {
            self.collect(
                sort_expression(key),
                if vector_order {
                    scope
                } else {
                    scope.excluded()
                },
            )?;
        }
        if query_has_limit(node) {
            let limit = query_limit(node);
            if let Some(count) = limit_count(limit) {
                self.collect(count, scope)?;
            }
            if limit_has_offset(limit) {
                self.collect(limit_offset(limit), scope)?;
            }
        }
        if query_has_lock(node) {
            self.exclude(query_lock(node));
        }
        for parameter in query_vector_parameters(node) {
            self.exclude(parameter);
        }
        Ok(())
    }

    fn table(&mut self, node: &'a Node, scope: Scope<'a>) -> Result<()> {
        match node.kind {
            Kind::Table => {
                let source = table_source(node);
                if source.kind != Kind::Relation {
                    self.collect(source, scope)?;
                }
                if table_has_sample(node) {
                    self.exclude(table_sample(node));
                }
                if table_has_snapshot(node) {
                    self.collect(table_snapshot(node), scope)?;
                }
            }
            Kind::JoinedTable => {
                self.table(join_left(node), scope)?;
                self.table(join_right(node), scope)?;
                if join_condition(node) == JoinCondition::On {
                    self.collect(join_predicate(node), scope)?;
                }
            }
            Kind::JsonTable => {
                self.collect(json_document(node), scope)?;
                self.exclude(json_path(node));
                for column in json_table_columns(node) {
                    self.exclude(column);
                }
            }
            Kind::TableCollection => self.collect(collection_table_expression(node), scope)?,
            Kind::HybridSearchTable => {
                self.collect(hybrid_search_table(node), scope.excluded())?;
                self.collect(hybrid_search_parameters(node), scope.excluded())?;
            }
            Kind::UnnestTable => {
                for argument in unnest_arguments(node) {
                    self.collect(argument, scope)?;
                }
            }
            Kind::Select => self.query(node, scope)?,
            _ => return Err(LiteralContextError::Unsupported),
        }
        Ok(())
    }

    fn window(&mut self, node: &'a Node, scope: Scope<'a>) -> Result<()> {
        self.list(window_partition(node), scope)?;
        for key in window_order(node) {
            self.collect(sort_expression(key), scope.excluded())?;
        }
        if window_has_frame(node) {
            let frame = window_frame(node);
            let mut bound = |value| {
                if matches!(
                    frame_bound(value),
                    FrameBound::Preceding | FrameBound::Following
                ) {
                    self.collect(frame_bound_offset(value), scope)?;
                }
                Ok(())
            };
            bound(frame_start(frame))?;
            if frame_has_end(frame) {
                bound(frame_end(frame))?;
            }
        }
        Ok(())
    }

    fn call(&mut self, node: &'a Node, scope: Scope<'a>) -> Result<()> {
        let args = call_arguments(node);
        let name = call_name(node).to_ascii_lowercase();
        if name == "weight_string" {
            let syntax = weight_string_definition(node);
            for length in syntax.length { self.exclude(length); }
            for level in syntax.levels { self.exclude(level); }
        }
        let excluded = match (name.as_str(), args.len()) {
            ("userenv" | "unix_timestamp", 1) => 0..1,
            ("substr", 3) => 1..3,
            ("weight_string", 5) => 1..5,
            (
                "convert" | "char" | "str_to_date" | "date_format" | "from_unixtime" | "round"
                | "left" | "substr" | "truncate",
                2,
            ) => 1..2,
            ("name_const" | "json_schema_valid" | "json_schema_validation_report", 2) => 0..1,
            ("json_overlaps" | "json_extract" | "json_member_of", 2) => 0..2,
            _ => args.len()..args.len(),
        };
        if matches!(
            node.kind,
            Kind::ArrayMap | Kind::ArrayFilter | Kind::ArrayFirst | Kind::ArraySortBy
        ) {
            self.collect(collection_lambda(node), scope)?;
        }
        for (i, argument) in args.iter().enumerate() {
            let time_precision = matches!(
                node.kind,
                Kind::CurrentTimestamp
                    | Kind::CurrentTime
                    | Kind::CurrentDate
                    | Kind::UtcTimestamp
                    | Kind::UtcTime
                    | Kind::Sysdate
            );
            self.collect(
                argument,
                Scope {
                    excluded: scope.excluded || excluded.contains(&i) || time_precision
                        || node.kind == Kind::PercentileCont && i == 0,
                    ..scope
                },
            )?;
        }
        for key in aggregate_order(node) {
            self.collect(sort_expression(key), scope.excluded())?;
        }
        if aggregate_has_separator(node) {
            self.collect(aggregate_separator(node), scope)?;
        }
        Ok(())
    }

    fn unary(&mut self, node: &'a Node, scope: Scope<'a>) -> Result<()> {
        let mut path = UnaryPath::new(node);
        for step in path.by_ref() {
            if step.operator != Some(UnaryOperator::Minus) {
                continue;
            }
            if let NegativeOperand::DirectLiteral(operand) = negative_operand(step.operand) {
                let kind = expression_literal(operand).kind;
                let numeric_operand = numeric(kind);
                let expression = if numeric_operand { step.node } else { operand };
                self.literal(operand, expression, scope, numeric_operand || kind == LiteralKind::String);
                return Ok(());
            }
        }
        self.collect(path.operand(), scope)
    }

    fn collect(&mut self, node: &'a Node, mut scope: Scope<'a>) -> Result<()> {
        if is_literal(node) {
            self.literal(node, node, scope, false);
            return Ok(());
        }
        match node.kind {
            Kind::Select
            | Kind::PlSubquery
            | Kind::Insert
            | Kind::Replace
            | Kind::Update
            | Kind::Delete => self.query(node, scope)?,
            Kind::PlCall => self.list(routine_call_arguments(node), scope)?,
            Kind::PlNamedArgument => self.collect(named_argument_value(node), scope)?,
            Kind::Explain => {
                if explain_has_statement_id(node) {
                    self.exclude(explain_statement_id(node));
                }
                self.collect(explain_statement(node), scope)?;
            }
            Kind::CreateOutline | Kind::AlterOutline => {
                let outline = outline_definition(node);
                if outline.source == OutlineSource::Statement {
                    self.collect(outline_statement(node), scope)?;
                    if outline.has_target {
                        self.collect(outline_target(node), scope)?;
                    }
                }
            }
            Kind::Ident
            | Kind::Column
            | Kind::Star
            | Kind::Relation
            | Kind::Default
            | Kind::SystemVariable
            | Kind::UserVariable
            | Kind::GetUserVariable
            | Kind::MatchScore => {}
            Kind::Parenthesized => self.unary(node, scope)?,
            Kind::OdbcEscape => self.collect(odbc_operand(node), scope)?,
            Kind::UserAssignment => self.collect(variable_assignment_value(node), scope)?,
            Kind::Unary => {
                if matches!(unary_operator(node), UnaryOperator::Plus | UnaryOperator::Minus) {
                    self.unary(node, scope)?;
                } else {
                    self.collect(unary_operand(node), scope)?;
                }
            }
            Kind::Binary => {
                let op = binary_operator(node);
                self.collect(binary_left(node), scope)?;
                if matches!(op, BinaryOperator::Like | BinaryOperator::NotLike | BinaryOperator::ILike | BinaryOperator::NotILike) && like_has_escape(node) {
                    scope.excluded = true;
                }
                if op == BinaryOperator::Subtract {
                    let mut operand = binary_right(node);
                    while operand.kind == Kind::Binary
                        && matches!(
                            binary_operator(operand),
                            BinaryOperator::Multiply
                                | BinaryOperator::Divide
                                | BinaryOperator::IntegerDivide
                                | BinaryOperator::Modulo
                        )
                    {
                        operand = binary_left(operand);
                    }
                    if is_literal(operand) && numeric(expression_literal(operand).kind) {
                        scope.subtraction = Some((node, operand));
                    }
                }
                self.collect(binary_right(node), scope)?;
                if like_has_escape(node) {
                    self.collect(like_escape(node), scope)?;
                }
            }
            Kind::In => {
                self.collect(predicate_subject(node), scope)?;
                if membership_source(node) == MembershipSource::Query {
                    self.collect(membership_query(node), scope)?;
                } else {
                    self.list(membership_expressions(node), scope)?;
                }
            }
            Kind::Between => {
                self.collect(predicate_subject(node), scope)?;
                self.collect(between_lower(node), scope)?;
                self.collect(between_upper(node), scope)?;
            }
            Kind::Is => {
                self.collect(predicate_subject(node), scope)?;
                self.collect(is_test(node), scope.excluded())?;
            }
            Kind::All | Kind::Any => self.collect(quantified_query(node), scope)?,
            Kind::Exists => self.collect(exists_query(node), scope)?,
            Kind::ExprList | Kind::ValueVector => self.list(row_elements(node), scope)?,
            Kind::Case => {
                if case_has_operand(node) {
                    self.collect(case_operand(node), scope)?;
                }
                for arm in case_arms(node) {
                    self.collect(case_condition(arm), scope)?;
                    self.collect(case_result(arm), scope)?;
                }
                if case_has_else(node) {
                    self.collect(case_else(node), scope)?;
                }
            }
            Kind::Cast => {
                self.collect(cast_argument(node), scope)?;
                self.exclude(cast_target(node));
            }
            Kind::SetCollation => {
                self.collect(collation_argument(node), scope)?;
                self.exclude(collation_specification(node));
            }
            Kind::WindowFunction => {
                self.collect(window_function(node), scope)?;
                self.window(window_definition(node), scope)?;
            }
            Kind::Lambda => self.collect(lambda_body(node), scope)?,
            Kind::JsonValue | Kind::JsonQuery => {
                self.collect(json_document(node), scope)?;
                self.exclude(json_path(node));
                self.exclude(json_returning(node));
                self.exclude(json_error_clause(node));
                self.exclude(json_empty_clause(node));
                if node.kind == Kind::JsonQuery {
                    self.exclude(json_mismatch_clause(node));
                }
                let options = json_options(node);
                if options.on_error == JsonResponse::Default {
                    self.exclude(json_error_default(node));
                }
                if options.on_empty == JsonResponse::Default {
                    self.exclude(json_empty_default(node));
                }
            }
            Kind::MatchAgainst => self.collect(fulltext_search(node), scope)?,
            Kind::ElasticMatch => {
                for column in fulltext_columns(node) {
                    self.collect(fulltext_column_boost(column), scope)?;
                }
                self.collect(fulltext_search(node), scope)?;
                self.collect(fulltext_options(node), scope)?;
            }
            Kind::Table | Kind::JoinedTable | Kind::JsonTable | Kind::TableCollection | Kind::UnnestTable | Kind::HybridSearchTable => {
                self.table(node, scope)?
            }
            Kind::Values => self.list(values_rows(node), scope)?,
            _ if is_call_expression(node) => self.call(node, scope)?,
            _ => return Err(LiteralContextError::Unsupported),
        }
        Ok(())
    }
}

/// Return one AST context per scanner literal, in the scanner's order.
pub fn literal_contexts(
    parsed: &crate::Parsed,
    literals: &[Literal],
    source_len: usize,
) -> Result<Vec<LiteralContext>> {
    let mut collector = Collector::default();
    collector.collect(parsed.root(), Scope::default())?;
    collector.literals.sort_by_key(|occurrence| occurrence.literal.start);

    let mut occurrences = collector.literals.iter().peekable();
    let mut contexts = Vec::with_capacity(literals.len());
    for token in literals {
        if token.start > token.end || token.end > source_len {
            return Err(LiteralContextError::Unsupported);
        }
        while occurrences.peek().is_some_and(|item| item.literal.end <= token.start) {
            occurrences.next();
        }
        let context = match occurrences.peek().filter(|item| {
            item.source_begin <= token.start && token.end <= item.literal.end
        }) {
            Some(item) => match item.context {
                LiteralContext::Subtraction { .. } if token.start >= item.literal.start => {
                    LiteralContext::Ordinary
                }
                LiteralContext::UnaryMinus if item.unary_expression
                    && token.start >= item.literal.start => LiteralContext::Ordinary,
                context => context,
            },
            None if collector.exclusions.iter().any(|node| {
                node.start <= token.start && token.end <= node.end
            }) => LiteralContext::Excluded,
            None => return Err(LiteralContextError::Unsupported),
        };
        contexts.push(context);
    }
    if collector.literals.iter().any(|item| {
        item.literal.kind == Kind::Parameter && matches!(item.context, LiteralContext::Excluded)
    }) {
        return Err(LiteralContextError::ExcludedPlaceholder);
    }
    Ok(contexts)
}
