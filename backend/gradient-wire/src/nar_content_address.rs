/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use harmonia_store_content_address::{ContentAddress, ContentAddressMethodAlgorithm};
use harmonia_utils_hash::{Algorithm, Context, Hash};

const MAX_NAR_STRING_BYTES: u64 = 4096;

pub struct ContentAddressHasher {
    method: ContentAddressMethodAlgorithm,
    input: NarHashInput,
}

enum NarHashInput {
    WholeNar(Context),
    WholeNarWithOwnHash(ZeroingContentHasher),
    FilesInNar(NarContentHasher),
}

impl ContentAddressHasher {
    pub fn new(method: ContentAddressMethodAlgorithm) -> Self {
        let input = match method {
            ContentAddressMethodAlgorithm::NixArchive(algorithm) => {
                NarHashInput::WholeNar(Context::new(algorithm))
            }
            ContentAddressMethodAlgorithm::Git(algorithm) => {
                NarHashInput::FilesInNar(NarContentHasher::new(algorithm, true))
            }
            ContentAddressMethodAlgorithm::Flat(_) | ContentAddressMethodAlgorithm::Text => {
                NarHashInput::FilesInNar(NarContentHasher::new(method.algorithm(), false))
            }
        };
        Self { method, input }
    }

    pub fn new_with_own_hash(method: ContentAddressMethodAlgorithm, own_hash: &str) -> Self {
        match method {
            ContentAddressMethodAlgorithm::NixArchive(algorithm) => Self {
                method,
                input: NarHashInput::WholeNarWithOwnHash(ZeroingContentHasher::new(
                    algorithm, own_hash,
                )),
            },
            _ => Self::new(method),
        }
    }

    pub fn feed(&mut self, chunk: &[u8]) {
        match &mut self.input {
            NarHashInput::WholeNar(hash) => hash.update(chunk),
            NarHashInput::WholeNarWithOwnHash(hasher) => hasher.feed(chunk),
            NarHashInput::FilesInNar(hasher) => hasher.feed(chunk),
        }
    }

    pub fn finish(self) -> Option<ContentAddress> {
        if let ContentAddressMethodAlgorithm::Git(algorithm) = self.method
            && !matches!(algorithm, Algorithm::SHA1 | Algorithm::SHA256)
        {
            return None;
        }
        let hash = match self.input {
            NarHashInput::WholeNar(hash) => hash.finish(),
            NarHashInput::WholeNarWithOwnHash(hasher) => hasher.finish()?,
            NarHashInput::FilesInNar(hasher) => hasher.finish()?,
        };
        ContentAddress::from_hash(self.method.method(), hash).ok()
    }
}

const MAX_OWN_HASH_POSITIONS: usize = 1 << 20;
const NAR_CLOSING_BYTES: &[u8; 16] = b"\x01\0\0\0\0\0\0\0)\0\0\0\0\0\0\0";

struct ZeroingContentHasher {
    hash: Context,
    own_hash: Vec<u8>,
    pending: Vec<u8>,
    hashed_bytes: usize,
    own_hash_positions: Vec<usize>,
}

impl ZeroingContentHasher {
    fn new(algorithm: Algorithm, own_hash: &str) -> Self {
        Self {
            hash: Context::new(algorithm),
            own_hash: own_hash.as_bytes().to_vec(),
            pending: Vec::new(),
            hashed_bytes: 0,
            own_hash_positions: Vec::new(),
        }
    }

    fn feed(&mut self, chunk: &[u8]) {
        if self.own_hash_positions.len() > MAX_OWN_HASH_POSITIONS {
            return;
        }
        self.pending.extend_from_slice(chunk);
        let length = self.own_hash.len();
        let mut start = 0;
        while let Some(offset) = self.pending[start..]
            .windows(length)
            .position(|window| window == self.own_hash)
        {
            start += offset;
            self.own_hash_positions.push(self.hashed_bytes + start);
            self.pending[start..start + length].fill(0);
            start += length;
        }
        let complete = self.pending.len().saturating_sub(length - 1);
        self.hash.update(&self.pending[..complete]);
        self.pending.drain(..complete);
        self.hashed_bytes += complete;
    }

    // Bytes past the end of the archive can imitate positions and give a modified NAR the same content address.
    fn finish(mut self) -> Option<Hash> {
        if self.own_hash_positions.len() > MAX_OWN_HASH_POSITIONS
            || !self.pending.ends_with(NAR_CLOSING_BYTES)
        {
            return None;
        }
        self.hash.update(&self.pending);
        for position in self.own_hash_positions {
            self.hash.update(format!("|{position}"));
        }
        Some(self.hash.finish())
    }
}

