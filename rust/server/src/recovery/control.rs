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

//! Authoritative local role. A signed handoff names exactly one successor
//! and one verified WAL boundary. Credentials never enter a physical image.
use super::invalid;
use file_io::{BindingRequirement, Directory};
use ring::signature::{self, Ed25519KeyPair, KeyPair};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Debug)]
pub(super) struct History {
    pub dataset: [u8; 16],
    pub generation: u64,
    pub writer: [u8; 32],
}
#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Debug)]
pub(super) struct Cut {
    pub history: History,
    pub position: [u64; 5],
}

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Handoff {
    pub cut: Cut,
    pub successor: [u8; 32],
}

#[derive(Serialize, Deserialize)]
pub(super) struct Proof {
    pub handoff: Handoff,
    signature: Vec<u8>,
}

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Intent {
    Initializing,
    Installing,
    Writable,
    Following,
    Fenced(Handoff),
    Promoting(Handoff),
}

#[derive(Serialize, Deserialize)]
pub(super) struct Control {
    version: u32,
    secret: [u8; 32],
    pub history: History,
    pub parent: Option<Cut>,
    selected: Option<u64>,
    pub intent: Intent,
}
fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut id = [0; N];
    getrandom::fill(&mut id).map_err(|_| invalid("random identity unavailable"))?;
    Ok(id)
}
pub(super) fn sync(dir: &Path) -> io::Result<()> {
    Directory::open_with(dir, BindingRequirement::ResolvedPathAllowed)?.sync()
}
fn sign_key(seed: &[u8; 32]) -> io::Result<Ed25519KeyPair> {
    Ed25519KeyPair::from_seed_unchecked(seed).map_err(|_| invalid("invalid local identity"))
}
fn message(h: &Handoff) -> io::Result<Vec<u8>> {
    let mut b = b"row-handoff/v1\0".to_vec();
    serde_json::to_writer(&mut b, h)?;
    Ok(b)
}

// Before the first WAL and block headers are published, there can be
// staging files but no durable database identity to recover. Never infer
// write authority from the absence of one particular published file.
fn only_bootstrap_files(root: &Path) -> io::Result<bool> {
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let relative = path
                .strip_prefix(root)
                .map_err(|_| invalid("invalid storage path"))?;
            if dir == root && relative != Path::new("1") && relative != Path::new("2") {
                if entry.file_name().to_string_lossy().starts_with("store-") {
                    return Ok(false);
                }
                continue;
            }
            let kind = entry.file_type()?;
            if kind.is_dir() && ["1", "1/wal", "2"].iter().any(|p| relative == Path::new(p)) {
                dirs.push(path);
            } else if !kind.is_file()
                || ![
                    "2/catalog.format",
                    "2/sstables.initializing",
                    "1/wal/manifest.initializing",
                ]
                .iter()
                .any(|p| relative == Path::new(p))
            {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

impl Control {
    pub fn load(root: &Path) -> io::Result<Option<Self>> {
        let bytes = match fs::read(root.join("instance.control")) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if !only_bootstrap_files(root)? {
                    return Err(invalid("missing role on initialized storage"));
                }
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        let (hash, record) = bytes
            .split_at_checked(32)
            .ok_or_else(|| invalid("truncated control record"))?;
        if Sha256::digest(record).as_slice() != hash {
            return Err(invalid("corrupt control record"));
        }
        let value: Self = serde_json::from_slice(record)?;
        if value.version != 1
            || (matches!(value.intent, Intent::Initializing | Intent::Writable)
                && value.id()? != value.history.writer)
        {
            return Err(invalid("invalid writer identity or control version"));
        }
        Ok(Some(value))
    }
    pub fn fresh() -> io::Result<Self> {
        let secret = random()?;
        let writer = sign_key(&secret)?.public_key().as_ref().try_into().unwrap();
        Ok(Self {
            version: 1,
            secret,
            history: History {
                writer,
                generation: 1,
                dataset: random()?,
            },
            parent: None,
            selected: None,
            intent: Intent::Initializing,
        })
    }
    pub fn id(&self) -> io::Result<[u8; 32]> {
        Ok(sign_key(&self.secret)?
            .public_key()
            .as_ref()
            .try_into()
            .unwrap())
    }
    pub fn active(&self, root: &Path) -> PathBuf {
        self.selected
            .map_or_else(|| root.to_owned(), |n| root.join(format!("store-{n:016x}")))
    }
    pub fn stage(&mut self, root: &Path) -> io::Result<PathBuf> {
        self.selected = Some(u64::from_be_bytes(random()?));
        self.intent = Intent::Installing;
        self.save(root)?;
        let stage = self.active(root);
        fs::create_dir(&stage)?;
        sync(root)?;
        Ok(stage)
    }
    pub fn save(&self, root: &Path) -> io::Result<()> {
        let bytes = serde_json::to_vec(self)?;
        let mut temp = tempfile::Builder::new()
            .prefix(".role-")
            .tempfile_in(root)?;
        temp.write_all(&Sha256::digest(&bytes))?;
        temp.write_all(&bytes)?;
        temp.as_file().sync_all()?;
        temp.persist(root.join("instance.control"))
            .map_err(|e| e.error)?;
        sync(root)
    }
    pub fn fence(&mut self, root: &Path, handoff: Handoff, path: &Path) -> io::Result<()> {
        if self.intent != Intent::Writable && self.intent != Intent::Fenced(handoff) {
            return Err(invalid("conflicting fence"));
        }
        if handoff.successor == self.id()? || self.history != handoff.cut.history {
            return Err(invalid("invalid successor"));
        }
        self.intent = Intent::Fenced(handoff);
        self.save(root)?;
        let signature = sign_key(&self.secret)?
            .sign(&message(&handoff)?)
            .as_ref()
            .to_vec();
        let mut file = File::create_new(path)?;
        serde_json::to_writer(&mut file, &Proof { handoff, signature })?;
        file.sync_all()?;
        sync(
            path.parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new(".")),
        )
    }
    pub fn promote(&mut self, root: &Path, proof: Proof, local: Cut) -> io::Result<()> {
        let h = proof.handoff;
        if self.intent != Intent::Following && self.intent != Intent::Promoting(h) {
            return Err(invalid("not following"));
        }
        if h.successor != self.id()? || h.cut != local || self.history != h.cut.history {
            return Err(invalid(
                "handoff does not match follower identity or durable cut",
            ));
        }
        signature::UnparsedPublicKey::new(&signature::ED25519, self.history.writer)
            .verify(&message(&h)?, &proof.signature)
            .map_err(|_| invalid("unverified writer fence"))?;
        self.intent = Intent::Promoting(h);
        self.save(root)?;
        self.parent = Some(local);
        self.history.writer = self.id()?;
        self.history.generation = self
            .history
            .generation
            .checked_add(1)
            .ok_or_else(|| invalid("history exhausted"))?;
        self.intent = Intent::Writable;
        self.save(root)
    }
}
