//! SSRF-hardened outbound HTTP.
//!
//! Anything Plombir Git POSTs/GETs to a *user-supplied* URL (webhook delivery,
//! and any future user-controlled fetch) must go through here so we get, in
//! one place:
//!
//! - a **single reusable** `reqwest::Client` (not one per request) with a
//!   request + connect timeout, so a slow/hanging peer can't pin a task
//!   forever;
//! - `redirect(Policy::none())` — a `3xx` to `http://169.254.169.254/…`
//!   (cloud metadata) or an internal host is returned verbatim, never
//!   followed;
//! - [`ssrf_safe_outbound_client`] — resolve a webhook host inside reqwest's
//!   connector, reject private / loopback / link-local / ULA / CGNAT answers,
//!   and return those same checked addresses to the connector. A user therefore
//!   cannot point a webhook straight at `127.0.0.1`, `10.0.0.x`,
//!   `169.254.169.254`, `[::1]`, etc., or swap a public DNS answer for an
//!   internal one between a preflight lookup and the TCP connection.
//!
//! The connector-owned resolution plus the redirect ban cover direct internal
//! URLs, redirect-to-internal, and DNS rebinding without a check/use gap.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result};
use rg_git::credentials::OutboundGitInvocation;

/// The address an *inbound* abuse budget is kept for — one subscriber.
///
/// An IPv4 address stands alone. An IPv6 address is masked to its /64, the
/// block one subscriber is handed: keyed by the full address, one host rotates
/// through 2^64 of them and gets a fresh budget every request
/// (card_c2f0454ceb89). An IPv4-mapped address (`::ffff:a.b.c.d`, what a
/// dual-stack listener reports) is its IPv4 address — masked as IPv6 it would
/// put every IPv4 client into the single block `::/64`.
///
/// Every per-source budget uses it: the HTTP request limiters, the password
/// limiter's per-source share, the git session limiter.
pub fn abuse_source(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => {
            let s = v6.segments();
            IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
    }
}

/// Default request timeout for outbound HTTP (whole request, including body).
const OUTBOUND_TIMEOUT: Duration = Duration::from_secs(30);
/// Default connect timeout for outbound HTTP (TCP + TLS handshake only).
const OUTBOUND_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// An HTTP(S) git remote coupled to the DNS decision that admitted it.
///
/// The URL stays private so a clone/fetch sink cannot accidentally use the raw
/// string while dropping the checked addresses. Exact trusted import origins
/// use the same type and the same binding; their exception changes only which
/// addresses may be admitted, not whether git may resolve the host again.
pub(crate) struct GuardedGitRemote {
    url: String,
    binding: Option<GitHttpBinding>,
    /// The ceiling the operation that resolved this remote holds a clone of it
    /// to, when that operation attaches one (see
    /// [`crate::clone_budget::CloneBudget`]).
    clone_budget: Option<crate::clone_budget::CloneBudget>,
}

struct GitHttpBinding {
    host: String,
    port: u16,
    addresses: Vec<IpAddr>,
}

impl GuardedGitRemote {
    pub(crate) fn url(&self) -> &str {
        &self.url
    }

    /// Apply the checked destination to the one invocation that consumes it.
    pub(crate) fn bind_invocation(
        &self,
        invocation: OutboundGitInvocation,
    ) -> Result<OutboundGitInvocation> {
        let invocation = invocation.lock_http_destination();
        match &self.binding {
            Some(binding) => {
                invocation.bind_http_host(&binding.host, binding.port, &binding.addresses)
            }
            // Numerical hosts do not perform DNS. The invocation is still
            // locked against redirects and inherited CURLOPT_RESOLVE entries.
            None => Ok(invocation),
        }
    }

    /// Hold a clone of this remote to `budget`.
    pub(crate) fn with_clone_budget(mut self, budget: crate::clone_budget::CloneBudget) -> Self {
        self.clone_budget = Some(budget);
        self
    }

    /// The ceiling a clone of this remote is held to, if one was attached.
    pub(crate) fn clone_budget(&self) -> Option<crate::clone_budget::CloneBudget> {
        self.clone_budget
    }

    #[cfg(test)]
    pub(crate) fn unbound_for_test(raw: &str) -> Self {
        Self {
            url: raw.to_owned(),
            binding: None,
            clone_budget: None,
        }
    }

    /// Local-only source used by the wiki import integration contract.
    ///
    /// This cannot turn a remote into an unbound destination: only an absolute
    /// filesystem path is accepted. Production import paths always use
    /// [`TrustedImportOrigins::git_destination`](crate::import::trust::TrustedImportOrigins::git_destination).
    pub(crate) fn local_path(path: &std::path::Path) -> Result<Self> {
        if !path.is_absolute() {
            anyhow::bail!("local git source must be an absolute filesystem path");
        }
        Ok(Self {
            url: path.to_string_lossy().into_owned(),
            binding: None,
            clone_budget: None,
        })
    }
}

/// A parsed HTTP(S) origin: scheme, host, and effective port, with paths and
/// credentials deliberately excluded from its identity.
///
/// Import trust and OIDC plaintext exceptions both need this exact boundary.
/// Keeping the parser here prevents the two security policies from drifting on
/// details such as implicit ports, URL userinfo, paths, or wildcards.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct HttpOrigin {
    pub(crate) scheme: String,
    host: String,
    port: u16,
}

impl HttpOrigin {
    pub(crate) fn from_url(url: &reqwest::Url) -> Option<Self> {
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        Some(Self {
            scheme: url.scheme().to_owned(),
            host: url.host_str()?.to_owned(),
            port: url.port_or_known_default()?,
        })
    }

    pub(crate) fn from_target(raw: &str) -> Option<Self> {
        reqwest::Url::parse(raw)
            .ok()
            .as_ref()
            .and_then(Self::from_url)
    }

    pub(crate) fn from_config(raw: &str, setting: &str) -> Result<Self> {
        let trimmed = raw.trim();
        let url = reqwest::Url::parse(trimmed).with_context(|| format!("invalid {setting}"))?;
        let named = name_address(setting, trimmed);
        if !matches!(url.scheme(), "http" | "https") {
            anyhow::bail!("{named} must use http or https");
        }
        let host = url
            .host_str()
            .ok_or_else(|| anyhow::anyhow!("{named} has no host"))?;
        if host.contains('*') {
            anyhow::bail!("{named} must name one exact host, not a wildcard");
        }
        if !url.username().is_empty() || url.password().is_some() {
            anyhow::bail!("{named} must not contain user information");
        }
        if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
            anyhow::bail!("{named} must contain only scheme, host, and optional port");
        }
        Self::from_url(&url).ok_or_else(|| anyhow::anyhow!("{named} has no effective port"))
    }
}

/// `setting`, and beside it the address `raw` it holds, for a refusal.
///
/// The address goes without the user information, the query and the fragment:
/// a password or a token there may be the very reason it is refused. Where the
/// parts cannot be told apart the setting is named alone.
pub fn name_address(setting: &str, raw: &str) -> String {
    let shown = reqwest::Url::parse(raw.trim()).ok().and_then(|mut url| {
        // `https://user:12/3@host` is a host `user` and a path with the rest
        // of the password.
        if url.host_str().is_none_or(str::is_empty) || url.path().contains('@') {
            return None;
        }
        url.set_username("").ok()?;
        url.set_password(None).ok()?;
        url.set_query(None);
        url.set_fragment(None);
        Some(url)
    });
    match shown {
        Some(url) => format!("{setting} ({url})"),
        None => setting.to_owned(),
    }
}

