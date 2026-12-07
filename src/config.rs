use std::time::Duration;

use url::Url;

use crate::downloader::cdn::CdnCache;
use crate::error::ProxyError;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum ServerMode {
    #[default]
    #[value(alias("all"))]
    CachePreferred,
    Cdn,
    Cache,
}

#[derive(Clone, Default)]
pub enum Credentials {
    #[default]
    Anonymous,
    UserPass {
        username: String,
        password: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyScheme {
    Http,
    Https,
}

impl ProxyScheme {
    pub(crate) fn default_port(self) -> u16 {
        match self {
            Self::Http => 8080,
            Self::Https => 443,
        }
    }
}

impl std::fmt::Display for ProxyScheme {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Http => "http",
            Self::Https => "https",
        })
    }
}

#[derive(Clone)]
pub(crate) struct ProxyAuth {
    user: String,
    password: Option<String>,
}

impl ProxyAuth {
    pub(crate) fn credentials(&self) -> String {
        format!(
            "{}:{}",
            self.user,
            self.password.as_deref().unwrap_or_default()
        )
    }
}

/// An HTTP proxy used to reach the Steam CM servers.
///
/// Accepted forms are `http://host[:port]`, `https://host[:port]` and the same without a scheme
/// (which is treated as `http://`). When the port is omitted it defaults to 8080 for `http` and
/// 443 for `https`.
#[derive(Clone)]
pub struct ProxyConfig {
    scheme: ProxyScheme,
    host: String,
    port: u16,
    auth: Option<ProxyAuth>,
}

impl ProxyConfig {
    pub fn parse(input: &str) -> Result<Self, ProxyError> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(ProxyError::InvalidConfig("proxy URL is empty".to_owned()));
        }
        let with_scheme = if trimmed.contains("://") {
            trimmed.to_owned()
        } else {
            format!("http://{trimmed}")
        };
        let url = Url::parse(&with_scheme)
            .map_err(|err| ProxyError::InvalidConfig(format!("invalid proxy URL: {err}")))?;
        let scheme = match url.scheme() {
            "http" => ProxyScheme::Http,
            "https" => ProxyScheme::Https,
            other => {
                return Err(ProxyError::InvalidConfig(format!(
                    "unsupported proxy scheme '{other}' (supported: http, https)"
                )));
            }
        };
        if !matches!(url.path(), "" | "/") || url.query().is_some() || url.fragment().is_some() {
            return Err(ProxyError::InvalidConfig(
                "proxy URL must not contain a path, query or fragment".to_owned(),
            ));
        }
        let host = url
            .host_str()
            .map(|host| host.trim_start_matches('[').trim_end_matches(']'))
            .filter(|host| !host.is_empty())
            .ok_or_else(|| ProxyError::InvalidConfig("proxy URL is missing a host".to_owned()))?
            .to_owned();
        let username = decode_userinfo(url.username())?;
        let password = url.password().map(decode_userinfo).transpose()?;
        let auth = if username.is_empty() {
            if password.is_some() {
                return Err(ProxyError::InvalidConfig(
                    "proxy credentials are missing a username".to_owned(),
                ));
            }
            None
        } else {
            Some(ProxyAuth {
                user: username,
                password,
            })
        };

        Ok(Self {
            scheme,
            port: url
                .port()
                .or_else(|| explicit_port(&with_scheme))
                .unwrap_or_else(|| scheme.default_port()),
            host,
            auth,
        })
    }

    pub fn scheme(&self) -> ProxyScheme {
        self.scheme
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub(crate) fn auth(&self) -> Option<&ProxyAuth> {
        self.auth.as_ref()
    }
}

fn decode_userinfo(value: &str) -> Result<String, ProxyError> {
    percent_encoding::percent_decode_str(value)
        .decode_utf8()
        .map(|decoded| decoded.into_owned())
        .map_err(|_| ProxyError::InvalidConfig("proxy credentials are not valid UTF-8".to_owned()))
}

/// Read a port written in the URL authority.
///
/// `Url` normalizes the default port of a scheme away (`http://host:80` reports no port), so the
/// input has to be inspected to distinguish `:80` from an omitted port.
fn explicit_port(input: &str) -> Option<u16> {
    let authority = input.split_once("://").map_or(input, |(_, rest)| rest);
    let authority = authority.split(['/', '?', '#']).next().unwrap_or_default();
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host_port)| host_port);

    if let Some(rest) = host_port.strip_prefix('[') {
        let (_, rest) = rest.split_once(']')?;
        return rest.strip_prefix(':')?.parse().ok();
    }
    host_port.rsplit_once(':')?.1.parse().ok()
}

impl std::str::FromStr for ProxyConfig {
    type Err = ProxyError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        Self::parse(input)
    }
}

/// Only the endpoint is rendered: credentials must never reach logs or error messages.
impl std::fmt::Display for ProxyConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}://{}:{}", self.scheme, self.host, self.port)
    }
}

/// Hand-written so that `{:?}` is as safe to log as `{}`.
impl std::fmt::Debug for ProxyConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyConfig")
            .field("scheme", &self.scheme)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("auth", &self.auth.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct RetryPolicy {
    pub max_retries: u32,
    pub retry_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 3,
            retry_delay: Duration::from_secs(1),
        }
    }
}

