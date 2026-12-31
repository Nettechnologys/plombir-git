//! Git Smart Protocol V2 implementation.
//!
//! Protocol V2 improves upon V1 with:
//! - Stateless-friendly design
//! - On-demand ref fetching (ls-refs command)
//! - Clearer command/capability negotiation
//!
//! Shallow/deepen and partial-clone filters are advertised after end-to-end
//! implementation and real Git client coverage.
//!
//! Reference: <https://git-scm.com/docs/protocol-v2>

use std::collections::{BTreeSet, BinaryHeap, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use gix::ObjectId;
use tokio::io::{split, AsyncRead, AsyncWrite, BufReader};

use super::receive_pack::InterruptOnDrop;
use super::upload_pack::validated_oid;
use super::{pack_stream, ClientRefusal, ServedRepository};
use crate::pkt_line::{read_pkt_line, write_flush, write_pkt_line, PktLine};
use crate::sideband;

/// V2 Protocol constants
pub const PROTOCOL_VERSION: &str = "2";

/// Capabilities that Plombir Git currently implements end to end.
///
/// Keep HTTP and SSH advertisements sourced from this list. Unsupported fetch
/// features must not be appended here until `handle_fetch` implements them.
pub const ADVERTISED_CAPABILITIES: &[&str] = &[
    "agent=plombir-git/0.1",
    caps::LS_REFS,
    caps::FETCH_SHALLOW,
    "object-format=sha1",
    caps::SERVER_OPTION,
];

/// V2 Capability names
pub mod caps {
    /// Agent capability - identifies server version
    pub const AGENT: &str = "agent";
    /// Object format (sha1 for now)
    pub const OBJECT_FORMAT: &str = "object-format";
    /// List refs command
    pub const LS_REFS: &str = "ls-refs";
    /// Fetch command
    pub const FETCH: &str = "fetch";
    /// Fetch command with shallow/deepen and partial-clone filter support
    pub const FETCH_SHALLOW: &str = "fetch=shallow filter";
    /// Server option capability
    pub const SERVER_OPTION: &str = "server-option";
    /// Session identifier
    pub const SESSION_ID: &str = "session-id";
}

/// Sideband channel constants (inherited from V1)
pub mod sideband_channel {
    pub const DATA: u8 = 1;
    pub const PROGRESS: u8 = 2;
    pub const ERROR: u8 = 3;
}

/// Handle Protocol V2 for a single bidirectional stream (SSH mode).
pub async fn handle_v2_stream<S>(repo: &impl ServedRepository, stream: &mut S) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // We need to use two separate mutable references, so we use RefCell
    // or we can just use the same impl but duplicated for stream mode
    handle_v2_stream_impl(repo, stream).await
}

/// Handle Protocol V2 HTTP POST request (command-only, no capability advertisement).
///
/// In Smart HTTP mode, the capability advertisement was already sent in the
/// GET /info/refs response. The POST request only contains the command
/// (ls-refs or fetch), so we skip sending the advertisement and directly
/// process the command.
pub async fn handle_v2_http<R, W>(repo: &impl ServedRepository, reader: R, writer: W) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut reader = BufReader::new(reader);
    let mut writer = writer;

    // No capability advertisement — it was sent in the info/refs GET response.
    // One command and no more, like git's own `--stateless-rpc`: what a request may
    // cost is limited for each command.
    let command = read_command_request(&mut reader).await;
    match super::tell_client_of_refusal(&mut writer, command).await? {
        CommandRequest::LsRefs {
            ref_patterns,
            peel,
            symrefs,
            unborn,
            server_options,
        } => {
            tracing::debug!(
                patterns = ?ref_patterns,
                peel,
                symrefs,
                "Processing ls-refs command (HTTP V2)"
            );
            handle_ls_refs(
                repo,
                &mut writer,
                &ref_patterns,
                peel,
                symrefs,
                unborn,
                &server_options,
            )
            .await?;
        }
        CommandRequest::Fetch {
            wants,
            haves,
            shallow,
            filter,
            done,
            pack,
        } => {
            tracing::debug!(
                wants = wants.len(),
                haves = haves.len(),
                shallows = shallow.shallows.len(),
                done,
                "Processing fetch command (HTTP V2)"
            );
            handle_fetch(
                repo,
                &mut writer,
                &wants,
                &haves,
                &shallow,
                &filter,
                done,
                pack,
            )
            .await?;
        }
        CommandRequest::Flush => {
            tracing::debug!("The request brings no command (HTTP V2)");
        }
    }

    Ok(())
}

/// Internal: Protocol V2 for single bidirectional stream (SSH mode).
///
/// Uses tokio::io::split to separate the stream into read/write halves,
/// so we can use BufReader on the read half for efficient pkt-line parsing
/// while keeping the write half independent.
async fn handle_v2_stream_impl<S>(repo: &impl ServedRepository, stream: &mut S) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // Split the bidirectional stream into independent read/write halves.
    let (read_half, mut write_half) = split(stream);

    // Send capability advertisement on the write half
    send_capability_advertisement(&mut write_half).await?;

    // BufReader on the read half for efficient pkt-line parsing.
    // We reuse the same BufReader across loop iterations to preserve its buffer.
    let mut reader = BufReader::new(read_half);

    // Command processing loop - V2 allows command multiplexing.
    // We read the command first (storing the result), then match on it,
    // so that the mutable borrow of `reader` ends before the match arms execute.
    loop {
        let command = read_command_request(&mut reader).await;
        let command = super::tell_client_of_refusal(&mut write_half, command).await?;

        match command {
            CommandRequest::LsRefs {
                ref_patterns,
                peel,
                symrefs,
                unborn,
                server_options,
            } => {
                tracing::debug!(
                    patterns = ?ref_patterns,
                    peel,
                    symrefs,
                    "Processing ls-refs command (SSH V2)"
                );
                handle_ls_refs(
                    repo,
                    &mut write_half,
                    &ref_patterns,
                    peel,
                    symrefs,
                    unborn,
                    &server_options,
                )
                .await?;
            }
            CommandRequest::Fetch {
                wants,
                haves,
                shallow,
                filter,
                done,
                pack,
            } => {
                tracing::debug!(
                    wants = wants.len(),
                    haves = haves.len(),
                    shallows = shallow.shallows.len(),
                    done,
                    "Processing fetch command (SSH V2)"
                );
                handle_fetch(
                    repo,
                    &mut write_half,
                    &wants,
                    &haves,
                    &shallow,
                    &filter,
                    done,
                    pack,
                )
                .await?;
            }
            CommandRequest::Flush => {
                // Empty flush packet signals end of commands
                tracing::debug!("Received command flush - closing connection (SSH V2)");
                break;
            }
        }
    }

    Ok(())
}

/// Send the Protocol V2 capability advertisement.
/// This is the first thing sent after version negotiation.
pub async fn send_capability_advertisement<W: AsyncWrite + Unpin>(writer: &mut W) -> Result<()> {
    // Protocol version line
    write_pkt_line(writer, &PktLine::text("version 2")).await?;

    for capability in ADVERTISED_CAPABILITIES {
        write_pkt_line(writer, &PktLine::text(capability)).await?;
    }

    // End of capabilities
    write_flush(writer).await?;

    tracing::debug!("Sent Protocol V2 capability advertisement");
    Ok(())
}

/// The pack-shaping arguments of a v2 `fetch`. Both default to off: in v2
/// they are things the client asks for, not things the server assumes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FetchPackOptions {
    /// `thin-pack`: deltas may name bases the client already has.
    pub thin: bool,
    /// `ofs-delta`: deltas may address their base by pack offset.
    pub ofs_delta: bool,
}

/// Command request types in Protocol V2
#[derive(Debug)]
pub enum CommandRequest {
    LsRefs {
        ref_patterns: Vec<String>,
        peel: bool,
        symrefs: bool,
        unborn: bool,
        server_options: Vec<String>,
    },
    Fetch {
        wants: Vec<String>,
        haves: Vec<String>,
        shallow: ShallowRequest,
        filter: Option<String>,
        done: bool,
        /// What the client's `thin-pack` / `ofs-delta` arguments allow the
        /// pack to contain.
        pack: FetchPackOptions,
    },
    /// Empty flush packet signals end of commands
    Flush,
}

/// What a fetch says about the client's shallow boundaries and the depth it
/// wants — the same lines in protocol v2's `fetch` arguments and in a v0/v1
/// upload-pack request, so both read them here and answer them with
/// [`build_shallow_update`].
#[derive(Clone, Debug, Default)]
pub struct ShallowRequest {
    shallows: Vec<String>,
    deepen: Option<u32>,
    pub(super) deepen_relative: bool,
    deepen_since: Option<i64>,
    deepen_not: Vec<String>,
}

