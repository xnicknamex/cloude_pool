//! TLS for the HTTPS service: the owner's PEM certificate and key when
//! given, otherwise a self-signed certificate generated once and kept in the
//! state directory (owner decision, ADR 0010). There is no cleartext mode.
//!
//! The generated certificate is replaced when its names change or it is
//! within 30 days of expiry; its SHA-256 fingerprint is reported at startup
//! so the owner can check what a client is asked to trust.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::clock::utc_date;

/// PEM files larger than this are refused before parsing.
const MAX_PEM_BYTES: u64 = 1024 * 1024;
const DAY_MS: i64 = 86_400_000;
/// Lifetime of a generated certificate.
const GENERATED_DAYS: i64 = 730;
/// A generated certificate this close to expiry is replaced at startup.
const RENEW_BEFORE_DAYS: i64 = 30;

const TLS_DIR: &str = "tls";
const CERT_FILE: &str = "self-signed.crt.pem";
const KEY_FILE: &str = "self-signed.key.pem";
const META_FILE: &str = "self-signed.meta";
const META_MAGIC: &str = "cloude_pool self-signed v1";

#[derive(Debug, thiserror::Error)]
pub enum TlsError {
    #[error("{}: {source}", .path.display())]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{}: larger than 1 MiB", .0.display())]
    TooLarge(PathBuf),
    #[error("{}: no PEM certificate found", .0.display())]
    NoCertificate(PathBuf),
    #[error("{}: no usable PEM private key ({reason})", .path.display())]
    NoKey { path: PathBuf, reason: String },
    #[error("{}: {reason}", .path.display())]
    BadPem { path: PathBuf, reason: String },
    #[error("{}: readable by other users; it must be owner-only (0600)", .0.display())]
    Permissions(PathBuf),
    #[error("TLS configuration rejected: {0}")]
    Rustls(#[from] rustls::Error),
    #[error("certificate generation failed: {0}")]
    Generate(#[from] rcgen::Error),
    #[error("certificate name {0:?} is not a DNS name or IP address")]
    BadName(String),
    #[error("the system clock is unavailable")]
    Clock,
}

/// Where the server certificate comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TlsSource {
    /// The owner's PEM files: a certificate chain and its private key.
    Files { cert: PathBuf, key: PathBuf },
    /// A self-signed certificate for these DNS names and IP addresses.
    Generated { names: Vec<String> },
}

/// How the loaded certificate came to be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CertOrigin {
    Files,
    /// `created` is false when an existing generated certificate was reused.
    Generated {
        cert_path: PathBuf,
        created: bool,
    },
}

/// A ready server configuration and facts to report.
#[derive(Debug, Clone)]
pub struct LoadedTls {
    pub config: Arc<rustls::ServerConfig>,
    /// SHA-256 of the leaf certificate, as colon-separated hex.
    pub fingerprint: String,
    pub origin: CertOrigin,
}

/// Loads (or for [`TlsSource::Generated`], creates or renews) the server
/// certificate. `now_ms` is the wall-clock time.
pub fn load(source: &TlsSource, state_dir: &Path, now_ms: i64) -> Result<LoadedTls, TlsError> {
    match source {
        TlsSource::Files { cert, key } => {
            let certs = read_certs(cert)?;
            let key = read_key(key)?;
            let fingerprint = fingerprint(&certs[0]);
            Ok(LoadedTls {
                config: server_config(certs, key)?,
                fingerprint,
                origin: CertOrigin::Files,
            })
        }
        TlsSource::Generated { names } => generated(state_dir, names, now_ms),
    }
}

/// TLS 1.2 and 1.3 with rustls' safe defaults and the aws-lc-rs provider
/// (which prefers the hybrid post-quantum X25519MLKEM768 key exchange),
/// HTTP/1.1 only.
fn server_config(
    certs: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> Result<Arc<rustls::ServerConfig>, TlsError> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, key)?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

pub fn fingerprint(cert: &CertificateDer<'_>) -> String {
    let digest = Sha256::digest(cert.as_ref());
    let mut text = String::with_capacity(95);
    for (i, byte) in digest.iter().enumerate() {
        if i > 0 {
            text.push(':');
        }
        text.push_str(&format!("{byte:02X}"));
    }
    text
}