#[derive(Clone)]
pub struct Config {
    pub credentials: Credentials,
    pub timeout: Duration,
    pub retry_policy: RetryPolicy,
    pub app_id: u32,
    pub parallel_download: usize,
    pub server_mode: ServerMode,
    pub cache: Option<CdnCache>,
    pub proxy: Option<ProxyConfig>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            credentials: Credentials::default(),
            timeout: Duration::from_secs(30),
            retry_policy: RetryPolicy::default(),
            app_id: 1281930,
            parallel_download: 16,
            server_mode: ServerMode::default(),
            cache: None,
            proxy: None,
        }
    }
}

pub struct ConfigBuilder {
    config: Config,
}

impl Default for ConfigBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl ConfigBuilder {
    pub fn new() -> Self {
        Self {
            config: Config::default(),
        }
    }

    pub fn credentials(mut self, credentials: Credentials) -> Self {
        self.config.credentials = credentials;
        self
    }

    pub fn app_id(mut self, app_id: u32) -> Self {
        self.config.app_id = app_id;
        self
    }

    pub fn parallel_download(mut self, parallel_download: usize) -> Self {
        self.config.parallel_download = parallel_download;
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.config.timeout = timeout;
        self
    }

    pub fn retry_policy(mut self, retry_policy: RetryPolicy) -> Self {
        self.config.retry_policy = retry_policy;
        self
    }

    pub fn server_mode(mut self, server_mode: ServerMode) -> Self {
        self.config.server_mode = server_mode;
        self
    }

    pub fn cache(mut self, cache: CdnCache) -> Self {
        self.config.cache = Some(cache);
        self
    }

    pub fn proxy(mut self, proxy: ProxyConfig) -> Self {
        self.config.proxy = Some(proxy);
        self
    }

    pub fn build(self) -> Config {
        self.config
    }
}

impl Config {
    pub fn builder() -> ConfigBuilder {
        ConfigBuilder::new()
    }
}

#[cfg(test)]
mod tests {
    use super::{ProxyConfig, ProxyScheme};

    fn parse(input: &str) -> ProxyConfig {
        ProxyConfig::parse(input).expect("proxy URL should parse")
    }

    #[test]
    fn parses_http_proxy_with_explicit_port() {
        let proxy = parse("http://127.0.0.1:3128");
        assert_eq!(proxy.scheme(), ProxyScheme::Http);
        assert_eq!(proxy.host(), "127.0.0.1");
        assert_eq!(proxy.port(), 3128);
        assert!(proxy.auth().is_none());
    }

    #[test]
    fn parses_userinfo() {
        let proxy = parse("http://user:pass@proxy.example:3128");
        assert_eq!(proxy.host(), "proxy.example");
        assert_eq!(proxy.auth().unwrap().credentials(), "user:pass");
    }

    #[test]
    fn allows_user_without_password() {
        let proxy = parse("http://user@proxy.example:3128");
        assert_eq!(proxy.auth().unwrap().credentials(), "user:");
    }

    #[test]
    fn decodes_percent_encoded_userinfo() {
        let proxy = parse("http://us%40er:pa%3Ass@proxy.example:3128");
        assert_eq!(proxy.auth().unwrap().credentials(), "us@er:pa:ss");
    }

    #[test]
    fn defaults_port_per_scheme() {
        assert_eq!(parse("http://proxy.example").port(), 8080);
        assert_eq!(parse("https://proxy.example").port(), 443);
    }

    #[test]
    fn keeps_explicitly_configured_default_port() {
        assert_eq!(parse("http://proxy.example:80").port(), 80);
        assert_eq!(parse("proxy.example:80").port(), 80);
        assert_eq!(parse("https://proxy.example:443").port(), 443);
        assert_eq!(parse("http://proxy.example:8080").port(), 8080);
    }

    #[test]
    fn assumes_http_without_scheme() {
        let proxy = parse("proxy.example:8000");
        assert_eq!(proxy.scheme(), ProxyScheme::Http);
        assert_eq!(proxy.host(), "proxy.example");
        assert_eq!(proxy.port(), 8000);
        assert_eq!(parse("proxy.example").port(), 8080);
    }

    #[test]
    fn parses_https_proxy() {
        let proxy = parse("https://proxy.example:8443");
        assert_eq!(proxy.scheme(), ProxyScheme::Https);
        assert_eq!(proxy.port(), 8443);
    }

    #[test]
    fn rejects_unsupported_scheme() {
        assert!(ProxyConfig::parse("socks5://proxy.example:1080").is_err());
    }

    #[test]
    fn rejects_missing_host() {
        assert!(ProxyConfig::parse("http://").is_err());
    }

    #[test]
    fn rejects_path_query_and_fragment() {
        assert!(ProxyConfig::parse("http://proxy.example:3128/path").is_err());
        assert!(ProxyConfig::parse("http://proxy.example:3128?q=1").is_err());
        assert!(ProxyConfig::parse("http://proxy.example:3128#frag").is_err());
    }

    #[test]
    fn rejects_empty_url() {
        assert!(ProxyConfig::parse("  ").is_err());
    }

    #[test]
    fn rejects_password_without_username() {
        assert!(ProxyConfig::parse("http://:pass@proxy.example:3128").is_err());
    }

    #[test]
    fn redacts_credentials_in_display_and_debug() {
        let proxy = parse("http://user:s3cret@proxy.example:3128");

        let display = format!("{proxy}");
        assert_eq!(display, "http://proxy.example:3128");

        let debug = format!("{proxy:?}");
        for rendered in [&display, &debug] {
            assert!(!rendered.contains("s3cret"), "leaked in {rendered}");
            assert!(!rendered.contains("user"), "leaked in {rendered}");
        }
        assert!(debug.contains("proxy.example"));
        assert!(debug.contains("3128"));
        assert!(debug.contains("<redacted>"));
    }
}
