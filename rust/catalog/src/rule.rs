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

/// UPDATE rule values that refer to the complete named composite.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub enum ImageExpression {
    Row { old: bool },
    Compare { op: sql_types::postgres::Comparison, pairs: Vec<(bool, bool)> },
}

impl ImageExpression {
    pub(crate) fn result(&self, row: Oid) -> Result<Oid> {
        match self {
            Self::Row { .. } => Ok(row),
            Self::Compare { op, pairs } if !pairs.is_empty()
                && sql_types::postgres::Comparison::STANDARD.contains(op) => Ok(Oid::BOOL),
            _ => Err(Error::InvalidCatalog),
        }
    }

    pub(crate) fn sql(&self, name: &str) -> String {
        let image = |old| format!("{}.*::{name}", if old { "old" } else { "new" });
        match self {
            Self::Row { old } => image(*old),
            Self::Compare { op, pairs } => {
                let left = pairs.iter().map(|p| image(p.0)).collect::<Vec<_>>().join(", ");
                let right = pairs.iter().map(|p| image(p.1)).collect::<Vec<_>>().join(", ");
                format!("(ROW({left}) {} ROW({right}))", op.symbol())
            }
        }
    }
}

pub struct InsertProjection {
    pub images: Vec<ImageExpression>,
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

#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum RuleOutput<T = u64> {
    None, Row, Old, New, Columns(Vec<T>),
    // Physical column identifiers are scoped by their owning relation.
    Joined { source: Oid, key: u64, fields: Vec<(Oid, u64)> },
}

impl<T> RuleOutput<T> {
    pub(crate) fn map_fields<U>(self, field: impl Fn(T) -> Result<U>) -> Result<RuleOutput<U>> {
        Ok(match self {
            Self::None => RuleOutput::None,
            Self::Row => RuleOutput::Row,
            Self::Old => RuleOutput::Old,
            Self::New => RuleOutput::New,
            Self::Joined { source, key, fields } => RuleOutput::Joined { source, key, fields },
            Self::Columns(ids) => RuleOutput::Columns(ids.into_iter().map(field).collect::<Result<_>>()?),
        })
    }
}

