//! Owned PostgreSQL startup settings and explicit transport selection.

use std::borrow::Cow;
use std::io::{self, IoSlice};
use std::net::IpAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::str::FromStr;
use std::task::{Context, Poll};

use percent_encoding::percent_decode_str;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use url::Url;

#[cfg(feature = "postgres-async-tls")]
use super::PostgresTlsConfig;
use super::asynchronous::Database;
use super::{
    AsyncPostgresConnection, BufferPool, PooledPostgresConnection, PostgresCredentials,
    PostgresListener, PostgresStartupOptions,
};
use crate::Error;

/// A PostgreSQL TCP host or the directory containing a Unix socket.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PostgresHost {
    /// DNS name or IP address for a TCP connection.
    Tcp(String),
    /// Directory containing the PostgreSQL socket. The port supplies the socket filename.
    Unix(PathBuf),
}

/// TLS policy requested by a PostgreSQL URL.
///
/// The caller resolves trust material and makes an explicit transport choice.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PostgresSslMode {
    /// Reject a TLS transport for this endpoint.
    Disable,
    /// Accept either transport. The caller explicitly selects which one to use.
    Allow,
    /// Express a preference for TLS. The caller chooses the transport without an automatic fallback.
    Prefer,
    /// Reject plaintext. The supplied TLS configuration determines trust.
    Require,
    /// Request certificate verification. The caller supplies the trust configuration.
    VerifyCa,
    /// Request certificate and hostname verification using the configured TCP host.
    VerifyFull,
}

/// Application defaults for values omitted from a PostgreSQL URL.
#[derive(Default)]
pub struct PostgresConnectionDefaults {
    /// Port when the URL omits one. With neither value present, the port is 5432.
    pub port: Option<u16>,
    /// Database when neither a URL path nor a `dbname` option supplies one.
    pub database: Option<String>,
    /// Initial server options. URL options are appended to this string.
    pub options: Option<String>,
    /// Session name when no `application_name` appears in the URL.
    pub application_name: Option<String>,
}

/// Owned connection settings. A URL may contain a password and should be
/// handled with the same care as other credentials.
///
/// Parsing a URL resolves values and validates the endpoint. It does not
/// open a connection or load certificates. Choose a [`PostgresTransport`]
/// when constructing [`PostgresConnectionConfig`].
///
/// ```
/// use rowframe::postgres::{PostgresConnectionOptions, PostgresHost, PostgresSslMode};
///
/// let opts: PostgresConnectionOptions =
///     "postgresql://reader@db.example.org:5433/app?sslmode=verify-full".parse()?;
/// assert_eq!(opts.host, PostgresHost::Tcp("db.example.org".into()));
/// assert_eq!(opts.port, 5433);
/// assert_eq!(opts.ssl_mode, Some(PostgresSslMode::VerifyFull));
/// # Ok::<(), rowframe::Error>(())
/// ```
pub struct PostgresConnectionOptions {
    /// Server name or socket directory. A TCP host also supplies the TLS identity.
    pub host: PostgresHost,
    /// Connect directly to this IP while retaining `host` as the TLS identity.
    pub hostaddr: Option<IpAddr>,
    /// TCP port or port suffix in the Unix socket filename.
    pub port: u16,
    /// PostgreSQL role used during startup.
    pub user: String,
    /// Initial database. The connection factory uses the role name when absent.
    pub database: Option<String>,
    /// Decoded password bytes. Treat these as credentials and keep them out of logs.
    pub password: Option<Vec<u8>>,
    /// Server startup options assembled from the defaults and the URL.
    pub options: Option<String>,
    /// Session identifier sent to PostgreSQL for monitoring.
    pub application_name: Option<String>,
    /// URL transport policy checked by [`PostgresConnectionConfig::new`].
    pub ssl_mode: Option<PostgresSslMode>,
    /// A trust bundle location from the URL. The caller loads and validates it.
    pub ssl_root_cert: Option<PathBuf>,
}

impl FromStr for PostgresConnectionOptions {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self, Error> {
        let url = Url::parse(value).map_err(|_| Error::InvalidInput("invalid PostgreSQL URL"))?;
        Self::from_url(&url, PostgresConnectionDefaults::default())
    }
}

