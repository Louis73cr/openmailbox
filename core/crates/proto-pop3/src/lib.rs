//! POP3 client: RFC 1939, with STLS (RFC 2595), CAPA (RFC 2449) and AUTH PLAIN (RFC 5034).
//! Always over TLS: implicit (port 995) or upgraded with STLS (port 110).

use std::future::Future;
use std::time::Duration;

use base64::Engine as _;
use mail_model::{Error, Result, Security, ServerEndpoint};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::pki_types::ServerName;

/// Longest wait for any single read or write: big messages get as long as they keep flowing.
const NETWORK_TIMEOUT: Duration = Duration::from_secs(45);
const MAX_LINE: usize = 8192;
/// Largest CAPA, UIDL or LIST response.
const MAX_LISTING: u64 = 16 * 1024 * 1024;
/// Largest message RETR accepts. Callers leave larger ones (by their LIST size) on the server.
pub const MAX_MESSAGE_BYTES: u64 = 64 * 1024 * 1024;

pub type Connection = Pop3Connection<TlsStream<TcpStream>>;

pub struct Pop3Connection<S> {
    stream: BufReader<S>,
}

fn network(error: std::io::Error) -> Error {
    Error::Network(error.to_string())
}

async fn within<T>(future: impl Future<Output = std::io::Result<T>>) -> Result<T> {
    match tokio::time::timeout(NETWORK_TIMEOUT, future).await {
        Ok(result) => result.map_err(network),
        Err(_) => Err(Error::Network("timed out".into())),
    }
}

/// Opens a TLS session and logs in.
pub async fn connect(
    endpoint: &ServerEndpoint,
    username: &str,
    password: &str,
) -> Result<Connection> {
    let tcp = within(TcpStream::connect((endpoint.host.as_str(), endpoint.port))).await?;
    tcp.set_nodelay(true).map_err(network)?;
    let starttls = endpoint.security == Security::StartTls;
    let tcp = if starttls {
        let mut plain = Pop3Connection::new(tcp);
        plain.status().await?;
        match plain.command("STLS").await {
            Err(Error::Server(message)) => {
                return Err(Error::Server(format!("STLS refused: {message}")));
            }
            other => other?,
        };
        // Anything sent before the handshake would be read as if it came over TLS.
        if !plain.stream.buffer().is_empty() {
            return Err(Error::Server("unexpected data before TLS".into()));
        }
        plain.stream.into_inner()
    } else {
        tcp
    };
    let server_name = ServerName::try_from(endpoint.host.clone())
        .map_err(|error| Error::InvalidInput(error.to_string()))?;
    let tls = within(proto_imap::tls_connector().connect(server_name, tcp)).await?;
    let mut connection = Pop3Connection::new(tls);
    if !starttls {
        connection.status().await?;
    }
    connection.login(username, password).await?;
    Ok(connection)
}

impl<S: AsyncRead + AsyncWrite + Unpin> Pop3Connection<S> {
    fn new(stream: S) -> Self {
        Pop3Connection {
            stream: BufReader::new(stream),
        }
    }

    /// One line without its line ending; longer than `limit` is an error.
    async fn read_line(&mut self, limit: usize) -> Result<Vec<u8>> {
        let mut line = Vec::new();
        let reader = (&mut self.stream).take((limit as u64).saturating_add(2));
        within(async move {
            let mut reader = reader;
            reader.read_until(b'\n', &mut line).await.map(|_| line)
        })
        .await
        .and_then(|mut line| {
            if !line.ends_with(b"\n") {
                return Err(if line.len() > limit {
                    Error::Server("POP3 response too large".into())
                } else {
                    Error::Network("connection closed".into())
                });
            }
            line.pop();
            if line.ends_with(b"\r") {
                line.pop();
            }
            if line.len() > limit {
                return Err(Error::Server("POP3 response too large".into()));
            }
            Ok(line)
        })
    }

    /// The text after `+OK`; `-ERR` is a server error carrying the server's text.
    async fn status(&mut self) -> Result<String> {
        let line = String::from_utf8_lossy(&self.read_line(MAX_LINE).await?).into_owned();
        if let Some(text) = line.strip_prefix("+OK") {
            return Ok(text.trim().to_owned());
        }
        let text = line.strip_prefix("-ERR").unwrap_or(&line).trim();
        Err(Error::Server(text.chars().take(300).collect()))
    }

    async fn send(&mut self, line: &str) -> Result<()> {
        let stream = self.stream.get_mut();
        within(async move {
            stream.write_all(format!("{line}\r\n").as_bytes()).await?;
            stream.flush().await
        })
        .await
    }