/// A `reqwest::ClientBuilder` pre-seeded with the outbound `timeout` +
/// `connect_timeout`, so a slow/hanging peer can't pin a task forever.
///
/// This is the shared floor for **any** long-lived outbound client. It sets
/// only the timeouts — no redirect policy, no user-agent, no default headers —
/// so each caller layers on what it needs:
///
/// - [`outbound_client`] adds `redirect(Policy::none())` for operator-controlled
///   identity-provider endpoints, where private addresses are legitimate.
/// - [`ssrf_safe_outbound_client`] adds the same redirect ban plus connector-
///   owned DNS validation for user-supplied webhook targets.
/// - The import clients (`GitHubClient` / `GitLabClient`) add their per-instance
///   auth headers (`Bearer` / `PRIVATE-TOKEN`) + UA. Their redirect policy keeps
///   the default count limit but follows only the API base's exact origin, so a
///   rename can work without moving the PAT to another scheme, host, or port.
///   Private self-hosted origins are admitted separately through the import admin
///   trust policy, not through this generic HTTP builder.
pub fn outbound_client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .timeout(OUTBOUND_TIMEOUT)
        .connect_timeout(OUTBOUND_CONNECT_TIMEOUT)
}

type DnsError = Box<dyn std::error::Error + Send + Sync>;

/// Tokio-backed DNS lookup used underneath the webhook-only SSRF resolver.
///
/// Keeping the system lookup behind reqwest's [`reqwest::dns::Resolve`] trait is
/// the important boundary: the connector consumes the exact iterator this
/// lookup produced instead of resolving the hostname again after a preflight
/// check.
struct SystemResolver;

impl reqwest::dns::Resolve for SystemResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|error| Box::new(error) as DnsError)?
                .collect();
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Reject forbidden DNS answers before returning them to reqwest's connector.
///
/// A separate `lookup_host` followed by `Client::send` is not sufficient: an
/// attacker-controlled authoritative server can answer the check with a public
/// address and reqwest's later lookup with an internal one. This resolver owns
/// both halves of the decision. Every address it returns has been checked, and
/// reqwest connects directly to that returned iterator.
struct ForbiddenAddressResolver<R> {
    inner: R,
    is_forbidden: fn(IpAddr) -> bool,
}

impl<R> ForbiddenAddressResolver<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            is_forbidden: is_forbidden_ip,
        }
    }

    #[cfg(test)]
    fn with_classifier(inner: R, is_forbidden: fn(IpAddr) -> bool) -> Self {
        Self {
            inner,
            is_forbidden,
        }
    }
}

impl<R: reqwest::dns::Resolve> reqwest::dns::Resolve for ForbiddenAddressResolver<R> {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        let resolving = self.inner.resolve(name);
        let is_forbidden = self.is_forbidden;
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = resolving.await?.collect();
            if addrs.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("outbound host '{host}' did not resolve to any address"),
                )) as DnsError);
            }
            if let Some(addr) = addrs.iter().find(|addr| is_forbidden(addr.ip())) {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!(
                        "outbound host '{host}' resolves to a forbidden address: {}",
                        addr.ip()
                    ),
                )) as DnsError);
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Bind one client builder to the answers returned by `resolver` and bypass
/// system HTTP proxies, which would otherwise resolve the target outside this
/// connector.
fn resolver_bound_client_builder<R: reqwest::dns::Resolve + 'static>(
    builder: reqwest::ClientBuilder,
    resolver: R,
) -> reqwest::ClientBuilder {
    builder
        // A proxy would resolve the target independently and recreate the same
        // check/use gap outside this connector. User-controlled targets
        // therefore connect directly; operator-controlled clients keep normal
        // proxy behaviour through the generic builder.
        .no_proxy()
        .dns_resolver(Arc::new(resolver))
}

/// Outbound builder whose connector rejects every forbidden DNS answer and
/// consumes the remaining checked addresses directly.
///
/// Redirect ownership stays with the caller: webhooks disable redirects,
/// while import API clients permit only same-origin redirects and must apply
/// the same resolver to every new connection in that chain.
pub(crate) fn ssrf_bound_outbound_client_builder() -> reqwest::ClientBuilder {
    resolver_bound_client_builder(
        outbound_client_builder(),
        ForbiddenAddressResolver::new(SystemResolver),
    )
}

#[cfg(test)]
pub(crate) fn ssrf_bound_outbound_client_builder_with_resolver<
    R: reqwest::dns::Resolve + 'static,
>(
    resolver: R,
    is_forbidden: fn(IpAddr) -> bool,
) -> reqwest::ClientBuilder {
    resolver_bound_client_builder(
        outbound_client_builder(),
        ForbiddenAddressResolver::with_classifier(resolver, is_forbidden),
    )
}

fn ssrf_safe_client_builder<R: reqwest::dns::Resolve + 'static>(
    resolver: R,
) -> reqwest::ClientBuilder {
    resolver_bound_client_builder(outbound_client_builder(), resolver)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("PlombirGit-Webhook/0.1")
}

/// Follow redirects only while they stay on the initiating request's exact
/// HTTP origin (`scheme + host + effective port`). The policy lives in
/// `rg_process::client_policy`, shared with the CLI, MCP server and runner.
pub use rg_process::client_policy::same_origin_redirect_policy;

/// Shared outbound HTTP client for operator-controlled provider endpoints.
///
/// Built once and reused: `timeout` + `connect_timeout` bound every request,
/// and redirects are **not** followed (a `3xx` is returned as-is). This client
/// deliberately permits private addresses for self-hosted identity providers;
/// user-supplied targets must use [`ssrf_safe_outbound_client`] instead.
pub fn outbound_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        outbound_client_builder()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("PlombirGit-Webhook/0.1")
            .build()
            .expect("failed to build hardened outbound HTTP client")
    })
}

/// Shared outbound client for user-supplied webhook targets.
///
/// DNS classification happens inside reqwest's resolver and the connector uses
/// the returned checked addresses directly. Redirects and proxies are disabled,
/// so neither can introduce a second destination-resolution boundary.
pub fn ssrf_safe_outbound_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        ssrf_safe_client_builder(ForbiddenAddressResolver::new(SystemResolver))
            .build()
            .expect("failed to build SSRF-safe outbound HTTP client")
    })
}

/// Is `ip` one we must never let a user-supplied URL reach?
///
/// Covers loopback, private (RFC 1918), link-local (incl. the
/// `169.254.169.254` cloud-metadata address), unspecified, broadcast,
/// multicast, documentation, CGNAT (RFC 6598), benchmarking (RFC 2544), IETF
/// protocol assignments (RFC 6890) and the reserved `240.0.0.0/4` for v4; for
/// v6 loopback, unspecified, multicast, unique-local, link-local, site-local
/// and every special-purpose range that is never globally reachable.
///
/// A v6 address that carries a v4 one is judged by the v4 one wherever the
/// network delivers it there: IPv4-mapped, the well-known NAT64 prefix (an
/// IPv6-only host behind DNS64 reaches every public server through it, so it
/// cannot be refused wholesale) and 6to4. Transition formats that are never a
/// legitimate destination for a server-side fetch are refused whole.
pub fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_forbidden_v4(v4),
        IpAddr::V6(v6) => match embedded_ipv4(v6) {
            Some(v4) => is_forbidden_v4(v4),
            None => is_forbidden_v6(v6),
        },
    }
}

