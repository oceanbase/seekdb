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

//! The RPC package carries bounded frames. This package owns the versioned
//! fetch protocol, its wire representation and the reconnect policy.
use extension_api::{REPLICATION, Remote, package};
use serde::{Deserialize, Serialize};
use std::io::{self, Write};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Fetch {
    version: u32,
    format: u32,
    resume: Option<serde_json::Value>,
}

fn run(op: u32, input: &[u8], _: &mut [u8], peer: &mut Remote<'_>) -> io::Result<u64> {
    match op {
        1 => {
            let resume = if input.is_empty() {
                None
            } else {
                Some(serde_json::from_slice(input)?)
            };
            let packet = serde_json::to_vec(&Fetch {
                version: 1,
                format: 1,
                resume,
            })?;
            peer.write_all(&packet)?;
            Ok(0)
        }
        2 => {
            let packet: Fetch = serde_json::from_slice(input)?;
            if packet.version != 1 || packet.format != 1 {
                return Err(io::Error::other("incompatible replication protocol"));
            }
            match packet.resume {
                Some(token) => peer.call(2, &serde_json::to_vec(&token)?, extension_api::reject),
                None => peer.call(1, &[], extension_api::reject),
            }
        }
        3 => {
            let mut delay = 250;
            loop {
                let mut progress = false;
                let result = peer.call(3, &[], |op, _, _, _| {
                    if op != 1 {
                        return Err(io::Error::other("invalid progress notification"));
                    }
                    progress = true;
                    Ok(0)
                });
                if result.is_ok() {
                    return Ok(0);
                }
                if progress {
                    delay = 250
                }
                if peer.call(4, &u64::to_be_bytes(delay), extension_api::reject)? != 0 {
                    return Ok(0);
                }
                delay = (delay * 2).min(10_000);
            }
        }
        _ => Err(io::Error::other("unknown replication operation")),
    }
}
package!(REPLICATION, run);
