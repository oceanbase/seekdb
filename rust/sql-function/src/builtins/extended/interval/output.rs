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

use pg_interval::Interval;
use std::fmt::Write;

fn seconds(micros: i128, pad: bool) -> String {
    let abs = micros.unsigned_abs();
    let mut text = if micros < 0 {
        "-".to_owned()
    } else {
        String::new()
    };
    let width = if pad { 2 } else { 1 };
    write!(text, "{:0width$}", abs / 1_000_000).unwrap();
    let fraction = abs % 1_000_000;
    if fraction != 0 {
        text.push_str(format!(".{fraction:06}").trim_end_matches('0'));
    }
    text
}

pub fn format(value: Interval, style: &str) -> String {
    if let Some(text) = super::infinity(&value) {
        return text.into();
    }
    let m = i128::from(value.months);
    let d = i128::from(value.days);
    let us = i128::from(value.microseconds);
    let h = us / 3_600_000_000;
    let minute = us / 60_000_000 % 60;
    let second = us % 60_000_000;
    let negative = m < 0 || d < 0 || us < 0;
    let positive = m > 0 || d > 0 || us > 0;
    if style == "sql_standard" {
        if !negative && !positive {
            return "0".into();
        }
        let mixed = (negative && positive) || (m != 0 && (d != 0 || us != 0));
        let mut out = String::new();
        if mixed || m != 0 {
            let sign = if m < 0 {
                "-"
            } else if mixed {
                "+"
            } else {
                ""
            };
            write!(out, "{sign}{}-{}", m.abs() / 12, m.abs() % 12).unwrap();
            if !mixed {
                return out;
            }
            out.push(' ');
        }
        if mixed {
            write!(out, "{d:+} ").unwrap();
        } else {
            if negative {
                out.push('-');
            }
            if d != 0 {
                write!(out, "{} ", d.abs()).unwrap();
            }
        }
        if mixed {
            out.push(if us < 0 { '-' } else { '+' });
        }
        write!(
            out,
            "{}:{:02}:{}",
            h.abs(),
            minute.abs(),
            seconds(second.abs(), true)
        )
        .unwrap();
        return out;
    }
    let units = [m / 12, m % 12, d, h, minute, second];
    if style == "iso_8601" {
        if !negative && !positive {
            return "PT0S".into();
        }
        let mut out = "P".to_owned();
        for (i, amount) in units.into_iter().enumerate() {
            if i == 3 && us != 0 {
                out.push('T');
            }
            if amount == 0 {
                continue;
            }
            if i == 5 {
                out.push_str(&seconds(amount, false));
            } else {
                write!(out, "{amount}").unwrap();
            }
            out.push(['Y', 'M', 'D', 'H', 'M', 'S'][i]);
        }
        return out;
    }
    if style == "postgres_verbose" {
        let Some(first) = units.into_iter().find(|n| *n != 0) else {
            return "@ 0".into();
        };
        let mut out = "@".to_owned();
        for (i, amount) in units.into_iter().enumerate() {
            if amount == 0 {
                continue;
            }
            let n = amount * first.signum();
            let label = ["year", "mon", "day", "hour", "min", "sec"][i];
            let number = if i == 5 {
                seconds(n, false)
            } else {
                n.to_string()
            };
            write!(out, " {number} {label}").unwrap();
            if n != if i == 5 { 1_000_000 } else { 1 } {
                out.push('s');
            }
        }
        if first < 0 {
            out.push_str(" ago");
        }
        return out;
    }
    super::render(value)
}
