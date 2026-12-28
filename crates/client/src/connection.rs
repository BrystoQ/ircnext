//! Transport: TCP/TLS connection setup and splitting into lines.

use std::io;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::crypto::{self, CryptoProvider};
use tokio_rustls::rustls::client::WantsClientCert;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use tokio_rustls::rustls::{
    ClientConfig, ConfigBuilder, DigitallySignedStruct, RootCertStore, SignatureScheme,
};

use ircnext_proto::Message;

use crate::config::{Config, Secret};
use crate::socks;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum length allowed for a received line (tags included).
const MAX_LINE_BYTES: usize = 8191 + 512;

/// Bidirectional byte stream (plain TCP or TLS).
pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// Server certificate of a TLS connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerCertificate {
    /// SHA-256 of the certificate, in lowercase hexadecimal.
    pub fingerprint: String,
    /// Checked against the usual certificate authorities.
    pub verified: bool,
}

/// SHA-256 fingerprint as `ab:cd:…`, for display.
pub fn format_fingerprint(fingerprint: &str) -> String {
    fingerprint.as_bytes().chunks(2).map(|pair| std::str::from_utf8(pair).unwrap_or_default()).collect::<Vec<_>>().join(":")
}

fn fingerprint(cert: &CertificateDer<'_>) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(cert.as_ref()).iter().fold(String::with_capacity(64), |mut hex, byte| {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
        hex
    })
}

/// Opens the connection described by `config`: through its SOCKS5 proxy if
/// any, encrypted if `tls` is set, presenting its client certificate if any.
/// Returns the server certificate of a TLS connection.
pub async fn open(config: &Config) -> io::Result<(Box<dyn Stream>, Option<PeerCertificate>)> {
    let host = config.host.as_str();
    let connecting = async {
        let Some(proxy) = &config.proxy else {
            return TcpStream::connect((host, config.port)).await;
        };
        let mut tcp = TcpStream::connect((proxy.host.as_str(), proxy.port)).await?;
        let credentials = proxy.username.as_deref().map(|username| {
            (username, proxy.password.as_ref().map_or("", Secret::expose))
        });
        socks::connect(&mut tcp, host, config.port, credentials).await?;
        Ok(tcp)
    };
    let tcp = tokio::time::timeout(CONNECT_TIMEOUT, connecting)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "connection timed out"))??;
    tcp.set_nodelay(true)?;

    if !config.tls {
        return Ok((Box::new(tcp), None));
    }

    let server_name = ServerName::try_from(host.to_owned())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    // Unverified: any certificate the first time, then only the pinned one.
    let pin = config.accept_invalid_certs.then(|| config.pinned_cert.clone().unwrap_or_default());
    let tls_config = match &config.client_cert {
        Some(path) => {
            let (chain, key) = load_identity(path)?;
            let config = builder(pin.as_deref())
                .with_client_auth_cert(chain, key)
                .map_err(|error| invalid_certificate(path, error))?;
            Arc::new(config)
        }
        None => tls_config(pin.as_deref()),
    };
    let connector = TlsConnector::from(tls_config);
    let stream = tokio::time::timeout(CONNECT_TIMEOUT, connector.connect(server_name, tcp))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "TLS handshake timed out"))??;
    let peer = stream.get_ref().1.peer_certificates().and_then(<[_]>::first).map(|cert| PeerCertificate {
        fingerprint: fingerprint(cert),
        verified: pin.is_none(),
    });
    Ok((Box::new(stream), peer))
}

fn provider() -> Arc<CryptoProvider> {
    Arc::new(crypto::aws_lc_rs::default_provider())
}

/// TLS configuration without a client certificate. The verified one is
/// shared by connections.
fn tls_config(pin: Option<&str>) -> Arc<ClientConfig> {
    static VERIFIED: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    match pin {
        Some(_) => Arc::new(builder(pin).with_no_client_auth()),
        None => VERIFIED.get_or_init(|| Arc::new(builder(None).with_no_client_auth())).clone(),
    }
}

