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

//! A view owns one SELECT rule and a row type. Its attributes describe
//! query outputs and have no underlying storage column or tablet.
use super::*;
use query::{codec, Query, TargetEntry};

const RETURN: &str = "_RETURN";

impl Rewrite {
    pub(crate) fn select(oid: Oid, view: Oid, action: String) -> Self {
        Self {
            oid,
            rulename: RETURN.into(),
            ev_class: view,
            ev_type: "1".into(),
            ev_enabled: "O".into(),
            is_instead: 1,
            ev_qual: "<>".into(),
            ev_action: action,
        }
    }

    pub(crate) fn dependencies(
        &self,
        references: &codec::References,
    ) -> Result<Vec<DependencyEdge>> {
        let dependent = ObjectAddress::rule(self.oid);
        let mut edges = vec![DependencyEdge {
            dependent,
            referenced: ObjectAddress::relation(self.ev_class),
            kind: DependencyKind::Internal,
        }];
        for (&oid, columns) in references {
            // Built-in objects are pinned. A relation reference is redundant
            // when one or more of its columns already appear in the tree.
            if oid < Oid(FIRST) {
                continue;
            }
            if columns.is_empty() {
                edges.push(DependencyEdge {
                    dependent,
                    referenced: ObjectAddress::relation(oid),
                    kind: DependencyKind::Normal,
                });
            }
            for &number in columns {
                edges.push(DependencyEdge {
                    dependent,
                    referenced: ObjectAddress::column(oid, number.into())?,
                    kind: DependencyKind::Normal,
                });
            }
        }
        Ok(edges)
    }
}

impl Attribute {
    pub(crate) fn view_output(rel: Oid, position: usize, target: &TargetEntry<'_>) -> Result<Self> {
        let attnum = i64::from(i16::try_from(position + 1)?);
        let ty = target.sql_type.as_ref().ok_or(Error::UnsupportedView)?;
        if ty.builtin().is_none_or(|t| t.pseudo()) {
            return Err(Error::UnsupportedView);
        }
        let name = std::str::from_utf8(&target.display_name).map_err(|_| Error::InvalidCatalog)?;
        check_name(name)?;
        Ok(Self {
            _key: (i64::from(rel) << 16) | attnum,
            attrelid: rel,
            attnum,
            attname: name.into(),
            atttypid: ty.oid(),
            atttypmod: ty.typmod().into(),
            attcollation: ty.collation_oid(),
            attnotnull: 0,
            atthasdef: 0,
            attisdropped: 0,
            _id: 0,
            _kind: 0,
            _key_position: 0,
            _added: 0,
            _dropped: 0,
            _size: 0,
            _precision: 0,
            _scale: 0,
            _missing: Vec::new(),
            _has_missing: 0,
            attacl: None,
        })
    }
}

impl Reader<'_> {
    pub(crate) fn view_definition(
        self,
        class: &Class,
    ) -> Result<(Query<'static>, Vec<DependencyEdge>)> {
        let rule = self
            .lookup::<Rewrite>(Oid(2693), &rule_key(class.oid, RETURN))?
            .ok_or(Error::InvalidCatalog)?;
        if rule.oid < Oid(FIRST)
            || rule.ev_class != class.oid
            || rule.rulename != RETURN
            || rule.ev_type != "1"
            || rule.ev_enabled != "O"
            || rule.is_instead != 1
            || rule.ev_qual != "<>"
        {
            return Err(Error::InvalidCatalog);
        }
        let (query, references) =
            codec::decode_definition(rule.ev_action.as_bytes(), &self.resolver()).map_err(
                |error| match error {
                    codec::Error::Catalog(e) => e,
                    _ => Error::InvalidCatalog,
                },
            )?;
        Ok((query, rule.dependencies(&references)?))
    }
}