/// The v4 address a v6 one is delivered to, for the formats that have one:
/// IPv4-mapped `::ffff:0:0/96`, NAT64 `64:ff9b::/96` (RFC 6052) and 6to4
/// `2002::/16` (RFC 3056).
fn embedded_ipv4(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    let bits = u128::from(ip);
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return Some(mapped);
    }
    if in_v6_prefix(ip, NAT64_WELL_KNOWN, 96) {
        return Some(Ipv4Addr::from(bits as u32));
    }
    if in_v6_prefix(ip, SIX_TO_FOUR, 16) {
        return Some(Ipv4Addr::from((bits >> 80) as u32));
    }
    None
}

const NAT64_WELL_KNOWN: Ipv6Addr = Ipv6Addr::new(0x64, 0xff9b, 0, 0, 0, 0, 0, 0);
const SIX_TO_FOUR: Ipv6Addr = Ipv6Addr::new(0x2002, 0, 0, 0, 0, 0, 0, 0);

/// v6 special-purpose ranges that are never a destination a server-side fetch
/// may reach: each is either not globally routable at all or a transition
/// format whose far end this server cannot judge.
const FORBIDDEN_V6_RANGES: [(Ipv6Addr, u32); 10] = [
    // IPv4-compatible (deprecated, RFC 4291); `::` and `::1` sit inside too.
    (Ipv6Addr::new(0, 0, 0, 0, 0, 0, 0, 0), 96),
    // IPv4-translated (RFC 2765).
    (Ipv6Addr::new(0, 0, 0, 0, 0xffff, 0, 0, 0), 96),
    // Local-use NAT64 (RFC 8215): never global, whatever layout it carries.
    (Ipv6Addr::new(0x64, 0xff9b, 1, 0, 0, 0, 0, 0), 48),
    // Discard-only (RFC 6666).
    (Ipv6Addr::new(0x100, 0, 0, 0, 0, 0, 0, 0), 64),
    // Teredo (RFC 4380): relayed to a host behind somebody's NAT.
    (Ipv6Addr::new(0x2001, 0, 0, 0, 0, 0, 0, 0), 32),
    // Benchmarking (RFC 5180).
    (Ipv6Addr::new(0x2001, 0x2, 0, 0, 0, 0, 0, 0), 48),
    // Documentation (RFC 3849, RFC 9637).
    (Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0), 32),
    (Ipv6Addr::new(0x3fff, 0, 0, 0, 0, 0, 0, 0), 20),
    // SRv6 SIDs (RFC 9602): segment identifiers inside one operator's domain.
    (Ipv6Addr::new(0x5f00, 0, 0, 0, 0, 0, 0, 0), 16),
    // Site-local (deprecated, RFC 3879) — still routed inside old networks.
    (Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0), 10),
];

fn in_v6_prefix(ip: Ipv6Addr, prefix: Ipv6Addr, len: u32) -> bool {
    let mask = u128::MAX.checked_shl(128 - len).unwrap_or(0);
    u128::from(ip) & mask == u128::from(prefix) & mask
}

fn in_v4_prefix(ip: Ipv4Addr, prefix: Ipv4Addr, len: u32) -> bool {
    let mask = u32::MAX.checked_shl(32 - len).unwrap_or(0);
    u32::from(ip) & mask == u32::from(prefix) & mask
}

fn is_forbidden_v4(ip: Ipv4Addr) -> bool {
    ip.is_private()            // 10/8, 172.16/12, 192.168/16
        || ip.is_loopback()    // 127/8
        || ip.is_link_local()  // 169.254/16 — includes the metadata IP
        || ip.is_unspecified() // 0.0.0.0
        || ip.is_broadcast()   // 255.255.255.255
        || ip.is_multicast()   // 224/4
        || ip.is_documentation()
        || is_shared_cgnat(ip) // 100.64/10 (RFC 6598)
        || ip.octets()[0] == 0 // 0.0.0.0/8 "this network"
        || in_v4_prefix(ip, Ipv4Addr::new(192, 0, 0, 0), 24) // IETF protocol assignments
        || in_v4_prefix(ip, Ipv4Addr::new(198, 18, 0, 0), 15) // benchmarking (RFC 2544)
        || in_v4_prefix(ip, Ipv4Addr::new(240, 0, 0, 0), 4) // reserved (RFC 1112)
}

/// 100.64.0.0/10 — carrier-grade NAT space, treated as internal.
fn is_shared_cgnat(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 100 && (o[1] & 0xc0) == 64
}

fn is_forbidden_v6(ip: Ipv6Addr) -> bool {
    ip.is_loopback()               // ::1
        || ip.is_unspecified()     // ::
        || ip.is_multicast()       // ff00::/8
        || is_unique_local(ip)     // fc00::/7
        || is_unicast_link_local(ip) // fe80::/10
        || FORBIDDEN_V6_RANGES
            .iter()
            .any(|&(prefix, len)| in_v6_prefix(ip, prefix, len))
}

/// fc00::/7 — IPv6 unique-local (the `is_unique_local` std method is unstable).
fn is_unique_local(ip: Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xfe00) == 0xfc00
}

/// fe80::/10 — IPv6 link-local unicast (std method unstable).
fn is_unicast_link_local(ip: Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xffc0) == 0xfe80
}

/// Cheap, DNS-free pre-check: enforce `http`/`https` and reject an obviously
/// internal **IP-literal** host. Used at webhook create/update time so an
/// operator gets immediate feedback on `http://localhost`-style mistakes
/// without a create-path DNS lookup that a transient outage could fail.
///
/// Every rejection here is about the URL the caller supplied, so each one
/// carries [`crate::error::InvalidRequest`] — a handler funnelling the result
/// through `AppError::from` answers `400` with the rule that was broken, and a
/// storage or database failure sitting next to the check keeps its own 5xx
/// instead of being reported as a malformed URL.
pub fn check_url_static(raw: &str) -> Result<()> {
    let url = reqwest::Url::parse(raw)
        .map_err(|e| crate::error::invalid_request(format!("invalid outbound URL: {e}")))?;
    match url.scheme() {
        "http" | "https" => {}
        other => {
            return Err(crate::error::invalid_request(format!(
                "outbound URL scheme '{other}' not allowed (only http/https)"
            )))
        }
    }
    let host = url
        .host_str()
        .ok_or_else(|| crate::error::invalid_request("outbound URL has no host"))?;
    // `host_str()` keeps brackets for IPv6 literals (`[::1]`); strip them so
    // the literal parses. A domain name never contains brackets.
    let literal = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = literal.parse::<IpAddr>() {
        if is_forbidden_ip(ip) {
            return Err(crate::error::invalid_request(format!(
                "outbound URL points at a forbidden (private/loopback/link-local) address: {ip}"
            )));
        }
    }
    Ok(())
}

// ── Git-remote SSRF guard ───────────────────────────────────────────────────
//
// A user-supplied *git remote* (mirror sync, repository import) is reached by
// spawning a `git` subprocess, not by `reqwest`, so the webhook client hardening
// above does not cover it. These helpers are the git twins of
// [`check_url_static`] / [`guard_outbound_url`]: same private-IP classifier
// ([`is_forbidden_ip`]), but a scheme allow-list tuned for git transports and a
// parser that also understands scp-like `host:path` shorthand.

