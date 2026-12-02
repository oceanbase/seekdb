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

use sql_parser::{Node, PartitionKind, PartitionSyntax};

#[derive(Clone, Copy)]
pub enum CountError {
    MissingElements,
    Mismatch,
    Zero,
    Limit,
}

#[derive(Clone, Copy)]
pub enum SubpartitionLayout {
    None,
    ExplicitTemplate,
    InferredTemplate,
    Individual,
}

pub struct PartitionLevel<'a> {
    pub syntax: PartitionSyntax<'a>,
    pub count: Result<i64, CountError>,
    pub individual_hash_count: i64,
}

pub struct PartitionDefinition<'a> {
    pub primary: PartitionLevel<'a>,
    pub secondary: Option<PartitionLevel<'a>>,
    pub subpartition_layout: SubpartitionLayout,
    pub max_count: i64,
}

fn is_hash_like(kind: PartitionKind) -> bool {
    matches!(kind, PartitionKind::Hash | PartitionKind::Key)
}

impl<'a> PartitionLevel<'a> {
    fn bind(syntax: PartitionSyntax<'a>, limit: i64) -> Self {
        let explicit = syntax.elements.len() as i64;
        let specified = syntax.count.map(|count| count as i64);
        let hash = is_hash_like(syntax.kind);
        let count = if !hash && explicit == 0 {
            Err(CountError::MissingElements)
        } else if explicit != 0 && specified.is_some_and(|count| count != explicit) {
            Err(CountError::Mismatch)
        } else if hash {
            // Named partitions establish their physical count during schema construction.
            let count = specified.unwrap_or(1);
            if count <= 0 {
                Err(CountError::Zero)
            } else if count > limit {
                Err(CountError::Limit)
            } else {
                Ok(count)
            }
        } else {
            Ok(explicit)
        };
        Self { syntax, count, individual_hash_count: specified.unwrap_or(1) }
    }
}

impl<'a> PartitionDefinition<'a> {
    pub fn bind(node: &'a Node, max_count: i64) -> Option<Self> {
        let primary = node.partition()?;
        let secondary = primary.subpartition.and_then(Node::partition);
        let subpartition_layout = match &secondary {
            None => SubpartitionLayout::None,
            Some(secondary) if secondary.template => SubpartitionLayout::ExplicitTemplate,
            Some(secondary) if is_hash_like(secondary.kind)
                && !primary.elements.iter().any(Node::has_individual_subpartitions) =>
            {
                SubpartitionLayout::InferredTemplate
            }
            Some(_) => SubpartitionLayout::Individual,
        };
        Some(Self {
            primary: PartitionLevel::bind(primary, max_count),
            secondary: secondary.map(|syntax| PartitionLevel::bind(syntax, max_count)),
            subpartition_layout,
            max_count,
        })
    }
}
