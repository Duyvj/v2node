//! A small HTTP/1.1 client over rustls for the ACME CA and the DNS providers' APIs.
//!
//! Each request opens its own connection (`Connection: close`). Roots are the Mozilla set,
//! or, as lego reads them, the PEM files listed in `LEGO_CA_CERTIFICATES` (added to the
//! Mozilla set only when `LEGO_CA_SYSTEM_CERT_POOL` is true); `LEGO_CA_SERVER_NAME`
//! overrides the TLS server name.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};

/// Largest response body read (certificates, zone lists).
const MAX_BODY: usize = 8 * 1024 * 1024;

#[derive(Debug)]
pub struct Response {
    pub status: u16,
    pub headers: http::HeaderMap,
    pub body: Vec<u8>,
}

fn env(name: &str) -> String {
    super::acme_env::get(name).unwrap_or_default()
}

/// The root store, built as lego's `initCertPool` builds it.
pub fn tls_config() -> Result<Arc<rustls::ClientConfig>, String> {
    use rustls::pki_types::pem::PemObject;
    let custom = env("LEGO_CA_CERTIFICATES");
    if custom.is_empty() {
        return Ok(Arc::new(
            crate::rustls_config_util::create_dns_client_config(),
        ));
    }
    let system = matches!(
        env("LEGO_CA_SYSTEM_CERT_POOL")
            .to_ascii_lowercase()
            .as_str(),
        "1" | "t" | "true"
    );
    let mut roots = if system {
        (*crate::rustls_config_util::get_root_cert_store()).clone()
    } else {
        rustls::RootCertStore::empty()
    };
    for path in custom.split(':').filter(|p| !p.is_empty()) {
        let pem = std::fs::read(path).map_err(|e| format!("read {path}: {e}"))?;
        for cert in rustls::pki_types::CertificateDer::pem_slice_iter(&pem) {
            let cert = cert.map_err(|e| format!("{path}: {e}"))?;
            roots.add(cert).map_err(|e| format!("{path}: {e}"))?;
        }
    }
    Ok(Arc::new(
        rustls::ClientConfig::builder_with_details(
            Arc::new(rustls::crypto::aws_lc_rs::default_provider()),
            crate::clock::time_provider(),
        )
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth(),
    ))
}

async fn connect(host: &str, port: u16) -> Result<tokio::net::TcpStream, String> {
    let addresses = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| format!("dial tcp: lookup {host}: {e}"))?;
    let mut last = format!("dial tcp: lookup {host}: no such host");
    for address in addresses.take(8) {
        match tokio::time::timeout(
            Duration::from_secs(30),
            tokio::net::TcpStream::connect(address),
        )
        .await
        {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(e)) => last = format!("dial tcp {address}: {e}"),
            Err(_) => last = format!("dial tcp {address}: i/o timeout"),
        }
    }
    Err(last)
}

/// Sends one request and reads the whole response. `timeout` bounds everything.
pub async fn request(request: http::Request<Bytes>, timeout: Duration) -> Result<Response, String> {
    let url = request.uri().to_string();
    tokio::time::timeout(timeout, send(request))
        .await
        .unwrap_or_else(|_| Err(format!("{url}: timeout awaiting response")))
}

async fn send(request: http::Request<Bytes>) -> Result<Response, String> {
    let uri = request.uri().clone();
    let scheme = uri.scheme_str().unwrap_or("https").to_string();
    let host = uri
        .host()
        .ok_or_else(|| format!("{uri}: no host"))?
        .trim_matches(['[', ']'])
        .to_string();
    let port = uri
        .port_u16()
        .unwrap_or(if scheme == "http" { 80 } else { 443 });
    let tcp = connect(&host, port).await?;
    let stream: Box<dyn crate::async_stream::AsyncStream> = if scheme == "https" {
        let name = match env("LEGO_CA_SERVER_NAME") {
            n if n.is_empty() => host.clone(),
            n => n,
        };
        let name =
            rustls::pki_types::ServerName::try_from(name).map_err(|e| format!("{uri}: {e}"))?;
        let connection =
            rustls::ClientConnection::new(tls_config()?, name).map_err(|e| e.to_string())?;
        Box::new(
            crate::crypto::CryptoTlsStream::handshake(
                tcp,
                crate::crypto::TlsConnection::new(connection),
                crate::crypto::TlsReadMode::Stream,
                &[],
            )
            .await
            .map_err(|e| format!("{uri}: tls: {e}"))?,
        )
    } else {
        Box::new(tcp)
    };
    let (mut parts, body) = request.into_parts();
    let authority = uri
        .authority()
        .map(|a| a.as_str().to_string())
        .unwrap_or(host);
    parts.headers.insert(
        http::header::HOST,
        authority.parse().map_err(|_| format!("{uri}: bad host"))?,
    );
    parts.headers.insert(
        http::header::CONNECTION,
        http::HeaderValue::from_static("close"),
    );
    if !parts.headers.contains_key(http::header::USER_AGENT) {
        parts.headers.insert(
            http::header::USER_AGENT,
            http::HeaderValue::from_static("v2node-core-rs"),
        );
    }
    parts.uri = uri
        .path_and_query()
        .map_or("/", |p| p.as_str())
        .parse()
        .map_err(|_| format!("{uri}: bad path"))?;
    let request = http::Request::from_parts(parts, Full::new(body));
    let (mut sender, connection) = hyper::client::conn::http1::Builder::new()
        .handshake(hyper_util::rt::TokioIo::new(stream))
        .await
        .map_err(|e| format!("{uri}: {e}"))?;
    let driver = tokio::spawn(connection);
    let response = sender
        .send_request(request)
        .await
        .map_err(|e| format!("{uri}: {e}"));
    let result = match response {
        Ok(response) => {
            let (parts, body) = response.into_parts();
            let body = Limited::new(body, MAX_BODY)
                .collect()
                .await
                .map_err(|e| format!("{uri}: read body: {e}"))?
                .to_bytes()
                .to_vec();
            Ok(Response {
                status: parts.status.as_u16(),
                headers: parts.headers,
                body,
            })
        }
        Err(e) => Err(e),
    };
    driver.abort();
    result
}

/// The client instant-acme sends its requests with.
#[derive(Clone)]
pub struct AcmeHttp;

impl instant_acme::HttpClient for AcmeHttp {
    fn request(
        &self,
        request: http::Request<instant_acme::BodyWrapper<Bytes>>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<instant_acme::BytesResponse, instant_acme::Error>,
                > + Send,
        >,
    > {
        Box::pin(async move {
            let (parts, body) = request.into_parts();
            let body = match body.collect().await {
                Ok(body) => body.to_bytes(),
                Err(never) => match never {},
            };
            let response = self::request(
                http::Request::from_parts(parts, body),
                Duration::from_secs(120),
            )
            .await
            .map_err(|e| instant_acme::Error::Other(e.into()))?;
            let mut builder = http::Response::builder().status(response.status);
            for (name, value) in &response.headers {
                builder = builder.header(name, value);
            }
            let response = builder
                .body(Full::new(Bytes::from(response.body)))
                .map_err(|e| instant_acme::Error::Other(Box::new(e)))?;
            Ok(instant_acme::BytesResponse::from(response))
        })
    }
}
