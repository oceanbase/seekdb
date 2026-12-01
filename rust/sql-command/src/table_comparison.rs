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
use sql_parser::{Node, TableComparisonKind, TableComparisonSyntax, TableMergeStrategy};

pub struct Column {
    pub name: Box<[u8]>,
    pub primary_key: bool,
    pub generated: bool,
}

pub struct ComparisonFacts {
    pub current: TableName,
    pub incoming: TableName,
    pub identical_columns: bool,
    pub columns: Vec<Column>,
}

pub trait ComparisonCatalog {
    type Error;
    fn comparison_facts(
        &mut self,
        syntax: &TableComparisonSyntax<'_>,
    ) -> Result<ComparisonFacts, Self::Error>;
}

pub enum BindError<E> {
    Catalog(E),
    DifferentColumns,
    MissingPrimaryKey,
}

pub enum TableComparison {
    Diff(Vec<u8>),
    Merge(TableMerge),
}

impl TableComparison {
    pub fn bind<C: ComparisonCatalog>(
        statement: &Node,
        catalog: &mut C,
    ) -> Result<Option<Self>, BindError<C::Error>> {
        let Some(syntax) = statement.table_comparison() else {
            return Ok(None);
        };
        let facts = catalog
            .comparison_facts(&syntax)
            .map_err(BindError::Catalog)?;
        if !facts.identical_columns {
            return Err(BindError::DifferentColumns);
        }
        let keys: Vec<_> = facts
            .columns
            .iter()
            .filter(|column| column.primary_key)
            .map(|column| column.name.as_ref())
            .collect();
        if keys.is_empty() {
            return Err(BindError::MissingPrimaryKey);
        }
        let values: Vec<_> = facts
            .columns
            .iter()
            .filter(|column| !column.primary_key)
            .map(|column| column.name.as_ref())
            .collect();
        let comparison = Comparison {
            current: &facts.current,
            incoming: &facts.incoming,
            keys,
            values,
        };
        let command = match syntax.kind {
            TableComparisonKind::Diff => Self::Diff(comparison.diff_sql()),
            TableComparisonKind::Merge(strategy) => {
                let writable: Vec<_> = facts
                    .columns
                    .iter()
                    .filter(|column| !column.primary_key && !column.generated)
                    .map(|column| column.name.as_ref())
                    .collect();
                let queries = comparison.merge_sql(strategy, &writable);
                Self::Merge(TableMerge {
                    current: facts.current,
                    incoming: facts.incoming,
                    queries,
                })
            }
        };
        Ok(Some(command))
    }
}

struct Comparison<'a> {
    current: &'a TableName,
    incoming: &'a TableName,
    keys: Vec<&'a [u8]>,
    values: Vec<&'a [u8]>,
}

pub struct TableMerge {
    pub current: TableName,
    pub incoming: TableName,
    queries: MergeQueries,
}

struct MergeQueries {
    insert: Vec<u8>,
    update: Option<Vec<u8>>,
    conflicts: Option<Vec<u8>>,
}

pub trait MergeSession {
    type Error;
    fn in_transaction(&self) -> bool;
    fn start(&mut self) -> Result<(), Self::Error>;
    fn commit(&mut self) -> Result<(), Self::Error>;
    fn rollback(&mut self) -> Result<(), Self::Error>;
    fn count_conflicts(&mut self, sql: &[u8]) -> Result<i64, Self::Error>;
    fn write(&mut self, sql: &[u8]) -> Result<i64, Self::Error>;
}

pub enum MergeError<E> {
    Service(E),
    Conflicts(i64),
}

impl TableMerge {
    pub fn execute<S: MergeSession>(&self, session: &mut S) -> Result<i64, MergeError<S::Error>> {
        let own_transaction = !session.in_transaction();
        if own_transaction {
            session.start().map_err(MergeError::Service)?;
        }

        let result = self.write_rows(session);
        if own_transaction {
            if result.is_ok() {
                session.commit().map_err(MergeError::Service)?;
            } else {
                // Report the command failure even if the rollback fails.
                let _ = session.rollback();
            }
        }
        result
    }

    fn write_rows<S: MergeSession>(&self, session: &mut S) -> Result<i64, MergeError<S::Error>> {
        if let Some(sql) = &self.queries.conflicts {
            let conflicts = session.count_conflicts(sql).map_err(MergeError::Service)?;
            if conflicts > 0 {
                return Err(MergeError::Conflicts(conflicts));
            }
        }
        let mut rows = session
            .write(&self.queries.insert)
            .map_err(MergeError::Service)?;
        if let Some(sql) = &self.queries.update {
            rows += session.write(sql).map_err(MergeError::Service)?;
        }
        Ok(rows)
    }
}

