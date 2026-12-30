//! The WebSocket that a program on a server opens to the hub: where it may go, its limits and its retries.
//! What the messages mean is up to the caller.
mod http;

pub use http::{answer, Answer};
use rustls::{pki_types::ServerName, ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use std::{
    io::{self, ErrorKind, Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpStream, ToSocketAddrs},
    sync::Arc,
    thread::sleep,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
pub use tungstenite::Message;
use tungstenite::{
    client::{client_with_config, IntoClientRequest},
    http::{HeaderValue, Uri},
    protocol::WebSocketConfig,
    Error, HandshakeError, WebSocket,
};

const IO_TIMEOUT: Duration = Duration::from_secs(10);
/// The hub pings every 20 seconds.
pub const SILENCE: Duration = Duration::from_secs(60);
/// After an answer that trying again soon would not change.
pub const REFUSED_RETRY: Duration = Duration::from_secs(300);
const FIRST_RETRY: Duration = Duration::from_secs(2);
const MAX_RETRY: Duration = Duration::from_secs(60);

pub trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}
pub type Socket = WebSocket<Box<dyn Stream>>;

/// One WebSocket address of the hub and how much it may send there.
pub struct Door {
    pub path: &'static str,
    pub user_agent: &'static str,
    pub max_message: usize,
    pub max_bytes_per_minute: usize,
}

/// Ends a connection that receives too much. Counting messages is not enough: a message can consist of
/// endless empty fragments, and the WebSocket library waits for its end without returning.
struct Metered {
    tcp: TcpStream,
    since: Instant,
    bytes: usize,
    max: usize,
}

impl Read for Metered {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.tcp.read(buf)?;
        if self.since.elapsed() > Duration::from_secs(60) {
            (self.since, self.bytes) = (Instant::now(), 0);
        }
        self.bytes += n;
        if self.bytes > self.max { Err(ErrorKind::QuotaExceeded.into()) } else { Ok(n) }
    }
}

impl Write for Metered {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.tcp.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.tcp.flush()
    }
}

#[derive(Debug, PartialEq)]
pub enum End {
    /// The network or a restart of the hub.
    Lost(String),
    /// Trying again soon would not help.
    Refused(String),
}

pub fn lost(e: impl ToString) -> End {
    End::Lost(e.to_string())
}

/// Uses the HTTP client's own URL parser, so the host checked here is the host it connects to.
pub fn check_hub(url: &str, allow_http: bool) -> Result<String, String> {
    if url.is_empty() {
        return Err("TEMUKU_HUB is missing. Set it to the hub address, like https://temuku.example.com".into());
    }
    let invalid = || "TEMUKU_HUB is not a valid address. Use one like https://temuku.example.com".to_string();
    let uri: Uri = url.parse().map_err(|_| invalid())?;
    let host = uri.host().filter(|h| !h.is_empty()).ok_or_else(invalid)?;
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let loopback = host.eq_ignore_ascii_case("localhost") || bare.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    match uri.scheme_str() {
        Some("https") => {}
        Some("http") if loopback || allow_http => {}
        Some("http") => {
            return Err("TEMUKU_HUB must start with https://, or the token can be read on the network. \
                        Set TEMUKU_ALLOW_HTTP=1 to accept that on a private network."
                .into())
        }
        _ => return Err(invalid()),
    }
    Ok(url.trim_end_matches('/').to_string())
}

/// Connects again and again and lets `follow` run each connection until it ends. `name` starts the log lines.
pub fn stay(hub: &str, token: &str, door: &Door, name: &str, mut follow: impl FnMut(&mut Socket, &TcpStream) -> End) -> ! {
    let mut wait = FIRST_RETRY;
    let mut last = String::new();
    loop {
        let opened = Instant::now();
        let end = match connect(hub, token, door) {
            Ok((mut ws, tcp)) => {
                if !last.is_empty() {
                    eprintln!("{name} is back");
                    last.clear();
                }
                follow(&mut ws, &tcp)
            }
            Err(end) => end,
        };
        // Only a connection that held counts as a success: two programs with one token keep ending each other's.
        if opened.elapsed() > SILENCE {
            wait = FIRST_RETRY;
        }
        let (why, pause) = match end {
            End::Lost(why) => (why, wait),
            End::Refused(why) => (why, REFUSED_RETRY),
        };
        if why != last {
            eprintln!("{name} closed: {why}");
            last = why;
        }
        // Spread out, so that a hub that restarts is not met by everybody at once.
        let spread = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.subsec_millis());
        sleep(pause + pause * spread / 1000);
        wait = (wait * 2).min(MAX_RETRY);
    }
}