impl PostgresConnectionOptions {
    /// Parse a single PostgreSQL endpoint with explicit application defaults.
    ///
    /// Supported query parameters are `host`, `hostaddr`, `port`, `user`,
    /// `password`, `dbname`, `application_name`, `options`, `options[NAME]`,
    /// `sslmode` and `sslrootcert`. Query values use form URL encoding.
    /// Query options are applied in order. Session options append to defaults.
    pub fn from_url(url: &Url, defaults: PostgresConnectionDefaults) -> Result<Self, Error> {
        if !matches!(url.scheme(), "postgres" | "postgresql")
            || !url.as_str()[url.scheme().len()..].starts_with("://")
        {
            return Err(Error::InvalidInput(
                "expected a postgres:// or postgresql:// URL",
            ));
        }
        if url.fragment().is_some() {
            return Err(Error::InvalidInput("PostgreSQL URLs cannot have fragments"));
        }

        let host = url
            .host_str()
            .map(|host| {
                decode_text(host, "invalid PostgreSQL host encoding").map(PostgresHost::from_name)
            })
            .transpose()?;
        let user = decode_text(url.username(), "invalid PostgreSQL user encoding")?;
        let database = match url.path().strip_prefix('/').unwrap_or(url.path()) {
            "" => defaults.database,
            name => Some(decode_text(
                name,
                "invalid PostgreSQL database name encoding",
            )?),
        };
        let mut parsed = Self {
            host: host.unwrap_or_else(|| PostgresHost::Tcp(String::new())),
            hostaddr: None,
            port: url.port().or(defaults.port).unwrap_or(5432),
            user,
            database,
            password: url
                .password()
                .map(|value| percent_decode_str(value).collect()),
            options: defaults.options,
            application_name: defaults.application_name,
            ssl_mode: None,
            ssl_root_cert: None,
        };
        for parameter in url.query().into_iter().flat_map(|query| query.split('&')) {
            if parameter.is_empty() {
                continue;
            }
            let (key, value) = parameter.split_once('=').unwrap_or((parameter, ""));
            let key = query_value(key);
            let key = decode_text(&key, "invalid PostgreSQL query option encoding")?;
            let value = query_value(value);
            if key == "password" {
                parsed.password = Some(percent_decode_str(&value).collect());
            } else {
                let value = decode_text(&value, "invalid PostgreSQL query value encoding")?;
                parsed.set_query_option(&key, value)?;
            }
        }

        if let PostgresHost::Tcp(host) = &mut parsed.host
            && host.is_empty()
            && let Some(addr) = parsed.hostaddr
        {
            *host = addr.to_string();
        }
        parsed.validate()?;
        Ok(parsed)
    }

    /// Whether the configured endpoint is a Unix socket, localhost, or a
    /// literal loopback IP. When present, `hostaddr` determines the TCP target.
    pub fn is_local(&self) -> bool {
        match &self.host {
            PostgresHost::Unix(_) => true,
            PostgresHost::Tcp(host) => self.hostaddr.or_else(|| host.parse().ok()).map_or_else(
                || host.eq_ignore_ascii_case("localhost"),
                |addr| addr.is_loopback(),
            ),
        }
    }

    fn set_query_option(&mut self, key: &str, value: String) -> Result<(), Error> {
        match key {
            "host" => self.host = PostgresHost::from_name(value),
            "hostaddr" => {
                self.hostaddr = Some(
                    value
                        .parse()
                        .map_err(|_| Error::InvalidInput("invalid PostgreSQL hostaddr"))?,
                );
            }
            "port" => {
                self.port = value
                    .parse()
                    .map_err(|_| Error::InvalidInput("invalid PostgreSQL port"))?;
            }
            "user" => self.user = value,
            "dbname" => self.database = Some(value),
            "application_name" => self.application_name = Some(value),
            "options" => self.session_options().push_str(&value),
            "sslmode" if self.ssl_mode.is_none() => self.ssl_mode = Some(value.parse()?),
            "sslrootcert" if self.ssl_root_cert.is_none() => {
                self.ssl_root_cert = Some(value.into())
            }
            "sslmode" | "sslrootcert" => {
                return Err(Error::InvalidInput(
                    "database URL repeats a PostgreSQL TLS option",
                ));
            }
            _ => {
                let name = key
                    .strip_prefix("options[")
                    .and_then(|key| key.strip_suffix(']'))
                    .filter(|name| !name.is_empty())
                    .ok_or(Error::InvalidInput(
                        "database URL contains an unsupported PostgreSQL connection option",
                    ))?;
                let options = self.session_options();
                options.push_str("-c ");
                for character in name
                    .chars()
                    .chain(std::iter::once('='))
                    .chain(value.chars())
                {
                    if character.is_ascii_whitespace() || character == '\\' {
                        options.push('\\');
                    }
                    options.push(character);
                }
            }
        }
        Ok(())
    }

