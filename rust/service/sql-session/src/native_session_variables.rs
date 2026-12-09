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

use std::time::Duration;

use row_data::{Error as RowError, TimestampTimeZone};
use sql_engine::{CompileSettings, SqlMode, SessionValue, VariableAssignment, VariableProjection, VariableValue};
use sql_types::{CharacterSet, TextCollation};
use table_access::{catalog::committed_schema_version, read_transaction, CatalogTable, Error, ReadStatement};

use catalog_metadata::revision::{Revision, StoredValue};
use crate::native_bridge::ffi::{
    NativeColumnType, NativePointColumn, NativeTextCell, NativeTextColumn, NativeTextResult,
    NativeTextRow,
};

pub const MYSQL_COMPATIBILITY_VERSION: &[u8] = b"5.7.25";

#[derive(Clone, Copy)]
pub(crate) struct SessionVariables {
    pub(crate) autocommit: bool,
    query_timeout_us: i64,
    transaction_timeout_us: i64,
    lock_timeout_us: i64,
    compile: CompileSettings,
    pub(crate) result_charset: Option<CharacterSet>,
    pub(crate) time_zone: FixedTimeZone,
}

#[derive(Clone, Copy)]
pub(crate) struct FixedTimeZone(i32);

impl FixedTimeZone {
    fn parse(name: &[u8]) -> Option<Self> {
        let (sign, clock) = match name.split_first()? {
            (b'+', clock) => (1, clock),
            (b'-', clock) => (-1, clock),
            _ => return None,
        };
        let clock = std::str::from_utf8(clock).ok()?;
        let (hour, minute) = clock.split_once(':')?;
        if !hour.bytes().chain(minute.bytes()).all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let hour = hour.parse::<i32>().ok()?;
        let minute = minute.parse::<i32>().ok()?;
        if hour > 13 || minute >= 60 {
            return None;
        }
        let offset = sign * (hour * 60 + minute);
        (-779..=780).contains(&offset).then_some(Self(offset * 60))
    }

    fn sql_name(self) -> Vec<u8> {
        let sign = if self.0 < 0 { '-' } else { '+' };
        let minutes = self.0.unsigned_abs() / 60;
        format!("{sign}{:02}:{:02}", minutes / 60, minutes % 60).into_bytes()
    }
}

impl TimestampTimeZone for FixedTimeZone {
    fn offset_at_utc(&self, _: i64) -> Result<i32, RowError> { Ok(self.0) }

    fn offset_at_local(&self, _: i64) -> Result<i32, RowError> { Ok(self.0) }
}

/// The immutable defaults shared by the MySQL greeting and new sessions.
#[derive(Clone, Copy, Default)]
pub struct SessionDefaults(SessionVariables);

impl SessionDefaults {
    pub fn autocommit(self) -> bool {
        self.0.autocommit
    }

    pub(crate) fn variables(self) -> SessionVariables {
        self.0
    }
}

/// Per-launch overrides for the variables the native SQL service owns.
#[derive(Default)]
pub struct SessionOverrides {
    autocommit: Option<i64>,
    query_timeout: Option<i64>,
    transaction_timeout: Option<i64>,
    lock_timeout: Option<i64>,
}

impl SessionOverrides {
    pub fn set(&mut self, name: &str, value: &str) -> Result<bool, String> {
        let Ok(variable) = Variable::named(name.as_bytes()) else {
            return Ok(false);
        };
        let value = variable
            .parse_text(value)
            .map_err(|_| format!("invalid value for --variable {name}"))?;
        let slot = match variable {
            Variable::Autocommit => &mut self.autocommit,
            Variable::QueryTimeout => &mut self.query_timeout,
            Variable::TransactionTimeout => &mut self.transaction_timeout,
            Variable::LockTimeout => &mut self.lock_timeout,
        };
        *slot = Some(value);
        Ok(true)
    }

    pub fn load(self) -> Result<SessionDefaults, Error> {
        read_transaction(|statement| {
            let version = committed_schema_version(statement)?;
            let mut variables = SessionVariables::default();
            for (variable, name, override_value) in [
                (Variable::Autocommit, &b"autocommit"[..], self.autocommit),
                (Variable::QueryTimeout, &b"ob_query_timeout"[..], self.query_timeout),
                (Variable::TransactionTimeout, &b"ob_trx_timeout"[..], self.transaction_timeout),
                (Variable::LockTimeout, &b"ob_trx_lock_timeout"[..], self.lock_timeout),
            ] {
                let value = match override_value {
                    Some(value) => value,
                    None => {
                        match system_variable_at(statement, version, name, |value| {
                            std::str::from_utf8(value).ok()
                                .and_then(|value| variable.parse_text(value).ok())
                        })? {
                            Some(StoredValue::Value(value)) => value,
                            Some(StoredValue::Invalid) => return Err(Error::Unexpected),
                            None | Some(StoredValue::Deleted) => variable.read(variables),
                        }
                    }
                };
                variable.write(&mut variables, value);
            }
            Ok(SessionDefaults(variables))
        })
    }
}

