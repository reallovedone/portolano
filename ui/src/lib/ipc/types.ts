// TypeScript mirror of the Rust contract types.
// JSON convention (see crates/core-model/src/lib.rs): camelCase fields, internally tagged
// enums with a "type" property, plain camelCase strings for enums without data,
// optional values always present as null.

export type Uuid = string;
export type SessionId = Uuid;

// ---- core-model: errors ----

export type ErrorCode =
  | "vault_locked"
  | "auth_failed"
  | "host_unreachable"
  | "host_key_mismatch"
  | "not_found"
  | "invalid_input"
  | "io"
  | "unsupported"
  | "internal"
  /** The user dismissed a credential prompt (not an error to report). */
  | "cancelled"
  /** A host that used encryption before offers none now: the connection was refused. */
  | "security_downgrade"
  /** The user dismissed the Touch ID / Windows Hello request of quick unlock. */
  | "quick_unlock_cancelled"
  /** The biometric check failed or quick unlock could not open the vault: use the password. */
  | "quick_unlock_failed"
  /** Quick unlock holds no key (unlock with the password first). */
  | "quick_unlock_not_ready"
  /** The item belongs to a shared folder and cannot be changed here. */
  | "read_only"
  /** The request clashes with the current state (already subscribed, identity exists, ...). */
  | "conflict";

export interface AppError {
  code: ErrorCode;
  message: string;
}

// ---- core-model: document ----

export interface Document {
  schemaVersion: number;
  nodes: Node[];
}

/** What `doc_get` returns: the document with the shared folders mounted, plus what they are. */
export interface DocumentView extends Document {
  shares: ShareSummary[];
  /** Nodes that belong to a shared folder (read-only), by id. */
  remoteNodes: Record<Uuid, RemoteNodeInfo>;
}

export interface RemoteNodeInfo {
  linkId: Uuid;
  /** The mount root (the only remote node that can be moved, to another local folder). */
  isRoot: boolean;
}

export type ShareRole = "subscriber" | "owner" | "editor";

/**
 * Why a share needs attention (hosts to confirm are counted apart, in `pendingTargets`).
 * `removedWithChanges`: editing was withdrawn while unpublished changes were kept.
 * `conflicts`: both sides changed the same items; nothing is published until they are resolved.
 */
export type ShareStatus = "ok" | "offline" | "rejected" | "error" | "folderDeleted" | "removedWithChanges" | "conflicts";

export type ShareLocation = { type: "path"; value: string } | { type: "url"; value: string };

export interface ShareSummary {
  /** The link id (not the share id). */
  id: Uuid;
  name: string;
  role: ShareRole;
  /** The mounted root (subscriber) or the published folder (owner). */
  rootNodeId: Uuid | null;
  ownerName: string;
  fingerprint: string;
  revision: number;
  signerName: string | null;
  publishedAt: string | null;
  lastSync: string | null;
  lastError: string | null;
  status: ShareStatus;
  /** Connections whose target is new or changed and not confirmed yet. */
  pendingTargets: number;
  /** Those connections, one entry each: what the user is asked to confirm. */
  pendingHosts: PendingHost[];
  location: ShareLocation | null;
  publishPath: string | null;
  /** Owner or editor: the working copy differs from the last published version. */
  dirty: boolean;
  /** Items both sides changed in different ways; empty unless `status` is `conflicts`. */
  conflicts: ShareConflict[];
}

/** Which side wins when resolving a conflict. */
export type ShareChoice = "mine" | "theirs";

/** One item changed on both sides; `null` means it does not exist on that side. */
export interface ShareConflict {
  /** The id inside the share: the key of the choices of `shareResolve`. */
  id: Uuid;
  /** The id in the merged tree. */
  shownId: Uuid;
  mine: Node | null;
  theirs: Node | null;
  base: Node | null;
}

/** A connection of a shared folder whose host is new or changed and not confirmed yet. */
export interface PendingHost {
  nodeId: Uuid;
  name: string;
  /** `ssh`, `rdp`, `vnc`, `web`, or `local`. */
  protocol: string;
  host: string;
  port: number | null;
  username: string | null;
}

export interface SharePreview {
  previewId: Uuid;
  name: string;
  ownerName: string;
  fingerprint: string;
  revision: number;
  folders: number;
  connections: number;
  /** Names of the connections that were left out. */
  skipped: string[];
  /** Names of the connections whose unsafe settings were switched off (certificate check, NLA,
   * clipboard sharing, Kerberos KDC). */
  adjusted: string[];
  /** Every connection of the share with its target; subscribing confirms all of them. */
  hosts: PendingHost[];
}

