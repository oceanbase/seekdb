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

//! INSERT ... SELECT NEW.* rules store the resolved output attribute numbers.
//! Table and column renames do not change the assignment targets.
use super::*;

pub struct InsertProjection {
    pub target: Oid,
    pub schema: String,
    pub name: String,
    pub columns: Vec<InsertField>,
}

pub struct InsertField {
    pub name: String,
    pub target_id: u64,
    pub default: Option<query::Expr>,
}

pub(crate) struct InsertAction {
    pub target: Oid,
    pub attributes: Vec<i64>,
    pub values: Option<String>,
}

impl InsertAction {
    pub(crate) fn encode(&self) -> String {
        let mut action = format!("INSERT {} NEW", self.target.0);
        for number in &self.attributes {
            action.push(' ');
            action.push_str(&number.to_string());
        }
        if let Some(values) = &self.values {
            action.push_str(" VALUES ");
            action.push_str(values);
        }
        action
    }

    pub(crate) fn decode(rule: &Rewrite) -> Result<Self> {
        let (header, values) = match rule.ev_action.split_once(" VALUES ") {
            Some((head, values)) => (head, Some(values.to_owned())),
            None => (rule.ev_action.as_str(), None),
        };
        let mut words = header.split_ascii_whitespace();
        if !matches!((rule.ev_type.as_str(), rule.is_instead), ("3", 1) | ("2", 0))
            || rule.ev_qual != "<>"
            || rule.ev_enabled != "O"
            || words.next() != Some("INSERT")
        {
            return Err(Error::InvalidCatalog);
        }
        let target = Oid(words
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or(Error::InvalidCatalog)?);
        if words.next() != Some("NEW") {
            return Err(Error::InvalidCatalog);
        }
        let attributes = words
            .map(|s| s.parse().map_err(|_| Error::InvalidCatalog))
            .collect::<Result<Vec<_>>>()?;
        if attributes.is_empty()
            || attributes[0] <= 0
            || attributes.windows(2).any(|pair| pair[0] >= pair[1])
        {
            return Err(Error::InvalidCatalog);
        }
        Ok(Self { target, attributes, values })
    }

    pub(crate) fn dependencies(&self, rule: &Rewrite, refs: &query::codec::References) -> Result<Vec<DependencyEdge>> {
        let dependent = ObjectAddress::rule(rule.oid);
        let mut deps = vec![DependencyEdge {
            dependent,
            referenced: ObjectAddress::relation(rule.ev_class),
            kind: DependencyKind::Auto,
        }];
        for &num in &self.attributes {
            deps.push(DependencyEdge {
                dependent,
                referenced: ObjectAddress::column(self.target, num)?,
                kind: DependencyKind::Normal,
            });
        }
        for edge in DependencyEdge::references(dependent, refs, None)? {
            if !deps.contains(&edge) {
                deps.push(edge);
            }
        }
        Ok(deps)
    }

    pub(crate) fn project(&self, read: Reader<'_>, view: Oid) -> Result<InsertProjection> {
        let target = read.require::<Class>(self.target)?;
        let schema = read.require::<Namespace>(target.relnamespace)?.nspname;
        let source = read.attributes(view)?;
        if source.len() < self.attributes.len() || !matches!(target.relkind.as_str(), "r" | "p") {
            return Err(Error::InvalidCatalog);
        }
        let mut columns = Vec::with_capacity(self.attributes.len());
        for (field, &number) in source.iter().zip(&self.attributes) {
            let dest = read.require::<Attribute>((i64::from(self.target) << 16) | number)?;
            if dest.attisdropped != 0
                || dest.atttypid != field.atttypid
                || dest.atttypmod != field.atttypmod
            {
                return Err(Error::InvalidCatalog);
            }
            let default = read.view_default(field)?;
            columns.push(InsertField {
                name: field.attname.clone(),
                target_id: dest._id.try_into()?,
                default,
            });
        }
        Ok(InsertProjection {
            target: self.target,
            schema,
            name: target.relname,
            columns,
        })
    }
}

impl Reader<'_> {
    pub(crate) fn view_default(self, field: &Attribute) -> Result<Option<query::Expr>> {
        if field.atthasdef == 0 {
            return Ok(None);
        }
        let d = self.lookup::<DefaultExpr>(Oid(2656), &pair(field.attrelid, field.attnum))?
            .ok_or(Error::InvalidCatalog)?;
        query::codec::decode_default(d.adbin.as_bytes(), &self.resolver())
            .map(Some).map_err(|_| Error::InvalidCatalog)
    }
}
