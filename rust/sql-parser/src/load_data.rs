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

use crate::{
    bridge::ffi::{
        LoadDataDefinition, LoadDuplicate, LoadFormatKind, LoadLocation,
    },
    node::{Kind, Node},
    query::{assignment_target, assignment_value, child, list},
};

pub(crate) struct LoadData {
    pub table: Node,
    pub filename: Node,
    pub local: bool,
    pub duplicate: LoadDuplicate,
    pub compression: Option<Node>,
    pub charset: Option<Node>,
    pub ignore_rows: Option<Node>,
    pub formats: Vec<Node>,
    pub fields: Vec<Node>,
    pub assignments: Vec<Node>,
    pub partitions: Vec<Node>,
    pub hints: Vec<Node>,
}

impl LoadData {
    pub fn into_node(self) -> Node {
        let mut children = vec![self.table, Node::new(Kind::LoadFile, vec![self.filename])];
        if self.local {
            children.push(Node::new(Kind::LoadLocal, vec![]));
        }
        match self.duplicate {
            LoadDuplicate::Ignore => children.push(Node::new(Kind::Ignore, vec![])),
            LoadDuplicate::Replace => children.push(Node::new(Kind::Replace, vec![])),
            _ => {}
        }
        for (kind, value) in [
            (Kind::LoadCompression, self.compression),
            (Kind::LoadCharset, self.charset),
            (Kind::LoadIgnoreRows, self.ignore_rows),
        ] {
            if let Some(value) = value {
                children.push(Node::new(kind, vec![value]));
            }
        }
        for (kind, values) in [
            (Kind::LoadFormats, self.formats),
            (Kind::LoadFields, self.fields),
            (Kind::AssignList, self.assignments),
            (Kind::LoadPartitions, self.partitions),
            (Kind::Hints, self.hints),
        ] {
            if !values.is_empty() {
                children.push(Node::new(kind, values));
            }
        }
        Node::new(Kind::LoadData, children)
    }
}

pub struct LoadSource<'a> {
    pub filename: &'a [u8],
    pub local: bool,
    pub duplicate: LoadDuplicate,
    pub skip: Option<&'a Node>,
}

pub enum LoadHint<'sql> {
    Timeout(i64),
    LogLevel(&'sql [u8]),
    BatchSize(i64, Option<&'sql [u8]>),
    Parallel(i64),
    GatherStatistics(bool),
    Ignored,
    Unused(Kind),
}

impl Node {
    pub fn load_source(&self) -> Option<LoadSource<'_>> {
        (self.kind == Kind::LoadData).then(|| LoadSource {
            filename: child(self, Kind::LoadFile).unwrap().children[0].as_text(),
            local: child(self, Kind::LoadLocal).is_some(),
            duplicate: if child(self, Kind::Ignore).is_some() {
                LoadDuplicate::Ignore
            } else if child(self, Kind::Replace).is_some() {
                LoadDuplicate::Replace
            } else {
                LoadDuplicate::Stop
            },
            skip: child(self, Kind::LoadIgnoreRows).map(|rows| &rows.children[0]),
        })
    }

    pub fn load_format_options(&self) -> Option<impl Iterator<Item = LoadFormatOption<'_>>> {
        (self.kind == Kind::LoadData).then(|| list(self, Kind::LoadFormats).iter().map(load_format_option))
    }

    pub fn load_partitions(&self) -> Option<&[Node]> {
        (self.kind == Kind::LoadData).then(|| list(self, Kind::LoadPartitions))
    }

    pub fn load_hints(&self) -> Option<&[Node]> {
        (self.kind == Kind::LoadData).then(|| list(self, Kind::Hints))
    }

    pub fn load_hint(&self) -> LoadHint<'_> {
        use crate::query::{hint_log_level, hint_parallel_degree, hint_parallel_policy, hint_timeout};
        let signed = |n: &Node| (n.kind == Kind::Int).then_some(n.value as i64);
        match self.kind {
            Kind::QueryTimeout => signed(hint_timeout(self)).map_or(LoadHint::Ignored, LoadHint::Timeout),
            Kind::LogLevel => LoadHint::LogLevel(hint_log_level(self)),
            Kind::LoadBatchSize => signed(crate::query::hint_load_batch_size(self)).map_or(LoadHint::Ignored, |size| {
                LoadHint::BatchSize(size, self.children.get(1).map(Node::as_text))
            }),
            Kind::Parallel if hint_parallel_policy(self) == crate::ParallelPolicy::Explicit => {
                signed(hint_parallel_degree(self)).map_or(LoadHint::Ignored, LoadHint::Parallel)
            }
            Kind::Parallel => LoadHint::Ignored,
            Kind::GatherStatistics => LoadHint::GatherStatistics(true),
            Kind::NoGatherStatistics => LoadHint::GatherStatistics(false),
            kind => LoadHint::Unused(kind),
        }
    }

    pub fn load_data_input_fields(&self) -> Option<&[Node]> {
        (self.kind == Kind::LoadData).then(|| list(self, Kind::LoadFields))
    }

    pub fn load_data_assignments(&self) -> Option<impl ExactSizeIterator<Item = (&Node, &Node)>> {
        (self.kind == Kind::LoadData).then(|| {
            list(self, Kind::AssignList).iter().map(|assignment| {
                (assignment_target(assignment), assignment_value(assignment))
            })
        })
    }
}

pub(crate) fn load_data_definition(node: &Node) -> LoadDataDefinition<'_> {
    let filename = &child(node, Kind::LoadFile).unwrap().children[0];
    let compression = child(node, Kind::LoadCompression).map(|n| &n.children[0]);
    let charset = child(node, Kind::LoadCharset).map(|n| &n.children[0]);
    LoadDataDefinition {
        table: child(node, Kind::Relation).unwrap(),
        location: if child(node, Kind::LoadLocal).is_some() {
            LoadLocation::Client
        } else {
            LoadLocation::Server
        },
        has_compression: compression.is_some(),
        compression: compression.map_or(&[][..], |n| n.text.as_bytes()),
        default_charset: charset.is_none_or(|n| n.kind == Kind::Default),
        charset: charset.map_or(&[][..], |n| n.text.as_bytes()),
        input_fields: node.load_data_input_fields().unwrap(),
        assignments: list(node, Kind::AssignList),
        partitions: node.load_partitions().unwrap(),
        hints: node.load_hints().unwrap(),
        contains_sensitive_data: filename
            .text
            .as_bytes()
            .windows(9)
            .any(|part| part.eq_ignore_ascii_case(b"access_id")),
    }
}

pub struct LoadFormatOption<'a> {
    pub kind: LoadFormatKind,
    pub value: &'a Node,
}

pub fn load_format_option(node: &Node) -> LoadFormatOption<'_> {
    LoadFormatOption {
        kind: match node.kind {
            Kind::LoadFieldTerminated => LoadFormatKind::FieldTerminated,
            Kind::LoadEnclosed => LoadFormatKind::Enclosed,
            Kind::LoadOptionallyEnclosed => LoadFormatKind::OptionallyEnclosed,
            Kind::LoadEscaped => LoadFormatKind::Escaped,
            Kind::LoadLineStarting => LoadFormatKind::LineStarting,
            Kind::LoadLineTerminated => LoadFormatKind::LineTerminated,
            _ => unreachable!(),
        },
        value: &node.children[0],
    }
}
