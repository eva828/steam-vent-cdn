use std::collections::HashSet;
use std::future::ready;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::{Bytes, BytesMut};
use futures::{SinkExt, StreamExt, TryStreamExt};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, KeyLogFile, RootCertStore};
use steam_vent::NetworkError;
use steam_vent::ServerList;
use steam_vent::auth::{FileGuardDataStore, UserProvidedAuthConfirmationHandler};
use steam_vent::connection::{Connection, UnAuthenticatedConnection};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use crate::config::{Credentials, ProxyAuth, ProxyConfig, ProxyScheme};
use crate::error::{ProxyError, SteamSessionError};

const CANDIDATE_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_CONNECT_RESPONSE: usize = 8 * 1024;
const CM_WEBSOCKET_PORT: u16 = 443;
const PROXY_ENV_VARS: [&str; 4] = ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"];

/// Pick the proxy to connect through: an explicit configuration wins over the environment.
///
/// A configured proxy that cannot be parsed is an error; it never falls back to a direct connection.
pub(crate) fn resolve(
    explicit: Option<&ProxyConfig>,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Option<ProxyConfig>, ProxyError> {
    if let Some(proxy) = explicit {
        return Ok(Some(proxy.clone()));
    }

    for name in PROXY_ENV_VARS {
        let Some(value) = lookup(name) else { continue };
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        tracing::debug!("using proxy configured by {name}");
        return ProxyConfig::parse(value).map(Some);
    }

    Ok(None)
}

/// Establish a CM connection through `proxy` and start a session with `credentials`.
pub(crate) async fn establish(
    server_list: &ServerList,
    proxy: &ProxyConfig,
    credentials: &Credentials,
) -> Result<Connection, SteamSessionError> {
    tracing::info!("Connecting to Steam via proxy {}", proxy);

    let (endpoints, mut failures) = candidates(server_list)?;
    tracing::debug!("trying {} CM candidate(s) via proxy", endpoints.len());

    let mut established = None;
    for endpoint in endpoints {
        tracing::debug!("connecting to CM {}", endpoint);
        match tokio::time::timeout(CANDIDATE_TIMEOUT, connect_candidate(proxy, &endpoint)).await {
            Ok(Ok(connection)) => {
                established = Some((endpoint, connection));
                break;
            }
            Ok(Err(error)) => {
                if matches!(error, CandidateError::ProxyAuthRequired) {
                    return Err(SteamSessionError::Proxy(
                        ProxyError::AuthenticationRequired(proxy.to_string()),
                    ));
                }
                tracing::debug!("CM {} failed at {}: {}", endpoint, error.stage(), error);
                failures.push(CandidateFailure::new(&endpoint, &error));
            }
            Err(_) => {
                tracing::debug!("CM {} timed out after {:?}", endpoint, CANDIDATE_TIMEOUT);
                failures.push(CandidateFailure {
                    endpoint: endpoint.to_string(),
                    stage: "timeout",
                    message: format!("no response within {CANDIDATE_TIMEOUT:?}"),
                });
            }
        }
    }

    let Some((endpoint, unauthenticated)) = established else {
        let details = failures
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ");
        return Err(SteamSessionError::Proxy(ProxyError::AllCandidatesFailed {
            proxy: proxy.to_string(),
            details,
        }));
    };

    let connection = match credentials {
        Credentials::Anonymous => {
            tracing::info!("Connecting anonymously to Steam");
            unauthenticated.anonymous().await.map_err(|e| {
                SteamSessionError::SessionInit(format!(
                    "anonymous session via proxy through {endpoint}: {e}"
                ))
            })?
        }
        Credentials::UserPass { username, password } => {
            tracing::info!("Logging in as {}", username);
            let auth_handler =
                UserProvidedAuthConfirmationHandler::new(tokio::io::stdin(), tokio::io::stdout());
            let guard_store = FileGuardDataStore::user_cache();

            unauthenticated
                .login(username, password, guard_store, auth_handler)
                .await
                .map_err(|e| {
                    SteamSessionError::LoginFailed(format!(
                        "login via proxy through {endpoint}: {e}"
                    ))
                })?
        }
    };

    tracing::info!("CM websocket established via proxy through {}", endpoint);
    Ok(connection)
}

/// Collect the CM websocket candidates worth trying through the proxy.
///
/// Entries are deduplicated in their shuffled order and limited to port 443: proxies in the wild
/// reject other ports, so trying them only wastes the per-candidate timeout.
fn candidates(
    server_list: &ServerList,
) -> Result<(Vec<WsEndpoint>, Vec<CandidateFailure>), ProxyError> {
    let entries = server_list.ws_servers();
    let total = entries.len();
    let mut endpoints = Vec::new();
    let mut failures = Vec::new();
    let mut seen = HashSet::new();

    for entry in entries {
        let endpoint = match WsEndpoint::parse(&entry) {
            Ok(endpoint) => endpoint,
            Err(message) => {
                failures.push(CandidateFailure {
                    endpoint: entry,
                    stage: "endpoint",
                    message,
                });
                continue;
            }
        };
        if endpoint.port != CM_WEBSOCKET_PORT {
            failures.push(CandidateFailure {
                endpoint: endpoint.to_string(),
                stage: "candidate",
                message: format!("skipped: only port {CM_WEBSOCKET_PORT} is reachable via proxy"),
            });
            continue;
        }
        if seen.insert(endpoint.clone()) {
            endpoints.push(endpoint);
        }
    }

    if endpoints.is_empty() {
        return Err(ProxyError::NoEligibleCandidates { total });
    }
    Ok((endpoints, failures))
}

async fn connect_candidate(
    proxy: &ProxyConfig,
    endpoint: &WsEndpoint,
) -> Result<UnAuthenticatedConnection, CandidateError> {
    let tcp = TcpStream::connect((proxy.host(), proxy.port()))
        .await
        .map_err(CandidateError::ProxyTcp)?;

    match proxy.scheme() {
        ProxyScheme::Http => establish_over_stream(tcp, proxy, endpoint).await,
        ProxyScheme::Https => {
            let stream = tls_connect(proxy.host(), tcp)
                .await
                .map_err(CandidateError::ProxyTls)?;
            establish_over_stream(stream, proxy, endpoint).await
        }
    }
}

/// Turn an established proxy stream into a CM connection.
///
/// For an `https` proxy `stream` is already the outer TLS session, so the CONNECT request (and the
/// `Proxy-Authorization` header) can only ever leave encrypted.
async fn establish_over_stream<S>(
    stream: S,
    proxy: &ProxyConfig,
    endpoint: &WsEndpoint,
) -> Result<UnAuthenticatedConnection, CandidateError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let tunnel = proxy_connect(stream, endpoint, proxy.auth()).await?;
    let stream = tls_connect(endpoint.host.as_str(), tunnel)
        .await
        .map_err(CandidateError::CmTls)?;

    let url = format!("wss://{endpoint}/cmsocket/");
    let (websocket, _response) = tokio_tungstenite::client_async_with_config(url, stream, None)
        .await
        .map_err(CandidateError::WebSocket)?;

    let (write, read) = websocket.split();
    let sender = write.with(|msg: BytesMut| ready(Ok(WsMessage::binary(msg))));
    let receiver = read
        .map_err(NetworkError::from)
        .map_ok(WsMessage::into_data)
        .map_ok(Bytes::from)
        .map_ok(BytesMut::from);

    UnAuthenticatedConnection::from_sender_receiver(sender, receiver)
        .await
        .map_err(CandidateError::Hello)
}

