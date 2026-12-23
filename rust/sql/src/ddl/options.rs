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

use catalog::RelationOption;
use parser::Node;
use sql_error::{Diagnostic, SqlState};

fn invalid(message: String) -> error::Error {
    Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE, message).into()
}

enum Parameter {
    Boolean,
    Integer(i32, i32),
    Real(f64),
    Cleanup,
    ViewCheck,
}

fn parameter(name: &str) -> error::Result<Parameter> {
    use Parameter::*;
    Ok(match name {
        "autovacuum_enabled" | "vacuum_truncate" | "user_catalog_table" | "oids" => Boolean,
        "vacuum_index_cleanup" => Cleanup,
        "fillfactor" => Integer(10, 100),
        "parallel_workers" => Integer(0, 1024),
        "autovacuum_parallel_workers" => Integer(-1, 1024),
        "toast_tuple_target" => Integer(128, 8160),
        "autovacuum_vacuum_threshold" | "autovacuum_analyze_threshold" => Integer(0, i32::MAX),
        "autovacuum_vacuum_max_threshold"
        | "autovacuum_vacuum_insert_threshold"
        | "log_autovacuum_min_duration"
        | "log_autoanalyze_min_duration" => Integer(-1, i32::MAX),
        "autovacuum_vacuum_cost_limit" => Integer(1, 10000),
        "autovacuum_freeze_min_age" | "autovacuum_multixact_freeze_min_age" => {
            Integer(0, 1_000_000_000)
        }
        "autovacuum_freeze_max_age" => Integer(100_000, 2_000_000_000),
        "autovacuum_multixact_freeze_max_age" => Integer(10_000, 2_000_000_000),
        "autovacuum_freeze_table_age" | "autovacuum_multixact_freeze_table_age" => {
            Integer(0, 2_000_000_000)
        }
        "autovacuum_vacuum_scale_factor"
        | "autovacuum_vacuum_insert_scale_factor"
        | "autovacuum_analyze_scale_factor"
        | "autovacuum_vacuum_cost_delay" => Real(100.0),
        "vacuum_max_eager_freeze_failure_rate" => Real(1.0),
        _ => return Err(invalid(format!("unrecognized parameter \"{name}\""))),
    })
}

fn validate(name: &str, value: &str, kind: Parameter) -> error::Result<()> {
    let valid = match kind {
        Parameter::Integer(min, max) => {
            value.parse::<i32>().is_ok_and(|n| (min..=max).contains(&n))
        }
        Parameter::Real(max) => value.parse::<f64>().is_ok_and(|n| (0.0..=max).contains(&n)),
        Parameter::Boolean => match value.to_ascii_lowercase().as_str() {
            "true" | "yes" | "on" | "1" | "t" | "y" => {
                if name == "oids" {
                    return Err(Diagnostic::error(
                        SqlState::FEATURE_NOT_SUPPORTED,
                        "tables declared WITH OIDS are not supported",
                    )
                    .into());
                }
                true
            }
            "false" | "no" | "off" | "0" | "f" | "n" => true,
            _ => {
                return Err(invalid(format!(
                    "invalid value for boolean option \"{name}\": {value}"
                )))
            }
        },
        Parameter::ViewCheck => {
            if catalog::ViewCheckOption::parse(value).is_none() {
                let mut report = Diagnostic::error(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!(r#"invalid value for enum option "{name}": {value}"#),
                );
                report.detail = Some(r#"Valid values are "local" and "cascaded"."#.into());
                return Err(report.into());
            }
            true
        }
        Parameter::Cleanup => matches!(
            value.to_ascii_lowercase().as_str(),
            "auto" | "on" | "off" | "true" | "false" | "yes" | "no" | "1" | "0"
        ),
    };
    if !valid {
        return Err(invalid(format!(
            "invalid value for parameter \"{name}\": {value}"
        )));
    }
    Ok(())
}

pub(crate) fn partition_options_error() -> error::Error {
    let mut report = Diagnostic::error(
        SqlState::WRONG_OBJECT_TYPE,
        "cannot specify storage parameters for a partitioned table",
    );
    report.hint = Some("Specify storage parameters for its leaf partitions instead.".into());
    report.into()
}

pub(super) fn bind(
    nodes: &[Node],
    reset: bool,
    partitioned: bool,
) -> error::Result<Vec<RelationOption<'_>>> {
    bind_options(nodes, reset, Target::Create { partitioned })
}

pub(super) fn view_options<'a>(
    view: &parser::ViewDefinition<'a>,
) -> error::Result<Vec<RelationOption<'a>>> {
    if view.recursive && !matches!(view.check, parser::ViewCheck::None) {
        return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
            "WITH CHECK OPTION not supported on recursive views").at_offset(view.query.span().end).into());
    }
    let mut options = bind_options(view.options, false, Target::View)?;
    let value = match view.check {
        parser::ViewCheck::None => return Ok(options),
        parser::ViewCheck::Local => "local",
        parser::ViewCheck::Cascaded => "cascaded",
    };
    if options.iter().any(|o| o.name == "check_option") {
        return Err(invalid(r#"parameter "check_option" specified more than once"#.into()));
    }
    options.push(RelationOption { name: "check_option", value: Some(value) });
    Ok(options)
}

pub(crate) fn bind_alter_options(
    nodes: &[Node],
    reset: bool,
    view: bool,
) -> error::Result<Vec<RelationOption<'_>>> {
    bind_options(nodes, reset, if view { Target::View } else { Target::Table })
}

