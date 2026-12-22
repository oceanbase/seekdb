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

//! A prepared GIS component owns only code. Each execution owns a fresh store.
use anyhow::ensure;
#[cfg(feature = "bundled")]
use wasmtime::Config;
#[cfg(feature = "bundled")]
use wasmtime::component::{Component, Linker};
use wasmtime::{Engine, Result, Store, StoreLimits, StoreLimitsBuilder};

wasmtime::component::bindgen!({path: "../../plugins/wasm/wit", world: "gis-plugin"});
use exports::database::plugin::scalar::Column;
pub use exports::database::plugin::scalar::{CallError, Geometry};
pub use exports::database::plugin::spatial_index::{
    Bounds, Covering, CoveringKind, ReferenceSystem,
};
pub use wasmtime::{Error, Trap};

pub struct Module {
    engine: Engine,
    prepared: GisPluginPre<StoreLimits>,
}

pub struct Execution {
    store: Store<StoreLimits>,
    instance: GisPlugin,
}

impl Module {
    #[cfg(feature = "bundled")]
    fn prepare(bytes: &[u8]) -> Result<Self> {
        let mut config = Config::new();
        config.wasm_component_model(true).consume_fuel(true);
        let engine = Engine::new(&config)?;
        let component = Component::from_binary(&engine, bytes)?;
        let mut linker = Linker::new(&engine);
        // Rust's WASIp2 standard library declares imports even for pure computation.
        // No WASI implementation or ambient authority is supplied.
        linker.define_unknown_imports_as_traps(&component)?;
        let prepared = GisPluginPre::new(linker.instantiate_pre(&component)?)?;
        let module = Self { engine, prepared };
        let mut execution = module.start()?;
        let manifest = execution
            .instance
            .database_plugin_scalar()
            .call_manifest(&mut execution.store)?;
        ensure!(
            manifest == include_str!("../../../plugins/wasm/gis/manifest.toml"),
            "GIS manifest mismatch"
        );
        Ok(module)
    }

    pub fn start(&self) -> Result<Execution> {
        let limits = StoreLimitsBuilder::new()
            .memory_size(16 << 20)
            .memories(1)
            .table_elements(16384)
            .tables(2)
            .instances(8)
            .build();
        let mut store = Store::new(&self.engine, limits);
        store.limiter(|limits| limits);
        store.set_fuel(1_000_000_000)?;
        let instance = self.prepared.instantiate(&mut store)?;
        Ok(Execution { store, instance })
    }
}

#[cfg(feature = "bundled")]
pub fn bundled() -> Result<&'static Module> {
    static MODULE: std::sync::OnceLock<Result<Module>> = std::sync::OnceLock::new();
    MODULE
        .get_or_init(|| {
            Module::prepare(include_bytes!(concat!(
                env!("OUT_DIR"),
                "/wasm32-wasip2/release/gis_component.wasm"
            )))
        })
        .as_ref()
        .map_err(|e| wasmtime::Error::msg(format!("{e:#}")))
}

/// IDs in the bundled manifest. The two XY functions intentionally share an ABI.
#[derive(Clone, Copy)]
#[repr(u32)]
pub enum Constructor {
    Point = 1,
    MakePoint = 2,
    MakePointZ = 3,
    Envelope = 4,
}

impl Execution {
    pub fn construct(
        &mut self,
        function: Constructor,
        input: &[&[Option<f64>]],
    ) -> Result<Vec<Option<Geometry>>> {
        let (arity, tag, size) = match function {
            Constructor::Point | Constructor::MakePoint => (2, 1u32, 21),
            Constructor::MakePointZ => (3, 1001, 29),
            Constructor::Envelope => (4, 3, 93),
        };
        ensure!(input.len() == arity, "invalid GIS arguments");
        let n = input[0].len();
        ensure!(
            n <= 4096 && input.iter().all(|c| c.len() == n),
            "invalid GIS batch"
        );
        if (0..n).all(|i| input.iter().any(|c| c[i].is_none())) {
            return Ok(vec![None; n]);
        }
        let args: Vec<_> = input.iter().map(|c| Column::Doubles(c.to_vec())).collect();
        let result = self.instance.database_plugin_scalar().call_invoke(
            &mut self.store,
            function as u32,
            n as u32,
            &args,
        )??;
        let Column::Geometries(out) = result else {
            anyhow::bail!("expected geometries")
        };
        ensure!(out.len() == n, "invalid GIS result length");
        for (i, value) in out.iter().enumerate() {
            ensure!(
                value.is_none() == input.iter().any(|c| c[i].is_none()),
                "invalid GIS null bitmap"
            );
            if let Some(g) = value {
                ensure!(
                    g.srid == 0
                        && g.wkb.len() == size
                        && g.wkb[0] == 1
                        && g.wkb[1..5] == tag.to_le_bytes()
                        && spatial_covering::Geometry::from_wkb(&g.wkb).is_ok(),
                    "malformed GIS result"
                );
            }
        }
        Ok(out)
    }