struct EntryModeAndHash {
    mode: &'static str,
    hash: Hash,
}

struct GitTreeEntry {
    name: Vec<u8>,
    object: EntryModeAndHash,
}

const GIT_DIRECTORY_MODE: &str = "40000";

impl GitTreeEntry {
    fn git_sort_key(&self) -> impl Iterator<Item = u8> + '_ {
        let directory_suffix = (self.object.mode == GIT_DIRECTORY_MODE).then_some(b'/');
        self.name.iter().copied().chain(directory_suffix)
    }
}

fn git_tree_hash(algorithm: Algorithm, mut entries: Vec<GitTreeEntry>) -> EntryModeAndHash {
    entries.sort_by(|left, right| left.git_sort_key().cmp(right.git_sort_key()));
    let mut tree = Vec::new();
    for GitTreeEntry { name, object } in &entries {
        tree.extend_from_slice(object.mode.as_bytes());
        tree.push(b' ');
        tree.extend_from_slice(name);
        tree.push(0);
        tree.extend_from_slice(object.hash.as_ref());
    }
    let mut hash = Context::new(algorithm);
    hash.update(format!("tree {}\0", tree.len()));
    hash.update(&tree);
    EntryModeAndHash {
        mode: GIT_DIRECTORY_MODE,
        hash: hash.finish(),
    }
}

#[derive(Default)]
struct UnclosedDirectory {
    entries: Vec<GitTreeEntry>,
    name_of_next_entry: Vec<u8>,
}

enum NarStringPart {
    Length { bytes: [u8; 8], filled: usize },
    Content { remaining: u64, padding: usize },
    Padding { remaining: usize },
}

const START_OF_NAR_STRING: NarStringPart = NarStringPart::Length {
    bytes: [0; 8],
    filled: 0,
};

