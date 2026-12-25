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

//! PostgreSQL 19 pg_aggregate declarations for the registered aggregates.

use super::*;
use ::sql_types::postgres::builtins::procedure::*;

pub(crate) fn ordinary(function: Oid, transition: Oid, combine: Oid, state: Oid) -> Aggregate {
    Aggregate {
        aggfnoid: function,
        aggkind: AggregateKind::Normal,
        aggnumdirectargs: 0,
        aggtransfn: transition,
        aggfinalfn: Oid::INVALID,
        aggcombinefn: combine,
        aggserialfn: Oid::INVALID,
        aggdeserialfn: Oid::INVALID,
        aggmtransfn: Oid::INVALID,
        aggminvtransfn: Oid::INVALID,
        aggmfinalfn: Oid::INVALID,
        aggfinalextra: 0,
        aggmfinalextra: 0,
        aggfinalmodify: AggregateFinalModify::ReadOnly,
        aggmfinalmodify: AggregateFinalModify::ReadOnly,
        aggsortop: Oid::INVALID,
        aggtranstype: state,
        aggtransspace: 0,
        aggmtranstype: Oid::INVALID,
        aggmtransspace: 0,
        agginitval: None,
        aggminitval: None,
    }
}

fn boolean(function: Oid, transition: Oid, finalize: Oid, sort: Oid) -> Aggregate {
    Aggregate {
        aggmtransfn: BOOL_ACCUM,
        aggminvtransfn: BOOL_ACCUM_INV,
        aggmfinalfn: finalize,
        aggmtranstype: Oid::INTERNAL,
        aggmtransspace: 16,
        aggsortop: sort,
        ..ordinary(function, transition, transition, Oid::BOOL)
    }
}

fn count(function: Oid, transition: Oid, inverse: Oid) -> Aggregate {
    Aggregate {
        aggmtransfn: transition,
        aggminvtransfn: inverse,
        aggmtranstype: Oid::INT8,
        agginitval: Some("0".into()),
        aggminitval: Some("0".into()),
        ..ordinary(function, transition, INT8PL, Oid::INT8)
    }
}

fn interval_aggregate(function: Oid, finalize: Oid) -> Aggregate {
    Aggregate {
        aggfinalfn: finalize,
        aggserialfn: INTERVAL_AVG_SERIALIZE,
        aggdeserialfn: INTERVAL_AVG_DESERIALIZE,
        aggmtransfn: INTERVAL_AVG_ACCUM,
        aggminvtransfn: INTERVAL_AVG_ACCUM_INV,
        aggmfinalfn: finalize,
        aggtransspace: 40,
        aggmtranstype: Oid::INTERNAL,
        aggmtransspace: 40,
        ..ordinary(function, INTERVAL_AVG_ACCUM, INTERVAL_AVG_COMBINE, Oid::INTERNAL)
    }
}

fn integer_sum(function: Oid, transition: Oid, moving: Oid, inverse: Oid) -> Aggregate {
    Aggregate {
        aggmtransfn: moving,
        aggminvtransfn: inverse,
        aggmfinalfn: INT2INT4_SUM,
        aggmtranstype: Oid::INT8_ARRAY,
        aggminitval: Some("{0,0}".into()),
        ..ordinary(function, transition, INT8PL, Oid::INT8)
    }
}

fn extremum(function: Oid, transition: Oid, state: Oid, sort: Oid) -> Aggregate {
    Aggregate {
        aggsortop: sort,
        ..ordinary(function, transition, transition, state)
    }
}

fn integer_average(function: Oid, transition: Oid, inverse: Oid) -> Aggregate {
    Aggregate {
        aggfinalfn: INT8_AVG,
        aggmtransfn: transition,
        aggminvtransfn: inverse,
        aggmfinalfn: INT8_AVG,
        aggmtranstype: Oid::INT8_ARRAY,
        agginitval: Some("{0,0}".into()),
        aggminitval: Some("{0,0}".into()),
        ..ordinary(function, transition, INT4_AVG_COMBINE, Oid::INT8_ARRAY)
    }
}

