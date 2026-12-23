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
use crate::{CheckState, DependencyEdge};
use query::{codec, Expr};

impl Constraint {
    // Only a transition changes the validation bit. The caller must queue
    // a scan before publishing a constraint that becomes enforced.
    pub(super) fn set_enforcement(&mut self, enabled: bool) {
        let state = CheckState::from_constraint(self).with_enforcement(enabled);
        self.conenforced = state.enforced().into();
        self.convalidated = state.validated().into();
    }
}

impl Reader<'_> {
    pub(crate) fn check_expression(self, row: &Constraint) -> Result<(Expr, codec::References), Error> {
        let bytes = row.conbin.as_ref().ok_or(Error::InvalidCatalog)?;
        let (values, refs) =
            codec::decode_expressions(row.conrelid, bytes.as_bytes(), &self.resolver())
                .map_err(|_| Error::InvalidCatalog)?;
        let [value] = values.try_into().map_err(|_| Error::InvalidCatalog)?;
        if !matches!(value, Expr::Null)
            && value.sql_type() != Some(sql_types::postgres::Oid::BOOL.sql_type())
        {
            return Err(Error::InvalidCatalog);
        }
        Ok((value, refs))
    }
}

pub(super) enum CheckOrigin {
    Local { no_inherit: bool },
    Inherited,
}

