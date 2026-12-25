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

//! DML rules persist bound statements. Resolve names, defaults and grants
//! on the statement snapshot, independently of the current search path.
use super::*;
use query::{codec::References, dml_rule::Action, DmlRule};
use sql_types::postgres::WriteKind;

/// Keep each resolved target name beside the OID we must recheck under lock.
pub struct RuleDefinition<'a> {
    pub event: WriteKind,
    pub owner: Oid,
    pub body: DmlRule<(TableName<'a>, Action)>,
}

pub type WriteRule = query::DmlRule<RuleAction>;

pub type RuleAction = Action<ActionTarget>;

/// Catalog facts used to recheck the destination and the rule owner's grants.
pub struct ActionTarget {
    pub owner: Oid,
    pub view: Option<Oid>,
    pub oid: Oid,
    pub schema: String,
    pub name: String,
}

pub(crate) fn dependencies(rule: &Rewrite, refs: &References) -> Result<Vec<DependencyEdge>> {
    let dependent = ObjectAddress::rule(rule.oid);
    let mut edges = DependencyEdge::references(dependent, refs, None)?;
    edges.push(DependencyEdge {
        dependent,
        referenced: ObjectAddress::relation(rule.ev_class),
        kind: DependencyKind::Auto,
    });
    Ok(edges)
}

impl Reader<'_> {
    pub(crate) fn rule_definition(self, rule: &Rewrite) -> Result<(DmlRule<Action>, References)> {
        if rule.ev_enabled != "O" {
            return Err(Error::InvalidCatalog);
        }
        let event = WriteKind::from_rule_code(&rule.ev_type).ok_or(Error::InvalidCatalog)?;
        DmlRule::decode(
            rule.ev_class,
            event,
            rule.is_instead != 0,
            &rule.ev_qual,
            rule.ev_action.strip_prefix(PREFIX).ok_or(Error::InvalidCatalog)?,
            &self.resolver(),
        )
        .map_err(|_| Error::InvalidCatalog)
    }

    pub(crate) fn write_rule(self, rule: &Rewrite, owner: &Class) -> Result<WriteRule> {
        let (def, _) = self.rule_definition(rule)?;
        self.resolve_actions(owner, def)
    }

    fn resolve_actions(self, owner: &Class, def: DmlRule<Action>) -> Result<WriteRule> {
        def.try_map_actions(|action| {
            let target = self.require::<Class>(action.target)?;
            if !matches!(target.relkind.as_str(), "r" | "p") {
                return Err(Error::InvalidCatalog);
            }
            Ok(RuleAction {
                target: ActionTarget {
                    owner: owner.relowner,
                    view: (owner.relkind == "v").then_some(owner.oid),
                    oid: target.oid,
                    schema: self.require::<Namespace>(target.relnamespace)?.nspname,
                    name: target.relname,
                },
                only: action.only,
                filter: action.filter,
                statement: action.statement,
            })
        })
    }
}

pub(crate) const PREFIX: &str = "DML ";

/// Restore fixed event slots on expressions bound against a single row image.
pub(crate) fn image_expression(old: bool, mut expr: query::Expr) -> query::Expr {
    expr.substitute_columns(&mut |mut var, _| {
        var.relation = if old { query::dml_rule::OLD } else { query::dml_rule::NEW };
        Some(query::Expr::Column(query::ColumnRef::Column(var)))
    });
    expr
}

impl StatementRule<Oid> {
    // The same decision must route each rule to exactly one executor, even
    // if an unconditional INSTEAD rule removes the original command.
    pub(crate) fn expands(&self) -> bool {
        self.actions.iter().all(|a| matches!(a, StatementAction::InsertDefault(_) | StatementAction::DeleteAll(_)))
    }

    pub(crate) fn into_dml(self, reader: Reader<'_>, owner: &Class) -> Result<WriteRule> {
        let condition = self.condition.map(|(old, expr)| image_expression(old, expr));
        let mut actions = Vec::new();
        for action in self.actions {
            let (target, statement) = match action {
                StatementAction::InsertDefault(oid) => (
                    oid,
                    query::BoundWrite::Insert(query::InsertValues {
                        rows: vec![Vec::new()],
                        on_conflict_do_nothing: false,
                    }),
                ),
                StatementAction::DeleteAll(oid) => {
                    (oid, query::BoundWrite::Delete(query::DeleteRows { filter: Vec::new() }))
                }
                _ => return Err(Error::InvalidCatalog),
            };
            actions.push(Action { target, only: false, filter: None, statement });
        }
        reader.resolve_actions(owner, DmlRule { instead: self.instead, condition, actions })
    }
}

