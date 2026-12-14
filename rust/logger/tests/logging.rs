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

use logger::Logger;
use std::fs;

fn emit() {
    tracing::debug!("debug message");
    tracing::debug!(target: "unrelated", "filtered message");
}

#[test]
fn reload_rotate_and_drain() {
    for invalid in ["", "bogus", "info,wal=", "info,=debug"] {
        assert!(invalid.parse::<logger::Filter>().is_err());
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    fs::write(path.join("seekdb.log.keep"), "unrelated").unwrap();
    let logger = Logger::start(path, "info".parse().unwrap(), 200, 2).unwrap();
    emit();
    logger.set_filter("info,logging=debug".parse().unwrap());
    for _ in 0..12 {
        tracing::info!("rotate");
    }
    let _session = tracing::info_span!("session", session_id = 42).entered();
    emit();
    drop(logger);
    let active = fs::read_to_string(path.join("seekdb.log")).unwrap();
    assert!(active.contains("session_id=42"));
    assert!(active.contains("logging: debug message"));
    assert!(!active.contains("filtered message"));
    assert_eq!(
        fs::read_to_string(path.join("seekdb.log.keep")).unwrap(),
        "unrelated"
    );
    assert_eq!(fs::read_dir(path).unwrap().count(), 3);
}
