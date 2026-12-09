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
//! Account authentication against a pinned catalog revision.

use std::net::IpAddr;

use table_access::catalog::{Credential, with_credential};

use crate::native_bridge::ffi::{
    NativeConnectionCode as Code, NativeConnectionResult as Reply,
};
use crate::native_catalog::{
    CatalogError, LOCAL_TENANT_ID, current_catalog_version, ensure_login_version, login_candidates,
    login_policy,
};
use crate::native_connection::{query_catalog_error, reply, NativeConnection};
use crate::native_principal::active_roles_at;
use crate::native_session_variables::SessionDefaults;

pub struct LoginRequest<'a> {
    pub username: &'a [u8],
    pub peer: &'a [u8],
    pub response: &'a [u8],
    pub scramble: &'a [u8],
    pub auth_plugin: &'a [u8],
    pub cipher: &'a [u8],
    pub issuer: &'a [u8],
    pub subject: &'a [u8],
    pub common_name: &'a [u8],
    pub invited_common_names: &'a [u8],
    pub now_us: i64,
    pub collation: u16,
    pub starting: bool,
    pub tls: bool,
    pub peer_certificate: bool,
    pub verified_certificate: bool,
    pub certificate_details_valid: bool,
}

struct AuthenticatedAccount {
    user_id: u64,
    roles: Vec<u64>,
}

fn login(version: i64, request: &LoginRequest<'_>) -> Result<AuthenticatedAccount, Reply> {
    let name = account_name(request.username);
    let policy = login_policy(version).map_err(query_catalog_error)?;
    if !peer_allowed(name, request.peer, request.starting, &policy.invited_nodes) {
        return Err(reply(Code::PeerDenied));
    }
    const UTF8_GENERAL_CI: u16 = 33;
    const UTF8MB4_GENERAL_CI: u16 = 45;
    // The server treats the legacy utf8 character set as an alias for utf8mb4.
    if !matches!(request.collation, UTF8_GENERAL_CI | UTF8MB4_GENERAL_CI)
        || request.auth_plugin != b"mysql_native_password"
    {
        return Err(reply(Code::Unsupported));
    }
    for (id, revision) in login_candidates(version, name).map_err(query_catalog_error)? {
        let check = table_access::read_transaction(|statement| {
            with_credential(statement, id, revision, |credential| {
                host_matches(request.peer, credential.host).then(|| check_account(request, credential))
            })
        })
        .map_err(|error| query_catalog_error(CatalogError::Engine(error.code())))?
        .ok_or_else(|| query_catalog_error(CatalogError::StaleCatalog))?;
        let Some(changed_at) = check else { continue };
        let changed_at = changed_at.map_err(reply)?;
        let roles = active_roles_at(version, id, policy.activate_all_roles).map_err(query_catalog_error)?;
        ensure_login_version(version).map_err(query_catalog_error)?;
        if policy.requires_init_connect {
            return Err(reply(Code::Unsupported));
        }
        const MICROS_PER_DAY: i64 = 86_400_000_000;
        if policy.password_lifetime_days != 0 && changed_at.is_some_and(|time| {
            request.now_us.saturating_sub(time) > i64::from(policy.password_lifetime_days) * MICROS_PER_DAY
        }) {
            return Err(reply(Code::PasswordExpired));
        }
        return Ok(AuthenticatedAccount { user_id: id, roles });
    }
    Err(reply(Code::LoginDenied))
}

#[cfg(not(target_os = "emscripten"))]
pub fn fresh_challenge() -> Option<[u8; 20]> {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut challenge = [0; 20];
    SystemRandom::new().fill(&mut challenge).ok()?;
    for byte in &mut challenge {
        if *byte == 0 {
            *byte = 1;
        }
    }
    Some(challenge)
}

pub fn open_authenticated_connection(
    connection: Box<crate::connection_id::ConnectionId>,
    request: &LoginRequest<'_>,
    database: &[u8],
    defaults: SessionDefaults,
) -> Result<NativeConnection, Reply> {
    let version = current_catalog_version().map_err(query_catalog_error)?;
    let account = login(version, request)?;
    let mut connection = NativeConnection::new(LOCAL_TENANT_ID, connection, account.user_id, account.roles, defaults);
    if !database.is_empty() {
        let result = connection.native_use_database(database);
        if result.code != Code::Ok {
            return Err(result);
        }
    }
    Ok(connection)
}