async fn proxy_connect<S>(
    mut stream: S,
    endpoint: &WsEndpoint,
    auth: Option<&ProxyAuth>,
) -> Result<S, CandidateError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (request, redacted) = connect_request(endpoint, auth);
    tracing::debug!("sending {redacted}");

    stream
        .write_all(&request)
        .await
        .map_err(CandidateError::ConnectIo)?;
    stream.flush().await.map_err(CandidateError::ConnectIo)?;

    match read_connect_response(&mut stream).await? {
        ConnectResponse::Established => Ok(stream),
        ConnectResponse::AuthenticationRequired => Err(CandidateError::ProxyAuthRequired),
        ConnectResponse::Rejected(status) => Err(CandidateError::ConnectStatus { status }),
    }
}

fn connect_request(endpoint: &WsEndpoint, auth: Option<&ProxyAuth>) -> (Vec<u8>, String) {
    let target = endpoint.to_string();
    let mut request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
    if let Some(auth) = auth {
        let credentials = BASE64.encode(auth.credentials());
        request.push_str(&format!("Proxy-Authorization: Basic {credentials}\r\n"));
    }
    request.push_str("\r\n");

    let redacted = match auth {
        Some(_) => format!("CONNECT {target} HTTP/1.1 (with proxy authorization)"),
        None => format!("CONNECT {target} HTTP/1.1"),
    };
    (request.into_bytes(), redacted)
}

