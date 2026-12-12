//! ACME certificates (`cert_mode` http and dns): the original's `node/lego.go` with lego's
//! behaviour, in Rust (instant-acme for the protocol).
//!
//! - The account is lego's: `<dir of cert_file>/user/user-<email>.json` with lego's `User`
//!   JSON (Email, Registration{body,uri}, Key = SEC1 "EC PRIVATE KEY" PEM). A file written by
//!   the Go core is reused, and the Go core can read the files written here.
//! - Certificates: RSA-2048 key (PKCS#1 "RSA PRIVATE KEY" PEM, as lego writes it), the full
//!   chain the CA returns (lego `Bundle: true`), written after `checkPath`: the certificate
//!   0644, the private key 0600 (the original: 0644); the account file is 0600 as well.
//! - `{domain}` and `{email}` in `cert_file`/`key_file` are replaced once, when the node is
//!   read ([`CertInfo`]), and that path is used everywhere: the existence check, the account
//!   directory, writing, renewal, serving and reload. The original replaced them only when
//!   writing, so it ordered a new certificate on every start and its node never found the
//!   file; see `panel::acme_paths`.
//! - CA: Let's Encrypt production, as `lego.NewConfig`. `V2NODE_ACME_DIRECTORY` overrides
//!   it (an addition for tests; absent means unchanged behaviour). `LEGO_CA_CERTIFICATES`,
//!   `LEGO_CA_SYSTEM_CERT_POOL` and `LEGO_CA_SERVER_NAME` work as in lego.
//! - HTTP-01: one server on port 80 of every address per order, answering all of the
//!   order's challenges (lego's `http01.NewProviderServer("", "80")` answers, but lego
//!   listens once per authorization, one after the other). DNS-01: the providers in
//!   [`super::acme_dns`].
//! - Renewal (`renew_cert`): when the certificate expires in 30 days or less (whole days,
//!   truncated as Go's `int()` does), a new certificate with a new key replaces the files.
//!   Nodes serving the files take the new pair at once (see `node::reload_certificates`).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use instant_acme::{
    Account, AuthorizationStatus, ChallengeType, Identifier, NewAccount, NewOrder, OrderStatus,
    RetryPolicy,
};
use rustls::pki_types::PrivatePkcs8KeyDer;
use serde::{Deserialize, Serialize};

use super::acme_dns;
use super::panel::CertInfo;

/// lego's `LEDirectoryProduction`.
const LE_PRODUCTION: &str = "https://acme-v02.api.letsencrypt.org/directory";

fn directory_url() -> String {
    super::acme_env::non_empty("V2NODE_ACME_DIRECTORY").unwrap_or_else(|| LE_PRODUCTION.into())
}

fn acme_error(error: instant_acme::Error) -> String {
    match error {
        instant_acme::Error::Api(problem) => {
            let mut text = format!(
                "acme: error: {} :: {} :: {}",
                problem.status.unwrap_or_default(),
                problem.r#type.as_deref().unwrap_or_default(),
                problem.detail.as_deref().unwrap_or_default()
            );
            for sub in &problem.subproblems {
                text.push_str(&format!(
                    ", problem: {:?} :: {}",
                    sub.r#type,
                    sub.detail.as_deref().unwrap_or_default()
                ));
            }
            text
        }
        other => other.to_string(),
    }
}

// ---------------------------------------------------------------------------------------
// Account (lego `User`)
// ---------------------------------------------------------------------------------------

#[derive(Debug, Default, Serialize, Deserialize)]
struct Registration {
    #[serde(default)]
    body: serde_json::Value,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    uri: String,
}

/// lego's `User` as `json.NewEncoder(f).Encode(u)` writes it.
#[derive(Debug, Default, Serialize, Deserialize)]
struct UserFile {
    #[serde(rename = "Email", default)]
    email: String,
    #[serde(rename = "Registration", default)]
    registration: Option<Registration>,
    #[serde(rename = "Key", default)]
    key: String,
}

/// An ECDSA P-256 account key as PKCS#8 DER and as lego's SEC1 PEM.
struct AccountKey {
    pkcs8: Vec<u8>,
}

impl AccountKey {
    #[cfg(test)]
    fn generate() -> Result<Self, String> {
        let rng = aws_lc_rs::rand::SystemRandom::new();
        let pkcs8 = aws_lc_rs::signature::EcdsaKeyPair::generate_pkcs8(
            &aws_lc_rs::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
            &rng,
        )
        .map_err(|e| format!("generate key error: {e}"))?;
        Ok(Self {
            pkcs8: pkcs8.as_ref().to_vec(),
        })
    }

