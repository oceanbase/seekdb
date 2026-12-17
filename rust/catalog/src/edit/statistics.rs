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

//! Definitions in pg_statistic_ext. Column keys are attnums in ascending
//! order. Expression trees retain declaration order and refer to the same
//! relation through the catalog expression codec.

mod analyze;
mod sample;
pub use analyze::StatisticsSample;

use super::*;
use crate::DependencyEdge;
use catalog_storage::{ObjectLockKind, ObjectLockMode};
use query::{Expr, codec};
use std::collections::BTreeSet;

pub struct StatisticsDefinition<'a> {
    pub name: Option<TableName<'a>>,
    pub if_absent: bool,
    pub kinds: &'a [&'a str],
    pub items: Vec<Expr>,
}

pub(super) struct CopiedStatistics {
    columns: Vec<String>,
    expressions: Vec<Expr>,
    kinds: String,
    comment: Option<String>,
}

struct Definition {
    keys: BTreeSet<i16>,
    expressions: Vec<Expr>,
    labels: Vec<String>,
    kinds: String,
}

impl Statistics {
    pub(crate) fn address(&self) -> ObjectAddress {
        ObjectAddress::whole(Self::DEF.oid, self.oid)
    }

    pub(crate) fn expressions(
        &self,
        r: Reader<'_>,
    ) -> Result<(Vec<Expr>, codec::References), Error> {
        let Some(data) = &self.stxexprs else {
            return Ok(Default::default());
        };
        crate::expression::load_expressions(&r.resolver(), self.stxrelid, data)
    }

    pub(crate) fn kinds(&self) -> Vec<&'static str> {
        KINDS
            .iter()
            .filter_map(|&(code, name)| self.stxkind.contains(code).then_some(name))
            .collect()
    }

    fn keys(&self) -> Result<Vec<i16>, Error> {
        self.stxkeys
            .split_ascii_whitespace()
            .map(|s| s.parse().map_err(|_| Error::InvalidCatalog))
            .collect()
    }

    pub(crate) fn dependencies(
        &self,
        mut refs: codec::References,
    ) -> Result<Vec<DependencyEdge>, Error> {
        let object = self.address();
        let keys = self.keys()?;
        refs.relations
            .entry(self.stxrelid)
            .or_default()
            .extend(keys.iter().copied());
        let mut edges = DependencyEdge::references(object, &refs, Some(self.stxrelid))?;
        if keys.is_empty() && !refs.relations[&self.stxrelid].is_empty() {
            edges.push(DependencyEdge {
                dependent: object,
                referenced: ObjectAddress::relation(self.stxrelid),
                kind: DependencyKind::Auto,
            });
        }
        edges.push(DependencyEdge {
            dependent: object,
            referenced: ObjectAddress::namespace(self.stxnamespace),
            kind: DependencyKind::Normal,
        });
        Ok(edges)
    }

    pub(crate) fn validate(&self, reader: Reader<'_>) -> Result<codec::References, Error> {
        let keys = self.keys()?;
        if keys.windows(2).any(|pair| pair[0] >= pair[1])
            || self
                .stxstattarget
                .is_some_and(|n| !(0..=10000).contains(&n))
        {
            return Err(Error::InvalidCatalog);
        }
        for key in &keys {
            reader.statistics_column(self.stxrelid, *key)?;
        }
        let (exprs, refs) = self.expressions(reader)?;
        let width = keys.len() + exprs.len();
        let kinds = self.stxkind.as_str();
        let expected = statistics_kinds(&self.kinds(), width, !exprs.is_empty())
            .map_err(|_| Error::InvalidCatalog)?;
        if !(1..=8).contains(&width) || kinds != expected {
            return Err(Error::InvalidCatalog);
        }
        Ok(refs)
    }
}