impl ShallowRequest {
    /// Take one `shallow` / `deepen` / `deepen-since` / `deepen-not` line.
    /// `Ok(false)` when the line is none of them.
    pub(super) fn read_line(&mut self, line: &str) -> Result<bool> {
        if let Some(shallow) = line.strip_prefix("shallow ") {
            self.shallows.push(validated_oid(shallow)?);
        } else if let Some(depth) = line.strip_prefix("deepen ") {
            self.deepen = Some(
                depth
                    .parse()
                    .map_err(|_| ClientRefusal::new("invalid deepen value"))?,
            );
        } else if let Some(timestamp) = line.strip_prefix("deepen-since ") {
            self.deepen_since = Some(
                timestamp
                    .parse()
                    .map_err(|_| ClientRefusal::new("invalid deepen-since value"))?,
            );
        } else if let Some(revision) = line.strip_prefix("deepen-not ") {
            self.deepen_not.push(validated_deepen_not(revision)?);
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    /// Refuse a combination no client sends and no answer can be computed for.
    pub(super) fn validate(&self) -> Result<()> {
        if self.deepen == Some(0) {
            return Err(ClientRefusal::new("deepen depth must be greater than zero").into());
        }
        if self.deepen_relative && self.deepen.is_none() {
            return Err(ClientRefusal::new("deepen-relative requires deepen").into());
        }
        if self.deepen.is_some() && (self.deepen_since.is_some() || !self.deepen_not.is_empty()) {
            return Err(ClientRefusal::new(
                "deepen cannot be combined with deepen-since or deepen-not",
            )
            .into());
        }
        Ok(())
    }
}

/// Read a Protocol V2 command request.
/// Format:
///   command=<cmd>
///   capability=<cap>
///   ...
///   0001 (delimiter)
///   command-args...
///   0000 (flush)
async fn read_command_request<R: AsyncRead + Unpin>(reader: &mut R) -> Result<CommandRequest> {
    let (command, args) = match read_command_frames(reader).await? {
        CommandFrames::Flush => return Ok(CommandRequest::Flush),
        CommandFrames::Command { command, args } => (command, args),
    };

    let cmd = match command {
        Some(c) => c,
        None => return Ok(CommandRequest::Flush),
    };

    // Parse based on command type
    match cmd.as_str() {
        "ls-refs" => Ok(parse_ls_refs_args(&args)),
        "fetch" => parse_fetch_args(&args),
        // Whatever else, the client was not offered it. What one that is not named
        // here would answer has to be held to what a fetch may ask for.
        _ => Err(ClientRefusal::new("unsupported protocol v2 command").into()),
    }
}

/// Outcome of reading the framed header + args of a Protocol V2 command.
#[derive(Debug)]
enum CommandFrames {
    /// An empty flush or response-end — the caller should return `Flush`.
    Flush,
    /// The parsed frames: the `command=` line and the args section (after the
    /// `0001` delimiter). The header's capability lines (`agent=`,
    /// `object-format=`, ...) count toward the limits but steer nothing: every
    /// option a command can ask for is one of its arguments.
    Command {
        command: Option<String>,
        args: Vec<String>,
    },
}

/// Read the pkt-line frames of one command request, splitting the header
/// (command + capabilities) from the args section at the `0001` delimiter.
async fn read_command_frames<R: AsyncRead + Unpin>(reader: &mut R) -> Result<CommandFrames> {
    read_command_frames_with_limits(
        reader,
        super::MAX_NEGOTIATION_ENTRIES,
        super::MAX_NEGOTIATION_INPUT_BYTES,
    )
    .await
}

async fn read_command_frames_with_limits<R: AsyncRead + Unpin>(
    reader: &mut R,
    max_entries: usize,
    max_bytes: usize,
) -> Result<CommandFrames> {
    let mut command = None;
    let mut args = Vec::new();
    let mut found_delimiter = false;
    let mut data_frames = 0_usize;
    let mut input_bytes = 0_usize;

    loop {
        let pkt = read_pkt_line(reader).await?;

        match pkt {
            PktLine::Flush => {
                if found_delimiter {
                    // End of request after delimiter
                    break;
                } else {
                    // Empty flush means end of commands
                    return Ok(CommandFrames::Flush);
                }
            }
            PktLine::Delim => {
                found_delimiter = true;
            }
            PktLine::ResponseEnd => {
                // End of stateless response
                return Ok(CommandFrames::Flush);
            }
            PktLine::Data(bytes) => {
                if data_frames >= max_entries {
                    return Err(ClientRefusal::new(
                        "protocol v2 negotiation exceeds the configured entry limit",
                    )
                    .into());
                }
                data_frames += 1;
                input_bytes = input_bytes
                    .checked_add(bytes.len())
                    .filter(|size| *size <= max_bytes)
                    .ok_or_else(|| {
                        ClientRefusal::new(
                            "protocol v2 negotiation exceeds the configured byte limit",
                        )
                    })?;
                let line = String::from_utf8_lossy(&bytes);
                let line = line.trim_end_matches('\n');

                if !found_delimiter {
                    // Capability negotiation phase
                    if let Some(cmd) = line.strip_prefix("command=") {
                        command = Some(cmd.to_string());
                    }
                } else {
                    // Command arguments phase
                    args.push(line.to_string());
                }
            }
        }
    }

    Ok(CommandFrames::Command { command, args })
}

/// Parse the args section of an `ls-refs` command.
fn parse_ls_refs_args(args: &[String]) -> CommandRequest {
    let mut ref_patterns = Vec::new();
    let mut peel = false;
    let mut symrefs = false;
    let mut unborn = false;
    let mut server_options = Vec::new();

    for arg in args {
        if let Some(pattern) = arg.strip_prefix("ref-prefix ") {
            ref_patterns.push(pattern.to_string());
        } else if *arg == "peel" {
            peel = true;
        } else if *arg == "symrefs" {
            symrefs = true;
        } else if *arg == "unborn" {
            unborn = true;
        } else if let Some(opt) = arg.strip_prefix("server-option=") {
            server_options.push(opt.to_string());
        }
    }

    CommandRequest::LsRefs {
        ref_patterns,
        peel,
        symrefs,
        unborn,
        server_options,
    }
}

/// Parse the args section of a `fetch` command.
///
/// Protocol V2 fetch: want/have/done are in the ARGS section (after 0001 delimiter),
/// while capabilities are in the header section (before 0001 delimiter).
/// Bug note: earlier version incorrectly parsed args from `capabilities`.
fn parse_fetch_args(args: &[String]) -> Result<CommandRequest> {
    let mut wants = Vec::new();
    let mut haves = Vec::new();
    let mut shallow = ShallowRequest::default();
    let mut filter = None;
    let mut done = false;
    let mut pack = FetchPackOptions::default();

    for arg in args {
        if let Some(want) = arg.strip_prefix("want ") {
            wants.push(validated_oid(want)?);
        } else if let Some(have) = arg.strip_prefix("have ") {
            haves.push(validated_oid(have)?);
        } else if *arg == "deepen-relative" {
            // An argument in v2; in v0/v1 the same request is a capability.
            shallow.deepen_relative = true;
        } else if shallow.read_line(arg)? {
        } else if let Some(f) = arg.strip_prefix("filter ") {
            filter = Some(f.to_string());
        } else if *arg == "done" {
            done = true;
        } else if *arg == "thin-pack" {
            pack.thin = true;
        } else if *arg == "ofs-delta" {
            pack.ofs_delta = true;
        }
    }

    Ok(CommandRequest::Fetch {
        wants,
        haves,
        shallow,
        filter,
        done,
        pack,
    })
}

/// The longest `deepen-not` value accepted; a ref name is far shorter.
const MAX_DEEPEN_NOT_LEN: usize = 255;

/// What `deepen-not` may name: a full object id, or a ref name as
/// `git clone --shallow-exclude=<ref>` sends it. The value is later placed on a
/// `rev-list` command line, so what git would read as an option or as a
/// revision expression (`^`, `~`, `..`, `@{`, `:` and the like) is refused
/// here, and `load_commit_graph` spells it so that it is no option as a second
/// layer.
fn validated_deepen_not(revision: &str) -> Result<String> {
    let acceptable = !revision.is_empty()
        && revision.len() <= MAX_DEEPEN_NOT_LEN
        && !revision.starts_with('-')
        && !revision.contains("..")
        && !revision.contains("@{")
        && !revision.chars().any(|character| {
            character.is_whitespace()
                || character.is_control()
                || matches!(character, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
        });
    if acceptable {
        Ok(revision.to_string())
    } else {
        Err(ClientRefusal::new("invalid deepen-not value").into())
    }
}

/// The prefixes a client names, to be found among without a look at each: it may
/// name as many as there are refs.
struct Prefixes(Vec<String>);

impl Prefixes {
    fn new(mut prefixes: Vec<String>) -> Self {
        prefixes.sort_unstable();
        // One that begins with another adds nothing to it, and follows it here.
        prefixes.dedup_by(|longer, kept| longer.starts_with(kept.as_str()));
        Self(prefixes)
    }

    /// Whether `name` begins with one of them. Only the last that is not behind
    /// it in their order can be the one.
    fn begin(&self, name: &str) -> bool {
        let behind = self.0.partition_point(|prefix| prefix.as_str() <= name);
        behind > 0 && name.starts_with(&self.0[behind - 1])
    }
}

/// Handle the ls-refs command.
/// Sends ref advertisements based on client request.
///
/// Protocol V2 ls-refs response format per ref:
///   `<sha> <refname>[ symref-target:<target>][ peeled:<peeled-sha>]`
///
/// Key correctness points:
/// - ref-prefix filters: only send refs whose name starts with a requested prefix
/// - symrefs: HEAD needs `symref-target:refs/heads/<branch>` appended
/// - peel: annotated tags need `peeled:<commit-sha>` appended
/// - unborn: if HEAD points to a non-existent branch, send `unborn HEAD symref-target:<branch>`
/// - No duplicate HEAD: `list_refs` already handles HEAD via symbolic ref resolution,
///   so we don't add a second HEAD entry here
async fn handle_ls_refs<W: AsyncWrite + Unpin>(
    repo: &impl ServedRepository,
    writer: &mut W,
    ref_patterns: &[String],
    peel: bool,
    symrefs: bool,
    unborn: bool,
    _server_options: &[String],
) -> Result<()> {
    let outcome = ls_refs_response(repo, writer, ref_patterns, peel, symrefs, unborn).await;
    super::tell_client_of_refusal(writer, outcome).await
}

async fn ls_refs_response<W: AsyncWrite + Unpin>(
    repo: &impl ServedRepository,
    writer: &mut W,
    ref_patterns: &[String],
    peel: bool,
    symrefs: bool,
    unborn: bool,
) -> Result<()> {
    struct RefData {
        lines: Vec<String>,
        unborn_line: Option<String>,
    }

    let repo_path = repo.path().to_path_buf();
    let ref_patterns = ref_patterns.to_vec();
    let ref_data = crate::ref_advertisement::run_blocking_ref_read(move || {
        // Opened once for the whole answer: a repository may have thousands of
        // tags to peel.
        let repo = crate::ref_advertisement::open(&repo_path)
            .context("failed to collect references for ls-refs")?;
        let advertisement = crate::ref_advertisement::collect_for_clients_from(&repo, &repo_path)
            .context("failed to collect references for ls-refs")?;

        let mut ref_entries: Vec<(String, String, Option<String>)> = Vec::new();
        let head_target = if symrefs {
            advertisement.head_target.clone()
        } else {
            None
        };

        let unborn_line = match advertisement.head_oid {
            Some(head_oid) => {
                ref_entries.push((head_oid, "HEAD".to_string(), head_target.clone()));
                None
            }
            None if unborn => head_target
                .as_ref()
                .map(|target| format!("unborn HEAD symref-target:{target}")),
            None => None,
        };

        for (oid, refname) in advertisement.refs {
            ref_entries.push((oid, refname, None));
        }

        if !ref_patterns.is_empty() {
            let prefixes = Prefixes::new(ref_patterns);
            ref_entries.retain(|(_, refname, _)| prefixes.begin(refname));
        }

        let mut lines = Vec::with_capacity(ref_entries.len());
        for (sha, refname, symref_target) in &ref_entries {
            let mut line = format!("{} {}", sha, refname);

            // Append symref-target if client requested and we have one
            if symrefs {
                if let Some(target) = symref_target {
                    line.push_str(&format!(" symref-target:{}", target));
                }
            }

            // Append peeled SHA for annotated tags if client requested
            if peel && refname.starts_with("refs/tags/") {
                let peeled = get_tag_peel(&repo, sha)
                    .with_context(|| format!("failed to peel advertised tag `{refname}`"))?;
                // Only append if the peeled SHA differs from the tag object SHA
                // (i.e., it's actually an annotated tag pointing to a commit)
                if peeled != sha.as_str() {
                    line.push_str(&format!(" peeled:{}", peeled));
                }
            }

            lines.push(line);
        }
        Ok(RefData { lines, unborn_line })
    })
    .await;
    repo.still_in_place().await?;
    let ref_data = ref_data?;

    if let Some(line) = &ref_data.unborn_line {
        write_pkt_line(writer, &PktLine::text(line)).await?;
    }
    for line in &ref_data.lines {
        write_pkt_line(writer, &PktLine::text(line)).await?;
    }

    // End of refs
    write_flush(writer).await?;

    tracing::debug!(refs = ref_data.lines.len(), "Sent ls-refs response (V2)");
    Ok(())
}

/// Handle the fetch command.
/// Negotiates common commits and sends packfile.
///
/// Protocol V2 fetch response format:
///   packfile section with sideband multiplexing:
///   - Band 1: pack data
///   - Band 2: progress messages
///   - Band 3: error messages
///
/// A request refused on the client's account reaches it as an `ERR` packet.
#[allow(clippy::too_many_arguments)]
async fn handle_fetch<W: AsyncWrite + Unpin>(
    repo: &impl ServedRepository,
    writer: &mut W,
    wants: &[String],
    haves: &[String],
    shallow: &ShallowRequest,
    filter: &Option<String>,
    done: bool,
    pack: FetchPackOptions,
) -> Result<()> {
    let outcome = fetch_response(repo, writer, wants, haves, shallow, filter, done, pack).await;
    super::tell_client_of_refusal(writer, outcome).await
}

#[allow(clippy::too_many_arguments)]
async fn fetch_response<W: AsyncWrite + Unpin>(
    repo: &impl ServedRepository,
    writer: &mut W,
    wants: &[String],
    haves: &[String],
    shallow: &ShallowRequest,
    filter: &Option<String>,
    done: bool,
    pack: FetchPackOptions,
) -> Result<()> {
    use sideband::{write_sideband_flush, write_sideband_progress};

    validate_fetch_features(shallow, filter)?;
    let negotiated = negotiate_fetch(repo.path(), wants, haves, shallow).await;
    repo.still_in_place().await?;
    // The wants are settled, so nothing is asked of the repository's address any more.
    let (shallow_update, common) = negotiated?;

    // Check if client supports sideband (Protocol V2 fetch always uses sideband)
    let use_sideband = true; // V2 fetch always uses sideband per spec

    if wants.is_empty() {
        // Nothing to send
        write_pkt_line(writer, &PktLine::text("packfile")).await?;
        write_flush(writer).await?;
        return Ok(());
    }

    // Protocol V2 fetch response starts with section headers. A request carrying
    // `done` must proceed directly to the packfile section: the client treats an
    // acknowledgments section without `ready` followed by another section as a
    // protocol violation. During negotiation, advertise `ready` inside the
    // acknowledgments section before delimiting the following packfile section.
    // Only the haves this repository holds may reach `pack-objects`: it dies
    // on `^<oid>` of an object it cannot find, so a client with commits of its
    // own — the ordinary case — failed its fetch the moment a common one
    // arrived in the same round and the server answered `ready`.
    if needs_acknowledgments(haves, done) && !write_acknowledgments(writer, &common).await? {
        return Ok(());
    }

    if let Some(update) = &shallow_update {
        if !update.response_lines.is_empty() {
            write_pkt_line(writer, &PktLine::text("shallow-info")).await?;
            for line in &update.response_lines {
                write_pkt_line(writer, &PktLine::text(line)).await?;
            }
            write_pkt_line(writer, &PktLine::Delim).await?;
        }
    }

    // Send packfile section header
    write_pkt_line(writer, &PktLine::text("packfile")).await?;

    // The progress line moves ahead of generation: the pack is now streamed as
    // git produces it, so there is no "after the pack, before the pack was
    // sent" moment left to write it in.
    if use_sideband {
        write_sideband_progress(writer, "Enumerating objects: done.\n").await?;
    }

    // Generate packfile for the requested objects, excluding known haves, and
    // forward it band-1 chunk by band-1 chunk.
    let pack_size = stream_packfile(
        repo.path(),
        writer,
        wants,
        &common,
        shallow,
        shallow_update.as_ref(),
        filter.as_deref(),
        use_sideband,
        pack,
    )
    .await?;

    if use_sideband {
        // Send done progress
        write_sideband_progress(writer, "Done.\n").await?;

        // End sideband with flush
        write_sideband_flush(writer).await?;
    } else {
        write_flush(writer).await?;
    }

    tracing::info!(
        pack_size,
        wants = wants.len(),
        haves = haves.len(),
        "Sent V2 fetch packfile"
    );
    Ok(())
}

/// What a fetch reads before it is answered: whether it may have its `wants`, its shallow
/// boundaries, and which of its `haves` are here.
async fn negotiate_fetch(
    repo_path: &Path,
    wants: &[String],
    haves: &[String],
    shallow: &ShallowRequest,
) -> Result<(Option<ShallowUpdate>, Vec<String>)> {
    // A want the advertisement did not offer is refused, as over v0/v1: the
    // tip of a server-private ref, or a commit a force push left behind, is
    // not the client's to fetch by SHA (card_ad83ad72d14a).
    super::want_check::check_wants(repo_path, wants).await?;
    // Both rev-list and object database reads can take arbitrarily long on a
    // client-selected history. Keep the whole synchronous negotiation phase on
    // a blocking worker and return only owned response data to the async task.
    let (path, wants, haves, shallow) = (
        repo_path.to_path_buf(),
        wants.to_vec(),
        haves.to_vec(),
        shallow.clone(),
    );
    // Held until the answer is here: a request that goes away stops it.
    let (mut walk, _cancel) = HistoryWalk::for_request();
    run_fetch_negotiation_with(move || {
        let update = build_shallow_update(&path, &wants, &shallow, &mut walk)?;
        let common = if wants.is_empty() {
            Vec::new()
        } else {
            acknowledged_haves(&path, &haves)
        };
        Ok((update, common))
    })
    .await
}

async fn run_fetch_negotiation_with<F>(operation: F) -> Result<(Option<ShallowUpdate>, Vec<String>)>
where
    F: FnOnce() -> Result<(Option<ShallowUpdate>, Vec<String>)> + Send + 'static,
{
    tokio::task::spawn_blocking(operation)
        .await
        .context("V2 fetch negotiation task did not complete")?
}

/// Return the client's `have` objects that are present in the repository.
///
/// A repository that cannot be opened cannot answer the common-object question.
/// Keep the existing best-effort fetch behavior, but make that degraded answer
/// visible to operators instead of silently treating every `have` as absent.
///
/// The same distinction holds per object: `try_find_header` separates "the odb
/// says this object is not here" from "the odb could not be read". Only the
/// first is an honest absence; the second stays unacknowledged *and* logged, so
/// a corrupt pack degrades the fetch to a full transfer with an operator trail
/// instead of masquerading as a client that shares nothing with us.
fn acknowledged_haves(repo_path: &Path, haves: &[String]) -> Vec<String> {
    let repo = match crate::repository::open(repo_path) {
        Ok(repo) => repo,
        Err(error) => {
            tracing::warn!(
                repo = %repo_path.display(),
                error = %format!("{error:#}"),
                "cannot open repository while negotiating V2 fetch acknowledgments"
            );
            return Vec::new();
        }
    };

    let mut acked = Vec::new();
    let mut seen = HashSet::new();
    for have in haves.iter().filter(|have| seen.insert(have.as_str())) {
        let Ok(oid) = gix::ObjectId::from_hex(have.as_bytes()) else {
            continue;
        };
        // Only its header: the object may be of any size.
        match repo.try_find_header(oid) {
            Ok(Some(_)) => acked.push(have.clone()),
            Ok(None) => {}
            Err(error) => tracing::warn!(
                repo = %repo_path.display(),
                object = %have,
                error = %format!("{error:#}"),
                "cannot read object while negotiating V2 fetch acknowledgments"
            ),
        }
    }
    acked
    // `repo` is dropped here, before the caller awaits.
}

fn needs_acknowledgments(haves: &[String], done: bool) -> bool {
    !haves.is_empty() && !done
}

/// Write a negotiation response and return whether the server is ready to
/// continue with a packfile section in the same response.
async fn write_acknowledgments<W: AsyncWrite + Unpin>(
    writer: &mut W,
    acked_oids: &[String],
) -> Result<bool> {
    write_pkt_line(writer, &PktLine::text("acknowledgments")).await?;
    for have in acked_oids {
        write_pkt_line(writer, &PktLine::text(&format!("ACK {}", have))).await?;
    }

    if !acked_oids.is_empty() {
        // `ready` is part of the acknowledgments section. The delimiter then
        // announces that another section (the packfile) follows.
        write_pkt_line(writer, &PktLine::text("ready")).await?;
        write_pkt_line(writer, &PktLine::Delim).await?;
        Ok(true)
    } else {
        write_pkt_line(writer, &PktLine::text("NAK")).await?;
        write_flush(writer).await?;
        Ok(false)
    }
}

fn validate_fetch_features(shallow: &ShallowRequest, filter: &Option<String>) -> Result<()> {
    if let Some(filter) = filter {
        if !is_partial_clone_filter(filter) {
            return Err(ClientRefusal::new("unsupported partial clone filter").into());
        }
    }
    shallow.validate()
}

/// Whether `filter` is one that a client may have applied to its pack: all blobs
/// left out, those from a size on, or trees and blobs from a depth on.
///
/// `sparse:oid` is not among them. It reads its patterns from any object the
/// repository holds, so the pack tells what a hidden one says.
fn is_partial_clone_filter(filter: &str) -> bool {
    let number = |digits: &str| match digits.bytes().all(|digit| digit.is_ascii_digit()) {
        true => digits.parse::<u64>().ok(),
        false => None,
    };
    if let Some(depth) = filter.strip_prefix("tree:") {
        return number(depth).is_some();
    }
    if let Some(limit) = filter.strip_prefix("blob:limit=") {
        let (digits, unit) = match limit.bytes().last() {
            Some(b'k' | b'K') => (&limit[..limit.len() - 1], 1 << 10),
            Some(b'm' | b'M') => (&limit[..limit.len() - 1], 1 << 20),
            Some(b'g' | b'G') => (&limit[..limit.len() - 1], 1 << 30),
            _ => (limit, 1),
        };
        return number(digits)
            .and_then(|size| size.checked_mul(unit))
            .is_some();
    }
    filter == "blob:none"
}

/// The client's new shallow boundaries, and the `shallow` / `unshallow` lines
/// that tell it so.
#[derive(Debug)]
pub(super) struct ShallowUpdate {
    pub(super) boundaries: Vec<String>,
    pub(super) response_lines: Vec<String>,
    /// The old boundaries the client is told to `unshallow`, each with the
    /// parents it does not have yet.
    reopened: Vec<(String, Vec<String>)>,
}

/// The depth git asks for when it means the whole history (`--unshallow`).
const INFINITE_DEPTH: u32 = i32::MAX as u32;

/// Ceiling on the commit listing behind `--shallow-since` and
/// `--shallow-exclude`: some 800 000 commits. Only the commits those options
/// select are listed; a depth lists nothing (see [`History::within_depth`]).
const MAX_COMMIT_LISTING_BYTES: u64 = 64 * 1024 * 1024;

/// Answer a request that changes the client's depth; `None` when it does not.
///
/// The rules are those of git's own `upload-pack`: a commit of the new
/// selection with a parent outside it becomes a boundary, and so does one at the
/// depth asked for, even if another branch brings its parent in; an old boundary
/// inside the selection is reopened. An old boundary the selection does not
/// reach is left alone — the client still has nothing behind it, and it may
/// name a commit no advertised ref leads to.
pub(super) fn build_shallow_update(
    repo_path: &Path,
    wants: &[String],
    request: &ShallowRequest,
    walk: &mut HistoryWalk,
) -> Result<Option<ShallowUpdate>> {
    let changes_depth = request.deepen.is_some()
        || request.deepen_since.is_some()
        || !request.deepen_not.is_empty();
    if !changes_depth {
        return Ok(None);
    }
    if request.deepen_relative && request.shallows.is_empty() {
        return Err(
            ClientRefusal::new("deepen-relative requires at least one shallow boundary").into(),
        );
    }

    let old: BTreeSet<ObjectId> = object_ids(&request.shallows)?.into_iter().collect();
    let (boundaries, reopened) = match request.deepen {
        Some(depth) => {
            let history = History::open(repo_path)?;
            let wants = object_ids(wants)?;
            if depth >= INFINITE_DEPTH && history.cut.is_empty() {
                // Everything: no boundary is left to compute.
                (Vec::new(), history.reachable(&wants, &old, walk)?)
            } else if request.deepen_relative {
                let starts: Vec<ObjectId> = history
                    .reachable(&wants, &old, walk)?
                    .into_iter()
                    .map(|(oid, _)| oid)
                    .collect();
                // The depth counts from the boundary, which is itself in.
                let (selected, deepest) =
                    history.within_depth(&starts, depth.saturating_add(1), walk)?;
                split_selection(&selected, deepest, &old)
            } else {
                let (selected, deepest) = history.within_depth(&wants, depth, walk)?;
                split_selection(&selected, deepest, &old)
            }
        }
        None => {
            let selected = load_commit_graph(
                repo_path,
                wants,
                request.deepen_since,
                &request.deepen_not,
                &walk.cancelled,
            )?;
            if selected.is_empty() {
                // No boundary could be named, and without one the client would
                // get the whole history it asked to leave out.
                return Err(ClientRefusal::new("no commits selected for shallow requests").into());
            }
            split_selection(&selected, Vec::new(), &old)
        }
    };

    let response_lines = boundaries
        .iter()
        .filter(|boundary| !old.contains(*boundary))
        .map(|boundary| format!("shallow {boundary}"))
        .chain(
            reopened
                .iter()
                .map(|(boundary, _)| format!("unshallow {boundary}")),
        )
        .collect();

    let hex =
        |oids: Vec<ObjectId>| -> Vec<String> { oids.iter().map(ToString::to_string).collect() };
    Ok(Some(ShallowUpdate {
        boundaries: hex(boundaries),
        response_lines,
        reopened: reopened
            .into_iter()
            .map(|(boundary, parents)| (boundary.to_string(), hex(parents)))
            .collect(),
    }))
}

/// Ids the request parser has already checked, read for a walk.
fn object_ids(hex: &[String]) -> Result<Vec<ObjectId>> {
    hex.iter()
        .map(|oid| {
            ObjectId::from_hex(oid.as_bytes()).with_context(|| format!("{oid} is not an object id"))
        })
        .collect()
}

/// The commits a depth selects, each with its parents.
type Selection = HashMap<ObjectId, Vec<ObjectId>>;

/// The boundaries of a selection of commits, and which of the `old` boundaries
/// it reopens, with their parents. The `deepest` commits end the history that
/// was asked for, wherever their parents are.
fn split_selection(
    selected: &Selection,
    deepest: Vec<ObjectId>,
    old: &BTreeSet<ObjectId>,
) -> (Vec<ObjectId>, Vec<(ObjectId, Vec<ObjectId>)>) {
    let included: HashSet<ObjectId> = selected.keys().copied().collect();
    let mut boundaries = find_boundaries(selected, &included);
    boundaries.extend(deepest);
    // The lookup below relies on the order.
    boundaries.sort();
    boundaries.dedup();
    let reopened = old
        .iter()
        .filter(|oid| boundaries.binary_search(oid).is_err())
        .filter_map(|oid| selected.get(oid).map(|parents| (*oid, parents.clone())))
        .collect();
    (boundaries, reopened)
}

/// How many commits one request may have read to compute its new depth; a merge
/// counts once for each parent.
///
/// The width of a history and the age of a boundary are not the depth the client
/// names, so the depth bounds nothing by itself. What is read is kept until the
/// answer is known, some tens of megabytes at this many. It is not a setting: no
/// ordinary request comes near it. `--depth 1` reads one commit for each branch,
/// a fetch without a depth reads none, and the search for a client's boundary
/// ends soon after the history gets older than the boundary.
const MAX_COMMITS_READ: usize = 500_000;

/// How long one request may spend on that. Reading [`MAX_COMMITS_READ`] commits
/// takes less on a disk that keeps up; this is for one that does not.
const MAX_WALK_TIME: Duration = Duration::from_secs(30);

/// How far past the point where every commit left is older than the boundary
/// sought the search for it goes on. A commit is as a rule no older than its
/// parents, but a machine with a wrong clock makes one that is.
const COMMITS_OUT_OF_ORDER: usize = 1000;

/// What one request may still spend on reading the history to compute its depth.
///
/// Spent before anything is written, so a request past it is refused outright
/// and never told half of its boundaries.
pub(super) struct HistoryWalk {
    commits_left: usize,
    deadline: Instant,
    cancelled: Arc<AtomicBool>,
}

impl HistoryWalk {
    /// The budget of one request, and the guard its handler keeps: the walk runs
    /// on a blocking worker, which nobody can abort, and stops at its next
    /// commit, with any git it runs, once the guard is dropped with the request.
    pub(super) fn for_request() -> (Self, InterruptOnDrop) {
        let cancelled = Arc::new(AtomicBool::new(false));
        let walk = Self {
            commits_left: MAX_COMMITS_READ,
            deadline: Instant::now() + MAX_WALK_TIME,
            cancelled: cancelled.clone(),
        };
        (walk, InterruptOnDrop(cancelled))
    }

    /// Pay for reading `commits` more.
    fn spend(&mut self, commits: usize) -> Result<()> {
        if self.cancelled.load(Ordering::Relaxed) {
            anyhow::bail!("the request ended while its depth was computed");
        }
        if commits > self.commits_left {
            return Err(ClientRefusal::new(
                "the history is too large to compute this depth; ask for a smaller one, \
                 or fetch without a depth",
            )
            .into());
        }
        self.commits_left -= commits;
        if Instant::now() >= self.deadline {
            return Err(ClientRefusal::new(
                "computing this depth takes too long; ask for a smaller one, \
                 or fetch without a depth",
            )
            .into());
        }
        Ok(())
    }
}

/// A commit as a walk through the history needs it.
struct HistoryCommit {
    oid: ObjectId,
    parents: Vec<ObjectId>,
    /// When it was committed, in seconds; the epoch when its date is unreadable.
    time: i64,
}

/// The commits of a repository, read one at a time from its object store.
///
/// A depth is answered by reading the commits within it. Listing the history
/// with `rev-list` first cost every `clone --depth 1` the whole of it, and past
/// some 200 000 commits the listing outgrew the output ceiling and the clone
/// was refused (card_80b5f1376c21).
struct History {
    repo: gix::Repository,
    /// Where this repository's own history is cut, if it is a shallow clone:
    /// the parents of these commits are not here.
    cut: HashSet<ObjectId>,
}

impl History {
    fn open(repo_path: &Path) -> Result<Self> {
        let repo = crate::repository::open(repo_path)
            .context("failed to open repository to compute a depth")?;
        let shallow_file = repo
            .shallow_file()
            .context("failed to locate the repository's shallow file")?;
        let cut = match std::fs::read_to_string(&shallow_file) {
            Ok(lines) => {
                let lines: Vec<String> = lines
                    .lines()
                    .map(|line| line.trim().to_string())
                    .filter(|line| !line.is_empty())
                    .collect();
                object_ids(&lines)
                    .context("failed to read the repository's shallow file")?
                    .into_iter()
                    .collect()
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => HashSet::new(),
            Err(error) => {
                return Err(error).context("failed to read the repository's shallow file")
            }
        };
        Ok(Self { repo, cut })
    }

    /// The commit `oid` leads to — itself, or what a tag names. `None` for a
    /// tree or a blob, which has no history.
    fn commit(&self, oid: ObjectId, walk: &mut HistoryWalk) -> Result<Option<HistoryCommit>> {
        walk.spend(1)?;
        let read = |oid: ObjectId| {
            self.repo
                .find_object(oid)
                .with_context(|| format!("failed to read {oid} while computing a depth"))
        };
        let mut object = read(oid)?;
        while object.kind == gix::object::Kind::Tag {
            let target = object
                .try_into_tag()
                .with_context(|| format!("failed to decode {oid} while computing a depth"))?
                .target_id()
                .with_context(|| format!("failed to follow {oid} while computing a depth"))?
                .detach();
            // A tag can name a tag, as many times over as somebody pushed.
            walk.spend(1)?;
            object = read(target)?;
        }
        if object.kind != gix::object::Kind::Commit {
            return Ok(None);
        }
        let commit = object
            .try_into_commit()
            .with_context(|| format!("failed to decode {oid} while computing a depth"))?;
        let parents: Vec<ObjectId> = commit.parent_ids().map(|id| id.detach()).collect();
        walk.spend(parents.len().saturating_sub(1))?;
        Ok(Some(HistoryCommit {
            oid: commit.id,
            parents,
            time: commit.time().map_or(0, |time| time.seconds),
        }))
    }

    /// The commits at most `depth` generations from `starts`, which are the
    /// first, each with its parents; and those of the last generation that have
    /// any.
    fn within_depth(
        &self,
        starts: &[ObjectId],
        depth: u32,
        walk: &mut HistoryWalk,
    ) -> Result<(Selection, Vec<ObjectId>)> {
        let mut selected = HashMap::new();
        let mut deepest = Vec::new();
        let mut generation = starts.to_vec();
        for reached in 1..=depth {
            let mut next = Vec::new();
            for oid in generation {
                if selected.contains_key(&oid) {
                    continue;
                }
                let Some(commit) = self.commit(oid, walk)? else {
                    continue;
                };
                if !self.cut.contains(&commit.oid) {
                    next.extend(&commit.parents);
                }
                if reached == depth && !commit.parents.is_empty() {
                    deepest.push(commit.oid);
                }
                selected.insert(commit.oid, commit.parents);
            }
            if next.is_empty() {
                break;
            }
            generation = next;
        }
        Ok((selected, deepest))
    }

    /// Those of `sought` that `starts` lead to, each with its parents.
    ///
    /// The history is read from the newest commit back, and the search ends with
    /// the last one found or [`COMMITS_OUT_OF_ORDER`] past the date of the oldest
    /// one missing. A clone of two branches that fetches one of them names both
    /// boundaries: without the dates, the boundary nothing here leads to cost the
    /// history down to its first commit.
    fn reachable(
        &self,
        starts: &[ObjectId],
        sought: &BTreeSet<ObjectId>,
        walk: &mut HistoryWalk,
    ) -> Result<Vec<(ObjectId, Vec<ObjectId>)>> {
        let mut missing = BTreeSet::new();
        for oid in sought {
            // A client may name a commit this repository does not have.
            if !self.repo.has_object(oid) {
                continue;
            }
            if let Some(commit) = self.commit(*oid, walk)?.filter(|commit| commit.oid == *oid) {
                missing.insert((commit.time, commit.oid));
            }
        }

        let mut found = Vec::new();
        let mut seen = HashSet::new();
        let mut newest_first = BinaryHeap::new();
        let mut next = starts.to_vec();
        let mut older = 0;
        while let Some((oldest_missing, _)) = missing.first().copied() {
            for oid in std::mem::take(&mut next) {
                if seen.contains(&oid) {
                    continue;
                }
                let Some(commit) = self.commit(oid, walk)? else {
                    continue;
                };
                if seen.insert(commit.oid) {
                    newest_first.push((commit.time, commit.oid, commit.parents));
                }
            }
            let Some((time, oid, parents)) = newest_first.pop() else {
                break;
            };
            older = if time < oldest_missing { older + 1 } else { 0 };
            if older > COMMITS_OUT_OF_ORDER {
                break;
            }
            if !self.cut.contains(&oid) {
                next.extend(&parents);
            }
            if missing.remove(&(time, oid)) {
                found.push((oid, parents));
            }
        }
        Ok(found)
    }
}

/// The revision list `pack-objects --revs` packs for a fetch, and whether it
/// names a shallow boundary (then `--shallow` belongs on the command line).
///
/// Every boundary the client told us of is in it, whether or not the request
/// changes the depth. `^<have>` then stands for the history the client really
/// has; without the boundaries it stood for the full history of that commit,
/// and the pack left out whatever the client was thought to hold from behind
/// its boundary (card_80b5f1376c21).
///
/// A reopened boundary stays one here, so that `^<boundary>` leaves out that
/// commit alone, and its parents are wanted in their own right.
pub(super) fn pack_revisions(
    wants: &[String],
    common: &[String],
    request: &ShallowRequest,
    update: Option<&ShallowUpdate>,
) -> (String, bool) {
    let (new, reopened) = match update {
        Some(update) => (update.boundaries.as_slice(), update.reopened.as_slice()),
        None => Default::default(),
    };
    let mut revisions = String::new();
    let mut push = |prefix: &str, oid: &str| {
        revisions.push_str(prefix);
        revisions.push_str(oid);
        revisions.push('\n');
    };
    for boundary in request.shallows.iter().chain(new) {
        push("--shallow ", boundary);
    }
    for want in wants
        .iter()
        .chain(reopened.iter().flat_map(|(_, parents)| parents))
    {
        push("", want);
    }
    for have in common
        .iter()
        .chain(reopened.iter().map(|(boundary, _)| boundary))
    {
        push("^", have);
    }
    let shallow = !request.shallows.is_empty() || !new.is_empty();
    (revisions, shallow)
}

/// The commits `starts` lead to within a date or outside other revisions, each
/// with its parents. Git is stopped once `cancelled` is set.
fn load_commit_graph(
    repo_path: &Path,
    starts: &[String],
    max_age: Option<i64>,
    excluded_revisions: &[String],
    cancelled: &AtomicBool,
) -> Result<HashMap<ObjectId, Vec<ObjectId>>> {
    use crate::cli_gateway::global_gateway;

    let mut args = vec!["rev-list", "--parents"];
    let max_age = max_age.map(|timestamp| format!("--max-age={timestamp}"));
    args.extend(max_age.as_deref());
    args.push("--stdin");
    // On its input, not its command line, which has no room for as many as a
    // client may name. A line that begins with `-` would be an option there too:
    // an id does not, and an exclusion is spelled `^<rev>`.
    let mut revisions = String::new();
    for start in object_ids(starts)? {
        revisions.push_str(&format!("{start}\n"));
    }
    for revision in excluded_revisions {
        revisions.push_str(&format!("^{revision}\n"));
    }
    let output = global_gateway()
        .as_ref()
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .run_bounded_with_input(
            &args,
            Some(repo_path),
            &[],
            revisions.as_bytes(),
            MAX_COMMIT_LISTING_BYTES,
            Some(cancelled),
        )?;
    output.ensure_success()?;

    let mut graph = HashMap::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let mut fields = line
            .split_whitespace()
            .map(|oid| ObjectId::from_hex(oid.as_bytes()));
        if let Some(oid) = fields.next() {
            let oid = oid.context("rev-list printed something other than an id")?;
            let parents = fields
                .collect::<Result<Vec<ObjectId>, _>>()
                .context("rev-list printed something other than an id")?;
            graph.insert(oid, parents);
        }
    }
    Ok(graph)
}

fn find_boundaries<T: Clone + Ord + std::hash::Hash>(
    graph: &HashMap<T, Vec<T>>,
    included: &HashSet<T>,
) -> Vec<T> {
    let mut boundaries: Vec<T> = included
        .iter()
        .filter(|oid| {
            graph
                .get(*oid)
                .is_some_and(|parents| parents.iter().any(|parent| !included.contains(parent)))
        })
        .cloned()
        .collect();
    boundaries.sort();
    boundaries
}

// ─── Git Operations ───────────────────────────────────────────────────────────

/// Get the peel (dereferenced) SHA of a tag using gix API.
fn get_tag_peel(repo: &gix::Repository, sha: &str) -> Result<String> {
    let object_id = gix::ObjectId::from_hex(sha.as_bytes())
        .context("advertised tag has an invalid object id")?;

    // Find the object
    let object = repo
        .find_object(object_id)
        .context("failed to read advertised tag object")?;

    // Check if it's a tag and get the peeled object
    if object.kind == gix::object::Kind::Tag {
        let tag = object
            .try_into_tag()
            .context("advertised tag object could not be decoded")?;
        // The tag points to another object - that's the peeled SHA
        let target_id = tag
            .target_id()
            .context("advertised tag target could not be read")?;
        return Ok(target_id.to_string());
    }

    // A lightweight tag already points straight at its target.
    Ok(sha.to_string())
}

/// Generate a packfile for the given wants and stream it to `writer`.
///
/// Uses `git pack-objects --revs --stdout`, which reads its revisions from
/// stdin — see [`pack_revisions`].
///
/// The pack is forwarded as git produces it rather than returned as a `Vec`:
/// the V2 fetch response is the largest thing this server sends, and holding it
/// whole made one clone cost a repository of memory
/// (see [`crate::protocol::pack_stream`]). Returns how many pack bytes went out.
///
/// TODO(gix): Replace with gix pack generation when available.
/// The `gix` crate does not yet expose a stable pack-objects API,
/// so we fall back to the git CLI for this step.
#[allow(clippy::too_many_arguments)]
async fn stream_packfile<W: AsyncWrite + Unpin>(
    repo_path: &Path,
    writer: &mut W,
    wants: &[String],
    haves: &[String],
    shallow: &ShallowRequest,
    shallow_update: Option<&ShallowUpdate>,
    filter: Option<&str>,
    use_sideband: bool,
    pack: FetchPackOptions,
) -> Result<u64> {
    use crate::cli_gateway::global_gateway;
    use tokio::io::AsyncWriteExt as _;

    let (revs_input, is_shallow) = pack_revisions(wants, haves, shallow, shallow_update);

    let mut pack_args = vec![
        "pack-objects".to_string(),
        "--revs".to_string(),
        "--stdout".to_string(),
    ];
    // A thin pack deltas against objects the client claims to have and leaves
    // them out; a client that did not ask for one cannot resolve those deltas
    // and fails on `missing delta base`. Same rule as v0/v1 (`PackOptions`).
    if pack.thin {
        pack_args.push("--thin".to_string());
    }
    if pack.ofs_delta {
        pack_args.push("--delta-base-offset".to_string());
    }
    if is_shallow {
        pack_args.push("--shallow".to_string());
    }
    if let Some(filter) = filter {
        pack_args.push(format!("--filter={filter}"));
    }
    let pack_arg_refs: Vec<&str> = pack_args.iter().map(String::as_str).collect();
    let mut cmd = global_gateway()
        .as_ref()
        .map_err(|e| anyhow::anyhow!("{}", e))?
        .spawn_async(&pack_arg_refs, Some(repo_path))
        .await
        .context("failed to spawn git pack-objects")?;

    // Write revision list to stdin, then close it
    if let Some(mut stdin) = cmd.stdin.take() {
        stdin
            .write_all(revs_input.as_bytes())
            .await
            .context("failed to write revs to pack-objects stdin")?;
        // stdin is dropped here, closing the pipe
    }

    let pack_bytes = pack_stream::stream_pack_objects(cmd, writer, use_sideband).await?;

    tracing::debug!(
        pack_bytes,
        wants = wants.len(),
        haves = haves.len(),
        "pack-objects complete"
    );

    Ok(pack_bytes)
}

#[cfg(test)]
mod tests {
    use super::super::KeptInPlace;
    use super::*;
    use crate::test_support::CapturedLogs;

    #[test]
    fn a_name_is_found_by_any_of_its_prefixes() {
        let prefixes = [
            "refs/heads/b",
            "refs/tags/",
            "refs/heads/a/x",
            "refs/heads/a",
            "HEAD",
            "refs/heads/b",
        ]
        .map(String::from);
        let sorted = Prefixes::new(prefixes.to_vec());
        for name in [
            "HEAD",
            "HEA",
            "refs/heads/a",
            "refs/heads/a/x/y",
            "refs/heads/a/y",
            "refs/heads/az",
            "refs/heads/b/c",
            "refs/heads/c",
            "refs/heads/",
            "refs/tags/v1",
            "refs/tag",
            "refs/zzz",
        ] {
            let expected = prefixes.iter().any(|prefix| name.starts_with(prefix));
            assert_eq!(sorted.begin(name), expected, "{name}");
        }
        assert!(Prefixes::new(vec![String::new(), "x".into()]).begin("anything"));
    }

    #[tokio::test]
    async fn ls_refs_does_not_list_the_server_private_namespaces() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = crate::test_support::repository_with_server_private_refs(dir.path());
        let mut output = Vec::new();

        handle_ls_refs(
            &KeptInPlace(&repo_path),
            &mut output,
            &[],
            false,
            true,
            true,
            &[],
        )
        .await
        .unwrap();

        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("refs/heads/main"), "{output}");
        assert!(
            crate::test_support::server_private_refs_in(&output).is_empty(),
            "{output}"
        );
    }

    #[tokio::test]
    async fn ls_refs_advertises_only_an_explicitly_unborn_head_as_unborn() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = dir.path().join("unborn.git");
        gix::init_bare(&repo_path).unwrap();
        let mut output = Vec::new();

        handle_ls_refs(
            &KeptInPlace(&repo_path),
            &mut output,
            &[],
            false,
            true,
            true,
            &[],
        )
        .await
        .unwrap();

        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("unborn HEAD symref-target:refs/heads/"));
    }

    #[tokio::test]
    async fn ls_refs_rejects_a_malformed_head_instead_of_calling_it_unborn() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = dir.path().join("broken-head.git");
        gix::init_bare(&repo_path).unwrap();
        std::fs::write(repo_path.join("HEAD"), "not a ref at all\n").unwrap();
        let mut output = Vec::new();

        let repo = KeptInPlace(&repo_path);
        let error = handle_ls_refs(&repo, &mut output, &[], false, true, true, &[])
            .await
            .unwrap_err();

        assert!(
            output.is_empty(),
            "no partial ls-refs response may be written"
        );
        assert!(format!("{error:#}").contains("failed to read HEAD"));
    }

    /// card_b66ea260e2d8: the repository was opened again for every tag, which
    /// was most of the answer's time in one with thousands of them.
    #[tokio::test]
    async fn ls_refs_opens_the_repository_once_however_many_tags_it_peels() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = crate::test_support::repository_with_server_private_refs(dir.path());
        let repo = crate::repository::open(&repo_path).unwrap();
        let target = repo
            .find_reference("refs/heads/main")
            .unwrap()
            .id()
            .detach();
        for number in 0..30 {
            let tag = gix::objs::Tag {
                target,
                target_kind: gix::objs::Kind::Blob,
                name: format!("annotated-{number}").into(),
                tagger: None,
                message: "annotated".into(),
                signature: None,
            };
            let id = repo.write_object(&tag).unwrap().detach();
            std::fs::write(
                repo_path.join(format!("refs/tags/annotated-{number}")),
                format!("{id}\n"),
            )
            .unwrap();
        }
        crate::test_support::usage::take_openings(&repo_path);

        let mut output = Vec::new();
        handle_ls_refs(
            &KeptInPlace(&repo_path),
            &mut output,
            &[],
            true,
            true,
            true,
            &[],
        )
        .await
        .unwrap();

        assert_eq!(crate::test_support::usage::take_openings(&repo_path), 1);
        let output = String::from_utf8(output).unwrap();
        assert_eq!(
            output.matches(&format!(" peeled:{target}")).count(),
            30,
            "{output}"
        );
        assert!(
            crate::test_support::server_private_refs_in(&output).is_empty(),
            "{output}"
        );
    }

    #[tokio::test]
    async fn ls_refs_peels_an_annotated_tag_before_writing_the_response() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = dir.path().join("tagged");
        let git = crate::cli_gateway::GitCommandGateway::new().unwrap();
        git.run_or_bail(&["init", "-q", repo_path.to_str().unwrap()], None)
            .unwrap();
        git.run_or_bail(
            &[
                "-c",
                "user.name=Ref Test",
                "-c",
                "user.email=refs@example.invalid",
                "commit",
                "--allow-empty",
                "-qm",
                "initial",
            ],
            Some(&repo_path),
        )
        .unwrap();
        git.run_or_bail(
            &[
                "-c",
                "user.name=Ref Test",
                "-c",
                "user.email=refs@example.invalid",
                "tag",
                "-a",
                "v1",
                "-m",
                "annotated",
            ],
            Some(&repo_path),
        )
        .unwrap();
        let commit = git
            .run(&["rev-parse", "HEAD"], Some(&repo_path))
            .unwrap()
            .stdout_str()
            .trim()
            .to_string();

        let mut output = Vec::new();
        handle_ls_refs(
            &KeptInPlace(&repo_path),
            &mut output,
            &["refs/tags/".to_string()],
            true,
            false,
            false,
            &[],
        )
        .await
        .unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(
            output.contains(&format!("refs/tags/v1 peeled:{commit}")),
            "{output}"
        );
        assert!(!output.contains("refs/heads/"), "{output}");
    }

    #[test]
    fn requested_tag_peel_propagates_a_missing_object() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = dir.path().join("unborn.git");
        gix::init_bare(&repo_path).unwrap();

        let repo = crate::repository::open(&repo_path).unwrap();

        let error = get_tag_peel(&repo, "0000000000000000000000000000000000000000").unwrap_err();

        assert!(format!("{error:#}").contains("failed to read advertised tag object"));
    }

    #[test]
    fn test_capability_advertisement_format() {
        assert_eq!(PROTOCOL_VERSION, "2");
        assert_eq!(caps::LS_REFS, "ls-refs");
        assert_eq!(caps::FETCH, "fetch");
        assert!(ADVERTISED_CAPABILITIES.contains(&caps::FETCH_SHALLOW));
        assert!(caps::FETCH_SHALLOW.contains("filter"));
    }

    #[tokio::test]
    async fn serialized_advertisement_includes_only_supported_fetch_features() {
        let mut output = Vec::new();
        send_capability_advertisement(&mut output).await.unwrap();
        let output = String::from_utf8(output).unwrap();

        assert!(output.contains("fetch=shallow filter\n"));
    }

    #[test]
    fn fetch_feature_validation_accepts_shallow_and_rejects_invalid_combinations() {
        let mut request = ShallowRequest::default();
        assert!(validate_fetch_features(&request, &None).is_ok());
        assert!(validate_fetch_features(&request, &Some("blob:none".into())).is_ok());
        assert!(validate_fetch_features(&request, &Some("blob:limit=1 m".into())).is_err());

        request.deepen = Some(0);
        assert!(validate_fetch_features(&request, &None).is_err());
        request.deepen = None;
        request.deepen_relative = true;
        assert!(validate_fetch_features(&request, &None).is_err());
        request.deepen = Some(2);
        assert!(validate_fetch_features(&request, &None).is_ok());
    }

    #[test]
    fn shallow_boundaries_are_commits_with_excluded_parents() {
        let graph: HashMap<String, Vec<String>> = HashMap::from([
            ("a".into(), vec!["b".into()]),
            ("b".into(), vec!["c".into()]),
            ("c".into(), vec![]),
        ]);

        assert_eq!(find_boundaries(&graph, &HashSet::from(["a".into()])), ["a"]);
        assert_eq!(
            find_boundaries(&graph, &HashSet::from(["a".into(), "b".into()])),
            ["b"]
        );
        assert!(
            find_boundaries(&graph, &HashSet::from(["a".into(), "b".into(), "c".into()]))
                .is_empty()
        );
    }

    #[test]
    fn done_request_skips_acknowledgments_section() {
        let haves = vec!["a".repeat(40)];
        assert!(needs_acknowledgments(&haves, false));
        assert!(!needs_acknowledgments(&haves, true));
        assert!(!needs_acknowledgments(&[], false));
    }

    fn repository_with_commit() -> (tempfile::TempDir, std::path::PathBuf, String) {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = dir.path().join("repo");
        let git = crate::cli_gateway::GitCommandGateway::new().unwrap();
        git.run_or_bail(&["init", "-q", repo_path.to_str().unwrap()], None)
            .unwrap();
        for args in [
            vec!["config", "user.email", "fetch@example.com"],
            vec!["config", "user.name", "Fetch"],
            vec!["commit", "--allow-empty", "-qm", "fixture"],
        ] {
            git.run_or_bail(&args, Some(&repo_path)).unwrap();
        }
        let have = git
            .run(&["rev-parse", "HEAD"], Some(&repo_path))
            .unwrap()
            .stdout_str()
            .trim()
            .to_string();

        (dir, repo_path, have)
    }

    #[test]
    fn acknowledged_haves_preserves_a_common_commit() {
        let (_dir, repo_path, have) = repository_with_commit();

        assert_eq!(
            acknowledged_haves(&repo_path, std::slice::from_ref(&have)),
            vec![have]
        );
    }

    /// Asked a hundred thousand times, one object is still looked up once.
    #[test]
    fn acknowledged_haves_names_an_object_once() {
        let (_dir, repo_path, have) = repository_with_commit();

        assert_eq!(
            acknowledged_haves(&repo_path, &vec![have.clone(); 3]),
            vec![have]
        );
    }

    #[test]
    fn acknowledged_haves_returns_empty_when_repository_config_is_malformed() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = dir.path().join("broken.git");
        gix::init_bare(&repo_path).unwrap();
        std::fs::write(repo_path.join("config"), "[core\n").unwrap();
        assert!(gix::open(&repo_path).is_err());

        assert!(acknowledged_haves(&repo_path, &["a".repeat(40)]).is_empty());
    }

    /// A `have` the server genuinely never had is the ordinary negotiation
    /// outcome: it stays unacknowledged and must NOT look like a storage
    /// incident in the log.
    #[test]
    fn acknowledged_haves_silently_skips_an_object_the_server_never_had() {
        let (_dir, repo_path, _have) = repository_with_commit();
        let (logs, _guard) = CapturedLogs::capture();
        let absent = "b".repeat(40);

        assert!(acknowledged_haves(&repo_path, std::slice::from_ref(&absent)).is_empty());
        assert_eq!(logs.rendered(), "", "an absent object is not a failure");
    }

    /// The distinction the card is about: the odb refusing to read an object is
    /// not the same answer as the object not being there. It stays
    /// unacknowledged either way, but only the failure gets an operator trail.
    #[test]
    fn acknowledged_haves_reports_an_unreadable_object_instead_of_calling_it_absent() {
        let (_dir, repo_path, have) = repository_with_commit();
        let loose = repo_path
            .join(".git/objects")
            .join(&have[..2])
            .join(&have[2..]);
        assert!(loose.is_file(), "fixture must keep the commit loose");
        // Not deleted — present but undecodable, which is exactly what a
        // corrupt odb looks like and what `Ok(None)` would misreport. Loose
        // objects land read-only, so replace the file rather than write over it.
        std::fs::remove_file(&loose).unwrap();
        std::fs::write(&loose, b"not a zlib stream").unwrap();

        let (logs, _guard) = CapturedLogs::capture();
        let acked = acknowledged_haves(&repo_path, std::slice::from_ref(&have));

        assert!(acked.is_empty(), "an unreadable object must not be acked");
        let rendered = logs.rendered();
        assert!(rendered.contains(&have), "{rendered}");
        assert!(
            rendered.contains("cannot read object while negotiating"),
            "{rendered}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn delayed_fetch_negotiation_leaves_the_async_worker_free() {
        use std::time::{Duration, Instant};

        // The same boundary owns rev-list and the complete have lookup. Hold
        // each operation where the synchronous work runs, then schedule a cheap
        // task on the sole async worker while the blocking worker is occupied.
        for phase in ["shallow graph", "have lookup"] {
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let release = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(1));
                release_tx.send(()).expect("release fetch negotiation");
            });
            let negotiation = tokio::spawn(run_fetch_negotiation_with(move || {
                entered_tx.send(()).expect("signal negotiation start");
                release_rx.recv().expect("wait for negotiation release");
                Ok((None, Vec::new()))
            }));
            entered_rx.await.expect("blocking operation starts");
            let started = Instant::now();
            tokio::time::timeout(Duration::from_millis(500), tokio::spawn(async {}))
                .await
                .unwrap_or_else(|_| panic!("{phase} blocked the only async worker"))
                .expect("cheap task joins");
            assert!(started.elapsed() < Duration::from_millis(500));
            negotiation.await.unwrap().unwrap();
            release.join().expect("release thread joins");
        }
    }

    #[tokio::test]
    async fn shallow_modes_keep_their_boundaries_across_the_blocking_boundary() {
        let (_dir, repo_path, oldest) = repository_with_commit();
        let git = crate::cli_gateway::GitCommandGateway::new().unwrap();
        let mut commits = vec![oldest];
        for timestamp in [2_000_000_000_i64, 2_000_000_100] {
            let date = format!("@{timestamp} +0000");
            git.run_with_env(
                &["commit", "--allow-empty", "-qm", "next"],
                Some(&repo_path),
                &[("GIT_AUTHOR_DATE", &date), ("GIT_COMMITTER_DATE", &date)],
            )
            .unwrap()
            .ensure_success()
            .unwrap();
            commits.push(
                git.run(&["rev-parse", "HEAD"], Some(&repo_path))
                    .unwrap()
                    .stdout_str()
                    .trim()
                    .to_string(),
            );
        }
        let tip = commits[2].clone();
        let requests = [
            (
                ShallowRequest {
                    deepen: Some(1),
                    ..Default::default()
                },
                vec![tip.clone()],
                vec![format!("shallow {tip}")],
            ),
            (
                ShallowRequest {
                    shallows: vec![commits[1].clone()],
                    deepen: Some(1),
                    deepen_relative: true,
                    ..Default::default()
                },
                vec![],
                vec![format!("unshallow {}", commits[1])],
            ),
            (
                ShallowRequest {
                    deepen_since: Some(2_000_000_050),
                    ..Default::default()
                },
                vec![tip.clone()],
                vec![format!("shallow {tip}")],
            ),
            (
                ShallowRequest {
                    deepen_not: vec![commits[0].clone()],
                    ..Default::default()
                },
                vec![commits[1].clone()],
                vec![format!("shallow {}", commits[1])],
            ),
        ];
        for (request, boundaries, response_lines) in requests {
            let path = repo_path.clone();
            let want = tip.clone();
            let (actual, _) = run_fetch_negotiation_with(move || {
                let update = build_shallow_update(
                    &path,
                    &[want],
                    &request,
                    &mut HistoryWalk::for_request().0,
                )?;
                Ok((update, Vec::new()))
            })
            .await
            .expect("blocking calculation succeeds");
            let actual = actual.expect("request changes depth");
            assert_eq!(actual.boundaries, boundaries);
            assert_eq!(actual.response_lines, response_lines);
        }

        let invalid = ShallowRequest {
            deepen: Some(1),
            deepen_relative: true,
            ..Default::default()
        };
        let error = run_fetch_negotiation_with(move || {
            let update = build_shallow_update(
                &repo_path,
                &[tip],
                &invalid,
                &mut HistoryWalk::for_request().0,
            )?;
            Ok((update, Vec::new()))
        })
        .await
        .expect_err("missing relative boundary stays a client refusal");
        assert!(super::super::client_refusal(&error).is_some());
    }

    /// `count` empty commits on the current branch, oldest first.
    fn commit_chain(repo_path: &Path, count: usize) -> Vec<String> {
        let git = crate::cli_gateway::GitCommandGateway::new().unwrap();
        (0..count)
            .map(|n| {
                let message = format!("commit {n}");
                git.run_or_bail(
                    &["commit", "--allow-empty", "-qm", &message],
                    Some(repo_path),
                )
                .unwrap();
                git.run(&["rev-parse", "HEAD"], Some(repo_path))
                    .unwrap()
                    .stdout_str()
                    .trim()
                    .to_string()
            })
            .collect()
    }

    /// card_80b5f1376c21: a depth is answered from the commits within it. The
    /// whole history used to be listed first, and past some 200 000 commits the
    /// listing outgrew the output ceiling: `git clone --depth 1` got a 500. A
    /// commit missing far below shows whether anything read that deep.
    #[test]
    fn a_depth_reads_no_history_past_its_limit() {
        let (_dir, repo_path, oldest) = repository_with_commit();
        let chain = commit_chain(&repo_path, 4);
        std::fs::remove_file(
            repo_path
                .join(".git/objects")
                .join(&oldest[..2])
                .join(&oldest[2..]),
        )
        .unwrap();

        let request = ShallowRequest {
            deepen: Some(2),
            ..Default::default()
        };
        let update = build_shallow_update(
            &repo_path,
            &chain[3..],
            &request,
            &mut HistoryWalk::for_request().0,
        )
        .unwrap()
        .expect("the request changes the depth");
        assert_eq!(update.boundaries, vec![chain[2].clone()]);
    }

    /// `git clone --depth 1 --no-single-branch` of a branch one commit ahead of
    /// another: the second one's tip is the first one's parent, and the first
    /// still ends at its own tip.
    #[test]
    fn a_branch_ends_at_its_depth_when_another_brings_its_parent() {
        let (_dir, repo_path, _) = repository_with_commit();
        let chain = commit_chain(&repo_path, 3);
        let request = ShallowRequest {
            deepen: Some(1),
            ..Default::default()
        };
        let update = build_shallow_update(
            &repo_path,
            &chain[1..],
            &request,
            &mut HistoryWalk::for_request().0,
        )
        .unwrap()
        .expect("the request changes the depth");
        let mut tips = chain[1..].to_vec();
        tips.sort();
        assert_eq!(update.boundaries, tips);
    }

    /// `git clone --depth 1 --branch v1.0` wants the tag object, not the commit.
    #[test]
    fn a_depth_from_an_annotated_tag_starts_at_its_commit() {
        let (_dir, repo_path, _) = repository_with_commit();
        let tip = commit_chain(&repo_path, 2).pop().unwrap();
        let git = crate::cli_gateway::GitCommandGateway::new().unwrap();
        git.run_or_bail(&["tag", "-a", "-m", "release", "v1.0"], Some(&repo_path))
            .unwrap();
        let tag = git
            .run(&["rev-parse", "v1.0"], Some(&repo_path))
            .unwrap()
            .stdout_str()
            .trim()
            .to_string();
        assert_ne!(tag, tip);

        let request = ShallowRequest {
            deepen: Some(1),
            ..Default::default()
        };
        let update = build_shallow_update(
            &repo_path,
            &[tag],
            &request,
            &mut HistoryWalk::for_request().0,
        )
        .unwrap()
        .expect("the request changes the depth");
        assert_eq!(update.response_lines, vec![format!("shallow {tip}")]);
    }

    /// A boundary is reopened only when the request reaches past it from what
    /// it wants. Reopening any other told the client to look for parents it was
    /// not being sent — and, now that those parents are sent, naming a commit
    /// no ref shows would fetch the history behind it.
    #[test]
    fn a_boundary_the_request_does_not_reach_stays() {
        let (_dir, repo_path, _) = repository_with_commit();
        let chain = commit_chain(&repo_path, 3);
        let git = crate::cli_gateway::GitCommandGateway::new().unwrap();
        // A commit with a history of its own that `main` never reaches.
        git.run_or_bail(
            &["checkout", "-q", "-b", "side", &chain[0]],
            Some(&repo_path),
        )
        .unwrap();
        let hidden = commit_chain(&repo_path, 2).pop().unwrap();
        let tip = chain[2].clone();

        for request in [
            ShallowRequest {
                deepen: Some(1),
                ..Default::default()
            },
            ShallowRequest {
                deepen: Some(1),
                deepen_relative: true,
                ..Default::default()
            },
            ShallowRequest {
                deepen: Some(i32::MAX as u32),
                ..Default::default()
            },
            ShallowRequest {
                deepen_not: vec![chain[1].clone()],
                ..Default::default()
            },
        ] {
            let request = ShallowRequest {
                shallows: vec![hidden.clone(), "a".repeat(40)],
                ..request
            };
            let update = build_shallow_update(
                &repo_path,
                std::slice::from_ref(&tip),
                &request,
                &mut HistoryWalk::for_request().0,
            )
            .unwrap()
            .expect("the request changes the depth");
            assert!(
                update
                    .response_lines
                    .iter()
                    .all(|line| !line.starts_with("unshallow ")),
                "{request:?} answered {:?}",
                update.response_lines
            );
        }
    }

    /// A line of `count` commits a second apart, oldest first, the first of
    /// which names a parent that is not in the repository: reading the history
    /// to its end fails.
    fn broken_line(repo_path: &Path, count: i64) -> Vec<String> {
        let repo = crate::repository::open(repo_path).unwrap();
        let mut parent = "a".repeat(40);
        (0..count)
            .map(|n| {
                let who = format!("Line <line@example.com> {} +0000", 1_700_000_000 + n);
                let commit = format!(
                    "tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\nparent {parent}\n\
                     author {who}\ncommitter {who}\n\ncommit {n}\n"
                );
                let commit =
                    gix::objs::CommitRef::from_bytes(commit.as_bytes(), gix::hash::Kind::Sha1)
                        .unwrap();
                parent = repo.write_object(commit).unwrap().to_string();
                parent.clone()
            })
            .collect()
    }

    /// A clone of two branches deepens one of them. The boundary of the other is
    /// behind nothing this request wants, and looking for it used to read the
    /// whole history, however long, to find that out.
    #[test]
    fn a_boundary_of_another_branch_does_not_cost_the_whole_history() {
        let (_dir, repo_path, other) = repository_with_commit();
        // `other` was committed just now, long after the line.
        let line = broken_line(&repo_path, 2500);
        let request = ShallowRequest {
            shallows: vec![line[2400].clone(), other],
            deepen: Some(1),
            deepen_relative: true,
            ..Default::default()
        };
        let update = build_shallow_update(
            &repo_path,
            &line[2499..],
            &request,
            &mut HistoryWalk::for_request().0,
        )
        .unwrap()
        .expect("the request changes the depth");
        assert_eq!(
            update.response_lines,
            vec![
                format!("shallow {}", line[2399]),
                format!("unshallow {}", line[2400]),
            ]
        );
    }

    /// Past its budget a request is refused, with no answer in part: by the
    /// number of commits, by the time, and by the request having gone away.
    #[test]
    fn a_walk_past_its_budget_gives_no_answer() {
        let (_dir, repo_path, _) = repository_with_commit();
        let line = broken_line(&repo_path, 100);
        let asking = |shallows: Vec<String>, depth: u32| ShallowRequest {
            shallows,
            deepen: Some(depth),
            ..Default::default()
        };
        let requests = [
            asking(vec![], 60),
            // Looking for a boundary, not counting a depth.
            asking(vec![line[10].clone()], INFINITE_DEPTH),
        ];
        let tip = &line[99..];
        for request in &requests {
            let (mut walk, _guard) = HistoryWalk::for_request();
            build_shallow_update(&repo_path, tip, request, &mut walk).unwrap();
            assert!(MAX_COMMITS_READ - walk.commits_left < 100, "{request:?}");

            let (mut walk, _guard) = HistoryWalk::for_request();
            walk.commits_left = 50;
            let error = build_shallow_update(&repo_path, tip, request, &mut walk).unwrap_err();
            let refusal = super::super::client_refusal(&error).expect("the client is told");
            assert!(refusal.reason().contains("too large"), "{refusal}");

            let (mut walk, _guard) = HistoryWalk::for_request();
            walk.deadline = Instant::now();
            let error = build_shallow_update(&repo_path, tip, request, &mut walk).unwrap_err();
            let refusal = super::super::client_refusal(&error).expect("the client is told");
            assert!(refusal.reason().contains("too long"), "{refusal}");

            let (mut walk, guard) = HistoryWalk::for_request();
            drop(guard);
            build_shallow_update(&repo_path, tip, request, &mut walk).unwrap_err();
            assert_eq!(walk.commits_left, MAX_COMMITS_READ, "{request:?}");
        }

        // What a clone with a depth of one costs, however long the history is.
        let (mut walk, _guard) = HistoryWalk::for_request();
        walk.commits_left = 1;
        build_shallow_update(&repo_path, tip, &asking(vec![], 1), &mut walk).unwrap();
    }

    /// `shallow` and `deepen-not` end up on a `rev-list` command line. A value
    /// that is not an object id (or, for `deepen-not`, a plain ref name) is
    /// refused when the request is parsed, as `want` and `have` are over v0/v1
    /// (`validated_oid`).
    #[test]
    fn shallow_and_deepen_not_values_that_are_not_ids_or_ref_names_are_refused() {
        let oid = "a".repeat(40);
        for line in [
            "shallow --max-count=1".to_string(),
            "shallow main".to_string(),
            format!("shallow {oid}\nwant {oid}"),
            "deepen-not --max-count=1".to_string(),
            "deepen-not ".to_string(),
            "deepen-not main^".to_string(),
            "deepen-not HEAD~1".to_string(),
            "deepen-not a..b".to_string(),
            "deepen-not main@{1}".to_string(),
            "deepen-not v1:path".to_string(),
            "deepen-not two words".to_string(),
            format!("deepen-not {}", "x".repeat(MAX_DEEPEN_NOT_LEN + 1)),
        ] {
            let error = parse_fetch_args(std::slice::from_ref(&line)).expect_err(&line);
            assert!(super::super::client_refusal(&error).is_some(), "{line:?}");
        }
    }

    #[test]
    fn deepen_not_accepts_a_full_id_or_a_ref_name() {
        let oid = "a".repeat(40);
        for value in [
            oid.as_str(),
            "main",
            "release/1.0",
            "refs/tags/v1.0",
            "feature-x_1",
        ] {
            let args = [format!("deepen-not {value}"), format!("shallow {oid}")];
            match parse_fetch_args(&args).unwrap() {
                CommandRequest::Fetch { shallow, .. } => {
                    assert_eq!(shallow.deepen_not, vec![value.to_string()]);
                    assert_eq!(shallow.shallows, vec![oid.clone()]);
                }
                other => panic!("expected Fetch, got {other:?}"),
            }
        }
    }

    /// `git clone --shallow-exclude=<ref>` sends a ref name, not an id, so
    /// restricting `deepen-not` to ids would break it.
    #[test]
    fn deepen_not_with_a_ref_name_cuts_the_history_as_the_id_does() {
        let (_dir, repo_path, oldest) = repository_with_commit();
        let git = crate::cli_gateway::GitCommandGateway::new().unwrap();
        git.run_or_bail(&["tag", "base"], Some(&repo_path)).unwrap();
        git.run_or_bail(
            &["commit", "--allow-empty", "-qm", "next"],
            Some(&repo_path),
        )
        .unwrap();
        let tip = git
            .run(&["rev-parse", "HEAD"], Some(&repo_path))
            .unwrap()
            .stdout_str()
            .trim()
            .to_string();

        for excluded in ["base".to_string(), oldest] {
            let request = ShallowRequest {
                deepen_not: vec![excluded],
                ..Default::default()
            };
            let update = build_shallow_update(
                &repo_path,
                std::slice::from_ref(&tip),
                &request,
                &mut HistoryWalk::for_request().0,
            )
            .unwrap()
            .expect("deepen-not changes the depth");
            assert_eq!(update.boundaries, vec![tip.clone()]);
            assert_eq!(update.response_lines, vec![format!("shallow {tip}")]);
        }
    }

    /// The second layer: whatever reaches `load_commit_graph`, `rev-list` does
    /// not take it for one of its own options.
    #[test]
    fn load_commit_graph_never_reads_a_value_as_an_option() {
        let (_dir, repo_path, tip) = repository_with_commit();
        let running = AtomicBool::new(false);
        for (starts, excluded) in [
            (vec!["--max-count=0".to_string()], vec![]),
            (vec![tip.clone()], vec!["--max-count=0".to_string()]),
        ] {
            assert!(
                load_commit_graph(&repo_path, &starts, None, &excluded, &running).is_err(),
                "{starts:?} {excluded:?}"
            );
        }
        let tip = std::slice::from_ref(&tip);
        let graph = load_commit_graph(&repo_path, tip, None, &[], &running).unwrap();
        assert_eq!(graph.len(), 1);
    }

    #[tokio::test]
    async fn ready_precedes_the_packfile_section_delimiter() {
        let oid = "a".repeat(40);
        let mut output = Vec::new();

        assert!(
            write_acknowledgments(&mut output, std::slice::from_ref(&oid))
                .await
                .unwrap()
        );

        let serialized = String::from_utf8(output).unwrap();
        let ack = serialized.find(&format!("ACK {oid}\n")).unwrap();
        let ready = serialized.find("ready\n").unwrap();
        assert!(ack < ready);
        assert!(serialized.ends_with("0001"));
    }

    #[tokio::test]
    async fn nak_ends_negotiation_without_a_following_section() {
        let mut output = Vec::new();

        assert!(!write_acknowledgments(&mut output, &[]).await.unwrap());

        let serialized = String::from_utf8(output).unwrap();
        assert!(serialized.contains("NAK\n"));
        assert!(serialized.ends_with("0000"));
        assert!(!serialized.ends_with("0001"));
    }

    // --- Protocol V2 command-request negotiation parsing ---

    /// Encode one pkt-line (`<4-hex-len><payload>`) for building request streams.
    fn pkt_bytes(data: &[u8]) -> Vec<u8> {
        let mut out = format!("{:04x}", data.len() + 4).into_bytes();
        out.extend_from_slice(data);
        out
    }

    #[tokio::test]
    async fn read_command_request_parses_ls_refs() {
        use std::io::Cursor;
        let mut buf = Vec::new();
        buf.extend_from_slice(&pkt_bytes(b"command=ls-refs\n"));
        buf.extend_from_slice(&pkt_bytes(b"agent=git/2.40\n"));
        buf.extend_from_slice(b"0001"); // delimiter → args section
        buf.extend_from_slice(&pkt_bytes(b"ref-prefix refs/heads/\n"));
        buf.extend_from_slice(&pkt_bytes(b"peel\n"));
        buf.extend_from_slice(&pkt_bytes(b"symrefs\n"));
        buf.extend_from_slice(b"0000"); // flush → end of request

        let mut reader = Cursor::new(buf);
        match read_command_request(&mut reader).await.unwrap() {
            CommandRequest::LsRefs {
                ref_patterns,
                peel,
                symrefs,
                unborn,
                ..
            } => {
                assert_eq!(ref_patterns, vec!["refs/heads/".to_string()]);
                assert!(peel);
                assert!(symrefs);
                assert!(!unborn);
            }
            other => panic!("expected LsRefs, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn read_command_request_parses_fetch_wants_and_haves() {
        use std::io::Cursor;
        let want = "a".repeat(40);
        let have = "b".repeat(40);
        let mut buf = Vec::new();
        buf.extend_from_slice(&pkt_bytes(b"command=fetch\n"));
        buf.extend_from_slice(&pkt_bytes(b"agent=git/2.40\n"));
        buf.extend_from_slice(b"0001");
        buf.extend_from_slice(&pkt_bytes(format!("want {want}\n").as_bytes()));
        buf.extend_from_slice(&pkt_bytes(format!("have {have}\n").as_bytes()));
        buf.extend_from_slice(&pkt_bytes(b"done\n"));
        buf.extend_from_slice(b"0000");

        let mut reader = Cursor::new(buf);
        match read_command_request(&mut reader).await.unwrap() {
            CommandRequest::Fetch {
                wants,
                haves,
                done,
                pack,
                ..
            } => {
                assert_eq!(wants, vec![want]);
                assert_eq!(haves, vec![have]);
                assert!(done);
                // Nothing asked for, nothing assumed.
                assert_eq!(pack, FetchPackOptions::default());
            }
            other => panic!("expected Fetch, got {other:?}"),
        }
    }

    /// card_54503ff49d6b: `thin-pack` and `ofs-delta` are fetch *arguments* in
    /// v2 — after the delimiter, where stock git sends them.
    #[tokio::test]
    async fn read_command_request_reads_pack_arguments() {
        use std::io::Cursor;
        let mut buf = Vec::new();
        buf.extend_from_slice(&pkt_bytes(b"command=fetch\n"));
        buf.extend_from_slice(b"0001");
        buf.extend_from_slice(&pkt_bytes(b"thin-pack\n"));
        buf.extend_from_slice(&pkt_bytes(b"ofs-delta\n"));
        buf.extend_from_slice(&pkt_bytes(format!("want {}\n", "a".repeat(40)).as_bytes()));
        buf.extend_from_slice(&pkt_bytes(b"done\n"));
        buf.extend_from_slice(b"0000");

        match read_command_request(&mut Cursor::new(buf)).await.unwrap() {
            CommandRequest::Fetch { pack, .. } => assert_eq!(
                pack,
                FetchPackOptions {
                    thin: true,
                    ofs_delta: true
                }
            ),
            other => panic!("expected Fetch, got {other:?}"),
        }
    }

    /// A repository whose `newer` commit rewrites one line of a file `older`
    /// already holds — the shape `pack-objects --thin` deltas against the
    /// excluded base.
    fn repository_with_a_deltifiable_change(
    ) -> (tempfile::TempDir, std::path::PathBuf, String, String) {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = dir.path().join("repo");
        let git = crate::cli_gateway::GitCommandGateway::new().unwrap();
        git.run_or_bail(&["init", "-q", repo_path.to_str().unwrap()], None)
            .unwrap();
        for args in [
            vec!["config", "user.email", "fetch@example.com"],
            vec!["config", "user.name", "Fetch"],
        ] {
            git.run_or_bail(&args, Some(&repo_path)).unwrap();
        }
        let body: String = (0..400)
            .map(|n| format!("line {n} of a file long enough to be worth a delta\n"))
            .collect();
        let commit = |text: &str, message: &str| {
            std::fs::write(repo_path.join("big.txt"), text).unwrap();
            git.run_or_bail(&["add", "big.txt"], Some(&repo_path))
                .unwrap();
            git.run_or_bail(&["commit", "-qm", message], Some(&repo_path))
                .unwrap();
            git.run(&["rev-parse", "HEAD"], Some(&repo_path))
                .unwrap()
                .stdout_str()
                .trim()
                .to_string()
        };
        let older = commit(&body, "older");
        let newer = commit(&body.replace("line 200 ", "line 200 changed "), "newer");
        (dir, repo_path, older, newer)
    }

    /// Fetch `want` with `have` over v2, and return the band-1 pack bytes.
    async fn v2_fetch_pack(repo_path: &Path, args: &[&str]) -> Vec<u8> {
        use std::io::Cursor;
        let mut request = pkt_bytes(b"command=fetch\n");
        request.extend_from_slice(b"0001");
        for arg in args {
            request.extend_from_slice(&pkt_bytes(format!("{arg}\n").as_bytes()));
        }
        request.extend_from_slice(&pkt_bytes(b"done\n"));
        request.extend_from_slice(b"0000");

        let mut response = Vec::new();
        handle_v2_http(&KeptInPlace(repo_path), Cursor::new(request), &mut response)
            .await
            .expect("v2 fetch succeeded");

        let mut reader = Cursor::new(response);
        let mut pack = Vec::new();
        loop {
            match read_pkt_line(&mut reader).await.unwrap() {
                PktLine::Data(payload) if payload.first() == Some(&1) => {
                    pack.extend_from_slice(&payload[1..]);
                }
                PktLine::Data(_) | PktLine::Delim => {}
                PktLine::Flush | PktLine::ResponseEnd => break,
            }
        }
        assert!(pack.starts_with(b"PACK"), "no pack in the response");
        pack
    }

    /// Run `git index-pack --strict` without `--fix-thin` on `pack`, inside the
    /// repository the client is fetching into — here the served one, which
    /// has every base. `--strict` wants the commit's parent to exist; only
    /// `--fix-thin` would let a delta borrow its base from the repository, so
    /// a thin pack fails on its unresolved deltas.
    fn index_pack(repo_path: &Path, pack: &[u8]) -> crate::cli_gateway::GitOutput {
        let dir = tempfile::tempdir().unwrap();
        let pack_path = dir.path().join("fetched.pack");
        std::fs::write(&pack_path, pack).unwrap();
        crate::cli_gateway::GitCommandGateway::new()
            .unwrap()
            .run(
                &["index-pack", "--strict", pack_path.to_str().unwrap()],
                Some(repo_path),
            )
            .unwrap()
    }

    /// A partial clone fetches the blobs its filter left out by id, through no
    /// advertisement. One the public history reaches is served; one only a
    /// server-private ref reaches is not (card_ad83ad72d14a).
    #[tokio::test]
    async fn a_partial_clone_gets_public_blobs_by_id_and_never_private_ones() {
        if crate::cli_gateway::global_gateway().is_err() {
            eprintln!("skipping v2 blob-want test: git not available");
            return;
        }
        let (_dir, repo_path, older, _newer) = repository_with_a_deltifiable_change();
        let git = crate::cli_gateway::GitCommandGateway::new().unwrap();
        let rev = |spec: &str| {
            git.run(&["rev-parse", spec], Some(&repo_path))
                .unwrap()
                .stdout_str()
                .trim()
                .to_string()
        };
        let public_blob = rev(&format!("{older}:big.txt"));

        // A commit only `refs/forks/x` holds, carrying a blob nothing else has.
        let private_blob = {
            std::fs::write(repo_path.join("secret.txt"), "fork-only content\n").unwrap();
            git.run_or_bail(&["add", "secret.txt"], Some(&repo_path))
                .unwrap();
            git.run_or_bail(&["commit", "-qm", "fork"], Some(&repo_path))
                .unwrap();
            let fork = rev("HEAD");
            git.run_or_bail(&["update-ref", "refs/forks/x", &fork], Some(&repo_path))
                .unwrap();
            git.run_or_bail(&["reset", "-q", "--hard", "HEAD~1"], Some(&repo_path))
                .unwrap();
            rev("refs/forks/x:secret.txt")
        };

        let pack = v2_fetch_pack(&repo_path, &[&format!("want {public_blob}")]).await;
        assert!(pack.len() > 32, "the public blob is packed");

        let mut request = pkt_bytes(b"command=fetch\n");
        request.extend_from_slice(b"0001");
        request.extend_from_slice(&pkt_bytes(format!("want {private_blob}\n").as_bytes()));
        request.extend_from_slice(&pkt_bytes(b"done\n"));
        request.extend_from_slice(b"0000");
        let mut response = Vec::new();
        let repo = KeptInPlace(&repo_path);
        let refused = handle_v2_http(&repo, std::io::Cursor::new(request), &mut response).await;
        let error = refused.expect_err("a blob only refs/forks reaches must not be served");
        assert!(format!("{error:#}").contains("not our ref"), "{error:#}");
        // The client hears why, as over v0/v1, and the transports can tell the
        // refusal from a failure of ours (card_bd1b7010d482).
        assert!(super::super::client_refusal(&error).is_some(), "{error:#}");
        assert_eq!(
            response,
            pkt_bytes(format!("ERR upload-pack: not our ref {private_blob}\n").as_bytes())
        );
    }

    /// One command over v2, and what the client is sent for it.
    async fn v2_command(repo_path: &Path, command: &str, args: &[&str]) -> (Result<()>, String) {
        let mut request = pkt_bytes(format!("command={command}\n").as_bytes());
        request.extend_from_slice(b"0001");
        for arg in args {
            request.extend_from_slice(&pkt_bytes(format!("{arg}\n").as_bytes()));
        }
        request.extend_from_slice(b"0000");
        let mut response = Vec::new();
        let repo = KeptInPlace(repo_path);
        let outcome = handle_v2_http(&repo, std::io::Cursor::new(request), &mut response).await;
        (outcome, String::from_utf8_lossy(&response).into_owned())
    }

    /// A refusal the client is told of, and nothing else: with neither a pack nor
    /// a size before it, and not taken for a failure of the server.
    fn assert_refused((outcome, response): (Result<()>, String), reason: &str) {
        let error = outcome.expect_err("the request is refused");
        assert!(super::super::client_refusal(&error).is_some(), "{error:#}");
        let told = String::from_utf8(pkt_bytes(format!("ERR {reason}\n").as_bytes())).unwrap();
        assert_eq!(response, told);
    }

    /// `pack-objects` packs the commit a tag names, with its history: whoever
    /// may not have the commit may not have it through a tag either
    /// (card_d7417fa5c1de).
    #[tokio::test]
    async fn a_tag_opens_no_commit_that_no_shown_ref_reaches() {
        let (_dir, repo_path, older, newer) = repository_with_a_deltifiable_change();
        let git = crate::cli_gateway::GitCommandGateway::new().unwrap();
        let run = |args: &[&str]| {
            let output = git.run(args, Some(&repo_path)).unwrap();
            output.ensure_success().unwrap();
            output.stdout_str().trim().to_string()
        };
        let tag = |name: &str, target: &str| {
            run(&["tag", "-a", "-m", name, name, target]);
            let id = run(&["rev-parse", &format!("refs/tags/{name}")]);
            run(&["update-ref", "-d", &format!("refs/tags/{name}")]);
            id
        };
        run(&["commit", "-q", "--allow-empty", "-m", "taken back"]);
        let gone = run(&["rev-parse", "HEAD"]);
        run(&["reset", "-q", "--hard", &newer]);
        let of_gone = tag("gone", &gone);
        let of_the_tag = tag("nested", &of_gone);
        for want in [&gone, &of_gone, &of_the_tag] {
            let answer = v2_command(&repo_path, "fetch", &[&format!("want {want}"), "done"]).await;
            assert_refused(answer, &format!("upload-pack: not our ref {want}"));
        }

        // A tag moved between the advertisement and the request, as in stock
        // git: everything it leads to is shown.
        let moved = tag("moved", &older);
        v2_fetch_pack(&repo_path, &[&format!("want {moved}")]).await;
        // But not one that only the server's own refs hold.
        run(&["update-ref", "refs/forks/x", &moved]);
        let answer = v2_command(&repo_path, "fetch", &[&format!("want {moved}"), "done"]).await;
        assert_refused(answer, &format!("upload-pack: not our ref {moved}"));
    }

    /// However many commits a request names, one process of git finds out whether
    /// they may be had, and the refusal still names the one that may not
    /// (card_9bc785ad81e7).
    #[tokio::test]
    async fn the_wants_of_a_request_are_checked_by_one_process() {
        let (_dir, repo_path, _commit) = repository_with_commit();
        let git = crate::cli_gateway::GitCommandGateway::new().unwrap();
        let commits = commit_chain(&repo_path, 30);
        let hidden = {
            git.run_or_bail(&["checkout", "-q", "--detach"], Some(&repo_path))
                .unwrap();
            let hidden = commit_chain(&repo_path, 3).remove(1);
            git.run_or_bail(&["checkout", "-q", "-"], Some(&repo_path))
                .unwrap();
            hidden
        };
        let mut args: Vec<String> = commits.iter().map(|id| format!("want {id}")).collect();
        args.extend(args.clone());
        args.push("done".into());
        let fetch = async |args: &[String]| {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            crate::test_support::usage::take_git_commands(&repo_path);
            let answer = v2_command(&repo_path, "fetch", &args).await;
            let walks = crate::test_support::usage::take_git_commands(&repo_path)
                .into_iter()
                .filter(|command| command.starts_with("rev-list"))
                .count();
            (answer, walks)
        };

        let ((outcome, _), walks) = fetch(&args).await;
        outcome.unwrap();
        assert_eq!(walks, 1);

        args.insert(20, format!("want {hidden}"));
        let (answer, walks) = fetch(&args).await;
        assert_refused(answer, &format!("upload-pack: not our ref {hidden}"));
        assert_eq!(walks, 1);
    }

    /// Git's own answers one command to a request, and the limits of a request are
    /// none if it may bring thousands.
    #[tokio::test]
    async fn an_http_request_is_one_command() {
        let (_dir, repo_path, _commit) = repository_with_commit();
        let mut request = pkt_bytes(b"command=ls-refs\n");
        request.extend_from_slice(b"00010000");
        let mut once = Vec::new();
        let repo = KeptInPlace(&repo_path);
        handle_v2_http(&repo, std::io::Cursor::new(&request), &mut once)
            .await
            .unwrap();
        assert!(!once.is_empty());
        let mut response = Vec::new();
        handle_v2_http(
            &repo,
            std::io::Cursor::new(request.repeat(3)),
            &mut response,
        )
        .await
        .unwrap();
        assert_eq!(response, once);
    }

    /// The commits a client names go to git as a list: there can be more of them
    /// than a command line holds.
    #[tokio::test]
    async fn a_date_is_applied_to_more_wants_than_a_command_line_holds() {
        let (_dir, repo_path, commit) = repository_with_commit();
        let want = format!("want {commit}");
        let mut args = vec![want.as_str(); 60_000];
        args.extend(["deepen-since 1", "done"]);
        let (outcome, _) = v2_command(&repo_path, "fetch", &args).await;
        outcome.unwrap();
    }

    /// A thin pack is what keeps `git fetch --depth 1` small. Without `--thin` git
    /// looks at none of what the client has when a boundary parts it from the new
    /// commit, and packs the whole tree again.
    #[tokio::test]
    async fn a_shallow_clone_is_brought_up_to_date_with_what_changed() {
        let (_dir, repo_path, older, newer) = repository_with_a_deltifiable_change();
        let (want, have) = (format!("want {newer}"), format!("have {older}"));
        let boundary = format!("shallow {older}");
        let args = ["thin-pack", &boundary, "deepen 1", &want, &have];
        let pack = v2_fetch_pack(&repo_path, &args).await;
        let whole = v2_fetch_pack(&repo_path, &["deepen 1", &want]).await;
        assert!(
            pack.len() * 2 < whole.len(),
            "{} bytes, and {} for a new clone",
            pack.len(),
            whole.len()
        );
    }

    /// `object-info` is not offered, and answering it told anybody who reads the
    /// repository of every object in it, hidden ones included
    /// (card_d7417fa5c1de).
    #[tokio::test]
    async fn a_command_that_is_not_offered_is_refused() {
        let (_dir, repo_path, commit) = repository_with_commit();
        for (command, args) in [
            ("object-info", vec!["size".into(), format!("oid {commit}")]),
            ("object-info", vec![format!("oid {}", "b".repeat(40))]),
            ("bundle-uri", vec![]),
        ] {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let answer = v2_command(&repo_path, command, &args).await;
            assert_refused(answer, "unsupported protocol v2 command");
        }
    }

    /// `sparse:oid` reads its patterns from any object of the repository, by id
    /// or as `<ref>:<path>`, and the pack then tells what they say. Stock git
    /// lets a client name every kind; these are the ones partial clones use
    /// (card_d7417fa5c1de).
    #[tokio::test]
    async fn only_the_filters_of_a_partial_clone_are_passed_on() {
        let (_dir, repo_path, _older, newer) = repository_with_a_deltifiable_change();
        let want = format!("want {newer}");
        for filter in [
            "sparse:oid=HEAD:big.txt",
            "sparse:oid=refs/forks/x:secret.txt",
            "sparse:path=big.txt",
            "combine:blob:none+tree:0",
            "object:type=blob",
            "blob:limit=",
            "blob:limit=-1",
            "blob:limit=1t",
            "blob:limit=1 m",
            "blob:limit=k",
            "blob:limit=18446744073709551616",
            "blob:limit=18014398509481984k",
            "tree:",
            "tree:+1",
            "tree:1k",
            "blob:none\u{0}",
            "",
        ] {
            let filter = format!("filter {filter}");
            let answer = v2_command(&repo_path, "fetch", &[&want, &filter, "done"]).await;
            assert_refused(answer, "unsupported partial clone filter");
        }
        for filter in [
            "blob:none",
            "blob:limit=0",
            "blob:limit=1048576",
            "blob:limit=1k",
            "blob:limit=2M",
            "blob:limit=1g",
            "tree:0",
            "tree:3",
        ] {
            v2_fetch_pack(&repo_path, &[&want, &format!("filter {filter}")]).await;
        }
    }

    /// Over v0/v1 they always were, see `validated_oid`.
    #[tokio::test]
    async fn a_want_or_have_that_is_no_object_id_is_refused_and_no_failure() {
        let (_dir, repo_path, commit) = repository_with_commit();
        let want = format!("want {commit}");
        for args in [
            vec!["want HEAD", "done"],
            vec!["want --all", "done"],
            vec![&want, "have HEAD", "done"],
            vec![&want, "have abc"],
        ] {
            let answer = v2_command(&repo_path, "fetch", &args).await;
            assert_refused(
                answer,
                "upload-pack object id must be 40 hexadecimal characters",
            );
        }
    }

    /// card_54503ff49d6b: a v2 client that did not send `thin-pack` gets a
    /// self-contained pack; one that did gets a thin one.
    #[tokio::test]
    async fn fetch_sends_a_thin_pack_only_when_the_client_asks_for_one() {
        if crate::cli_gateway::global_gateway().is_err() {
            eprintln!("skipping v2 thin-pack test: git not available");
            return;
        }
        let (_dir, repo_path, older, newer) = repository_with_a_deltifiable_change();
        let want = format!("want {newer}");
        let have = format!("have {older}");

        let full = v2_fetch_pack(&repo_path, &[&want, &have]).await;
        let indexed = index_pack(&repo_path, &full);
        assert!(
            indexed.status.success(),
            "a pack the client did not ask to be thin must resolve on its own: {}",
            indexed.stderr_str()
        );

        let thin = v2_fetch_pack(&repo_path, &["thin-pack", &want, &have]).await;
        let indexed = index_pack(&repo_path, &thin);
        assert!(
            !indexed.status.success(),
            "a requested thin pack must delta against the client's base"
        );
        assert!(
            thin.len() < full.len(),
            "the thin pack must be the smaller one"
        );
    }

    #[tokio::test]
    async fn read_command_request_empty_flush_yields_flush() {
        use std::io::Cursor;
        let mut reader = Cursor::new(Vec::from(b"0000".as_slice()));
        assert!(matches!(
            read_command_request(&mut reader).await.unwrap(),
            CommandRequest::Flush
        ));
    }

    #[tokio::test]
    async fn read_command_request_errors_on_garbage_header() {
        // A non-hex pkt-line header on the negotiation stream must error, not panic.
        use std::io::Cursor;
        let mut reader = Cursor::new(Vec::from(b"zzzz".as_slice()));
        assert!(read_command_request(&mut reader).await.is_err());
    }

    #[tokio::test]
    async fn read_command_request_errors_on_non_numeric_deepen() {
        // A hostile `deepen <non-number>` arg must be rejected as Err (the
        // parse().context path), never unwrapped into a panic.
        use std::io::Cursor;
        let mut buf = Vec::new();
        buf.extend_from_slice(&pkt_bytes(b"command=fetch\n"));
        buf.extend_from_slice(b"0001");
        buf.extend_from_slice(&pkt_bytes(b"deepen notanumber\n"));
        buf.extend_from_slice(b"0000");

        let mut reader = Cursor::new(buf);
        assert!(read_command_request(&mut reader).await.is_err());
    }

    #[tokio::test]
    async fn command_frames_refuse_entries_past_the_ceiling() {
        use std::io::Cursor;
        let mut buf = pkt_bytes(b"command=fetch\n");
        buf.extend_from_slice(&pkt_bytes(b"agent=git/2.40\n"));
        let mut reader = Cursor::new(buf);

        let error = read_command_frames_with_limits(&mut reader, 1, 1024)
            .await
            .expect_err("the second retained frame must be refused");

        assert!(error.to_string().contains("entry limit"), "{error:#}");
    }

    #[tokio::test]
    async fn command_frames_refuse_wire_bytes_past_the_ceiling() {
        use std::io::Cursor;
        let mut reader = Cursor::new(pkt_bytes(b"command=fetch\n"));

        let error = read_command_frames_with_limits(&mut reader, 10, 4)
            .await
            .expect_err("a frame above the byte ceiling must be refused");

        assert!(error.to_string().contains("byte limit"), "{error:#}");
    }
}