fn regression(function: Oid, finalize: Oid) -> Aggregate {
    Aggregate {
        aggfinalfn: finalize,
        agginitval: Some("{0,0,0,0,0,0,0,0}".into()),
        ..ordinary(function, FLOAT8_REGR_ACCUM, FLOAT8_REGR_COMBINE, Oid::FLOAT8_ARRAY)
    }
}

fn float_statistic(function: Oid, transition: Oid, finalize: Oid) -> Aggregate {
    Aggregate {
        aggfinalfn: finalize,
        agginitval: Some("{0,0,0}".into()),
        ..ordinary(function, transition, FLOAT8_COMBINE, Oid::FLOAT8_ARRAY)
    }
}

fn bigint_aggregate(function: Oid, finalize: Oid) -> Aggregate {
    Aggregate {
        aggfinalfn: finalize,
        aggserialfn: INT8_AVG_SERIALIZE,
        aggdeserialfn: INT8_AVG_DESERIALIZE,
        aggmtransfn: INT8_AVG_ACCUM,
        aggminvtransfn: INT8_AVG_ACCUM_INV,
        aggmfinalfn: finalize,
        aggtransspace: 48,
        aggmtranstype: Oid::INTERNAL,
        aggmtransspace: 48,
        ..ordinary(function, INT8_AVG_ACCUM, INT8_AVG_COMBINE, Oid::INTERNAL)
    }
}

fn numeric_aggregate(function: Oid, finalize: Oid) -> Aggregate {
    Aggregate {
        aggfinalfn: finalize,
        aggserialfn: NUMERIC_AVG_SERIALIZE,
        aggdeserialfn: NUMERIC_AVG_DESERIALIZE,
        aggmtransfn: NUMERIC_AVG_ACCUM,
        aggminvtransfn: NUMERIC_ACCUM_INV,
        aggmfinalfn: finalize,
        aggtransspace: 128,
        aggmtranstype: Oid::INTERNAL,
        aggmtransspace: 128,
        ..ordinary(function, NUMERIC_AVG_ACCUM, NUMERIC_AVG_COMBINE, Oid::INTERNAL)
    }
}

fn numeric_statistic(function: Oid, finalize: Oid) -> Aggregate {
    Aggregate {
        aggtransfn: NUMERIC_ACCUM,
        aggmtransfn: NUMERIC_ACCUM,
        aggcombinefn: NUMERIC_COMBINE,
        aggserialfn: NUMERIC_SERIALIZE,
        aggdeserialfn: NUMERIC_DESERIALIZE,
        ..numeric_aggregate(function, finalize)
    }
}

fn integer_statistic(function: Oid, step: Oid, inverse: Oid, finalize: Oid) -> Aggregate {
    let mut row = numeric_statistic(function, finalize);
    row.aggtransfn = step;
    row.aggmtransfn = step;
    row.aggminvtransfn = inverse;
    if step != INT8_ACCUM {
        row.aggtransspace = 48;
        row.aggmtransspace = 48;
        row.aggcombinefn = NUMERIC_POLY_COMBINE;
        row.aggserialfn = NUMERIC_POLY_SERIALIZE;
        row.aggdeserialfn = NUMERIC_POLY_DESERIALIZE;
    }
    row
}

fn ordered(function: Oid) -> Aggregate {
    let final_fn = ordered_final(function).expect("ordered aggregate support");
    let kind = ordered_set(function).expect("ordered aggregate signature");
    let (category, transition, modify) = if kind.hypothetical() {
        (AggregateKind::Hypothetical, ORDERED_SET_TRANSITION_MULTI, AggregateFinalModify::ReadWrite)
    } else {
        (AggregateKind::OrderedSet, ORDERED_SET_TRANSITION, AggregateFinalModify::Shareable)
    };
    Aggregate {
        aggkind: category,
        aggnumdirectargs: if kind == OrderedSet::Mode { 0 } else { 1 },
        aggfinalfn: final_fn,
        aggfinalextra: if kind == OrderedSet::PercentileCont { 0 } else { 1 },
        aggfinalmodify: modify,
        aggmfinalmodify: modify,
        ..ordinary(function, transition, Oid::INVALID, Oid::INTERNAL)
    }
}