impl Reader<'_> {
    fn statistics_column(self, owner: Oid, number: i16) -> Result<Attribute, Error> {
        if number <= 0 {
            return Err(Error::InvalidCatalog);
        }
        let attr = self.require::<Attribute>((i64::from(owner) << 16) | i64::from(number))?;
        if attr.attisdropped != 0 {
            return Err(Error::InvalidCatalog);
        }
        Ok(attr)
    }

    pub(super) fn copy_statistics(
        self,
        table: Oid,
        comments: bool,
    ) -> Result<Vec<CopiedStatistics>, Error> {
        let mut rows = self.children::<Statistics>(Oid(3379), table)?;
        rows.sort_by_key(|s| s.oid);
        rows.into_iter()
            .map(|row| {
                let columns = row
                    .keys()?
                    .into_iter()
                    .map(|key| Ok(self.statistics_column(table, key)?.attname))
                    .collect::<Result<Vec<_>, Error>>()?;
                let (expressions, _) = row.expressions(self)?;
                let comment = if comments {
                    self.get::<Description>(row.address().description_key())?
                        .map(|c| c.description)
                } else {
                    None
                };
                Ok(CopiedStatistics {
                    columns,
                    expressions,
                    kinds: row.stxkind,
                    comment,
                })
            })
            .collect()
    }
}

