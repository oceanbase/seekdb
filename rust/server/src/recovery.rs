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

//! Role selection and exclusive offline jobs. Called under the instance
//! lock, before any writer or SQL maintenance is admitted.
mod control;
mod live;
mod objects;
use crate::instance::Instance;
use control::{sync, Control, Cut, Handoff, History, Intent, Proof};
use extension_api::Provider;
use extension_host::Packages;
use serde::Deserialize;
use sql::{RowDirectory, RowStore};
use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

fn invalid(s: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, s.to_owned())
}
fn db_error(e: impl std::fmt::Debug) -> io::Error {
    io::Error::other(format!("{e:?}"))
}
fn required(package: Option<Provider>) -> io::Result<Provider> {
    package.ok_or_else(|| invalid("missing explicitly enabled native package"))
}

#[derive(Deserialize, Default)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Job {
    #[default]
    Serve,
    Source {
        rpc: PathBuf,
    },
    Seed {
        rpc: PathBuf,
    },
    Follow {
        rpc: PathBuf,
        interval_ms: u64,
        workflow: Option<live::Workflow>,
    },
    ContinuousArchive {
        directory: PathBuf,
        interval_ms: u64,
    },
    Status,
    Backup {
        destination: PathBuf,
    },
    Archive {
        destination: PathBuf,
        from: Cut,
    },
    Restore {
        base: PathBuf,
        #[serde(default)]
        archives: Vec<PathBuf>,
        target: Option<u64>,
        #[serde(default)]
        following: bool,
    },
    Apply {
        archive: PathBuf,
    },
    Fence {
        successor: [u8; 32],
        proof: PathBuf,
        final_archive: Option<(PathBuf, Cut)>,
    },
    Promote {
        proof: PathBuf,
    },
}

pub(super) struct Service {
    pub instance: Instance,
    pub data: PathBuf,
    pub passive: bool,
    history: History,
    job: Job,
}

impl Service {
    pub fn start(&mut self, packages: Packages) -> io::Result<Option<live::Worker>> {
        live::start(
            std::mem::take(&mut self.job),
            self.instance.main.clone(),
            self.data.clone(),
            self.history,
            packages,
        )
    }
}

fn report(control: &Control, db: &RowStore, passive: bool) -> io::Result<()> {
    let position = db.physical_position().map_err(db_error)?;
    let (applied_lsn, readable_scn) = if passive {
        db.applied_position().map_err(db_error)?
    } else {
        (position[0], position[2])
    };
    println!(
        "{}",
        serde_json::json!({"role":control.intent,"instance":control.id()?,"cut":Cut{history:control.history,position},"parent":control.parent,"applied_lsn":applied_lsn,"readable_scn":readable_scn})
    );
    Ok(())
}

fn install(
    owner: &File,
    root: &Path,
    control: &mut Control,
    packages: &Packages,
    base: &Path,
    online: bool,
    archives: &[PathBuf],
    target: Option<u64>,
    following: bool,
) -> io::Result<()> {
    let stage = control.stage(root)?;
    let directory = RowDirectory::open(&stage.join("2"), true).map_err(db_error)?;
    let metadata = kv_api::Store::new(kv::KVStore::open(stage.join("1")).map_err(db_error)?);
    let restore = |input: &mut dyn io::Read| {
        objects::receive(input, None, |r| {
            directory.install_image(metadata, r).map_err(db_error)
        })
    };
    let provider = required(packages.backup)?;
    let mut cut = if online {
        live::seed(packages, base, restore)?
    } else {
        objects::object(provider, base, 2, |input| restore(input))?
    };
    for (i, archive) in archives.iter().enumerate() {
        let bound = if i + 1 == archives.len() {
            target
        } else {
            None
        };
        cut = objects::object(provider, archive, 2, |input| {
            objects::receive(input, Some(cut), |r| {
                directory.install_wal(r, bound).map_err(db_error)
            })
        })?;
    }
    if target.is_some_and(|scn| scn != cut.position[2]) {
        return Err(invalid(&format!(
            "target is not an exact group boundary, staged SCN {}",
            cut.position[2]
        )));
    }
    // Verify the actual local files through normal paged recovery with WAL
    // append fenced, including the SQL catalog, before selecting the generation.
    let instance =
        Instance::open_locked(owner.try_clone()?, &stage, false, true).map_err(db_error)?;
    instance
        .main
        .validate_recovery(following)
        .map_err(db_error)?;
    if instance.main.physical_position().map_err(db_error)? != cut.position {
        return Err(invalid("installed tail mismatch"));
    }
    if following {
        control.history = cut.history;
        control.intent = Intent::Following;
    } else {
        control.intent = Intent::Writable;
        File::create_new(stage.join(".server-running"))?.sync_all()?;
    }
    control.parent = Some(cut);
    sync(&stage)?;
    control.save(root)?;
    report(control, &instance.main, true)
}