    fn session_options(&mut self) -> &mut String {
        let options = self.options.get_or_insert_with(String::new);
        if !options.is_empty() {
            options.push(' ');
        }
        options
    }

    fn validate(&self) -> Result<(), Error> {
        match &self.host {
            PostgresHost::Tcp(host) if host.is_empty() || host.contains([',', '/', '\0']) => {
                return Err(Error::InvalidInput("expected one PostgreSQL TCP host"));
            }
            PostgresHost::Unix(directory)
                if !directory.is_absolute()
                    || directory.as_os_str().as_encoded_bytes().contains(&0)
                    || self.hostaddr.is_some() =>
            {
                return Err(Error::InvalidInput(
                    "invalid PostgreSQL Unix socket directory or conflicting hostaddr",
                ));
            }
            _ => {}
        }
        if self.port == 0 {
            return Err(Error::InvalidInput("invalid PostgreSQL port"));
        }
        if self.user.is_empty() {
            return Err(Error::InvalidInput("a PostgreSQL user is required"));
        }
        if [
            Some(self.user.as_str()),
            self.database.as_deref(),
            self.options.as_deref(),
            self.application_name.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(|value| value.contains('\0'))
        {
            return Err(Error::InvalidInput(
                "PostgreSQL startup settings cannot contain NUL",
            ));
        }
        Ok(())
    }
}

impl PostgresHost {
    fn from_name(name: String) -> Self {
        if name.starts_with('/') {
            return Self::Unix(name.into());
        }
        let mut name = name;
        if name.starts_with('[') && name.ends_with(']') {
            name.remove(0);
            name.pop();
        }
        Self::Tcp(name)
    }
}

impl FromStr for PostgresSslMode {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self, Error> {
        match value.to_ascii_lowercase().as_str() {
            "disable" => Ok(Self::Disable),
            "allow" => Ok(Self::Allow),
            "prefer" => Ok(Self::Prefer),
            "require" => Ok(Self::Require),
            "verify-ca" => Ok(Self::VerifyCa),
            "verify-full" => Ok(Self::VerifyFull),
            _ => Err(Error::InvalidInput("invalid PostgreSQL sslmode")),
        }
    }
}

fn query_value(value: &str) -> Cow<'_, str> {
    if value.contains('+') {
        Cow::Owned(value.replace('+', " "))
    } else {
        Cow::Borrowed(value)
    }
}

fn decode_text(value: &str, error: &'static str) -> Result<String, Error> {
    percent_decode_str(value)
        .decode_utf8()
        .map(Cow::into_owned)
        .map_err(|_| Error::InvalidInput(error))
}

/// Explicit transport for a connection prepared from owned settings.
pub enum PostgresTransport {
    /// Plain TCP or a Unix-domain socket according to the configured host.
    Plaintext,
    /// TLS over TCP, with the supplied trust configuration. No plaintext fallback.
    #[cfg(feature = "postgres-async-tls")]
    Tls(PostgresTlsConfig),
}

/// A transport-erased stream returned by the connection factory.
pub struct PostgresStream(Box<dyn AsyncPostgresStream>);

trait AsyncPostgresStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncPostgresStream for T {}

impl AsyncRead for PostgresStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_read(cx, buffer)
    }
}

impl AsyncWrite for PostgresStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().0).poll_write(cx, bytes)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffers: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().0).poll_write_vectored(cx, buffers)
    }

    fn is_write_vectored(&self) -> bool {
        self.0.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_shutdown(cx)
    }
}

enum Endpoint {
    Tcp(String),
    #[cfg(unix)]
    Unix(PathBuf),
    #[cfg(feature = "postgres-async-tls")]
    Tls {
        address: Option<String>,
        server_name: String,
        config: PostgresTlsConfig,
    },
}

