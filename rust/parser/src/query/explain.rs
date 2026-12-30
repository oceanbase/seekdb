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
use super::{ExplainFormat, Kind, Node, PgExplainOptions, PgExplainOutput, PgSerialize};

pub(crate) enum ExplainOption {
    Boolean(Setting, bool),
    Argument(Node),
}

pub enum ExplainOptionError<'a> {
    InvalidFormat { value: &'a [u8], offset: usize },
    InvalidSerialize { value: &'a [u8], offset: usize },
    InvalidIo,
    UnsupportedFormat,
    TimingRequiresAnalyze,
    IoRequiresAnalyze,
    UnsupportedIo,
    SerializeRequiresAnalyze,
    AnalyzeGenericPlan,
}

// The lexer folds unquoted names only. Quoted values are case-sensitive.
fn output_format(name: &Node) -> Result<PgExplainOutput, ExplainOptionError<'_>> {
    match name.as_text() {
        b"text" => Ok(PgExplainOutput::Text),
        b"json" => Ok(PgExplainOutput::Json),
        b"yaml" => Ok(PgExplainOutput::Yaml),
        b"xml" => Err(ExplainOptionError::UnsupportedFormat),
        value => Err(ExplainOptionError::InvalidFormat {
            value,
            offset: name.start,
        }),
    }
}

fn serialization(option: &Node) -> Result<Option<PgSerialize>, ExplainOptionError<'_>> {
    match option.children.first().map(Node::as_text) {
        None | Some(b"text") => Ok(Some(PgSerialize::Text)),
        Some(b"binary") => Ok(Some(PgSerialize::Binary)),
        Some(b"off" | b"none") => Ok(None),
        Some(value) => Err(ExplainOptionError::InvalidSerialize {
            value,
            offset: option.start,
        }),
    }
}

fn io_enabled(option: &Node) -> Result<bool, ExplainOptionError<'_>> {
    let Some(argument) = option.children.first() else {
        return Ok(true);
    };
    let value = argument.as_text();
    if argument.kind == Kind::Int && argument.value <= 1 {
        Ok(argument.value == 1)
    } else if value.eq_ignore_ascii_case(b"true") || value.eq_ignore_ascii_case(b"on") {
        Ok(true)
    } else if value.eq_ignore_ascii_case(b"false") || value.eq_ignore_ascii_case(b"off") {
        Ok(false)
    } else {
        Err(ExplainOptionError::InvalidIo)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Setting {
    Analyze,
    Verbose,
    Settings,
    GenericPlan,
    Memory,
    Costs,
    Timing,
    Summary,
    Buffers,
}

impl Setting {
    fn mask(self) -> u64 {
        1 << (self as u32)
    }

    pub(crate) fn format(options: Vec<ExplainOption>) -> Node {
        let mut bits = 0;
        let mut arguments = Vec::new();
        // Preserve explicit OFF separately from the option being absent.
        // PostgreSQL processes repeated settings from left to right.
        for option in options {
            let (setting, on) = match option {
                ExplainOption::Boolean(setting, on) => (setting, on),
                ExplainOption::Argument(argument) => {
                    arguments.push(argument);
                    continue;
                }
            };
            let mask = setting.mask();
            bits |= mask << 32;
            if on {
                bits |= mask;
            } else {
                bits &= !mask;
            }
        }
        Node::new(Kind::ExplainPgOptions, arguments).value(bits)
    }

    fn get(self, format: &Node) -> Option<bool> {
        let mask = self.mask();
        (format.value & (mask << 32) != 0).then_some(format.value & mask != 0)
    }
}

impl Node {
    pub(crate) fn pg_explain_options(&self) -> Option<PgExplainOptions> {
        if self.kind != Kind::ExplainPgOptions {
            return None;
        }
        self.parse_explain_options().ok()
    }

    fn parse_explain_options(&self) -> Result<PgExplainOptions, ExplainOptionError<'_>> {
        use Setting::*;
        let mut output = Ok(PgExplainOutput::Text);
        let mut serialize = None;
        let mut io = false;
        for argument in &self.children {
            match argument.kind {
                Kind::ExplainPgFormat => {
                    // XML is valid but only unsupported if it remains the final format.
                    output = match output_format(argument) {
                        Err(error @ ExplainOptionError::InvalidFormat { .. }) => return Err(error),
                        format => format,
                    };
                }
                Kind::ExplainPgSerialize => serialize = serialization(argument)?,
                Kind::ExplainPgIo => io = io_enabled(argument)?,
                _ => unreachable!(),
            }
        }
        let output = output?;
        let costs = Costs.get(self);
        if output == PgExplainOutput::Json && costs == Some(true) {
            return Err(ExplainOptionError::UnsupportedFormat);
        }
        let analyze = Analyze.get(self).unwrap_or(false);
        if io {
            return Err(if analyze {
                ExplainOptionError::UnsupportedIo
            } else {
                ExplainOptionError::IoRequiresAnalyze
            });
        }
        // Preserve compact JSON defaults unless serialization was requested.
        let compact = output == PgExplainOutput::Json && serialize.is_none();
        let statistics = analyze && !compact;
        Ok(PgExplainOptions {
            verbose: Verbose.get(self).unwrap_or(false),
            analyze,
            settings: Settings.get(self).unwrap_or(false),
            generic_plan: GenericPlan.get(self).unwrap_or(false),
            memory: Memory.get(self).unwrap_or(false),
            costs: costs.unwrap_or(!compact),
            buffers: Buffers.get(self).unwrap_or(statistics),
            serialize,
            output,
            timing: Timing.get(self).unwrap_or(statistics),
            summary: Summary.get(self).unwrap_or(statistics),
        })
    }

    pub fn explain_option_error(&self) -> Option<ExplainOptionError<'_>> {
        let [format, _] = self.children.as_slice() else {
            return None;
        };
        if !matches!(self.kind, Kind::Explain | Kind::ExplainCreateAs)
            || format.kind != Kind::ExplainPgOptions
        {
            return None;
        }
        let options = match format.parse_explain_options() {
            Ok(options) => options,
            Err(error) => return Some(error),
        };
        if !options.analyze && options.timing {
            return Some(ExplainOptionError::TimingRequiresAnalyze);
        }
        if !options.analyze && options.serialize.is_some() {
            return Some(ExplainOptionError::SerializeRequiresAnalyze);
        }
        (options.analyze && options.generic_plan)
            .then_some(ExplainOptionError::AnalyzeGenericPlan)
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
        let mode = Postgres(format.pg_explain_options()?);
        match (query.kind, mode) {
            (Kind::Select, _) => Some((query, mode)),
            (
                Kind::PgDeclareCursor | Kind::Insert | Kind::Update | Kind::Delete | Kind::Merge,
                Postgres(_),
            ) => Some((query, mode)),
            _ => None,
        }
    }
}