    /// `DecodePrivate`: an "EC PRIVATE KEY" (SEC1) PEM block.
    fn from_pem(pem: &str) -> Result<Self, String> {
        use rustls::pki_types::pem::PemObject;
        let der = rustls::pki_types::PrivateKeyDer::from_pem_slice(pem.as_bytes())
            .map_err(|e| format!("x509: failed to parse EC private key: {e}"))?;
        let pair = aws_lc_rs::signature::EcdsaKeyPair::from_private_key_der(
            &aws_lc_rs::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
            der.secret_der(),
        )
        .map_err(|e| format!("x509: failed to parse EC private key: {e}"))?;
        let pkcs8 = pair
            .to_pkcs8v1()
            .map_err(|e| format!("x509: failed to parse EC private key: {e}"))?;
        Ok(Self {
            pkcs8: pkcs8.as_ref().to_vec(),
        })
    }

    /// `EncodePrivate`.
    fn to_pem(&self) -> Result<String, String> {
        use aws_lc_rs::encoding::AsDer;
        let pair = aws_lc_rs::signature::EcdsaKeyPair::from_pkcs8(
            &aws_lc_rs::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
            &self.pkcs8,
        )
        .map_err(|e| e.to_string())?;
        let sec1 = pair.private_key().as_der().map_err(|e| e.to_string())?;
        Ok(pem_block("EC PRIVATE KEY", sec1.as_ref()))
    }
}

fn pem_block(label: &str, der: &[u8]) -> String {
    let body = base64::engine::general_purpose::STANDARD.encode(der);
    let mut out = format!("-----BEGIN {label}-----\n");
    for line in body.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(line).unwrap_or_default());
        out.push('\n');
    }
    out.push_str(&format!("-----END {label}-----\n"));
    out
}

/// `checkPath`: creates the parent directory (0755) when it does not exist.
fn check_path(path: &str) -> Result<(), String> {
    let Some(dir) = Path::new(path).parent() else {
        return Ok(());
    };
    if dir.as_os_str().is_empty() || dir.exists() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(dir)
            .map_err(|e| format!("create dir error: {e}"))
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(dir).map_err(|e| format!("create dir error: {e}"))
}

fn write_file(path: &str, contents: &[u8], mode: u32) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(mode)
            .open(path)
            .map_err(|e| format!("open {path}: {e}"))?;
        // `mode` applies to a file created here; an existing one gets it too.
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(mode))
            .map_err(|e| format!("chmod {path}: {e}"))?;
        file.write_all(contents)
            .map_err(|e| format!("write {path}: {e}"))
    }
    #[cfg(not(unix))]
    {
        let _ = mode;
        std::fs::write(path, contents).map_err(|e| format!("open {path}: {e}"))
    }
}

struct User {
    key: AccountKey,
    uri: String,
}

/// `NewLegoUser` + `registerUser`.
async fn lego_user(path: &str, email: &str, directory: &str) -> Result<User, String> {
    if Path::new(path).exists() {
        let data = std::fs::read(path).map_err(|e| format!("open file error: {e}"))?;
        let file: UserFile =
            serde_json::from_slice(&data).map_err(|e| format!("unmarshal json error: {e}"))?;
        let key = AccountKey::from_pem(&file.key)
            .map_err(|e| format!("decode private key error: {e}"))?;
        let uri = file
            .registration
            .as_ref()
            .map(|r| r.uri.clone())
            .unwrap_or_default();
        if file.email == email && !uri.is_empty() {
            return Ok(User { key, uri });
        }
        if file.email == email {
            // lego keeps a user without registration as it is; its client then fails with
            // "acme: cannot ... without a registration". Register it instead.
            let _ = key;
            return register(path, email, directory).await;
        }
        // A different email: lego registers again with a new key.
        return register(path, email, directory).await;
    }
    register(path, email, directory).await
}

async fn register(path: &str, email: &str, directory: &str) -> Result<User, String> {
    let contact = format!("mailto:{email}");
    let contacts = [contact.as_str()];
    let (account, credentials) = Account::builder_with_http(Box::new(super::https::AcmeHttp))
        .create(
            &NewAccount {
                contact: &contacts,
                terms_of_service_agreed: true,
                only_return_existing: false,
            },
            directory.to_string(),
            None,
        )
        .await
        .map_err(acme_error)?;
    let key = AccountKey {
        pkcs8: credentials.private_key().secret_pkcs8_der().to_vec(),
    };
    let uri = account.id().to_string();
    let file = UserFile {
        email: email.to_string(),
        registration: Some(Registration {
            body: serde_json::json!({
                "status": "valid",
                "contact": [contact],
            }),
            uri: uri.clone(),
        }),
        key: key.to_pem()?,
    };
    save_user(path, &file).map_err(|e| format!("save user error: {e}"))?;
    Ok(User { key, uri })
}

/// `User.Save`. The account's private key is in the file: 0600 (the original writes 0644).
fn save_user(path: &str, file: &UserFile) -> Result<(), String> {
    check_path(path).map_err(|e| format!("check path error: {e}"))?;
    let mut text = serde_json::to_string(file).map_err(|e| e.to_string())?;
    text.push('\n');
    write_file(path, text.as_bytes(), 0o600)
}

// ---------------------------------------------------------------------------------------
// Challenge solvers
// ---------------------------------------------------------------------------------------

enum Solver {
    Http,
    Dns(Box<dyn acme_dns::Provider>),
}

