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

use sql_parser::{Node, NodeKind};

#[derive(Default)]
pub struct SelectOptions {
    pub distinct: bool,
    pub straight_join: bool,
    pub calc_found_rows: bool,
}

#[derive(Debug)]
pub enum SelectOptionError {
    ConflictingQuantifiers,
    MisplacedFoundRows,
}

pub fn bind_select_options(
    syntax: &[Node],
    allow_found_rows: bool,
) -> Result<SelectOptions, SelectOptionError> {
    let mut options = SelectOptions::default();
    let mut all = false;
    for node in syntax {
        match node.kind() {
            NodeKind::Distinct => options.distinct = true,
            NodeKind::All => all = true,
            NodeKind::StraightJoin => options.straight_join = true,
            NodeKind::FoundRows if allow_found_rows && !options.calc_found_rows => {
                options.calc_found_rows = true;
            }
            NodeKind::FoundRows => return Err(SelectOptionError::MisplacedFoundRows),
            _ => (),
        }
    }
    if all && options.distinct {
        return Err(SelectOptionError::ConflictingQuantifiers);
    }
    Ok(options)
}
