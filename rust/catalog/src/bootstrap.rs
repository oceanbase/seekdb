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
use ::sql_types::postgres::routines::{ARITHMETIC, CASTS, CONCAT, FUNCTIONS, UNARY};
use crate::*;
use catalog_storage::{Bootstrap, LAYOUT_PREFIX, METADATA_TABLET};
use catalog_types::acl::{
    ACL_ALL_RIGHTS_RELATION, ACL_ALL_RIGHTS_SCHEMA, ACL_ID_PUBLIC, ACL_SELECT, ACL_USAGE, Acl,
    AclItem,
};
use storage_row::ScanRange;
#[cfg(test)]
use engine::Isolation;
use std::ops::Bound::Unbounded;

const FORMAT: &[u8] = b"pg-catalog-v10";
const MARKER: &[u8] = &[0];
const TEST_DB: DatabaseId = DatabaseId(5);

pub(crate) fn roots(db: DatabaseId) -> Vec<TabletId> {
    TABLES
        .iter()
        .filter(|d| d.shared == (db == GLOBAL))
        .flat_map(|d| {
            std::iter::once(d.tablet(db)).chain(
                d.indexes
                    .iter()
                    .filter(|i| !i.primary)
                    .map(move |i| d.index_tablet(db, i)),
            )
        })
        .collect()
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
                File::open(path)?.sync_all()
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
            shared.insert(&Role {
                oid: Oid(10),
                rolname: "root".into(),
                rolsuper: 1,
                rolcanlogin: 1,
                rolinherit: 1,
                rolcreaterole: 1,
                rolcreatedb: 1,
                rolreplication: 1,
                rolconnlimit: -1,
                rolpassword: None,
                rolvaliduntil: None,
                rolbypassrls: 1,
                rolconfig: None,
            })?;
            storage_row::catalog_step("shared");
            shared.create_database(TEST_DB, DEFAULT_DATABASE)?;
            storage_row::catalog_step("local");
            marker.change(tx, MARKER, None, Some(FORMAT))?;
            storage_row::catalog_step("marker");
            Ok(())
        })
    }

    pub fn validate_storage_references(&self, engine: &impl Bootstrap) -> Result<()> {
        let snapshot = engine.current_view()?;
        let shared = self.shared(&snapshot);
        let roles = shared.verify_ownership()?;
        let mut owners = std::collections::BTreeSet::new();
        let mut layouts = std::collections::BTreeSet::new();
        for id in roots(GLOBAL) {
            owners.insert(id);
            engine.validate_tablet(id)?;
        }
        for d in TABLES.iter().filter(|d| d.shared) {
            (d.validate)(shared)?;
        }
        if !self.database_exists(&snapshot, DEFAULT_DATABASE)? {
            return Err(Error::InvalidCatalog);
        }
        for db in shared.all::<Database>()? {
            let reader = shared.database(&db.datname)?;
            if reader.db.0 != db.oid.0 {
                return Err(Error::InvalidCatalog);
            }
            for root in roots(reader.db) {
                if !owners.insert(root) {
                    return Err(Error::InvalidCatalog);
                }
                engine.validate_tablet(root)?;
            }
            reader.seed()?;
            reader.verify_seed_inventory()?;
            reader.verify_local_ownership(&roles)?;
            reader.verify_dependencies(&roles)?;
            for d in TABLES {
                if !d.shared {
                    (d.validate)(reader)?;
                }
                let root = d.tablet(reader.db);
                layouts.insert(root);
                let layout = row_store::RowCodec::physical_layout(&(d.schema)())
                    .map_err(|_| Error::InvalidCatalog)?;
                if snapshot.physical_layout(root)?
                    .is_none_or(|l| l.encode() != layout.encode())
                {
                    return Err(Error::InvalidCatalog);
                }
            }
            for c in reader
                .all::<Class>()?
                .into_iter()
                .filter(|c| c.oid >= Oid(FIRST) && c.relkind == "r")
            {
                let t = reader.open(&c)?;
                for id in t.tablets() {
                    if reader.db.local_tablet(id)?.0 < FIRST || !owners.insert(id) {
                        return Err(Error::InvalidCatalog);
                    }
                    engine.validate_tablet(id)?;
                }
                #[cfg(any(test, feature = "catalog-test"))]
                reader.verify_user_indexes(&t)?;
                layouts.insert(t.tablet);
                let physical = row_store::RowCodec::physical_layout(t.schema())
                    .map_err(|_| Error::InvalidCatalog)?;
                if snapshot.physical_layout(t.tablet)?
                    .is_none_or(|layout| layout.encode() != physical.encode())
                    || reader.get::<Namespace>(c.relnamespace)?.is_none()
                    || reader.class(&c.relname, c.relnamespace)?.as_ref() != Some(&c)
                    || reader.require::<TypeDefinition>(c.reltype)? != c.row_type()
                {
                    return Err(Error::InvalidCatalog);
                }
            }
        }
        let stored = Records {
            tablet: METADATA_TABLET,
            snapshot: &snapshot,
        }
        .range(
            &[LAYOUT_PREFIX],
            None,
            |key, _| -> Result<TabletId> {
                let suffix = key
                    .strip_prefix(&[LAYOUT_PREFIX])
                    .ok_or(Error::InvalidCatalog)?;
                Ok(TabletId(u64::from_be_bytes(
                    suffix.try_into().map_err(|_| Error::InvalidCatalog)?,
                )))
            },
        )?;
        if engine.live_tablets()? != owners
            || !layouts.into_iter().eq(stored)
        {
            return Err(Error::InvalidCatalog);
        }
        Ok(())
    }
}