/// `SetProvider`.
fn solver(cert: &CertInfo) -> Result<Option<Solver>, String> {
    match cert.cert_mode.as_str() {
        "http" => Ok(Some(Solver::Http)),
        "dns" => {
            super::acme_env::set_all(&cert.dns_env);
            let provider = acme_dns::new_provider(&cert.provider)
                .map_err(|e| format!("create dns challenge provider error: {e}"))?;
            Ok(Some(Solver::Dns(provider)))
        }
        _ => Ok(None),
    }
}

/// lego `http01.ChallengePath`'s prefix.
const CHALLENGE_PATH_PREFIX: &str = "/.well-known/acme-challenge/";

/// The challenges one HTTP-01 responder answers: path -> (domain, key authorization).
type Challenges = std::collections::HashMap<String, (String, String)>;

/// The HTTP-01 responder of one order: one listener on port 80 for all of the order's
/// challenges, closed when dropped (after the order is ready or has failed).
///
/// lego presents and cleans up one challenge at a time (`ProviderServer.Present` listens,
/// `CleanUp` closes, the next authorization listens again). Here the order's challenges
/// share one listener, so they are validated together as the DNS-01 ones are; each answer
/// is lego's: `GET` of the challenge path with a Host that `matchDomain`es the
/// authorization's domain gets the key authorization as `text/plain`, any other request
/// of a challenge path gets lego's `TEST`, other paths get Go's 404.
struct HttpChallengeServer {
    challenges: Arc<std::sync::Mutex<Challenges>>,
    task: tokio::task::JoinHandle<()>,
    #[cfg(test)]
    port: u16,
}

impl Drop for HttpChallengeServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Go's `net.SplitHostPort`: the host of `host:port` or `[host]:port`.
fn split_host_port(address: &str) -> Option<&str> {
    if let Some(rest) = address.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        after.strip_prefix(':')?;
        return Some(host);
    }
    let (host, _) = address.rsplit_once(':')?;
    (!host.contains(':')).then_some(host)
}

/// lego `matchDomain`: does the Host value `src` name `domain` (with or without a port, a
/// trailing dot, in any case)?
fn match_domain(src: &str, domain: &str) -> bool {
    fn fqdn(name: &str) -> String {
        if name.ends_with('.') {
            name.to_string()
        } else {
            format!("{name}.")
        }
    }
    fn bracket(host: &str) -> String {
        match host.parse::<std::net::IpAddr>() {
            Ok(std::net::IpAddr::V6(_)) => format!("[{host}]"),
            _ => host.to_string(),
        }
    }
    let domain = bracket(domain);
    let Some(prefix) = src.as_bytes().get(..domain.len()) else {
        return false;
    };
    let prefix = String::from_utf8_lossy(prefix);
    if !fqdn(&prefix).eq_ignore_ascii_case(&fqdn(&domain)) {
        return false;
    }
    if fqdn(src).eq_ignore_ascii_case(&fqdn(&domain)) {
        return true;
    }
    let Some(host) = split_host_port(src) else {
        return false;
    };
    fqdn(&bracket(host)).eq_ignore_ascii_case(&fqdn(&domain))
}

type HttpBody = http_body_util::Full<bytes::Bytes>;

/// One request to the HTTP-01 responder.
fn answer_challenge(
    challenges: &std::sync::Mutex<Challenges>,
    method: &hyper::Method,
    path: &str,
    host: &str,
) -> hyper::Response<HttpBody> {
    let entry = challenges
        .lock()
        .ok()
        .and_then(|challenges| challenges.get(path).cloned());
    let response = match entry {
        Some((domain, key_auth)) => {
            if method == hyper::Method::GET && match_domain(host, &domain) {
                log::info!("[{domain}] Served key authentication");
                hyper::Response::builder()
                    .header("Content-Type", "text/plain")
                    .body(HttpBody::from(key_auth))
            } else {
                log::warn!(
                    "Received request for domain {host} with method {method} but the domain did not match any challenge. Please ensure you are passing the Host header properly."
                );
                hyper::Response::builder().body(HttpBody::from("TEST"))
            }
        }
        // Go's `http.NotFound`.
        None => hyper::Response::builder()
            .status(404)
            .header("Content-Type", "text/plain; charset=utf-8")
            .header("X-Content-Type-Options", "nosniff")
            .body(HttpBody::from("404 page not found\n")),
    };
    response.unwrap_or_default()
}