/** A person who may edit a share you own. */
export interface EditorInfo {
  name: string;
  /** Four groups of four hex digits, to compare out loud. */
  fingerprint: string;
  /** Public key (base64): what removing the editor refers to. */
  key: string;
}

export interface IdentitySummary {
  id: Uuid;
  name: string;
  fingerprint: string;
  /** What the user sends to others (public name and key only). */
  publicCode: string;
}

/** Message key of the `conflict` raised when a folder that holds shared folders is deleted. */
export const DELETE_CONTAINS_SHARES = "share.deleteContainsShares";

export type Node = ({ type: "folder" } & Folder) | ({ type: "connection" } & Connection);

export interface Folder {
  id: Uuid;
  parentId: Uuid | null;
  name: string;
  credential: CredentialRef;
  /**
   * Position among the siblings of the same kind (folders or connections) under the same
   * parent. Absent for every sibling: alphabetical order. The backend leaves it out when unset.
   */
  sortIndex?: number;
  /** Icon name from `crates/core-model/src/appearance.json`. Absent when unset. */
  icon?: string;
  /** Colour name from `crates/core-model/src/appearance.json`. Absent when unset. */
  color?: string;
}

export interface Connection {
  id: Uuid;
  parentId: Uuid | null;
  name: string;
  host: string;
  port: number | null;
  credential: CredentialRef;
  /** Optional, non-secret user name that pre-fills the credential prompt. */
  username: string | null;
  tags: string[];
  notes: string;
  options: ConnectionOptions;
  /**
   * Position among the siblings of the same kind (folders or connections) under the same
   * parent. Absent for every sibling: alphabetical order. The backend leaves it out when unset.
   */
  sortIndex?: number;
  /** Icon name from `crates/core-model/src/appearance.json`. Absent when unset. */
  icon?: string;
  /** Colour name from `crates/core-model/src/appearance.json`. Absent when unset. */
  color?: string;
}

export type CredentialRef = { type: "inherit" } | { type: "none" } | { type: "id"; id: Uuid };

export type ConnectionOptions =
  | { type: "localShell"; program: string | null; args: string[]; cwd: string | null }
  | { type: "ssh"; jumpHost: Uuid | null; keepaliveSecs: number | null }
  | {
      type: "rdp";
      width: number | null;
      height: number | null;
      domain: string | null;
      ignoreCert: boolean;
      /**
       * Accept a server that only offers TLS-level security (no NLA) although a credential is
       * sent. The backend always writes it (false for documents saved before it existed).
       */
      allowWithoutNla: boolean;
      /**
       * Optional Kerberos KDC or KDC proxy for signing in with a domain account (`dc.example.com`,
       * `tcp://...`, `https://proxy/KdcProxy`). Null: found through DNS. Null for documents saved
       * before the option existed; the backend always writes it.
       */
      kerberosKdc: string | null;
      /**
       * Share the clipboard (text and files) with the remote desktop while the tab is the active
       * one. Off for documents saved before the option existed. The backend always writes it.
       */
      shareClipboard: boolean;
      /**
       * macOS only: send Cmd+key as Ctrl+key and a lone Cmd press as the Windows key. Off for
       * documents saved before the option existed. The backend always writes it.
       */
      macShortcuts: boolean;
    }
  | { type: "vnc"; viewOnly: boolean }
  | { type: "web"; url: string; isolatedProfile: boolean };

// ---- core-model: web ----

export interface Bounds {
  x: number;
  y: number;
  width: number;
  height: number;
}

export type WebNavAction =
  | { type: "back" }
  | { type: "forward" }
  | { type: "reload" }
  | { type: "url"; url: string };

// ---- vault ----

export type VaultStatus = "notCreated" | "locked" | "unlocked";

/** What `vaultQuickUnlockInfo` reports (Touch ID / Windows Hello unlock). */
export interface QuickUnlockInfo {
  available: boolean;
  enabled: boolean;
  ready: boolean;
}
export type CredentialKind = "password" | "sshKey";

export interface CredentialSummary {
  id: Uuid;
  name: string;
  username: string;
  domain: string | null;
  kind: CredentialKind;
}

export type SecretInput =
  | { type: "password"; password: string }
  | { type: "sshKey"; privateKeyPem: string; passphrase: string | null };

export interface CredentialInput {
  id: Uuid | null;
  name: string;
  username: string;
  domain: string | null;
  /**
   * The new secret. `null` while editing an existing credential means "keep the stored one"
   * (the secret never has to be revealed to rename or re-label a credential); creating a
   * credential still requires it.
   */
  secret: SecretInput | null;
}

/** Output of `vault_reveal_secret`: the only place where secrets reach the UI. */
export type RevealedSecret =
  | { type: "password"; password: string }
  | { type: "sshKey"; privateKeyPem: string; passphrase: string | null };

