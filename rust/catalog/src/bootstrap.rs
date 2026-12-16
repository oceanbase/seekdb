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
use ::sql_types::postgres::routines::{ProcedureKind, ARITHMETIC, CASTS, CONCAT, FUNCTIONS, UNARY};
use crate::*;
use catalog_storage::{Bootstrap, LAYOUT_PREFIX, METADATA_TABLET};
use storage_row::ScanRange;
#[cfg(test)]
use engine::Isolation;
use std::ops::Bound::Unbounded;

mod aggregate;
mod index;

const FORMAT: &[u8] = b"pg-catalog-v12";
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
        shared.verify_ownership()?;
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
            reader.verify_dependencies()?;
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

const NAMESPACES: &[(Oid, &str)] = &[
    (PG_CATALOG, "pg_catalog"),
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
            || self.all::<Aggregate>()?.len() != aggregate::entries().len()
            || self.all::<Cast>()?.len() != CASTS.len()
            || self.all::<Collation>()?.len() != COLLATIONS.len()
            || self.all::<Operator>()?.len() != builtin_operators().count()
            || self.all::<AccessMethod>()?.len() != 1
            || self.all::<OperatorFamily>()?.len() != index::families().count()
            || self.all::<OperatorClass>()?.len() != index::classes().count()
            || self.all::<AccessMethodOperator>()?.len() != index::members().count()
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
            })?;
        }
        for ty in builtin_types() {
            self.accept(&ty)?;
        }
        for &(oid, name, provider) in COLLATIONS {
            self.accept(&Collation {
                oid,
                collname: name.into(),
                collnamespace: PG_CATALOG,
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
                castcontext: cast.context,
                castmethod: if cast.function == Oid::INVALID {
                    CastMethod::Binary
                } else {
                    CastMethod::Function
                },
            })?;
        }
        for function in builtin_procedures() {
            self.accept(&function)?;
        }
        for (function, operator) in builtin_operators() {
            self.accept(&function)?;
            self.accept(&operator)?;
        }
        for aggregate in aggregate::entries() {
            self.accept(&aggregate)?;
        }
        self.accept(&index::method())?;
        for family in index::families() {
            self.accept(&family)?;
        }
        for class in index::classes() {
            self.accept(&class)?;
        }
        for member in index::members() {
            self.accept(&member)?;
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
            class.relisshared = d.shared.into();
            class.relhasindex = (!d.indexes.is_empty()).into();
            self.accept(&class)?;
            self.accept(&class.row_type())?;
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
            typnamespace: PG_CATALOG,
            typtype: if oid.pseudo() { "p" } else { "b" }.into(),
            typrelid: Oid::INVALID,
            typlen: oid.len_bytes().into(),
            typcollation: oid.default_collation(),
            typcategory: oid.category().into(),
            typispreferred: oid.preferred().into(),
        })
}

fn builtin_procedures() -> impl Iterator<Item = Proc> {
    ::sql_types::postgres::SESSION_PROCEDURES
        .iter()
        .map(|p| (p.oid, p.name, p.args, p.result, ProcedureKind::Function, Oid::INVALID))
        .chain(FUNCTIONS.iter().map(|p| (p.oid, p.name, p.args, p.result, p.kind, p.variadic)))
        .chain(::sql_types::postgres::AGGREGATE_SUPPORT_PROCEDURES.iter()
            .map(|p| (p.oid, p.name, p.args, p.result, ProcedureKind::Function, Oid::INVALID)))
        .map(|(oid, name, args, result, prokind, provariadic)| Proc {
            provariadic,
            prokind,
            oid,
            proname: name.into(),
            pronamespace: PG_CATALOG,
            prorettype: result,
            pronargs: args.len() as i64,
            proargtypes: argument_vector(args),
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
            prokind: ProcedureKind::Function,
            provariadic: Oid::INVALID,
            oid: proc_oid,
            proname: name.into(),
            pronamespace: PG_CATALOG,
            prorettype: result,
            pronargs: args.len() as i64,
            proargtypes: argument_vector(args),
        };
        let operator = Operator {
            oid,
            oprname: symbol.into(),
            oprnamespace: PG_CATALOG,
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
                let old = read.require::<Aggregate>(Oid(2803)).unwrap();
                let changed = Aggregate { agginitval: None, ..old.clone() };
                Writer { read, tx: &engine.catalog_transaction(&tx) }
                    .change(Some(&old), Some(&changed))
                    .unwrap();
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
