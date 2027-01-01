//! Git receive-pack protocol implementation (git push).
//!
//! Supports split HTTP reader/writer after advertisement and a single
//! bidirectional SSH stream. Both production receive paths select the variant
//! that carries the caller's pre-receive rejections when policy requires it.

use std::path::Path;

use anyhow::{bail, Context, Result};
use rg_process::work_lock::{run_blocking, WorkLock};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt, BufReader};

use super::locked_paths::{self, LockedPaths};
use super::pack_end::OnePack;
use super::push_checks::{commits_named, tip_kinds, Move, PushedHistory, Suspects};
use super::ClientRefusal;
use crate::pkt_line::{read_pkt_line, write_flush, write_pkt_line, PktLine};
use crate::ref_transaction::{change_refs, RefChange, Refused, Unfinished, Was};
use crate::refname::{check_new_refname_length, validate_refname};
use crate::sideband;
use crate::signatures::CheckEnd;

mod arrived;
use arrived::{is_out_of_room, NO_ROOM};
pub use arrived::{report_no_room, ArrivedPush, PublishedPush};

pub use super::locked_paths::LockCheckTooLong;

pub(super) const NULL_SHA1: &str = "0000000000000000000000000000000000000000";

/// The `ng` reason for a push into one of the server's own namespaces — see
/// [`crate::ref_advertisement::is_server_owned`].
pub const SERVER_OWNED_NAMESPACE: &str = "server-owned namespace";

/// What receive-pack advertises, over every transport: the SSH stream builds
/// its advertisement here, and the HTTP `info/refs` answer takes this same
/// string — two copies once drifted, and a stock client refused
/// `git push origin :branch` over HTTP because only the SSH one said
/// `delete-refs` (card_2060696224ff).
pub const CAPABILITIES: &str =
    "report-status report-status-v2 delete-refs side-band-64k agent=plombir-git/0.1";

/// Hard ceiling for one incoming pack (1 GiB), shared by HTTP, SSH and direct
/// library callers. The CLI indexer streams under this bound; the native gix
/// path spools to disk under the same bound instead of retaining the pack in a
/// `Vec`.
pub const MAX_PACK_INPUT_BYTES: usize = 1024 * 1024 * 1024;

/// The most memory the indexer may ask for at once, so the largest object a
/// delta may grow into.
///
/// A delta names the size of its result, and both indexers allocate it before
/// they apply a byte: a pack of a kilobyte took 800 MiB of `git index-pack`.
/// The unpack budget of [`OnePack`] counts a delta as sent and cannot see this.
/// Both indexers have the limit built in and leave it off — `alloc_limit_bytes`
/// in gix, [`GIT_ALLOC_LIMIT`] in git.
///
/// Large files are no reason to raise it. Git makes no deltas of anything above
/// `core.bigFileThreshold`, 512 MiB, and `index-pack` streams such a blob
/// instead of holding it. (The opt-in native indexer holds it, so there the
/// limit is also the largest blob.)
const MAX_INDEXER_ALLOCATION_BYTES: usize = 1024 * 1024 * 1024;

/// Where git reads the limit from. It takes no `-c` setting for it.
const GIT_ALLOC_LIMIT: &str = "GIT_ALLOC_LIMIT";

/// How far the pack of a push that needs none of it is followed.
///
/// The pack is read only so that its sender gets to the report. That is worth
/// a second of work, not half a minute: this much is more than the whole
/// history of a project of a hundred megabytes, and half a second of zeros.
/// Past it the report goes out at once and the rest stays unread.
const MAX_DRAINED_BYTES: usize = 256 * 1024 * 1024;

/// Result of processing a push for a single ref update.
#[derive(Clone, Debug)]
pub struct RefUpdate {
    pub old_sha: String,
    pub new_sha: String,
    pub refname: String,
    pub status: String,
    pub message: String,
}

/// Everything the transport decided about one pusher before the push is read.
///
/// Loaded by the caller — branch and tag protection, the repository's pull
/// mirror, the LFS locks other people hold — and enforced here, so HTTP and SSH
/// cannot drift apart. `Default` is "no policy applies", which a caller may
/// legitimately know; it is not the same as a caller that never asked
/// (card_6cb7471a52b2).
#[derive(Clone, Debug, Default)]
pub struct PushPolicy {
    /// `(pattern, message)` pairs: an update whose ref matches a pattern (see
    /// [`ref_matches_rejection_pattern`]) is refused with that message, before
    /// any object is read. The first match wins.
    pub rejected_refs: Vec<(String, String)>,
    /// Ref patterns every new commit of which must carry a valid signature.
    pub require_signed_refs: Vec<String>,
    /// A snapshot of the instance's registered keys, not the host keyring.
    pub signing_keys: Vec<crate::signatures::RegisteredSigningKey>,
    /// `(pattern, message)` pairs for refs whose history may only grow: an
    /// update of an existing matching ref is refused with that message unless
    /// its old value is an ancestor of the new one (card_a5c343996db3). A ref
    /// being created has no history to rewrite and is not affected.
    pub fast_forward_only_refs: Vec<(String, String)>,
    /// LFS locks held by someone other than the pusher. A new commit that
    /// changes one of these paths refuses its ref.
    pub foreign_locks: Vec<ForeignLock>,
    /// `(pattern, message)` pairs for refs no pusher may delete — protected
    /// branches, whoever may push to them. The branch `HEAD` names is refused
    /// on top of these, by receive-pack itself
    /// ([`CURRENT_BRANCH_DELETION`]).
    pub undeletable_refs: Vec<(String, String)>,
    /// The refs the pusher's credential may write at all, when it is confined
    /// to some (a token issued for an agent run, ADR-0001 D3) — see
    /// [`ref_write_admitted`]. A push with even one update outside is refused
    /// whole: every update, so a multi-ref push cannot land its admitted half.
    pub write_ref_scope: Option<String>,
    /// What the caller has to have written down before any ref moves. A push it
    /// fails moves none.
    pub before_publish: Option<std::sync::Arc<dyn BeforePublish>>,
    /// Keeps the objects of the repository from being deleted while a push that
    /// puts a ref on some of them is read, checked and published.
    pub keep_objects: Option<std::sync::Arc<dyn KeepObjects>>,
}

impl PushPolicy {
    /// First matching rejection reason for `refname` from `rejected_refs`
    /// (pull mirror read-only, token narrowing, branch/tag protection).
    pub fn rejection_reason(&self, refname: &str) -> Option<&str> {
        self.rejected_refs
            .iter()
            .find(|(pattern, _)| ref_matches_rejection_pattern(refname, pattern))
            .map(|(_, message)| message.as_str())
    }
}

/// The caller's own step between the last check of a push and its first ref
/// write ([`PushPolicy::before_publish`]).
pub trait BeforePublish: Send + Sync + std::fmt::Debug {
    /// `updates` are all the updates of the push to the repository at
    /// `repo_path`, each with the verdict the checks left it: only the `ok` ones
    /// are about to be written, and any of those can still fail. The step may
    /// refuse one itself, by its status and message. An error is the server's
    /// failure, not a refusal of the push.
    ///
    /// What comes back is dropped once the refs are written, or are known not to
    /// be: a lock the step judged them under.
    fn before_publish<'a>(
        &'a self,
        repo_path: &'a Path,
        updates: &'a mut [RefUpdate],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<HeldWhilePublishing>> + Send + 'a>>;
}

/// Holds off whoever deletes objects ([`PushPolicy::keep_objects`]).
///
/// The check that everything a pushed commit reaches is here also finds objects
/// no ref reaches. Deleted between that check and the write of the ref, they
/// would leave a branch with a hole in it.
pub trait KeepObjects: Send + Sync + std::fmt::Debug {
    /// The push is received, checked and published under the lock that comes
    /// back. An error with a [`ClientRefusal`] refuses it for now, in words for
    /// its sender.
    fn keep_objects<'a>(&'a self, repo_path: &'a Path) -> KeptObjects<'a>;
}

/// What [`KeepObjects::keep_objects`] answers.
pub type KeptObjects<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<WorkLock>> + Send + 'a>>;

/// What a [`BeforePublish`] step holds until the refs of the push are written.
pub type HeldWhilePublishing = Option<Box<dyn Send>>;

/// One path locked by another person, as [`PushPolicy::foreign_locks`] carries
/// it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForeignLock {
    /// The locked path, repository-relative, exactly as the lock spells it.
    pub path: String,
    /// The lock holder's username, for the refusal the pusher reads.
    pub owner: String,
}

impl ForeignLock {
    /// What a writer refused by this lock reads — the same words over
    /// receive-pack, the web editor and a merge.
    pub fn refusal(&self) -> String {
        format!("path '{}' is locked by {}", self.path, self.owner)
    }
}

/// Ref updates a push has already applied, kept somewhere a cancelled future
/// cannot take them with it.
///
/// [`ReceivePackOutcome`] carries the landed updates home for every failure
/// that still lets the push handler *return*. Cancellation is not one of those:
/// both transports bound the whole handler with a wall-clock budget
/// (`timeouts.git_stream_secs`, 300 s by default), and an elapsed budget simply
/// drops the future — no outcome is produced, however far the push had got.
///
/// The window is not theoretical. `update_ref` runs at the very end of the
/// push, so the last thing the budget can interrupt is exactly the
/// report-status write and the response drain that follow a branch which has
/// already moved; a first push of a large repository over a slow link reaches
/// that point around the 300 s mark as a matter of course. The hooks are owed
/// all the same, and there is no second chance: the retry carries no objects
/// and is answered `Everything up-to-date` (card_ca431156e7df).
///
/// So the transport creates the sink *outside* the timeout, hands it to the
/// handler, and reads it on every path that came back without an outcome.
///
/// The writes themselves are not cancelled with the future: they run on a
/// blocking thread and may still be moving branches when the budget has run
/// out. So before reading, wait for [`Self::settled`]; read too early, the sink
/// is empty, and the branches move afterwards with no hooks (card_bad1d1a2ca97).
#[derive(Clone, Debug, Default)]
pub struct AppliedRefUpdates {
    landed: std::sync::Arc<std::sync::Mutex<Vec<RefUpdate>>>,
    /// How many publications are writing refs. One push has at most one.
    publishing: std::sync::Arc<tokio::sync::watch::Sender<usize>>,
}

/// Says that a publication is on its way for as long as it lives. Dropping it
/// is how the publication ends, a panic and a task that never ran included.
struct Publishing(std::sync::Arc<tokio::sync::watch::Sender<usize>>);

impl Drop for Publishing {
    fn drop(&mut self) {
        self.0.send_modify(|publishing| *publishing -= 1);
    }
}

impl AppliedRefUpdates {
    /// An empty sink. Create it *before* the future that may be cancelled —
    /// one created inside dies with it, which is the whole defect.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record what this push applied. Called by the receive-pack handler on the
    /// far side of its point of no return, where no `.await` separates the last
    /// `update_ref` from this write, so cancellation cannot slip in between
    /// them. Nothing else has business writing here — but a transport's own
    /// tests do need to build the sink in the state the handler leaves it in.
    pub fn record(&self, updates: &[RefUpdate]) {
        let mut landed = self.lock();
        landed.clear();
        landed.extend_from_slice(updates);
    }

    /// Announce a publication. Called before it is handed to its thread, with
    /// no `.await` in between, so a cancelled push either has announced it or
    /// never starts it.
    fn publishing(&self) -> Publishing {
        self.publishing.send_modify(|publishing| *publishing += 1);
        Publishing(self.publishing.clone())
    }

    /// Wait until no publication is writing refs. Returns at once for a push
    /// that never got that far; otherwise it takes as long as the writes do,
    /// since what they did is not known earlier.
    pub async fn settled(&self) {
        let mut publishing = self.publishing.subscribe();
        // The sender is in `self`, so the channel cannot close.
        publishing
            .wait_for(|publishing| *publishing == 0)
            .await
            .ok();
    }

    /// Take what landed, or `None` when the push never reached its refs. Await
    /// [`Self::settled`] first.
    ///
    /// Read this only on a path that came back *without* a
    /// [`ReceivePackOutcome`]: a run that returned one already carries the same
    /// updates there, and firing the hooks off both would run them twice.
    pub fn take_landed(&self) -> Option<Vec<RefUpdate>> {
        let mut landed = self.lock();
        (!landed.is_empty()).then(|| std::mem::take(&mut *landed))
    }

    /// A poisoned sink still holds the only record of a landed push, so the
    /// panic of some other holder must not cost the hooks their updates.
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<RefUpdate>> {
        self.landed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Outcome of a receive-pack run that reached its point of no return.
///
/// By the time a caller holds one of these the push has *happened*: the pack is
/// indexed and every accepted ref has already been written to `refs/*`. The
/// only work left was telling the client about it, and that step is reported in
/// `report_status` instead of destroying the run — an EPIPE from a client that
/// hit Ctrl-C, a dead HTTP duplex reader or a cancelled future must not cost
/// the push its CI pipeline, its `push` webhook, its watch fan-out or the
/// head-SHA refresh of the open PRs on the branch. There is no second chance to
/// run them: the refs are already at the new SHA, so a repeated `git push`
/// carries no objects and gets `Everything up-to-date` (card_abd7384eed60).
#[derive(Debug)]
pub struct ReceivePackOutcome {
    /// The ref updates this push applied — each one carrying its own per-ref
    /// `status`. Feed these to the post-push hooks on *every* branch, including
    /// the ones that answer the client with an error.
    pub ref_updates: Vec<RefUpdate>,
    /// `Ok` when the client received its report-status, `Err` when the refs
    /// landed but the response never reached it. The transport still owes the
    /// client a failure in that case (HTTP 5xx / SSH exit 1) — it genuinely
    /// does not know what happened to its push.
    pub report_status: Result<()>,
}

/// Both halves of a push over SSH at once, for a test to which it does not matter who
/// keeps the repository between them.
#[cfg(test)]
async fn handle_receive_pack_stream_with_rejections<S>(
    repo_path: &Path,
    stream: &mut S,
    policy: PushPolicy,
    applied: &AppliedRefUpdates,
) -> Result<ReceivePackOutcome>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let staging = std::env::temp_dir();
    let repo = super::KeptInPlace(repo_path);
    let arrived = ArrivedPush::receive(&repo, stream, &staging, &policy, 0, || Ok(())).await?;
    let published = arrived.publish(repo_path, &policy, applied).await?;
    Ok(published.report(stream).await)
}

/// Handle receive-pack for HTTP mode with a caller-provided pre-receive validator.
pub async fn handle_receive_pack_http_with_rejections<R, W>(
    repo_path: &Path,
    reader: R,
    mut writer: W,
    policy: PushPolicy,
    applied: &AppliedRefUpdates,
) -> Result<ReceivePackOutcome>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut reader = BufReader::new(reader);

    let ReceivedPush {
        updates: ref_updates,
        report,
        refusal,
    } = process_push_with_rejections(repo_path, &mut reader, &policy, applied).await?;
    // Point of no return: the line above indexed the pack and wrote every
    // accepted ref. `send_response` is an ordinary network write and may fail
    // for reasons that have nothing to do with the push, so its error travels
    // *beside* the applied updates rather than through `?` — see
    // [`ReceivePackOutcome`].
    let report_status = send_response(&mut writer, &ref_updates, report, refusal.as_deref()).await;
    Ok(ReceivePackOutcome {
        ref_updates,
        report_status,
    })
}

/// Build the list of refs with their SHAs for advertisement.
fn build_ref_list(repo_path: &Path) -> Result<Vec<(String, String)>> {
    let advertisement = crate::ref_advertisement::collect_for_clients(repo_path)?;
    let mut refs = advertisement.refs;

    if let Some(head_oid) = advertisement.head_oid {
        refs.insert(0, (head_oid, "HEAD".to_string()));
    }

    if refs.is_empty() {
        // Empty repo — add a null ref
        refs.push((
            "0000000000000000000000000000000000000000".to_string(),
            "capabilities^{}".to_string(),
        ));
    }

    Ok(refs)
}

/// Build ref advertisement pkt-lines for receive-pack.
fn build_ref_advertisement(ref_list: &[(String, String)], _service: &str) -> Vec<PktLine> {
    let mut lines = Vec::new();

    // Capabilities for receive-pack:
    // - report-status: server will send ref update status after receiving the push
    // - report-status-v2: extended status format (we respond in v1-compatible way)
    // - side-band-64k: server can send progress/error on sideband during pack receipt
    // - agent: server identification
    // NOTE: We do NOT advertise atomic (all-or-nothing ref updates) because
    // we process refs sequentially.
    let caps = CAPABILITIES;

    if let Some((sha, refname)) = ref_list.first() {
        let line = format!("{} {}\0{}", sha, refname, caps);
        lines.push(PktLine::Data(line.into_bytes()));
    }

    for (sha, refname) in ref_list.iter().skip(1) {
        let line = format!("{} {}", sha, refname);
        lines.push(PktLine::Data(line.into_bytes()));
    }

    lines
}

/// What the client asked to hear back once the push is done, from the
/// capabilities on its first command line.
///
/// The advertisement offers `report-status`, `report-status-v2` and
/// `side-band-64k`; offering is not agreeing. A client that did not ask for a
/// report reads none, and one that did not ask for the sideband reads the
/// report as plain pkt-lines — the sideband frame it never negotiated would
/// be garbage to it (card_c5ac69953162).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ReportRequest {
    /// `report-status` or `report-status-v2`: the v1 lines this server writes
    /// are a valid v2 report too, whose `option` lines are optional.
    report_status: bool,
    side_band_64k: bool,
}

impl ReportRequest {
    fn from_capabilities(capabilities: &str) -> Self {
        let asked = |wanted: &str| {
            capabilities
                .split(' ')
                .any(|capability| capability == wanted)
        };
        Self {
            report_status: asked("report-status") || asked("report-status-v2"),
            side_band_64k: asked("side-band-64k"),
        }
    }
}

/// The updates a push produced, and how the client asked to be told of them.
#[derive(Debug)]
struct ReceivedPush {
    updates: Vec<RefUpdate>,
    report: ReportRequest,
    /// The reason the whole request was refused on the client's account, when
    /// it was. Reported as `unpack <reason>` — the one line of report-status
    /// that speaks for the push as a whole — and never as a server failure.
    refusal: Option<String>,
}

/// Request-private object store. Git reads new objects here while policy is
/// checked; only an accepted ref can cause its pack to enter the live store.
struct IncomingObjects {
    directory: tempfile::TempDir,
    _active: std::fs::File,
    objects: String,
    live_objects: String,
}

impl IncomingObjects {
    fn new(repo_path: &Path) -> Result<Self> {
        let live = repo_path.join("objects").canonicalize()?;
        let directory = tempfile::Builder::new()
            .prefix(".receive-quarantine-")
            .tempdir_in(&live)?;
        let active = std::fs::File::create(directory.path().join("active.lock"))?;
        active.lock()?;
        let objects = directory.path().join("objects");
        std::fs::create_dir(&objects)?;
        std::fs::create_dir(objects.join("pack"))?;
        Ok(Self {
            directory,
            _active: active,
            objects: objects
                .to_str()
                .context("repository quarantine path is not UTF-8")?
                .to_owned(),
            live_objects: live
                .to_str()
                .context("repository object path is not UTF-8")?
                .to_owned(),
        })
    }

    fn git_env(&self) -> [(&str, &str); 2] {
        [
            ("GIT_OBJECT_DIRECTORY", &self.objects),
            ("GIT_ALTERNATE_OBJECT_DIRECTORIES", &self.live_objects),
        ]
    }

    fn promote(&self) -> Result<()> {
        let staged = self.directory.path().join("objects/pack");
        let live = Path::new(&self.live_objects).join("pack");
        let mut linked = Vec::new();
        let result = (|| -> Result<()> {
            for entry in std::fs::read_dir(&staged)? {
                let source = entry?.path();
                if source
                    .extension()
                    .is_none_or(|extension| extension != "idx")
                {
                    continue;
                }
                let pack = source.with_extension("pack");
                if !pack.is_file() {
                    anyhow::bail!("quarantined pack has no packfile");
                }
                // Readers discover a pack through its index. Publish the pack
                // first and the index second, each with a no-replace link.
                for path in [&pack, &source] {
                    let target = live.join(path.file_name().context("pack has no filename")?);
                    match std::fs::hard_link(path, &target) {
                        Ok(()) => linked.push(target),
                        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(error) => return Err(error.into()),
                    }
                }
            }
            Ok(())
        })();
        if result.is_err() {
            for path in linked.into_iter().rev() {
                if let Err(error) = std::fs::remove_file(&path) {
                    tracing::warn!(path = %path.display(), %error, "failed to undo pack publication");
                }
            }
        }
        result
    }
}

/// The update commands of one push, as read off the wire.
struct CommandList {
    updates: Vec<RefUpdate>,
    report: ReportRequest,
    /// Whether the client follows the commands with a pack. Git sends none
    /// when every command is a deletion, and reading for one then would wait
    /// for bytes that never come — on SSH, until the stream budget runs out.
    pack_follows: bool,
    refusal: Option<String>,
    /// Whether the client announced `shallow <oid>` lines: it pushes from a
    /// shallow clone, whose history ends at commits it does not have the
    /// parents of.
    shallow: bool,
}

/// The prefix of the lines a shallow clone sends ahead of its commands, one
/// per commit at its shallow boundary (`send-pack` writes them before the
/// first command, whenever the pushing repository is shallow).
const SHALLOW_LINE: &[u8] = b"shallow ";

/// A command line split into its three fields and the capabilities, before
/// anything is decided about it. Bytes, not `str`: the line is only decoded
/// once it is known to be a command, so a non-UTF-8 refname is the pusher's
/// mistake to be told about rather than a decode failure of ours.
fn split_command_line(bytes: &[u8]) -> (&[u8], &[u8]) {
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    match bytes.iter().position(|byte| *byte == 0) {
        Some(nul) => (&bytes[..nul], &bytes[nul + 1..]),
        None => (bytes, &[]),
    }
}

/// Whether a raw command line asks to *write* an object: its second field is
/// a non-null object id. Used where the line is not otherwise trusted — to
/// know whether a pack follows the commands of a refused push.
fn command_writes_an_object(command: &[u8]) -> bool {
    // A shallow line names a commit too, but it is the client's history, not
    // a value it writes — a deletion pushed from a shallow clone sends no pack.
    if command.starts_with(SHALLOW_LINE) {
        return false;
    }
    command
        .split(|byte| byte.is_ascii_whitespace())
        .filter(|field| !field.is_empty())
        .nth(1)
        .is_some_and(|new| new != NULL_SHA1.as_bytes())
}

/// Read the update commands up to their flush.
///
/// What the client sent wrong *as a whole* — more command bytes or more
/// commands than the server accepts, a command that is not UTF-8, a frame
/// that is not a pkt-line — is a [`CommandList::refusal`], not an `Err`: the
/// client is told why in its report-status and the transport answers it as a
/// delivered protocol response, logged at warn (card_9e8736a9de16). `Err` is
/// left for the transport failing under us.
async fn read_update_commands<R>(reader: &mut BufReader<R>) -> Result<CommandList>
where
    R: AsyncRead + Unpin,
{
    let mut updates = Vec::new();
    let mut negotiation_bytes = 0_usize;
    let mut pack_follows = false;
    let mut shallow = false;
    // Capabilities ride on the first command line only — the first line
    // after any `shallow` lines, never the first pkt-line of the request.
    let mut report = None;

    loop {
        let pkt = match read_pkt_line(reader).await {
            Ok(pkt) => pkt,
            Err(error) => {
                let Some(refusal) = super::client_refusal(&error) else {
                    return Err(error);
                };
                // A frame the pkt-line grammar does not allow: there is no
                // telling where the next command starts, so nothing after it
                // can be read — the report goes out and the request ends.
                return Ok(CommandList {
                    updates,
                    report: report.unwrap_or_default(),
                    pack_follows: false,
                    refusal: Some(refusal.reason().to_string()),
                    shallow,
                });
            }
        };

        // Delim/ResponseEnd are V2-only and shouldn't appear in V1 protocol
        let bytes = match pkt {
            PktLine::Flush => break,
            PktLine::Delim | PktLine::ResponseEnd => continue,
            PktLine::Data(bytes) => bytes,
        };
        let (command, capabilities) = split_command_line(&bytes);
        let shallow_line = report.is_none() && command.starts_with(SHALLOW_LINE);
        if shallow_line {
            shallow = true;
        } else if report.is_none() {
            report = Some(ReportRequest::from_capabilities(&String::from_utf8_lossy(
                capabilities,
            )));
        }
        pack_follows |= command_writes_an_object(command);

        let refusal = match checked_receive_negotiation_bytes(
            negotiation_bytes,
            bytes.len(),
            super::MAX_NEGOTIATION_INPUT_BYTES,
        ) {
            Ok(total) => {
                negotiation_bytes = total;
                None
            }
            Err(error) => Some(error.to_string()),
        }
        .or_else(|| {
            (updates.len() >= super::MAX_NEGOTIATION_ENTRIES).then(|| {
                format!(
                    "receive-pack update list exceeds the configured {}-entry limit",
                    super::MAX_NEGOTIATION_ENTRIES
                )
            })
        });
        if let Some(refusal) = refusal {
            pack_follows |= skip_update_commands(reader).await?;
            return Ok(CommandList {
                updates,
                report: report.unwrap_or_default(),
                pack_follows,
                refusal: Some(refusal),
                shallow,
            });
        }

        // RefUpdate stores a String and every policy/hook downstream compares
        // that exact spelling. Lossy decoding silently rewrote a non-UTF-8
        // wire ref to U+FFFD and could therefore authorize one name before
        // updating another — so the line is refused, never repaired.
        let Ok(line) = std::str::from_utf8(command) else {
            pack_follows |= skip_update_commands(reader).await?;
            return Ok(CommandList {
                updates,
                report: report.unwrap_or_default(),
                pack_follows,
                refusal: Some("receive-pack update command must be valid UTF-8".to_string()),
                shallow,
            });
        };
        if shallow_line {
            // Nothing here is decided by the boundary itself: the server keeps
            // no `.git/shallow`, and a pushed commit whose parents it lacks is
            // refused by the connectivity check, named as a shallow update.
            if line
                .strip_prefix("shallow ")
                .is_none_or(|oid| validate_wire_object_id(oid.trim()).is_err())
            {
                pack_follows |= skip_update_commands(reader).await?;
                return Ok(CommandList {
                    updates,
                    report: report.unwrap_or_default(),
                    pack_follows,
                    refusal: Some("receive-pack shallow line must name an object id".to_string()),
                    shallow,
                });
            }
            continue;
        }
        if line.is_empty() {
            continue;
        }

        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 3 {
            continue;
        }

        let old_sha = parts[0].to_string();
        let new_sha = parts[1].to_string();
        let refname = parts[2].to_string();

        tracing::info!(
            old = %old_sha,
            new = %new_sha,
            refname = %refname,
            "Receive-pack: update command"
        );

        updates.push(checked_command(old_sha, new_sha, refname));
    }

    Ok(CommandList {
        updates,
        report: report.unwrap_or_default(),
        pack_follows,
        refusal: None,
        shallow,
    })
}

/// One update command with the verdict nothing but its own text decides:
/// well-formed object ids and refname, not a server-owned namespace, not a
/// command that neither had nor wants a value.
fn checked_command(old_sha: String, new_sha: String, refname: String) -> RefUpdate {
    let invalid = validate_wire_object_id(&old_sha)
        .and_then(|_| validate_wire_object_id(&new_sha))
        .err()
        .map(|error| error.to_string())
        .or_else(|| {
            validate_refname(&refname)
                .err()
                .map(|error| error.to_string())
        })
        .or_else(|| {
            (old_sha == NULL_SHA1)
                .then(|| check_new_refname_length(&refname).err())
                .flatten()
                .map(|error| error.to_string())
        })
        // The server writes some of these for its own work and compares what
        // it wrote on the way out (`update-ref <ref> <new> <old>`), and gives
        // the others a meaning of its own (a pull request's pipeline ref,
        // git's object replacement), so a client's write there is never
        // wanted: git's own `receive.hideRefs` makes a hidden ref unwritable
        // too (card_e62ac71c4768). Decided per ref, before any object is read,
        // so the rest of the push is unaffected.
        .or_else(|| {
            crate::ref_advertisement::is_server_owned(&refname)
                .then(|| SERVER_OWNED_NAMESPACE.to_string())
        })
        // A deletion names the value it removes; a command that neither had
        // nor wants a value is not an update of anything.
        .or_else(|| {
            (old_sha == NULL_SHA1 && new_sha == NULL_SHA1)
                .then(|| "a deletion must name the value it removes".to_string())
        });
    let (status, message) = match invalid {
        Some(message) => ("error", message),
        None => ("ok", String::new()),
    };
    RefUpdate {
        old_sha,
        new_sha,
        refname,
        status: status.to_string(),
        message,
    }
}

/// Read past the rest of a refused command list, keeping none of it, and say
/// whether any of it asked for a pack.
///
/// The client writes its whole command list and then its pack before it reads
/// a byte of the answer. A server that stopped reading at the refused line
/// would leave it blocked on a full socket — the refusal it is owed would
/// never reach it.
async fn skip_update_commands<R>(reader: &mut BufReader<R>) -> Result<bool>
where
    R: AsyncRead + Unpin,
{
    let mut pack_follows = false;
    let mut skipped = 0_usize;
    loop {
        let pkt = match read_pkt_line(reader).await {
            Ok(pkt) => pkt,
            Err(error) if super::client_refusal(&error).is_none() => return Err(error),
            // Unframed bytes: nothing more can be read in step with the client.
            Err(_) => return Ok(false),
        };
        match pkt {
            PktLine::Flush => return Ok(pack_follows),
            PktLine::Delim | PktLine::ResponseEnd => {}
            PktLine::Data(bytes) => {
                skipped = skipped.saturating_add(bytes.len());
                if skipped > MAX_PACK_INPUT_BYTES {
                    // As much as a whole pack, and still commands: stop
                    // reading on the client's behalf.
                    return Ok(false);
                }
                pack_follows |= command_writes_an_object(split_command_line(&bytes).0);
            }
        }
    }
}

/// The branch `HEAD` names, as `refs/heads/<name>`, or `None` for a detached
/// or unreadable-as-symbolic `HEAD`.
fn current_branch(repo_path: &Path) -> Result<Option<String>> {
    let repo = crate::repository::open(repo_path).context("failed to open repository")?;
    let head = repo.head_name().context("failed to read HEAD")?;
    Ok(head.map(|name| name.as_bstr().to_string()))
}

/// The `ng` reason for deleting the branch `HEAD` names — stock git's
/// `receive.denyDeleteCurrent`, which is on by default. Deleting it leaves the
/// repository with an unborn `HEAD` next to a full history: `git clone` checks
/// out nothing and every default-branch read answers "empty".
pub const CURRENT_BRANCH_DELETION: &str = "refusing to delete the current branch";

/// The `ng` reason for a deletion refused because `HEAD` could not be read.
const CURRENT_BRANCH_UNKNOWN: &str = "deletion check could not run on the server";

