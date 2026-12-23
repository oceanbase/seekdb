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

//! SQL namespace policy. The first matching pg_class row wins, regardless
//! of its kind. Only the consumer decides whether it can open that object.
use super::*;

mod lock;

const SYSTEM: &str = "pg_catalog";

#[derive(Clone, Copy)]
pub struct SearchPath<'a> {
    configured: &'a [String],
    user: &'a str,
    temporary: Option<&'a str>,
}

impl<'a> SearchPath<'a> {
    pub fn new(configured: &'a [String], user: &'a str) -> Self {
        Self { configured, user, temporary: None }
    }

    pub fn with_temporary(self, namespace: Option<&'a TemporaryNamespace>) -> Self {
        Self { temporary: namespace.map(TemporaryNamespace::name), ..self }
    }

    pub(super) fn can_access(self, schema: &str) -> bool {
        !temporary_schema(schema) || self.temporary == Some(schema)
    }

    fn accessible(self, schema: &'a str) -> Option<&'a str> {
        match schema {
            "pg_temp" => self.temporary,
            _ if !self.can_access(schema) => None,
            _ => Some(schema),
        }
    }

    pub(crate) fn empty() -> Self {
        Self::new(&[], "")
    }

    fn explicit(self) -> impl Iterator<Item = &'a str> {
        self.configured
            .iter()
            .filter_map(move |s| self.accessible(if s == "$user" { self.user } else { s }))
    }

