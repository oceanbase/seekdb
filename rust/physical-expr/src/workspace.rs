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

//! The operator reuses allocations across batches. Only a live evaluation
//! guard can retain argument vectors, slices or shared results.

use crate::{ExpressionGroup, WorkspaceLayout};
use column_batch::{RowSet, Vector};
use sql_types::SqlType;
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
};

pub(super) struct Shared {
    pub rows: RowSet,
    pub declaration: SqlType,
    pub vector: Vector,
}

#[derive(Default)]
pub(super) struct Memo {
    pub entries: RefCell<Vec<Option<Shared>>>,
    // Expanding projections may use just a handful of a wide plan's
    // slots at each position. Clear only those touched by this frame.
    pub touched: RefCell<Vec<usize>>,
}

impl Memo {
    fn new(slots: usize) -> Self {
        Self {
            entries: RefCell::new((0..slots).map(|_| None).collect()),
            touched: RefCell::new(Vec::with_capacity(slots)),
        }
    }

    pub fn clear(&self) {
        let mut entries = self.entries.borrow_mut();
        for index in self.touched.borrow_mut().drain(..) {
            entries[index] = None;
        }
    }
}

#[derive(Default)]
pub struct ExpressionWorkspace {
    pub(super) arguments: Vec<RefCell<Vec<Vector>>>,
    pub(super) shared: Memo,
    // A wide intermediate can be computed in a nested, one-position domain
    // without evicting a sibling's still-live full-domain result.
    pub(super) nested: Memo,
    pub(super) slices: RefCell<HashMap<usize, Vector>>,
    pub(super) active: Cell<bool>,
}

impl WorkspaceLayout {
    pub fn workspace(&self, memo_slots: usize) -> ExpressionWorkspace {
        ExpressionWorkspace {
            arguments: self
                .arities()
                .iter()
                .map(|&arity| RefCell::new(Vec::with_capacity(arity)))
                .collect(),
            shared: Memo::new(memo_slots),
            nested: Memo::new(memo_slots),
            ..ExpressionWorkspace::default()
        }
    }
}

impl ExpressionGroup {
    pub fn workspace(&self) -> ExpressionWorkspace {
        self.layout().workspace(0)
    }
}

impl ExpressionWorkspace {
    /// VALUES evaluates one group at a time. Reserve each site once for its widest row.
    pub fn for_groups<'a>(groups: impl Iterator<Item = &'a ExpressionGroup>) -> Self {
        let mut layout = WorkspaceLayout::default();
        for group in groups {
            layout.include(group.layout());
        }
        layout.workspace(0)
    }
}
