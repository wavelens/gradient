/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::git::{
    MAX_DIRECTORY_DEPTH, UnpackedRepositoryTotals, check_caller_waiting,
    run_cancellable_git_operation,
};
use crate::nar_writer::{
    DirectoryEntry, LocalDirectorySource, NarSerializableDirectory, string, write_file_contents,
    write_nar_of_directory_with_added_files,
};
use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use gradient_wire::traits::InputProgressSink;
use sha2::{Digest, Sha256};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::FileExt as _;
use std::path::{Component, Path};
use std::rc::Rc;
use tokio::io::AsyncWriteExt as _;
use tokio_util::io::SyncIoBridge;

const GIB: u64 = 1024 * 1024 * 1024;
const MAX_TARBALL_BYTES: u64 = 2 * GIB;
const MAX_ENTRY_HEADER_BYTES: u64 = 1024 * 1024;
const MAX_FILE_NAME_BYTES: usize = 255;
const MAX_SYMLINK_TARGET_BYTES: usize = 4095;
const MAX_XZ_DECODER_BYTES: u64 = 256 * 1024 * 1024;
const BUFFER_BYTES: usize = 256 * 1024;

pub async fn nar_hash_of_dir(path: &Path) -> Result<String> {
    let root = LocalDirectorySource(path.to_path_buf());
    hash_nar_on_blocking_thread(move |nar| write_nar_of_directory_with_added_files(&root, &[], nar))
        .await
}

pub async fn tarball_source_nar_hash(
    response: reqwest::Response,
    progress: &dyn InputProgressSink,
) -> Result<String> {
    let tarball = FlatTarball::from_compressed_response(response, progress).await?;
    hash_nar_on_blocking_thread(move |nar| tarball.write_nar(nar)).await
}

async fn hash_nar_on_blocking_thread(
    write_nar: impl FnOnce(&mut dyn Write) -> Result<()> + Send + 'static,
) -> Result<String> {
    let digest = run_cancellable_git_operation(move || {
        let mut nar = BufWriter::with_capacity(BUFFER_BYTES, HashWriter(Sha256::new()));
        write_nar(&mut nar)?;
        nar.flush()?;
        anyhow::Ok(nar.get_ref().0.clone().finalize())
    })
    .await
    .context("hash task panicked")??;

    Ok(format!(
        "sha256-{}",
        base64::engine::general_purpose::STANDARD.encode(digest)
    ))
}

struct HashWriter(Sha256);

impl Write for HashWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        check_caller_waiting()?;
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Debug)]
pub struct FlatTarball {
    contents: File,
    root: BTreeMap<Vec<u8>, TreeEntry>,
}

#[derive(Debug)]
enum TreeEntry {
    Directory(BTreeMap<Vec<u8>, TreeEntry>),
    File {
        start: u64,
        size: u64,
        executable: bool,
    },
    Symlink(Vec<u8>),
}

impl FlatTarball {
    pub async fn from_compressed_response(
        mut response: reqwest::Response,
        progress: &dyn InputProgressSink,
    ) -> Result<Self> {
        let (mut pipe, archive) = tokio::io::duplex(BUFFER_BYTES);
        let unpack = run_cancellable_git_operation(move || {
            Self::unpack(open_compressed_reader(SyncIoBridge::new(archive))?)
        });
        let download = async move {
            let total = response.content_length();
            let mut done = 0;
            while let Some(chunk) = response.chunk().await.context("read source tarball body")? {
                done += chunk.len() as u64;
                ensure!(
                    done <= MAX_TARBALL_BYTES,
                    "The source archive is larger than {} GiB.",
                    MAX_TARBALL_BYTES / GIB
                );
                if pipe.write_all(&chunk).await.is_err() {
                    break;
                }
                progress.transfer(done, total);
            }
            Ok(())
        };
        let (tarball, downloaded) = tokio::join!(unpack, download);
        downloaded?;
        tarball.context("extraction task panicked")?
    }

