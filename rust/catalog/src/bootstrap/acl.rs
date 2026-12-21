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

//! Convert v29 ACLs while the instance is exclusively open for startup.
//! Rows and the metadata format marker commit in the same transaction.
use super::*;
use sql_types::postgres::{acl::AclItem, decode_text_array, encode_text_array};

pub(super) fn bind_names(read: Reader<'_>, tx: &dyn Edit) -> Result<()> {
    let shared = Writer { read, tx };
    convert::<Database>(shared, |row| &mut row.datacl)?;
    convert::<Tablespace>(shared, |row| &mut row.spcacl)?;
    convert::<ParameterAcl>(shared, |row| &mut row.paracl)?;
    for db in read.all::<Database>()? {
        let local = Writer { read: read.database(&db.datname)?, tx };
        convert::<Class>(local, |row| &mut row.relacl)?;
        convert::<Attribute>(local, |row| &mut row.attacl)?;
        convert::<Proc>(local, |row| &mut row.proacl)?;
        convert::<Namespace>(local, |row| &mut row.nspacl)?;
        convert::<TypeDefinition>(local, |row| &mut row.typacl)?;
        convert::<DefaultAcl>(local, |row| &mut row.defaclacl)?;
        convert::<ForeignServer>(local, |row| &mut row.srvacl)?;
        convert::<ForeignDataWrapper>(local, |row| &mut row.fdwacl)?;
        convert::<Language>(local, |row| &mut row.lanacl)?;
        convert::<LargeObjectMetadata>(local, |row| &mut row.lomacl)?;
    }
    Ok(())
}

fn convert<T: Record>(writer: Writer<'_>, field: impl Fn(&mut T) -> &mut Option<String>) -> Result<()> {
    for mut row in writer.read.all::<T>()? {
        let Some(encoded) = field(&mut row).as_deref() else { continue };
        let mut converted = Vec::new();
        for item in decode_text_array(encoded).ok_or(Error::InvalidCatalog)? {
            let mut item: AclItem = item.parse().map_err(|_| Error::InvalidCatalog)?;
            if !item.grantee.is_empty() {
                item.grantee = writer.read.role_id(&item.grantee)?.0.to_string();
            }
            item.grantor = writer.read.role_id(&item.grantor)?.0.to_string();
            converted.push(item.to_string());
        }
        let before = row.clone();
        *field(&mut row) = Some(encode_text_array(converted));
        writer.change(Some(&before), Some(&row))?;
    }
    Ok(())
}

#[test]
fn failed_acl_upgrade_keeps_the_old_marker_and_earlier_grants_for_retry() -> Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let engine = crate::races::store(dir.path());
    let catalog = ClusterCatalog;

    let set_schema_acl = |value: &str| -> Result<()> {
        let snapshot = engine.current_view()?;
        let local = catalog.shared(&snapshot).database(DEFAULT_DATABASE)?;
        let before = local.require::<Namespace>(Oid(2200))?;
        let after = Namespace { nspacl: Some(value.into()), ..before.clone() };
        engine.initialize(|tx| Writer { read: local, tx }.change(Some(&before), Some(&after)))
    };
    {
        let snapshot = engine.current_view()?;
        let read = catalog.shared(&snapshot);
        let db = read.require::<Database>(Oid(TEST_DB.0))?;
        let old = Database { datacl: Some("{=c/root}".into()), ..db.clone() };
        engine.initialize(|tx| -> Result<()> {
            Writer { read, tx }.change(Some(&db), Some(&old))?;
            Records { snapshot: &snapshot, tablet: METADATA_TABLET }
                .change(tx, None, MARKER, Some(FORMAT), Some(NAME_ACL_FORMAT))?;
            Ok(())
        })?;
    }
    set_schema_acl("{missing_role=U/root}")?;
    assert!(matches!(catalog.initialize(&engine), Err(Error::MissingMember(_, _))));
    {
        let snapshot = engine.current_view()?;
        let db = catalog.shared(&snapshot).require::<Database>(Oid(TEST_DB.0))?;
        assert_eq!(db.datacl.as_deref(), Some("{=c/root}"));
        assert_eq!(Records { snapshot: &snapshot, tablet: METADATA_TABLET }.get(MARKER)?.as_deref(),
            Some(NAME_ACL_FORMAT));
    }
    set_schema_acl("{=U/root}")?;
    catalog.initialize(&engine)?;
    catalog.initialize(&engine)?;
    let snapshot = engine.current_view()?;
    let db = catalog.shared(&snapshot).require::<Database>(Oid(TEST_DB.0))?;
    assert_eq!(db.datacl.as_deref(), Some("{=c/10}"));
    let ns = catalog.shared(&snapshot).database(DEFAULT_DATABASE)?.require::<Namespace>(Oid(2200))?;
    assert_eq!(ns.nspacl.as_deref(), Some("{=U/10}"));
    Ok(())
}
