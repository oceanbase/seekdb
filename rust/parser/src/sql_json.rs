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

//! Parse trees retain default expressions separately from the path and
//! variables. Their order is ON EMPTY followed by ON ERROR.
use crate::node::{Kind, Name, Node, Operator};
use sql_types::postgres::sql_json::{Behavior, Encoding, Operation, Options};

/// The input context determines whether FORMAT JSON requests validation
/// of a value or conversion to a document type. Only binding needs it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JsonInput {
    Constructor,
    Value,
    Document,
    Passing,
}

impl Node {
    pub(crate) fn json_argument(
        value: Self,
        format: Option<(usize, Option<Name>)>,
        input: JsonInput,
        start: usize,
        end: usize,
    ) -> Result<Self, &'static str> {
        if format.is_none() {
            return Ok(value);
        }
        Self::json_expression(Options::new(Operation::Parse), None, vec![value])
            .value(input as u64)
            .with_json_format(format)
            .expression(start, end)
    }

    pub fn json_input(&self) -> JsonInput {
        match self.unparenthesized().value {
            v if v == JsonInput::Value as u64 => JsonInput::Value,
            v if v == JsonInput::Document as u64 => JsonInput::Document,
            v if v == JsonInput::Passing as u64 => JsonInput::Passing,
            _ => JsonInput::Constructor,
        }
    }

    pub(crate) fn json_expression(options: Options, target: Option<Self>, args: Vec<Self>) -> Self {
        let ty = Self::new(Kind::Link, target.into_iter().collect());
        let mut node = Self::new(
            Kind::SqlJson,
            vec![ty, Self::new(Kind::CallArguments, args)],
        );
        node.operator = Some(Operator::SqlJson(options));
        node
    }

    /// FORMAT belongs to the input or RETURNING clause, independently
    /// of a JSON_TABLE column's name. Keep its source location on the
    /// target link for binding diagnostics only.
    pub(crate) fn with_json_format(mut self, format: Option<(usize, Option<Name>)>) -> Self {
        let Some((start, name)) = format else {
            return self;
        };
        let Some(Operator::SqlJson(opt)) = &mut self.operator else {
            return self;
        };
        opt.format_json = true;
        let target = &mut self.children[0];
        target.start = start;
        if let Some(name) = name {
            opt.encoding = match name.text.as_str() {
                "utf8" => Encoding::Utf8,
                "utf16" => Encoding::Utf16,
                "utf32" => Encoding::Utf32,
                _ => {
                    target.start = name.start;
                    target.text = name.text.into();
                    Encoding::Invalid
                }
            };
        }
        self
    }

    pub fn json_format_location(&self) -> (usize, &str) {
        let node = self.unparenthesized();
        node.children.first().map_or((node.start, ""), |target| {
            (target.start, target.text.as_str())
        })
    }

    pub fn sql_json(&self) -> Option<(Options, Option<&Self>, &[Self])> {
        let node = self.unparenthesized();
        let Some(Operator::SqlJson(opt)) = node.operator else {
            return None;
        };
        let [target, args, ..] = node.children.as_slice() else {
            return None;
        };
        Some((
            opt,
            (!target.children.is_empty()).then_some(target),
            &args.children,
        ))
    }

    pub(crate) fn json_responses(
        mut opt: Options,
        target: Option<Self>,
        mut args: Vec<Self>,
        responses: Vec<(bool, Behavior, Option<Node>, crate::Span)>,
    ) -> Self {
        let mut clauses = Vec::with_capacity(responses.len());
        for (error, behavior, value, span) in responses {
            if error {
                opt.error = behavior;
            } else {
                opt.empty = behavior;
            }
            args.extend(value);
            clauses.push(
                Self::new(Kind::JsonResponse, vec![])
                    .value(u64::from(error))
                    .at(span.start, span.end),
            );
        }
        let mut node = Self::json_expression(opt, target, args);
        node.children.extend(clauses);
        node
    }

    pub fn json_response_position(&self, error: bool) -> Option<usize> {
        self.unparenthesized()
            .children
            .iter()
            .find(|n| n.kind == Kind::JsonResponse && n.value == u64::from(error))
            .map(|n| n.start)
    }

    /// Aggregate the result of the entire subquery so ORDER BY, LIMIT,
    /// and correlation stay inside it. Strict aggregation drops SQL nulls.
    pub(crate) fn json_array_query(
        query: Self,
        format: Option<(usize, Option<Name>)>,
        target: Option<Self>,
        start: usize,
        end: usize,
    ) -> Result<Self, &'static str> {
        let name = |text: &str| Name {
            text: text.to_owned(),
            quoted: false,
            start,
            end,
        };
        let mut source = Self::table(query, Some(name("json_array_items")))?;
        // Validate the width after binding expands SELECT * and resolves views.
        source
            .children
            .push(Self::new(Kind::JsonArraySource, vec![]).at(start, end));
        source.children.push(Self::new(
            Kind::DerivedColumns,
            vec![Self::name(name("item"))],
        ));
        let column = Self::column(
            vec![name("json_array_items"), name("item")],
            false,
            start,
            end,
        )?;
        let column = Self::json_argument(column, format, JsonInput::Value, start, end)?;
        let binary = target
            .as_ref()
            .is_some_and(|ty| ty.text.as_str() == "jsonb");
        let aggregate = if binary {
            "jsonb_agg_strict"
        } else {
            "json_agg_strict"
        };
        let value =
            Self::named_function(vec![name(aggregate)], None, vec![column], None, start, end)?;
        let subquery = Self::new(
            Kind::Select,
            vec![
                Self::new(Kind::ProjectList, vec![Self::projection(value, None)]),
                Self::new(Kind::FromList, vec![source]),
            ],
        )
        .expression(start, end)?;
        Self::json_expression(Options::new(Operation::ArrayQuery), target, vec![subquery])
            .expression(start, end)
    }

    pub(crate) fn json_variables(vars: Option<Vec<(Node, Node)>>) -> Self {
        match vars {
            None => Self::new(Kind::String, vec![]).text("{}".into()),
            Some(vars) => {
                let args = vars
                    .into_iter()
                    .flat_map(|(value, name)| [name.with_kind(Kind::String), value])
                    .collect();
                Self::named_call(
                    Kind::Function,
                    Self::new(Kind::Ident, vec![]).text("jsonb_build_object".into()),
                    args,
                )
            }
        }
    }

    /// PostgreSQL numbers the ordinary columns at a level before its
    /// NESTED branches, preserving declaration order within each group.
    pub(crate) fn json_columns(mut columns: Vec<Self>) -> Vec<Self> {
        columns.sort_by_key(|n| {
            n.sql_json()
                .is_some_and(|(o, _, _)| o.op == Operation::Nested)
        });
        columns
    }

    pub(crate) fn json_column(name: Name, node: Self) -> Self {
        node.text(name.text).at(name.start, name.end)
    }

    pub fn json_table_inputs(&self) -> Option<(&Self, &[Self], Behavior)> {
        let Some(Operator::SqlJson(opt)) = self.operator else {
            return None;
        };
        if self.kind != Kind::JsonTable {
            return None;
        }
        Some((&self.children[2], &self.children[3].children, opt.error))
    }
}