    fn unpack(archive: impl Read) -> Result<Self> {
        let allowed_bytes = Rc::new(Cell::new(MAX_ENTRY_HEADER_BYTES));
        let mut archive = tar::Archive::new(LimitedEntryReader {
            archive,
            allowed_bytes: Rc::clone(&allowed_bytes),
        });
        let mut contents = BufWriter::with_capacity(
            BUFFER_BYTES,
            tempfile::tempfile().context("create a file for the source tarball")?,
        );
        let mut root = BTreeMap::new();
        let mut totals = UnpackedRepositoryTotals::default();
        let mut start = 0;

        for entry in archive.entries().context("read tar entries")? {
            let mut entry = entry.context("read tar entry")?;
            let size = entry.size();
            totals.add_file(size)?;
            allowed_bytes.set(size + MAX_ENTRY_HEADER_BYTES);
            let path = entry.path().context("entry path")?.into_owned();
            let names = split_entry_names(&path)?;
            if names.is_empty() {
                totals.add_entry()?;
                continue;
            }

            let kind = entry.header().entry_type();
            let added = if kind.is_dir() {
                TreeEntry::Directory(BTreeMap::new())
            } else if kind.is_symlink() {
                let target = entry
                    .link_name_bytes()
                    .with_context(|| format!("symlink {} without a target", path.display()))?;
                ensure!(
                    target.len() <= MAX_SYMLINK_TARGET_BYTES && !target.contains(&0),
                    "tar entry {} has an invalid symlink target",
                    path.display()
                );
                TreeEntry::Symlink(target.into_owned())
            } else if kind.is_file() {
                let copied = io::copy(&mut entry, &mut contents)
                    .with_context(|| format!("unpack {}", path.display()))?;
                ensure!(
                    copied == size,
                    "premature end of tar entry {}",
                    path.display()
                );
                let file = TreeEntry::File {
                    start,
                    size,
                    executable: entry.header().mode()? & 0o100 != 0,
                };
                start += size;
                file
            } else {
                bail!(
                    "tar entry {} is not a regular file, directory or symlink",
                    path.display()
                );
            };
            insert_tree_entry(&mut root, &names, added, &mut totals)
                .with_context(|| format!("unpack {}", path.display()))?;
        }

        let contents = contents
            .into_inner()
            .context("write the source tarball contents")?;
        Ok(Self { contents, root })
    }

    pub fn write_nar(&self, nar: &mut dyn Write) -> Result<()> {
        let root = DirectoryView {
            contents: &self.contents,
            entries: &self.root,
        };
        write_nar_of_directory_with_added_files(&root, &[], nar)
    }
}

fn open_compressed_reader<'a>(mut archive: impl Read + 'a) -> Result<Box<dyn Read + 'a>> {
    const GZIP: [u8; 2] = [0x1f, 0x8b];
    const XZ: [u8; 2] = [0xfd, b'7'];

    let mut magic = [0; 2];
    archive
        .read_exact(&mut magic)
        .context("read the start of the source tarball")?;
    let archive = BufReader::with_capacity(BUFFER_BYTES, io::Cursor::new(magic).chain(archive));
    Ok(match magic {
        GZIP => Box::new(flate2::bufread::GzDecoder::new(archive)),
        XZ => {
            let decoder = xz2::stream::Stream::new_stream_decoder(MAX_XZ_DECODER_BYTES, 0)
                .context("start the xz decoder")?;
            Box::new(xz2::bufread::XzDecoder::new_stream(archive, decoder))
        }
        _ => Box::new(archive),
    })
}

fn split_entry_names(path: &Path) -> Result<Vec<&[u8]>> {
    let names = path
        .components()
        .skip(1)
        .map(|component| match component {
            Component::Normal(name)
                if name.len() <= MAX_FILE_NAME_BYTES && !name.as_bytes().contains(&0) =>
            {
                Ok(name.as_bytes())
            }
            _ => bail!("tar entry {} outside the source directory", path.display()),
        })
        .collect::<Result<Vec<_>>>()?;
    ensure!(
        names.len() <= MAX_DIRECTORY_DEPTH,
        "tar entry {} nests deeper than {MAX_DIRECTORY_DEPTH} levels",
        path.display()
    );
    Ok(names)
}

fn insert_tree_entry(
    directory: &mut BTreeMap<Vec<u8>, TreeEntry>,
    names: &[&[u8]],
    added: TreeEntry,
    totals: &mut UnpackedRepositoryTotals,
) -> Result<()> {
    let [ancestors @ .., name] = names else {
        return Ok(());
    };
    let mut directory = directory;
    for ancestor in ancestors {
        if !directory.contains_key(*ancestor) {
            totals.add_entry()?;
            directory.insert(ancestor.to_vec(), TreeEntry::Directory(BTreeMap::new()));
        }
        directory = match directory.get_mut(*ancestor) {
            Some(TreeEntry::Directory(below)) => below,
            _ => bail!("tar entry below a file or symlink"),
        };
    }
    totals.add_entry()?;
    match (directory.get(*name), &added) {
        (Some(TreeEntry::Directory(_)), TreeEntry::Directory(_)) => {}
        (Some(TreeEntry::Directory(_)), _) | (Some(_), TreeEntry::Directory(_)) => {
            bail!("tar entry is both a directory and a file")
        }
        _ => {
            directory.insert(name.to_vec(), added);
        }
    }
    Ok(())
}