impl Writer<'_> {
    fn create_roots(self) -> Result<()> {
        let db = self.read.db;
        self.tx.stage_roots(&roots(db))?;
        for d in TABLES.iter().filter(|d| d.shared == (db == GLOBAL)) {
            let layout = row_store::RowCodec::physical_layout(&(d.schema)())
                .map_err(|_| Error::InvalidCatalog)?;
            self.tx.stage_layout(d.tablet(db), Some(&layout))?;
        }
        Ok(())
    }

    pub fn create_database(self, id: DatabaseId, name: &str) -> Result<()> {
        self.insert(&Database {
            oid: Oid(id.0),
            datname: name.into(),
            datdba: Oid(10),
            datallowconn: 1,
            datacl: None,
        })?;
        self.insert(&SharedDependency {
            _key: id.0.into(),
            dbid: Oid::INVALID,
            classid: Oid(1262),
            objid: Oid(id.0),
            refclassid: Oid(1260),
            refobjid: Oid(10),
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
    fn accept<T: Record + PartialEq>(self, row: &T) -> Result<()> {
        self.insert(row)
    }
}

impl Seed for Reader<'_> {
    fn accept<T: Record + PartialEq>(self, row: &T) -> Result<()> {
        if self.require::<T>(row.key())? != *row {
            return Err(Error::InvalidCatalog);
        }
        Ok(())
    }
}

/// initdb gives PUBLIC SELECT on every system table but pg_authid, whose
/// password verifiers stay owner-only.
fn system_table_acl(oid: Oid) -> Acl {
    let owner = AclItem::new(Oid(10), Oid(10), ACL_ALL_RIGHTS_RELATION, 0);
    if oid == Role::DEF.oid {
        return Acl::from_iter([owner]);
    }
    Acl::from_iter([AclItem::new(ACL_ID_PUBLIC, Oid(10), ACL_SELECT, 0), owner])
}

/// initdb grants PUBLIC USAGE on pg_catalog and public; information_schema
/// keeps the same default until its views arrive.
fn system_namespace_acl(owner: Oid) -> Acl {
    Acl::from_iter([
        AclItem::new(ACL_ID_PUBLIC, owner, ACL_USAGE, 0),
        AclItem::new(owner, owner, ACL_ALL_RIGHTS_SCHEMA, 0),
    ])
}

const NAMESPACES: &[(Oid, &str)] = &[
    (Oid(11), "pg_catalog"),
    (Oid(2200), "public"),
    (Oid(13207), "information_schema"),
];

impl Reader<'_> {
    // seed() checks each expected tuple. Also reject extra rows, even
    // when their secondary indexes have been populated consistently.
    fn verify_seed_inventory(self) -> Result<()> {
        let first = Oid(FIRST);
        let namespaces = self.all::<Namespace>()?;
        if namespaces.iter().filter(|n| n.oid < first).count() != NAMESPACES.len()
            || namespaces.iter().any(|n| {
                n.nspowner != Oid(10)
                    || n.nspname.is_empty()
                    || (n.oid >= first && n.nspname.starts_with("pg_"))
            })
            || self.all::<Proc>()?.len()
                != builtin_operators().count() + builtin_procedures().count()
            || self.all::<Cast>()?.len() != CASTS.len()
            || self.all::<Collation>()?.len() != COLLATIONS.len()
            || self.all::<Operator>()?.len() != builtin_operators().count()
            || self.all::<TypeDefinition>()?.iter().filter(|t| t.oid < first).count()
                != builtin_types().count() + TABLES.len()
        {
            return Err(Error::InvalidCatalog);
        }
        Ok(())
    }
}

