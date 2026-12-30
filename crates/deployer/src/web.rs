//! One GET to a container or to the proxy on this server. Only the status is of interest.
use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{aws_lc_rs, CryptoProvider},
    pki_types::{CertificateDer, ServerName, UnixTime},
    ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned,
};
use std::{
    io::{Read, Write},
    net::{TcpStream, ToSocketAddrs},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

/// The error when nothing listens there.
pub const CLOSED: &str = "connection refused";

/// Ends the whole request in time, also when the other side sends one byte now and then.
pub struct Timed {
    pub tcp: TcpStream,
    pub end: Instant,
}

impl Timed {
    fn left(&self) -> std::io::Result<&TcpStream> {
        let left = self.end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        self.tcp.set_read_timeout(Some(left))?;
        self.tcp.set_write_timeout(Some(left))?;
        Ok(&self.tcp)
    }
}

impl Read for Timed {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.left()?.read(buf)
    }
}

impl Write for Timed {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.left()?.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// `address` is host and port. Redirects are not followed. `timeout` is for all of it but the lookup of the name.
pub fn get(address: &str, tls: bool, host: &str, path: &str, timeout: Duration) -> Result<u16, String> {
    let text = |e: std::io::Error| match e.kind() {
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => "no answer in time".to_string(),
        std::io::ErrorKind::ConnectionRefused => CLOSED.to_string(),
        _ => e.to_string(),
    };
    let mut addresses = address.to_socket_addrs().map_err(text)?;
    let end = Instant::now() + timeout;
    let mut tcp = Err("no address".to_string());
    while let (Err(_), Some(to)) = (&tcp, addresses.next()) {
        // An address that does not answer leaves time for those after it.
        let share = end.saturating_duration_since(Instant::now()) / (addresses.len() as u32 + 1);
        tcp = TcpStream::connect_timeout(&to, share.max(Duration::from_millis(1))).map_err(text);
    }
    let tcp = Timed { tcp: tcp?, end };
    if tls {
        let name = ServerName::try_from(host.to_string()).map_err(|e| e.to_string())?;
        let client = ClientConnection::new(unverified(), name).map_err(|e| e.to_string())?;
        ask(StreamOwned::new(client, tcp), host, path).map_err(text)
    } else {
        ask(tcp, host, path).map_err(text)
    }
}

/// The certificate that `domain` shows on port 443, as DER, from outside like a visitor (also through a proxy such as
/// Cloudflare). Not verified: the caller only reads when it ends and who signed it.
pub fn certificate(domain: &str, timeout: Duration) -> Result<Vec<u8>, String> {
    let end = Instant::now() + timeout;
    let to = format!("{domain}:443").to_socket_addrs().map_err(|e| e.to_string())?.next().ok_or("no address")?;
    let tcp = TcpStream::connect_timeout(&to, timeout).map_err(|e| e.to_string())?;
    let name = ServerName::try_from(domain.to_string()).map_err(|e| e.to_string())?;
    let mut s = StreamOwned::new(ClientConnection::new(unverified(), name).map_err(|e| e.to_string())?, Timed { tcp, end });
    while s.conn.is_handshaking() {
        s.conn.complete_io(&mut s.sock).map_err(|e| e.to_string())?;
    }
    s.conn.peer_certificates().and_then(|c| c.first()).map(|c| c.to_vec()).ok_or_else(|| "no certificate".into())
}

fn ask(mut s: impl Read + Write, host: &str, path: &str) -> std::io::Result<u16> {
    s.write_all(format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: temuku-deployer\r\nAccept: */*\r\nConnection: close\r\n\r\n").as_bytes())?;
    s.flush()?;
    // "HTTP/1.1 200"
    let mut head = [0; 12];
    s.read_exact(&mut head)?;
    let status = head.strip_prefix(b"HTTP/1.").and_then(|h| std::str::from_utf8(&h[2..]).ok()?.parse().ok());
    status.ok_or_else(|| std::io::Error::other("the answer is not HTTP"))
}

/// Used only to look at the proxy on this server, which may not have the certificate yet. Nothing secret is sent.
fn unverified() -> Arc<ClientConfig> {
    static CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    let make = || {
        let provider = Arc::new(aws_lc_rs::default_provider());
        let config = ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .expect("the provider knows TLS 1.2 and 1.3")
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Anyone(provider)))
            .with_no_client_auth();
        Arc::new(config)
    };
    CONFIG.get_or_init(make).clone()
}

#[derive(Debug)]
struct Anyone(Arc<CryptoProvider>);

impl ServerCertVerifier for Anyone {
    fn verify_server_cert(&self, _: &CertificateDer, _: &[CertificateDer], _: &ServerName, _: &[u8], _: UnixTime) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(&self, m: &[u8], c: &CertificateDer, d: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(m, c, d, &self.0.signature_verification_algorithms)
    }
    fn verify_tls13_signature(&self, m: &[u8], c: &CertificateDer, d: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(m, c, d, &self.0.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{net::TcpListener, thread};

    #[test]
    fn reads_the_status_only() {
        for (answer, status) in [("HTTP/1.1 418 I'm a teapot\r\n\r\n", Ok(418)), ("HTTP/1.0 200 OK\r\n\r\n", Ok(200)), ("SSH-2.0-OpenSSH\r\n", Err(())), ("", Err(()))] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap().to_string();
            let server = thread::spawn(move || {
                let mut s = listener.accept().unwrap().0;
                let n = s.read(&mut [0; 1024]).unwrap();
                s.write_all(answer.as_bytes()).unwrap();
                n
            });
            assert_eq!(get(&address, false, "a.test", "/", Duration::from_secs(5)).map_err(drop), status, "{answer:?}");
            assert!(server.join().unwrap() > 0);
        }
        assert!(get("127.0.0.1:1", false, "a.test", "/", Duration::from_secs(1)).is_err());
    }

    #[test]
    fn one_deadline_and_every_address() {
        // This name often has an IPv6 address too, where nothing listens.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("localhost:{}", listener.local_addr().unwrap().port());
        thread::spawn(move || {
            for mut s in listener.incoming().flatten() {
                for b in b"HTTP/1.1 200" {
                    thread::sleep(Duration::from_millis(200));
                    let _ = s.write_all(&[*b]);
                }
            }
        });
        let start = Instant::now();
        assert_eq!(get(&address, false, "a.test", "/", Duration::from_secs(1)), Err("no answer in time".into()));
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!(get(&address, false, "a.test", "/", Duration::from_secs(20)), Ok(200));
    }
}
