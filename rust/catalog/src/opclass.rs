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

pub const RECORD_IMAGE_OPS: Oid = Oid(10036);
pub const TEXT_PATTERN_OPS: Oid = Oid(4217);
pub(crate) const BTREE: Oid = Oid(403);
pub(crate) const HASH: Oid = Oid(405);
pub(crate) const GIN: Oid = Oid(2742);
pub(crate) const SPGIST_TEXT_OPS: Oid = Oid(10088);
pub(crate) const ARRAY_OPS: Oid = Oid(10066);
pub(crate) const JSONB_OPS: Oid = Oid(10092);
pub(crate) const JSONB_PATH_OPS: Oid = Oid(10093);
pub(crate) const TRIGRAM_NAME: &str = "gin_trgm_ops";
pub(crate) const GIST: Oid = Oid(783);
pub(crate) const SPGIST: Oid = Oid(4000);
const BRIN: Oid = Oid(3580);

/// Access methods that can own a stored index. All use native tablet
/// storage. The catalog method determines legal keys and operator classes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexAccess {
    Btree,
    Gist,
    GistExclusion(sql_types::postgres::ExclusionOps),
    Spgist,
    Brin,
    HashScalar(Oid),
    HashRecord,
    GinRecordArray,
    GinIntArray,
    SpgistText,
    BrinText,
    GinPath,
    GinJsonb,
    GinTrigram(Oid),
}

impl IndexAccess {
    pub fn scalar_hash(ty: Oid) -> Option<Self> {
        if ty.is_range() {return Some(Self::HashScalar(Oid::ANY_RANGE))}
        if ty.is_multirange() {return Some(Self::HashScalar(Oid::ANY_MULTIRANGE))}
        matches!(ty, Oid::ANY_RANGE | Oid::ANY_MULTIRANGE | Oid::INT4 | Oid::OID8 | Oid::XID8 | Oid::MACADDR | Oid::MACADDR8 | Oid::UUID | Oid::ANYENUM).then_some(Self::HashScalar(ty))
    }

    pub fn projected_encoding(self) -> Option<row_store::IndexEncoding> {
        match self {
            Self::GistExclusion(ops) => Some(row_store::IndexEncoding::ExclusionOps(ops)),
            Self::GinIntArray => Some(row_store::IndexEncoding::IntArray),
            Self::SpgistText => Some(row_store::IndexEncoding::TextPrefix),
            Self::BrinText => Some(row_store::IndexEncoding::TextRange),
            Self::HashScalar(_) => Some(row_store::IndexEncoding::ScalarHash),
            Self::HashRecord => Some(row_store::IndexEncoding::RecordHash),
            Self::GinRecordArray => Some(row_store::IndexEncoding::RecordArray),
            Self::GinJsonb => Some(row_store::IndexEncoding::JsonbOps),
            Self::GinPath => Some(row_store::IndexEncoding::JsonbPath),
            Self::GinTrigram(_) => Some(row_store::IndexEncoding::Trigram),
            _ => None,
        }
    }

    pub(crate) fn oid(self) -> Oid {
        match self {
            Self::Btree => BTREE,
            Self::Gist | Self::GistExclusion(_) => GIST,
            Self::Spgist | Self::SpgistText => SPGIST,
            Self::Brin | Self::BrinText => BRIN,
            Self::HashRecord | Self::HashScalar(_) => HASH,
            Self::GinIntArray | Self::GinRecordArray | Self::GinPath | Self::GinJsonb | Self::GinTrigram(_) => GIN,
        }
    }

    pub(crate) fn from_oid(oid: Oid) -> Result<Self> {
        match oid {
            BTREE => Ok(Self::Btree),
            GIST => Ok(Self::Gist),
            SPGIST => Ok(Self::Spgist),
            BRIN => Ok(Self::BrinText),
            HASH => Ok(Self::HashRecord),
            GIN => Ok(Self::GinPath),
            _ => Err(Error::InvalidCatalog),
        }
    }
}

