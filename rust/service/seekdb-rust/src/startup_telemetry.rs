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

use http_client::{Client, Protocols, RequestOptions};
use local::telemetry::{Delivery, Outbox};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use storage_io::ffi::{
    bootstrap_telemetry_schema, read_bootstrap_telemetry_facts, BootstrapTelemetryFacts,
};

const ENDPOINT: &str = "https://openwebapi.oceanbase.com/api/web/oceanbase/report";
const SCHEMA_VERSION: u32 = 6;
static DELIVERY: Mutex<()> = Mutex::new(());

pub(super) fn report(store: &local::Store, embedded: bool) -> i32 {
    match report_startup(store, embedded) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("seekdb: startup telemetry: {error}");
            -4016
        }
    }
}

fn report_startup(store: &local::Store, embedded: bool) -> Result<(), String> {
    let _guard = DELIVERY.lock().map_err(|error| error.to_string())?;
    let outbox = Outbox::new(store, bootstrap_telemetry_schema())
        .map_err(|error| format!("open delivery state: {error:?}"))?;
    let event = match outbox.read().map_err(|error| format!("read delivery state: {error:?}"))? {
        Some(event) => event,
        None => {
            let payload = payload(embedded)?.into_bytes();
            outbox.enqueue(payload.clone())
                .map_err(|error| format!("save pending report: {error:?}"))?;
            Delivery { payload, sent: false }
        }
    };
    if event.sent || std::env::var_os("TELEMETRY_ENABLED").is_some_and(|value| value == "false") {
        return Ok(());
    }

    // The persisted payload is copied out of its snapshot before starting HTTP.
    let client = Client::new(ENDPOINT.to_owned(), RequestOptions {
        headers: vec!["Content-Type: application/json".to_owned()],
        timeout: Duration::from_secs(1),
        connect_timeout: Duration::from_secs(1),
        protocols: Protocols::HttpsOnly,
        follow_redirects: true,
        max_redirects: 3,
        verify_peer: false,
        verify_host: true,
        discard_body: true,
        accept_encoding: None,
    });
    let response = client.post(&event.payload)
        .map_err(|error| format!("send pending report: {}", error.message))?;
    if !(200..300).contains(&response.status) {
        return Err(format!("report endpoint returned HTTP {}", response.status));
    }
    outbox.acknowledge().map_err(|error| format!("acknowledge delivery: {error:?}"))
}

fn payload(embedded: bool) -> Result<String, String> {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH)
        .map_err(|error| error.to_string())?;
    let created_at = i64::try_from(elapsed.as_micros()).map_err(|error| error.to_string())?;
    let mut facts = BootstrapTelemetryFacts {
        instance_id: String::new(),
        server_version: String::new(),
        os: String::new(),
        os_version: String::new(),
        cpu: String::new(),
        host_hash: String::new(),
        host_cpus: 0,
        instance_cpus: 0,
        host_memory: String::new(),
        memory_limit: String::new(),
        log_disk: String::new(),
        data_file: String::new(),
    };
    let status = read_bootstrap_telemetry_facts(&mut facts);
    if status != 0 {
        return Err(format!("read instance facts: engine error {status}"));
    }
    let reporter = std::env::var_os("REPORTER")
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_else(|| if embedded { "embed" } else { "server" }.to_owned());

    Ok(format!(
        concat!(
            r#"{{"component":"seekdb","content":{{"#,
            r#""id":{},"version":{},"reporter":{},"event":"bootstraped","telemetryVersion":{},"#,
            r#""host":{{"os":{},"osVersion":{},"cpu":{},"cpuCount":{},"memorySize":{}}},"#,
            r#""instance":{{"hostHash":{},"port":{},"createTimestamp":{}}},"#,
            r#""resource":{{"cpuCount":{},"memoryLimit":{},"logDiskSize":{},"dataFileSize":{}}}"#,
            "}}}}"
        ),
        quote(&facts.instance_id), quote(&facts.server_version), quote(&reporter), SCHEMA_VERSION,
        quote(&facts.os), quote(&facts.os_version), quote(&facts.cpu), facts.host_cpus,
        quote(&facts.host_memory), quote(&facts.host_hash), config::config::mysql_port(), created_at,
        facts.instance_cpus, quote(&facts.memory_limit), quote(&facts.log_disk),
        quote(&facts.data_file),
    ))
}

fn quote(value: &str) -> String {
    let mut escaped = Vec::new();
    json::format::append_string(value.as_bytes(), true, &mut escaped);
    String::from_utf8(escaped).expect("JSON escaping preserves UTF-8")
}