trait Seed: Copy {
    fn accept<T: Record + PartialEq>(self, row: &T) -> Result<()>;

    fn seed(self) -> Result<()> {
        for &(oid, name) in NAMESPACES {
            self.accept(&Namespace {
                oid,
                nspname: name.into(),
                nspowner: Oid(10),
                nspacl: Some(system_namespace_acl(Oid(10))),
            })?;
        }
        for ty in builtin_types() {
            self.accept(&ty)?;
        }
        for &(oid, name, provider) in COLLATIONS {
            self.accept(&Collation {
                oid,
                collname: name.into(),
                collnamespace: Oid(11),
                collprovider: provider.into(),
                collisdeterministic: 1,
                collencoding: -1,
            })?;
        }
        for cast in CASTS {
            self.accept(&Cast {
                oid: cast.oid,
                castsource: cast.source,
                casttarget: cast.target,
                castfunc: cast.function,
                castcontext: cast.context.code().into(),
                castmethod: if cast.function == Oid::INVALID { "b" } else { "f" }.into(),
            })?;
        }
        for function in builtin_procedures() {
            self.accept(&function)?;
        }
        for (function, operator) in builtin_operators() {
            self.accept(&function)?;
            self.accept(&operator)?;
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
                Oid(11),
                LocalTabletId(d.oid.0),
                "r",
                Oid(10000 + d.oid.0),
                visible.len(),
            );
            class.relisshared = d.shared.into();
            class.relhasindex = (!d.indexes.is_empty()).into();
            class.relacl = Some(system_table_acl(d.oid));
            self.accept(&class)?;
            self.accept(&class.row_type())?;
            for (n, c) in visible.iter().enumerate() {
                self.accept(&Attribute::new(class.oid, n + 1, c)?)?;
            }
            for index in d.indexes {
                let mut idx = Class::relation(
                    index.oid,
                    index.name,
                    Oid(11),
                    LocalTabletId(if index.primary { 0 } else { index.oid.0 }),
                    "i",
                    Oid::INVALID,
                    index.keys.len(),
                );
                idx.relisshared = d.shared.into();
                self.accept(&idx)?;
                let mut numbers = Vec::with_capacity(index.keys.len());
                for (n, key) in index.keys.iter().enumerate() {
                    let pos = visible
                        .iter()
                        .position(|c| c.definition.name == key.as_bytes())
                        .ok_or(Error::InvalidCatalog)?;
                    self.accept(&Attribute::new(idx.oid, n + 1, visible[pos])?)?;
                    numbers.push((pos + 1).to_string());
                }
                self.accept(&IndexEntry {
                    indexrelid: index.oid,
                    indrelid: d.oid,
                    indisunique: index.unique.into(),
                    indisprimary: index.primary.into(),
                    indisvalid: 1,
                    indkey: numbers.join(" "),
                    _column: 0,
                })?;
            }
        }
        Ok(())
    }
}

