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

use crate::storage::Records;
#[cfg(test)]
use ::sql_types::postgres::routines::Coercion;
use ::sql_types::postgres::{
    builtins::{procedure, ProcedureSignature, CASTS, OPERATORS, PROCEDURES},
    routines::{Implementation, ProcedureKind, Volatility},
    COLLATIONS,
};
use crate::*;
use catalog_storage::{database_metadata, Bootstrap, LAYOUT_PREFIX, METADATA_TABLET, OID_BOUND, ROW_ID_BOUND, SEQUENCE_PREFIX};
use storage_row::ScanRange;
#[cfg(test)]
use engine::Isolation;
use std::collections::BTreeSet;
use std::ops::Bound::{Excluded, Included, Unbounded};

pub(crate) mod aggregate;
mod cardinal;
mod index;

const FORMAT: &[u8] = b"pg-catalog-v32";
const MARKER: &[u8] = &[0];
const TEST_DB: DatabaseId = DatabaseId(5);
const MAINTENANCE_DB: DatabaseId = DatabaseId(6);

fn native_tables(db: DatabaseId) -> impl Iterator<Item = &'static Definition> {
    TABLES.iter().filter(move |d| d.shared == (db == GLOBAL))
}

pub(crate) fn roots(db: DatabaseId) -> Vec<TabletId> {
    // The instance root exists before WAL replay. Each local root instead
    // shares the lifecycle of its database and has no SQL relation.
    let metadata = (db != GLOBAL).then(|| database_metadata(db.0));
    native_tables(db)
        .flat_map(|d| {
            std::iter::once(d.tablet(db)).chain(
                d.indexes
                    .iter()
                    .filter(|i| !i.primary)
                    .map(move |i| d.index_tablet(db, i)),
            )
        })
        .chain(metadata)
        .collect()
}

pub enum UnloggedRelation {
    Table(String),
    Sequence(String),
}

