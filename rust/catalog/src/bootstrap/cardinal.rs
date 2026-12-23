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

//! SQL-standard nonnegative cardinal numbers. Seed the CHECK using
//! the same expression format and dependencies as CREATE DOMAIN.
use super::*;

pub(super) const DOMAIN: Oid = Oid(13471);
const CHECK: Oid = Oid(13472);

pub(super) fn install(seed: impl Seed) -> Result<()> {
    let bytes =
        query::codec::builtin_int4_check(query::Comparison::Ge, 0).ok_or(Error::InvalidCatalog)?;
    seed.accept(&Constraint {
        oid: CHECK,
        conname: "cardinal_number_domain_check".into(),
        connamespace: Oid(13207),
        contype: "c".into(),
        contypid: DOMAIN,
        conrelid: Oid::INVALID,
        conindid: Oid::INVALID,
        condeferrable: 0,
        condeferred: 0,
        conperiod: 0,
        conparentid: Oid::INVALID,
        confrelid: Oid::INVALID,
        confkey: None,
        confupdtype: String::new(),
        confdeltype: String::new(),
        confdelsetcols: None,
        confmatchtype: String::new(),
        connoinherit: 0,
        conexclop: None,
        conkey: "{}".into(),
        conislocal: 1,
        coninhcount: 0,
        conenforced: 1,
        convalidated: 1,
        conbin: Some(String::from_utf8(bytes).map_err(|_| Error::InvalidCatalog)?),
    })?;
    let owner = ObjectAddress::constraint(CHECK);
    let domain = DependencyEdge {
        dependent: owner,
        referenced: ObjectAddress::row_type(DOMAIN),
        kind: DependencyKind::Auto,
    };
    // A stable private key below the user OID allocator permits startup
    // to check the ownership edge without allocating a new OID.
    seed.accept(&domain.record(i64::from(CHECK)))
}