/// Refuse every command for a ref that the push names more than once: which of them
/// would be the last is nobody's guess. As in git 2.56, a ref may be deleted and
/// created anew, which is done in this order.
fn refuse_repeated_refs(updates: &mut [RefUpdate]) {
    let mut times = std::collections::HashMap::new();
    for update in updates.iter().filter(|update| update.status == "ok") {
        *times
            .entry((update.refname.clone(), deletes(update)))
            .or_insert(0_usize) += 1;
    }
    for update in updates.iter_mut().filter(|update| update.status == "ok") {
        if times[&(update.refname.clone(), deletes(update))] > 1 {
            update.status = "error".to_string();
            update.message = format!("multiple updates for ref '{}' not allowed", update.refname);
        }
    }
}

/// Apply the caller's refusals and the deletion rules to every command that
/// is still `ok`.
fn enforce_ref_rules(repo_path: &Path, updates: &mut [RefUpdate], policy: &PushPolicy) {
    refuse_repeated_refs(updates);
    if let Some(scope) = &policy.write_ref_scope {
        if refuse_outside_write_scope(scope, updates) {
            return;
        }
    }
    for update in updates.iter_mut().filter(|update| update.status == "ok") {
        if let Some((_, message)) = policy
            .rejected_refs
            .iter()
            .find(|(pattern, _)| ref_matches_rejection_pattern(&update.refname, pattern))
        {
            update.status = "error".to_string();
            update.message = message.clone();
        }
    }

    for update in updates.iter_mut().filter(|update| to_delete(update)) {
        if let Some((_, message)) = policy
            .undeletable_refs
            .iter()
            .find(|(pattern, _)| ref_matches_rejection_pattern(&update.refname, pattern))
        {
            update.status = "error".to_string();
            update.message = message.clone();
        }
    }
    refuse_deletion_of_current(repo_path, updates);
}

fn to_delete(update: &RefUpdate) -> bool {
    update.status == "ok" && deletes(update)
}

/// Refuse to delete the branch `HEAD` names. Asked before the objects of a push are
/// read, and once more before its refs are written: `HEAD` can have moved to one of them
/// by then.
fn refuse_deletion_of_current(repo_path: &Path, updates: &mut [RefUpdate]) {
    if !updates.iter().any(to_delete) {
        return;
    }
    let current = current_branch(repo_path);
    for update in updates.iter_mut().filter(|update| to_delete(update)) {
        match &current {
            Ok(Some(current)) if *current == update.refname => {
                update.status = "error".to_string();
                update.message = CURRENT_BRANCH_DELETION.to_string();
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(
                    refname = %update.refname,
                    error = %format!("{error:#}"),
                    "receive-pack could not read HEAD to check a deletion"
                );
                update.status = "error".to_string();
                update.message = CURRENT_BRANCH_UNKNOWN.to_string();
            }
        }
    }
}

async fn enforce_ref_rules_off_worker(
    repo_path: &Path,
    mut updates: Vec<RefUpdate>,
    policy: &PushPolicy,
) -> Result<Vec<RefUpdate>> {
    let repo_path = repo_path.to_path_buf();
    let policy = policy.clone();
    run_blocking(move || {
        enforce_ref_rules(&repo_path, &mut updates, &policy);
        updates
    })
    .await
    .context("receive-pack ref rules did not complete")
}

/// Process the push: read update commands, packfile, and update refs.
///
/// An empty [`PushPolicy`] means "no policy applies to this push", which is a
/// thing a caller may legitimately know — it is not the same as a caller that
/// never asked. The convenience wrapper that used to hide the distinction is
/// gone (card_6cb7471a52b2).
async fn process_push_with_rejections<R>(
    repo_path: &Path,
    reader: &mut BufReader<R>,
    policy: &PushPolicy,
    applied: &AppliedRefUpdates,
) -> Result<ReceivedPush>
where
    R: AsyncRead + Unpin,
{
    let commands = read_update_commands(reader).await?;
    carry_out(repo_path, reader, commands, policy, applied).await
}

/// The part of a push after its commands. The pack, if one follows them, is what
/// `reader` has next.
async fn carry_out<R>(
    repo_path: &Path,
    reader: &mut BufReader<R>,
    mut commands: CommandList,
    policy: &PushPolicy,
    applied: &AppliedRefUpdates,
) -> Result<ReceivedPush>
where
    R: AsyncRead + Unpin,
{
    let pack_follows = commands.pack_follows;
    if let Some(reason) = commands.refusal.take() {
        tracing::warn!(refusal = %reason, "git receive-pack request refused");
        if pack_follows {
            // Best effort: the refusal is already decided, and a client that
            // stops sending is no reason to lose it.
            if let Err(error) = drain_pack(reader).await {
                tracing::warn!(
                    error = %format!("{error:#}"),
                    "receive-pack stopped reading the pack of a refused push"
                );
            }
        }
        return Ok(refused_push(commands.updates, commands.report, reason));
    }

    if commands.updates.is_empty() {
        return Ok(ReceivedPush {
            updates: commands.updates,
            report: commands.report,
            refusal: None,
        });
    }

    commands.updates = enforce_ref_rules_off_worker(repo_path, commands.updates, policy).await?;

    // Before the pack is indexed: it may lack the base of a delta, which is then
    // looked up in the repository.
    match keep_objects(repo_path, &commands.updates, policy).await {
        Ok(kept) => {
            let (updates, report) = (commands.updates.clone(), commands.report);
            let receive = receive_and_publish(repo_path, reader, commands, policy, applied);
            match under(kept, receive).await {
                Err(error) if applied.lock().is_empty() && is_out_of_room(&error) => {
                    tracing::error!(error = %format!("{error:#}"), "no room for a push");
                    Ok(refused_push(updates, report, NO_ROOM.to_string()))
                }
                received => received,
            }
        }
        Err(error) => {
            let Some(refusal) = super::client_refusal(&error) else {
                return Err(error);
            };
            let reason = refusal.reason().to_string();
            if pack_follows {
                drain_pack(reader).await?;
            }
            Ok(refused_push(commands.updates, commands.report, reason))
        }
    }
}

/// The part of a push that needs the objects of the repository to stay: its pack,
/// if one follows, the checks and the refs.
async fn receive_and_publish<R>(
    repo_path: &Path,
    reader: &mut BufReader<R>,
    commands: CommandList,
    policy: &PushPolicy,
    applied: &AppliedRefUpdates,
) -> Result<ReceivedPush>
where
    R: AsyncRead + Unpin,
{
    let CommandList {
        mut updates,
        report,
        pack_follows,
        shallow,
        ..
    } = commands;
    let writes_objects = updates.iter().any(writes_an_object);
    let incoming = if !writes_objects {
        // Nothing accepted needs the pack. Read it anyway when one is coming,
        // so the client is never left writing into a socket nobody reads.
        if pack_follows {
            drain_pack(reader).await?;
        }
        None
    } else {
        let quarantine_repo = repo_path.to_path_buf();
        let incoming = run_blocking(move || IncomingObjects::new(&quarantine_repo))
            .await
            .context("receive-pack quarantine setup did not complete")??;
        // Receive the incoming pack and index it into the repository.
        //
        // Two implementations exist behind a flag (default: the git CLI):
        //   * `index_pack_via_git`    — `git index-pack --fix-thin --stdin` (subprocess).
        //   * `index_pack_native`     — `gix_pack::Bundle::write_to_directory` (in-process,
        //     interrupt-driven). Opt-in PoC via `PLOMBIR_GIT_NATIVE_INDEX_PACK`, off by default.
        //
        // Both must resolve the thin-pack the same way: Plombir Git advertises the
        // `thin-pack` capability, so clients send deltas whose base objects live in
        // the repo but NOT in the pack. The CLI resolves them with `--fix-thin`; the
        // native path passes the repo as the thin-pack base-object lookup. Omitting
        // either fails with "missing delta base object".
        let indexed = if native_index_pack_enabled()? {
            index_pack_native(repo_path, reader, &incoming).await
        } else {
            index_pack_via_git(repo_path, reader, &incoming).await
        };
        if let Err(error) = indexed {
            // More than this server takes is the pusher's to hear about. What
            // is left of the pack stays unread, as in `drain_pack`.
            let Some(refusal) = super::client_refusal(&error) else {
                return Err(error);
            };
            let reason = refusal.reason().to_string();
            tracing::warn!(refusal = %reason, "git receive-pack pack refused");
            return Ok(refused_push(updates, report, reason));
        }
        Some(incoming)
    };

    updates = check_and_write_refs(repo_path, updates, policy, incoming, Some(applied)).await?;
    if shallow && writes_objects {
        name_shallow_updates(&mut updates);
    }

    // Point of no return crossed: the refs above are written and the caller's
    // post-push hooks are owed. Everything after this line — the report-status
    // write, the duplex drain — runs inside the transport's wall-clock budget,
    // and an elapsed budget drops this future instead of letting it return, so
    // the updates go into a sink that outlives the drop (card_ca431156e7df).
    // The owned blocking publication records the applied updates before it
    // completes, even if this request is cancelled while it is running.

    Ok(ReceivedPush {
        updates,
        report,
        refusal: None,
    })
}

/// Keep the objects of the repository for a push that puts a ref on one of them
/// ([`PushPolicy::keep_objects`]).
async fn keep_objects(
    repo_path: &Path,
    updates: &[RefUpdate],
    policy: &PushPolicy,
) -> Result<Option<WorkLock>> {
    match &policy.keep_objects {
        Some(keep) if updates.iter().any(writes_an_object) => {
            keep.keep_objects(repo_path).await.map(Some)
        }
        _ => Ok(None),
    }
}

/// Do `work` under `kept`. Its blocking steps have the lock until they are done,
/// also when nobody waits for them any more, and the git it starts has it when the
/// server is killed.
async fn under<T>(kept: Option<WorkLock>, work: impl std::future::Future<Output = T>) -> T {
    // On the heap: the scopes would hold it one inside the other.
    let work = Box::pin(work);
    match kept {
        Some(kept) => kept.scope_with_processes(work).await,
        None => work.await,
    }
}

/// A push none of which happens, for a reason of its sender's making. A command
/// refused before for a reason of its own keeps that one.
fn refused_push(
    mut updates: Vec<RefUpdate>,
    report: ReportRequest,
    reason: String,
) -> ReceivedPush {
    for update in &mut updates {
        if update.status == "ok" {
            update.status = "error".to_string();
            update.message = reason.clone();
        }
    }
    ReceivedPush {
        updates,
        report,
        refusal: Some(reason),
    }
}

/// The object checks and the ref writes of a push, once its objects are in
/// the repository.
///
/// Connectivity goes first: the fast-forward and signature checks walk
/// history from the new tip, which they can only do once the tip is known to
/// be a complete object graph. A deletion writes no object and introduces no
/// commit, so none of them concern it. Everything here reads the object
/// database with git subprocesses and gix — synchronous work whose cost the
/// push chooses, so it runs off the async workers.
///
/// Called [`under`] what [`keep_objects`] answered for these updates.
async fn check_and_write_refs(
    repo_path: &Path,
    mut updates: Vec<RefUpdate>,
    policy: &PushPolicy,
    incoming: Option<IncomingObjects>,
    applied: Option<&AppliedRefUpdates>,
) -> Result<Vec<RefUpdate>> {
    if updates.iter().any(writes_an_object) {
        let repo = repo_path.to_path_buf();
        let fast_forward_only = policy.fast_forward_only_refs.clone();
        let signed = policy.require_signed_refs.clone();
        let signing_keys = policy.signing_keys.clone();
        let view = incoming
            .as_ref()
            .map(|incoming| (incoming.objects.clone(), incoming.live_objects.clone()));
        let is_abandoned = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _guard = InterruptOnDrop(is_abandoned.clone());
        updates = run_blocking(move || {
            let env = view.as_ref().map(|(objects, live)| {
                [
                    ("GIT_OBJECT_DIRECTORY", objects.as_str()),
                    ("GIT_ALTERNATE_OBJECT_DIRECTORIES", live.as_str()),
                ]
            });
            let env = env.as_ref().map(|env| env.as_slice()).unwrap_or(&[]);
            enforce_connectivity(&repo, &mut updates, env);
            enforce_fast_forward_only(&repo, &mut updates, &fast_forward_only, env);
            enforce_signed_commit_policies_with_env(
                &repo,
                &mut updates,
                &signed,
                &signing_keys,
                env,
                &SignatureTime::from_now(is_abandoned),
            );
            updates
        })
        .await
        .context("receive-pack ref checks did not complete")?;
        enforce_foreign_lfs_locks_with_env(
            repo_path,
            &mut updates,
            &policy.foreign_locks,
            &incoming
                .as_ref()
                .map(IncomingObjects::git_env)
                .unwrap_or_default(),
            std::time::Instant::now() + locked_paths::MOST_TIME,
        )
        .await;
    }

    let held = match &policy.before_publish {
        Some(step) => step
            .before_publish(repo_path, &mut updates)
            .await
            .context("the push was not recorded, so none of its refs moved")?,
        None => None,
    };

    publish_ref_updates_with(
        repo_path.to_path_buf(),
        updates,
        incoming,
        applied.cloned(),
        held,
        || {},
    )
    .await
}

/// How long a push may look for the refs that cannot be written. Every look waits for a
/// lock that was left behind, and a push has as many refs as it likes.
const REFUSED_REF_SEARCH: std::time::Duration = std::time::Duration::from_secs(60);

fn write_ref_updates(repo_path: &Path, updates: &mut [RefUpdate]) {
    let accepted = updates
        .iter_mut()
        .filter(|update| update.status == "ok")
        .filter_map(|update| match well_formed(update) {
            Ok(()) => Some(update),
            Err(error) => {
                not_written(update, &error);
                None
            }
        });
    // As git does: a branch may take the place of one that goes, `a` that of `a/b`.
    let (mut deleted, mut set): (Vec<_>, Vec<_>) = accepted.partition(|update| deletes(update));
    let give_up = std::time::Instant::now() + REFUSED_REF_SEARCH;
    write_accepted(repo_path, &mut deleted, give_up);
    write_accepted(repo_path, &mut set, give_up);
}

fn deletes(update: &RefUpdate) -> bool {
    update.new_sha == NULL_SHA1
}

fn well_formed(update: &RefUpdate) -> Result<()> {
    validate_refname(&update.refname).context("invalid receive-pack refname")?;
    validate_wire_object_id(&update.old_sha)?;
    validate_wire_object_id(&update.new_sha)
}

fn not_written(update: &mut RefUpdate, error: &anyhow::Error) {
    tracing::warn!(refname = %update.refname, error = %format!("{error:#}"),
        "a ref of a push was not written");
    let what = if deletes(update) { "delete" } else { "update" };
    update.status = "error".to_string();
    update.message = format!("failed to {what} ref {}", update.refname);
}

/// Write all of `updates`, which are all deletions or none is, at once: a push of many
/// branches is one git and not one for each. Each is answered for itself, so if one of
/// them stands in the way it is looked for among ever fewer, and the others are
/// written. After `give_up` nothing more is tried.
///
/// `ok` is for a push that has itself moved the ref from its old value to the new one:
/// the hooks run on it. A ref that somebody else has moved there is refused.
fn write_accepted(repo_path: &Path, updates: &mut [&mut RefUpdate], give_up: std::time::Instant) {
    if updates.is_empty() {
        return;
    }
    let written = change_refs_of(repo_path, updates);
    match written {
        Ok(()) => {
            for update in updates {
                update.message = "ok".to_string();
            }
        }
        Err(error) if error.is::<Refused>() && updates.len() > 1 => {
            let (first, rest) = updates.split_at_mut(updates.len() / 2);
            for half in [first, rest] {
                if std::time::Instant::now() < give_up {
                    write_accepted(repo_path, half, give_up);
                } else {
                    half.iter_mut()
                        .for_each(|update| not_written(update, &error));
                }
            }
        }
        Err(error) if error.is::<Unfinished>() => answer_from_disk(repo_path, updates, &error),
        Err(error) => updates
            .iter_mut()
            .for_each(|update| not_written(update, &error)),
    }
}

/// Answer for `updates` that git had begun to write when it failed.
///
/// All of them were locked then, and at their old values. The new ones are written in
/// this order: one that is where it was to go behind one that is not was moved by
/// somebody else, once the locks were gone. Of the refs that are deleted no order is
/// known.
fn answer_from_disk(repo_path: &Path, updates: &mut [&mut RefUpdate], error: &anyhow::Error) {
    let mut others_are_written = true;
    for update in updates {
        let now = crate::repository::open(repo_path).and_then(|repo| {
            Ok(repo
                .try_find_reference(&update.refname)?
                .and_then(|found| found.target().try_id().map(|id| id.to_string())))
        });
        let written = match &now {
            Ok(None) => deletes(update),
            Ok(Some(now)) => *now == update.new_sha,
            Err(_) => false,
        };
        if written && others_are_written {
            update.message = "ok".to_string();
        } else {
            not_written(update, error);
        }
        others_are_written &= written || deletes(update);
    }
}

/// Each ref is changed only if it still is at the old value from the wire.
fn change_refs_of(repo_path: &Path, updates: &[&mut RefUpdate]) -> Result<()> {
    let changes = updates
        .iter()
        .map(|update| RefChange {
            name: &update.refname,
            to: (update.new_sha != NULL_SHA1).then_some(&update.new_sha),
            was: if update.old_sha == NULL_SHA1 {
                Was::Missing
            } else {
                Was::At(&update.old_sha)
            },
        })
        .collect::<Vec<_>>();
    change_refs(repo_path, &changes, "update via receive-pack", None)
}

/// The final publication owns both the writes and their cancellation sink.
/// `before` is a no-op in production; tests hold this exact phase to prove a
/// current-thread runtime stays live and cancellation cannot lose the refs.
async fn publish_ref_updates_with<F>(
    repo: std::path::PathBuf,
    mut updates: Vec<RefUpdate>,
    incoming: Option<IncomingObjects>,
    applied: Option<AppliedRefUpdates>,
    held: HeldWhilePublishing,
    before: F,
) -> Result<Vec<RefUpdate>>
where
    F: FnOnce() + Send + 'static,
{
    let publishing = applied.as_ref().map(AppliedRefUpdates::publishing);
    run_blocking(move || {
        before();
        if updates.iter().any(writes_an_object) {
            if let Some(incoming) = &incoming {
                incoming.promote()?;
            }
        }

        refuse_deletion_of_current(&repo, &mut updates);
        write_ref_updates(&repo, &mut updates);
        // Here, and not where the push waits: that one may be gone by now.
        drop(held);
        if let Some(applied) = applied {
            applied.record(&updates);
            // On every other way out it goes with the closure that owns it.
            drop(publishing);
            if updates.iter().any(|update| update.status == "ok") {
                crate::maintenance::after_push(&repo);
            }
        }
        Ok(updates)
    })
    .await
    .context("receive-pack ref publication did not complete")?
}

/// Move refs on the server's own behalf — the branches API, a merge's
/// "delete head branch" — under exactly the rules a `git push` of the same
/// commands meets: the caller's [`PushPolicy`], the deletion rules, and the
/// object checks for anything the command points at. One function for every
/// door, so `git push origin :main`, `DELETE /branches/main` and a merge
/// cannot give three answers (card_2060696224ff).
///
/// The objects must already be in the repository: nothing here reads a pack.
/// Each update comes back with its own status and message, as in the
/// report-status a pusher reads; `Err` is a failure of the server's, or says
/// that it cannot do it at the moment ([`KeepObjects`]).
pub async fn apply_server_ref_updates(
    repo_path: &Path,
    commands: Vec<(String, String, String)>,
    policy: &PushPolicy,
) -> Result<Vec<RefUpdate>> {
    let mut updates: Vec<RefUpdate> = commands
        .into_iter()
        .map(|(old_sha, new_sha, refname)| checked_command(old_sha, new_sha, refname))
        .collect();
    updates = enforce_ref_rules_off_worker(repo_path, updates, policy).await?;
    let kept = keep_objects(repo_path, &updates, policy).await?;
    let publish = check_and_write_refs(repo_path, updates, policy, None, None);
    under(kept, publish).await
}

fn checked_receive_negotiation_bytes(
    current: usize,
    frame_bytes: usize,
    max_bytes: usize,
) -> Result<usize> {
    current
        .checked_add(frame_bytes)
        .filter(|size| *size <= max_bytes)
        .context("receive-pack negotiation exceeds the configured byte limit")
}

/// An accepted update that points its ref at an object — everything but a
/// deletion. The checks that read the pushed objects (connectivity,
/// fast-forward, signatures, LFS locks) concern only these: a deletion writes
/// no object and introduces no commit.
fn writes_an_object(update: &RefUpdate) -> bool {
    update.status == "ok" && update.new_sha != NULL_SHA1
}

fn validate_wire_object_id(sha: &str) -> Result<()> {
    if sha.len() != NULL_SHA1.len() || !sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("receive-pack object id must be 40 hexadecimal characters");
    }
    Ok(())
}

/// Whether receive-pack should index the incoming pack with the native gix
/// indexer instead of the `git index-pack` subprocess.
///
/// PoC, opt-in — **default off**. Enable with `PLOMBIR_GIT_NATIVE_INDEX_PACK` set
/// to `true`, off or unset keeps the git CLI path. The server asks once before
/// it starts, so a value that is neither never gets as far as a push.
pub fn native_index_pack_enabled() -> Result<bool> {
    Ok(rg_process::env_flag("PLOMBIR_GIT_NATIVE_INDEX_PACK")?.unwrap_or(false))
}

/// Index the incoming pack via the `git index-pack --fix-thin --stdin`
/// subprocess (the default path). `--fix-thin` resolves delta bases that are in
/// the repo but not in the pack, completing the thin pack before indexing.
async fn index_pack_via_git<R>(
    repo_path: &Path,
    reader: &mut BufReader<R>,
    incoming: &IncomingObjects,
) -> Result<()>
where
    R: AsyncRead + Unpin,
{
    let alloc_limit = MAX_INDEXER_ALLOCATION_BYTES.to_string();
    let mut env = incoming.git_env().to_vec();
    env.push((GIT_ALLOC_LIMIT, &alloc_limit));
    let mut index_pack = crate::cli_gateway::global_gateway()
        .as_ref()
        .map_err(|e| anyhow::anyhow!("{}", e))?
        .spawn_async_with_env(
            &["index-pack", "--fix-thin", "--stdin"],
            Some(repo_path),
            &env,
        )
        .await
        .context("failed to spawn git index-pack")?;

    let stdin = index_pack.stdin.as_mut().context("no stdin")?;

    let copied = copy_pack_with_limit(&mut OnePack::new(reader), stdin, MAX_PACK_INPUT_BYTES).await;
    // A git that gives up stops reading, and says why on its way out.
    let gave_up = match copied {
        Ok(_) => None,
        Err(error) => match error.downcast_ref::<std::io::Error>() {
            Some(cause) if cause.kind() == std::io::ErrorKind::BrokenPipe => Some(error),
            _ => return Err(error),
        },
    };

    // Closes its stdin first.
    let status = index_pack.wait().await?;
    if !status.success() {
        let stderr = index_pack.stderr.take();
        if let Some(mut stderr) = stderr {
            let mut err_msg = Vec::new();
            stderr.read_to_end(&mut err_msg).await?;
            let err_msg = String::from_utf8_lossy(&err_msg);
            // "fatal: attempting to allocate N over limit M"
            if err_msg.contains("over limit") {
                tracing::warn!(stderr = %err_msg.trim(), "git index-pack reached its memory limit");
                return Err(object_too_large().into());
            }
            bail!("git index-pack failed: {err_msg}");
        }
        bail!("git index-pack failed with status {}", status);
    }
    gave_up.map_or(Ok(()), Err)
}

/// What the pusher hears at [`MAX_INDEXER_ALLOCATION_BYTES`].
fn object_too_large() -> ClientRefusal {
    ClientRefusal::new(format!(
        "an object of the pack takes more than {} MiB of memory to index",
        MAX_INDEXER_ALLOCATION_BYTES / (1024 * 1024)
    ))
}

/// Sets the shared interrupt flag when dropped, so an aborted async scope (e.g.
/// the wall-clock `with_git_timeout` upstream cancelling this future) propagates
/// into detached `spawn_blocking` work that only observes an `AtomicBool`: the
/// unpack and the check of the signatures here, the walk through the history behind a depth in `v2`.
pub(super) struct InterruptOnDrop(pub(super) std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Drop for InterruptOnDrop {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Index the incoming pack natively with `gix_pack::Bundle::write_to_directory`,
/// the interrupt-driven, subprocess-free replacement for `git index-pack`.
///
/// Two properties are load-bearing and mirror `index_pack_via_git`:
///
///   * **Thin-pack resolution (== `--fix-thin`).** Plombir Git advertises the
///     `thin-pack` capability, so the client sends a thin pack whose deltas
///     reference base objects that already exist in the repo. We pass the opened
///     repository as `thin_pack_base_object_lookup`; the writer resolves the
///     missing bases and emits a complete (non-thin) pack + index into
///     `objects/pack`. Passing `None` here would fail on the first missing base.
///
///   * **Interruptibility.** The unpack runs on a blocking thread and observes a
///     shared `AtomicBool` that gix checks on every read *and* during delta
///     resolution. [`InterruptOnDrop`] flips it if this async scope is cancelled
///     (the A1 idle/wall-clock watchdog dropping the handler future), so a
///     runaway unpack is actually aborted rather than left running detached.
async fn index_pack_native<R>(
    repo_path: &Path,
    reader: &mut BufReader<R>,
    incoming: &IncomingObjects,
) -> Result<()>
where
    R: AsyncRead + Unpin,
{
    // The native writer is synchronous, so bridge the async transport through
    // a request-private file. This keeps memory flat while preserving the SSH
    // idle watchdog on each network read. The same byte ceiling as the CLI path
    // is enforced before gix sees the pack.
    let pack_dir = Path::new(&incoming.objects).join("pack");
    tokio::fs::create_dir_all(&pack_dir)
        .await
        .with_context(|| format!("failed to create {}", pack_dir.display()))?;
    let pack = tempfile::tempfile_in(&pack_dir)
        .with_context(|| format!("failed to create temporary pack in {}", pack_dir.display()))?;
    let mut pack = tokio::fs::File::from_std(pack);
    copy_pack_with_limit(&mut OnePack::new(reader), &mut pack, MAX_PACK_INPUT_BYTES)
        .await
        .context("failed to spool incoming pack stream")?;
    pack.flush()
        .await
        .context("failed to flush temporary pack")?;
    pack.seek(std::io::SeekFrom::Start(0))
        .await
        .context("failed to rewind temporary pack")?;
    let pack = pack.into_std().await;

    let repo_path = repo_path.to_owned();
    let pack_dir = pack_dir.to_owned();
    let interrupt = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Held across the blocking join: on cancellation its Drop sets `interrupt`.
    let _guard = InterruptOnDrop(interrupt.clone());

    let join = run_blocking(move || -> Result<()> {
        let repo = crate::repository::open(&repo_path).context("failed to open repository")?;
        // `write_to_directory` requires the target directory to already exist.
        std::fs::create_dir_all(&pack_dir)
            .with_context(|| format!("failed to create {}", pack_dir.display()))?;

        let mut pack = std::io::BufReader::new(pack);
        let mut progress = gix::progress::Discard;
        let outcome = gix::odb::pack::Bundle::write_to_directory(
            &mut pack,
            Some(pack_dir.as_path()),
            &mut progress,
            &interrupt,
            Some(&repo), // thin-pack base lookup — the native equivalent of --fix-thin
            repo.object_hash(),
            gix::odb::pack::bundle::write::Options {
                alloc_limit_bytes: Some(MAX_INDEXER_ALLOCATION_BYTES),
                ..Default::default()
            },
        );

        if interrupt.load(std::sync::atomic::Ordering::Relaxed) {
            bail!("native index-pack interrupted (timeout)");
        }
        let outcome = match outcome {
            Err(error) if error.is_resource_exhausted() => {
                tracing::warn!(%error, "the native indexer reached its memory limit");
                return Err(object_too_large().into());
            }
            outcome => outcome.context("native pack indexing failed")?,
        };

        // `git index-pack` leaves a plain, immediately-usable pack. The writer
        // may drop a `.keep` alongside it; remove it so the objects are live.
        //
        // `rg-git` sits below `rg-core`, so it cannot use the shared
        // `platform::fs::discard_file` helper — this is the local copy of the
        // same contract: silent when the file is already gone, a warning naming
        // the path otherwise.
        if let Some(keep) = outcome.keep_path {
            if let Err(error) = std::fs::remove_file(&keep) {
                if error.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(
                        path = %keep.display(),
                        %error,
                        "failed to remove the .keep guard of a freshly indexed pack; git gc will \
                         keep the pack pinned until the file is removed"
                    );
                }
            }
        }
        Ok(())
    });

    join.await.context("native index-pack task panicked")?
}

/// Operational failure while checking a required commit signature.
#[derive(Debug)]
pub enum RequiredSignatureError {
    Unavailable(String),
    Enumeration(anyhow::Error),
    Verification {
        commit: String,
        source: anyhow::Error,
    },
    /// Not all signatures were checked in [`MOST_SIGNATURE_TIME`], and those that
    /// were are good.
    TooLong,
}

/// What a push hears whose signatures were not all checked in time.
const SIGNATURES_TOO_LONG: &str =
    "too many commits to verify their signatures in the time allowed; push fewer of them at once";

/// The most time the signatures of one push are verified. A push has
/// `timeouts.git_stream_secs` for everything, and is to hear why it was refused.
const MOST_SIGNATURE_TIME: std::time::Duration = std::time::Duration::from_secs(120);

/// How long signatures are still verified: until then, and for somebody.
#[derive(Clone)]
struct SignatureTime {
    until: std::time::Instant,
    is_abandoned: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl SignatureTime {
    /// The verifier of `keys`, which takes a part of this time to make.
    fn verifier(
        &self,
        keys: &[crate::signatures::RegisteredSigningKey],
    ) -> Result<crate::signatures::SignatureVerifier> {
        rg_process::until_abandoned(self.is_abandoned.clone(), || {
            crate::signatures::SignatureVerifier::new_until(keys, self.until)
        })
    }

    fn is_over(&self) -> bool {
        self.is_abandoned.load(std::sync::atomic::Ordering::Relaxed)
            || std::time::Instant::now() >= self.until
    }

    /// The whole time, from now on. `is_abandoned` tells that whoever pushes has
    /// left, and nobody hears the answer.
    fn from_now(is_abandoned: std::sync::Arc<std::sync::atomic::AtomicBool>) -> Self {
        Self {
            until: std::time::Instant::now() + MOST_SIGNATURE_TIME,
            is_abandoned,
        }
    }
}

impl RequiredSignatureError {
    /// Message safe for receive-pack's per-ref status report.
    ///
    /// The `ng <ref> <message>` line goes to whoever could push, so the text is
    /// held to what that person already knows: the refname and the SHAs they
    /// just sent. Naming the commit is therefore free, and necessary — without
    /// it the pusher cannot tell which commit to re-sign.
    ///
    /// What the pusher does *not* know is how the server stores repositories or
    /// which git invocation reads them, and both remaining variants carry
    /// exactly that: `Enumeration` wraps a `GitCliError` whose `command` /
    /// `NotFound` text starts with `-C <absolute repository path>`, or the raw
    /// `git rev-list` stderr; `Unavailable` is the flattened refusal of the
    /// `git --version` probe. `Display` still renders all of it — for the
    /// `tracing::warn!` in [`enforce_signed_commit_policies`], which logs the
    /// same chain next to the refname, so the fixed text below costs no
    /// diagnostics.
    fn receive_pack_message(&self) -> String {
        match self {
            Self::Verification { commit, .. } => {
                format!("server-side signature verification failure for commit {commit}")
            }
            Self::Unavailable(_) | Self::Enumeration(_) => {
                "required-signature check could not run on the server".to_string()
            }
            Self::TooLong => SIGNATURES_TOO_LONG.to_string(),
        }
    }
}

impl std::fmt::Display for RequiredSignatureError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(error) => {
                write!(
                    formatter,
                    "unable to verify required commit signatures: {error}"
                )
            }
            Self::Enumeration(error) => write!(
                formatter,
                "failed to enumerate commits for signature verification: {error:#}"
            ),
            Self::Verification { commit, source } => write!(
                formatter,
                "server-side signature verification failure for commit {commit}: {source:#}"
            ),
            Self::TooLong => formatter.write_str(SIGNATURES_TOO_LONG),
        }
    }
}

