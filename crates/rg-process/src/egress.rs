//! Where an agent run's job may connect to (ADR-0001 D8, card_497ae4d54439).
//!
//! An agent does what the text in front of it says, and an instruction that
//! gets through can try to send the repository's code or the model key
//! somewhere. So the job's container gets no route out at all: it sits alone
//! on an `--internal` Docker network, with no IPv6, and its DNS goes nowhere.
//! The one thing it can reach is a proxy on that network — this module's
//! [`serve`], run in a sidecar container from the instance's own image — and
//! the proxy connects only to the hosts on the run's allowlist: the instance,
//! the model API of the bot's preset, the package registries, and what the
//! bot's profile adds.
//!
//! The isolation is the container's network namespace, not the agent's
//! process: the agent, its MCP client, git, a hook, anything else in the
//! container is held by it alike.
//!
//! What the proxy decides, it decides by name. It resolves the name itself, so
//! what the container's `/etc/hosts` or resolver say does not matter, and it
//! refuses an IP literal unless that literal is itself on the list. A request
//! that bypasses it — no proxy variables, a raw socket to an address — has no
//! route to take.
//!
//! An address is not a site, though: a CDN serves every name it hosts from the
//! same addresses and picks one by the name the request carries. So the name a
//! request was admitted for is also the one it carries — a forwarded request's
//! `Host` is set here, and a tunnel's TLS handshake has to ask for that name
//! (its SNI) in the clear ([`read_tunnel_opening`]).
//!
//! > Honestly: the allowed hosts stay channels. A model API takes whatever the
//! > agent sends it, and a registry takes a package. The allowlist takes away
//! > every *other* address.
//!
//! The DNS half of that rests on the daemon: a container that sits only on an
//! internal network asks Docker's embedded resolver, and an Engine older than
//! 25.0.5 (26.0.0 on its line, 23.0.11 on the 23 line) forwards a name it does
//! not know to the host's resolver *from the host's own namespace* when that
//! resolver is a loopback address — `127.0.0.53` of systemd-resolved, as on a
//! stock Ubuntu host (CVE-2024-29018). The query then leaves the host, and a
//! name like `<data>.attacker.test` is a channel out that no proxy sees. So
//! [`start`] refuses such a daemon with the reason ([`engine_isolates_dns`];
//! card_2ab4842f7662).
//!
//! Everything [`start`] creates carries the labels of the job's services
//! (`crate::ci_services`), so `remove_services_of` and the orphan sweep remove
//! the proxy and the network with the rest of what the job left.

use std::ffi::{OsStr, OsString};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// The name the job container reaches the proxy by.
pub const PROXY_ALIAS: &str = "plombir-egress";
/// The port the proxy listens on inside its container.
pub const PROXY_PORT: u16 = 3128;
/// What the proxy prints once it accepts connections; [`start`] waits for it.
pub const READY_LINE: &str = "plombir-git egress proxy: listening";
/// The program in the instance's image that runs [`serve`].
pub const PROXY_PROGRAM: &str = "/usr/local/bin/plombir-git-runner";
/// The subcommand of [`PROXY_PROGRAM`] that runs [`serve`].
pub const PROXY_SUBCOMMAND: &str = "egress-proxy";
/// Where the instance's image is published; the proxy image is this at the
/// version of the server that hands the job out.
pub const IMAGE_REPOSITORY: &str = "ghcr.io/nettechnologys/plombir-git";

/// The longest request head the proxy reads before it decides.
const MAX_HEAD: usize = 16 * 1024;
/// The longest TLS ClientHello a tunnel may open with.
const MAX_CLIENT_HELLO: usize = 64 * 1024;
/// The TLS record type a handshake travels in.
const TLS_HANDSHAKE: u8 = 0x16;
/// How long a client has to send its request head.
const HEAD_TIMEOUT: Duration = Duration::from_secs(30);
/// How long connecting to an allowed host may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long [`start`] waits for the proxy to say it is listening.
const READY_TIMEOUT: Duration = Duration::from_secs(60);
/// The service key the proxy container is named after.
const SERVICE_KEY: &str = "egress";

/// What a runner is told about an agent run's network: whom the proxy lets it
/// reach, and which image the proxy runs from.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EgressPolicy {
    /// [`AllowList`] entries.
    pub allow: Vec<String>,
    pub proxy_image: String,
}

/// One entry of an [`AllowList`].
#[derive(Clone, Debug, PartialEq, Eq)]
struct Rule {
    /// A host name in lower case, or an IP address as written.
    host: String,
    /// `*.example.com`: any name under `example.com`, not the name itself.
    subdomains: bool,
    /// `None`: the web ports, 443 and 80.
    port: Option<u16>,
}

/// The hosts a proxy lets a job reach, by name.
///
/// An entry is `host`, `host:port` or `*.domain[:port]`. Without a port it
/// admits 443 and 80 only. An IPv6 literal is written in brackets,
/// `[2001:db8::1]:8443`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AllowList {
    rules: Vec<Rule>,
}

impl AllowList {
    /// Parse every entry, or say which one is wrong and why.
    pub fn parse<S: AsRef<str>>(entries: &[S]) -> Result<Self, String> {
        let rules = entries
            .iter()
            .map(|entry| parse_rule(entry.as_ref()))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self { rules })
    }

    /// Whether the proxy may connect to `host:port`. `host` is what the client
    /// asked for: a name, or an IP literal, which only an entry naming that
    /// same literal admits.
    pub fn admits(&self, host: &str, port: u16) -> bool {
        let host = normalize_host(host);
        self.rules.iter().any(|rule| {
            let port_ok = match rule.port {
                Some(allowed) => allowed == port,
                None => port == 443 || port == 80,
            };
            port_ok && rule.admits_host(&host)
        })
    }

    /// Whether an entry that admits `host` names `port` itself (`host:port`),
    /// rather than letting it in as one of the web ports.
    fn names_port(&self, host: &str, port: u16) -> bool {
        let host = normalize_host(host);
        self.rules
            .iter()
            .any(|rule| rule.port == Some(port) && rule.admits_host(&host))
    }
}

impl Rule {
    /// Whether this entry admits `host`, already [`normalize_host`]d.
    fn admits_host(&self, host: &str) -> bool {
        if self.subdomains {
            host.len() > self.host.len() + 1
                && host.ends_with(&self.host)
                && host.as_bytes()[host.len() - self.host.len() - 1] == b'.'
        } else {
            host == self.host
        }
    }
}

fn normalize_host(host: &str) -> String {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    match host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        Some(inner) => inner.to_string(),
        None => host,
    }
}