    pub(super) fn lookup(self, schema: &'a str) -> impl Iterator<Item = &'a str> {
        self.relations(schema)
            .filter(move |name| !schema.is_empty() || Some(*name) != self.temporary)
    }

    // Only relations and types include the implicit temporary namespace.
    fn relations(self, schema: &'a str) -> impl Iterator<Item = &'a str> {
        let qualified = !schema.is_empty();
        let temp = self.temporary.filter(|t| !qualified && !self.explicit().any(|n| n == *t));
        let system = !qualified && !self.explicit().any(|ns| ns == SYSTEM);
        self.accessible(schema).filter(move |_| qualified).into_iter()
            .chain(temp)
            .chain(system.then_some(SYSTEM))
            .chain(self.explicit().take_while(move |_| !qualified))
    }
}

/// A name and pg_class tuple selected on one snapshot. The descriptor cache
/// stores the relation by OID, independently of the schema's current name.
pub struct ResolvedRelation<'s, 'n> {
    reader: Reader<'s>,
    name: TableName<'n>,
    class: Class,
}

impl<'s, 'p> Resolver<'s, 'p> {
    pub fn with_search_path<'a>(self, path: SearchPath<'a>) -> Resolver<'s, 'a> {
        Resolver {
            reader: self.reader,
            date_style: self.date_style,
            projected: self.projected,
            path,
        }
    }

    /// The system namespace is always searchable unless a qualifier excludes it.
    pub fn builtin_namespace(self, schema: Option<&str>) -> Result<bool> {
        match schema {
            None => Ok(true),
            Some(name) => {
                Ok(self.reader.namespace(name)?.ok_or(Error::SchemaNotFound)? == PG_CATALOG)
            }
        }
    }

    pub fn array_type_oid(self, element: Oid) -> Result<Option<Oid>> {
        let array = self.reader.require::<TypeDefinition>(element)?.typarray;
        Ok((array != Oid::INVALID).then_some(array))
    }

    pub fn array_type(self, oid: Oid) -> Result<Option<sql_types::SqlType>> {
        let row = self.reader.require::<TypeDefinition>(oid)?;
        (row.typelem != Oid::INVALID).then(|| self.resolve_type(oid, -1, row.typcollation)).transpose()
    }

    /// Domain defaults are inherited when the column has no pg_attrdef.
    /// Keep the expression on its type so DROP DEFAULT restores inheritance.
    pub fn domain_default(self, oid: Oid) -> Result<Option<query::Expr>> {
        let ty = self.reader.require::<TypeDefinition>(oid)?;
        if ty.typtype != "d" {
            return Err(Error::WrongObjectType);
        }
        ty.typdefaultbin.map(|node| {
            query::codec::decode_default(node.as_bytes(), &self).map_err(|_| Error::InvalidCatalog)
        }).transpose()
    }

    /// Resolve at execution time so stored views follow ALTER DOMAIN.
    pub fn domain_input_checks(self, oid: Oid) -> Result<Vec<crate::Check>> {
        let mut checks = Vec::new();
        self.reader.append_domain_checks(oid, 0, &mut checks)?;
        Ok(checks)
    }

    /// Resolve against the search path once. VALUE belongs to the selected
    /// domain's namespace even if a different schema is first on the path.
    pub fn resolve_domain(self, name: TableName<'_>) -> Result<(String, sql_types::SqlType)> {
        let schema = (!name.schema.is_empty()).then_some(name.schema);
        let oid = self.type_oid(schema, name.table)?.ok_or_else(|| Error::TypeNotFound(name.table.into()))?;
        let row = self.reader.require::<TypeDefinition>(oid)?;
        if row.typtype != "d" {
            return Err(Error::NotDomain(name.table.into()));
        }
        let schema = self.reader.require::<Namespace>(row.typnamespace)?;
        Ok((schema.nspname, self.resolve_type(oid, -1, row.typcollation)?))
    }

    pub fn domain_type(self, oid: Oid) -> Result<Option<sql_types::SqlType>> {
        let row = self.reader.require::<TypeDefinition>(oid)?;
        if row.typtype != "d" {
            return Ok(None);
        }
        self.resolve_type(oid, -1, row.typcollation).map(Some)
    }

    pub(crate) fn record_key(self, oid: Oid) -> Result<row_store::RecordKey> {
        let fields = self.composite_fields(oid)?.into_iter()
            .map(|(_, ty)| ty.base_type().builtin().ok_or(Error::UnsupportedConstraint))
            .collect::<Result<Vec<_>>>()?;
        row_store::RecordKey::new(fields).map_err(|_| Error::UnsupportedConstraint)
    }

    /// PostgreSQL evaluates index definitions with a restricted search path.
    /// The expression was already bound to OIDs in the caller's namespace.
    pub fn prepare_index_expression(self, mut value: query::Expr) -> Result<query::Expr> {
        if let Some(ty) = value.try_return_type().filter(|ty| ty.oid() >= Oid(crate::FIRST)) {
            self.with_search_path(SearchPath::new(&[], self.path.user)).require_type_usage(ty.oid())?;
        }
        // An unconstrained domain is a relabel of the same underlying value.
        // Retain its type in the stored expression and pg_depend. A constrained
        // domain must not bypass the normal volatility checks.
        if let query::Expr::Call { function, .. } = &mut value {
            if let query::Function::DomainCast(oid) = *function {
                if self.domain_input_checks(oid)?.is_empty() {
                    *function = query::Function::Cast;
                }
            }
        }
        Ok(value)
    }

    pub fn index_owner(self, table: Oid) -> Result<String> {
        self.user_name(self.reader.require::<Class>(table)?.relowner)
    }

    pub fn index_expression(self, value: query::Expr) -> Result<crate::IndexPart> {
        crate::IndexPart::expression(self.reader, value)
    }

    pub fn composite_fields(self, oid: Oid) -> Result<Vec<(String, sql_types::SqlType)>> {
        Ok(self.composite_slots(oid)?.into_iter().flatten().collect())
    }

    /// Preserve dropped attribute positions for records that outlive a command.
    pub fn composite_slots(self, oid: Oid) -> Result<Vec<Option<(String, sql_types::SqlType)>>> {
        let ty = self.reader.require::<TypeDefinition>(oid)?;
        if ty.typtype != "c" { return Err(Error::WrongObjectType); }
        self.reader.attributes(ty.typrelid)?.into_iter().map(|a| {
            if a.attisdropped != 0 { return Ok(None); }
            let ty = a.type_ref(self.reader)?;
            Ok(Some((a.attname, ty)))
        }).collect()
    }

    pub fn relations_in_schemas(self, schemas: &[&str], sequences: bool) -> Result<Vec<(String, String)>> {
        let mut selected = std::collections::BTreeMap::new();
        for &name in schemas {
            let ns = self.reader.acl_object(AclKind::Schema, name)?;
            self.searchable(ns, name, true)?;
            selected.insert(ns, name);
        }
        let mut targets = Vec::new();
        for class in self.reader.all::<Class>()? {
            if let Some(&schema) = selected.get(&class.relnamespace) {
                if if sequences { class.relkind == "S" } else { matches!(class.relkind.as_str(), "r" | "p" | "v" | "m" | "f") } {
                    targets.push((schema.into(), class.relname));
                }
            }
        }
        Ok(targets)
    }

    pub fn require_type_usage(self, oid: Oid) -> Result<()> {
        let allowed = self.has_object_privilege(oid, self.current_role()?,
            sql_types::postgres::acl::Privileges::USAGE, Default::default(), AclKind::Type)?;
        if !allowed.ok_or(Error::InvalidCatalog)? {
            return Err(Error::RelationPermission("type", self.format_type(oid, None)?));
        }
        Ok(())
    }

    pub fn require_execute(self, oid: Oid) -> Result<()> {
        if self.path.user.is_empty() || self.path.user == "root" { return Ok(()); }
        let row = self.reader.require::<Proc>(oid)?;
        // The initial function ACL grants EXECUTE to PUBLIC. Only an
        // explicit ACL needs to resolve the actor and inherited roles.
        if row.proacl.is_some() && !self.reader.has_acl(&row, self.current_role()?, sql_types::postgres::acl::Privileges::EXECUTE, Default::default())? {
            return Err(Error::RelationPermission(row.prokind.object_type(), row.proname));
        }
        Ok(())
    }

    pub fn current_role(self) -> Result<Oid> {
        self.reader.role_id(self.path.user)
    }

    /// Follow the same visibility rule as input lookup. A shadowed name
    /// needs qualification for the label to resolve to the same relation.
    pub fn relation_label(self, oid: Oid) -> Result<Option<String>> {
        use super::identifier::quote;
        let Some(class) = self.reader.get::<Class>(oid)? else {
            return Ok(None);
        };
        let visible = self.relation(TableName { schema: "", table: &class.relname })?;
        if visible.is_some_and(|relation| relation.oid() == oid) {
            Ok(Some(quote(class.relname)))
        } else {
            let ns = self.reader.require::<Namespace>(class.relnamespace)?;
            Ok(Some(format!("{}.{}", quote(ns.nspname), quote(class.relname))))
        }
    }

    /// Follow column ownership, independently of the expression currently
    /// stored as the default. The sequence need not retain its initial name.
    pub fn owned_sequence(self, name: TableName<'_>, column: &str) -> Result<Option<String>> {
        use super::identifier::quote;
        let oid = self.relation(name)?.ok_or(Error::TableNotFound)?.oid();
        let attr = self.reader.lookup::<Attribute>(Oid(2658), &relation_name_key(oid, column))?
            .filter(|a| a.attisdropped == 0).ok_or(Error::MissingColumn)?;
        let owner = ObjectAddress::column(oid, attr.attnum)?;
        if let Some(sequence) = self.reader.owned_sequences(owner)?.into_iter().next() {
            let schema = self.reader.require::<Namespace>(sequence.relnamespace)?;
            return Ok(Some(format!("{}.{}", quote(schema.nspname), quote(sequence.relname))));
        }
        Ok(None)
    }

    pub fn operator_class_oid(self, method: IndexMethod, name: TableName<'_>) -> Result<Option<Oid>> {
        self.class_oid(method.oid(), name)
    }

    pub fn operator_family_oid(self, method: IndexMethod, name: TableName<'_>) -> Result<Option<Oid>> {
        self.find_in_path((!name.schema.is_empty()).then_some(name.schema), |ns| {
            let key = method_key(method.oid(), name.table, ns);
            Ok(self.reader.lookup::<OperatorFamily>(Oid(2754), &key)?.map(|row| row.oid))
        })
    }

    pub fn binary_operator(self, symbol: &str, ty: Oid) -> Result<Option<Oid>> {
        self.operator_oid(None, symbol, ty, ty)
    }

    pub fn operator_oid(self, schema: Option<&str>, symbol: &str, left: Oid, right: Oid) -> Result<Option<Oid>> {
        self.find_in_path(schema, |ns| {
            Ok(self.reader.operator_by_signature(symbol, left, right, ns)?.map(|row| row.oid))
        })
    }

    pub fn operator_function(self, schema: Option<&str>, symbol: &str, left: Oid, right: Oid)
        -> Result<Option<(Oid, std::sync::Arc<query::SqlFunction>)>> {
        let Some(oid) = self.operator_oid(schema, symbol, left, right)?.filter(|id| *id >= Oid(crate::FIRST)) else {
            return Ok(None);
        };
        let op = self.reader.require::<Operator>(oid)?;
        self.load_function(self.reader.require::<Proc>(op.oprcode)?).map(|def| Some((oid, def)))
    }

    pub(super) fn class_oid(self, method: Oid, name: TableName<'_>) -> Result<Option<Oid>> {
        self.find_in_path((!name.schema.is_empty()).then_some(name.schema), |ns| {
            let key = method_key(method, name.table, ns);
            Ok(self.reader.lookup::<OperatorClass>(Oid(2686), &key)?.map(|row| row.oid))
        })
    }

    pub fn operator_class(
        self,
        method: crate::IndexMethod,
        ty: Oid,
        name: Option<TableName<'_>>,
    ) -> Result<Option<(Oid, bool)>> {
        let method = method.oid();
        let class = if let Some(name) = name {
            self.class_oid(method, name)?
        } else {
            OperatorClass::default_oid(method, ty)
        };
        let Some(oid) = class else { return Ok(None) };
        let row = self.reader.require::<OperatorClass>(oid)?;
        Ok(Some((oid, row.accepts(ty))))
    }

    pub fn range_subtype(self, oid: Oid) -> Result<Option<Oid>> {
        if let Some(ty) = oid.as_builtin() {
            return Ok(ty.sql_type().range_subtype());
        }
        Ok(self.reader.get::<RangeDefinition>(oid)?.map(|r| r.rngsubtype))
    }

    pub fn multirange_owner(self, oid: Oid) -> Result<Option<Oid>> {
        let key = i64::from(oid).to_be_bytes();
        Ok(self.reader.lookup::<RangeDefinition>(Oid(2228), &key)?.map(|r| r.rngtypid))
    }

    pub fn is_enum(self, oid: Oid) -> Result<bool> {
        Ok(self.reader.require::<TypeDefinition>(oid)?.typtype == "e")
    }

    pub fn enum_position(self, oid: Oid, label: &str) -> Result<Option<u64>> {
        Ok(self.reader.lookup::<EnumMember>(Oid(3503), &relation_name_key(oid, label))?
            .map(|row| row.enumsortorder.value() as u64))
    }

    pub fn type_oid(self, schema: Option<&str>, name: &str) -> Result<Option<Oid>> {
        self.find_in_namespaces(self.path.relations(schema.unwrap_or_default()), schema.is_some(), |ns| {
            self.named_type(ns, name)
        })
    }

    pub(super) fn find_in_path(
        self,
        schema: Option<&str>,
        lookup: impl Fn(Oid) -> Result<Option<Oid>>,
    ) -> Result<Option<Oid>> {
        self.find_in_namespaces(self.path.lookup(schema.unwrap_or_default()), schema.is_some(), lookup)
    }

    // Explicit qualification reports a denied lookup. The same namespace
    // is simply absent from an unqualified search path.
    pub(super) fn searchable(self, ns: Oid, name: &str, qualified: bool) -> Result<bool> {
        if self.path.user.is_empty() || self.path.user == "root" { return Ok(true); }
        if self.reader.schema_access(self.current_role()?, ns, sql_types::postgres::acl::Privileges::USAGE)? {
            Ok(true)
        } else if qualified {
            Err(Error::RelationPermission("schema", name.into()))
        } else {
            Ok(false)
        }
    }

    fn find_in_namespaces<'n>(
        self,
        namespaces: impl Iterator<Item = &'n str>,
        qualified: bool,
        lookup: impl Fn(Oid) -> Result<Option<Oid>>,
    ) -> Result<Option<Oid>> {
        for namespace in namespaces {
            let Some(ns) = self.reader.namespace(namespace)? else {
                if qualified {
                    return Err(Error::SchemaNotFound);
                }
                continue;
            };
            if !self.searchable(ns, namespace, qualified)? { continue; }
            if let Some(oid) = lookup(ns)? {
                return Ok(Some(oid));
            }
        }
        Ok(None)
    }