    async fn command(&mut self, line: &str) -> Result<String> {
        self.send(line).await?;
        self.status().await
    }

    /// The lines of a multi-line response, dot-unstuffed, each ending with CRLF.
    async fn multiline(&mut self, limit: u64) -> Result<Vec<u8>> {
        let mut body = Vec::new();
        loop {
            let remaining = limit.saturating_sub(body.len() as u64);
            let line = self
                .read_line(remaining.min(usize::MAX as u64) as usize)
                .await?;
            if line == b"." {
                return Ok(body);
            }
            body.extend_from_slice(line.strip_prefix(b".").unwrap_or(&line));
            body.extend_from_slice(b"\r\n");
        }
    }

    async fn login(&mut self, username: &str, password: &str) -> Result<()> {
        if username.is_empty()
            || [username, password]
                .iter()
                .any(|value| value.contains(['\r', '\n']))
        {
            return Err(Error::InvalidInput("invalid username or password".into()));
        }
        let sasl_plain = match self.command("CAPA").await {
            Ok(_) => String::from_utf8_lossy(&self.multiline(MAX_LISTING).await?)
                .lines()
                .any(|line| {
                    let mut words = line.split_whitespace();
                    words
                        .next()
                        .is_some_and(|word| word.eq_ignore_ascii_case("SASL"))
                        && words.any(|word| word.eq_ignore_ascii_case("PLAIN"))
                }),
            Err(Error::Server(_)) => false,
            Err(error) => return Err(error),
        };
        let result = if sasl_plain {
            self.send("AUTH PLAIN").await?;
            let line = self.read_line(MAX_LINE).await?;
            if !line.starts_with(b"+ ") && line != b"+" {
                return Err(auth_error(String::from_utf8_lossy(&line).into_owned()));
            }
            let credentials = base64::engine::general_purpose::STANDARD
                .encode(format!("\0{username}\0{password}"));
            self.command(&credentials).await
        } else {
            match self.command(&format!("USER {username}")).await {
                Ok(_) => self.command(&format!("PASS {password}")).await,
                error => error,
            }
        };
        match result {
            Ok(_) => Ok(()),
            Err(Error::Server(message)) => Err(auth_error(message)),
            Err(error) => Err(error),
        }
    }

    /// Message number and unique id of every message.
    pub async fn uidl(&mut self) -> Result<Vec<(u32, String)>> {
        self.command("UIDL").await?;
        listing(&self.multiline(MAX_LISTING).await?)
            .map(|(number, uid)| Some((number, uid.filter(|uid| uid.len() <= 70)?.to_owned())))
            .collect::<Option<_>>()
            .ok_or_else(|| Error::Server("unreadable UIDL response".into()))
    }

    /// Message number and size in bytes of every message.
    pub async fn list(&mut self) -> Result<Vec<(u32, u64)>> {
        self.command("LIST").await?;
        listing(&self.multiline(MAX_LISTING).await?)
            .map(|(number, size)| Some((number, size?.parse().ok()?)))
            .collect::<Option<_>>()
            .ok_or_else(|| Error::Server("unreadable LIST response".into()))
    }

    pub async fn retr(&mut self, number: u32) -> Result<Vec<u8>> {
        self.command(&format!("RETR {number}")).await?;
        self.multiline(MAX_MESSAGE_BYTES).await
    }

    /// Marks the message for deletion; the server only deletes it at `quit`.
    pub async fn dele(&mut self, number: u32) -> Result<()> {
        self.command(&format!("DELE {number}")).await.map(drop)
    }

    /// Ends the session, which deletes the messages marked with `dele`.
    pub async fn quit(mut self) -> Result<()> {
        self.command("QUIT").await.map(drop)
    }
}

/// `[IN-USE]` (mailbox locked by another client) and `[SYS/...]` (RFC 3206) are not a wrong password.
fn auth_error(message: String) -> Error {
    let upper = message.to_ascii_uppercase();
    if upper.contains("[IN-USE]") || upper.contains("[SYS/") {
        Error::Server(message)
    } else {
        Error::Auth
    }
}