fn io_error(path: &Path) -> impl FnOnce(std::io::Error) -> TlsError + '_ {
    move |source| TlsError::Io {
        path: path.to_owned(),
        source,
    }
}

fn read_bounded(path: &Path) -> Result<Zeroizing<Vec<u8>>, TlsError> {
    let len = fs::metadata(path).map_err(io_error(path))?.len();
    if len > MAX_PEM_BYTES {
        return Err(TlsError::TooLarge(path.to_owned()));
    }
    Ok(Zeroizing::new(fs::read(path).map_err(io_error(path))?))
}

fn read_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>, TlsError> {
    let bytes = read_bounded(path)?;
    let certs = CertificateDer::pem_slice_iter(&bytes)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| TlsError::BadPem {
            path: path.to_owned(),
            reason: e.to_string(),
        })?;
    if certs.is_empty() {
        return Err(TlsError::NoCertificate(path.to_owned()));
    }
    Ok(certs)
}

fn read_key(path: &Path) -> Result<PrivateKeyDer<'static>, TlsError> {
    let bytes = read_bounded(path)?;
    // The error text names the PEM problem, never key material.
    PrivateKeyDer::from_pem_slice(&bytes).map_err(|e| TlsError::NoKey {
        path: path.to_owned(),
        reason: e.to_string(),
    })
}

// ------------------------------------------------------------ generated

/// Names of a generated certificate, sorted and deduplicated so their order
/// on the command line does not force a new certificate.
fn canonical_names(names: &[String]) -> Result<Vec<String>, TlsError> {
    let mut out: Vec<String> = Vec::with_capacity(names.len());
    for name in names {
        let name = name.trim().to_ascii_lowercase();
        let valid = name.parse::<std::net::IpAddr>().is_ok()
            || (!name.is_empty()
                && name.len() <= 253
                && name.split('.').all(|label| {
                    !label.is_empty()
                        && label.len() <= 63
                        && label
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                        && !label.starts_with('-')
                        && !label.ends_with('-')
                }));
        if !valid {
            return Err(TlsError::BadName(name));
        }
        out.push(name);
    }
    out.sort();
    out.dedup();
    if out.is_empty() {
        return Err(TlsError::BadName(String::new()));
    }
    Ok(out)
}

struct Meta {
    not_after_ms: i64,
    names: Vec<String>,
}

fn read_meta(path: &Path) -> Option<Meta> {
    let text = fs::read_to_string(path).ok()?;
    let mut lines = text.lines();
    if lines.next()? != META_MAGIC {
        return None;
    }
    let not_after_ms = lines.next()?.strip_prefix("not_after_ms ")?.parse().ok()?;
    let names = lines
        .map(|line| line.strip_prefix("name ").map(str::to_owned))
        .collect::<Option<Vec<_>>>()?;
    Some(Meta {
        not_after_ms,
        names,
    })
}

fn generated(state_dir: &Path, names: &[String], now_ms: i64) -> Result<LoadedTls, TlsError> {
    let names = canonical_names(names)?;
    let dir = state_dir.join(TLS_DIR);
    let cert_path = dir.join(CERT_FILE);
    let key_path = dir.join(KEY_FILE);
    let reusable = read_meta(&dir.join(META_FILE)).is_some_and(|meta| {
        meta.names == names && meta.not_after_ms - RENEW_BEFORE_DAYS * DAY_MS > now_ms
    });
    if reusable {
        // A crash while replacing files can leave a missing, damaged, or
        // mismatched pair: that is regenerated. A key with loose
        // permissions or an unreadable file is the owner's to fix.
        match load_generated(&cert_path, &key_path) {
            Ok(loaded) => return Ok(loaded),
            Err(e @ TlsError::Permissions(_)) => return Err(e),
            Err(TlsError::Io { path, source }) if source.kind() != std::io::ErrorKind::NotFound => {
                return Err(TlsError::Io { path, source });
            }
            Err(_) => {}
        }
    }
    generate(&dir, &names, now_ms)?;
    let mut loaded = load_generated(&cert_path, &key_path)?;
    loaded.origin = CertOrigin::Generated {
        cert_path,
        created: true,
    };
    Ok(loaded)
}

