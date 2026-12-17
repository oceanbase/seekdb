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

//! PostgreSQL 19 seed rows for pg_am, pg_opfamily, pg_opclass and pg_amop.
//! Strategy numbers are specific to each access method.

use super::*;
use ::sql_types::postgres::{builtins::{OperatorName, OPERATORS}, Comparison};

const BTREE: Oid = Oid(403);
const BTREE_STRATEGIES: [Comparison; 5] = [
    Comparison::Lt, Comparison::Le, Comparison::Eq, Comparison::Ge, Comparison::Gt,
];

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

pub(super) fn method() -> AccessMethod {
    AccessMethod {
        oid: BTREE,
        amname: "btree".into(),
        amtype: AccessMethodKind::Index,
    }
}

pub(super) fn families() -> impl Iterator<Item = OperatorFamily> {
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

pub(super) fn classes() -> impl Iterator<Item = OperatorClass> {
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

pub(super) fn members() -> impl Iterator<Item = AccessMethodOperator> {
    OPERATORS.iter().filter_map(|operator| {
        let OperatorName::Comparison(operation) = operator.name else { return None };
        let index = BTREE_STRATEGIES.iter().position(|&strategy| strategy == operation)?;
        let &[left, right] = operator.procedure.args else { return None };
        let (_, rows) = MEMBERS.iter().find(|entry| entry.0 == [left, right])?;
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