impl CatalogEdit<'_> {
    pub fn create_statistics(
        &self,
        name: TableName<'_>,
        version: RelationVersion,
        definition: StatisticsDefinition<'_>,
    ) -> Result<bool, Error> {
        let table =
            self.lock_alteration_root(name, version, ObjectLockMode::ShareUpdateExclusive)?;
        let read = self.writer().read;
        let ns = self
            .creation_namespace(read, definition.name.unwrap_or(name).schema)?
            .oid;
        let requested = definition.name.map(|n| n.table);
        if let Some(name) = requested {
            if read
                .lookup::<Statistics>(Oid(3997), &qualified(name, ns))?
                .is_some()
            {
                return if definition.if_absent {
                    Ok(false)
                } else {
                    Err(Error::MemberExists("statistics object", name.into()))
                };
            }
        }
        let mut keys = BTreeSet::new();
        let mut expressions = Vec::new();
        let mut labels = Vec::new();
        let width = definition.items.len();
        if width > 8 {
            return Err(Error::StatisticsTooWide);
        }
        for expr in definition.items {
            if matches!(expr, Expr::Column(_)) {
                let refs = codec::expression_references(table.oid, vec![expr], &read.resolver())
                    .map_err(|_| Error::UnsupportedConstraint)?;
                let key = *refs
                    .relations
                    .get(&table.oid)
                    .and_then(|cols| cols.first())
                    .ok_or(Error::UnsupportedConstraint)?;
                if !keys.insert(key) {
                    return Err(Error::DuplicateStatisticsKey("column name"));
                }
                labels.push(read.statistics_column(table.oid, key)?.attname);
            } else {
                if expressions.contains(&expr) {
                    return Err(Error::DuplicateStatisticsKey("expression"));
                }
                expressions.push(expr);
                labels.push("expr".into());
            }
        }
        let kinds = statistics_kinds(definition.kinds, width, !expressions.is_empty())?;
        self.insert_statistics(
            &table,
            ns,
            requested,
            Definition {
                keys,
                expressions,
                labels,
                kinds,
            },
            None,
        )?;
        Ok(true)
    }

    pub fn install_copied_statistics(
        &self,
        name: TableName<'_>,
        copy: &TableCopy,
    ) -> Result<(), Error> {
        if copy.statistics.is_empty() {
            return Ok(());
        }
        let table =
            self.lock_definition(name, &["r", "p", "f"], ObjectLockMode::ShareUpdateExclusive)?;
        let r = self.writer().read;
        let target = if table.relkind == "f" {
            crate::Relation::foreign_definition(&table, &r.column_schema(&table)?, name.schema)?
        } else {
            r.resolver().relation(name)?.ok_or(Error::TableNotFound)?.open()?
        };
        for stats in &copy.statistics {
            let mut keys = BTreeSet::new();
            for column in &stats.columns {
                let attr = r
                    .lookup::<Attribute>(Oid(2658), &relation_name_key(table.oid, column))?
                    .ok_or(Error::InvalidCatalog)?;
                keys.insert(i16::try_from(attr.attnum)?);
            }
            let expressions = stats
                .expressions
                .iter()
                .map(|e| self.project_copy(copy, &target, e))
                .collect::<Result<Vec<_>, _>>()?;
            let mut labels = stats.columns.clone();
            labels.resize(labels.len() + expressions.len(), "expr".into());
            let def = Definition {
                keys,
                expressions,
                labels,
                kinds: stats.kinds.clone(),
            };
            self.insert_statistics(
                &table,
                table.relnamespace,
                None,
                def,
                stats.comment.as_deref(),
            )?;
        }
        Ok(())
    }

    fn insert_statistics(
        &self,
        table: &Class,
        ns: Oid,
        requested: Option<&str>,
        def: Definition,
        comment: Option<&str>,
    ) -> Result<(), Error> {
        let w = self.writer();
        let name = match requested {
            Some(name) => name.to_owned(),
            None => {
                let snapshot = self.tx.view()?;
                let r = self.catalog.local(snapshot.as_ref());
                let labels = def.labels.join("_");
                let mut suffix = "stat".to_owned();
                let mut n = 0;
                loop {
                    let name = super::generated_name(&table.relname, &labels, &suffix);
                    if r.lookup::<Statistics>(Oid(3997), &qualified(&name, ns))?
                        .is_none()
                    {
                        break name;
                    }
                    n += 1;
                    suffix = format!("stat{n}");
                }
            }
        };
        let mut refs = codec::References::default();
        let expressions = crate::expression::store_expressions(
            &w.read.resolver(),
            table.oid,
            def.expressions,
            &mut refs,
        )?;
        self.lock_references(&refs)?;
        let row = Statistics {
            oid: w.oid()?,
            stxrelid: table.oid,
            stxname: name,
            stxnamespace: ns,
            stxowner: self.actor,
            stxstattarget: None,
            stxkeys: def
                .keys
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" "),
            stxkind: def.kinds,
            stxexprs: expressions,
        };
        w.change_owned(None, Some(&row))?;
        for edge in row.dependencies(refs)? {
            w.record_dependency(edge.dependent, edge.referenced, edge.kind)?;
        }
        if comment.is_some() {
            w.set_comment(row.address(), comment)?;
        }
        Ok(())
    }

    pub(super) fn lock_statistics(&self, oid: Oid) -> Result<Statistics, Error> {
        let row = self.writer().read.require::<Statistics>(oid)?;
        self.lock_record(
            &row,
            ObjectLockKind::SchemaMember,
            ObjectLockMode::AccessExclusive,
        )?;
        // ANALYZE replaces samples without changing the definition. A DROP
        // that waited for it must not leave behind newly committed data.
        let latest = self.tx.view()?;
        if latest.version() != self.snapshot.version()
            && self.writer().read.children::<StatisticsData>(Oid(3433), oid)?
                != self.catalog.local(latest.as_ref()).children::<StatisticsData>(Oid(3433), oid)?
        {
            return Err(Error::Transaction(error::transaction::Failure::StaleSchema));
        }
        Ok(row)
    }

    fn owned_statistics(&self, oid: Oid) -> Result<Statistics, Error> {
        let row = self.lock_statistics(oid)?;
        if !self
            .writer()
            .read
            .role_privilege(self.actor, row.stxowner, "USAGE")?
        {
            return Err(Error::NotOwner("statistics object", row.stxname));
        }
        Ok(row)
    }

    pub fn statistics_for_drop(&self, oid: Oid) -> Result<ObjectAddress, Error> {
        Ok(self.owned_statistics(oid)?.address())
    }

    pub fn comment_statistics(&self, oid: Oid, comment: Option<&str>) -> Result<(), Error> {
        self.writer()
            .set_comment(self.owned_statistics(oid)?.address(), comment)
    }

    pub fn statistics_target(&self, oid: Oid, target: i64) -> Result<(), Error> {
        let row = self.owned_statistics(oid)?;
        let mut next = row.clone();
        next.stxstattarget = (target >= 0).then_some(target.min(10000));
        if row != next {
            self.writer().change(Some(&row), Some(&next))?;
        }
        Ok(())
    }
}

const KINDS: [(&str, &str); 3] = [("d", "ndistinct"), ("f", "dependencies"), ("m", "mcv")];

fn statistics_kinds(kinds: &[&str], width: usize, expressions: bool) -> Result<String, Error> {
    if width == 1 && !expressions {
        return Err(Error::SingleStatisticsColumn);
    }
    if width == 1 && !kinds.is_empty() {
        return Err(Error::UnivariateStatisticsKinds);
    }
    for &kind in kinds {
        if !KINDS.iter().any(|&(_, name)| name == kind) {
            return Err(Error::UnknownStatisticsKind(kind.into()));
        }
    }
    let mut codes = KINDS
        .iter()
        .filter_map(|&(code, name)| {
            (width > 1 && (kinds.is_empty() || kinds.contains(&name))).then_some(code)
        })
        .collect::<Vec<_>>();
    if expressions {
        codes.push("e");
    }
    Ok(format!("{{{}}}", codes.join(",")))
}
