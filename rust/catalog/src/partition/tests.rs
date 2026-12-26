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

use super::*;

fn array_partitions(ty: Oid, strategy: Strategy) -> PartitionMap {
    PartitionMap {
        strategy,
        slots: vec![0],
        sources: vec![keys::Source::Slot(0)],
        names: vec![Some("a".into())],
        relation_oid: Oid(12345),
        relation: "p".into(),
        key_label: "a".into(),
        types: vec![ty],
        orders: vec![KeyOrder::Array(ty)],
        items: Vec::new(),
        default: None,
    }
}

fn array(text: &str) -> Datum {
    Datum::Text(text.as_bytes().to_vec())
}

#[test]
fn numeric_array_partitions_follow_sql_total_order() {
    let map = array_partitions(Oid::NUMERIC_ARRAY, Strategy::Range);
    let large = format!("{{1{}}}", "0".repeat(32_767));
    for pair in [
        "{}",
        "{-Infinity}",
        "{-10000000000}",
        "{-2}",
        "{0}",
        "[0:0]={2}",
        "{2.000}",
        "{{2}}",
        "{2,1}",
        "{10}",
        &large,
        "{Infinity}",
        "{NaN}",
        "{NULL}",
    ]
    .windows(2)
    {
        assert_eq!(
            map.compare(&[array(pair[0])], &[array(pair[1])]).unwrap(),
            Ordering::Less,
            "array lengths {} and {}",
            pair[0].len(),
            pair[1].len(),
        );
    }
}

#[test]
fn array_hash_partitions_match_equal_keys_and_route_across_moduli() {
    // Expected buckets are fixed independently of the routing and constraint checks.
    for (ty, left, right, bucket) in [
        (
            Oid::NUMERIC_ARRAY,
            "{1.0,NULL,0.0001}",
            "{1.0000,NULL,0.000100}",
            1,
        ),
        (Oid::NUMERIC_ARRAY, "{0}", "{-0.00}", 30),
        (Oid::FLOAT4_ARRAY, "{-0,NaN,1.1}", "{0,NaN,1.10000001}", 17),
        (Oid::FLOAT8_ARRAY, "{-0,NaN,1.1}", "{0,NaN,1.10}", 1),
    ] {
        let mut map = array_partitions(ty, Strategy::Hash);
        map.items = [(2, 0), (32, 1), (32, 17)]
            .into_iter()
            .map(|(modulus, remainder)| (Oid(100 + remainder), Bound::Hash { modulus, remainder }))
            .collect();
        assert_eq!(
            map.compare(&[array(left)], &[array(right)]).unwrap(),
            Ordering::Equal
        );
        let expected = Oid(if bucket % 2 == 0 { 100 } else { 100 + bucket });
        for text in [left, right] {
            assert!(map.hash_matches(&[array(text)], 32, bucket).unwrap());
            let row = [ScalarValue::binary(text.as_bytes().into())];
            assert_eq!(map.route(&row).unwrap(), expected);
        }
        assert!(matches!(
            map.hash_matches(&[array("{1,bad}")], 2, 0),
            Err(Error::InvalidPartition)
        ));
    }
}