impl std::error::Error for RequiredSignatureError {}

/// Return the first unsigned commit introduced by a protected ref update.
///
/// `Ok(None)` means either the ref does not require signatures or every new
/// commit is valid.  Git enumeration / verification failures stay `Err`: a
/// broken verifier is not evidence that the pusher supplied an unsigned
/// commit.  Receive-pack and Plombir Git's server-side commit adapter share this
/// function so both paths keep the same matcher and `%G?` semantics.
///
/// A ref that is created answers for its whole history here. `repo_path` may be the
/// scratch repository a commit was made in, and what its branches have proves
/// nothing.
pub fn unsigned_commit_for_required_signature_with_keys(
    repo_path: &Path,
    old_sha: &str,
    new_sha: &str,
    refname: &str,
    patterns: &[String],
    keys: &[crate::signatures::RegisteredSigningKey],
) -> std::result::Result<Option<String>, RequiredSignatureError> {
    unsigned_commit_for_required_signature_with_env(
        repo_path,
        (old_sha, new_sha),
        refname,
        &SignatureRule {
            patterns,
            keys,
            held: &[],
        },
        &[],
        &SignatureTime::from_now(Default::default()),
    )
}

/// Whose signature the commits of which refs have to carry.
struct SignatureRule<'a> {
    patterns: &'a [String],
    keys: &'a [crate::signatures::RegisteredSigningKey],
    /// The commits that the branches under the rule were at before the push. A
    /// branch that is created does not answer for these and what is behind them.
    held: &'a [String],
}

impl SignatureRule<'_> {
    fn applies_to(&self, refname: &str) -> bool {
        self.patterns
            .iter()
            .any(|pattern| ref_matches_rejection_pattern(refname, pattern))
    }
}

/// The commits that the refs under `patterns` are at in `repo_path`.
///
/// Only these: a commit on any other ref was never held to the rule. What cannot be
/// read is left out, and its history is checked again.
fn commits_held_by_rule(
    repo_path: &Path,
    patterns: &[String],
    env: &[(&str, &str)],
) -> Vec<String> {
    let read = || -> Result<Vec<String>> {
        let refs = crate::ref_advertisement::collect(repo_path)?.refs;
        let tips: std::collections::BTreeSet<&str> = refs
            .iter()
            .filter(|(_, refname)| {
                patterns
                    .iter()
                    .any(|pattern| ref_matches_rejection_pattern(refname, pattern))
            })
            .map(|(tip, _)| tip.as_str())
            .collect();
        if tips.is_empty() {
            return Ok(Vec::new());
        }
        let tips: Vec<&str> = tips.into_iter().collect();
        let commits = commits_named(repo_path, &tips, env)?;
        Ok(commits.into_iter().flatten().collect())
    };
    read().unwrap_or_else(|error| {
        tracing::warn!(
            error = %format!("{error:#}"),
            "the branches under a signature rule could not be read; the whole history of a new one is checked"
        );
        Vec::new()
    })
}

fn unsigned_commit_for_required_signature_with_env(
    repo_path: &Path,
    (old_sha, new_sha): Move<'_>,
    refname: &str,
    rule: &SignatureRule<'_>,
    env: &[(&str, &str)],
    time: &SignatureTime,
) -> std::result::Result<Option<String>, RequiredSignatureError> {
    if !rule.applies_to(refname) {
        return Ok(None);
    }

    let verifier = time
        .verifier(rule.keys)
        .map_err(|error| match time.is_over() {
            true => RequiredSignatureError::TooLong,
            false => RequiredSignatureError::Unavailable(format!("{error:#}")),
        })?;

    let gateway = crate::cli_gateway::global_gateway()
        .as_ref()
        .map_err(|error| RequiredSignatureError::Unavailable(format!("{error:#}")))?;
    let had = if old_sha == NULL_SHA1 {
        rule.held
            .iter()
            .map(|commit| format!("^{commit}\n"))
            .collect()
    } else {
        format!("^{old_sha}\n")
    };
    let commits = gateway
        .run_with_input(
            &["rev-list", new_sha, "--stdin"],
            Some(repo_path),
            env,
            had.as_bytes(),
        )
        .map_err(RequiredSignatureError::Enumeration)?;
    if !commits.success() {
        return Err(RequiredSignatureError::Enumeration(anyhow::anyhow!(
            "{}",
            commits.stderr_str().trim()
        )));
    }

    let commits = commits.stdout_str();
    let commits: Vec<&str> = commits.lines().collect();
    let verdicts = Verdicts::of(&verifier, repo_path, &commits, env, time, true);
    match commits.iter().find(|commit| verdicts.refuse(commit)) {
        Some(commit) => Ok(Some(commit.to_string())),
        None => commits
            .iter()
            .find_map(|commit| verdicts.unknown(commit))
            .map_or(Ok(None), Err),
    }
}

/// Whether the commits of a push are well signed, as far as it was found out.
struct Verdicts {
    /// For each commit that was checked, the answer or why there is none.
    known: std::collections::HashMap<String, std::result::Result<bool, String>>,
    /// Why the others were not. `None` when the time was over.
    failure: Option<anyhow::Error>,
}

impl Verdicts {
    /// Check `commits` in their order, with `until_refused` no further than the
    /// first whose signature is not good.
    fn of(
        verifier: &crate::signatures::SignatureVerifier,
        repo_path: &Path,
        commits: &[&str],
        env: &[(&str, &str)],
        time: &SignatureTime,
        until_refused: bool,
    ) -> Self {
        use std::ops::ControlFlow;
        use std::sync::{Arc, Mutex, PoisonError};

        let left = time
            .until
            .saturating_duration_since(std::time::Instant::now());
        // Nothing to ask git, or no time to.
        if commits.is_empty() || left.is_zero() {
            return Self {
                known: Default::default(),
                failure: None,
            };
        }
        let known = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let answers = Arc::clone(&known);
        let is_abandoned = Arc::clone(&time.is_abandoned);
        let end =
            verifier.check_commits(repo_path, commits, env, Some(left), move |commit, check| {
                let verdict = signature_is_cryptographically_valid(&check.status)
                    .map_err(|error| format!("{error:#}"));
                let refused = matches!(verdict, Ok(false));
                answers
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(commit, verdict);
                if (until_refused && refused)
                    || is_abandoned.load(std::sync::atomic::Ordering::Relaxed)
                {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            });
        let known = std::mem::take(&mut *known.lock().unwrap_or_else(PoisonError::into_inner));
        let failure = match end {
            Ok(CheckEnd::Done) => Some(anyhow::anyhow!("git said nothing about this commit")),
            Ok(CheckEnd::Stopped | CheckEnd::OutOfTime) => None,
            Err(error) => Some(error),
        };
        Self { known, failure }
    }

    /// Whether `commit` was checked and its signature is not good.
    fn refuse(&self, commit: &str) -> bool {
        matches!(self.known.get(commit), Some(Ok(false)))
    }

    /// Why it is not known whether `commit` is well signed, if it is not.
    fn unknown(&self, commit: &str) -> Option<RequiredSignatureError> {
        let reason = match (self.known.get(commit), &self.failure) {
            (Some(Ok(_)), _) => return None,
            (Some(Err(reason)), _) => reason.clone(),
            (None, Some(failure)) => format!("{failure:#}"),
            (None, None) => return Some(RequiredSignatureError::TooLong),
        };
        Some(RequiredSignatureError::Verification {
            commit: commit.to_string(),
            source: anyhow::anyhow!("{reason}"),
        })
    }
}

/// The commits that some moves of a push bring to their refs. The moves of refs that
/// are there and the creations are read apart, for they have different things behind
/// them.
struct BroughtCommits<'a> {
    parts: Vec<(Vec<usize>, Vec<Move<'a>>, PushedHistory)>,
    moves: usize,
}

impl<'a> BroughtCommits<'a> {
    /// What is behind `held` a creation does not bring.
    fn read(
        repo_path: &Path,
        moves: &[Move<'a>],
        held: &[String],
        env: &[(&str, &str)],
    ) -> Result<Self> {
        let mut parts = Vec::new();
        for (creates, behind) in [(false, &[][..]), (true, held)] {
            let (places, moves): (Vec<usize>, Vec<Move<'a>>) = moves
                .iter()
                .enumerate()
                .filter(|(_, (old, _))| (*old == NULL_SHA1) == creates)
                .map(|(place, moved)| (place, *moved))
                .unzip();
            if !moves.is_empty() {
                let history = PushedHistory::read(repo_path, &moves, behind, env)?;
                parts.push((places, moves, history));
            }
        }
        Ok(Self {
            parts,
            moves: moves.len(),
        })
    }

    /// [`PushedHistory::first_brought`] for every move, in their order.
    fn first<T>(&self, mut find: impl FnMut(&str) -> Option<T>) -> Vec<Option<T>> {
        let mut answers: Vec<Option<T>> = (0..self.moves).map(|_| None).collect();
        for (places, moves, history) in &self.parts {
            let found = history.first_brought(moves, &mut find);
            for (place, found) in places.iter().zip(found) {
                answers[*place] = found;
            }
        }
        answers
    }
}

/// The first commit without a valid signature that each of `moves` brings to its
/// ref, in their order: [`unsigned_commit_for_required_signature_with_env`] for
/// many refs, with the history read once and all signatures checked by one git.
///
/// An error means that nothing was found out, and every ref is to be asked about
/// by itself.
fn unsigned_commits_brought(
    repo_path: &Path,
    moves: &[Move<'_>],
    rule: &SignatureRule<'_>,
    env: &[(&str, &str)],
    time: &SignatureTime,
) -> Result<Vec<std::result::Result<Option<String>, RequiredSignatureError>>> {
    let (olds, news) = named_commits(repo_path, moves, env)?;
    let olds: Vec<Option<&str>> = moves
        .iter()
        .zip(&olds)
        .map(|((old, _), named)| {
            if *old == NULL_SHA1 {
                Some(NULL_SHA1)
            } else {
                named.as_deref()
            }
        })
        .collect();
    let known: Vec<Move<'_>> = olds
        .iter()
        .zip(&news)
        .filter_map(|(old, new)| Some(((*old)?, new.as_deref()?)))
        .collect();
    let brought = if known.is_empty() {
        Vec::new()
    } else {
        let verifier = time.verifier(rule.keys)?;
        let brought = BroughtCommits::read(repo_path, &known, rule.held, env)?;
        let mut listed = std::collections::HashSet::new();
        let mut commits = Vec::new();
        brought.first(|commit| {
            if listed.insert(commit.to_string()) {
                commits.push(commit.to_string());
            }
            None::<()>
        });
        let commits: Vec<&str> = commits.iter().map(String::as_str).collect();
        let mut verdicts = Verdicts::of(&verifier, repo_path, &commits, env, time, false);
        if let Some(failure) = verdicts
            .failure
            .take_if(|_| verdicts.known.len() < commits.len())
        {
            return Err(failure);
        }
        let refused = brought.first(|commit| verdicts.refuse(commit).then(|| commit.to_string()));
        let unknown = brought.first(|commit| verdicts.unknown(commit));
        refused
            .into_iter()
            .zip(unknown)
            .map(|(refused, unknown)| match refused {
                Some(commit) => Some(Ok(commit)),
                None => unknown.map(Err),
            })
            .collect()
    };
    let mut brought = brought.into_iter();
    Ok(moves
        .iter()
        .zip(olds.iter().zip(&news))
        .map(|((old, _), named)| match named {
            (Some(_), Some(_)) => match brought.next() {
                Some(found) => found.transpose(),
                None => Err(RequiredSignatureError::Unavailable(
                    "a move of the push was left without an answer".into(),
                )),
            },
            (None, _) => Err(RequiredSignatureError::Enumeration(anyhow::anyhow!(
                "the old value {old} names no commit"
            ))),
            // The new value is there, or the connectivity check would have
            // refused it. It is a tree or a blob, and brings no commit.
            (Some(_), None) => Ok(None),
        })
        .collect())
}

#[cfg(test)]
fn enforce_signed_commit_policies(
    repo_path: &Path,
    updates: &mut [RefUpdate],
    patterns: &[String],
) {
    let time = SignatureTime::from_now(Default::default());
    enforce_signed_commit_policies_with_env(repo_path, updates, patterns, &[], &[], &time);
}

fn enforce_signed_commit_policies_with_env(
    repo_path: &Path,
    updates: &mut [RefUpdate],
    patterns: &[String],
    keys: &[crate::signatures::RegisteredSigningKey],
    env: &[(&str, &str)],
    time: &SignatureTime,
) {
    let mut ruled: Vec<&mut RefUpdate> = updates
        .iter_mut()
        .filter(|update| {
            writes_an_object(update)
                && patterns
                    .iter()
                    .any(|pattern| ref_matches_rejection_pattern(&update.refname, pattern))
        })
        .collect();
    let held = if ruled.iter().any(|update| update.old_sha == NULL_SHA1) {
        commits_held_by_rule(repo_path, patterns, env)
    } else {
        Vec::new()
    };
    let rule = SignatureRule {
        patterns,
        keys,
        held: &held,
    };
    let together = if ruled.len() < 2 {
        None
    } else {
        let moves: Vec<Move<'_>> = ruled
            .iter()
            .map(|update| (update.old_sha.as_str(), update.new_sha.as_str()))
            .collect();
        unsigned_commits_brought(repo_path, &moves, &rule, env, time)
            .inspect_err(|error| {
                tracing::warn!(
                    error = %format!("{error:#}"),
                    "the signatures of a push could not be checked at once"
                );
            })
            .ok()
    };
    let answers = together.unwrap_or_else(|| {
        ruled
            .iter()
            .map(|update| {
                unsigned_commit_for_required_signature_with_env(
                    repo_path,
                    (&update.old_sha, &update.new_sha),
                    &update.refname,
                    &rule,
                    env,
                    time,
                )
            })
            .collect()
    });
    for (update, answer) in ruled.iter_mut().zip(answers) {
        match answer {
            Ok(Some(commit)) => {
                update.status = "error".into();
                update.message =
                    format!("commit {commit} does not have a cryptographically valid signature");
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(
                    refname = %update.refname,
                    error = %format!("{error:#}"),
                    "server-side commit signature verification failed"
                );
                update.status = "error".into();
                update.message = error.receive_pack_message();
            }
        }
    }
}

/// The `ng` reason for a ref whose new value is not a complete object graph in
/// this repository after the pack was indexed.
const INCOMPLETE_PUSH: &str =
    "the pushed objects are incomplete: the new value or something it references is missing";

/// The `ng` reason for a ref pushed from a shallow clone whose history stops
/// at a boundary commit this repository has not got the parents of. Stock
/// git's receive-pack refuses the same push as `shallow update not allowed`;
/// the server keeps no `.git/shallow`, so the ref could never be cloned whole.
const SHALLOW_UPDATE: &str = "shallow update not allowed: the history behind this shallow clone's boundary is not on the server; fetch it (git fetch --unshallow) and push again";

/// The `ng` reason for a ref of a push with so many incomplete ones that they
/// were not all looked for. It may be a good one.
const INCOMPLETE_AMONG_MANY: &str =
    "too many refs of this push are incomplete to tell which; push fewer of them at once";

/// Name the incomplete refs of a push from a shallow clone for what they are.
///
/// The connectivity check sees only that a parent is missing. When the client
/// said its history is cut short, that missing parent is the boundary's, and
/// "incomplete objects" would send the pusher hunting for a broken pack.
fn name_shallow_updates(updates: &mut [RefUpdate]) {
    for update in updates.iter_mut().filter(|update| {
        update.status == "error"
            && matches!(
                update.message.as_str(),
                INCOMPLETE_PUSH | INCOMPLETE_AMONG_MANY
            )
    }) {
        update.message = SHALLOW_UPDATE.into();
    }
}

/// The `ng` reason for a ref refused because the connectivity check itself
/// could not run. Fixed text: the failure chain names server paths.
const CONNECTIVITY_CHECK_UNAVAILABLE: &str = "connectivity check could not run on the server";

/// Refuse every ref whose new value is missing, the wrong kind of object, or
/// not fully connected (card_01e62e2fcdcc).
///
/// `index-pack` stores whatever the client sent; it does not ask whether the
/// refs about to move can be followed to the end. Without this a writer could
/// point `refs/heads/x` at a SHA the pack never carried, at a blob, or at a
/// commit whose tree is missing — the ref lands, and clone, CI checkout,
/// archives and the UI of that branch break for everyone. This is git's own
/// `check_connected`: `rev-list --objects <tips> --not --all` walks exactly
/// what the push added and asks for every object on the way.
///
/// A branch must point at a commit. Other refs (tags, notes) may name any
/// object kind git allows, but it has to exist and be complete.
///
/// A check that cannot run refuses the ref, as the signature check does.
///
/// All refs are asked about together, and only if that fails is it found out
/// which of them it is.
fn enforce_connectivity(repo_path: &Path, updates: &mut [RefUpdate], env: &[(&str, &str)]) {
    let kinds = {
        let tips: Vec<&str> = updates
            .iter()
            .filter(|update| writes_an_object(update))
            .map(|update| update.new_sha.as_str())
            .collect();
        match pushed_tip_kinds(repo_path, &tips, env) {
            Ok(kinds) => kinds,
            Err(error) => {
                refuse_unchecked(updates, &error, "lookup of the pushed tips");
                return;
            }
        }
    };
    for (update, kind) in updates
        .iter_mut()
        .filter(|update| writes_an_object(update))
        .zip(kinds)
    {
        // Three-valued: a missing tip is the pusher's, an object store that
        // cannot answer is ours, and the two must not share a message.
        match kind {
            Ok(Some(kind)) => {
                if update.refname.starts_with("refs/heads/") && kind != "commit" {
                    update.status = "error".into();
                    update.message = format!(
                        "a branch must point at a commit, and {} is a {}",
                        update.new_sha, kind
                    );
                }
            }
            Ok(None) => {
                update.status = "error".into();
                update.message = INCOMPLETE_PUSH.into();
            }
            Err(error) => {
                tracing::warn!(
                    refname = %update.refname,
                    error = %format!("{error:#}"),
                    "receive-pack could not look up the pushed tip"
                );
                update.status = "error".into();
                update.message = CONNECTIVITY_CHECK_UNAVAILABLE.into();
            }
        }
    }

    let tips = distinct_tips(updates.iter());
    if tips.is_empty() {
        return;
    }
    match tips_connected(repo_path, &tips, env) {
        Ok(true) => return,
        Ok(false) => {}
        Err(error) => {
            refuse_unchecked(updates, &error, "connectivity check");
            return;
        }
    }
    let mut suspects = Suspects::among(&tips);
    while let Some(group) = suspects.question() {
        match tips_connected(repo_path, group, env) {
            Ok(connected) => suspects.answer(connected),
            Err(error) => {
                refuse_unchecked(updates, &error, "connectivity check");
                return;
            }
        }
    }
    for update in updates.iter_mut().filter(|update| writes_an_object(update)) {
        let reason = if suspects.failing.contains(update.new_sha.as_str()) {
            INCOMPLETE_PUSH
        } else if suspects.unsettled.contains(update.new_sha.as_str()) {
            INCOMPLETE_AMONG_MANY
        } else {
            continue;
        };
        update.status = "error".into();
        update.message = reason.into();
    }
}

/// The new values of those of `updates` that are still accepted, each once.
fn distinct_tips<'a>(updates: impl Iterator<Item = &'a RefUpdate>) -> Vec<String> {
    let tips: std::collections::BTreeSet<&String> = updates
        .filter(|update| writes_an_object(update))
        .map(|update| &update.new_sha)
        .collect();
    tips.into_iter().cloned().collect()
}

/// What each pushed tip is, in the order of `tips`: a kind, nothing if the
/// repository does not have it, or why it could not be looked up.
fn pushed_tip_kinds(
    repo_path: &Path,
    tips: &[&str],
    env: &[(&str, &str)],
) -> Result<Vec<Result<Option<String>>>> {
    if tips.is_empty() {
        return Ok(Vec::new());
    }
    if !env.is_empty() {
        return Ok(tip_kinds(repo_path, tips, env)?
            .into_iter()
            .map(Ok)
            .collect());
    }
    // Nothing is in quarantine, so the repository itself can be asked.
    let repo = crate::repository::open(repo_path).context("failed to open repository")?;
    Ok(tips
        .iter()
        .map(|tip| {
            let id = gix::ObjectId::from_hex(tip.as_bytes())?;
            Ok(repo
                .try_find_header(id)?
                .map(|header| header.kind().to_string()))
        })
        .collect())
}

/// `true` when every object reachable from `tips` and not from an existing ref
/// is present and readable.
fn tips_connected(repo_path: &Path, tips: &[String], env: &[(&str, &str)]) -> Result<bool> {
    // `--objects` alone asks the object database for every object it lists,
    // blobs included, and dies on a missing one — git's own `check_connected`
    // runs exactly this. `--verify-objects` would additionally inflate every
    // blob, which costs a second read of the whole push for nothing more.
    let env = [env, &[crate::kept_refs::SKIP_GONE_REFS]].concat();
    let mut args = vec!["rev-list", "--objects", "--quiet", "--stdin", "--not"];
    args.extend(crate::ref_advertisement::EVERY_REF);
    let output = crate::cli_gateway::global_gateway()
        .as_ref()
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .run_with_input(
            &args,
            Some(repo_path),
            &env,
            (tips.join("\n") + "\n").as_bytes(),
        )?;
    Ok(output.success())
}

/// Refuse every still-accepted ref of a push whose check could not run.
fn refuse_unchecked(updates: &mut [RefUpdate], error: &anyhow::Error, what: &str) {
    tracing::warn!(error = %format!("{error:#}"), "receive-pack {what} failed");
    for update in updates.iter_mut().filter(|update| update.status == "ok") {
        update.status = "error".into();
        update.message = CONNECTIVITY_CHECK_UNAVAILABLE.into();
    }
}

/// The `ng` reason for a ref refused because the ancestry check itself could
/// not run.
const FAST_FORWARD_CHECK_UNAVAILABLE: &str = "fast-forward check could not run on the server";

/// Refuse a rewrite of history on a ref that only allows it to grow
/// (card_a5c343996db3).
///
/// "Force push not allowed" used to mean "no push at all": the rule refused
/// the whole ref without asking whether the update rewrote anything, so the
/// most ordinary protection — push directly, never rewrite — refused every
/// fast-forward, while the people on the allow-list skipped the rule and
/// could rewrite freely. The question is the one git asks: is the old value
/// an ancestor of the new one?
///
/// `old_sha` is the client's word for the current value, but `update_ref`
/// writes only if the ref still holds exactly that, so the ancestry checked
/// here is the ancestry of the ref that is actually replaced.
fn enforce_fast_forward_only(
    repo_path: &Path,
    updates: &mut [RefUpdate],
    patterns: &[(String, String)],
    env: &[(&str, &str)],
) {
    let mut ruled: Vec<(&mut RefUpdate, &String)> = updates
        .iter_mut()
        .filter(|update| writes_an_object(update) && update.old_sha != NULL_SHA1)
        .filter_map(|update| {
            let (_, message) = patterns
                .iter()
                .find(|(pattern, _)| ref_matches_rejection_pattern(&update.refname, pattern))?;
            Some((update, message))
        })
        .collect();
    let answers = {
        let moves: Vec<Move<'_>> = ruled
            .iter()
            .map(|(update, _)| (update.old_sha.as_str(), update.new_sha.as_str()))
            .collect();
        fast_forwards(repo_path, &moves, env)
    };
    for ((update, message), answer) in ruled.iter_mut().zip(answers) {
        match answer {
            Ok(true) => {}
            Ok(false) => {
                update.status = "error".into();
                update.message = message.clone();
            }
            Err(error) => {
                tracing::warn!(
                    refname = %update.refname,
                    error = %format!("{error:#}"),
                    "receive-pack fast-forward check failed"
                );
                update.status = "error".into();
                update.message = FAST_FORWARD_CHECK_UNAVAILABLE.into();
            }
        }
    }
}

/// Whether each of `moves` only adds to its ref, in their order.
///
/// Several are answered from one reading of the history. Should that not work
/// out, each is asked about by itself: no answer may depend on what else was in
/// the push.
fn fast_forwards(repo_path: &Path, moves: &[Move<'_>], env: &[(&str, &str)]) -> Vec<Result<bool>> {
    let each = |moves: &[Move<'_>]| -> Vec<Result<bool>> {
        moves
            .iter()
            .map(|(old, new)| is_ancestor(repo_path, old, new, env))
            .collect()
    };
    if moves.len() < 2 {
        return each(moves);
    }
    let (olds, news) = match named_commits(repo_path, moves, env) {
        Ok(named) => named,
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "the values of a push could not be looked up at once");
            return each(moves);
        }
    };
    // The old value is the client's word, and git gives up on a list with one
    // object it does not know.
    let known: Vec<Move<'_>> = olds
        .iter()
        .zip(&news)
        .filter_map(|(old, new)| Some((old.as_deref()?, new.as_deref()?)))
        .collect();
    let answers: Vec<Result<bool>> = if known.is_empty() {
        Vec::new()
    } else {
        match PushedHistory::read(repo_path, &known, &[], env) {
            Ok(history) => history.fast_forwards(&known).into_iter().map(Ok).collect(),
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "the history of a push could not be read at once");
                each(&known)
            }
        }
    };
    let mut answers = answers.into_iter();
    moves
        .iter()
        .zip(olds.iter().zip(&news))
        .map(|((old, new), named)| match named {
            (Some(_), Some(_)) => answers
                .next()
                .context("a move of the push was left without an answer")?,
            _ => Err(anyhow::anyhow!("{old} or {new} names no commit")),
        })
        .collect()
}

/// The commits that the old and the new values of `moves` name.
#[allow(clippy::type_complexity)]
fn named_commits(
    repo_path: &Path,
    moves: &[Move<'_>],
    env: &[(&str, &str)],
) -> Result<(Vec<Option<String>>, Vec<Option<String>>)> {
    let values: Vec<&str> = moves
        .iter()
        .map(|(old, _)| *old)
        .chain(moves.iter().map(|(_, new)| *new))
        .collect();
    let mut olds = commits_named(repo_path, &values, env)?;
    let news = olds.split_off(moves.len());
    Ok((olds, news))
}

/// `git merge-base --is-ancestor`: exit 0 is yes, 1 is no, anything else is a
/// check that did not run.
pub(crate) fn is_ancestor(
    repo_path: &Path,
    ancestor: &str,
    descendant: &str,
    env: &[(&str, &str)],
) -> Result<bool> {
    let output = crate::cli_gateway::global_gateway()
        .as_ref()
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .run_with_env(
            &["merge-base", "--is-ancestor", ancestor, descendant],
            Some(repo_path),
            env,
        )?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => output.ensure_success().map(|()| false),
    }
}

/// The `ng` reason for a ref refused because the LFS lock check itself could
/// not run. Fixed text for the reason [`RequiredSignatureError`] gives: the
/// failure chain names server paths, and goes to the log instead.
const LFS_LOCK_CHECK_UNAVAILABLE: &str = "LFS lock check could not run on the server";

/// The `ng` reason for a ref of a push with so many refs that change locked
/// paths that they were not all looked for. It may be a good one.
const LOCKED_AMONG_MANY: &str =
    "too many refs of this push change locked paths to tell which; push fewer of them at once";

/// Refuse every ref whose new commits change a path another person has locked
/// (card_4a40b70a6796).
///
/// The stock `git lfs` client checks this itself only when it is configured
/// with `lfs.locksverify = true`; without it, it prints "would have halted this
/// push" and pushes anyway. The server is the one place that sees every push,
/// so the lock is enforced here as well, the same way for HTTP and SSH.
///
/// "New" means what the client's own check means: commits this push brings
/// that no branch or tag already holds. Fast-forwarding `main` onto the lock
/// holder's already-pushed work is therefore not a violation by whoever moves
/// it, while a commit that reached the repository some other way — a fork pull
/// request's head, a merge-queue group — still counts as new to the branches.
/// The refs being updated have not moved yet, so `--branches --tags` is the
/// state before this push.
///
/// A repository nobody else holds a lock in costs nothing: no git process is
/// started. A check that cannot run refuses the ref rather than waving it
/// through, exactly as the required-signature check does.
#[cfg(test)]
async fn enforce_foreign_lfs_locks(
    repo_path: &Path,
    updates: &mut [RefUpdate],
    locks: &[ForeignLock],
) {
    let until = std::time::Instant::now() + locked_paths::MOST_TIME;
    enforce_foreign_lfs_locks_with_env(repo_path, updates, locks, &[], until).await;
}

async fn enforce_foreign_lfs_locks_with_env(
    repo_path: &Path,
    updates: &mut [RefUpdate],
    locks: &[ForeignLock],
    env: &[(&str, &str)],
    until: std::time::Instant,
) {
    if locks.is_empty() {
        return;
    }
    let locked = LockedPaths::new(locks);
    let tips = distinct_tips(updates.iter());
    let refusals = match foreign_lock_refusals(repo_path, &tips, &locked, env, until).await {
        Ok(refusals) => refusals,
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "server-side LFS lock check failed");
            let reason = match error.downcast_ref::<LockCheckTooLong>() {
                Some(too_long) => too_long.to_string(),
                None => LFS_LOCK_CHECK_UNAVAILABLE.to_string(),
            };
            tips.iter()
                .map(|tip| (tip.as_str(), reason.clone()))
                .collect()
        }
    };
    for update in updates.iter_mut().filter(|update| writes_an_object(update)) {
        if let Some(refusal) = refusals.get(update.new_sha.as_str()) {
            update.status = "error".into();
            update.message = refusal.clone();
        }
    }
}

/// Why each of `tips` that brings a change to a locked path is refused.
async fn foreign_lock_refusals<'a>(
    repo_path: &Path,
    tips: &'a [String],
    locked: &LockedPaths,
    env: &[(&str, &str)],
    until: std::time::Instant,
) -> Result<std::collections::HashMap<&'a str, String>> {
    let mut refusals = std::collections::HashMap::new();
    if tips.is_empty()
        || locked_paths::first_changed(repo_path, tips, locked, env, until)
            .await?
            .is_none()
    {
        return Ok(refusals);
    }
    let mut suspects = Suspects::among(tips);
    while let Some(group) = suspects.question() {
        let changed = locked_paths::first_changed(repo_path, group, locked, env, until).await?;
        suspects.answer(changed.is_none());
    }
    for tip in tips {
        if suspects.failing.contains(tip.as_str()) {
            let one = std::slice::from_ref(tip);
            let lock = locked_paths::first_changed(repo_path, one, locked, env, until)
                .await?
                .with_context(|| format!("{tip} was found to change a locked path and does not"))?;
            refusals.insert(tip.as_str(), lock.refusal());
        } else if suspects.unsettled.contains(tip.as_str()) {
            refusals.insert(tip.as_str(), LOCKED_AMONG_MANY.to_string());
        }
    }
    Ok(refusals)
}