// ---- backend notices (Tauri events to the main webview) ----

/** Answer to `quit-requested` (command `quit_reply`). */
export type QuitReply = "asking" | "quit" | "cancel";

/**
 * `credential-save-failed`: "save to the vault" failed after a successful connection (the
 * session stays connected). The message never contains the secret.
 */
export interface CredentialSaveFailed {
  connectionId: Uuid;
  connectionName: string;
  code: ErrorCode;
  message: string;
}

// ---- credential prompts (terminal and framebuffer families) ----

/**
 * Which fields the prompt asks for: `password` = a secret only (VNC); `usernamePassword` =
 * user name, password and an optional domain (RDP); `sshKey` = user name, then a password or
 * a private key file with an optional passphrase (SSH).
 */
export type CredentialPromptKind = "password" | "sshKey" | "usernamePassword";

/** Contains no secret. `error` says why the previous answer did not work. */
export interface CredentialPrompt {
  kind: CredentialPromptKind;
  usernameHint: string | null;
  domainHint: string | null;
  /** What the credential is for: `host:port` (for a jump host, the hop). */
  target: string;
  error: string | null;
  /** "Save to vault" may be offered (a vault exists and is unlocked). */
  canSaveToVault: boolean;
}

/**
 * What the user typed. Travels UI -> backend only. `keyPath` is a path: the backend reads the
 * file, its content never reaches the UI.
 */
export interface CredentialAnswer {
  username: string;
  password: string | null;
  keyPath: string | null;
  passphrase: string | null;
  domain: string | null;
}

/** Options of `termOpen` / `fbOpen`. */
export interface OpenOptions {
  /** Skip the vault for this session and ask the user ("enter manually for this session"). */
  askCredentials?: boolean;
}

// ---- session-term ----

export type TermEvent =
  | { type: "data"; bytes: Uint8Array }
  | {
      type: "hostKeyPrompt";
      fingerprint: string;
      algorithm: string;
      /** The hop this key belongs to: with jump hosts, not necessarily the final target. */
      host: string;
      port: number;
    }
  | { type: "exit"; code: number | null }
  | { type: "error"; error: AppError }
  | ({ type: "credentialPrompt" } & CredentialPrompt);

export interface KnownHostEntry {
  host: string;
  port: number;
  algorithm: string;
  fingerprint: string;
}

// ---- framebuffer family (session-rdp, session-vnc) ----

/** How an RDP login was authenticated (see the `security` event). */
export type SecurityAuth = "negotiate" | "ntlm" | "none";

export type FbEvent =
  | { type: "resize"; w: number; h: number }
  | { type: "rect"; x: number; y: number; w: number; h: number; rgba: Uint8Array }
  | {
      type: "cursor";
      hotspotX: number;
      hotspotY: number;
      w: number;
      h: number;
      rgba: Uint8Array;
    }
  /**
   * `changed: false`: an unknown certificate, the user decides. `changed: true`: it differs from
   * the stored one (`stored`); the attempt has already ended and the only way forward is
   * `fbForgetCertificate` followed by a new connection.
   */
  | { type: "certPrompt"; fingerprint: string; changed: boolean; stored: string | null }
  | { type: "closed"; reason: string }
  | { type: "error"; error: AppError }
  | ({ type: "credentialPrompt" } & CredentialPrompt)
  /**
   * Once per connection, before the first `resize`: whether the connection is encrypted. RDP also
   * sends `auth`, how the login was authenticated: `negotiate` = NLA through Negotiate with Kerberos offered (the final mechanism may be Kerberos or NTLM, not observable), `ntlm` = NLA with NTLM only, `none` = TLS without NLA; VNC leaves it out.
   * Never carries a user, domain, KDC or host.
   */
  | { type: "security"; encrypted: boolean; auth?: SecurityAuth }
  /**
   * VNC only: the server offers no encryption and wants a password. Nothing derived from it was
   * sent yet; answer with `fbUnencryptedDecision`.
   */
  | { type: "unencryptedPrompt" }
  /** RDP with a shared clipboard: news about files on the remote clipboard and their saving. */
  | { type: "clipboard"; event: ClipboardEvent };

/**
 * Why a clipboard file save did not happen: `cancelled` (the user), `limit` (too many files or
 * bytes), `destination` (the chosen folder refused a file), `remote` (the remote machine could
 * not provide a file), `protocol` (it sent something invalid), `nothing` (no usable file).
 */
export type ClipboardFailure =
  | "cancelled"
  | "limit"
  | "destination"
  | "remote"
  | "protocol"
  | "nothing";

