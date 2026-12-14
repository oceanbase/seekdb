// Copyright (c) 2025 OceanBase.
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

use std::env;
use std::fmt::Write;
use std::fs;
use std::net::IpAddr;
use std::path::PathBuf;

use serde::{de::DeserializeOwned, Deserialize};
use serde_yaml_ng::Value;
use sql_decimal::Decimal;
use sql_types::{CharacterSet, TextCollation};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Boolean,
    Charset,
    Collation,
    Signed,
    Unsigned,
    Capacity,
    Duration,
    Decimal,
    Enum,
    Address,
    Isolation,
    Text,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Scope {
    Global,
    Session,
    GlobalAndSession,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Access {
    #[default]
    ReadWrite,
    ReadOnly,
    StartupOnly,
    SessionReadOnly,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: String,
    #[serde(rename = "type")]
    kind: Kind,
    scope: Scope,
    default: Value,
    #[serde(default)]
    access: Access,
    #[serde(default)]
    restart: bool,
    #[serde(default)]
    nullable: bool,
    min: Option<Value>,
    max: Option<Value>,
    max_bytes: Option<usize>,
    choices: Option<Vec<String>>,
    #[serde(rename = "description")]
    _description: Option<String>,
}

fn read<T: DeserializeOwned>(value: &Value, field: &str) -> Result<T, String> {
    serde_yaml_ng::from_value(value.clone()).map_err(|error| format!("{field}: {error}"))
}

impl Entry {
    fn bounds<T: DeserializeOwned + Ord>(&self, min: T, max: T) -> Result<(T, T), String> {
        let min = match &self.min {
            Some(value) => read(value, "min")?,
            None => min,
        };
        let max = match &self.max {
            Some(value) => read(value, "max")?,
            None => max,
        };
        if min > max {
            return Err("min must be at most max".to_owned());
        }
        Ok((min, max))
    }

    fn generate(&self) -> Result<(String, String), String> {
        if !matches!(
            self.kind,
            Kind::Signed | Kind::Unsigned | Kind::Capacity | Kind::Duration | Kind::Decimal
        ) && (self.min.is_some() || self.max.is_some())
        {
            return Err("min and max require a numeric type".to_owned());
        }
        if self.max_bytes.is_some() && !matches!(self.kind, Kind::Text) {
            return Err("max_bytes requires a text type".to_owned());
        }
        if self.choices.is_some() && !matches!(self.kind, Kind::Enum) {
            return Err("choices requires an enum type".to_owned());
        }
        let default = &self.default;
        let definition = match self.kind {
            Kind::Boolean => (
                "Kind::Bool".to_owned(),
                format!("Value::Bool({})", read::<bool>(default, "default")?),
            ),
            // The national character set uses zero to denote no override.
            Kind::Charset if default.as_u64() == Some(0) => (
                "Kind::Charset { allow_zero: true }".to_owned(),
                "Value::Signed(0)".to_owned(),
            ),
            Kind::Charset => {
                let name = read::<String>(default, "default")?;
                let charset = CharacterSet::from_sql_name(name.as_bytes())
                    .ok_or_else(|| format!("unknown character set {name}"))?;
                (
                    "Kind::Charset { allow_zero: false }".to_owned(),
                    format!("Value::Charset(CharacterSet::{charset:?})"),
                )
            }
            Kind::Collation => {
                let name = read::<String>(default, "default")?;
                let rule = TextCollation::from_catalog_name(name.as_bytes())
                    .ok_or_else(|| format!("unknown collation {name}"))?;
                (
                    "Kind::Collation".to_owned(),
                    format!("Value::Collation(TextCollation::{rule:?})"),
                )
            }
            Kind::Signed => {
                let (min, max) = self.bounds(i64::MIN, i64::MAX)?;
                let value = read::<i64>(default, "default")?;
                (
                    format!("Kind::Signed {{ min: {min}, max: {max} }}"),
                    format!("Value::Signed({value})"),
                )
            }
            Kind::Unsigned | Kind::Capacity | Kind::Duration => {
                let (min, max) = self.bounds(0_u64, u64::MAX)?;
                let value = read::<u64>(default, "default")?;
                let (kind, variant) = match self.kind {
                    Kind::Unsigned => ("Integer", "Integer"),
                    Kind::Capacity => ("Capacity", "Integer"),
                    Kind::Duration => ("Duration", "DurationMicros"),
                    _ => unreachable!(),
                };
                (
                    format!("Kind::{kind} {{ min: {min}, max: {max} }}"),
                    format!("Value::{variant}({value})"),
                )
            }
            Kind::Decimal => {
                let decimal = |input: &Value, field| {
                    let text = read::<String>(input, field)?;
                    let value = Decimal::from_sql_text(text.as_bytes())
                        .map_err(|error| format!("{field}: {error:?}"))?;
                    Ok::<_, String>((text, value))
                };
                let minimum = self
                    .min
                    .as_ref()
                    .map(|value| decimal(value, "min"))
                    .transpose()?;
                let maximum = self
                    .max
                    .as_ref()
                    .map(|value| decimal(value, "max"))
                    .transpose()?;
                if let (Some((_, min)), Some((_, max))) = (&minimum, &maximum) {
                    if min.compare(max).is_gt() {
                        return Err("min must be at most max".to_owned());
                    }
                }
                let min = minimum.as_ref().map(|(text, _)| text.as_str());
                let max = maximum.as_ref().map(|(text, _)| text.as_str());
                let (value, _) = decimal(default, "default")?;
                (
                    format!("Kind::Decimal {{ min: {min:?}, max: {max:?} }}"),
                    format!("Value::Decimal(Cow::Borrowed({value:?}))"),
                )
            }
            Kind::Enum => {
                let choices = self.choices.as_deref().ok_or("enum requires choices")?;
                let value = read::<String>(default, "default")?;
                if !choices.contains(&value) {
                    return Err("default must be listed in choices".to_owned());
                }
                (
                    format!("Kind::Enum(&{choices:?})"),
                    format!("Value::Text(Cow::Borrowed({value:?}))"),
                )
            }
            Kind::Address => {
                let address = read::<String>(default, "default")?
                    .parse::<IpAddr>()
                    .map_err(|error| format!("default: {error}"))?;
                let address = match address {
                    IpAddr::V4(ip) => format!(
                        "IpAddr::V4(std::net::Ipv4Addr::from_bits({}))",
                        u32::from(ip)
                    ),
                    IpAddr::V6(ip) => format!(
                        "IpAddr::V6(std::net::Ipv6Addr::from_bits({}))",
                        u128::from(ip)
                    ),
                };
                (
                    "Kind::Address".to_owned(),
                    format!("Value::Address({address})"),
                )
            }
            Kind::Isolation => {
                let value = read::<String>(default, "default")?;
                let isolation = match value.as_str() {
                    "READ-COMMITTED" => "ReadCommitted",
                    "REPEATABLE-READ" => "RepeatableRead",
                    _ => return Err("unsupported isolation level".to_owned()),
                };
                (
                    "Kind::Isolation".to_owned(),
                    format!("Value::Isolation(Isolation::{isolation})"),
                )
            }
            Kind::Text => {
                let max_bytes = self.max_bytes.unwrap_or(65_535);
                let value = read::<String>(default, "default")?;
                if value.len() > max_bytes {
                    return Err("default exceeds max_bytes".to_owned());
                }
                (
                    format!("Kind::Text {{ max_bytes: {max_bytes} }}"),
                    format!("Value::Text(Cow::Borrowed({value:?}))"),
                )
            }
        };
        Ok(definition)
    }
}

fn main() {
    println!("cargo:rerun-if-changed=variables.yaml");
    let yaml = include_str!("variables.yaml");
    let mut entries: Vec<Entry> = serde_yaml_ng::from_str(yaml).expect("parse variables.yaml");
    entries.sort_unstable_by(|left, right| left.name.cmp(&right.name));
    for pair in entries.windows(2) {
        assert_ne!(pair[0].name, pair[1].name, "duplicate variable");
    }
    let mut output = String::from("const CATALOG: &[Definition] = &[\n");
    for entry in entries {
        let Entry {
            ref name,
            ref scope,
            ref access,
            restart,
            nullable,
            ..
        } = entry;
        assert!(
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'),
            "invalid variable name {name:?}"
        );
        assert!(
            !matches!(scope, Scope::Session) || !restart,
            "{name}: session variables take effect within the connection"
        );
        let (kind, default) = entry
            .generate()
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        writeln!(output,
            "    Definition {{ key: Key({name:?}), kind: {kind}, default: {default}, scope: Scope::{scope:?}, access: Access::{access:?}, allows_null: {nullable}, restart: {restart} }},"
        ).unwrap();
    }
    output.push_str("];\n");
    let directory = PathBuf::from(env::var_os("OUT_DIR").expect("build output directory"));
    fs::write(directory.join("variable_catalog.rs"), output).expect("write variable catalog");
}
