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

use crate::scalar_table_option::{self, Binding};
use sql_parser::{IndexParserProperty, Node, NodeKind, Span, VectorIndexParameter};

pub(crate) enum IndexOption<'a> {
    Scalar(Binding<'a>),
    ValidateTarget,
    Storing(Vec<&'a [u8]>),
    ParserName(&'a [u8]),
    ParserProperties(Vec<IndexParserProperty<'a>>),
    Vector {
        parameters: Vec<VectorIndexParameter<'a>>,
        spelling: Span,
    },
    Visibility {
        visible: bool,
    },
    HashMethod,
}

#[derive(Default)]
pub(crate) struct IndexOptions<'a> {
    pub present: bool,
    pub has_vector_parameters: bool,
    pub entries: Vec<IndexOption<'a>>,
}

impl<'a> IndexOptions<'a> {
    pub(crate) fn bind(syntax: &'a [Node], validate_scope_target: bool) -> Self {
        let mut result = Self {
            present: !syntax.is_empty(),
            has_vector_parameters: false,
            entries: Vec::with_capacity(syntax.len()),
        };
        for option in syntax {
            let bound = match option.kind() {
                NodeKind::IndexScope if !validate_scope_target => continue,
                // ALTER preserves the scope option's place in target validation.
                NodeKind::IndexScope => IndexOption::ValidateTarget,
                NodeKind::StoringColumns => {
                    IndexOption::Storing(option.index_storing_names().collect())
                }
                NodeKind::ParserName => IndexOption::ParserName(option.index_parser_name()),
                NodeKind::ParserProperties => {
                    IndexOption::ParserProperties(option.index_parser_properties().collect())
                }
                NodeKind::VectorParameters => {
                    result.has_vector_parameters = true;
                    IndexOption::Vector {
                        parameters: option.index_vector_parameters().collect(),
                        spelling: option.span(),
                    }
                }
                NodeKind::IndexVisibility => IndexOption::Visibility {
                    visible: option.index_visible(),
                },
                NodeKind::UsingHash => IndexOption::HashMethod,
                _ => IndexOption::Scalar(scalar_table_option::bind_shared(option)),
            };
            result.entries.push(bound);
        }
        result
    }
}
