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

use super::*;
use crate::rule::InsertAction;

impl CatalogEdit<'_> {
    pub fn stage_rule(
        &self,
        relation: TableName<'_>,
        name: &str,
        definition: crate::RuleDefinition<'_>,
        replace: bool,
    ) -> Result<(), Error> {
        check_name(name)?;
        let crate::RuleDefinition { event, owner: expected, body } = definition;
        let owner = self.lock_definition(relation, &["r", "v"], catalog_storage::ObjectLockMode::AccessExclusive)?;
        let w = self.writer();
        if owner.oid < Oid(crate::FIRST) {
            return Err(Error::UnsupportedView);
        }
        if owner.oid != expected {
            return Err(Error::InvalidCatalog);
        }
        if name == crate::view::RETURN {
            return Err(Error::UnsupportedView);
        }
        let previous = w.read.lookup::<Rewrite>(Oid(2693), &relation_name_key(owner.oid, name))?;
        if previous.is_some() && !replace {
            return Err(Error::RuleExists(name.into(), relation.table.into()));
        }
        let body = body.try_map_actions(|(name, action)| {
            let target = self.lock_definition(name, &["r", "p"], catalog_storage::ObjectLockMode::RowExclusive)?;
            if target.oid != action.target
                || target.oid < Oid(crate::FIRST)
                || (owner.relpersistence != "t" && target.relpersistence == "t")
            {
                return Err(Error::UnsupportedView);
            }
            Ok(action)
        })?;
        let instead = body.instead;
        let (ev_qual, ev_action, refs) = body
            .encode(owner.oid, event, &w.read.resolver())
            .map_err(|_| Error::UnsupportedView)?;
        let (oid, ev_enabled) = match &previous {
            Some(old) => (old.oid, old.ev_enabled.clone()),
            None => (w.oid()?, "O".into()),
        };
        let rule = Rewrite {
            oid,
            rulename: name.into(),
            ev_class: owner.oid,
            ev_type: event.rule_code().into(),
            ev_enabled,
            is_instead: instead.into(),
            ev_qual,
            ev_action: format!("{}{ev_action}", crate::dml_rule::PREFIX),
        };
        let deps = crate::dml_rule::dependencies(&rule, &refs)?;
        self.save_rule(owner, previous, rule, deps)
    }

    pub fn stage_statement_rule(
        &self, source: TableName<'_>, name: &str, replace: bool, action: crate::StatementRule<TableName<'_>>,
    ) -> Result<(), Error> {
        use crate::StatementAction::*;
        check_name(name)?;
        let owner = self.lock_definition(source, &["r"], catalog_storage::ObjectLockMode::AccessExclusive)?;
        let w = self.writer();
        let event = crate::rule::event_code(action.event)?;
        let previous = self.previous_rule(owner.oid, source.table, name, event, replace)?;
        let target = |name| {
            let dest = self.lock_definition(name, &["r"], catalog_storage::ObjectLockMode::RowExclusive)?;
            if dest.oid < Oid(crate::FIRST) || owner.relpersistence != "t" && dest.relpersistence == "t" {
                return Err(Error::UnsupportedView);
            }
            Ok(dest.oid)
        };
        let mut actions = Vec::new();
        let mut refs = query::codec::References::default();
        for item in action.actions {
            actions.push(match item {
                InsertReturning(table, values) => {
                    let oid = target(table)?;
                    if oid != owner.oid || action.event != crate::TriggerEvent::Delete || !action.instead {
                        return Err(Error::UnsupportedView);
                    }
                    refs.merge(values.references(w.read, oid)?);
                    InsertReturning(oid, values)
                }
                Update(table, update) => {
                    let oid = target(table)?;
                    refs.merge(update.references(w.read, oid)?);
                    Update(oid, update)
                }
                DeleteAll(table) => DeleteAll(target(table)?),
                InsertDefault(table) => InsertDefault(target(table)?),
                InsertDefaults { definitions, target: dest, output } => {
                    let lock = |name| {
                        let dest = self.lock_definition(name, &["r", "v"], catalog_storage::ObjectLockMode::RowExclusive)?;
                        if dest.oid < Oid(crate::FIRST) || owner.relpersistence != "t" && dest.relpersistence == "t" {
                            return Err(Error::UnsupportedView);
                        }
                        Ok(dest.oid)
                    };
                    let definitions = definitions.into_iter().map(|(label, table, num)| {
                        check_name(&label)?;
                        Ok((label, lock(table)?, num))
                    }).collect::<Result<Vec<_>, Error>>()?;
                    InsertDefaults { definitions, target: lock(dest)?, output }
                }
                SelectColumn(table, num, label) => SelectColumn(target(table)?, num, label),
                Notify(channel) => { check_name(&channel)?; Notify(channel) }
            });
        }
        let old = action.condition.as_ref().is_some_and(|(old, _)| *old);
        let condition = crate::expression::store_expressions(&w.read.resolver(), owner.oid,
            action.condition.into_iter().map(|(_, expr)| expr).collect(), &mut refs)?;
        self.lock_references(&refs)?;
        let stored = crate::rule::StoredStatementRule { old, actions };
        let json = serde_json::to_string(&stored).map_err(|_| Error::InvalidCatalog)?;
        let rule = Rewrite {
            oid: match &previous { Some(old) => old.oid, None => w.oid()? },
            rulename: name.into(), ev_class: owner.oid, ev_type: event.into(),
            ev_enabled: previous.as_ref().map_or_else(|| "O".into(), |old| old.ev_enabled.clone()),
            is_instead: action.instead.into(),
            ev_qual: condition.unwrap_or_else(|| "<>".into()), ev_action: format!("STMT {json}"),
        };
        let (_, deps) = crate::rule::StoredStatementRule::load(w.read, &rule)?;
        self.save_rule(owner, previous, rule, deps)
    }

    pub fn stage_view_rule(
        &self, view: TableName<'_>, name: &str, target: TableName<'_>, replace: bool, action: crate::ViewRule,
    ) -> Result<(), Error> {
        check_name(name)?;
        let owner = self.lock_definition(view, &["v", "r"], catalog_storage::ObjectLockMode::AccessExclusive)?;
        let dest = self.lock_definition(target, &["r", "v"], catalog_storage::ObjectLockMode::RowExclusive)?;
        let w = self.writer();
        if (owner.relkind == "r") != (owner.oid == dest.oid) || dest.oid != action.target || dest.oid < Oid(crate::FIRST)
            || owner.relpersistence != "t" && dest.relpersistence == "t" {
            return Err(Error::UnsupportedView);
        }
        let event = match action.event {
            crate::TriggerEvent::Insert => "3", crate::TriggerEvent::Update => "2",
            crate::TriggerEvent::Delete => "4", _ => return Err(Error::UnsupportedView),
        };
        let previous = self.previous_rule(owner.oid, view.table, name, event, replace)?;
        let dest_fields = w.read.attributes(dest.oid)?;
        let field = |id: u64| dest_fields.iter().find(|a| a.attisdropped == 0 && crate::rule::rule_column(&dest, a) == id)
            .map(|a| a.attnum).ok_or(Error::InvalidCatalog);
        let key = if let Some((id, old)) = action.key { Some((field(id)?, if owner.oid == dest.oid { field(old)? } else { old.try_into()? })) } else { None };
        let mut refs = query::codec::References::default();
        let (ids, fields): (Vec<_>, _) = action.assignments.into_iter().unzip();
        let attributes = ids.into_iter().map(field).collect::<Result<Vec<_>, Error>>()?;
        let values = crate::expression::store_expressions(&w.read.resolver(), owner.oid, fields, &mut refs)?;
        let condition = crate::expression::store_expressions(&w.read.resolver(), owner.oid,
            action.condition.into_iter().collect(), &mut refs)?;
        self.lock_references(&refs)?;
        if let crate::RuleOutput::Joined { source, .. } = &action.output {
            let input = self.lock_relation_path(w.read.require::<Class>(*source)?, catalog_storage::ObjectLockMode::AccessShare)?;
            if input.relkind != "r" || owner.relpersistence != "t" && input.relpersistence == "t" {
                return Err(Error::UnsupportedView);
            }
        }
        let expanded = if action.output == crate::RuleOutput::Row {
            dest_fields.iter().filter(|a| a.attnum > 0 && a.attisdropped == 0).map(|a| a.attnum).collect()
        } else { Vec::new() };
        let new_keys = action.new_keys.into_iter()
            .map(|(dest, source)| Ok((field(dest)?, source.try_into()?)))
            .collect::<Result<Vec<_>, Error>>()?;
        let stored = crate::rule::StoredViewRule { target: dest.oid, attributes, key, new_keys, values,
            output: action.output.map_fields(field)?, expanded, exists_alias: action.exists_alias };
        let json = serde_json::to_string(&stored).map_err(|_| Error::InvalidCatalog)?;
        let rule = Rewrite {
            oid: match &previous { Some(old) => old.oid, None => w.oid()? },
            rulename: name.into(), ev_class: owner.oid, ev_type: event.into(),
            ev_enabled: previous.as_ref().map_or_else(|| "O".into(), |old| old.ev_enabled.clone()),
            is_instead: action.instead.into(),
            ev_qual: condition.unwrap_or_else(|| "<>".into()), ev_action: format!("VIEW {json}"),
        };
        let (_, deps) = crate::rule::StoredViewRule::load(w.read, &rule)?;
        self.save_rule(owner, previous, rule, deps)
    }

    fn previous_rule(&self, owner: Oid, table: &str, name: &str, event: &str, replace: bool) -> Result<Option<Rewrite>, Error> {
        let w = self.writer();
        let mut previous = None;
        for old in w.read.children::<Rewrite>(Oid(2693), owner)? {
            if old.rulename == name {
                if !replace { return Err(Error::RuleExists(name.into(), table.into())); }
                if old.ev_type == "1" { return Err(Error::UnsupportedView); }
                previous = Some(old);
            } else if old.ev_type == event && !old.ev_action.starts_with(crate::dml_rule::PREFIX) {
                return Err(Error::UnsupportedView);
            }
        }
        Ok(previous)
    }

    fn save_rule(&self, owner: Class, previous: Option<Rewrite>, rule: Rewrite, deps: Vec<crate::DependencyEdge>) -> Result<(), Error> {
        let w = self.writer();
        if let Some(old) = previous {
            // Retain the OID and incoming references. Only the dependencies
            // of the action itself change when the definition is replaced.
            for edge in w.read.outgoing(ObjectAddress::rule(old.oid))? {
                w.remove(&edge)?;
            }
            w.change(Some(&old), Some(&rule))?;
            for edge in deps {
                w.record_dependency(edge.dependent, edge.referenced, edge.kind)?;
            }
            w.invalidate_relation(owner.oid)
        } else {
            self.publish_rule(owner, rule, deps)
        }
    }

    pub fn stage_row_rule(
        &self, view: TableName<'_>, name: &str, target: Option<TableName<'_>>,
        update: bool, delete_column: Option<&str>, fields: Vec<(bool, query::Expr)>,
        insert: Option<crate::RuleInsert>,
    ) -> Result<(), Error> {
        check_name(name)?;
        let owner = self.lock_definition(view, &["r"], catalog_storage::ObjectLockMode::AccessExclusive)?;
        let w = self.writer();
        let instead = insert.as_ref().is_some_and(|i| i.instead);
        let replace = insert.as_ref().is_some_and(|i| i.replace);
        let event = if delete_column.is_some() { "4" } else if update { "2" } else { "3" };
        let previous = if instead || replace {
            self.previous_rule(owner.oid, view.table, name, event, replace)?
        } else {
            if w.read.lookup::<Rewrite>(Oid(2693), &relation_name_key(owner.oid, name))?.is_some() {
                return Err(Error::RuleExists(name.into(), view.table.into()));
            }
            if w.read.children::<Rewrite>(Oid(2693), owner.oid)?.iter().any(|rule|
                rule.ev_type == event && rule.is_instead != 0 && rule.ev_action.starts_with("ROW ") && rule.ev_qual == "<>") {
                return Err(Error::UnsupportedView);
            }
            None
        };
        let mut attributes = Vec::new();
        let mut paths = Vec::new();
        let select = insert.as_ref().is_some_and(|i| i.select);
        let target = if let Some(name) = target {
            let table = self.lock_definition(name, &["r"], catalog_storage::ObjectLockMode::RowExclusive)?;
            if table.oid == owner.oid || table.oid < Oid(crate::FIRST)
                || (owner.relpersistence != "t" && table.relpersistence == "t") {
                return Err(Error::UnsupportedView);
            }
            let columns = w.read.attributes(table.oid)?;
            let visible = || columns.iter().filter(|a| a.attisdropped == 0);
            let mut add = |column: &Attribute| -> Result<(), Error> {
                if !column.attgenerated.is_empty() || !column.attidentity.is_empty() {
                    return Err(Error::UnsupportedView);
                }
                attributes.push(column.attnum);
                Ok(())
            };
            if let Some(insert) = insert {
                for (id, path) in insert.columns {
                    let column = visible().find(|c| c._id as u64 == id).ok_or(Error::InvalidCatalog)?;
                    add(column)?;
                    paths.push(path);
                }
            } else {
                for column in visible() {
                    if delete_column.is_some_and(|field| field != column.attname) { continue; }
                    add(column)?;
                }
                if attributes.len() != fields.len() { return Err(Error::UnsupportedView); }
            }
            Some(table.oid)
        } else {
            None
        };
        let (old, expressions) = fields.into_iter().unzip();
        let mut refs = query::codec::References::default();
        let mut values = crate::expression::store_expressions(&w.read.resolver(), owner.oid, expressions, &mut refs)?;
        self.lock_references(&refs)?;
        let qual = if target.is_none() { values.take().ok_or(Error::InvalidCatalog)? } else { "<>".into() };
        let action = crate::rule::StoredRowRule { select, paths, target, attributes, old, values };
        let rule = Rewrite {
            oid: match &previous { Some(old) => old.oid, None => w.oid()? },
            rulename: name.into(), ev_class: owner.oid, ev_type: event.into(),
            ev_enabled: previous.as_ref().map_or_else(|| "O".into(), |old| old.ev_enabled.clone()),
            is_instead: (instead || target.is_none()).into(), ev_qual: qual, ev_action: action.encode()?,
        };
        let (_, deps) = crate::rule::StoredRowRule::load(w.read, &rule)?;
        self.save_rule(owner, previous, rule, deps)
    }

    pub fn stage_insert_rule(
        &self,
        view: TableName<'_>,
        name: &str,
        target: TableName<'_>,
        update: bool,
        expressions: Vec<query::Expr>,
        images: Vec<crate::ImageExpression>,
    ) -> Result<(), Error> {
        check_name(name)?;
        let owner = self.lock_definition(view, &["v", "r", "p"], catalog_storage::ObjectLockMode::AccessExclusive)?;
        let w = self.writer();
        let event = if update { "2" } else { "3" };
        for old in w.read.children::<Rewrite>(Oid(2693), owner.oid)? {
            if old.rulename == name {
                return Err(Error::RuleExists(name.into(), view.table.into()));
            }
            if old.ev_type == event {
                return Err(Error::UnsupportedView);
            }
        }
        let table =
            self.lock_definition(target, &["r", "p"], catalog_storage::ObjectLockMode::RowExclusive)?;
        if owner.oid < Oid(crate::FIRST)
            || table.oid < Oid(crate::FIRST)
            || (owner.relpersistence != "t" && table.relpersistence == "t")
        {
            return Err(Error::UnsupportedView);
        }
        // A self-targeted INSTEAD action can be defined, but expansion
        // must report recursion before any expressions are evaluated.
        if owner.relkind == "v" {
            if !expressions.is_empty() {
                return Err(Error::UnsupportedView);
            }
        } else if update || owner.oid != table.oid {
            return Err(Error::UnsupportedView);
        }
        let mut refs = query::codec::References::default();
        let count = expressions.len();
        let mut values = crate::expression::store_expressions(
            &w.read.resolver(), owner.oid, expressions, &mut refs,
        )?;
        self.lock_references(&refs)?;
        let source = w.read.attributes(owner.oid)?;
        let target = w.read.attributes(table.oid)?;
        let mut columns = target.iter().filter(|a| a.attisdropped == 0);
        let mut attributes = Vec::new();
        if !images.is_empty() {
            if !update || owner.relkind != "v" || count != 0 { return Err(Error::UnsupportedView); }
            for expr in &images {
                let dest = columns.next().ok_or(Error::UnsupportedView)?;
                if dest.atttypid != expr.result(owner.reltype)?
                    || !dest.attgenerated.is_empty() || !dest.attidentity.is_empty() {
                    return Err(Error::UnsupportedView);
                }
                attributes.push(dest.attnum);
            }
            if columns.next().is_some() { return Err(Error::UnsupportedView); }
            values = Some(serde_json::to_string(&images).map_err(|_| Error::InvalidCatalog)?);
        }
        for field in source.iter().filter(|a| images.is_empty() && a.attisdropped == 0) {
            if count != 0 && attributes.len() == count {
                break;
            }
            let dest = columns.next().ok_or(Error::UnsupportedView)?;
            if dest.atttypid != field.atttypid
                || dest.atttypmod != field.atttypmod
                || !dest.attgenerated.is_empty()
                || !dest.attidentity.is_empty()
            {
                return Err(Error::UnsupportedView);
            }
            attributes.push(dest.attnum);
        }
        if attributes.is_empty() || attributes.len() < count {
            return Err(Error::UnsupportedView);
        }
        let action = InsertAction {
            target: table.oid,
            attributes,
            values,
        };
        let rule = Rewrite {
            oid: w.oid()?,
            rulename: name.into(),
            ev_class: owner.oid,
            ev_type: event.into(),
            ev_enabled: "O".into(),
            is_instead: (!update).into(),
            ev_qual: "<>".into(),
            ev_action: action.encode(),
        };
        let deps = action.dependencies(&rule, &refs)?;
        self.publish_rule(owner, rule, deps)
    }

    fn publish_rule(&self, owner: Class, rule: Rewrite, deps: Vec<crate::DependencyEdge>) -> Result<(), Error> {
        let w = self.writer();
        w.insert(&rule)?;
        for dep in deps {
            w.record_dependency(dep.dependent, dep.referenced, dep.kind)?;
        }
        if owner.relhasrules == 0 {
            let mut next = owner.clone();
            next.relhasrules = 1;
            w.change(Some(&owner), Some(&next))?;
        }
        w.invalidate_relation(owner.oid)
    }

    pub fn drop_rule(&self, view: TableName<'_>, name: &str, behavior: DropBehavior) -> Result<(), Error> {
        let owner = self.lock_definition(view, &["v", "r", "p"], catalog_storage::ObjectLockMode::AccessExclusive)?;
        let w = self.writer();
        let rule = w
            .read
            .lookup::<Rewrite>(Oid(2693), &relation_name_key(owner.oid, name))?
            .ok_or_else(|| Error::MissingRule(name.into(), view.table.into()))?;
        self.dependency_closure(&[ObjectAddress::rule(rule.oid)], behavior)?
            .apply()
    }
}