/// The first of `locks` whose path a commit new to `repo_path` changes: one
/// reachable from `new_sha` that no branch or tag holds yet — the same "new"
/// receive-pack enforces (see `enforce_foreign_lfs_locks`).
///
/// For a merge the server makes: the head of a fork pull request lives under a
/// ref of the server's own, so its commits count, while a same-repository head is already
/// on a branch and was checked when it was pushed.
///
/// [`LockCheckTooLong`] when there are too many of them to know.
pub async fn first_foreign_lock_changed(
    repo_path: &Path,
    new_sha: &str,
    locks: &[ForeignLock],
) -> Result<Option<ForeignLock>> {
    if locks.is_empty() {
        return Ok(None);
    }
    let tips = [new_sha.to_string()];
    let until = std::time::Instant::now() + locked_paths::MOST_TIME;
    locked_paths::first_changed(repo_path, &tips, &LockedPaths::new(locks), &[], until).await
}

/// The first of `locks` whose path `commit` changes against its parent — or,
/// for a root commit, adds.
///
/// For a commit the server has just made on top of a branch (a web edit, an
/// applied suggestion), where that one commit is everything the ref move
/// brings. [`LockCheckTooLong`] as for [`first_foreign_lock_changed`].
pub fn foreign_lock_changed_by_commit(
    repo_path: &Path,
    commit: &str,
    locks: &[ForeignLock],
) -> Result<Option<ForeignLock>> {
    if locks.is_empty() {
        return Ok(None);
    }
    let until = std::time::Instant::now() + locked_paths::MOST_TIME;
    locked_paths::changed_by(repo_path, commit, &LockedPaths::new(locks), until)
}

/// Interpret `git log --format=%G?` without turning an unavailable verifier
/// into a claim that the client supplied a bad signature.
fn signature_is_cryptographically_valid(status: &str) -> Result<bool> {
    match status {
        "G" => Ok(true),
        // Validity is stricter than merely having a signature: an expired,
        // revoked, untrusted, bad, or absent signature cannot satisfy this
        // branch-protection policy.
        "B" | "N" | "U" | "X" | "Y" | "R" | "E" => Ok(false),
        status => bail!("git returned an unexpected commit signature status {status:?}"),
    }
}

/// Why one tag-protection pattern cannot be honoured by the receive-pack
/// matcher.
#[derive(Debug, thiserror::Error)]
pub enum TagProtectionPatternError {
    #[error("tag pattern must not be empty")]
    Empty,
    #[error("tag pattern must be at most 255 bytes")]
    TooLong,
    #[error("tag pattern must omit the refs/ prefix")]
    Qualified,
    #[error(
        "tag pattern contains unsupported wildcard metacharacter '{0}'; only '*' is supported"
    )]
    UnsupportedMetacharacter(char),
    #[error("tag pattern cannot match a valid tag ref: {0}")]
    InvalidRefName(String),
}

/// Validate the exact pattern language [`ref_matches_rejection_pattern`]
/// implements for protected tags.
///
/// `*` is the only wildcard. GitHub-style `?`, `[]`, and `+` would otherwise
/// look meaningful while being compared literally. Replacing each supported
/// wildcard with a safe component gives the Git ref validator a concrete name
/// to check, and catches patterns which cannot match any tag (`.lock`, `@{`,
/// control characters, and the rest of Git's ref-name exclusions).
pub fn validate_tag_protection_pattern(
    pattern: &str,
) -> std::result::Result<(), TagProtectionPatternError> {
    use gix::bstr::ByteSlice;

    if pattern.is_empty() {
        return Err(TagProtectionPatternError::Empty);
    }
    if pattern.len() > 255 {
        return Err(TagProtectionPatternError::TooLong);
    }
    if pattern.starts_with("refs/") {
        return Err(TagProtectionPatternError::Qualified);
    }
    if let Some(metacharacter) = pattern.chars().find(|c| matches!(c, '?' | '[' | '+')) {
        return Err(TagProtectionPatternError::UnsupportedMetacharacter(
            metacharacter,
        ));
    }

    let witness = format!("refs/tags/{}", pattern.replace('*', "wildcard"));
    gix::validate::reference::name(witness.as_bytes().as_bstr())
        .map_err(|error| TagProtectionPatternError::InvalidRefName(error.to_string()))?;
    Ok(())
}

const WRITE_SCOPE_REFUSAL: &str = "this token may not write ref '";
const WRITE_SCOPE_WHOLE_PUSH: &str = "refused with the whole push: this token may not write ref '";

/// Whether a credential confined to `scope` may write `refname`.
///
/// A scope ending in `/` admits every ref under it — `refs/heads/agent/bot/`
/// admits `refs/heads/agent/bot/42-fix` and its deletion, never the scope
/// itself, a sibling such as `refs/heads/agent/bot-two/x`, or a tag. Any other
/// scope admits exactly that one ref, and only to move it: a token held to the
/// branch of one pull request may push to it but not delete it.
///
/// Comparison is on the full ref name as the client sent it. Names are
/// validated before any rule runs, so `..` and other path tricks never reach
/// here.
pub fn ref_write_admitted(scope: &str, refname: &str, deletes: bool) -> bool {
    if scope.ends_with('/') {
        refname.len() > scope.len() && refname.starts_with(scope)
    } else {
        refname == scope && !deletes
    }
}

/// The refusal a credential confined to some refs reads for `refname` — in a
/// push's `ng` line and in a server-side write's 403 alike.
pub fn write_scope_refusal(refname: &str) -> String {
    format!("{WRITE_SCOPE_REFUSAL}{refname}'")
}

/// The ref a write-scope refusal named, when that is why `update` was
/// refused — for the transport that journals it. A ref refused only because
/// another one in the same push was out of scope is not reported: it is the
/// other ref the credential reached for.
pub fn write_scope_refused_ref(update: &RefUpdate) -> Option<&str> {
    if update.status != "error" {
        return None;
    }
    update
        .message
        .strip_prefix(WRITE_SCOPE_REFUSAL)?
        .strip_suffix('\'')
}

/// Refuse every update of a push that writes outside `scope`, and say whether
/// it did. Updates already refused keep their own reason; the ones that would
/// have been admitted name the out-of-scope ref that took them down.
fn refuse_outside_write_scope(scope: &str, updates: &mut [RefUpdate]) -> bool {
    let Some(foreign) = updates
        .iter()
        .find(|update| !ref_write_admitted(scope, &update.refname, update.new_sha == NULL_SHA1))
        .map(|update| update.refname.clone())
    else {
        return false;
    };
    for update in updates.iter_mut().filter(|update| update.status == "ok") {
        update.status = "error".to_string();
        update.message = if ref_write_admitted(scope, &update.refname, update.new_sha == NULL_SHA1)
        {
            format!("{WRITE_SCOPE_WHOLE_PUSH}{foreign}'")
        } else {
            write_scope_refusal(&update.refname)
        };
    }
    true
}

/// Match a full ref against a rejection pattern. `*` matches any sequence;
/// patterns without wildcards retain exact-match behavior.
pub fn ref_matches_rejection_pattern(refname: &str, pattern: &str) -> bool {
    if !pattern.contains('*') {
        return refname == pattern;
    }
    // `*` is the only wildcard, so the classic two-cursor match is exact: on a
    // mismatch, let the most recent `*` swallow one more byte and retry from
    // there. Constant memory, where the dynamic-programming table this
    // replaced allocated pattern × ref cells up front on every push — a
    // branch rule of a few megabytes against a long pushed ref name was an
    // out-of-memory kill of the whole server (card_e53d4a5c6e69).
    let (value, pattern) = (refname.as_bytes(), pattern.as_bytes());
    let (mut v, mut p) = (0, 0);
    let mut resume: Option<(usize, usize)> = None;
    while v < value.len() {
        if p < pattern.len() && pattern[p] == b'*' {
            resume = Some((p + 1, v));
            p += 1;
        } else if p < pattern.len() && pattern[p] == value[v] {
            p += 1;
            v += 1;
        } else if let Some((after_star, swallowed)) = resume {
            resume = Some((after_star, swallowed + 1));
            p = after_star;
            v = swallowed + 1;
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|&byte| byte == b'*')
}

/// Validate a branch protection pattern before it is stored.
///
/// The same pattern language as [`validate_tag_protection_pattern`], for the
/// same reasons, plus the one that made it urgent: nothing bounded a branch
/// rule, so a repository admin — any registered account, on its own
/// repository — could store a pattern of megabytes that every later push is
/// matched against.
pub fn validate_branch_protection_pattern(pattern: &str) -> std::result::Result<(), String> {
    use gix::bstr::ByteSlice;

    if pattern.is_empty() {
        return Err("branch name must not be empty".to_string());
    }
    if pattern.len() > 255 {
        return Err("branch name must be at most 255 bytes".to_string());
    }
    if pattern.starts_with("refs/") {
        return Err("branch name must omit the refs/ prefix".to_string());
    }
    if let Some(metacharacter) = pattern.chars().find(|c| matches!(c, '?' | '[' | '+')) {
        return Err(format!(
            "branch name contains unsupported wildcard metacharacter '{metacharacter}'; only '*' is supported"
        ));
    }
    let witness = format!("refs/heads/{}", pattern.replace('*', "wildcard"));
    gix::validate::reference::name(witness.as_bytes().as_bstr())
        .map(|_| ())
        .map_err(|error| format!("branch name cannot match a valid branch ref: {error}"))
}

/// Read past the pack of a push that needs none of it, up to the pack's own end
/// (see [`OnePack`]) or to [`MAX_DRAINED_BYTES`], packed or unpacked. Stopping
/// there is no failure: the push has its answer already.
async fn drain_pack<R: AsyncRead + Unpin>(reader: &mut BufReader<R>) -> Result<()> {
    let drained = copy_pack_with_limit(
        &mut OnePack::new(reader).within(MAX_DRAINED_BYTES as u64),
        &mut tokio::io::sink(),
        MAX_DRAINED_BYTES,
    )
    .await;
    match drained {
        Err(error) if super::client_refusal(&error).is_some() => {
            tracing::warn!(
                limit_bytes = MAX_DRAINED_BYTES,
                "receive-pack left the rest of a refused push's pack unread"
            );
            Ok(())
        }
        drained => drained.map(|_| ()),
    }
}

/// Copy a pack of at most `max_bytes`. One that is larger, or that [`OnePack`]
/// refuses, ends in a [`ClientRefusal`].
async fn copy_pack_with_limit<R, W>(
    reader: &mut R,
    writer: &mut W,
    max_bytes: usize,
) -> Result<usize>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut copied = 0_usize;
    let mut buf = [0_u8; 8192];
    loop {
        let read = match reader.read(&mut buf).await {
            Ok(read) => read,
            Err(error) => {
                return Err(match error.downcast::<ClientRefusal>() {
                    Ok(refusal) => refusal.into(),
                    Err(error) => {
                        anyhow::Error::new(error).context("failed to read incoming pack stream")
                    }
                })
            }
        };
        if read == 0 {
            return Ok(copied);
        }
        copied = copied
            .checked_add(read)
            .filter(|size| *size <= max_bytes)
            .ok_or_else(|| {
                ClientRefusal::new(format!(
                    "incoming git pack exceeds the configured {max_bytes}-byte limit"
                ))
            })?;
        writer
            .write_all(&buf[..read])
            .await
            .context("failed to write incoming pack stream")?;
    }
}

/// Send the response back to the client using the report-status protocol —
/// if it asked for one, and in the framing it asked for ([`ReportRequest`]).
///
/// When `side-band-64k` is negotiated, the entire report-status payload MUST
/// be sideband-encoded as band 1 data; without it the same pkt-lines go out
/// as they are, the way stock `receive-pack` writes them.
///
/// Observed correct wire format (verified against real git receive-pack):
///
///   [sideband pkt-line: band=\x01, payload = <report-status pkt-lines concatenated>]
///   [sideband flush: 0000]
///
/// Where the inner report-status pkt-lines payload is:
///   000eunpack ok\n
///   0017ok refs/heads/main\n    (one per ref)
///   0000                        (plain flush — embedded in the band-1 payload)
///
/// The git client reads sideband until it gets a sideband flush `0000`.
/// The band-1 content is then parsed as report-status pkt-lines.
async fn send_response<W: AsyncWrite + Unpin>(
    writer: &mut W,
    results: &[RefUpdate],
    request: ReportRequest,
    refusal: Option<&str>,
) -> Result<()> {
    if !request.report_status {
        if let Some(reason) = refusal {
            // No report to carry it, so the refusal goes out the way stock
            // git ends a request it will not serve: an `ERR` packet, which
            // the client prints as `remote error: <reason>`.
            write_pkt_line(writer, &PktLine::text(&format!("ERR {reason}"))).await?;
        }
        writer.flush().await?;
        tracing::info!("Receive-pack done; the client asked for no report-status");
        return Ok(());
    }

    // Build the report-status pkt-lines into an in-memory buffer.
    // These will be sent as band-1 sideband data in one shot.
    let mut report_buf: Vec<u8> = Vec::new();

    // 1. unpack status (MUST be first). A refused request is reported here:
    // it is the line that speaks for the push as a whole, and a client that
    // reads anything but `ok` fails every ref with the reason it names.
    let unpack = match refusal {
        Some(reason) => format!("unpack {reason}"),
        None => "unpack ok".to_string(),
    };
    write_pkt_line(&mut report_buf, &PktLine::text(&unpack)).await?;

    // 2. per-ref update status
    for result in results {
        if result.status == "ok" {
            let line = format!("ok {}", result.refname);
            write_pkt_line(&mut report_buf, &PktLine::text(&line)).await?;
        } else {
            let line = format!("ng {} {}", result.refname, result.message);
            write_pkt_line(&mut report_buf, &PktLine::text(&line)).await?;
        }
    }

    // 3. Flush packet embedded in the band-1 payload
    write_flush(&mut report_buf).await?;

    if request.side_band_64k {
        // Send the entire report as sideband band-1 data
        sideband::write_sideband_data(writer, &report_buf).await?;

        // Send sideband flush to signal end of the sideband stream
        sideband::write_sideband_flush(writer).await?;
    } else {
        writer.write_all(&report_buf).await?;
    }

    // Ensure everything is flushed to the transport layer
    writer.flush().await?;

    tracing::info!("Receive-pack response sent");
    Ok(())
}

/// A push that landed must reach the caller even when the client never takes
/// its report-status.
///
/// Both transports are exercised through their real entry point, because the
/// caller's post-push hooks (CI, `push` webhook, watch fan-out, open-PR head
/// SHA) hang off the returned updates and the branch has already moved by the
/// time the response write is attempted. A failure here is permanent: the
/// pusher's retry sends nothing and gets `Everything up-to-date`.
#[cfg(test)]
mod landed_push_tests {
    use std::io::Cursor;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::{Context, Poll};

    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
    use tokio::sync::Notify;

    use super::{
        handle_receive_pack_http_with_rejections, handle_receive_pack_stream_with_rejections,
        AppliedRefUpdates, NULL_SHA1,
    };

    /// The 20-byte trailer of a zero-object pack — the SHA-1 over its own
    /// 12-byte header, which is what a client sends when the objects the push
    /// names are already in the repository. `git index-pack --fix-thin --stdin`
    /// accepts it, so the push reaches ref writing without a fixture pack.
    const EMPTY_PACK_CHECKSUM: &str = "029d08823bd8a8eab510ad6ac75c823cfd3ed31e";

    /// The commit the pushed branch is moved to. Receive-pack refuses a ref on
    /// an object the repository cannot follow (card_01e62e2fcdcc), so the
    /// commit is real: an empty-tree commit with a fixed identity and date, which
    /// is what [`init_with_pushed_commit`] writes and why its id is a constant.
    fn pushed_sha() -> String {
        "03e54192425e5f61108c32d6be71e0035e6d87ac".to_string()
    }

    /// A bare repository already holding [`pushed_sha`], as it would after the
    /// client's objects arrived — the empty pack then carries nothing new.
    fn init_with_pushed_commit(repo_path: &std::path::Path) {
        gix::init_bare(repo_path).unwrap();
        let body = repo_path.join("pushed-commit");
        std::fs::write(
            &body,
            "tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\n\
             author fixture <fixture@example.invalid> 0 +0000\n\
             committer fixture <fixture@example.invalid> 0 +0000\n\npushed\n",
        )
        .unwrap();
        let written = crate::cli_gateway::global_gateway()
            .as_ref()
            .unwrap()
            .run(
                &["hash-object", "-w", "-t", "commit", &body.to_string_lossy()],
                Some(repo_path),
            )
            .unwrap();
        written.ensure_success().unwrap();
        std::fs::remove_file(body).unwrap();
        assert_eq!(written.stdout_str().trim(), pushed_sha());
    }

    /// One `git push` of `refs/heads/main`, wire-shaped: the update command
    /// with the capabilities a real client negotiates, a flush, then the pack.
    fn push_request() -> Vec<u8> {
        let command = format!(
            "{} {} refs/heads/main\0report-status side-band-64k agent=git/2.43\n",
            NULL_SHA1,
            pushed_sha()
        );
        let mut request = format!("{:04x}", command.len() + 4).into_bytes();
        request.extend_from_slice(command.as_bytes());
        request.extend_from_slice(b"0000");
        request.extend_from_slice(b"PACK");
        request.extend_from_slice(&2u32.to_be_bytes());
        request.extend_from_slice(&0u32.to_be_bytes());
        request.extend_from_slice(
            gix::ObjectId::from_hex(EMPTY_PACK_CHECKSUM.as_bytes())
                .expect("empty-pack checksum is a valid object id")
                .as_slice(),
        );
        request
    }

    /// A response writer whose every write fails, as a closed HTTP duplex or a
    /// socket to a client that pressed Ctrl-C does.
    struct BrokenWriter;

    impl AsyncWrite for BrokenWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "client hung up",
            )))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    /// A response writer whose first write never completes, as a duplex whose
    /// reader is gone does. It announces the attempt, because that instant is
    /// the earliest one at which the refs are already on disk — which is
    /// exactly where an elapsed wall-clock budget drops the handler.
    struct HangingWriter {
        reached_response: Arc<Notify>,
    }

    impl AsyncWrite for HangingWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            self.reached_response.notify_one();
            Poll::Pending
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Pending
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Pending
        }
    }

    /// What the SSH fixture client does once it has handed over the whole push
    /// and the server starts writing the report-status back.
    #[derive(Clone, Copy)]
    enum ResponseFate {
        /// The socket is gone: every write fails, and the handler returns.
        Broken,
        /// The socket takes nothing and never will: the write stays pending,
        /// which is where the wall-clock budget elapses and the future is
        /// dropped without ever returning.
        Hangs,
    }

    /// The SSH twin: one bidirectional stream that takes the advertisement,
    /// hands over a complete push, and then breaks. Writes fail only once the
    /// request is drained, so the advertisement still goes out and the failure
    /// lands exactly on the report-status.
    struct HungUpClient {
        request: Cursor<Vec<u8>>,
        request_drained: bool,
        fate: ResponseFate,
        reached_response: Arc<Notify>,
    }

    impl HungUpClient {
        fn new(fate: ResponseFate, reached_response: Arc<Notify>) -> Self {
            Self {
                request: Cursor::new(push_request()),
                request_drained: false,
                fate,
                reached_response,
            }
        }
    }

    impl AsyncRead for HungUpClient {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let remaining = {
                let request = self.request.get_ref();
                let position = self.request.position() as usize;
                &request[position.min(request.len())..]
            };
            if remaining.is_empty() {
                return Poll::Ready(Ok(()));
            }
            let take = remaining.len().min(buf.remaining());
            // Not at the end of the stream: git keeps it open for the answer,
            // and the server does not read on past the pack.
            let drained = take == remaining.len();
            let chunk = remaining[..take].to_vec();
            buf.put_slice(&chunk);
            self.request_drained = drained;
            let position = self.request.position();
            self.request.set_position(position + take as u64);
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncWrite for HungUpClient {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            if self.request_drained {
                self.reached_response.notify_one();
                return match self.fate {
                    ResponseFate::Broken => Poll::Ready(Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "client hung up",
                    ))),
                    ResponseFate::Hangs => Poll::Pending,
                };
            }
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    fn assert_branch_landed(repo_path: &std::path::Path, outcome: &super::ReceivePackOutcome) {
        let head = gix::open(repo_path)
            .expect("open pushed repository")
            .find_reference("refs/heads/main")
            .unwrap_or_else(|error| {
                panic!(
                    "the push must have created the branch ({error}); updates: {:?}",
                    outcome.ref_updates
                )
            })
            .id()
            .to_string();
        assert_eq!(head, pushed_sha(), "the branch did not take the pushed SHA");

        let [update] = outcome.ref_updates.as_slice() else {
            panic!(
                "one ref update expected, got {:?}",
                outcome.ref_updates.len()
            );
        };
        assert_eq!(update.refname, "refs/heads/main");
        assert_eq!(update.new_sha, pushed_sha());
        assert_eq!(update.status, "ok");
        assert!(
            outcome.report_status.is_err(),
            "the client never read the report-status, so its delivery must be reported as failed"
        );
    }

    #[tokio::test]
    async fn http_push_keeps_its_ref_updates_when_the_report_status_cannot_be_sent() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = dir.path().join("http-push.git");
        init_with_pushed_commit(&repo_path);

        let outcome = handle_receive_pack_http_with_rejections(
            &repo_path,
            Cursor::new(push_request()),
            BrokenWriter,
            super::PushPolicy::default(),
            &AppliedRefUpdates::new(),
        )
        .await
        .expect("a landed push must survive a broken response writer");

        assert_branch_landed(&repo_path, &outcome);
    }

    #[tokio::test]
    async fn ssh_push_keeps_its_ref_updates_when_the_report_status_cannot_be_sent() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = dir.path().join("ssh-push.git");
        init_with_pushed_commit(&repo_path);
        let mut client = HungUpClient::new(ResponseFate::Broken, Arc::new(Notify::new()));

        let outcome = handle_receive_pack_stream_with_rejections(
            &repo_path,
            &mut client,
            super::PushPolicy::default(),
            &AppliedRefUpdates::new(),
        )
        .await
        .expect("a landed push must survive a broken response writer");

        assert_branch_landed(&repo_path, &outcome);
    }

    /// What a transport is left holding when the wall-clock budget elapses:
    /// no outcome, a branch that has moved, and a sink that still knows it.
    fn assert_landed_without_an_outcome(repo_path: &std::path::Path, applied: &AppliedRefUpdates) {
        let head = gix::open(repo_path)
            .expect("open pushed repository")
            .find_reference("refs/heads/main")
            .expect("the push must have created the branch")
            .id()
            .to_string();
        assert_eq!(head, pushed_sha(), "the branch did not take the pushed SHA");

        let landed = applied.take_landed().expect(
            "a push cancelled after its refs landed still owes the post-push hooks its updates",
        );
        let [update] = landed.as_slice() else {
            panic!("one ref update expected, got {:?}", landed.len());
        };
        assert_eq!(update.refname, "refs/heads/main");
        assert_eq!(update.new_sha, pushed_sha());
        assert_eq!(update.status, "ok");
        assert!(
            applied.take_landed().is_none(),
            "the sink hands its updates over once — a second read would run every hook twice"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn delayed_ref_publication_keeps_the_worker_live_and_survives_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = dir.path().join("delayed-push.git");
        init_with_pushed_commit(&repo_path);
        let applied = AppliedRefUpdates::new();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let publication = tokio::spawn(super::publish_ref_updates_with(
            repo_path.clone(),
            vec![super::RefUpdate {
                old_sha: NULL_SHA1.to_string(),
                new_sha: pushed_sha(),
                refname: "refs/heads/main".into(),
                status: "ok".into(),
                message: String::new(),
            }],
            None,
            Some(applied.clone()),
            None,
            move || {
                entered_tx.send(()).expect("signal blocking publication");
                release_rx.recv().expect("release blocking publication");
            },
        ));
        entered_rx.await.expect("blocking publication started");
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            tokio::time::sleep(std::time::Duration::from_millis(30)),
        )
        .await
        .expect("the current-thread runtime must progress while publication is blocked");
        publication.abort();
        // What a transport does once its budget has run out: it may not read
        // the sink yet, and is told when it may (card_bad1d1a2ca97).
        let mut settled = Box::pin(applied.settled());
        match tokio::time::timeout(std::time::Duration::from_millis(50), &mut settled).await {
            Err(_still_writing) => {}
            Ok(()) => panic!("settled while the refs are still being written"),
        }
        release_tx
            .send(())
            .expect("allow detached publication to finish");
        tokio::time::timeout(std::time::Duration::from_secs(5), settled)
            .await
            .expect("the publication ends after the waiter is cancelled");
        let landed = applied
            .take_landed()
            .expect("the owned publication records its refs before it is over");
        assert_eq!(landed.len(), 1);
        assert_eq!(landed[0].status, "ok");
        assert_eq!(
            gix::open(&repo_path)
                .unwrap()
                .find_reference("refs/heads/main")
                .unwrap()
                .id()
                .to_string(),
            pushed_sha()
        );
    }

    /// A push that never reached its refs, and a publication that died on the
    /// way, must not hold their transport.
    #[tokio::test]
    async fn a_push_with_no_publication_under_way_is_settled() {
        let settles = |applied: AppliedRefUpdates| async move {
            tokio::time::timeout(std::time::Duration::from_secs(5), applied.settled())
                .await
                .expect("nothing is being written");
            applied.take_landed()
        };
        let applied = AppliedRefUpdates::new();
        assert!(settles(applied.clone()).await.is_none());

        let dir = tempfile::tempdir().unwrap();
        let died = super::publish_ref_updates_with(
            dir.path().to_path_buf(),
            Vec::new(),
            None,
            Some(applied.clone()),
            None,
            || panic!("the publication dies"),
        )
        .await;
        assert!(died.is_err());
        assert!(settles(applied).await.is_none());
    }

    #[tokio::test]
    async fn http_push_cancelled_after_its_refs_landed_still_yields_them() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = dir.path().join("http-timeout-push.git");
        init_with_pushed_commit(&repo_path);
        let applied = AppliedRefUpdates::new();
        let reached_response = Arc::new(Notify::new());

        let mut push = Box::pin(handle_receive_pack_http_with_rejections(
            &repo_path,
            Cursor::new(push_request()),
            HangingWriter {
                reached_response: reached_response.clone(),
            },
            super::PushPolicy::default(),
            &applied,
        ));

        // Cancel precisely where the transport's wall-clock budget does its
        // damage: the pack is indexed, `refs/heads/main` is written, and the
        // report-status write is in flight. `with_git_timeout` drops the future
        // exactly as this does — no `Err` ever comes back out of it.
        tokio::select! {
            outcome = &mut push => panic!(
                "the push cannot finish: its response writer never completes ({:?})",
                outcome.map(|outcome| outcome.ref_updates.len())
            ),
            _ = reached_response.notified() => {}
        }
        drop(push);

        assert_landed_without_an_outcome(&repo_path, &applied);
    }

    #[tokio::test]
    async fn ssh_push_cancelled_after_its_refs_landed_still_yields_them() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = dir.path().join("ssh-timeout-push.git");
        init_with_pushed_commit(&repo_path);
        let applied = AppliedRefUpdates::new();
        let reached_response = Arc::new(Notify::new());
        let mut client = HungUpClient::new(ResponseFate::Hangs, reached_response.clone());

        let mut push = Box::pin(handle_receive_pack_stream_with_rejections(
            &repo_path,
            &mut client,
            super::PushPolicy::default(),
            &applied,
        ));

        tokio::select! {
            outcome = &mut push => panic!(
                "the push cannot finish: its response writer never completes ({:?})",
                outcome.map(|outcome| outcome.ref_updates.len())
            ),
            _ = reached_response.notified() => {}
        }
        drop(push);

        assert_landed_without_an_outcome(&repo_path, &applied);
    }
}

#[cfg(test)]
mod ref_advertisement_tests {
    use super::build_ref_list;

    #[test]
    fn receive_pack_does_not_advertise_the_server_private_namespaces() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = crate::test_support::repository_with_server_private_refs(dir.path());

        let refs = build_ref_list(&repo_path).unwrap();
        let names: Vec<&str> = refs.iter().map(|(_, name)| name.as_str()).collect();

        assert_eq!(names, ["HEAD", "refs/heads/main", "refs/tags/v1"]);
    }

    #[test]
    fn receive_pack_keeps_the_protocol_null_ref_for_an_unborn_repository() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = dir.path().join("unborn.git");
        gix::init_bare(&repo_path).unwrap();

        let refs = build_ref_list(&repo_path).unwrap();

        assert_eq!(
            refs,
            vec![(
                "0000000000000000000000000000000000000000".to_string(),
                "capabilities^{}".to_string()
            )]
        );
    }

    #[tokio::test]
    async fn receive_pack_stream_rejects_an_unreadable_ref_before_advertising() {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = dir.path().join("broken-ref.git");
        gix::init_bare(&repo_path).unwrap();
        std::fs::create_dir_all(repo_path.join("refs/heads")).unwrap();
        std::fs::write(repo_path.join("refs/heads/broken"), "not-an-object-id\n").unwrap();
        let (mut server, _client) = tokio::io::duplex(256);

        let error = super::handle_receive_pack_stream_with_rejections(
            &repo_path,
            &mut server,
            super::PushPolicy::default(),
            &super::AppliedRefUpdates::new(),
        )
        .await
        .unwrap_err();

        assert!(
            format!("{error:#}").contains("failed to read a reference"),
            "{error:#}"
        );
    }
}

#[cfg(test)]
mod ref_update_cas_tests {
    use super::{
        answer_from_disk, enforce_ref_rules, write_accepted, write_ref_updates, PushPolicy,
        RefUpdate, NULL_SHA1,
    };

    /// The commits `0..count` of a repository that has no refs.
    fn repository(dir: &std::path::Path, count: usize) -> (std::path::PathBuf, Vec<String>) {
        let bare = dir.join("cas.git");
        gix::init_bare(&bare).unwrap();
        let gateway = crate::cli_gateway::global_gateway();
        let commits: String = (0..count)
            .map(|n| {
                format!(
                    "commit refs/made\nmark :{0}\ncommitter a <a> {n} +0000\ndata 0\n",
                    n + 1
                )
            })
            .collect();
        let made = gateway.as_ref().unwrap().run_with_input(
            &["fast-import", "--quiet", "--export-marks=made"],
            Some(&bare),
            &[],
            format!("{commits}\nreset refs/made\nfrom {NULL_SHA1}\n").as_bytes(),
        );
        made.unwrap().ensure_success().unwrap();
        let made = std::fs::read_to_string(bare.join("made")).unwrap();
        let commits = made.lines().map(|line| line[line.len() - 40..].into());
        (bare.clone(), commits.collect())
    }

