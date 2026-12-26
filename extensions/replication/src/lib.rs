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

//! Wire negotiation, snapshot versus suffix routing and catch-up policy.
wit_bindgen::generate!({ path: "../wit", world: "replication" });
use oceanbase::recovery::network;

struct Replication;
const VERSION: &[u8] = b"ROW\x01";

impl Guest for Replication {
    fn serve(header: Vec<u8>) -> bool {
        match header.strip_prefix(VERSION) {
            Some([0]) => network::send_image(),
            Some([1, resume @ ..]) if !resume.is_empty() => network::send_wal(resume),
            _ => return false,
        }
        true
    }

    fn pull(resume: Option<Vec<u8>>) {
        let mut request = VERSION.to_vec();
        if let Some(cursor) = resume {
            request.push(1);
            request.extend(cursor);
            network::apply(network::fetch(&request));
        } else {
            request.push(0);
            network::install(network::fetch(&request));
        }
    }

    fn schedule(interval_ms: u64, failures: u32, pending: u64, age_ms: u64) -> bool {
        let delay = if failures == 0 {
            interval_ms
        } else {
            (250_u64 << (failures - 1).min(6)).min(10_000)
        };
        if pending >= 16 << 20 || (pending > 0 && age_ms >= 30_000) {
            network::checkpoint();
        }
        network::wait(delay)
    }
}

export!(Replication);