/// Starts pooled query connections and dedicated listeners with the same settings.
pub struct PostgresConnectionConfig {
    endpoint: Endpoint,
    port: u16,
    user: String,
    database: Option<String>,
    password: Option<Vec<u8>>,
    options: Option<String>,
    application_name: Option<String>,
}

impl PostgresConnectionConfig {
    /// Select how settings are used. URL modes requiring TLS reject
    /// plaintext, and `sslmode=disable` rejects TLS. TLS verification follows
    /// the supplied `PostgresTlsConfig`. No connections are opened here.
    pub fn new(
        options: PostgresConnectionOptions,
        transport: PostgresTransport,
    ) -> Result<Self, Error> {
        options.validate()?;

        let endpoint = match (transport, options.host) {
            (PostgresTransport::Plaintext, host) => {
                if matches!(
                    options.ssl_mode,
                    Some(
                        PostgresSslMode::Require
                            | PostgresSslMode::VerifyCa
                            | PostgresSslMode::VerifyFull
                    )
                ) {
                    return Err(Error::InvalidInput("PostgreSQL sslmode requires TLS"));
                }
                match host {
                    PostgresHost::Tcp(host) => {
                        Endpoint::Tcp(options.hostaddr.map_or(host, |addr| addr.to_string()))
                    }
                    #[cfg(unix)]
                    PostgresHost::Unix(directory) => {
                        Endpoint::Unix(directory.join(format!(".s.PGSQL.{}", options.port)))
                    }
                    #[cfg(not(unix))]
                    PostgresHost::Unix(_) => {
                        return Err(Error::Unsupported(
                            "PostgreSQL Unix sockets require a Unix platform",
                        ));
                    }
                }
            }
            #[cfg(feature = "postgres-async-tls")]
            (PostgresTransport::Tls(config), PostgresHost::Tcp(host)) => {
                if options.ssl_mode == Some(PostgresSslMode::Disable) {
                    return Err(Error::InvalidInput(
                        "PostgreSQL sslmode=disable requires plaintext",
                    ));
                }
                let address = options.hostaddr.map(|addr| addr.to_string());
                Endpoint::Tls {
                    address,
                    server_name: host,
                    config,
                }
            }
            #[cfg(feature = "postgres-async-tls")]
            (PostgresTransport::Tls(_), PostgresHost::Unix(_)) => {
                return Err(Error::InvalidInput("PostgreSQL TLS requires a TCP host"));
            }
        };
        Ok(Self {
            endpoint,
            port: options.port,
            user: options.user,
            database: options.database,
            password: options.password,
            options: options.options,
            application_name: options.application_name,
        })
    }

    /// Open a query connection with detachable receive buffers.
    pub async fn connect(
        &self,
        buffers: BufferPool,
    ) -> Result<PooledPostgresConnection<PostgresStream>, Error> {
        let cache = buffers.for_connection();
        let mut lease = cache.allocate()?;
        let database = self.open(&mut lease.buffer).await?;
        Ok(PooledPostgresConnection::from_connected(
            database, cache, lease,
        ))
    }

    /// Open a dedicated notification connection.
    pub async fn connect_listener(&self) -> Result<PostgresListener<PostgresStream>, Error> {
        let mut buffer = Vec::new();
        let database = self.open(&mut buffer).await?;
        Ok(PostgresListener::from_connected(database, buffer))
    }

    /// Open a new listener and activate all subscriptions. After a reconnect,
    /// rescan durable state before receiving notifications. PostgreSQL cannot
    /// replay notifications committed while the listener was disconnected.
    pub async fn connect_subscribed_listener(
        &self,
        channels: &[&str],
    ) -> Result<PostgresListener<PostgresStream>, Error> {
        let mut listener = self.connect_listener().await?;
        for channel in channels {
            listener.listen(channel).await?;
        }
        Ok(listener)
    }