    pub fn intersects(&mut self, left: &Geometry, right: &Geometry) -> Result<bool> {
        ensure!(
            left.wkb.len() <= 93 && right.wkb.len() <= 93,
            "unsupported geometry"
        );
        let args = [left, right].map(|g| Column::Geometries(vec![Some(g.clone())]));
        match self
            .instance
            .database_plugin_scalar()
            .call_invoke(&mut self.store, 5, 1, &args)??
        {
            Column::Booleans(v) if v.len() == 1 => {
                v[0].ok_or_else(|| anyhow::anyhow!("unexpected NULL"))
            }
            _ => anyhow::bail!("invalid intersection result"),
        }
    }

    pub fn cover(
        &mut self,
        wkb: &[u8],
        srs: ReferenceSystem,
        kind: CoveringKind,
    ) -> Result<Covering> {
        ensure!(wkb.len() <= 1 << 20, "geometry exceeds covering budget");
        let result = self.instance.database_plugin_spatial_index().call_cover(
            &mut self.store,
            wkb,
            srs,
            kind,
            0.0,
        )??;
        ensure!(
            result.ranges.iter().all(|r| r.start <= r.end),
            "invalid covering range"
        );
        Ok(result)
    }
}

#[cfg(all(test, feature = "bundled"))]
mod tests {
    use super::*;

    #[test]
    fn invalid_inputs_and_limits() -> Result<()> {
        let mut gis = bundled()?.start()?;
        assert!(gis.construct(Constructor::Point, &[&[], &[None]]).is_err());
        assert!(
            gis.construct(Constructor::Point, &[&[None; 4097][..]; 2])
                .is_err()
        );
        let point = gis
            .construct(Constructor::Point, &[&[Some(1.)][..]; 2])?
            .remove(0)
            .unwrap();
        let mut other = point.clone();
        other.srid = 4326;
        assert!(gis.intersects(&point, &other).is_err());
        other.srid = 0;
        other.wkb[1] = 2;
        assert!(gis.intersects(&point, &other).is_err());
        gis.store.set_fuel(0)?;
        assert!(gis.intersects(&point, &point).unwrap_err().is::<Trap>());
        assert!(bundled()?.start()?.intersects(&point, &point)?);
        Ok(())
    }

    #[test]
    fn guest_batch_and_spatial_predicates() -> Result<()> {
        let mut gis = bundled()?.start()?;
        let x = [Some(30.), None, Some(31.)];
        let y = [Some(40.); 3];
        let points = gis.construct(Constructor::MakePoint, &[&x, &y])?;
        assert!(points[1].is_none());
        let point = points[0].as_ref().unwrap();
        let rect = gis.construct(
            Constructor::Envelope,
            &[&[Some(0.)], &[Some(0.)], &[Some(30.)], &[Some(40.)]],
        )?;
        let rect = rect[0].as_ref().unwrap();
        assert!(gis.intersects(point, rect)?);
        assert!(!gis.intersects(points[2].as_ref().unwrap(), rect)?);
        let cover = gis.cover(&point.wkb, ReferenceSystem::Geographic, CoveringKind::Index)?;
        assert_eq!(cover.cells.len(), 1);
        let query = gis.cover(&point.wkb, ReferenceSystem::Geographic, CoveringKind::Query)?;
        assert_eq!(cover.cells, query.cells);
        assert!(cover.rectangle.is_point);
        assert!((cover.rectangle.extent.min_x - 30.).abs() < 1e-10);
        Ok(())
    }
}
