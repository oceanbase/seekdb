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

//! Operator class signatures from PostgreSQL 19. The seed also provides
//! the fixed OIDs for indexed lookups of default classes.
use super::*;
use sql_types::postgres::Builtin;

pub(crate) const BTREE: Oid = Oid(403);
const HASH: Oid = Oid(405);

const FAMILIES: &[(u32, Oid, &str)] = &[
    (397, BTREE, "array_ops"),
    (2099, BTREE, "money_ops"),
    (424, BTREE, "bool_ops"),
    (426, BTREE, "bpchar_ops"),
    (427, HASH, "bpchar_ops"),
    (434, BTREE, "datetime_ops"),
    (435, HASH, "date_ops"),
    (627, HASH, "array_ops"),
    (1974, BTREE, "network_ops"),
    (1988, BTREE, "numeric_ops"),
    (1976, BTREE, "integer_ops"),
    (1977, HASH, "integer_ops"),
    (1989, BTREE, "oid_ops"),
    (1990, HASH, "oid_ops"),
    (1994, BTREE, "text_ops"),
    (1995, HASH, "text_ops"),
    (2040, HASH, "timestamp_ops"),
    (2095, BTREE, "text_pattern_ops"),
    (2097, BTREE, "bpchar_pattern_ops"),
    (2222, HASH, "bool_ops"),
    (2229, HASH, "text_pattern_ops"),
    (2231, HASH, "bpchar_pattern_ops"),
    (2994, BTREE, "record_ops"),
    (3194, BTREE, "record_image_ops"),
    (6194, HASH, "record_ops"),
];

const CLASSES: &[(u32, Oid, &str, u32, Builtin, bool)] = &[
    (10047, BTREE, "money_ops", 2099, Builtin::Money, true),
    (1978, BTREE, "int4_ops", 1976, Builtin::Int4, true),
    (1979, BTREE, "int2_ops", 1976, Builtin::Int2, true),
    (1981, BTREE, "oid_ops", 1989, Builtin::Oid, true),
    (3122, BTREE, "date_ops", 434, Builtin::Date, true),
    (3124, BTREE, "int8_ops", 1976, Builtin::Int8, true),
    (3125, BTREE, "numeric_ops", 1988, Builtin::Numeric, true),
    (10015, BTREE, "inet_ops", 1974, Builtin::Inet, true),
    (10009, BTREE, "cidr_ops", 1974, Builtin::Inet, false),
    (3126, BTREE, "text_ops", 1994, Builtin::Text, true),
    (3128, BTREE, "timestamp_ops", 434, Builtin::Timestamp, true),
    (4217, BTREE, "text_pattern_ops", 2095, Builtin::Text, false),
    (
        4218,
        BTREE,
        "varchar_pattern_ops",
        2095,
        Builtin::Text,
        false,
    ),
    (
        4219,
        BTREE,
        "bpchar_pattern_ops",
        2097,
        Builtin::Bpchar,
        false,
    ),
    (10000, BTREE, "array_ops", 397, Builtin::AnyArray, true),
    (10001, HASH, "array_ops", 627, Builtin::AnyArray, true),
    (10003, BTREE, "bool_ops", 424, Builtin::Bool, true),
    (10004, BTREE, "bpchar_ops", 426, Builtin::Bpchar, true),
    (10005, HASH, "bpchar_ops", 427, Builtin::Bpchar, true),
    (10011, HASH, "date_ops", 435, Builtin::Date, true),
    (10019, HASH, "int2_ops", 1977, Builtin::Int2, true),
    (10020, HASH, "int4_ops", 1977, Builtin::Int4, true),
    (10021, HASH, "int8_ops", 1977, Builtin::Int8, true),
    (10028, BTREE, "name_ops", 1994, Builtin::Name, true),
    (10029, HASH, "name_ops", 1995, Builtin::Name, true),
    (10031, HASH, "oid_ops", 1990, Builtin::Oid, true),
    (10034, BTREE, "record_ops", 2994, Builtin::Record, true),
    (10035, HASH, "record_ops", 6194, Builtin::Record, true),
    (
        10036,
        BTREE,
        "record_image_ops",
        3194,
        Builtin::Record,
        false,
    ),
    (10037, HASH, "text_ops", 1995, Builtin::Text, true),
    (10044, BTREE, "varchar_ops", 1994, Builtin::Text, false),
    (10045, HASH, "varchar_ops", 1995, Builtin::Text, false),
    (10046, HASH, "timestamp_ops", 2040, Builtin::Timestamp, true),
    (10048, HASH, "bool_ops", 2222, Builtin::Bool, true),
    (10058, HASH, "text_pattern_ops", 2229, Builtin::Text, false),
    (
        10059,
        HASH,
        "varchar_pattern_ops",
        2229,
        Builtin::Text,
        false,
    ),
    (
        10060,
        HASH,
        "bpchar_pattern_ops",
        2231,
        Builtin::Bpchar,
        false,
    ),
];

