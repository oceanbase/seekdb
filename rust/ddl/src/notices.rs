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

#[derive(Default)]
pub struct Notices(pub Vec<sql_error::Notice>);

impl Notices {
    pub fn push(&mut self, (state, message): (sql_error::SqlState, String)) {
        self.0.push(sql_error::Notice::new("NOTICE", state, message));
    }

    pub fn detail(&mut self, message: String, detail: String) {
        let mut notice = sql_error::Notice::new("NOTICE", sql_error::SqlState::SUCCESSFUL_COMPLETION, message);
        notice.detail = Some(detail);
        self.0.push(notice);
    }

    pub(crate) fn privilege_warnings(&mut self, grant: bool, objects: Vec<String>) {
        use sql_error::SqlState;
        let (state, message) = if grant {
            (SqlState::PRIVILEGE_NOT_GRANTED, "no privileges were granted")
        } else {
            (SqlState::PRIVILEGE_NOT_REVOKED, "no privileges could be revoked")
        };
        for name in objects {
            self.warning(state, format!(r#"{message} for "{name}""#));
        }
    }

    pub fn warning(&mut self, state: sql_error::SqlState, message: String) {
        self.0.push(sql_error::Notice::new("WARNING", state, message));
    }
}

pub(crate) fn report_drop(
    result: error::Result<()>,
    behavior: crate::DropBehavior,
    label: String,
    dependents: Vec<impl Into<::catalog::Dependent>>,
    notices: &mut Notices,
) -> error::Result<()> {
    let dependents: Vec<::catalog::Dependent> = dependents.into_iter().map(Into::into).collect();
    if let Err(err) = result {
        if behavior == crate::DropBehavior::Restrict
            && matches!(err.downcast_ref(), Some(catalog::Error::DependentObjects))
        {
            return Err(catalog::Error::ObjectInUse(label, dependents).into());
        }
        return Err(err);
    }
    report_cascade(&dependents, notices);
    Ok(())
}

pub(crate) fn acl_kind(name: &str) -> error::Result<catalog::AclKind> {
    use catalog::AclKind;
    Ok(match name {
        "schema" => AclKind::Schema,
        "large object" => AclKind::LargeObject,
        "language" => AclKind::Language,
        "database" => AclKind::Database,
        "sequence" => AclKind::Sequence,
        "function" => AclKind::Function,
        "type" => AclKind::Type,
        "table" => AclKind::Table,
        _ => return Err(sql_error::syntax()),
    })
}

pub(crate) fn report_dropped(objects: Vec<String>, notices: &mut Notices) {
    let dependents: Vec<_> = objects.into_iter().map(catalog::Dependent::from).collect();
    report_cascade(&dependents, notices);
}

pub(crate) fn report_cascade(dependents: &[catalog::Dependent], notices: &mut Notices) {
    let message = match dependents {
        [] => return,
        [object] => format!("drop cascades to {}", object.object),
        many => format!("drop cascades to {} other objects", many.len()),
    };
    if dependents.len() > 1 {
        let detail = dependents.iter().map(|d| format!("drop cascades to {}", d.object)).collect::<Vec<_>>().join("\n");
        notices.detail(message, detail);
    } else {
        notices.push((sql_error::SqlState::SUCCESSFUL_COMPLETION, message));
    }
}

pub(crate) fn merged_constraints(notices: &mut Notices, merged: Vec<String>) {
    for name in merged {
        notices.push((
            sql_error::SqlState::SUCCESSFUL_COMPLETION,
            format!(r#"merging constraint "{name}" with inherited definition"#),
        ));
    }
}

pub(crate) fn missing_object(
    kind: &str, label: &str, state: sql_error::SqlState, if_exists: bool, notices: &mut Notices,
) -> error::Result<()> {
    let message = format!(r#"{kind} "{label}" does not exist"#);
    if !if_exists {
        return Err(sql_error::Diagnostic::error(state, message).into());
    }
    notices.push((sql_error::SqlState::SUCCESSFUL_COMPLETION, format!("{message}, skipping")));
    Ok(())
}

pub(crate) fn member_owner<'a>(
    resolver: catalog::Resolver<'_, 'a>, name: catalog::TableName<'a>, if_exists: bool, notices: &mut Notices,
) -> error::Result<Option<catalog::TableName<'a>>> {
    if !name.schema.is_empty() && resolver.namespace_oid(name.schema)?.is_none() {
        missing_object("schema", name.schema, sql_error::SqlState::INVALID_SCHEMA_NAME, if_exists, notices)?;
        return Ok(None);
    }
    let Some(owner) = resolver.relation(name)? else {
        missing_object("relation", name.table, sql_error::SqlState::UNDEFINED_TABLE, if_exists, notices)?;
        return Ok(None);
    };
    Ok(Some(owner.name()))
}

pub(crate) fn missing_relation(notices: &mut Notices, name: &[u8]) {
    notices.push((sql_error::SqlState::SUCCESSFUL_COMPLETION,
        format!("relation \"{}\" does not exist, skipping", String::from_utf8_lossy(name))));
}

/// Report a namespace collision consistently for relation-creating commands.
/// The catalog still owns arbitration between concurrent creators.
pub(crate) fn relation_exists(
    name: &str,
    if_not_exists: bool,
    notices: &mut Notices,
) -> error::Result<()> {
    let message = format!(r#"relation "{name}" already exists"#);
    let state = sql_error::SqlState::DUPLICATE_TABLE;
    if !if_not_exists {
        return Err(sql_error::Diagnostic::error(state, message).into());
    }
    notices.push((state, format!("{message}, skipping")));
    Ok(())
}
