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

//! Optional sparse-read index, built only from a verified whole macroblock.
use crate::{macro_block, Result};
use storage_io::{BlockObject, IndexCharge, VerifiedSpan};

pub(super) const INDEX_BUDGET: usize = 4 << 20;
struct Child {
    end: Box<[u8]>,
    span: VerifiedSpan,
}
pub(super) struct Directory {
    children: Box<[Child]>,
    _charge: IndexCharge,
}
impl Directory {
    pub fn build(
        object: &BlockObject,
        data: &[u8],
        block: &macro_block::Block<'_>,
    ) -> Result<Option<Box<Self>>> {
        let count = block.microblock_count();
        if count < 2 || data.len() <= 4096 {
            return Ok(None);
        }
        let mut bytes = size_of::<Self>() + count * size_of::<Child>();
        for i in 0..count {
            bytes += block.child_end(i)?.len();
        }
        let Some(charge) = object.charge_index(bytes, INDEX_BUDGET) else {
            return Ok(None);
        };
        let mut children = Vec::with_capacity(count);
        for i in 0..count {
            let (a, b) = block.child_range(i)?;
            let Some(span) = object.span(a, &data[a..b]) else {
                return Ok(None);
            };
            children.push(Child {
                end: block.child_end(i)?.into(),
                span,
            });
        }
        Ok(Some(Box::new(Self {
            children: children.into_boxed_slice(),
            _charge: charge,
        })))
    }
    pub fn read(&self, object: &BlockObject, lo: &[u8], hi: &[u8]) -> Result<Option<Vec<u8>>> {
        let i = self.children.partition_point(|c| c.end.as_ref() < lo);
        let Some(child) = self.children.get(i) else {
            return Ok(None);
        };
        if hi >= child.end.as_ref() {
            return Ok(None);
        }
        Ok(Some(object.read_span(&child.span)?))
    }
}
