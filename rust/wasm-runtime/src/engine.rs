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

use std::{path::PathBuf, sync::OnceLock};
use wasmtime::{Cache, CacheConfig, Config, Engine, StoreLimits, StoreLimitsBuilder};

#[derive(Default)]
pub(super) struct Engines {
    directory: Option<PathBuf>,
    cache: OnceLock<Option<Cache>>,
    optimized: OnceLock<anyhow::Result<Engine>>,
    unoptimized: OnceLock<anyhow::Result<Engine>>,
}

impl Engines {
    pub fn new(directory: PathBuf) -> Self {
        Self {
            directory: Some(directory),
            ..Self::default()
        }
    }
    pub fn scalar(&self) -> anyhow::Result<&Engine> {
        self.engine(false)
    }
    pub fn language(&self) -> anyhow::Result<&Engine> {
        self.engine(cfg!(debug_assertions))
    }

    fn engine(&self, unoptimized: bool) -> anyhow::Result<&Engine> {
        let slot = if unoptimized {
            &self.unoptimized
        } else {
            &self.optimized
        };
        slot.get_or_init(|| {
            let mut config = Config::new();
            config
                .wasm_component_model(true)
                .max_wasm_stack(512 << 10)
                .epoch_interruption(true);
            if unoptimized {
                config.cranelift_opt_level(wasmtime::OptLevel::None);
            }
            let cache = self.cache.get_or_init(|| {
                let directory = self.directory.as_ref()?;
                // Cache contents are executable. Only use a private directory
                // under the administrator-owned data directory. A read-only
                // or unavailable cache must not prevent compilation.
                let mut builder = std::fs::DirBuilder::new();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    builder.mode(0o700);
                }
                builder.recursive(true).create(directory).ok()?;
                let metadata = directory.symlink_metadata().ok()?;
                if !metadata.is_dir() {
                    return None;
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if metadata.mode() & 0o077 != 0 {
                        return None;
                    }
                }
                let mut settings = CacheConfig::new();
                settings.with_directory(directory.canonicalize().ok()?);
                Cache::new(settings).ok()
            });
            config.cache(cache.clone());
            let engine = Engine::new(&config)?;
            // Epochs only schedule cancellation checks. No tick count limits execution.
            let weak = engine.weak();
            std::thread::Builder::new()
                .name("wasm-epoch".into())
                .spawn(move || {
                    loop {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                        let Some(engine) = weak.upgrade() else { break };
                        engine.increment_epoch();
                    }
                })?;
            Ok(engine)
        })
        .as_ref()
        .map_err(|e| anyhow::anyhow!("{e:#}"))
    }
}

pub(super) fn limits(bytes: usize) -> StoreLimits {
    StoreLimitsBuilder::new()
        .memory_size(bytes)
        .memories(1)
        .instances(16)
        .tables(4)
        .table_elements(16384)
        .build()
}