/// URL schemes Plombir Git will run a `git` subprocess against for a
/// **user-supplied** remote. Everything else — `file://` (local-disk read),
/// `ext::` (arbitrary transport-helper command), `ftp://`, … — is rejected so a
/// remote URL can neither read local files nor execute a helper binary.
///
/// SSH is deliberately absent. Outbound git runs with an isolated `HOME`, so
/// host keys and `~/.ssh` identities are unavailable, but an inherited agent can
/// still answer for any host the user names. SSH can return only with a separate
/// explicitly configured identity and `IdentitiesOnly=yes` contract.
pub const ALLOWED_GIT_URL_SCHEMES: &[&str] = &["https", "http", "git"];

/// Refuse a git address with a line break, a tab or another control character.
///
/// The URL parser takes some of them out without a word, so what it approves is
/// not what git and the database are given. Ask before parsing an address that
/// is passed on as it was typed.
pub(crate) fn refuse_control_characters(address: &str) -> Result<()> {
    if address.trim().contains(char::is_control) {
        return Err(crate::error::invalid_request(
            "the git address contains a control character, such as a line break or a tab; enter \
             it as one line",
        ));
    }
    Ok(())
}

/// Split a git remote into `(scheme, host)`.
///
/// Handles both the allowed URL forms (`https://`, `http://`, `git://`) and SSH
/// forms (`ssh://`, `[user@]host:path`) so the latter receive the same explicit
/// scheme rejection. A bare local path yields no host and is rejected by the
/// caller.
fn split_git_remote(raw: &str) -> Result<(String, String)> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(crate::error::invalid_request("git remote URL is empty"));
    }
    refuse_control_characters(raw)?;
    // Standard URL form. scp-like shorthand fails to parse as a URL (the `@` in
    // the authority is not a valid scheme char) and falls through below.
    if let Ok(url) = reqwest::Url::parse(raw) {
        let scheme = url.scheme().to_string();
        let host = url.host_str().unwrap_or("").to_string();
        return Ok((scheme, host));
    }
    // scp-like shorthand `[user@]host:path` → ssh. Guard on the absence of
    // `://` so a real (but unexpectedly unparsed) URL can never be mistaken for
    // scp syntax. The part before the first ':' must be a plain host (no '/'),
    // else it is a bare local path like `/srv/repo.git` with no remote host.
    if !raw.contains("://") {
        if let Some((authority, _path)) = raw.split_once(':') {
            if !authority.is_empty() && !authority.contains('/') {
                let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
                if !host.is_empty() {
                    return Ok(("ssh".to_string(), host.to_string()));
                }
            }
        }
    }
    // The rejected text is quoted back, so it goes through the mask first: a
    // remote that failed to parse can still have carried a credential, and this
    // message reaches both the client and the log.
    Err(crate::error::invalid_request(format!(
        "'{}' is not a valid git remote (expected an https/http/git URL)",
        mask_url_credentials(raw)
    )))
}

/// DNS-free static validation of a user-supplied **git remote** URL (mirror /
/// import). Enforces an allowed scheme ([`ALLOWED_GIT_URL_SCHEMES`]) and rejects
/// an obviously-internal IP-literal host. The git twin of [`check_url_static`];
/// use at create/update time for immediate operator feedback without a DNS
/// lookup that a transient outage could fail.
///
/// Typed like [`check_url_static`]: every rejection is about the remote the
/// caller supplied, so it carries [`crate::error::InvalidRequest`] and stays a
/// `400` without dragging the storage failure next to it down with it.
pub fn check_git_url_static(raw: &str) -> Result<()> {
    let (scheme, host) = split_git_remote(raw)?;
    if !ALLOWED_GIT_URL_SCHEMES.contains(&scheme.as_str()) {
        return Err(crate::error::invalid_request(format!(
            "git remote scheme '{scheme}' not allowed (only https/http/git) — \
             file://, ext:: and other transports are refused"
        )));
    }
    if host.is_empty() {
        return Err(crate::error::invalid_request("git remote URL has no host"));
    }
    // `host_str()` keeps brackets for IPv6 literals (`[::1]`); strip them so the
    // literal parses. A domain name never contains brackets.
    let literal = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = literal.parse::<IpAddr>() {
        if is_forbidden_ip(ip) {
            return Err(crate::error::invalid_request(format!(
                "git remote points at a forbidden (private/loopback/link-local) address: {ip}"
            )));
        }
    }
    Ok(())
}

/// Full SSRF guard for a user-supplied HTTP(S) **git remote**.
///
/// Unlike the old check-only contract, the result owns every approved DNS
/// answer and is the only value a clone/fetch sink accepts. The git invocation
/// turns those answers into `http.curloptResolve`, preserving the URL hostname
/// for HTTP Host, TLS SNI, and certificate verification while removing the
/// second system lookup that enabled DNS rebinding.
pub(crate) async fn guard_git_url(raw: &str) -> Result<GuardedGitRemote> {
    check_git_url_static(raw)?;
    resolve_git_http_remote(raw, Some(is_forbidden_ip)).await
}

/// Resolve an exact administrator-trusted import origin without weakening the
/// ordinary forbidden-address classifier. The explicit trust boundary chooses
/// this separate path; it still pins the answers to the subprocess.
pub(crate) async fn guard_trusted_git_url(raw: &str) -> Result<GuardedGitRemote> {
    resolve_git_http_remote(raw, None).await
}

async fn resolve_git_http_remote(
    raw: &str,
    is_forbidden: Option<fn(IpAddr) -> bool>,
) -> Result<GuardedGitRemote> {
    refuse_control_characters(raw)?;
    let trimmed = raw.trim();
    let url = reqwest::Url::parse(trimmed)
        .map_err(|error| crate::error::invalid_request(format!("invalid git remote: {error}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(crate::error::invalid_request(
            "outbound git destination binding supports only http or https",
        ));
    }
    let host = url
        .host_str()
        .ok_or_else(|| crate::error::invalid_request("git remote URL has no host"))?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| crate::error::invalid_request("git remote URL has no effective port"))?;
    let literal = host.trim_start_matches('[').trim_end_matches(']');

    // IP-literal host: there is no DNS decision to bind. Trusted origins may
    // deliberately name a private literal; ordinary callers were classified by
    // check_git_url_static before entering this helper.
    if let Ok(address) = literal.parse::<IpAddr>() {
        if is_forbidden.is_some_and(|classifier| classifier(address)) {
            return Err(crate::error::invalid_request(format!(
                "git remote points at a forbidden (private/loopback/link-local) address: {address}"
            )));
        }
        return Ok(GuardedGitRemote {
            url: trimmed.to_owned(),
            binding: None,
            clone_budget: None,
        });
    }

    let addrs = tokio::net::lookup_host((host, port))
        .await
        .with_context(|| format!("failed to resolve git remote host '{host}'"))?;

    let mut addresses = Vec::new();
    for addr in addrs {
        let address = addr.ip();
        if is_forbidden.is_some_and(|classifier| classifier(address)) {
            anyhow::bail!(
                "git remote host '{host}' resolves to a forbidden address: {}",
                address
            );
        }
        if !addresses.contains(&address) {
            addresses.push(address);
        }
    }
    if addresses.is_empty() {
        anyhow::bail!("git remote host '{host}' did not resolve to any address");
    }

    Ok(GuardedGitRemote {
        url: trimmed.to_owned(),
        binding: Some(GitHttpBinding {
            host: host.to_owned(),
            port,
            addresses,
        }),
        clone_budget: None,
    })
}