fn load_generated(cert_path: &Path, key_path: &Path) -> Result<LoadedTls, TlsError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(key_path)
            .map_err(io_error(key_path))?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            return Err(TlsError::Permissions(key_path.to_owned()));
        }
    }
    let certs = read_certs(cert_path)?;
    let key = read_key(key_path)?;
    let fingerprint = fingerprint(&certs[0]);
    Ok(LoadedTls {
        config: server_config(certs, key)?,
        fingerprint,
        origin: CertOrigin::Generated {
            cert_path: cert_path.to_owned(),
            created: false,
        },
    })
}

fn generate(dir: &Path, names: &[String], now_ms: i64) -> Result<(), TlsError> {
    let today = now_ms.div_euclid(DAY_MS) * DAY_MS;
    let not_after_ms = today + GENERATED_DAYS * DAY_MS;
    let date = |ms: i64| {
        let (year, month, day) = utc_date(ms);
        i32::try_from(year)
            .map(|year| rcgen::date_time_ymd(year, month, day))
            .map_err(|_| TlsError::Clock)
    };
    let mut params = rcgen::CertificateParams::new(names.to_vec())?;
    params.not_before = date(today - DAY_MS)?;
    params.not_after = date(not_after_ms)?;
    params.distinguished_name = rcgen::DistinguishedName::new();
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "cloude_pool self-signed");
    params.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    let key_pair = rcgen::KeyPair::generate()?;
    let cert = params.self_signed(&key_pair)?;

    create_private_dir(dir)?;
    let key_pem = Zeroizing::new(key_pair.serialize_pem());
    let mut meta = format!("{META_MAGIC}\nnot_after_ms {not_after_ms}\n");
    for name in names {
        meta.push_str(&format!("name {name}\n"));
    }
    // The metadata is replaced last: until then a restart sees the old
    // names (or none) and generates again.
    let meta_path = dir.join(META_FILE);
    remove_if_present(&meta_path)?;
    write_atomic(&dir.join(KEY_FILE), key_pem.as_bytes(), true)?;
    write_atomic(&dir.join(CERT_FILE), cert.pem().as_bytes(), false)?;
    write_atomic(&meta_path, meta.as_bytes(), false)?;
    Ok(())
}

fn remove_if_present(path: &Path) -> Result<(), TlsError> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(io_error(path)(e)),
        _ => Ok(()),
    }
}

fn create_private_dir(dir: &Path) -> Result<(), TlsError> {
    // Only Unix sets a mode; elsewhere the builder is used as created.
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => Err(io_error(dir)(e)),
        _ => Ok(()),
    }
}

fn write_atomic(path: &Path, contents: &[u8], private: bool) -> Result<(), TlsError> {
    let tmp = path.with_extension("tmp");
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    let mode = if private { 0o600 } else { 0o644 };
    #[cfg(not(unix))]
    let _ = private;
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode);
    }
    let mut file = options.open(&tmp).map_err(io_error(&tmp))?;
    #[cfg(unix)]
    {
        // A pre-existing temporary file keeps its old mode; reset it.
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(mode))
            .map_err(io_error(&tmp))?;
    }
    file.write_all(contents).map_err(io_error(&tmp))?;
    file.sync_all().map_err(io_error(&tmp))?;
    drop(file);
    fs::rename(&tmp, path).map_err(io_error(path))?;
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        fs::File::open(parent)
            .and_then(|dir| dir.sync_all())
            .map_err(io_error(parent))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn names_are_validated_and_canonical() {
        let names = canonical_names(&[
            "LocalHost".into(),
            "127.0.0.1".into(),
            "localhost".into(),
            "::1".into(),
            "nas.home.arpa".into(),
        ])
        .unwrap();
        assert_eq!(names, ["127.0.0.1", "::1", "localhost", "nas.home.arpa"]);
        for bad in ["", "a b", "-x.example", "x..y", "*.example", "x/y"] {
            assert!(canonical_names(&[bad.into()]).is_err(), "{bad:?}");
        }
        assert!(canonical_names(&[]).is_err());
    }

    #[test]
    fn fingerprints_are_colon_hex() {
        let text = fingerprint(&CertificateDer::from(vec![1u8, 2, 3]));
        assert_eq!(text.len(), 95);
        assert!(text.starts_with("03:90:58:C6"), "{text}");
    }
}