impl Default for SessionVariables {
    fn default() -> Self {
        Self {
            autocommit: true,
            query_timeout_us: 10_000_000,
            transaction_timeout_us: 86_400_000_000,
            lock_timeout_us: -1,
            compile: CompileSettings::default(),
            result_charset: Some(CharacterSet::Utf8mb4),
            time_zone: FixedTimeZone(8 * 3600),
        }
    }
}

#[derive(Clone, Copy)]
enum Variable {
    Autocommit,
    QueryTimeout,
    TransactionTimeout,
    LockTimeout,
}

impl Variable {
    fn named(name: &[u8]) -> Result<Self, VariableError> {
        if name.eq_ignore_ascii_case(b"autocommit") {
            Ok(Self::Autocommit)
        } else if name.eq_ignore_ascii_case(b"ob_query_timeout") {
            Ok(Self::QueryTimeout)
        } else if name.eq_ignore_ascii_case(b"ob_trx_timeout") {
            Ok(Self::TransactionTimeout)
        } else if name.eq_ignore_ascii_case(b"ob_trx_lock_timeout") {
            Ok(Self::LockTimeout)
        } else {
            Err(VariableError::Unknown)
        }
    }

    fn read(self, session: SessionVariables) -> i64 {
        match self {
            Self::Autocommit => i64::from(session.autocommit),
            Self::QueryTimeout => session.query_timeout_us,
            Self::TransactionTimeout => session.transaction_timeout_us,
            Self::LockTimeout => session.lock_timeout_us,
        }
    }

    fn parse_value(self, value: VariableValue<'_>, defaults: SessionDefaults) -> Result<i64, VariableError> {
        let integer = match value {
            VariableValue::Default => return Ok(self.read(defaults.variables())),
            VariableValue::Integer(value) => i64::try_from(value).map_err(|_| VariableError::Invalid)?,
            VariableValue::Text(text) if matches!(self, Self::Autocommit) => match text {
                name if name.eq_ignore_ascii_case(b"on") || name == b"1" => 1,
                name if name.eq_ignore_ascii_case(b"off") || name == b"0" => 0,
                _ => return Err(VariableError::Invalid),
            },
            _ => return Err(VariableError::Invalid),
        };
        self.check_value(integer)
    }

    fn parse_text(self, value: &str) -> Result<i64, VariableError> {
        if matches!(self, Self::Autocommit) {
            if value.eq_ignore_ascii_case("on") {
                return Ok(1);
            }
            if value.eq_ignore_ascii_case("off") {
                return Ok(0);
            }
        }
        self.check_value(value.parse().map_err(|_| VariableError::Invalid)?)
    }

    fn check_value(self, integer: i64) -> Result<i64, VariableError> {
        match self {
            Self::Autocommit if matches!(integer, 0 | 1) => Ok(integer),
            Self::QueryTimeout | Self::TransactionTimeout if integer > 0 => Ok(integer),
            Self::LockTimeout => Ok(integer),
            _ => Err(VariableError::Invalid),
        }
    }

