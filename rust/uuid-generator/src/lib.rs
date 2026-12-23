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

//! UUID v1, random v4 and time-ordered v7 generation.
//! Every platform uses a random node without reading network-interface addresses.

use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use uuid::{ContextV1, Timestamp, Uuid};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Entropy,
    Clock,
}

impl std::fmt::Display for Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Entropy => formatter.write_str("could not obtain random bytes for a UUID"),
            Self::Clock => formatter.write_str("system time is before the Unix epoch"),
        }
    }
}

impl std::error::Error for Error {}

type Result<T> = std::result::Result<T, Error>;
static GENERATOR: OnceLock<Result<Generator>> = OnceLock::new();

pub fn generate_v4() -> Result<Uuid> {
    let mut bytes = [0; 16];
    random_bytes(&mut bytes)?;
    Ok(uuid::Builder::from_random_bytes(bytes).into_uuid())
}

/// Reserve one instant before applying any SQL calendar adjustment. Each
/// step spans at least one of the 4096 fractional slots in a millisecond.
pub fn v7_timestamp() -> Result<Duration> {
    static LAST: std::sync::Mutex<Duration> = std::sync::Mutex::new(Duration::ZERO);
    const STEP: Duration = Duration::from_nanos(1_000_000 / 4096 + 1);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_| Error::Clock)?;
    let mut last = LAST.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    *last = now.max(last.checked_add(STEP).ok_or(Error::Clock)?);
    Ok(*last)
}

pub fn generate_v7(timestamp: Duration) -> Result<Uuid> {
    let millis = timestamp.as_millis();
    if millis >= 1 << 48 {
        return Err(Error::Clock);
    }
    let mut bytes = [0; 16];
    bytes[..6].copy_from_slice(&(millis as u64).to_be_bytes()[2..]);
    let fraction = (timestamp.subsec_nanos() % 1_000_000) * 4096 / 1_000_000;
    bytes[6..8].copy_from_slice(&(0x7000 | fraction as u16).to_be_bytes());
    random_bytes(&mut bytes[8..])?;
    bytes[8] = 0x80 | (bytes[8] & 0x3f);
    Ok(Uuid::from_bytes(bytes))
}

pub fn generate() -> Result<Uuid> {
    generator()?.generate()
}

fn generator() -> Result<&'static Generator> {
    GENERATOR
        .get_or_init(Generator::new)
        .as_ref()
        .map_err(|&code| code)
}

struct Generator {
    node: [u8; 6],
    context: ContextV1,
}

impl Generator {
    fn new() -> Result<Self> {
        let mut node = [0; 6];
        random_bytes(&mut node)?;
        // RFC 9562 section 6.10: distinguish random node IDs from real MACs.
        node[0] |= 1;
        // Seed the clock sequence independently of the node.
        let mut seed = [0; 2];
        random_bytes(&mut seed)?;
        Ok(Self {
            node,
            context: ContextV1::new(u16::from_ne_bytes(seed)),
        })
    }

    fn generate(&self) -> Result<Uuid> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Error::Clock)?;
        Ok(self.at(now.as_secs(), now.subsec_nanos()))
    }

    fn at(&self, seconds: u64, nanos: u32) -> Uuid {
        Uuid::new_v1(
            Timestamp::from_unix(&self.context, seconds, nanos),
            &self.node,
        )
    }
}

fn random_bytes(output: &mut [u8]) -> Result<()> {
    getrandom::fill(output).map_err(|_| Error::Entropy)
}
