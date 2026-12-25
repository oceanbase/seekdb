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

//! PostgreSQL 19 seed rows for pg_amop.
//! Strategy numbers are specific to each access method.

use super::*;
use ::sql_types::postgres::{builtins::{OperatorName, OPERATORS}, Comparison};

const BTREE_STRATEGIES: [Comparison; 5] = [
    Comparison::Lt, Comparison::Le, Comparison::Eq, Comparison::Ge, Comparison::Gt,
];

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

/// pg_operator.dat in PostgreSQL 19. Hash-join eligibility is declared
/// independently from B-tree membership and the MERGES flag.
pub(super) fn hash_joinable(operator: Oid) -> bool {
    matches!(operator.0,
        15 | 91 | 92 | 93 | 94 | 96 | 98 | 254 | 260 | 352 | 385 | 387 | 410 |
        416 | 532 | 533 | 607 | 620 | 649 | 670 | 974 | 1054 | 1070 | 1093 | 1108 |
        1120 | 1130 | 1201 | 1220 | 1320 | 1330 | 1550 | 1752 | 1862 | 1868 | 1955 |
        2060 | 2860 | 2972 | 2988 | 3222 | 3240 | 3362 | 3516 | 3882 | 5068 | 6443)
}

pub(super) fn comparison_links(name: OperatorName, left: Oid, right: Oid) -> (Oid, Oid, i64) {
    use Comparison::*;
    let OperatorName::Comparison(op) = name else { return (Oid::INVALID, Oid::INVALID, 0) };
    let (commuted, negated) = match op {
        Eq => (Eq, Ne),
        Ne => (Ne, Eq),
        Lt => (Gt, Ge),
        Le => (Ge, Gt),
        Gt => (Lt, Le),
        Ge => (Le, Lt),
        NullSafeEq => return (Oid::INVALID, Oid::INVALID, 0),
    };
    let find = |cmp, args: [Oid; 2]| OPERATORS.iter()
        .find(|entry| matches!(entry.name, OperatorName::Comparison(c) if c == cmp)
            && entry.procedure.args() == args)
        .map_or(Oid::INVALID, |entry| entry.oid);
    let merge = op == Eq && MEMBERS.iter().any(|(types, _)| *types == [left, right]);
    (find(commuted, [right, left]), find(negated, [left, right]), merge.into())
}

pub(super) fn members() -> impl Iterator<Item = AccessOperator> {
    OPERATORS.iter().filter_map(|operator| {
        let OperatorName::Comparison(operation) = operator.name else { return None };
        let index = BTREE_STRATEGIES.iter().position(|&strategy| strategy == operation)?;
        let &[left, right] = operator.procedure.args() else { return None };
        let (_, rows) = MEMBERS.iter().find(|entry| entry.0 == [left, right])?;
        let family = opclass::btree_family(left)?;
        Some(AccessOperator {
            oid: Oid(rows[index]),
            amopfamily: family,
            amoplefttype: left,
            amoprighttype: right,
            amopstrategy: index as i64 + 1,
            amoppurpose: OperatorPurpose::Search,
            amopopr: operator.oid,
            amopmethod: opclass::BTREE,
            amopsortfamily: Oid::INVALID,
        })
    })
}