fn parse_rule(entry: &str) -> Result<Rule, String> {
    let wrong = |why: &str| format!("allowlist entry '{}': {why}", entry.escape_debug());
    let entry = entry.trim();
    if entry.is_empty() {
        return Err(wrong("empty"));
    }
    if entry.contains("://") || entry.contains('/') {
        return Err(wrong("write a host, not a URL"));
    }
    let (host, port) = if let Some(rest) = entry.strip_prefix('[') {
        let (inner, after) = rest
            .split_once(']')
            .ok_or_else(|| wrong("an unclosed '['"))?;
        let port = match after {
            "" => None,
            _ => Some(
                after
                    .strip_prefix(':')
                    .ok_or_else(|| wrong("text after ']'"))?,
            ),
        };
        if inner.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(wrong("not an IPv6 address in brackets"));
        }
        (inner.to_ascii_lowercase(), port)
    } else {
        match entry.rsplit_once(':') {
            Some((host, port)) if !host.contains(':') => (host.to_ascii_lowercase(), Some(port)),
            Some(_) => return Err(wrong("write an IPv6 address in brackets")),
            None => (entry.to_ascii_lowercase(), None),
        }
    };
    let port = match port {
        None => None,
        Some(port) => Some(
            port.parse::<u16>()
                .ok()
                .filter(|port| *port != 0)
                .ok_or_else(|| wrong("the port is not 1-65535"))?,
        ),
    };
    let (host, subdomains) = match host.strip_prefix("*.") {
        Some(domain) => (domain.to_string(), true),
        None => (host, false),
    };
    let host = host.trim_end_matches('.').to_string();
    let is_ip = host.parse::<IpAddr>().is_ok();
    if is_ip && subdomains {
        return Err(wrong("'*.' goes before a domain, not an address"));
    }
    if !is_ip && !valid_name(&host) {
        return Err(wrong("not a host name"));
    }
    if subdomains && !host.contains('.') {
        return Err(wrong("'*.' needs a domain with a dot in it"));
    }
    Ok(Rule {
        host,
        subdomains,
        port,
    })
}

fn valid_name(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        })
}

// ── The proxy ─────────────────────────────────────────────────────────────

/// Accept connections on `listener` and serve each as a forward proxy held to
/// `allow`, until the process ends. Prints [`READY_LINE`] first.
pub async fn serve(listener: TcpListener, allow: AllowList) -> std::io::Result<()> {
    let allow = Arc::new(allow);
    println!("{READY_LINE} on {}", listener.local_addr()?);
    loop {
        let (stream, peer) = accept(&listener).await?;
        let allow = Arc::clone(&allow);
        tokio::spawn(async move {
            if let Err(error) = handle(stream, &allow).await {
                eprintln!("plombir-git egress proxy: {peer}: {error}");
            }
        });
    }
}

/// What the client asked for, read off its request head.
#[derive(Debug, PartialEq, Eq)]
enum Request {
    /// `CONNECT host:port`: a tunnel, for HTTPS.
    Connect { host: String, port: u16 },
    /// `GET http://host[:port]/path`: one plain HTTP request, forwarded with
    /// the path alone in its request line.
    Forward {
        host: String,
        port: u16,
        /// The head to send upstream.
        head: Vec<u8>,
    },
}

async fn handle(mut client: TcpStream, allow: &AllowList) -> std::io::Result<()> {
    let Some((head, rest)) = read_head(&mut client).await? else {
        return Ok(());
    };
    let request = match parse_request(&head) {
        Ok(request) => request,
        Err(why) => return refuse(&mut client, "400 Bad Request", &why).await,
    };
    let (host, port) = match &request {
        Request::Connect { host, port } | Request::Forward { host, port, .. } => {
            (host.clone(), *port)
        }
    };
    if !allow.admits(&host, port) {
        eprintln!("plombir-git egress proxy: refused {host}:{port}");
        return refuse(
            &mut client,
            "403 Forbidden",
            &format!("{host}:{port} is not on this agent run's network allowlist"),
        )
        .await;
    }
    let mut upstream = match connect(&host, port).await {
        Ok(upstream) => upstream,
        Err(error) => {
            return refuse(
                &mut client,
                "502 Bad Gateway",
                &format!("could not connect to {host}:{port}: {error}"),
            )
            .await
        }
    };
    match request {
        Request::Connect { .. } => {
            client
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await?;
            tunnel(client, upstream, rest, &host, allow.names_port(&host, port)).await
        }
        Request::Forward { mut head, .. } => {
            // One write, for each goes out on its own.
            head.extend_from_slice(&rest);
            upstream.write_all(&head).await?;
            tokio::io::copy_bidirectional(&mut client, &mut upstream).await?;
            Ok(())
        }
    }
}

/// Carry an admitted tunnel to `host`: what the upstream says goes to the
/// client at once, and what the client says goes upstream once its opening
/// has passed [`read_tunnel_opening`]. A refused opening closes both sides
/// without a byte of it sent on.
async fn tunnel(
    client: TcpStream,
    upstream: TcpStream,
    opening: Vec<u8>,
    host: &str,
    port_named: bool,
) -> std::io::Result<()> {
    let (mut client_read, mut client_write) = client.into_split();
    let (mut upstream_read, mut upstream_write) = upstream.into_split();
    let down = async {
        tokio::io::copy(&mut upstream_read, &mut client_write).await?;
        client_write.shutdown().await
    };
    let up = async {
        let opening = read_tunnel_opening(&mut client_read, opening, host, port_named)
            .await?
            .map_err(|why| {
                std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("refused a tunnel to {host}: {why}"),
                )
            })?;
        upstream_write.write_all(&opening).await?;
        tokio::io::copy(&mut client_read, &mut upstream_write).await?;
        upstream_write.shutdown().await
    };
    tokio::try_join!(down, up).map(|_| ())
}