/// `hub` comes from `check_hub`. The second part is the socket below the first, for its read timeout.
pub fn connect(hub: &str, token: &str, door: &Door) -> Result<(Socket, TcpStream), End> {
    let (scheme, rest) = hub.split_once("://").unwrap_or_default();
    let https = !scheme.eq_ignore_ascii_case("http");
    let uri: Uri = format!("{}://{rest}{}", if https { "wss" } else { "ws" }, door.path).parse().map_err(lost)?;
    let host = uri.host().unwrap_or_default().trim_matches(['[', ']']).to_string();
    let port = uri.port_u16().unwrap_or(if https { 443 } else { 80 });
    let tcp = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(lost)?
        .find_map(|a| TcpStream::connect_timeout(&a, IO_TIMEOUT).ok())
        .ok_or_else(|| lost("cannot reach the hub"))?;
    tcp.set_read_timeout(Some(IO_TIMEOUT)).map_err(lost)?;
    tcp.set_write_timeout(Some(IO_TIMEOUT)).map_err(lost)?;
    tcp.set_nodelay(true).map_err(lost)?;
    let plain = Metered { tcp: tcp.try_clone().map_err(lost)?, since: Instant::now(), bytes: 0, max: door.max_bytes_per_minute };
    let stream: Box<dyn Stream> = if https { Box::new(tls(host, plain)?) } else { Box::new(plain) };

    let mut request = uri.into_client_request().map_err(lost)?;
    let mut auth = HeaderValue::from_str(&format!("Bearer {token}")).map_err(lost)?;
    auth.set_sensitive(true);
    request.headers_mut().insert("Authorization", auth);
    request.headers_mut().insert("User-Agent", HeaderValue::from_static(door.user_agent));
    let limits = WebSocketConfig::default()
        .read_buffer_size(4096)
        .write_buffer_size(0)
        .max_message_size(Some(door.max_message))
        .max_frame_size(Some(door.max_message));
    // Redirects are not followed, so the token goes to this one host only.
    match client_with_config(request, stream, Some(limits)) {
        Ok((ws, _)) => Ok((ws, tcp)),
        Err(HandshakeError::Failure(Error::Http(answer))) => match answer.status().as_u16() {
            // Not 404: a proxy answers that while the hub restarts.
            code @ (401 | 403 | 426) => Err(End::Refused(format!("the hub answered {code}"))),
            code => Err(lost(format!("the hub answered {code}"))),
        },
        Err(HandshakeError::Failure(e)) => Err(lost(e)),
        Err(HandshakeError::Interrupted(_)) => Err(lost("the hub did not answer in time")),
    }
}

/// Where clouds answer a machine with its credentials or settings, besides the link-local 169.254.169.254: Alibaba,
/// Azure, Oracle, AWS, Google and Scaleway.
const METADATA: [IpAddr; 6] = [
    IpAddr::V4(Ipv4Addr::new(100, 100, 100, 200)),
    IpAddr::V4(Ipv4Addr::new(168, 63, 129, 16)),
    IpAddr::V4(Ipv4Addr::new(192, 0, 0, 192)),
    IpAddr::V6(Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254)),
    IpAddr::V6(Ipv6Addr::new(0xfd20, 0xce, 0, 0, 0, 0, 0, 0x254)),
    IpAddr::V6(Ipv6Addr::new(0xfd00, 0x42, 0, 0, 0, 0, 0, 0x42)),
];

/// An address that Temuku never calls, whatever an admin saved: link-local ones and the metadata services of clouds.
/// Private and loopback addresses are fine, because receivers that somebody hosts beside the hub have them.
pub fn forbidden(ip: IpAddr) -> bool {
    let ip = match ip.to_canonical() {
        // An IPv4 address behind NAT64.
        IpAddr::V6(v6) if v6.segments()[..6] == [0x64, 0xff9b, 0, 0, 0, 0] => IpAddr::V4(Ipv4Addr::from(u128::from(v6) as u32)),
        ip => ip,
    };
    METADATA.contains(&ip)
        || match ip {
            IpAddr::V4(v4) => v4.is_link_local(),
            IpAddr::V6(v6) => v6.is_unicast_link_local(),
        }
}