impl ClusterCatalog {
    /// Called with the instance directory locked, before either WAL is opened.
    /// An interrupted first write can only leave the temporary file behind.
    pub fn check_format(path: &std::path::Path, pristine: bool) -> std::io::Result<()> {
        use std::fs::{self, File};
        use std::io::{Error, ErrorKind, Write};
        let marker = path.join("catalog.format");
        match fs::read(&marker) {
            Ok(version) if version == FORMAT => Ok(()),
            Ok(_) => Err(Error::new(
                ErrorKind::InvalidData,
                "incompatible catalog format",
            )),
            Err(e) if e.kind() == ErrorKind::NotFound && pristine => {
                let next = path.join("catalog.format.tmp");
                let mut file = File::create(&next)?;
                file.write_all(FORMAT)?;
                file.sync_all()?;
                fs::rename(next, marker)?;
                file_io::Directory::open_with(path, file_io::BindingRequirement::ResolvedPathAllowed)?.sync()
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Err(Error::new(
                ErrorKind::InvalidData,
                "missing catalog format in an existing store",
            )),
            Err(e) => Err(e),
        }
    }

    /// The marker, fixed roots, indexes and seed rows have one WAL decision.
    pub fn initialize(&self, engine: &impl Bootstrap) -> Result<()> {
        let snapshot = engine.current_view()?;
        let marker = Records {
            snapshot: &snapshot,
            tablet: METADATA_TABLET,
        };
        if let Some(found) = marker.get(MARKER)? {
            return if found == FORMAT {
                Ok(())
            } else {
                Err(Error::InvalidCatalog)
            };
        }
        if snapshot
            .scan(METADATA_TABLET, ScanRange {
                lower: Unbounded,
                upper: Unbounded,
                reverse: false,
                limit: 1,
            })?
            .next()
            .transpose()?
            .is_some()
        {
            return Err(Error::InvalidCatalog);
        }
        engine.initialize(|tx| {
            let shared = Writer {
                read: self.shared(&snapshot),
                tx,
            };
            shared.create_roots()?;
            for (oid, name) in [(1663, "pg_default"), (1664, "pg_global")] {
                shared.insert(&Tablespace {
                    oid: Oid(oid), spcname: name.into(), spcowner: Oid(10),
                    spcacl: None, spcoptions: None,
                })?;
            }
            let root = RoleOptions {
                login: Some(true),
                superuser: Some(true),
                createrole: Some(true),
                createdb: Some(true),
                replication: Some(true),
                bypassrls: Some(true),
                ..RoleOptions::default()
            };
            shared.insert(&Role::new(Oid(10), "root", root))?;
            for &(oid, name) in Role::BUILTINS {
                shared.insert(&Role::new(oid, name, RoleOptions::default()))?;
            }
            storage_row::catalog_step("shared");
            shared.create_database(TEST_DB, DEFAULT_DATABASE, Oid(10))?;
            shared.create_database(MAINTENANCE_DB, "postgres", Oid(10))?;
            storage_row::catalog_step("local");
            marker.change(tx, MARKER, None, Some(FORMAT))?;
            storage_row::catalog_step("marker");
            Ok(())
        })
    }

    pub fn unlogged_relations(&self, engine: &impl Bootstrap) -> Result<Vec<(String, String, UnloggedRelation)>> {
        let snapshot = engine.current_view()?;
        let shared = self.shared(&snapshot);
        let mut tables = Vec::new();
        for db in shared.all::<Database>()? {
            let reader = shared.database(&db.datname)?;
            for c in reader.all::<Class>()? {
                if c.relpersistence != "u" {
                    continue;
                }
                let relation = match c.relkind.as_str() {
                    "r" => UnloggedRelation::Table(c.relname),
                    "S" => UnloggedRelation::Sequence(c.relname),
                    _ => continue,
                };
                let ns = reader.require::<Namespace>(c.relnamespace)?;
                tables.push((db.datname.clone(), ns.nspname, relation));
            }
        }
        Ok(tables)
    }

    pub fn validate_storage_references(&self, engine: &impl Bootstrap) -> Result<()> {
        self.validate_storage(engine, None)
    }

    pub fn validate_storage(&self, engine: &impl Bootstrap, compiler: Option<crate::RowExpressionCompiler>) -> Result<()> {
        let snapshot = engine.current_view()?;
        let mut shared = self.shared(&snapshot);
        shared.compiler = compiler;
        shared.verify_ownership()?;
        let mut owners = BTreeSet::new();
        shared.validate_roots(engine, &mut owners)?;
        if !self.database_exists(&snapshot, DEFAULT_DATABASE)? {
            return Err(Error::InvalidCatalog);
        }
        for db in shared.all::<Database>()? {
            let reader = shared.database(&db.datname)?;
            if reader.db.0 != db.oid.0 {
                return Err(Error::InvalidCatalog);
            }
            reader.validate_roots(engine, &mut owners)?;
        }
        if engine.live_tablets()? != owners {
            return Err(Error::InvalidCatalog);
        }
        Ok(())
    }
}

impl Reader<'_> {
    fn validate_roots(self, engine: &impl Bootstrap, owners: &mut BTreeSet<TabletId>) -> Result<()> {
        for root in roots(self.db) {
            if !owners.insert(root) {
                return Err(Error::InvalidCatalog);
            }
            engine.validate_tablet(root)?;
        }
        let metadata = Records { snapshot: self.snapshot, tablet: database_metadata(self.db.0) };
        for (key, limit) in allocation_bounds(self.db) {
            let raw = metadata.get(key)?.ok_or(Error::InvalidCatalog)?;
            let high = u64::from_be_bytes(raw.try_into().map_err(|_| Error::InvalidCatalog)?);
            if !(1..=limit).contains(&high) {
                return Err(Error::InvalidCatalog);
            }
        }
        let mut layouts = BTreeSet::new();
        for d in native_tables(self.db) {
            let root = d.tablet(self.db);
            layouts.insert(root);
            let physical = row_store::RowCodec::physical_layout(&(d.schema)())
                .map_err(|_| Error::InvalidCatalog)?;
            if self.snapshot.physical_layout(root)?.is_none_or(|l| l.encode() != physical.encode()) {
                return Err(Error::InvalidCatalog);
            }
        }
        let mut sequences = Vec::new();
        if self.db != GLOBAL {
            self.seed()?;
            self.verify_seed_inventory()?;
            self.verify_dependencies()?;
            for c in self.all::<Class>()?.into_iter()
                .filter(|c| c.oid >= Oid(FIRST) && matches!(c.relkind.as_str(), "r" | "m" | "S"))
            {
                if c.relkind == "S" {
                    // Dependency validation checked the definition, generation
                    // and counter value. Keep pg_class order for the key scan.
                    sequences.push(c.oid.0);
                    continue;
                }
                let t = self.open(&c)?;
                for id in t.tablets() {
                    if self.db.local_tablet(id)?.0 < FIRST || !owners.insert(id) {
                        return Err(Error::InvalidCatalog);
                    }
                    engine.validate_tablet(id)?;
                }
                #[cfg(any(test, feature = "catalog-test"))]
                self.verify_user_indexes(&t)?;
                layouts.insert(t.tablet);
                let physical = row_store::RowCodec::physical_layout(t.schema())
                    .map_err(|_| Error::InvalidCatalog)?;
                if self.snapshot.physical_layout(t.tablet)?
                    .is_none_or(|layout| layout.encode() != physical.encode())
                    || self.get::<Namespace>(c.relnamespace)?.is_none()
                    || self.class(&c.relname, c.relnamespace)?.as_ref() != Some(&c)
                {
                    return Err(Error::InvalidCatalog);
                }
            }
        }
        self.verify_metadata_keys(LAYOUT_PREFIX, layouts.into_iter().map(|id| id.0 as u32))?;
        self.verify_metadata_keys(SEQUENCE_PREFIX, sequences.into_iter())
    }

    // Lookups above validate the values. Also reject extra entries, malformed
    // keys, and records copied to a different database's metadata tablet.
    fn verify_metadata_keys(self, prefix: u8, expected: impl Iterator<Item = u32>) -> Result<()> {
        let mut rows = self.snapshot.scan(database_metadata(self.db.0), ScanRange {
            lower: Included(&[prefix]),
            upper: Excluded(&[prefix + 1]),
            reverse: false,
            limit: usize::MAX,
        })?;
        for id in expected {
            let (key, _) = rows.next().transpose()?.ok_or(Error::InvalidCatalog)?;
            if key.strip_prefix(&[prefix]) != Some(id.to_be_bytes().as_slice()) {
                return Err(Error::InvalidCatalog);
            }
        }
        if rows.next().transpose()?.is_some() {
            return Err(Error::InvalidCatalog);
        }
        Ok(())
    }
}

// Global catalog objects share an OID space. Only user databases issue
// hidden row keys. Both frontiers are part of the creating WAL decision.
fn allocation_bounds(db: DatabaseId) -> impl Iterator<Item = (&'static [u8], u64)> {
    let oid_limit = (1u64 << 32) - u64::from(FIRST - 1);
    std::iter::once((OID_BOUND, oid_limit))
        .chain((db != GLOBAL).then_some((ROW_ID_BOUND, 1u64 << 63)))
}