impl RowRule {
    pub(crate) fn expands(&self, reader: Reader<'_>, event: &str, shared: bool) -> Result<bool> {
        let Some(dest) = &self.target else { return Ok(false) };
        if self.paths.iter().any(|p| !p.assignment.path.is_empty()) {
            return Ok(false);
        }
        // The dedicated delete join stores i64 keys. Use the ordinary
        // comparison path for other supported equality operands.
        if event == "4" && self.fields.first().is_some_and(|(_, key)| !key.return_type().is_signed_integer()) {
            return Ok(true);
        }
        // Direct row writes cannot fire rules on the destination, including
        // a DELETE that in turn archives the deleted row.
        Ok(shared || reader.require::<Class>(dest.oid)?.relhasrules != 0)
    }

    // Fast projection rules use separate OLD / NEW flags on their scalar
    // expressions. Restore the event slots when a target has rules of its own.
    pub(crate) fn into_dml(self, reader: Reader<'_>, event: WriteKind) -> Result<WriteRule> {
        let dest = self.target.ok_or(Error::InvalidCatalog)?;
        let attrs = reader.attributes(dest.oid)?;
        let statement = if event == WriteKind::Delete {
            // Stored DELETE projections encode a single equality
            // between the destination column and the OLD key expression.
            let [id] = dest.columns.as_slice() else { return Err(Error::InvalidCatalog) };
            let [(true, key)]: [_; 1] = self.fields.try_into().map_err(|_| Error::InvalidCatalog)? else {
                return Err(Error::InvalidCatalog);
            };
            let attr = attrs.iter().find(|a| a._id as u64 == *id).ok_or(Error::InvalidCatalog)?;
            let left = query::Expr::Column(query::ColumnRef::Column(query::Var {
                relation: query::dml_rule::TARGET,
                identity: query::ColumnIdentity::Catalog(query::CatalogColumnId(*id)),
                column_type: sql_types::ColumnDesc::new(attr.type_ref(reader)?, attr.attnotnull == 0),
                width: Default::default(),
                generated: false,
            }));
            let predicate = query::Predicate::Compare {
                operator: query::ComparisonOperator::Native(query::Comparison::Eq),
                comparison_type: query::ComparisonType::Value,
                left,
                right: image_expression(true, key),
            };
            query::BoundWrite::Delete(query::DeleteRows { filter: vec![predicate] })
        } else {
            Self::insert(reader, &attrs, &dest.columns, self.fields)?
        };
        Ok(DmlRule {
            instead: self.instead,
            condition: None,
            actions: vec![RuleAction {
                target: ActionTarget {
                    owner: dest.owner,
                    view: None,
                    oid: dest.oid,
                    schema: dest.schema,
                    name: dest.table,
                },
                only: false,
                filter: None,
                statement,
            }],
        })
    }

    fn insert(
        reader: Reader<'_>,
        attrs: &[Attribute],
        columns: &[u64],
        fields: Vec<(bool, query::Expr)>,
    ) -> Result<query::BoundWrite> {
        let mut rows = Vec::new();
        let mut fields = fields.into_iter();
        if columns.is_empty() {
            return Err(Error::InvalidCatalog);
        }
        while fields.len() != 0 {
            let mut row = Vec::new();
            for &id in columns {
                let (old, expr) = fields.next().ok_or(Error::InvalidCatalog)?;
                let expr = image_expression(old, expr);
                let attr = attrs.iter().find(|a| a._id as u64 == id).ok_or(Error::InvalidCatalog)?;
                row.push(query::Assignment {
                    column: query::CatalogColumnId(id),
                    target_type: attr.type_ref(reader)?,
                    value: query::AssignmentValue::Scalar(expr),
                });
            }
            rows.push(row);
        }
        Ok(query::BoundWrite::Insert(query::InsertValues { rows, on_conflict_do_nothing: false }))
    }
}