/// The first bytes of a tunnel to `host`, read before any of them goes
/// upstream, starting from `opening` (what came after the `CONNECT` head), or
/// why the tunnel is closed instead.
///
/// - A tunnel that opens with TLS must ask for `host` by name (SNI), in the
///   clear: a handshake for another name would reach another site on the same
///   addresses, and one that encrypts the name (ECH, or the older ESNI) does
///   not say which. A `host` that is an IP literal is on the list as that
///   address, whatever name the handshake asks it for.
/// - On a web port, admitted by an entry without a port, a tunnel carries TLS
///   only: plain HTTP picks its site by a `Host` header this proxy does not
///   read inside a tunnel. Plain HTTP goes as a forwarded request, whose
///   `Host` the proxy sets ([`parse_request`]).
/// - On a port its entry names (`host:port`), another protocol passes as it
///   is, and the client may wait for the server to speak first.
async fn read_tunnel_opening<R: tokio::io::AsyncRead + Unpin>(
    client: &mut R,
    mut opening: Vec<u8>,
    host: &str,
    port_named: bool,
) -> std::io::Result<Result<Vec<u8>, String>> {
    let mut chunk = [0u8; 4096];
    if opening.is_empty() && port_named {
        let n = client.read(&mut chunk).await?;
        opening.extend_from_slice(&chunk[..n]);
        if n == 0 {
            return Ok(Ok(opening));
        }
    }
    let read = async {
        loop {
            if let Some(&first) = opening.first() {
                if first != TLS_HANDSHAKE {
                    return Ok(if port_named {
                        Ok(opening)
                    } else {
                        Err("a tunnel to a web port carries TLS only; \
                             send plain HTTP as a proxied http:// request"
                            .to_string())
                    });
                }
                match client_hello(&opening) {
                    Ok(Some(hello)) => return Ok(hello.asks_for(host).map(|()| opening)),
                    Ok(None) => {}
                    Err(why) => return Ok(Err(why)),
                }
            }
            if opening.len() > MAX_CLIENT_HELLO {
                return Ok(Err("the TLS ClientHello is too long".to_string()));
            }
            let n = client.read(&mut chunk).await?;
            if n == 0 {
                return Ok(Err(
                    "the client closed the tunnel before its TLS handshake".to_string()
                ));
            }
            opening.extend_from_slice(&chunk[..n]);
        }
    };
    match tokio::time::timeout(HEAD_TIMEOUT, read).await {
        Ok(result) => result,
        Err(_) => Ok(Err("no TLS handshake in time".to_string())),
    }
}

/// What the proxy reads off a TLS ClientHello.
#[derive(Debug, PartialEq, Eq)]
struct ClientHello {
    /// The `host_name` of its `server_name` extension (SNI).
    server_name: Option<String>,
    /// It carries `encrypted_client_hello` or the older `encrypted_server_name`.
    hides_name: bool,
}

impl ClientHello {
    fn asks_for(&self, host: &str) -> Result<(), String> {
        if self.hides_name {
            return Err(
                "a TLS handshake that encrypts the name it asks for is refused".to_string(),
            );
        }
        let host = normalize_host(host);
        if host.parse::<IpAddr>().is_ok() {
            return Ok(());
        }
        match &self.server_name {
            Some(name) if normalize_host(name) == host => Ok(()),
            Some(name) => Err(format!(
                "the TLS handshake asks for '{}', not {host}",
                name.escape_debug()
            )),
            None => Err(format!(
                "the TLS handshake names no host; it must ask for {host}"
            )),
        }
    }
}

/// The ClientHello a tunnel's first bytes carry, reassembled from as many TLS
/// records as it spans; `Ok(None)` while more bytes are needed.
fn client_hello(bytes: &[u8]) -> Result<Option<ClientHello>, String> {
    let mut handshake = Vec::new();
    let mut at = 0;
    loop {
        if let Some(header) = handshake.get(..4) {
            if header[0] != 1 {
                return Err("the tunnel's TLS handshake does not open with a ClientHello".into());
            }
            let length =
                usize::from(header[1]) << 16 | usize::from(header[2]) << 8 | usize::from(header[3]);
            if length > MAX_CLIENT_HELLO {
                return Err("the TLS ClientHello is too long".into());
            }
            if let Some(body) = handshake.get(4..4 + length) {
                return parse_client_hello(body).map(Some);
            }
        }
        let Some(header) = bytes.get(at..at + 5) else {
            return Ok(None);
        };
        if header[0] != TLS_HANDSHAKE || header[1] != 3 {
            return Err("the tunnel does not open with a TLS handshake".into());
        }
        let length = usize::from(u16::from_be_bytes([header[3], header[4]]));
        if length == 0 || length > 16 * 1024 {
            return Err("a malformed TLS record".into());
        }
        let Some(fragment) = bytes.get(at + 5..at + 5 + length) else {
            return Ok(None);
        };
        handshake.extend_from_slice(fragment);
        at += 5 + length;
    }
}

fn parse_client_hello(body: &[u8]) -> Result<ClientHello, String> {
    let malformed = || "a malformed TLS ClientHello".to_string();
    let mut hello = Cursor(body);
    hello.take(2 + 32).ok_or_else(malformed)?; // legacy_version, random
    hello.vector8().ok_or_else(malformed)?; // legacy_session_id
    hello.vector16().ok_or_else(malformed)?; // cipher_suites
    hello.vector8().ok_or_else(malformed)?; // legacy_compression_methods
    let mut found = ClientHello {
        server_name: None,
        hides_name: false,
    };
    if hello.0.is_empty() {
        return Ok(found);
    }
    let mut extensions = Cursor(hello.vector16().ok_or_else(malformed)?);
    let mut named = false;
    while !extensions.0.is_empty() {
        let kind = extensions.u16().ok_or_else(malformed)?;
        let data = extensions.vector16().ok_or_else(malformed)?;
        match kind {
            // server_name: one list, of one host_name. A second extension or
            // a second name is what a server reads differently from this.
            0x0000 => {
                if named {
                    return Err("a TLS ClientHello with two server_name extensions".into());
                }
                named = true;
                let mut list = Cursor(Cursor(data).vector16().ok_or_else(malformed)?);
                while !list.0.is_empty() {
                    let name_type = list.take(1).ok_or_else(malformed)?[0];
                    let name = list.vector16().ok_or_else(malformed)?;
                    if name_type != 0 || found.server_name.is_some() {
                        return Err("a TLS ClientHello asking for more than one name".into());
                    }
                    let name = std::str::from_utf8(name).map_err(|_| malformed())?;
                    found.server_name = Some(name.to_string());
                }
            }
            0xfe0d | 0xffce => found.hides_name = true,
            _ => {}
        }
    }
    Ok(found)
}

/// A reader over the length-prefixed fields of a TLS message.
struct Cursor<'a>(&'a [u8]);

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.0.len() < n {
            return None;
        }
        let (head, tail) = self.0.split_at(n);
        self.0 = tail;
        Some(head)
    }

    fn u16(&mut self) -> Option<u16> {
        self.take(2)
            .map(|bytes| u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    fn vector8(&mut self) -> Option<&'a [u8]> {
        let n = usize::from(self.take(1)?[0]);
        self.take(n)
    }

    fn vector16(&mut self) -> Option<&'a [u8]> {
        let n = usize::from(self.u16()?);
        self.take(n)
    }
}