struct DirectoryView<'a> {
    contents: &'a File,
    entries: &'a BTreeMap<Vec<u8>, TreeEntry>,
}

impl<'a> NarSerializableDirectory for DirectoryView<'a> {
    type File = &'a TreeEntry;

    fn entries(&self) -> Result<Vec<(Vec<u8>, DirectoryEntry<Self>)>> {
        Ok(self
            .entries
            .iter()
            .map(|(name, entry)| {
                let node = match entry {
                    TreeEntry::Directory(entries) => DirectoryEntry::Directory(DirectoryView {
                        contents: self.contents,
                        entries,
                    }),
                    TreeEntry::File {
                        executable: true, ..
                    } => DirectoryEntry::File {
                        file: entry,
                        mode: 0o100755,
                    },
                    TreeEntry::File { .. } => DirectoryEntry::File {
                        file: entry,
                        mode: 0o100644,
                    },
                    TreeEntry::Symlink(_) => DirectoryEntry::File {
                        file: entry,
                        mode: 0o120000,
                    },
                };
                (name.clone(), node)
            })
            .collect())
    }

    fn write_file_contents(&self, file: &&'a TreeEntry, nar: &mut dyn Write) -> Result<()> {
        match file {
            TreeEntry::File { start, size, .. } => {
                let contents = FilePartReader {
                    file: self.contents,
                    position: *start,
                };
                write_file_contents(contents, *size, nar)
            }
            TreeEntry::Symlink(target) => string(nar, target),
            TreeEntry::Directory(_) => bail!("a directory has no contents"),
        }
    }
}

struct FilePartReader<'a> {
    file: &'a File,
    position: u64,
}

impl Read for FilePartReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.file.read_at(buffer, self.position)?;
        self.position += read as u64;
        Ok(read)
    }
}

struct LimitedEntryReader<R> {
    archive: R,
    allowed_bytes: Rc<Cell<u64>>,
}

