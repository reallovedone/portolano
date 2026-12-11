//! Shared folders (phase A): the service that publishes, subscribes to and syncs share files and
//! builds the merged tree every other command works on.
//!
//! What a share file may contain, who may sign it and how the merged tree is built is decided by
//! `portolano-shares` (pure code). This module does the I/O around it: reading and writing the
//! files, the offline cache, the vault (signing) and the document (the `shares` list).
//!
//! Rules that hold everywhere here:
//! - remote content is sanitised before it is kept, signed or not;
//! - a failed sync never touches the cache or the mounted tree, it only records `last_error`;
//! - error texts are shown to the user as they are, so they carry no paths and no file content;
//! - private keys leave the vault only to sign, and never reach a log, an error or the document.
//!
//! Lock order: document store, then `inner`. The vault is never locked while the store is.

pub mod transport;

#[cfg(test)]
pub(crate) mod testkit;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use ed25519_dalek::VerifyingKey;
use portolano_core_model::private_fs::write_private_atomic;
use portolano_core_model::{
    AppError, Connection, ConnectionOptions, CredentialRef, Document, DocumentStore, ErrorCode,
    ModelError, Node, OwnedShare, RdpLocal, ShareLink, ShareLocation, ShareRole, ShareTarget,
};
use portolano_shares::accept::{accept, first_pin, AcceptMode, Pinned, Rejection};
use portolano_shares::format::{
    decode, encode, sign_editors, EditorList, KeyEntry, SharePayload, SignedShare,
};
use portolano_shares::identity::{
    decode_key, encode_key, fingerprint, parse_public_code, Identity,
};
use portolano_shares::merge::{has_cycle, merge3, merge3_lost_base, Choice, Conflict};
use portolano_shares::sanitize::{prepare_for_publish, sanitize, SanitizeOutcome, SanitizedNodes};
use portolano_shares::view::{
    derive_id, merge, pending_host, shown_id, targets_of, MergedView, Mount, PendingHost,
    RemoteNode,
};
use portolano_shares::work::{edit, put_rdp, take_rdp, WorkError};
use portolano_shares::ShareError;
use portolano_vault::{IdentityRecord, Vault};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::poisoned;
use crate::state::{lock_vault_mutex, Notifier};
use transport::{Fetched, TransportError, Validator};

/// Event (to the main webview, no payload) after a sync changed a mount or an error.
pub const CHANGED_EVENT: &str = "shares-changed";
/// Extension of a share file (and of its cached copy).
pub const FILE_EXTENSION: &str = "portolano-share";
/// Folder of the cached copies, inside the data directory.
const CACHE_DIR: &str = "shares";
/// Extension of the working copy of a shared folder that is edited here (owner and editor):
/// `shares/<link id>.work.json`. The base it is compared with is the cached signed file.
const WORK_EXTENSION: &str = "work.json";
const WORK_FORMAT_VERSION: u32 = 1;
/// Public keys of the vault identities, kept in the clear (never the private key) so a sync can
/// tell that this installation was made an editor while the vault is locked.
const IDENTITY_KEYS_FILE: &str = "identity-keys.json";
/// Extension of the pending conflicts of a link: `shares/<link id>.conflicts.json`.
const CONFLICTS_EXTENSION: &str = "conflicts.json";
const CONFLICTS_FORMAT_VERSION: u32 = 1;
/// Extension of the last confirmed file of a link while its own publication is not confirmed
/// yet: `shares/<link id>.prev.portolano-share` (see [`ShareService::commit_publish`]).
const PREV_EXTENSION: &str = "prev.portolano-share";
/// How long a file that cannot be read as a share stays unchanged before it is overwritten.
const SETTLE: Duration = Duration::from_millis(300);
/// Waits before a failed automatic publication is tried again (the last one repeats).
const AUTO_BACKOFF: [Duration; 3] = [
    Duration::from_secs(60),
    Duration::from_secs(5 * 60),
    Duration::from_secs(15 * 60),
];
/// The longest an edit can wait: the pause is restarted by every edit, up to this many pauses.
const AUTO_MAX_PAUSES: u32 = 10;
/// How long edits are grouped before they are published on their own.
const AUTO_DELAY: Duration = Duration::from_secs(3);
/// How often links that wait for the vault are looked at (the vault is unlocked elsewhere).
const VAULT_POLL: Duration = Duration::from_secs(5);
const VAULT_LOCKED_TEXT: &str = "Unlock the vault to publish your changes.";
/// How often every share is synced while the app runs.
const SYNC_INTERVAL: Duration = Duration::from_secs(15 * 60);
/// Previews waiting for `share_subscribe`; the oldest is dropped beyond this.
const MAX_PREVIEWS: usize = 8;
const MAX_NAME_CHARS: usize = 200;
const FOLDER_DELETED: &str = "folder deleted";

/// Message key the UI recognises when a folder that holds shared folders is deleted.
pub const DELETE_CONTAINS_SHARES: &str = "share.deleteContainsShares";

pub fn read_only() -> AppError {
    AppError::new(
        ErrorCode::ReadOnly,
        "This item belongs to a shared folder and cannot be changed here.",
    )
}

/// Why a share needs attention, for the icon next to it in the tree. Host confirmations are
/// counted apart (`pending_targets`): they are not a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ShareStatus {
    Ok,
    /// The file could not be reached or read: the last good copy stays in use.
    Offline,
    /// The file was read but refused by a check (signature, owner, revision, content).
    Rejected,
    /// Anything else that went wrong (the copy on this computer, writing the file).
    Error,
    /// The owner's local folder was deleted.
    FolderDeleted,
    /// Editing was withdrawn while unpublished changes were kept: save them or discard them.
    RemovedWithChanges,
    /// Your changes and the published ones touch the same items: choose which to keep.
    Conflicts,
}

/// What the UI shows about one share.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareSummary {
    /// The link id (not the share id).
    pub id: Uuid,
    pub name: String,
    pub role: ShareRole,
    /// The mounted root (subscriber) or the published folder (owner), as the merged tree names it.
    pub root_node_id: Option<Uuid>,
    pub owner_name: String,
    pub fingerprint: String,
    pub revision: u64,
    pub signer_name: Option<String>,
    pub published_at: Option<String>,
    pub last_sync: Option<String>,
    pub last_error: Option<String>,
    pub status: ShareStatus,
    /// Connections whose target is new or changed and not confirmed yet.
    pub pending_targets: u32,
    /// Those connections, one entry each (what the user is asked to confirm).
    pub pending_hosts: Vec<PendingHost>,
    pub location: Option<ShareLocation>,
    pub publish_path: Option<String>,
    /// Owner and editor: the working copy differs from the last published revision (the base).
    /// Always `false` for a subscriber.
    pub dirty: bool,
    /// Items changed on both sides, waiting for `share_resolve`. Nothing is published meanwhile.
    pub conflicts: Vec<ShareConflict>,
}

/// One item both sides changed in different ways. Nodes are as the share holds them (source
/// ids); `None` means the item does not exist on that side.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareConflict {
    /// The id inside the share: the key of the choices of `share_resolve`.
    pub id: Uuid,
    /// The id in the merged tree.
    pub shown_id: Uuid,
    pub mine: Option<Node>,
    pub theirs: Option<Node>,
    pub base: Option<Node>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteNodeInfo {
    pub link_id: Uuid,
    pub is_root: bool,
}

/// `doc_get`: the merged document plus what the UI needs to treat shared nodes differently.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DocumentView {
    pub schema_version: u32,
    pub nodes: Vec<Node>,
    pub shares: Vec<ShareSummary>,
    /// The nodes the user cannot change: the ones of subscribed folders. The nodes of a folder
    /// the user owns or edits are not listed: they are changed like local ones (see
    /// [`RemoteNode::writable`]).
    pub remote_nodes: BTreeMap<Uuid, RemoteNodeInfo>,
}

impl DocumentView {
    #[cfg(test)]
    pub fn node(&self, id: Uuid) -> Option<&Node> {
        self.nodes.iter().find(|n| n.id() == id)
    }
}

/// What `share_preview` shows before the user subscribes.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SharePreview {
    pub preview_id: Uuid,
    pub name: String,
    pub owner_name: String,
    pub fingerprint: String,
    pub revision: u64,
    /// Folders in the share, the root included.
    pub folders: u32,
    pub connections: u32,
    /// Names of the connections that were left out (local shells and the like).
    pub skipped: Vec<String>,
    /// Names of the connections whose unsafe settings were switched off (certificate check,
    /// NLA, clipboard sharing, Kerberos KDC).
    pub adjusted: Vec<String>,
    /// Every connection the share holds, with its target: subscribing confirms all of them, so
    /// the user must have seen them. `node_id` is the id inside the share.
    pub hosts: Vec<PendingHost>,
}

/// A sanitised share kept in memory, with what the summary needs.
struct Loaded {
    /// What the tree shows: the published content (subscriber) or the working copy (owner,
    /// editor).
    nodes: SanitizedNodes,
    /// Owner and editor: the last revision this installation synced or published, when its
    /// cached file is usable. `None` counts as "not published".
    base: Option<SanitizedNodes>,
    signer_name: String,
    published_at: String,
}

struct Preview {
    id: Uuid,
    location: ShareLocation,
    validator: Validator,
    share: SignedShare,
    outcome: SanitizeOutcome,
}

#[derive(Default)]
struct Inner {
    caches_loaded: bool,
    /// Subscribed shares by link id.
    mounts: BTreeMap<Uuid, Loaded>,
    /// What identified the last accepted copy of a link (not kept across restarts).
    validators: BTreeMap<Uuid, Validator>,
    /// When a link was last checked without a change (shown as its last sync).
    checked: BTreeMap<Uuid, String>,
    /// What kind of failure `last_error` is (not kept across restarts: a remembered error
    /// counts as [`ShareStatus::Error`] until the next sync says more).
    error_kinds: BTreeMap<Uuid, ShareStatus>,
    /// One gate per link, so a share is never synced twice at once while a slow or dead
    /// source does not hold up the others.
    sync_gates: BTreeMap<Uuid, Arc<tokio::sync::Mutex<()>>>,
    /// One lock per writable link: a publication and the decision of a sync never overlap.
    link_locks: BTreeMap<Uuid, Arc<Mutex<()>>>,
    /// Changes of both sides on the same items, by link id (also kept on disk).
    conflicts: BTreeMap<Uuid, Vec<Conflict>>,
    /// Links whose automatic publication found the vault locked.
    vault_waiting: BTreeSet<Uuid>,
    previews: VecDeque<Preview>,
}

/// The working copy of a shared folder on disk (`shares/<link id>.work.json`).
#[derive(Serialize, Deserialize)]
struct WorkFile {
    version: u32,
    nodes: Vec<Node>,
}

enum WorkRead {
    Missing,
    /// The file exists but cannot be used.
    Damaged,
    Valid(SanitizedNodes),
}

/// `root` and everything below it.
fn descendants(doc: &Document, root: Uuid) -> BTreeSet<Uuid> {
    let mut found = BTreeSet::from([root]);
    loop {
        let before = found.len();
        for node in &doc.nodes {
            if node.parent_id().is_some_and(|p| found.contains(&p)) {
                found.insert(node.id());
            }
        }
        if found.len() == before {
            return found;
        }
    }
}

/// A change to the working copy of a writable share; ids are those of the merged tree.
#[allow(clippy::large_enum_variant)] // built and consumed at once
pub enum WorkOp {
    Upsert(Node),
    Delete(Uuid),
    Move {
        id: Uuid,
        new_parent: Option<Uuid>,
    },
    Reorder {
        id: Uuid,
        new_parent: Option<Uuid>,
        before: Option<Uuid>,
        visible_order: Option<Vec<Uuid>>,
    },
    Sort(Option<Uuid>),
}

/// A file that passed the checks, ready to be mounted.
struct Update {
    share: SignedShare,
    outcome: SanitizeOutcome,
}

enum Checked {
    /// The same revision that is already mounted.
    Same,
    /// The same revision with other content, for a link that has an unconfirmed publication of
    /// its own: two writers took the same number (a sync client kept one of the files).
    Collision,
    New(Box<Update>),
}

pub struct ShareService {
    data_dir: PathBuf,
    store: Arc<Mutex<DocumentStore>>,
    vault: Arc<Mutex<Vault>>,
    notifier: Arc<Notifier>,
    inner: Mutex<Inner>,
    /// One sync at a time: the periodic one and the ones asked for by the user.
    /// One publication at a time (signing needs the vault, which is never locked under the
    /// store): together with the re-check in the final critical section it keeps a folder from
    /// getting two owner links.
    publish_gate: Mutex<()>,
    stop: tokio::sync::Notify,
    stop_auto: tokio::sync::Notify,
    /// Links that were edited: the worker of [`ShareService::auto_worker`] publishes them after
    /// `auto_delay`.
    auto_tx: UnboundedSender<Uuid>,
    auto_rx: Mutex<Option<UnboundedReceiver<Uuid>>>,
    auto_delay: Mutex<Duration>,
    settle: Mutex<Duration>,
    /// Runs right before a share file is written (tests make another writer get in first).
    #[cfg(test)]
    before_write: Mutex<Option<Box<dyn Fn() + Send>>>,
    /// Runs while a file that does not decode is waited on (tests change it meanwhile).
    #[cfg(test)]
    while_settling: Mutex<Option<Box<dyn Fn() + Send>>>,
}

/// Message of the error for an editor command on a share you do not own.
pub const NOT_OWNER: &str = "Only the owner of a shared folder can manage its editors.";

/// A change to the editor list, applied under the publication gate.
type EditorsChange<'a> = dyn Fn(&mut Vec<KeyEntry>) -> Result<(), AppError> + 'a;

/// What a publication found at the share file.
enum Target {
    Missing,
    /// A file that is not a usable share file (damaged, or a stranger's for the owner): the
    /// publication replaces it. Holds the bytes that were seen and the highest revision a
    /// subscriber could have pinned from it (0 when it carries no trustworthy one).
    Unusable(Vec<u8>, u64),
    Found(Box<SignedShare>),
}

/// How one round of a publication ended.
enum Cycle {
    Done,
    /// Nothing to publish.
    Nothing,
    /// Both sides changed the same items: nothing was written, the user decides.
    Conflicts,
    /// The file changed while it was being written: look at it again.
    Retry,
}

/// Who signs a file.
enum Signer {
    /// The only identity of the vault (the first publication).
    Any,
    /// An owner: the identity the link was made with.
    Identity(Uuid),
    /// An editor: the identity with this public key.
    Key(String),
}

/// Where the editor list of a file comes from.
enum EditorsSource {
    /// The owner signs a list.
    Resign { version: u64, keys: Vec<KeyEntry> },
    /// An editor copies the list of the file unchanged (it carries the owner's signature).
    Keep(EditorList),
}

#[derive(Default)]
struct PublishOpts<'a> {
    /// Publish a new revision even when nothing changed (owner only).
    force: bool,
    change: Option<&'a EditorsChange<'a>>,
    /// The user's answers to conflicts.
    choices: BTreeMap<Uuid, Choice>,
    /// Keep a failure in the link's `last_error`.
    record: bool,
}

/// Whether the link may sign a file with this editor list.
fn may_sign(link: &ShareLink, list: &EditorList) -> bool {
    link.role == ShareRole::Owner
        || link
            .editor_key
            .as_ref()
            .is_some_and(|k| listed_key(vec![k.clone()], &list.keys).is_some())
}

fn same_nodes(a: &[Node], b: &[Node]) -> bool {
    let by_id = |nodes: &[Node]| -> BTreeMap<Uuid, Node> {
        nodes.iter().map(|n| (n.id(), n.clone())).collect()
    };
    a.len() == b.len() && by_id(a) == by_id(b)
}

/// What `current` (edited while a publication was running) becomes on top of `published`.
/// Where both changed an item the edit made meanwhile wins (accepted: it is the newest).
/// `None`: the two cannot be combined (a loop, or content that is not valid).
fn rebase(
    snapshot: &[Node],
    current: &SanitizedNodes,
    published: &SanitizedNodes,
) -> Option<SanitizedNodes> {
    let open = merge3(snapshot, current, published, &BTreeMap::new());
    let mine: BTreeMap<Uuid, Choice> = open
        .conflicts
        .iter()
        .map(|c| (c.id, Choice::Mine))
        .collect();
    let settled = merge3(snapshot, current, published, &mine);
    if has_cycle(&settled.nodes) {
        return None;
    }
    sanitize(settled.nodes).ok().map(|o| o.nodes)
}

