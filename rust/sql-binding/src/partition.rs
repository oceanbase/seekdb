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

use std::collections::HashSet;

use sql_parser::Node;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct PartitionSelection {
    pub names: Vec<Vec<u8>>,
    pub ids: Vec<u64>,
}

impl PartitionSelection {
    /// Each catalog lookup returns the selected partition's physical leaf IDs in schema order.
    pub fn bind<E>(
        nodes: &[Node],
        fold: impl Fn(&[u8]) -> Vec<u8>,
        mut lookup: impl FnMut(&[u8]) -> Result<Vec<u64>, E>,
    ) -> Result<Self, (Vec<u8>, E)> {
        let mut selection = Self::default();
        let mut seen = HashSet::new();
        for node in nodes {
            let name = fold(node.as_text());
            match lookup(&name) {
                Ok(ids) => selection.ids.extend(ids.into_iter().filter(|id| seen.insert(*id))),
                Err(error) => return Err((name, error)),
            }
            selection.names.push(name);
        }
        Ok(selection)
    }
}
