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

//! Default B-tree families supported by native index keys.

use super::*;
use ::sql_types::postgres::{Comparison, BTREE_STRATEGIES, OPERATORS};

const BTREE: Oid = Oid(403);
// Native indexes currently use the default class of their input type.
const CLASSES: &[(Oid, &str, Oid, Oid)] = &[
    (Oid(10003), "bool_ops", Oid::BOOL, Oid(424)),
    (Oid(10004), "bpchar_ops", Oid::BPCHAR, Oid(426)),
    (Oid(10006), "bytea_ops", Oid::BYTEA, Oid(428)),
    (Oid(10007), "char_ops", Oid::CHAR, Oid(429)),
    (Oid(10012), "float4_ops", Oid::FLOAT4, Oid(1970)),
    (Oid(3123), "float8_ops", Oid::FLOAT8, Oid(1970)),
    (Oid(1979), "int2_ops", Oid::INT2, Oid(1976)),
    (Oid(1978), "int4_ops", Oid::INT4, Oid(1976)),
    (Oid(3124), "int8_ops", Oid::INT8, Oid(1976)),
    (Oid(10028), "name_ops", Oid::NAME, Oid(1994)),
    (Oid(3125), "numeric_ops", Oid::NUMERIC, Oid(1988)),
    (Oid(1981), "oid_ops", Oid::OID, Oid(1989)),
    (Oid(3126), "text_ops", Oid::TEXT, Oid(1994)),
];

pub(crate) fn method() -> AccessMethod {
    AccessMethod {
        oid: BTREE,
        amname: "btree".into(),
        amtype: AccessMethodKind::Index,
    }
}

pub(crate) fn families() -> impl Iterator<Item = OperatorFamily> {
    [
        (Oid(424), "bool_ops"),
        (Oid(426), "bpchar_ops"),
        (Oid(428), "bytea_ops"),
        (Oid(429), "char_ops"),
        (Oid(1970), "float_ops"),
        (Oid(1976), "integer_ops"),
        (Oid(1988), "numeric_ops"),
        (Oid(1989), "oid_ops"),
        (Oid(1994), "text_ops"),
    ]
        .into_iter()
        .map(|(oid, name)| OperatorFamily {
            oid,
            opfmethod: BTREE,
            opfname: name.into(),
            opfnamespace: PG_CATALOG,
            opfowner: Oid(10),
        })
}

pub(crate) fn classes() -> impl Iterator<Item = OperatorClass> {
    CLASSES
        .iter()
        .map(|&(oid, name, input, family)| OperatorClass {
            oid,
            opcmethod: BTREE,
            opcname: name.into(),
            opcnamespace: PG_CATALOG,
            opcowner: Oid(10),
            opcfamily: family,
            opcintype: input,
            opcdefault: 1,
        })
}

// Pinned PostgreSQL 19 postgres.bki. Each group lists the pg_amop row OIDs
// in strategy order. No execution decision depends on their numeric order.
const MEMBERS: &[([Oid; 2], [u32; 5])] = &[
    ([Oid::FLOAT4, Oid::FLOAT4], [10070, 10071, 10072, 10073, 10074]),
    ([Oid::FLOAT8, Oid::FLOAT8], [10080, 10081, 10082, 10083, 10084]),
    ([Oid::FLOAT4, Oid::FLOAT8], [10075, 10076, 10077, 10078, 10079]),
    ([Oid::FLOAT8, Oid::FLOAT4], [10085, 10086, 10087, 10088, 10089]),
    ([Oid::NUMERIC, Oid::NUMERIC], [10200, 10201, 10202, 10203, 10204]),
    ([Oid::BOOL, Oid::BOOL], [10205, 10206, 10207, 10208, 10209]),
    ([Oid::BYTEA, Oid::BYTEA], [10120, 10121, 10122, 10123, 10124]),
    ([Oid::CHAR, Oid::CHAR], [10090, 10091, 10092, 10093, 10094]),
    ([Oid::NAME, Oid::NAME], [10100, 10101, 10102, 10103, 10104]),
    ([Oid::INT8, Oid::INT8], [10030, 10031, 10032, 10033, 10034]),
    ([Oid::INT2, Oid::INT2], [10000, 10001, 10002, 10003, 10004]),
    ([Oid::INT4, Oid::INT4], [10015, 10016, 10017, 10018, 10019]),
    ([Oid::TEXT, Oid::TEXT], [10095, 10096, 10097, 10098, 10099]),
    ([Oid::OID, Oid::OID], [10045, 10046, 10047, 10048, 10049]),
    ([Oid::BPCHAR, Oid::BPCHAR], [10115, 10116, 10117, 10118, 10119]),
    ([Oid::INT8, Oid::INT2], [10035, 10036, 10037, 10038, 10039]),
    ([Oid::INT8, Oid::INT4], [10040, 10041, 10042, 10043, 10044]),
    ([Oid::INT2, Oid::INT8], [10010, 10011, 10012, 10013, 10014]),
    ([Oid::INT2, Oid::INT4], [10005, 10006, 10007, 10008, 10009]),
    ([Oid::INT4, Oid::INT8], [10025, 10026, 10027, 10028, 10029]),
    ([Oid::INT4, Oid::INT2], [10020, 10021, 10022, 10023, 10024]),
];

