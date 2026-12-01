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

use crate::table_copy::TableName;
use sql_parser::{AnalyzeAction, Node, TableNameSyntax};
use std::collections::HashSet;

pub struct TableFact {
    pub name: TableName,
    pub database_id: u64,
    pub id: u64,
}

pub trait AnalyzeCatalog {
    type Error;

    fn parallel_degree(&self) -> Result<u64, Self::Error>;
    fn default_buckets(&self) -> u64;
    fn lookup_table(&mut self, syntax: TableNameSyntax<'_>) -> Result<TableFact, Self::Error>;
    fn load_column_stats(&mut self, table: &TableFact) -> Result<(), Self::Error>;
    fn load_partition_stats(&mut self, index: usize) -> Result<bool, Self::Error>;
    fn use_default_columns(
        &mut self,
        index: usize,
        subpartition_histograms: bool,
    ) -> Result<(), Self::Error>;
    fn select_histogram_columns(
        &mut self,
        columns: &[&[u8]],
        buckets: u64,
    ) -> Result<(), Self::Error>;
    fn keep_requested_columns(&mut self) -> Result<(), Self::Error>;
}

pub enum AnalyzeBindError<E> {
    Catalog(E),
    BadBucketCount,
    DuplicateTable(Box<[u8]>),
}

enum Analysis {
    Gather,
    UpdateHistogram { sample_rows: u64 },
    DropHistogram,
}

pub struct AnalyzeTable {
    pub tables: Vec<TableName>,
    degree: u64,
    analysis: Analysis,
}

pub trait AnalyzeService {
    type Error;

    fn check_writable(&mut self) -> Result<(), Self::Error>;
    fn commit(&mut self) -> Result<(), Self::Error>;
    fn cancel_automatic_gather(&mut self) -> Result<(), Self::Error>;
    fn prepare_statistics(
        &mut self,
        degree: u64,
        sample_rows: Option<u64>,
    ) -> Result<(), Self::Error>;
    fn drop_histogram(&mut self) -> Result<(), Self::Error>;
    fn start_gather(&mut self, table_count: usize) -> Result<(), Self::Error>;
    fn gather(&mut self, index: usize) -> Result<(), Self::Error>;
    fn finish_gather(&mut self, missing: usize, result: &Result<(), Self::Error>);
}

impl AnalyzeTable {
    pub fn bind<C: AnalyzeCatalog>(
        statement: &Node,
        catalog: &mut C,
    ) -> Result<Option<Self>, AnalyzeBindError<C::Error>> {
        use AnalyzeBindError::*;

        let Some(syntax) = statement.analyze_table() else {
            return Ok(None);
        };
        let degree = catalog.parallel_degree().map_err(Catalog)?.max(1);
        let buckets = match syntax.bucket_count.first() {
            Some(literal) => match literal.histogram_bucket_count() {
                Some(count @ 1..=1024) => count,
                _ => return Err(BadBucketCount),
            },
            None => catalog.default_buckets(),
        };
        let mut tables = Vec::new();
        let mut ids = HashSet::new();
        for relation in syntax.relations {
            let table = catalog
                .lookup_table(TableNameSyntax::from_relation(relation))
                .map_err(Catalog)?;
            if !ids.insert((table.database_id, table.id)) {
                return Err(DuplicateTable(table.name.table));
            }
            catalog.load_column_stats(&table).map_err(Catalog)?;
            tables.push(table.name);
        }
        let partitions = (0..tables.len())
            .map(|index| catalog.load_partition_stats(index))
            .collect::<Result<Vec<_>, _>>()
            .map_err(Catalog)?;
        let analysis = if syntax.action == AnalyzeAction::Gather {
            for (index, subpartition_histograms) in partitions.into_iter().enumerate() {
                catalog
                    .use_default_columns(index, subpartition_histograms)
                    .map_err(Catalog)?;
            }
            Analysis::Gather
        } else {
            let drop = syntax.action == AnalyzeAction::DropHistogram;
            let columns: Vec<_> = syntax.columns.iter().map(Node::as_text).collect();
            catalog
                .select_histogram_columns(&columns, if drop { 0 } else { buckets })
                .map_err(Catalog)?;
            if drop {
                Analysis::DropHistogram
            } else {
                Analysis::UpdateHistogram {
                    sample_rows: buckets * 512,
                }
            }
        };
        catalog.keep_requested_columns().map_err(Catalog)?;
        Ok(Some(Self {
            tables,
            degree,
            analysis,
        }))
    }

    pub fn execute<S: AnalyzeService>(&self, service: &mut S) -> Result<(), S::Error> {
        service.check_writable()?;
        service.commit()?;
        service.cancel_automatic_gather()?;
        let sample_rows = match self.analysis {
            Analysis::UpdateHistogram { sample_rows } => Some(sample_rows),
            _ => None,
        };
        service.prepare_statistics(self.degree, sample_rows)?;
        if matches!(self.analysis, Analysis::DropHistogram) {
            return service.drop_histogram();
        }
        let table_count = self.tables.len();
        service.start_gather(table_count)?;
        for index in 0..table_count {
            let result = service.gather(index);
            if result.is_err() {
                service.finish_gather(table_count - index, &result);
                return result;
            }
        }
        let result = Ok(());
        service.finish_gather(0, &result);
        result
    }
}