/// A person who may edit a share, as the UI shows them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EditorInfo {
    pub name: String,
    pub fingerprint: String,
    /// Public key, standard base64: what `share_editor_remove` takes.
    pub key: String,
}

fn editor_info(entry: &KeyEntry) -> Option<EditorInfo> {
    Some(EditorInfo {
        name: named(&entry.name),
        fingerprint: fingerprint(&decode_key(&entry.key)?),
        key: entry.key.clone(),
    })
}

fn new_editor(link: &ShareLink, code: &str) -> Result<KeyEntry, AppError> {
    let who = parse_public_code(code).map_err(|e| share_error(&e))?;
    let entry = KeyEntry::new(&named(&who.name), &who.key);
    if entry.key == link.owner_key {
        return Err(AppError::invalid_input(
            "This is your own code: the owner can always edit.",
        ));
    }
    Ok(entry)
}

fn not_listed(keys: &[KeyEntry], entry: &KeyEntry) -> Result<(), AppError> {
    if keys.iter().any(|k| k.key == entry.key) {
        return Err(AppError::new(
            ErrorCode::Conflict,
            "This person is already an editor.",
        ));
    }
    Ok(())
}

fn clean_text(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .take(MAX_NAME_CHARS)
        .collect()
}

fn named(text: &str) -> String {
    let cleaned = clean_text(text);
    if cleaned.trim().is_empty() {
        "Unknown".to_owned()
    } else {
        cleaned
    }
}

fn root_name(outcome: &SanitizeOutcome) -> String {
    outcome
        .nodes
        .iter()
        .find(|n| n.id() == outcome.root)
        .map(|n| n.name().to_owned())
        .unwrap_or_default()
}

fn transport_error(e: &TransportError) -> AppError {
    let code = match e {
        TransportError::NotHttps
        | TransportError::InvalidAddress
        | TransportError::TooLarge
        | TransportError::InsecureRedirect => ErrorCode::InvalidInput,
        TransportError::FileUnavailable => ErrorCode::NotFound,
        _ => ErrorCode::HostUnreachable,
    };
    AppError::new(code, e.to_string())
}

fn share_error(e: &ShareError) -> AppError {
    let code = match e {
        ShareError::NoRandomSource => ErrorCode::Internal,
        _ => ErrorCode::InvalidInput,
    };
    AppError::new(code, e.to_string())
}

/// The first of `candidates` that `editors` lists.
fn listed_key(candidates: Vec<String>, editors: &[KeyEntry]) -> Option<String> {
    let listed: Vec<VerifyingKey> = editors.iter().filter_map(|k| decode_key(&k.key)).collect();
    candidates
        .into_iter()
        .find(|c| decode_key(c).is_some_and(|c| listed.contains(&c)))
}

fn pinned_of(link: &ShareLink) -> Option<Pinned> {
    Some(Pinned {
        share_id: link.share_id,
        owner_key: decode_key(&link.owner_key)?,
        last_revision: link.last_revision,
        editors_version: link.editors_version,
    })
}

/// Decodes, checks against what the link trusts and sanitises. The error is the text for
/// `last_error`.
///
/// `cached_hash` is the payload hash of the copy kept for the mount, when there is one: the same
/// revision with other content is refused.
fn check_update(
    link: &ShareLink,
    bytes: &[u8],
    has_mount: bool,
    cached_hash: Option<[u8; 32]>,
    unconfirmed: bool,
) -> Result<Checked, String> {
    let share = decode(bytes).map_err(|e| e.to_string())?;
    let pinned = pinned_of(link)
        .ok_or_else(|| "The owner of this shared folder cannot be verified.".to_owned())?;
    // Without a mounted copy (cache lost) the same revision is fine, like at startup.
    let mode = if has_mount {
        AcceptMode::Update
    } else {
        AcceptMode::Cached
    };
    match accept(&pinned, &share, mode) {
        Ok(()) => {}
        // The same file again (for example after a restart, when nothing remembers its
        // validator) is not a rollback.
        Err(Rejection::OldRevision) if share.payload.revision == link.last_revision => {
            return match cached_hash {
                Some(hash)
                    if hash != share.payload_sha256 && unconfirmed && link.role.can_write() =>
                {
                    Ok(Checked::Collision)
                }
                Some(hash) if hash != share.payload_sha256 => Err(CONTENT_CHANGED.to_owned()),
                _ => Ok(Checked::Same),
            };
        }
        Err(e) => return Err(e.to_string()),
    }
    // Cached mode (nothing mounted) has no cache to compare with, so only the branch above
    // can see the same revision carrying other content.
    let outcome = sanitize(share.payload.nodes.clone()).map_err(|e| e.to_string())?;
    Ok(Checked::New(Box::new(Update { share, outcome })))
}

const CONTENT_CHANGED: &str = "The shared folder changed without a new revision. Update refused.";

fn count_kinds(nodes: &[Node]) -> (u32, u32) {
    let folders = nodes.iter().filter(|n| n.is_folder()).count();
    let connections = nodes.len() - folders;
    (
        u32::try_from(folders).unwrap_or(u32::MAX),
        u32::try_from(connections).unwrap_or(u32::MAX),
    )
}

fn now_rfc3339() -> String {
    portolano_vault::rfc3339_utc(SystemTime::now())
}

impl ShareService {
    pub fn new(
        data_dir: PathBuf,
        store: Arc<Mutex<DocumentStore>>,
        vault: Arc<Mutex<Vault>>,
        notifier: Arc<Notifier>,
    ) -> Self {
        let (auto_tx, auto_rx) = tokio::sync::mpsc::unbounded_channel();
        Self {
            data_dir,
            store,
            vault,
            notifier,
            inner: Mutex::new(Inner::default()),
            publish_gate: Mutex::new(()),
            stop: tokio::sync::Notify::new(),
            stop_auto: tokio::sync::Notify::new(),
            auto_tx,
            auto_rx: Mutex::new(Some(auto_rx)),
            auto_delay: Mutex::new(AUTO_DELAY),
            settle: Mutex::new(SETTLE),
            #[cfg(test)]
            before_write: Mutex::new(None),
            #[cfg(test)]
            while_settling: Mutex::new(None),
        }
    }