    async fn open(&self, buffer: &mut Vec<u8>) -> Result<Database<PostgresStream>, Error> {
        let credentials = PostgresCredentials {
            user: &self.user,
            database: self.database.as_deref().unwrap_or(&self.user),
            password: self.password.as_deref(),
        };
        let startup = PostgresStartupOptions {
            options: self.options.as_deref(),
            application_name: self.application_name.as_deref(),
        };
        let database = match &self.endpoint {
            Endpoint::Tcp(host) => AsyncPostgresConnection::connect_tcp_with_options(
                (host.as_str(), self.port),
                credentials,
                startup,
                buffer,
            )
            .await?
            .database
            .map_stream(erase_stream),
            #[cfg(unix)]
            Endpoint::Unix(path) => AsyncPostgresConnection::connect_unix_with_options(
                path,
                credentials,
                startup,
                buffer,
            )
            .await?
            .database
            .map_stream(erase_stream),
            #[cfg(feature = "postgres-async-tls")]
            Endpoint::Tls {
                address,
                server_name,
                config,
            } => AsyncPostgresConnection::connect_tls_with_options(
                (address.as_deref().unwrap_or(server_name), self.port),
                server_name,
                credentials,
                startup,
                config,
                buffer,
            )
            .await?
            .database
            .map_stream(erase_stream),
        };
        Ok(database)
    }
}

fn erase_stream(stream: impl AsyncPostgresStream + 'static) -> PostgresStream {
    PostgresStream(Box::new(stream))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_url_overrides_and_preserves_the_tls_host() {
        let url = Url::parse(
            "postgresql://a%40b:unused@db.example.test/db%2Fname?hostaddr=127.0.0.1&password=%FFa%2Bb&options=-c+statement_timeout%3D5000&options[custom.setting]=two+words%5Cmore&application_name=worker&sslmode=verify-full&sslrootcert=%2Ftrust.pem",
        )
        .unwrap();
        let defaults = PostgresConnectionDefaults {
            port: Some(5544),
            database: Some("fallback".to_owned()),
            options: Some("-c search_path=app".to_owned()),
            application_name: None,
        };
        let options = PostgresConnectionOptions::from_url(&url, defaults).unwrap();
        assert_eq!(
            options.host,
            PostgresHost::Tcp("db.example.test".to_owned())
        );
        assert_eq!(options.hostaddr, Some(IpAddr::from([127, 0, 0, 1])));
        assert!(options.is_local());
        assert_eq!(options.port, 5544);
        assert_eq!(options.user, "a@b");
        assert_eq!(options.database.as_deref(), Some("db/name"));
        assert_eq!(options.password.as_deref(), Some(&b"\xffa+b"[..]));
        assert_eq!(
            options.options.as_deref(),
            Some(
                r"-c search_path=app -c statement_timeout=5000 -c custom.setting=two\ words\\more"
            )
        );
        assert_eq!(options.application_name.as_deref(), Some("worker"));
        assert_eq!(options.ssl_mode, Some(PostgresSslMode::VerifyFull));
        assert_eq!(
            options.ssl_root_cert.as_deref(),
            Some(std::path::Path::new("/trust.pem"))
        );
        assert!(PostgresConnectionConfig::new(options, PostgresTransport::Plaintext).is_err());
    }

    #[test]
    fn parses_ipv6_and_unix_socket_urls() {
        let options = "postgres://user@[::1]:5544"
            .parse::<PostgresConnectionOptions>()
            .unwrap();
        assert_eq!(options.host, PostgresHost::Tcp("::1".to_owned()));
        assert_eq!(options.port, 5544);
        assert!(options.is_local());
        #[cfg(unix)]
        for url in [
            "postgres://user@%2Ftmp:5544/parking",
            "postgres:///parking?host=%2Ftmp&port=5544&user=user",
        ] {
            let options = url.parse().unwrap();
            let config =
                PostgresConnectionConfig::new(options, PostgresTransport::Plaintext).unwrap();
            let Endpoint::Unix(path) = config.endpoint else {
                panic!("expected a Unix socket");
            };
            assert_eq!(path, std::path::Path::new("/tmp/.s.PGSQL.5544"));
        }
    }

    #[test]
    fn rejects_ambiguous_or_invalid_connection_options() {
        for url in [
            "postgres://user:sensitive@host1,host2/database",
            "postgres:/database?host=localhost&user=user&password=sensitive",
            "postgres://user:sensitive@localhost?sslmode=disable&sslmode=verify-full",
            "postgres://user:sensitive@localhost?host=%2Ftmp&hostaddr=127.0.0.1",
            "postgres://user:sensitive@localhost?unknown=true",
            "postgres://user:sensitive@localhost?application_name=invalid%00name",
        ] {
            let error = url.parse::<PostgresConnectionOptions>().err().unwrap();
            assert!(!error.to_string().contains("sensitive"));
        }
    }
}
