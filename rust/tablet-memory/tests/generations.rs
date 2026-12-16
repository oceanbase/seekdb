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

use std::time::{Duration, Instant};
use tablet_memory::Tablet;

#[test]
fn reserved_write_prevents_rotation_and_old_cursors_never_see_new_slots() {
    let mut tablet = Tablet::<u32>::default();
    let pin = tablet.write_pin();
    let drain = tablet.drain().unwrap();
    assert!(tablet.active().draining());
    assert!(tablet.freeze(None).is_err());
    tablet.active().write().unwrap().reserve(b"middle", true);
    drop(pin);
    drain.wait_until(Instant::now() + Duration::from_secs(1));
    let mut first = tablet.freeze(Some(10)).unwrap().unwrap();
    drop(drain);
    assert!(!tablet.active().draining());
    assert!(tablet.active().read().unwrap().get(b"middle").is_none());
    {
        let mut rows = tablet.active().write().unwrap();
        for key in [b"middle".as_slice(), b"after", b"tail"] {
            assert!(rows.reserve(key, true).1);
        }
    }
    let mut second = tablet.freeze(Some(20)).unwrap().unwrap();
    let initial = first.page(1).unwrap();
    assert_eq!(initial[0].0.as_ref(), b"middle");
    assert_eq!(initial[0].1.len(), 1);
    assert!(first.page(1).is_none());
    let merged = second.page(3).unwrap();
    assert_eq!(merged.len(), 3);
    assert_eq!(merged[1].0.as_ref(), b"middle");
    assert_eq!(merged[1].1.len(), 2);
    drop((first, second));
    assert!(tablet.detach_decided(9).is_empty());
    assert_eq!(tablet.detach_decided(10).len(), 1);
    assert_eq!(tablet.read().lookup(b"middle").count(), 1);
    assert_eq!(tablet.detach_decided(20).len(), 1);
    assert!(tablet.prune());
}