impl Writer<'_> {
    fn create_roots(self) -> Result<()> {
        let db = self.read.db;
        self.tx.stage_roots(&roots(db))?;
        let metadata = Records { snapshot: self.read.snapshot, tablet: database_metadata(db.0) };
        for (key, _) in allocation_bounds(db) {
            metadata.change(self.tx, key, None, Some(&1u64.to_be_bytes()))?;
        }
        for d in native_tables(db) {
            let layout = row_store::RowCodec::physical_layout(&(d.schema)())
                .map_err(|_| Error::InvalidCatalog)?;
            self.tx.stage_layout(d.tablet(db), Some(&layout))?;
        }
        Ok(())
    }

    pub fn create_database(self, id: DatabaseId, name: &str, owner: Oid) -> Result<()> {
        // Reserve the name before locking the owner, as in PG's createdb().
        // A failed OID recheck rolls the insert back with its unique index.
        self.insert(&Database::new(Oid(id.0), name.into(), owner))?;
        self.pin_owner(owner)?;
        self.insert(&SharedDependency {
            _key: id.0.into(),
            dbid: Oid::INVALID,
            classid: Oid(1262),
            objid: Oid(id.0),
            objsubid: 0,
            refclassid: Oid(1260),
            refobjid: owner,
            deptype: "o".into(),
        })?;
        let local = Writer {
            read: Reader {
                db: id,
                ..self.read
            },
            tx: self.tx,
        };
        local.create_roots()?;
        local.seed()
    }
}

// Generate the exact same typed records for initial installation and
// verification. This includes index attributes in key order and private fields.
impl Seed for Writer<'_> {
    fn accept<T: Record + Eq>(self, row: &T) -> Result<()> {
        self.insert(row)
    }
}

impl Seed for Reader<'_> {
    // The identity of a seeded schema is fixed. Its ACL is ordinary
    // editable metadata verified against shared role dependencies.
    fn accept_namespace(self, mut row: Namespace) -> Result<()> {
        row.nspacl = self.require::<Namespace>(row.oid)?.nspacl;
        self.accept(&row)
    }

    fn accept_language(self, mut row: Language) -> Result<()> {
        row.lanacl = self.require::<Language>(row.oid)?.lanacl;
        self.accept(&row)
    }

    // GRANT can change proacl, but cannot change any part of the
    // builtin signature or the implementation selected by its OID.
    fn accept_procedure(self, mut row: Proc) -> Result<()> {
        row.proacl = self.require::<Proc>(row.oid)?.proacl;
        self.accept(&row)
    }

    fn accept<T: Record + Eq>(self, row: &T) -> Result<()> {
        if self.require::<T>(row.key())? != *row {
            return Err(Error::InvalidCatalog);
        }
        Ok(())
    }
}

const METHODS: &[(u32, &str, AccessMethodKind, u32)] = &[
    (2, "heap", AccessMethodKind::Table, 3),
    (403, "btree", AccessMethodKind::Index, 330),
    (405, "hash", AccessMethodKind::Index, 331),
    (783, "gist", AccessMethodKind::Index, 332),
    (2742, "gin", AccessMethodKind::Index, 333),
    (4000, "spgist", AccessMethodKind::Index, 334),
    (3580, "brin", AccessMethodKind::Index, 335),
];

const NAMESPACES: &[(Oid, &str)] = &[
    (PG_CATALOG, "pg_catalog"),
    (edit::toast::NAMESPACE, "pg_toast"),
    (Oid(2200), "public"),
    (Oid(13207), "information_schema"),
];

impl Reader<'_> {
    // seed() checks each expected tuple. Also reject extra rows, even
    // when their secondary indexes have been populated consistently.
    fn verify_seed_inventory(self) -> Result<()> {
        let first = Oid(FIRST);
        let namespaces = self.all::<Namespace>()?;
        let procedures = self.all::<Proc>()?;
        // seed() verifies every builtin tuple. Each additional aggregate
        // must correspond to exactly one user aggregate procedure.
        let mut aggregate_ids: std::collections::BTreeSet<_> = aggregate::entries()
            .into_iter().map(|a| a.aggfnoid).collect();
        aggregate_ids.extend(procedures.iter()
            .filter(|p| p.user_defined() && p.prokind == ProcedureKind::Aggregate)
            .map(|p| p.oid));
        if namespaces.iter().filter(|n| n.oid < first).count() != NAMESPACES.len()
            || namespaces.iter().any(|n| {
                (n.oid < first && n.nspowner != Oid(10))
                    || n.nspname.is_empty()
                    || (n.oid >= first && n.nspname.starts_with("pg_") && !temporary_schema(&n.nspname))
            })
            || procedures.iter().filter(|p| !p.user_defined()).count() != builtin_procedures().count()
            || self.all::<Aggregate>()?.iter().any(|a| !aggregate_ids.remove(&a.aggfnoid))
            || !aggregate_ids.is_empty()
            || self.all::<Collation>()?.len() != COLLATIONS.len()
            || self.all::<AccessMethod>()?.len() != METHODS.len()
            || self.all::<AccessOperator>()?.iter().filter(|row| row.oid < first).count() != index::members().count()
            || self.all::<OperatorClass>()?.iter().filter(|p| p.oid < first).count() != opclass::classes().count()
            || self.all::<OperatorFamily>()?.iter().filter(|p| p.oid < first).count() != opclass::families().count()
            || self.all::<Cast>()?.iter().filter(|p| p.oid < first).count() != CASTS.len()
            || self.all::<Operator>()?.iter().filter(|p| p.oid < first).count() != OPERATORS.len()
            || self.all::<TypeDefinition>()?.iter().filter(|t| t.oid < first).count()
                != builtin_types().count() + TABLES.len() + SystemView::ALL.len()
        {
            return Err(Error::InvalidCatalog);
        }
        Ok(())
    }
}

trait Seed: Copy {
    fn accept<T: Record + Eq>(self, row: &T) -> Result<()>;