impl HttpChallengeServer {
    /// lego `NewProviderServer("", "80")`: listens on every address of `port`.
    fn bind(port: u16) -> Result<Self, String> {
        let address: std::net::SocketAddr = (std::net::Ipv6Addr::UNSPECIFIED, port).into();
        let listener = match crate::socket_util::new_tcp_listener(address, 128, None) {
            Ok(listener) => listener,
            Err(_) => crate::socket_util::new_tcp_listener(
                (std::net::Ipv4Addr::UNSPECIFIED, port).into(),
                128,
                None,
            )
            .map_err(|e| {
                format!("could not start HTTP server for challenge: listen tcp :{port}: {e}")
            })?,
        };
        #[cfg(test)]
        let port = listener.local_addr().map(|a| a.port()).unwrap_or(port);
        let challenges = Arc::new(std::sync::Mutex::new(Challenges::new()));
        let served = challenges.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                };
                let challenges = served.clone();
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(
                        move |request: hyper::Request<hyper::body::Incoming>| {
                            let challenges = challenges.clone();
                            async move {
                                // Go's `Request.Host`: the URL's host for an absolute
                                // request target, else the Host header.
                                let host = match request.uri().authority() {
                                    Some(authority) => authority.as_str().to_string(),
                                    None => request
                                        .headers()
                                        .get(hyper::header::HOST)
                                        .and_then(|h| h.to_str().ok())
                                        .unwrap_or_default()
                                        .to_string(),
                                };
                                Ok::<_, std::convert::Infallible>(answer_challenge(
                                    &challenges,
                                    request.method(),
                                    request.uri().path(),
                                    &host,
                                ))
                            }
                        },
                    );
                    // lego's server disables keep-alives.
                    let _ = hyper::server::conn::http1::Builder::new()
                        .keep_alive(false)
                        .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        Ok(Self {
            challenges,
            task,
            #[cfg(test)]
            port,
        })
    }

    /// `Present`: answer `token` for `domain` until the server is dropped.
    fn present(&self, domain: &str, token: &str, key_auth: &str) {
        if let Ok(mut challenges) = self.challenges.lock() {
            challenges.insert(
                format!("{CHALLENGE_PATH_PREFIX}{token}"),
                (domain.to_string(), key_auth.to_string()),
            );
        }
    }
}

// ---------------------------------------------------------------------------------------
// Certificates
// ---------------------------------------------------------------------------------------

/// An RSA-2048 key (lego `certcrypto.RSA2048`) and a CSR for `domains`.
fn csr(domains: &[String]) -> Result<(Vec<u8>, String), String> {
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_RSA_SHA256)
        .map_err(|e| format!("generate rsa key: {e}"))?;
    let mut params =
        rcgen::CertificateParams::new(domains.to_vec()).map_err(|e| format!("create csr: {e}"))?;
    params.distinguished_name = rcgen::DistinguishedName::new();
    if let Some(first) = domains.first() {
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, first.clone());
    }
    let request = params
        .serialize_request(&key)
        .map_err(|e| format!("create csr: {e}"))?;
    let pkcs1 = pkcs8_to_pkcs1(&key.serialize_der())
        .ok_or_else(|| "encode rsa key: unexpected PKCS#8 layout".to_string())?;
    Ok((request.der().to_vec(), pem_block("RSA PRIVATE KEY", &pkcs1)))
}

/// Reads one DER TLV at `data`: (tag, value, rest).
fn der_tlv(data: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let tag = *data.first()?;
    let first = *data.get(1)? as usize;
    let (len, header) = if first < 0x80 {
        (first, 2)
    } else {
        let count = first & 0x7f;
        if count == 0 || count > 4 {
            return None;
        }
        let mut len = 0usize;
        for i in 0..count {
            len = (len << 8) | *data.get(2 + i)? as usize;
        }
        (len, 2 + count)
    };
    let value = data.get(header..header + len)?;
    Some((tag, value, &data[header + len..]))
}

/// PKCS#8 `PrivateKeyInfo` -> the PKCS#1 `RSAPrivateKey` inside it.
fn pkcs8_to_pkcs1(pkcs8: &[u8]) -> Option<Vec<u8>> {
    let (0x30, info, _) = der_tlv(pkcs8)? else {
        return None;
    };
    let (0x02, _, rest) = der_tlv(info)? else {
        return None;
    };
    let (0x30, _, rest) = der_tlv(rest)? else {
        return None;
    };
    let (0x04, key, _) = der_tlv(rest)? else {
        return None;
    };
    Some(key.to_vec())
}

struct Lego {
    solve_until: tokio::time::Instant,
    account: Account,
    solver: Solver,
    cert: CertInfo,
}

/// `NewLego`.
async fn new_lego(cert: &CertInfo) -> Result<Lego, String> {
    // Diagnose the panel setting even if the CA is unreachable or the local
    // account cannot be read. Keep the existing-certificate fast path above this.
    if cert.cert_mode == "dns" && !acme_dns::SUPPORTED.contains(&cert.provider.as_str()) {
        return Err("DNS provider is not supported by v2node-core-rs".into());
    }
    // Reserve twenty seconds for cleanup if a challenge stalls.
    let solve_until = tokio::time::Instant::now() + Duration::from_secs(270);
    let directory = directory_url();
    let dir = Path::new(&cert.cert_file)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let user_path = Path::new(&dir)
        .join("user")
        .join(format!("user-{}.json", cert.email))
        .to_string_lossy()
        .into_owned();
    let user = lego_user(&user_path, &cert.email, &directory)
        .await
        .map_err(|e| format!("create user error: {e}"))?;
    let account = Account::builder_with_http(Box::new(super::https::AcmeHttp))
        .from_parts(
            user.uri.clone(),
            PrivatePkcs8KeyDer::from(user.key.pkcs8.clone()),
            directory.clone(),
        )
        .await
        .map_err(|e| format!("get directory at '{directory}': {}", acme_error(e)))?;
    let solver = solver(cert)
        .map_err(|e| format!("set provider error: {e}"))?
        .ok_or_else(|| "set provider error: no challenge solver".to_string())?;
    Ok(Lego {
        solve_until,
        account,
        solver,
        cert: cert.clone(),
    })
}