    fn updates(commands: &[(&str, &str, &str)]) -> Vec<RefUpdate> {
        commands
            .iter()
            .map(|(refname, old_sha, new_sha)| RefUpdate {
                refname: refname.to_string(),
                old_sha: old_sha.to_string(),
                new_sha: new_sha.to_string(),
                status: "ok".to_string(),
                message: String::new(),
            })
            .collect()
    }

    /// Push `(refname, old, new)`, and what the client hears of each.
    fn push(bare: &std::path::Path, commands: &[(&str, &str, &str)]) -> Vec<String> {
        let mut updates = updates(commands);
        enforce_ref_rules(bare, &mut updates, &PushPolicy::default());
        write_ref_updates(bare, &mut updates);
        answers(updates)
    }

    fn answers(updates: Vec<RefUpdate>) -> Vec<String> {
        updates
            .into_iter()
            .map(|update| format!("{} {}", update.status, update.message))
            .collect()
    }

    fn refs(bare: &std::path::Path) -> Vec<(String, String)> {
        let mut refs = crate::kept_refs::under_blocking(bare, "refs/").unwrap();
        refs.sort();
        refs
    }

    #[test]
    fn ref_update_compares_the_wire_old_sha_before_publishing() {
        let dir = tempfile::tempdir().unwrap();
        let (bare, made) = repository(dir.path(), 3);
        let [first, second, stale] = [0, 1, 2].map(|n| made[n].as_str());
        const MAIN: &str = "refs/heads/main";
        let refused = "error failed to update ref refs/heads/main";

        assert_eq!(push(&bare, &[(MAIN, NULL_SHA1, first)]), ["ok ok"]);
        // A second creator must not overwrite it. Nor has one that brings the same
        // created anything, and `ok` would run the hooks for it.
        assert_eq!(push(&bare, &[(MAIN, NULL_SHA1, stale)]), [refused]);
        assert_eq!(push(&bare, &[(MAIN, NULL_SHA1, first)]), [refused]);
        assert_eq!(push(&bare, &[(MAIN, first, second)]), ["ok ok"]);
        assert_eq!(push(&bare, &[(MAIN, first, second)]), [refused]);
        assert_eq!(push(&bare, &[(MAIN, first, stale)]), [refused]);
        let kept = [(MAIN.to_string(), second.to_string())];
        assert_eq!(refs(&bare), kept, "the losing update must not move the ref");
    }

    /// One that is refused keeps none of the others back, and they are written in the
    /// order they came in: `a/b` has no place before `a` is gone.
    #[test]
    fn each_ref_of_a_push_is_answered_for_itself() {
        let dir = tempfile::tempdir().unwrap();
        let (bare, made) = repository(dir.path(), 2);
        let (first, second) = (made[0].as_str(), made[1].as_str());
        let set = [
            ("refs/heads/a", NULL_SHA1, first),
            ("refs/heads/moved", NULL_SHA1, second),
        ];
        assert_eq!(push(&bare, &set), ["ok ok", "ok ok"]);

        let answers = push(
            &bare,
            &[
                ("refs/heads/a", first, NULL_SHA1),
                ("refs/heads/a/b", NULL_SHA1, first),
                ("refs/heads/moved", first, NULL_SHA1),
                ("refs/heads/new", NULL_SHA1, second),
                ("refs/heads/moved/not", NULL_SHA1, second),
                ("refs/heads/no..name", NULL_SHA1, second),
            ],
        );
        assert_eq!(
            answers,
            [
                "ok ok",
                "ok ok",
                "error failed to delete ref refs/heads/moved",
                "ok ok",
                "error failed to update ref refs/heads/moved/not",
                "error failed to update ref refs/heads/no..name",
            ]
        );
        let there = [("a/b", first), ("moved", second), ("new", second)]
            .map(|(name, at)| (format!("refs/heads/{name}"), at.to_string()));
        assert_eq!(refs(&bare), there);
    }

    /// What stock git answers, 2.56 at least; before that it wrote them in turn.
    #[test]
    fn a_ref_is_named_once_in_a_push_or_deleted_and_created() {
        let dir = tempfile::tempdir().unwrap();
        let (bare, made) = repository(dir.path(), 3);
        let [first, second, third] = [0, 1, 2].map(|n| made[n].as_str());
        const REF: &str = "refs/heads/topic";
        assert_eq!(push(&bare, &[(REF, NULL_SHA1, first)]), ["ok ok"]);

        let twice = "error multiple updates for ref 'refs/heads/topic' not allowed";
        for (old, new) in [(first, second), (first, third), (second, third)] {
            let answers = push(
                &bare,
                &[
                    (REF, first, second),
                    ("refs/heads/other", NULL_SHA1, first),
                    (REF, old, new),
                    ("refs/heads/other", first, NULL_SHA1),
                ],
            );
            // `other` is created in every round and deleted in none: it goes first.
            let gone = "error failed to delete ref refs/heads/other";
            assert_eq!(answers, [twice, "ok ok", twice, gone]);
            assert_eq!(
                push(&bare, &[("refs/heads/other", first, NULL_SHA1)]),
                ["ok ok"]
            );
            assert_eq!(refs(&bare), [(REF.to_string(), first.to_string())]);
        }

        let anew = push(&bare, &[(REF, NULL_SHA1, second), (REF, first, NULL_SHA1)]);
        assert_eq!(anew, ["ok ok", "ok ok"]);
        assert_eq!(refs(&bare), [(REF.to_string(), second.to_string())]);
    }

    /// `a` takes the place of `a/b`, though the client names it first and another ref
    /// is refused.
    #[test]
    fn a_branch_takes_the_place_of_those_below_it() {
        let dir = tempfile::tempdir().unwrap();
        let (bare, made) = repository(dir.path(), 2);
        let (first, second) = (made[0].as_str(), made[1].as_str());
        const BELOW: &str = "refs/heads/a/b";
        assert_eq!(push(&bare, &[(BELOW, NULL_SHA1, first)]), ["ok ok"]);
        let answers = push(
            &bare,
            &[
                ("refs/heads/a", NULL_SHA1, second),
                (BELOW, first, NULL_SHA1),
                ("refs/heads/other", first, second),
            ],
        );
        let refused = "error failed to update ref refs/heads/other";
        assert_eq!(answers, ["ok ok", "ok ok", refused]);
        assert_eq!(
            refs(&bare),
            [("refs/heads/a".to_string(), second.to_string())]
        );
    }

    /// Git had all the locks and failed at the third ref: what is written is `ok`, for
    /// the hooks run on it, and nothing else is.
    #[test]
    fn a_push_that_fails_halfway_is_answered_as_far_as_it_got() {
        let dir = tempfile::tempdir().unwrap();
        let (bare, made) = repository(dir.path(), 2);
        let (first, second) = (made[0].as_str(), made[1].as_str());
        assert_eq!(
            push(&bare, &[("refs/heads/gone", NULL_SHA1, first)]),
            ["ok ok"]
        );
        let config = std::fs::read_to_string(bare.join("config")).unwrap();
        let logs = "[core]\n\tlogAllRefUpdates = always\n";
        std::fs::write(bare.join("config"), config + logs).unwrap();
        // No log can be written where there is a directory.
        let in_the_way = bare.join("logs/refs/heads/2/in-the-way");
        std::fs::create_dir_all(&in_the_way).unwrap();
        std::fs::write(in_the_way.join("file"), "").unwrap();

        let said = push(
            &bare,
            &[
                ("refs/heads/1", NULL_SHA1, first),
                ("refs/heads/2", NULL_SHA1, first),
                ("refs/heads/3", NULL_SHA1, first),
                ("refs/heads/gone", first, NULL_SHA1),
            ],
        );
        let written: Vec<_> = refs(&bare).into_iter().map(|(name, _)| name).collect();
        assert_eq!(written, ["refs/heads/1"]);
        let refused = |n| format!("error failed to update ref refs/heads/{n}");
        assert_eq!(said[1..3], [refused(2), refused(3)]);
        assert_eq!([&said[0], &said[3]], ["ok ok", "ok ok"]);

        // Somebody else has moved the last one since, to the same commit.
        let mut half = updates(&[
            ("refs/heads/1", second, first),
            ("refs/heads/2", NULL_SHA1, first),
            ("refs/heads/1", second, first),
        ]);
        let failed = anyhow::anyhow!("stopped");
        answer_from_disk(&bare, &mut half.iter_mut().collect::<Vec<_>>(), &failed);
        let refused_too = "error failed to update ref refs/heads/1".to_string();
        assert_eq!(
            answers(half),
            ["ok ok".to_string(), refused(2), refused_too]
        );

        let mut deleted = updates(&[
            ("refs/heads/1", first, NULL_SHA1),
            ("refs/heads/gone", first, NULL_SHA1),
        ]);
        answer_from_disk(&bare, &mut deleted.iter_mut().collect::<Vec<_>>(), &failed);
        let refused = "error failed to delete ref refs/heads/1";
        assert_eq!(answers(deleted), [refused, "ok ok"]);
    }

    /// A lock that was left behind costs every look for it five seconds.
    #[test]
    fn a_push_does_not_look_for_refused_refs_forever() {
        let dir = tempfile::tempdir().unwrap();
        let (bare, made) = repository(dir.path(), 2);
        let mut updates = updates(&[
            ("refs/heads/good", NULL_SHA1, &made[0]),
            ("refs/heads/none", &made[0], &made[1]),
        ]);
        let mut together: Vec<_> = updates.iter_mut().collect();
        write_accepted(&bare, &mut together, std::time::Instant::now());
        assert!(updates.iter().all(|update| update.status == "error"));
        assert_eq!(refs(&bare), []);
    }
}

#[cfg(test)]
mod rejection_pattern_tests {
    use super::{
        enforce_ref_rules, enforce_signed_commit_policies, ref_matches_rejection_pattern,
        ref_write_admitted, signature_is_cryptographically_valid, write_scope_refused_ref,
        PushPolicy, RefUpdate, NULL_SHA1,
    };
    #[test]
    fn matches_exact_branches_and_wildcard_tags() {
        assert!(ref_matches_rejection_pattern(
            "refs/heads/main",
            "refs/heads/main"
        ));
        assert!(!ref_matches_rejection_pattern(
            "refs/heads/feature",
            "refs/heads/main"
        ));
        assert!(ref_matches_rejection_pattern(
            "refs/tags/v1.2.3",
            "refs/tags/v*"
        ));
        assert!(ref_matches_rejection_pattern(
            "refs/tags/release/2026/07",
            "refs/tags/release/**"
        ));
        assert!(!ref_matches_rejection_pattern(
            "refs/tags/test-1",
            "refs/tags/v*"
        ));
    }

    /// The table matcher this replaced, kept as the oracle.
    fn table_match(refname: &str, pattern: &str) -> bool {
        if !pattern.contains('*') {
            return refname == pattern;
        }
        let (value, pattern) = (refname.as_bytes(), pattern.as_bytes());
        let mut dp = vec![vec![false; value.len() + 1]; pattern.len() + 1];
        dp[0][0] = true;
        for i in 1..=pattern.len() {
            if pattern[i - 1] == b'*' {
                dp[i][0] = dp[i - 1][0];
            }
            for j in 1..=value.len() {
                dp[i][j] = if pattern[i - 1] == b'*' {
                    dp[i - 1][j] || dp[i][j - 1]
                } else {
                    dp[i - 1][j - 1] && pattern[i - 1] == value[j - 1]
                };
            }
        }
        dp[pattern.len()][value.len()]
    }

    #[test]
    fn the_constant_memory_matcher_agrees_with_the_table_on_every_small_case() {
        // Every pattern and ref over a three-letter alphabet up to length 5:
        // small enough to enumerate, and `*` placement is where a two-cursor
        // match goes wrong if it goes wrong at all.
        fn all(alphabet: &[u8], max: usize) -> Vec<String> {
            let mut out = vec![String::new()];
            let mut frontier = vec![String::new()];
            for _ in 0..max {
                frontier = frontier
                    .iter()
                    .flat_map(|prefix| {
                        alphabet
                            .iter()
                            .map(move |&byte| format!("{prefix}{}", byte as char))
                    })
                    .collect();
                out.extend(frontier.iter().cloned());
            }
            out
        }
        let patterns = all(b"ab*", 5);
        let refs = all(b"ab", 5);
        for pattern in &patterns {
            for refname in &refs {
                assert_eq!(
                    ref_matches_rejection_pattern(refname, pattern),
                    table_match(refname, pattern),
                    "pattern {pattern:?} against {refname:?}"
                );
            }
        }
    }

    #[test]
    fn a_long_rule_against_a_long_ref_answers_at_once() {
        // The table matcher filled pattern x ref cells before answering: here
        // 2^34 of them, tens of seconds and gigabytes. The deadline fails it
        // within a second, so a regression is a red test and not an
        // out-of-memory kill of whatever machine runs the suite.
        let pattern = format!("refs/heads/{}", "a*".repeat(1 << 17));
        let refname = format!("refs/heads/{}", "a".repeat(1 << 16));
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            // The receiver is gone only when the deadline already failed
            // the test; there is nobody left to tell.
            sender
                .send(ref_matches_rejection_pattern(&refname, &pattern))
                .ok();
        });
        let matched = receiver
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("matching one rule against one ref must not take seconds");
        assert!(!matched);
    }

    #[test]
    fn branch_rules_are_bounded_and_shaped_like_branches() {
        use super::validate_branch_protection_pattern as validate;
        assert!(validate("main").is_ok());
        assert!(validate("release/*").is_ok());
        assert!(validate(&"a".repeat(255)).is_ok());
        assert!(validate(&"a".repeat(256)).unwrap_err().contains("255"));
        assert!(validate("").is_err());
        assert!(validate("refs/heads/main").is_err());
        assert!(validate("release-?").is_err());
        assert!(validate("bad name").is_err());
        assert!(validate("topic.lock").is_err());
    }

    #[test]
    fn signed_commit_policy_rejects_unsigned_commit_on_matching_branch() {
        let temp = tempfile::tempdir().unwrap();
        let gateway = crate::cli_gateway::global_gateway().as_ref().unwrap();
        assert!(gateway.run(&["init"], Some(temp.path())).unwrap().success());
        assert!(gateway
            .run(&["config", "user.name", "Test"], Some(temp.path()))
            .unwrap()
            .success());
        assert!(gateway
            .run(
                &["config", "user.email", "test@example.com"],
                Some(temp.path())
            )
            .unwrap()
            .success());
        assert!(gateway
            .run(&["config", "commit.gpgsign", "false"], Some(temp.path()))
            .unwrap()
            .success());
        std::fs::write(temp.path().join("README.md"), "unsigned").unwrap();
        assert!(gateway
            .run(&["add", "README.md"], Some(temp.path()))
            .unwrap()
            .success());
        assert!(gateway
            .run(&["commit", "-m", "unsigned"], Some(temp.path()))
            .unwrap()
            .success());
        let sha = gateway
            .run(&["rev-parse", "HEAD"], Some(temp.path()))
            .unwrap()
            .stdout_str()
            .trim()
            .to_owned();
        let mut updates = vec![RefUpdate {
            old_sha: "0".repeat(40),
            new_sha: sha,
            refname: "refs/heads/main".into(),
            status: "ok".into(),
            message: String::new(),
        }];
        enforce_signed_commit_policies(temp.path(), &mut updates, &["refs/heads/main".into()]);
        assert_eq!(updates[0].status, "error");
        assert!(updates[0]
            .message
            .contains("cryptographically valid signature"));
    }

    #[test]
    fn a_write_scope_admits_refs_under_a_prefix_or_exactly_one_ref() {
        let prefix = "refs/heads/agent/bot/";
        assert!(ref_write_admitted(
            prefix,
            "refs/heads/agent/bot/1-fix",
            false
        ));
        assert!(ref_write_admitted(
            prefix,
            "refs/heads/agent/bot/1-fix",
            true
        ));
        assert!(ref_write_admitted(
            prefix,
            "refs/heads/agent/bot/a/b",
            false
        ));
        for outside in [
            "refs/heads/agent/bot",
            "refs/heads/agent/bot/",
            "refs/heads/agent/bot-two/x",
            "refs/heads/agent/botx/1",
            "refs/heads/main",
            "refs/tags/agent/bot/v1",
            "refs/heads/Agent/bot/1",
        ] {
            assert!(!ref_write_admitted(prefix, outside, false), "{outside}");
        }

        let exact = "refs/heads/agent/bot/7-iterate";
        assert!(ref_write_admitted(exact, exact, false));
        assert!(
            !ref_write_admitted(exact, exact, true),
            "an iteration may move its branch, not delete it"
        );
        assert!(!ref_write_admitted(
            exact,
            "refs/heads/agent/bot/8-other",
            false
        ));
        assert!(!ref_write_admitted(
            exact,
            "refs/heads/agent/bot/7-iterate/x",
            false
        ));
    }

    #[test]
    fn a_push_with_one_ref_outside_its_scope_is_refused_whole() {
        let update = |refname: &str, new_sha: &str| RefUpdate {
            old_sha: "1".repeat(40),
            new_sha: new_sha.to_string(),
            refname: refname.to_string(),
            status: "ok".into(),
            message: String::new(),
        };
        let policy = PushPolicy {
            write_ref_scope: Some("refs/heads/agent/bot/".into()),
            ..PushPolicy::default()
        };
        // A deletion asks the repository which branch `HEAD` names.
        let repo = tempfile::tempdir().unwrap();
        crate::cli_gateway::global_gateway()
            .as_ref()
            .unwrap()
            .run(
                &["init", "--bare", "--initial-branch=main"],
                Some(repo.path()),
            )
            .unwrap()
            .ensure_success()
            .unwrap();

        let mut inside = vec![
            update("refs/heads/agent/bot/1", &"2".repeat(40)),
            update("refs/heads/agent/bot/2", NULL_SHA1),
        ];
        enforce_ref_rules(repo.path(), &mut inside, &policy);
        assert!(
            inside.iter().all(|update| update.status == "ok"),
            "{inside:?}"
        );

        let mut mixed = vec![
            update("refs/heads/agent/bot/1", &"2".repeat(40)),
            update("refs/heads/main", &"2".repeat(40)),
            update("refs/tags/v1", &"2".repeat(40)),
        ];
        enforce_ref_rules(repo.path(), &mut mixed, &policy);
        assert!(
            mixed.iter().all(|update| update.status == "error"),
            "{mixed:?}"
        );
        assert_eq!(write_scope_refused_ref(&mixed[0]), None);
        assert!(
            mixed[0].message.contains("'refs/heads/main'"),
            "the admitted ref names the one that took it down: {}",
            mixed[0].message
        );
        assert_eq!(write_scope_refused_ref(&mixed[1]), Some("refs/heads/main"));
        assert_eq!(write_scope_refused_ref(&mixed[2]), Some("refs/tags/v1"));

        let unscoped = PushPolicy::default();
        let mut plain = vec![update("refs/heads/main", &"2".repeat(40))];
        enforce_ref_rules(repo.path(), &mut plain, &unscoped);
        assert_eq!(plain[0].status, "ok", "no scope, no refusal");
    }

    #[test]
    fn signature_verification_distinguishes_invalid_and_unavailable() {
        assert!(signature_is_cryptographically_valid("G").unwrap());
        assert!(!signature_is_cryptographically_valid("B").unwrap());
        assert!(!signature_is_cryptographically_valid("N").unwrap());
        // With a controlled keyring, E means no registered public key could
        // check this commit, not that the host GPG installation is unknown.
        assert!(!signature_is_cryptographically_valid("E").unwrap());
    }

    #[test]
    fn nonzero_signature_command_output_is_an_operational_error() {
        let repo = tempfile::tempdir().unwrap();
        let gateway = crate::cli_gateway::global_gateway().as_ref().unwrap();
        gateway
            .run(&["init"], Some(repo.path()))
            .unwrap()
            .ensure_success()
            .unwrap();
        let verifier = crate::signatures::SignatureVerifier::new(&[]).unwrap();
        let error = verifier
            .check_commit(repo.path(), "not-a-real-commit", &[])
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("git could not verify commit signature"),
            "non-zero git exit must be an operational verification error: {error:#}"
        );
    }
}

/// The `ng <ref> <message>` line of the per-ref status report is read by anyone
/// who can push. A required-signature check that could not *run* is a server
/// incident, and its detail — the git command line with the absolute repository
/// path, raw `git rev-list` stderr, the `git --version` refusal — belongs in the
/// log, not on that line.
#[cfg(test)]
mod required_signature_message_tests {
    use super::{enforce_signed_commit_policies, RefUpdate, RequiredSignatureError};
    use crate::cli_gateway::GitCliError;
    use crate::test_support::CapturedLogs;
    use std::time::Duration;

    /// A server path shaped like a real deployment, so a leak is unmistakable.
    const SERVER_REPO_PATH: &str = "/srv/plombir-git/repositories/octocat/private-mirror.git";

    /// The exact `GitCliError` a timed-out `git rev-list` produces: the gateway
    /// stores the command line it built, and `build_command_line` puts the
    /// absolute repository path in it.
    fn enumeration_that_timed_out() -> RequiredSignatureError {
        RequiredSignatureError::Enumeration(anyhow::Error::new(GitCliError::Timeout {
            command: format!(
                "-C {SERVER_REPO_PATH} rev-list 1111111111111111111111111111111111111111"
            ),
            timeout: Duration::from_secs(120),
        }))
    }

    #[test]
    fn a_timed_out_enumeration_keeps_the_git_command_line_off_the_status_report() {
        let error = enumeration_that_timed_out();

        // The harness only has teeth if the unsanitized rendering really does
        // carry all three internals.
        let rendered = format!("{error}");
        assert!(rendered.contains("-C "), "{rendered}");
        assert!(rendered.contains(SERVER_REPO_PATH), "{rendered}");
        assert!(rendered.contains("rev-list"), "{rendered}");

        let message = error.receive_pack_message();
        assert!(!message.contains("-C "), "{message}");
        assert!(!message.contains(SERVER_REPO_PATH), "{message}");
        assert!(!message.contains("rev-list"), "{message}");
        assert_eq!(
            message,
            "required-signature check could not run on the server"
        );
    }

    #[test]
    fn an_unavailable_verifier_keeps_the_probe_failure_off_the_status_report() {
        let probe = anyhow::Error::new(GitCliError::NotFound(
            "--version: No such file or directory (os error 2)".to_string(),
        ))
        .context("git command gateway unavailable");
        let error = RequiredSignatureError::Unavailable(format!("{probe:#}"));

        let rendered = format!("{error}");
        assert!(rendered.contains("No such file or directory"), "{rendered}");
        assert!(
            rendered.contains("git command gateway unavailable"),
            "{rendered}"
        );

        let message = error.receive_pack_message();
        assert!(!message.contains("No such file or directory"), "{message}");
        assert!(!message.contains("--version"), "{message}");
        assert_eq!(
            message,
            "required-signature check could not run on the server"
        );
    }

    /// The half the pusher is owed: a commit whose signature was *checked* and
    /// found wanting has to be named, or there is nothing to re-sign.
    #[test]
    fn a_verification_failure_still_names_the_commit_and_nothing_else() {
        let commit = "c0ffee".repeat(6) + "abcd";
        let error = RequiredSignatureError::Verification {
            commit: commit.clone(),
            source: anyhow::anyhow!("-C {SERVER_REPO_PATH} log --format=%G? -1 {commit}: killed"),
        };

        let message = error.receive_pack_message();
        assert!(message.contains(&commit), "{message}");
        assert!(!message.contains(SERVER_REPO_PATH), "{message}");
        assert!(!message.contains("--format"), "{message}");
    }

    /// End to end on the real code path: `git rev-list` refuses an object the
    /// repository does not have, and its stderr must reach the log without
    /// reaching `update.message`.
    #[test]
    fn a_refused_enumeration_reaches_the_log_but_not_the_pusher() {
        let temp = tempfile::tempdir().unwrap();
        let repo_path = temp.path().join("enumeration.git");
        gix::init_bare(&repo_path).unwrap();

        let mut updates = vec![RefUpdate {
            old_sha: "0".repeat(40),
            new_sha: "1".repeat(40),
            refname: "refs/heads/main".into(),
            status: "ok".into(),
            message: String::new(),
        }];

        let rendered = {
            let (logs, _guard) = CapturedLogs::capture();
            enforce_signed_commit_policies(&repo_path, &mut updates, &["refs/heads/main".into()]);
            logs.rendered()
        };

        assert_eq!(updates[0].status, "error");
        let message = &updates[0].message;
        assert_eq!(
            message,
            "required-signature check could not run on the server"
        );
        assert!(!message.contains("fatal"), "{message}");
        assert!(
            !message.contains(&repo_path.display().to_string()),
            "{message}"
        );

        // Diagnostics are not the price of the fix: the same chain the pusher no
        // longer sees is in the log, next to the refname.
        assert!(rendered.contains("refs/heads/main"), "{rendered}");
        assert!(
            rendered.contains("failed to enumerate commits for signature verification"),
            "{rendered}"
        );
        assert!(rendered.contains("bad object"), "{rendered}");
    }
}

#[cfg(test)]
mod wire_tests {
    use super::*;
    use crate::pkt_line::read_pkt_line;
    use std::io::Cursor;
    use tokio::io::BufReader;

    /// `pipelines.ref_name` holds 255 characters on MySQL. A longer ref was
    /// accepted there and never built (card_eccda2fd5010).
    #[test]
    fn a_ref_too_long_to_record_is_not_created() {
        let branch = |bytes: usize| {
            let prefix = "refs/heads/";
            let mut name = "abcdefg/".repeat(bytes / 8);
            name.truncate(bytes - prefix.len());
            // Neither may end in a slash.
            name.pop();
            format!("{prefix}{name}x")
        };
        let (old, new) = ("1".repeat(40), "2".repeat(40));
        let answer = |old: &str, new: &str, refname: String| {
            checked_command(old.to_string(), new.to_string(), refname)
        };

        let longest = branch(255);
        assert_eq!(longest.len(), 255);
        assert_eq!(answer(NULL_SHA1, &new, longest).status, "ok");

        let too_long = branch(256);
        let refused = answer(NULL_SHA1, &new, too_long.clone());
        assert_eq!(refused.status, "error");
        assert!(
            refused.message.contains("at most 255 bytes"),
            "{}",
            refused.message
        );

        // One that is already there can still be pushed to and deleted.
        assert_eq!(answer(&old, &new, too_long.clone()).status, "ok");
        assert_eq!(answer(&old, NULL_SHA1, too_long).status, "ok");
    }

    #[test]
    fn receive_negotiation_refuses_wire_bytes_past_its_ceiling() {
        assert_eq!(checked_receive_negotiation_bytes(2, 2, 4).unwrap(), 4);
        let error = checked_receive_negotiation_bytes(4, 1, 4)
            .expect_err("the first byte above the negotiation ceiling must be refused");

        assert!(error.to_string().contains("byte limit"), "{error:#}");
    }

    #[tokio::test]
    async fn pack_copy_refuses_the_first_chunk_past_its_ceiling() {
        let mut reader = Cursor::new(b"12345".to_vec());
        let mut copied = Vec::new();

        let error = copy_pack_with_limit(&mut reader, &mut copied, 4)
            .await
            .expect_err("the fifth byte must be refused");

        assert!(
            error.to_string().contains("configured 4-byte limit"),
            "{error:#}"
        );
        assert!(
            copied.is_empty(),
            "a chunk crossing the ceiling must not be forwarded partially"
        );
    }

    #[tokio::test]
    async fn pack_copy_accepts_exactly_the_ceiling() {
        let mut reader = Cursor::new(b"1234".to_vec());
        let mut copied = Vec::new();

        assert_eq!(
            copy_pack_with_limit(&mut reader, &mut copied, 4)
                .await
                .unwrap(),
            4
        );
        assert_eq!(copied, b"1234");
    }

    /// Encode one pkt-line (`<4-hex-len><payload>`) for building test streams.
    fn pkt(data: &[u8]) -> Vec<u8> {
        let mut out = format!("{:04x}", data.len() + 4).into_bytes();
        out.extend_from_slice(data);
        out
    }

    #[tokio::test]
    async fn report_status_wraps_unpack_and_per_ref_status_in_sideband() {
        // send_response is the report-status writer. It must emit, as band-1
        // sideband data: `unpack ok`, then one `ok <ref>` / `ng <ref> <msg>`
        // line per update, then an embedded flush.
        let results = vec![
            RefUpdate {
                old_sha: "a".repeat(40),
                new_sha: "b".repeat(40),
                refname: "refs/heads/main".into(),
                status: "ok".into(),
                message: "ok".into(),
            },
            RefUpdate {
                old_sha: "c".repeat(40),
                new_sha: "0".repeat(40),
                refname: "refs/heads/bad".into(),
                status: "error".into(),
                message: "protected".into(),
            },
        ];

        let mut out: Vec<u8> = Vec::new();
        send_response(
            &mut out,
            &results,
            ReportRequest {
                report_status: true,
                side_band_64k: true,
            },
            None,
        )
        .await
        .unwrap();

        // Outer layer: a single sideband band-1 pkt-line carrying the report.
        let mut outer = BufReader::new(Cursor::new(out));
        let band = match read_pkt_line(&mut outer).await.unwrap() {
            PktLine::Data(d) => d,
            other => panic!("expected sideband Data, got {other:?}"),
        };
        assert_eq!(band[0], 1u8, "report-status must ride on sideband band 1");

        // Inner layer: the report-status pkt-lines.
        let mut inner = BufReader::new(Cursor::new(band[1..].to_vec()));
        assert_eq!(
            read_pkt_line(&mut inner).await.unwrap(),
            PktLine::text("unpack ok"),
            "unpack status must come first"
        );
        assert_eq!(
            read_pkt_line(&mut inner).await.unwrap(),
            PktLine::text("ok refs/heads/main")
        );
        assert_eq!(
            read_pkt_line(&mut inner).await.unwrap(),
            PktLine::text("ng refs/heads/bad protected")
        );
        assert!(matches!(
            read_pkt_line(&mut inner).await.unwrap(),
            PktLine::Flush
        ));
    }

    /// card_c5ac69953162: the report goes out in the framing the client asked
    /// for, and not at all when it asked for none. Stock git always asks for
    /// both, which is why the unconditional sideband never showed there.
    #[tokio::test]
    async fn report_status_follows_what_the_client_asked_for() {
        let results = vec![RefUpdate {
            old_sha: "a".repeat(40),
            new_sha: "b".repeat(40),
            refname: "refs/heads/main".into(),
            status: "ok".into(),
            message: "ok".into(),
        }];
        let mut plain_report = pkt(b"unpack ok\n");
        plain_report.extend_from_slice(&pkt(b"ok refs/heads/main\n"));
        plain_report.extend_from_slice(b"0000");

        for (capabilities, expected) in [
            ("report-status", plain_report.clone()),
            ("report-status-v2 quiet agent=x", plain_report),
            ("side-band-64k agent=x", Vec::new()),
            ("", Vec::new()),
        ] {
            let mut out = Vec::new();
            send_response(
                &mut out,
                &results,
                ReportRequest::from_capabilities(capabilities),
                None,
            )
            .await
            .unwrap();
            assert_eq!(out, expected, "capabilities `{capabilities}`");
        }
    }

