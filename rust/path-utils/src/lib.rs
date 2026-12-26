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

use globset::Glob;
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GlobError {
    InvalidPattern,
    Io,
}

pub fn expand(pattern: &str) -> Result<Vec<PathBuf>, GlobError> {
    let (root, match_pattern, max_depth) = split_pattern(pattern)?;
    let matcher = Glob::new(match_pattern.to_str().ok_or(GlobError::InvalidPattern)?)
        .map_err(|_| GlobError::InvalidPattern)?
        .compile_matcher();
    match fs::metadata(&root) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Ok(Vec::new()),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(GlobError::Io),
    }

    let mut walker = WalkDir::new(&root).follow_links(true);
    if let Some(max_depth) = max_depth {
        walker = walker.max_depth(max_depth);
    }
    let mut paths = Vec::new();
    for entry in walker {
        let entry = entry.map_err(|_| GlobError::Io)?;
        let relative = entry
            .path()
            .strip_prefix(&root)
            .map_err(|_| GlobError::Io)?;
        if !relative.as_os_str().is_empty()
            && hidden_components_match(&match_pattern, relative)
            && matcher.is_match(relative)
        {
            paths.push(entry.into_path());
        }
    }
    paths.sort();
    paths.dedup();
    Ok(paths)
}

fn split_pattern(pattern: &str) -> Result<(PathBuf, PathBuf, Option<usize>), GlobError> {
    let mut root = PathBuf::new();
    let mut match_pattern = PathBuf::new();
    let mut in_match = false;
    let mut recursive = false;
    for component in Path::new(pattern).components() {
        let text = component
            .as_os_str()
            .to_str()
            .ok_or(GlobError::InvalidPattern)?;
        if !in_match && !has_meta(text) {
            root.push(component.as_os_str());
        } else {
            in_match = true;
            recursive |= text == "**";
            match_pattern.push(component.as_os_str());
        }
    }
    if match_pattern.as_os_str().is_empty() {
        return Err(GlobError::InvalidPattern);
    }
    let max_depth = if recursive {
        None
    } else {
        Some(match_pattern.components().count())
    };
    if root.as_os_str().is_empty() {
        root.push(".");
    }
    Ok((root, match_pattern, max_depth))
}

fn has_meta(component: &str) -> bool {
    component
        .bytes()
        .any(|byte| matches!(byte, b'*' | b'?' | b'[' | b'{'))
}

fn hidden_components_match(pattern: &Path, candidate: &Path) -> bool {
    let pattern = pattern
        .components()
        .map(|component| component.as_os_str())
        .collect::<Vec<_>>();
    let candidate = candidate
        .components()
        .map(|component| component.as_os_str())
        .collect::<Vec<_>>();
    let mut memo = vec![None; (pattern.len() + 1) * (candidate.len() + 1)];
    hidden_components_match_at(&pattern, &candidate, 0, 0, &mut memo)
}

fn hidden_components_match_at(
    pattern: &[&OsStr],
    candidate: &[&OsStr],
    pattern_index: usize,
    candidate_index: usize,
    memo: &mut [Option<bool>],
) -> bool {
    let memo_index = pattern_index * (candidate.len() + 1) + candidate_index;
    if let Some(result) = memo[memo_index] {
        return result;
    }
    let result = if pattern_index == pattern.len() {
        candidate_index == candidate.len()
    } else if pattern[pattern_index] == "**" {
        hidden_components_match_at(pattern, candidate, pattern_index + 1, candidate_index, memo)
            || (candidate_index < candidate.len()
                && !is_hidden(candidate[candidate_index])
                && hidden_components_match_at(
                    pattern,
                    candidate,
                    pattern_index,
                    candidate_index + 1,
                    memo,
                ))
    } else {
        candidate_index < candidate.len()
            && (!is_hidden(candidate[candidate_index])
                || pattern[pattern_index].as_encoded_bytes().starts_with(b"."))
            && hidden_components_match_at(
                pattern,
                candidate,
                pattern_index + 1,
                candidate_index + 1,
                memo,
            )
    };
    memo[memo_index] = Some(result);
    result
}

fn is_hidden(component: &OsStr) -> bool {
    component.as_encoded_bytes().starts_with(b".")
}
