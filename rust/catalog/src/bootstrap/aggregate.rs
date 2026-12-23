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
    Aggregate { aggfinalfn: finalize, ..float_average(function, transition) }
}

fn float_average(function: Oid, transition: Oid) -> Aggregate {
    Aggregate {
        aggfinalfn: FLOAT8_AVG,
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

pub(super) fn entries() -> [Aggregate; 154] {
    [
        ordered(PERCENTILE_DISC),
        ordered(PERCENTILE_CONT_FLOAT8),
        ordered(PERCENTILE_CONT_INTERVAL),
        ordered(PERCENTILE_DISC_MULTI),
        ordered(PERCENTILE_CONT_FLOAT8_MULTI),
        ordered(PERCENTILE_CONT_INTERVAL_MULTI),
        ordered(MODE),
        ordered(HYPOTHETICAL_RANK),
        ordered(HYPOTHETICAL_PERCENT_RANK),
        ordered(HYPOTHETICAL_CUME_DIST),
        ordered(HYPOTHETICAL_DENSE_RANK),
        Aggregate {
            aggfinalfn:RANGE_AGG_FINALFN, aggfinalextra:1,
            ..ordinary(RANGE_AGG,RANGE_AGG_TRANSFN,Oid::INVALID,Oid::INTERNAL)
        },
        Aggregate {
            aggfinalfn:MULTIRANGE_AGG_FINALFN, aggfinalextra:1,
            ..ordinary(MULTIRANGE_AGG,MULTIRANGE_AGG_TRANSFN,Oid::INVALID,Oid::INTERNAL)
        },
        ordinary(RANGE_INTERSECT_AGG,RANGE_INTERSECT_AGG_TRANSFN,Oid::INVALID,Oid::ANY_RANGE),
        ordinary(MULTIRANGE_INTERSECT_AGG,MULTIRANGE_INTERSECT_AGG_TRANSFN,Oid::INVALID,Oid::ANY_MULTIRANGE),
        boolean(BOOL_AND, BOOLAND_STATEFUNC, BOOL_ALLTRUE, Oid(58)),
        boolean(BOOL_OR, BOOLOR_STATEFUNC, BOOL_ANYTRUE, Oid(59)),
        boolean(EVERY, BOOLAND_STATEFUNC, BOOL_ALLTRUE, Oid(58)),
        Aggregate {
            aggfinalfn: JSON_AGG_FINALFN,
            ..ordinary(JSON_AGG, JSON_AGG_TRANSFN, Oid::INVALID, Oid::INTERNAL)
        },
        Aggregate {
            aggfinalfn: JSON_AGG_FINALFN,
            ..ordinary(JSON_AGG_STRICT, JSON_AGG_STRICT_TRANSFN, Oid::INVALID, Oid::INTERNAL)
        },
        Aggregate {
            aggfinalfn: JSON_OBJECT_AGG_FINALFN,
            ..ordinary(JSON_OBJECT_AGG, JSON_OBJECT_AGG_TRANSFN, Oid::INVALID, Oid::INTERNAL)
        },
        Aggregate {
            aggfinalfn: JSON_OBJECT_AGG_FINALFN,
            ..ordinary(JSON_OBJECT_AGG_STRICT, JSON_OBJECT_AGG_STRICT_TRANSFN, Oid::INVALID, Oid::INTERNAL)
        },
        Aggregate {
            aggfinalfn: JSON_OBJECT_AGG_FINALFN,
            ..ordinary(JSON_OBJECT_AGG_UNIQUE, JSON_OBJECT_AGG_UNIQUE_TRANSFN, Oid::INVALID, Oid::INTERNAL)
        },
        Aggregate {
            aggfinalfn: JSON_OBJECT_AGG_FINALFN,
            ..ordinary(JSON_OBJECT_AGG_UNIQUE_STRICT, JSON_OBJECT_AGG_UNIQUE_STRICT_TRANSFN, Oid::INVALID, Oid::INTERNAL)
        },
        Aggregate {
            aggfinalfn: JSONB_AGG_FINALFN,
            ..ordinary(JSONB_AGG_STRICT, JSONB_AGG_STRICT_TRANSFN, Oid::INVALID, Oid::INTERNAL)
        },
        Aggregate {
            aggfinalfn: JSONB_OBJECT_AGG_FINALFN,
            ..ordinary(JSONB_OBJECT_AGG_STRICT, JSONB_OBJECT_AGG_STRICT_TRANSFN, Oid::INVALID, Oid::INTERNAL)
        },
        Aggregate {
            aggfinalfn: JSONB_OBJECT_AGG_FINALFN,
            ..ordinary(JSONB_OBJECT_AGG_UNIQUE, JSONB_OBJECT_AGG_UNIQUE_TRANSFN, Oid::INVALID, Oid::INTERNAL)
        },
        Aggregate {
            aggfinalfn: JSONB_OBJECT_AGG_FINALFN,
            ..ordinary(JSONB_OBJECT_AGG_UNIQUE_STRICT, JSONB_OBJECT_AGG_UNIQUE_STRICT_TRANSFN, Oid::INVALID, Oid::INTERNAL)
        },
        Aggregate {
            aggfinalfn: JSONB_AGG_FINALFN,
            ..ordinary(JSONB_AGG, JSONB_AGG_TRANSFN, Oid::INVALID, Oid::INTERNAL)
        },
        Aggregate {
            aggfinalfn: JSONB_OBJECT_AGG_FINALFN,
            ..ordinary(JSONB_OBJECT_AGG, JSONB_OBJECT_AGG_TRANSFN, Oid::INVALID, Oid::INTERNAL)
        },
        ordinary(BIT_AND_INT2, INT2AND, INT2AND, Oid::INT2),
        ordinary(BIT_OR_INT2, INT2OR, INT2OR, Oid::INT2),
        ordinary(BIT_XOR_INT2, INT2XOR, INT2XOR, Oid::INT2),
        ordinary(BIT_AND_INT4, INT4AND, INT4AND, Oid::INT4),
        ordinary(BIT_OR_INT4, INT4OR, INT4OR, Oid::INT4),
        ordinary(BIT_XOR_INT4, INT4XOR, INT4XOR, Oid::INT4),
        ordinary(BIT_AND_INT8, INT8AND, INT8AND, Oid::INT8),
        ordinary(BIT_OR_INT8, INT8OR, INT8OR, Oid::INT8),
        ordinary(BIT_XOR_INT8, INT8XOR, INT8XOR, Oid::INT8),
        ordinary(BIT_AND_BIT, BITAND, BITAND, Oid::BIT),
        ordinary(BIT_OR_BIT, BITOR, BITOR, Oid::BIT),
        ordinary(BIT_XOR_BIT, BITXOR, BITXOR, Oid::BIT),
        extremum(MIN_RECORD, RECORD_SMALLER, Oid::RECORD, Oid(2990)),
        extremum(MAX_RECORD, RECORD_LARGER, Oid::RECORD, Oid(2991)),
        extremum(MIN_ANYENUM, ENUM_SMALLER, Oid::ANYENUM, Oid(3518)),
        extremum(MIN_INT2, INT2SMALLER, Oid::INT2, Oid(95)),
        extremum(MIN_INT4, INT4SMALLER, Oid::INT4, Oid(97)),
        extremum(MIN_INT8, INT8SMALLER, Oid::INT8, Oid(412)),
        extremum(MIN_FLOAT4, FLOAT4SMALLER, Oid::FLOAT4, Oid(622)),
        extremum(MIN_FLOAT8, FLOAT8SMALLER, Oid::FLOAT8, Oid(672)),
        extremum(MIN_NUMERIC, NUMERIC_SMALLER, Oid::NUMERIC, Oid(1754)),
        extremum(MIN_TEXT, TEXT_SMALLER, Oid::TEXT, Oid(664)),
        extremum(MIN_BPCHAR, BPCHAR_SMALLER, Oid::BPCHAR, Oid(1058)),
        extremum(MIN_OID, OIDSMALLER, Oid::OID, Oid(609)),
        extremum(MIN_DATE, DATE_SMALLER, Oid::DATE, Oid(1095)),
        extremum(MIN_TIMESTAMP, TIMESTAMP_SMALLER, Oid::TIMESTAMP, Oid(2062)),
        extremum(MIN_TIMESTAMPTZ, TIMESTAMPTZ_SMALLER, Oid::TIMESTAMPTZ, Oid(1322)),
        extremum(MIN_MONEY, CASHSMALLER, Oid::MONEY, Oid(902)),
        extremum(MIN_PG_LSN, PG_LSN_SMALLER, Oid::PG_LSN, Oid(3224)),
        extremum(MIN_TID, TIDSMALLER, Oid::TID, Oid(2799)),
        extremum(MIN_OID8, OID8_SMALLER, Oid::OID8, Oid(6445)),
        extremum(MIN_XID8, XID8_SMALLER, Oid::XID8, Oid(5073)),
        extremum(MIN_BYTEA, BYTEA_SMALLER, Oid::BYTEA, Oid(1957)),
        extremum(MAX_ANYENUM, ENUM_LARGER, Oid::ANYENUM, Oid(3519)),
        extremum(MAX_INT2, INT2LARGER, Oid::INT2, Oid(520)),
        extremum(MAX_INT4, INT4LARGER, Oid::INT4, Oid(521)),
        extremum(MAX_INT8, INT8LARGER, Oid::INT8, Oid(413)),
        extremum(MAX_FLOAT4, FLOAT4LARGER, Oid::FLOAT4, Oid(623)),
        extremum(MAX_FLOAT8, FLOAT8LARGER, Oid::FLOAT8, Oid(674)),
        extremum(MAX_NUMERIC, NUMERIC_LARGER, Oid::NUMERIC, Oid(1756)),
        extremum(MAX_TEXT, TEXT_LARGER, Oid::TEXT, Oid(666)),
        extremum(MAX_BPCHAR, BPCHAR_LARGER, Oid::BPCHAR, Oid(1060)),
        extremum(MAX_OID, OIDLARGER, Oid::OID, Oid(610)),
        extremum(MAX_DATE, DATE_LARGER, Oid::DATE, Oid(1097)),
        extremum(MAX_TIMESTAMP, TIMESTAMP_LARGER, Oid::TIMESTAMP, Oid(2064)),
        extremum(MAX_TIMESTAMPTZ, TIMESTAMPTZ_LARGER, Oid::TIMESTAMPTZ, Oid(1324)),
        extremum(MAX_MONEY, CASHLARGER, Oid::MONEY, Oid(903)),
        extremum(MAX_PG_LSN, PG_LSN_LARGER, Oid::PG_LSN, Oid(3225)),
        extremum(MAX_TID, TIDLARGER, Oid::TID, Oid(2800)),
        extremum(MAX_OID8, OID8_LARGER, Oid::OID8, Oid(6446)),
        extremum(MAX_XID8, XID8_LARGER, Oid::XID8, Oid(5074)),
        extremum(MAX_BYTEA, BYTEA_LARGER, Oid::BYTEA, Oid(1959)),
        extremum(MIN_ANYARRAY, ARRAY_SMALLER, Oid::ANYARRAY, Oid(1072)),
        extremum(MAX_ANYARRAY, ARRAY_LARGER, Oid::ANYARRAY, Oid(1073)),
        Aggregate {
            aggfinalfn: ARRAY_AGG_ARRAY_FINALFN,
            aggfinalextra: 1,
            aggserialfn: ARRAY_AGG_ARRAY_SERIALIZE,
            aggdeserialfn: ARRAY_AGG_ARRAY_DESERIALIZE,
            aggtransspace: -1,
            ..ordinary(ARRAY_AGG_ARRAY, ARRAY_AGG_ARRAY_TRANSFN, ARRAY_AGG_ARRAY_COMBINE, Oid::INTERNAL)
        },
        Aggregate {
            aggfinalfn: ARRAY_AGG_FINALFN,
            aggfinalextra: 1,
            aggserialfn: ARRAY_AGG_SERIALIZE,
            aggdeserialfn: ARRAY_AGG_DESERIALIZE,
            aggtransspace: -1,
            ..ordinary(ARRAY_AGG, ARRAY_AGG_TRANSFN, ARRAY_AGG_COMBINE, Oid::INTERNAL)
        },
        Aggregate {
            aggfinalfn: STRING_AGG_FINALFN,
            aggserialfn: STRING_AGG_SERIALIZE,
            aggdeserialfn: STRING_AGG_DESERIALIZE,
            aggtransspace: -1,
            ..ordinary(STRING_AGG, STRING_AGG_TRANSFN, STRING_AGG_COMBINE, Oid::INTERNAL)
        },
        Aggregate {
            aggfinalfn: BYTEA_STRING_AGG_FINALFN,
            aggserialfn: STRING_AGG_SERIALIZE,
            aggdeserialfn: STRING_AGG_DESERIALIZE,
            aggtransspace: -1,
            ..ordinary(STRING_AGG_BYTEA, BYTEA_STRING_AGG_TRANSFN, STRING_AGG_COMBINE, Oid::INTERNAL)
        },
        integer_average(AVG_INT2, INT2_AVG_ACCUM, INT2_AVG_ACCUM_INV),
        integer_average(AVG_INT4, INT4_AVG_ACCUM, INT4_AVG_ACCUM_INV),
        float_statistic(VAR_POP_FLOAT4, FLOAT4_ACCUM, FLOAT8_VAR_POP),
        float_statistic(VAR_POP_FLOAT8, FLOAT8_ACCUM, FLOAT8_VAR_POP),
        float_statistic(VAR_SAMP_FLOAT4, FLOAT4_ACCUM, FLOAT8_VAR_SAMP),
        float_statistic(VAR_SAMP_FLOAT8, FLOAT8_ACCUM, FLOAT8_VAR_SAMP),
        float_statistic(VARIANCE_FLOAT4, FLOAT4_ACCUM, FLOAT8_VAR_SAMP),
        float_statistic(VARIANCE_FLOAT8, FLOAT8_ACCUM, FLOAT8_VAR_SAMP),
        float_statistic(STDDEV_POP_FLOAT4, FLOAT4_ACCUM, FLOAT8_STDDEV_POP),
        float_statistic(STDDEV_POP_FLOAT8, FLOAT8_ACCUM, FLOAT8_STDDEV_POP),
        float_statistic(STDDEV_SAMP_FLOAT4, FLOAT4_ACCUM, FLOAT8_STDDEV_SAMP),
        float_statistic(STDDEV_SAMP_FLOAT8, FLOAT8_ACCUM, FLOAT8_STDDEV_SAMP),
        float_statistic(STDDEV_FLOAT4, FLOAT4_ACCUM, FLOAT8_STDDEV_SAMP),
        float_statistic(STDDEV_FLOAT8, FLOAT8_ACCUM, FLOAT8_STDDEV_SAMP),
        Aggregate { agginitval: Some("0".into()), ..ordinary(REGR_COUNT, INT8INC_FLOAT8_FLOAT8, INT8PL, Oid::INT8) },
        regression(REGR_SXX, FLOAT8_REGR_SXX),
        regression(REGR_SYY, FLOAT8_REGR_SYY),
        regression(REGR_SXY, FLOAT8_REGR_SXY),
        regression(REGR_AVGX, FLOAT8_REGR_AVGX),
        regression(REGR_AVGY, FLOAT8_REGR_AVGY),
        regression(REGR_R2, FLOAT8_REGR_R2),
        regression(REGR_SLOPE, FLOAT8_REGR_SLOPE),
        regression(REGR_INTERCEPT, FLOAT8_REGR_INTERCEPT),
        regression(COVAR_POP, FLOAT8_COVAR_POP),
        regression(COVAR_SAMP, FLOAT8_COVAR_SAMP),
        regression(CORR, FLOAT8_CORR),
        ordinary(ANY_VALUE, ANY_VALUE_TRANSFN, ANY_VALUE_TRANSFN, Oid::ANYELEMENT),
        float_average(AVG_FLOAT4, FLOAT4_ACCUM),
        float_average(AVG_FLOAT8, FLOAT8_ACCUM),
        interval_aggregate(AVG_INTERVAL, INTERVAL_AVG),
        interval_aggregate(SUM_INTERVAL, INTERVAL_SUM),
        Aggregate {
            aggmtransfn: CASH_PL,
            aggminvtransfn: CASH_MI,
            aggmtranstype: Oid::MONEY,
            ..ordinary(SUM_MONEY, CASH_PL, CASH_PL, Oid::MONEY)
        },
        count(COUNT_STAR, INT8INC, INT8DEC),
        count(COUNT_ANY, INT8INC_ANY, INT8DEC_ANY),
        integer_sum(SUM_INT2, INT2_SUM, INT2_AVG_ACCUM, INT2_AVG_ACCUM_INV),
        integer_sum(SUM_INT4, INT4_SUM, INT4_AVG_ACCUM, INT4_AVG_ACCUM_INV),
        ordinary(SUM_FLOAT4, FLOAT4PL, FLOAT4PL, Oid::FLOAT4),
        ordinary(SUM_FLOAT8, FLOAT8PL, FLOAT8PL, Oid::FLOAT8),
        bigint_aggregate(SUM_INT8, NUMERIC_POLY_SUM),
        bigint_aggregate(AVG_INT8, NUMERIC_POLY_AVG),
        numeric_aggregate(SUM_NUMERIC, NUMERIC_SUM),
        numeric_aggregate(AVG_NUMERIC, NUMERIC_AVG),
        integer_statistic(VAR_POP_INT8, INT8_ACCUM, INT8_ACCUM_INV, NUMERIC_VAR_POP),
        integer_statistic(VAR_POP_INT4, INT4_ACCUM, INT4_ACCUM_INV, NUMERIC_POLY_VAR_POP),
        integer_statistic(VAR_POP_INT2, INT2_ACCUM, INT2_ACCUM_INV, NUMERIC_POLY_VAR_POP),
        integer_statistic(VAR_SAMP_INT8, INT8_ACCUM, INT8_ACCUM_INV, NUMERIC_VAR_SAMP),
        integer_statistic(VAR_SAMP_INT4, INT4_ACCUM, INT4_ACCUM_INV, NUMERIC_POLY_VAR_SAMP),
        integer_statistic(VAR_SAMP_INT2, INT2_ACCUM, INT2_ACCUM_INV, NUMERIC_POLY_VAR_SAMP),
        integer_statistic(VARIANCE_INT8, INT8_ACCUM, INT8_ACCUM_INV, NUMERIC_VAR_SAMP),
        integer_statistic(VARIANCE_INT4, INT4_ACCUM, INT4_ACCUM_INV, NUMERIC_POLY_VAR_SAMP),
        integer_statistic(VARIANCE_INT2, INT2_ACCUM, INT2_ACCUM_INV, NUMERIC_POLY_VAR_SAMP),
        integer_statistic(STDDEV_POP_INT8, INT8_ACCUM, INT8_ACCUM_INV, NUMERIC_STDDEV_POP),
        integer_statistic(STDDEV_POP_INT4, INT4_ACCUM, INT4_ACCUM_INV, NUMERIC_POLY_STDDEV_POP),
        integer_statistic(STDDEV_POP_INT2, INT2_ACCUM, INT2_ACCUM_INV, NUMERIC_POLY_STDDEV_POP),
        integer_statistic(STDDEV_SAMP_INT8, INT8_ACCUM, INT8_ACCUM_INV, NUMERIC_STDDEV_SAMP),
        integer_statistic(STDDEV_SAMP_INT4, INT4_ACCUM, INT4_ACCUM_INV, NUMERIC_POLY_STDDEV_SAMP),
        integer_statistic(STDDEV_SAMP_INT2, INT2_ACCUM, INT2_ACCUM_INV, NUMERIC_POLY_STDDEV_SAMP),
        integer_statistic(STDDEV_INT8, INT8_ACCUM, INT8_ACCUM_INV, NUMERIC_STDDEV_SAMP),
        integer_statistic(STDDEV_INT4, INT4_ACCUM, INT4_ACCUM_INV, NUMERIC_POLY_STDDEV_SAMP),
        integer_statistic(STDDEV_INT2, INT2_ACCUM, INT2_ACCUM_INV, NUMERIC_POLY_STDDEV_SAMP),
        numeric_statistic(VARIANCE_NUMERIC, NUMERIC_VAR_SAMP),
        numeric_statistic(STDDEV_NUMERIC, NUMERIC_STDDEV_SAMP),
        numeric_statistic(VAR_SAMP_NUMERIC, NUMERIC_VAR_SAMP),
        numeric_statistic(STDDEV_SAMP_NUMERIC, NUMERIC_STDDEV_SAMP),
        numeric_statistic(VAR_POP_NUMERIC, NUMERIC_VAR_POP),
        numeric_statistic(STDDEV_POP_NUMERIC, NUMERIC_STDDEV_POP),
    ]
}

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