    /// The capabilities are read off the first command line, where the
    /// client puts them, and decide the report for the whole push.
    #[tokio::test]
    async fn the_first_command_line_decides_the_report() {
        let repo = tempfile::tempdir().unwrap();
        let delete = |name: &str, capabilities: &str| {
            pkt(format!(
                "{} {} refs/heads/{name}{capabilities}\n",
                "c".repeat(40),
                "0".repeat(40)
            )
            .as_bytes())
        };

        for (first, expected) in [
            (
                "\0report-status side-band-64k",
                ReportRequest {
                    report_status: true,
                    side_band_64k: true,
                },
            ),
            (
                "\0report-status",
                ReportRequest {
                    report_status: true,
                    side_band_64k: false,
                },
            ),
            ("", ReportRequest::default()),
        ] {
            let mut stream = delete("one", first);
            stream.extend_from_slice(&delete("two", "\0report-status side-band-64k"));
            stream.extend_from_slice(b"0000");
            let mut reader = BufReader::new(Cursor::new(stream));
            let received = process_push_with_rejections(
                repo.path(),
                &mut reader,
                &PushPolicy::default(),
                &AppliedRefUpdates::new(),
            )
            .await
            .unwrap();
            assert_eq!(received.updates.len(), 2);
            assert_eq!(received.report, expected, "first line `{first:?}`");
        }
    }

    /// card_3741851bba0b: a shallow clone writes one `shallow <oid>` line per
    /// boundary commit ahead of its commands. The capabilities still ride on
    /// the first *command*: reading them off the first pkt-line told the
    /// server a stock client wanted no report, so the refs moved and the
    /// client, waiting for its report, saw the connection drop.
    #[tokio::test]
    async fn shallow_lines_do_not_take_the_place_of_the_first_command() {
        let mut stream = pkt(format!("shallow {}\n", "d".repeat(40)).as_bytes());
        stream.extend_from_slice(&pkt(format!("shallow {}\n", "e".repeat(40)).as_bytes()));
        stream.extend_from_slice(&pkt(format!(
            "{} {} refs/heads/gone\0report-status side-band-64k\n",
            "c".repeat(40),
            NULL_SHA1
        )
        .as_bytes()));
        stream.extend_from_slice(b"0000");
        let commands = read_update_commands(&mut BufReader::new(Cursor::new(stream)))
            .await
            .unwrap();

        assert_eq!(
            commands.report,
            ReportRequest {
                report_status: true,
                side_band_64k: true,
            }
        );
        assert!(commands.shallow);
        assert!(commands.refusal.is_none(), "{:?}", commands.refusal);
        assert_eq!(commands.updates.len(), 1, "a shallow line is no command");
        assert_eq!(commands.updates[0].refname, "refs/heads/gone");
        // A deletion pushed from a shallow clone sends no pack; waiting for
        // one would hold the request until the stream budget ran out.
        assert!(!commands.pack_follows);
    }

    /// A shallow line that names no object id is the pusher's mistake, told in
    /// the report like any other malformed command list.
    #[tokio::test]
    async fn a_malformed_shallow_line_is_refused_in_the_report() {
        let mut stream = pkt(b"shallow not-an-object-id\n");
        stream.extend_from_slice(&pkt(format!(
            "{} {} refs/heads/gone\0report-status\n",
            "c".repeat(40),
            NULL_SHA1
        )
        .as_bytes()));
        stream.extend_from_slice(b"0000");
        let commands = read_update_commands(&mut BufReader::new(Cursor::new(stream)))
            .await
            .unwrap();
        assert_eq!(
            commands.refusal.as_deref(),
            Some("receive-pack shallow line must name an object id")
        );
    }

    /// Only an incomplete ref of a shallow push is renamed; every other
    /// refusal keeps its own reason.
    #[test]
    fn a_shallow_push_names_its_incomplete_refs_as_a_shallow_update() {
        let update = |message: &str| RefUpdate {
            old_sha: NULL_SHA1.into(),
            new_sha: "b".repeat(40),
            refname: "refs/heads/x".into(),
            status: "error".into(),
            message: message.into(),
        };
        let mut updates = vec![update(INCOMPLETE_PUSH), update(SERVER_OWNED_NAMESPACE)];
        name_shallow_updates(&mut updates);
        assert_eq!(updates[0].message, SHALLOW_UPDATE);
        assert_eq!(updates[1].message, SERVER_OWNED_NAMESPACE);
    }

    #[tokio::test]
    async fn process_push_handles_malformed_commands_without_spawning_indexer() {
        // A garbage line (too few fields) is skipped; a deletion of a ref that
        // does not hold the named value is reported as an error. With zero
        // surviving `ok` updates and nothing asking for a pack, no
        // `git index-pack` is spawned — so this stays hermetic and must not
        // panic on the hostile first line.
        let repo = tempfile::tempdir().unwrap();
        gix::init_bare(repo.path()).unwrap();

        let mut stream = Vec::new();
        stream.extend_from_slice(&pkt(b"garbage-line-with-one-field\n"));
        let delete = format!("{} {} refs/heads/gone\n", "c".repeat(40), "0".repeat(40));
        stream.extend_from_slice(&pkt(delete.as_bytes()));
        stream.extend_from_slice(b"0000"); // flush → end of update commands

        let mut reader = BufReader::new(Cursor::new(stream));
        let updates = process_push_with_rejections(
            repo.path(),
            &mut reader,
            &PushPolicy::default(),
            &AppliedRefUpdates::new(),
        )
        .await
        .unwrap()
        .updates;

        assert_eq!(updates.len(), 1, "only the deletion produces an update");
        assert_eq!(updates[0].refname, "refs/heads/gone");
        assert_eq!(updates[0].status, "error");
        assert!(
            updates[0]
                .message
                .contains("failed to delete ref refs/heads/gone"),
            "{}",
            updates[0].message
        );
    }

    #[tokio::test]
    async fn process_push_rejects_every_hostile_refname_before_pack_indexing() {
        let repo = tempfile::tempdir().unwrap();
        let mut stream = Vec::new();
        for refname in ["main^", "@{-1}", "refs/heads/-x", "a..b"] {
            let command = format!("{} {} {refname}\n", NULL_SHA1, "a".repeat(40));
            stream.extend_from_slice(&pkt(command.as_bytes()));
        }
        stream.extend_from_slice(b"0000");

        let mut reader = BufReader::new(Cursor::new(stream));
        let updates = process_push_with_rejections(
            repo.path(),
            &mut reader,
            &PushPolicy::default(),
            &AppliedRefUpdates::new(),
        )
        .await
        .unwrap()
        .updates;

        assert_eq!(updates.len(), 4);
        for update in updates {
            assert_eq!(update.status, "error", "{} was accepted", update.refname);
            assert!(
                update.message.contains("refname") || update.message.contains("branch name"),
                "unexpected rejection for {}: {}",
                update.refname,
                update.message
            );
        }
    }

    #[tokio::test]
    async fn process_push_refuses_to_rewrite_non_utf8_ref_bytes() {
        let repo = tempfile::tempdir().unwrap();
        let mut command = format!("{} {} refs/heads/", NULL_SHA1, "a".repeat(40)).into_bytes();
        command.extend_from_slice(&[0xff, b'\n']);

        let mut stream = pkt(&command);
        stream.extend_from_slice(b"0000");
        let mut reader = BufReader::new(Cursor::new(stream));

        // The pusher's mistake, not a failure of ours: refused in the report
        // the client reads, never an `Err` the transport answers with a 5xx
        // (card_9e8736a9de16).
        let received = process_push_with_rejections(
            repo.path(),
            &mut reader,
            &PushPolicy::default(),
            &AppliedRefUpdates::new(),
        )
        .await
        .expect("a non-UTF-8 command is refused, not failed");
        assert_eq!(
            received.refusal.as_deref(),
            Some("receive-pack update command must be valid UTF-8")
        );
        assert!(received.updates.is_empty(), "{:?}", received.updates);
    }

    #[tokio::test]
    async fn process_push_refuses_a_non_hex_header() {
        // A malformed pkt-line header in the command stream is the client's
        // framing error: refused in the report, never a panic (CWE-755) and
        // never a server failure (card_9e8736a9de16).
        let repo = tempfile::tempdir().unwrap();
        let mut reader = BufReader::new(Cursor::new(Vec::from(b"zzzz".as_slice())));
        let received = process_push_with_rejections(
            repo.path(),
            &mut reader,
            &PushPolicy::default(),
            &AppliedRefUpdates::new(),
        )
        .await
        .expect("a framing error is refused, not failed");
        let refusal = received.refusal.expect("the request must be refused");
        assert!(refusal.starts_with("protocol error: "), "{refusal}");
    }

    /// The transport's own failure stays an `Err`: a read that breaks under
    /// us is no refusal the client earned.
    #[tokio::test]
    async fn a_broken_transport_is_still_an_error() {
        struct Broken;
        impl tokio::io::AsyncRead for Broken {
            fn poll_read(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                _: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Ready(Err(std::io::Error::other("reset")))
            }
        }
        let repo = tempfile::tempdir().unwrap();
        let mut reader = BufReader::new(Broken);
        let result = process_push_with_rejections(
            repo.path(),
            &mut reader,
            &PushPolicy::default(),
            &AppliedRefUpdates::new(),
        )
        .await;
        assert!(result.is_err(), "{result:?}");
    }

    /// card_9e8736a9de16: every whole-request refusal reaches the client in
    /// the report it asked for, after the rest of its request was read — and
    /// the refs read before the refusal are reported failed with the reason.
    #[tokio::test]
    async fn a_refused_request_is_answered_in_the_report_the_client_asked_for() {
        let repo = tempfile::tempdir().unwrap();
        let first = format!(
            "{} {} refs/heads/ok\0report-status agent=git/2.43\n",
            NULL_SHA1,
            "a".repeat(40)
        );
        let mut bad = format!("{} {} refs/heads/", NULL_SHA1, "b".repeat(40)).into_bytes();
        bad.extend_from_slice(&[0xff, b'\n']);
        let mut request = pkt(first.as_bytes());
        request.extend_from_slice(&pkt(&bad));
        // A command after the refused one, which must be read past.
        request.extend_from_slice(&pkt(format!(
            "{} {} refs/heads/later\n",
            NULL_SHA1,
            "c".repeat(40)
        )
        .as_bytes()));
        request.extend_from_slice(b"0000");
        request.extend_from_slice(b"PACK-bytes-the-server-reads-past");

        let mut response = Vec::new();
        let outcome = handle_receive_pack_http_with_rejections(
            repo.path(),
            Cursor::new(request),
            &mut response,
            PushPolicy::default(),
            &AppliedRefUpdates::new(),
        )
        .await
        .expect("a refusal is a delivered response");
        outcome
            .report_status
            .expect("the report reached the client");

        let mut expected = pkt(b"unpack receive-pack update command must be valid UTF-8\n");
        expected.extend_from_slice(&pkt(
            b"ng refs/heads/ok receive-pack update command must be valid UTF-8\n",
        ));
        expected.extend_from_slice(b"0000");
        assert_eq!(
            String::from_utf8_lossy(&response),
            String::from_utf8_lossy(&expected)
        );
        assert!(outcome
            .ref_updates
            .iter()
            .all(|update| update.status == "error"));
    }

    /// A client that asked for no report still hears why: an `ERR` packet.
    #[tokio::test]
    async fn a_refusal_without_a_report_goes_out_as_an_err_packet() {
        let mut out = Vec::new();
        send_response(
            &mut out,
            &[],
            ReportRequest::default(),
            Some("receive-pack update command must be valid UTF-8"),
        )
        .await
        .unwrap();
        assert_eq!(
            out,
            pkt(b"ERR receive-pack update command must be valid UTF-8\n")
        );
    }

    /// The entry ceiling is a refusal too, and the commands past it are read,
    /// not retained.
    #[tokio::test]
    async fn the_entry_ceiling_is_a_refusal() {
        let repo = tempfile::tempdir().unwrap();
        let mut stream = Vec::new();
        for index in 0..=crate::protocol::MAX_NEGOTIATION_ENTRIES {
            let line = if index == 0 {
                format!(
                    "{} {} refs/heads/b{index}\0report-status\n",
                    "c".repeat(40),
                    NULL_SHA1
                )
            } else {
                format!("{} {} refs/heads/b{index}\n", "c".repeat(40), NULL_SHA1)
            };
            stream.extend_from_slice(&pkt(line.as_bytes()));
        }
        stream.extend_from_slice(b"0000");
        let mut reader = BufReader::new(Cursor::new(stream));
        let received = process_push_with_rejections(
            repo.path(),
            &mut reader,
            &PushPolicy::default(),
            &AppliedRefUpdates::new(),
        )
        .await
        .expect("the ceiling is refused, not failed");
        let refusal = received.refusal.expect("the request must be refused");
        assert!(refusal.contains("-entry limit"), "{refusal}");
        assert_eq!(
            received.updates.len(),
            crate::protocol::MAX_NEGOTIATION_ENTRIES
        );
    }
}

/// Parity + interrupt tests for the native (`gix_pack`) receive-pack indexer.
///
/// All git subprocesses go through the sanctioned `GitCommandGateway` so the
/// raw-git-invocation guard in `cli_gateway.rs` stays green.
#[cfg(test)]
mod native_index_pack_tests {
    use super::*;
    use std::io::Cursor;
    use std::path::Path;
    use tokio::io::{AsyncWriteExt, BufReader};

    fn gw() -> &'static crate::cli_gateway::GitCommandGateway {
        crate::cli_gateway::global_gateway().as_ref().unwrap()
    }

    /// Run a git command (cwd = `dir` via `-C`), assert success, return trimmed stdout.
    fn git_ok(args: &[&str], dir: &Path) -> String {
        let out = gw().run(args, Some(dir)).unwrap();
        assert!(
            out.success(),
            "git {args:?} failed: {}",
            out.stderr_str().trim()
        );
        out.stdout_str().trim().to_owned()
    }

    /// Run a git command feeding `input` to stdin (cwd = `dir`), return raw stdout bytes.
    async fn git_stdin(args: &[&str], dir: &Path, input: &[u8]) -> (bool, Vec<u8>) {
        let mut child = gw().spawn_async(args, Some(dir)).await.unwrap();
        {
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(input).await.unwrap();
            stdin.shutdown().await.unwrap();
        }
        let out = child.wait_with_output().await.unwrap();
        (out.status.success(), out.stdout)
    }

    /// Sorted list of every object id physically present in `dir` (across all packs + loose).
    fn all_object_ids(dir: &Path) -> Vec<String> {
        let mut ids: Vec<String> = git_ok(
            &[
                "cat-file",
                "--batch-all-objects",
                "--batch-check=%(objectname)",
            ],
            dir,
        )
        .lines()
        .map(str::to_owned)
        .collect();
        ids.sort();
        ids
    }

    fn seed_repo(work: &Path) {
        git_ok(&["init", "-q", "-b", "main"], work);
        git_ok(&["config", "user.name", "T"], work);
        git_ok(&["config", "user.email", "t@example.invalid"], work);
        git_ok(&["config", "commit.gpgsign", "false"], work);
    }

    /// Core acceptance test: pushing a **real thin pack** through the native
    /// `write_to_directory` path yields the identical object set + working ref
    /// as `git index-pack --fix-thin`, and the thin-pack base lookup is proven
    /// load-bearing (indexing into a repo lacking the base fails).
    #[tokio::test]
    async fn native_index_pack_thin_parity_with_git_fix_thin() {
        if crate::cli_gateway::global_gateway().is_err() {
            eprintln!("skipping native_index_pack parity: git not available");
            return;
        }

        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        seed_repo(&work);

        // Commit A: a sizable file so a later 1-line edit deltifies (→ thin pack).
        let base: String = (0..2000).map(|i| format!("line {i}\n")).collect();
        std::fs::write(work.join("data.txt"), &base).unwrap();
        git_ok(&["add", "."], &work);
        git_ok(&["commit", "-q", "-m", "A"], &work);
        let a = git_ok(&["rev-parse", "HEAD"], &work);

        // Three bare targets seeded with EXACTLY A (objects + refs/heads/main → A),
        // cloned before B exists so their object store has only A's objects.
        let work_s = work.to_str().unwrap();
        let t_git = tmp.path().join("t_git.git");
        let t_native = tmp.path().join("t_native.git");
        for dst in [&t_git, &t_native] {
            git_ok(
                &["clone", "-q", "--bare", work_s, dst.to_str().unwrap()],
                tmp.path(),
            );
        }
        // A fresh empty bare repo (NO base objects) to prove the pack is thin.
        let t_empty = tmp.path().join("t_empty.git");
        git_ok(
            &["init", "-q", "--bare", t_empty.to_str().unwrap()],
            tmp.path(),
        );

        // Commit B: small edit → its blob deltifies against A's blob (external base).
        let edited = format!("{base}appended tail line\n");
        std::fs::write(work.join("data.txt"), &edited).unwrap();
        git_ok(&["add", "."], &work);
        git_ok(&["commit", "-q", "-m", "B"], &work);
        let b = git_ok(&["rev-parse", "HEAD"], &work);

        // Build the thin pack: objects in B but not A, deltas against A (not in pack).
        let revs = format!("^{a}\n{b}\n");
        let (ok, thin) = git_stdin(
            &["pack-objects", "--thin", "--revs", "--stdout"],
            &work,
            revs.as_bytes(),
        )
        .await;
        assert!(ok, "pack-objects failed");
        assert!(
            thin.windows(4).any(|w| w == b"PACK"),
            "expected a PACK stream"
        );

        // Path 1 — git index-pack --fix-thin into quarantine, then publish.
        let git_incoming = IncomingObjects::new(&t_git).unwrap();
        let mut git_reader = BufReader::new(Cursor::new(thin.clone()));
        index_pack_via_git(&t_git, &mut git_reader, &git_incoming)
            .await
            .expect("git index-pack --fix-thin failed in quarantine");
        git_incoming.promote().unwrap();

        // Path 2 — native indexer into t_native.
        let mut reader = BufReader::new(Cursor::new(thin.clone()));
        let native_incoming = IncomingObjects::new(&t_native).unwrap();
        index_pack_native(&t_native, &mut reader, &native_incoming)
            .await
            .expect("native index-pack should succeed against a repo holding the base");
        native_incoming.promote().unwrap();

        // Thin-ness proof: same pack into a repo WITHOUT the base must fail — the
        // thin lookup cannot resolve the external delta base. This deterministically
        // proves both (a) the pack is genuinely thin and (b) our lookup is load-bearing.
        let mut reader_empty = BufReader::new(Cursor::new(thin.clone()));
        let empty_incoming = IncomingObjects::new(&t_empty).unwrap();
        let empty_res = index_pack_native(&t_empty, &mut reader_empty, &empty_incoming).await;
        assert!(
            empty_res.is_err(),
            "indexing a thin pack without its base must fail; pack was not thin"
        );

        // Publish the ref in both real targets, then assert parity.
        for dst in [&t_git, &t_native] {
            git_ok(&["update-ref", "refs/heads/main", &b], dst);
            assert!(
                gw().run(&["cat-file", "-e", &b], Some(dst))
                    .unwrap()
                    .success(),
                "B unreachable in {}",
                dst.display()
            );
            assert!(
                gw().run(&["fsck", "--strict"], Some(dst))
                    .unwrap()
                    .success(),
                "fsck failed in {}",
                dst.display()
            );
        }

        let git_objs = all_object_ids(&t_git);
        let native_objs = all_object_ids(&t_native);
        assert_eq!(
            native_objs, git_objs,
            "native path produced a different object set than git index-pack --fix-thin"
        );
        assert!(git_objs.contains(&b), "B commit object must be present");
        assert!(
            git_objs.len() > all_object_ids(&t_empty).len(),
            "targets must hold more than the empty repo"
        );
    }

    /// A pre-set interrupt flag aborts the unpack promptly instead of indexing —
    /// the mechanism the wall-clock/idle watchdog uses to cancel a runaway push.
    #[tokio::test]
    async fn native_index_pack_respects_preset_interrupt() {
        if crate::cli_gateway::global_gateway().is_err() {
            eprintln!("skipping native_index_pack interrupt: git not available");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        seed_repo(&work);
        std::fs::write(work.join("f.txt"), "hello\n").unwrap();
        git_ok(&["add", "."], &work);
        git_ok(&["commit", "-q", "-m", "c"], &work);
        let head = git_ok(&["rev-parse", "HEAD"], &work);

        // A full (non-thin) pack of HEAD.
        let (ok, pack) = git_stdin(
            &["pack-objects", "--revs", "--stdout"],
            &work,
            format!("{head}\n").as_bytes(),
        )
        .await;
        assert!(ok, "pack-objects failed");

        let target = tmp.path().join("t.git");
        git_ok(
            &["init", "-q", "--bare", target.to_str().unwrap()],
            tmp.path(),
        );

        // Drive write_to_directory directly with an already-tripped interrupt.
        let repo_path = target.clone();
        let interrupt = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let res = tokio::task::spawn_blocking(move || -> Result<()> {
            let repo = gix::open(&repo_path)?;
            let pack_dir = repo_path.join("objects").join("pack");
            std::fs::create_dir_all(&pack_dir)?;
            let mut cursor = Cursor::new(pack);
            let mut progress = gix::progress::Discard;
            let outcome = gix::odb::pack::Bundle::write_to_directory(
                &mut cursor,
                Some(pack_dir.as_path()),
                &mut progress,
                &interrupt,
                Some(&repo),
                repo.object_hash(),
                Default::default(),
            );
            if interrupt.load(std::sync::atomic::Ordering::Relaxed) {
                bail!("interrupted");
            }
            outcome.map(|_| ()).map_err(Into::into)
        })
        .await
        .unwrap();
        assert!(res.is_err(), "a pre-set interrupt must abort the unpack");
    }
}

/// Per-ref policy a push is held to before any ref moves: the server's own
/// namespaces (card_e62ac71c4768) and the LFS locks other people hold
/// (card_4a40b70a6796). Real repositories and a real `git`, because both
/// checks are about what a client can make the server write.
#[cfg(test)]
mod push_policy_tests {
    use std::io::Cursor;
    use std::path::Path;

    use tokio::io::BufReader;

    use super::{
        index_pack_native, process_push_with_rejections, AppliedRefUpdates, ForeignLock,
        IncomingObjects, PushPolicy, RefUpdate, LFS_LOCK_CHECK_UNAVAILABLE, NULL_SHA1,
        SERVER_OWNED_NAMESPACE,
    };