// This database's default is C. Both SQL identities use byte ordering.
pub(super) const COLLATIONS: &[(Oid, &str, &str)] =
    &[(Oid::DEFAULT_COLLATION, "default", "d"), (Oid::C_COLLATION, "C", "c")];

fn builtin_types() -> impl Iterator<Item = TypeDefinition> {
    Oid::BUILTINS
        .iter()
        .map(|&oid| TypeDefinition {
            oid,
            typname: oid.name().into(),
            typnamespace: Oid(11),
            typtype: if oid.pseudo() { "p" } else { "b" }.into(),
            typrelid: Oid::INVALID,
            typlen: oid.len_bytes().into(),
            typcollation: oid.default_collation(),
            typcategory: oid.category().into(),
            typispreferred: oid.preferred().into(),
            typacl: None,
        })
}

fn builtin_procedures() -> impl Iterator<Item = Proc> {
    ::sql_types::postgres::SESSION_PROCEDURES
        .iter()
        .map(|p| (p.oid, p.name, p.args, p.result))
        .chain(FUNCTIONS.iter().map(|p| (p.oid, p.name, p.args, p.result)))
        .map(|(oid, name, args, result)| Proc {
            oid,
            proname: name.into(),
            pronamespace: Oid(11),
            prorettype: result,
            pronargs: args.len() as i64,
            proargtypes: argument_vector(args),
            proacl: None,
        })
}

fn builtin_operators() -> impl Iterator<Item = (Proc, Operator)> {
    use ::sql_types::postgres::OPERATORS;
    let comparisons = OPERATORS.iter().map(|op| {
        (
            op.oid,
            op.operation.symbol(),
            op.proc_oid,
            op.function,
            &op.operands[..],
            Oid::BOOL,
        )
    });
    let arithmetic = ARITHMETIC.iter().map(|(oid, op, proc)| {
        (*oid, op.symbol(), proc.oid, proc.name, proc.args, proc.result)
    });
    let concat = (Oid(654), "||", CONCAT.oid, CONCAT.name, CONCAT.args, CONCAT.result);
    let unary=UNARY.iter().map(|(oid,symbol,p)|(*oid,*symbol,p.oid,p.name,p.args,p.result));
    comparisons.chain(arithmetic).chain([concat]).chain(unary).map(|(oid, symbol, proc_oid, name, args, result)| {
        let (left, right) = match *args {
            [r] => (Oid::INVALID, r),
            [l, r] => (l, r),
            _ => unreachable!(),
        };
        let function = Proc {
            oid: proc_oid,
            proname: name.into(),
            pronamespace: Oid(11),
            prorettype: result,
            pronargs: args.len() as i64,
            proargtypes: argument_vector(args),
            proacl: None,
        };
        let operator = Operator {
            oid,
            oprname: symbol.into(),
            oprnamespace: Oid(11),
            oprleft: left,
            oprright: right,
            oprresult: result,
            oprcode: proc_oid,
        };
        (function, operator)
    })
}