    fn accept_language(self, row: Language) -> Result<()> {
        self.accept(&row)
    }

    fn accept_procedure(self, row: Proc) -> Result<()> {
        self.accept(&row)
    }

    fn accept_namespace(self, row: Namespace) -> Result<()> {
        self.accept(&row)
    }

    fn seed(self) -> Result<()> {
        for &(oid, name) in NAMESPACES {
            self.accept_namespace(Namespace {
                oid,
                nspname: name.into(),
                nspacl: None,
                nspowner: Oid(10),
            })?;
        }
        for (oid, name, trusted, handler) in [
            (Oid(12), "internal", false, 0),
            (Proc::C, "c", false, 0),
            (Proc::SQL, "sql", true, 0),
            (Proc::PLPGSQL, "plpgsql", true, Proc::PLPGSQL_HANDLER.0),
        ] {
            self.accept_language(Language {
                oid, lanname: name.into(), lanowner: Oid(10), lanispl: (handler != 0).into(),
                lanpltrusted: trusted.into(), lanplcallfoid: Oid(handler),
                laninline: Oid::INVALID, lanvalidator: Oid::INVALID, lanacl: None,
            })?;
        }
        self.accept(&TextParser {
            oid: Oid(3722), prsname: "default".into(), prsnamespace: PG_CATALOG,
            prsstart: Oid(3717), prstoken: Oid(3718), prsend: Oid(3719),
            prsheadline: Oid(3720), prslextype: Oid(3721),
        })?;
        for (oid, name, init, lexize) in [(3727, "simple", 3725, 3726), (3733, "ispell", 3731, 3732), (13394, "snowball", 13392, 13393)] {
            self.accept(&TextTemplate {
                oid: Oid(oid), tmplname: name.into(), tmplnamespace: PG_CATALOG,
                tmplinit: Oid(init), tmpllexize: Oid(lexize),
            })?;
        }
        use sql_types::postgres::SearchDictionary;
        for (dictionary, template, options) in [
            (SearchDictionary::Simple, 3727, None),
            (SearchDictionary::EnglishStem, 13394, Some("language = 'english', stopwords = 'english'".into())),
        ] {
            self.accept(&TextDictionary {
                oid: Oid(dictionary as u32), dictname: dictionary.name().into(), dictnamespace: PG_CATALOG,
                dictowner: Oid(10), dicttemplate: Oid(template), dictinitoption: options,
            })?;
        }
        for (oid, name) in [(3748, "simple"), (13408, "english")] {
            self.accept(&TextConfig {
                oid: Oid(oid), cfgname: name.into(), cfgnamespace: PG_CATALOG,
                cfgowner: Oid(10), cfgparser: Oid(3722),
            })?;
        }
        for &(oid, name, kind, handler) in METHODS {
            self.accept(&AccessMethod { oid: Oid(oid), amname: name.into(), amtype: kind, amhandler: Oid(handler) })?;
        }
        for family in opclass::families() {
            self.accept(&family)?;
        }
        for class in opclass::classes() {
            self.accept(&class)?;
        }
        for &(oid, name, provider) in COLLATIONS {
            self.accept(&Collation {
                oid, collname: name.into(), collnamespace: PG_CATALOG, collowner: Oid(10),
                collcollate: (provider == "c").then(|| name.into()),
                collctype: (provider == "c").then(|| name.into()),
                colllocale: None, collicurules: None,
                collprovider: provider.into(), collencoding: -1, collisdeterministic: 1,
            })?;
        }
        self.accept(&RangeDefinition {
            rngtypid: Oid::INT4_RANGE,
            rngsubtype: Oid::INT4,
            rngmultitypid: Oid::INT4_MULTIRANGE,
            rngcollation: Oid::INVALID,
            rngsubopc: Oid(1978),
            rngconstruct2: Oid::INVALID, rngconstruct3: Oid::INVALID,
            rngmltconstruct0: Oid::INVALID, rngmltconstruct1: Oid::INVALID, rngmltconstruct2: Oid::INVALID,
            rngcanonical: Oid::INVALID, rngsubdiff: Oid::INVALID,
        })?;
        for ty in builtin_types() {
            self.accept(&ty)?;
        }
        for cast in CASTS {
            self.accept(&Cast {
                oid: cast.oid,
                castsource: cast.source,
                casttarget: cast.target,
                castfunc: cast.function,
                castcontext: cast.context,
                castmethod: CastMethod::builtin(cast),
            })?;
        }
        for mut function in builtin_procedures() {
            if function.oid == procedure::PARSE_IDENT {
                function.proargnames = Some("{str,strict}".into());
            }
            if let Some(names) = sql_types::postgres::routines::json_path_arguments(function.oid) {
                function.proargnames = Some(sql_types::postgres::encode_text_array(
                    names.iter().map(|name| (*name).to_owned()),
                ));
            }
            let defaults = sql_types::postgres::routines::trailing_defaults(function.oid);
            if !defaults.is_empty() {
                function.pronargdefaults = defaults.len() as i64;
                function.proargdefaults = Some(query::codec::encode_builtin_defaults(defaults));
            }
            self.accept_procedure(function)?;
        }
        for operator in OPERATORS {
            let procedure = operator.procedure;
            let (left, right) = match *procedure.args {
                [right] => (Oid::INVALID, right),
                [left, right] => (left, right),
                _ => unreachable!(),
            };
            let (oprcom, oprnegate, oprcanmerge) = index::comparison_links(operator.name, left, right);
            self.accept(&Operator {
                oid: operator.oid,
                oprname: operator.name.symbol().into(),
                oprnamespace: PG_CATALOG,
                oprowner: Oid(10),
                oprkind: if left == Oid::INVALID { "l" } else { "b" }.into(),
                oprleft: left,
                oprright: right,
                oprresult: procedure.result,
                oprcode: procedure.oid,
                oprrest: match operator.name.symbol() {
                    "<" => procedure::SCALARLTSEL,
                    ">" => procedure::SCALARGTSEL,
                    "<=" => procedure::SCALARLESEL,
                    ">=" => procedure::SCALARGESEL,
                    _ => Oid::INVALID,
                },
                oprcom, oprnegate, oprcanmerge,
            })?;
        }
        for aggregate in aggregate::entries() {
            self.accept(&aggregate)?;
        }
        for member in index::members() {
            self.accept(&member)?;
        }
        for &view in SystemView::ALL {
            let class = view.class();
            self.accept(&class)?;
            self.accept(&class.row_type())?;
            for (slot, &(name, ty, _)) in view.fields().iter().enumerate() {
                self.accept(&Attribute::view_column(class.oid, slot, name, SystemView::field_type(ty))?)?;
            }
        }
        for d in TABLES {
            let schema = (d.schema)();
            let visible: Vec<_> = schema
                .columns
                .iter()
                .filter(|c| c.definition.visible)
                .collect();
            let mut class = Class::relation(
                d.oid,
                d.name,
                PG_CATALOG,
                LocalTabletId(d.oid.0),
                "r",
                Oid(10000 + d.oid.0),
                visible.len(),
            );
            // System catalogs use REPLICA IDENTITY NOTHING even when indexed.
            class.relreplident = "n".into();
            class.relisshared = d.shared.into();
            class.relhasindex = (!d.indexes.is_empty()).into();
            if let Some(toast) = edit::toast::Toast::shared(&mut class) {
                for relation in [&toast.table, &toast.index] {
                    self.accept(relation)?;
                    for attr in relation.system_attributes().chain(edit::toast::Toast::fields(relation)) {
                        self.accept(&attr)?;
                    }
                }
                self.accept(&toast.entry)?;
            }
            self.accept(&class)?;
            self.accept(&class.row_type())?;
            for attr in class.system_attributes() {
                self.accept(&attr)?;
            }
            for (n, c) in visible.iter().enumerate() {
                self.accept(&Attribute::new(class.oid, n + 1, c)?)?;
            }
            for index in d.indexes {
                let mut idx = Class::relation(
                    index.oid,
                    index.name,
                    PG_CATALOG,
                    LocalTabletId(if index.primary { 0 } else { index.oid.0 }),
                    "i",
                    Oid::INVALID,
                    index.keys.len(),
                );
                idx.relisshared = d.shared.into();
                self.accept(&idx)?;
                let mut numbers = Vec::with_capacity(index.keys.len());
                let mut collations = Vec::new();
                let mut types = Vec::with_capacity(index.keys.len());
                for (n, key) in index.keys.iter().enumerate() {
                    let pos = visible
                        .iter()
                        .position(|c| c.definition.name == key.as_bytes())
                        .ok_or(Error::InvalidCatalog)?;
                    let attr = Attribute::new(idx.oid, n + 1, visible[pos])?;
                    collations.push(attr.attcollation);
                    types.push(attr.atttypid);
                    self.accept(&attr)?;
                    numbers.push((pos + 1).to_string());
                }
                self.accept(&IndexEntry {
                    indexrelid: index.oid,
                    indrelid: d.oid,
                    indisexclusion: 0, indisunique: index.unique.into(),
                    indisprimary: index.primary.into(),
                    indisvalid: 1, indisclustered: 0, indisreplident: 0, indisready: 1, indislive: 1,
                    indnatts: numbers.len() as i64, indnkeyatts: numbers.len() as i64, indimmediate: 1,
                    indnullsnotdistinct: 0, indpred: None,
                    indcollation: crate::records::argument_vector(&collations),
                    indclass: IndexEntry::btree_classes(types),
                    indoption: vec!["0"; numbers.len()].join(" "),
                    indkey: numbers.join(" "),
                    indexprs: None,
                    _column: 0,
                })?;
            }
        }
        cardinal::install(self)
    }
}

