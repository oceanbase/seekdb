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

#[derive(Debug)]
pub enum PasswordError {
    Unsupported,
    MalformedVerifier,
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

pub fn password_matches(
    response: &[u8],
    scramble: &[u8],
    verifier: &[u8],
) -> Result<bool, PasswordError> {
    if response.is_empty() || verifier.is_empty() {
        return Ok(response.is_empty() && verifier.is_empty());
    }
    verify_challenge(response, scramble, verifier)
}

#[cfg(not(target_os = "emscripten"))]
fn verify_challenge(
    response: &[u8],
    scramble: &[u8],
    verifier: &[u8],
) -> Result<bool, PasswordError> {
    use ring::digest::{digest, Context, SHA1_FOR_LEGACY_USE_ONLY};
    use subtle::ConstantTimeEq;

    const SHA1_BYTES: usize = 20;
    let Some(encoded) = verifier
        .strip_prefix(b"*")
        .filter(|value| value.len() == 2 * SHA1_BYTES)
    else {
        return Err(PasswordError::Unsupported);
    };
    if response.len() != SHA1_BYTES || scramble.len() != SHA1_BYTES {
        return Ok(false);
    }
    let mut second = [0; SHA1_BYTES];
    for (byte, pair) in second.iter_mut().zip(encoded.chunks_exact(2)) {
        let digit = |digit: u8| {
            (digit as char)
                .to_digit(16)
                .ok_or(PasswordError::MalformedVerifier)
        };
        *byte = (digit(pair[0])? * 16 + digit(pair[1])?) as u8;
    }
    let mut challenge = Context::new(&SHA1_FOR_LEGACY_USE_ONLY);
    challenge.update(scramble);
    challenge.update(&second);
    let mut first = [0; SHA1_BYTES];
    for ((byte, response), mask) in first
        .iter_mut()
        .zip(response)
        .zip(challenge.finish().as_ref())
    {
        *byte = response ^ mask;
    }
    Ok(bool::from(
        digest(&SHA1_FOR_LEGACY_USE_ONLY, &first)
            .as_ref()
            .ct_eq(&second),
    ))
}

#[cfg(target_os = "emscripten")]
fn verify_challenge(_: &[u8], _: &[u8], _: &[u8]) -> Result<bool, PasswordError> {
    Err(PasswordError::Unsupported)
}

#[cfg(not(target_os = "emscripten"))]
pub fn password_verifier(password: &[u8]) -> Vec<u8> {
    use ring::digest::{digest, SHA1_FOR_LEGACY_USE_ONLY};
    let stage_one = digest(&SHA1_FOR_LEGACY_USE_ONLY, password);
    let stage_two = digest(&SHA1_FOR_LEGACY_USE_ONLY, stage_one.as_ref());
    let mut verifier = Vec::with_capacity(41);
    verifier.push(b'*');
    for &byte in stage_two.as_ref() {
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        verifier.push(HEX[usize::from(byte >> 4)]);
        verifier.push(HEX[usize::from(byte & 0xf)]);
    }
    verifier
}
