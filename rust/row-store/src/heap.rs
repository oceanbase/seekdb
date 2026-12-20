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


/// Logical PostgreSQL heap layout shared by size accounting and tuple placement.
#[derive(Default)]
pub struct HeapPages {
    pages: u64,
    free: usize,
}

impl HeapPages {
    pub fn is_single_page(&self) -> bool {
        self.pages == 1
    }

    pub fn bytes(&self) -> u64 {
        self.pages * 8192
    }

    /// Return the block on which the new tuple starts.
    pub fn place(&mut self, size: usize, fillfactor: usize) -> u64 {
        const BLOCK: usize = 8192;
        const PAGE_HEADER: usize = 24;
        const ITEM: usize = 4;
        const MAX_TUPLE: usize = BLOCK - PAGE_HEADER - ITEM;
        const NEAR_EMPTY: usize = MAX_TUPLE - ((BLOCK - PAGE_HEADER) / (24 + ITEM) / 8) * ITEM;
        let reserve = BLOCK * (100 - fillfactor.min(100)) / 100;
        // Allow a large tuple to consume the reserve on a nearly empty page.
        let needed = (size + reserve).min(NEAR_EMPTY).max(size);
        if self.free < needed + ITEM {
            let first = self.pages;
            let added = (size + ITEM).div_ceil(BLOCK - PAGE_HEADER);
            self.pages += added as u64;
            self.free = (BLOCK - PAGE_HEADER) * added - size - ITEM;
            first
        } else {
            self.free -= size + ITEM;
            self.pages - 1
        }
    }
}
