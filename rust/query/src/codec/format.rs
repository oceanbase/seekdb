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

//! Keep the JSON entry points concrete so each payload type shares one
//! codec across all catalog implementations.
//!
//! serde_json limits depth on read only. Apply the same limit while
//! writing so that a successfully stored definition can always be read.

use super::{Expr, Query, RoutineBody};
use serde::Serialize;
use serde_json::ser::{Formatter, Serializer};
use std::io::{self, Write};

pub(super) fn read_query(data: &[u8]) -> serde_json::Result<Query<'static>> {
    serde_json::from_slice(data)
}

pub(super) fn write_query(header: &[u8], query: &Query<'_>) -> serde_json::Result<Vec<u8>> {
    write(header, query)
}

pub(super) fn read_expression(data: &[u8]) -> serde_json::Result<Expr> {
    serde_json::from_slice(data)
}

pub(super) fn write_expression(header: &[u8], expr: &Expr) -> serde_json::Result<Vec<u8>> {
    write(header, expr)
}

pub(super) fn read_expressions(data: &[u8]) -> serde_json::Result<Vec<Expr>> {
    serde_json::from_slice(data)
}

pub(super) fn write_expressions(header: &[u8], exprs: &[Expr]) -> serde_json::Result<Vec<u8>> {
    write(header, exprs)
}

pub(super) fn read_body(data: &[u8]) -> serde_json::Result<RoutineBody> {
    serde_json::from_slice(data)
}

pub(super) fn write_body(header: &[u8], body: &RoutineBody) -> serde_json::Result<Vec<u8>> {
    write(header, body)
}

fn write(header: &[u8], tree: &(impl Serialize + ?Sized)) -> serde_json::Result<Vec<u8>> {
    let mut bytes = header.to_vec();
    tree.serialize(&mut Serializer::with_formatter(&mut bytes, Bounded { depth: 0 }))?;
    Ok(bytes)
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