    fn inner(&self) -> Result<MutexGuard<'_, Inner>, AppError> {
        self.inner.lock().map_err(poisoned)
    }

    fn cache_path(&self, link_id: Uuid) -> PathBuf {
        self.data_dir
            .join(CACHE_DIR)
            .join(format!("{link_id}.{FILE_EXTENSION}"))
    }

    /// The last confirmed file, kept while the file this installation published is not
    /// confirmed (read back from the share location) yet: the base of the next merge.
    fn prev_path(&self, link_id: Uuid) -> PathBuf {
        self.data_dir
            .join(CACHE_DIR)
            .join(format!("{link_id}.{PREV_EXTENSION}"))
    }

    fn unconfirmed(&self, link_id: Uuid) -> bool {
        self.prev_path(link_id).exists()
    }

    fn remove_prev(&self, link_id: Uuid) {
        if let Err(e) = std::fs::remove_file(self.prev_path(link_id)) {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(error = %e, "could not remove the last confirmed copy of a share");
            }
        }
    }

    /// What the next merge starts from: the last confirmed file while a publication of this
    /// installation is unconfirmed, else the base in memory.
    fn merge_base(&self, link_id: Uuid, loaded: Option<SanitizedNodes>) -> Option<SanitizedNodes> {
        transport::read_limited(&self.prev_path(link_id))
            .ok()
            .and_then(|b| decode(&b).ok())
            .and_then(|s| sanitize(s.payload.nodes).ok())
            .map(|o| o.nodes)
            .or(loaded)
    }

    /// The newer remote revision kept apart while the working copy has unpublished changes.
    fn theirs_path(&self, link_id: Uuid) -> PathBuf {
        self.data_dir
            .join(CACHE_DIR)
            .join(format!("{link_id}.theirs.{FILE_EXTENSION}"))
    }

    fn remove_theirs(&self, link_id: Uuid) {
        if let Err(e) = std::fs::remove_file(self.theirs_path(link_id)) {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(error = %e, "could not remove a newer remote copy");
            }
        }
    }

    fn conflicts_path(&self, link_id: Uuid) -> PathBuf {
        self.data_dir
            .join(CACHE_DIR)
            .join(format!("{link_id}.{CONFLICTS_EXTENSION}"))
    }

    /// The conflicts kept on disk (best effort: a file that cannot be used counts as none, and
    /// the next sync finds them again).
    fn read_conflicts(&self, link_id: Uuid) -> Vec<Conflict> {
        #[derive(Deserialize)]
        struct File {
            version: u32,
            conflicts: Vec<Conflict>,
        }
        transport::read_limited(&self.conflicts_path(link_id))
            .ok()
            .and_then(|b| serde_json::from_slice::<File>(&b).ok())
            .filter(|f| f.version == CONFLICTS_FORMAT_VERSION)
            .map(|f| f.conflicts)
            .unwrap_or_default()
    }

    fn write_conflicts(&self, link_id: Uuid, conflicts: &[Conflict]) -> Result<(), AppError> {
        #[derive(Serialize)]
        struct File<'a> {
            version: u32,
            conflicts: &'a [Conflict],
        }
        let bytes = serde_json::to_vec(&File {
            version: CONFLICTS_FORMAT_VERSION,
            conflicts,
        })
        .map_err(|_| AppError::internal("the conflicts could not be encoded"))?;
        write_private_atomic(&self.conflicts_path(link_id), &bytes).map_err(|e| {
            tracing::warn!(error = %e, "could not save the conflicts of a share");
            AppError::new(ErrorCode::Io, "The conflicts could not be saved.")
        })
    }

    fn clear_conflicts(&self, link_id: Uuid) {
        if let Err(e) = std::fs::remove_file(self.conflicts_path(link_id)) {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(error = %e, "could not remove the conflicts of a share");
            }
        }
        if let Ok(mut inner) = self.inner() {
            inner.conflicts.remove(&link_id);
        }
    }

    /// Writes the public keys of the vault identities next to the document. Does nothing while
    /// the vault is locked (the file keeps what it had).
    pub fn refresh_identity_keys(&self) {
        let keys: Option<Vec<String>> = lock_vault_mutex(&self.vault)
            .ok()
            // Passive: the periodic sync must not count as user activity.
            .and_then(|v| v.identities_passive().ok())
            .map(|all| {
                all.iter()
                    .filter_map(|r| VerifyingKey::from_bytes(&r.public_key).ok())
                    .map(|k| encode_key(&k))
                    .collect()
            });
        let Some(bytes) = keys.and_then(|k| serde_json::to_vec(&k).ok()) else {
            return;
        };
        if let Err(e) = write_private_atomic(&self.data_dir.join(IDENTITY_KEYS_FILE), &bytes) {
            tracing::warn!(error = %e, "could not save the public keys of the identities");
        }
    }

    /// The public keys of this installation's identities (empty when never unlocked).
    fn identity_keys(&self) -> Vec<String> {
        transport::read_limited(&self.data_dir.join(IDENTITY_KEYS_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// The payload hash of the cached copy of a link, when there is a readable one.
    fn cached_payload_hash(&self, link_id: Uuid) -> Option<[u8; 32]> {
        let bytes = transport::read_limited(&self.cache_path(link_id)).ok()?;
        decode(&bytes).ok().map(|s| s.payload_sha256)
    }

    fn remove_cache(&self, link_id: Uuid) {
        if let Err(e) = std::fs::remove_file(self.cache_path(link_id)) {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(error = %e, "could not remove the cached copy of a share");
            }
        }
    }

    fn emit_changed(&self) {
        self.notifier.emit(CHANGED_EVENT, serde_json::Value::Null);
    }

    // ---- the store, with the cached copies loaded ----

    /// Runs `f` on the loaded store. The document is loaded on first use (a recovery from the
    /// backup is logged here, never file contents), then the cached copies of the subscribed
    /// shares are mounted once.
    pub(crate) fn with_store<T>(
        &self,
        f: impl FnOnce(&mut DocumentStore) -> Result<T, AppError>,
    ) -> Result<T, AppError> {
        let mut store = self.store.lock().map_err(poisoned)?;
        if !store.is_loaded() {
            store.ensure_loaded()?;
            if let Some(recovery) = store.recovery() {
                tracing::warn!(
                    reason = %recovery.reason,
                    restored_from = %recovery.restored_from.display(),
                    corrupt_copy = ?recovery.corrupt_copy,
                    "connections file was unusable, restored from backup"
                );
            }
        }
        self.load_caches(&mut store);
        f(&mut store)
    }

    /// Mounts the cached copy of every subscribed share and the working copy of every owned or
    /// edited one (once), after moving the owner links of the first version of shared folders to
    /// a working copy. A copy that cannot be used is dropped and the link keeps a `last_error`;
    /// the next sync brings a subscribed share back.
    fn load_caches(&self, store: &mut DocumentStore) {
        {
            let Ok(mut inner) = self.inner() else {
                return;
            };
            if inner.caches_loaded {
                return;
            }
            inner.caches_loaded = true;
        }
        let mut failed: Vec<(Uuid, String)> = self.migrate_owner_links(store);
        let links = store.document().shares.clone();
        let Ok(mut inner) = self.inner() else {
            return;
        };
        for link in &links {
            if inner.mounts.contains_key(&link.id) {
                continue;
            }
            let loaded = if link.role.can_write() {
                // An owner link without a working copy is one that could not be migrated (or
                // whose folder was deleted): it keeps working from the local folder.
                let local = link
                    .owned
                    .is_some_and(|o| store.document().node(o.folder_id).is_some());
                // While the folder is local it is the truth, whatever file is on disk.
                if link.role == ShareRole::Owner && local {
                    continue;
                }
                self.load_writable(link).map(|(loaded, note)| {
                    if let Some(note) = note {
                        failed.push((link.id, note));
                    }
                    loaded
                })
            } else {
                self.load_cache(link)
            };
            match loaded {
                Ok(loaded) => {
                    inner.mounts.insert(link.id, loaded);
                    if link.role.can_write() && link.theirs_revision != 0 {
                        let pending = self.read_conflicts(link.id);
                        if !pending.is_empty() {
                            inner.conflicts.insert(link.id, pending);
                        }
                    }
                }
                Err(text) => failed.push((link.id, text)),
            }
        }
        for (id, _) in &failed {
            inner.error_kinds.insert(*id, ShareStatus::Error);
        }
        drop(inner);
        if failed.is_empty() {
            return;
        }
        let result = store.apply_batch(|doc| {
            for (id, text) in &failed {
                if let Some(link) = doc.shares.iter_mut().find(|l| l.id == *id) {
                    link.last_error = Some(text.clone());
                }
            }
            Ok(())
        });
        if let Err(e) = result {
            tracing::warn!(error = %e, "could not record unusable cached shares");
        }
    }

    /// The signed copy of a link, checked against what the link trusts. No file is touched.
    fn read_cache(&self, link: &ShareLink) -> Result<Loaded, ()> {
        let bytes = transport::read_limited(&self.cache_path(link.id)).map_err(|_| ())?;
        let share = decode(&bytes).map_err(|_| ())?;
        let mut pinned = pinned_of(link).ok_or(())?;
        if link.theirs_revision != 0 {
            // The link already trusts the editor list of the newer file kept apart; the base is
            // older and is not a rollback.
            pinned.editors_version = 0;
        }
        accept(&pinned, &share, AcceptMode::Cached).map_err(|_| ())?;
        let outcome = sanitize(share.payload.nodes.clone()).map_err(|_| ())?;
        Ok(Loaded {
            nodes: outcome.nodes,
            base: None,
            signer_name: named(&share.payload.signer_name),
            published_at: clean_text(&share.payload.published_at),
        })
    }

    fn load_cache(&self, link: &ShareLink) -> Result<Loaded, String> {
        let path = self.cache_path(link.id);
        if !path.exists() {
            return Err("The saved copy of this shared folder is missing.".to_owned());
        }
        let result = self.read_cache(link).map_err(|()| {
            "The saved copy of this shared folder could not be used and was removed.".to_owned()
        });
        if result.is_err() {
            self.remove_cache(link.id);
        }
        result
    }

    // ---- working copies (owner and editor) ----

    fn work_path(&self, link_id: Uuid) -> PathBuf {
        self.data_dir
            .join(CACHE_DIR)
            .join(format!("{link_id}.{WORK_EXTENSION}"))
    }

    fn write_work(&self, link_id: Uuid, nodes: &[Node]) -> Result<(), AppError> {
        let file = WorkFile {
            version: WORK_FORMAT_VERSION,
            nodes: nodes.to_vec(),
        };
        let bytes = serde_json::to_vec(&file)
            .map_err(|_| AppError::internal("the working copy could not be encoded"))?;
        write_private_atomic(&self.work_path(link_id), &bytes).map_err(|e| {
            tracing::warn!(error = %e, "could not write a working copy");
            AppError::new(ErrorCode::Io, "The shared folder could not be saved.")
        })
    }

    fn read_work(&self, link_id: Uuid) -> WorkRead {
        let path = self.work_path(link_id);
        if !path.exists() {
            return WorkRead::Missing;
        }
        let read = transport::read_limited(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<WorkFile>(&bytes).ok())
            .filter(|file| file.version == WORK_FORMAT_VERSION)
            .and_then(|file| sanitize(file.nodes).ok());
        match read {
            Some(outcome) => WorkRead::Valid(outcome.nodes),
            None => WorkRead::Damaged,
        }
    }

    fn remove_work(&self, link_id: Uuid) {
        if let Err(e) = std::fs::remove_file(self.work_path(link_id)) {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(error = %e, "could not remove a working copy");
            }
        }
    }

    /// Loads the working copy and its base. A damaged working copy is set aside and the base
    /// takes its place (the text says so); a missing one is made from the base. Without
    /// either there is nothing to show.
    fn load_writable(&self, link: &ShareLink) -> Result<(Loaded, Option<String>), String> {
        let base = self.read_cache(link).ok();
        let (work, note) = match (self.read_work(link.id), &base) {
            (WorkRead::Valid(nodes), _) => (nodes, None),
            (WorkRead::Missing, Some(base)) => (base.nodes.clone(), None),
            (WorkRead::Damaged, Some(base)) => {
                let path = self.work_path(link.id);
                let mut aside = path.clone().into_os_string();
                aside.push(".damaged");
                if let Err(e) = std::fs::rename(&path, PathBuf::from(aside)) {
                    tracing::warn!(error = %e, "could not set a damaged working copy aside");
                }
                (
                    base.nodes.clone(),
                    Some(
                        "The working copy of this shared folder was damaged: the last published \
                         version was restored."
                            .to_owned(),
                    ),
                )
            }
            (WorkRead::Missing | WorkRead::Damaged, None) => {
                return Err("The saved copy of this shared folder could not be used.".to_owned())
            }
        };
        let (signer_name, published_at) = match &base {
            Some(b) => (b.signer_name.clone(), b.published_at.clone()),
            None => (named(&link.owner_name), String::new()),
        };
        Ok((
            Loaded {
                nodes: work,
                base: base.map(|b| b.nodes),
                signer_name,
                published_at,
            },
            note,
        ))
    }

    /// Moves every owner link of the first version of shared folders (the folder is a normal
    /// local one) to a working copy. Returns the links that could not be moved, with the text
    /// for `last_error`; those keep working from the local folder and are tried again later.
    fn migrate_owner_links(&self, store: &mut DocumentStore) -> Vec<(Uuid, String)> {
        let doc = store.document();
        let pending: Vec<Uuid> = doc
            .shares
            .iter()
            .filter(|l| l.role == ShareRole::Owner)
            .filter(|l| {
                l.owned
                    .is_some_and(|o| doc.node(o.folder_id).is_some_and(Node::is_folder))
            })
            .map(|l| l.id)
            .collect();
        let mut failed = Vec::new();
        for id in pending {
            if let Err(e) = self.migrate_owner(store, id) {
                tracing::warn!(
                    code = e.code.as_str(),
                    "could not move a shared folder to its working copy: {}",
                    e.message
                );
                failed.push((id, e.message));
            }
        }
        failed
    }

    /// Moves the local folder of an owner link into the working copy, keeping its ids (the
    /// ids of the share are the local ids, so subscribers see no change). Safe to repeat and to
    /// interrupt: the working copy is written first, and the local nodes go away in one atomic
    /// change of the document; a second run finds the working copy and only finishes.
    ///
    /// Does nothing when the folder is not local any more.
    fn migrate_owner(&self, store: &mut DocumentStore, link_id: Uuid) -> Result<(), AppError> {
        let doc = store.document();
        let Some(link) = doc.shares.iter().find(|l| l.id == link_id).cloned() else {
            return Ok(());
        };
        let Some(owned) = link.owned.filter(|_| link.role == ShareRole::Owner) else {
            return Ok(());
        };
        let Some(folder) = doc.node(owned.folder_id).filter(|n| n.is_folder()) else {
            return Ok(());
        };
        let old_parent = folder.parent_id();
        let subtree = descendants(doc, owned.folder_id);
        // A jump host outside the folder cannot be part of the share: say which, change nothing.
        let stranded: Vec<String> = doc
            .nodes
            .iter()
            .filter(|n| subtree.contains(&n.id()))
            .filter_map(|n| match n {
                Node::Connection(Connection {
                    name,
                    options:
                        ConnectionOptions::Ssh {
                            jump_host: Some(j), ..
                        },
                    ..
                }) if !subtree.contains(j) => Some(name.clone()),
                _ => None,
            })
            .collect();
        if !stranded.is_empty() {
            return Err(AppError::invalid_input(format!(
                "These connections use a jump host outside the shared folder: {}. Move the jump host into the folder or remove it.",
                stranded.join(", ")
            )));
        }
        // While the folder is local it is the truth: the working copy is always built from it.
        let nodes = prepare_for_publish(doc, owned.folder_id).map_err(|e| share_error(&e))?;
        self.write_work(link.id, &nodes)?;
        let work = sanitize(nodes).map_err(|e| share_error(&e))?.nodes;
        // The base is the file published last, when it can still be read.
        if !self.cache_path(link.id).exists() {
            self.adopt_published_file(&link);
        }
        let in_work: BTreeSet<Uuid> = work.iter().map(Node::id).collect();
        // Settings a share cannot carry stay with the owner, per connection.
        let rdp: BTreeMap<Uuid, RdpLocal> = doc
            .nodes
            .iter()
            .filter(|n| in_work.contains(&n.id()))
            .filter_map(|n| take_rdp(&mut n.clone()).map(|l| (n.id(), l)))
            .filter(|(_, l)| *l != RdpLocal::default())
            .collect();
        // The ids stay as they are unless something else already uses one of them.
        let taken = {
            let inner = self.inner()?;
            doc.shares.iter().filter(|l| l.id != link_id).any(|l| {
                inner.mounts.get(&l.id).is_some_and(|m| {
                    m.nodes
                        .iter()
                        .any(|n| in_work.contains(&shown_id(l, n.id())))
                })
            })
        };
        let show = |id: Uuid| if taken { derive_id(link_id, id) } else { id };
        let targets = targets_of(&work);
        store.apply_batch(|doc| {
            // Credentials were kept in the local nodes only: they become this user's own
            // choices for the share, like a subscriber's.
            let overrides: BTreeMap<Uuid, CredentialRef> = doc
                .nodes
                .iter()
                .filter(|n| in_work.contains(&n.id()))
                .filter_map(|n| {
                    let credential = match n {
                        Node::Folder(f) => f.credential,
                        Node::Connection(c) => c.credential,
                    };
                    (credential != CredentialRef::Inherit).then_some((n.id(), credential))
                })
                .collect();
            doc.nodes.retain(|n| !in_work.contains(&n.id()));
            // Shares mounted inside the folder follow it to its mounted ids.
            for other in doc.shares.iter_mut().filter(|l| l.id != link_id) {
                if let Some(p) = other.parent_id.filter(|p| in_work.contains(p)) {
                    other.parent_id = Some(show(p));
                }
            }
            for node in &mut doc.nodes {
                // What the share cannot hold (a local shell) stays, next to the folder.
                if subtree.contains(&node.id()) {
                    node.set_parent_id(old_parent);
                }
                // A local jump host that was inside the folder now has its mounted id.
                if let Node::Connection(Connection {
                    options: ConnectionOptions::Ssh { jump_host, .. },
                    ..
                }) = node
                {
                    if let Some(j) = jump_host.filter(|j| in_work.contains(j)) {
                        *jump_host = Some(show(j));
                    }
                }
            }
            let link = doc
                .shares
                .iter_mut()
                .find(|l| l.id == link_id)
                .ok_or_else(|| ModelError::NotFound(link_id.to_string()))?;
            link.parent_id = old_parent;
            link.overrides.extend(overrides);
            link.rdp_local.extend(rdp);
            link.confirmed_targets = targets;
            link.derived_ids = taken;
            if taken {
                link.last_error = Some(
                    "Some ids of this folder were already in use: it is shown under new ids."
                        .to_owned(),
                );
            }
            Ok(())
        })?;
        let link = store
            .document()
            .shares
            .iter()
            .find(|l| l.id == link_id)
            .cloned()
            .ok_or_else(|| AppError::not_found("This shared folder is not in the document."))?;
        let (loaded, _) = self
            .load_writable(&link)
            .map_err(|text| AppError::new(ErrorCode::Io, text))?;
        self.inner()?.mounts.insert(link_id, loaded);
        Ok(())
    }

    /// Keeps the file an owner published last as the base of the working copy, when it is
    /// still at `publish_path`, signed by the owner and of the revision the link knows.
    fn adopt_published_file(&self, link: &ShareLink) {
        let Some(path) = &link.publish_path else {
            return;
        };
        let usable = (|| {
            let bytes = transport::read_limited(std::path::Path::new(path)).ok()?;
            let share = decode(&bytes).ok()?;
            let pinned = pinned_of(link)?;
            accept(&pinned, &share, AcceptMode::Cached).ok()?;
            (share.payload.revision == link.last_revision).then_some(share)
        })();
        if let Some(share) = usable {
            if let Err(e) = write_private_atomic(&self.cache_path(link.id), &share.raw) {
                tracing::warn!(error = %e, "could not keep the published file of a share");
            }
        }
    }

    // ---- editing the working copy (owner and editor) ----

    /// Applies `op` to the nodes of a writable share's working copy. Ids in `op` are those of
    /// the merged tree; `remote` is the current `remote_map`. Returns the edited node as the
    /// merged tree shows it (`Upsert`) or `None`.
    pub fn edit_work(
        &self,
        store: &mut DocumentStore,
        remote: &BTreeMap<Uuid, RemoteNode>,
        op: WorkOp,
    ) -> Result<Option<Node>, AppError> {
        // The share the operation is about.
        let anchor = match &op {
            WorkOp::Upsert(node) => remote
                .get(&node.id())
                .or_else(|| node.parent_id().and_then(|p| remote.get(&p))),
            WorkOp::Delete(id) | WorkOp::Move { id, .. } | WorkOp::Reorder { id, .. } => {
                remote.get(id)
            }
            WorkOp::Sort(parent) => parent.and_then(|p| remote.get(&p)),
        }
        .copied()
        .filter(|r| r.writable)
        .ok_or_else(read_only)?;
        let link_id = anchor.link_id;
        // An id of the merged tree as the id inside this share.
        let src = |id: Uuid| -> Result<Uuid, AppError> {
            match remote.get(&id) {
                Some(r) if r.link_id == link_id => Ok(r.source_id),
                _ => Err(AppError::invalid_input(
                    "Items cannot be moved between a shared folder and the rest of the tree.",
                )),
            }
        };
        let work = self
            .inner()?
            .mounts
            .get(&link_id)
            .map(|l| l.nodes.to_vec())
            .ok_or_else(|| AppError::not_found("The shared folder is not loaded."))?;
        let mut cred_changes: BTreeMap<Uuid, CredentialRef> = BTreeMap::new();
        let mut rdp_changes: BTreeMap<Uuid, RdpLocal> = BTreeMap::new();
        let mut edited: Option<Uuid> = None;
        let result = match op {
            WorkOp::Upsert(mut node) => {
                let shown_id = node.id();
                let is_new = !remote.contains_key(&shown_id);
                let was_root = remote.get(&shown_id).is_some_and(|r| r.is_root);
                let source = if is_new {
                    if store.document().node(node.id()).is_some() {
                        return Err(AppError::invalid_input(
                            "Items cannot be moved between a shared folder and the rest of the tree.",
                        ));
                    }
                    if work.iter().any(|n| n.id() == node.id()) {
                        return Err(AppError::invalid_input(
                            "An item with this id already exists in the shared folder.",
                        ));
                    }
                    node.id()
                } else {
                    src(node.id())?
                };
                node.set_id(source);
                // The UI sends the mount point as the parent of the root: the root has none.
                let parent = match node.parent_id() {
                    _ if was_root => None,
                    Some(p) => Some(src(p)?),
                    None => {
                        return Err(AppError::invalid_input(
                            "A new item must be inside the shared folder.",
                        ))
                    }
                };
                node.set_parent_id(parent);
                if let Node::Connection(c) = &mut node {
                    if let ConnectionOptions::Ssh { jump_host, .. } = &mut c.options {
                        *jump_host = jump_host
                            .map(|j| {
                                src(j).map_err(|_| {
                                    AppError::invalid_input(
                                        "The jump host must be inside the shared folder.",
                                    )
                                })
                            })
                            .transpose()?;
                    }
                }
                let wanted = match &mut node {
                    Node::Folder(f) => std::mem::replace(&mut f.credential, CredentialRef::Inherit),
                    Node::Connection(c) => {
                        std::mem::replace(&mut c.credential, CredentialRef::Inherit)
                    }
                };
                // What the tree shows now: a pending host shows no credential, and must not
                // be overwritten by an unrelated edit.
                let shown = if is_new {
                    CredentialRef::Inherit
                } else {
                    let merged = self.merged(store.document())?;
                    merged
                        .document
                        .node(shown_id)
                        .map(|n| match n {
                            Node::Folder(f) => f.credential,
                            Node::Connection(c) => c.credential,
                        })
                        .unwrap_or(CredentialRef::Inherit)
                };
                if wanted != shown {
                    cred_changes.insert(source, wanted);
                }
                // Settings a share cannot carry stay with this user, per connection.
                if let Some(local) = take_rdp(&mut node) {
                    let current = store
                        .document()
                        .shares
                        .iter()
                        .find(|l| l.id == link_id)
                        .and_then(|l| l.rdp_local.get(&source).cloned())
                        .unwrap_or_default();
                    if local != current {
                        rdp_changes.insert(source, local);
                    }
                }
                edited = Some(source);
                edit(&work, |doc| doc.upsert_node(node).map(|_| ()))
            }
            WorkOp::Delete(id) => {
                let source = src(id)?;
                if remote[&id].is_root {
                    return Err(AppError::invalid_input(
                        "The shared folder itself cannot be deleted: stop sharing it instead.",
                    ));
                }
                edit(&work, |doc| doc.delete_node(source))
            }
            WorkOp::Move { id, new_parent } => {
                let source = src(id)?;
                let parent = new_parent.ok_or_else(|| {
                    AppError::invalid_input(
                        "Items cannot be moved between a shared folder and the rest of the tree.",
                    )
                })?;
                let parent = src(parent)?;
                edit(&work, |doc| doc.move_node(source, Some(parent)))
            }
            WorkOp::Reorder {
                id,
                new_parent,
                before,
                visible_order,
            } => {
                let source = src(id)?;
                let parent = new_parent.ok_or_else(|| {
                    AppError::invalid_input(
                        "Items cannot be moved between a shared folder and the rest of the tree.",
                    )
                })?;
                let parent = src(parent)?;
                let before = before.map(&src).transpose()?;
                let order: Option<Vec<Uuid>> =
                    visible_order.map(|o| o.into_iter().filter_map(|n| src(n).ok()).collect());
                edit(&work, |doc| {
                    doc.reorder(source, Some(parent), before, order.as_deref())
                })
            }
            WorkOp::Sort(parent) => {
                let parent = parent.map(&src).transpose()?;
                edit(&work, |doc| doc.sort_by_name(parent))
            }
        };
        let (nodes, ()) = result.map_err(|e| match e {
            WorkError::Model(e) => AppError::from(e),
            WorkError::Share(e) => share_error(&e),
        })?;
        self.commit_work(store, link_id, nodes, cred_changes, rdp_changes)?;
        Ok(match edited {
            Some(source) => {
                let merged = self.merged(store.document())?;
                merged
                    .document
                    .node(self.shown(store.document(), link_id, source))
                    .cloned()
            }
            None => None,
        })
    }

    /// Saves an edited working copy: the link's local metadata first (one atomic change),
    /// then the file, then the mounted copy. Nothing happens when nothing changed.
    fn commit_work(
        &self,
        store: &mut DocumentStore,
        link_id: Uuid,
        nodes: SanitizedNodes,
        cred_changes: BTreeMap<Uuid, CredentialRef>,
        rdp_changes: BTreeMap<Uuid, RdpLocal>,
    ) -> Result<(), AppError> {
        let old = self
            .inner()?
            .mounts
            .get(&link_id)
            .map(|l| l.nodes.clone())
            .ok_or_else(|| AppError::not_found("The shared folder is not loaded."))?;
        if old == nodes && cred_changes.is_empty() && rdp_changes.is_empty() {
            return Ok(());
        }
        let old_targets = targets_of(&old);
        let new_targets = targets_of(&nodes);
        let kept: BTreeSet<Uuid> = nodes.iter().map(Node::id).collect();
        let name = nodes
            .iter()
            .find(|n| n.parent_id().is_none())
            .map(|n| n.name().to_owned());
        // The file first: if the metadata then fails, the old file is put back.
        self.write_work(link_id, &nodes)?;
        let saved = store.apply_batch(|doc| {
            let link = doc
                .shares
                .iter_mut()
                .find(|l| l.id == link_id)
                .ok_or_else(|| ModelError::NotFound(link_id.to_string()))?;
            link.overrides.retain(|id, _| kept.contains(id));
            link.rdp_local.retain(|id, _| kept.contains(id));
            for (id, local) in &rdp_changes {
                if !kept.contains(id) {
                    continue;
                }
                if *local == RdpLocal::default() {
                    link.rdp_local.remove(id);
                } else {
                    link.rdp_local.insert(*id, local.clone());
                }
            }
            link.confirmed_targets.retain(|id, _| kept.contains(id));
            // Whoever edits a connection has seen its address: it is confirmed. A move alone
            // (only the folders above changed) keeps a pending host pending.
            for (id, target) in &new_targets {
                let old = old_targets.get(id);
                if old == Some(target) {
                    continue;
                }
                let moved_only = old.is_some_and(|o| {
                    ShareTarget {
                        ancestors: target.ancestors.clone(),
                        ..o.clone()
                    } == *target
                });
                if !moved_only || link.confirmed_targets.get(id) == old {
                    link.confirmed_targets.insert(*id, target.clone());
                }
            }
            for (id, credential) in &cred_changes {
                if !kept.contains(id) {
                    continue;
                }
                if *credential == CredentialRef::Inherit {
                    link.overrides.remove(id);
                } else {
                    link.overrides.insert(*id, *credential);
                }
            }
            if let Some(name) = &name {
                link.name.clone_from(name);
            }
            Ok(())
        });
        if let Err(e) = saved {
            if let Err(undo) = self.write_work(link_id, &old) {
                tracing::warn!(
                    code = undo.code.as_str(),
                    "could not restore a working copy"
                );
            }
            return Err(e.into());
        }
        if let Some(loaded) = self.inner()?.mounts.get_mut(&link_id) {
            loaded.nodes = nodes;
        }
        if self.auto_tx.send(link_id).is_err() {
            tracing::debug!("automatic publication is not running");
        }
        Ok(())
    }

    // ---- the merged tree ----

    fn mounts_of(inner: &Inner, doc: &Document) -> Vec<Mount> {
        doc.shares
            .iter()
            .filter_map(|link| {
                inner.mounts.get(&link.id).map(|loaded| Mount {
                    link: link.clone(),
                    nodes: loaded.nodes.clone(),
                })
            })
            .collect()
    }

    fn merged_with(inner: &Inner, doc: &Document) -> MergedView {
        let mut view = merge(doc, &Self::mounts_of(inner, doc));
        // Mount roots are shown after the local siblings and are not reorderable: whatever
        // order the owner had must not interleave them.
        for node in &mut view.document.nodes {
            if view.remote.get(&node.id()).is_some_and(|r| r.is_root) {
                node.set_sort_index(None);
            }
        }
        view
    }

    /// The local document plus every mounted share (see `portolano_shares::view::merge`).
    pub fn merged(&self, doc: &Document) -> Result<MergedView, AppError> {
        Ok(Self::merged_with(&*self.inner()?, doc))
    }

    /// The id the merged tree shows for node `source` of link `link_id`.
    fn shown(&self, doc: &Document, link_id: Uuid, source: Uuid) -> Uuid {
        doc.shares
            .iter()
            .find(|l| l.id == link_id)
            .map_or(source, |l| shown_id(l, source))
    }

    /// The remote nodes of `doc`'s mounted shares by their ids in the merged tree.
    pub fn remote_map(&self, doc: &Document) -> Result<BTreeMap<Uuid, RemoteNode>, AppError> {
        let inner = self.inner()?;
        let mut map = BTreeMap::new();
        for link in &doc.shares {
            let Some(loaded) = inner.mounts.get(&link.id) else {
                continue;
            };
            for node in &loaded.nodes {
                map.insert(
                    shown_id(link, node.id()),
                    RemoteNode {
                        link_id: link.id,
                        source_id: node.id(),
                        is_root: node.parent_id().is_none(),
                        writable: link.role.can_write(),
                    },
                );
            }
        }
        Ok(map)
    }

    fn summaries_with(inner: &Inner, doc: &Document, merged: &MergedView) -> Vec<ShareSummary> {
        doc.shares
            .iter()
            .map(|link| {
                let loaded = inner.mounts.get(&link.id);
                let root_node_id = match link.role {
                    ShareRole::Subscriber | ShareRole::Editor => loaded.and_then(|l| {
                        l.nodes
                            .iter()
                            .find(|n| n.parent_id().is_none())
                            .map(|n| shown_id(link, n.id()))
                    }),
                    // Owner: the working copy, or the local folder of a link not yet moved.
                    ShareRole::Owner => loaded
                        .and_then(|l| {
                            l.nodes
                                .iter()
                                .find(|n| n.parent_id().is_none())
                                .map(|n| shown_id(link, n.id()))
                        })
                        .or_else(|| {
                            link.owned
                                .and_then(|o| doc.node(o.folder_id).map(|_| o.folder_id))
                        }),
                };
                let folder_gone = link.role == ShareRole::Owner
                    && loaded.is_none()
                    && link.owned.is_some_and(|o| doc.node(o.folder_id).is_none());
                let dirty = link.role.can_write()
                    && loaded.is_some_and(|l| l.base.as_ref() != Some(&l.nodes));
                let last_error = if folder_gone {
                    Some(FOLDER_DELETED.to_owned())
                } else {
                    link.last_error.clone()
                };
                let conflicts: Vec<ShareConflict> = inner
                    .conflicts
                    .get(&link.id)
                    .into_iter()
                    .flatten()
                    .map(|c| ShareConflict {
                        id: c.id,
                        shown_id: shown_id(link, c.id),
                        mine: c.mine.clone(),
                        theirs: c.theirs.clone(),
                        base: c.base.clone(),
                    })
                    .collect();
                let status = if folder_gone {
                    ShareStatus::FolderDeleted
                } else if link.removed_with_changes {
                    ShareStatus::RemovedWithChanges
                } else if !conflicts.is_empty() {
                    ShareStatus::Conflicts
                } else if last_error.is_some() {
                    inner
                        .error_kinds
                        .get(&link.id)
                        .copied()
                        .unwrap_or(ShareStatus::Error)
                } else {
                    ShareStatus::Ok
                };
                let (signer_name, published_at) = match (link.role, loaded) {
                    (ShareRole::Owner, _) => {
                        (Some(link.owner_name.clone()), link.last_sync.clone())
                    }
                    (_, Some(l)) => (Some(l.signer_name.clone()), Some(l.published_at.clone())),
                    _ => (None, None),
                };
                let last_sync = match (&link.last_sync, inner.checked.get(&link.id)) {
                    (Some(synced), Some(checked)) if checked > synced => Some(checked.clone()),
                    (None, Some(checked)) => Some(checked.clone()),
                    (synced, _) => synced.clone(),
                };
                ShareSummary {
                    id: link.id,
                    name: link.name.clone(),
                    role: link.role,
                    root_node_id,
                    owner_name: link.owner_name.clone(),
                    fingerprint: decode_key(&link.owner_key)
                        .map(|k| fingerprint(&k))
                        .unwrap_or_default(),
                    revision: link.last_revision,
                    signer_name,
                    published_at,
                    last_sync,
                    last_error,
                    status,
                    pending_targets: merged.pending.get(&link.id).copied().unwrap_or(0),
                    pending_hosts: merged
                        .pending_hosts
                        .get(&link.id)
                        .cloned()
                        .unwrap_or_default(),
                    location: link.location.clone(),
                    publish_path: link.publish_path.clone(),
                    dirty,
                    conflicts,
                }
            })
            .collect()
    }

    pub fn summaries(&self, doc: &Document) -> Result<Vec<ShareSummary>, AppError> {
        let inner = self.inner()?;
        let merged = Self::merged_with(&inner, doc);
        Ok(Self::summaries_with(&inner, doc, &merged))
    }

    fn summary_of(&self, doc: &Document, link_id: Uuid) -> Result<ShareSummary, AppError> {
        self.summaries(doc)?
            .into_iter()
            .find(|s| s.id == link_id)
            .ok_or_else(|| AppError::not_found("This shared folder is not in the document."))
    }

    /// `doc_get`.
    pub fn document_view(&self, doc: &Document) -> Result<DocumentView, AppError> {
        let inner = self.inner()?;
        let merged = Self::merged_with(&inner, doc);
        let shares = Self::summaries_with(&inner, doc, &merged);
        Ok(DocumentView {
            schema_version: merged.document.schema_version,
            remote_nodes: merged
                .remote
                .iter()
                .filter(|(_, r)| !r.writable)
                .map(|(id, r)| {
                    (
                        *id,
                        RemoteNodeInfo {
                            link_id: r.link_id,
                            is_root: r.is_root,
                        },
                    )
                })
                .collect(),
            nodes: merged.document.nodes,
            shares,
        })
    }

    // ---- guards ----

    /// Links whose mount point is `folder_id` or a local folder below it.
    pub fn links_under(&self, doc: &Document, folder_id: Uuid) -> Vec<Uuid> {
        let mut folders: BTreeSet<Uuid> = BTreeSet::from([folder_id]);
        loop {
            let before = folders.len();
            for node in &doc.nodes {
                if node.is_folder() && node.parent_id().is_some_and(|p| folders.contains(&p)) {
                    folders.insert(node.id());
                }
            }
            if folders.len() == before {
                break;
            }
        }
        doc.shares
            .iter()
            .filter(|l| l.parent_id.is_some_and(|p| folders.contains(&p)))
            .map(|l| l.id)
            .collect()
    }

    /// Moves a mount root under another local folder (`None`: the root of the tree).
    pub fn move_mount_root(
        &self,
        store: &mut DocumentStore,
        root: RemoteNode,
        new_parent: Option<Uuid>,
    ) -> Result<(), AppError> {
        if !root.is_root {
            return Err(read_only());
        }
        if let Some(parent) = new_parent {
            match store.document().node(parent) {
                Some(node) if node.is_folder() => {}
                Some(_) => {
                    return Err(AppError::invalid_input(
                        "A shared folder can only be moved into a folder.",
                    ))
                }
                None => return Err(AppError::not_found("The destination folder was not found.")),
            }
        }
        store.apply_batch(|doc| {
            let link = doc
                .shares
                .iter_mut()
                .find(|l| l.id == root.link_id)
                .ok_or_else(|| ModelError::NotFound(root.link_id.to_string()))?;
            link.parent_id = new_parent;
            Ok(())
        })?;
        Ok(())
    }

    /// After a credential was deleted from the vault: local choices that pointed at it go.
    pub fn forget_credential(
        &self,
        store: &mut DocumentStore,
        credential_id: Uuid,
    ) -> Result<(), ModelError> {
        let gone = CredentialRef::Id { id: credential_id };
        let used = store
            .document()
            .shares
            .iter()
            .any(|l| l.overrides.values().any(|c| *c == gone));
        if !used {
            return Ok(());
        }
        store.apply_batch(|doc| {
            for link in &mut doc.shares {
                link.overrides.retain(|_, c| *c != gone);
            }
            Ok(())
        })
    }

    // ---- credentials and targets ----

    /// The user's own credential choice for a remote node (stored by its source id).
    pub fn set_credential(&self, node_id: Uuid, credential: CredentialRef) -> Result<(), AppError> {
        self.with_store(|store| {
            let remote = self.remote_map(store.document())?;
            let node = remote.get(&node_id).ok_or_else(|| {
                AppError::invalid_input("Only items of a shared folder have a local credential.")
            })?;
            store.apply_batch(|doc| {
                let link = doc
                    .shares
                    .iter_mut()
                    .find(|l| l.id == node.link_id)
                    .ok_or_else(|| ModelError::NotFound(node.link_id.to_string()))?;
                if credential == CredentialRef::Inherit {
                    link.overrides.remove(&node.source_id);
                } else {
                    link.overrides.insert(node.source_id, credential);
                }
                Ok(())
            })?;
            Ok(())
        })
    }

    /// Whether the connection `node_id` (an id of the merged tree) waits for its host to be
    /// confirmed, so no credential reaches it yet.
    pub fn is_pending_target(&self, node_id: Uuid) -> Result<bool, AppError> {
        self.with_store(|store| {
            Ok(self
                .summaries(store.document())?
                .iter()
                .any(|s| s.pending_hosts.iter().any(|h| h.node_id == node_id)))
        })
    }

    /// Accepts the current target of every connection of a share: from now on the credential
    /// choices (and inheritance) reach them.
    pub fn confirm_targets(&self, link_id: Uuid, revision: u64) -> Result<(), AppError> {
        self.with_store(|store| {
            // The user confirms what they saw: a newer version (a sync in between) is not it.
            let seen = store
                .document()
                .shares
                .iter()
                .find(|l| l.id == link_id)
                .map(|l| l.last_revision);
            if seen.is_some_and(|r| r != revision) {
                return Err(AppError::new(
                    ErrorCode::Conflict,
                    "The shared folder changed since you looked at it: review it again.",
                ));
            }
            let targets = {
                let inner = self.inner()?;
                let loaded = inner
                    .mounts
                    .get(&link_id)
                    .ok_or_else(|| AppError::not_found("This shared folder is not available."))?;
                targets_of(&loaded.nodes)
            };
            store.apply_batch(|doc| {
                let link = doc
                    .shares
                    .iter_mut()
                    .find(|l| l.id == link_id)
                    .ok_or_else(|| ModelError::NotFound(link_id.to_string()))?;
                link.confirmed_targets = targets;
                Ok(())
            })?;
            Ok(())
        })
    }

    // ---- previews and subscriptions ----

    pub async fn preview(&self, location: ShareLocation) -> Result<SharePreview, AppError> {
        let fetched = transport::fetch(&location, &Validator::None)
            .await
            .map_err(|e| transport_error(&e))?;
        let Fetched::Bytes { data, validator } = fetched else {
            return Err(AppError::internal("the share was not read"));
        };
        // Decoding (signature) and sanitising cost CPU on a file up to 5 MiB: not on the runtime.
        let (share, outcome) = tauri::async_runtime::spawn_blocking(move || {
            let share = decode(&data).map_err(|e| share_error(&e))?;
            first_pin(&share).map_err(|e| AppError::invalid_input(e.to_string()))?;
            let outcome = sanitize(share.payload.nodes.clone()).map_err(|e| share_error(&e))?;
            Ok::<_, AppError>((share, outcome))
        })
        .await
        .map_err(|_| AppError::internal("the share could not be read"))??;
        let owner = decode_key(&share.payload.owner.key).ok_or_else(|| {
            AppError::invalid_input("The owner of this shared folder is invalid.")
        })?;
        let (folders, connections) = count_kinds(&outcome.nodes);
        let preview = SharePreview {
            preview_id: Uuid::new_v4(),
            name: root_name(&outcome),
            owner_name: named(&share.payload.owner.name),
            fingerprint: fingerprint(&owner),
            revision: share.payload.revision,
            folders,
            connections,
            skipped: outcome.skipped.clone(),
            adjusted: outcome.adjusted.clone(),
            hosts: outcome
                .nodes
                .iter()
                .filter_map(|n| match n {
                    Node::Connection(c) => Some(pending_host(c.id, c)),
                    Node::Folder(_) => None,
                })
                .collect(),
        };
        let mut inner = self.inner()?;
        inner.previews.push_back(Preview {
            id: preview.preview_id,
            location,
            validator,
            share,
            outcome,
        });
        while inner.previews.len() > MAX_PREVIEWS {
            inner.previews.pop_front();
        }
        Ok(preview)
    }

    pub fn subscribe(
        &self,
        preview_id: Uuid,
        parent_id: Option<Uuid>,
    ) -> Result<ShareSummary, AppError> {
        let (share, outcome, location, validator) = {
            let inner = self.inner()?;
            let preview = inner
                .previews
                .iter()
                .find(|p| p.id == preview_id)
                .ok_or_else(|| {
                    AppError::not_found("The preview was not found or has expired: open it again.")
                })?;
            (
                preview.share.clone(),
                preview.outcome.clone(),
                preview.location.clone(),
                preview.validator.clone(),
            )
        };
        let payload = &share.payload;
        // The user saw this share in the preview: its current targets are accepted.
        let confirmed_targets = targets_of(&outcome.nodes);
        let link = ShareLink {
            id: Uuid::new_v4(),
            share_id: payload.share_id,
            name: root_name(&outcome),
            role: ShareRole::Subscriber,
            location: Some(location),
            publish_path: None,
            parent_id,
            owner_name: named(&payload.owner.name),
            owner_key: payload.owner.key.clone(),
            last_revision: payload.revision,
            editors_version: payload.editors.version,
            last_sync: Some(now_rfc3339()),
            last_error: None,
            overrides: BTreeMap::new(),
            rdp_local: BTreeMap::new(),
            derived_ids: false,
            editor_key: None,
            theirs_revision: 0,
            removed_with_changes: false,
            confirmed_targets,
            owned: None,
        };
        let summary = self.with_store(|store| {
            let doc = store.document();
            if let Some(parent) = parent_id {
                if self.remote_map(doc)?.contains_key(&parent) {
                    return Err(read_only());
                }
                match doc.node(parent) {
                    Some(node) if node.is_folder() => {}
                    Some(_) => {
                        return Err(AppError::invalid_input(
                            "A shared folder can only be added into a folder.",
                        ))
                    }
                    None => {
                        return Err(AppError::not_found("The destination folder was not found."))
                    }
                }
            }
            if doc.shares.iter().any(|l| l.share_id == link.share_id) {
                return Err(AppError::new(
                    ErrorCode::Conflict,
                    "You already have this shared folder.",
                ));
            }
            let path = self.cache_path(link.id);
            write_private_atomic(&path, &share.raw).map_err(|_| {
                AppError::new(ErrorCode::Io, "The shared folder could not be saved.")
            })?;
            let saved = store.apply_batch(|doc| {
                doc.shares.push(link.clone());
                Ok(())
            });
            if let Err(e) = saved {
                self.remove_cache(link.id);
                return Err(e.into());
            }
            let mut inner = self.inner()?;
            inner.mounts.insert(
                link.id,
                Loaded {
                    nodes: outcome.nodes.clone(),
                    base: None,
                    signer_name: named(&payload.signer_name),
                    published_at: clean_text(&payload.published_at),
                },
            );
            inner.validators.insert(link.id, validator);
            inner.previews.retain(|p| p.id != preview_id);
            drop(inner);
            self.summary_of(store.document(), link.id)
        })?;
        Ok(summary)
    }

    /// Removes the link (a subscribed share disappears from the tree; for an owner, the folder
    /// stays and the file is left where it is) and the cached copy.
    pub fn unsubscribe(&self, link_id: Uuid) -> Result<(), AppError> {
        let mut restored = false;
        let mut writable = false;
        self.with_store(|store| {
            let Some(link) = store
                .document()
                .shares
                .iter()
                .find(|l| l.id == link_id)
                .cloned()
            else {
                return Err(AppError::not_found(
                    "This shared folder is not in the document.",
                ));
            };
            if link.removed_with_changes {
                return Err(AppError::new(
                    ErrorCode::Conflict,
                    "Save or discard the unpublished changes of this shared folder first.",
                ));
            }
            writable = link.role.can_write();
            let mounted = if writable {
                self.inner()?.mounts.get(&link_id).map(|l| l.nodes.clone())
            } else {
                None
            };
            restored = mounted.is_some();
            // The restore and the removal of the link are one change.
            store.apply_batch(|doc| {
                if let Some(nodes) = &mounted {
                    restore_working_copy(doc, &link, nodes)?;
                }
                doc.shares.retain(|l| l.id != link_id);
                Ok(())
            })?;
            let mut inner = self.inner()?;
            inner.mounts.remove(&link_id);
            inner.validators.remove(&link_id);
            inner.checked.remove(&link_id);
            inner.error_kinds.remove(&link_id);
            inner.sync_gates.remove(&link_id);
            inner.link_locks.remove(&link_id);
            inner.vault_waiting.remove(&link_id);
            Ok(())
        })?;
        self.remove_cache(link_id);
        self.remove_prev(link_id);
        self.remove_theirs(link_id);
        self.clear_conflicts(link_id);
        let work = self.work_path(link_id);
        if writable && !restored && work.exists() {
            // Not restored (damaged or unloaded): keep the file for a manual rescue.
            if let Err(e) = std::fs::rename(&work, work.with_extension("json.damaged")) {
                tracing::warn!(error = %e, "could not set a working copy aside");
            }
        } else {
            self.remove_work(link_id);
        }
        Ok(())
    }

    /// The unpublished changes of a link whose editing was withdrawn, as a new local folder
    /// (fresh ids: the shared folder is still mounted).
    pub fn removed_save(&self, link_id: Uuid) -> Result<(), AppError> {
        self.with_store(|store| {
            let link = self.removed_link(store, link_id)?;
            let WorkRead::Valid(nodes) = self.read_work(link_id) else {
                return Err(AppError::not_found(
                    "The unpublished changes are no longer available.",
                ));
            };
            let (fresh_link, fresh) = with_fresh_ids(&link, &nodes);
            store.apply_batch(|doc| {
                restore_working_copy(doc, &fresh_link, &fresh)?;
                if let Some(l) = doc.shares.iter_mut().find(|l| l.id == link_id) {
                    l.removed_with_changes = false;
                }
                Ok(())
            })?;
            self.remove_work(link_id);
            Ok(())
        })
    }

    /// Throws the unpublished changes of a link whose editing was withdrawn away.
    pub fn removed_discard(&self, link_id: Uuid) -> Result<(), AppError> {
        self.with_store(|store| {
            self.removed_link(store, link_id)?;
            store.apply_batch(|doc| {
                if let Some(l) = doc.shares.iter_mut().find(|l| l.id == link_id) {
                    l.removed_with_changes = false;
                }
                Ok(())
            })?;
            self.remove_work(link_id);
            Ok(())
        })
    }

    fn removed_link(&self, store: &DocumentStore, link_id: Uuid) -> Result<ShareLink, AppError> {
        store
            .document()
            .shares
            .iter()
            .find(|l| l.id == link_id)
            .filter(|l| l.removed_with_changes)
            .cloned()
            .ok_or_else(|| {
                AppError::not_found("This shared folder has no unpublished changes to resolve.")
            })
    }

    // ---- publishing ----

    /// Signs `nodes` with a vault identity. Needs the unlocked vault; nothing is written here,
    /// so a failure leaves everything as it was.
    fn sign_share(
        &self,
        signer: Signer,
        share_id: Uuid,
        revision: u64,
        owner: Option<KeyEntry>,
        editors: EditorsSource,
        nodes: Vec<Node>,
    ) -> Result<(Vec<u8>, IdentityRecord), AppError> {
        let (record, secret) = {
            let vault = lock_vault_mutex(&self.vault)?;
            // Passive: sync and the automatic publishes sign in the background, and that must
            // not keep the vault from locking.
            let record = vault
                .identities_passive()?
                .into_iter()
                .find(|r| match &signer {
                    Signer::Any => true,
                    Signer::Identity(id) => r.id == *id,
                    Signer::Key(key) => VerifyingKey::from_bytes(&r.public_key)
                        .is_ok_and(|k| encode_key(&k) == *key),
                })
                .ok_or_else(|| {
                    AppError::not_found("There is no signing identity: create one first.")
                })?;
            let secret = vault.identity_secret(record.id)?;
            (record, secret)
        };
        let own_key = VerifyingKey::from_bytes(&record.public_key)
            .map_err(|_| AppError::internal("the identity key is not valid"))?;
        // The signing key only exists for the signature: dropped right after.
        let signing = Identity::from_secret(record.id, &record.name, &secret);
        drop(secret);
        let editors = match editors {
            EditorsSource::Resign { version, keys } => EditorList {
                version,
                owner_signature: sign_editors(share_id, version, &keys, &signing),
                keys,
            },
            EditorsSource::Keep(list) => list,
        };
        let payload = SharePayload {
            share_id,
            name: nodes
                .iter()
                .find(|n| n.parent_id().is_none())
                .map(|n| n.name().to_owned())
                .unwrap_or_default(),
            revision,
            published_at: now_rfc3339(),
            signer_name: record.name.clone(),
            owner: owner.unwrap_or_else(|| KeyEntry::new(&record.name, &own_key)),
            editors,
            nodes,
        };
        let bytes = match encode(&payload, &signing) {
            Ok(bytes) => bytes,
            Err(ShareError::TooLarge) => {
                return Err(AppError::invalid_input(
                    "This folder is too large to share (5 MiB limit).",
                ))
            }
            Err(e) => return Err(share_error(&e)),
        };
        Ok((bytes, record))
    }

    fn write_share_file(path: &str, bytes: &[u8]) -> Result<(), AppError> {
        transport::write_atomic(std::path::Path::new(path), bytes)
            .map_err(|_| AppError::new(ErrorCode::Io, "The share file could not be written."))
    }

    /// Fails when the folder no longer holds what was signed (it was edited while the vault was
    /// signing): publishing the old content would silently drop that edit.
    fn unchanged_since_signing(
        doc: &Document,
        folder_id: Uuid,
        signed: &[Node],
    ) -> Result<(), AppError> {
        let current = prepare_for_publish(doc, folder_id).map_err(|e| share_error(&e))?;
        if current != signed {
            return Err(AppError::new(
                ErrorCode::Conflict,
                "The folder changed while it was being published. Try again.",
            ));
        }
        Ok(())
    }

    /// First publication of the local folder `folder_id` to `path`. The folder then moves to
    /// its working copy; if that fails the share is published all the same, and the move is
    /// tried again at the next start.
    pub fn publish(&self, folder_id: Uuid, path: &str) -> Result<ShareSummary, AppError> {
        let summary = self.publish_local(folder_id, path)?;
        let moved = self.with_store(|store| self.migrate_owner(store, summary.id));
        if let Err(e) = moved {
            tracing::warn!(code = e.code.as_str(), "{}", e.message);
            self.set_error(summary.id, ShareStatus::Error, &e.message);
        }
        self.with_store(|store| self.summary_of(store.document(), summary.id))
    }

    /// The publication itself: the link points at the local folder (the first version of
    /// shared folders); `migrate_owner` moves it afterwards.
    pub(crate) fn publish_local(
        &self,
        folder_id: Uuid,
        path: &str,
    ) -> Result<ShareSummary, AppError> {
        let path = path.trim();
        if path.is_empty() {
            return Err(AppError::invalid_input(
                "Choose where to save the share file.",
            ));
        }
        let _one_at_a_time = self.publish_gate.lock().map_err(poisoned)?;
        // The checks that can fail the user early; they are repeated, together with the
        // insert of the link, in the one critical section at the end.
        let check = |doc: &Document| -> Result<(), AppError> {
            // First: an owner's folder keeps its id in its working copy, so it is also in the
            // merged tree.
            if doc
                .shares
                .iter()
                .any(|l| l.owned.is_some_and(|o| o.folder_id == folder_id))
            {
                return Err(AppError::new(
                    ErrorCode::Conflict,
                    "This folder is already shared.",
                ));
            }
            if self.remote_map(doc)?.contains_key(&folder_id) {
                return Err(read_only());
            }
            match doc.node(folder_id) {
                Some(node) if node.is_folder() => {}
                Some(_) => return Err(AppError::invalid_input("Only a folder can be shared.")),
                None => return Err(AppError::not_found("The folder was not found.")),
            }
            Ok(())
        };
        let nodes = self.with_store(|store| {
            let doc = store.document();
            check(doc)?;
            // The local document: mounted shares below this folder are not published again.
            prepare_for_publish(doc, folder_id).map_err(|e| share_error(&e))
        })?;
        let share_id = Uuid::new_v4();
        // Signing runs without the store lock: what was signed is compared again under it.
        let signed = nodes.clone();
        let (bytes, record) = self.sign_share(
            Signer::Any,
            share_id,
            1,
            None,
            EditorsSource::Resign {
                version: 1,
                keys: Vec::new(),
            },
            nodes,
        )?;
        let owner_key = portolano_shares::identity::encode_key(
            &VerifyingKey::from_bytes(&record.public_key)
                .map_err(|_| AppError::internal("the identity key is not valid"))?,
        );
        // Re-check and insert under one lock: a folder deleted or shared meanwhile leaves
        // nothing behind. The file is written after, without the lock (a slow network folder
        // must not block the app); the gate keeps other publications out until then.
        let link_id = Uuid::new_v4();
        self.with_store(|store| {
            check(store.document())?;
            Self::unchanged_since_signing(store.document(), folder_id, &signed)?;
            let name = store
                .document()
                .node(folder_id)
                .map(|n| n.name().to_owned())
                .unwrap_or_default();
            let link = ShareLink {
                id: link_id,
                share_id,
                name,
                role: ShareRole::Owner,
                location: None,
                publish_path: Some(path.to_owned()),
                parent_id: None,
                owner_name: record.name.clone(),
                owner_key: owner_key.clone(),
                last_revision: 1,
                editors_version: 1,
                last_sync: Some(now_rfc3339()),
                last_error: None,
                overrides: BTreeMap::new(),
                rdp_local: BTreeMap::new(),
                derived_ids: false,
                editor_key: None,
                theirs_revision: 0,
                removed_with_changes: false,
                confirmed_targets: BTreeMap::new(),
                owned: Some(OwnedShare {
                    folder_id,
                    identity_id: record.id,
                }),
            };
            store.apply_batch(|doc| {
                doc.shares.push(link);
                Ok(())
            })?;
            Ok(())
        })?;
        if let Err(e) = Self::write_share_file(path, &bytes) {
            // No file, no link: the folder can be published again.
            let removed = self.with_store(|store| {
                store.apply_batch(|doc| {
                    doc.shares.retain(|l| l.id != link_id);
                    Ok(())
                })?;
                Ok(())
            });
            if removed.is_err() {
                self.set_error(link_id, ShareStatus::Error, &e.message);
            }
            return Err(e);
        }
        self.write_base(link_id, &bytes);
        self.with_store(|store| self.summary_of(store.document(), link_id))
    }

    /// Keeps the signed file as the base of the working copy (best effort: without it the
    /// working copy simply counts as changed).
    fn write_base(&self, link_id: Uuid, bytes: &[u8]) {
        if let Err(e) = write_private_atomic(&self.cache_path(link_id), bytes) {
            tracing::warn!(error = %e, "could not keep the published file of a share");
        }
    }

    /// Publishes the current content of an owned folder again: revision + 1, same path.
    pub fn republish(&self, link_id: Uuid) -> Result<ShareSummary, AppError> {
        self.republish_with(link_id, None)
    }

    /// [`Self::republish`], optionally changing the editor list first: the list then gets
    /// `version + 1` and a new owner signature, in the same publication.
    fn republish_with(
        &self,
        link_id: Uuid,
        change: Option<&EditorsChange<'_>>,
    ) -> Result<ShareSummary, AppError> {
        let opts = PublishOpts {
            force: true,
            change,
            ..PublishOpts::default()
        };
        if let Cycle::Conflicts = self.publish_recorded(link_id, &opts)? {
            return Err(AppError::new(
                ErrorCode::Conflict,
                "Others changed the same items: choose which changes to keep first.",
            ));
        }
        self.with_store(|store| self.summary_of(store.document(), link_id))
    }

    /// Publishes the unpublished changes of an owned or edited folder now (what happens on its
    /// own a few seconds after an edit). Nothing to publish is not an error.
    pub fn publish_now(&self, link_id: Uuid) -> Result<ShareSummary, AppError> {
        let opts = PublishOpts {
            record: true,
            ..PublishOpts::default()
        };
        self.publish_recorded(link_id, &opts)?;
        self.with_store(|store| self.summary_of(store.document(), link_id))
    }

    /// Settles the conflicts of a link with the user's answers and publishes the result.
    pub fn resolve(
        &self,
        link_id: Uuid,
        choices: BTreeMap<Uuid, Choice>,
    ) -> Result<ShareSummary, AppError> {
        let pending: BTreeSet<Uuid> = self
            .inner()?
            .conflicts
            .get(&link_id)
            .into_iter()
            .flatten()
            .map(|c| c.id)
            .collect();
        if pending.is_empty() {
            return Err(AppError::invalid_input("There is nothing to resolve."));
        }
        if choices.keys().any(|id| !pending.contains(id)) {
            return Err(AppError::invalid_input(
                "An answer is about an item that is not in conflict.",
            ));
        }
        let opts = PublishOpts {
            choices,
            record: true,
            ..PublishOpts::default()
        };
        self.publish_recorded(link_id, &opts)?;
        self.with_store(|store| self.summary_of(store.document(), link_id))
    }

    /// The lock that serializes the publications and the decision of the syncs of a link.
    fn link_lock(&self, id: Uuid) -> Result<Arc<Mutex<()>>, AppError> {
        Ok(Arc::clone(self.inner()?.link_locks.entry(id).or_default()))
    }

    fn publish_recorded(&self, id: Uuid, opts: &PublishOpts<'_>) -> Result<Cycle, AppError> {
        let lock = self.link_lock(id)?;
        let _held = lock.lock().map_err(poisoned)?;
        self.publish_held(id, opts)
    }

    /// [`Self::publish_recorded`] with the link lock already held. A failure is kept in the link
    /// (`opts.record`) and a locked vault is remembered, so it is tried again once unlocked.
    fn publish_held(&self, id: Uuid, opts: &PublishOpts<'_>) -> Result<Cycle, AppError> {
        let mut result = Ok(Cycle::Retry);
        // A second round when someone else wrote the file while this one was being prepared.
        for _ in 0..2 {
            result = self.publish_cycle(id, opts);
            if !matches!(result, Ok(Cycle::Retry)) {
                break;
            }
        }
        if matches!(result, Ok(Cycle::Retry)) {
            result = Err(AppError::new(
                ErrorCode::Conflict,
                "The shared file keeps changing. It will be tried again.",
            ));
        }
        match &result {
            Err(e) => {
                let locked = e.code == ErrorCode::VaultLocked;
                if locked {
                    if let Ok(mut inner) = self.inner() {
                        inner.vault_waiting.insert(id);
                    }
                }
                if opts.record {
                    let text = if locked {
                        VAULT_LOCKED_TEXT
                    } else {
                        &e.message
                    };
                    self.set_error(id, ShareStatus::Error, text);
                }
            }
            Ok(_) => {
                if let Ok(mut inner) = self.inner() {
                    inner.vault_waiting.remove(&id);
                }
            }
        }
        result
    }

    /// One round: look at the file, merge, sign, write, and only then save the result as the
    /// new base. The file is written before the local state is committed: a crash in between
    /// leaves a file that the next sync finds equal to the working copy and adopts.
    fn publish_cycle(&self, id: Uuid, opts: &PublishOpts<'_>) -> Result<Cycle, AppError> {
        let (link, work, base) = self.with_store(|store| {
            self.migrate_owner(store, id)?;
            let link = store
                .document()
                .shares
                .iter()
                .find(|l| l.id == id)
                .cloned()
                .ok_or_else(|| AppError::not_found("This shared folder is not in the document."))?;
            if !link.role.can_write() {
                return Err(AppError::invalid_input(
                    "You cannot change this shared folder.",
                ));
            }
            if opts.force && link.role != ShareRole::Owner {
                return Err(AppError::invalid_input(
                    "You do not own this shared folder.",
                ));
            }
            let inner = self.inner()?;
            let loaded = inner
                .mounts
                .get(&id)
                .ok_or_else(|| AppError::not_found("The shared folder was deleted."))?;
            Ok((link, loaded.nodes.clone(), loaded.base.clone()))
        })?;
        let unconfirmed = self.unconfirmed(id);
        // The base of the merge: the last confirmed file while my last publication is not.
        let loaded_base = base.clone();
        let base = self.merge_base(id, base);
        // A newer file kept apart (or my unconfirmed publication) is looked at again even when
        // nothing of mine is left to publish.
        if !opts.force && link.theirs_revision == 0 && !unconfirmed && base.as_ref() == Some(&work)
        {
            return Ok(Cycle::Nothing);
        }
        let path = match (&link.publish_path, &link.location) {
            (Some(p), _) => PathBuf::from(p),
            (None, Some(ShareLocation::Path { value })) => PathBuf::from(value),
            _ => return Err(AppError::invalid_input(
                "Changes can only be saved to a shared file on this computer or a network folder.",
            )),
        };
        let settle = self.settle.lock().map_or(SETTLE, |d| *d);
        let wait = || {
            std::thread::sleep(settle);
            #[cfg(test)]
            if let Some(hook) = self.while_settling.lock().ok().and_then(|mut h| h.take()) {
                hook();
            }
        };
        let target = Self::read_target(&link, &path, &wait)?;
        // A file the owner cannot sanitise (an editor signed it) is overwritten like garbage.
        let sanitized = match &target {
            Target::Found(share) => Some(sanitize(share.payload.nodes.clone())),
            _ => None,
        };
        let (target, theirs_nodes) = match (target, sanitized) {
            (Target::Found(share), Some(Err(_))) if link.role == ShareRole::Owner => {
                (Target::Unusable(share.raw, 0), None)
            }
            (_, Some(Err(e))) => return Err(share_error(&e)),
            (target, Some(Ok(o))) => (target, Some(o.nodes)),
            (target, _) => (target, None),
        };
        let found: Option<(&SignedShare, SanitizedNodes)> = match (&target, theirs_nodes) {
            (Target::Found(share), Some(nodes)) => Some((share, nodes)),
            _ => None,
        };
        let file_revision = match &target {
            Target::Unusable(_, floor) => *floor,
            _ => found.as_ref().map_or(0, |(s, _)| s.payload.revision),
        };
        // My last publication is confirmed when the file is that very file.
        let mine_stands = unconfirmed
            && found
                .as_ref()
                .is_some_and(|(s, _)| self.cached_payload_hash(id) == Some(s.payload_sha256));
        let base = if mine_stands {
            self.remove_prev(id);
            loaded_base
        } else {
            base
        };
        if mine_stands && !opts.force && link.theirs_revision == 0 && base.as_ref() == Some(&work) {
            return Ok(Cycle::Nothing);
        }
        // Newer: someone published since the base, or the base is lost or different, or my
        // last publication was overwritten by another one with the same number.
        let newer = found.as_ref().is_some_and(|(s, theirs)| {
            s.payload.revision > link.last_revision
                || (s.payload.revision == link.last_revision
                    && ((unconfirmed && !mine_stands)
                        || !base.as_ref().is_some_and(|b| same_nodes(b, theirs))))
        });
        let merged = match (&found, newer) {
            (Some((share, theirs)), true) => {
                let m = match &base {
                    // shortcut: a node deleted by one side before the base was lost is asked
                    // about again; upgrade by keeping a second copy of the base.
                    None if share.payload.revision != link.last_revision => {
                        merge3_lost_base(&work, theirs, &opts.choices)
                    }
                    // The same revision as the one last seen: the file is the base.
                    None => merge3(theirs, &work, theirs, &opts.choices),
                    Some(base) => merge3(base, &work, theirs, &opts.choices),
                };
                if !m.conflicts.is_empty() {
                    return self.hold_conflicts(&link, share, m.conflicts);
                }
                if has_cycle(&m.nodes) {
                    return Err(AppError::new(
                        ErrorCode::Conflict,
                        "The changes cannot be combined: they would put a folder inside itself.",
                    ));
                }
                let merged = sanitize(m.nodes).map_err(|e| share_error(&e))?.nodes;
                if same_nodes(&merged, theirs) && !opts.force && opts.change.is_none() {
                    // Nothing of mine is left: the file is already the result. An editor that
                    // is no longer listed just follows it (the next sync makes it a subscriber).
                    if !may_sign(&link, &share.payload.editors) {
                        return Ok(Cycle::Nothing);
                    }
                    self.commit_publish(&link, share, &work, theirs.clone(), false)?;
                    return Ok(Cycle::Done);
                }
                merged
            }
            _ => work.clone(),
        };
        let revision = link
            .last_revision
            .max(link.theirs_revision)
            .max(file_revision)
            .checked_add(1)
            .ok_or_else(|| AppError::internal("the revision cannot grow any more"))?;
        let (signer, owner, editors) = if link.role == ShareRole::Owner {
            let owned = link
                .owned
                .ok_or_else(|| AppError::invalid_input("You do not own this shared folder."))?;
            let mut keys = self.current_editors(&link)?;
            let mut version = link.editors_version;
            if let Some(change) = opts.change {
                change(&mut keys)?;
                version = version.checked_add(1).ok_or_else(|| {
                    AppError::internal("the list of editors cannot grow any more")
                })?;
            }
            (
                Signer::Identity(owned.identity_id),
                None,
                EditorsSource::Resign { version, keys },
            )
        } else {
            let list = match &found {
                Some((share, _)) => share.payload.editors.clone(),
                None => self
                    .cached_editors(id)
                    .filter(|l| l.version >= link.editors_version)
                    .ok_or_else(|| {
                        AppError::new(ErrorCode::Io, "The shared file could not be found.")
                    })?,
            };
            let key = link
                .editor_key
                .clone()
                .filter(|_| may_sign(&link, &list))
                .ok_or_else(|| {
                    AppError::new(
                        ErrorCode::Conflict,
                        "You can no longer edit this shared folder.",
                    )
                })?;
            let owner = match &found {
                Some((share, _)) => Some(share.payload.owner.clone()),
                None => decode_key(&link.owner_key).map(|k| KeyEntry::new(&link.owner_name, &k)),
            };
            (Signer::Key(key), owner, EditorsSource::Keep(list))
        };
        let (bytes, _) = self.sign_share(
            signer,
            link.share_id,
            revision,
            owner,
            editors,
            merged.to_vec(),
        )?;
        #[cfg(test)]
        self.run_before_write();
        // The rename only happens if the file is still what was read; a writer that got in
        // first makes this round start again (and merge with what it wrote).
        let wrote =
            transport::write_atomic_if(&path, &bytes, || Self::target_unchanged(&path, &target));
        match wrote {
            Ok(true) => {}
            Ok(false) => return Ok(Cycle::Retry),
            Err(e) => {
                tracing::warn!(error = %e, "could not write a share file");
                let err = AppError::new(ErrorCode::Io, "The share file could not be written.");
                self.set_error(id, ShareStatus::Error, &err.message);
                return Err(err);
            }
        }
        // Still ours? Otherwise another writer replaced it right away: look again.
        let written = transport::read_limited(&path)
            .ok()
            .and_then(|b| decode(&b).ok())
            .filter(|s| s.raw == bytes);
        let Some(written) = written else {
            return Ok(Cycle::Retry);
        };
        self.commit_publish(&link, &written, &work, merged, true)?;
        Ok(Cycle::Done)
    }

    /// The share file as it is now, checked like a cached copy (its revision is compared by the
    /// caller). A file that is not there is not an error: it is written again.
    fn read_target(link: &ShareLink, path: &Path, wait: &dyn Fn()) -> Result<Target, AppError> {
        let stamp = |p: &Path| std::fs::metadata(p).map(|m| (m.len(), m.modified().ok()));
        let before = match stamp(path) {
            Ok(stamp) => stamp,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Target::Missing),
            Err(_) => {
                return Err(AppError::new(
                    ErrorCode::Io,
                    "The share file could not be read.",
                ))
            }
        };
        let bytes = transport::read_limited(path).map_err(|e| transport_error(&e))?;
        let share = match decode(&bytes) {
            Ok(share) => share,
            // A newer format or a different folder is somebody's real file, never overwritten.
            Err(e @ ShareError::UnsupportedVersion(_)) => return Err(share_error(&e)),
            Err(_) => {
                // Half written by a sync client? Only a file that stays as it is is replaced.
                wait();
                if stamp(path).ok() != Some(before) {
                    return Err(AppError::new(
                        ErrorCode::Conflict,
                        "The shared file is being written. It will be tried again.",
                    ));
                }
                return Ok(Target::Unusable(bytes, 0));
            }
        };
        let mut pinned = pinned_of(link).ok_or_else(|| {
            AppError::invalid_input("The owner of this shared folder cannot be verified.")
        })?;
        pinned.last_revision = 0;
        match accept(&pinned, &share, AcceptMode::Cached) {
            Ok(()) => Ok(Target::Found(Box::new(share))),
            Err(Rejection::WrongShare) => Err(AppError::new(
                ErrorCode::InvalidInput,
                Rejection::WrongShare.to_string(),
            )),
            Err(rejection) if link.role == ShareRole::Owner => {
                // A removed editor's file may carry a revision a subscriber already pinned: when
                // an owner-signed list still vouches for the signer, the next revision must
                // go above it (the jump limit bounds how far it can be).
                let floor = if matches!(
                    rejection,
                    Rejection::EditorsRollback | Rejection::UnknownSigner
                ) {
                    pinned.editors_version = 0;
                    pinned.last_revision = link.last_revision;
                    accept(&pinned, &share, AcceptMode::Cached)
                        .map_or(0, |()| share.payload.revision)
                } else {
                    0
                };
                Ok(Target::Unusable(bytes, floor))
            }
            Err(e) => Err(AppError::new(ErrorCode::InvalidInput, e.to_string())),
        }
    }

    /// Whether the file at `path` is still the one that was read (`seen`).
    fn target_unchanged(path: &Path, seen: &Target) -> bool {
        match seen {
            Target::Missing => matches!(
                std::fs::metadata(path),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound
            ),
            Target::Found(share) => {
                transport::read_limited(path).is_ok_and(|bytes| bytes == share.raw)
            }
            Target::Unusable(seen, _) => transport::read_limited(path).is_ok_and(|b| b == *seen),
        }
    }

    /// The editor list of the cached copy of a link.
    fn cached_editors(&self, id: Uuid) -> Option<EditorList> {
        let bytes = transport::read_limited(&self.cache_path(id)).ok()?;
        decode(&bytes).ok().map(|s| s.payload.editors)
    }

    /// Keeps the file that is now at the target (`share`) as the new base. An edit made while
    /// the publication ran stays (on top of the published result) and is published next.
    fn commit_publish(
        &self,
        link: &ShareLink,
        share: &SignedShare,
        snapshot: &SanitizedNodes,
        merged: SanitizedNodes,
        own: bool,
    ) -> Result<(), AppError> {
        let id = link.id;
        let (more, redo) = self.with_store(|store| {
            let current = self
                .inner()?
                .mounts
                .get(&id)
                .map(|l| l.nodes.clone())
                .ok_or_else(|| AppError::not_found("The shared folder was deleted."))?;
            let (nodes, redo) = if current == *snapshot {
                (merged.clone(), false)
            } else {
                match rebase(snapshot, &current, &merged) {
                    Some(nodes) => (nodes, false),
                    // The edit made meanwhile cannot be put on top: the published result stays.
                    None => (merged.clone(), true),
                }
            };
            if nodes != current {
                self.write_work(id, &nodes)?;
            }
            if own {
                // Until the file is read back as mine, the last confirmed one stays the base
                // (two writers can end up with the same revision number).
                if !self.unconfirmed(id) {
                    if let Ok(bytes) = transport::read_limited(&self.cache_path(id)) {
                        if let Err(e) = write_private_atomic(&self.prev_path(id), &bytes) {
                            tracing::warn!(error = %e, "could not keep the last confirmed copy");
                        }
                    }
                }
            } else {
                self.remove_prev(id);
            }
            self.write_base(id, &share.raw);
            self.remove_theirs(id);
            self.clear_conflicts(id);
            let name = merged
                .iter()
                .find(|n| n.parent_id().is_none())
                .map(|n| n.name().to_owned());
            store.apply_batch(|doc| {
                if let Some(l) = doc.shares.iter_mut().find(|l| l.id == id) {
                    l.last_revision = share.payload.revision;
                    l.editors_version = l.editors_version.max(share.payload.editors.version);
                    l.last_sync = Some(now_rfc3339());
                    l.last_error = None;
                    l.theirs_revision = 0;
                    if let Some(name) = &name {
                        l.name.clone_from(name);
                    }
                    if l.role == ShareRole::Owner {
                        l.owner_name = named(&share.payload.owner.name);
                    }
                }
                Ok(())
            })?;
            let mut inner = self.inner()?;
            let more = nodes != merged;
            inner.mounts.insert(
                id,
                Loaded {
                    nodes,
                    base: Some(merged),
                    signer_name: named(&share.payload.signer_name),
                    published_at: clean_text(&share.payload.published_at),
                },
            );
            // The file changed: the next sync reads it again.
            inner.validators.remove(&id);
            inner.error_kinds.remove(&id);
            Ok((more, redo))
        })?;
        if more && self.auto_tx.send(id).is_err() {
            tracing::debug!("automatic publication is not running");
        }
        if redo {
            return Err(AppError::new(
                ErrorCode::Conflict,
                "The folder changed while you were editing: your last change was not kept. Please redo it.",
            ));
        }
        Ok(())
    }

    /// Both sides changed the same items: nothing is written. The newer file is kept apart and
    /// the conflicts are saved, so they survive a restart.
    fn hold_conflicts(
        &self,
        link: &ShareLink,
        share: &SignedShare,
        conflicts: Vec<Conflict>,
    ) -> Result<Cycle, AppError> {
        let id = link.id;
        self.write_conflicts(id, &conflicts)?;
        self.with_store(|store| {
            if !self.keep_theirs(store, id, share)? {
                return Err(AppError::new(
                    ErrorCode::Io,
                    "The new version could not be saved on this computer.",
                ));
            }
            let mut inner = self.inner()?;
            inner.conflicts.insert(id, conflicts);
            inner.error_kinds.remove(&id);
            Ok(())
        })?;
        Ok(Cycle::Conflicts)
    }

    /// Saves a newer file apart from the working copy and remembers that it was seen (its editor
    /// list is trusted from now on). `false`: it could not be saved.
    fn keep_theirs(
        &self,
        store: &mut DocumentStore,
        id: Uuid,
        share: &SignedShare,
    ) -> Result<bool, AppError> {
        if write_private_atomic(&self.theirs_path(id), &share.raw).is_err() {
            return Ok(false);
        }
        let revision = share.payload.revision;
        let editors_version = share.payload.editors.version;
        store.apply_batch(|doc| {
            if let Some(link) = doc.shares.iter_mut().find(|l| l.id == id) {
                link.theirs_revision = revision;
                link.editors_version = link.editors_version.max(editors_version);
                link.last_sync = Some(now_rfc3339());
                link.last_error = None;
            }
            Ok(())
        })?;
        Ok(true)
    }

    #[cfg(test)]
    fn run_before_write(&self) {
        let hook = self.before_write.lock().ok().and_then(|mut h| h.take());
        if let Some(hook) = hook {
            hook();
        }
    }

    /// Tests: runs `hook` once, right before the next share file is written.
    #[cfg(test)]
    pub(crate) fn set_before_write(&self, hook: impl Fn() + Send + 'static) {
        if let Ok(mut slot) = self.before_write.lock() {
            *slot = Some(Box::new(hook));
        }
    }

    // ---- editors (owner only) ----

    /// The editor list of the last published file of an owned link: the kept base, else the
    /// published file itself. Without either, only the first (empty) list can be assumed.
    fn current_editors(&self, link: &ShareLink) -> Result<Vec<KeyEntry>, AppError> {
        // Only a file the owner key vouches for (the list is signed by it) is believed.
        let from_file = |path: &std::path::Path| {
            let share = decode(&transport::read_limited(path).ok()?).ok()?;
            let mut pinned = pinned_of(link)?;
            pinned.last_revision = 0;
            accept(&pinned, &share, AcceptMode::Cached).ok()?;
            Some(share.payload.editors.keys)
        };
        let published = link.publish_path.as_deref().map(std::path::Path::new);
        if let Some(keys) = from_file(&self.cache_path(link.id)).or_else(|| from_file(published?)) {
            return Ok(keys);
        }
        if link.editors_version <= 1 {
            return Ok(Vec::new());
        }
        Err(AppError::new(
            ErrorCode::Io,
            "The list of editors could not be read: publish the folder again first.",
        ))
    }

    fn owned_link(&self, link_id: Uuid) -> Result<ShareLink, AppError> {
        let link = self.with_store(|store| {
            store
                .document()
                .shares
                .iter()
                .find(|l| l.id == link_id)
                .cloned()
                .ok_or_else(|| AppError::not_found("This shared folder is not in the document."))
        })?;
        if link.role != ShareRole::Owner {
            return Err(AppError::new(ErrorCode::InvalidInput, NOT_OWNER));
        }
        Ok(link)
    }

    /// Who may edit a share you own.
    pub fn editors(&self, link_id: Uuid) -> Result<Vec<EditorInfo>, AppError> {
        let link = self.owned_link(link_id)?;
        Ok(self
            .current_editors(&link)?
            .iter()
            .filter_map(editor_info)
            .collect())
    }

    /// Reads a public code and says who it names, after the checks `editor_add` repeats: not
    /// the owner's own key, not already an editor.
    pub fn editor_preview(&self, link_id: Uuid, code: &str) -> Result<EditorInfo, AppError> {
        let link = self.owned_link(link_id)?;
        let entry = new_editor(&link, code)?;
        not_listed(&self.current_editors(&link)?, &entry)?;
        editor_info(&entry).ok_or_else(|| AppError::internal("the editor key is not valid"))
    }

    /// Adds the person named by `code` as an editor and publishes the new list (needs the
    /// unlocked vault).
    pub fn editor_add(&self, link_id: Uuid, code: &str) -> Result<Vec<EditorInfo>, AppError> {
        let link = self.owned_link(link_id)?;
        let entry = new_editor(&link, code)?;
        self.republish_with(
            link_id,
            Some(&|keys| {
                not_listed(keys, &entry)?;
                keys.push(entry.clone());
                Ok(())
            }),
        )?;
        self.editors(link_id)
    }

    /// Removes the editor with this public key (standard base64) and publishes the new list.
    pub fn editor_remove(&self, link_id: Uuid, key: &str) -> Result<Vec<EditorInfo>, AppError> {
        self.owned_link(link_id)?;
        self.republish_with(
            link_id,
            Some(&|keys| {
                let before = keys.len();
                keys.retain(|k| k.key != key);
                if keys.len() == before {
                    return Err(AppError::not_found("This person is not an editor."));
                }
                Ok(())
            }),
        )?;
        self.editors(link_id)
    }

    // ---- syncing ----

    /// Syncs one subscribed share (`Some`) or all of them (`None`). A share that cannot be
    /// reached or fails a check keeps what it had and gets a `last_error`; that is not an
    /// error of this call. Returns the summaries of the shares that were synced.
    pub async fn sync(
        self: &Arc<Self>,
        link_id: Option<Uuid>,
    ) -> Result<Vec<ShareSummary>, AppError> {
        self.refresh_identity_keys();
        let ids = self.with_store(|store| {
            let links = &store.document().shares;
            match link_id {
                Some(id) => {
                    if links.iter().any(|l| l.id == id) {
                        Ok(vec![id])
                    } else {
                        Err(AppError::not_found(
                            "This shared folder is not in the document.",
                        ))
                    }
                }
                None => Ok(links
                    .iter()
                    .filter(|l| {
                        l.location.is_some()
                            || (l.role == ShareRole::Owner && l.publish_path.is_some())
                    })
                    .map(|l| l.id)
                    .collect()),
            }
        })?;
        // All at once: a share on a server that does not answer only delays itself.
        let mut tasks = tokio::task::JoinSet::new();
        for id in ids.iter().copied() {
            let service = Arc::clone(self);
            tasks.spawn(async move { service.sync_gated(id).await });
        }
        let mut changed = false;
        while let Some(joined) = tasks.join_next().await {
            match joined {
                Ok(Ok(c)) => changed |= c,
                Ok(Err(e)) => {
                    tracing::warn!(code = e.code.as_str(), "share sync failed: {}", e.message)
                }
                Err(e) => tracing::warn!("share sync task ended abnormally: {e}"),
            }
        }
        if changed {
            self.emit_changed();
        }
        self.with_store(|store| {
            let all = self.summaries(store.document())?;
            Ok(all.into_iter().filter(|s| ids.contains(&s.id)).collect())
        })
    }

    /// `sync_one` behind the link's gate (a manual sync waits for the periodic one).
    async fn sync_gated(self: &Arc<Self>, id: Uuid) -> Result<bool, AppError> {
        let gate = Arc::clone(self.inner()?.sync_gates.entry(id).or_default());
        let _held = gate.lock().await;
        self.sync_one(id).await
    }

    /// Whether anything the UI shows changed. The fetch is async; what follows runs under the
    /// link lock, so it never overlaps a publication.
    async fn sync_one(self: &Arc<Self>, id: Uuid) -> Result<bool, AppError> {
        let (link, previous, has_mount) = self
            .with_store(|store| {
                let Some(link) = store.document().shares.iter().find(|l| l.id == id) else {
                    return Ok(None);
                };
                let inner = self.inner()?;
                Ok(Some((
                    link.clone(),
                    inner.validators.get(&id).cloned().unwrap_or_default(),
                    inner.mounts.contains_key(&id),
                )))
            })?
            .ok_or_else(|| AppError::not_found("This shared folder is not in the document."))?;
        // An owner reads the file it publishes (an editor may have published there).
        let location = match (&link.role, &link.location, &link.publish_path) {
            (ShareRole::Owner, _, Some(path)) if has_mount => ShareLocation::Path {
                value: path.clone(),
            },
            (ShareRole::Owner, ..) => return Ok(false),
            (_, Some(location), _) => location.clone(),
            _ => return Ok(false),
        };
        let fetched = transport::fetch(&location, &previous).await;
        let service = Arc::clone(self);
        tokio::task::spawn_blocking(move || service.sync_decide(id, fetched))
            .await
            .map_err(|_| AppError::internal("the sync task ended abnormally"))?
    }

    /// What a fetched file means for the link: take it, publish on top of it, or keep it apart.
    fn sync_decide(
        &self,
        id: Uuid,
        fetched: Result<Fetched, TransportError>,
    ) -> Result<bool, AppError> {
        let lock = self.link_lock(id)?;
        let _held = lock.lock().map_err(poisoned)?;
        let state = self.with_store(|store| {
            let Some(link) = store.document().shares.iter().find(|l| l.id == id) else {
                return Ok(None);
            };
            let inner = self.inner()?;
            let loaded = inner.mounts.get(&id);
            Ok(Some((
                link.clone(),
                loaded.is_some(),
                loaded.is_some_and(|l| l.base.as_ref() != Some(&l.nodes)),
                inner.conflicts.contains_key(&id),
            )))
        })?;
        let Some((link, has_mount, dirty, conflicted)) = state else {
            return Ok(false);
        };
        let (data, validator) = match fetched {
            Err(e) => {
                let kind = if e.is_offline() {
                    ShareStatus::Offline
                } else {
                    ShareStatus::Error
                };
                return self.record_error(id, kind, &e.to_string());
            }
            Ok(Fetched::NotModified) => {
                self.mark_checked(id)?;
                return if link.role.can_write() && dirty && !conflicted {
                    self.publish_after_sync(id)
                } else {
                    Ok(false)
                };
            }
            Ok(Fetched::Bytes { data, validator }) => (data, validator),
        };
        // A newer revision kept apart (unpublished changes) counts as seen; the base cache then
        // is not what the same revision must match.
        let cached_hash = if has_mount && link.theirs_revision == 0 {
            self.cached_payload_hash(id)
        } else {
            None
        };
        let mut seen = link.clone();
        seen.last_revision = seen.last_revision.max(seen.theirs_revision);
        let unconfirmed = link.role.can_write() && self.unconfirmed(id);
        match check_update(&seen, &data, has_mount, cached_hash, unconfirmed) {
            Err(text) => self.record_error(id, ShareStatus::Rejected, &text),
            Ok(Checked::Collision) => {
                // My last publication was replaced by another one with the same number: merge
                // against the last confirmed file and publish the next revision.
                self.inner()?.validators.remove(&id);
                if conflicted {
                    return Ok(false);
                }
                self.publish_after_sync(id)
            }
            Ok(Checked::Same) => {
                if unconfirmed {
                    // The file read back is mine: the publication is confirmed.
                    self.remove_prev(id);
                }
                let changed = self.record_same(id, validator, link.last_error.is_some())?;
                if link.role.can_write() && dirty && !conflicted {
                    return Ok(self.publish_after_sync(id)? || changed);
                }
                Ok(changed)
            }
            Ok(Checked::New(update)) => {
                // Unpublished changes: publish on top of the new file (a merge), unless this
                // installation is no longer allowed to edit.
                if link.role.can_write() && dirty && may_sign(&link, &update.share.payload.editors)
                {
                    self.inner()?.validators.remove(&id);
                    return self.publish_after_sync(id);
                }
                self.apply_update(id, *update, validator)
            }
        }
    }

    /// The automatic publication that follows a sync of a link with unpublished changes. A
    /// failure is kept in the link; it is not an error of the sync.
    fn publish_after_sync(&self, id: Uuid) -> Result<bool, AppError> {
        let opts = PublishOpts {
            record: true,
            ..PublishOpts::default()
        };
        match self.publish_held(id, &opts) {
            Ok(Cycle::Nothing) => Ok(false),
            Ok(_) => Ok(true),
            Err(e) => {
                tracing::debug!(
                    code = e.code.as_str(),
                    "publication after a sync did not finish"
                );
                Ok(true)
            }
        }
    }

    fn mark_checked(&self, id: Uuid) -> Result<(), AppError> {
        self.inner()?.checked.insert(id, now_rfc3339());
        Ok(())
    }

    /// The same revision again: nothing to mount, but a recovered share loses its error.
    fn record_same(
        &self,
        id: Uuid,
        validator: Validator,
        had_error: bool,
    ) -> Result<bool, AppError> {
        {
            let mut inner = self.inner()?;
            inner.validators.insert(id, validator);
            inner.checked.insert(id, now_rfc3339());
            inner.error_kinds.remove(&id);
        }
        if !had_error {
            return Ok(false);
        }
        self.with_store(|store| {
            store.apply_batch(|doc| {
                if let Some(link) = doc.shares.iter_mut().find(|l| l.id == id) {
                    link.last_error = None;
                    link.last_sync = Some(now_rfc3339());
                }
                Ok(())
            })?;
            Ok(true)
        })
    }

    /// Keeps the cache and the mounted tree, remembers why the sync failed.
    fn record_error(&self, id: Uuid, kind: ShareStatus, text: &str) -> Result<bool, AppError> {
        let kind_changed = {
            let mut inner = self.inner()?;
            inner.validators.remove(&id);
            inner.error_kinds.insert(id, kind) != Some(kind)
        };
        self.with_store(|store| {
            let current = store
                .document()
                .shares
                .iter()
                .find(|l| l.id == id)
                .map(|l| l.last_error.clone());
            let Some(current) = current else {
                return Ok(false);
            };
            if current.as_deref() == Some(text) {
                return Ok(kind_changed);
            }
            store.apply_batch(|doc| {
                if let Some(link) = doc.shares.iter_mut().find(|l| l.id == id) {
                    link.last_error = Some(text.to_owned());
                }
                Ok(())
            })?;
            Ok(true)
        })
    }

    /// Best effort `record_error` for paths that already return their own error.
    fn set_error(&self, id: Uuid, kind: ShareStatus, text: &str) {
        if let Err(e) = self.record_error(id, kind, text) {
            tracing::warn!(code = e.code.as_str(), "could not record a share error");
        }
    }

    /// Takes an accepted file. Everything is decided and done in one critical section of the
    /// store, which is also where `edit_work` runs: an edit can never slip in between the
    /// "has unpublished changes" check and the swap of the copies.
    ///
    /// - subscriber: the new content is mounted; listed as an editor, the link becomes an editor
    ///   (same ids, so overrides and confirmed targets stay valid);
    /// - editor without changes: base and working copy move to the new revision;
    /// - editor with changes: only the remote copy is kept (`theirs`), the working copy stays;
    /// - editor no longer listed: back to subscriber; unpublished changes stay on disk until
    ///   the user saves or discards them.
    fn apply_update(
        &self,
        id: Uuid,
        update: Update,
        validator: Validator,
    ) -> Result<bool, AppError> {
        enum Done {
            Gone,
            Applied,
            CannotSave,
        }
        let payload = &update.share.payload;
        let kept: BTreeSet<Uuid> = update.outcome.nodes.iter().map(Node::id).collect();
        let name = root_name(&update.outcome);
        let done = self.with_store(|store| {
            let Some(link) = store.document().shares.iter().find(|l| l.id == id).cloned() else {
                return Ok(Done::Gone);
            };
            let was_editor = link.role == ShareRole::Editor;
            let writable = link.role.can_write();
            let is_owner = link.role == ShareRole::Owner;
            // An editor stays one while the key it was made editor with is listed.
            let candidates = match (&link.editor_key, was_editor) {
                (Some(key), true) => vec![key.clone()],
                _ => self.identity_keys(),
            };
            let mine = if is_owner {
                None
            } else {
                listed_key(candidates, &payload.editors.keys)
            };
            let unpublished: Option<Vec<Node>> = self
                .inner()?
                .mounts
                .get(&id)
                .filter(|l| writable && l.base.as_ref() != Some(&l.nodes))
                .map(|l| l.nodes.to_vec());
            let dirty = unpublished.is_some();
            let keeps_editing =
                is_owner || (mine.is_some() && (was_editor || !link.removed_with_changes));
            if dirty && keeps_editing {
                if !self.keep_theirs(store, id, &update.share)? {
                    return Ok(Done::CannotSave);
                }
                let mut inner = self.inner()?;
                inner.validators.insert(id, validator.clone());
                inner.checked.remove(&id);
                inner.error_kinds.remove(&id);
                return Ok(Done::Applied);
            }
            let lost_changes = dirty && !keeps_editing;
            // Crash-safe order: the old working copy goes first (when it is not to be kept),
            // then the cached file, then the link.
            match &unpublished {
                Some(work) if lost_changes => self.write_work(id, work)?,
                _ if writable => self.remove_work(id),
                _ => {}
            }
            self.remove_theirs(id);
            self.remove_prev(id);
            if write_private_atomic(&self.cache_path(id), &update.share.raw).is_err() {
                return Ok(Done::CannotSave);
            }
            store.apply_batch(|doc| {
                if let Some(link) = doc.shares.iter_mut().find(|l| l.id == id) {
                    link.name = name.clone();
                    link.last_revision = payload.revision;
                    link.editors_version = payload.editors.version;
                    link.last_sync = Some(now_rfc3339());
                    link.last_error = None;
                    link.theirs_revision = 0;
                    link.removed_with_changes |= lost_changes;
                    link.role = if is_owner {
                        ShareRole::Owner
                    } else if keeps_editing {
                        ShareRole::Editor
                    } else {
                        ShareRole::Subscriber
                    };
                    link.editor_key = mine.clone().filter(|_| keeps_editing);
                    // Choices about nodes that no longer exist are dropped, unless the kept
                    // changes may still need them.
                    if !link.removed_with_changes {
                        link.overrides.retain(|node, _| kept.contains(node));
                        link.confirmed_targets.retain(|node, _| kept.contains(node));
                    }
                }
                Ok(())
            })?;
            let mut inner = self.inner()?;
            inner.mounts.insert(
                id,
                Loaded {
                    nodes: update.outcome.nodes.clone(),
                    base: keeps_editing.then(|| update.outcome.nodes.clone()),
                    signer_name: named(&payload.signer_name),
                    published_at: clean_text(&payload.published_at),
                },
            );
            inner.validators.insert(id, validator.clone());
            inner.checked.remove(&id);
            inner.error_kinds.remove(&id);
            inner.conflicts.remove(&id);
            Ok(Done::Applied)
        })?;
        match done {
            Done::Applied => Ok(true),
            Done::Gone => {
                // Unsubscribed while the file was being fetched.
                self.remove_cache(id);
                Ok(false)
            }
            Done::CannotSave => self.record_error(
                id,
                ShareStatus::Error,
                "The new version could not be saved on this computer.",
            ),
        }
    }

    // ---- background sync ----

    /// Syncs everything at start-up and then every 15 minutes, until [`ShareService::shutdown`],
    /// and publishes edited folders ([`ShareService::auto_worker`]). Never blocks the caller.
    pub fn spawn_periodic(self: &Arc<Self>) {
        let service = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::select! {
                    () = service.stop.notified() => break,
                    result = service.sync(None) => {
                        if let Err(e) = result {
                            tracing::warn!(code = e.code.as_str(), "periodic share sync failed: {}", e.message);
                        }
                    }
                }
                tokio::select! {
                    () = service.stop.notified() => break,
                    () = tokio::time::sleep(SYNC_INTERVAL) => {}
                }
            }
        });
        if let Some(rx) = self.take_auto_rx() {
            tauri::async_runtime::spawn(Arc::clone(self).auto_worker(rx));
        }
    }

    /// Stops the background tasks (application exit).
    pub fn shutdown(&self) {
        self.stop.notify_one();
        self.stop_auto.notify_one();
    }

    fn take_auto_rx(&self) -> Option<UnboundedReceiver<Uuid>> {
        self.auto_rx.lock().ok().and_then(|mut rx| rx.take())
    }

    #[cfg(test)]
    pub(crate) fn set_auto_delay(&self, delay: Duration) {
        if let Ok(mut d) = self.auto_delay.lock() {
            *d = delay;
        }
    }

    #[cfg(test)]
    pub(crate) fn set_while_settling(&self, hook: impl Fn() + Send + 'static) {
        if let Ok(mut slot) = self.while_settling.lock() {
            *slot = Some(Box::new(hook));
        }
    }

    #[cfg(test)]
    pub(crate) fn set_settle(&self, settle: Duration) {
        if let Ok(mut d) = self.settle.lock() {
            *d = settle;
        }
    }

    #[cfg(test)]
    pub(crate) fn start_auto(self: &Arc<Self>) {
        if let Some(rx) = self.take_auto_rx() {
            tokio::spawn(Arc::clone(self).auto_worker(rx));
        }
    }

    /// Publishes a link on its own: `auto_delay` after its last edit (edits close together are
    /// one publication, but never later than `AUTO_MAX_PAUSES` pauses after the first one), and
    /// again once the vault is unlocked when it was locked at the time. A failure is tried
    /// again after a growing wait. Every publication runs in its own task, so a folder that
    /// does not answer (a network share that is gone) does not hold up the others.
    async fn auto_worker(self: Arc<Self>, mut edits: UnboundedReceiver<Uuid>) {
        use tokio::time::Instant;
        struct Slot {
            first: Instant,
            due: Instant,
        }
        let mut slots: BTreeMap<Uuid, Slot> = BTreeMap::new();
        let mut running: BTreeSet<Uuid> = BTreeSet::new();
        let mut failures: BTreeMap<Uuid, usize> = BTreeMap::new();
        let (done_tx, mut done_rx) = tokio::sync::mpsc::unbounded_channel::<(Uuid, AutoResult)>();
        let mut poll = tokio::time::interval(VAULT_POLL);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let next = slots
                .iter()
                .filter(|(id, _)| !running.contains(*id))
                .map(|(_, slot)| slot.due)
                .min();
            tokio::select! {
                () = self.stop_auto.notified() => break,
                edit = edits.recv() => {
                    let Some(id) = edit else { break };
                    let delay = self.auto_delay.lock().map_or(AUTO_DELAY, |d| *d);
                    let now = Instant::now();
                    failures.remove(&id);
                    let slot = slots.entry(id).or_insert(Slot { first: now, due: now });
                    slot.due = (now + delay).min(slot.first + delay * AUTO_MAX_PAUSES);
                }
                () = async {
                    match next {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                } => {
                    let now = Instant::now();
                    let ready: Vec<Uuid> = slots
                        .iter()
                        .filter(|(id, slot)| slot.due <= now && !running.contains(*id))
                        .map(|(id, _)| *id)
                        .collect();
                    for id in ready {
                        slots.remove(&id);
                        // A link that was removed meanwhile has nothing left to publish.
                        if !self.inner().is_ok_and(|i| i.mounts.contains_key(&id)) {
                            continue;
                        }
                        running.insert(id);
                        let service = Arc::clone(&self);
                        let done = done_tx.clone();
                        tokio::task::spawn_blocking(move || {
                            let result = service.auto_publish(id);
                            if done.send((id, result)).is_err() {
                                tracing::debug!("automatic publication was stopped");
                            }
                        });
                    }
                }
                finished = done_rx.recv() => {
                    let Some((id, result)) = finished else { break };
                    running.remove(&id);
                    match result {
                        AutoResult::Nothing => { failures.remove(&id); }
                        AutoResult::Changed => {
                            failures.remove(&id);
                            self.emit_changed();
                        }
                        // The vault poll brings it back once the vault is unlocked.
                        AutoResult::VaultLocked => self.emit_changed(),
                        AutoResult::Failed => {
                            let tries = failures.entry(id).or_insert(0);
                            let wait = AUTO_BACKOFF[(*tries).min(AUTO_BACKOFF.len() - 1)];
                            *tries += 1;
                            let at = Instant::now() + wait;
                            slots.entry(id).or_insert(Slot { first: at, due: at });
                            self.emit_changed();
                        }
                        AutoResult::Gone => { failures.remove(&id); }
                    }
                }
                _ = poll.tick() => {
                    // The vault is only looked at when a link is waiting for it.
                    let waiting = self.inner().is_ok_and(|i| !i.vault_waiting.is_empty());
                    let unlocked = waiting && lock_vault_mutex(&self.vault).is_ok_and(|v| v.is_unlocked());
                    if unlocked {
                        let waiting = self
                            .inner()
                            .map(|mut inner| std::mem::take(&mut inner.vault_waiting))
                            .unwrap_or_default();
                        for id in waiting {
                            let now = Instant::now();
                            slots.entry(id).or_insert(Slot { first: now, due: now });
                        }
                    }
                }
            }
        }
    }

    fn auto_publish(&self, id: Uuid) -> AutoResult {
        let opts = PublishOpts {
            record: true,
            ..PublishOpts::default()
        };
        match self.publish_recorded(id, &opts) {
            Ok(Cycle::Nothing) => AutoResult::Nothing,
            Ok(_) => AutoResult::Changed,
            Err(e) => {
                tracing::debug!(
                    code = e.code.as_str(),
                    "automatic publication did not finish"
                );
                match e.code {
                    ErrorCode::VaultLocked => AutoResult::VaultLocked,
                    ErrorCode::NotFound => AutoResult::Gone,
                    _ => AutoResult::Failed,
                }
            }
        }
    }
}