fn builtin_types() -> impl Iterator<Item = TypeDefinition> {
    Oid::BUILTINS.iter().copied().map(builtin_type).chain(information_types())
}

fn builtin_type(ty: Oid) -> TypeDefinition {
    TypeDefinition {
        oid: ty,
        typname: ty.name().into(),
        typnamespace: PG_CATALOG,
        typtype: ty.type_kind().into(),
        typrelid: Oid::INVALID,
        typlen: ty.len_bytes().into(),
        typcollation: ty.default_collation(),
        typcategory: ty.category().into(),
        typisdefined: 1, typinput: Oid::INVALID, typoutput: Oid::INVALID,
            typmodin: if ty == Oid::NUMERIC { Oid(2917) } else { Oid::INVALID }, typmodout: if ty == Oid::NUMERIC { Oid(2918) } else { Oid::INVALID },
            typalign: (match ty.len_bytes() { 1 => "c", 2 => "s", 8 => "d", _ => "i" }).into(),
        typispreferred: ty.preferred().into(),
        typowner: Oid(10), typdefault: None, typdefaultbin: None, typacl: None,
        typnotnull: 0, typbasetype: Oid::INVALID, typtypmod: -1,
        typelem: match ty {
            Oid::NAME => Oid::CHAR,
            Oid::POINT => Oid::FLOAT8,
            Oid::LSEG | Oid::BOX => Oid::POINT,
            _ => ty.array_element().map_or(Oid::INVALID, std::convert::identity),
        },
        typarray: ty.array_type().map_or(Oid::INVALID, std::convert::identity),
    }
}