/// TLS configuration up to the choice of the client certificate. `pin`:
/// certificate authorities not checked; only this fingerprint accepted, or
/// any if empty.
fn builder(pin: Option<&str>) -> ConfigBuilder<ClientConfig, WantsClientCert> {
    let builder = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .expect("the aws-lc-rs provider supports the default versions");
    if let Some(pin) = pin {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(PinnedCertificate { pin: pin.to_ascii_lowercase(), provider: provider() }))
    } else {
        builder.with_root_certificates(RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        })
    }
}

/// Reads a PEM file holding the certificate chain and the private key.
pub fn load_identity(
    path: &Path,
) -> io::Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    let pem = std::fs::read(path).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("unreadable client certificate {}: {error}", path.display()),
        )
    })?;
    let chain = CertificateDer::pem_slice_iter(&pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| invalid_certificate(path, error))?;
    if chain.is_empty() {
        return Err(invalid_certificate(path, "no certificate"));
    }
    let key = PrivateKeyDer::from_pem_slice(&pem)
        .map_err(|_| invalid_certificate(path, "no private key"))?;
    Ok((chain, key))
}

fn invalid_certificate(path: &Path, error: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("invalid client certificate {}: {error}", path.display()),
    )
}

/// Verifier for unverified certificates: any one the first time (trust on
/// first use), then only the pinned one; handshake signatures are still
/// checked. Only used when explicitly requested.
#[derive(Debug)]
struct PinnedCertificate {
    /// Expected fingerprint; empty: not pinned yet.
    pin: String,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinnedCertificate {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, tokio_rustls::rustls::Error> {
        let received = fingerprint(end_entity);
        if self.pin.is_empty() || self.pin == received {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(tokio_rustls::rustls::Error::General(format!(
                "the server certificate changed (SHA-256 {}); forget the trusted certificate in the network settings if this is expected",
                format_fingerprint(&received)
            )))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, tokio_rustls::rustls::Error> {
        crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, tokio_rustls::rustls::Error> {
        crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

/// IRC line reader.
///
/// [`LineReader::next_line`] can be cancelled without losing data (usable in
/// `tokio::select!`): the bytes already read stay in the internal buffer.
#[derive(Debug)]
pub struct LineReader<R> {
    inner: R,
    buffer: Vec<u8>,
}

impl<R: AsyncRead + Unpin> LineReader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            buffer: Vec::with_capacity(1024),
        }
    }

    /// Next line, without `\r\n`, or `None` if the connection is closed.
    pub async fn next_line(&mut self) -> io::Result<Option<String>> {
        loop {
            if let Some(end) = self.buffer.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.buffer.drain(..=end).collect();
                return Ok(Some(decode(&line)));
            }
            if self.buffer.len() > MAX_LINE_BYTES {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "line too long"));
            }
            let mut chunk = [0; 4096];
            let read = self.inner.read(&mut chunk).await?;
            if read == 0 {
                return Ok(None);
            }
            self.buffer.extend_from_slice(&chunk[..read]);
        }
    }
}

/// Decodes a line as UTF-8, falling back to Latin-1 for old clients.
fn decode(line: &[u8]) -> String {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    match std::str::from_utf8(line) {
        Ok(text) => text.to_owned(),
        Err(_) => line.iter().map(|&byte| char::from(byte)).collect(),
    }
}

