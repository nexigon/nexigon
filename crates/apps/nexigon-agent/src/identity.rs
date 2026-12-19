//! Load the device certificate and private key or delegate signing to a configured
//! signer.

use std::io::ErrorKind;
use std::path::Path;
use std::process::Stdio;

use anyhow::Context;
use anyhow::bail;
use nexigon_cert::SignatureAlgorithm;
use nexigon_client::ClientIdentity;
use nexigon_ids::ids::DeviceFingerprint;
use tracing::info;

use crate::config::Config;
use crate::config::KeyAlgorithm;
use crate::config::SignerConfig;
use crate::signer;

#[derive(Debug)]
pub(crate) struct DeviceIdentity {
    pub(crate) client_identity: ClientIdentity,
    pub(crate) fingerprint: DeviceFingerprint,
}

/// Load the configured signing identity and compute the device fingerprint.
pub(crate) async fn load_device_identity(
    config: &Config,
    config_dir: &Path,
) -> anyhow::Result<DeviceIdentity> {
    let cert_path = config_dir.join(
        config
            .ssl_cert
            .as_deref()
            .unwrap_or(Path::new("/etc/nexigon/agent/ssl/cert.pem")),
    );
    let client_identity = match &config.signer {
        Some(signer) => load_signer_identity(config, config_dir, signer, &cert_path).await?,
        None => load_pem_identity(config, config_dir, &cert_path).await?,
    };
    let output = tokio::process::Command::new(config_dir.join(&config.fingerprint_script))
        .stderr(Stdio::inherit())
        .stdout(Stdio::piped())
        .output()
        .await
        .context("running fingerprint script")?;
    if !output.status.success() {
        // Existing devices may depend on these exact bytes to reconnect after an upgrade.
        tracing::warn!(
            status = %output.status,
            "fingerprint script failed, using its stdout for compatibility"
        );
    }
    let fingerprint = DeviceFingerprint::from_data(&output.stdout);
    Ok(DeviceIdentity {
        client_identity,
        fingerprint,
    })
}

/// Load the identity with the private key held by the configured signer.
///
/// Generates a certificate signed by the signer if none exists.
async fn load_signer_identity(
    config: &Config,
    config_dir: &Path,
    signer: &SignerConfig,
    cert_path: &Path,
) -> anyhow::Result<ClientIdentity> {
    if config.ssl_key.is_some() {
        bail!("set either ssl-key or signer, not both");
    }
    if config.ssl_key_algorithm.is_some() {
        bail!("ssl-key-algorithm does not apply to a signer, whose key is created in hardware");
    }
    let key = signer::load_signer_key(signer, config_dir)
        .await
        .context("cannot load device key from signer")?;
    if !validate_regular_if_present(cert_path, "SSL certificate").await? {
        info!(?cert_path, "generating SSL certificate with signer");
        let certificate = tokio::task::spawn_blocking({
            let key = key.clone();
            move || nexigon_cert::generate_self_signed_certificate_for(&key)
        })
        .await
        .expect("certificate generation does not panic")
        .map_err(anyhow::Error::from_boxed)
        .context("cannot generate SSL certificate with signer")?;
        nexigon_common::secure_file::write_public(
            cert_path,
            certificate.to_pem(),
            config.ssl_cert.is_none(),
        )
        .await
        .context("cannot create certificate atomically")?;
    }
    let cert = nexigon_common::secure_file::read_regular(cert_path)
        .await
        .context("cannot read certificate")?;
    let cert = String::from_utf8(cert).context("certificate is not valid UTF-8")?;
    ClientIdentity::from_external_key(&cert, key).with_context(|| {
        format!(
            "cannot use SSL certificate {} with the signer's key",
            cert_path.display()
        )
    })
}

/// Load the identity with the private key from a PEM file.
///
/// Generates a private key and certificate if neither exists.
async fn load_pem_identity(
    config: &Config,
    config_dir: &Path,
    cert_path: &Path,
) -> anyhow::Result<ClientIdentity> {
    let key_path = config_dir.join(
        config
            .ssl_key
            .as_deref()
            .unwrap_or(Path::new("/etc/nexigon/agent/ssl/key.pem")),
    );
    let cert_exists = validate_regular_if_present(cert_path, "SSL certificate").await?;
    let key_exists = validate_regular_if_present(&key_path, "SSL private key").await?;
    match (cert_exists, key_exists) {
        (false, true) => bail!("found SSL key but certificate is missing"),
        (true, false) => bail!("found SSL certificate but private key is missing"),
        (false, false) => {
            info!(?cert_path, "generating SSL certificate and key");
            generate_device_identity_files(
                cert_path,
                &key_path,
                config
                    .ssl_key_algorithm
                    .as_ref()
                    .unwrap_or(&KeyAlgorithm::EcdsaP256),
                config.ssl_cert.is_none(),
                config.ssl_key.is_none(),
            )
            .await?;
        }
        (true, true) => {}
    }
    let cert = nexigon_common::secure_file::read_regular(cert_path)
        .await
        .context("cannot read certificate")?;
    let key = nexigon_common::secure_file::read_private(&key_path)
        .await
        .context("cannot read private key")?;
    let cert = String::from_utf8(cert).context("certificate is not valid UTF-8")?;
    let key = String::from_utf8(key).context("private key is not valid UTF-8")?;
    ClientIdentity::from_pem(&cert, &key).context("cannot parse identity")
}

