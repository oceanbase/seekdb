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

mod construct;
mod envelope;
mod point;
#[cfg(target_arch = "wasm32")]
mod predicate;

#[cfg(target_arch = "wasm32")]
mod component {
    wit_bindgen::generate!({ path: "../wit", world: "gis-plugin" });
    use exports::database::plugin::scalar::{CallError, Column, Geometry, Guest};

    struct Gis;

    impl Guest for Gis {
        fn manifest() -> String {
            include_str!("../manifest.toml").to_owned()
        }

        fn invoke(id: u32, rows: u32, arguments: Vec<Column>) -> Result<Column, CallError> {
            if id == 5 {
                let [Column::Geometries(left), Column::Geometries(right)] = arguments.as_slice()
                else {
                    return Err(CallError::InvalidArguments);
                };
                if rows > 4096 {
                    return Err(CallError::BatchTooLarge);
                }
                if left.len() != rows as usize || right.len() != left.len() {
                    return Err(CallError::InvalidArguments);
                }
                let values = left
                    .iter()
                    .zip(right)
                    .map(|(a, b)| {
                        let (Some(a), Some(b)) = (a, b) else {
                            return Ok(None);
                        };
                        if a.srid != b.srid {
                            return Err(CallError::InvalidArguments);
                        }
                        super::predicate::intersects(&a.wkb, &b.wkb)
                            .map(Some)
                            .ok_or(CallError::InvalidArguments)
                    })
                    .collect::<Result<_, _>>()?;
                return Ok(Column::Booleans(values));
            }
            let columns = arguments
                .iter()
                .map(|column| match column {
                    Column::Doubles(values) => Ok(values.as_slice()),
                    _ => Err(CallError::InvalidArguments),
                })
                .collect::<Result<Vec<_>, _>>()?;
            let rows = super::construct::batch(id, rows as usize, &columns).map_err(|err| {
                use super::construct::Error;
                match err {
                    Error::BatchTooLarge => CallError::BatchTooLarge,
                    Error::UnknownFunction => CallError::UnknownFunction,
                    Error::InvalidArguments => CallError::InvalidArguments,
                }
            })?;
            Ok(Column::Geometries(
                rows.into_iter()
                    .map(|row| row.map(|wkb| Geometry { srid: 0, wkb }))
                    .collect(),
            ))
        }
    }

    mod spatial_index;

    export!(Gis);
}
