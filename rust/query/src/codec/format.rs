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

//! serde_json limits depth on read only. Apply the same limit while
//! writing so that a successfully stored definition can always be read.
use serde::Serialize;
use serde_json::ser::{Formatter, Serializer};
use std::io::{self, Write};

pub(super) fn write(
    bytes: &mut Vec<u8>,
    tree: &(impl Serialize + ?Sized),
) -> serde_json::Result<()> {
    tree.serialize(&mut Serializer::with_formatter(bytes, Bounded { depth: 0 }))
}

struct Bounded {
    depth: usize,
}

impl Bounded {
    fn descend(&mut self) -> io::Result<()> {
        self.depth += 1;
        if self.depth >= 128 {
            return Err(io::Error::other(
                "query definition exceeds JSON depth limit",
            ));
        }
        Ok(())
    }
}

impl Formatter for Bounded {
    fn begin_array<W: Write + ?Sized>(&mut self, writer: &mut W) -> io::Result<()> {
        self.descend()?;
        writer.write_all(b"[")
    }

    fn end_array<W: Write + ?Sized>(&mut self, writer: &mut W) -> io::Result<()> {
        self.depth -= 1;
        writer.write_all(b"]")
    }

    fn begin_object<W: Write + ?Sized>(&mut self, writer: &mut W) -> io::Result<()> {
        self.descend()?;
        writer.write_all(b"{")
    }

    fn end_object<W: Write + ?Sized>(&mut self, writer: &mut W) -> io::Result<()> {
        self.depth -= 1;
        writer.write_all(b"}")
    }
}