    pub fn current_schemas(self, implicit: bool) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for name in self.path.relations("") {
            if !implicit && !self.path.explicit().any(|s| s == name) { continue; }
            let Some(ns) = self.reader.namespace(name)? else { continue; };
            if !names.iter().any(|s| s == name) && self.searchable(ns, name, false)? {
                names.push(name.to_owned());
            }
        }
        Ok(names)
    }

    /// Creation and current_schema omit the implicit pg_catalog entry.
    pub fn current_schema(self) -> Result<Option<&'p str>> {
        for schema in self.path.explicit() {
            let Some(ns) = self.reader.namespace(schema)? else { continue; };
            if self.searchable(ns, schema, false)? {
                return Ok(Some(schema));
            }
        }
        Ok(None)
    }

    pub fn creation_target<'a>(self, name: TableName<'a>) -> Result<TableName<'a>>
    where
        'p: 'a,
    {
        let schema = if name.schema.is_empty() {
            self.current_schema()?.ok_or(Error::SchemaNotFound)?
        } else {
            let schema = self.path.accessible(name.schema).ok_or(Error::SchemaNotFound)?;
            self.reader.namespace(schema)?.ok_or(Error::SchemaNotFound)?;
            schema
        };
        Ok(TableName { schema, ..name })
    }

    /// A referential action already holds a write lock on the child by OID.
    /// Open its own trigger programs using the post-lock catalog snapshot.
    pub fn cascade_target(self, oid: Oid) -> Result<Relation> {
        let class = self.reader.require::<Class>(oid)?;
        let ns = self.reader.require::<Namespace>(class.relnamespace)?;
        let name = class.relname.clone();
        ResolvedRelation {
            reader: self.reader,
            class,
            name: TableName { schema: &ns.nspname, table: &name },
        }.open_for_write(self.path)
    }

    /// A stored definition already resolved the object on the catalog snapshot.
    /// Recheck the identity after locking, without searching the session path.
    pub fn stored_relation<'a>(
        self,
        source: &'a query::RelationRef<'_>,
    ) -> Result<ResolvedRelation<'s, 'a>> {
        let class = self.reader.get::<Class>(source.id)?.ok_or(Error::TableNotFound)?;
        let ns = self.reader.require::<Namespace>(class.relnamespace)?;
        if class.relname.as_bytes() != source.name || ns.nspname.as_bytes() != source.schema
            || class._revision as u64 != source.version.get()
        {
            return Err(Error::Transaction(error::transaction::Failure::StaleSchema));
        }
        let name = TableName {
            schema: std::str::from_utf8(&source.schema).map_err(|_| Error::InvalidCatalog)?,
            table: std::str::from_utf8(&source.name).map_err(|_| Error::InvalidCatalog)?,
        };
        Ok(ResolvedRelation { reader: self.reader, class, name })
    }

    pub fn relation<'a>(self, name: TableName<'a>) -> Result<Option<ResolvedRelation<'s, 'a>>>
    where
        'p: 'a,
    {
        check_name(name.table)?;
        for schema in self.path.relations(name.schema) {
            let Some(ns) = self.reader.namespace(schema)? else {
                continue;
            };
            if !self.searchable(ns, schema, !name.schema.is_empty())? { continue; }
            if let Some(class) = self.reader.class(name.table, ns)? {
                return Ok(Some(ResolvedRelation {
                    reader: self.reader,
                    name: TableName { schema, ..name },
                    class,
                }));
            }
        }
        Ok(None)
    }
}

