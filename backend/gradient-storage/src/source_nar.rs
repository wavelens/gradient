/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::digest::Sha256AndByteCountReaderWithClaimedSizeLimit;
use crate::nar_reader::{nar_reader_from_stream, parse_nar_with_path_limit};
use crate::{
    ClientClaimedNarUploadHashesAndSizes, NarStore,
    ServerComputedNarAndCompressedFileHashesAndSizes, ServerWrittenTemporaryNarKey,
};
use anyhow::{Context, Result};
use async_compression::Level;
use async_compression::tokio::bufread::ZstdEncoder;
use futures::{StreamExt as _, TryStreamExt as _};
use harmonia_file_nar::{NarByteStream, NarEvent};
use harmonia_store_content_address::{ContentAddress, make_store_path_from_ca};
use harmonia_store_path::{StoreDir, StorePathName};
use harmonia_utils_hash::{Algorithm, Hash, HashFormat as _, Sha256};
use std::io::ErrorKind;
use std::path::Path;
use tokio::io::{AsyncRead, BufReader};

const READ_BUFFER_BYTES: usize = 256 * 1024;

pub struct SourceNar {
    pub store_path: String,
    pub store_hash: String,
    pub temporary: ServerWrittenTemporaryNarKey,
    pub verified: ServerComputedNarAndCompressedFileHashesAndSizes,
}

#[derive(Debug, thiserror::Error)]
pub enum SourceArchiveRefusal {
    #[error("The upload is not a valid NAR archive: {0}")]
    InvalidNar(std::io::Error),
    #[error("The uploaded source has an entry `{0}` at its top level. Remove it from the upload.")]
    TopLevelGitEntry(String),
}

pub fn directory_nar_reader(directory: &Path) -> impl AsyncRead + Send + Unpin + 'static {
    let nar = NarByteStream::new(directory.to_path_buf()).map_err(std::io::Error::other);
    tokio_util::io::StreamReader::new(Box::pin(nar))
}

fn source_store_path(nar_hash: &Sha256) -> Result<(String, String)> {
    let name: StorePathName = "source"
        .parse()
        .expect("'source' is a valid store path name");
    let address = ContentAddress::NixArchive(Hash::new(Algorithm::SHA256, nar_hash.digest_bytes()));
    let store_hash = make_store_path_from_ca(&StoreDir::default(), name, address)
        .hash()
        .to_string();
    let store_path =
        gradient_types::StorePath::parse_stored(&format!("{store_hash}-source"))?.full();
    Ok((store_path, store_hash))
}

async fn read_valid_source_nar<R: AsyncRead + Unpin>(nar: R) -> Result<()> {
    let refuse_invalid = |error: std::io::Error| match error.kind() {
        ErrorKind::InvalidData | ErrorKind::UnexpectedEof => {
            SourceArchiveRefusal::InvalidNar(error).into()
        }
        _ => anyhow::Error::new(error).context("read the uploaded source NAR"),
    };
    let mut events = parse_nar_with_path_limit(nar);
    let mut open_directories = 0_usize;
    while let Some(event) = events.next().await {
        let event = event.map_err(refuse_invalid)?;
        if let NarEvent::File { name, .. }
        | NarEvent::Symlink { name, .. }
        | NarEvent::StartDirectory { name } = &event
            && open_directories == 1
            && name.eq_ignore_ascii_case(b".git")
        {
            let name = String::from_utf8_lossy(name).into_owned();
            return Err(SourceArchiveRefusal::TopLevelGitEntry(name).into());
        }
        match event {
            NarEvent::File { mut reader, .. } => {
                tokio::io::copy(&mut reader, &mut tokio::io::sink())
                    .await
                    .map_err(refuse_invalid)?;
            }
            NarEvent::StartDirectory { .. } => open_directories += 1,
            NarEvent::EndDirectory => open_directories -= 1,
            NarEvent::Symlink { .. } => {}
        }
    }
    Ok(())
}

