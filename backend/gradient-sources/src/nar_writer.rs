/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Component, PathBuf};

use anyhow::{Context, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddedFile {
    pub path: PathBuf,
    pub contents: Vec<u8>,
}

pub enum DirectoryEntry<D: NarSerializableDirectory> {
    Directory(D),
    File { file: D::File, mode: i32 },
    AddedFile(Vec<u8>),
    EmptyDirectory,
}

pub trait NarSerializableDirectory: Sized {
    type File;

    fn entries(&self) -> Result<Vec<(Vec<u8>, DirectoryEntry<Self>)>>;

    fn write_file_contents(&self, file: &Self::File, nar: &mut dyn Write) -> Result<()>;
}

pub fn write_nar_of_directory_with_added_files<D: NarSerializableDirectory>(
    root: &D,
    added: &[AddedFile],
    nar: &mut dyn Write,
) -> Result<()> {
    let added = added
        .iter()
        .map(|file| {
            let components = file
                .path
                .components()
                .map(|component| match component {
                    Component::Normal(name) => Ok(name.as_bytes()),
                    _ => anyhow::bail!("added file path {} is not relative", file.path.display()),
                })
                .collect::<Result<Vec<_>>>()?;
            Ok((components, file.contents.as_slice()))
        })
        .collect::<Result<Vec<_>>>()?;
    let added: Vec<NarFileToAdd<'_>> = added
        .iter()
        .map(|(components, contents)| (components.as_slice(), *contents))
        .collect();

    string(nar, b"nix-archive-1")?;
    directory(Some(root), &added, nar)
}

pub struct LocalDirectorySource(pub PathBuf);

impl NarSerializableDirectory for LocalDirectorySource {
    type File = PathBuf;

    fn write_file_contents(&self, path: &PathBuf, nar: &mut dyn Write) -> Result<()> {
        let reading = || format!("read {}", path.display());
        if std::fs::symlink_metadata(path)
            .with_context(reading)?
            .is_symlink()
        {
            let target = std::fs::read_link(path).with_context(reading)?;
            return string(nar, target.as_os_str().as_bytes());
        }
        let file = std::fs::File::open(path).with_context(reading)?;
        let size = file.metadata().with_context(reading)?.len();
        write_file_contents(file, size, nar).with_context(reading)
    }

    fn entries(&self) -> Result<Vec<(Vec<u8>, DirectoryEntry<Self>)>> {
        use std::os::unix::fs::PermissionsExt as _;

        std::fs::read_dir(&self.0)
            .with_context(|| format!("read directory {}", self.0.display()))?
            .map(|entry| {
                let path = entry?.path();
                let metadata = std::fs::symlink_metadata(&path)
                    .with_context(|| format!("stat {}", path.display()))?;
                let file_type = metadata.file_type();
                let node = if file_type.is_dir() {
                    DirectoryEntry::Directory(LocalDirectorySource(path.clone()))
                } else if file_type.is_symlink() {
                    DirectoryEntry::File {
                        file: path.clone(),
                        mode: 0o120000,
                    }
                } else if file_type.is_file() {
                    let executable = metadata.permissions().mode() & 0o111 != 0;
                    DirectoryEntry::File {
                        file: path.clone(),
                        mode: if executable { 0o100755 } else { 0o100644 },
                    }
                } else {
                    anyhow::bail!("{} is not a file, directory or symlink", path.display());
                };
                let name = path.file_name().unwrap_or_default().as_bytes().to_vec();
                Ok((name, node))
            })
            .collect()
    }
}

type NarFileToAdd<'a> = (&'a [&'a [u8]], &'a [u8]);

/// NAR entries sort by the byte order of their names. Subtrees sort as if their name ended
/// in `/`. Submodules hold the tree of the commit that was fetched. Without a fetch they
/// become an empty directory. The results agree with nix both with and without
/// `submodules=1`.
fn directory<D: NarSerializableDirectory>(
    dir: Option<&D>,
    added: &[NarFileToAdd<'_>],
    nar: &mut dyn Write,
) -> Result<()> {
    let mut entries: BTreeMap<Vec<u8>, DirectoryEntry<D>> = match dir {
        Some(dir) => dir.entries()?.into_iter().collect(),
        None => BTreeMap::new(),
    };
    let mut nested: BTreeMap<&[u8], Vec<NarFileToAdd<'_>>> = BTreeMap::new();
    for (components, contents) in added {
        match components {
            [name] => {
                entries.insert(name.to_vec(), DirectoryEntry::AddedFile(contents.to_vec()));
            }
            [name, rest @ ..] => {
                entries
                    .entry(name.to_vec())
                    .or_insert(DirectoryEntry::EmptyDirectory);
                nested.entry(*name).or_default().push((rest, *contents));
            }
            [] => {}
        }
    }

    for token in ["(", "type", "directory"] {
        string(nar, token.as_bytes())?;
    }
    for (name, node) in entries {
        for token in ["entry", "(", "name"] {
            string(nar, token.as_bytes())?;
        }
        string(nar, &name)?;
        string(nar, b"node")?;
        let below = nested.remove(name.as_slice()).unwrap_or_default();
        match (node, dir) {
            (DirectoryEntry::Directory(subdirectory), _) => {
                directory(Some(&subdirectory), &below, nar)?;
            }
            (DirectoryEntry::EmptyDirectory, _) => directory::<D>(None, &below, nar)?,
            _ if !below.is_empty() => anyhow::bail!(
                "{} is a file, so no file can be added below it",
                String::from_utf8_lossy(&name)
            ),
            (DirectoryEntry::File { file, mode }, Some(dir)) => {
                blob(mode, nar, |nar| dir.write_file_contents(&file, nar))?;
            }
            (DirectoryEntry::File { .. }, None) => {}
            (DirectoryEntry::AddedFile(contents), _) => {
                blob(0o100644, nar, |nar| string(nar, &contents))?;
            }
        }
        string(nar, b")")?;
    }
    string(nar, b")")
}

fn blob(
    mode: i32,
    nar: &mut dyn Write,
    write_contents: impl FnOnce(&mut dyn Write) -> Result<()>,
) -> Result<()> {
    let tokens: &[&str] = match mode {
        0o120000 => &["(", "type", "symlink", "target"],
        mode if mode & 0o111 != 0 => &["(", "type", "regular", "executable", "", "contents"],
        _ => &["(", "type", "regular", "contents"],
    };
    for token in tokens {
        string(nar, token.as_bytes())?;
    }
    write_contents(nar)?;
    string(nar, b")")
}

pub fn write_file_contents(contents: impl Read, size: u64, nar: &mut dyn Write) -> Result<()> {
    nar.write_all(&size.to_le_bytes())?;
    let copied = io::copy(&mut contents.take(size), nar)?;
    anyhow::ensure!(copied == size, "the file became shorter during the read");
    padding(nar, size)
}

pub fn string(nar: &mut dyn Write, bytes: &[u8]) -> Result<()> {
    nar.write_all(&(bytes.len() as u64).to_le_bytes())?;
    nar.write_all(bytes)?;
    padding(nar, bytes.len() as u64)
}

fn padding(nar: &mut dyn Write, written: u64) -> Result<()> {
    let missing = (8 - written % 8) % 8;
    Ok(nar.write_all(&[0; 8][..missing as usize])?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_nar_string_is_length_prefixed_and_padded_to_eight() {
        let mut nar = Vec::new();
        string(&mut nar, b"regular").unwrap();
        assert_eq!(
            nar,
            [
                7, 0, 0, 0, 0, 0, 0, 0, b'r', b'e', b'g', b'u', b'l', b'a', b'r', 0
            ]
        );
        string(&mut nar, b"").unwrap();
        assert_eq!(&nar[16..], [0; 8]);
    }
}