// Keep the bootstrap inventory in declaration order. Only the seed
// reader and writer need the full row, including owned initial values.
#[derive(Clone, Copy)]
enum Template {
    Ordered,
    Ordinary(Oid, Oid, Oid),
    Boolean(Oid, Oid, Oid),
    Json(Oid, Oid),
    RangeAgg(Oid, Oid),
    Extremum(Oid, Oid, Oid),
    ArrayAgg(Oid, Oid, Oid, Oid, Oid),
    StringAgg(Oid, Oid),
    Count(Oid, Oid),
    IntegerAverage(Oid, Oid),
    IntegerSum(Oid, Oid, Oid),
    FloatStatistic(Oid, Oid),
    RegressionCount,
    Regression(Oid),
    Interval(Oid),
    MoneySum,
    Bigint(Oid),
    Numeric(Oid),
    IntegerStatistic(Oid, Oid, Oid),
    NumericStatistic(Oid),
}

use Template::*;

fn entry(&(function, template): &(Oid, Template)) -> Aggregate {
    match template {
        Ordered => ordered(function),
        Ordinary(step, combine, state) => ordinary(function, step, combine, state),
        Boolean(step, finalize, sort) => boolean(function, step, finalize, sort),
        RangeAgg(step, finalize) => Aggregate {
            aggfinalfn: finalize,
            aggfinalextra: 1,
            ..ordinary(function, step, Oid::INVALID, Oid::INTERNAL)
        },
        Json(step, finalize) => Aggregate {
            aggfinalfn: finalize,
            ..ordinary(function, step, Oid::INVALID, Oid::INTERNAL)
        },
        Extremum(step, state, sort) => extremum(function, step, state, sort),
        ArrayAgg(step, combine, finalize, serialize, deserialize) => Aggregate {
            aggfinalfn: finalize,
            aggfinalextra: 1,
            aggserialfn: serialize,
            aggdeserialfn: deserialize,
            aggtransspace: -1,
            ..ordinary(function, step, combine, Oid::INTERNAL)
        },
        StringAgg(step, finalize) => Aggregate {
            aggfinalfn: finalize,
            aggserialfn: STRING_AGG_SERIALIZE,
            aggdeserialfn: STRING_AGG_DESERIALIZE,
            aggtransspace: -1,
            ..ordinary(function, step, STRING_AGG_COMBINE, Oid::INTERNAL)
        },
        Count(step, inverse) => count(function, step, inverse),
        IntegerAverage(step, inverse) => integer_average(function, step, inverse),
        IntegerSum(step, moving, inverse) => integer_sum(function, step, moving, inverse),
        FloatStatistic(step, finalize) => float_statistic(function, step, finalize),
        RegressionCount => Aggregate {
            agginitval: Some("0".into()),
            ..ordinary(function, INT8INC_FLOAT8_FLOAT8, INT8PL, Oid::INT8)
        },
        Regression(finalize) => regression(function, finalize),
        Interval(finalize) => interval_aggregate(function, finalize),
        MoneySum => Aggregate {
            aggmtransfn: CASH_PL,
            aggminvtransfn: CASH_MI,
            aggmtranstype: Oid::MONEY,
            ..ordinary(function, CASH_PL, CASH_PL, Oid::MONEY)
        },
        Bigint(finalize) => bigint_aggregate(function, finalize),
        Numeric(finalize) => numeric_aggregate(function, finalize),
        IntegerStatistic(step, inverse, finalize) => integer_statistic(function, step, inverse, finalize),
        NumericStatistic(finalize) => numeric_statistic(function, finalize),
    }
}

pub(super) fn function_ids() -> impl Iterator<Item = Oid> {
    BUILTINS.iter().map(|&(oid, _)| oid)
}

pub(super) fn entries() -> impl ExactSizeIterator<Item = Aggregate> {
    BUILTINS.iter().map(entry)
}

