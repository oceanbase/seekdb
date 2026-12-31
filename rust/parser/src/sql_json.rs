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
use sql_types::postgres::sql_json::{Behavior, Operation, Options, Wrapper};

impl Node {
    pub(crate) fn json_expression(options: Options, target: Option<Self>, args: Vec<Self>) -> Self {
        let ty = Self::new(Kind::Link, target.into_iter().collect());
        let mut node = Self::new(
            Kind::SqlJson,
            vec![ty, Self::new(Kind::CallArguments, args)],
        );
        node.operator = Some(Operator::SqlJson(options));
        node
    }

    pub fn sql_json(&self) -> Option<(Options, Option<&Self>, &[Self])> {
        let node = self.unparenthesized();
        let Some(Operator::SqlJson(opt)) = node.operator else {
            return None;
        };
        let [target, args] = node.children.as_slice() else {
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
        responses: Vec<(bool, Behavior, Option<Node>)>,
    ) -> Result<Self, &'static str> {
        if opt.omit_quotes && opt.wrapper != Wrapper::Without {
            return Err("OMIT QUOTES cannot be specified with an array wrapper");
        }
        let mut defaults = [None, None];
        for (error, behavior, value) in responses {
            if !error && opt.error != Behavior::Implicit {
                return Err("ON EMPTY must precede ON ERROR");
            }
            let valid = match opt.op {
                Operation::Exists => {
                    error
                        && matches!(
                            behavior,
                            Behavior::True | Behavior::False | Behavior::Unknown | Behavior::Error
                        )
                }
                _ => match behavior {
                    Behavior::EmptyArray | Behavior::EmptyObject => {
                        opt.column || opt.op == Operation::Query
                    }
                    Behavior::Null | Behavior::Error | Behavior::Default => true,
                    _ => false,
                },
            };
            if !valid {
                return Err("invalid SQL/JSON behavior");
            }
            let slot = if error {
                &mut opt.error
            } else {
                &mut opt.empty
            };
            if *slot != Behavior::Implicit {
                return Err("duplicate SQL/JSON response clause");
            }
            *slot = behavior;
            defaults[usize::from(error)] = value;
        }
        args.extend(defaults.into_iter().flatten());
        Ok(Self::json_expression(opt, target, args))
    }

    /// Aggregate the result of the entire subquery so ORDER BY, LIMIT,
    /// and correlation stay inside it. Strict aggregation drops SQL nulls.
    pub(crate) fn json_array_query(
        query: Self,
        target: Option<Self>,
        start: usize,
        end: usize,
    ) -> Result<Self, &'static str> {
        if crate::query::query_projection(&query).len() > 1 {
            return Err("JSON_ARRAY subquery must return one column");
        }
        let name = |text: &str| Name {
            text: text.to_owned(),
            quoted: false,
            start,
            end,
        };
        let mut source = Self::table(query, Some(name("json_array_items")))?;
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

    pub(crate) fn json_column(name: String, mut node: Self) -> Self {
        node.text = name.into();
        node
    }

    pub fn json_table_inputs(&self) -> Option<(&Self, &[Self], bool)> {
        if self.kind != Kind::JsonTable {
            return None;
        }
        Some((
            &self.children[2],
            &self.children[3].children,
            self.value != 0,
        ))
    }
}