/// Persist the private key before publishing its certificate.
async fn generate_device_identity_files(
    cert_path: &Path,
    key_path: &Path,
    algorithm: &KeyAlgorithm,
    protect_cert_parent: bool,
    protect_key_parent: bool,
) -> anyhow::Result<()> {
    let algorithm = match algorithm {
        KeyAlgorithm::EcdsaP256 => SignatureAlgorithm::EcdsaP256Sha256,
        KeyAlgorithm::EcdsaP384 => SignatureAlgorithm::EcdsaP384Sha384,
        KeyAlgorithm::MlDsa44 => SignatureAlgorithm::MlDsa44,
        KeyAlgorithm::MlDsa65 => SignatureAlgorithm::MlDsa65,
        KeyAlgorithm::MlDsa87 => SignatureAlgorithm::MlDsa87,
    };
    let (certificate, key) = nexigon_cert::generate_self_signed_certificate_with(algorithm);
    nexigon_common::secure_file::write_private(key_path, key, protect_key_parent)
        .await
        .context("cannot create private key securely")?;
    nexigon_common::secure_file::write_public(cert_path, certificate.to_pem(), protect_cert_parent)
        .await
        .context("cannot create certificate atomically")?;
    Ok(())
}

/// Distinguish a missing file from an invalid path. The private key read repairs
/// permissions on the opened descriptor when possible, so a loose mode alone
/// must not prevent startup.
async fn validate_regular_if_present(path: &Path, description: &str) -> anyhow::Result<bool> {
    match nexigon_common::secure_file::validate_regular(path).await {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) if error.kind() == ErrorKind::InvalidInput => {
            Err(error).with_context(|| format!("{description} must be a non-symlink regular file"))
        }
        Err(error) => Err(error).with_context(|| format!("cannot inspect {}", path.display())),
    }
}

#[cfg(all(test, unix))]
mod credential_file_tests {
    use std::os::unix::fs::PermissionsExt;

    use tempfile::tempdir;

    use super::KeyAlgorithm;
    use super::generate_device_identity_files;
    use super::validate_regular_if_present;
    use crate::load_config;

    /// Generated keys must be private from their first appearance on disk.
    #[tokio::test]
    async fn generated_private_key_is_atomic_and_mode_0600() {
        let root = tempdir().unwrap();
        let identity_dir = root.path().join("identity");
        let cert_path = identity_dir.join("cert.pem");
        let key_path = identity_dir.join("key.pem");

        generate_device_identity_files(&cert_path, &key_path, &KeyAlgorithm::EcdsaP256, true, true)
            .await
            .unwrap();

        assert_eq!(
            std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777,
            0o600,
        );
        assert_eq!(
            std::fs::metadata(&identity_dir)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700,
        );
        assert!(
            validate_regular_if_present(&key_path, "test key")
                .await
                .unwrap()
        );
    }

    /// Accept a legacy mode but refuse to follow a link to a key.
    #[tokio::test]
    async fn existing_insecure_private_key_is_accepted_but_symlink_is_rejected() {
        let root = tempdir().unwrap();
        let key_path = root.path().join("key.pem");
        std::fs::write(&key_path, b"key").unwrap();
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            validate_regular_if_present(&key_path, "test key")
                .await
                .unwrap()
        );

        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link_path = root.path().join("key-link.pem");
        std::os::unix::fs::symlink(&key_path, &link_path).unwrap();
        assert!(
            validate_regular_if_present(&link_path, "test key")
                .await
                .is_err()
        );
    }

    /// Repair permissions only on the opened file, never through a symlink.
    #[tokio::test]
    async fn config_read_repairs_mode_but_never_follows_a_symlink() {
        let root = tempdir().unwrap();
        let config_path = root.path().join("agent.toml");
        std::fs::write(&config_path, "fingerprint-script = \"fingerprint\"\n").unwrap();
        std::fs::set_permissions(&config_path, std::fs::Permissions::from_mode(0o644)).unwrap();

        load_config(&config_path).await.unwrap();
        assert_eq!(
            std::fs::metadata(&config_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600,
        );

        let link_path = root.path().join("agent-link.toml");
        std::os::unix::fs::symlink(&config_path, &link_path).unwrap();
        assert!(load_config(&link_path).await.is_err());
    }
}

#[cfg(all(test, unix))]
mod signer_identity_tests {
    use nexigon_ids::ids::DeviceFingerprint;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use tempfile::TempDir;
    use tempfile::tempdir;