impl Lego {
    /// lego `Certificate.Obtain` for `domains`: one order, every authorization solved with
    /// the configured challenge, then a new RSA-2048 key and its certificate chain.
    async fn obtain(&self, domains: &[String]) -> Result<(String, String), String> {
        let identifiers: Vec<Identifier> = domains.iter().cloned().map(Identifier::Dns).collect();
        let mut order = self
            .account
            .new_order(&NewOrder::new(&identifiers))
            .await
            .map_err(acme_error)?;
        // One HTTP-01 listener for the whole order (port 80 can be bound only once).
        let mut http_server: Option<HttpChallengeServer> = None;
        let mut dns_records: Vec<(String, acme_dns::ChallengeInfo)> = Vec::new();
        let solved = tokio::time::timeout_at(self.solve_until, async {
            let mut authorizations = order.authorizations();
            while let Some(authorization) = authorizations.next().await {
                let mut authorization = authorization.map_err(acme_error)?;
                match authorization.status {
                    AuthorizationStatus::Valid => continue,
                    AuthorizationStatus::Pending => {}
                    other => return Err(format!("acme: authorization is {other:?}")),
                }
                let domain = match authorization.identifier().identifier {
                    Identifier::Dns(name) => name.clone(),
                    other => format!("{other:?}"),
                };
                let kind = match self.solver {
                    Solver::Http => ChallengeType::Http01,
                    Solver::Dns(_) => ChallengeType::Dns01,
                };
                let mut challenge = authorization
                    .challenge(kind.clone())
                    .ok_or_else(|| format!("[{domain}] acme: could not determine solvers"))?;
                let key_auth = challenge.key_authorization().as_str().to_string();
                match &self.solver {
                    Solver::Http => {
                        if http_server.is_none() {
                            http_server = Some(HttpChallengeServer::bind(80).map_err(|e| {
                                format!("[{domain}] acme: error presenting token: {e}")
                            })?);
                        }
                        if let Some(server) = &http_server {
                            server.present(&domain, &challenge.token, &key_auth);
                        }
                    }
                    Solver::Dns(provider) => {
                        // lego solves the challenges of a sequential provider one by one,
                        // waiting its interval between them.
                        if let Some(interval) = provider.sequential()
                            && !dns_records.is_empty()
                        {
                            tokio::time::sleep(interval).await;
                        }
                        let info = acme_dns::challenge_info(&domain, &key_auth).await;
                        provider
                            .present(&domain, &info)
                            .await
                            .map_err(|e| format!("[{domain}] acme: error presenting token: {e}"))?;
                        dns_records.push((domain.clone(), info.clone()));
                        acme_dns::wait_for_propagation(&info, &provider.timing())
                            .await
                            .map_err(|e| format!("[{domain}] acme: {e}"))?;
                    }
                }
                challenge.set_ready().await.map_err(acme_error)?;
            }
            let status = order
                .poll_ready(
                    &RetryPolicy::new()
                        .initial_delay(Duration::from_secs(1))
                        .backoff(1.5)
                        .timeout(Duration::from_secs(180)),
                )
                .await
                .map_err(acme_error)?;
            if status != OrderStatus::Ready {
                let mut detail = String::new();
                let mut authorizations = order.authorizations();
                while let Some(Ok(authorization)) = authorizations.next().await {
                    for challenge in &authorization.challenges {
                        if let Some(error) = &challenge.error {
                            detail = acme_error(instant_acme::Error::Api(error.clone()));
                        }
                    }
                }
                return Err(format!("acme: order is {status:?}: {detail}"));
            }
            Ok(())
        })
        .await
        .unwrap_or_else(|_| Err("ACME challenge timed out".into()));
        drop(http_server);
        if let Solver::Dns(provider) = &self.solver {
            for (domain, info) in &dns_records {
                if let Err(e) = provider.cleanup(domain, info).await {
                    log::warn!("[{domain}] acme: cleaning up failed: {e}");
                }
            }
        }
        solved?;
        let (csr, key_pem) = csr(domains)?;
        order.finalize_csr(&csr).await.map_err(acme_error)?;
        let chain = order
            .poll_certificate(
                &RetryPolicy::new()
                    .initial_delay(Duration::from_secs(1))
                    .timeout(Duration::from_secs(120)),
            )
            .await
            .map_err(acme_error)?;
        Ok((chain, key_pem))
    }
}

