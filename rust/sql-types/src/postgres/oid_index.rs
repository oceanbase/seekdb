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

use super::Oid;

// The built-in OID space has large gaps. Keep only occupied pages, with
// one byte per directory entry and one u16 per slot in an occupied page.
const PAGE_SIZE: usize = 32;
const DIRECTORY_SIZE: usize = (Oid::FIRST_USER.0 as usize).div_ceil(PAGE_SIZE);

pub(super) struct OidIndex<const PAGES: usize> {
    directory: [u8; DIRECTORY_SIZE],
    slots: [[u16; PAGE_SIZE]; PAGES],
}

pub(super) const fn page_count(ids: &[Oid]) -> usize {
    let mut occupied = [false; DIRECTORY_SIZE];
    let mut count = 0;
    let mut i = 0;
    while i < ids.len() {
        let oid = ids[i].0;
        assert!(oid != 0 && oid < Oid::FIRST_USER.0, "invalid built-in OID");
        let page = oid as usize / PAGE_SIZE;
        if !occupied[page] {
            occupied[page] = true;
            count += 1;
        }
        i += 1;
    }
    count
}

impl<const PAGES: usize> OidIndex<PAGES> {
    pub(super) const fn new(ids: &[Oid]) -> Self {
        assert!(PAGES <= u8::MAX as usize && ids.len() <= u16::MAX as usize);
        let mut index = Self {
            directory: [u8::MAX; DIRECTORY_SIZE],
            slots: [[u16::MAX; PAGE_SIZE]; PAGES],
        };
        let mut next = 0;
        let mut i = 0;
        while i < ids.len() {
            let oid = ids[i].0 as usize;
            let page = oid / PAGE_SIZE;
            if index.directory[page] == u8::MAX {
                index.directory[page] = next;
                next += 1;
            }
            let block = index.directory[page] as usize;
            let slot = oid % PAGE_SIZE;
            assert!(
                index.slots[block][slot] == u16::MAX,
                "duplicate built-in OID"
            );
            index.slots[block][slot] = i as u16;
            i += 1;
        }
        index
    }

    pub(super) const fn get(&self, oid: Oid) -> Option<usize> {
        if oid.0 >= Oid::FIRST_USER.0 {
            return None;
        }
        let oid = oid.0 as usize;
        let block = self.directory[oid / PAGE_SIZE];
        if block == u8::MAX {
            return None;
        }
        match self.slots[block as usize][oid % PAGE_SIZE] {
            u16::MAX => None,
            i => Some(i as usize),
        }
    }
}
