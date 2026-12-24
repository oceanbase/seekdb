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
mod scan;
pub use scan::{ScanDefinition, ScanSource};

const SYSTEM: &str = "pg_catalog";

#[derive(Clone, Copy)]
pub struct SearchPath<'a> {
    configured: &'a [String],
    user: &'a str,
    temporary: Option<&'a TemporaryNamespace>,
}

impl<'a> SearchPath<'a> {
    pub fn new(configured: &'a [String], user: &'a str) -> Self {
        Self { configured, user, temporary: None }
    }

    pub fn with_temporary(self, namespace: Option<&'a TemporaryNamespace>) -> Self {
        Self { temporary: namespace, ..self }
    }

    fn temporary_name(self) -> Option<&'a str> {
        self.temporary.map(TemporaryNamespace::name)
    }

    fn record_access(self, schema: &str) {
        if let Some(namespace) = self.temporary.filter(|ns| ns.name() == schema) {
            namespace.record_access();
        }
    }

    pub(super) fn can_access(self, schema: &str) -> bool {
        !temporary_schema(schema) || self.temporary_name() == Some(schema)
    }

    fn accessible(self, schema: &'a str) -> Option<&'a str> {
        match schema {
            "pg_temp" => self.temporary_name(),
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
            .filter(move |name| !schema.is_empty() || Some(*name) != self.temporary_name())
    }

    // Only relations and types include the implicit temporary namespace.
    fn relations(self, schema: &'a str) -> impl Iterator<Item = &'a str> {
        let qualified = !schema.is_empty();
        let temp = self.temporary_name().filter(|t| !qualified && !self.explicit().any(|n| n == *t));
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
            literal_output: self.literal_output,
            projected: self.projected,
            path,
        }
    }

    /// The system namespace is always searchable unless a qualifier excludes it.
    pub fn builtin_namespace(self, schema: Option<&str>) -> Result<bool> {
        match schema {
            None => Ok(true),
            Some(name) => {
                let name = self.path.accessible(name).ok_or(Error::SchemaNotFound)?;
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
        if ty.is_base_definition() { return Ok(None); }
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
        self.reader.append_domain_checks(self, oid, 0, &mut checks)?;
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

    pub fn is_domain(self, oid: Oid) -> Result<bool> {
        Ok(self.reader.require::<TypeDefinition>(oid)?.typtype == "d")
    }

    pub fn is_base_definition(self, oid: Oid) -> Result<bool> {
        Ok(self.reader.require::<TypeDefinition>(oid)?.is_base_definition())
    }

    pub fn domain_type(self, oid: Oid) -> Result<Option<sql_types::SqlType>> {
        let row = self.reader.require::<TypeDefinition>(oid)?;
        if row.typtype != "d" && !(row.is_base_definition() && row.typisdefined == 1) {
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
            if let query::Function::DomainCast(oid, _) = *function {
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

    pub fn index_expression(self, relation: Oid, value: query::Expr, options: crate::ColumnKey) -> Result<crate::IndexPart> {
        crate::IndexPart::expression(self.reader, relation, value, options)
    }

    pub fn view_source(self, view: Oid) -> Result<query::Query<'static>> {
        let class = self.reader.require::<Class>(view)?;
        self.reader.view_definition(&class).map(|(query, _)| query)
    }

    pub fn policy_predicate(
        self, table: &Relation, row: &[values::ScalarValue], definition: &str,
    ) -> error::Result<(query::Query<'static>, Vec<values::ScalarValue>)> {
        let mut query = query::codec::decode(definition.as_bytes(), &self).map_err(|_| Error::InvalidCatalog)?;
        let [query::RangeTableEntry::Table(source)] = query.relations.as_slice() else {
            return Err(Error::InvalidCatalog.into());
        };
        if source.id != table.oid() || query.filter.is_empty() { return Err(Error::InvalidCatalog.into()); }
        let slots = table.codec().columns().iter().map(|c| c.id).collect::<Vec<_>>();
        let mut args = Vec::new();
        for mut expr in crate::view::update::parameterize_filter(&mut query) {
            table.virtual_columns().expand_row(&mut expr);
            let input = self.reader.compiler.ok_or(Error::UnsupportedConstraint)?(&expr, &slots)?;
            args.push(input.evaluate(row)?);
        }
        query.relations.clear();
        query.sources.nodes.clear();
        query.sources.roots.clear();
        Ok((query, args))
    }

    pub fn view_predicate(self, view: Oid) -> Result<query::Query<'static>> {
        let mut query = self.view_source(view)?;
        crate::view::update::parameterize_filter(&mut query);
        query.relations.clear();
        query.sources.nodes.clear();
        query.sources.roots.clear();
        query.order.clear();
        query.projection = vec![query::TargetEntry {
            expression: query::Expr::Boolean(true), sql_type: Some(Oid::BOOL.sql_type()),
            source_name: Default::default(), original_name: None,
            display_name: Default::default(), from_star: false,
            explicit_alias: false, parameter_template: None,
        }];
        Ok(query)
    }

    pub fn relation_type_oid(self, relation: Oid) -> Result<Oid> {
        Ok(self.reader.require::<Class>(relation)?.reltype)
    }

    pub fn temporary_type_dependency(self, schema: &str, oid: Oid) -> Result<bool> {
        if temporary_schema(schema) || oid.is_builtin() { return Ok(false); }
        let ty = self.reader.require::<TypeDefinition>(oid)?;
        let namespace = self.reader.require::<Namespace>(ty.typnamespace)?;
        Ok(temporary_schema(&namespace.nspname))
    }

    /// Row types follow ordinary inheritance transitively, including diamonds.
    pub fn inherits_row_type(self, from: Oid, to: Oid) -> Result<bool> {
        let Some(source) = self.reader.get::<TypeDefinition>(from)? else { return Ok(false) };
        let Some(target) = self.reader.get::<TypeDefinition>(to)? else { return Ok(false) };
        if source.typtype != "c" || target.typtype != "c" { return Ok(false); }
        let mut pending = vec![source.typrelid];
        let mut seen = std::collections::BTreeSet::new();
        while let Some(rel) = pending.pop() {
            if !seen.insert(rel) { continue; }
            for edge in self.reader.inheritance_links(rel)? {
                if edge.inhparent == target.typrelid { return Ok(true); }
                pending.push(edge.inhparent);
            }
        }
        Ok(false)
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

    pub fn operator_symbol(self, oid: Oid) -> Result<String> {
        Ok(self.reader.require::<Operator>(oid)?.oprname)
    }

    pub fn operator_negator(self, oid: Oid) -> Result<Option<(Oid, String)>> {
        let link = self.reader.require::<Operator>(oid)?.oprnegate;
        if link == Oid::INVALID { return Ok(None); }
        Ok(Some((link, self.reader.require::<Operator>(link)?.oprname)))
    }

    /// Only specialize the known int4 kernel. Other support functions can
    /// define a different partition of the same physical representation.
    pub fn int4_membership(self, ty: Oid, comparison: Oid, negated: bool) -> Result<Option<(Oid, Oid)>> {
        let Some(class) = self.reader.all::<OperatorClass>()?.into_iter().find(|c|
            c.opcintype == ty && c.opcmethod == crate::opclass::HASH && c.opcdefault != 0
        ) else { return Ok(None) };
        let Some(member) = class.hash_member(self.reader)? else { return Ok(None) };
        let eq = self.reader.require::<Operator>(class.operator(self.reader, 1)?.amopopr)?;
        let selected = if negated {
            if eq.oprnegate == Oid::INVALID { return Ok(None); }
            self.reader.require::<Operator>(eq.oprnegate)?.oprcode
        } else { eq.oprcode };
        let hash = self.reader.require::<Proc>(member.amproc)?;
        use sql_types::postgres::routines::Volatility::Immutable;
        Ok((selected == comparison && hash.prolang == Oid(12) && hash.prosrc == "hashint4"
            && hash.proisstrict != 0 && hash.provolatile == Immutable
            && self.reader.require::<Proc>(eq.oprcode)?.provolatile == Immutable)
            .then_some((eq.oprcode, hash.oid)))
    }

    pub fn operator_function(self, schema: Option<&str>, symbol: &str, left: Oid, right: Oid)
        -> Result<Option<(Oid, query::Candidate)>> {
        let Some(oid) = self.operator_oid(schema, symbol, left, right)?.filter(|id| *id >= Oid(crate::FIRST)) else {
            return Ok(None);
        };
        let op = self.reader.require::<Operator>(oid)?;
        if op.oprcode == Oid::INVALID { return Err(Error::UnsupportedConstraint); }
        let proc = self.reader.require::<Proc>(op.oprcode)?;
        if proc.user_defined() {
            self.candidate(proc).map(|c| Some((oid, c)))
        } else {
            self.operator_by_oid(oid).map(query::Candidate::Builtin).map(|c| Some((oid, c)))
        }
    }

    pub(super) fn class_oid(self, method: Oid, name: TableName<'_>) -> Result<Option<Oid>> {
        self.find_in_path((!name.schema.is_empty()).then_some(name.schema), |ns| {
            let key = method_key(method, name.table, ns);
            Ok(self.reader.lookup::<OperatorClass>(Oid(2686), &key)?.map(|row| row.oid))
        })
    }

    pub fn gin_class(self, name: TableName<'_>, ty: Oid) -> Result<Option<(crate::IndexAccess, bool)>> {
        let Some(oid) = self.class_oid(crate::opclass::GIN, name)? else {
            return Ok(None);
        };
        let class = self.reader.require::<OperatorClass>(oid)?;
        let access = if oid == crate::opclass::JSONB_PATH_OPS {
            crate::IndexAccess::GinPath
        } else if oid == crate::opclass::JSONB_OPS {
            crate::IndexAccess::GinJsonb
        } else if class.is_trigram() {
            crate::IndexAccess::GinTrigram(oid)
        } else {
            return Err(Error::UnsupportedConstraint);
        };
        Ok(Some((access, class.accepts(ty))))
    }

    /// Attach policies only to this statement's relation, never to a
    /// shared descriptor. RI actions use the owner's unfiltered relation.
    pub fn secure_rows(self, table: Relation, actor: Option<Oid>) -> Result<Relation> {
        self.attach_policies(table, actor, "r")
    }

    /// A failed dispatch may be several levels below the statement
    /// target. Only grants on that particular relation protect its keys.
    pub fn can_show_partition_key(self, oid: Oid) -> Result<bool> {
        use sql_types::postgres::acl::Privileges;
        let class = self.reader.require::<Class>(oid)?;
        let actor = self.current_role()?;
        let ns = self.reader.require::<Namespace>(class.relnamespace)?;
        let name = class.relname.clone();
        let relation = ResolvedRelation {
            class, reader: self.reader, name: TableName { schema: &ns.nspname, table: &name },
        };
        if relation.policy_actor(actor, None)?.is_some() {
            return Ok(false);
        }
        let Some(grants) = self.reader.column_grants(&relation.class, actor, Privileges::SELECT, false)? else {
            return Ok(true);
        };
        let partitioned = self.reader.require::<crate::records::Partitioned>(oid)?;
        for key in partitioned.key_definitions(self.reader)? {
            let crate::partition::KeyDefinition::Column(num) = key.source else { return Ok(false) };
            let column = self.reader.require::<Attribute>((i64::from(oid) << 16) | i64::from(num))?;
            if !grants.allows(column._id.try_into()?, Privileges::SELECT) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub fn secure_write(self, table: Relation, actor: Option<Oid>, action: sql_types::postgres::acl::Privileges) -> Result<Relation> {
        use sql_types::postgres::acl::Privileges;
        let command = match action {
            Privileges::UPDATE => "w",
            Privileges::INSERT => "a",
            Privileges::DELETE => "d",
            _ => "*",
        };
        self.attach_policies(table, actor, command)
    }

    fn attach_policies(self, mut table: Relation, actor: Option<Oid>, command: &str) -> Result<Relation> {
        let Some(actor) = actor else { return Ok(table) };
        let mut policies = Vec::new();
        let slots = table.codec().columns().iter().map(|c| c.id).collect::<Vec<_>>();
        let compile = |text: &str| -> Result<Option<row_store::RowExpression>> {
            if text.is_empty() { return Ok(None); }
            let (exprs, _) = query::codec::decode_expressions(table.oid(), text.as_bytes(), &self)
                .map_err(|_| Error::InvalidCatalog)?;
            let [mut expr] = exprs.try_into().map_err(|_| Error::InvalidCatalog)?;
            for id in expr.called_functions() { self.require_execute(id)?; }
            // Row policies are compiled per statement and evaluated by the
            // storage expression evaluator, which has no session identity.
            fn bind_identity(expr: &mut query::Expr, user: &str) {
                use sql_types::postgres::routines::{Implementation,SessionFunction};
                if let query::Expr::Call { function, return_type, .. } = expr {
                    if matches!(function.implementation(), Some(Implementation::Session(SessionFunction::User))) {
                        *expr = query::Expr::Literal(Box::new(query::Literal {
                            bytes: user.as_bytes().into(), return_type: return_type.clone(), form: query::LiteralForm::Text,
                        }));
                        return;
                    }
                }
                expr.for_each_child_mut(|child| bind_identity(child,user));
            }
            bind_identity(&mut expr,self.path.user);
            table.virtual_columns().expand_row(&mut expr);
            Ok(Some(self.reader.compiler.ok_or(Error::UnsupportedConstraint)?(&expr, &slots)?))
        };
        for policy in self.reader.children::<Policy>(Oid(3258), table.oid())? {
            if policy.polcmd != "*" && policy.polcmd != command { continue; }
            let mut applies = false;
            for id in policy.polroles.trim_matches(['{', '}']).split(',') {
                let role = Oid(id.parse().map_err(|_| Error::InvalidCatalog)?);
                if role == Oid::INVALID || self.reader.role_privilege(actor, role, "USAGE")? {
                    applies = true;
                    break;
                }
            }
            if applies {
                let (check, check_query) = if query::codec::is_query_definition(policy.polwithcheck.as_bytes()) {
                    (None, Some(policy.polwithcheck))
                } else {
                    (compile(&policy.polwithcheck)?, None)
                };
                policies.push(crate::relation::RowPolicy {
                    name: policy.polname, permissive: policy.polpermissive != 0,
                    using: compile(&policy.polqual)?, check, check_query,
                });
            }
        }
        policies.sort_by(|a, b| a.name.cmp(&b.name));
        table.policies = Some(policies.into());
        Ok(table)
    }

    pub fn native_btree_order(self, oid: Oid) -> Result<bool> {
        if oid < Oid(crate::FIRST) { return Ok(false); }
        let class = self.reader.require::<OperatorClass>(oid)?;
        if class.opcmethod != crate::opclass::BTREE { return Ok(false); }
        let support = class.support(self.reader)?.amproc;
        Ok(crate::IndexMethod::native_integer_order(support)
            || crate::IndexMethod::native_array_order(class.opcintype, &self.reader.require::<Proc>(support)?))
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

    /// New values of an existing type cannot be used in indexes before
    /// commit. A rename keeps its member OID, even when the label changed.
    pub fn enum_value_safe(self, ty: Oid, member: Oid) -> Result<bool> {
        let read = self.reader;
        Ok(!read.snapshot.inserted_here(
            EnumMember::DEF.tablet(read.db), &row_store::key(i64::from(member)),
        )? || read.snapshot.inserted_here(
            TypeDefinition::DEF.tablet(read.db), &row_store::key(i64::from(ty)),
        )?)
    }

    pub fn enum_position(self, oid: Oid, label: &str) -> Result<Option<u64>> {
        Ok(self.reader.lookup::<EnumMember>(Oid(3503), &relation_name_key(oid, label))?
            .map(|row| row.enumsortorder.value() as u64))
    }

    /// Function notation uses the routine search path, including when a
    /// one-argument call resolves to a type coercion.
    pub fn call_type_oid(self, schema: Option<&str>, name: &str) -> Result<Option<Oid>> {
        self.find_in_path(schema, |ns| self.named_type(ns, name))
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
                self.path.record_access(namespace);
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
        self.path.record_access(schema);
        Ok(TableName { schema, ..name })
    }

    pub fn temporary_view_dependency(
        self, schema: &str, tree: &query::Query<'_>,
    ) -> Result<Option<(&'p str, &'static str, String)>> {
        let Some(temp) = self.path.temporary_name().filter(|&temp| temp != schema) else {
            return Ok(None);
        };
        let mut sources = Vec::new();
        tree.relation_sources(&mut sources);
        for oid in sources.into_iter().map(|(id, _)| id).chain(tree.regclass_constants()) {
            if let Some(class) = self.reader.get::<Class>(oid)?.filter(|c| c.relpersistence == "t") {
                let kind = match class.relkind.as_str() {
                    "v" => "view",
                    "S" => "sequence",
                    _ => "table",
                };
                return Ok(Some((temp, kind, class.relname)));
            }
        }
        Ok(None)
    }

    /// Resolve at commit so a rename follows the original object and a
    /// dropped temporary table never targets a replacement with the same name.
    pub fn temporary_table_name(self, namespace: &crate::TemporaryNamespace, oid: Oid, storage_only: bool) -> Result<Option<String>> {
        let Some(class) = self.reader.get::<Class>(oid)? else { return Ok(None) };
        if storage_only && class.relkind != "r" { return Ok(None); }
        let schema = self.reader.require::<Namespace>(class.relnamespace)?;
        Ok((schema.nspname == namespace.name()).then_some(class.relname))
    }

    /// A referential action already holds a write lock on the child by OID.
    /// Open its own trigger programs using the post-lock catalog snapshot.
    pub fn cascade_target(self, oid: Oid) -> Result<Relation> {
        self.referential_target(oid).map(|(table, _)| table)
    }

    /// The internal referential command runs with the child owner's rights.
    pub fn referential_target(self, oid: Oid) -> Result<(Relation, Oid)> {
        let class = self.reader.require::<Class>(oid)?;
        let owner = class.relowner;
        let ns = self.reader.require::<Namespace>(class.relnamespace)?;
        let name = class.relname.clone();
        ResolvedRelation {
            reader: self.reader,
            class,
            name: TableName { schema: &ns.nspname, table: &name },
        }.open_for_write(self.path).map(|table| (table, owner))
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
        self.path.record_access(name.schema);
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
                self.path.record_access(schema);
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
    pub fn is_temporary(&self) -> bool {
        temporary_schema(self.name.schema)
    }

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

    /// A RETURNING projection may have no references to the written
    /// table. Defer the SELECT decision until the references are bound.
    pub fn returning_grants(&self, actor: Oid) -> Result<Option<crate::ColumnAccess>> {
        self.reader.column_grants(&self.class, actor, sql_types::postgres::acl::Privileges::SELECT, false)
    }

    /// A view update checks each mapped assignment as it descends
    /// through the view chain, including when there are no grants.
    pub fn mapped_update_grants(&self, actor: Oid, via: Oid) -> Result<Option<crate::ColumnAccess>> {
        self.reader.column_grants(&self.class, self.effective_actor(actor, Some(via))?,
            sql_types::postgres::acl::Privileges::UPDATE, true)
    }

    pub fn policy_actor(&self, actor: Oid, via: Option<Oid>) -> Result<Option<Oid>> {
        if self.class.relrowsecurity == 0 { return Ok(None); }
        let user = self.effective_actor(actor, via)?;
        if self.reader.superuser(user)? || (self.class.relforcerowsecurity == 0
            && self.reader.role_privilege(user, self.class.relowner, "USAGE")?) {
            return Ok(None);
        }
        Ok(Some(user))
    }

    pub(super) fn effective_actor(&self, actor: Oid, via: Option<Oid>) -> Result<Oid> {
        let role = if let Some(id) = via {
            let view = self.reader.require::<Class>(id)?;
            if !matches!(view.relkind.as_str(), "v" | "m") {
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

    pub fn is_partitioned_index(&self) -> bool {
        self.class.relkind == "I"
    }

    pub fn is_index(&self) -> bool {
        matches!(self.class.relkind.as_str(), "i" | "I")
    }

    pub fn is_system(&self) -> bool {
        self.class.oid < Oid(crate::FIRST) && self.class.relnamespace == PG_CATALOG
    }

    pub fn is_toast(&self) -> bool {
        self.class.relkind == "t"
    }

    pub fn is_sequence(&self) -> bool {
        self.class.relkind == "S"
    }

    pub fn is_materialized_view(&self) -> bool {
        self.class.relkind == "m"
    }

    pub fn is_populated(&self) -> bool {
        self.class.relispopulated != 0
    }

    pub fn is_foreign_table(&self) -> bool {
        self.class.relkind == "f"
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

    pub fn recursive_insert_rule(&self) -> Result<bool> {
        if self.class.relhasrules != 0 && !self.is_view() {
            for rule in self.reader.children::<Rewrite>(Oid(2693), self.oid())? {
                if rule.ev_type == "3" && rule.is_instead != 0 && rule.ev_action.starts_with("INSERT ") && crate::rule::InsertAction::decode(&rule)?.target == self.oid() {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    pub fn has_write_rules(&self) -> Result<bool> {
        Ok(self.class.relhasrules != 0 && self.reader.children::<Rewrite>(Oid(2693), self.oid())?
            .iter().any(|rule| rule.ev_type != "1" && rule.ev_enabled == "O"))
    }

    pub fn view_rule_target(&self, rule: &crate::ViewRule) -> Result<crate::RuleTarget> {
        let dest = self.reader.require::<Class>(rule.target)?;
        Ok(crate::RuleTarget {
            oid: dest.oid, owner: self.class.relowner,
            schema: self.reader.require::<Namespace>(dest.relnamespace)?.nspname,
            table: dest.relname, columns: rule.assignments.iter().map(|(id, _)| *id).collect(),
        })
    }

    /// Resolve the function from the write snapshot so a replacement
    /// takes effect even for an existing trigger.
    pub fn view_rule(&self, event: crate::TriggerEvent) -> Result<Option<crate::ViewRule>> {
        let code = match event {
            crate::TriggerEvent::Insert => "3", crate::TriggerEvent::Update => "2",
            crate::TriggerEvent::Delete => "4", _ => return Ok(None),
        };
        for rule in self.reader.children::<Rewrite>(Oid(2693), self.oid())? {
            if rule.ev_type == code && rule.ev_enabled == "O" && rule.ev_action.starts_with("VIEW ") {
                return Ok(Some(crate::rule::StoredViewRule::load(self.reader, &rule)?.0));
            }
        }
        Ok(None)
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
            if rule.ev_type == event && rule.ev_action.starts_with("INSERT ") {
                let action = crate::rule::InsertAction::decode(&rule)?;
                return action.project(self.reader, self.oid()).map(Some);
            }
        }
        Ok(None)
    }

    pub fn view_check_option(&self) -> Option<crate::ViewCheckOption> {
        self.class.view_check_value().and_then(crate::ViewCheckOption::parse)
    }

    pub fn view_source_has_rowid(&self, query: &query::Query<'_>) -> Result<bool> {
        crate::ViewMapping::rowid_source(self.reader, query)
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
        if self.class.relkind == "f" {
            return Err(self.reader.missing_foreign_handler(self.class.oid)?);
        }
        if self.class.relkind != "r" && !self.is_materialized_view() {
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
        let mut schema = d.schema();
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
                timing: Default::default(),
                access: crate::IndexAccess::Btree,
                exclusion: false,
                primary: index.primary,
                parts: Vec::new(),
                oid: index.oid,
                predicate: None,
                ready: true, catalog_encoding: Some(encoding),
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
            record_types: Vec::new(),
            name: d.name.into(),
            primary_name: None,
            primary_index_oid: None,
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
        let mut table = self.open_with(Some(path))?;
        table.has_rules = self.class.relhasrules != 0;
        if self.class.relhastriggers != 0 {
            table.triggers = Some(self.trigger_descriptors(path, table.codec().columns())?.into());
        }
        Ok(table)
    }

    pub fn trigger_descriptors(
        &self, path: SearchPath<'_>, attributes: &[catalog_types::Column],
    ) -> Result<Vec<crate::TriggerDescriptor>> {
        if self.class.relhastriggers == 0 { return Ok(Vec::new()); }
        let resolver = self.reader.resolver().with_search_path(path);
        let mut triggers = Vec::new();
        for trigger in self.reader.children::<Trigger>(Oid(2701), self.oid())? {
            if trigger.tgisinternal != 0 {
                continue;
            }
            let function = self.reader.require::<Proc>(trigger.tgfoid)?;
            let mut columns = Vec::new();
            for attr in trigger.update_attributes(self.reader)? {
                columns.push(if self.is_view() { attr.attnum as u64 } else { u64::try_from(attr._id)? });
                if !attr.attgenerated.is_empty() {
                    let value = self.reader.attribute_default(self.oid(), attr.attnum)?;
                    let expr = resolver.generation_expression(self.oid(), value.adbin.as_bytes())?;
                    for input in attributes {
                        if expr.references_column(query::CatalogColumnId(input.id)) {
                            columns.push(input.id);
                        }
                    }
                }
            }
            triggers.push(crate::TriggerDescriptor {
                oid: trigger.oid,
                definer: (function.prosecdef != 0).then_some(function.proowner),
                inherited: trigger.tgparentid != Oid::INVALID,
                mode: sql_types::postgres::TriggerMode::from_code(&trigger.tgenabled).ok_or(Error::InvalidCatalog)?,
                constraint: trigger.tgconstraint,
                constraint_timing: if trigger.tginitdeferred != 0 { crate::ConstraintTiming::Deferred }
                    else if trigger.tgdeferrable != 0 { crate::ConstraintTiming::Deferrable }
                    else { crate::ConstraintTiming::Immediate },
                name: trigger.tgname.clone(),
                kind: trigger.tgtype,
                condition: trigger.qualification(self.reader)?.map(|(expr, _)| std::sync::Arc::new(expr)),
                columns,
                arguments: std::str::from_utf8(&trigger.tgargs)
                    .map_err(|_| Error::InvalidCatalog)?
                    .split_terminator('\0').map(str::to_owned).collect(),
                function: trigger.tgfoid,
                program: function.trigger_program()?,
                old_table: trigger.tgoldtable.clone(),
                new_table: trigger.tgnewtable.clone(),
            });
        }
        triggers.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        Ok(triggers)
    }

    pub fn is_ordinary_child(&self) -> Result<bool> {
        Ok(self.class.relispartition == 0 && !self.reader.inheritance_links(self.class.oid)?.is_empty())
    }

    /// PostgreSQL expands an inheritance target before discovering the
    /// current set of members. The root remains a member after the last drop.
    pub fn inheritance_target(&self) -> bool {
        self.class.relkind == "r" && self.class.relhassubclass != 0
    }

    pub fn has_ordinary_children(&self) -> Result<bool> {
        // relhassubclass may remain set after the last child goes away.
        // Binding and opening the scan must agree on the hidden key layout.
        Ok(self.inheritance_target()
            && !self.reader.children::<Inheritance>(Oid(2187), self.class.oid)?.is_empty())
    }

    pub fn open_for_scan(&self) -> Result<Relation> {
        if self.class.relispopulated == 0 {
            return Err(Error::UnpopulatedView(self.class.relname.clone()));
        }
        let root = self.open()?;
        if !self.has_ordinary_children()? {
            return Ok(root);
        }
        self.reader.with_descendants(root)
    }
}

impl Reader<'_> {
    fn with_descendants(self, mut root: Relation) -> Result<Relation> {
        let mut family = vec![root.clone()];
        let mut seen = std::collections::BTreeSet::from([root.oid()]);
        let mut cursor = 0;
        while cursor < family.len() {
            let parent = family[cursor].oid();
            cursor += 1;
            for edge in self.children::<Inheritance>(Oid(2187),parent)? {
                if !seen.insert(edge.inhrelid) { continue; }
                let class = self.require::<Class>(edge.inhrelid)?;
                let ns = self.require::<Namespace>(class.relnamespace)?;
                let child = self.cached_relation(&class,||self.open(&class))?.in_schema(&ns.nspname);
                family.push(child.under_ancestor(root.codec())?);
            }
        }
        if family.len() > 1 {
            root.family = Some(family.into());
        }
        Ok(root)
    }

}

impl ResolvedRelation<'_, '_> {
    pub fn open(&self) -> Result<Relation> {
        self.open_with(None)
    }

    fn open_with(&self, write: Option<SearchPath<'_>>) -> Result<Relation> {
        let descriptor = if self.class.relkind == "p" {
            self.reader.open_parent_with(&self.class, |class, leaf| {
                if let Some(path) = write.filter(|_| class.relhastriggers != 0) {
                    let child = ResolvedRelation {
                        reader: self.reader,
                        class: class.clone(),
                        name: TableName { schema: &leaf.schema_name, table: &class.relname },
                    };
                    leaf.triggers = Some(child.trigger_descriptors(path, leaf.codec().columns())?.into());
                }
                Ok(())
            })?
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

impl Resolver<'_, '_> {
    pub fn statement_rule(self, oid: Oid, event: crate::TriggerEvent) -> Result<Option<crate::StatementRule<Oid>>> {
        let code = crate::rule::event_code(event)?;
        let (rules, shared) = self.event_rules(oid, code)?;
        for rule in rules {
            if rule.ev_action.starts_with("STMT ") {
                let statement = crate::rule::StoredStatementRule::load(self.reader, &rule)?.0;
                if !shared || !statement.actions.is_empty() {
                    return Ok(Some(statement));
                }
            }
        }
        Ok(None)
    }

    pub fn table_update_rule(self, oid: Oid, event: crate::TriggerEvent) -> Result<Option<crate::ViewRule>> {
        let code = match event {
            crate::TriggerEvent::Delete => "4", crate::TriggerEvent::Insert => "3",
            _ => return Ok(None),
        };
        for rule in self.reader.children::<Rewrite>(Oid(2693), oid)? {
            if rule.ev_type == code && rule.ev_enabled == "O" && rule.ev_action.starts_with("VIEW ") {
                let (action, _) = crate::rule::StoredViewRule::load(self.reader, &rule)?;
                if action.target == oid { return Ok(Some(action)); }
            }
        }
        Ok(None)
    }

    /// A rewrite action sees the proposed NEW values before BEFORE ROW
    /// triggers or storage normalization. Both kinds of generated columns
    /// are expressions over that input. OLD still reads stored values.
    pub fn rule_new_columns(self, table: &Relation) -> Result<query::VirtualColumns> {
        if table.generated_columns().is_empty() {
            return Ok(table.virtual_columns().clone());
        }
        let class = self.reader.require::<Class>(table.oid())?;
        let schema = self.reader.column_schema(&class)?;
        let mut expressions = std::collections::BTreeMap::new();
        for column in &schema.columns {
            if column.lifetime.contains(schema.generation) && column.definition.generated {
                let storage = &column.definition.storage;
                let expr = self.generation_expression(table.oid(), &storage.current_default)?;
                expressions.insert(storage.id, crate::expression::specialize_tableoid(&expr, table.oid()).into_owned());
            }
        }
        Ok(query::VirtualColumns::new(expressions))
    }

    fn event_rules(self, oid: Oid, event: &str) -> Result<(Vec<Rewrite>, bool)> {
        let mut rules = self.reader.children::<Rewrite>(Oid(2693), oid)?;
        rules.retain(|r| r.ev_type == event && r.ev_enabled == "O");
        rules.sort_by(|a, b| a.rulename.cmp(&b.rulename));
        // A standalone NOTHING may have been stored before a projection
        // was added. Both must participate in the same ordered expansion.
        let mut shared = rules.iter().any(|r| r.ev_action.starts_with(crate::dml_rule::PREFIX));
        if !shared && rules.len() > 1 && rules.iter().any(|r| r.ev_action.starts_with("ROW ")) {
            for rule in rules.iter().filter(|r| r.ev_action.starts_with("STMT ")) {
                if crate::rule::StoredStatementRule::load(self.reader, rule)?.0.actions.is_empty() {
                    shared = true;
                    break;
                }
            }
        }
        Ok((rules, shared))
    }

    pub fn row_rules(self, oid: Oid, event: crate::TriggerEvent) -> Result<Vec<crate::RowRule>> {
        let mut actions = Vec::new();
        let code = match event {
            crate::TriggerEvent::Delete => "4",
            crate::TriggerEvent::Update => "2",
            crate::TriggerEvent::Insert => "3",
            crate::TriggerEvent::Truncate => return Ok(actions),
        };
        let (rules, shared) = self.event_rules(oid, code)?;
        for rule in rules {
            if rule.ev_action.starts_with("ROW ") {
                let action = crate::rule::StoredRowRule::load(self.reader, &rule)?.0;
                if !action.expands(self.reader, code, shared)? {
                    actions.push(action);
                }
            }
        }
        Ok(actions)
    }
}

impl Resolver<'_, '_> {
    pub fn dml_rules(self, oid: Oid, event: query::WriteKind) -> Result<Vec<crate::WriteRule>> {
        let owner = self.reader.require::<Class>(oid)?;
        let (rules, shared) = self.event_rules(oid, event.rule_code())?;
        let mut actions = Vec::new();
        for rule in rules {
            if rule.ev_action.starts_with(crate::dml_rule::PREFIX) {
                actions.push(self.reader.write_rule(&rule, &owner)?);
            } else if shared && rule.ev_action.starts_with("STMT ") {
                let statement = crate::rule::StoredStatementRule::load(self.reader, &rule)?.0;
                if statement.actions.is_empty() {
                    let condition = statement.condition.map(|(old, expr)| crate::dml_rule::image_expression(old, expr));
                    actions.push(query::DmlRule { instead: statement.instead, condition, actions: Vec::new() });
                }
            } else if rule.ev_action.starts_with("ROW ") {
                let row = crate::rule::StoredRowRule::load(self.reader, &rule)?.0;
                if row.expands(self.reader, &rule.ev_type, shared)? {
                    actions.push(row.into_dml(self.reader)?);
                }
            }
        }
        Ok(actions)
    }
}