    use super::load_device_identity;
    use crate::load_config;

    /// Without a certificate, the agent obtains the public key from the signer
    /// script, has it sign a new certificate, and reuses that certificate later.
    #[tokio::test]
    async fn signer_generates_and_reuses_the_certificate() {
        let root = device_with_signer(&signer_script(OPENSSL_SIGN), "");
        let (config, config_dir) = load_config(&root.path().join("agent.toml")).await.unwrap();

        load_device_identity(&config, &config_dir).await.unwrap();
        let certificate = std::fs::read(root.path().join("cert.pem")).unwrap();
        load_device_identity(&config, &config_dir).await.unwrap();

        assert_eq!(
            std::fs::read(root.path().join("cert.pem")).unwrap(),
            certificate
        );
    }

    /// Upgrades must preserve the identity of a device whose script writes a valid
    /// fingerprint but exits unsuccessfully.
    #[tokio::test]
    async fn fingerprint_uses_exact_stdout_even_on_nonzero_exit() {
        let root = device_with_signer(&signer_script(OPENSSL_SIGN), "");
        write_executable(
            &root.path().join("fingerprint"),
            "#!/bin/sh\necho device\nexit 7\n",
        );
        let (config, config_dir) = load_config(&root.path().join("agent.toml")).await.unwrap();
        let identity = load_device_identity(&config, &config_dir).await.unwrap();
        assert_eq!(
            identity.fingerprint,
            DeviceFingerprint::from_data(b"device\n")
        );
    }

    /// The signer signs on a runtime worker thread, where rustls signs TLS
    /// handshakes, and its signature verifies with the public key.
    #[tokio::test(flavor = "multi_thread")]
    async fn signer_signs_on_a_runtime_worker() {
        let root = device_with_signer(&signer_script(OPENSSL_SIGN), "");
        let (config, config_dir) = load_config(&root.path().join("agent.toml")).await.unwrap();
        let key = crate::signer::load_signer_key(config.signer.as_ref().unwrap(), &config_dir)
            .await
            .unwrap();

        tokio::spawn(async move { key.sign(b"handshake transcript") })
            .await
            .unwrap()
            .unwrap();
    }

    /// Signer failures, timeouts, and invalid signatures are reported clearly,
    /// and the agent neither creates a certificate nor falls back to a key file.
    #[tokio::test]
    async fn signer_failures_are_reported_without_creating_an_identity() {
        let locked = signer_script("echo 'key is SIGN_LOCKED' >&2; exit 3");
        let hanging = signer_script("sleep 10");
        let invalid = signer_script("cat >/dev/null; printf 'not a signature'");
        for (script, timeout, expected) in [
            (
                locked.as_str(),
                "",
                "failed operation `sign` with exit status: 3: key is SIGN_LOCKED",
            ),
            (
                hanging.as_str(),
                "timeout-secs = 1",
                "timed out after 1 seconds in operation `sign`",
            ),
            (
                invalid.as_str(),
                "",
                "signature does not verify with the public key",
            ),
        ] {
            let root = device_with_signer(script, timeout);
            let (config, config_dir) = load_config(&root.path().join("agent.toml")).await.unwrap();

            let error = load_device_identity(&config, &config_dir)
                .await
                .unwrap_err();

            assert!(format!("{error:#}").contains(expected), "{error:#}");
            assert!(!root.path().join("cert.pem").exists());
        }
    }

    /// Signs stdin with the software key `$KEY`.
    const OPENSSL_SIGN: &str = "openssl dgst -sha256 -sign \"$KEY\"";

    /// Signer script that reads the public key of the software key `$KEY` with
    /// OpenSSL and runs the given command for the `sign` operation. Requires an
    /// `openssl` executable.
    fn signer_script(sign: &str) -> String {
        format!(
            "#!/bin/sh\nset -e\nKEY=\"$(dirname \"$0\")/key.pem\"\ncase \"$1\" in\n  public-key) openssl pkey -in \"$KEY\" -pubout -outform DER ;;\n  sign) {sign} ;;\nesac\n"
        )
    }

    /// Create a device directory with the given signer script and options.
    fn device_with_signer(script: &str, signer_options: &str) -> TempDir {
        let root = tempdir().unwrap();
        let (_, key) = nexigon_cert::generate_self_signed_certificate();
        std::fs::write(root.path().join("key.pem"), key).unwrap();
        write_executable(&root.path().join("fingerprint"), "#!/bin/sh\necho device\n");
        write_executable(&root.path().join("signer"), script);
        std::fs::write(
            root.path().join("agent.toml"),
            format!(
                "fingerprint-script = \"fingerprint\"\nssl-cert = \"cert.pem\"\n\n[signer]\nscript = \"signer\"\n{signer_options}\n"
            ),
        )
        .unwrap();
        root
    }

    fn write_executable(path: &Path, contents: &str) {
        std::fs::write(path, contents).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}