#[test]
fn rejects_mistyped_index_keys_and_unowned_storage() {
    for damage in [
        "attribute",
        "layout",
        "root",
        "owner",
        "orphan",
        "procedure",
        "cast_context",
        "procedure_signature",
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
                let changed = Cast { castcontext: "e".into(), ..old.clone() };
                Writer { read, tx: &engine.catalog_transaction(&tx) }.change(Some(&old), Some(&changed)).unwrap();
            }
            "procedure_signature" => {
                let old = read.require::<Proc>(Oid(65)).unwrap();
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
                    oprcode: Oid(66),
                    ..old.clone()
                };
                Writer { read, tx: &engine.catalog_transaction(&tx) }
                    .change(Some(&old), Some(&changed))
                    .unwrap();
            }
            "procedure" => {
                let mut proc = builtin_operators().next().unwrap().0;
                proc.oid = Oid(FIRST);
                proc.proname = "extra".into();
                Writer { read, tx: &engine.catalog_transaction(&tx) }.insert(&proc).unwrap();
            }
            "operator" => {
                let mut op = builtin_operators().next().unwrap().1;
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
                        nspowner: Oid(10),
                        nspacl: None,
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
                let roots = edit.new_tablets(2).unwrap();
                engine.stage_roots(&tx, &roots).unwrap();
                let layout = row_store::RowCodec::physical_layout(&schema).unwrap();
                engine.stage_layout(&tx, roots[0], Some(&layout)).unwrap();
                let index = InlineIndex {
                    generated: false,
                    name: b"extra".to_vec(),
                    slot: 0,
                    unique: false,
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
                    tablet: roots[1],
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

#[test]
fn root_role_has_full_attributes() {
    let tmp = tempfile::tempdir().unwrap();
    let store = crate::races::store(tmp.path());
    let catalog = ClusterCatalog;
    let snapshot = store.snapshot(None).unwrap();
    let root = catalog.shared(&snapshot).require::<Role>(Oid(10)).unwrap();
    assert_eq!(root.rolname, "root");
    assert_eq!(
        (
            root.rolsuper,
            root.rolinherit,
            root.rolcreaterole,
            root.rolcreatedb,
            root.rolreplication,
            root.rolbypassrls,
            root.rolcanlogin,
        ),
        (1, 1, 1, 1, 1, 1, 1)
    );
    assert_eq!(root.rolconnlimit, -1);
    assert_eq!((root.rolpassword, root.rolvaliduntil, root.rolconfig), (None, None, None));
}

#[test]
fn system_tables_get_postgres_default_privileges() {
    let tmp = tempfile::tempdir().unwrap();
    let store = crate::races::store(tmp.path());
    let catalog = ClusterCatalog;
    let snapshot = store.snapshot(None).unwrap();
    // pg_class rows live in every database, including those of shared tables.
    let reader = catalog
        .database(&snapshot, DEFAULT_DATABASE)
        .unwrap()
        .local(&snapshot);
    let owner_only = Acl::from_iter([AclItem::new(Oid(10), Oid(10), ACL_ALL_RIGHTS_RELATION, 0)]);
    let world_readable = Acl::from_iter([
        AclItem::new(ACL_ID_PUBLIC, Oid(10), ACL_SELECT, 0),
        AclItem::new(Oid(10), Oid(10), ACL_ALL_RIGHTS_RELATION, 0),
    ]);
    for class in reader.all::<Class>().unwrap() {
        if class.oid.0 >= FIRST {
            continue;
        }
        // Indexes carry no privileges, as in PostgreSQL.
        let expected = match class.relkind.as_str() {
            "i" => None,
            _ if class.oid == Role::DEF.oid => Some(owner_only.clone()),
            _ => Some(world_readable.clone()),
        };
        assert_eq!(class.relacl, expected, "{}", class.relname);
    }
}

#[test]
fn system_schemas_grant_public_usage() {
    let tmp = tempfile::tempdir().unwrap();
    let store = crate::races::store(tmp.path());
    let catalog = ClusterCatalog;
    let snapshot = store.snapshot(None).unwrap();
    let reader = catalog
        .database(&snapshot, DEFAULT_DATABASE)
        .unwrap()
        .local(&snapshot);
    for oid in [Oid(11), Oid(2200), Oid(13207)] {
        assert_eq!(
            reader.require::<Namespace>(oid).unwrap().nspacl,
            Some(Acl::from_iter([
                AclItem::new(ACL_ID_PUBLIC, Oid(10), ACL_USAGE, 0),
                AclItem::new(Oid(10), Oid(10), ACL_ALL_RIGHTS_SCHEMA, 0),
            ]))
        );
    }
    // A user schema starts without an ACL.
    let tx = store.begin(Isolation::ReadCommitted, false).unwrap();
    catalog
        .database(&snapshot, DEFAULT_DATABASE)
        .unwrap()
        .edit(&store.catalog_transaction(&tx), &snapshot)
        .create_schema("app", false)
        .unwrap();
    store.commit(&tx).unwrap();
    let snapshot = store.snapshot(None).unwrap();
    let reader = catalog
        .database(&snapshot, DEFAULT_DATABASE)
        .unwrap()
        .local(&snapshot);
    assert_eq!(
        reader
            .require::<Namespace>(reader.namespace("app").unwrap().unwrap())
            .unwrap()
            .nspacl,
        None
    );
}

#[test]
fn rejects_acl_and_owner_references_to_unknown_roles() {
    use catalog_types::acl::{ACL_SELECT, ACL_USAGE};
    for damage in [
        "acl_grantee",
        "acl_grantor",
        "namespace_owner",
        "table_owner",
        "membership_member",
        "default_acl_role",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let store = crate::races::store(tmp.path());
        let catalog = ClusterCatalog;
        catalog.validate_storage_references(&store).unwrap();
        let snapshot = store.snapshot(None).unwrap();
        let tx = store.begin(Isolation::ReadCommitted, false).unwrap();
        let shared = catalog.shared(&snapshot);
        let read = shared.database(DEFAULT_DATABASE).unwrap();
        let bogus = Oid(FIRST + 500);
        let namespace = Namespace {
            oid: Oid(16000),
            nspname: "extra".into(),
            nspowner: Oid(10),
            nspacl: None,
        };
        let class = Class::relation(
            Oid(16001),
            "extra",
            Oid(16000),
            LocalTabletId(FIRST + 501),
            "r",
            Oid(16002),
            0,
        );
        match damage {
            "acl_grantee" => Writer { read, tx: &store.catalog_transaction(&tx) }.insert(&Namespace {
                nspacl: Some(Acl::from_iter([AclItem::new(
                    bogus,
                    Oid(10),
                    ACL_SELECT,
                    0,
                )])),
                ..namespace
            }),
            "acl_grantor" => Writer { read, tx: &store.catalog_transaction(&tx) }.insert(&Namespace {
                nspacl: Some(Acl::from_iter([AclItem::new(
                    Oid(10),
                    bogus,
                    ACL_SELECT,
                    0,
                )])),
                ..namespace
            }),
            "namespace_owner" => Writer { read, tx: &store.catalog_transaction(&tx) }.insert(&Namespace {
                nspowner: bogus,
                nspacl: Some(Acl::from_iter([AclItem::new(
                    Oid(10),
                    Oid(10),
                    ACL_USAGE,
                    0,
                )])),
                ..namespace
            }),
            "table_owner" => Writer { read, tx: &store.catalog_transaction(&tx) }.insert(&Class {
                relowner: bogus,
                ..class
            }),
            "membership_member" => Writer {
                read: shared,
                tx: &store.catalog_transaction(&tx),
            }
            .insert(&Membership {
                oid: Oid(16000),
                roleid: Oid(10),
                member: bogus,
                grantor: Oid(10),
                admin_option: 0,
                inherit_option: 1,
                set_option: 1,
            }),
            "default_acl_role" => Writer { read, tx: &store.catalog_transaction(&tx) }.insert(&DefaultAcl {
                oid: Oid(16000),
                defaclrole: bogus,
                defaclnamespace: Oid(0),
                defaclobjtype: "r".into(),
                defaclacl: Acl::empty(),
            }),
            _ => unreachable!(),
        }
        .unwrap();
        store.commit(&tx).unwrap();
        assert!(
            matches!(
                ClusterCatalog.validate_storage_references(&store),
                Err(Error::InvalidCatalog)
            ),
            "{damage}"
        );
    }
}
