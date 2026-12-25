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

use super::{
    append_relation, bind_schema_expression, BindingContext, CatalogSnapshot, ColumnVisibility, Expr, Node,
    ParameterFacts, RelationLookup, ScopedTable, SourceName,
};

/// A rule's event images live outside the ordinary write target namespace.
/// Keep their fixed catalog slots even for events with a single image.
pub struct DmlRuleScope(Vec<ScopedTable<'static>>);

impl DmlRuleScope {
    pub fn new(
        owner: &catalog_types::Table,
        event: sql_types::postgres::WriteKind,
        mut context: BindingContext<'_>,
    ) -> error::Result<Self> {
        use query::dml_rule::{NEW, OLD};
        use sql_types::postgres::WriteKind;
        context.set_catalog_mode(true);
        let mut images = super::RangeTable::with_capacity(2);
        for (name, slot, excluded) in [(b"old", OLD, WriteKind::Insert), (b"new", NEW, WriteKind::Delete)] {
            if event == excluded {
                continue;
            }
            let source = SourceName {
                only: false,
                offset: None,
                schema: owner.schema.clone(),
                name: name.to_vec(),
                alias: None,
                schema_explicit: false,
                index_hints: None,
                sampling: None,
            };
            let index = append_relation(&mut images, source, Ok(RelationLookup::Table(owner.clone())), context)?
                .ok_or_else(sql_error::unsupported)?;
            images[index.0].id = slot;
        }
        Ok(Self(images.entries))
    }

    pub fn context<'a>(&'a self, mut context: BindingContext<'a>) -> BindingContext<'a> {
        context.set_catalog_mode(true);
        context.view_definition = true;
        context.rule = Some(self);
        context
    }

    pub(super) fn image(&self, name: &[u8]) -> Option<&ScopedTable<'static>> {
        self.0.iter().find(|t| t.relation.visible_name() == name)
    }

    pub fn qualification(
        &self,
        node: &Node,
        context: BindingContext<'_>,
        catalog: &(impl CatalogSnapshot + ParameterFacts),
    ) -> error::Result<Expr> {
        // Event columns are visible by name only in the rule qualification.
        // In an action, unqualified names belong to the destination.
        let expr = bind_schema_expression(node, &self.0, self.context(context), catalog, false)?;
        super::write::check_where(&expr)?;
        Ok(expr)
    }

    pub fn action_filter(
        &self,
        node: &Node,
        context: BindingContext<'_>,
        catalog: &(impl CatalogSnapshot + ParameterFacts),
    ) -> error::Result<Expr> {
        let expr = bind_schema_expression(node, &[], self.context(context), catalog, false)?;
        super::write::check_where(&expr)?;
        Ok(expr)
    }

    /// Keep ordinary actions borrowed. Only a single projected row or an
    /// event-image wildcard needs lowering before the regular write binder.
    pub fn expand_insert<'a>(&self, node: &'a Node) -> error::Result<(Option<Node>, Option<&'a Node>)> {
        let (insert, filter) = if node.insert_select().is_some() {
            node.insert_rule_projection().ok_or_else(sql_error::unsupported)?
        } else if node.insert_value_rows().is_some_and(|rows| rows.flatten().any(|n| n.wildcard_path().is_some())) {
            (node.copy_subtree(), None)
        } else {
            return Ok((None, None));
        };
        let expanded = insert
            .expand_insert_wildcards(|name| {
                let image = self.image(name)?;
                Some(
                    image
                        .columns
                        .iter()
                        .filter(|c| c.visibility == ColumnVisibility::Visible)
                        .map(|c| c.name.as_slice())
                        .collect(),
                )
            })
            .ok_or_else(sql_error::unsupported)?;
        Ok((Some(expanded), filter))
    }
}