pub(crate) fn members() -> impl Iterator<Item = AccessMethodOperator> {
    OPERATORS.iter().filter_map(|operator| {
        let index = BTREE_STRATEGIES
            .iter()
            .position(|&operation| operator.operation == operation)?;
        let [left, right] = operator.operands;
        let (_, rows) = MEMBERS.iter().find(|entry| entry.0 == operator.operands)?;
        let family = CLASSES.iter().find(|entry| entry.2 == left)?.3;
        Some(AccessMethodOperator {
            oid: Oid(rows[index]),
            amopfamily: family,
            amoplefttype: left,
            amoprighttype: right,
            amopstrategy: index as i64 + 1,
            amoppurpose: OperatorPurpose::Search,
            amopopr: operator.oid,
            amopmethod: BTREE,
            amopsortfamily: Oid::INVALID,
        })
    })
}

impl Resolver<'_, '_> {
    fn native_family(self, input: Oid) -> Result<Option<Oid>> {
        let Some(&(class, _, _, family)) = CLASSES.iter().find(|entry| entry.2 == input) else {
            return Ok(None);
        };
        let Some(row) = self.reader.get::<OperatorClass>(class)? else {
            return Ok(None);
        };
        Ok((row.opcmethod == BTREE
            && row.opcdefault == 1
            && row.opcintype == input
            && row.opcfamily == family)
            .then_some(family))
    }

    /// Require both catalog membership and an implementation known to agree
    /// with storage ordering. A remapped operator remains a residual predicate.
    pub fn btree_strategy(self, operator: Oid, procedure: Oid) -> Result<Option<Comparison>> {
        let Some(kernel) = OPERATORS
            .iter()
            .find(|entry| entry.oid == operator && entry.proc_oid == procedure)
        else {
            return Ok(None);
        };
        let [left, right] = kernel.operands;
        let Some(family) = self.native_family(left)? else {
            return Ok(None);
        };
        if left != right && self.native_family(right)? != Some(family) {
            return Ok(None);
        }
        let key = search_operator_key(operator, family);
        let Some(row) = self
            .reader
            .lookup::<AccessMethodOperator>(Oid(2654), &key)?
        else {
            return Ok(None);
        };
        if row.amopmethod != BTREE
            || row.amopfamily != family
            || row.amopopr != operator
            || row.amoppurpose != OperatorPurpose::Search
            || row.amopsortfamily != Oid::INVALID
            || [row.amoplefttype, row.amoprighttype] != kernel.operands
            || !(1..=BTREE_STRATEGIES.len() as i64).contains(&row.amopstrategy)
        {
            return Ok(None);
        }
        let strategy = BTREE_STRATEGIES[row.amopstrategy as usize - 1];
        let Some(declaration) = self.reader.get::<Operator>(operator)? else {
            return Ok(None);
        };
        if strategy != kernel.operation
            || declaration.oprcode != procedure
            || !self
                .reader
                .get::<OperatorFamily>(family)?
                .is_some_and(|row| row.opfmethod == BTREE)
            || !self
                .reader
                .get::<AccessMethod>(BTREE)?
                .is_some_and(|row| row.amtype == AccessMethodKind::Index)
        {
            return Ok(None);
        }
        self.operator_row(declaration)?;
        Ok(Some(strategy))
    }
}

#[test]
fn search_bounds_require_the_visible_family_member_and_kernel() -> error::Result<()> {
    let directory = tempfile::tempdir().unwrap();
    let engine = races::store(directory.path());
    let cache = Cache::default();
    let view = engine.snapshot(None)?;
    let db = ClusterCatalog
        .database(&view, DEFAULT_DATABASE)?
        .with_cache(&cache);
    let original = db.resolver(&view);
    let mut supported = 0;
    for operator in OPERATORS {
        let strategy = original.btree_strategy(operator.oid, operator.proc_oid)?;
        let expected = (operator.operation != Comparison::Ne).then_some(operator.operation);
        assert_eq!(strategy, expected, "operator {}", operator.oid);
        supported += usize::from(strategy.is_some());
    }
    assert_eq!(supported, 105);

    let transaction = engine.begin(engine::Isolation::ReadCommitted, false)?;
    let writer = Writer {
        read: db.local(&view),
        tx: &engine.catalog_transaction(&transaction),
    };
    // Exercise independent failure modes without disturbing the visible
    // operator or procedure rows for the second and third comparisons.
    let equal = writer.read.require::<Operator>(Oid(96))?;
    let remapped = Operator {
        oprcode: Oid(66),
        ..equal.clone()
    };
    writer.change(Some(&equal), Some(&remapped))?;
    let cross_type = writer.read.require::<AccessMethodOperator>(Oid(10042))?;
    writer.remove(&cross_type)?;
    let int2 = writer.read.require::<AccessMethodOperator>(Oid(10002))?;
    let invalid = AccessMethodOperator {
        amopstrategy: 9,
        ..int2.clone()
    };
    writer.change(Some(&int2), Some(&invalid))?;
    let name = writer.read.require::<OperatorClass>(Oid(10028))?;
    writer.remove(&name)?;

    let changed = engine.catalog_snapshot(&transaction)?;
    let local = db.resolver(&changed);
    assert_eq!(local.btree_strategy(equal.oid, remapped.oprcode)?, None);
    for (operator, procedure) in [(96, 65), (416, 474), (94, 63), (93, 62)] {
        assert_eq!(local.btree_strategy(Oid(operator), Oid(procedure))?, None);
        assert_eq!(
            original.btree_strategy(Oid(operator), Oid(procedure))?,
            Some(Comparison::Eq)
        );
    }
    engine.abort(&transaction)?;
    Ok(())
}
