/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::SourceError;
use ::ssh_key::{
    Algorithm, LineEnding, PrivateKey, private::Ed25519Keypair, private::Ed25519PrivateKey,
    private::KeypairData, public::Ed25519PublicKey,
};
use anyhow::Result;
use base64::{Engine, engine::general_purpose};
use ed25519_compact::KeyPair;
use gradient_types::*;
pub fn generate_ssh_key(secret_file: &str) -> Result<(String, String), SourceError> {
    let secret = gradient_types::input::load_secret_bytes(secret_file).map_err(|e| {
        SourceError::FileRead {
            reason: e.to_string(),
        }
    })?;

    let keypair = KeyPair::generate();

    let public_key_bytes: [u8; 32] = keypair
        .pk
        .as_slice()
        .try_into()
        .map_err(|_| SourceError::SshKeyGeneration)?;
    let private_key_bytes: [u8; 32] = keypair
        .sk
        .seed()
        .as_slice()
        .try_into()
        .map_err(|_| SourceError::SshKeyGeneration)?;

    let keypair_data = KeypairData::Ed25519(Ed25519Keypair {
        public: Ed25519PublicKey::try_from(&public_key_bytes[..])
            .map_err(|_| SourceError::SshKeyGeneration)?,
        private: Ed25519PrivateKey::from_bytes(&private_key_bytes),
    });
    let private_key =
        PrivateKey::new(keypair_data, "").map_err(|_| SourceError::SshKeyGeneration)?;

    let private_key_openssh = private_key
        .to_openssh(LineEnding::LF)
        .map_err(|_| SourceError::SshKeyGeneration)?;

    let public_key_parts = private_key
        .public_key()
        .to_openssh()
        .map_err(|_| SourceError::SshKeyGeneration)?
        .to_string();

    let public_key_data = public_key_parts
        .split_whitespace()
        .nth(1)
        .ok_or(SourceError::InvalidSshKey)?;

    let public_key_openssh = format!("{} {}", Algorithm::Ed25519.as_str(), public_key_data);

    let encrypted_private_key =
        crypter::encrypt_with_password(secret.expose(), private_key_openssh.as_bytes())
            .ok_or(SourceError::CryptographicOperation)?;

    let encrypted_private_key = general_purpose::STANDARD.encode(&encrypted_private_key);

    Ok((encrypted_private_key, public_key_openssh))
}

pub fn decrypt_ssh_private_key(
    secret_file: &str,
    project: MProject,
    serve_url: &str,
) -> Result<(SecretString, String), SourceError> {
    let encrypted_private_key = general_purpose::STANDARD
        .decode(project.clone().private_key)
        .map_err(|e| SourceError::ProjectKeyDecoding {
            project: project.name.clone(),
            reason: format!("{}. The private key in the database appears to be corrupted or not properly base64-encoded.", e)
        })?;

    let decrypted_private_key = crate::secret::decrypt_text(secret_file, encrypted_private_key)?
        .ok_or_else(|| SourceError::KeyDecryption {
            project: project.name.clone(),
        })?;

    let formatted_public_key = format_public_key(project, serve_url);
    Ok((
        with_final_newline(&decrypted_private_key),
        formatted_public_key,
    ))
}

fn with_final_newline(key: &SecretString) -> SecretString {
    let mut text = String::with_capacity(key.expose().len() + 1);
    text.push_str(key.expose());
    text.push('\n');
    SecretString::new(text)
}

pub fn format_public_key(project: MProject, serve_url: &str) -> String {
    let hostname = serve_url
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .split('/')
        .next()
        .unwrap_or(serve_url);
    format!("{} {}-{}", project.public_key, hostname, project.name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDateTime;

    fn make_project(name: &str, public_key: &str) -> MProject {
        MProject {
            owner_team: None,
            deleting_server_instance: None,
            deleting_run_id: None,
            id: gradient_types::ids::ProjectId::nil(),
            name: name.to_string(),
            display_name: name.to_string(),
            description: String::new(),
            public_key: public_key.to_string(),
            private_key: String::new(),
            public: false,
            hide_build_requests: false,
            allow_exec_in_build_requests: false,
            enable_nix_channels: false,
            git_credential_hosts: Vec::new(),
            created_by: Some(gradient_types::ids::UserId::nil()),
            created_at: NaiveDateTime::default(),
            managed: false,
        }
    }

    #[test]
    fn format_public_key_strips_scheme_and_path() {
        for url in [
            "https://example.com",
            "https://example.com/api/v1",
            "http://example.com",
            "example.com",
        ] {
            let project = make_project("myproject", "ssh-ed25519 AAAA");
            assert_eq!(
                format_public_key(project, url),
                "ssh-ed25519 AAAA example.com-myproject",
                "{url}"
            );
        }
    }

    #[test]
    fn decrypt_ssh_key_corrupt_base64_fails() {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut f, b"test-secret-key-32-bytes-padding!").unwrap();
        let path = f.path().to_string_lossy().to_string();
        let mut project = make_project("o", "ssh-ed25519 AAAA");
        project.private_key = "!!!not-base64!!!".to_string();
        let result = decrypt_ssh_private_key(&path, project, "https://example.com");
        assert!(matches!(
            result,
            Err(SourceError::ProjectKeyDecoding { .. })
        ));
    }

    #[test]
    fn decrypt_ssh_key_rejects_plaintext_payloads() {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut f, b"test-secret-key-32-bytes-padding!").unwrap();
        let path = f.path().to_string_lossy().to_string();

        let pem = "-----BEGIN OPENSSH PRIVATE KEY-----\nfake\n-----END OPENSSH PRIVATE KEY-----";
        let mut with_pem = make_project("o", "ssh-ed25519 AAAA");
        with_pem.private_key = general_purpose::STANDARD.encode(pem);
        assert!(matches!(
            decrypt_ssh_private_key(&path, with_pem, "https://example.com"),
            Err(SourceError::KeyDecryption { .. })
        ));

        let mut with_garbage = make_project("o", "ssh-ed25519 AAAA");
        with_garbage.private_key = general_purpose::STANDARD.encode(b"random garbage not a key");
        assert!(matches!(
            decrypt_ssh_private_key(&path, with_garbage, "https://example.com"),
            Err(SourceError::KeyDecryption { .. })
        ));
    }

    #[test]
    fn generate_ssh_key_decrypts_to_openssh_pem() {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut f, b"test-secret-key-32-bytes-padding!").unwrap();
        let path = f.path().to_string_lossy().to_string();
        let (enc_priv, pub_openssh) = generate_ssh_key(&path).expect("generate failed");
        assert!(pub_openssh.starts_with("ssh-ed25519 "));

        let mut project = make_project("myproject", &pub_openssh);
        project.private_key = enc_priv;
        let (priv_pem, pub_formatted) =
            decrypt_ssh_private_key(&path, project, "https://example.com").expect("decrypt failed");
        assert!(
            priv_pem
                .expose()
                .starts_with("-----BEGIN OPENSSH PRIVATE KEY-----")
        );
        assert!(pub_formatted.starts_with(&pub_openssh));
        assert!(pub_formatted.ends_with(" example.com-myproject"));
    }
}