/// Pass on what comes as it comes: whoever wrote it decided how much to write at
/// once, and TCP would hold a small write back until the one before it is
/// acknowledged.
fn send_at_once(stream: &TcpStream) {
    if let Err(error) = stream.set_nodelay(true) {
        eprintln!("plombir-git egress proxy: cannot turn off the delay of small writes: {error}");
    }
}

async fn accept(listener: &TcpListener) -> std::io::Result<(TcpStream, std::net::SocketAddr)> {
    let (stream, peer) = listener.accept().await?;
    send_at_once(&stream);
    Ok((stream, peer))
}

/// Connect to `host:port`, resolving the name here, never trusting what the
/// client's resolver said.
async fn connect(host: &str, port: u16) -> std::io::Result<TcpStream> {
    let host = normalize_host(host);
    let addresses: Vec<std::net::SocketAddr> = match host.parse::<IpAddr>() {
        Ok(ip) => vec![(ip, port).into()],
        Err(_) => tokio::net::lookup_host((host.as_str(), port))
            .await?
            .collect(),
    };
    let mut last = std::io::Error::new(std::io::ErrorKind::NotFound, "the name has no address");
    for address in addresses {
        match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(address)).await {
            Ok(Ok(stream)) => {
                send_at_once(&stream);
                return Ok(stream);
            }
            Ok(Err(error)) => last = error,
            Err(_) => last = std::io::Error::new(std::io::ErrorKind::TimedOut, "connect timed out"),
        }
    }
    Err(last)
}

/// The request head, through its blank line, and whatever the client sent
/// after it. `None` when the client closed before sending anything.
async fn read_head(client: &mut TcpStream) -> std::io::Result<Option<(Vec<u8>, Vec<u8>)>> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];
    let read = async {
        loop {
            if let Some(end) = find_head_end(&buffer) {
                let rest = buffer.split_off(end);
                return Ok(Some((buffer, rest)));
            }
            if buffer.len() > MAX_HEAD {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "request head too long",
                ));
            }
            let n = client.read(&mut chunk).await?;
            if n == 0 {
                return Ok(None);
            }
            buffer.extend_from_slice(&chunk[..n]);
        }
    };
    match tokio::time::timeout(HEAD_TIMEOUT, read).await {
        Ok(result) => result,
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "no request head in time",
        )),
    }
}

fn find_head_end(buffer: &[u8]) -> Option<usize> {
    buffer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|at| at + 4)
}

fn parse_request(head: &[u8]) -> Result<Request, String> {
    let text = std::str::from_utf8(head).map_err(|_| "the request head is not UTF-8")?;
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split(' ');
    let (Some(method), Some(target), Some(version)) = (parts.next(), parts.next(), parts.next())
    else {
        return Err("a malformed request line".into());
    };
    if !version.starts_with("HTTP/1.") {
        return Err("only HTTP/1.x is proxied".into());
    }
    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = split_authority(target, None)?;
        return Ok(Request::Connect { host, port });
    }
    let Some(after_scheme) = target.strip_prefix("http://") else {
        return Err("a forwarded request names an http:// URL; use CONNECT for https".into());
    };
    let (authority, path) = match after_scheme.find('/') {
        Some(at) => (&after_scheme[..at], &after_scheme[at..]),
        None => (after_scheme, "/"),
    };
    if authority.contains('@') {
        return Err("credentials in a proxied URL are refused".into());
    }
    let (host, port) = split_authority(authority, Some(80))?;
    let mut upstream = format!("{method} {path} {version}\r\n");
    // The site an address serves is the one `Host` names: the one this request
    // was admitted for, not whatever the client wrote there.
    if port == 80 {
        upstream.push_str(&format!("Host: {host}\r\n"));
    } else {
        upstream.push_str(&format!("Host: {host}:{port}\r\n"));
    }
    for line in lines {
        if line.is_empty() {
            break;
        }
        let name = line.split(':').next().unwrap_or_default().trim();
        // Hop-by-hop headers meant for this proxy stay here; the connection
        // closes after one request, so a second one cannot reach another
        // host through a tunnel this check never saw.
        if name.eq_ignore_ascii_case("host")
            || name.eq_ignore_ascii_case("proxy-connection")
            || name.eq_ignore_ascii_case("proxy-authorization")
            || name.eq_ignore_ascii_case("connection")
            || name.eq_ignore_ascii_case("keep-alive")
        {
            continue;
        }
        upstream.push_str(line);
        upstream.push_str("\r\n");
    }
    upstream.push_str("Connection: close\r\n\r\n");
    Ok(Request::Forward {
        host,
        port,
        head: upstream.into_bytes(),
    })
}

fn split_authority(authority: &str, default_port: Option<u16>) -> Result<(String, u16), String> {
    let malformed = || format!("'{}' is not host:port", authority.escape_debug());
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (inner, after) = rest.split_once(']').ok_or_else(malformed)?;
        (format!("[{inner}]"), after.strip_prefix(':'))
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host.to_string(), Some(port)),
            None => (authority.to_string(), None),
        }
    };
    let port = match (port, default_port) {
        (Some(port), _) => port.parse::<u16>().map_err(|_| malformed())?,
        (None, Some(port)) => port,
        (None, None) => return Err(malformed()),
    };
    if host.is_empty() || host == "[]" {
        return Err(malformed());
    }
    Ok((host, port))
}

async fn refuse(client: &mut TcpStream, status: &str, why: &str) -> std::io::Result<()> {
    let body = format!("plombir-git egress proxy: {why}\n");
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    client.write_all(response.as_bytes()).await?;
    client.shutdown().await
}

// ── The sidecar ───────────────────────────────────────────────────────────

/// The URL the job container reaches its proxy at.
pub fn proxy_url() -> String {
    format!("http://{PROXY_ALIAS}:{PROXY_PORT}")
}

/// The variables the job container is given so its tools find the proxy at
/// `url`: every spelling of `HTTP(S)_PROXY` and `ALL_PROXY`, and an empty
/// `NO_PROXY`, so nothing is meant to go around it — and nothing could.
pub fn proxy_variables(url: &str) -> Vec<(String, String)> {
    [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "http_proxy",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
    ]
    .into_iter()
    .map(|name| (name.to_string(), url.to_string()))
    .chain(
        ["NO_PROXY", "no_proxy"]
            .into_iter()
            .map(|name| (name.to_string(), String::new())),
    )
    .collect()
}