/// `writeCert`. `cert_file` and `key_file` already have `{domain}`/`{email}` replaced
/// ([`CertInfo`] is built so); the certificate is written 0644, the private key 0600 (the
/// original's `writeCert` writes it 0644), also over an existing file.
fn write_cert(cert: &CertInfo, chain: &str, key: &str) -> Result<(), String> {
    check_path(&cert.cert_file).map_err(|e| format!("check path error: {e}"))?;
    write_file(&cert.cert_file, chain.as_bytes(), 0o644)?;
    check_path(&cert.key_file).map_err(|e| format!("check path error: {e}"))?;
    write_file(&cert.key_file, key.as_bytes(), 0o600)?;
    super::node::reload_certificates(&cert.cert_file, &cert.key_file);
    Ok(())
}

fn exists(path: &str) -> bool {
    Path::new(path).exists()
}

/// `requestCert` for `dns` and `http`.
pub async fn request_cert(cert: &CertInfo) -> Result<(), String> {
    within_cert_budget(issue_if_missing(cert))
        .await
        .map_err(|e| diagnostic(cert, e))
}

async fn within_cert_budget(
    attempt: impl Future<Output = Result<(), String>>,
) -> Result<(), String> {
    // Leave time for an ordinary error reply before the five-minute RPC deadline.
    tokio::time::timeout(Duration::from_secs(290), attempt)
        .await
        .unwrap_or_else(|_| Err("ACME certificate attempt timed out".into()))
}

// The control plane logs request errors, while the core logs renewals itself.
fn diagnostic(cert: &CertInfo, error: String) -> String {
    if cert.cert_mode == "dns" {
        format!(
            "{error} (DNS provider {:?}, supported: {})",
            cert.provider,
            acme_dns::SUPPORTED.join(", ")
        )
    } else {
        error
    }
}

async fn issue_if_missing(cert: &CertInfo) -> Result<(), String> {
    if cert.cert_file.is_empty() || cert.key_file.is_empty() {
        return Err("cert file path or key file path not exist".to_string());
    }
    if exists(&cert.cert_file) && exists(&cert.key_file) {
        return Ok(());
    }
    let lego = new_lego(cert)
        .await
        .map_err(|e| format!("create lego object error: {e}"))?;
    let (chain, key) = lego
        .obtain(std::slice::from_ref(&cert.cert_domain))
        .await
        .map_err(|e| format!("create lego cert error: obtain certificate error: {e}"))?;
    write_cert(cert, &chain, &key)
        .map_err(|e| format!("create lego cert error: write certificate error: {e}"))
}

/// Whole days until `not_after`, truncated toward zero (`int(hours / 24.0)`).
fn days_left(not_after: i64, now: i64) -> i64 {
    let hours = (not_after - now) as f64 / 3600.0;
    (hours / 24.0) as i64
}

/// The certificate's domains as lego's `Renew` takes them: the subject CN first, then the
/// other DNS names.
fn certificate_domains(pem: &[u8]) -> Result<(i64, Vec<String>), String> {
    use rustls::pki_types::pem::PemObject;
    let der = rustls::pki_types::CertificateDer::from_pem_slice(pem)
        .map_err(|e| format!("unable to parse PEM certificate: {e}"))?;
    let (_, cert) = x509_parser::parse_x509_certificate(der.as_ref())
        .map_err(|e| format!("unable to parse certificate: {e}"))?;
    let mut domains = Vec::new();
    for name in cert.subject().iter_common_name() {
        if let Ok(name) = name.as_str() {
            domains.push(name.to_string());
        }
    }
    if let Ok(Some(san)) = cert.subject_alternative_name() {
        for name in &san.value.general_names {
            if let x509_parser::extensions::GeneralName::DNSName(name) = name
                && !domains.iter().any(|d| d == name)
            {
                domains.push(name.to_string());
            }
        }
    }
    Ok((cert.validity().not_after.timestamp(), domains))
}

impl Lego {
    /// `RenewCert`.
    async fn renew(&self) -> Result<(), String> {
        let file = std::fs::read(&self.cert.cert_file)
            .map_err(|e| format!("read cert file error: {e}"))?;
        // `CheckCert`: a certificate that cannot be parsed reports "no renewal" (with an
        // error that RenewCert never reaches, as it checks the bool first).
        let Ok((not_after, mut domains)) = certificate_domains(&file) else {
            return Ok(());
        };
        if days_left(not_after, chrono::Utc::now().timestamp()) > 30 {
            return Ok(());
        }
        if domains.is_empty() {
            domains.push(self.cert.cert_domain.clone());
        }
        let (chain, key) = self.obtain(&domains).await?;
        write_cert(&self.cert, &chain, &key).map_err(|e| format!("write certificate error: {e}"))
    }
}