fn account_name(raw: &[u8]) -> &[u8] {
    let name = raw.strip_suffix(b"@sys").unwrap_or(raw);
    if name.len() >= 2 && name[0] == b'\'' && name[name.len() - 1] == b'\'' {
        &name[1..name.len() - 1]
    } else {
        name
    }
}

fn check_account(request: &LoginRequest<'_>, account: Credential<'_>) -> Result<Option<i64>, Code> {
    if !password_matches(request.response, request.scramble, account.verifier)? {
        return Err(Code::LoginDenied);
    }
    if account.locked {
        return Err(Code::AccountLocked);
    }
    if account.role || !transport_satisfies(request, &account) {
        return Err(Code::LoginDenied);
    }
    Ok(account.changed_at)
}

fn password_matches(response: &[u8], scramble: &[u8], verifier: &[u8]) -> Result<bool, Code> {
    if response.is_empty() || verifier.is_empty() {
        return Ok(response.is_empty() && verifier.is_empty());
    }
    verify_challenge(response, scramble, verifier)
}

#[cfg(not(target_os = "emscripten"))]
fn verify_challenge(response: &[u8], scramble: &[u8], verifier: &[u8]) -> Result<bool, Code> {
    use ring::digest::{Context, SHA1_FOR_LEGACY_USE_ONLY, digest};
    use subtle::ConstantTimeEq;

    const SHA1_BYTES: usize = 20;
    let Some(encoded) = verifier.strip_prefix(b"*").filter(|value| value.len() == 2 * SHA1_BYTES) else {
        return Err(Code::Unsupported);
    };
    if response.len() != SHA1_BYTES || scramble.len() != SHA1_BYTES {
        return Ok(false);
    }
    let mut second = [0; SHA1_BYTES];
    for (byte, pair) in second.iter_mut().zip(encoded.chunks_exact(2)) {
        let digit = |digit: u8| (digit as char).to_digit(16).ok_or(Code::LoginDenied);
        *byte = (digit(pair[0])? * 16 + digit(pair[1])?) as u8;
    }
    let mut challenge = Context::new(&SHA1_FOR_LEGACY_USE_ONLY);
    challenge.update(scramble);
    challenge.update(&second);
    let mut first = [0; SHA1_BYTES];
    for ((byte, response), mask) in first.iter_mut().zip(response).zip(challenge.finish().as_ref()) {
        *byte = response ^ mask;
    }
    Ok(bool::from(digest(&SHA1_FOR_LEGACY_USE_ONLY, &first).as_ref().ct_eq(&second)))
}

#[cfg(target_os = "emscripten")]
fn verify_challenge(_: &[u8], _: &[u8], _: &[u8]) -> Result<bool, Code> {
    Err(Code::Unsupported)
}

fn transport_satisfies(request: &LoginRequest<'_>, account: &Credential<'_>) -> bool {
    let verified = request.tls && request.peer_certificate && request.verified_certificate;
    let details = verified && request.certificate_details_valid;
    // The stored catalog enum uses 0/1 for unrestricted, 2 for SSL,
    // 3 for verified X.509 and 4 for specific certificate or cipher clauses.
    let matches = match account.tls_type {
        0 | 1 => true,
        2 => request.tls,
        3 => verified,
        4 => verified
            && (account.cipher.is_empty() || account.cipher == request.cipher)
            && (account.issuer.is_empty() || details && account.issuer == request.issuer)
            && (account.subject.is_empty() || details && account.subject == request.subject),
        _ => false,
    };
    matches && (!request.tls || (!request.invited_common_names.is_empty()
        && (!request.peer_certificate || (details && !request.common_name.is_empty()
            && comma_list(request.invited_common_names).any(|entry| entry == request.common_name)))))
}

fn comma_list(list: &[u8]) -> impl Iterator<Item = &[u8]> {
    list.split(|&byte| byte == b',').map(<[u8]>::trim_ascii).filter(|entry| !entry.is_empty())
}

fn peer_allowed(name: &[u8], peer: &[u8], starting: bool, invited: &[u8]) -> bool {
    let ip = parse_ip(peer);
    (name == b"root" && matches!(peer, b"127.0.0.1" | b"::1"))
        || starting || peer == b"unix:"
        || ip.is_some() && comma_list(invited).any(|entry| host_matches(peer, entry))
}