/// System domains defined by information_schema.sql. Seed and
/// validate both directions of the array link from the same definitions.
pub(crate) fn information_types() -> impl Iterator<Item = TypeDefinition> {
    [
        (Oid::INT4, cardinal::DOMAIN, Oid(13470), "cardinal_number"),
        (Oid::VARCHAR, Oid(13474), Oid(13473), "character_data"),
        (Oid::NAME, SystemView::SQL_IDENTIFIER, Oid(13475), "sql_identifier"),
    ].into_iter().flat_map(|(ty, oid, array, name)| {
        let mut domain = builtin_type(ty).domain(oid, name, Oid(13207), -1);
        if ty != Oid::INT4 { domain.typcollation = Oid::C_COLLATION; }
        domain.typarray = array;
        let array = domain.array_row(format!("_{name}"));
        [domain, array]
    })
}

use sql_types::postgres::routines::SessionFunction;
pub(crate) fn builtin_namespace(oid: Oid) -> Oid {
    match oid {
        procedure::INFORMATION_EXPAND_ARRAY | procedure::INFORMATION_INDEX_POSITION => Oid(13207),
        _ => PG_CATALOG,
    }
}

fn procedure(p: &ProcedureSignature) -> Proc {
    let mut row = Proc {
        oid: p.oid,
        proname: p.name.into(),
        proowner: Oid(10),
        prosupport: {
            use sql_types::postgres::builtins::procedure::{COUNT_STAR, COUNT_ANY, INT8INC_SUPPORT};
            if matches!(p.oid, COUNT_STAR | COUNT_ANY) { INT8INC_SUPPORT } else { Oid::INVALID }
        },
        proparallel: match sql_types::postgres::builtins::procedure::implementation(p.oid) {
            _ if p.oid == sql_types::postgres::builtins::procedure::PG_SLEEP => "s",
            Implementation::Session(SessionFunction::BlockingPids | SessionFunction::Repeat | SessionFunction::Lpad
                | SessionFunction::Rpad | SessionFunction::EnumEndpoint { .. } | SessionFunction::EnumRange(_) | SessionFunction::ArrayPosition(_) | SessionFunction::ArrayPositions(_)) => "s",
            _ => "u",
        }.into(),
        prosecdef: 0, proleakproof: 0, proacl: matches!(p.name, "lo_import" | "lo_export").then(|| "{root=X/root}".into()),
        prolang: Oid(12),
        prosrc: p.name.into(),
        probin: None,
        proallargtypes: None, proargmodes: None, proargnames: None, pronargdefaults: 0, proargdefaults: None, prosqlbody: None, proconfig: None,
        _body: Vec::new(),
        pronamespace: builtin_namespace(p.oid),
        prorettype: p.result,
        pronargs: p.args.len() as i64,
        proargtypes: argument_vector(p.args),
        provariadic: p.variadic,
        proisstrict: p.null_behavior.is_strict().into(),
        proretset: matches!(procedure::implementation(p.oid), Implementation::Session(f) if f.returns_set()).into(),
        provolatile: p.volatility,
        prokind: p.kind,
    };
    if matches!(p.oid, procedure::JSON_STRIP_NULLS | procedure::JSONB_STRIP_NULLS) {
        row.proargnames = Some(sql_types::postgres::encode_text_array(
            ["target", "strip_in_arrays"].into_iter().map(str::to_owned),
        ));
    }
    if matches!(p.oid, procedure::JSON_POPULATE_RECORD | procedure::JSON_POPULATE_RECORDSET) {
        row.proargnames = Some(sql_types::postgres::encode_text_array(
            ["base", "from_json", "use_json_as_text"].into_iter().map(str::to_owned),
        ));
    }
    // proargtypes is the input signature used to resolve calls. The parallel
    // arrays describe *all* parameters when the modes carry extra information.
    let fields = match procedure::implementation(p.oid) {
        Implementation::Session(f) => f.output_fields(),
        _ => &[],
    };
    if !fields.is_empty() || p.variadic != Oid::INVALID {
        use sql_types::postgres::encode_text_array;
        let types = p.args.iter().copied().chain(fields.iter().map(|(_, ty)| *ty));
        row.proallargtypes = Some(encode_text_array(types.map(|oid| oid.0.to_string())));
        let input_modes = (0..p.args.len()).map(|i| {
            if p.variadic != Oid::INVALID && i + 1 == p.args.len() { "v" } else { "i" }
        });
        let modes = input_modes.chain(fields.iter().map(|_| "o"));
        row.proargmodes = Some(encode_text_array(modes.map(str::to_owned)));
        if !fields.is_empty() {
            let inputs: &[&str] = match procedure::implementation(p.oid) {
                Implementation::Session(SessionFunction::InputErrorInfo) => &["value", "type_name"],
                Implementation::Session(SessionFunction::JsonArrayElements | SessionFunction::JsonArrayElementsText
                    | SessionFunction::JsonEach | SessionFunction::JsonEachText | SessionFunction::JsonbArrayElementsText
                    | SessionFunction::JsonbArrayElements | SessionFunction::JsonbEach
                    | SessionFunction::JsonbEachText) => &["from_json"],
                Implementation::Session(SessionFunction::TextSearchDebug) if p.args.len() == 2 => &["config", "document"],
                Implementation::Session(SessionFunction::TextSearchDebug) => &["document"],
                Implementation::Session(SessionFunction::AclExplode) => &["acl"],
                Implementation::Session(SessionFunction::OptionsToTable) => &["options_array"],
                Implementation::Session(SessionFunction::SequenceParameters | SessionFunction::SequenceData) => &["sequence_oid"],
                Implementation::Session(SessionFunction::PartitionTree) => &["rootrelid"],
                Implementation::Session(SessionFunction::PartitionAncestors) => &["relid"],
                _ => &[],
            };
            let names = (0..p.args.len()).map(|i| inputs.get(i).copied().unwrap_or(""))
                .chain(fields.iter().map(|(name, _)| *name));
            row.proargnames = Some(encode_text_array(names.map(str::to_owned)));
        }
    }
    row
}

