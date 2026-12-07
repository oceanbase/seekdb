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

pub(crate) enum Stage {
    Functions,
    Operands { columns: bool, integer_result: bool },
}

pub(crate) enum Expression<'a> {
    Operator(&'a [u8]),
    Builtin { name: &'a [u8], implicit_cast: bool },
    Case,
    Aggregate,
    FullText,
    Query,
    Set,
    Alias,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Check {
    Accept,
    Disallowed,
    IntegerRequired,
    Unexpected,
    NoTimestamp,
    DateOrDateTime,
    TimeOrDateTime,
    Timestamp,
    NonCalendar,
    Extract,
}

#[derive(Clone, Copy)]
pub(crate) enum Operand {
    Date,
    DateTime,
    Time,
    Timestamp,
    Other,
}

pub(crate) fn check(stage: Stage, expression: Expression<'_>) -> Check {
    use Check::*;
    use Expression::*;

    match stage {
        Stage::Functions => match expression {
            Operator(
                b"=" | b"<=>" | b"<=" | b"<" | b">=" | b">" | b"<>" | b"is" | b"|" | b"&" | b"^"
                | b"~" | b"<<" | b">>" | b"/",
            ) => Disallowed,
            Operator(_) => Accept,
            Builtin {
                name: b"cast",
                implicit_cast: true,
            } => Accept,
            Builtin {
                name:
                    b"day" | b"dayofmonth" | b"dayofweek" | b"dayofyear" | b"datediff" | b"extract"
                    | b"hour" | b"microsecond" | b"minute" | b"month" | b"quarter" | b"second"
                    | b"time_to_sec" | b"to_days" | b"from_days" | b"to_seconds" | b"time_to_usec"
                    | b"unix_timestamp" | b"weekday" | b"year" | b"yearweek" | b"weekofyear"
                    | b"addr_to_part_id" | b"abs" | b"ceil" | b"ceiling" | b"floor",
                ..
            } => Accept,
            Builtin { .. } | Case | Aggregate | FullText => Disallowed,
            Query | Set | Alias => Unexpected,
        },
        Stage::Operands {
            columns,
            integer_result,
        } => match expression {
            Operator(_) if !columns && !integer_result => IntegerRequired,
            Operator(b"regexp") => Disallowed,
            Operator(_) => NoTimestamp,
            Builtin { name, .. } => match name {
                b"hour" | b"minute" | b"second" | b"time_to_sec" | b"microsecond" => TimeOrDateTime,
                b"datediff" | b"day" | b"to_days" | b"to_seconds" | b"dayofmonth" | b"month"
                | b"dayofyear" | b"weekofyear" | b"weekday" | b"yearweek" | b"year"
                | b"dayofweek" | b"week" | b"quarter" => DateOrDateTime,
                b"time_to_usec" | b"unix_timestamp" => Timestamp,
                b"from_days" => NonCalendar,
                b"extract" => Extract,
                _ => NoTimestamp,
            },
            Case | Aggregate | FullText | Query | Set | Alias => Unexpected,
        },
    }
}

pub(crate) fn accepts_operand(check: Check, operand: Operand, unit: &[u8]) -> bool {
    use Operand::*;

    match check {
        Check::NoTimestamp => !matches!(operand, Timestamp),
        Check::DateOrDateTime => matches!(operand, Date | DateTime),
        Check::TimeOrDateTime => matches!(operand, Time | DateTime),
        Check::Timestamp => matches!(operand, Timestamp),
        Check::NonCalendar => !matches!(operand, Date | DateTime | Time),
        Check::Extract => match unit {
            b"year" | b"year_month" | b"quarter" | b"month" | b"day" => {
                matches!(operand, Date | DateTime)
            }
            b"day_hour" | b"day_minute" | b"day_second" | b"day_microsecond" => {
                matches!(operand, DateTime)
            }
            b"hour"
            | b"hour_second"
            | b"hour_minute"
            | b"minute"
            | b"minute_second"
            | b"second"
            | b"microsecond"
            | b"hour_microsecond"
            | b"minute_microsecond"
            | b"second_microsecond" => matches!(operand, Time | DateTime),
            // WEEK depends on the session's default_week_format.
            _ => false,
        },
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_operator_result_before_regexp_restriction() {
        let scalar = Stage::Operands {
            columns: false,
            integer_result: false,
        };
        let columns = Stage::Operands {
            columns: true,
            integer_result: false,
        };
        assert_eq!(
            check(scalar, Expression::Operator(b"regexp")),
            Check::IntegerRequired
        );
        assert_eq!(
            check(columns, Expression::Operator(b"regexp")),
            Check::Disallowed
        );
    }

    #[test]
    fn keeps_extract_units_independent_of_the_session() {
        assert!(accepts_operand(Check::Extract, Operand::Date, b"day"));
        assert!(!accepts_operand(Check::Extract, Operand::Date, b"hour"));
        assert!(accepts_operand(Check::Extract, Operand::Time, b"hour"));
        assert!(accepts_operand(
            Check::Extract,
            Operand::DateTime,
            b"day_hour"
        ));
        assert!(!accepts_operand(Check::Extract, Operand::DateTime, b"week"));
    }
}