fn parse_ip(value: &[u8]) -> Option<IpAddr> {
    std::str::from_utf8(value).ok()?.parse().ok()
}

fn host_matches(peer: &[u8], host: &[u8]) -> bool {
    if peer.is_empty() || host.is_empty() {
        return false;
    }
    if wildcard_matches(peer, host) {
        return true;
    }
    let Some(peer) = parse_ip(peer) else { return false };
    let Some(slash) = host.iter().position(|&byte| byte == b'/') else {
        return Some(peer) == parse_ip(host);
    };
    let Some(address) = parse_ip(&host[..slash]) else { return false };
    let mask = &host[slash + 1..];
    let prefix = std::str::from_utf8(mask).ok().and_then(|value| value.parse::<u32>().ok());
    match (peer, address, parse_ip(mask)) {
        (IpAddr::V4(peer), IpAddr::V4(address), None) => {
            prefix.is_some_and(|bits| same_prefix(u32::from(peer) as u128, u32::from(address) as u128, bits, 32))
        }
        (IpAddr::V6(peer), IpAddr::V6(address), None) => {
            prefix.is_some_and(|bits| same_prefix(u128::from(peer), u128::from(address), bits, 128))
        }
        (IpAddr::V4(peer), IpAddr::V4(address), Some(IpAddr::V4(mask))) => {
            u32::from(peer) & u32::from(mask) == u32::from(address) & u32::from(mask)
        }
        (IpAddr::V6(peer), IpAddr::V6(address), Some(IpAddr::V6(mask))) => {
            u128::from(peer) & u128::from(mask) == u128::from(address) & u128::from(mask)
        }
        _ => false,
    }
}

fn same_prefix(peer: u128, address: u128, prefix: u32, width: u32) -> bool {
    prefix == 0 || prefix <= width && (peer ^ address) >> (width - prefix) == 0
}

// Peers originate from the socket and consist entirely of ASCII.
fn wildcard_matches(peer: &[u8], mut pattern: &[u8]) -> bool {
    let mut at = 0;
    let mut wildcard = None;
    while at < peer.len() {
        match pattern.split_first() {
            Some((&b'%', rest)) => {
                wildcard = Some((at, rest));
                pattern = rest;
            }
            Some((&byte, rest)) if byte == b'_' || byte == peer[at] => {
                at += 1;
                pattern = rest;
            }
            _ => {
                let Some((skip, rest)) = wildcard else { return false };
                at = skip + 1;
                pattern = rest;
                wildcard = Some((at, rest));
            }
        }
    }
    pattern.iter().all(|&byte| byte == b'%')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_cidr_masks_and_wildcards_without_crossing_ip_families() {
        assert!(host_matches(b"192.0.2.19", b"192.0.2.0/24"));
        assert!(host_matches(b"192.0.2.19", b"192.0.2.0/255.255.255.0"));
        assert!(!host_matches(b"192.0.3.19", b"192.0.2.0/24"));
        assert!(host_matches(b"2001:db8::2", b"2001:db8::/32"));
        assert!(!host_matches(b"2001:db8::2", b"0.0.0.0/0"));
        assert!(host_matches(b"192.0.2.19", b"192.0._.%9"));
        assert!(!host_matches(b"192.0.2.19", b"192.0._.%8"));
        assert!(!peer_allowed(b"guest", b"192.0.2.19", false, b" , "));
        assert!(peer_allowed(b"guest", b"192.0.2.19", false, b" ::1, 192.0.2.% "));
    }

    #[cfg(not(target_os = "emscripten"))]
    #[test]
    fn validates_a_client_challenge_and_denies_wrong_credentials() {
        let scramble = b"1234567890abcdef1234";
        let verifier = b"*2470C0C06DEE42FD1618BB99005ADCA2EC9D1E19";
        let response = [103, 133, 252, 81, 26, 194, 157, 84, 115, 43, 37, 23, 228, 152, 151, 223, 147, 152, 57, 34];
        assert!(password_matches(&response, scramble, verifier).unwrap());
        assert!(!password_matches(&response, b"2234567890abcdef1234", verifier).unwrap());
        assert!(!password_matches(&response[..19], scramble, verifier).unwrap());
        assert!(password_matches(b"", scramble, b"").unwrap());
    }
}