    fn write(self, variables: &mut SessionVariables, value: i64) {
        match self {
            Self::Autocommit => variables.autocommit = value != 0,
            Self::QueryTimeout => variables.query_timeout_us = value,
            Self::TransactionTimeout => variables.transaction_timeout_us = value,
            Self::LockTimeout => variables.lock_timeout_us = value,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum VariableError {
    Unsupported,
    Unknown,
    Invalid,
    Engine(i32),
}

impl SessionVariables {
    pub(crate) fn compile_settings(self) -> CompileSettings {
        self.compile
    }

    pub(crate) fn set_names(&mut self, charset: &[u8], collation: Option<&[u8]>) -> Result<(), VariableError> {
        let charset = CharacterSet::from_sql_name(charset).ok_or(VariableError::Engine(-5142))?;
        let collation = match collation {
            Some(name) => {
                let collation = parse_collation(name)?;
                if collation.is_some() != (charset == CharacterSet::Utf8mb4) {
                    return Err(VariableError::Engine(-5144));
                }
                collation
            }
            None => charset.default_collation(),
        };
        self.compile.client_charset = charset;
        self.compile.connection_collation = collation;
        self.result_charset = Some(charset);
        Ok(())
    }

    fn connection_charset(self) -> CharacterSet {
        if self.compile.connection_collation.is_some() { CharacterSet::Utf8mb4 } else { CharacterSet::Binary }
    }

    pub(crate) fn transaction_timeout(self) -> Duration {
        Duration::from_micros(self.transaction_timeout_us as u64)
    }

    pub(crate) fn lock_timeout(self) -> Option<Duration> {
        u64::try_from(self.lock_timeout_us).ok().map(Duration::from_micros)
    }

    pub(crate) fn timeout(self, transport_limit_us: u64, hint_us: Option<u64>) -> Duration {
        Duration::from_micros(hint_us.unwrap_or(self.query_timeout_us as u64).min(transport_limit_us))
    }

    pub(crate) fn change(self, assignment: VariableAssignment<'_>, defaults: SessionDefaults) -> Result<Self, VariableError> {
        if assignment.name.eq_ignore_ascii_case(b"character_set_client") {
            let mut next = self;
            next.compile.client_charset = parse_charset(assignment.value, defaults.variables().compile.client_charset)?;
            return Ok(next);
        }
        if assignment.name.eq_ignore_ascii_case(b"character_set_connection") {
            let mut next = self;
            next.compile.connection_collation = match assignment.value {
                VariableValue::Default => defaults.variables().compile.connection_collation,
                value => parse_charset(value, defaults.variables().connection_charset())?.default_collation(),
            };
            return Ok(next);
        }
        if assignment.name.eq_ignore_ascii_case(b"character_set_results") {
            let mut next = self;
            next.result_charset = match assignment.value {
                VariableValue::Default => defaults.variables().result_charset,
                VariableValue::Null => None,
                value => Some(parse_charset(value, CharacterSet::Utf8mb4)?),
            };
            return Ok(next);
        }
        if assignment.name.eq_ignore_ascii_case(b"time_zone") {
            let mut next = self;
            next.time_zone = match assignment.value {
                VariableValue::Default => defaults.variables().time_zone,
                VariableValue::Text(name) => FixedTimeZone::parse(name).ok_or(VariableError::Engine(-5192))?,
                _ => return Err(VariableError::Invalid),
            };
            return Ok(next);
        }
        if assignment.name.eq_ignore_ascii_case(b"sql_mode") {
            let mode = match assignment.value {
                VariableValue::Default => Ok(defaults.variables().compile.sql_mode),
                VariableValue::Text(text) => SqlMode::parse(text),
                VariableValue::Integer(bits) => SqlMode::from_bits(u64::try_from(bits).map_err(|_| VariableError::Invalid)?),
                VariableValue::Invalid | VariableValue::Null => return Err(VariableError::Invalid),
            }.map_err(|_| VariableError::Invalid)?;
            let mut next = self;
            next.compile.sql_mode = mode;
            return Ok(next);
        }
        if assignment.name.eq_ignore_ascii_case(b"collation_connection") {
            let mut next = self;
            next.compile.connection_collation = match assignment.value {
                VariableValue::Default => defaults.variables().compile.connection_collation,
                VariableValue::Text(name) => parse_collation(name)?,
                _ => return Err(VariableError::Invalid),
            };
            return Ok(next);
        }
        let variable = Variable::named(assignment.name)?;
        let value = variable.parse_value(assignment.value, defaults)?;
        let mut next = self;
        variable.write(&mut next, value);
        Ok(next)
    }

    pub(crate) fn project(
        self,
        projections: Vec<VariableProjection<'_>>,
        has_row: Option<bool>,
        mysql_port: impl Fn() -> u16,
    ) -> Result<NativeTextResult, VariableError> {
        let has_row = has_row.ok_or(VariableError::Unsupported)?;
        let mut out = NativeTextResult::default();
        let mut row = NativeTextRow {
            cells: Vec::with_capacity(projections.len()),
        };
        for projection in projections {
            let value = projection.value.ok_or(VariableError::Unsupported)?;
            let is_null = matches!(value, SessionValue::Variable(name)
                if name.eq_ignore_ascii_case(b"character_set_results") && self.result_charset.is_none());
            let (bytes, mut kind, size) = match value {
                SessionValue::MysqlPort => integer_result(i64::from(mysql_port())),
                SessionValue::Variable(name) if name.eq_ignore_ascii_case(b"sql_mode") =>
                    text_result(self.compile.sql_mode.sql_names().into_bytes()),
                SessionValue::Variable(name) if name.eq_ignore_ascii_case(b"collation_connection") =>
                    text_result(self.compile.connection_collation.map_or("binary", TextCollation::sql_name).as_bytes().to_vec()),
                SessionValue::Variable(name) if name.eq_ignore_ascii_case(b"character_set_client") =>
                    text_result(self.compile.client_charset.sql_name().as_bytes().to_vec()),
                SessionValue::Variable(name) if name.eq_ignore_ascii_case(b"character_set_connection") =>
                    text_result(self.connection_charset().sql_name().as_bytes().to_vec()),
                SessionValue::Variable(name) if name.eq_ignore_ascii_case(b"character_set_results") =>
                    text_result(self.result_charset.map_or_else(Vec::new, |charset| charset.sql_name().as_bytes().to_vec())),
                SessionValue::Variable(name) if name.eq_ignore_ascii_case(b"time_zone") =>
                    text_result(self.time_zone.sql_name()),
                SessionValue::Variable(name) => integer_result(Variable::named(name)?.read(self)),
                SessionValue::Version => text_result(MYSQL_COMPATIBILITY_VERSION.to_vec()),
                SessionValue::VersionComment => text_result(version_comment()?),
            };
            if kind == NativeColumnType::Utf8mb4GeneralCi && self.connection_charset() == CharacterSet::Binary {
                kind = NativeColumnType::Varbinary;
            }
            let name = projection.name.ok_or(VariableError::Invalid)?;
            out.columns.push(NativeTextColumn {
                field: NativePointColumn {
                    database: Vec::new(),
                    table: Vec::new(),
                    original_table: Vec::new(),
                    name: name.to_vec(),
                    original_name: Vec::new(),
                    size,
                    nullable: is_null,
                },
                kind,
                is_unsigned: false, collation: 0, decimals: 0,
            });
            row.cells.push(NativeTextCell {
                bytes,
                is_null,
            });
        }
        if has_row { out.rows.push(row); }
        Ok(out)
    }
}

fn parse_charset(value: VariableValue<'_>, default: CharacterSet) -> Result<CharacterSet, VariableError> {
    match value {
        VariableValue::Default => Ok(default),
        VariableValue::Text(name) => CharacterSet::from_sql_name(name).ok_or(VariableError::Engine(-5142)),
        _ => Err(VariableError::Invalid),
    }
}

fn parse_collation(name: &[u8]) -> Result<Option<TextCollation>, VariableError> {
    if name.eq_ignore_ascii_case(b"binary") {
        Ok(None)
    } else {
        TextCollation::from_sql_name(name).map(Some).ok_or(VariableError::Engine(-5143))
    }
}

fn integer_result(value: i64) -> (Vec<u8>, NativeColumnType, u32) {
    (value.to_string().into_bytes(), NativeColumnType::Signed64, 20)
}

fn text_result(value: Vec<u8>) -> (Vec<u8>, NativeColumnType, u32) {
    let size = u32::try_from(value.len()).unwrap_or(u32::MAX);
    (value, NativeColumnType::Utf8mb4GeneralCi, size)
}

fn version_comment() -> Result<Vec<u8>, VariableError> {
    read_transaction(|statement| {
        let version = committed_schema_version(statement)?;
        match system_variable_at(statement, version, b"version_comment", |value| Some(value.to_vec()))? {
            Some(StoredValue::Value(value)) => Ok(value),
            _ => Err(Error::Unexpected),
        }
    })
    .map_err(|error| VariableError::Engine(error.code()))
}

pub(crate) fn system_variable_at<T>(
    statement: &ReadStatement<'_>,
    version: i64,
    name: &[u8],
    decode: impl Fn(&[u8]) -> Option<T>,
) -> Result<Option<StoredValue<T>>, Error> {
    let mut visible = Revision::default();
    statement.scan_text_prefix(
        CatalogTable::SystemVariableHistory,
        name,
        &["name", "schema_version", "is_deleted", "value"],
        |row| {
            let stored_name = row.bytes(0)?.ok_or(Error::NullValue)?;
            let revision = row.integer(1)?.ok_or(Error::NullValue)?;
            if !stored_name.eq_ignore_ascii_case(name) || revision < 0 || revision > version {
                return Ok(());
            }
            let deleted = row.integer(2)?.ok_or(Error::NullValue)? != 0;
            let value = row.bytes(3)?;
            visible.observe(revision, || {
                if deleted {
                    StoredValue::Deleted
                } else {
                    value.and_then(&decode).map_or(StoredValue::Invalid, StoredValue::Value)
                }
            });
            Ok(())
        },
    )?;
    Ok(visible.value())
}