impl NarStore {
    pub async fn store_source_nar<R: AsyncRead + Unpin + Send>(&self, nar: R) -> Result<SourceNar> {
        let uncompressed = Sha256AndByteCountReaderWithClaimedSizeLimit::new(nar, u64::MAX);
        let encoder = ZstdEncoder::with_quality(
            BufReader::with_capacity(READ_BUFFER_BYTES, uncompressed),
            Level::Precise(gradient_wire::constants::NAR_ZSTD_LEVEL),
        );
        let mut compressed = Sha256AndByteCountReaderWithClaimedSizeLimit::new(encoder, u64::MAX);
        let (temporary, _) = self
            .stream_reader_to_temporary_upload("source", &mut compressed)
            .await?;
        let checked = async {
            let (encoder, file_hash, file_size) = compressed.into_reader_sha256_and_count()?;
            let (_, nar_hash, nar_size) = encoder
                .into_inner()
                .into_inner()
                .into_reader_sha256_and_count()?;
            let (store_path, store_hash) = source_store_path(&nar_hash)?;
            let verified = self
                .read_uploaded_nar_at_temporary_key_and_check_client_hash_and_sizes(
                    &temporary,
                    &ClientClaimedNarUploadHashesAndSizes {
                        file_hash: &file_hash.as_sri().to_string(),
                        file_size,
                        nar_hash: &nar_hash.as_sri().to_string(),
                        nar_size,
                        claimed_store_path_references: &[],
                        uploaded_nar_with_stated_content_address_to_check: None,
                    },
                )
                .await
                .context("verify source NAR")?;
            let (_, stored) = self
                .get_stream_object(&object_store::path::Path::from(temporary.as_str()), None)
                .await?
                .context("The uploaded source NAR is missing in the storage")?;
            read_valid_source_nar(nar_reader_from_stream(stored)).await?;
            Ok((store_path, store_hash, verified))
        }
        .await;
        match checked {
            Ok((store_path, store_hash, verified)) => Ok(SourceNar {
                store_path,
                store_hash,
                temporary,
                verified,
            }),
            Err(e) => {
                let _ = self.delete_temporary_nar_upload(temporary.as_str()).await;
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;
    use tokio::io::AsyncReadExt as _;

    fn make_staging_dir() -> TempDir {
        let dir = TempDir::new().expect("tempdir");
        fs::write(dir.path().join("hello.txt"), b"hello gradient\n").unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub/world.txt"), b"world\n").unwrap();
        dir
    }

    async fn nar_of(directory: &TempDir) -> Vec<u8> {
        let mut nar = Vec::new();
        directory_nar_reader(directory.path())
            .read_to_end(&mut nar)
            .await
            .unwrap();
        nar
    }

    #[tokio::test]
    async fn a_directory_and_its_nar_give_the_same_store_path_and_hashes() {
        let (dir, storage) = (make_staging_dir(), TempDir::new().unwrap());
        let store = NarStore::local(storage.path()).unwrap();
        let from_dir = store
            .store_source_nar(directory_nar_reader(dir.path()))
            .await
            .unwrap();
        let from_bytes = store
            .store_source_nar(nar_of(&dir).await.as_slice())
            .await
            .unwrap();
        assert_eq!(from_dir.store_path, from_bytes.store_path);
        assert_eq!(from_dir.store_hash, from_bytes.store_hash);
        assert_eq!(from_dir.verified, from_bytes.verified);

        let name = from_dir.store_path.strip_prefix("/nix/store/").unwrap();
        assert_eq!(name, format!("{}-source", from_dir.store_hash));
        assert_eq!(from_dir.store_hash.len(), 32);
    }

    #[tokio::test]
    async fn the_temporary_object_holds_the_compressed_nar() {
        let (dir, storage) = (make_staging_dir(), TempDir::new().unwrap());
        let store = NarStore::local(storage.path()).unwrap();
        let nar = nar_of(&dir).await;
        let stored = store.store_source_nar(nar.as_slice()).await.unwrap();

        let compressed = fs::read(storage.path().join(stored.temporary.as_str())).unwrap();
        assert_eq!(zstd::decode_all(compressed.as_slice()).unwrap(), nar);
        assert_eq!(stored.verified.file_size(), compressed.len() as u64);
        assert_eq!(stored.verified.nar_size(), nar.len() as u64);
        assert_eq!(
            stored.verified.nar_hash(),
            gradient_util::nix_hash::normalize_nar_hash(&crate::file_hash_sri(&nar))
        );
    }

    async fn refusal_of(upload: &[u8]) -> SourceArchiveRefusal {
        let storage = TempDir::new().unwrap();
        let store = NarStore::local(storage.path()).unwrap();
        let Err(error) = store.store_source_nar(upload).await else {
            panic!("the upload is accepted");
        };
        let left = fs::read_dir(storage.path().join("nar-uploads"))
            .map(|entries| entries.count())
            .unwrap_or_default();
        assert_eq!(left, 0);
        error.downcast().expect("a refusal of the content")
    }

    #[tokio::test]
    async fn a_git_entry_at_the_top_level_of_a_source_is_refused() {
        for name in [".git", ".GIT"] {
            let dir = make_staging_dir();
            fs::create_dir(dir.path().join(name)).unwrap();
            fs::write(dir.path().join(name).join("config"), b"[core]\n").unwrap();
            assert!(matches!(
                refusal_of(&nar_of(&dir).await).await,
                SourceArchiveRefusal::TopLevelGitEntry(entry) if entry == name
            ));
        }
        let dir = make_staging_dir();
        fs::write(dir.path().join(".git"), b"gitdir: /somewhere\n").unwrap();
        assert!(matches!(
            refusal_of(&nar_of(&dir).await).await,
            SourceArchiveRefusal::TopLevelGitEntry(_)
        ));
    }

    #[tokio::test]
    async fn a_git_entry_below_a_directory_of_a_source_is_accepted() {
        let (dir, storage) = (make_staging_dir(), TempDir::new().unwrap());
        fs::write(
            dir.path().join("sub/.git"),
            b"gitdir: ../.git/modules/sub\n",
        )
        .unwrap();
        let store = NarStore::local(storage.path()).unwrap();
        assert!(
            store
                .store_source_nar(nar_of(&dir).await.as_slice())
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn an_upload_that_is_no_complete_nar_is_refused() {
        let nar = nar_of(&make_staging_dir()).await;
        for upload in [b"a pretend source nar".as_slice(), &nar[..nar.len() - 16]] {
            assert!(matches!(
                refusal_of(upload).await,
                SourceArchiveRefusal::InvalidNar(_)
            ));
        }
    }

    #[tokio::test]
    async fn a_source_that_ends_with_an_error_leaves_no_object() {
        let storage = TempDir::new().unwrap();
        let store = NarStore::local(storage.path()).unwrap();
        let broken = tokio_util::io::StreamReader::new(futures::stream::iter([
            Ok(bytes::Bytes::from_static(b"nar")),
            Err(std::io::Error::from(std::io::ErrorKind::ConnectionReset)),
        ]));
        assert!(store.store_source_nar(broken).await.is_err());
        let left = fs::read_dir(storage.path().join("nar-uploads"))
            .map(|entries| entries.count())
            .unwrap_or_default();
        assert_eq!(left, 0);
    }
}
