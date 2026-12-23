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

//! PostgreSQL role password verifiers. Only encoded values cross the catalog boundary.
use super::{Notices, Session};
use base64::{engine::general_purpose::STANDARD, Engine};
use md5::{Digest, Md5};
use ring::{
    digest, hmac, pbkdf2,
    rand::{SecureRandom, SystemRandom},
};
use sql_error::{Diagnostic, SqlState};
use std::num::NonZeroU32;
use variables::{Key, Value};

fn legacy_verifier(role: &str, password: &str) -> String {
    let digest = Md5::new()
        .chain_update(password.as_bytes())
        .chain_update(role.as_bytes())
        .finalize();
    use std::fmt::Write;
    let mut encoded = String::from("md5");
    for byte in digest {
        write!(encoded, "{byte:02x}").unwrap();
    }
    encoded
}

fn scram_keys(password: &str, salt: &[u8], iterations: NonZeroU32) -> ([u8; 32], [u8; 32]) {
    let password = stringprep::saslprep(password).unwrap_or_else(|_| password.into());
    let mut salted = [0; 32];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        iterations,
        salt,
        password.as_bytes(),
        &mut salted,
    );
    let key = hmac::Key::new(hmac::HMAC_SHA256, &salted);
    let client = hmac::sign(&key, b"Client Key");
    let stored = digest::digest(&digest::SHA256, client.as_ref());
    let server = hmac::sign(&key, b"Server Key");
    (
        stored.as_ref().try_into().unwrap(),
        server.as_ref().try_into().unwrap(),
    )
}

fn scram_verifier(password: &str, iterations: NonZeroU32) -> error::Result<String> {
    let mut salt = [0; 16];
    SystemRandom::new()
        .fill(&mut salt)
        .map_err(|_| std::io::Error::other("cannot generate SCRAM salt"))?;
    let (stored, server) = scram_keys(password, &salt, iterations);
    Ok(format!(
        "SCRAM-SHA-256${iterations}:{}${}:{}",
        STANDARD.encode(salt),
        STANDARD.encode(stored),
        STANDARD.encode(server)
    ))
}

// Malformed verifier-shaped strings are passwords, including keys of the wrong length.
fn parse_scram(value: &str) -> Option<(NonZeroU32, Vec<u8>, [u8; 32])> {
    let (parameters, keys) = value.strip_prefix("SCRAM-SHA-256$")?.split_once('$')?;
    let (count, salt) = parameters.split_once(':')?;
    let (stored, server) = keys.split_once(':')?;
    let _: [u8; 32] = STANDARD.decode(server).ok()?.try_into().ok()?;
    Some((
        count.parse().ok()?,
        STANDARD.decode(salt).ok()?,
        STANDARD.decode(stored).ok()?.try_into().ok()?,
    ))
}

impl Session {
    pub(super) fn role_password(
        &self,
        name: &str,
        input: Option<Option<&str>>,
        notices: &mut Notices,
    ) -> error::Result<Option<Option<String>>> {
        let Some(input) = input else { return Ok(None) };
        let Some(password) = input else {
            return Ok(Some(None));
        };
        let md5 = password
            .strip_prefix("md5")
            .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()));
        let scram = parse_scram(password);
        if scram.is_some() && password.len() > 512 {
            let mut report = Diagnostic::error(
                SqlState::INVALID_PARAMETER_VALUE,
                "encrypted password is too long",
            );
            report.detail = Some("Encrypted passwords must be no longer than 512 bytes.".into());
            return Err(report.into());
        }
        let empty = if let Some((iterations, salt, stored)) = &scram {
            if iterations.get() > 1_000_000 {
                return Err(Diagnostic::error(
                    SqlState::INVALID_PARAMETER_VALUE,
                    "SCRAM iteration count is too high",
                )
                .into());
            }
            scram_keys("", salt, *iterations).0 == *stored
        } else {
            password.is_empty() || md5 && password == legacy_verifier(name, "")
        };
        if empty {
            notices.push((
                SqlState::SUCCESSFUL_COMPLETION,
                "empty string is not a valid password, clearing password".into(),
            ));
            return Ok(Some(None));
        }
        let settings = self.execution_settings();
        let encoded = if md5 || scram.is_some() {
            password.to_owned()
        } else if matches!(settings.get(Key::PasswordEncryption), Some(Value::Text(value)) if value == "md5")
        {
            legacy_verifier(name, password)
        } else {
            let Some(Value::Integer(n)) = settings.get(Key::ScramIterations) else {
                return Err(sql_error::invalid_row());
            };
            scram_verifier(
                password,
                NonZeroU32::new(*n as u32).ok_or_else(sql_error::invalid_row)?,
            )?
        };
        if encoded.starts_with("md5") {
            let mut notice = crate::Notice::new(
                "WARNING",
                SqlState::WARNING,
                "setting an MD5-encrypted password".into(),
            );
            notice.detail = Some("MD5 password support is deprecated and will be removed in a future release of PostgreSQL.".into());
            notice.hint = Some("Refer to the PostgreSQL documentation for details about migrating to another password type.".into());
            notices.0.push(notice);
        }
        Ok(Some(Some(encoded)))
    }
}
