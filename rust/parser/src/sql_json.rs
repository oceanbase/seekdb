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
use crate::node::{Kind, Node, Operator};
use sql_types::postgres::sql_json::{Behavior, Options};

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
        let mut defaults = [None, None];
        for (error, behavior, value) in responses {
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