pub(crate) fn families() -> impl Iterator<Item = OperatorFamily> {
    FAMILIES.iter().map(|&(id, method, name)| OperatorFamily {
        oid: Oid(id),
        opfmethod: method,
        opfname: name.into(),
        opfnamespace: Oid(11),
        opfowner: Oid(10),
    })
}

pub(crate) fn index_key_type(method: Oid, input: Builtin) -> Option<Builtin> {
    match (method, input) {
        (BTREE, Builtin::Name) => Some(Builtin::CString),
        _ => None,
    }
}

pub(crate) fn classes() -> impl Iterator<Item = OperatorClass> {
    CLASSES.iter().map(
        |&(id, method, name, family, input, default)| OperatorClass {
            oid: Oid(id),
            opcmethod: method,
            opcname: name.into(),
            opcnamespace: Oid(11),
            opcowner: Oid(10),
            opcfamily: Oid(family),
            opcintype: input.oid(),
            opcdefault: default.into(),
            opckeytype: index_key_type(method, input).map_or(Oid::INVALID, Builtin::oid),
        },
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum IndexMethod {
    Btree,
    Hash,
}

impl IndexMethod {
    pub(crate) fn from_oid(oid: Oid) -> Result<Self> {
        match oid {
            BTREE => Ok(Self::Btree),
            HASH => Ok(Self::Hash),
            _ => Err(Error::InvalidCatalog),
        }
    }

    pub fn strategies(self) -> usize {
        match self {
            Self::Btree => 5,
            Self::Hash => 1,
        }
    }

    /// Partition bounds use the B-tree comparator or the seeded hash
    /// support procedure. Both take two arguments.
    pub fn partition_support(self, input: Builtin) -> (u64, [Builtin; 2], Builtin) {
        match self {
            Self::Btree => (1, [input, input], Builtin::Int4),
            Self::Hash => (2, [input, Builtin::Int8], Builtin::Int8),
        }
    }

    pub(crate) fn accepts_support(self, input: Builtin, function: &Proc) -> bool {
        let (_, arguments, result) = self.partition_support(input);
        function.prolang == Proc::SQL && function.proargtypes == argument_vector(&arguments)
            && function.prorettype == result.oid() && function.proretset == 0
    }

    pub(crate) fn oid(self) -> Oid {
        match self {
            Self::Btree => BTREE,
            Self::Hash => HASH,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Btree => "btree",
            Self::Hash => "hash",
        }
    }
}

impl partition::Strategy {
    pub fn index_method(self) -> IndexMethod {
        match self {
            Self::Hash => IndexMethod::Hash,
            Self::Range | Self::List => IndexMethod::Btree,
        }
    }
}

impl OperatorClass {
    pub(crate) fn operator(&self, reader: Reader<'_>, strategy: i64) -> Result<AccessOperator> {
        let key = member_key(self.opcfamily, self.opcintype, strategy);
        reader
            .lookup::<AccessOperator>(Oid(2653), &key)?
            .ok_or(Error::InvalidCatalog)
    }

    pub(crate) fn support(&self, reader: Reader<'_>) -> Result<AccessProcedure> {
        self.support_member(reader)?.ok_or(Error::UnsupportedConstraint)
    }

    pub(crate) fn support_member(&self, reader: Reader<'_>) -> Result<Option<AccessProcedure>> {
        let method = IndexMethod::from_oid(self.opcmethod)?;
        let number = match method {
            IndexMethod::Btree => 1,
            IndexMethod::Hash => 2,
        };
        let key = member_key(self.opcfamily, self.opcintype, number);
        reader.lookup::<AccessProcedure>(Oid(2655), &key)
    }

    pub(crate) fn default_oid(method: Oid, ty: Builtin) -> Option<Oid> {
        let input = match ty {
            Builtin::Varchar => Builtin::Text,
            Builtin::Cidr => Builtin::Inet,
            ty if ty.category() == "A" => Builtin::AnyArray,
            ty => ty,
        };
        CLASSES
            .iter()
            .find(|(_, m, _, _, t, default)| *m == method && *t == input && *default)
            .map(|entry| Oid(entry.0))
    }

    pub(crate) fn accepts(&self, ty: Builtin) -> bool {
        match Builtin::from_oid(self.opcintype) {
            Some(Builtin::Inet) => matches!(ty, Builtin::Inet | Builtin::Cidr),
            Some(Builtin::Oid) => matches!(ty, Builtin::Int4 | Builtin::Oid),
            Some(Builtin::Text) => matches!(ty, Builtin::Text | Builtin::Varchar),
            Some(Builtin::AnyArray) => ty.category() == "A",
            input => input == Some(ty),
        }
    }
}