const FAMILIES: &[(u32, Oid, &str)] = &[
    (2745, GIN, "array_ops"),
    (4036, GIN, "jsonb_ops"),
    (4037, GIN, "jsonb_path_ops"),
    (2593, GIST, "box_ops"),
    (4054, BRIN, "integer_minmax_ops"),
    (2595, GIST, "circle_ops"),
    (5000, SPGIST, "box_ops"),
    (4017, SPGIST, "text_ops"),
    (4056, BRIN, "text_minmax_ops"),
    (397, BTREE, "array_ops"),
    (423, BTREE, "bit_ops"),
    (1982, BTREE, "interval_ops"),
    (1996, BTREE, "time_ops"),
    (2000, BTREE, "timetz_ops"),
    (2002, BTREE, "varbit_ops"),
    (2789, BTREE, "tid_ops"),
    (3253, BTREE, "pg_lsn_ops"),
    (3522, BTREE, "enum_ops"),
    (3523, HASH, "enum_ops"),
    (4033, BTREE, "jsonb_ops"),
    (3901, BTREE, "range_ops"),
    (3903, HASH, "range_ops"),
    (3919, GIST, "range_ops"),
    (3474, SPGIST, "range_ops"),
    (4199, BTREE, "multirange_ops"),
    (4225, HASH, "multirange_ops"),
    (6158, GIST, "multirange_ops"),
    (2099, BTREE, "money_ops"),
    (424, BTREE, "bool_ops"),
    (426, BTREE, "bpchar_ops"),
    (427, HASH, "bpchar_ops"),
    (428, BTREE, "bytea_ops"),
    (429, BTREE, "char_ops"),
    (434, BTREE, "datetime_ops"),
    (1970, BTREE, "float_ops"),
    (435, HASH, "date_ops"),
    (627, HASH, "array_ops"),
    (5032, HASH, "xid8_ops"),
    (5067, BTREE, "xid8_ops"),
    (6459, HASH, "oid8_ops"),
    (6460, BTREE, "oid8_ops"),
    (2968, BTREE, "uuid_ops"),
    (2969, HASH, "uuid_ops"),
    (1984, BTREE, "macaddr_ops"),
    (1985, HASH, "macaddr_ops"),
    (3371, BTREE, "macaddr8_ops"),
    (3372, HASH, "macaddr8_ops"),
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

const CLASSES: &[(u32, Oid, &str, u32, Oid, bool)] = &[
    (ARRAY_OPS.0, GIN, "array_ops", 2745, Oid::ANYARRAY, true),
    (JSONB_OPS.0, GIN, "jsonb_ops", 4036, Oid::JSONB, true),
    (JSONB_PATH_OPS.0, GIN, "jsonb_path_ops", 4037, Oid::JSONB, false),
    (10065, GIST, "circle_ops", 2595, Oid::CIRCLE, true),
    (10062, GIST, "box_ops", 2593, Oid::BOX, true),
    (10100, BRIN, "int8_minmax_ops", 4054, Oid::INT8, true),
    (10103, BRIN, "int2_minmax_ops", 4054, Oid::INT2, true),
    (10106, BRIN, "int4_minmax_ops", 4054, Oid::INT4, true),
    (10085, SPGIST, "box_ops", 5000, Oid::BOX, true),
    (SPGIST_TEXT_OPS.0, SPGIST, "text_ops", 4017, Oid::TEXT, true),
    (10109, BRIN, "text_minmax_ops", 4056, Oid::TEXT, true),
    (10047, BTREE, "money_ops", 2099, Oid::MONEY, true),
    (1978, BTREE, "int4_ops", 1976, Oid::INT4, true),
    (1979, BTREE, "int2_ops", 1976, Oid::INT2, true),
    (1981, BTREE, "oid_ops", 1989, Oid::OID, true),
    (3122, BTREE, "date_ops", 434, Oid::DATE, true),
    (3124, BTREE, "int8_ops", 1976, Oid::INT8, true),
    (3125, BTREE, "numeric_ops", 1988, Oid::NUMERIC, true),
    (10067, BTREE, "uuid_ops", 2968, Oid::UUID, true),
    (10068, HASH, "uuid_ops", 2969, Oid::UUID, true),
    (10052, HASH, "xid8_ops", 5032, Oid::XID8, true),
    (10053, BTREE, "xid8_ops", 5067, Oid::XID8, true),
    (10054, HASH, "oid8_ops", 6459, Oid::OID8, true),
    (10055, BTREE, "oid8_ops", 6460, Oid::OID8, true),
    (10024, BTREE, "macaddr_ops", 1984, Oid::MACADDR, true),
    (10025, HASH, "macaddr_ops", 1985, Oid::MACADDR, true),
    (10026, BTREE, "macaddr8_ops", 3371, Oid::MACADDR8, true),
    (10027, HASH, "macaddr8_ops", 3372, Oid::MACADDR8, true),
    (10015, BTREE, "inet_ops", 1974, Oid::INET, true),
    (10009, BTREE, "cidr_ops", 1974, Oid::INET, false),
    (3126, BTREE, "text_ops", 1994, Oid::TEXT, true),
    (3127, BTREE, "timestamptz_ops", 434, Oid::TIMESTAMPTZ, true),
    (3128, BTREE, "timestamp_ops", 434, Oid::TIMESTAMP, true),
    (4217, BTREE, "text_pattern_ops", 2095, Oid::TEXT, false),
    (
        4218,
        BTREE,
        "varchar_pattern_ops",
        2095,
        Oid::TEXT,
        false,
    ),
    (
        4219,
        BTREE,
        "bpchar_pattern_ops",
        2097,
        Oid::BPCHAR,
        false,
    ),
    (10000, BTREE, "array_ops", 397, Oid::ANYARRAY, true),
    (10002, BTREE, "bit_ops", 423, Oid::BIT, true),
    (10022, BTREE, "interval_ops", 1982, Oid::INTERVAL, true),
    (10038, BTREE, "time_ops", 1996, Oid::TIME, true),
    (10041, BTREE, "timetz_ops", 2000, Oid::TIME_WITH_TIME_ZONE, true),
    (10043, BTREE, "varbit_ops", 2002, Oid::VARBIT, true),
    (10050, BTREE, "tid_ops", 2789, Oid::TID, true),
    (10069, BTREE, "pg_lsn_ops", 3253, Oid::PG_LSN, true),
    (10090, BTREE, "jsonb_ops", 4033, Oid::JSONB, true),
    (10071, BTREE, "enum_ops", 3522, Oid::ANYENUM, true),
    (10072, HASH, "enum_ops", 3523, Oid::ANYENUM, true),
    (10078, BTREE, "range_ops", 3901, Oid::ANY_RANGE, true),
    (10079, HASH, "range_ops", 3903, Oid::ANY_RANGE, true),
    (10080, GIST, "range_ops", 3919, Oid::ANY_RANGE, true),
    (10081, SPGIST, "range_ops", 3474, Oid::ANY_RANGE, true),
    (10082, BTREE, "multirange_ops", 4199, Oid::ANY_MULTIRANGE, true),
    (10083, HASH, "multirange_ops", 4225, Oid::ANY_MULTIRANGE, true),
    (10084, GIST, "multirange_ops", 6158, Oid::ANY_MULTIRANGE, true),
    (10001, HASH, "array_ops", 627, Oid::ANYARRAY, true),
    (10003, BTREE, "bool_ops", 424, Oid::BOOL, true),
    (10004, BTREE, "bpchar_ops", 426, Oid::BPCHAR, true),
    (10005, HASH, "bpchar_ops", 427, Oid::BPCHAR, true),
    (10006, BTREE, "bytea_ops", 428, Oid::BYTEA, true),
    (10007, BTREE, "char_ops", 429, Oid::CHAR, true),
    (10012, BTREE, "float4_ops", 1970, Oid::FLOAT4, true),
    (3123, BTREE, "float8_ops", 1970, Oid::FLOAT8, true),
    (10011, HASH, "date_ops", 435, Oid::DATE, true),
    (10019, HASH, "int2_ops", 1977, Oid::INT2, true),
    (10020, HASH, "int4_ops", 1977, Oid::INT4, true),
    (10021, HASH, "int8_ops", 1977, Oid::INT8, true),
    (10028, BTREE, "name_ops", 1994, Oid::NAME, true),
    (10029, HASH, "name_ops", 1995, Oid::NAME, true),
    (10031, HASH, "oid_ops", 1990, Oid::OID, true),
    (10034, BTREE, "record_ops", 2994, Oid::RECORD, true),
    (10035, HASH, "record_ops", 6194, Oid::RECORD, true),
    (
        10036,
        BTREE,
        "record_image_ops",
        3194,
        Oid::RECORD,
        false,
    ),
    (10037, HASH, "text_ops", 1995, Oid::TEXT, true),
    (10044, BTREE, "varchar_ops", 1994, Oid::TEXT, false),
    (10045, HASH, "varchar_ops", 1995, Oid::TEXT, false),
    (10046, HASH, "timestamp_ops", 2040, Oid::TIMESTAMP, true),
    (10048, HASH, "bool_ops", 2222, Oid::BOOL, true),
    (10058, HASH, "text_pattern_ops", 2229, Oid::TEXT, false),
    (
        10059,
        HASH,
        "varchar_pattern_ops",
        2229,
        Oid::TEXT,
        false,
    ),
    (
        10060,
        HASH,
        "bpchar_pattern_ops",
        2231,
        Oid::BPCHAR,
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

pub(crate) fn index_key_type(method: Oid, input: Oid) -> Option<Oid> {
    match (method, input) {
        (GIST, Oid::ANY_MULTIRANGE) => Some(Oid::ANY_RANGE),
        (GIN, Oid::ANYARRAY) => Some(Oid::ANYELEMENT),
        (BRIN, Oid::TEXT) => Some(Oid::TEXT),
        (GIN, Oid::INT4_ARRAY | Oid::JSONB | Oid::TEXT | Oid::VARCHAR) => Some(Oid::INT4),
        (BTREE, Oid::NAME) => Some(Oid::CSTRING),
        _ => None,
    }
}

pub(crate) fn btree_family(input: Oid) -> Option<Oid> {
    CLASSES.iter().find_map(|&(_, method, _, family, ty, default)| {
        (method == BTREE && default && ty == input).then_some(Oid(family))
    })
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
            opcintype: input,
            opcdefault: default.into(),
            opckeytype: if Oid(id) == JSONB_OPS { Oid::TEXT } else { index_key_type(method, input).unwrap_or(Oid::INVALID) },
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
    pub fn partition_support(self, input: Oid) -> (u64, [Oid; 2], Oid) {
        match self {
            Self::Btree => (1, [input, input], Oid::INT4),
            Self::Hash => (2, [input, Oid::INT8], Oid::INT8),
        }
    }

    pub(crate) fn native_integer_order(oid: Oid) -> bool {
        use sql_types::postgres::builtins::procedure;
        matches!(oid, procedure::BTINT4CMP | procedure::BTINT8CMP)
    }

    pub(crate) fn native_array_order(input: Oid, function: &Proc) -> bool {
        input == Oid::INT4_ARRAY && function.prolang == Oid(12) && function.prosrc == "btarraycmp"
    }

    pub(crate) fn accepts_hash(self, input: Oid, function: &Proc) -> bool {
        self == Self::Hash && function.proargtypes == argument_vector(&[input])
            && function.prorettype == Oid::INT4 && function.proretset == 0
            && function.prokind == sql_types::postgres::routines::ProcedureKind::Function
    }

    pub(crate) fn accepts_support(self, input: Oid, function: &Proc) -> bool {
        let (_, arguments, result) = self.partition_support(input);
        (matches!(function.prolang, Proc::SQL | Proc::PLPGSQL)
            || Self::native_integer_order(function.oid) || Self::native_array_order(input, function))
            && function.proargtypes == argument_vector(&arguments)
            && function.prorettype == result && function.proretset == 0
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
    pub(crate) fn is_trigram(&self) -> bool {
        self.opcmethod == GIN && self.opcname == TRIGRAM_NAME && self.opcintype == Oid::TEXT
            && self.opckeytype == Oid::INT4 && self.opcdefault == 0
    }

    pub(crate) fn operator(&self, reader: Reader<'_>, strategy: i64) -> Result<AccessOperator> {
        let key = member_key(self.opcfamily, self.opcintype, strategy);
        reader
            .lookup::<AccessOperator>(Oid(2653), &key)?
            .ok_or(Error::InvalidCatalog)
    }

    pub(crate) fn support(&self, reader: Reader<'_>) -> Result<AccessProcedure> {
        self.support_member(reader)?.ok_or(Error::UnsupportedConstraint)
    }

    pub(crate) fn hash_member(&self, reader: Reader<'_>) -> Result<Option<AccessProcedure>> {
        if self.opcmethod != HASH { return Ok(None); }
        let key = member_key(self.opcfamily, self.opcintype, 1);
        reader.lookup::<AccessProcedure>(Oid(2655), &key)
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

    pub(crate) fn default_oid(method: Oid, ty: Oid) -> Option<Oid> {
        let input = match ty {
            Oid::VARCHAR => Oid::TEXT,
            Oid::CIDR => Oid::INET,
            ty if ty.is_range() => Oid::ANY_RANGE,
            ty if ty.is_multirange() => Oid::ANY_MULTIRANGE,
            ty if ty.category() == "A" => Oid::ANYARRAY,
            ty => ty,
        };
        CLASSES
            .iter()
            .find(|(_, m, _, _, t, default)| *m == method && *t == input && *default)
            .map(|entry| Oid(entry.0))
    }

    pub(crate) fn accepts(&self, ty: Oid) -> bool {
        match Oid::as_builtin(self.opcintype) {
            Some(Oid::INET) => matches!(ty, Oid::INET | Oid::CIDR),
            Some(Oid::OID) => matches!(ty, Oid::INT4 | Oid::OID),
            Some(Oid::TEXT) => matches!(ty, Oid::TEXT | Oid::VARCHAR),
            Some(Oid::ANY_RANGE) => ty.is_range(),
            Some(Oid::ANY_MULTIRANGE) => ty.is_multirange(),
            Some(Oid::ANYARRAY) => ty.category() == "A",
            input => input == Some(ty),
        }
    }
}