/// TLS to port 443 of `host`, which must not lead to a `forbidden` address and must show a certificate for that name from the same public roots as the hub: for a
/// program that sends a secret to one known host. `timeout` holds for each read and write.
pub fn https(host: &str, timeout: Duration) -> io::Result<StreamOwned<ClientConnection, TcpStream>> {
    let found: Vec<_> = (host, 443).to_socket_addrs()?.collect();
    if found.iter().any(|a| forbidden(a.ip())) {
        return Err(io::Error::other(format!("{host} leads to a link-local or cloud metadata address, which Temuku never calls")));
    }
    let tcp = found
        .into_iter()
        .find_map(|a| TcpStream::connect_timeout(&a, IO_TIMEOUT).ok())
        .ok_or_else(|| io::Error::other(format!("cannot reach {host}")))?;
    tcp.set_read_timeout(Some(timeout))?;
    tcp.set_write_timeout(Some(timeout))?;
    tls(host.to_string(), tcp).map_err(|(End::Lost(e) | End::Refused(e))| io::Error::other(e))
}

/// The same public roots as the https reports.
fn tls<S: Read + Write>(host: String, tcp: S) -> Result<StreamOwned<ClientConnection, S>, End> {
    let roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    let config = ClientConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(lost)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = ServerName::try_from(host).map_err(lost)?;
    Ok(StreamOwned::new(ClientConnection::new(Arc::new(config), name).map_err(lost)?, tcp))
}

/// The next message, or None when none came within `wait`.
pub fn read(ws: &mut Socket, tcp: &TcpStream, wait: Duration) -> Result<Option<Message>, End> {
    // A timeout of zero is not allowed.
    tcp.set_read_timeout(Some(wait.max(Duration::from_millis(1)))).map_err(lost)?;
    match ws.read() {
        Ok(Message::Close(_)) | Err(Error::ConnectionClosed) => Err(lost("the hub closed it")),
        Ok(message) => Ok(Some(message)),
        Err(Error::Io(e)) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => Ok(None),
        Err(Error::Io(e)) if e.kind() == ErrorKind::QuotaExceeded => Err(too_much()),
        Err(Error::Capacity(_)) => Err(too_much()),
        Err(e) => Err(lost(e)),
    }
}

pub fn too_much() -> End {
    End::Refused("the hub sent more than it may".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{net::TcpListener, thread};

    #[test]
    fn https_rule() {
        for ok in ["https://temuku.example.com", "http://localhost:8090", "http://127.0.0.1:8090", "http://[::1]:8090"] {
            assert_eq!(check_hub(ok, false).as_deref(), Ok(ok));
        }
        assert_eq!(check_hub("https://r.example.com/", false).as_deref(), Ok("https://r.example.com"));
        for bad in [
            "",
            "temuku.example.com",
            "ftp://localhost",
            "http://temuku.example.com",
            "http://127.0.0.1.example.com",
            "http://127.0.0.1@example.com",
            "http://localhost.example.com",
        ] {
            assert!(check_hub(bad, false).is_err(), "{bad}");
        }
        assert!(check_hub("http://10.0.0.5:8090", true).is_ok());
        assert!(check_hub("ftp://10.0.0.5", true).is_err());
    }

    #[test]
    fn https_never_calls_a_metadata_address() {
        // An address resolves to itself, so nothing is asked of DNS.
        for host in ["169.254.169.254", "100.100.100.200", "fd00:ec2::254", "::ffff:169.254.169.254"] {
            assert!(https(host, IO_TIMEOUT).err().unwrap().to_string().contains("which Temuku never calls"), "{host}");
        }
    }

    #[test]
    fn redirects_and_refusals() {
        for (answer, refused) in [("302 Found\r\nLocation: http://127.0.0.1:9/", false), ("401 Unauthorized", true), ("404 Not Found", false), ("503 Busy", false)] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let hub = thread::spawn(move || {
                let mut s = listener.accept().unwrap().0;
                let n = s.read(&mut [0; 4096]).unwrap();
                write!(s, "HTTP/1.1 {answer}\r\nContent-Length: 0\r\n\r\n").unwrap();
                n
            });
            let door = Door { path: "/x", user_agent: "test", max_message: 1024, max_bytes_per_minute: 4096 };
            let end = connect(&url, "tmk_test", &door).err().unwrap();
            assert_eq!(matches!(end, End::Refused(_)), refused, "{end:?}");
            assert!(hub.join().unwrap() > 0);
        }
    }
}
