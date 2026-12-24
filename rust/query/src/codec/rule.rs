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

//! Bound DML actions share the catalog expression codec with views.
//! Physical column IDs are replaced by stable attribute numbers on disk.
use super::*;
use crate::dml_rule::{Action, TARGET};

impl DmlRule<Action> {
    pub fn encode<C: Catalog>(
        mut self,
        owner: Oid,
        event: WriteKind,
        catalog: &C,
    ) -> Result<(String, String, References), Error<C::Error>> {
        let refs = self.walk(owner, event, catalog, Direction::Store)?;
        let mut qual = Vec::new();
        if let Some(condition) = self.condition {
            format::write(&mut qual, &condition).map_err(Error::InvalidEncoding)?;
        } else {
            qual.extend_from_slice(b"<>");
        }
        let mut actions = Vec::new();
        format::write(&mut actions, &self.actions).map_err(Error::InvalidEncoding)?;
        let text = |bytes| String::from_utf8(bytes).map_err(|_| Error::InvalidDefinition);
        Ok((text(qual)?, text(actions)?, refs))
    }

    pub fn decode<C: Catalog>(
        owner: Oid,
        event: WriteKind,
        instead: bool,
        qual: &str,
        actions: &str,
        catalog: &C,
    ) -> Result<(Self, References), Error<C::Error>> {
        let condition =
            if qual == "<>" { None } else { Some(serde_json::from_str(qual).map_err(Error::InvalidEncoding)?) };
        let actions = serde_json::from_str(actions).map_err(Error::InvalidEncoding)?;
        let mut definition = Self { instead, condition, actions };
        let refs = definition.walk(owner, event, catalog, Direction::Load)?;
        Ok((definition, refs))
    }

    fn walk<C: Catalog>(
        &mut self,
        owner: Oid,
        event: WriteKind,
        catalog: &C,
        direction: Direction,
    ) -> Result<References, Error<C::Error>> {
        let mut cx = Context::new(catalog, direction);
        cx.register(owner)?;
        cx.row_expression = true;
        cx.levels.push(Scope {
            // An empty slot cannot resolve any attribute. Validate scopes on
            // load too, before an action can be planned or deparsed.
            slots: vec![
                Slot::Output(0),
                if event == WriteKind::Insert { Slot::Output(0) } else { Slot::Base(owner) },
                if event == WriteKind::Delete { Slot::Output(0) } else { Slot::Base(owner) },
            ],
            targets: 0,
            subqueries: Vec::new(),
            cte_widths: Vec::new(),
        });
        if let Some(expr) = &mut self.condition {
            cx.expr(expr)?;
        }
        for action in &mut self.actions {
            let target = action.target;
            cx.register(target)?;
            if action.filter.is_some() && !matches!(action.statement, BoundWrite::Insert(_)) {
                return Err(Error::InvalidDefinition);
            }
            cx.levels[0].slots[TARGET.0] = match action.statement {
                BoundWrite::Insert(_) => Slot::Output(0),
                _ => Slot::Base(target),
            };
            let rows = match &mut action.statement {
                BoundWrite::Insert(crate::InsertValues { rows, .. }) => {
                    if action.only {
                        return Err(Error::InvalidDefinition);
                    }
                    if let Some(expr) = &mut action.filter {
                        if rows.len() != 1 || rows[0].is_empty()
                            || rows[0].iter().any(|a| matches!(a.value, AssignmentValue::Default))
                        {
                            return Err(Error::InvalidDefinition);
                        }
                        cx.expr(expr)?;
                    }
                    let Some(first) = rows.first() else {
                        return Err(Error::InvalidDefinition);
                    };
                    if rows.len() > 1
                        && (first.is_empty()
                            || rows[1..]
                                .iter()
                                .any(|row| !row.iter().map(|a| a.column).eq(first.iter().map(|a| a.column))))
                    {
                        return Err(Error::InvalidDefinition);
                    }
                    rows.as_mut_slice()
                }
                BoundWrite::Update(crate::UpdateRows { filter, assignments }) => {
                    for predicate in filter {
                        cx.predicate(predicate)?;
                    }
                    if assignments.is_empty() {
                        return Err(Error::InvalidDefinition);
                    }
                    std::slice::from_mut(assignments)
                }
                BoundWrite::Delete(crate::DeleteRows { filter }) => {
                    for predicate in filter {
                        cx.predicate(predicate)?;
                    }
                    continue;
                }
            };
            for assignments in rows {
                let mut seen = BTreeSet::new();
                for item in assignments {
                    let number = match direction {
                        Direction::Store => {
                            *cx.attribute_numbers.get(&(target, item.column.0)).ok_or(Error::InvalidDefinition)?
                        }
                        Direction::Load => i16::try_from(item.column.0).map_err(|_| Error::InvalidDefinition)?,
                    };
                    let (id, ty) = cx.relations[&target].attributes.get(&number).ok_or(Error::InvalidDefinition)?;
                    if number <= 0 || *ty != item.target_type || !seen.insert(number) {
                        return Err(Error::InvalidDefinition);
                    }
                    cx.references.relations.entry(target).or_default().insert(number);
                    item.column = match direction {
                        Direction::Store => CatalogColumnId(number as u64),
                        Direction::Load => *id,
                    };
                    if let AssignmentValue::Partial(changes) = &item.value {
                        if changes.is_empty() || changes.iter().any(|c| c.path.is_empty()) {
                            return Err(Error::InvalidDefinition);
                        }
                    }
                    for expr in item.value.expressions_mut() {
                        cx.expr(expr)?;
                    }
                }
            }
        }
        if cx.references.relations.get(&owner).is_some_and(BTreeSet::is_empty) {
            cx.references.relations.remove(&owner);
        }
        Ok(cx.references)
    }
}