    /// See `landed_push_tests::EMPTY_PACK_CHECKSUM`: the objects every fixture
    /// below names are already in the repository, so the pack carries none.
    const EMPTY_PACK_CHECKSUM: &str = "029d08823bd8a8eab510ad6ac75c823cfd3ed31e";

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = crate::cli_gateway::global_gateway()
            .as_ref()
            .expect("git gateway")
            .run_with_env(
                args,
                Some(dir),
                &[
                    ("GIT_AUTHOR_NAME", "fixture"),
                    ("GIT_AUTHOR_EMAIL", "fixture@example.invalid"),
                    ("GIT_COMMITTER_NAME", "fixture"),
                    ("GIT_COMMITTER_EMAIL", "fixture@example.invalid"),
                ],
            )
            .expect("run git");
        assert!(
            output.success(),
            "git {args:?} failed: {}",
            output.stderr_str()
        );
        output.stdout_str().trim().to_string()
    }

    fn commit(work: &Path, file: &str, contents: &str) -> String {
        std::fs::write(work.join(file), contents).unwrap();
        git(work, &["add", file]);
        git(work, &["commit", "-q", "-m", file]);
        git(work, &["rev-parse", "HEAD"])
    }

    /// The served repository the way a push finds it: `main` at `base`, and
    /// whatever else the test hands over present as objects under no branch —
    /// exactly what `index-pack` leaves behind before the refs move.
    struct Served {
        _dir: tempfile::TempDir,
        bare: std::path::PathBuf,
        work: std::path::PathBuf,
        base: String,
    }

    impl Served {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let bare = dir.path().join("served.git");
            let work = dir.path().join("work");
            std::fs::create_dir_all(&work).unwrap();
            git(dir.path(), &["init", "-q", "--bare", "served.git"]);
            git(&work, &["init", "-q", "-b", "main"]);
            let base = commit(&work, "readme.txt", "base\n");
            git(&work, &["push", "-q", &bare.to_string_lossy(), "main"]);
            Self {
                _dir: dir,
                bare,
                work,
                base,
            }
        }

        /// Hand `sha`'s objects to the served repository without a branch or
        /// tag reaching it.
        fn deliver_objects(&self, sha: &str) {
            let scratch = format!("{sha}:refs/fixture/delivered");
            git(
                &self.work,
                &["push", "-q", &self.bare.to_string_lossy(), &scratch],
            );
            git(&self.bare, &["update-ref", "-d", "refs/fixture/delivered"]);
        }

        /// Publish `sha` as `branch` in the served repository.
        fn publish(&self, sha: &str, branch: &str) {
            let refspec = format!("{sha}:refs/heads/{branch}");
            git(
                &self.work,
                &["push", "-q", &self.bare.to_string_lossy(), &refspec],
            );
        }
    }

    fn pkt(data: &[u8]) -> Vec<u8> {
        let mut out = format!("{:04x}", data.len() + 4).into_bytes();
        out.extend_from_slice(data);
        out
    }

    /// A wire push of `commands` (`old new refname`) followed by an empty pack.
    fn push_stream(commands: &[(&str, &str, &str)]) -> Vec<u8> {
        let mut stream = Vec::new();
        for (index, (old, new, refname)) in commands.iter().enumerate() {
            let capabilities = if index == 0 {
                "\0report-status side-band-64k"
            } else {
                ""
            };
            stream.extend_from_slice(&pkt(
                format!("{old} {new} {refname}{capabilities}\n").as_bytes()
            ));
        }
        stream.extend_from_slice(b"0000");
        stream.extend_from_slice(b"PACK");
        stream.extend_from_slice(&2u32.to_be_bytes());
        stream.extend_from_slice(&0u32.to_be_bytes());
        stream.extend_from_slice(
            gix::ObjectId::from_hex(EMPTY_PACK_CHECKSUM.as_bytes())
                .unwrap()
                .as_slice(),
        );
        stream
    }

    fn pack_from(work: &Path) -> Vec<u8> {
        let output = crate::cli_gateway::global_gateway()
            .as_ref()
            .unwrap()
            .run(&["pack-objects", "--all", "--stdout"], Some(work))
            .unwrap();
        output.ensure_success().unwrap();
        output.stdout
    }

    async fn push_real_pack(
        repo: &Path,
        old: &str,
        new: &str,
        pack: &[u8],
        policy: &PushPolicy,
    ) -> Vec<RefUpdate> {
        try_push(repo, old, new, pack, policy).await.unwrap()
    }

    async fn try_push(
        repo: &Path,
        old: &str,
        new: &str,
        pack: &[u8],
        policy: &PushPolicy,
    ) -> anyhow::Result<Vec<RefUpdate>> {
        let command = format!("{old} {new} refs/heads/main\0report-status\n");
        let mut request = pkt(command.as_bytes());
        request.extend_from_slice(b"0000");
        request.extend_from_slice(pack);
        let mut reader = BufReader::new(Cursor::new(request));
        let applied = AppliedRefUpdates::new();
        let pushed = process_push_with_rejections(repo, &mut reader, policy, &applied).await?;
        Ok(pushed.updates)
    }

    /// Push options are not offered, and lines sent as if they were stand where
    /// the pack begins: the push is refused, not read as something else.
    #[tokio::test]
    async fn push_options_are_not_offered_and_not_taken() {
        let offered = super::CAPABILITIES;
        assert!(!offered.contains("push-options"), "{offered}");

        let served = Served::new();
        let next = commit(&served.work, "next.txt", "next\n");
        let pack = pack_from(&served.work);
        let mut with_options = pkt(b"ci.skip\n");
        with_options.extend_from_slice(b"0000");
        with_options.extend_from_slice(&pack);
        let policy = PushPolicy::default();
        let refused = try_push(&served.bare, &served.base, &next, &with_options, &policy).await;
        assert!(refused.is_err(), "{refused:?}");
        assert_eq!(branch(&served.bare, "main"), Some(served.base.clone()));

        let taken = push_real_pack(&served.bare, &served.base, &next, &pack, &policy).await;
        assert_eq!(outcome(&taken, "refs/heads/main").status, "ok");
    }

    /// Git ends without reading the rest of the pack when it cannot store it, on a full
    /// disk for one. What it says is the reason, not that its stdin is closed.
    #[tokio::test]
    async fn a_git_that_gives_up_in_the_middle_of_a_pack_is_heard_out() {
        let served = Served::new();
        let mut state = 1_u64;
        let noise: String = std::iter::repeat_with(|| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            format!("{state:016x}")
        })
        .take(1 << 16)
        .collect();
        commit(&served.work, "noise.txt", &noise);
        let pack = pack_from(&served.work);
        assert!(pack.len() > 1 << 18, "more than a pipe holds");

        let incoming = IncomingObjects::new(&served.bare).unwrap();
        let packs = Path::new(&incoming.objects).join("pack");
        std::fs::remove_dir(&packs).ok();
        std::fs::write(&packs, "").unwrap();
        let mut reader = BufReader::new(Cursor::new(pack));
        let failed = super::index_pack_via_git(&served.bare, &mut reader, &incoming).await;
        let said = format!("{:#}", failed.unwrap_err());
        assert!(said.contains("Not a directory"), "{said}");
    }

    #[tokio::test]
    async fn refused_pack_is_not_visible_but_an_accepted_pack_is() {
        let served = Served::new();
        let next = commit(&served.work, "next.txt", "not signed\n");
        let pack = pack_from(&served.work);
        let signed_only = PushPolicy {
            require_signed_refs: vec!["refs/heads/main".to_string()],
            ..PushPolicy::default()
        };
        let refused = push_real_pack(&served.bare, &served.base, &next, &pack, &signed_only).await;
        assert_eq!(outcome(&refused, "refs/heads/main").status, "error");
        assert_eq!(branch(&served.bare, "main"), Some(served.base.clone()));
        let lookup = crate::cli_gateway::global_gateway()
            .as_ref()
            .unwrap()
            .run(&["cat-file", "-e", &next], Some(&served.bare))
            .unwrap();
        assert!(!lookup.success(), "refused pack leaked into object store");

        let lock_refused = push_real_pack(
            &served.bare,
            &served.base,
            &next,
            &pack,
            &alice_holds("next.txt"),
        )
        .await;
        assert_eq!(outcome(&lock_refused, "refs/heads/main").status, "error");
        let lookup = crate::cli_gateway::global_gateway()
            .as_ref()
            .unwrap()
            .run(&["cat-file", "-e", &next], Some(&served.bare))
            .unwrap();
        assert!(
            !lookup.success(),
            "LFS-refused pack leaked into object store"
        );

        let accepted = push_real_pack(
            &served.bare,
            &served.base,
            &next,
            &pack,
            &PushPolicy::default(),
        )
        .await;
        assert_eq!(outcome(&accepted, "refs/heads/main").status, "ok");
        assert_eq!(branch(&served.bare, "main"), Some(next));
        assert!(std::fs::read_dir(served.bare.join("objects/pack"))
            .unwrap()
            .any(|entry| entry
                .unwrap()
                .path()
                .extension()
                .is_some_and(|ext| ext == "pack")));
    }

    #[tokio::test]
    async fn a_hundred_pushes_are_consolidated_by_auto_gc() {
        let served = Served::new();
        let mut old = served.base.clone();
        for number in 0..100 {
            let new = commit(&served.work, "counter.txt", &format!("{number}\n"));
            let pack = pack_from(&served.work);
            let updates =
                push_real_pack(&served.bare, &old, &new, &pack, &PushPolicy::default()).await;
            assert_eq!(outcome(&updates, "refs/heads/main").status, "ok");
            old = new;
        }
        let count_packs = || {
            std::fs::read_dir(served.bare.join("objects/pack"))
                .unwrap()
                .filter(|entry| {
                    entry
                        .as_ref()
                        .unwrap()
                        .path()
                        .extension()
                        .is_some_and(|ext| ext == "pack")
                })
                .count()
        };
        assert!(count_packs() > 20, "fixture did not create enough packs");
        crate::maintenance::run_auto(&served.bare).unwrap();
        assert!(count_packs() <= 20, "auto-GC left too many packs");
        assert_eq!(branch(&served.bare, "main"), Some(old));
    }

    /// One command on `refname`, then `pack`.
    fn push_of(old: &str, new: &str, refname: &str, pack: &[u8]) -> Vec<u8> {
        let mut request = pkt(format!("{old} {new} {refname}\0report-status\n").as_bytes());
        request.extend_from_slice(b"0000");
        request.extend_from_slice(pack);
        request
    }

    /// What `new` adds to `old`, deltas against objects only `old` has.
    async fn thin_pack(work: &Path, old: &str, new: &str) -> Vec<u8> {
        use tokio::io::AsyncWriteExt;

        let mut child = crate::cli_gateway::global_gateway()
            .as_ref()
            .unwrap()
            .spawn_async(
                &[
                    "pack-objects",
                    "--thin",
                    "--delta-base-offset",
                    "--revs",
                    "--stdout",
                ],
                Some(work),
            )
            .await
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin
            .write_all(format!("{new}\n^{old}\n").as_bytes())
            .await
            .unwrap();
        drop(stdin);
        let output = child.wait_with_output().await.unwrap();
        assert!(output.status.success());
        output.stdout
    }

    /// A push from a client that keeps its side of the stream open and waits
    /// for the report, as JGit does over SSH.
    async fn push_held_open(
        repo: &Path,
        request: Vec<u8>,
        policy: &PushPolicy,
    ) -> anyhow::Result<Vec<RefUpdate>> {
        use tokio::io::AsyncWriteExt;

        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let send = async {
            client.write_all(&request).await.unwrap();
            std::future::pending::<()>().await;
        };
        let applied = AppliedRefUpdates::new();
        let served = async {
            let mut reader = BufReader::new(server);
            process_push_with_rejections(repo, &mut reader, policy, &applied)
                .await
                .map(|push| push.updates)
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::select! {
                outcome = served => outcome,
                () = send => unreachable!("the client never closes its side"),
            }
        })
        .await
        .expect("the push must end with its pack, not with the stream")
    }

    /// card_dde22bd0ba2f: a pack says itself where it ends. The server read on
    /// until the client closed the stream, and a client that waits for the
    /// report first was cut off by the idle watchdog, its branch unmoved.
    #[tokio::test]
    async fn a_push_ends_with_its_pack_while_the_client_holds_the_stream_open() {
        let served = Served::new();
        let policy = PushPolicy::default();
        let lines = |last: &str| {
            let mut text = (0..2000_u32)
                .map(|n| format!("{:08x}\n", n.wrapping_mul(2_654_435_761)))
                .collect::<String>();
            text.push_str(last);
            text
        };

        let whole = commit(&served.work, "big.txt", &lines("one\n"));
        let request = push_of(
            &served.base,
            &whole,
            "refs/heads/main",
            &pack_from(&served.work),
        );
        let updates = push_held_open(&served.bare, request, &policy)
            .await
            .unwrap();
        assert_eq!(updates[0].status, "ok", "{updates:?}");
        assert_eq!(branch(&served.bare, "main"), Some(whole.clone()));

        // A thin pack: its deltas name bases the pack does not carry.
        let delta = commit(&served.work, "big.txt", &lines("two\n"));
        let pack = thin_pack(&served.work, &whole, &delta).await;
        assert!(pack.len() < 2000, "not a delta: {} bytes", pack.len());
        let request = push_of(&whole, &delta, "refs/heads/main", &pack);
        let updates = push_held_open(&served.bare, request, &policy)
            .await
            .unwrap();
        assert_eq!(updates[0].status, "ok", "{updates:?}");
        assert_eq!(branch(&served.bare, "main"), Some(delta.clone()));

        // Nothing accepted needs this pack; it is read past and answered.
        let request = push_of(NULL_SHA1, &delta, "refs/forks/x", &pack_from(&served.work));
        let updates = push_held_open(&served.bare, request, &policy)
            .await
            .unwrap();
        assert_eq!(updates[0].message, SERVER_OWNED_NAMESPACE);

        // What follows the pack is not part of it.
        let next = commit(&served.work, "next.txt", "next\n");
        let mut pack = thin_pack(&served.work, &delta, &next).await;
        pack.extend_from_slice(b"bytes after the pack");
        let request = push_of(&delta, &next, "refs/heads/main", &pack);
        let updates = push_held_open(&served.bare, request, &policy)
            .await
            .unwrap();
        assert_eq!(updates[0].status, "ok", "{updates:?}");
        assert_eq!(branch(&served.bare, "main"), Some(next));
    }

    /// W6C-R2: a few bytes can announce a hundred gigabytes. The push is
    /// answered at the announcement, in words, whether or not anything of it
    /// would have been accepted.
    #[tokio::test]
    async fn a_pack_that_announces_more_than_a_server_unpacks_is_answered_at_once() {
        let served = Served::new();
        let policy = PushPolicy::default();
        let tip = commit(&served.work, "next.txt", "next\n");
        // One blob of 2^37 bytes, and the start of its zlib stream.
        let mut bomb = b"PACK\0\0\0\x02\0\0\0\x01".to_vec();
        bomb.extend_from_slice(&[0xb0, 0x80, 0x80, 0x80, 0x80, 0x20]);
        bomb.extend_from_slice(b"\x78\x01");

        let request = push_of(&served.base, &tip, "refs/heads/main", &bomb);
        let updates = push_held_open(&served.bare, request, &policy)
            .await
            .unwrap();
        assert_eq!(updates[0].status, "error", "{updates:?}");
        assert!(
            updates[0].message.contains("unpacks to more than"),
            "{updates:?}"
        );
        assert_eq!(branch(&served.bare, "main").as_ref(), Some(&served.base));

        let request = push_of(NULL_SHA1, &tip, "refs/forks/x", &bomb);
        let updates = push_held_open(&served.bare, request, &policy)
            .await
            .unwrap();
        assert_eq!(updates[0].message, SERVER_OWNED_NAMESPACE);
    }

    /// `pack` with the checksum a pack ends with.
    fn sealed(mut pack: Vec<u8>) -> Vec<u8> {
        let mut hasher = gix::hash::hasher(gix::hash::Kind::Sha1);
        hasher.update(&pack);
        pack.extend_from_slice(hasher.try_finalize().unwrap().as_slice());
        pack
    }

    /// The unpack budget cannot see what a delta grows into: a dozen bytes make
    /// an object of any size out of a base the repository already has, and the
    /// indexer asked for that much memory before it looked at the rest.
    #[tokio::test]
    async fn a_delta_that_grows_past_the_memory_of_an_object_is_refused_in_words() {
        let served = Served::new();
        let base = git(&served.work, &["rev-parse", "HEAD:readme.txt"]);
        let base = gix::ObjectId::from_hex(base.trim().as_bytes()).unwrap();
        // From the 5 bytes of "base\n" to 2^31, by copying those 5.
        let delta = [0x05, 0x80, 0x80, 0x80, 0x80, 0x08, 0x90, 0x05];
        let checksum = delta.iter().fold((1_u32, 0_u32), |(low, high), byte| {
            let low = (low + u32::from(*byte)) % 65_521;
            (low, (high + low) % 65_521)
        });
        let mut pack = b"PACK\0\0\0\x02\0\0\0\x01\x78".to_vec();
        pack.extend_from_slice(base.as_slice());
        // One stored block of 8 bytes.
        pack.extend_from_slice(b"\x78\x01\x01\x08\x00\xf7\xff");
        pack.extend_from_slice(&delta);
        pack.extend_from_slice(&((checksum.1 << 16) | checksum.0).to_be_bytes());
        let pack = sealed(pack);

        let tip = commit(&served.work, "next.txt", "next\n");
        let request = push_of(&served.base, &tip, "refs/heads/main", &pack);
        let updates = push_held_open(&served.bare, request, &PushPolicy::default())
            .await
            .unwrap();
        assert_eq!(updates[0].status, "error", "{updates:?}");
        assert!(
            updates[0].message.contains("an object of the pack"),
            "{updates:?}"
        );
        assert_eq!(branch(&served.bare, "main").as_ref(), Some(&served.base));

        let incoming = IncomingObjects::new(&served.bare).unwrap();
        let mut reader = BufReader::new(Cursor::new(pack));
        let error = index_pack_native(&served.bare, &mut reader, &incoming)
            .await
            .unwrap_err();
        assert!(
            super::super::client_refusal(&error).is_some(),
            "the native indexer: {error:#}"
        );
    }

    /// A push of a commit the repository already has carries a pack of nothing.
    #[tokio::test]
    async fn a_pack_of_no_objects_is_a_whole_pack() {
        let served = Served::new();
        let pack = sealed(b"PACK\0\0\0\x02\0\0\0\0".to_vec());
        assert_eq!(pack.len(), 32);
        for (refname, message) in [
            ("refs/heads/copy", "ok"),
            ("refs/forks/x", SERVER_OWNED_NAMESPACE),
        ] {
            let request = push_of(NULL_SHA1, &served.base, refname, &pack);
            let updates = push_held_open(&served.bare, request, &PushPolicy::default())
                .await
                .unwrap();
            assert_eq!(updates[0].message, message, "{updates:?}");
        }
        assert_eq!(branch(&served.bare, "copy"), Some(served.base));
    }

    /// A pack that does not hold together moves no ref, whether the client
    /// holds the stream open or hangs up in the middle.
    #[tokio::test]
    async fn a_broken_pack_moves_nothing_and_is_answered_at_once() {
        let served = Served::new();
        let policy = PushPolicy::default();
        let tip = commit(&served.work, "next.txt", "next\n");
        let pack = pack_from(&served.work);
        let count = u32::from_be_bytes(pack[8..12].try_into().unwrap());

        let mut wrong_checksum = pack.clone();
        *wrong_checksum.last_mut().unwrap() ^= 1;
        // The last object and the checksum are then taken for something else.
        let mut fewer_objects = pack.clone();
        fewer_objects[8..12].copy_from_slice(&(count - 1).to_be_bytes());
        // An object of a type no pack has, in a pack that promises billions.
        let mut nonsense = b"PACK\0\0\0\x02\xff\xff\xff\xff".to_vec();
        nonsense.extend_from_slice(&[0_u8; 64]);

        for (what, broken) in [
            ("a wrong checksum", wrong_checksum),
            ("fewer objects than it holds", fewer_objects),
            ("an impossible object", nonsense),
            ("no pack at all", b"not a pack, whatever it says".to_vec()),
        ] {
            let request = push_of(&served.base, &tip, "refs/heads/main", &broken);
            assert!(
                push_held_open(&served.bare, request, &policy)
                    .await
                    .is_err(),
                "{what} was accepted"
            );
            assert_eq!(
                branch(&served.bare, "main").as_ref(),
                Some(&served.base),
                "{what}"
            );
        }

        for length in [11, 12, 40, pack.len() - 20, pack.len() - 1] {
            let request = push_of(&served.base, &tip, "refs/heads/main", &pack[..length]);
            let mut reader = BufReader::new(Cursor::new(request));
            assert!(
                process_push_with_rejections(
                    &served.bare,
                    &mut reader,
                    &policy,
                    &AppliedRefUpdates::new()
                )
                .await
                .is_err(),
                "a pack cut to {length} bytes was accepted"
            );
            assert_eq!(branch(&served.bare, "main").as_ref(), Some(&served.base));
        }
    }

    async fn push(
        repo: &Path,
        commands: &[(&str, &str, &str)],
        policy: &PushPolicy,
    ) -> Vec<RefUpdate> {
        let mut reader = BufReader::new(Cursor::new(push_stream(commands)));
        process_push_with_rejections(repo, &mut reader, policy, &AppliedRefUpdates::new())
            .await
            .expect("the push itself must run to the end")
            .updates
    }

    fn outcome<'a>(updates: &'a [RefUpdate], refname: &str) -> &'a RefUpdate {
        updates
            .iter()
            .find(|update| update.refname == refname)
            .unwrap_or_else(|| panic!("no update for {refname} in {updates:?}"))
    }

    fn branch(repo: &Path, name: &str) -> Option<String> {
        let output = crate::cli_gateway::global_gateway()
            .as_ref()
            .unwrap()
            .run(
                &["rev-parse", "--verify", "-q", &format!("refs/heads/{name}")],
                Some(repo),
            )
            .unwrap();
        output
            .success()
            .then(|| output.stdout_str().trim().to_string())
    }

    fn alice_holds(path: &str) -> PushPolicy {
        PushPolicy {
            foreign_locks: vec![ForeignLock {
                path: path.to_string(),
                owner: "alice".to_string(),
            }],
            ..PushPolicy::default()
        }
    }

    #[tokio::test]
    async fn a_push_into_a_server_namespace_is_refused_ref_by_ref() {
        let served = Served::new();
        let next = commit(&served.work, "next.txt", "next\n");
        served.deliver_objects(&next);

        let updates = push(
            &served.bare,
            &[
                (NULL_SHA1, &next, "refs/merge-queue/1"),
                (NULL_SHA1, &next, "refs/forks/x"),
                (NULL_SHA1, &next, "refs/plombir/pr/1/head"),
                (NULL_SHA1, &next, "refs/pull/7/head"),
                (NULL_SHA1, &next, &format!("refs/replace/{}", served.base)),
                (&served.base, &next, "refs/heads/main"),
            ],
            &PushPolicy::default(),
        )
        .await;

        let replace = format!("refs/replace/{}", served.base);
        for refname in [
            "refs/merge-queue/1",
            "refs/forks/x",
            "refs/plombir/pr/1/head",
            "refs/pull/7/head",
            replace.as_str(),
        ] {
            let update = outcome(&updates, refname);
            assert_eq!(update.status, "error", "{refname} was accepted");
            assert_eq!(update.message, SERVER_OWNED_NAMESPACE);
        }
        assert_eq!(outcome(&updates, "refs/heads/main").status, "ok");
        assert_eq!(branch(&served.bare, "main"), Some(next));
        let written = crate::cli_gateway::global_gateway()
            .as_ref()
            .unwrap()
            .run(
                &[
                    "for-each-ref",
                    "refs/merge-queue/",
                    "refs/forks/",
                    "refs/plombir/",
                    "refs/pull/",
                    "refs/replace/",
                ],
                Some(&served.bare),
            )
            .unwrap();
        assert_eq!(
            written.stdout_str().trim(),
            "",
            "a refused server-namespace ref was written anyway"
        );
    }

    #[tokio::test]
    async fn a_commit_changing_someone_else_s_locked_path_refuses_only_its_own_ref() {
        let served = Served::new();
        let free = commit(&served.work, "free.txt", "anyone may edit this\n");
        let locked = commit(&served.work, "castle.level", "bob's castle\n");
        served.deliver_objects(&locked);

        let updates = push(
            &served.bare,
            &[
                (&served.base, &locked, "refs/heads/main"),
                (NULL_SHA1, &free, "refs/heads/free"),
            ],
            &alice_holds("castle.level"),
        )
        .await;

        let main = outcome(&updates, "refs/heads/main");
        assert_eq!(main.status, "error", "a locked path went through");
        assert_eq!(main.message, "path 'castle.level' is locked by alice");
        assert_eq!(branch(&served.bare, "main"), Some(served.base.clone()));
        assert_eq!(
            outcome(&updates, "refs/heads/free").status,
            "ok",
            "a ref whose commits leave the locked path alone was refused with it"
        );
        assert_eq!(branch(&served.bare, "free"), Some(free));
    }

    #[tokio::test]
    async fn commits_a_branch_already_holds_are_not_the_pusher_s_change() {
        let served = Served::new();
        let locked = commit(&served.work, "castle.level", "alice's castle\n");
        // The lock holder's own work, already on a branch of the repository.
        served.publish(&locked, "alice-castle");

        let updates = push(
            &served.bare,
            &[(&served.base, &locked, "refs/heads/main")],
            &alice_holds("castle.level"),
        )
        .await;

        assert_eq!(
            outcome(&updates, "refs/heads/main").status,
            "ok",
            "moving main onto commits a branch already holds was blamed on the pusher"
        );
    }

    /// Taking `main` into one's own branch brings the holder's work along, and
    /// that is not a change of the person who merges — compared with the first
    /// parent, or with the old tip of the branch, it would look like one.
    #[tokio::test]
    async fn merging_the_lock_holder_s_work_into_another_branch_is_not_refused() {
        let served = Served::new();
        let holders = commit(&served.work, "castle.level", "alice's castle\n");
        served.publish(&holders, "main");
        git(&served.work, &["reset", "-q", "--hard", &served.base]);
        let topic = commit(&served.work, "free.txt", "bob's work\n");
        served.publish(&topic, "topic");
        git(
            &served.work,
            &["merge", "-q", "--no-ff", "-m", "take main", &holders],
        );
        let merged = git(&served.work, &["rev-parse", "HEAD"]);
        served.deliver_objects(&merged);

        let updates = push(
            &served.bare,
            &[(&topic, &merged, "refs/heads/topic")],
            &alice_holds("castle.level"),
        )
        .await;

        let update = outcome(&updates, "refs/heads/topic");
        assert_eq!(update.status, "ok", "{}", update.message);
        assert_eq!(branch(&served.bare, "topic"), Some(merged));
    }

    /// The lock holds an edit made inside a merge commit — one neither parent
    /// carries — and lets a clean merge of already-pushed work through.
    #[tokio::test]
    async fn a_merge_commit_s_own_edit_of_a_locked_path_is_refused() {
        let served = Served::new();
        let side = commit(&served.work, "free.txt", "side\n");
        served.publish(&side, "side");
        git(&served.work, &["reset", "-q", "--hard", &served.base]);
        let other = commit(&served.work, "other.txt", "other\n");
        served.publish(&other, "other");

        git(
            &served.work,
            &["merge", "-q", "--no-ff", "-m", "clean", &side],
        );
        let clean = git(&served.work, &["rev-parse", "HEAD"]);
        git(&served.work, &["reset", "-q", "--hard", &other]);
        git(
            &served.work,
            &["merge", "-q", "--no-ff", "--no-commit", &side],
        );
        std::fs::write(served.work.join("castle.level"), "edited in the merge\n").unwrap();
        git(&served.work, &["add", "castle.level"]);
        git(&served.work, &["commit", "-q", "-m", "evil"]);
        let evil = git(&served.work, &["rev-parse", "HEAD"]);
        served.deliver_objects(&clean);
        served.deliver_objects(&evil);

        let updates = push(
            &served.bare,
            &[
                (&other, &evil, "refs/heads/other"),
                (NULL_SHA1, &clean, "refs/heads/clean"),
            ],
            &alice_holds("castle.level"),
        )
        .await;

        let refused = outcome(&updates, "refs/heads/other");
        assert_eq!(refused.status, "error", "the merge's own edit went through");
        assert_eq!(refused.message, "path 'castle.level' is locked by alice");
        assert_eq!(branch(&served.bare, "other"), Some(other));
        assert_eq!(
            outcome(&updates, "refs/heads/clean").status,
            "ok",
            "a clean merge of work the repository already holds was refused"
        );
    }

    /// Why a new branch at `tip` is refused while alice holds `path`, if it is.
    /// The branch is not written, so the commits stay new for the next question.
    async fn lock_refusal(served: &Served, tip: &str, path: &str) -> Option<String> {
        served.deliver_objects(tip);
        let mut updates = vec![RefUpdate {
            old_sha: NULL_SHA1.to_string(),
            new_sha: tip.to_string(),
            refname: "refs/heads/asked".to_string(),
            status: "ok".to_string(),
            message: String::new(),
        }];
        let locks = alice_holds(path).foreign_locks;
        super::enforce_foreign_lfs_locks(&served.bare, &mut updates, &locks).await;
        let update = updates.remove(0);
        (update.status == "error").then_some(update.message)
    }

    /// card_a4db13fd644c: the check looks only at the way to a locked path, and
    /// every way of changing what is there is still a change.
    #[tokio::test]
    async fn a_locked_path_is_found_however_it_is_changed() {
        const CASTLE: &str = "art/level/castle.level";
        const ODD: &str = "art/[x]*:(glob)?.png";

        let served = Served::new();
        let work = &served.work;
        std::fs::create_dir_all(work.join("art/level")).unwrap();
        for file in [CASTLE, ODD, "art/x.png", "swap"] {
            std::fs::write(work.join(file), format!("{file}\n")).unwrap();
        }
        git(work, &["add", "."]);
        git(work, &["commit", "-q", "-m", "files"]);
        let files = git(work, &["rev-parse", "HEAD"]);
        served.publish(&files, "main");
        let commit_all = |message: &str| {
            git(work, &["add", "-A"]);
            git(work, &["commit", "-q", "-m", message]);
            git(work, &["rev-parse", "HEAD"])
        };
        let start_over = || git(work, &["reset", "-q", "--hard", &files]);

        std::fs::write(work.join(CASTLE), "bob's castle\n").unwrap();
        commit_all("edit");
        git(work, &["revert", "--no-edit", "HEAD"]);
        let edited_and_back = git(work, &["rev-parse", "HEAD"]);
        start_over();
        git(work, &["mv", "art", "drawings"]);
        let directory_moved = commit_all("move the directory");
        start_over();
        std::fs::remove_file(work.join("swap")).unwrap();
        std::fs::create_dir(work.join("swap")).unwrap();
        std::fs::write(work.join("swap/inner"), "x").unwrap();
        let file_to_directory = commit_all("a directory for a file");
        start_over();
        std::fs::remove_dir_all(work.join("art/level")).unwrap();
        std::fs::write(work.join("art/level"), "x").unwrap();
        let directory_to_file = commit_all("a file for a directory");
        start_over();
        git(work, &["update-index", "--chmod=+x", CASTLE]);
        git(work, &["commit", "-q", "-m", "mode"]);
        let mode = git(work, &["rev-parse", "HEAD"]);
        start_over();
        std::fs::write(work.join(ODD), "odd\n").unwrap();
        let odd = commit_all("odd name");

        for (what, tip, path, refused) in [
            ("edited and back", &edited_and_back, CASTLE, true),
            ("directory moved", &directory_moved, CASTLE, true),
            (
                "directory moved in",
                &directory_moved,
                "drawings/level/castle.level",
                true,
            ),
            (
                "name of a moved directory",
                &directory_moved,
                "art/level",
                false,
            ),
            ("directory for a file", &file_to_directory, "swap", true),
            (
                "in the place of a file",
                &file_to_directory,
                "swap/inner",
                true,
            ),
            ("under a file", &file_to_directory, "swap/inner/none", false),
            ("beside it", &file_to_directory, CASTLE, false),
            ("file for a directory", &directory_to_file, CASTLE, true),
            ("the file itself", &directory_to_file, "art/level", true),
            ("mode", &mode, CASTLE, true),
            ("odd name", &odd, ODD, true),
            ("not a pattern", &odd, "art/*", false),
            ("not a pattern for others", &odd, "art/x.png", false),
        ] {
            let expected = refused.then(|| format!("path '{path}' is locked by alice"));
            assert_eq!(lock_refusal(&served, tip, path).await, expected, "{what}");
        }
    }

    /// Out of time is not the same as nothing found: the ref is refused, and
    /// its owner reads what to do about it.
    #[tokio::test]
    async fn a_lock_check_that_runs_out_of_time_refuses_and_says_so() {
        let served = Served::new();
        let free = commit(&served.work, "free.txt", "anyone may edit this\n");
        served.deliver_objects(&free);
        let locks = alice_holds("castle.level").foreign_locks;
        let now = std::time::Instant::now();
        for (until, status) in [(now, "error"), (now + super::locked_paths::MOST_TIME, "ok")] {
            let mut updates = vec![RefUpdate {
                old_sha: served.base.clone(),
                new_sha: free.clone(),
                refname: "refs/heads/main".to_string(),
                status: "ok".to_string(),
                message: String::new(),
            }];
            super::enforce_foreign_lfs_locks_with_env(
                &served.bare,
                &mut updates,
                &locks,
                &[],
                until,
            )
            .await;
            assert_eq!(updates[0].status, status, "{}", updates[0].message);
            if status == "error" {
                assert_eq!(updates[0].message, super::LockCheckTooLong.to_string());
                assert!(updates[0].message.contains("in the time allowed"));
            }
        }
    }

    /// Two entries of one name: a reader that takes one of them may be shown the
    /// harmless one. Git makes no such tree, but a push can bring one.
    #[tokio::test]
    async fn a_tree_that_names_a_locked_path_twice_is_refused() {
        use gix::objs::Write as _;

        let served = Served::new();
        let repo = crate::repository::open(&served.bare).unwrap();
        let old = repo.write_blob("alice's castle\n").unwrap().detach();
        let new = repo.write_blob("bob's castle\n").unwrap().detach();
        let commit_of = |entries: &[(&str, gix::ObjectId)], parent: &str| {
            let mut tree = Vec::new();
            for (name, id) in entries {
                tree.extend_from_slice(format!("100644 {name}\0").as_bytes());
                tree.extend_from_slice(id.as_slice());
            }
            let tree = repo
                .objects
                .write_buf(gix::objs::Kind::Tree, &tree)
                .unwrap();
            let tree = tree.to_string();
            git(
                &served.bare,
                &["commit-tree", &tree, "-p", parent, "-m", "tree"],
            )
        };
        let first = commit_of(&[("castle.level", old)], &served.base);
        git(&served.bare, &["update-ref", "refs/heads/main", &first]);
        let locks = alice_holds("castle.level").foreign_locks;
        for (entries, refused) in [
            (&[("castle.level", old), ("castle.level", new)][..], true),
            (&[("castle.level", new), ("castle.level", old)][..], true),
            (&[("castle.level", old), ("dir/castle", new)][..], true),
            (
                &[("castle.level", old), ("twice", new), ("twice", old)][..],
                false,
            ),
        ] {
            let mut updates = vec![RefUpdate {
                old_sha: first.clone(),
                new_sha: commit_of(entries, &first),
                refname: "refs/heads/main".to_string(),
                status: "ok".to_string(),
                message: String::new(),
            }];
            super::enforce_foreign_lfs_locks(&served.bare, &mut updates, &locks).await;
            let expected = if refused {
                LFS_LOCK_CHECK_UNAVAILABLE
            } else {
                ""
            };
            assert_eq!(updates[0].message, expected, "{entries:?}");
        }
    }

    /// A `refs/replace/<E>` already in the repository — from before such
    /// pushes were refused — must not answer the lock check for `E`: the
    /// branch receives `E`, so `E` is what is read (card_03ed757463d4).
    #[tokio::test]
    async fn a_replacement_in_the_repository_does_not_hide_a_locked_path() {
        let served = Served::new();
        let locked = commit(&served.work, "castle.level", "bob's castle\n");
        git(&served.work, &["reset", "-q", "--hard", &served.base]);
        let decoy = commit(&served.work, "free.txt", "nothing to see\n");
        served.deliver_objects(&locked);
        served.deliver_objects(&decoy);
        git(
            &served.bare,
            &["update-ref", &format!("refs/replace/{locked}"), &decoy],
        );

        // The fixture holds a well-formed replacement; that the check reads
        // past it is what dropping `GIT_NO_REPLACE_OBJECTS` from the gateway
        // turns red.
        assert_eq!(
            git(&served.bare, &["replace", "--list", "--format=long"]),
            format!("{locked} (commit) -> {decoy} (commit)")
        );

        let updates = push(
            &served.bare,
            &[(&served.base, &locked, "refs/heads/main")],
            &alice_holds("castle.level"),
        )
        .await;

        let main = outcome(&updates, "refs/heads/main");
        assert_eq!(main.status, "error", "the replacement hid the locked path");
        assert_eq!(main.message, "path 'castle.level' is locked by alice");
        assert_eq!(branch(&served.bare, "main"), Some(served.base.clone()));
    }

    #[tokio::test]
    async fn a_lock_check_that_cannot_run_refuses_rather_than_admits() {
        let served = Served::new();
        // An object id the repository does not have: `git rev-list` cannot walk
        // from it, which is the check failing, not the pusher. A push can no
        // longer get such a tip this far — the connectivity check refuses it
        // first — so the lock check is driven directly; the push below shows
        // the ghost refused all the same.
        let missing = "b".repeat(40);
        let mut updates = vec![RefUpdate {
            old_sha: NULL_SHA1.to_string(),
            new_sha: missing.clone(),
            refname: "refs/heads/ghost".to_string(),
            status: "ok".to_string(),
            message: String::new(),
        }];
        super::enforce_foreign_lfs_locks(
            &served.bare,
            &mut updates,
            &alice_holds("castle.level").foreign_locks,
        )
        .await;
        assert_eq!(updates[0].status, "error");
        assert_eq!(updates[0].message, LFS_LOCK_CHECK_UNAVAILABLE);

        let updates = push(
            &served.bare,
            &[(NULL_SHA1, &missing, "refs/heads/ghost")],
            &alice_holds("castle.level"),
        )
        .await;
        assert_eq!(outcome(&updates, "refs/heads/ghost").status, "error");
        assert_eq!(branch(&served.bare, "ghost"), None);
    }

    /// Write `contents` as a loose object of `kind` straight into the served
    /// repository — `--literally`, so a commit naming a tree that does not
    /// exist is stored as written.
    fn write_object(repo: &Path, kind: &str, contents: &str) -> String {
        let file = repo.join("fixture-object");
        std::fs::write(&file, contents).unwrap();
        let sha = git(
            repo,
            &[
                "hash-object",
                "-w",
                "--literally",
                "-t",
                kind,
                &file.to_string_lossy(),
            ],
        );
        std::fs::remove_file(file).unwrap();
        sha
    }

    /// card_01e62e2fcdcc: a ref may not land on something the repository
    /// cannot follow to the end — a SHA the pack never carried, a blob on a
    /// branch, a commit whose tree is missing. Each is refused ref by ref, and
    /// the complete update in the same push still lands.
    #[tokio::test]
    async fn a_ref_on_a_missing_wrong_or_incomplete_object_is_refused() {
        let served = Served::new();
        let next = commit(&served.work, "next.txt", "next\n");
        served.deliver_objects(&next);
        let absent = "1234567890123456789012345678901234567890";
        let blob = write_object(&served.bare, "blob", "just bytes\n");
        let hollow = write_object(
            &served.bare,
            "commit",
            "tree 1111111111111111111111111111111111111111\n\
             author a <a@example.invalid> 0 +0000\n\
             committer a <a@example.invalid> 0 +0000\n\nhollow\n",
        );

        let updates = push(
            &served.bare,
            &[
                (NULL_SHA1, absent, "refs/heads/absent"),
                (NULL_SHA1, &blob, "refs/heads/blob"),
                (NULL_SHA1, &hollow, "refs/heads/hollow"),
                (NULL_SHA1, &blob, "refs/tags/blob-tag"),
                (&served.base, &next, "refs/heads/main"),
            ],
            &PushPolicy::default(),
        )
        .await;

        for refname in ["refs/heads/absent", "refs/heads/hollow"] {
            let update = outcome(&updates, refname);
            assert_eq!(update.status, "error", "{refname} was accepted");
            assert_eq!(update.message, super::INCOMPLETE_PUSH, "{refname}");
        }
        let blob_branch = outcome(&updates, "refs/heads/blob");
        assert_eq!(blob_branch.status, "error");
        assert!(
            blob_branch.message.contains("must point at a commit"),
            "{}",
            blob_branch.message
        );
        for name in ["absent", "blob", "hollow"] {
            assert_eq!(branch(&served.bare, name), None, "{name} was written");
        }
        // A tag may name any complete object, and the good branch lands.
        assert_eq!(outcome(&updates, "refs/tags/blob-tag").status, "ok");
        assert_eq!(outcome(&updates, "refs/heads/main").status, "ok");
        assert_eq!(branch(&served.bare, "main"), Some(next));
    }

    /// card_a5c343996db3: a fast-forward-only ref takes an update whose old
    /// value is an ancestor of the new one and refuses a rewrite, with the
    /// rule's message; creating the ref rewrites nothing and is admitted.
    #[tokio::test]
    async fn a_fast_forward_only_ref_refuses_a_rewrite_and_takes_a_fast_forward() {
        let served = Served::new();
        let ahead = commit(&served.work, "ahead.txt", "ahead\n");
        served.deliver_objects(&ahead);
        git(&served.work, &["reset", "-q", "--hard", &served.base]);
        let sideways = commit(&served.work, "sideways.txt", "sideways\n");
        served.deliver_objects(&sideways);
        let policy = PushPolicy {
            fast_forward_only_refs: vec![
                (
                    "refs/heads/main".to_string(),
                    "no rewrites on main".to_string(),
                ),
                (
                    "refs/heads/fresh".to_string(),
                    "no rewrites on fresh".to_string(),
                ),
            ],
            ..PushPolicy::default()
        };

        let fast_forward = push(
            &served.bare,
            &[
                (&served.base, &ahead, "refs/heads/main"),
                (NULL_SHA1, &sideways, "refs/heads/fresh"),
            ],
            &policy,
        )
        .await;
        assert_eq!(outcome(&fast_forward, "refs/heads/main").status, "ok");
        assert_eq!(outcome(&fast_forward, "refs/heads/fresh").status, "ok");
        assert_eq!(branch(&served.bare, "main"), Some(ahead.clone()));

        // `sideways` grew from `base`, not from `ahead`: moving main there
        // drops `ahead` from its history.
        let rewrite = push(
            &served.bare,
            &[(&ahead, &sideways, "refs/heads/main")],
            &policy,
        )
        .await;
        let refused = outcome(&rewrite, "refs/heads/main");
        assert_eq!(refused.status, "error");
        assert_eq!(refused.message, "no rewrites on main");
        assert_eq!(branch(&served.bare, "main"), Some(ahead));
    }

    /// `count` commits beside each other on `parent`, under no ref.
    fn siblings(repo: &Path, parent: &str, count: usize) -> Vec<String> {
        let tree = git(repo, &["rev-parse", &format!("{parent}^{{tree}}")]);
        (0..count)
            .map(|number| {
                let message = format!("{number} on {parent}");
                git(repo, &["commit-tree", &tree, "-p", parent, "-m", &message])
            })
            .collect()
    }

    /// Push `commands` and say what git was started for on the server.
    async fn push_counting(
        repo: &Path,
        commands: &[(String, String, String)],
        policy: &PushPolicy,
    ) -> (Vec<RefUpdate>, Vec<String>) {
        let commands: Vec<(&str, &str, &str)> = commands
            .iter()
            .map(|(old, new, name)| (old.as_str(), new.as_str(), name.as_str()))
            .collect();
        drop(crate::test_support::usage::take_git_commands(repo));
        let updates = push(repo, &commands, policy).await;
        let mut started = crate::test_support::usage::take_git_commands(repo);
        // Housekeeping has its own clock and may fall into any push.
        started.retain(|command| !command.split(' ').any(|word| word == "gc"));
        (updates, started)
    }

    fn assert_all_landed(updates: &[RefUpdate]) {
        for update in updates {
            assert_eq!(
                update.status, "ok",
                "{}: {}",
                update.refname, update.message
            );
        }
    }

    /// card_b66ea260e2d8: git was started once or more for every ref, so 4000
    /// tags took eleven seconds of nothing but starting it. Every check a push
    /// can meet is on here, and none of them may count the refs.
    #[tokio::test]
    async fn the_processes_of_a_push_do_not_grow_with_the_refs_it_moves() {
        let every_rule = PushPolicy {
            fast_forward_only_refs: vec![("refs/heads/*".into(), "no rewrites".into())],
            ..alice_holds("castle.level")
        };
        let signed_only = PushPolicy {
            require_signed_refs: vec!["refs/heads/*".into()],
            ..PushPolicy::default()
        };
        let mut costs = Vec::new();
        for count in [3, 40] {
            let served = Served::new();
            let repo = served.bare.as_path();
            let first = siblings(repo, &served.base, count);
            let name = |kind: &str, number: usize| format!("refs/{kind}/r{number}");

            let tags: Vec<_> = (0..count)
                .map(|at| (NULL_SHA1.into(), first[at].clone(), name("tags", at)))
                .collect();
            let (updates, tagging) = push_counting(repo, &tags, &every_rule).await;
            assert_all_landed(&updates);

            let created: Vec<_> = (0..count)
                .map(|at| (NULL_SHA1.into(), first[at].clone(), name("heads", at)))
                .collect();
            let (updates, creating) = push_counting(repo, &created, &every_rule).await;
            assert_all_landed(&updates);

            let moved: Vec<_> = (0..count)
                .map(|at| {
                    let next = siblings(repo, &first[at], 1).remove(0);
                    (first[at].clone(), next, name("heads", at))
                })
                .collect();
            let (updates, moving) = push_counting(repo, &moved, &every_rule).await;
            assert_all_landed(&updates);

            // One unsigned commit, offered to every branch.
            let unsigned = siblings(repo, &served.base, 1).remove(0);
            let offered: Vec<_> = (0..count)
                .map(|at| (served.base.clone(), unsigned.clone(), name("heads/new", at)))
                .collect();
            let (updates, verifying) = push_counting(repo, &offered, &signed_only).await;
            for update in &updates {
                assert!(
                    update.message.contains(&unsigned),
                    "{}: {}",
                    update.refname,
                    update.message
                );
            }
            costs.push([tagging, creating, moving, verifying]);
        }
        let (few, many) = (&costs[0], &costs[1]);
        for (what, few, many) in [
            ("new tags", &few[0], &many[0]),
            ("new branches", &few[1], &many[1]),
            ("moved branches", &few[2], &many[2]),
            ("unsigned branches", &few[3], &many[3]),
        ] {
            assert_eq!(
                few.len(),
                many.len(),
                "{what}: 3 refs started {few:#?}, 40 started {} processes",
                many.len()
            );
        }
    }

    /// A job of CI starts with a working tree whose `HEAD` names no commit yet. A push
    /// lands meanwhile, and one that is incomplete still does not.
    #[tokio::test]
    async fn a_push_is_checked_while_a_job_of_ci_starts() {
        let served = Served::new();
        let next = commit(&served.work, "next.txt", "next\n");
        served.deliver_objects(&next);
        let hollow = write_object(
            &served.bare,
            "commit",
            "tree 1111111111111111111111111111111111111111\n\
             author a <a@example.invalid> 0 +0000\n\
             committer a <a@example.invalid> 0 +0000\n\nhollow\n",
        );
        let temp = tempfile::tempdir().unwrap();
        crate::test_support::starting_working_tree(&served.bare, temp.path());

        let updates = push(
            &served.bare,
            &[
                (&served.base, &next, "refs/heads/main"),
                (NULL_SHA1, &hollow, "refs/heads/hollow"),
            ],
            &PushPolicy::default(),
        )
        .await;

        let main = outcome(&updates, "refs/heads/main");
        assert_eq!(main.status, "ok", "{}", main.message);
        assert_eq!(branch(&served.bare, "main"), Some(next));
        let hollow = outcome(&updates, "refs/heads/hollow");
        assert_eq!(hollow.message, super::INCOMPLETE_PUSH);
        assert_eq!(branch(&served.bare, "hollow"), None);
    }

    /// The refs that are broken are still told from those that are not, and what
    /// that costs is bounded: a push cannot buy a process with every ref.
    #[tokio::test]
    async fn broken_refs_are_named_among_many_without_asking_for_each() {
        let served = Served::new();
        let repo = served.bare.as_path();
        let hollow = |number: usize| {
            write_object(
                repo,
                "commit",
                &format!(
                    "tree 1111111111111111111111111111111111111111\n\
                     author a <a@example.invalid> 0 +0000\n\
                     committer a <a@example.invalid> 0 +0000\n\nhollow {number}\n"
                ),
            )
        };
        let mut tips = siblings(repo, &served.base, 100);
        tips[17] = hollow(17);
        tips[80] = hollow(80);
        let commands: Vec<_> = tips
            .iter()
            .enumerate()
            .map(|(at, tip)| (NULL_SHA1.into(), tip.clone(), format!("refs/heads/r{at}")))
            .collect();
        let (updates, started) = push_counting(repo, &commands, &PushPolicy::default()).await;
        for (at, update) in updates.iter().enumerate() {
            if at == 17 || at == 80 {
                assert_eq!(update.message, super::INCOMPLETE_PUSH, "r{at}");
            } else {
                assert_eq!(update.status, "ok", "r{at}: {}", update.message);
            }
        }
        assert!(started.len() < 50, "{} processes", started.len());

        // Nothing but broken ones: none lands, and the price has a ceiling.
        let commands: Vec<_> = (100..300)
            .map(|at| (NULL_SHA1.into(), hollow(at), format!("refs/heads/r{at}")))
            .collect();
        let (updates, started) = push_counting(repo, &commands, &PushPolicy::default()).await;
        for update in &updates {
            assert_eq!(update.status, "error", "{} landed", update.refname);
            assert!(
                update.message.contains("incomplete"),
                "{}: {}",
                update.refname,
                update.message
            );
        }
        assert!(started.len() < 100, "{} processes", started.len());
    }

    /// A locked path is told ref by ref in a push of many as in a push of one.
    #[tokio::test]
    async fn a_locked_path_is_found_among_many_refs() {
        let served = Served::new();
        let repo = served.bare.as_path();
        let mut tips = siblings(repo, &served.base, 60);
        let locked = commit(&served.work, "castle.level", "bob's castle\n");
        served.deliver_objects(&locked);
        tips[41] = locked;
        let commands: Vec<_> = tips
            .iter()
            .enumerate()
            .map(|(at, tip)| (NULL_SHA1.into(), tip.clone(), format!("refs/heads/r{at}")))
            .collect();
        let (updates, started) = push_counting(repo, &commands, &alice_holds("castle.level")).await;
        for (at, update) in updates.iter().enumerate() {
            if at == 41 {
                assert_eq!(update.message, "path 'castle.level' is locked by alice");
            } else {
                assert_eq!(update.status, "ok", "r{at}: {}", update.message);
            }
        }
        assert!(started.len() < 30, "{} processes", started.len());
    }

    /// The histories of a push are read together and judged apart. The old value
    /// of one branch lies in the history of another here, and a branch with no
    /// history in common with the rest is among them.
    #[tokio::test]
    async fn every_branch_of_a_push_is_judged_by_its_own_history() {
        let served = Served::new();
        let repo = served.bare.as_path();
        let base = served.base.clone();
        let one = siblings(repo, &base, 1).remove(0);
        let two = siblings(repo, &one, 1).remove(0);
        let three = siblings(repo, &two, 1).remove(0);
        let aside = siblings(repo, &base, 2).remove(1);
        let tree = git(repo, &["rev-parse", &format!("{base}^{{tree}}")]);
        let alone = git(repo, &["commit-tree", &tree, "-m", "another root"]);

        let moves = [
            ("far", &base, &three, true),
            ("near", &two, &three, true),
            ("back", &three, &one, false),
            ("aside", &two, &aside, false),
            ("beside", &base, &aside, true),
            ("alone", &one, &alone, false),
        ];
        for (name, old, ..) in &moves {
            git(repo, &["update-ref", &format!("refs/heads/{name}"), old]);
        }
        let commands: Vec<_> = moves
            .iter()
            .map(|(name, old, new, _)| {
                (
                    old.to_string(),
                    new.to_string(),
                    format!("refs/heads/{name}"),
                )
            })
            .collect();
        let grow_only = PushPolicy {
            fast_forward_only_refs: vec![("refs/heads/*".into(), "no rewrites".into())],
            ..PushPolicy::default()
        };
        let (updates, _) = push_counting(repo, &commands, &grow_only).await;
        for (update, (name, _, _, allowed)) in updates.iter().zip(&moves) {
            if *allowed {
                assert_eq!(update.status, "ok", "{name}: {}", update.message);
            } else {
                assert_eq!(update.message, "no rewrites", "{name}");
            }
        }

        // The same for signatures: going back brings nothing new to sign, going
        // forward brings the commits in between.
        git(repo, &["update-ref", "refs/heads/up", &one]);
        git(repo, &["update-ref", "refs/heads/down", &three]);
        let signed_only = PushPolicy {
            require_signed_refs: vec!["refs/heads/*".into()],
            ..PushPolicy::default()
        };
        let commands = [
            (one.clone(), two.clone(), "refs/heads/up".to_string()),
            (three.clone(), one.clone(), "refs/heads/down".to_string()),
        ];
        let (updates, _) = push_counting(repo, &commands, &signed_only).await;
        let up = outcome(&updates, "refs/heads/up");
        assert_eq!(up.status, "error");
        assert!(up.message.contains(&two), "{}", up.message);
        let down = outcome(&updates, "refs/heads/down");
        assert_eq!(down.status, "ok", "{}", down.message);
    }

    /// A key registered for the committer of the fixtures, and where its private
    /// half is.
    fn signing_key(dir: &Path) -> (crate::signatures::RegisteredSigningKey, String) {
        let private = dir.join("signing-key");
        let ssh_keygen = |args: &[&str], file: &Path| {
            let output = std::process::Command::new("ssh-keygen")
                .args(args)
                .arg(file)
                .output()
                .unwrap();
            assert!(output.status.success(), "ssh-keygen {args:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        ssh_keygen(&["-q", "-t", "ed25519", "-N", "", "-f"], &private);
        let public = private.with_extension("pub");
        let listed = ssh_keygen(&["-lf"], &public);
        let key = crate::signatures::RegisteredSigningKey {
            kind: crate::signatures::SigningKeyKind::Ssh,
            public_key: std::fs::read_to_string(public).unwrap(),
            fingerprint: listed.split_whitespace().nth(1).unwrap().to_string(),
            email: "fixture@example.invalid".into(),
        };
        (key, private.to_string_lossy().into_owned())
    }

    /// `count` commits on `parent`, one on top of the other, signed with `key`.
    fn signed_chain(repo: &Path, parent: &str, count: usize, key: &str) -> Vec<String> {
        let tree = git(repo, &["rev-parse", &format!("{parent}^{{tree}}")]);
        let key = format!("user.signingkey={key}");
        let mut parent = parent.to_string();
        (0..count)
            .map(|number| {
                parent = git(
                    repo,
                    &[
                        "-c",
                        "gpg.format=ssh",
                        "-c",
                        &key,
                        "commit-tree",
                        "-S",
                        &tree,
                        "-p",
                        &parent,
                        "-m",
                        &format!("signed {number}"),
                    ],
                );
                parent.clone()
            })
            .collect()
    }

    /// card_455e0b5ad45b: git was started for every commit of a push, to say of
    /// that one whether its signature is good.
    #[tokio::test]
    async fn the_signatures_of_a_push_are_checked_by_one_git() {
        let served = Served::new();
        let repo = served.bare.as_path();
        let (key, private) = signing_key(&served.work);
        let policy = PushPolicy {
            require_signed_refs: vec!["refs/heads/*".into()],
            signing_keys: vec![key],
            ..PushPolicy::default()
        };
        let checks = |started: &[String]| {
            let is_check = |command: &&String| command.split(' ').any(|word| word == "log");
            started.iter().filter(is_check).count()
        };
        let chain = signed_chain(repo, &served.base, 8, &private);
        let base = served.base.clone();
        let to = |old: &str, new: &str, name: &str| {
            let refname = format!("refs/heads/{name}");
            git(repo, &["update-ref", &refname, old]);
            (old.to_string(), new.to_string(), refname)
        };

        // One branch, and then several that have most of their commits in common.
        let one = [to(&base, &chain[7], "one")];
        let (updates, started) = push_counting(repo, &one, &policy).await;
        assert_all_landed(&updates);
        assert_eq!(checks(&started), 1, "{started:#?}");
        let several = [
            to(&base, &chain[6], "two"),
            to(&chain[1], &chain[5], "three"),
        ];
        let (updates, started) = push_counting(repo, &several, &policy).await;
        assert_all_landed(&updates);
        assert_eq!(checks(&started), 1, "{started:#?}");

        // The commit without a signature is named, wherever it is.
        let unsigned = siblings(repo, &chain[3], 1).remove(0);
        let tip = signed_chain(repo, &unsigned, 3, &private).remove(2);
        let one = [to(&base, &tip, "four")];
        let several = [to(&base, &tip, "five"), to(&base, &chain[2], "six")];
        for commands in [&one[..], &several[..]] {
            let (updates, started) = push_counting(repo, commands, &policy).await;
            assert_eq!(updates[0].status, "error");
            assert!(updates[0].message.contains(&unsigned), "{updates:?}");
            assert_all_landed(&updates[1..]);
            assert_eq!(checks(&started), 1, "{started:#?}");
        }
    }

    /// The commits of a branch under a signature rule are not asked about again when
    /// another such branch begins at them, whatever was committed before the rule.
    #[tokio::test]
    async fn a_new_branch_answers_only_for_what_no_branch_under_the_rule_has() {
        let served = Served::new();
        let repo = served.bare.as_path();
        let (key, private) = signing_key(&served.work);
        let policy = PushPolicy {
            require_signed_refs: vec!["refs/heads/main".into(), "refs/heads/release/*".into()],
            signing_keys: vec![key],
            ..PushPolicy::default()
        };
        let new = |tip: &str, name: &str| {
            (
                NULL_SHA1.to_string(),
                tip.to_string(),
                format!("refs/heads/{name}"),
            )
        };
        // The first commit of the fixtures has no signature, and is on main.
        let chain = signed_chain(repo, &served.base, 3, &private);
        git(repo, &["update-ref", "refs/heads/main", &chain[1]]);

        let one = [new(&chain[1], "release/1")];
        let several = [
            new(&chain[0], "release/2"),
            new(&chain[2], "release/3"),
            (chain[1].clone(), chain[2].clone(), "refs/heads/main".into()),
        ];
        for commands in [&one[..], &several[..]] {
            let (updates, _) = push_counting(repo, commands, &policy).await;
            assert_all_landed(&updates);
        }
    }

    /// What was in the repository before counts only from a branch under the rule. A
    /// commit without a signature stays out of a new branch wherever else it is, and
    /// also when the same push offers it to a branch that is there or to a second new
    /// one.
    #[tokio::test]
    async fn a_new_branch_brings_no_unsigned_commit_from_elsewhere() {
        let served = Served::new();
        let repo = served.bare.as_path();
        let (key, private) = signing_key(&served.work);
        let policy = PushPolicy {
            require_signed_refs: vec!["refs/heads/main".into(), "refs/heads/release/*".into()],
            signing_keys: vec![key],
            ..PushPolicy::default()
        };
        let chain = signed_chain(repo, &served.base, 2, &private);
        git(repo, &["update-ref", "refs/heads/main", &chain[0]]);
        let unsigned = siblings(repo, &chain[0], 1).remove(0);
        let above = signed_chain(repo, &unsigned, 1, &private).remove(0);
        for elsewhere in [
            "refs/heads/feature",
            "refs/heads/releases",
            "refs/tags/release/1",
            "refs/plombir/pr/1/head",
            "refs/merge-queue/1",
        ] {
            git(repo, &["update-ref", elsewhere, &above]);
        }
        let new = |tip: &str, name: &str| {
            (
                NULL_SHA1.to_string(),
                tip.to_string(),
                format!("refs/heads/{name}"),
            )
        };

        let offered_to_main = (
            chain[0].clone(),
            above.clone(),
            "refs/heads/main".to_string(),
        );
        let one = [new(&above, "release/1")];
        let several = [
            new(&unsigned, "release/2"),
            offered_to_main,
            new(&above, "release/3"),
        ];
        for commands in [&one[..], &several[..]] {
            let (updates, _) = push_counting(repo, commands, &policy).await;
            for update in &updates {
                assert_eq!(update.status, "error", "{} landed", update.refname);
                assert!(update.message.contains(&unsigned), "{}", update.message);
            }
        }

        // Once a branch under the rule has the commit, a new one may begin there. One
        // that exists still answers for all it did not have, alone in the push or not.
        git(repo, &["update-ref", "refs/heads/release/old", &above]);
        let moved = (
            chain[0].clone(),
            above.clone(),
            "refs/heads/main".to_string(),
        );
        for commands in [
            &[moved.clone()][..],
            &[new(&above, "release/4"), moved.clone()][..],
        ] {
            let (updates, _) = push_counting(repo, commands, &policy).await;
            for update in &updates {
                let lands = update.refname != "refs/heads/main";
                assert_eq!(update.status == "ok", lands, "{update:?}");
                assert_eq!(update.message.contains(&unsigned), !lands, "{update:?}");
            }
        }
    }

    /// Signatures that were not all checked in time are no good signatures, and the
    /// push is told what to do about it. One that is known to be bad is named still.
    #[tokio::test]
    async fn signatures_that_take_too_long_refuse_the_ref_with_the_reason() {
        let served = Served::new();
        let repo = served.bare.as_path();
        let (key, private) = signing_key(&served.work);
        let chain = signed_chain(repo, &served.base, 3, &private);
        let update = |tip: &str, name: &str| RefUpdate {
            old_sha: served.base.clone(),
            new_sha: tip.to_string(),
            refname: format!("refs/heads/{name}"),
            status: "ok".into(),
            message: String::new(),
        };
        let one = vec![update(&chain[2], "one")];
        let two = vec![update(&chain[2], "one"), update(&chain[0], "two")];
        let rules = ["refs/heads/*".to_string()];
        let keys = [key];
        let start = super::SignatureTime::from_now;
        for (time, reason) in [
            (start(Default::default()), None),
            (
                super::SignatureTime {
                    until: std::time::Instant::now(),
                    is_abandoned: Default::default(),
                },
                Some(super::SIGNATURES_TOO_LONG),
            ),
            // The first answer of git is the last that is waited for.
            (
                start(std::sync::Arc::new(true.into())),
                Some(super::SIGNATURES_TOO_LONG),
            ),
        ] {
            for updates in [&one, &two] {
                let mut updates = updates.clone();
                super::enforce_signed_commit_policies_with_env(
                    repo,
                    &mut updates,
                    &rules,
                    &keys,
                    &[],
                    &time,
                );
                let said = updates[0].message.as_str();
                assert_eq!(said, reason.unwrap_or_default());
                assert_eq!(updates[0].status == "ok", reason.is_none());
            }
        }

        let verdicts = super::Verdicts {
            known: [("good".to_string(), Ok(true)), ("bad".into(), Ok(false))].into(),
            failure: None,
        };
        assert!(verdicts.refuse("bad") && !verdicts.refuse("good") && !verdicts.refuse("late"));
        assert!(verdicts.unknown("good").is_none());
        assert!(matches!(
            verdicts.unknown("late"),
            Some(super::RequiredSignatureError::TooLong)
        ));
    }

    /// An old value the client made up is that ref's trouble only.
    #[tokio::test]
    async fn an_old_value_that_does_not_exist_refuses_only_its_own_ref() {
        let served = Served::new();
        let repo = served.bare.as_path();
        let tips = siblings(repo, &served.base, 2);
        for name in ["a", "b"] {
            git(
                repo,
                &["update-ref", &format!("refs/heads/{name}"), &served.base],
            );
        }
        let updates = push(
            repo,
            &[
                (&served.base, &tips[0], "refs/heads/a"),
                (&"c".repeat(40), &tips[1], "refs/heads/b"),
                (&served.base, &tips[1], "refs/heads/main"),
            ],
            &PushPolicy {
                fast_forward_only_refs: vec![("refs/heads/*".into(), "no rewrites".into())],
                ..PushPolicy::default()
            },
        )
        .await;
        assert_eq!(outcome(&updates, "refs/heads/a").status, "ok");
        assert_eq!(outcome(&updates, "refs/heads/main").status, "ok");
        assert_eq!(
            outcome(&updates, "refs/heads/b").message,
            super::FAST_FORWARD_CHECK_UNAVAILABLE
        );
        assert_eq!(branch(repo, "b"), Some(served.base.clone()));
    }

    /// card_2060696224ff: `git push origin :feature` deletes the branch — with
    /// no pack, because git sends none when every command is a deletion, so
    /// receive-pack must not wait for one.
    #[tokio::test]
    async fn a_delete_only_push_removes_the_branch_without_waiting_for_a_pack() {
        let served = Served::new();
        git(&served.bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        served.publish(&served.base, "feature");

        let (client, server) = tokio::io::duplex(64 * 1024);
        let (server_read, _server_write) = tokio::io::split(server);
        let (_client_read, mut client_write) = tokio::io::split(client);
        let command = format!(
            "{} {NULL_SHA1} refs/heads/feature\0report-status delete-refs\n",
            served.base
        );
        tokio::io::AsyncWriteExt::write_all(&mut client_write, &pkt(command.as_bytes()))
            .await
            .unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut client_write, b"0000")
            .await
            .unwrap();
        // `client_write` stays open: a server that read on for a pack would
        // wait here until the timeout below, as it did on SSH.

        let mut reader = BufReader::new(server_read);
        let received = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            process_push_with_rejections(
                &served.bare,
                &mut reader,
                &PushPolicy::default(),
                &AppliedRefUpdates::new(),
            ),
        )
        .await
        .expect("a delete-only push must not wait for a pack")
        .expect("the push runs to the end");

        assert_eq!(
            outcome(&received.updates, "refs/heads/feature").status,
            "ok"
        );
        assert_eq!(branch(&served.bare, "feature"), None);
        assert_eq!(branch(&served.bare, "main"), Some(served.base.clone()));
        drop(client_write);
    }

    /// The rules let the deletions go, and then `HEAD` moves to one of the branches.
    #[tokio::test]
    async fn a_branch_that_became_the_current_one_is_not_deleted() {
        let served = Served::new();
        git(&served.bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        served.publish(&served.base, "next");
        served.publish(&served.base, "gone");
        let command = |branch: &str| {
            let refname = format!("refs/heads/{branch}");
            super::checked_command(served.base.clone(), NULL_SHA1.to_string(), refname)
        };
        let updates = vec![command("next"), command("gone")];
        let policy = PushPolicy::default();
        let updates = super::enforce_ref_rules_off_worker(&served.bare, updates, &policy).await;
        let updates = updates.unwrap();
        assert!(updates.iter().all(|update| update.status == "ok"));

        let bare = served.bare.clone();
        let publication =
            super::publish_ref_updates_with(bare.clone(), updates, None, None, None, move || {
                git(&bare, &["symbolic-ref", "HEAD", "refs/heads/next"]);
            });
        let updates = publication.await.unwrap();

        let next = outcome(&updates, "refs/heads/next");
        assert_eq!(next.status, "error");
        assert_eq!(next.message, super::CURRENT_BRANCH_DELETION);
        assert_eq!(outcome(&updates, "refs/heads/gone").status, "ok");
        assert_eq!(branch(&served.bare, "next"), Some(served.base.clone()));
        assert_eq!(branch(&served.bare, "gone"), None);
    }

    /// The branch `HEAD` names, a protected branch, and a branch that moved
    /// since the client looked are all refused; nothing else in the push is.
    #[tokio::test]
    async fn deletions_follow_the_same_rules_for_every_pusher() {
        let served = Served::new();
        git(&served.bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        let next = commit(&served.work, "next.txt", "next\n");
        served.publish(&served.base, "release");
        served.publish(&served.base, "stale");
        served.publish(&next, "gone");
        let policy = PushPolicy {
            undeletable_refs: vec![(
                "refs/heads/release".to_string(),
                "protected branch 'release' cannot be deleted".to_string(),
            )],
            ..PushPolicy::default()
        };

        let updates = push(
            &served.bare,
            &[
                (&served.base, NULL_SHA1, "refs/heads/main"),
                (&served.base, NULL_SHA1, "refs/heads/release"),
                (&next, NULL_SHA1, "refs/heads/stale"),
                (&next, NULL_SHA1, "refs/heads/gone"),
                (NULL_SHA1, NULL_SHA1, "refs/heads/nothing"),
            ],
            &policy,
        )
        .await;

        let main = outcome(&updates, "refs/heads/main");
        assert_eq!(main.status, "error");
        assert_eq!(main.message, super::CURRENT_BRANCH_DELETION);
        let release = outcome(&updates, "refs/heads/release");
        assert_eq!(release.status, "error");
        assert_eq!(
            release.message,
            "protected branch 'release' cannot be deleted"
        );
        let stale = outcome(&updates, "refs/heads/stale");
        assert_eq!(stale.status, "error", "{stale:?}");
        assert_eq!(outcome(&updates, "refs/heads/nothing").status, "error");
        assert_eq!(outcome(&updates, "refs/heads/gone").status, "ok");

        assert_eq!(branch(&served.bare, "main"), Some(served.base.clone()));
        assert_eq!(branch(&served.bare, "release"), Some(served.base.clone()));
        assert_eq!(branch(&served.bare, "stale"), Some(served.base.clone()));
        assert_eq!(branch(&served.bare, "gone"), None);
    }

    /// A deletion next to an ordinary update: the pack is read for the update,
    /// and the object checks it runs never judge the deletion.
    #[tokio::test]
    async fn a_deletion_rides_next_to_an_update() {
        let served = Served::new();
        git(&served.bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        let next = commit(&served.work, "next.txt", "next\n");
        served.deliver_objects(&next);
        served.publish(&served.base, "old");
        let policy = PushPolicy {
            fast_forward_only_refs: vec![("refs/heads/*".to_string(), "no rewrite".to_string())],
            require_signed_refs: vec!["refs/heads/old".to_string()],
            ..PushPolicy::default()
        };

        let updates = push(
            &served.bare,
            &[
                (&served.base, &next, "refs/heads/main"),
                (&served.base, NULL_SHA1, "refs/heads/old"),
            ],
            &policy,
        )
        .await;

        assert_eq!(outcome(&updates, "refs/heads/main").status, "ok");
        assert_eq!(
            outcome(&updates, "refs/heads/old").status,
            "ok",
            "{updates:?}"
        );
        assert_eq!(branch(&served.bare, "main"), Some(next));
        assert_eq!(branch(&served.bare, "old"), None);
    }
}