fn builtin_procedures() -> impl Iterator<Item = Proc> {
    PROCEDURES.iter().copied().map(procedure).chain([
        (3, "heap_tableam_handler", "2281", 269, 12),
        (330, "bthandler", "2281", 325, 12),
        (331, "hashhandler", "2281", 325, 12),
        (Proc::PLPGSQL_HANDLER.0, "plpgsql_call_handler", "", 2280, 13),
        (Trigger::UNIQUE_RECHECK.0, "unique_key_recheck", "", 2279, 12),
        (1291, "suppress_redundant_updates_trigger", "", 2279, 12),
        (3717, "prsd_start", "2281 23", 2281, 12),
        (3718, "prsd_nexttoken", "2281 2281 2281", 2281, 12),
        (3719, "prsd_end", "2281", 2278, 12),
        (3720, "prsd_headline", "2281 2281 3615", 2281, 12),
        (3731, "dispell_init", "2281", 2281, 12),
        (3732, "dispell_lexize", "2281 2281 2281 2281", 2281, 12),
        (3721, "prsd_lextype", "2281", 2281, 12),
        (13392, "dsnowball_init", "2281", 2281, 12),
        (13393, "dsnowball_lexize", "2281 2281 2281 2281", 2281, 12),
        (3725, "dsimple_init", "2281", 2281, 12),
        (3726, "dsimple_lexize", "2281 2281 2281 2281", 2281, 12),
        (4374, "iso8859_1_to_utf8", "23 23 2275 2281 23 16", 23, 13),
    ].into_iter().map(|(id, name, args, result, language)| Proc {
        proowner: Oid(10), prosupport: Oid::INVALID, proparallel: if Oid(id) == Trigger::UNIQUE_RECHECK { "s" } else { "u" }.into(),
        prosecdef: 0, proleakproof: 0, proacl: None,
        oid: Oid(id), proname: name.into(), prolang: Oid(language), prosrc: name.into(),
        probin: None,
        proallargtypes: None, proargmodes: None, proargnames: None, pronargdefaults: 0, proargdefaults: None, prosqlbody: None, proconfig: None, _body: Vec::new(), pronamespace: PG_CATALOG, prorettype: Oid(result),
        pronargs: args.split_ascii_whitespace().count() as i64, proargtypes: args.into(), provariadic: Oid::INVALID,
        proisstrict: (Oid(id) != Proc::PLPGSQL_HANDLER).into(), proretset: 0,
        provolatile: if matches!(result, 269 | 325 | 2280) || Oid(id) == Trigger::UNIQUE_RECHECK { Volatility::Volatile } else { Volatility::Immutable },
        prokind: ProcedureKind::Function,
    }))
}

