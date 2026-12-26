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

//! Borrow operator shapes without traversing filters, samples or bindings.
//! Only the calling rewrite knows which wrappers it can preserve.

use physical_plan::{Operator as Node, PrimaryKeySelection, PrimaryScan, ScanAccess};

/// A serial scan of the entire table, with no range or point selection.
pub(super) fn full_scan<T, I>(node: &Node<T, I>) -> Option<&T> {
    match node {
        Node::Scan {
            table,
            access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
        } => Some(table),
        _ => None,
    }
}