/// The proxy and its network, up. Dropped without [`StartedEgress::stop`] —
/// the job's future was dropped by a timeout or a cancellation — they are
/// removed on a thread of their own, like a job's services.
pub struct StartedEgress {
    services: crate::ci_services::StartedServices,
    proxy: String,
    program: OsString,
}

impl StartedEgress {
    /// The network the job container joins: the only one it is on.
    pub fn network(&self) -> String {
        self.services.network()
    }

    /// Why the proxy is not running any more, when it is not: what the job's
    /// log says on top of whatever the agent printed when its connections
    /// failed.
    pub async fn stopped(&self) -> Option<String> {
        let state = crate::ci_services::run_docker(
            &self.program,
            &[
                "inspect",
                "--format",
                "{{.State.Status}} {{.State.ExitCode}}",
                &self.proxy,
            ],
        )
        .await
        .ok();
        match state.as_deref().map(str::trim) {
            Some(state) if state.starts_with("running ") => None,
            Some(state) => Some(format!(
                "[plombir-git-runner] the agent run's egress proxy stopped during the job \
                 ({state}); the job had no network from then on"
            )),
            None => Some(
                "[plombir-git-runner] the agent run's egress proxy is gone; the job had no \
                 network from then on"
                    .to_string(),
            ),
        }
    }

    /// Remove the proxy and the network, and wait for it. The job's container
    /// must be gone first.
    pub async fn stop(self) {
        self.services.stop().await;
    }
}

/// Why the proxy did not start: the job fails with this log, and never runs
/// with an open network instead.
#[derive(Debug)]
pub struct EgressFailed {
    pub log: String,
}

/// Start the proxy of the job whose container will be `owner`: an
/// `--internal` network `<owner>-net` without IPv6, and a proxy container on
/// the daemon's default network, joined to that one as [`PROXY_ALIAS`], held to
/// `policy`. Returns once the proxy listens.
pub async fn start(
    program: &OsStr,
    owner: &str,
    policy: &EgressPolicy,
) -> Result<StartedEgress, EgressFailed> {
    let failed = |log: String| EgressFailed {
        log: format!("[plombir-git-runner] agent run network: {log}"),
    };
    AllowList::parse(&policy.allow).map_err(failed)?;
    crate::image_reference::validate_image_reference(&policy.proxy_image).map_err(failed)?;
    refuse_a_daemon_that_forwards_dns(program)
        .await
        .map_err(failed)?;
    let services = crate::ci_services::start_internal_network(program, owner)
        .await
        .map_err(failed)?;
    let proxy = crate::ci_services::service_container_name(owner, SERVICE_KEY);
    let started = StartedEgress {
        services,
        proxy: proxy.clone(),
        program: program.to_os_string(),
    };
    match start_proxy(program, owner, &proxy, &started.network(), policy).await {
        Ok(()) => Ok(started),
        Err(log) => {
            started.stop().await;
            Err(failed(log))
        }
    }
}

/// Whether a Docker Engine of `version` (`docker version`'s server version)
/// keeps a container that is only on an internal network from resolving
/// external names through the host: 25.0.5, 26.0.0-rc3 or newer, or 23.0.11
/// and newer on the 23 line — the releases that fixed CVE-2024-29018. The 24
/// line never got the fix.
///
/// Measured on rootful daemons with a loopback resolver on the host (the
/// shape the fix is about): 24.0.0, 24.0.9 and 25.0.0 to 25.0.4 sent the job's
/// query out of the host; 25.0.5, 26.0.0, 26.1.4, 27.5.1, 28.5.2 and 29.10.1
/// answered `SERVFAIL` without a packet leaving it. A version this cannot
/// read — another engine behind the `docker` command, a build with no number —
/// is refused: nobody has shown that it holds.
pub fn engine_isolates_dns(version: &str) -> bool {
    let version = version.trim().trim_start_matches('v');
    let (core, pre) = match version.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (version, None),
    };
    let mut numbers = core.split('.').map(str::parse::<u64>);
    let (Some(Ok(major)), Some(Ok(minor)), Some(Ok(patch)), None) = (
        numbers.next(),
        numbers.next(),
        numbers.next(),
        numbers.next(),
    ) else {
        return false;
    };
    let fixed_in = match major {
        23 => (0, 11),
        25 => (0, 5),
        26 if (minor, patch) == (0, 0) => {
            // Fixed during the 26.0.0 release candidates, in rc3.
            return match pre {
                None => true,
                Some(pre) => pre
                    .strip_prefix("rc")
                    .and_then(|n| n.parse::<u64>().ok())
                    .is_some_and(|n| n >= 3),
            };
        }
        26.. => return true,
        _ => return false,
    };
    (minor, patch) > fixed_in || ((minor, patch) == fixed_in && pre.is_none())
}

/// Refuse to put an agent run's job behind a daemon whose embedded DNS can
/// carry a query out of its internal network ([`engine_isolates_dns`]).
async fn refuse_a_daemon_that_forwards_dns(program: &OsStr) -> Result<(), String> {
    let version = crate::ci_services::run_docker(
        program,
        &["version", "--format", "{{.Server.Version}}"],
    )
    .await
    .map_err(|log| {
        format!("the Docker daemon's version could not be read, so the job did not start:\n{log}")
    })?;
    let version = version.trim();
    if engine_isolates_dns(version) {
        return Ok(());
    }
    Err(format!(
        "the Docker daemon is version {version:?}, and the job did not start. An agent run's job \
         needs Docker Engine 25.0.5 or newer (26.0.0 on its line, 23.0.11 on the 23 line): an \
         older daemon forwards the job's DNS queries to the host's resolver from the host's own \
         network (CVE-2024-29018), which is a way out that the egress proxy never sees. Upgrade \
         the daemon this runner uses."
    ))
}