/// `number value` lines; `None` for an unreadable line.
fn listing(body: &[u8]) -> impl Iterator<Item = (u32, Option<&str>)> + '_ {
    std::str::from_utf8(body)
        .unwrap_or_default()
        .lines()
        .map(|line| {
            let mut words = line.split_whitespace();
            let number = words.next().and_then(|word| word.parse().ok()).unwrap_or(0);
            (number, words.next().filter(|_| number > 0))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::DuplexStream;

    /// A fake server that sends `greeting`, then for each step checks the client's line and sends
    /// the reply. Returns the lines the client sent.
    fn scripted(
        greeting: &'static str,
        steps: &'static [(&'static str, &'static str)],
    ) -> (
        Pop3Connection<DuplexStream>,
        tokio::task::JoinHandle<Vec<String>>,
    ) {
        let (client, server) = tokio::io::duplex(1 << 16);
        let server = tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(server);
            let mut read = BufReader::new(read);
            write.write_all(greeting.as_bytes()).await.unwrap();
            let mut received = Vec::new();
            for (expected, reply) in steps {
                let mut line = String::new();
                read.read_line(&mut line).await.unwrap();
                assert_eq!(line.trim_end(), *expected);
                received.push(line);
                write.write_all(reply.as_bytes()).await.unwrap();
            }
            received
        });
        (Pop3Connection::new(client), server)
    }

    #[tokio::test]
    async fn logs_in_lists_retrieves_deletes_and_quits() {
        let (mut connection, server) = scripted(
            "+OK ready\r\n",
            &[
                ("CAPA", "+OK\r\nUSER\r\nUIDL\r\n.\r\n"),
                ("USER alice", "+OK\r\n"),
                ("PASS secret", "+OK logged in\r\n"),
                ("UIDL", "+OK\r\n1 abc\r\n2 def\r\n.\r\n"),
                ("LIST", "+OK 2 messages\r\n1 120\r\n2 300\r\n.\r\n"),
                ("RETR 2", "+OK\r\nSubject: hi\r\n\r\n..dot\r\nline\n.\r\n"),
                ("DELE 2", "+OK\r\n"),
                ("QUIT", "+OK bye\r\n"),
            ],
        );
        connection.status().await.unwrap();
        connection.login("alice", "secret").await.unwrap();
        assert_eq!(
            connection.uidl().await.unwrap(),
            vec![(1, "abc".into()), (2, "def".into())]
        );
        assert_eq!(connection.list().await.unwrap(), vec![(1, 120), (2, 300)]);
        assert_eq!(
            connection.retr(2).await.unwrap(),
            b"Subject: hi\r\n\r\n.dot\r\nline\r\n"
        );
        connection.dele(2).await.unwrap();
        connection.quit().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn uses_auth_plain_when_advertised() {
        let (mut connection, server) = scripted(
            "+OK ready\r\n",
            &[
                ("CAPA", "+OK\r\nSASL PLAIN LOGIN\r\n.\r\n"),
                ("AUTH PLAIN", "+ \r\n"),
                ("AGFsaWNlAHPDqWNyZXQ=", "+OK\r\n"),
            ],
        );
        connection.status().await.unwrap();
        connection.login("alice", "sécret").await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_refused_password_is_an_auth_error_but_a_locked_mailbox_is_not() {
        let (mut connection, _server) = scripted(
            "+OK\r\n",
            &[
                ("CAPA", "-ERR\r\n"),
                ("USER bob", "+OK\r\n"),
                ("PASS x", "-ERR [AUTH] no\r\n"),
            ],
        );
        connection.status().await.unwrap();
        assert!(matches!(
            connection.login("bob", "x").await,
            Err(Error::Auth)
        ));

        let (mut connection, _server) = scripted(
            "+OK\r\n",
            &[
                ("CAPA", "-ERR\r\n"),
                ("USER bob", "+OK\r\n"),
                ("PASS x", "-ERR [IN-USE] locked\r\n"),
            ],
        );
        connection.status().await.unwrap();
        assert!(matches!(
            connection.login("bob", "x").await,
            Err(Error::Server(_))
        ));
    }

    #[tokio::test]
    async fn credentials_cannot_inject_commands() {
        let (mut connection, _server) = scripted("+OK\r\n", &[]);
        let result = connection.login("bob\r\nDELE 1", "x").await;
        assert!(matches!(result, Err(Error::InvalidInput(_))));
    }

    #[tokio::test]
    async fn a_response_over_the_limit_is_refused() {
        let (mut connection, _server) = scripted("0123456789\r\n0123456789\r\n.\r\n", &[]);
        assert!(matches!(
            connection.multiline(15).await,
            Err(Error::Server(_))
        ));
    }

    #[tokio::test]
    async fn a_connection_cut_mid_message_is_a_network_error() {
        let (mut connection, server) = scripted("line\r\npartial", &[]);
        server.await.unwrap();
        assert!(matches!(
            connection.multiline(1000).await,
            Err(Error::Network(_))
        ));
    }
}