#[test]
fn rejects_mistyped_index_keys_and_unowned_storage() {
    use ::sql_types::postgres::builtins::procedure;

    for damage in [
        "attribute",
        "layout",
        "global_layout",
        "orphan_sequence",
        "missing_oid",
        "invalid_row_id",
        "root",
        "owner",
        "orphan",
        "procedure",
        "cast_context",
        "procedure_signature",
        "aggregate_initial_value",
        "operator_function",
        "operator",
        "type",
        "namespace",
        "user_index",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let store = crate::races::store(tmp.path());
        let engine = &store;
        let catalog = ClusterCatalog;
        catalog.validate_storage_references(engine).unwrap();
        engine.checkpoint().unwrap();
        catalog.validate_storage_references(engine).unwrap();
        let snapshot = engine.snapshot(None).unwrap();
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let read = catalog
            .shared(&snapshot)
            .database(DEFAULT_DATABASE)
            .unwrap();
        let orphan = TEST_DB.tablet(LocalTabletId(FIRST + 100));
        match damage {
            "cast_context" => {
                let old = read.require::<Cast>(Oid(10010)).unwrap();
                let changed = Cast { castcontext: Coercion::Explicit, ..old.clone() };
                Writer { read, tx: &engine.catalog_transaction(&tx) }.change(Some(&old), Some(&changed)).unwrap();
            }
            "aggregate_initial_value" => {
                let old = read.require::<Aggregate>(procedure::COUNT_STAR).unwrap();
                let changed = Aggregate { agginitval: None, ..old.clone() };
                Writer { read, tx: &engine.catalog_transaction(&tx) }
                    .change(Some(&old), Some(&changed))
                    .unwrap();
            }
            "procedure_signature" => {
                let old = read.require::<Proc>(procedure::INT4EQ).unwrap();
                let changed = Proc {
                    proargtypes: "20 20".into(),
                    ..old.clone()
                };
                Writer { read, tx: &engine.catalog_transaction(&tx) }
                    .change(Some(&old), Some(&changed))
                    .unwrap();
            }
            "operator_function" => {
                // A compatible function with the wrong semantics (int4lt).
                let old = read.require::<Operator>(Oid(96)).unwrap();
                let changed = Operator {
                    oprcode: procedure::INT4LT,
                    ..old.clone()
                };
                Writer { read, tx: &engine.catalog_transaction(&tx) }
                    .change(Some(&old), Some(&changed))
                    .unwrap();
            }
            "procedure" => {
                let mut proc = read.require::<Proc>(procedure::INT4EQ).unwrap();
                proc.oid = Oid(FIRST);
                proc.proname = "extra".into();
                Writer { read, tx: &engine.catalog_transaction(&tx) }.insert(&proc).unwrap();
            }
            "operator" => {
                let mut op = read.require::<Operator>(OPERATORS[0].oid).unwrap();
                op.oid = Oid(FIRST);
                op.oprname = "extra".into();
                Writer { read, tx: &engine.catalog_transaction(&tx) }.insert(&op).unwrap();
            }
            "type" => {
                let mut ty = builtin_types().next().unwrap();
                ty.oid = Oid(16000);
                ty.typname = "extra".into();
                Writer { read, tx: &engine.catalog_transaction(&tx) }.insert(&ty).unwrap();
            }
            "namespace" => {
                Writer { read, tx: &engine.catalog_transaction(&tx) }
                    .insert(&Namespace {
                        oid: Oid(16000),
                        nspname: "extra".into(),
                        nspacl: None,
                        nspowner: Oid(10),
                    })
                    .unwrap();
            }
            "user_index" => {
                use catalog_types::column_history::{ColumnDefinition, ColumnKind};
                let schema = VersionedColumns::initial(vec![ColumnDefinition::for_create(
                    16,
                    b"id".to_vec(),
                    ColumnKind::Signed(sql_types::IntegerWidth::I32),
                    4,
                    1,
                    false,
                )]);
                let transaction = engine.catalog_transaction(&tx);
                let edit = catalog
                    .database(&snapshot, DEFAULT_DATABASE)
                    .unwrap()
                    .edit(&transaction, &snapshot);
                let roots = edit.new_relations(2).unwrap();
                engine.stage_roots(&tx, &[roots[0].tablet(), roots[1].tablet()]).unwrap();
                let layout = row_store::RowCodec::physical_layout(&schema).unwrap();
                engine.stage_layout(&tx, roots[0].tablet(), Some(&layout)).unwrap();
                let index = InlineIndex {
                    timing: Default::default(),
                    include: Vec::new(),
                    only: false,
                    generated: false,
                    name: b"extra".to_vec(),
                    columns: vec![b"id".to_vec()],
                    primary: false,
                    unique: false,
                    nulls_not_distinct: false,
                };
                edit.stage_create_table(
                    "items".into(),
                    TableDefinition {
                        indexes: &[index],
                        ..(&schema).into()
                    },
                    &roots,
                )
                .unwrap();
                engine.commit(&tx).unwrap();
                catalog.validate_storage_references(engine).unwrap();
                let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
                let view = engine.catalog_snapshot(&tx).unwrap();
                Records {
                    tablet: roots[1].tablet(),
                    snapshot: &view,
                }
                .change(&engine.catalog_transaction(&tx), &[0; 16], None, Some(&[0; 8]))
                .unwrap();
                engine.commit(&tx).unwrap();
                assert!(matches!(
                    catalog.validate_storage_references(engine),
                    Err(Error::InvalidCatalog)
                ));
                continue;
            }
            "owner" => {
                let shared = catalog.shared(&snapshot);
                let owner = shared
                    .require::<SharedDependency>(i64::from(TEST_DB.0))
                    .unwrap();
                Writer {
                    read: shared,
                    tx: &engine.catalog_transaction(&tx),
                }
                .remove(&owner)
                .unwrap();
            }
            "orphan" => {
                Writer { read, tx: &engine.catalog_transaction(&tx) }
                    .insert(&Dependency {
                        _key: FIRST.into(),
                        classid: Oid(1259),
                        objid: Oid(FIRST),
                        objsubid: 0,
                        refclassid: Oid(2615),
                        refobjid: Oid(2200),
                        refobjsubid: 0,
                        deptype: "n".into(),
                    })
                    .unwrap();
            }
            "attribute" => {
                let old = read.attributes(Oid(2663)).unwrap().remove(0);
                let mut changed = old.clone();
                changed.atttypid.0 += 1;
                Writer { read, tx: &engine.catalog_transaction(&tx) }
                    .change(Some(&old), Some(&changed))
                    .unwrap();
            }
            "global_layout" => {
                // A valid local layout in the instance root is still an orphan.
                let mut key = vec![LAYOUT_PREFIX];
                key.extend_from_slice(&1259_u32.to_be_bytes());
                let local = Records { snapshot: &snapshot, tablet: database_metadata(TEST_DB.0) };
                let value = local.get(&key).unwrap().unwrap();
                Records { snapshot: &snapshot, tablet: METADATA_TABLET }
                    .change(&engine.catalog_transaction(&tx), &key, None, Some(&value)).unwrap();
            }
            "missing_oid" | "invalid_row_id" => {
                let records = Records { snapshot: &snapshot, tablet: database_metadata(TEST_DB.0) };
                let (key, after) = if damage == "missing_oid" {
                    (OID_BOUND, None)
                } else {
                    (ROW_ID_BOUND, Some(&[255u8; 8][..]))
                };
                let old = records.get(key).unwrap().unwrap();
                records.change(&engine.catalog_transaction(&tx), key, Some(&old), after).unwrap();
            }
            "orphan_sequence" => {
                let mut key = vec![SEQUENCE_PREFIX];
                key.extend_from_slice(&FIRST.to_be_bytes());
                Records { snapshot: &snapshot, tablet: database_metadata(TEST_DB.0) }
                    .change(&engine.catalog_transaction(&tx), &key, None, Some(&[1])).unwrap();
            }
            "layout" => {
                let layout = engine
                    .physical_layout(TEST_DB.root(Oid(1259)), &snapshot)
                    .unwrap()
                    .unwrap();
                engine.stage_layout(&tx, orphan, Some(&layout)).unwrap();
            }
            _ => engine.stage_roots(&tx, &[orphan]).unwrap(),
        }
        engine.commit(&tx).unwrap();
        assert!(
            matches!(
                catalog.validate_storage_references(engine),
                Err(Error::InvalidCatalog)
            ),
            "{damage}"
        );
    }
}