impl<'n> ResolvedRelation<'_, 'n> {
    pub fn name(&self) -> TableName<'n> {
        self.name
    }

    pub fn oid(&self) -> Oid {
        self.class.oid
    }

    /// Authorize against the locked pg_class row. View expansion retains
    /// the immediate defining view, including for nested view references.
    pub fn authorize(
        &self, actor: Oid, via: Option<Oid>, required: sql_types::postgres::acl::Privileges,
    ) -> Result<sql_types::postgres::acl::Privileges> {
        let role = self.effective_actor(actor, via)?;
        self.reader.require_privileges(&self.class, role, required)
    }

    pub fn column_access(
        &self, actor: Oid, via: Option<Oid>, required: sql_types::postgres::acl::Privileges,
        check_reads: bool,
    ) -> Result<Option<crate::ColumnAccess>> {
        self.reader.column_access(&self.class, self.effective_actor(actor, via)?, required, check_reads)
    }

    pub(super) fn effective_actor(&self, actor: Oid, via: Option<Oid>) -> Result<Oid> {
        let role = if let Some(id) = via {
            let view = self.reader.require::<Class>(id)?;
            if view.relkind != "v" {
                return Err(Error::InvalidCatalog);
            }
            let invoker = view.enabled_option("security_invoker");
            if invoker { actor } else { view.relowner }
        } else {
            actor
        };
        Ok(role)
    }

    pub fn parent_oids(&self) -> Result<Vec<Oid>> {
        Ok(self.reader.partition_parents(&self.class)?.into_iter().rev().map(|p| p.oid).collect())
    }

    pub fn is_composite(&self) -> bool {
        self.class.relkind == "c"
    }

    pub fn of_type(&self) -> Option<Oid> {
        (self.class.reloftype != Oid::INVALID).then_some(self.class.reloftype)
    }

    pub fn is_partitioned_table(&self) -> bool {
        self.class.relkind == "p"
    }

    pub fn is_index(&self) -> bool {
        matches!(self.class.relkind.as_str(), "i" | "I")
    }

    pub fn is_system(&self) -> bool {
        self.class.oid < Oid(crate::FIRST) && self.class.relnamespace == PG_CATALOG
    }

    pub fn is_sequence(&self) -> bool {
        self.class.relkind == "S"
    }

    pub fn is_view(&self) -> bool {
        self.class.relkind == "v"
    }

    pub fn view_defaults(&self) -> Result<Vec<Option<query::Expr>>> {
        self.reader.attributes(self.oid())?.iter()
            .map(|attr| self.reader.view_default(attr)).collect()
    }

    /// Views have attribute numbers but no physical row layout.
    pub fn view_columns(&self) -> Result<Vec<(String, sql_types::SqlType)>> {
        self.reader
            .attributes(self.oid())?
            .into_iter()
            .map(|a| {
                let ty = a.type_ref(self.reader)?;
                Ok((a.attname, ty))
            })
            .collect()
    }

    pub fn revision(&self) -> Result<NonZeroU64> {
        NonZeroU64::new(self.class._revision.try_into()?).ok_or(Error::InvalidCatalog)
    }

    pub fn insert_projection(&self) -> Result<Option<crate::InsertProjection>> {
        self.rule_projection("3")
    }

    pub fn update_projection(&self) -> Result<Option<crate::InsertProjection>> {
        self.rule_projection("2")
    }

    fn rule_projection(&self, event: &str) -> Result<Option<crate::InsertProjection>> {
        if !self.is_view() {
            return Err(Error::WrongObjectType);
        }
        for rule in self.reader.children::<Rewrite>(Oid(2693), self.oid())? {
            if rule.ev_type == event {
                let action = crate::rule::InsertAction::decode(&rule)?;
                return action.project(self.reader, self.oid()).map(Some);
            }
        }
        Ok(None)
    }

    pub fn view_check_option(&self) -> Option<crate::ViewCheckOption> {
        self.class.view_check_value().and_then(crate::ViewCheckOption::parse)
    }

    /// Read the stored rule with the same snapshot and cache as pg_class.
    pub fn view_query(&self) -> Result<query::Query<'static>> {
        if (!self.is_view() && self.class.relkind != "m") || SystemView::from_oid(self.oid()).is_some() {
            return Err(Error::WrongObjectType);
        }
        self.reader
            .view_definition(&self.class)
            .map(|(query, _)| query)
    }

    pub fn table(&self) -> Result<Table> {
        if !matches!(self.class.relkind.as_str(), "r" | "m") {
            return Err(Error::WrongObjectType);
        }
        if !self.is_system() {
            return self.reader.open(&self.class);
        }
        // System layouts break the bootstrap recursion through pg_attribute.
        let reader = self.reader;
        let d = TABLES
            .iter()
            .find(|d| d.oid == self.class.oid)
            .ok_or(Error::InvalidCatalog)?;
        let tablet = d.tablet(reader.db);
        // Keep the bootstrap storage layout. Visible declarations must
        // resolve through this snapshot's pg_attribute and pg_type rows.
        let mut schema = (d.schema)();
        let mut attributes = reader.attributes(self.class.oid)?.into_iter();
        for column in schema.columns.iter_mut().filter(|c| c.definition.visible) {
            let attribute = attributes.next().ok_or(Error::InvalidCatalog)?;
            if attribute._id != column.definition.id
                || attribute.attname.as_bytes() != column.definition.name
                || attribute.attisdropped != 0
            {
                return Err(Error::InvalidCatalog);
            }
            column.definition.sql_type = Some(attribute.type_ref(reader)?);
        }
        if attributes.next().is_some() {
            return Err(Error::InvalidCatalog);
        }
        let mut indexes = Vec::new();
        for index in d.indexes.iter().filter(|i| !i.primary || i.keys.len() > 1) {
            let key = index.keys.first().ok_or(Error::InvalidCatalog)?;
            let column = &schema
                .columns
                .iter()
                .find(|c| c.definition.visible && c.definition.name == key.as_bytes())
                .ok_or(Error::InvalidCatalog)?
                .definition;
            let encoding = match column.data_type {
                catalog_types::column_history::ColumnKind::Varchar(charset::TextCollation::C) => {
                    row_store::IndexEncoding::NamePrefix
                }
                _ if index.primary && (d.oid == LargeObject::DEF.oid || d.oid == DbRoleSetting::DEF.oid) => {
                    row_store::IndexEncoding::PackedOid
                }
                _ if index.primary => row_store::IndexEncoding::PackedColumn,
                _ => row_store::IndexEncoding::BigEndianPrefix,
            };
            indexes.push(Index {
                access: crate::IndexAccess::Btree,
                exclusion: false,
                primary: index.primary,
                parts: Vec::new(),
                oid: index.oid,
                predicate: None,
                catalog_encoding: Some(encoding),
                tablet: d.index_tablet(reader.db, index),
                column: column.storage.id,
                name: index.name.as_bytes().to_vec(),
                unique: index.unique,
                nulls_not_distinct: false,
            });
        }
        Ok(Table {
            index_owner: None,
            compiler: reader.compiler,
            name: d.name.into(),
            primary_name: None,
            oid: d.oid,
            tablet,
            revision: NonZeroU64::MIN,
            schema,

            indexes,
        })
    }

    /// Use the catalog snapshot acquired after the write lock. If DDL
    /// committed while this writer waited, both triggers and procedure
    /// definitions must come from the updated snapshot.
    pub fn open_for_write(&self, path: SearchPath<'_>) -> Result<Relation> {
        if self.class.relkind == "m" { return Err(Error::WrongObjectType); }
        let mut table = self.open_with_path(Some(path))?;
        self.reader.load_triggers(&self.class, path, &mut table)?;
        Ok(table)
    }

    pub fn has_ordinary_children(&self) -> bool {
        self.class.relkind == "r" && self.class.relhassubclass != 0
    }

    pub fn open_for_scan(&self) -> Result<Relation> {
        if self.class.relispopulated == 0 {
            return Err(Error::UnpopulatedView(self.class.relname.clone()));
        }
        let mut root = self.open()?;
        if !self.has_ordinary_children() {
            return Ok(root);
        }
        let mut family = vec![root.clone()];
        let mut seen = std::collections::BTreeSet::from([self.oid()]);
        let mut cursor = 0;
        while cursor < family.len() {
            let parent = family[cursor].oid();
            cursor += 1;
            for edge in self.reader.children::<Inheritance>(Oid(2187),parent)? {
                if !seen.insert(edge.inhrelid) { continue; }
                let class = self.reader.require::<Class>(edge.inhrelid)?;
                let ns = self.reader.require::<Namespace>(class.relnamespace)?;
                let child = self.reader.cached_relation(&class,||self.reader.open(&class))?.in_schema(&ns.nspname);
                family.push(child.under_ancestor(root.codec())?);
            }
        }
        if family.len() > 1 {
            root.family = Some(family.into());
        }
        Ok(root)
    }

    pub fn open(&self) -> Result<Relation> {
        self.open_with_path(None)
    }

    fn open_with_path(&self, write: Option<SearchPath<'_>>) -> Result<Relation> {
        let descriptor = if self.class.relkind == "p" {
            self.reader.open_parent(&self.class, write)?
        } else {
            self.reader.cached_relation(&self.class, || self.table())?
        };
        let mut relation = descriptor.in_schema(self.name.schema);
        if self.class.relispartition != 0 {
            relation.ancestors = Some(self.reader.ancestor_maps(&self.class, relation.codec())?.into());
        }
        Ok(relation)
    }
}

