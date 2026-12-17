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

//! Signatures and available implementations keyed by PostgreSQL 19 procedure OIDs.
//! SQL names and signatures are resolved against the current database.

use super::Oid;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub enum Coercion {
    Implicit,
    Assignment,
    Explicit,
}

/// Ordinary aggregate support resolved at plan construction. The query tree
/// stores only the aggregate procedure, so a saved view cannot pin old calls.
#[derive(Debug)]
pub struct AggregateDefinition {
    pub state_type: Oid,
    pub transition_function: Oid,
    pub final_function: Oid,
    /// Only int8 has a non-NULL initial value in the installed ordinary aggregates.
    pub initial_value: Option<i64>,
}

/// A selected pg_cast edge. Zero castfunc denotes a binary coercion.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Cast {
    pub oid: Oid,
    pub source: Oid,
    pub target: Oid,
    pub context: Coercion,
    pub function: Oid,
}

macro_rules! casts {
    ($($oid:literal: $from:ident => $to:ident, $context:ident, $proc:literal;)+) => {
        pub const CASTS: &[Cast] = &[$(Cast {
            oid: Oid($oid), source: Oid::$from, target: Oid::$to,
            context: Coercion::$context, function: Oid($proc),
        },)+];
    }
}

casts! {
    10000: INT8 => INT2, Assignment, 714;
    10001: INT8 => INT4, Assignment, 480;
    10002: INT8 => FLOAT4, Implicit, 652;
    10003: INT8 => FLOAT8, Implicit, 482;
    10004: INT8 => NUMERIC, Implicit, 1781;
    10005: INT2 => INT8, Implicit, 754;
    10006: INT2 => INT4, Implicit, 313;
    10007: INT2 => FLOAT4, Implicit, 236;
    10008: INT2 => FLOAT8, Implicit, 235;
    10009: INT2 => NUMERIC, Implicit, 1782;
    10010: INT4 => INT8, Implicit, 481;
    10011: INT4 => INT2, Assignment, 314;
    10012: INT4 => FLOAT4, Implicit, 318;
    10013: INT4 => FLOAT8, Implicit, 316;
    10014: INT4 => NUMERIC, Implicit, 1740;
    10015: FLOAT4 => INT8, Assignment, 653;
    10016: FLOAT4 => INT2, Assignment, 238;
    10017: FLOAT4 => INT4, Assignment, 319;
    10018: FLOAT4 => FLOAT8, Implicit, 311;
    10019: FLOAT4 => NUMERIC, Assignment, 1742;
    10020: FLOAT8 => INT8, Assignment, 483;
    10021: FLOAT8 => INT2, Assignment, 237;
    10022: FLOAT8 => INT4, Assignment, 317;
    10023: FLOAT8 => FLOAT4, Assignment, 312;
    10024: FLOAT8 => NUMERIC, Assignment, 1743;
    10025: NUMERIC => INT8, Assignment, 1779;
    10026: NUMERIC => INT2, Assignment, 1783;
    10027: NUMERIC => INT4, Assignment, 1744;
    10028: NUMERIC => FLOAT4, Implicit, 1745;
    10029: NUMERIC => FLOAT8, Implicit, 1746;
    10034: INT4 => BOOL, Explicit, 2557;
    10035: BOOL => INT4, Explicit, 2558;
    10037: INT8 => OID, Implicit, 1287;
    10038: INT2 => OID, Implicit, 313;
    10039: INT4 => OID, Implicit, 0;
    10040: OID => INT8, Assignment, 1288;
    10041: OID => INT4, Assignment, 0;
    10042: OID => REGPROC, Implicit, 0;
    10043: REGPROC => OID, Implicit, 0;
    10044: INT8 => REGPROC, Implicit, 1287;
    10045: INT2 => REGPROC, Implicit, 313;
    10046: INT4 => REGPROC, Implicit, 0;
    10047: REGPROC => INT8, Assignment, 1288;
    10048: REGPROC => INT4, Assignment, 0;
    10088: OID => REGTYPE, Implicit, 0;
    10089: REGTYPE => OID, Implicit, 0;
    10090: INT8 => REGTYPE, Implicit, 1287;
    10091: INT2 => REGTYPE, Implicit, 313;
    10092: INT4 => REGTYPE, Implicit, 0;
    10093: REGTYPE => INT8, Assignment, 1288;
    10094: REGTYPE => INT4, Assignment, 0;
    10137: TEXT => BPCHAR, Implicit, 0;
    10138: TEXT => VARCHAR, Implicit, 0;
    10139: BPCHAR => TEXT, Implicit, 401;
    10140: BPCHAR => VARCHAR, Implicit, 401;
    10141: VARCHAR => TEXT, Implicit, 0;
    10142: VARCHAR => BPCHAR, Implicit, 0;
    10143: CHAR => TEXT, Implicit, 946;
    10144: CHAR => BPCHAR, Assignment, 860;
    10145: CHAR => VARCHAR, Assignment, 946;
    10146: NAME => TEXT, Implicit, 406;
    10147: NAME => BPCHAR, Assignment, 408;
    10148: NAME => VARCHAR, Assignment, 1401;
    10149: TEXT => CHAR, Assignment, 944;
    10150: BPCHAR => CHAR, Assignment, 944;
    10151: VARCHAR => CHAR, Assignment, 944;
    10152: TEXT => NAME, Implicit, 407;
    10153: BPCHAR => NAME, Implicit, 409;
    10154: VARCHAR => NAME, Implicit, 1400;
    10155: INT2 => BYTEA, Explicit, 6367;
    10156: INT4 => BYTEA, Explicit, 6368;
    10157: INT8 => BYTEA, Explicit, 6369;
    10158: BYTEA => INT2, Explicit, 6370;
    10159: BYTEA => INT4, Explicit, 6371;
    10160: BYTEA => INT8, Explicit, 6372;
    10163: CHAR => INT4, Explicit, 77;
    10164: INT4 => CHAR, Explicit, 78;
    10211: BOOL => TEXT, Assignment, 2971;
    10216: BOOL => VARCHAR, Assignment, 2971;
    10221: BOOL => BPCHAR, Assignment, 2971;
    10224: BPCHAR => BPCHAR, Implicit, 668;
    10225: VARCHAR => VARCHAR, Implicit, 669;
    10233: NUMERIC => NUMERIC, Implicit, 1703;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Arithmetic {
    Add,
    Subtract,
    Multiply,
    Divide,
    Modulo,
}

impl Arithmetic {
    pub const fn symbol(self) -> &'static str {
        match self {
            Self::Add => "+",
            Self::Subtract => "-",
            Self::Multiply => "*",
            Self::Divide => "/",
            Self::Modulo => "%",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Implementation {
    Aggregate,
    RowNumber,
    NullIf(super::Comparison),
    Concat,
    ConcatValues,
    CurrentSchema,
    TypeOf,
    TypeOfValue(Oid),
    Charset,
    CollationName,
    Identity,
    Negate,
    Compare(super::Comparison),
    Arithmetic(Arithmetic),
    Round,
    Trunc,
    Ceil,
    Floor,
    Sign,
    Abs,
    Length,
    Octets,
    Substring,
    Lower,
    Upper,
    Convert,
}

/// PostgreSQL routine categories. Only expression-callable kinds have kernels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ProcedureKind {
    Function,
    Aggregate,
    Window,
    Procedure,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Routine {
    pub kind: ProcedureKind,
    /// pg_proc.provariadic, or zero for a fixed-arity signature.
    pub variadic: Oid,
    /// Set by operator lookup, absent for a direct call to the same procedure.
    pub operator: Option<Oid>,
    pub oid: Oid,
    pub name: &'static str,
    pub args: &'static [Oid],
    pub result: Oid,
    /// Declarations without a kernel still participate in overload resolution.
    pub implementation: Option<Implementation>,
}

impl Routine {
    pub fn accepts_arity(self, count: usize) -> bool {
        count == self.args.len() || (self.expands_variadic() && count > self.args.len())
    }

    /// An operator always takes the arguments declared by pg_operator, even
    /// if the underlying function accepts variadic calls by name.
    pub fn expands_variadic(self) -> bool {
        self.operator.is_none() && self.variadic != Oid::INVALID
    }

    /// Expand the trailing variadic type after checking the call's arity.
    pub fn argument_type(self, index: usize) -> Oid {
        if self.expands_variadic() && index + 1 >= self.args.len() {
            self.variadic
        } else {
            self.args[index]
        }
    }
}

impl Implementation {
    /// pg_proc.prokind for registered procedures.
    const fn declared_kind(self) -> ProcedureKind {
        match self {
            Self::Aggregate => ProcedureKind::Aggregate,
            Self::RowNumber => ProcedureKind::Window,
            _ => ProcedureKind::Function,
        }
    }
}

macro_rules! routines {
    (@variadic) => { Oid::INVALID };
    (@variadic $ty:ident) => { Oid::$ty };
    ($($id:literal: $name:ident($($arg:ident),*) -> $result:ident, $kind:ident $(, variadic $variadic:ident)?;)+) => {
        pub const FUNCTIONS: &[Routine] = &[$(Routine {
            kind: Implementation::$kind.declared_kind(),
            variadic: routines!(@variadic $($variadic)?),
            operator: None, oid: Oid($id), name: stringify!($name), args: &[$(Oid::$arg),*],
            result: Oid::$result, implementation: Some(Implementation::$kind),
        },)+];
    }
}

routines! {
    2803: count() -> INT8, Aggregate;
    2147: count(ANY) -> INT8, Aggregate;
    2109: sum(INT2) -> INT8, Aggregate;
    2108: sum(INT4) -> INT8, Aggregate;
    2107: sum(INT8) -> NUMERIC, Aggregate;
    2110: sum(FLOAT4) -> FLOAT4, Aggregate;
    2111: sum(FLOAT8) -> FLOAT8, Aggregate;
    2114: sum(NUMERIC) -> NUMERIC, Aggregate;
    3058: concat(ANY) -> TEXT, ConcatValues, variadic ANY;
    3100: row_number() -> INT8, RowNumber;
    1402: current_schema() -> NAME, CurrentSchema;
    1619: pg_typeof(ANY) -> REGTYPE, TypeOf;

    // Local compatibility functions. Reserve the last two procedure OIDs
    // below user allocations, outside the PostgreSQL 19 built-in signatures.
    16382: charset(ANY) -> TEXT, Charset;
    16383: collation(ANY) -> TEXT, CollationName;
    714: int2(INT8) -> INT2, Convert;
    480: int4(INT8) -> INT4, Convert;
    652: float4(INT8) -> FLOAT4, Convert;
    482: float8(INT8) -> FLOAT8, Convert;
    1781: numeric(INT8) -> NUMERIC, Convert;
    754: int8(INT2) -> INT8, Convert;
    313: int4(INT2) -> INT4, Convert;
    236: float4(INT2) -> FLOAT4, Convert;
    235: float8(INT2) -> FLOAT8, Convert;
    1782: numeric(INT2) -> NUMERIC, Convert;
    481: int8(INT4) -> INT8, Convert;
    314: int2(INT4) -> INT2, Convert;
    318: float4(INT4) -> FLOAT4, Convert;
    316: float8(INT4) -> FLOAT8, Convert;
    1740: numeric(INT4) -> NUMERIC, Convert;
    653: int8(FLOAT4) -> INT8, Convert;
    238: int2(FLOAT4) -> INT2, Convert;
    319: int4(FLOAT4) -> INT4, Convert;
    311: float8(FLOAT4) -> FLOAT8, Convert;
    1742: numeric(FLOAT4) -> NUMERIC, Convert;
    483: int8(FLOAT8) -> INT8, Convert;
    237: int2(FLOAT8) -> INT2, Convert;
    317: int4(FLOAT8) -> INT4, Convert;
    312: float4(FLOAT8) -> FLOAT4, Convert;
    1743: numeric(FLOAT8) -> NUMERIC, Convert;
    1779: int8(NUMERIC) -> INT8, Convert;
    1783: int2(NUMERIC) -> INT2, Convert;
    1744: int4(NUMERIC) -> INT4, Convert;
    1745: float4(NUMERIC) -> FLOAT4, Convert;
    1746: float8(NUMERIC) -> FLOAT8, Convert;
    2557: bool(INT4) -> BOOL, Convert;
    2558: int4(BOOL) -> INT4, Convert;
    1287: oid(INT8) -> OID, Convert;
    1288: int8(OID) -> INT8, Convert;
    401: text(BPCHAR) -> TEXT, Convert;
    946: text(CHAR) -> TEXT, Convert;
    860: bpchar(CHAR) -> BPCHAR, Convert;
    406: text(NAME) -> TEXT, Convert;
    408: bpchar(NAME) -> BPCHAR, Convert;
    1401: varchar(NAME) -> VARCHAR, Convert;
    944: char(TEXT) -> CHAR, Convert;
    407: name(TEXT) -> NAME, Convert;
    409: name(BPCHAR) -> NAME, Convert;
    1400: name(VARCHAR) -> NAME, Convert;
    6367: bytea(INT2) -> BYTEA, Convert;
    6368: bytea(INT4) -> BYTEA, Convert;
    6369: bytea(INT8) -> BYTEA, Convert;
    6370: int2(BYTEA) -> INT2, Convert;
    6371: int4(BYTEA) -> INT4, Convert;
    6372: int8(BYTEA) -> INT8, Convert;
    77: int4(CHAR) -> INT4, Convert;
    78: char(INT4) -> CHAR, Convert;
    2971: text(BOOL) -> TEXT, Convert;
    668: bpchar(BPCHAR, INT4, BOOL) -> BPCHAR, Convert;
    669: varchar(VARCHAR, INT4, BOOL) -> VARCHAR, Convert;
    1703: numeric(NUMERIC, INT4) -> NUMERIC, Convert;
    720: octet_length(BYTEA) -> INT4, Octets;
    870: lower(TEXT) -> TEXT, Lower;
    871: upper(TEXT) -> TEXT, Upper;
    877: substr(TEXT, INT4, INT4) -> TEXT, Substring;
    883: substr(TEXT, INT4) -> TEXT, Substring;
    936: substring(TEXT, INT4, INT4) -> TEXT, Substring;
    937: substring(TEXT, INT4) -> TEXT, Substring;
    1317: length(TEXT) -> INT4, Length;
    1318: length(BPCHAR) -> INT4, Length;
    1372: char_length(BPCHAR) -> INT4, Length;
    1374: octet_length(TEXT) -> INT4, Octets;
    1375: octet_length(BPCHAR) -> INT4, Octets;
    1381: char_length(TEXT) -> INT4, Length;
    1342: round(FLOAT8) -> FLOAT8, Round;
    1343: trunc(FLOAT8) -> FLOAT8, Trunc;
    1706: sign(NUMERIC) -> NUMERIC, Sign;
    1707: round(NUMERIC, INT4) -> NUMERIC, Round;
    1708: round(NUMERIC) -> NUMERIC, Round;
    1709: trunc(NUMERIC, INT4) -> NUMERIC, Trunc;
    1710: trunc(NUMERIC) -> NUMERIC, Trunc;
    1711: ceil(NUMERIC) -> NUMERIC, Ceil;
    1712: floor(NUMERIC) -> NUMERIC, Floor;
    2167: ceiling(NUMERIC) -> NUMERIC, Ceil;
    2308: ceil(FLOAT8) -> FLOAT8, Ceil;
    2309: floor(FLOAT8) -> FLOAT8, Floor;
    2310: sign(FLOAT8) -> FLOAT8, Sign;
    2320: ceiling(FLOAT8) -> FLOAT8, Ceil;
    1394: abs(FLOAT4) -> FLOAT4, Abs;
    1395: abs(FLOAT8) -> FLOAT8, Abs;
    1396: abs(INT8) -> INT8, Abs;
    1397: abs(INT4) -> INT4, Abs;
    1398: abs(INT2) -> INT2, Abs;
    1705: abs(NUMERIC) -> NUMERIC, Abs;
    2010: length(BYTEA) -> INT4, Length;
}

mod declarations;
use declarations::DECLARATIONS;

macro_rules! arithmetic {
    ($($oid:literal: $op:ident($l:ident, $r:ident) -> $ret:ident, $proc:literal, $name:ident;)+) => {
        const ARITHMETIC: &[(Oid, Arithmetic, Routine)] = &[$((
            Oid($oid), Arithmetic::$op, Routine {
                kind: ProcedureKind::Function,
                variadic: Oid::INVALID,
                operator: None, oid: Oid($proc), name: stringify!($name), args: &[Oid::$l, Oid::$r],
                result: Oid::$ret, implementation: Some(Implementation::Arithmetic(Arithmetic::$op)),
            },
        ),)+];
    }
}

arithmetic! {
    439: Modulo(INT8, INT8) -> INT8, 945, int8mod;
    514: Multiply(INT4, INT4) -> INT4, 141, int4mul;
    526: Multiply(INT2, INT2) -> INT2, 152, int2mul;
    527: Divide(INT2, INT2) -> INT2, 153, int2div;
    528: Divide(INT4, INT4) -> INT4, 154, int4div;
    529: Modulo(INT2, INT2) -> INT2, 155, int2mod;
    530: Modulo(INT4, INT4) -> INT4, 156, int4mod;
    544: Multiply(INT2, INT4) -> INT4, 170, int24mul;
    545: Multiply(INT4, INT2) -> INT4, 171, int42mul;
    546: Divide(INT2, INT4) -> INT4, 172, int24div;
    547: Divide(INT4, INT2) -> INT4, 173, int42div;
    550: Add(INT2, INT2) -> INT2, 176, int2pl;
    551: Add(INT4, INT4) -> INT4, 177, int4pl;
    552: Add(INT2, INT4) -> INT4, 178, int24pl;
    553: Add(INT4, INT2) -> INT4, 179, int42pl;
    554: Subtract(INT2, INT2) -> INT2, 180, int2mi;
    555: Subtract(INT4, INT4) -> INT4, 181, int4mi;
    556: Subtract(INT2, INT4) -> INT4, 182, int24mi;
    557: Subtract(INT4, INT2) -> INT4, 183, int42mi;
    684: Add(INT8, INT8) -> INT8, 463, int8pl;
    685: Subtract(INT8, INT8) -> INT8, 464, int8mi;
    686: Multiply(INT8, INT8) -> INT8, 465, int8mul;
    687: Divide(INT8, INT8) -> INT8, 466, int8div;
    688: Add(INT8, INT4) -> INT8, 1274, int84pl;
    689: Subtract(INT8, INT4) -> INT8, 1275, int84mi;
    690: Multiply(INT8, INT4) -> INT8, 1276, int84mul;
    691: Divide(INT8, INT4) -> INT8, 1277, int84div;
    692: Add(INT4, INT8) -> INT8, 1278, int48pl;
    693: Subtract(INT4, INT8) -> INT8, 1279, int48mi;
    694: Multiply(INT4, INT8) -> INT8, 1280, int48mul;
    695: Divide(INT4, INT8) -> INT8, 1281, int48div;
    818: Add(INT8, INT2) -> INT8, 837, int82pl;
    819: Subtract(INT8, INT2) -> INT8, 838, int82mi;
    820: Multiply(INT8, INT2) -> INT8, 839, int82mul;
    821: Divide(INT8, INT2) -> INT8, 840, int82div;
    822: Add(INT2, INT8) -> INT8, 841, int28pl;
    823: Subtract(INT2, INT8) -> INT8, 942, int28mi;
    824: Multiply(INT2, INT8) -> INT8, 943, int28mul;
    825: Divide(INT2, INT8) -> INT8, 948, int28div;
    586: Add(FLOAT4, FLOAT4) -> FLOAT4, 204, float4pl;
    587: Subtract(FLOAT4, FLOAT4) -> FLOAT4, 205, float4mi;
    588: Divide(FLOAT4, FLOAT4) -> FLOAT4, 203, float4div;
    589: Multiply(FLOAT4, FLOAT4) -> FLOAT4, 202, float4mul;
    591: Add(FLOAT8, FLOAT8) -> FLOAT8, 218, float8pl;
    592: Subtract(FLOAT8, FLOAT8) -> FLOAT8, 219, float8mi;
    593: Divide(FLOAT8, FLOAT8) -> FLOAT8, 217, float8div;
    594: Multiply(FLOAT8, FLOAT8) -> FLOAT8, 216, float8mul;
    1116: Add(FLOAT4, FLOAT8) -> FLOAT8, 281, float48pl;
    1117: Subtract(FLOAT4, FLOAT8) -> FLOAT8, 282, float48mi;
    1118: Divide(FLOAT4, FLOAT8) -> FLOAT8, 280, float48div;
    1119: Multiply(FLOAT4, FLOAT8) -> FLOAT8, 279, float48mul;
    1126: Add(FLOAT8, FLOAT4) -> FLOAT8, 285, float84pl;
    1127: Subtract(FLOAT8, FLOAT4) -> FLOAT8, 286, float84mi;
    1128: Divide(FLOAT8, FLOAT4) -> FLOAT8, 284, float84div;
    1129: Multiply(FLOAT8, FLOAT4) -> FLOAT8, 283, float84mul;
    1758: Add(NUMERIC, NUMERIC) -> NUMERIC, 1724, numeric_add;
    1759: Subtract(NUMERIC, NUMERIC) -> NUMERIC, 1725, numeric_sub;
    1760: Multiply(NUMERIC, NUMERIC) -> NUMERIC, 1726, numeric_mul;
    1761: Divide(NUMERIC, NUMERIC) -> NUMERIC, 1727, numeric_div;
    1762: Modulo(NUMERIC, NUMERIC) -> NUMERIC, 1729, numeric_mod;
}

macro_rules! unary {
    ($($ty:ident: $neg:literal, $neg_fn:literal, $neg_name:ident, $pos:literal, $pos_fn:literal, $pos_name:ident;)+) => {
        const UNARY: &[(Oid, &str, Routine)] = &[$(
            (Oid($neg), "-", Routine { kind: ProcedureKind::Function, variadic: Oid::INVALID, operator: None, oid: Oid($neg_fn), name: stringify!($neg_name),
                args: &[Oid::$ty], result: Oid::$ty, implementation: Some(Implementation::Negate)}),
            (Oid($pos), "+", Routine { kind: ProcedureKind::Function, variadic: Oid::INVALID, operator: None, oid: Oid($pos_fn), name: stringify!($pos_name),
                args: &[Oid::$ty], result: Oid::$ty, implementation: Some(Implementation::Identity)}),
        )+];
    }
}

unary! {
    INT2: 559, 213, int2um, 1917, 1911, int2up;
    INT4: 558, 212, int4um, 1918, 1912, int4up;
    INT8: 484, 462, int8um, 1916, 1910, int8up;
    FLOAT4: 584, 206, float4um, 1919, 1913, float4up;
    FLOAT8: 585, 220, float8um, 1920, 1914, float8up;
    NUMERIC: 1751, 1771, numeric_uminus, 1921, 1915, numeric_uplus;
}

const CONCAT: Routine = Routine {
    kind: ProcedureKind::Function,
    variadic: Oid::INVALID,
    operator: None,
    oid: Oid(1258),
    name: "textcat",
    args: &[Oid::TEXT, Oid::TEXT],
    result: Oid::TEXT,
    implementation: Some(Implementation::Concat),
};

pub fn aggregate_support(oid: Oid) -> Option<&'static super::ProcedureSignature> {
    super::AGGREGATE_SUPPORT_PROCEDURES.iter().find(|procedure| procedure.oid == oid)
}

/// regproc output is qualified for overloaded PostgreSQL names. A numeric
/// OID remains printable even when there is no corresponding pg_proc row.
pub fn procedure_label(oid: Oid) -> std::borrow::Cow<'static, str> {
    use std::borrow::Cow::{Borrowed, Owned};
    if oid == Oid::INVALID {
        return Borrowed("-");
    }
    let name = routine(oid).map(|p| p.name).or_else(|| aggregate_support(oid).map(|p| p.name)).or_else(|| {
        super::SESSION_PROCEDURES
            .iter()
            .find(|p| p.oid == oid)
            .map(|p| p.name)
    });
    let Some(name) = name else {
        return Owned(oid.to_string());
    };
    match name {
        "current_schema" => Borrowed("\"current_schema\""),
        "char" | "varchar" | "numeric" | "substring" => Owned(format!("pg_catalog.\"{name}\"")),
        // PostgreSQL also declares overloads on types outside the local seed.
        "bool" | "lower" | "upper" => Owned(format!("pg_catalog.{name}")),
        _ if FUNCTIONS.iter()
            .chain(DECLARATIONS.iter().map(|(_, _, procedure)| procedure))
            .filter(|p| p.name == name).nth(1).is_some()
            || super::SESSION_PROCEDURES
                .iter()
                .filter(|p| p.name == name)
                .nth(1)
                .is_some() =>
        {
            Owned(format!("pg_catalog.{name}"))
        }
        _ => Borrowed(name),
    }
}

fn comparison_routine(op: &'static super::Operator) -> Routine {
    Routine {
        kind: ProcedureKind::Function,
        variadic: Oid::INVALID,
        operator: None,
        oid: op.proc_oid,
        name: op.function,
        args: &op.operands,
        result: Oid::BOOL,
        implementation: Some(Implementation::Compare(op.operation)),
    }
}

/// The catalog seed includes every declaration, independently of execution support.
pub fn operator_signatures() -> impl Iterator<Item = (Oid, &'static str, Routine)> {
    let comparisons = super::OPERATORS.iter().map(|op| {
        (op.oid, op.operation.symbol(), comparison_routine(op))
    });
    let arithmetic = ARITHMETIC.iter().map(|(oid, op, procedure)| (*oid, op.symbol(), *procedure));
    comparisons
        .chain(arithmetic)
        .chain([(Oid(654), "||", CONCAT)])
        .chain(UNARY.iter().copied())
        .chain(DECLARATIONS.iter().copied())
}

pub fn routine(oid: Oid) -> Option<Routine> {
    if let Some(op) = super::OPERATORS.iter().find(|op| op.proc_oid == oid) {
        return Some(comparison_routine(op));
    }
    if oid == CONCAT.oid {
        return Some(CONCAT);
    }
    FUNCTIONS
        .iter()
        .chain(UNARY.iter().map(|(_, _, p)| p))
        .chain(ARITHMETIC.iter().map(|(_, _, p)| p))
        .chain(DECLARATIONS.iter().map(|(_, _, p)| p))
        .find(|p| p.oid == oid)
        .copied()
}

#[derive(Clone, Copy)]
pub enum CallName<'a> {
    Function(&'a str),
    Operator(&'a str),
}
