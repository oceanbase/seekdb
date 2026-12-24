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

//! Session inputs that affect parsing and binding.

use binding::BindingContext;
use charset::TextCollation;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CollapseLimits {
    pub from: usize,
    pub join: usize,
    pub geqo_threshold: Option<usize>,
}

impl Default for CollapseLimits {
    fn default() -> Self { Self { from: 8, join: 8, geqo_threshold: Some(12) } }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CompileSettings {
    pub explain_write: Option<parser::query::PgExplainOptions>,
    pub index_scan: bool,
    pub index_only_scan: bool,
    pub bitmap_scan: bool,
    pub sequential_scan: bool,
    pub joins: optimizer::physical_planner::JoinMethods,
    pub collapse: CollapseLimits,
    pub parallel_scan: bool,
    pub standard_conforming_strings: bool,
    pub connection_collation: TextCollation,
    pub has_zone_history: bool,
    pub date_order: crate::temporal::DateOrder,
}

impl Default for CompileSettings {
    fn default() -> Self {
        Self {
            explain_write: None,
            index_scan: true,
            index_only_scan: true,
            bitmap_scan: true,
            sequential_scan: true,
            joins: optimizer::physical_planner::JoinMethods::default(),
            collapse: CollapseLimits::default(),
            parallel_scan: true,
            standard_conforming_strings: true,
            connection_collation: TextCollation::DEFAULT,
            has_zone_history: false,
            date_order: crate::temporal::DateOrder::Mdy,
        }
    }
}

impl CompileSettings {
    pub fn same_plan_inputs(self, previous: Self) -> bool {
        self.index_scan == previous.index_scan && self.index_only_scan == previous.index_only_scan
            && self.bitmap_scan == previous.bitmap_scan && self.sequential_scan == previous.sequential_scan
            && self.parallel_scan == previous.parallel_scan
            && self.joins == previous.joins && self.collapse == previous.collapse
            && self.has_zone_history == previous.has_zone_history
            && self.date_order == previous.date_order && self.connection_collation == previous.connection_collation
            && self.standard_conforming_strings == previous.standard_conforming_strings
    }

    pub(crate) fn binding(self, schema: &[u8], parallel: bool) -> BindingContext<'_> {
        let mut context = BindingContext::for_session(schema, parallel);
        context.no_backslash_escapes = self.standard_conforming_strings;
        context.connection_collation = self.connection_collation;
        context.cast_default_collation = context.connection_collation;


        context.temporal_converter = Some(crate::temporal::converter(self.date_order, self.has_zone_history));
        context
    }
}
