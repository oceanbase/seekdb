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

use std::cell::RefCell;

use binding::{catalog::CatalogSnapshot, ParameterFacts, ParameterLookup, ProjectionTemplate};
use catalog_metadata::{RelationLookup, TableName};
use parser::Node;

pub(crate) struct Snapshot<F> {
    lookup: RefCell<F>,
    parameters: bool,
}

impl<F> Snapshot<F> {
    pub(crate) fn new(lookup: F, parameters: bool) -> Self {
        Self { lookup: RefCell::new(lookup), parameters }
    }
}

impl<F, E> CatalogSnapshot for Snapshot<F>
where
    F: FnMut(&TableName<'_>) -> Result<RelationLookup, E>,
{
    type Error = E;

    fn read_tables(&self, names: &[TableName<'_>]) -> Vec<Result<RelationLookup, E>> {
        let mut lookup = self.lookup.borrow_mut();
        names.iter().map(&mut *lookup).collect()
    }
}

impl<F> ParameterFacts for Snapshot<F> {
    fn parameter(&self, _: usize) -> ParameterLookup {
        if self.parameters { ParameterLookup::Prepare } else { ParameterLookup::Missing }
    }
    fn projection_template(&self, _: &Node) -> Option<ProjectionTemplate> { None }
}
