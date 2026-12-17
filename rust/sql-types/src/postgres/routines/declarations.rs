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

//! PostgreSQL 19 arithmetic overloads without a local execution kernel.
//! Each entry supplies both the pg_operator row and its pg_proc signature.

use super::{Oid, ProcedureKind, Routine};

macro_rules! declarations {
    ($($operator:literal: $symbol:literal($($argument:ident),+) -> $result:ident,
        $procedure:literal, $name:ident $(, variadic $variadic:ident)?;)+) => {
        pub(super) const DECLARATIONS: &[(Oid, &str, Routine)] = &[$((
            Oid($operator), $symbol, Routine {
                kind: ProcedureKind::Function,
                variadic: routines!(@variadic $($variadic)?),
                operator: None,
                oid: Oid($procedure),
                name: stringify!($name),
                args: &[$(Oid::$argument),+],
                result: Oid::$result,
                implementation: None,
            },
        ),)+];
    };
}

declarations! {
    731: "+"(POINT, POINT) -> POINT, 1441, point_add;
    732: "-"(POINT, POINT) -> POINT, 1442, point_sub;
    733: "*"(POINT, POINT) -> POINT, 1443, point_mul;
    734: "/"(POINT, POINT) -> POINT, 1444, point_div;
    735: "+"(PATH, PATH) -> PATH, 1435, path_add;
    736: "+"(PATH, POINT) -> PATH, 1436, path_add_pt;
    737: "-"(PATH, POINT) -> PATH, 1437, path_sub_pt;
    738: "*"(PATH, POINT) -> PATH, 1438, path_mul_pt;
    739: "/"(PATH, POINT) -> PATH, 1439, path_div_pt;
    804: "+"(BOX, POINT) -> BOX, 1422, box_add;
    805: "-"(BOX, POINT) -> BOX, 1423, box_sub;
    806: "*"(BOX, POINT) -> BOX, 1424, box_mul;
    807: "/"(BOX, POINT) -> BOX, 1425, box_div;
    843: "*"(MONEY, FLOAT4) -> MONEY, 846, cash_mul_flt4;
    844: "/"(MONEY, FLOAT4) -> MONEY, 847, cash_div_flt4;
    845: "*"(FLOAT4, MONEY) -> MONEY, 848, flt4_mul_cash;
    906: "+"(MONEY, MONEY) -> MONEY, 894, cash_pl;
    907: "-"(MONEY, MONEY) -> MONEY, 895, cash_mi;
    908: "*"(MONEY, FLOAT8) -> MONEY, 896, cash_mul_flt8;
    909: "/"(MONEY, FLOAT8) -> MONEY, 897, cash_div_flt8;
    912: "*"(MONEY, INT4) -> MONEY, 864, cash_mul_int4;
    913: "/"(MONEY, INT4) -> MONEY, 865, cash_div_int4;
    914: "*"(MONEY, INT2) -> MONEY, 866, cash_mul_int2;
    915: "/"(MONEY, INT2) -> MONEY, 867, cash_div_int2;
    916: "*"(FLOAT8, MONEY) -> MONEY, 919, flt8_mul_cash;
    917: "*"(INT4, MONEY) -> MONEY, 862, int4_mul_cash;
    918: "*"(INT2, MONEY) -> MONEY, 863, int2_mul_cash;
    966: "+"(ACLITEM_ARRAY, ACLITEM) -> ACLITEM_ARRAY, 1035, aclinsert;
    967: "-"(ACLITEM_ARRAY, ACLITEM) -> ACLITEM_ARRAY, 1036, aclremove;
    1076: "+"(DATE, INTERVAL) -> TIMESTAMP, 2071, date_pl_interval;
    1077: "-"(DATE, INTERVAL) -> TIMESTAMP, 2072, date_mi_interval;
    1099: "-"(DATE, DATE) -> INT4, 1140, date_mi;
    1100: "+"(DATE, INT4) -> DATE, 1141, date_pli;
    1101: "-"(DATE, INT4) -> DATE, 1142, date_mii;
    1327: "+"(TIMESTAMP_WITH_TIME_ZONE, INTERVAL) -> TIMESTAMP_WITH_TIME_ZONE, 1189, timestamptz_pl_interval;
    1328: "-"(TIMESTAMP_WITH_TIME_ZONE, TIMESTAMP_WITH_TIME_ZONE) -> INTERVAL, 1188, timestamptz_mi;
    1329: "-"(TIMESTAMP_WITH_TIME_ZONE, INTERVAL) -> TIMESTAMP_WITH_TIME_ZONE, 1190, timestamptz_mi_interval;
    1336: "-"(INTERVAL) -> INTERVAL, 1168, interval_um;
    1337: "+"(INTERVAL, INTERVAL) -> INTERVAL, 1169, interval_pl;
    1338: "-"(INTERVAL, INTERVAL) -> INTERVAL, 1170, interval_mi;
    1360: "+"(DATE, TIME) -> TIMESTAMP, 1272, datetime_pl;
    1361: "+"(DATE, TIME_WITH_TIME_ZONE) -> TIMESTAMP_WITH_TIME_ZONE, 1297, datetimetz_pl;
    1363: "+"(TIME, DATE) -> TIMESTAMP, 1296, timedate_pl;
    1366: "+"(TIME_WITH_TIME_ZONE, DATE) -> TIMESTAMP_WITH_TIME_ZONE, 1298, timetzdate_pl;
    1399: "-"(TIME, TIME) -> INTERVAL, 1690, time_mi_time;
    1516: "+"(CIRCLE, POINT) -> CIRCLE, 1146, circle_add_pt;
    1517: "-"(CIRCLE, POINT) -> CIRCLE, 1147, circle_sub_pt;
    1518: "*"(CIRCLE, POINT) -> CIRCLE, 1148, circle_mul_pt;
    1519: "/"(CIRCLE, POINT) -> CIRCLE, 1149, circle_div_pt;
    1583: "*"(INTERVAL, FLOAT8) -> INTERVAL, 1618, interval_mul;
    1584: "*"(FLOAT8, INTERVAL) -> INTERVAL, 1624, mul_d_interval;
    1585: "/"(INTERVAL, FLOAT8) -> INTERVAL, 1326, interval_div;
    1800: "+"(TIME, INTERVAL) -> TIME, 1747, time_pl_interval;
    1801: "-"(TIME, INTERVAL) -> TIME, 1748, time_mi_interval;
    1802: "+"(TIME_WITH_TIME_ZONE, INTERVAL) -> TIME_WITH_TIME_ZONE, 1749, timetz_pl_interval;
    1803: "-"(TIME_WITH_TIME_ZONE, INTERVAL) -> TIME_WITH_TIME_ZONE, 1750, timetz_mi_interval;
    1849: "+"(INTERVAL, TIME) -> TIME, 1848, interval_pl_time;
    2066: "+"(TIMESTAMP, INTERVAL) -> TIMESTAMP, 2032, timestamp_pl_interval;
    2067: "-"(TIMESTAMP, TIMESTAMP) -> INTERVAL, 2031, timestamp_mi;
    2068: "-"(TIMESTAMP, INTERVAL) -> TIMESTAMP, 2033, timestamp_mi_interval;
    2551: "+"(INTERVAL, DATE) -> TIMESTAMP, 2546, interval_pl_date;
    2552: "+"(INTERVAL, TIME_WITH_TIME_ZONE) -> TIME_WITH_TIME_ZONE, 2547, interval_pl_timetz;
    2553: "+"(INTERVAL, TIMESTAMP) -> TIMESTAMP, 2548, interval_pl_timestamp;
    2554: "+"(INTERVAL, TIMESTAMP_WITH_TIME_ZONE) -> TIMESTAMP_WITH_TIME_ZONE, 2549, interval_pl_timestamptz;
    2555: "+"(INT4, DATE) -> DATE, 2550, integer_pl_date;
    2637: "+"(INET, INT8) -> INET, 2630, inetpl;
    2638: "+"(INT8, INET) -> INET, 2631, int8pl_inet;
    2639: "-"(INET, INT8) -> INET, 2632, inetmi_int8;
    2640: "-"(INET, INET) -> INT8, 2633, inetmi;
    3228: "-"(PG_LSN, PG_LSN) -> NUMERIC, 3237, pg_lsn_mi;
    3285: "-"(JSONB, TEXT) -> JSONB, 3302, jsonb_delete;
    3286: "-"(JSONB, INT4) -> JSONB, 3303, jsonb_delete;
    3346: "*"(MONEY, INT8) -> MONEY, 3344, cash_mul_int8;
    3347: "/"(MONEY, INT8) -> MONEY, 3345, cash_div_int8;
    3349: "*"(INT8, MONEY) -> MONEY, 3399, int8_mul_cash;
    3398: "-"(JSONB, TEXT_ARRAY) -> JSONB, 3343, jsonb_delete, variadic TEXT;
    3825: "/"(MONEY, MONEY) -> FLOAT8, 3822, cash_div_cash;
    3898: "+"(ANY_RANGE, ANY_RANGE) -> ANY_RANGE, 3867, range_union;
    3899: "-"(ANY_RANGE, ANY_RANGE) -> ANY_RANGE, 3869, range_minus;
    3900: "*"(ANY_RANGE, ANY_RANGE) -> ANY_RANGE, 3868, range_intersect;
    4392: "+"(ANY_MULTIRANGE, ANY_MULTIRANGE) -> ANY_MULTIRANGE, 4270, multirange_union;
    4393: "-"(ANY_MULTIRANGE, ANY_MULTIRANGE) -> ANY_MULTIRANGE, 4271, multirange_minus;
    4394: "*"(ANY_MULTIRANGE, ANY_MULTIRANGE) -> ANY_MULTIRANGE, 4272, multirange_intersect;
    5025: "+"(PG_LSN, NUMERIC) -> PG_LSN, 5022, pg_lsn_pli;
    5026: "+"(NUMERIC, PG_LSN) -> PG_LSN, 5023, numeric_pl_pg_lsn;
    5027: "-"(PG_LSN, NUMERIC) -> PG_LSN, 5024, pg_lsn_mii;
}
