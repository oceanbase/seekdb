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

//! Out-of-row fields use an eight-byte reference in the checksummed
//! microblock. The low word indexes the table's immutable object list.
//! The upper word is zero for raw data, or a two-bit codec and a 30-bit
//! logical length. Projection can skip an object without opening it.

use super::{
    micro_block::Error, object_size, read_object, Compression, Result, Sstable, Writer,
    MAX_STORED_VALUE_BYTES,
};
use crate::io::BlockError;

const CODEC_SHIFT: u32 = 30;
const LENGTH_MASK: u32 = (1 << CODEC_SHIFT) - 1;
const _: () = assert!(MAX_STORED_VALUE_BYTES <= LENGTH_MASK as usize);
// Bound temporary storage per field even for incompressible documents.
const MAX_FRAME: usize = 256 * 1024;

pub(super) struct Overflow {
    ordinal: u32,
    length: u32,
    codec: Compression,
}

impl Overflow {
    pub(super) fn write(
        table: &mut Writer<'_>,
        bytes: &[u8],
        codec: Compression,
    ) -> Result<[u8; 8]> {
        let mut frame = Vec::new();
        let mut metadata = 0;
        let mut payload = bytes;
        if !matches!(codec, Compression::Off) && bytes.len() >= 4096 {
            // Require the same minimum savings as microblock compression.
            let limit = MAX_FRAME.min(bytes.len() * 7 / 8);
            frame.try_reserve_exact(limit).map_err(BlockError::Memory)?;
            frame.resize(limit, 0);
            if let Some(size) = codec.compress(bytes, &mut frame) {
                payload = &frame[..size];
                metadata = ((codec as u32) << CODEC_SHIFT) | bytes.len() as u32;
            }
        }
        let ordinal = table.write_overflow(payload)?;
        Ok((u64::from(ordinal) | (u64::from(metadata) << 32)).to_le_bytes())
    }

    pub(super) fn parse(table: &Sstable, bytes: &[u8]) -> Result<Self> {
        let raw = u64::from_le_bytes(bytes.try_into().map_err(|_| Error::InvalidData)?);
        let ordinal = raw as u32;
        let object = table
            .overflow
            .get(ordinal as usize)
            .ok_or(Error::InvalidData)?;
        let stored = object_size(object)?;
        let metadata = (raw >> 32) as u32;
        let (codec, length) = if metadata == 0 {
            (Compression::Off, stored as u32)
        } else {
            let length = metadata & LENGTH_MASK;
            if length as usize > MAX_STORED_VALUE_BYTES
                || stored > MAX_FRAME
                || stored >= length as usize
            {
                return Err(Error::InvalidData.into());
            }
            (
                Compression::from_tag((metadata >> CODEC_SHIFT) as u8)?,
                length,
            )
        };
        Ok(Self {
            ordinal,
            length,
            codec,
        })
    }

    pub(super) fn len(&self) -> usize {
        self.length as usize
    }

    pub(super) fn read_into(&self, table: &Sstable, output: &mut [u8]) -> Result<()> {
        let object = &table.overflow[self.ordinal as usize];
        if matches!(self.codec, Compression::Off) {
            object.read_at(0, output)?;
        } else {
            let frame = read_object(object)?;
            self.codec.expand_into(&frame, output)?;
        }
        Ok(())
    }

    /// Opaque values and deletion images have no column codec.
    pub(super) fn read_raw(&self, table: &Sstable) -> Result<Vec<u8>> {
        if !matches!(self.codec, Compression::Off) {
            return Err(Error::InvalidData.into());
        }
        read_object(&table.overflow[self.ordinal as usize])
    }
}
