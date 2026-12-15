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

mod architecture;
mod public_api;

use std::error::Error;
use std::process::ExitCode;

use cargo_metadata::{CargoOpt, MetadataCommand};

fn run() -> Result<(), Box<dyn Error>> {
    if std::env::args().nth(1).as_deref() == Some("--init") {
        return public_api::install();
    }
    // RefPact runs its own unlocked metadata query. Check the product lockfile first.
    let metadata = MetadataCommand::new()
        .features(CargoOpt::AllFeatures)
        .other_options(["--locked".into()])
        .exec()?;
    eprintln!("Checking workspace dependencies");
    let workspace = refpact::Workspace::options(&metadata.workspace_root)
        .reading_dependencies()
        .load()?;
    architecture::check(&workspace)?;
    public_api::check(&metadata, &workspace)
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Architecture check failed: {error}");
            ExitCode::FAILURE
        }
    }
}
