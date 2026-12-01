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

#[derive(Clone, Copy)]
pub struct TableName<'a> {
    pub database: &'a [u8],
    pub name: &'a [u8],
}

pub enum RelationLookup {
    Table(Table),
    Missing,
    Unsupported,
}

pub trait CatalogSnapshot {
    type Error;

    fn read_table(&mut self, name: TableName<'_>) -> Result<RelationLookup, Self::Error>;
}

pub struct Table {
    pub id: u64,
    pub version: i64,
    pub columns: Vec<Column>,
}

pub struct Column {
    pub id: u64,
    pub name: Vec<u8>,
    pub star_visible: bool,
    pub ty: ColumnType,
}

#[derive(Clone, Copy)]
pub struct ColumnType {
    pub integer: IntegerType,
    pub nullable: bool,
    pub precision: i16,
}

#[derive(Clone, Copy)]
pub enum IntegerType {
    Signed8,
    Signed16,
    Signed24,
    Signed32,
    Signed64,
    Unsigned8,
    Unsigned16,
    Unsigned24,
    Unsigned32,
    Unsigned64,
}