pub(super) fn open(
    root: &Path,
    path: Option<&Path>,
    packages: &Packages,
) -> io::Result<Option<Service>> {
    let owner = Instance::lock(root)?;
    let current = Control::load(root)?;
    let job = if let Some(p) = path {
        serde_json::from_slice(&fs::read(p)?)?
    } else {
        Job::default()
    };
    if let Job::Seed { rpc } = &job {
        if current.is_some_and(|r| r.intent != Intent::Installing) {
            return Err(invalid("seed requires empty storage"));
        }
        install(
            &owner,
            root,
            &mut Control::fresh()?,
            packages,
            rpc,
            true,
            &[],
            None,
            true,
        )?;
        return Ok(None);
    }
    if let Job::Restore {
        base,
        archives,
        target,
        following,
    } = job
    {
        if current.is_some_and(|r| r.intent != Intent::Installing) {
            return Err(invalid("restore requires empty storage"));
        }
        install(
            &owner,
            root,
            &mut Control::fresh()?,
            packages,
            &base,
            false,
            &archives,
            target,
            following,
        )?;
        return Ok(None);
    }
    if let Job::Follow { interval_ms, .. } | Job::ContinuousArchive { interval_ms, .. } = &job {
        if !(100..=60_000).contains(interval_ms) {
            return Err(invalid("interval_ms must be between 100 and 60000"));
        }
    }
    let mut control = match current {
        Some(c) => c,
        None if matches!(
            job,
            Job::Serve | Job::Source { .. } | Job::ContinuousArchive { .. }
        ) =>
        {
            let c = Control::fresh()?;
            c.save(root)?;
            c
        }
        None => return Err(invalid("missing initialized database")),
    };
    if control.intent == Intent::Installing {
        return Err(invalid("incomplete installation, repeat restore"));
    }
    let data = control.active(root);
    let initializing = control.intent == Intent::Initializing;
    let writer = control.intent == Intent::Writable;
    let passive = match &job {
        Job::Serve | Job::Source { .. } | Job::ContinuousArchive { .. }
            if writer || initializing =>
        {
            false
        }
        Job::Serve | Job::Follow { .. } if control.intent == Intent::Following => true,
        Job::Status if !initializing => true,
        Job::Backup { .. } | Job::Archive { .. } if writer => true,
        Job::Apply { .. } if control.intent == Intent::Following => true,
        Job::Promote { .. }
            if matches!(control.intent, Intent::Following | Intent::Promoting(_)) =>
        {
            true
        }
        Job::Fence { .. } if writer || matches!(control.intent, Intent::Fenced(_)) => true,
        _ => return Err(invalid("durable role forbids requested operation")),
    };
    let mut instance =
        Instance::open_locked(owner, &data, initializing, passive).map_err(|error| {
            io::Error::other(format!("open data_directory {}: {error}", data.display()))
        })?;
    if initializing {
        control.intent = Intent::Writable;
        control.save(root)?;
    }
    if let Some(wasm) = packages.wasm {
        instance.main.enable_wasm(wasm)?
    }
    let db = &instance.main;
    let current_cut = || -> io::Result<Cut> {
        Ok(Cut {
            history: control.history,
            position: db.physical_position().map_err(db_error)?,
        })
    };
    let export = |destination: &Path, from: Option<Cut>| {
        objects::object(required(packages.backup)?, destination, 1, |out| {
            objects::send(db, control.history, from, out)
        })
    };
    match job {
        Job::Serve | Job::Follow { .. } | Job::Source { .. } | Job::ContinuousArchive { .. } => {
            if passive {
                db.validate_recovery(true).map_err(db_error)?
            }
            return Ok(Some(Service {
                instance,
                data,
                passive,
                job,
                history: control.history,
            }));
        }
        Job::Status => {}
        Job::Backup { destination } => {
            export(&destination, None)?;
        }
        Job::Archive { destination, from } => {
            export(&destination, Some(from))?;
        }
        Job::Apply { archive } => {
            objects::object(required(packages.backup)?, &archive, 2, |r| {
                objects::receive(r, Some(current_cut()?), |input| {
                    db.follow_wal(input).map_err(db_error)
                })
            })?;
            db.validate_recovery(true).map_err(db_error)?;
        }
        Job::Fence {
            successor,
            proof,
            final_archive,
        } => {
            // The directory lock excludes the previous server and all sessions.
            // This process only opened a passive reader and will not append.
            let cut = current_cut()?;
            if let Some((path, from)) = final_archive {
                if export(&path, Some(from))? != cut {
                    return Err(invalid("unstable final cut"));
                }
            }
            control.fence(root, Handoff { cut, successor }, &proof)?;
        }
        Job::Promote { proof } => {
            db.validate_recovery(true).map_err(db_error)?;
            let proof: Proof = serde_json::from_slice(&fs::read(proof)?)?;
            let cut = current_cut()?;
            control.promote(root, proof, cut)?;
        }
        Job::Restore { .. } | Job::Seed { .. } => unreachable!(),
    }
    report(&control, db, passive)?;
    Ok(None)
}