#[cfg(test)]
pub(crate) fn guard_git_url_with_addresses(
    raw: &str,
    addresses: Vec<IpAddr>,
    is_forbidden: fn(IpAddr) -> bool,
) -> Result<GuardedGitRemote> {
    check_git_url_static(raw)?;
    let trimmed = raw.trim();
    let url = reqwest::Url::parse(trimmed).context("test git remote URL")?;
    let host = url.host_str().context("test git remote host")?;
    let port = url
        .port_or_known_default()
        .context("test git remote effective port")?;
    if let Some(address) = addresses.iter().copied().find(|ip| is_forbidden(*ip)) {
        anyhow::bail!("git remote host '{host}' resolves to a forbidden address: {address}");
    }
    if addresses.is_empty() {
        anyhow::bail!("git remote host '{host}' did not resolve to any address");
    }
    Ok(GuardedGitRemote {
        url: trimmed.to_owned(),
        binding: Some(GitHttpBinding {
            host: host.to_owned(),
            port,
            addresses,
        }),
        clone_budget: None,
    })
}

// ── Credentials written inside the URL ──────────────────────────────────────
//
// A remote typed as `https://user:token@host/repo.git` carries its credential
// in the URL itself. Every column that holds such a URL — `mirrors.url`,
// `import_tasks.source_url`, `webhooks.url` — is plaintext, so the secret walks
// straight past the encryption the row's *own* credential column provides, and
// then out again through every response and error message that quotes the URL.
//
// These helpers are the one place that takes a credential back out of a URL, so
// the three call sites cannot drift apart on what counts as a secret:
// **the password is one, the login name is not**.

/// Maximum stored remote address and login lengths. MySQL stores these in
/// `TEXT` columns; the limits also give callers a predictable request error.
pub const MAX_REMOTE_URL_BYTES: usize = 8_192;
pub const MAX_REMOTE_USERNAME_BYTES: usize = 8_192;

pub fn check_remote_url_length(url: &str) -> Result<()> {
    if url.len() > MAX_REMOTE_URL_BYTES {
        return Err(crate::error::invalid_request(format!(
            "remote URL must contain at most {MAX_REMOTE_URL_BYTES} bytes"
        )));
    }
    Ok(())
}

pub fn check_remote_username_length(username: Option<&str>) -> Result<()> {
    if username.is_some_and(|value| value.len() > MAX_REMOTE_USERNAME_BYTES) {
        return Err(crate::error::invalid_request(format!(
            "remote username must contain at most {MAX_REMOTE_USERNAME_BYTES} bytes"
        )));
    }
    Ok(())
}

/// A user-supplied URL with the credential taken out of its userinfo section.
///
/// Two rewritten forms, because the callers differ in what they can store:
///
/// * [`url`](Self::url) — the whole `user[:password]@` gone. For a caller with
///   a column for the login (`mirrors.username`).
/// * [`url_without_secret`](Self::url_without_secret) — only the password gone,
///   `user@` kept. For a caller with nowhere to put a login
///   (`import_tasks.source_url`): a login name is not a secret, and leaving it
///   in the URL is what lets `git` authenticate at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrlCredentials {
    /// The URL with the entire userinfo section removed.
    pub url: String,
    /// The URL with the password removed and the login kept.
    pub url_without_secret: String,
    /// The login half of the userinfo, when there was one to lift.
    pub username: Option<String>,
    /// The secret half of the userinfo.
    pub password: Option<String>,
}

impl UrlCredentials {
    /// Did the URL carry anything this type had to take out of it?
    pub fn is_present(&self) -> bool {
        self.username.is_some() || self.password.is_some()
    }
}

/// Take the credential out of a URL, rejecting the shapes that cannot be
/// stored safely. Use at create/update time, where the operator is present to
/// read the error and fix the input.
///
/// Two rejections, both of them cases where storing what was typed would leave
/// a usable secret in a plaintext column:
///
/// * a password on a non-`http(s)` transport (`ssh://u:p@host/…`) — `git` never
///   uses it, so it would be stored for nothing;
/// * a lone `user@` on `http(s)` — GitHub documents `https://<token>@host/…`,
///   and nothing in the URL distinguishes that token from a login name. Guessing
///   either way is wrong half the time, so the operator is asked to put the
///   credential in the password field instead.
pub fn split_url_credentials(raw: &str) -> Result<UrlCredentials> {
    let lifted = strip_url_credentials(raw);
    if !lifted.is_present() {
        return Ok(lifted);
    }

    let scheme = reqwest::Url::parse(raw.trim())
        .map(|url| url.scheme().to_string())
        .unwrap_or_default();
    if !matches!(scheme.as_str(), "http" | "https") {
        if lifted.password.is_some() {
            return Err(crate::error::invalid_request(format!(
                "a password written into a '{scheme}' URL is never used by git and would be \
                 stored in the clear — remove it from the URL"
            )));
        }
        return Ok(lifted);
    }

    if lifted.password.is_none() {
        return Err(crate::error::invalid_request(
            "the URL carries a credential with no password (`https://something@host/…`), and \
             nothing in it says whether `something` is a login name or a token — put the \
             credential in the password field instead (the username may be anything the remote \
             accepts, e.g. `x-access-token`)",
        ));
    }
    Ok(lifted)
}

/// The lenient twin of [`split_url_credentials`], for values already in the
/// database. Never rejects: a row is not an input an operator can correct, and
/// leaving the secret in place because its shape is ambiguous is the one
/// outcome the startup passes exist to prevent.
pub fn strip_url_credentials(raw: &str) -> UrlCredentials {
    let raw = raw.trim();
    let untouched = || UrlCredentials {
        url: raw.to_string(),
        url_without_secret: raw.to_string(),
        username: None,
        password: None,
    };

    // scp-like shorthand (`git@host:path`) and bare paths do not parse as a
    // URL. The shorthand's `user@` is an ssh login and has no password half, so
    // there is nothing in it to lift.
    let Ok(url) = reqwest::Url::parse(raw) else {
        return untouched();
    };
    let username = decode_userinfo(url.username());
    let password = url.password().map(decode_userinfo);
    if username.is_empty() && password.is_none() {
        return untouched();
    }

    // Only `http(s)` puts the userinfo to work as a credential (HTTP Basic).
    // On `ssh://` and `git://` the login belongs to the transport and must stay
    // in the URL; only a password is worth taking out.
    let http = matches!(url.scheme(), "http" | "https");

    let mut bare = url.clone();
    let stripped = bare
        .set_username("")
        .and_then(|()| bare.set_password(None))
        .is_ok();
    let mut without_secret = url.clone();
    let secret_stripped = without_secret.set_password(None).is_ok();

    if !stripped || !secret_stripped {
        // A URL that cannot hold a userinfo section cannot have had one, so
        // this is unreachable for anything `Url::parse` accepted with a
        // credential — but silently keeping the secret is not the failure mode
        // to pick if it ever is.
        tracing::warn!("a URL credential could not be rewritten out of its URL");
        return untouched();
    }

    UrlCredentials {
        url: if http {
            bare.to_string()
        } else {
            without_secret.to_string()
        },
        url_without_secret: without_secret.to_string(),
        username: if http {
            Some(username).filter(|u| !u.is_empty())
        } else {
            None
        },
        password,
    }
}

