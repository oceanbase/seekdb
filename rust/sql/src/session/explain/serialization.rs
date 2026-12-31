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

//! Encode only tuples destined for the client. Leave CTAS, intermediate
//! inputs and DML without RETURNING at zero, without re-running the plan.
use super::{Access, BufferReads, QueryRows, Summary};
use crate::session::{functions, RowSerializer, Session};
use parser::query::{PgExplainOptions, PgSerialize};
use std::time::{Duration, Instant};

#[derive(Default, Clone, Copy)]
pub(super) struct Metrics {
    bytes: u64,
    elapsed: Duration,
    reads: BufferReads,
}

pub(super) struct Receiver {
    format: PgSerialize,
    timing: bool,
    buffers: bool,
    encoder: Option<RowSerializer>,
    pub metrics: Metrics,
}

impl Receiver {
    pub(super) fn new(options: PgExplainOptions) -> Option<Self> {
        Some(Self {
            format: options.serialize?,
            timing: options.timing,
            buffers: options.buffers,
            encoder: None,
            metrics: Metrics::default(),
        })
    }

    pub(super) fn batch(
        &mut self,
        session: &Session,
        access: &Access<'_>,
        calls: &functions::Calls<'_>,
        columns: &[crate::SelectColumn],
        rows: &[Vec<values::ScalarValue>],
    ) -> error::Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let start = self.timing.then(Instant::now);
        let before = self.buffers.then(BufferReads::snapshot);
        let columns = calls.output_columns(columns, |slot| {
            rows.iter().map(move |row| row.get(slot).map(std::borrow::Cow::Borrowed)
                .ok_or(physical_expr::Error::MissingInput))
        })?;
        let encoder = match &mut self.encoder {
            Some(encoder) => encoder,
            None => self
                .encoder
                .insert(session.row_serializer(&columns, self.format == PgSerialize::Binary)?),
        };
        let names = session.object_names(access);
        for row in rows {
            self.metrics.bytes += encoder(&columns, row, names)?;
        }
        if let Some(before) = before {
            self.metrics.reads += before.elapsed();
        }
        if let Some(start) = start {
            self.metrics.elapsed += start.elapsed();
        }
        Ok(())
    }
}

impl Summary {
    // Writes and command groups already own the final tuples at this point.
    pub(in crate::session) fn serialize_result(
        summary: &mut Option<Self>,
        session: &Session,
        access: &Access<'_>,
        options: PgExplainOptions,
        output: Option<&QueryRows>,
    ) -> error::Result<()> {
        if let (Some(summary), Some(mut receiver), Some((columns, rows))) =
            (summary, Receiver::new(options), output)
        {
            receiver.batch(
                session,
                access,
                &functions::Calls::new(session, access),
                columns,
                rows,
            )?;
            summary.serialization = receiver.metrics;
        }
        Ok(())
    }
}

pub(super) struct Report {
    format: &'static str,
    kilobytes: u64,
    milliseconds: Option<f64>,
    reads: Option<BufferReads>,
}

impl Report {
    pub(super) fn new(options: PgExplainOptions, summary: Option<&Summary>) -> Option<Self> {
        let format = match options.serialize? {
            PgSerialize::Text => "text",
            PgSerialize::Binary => "binary",
        };
        let metrics = summary.map(|s| s.serialization).unwrap_or_default();
        Some(Self {
            format,
            kilobytes: metrics.bytes.div_ceil(1024),
            milliseconds: options
                .timing
                .then(|| metrics.elapsed.as_secs_f64() * 1000.0),
            reads: options.buffers.then_some(metrics.reads),
        })
    }

    pub(super) fn text(self, lines: &mut Vec<Vec<values::ScalarValue>>) {
        let time = self
            .milliseconds
            .map(|ms| format!("time={ms:.3} ms  "))
            .unwrap_or_default();
        lines.push(vec![crate::system_view::text(format!(
            "Serialization: {time}output={}kB  format={}",
            self.kilobytes, self.format
        ))]);
        if let Some(reads) = self.reads {
            reads.text("  ", |line| lines.push(vec![crate::system_view::text(line)]));
        }
    }

    pub(super) fn json(self) -> serde_json::Value {
        use serde_json::json;
        let mut object = json!({"Format":self.format, "Output Volume":self.kilobytes});
        if let Some(time) = self.milliseconds {
            object["Time"] = json!(time);
        }
        if let Some(reads) = self.reads {
            reads.json(&mut object);
        }
        object
    }
}
