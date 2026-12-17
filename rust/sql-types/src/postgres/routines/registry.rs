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

//! Rust implementations for built-in procedure identities. A declaration can
//! participate in overload resolution even if it has no local implementation.

use super::{
    AggregateImplementation, Arithmetic, Implementation, SessionFunction, SessionProcedure,
};
use crate::postgres::{builtins::procedure::*, Comparison, Oid};

pub const SESSION_PROCEDURES: &[SessionProcedure] = &[
    SessionProcedure {
        signature: signature(PG_BACKEND_PID).unwrap(),
        function: SessionFunction::BackendPid,
    },
    SessionProcedure {
        signature: signature(CURRENT_SETTING).unwrap(),
        function: SessionFunction::CurrentSetting,
    },
    SessionProcedure {
        signature: signature(CURRENT_SETTING_MISSING_OK).unwrap(),
        function: SessionFunction::CurrentSetting,
    },
    SessionProcedure {
        signature: signature(SET_CONFIG).unwrap(),
        function: SessionFunction::SetConfig,
    },
    SessionProcedure {
        signature: signature(PG_ISOLATION_TEST_SESSION_IS_BLOCKED).unwrap(),
        function: SessionFunction::IsBlocked,
    },
];

/// Expression kernels only. Session commands and aggregate support calls have
/// their own calling conventions and must not be exposed as scalar functions.
#[deny(unreachable_patterns)]
pub fn implementation(oid: Oid) -> Option<Implementation> {
    Some(match oid {
        COUNT_STAR | COUNT_ANY | SUM_INT2 | SUM_INT4 | SUM_INT8 | SUM_FLOAT4 | SUM_FLOAT8
        | SUM_NUMERIC => Implementation::Aggregate,
        CONCAT => Implementation::ConcatValues,
        ROW_NUMBER => Implementation::RowNumber,
        CURRENT_SCHEMA => Implementation::CurrentSchema,
        PG_TYPEOF => Implementation::TypeOf,
        CHARSET => Implementation::Charset,
        COLLATION => Implementation::CollationName,
        INT2_FROM_INT8 | INT4_FROM_INT8 | FLOAT4_FROM_INT8 | FLOAT8_FROM_INT8
        | NUMERIC_FROM_INT8 | INT8_FROM_INT2 | INT4_FROM_INT2 | FLOAT4_FROM_INT2
        | FLOAT8_FROM_INT2 | NUMERIC_FROM_INT2 | INT8_FROM_INT4 | INT2_FROM_INT4
        | FLOAT4_FROM_INT4 | FLOAT8_FROM_INT4 | NUMERIC_FROM_INT4 | INT8_FROM_FLOAT4
        | INT2_FROM_FLOAT4 | INT4_FROM_FLOAT4 | FLOAT8_FROM_FLOAT4 | NUMERIC_FROM_FLOAT4
        | INT8_FROM_FLOAT8 | INT2_FROM_FLOAT8 | INT4_FROM_FLOAT8 | FLOAT4_FROM_FLOAT8
        | NUMERIC_FROM_FLOAT8 | INT8_FROM_NUMERIC | INT2_FROM_NUMERIC | INT4_FROM_NUMERIC
        | FLOAT4_FROM_NUMERIC | FLOAT8_FROM_NUMERIC | BOOL_FROM_INT4 | INT4_FROM_BOOL
        | OID_FROM_INT8 | INT8_FROM_OID | TEXT_FROM_BPCHAR | TEXT_FROM_CHAR | BPCHAR_FROM_CHAR
        | TEXT_FROM_NAME | BPCHAR_FROM_NAME | VARCHAR_FROM_NAME | CHAR_FROM_TEXT
        | NAME_FROM_TEXT | NAME_FROM_BPCHAR | NAME_FROM_VARCHAR | BYTEA_FROM_INT2
        | BYTEA_FROM_INT4 | BYTEA_FROM_INT8 | INT2_FROM_BYTEA | INT4_FROM_BYTEA
        | INT8_FROM_BYTEA | INT4_FROM_CHAR | CHAR_FROM_INT4 | TEXT_FROM_BOOL | BPCHAR_TYPMOD
        | VARCHAR_TYPMOD | NUMERIC_TYPMOD => Implementation::Convert,
        OCTET_LENGTH_BYTEA | OCTET_LENGTH_TEXT | OCTET_LENGTH_BPCHAR => Implementation::Octets,
        LOWER => Implementation::Lower,
        UPPER => Implementation::Upper,
        SUBSTR_TEXT_INT4_INT4
        | SUBSTR_TEXT_INT4
        | SUBSTRING_TEXT_INT4_INT4
        | SUBSTRING_TEXT_INT4 => Implementation::Substring,
        LENGTH_TEXT | LENGTH_BPCHAR | CHAR_LENGTH_BPCHAR | CHAR_LENGTH_TEXT | LENGTH_BYTEA => {
            Implementation::Length
        }
        ROUND_FLOAT8 | ROUND_NUMERIC_INT4 | ROUND_NUMERIC => Implementation::Round,
        TRUNC_FLOAT8 | TRUNC_NUMERIC_INT4 | TRUNC_NUMERIC => Implementation::Trunc,
        SIGN_NUMERIC | SIGN_FLOAT8 => Implementation::Sign,
        CEIL_NUMERIC | CEILING_NUMERIC | CEIL_FLOAT8 | CEILING_FLOAT8 => Implementation::Ceil,
        FLOOR_NUMERIC | FLOOR_FLOAT8 => Implementation::Floor,
        ABS_FLOAT4 | ABS_FLOAT8 | ABS_INT8 | ABS_INT4 | ABS_INT2 | ABS_NUMERIC => {
            Implementation::Abs
        }
        FLOAT4EQ | FLOAT8EQ | FLOAT48EQ | FLOAT84EQ | NUMERIC_EQ | BOOLEQ | BYTEAEQ | CHAREQ
        | NAMEEQ | INT8EQ | INT2EQ | INT4EQ | TEXTEQ | OIDEQ | BPCHAREQ | INT82EQ | INT84EQ
        | INT28EQ | INT24EQ | INT48EQ | INT42EQ => Implementation::Compare(Comparison::Eq),
        FLOAT4NE | FLOAT8NE | FLOAT48NE | FLOAT84NE | NUMERIC_NE | BOOLNE | BYTEANE | CHARNE
        | NAMENE | INT8NE | INT2NE | INT4NE | TEXTNE | OIDNE | BPCHARNE | INT82NE | INT84NE
        | INT28NE | INT24NE | INT48NE | INT42NE => Implementation::Compare(Comparison::Ne),
        FLOAT4LT | FLOAT8LT | FLOAT48LT | FLOAT84LT | NUMERIC_LT | BOOLLT | BYTEALT | CHARLT
        | NAMELT | INT8LT | INT2LT | INT4LT | TEXT_LT | OIDLT | BPCHARLT | INT82LT | INT84LT
        | INT28LT | INT24LT | INT48LT | INT42LT => Implementation::Compare(Comparison::Lt),
        FLOAT4GT | FLOAT8GT | FLOAT48GT | FLOAT84GT | NUMERIC_GT | BOOLGT | BYTEAGT | CHARGT
        | NAMEGT | INT8GT | INT2GT | INT4GT | TEXT_GT | OIDGT | BPCHARGT | INT82GT | INT84GT
        | INT28GT | INT24GT | INT48GT | INT42GT => Implementation::Compare(Comparison::Gt),
        FLOAT4LE | FLOAT8LE | FLOAT48LE | FLOAT84LE | NUMERIC_LE | BOOLLE | BYTEALE | CHARLE
        | NAMELE | INT8LE | INT2LE | INT4LE | TEXT_LE | OIDLE | BPCHARLE | INT82LE | INT84LE
        | INT28LE | INT24LE | INT48LE | INT42LE => Implementation::Compare(Comparison::Le),
        FLOAT4GE | FLOAT8GE | FLOAT48GE | FLOAT84GE | NUMERIC_GE | BOOLGE | BYTEAGE | CHARGE
        | NAMEGE | INT8GE | INT2GE | INT4GE | TEXT_GE | OIDGE | BPCHARGE | INT82GE | INT84GE
        | INT28GE | INT24GE | INT48GE | INT42GE => Implementation::Compare(Comparison::Ge),
        INT8MOD | INT2MOD | INT4MOD | NUMERIC_MOD => Implementation::Arithmetic(Arithmetic::Modulo),
        INT4MUL | INT2MUL | INT24MUL | INT42MUL | INT8MUL | INT84MUL | INT48MUL | INT82MUL
        | INT28MUL | FLOAT4MUL | FLOAT8MUL | FLOAT48MUL | FLOAT84MUL | NUMERIC_MUL => {
            Implementation::Arithmetic(Arithmetic::Multiply)
        }
        INT2DIV | INT4DIV | INT24DIV | INT42DIV | INT8DIV | INT84DIV | INT48DIV | INT82DIV
        | INT28DIV | FLOAT4DIV | FLOAT8DIV | FLOAT48DIV | FLOAT84DIV | NUMERIC_DIV => {
            Implementation::Arithmetic(Arithmetic::Divide)
        }
        INT2PL | INT4PL | INT24PL | INT42PL | INT8PL | INT84PL | INT48PL | INT82PL | INT28PL
        | FLOAT4PL | FLOAT8PL | FLOAT48PL | FLOAT84PL | NUMERIC_ADD => {
            Implementation::Arithmetic(Arithmetic::Add)
        }
        INT2MI | INT4MI | INT24MI | INT42MI | INT8MI | INT84MI | INT48MI | INT82MI | INT28MI
        | FLOAT4MI | FLOAT8MI | FLOAT48MI | FLOAT84MI | NUMERIC_SUB => {
            Implementation::Arithmetic(Arithmetic::Subtract)
        }
        TEXTCAT => Implementation::Concat,
        INT2UM | INT4UM | INT8UM | FLOAT4UM | FLOAT8UM | NUMERIC_UMINUS => Implementation::Negate,
        INT2UP | INT4UP | INT8UP | FLOAT4UP | FLOAT8UP | NUMERIC_UPLUS => Implementation::Identity,
        _ => return None,
    })
}