enum Target {
    Create { partitioned: bool },
    Table,
    View,
}

fn bind_options(
    nodes: &[Node],
    reset: bool,
    target: Target,
) -> error::Result<Vec<RelationOption<'_>>> {
    let mut changes = Vec::with_capacity(nodes.len());
    let mut names = std::collections::HashSet::new();
    for node in nodes {
        let (key, arg) = node.storage_parameter().ok_or_else(sql_error::syntax)?;
        let name = std::str::from_utf8(key).map_err(|_| sql_error::syntax())?;
        if matches!(target, Target::Create { partitioned: true }) && name != "oids" {
            return Err(partition_options_error());
        }
        if !names.insert(name) {
            return Err(invalid(format!(
                "parameter \"{name}\" specified more than once"
            )));
        }
        let value = if reset {
            if arg.is_some() {
                return Err(sql_error::syntax());
            }
            None
        } else {
            let value =
                std::str::from_utf8(arg.unwrap_or(b"true")).map_err(|_| sql_error::syntax())?;
            let invalid_option = || invalid(format!("unrecognized parameter \"{name}\""));
            let kind = if matches!(target, Target::View) {
                match name {
                    "security_barrier" | "security_invoker" => Parameter::Boolean,
                    "check_option" => Parameter::ViewCheck,
                    _ => return Err(invalid_option()),
                }
            } else if let Some(key) = name.strip_prefix("toast.").filter(|_| matches!(target, Target::Table)) {
                if !key.starts_with("autovacuum_") && !matches!(key,
                    "log_autovacuum_min_duration" | "vacuum_index_cleanup" | "vacuum_truncate") {
                    return Err(invalid_option());
                }
                parameter(key)?
            } else {
                parameter(name)?
            };
            validate(name, value, kind)?;
            Some(value)
        };
        if name != "oids" {
            changes.push(RelationOption { name, value });
        }
    }
    Ok(changes)
}

pub(super) fn bind_attribute(
    nodes: &[Node],
    reset: bool,
) -> error::Result<Vec<RelationOption<'_>>> {
    let mut changes = Vec::new();
    for node in nodes {
        let (key, arg) = node.storage_parameter().ok_or_else(sql_error::syntax)?;
        let name = std::str::from_utf8(key)?;
        if let Some((namespace, _)) = name.split_once('.') {
            return Err(invalid(format!(
                "unrecognized parameter namespace \"{namespace}\""
            )));
        }
        // pg_attver belongs to the catalog, even during a combined SET/RESET.
        if name == "pg_attver" {
            continue;
        }
        let value = if reset {
            if arg.is_some() {
                return Err(sql_error::syntax());
            }
            None
        } else {
            if !matches!(name, "n_distinct" | "n_distinct_inherited") {
                return Err(invalid(format!("unrecognized parameter \"{name}\"")));
            }
            let raw = std::str::from_utf8(arg.unwrap_or(b"true"))?;
            let value = raw.parse::<f64>().map_err(|_| {
                invalid(format!(
                    "invalid value for floating point option \"{name}\": {raw}"
                ))
            })?;
            if !(-1.0..=f64::MAX).contains(&value) {
                let mut report = Diagnostic::error(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("value {raw} out of bounds for option \"{name}\""),
                );
                report.detail = Some(format!(
                    "Valid values are between \"-1.000000\" and \"{:.6}\".",
                    f64::MAX
                ));
                return Err(report.into());
            }
            Some(raw)
        };
        changes.push(RelationOption { name, value });
    }
    Ok(changes)
}

pub(super) fn publication(node: &Node) -> error::Result<catalog::PublicationOptions> {
    let (all_tables, all_sequences) = node.publication_targets();
    let mut options = catalog::PublicationOptions {
        all_tables,
        all_sequences,
        insert: true,
        update: true,
        delete: true,
        truncate: true,
        via_root: false,
    };
    let mut seen = std::collections::HashSet::new();
    for option in node.publication_options() {
        let (name, value) = option.storage_parameter().ok_or_else(sql_error::syntax)?;
        let name = std::str::from_utf8(name)?;
        if !seen.insert(name) {
            return Err(invalid(format!("parameter \"{name}\" specified more than once")));
        }
        let value = std::str::from_utf8(value.unwrap_or(b"true"))?;
        match name {
            "publish" => {
                let mut actions = std::collections::HashSet::new();
                if !value.is_empty() {
                    for action in value.split(',').map(str::trim) {
                        let action = action.to_ascii_lowercase();
                        if !matches!(action.as_str(), "insert" | "update" | "delete" | "truncate") {
                            return Err(invalid(format!("unrecognized publish action: \"{action}\"")));
                        }
                        actions.insert(action);
                    }
                }
                options.insert = actions.contains("insert");
                options.update = actions.contains("update");
                options.delete = actions.contains("delete");
                options.truncate = actions.contains("truncate");
            }
            "publish_via_partition_root" => {
                validate(name, value, Parameter::Boolean)?;
                options.via_root = matches!(value.to_ascii_lowercase().as_str(), "true" | "yes" | "on" | "1" | "t" | "y");
            }
            _ => return Err(invalid(format!("unrecognized publication parameter: \"{name}\""))),
        }
    }
    Ok(options)
}