/// How an automatic publication ended.
enum AutoResult {
    Nothing,
    Changed,
    VaultLocked,
    /// Tried again later, after a wait.
    Failed,
    /// The link was removed meanwhile.
    Gone,
}

/// `nodes` with new ids everywhere (parents and jump hosts follow) and `link` with the local
/// choices moved to them, for a copy that lives next to the original.
fn with_fresh_ids(link: &ShareLink, nodes: &[Node]) -> (ShareLink, Vec<Node>) {
    let fresh: BTreeMap<Uuid, Uuid> = nodes.iter().map(|n| (n.id(), Uuid::new_v4())).collect();
    let mut nodes = nodes.to_vec();
    for node in &mut nodes {
        node.set_parent_id(node.parent_id().and_then(|p| fresh.get(&p).copied()));
        node.set_id(fresh[&node.id()]);
        if let Node::Connection(Connection {
            options: ConnectionOptions::Ssh { jump_host, .. },
            ..
        }) = node
        {
            *jump_host = jump_host.and_then(|j| fresh.get(&j).copied());
        }
    }
    let mut link = link.clone();
    link.overrides = link
        .overrides
        .iter()
        .filter_map(|(id, c)| Some((*fresh.get(id)?, *c)))
        .collect();
    link.rdp_local = link
        .rdp_local
        .iter()
        .filter_map(|(id, r)| Some((*fresh.get(id)?, r.clone())))
        .collect();
    link.confirmed_targets = link
        .confirmed_targets
        .iter()
        .filter_map(|(id, t)| {
            let mut t = t.clone();
            t.jump_host = t.jump_host.and_then(|j| fresh.get(&j).copied());
            t.ancestors = t
                .ancestors
                .iter()
                .filter_map(|a| fresh.get(a).copied())
                .collect();
            Some((*fresh.get(id)?, t))
        })
        .collect();
    (link, nodes)
}