/// Read the CONNECT response one byte at a time: buffering would swallow the first TLS bytes of
/// the tunneled session.
async fn read_connect_response<S>(stream: &mut S) -> Result<ConnectResponse, CandidateError>
where
    S: AsyncRead + Unpin,
{
    let mut head = Vec::with_capacity(128);
    let mut byte = [0u8; 1];

    loop {
        let read = stream
            .read(&mut byte)
            .await
            .map_err(CandidateError::ConnectIo)?;
        if read == 0 {
            return Err(CandidateError::ConnectResponse(
                "proxy closed the connection before the CONNECT response completed".to_owned(),
            ));
        }
        head.push(byte[0]);
        if head.ends_with(b"\r\n\r\n") {
            break;
        }
        if head.len() > MAX_CONNECT_RESPONSE {
            return Err(CandidateError::ConnectResponse(format!(
                "CONNECT response headers exceed {MAX_CONNECT_RESPONSE} bytes"
            )));
        }
    }

    ConnectResponse::parse(&head)
}

async fn tls_connect<S>(host: &str, stream: S) -> std::io::Result<TlsStream<S>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let server_name = ServerName::try_from(host.to_owned()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid TLS server name '{host}'"),
        )
    })?;
    TlsConnector::from(tls_config())
        .connect(server_name, stream)
        .await
}

fn tls_config() -> Arc<ClientConfig> {
    static CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();

    CONFIG
        .get_or_init(|| {
            // Only succeeds once per process; the built-in websocket transport does the same.
            rustls::crypto::aws_lc_rs::default_provider()
                .install_default()
                .ok();
            let mut roots = RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let mut config = ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth();
            config.key_log = Arc::new(KeyLogFile::new());
            Arc::new(config)
        })
        .clone()
}

#[derive(Debug)]
enum ConnectResponse {
    Established,
    AuthenticationRequired,
    Rejected(u16),
}

impl ConnectResponse {
    fn parse(head: &[u8]) -> Result<Self, CandidateError> {
        let line_end = head
            .windows(2)
            .position(|pair| pair == b"\r\n")
            .ok_or_else(|| {
                CandidateError::ConnectResponse("missing CONNECT status line".to_owned())
            })?;
        let line = std::str::from_utf8(&head[..line_end]).map_err(|_| {
            CandidateError::ConnectResponse("CONNECT status line is not valid UTF-8".to_owned())
        })?;

        let mut parts = line.split(' ');
        let version = parts.next().unwrap_or_default();
        if !version.starts_with("HTTP/") {
            return Err(CandidateError::ConnectResponse(format!(
                "unexpected CONNECT status line: {line}"
            )));
        }
        let status = parts
            .next()
            .and_then(|code| code.parse::<u16>().ok())
            .ok_or_else(|| {
                CandidateError::ConnectResponse(format!("unexpected CONNECT status line: {line}"))
            })?;

        Ok(match status {
            200 => Self::Established,
            407 => Self::AuthenticationRequired,
            other => Self::Rejected(other),
        })
    }
}

