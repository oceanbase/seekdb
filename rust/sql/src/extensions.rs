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

//! Server-managed extension packages. SQL never supplies a filesystem path.
use sql_error::{Diagnostic, SqlState};
use std::{fs, io::Read, path::PathBuf};

#[derive(Default)]
pub(crate) struct Control {
    pub version: String,
    pub language: bool,
    pub module: Option<String>,
    pub comment: Option<String>,
    pub relocatable: bool,
}

fn invalid(message: &str) -> error::Error {
    Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE, message.to_owned()).into()
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

fn root() -> Option<PathBuf> {
    #[cfg(test)]
    if std::env::var_os("SEEKDB_PLUGIN_DIR").is_none() {
        static PACKAGES: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        return Some(
            PACKAGES
                .get_or_init(|| {
                    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
                    let root = repo.join("target/test-plugins");
                    let status = std::process::Command::new("python3")
                        .arg(repo.join("extensions/build_plpgsql.py"))
                        .arg(&root)
                        .status()
                        .expect("build language test package");
                    assert!(
                        status.success(),
                        "building the language test package failed"
                    );
                    root
                })
                .clone(),
        );
    }
    std::env::var_os("SEEKDB_PLUGIN_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::current_exe()
                .ok()?
                .parent()
                .map(|dir| dir.join("plugins"))
        })
}

pub(crate) fn has_package(name: &str) -> bool {
    root().is_some_and(|dir| dir.join(name).exists())
}

fn package_path(name: &str, file: &str) -> error::Result<(PathBuf, fs::Metadata)> {
    if !valid_name(name) {
        return Err(invalid("invalid extension name"));
    }
    let missing = || {
        Diagnostic::error(
            SqlState::UNDEFINED_OBJECT,
            format!("extension file {file} is not available"),
        )
    };
    let dir = root().ok_or_else(missing)?.join(name);
    // Only administrators may write the package tree. Reject links and
    // special files so an installation cannot accidentally escape it.
    if !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
        return Err(missing().into());
    }
    let path = dir.join(file);
    let metadata = fs::symlink_metadata(&path).map_err(|_| missing())?;
    if !metadata.is_file() {
        return Err(missing().into());
    }
    Ok((path, metadata))
}

// Only previously verified code can hit the cache. On other platforms we
// recheck the digest on every invocation.
#[derive(Clone, Copy, PartialEq)]
pub(crate) struct FileIdentity(u64, u64, u64, i64, i64);
pub(crate) fn identity(name: &str, file: &str) -> error::Result<Option<FileIdentity>> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let (_, m) = package_path(name, file)?;
        Ok(Some(FileIdentity(
            m.dev(),
            m.ino(),
            m.len(),
            m.ctime(),
            m.ctime_nsec(),
        )))
    }
    #[cfg(not(unix))]
    {
        let _ = (name, file);
        Ok(None)
    }
}

pub(crate) fn read_package_file(name: &str, file: &str, limit: u64) -> error::Result<Vec<u8>> {
    let (path, _) = package_path(name, file)?;
    let missing = || {
        Diagnostic::error(
            SqlState::UNDEFINED_OBJECT,
            format!("extension file {file} is not available"),
        )
    };
    let mut data = Vec::new();
    fs::File::open(path)
        .and_then(|f| f.take(limit + 1).read_to_end(&mut data))
        .map_err(|_| missing())?;
    if data.len() as u64 > limit {
        return Err(invalid("extension file exceeds size limit"));
    }
    Ok(data)
}

impl Control {
    pub fn load(name: &str) -> error::Result<Self> {
        let data = read_package_file(name, &format!("{name}.control"), 65536)?;
        Self::parse(std::str::from_utf8(&data)?)
    }

    fn parse(text: &str) -> error::Result<Self> {
        let mut control = Self::default();
        let mut keys = std::collections::BTreeSet::new();
        for line in text
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.starts_with('#'))
        {
            let (key, value) = line
                .split_once('=')
                .ok_or_else(|| invalid("invalid extension control entry"))?;
            let (key, value) = (key.trim(), value.trim());
            if !keys.insert(key) {
                return Err(invalid("duplicate extension control entry"));
            }
            let quoted = || {
                value
                    .strip_prefix('\'')
                    .and_then(|s| s.strip_suffix('\''))
                    .map(|s| s.replace("''", "'"))
                    .ok_or_else(|| invalid("expected quoted control value"))
            };
            match key {
                "schema" if value == "pg_catalog" => control.language = true,
                "comment" => control.comment = Some(quoted()?),
                "default_version" => control.version = quoted()?,
                "module_pathname" => control.module = Some(quoted()?),
                "relocatable" => {
                    control.relocatable = value
                        .parse()
                        .map_err(|_| invalid("invalid relocatable flag"))?
                }
                _ => return Err(invalid("unsupported extension control entry")),
            }
        }
        if control.version.is_empty()
            || control.version.len() > 63
            || !control
                .version
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
            || control.version.contains("--")
        {
            return Err(invalid("invalid default_version"));
        }
        Ok(control)
    }

    pub fn script(&self, name: &str) -> error::Result<Vec<u8>> {
        read_package_file(name, &format!("{name}--{}.sql", self.version), 1 << 20)
    }
}

pub(crate) fn available() -> Vec<(String, Control)> {
    let Some(entries) = root().and_then(|path| fs::read_dir(path).ok()) else {
        return vec![];
    };
    let mut packages: Vec<_> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let control = Control::load(&name).ok()?;
            Some((name, control))
        })
        .collect();
    packages.sort_by(|a, b| a.0.cmp(&b.0));
    packages
}

impl Control {
    // Language packages have a closed installation grammar. Validate all
    // signatures and module references before publishing any handler rows.
    pub fn check_language(&self, name: &str) -> error::Result<()> {
        if !self.language
            || self.relocatable
            || self.module.as_deref() != Some(&format!("$libdir/{name}"))
        {
            return Err(invalid("invalid language control file"));
        }
        let script = self.script(name)?;
        if parser::language_installation(&script).as_deref() != Some(name) {
            return Err(invalid("invalid language installation script"));
        }
        Ok(())
    }
}