/// Before an owner or editor link goes away its working copy becomes a local folder again
/// (under the mount point), so no edit is lost. Credentials and the per-connection RDP
/// settings come back from the link; other links and jump hosts that pointed into the share
/// follow the nodes to their local ids.
fn restore_working_copy(
    doc: &mut Document,
    link: &ShareLink,
    nodes: &[Node],
) -> Result<(), ModelError> {
    let link_id = link.id;
    let ids: BTreeSet<Uuid> = nodes.iter().map(Node::id).collect();
    let parent = link
        .parent_id
        .filter(|p| doc.node(*p).is_some_and(Node::is_folder));
    if nodes.iter().any(|n| doc.node(n.id()).is_some()) {
        return Err(ModelError::InvalidInput(
            "A folder with the same ids is already in the document.".to_owned(),
        ));
    }
    let targets = targets_of(nodes);
    let back = |id: Uuid| ids.iter().find(|i| shown_id(link, **i) == id).copied();
    for node in &mut doc.nodes {
        if let Node::Connection(Connection {
            options: ConnectionOptions::Ssh { jump_host, .. },
            ..
        }) = node
        {
            if let Some(j) = jump_host.and_then(back) {
                *jump_host = Some(j);
            }
        }
    }
    for other in doc.shares.iter_mut().filter(|l| l.id != link_id) {
        if let Some(p) = other.parent_id.and_then(back) {
            other.parent_id = Some(p);
        }
    }
    for node in nodes {
        let mut node = node.clone();
        if node.parent_id().is_none() {
            node.set_parent_id(parent);
        }
        let credential = link
            .overrides
            .get(&node.id())
            .copied()
            .unwrap_or(CredentialRef::Inherit);
        match &mut node {
            Node::Folder(f) => f.credential = credential,
            Node::Connection(c) => {
                c.credential = credential;
                // A host nobody confirmed here must not get a credential from the old link.
                if targets.get(&c.id) != link.confirmed_targets.get(&c.id) {
                    c.credential = CredentialRef::None;
                }
                if let Some(local) = link.rdp_local.get(&c.id) {
                    put_rdp(c, local);
                }
            }
        }
        doc.nodes.push(node);
    }
    Ok(())
}