impl Relation {
    pub fn is_system(&self) -> bool {
        self.oid() < Oid(crate::FIRST) && self.schema_name.as_ref() == SYSTEM
    }
}

impl Class {
    pub(super) fn enabled_option(&self, key: &str) -> bool {
        self.reloptions.as_deref().is_some_and(|options|
            options.trim_matches(['{', '}']).split(',').any(|item|
                item.split_once('=').is_some_and(|(name, value)| name == key &&
                    matches!(value.to_ascii_lowercase().as_str(), "on" | "true" | "1" | "yes"))))
    }
}

impl Reader<'_> {
    pub(crate) fn load_triggers(self, class: &Class, path: SearchPath<'_>, table: &mut Relation) -> Result<()> {
        if class.relhastriggers != 0 {
            let resolver = self.resolver().with_search_path(path);
            let mut triggers = Vec::new();
            for trigger in self.children::<Trigger>(Oid(2701), class.oid)? {
                if trigger.tgisinternal != 0 || !matches!(trigger.tgenabled.as_str(), "O" | "A") {
                    continue;
                }
                let function = self.require::<Proc>(trigger.tgfoid)?;
                triggers.push(crate::StatementTrigger {
                    deferred: trigger.tginitdeferred != 0,
                    inherited: trigger.tgparentid != Oid::INVALID,
                    kind: trigger.tgtype,
                    name: trigger.tgname,
                    transitions: crate::TransitionNames {
                        old: trigger.tgoldtable,
                        new: trigger.tgnewtable,
                    },
                    function_oid: trigger.tgfoid,
                    arguments: std::str::from_utf8(&trigger.tgargs)
                        .map_err(|_| Error::InvalidCatalog)?
                        .split_terminator('\0').map(str::to_owned).collect(),
                    function: resolver.function_label(trigger.tgfoid)?,
                    source: function.trigger_source()?.to_owned(),
                });
            }
            triggers.sort_unstable_by(|a, b| a.name.cmp(&b.name));
            table.triggers = Some(triggers.into());
        }
        Ok(())
    }
}