/// A transition or final function can have a valid catalog signature without
/// an executable kernel. In particular, INTERNAL describes several layouts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AggregateSupport {
    Transition(AggregateImplementation),
    NumericPolySum,
    Declaration,
}

#[deny(unreachable_patterns)]
pub fn aggregate_support(oid: Oid) -> Option<AggregateSupport> {
    use AggregateImplementation::*;
    use AggregateSupport::*;
    Some(match oid {
        INT8INC => Transition(IncrementRows),
        INT8INC_ANY => Transition(IncrementNonNull),
        INT8DEC => Transition(DecrementRows),
        INT8DEC_ANY => Transition(DecrementNonNull),
        INT2_SUM | INT4_SUM => Transition(IntegerSum),
        INT8_AVG_ACCUM => Transition(BigintSum),
        NUMERIC_POLY_SUM => NumericPolySum,
        INT2_AVG_ACCUM
        | INT4_AVG_ACCUM
        | INT2_AVG_ACCUM_INV
        | INT4_AVG_ACCUM_INV
        | INT2INT4_SUM
        | INT8_AVG_ACCUM_INV
        | INT8_AVG_COMBINE
        | INT8_AVG_SERIALIZE
        | INT8_AVG_DESERIALIZE
        | NUMERIC_AVG_ACCUM
        | NUMERIC_ACCUM_INV
        | NUMERIC_AVG_COMBINE
        | NUMERIC_AVG_SERIALIZE
        | NUMERIC_AVG_DESERIALIZE
        | NUMERIC_SUM => Declaration,
        _ => return None,
    })
}

impl AggregateSupport {
    pub fn requires_initial_value(self) -> bool {
        use AggregateImplementation::*;
        matches!(
            self,
            Self::Transition(IncrementRows | IncrementNonNull | DecrementRows | DecrementNonNull)
        )
    }

    /// Match the state representation as well as the SQL result type. Never
    /// treat an unregistered final function as an absent final function.
    pub fn resolve(
        self,
        state: Oid,
        final_function: Oid,
        result: Oid,
    ) -> Option<AggregateImplementation> {
        use AggregateImplementation::*;
        let Self::Transition(transition) = self else {
            return None;
        };
        match (transition, state, final_function, result) {
            (BigintSum, Oid::INTERNAL, function, Oid::NUMERIC)
                if aggregate_support(function) == Some(Self::NumericPolySum) =>
            {
                Some(BigintSum)
            }
            (
                IncrementRows | IncrementNonNull | DecrementRows | DecrementNonNull | IntegerSum,
                Oid::INT8,
                Oid::INVALID,
                Oid::INT8,
            ) => Some(transition),
            _ => None,
        }
    }
}