enum ExpectedNarPart {
    Magic,
    ObjectOpening,
    TypeKeyword,
    Type,
    ExecutableOrContentsKeyword,
    EmptyExecutableValue,
    ContentsKeyword { mode: &'static str },
    Contents { mode: &'static str, hash: Context },
    TargetKeyword,
    Target,
    ObjectClosing(EntryModeAndHash),
    EntryOrDirectoryClosing,
    EntryOpening,
    NameKeyword,
    Name,
    NodeKeyword,
    EntryClosing,
    End(Hash),
    Malformed,
}

struct NarContentHasher {
    algorithm: Algorithm,
    hash_as_git_objects: bool,
    string_part: NarStringPart,
    string: Vec<u8>,
    expected: ExpectedNarPart,
    unclosed_directories: Vec<UnclosedDirectory>,
}

impl NarContentHasher {
    fn new(algorithm: Algorithm, hash_as_git_objects: bool) -> Self {
        Self {
            algorithm,
            hash_as_git_objects,
            string_part: START_OF_NAR_STRING,
            string: Vec::new(),
            expected: ExpectedNarPart::Magic,
            unclosed_directories: Vec::new(),
        }
    }

    fn feed(&mut self, mut chunk: &[u8]) {
        while !chunk.is_empty() && !matches!(self.expected, ExpectedNarPart::Malformed) {
            match self.feed_string_part(chunk) {
                Some(taken) => chunk = &chunk[taken..],
                None => self.expected = ExpectedNarPart::Malformed,
            }
        }
    }

    fn finish(self) -> Option<Hash> {
        match (self.expected, self.string_part) {
            (ExpectedNarPart::End(hash), NarStringPart::Length { filled: 0, .. }) => Some(hash),
            _ => None,
        }
    }

    fn feed_string_part(&mut self, chunk: &[u8]) -> Option<usize> {
        let taken = match &mut self.string_part {
            NarStringPart::Length { bytes, filled } => {
                let taken = chunk.len().min(bytes.len() - *filled);
                bytes[*filled..*filled + taken].copy_from_slice(&chunk[..taken]);
                *filled += taken;
                if *filled == bytes.len() {
                    let length = u64::from_le_bytes(*bytes);
                    self.start_string_content(length)?;
                }
                taken
            }
            NarStringPart::Content { remaining, .. } => {
                let taken = usize::try_from(*remaining).map_or(chunk.len(), |r| r.min(chunk.len()));
                *remaining -= taken as u64;
                match &mut self.expected {
                    ExpectedNarPart::Contents { hash, .. } => hash.update(&chunk[..taken]),
                    _ => self.string.extend_from_slice(&chunk[..taken]),
                }
                taken
            }
            NarStringPart::Padding { remaining } => {
                let taken = chunk.len().min(*remaining);
                if chunk[..taken].iter().any(|byte| *byte != 0) {
                    return None;
                }
                *remaining -= taken;
                taken
            }
        };
        if let NarStringPart::Content {
            remaining: 0,
            padding,
        } = self.string_part
        {
            self.string_part = NarStringPart::Padding { remaining: padding };
        }
        if let NarStringPart::Padding { remaining: 0 } = self.string_part {
            self.string_part = START_OF_NAR_STRING;
            self.parse_nar_token()?;
        }
        Some(taken)
    }

    fn start_string_content(&mut self, length: u64) -> Option<()> {
        self.string.clear();
        match &mut self.expected {
            ExpectedNarPart::Contents { hash, .. } => {
                if self.hash_as_git_objects {
                    hash.update(format!("blob {length}\0"));
                }
            }
            _ if length > MAX_NAR_STRING_BYTES => return None,
            _ => {}
        }
        self.string_part = NarStringPart::Content {
            remaining: length,
            padding: ((8 - length % 8) % 8) as usize,
        };
        Some(())
    }

    fn parse_nar_token(&mut self) -> Option<()> {
        use ExpectedNarPart as Part;
        let string = std::mem::take(&mut self.string);
        let expected = std::mem::replace(&mut self.expected, Part::Malformed);
        self.expected = match (expected, string.as_slice()) {
            (Part::Magic, b"nix-archive-1") => Part::ObjectOpening,
            (Part::ObjectOpening, b"(") => Part::TypeKeyword,
            (Part::TypeKeyword, b"type") => Part::Type,
            (Part::Type, b"regular") => Part::ExecutableOrContentsKeyword,
            (Part::Type, b"symlink") if self.hash_as_git_objects => Part::TargetKeyword,
            (Part::Type, b"directory") if self.hash_as_git_objects => {
                self.unclosed_directories.push(UnclosedDirectory::default());
                Part::EntryOrDirectoryClosing
            }
            (Part::ExecutableOrContentsKeyword, b"executable") => Part::EmptyExecutableValue,
            (Part::EmptyExecutableValue, b"") => Part::ContentsKeyword { mode: "100755" },
            (Part::ExecutableOrContentsKeyword, b"contents") => self.contents_with_mode("100644"),
            (Part::ContentsKeyword { mode }, b"contents") => self.contents_with_mode(mode),
            (Part::Contents { mode, hash }, _) => Part::ObjectClosing(EntryModeAndHash {
                mode,
                hash: hash.finish(),
            }),
            (Part::TargetKeyword, b"target") => Part::Target,
            (Part::Target, target) if !target.is_empty() && !target.contains(&0) => {
                let mut hash = Context::new(self.algorithm);
                hash.update(format!("blob {}\0", target.len()));
                hash.update(target);
                Part::ObjectClosing(EntryModeAndHash {
                    mode: "120000",
                    hash: hash.finish(),
                })
            }
            (Part::ObjectClosing(object), b")") => self.attach_to_parent_or_root(object),
            (Part::EntryOrDirectoryClosing, b"entry") => Part::EntryOpening,
            (Part::EntryOrDirectoryClosing, b")") => {
                let directory = self.unclosed_directories.pop()?;
                let tree = git_tree_hash(self.algorithm, directory.entries);
                self.attach_to_parent_or_root(tree)
            }
            (Part::EntryOpening, b"(") => Part::NameKeyword,
            (Part::NameKeyword, b"name") => Part::Name,
            (Part::Name, name) => {
                let directory = self.unclosed_directories.last_mut()?;
                let previous = directory.entries.last().map(|entry| entry.name.as_slice());
                let is_file_name = !matches!(name, b"" | b"." | b"..")
                    && !name.iter().any(|byte| matches!(byte, 0 | b'/'));
                if !is_file_name || previous.is_some_and(|previous| previous >= name) {
                    return None;
                }
                directory.name_of_next_entry = string;
                Part::NodeKeyword
            }
            (Part::NodeKeyword, b"node") => Part::ObjectOpening,
            (Part::EntryClosing, b")") => Part::EntryOrDirectoryClosing,
            _ => return None,
        };
        Some(())
    }

    fn contents_with_mode(&self, mode: &'static str) -> ExpectedNarPart {
        ExpectedNarPart::Contents {
            mode,
            hash: Context::new(self.algorithm),
        }
    }

    fn attach_to_parent_or_root(&mut self, object: EntryModeAndHash) -> ExpectedNarPart {
        match self.unclosed_directories.last_mut() {
            Some(directory) => {
                let name = std::mem::take(&mut directory.name_of_next_entry);
                directory.entries.push(GitTreeEntry { name, object });
                ExpectedNarPart::EntryClosing
            }
            None => ExpectedNarPart::End(object.hash),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nar(strings: &[&[u8]]) -> Vec<u8> {
        let mut nar = Vec::new();
        for string in [&b"nix-archive-1"[..]].iter().chain(strings) {
            nar.extend_from_slice(&(string.len() as u64).to_le_bytes());
            nar.extend_from_slice(string);
            nar.resize(nar.len().next_multiple_of(8), 0);
        }
        nar
    }

    fn file(contents: &'static [u8]) -> Vec<&'static [u8]> {
        vec![b"(", b"type", b"regular", b"contents", contents, b")"]
    }

    fn executable(contents: &'static [u8]) -> Vec<&'static [u8]> {
        vec![
            b"(",
            b"type",
            b"regular",
            b"executable",
            b"",
            b"contents",
            contents,
            b")",
        ]
    }

    fn symlink(target: &'static [u8]) -> Vec<&'static [u8]> {
        vec![b"(", b"type", b"symlink", b"target", target, b")"]
    }

    fn directory(entries: Vec<(&'static [u8], Vec<&'static [u8]>)>) -> Vec<&'static [u8]> {
        let mut strings: Vec<&[u8]> = vec![b"(", b"type", b"directory"];
        for (name, node) in entries {
            strings.extend([&b"entry"[..], b"(", b"name", name, b"node"]);
            strings.extend(node);
            strings.push(b")");
        }
        strings.push(b")");
        strings
    }

    fn tree_with_every_file_type() -> Vec<u8> {
        nar(&directory(vec![
            (b"a", directory(vec![(b"file", file(b"hello"))])),
            (b"a-b", directory(vec![(b"x", file(b"x"))])),
            (b"a.c", file(b"a.c")),
            (b"empty", directory(vec![])),
            (b"link", symlink(b"a/file")),
            (b"run", executable(b"#!/bin/sh\n")),
        ]))
    }

    fn content_address(method: &str, nar: &[u8], chunk_size: usize) -> Option<String> {
        let mut hasher = ContentAddressHasher::new(method.parse().unwrap());
        nar.chunks(chunk_size).for_each(|chunk| hasher.feed(chunk));
        hasher.finish().map(|address| {
            let hash = hex::encode(address.hash().digest_bytes());
            format!("{}:{hash}", address.method_algorithm())
        })
    }

    #[test]
    fn git_tree_hash_matches_nix_for_every_chunk_size() {
        let nar = tree_with_every_file_type();
        for chunk_size in [1, 7, 8, 64, nar.len()] {
            for expected in [
                "git:sha1:dee13881e5437ced38095aa06874f8bb76dc6af5",
                "git:sha256:1115b76a2321830dd1167e5d1aa61785d6624b0fd984405e47f0dcb6d0697518",
            ] {
                let (method, _) = expected.rsplit_once(':').unwrap();
                assert_eq!(
                    content_address(method, &nar, chunk_size).as_deref(),
                    Some(expected)
                );
            }
        }
    }

    #[test]
    fn recursive_hash_with_self_references_matches_nix_for_every_chunk_size() {
        let own_hash = "6hq42kcs3m6a9cv31m6mkfz0iql1r9zm";
        let nar = nar(&file(b"/nix/store/6hq42kcs3m6a9cv31m6mkfz0iql1r9zm-self\n"));
        let expected = "fixed:r:sha256:1wammgn07x6zn9hkbr1lx86smlkabr2vbvai16cp69ywlp0ia1wh"
            .parse::<ContentAddress>()
            .unwrap();
        for chunk_size in [1, 7, 31, 32, 33, nar.len()] {
            let mut hasher =
                ContentAddressHasher::new_with_own_hash(expected.method_algorithm(), own_hash);
            nar.chunks(chunk_size).for_each(|chunk| hasher.feed(chunk));
            assert_eq!(hasher.finish(), Some(expected), "chunks of {chunk_size}");
        }
    }

    fn recursive_sha256_with_own_hash(own_hash: &str, nar: &[u8]) -> Option<ContentAddress> {
        let method = ContentAddressMethodAlgorithm::NixArchive(Algorithm::SHA256);
        let mut hasher = ContentAddressHasher::new_with_own_hash(method, own_hash);
        nar.chunks(1 << 20).for_each(|chunk| hasher.feed(chunk));
        hasher.finish()
    }

    #[test]
    fn trailing_bytes_that_imitate_a_self_reference_position_are_refused() {
        let own_hash = "0123456789abcdfghijklmnpqrsvwxyz";
        let genuine = nar(&file(
            b"0123456789abcdfghijklmnpqrsvwxyz 0123456789abcdfghijklmnpqrsvwxyz",
        ));
        let first = genuine
            .windows(own_hash.len())
            .position(|window| window == own_hash.as_bytes())
            .unwrap();
        let mut forged = genuine.clone();
        forged[first..first + own_hash.len()].fill(0);
        forged.extend_from_slice(format!("|{first}").as_bytes());

        assert!(recursive_sha256_with_own_hash(own_hash, &genuine).is_some());
        assert_eq!(recursive_sha256_with_own_hash(own_hash, &forged), None);
    }

    #[test]
    fn number_of_self_references_is_limited() {
        let own_hash = "0123456789abcdfghijklmnpqrsvwxyz";
        for (copies, accepted) in [
            (MAX_OWN_HASH_POSITIONS, true),
            (MAX_OWN_HASH_POSITIONS + 1, false),
        ] {
            let mut nar = own_hash.repeat(copies).into_bytes();
            nar.extend_from_slice(NAR_CLOSING_BYTES);
            let computed = recursive_sha256_with_own_hash(own_hash, &nar);
            assert_eq!(computed.is_some(), accepted, "{copies} copies");
        }
    }

    #[test]
    fn git_hash_of_a_root_file_is_its_blob_hash() {
        let blob = "git:sha1:b6fc4c620b67d95f953a5c1c1230aaab5db5a1b0";
        for strings in [file(b"hello"), executable(b"hello"), symlink(b"hello")] {
            assert_eq!(
                content_address("git:sha1", &nar(&strings), 3).as_deref(),
                Some(blob)
            );
        }
    }

    #[test]
    fn flat_and_text_hash_the_contents_of_one_file() {
        for contents in [&b""[..], b"x", b"exactly8", b"nine bytes"] {
            for chunk_size in [1, 8, 1024] {
                let hash = hex::encode(Algorithm::SHA256.digest(contents));
                for strings in [file(contents), executable(contents)] {
                    assert_eq!(
                        content_address("sha256", &nar(&strings), chunk_size),
                        Some(format!("sha256:{hash}"))
                    );
                }
                assert_eq!(
                    content_address("text:sha256", &nar(&file(contents)), chunk_size),
                    Some(format!("text:sha256:{hash}"))
                );
            }
        }
        for strings in [symlink(b"x"), directory(vec![(b"a", file(b"a"))])] {
            assert_eq!(content_address("sha256", &nar(&strings), 1024), None);
            assert_eq!(content_address("text:sha256", &nar(&strings), 1024), None);
        }
    }

    #[test]
    fn git_refuses_hash_algorithms_that_nix_refuses() {
        let nar = tree_with_every_file_type();
        for method in ["git:md5", "git:sha512"] {
            assert_eq!(content_address(method, &nar, 1024), None);
        }
    }

    #[test]
    fn git_refuses_malformed_nars() {
        let one = |name: &'static [u8]| nar(&directory(vec![(name, file(b"x"))]));
        assert!(content_address("git:sha1", &one(b"a"), 1024).is_some());
        for name in [&b""[..], b".", b"..", b"a/b", b"a\0b"] {
            assert_eq!(content_address("git:sha1", &one(name), 1024), None);
        }
        for names in [[b"b", b"a"], [b"a", b"a"]] {
            let entries = names.map(|name| (&name[..], file(b"x")));
            let unsorted = nar(&directory(entries.into()));
            assert_eq!(content_address("git:sha1", &unsorted, 1024), None);
        }

        let complete = tree_with_every_file_type();
        for end in [0, 8, complete.len() - 8, complete.len() - 1] {
            assert_eq!(content_address("git:sha1", &complete[..end], 1024), None);
        }
        for extra in [&[0][..], &[0; 8]] {
            let trailing = [&complete[..], extra].concat();
            assert_eq!(content_address("git:sha1", &trailing, 1024), None);
        }

        let mut padded = nar(&file(b"hello"));
        let padding = padded.len() - 17;
        padded[padding] = 1;
        assert_eq!(content_address("git:sha1", &padded, 1024), None);
    }
}