/** Counts and sizes only: file names and clipboard contents never reach the UI. */
export type ClipboardEvent =
  /** Files on the remote clipboard can be saved; `count: 0` means there are none (any more). */
  | { type: "remoteFiles"; count: number; bytes: number; skipped: number }
  | { type: "progress"; filesDone: number; filesTotal: number; bytesDone: number; bytesTotal: number }
  | { type: "done"; files: number; bytes: number; skipped: number }
  | { type: "failed"; reason: ClipboardFailure };

/** Bit mask of `fbPointer.buttons` (same bits as DOM `MouseEvent.buttons`). */
export const FB_BUTTON_LEFT = 1;
export const FB_BUTTON_RIGHT = 2;
export const FB_BUTTON_MIDDLE = 4;

// ---- importers ----

export type ImportFormat = "sshConfig" | "rdp" | "mobaxterm" | "mremoteng" | "csv" | "json";
export type ExportFormat = "json" | "rdp";

export interface ImportWarning {
  message: string;
  line: number | null;
}

export interface ImportPreview {
  previewId: Uuid;
  nodes: Node[];
  warnings: ImportWarning[];
}

// ---- history ----

/** One opening of a connection (`history.jsonl`): a snapshot taken when it was opened. */
export interface HistoryEntry {
  /** Milliseconds since the Unix epoch (UTC). */
  at: number;
  connectionId: Uuid;
  name: string;
  host: string;
  kind: ConnectionOptions["type"];
  /** Folder names from the root, joined with " / "; empty at the root. */
  folder: string;
}

// ---- appearance ----

export const THEME_CHOICES = ["system", "light", "dark"] as const;
export type ThemeChoice = (typeof THEME_CHOICES)[number];
export const SCHEME_CHOICES = ["portolano", "nord", "solarized", "rose-pine"] as const;
export type SchemeChoice = (typeof SCHEME_CHOICES)[number];
export const ACCENT_CHOICES = ["blue", "teal", "purple", "orange", "graphite"] as const;
export type AccentChoice = (typeof ACCENT_CHOICES)[number];
export const DENSITY_CHOICES = ["comfortable", "compact"] as const;
export type DensityChoice = (typeof DENSITY_CHOICES)[number];
/** Terminal font size, in px: the range the backend accepts and the size a terminal always had. */
export const TERMINAL_FONT_SIZE_MIN = 10;
export const TERMINAL_FONT_SIZE_MAX = 24;
export const DEFAULT_TERMINAL_FONT_SIZE = 13;

/** The appearance choices (`settings.json`, copied to `localStorage` for the first paint). */
export interface Appearance {
  theme: ThemeChoice;
  scheme: SchemeChoice;
  accent: AccentChoice;
  density: DensityChoice;
  terminalFontSize: number;
}

export const DEFAULT_APPEARANCE: Appearance = {
  theme: "system",
  scheme: "portolano",
  accent: "blue",
  density: "comfortable",
  terminalFontSize: DEFAULT_TERMINAL_FONT_SIZE,
};

// ---- updates (WP13a) ----

export interface UpdateSettings {
  /** "Automatically check for updates". */
  autoCheck: boolean;
  /** "Include pre-releases": update checks also offer release candidates. */
  includePrereleases: boolean;
  currentVersion: string;
}

/** An available update. Its notes are not fetched: the dialog links to the release page. */
export interface UpdateInfo {
  currentVersion: string;
  version: string;
}

export type UpdateCheck =
  | { status: "upToDate" }
  /** An automatic check while the setting is off. */
  | { status: "disabled" }
  /** An automatic check found the version the user chose to skip. */
  | { status: "skipped"; version: string }
  | { status: "available"; update: UpdateInfo };

export type UpdateEvent =
  | { type: "progress"; downloaded: number; total: number | null }
  /** Downloaded and verified: installing (the application restarts right after). */
  | { type: "installing" };

/** The changelog of one released version. */
export interface ReleaseSection {
  version: string;
  /** `YYYY-MM-DD`; `null` while the version is still "Unreleased" (a release candidate). */
  date: string | null;
  /** Markdown from the changelog built into the application: render it as text. */
  notes: string;
}

/** The release notes of every released version, newest first (the "Release notes" window). */
export interface ReleaseNotesList {
  sections: ReleaseSection[];
  /** Older versions were left out because the text is very long. */
  truncated: boolean;
}

/**
 * "What's new", shown once on the first launch after an update: every version since the one
 * that ran last, newest first.
 */
export interface WhatsNew {
  /** The running version. */
  version: string;
  sections: ReleaseSection[];
  /** Older versions were left out: offer the full changelog on GitHub. */
  truncated: boolean;
}