/// A row-preserving view action. The key equates a destination attribute
/// to an OLD attribute. Assignments are expressed over NEW.
#[derive(Clone)]
pub struct ViewRule {
    pub event: TriggerEvent,
    pub instead: bool,
    pub target: Oid,
    pub key: Option<(u64, u64)>,
    /// Destination attributes matched against the submitted NEW image.
    pub new_keys: Vec<(u64, u64)>,
    pub assignments: Vec<(u64, query::Expr)>,
    pub condition: Option<query::Expr>,
    pub output: RuleOutput,
    pub exists_alias: Option<String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct StoredViewRule {
    pub target: Oid,
    pub key: Option<(i64, i64)>,
    #[serde(default)]
    pub new_keys: Vec<(i64, i64)>,
    pub attributes: Vec<i64>,
    pub values: Option<String>,
    pub output: RuleOutput<i64>,
    // The expansion of RETURNING * belongs to the creation-time row type.
    pub expanded: Vec<i64>,
    pub exists_alias: Option<String>,
}

// Rules persist attribute numbers. The write binder addresses view columns
// by position and stored columns by their physical catalog identifier.
pub(crate) fn rule_column(target: &Class, attr: &Attribute) -> u64 {
    if target.relkind == "v" { attr.attnum as u64 } else { attr._id as u64 }
}

impl StoredViewRule {
    pub(crate) fn load(reader: Reader<'_>, rule: &Rewrite) -> Result<(ViewRule, Vec<DependencyEdge>)> {
        let data = rule.ev_action.strip_prefix("VIEW ").ok_or(Error::InvalidCatalog)?;
        let stored: Self = serde_json::from_str(data).map_err(|_| Error::InvalidCatalog)?;
        let event = match rule.ev_type.as_str() {
            "2" => TriggerEvent::Update, "3" => TriggerEvent::Insert, "4" => TriggerEvent::Delete,
            _ => return Err(Error::InvalidCatalog),
        };
        let mut refs = query::codec::References::default();
        let mut read = |code: &str| -> Result<Vec<query::Expr>> {
            let (fields, used) = crate::expression::load_expressions(&reader.resolver(), rule.ev_class, code)?;
            refs.merge(used);
            Ok(fields)
        };
        let condition = if rule.ev_qual == "<>" { None } else {
            let mut fields = read(&rule.ev_qual)?;
            if fields.len() != 1 || fields[0].sql_type() != Some(Oid::BOOL.sql_type()) {
                return Err(Error::InvalidCatalog);
            }
            fields.pop()
        };
        let fields = stored.values.as_deref().map(read).transpose()?.unwrap_or_default();
        let table_update = stored.target == rule.ev_class;
        if fields.len() != stored.attributes.len() { return Err(Error::InvalidCatalog); }
        if !stored.new_keys.is_empty() {
            if table_update || event != TriggerEvent::Update || rule.is_instead == 0
                || fields.is_empty() || stored.key.is_some() || stored.exists_alias.is_some()
                || condition.is_some() || stored.output != RuleOutput::None
            { return Err(Error::InvalidCatalog); }
        } else if table_update {
            if fields.is_empty() || stored.key.is_none_or(|(dest, src)| dest != src)
                || condition.is_some() || rule.is_instead == 0
                || !(stored.output == RuleOutput::None || (event == TriggerEvent::Delete && stored.output == RuleOutput::Row))
                || !matches!((event, &stored.exists_alias),
                    (TriggerEvent::Insert, Some(_)) | (TriggerEvent::Delete, None))
            { return Err(Error::InvalidCatalog); }
        } else if matches!(event, TriggerEvent::Delete) != fields.is_empty()
            || matches!(event, TriggerEvent::Insert) != stored.key.is_none() || stored.exists_alias.is_some()
        { return Err(Error::InvalidCatalog); }
        let target = reader.require::<Class>(stored.target)?;
        let field = |number: i64| -> Result<u64> {
            let attr = reader.require::<Attribute>((i64::from(stored.target) << 16) | number)?;
            if attr.attisdropped != 0 { return Err(Error::InvalidCatalog); }
            Ok(rule_column(&target, &attr))
        };
        let mut assignments = Vec::new();
        for (&num, expr) in stored.attributes.iter().zip(fields) {
            assignments.push((field(num)?, expr));
        }
        let mut attributes = stored.attributes;
        for num in stored.expanded {
            field(num)?;
            if !attributes.contains(&num) { attributes.push(num); }
        }
        if let RuleOutput::Columns(output) = &stored.output {
            for &id in output {
                if !attributes.contains(&id) { attributes.push(id); }
            }
        }
        let output = stored.output.map_fields(field)?;
        let key = if let Some((num, old)) = stored.key {
            if !attributes.contains(&num) { attributes.push(num); }
            Some((field(num)?, old.try_into()?))
        } else { None };
        let mut new_keys = Vec::with_capacity(stored.new_keys.len());
        for &(dest, source) in &stored.new_keys {
            let attr = reader.require::<Attribute>((i64::from(rule.ev_class) << 16) | source)?;
            if attr.attisdropped != 0 || source <= 0 { return Err(Error::InvalidCatalog); }
            if !attributes.contains(&dest) { attributes.push(dest); }
            new_keys.push((field(dest)?, source.try_into()?));
        }
        let mut deps = InsertAction { target: stored.target, attributes, values: None }.dependencies(rule, &refs)?;
        if let RuleOutput::Joined { source, key, fields } = &output {
            if table_update || *source == stored.target || event != TriggerEvent::Update
                || rule.is_instead == 0 || condition.is_some() || fields.is_empty()
            { return Err(Error::InvalidCatalog); }
            let left = reader.attributes(stored.target)?;
            let right = reader.attributes(*source)?;
            for &(oid, id) in fields.iter().chain(std::iter::once(&(*source, *key))) {
                if oid != *source && oid != stored.target { return Err(Error::InvalidCatalog); }
                let attrs = if oid == stored.target { &left } else { &right };
                let attr = attrs.iter().find(|a| a._id as u64 == id && a.attisdropped == 0 && a.attnum > 0)
                    .ok_or(Error::InvalidCatalog)?;
                let edge = DependencyEdge {
                    dependent: ObjectAddress::rule(rule.oid),
                    referenced: ObjectAddress::column(oid, attr.attnum)?,
                    kind: DependencyKind::Normal,
                };
                if !deps.contains(&edge) { deps.push(edge); }
            }
        }
        for (_, old) in stored.key.into_iter().chain(stored.new_keys) {
            let edge = DependencyEdge {
                dependent: ObjectAddress::rule(rule.oid),
                referenced: ObjectAddress::column(rule.ev_class, old)?,
                kind: DependencyKind::Normal,
            };
            if !deps.contains(&edge) { deps.push(edge); }
        }
        Ok((ViewRule { event, target: stored.target, instead: rule.is_instead != 0,
            key, new_keys, assignments, condition, output, exists_alias: stored.exists_alias }, deps))
    }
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
            let edge = DependencyEdge {
                dependent,
                referenced: ObjectAddress::column(self.target, num)?,
                kind: DependencyKind::Normal,
            };
            if !deps.contains(&edge) {
                deps.push(edge);
            }
        }
        for edge in DependencyEdge::references(dependent, refs, None)? {
            if !deps.contains(&edge) {
                deps.push(edge);
            }
        }
        Ok(deps)
    }

    pub(crate) fn images(&self) -> Result<Vec<ImageExpression>> {
        let Some(values) = &self.values else { return Ok(vec![]) };
        let images: Vec<ImageExpression> = serde_json::from_str(values).map_err(|_| Error::InvalidCatalog)?;
        if images.is_empty() || images.len() != self.attributes.len() {
            return Err(Error::InvalidCatalog);
        }
        Ok(images)
    }

    pub(crate) fn project(&self, read: Reader<'_>, view: Oid) -> Result<InsertProjection> {
        let target = read.require::<Class>(self.target)?;
        let schema = read.require::<Namespace>(target.relnamespace)?.nspname;
        let source = read.attributes(view)?;
        let images = self.images()?;
        let row = read.require::<Class>(view)?.reltype;
        if (images.is_empty() && source.len() < self.attributes.len()) || !matches!(target.relkind.as_str(), "r" | "p") {
            return Err(Error::InvalidCatalog);
        }
        let mut columns = Vec::with_capacity(self.attributes.len());
        for (index, &number) in self.attributes.iter().enumerate() {
            let dest = read.require::<Attribute>((i64::from(self.target) << 16) | number)?;
            if dest.attisdropped != 0 { return Err(Error::InvalidCatalog); }
            let default = if let Some(expr) = images.get(index) {
                if dest.atttypid != expr.result(row)? { return Err(Error::InvalidCatalog); }
                None
            } else {
                let field = &source[index];
                if dest.atttypid != field.atttypid || dest.atttypmod != field.atttypmod {
                    return Err(Error::InvalidCatalog);
                }
                read.view_default(field)?
            };
            columns.push(InsertField {
                name: source.get(index).filter(|_| images.is_empty()).unwrap_or(&dest).attname.clone(),
                target_id: dest._id.try_into()?,
                default,
            });
        }
        Ok(InsertProjection {
            images,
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

/// Store attribute numbers, including the positions of dropped fields,
/// so renames never redirect an action to a different column.
#[derive(serde::Serialize, serde::Deserialize)]
pub enum RuleStep {
    Field(usize),
    Index(i32),
}

pub struct RuleInsert {
    pub instead: bool,
    pub replace: bool,
    pub select: bool,
    pub columns: Vec<(u64, Vec<RuleStep>)>,
}

pub struct RulePath {
    pub suffix: String,
    pub assignment: sql_types::postgres::PartialAssignment<values::ScalarValue>,
}

impl Resolver<'_, '_> {
    pub fn resolve_rule_path(self, mut ty: sql_types::SqlType, steps: &[RuleStep]) -> Result<RulePath> {
        use sql_types::postgres::{identifier::quote, AssignmentStep, PartialAssignment};
        use values::ScalarValue;
        let mut path = Vec::new();
        let mut suffix = String::new();
        for step in steps {
            let base = ty.base_type();
            match *step {
                RuleStep::Field(attr) => {
                    let slots = self.composite_slots(base.oid())?;
                    let (name, child) = slots.get(attr).and_then(Option::as_ref).ok_or(Error::InvalidCatalog)?;
                    suffix.push('.');
                    suffix.push_str(&quote(name.clone()));
                    let slot = slots[..attr].iter().flatten().count();
                    ty = child.clone();
                    let fields = slots.into_iter().flatten().map(|(_, ty)| ty).collect();
                    path.push(AssignmentStep::Field { slot, fields });
                }
                RuleStep::Index(key) => {
                    let (array, element) = if let Some(oid) = base.record_element() {
                        (Oid::TEXT_ARRAY, self.domain_type(oid)?.or_else(|| sql_types::SqlType::composite(oid))
                            .ok_or(Error::InvalidCatalog)?)
                    } else {
                        (base.oid(), base.oid().array_element().ok_or(Error::UnsupportedView)?.sql_type())
                    };
                    suffix.push_str(&format!("[{key}]"));
                    ty = element;
                    path.push(AssignmentStep::Element { array, index: ScalarValue::integer(key) });
                }
            }
        }
        Ok(RulePath { suffix, assignment: PartialAssignment { path, target: ty, value: ScalarValue::NULL } })
    }
}

/// Attribute numbers and image selectors are kept separately from the typed
/// expressions so that the row-expression codec can track column dependencies.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct StoredRowRule {
    pub select: bool,
    pub paths: Vec<Vec<RuleStep>>,
    pub target: Option<Oid>,
    pub attributes: Vec<i64>,
    pub old: Vec<bool>,
    pub values: Option<String>,
}

pub struct RuleTarget {
    pub oid: Oid,
    pub owner: Oid,
    pub schema: String,
    pub table: String,
    pub columns: Vec<u64>,
}

pub struct RowRule {
    pub instead: bool,
    pub select: bool,
    pub paths: Vec<RulePath>,
    pub target: Option<RuleTarget>,
    pub fields: Vec<(bool, query::Expr)>,
}

impl StoredRowRule {
    pub(crate) fn encode(&self) -> Result<String> {
        Ok(format!("ROW {}", serde_json::to_string(self).map_err(|_| Error::InvalidCatalog)?))
    }

    pub(crate) fn load(
        reader: Reader<'_>, rule: &Rewrite,
    ) -> Result<(RowRule, Vec<DependencyEdge>)> {
        let data = rule.ev_action.strip_prefix("ROW ").ok_or(Error::InvalidCatalog)?;
        let stored: Self = serde_json::from_str(data).map_err(|_| Error::InvalidCatalog)?;
        let source = reader.require::<Class>(rule.ev_class)?;
        let code = stored.values.as_deref().unwrap_or(&rule.ev_qual);
        let (values, refs) = crate::expression::load_expressions(&reader.resolver(), source.oid, code)?;
        if values.is_empty() || values.len() != stored.old.len()
            || !matches!(rule.ev_type.as_str(), "2" | "3" | "4")
            || (rule.ev_type == "4" && (stored.target.is_none() || stored.old != [true]))
            || (rule.ev_type == "3" && stored.old.contains(&true))
        {
            return Err(Error::InvalidCatalog);
        }
        let mut paths = Vec::new();
        let target = if let Some(oid) = stored.target {
            let width = stored.attributes.len();
            if width == 0 || values.len() % width != 0 || rule.ev_qual != "<>"
                || (rule.is_instead != 0 && (rule.ev_type != "3" || width != values.len()))
                || (stored.paths.is_empty() && width != values.len())
                || (!stored.paths.is_empty() && (width != stored.paths.len() || rule.ev_type != "3"))
                || (stored.select && width != values.len())
            {
                return Err(Error::InvalidCatalog);
            }
            let dest = reader.require::<Class>(oid)?;
            let mut columns = Vec::new();
            for &num in &stored.attributes {
                let column = reader.require::<Attribute>((i64::from(oid) << 16) | num)?;
                if column.attisdropped != 0 || !column.attgenerated.is_empty() {
                    return Err(Error::InvalidCatalog);
                }
                if let Some(path) = stored.paths.get(columns.len()) {
                    paths.push(reader.resolver().resolve_rule_path(column.type_ref(reader)?, path)?);
                }
                columns.push(column._id.try_into()?);
            }
            Some(RuleTarget {
                oid, owner: source.relowner, columns, table: dest.relname,
                schema: reader.require::<Namespace>(dest.relnamespace)?.nspname,
            })
        } else {
            if rule.is_instead == 0 || !stored.attributes.is_empty() || values.len() != 1
                || values[0].sql_type() != Some(Oid::BOOL.sql_type()) {
                return Err(Error::InvalidCatalog);
            }
            None
        };
        let deps = InsertAction {
            target: stored.target.unwrap_or(source.oid), attributes: stored.attributes, values: None,
        }.dependencies(rule, &refs)?;
        Ok((RowRule { instead: rule.is_instead != 0, select: stored.select, paths, target, fields: stored.old.into_iter().zip(values).collect() }, deps))
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct RuleUpdate {
    pub(crate) columns: Vec<(u64, Vec<RuleStep>)>,
    pub(crate) expressions: String,
}

impl Resolver<'_, '_> {
    pub fn rule_update(
        self, target: Oid, columns: Vec<(u64, Vec<RuleStep>)>, expressions: Vec<query::Expr>,
    ) -> Result<RuleUpdate> {
        let mut refs = query::codec::References::default();
        let expressions = crate::expression::store_expressions(&self, target, expressions, &mut refs)?
            .ok_or(Error::UnsupportedView)?;
        Ok(RuleUpdate { columns, expressions })
    }
}

impl RuleUpdate {
    pub(crate) fn references(&self, reader: Reader<'_>, target: Oid) -> Result<query::codec::References> {
        let resolver = reader.resolver();
        let (values, mut refs) = crate::expression::load_expressions(&resolver, target, &self.expressions)?;
        let width = self.columns.len();
        if width == 0 || !(values.len() == width ||
            (values.len() == width + 1 && values[width].sql_type() == Some(Oid::BOOL.sql_type())))
        {
            return Err(Error::InvalidCatalog);
        }
        let attributes = reader.attributes(target)?;
        for (id, path) in &self.columns {
            let field = attributes.iter().find(|a| a._id as u64 == *id && a.attisdropped == 0)
                .ok_or(Error::InvalidCatalog)?;
            resolver.resolve_rule_path(field.type_ref(reader)?, path)?;
            refs.relations.entry(target).or_default().insert(field.attnum.try_into()?);
        }
        Ok(refs)
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub enum StatementAction<T> {
    Update(T, RuleUpdate),
    InsertReturning(T, RuleUpdate),
    DeleteAll(T),
    InsertDefault(T),
    SelectColumn(T, i64, String),
    InsertDefaults {
        definitions: Vec<(String, T, i64)>,
        target: T,
        output: i64,
    },
    Notify(String),
}

pub struct StatementRule<T> {
    pub event: TriggerEvent,
    pub instead: bool,
    pub condition: Option<(bool, query::Expr)>,
    pub actions: Vec<StatementAction<T>>,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct StoredStatementRule {
    pub old: bool,
    pub actions: Vec<StatementAction<Oid>>,
}

pub(crate) fn event_code(event: TriggerEvent) -> Result<&'static str> {
    match event {
        TriggerEvent::Insert => Ok("3"),
        TriggerEvent::Update => Ok("2"),
        TriggerEvent::Delete => Ok("4"),
        _ => Err(Error::UnsupportedView),
    }
}

impl StoredStatementRule {
    pub(crate) fn load(reader: Reader<'_>, rule: &Rewrite) -> Result<(StatementRule<Oid>, Vec<DependencyEdge>)> {
        let data = rule.ev_action.strip_prefix("STMT ").ok_or(Error::InvalidCatalog)?;
        let stored: Self = serde_json::from_str(data).map_err(|_| Error::InvalidCatalog)?;
        let event = match rule.ev_type.as_str() {
            "3" => TriggerEvent::Insert, "2" => TriggerEvent::Update, "4" => TriggerEvent::Delete,
            _ => return Err(Error::InvalidCatalog),
        };
        let mut refs = query::codec::References::default();
        let condition = if rule.ev_qual == "<>" { None } else {
            let (mut values, deps) = crate::expression::load_expressions(&reader.resolver(), rule.ev_class, &rule.ev_qual)?;
            if values.len() != 1 || values[0].sql_type() != Some(Oid::BOOL.sql_type())
                || (event == TriggerEvent::Insert && stored.old) || (event == TriggerEvent::Delete && !stored.old)
            { return Err(Error::InvalidCatalog); }
            refs = deps;
            Some((stored.old, values.remove(0)))
        };
        let dependent = ObjectAddress::rule(rule.oid);
        let mut deps = DependencyEdge::references(dependent, &refs, None)?;
        deps.push(DependencyEdge { dependent, referenced: ObjectAddress::relation(rule.ev_class), kind: DependencyKind::Auto });
        for action in &stored.actions {
            let target = match action {
                StatementAction::DeleteAll(oid) | StatementAction::InsertDefault(oid) => *oid,
                StatementAction::Update(oid, update) | StatementAction::InsertReturning(oid, update) => {
                    let refs = update.references(reader, *oid)?;
                    deps.extend(DependencyEdge::references(dependent, &refs, None)?);
                    *oid
                }
                StatementAction::SelectColumn(oid, num, _) => {
                    if *num <= 0 || !reader.attributes(*oid)?.iter().any(|a| a.attnum == *num && a.attisdropped == 0) {
                        return Err(Error::InvalidCatalog);
                    }
                    deps.push(DependencyEdge {
                        dependent, referenced: ObjectAddress::column(*oid, *num)?, kind: DependencyKind::Normal,
                    });
                    *oid
                }
                StatementAction::InsertDefaults { definitions, target, output } => {
                    for (id, num) in definitions.iter().map(|(_, id, num)| (*id, *num))
                        .chain(std::iter::once((*target, *output))) {
                        if !matches!(reader.require::<Class>(id)?.relkind.as_str(), "r" | "v")
                            || num <= 0 || !reader.attributes(id)?.iter().any(|a| a.attnum == num && a.attisdropped == 0)
                        { return Err(Error::InvalidCatalog); }
                        for referenced in [ObjectAddress::relation(id), ObjectAddress::column(id, num)?] {
                            let edge = DependencyEdge { dependent, referenced, kind: DependencyKind::Normal };
                            if !deps.contains(&edge) { deps.push(edge); }
                        }
                    }
                    continue;
                }
                StatementAction::Notify(channel) => {
                    if channel.is_empty() || channel.len() > 63 { return Err(Error::InvalidCatalog); }
                    continue;
                }
            };
            if reader.require::<Class>(target)?.relkind != "r" { return Err(Error::InvalidCatalog); }
            let edge = DependencyEdge { dependent, referenced: ObjectAddress::relation(target), kind: DependencyKind::Normal };
            if target != rule.ev_class && !deps.contains(&edge) { deps.push(edge); }
        }
        Ok((StatementRule { event, condition, instead: rule.is_instead != 0, actions: stored.actions }, deps))
    }
}