static BUILTINS: [(Oid, Template); 154] = [
    (PERCENTILE_DISC, Ordered),
    (PERCENTILE_CONT_FLOAT8, Ordered),
    (PERCENTILE_CONT_INTERVAL, Ordered),
    (PERCENTILE_DISC_MULTI, Ordered),
    (PERCENTILE_CONT_FLOAT8_MULTI, Ordered),
    (PERCENTILE_CONT_INTERVAL_MULTI, Ordered),
    (MODE, Ordered),
    (HYPOTHETICAL_RANK, Ordered),
    (HYPOTHETICAL_PERCENT_RANK, Ordered),
    (HYPOTHETICAL_CUME_DIST, Ordered),
    (HYPOTHETICAL_DENSE_RANK, Ordered),
    (RANGE_AGG, RangeAgg(RANGE_AGG_TRANSFN, RANGE_AGG_FINALFN)),
    (MULTIRANGE_AGG, RangeAgg(MULTIRANGE_AGG_TRANSFN, MULTIRANGE_AGG_FINALFN)),
    (RANGE_INTERSECT_AGG, Ordinary(RANGE_INTERSECT_AGG_TRANSFN, Oid::INVALID, Oid::ANY_RANGE)),
    (MULTIRANGE_INTERSECT_AGG, Ordinary(MULTIRANGE_INTERSECT_AGG_TRANSFN, Oid::INVALID, Oid::ANY_MULTIRANGE)),
    (BOOL_AND, Boolean(BOOLAND_STATEFUNC, BOOL_ALLTRUE, Oid(58))),
    (BOOL_OR, Boolean(BOOLOR_STATEFUNC, BOOL_ANYTRUE, Oid(59))),
    (EVERY, Boolean(BOOLAND_STATEFUNC, BOOL_ALLTRUE, Oid(58))),
    (JSON_AGG, Json(JSON_AGG_TRANSFN, JSON_AGG_FINALFN)),
    (JSON_AGG_STRICT, Json(JSON_AGG_STRICT_TRANSFN, JSON_AGG_FINALFN)),
    (JSON_OBJECT_AGG, Json(JSON_OBJECT_AGG_TRANSFN, JSON_OBJECT_AGG_FINALFN)),
    (JSON_OBJECT_AGG_STRICT, Json(JSON_OBJECT_AGG_STRICT_TRANSFN, JSON_OBJECT_AGG_FINALFN)),
    (JSON_OBJECT_AGG_UNIQUE, Json(JSON_OBJECT_AGG_UNIQUE_TRANSFN, JSON_OBJECT_AGG_FINALFN)),
    (JSON_OBJECT_AGG_UNIQUE_STRICT, Json(JSON_OBJECT_AGG_UNIQUE_STRICT_TRANSFN, JSON_OBJECT_AGG_FINALFN)),
    (JSONB_AGG_STRICT, Json(JSONB_AGG_STRICT_TRANSFN, JSONB_AGG_FINALFN)),
    (JSONB_OBJECT_AGG_STRICT, Json(JSONB_OBJECT_AGG_STRICT_TRANSFN, JSONB_OBJECT_AGG_FINALFN)),
    (JSONB_OBJECT_AGG_UNIQUE, Json(JSONB_OBJECT_AGG_UNIQUE_TRANSFN, JSONB_OBJECT_AGG_FINALFN)),
    (JSONB_OBJECT_AGG_UNIQUE_STRICT, Json(JSONB_OBJECT_AGG_UNIQUE_STRICT_TRANSFN, JSONB_OBJECT_AGG_FINALFN)),
    (JSONB_AGG, Json(JSONB_AGG_TRANSFN, JSONB_AGG_FINALFN)),
    (JSONB_OBJECT_AGG, Json(JSONB_OBJECT_AGG_TRANSFN, JSONB_OBJECT_AGG_FINALFN)),
    (BIT_AND_INT2, Ordinary(INT2AND, INT2AND, Oid::INT2)),
    (BIT_OR_INT2, Ordinary(INT2OR, INT2OR, Oid::INT2)),
    (BIT_XOR_INT2, Ordinary(INT2XOR, INT2XOR, Oid::INT2)),
    (BIT_AND_INT4, Ordinary(INT4AND, INT4AND, Oid::INT4)),
    (BIT_OR_INT4, Ordinary(INT4OR, INT4OR, Oid::INT4)),
    (BIT_XOR_INT4, Ordinary(INT4XOR, INT4XOR, Oid::INT4)),
    (BIT_AND_INT8, Ordinary(INT8AND, INT8AND, Oid::INT8)),
    (BIT_OR_INT8, Ordinary(INT8OR, INT8OR, Oid::INT8)),
    (BIT_XOR_INT8, Ordinary(INT8XOR, INT8XOR, Oid::INT8)),
    (BIT_AND_BIT, Ordinary(BITAND, BITAND, Oid::BIT)),
    (BIT_OR_BIT, Ordinary(BITOR, BITOR, Oid::BIT)),
    (BIT_XOR_BIT, Ordinary(BITXOR, BITXOR, Oid::BIT)),
    (MIN_RECORD, Extremum(RECORD_SMALLER, Oid::RECORD, Oid(2990))),
    (MAX_RECORD, Extremum(RECORD_LARGER, Oid::RECORD, Oid(2991))),
    (MIN_ANYENUM, Extremum(ENUM_SMALLER, Oid::ANYENUM, Oid(3518))),
    (MIN_INT2, Extremum(INT2SMALLER, Oid::INT2, Oid(95))),
    (MIN_INT4, Extremum(INT4SMALLER, Oid::INT4, Oid(97))),
    (MIN_INT8, Extremum(INT8SMALLER, Oid::INT8, Oid(412))),
    (MIN_FLOAT4, Extremum(FLOAT4SMALLER, Oid::FLOAT4, Oid(622))),
    (MIN_FLOAT8, Extremum(FLOAT8SMALLER, Oid::FLOAT8, Oid(672))),
    (MIN_NUMERIC, Extremum(NUMERIC_SMALLER, Oid::NUMERIC, Oid(1754))),
    (MIN_TEXT, Extremum(TEXT_SMALLER, Oid::TEXT, Oid(664))),
    (MIN_BPCHAR, Extremum(BPCHAR_SMALLER, Oid::BPCHAR, Oid(1058))),
    (MIN_OID, Extremum(OIDSMALLER, Oid::OID, Oid(609))),
    (MIN_DATE, Extremum(DATE_SMALLER, Oid::DATE, Oid(1095))),
    (MIN_TIMESTAMP, Extremum(TIMESTAMP_SMALLER, Oid::TIMESTAMP, Oid(2062))),
    (MIN_TIMESTAMPTZ, Extremum(TIMESTAMPTZ_SMALLER, Oid::TIMESTAMPTZ, Oid(1322))),
    (MIN_MONEY, Extremum(CASHSMALLER, Oid::MONEY, Oid(902))),
    (MIN_PG_LSN, Extremum(PG_LSN_SMALLER, Oid::PG_LSN, Oid(3224))),
    (MIN_TID, Extremum(TIDSMALLER, Oid::TID, Oid(2799))),
    (MIN_OID8, Extremum(OID8_SMALLER, Oid::OID8, Oid(6445))),
    (MIN_XID8, Extremum(XID8_SMALLER, Oid::XID8, Oid(5073))),
    (MIN_BYTEA, Extremum(BYTEA_SMALLER, Oid::BYTEA, Oid(1957))),
    (MAX_ANYENUM, Extremum(ENUM_LARGER, Oid::ANYENUM, Oid(3519))),
    (MAX_INT2, Extremum(INT2LARGER, Oid::INT2, Oid(520))),
    (MAX_INT4, Extremum(INT4LARGER, Oid::INT4, Oid(521))),
    (MAX_INT8, Extremum(INT8LARGER, Oid::INT8, Oid(413))),
    (MAX_FLOAT4, Extremum(FLOAT4LARGER, Oid::FLOAT4, Oid(623))),
    (MAX_FLOAT8, Extremum(FLOAT8LARGER, Oid::FLOAT8, Oid(674))),
    (MAX_NUMERIC, Extremum(NUMERIC_LARGER, Oid::NUMERIC, Oid(1756))),
    (MAX_TEXT, Extremum(TEXT_LARGER, Oid::TEXT, Oid(666))),
    (MAX_BPCHAR, Extremum(BPCHAR_LARGER, Oid::BPCHAR, Oid(1060))),
    (MAX_OID, Extremum(OIDLARGER, Oid::OID, Oid(610))),
    (MAX_DATE, Extremum(DATE_LARGER, Oid::DATE, Oid(1097))),
    (MAX_TIMESTAMP, Extremum(TIMESTAMP_LARGER, Oid::TIMESTAMP, Oid(2064))),
    (MAX_TIMESTAMPTZ, Extremum(TIMESTAMPTZ_LARGER, Oid::TIMESTAMPTZ, Oid(1324))),
    (MAX_MONEY, Extremum(CASHLARGER, Oid::MONEY, Oid(903))),
    (MAX_PG_LSN, Extremum(PG_LSN_LARGER, Oid::PG_LSN, Oid(3225))),
    (MAX_TID, Extremum(TIDLARGER, Oid::TID, Oid(2800))),
    (MAX_OID8, Extremum(OID8_LARGER, Oid::OID8, Oid(6446))),
    (MAX_XID8, Extremum(XID8_LARGER, Oid::XID8, Oid(5074))),
    (MAX_BYTEA, Extremum(BYTEA_LARGER, Oid::BYTEA, Oid(1959))),
    (MIN_ANYARRAY, Extremum(ARRAY_SMALLER, Oid::ANYARRAY, Oid(1072))),
    (MAX_ANYARRAY, Extremum(ARRAY_LARGER, Oid::ANYARRAY, Oid(1073))),
    (ARRAY_AGG_ARRAY, ArrayAgg(ARRAY_AGG_ARRAY_TRANSFN, ARRAY_AGG_ARRAY_COMBINE, ARRAY_AGG_ARRAY_FINALFN, ARRAY_AGG_ARRAY_SERIALIZE, ARRAY_AGG_ARRAY_DESERIALIZE)),
    (ARRAY_AGG, ArrayAgg(ARRAY_AGG_TRANSFN, ARRAY_AGG_COMBINE, ARRAY_AGG_FINALFN, ARRAY_AGG_SERIALIZE, ARRAY_AGG_DESERIALIZE)),
    (STRING_AGG, StringAgg(STRING_AGG_TRANSFN, STRING_AGG_FINALFN)),
    (STRING_AGG_BYTEA, StringAgg(BYTEA_STRING_AGG_TRANSFN, BYTEA_STRING_AGG_FINALFN)),
    (AVG_INT2, IntegerAverage(INT2_AVG_ACCUM, INT2_AVG_ACCUM_INV)),
    (AVG_INT4, IntegerAverage(INT4_AVG_ACCUM, INT4_AVG_ACCUM_INV)),
    (VAR_POP_FLOAT4, FloatStatistic(FLOAT4_ACCUM, FLOAT8_VAR_POP)),
    (VAR_POP_FLOAT8, FloatStatistic(FLOAT8_ACCUM, FLOAT8_VAR_POP)),
    (VAR_SAMP_FLOAT4, FloatStatistic(FLOAT4_ACCUM, FLOAT8_VAR_SAMP)),
    (VAR_SAMP_FLOAT8, FloatStatistic(FLOAT8_ACCUM, FLOAT8_VAR_SAMP)),
    (VARIANCE_FLOAT4, FloatStatistic(FLOAT4_ACCUM, FLOAT8_VAR_SAMP)),
    (VARIANCE_FLOAT8, FloatStatistic(FLOAT8_ACCUM, FLOAT8_VAR_SAMP)),
    (STDDEV_POP_FLOAT4, FloatStatistic(FLOAT4_ACCUM, FLOAT8_STDDEV_POP)),
    (STDDEV_POP_FLOAT8, FloatStatistic(FLOAT8_ACCUM, FLOAT8_STDDEV_POP)),
    (STDDEV_SAMP_FLOAT4, FloatStatistic(FLOAT4_ACCUM, FLOAT8_STDDEV_SAMP)),
    (STDDEV_SAMP_FLOAT8, FloatStatistic(FLOAT8_ACCUM, FLOAT8_STDDEV_SAMP)),
    (STDDEV_FLOAT4, FloatStatistic(FLOAT4_ACCUM, FLOAT8_STDDEV_SAMP)),
    (STDDEV_FLOAT8, FloatStatistic(FLOAT8_ACCUM, FLOAT8_STDDEV_SAMP)),
    (REGR_COUNT, RegressionCount),
    (REGR_SXX, Regression(FLOAT8_REGR_SXX)),
    (REGR_SYY, Regression(FLOAT8_REGR_SYY)),
    (REGR_SXY, Regression(FLOAT8_REGR_SXY)),
    (REGR_AVGX, Regression(FLOAT8_REGR_AVGX)),
    (REGR_AVGY, Regression(FLOAT8_REGR_AVGY)),
    (REGR_R2, Regression(FLOAT8_REGR_R2)),
    (REGR_SLOPE, Regression(FLOAT8_REGR_SLOPE)),
    (REGR_INTERCEPT, Regression(FLOAT8_REGR_INTERCEPT)),
    (COVAR_POP, Regression(FLOAT8_COVAR_POP)),
    (COVAR_SAMP, Regression(FLOAT8_COVAR_SAMP)),
    (CORR, Regression(FLOAT8_CORR)),
    (ANY_VALUE, Ordinary(ANY_VALUE_TRANSFN, ANY_VALUE_TRANSFN, Oid::ANYELEMENT)),
    (AVG_FLOAT4, FloatStatistic(FLOAT4_ACCUM, FLOAT8_AVG)),
    (AVG_FLOAT8, FloatStatistic(FLOAT8_ACCUM, FLOAT8_AVG)),
    (AVG_INTERVAL, Interval(INTERVAL_AVG)),
    (SUM_INTERVAL, Interval(INTERVAL_SUM)),
    (SUM_MONEY, MoneySum),
    (COUNT_STAR, Count(INT8INC, INT8DEC)),
    (COUNT_ANY, Count(INT8INC_ANY, INT8DEC_ANY)),
    (SUM_INT2, IntegerSum(INT2_SUM, INT2_AVG_ACCUM, INT2_AVG_ACCUM_INV)),
    (SUM_INT4, IntegerSum(INT4_SUM, INT4_AVG_ACCUM, INT4_AVG_ACCUM_INV)),
    (SUM_FLOAT4, Ordinary(FLOAT4PL, FLOAT4PL, Oid::FLOAT4)),
    (SUM_FLOAT8, Ordinary(FLOAT8PL, FLOAT8PL, Oid::FLOAT8)),
    (SUM_INT8, Bigint(NUMERIC_POLY_SUM)),
    (AVG_INT8, Bigint(NUMERIC_POLY_AVG)),
    (SUM_NUMERIC, Numeric(NUMERIC_SUM)),
    (AVG_NUMERIC, Numeric(NUMERIC_AVG)),
    (VAR_POP_INT8, IntegerStatistic(INT8_ACCUM, INT8_ACCUM_INV, NUMERIC_VAR_POP)),
    (VAR_POP_INT4, IntegerStatistic(INT4_ACCUM, INT4_ACCUM_INV, NUMERIC_POLY_VAR_POP)),
    (VAR_POP_INT2, IntegerStatistic(INT2_ACCUM, INT2_ACCUM_INV, NUMERIC_POLY_VAR_POP)),
    (VAR_SAMP_INT8, IntegerStatistic(INT8_ACCUM, INT8_ACCUM_INV, NUMERIC_VAR_SAMP)),
    (VAR_SAMP_INT4, IntegerStatistic(INT4_ACCUM, INT4_ACCUM_INV, NUMERIC_POLY_VAR_SAMP)),
    (VAR_SAMP_INT2, IntegerStatistic(INT2_ACCUM, INT2_ACCUM_INV, NUMERIC_POLY_VAR_SAMP)),
    (VARIANCE_INT8, IntegerStatistic(INT8_ACCUM, INT8_ACCUM_INV, NUMERIC_VAR_SAMP)),
    (VARIANCE_INT4, IntegerStatistic(INT4_ACCUM, INT4_ACCUM_INV, NUMERIC_POLY_VAR_SAMP)),
    (VARIANCE_INT2, IntegerStatistic(INT2_ACCUM, INT2_ACCUM_INV, NUMERIC_POLY_VAR_SAMP)),
    (STDDEV_POP_INT8, IntegerStatistic(INT8_ACCUM, INT8_ACCUM_INV, NUMERIC_STDDEV_POP)),
    (STDDEV_POP_INT4, IntegerStatistic(INT4_ACCUM, INT4_ACCUM_INV, NUMERIC_POLY_STDDEV_POP)),
    (STDDEV_POP_INT2, IntegerStatistic(INT2_ACCUM, INT2_ACCUM_INV, NUMERIC_POLY_STDDEV_POP)),
    (STDDEV_SAMP_INT8, IntegerStatistic(INT8_ACCUM, INT8_ACCUM_INV, NUMERIC_STDDEV_SAMP)),
    (STDDEV_SAMP_INT4, IntegerStatistic(INT4_ACCUM, INT4_ACCUM_INV, NUMERIC_POLY_STDDEV_SAMP)),
    (STDDEV_SAMP_INT2, IntegerStatistic(INT2_ACCUM, INT2_ACCUM_INV, NUMERIC_POLY_STDDEV_SAMP)),
    (STDDEV_INT8, IntegerStatistic(INT8_ACCUM, INT8_ACCUM_INV, NUMERIC_STDDEV_SAMP)),
    (STDDEV_INT4, IntegerStatistic(INT4_ACCUM, INT4_ACCUM_INV, NUMERIC_POLY_STDDEV_SAMP)),
    (STDDEV_INT2, IntegerStatistic(INT2_ACCUM, INT2_ACCUM_INV, NUMERIC_POLY_STDDEV_SAMP)),
    (VARIANCE_NUMERIC, NumericStatistic(NUMERIC_VAR_SAMP)),
    (STDDEV_NUMERIC, NumericStatistic(NUMERIC_STDDEV_SAMP)),
    (VAR_SAMP_NUMERIC, NumericStatistic(NUMERIC_VAR_SAMP)),
    (STDDEV_SAMP_NUMERIC, NumericStatistic(NUMERIC_STDDEV_SAMP)),
    (VAR_POP_NUMERIC, NumericStatistic(NUMERIC_VAR_POP)),
    (STDDEV_POP_NUMERIC, NumericStatistic(NUMERIC_STDDEV_POP)),
];