impl<R: Read> Read for LimitedEntryReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        check_caller_waiting()?;
        if self.allowed_bytes.get() == 0 && !buf.is_empty() {
            return Err(io::Error::other(
                "A file or header in the source archive is longer than allowed.",
            ));
        }
        let allowed = usize::try_from(self.allowed_bytes.get()).unwrap_or(usize::MAX);
        let length = buf.len().min(allowed);
        let read = self.archive.read(&mut buf[..length])?;
        self.allowed_bytes
            .set(self.allowed_bytes.get() - read as u64);
        Ok(read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn targz(entries: &[(&[u8], tar::EntryType, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        for &(name, kind, content) in entries {
            let mut header = tar::Header::new_old();
            header.as_old_mut().name[..name.len()].copy_from_slice(name);
            header.set_entry_type(kind);
            header.set_mode(0o644);
            if kind.is_symlink() {
                header.as_old_mut().linkname[..content.len()].copy_from_slice(content);
                header.set_size(0);
                header.set_cksum();
                builder.append(&header, std::io::empty()).unwrap();
            } else {
                header.set_size(content.len() as u64);
                header.set_cksum();
                builder.append(&header, content).unwrap();
            }
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn a_small_archive_that_declares_a_huge_file_or_an_endless_name_is_rejected() {
        let archive = |kind, size: u64, content: &[u8]| {
            let mut header = tar::Header::new_gnu();
            header.set_path("top/file").unwrap();
            header.set_entry_type(kind);
            header.set_mode(0o644);
            header.set_size(size);
            header.set_cksum();
            let mut bytes = header.as_bytes().to_vec();
            bytes.extend_from_slice(content);
            let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            std::io::Write::write_all(&mut gz, &bytes).unwrap();
            gz.finish().unwrap()
        };
        let extract = |archive: Vec<u8>| {
            let error = unpack(&archive).unwrap_err();
            format!("{error:#}")
        };

        let huge_file = extract(archive(tar::EntryType::Regular, 3 * GIB, b""));
        assert!(huge_file.contains("GiB"), "{huge_file}");
        let name = vec![b'a'; 2 * usize::try_from(MAX_ENTRY_HEADER_BYTES).unwrap()];
        let long_name = extract(archive(
            tar::EntryType::GNULongName,
            name.len() as u64,
            &name,
        ));
        assert!(long_name.contains("longer than allowed"), "{long_name}");
    }

    fn unpack(archive: &[u8]) -> Result<FlatTarball> {
        FlatTarball::unpack(open_compressed_reader(archive)?)
    }

    fn nar_of(tarball: &FlatTarball) -> Vec<u8> {
        let mut nar = Vec::new();
        tarball.write_nar(&mut nar).unwrap();
        nar
    }

    #[test]
    fn a_tarball_has_the_nar_of_its_unpacked_files_in_every_compression() {
        use std::os::unix::fs::PermissionsExt as _;

        let source = tempfile::tempdir().unwrap();
        let root = source.path();
        std::fs::create_dir_all(root.join("foo/deep")).unwrap();
        std::fs::create_dir(root.join("empty")).unwrap();
        for (name, contents) in [
            ("foo/deep/file", &b"x"[..]),
            ("foo.nix", b"{ }"),
            ("foo-bar", &[7; 100_000]),
            ("nothing", b""),
            ("run", b"#!"),
        ] {
            std::fs::write(root.join(name), contents).unwrap();
        }
        std::fs::set_permissions(root.join("run"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let long_name = "n".repeat(200);
        std::fs::write(root.join(&long_name), "long").unwrap();
        std::os::unix::fs::symlink(format!("../{long_name}"), root.join("link")).unwrap();

        let mut archive = tar::Builder::new(Vec::new());
        archive.follow_symlinks(false);
        archive.append_dir_all("repo-abc", root).unwrap();
        let archive = archive.into_inner().unwrap();
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gzip.write_all(&archive).unwrap();
        let mut xz = xz2::write::XzEncoder::new(Vec::new(), 1);
        xz.write_all(&archive).unwrap();

        let mut expected = Vec::new();
        write_nar_of_directory_with_added_files(
            &LocalDirectorySource(root.to_path_buf()),
            &[],
            &mut expected,
        )
        .unwrap();
        for compressed in [archive, gzip.finish().unwrap(), xz.finish().unwrap()] {
            assert!(nar_of(&unpack(&compressed).unwrap()) == expected);
        }
    }

    #[test]
    fn a_cut_off_archive_is_rejected() {
        let whole = targz(&[(b"repo-abc/file", tar::EntryType::Regular, &[9; 5000])]);
        for length in [0, 1, whole.len() / 2] {
            assert!(unpack(&whole[..length]).is_err(), "{length}");
        }
    }

    #[test]
    fn an_entry_outside_the_source_or_below_a_file_or_symlink_is_rejected() {
        let regular = tar::EntryType::Regular;
        for entries in [
            &[(&b"repo-abc/../escaped"[..], regular, &b"x"[..])][..],
            &[
                (b"repo-abc/out", tar::EntryType::Symlink, b".."),
                (b"repo-abc/out/escaped", regular, b"x"),
            ],
            &[
                (b"repo-abc/out", regular, b"x"),
                (b"repo-abc/out/below", regular, b"x"),
            ],
            &[
                (b"repo-abc/out/below", regular, b"x"),
                (b"repo-abc/out", regular, b"x"),
            ],
        ] {
            assert!(unpack(&targz(entries)).is_err(), "{entries:?}");
        }
    }

    #[test]
    fn a_path_with_too_many_directories_is_rejected() {
        let mut archive = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(0);
        let path = "d/".repeat(MAX_DIRECTORY_DEPTH + 2) + "file";
        archive.append_data(&mut header, path, io::empty()).unwrap();

        assert!(unpack(&archive.into_inner().unwrap()).is_err());
    }

    #[test]
    fn hard_links_sparse_files_and_devices_are_rejected() {
        for kind in [
            tar::EntryType::Link,
            tar::EntryType::GNUSparse,
            tar::EntryType::Char,
            tar::EntryType::Fifo,
        ] {
            let archive = targz(&[(b"repo-abc/link", kind, b"")]);
            assert!(unpack(&archive).is_err(), "{kind:?}");
        }
    }
}