/// Percent-decode one half of a userinfo section back to what was typed.
///
/// A password with a `@` or `/` in it only survives a URL as `%40` / `%2F`;
/// storing the encoded form would hand `git` a credential the remote rejects.
/// Undecodable bytes are kept as they came — a credential that is not valid
/// UTF-8 is still the credential, and this is not the place to refuse it.
fn decode_userinfo(raw: &str) -> String {
    urlencoding::decode(raw)
        .map(|decoded| decoded.into_owned())
        .unwrap_or_else(|_| raw.to_string())
}

/// Replace the `user[:password]@` section of every URL in `text` with `***`.
///
/// The last net in front of text that is about to be persisted or logged —
/// `mirrors.last_sync_error`, `import_tasks.error`, a delivery record, a
/// `tracing` line — for a URL that still carries a credential: one an operator
/// typed before the create-time split existed, or one echoed back at us inside
/// a remote's own error text.
///
/// Masks the login as well as the password. It cannot tell a `git@` from a
/// token (that ambiguity is why [`split_url_credentials`] refuses the shape),
/// and a masked login costs one diagnostic detail while a leaked token costs
/// the account.
pub fn mask_url_credentials(text: &str) -> String {
    const AUTHORITY_END: &[char] = &['/', '?', '#', '"', '\'', '`', '<', '>', ')', ',', ';'];

    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(marker) = rest.find("://") {
        let authority_start = marker + "://".len();
        out.push_str(&rest[..authority_start]);
        let tail = &rest[authority_start..];
        let end = tail
            .find(|c: char| c.is_whitespace() || AUTHORITY_END.contains(&c))
            .unwrap_or(tail.len());
        let authority = &tail[..end];
        // `rfind`: a literal `@` inside a password has to be percent-encoded to
        // parse at all, so the last one is the userinfo separator.
        match authority.rfind('@') {
            Some(at) => {
                out.push_str("***");
                out.push_str(&authority[at..]);
            }
            None => out.push_str(authority),
        }
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use reqwest::dns::Resolve;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    #[test]
    fn a_refused_address_is_shown_without_its_secrets() {
        for (raw, shown) in [
            (
                "https://git.lan/a?t=s3cr3t#s3cr3t",
                "url (https://git.lan/a)",
            ),
            (" https://u:s3cr3t@git.lan:81 ", "url (https://git.lan:81/)"),
            ("ldap://s3cr3t@dir.lan:389", "url (ldap://dir.lan:389)"),
            ("https://u:12/s3cr3t@git.lan", "url"),
            ("u:s3cr3t@git.lan", "url"),
            ("git.lan/?t=s3cr3t", "url"),
            ("", "url"),
        ] {
            assert_eq!(name_address("url", raw), shown, "{raw}");
        }
    }

    struct SequencedResolver {
        answers: Mutex<VecDeque<Vec<SocketAddr>>>,
        calls: Arc<AtomicUsize>,
    }

    impl SequencedResolver {
        fn new(answers: Vec<Vec<SocketAddr>>, calls: Arc<AtomicUsize>) -> Self {
            Self {
                answers: Mutex::new(answers.into()),
                calls,
            }
        }
    }

    impl reqwest::dns::Resolve for SequencedResolver {
        fn resolve(&self, _name: reqwest::dns::Name) -> reqwest::dns::Resolving {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let answer = self
                .answers
                .lock()
                .expect("scripted resolver lock poisoned")
                .pop_front();
            Box::pin(async move {
                let addrs = answer.ok_or_else(|| {
                    Box::new(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "scripted resolver has no answer left",
                    )) as DnsError
                })?;
                Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
            })
        }
    }

    #[test]
    fn classifies_v4_internal() {
        for s in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254", // cloud metadata
            "0.0.0.0",
            "255.255.255.255",
            "100.64.0.1", // CGNAT
            "224.0.0.1",  // multicast
        ] {
            let ip: IpAddr = s.parse().unwrap();
            assert!(is_forbidden_ip(ip), "{s} should be forbidden");
        }
    }

    /// Special-purpose v4 ranges that are never globally reachable
    /// (card_6a490a48d411, from the PR #14 audit).
    #[test]
    fn classifies_v4_special_purpose_ranges() {
        for s in [
            "192.0.0.8",       // IETF protocol assignments
            "198.18.0.1",      // benchmarking, low half
            "198.19.255.254",  // benchmarking, high half
            "240.0.0.1",       // reserved
            "254.255.255.255", // reserved, just below broadcast
        ] {
            let ip: IpAddr = s.parse().unwrap();
            assert!(is_forbidden_ip(ip), "{s} should be forbidden");
        }
        for s in [
            "198.17.255.255",
            "198.20.0.0",
            "192.0.1.1",
            "239.255.255.255",
        ] {
            let ip: IpAddr = s.parse().unwrap();
            // 239/8 is multicast and refused for that reason; the neighbours of
            // the new ranges stay exactly as they were.
            if s.starts_with("239.") {
                assert!(is_forbidden_ip(ip));
            } else {
                assert!(!is_forbidden_ip(ip), "{s} should be allowed");
            }
        }
    }

    /// A v6 address that carries a v4 one is judged by where the network
    /// delivers it — public through NAT64 or 6to4 is public, internal is not.
    #[test]
    fn embedded_v4_decides_nat64_and_6to4() {
        for s in [
            "64:ff9b::7f00:1",    // NAT64 → 127.0.0.1
            "64:ff9b::a9fe:a9fe", // NAT64 → 169.254.169.254
            "64:ff9b::a00:1",     // NAT64 → 10.0.0.1
            "2002:7f00:1::1",     // 6to4 → 127.0.0.1
            "2002:c0a8:101::",    // 6to4 → 192.168.1.1
        ] {
            let ip: IpAddr = s.parse().unwrap();
            assert!(is_forbidden_ip(ip), "{s} should be forbidden");
        }
        for s in ["64:ff9b::808:808", "2002:808:808::1"] {
            let ip: IpAddr = s.parse().unwrap();
            assert!(
                !is_forbidden_ip(ip),
                "{s} carries a public v4 address; an IPv6-only host behind DNS64 reaches \
                 every public remote this way"
            );
        }
    }

    /// v6 ranges refused whole, whatever they carry.
    #[test]
    fn classifies_v6_special_purpose_ranges() {
        for s in [
            "64:ff9b:1::808:808", // local-use NAT64, even with a public tail
            "64:ff9b:1:ffff::1",  // local-use NAT64, another layout
            "::808:808",          // IPv4-compatible
            "::ffff:0:808:808",   // IPv4-translated
            "100::1",             // discard-only
            "2001:0:4136:e378:8000:63bf:f7f7:f7f7", // Teredo
            "2001:2::1",          // benchmarking
            "2001:db8::1",        // documentation
            "3fff:fff::1",        // documentation (RFC 9637)
            "5f00::1",            // SRv6 SIDs
            "fec0::1",            // site-local
        ] {
            let ip: IpAddr = s.parse().unwrap();
            assert!(is_forbidden_ip(ip), "{s} should be forbidden");
        }
        for s in [
            "2001:4860:4860::8888",
            "2606:4700:4700::1111",
            "4000::1",
            "2001:3::1",
        ] {
            let ip: IpAddr = s.parse().unwrap();
            assert!(!is_forbidden_ip(ip), "{s} should be allowed");
        }
    }

    #[test]
    fn allows_v4_public() {
        for s in ["1.1.1.1", "8.8.8.8", "93.184.216.34"] {
            let ip: IpAddr = s.parse().unwrap();
            assert!(!is_forbidden_ip(ip), "{s} should be allowed");
        }
    }

    #[test]
    fn classifies_v6_internal() {
        for s in ["::1", "::", "fe80::1", "fc00::1", "fd12:3456::1", "ff02::1"] {
            let ip: IpAddr = s.parse().unwrap();
            assert!(is_forbidden_ip(ip), "{s} should be forbidden");
        }
        // IPv4-mapped loopback must fold back to the v4 check.
        let mapped: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        assert!(
            is_forbidden_ip(mapped),
            "mapped loopback should be forbidden"
        );
    }

    #[test]
    fn allows_v6_public() {
        let ip: IpAddr = "2606:4700:4700::1111".parse().unwrap();
        assert!(!is_forbidden_ip(ip), "public v6 should be allowed");
    }

    #[test]
    fn rejects_bad_scheme_and_literals() {
        assert!(check_url_static("file:///etc/passwd").is_err());
        assert!(check_url_static("ftp://example.com/x").is_err());
        assert!(check_url_static("gopher://127.0.0.1/").is_err());
        assert!(check_url_static("http://127.0.0.1/hook").is_err());
        assert!(check_url_static("http://169.254.169.254/latest/meta-data").is_err());
        assert!(check_url_static("http://[::1]/hook").is_err());
        assert!(check_url_static("http://10.0.0.5:8080/hook").is_err());
        // Public literal is fine.
        assert!(check_url_static("https://1.1.1.1/hook").is_ok());
        assert!(check_url_static("https://example.com/hook").is_ok());
    }

    #[tokio::test]
    async fn a_rebinding_resolver_never_returns_its_forbidden_second_answer() {
        let calls = Arc::new(AtomicUsize::new(0));
        let resolver = ForbiddenAddressResolver::new(SequencedResolver::new(
            vec![
                vec!["93.184.216.34:443".parse().unwrap()],
                vec!["169.254.169.254:80".parse().unwrap()],
            ],
            Arc::clone(&calls),
        ));

        let first = resolver
            .resolve("rebind.test".parse().unwrap())
            .await
            .expect("the public answer should reach the connector")
            .collect::<Vec<_>>();
        assert_eq!(first, vec!["93.184.216.34:443".parse().unwrap()]);

        let error = match resolver.resolve("rebind.test".parse().unwrap()).await {
            Ok(_) => panic!("the rebinding answer reached the connector"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("169.254.169.254"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn reqwest_connects_only_to_the_answer_checked_by_its_resolver() {
        let public_listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = public_listener.local_addr().unwrap().port();
        let rebound_ip = Ipv4Addr::new(127, 0, 0, 2);
        let rebound_listener = tokio::net::TcpListener::bind((rebound_ip, port))
            .await
            .unwrap();

        let public_request = tokio::spawn(async move {
            let (mut stream, _) = public_listener.accept().await.unwrap();
            let mut request = [0_u8; 1024];
            let read = stream.read(&mut request).await.unwrap();
            assert!(String::from_utf8_lossy(&request[..read]).starts_with("GET /hook HTTP/1.1"));
            stream
                .write_all(
                    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            stream.shutdown().await.unwrap();
        });

        let calls = Arc::new(AtomicUsize::new(0));
        let resolver = SequencedResolver::new(
            vec![
                vec![SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0)],
                vec![SocketAddr::new(rebound_ip.into(), 0)],
            ],
            Arc::clone(&calls),
        );
        // Loopback stands in for a reachable public address in this live test;
        // production `is_forbidden_ip` coverage above proves the real policy.
        // The second loopback address stands in for the rebinding target.
        let test_classifier: fn(IpAddr) -> bool =
            |ip| ip == IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
        let client = ssrf_safe_client_builder(ForbiddenAddressResolver::with_classifier(
            resolver,
            test_classifier,
        ))
        .build()
        .unwrap();
        let url = format!("http://rebind.test:{port}/hook");

        let response = client.get(&url).send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);
        public_request.await.unwrap();

        client
            .get(&url)
            .send()
            .await
            .expect_err("the second DNS answer must be rejected before connect");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), rebound_listener.accept())
                .await
                .is_err(),
            "the connector reached the forbidden rebound address"
        );
    }

    // ── Git-remote guard ────────────────────────────────────────────────────

    #[test]
    fn git_url_rejects_dangerous_schemes_and_local_paths() {
        // Local-file / transport-helper / other transports — refused outright.
        assert!(check_git_url_static("file:///etc/passwd").is_err());
        assert!(check_git_url_static("ext::sh -c 'id'").is_err());
        assert!(check_git_url_static("ftp://example.com/repo.git").is_err());
        // Bare local path (no scheme, no host:) — no remote host.
        assert!(check_git_url_static("/srv/git/repo.git").is_err());
        assert!(check_git_url_static("./relative/repo.git").is_err());
        assert!(check_git_url_static("").is_err());
    }

    #[test]
    fn git_url_rejects_internal_ip_literals() {
        for s in [
            "https://127.0.0.1/r.git",
            "http://169.254.169.254/r.git", // cloud metadata
            "git://10.0.0.5/r.git",
            "ssh://git@192.168.1.1/r.git",
            "git://[::1]/r.git",
            "https://[fd00::1]/r.git",
        ] {
            assert!(check_git_url_static(s).is_err(), "{s} should be rejected");
        }
    }

    #[test]
    fn git_url_allows_public_forms() {
        for s in [
            "https://github.com/owner/repo.git",
            "http://example.com/repo.git",
            "git://example.com/repo.git",
            "https://1.1.1.1/repo.git", // public IP literal
        ] {
            assert!(check_git_url_static(s).is_ok(), "{s} should be allowed");
        }
    }

    /// The parser takes line breaks and tabs out of an address and says nothing,
    /// so the address it approves is not the one git is given.
    #[tokio::test]
    async fn a_git_address_with_a_control_character_is_refused() {
        let trusted =
            crate::import::trust::TrustedImportOrigins::parse(&["https://127.0.0.1".to_string()])
                .unwrap();
        for control in ['\r', '\n', '\t', '\0', '\u{1b}', '\u{7f}'] {
            let address = |host: &str| format!("https://{host}/owner/re{control}po.git");
            let public = address("1.1.1.1");
            let private = address("127.0.0.1");
            for (door, refused) in [
                ("static", check_git_url_static(&public)),
                ("guarded", guard_git_url(&public).await.map(drop)),
                ("trusted static", trusted.check_url_static(&private)),
                ("trusted", trusted.git_destination(&private).await.map(drop)),
            ] {
                let error = refused.expect_err(&format!("{door}: {control:?} was let through"));
                assert!(
                    error.is::<crate::error::InvalidRequest>(),
                    "{door}: {error:#}"
                );
                let shown = format!("{error:#}");
                assert!(shown.contains("control character"), "{door}: {shown}");
                assert!(!shown.contains(control), "{door}: {shown:?}");
            }
        }

        // What surrounds an address pasted with its line break is cut off by
        // everybody who reads it.
        let pasted = " https://1.1.1.1/owner/repo.git\r\n";
        check_git_url_static(pasted).unwrap();
        let remote = guard_git_url(pasted).await.unwrap();
        assert_eq!(remote.url(), "https://1.1.1.1/owner/repo.git");
    }

    #[test]
    fn git_url_rejects_ssh_and_scp_like_remotes_explicitly() {
        for remote in [
            "ssh://git@example.com:22/owner/repo.git",
            "git@github.com:owner/repo.git",
        ] {
            let error = check_git_url_static(remote).expect_err("ssh must be disabled");
            let rendered = format!("{error:#}");
            assert!(
                rendered.contains("scheme 'ssh' not allowed"),
                "the rejection did not explain the disabled transport: {rendered}"
            );
        }
    }

    // ── Credentials inside the URL ──────────────────────────────────────────

    #[test]
    fn a_user_password_url_is_split_into_a_bare_url_and_its_two_halves() {
        let split = split_url_credentials("https://sync-bot:ghp_SECRET@example.com/o/r.git")
            .expect("a `user:password@` URL is the shape that can be stored safely");

        assert_eq!(split.url, "https://example.com/o/r.git");
        assert_eq!(
            split.url_without_secret,
            "https://sync-bot@example.com/o/r.git"
        );
        assert_eq!(split.username.as_deref(), Some("sync-bot"));
        assert_eq!(split.password.as_deref(), Some("ghp_SECRET"));
        // Neither rewritten form may still carry the secret — that is the whole
        // point of the split.
        assert!(!split.url.contains("ghp_SECRET"));
        assert!(!split.url_without_secret.contains("ghp_SECRET"));
    }

    #[test]
    fn a_percent_encoded_password_is_decoded_back_to_what_was_typed() {
        // `@` and `/` only survive a URL encoded; storing the encoded form would
        // hand git a credential the remote rejects.
        let split = split_url_credentials("https://bot:p%40ss%2Fword@example.com/r.git").unwrap();
        assert_eq!(split.password.as_deref(), Some("p@ss/word"));
    }

    #[test]
    fn a_url_without_a_credential_is_returned_untouched() {
        for raw in [
            "https://example.com/o/r.git",
            "git@github.com:owner/repo.git", // scp-like: an ssh login, no secret
            "ssh://git@example.com/o/r.git", // ditto, in URL form
            "git://example.com/r.git",
        ] {
            let split = split_url_credentials(raw).expect("no credential to reject");
            assert!(!split.is_present(), "{raw} was treated as carrying one");
            assert_eq!(split.url, raw);
            assert_eq!(split.url_without_secret, raw);
        }
    }

    #[test]
    fn a_lone_userinfo_on_http_is_refused_rather_than_guessed() {
        // `https://<token>@host/…` is GitHub's documented paste form, and it is
        // also what a login name looks like. Storing it as a username would put
        // a token in a plaintext column; storing it as a password would break a
        // login. The operator is asked instead.
        let error = split_url_credentials("https://ghp_SECRET@github.com/o/r.git")
            .expect_err("an ambiguous credential must not be stored");
        let rendered = format!("{error:#}");
        assert!(
            rendered.contains("password field"),
            "the rejection must say what to do instead: {rendered}"
        );
        assert!(
            !rendered.contains("ghp_SECRET"),
            "the rejection quoted the credential back: {rendered}"
        );
    }

    #[test]
    fn a_password_on_a_transport_that_cannot_use_one_is_refused() {
        let error = split_url_credentials("ssh://git:hunter2@example.com/o/r.git")
            .expect_err("git never uses a password from an ssh URL");
        assert!(format!("{error:#}").contains("ssh"));
    }

    #[test]
    fn the_lenient_strip_never_refuses_a_stored_row() {
        // A lone userinfo — refused on the way in, still has to be taken out of
        // a row written before that check existed.
        let lifted = strip_url_credentials("https://ghp_SECRET@github.com/o/r.git");
        assert_eq!(lifted.url, "https://github.com/o/r.git");
        assert_eq!(lifted.username.as_deref(), Some("ghp_SECRET"));
        assert_eq!(lifted.password, None);

        // An ssh login stays in the URL; only the password is worth lifting.
        let lifted = strip_url_credentials("ssh://git:hunter2@example.com/o/r.git");
        assert_eq!(lifted.url, "ssh://git@example.com/o/r.git");
        assert_eq!(lifted.username, None);
        assert_eq!(lifted.password.as_deref(), Some("hunter2"));
    }

    #[test]
    fn masking_removes_the_userinfo_and_keeps_the_rest_of_the_message() {
        assert_eq!(
            mask_url_credentials(
                "fatal: could not read from https://bot:ghp_SECRET@example.com/o/r.git"
            ),
            "fatal: could not read from https://***@example.com/o/r.git"
        );
        // Several URLs in one message, and one without a credential.
        assert_eq!(
            mask_url_credentials("a https://u:p@a.example/x and b https://b.example/y"),
            "a https://***@a.example/x and b https://b.example/y"
        );
        // Idempotent: masking an already-masked message changes nothing.
        let once = mask_url_credentials("https://u:p@host/x");
        assert_eq!(mask_url_credentials(&once), once);
        // Nothing that looks like a URL: untouched.
        assert_eq!(mask_url_credentials("no urls here"), "no urls here");
        // A `@` after the authority (an e-mail in a path) is not userinfo.
        assert_eq!(
            mask_url_credentials("https://example.com/u/a@b.com"),
            "https://example.com/u/a@b.com"
        );
    }

    #[test]
    fn a_rejected_remote_is_quoted_back_without_its_credential() {
        // `ext::` is refused for what it is; the refusal must not repeat the
        // token that was sitting in the URL.
        let error = check_git_url_static("ext::https://u:ghp_SECRET@example.com/r.git")
            .expect_err("ext:: is not an allowed transport");
        assert!(!format!("{error:#}").contains("ghp_SECRET"));
    }

    #[tokio::test]
    async fn guard_git_url_blocks_internal_targets() {
        assert!(guard_git_url("https://127.0.0.1/r.git").await.is_err());
        assert!(guard_git_url("git://[::1]/r.git").await.is_err());
        // `localhost` is a domain, caught only by the DNS-resolution stage.
        assert!(guard_git_url("http://localhost/r.git").await.is_err());
        assert!(guard_git_url("git@localhost:owner/repo.git").await.is_err());
        // Public IP literal passes without DNS.
        assert!(guard_git_url("https://1.1.1.1/r.git").await.is_ok());
    }

    /// A proxy would look the host up itself, and the check of the address
    /// would be of one nobody connects to.
    #[tokio::test]
    async fn an_address_a_user_named_is_never_reached_through_a_proxy() {
        let Some(port) = crate::test_support::past_the_proxy_to().await else {
            return crate::test_support::assert_goes_past_a_proxy(
                "net::tests::an_address_a_user_named_is_never_reached_through_a_proxy",
            );
        };
        let resolver = SequencedResolver::new(
            vec![vec![SocketAddr::from(([127, 0, 0, 1], 0))]],
            Arc::new(AtomicUsize::new(0)),
        );
        let answer = ssrf_bound_outbound_client_builder_with_resolver(resolver, |_| false)
            .build()
            .unwrap()
            .get(format!("http://hooks.example.test:{port}/"))
            .send()
            .await
            .unwrap();
        assert_eq!(answer.status(), 200);
    }
}
