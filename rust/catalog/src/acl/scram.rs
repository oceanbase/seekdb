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

//! SCRAM-SHA-256 verifiers in the text form `pg_authid.rolpassword` stores:
//!
//! ```text
//! SCRAM-SHA-256$<iterations>:<salt>$<StoredKey>:<ServerKey>
//! ```
//!
//! The server verifies a client proof against `StoredKey` and signs its
//! final message with `ServerKey`, so the plaintext never reaches storage.

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use hmac::{KeyInit, Mac, SimpleHmac};
use sha2::{Digest, Sha256};

use crate::{Error, Result};

/// The iteration count PostgreSQL uses by default.
pub const ITERATIONS: u32 = 4096;

const PREFIX: &str = "SCRAM-SHA-256$";
const SALT_BYTES: usize = 16;

type Hmac = SimpleHmac<Sha256>;

fn hmac(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut mac = Hmac::new_from_slice(key).expect("HMAC accepts keys of any length");
    mac.update(message);
    mac.finalize().into_bytes().into()
}

/// PBKDF2-HMAC-SHA256 with a 32-byte output, the SCRAM `Hi` function.
fn salted_password(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut mac = Hmac::new_from_slice(password).expect("HMAC accepts keys of any length");
    mac.update(salt);
    mac.update(&1u32.to_be_bytes());
    // U1 = PRF(P, S || INT(1)); each later Ui hashes the previous U, not
    // the running XOR, which is what the accumulator holds.
    let mut block: [u8; 32] = mac.finalize().into_bytes().into();
    let mut result = block;
    for _ in 1..iterations {
        let mut mac = Hmac::new_from_slice(password).expect("HMAC accepts keys of any length");
        mac.update(&block);
        block = mac.finalize().into_bytes().into();
        for (result, block) in result.iter_mut().zip(block) {
            *result ^= block;
        }
    }
    result
}

/// The keys a SCRAM exchange reads from a verifier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verifier {
    pub salt: Vec<u8>,
    pub iterations: u32,
    /// `SHA256(HMAC(SaltedPassword, "Client Key"))`
    pub stored_key: [u8; 32],
    /// `HMAC(SaltedPassword, "Server Key")`
    pub server_key: [u8; 32],
}

/// Build the verifier for `password` over a known salt and iteration count.
pub fn verifier(password: &[u8], salt: &[u8], iterations: u32) -> String {
    let salted = salted_password(password, salt, iterations);
    let stored_key: [u8; 32] = Sha256::digest(hmac(&salted, b"Client Key")).into();
    let server_key = hmac(&salted, b"Server Key");
    format!(
        "{PREFIX}{iterations}:{}${}:{}",
        STANDARD.encode(salt),
        STANDARD.encode(stored_key),
        STANDARD.encode(server_key)
    )
}

/// Store `password` with a fresh random salt. A string that is already a
/// verifier is kept as given, so a verifier prepared elsewhere can be loaded.
pub fn encode(password: &str) -> Result<String> {
    if parse(password).is_some() {
        return Ok(password.to_owned());
    }
    let mut salt = [0u8; SALT_BYTES];
    getrandom::fill(&mut salt).map_err(|_| Error::PasswordHash)?;
    Ok(verifier(password.as_bytes(), &salt, ITERATIONS))
}

/// Read a verifier back into the keys the exchange needs.
pub fn parse(text: &str) -> Option<Verifier> {
    let rest = text.strip_prefix(PREFIX)?;
    let (iterations, rest) = rest.split_once(':')?;
    let iterations = iterations.parse().ok()?;
    let (salt, keys) = rest.split_once('$')?;
    let (stored, server) = keys.split_once(':')?;
    let key = |text: &str| {
        let bytes = STANDARD.decode(text).ok()?;
        bytes.try_into().ok()
    };
    Some(Verifier {
        salt: STANDARD.decode(salt).ok()?,
        iterations,
        stored_key: key(stored)?,
        server_key: key(server)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pbkdf2_matches_the_published_vectors() {
        for (iterations, expected) in [
            (
                1,
                "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b",
            ),
            (
                2,
                "ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43",
            ),
            (
                4096,
                "c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a",
            ),
        ] {
            let derived = salted_password(b"password", b"salt", iterations);
            assert_eq!(hex(&derived), expected);
        }
    }

    #[test]
    fn hmac_matches_the_published_vector() {
        assert_eq!(
            hex(&hmac(
                b"key",
                b"The quick brown fox jumps over the lazy dog"
            )),
            "f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8"
        );
    }

    #[test]
    fn verifier_round_trips_and_keeps_the_keys() {
        let text = verifier(b"secret", b"0123456789abcdef", 4096);
        assert!(text.starts_with("SCRAM-SHA-256$4096:MDEyMzQ1Njc4OWFiY2RlZg==$"));
        let parsed = parse(&text).unwrap();
        assert_eq!(parsed.iterations, 4096);
        assert_eq!(parsed.salt, b"0123456789abcdef");
        let salted = salted_password(b"secret", b"0123456789abcdef", 4096);
        assert_eq!(parsed.server_key, hmac(&salted, b"Server Key"));
        assert_eq!(
            parsed.stored_key,
            <[u8; 32]>::from(Sha256::digest(hmac(&salted, b"Client Key")))
        );
        assert_eq!(encode(&text).unwrap(), text);
    }

    #[test]
    fn encoding_hashes_plaintext_with_a_random_salt() {
        let first = encode("secret").unwrap();
        let second = encode("secret").unwrap();
        assert_ne!(first, second);
        let (first, second) = (parse(&first).unwrap(), parse(&second).unwrap());
        assert_eq!(first.iterations, ITERATIONS);
        assert_ne!(first.salt, second.salt);
        assert_ne!(first.stored_key, second.stored_key);
        assert_ne!(first.server_key, second.server_key);
        assert!(parse("md50be3a9f95e0c9b0f3a3c1e0a").is_none());
        assert!(parse("SCRAM-SHA-256$4096:AAAA$AAAA:AAAA").is_none());
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }
}
