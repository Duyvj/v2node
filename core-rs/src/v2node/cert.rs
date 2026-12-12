//! `Controller.requestCert` (`node/cert.go`) for the certificate modes that need no ACME.

use std::path::Path;

use super::panel::CertInfo;

fn exists(path: &str) -> bool {
    Path::new(path).exists()
}

#[cfg(unix)]
fn write_with_mode(path: &str, contents: &[u8], mode: u32) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(path)?;
    file.write_all(contents)
}

#[cfg(not(unix))]
fn write_with_mode(path: &str, contents: &[u8], _mode: u32) -> std::io::Result<()> {
    std::fs::write(path, contents)
}

/// The original issues a 30-year RSA-2048 certificate; this one is ECDSA P-256.
pub(crate) fn generate_self_signed(domain: &str) -> Result<(String, String), rcgen::Error> {
    use chrono::Datelike;
    let names = if domain.is_empty() {
        Vec::new()
    } else {
        vec![domain.to_string()]
    };
    let mut params = rcgen::CertificateParams::new(names)?;
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, domain);
    let today = chrono::Utc::now().date_naive();
    let (year, month, day) = (today.year(), today.month() as u8, today.day().min(28) as u8);
    params.not_before = rcgen::date_time_ymd(year, month, day);
    params.not_after = rcgen::date_time_ymd(year + 30, month, day);
    let key = rcgen::KeyPair::generate()?;
    let cert = params.self_signed(&key)?;
    Ok((cert.pem(), key.serialize_pem()))
}

/// Certificate modes a TLS node may use (`requestCert` fails for any other).
pub fn serves_mode(mode: &str) -> bool {
    matches!(
        mode,
        "none" | "" | "file" | "self" | "remote" | "dns" | "http"
    )
}

/// An existing certificate file pair is never replaced, as in the original: a `remote`
/// certificate that changes on the panel only takes effect once the files are removed.
pub fn request_cert(cert: &CertInfo) -> Result<(), String> {
    match cert.cert_mode.as_str() {
        "none" | "" => Ok(()),
        "file" | "dns" | "http" | "self" | "remote"
            if cert.cert_file.is_empty() || cert.key_file.is_empty() =>
        {
            Err("cert file path or key file path not exist".to_string())
        }
        "file" => Ok(()),
        "dns" | "http" => Err("ACME modes are requested with acme::request_cert".to_string()),
        "self" => {
            if exists(&cert.cert_file) && exists(&cert.key_file) {
                return Ok(());
            }
            let (cert_pem, key_pem) = generate_self_signed(&cert.cert_domain)
                .map_err(|e| format!("generate self cert error: {e}"))?;
            write_with_mode(&cert.cert_file, cert_pem.as_bytes(), 0o644)
                .and_then(|()| write_with_mode(&cert.key_file, key_pem.as_bytes(), 0o644))
                .map_err(|e| format!("generate self cert error: {e}"))
        }
        "remote" => {
            if exists(&cert.cert_file) && exists(&cert.key_file) {
                return Ok(());
            }
            if cert.tls_cert.is_empty() || cert.tls_key.is_empty() {
                return Err("tls cert or tls key not exist".to_string());
            }
            write_with_mode(&cert.cert_file, cert.tls_cert.as_bytes(), 0o644)
                .map_err(|e| format!("write remote cert error: {e}"))?;
            write_with_mode(&cert.key_file, cert.tls_key.as_bytes(), 0o600)
                .map_err(|e| format!("write remote key error: {e}"))
        }
        other => Err(format!("unsupported certmode: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cert(mode: &str, dir: &Path) -> CertInfo {
        CertInfo {
            cert_mode: mode.to_string(),
            cert_file: dir.join("node.cer").to_string_lossy().into_owned(),
            key_file: dir.join("node.key").to_string_lossy().into_owned(),
            cert_domain: "node.example".to_string(),
            ..CertInfo::default()
        }
    }

    #[test]
    fn remote_mode_writes_the_panel_pem_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut info = cert("remote", dir.path());
        assert_eq!(
            request_cert(&info).unwrap_err(),
            "tls cert or tls key not exist"
        );
        info.tls_cert = "CERT1".into();
        info.tls_key = "KEY1".into();
        request_cert(&info).unwrap();
        assert_eq!(std::fs::read(&info.cert_file).unwrap(), b"CERT1");
        assert_eq!(std::fs::read(&info.key_file).unwrap(), b"KEY1");
        // Existing files win over a changed panel certificate.
        info.tls_cert = "CERT2".into();
        request_cert(&info).unwrap();
        assert_eq!(std::fs::read(&info.cert_file).unwrap(), b"CERT1");
    }

    #[test]
    fn self_mode_generates_a_loadable_pair() {
        let dir = tempfile::tempdir().unwrap();
        let info = cert("self", dir.path());
        request_cert(&info).unwrap();
        crate::rustls_config_util::try_create_server_config(
            &std::fs::read(&info.cert_file).unwrap(),
            &std::fs::read(&info.key_file).unwrap(),
            Vec::new(),
            &[],
            &[],
            &Default::default(),
        )
        .unwrap();
    }

    #[test]
    fn other_modes() {
        let dir = tempfile::tempdir().unwrap();
        request_cert(&cert("none", dir.path())).unwrap();
        request_cert(&cert("file", dir.path())).unwrap();

        assert_eq!(
            request_cert(&cert("acme", dir.path())).unwrap_err(),
            "unsupported certmode: acme"
        );
        for mode in ["none", "", "file", "self", "remote", "dns", "http"] {
            assert!(serves_mode(mode), "{mode}");
        }
        for mode in ["acme", "DNS"] {
            assert!(!serves_mode(mode), "{mode}");
        }
    }
}