/// `renewCertTask`: errors are visible at error level and never fail the task.
pub async fn renew_cert(cert: &CertInfo, tag: &str) {
    let result = within_cert_budget(async {
        let lego = new_lego(cert)
            .await
            .map_err(|e| format!("new lego error: {e}"))?;
        lego.renew()
            .await
            .map_err(|e| format!("renew cert error: {e}"))
    })
    .await;
    if let Err(e) = result {
        log::error!("{} tag={tag}", diagnostic(cert, e));
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_slow_ca_fails_the_node_before_the_control_channel_deadline() {
        let attempt = within_cert_budget(std::future::pending());
        let outcome = tokio::time::timeout(Duration::from_secs(300), attempt).await;
        assert!(outcome.unwrap().unwrap_err().contains("timed out"));
    }

    #[test]
    fn days_left_truncates_like_go() {
        let now = 1_000_000_000;
        assert_eq!(days_left(now + 30 * 86400 + 3600, now), 30);
        assert_eq!(days_left(now + 31 * 86400 - 1, now), 30);
        assert_eq!(days_left(now + 31 * 86400, now), 31);
        assert_eq!(days_left(now - 3600, now), 0);
    }

    #[test]
    fn account_key_round_trips_through_lego_pem() {
        let key = AccountKey::generate().unwrap();
        let pem = key.to_pem().unwrap();
        assert!(pem.starts_with("-----BEGIN EC PRIVATE KEY-----\n"));
        let back = AccountKey::from_pem(&pem).unwrap();
        assert_eq!(back.to_pem().unwrap(), pem);
    }

    #[test]
    fn rsa_key_is_pkcs1_and_matches_the_csr() {
        let (csr_der, key_pem) = csr(&["a.example".to_string()]).unwrap();
        assert!(key_pem.starts_with("-----BEGIN RSA PRIVATE KEY-----\n"));
        assert!(!csr_der.is_empty());
        use rustls::pki_types::pem::PemObject;
        let key = rustls::pki_types::PrivateKeyDer::from_pem_slice(key_pem.as_bytes()).unwrap();
        assert!(matches!(key, rustls::pki_types::PrivateKeyDer::Pkcs1(_)));
        assert!(
            aws_lc_rs::rsa::KeyPair::from_der(key.secret_der()).is_ok(),
            "PKCS#1 key loads"
        );
    }

    #[test]
    fn lego_user_file_is_read() {
        // As lego's json.Encoder writes it.
        let key = AccountKey::generate().unwrap();
        let text = format!(
            "{{\"Email\":\"node\x40v2board.com\",\"Registration\":{{\"body\":{{\"status\":\"valid\"}},\"uri\":\"https://ca/acct/1\"}},\"Key\":{}}}\n",
            serde_json::to_string(&key.to_pem().unwrap()).unwrap()
        );
        let file: UserFile = serde_json::from_str(&text).unwrap();
        assert_eq!(file.email, "node\x40v2board.com");
        assert_eq!(file.registration.unwrap().uri, "https://ca/acct/1");
        AccountKey::from_pem(&file.key).unwrap();
    }

    async fn http_get(port: u16, path: &str, host: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        stream
            .write_all(format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        response
    }

    /// v1.2.1 fix: every HTTP-01 challenge of an order is answered by one listener. At
    /// 44df994 each authorization bound port 80 again, so a two-name order failed with
    /// EADDRINUSE on the second name.
    #[tokio::test]
    async fn one_http01_listener_answers_every_challenge_of_the_order() {
        let server = HttpChallengeServer::bind(0).unwrap();
        server.present("a.example", "tokA", "tokA.keyauth");
        server.present("b.example", "tokB", "tokB.keyauth");
        let port = server.port;

        let a = http_get(port, "/.well-known/acme-challenge/tokA", "a.example").await;
        assert!(a.starts_with("HTTP/1.1 200 OK\r\n"), "{a}");
        assert!(a.contains("content-type: text/plain\r\n"), "{a}");
        assert!(a.ends_with("\r\n\r\ntokA.keyauth"), "{a}");
        let b = http_get(port, "/.well-known/acme-challenge/tokB", "B.example.:80").await;
        assert!(b.ends_with("\r\n\r\ntokB.keyauth"), "{b}");

        // The wrong host for the token: lego's "TEST"; an unknown path: Go's 404.
        let wrong = http_get(port, "/.well-known/acme-challenge/tokA", "b.example").await;
        assert!(wrong.starts_with("HTTP/1.1 200 OK\r\n") && wrong.ends_with("TEST"));
        let rebind = http_get(port, "/.well-known/acme-challenge/tokA", "a.example.evil").await;
        assert!(rebind.ends_with("TEST"), "{rebind}");
        let missing = http_get(port, "/.well-known/acme-challenge/other", "a.example").await;
        assert!(missing.starts_with("HTTP/1.1 404 Not Found\r\n"));
        assert!(missing.ends_with("404 page not found\n"));

        drop(server);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_err(),
            "the listener closes with the order"
        );
    }

    /// lego's `Test_hostMatcher_matches` cases.
    #[test]
    fn host_matching_is_legos() {
        let cases = [
            ("example.com", "example.com", true),
            ("Example.com", "exAmple.com", true),
            ("example.com", "foo.example.com", false),
            ("example.com", "example.com.", true),
            ("example.com", "example.com.:8080", true),
            ("example.com", "example.com:8080", true),
            ("example.com", "example.com.foo", false),
            ("127.0.0.1", "127.0.0.1", true),
            ("127.0.0.1", "127.0.0.1:8080", true),
            ("2001:db8::1", "[2001:db8::1]", true),
            ("2001:db8::1", "[2001:db8::1]:8080", true),
            ("[2001:db8::1]", "[2001:db8::1]", true),
            ("example.com", "", false),
        ];
        for (domain, host, expected) in cases {
            assert_eq!(match_domain(host, domain), expected, "{domain} {host}");
        }
    }

    fn node_cert(dir: &Path, mode: &str) -> CertInfo {
        let body = format!(
            r#"{{"protocol":"trojan","server_port":443,"tls":1,"tls_settings":{{
            "server_name":"a.example","cert_mode":"{mode}",
            "cert_file":"{0}/{{domain}}.cer","key_file":"{0}/{{domain}}.key"}}}}"#,
            dir.display()
        );
        let raw = super::super::panel::NodeRaw {
            body: base64::engine::general_purpose::STANDARD.encode(body),
            api_host: "http://panel".into(),
            node_id: 1,
            disable_sniffing: false,
        };
        super::super::panel::NodeInfo::build(&raw).unwrap().cert
    }

    #[tokio::test]
    async fn dns_provider_errors_precede_account_access_and_list_alternatives() {
        let dir = tempfile::tempdir().unwrap();
        let mut cert = node_cert(dir.path(), "dns");
        // A corrupt local account guarantees that no CA is contacted, even before the fix.
        let user = dir.path().join("user");
        std::fs::create_dir(&user).unwrap();
        std::fs::write(user.join(format!("user-{}.json", cert.email)), "{").unwrap();
        for provider in ["missing-dns", "cloudflare"] {
            cert.provider = provider.into();
            let err = request_cert(&cert).await.unwrap_err();
            assert!(err.contains(provider), "{err}");
            assert!(err.contains(&acme_dns::SUPPORTED.join(", ")), "{err}");
            if provider == "missing-dns" {
                assert!(err.contains("not supported"), "{err}");
                assert!(!err.contains("user error"), "{err}");
            } else {
                assert!(err.contains("user error"), "{err}");
            }
        }
    }

    /// v1.2.1 fix: with `{domain}` in the paths, a certificate already written is found
    /// (no new order at every start). At 44df994 the check looked for the literal
    /// `{domain}.cer` and ordered again (here: an error, as no CA is reachable).
    #[tokio::test]
    async fn an_existing_certificate_at_the_substituted_path_is_kept() {
        // Should the check miss, the order goes to a closed port, never to a real CA.
        super::super::acme_env::set_all(&std::collections::HashMap::from([(
            "V2NODE_ACME_DIRECTORY".to_string(),
            "https://127.0.0.1:9/directory".to_string(),
        )]));
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.example.cer"), "CERT").unwrap();
        std::fs::write(dir.path().join("a.example.key"), "KEY").unwrap();
        for mode in ["http", "dns"] {
            let cert = node_cert(dir.path(), mode);
            let result = tokio::time::timeout(Duration::from_secs(10), request_cert(&cert)).await;
            assert_eq!(result, Ok(Ok(())), "{mode}");
        }
        assert_eq!(
            std::fs::read(dir.path().join("a.example.cer")).unwrap(),
            b"CERT"
        );
    }

    /// v1.2.1 fix: the certificate goes to the substituted path (which renewal reads and the
    /// node serves), its key and the account file are 0600, also over existing 0644 files.
    #[cfg(unix)]
    #[test]
    fn written_files_have_private_key_modes() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let dir = tempfile::tempdir().unwrap();
        let cert = node_cert(dir.path(), "http");
        let cert_path = dir.path().join("a.example.cer");
        let key_path = dir.path().join("a.example.key");
        assert_eq!(Path::new(&cert.cert_file), cert_path);

        write_cert(&cert, "CHAIN", "KEY").unwrap();
        assert_eq!((mode(&cert_path), mode(&key_path)), (0o644, 0o600));
        assert_eq!(std::fs::read(&key_path).unwrap(), b"KEY");
        // A key file an older version left 0644 is tightened on the next write.
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_cert(&cert, "CHAIN2", "KEY2").unwrap();
        assert_eq!(mode(&key_path), 0o600);
        assert_eq!(std::fs::read(&cert_path).unwrap(), b"CHAIN2");

        let user = dir.path().join("user").join("user-node\x40v2board.com.json");
        let file = UserFile {
            email: "node\x40v2board.com".into(),
            registration: None,
            key: AccountKey::generate().unwrap().to_pem().unwrap(),
        };
        save_user(user.to_str().unwrap(), &file).unwrap();
        assert_eq!(mode(&user), 0o600);
    }

    #[test]
    fn certificate_domains_cn_first() {
        let (cert, _) = crate::v2node::cert::generate_self_signed("a.example").unwrap();
        let (_, domains) = certificate_domains(cert.as_bytes()).unwrap();
        assert_eq!(domains, ["a.example"]);
    }
}