#[test]
fn aggregate_rows_reference_installed_functions_and_nullable_initial_values() -> error::Result<()> {
    use ::sql_types::postgres::routines::ProcedureKind;

    let directory = tempfile::tempdir()?;
    let engine = races::store(directory.path());
    let snapshot = engine.snapshot(None)?;
    let reader = ClusterCatalog
        .shared(&snapshot)
        .database(DEFAULT_DATABASE)?;
    let aggregates = reader.all::<Aggregate>()?;
    assert_eq!(aggregates.len(), entries().len());
    for aggregate in aggregates {
        let definition = reader.resolver().aggregate(aggregate.aggfnoid)?;
        assert_eq!(definition.transition, aggregate.aggtransfn);
        assert_eq!(definition.final_function, aggregate.aggfinalfn);
        assert_eq!(reader.require::<Proc>(aggregate.aggfnoid)?.prokind, ProcedureKind::Aggregate);
        for function in [
            aggregate.aggtransfn,
            aggregate.aggfinalfn,
            aggregate.aggcombinefn,
            aggregate.aggserialfn,
            aggregate.aggdeserialfn,
            aggregate.aggmtransfn,
            aggregate.aggminvtransfn,
            aggregate.aggmfinalfn,
        ] {
            if function != Oid::INVALID {
                assert_eq!(reader.require::<Proc>(function)?.prokind, ProcedureKind::Function);
            }
        }
        reader.require::<TypeDefinition>(aggregate.aggtranstype)?;
        if aggregate.aggmtranstype != Oid::INVALID {
            reader.require::<TypeDefinition>(aggregate.aggmtranstype)?;
        }
    }
    let attributes = reader.attributes(Aggregate::DEF.oid)?;
    assert_eq!(attributes.len(), 22);
    assert_eq!(attributes[0].atttypid, Oid::REGPROC);
    for initial in &attributes[20..] {
        assert_eq!((initial.atttypid, initial.attnotnull), (Oid::TEXT, 0));
    }
    let mut sum = reader.require::<Aggregate>(SUM_INT4)?;
    assert_eq!(sum.agginitval, None);
    assert_eq!(sum.aggminitval.as_deref(), Some("{0,0}"));
    sum.aggminitval = Some(String::new());
    assert_eq!(Aggregate::decode(sum.aggfnoid.into(), &sum.encode(None)?)?, sum);
    Ok(())
}