#[derive(Debug, Error)]
enum CandidateError {
    #[error("proxy TCP connection failed: {0}")]
    ProxyTcp(#[source] std::io::Error),
    #[error("TLS handshake with the proxy failed: {0}")]
    ProxyTls(#[source] std::io::Error),
    #[error("proxy CONNECT exchange failed: {0}")]
    ConnectIo(#[source] std::io::Error),
    #[error("malformed CONNECT response: {0}")]
    ConnectResponse(String),
    #[error("proxy rejected CONNECT with HTTP {status}")]
    ConnectStatus { status: u16 },
    #[error("proxy requires authentication (HTTP 407)")]
    ProxyAuthRequired,
    #[error("TLS handshake with the CM server failed: {0}")]
    CmTls(#[source] std::io::Error),
    #[error("websocket handshake failed: {0}")]
    WebSocket(#[source] tokio_tungstenite::tungstenite::Error),
    #[error("steam hello failed: {0}")]
    Hello(#[source] steam_vent::ConnectionError),
}

impl CandidateError {
    fn stage(&self) -> &'static str {
        match self {
            Self::ProxyTcp(_) => "proxy-tcp",
            Self::ProxyTls(_) => "proxy-tls",
            Self::ConnectIo(_) | Self::ConnectResponse(_) | Self::ConnectStatus { .. } => "connect",
            Self::ProxyAuthRequired => "proxy-auth",
            Self::CmTls(_) => "cm-tls",
            Self::WebSocket(_) => "websocket",
            Self::Hello(_) => "hello",
        }
    }
}

#[derive(Debug)]
struct CandidateFailure {
    endpoint: String,
    stage: &'static str,
    message: String,
}

impl CandidateFailure {
    fn new(endpoint: &WsEndpoint, error: &CandidateError) -> Self {
        Self {
            endpoint: endpoint.to_string(),
            stage: error.stage(),
            message: error.to_string(),
        }
    }
}

impl std::fmt::Display for CandidateFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} at {}: {}", self.endpoint, self.stage, self.message)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct WsEndpoint {
    host: String,
    port: u16,
}

impl WsEndpoint {
    fn parse(entry: &str) -> Result<Self, String> {
        let entry = entry.trim();
        if entry.is_empty() {
            return Err("empty CM endpoint".to_owned());
        }
        let (host, port) = match entry.rsplit_once(':') {
            Some((host, port)) => {
                let port = port
                    .parse::<u16>()
                    .map_err(|_| format!("invalid port in CM endpoint '{entry}'"))?;
                (host, port)
            }
            None => (entry, CM_WEBSOCKET_PORT),
        };
        let host = host.trim_start_matches('[').trim_end_matches(']');
        if host.is_empty() {
            return Err(format!("missing host in CM endpoint '{entry}'"));
        }

        Ok(Self {
            host: host.to_owned(),
            port,
        })
    }
}

impl std::fmt::Display for WsEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.host.contains(':') {
            write!(f, "[{}]:{}", self.host, self.port)
        } else {
            write!(f, "{}:{}", self.host, self.port)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use steam_vent::ServerList;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::{
        CandidateError, ConnectResponse, MAX_CONNECT_RESPONSE, WsEndpoint, candidates,
        connect_candidate, connect_request, establish, proxy_connect, read_connect_response,
        resolve,
    };
    use crate::config::{Credentials, ProxyConfig};
    use crate::error::{ProxyError, SteamSessionError};

    fn lookup_from(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let values: HashMap<String, String> = pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        move |name| values.get(name).cloned()
    }

    fn resolved_host(pairs: &[(&str, &str)]) -> String {
        resolve(None, lookup_from(pairs))
            .unwrap()
            .expect("proxy should be resolved")
            .host()
            .to_owned()
    }

    #[test]
    fn resolve_prefers_explicit_config() {
        let explicit = ProxyConfig::parse("http://explicit.example:8080").unwrap();
        let proxy = resolve(
            Some(&explicit),
            lookup_from(&[("HTTPS_PROXY", "http://env.example:3128")]),
        )
        .unwrap()
        .expect("proxy should be resolved");

        assert_eq!(proxy.host(), "explicit.example");
    }

    #[test]
    fn resolve_uses_documented_environment_order() {
        assert_eq!(
            resolved_host(&[
                ("HTTPS_PROXY", "http://first:1"),
                ("https_proxy", "http://second:2"),
                ("ALL_PROXY", "http://third:3"),
                ("all_proxy", "http://fourth:4"),
            ]),
            "first"
        );
        assert_eq!(
            resolved_host(&[
                ("https_proxy", "http://second:2"),
                ("ALL_PROXY", "http://third:3"),
                ("all_proxy", "http://fourth:4"),
            ]),
            "second"
        );
        assert_eq!(
            resolved_host(&[
                ("ALL_PROXY", "http://third:3"),
                ("all_proxy", "http://fourth:4"),
            ]),
            "third"
        );
        assert_eq!(resolved_host(&[("all_proxy", "http://fourth:4")]), "fourth");
    }

    #[test]
    fn resolve_skips_blank_values() {
        assert_eq!(
            resolved_host(&[("HTTPS_PROXY", "   "), ("https_proxy", "http://fallback:9"),]),
            "fallback"
        );
    }

    #[test]
    fn resolve_returns_none_without_config_or_environment() {
        assert!(resolve(None, lookup_from(&[])).unwrap().is_none());
    }

    #[test]
    fn resolve_rejects_invalid_environment_value() {
        let error =
            resolve(None, lookup_from(&[("HTTPS_PROXY", "socks5://proxy:1080")])).unwrap_err();

        assert!(error.to_string().contains("unsupported proxy scheme"));
    }

    #[test]
    fn connect_request_includes_proxy_authorization() {
        let endpoint = WsEndpoint {
            host: "cmp1.example".to_owned(),
            port: 443,
        };
        let proxy = ProxyConfig::parse("http://user:pass@proxy.example:3128").unwrap();

        let (request, redacted) = connect_request(&endpoint, proxy.auth());
        let request = String::from_utf8(request).unwrap();

        assert_eq!(
            request,
            "CONNECT cmp1.example:443 HTTP/1.1\r\nHost: cmp1.example:443\r\n\
             Proxy-Authorization: Basic dXNlcjpwYXNz\r\n\r\n"
        );
        assert!(!redacted.contains("Basic"));
        assert!(!redacted.contains("dXNlcjpwYXNz"));
    }

    #[test]
    fn connect_request_omits_authorization_without_credentials() {
        let endpoint = WsEndpoint {
            host: "cmp1.example".to_owned(),
            port: 443,
        };

        let (request, _) = connect_request(&endpoint, None);
        let request = String::from_utf8(request).unwrap();

        assert!(!request.contains("Proxy-Authorization"));
        assert!(request.ends_with("\r\n\r\n"));
    }

    async fn read_response(payload: Vec<u8>) -> Result<ConnectResponse, CandidateError> {
        let (mut client, mut server) = tokio::io::duplex(16 * 1024);
        server.write_all(&payload).await.unwrap();
        read_connect_response(&mut client).await
    }

    #[tokio::test]
    async fn parses_established_response() {
        let response = read_response(b"HTTP/1.1 200 Connection Established\r\n\r\n".to_vec())
            .await
            .unwrap();

        assert!(matches!(response, ConnectResponse::Established));
    }

    #[tokio::test]
    async fn flags_proxy_authentication_required() {
        let response =
            read_response(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n".to_vec())
                .await
                .unwrap();

        assert!(matches!(response, ConnectResponse::AuthenticationRequired));
    }

    #[tokio::test]
    async fn reports_other_statuses_as_rejected() {
        let response = read_response(b"HTTP/1.1 403 Forbidden\r\n\r\n".to_vec())
            .await
            .unwrap();

        assert!(matches!(response, ConnectResponse::Rejected(403)));
    }

    #[tokio::test]
    async fn rejects_malformed_status_line() {
        let error = read_response(b"NOT-HTTP\r\n\r\n".to_vec())
            .await
            .unwrap_err();

        assert!(matches!(error, CandidateError::ConnectResponse(_)));
    }

    #[tokio::test]
    async fn rejects_oversized_response_headers() {
        let mut payload = Vec::new();
        for _ in 0..500 {
            payload.extend_from_slice(b"X-Filler: 0123456789\r\n");
        }
        payload.extend_from_slice(b"\r\n");
        assert!(payload.len() > MAX_CONNECT_RESPONSE);

        let error = read_response(payload).await.unwrap_err();

        assert!(matches!(error, CandidateError::ConnectResponse(_)));
    }

    #[tokio::test]
    async fn stops_reading_at_header_end() {
        let (mut client, mut server) = tokio::io::duplex(64);
        server
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\nTLS")
            .await
            .unwrap();

        let response = read_connect_response(&mut client).await.unwrap();
        assert!(matches!(response, ConnectResponse::Established));

        let mut tunneled = [0u8; 3];
        client.read_exact(&mut tunneled).await.unwrap();
        assert_eq!(&tunneled, b"TLS");
    }

    #[tokio::test]
    async fn proxy_connect_writes_request_and_keeps_the_stream() {
        let endpoint = WsEndpoint {
            host: "cmp1.example".to_owned(),
            port: 443,
        };
        let proxy = ProxyConfig::parse("http://user:pass@proxy.example:3128").unwrap();
        let (expected, _) = connect_request(&endpoint, proxy.auth());

        let (client, mut server) = tokio::io::duplex(16 * 1024);
        let responder = tokio::spawn(async move {
            let mut received = vec![0u8; expected.len()];
            server.read_exact(&mut received).await.unwrap();
            server
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .unwrap();
            received
        });

        let stream = proxy_connect(client, &endpoint, proxy.auth()).await;
        assert!(stream.is_ok());

        let received = responder.await.unwrap();
        let received = String::from_utf8(received).unwrap();
        assert!(received.starts_with("CONNECT cmp1.example:443 HTTP/1.1\r\n"));
        assert!(received.contains("Proxy-Authorization: Basic dXNlcjpwYXNz\r\n"));
    }

    #[tokio::test]
    async fn https_proxy_tls_precedes_connect() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let proxy = ProxyConfig::parse(&format!("https://{address}")).unwrap();

        let captured = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut first = [0u8; 16];
            socket.read_exact(&mut first).await.unwrap();
            drop(socket);
            first
        });

        let endpoint = WsEndpoint {
            host: "cmp1.example".to_owned(),
            port: 443,
        };
        let result =
            tokio::time::timeout(Duration::from_secs(5), connect_candidate(&proxy, &endpoint))
                .await
                .expect("candidate attempt must not hang");

        let first = captured.await.unwrap();
        assert_eq!(
            first[0], 0x16,
            "expected a TLS handshake record, got {first:?}"
        );
        assert!(!first.starts_with(b"CONNECT "));
        match result {
            Err(CandidateError::ProxyTls(_)) => {}
            Err(other) => panic!("unexpected error: {other:?}"),
            Ok(_) => panic!("the handshake must fail without a TLS server"),
        }
    }

    fn server_list(entries: &[&str]) -> ServerList {
        let tcp_server: SocketAddr = "127.0.0.1:27017".parse().unwrap();
        let ws_servers = entries.iter().map(|entry| (*entry).to_owned()).collect();
        ServerList::new(vec![tcp_server], ws_servers).unwrap()
    }

    #[test]
    fn candidate_list_is_deduplicated_and_limited_to_port_443() {
        let list = server_list(&[
            "cmp1:443",
            "cmp2:443",
            "cmp1:443",
            "cmp3",
            "cmp4:27018",
            "cmp2:443",
        ]);

        let (endpoints, failures) = candidates(&list).unwrap();
        let endpoints: Vec<String> = endpoints.iter().map(ToString::to_string).collect();

        assert_eq!(endpoints, ["cmp1:443", "cmp2:443", "cmp3:443"]);
        assert_eq!(failures.len(), 1);
        assert!(failures[0].to_string().contains("cmp4:27018"));
    }

    #[test]
    fn records_unparsable_candidates() {
        let list = server_list(&["cmp1:not-a-port", "cmp2:443"]);

        let (endpoints, failures) = candidates(&list).unwrap();

        assert_eq!(endpoints.len(), 1);
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].stage, "endpoint");
    }

    #[test]
    fn errors_when_no_candidate_uses_port_443() {
        let list = server_list(&["cmp1:27018", "cmp2:27019"]);

        assert!(matches!(
            candidates(&list),
            Err(ProxyError::NoEligibleCandidates { total: 2 })
        ));
    }

    #[test]
    fn ws_endpoint_display_keeps_ipv6_brackets() {
        let endpoint = WsEndpoint::parse("[2001:db8::1]:443").unwrap();
        assert_eq!(endpoint.to_string(), "[2001:db8::1]:443");

        let unnamed_port = WsEndpoint::parse("cmp1:443").unwrap();
        assert_eq!(unnamed_port.to_string(), "cmp1:443");
    }

    /// Minimal HTTP proxy: accepts CONNECT requests and answers every one with `response`.
    fn fake_proxy(
        listener: tokio::net::TcpListener,
        response: &'static [u8],
    ) -> (tokio::task::JoinHandle<()>, Arc<AtomicUsize>) {
        let served = Arc::new(AtomicUsize::new(0));
        let counter = served.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                counter.fetch_add(1, Ordering::SeqCst);

                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while let Ok(read) = socket.read(&mut byte).await {
                    if read == 0 {
                        break;
                    }
                    head.push(byte[0]);
                    if head.ends_with(b"\r\n\r\n") {
                        break;
                    }
                }
                let _ = socket.write_all(response).await;
            }
        });
        (task, served)
    }

    async fn local_proxy(
        response: &'static [u8],
    ) -> (ProxyConfig, tokio::task::JoinHandle<()>, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (task, served) = fake_proxy(listener, response);
        let proxy = ProxyConfig::parse(&format!("http://{address}")).unwrap();
        (proxy, task, served)
    }

    #[tokio::test]
    async fn proxy_authentication_failure_aborts_the_candidate_loop() {
        let (proxy, proxy_task, served) =
            local_proxy(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n").await;
        let list = server_list(&["127.0.0.1:443", "127.0.0.2:443"]);

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            establish(&list, &proxy, &Credentials::Anonymous),
        )
        .await
        .expect("establish must not hang");
        proxy_task.abort();

        assert!(matches!(
            result,
            Err(SteamSessionError::Proxy(
                ProxyError::AuthenticationRequired(_)
            ))
        ));
        assert_eq!(
            served.load(Ordering::SeqCst),
            1,
            "HTTP 407 must stop the candidate loop after the first attempt"
        );
    }

    #[tokio::test]
    async fn rejected_connect_tries_the_next_candidate() {
        let (proxy, proxy_task, served) = local_proxy(b"HTTP/1.1 403 Forbidden\r\n\r\n").await;
        let list = server_list(&["127.0.0.1:443", "127.0.0.2:443"]);

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            establish(&list, &proxy, &Credentials::Anonymous),
        )
        .await
        .expect("establish must not hang");
        proxy_task.abort();

        match result {
            Err(SteamSessionError::Proxy(ProxyError::AllCandidatesFailed { details, .. })) => {
                assert!(details.contains("127.0.0.1:443"), "details: {details}");
                assert!(details.contains("127.0.0.2:443"), "details: {details}");
            }
            other => panic!("unexpected result: {:?}", other.err()),
        }
        assert_eq!(served.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn error_messages_do_not_leak_credentials() {
        let proxy = ProxyConfig::parse("http://user:s3cret@proxy.example:3128").unwrap();
        let errors = [
            ProxyError::AuthenticationRequired(proxy.to_string()),
            ProxyError::AllCandidatesFailed {
                proxy: proxy.to_string(),
                details: "cmp1:443 at connect: proxy rejected CONNECT with HTTP 403".to_owned(),
            },
        ];

        for error in errors {
            let rendered = format!("{error} {error:?}");
            assert!(!rendered.contains("s3cret"), "leaked in {rendered}");
            assert!(!rendered.contains("user"), "leaked in {rendered}");
        }
    }
}