/// The `docker create` arguments of the proxy container, after the image is
/// resolved to `image_id`.
fn proxy_run_args(proxy: &str, labels: &[String], image_id: &str, allow: &[String]) -> Vec<String> {
    let mut args: Vec<String> = [
        "create",
        "--pull",
        "never",
        "--name",
        proxy,
        "--network",
        "bridge",
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges",
        "--read-only",
        "--user",
        "65534:65534",
        "--memory",
        "256m",
        "--pids-limit",
        "256",
        "--cpus",
        "1",
        "--entrypoint",
        PROXY_PROGRAM,
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    args.extend(labels.iter().cloned());
    args.extend([
        "--".to_string(),
        image_id.to_string(),
        PROXY_SUBCOMMAND.to_string(),
        "--listen".to_string(),
        format!("0.0.0.0:{PROXY_PORT}"),
    ]);
    for entry in allow {
        args.extend(["--allow".to_string(), entry.clone()]);
    }
    args
}

async fn start_proxy(
    program: &OsStr,
    owner: &str,
    proxy: &str,
    network: &str,
    policy: &EgressPolicy,
) -> Result<(), String> {
    let image = crate::docker_job::resolve_image(program, &policy.proxy_image)
        .await
        .map_err(|unavailable| {
            format!(
                "the egress proxy's image {} is not available, so the job did not start:\n{}",
                policy.proxy_image, unavailable.log
            )
        })?;
    let labels = crate::ci_services::owner_labels(owner);
    let args = proxy_run_args(proxy, &labels, &image.id, &policy.allow);
    let not_started = |failed: crate::container_start::NotStarted| {
        format!("the egress proxy could not be started:\n{failed}")
    };
    let mut create = crate::ci_services::cli(program);
    create.args(&args);
    let created = crate::container_start::create(program, &mut create)
        .await
        .map_err(not_started)?;
    crate::container_start::start(program, &created.id)
        .await
        .map_err(not_started)?;
    crate::ci_services::run_docker(
        program,
        &["network", "connect", "--alias", PROXY_ALIAS, network, proxy],
    )
    .await
    .map_err(|log| format!("the egress proxy could not join the job's network:\n{log}"))?;
    let deadline = tokio::time::Instant::now() + READY_TIMEOUT;
    loop {
        let logs = crate::ci_services::docker_text(program, &["logs", proxy]).await;
        if logs.contains(READY_LINE) {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "the egress proxy did not start listening within {}s:\n{logs}",
                READY_TIMEOUT.as_secs()
            ));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// card_2ab4842f7662: the daemons measured to send a job's DNS query out
    /// of the host are refused, the ones measured not to are accepted, and so
    /// is every later release of a fixed line.
    #[test]
    fn only_a_daemon_with_the_internal_dns_fix_is_accepted() {
        for version in [
            "25.0.5",
            "25.0.6",
            "25.1.0",
            "26.0.0",
            "26.0.0-rc3",
            "26.1.4",
            "27.5.1",
            "28.3.3",
            "28.5.2",
            "29.10.1",
            "v29.10.1",
            "23.0.11",
            "23.0.15",
            "30.0.0",
            " 29.10.1\n",
        ] {
            assert!(engine_isolates_dns(version), "{version} has the fix");
        }
        for version in [
            "24.0.0",
            "24.0.9",
            "25.0.0",
            "25.0.4",
            "25.0.5-rc1",
            "26.0.0-rc2",
            "26.0.0-beta.1",
            "23.0.10",
            "20.10.24",
            "5.0.2",
            "",
            "29",
            "29.10",
            "29.x.1",
            "dev",
            "29.10.1.1",
        ] {
            assert!(!engine_isolates_dns(version), "{version} is refused");
        }
    }

    /// A daemon without the fix stops [`start`] before anything is created,
    /// and the job's log says which version and why.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_old_daemon_starts_no_network_and_says_why() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("docker");
        std::fs::write(
            &program,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {calls}\n\
                 [ \"$1\" = version ] && echo 24.0.9 && exit 0\nexit 0\n",
                calls = dir.path().join("calls").display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let policy = EgressPolicy {
            allow: vec!["api.anthropic.com".to_string()],
            proxy_image: "ghcr.io/nettechnologys/plombir-git:0.4.4".to_string(),
        };
        let failed = match start(program.as_os_str(), "job-7", &policy).await {
            Ok(_) => panic!("a 24.0.9 daemon was accepted"),
            Err(failed) => failed,
        };
        assert!(
            failed.log.contains("\"24.0.9\"") && failed.log.contains("CVE-2024-29018"),
            "{}",
            failed.log
        );
        let calls = std::fs::read_to_string(dir.path().join("calls")).unwrap();
        assert_eq!(
            calls.trim(),
            "version --format {{.Server.Version}}",
            "{calls}"
        );
    }

    #[test]
    fn an_allowlist_admits_names_ports_and_subdomains_it_names() {
        let allow = AllowList::parse(&[
            "api.anthropic.com",
            "git.example.test:3000",
            "*.npmjs.org",
            "10.0.0.5:8080",
            "[2001:db8::1]:8443",
        ])
        .unwrap();
        for (host, port) in [
            ("api.anthropic.com", 443),
            ("API.Anthropic.com.", 80),
            ("git.example.test", 3000),
            ("registry.npmjs.org", 443),
            ("10.0.0.5", 8080),
            ("[2001:db8::1]", 8443),
        ] {
            assert!(allow.admits(host, port), "{host}:{port}");
        }
        for (host, port) in [
            ("api.anthropic.com", 22),
            ("evil.api.anthropic.com", 443),
            ("api.anthropic.com.evil.test", 443),
            ("git.example.test", 443),
            ("npmjs.org", 443),
            ("evilnpmjs.org", 443),
            ("10.0.0.5", 443),
            ("10.0.0.6", 8080),
            ("93.184.216.34", 443),
            ("[2001:db8::2]", 8443),
        ] {
            assert!(!allow.admits(host, port), "{host}:{port}");
        }
    }

    #[test]
    fn a_malformed_allowlist_entry_is_refused_with_its_reason() {
        for (entry, why) in [
            ("", "empty"),
            ("https://api.anthropic.com", "not a URL"),
            ("api.anthropic.com/v1", "not a URL"),
            ("host:0", "1-65535"),
            ("host:http", "1-65535"),
            ("2001:db8::1", "brackets"),
            ("[nope]:1", "IPv6"),
            ("*.10.0.0.1", "not an address"),
            ("*.com", "dot"),
            ("bad host", "host name"),
            ("-bad.example", "host name"),
        ] {
            let error = AllowList::parse(&[entry]).expect_err(entry);
            assert!(error.contains(why), "{entry}: {error}");
        }
    }

    #[test]
    fn a_request_head_is_read_as_a_tunnel_or_one_forwarded_request() {
        assert_eq!(
            parse_request(b"CONNECT api.anthropic.com:443 HTTP/1.1\r\nHost: x\r\n\r\n").unwrap(),
            Request::Connect {
                host: "api.anthropic.com".into(),
                port: 443
            }
        );
        let Request::Forward { host, port, head } = parse_request(
            b"GET http://registry.example/pkg?q=1 HTTP/1.1\r\nHost: registry.example\r\n\
              Proxy-Connection: keep-alive\r\nConnection: keep-alive\r\nAccept: */*\r\n\r\n",
        )
        .unwrap() else {
            panic!("not forwarded");
        };
        assert_eq!((host.as_str(), port), ("registry.example", 80));
        let head = String::from_utf8(head).unwrap();
        assert_eq!(
            head,
            "GET /pkg?q=1 HTTP/1.1\r\nHost: registry.example\r\nAccept: */*\r\n\
             Connection: close\r\n\r\n"
        );
        for bad in [
            &b"CONNECT api.anthropic.com HTTP/1.1\r\n\r\n"[..],
            b"GET https://x/ HTTP/1.1\r\n\r\n",
            b"GET /local HTTP/1.1\r\n\r\n",
            b"GET http://user:pw@x/ HTTP/1.1\r\n\r\n",
            b"PRI * HTTP/2.0\r\n\r\n",
        ] {
            assert!(
                parse_request(bad).is_err(),
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn the_job_gets_the_proxy_variables_and_keeps_none_of_its_own() {
        let url = proxy_url();
        assert_eq!(url, "http://plombir-egress:3128");
        let variables = proxy_variables(&url);
        for name in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "ALL_PROXY"] {
            assert!(
                variables.contains(&(name.to_string(), url.clone())),
                "{name}"
            );
        }
        assert!(variables.contains(&("NO_PROXY".to_string(), String::new())));
        // A job's own proxy variable never reaches the container, so the
        // runner's are the only ones it has.
        for name in ["HTTPS_PROXY", "https_proxy", "NO_PROXY", "all_proxy"] {
            assert!(!crate::job_environment::reaches_container(name), "{name}");
        }
    }

    #[test]
    fn the_proxy_container_is_confined_and_named_by_its_image_id() {
        let args = proxy_run_args(
            "job-svc-egress",
            &["--label".to_string(), "k=v".to_string()],
            "sha256:abc",
            &["api.anthropic.com".to_string()],
        );
        let joined = args.join(" ");
        for flag in [
            "--cap-drop ALL",
            "--security-opt no-new-privileges",
            "--read-only",
            "--user 65534:65534",
            "--network bridge",
            "--pull never",
            "--label k=v",
            "--allow api.anthropic.com",
        ] {
            assert!(joined.contains(flag), "{flag}: {joined}");
        }
        let image = args.iter().position(|arg| arg == "sha256:abc").unwrap();
        assert_eq!(args[image - 1], "--");
        assert_eq!(args[image + 1], PROXY_SUBCOMMAND);
    }

    #[tokio::test]
    async fn both_sides_of_the_proxy_send_what_is_written_to_them_at_once() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let upstream = connect("127.0.0.1", port).await.unwrap();
        let (client, _peer) = accept(&listener).await.unwrap();
        assert!(upstream.nodelay().unwrap());
        assert!(client.nodelay().unwrap());
    }

    /// The proxy itself, on loopback: an allowed name is tunnelled and
    /// forwarded to, anything else is refused before a connection is made.
    #[tokio::test]
    async fn the_proxy_connects_only_to_what_the_allowlist_names() {
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_port = upstream.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = upstream.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buffer = vec![0u8; 4096];
                    let n = stream.read(&mut buffer).await.unwrap_or(0);
                    let seen = String::from_utf8_lossy(&buffer[..n]).to_string();
                    let body = format!("upstream saw: {}", seen.lines().next().unwrap_or(""));
                    let _answered = stream
                        .write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                                body.len()
                            )
                            .as_bytes(),
                        )
                        .await;
                });
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = listener.local_addr().unwrap();
        let allow = AllowList::parse(&[format!("localhost:{upstream_port}")]).unwrap();
        tokio::spawn(serve(listener, allow));

        let exchange = |request: String| async move {
            let mut stream = TcpStream::connect(proxy).await.unwrap();
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut answer = Vec::new();
            let _closed =
                tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut answer)).await;
            String::from_utf8_lossy(&answer).to_string()
        };

        let forwarded = exchange(format!(
            "GET http://localhost:{upstream_port}/hello HTTP/1.1\r\nHost: localhost\r\n\r\n"
        ))
        .await;
        assert!(
            forwarded.contains("upstream saw: GET /hello HTTP/1.1"),
            "{forwarded}"
        );

        let mut tunnel = TcpStream::connect(proxy).await.unwrap();
        tunnel
            .write_all(format!("CONNECT localhost:{upstream_port} HTTP/1.1\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut established = [0u8; 39];
        tunnel.read_exact(&mut established).await.unwrap();
        assert!(String::from_utf8_lossy(&established).contains("200 Connection Established"));
        tunnel
            .write_all(b"GET /through HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut answer = Vec::new();
        let _closed =
            tokio::time::timeout(Duration::from_secs(5), tunnel.read_to_end(&mut answer)).await;
        assert!(
            String::from_utf8_lossy(&answer).contains("upstream saw: GET /through"),
            "{}",
            String::from_utf8_lossy(&answer)
        );

        for refused in [
            // The same upstream by its address: a literal the list does not name.
            format!("CONNECT 127.0.0.1:{upstream_port} HTTP/1.1\r\n\r\n"),
            format!("CONNECT [::1]:{upstream_port} HTTP/1.1\r\n\r\n"),
            "CONNECT example.com:443 HTTP/1.1\r\n\r\n".to_string(),
            format!("GET http://127.0.0.1:{upstream_port}/ HTTP/1.1\r\n\r\n"),
            format!(
                "CONNECT localhost:{} HTTP/1.1\r\n\r\n",
                upstream_port.wrapping_add(1)
            ),
        ] {
            let answer = exchange(refused.clone()).await;
            assert!(
                answer.starts_with("HTTP/1.1 403"),
                "{refused:?} was not refused: {answer}"
            );
            assert!(answer.contains("allowlist"), "{answer}");
        }
    }

    /// A TLS ClientHello asking for `server_name`, with `extra` extensions,
    /// in one record — or in two when `split`, the handshake cut between them.
    fn client_hello_record(
        server_name: Option<&str>,
        extra: &[(u16, &[u8])],
        split: bool,
    ) -> Vec<u8> {
        let u16_of = |n: usize| u16::try_from(n).unwrap().to_be_bytes();
        let mut extensions = Vec::new();
        if let Some(name) = server_name {
            let mut list = vec![0u8];
            list.extend(u16_of(name.len()));
            list.extend(name.as_bytes());
            let mut data = u16_of(list.len()).to_vec();
            data.extend(list);
            extensions.extend(0u16.to_be_bytes());
            extensions.extend(u16_of(data.len()));
            extensions.extend(data);
        }
        for (kind, data) in extra {
            extensions.extend(kind.to_be_bytes());
            extensions.extend(u16_of(data.len()));
            extensions.extend(*data);
        }
        let mut body = vec![3, 3];
        body.extend([7u8; 32]);
        body.push(0);
        body.extend(u16_of(2));
        body.extend([0x13, 0x01]);
        body.extend([1, 0]);
        body.extend(u16_of(extensions.len()));
        body.extend(extensions);
        let mut handshake = vec![1];
        handshake.extend(&u32::try_from(body.len()).unwrap().to_be_bytes()[1..]);
        handshake.extend(body);
        let cut = if split {
            handshake.len() / 2
        } else {
            handshake.len()
        };
        let mut records = Vec::new();
        for fragment in [&handshake[..cut], &handshake[cut..]] {
            if fragment.is_empty() {
                continue;
            }
            records.extend([TLS_HANDSHAKE, 3, 1]);
            records.extend(u16_of(fragment.len()));
            records.extend(fragment);
        }
        records
    }

    #[test]
    fn a_forwarded_request_carries_the_host_it_was_admitted_for() {
        for (request, host) in [
            (
                &b"GET http://registry.example/x HTTP/1.1\r\nHost: elsewhere.example\r\n\r\n"[..],
                "Host: registry.example\r\n",
            ),
            (
                b"GET http://registry.example:8080/x HTTP/1.1\r\nhost: elsewhere.example\r\n\r\n",
                "Host: registry.example:8080\r\n",
            ),
            (
                b"GET http://registry.example/x HTTP/1.1\r\n\r\n",
                "Host: registry.example\r\n",
            ),
        ] {
            let Request::Forward { head, .. } = parse_request(request).unwrap() else {
                panic!("not forwarded");
            };
            let head = String::from_utf8(head).unwrap();
            assert!(head.contains(host), "{head}");
            assert!(!head.contains("elsewhere"), "{head}");
        }
    }

    #[test]
    fn a_client_hello_is_read_whole_and_for_one_name() {
        let asks = |name: &str| ClientHello {
            server_name: Some(name.to_string()),
            hides_name: false,
        };
        let whole = client_hello_record(Some("registry.example"), &[], false);
        assert_eq!(client_hello(&whole), Ok(Some(asks("registry.example"))));
        let split = client_hello_record(Some("registry.example"), &[], true);
        assert_eq!(client_hello(&split), Ok(Some(asks("registry.example"))));
        for cut in [0, 3, 5, whole.len() - 1] {
            assert_eq!(client_hello(&whole[..cut]), Ok(None), "cut at {cut}");
        }
        assert_eq!(
            client_hello(&client_hello_record(None, &[], false)),
            Ok(Some(ClientHello {
                server_name: None,
                hides_name: false
            }))
        );
        let ech = client_hello_record(Some("registry.example"), &[(0xfe0d, b"x")], false);
        assert!(client_hello(&ech).unwrap().unwrap().hides_name);
        let mut second = Vec::new();
        second.extend(15u16.to_be_bytes());
        second.push(0);
        second.extend(12u16.to_be_bytes());
        second.extend(b"elsewhere.ex");
        let twice = client_hello_record(Some("registry.example"), &[(0, &second)], false);
        assert!(client_hello(&twice).is_err());
        assert!(client_hello(b"GET / HTTP/1.1\r\n\r\n").is_err());
    }

    #[tokio::test]
    async fn a_tunnel_to_a_web_port_carries_tls_only() {
        let allow = AllowList::parse(&["registry.example", "db.example:5432"]).unwrap();
        assert!(!allow.names_port("registry.example", 443));
        assert!(allow.names_port("db.example", 5432));
        let plain = b"GET / HTTP/1.1\r\nHost: elsewhere.example\r\n\r\n".to_vec();
        let (mut client, _server) = tokio::io::duplex(64);
        assert!(
            read_tunnel_opening(&mut client, plain.clone(), "registry.example", false)
                .await
                .unwrap()
                .is_err()
        );
        assert_eq!(
            read_tunnel_opening(&mut client, plain.clone(), "db.example", true)
                .await
                .unwrap(),
            Ok(plain)
        );
        let hello = client_hello_record(Some("Registry.Example."), &[], false);
        assert_eq!(
            read_tunnel_opening(&mut client, hello.clone(), "registry.example", false)
                .await
                .unwrap(),
            Ok(hello)
        );
    }

    /// The proxy itself, on loopback: a tunnel's TLS handshake reaches the
    /// upstream only when it asks, in the clear, for the name the tunnel was
    /// admitted for; any other is closed before a byte of it is sent on.
    #[tokio::test]
    async fn a_tunnel_carries_a_tls_handshake_only_for_the_name_it_was_admitted_for() {
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_port = upstream.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = upstream.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buffer = vec![0u8; 4096];
                    let n = stream.read(&mut buffer).await.unwrap_or(0);
                    if n > 0 {
                        let _answered = stream
                            .write_all(format!("upstream saw {n} bytes").as_bytes())
                            .await;
                    }
                });
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = listener.local_addr().unwrap();
        let allow = AllowList::parse(&[format!("localhost:{upstream_port}")]).unwrap();
        tokio::spawn(serve(listener, allow));

        let through = |hello: Vec<u8>| async move {
            let mut tunnel = TcpStream::connect(proxy).await.unwrap();
            tunnel
                .write_all(format!("CONNECT localhost:{upstream_port} HTTP/1.1\r\n\r\n").as_bytes())
                .await
                .unwrap();
            let mut established = [0u8; 39];
            tunnel.read_exact(&mut established).await.unwrap();
            assert!(String::from_utf8_lossy(&established).contains("200 Connection Established"));
            tunnel.write_all(&hello).await.unwrap();
            let mut answer = Vec::new();
            let _closed =
                tokio::time::timeout(Duration::from_secs(5), tunnel.read_to_end(&mut answer)).await;
            String::from_utf8_lossy(&answer).to_string()
        };

        let admitted = through(client_hello_record(Some("localhost"), &[], true)).await;
        assert!(admitted.contains("upstream saw"), "{admitted:?}");
        for (what, hello) in [
            (
                "another name",
                client_hello_record(Some("elsewhere.example"), &[], false),
            ),
            ("no name", client_hello_record(None, &[], false)),
            (
                "an encrypted name",
                client_hello_record(Some("localhost"), &[(0xfe0d, b"x")], false),
            ),
        ] {
            let answer = through(hello).await;
            assert!(
                !answer.contains("upstream saw"),
                "a handshake with {what} reached the upstream: {answer:?}"
            );
        }
    }
}
