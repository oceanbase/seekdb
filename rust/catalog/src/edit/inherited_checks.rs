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

//! Transfer analyzed CHECK expressions by attribute identity. Membership
//! changes and recursive ALTER use the same equivalence check.
use super::*;
use crate::{partition::AttributeMap, Check, CheckState, Relation};
use query::{codec, Expr};

pub struct InheritedCheck {
    parent: Relation,
    name: String,
    expression: Expr,
    state: CheckState,
}

pub enum CheckInheritance {
    Merged(String),
    Added(Option<Check>),
}

impl CatalogEdit<'_> {
    pub fn stage_parent_check(
        &self,
        parent: &Relation,
        name: Option<&str>,
        expression: Expr,
        state: CheckState,
        no_inherit: bool,
    ) -> Result<InheritedCheck, Error> {
        let check = self.stage_check(parent, name, expression.clone(), state, no_inherit)?;
        Ok(InheritedCheck {
            parent: parent.clone(),
            name: check.name,
            expression,
            state,
        })
    }

    pub fn inherit_check(
        &self,
        table: &Relation,
        check: &InheritedCheck,
    ) -> Result<CheckInheritance, Error> {
        self.merge_check(table, check, false)
    }

    fn merge_check(
        &self,
        table: &Relation,
        check: &InheritedCheck,
        attach: bool,
    ) -> Result<CheckInheritance, Error> {
        let w = self.writer();
        let expr = AttributeMap::project_expression(
            &check.parent,
            table,
            check.expression.clone(),
            &w.read.resolver(),
        )?;
        let existing = w
            .read
            .children::<Constraint>(Oid(2665), table.oid())?
            .into_iter()
            .find(|row| row.conname == check.name);
        if let Some(row) = existing {
            let (bytes, _) = codec::encode_expressions(table.oid(), vec![expr], &w.read.resolver())
                .map_err(|_| Error::InvalidCatalog)?;
            if row.contype != "c" || row.connoinherit != 0
                || row.conbin.as_ref().map(String::as_bytes) != Some(&bytes)
                || (check.state.validated() && row.convalidated == 0)
                || (check.state.enforced() && row.conenforced == 0)
            {
                if !attach {
                    return Err(Error::ConstraintExists);
                }
                return Err(Error::PartitionColumnMismatch(format!(
                    r#"child table "{}" has different definition for check constraint "{}""#,
                    table.name, check.name
                )));
            }
            let next = Constraint {
                conislocal: 0,
                coninhcount: 1,
                ..row.clone()
            };
            w.change(Some(&row), Some(&next))?;
            return Ok(CheckInheritance::Merged(row.conname));
        }
        if attach {
            return Err(Error::PartitionColumnMismatch(format!(
                r#"child table is missing constraint "{}""#,
                check.name
            )));
        }
        let program = self.insert_check(table, Some(&check.name), expr, check.state, super::checks::CheckOrigin::Inherited)?;
        Ok(CheckInheritance::Added(check.state.validated().then_some(program)))
    }

    pub fn parent_checks(&self, parent: &PartitionEdit) -> Result<Vec<InheritedCheck>, Error> {
        let read = self.writer().read;
        let mut result = Vec::new();
        let mut relation = None;
        for row in read.children::<Constraint>(Oid(2665), parent.parent.oid)? {
            if row.contype != "c" || row.connoinherit != 0 {
                continue;
            }
            if relation.is_none() {
                relation = Some(parent.binding_relation(&parent.schema)?);
            }
            let (expression, _) = read.check_expression(&row)?;
            result.push(InheritedCheck {
                parent: relation.as_ref().ok_or(Error::InvalidCatalog)?.clone(),
                state: CheckState::from_constraint(&row),
                name: row.conname,
                expression,
            });
        }
        Ok(result)
    }

    pub(super) fn attach_checks(
        &self,
        parent: &PartitionEdit,
        child: &LockedTree,
    ) -> Result<(), Error> {
        let checks = self.parent_checks(parent)?;
        if !checks.is_empty() {
            let table = if let Some(branch) = child.parents.first() {
                branch.binding_relation(&branch.schema)?
            } else {
                child.tables.first().ok_or(Error::InvalidCatalog)?.binding_relation()?
            };
            for check in checks {
                self.merge_check(&table, &check, true)?;
            }
        }
        Ok(())
    }

    pub(super) fn detach_checks(&self, child: Oid) -> Result<(), Error> {
        let w = self.writer();
        for row in w.read.children::<Constraint>(Oid(2665), child)? {
            if row.contype == "c" && row.coninhcount != 0 {
                let next = Constraint {
                    conislocal: 1,
                    coninhcount: 0,
                    ..row.clone()
                };
                w.change(Some(&row), Some(&next))?;
            }
        }
        Ok(())
    }
}