impl Comparison<'_> {
    fn diff_sql(&self) -> Vec<u8> {
        let mut sql = Sql::new(b"SELECT `__table`, `__flag`, ");
        sql.columns(self.keys.iter().chain(&self.values), b"");
        sql.add(b" FROM (");
        self.diff_projection(&mut sql, self.current, b"c.");
        self.join(&mut sql, false, b" LEFT JOIN ");
        sql.add(b" WHERE i.");
        sql.identifier(self.keys[0]);
        sql.add(b" IS NULL UNION ALL ");
        self.diff_projection(&mut sql, self.incoming, b"i.");
        self.join(&mut sql, true, b" LEFT JOIN ");
        sql.add(b" WHERE c.");
        sql.identifier(self.keys[0]);
        sql.add(b" IS NULL");
        if !self.values.is_empty() {
            for (table, alias) in [(self.current, b"c."), (self.incoming, b"i.")] {
                sql.add(b" UNION ALL ");
                self.diff_projection(&mut sql, table, alias);
                self.join(&mut sql, false, b" JOIN ");
                self.conflict_predicate(&mut sql);
            }
        }
        sql.add(b") diff_result ORDER BY ");
        sql.columns(self.keys.iter(), b"");
        sql.add(b", `__table`");
        sql.0
    }

    fn diff_projection(&self, sql: &mut Sql, table: &TableName, alias: &[u8]) {
        sql.add(b"SELECT CONCAT(");
        sql.hex_literal(&table.database);
        sql.add(b", '.', ");
        sql.hex_literal(&table.table);
        sql.add(b") AS `__table`, 'INSERT' AS `__flag`, ");
        sql.columns(self.keys.iter().chain(&self.values), alias);
        sql.add(b" FROM ");
    }

    fn merge_sql(&self, strategy: TableMergeStrategy, writable: &[&[u8]]) -> MergeQueries {
        let mut sql = Sql::new(b"INSERT INTO ");
        sql.table(self.current);
        sql.add(b" (");
        sql.columns(self.keys.iter().chain(writable), b"");
        sql.add(b") SELECT ");
        sql.columns(self.keys.iter().chain(writable), b"i.");
        sql.add(b" FROM ");
        self.join(&mut sql, true, b" LEFT JOIN ");
        sql.add(b" WHERE c.");
        sql.identifier(self.keys[0]);
        sql.add(b" IS NULL");

        let update = match strategy {
            TableMergeStrategy::Theirs if !writable.is_empty() => {
                let mut sql = Sql::new(b"UPDATE ");
                self.join(&mut sql, false, b" JOIN ");
                sql.add(b" SET ");
                for (index, name) in writable.iter().enumerate() {
                    if index > 0 {
                        sql.add(b", ");
                    }
                    sql.column(b"c.", name);
                    sql.add(b" = ");
                    sql.column(b"i.", name);
                }
                self.conflict_predicate(&mut sql);
                Some(sql.0)
            }
            _ => None,
        };
        let conflicts = match strategy {
            TableMergeStrategy::Fail if !self.values.is_empty() => {
                let mut sql = Sql::new(b"SELECT COUNT(*) AS conflict_cnt FROM ");
                self.join(&mut sql, false, b" JOIN ");
                self.conflict_predicate(&mut sql);
                sql.add(b" FOR UPDATE");
                Some(sql.0)
            }
            _ => None,
        };
        MergeQueries {
            insert: sql.0,
            update,
            conflicts,
        }
    }

    fn join(&self, sql: &mut Sql, incoming_first: bool, join: &[u8]) {
        let current = (self.current, b" c");
        let incoming = (self.incoming, b" i");
        let ((left, left_alias), (right, right_alias)) = if incoming_first {
            (incoming, current)
        } else {
            (current, incoming)
        };
        sql.table(left);
        sql.add(left_alias);
        sql.add(join);
        sql.table(right);
        sql.add(right_alias);
        sql.add(b" ON ");
        sql.comparison(&self.keys, b" = ");
    }

    fn conflict_predicate(&self, sql: &mut Sql) {
        sql.add(b" WHERE NOT (");
        sql.comparison(&self.values, b" <=> ");
        sql.add(b")");
    }
}

// Names are byte strings in the SQL connection encoding.
struct Sql(Vec<u8>);

impl Sql {
    fn new(prefix: &[u8]) -> Self {
        Self(prefix.to_vec())
    }

    fn add(&mut self, sql: &[u8]) {
        self.0.extend_from_slice(sql);
    }

    fn identifier(&mut self, name: &[u8]) {
        self.0.push(b'`');
        for &byte in name {
            if byte == b'`' {
                self.0.push(byte);
            }
            self.0.push(byte);
        }
        self.0.push(b'`');
    }

    fn table(&mut self, table: &TableName) {
        self.identifier(&table.database);
        self.0.push(b'.');
        self.identifier(&table.table);
    }

    fn hex_literal(&mut self, bytes: &[u8]) {
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        self.add(b"X'");
        for &byte in bytes {
            self.0.push(HEX[usize::from(byte >> 4)]);
            self.0.push(HEX[usize::from(byte & 0x0f)]);
        }
        self.0.push(b'\'');
    }

    fn column(&mut self, prefix: &[u8], name: &[u8]) {
        self.add(prefix);
        self.identifier(name);
    }

    fn columns<'a, 'b>(&mut self, columns: impl Iterator<Item = &'a &'b [u8]>, prefix: &[u8])
    where
        'b: 'a,
    {
        for (index, column) in columns.enumerate() {
            if index > 0 {
                self.add(b", ");
            }
            self.column(prefix, column);
        }
    }

    fn comparison(&mut self, columns: &[&[u8]], operator: &[u8]) {
        for (index, column) in columns.iter().enumerate() {
            if index > 0 {
                self.add(b" AND ");
            }
            self.column(b"c.", column);
            self.add(operator);
            self.column(b"i.", column);
        }
    }
}