impl CatalogEdit<'_> {
    /// ONLY severs the direct inheritance link for the named constraint.
    /// Descendants of each immediate partition still inherit from it.
    pub fn localize_partition_constraints(
        &self,
        parent: Oid,
        checks: &[Vec<u8>],
        required: &[Vec<u8>],
    ) -> Result<(), Error> {
        let w = self.writer();
        for link in w.read.children::<Inheritance>(Oid(2187), parent)? {
            for old in w.read.children::<Constraint>(Oid(2665), link.inhrelid)? {
                if old.coninhcount != 1 { continue; }
                let keep = match old.contype.as_str() {
                    "c" => checks.iter().any(|name| name == old.conname.as_bytes()),
                    "n" if !required.is_empty() => {
                        let attr = w.read.required_column(&old)?;
                        required.iter().any(|name| name == attr.attname.as_bytes())
                    }
                    _ => false,
                };
                if keep {
                    let next = Constraint { conislocal: 1, coninhcount: 0, ..old.clone() };
                    w.change(Some(&old), Some(&next))?;
                    w.invalidate_relation(link.inhrelid)?;
                }
            }
        }
        Ok(())
    }

    pub fn replace_check(
        &self,
        table: &crate::Relation,
        stored: StoredCheck,
        expression: Expr,
    ) -> Result<Option<crate::Check>, Error> {
        let w = self.writer();
        let mut next = stored.row.clone();
        let check = crate::Check::compile(
            w.read.compiler.ok_or(Error::UnsupportedConstraint)?,
            table.oid(),
            table.codec(),
            table.virtual_columns(),
            next.conname.clone(),
            &expression,
        )?;
        let (bytes, refs) =
            codec::encode_expressions(table.oid(), vec![expression], &w.read.resolver())
                .map_err(|_| Error::UnsupportedConstraint)?;
        if refs != stored.refs || next.conrelid != table.oid() {
            return Err(Error::InvalidCatalog);
        }
        next.conbin = Some(String::from_utf8(bytes).map_err(|_| Error::InvalidCatalog)?);
        w.change(Some(&stored.row), Some(&next))?;
        Ok((next.convalidated != 0).then_some(check))
    }

    /// An ordinary descendant may already have a local definition. Unlike
    /// attaching a partition, merging must preserve its local ownership.
    pub fn merge_ordinary_check(
        &self,
        table: &crate::Relation,
        name: &str,
        expression: &Expr,
        state: CheckState,
        inherited: bool,
        scans: &mut Vec<crate::Check>,
    ) -> Result<bool, Error> {
        let w = self.writer();
        let Some(old) = w.read.children::<Constraint>(Oid(2665), table.oid())?
            .into_iter().find(|row| row.conname == name) else {
            return Ok(false);
        };
        if !inherited && (old.conislocal != 0 || old.coninhcount == 0) {
            return Ok(false);
        }
        let (bytes, _) = codec::encode_expressions(table.oid(), vec![expression.clone()], &w.read.resolver())
            .map_err(|_| Error::UnsupportedConstraint)?;
        if old.contype != "c" || old.connoinherit != 0
            || old.conbin.as_deref().map(str::as_bytes) != Some(&bytes)
        {
            return Err(Error::DuplicateConstraint(name.into(), table.name.clone()));
        }
        let conflict = |kind| Error::CheckConflict { name: name.into(), kind, table: table.name.clone() };
        let previous = CheckState::from_constraint(&old);
        let (parent, child) = if inherited { (state, previous) } else { (previous, state) };
        if parent.enforced() && !child.enforced() {
            return Err(conflict("NOT ENFORCED"));
        }
        if inherited && parent.validated() && !child.validated() {
            return Err(conflict("NOT VALID"));
        }
        let mut next = old.clone();
        if inherited {
            // The final pass recomputes the count for multiple parents.
            next.coninhcount = next.coninhcount.max(1);
        } else {
            next.conislocal = 1;
            next.conenforced = (previous.enforced() || state.enforced()).into();
            if !previous.validated() && (state.validated() || (state.enforced() && !previous.enforced())) {
                scans.push(crate::Check::compile(
                    w.read.compiler.ok_or(Error::UnsupportedConstraint)?,
                    table.oid(), table.codec(), table.virtual_columns(), name.into(), expression,
                )?);
                next.convalidated = 1;
            }
        }
        if old != next { w.change(Some(&old), Some(&next))?; }
        Ok(true)
    }

    pub fn stage_check(
        &self,
        table: &crate::Relation,
        name: Option<&str>,
        expression: Expr,
        state: CheckState,
        no_inherit: bool,
    ) -> Result<crate::Check, Error> {
        self.insert_check(table, name, expression, state, CheckOrigin::Local { no_inherit })
    }

    pub(super) fn insert_check(
        &self,
        table: &crate::Relation,
        name: Option<&str>,
        expression: Expr,
        state: CheckState,
        origin: CheckOrigin,
    ) -> Result<crate::Check, Error> {
        let w = self.writer();
        let class = &w.read.require::<Class>(table.oid())?;
        let inherited = matches!(origin, CheckOrigin::Inherited);
        let no_inherit = matches!(origin, CheckOrigin::Local { no_inherit: true });
        if no_inherit && class.relkind == "p" {
            return Err(Error::NonInheritableCheck(class.relname.clone()));
        }
        let mut check = crate::Check::compile(
            w.read.compiler.ok_or(Error::UnsupportedConstraint)?,
            table.oid(),
            table.codec(),
            table.virtual_columns(),
            String::new(),
            &expression,
        )?;
        // Expanded whole-row fields are storage dependencies, but pg_constraint
        // represents the original row variable by attribute zero.
        fn check_inputs(expr: &Expr, columns: &mut std::collections::BTreeSet<u64>) {
            match expr {
                Expr::Call { function: query::Function::WholeRow(..), .. } => { columns.insert(0); }
                Expr::Column(_) => expr.read_columns(columns),
                _ => { expr.any_child(|child| { check_inputs(child, columns); false }); }
            }
        }
        let mut inputs = std::collections::BTreeSet::new();
        check_inputs(&expression, &mut inputs);
        let has_tableoid = inputs.contains(&crate::TABLE_OID_COLUMN);
        let (bytes, refs) =
            codec::encode_expressions(class.oid, vec![expression], &w.read.resolver()).map_err(
                |e| match e {
                    codec::Error::Catalog(e) => e,
                    _ => Error::UnsupportedConstraint,
                },
            )?;
        // System attributes participate in conkey and automatic naming
        // even though they have no independently droppable storage column.
        let mut keys: Vec<_> = refs.relations[&class.oid].iter().copied().collect();
        if inputs.contains(&0) {
            keys.clear();
            keys.push(0);
            for attr in w.read.attributes(class.oid)? {
                if attr.attnum > 0 && attr.attisdropped == 0 && inputs.contains(&(attr._id as u64)) {
                    keys.push(attr.attnum.try_into().map_err(|_| Error::InvalidCatalog)?);
                }
            }
        }
        if has_tableoid {
            keys.push(crate::descriptor::TABLE_OID_ATTRIBUTE);
        }
        let generated = match keys.as_slice() {
            [num] if *num != 0 => {
                let attr = w.read.require::<Attribute>(Attribute::key_for(class.oid, *num))?;
                format!("{}_{}_check", class.relname, attr.attname)
            }
            _ => format!("{}_check", class.relname),
        };
        let conname = w.object_name(
            class,
            name.unwrap_or(&generated),
            name.is_none(),
            NameScope::Constraint,
        )?;
        let oid = w.oid()?;
        w.insert(&Constraint {
            oid,
            conname: conname.clone(),
            connamespace: class.relnamespace,
            contype: "c".into(),
            conrelid: class.oid,
            conindid: Oid::INVALID,
            condeferrable: 0,
            condeferred: 0,
            conperiod: 0,
            conparentid: Oid::INVALID,
            confrelid: Oid::INVALID,
                confkey: None, confupdtype: String::new(), confdeltype: String::new(), confdelsetcols: None, confmatchtype: String::new(),
            connoinherit: no_inherit.into(),
            contypid: Oid::INVALID, conexclop: None, conkey: format!("{{{}}}", keys.iter().map(ToString::to_string).collect::<Vec<_>>().join(",")),
            conislocal: (!inherited).into(),
            coninhcount: inherited.into(),
            conenforced: state.enforced().into(),
            convalidated: state.validated().into(),
            conbin: Some(String::from_utf8(bytes).map_err(|_| Error::InvalidCatalog)?),
        })?;
        self.lock_references(&refs)?;
        for edge in
            DependencyEdge::references(ObjectAddress::constraint(oid), &refs, Some(class.oid))?
        {
            w.record_dependency(edge.dependent, edge.referenced, edge.kind)?;
        }
        let mut next = class.clone();
        next.relchecks = class.relchecks.checked_add(1).ok_or(Error::IdExhausted)?;
        w.change(Some(class), Some(&next))?;
        check.name = conname;
        Ok(check)
    }

    pub fn validation_target(&self, rel: Oid, name: &[u8]) -> Result<ValidationTarget, Error> {
        let row = self.writer().read.children::<Constraint>(Oid(2665), rel)?
            .into_iter().find(|c| c.conname.as_bytes() == name)
            .ok_or(Error::ConstraintNotFound)?;
        match row.contype.as_str() {
            "c" => Ok(ValidationTarget::Check { inherit: row.connoinherit == 0, enforced: row.conenforced != 0 }),
            "f" => Ok(ValidationTarget::ForeignKey { id: row.oid, parent: row.confrelid }),
            "n" => Ok(ValidationTarget::NotNull(row.oid)),
            _ => Err(Error::WrongObjectType),
        }
    }

    pub fn stage_validation(
        &self,
        table: &crate::Relation,
        name: &[u8],
    ) -> Result<Option<crate::Check>, Error> {
        self.update_check(table, name, None)
    }

    pub fn stage_check_enforcement(
        &self,
        table: &crate::Relation,
        name: &[u8],
        enabled: bool,
        inherited: bool,
    ) -> Result<Option<crate::Check>, Error> {
        self.update_check(table, name, Some((enabled, inherited)))
    }

    fn update_check(
        &self,
        table: &crate::Relation,
        name: &[u8],
        enforcement: Option<(bool, bool)>,
    ) -> Result<Option<crate::Check>, Error> {
        let w = self.writer();
        let row = w
            .read
            .children::<Constraint>(Oid(2665), table.oid())?
            .into_iter()
            .find(|c| c.conname.as_bytes() == name)
            .ok_or(Error::ConstraintNotFound)?;
        if row.contype != "c" {
            return Err(Error::WrongObjectType);
        }
        let mut next = row.clone();
        if let Some((enabled, inherited)) = enforcement {
            if !enabled && row.coninhcount != 0 {
                // Ancestors are staged before descendants. A second parent
                // outside this ALTER may still require the inherited check.
                for link in w.read.inheritance_links(row.conrelid)? {
                    let required = w.read.children::<Constraint>(Oid(2665), link.inhparent)?
                        .iter().any(|parent| parent.contype == "c" && parent.conname == row.conname
                            && parent.connoinherit == 0 && parent.conenforced != 0);
                    if required {
                        if inherited {
                            return Ok(None);
                        }
                        let parent = w.read.require::<Class>(link.inhparent)?;
                        return Err(Error::EnforcedParent(row.conname, parent.relname));
                    }
                }
            }
            if enabled && inherited && row.conenforced != 0 && row.convalidated == 0 {
                return Err(Error::UnvalidatedChild(row.conname, table.name.clone()));
            }
            next.set_enforcement(enabled);
        } else {
            if row.conenforced == 0 {
                return Err(Error::CheckNotEnforced);
            }
            next.convalidated = 1;
        }
        if next == row {
            return Ok(None);
        }
        w.change(Some(&row), Some(&next))?;
        if next.conenforced == 0 {
            return Ok(None);
        }
        let (expr, _) = w.read.check_expression(&row)?;
        Ok(Some(crate::Check::compile(
            w.read.compiler.ok_or(Error::UnsupportedConstraint)?,
            table.oid(),
            table.codec(),
            table.virtual_columns(),
            row.conname,
            &expr,
        )?))
    }
}
