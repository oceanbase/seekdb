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

pub(crate) mod aggregate;
mod integer_state;
pub(crate) use integer_state::{integer_step, integer_state};
mod moments;
pub use moments::Moments;
pub(crate) use moments::statistics;
pub(crate) mod cast;
pub(crate) mod literal;
mod interval_input;
pub(crate) mod timestamp_ops;
pub(crate) use timestamp_ops::{age, date_bin, isfinite_timestamp, timestamp_difference};
mod calendar;
pub(crate) use calendar::{date_difference, date_isfinite, extract_calendar, make_date, make_time, make_timestamp};
mod clock;
pub(crate) mod range_bound;
pub(crate) mod ranges;
pub(crate) use ranges::range_op;
pub(crate) mod timestamp_input;
mod float;
mod float_math;
pub(crate) use clock::{clock_add, clock_difference, clock_subtract, clock_zone, extract_clock, interval_zone};
pub(crate) mod comparison;
mod record;
pub(crate) use record::record_send;
mod temporal_format;
pub(crate) use temporal_format::format_temporal;
mod date_mask;
pub(crate) use date_mask::{to_date, to_timestamp};
pub(crate) mod encoding;
pub(crate) use encoding::{convert_from, convert_to};
mod uuid;
pub(crate) use uuid::{uuid_timestamp, uuid_v7, uuid_version};
mod xml;
pub(crate) use xml::{xmlconcat2, xml_is_document};
mod geometry;
mod lsn;
pub(crate) use lsn::lsn_arithmetic;
pub(crate) mod bits;
pub(crate) use bits::bit_operation;
mod mac;
mod money;
pub(crate) use money::{cash, cash_words};
pub(crate) use mac::mac_operation;
mod number_format;
pub(crate) use number_format::{format_integer, format_number, parse_number};
pub(crate) use geometry::*;
pub(crate) mod numeric;
mod arrays;
pub(crate) use arrays::*;
mod postgres;
mod random;
pub(crate) use random::{random, random_normal, setseed};
pub(crate) mod like;
pub(crate) use like::{like_escape, text_like};
pub(crate) mod regexp;
pub(crate) use regexp::{regexp_like, regexp_count, regexp_search, replace_at, split_array, similar_substring, similar_to_escape};
mod statistics;
mod string;
mod system;
pub(crate) use postgres::*;

pub(crate) use cast::convert;
pub use comparison::record_image_order;
pub(crate) use comparison::*;
pub(crate) use float_math::float_math;
pub(crate) use numeric::*;
pub use record::record_mismatch;
pub(crate) use string::*;
pub(crate) use system::*;

mod search;
pub(crate) use search::{document_vector, headline};
pub(crate) mod extended;
pub(crate) use extended::*;
pub(crate) mod jsonpath;
pub(crate) use jsonpath::jsonb_path;