/// Writes a message followed by `\r\n`.
pub async fn write_message<W: AsyncWrite + Unpin>(writer: &mut W, message: &Message) -> io::Result<()> {
    let line = format!("{message}\r\n");
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity_file(name: &str, content: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("ircnext-{}-{name}.pem", std::process::id()));
        std::fs::write(&path, content).unwrap();
        path
    }

    /// Real handshake with an Ergo server; run by hand with
    /// `cargo test -p ircnext-client -- --ignored external_on_ergo`.
    #[tokio::test]
    #[ignore = "connects to testnet.ergo.chat"]
    async fn external_on_ergo() {
        use tokio::io::{AsyncBufReadExt, BufReader};

        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(["test".to_owned()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        let path = identity_file("ergo", &format!("{}{}", cert.pem(), key.serialize_pem()));
        let config = Config {
            host: "testnet.ergo.chat".into(),
            client_cert: Some(path),
            ..Config::default()
        };
        let (stream, _) = open(&config).await.unwrap();
        let (reader, mut writer) = tokio::io::split(stream);
        let mut lines = BufReader::new(reader).lines();
        let nick = format!("test{}", std::process::id() % 100_000);
        writer
            .write_all(format!("CAP LS 302\r\nNICK {nick}\r\nUSER test 0 * :test\r\n").as_bytes())
            .await
            .unwrap();
        let mut outcome = None;
        let mut caps = String::new();
        while let Ok(Ok(Some(line))) =
            tokio::time::timeout(Duration::from_secs(20), lines.next_line()).await
        {
            let reply = if line.contains(" CAP ") && line.contains(" LS ") {
                caps.push_str(&line);
                // `CAP * LS * :...`: the list continues on the next line.
                if line.contains(" LS * ") {
                    continue;
                }
                assert!(caps.contains("EXTERNAL"), "EXTERNAL advertised: {caps}");
                "CAP REQ sasl"
            } else if line.contains(" ACK ") {
                "AUTHENTICATE EXTERNAL"
            } else if line == "AUTHENTICATE +" {
                "AUTHENTICATE +"
            } else if [" 900 ", " 903 ", " 904 "].iter().any(|code| line.contains(code)) {
                outcome = Some(line);
                break;
            } else {
                continue;
            };
            writer.write_all(format!("{reply}\r\n").as_bytes()).await.unwrap();
        }
        writer.write_all(b"QUIT\r\n").await.unwrap();
        // Certificate unknown to the server: 904 expected, but the exchange happened.
        let outcome = outcome.expect("SASL reply from the server");
        assert!(outcome.contains(" 904 ") || outcome.contains(" 903 "), "{outcome}");
    }

    /// TLS to a real server through a SOCKS5 proxy listening on
    /// 127.0.0.1:10800; run by hand with
    /// `cargo test -p ircnext-client -- --ignored tls_through_local_proxy`.
    #[tokio::test]
    #[ignore = "needs a SOCKS5 proxy on 127.0.0.1:10800"]
    async fn tls_through_local_proxy() {
        let config = Config {
            host: "testnet.ergo.chat".into(),
            proxy: Some(crate::config::Proxy { host: "127.0.0.1".into(), port: 10800, username: None, password: None }),
            ..Config::default()
        };
        let (stream, _) = open(&config).await.unwrap();
        let (reader, mut writer) = tokio::io::split(stream);
        writer.write_all(b"CAP LS 302\r\n").await.unwrap();
        let mut reader = LineReader::new(reader);
        let line = reader.next_line().await.unwrap().unwrap();
        assert!(line.contains("CAP * LS"), "{line}");
    }

    /// Real TCP connection through a local fake proxy that checks the
    /// request, then plays the IRC server.
    #[tokio::test]
    async fn opens_through_a_socks5_proxy() {
        use tokio::io::AsyncReadExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_port = listener.local_addr().unwrap().port();
        let proxy = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut greeting = [0; 4];
            socket.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting, [5, 2, 0, 2], "no auth and username/password offered");
            socket.write_all(&[5, 2]).await.unwrap();
            let mut auth = [0; 10];
            socket.read_exact(&mut auth).await.unwrap();
            assert_eq!(&auth, b"\x01\x02me\x05tor42");
            socket.write_all(&[1, 0]).await.unwrap();
            let mut request = vec![0; 7 + "irc.example.onion".len()];
            socket.read_exact(&mut request).await.unwrap();
            assert_eq!(&request[5..request.len() - 2], b"irc.example.onion", "name resolved by the proxy");
            socket.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
            socket.write_all(b":irc.example.onion NOTICE * :hello\r\n").await.unwrap();
        });

        let config = Config {
            host: "irc.example.onion".into(),
            port: 6667,
            tls: false,
            proxy: Some(crate::config::Proxy {
                host: "127.0.0.1".into(),
                port: proxy_port,
                username: Some("me".into()),
                password: Some(Secret::new("tor42")),
            }),
            ..Config::default()
        };
        let (stream, _) = open(&config).await.unwrap();
        let mut reader = LineReader::new(stream);
        assert_eq!(reader.next_line().await.unwrap().as_deref(), Some(":irc.example.onion NOTICE * :hello"));
        proxy.await.unwrap();
    }

    #[tokio::test]
    async fn pins_unverified_certificates() {
        use tokio_rustls::rustls::ServerConfig;
        use tokio_rustls::rustls::pki_types::PrivatePkcs8KeyDer;

        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(["localhost".to_owned()]).unwrap().self_signed(&key).unwrap();
        let expected = fingerprint(cert.der());
        let server_config = Arc::new(
            ServerConfig::builder_with_provider(provider())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![cert.der().clone()], PrivatePkcs8KeyDer::from(key.serialize_der()).into())
                .unwrap(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let acceptor = tokio_rustls::TlsAcceptor::from(server_config);
        tokio::spawn(async move {
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    if let Ok(mut tls) = acceptor.accept(socket).await {
                        let _ = tls.write_all(b":localhost NOTICE * :hello\r\n").await;
                        let _ = tls.flush().await;
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                });
            }
        });

        let config = |accept_invalid_certs, pinned_cert: Option<&str>| Config {
            host: "localhost".into(),
            port,
            accept_invalid_certs,
            pinned_cert: pinned_cert.map(str::to_owned),
            ..Config::default()
        };
        let (stream, peer) = open(&config(true, None)).await.unwrap();
        assert_eq!(peer, Some(PeerCertificate { fingerprint: expected.clone(), verified: false }), "trusted on first use");
        let mut reader = LineReader::new(stream);
        assert_eq!(reader.next_line().await.unwrap().as_deref(), Some(":localhost NOTICE * :hello"));

        assert!(open(&config(true, Some(&expected.to_uppercase()))).await.is_ok(), "the pinned certificate");
        let error = open(&config(true, Some(&"0".repeat(64)))).await.err().unwrap();
        assert!(error.to_string().contains("certificate changed"), "{error}");
        assert!(error.to_string().contains(&format_fingerprint(&expected)));
        assert!(open(&config(false, None)).await.is_err(), "self-signed refused when verifying");
    }

    #[test]
    fn loads_certificate_and_key_from_one_pem_file() {
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(["me".to_owned()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        let path = identity_file("ok", &format!("{}{}", cert.pem(), key.serialize_pem()));
        let (chain, _) = load_identity(&path).unwrap();
        assert_eq!(chain.len(), 1);
        builder(None)
            .with_client_auth_cert(chain, load_identity(&path).unwrap().1)
            .expect("rustls accepts the generated key");

        let without_key = identity_file("no-key", &cert.pem());
        let error = load_identity(&without_key).unwrap_err();
        assert!(error.to_string().contains("no private key"), "{error}");
        assert!(load_identity(Path::new("/nowhere/at-all.pem")).is_err());
    }

    #[tokio::test]
    async fn splits_lines_across_chunks() {
        let data: &[u8] = b"PING :a\r\nPRIV";
        let (client, mut server) = tokio::io::duplex(64);
        let mut reader = LineReader::new(client);
        server.write_all(data).await.unwrap();
        assert_eq!(reader.next_line().await.unwrap().as_deref(), Some("PING :a"));
        server.write_all(b"MSG #c :x\n").await.unwrap();
        assert_eq!(reader.next_line().await.unwrap().as_deref(), Some("PRIVMSG #c :x"));
        drop(server);
        assert_eq!(reader.next_line().await.unwrap(), None);
    }

    #[tokio::test]
    async fn rejects_oversized_lines() {
        let (client, mut server) = tokio::io::duplex(64 * 1024);
        let mut reader = LineReader::new(client);
        server.write_all(&vec![b'a'; MAX_LINE_BYTES + 10]).await.unwrap();
        let error = reader.next_line().await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn decodes_latin1_fallback() {
        assert_eq!(decode(b"caf\xe9\r\n"), "café");
        assert_eq!(decode("café\n".as_bytes()), "café");
    }
}
