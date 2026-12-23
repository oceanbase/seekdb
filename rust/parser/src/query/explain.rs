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

//! Normalize PostgreSQL EXPLAIN options before dispatching by statement.
//! Only a requested EXPLAIN carries this state, in its format node.
use super::{ExplainFormat, Kind, Node};

#[derive(Clone, Copy)]
pub(crate) enum Setting {
    Analyze,
    Verbose,
    Costs,
    Timing,
    Summary,
    Buffers,
    Json,
}

impl Setting {
    fn mask(self) -> u64 {
        1 << (self as u32)
    }

    pub(crate) fn format(options: Vec<(Self, bool)>) -> Node {
        let mut bits = 0;
        // Preserve explicit OFF separately from the option being absent.
        // PostgreSQL processes repeated settings from left to right.
        for (setting, on) in options {
            let mask = setting.mask();
            bits |= mask << 32;
            if on {
                bits |= mask;
            } else {
                bits &= !mask;
            }
        }
        Node::new(Kind::ExplainPgOptions, vec![]).value(bits)
    }

    fn get(self, format: &Node) -> Option<bool> {
        let mask = self.mask();
        (format.value & (mask << 32) != 0).then_some(format.value & mask != 0)
    }
}

impl Node {
    pub(crate) fn pg_explain_options(&self) -> Option<super::PgExplainOptions> {
        use Setting::*;
        if self.kind != Kind::ExplainPgOptions {
            return None;
        }
        let analyze = Analyze.get(self).unwrap_or(false);
        let json = Json.get(self).unwrap_or(false);
        // Keep the existing JSON contract deterministic unless timing
        // or summary fields were explicitly requested.
        let timed = analyze && !json;
        Some(super::PgExplainOptions {
            verbose: Verbose.get(self).unwrap_or(false),
            analyze,
            buffers: Buffers.get(self).unwrap_or(false),
            json,
            timing: Timing.get(self).unwrap_or(timed),
            summary: Summary.get(self).unwrap_or(timed),
        })
    }

    pub(crate) fn pg_explain_format(&self) -> Option<ExplainFormat> {
        use Setting::*;
        let options = self.pg_explain_options()?;
        if !options.json {
            if Costs.get(self) != Some(false) || options.buffers {
                return None;
            }
            if options.analyze && Buffers.get(self) != Some(false) {
                return None;
            }
        }
        Some(ExplainFormat::Postgres(options))
    }

    pub fn explain_option_error(&self) -> Option<&'static str> {
        let [format, _] = self.children.as_slice() else {
            return None;
        };
        (matches!(self.kind, Kind::Explain | Kind::ExplainCreateAs)
            && format.kind == Kind::ExplainPgOptions
            && Setting::Timing.get(format) == Some(true)
            && Setting::Analyze.get(format) != Some(true))
        .then_some("EXPLAIN option TIMING requires ANALYZE")
    }

    pub fn explained_select(&self) -> Option<(&Node, ExplainFormat)> {
        use ExplainFormat::*;
        if self.kind != Kind::Explain {
            return None;
        }
        let (format, query) = match self.children.as_slice() {
            [query] if query.kind == Kind::Select => return Some((query, Access)),
            [format, query] => (format, query),
            _ => return None,
        };
        let mode = match format.kind {
            Kind::ExplainTraditional => Access,
            Kind::ExplainExtended => Extended,
            _ => format.pg_explain_format()?,
        };
        match (query.kind, mode) {
            (Kind::Select, _) => Some((query, mode)),
            // Describe the cursor query without registering or fetching a portal.
            (Kind::PgDeclareCursor, Postgres(options)) if !options.analyze => {
                Some((query.cursor_query()?, mode))
            }
            (
                Kind::Insert | Kind::Update | Kind::Delete | Kind::Merge,
                Postgres(_),
            ) if Setting::Costs.get(format) != Some(true) => Some((query, mode)),
            _ => None,
        }
    }
}
