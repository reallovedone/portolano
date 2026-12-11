//! Connection document (§4.1). See the crate docs for the JSON convention.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Current on-disk schema version.
pub const SCHEMA_VERSION: u32 = 2;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Document {
    pub schema_version: u32,
    pub nodes: Vec<Node>,
    /// Shared folders this document subscribes to or publishes (schema 2).
    #[serde(default)]
    pub shares: Vec<ShareLink>,
}

impl Default for Document {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            nodes: Vec::new(),
            shares: Vec::new(),
        }
    }
}

/// How this installation takes part in a shared folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ShareRole {
    /// Reads the folder; cannot change it.
    Subscriber,
    /// Publishes the folder (works on a working copy, see the shares service).
    Owner,
    /// Changes the folder and publishes the changes (works on a working copy).
    Editor,
}

impl ShareRole {
    /// Whether this role edits a working copy of the folder (owner and editor).
    pub fn can_write(self) -> bool {
        matches!(self, Self::Owner | Self::Editor)
    }
}

/// Where the share file is read from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ShareLocation {
    Path { value: String },
    Url { value: String },
}

/// The folder an owner publishes and the identity that signs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnedShare {
    pub folder_id: Uuid,
    pub identity_id: Uuid,
}

/// What a subscriber confirmed a remote connection points at (no secrets).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareTarget {
    pub protocol: String,
    pub host: String,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub username: Option<String>,
    /// RDP domain (`None` for other protocols).
    #[serde(default)]
    pub domain: Option<String>,
    /// Source id of the jump host (SSH only).
    #[serde(default)]
    pub jump_host: Option<Uuid>,
    /// Source ids of the folders above the connection, nearest first, up to the share root:
    /// where the connection sits decides which credential it inherits.
    #[serde(default)]
    pub ancestors: Vec<Uuid>,
}

/// RDP settings that a share never carries (they are unsafe to take from someone else) and
/// that an owner or editor keeps for themselves, per connection.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RdpLocal {
    pub ignore_cert: bool,
    pub allow_without_nla: bool,
    pub share_clipboard: bool,
    pub kerberos_kdc: Option<String>,
}

/// A shared folder this document is linked to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareLink {
    pub id: Uuid,
    pub share_id: Uuid,
    pub name: String,
    pub role: ShareRole,
    #[serde(default)]
    pub location: Option<ShareLocation>,
    #[serde(default)]
    pub publish_path: Option<String>,
    /// Local folder the remote tree is mounted under (`None`: the root).
    #[serde(default)]
    pub parent_id: Option<Uuid>,
    pub owner_name: String,
    /// The pinned owner public key, base64.
    pub owner_key: String,
    #[serde(default)]
    pub last_revision: u64,
    #[serde(default)]
    pub editors_version: u64,
    /// RFC 3339 time of the last successful sync.
    #[serde(default)]
    pub last_sync: Option<String>,
    #[serde(default)]
    pub last_error: Option<String>,
    /// Local credential choices by source (remote) node id.
    #[serde(default)]
    pub overrides: BTreeMap<Uuid, CredentialRef>,
    /// Local RDP settings by source node id; used for owner and editor links only.
    #[serde(default)]
    pub rdp_local: BTreeMap<Uuid, RdpLocal>,
    /// An owner link shows its nodes under their own ids, so nothing keyed by node id changes
    /// when the folder becomes a share. `true` only when those ids were taken: the link then
    /// uses derived ids like every other role.
    #[serde(default)]
    pub derived_ids: bool,
    /// Editor links: the public key (base64) of the identity the owner listed, which is who
    /// this installation edits as.
    #[serde(default)]
    pub editor_key: Option<String>,
    /// Editor links: a newer revision accepted while the working copy had changes. It is kept
    /// apart from the base (the revision the working copy started from); `0` when none.
    #[serde(default)]
    pub theirs_revision: u64,
    /// The owner took this installation off the editors while the working copy had changes that
    /// were never published: the copy is kept until the user saves or discards it.
    #[serde(default)]
    pub removed_with_changes: bool,
    /// Targets the user confirmed, by source connection id.
    #[serde(default)]
    pub confirmed_targets: BTreeMap<Uuid, ShareTarget>,
    #[serde(default)]
    pub owned: Option<OwnedShare>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Node {
    Folder(Folder),
    Connection(Connection),
}

impl Node {
    pub fn id(&self) -> Uuid {
        match self {
            Self::Folder(f) => f.id,
            Self::Connection(c) => c.id,
        }
    }

    pub fn parent_id(&self) -> Option<Uuid> {
        match self {
            Self::Folder(f) => f.parent_id,
            Self::Connection(c) => c.parent_id,
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Self::Folder(f) => &f.name,
            Self::Connection(c) => &c.name,
        }
    }

    pub fn is_folder(&self) -> bool {
        matches!(self, Self::Folder(_))
    }

    pub fn sort_index(&self) -> Option<u32> {
        match self {
            Self::Folder(f) => f.sort_index,
            Self::Connection(c) => c.sort_index,
        }
    }

    pub fn set_sort_index(&mut self, sort_index: Option<u32>) {
        match self {
            Self::Folder(f) => f.sort_index = sort_index,
            Self::Connection(c) => c.sort_index = sort_index,
        }
    }

    pub fn set_id(&mut self, id: Uuid) {
        match self {
            Self::Folder(f) => f.id = id,
            Self::Connection(c) => c.id = id,
        }
    }

    pub fn set_parent_id(&mut self, parent_id: Option<Uuid>) {
        match self {
            Self::Folder(f) => f.parent_id = parent_id,
            Self::Connection(c) => c.parent_id = parent_id,
        }
    }
}

impl Document {
    /// The node with `id`, if any (linear scan).
    pub fn node(&self, id: Uuid) -> Option<&Node> {
        self.nodes.iter().find(|n| n.id() == id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Folder {
    pub id: Uuid,
    #[serde(default)]
    pub parent_id: Option<Uuid>,
    pub name: String,
    /// Inherited by the children when they use `CredentialRef::Inherit`.
    pub credential: CredentialRef,
    /// Position among the siblings of the same kind (folders or connections) under the same
    /// parent. `None` for every sibling: alphabetical order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort_index: Option<u32>,
    /// Icon name from `appearance.json`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Colour name from `appearance.json`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Connection {
    pub id: Uuid,
    #[serde(default)]
    pub parent_id: Option<Uuid>,
    pub name: String,
    pub host: String,
    #[serde(default)]
    pub port: Option<u16>,
    pub credential: CredentialRef,
    /// Optional, non-secret user name used to pre-fill the credential prompt shown when the
    /// connection has no credential (WP11). A missing field in an old document means `None`.
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub notes: String,
    pub options: ConnectionOptions,
    /// Position among the siblings of the same kind (folders or connections) under the same
    /// parent. `None` for every sibling: alphabetical order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort_index: Option<u32>,
    /// Icon name from `appearance.json`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Colour name from `appearance.json`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
}

/// Whether `host` can be written to a line-based store (known hosts, pinned certificates)
/// without breaking its format: no whitespace and no control characters. A real host name or
/// address never has any.
pub fn host_is_storable(host: &str) -> bool {
    !host.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// `Id` is a struct variant (`{"type":"id","id":"..."}`) because internally tagged enums
/// cannot hold a bare string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum CredentialRef {
    Inherit,
    None,
    Id { id: Uuid },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ConnectionOptions {
    LocalShell {
        #[serde(default)]
        program: Option<String>,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        cwd: Option<String>,
    },
    Ssh {
        /// Another connection used as jump host.
        #[serde(default)]
        jump_host: Option<Uuid>,
        #[serde(default)]
        keepalive_secs: Option<u32>,
    },
    Rdp {
        #[serde(default)]
        width: Option<u16>,
        #[serde(default)]
        height: Option<u16>,
        #[serde(default)]
        domain: Option<String>,
        #[serde(default)]
        ignore_cert: bool,
        /// Accept a server that only offers TLS-level security (no NLA) although a credential
        /// is sent. Off unless the user chose it for this connection.
        #[serde(default)]
        allow_without_nla: bool,
        /// Optional Kerberos KDC (or KDC proxy) used for NLA sign-in with a domain account, as
        /// typed by the user (`dc.example.com`, `tcp://...`, `https://proxy/KdcProxy`). `None`:
        /// the KDC is found through DNS. Normalised and validated when a session starts.
        #[serde(default)]
        kerberos_kdc: Option<String>,
        /// Share the clipboard (text and files) with the remote desktop while this session's
        /// tab is the active one. Off unless the user chose it for this connection: the remote
        /// machine then sees, and can replace, what is on the local clipboard.
        #[serde(default)]
        share_clipboard: bool,
        /// macOS only: send the Command key shortcuts (Cmd+C, Cmd+V...) as the Ctrl shortcuts they
        /// stand for, and a lone Command press as the Windows key. Off unless the user chose it
        /// for this connection, so documents saved before the option keep the old behaviour.
        #[serde(default)]
        mac_shortcuts: bool,
    },
    Vnc {
        #[serde(default)]
        view_only: bool,
    },
    Web {
        url: String,
        #[serde(default)]
        isolated_profile: bool,
    },
}

#[cfg(test)]
mod tests {
    #[test]
    fn share_roles_keep_their_names_and_only_writers_write() {
        use super::ShareRole;
        for (role, name, writes) in [
            (ShareRole::Subscriber, "subscriber", false),
            (ShareRole::Owner, "owner", true),
            (ShareRole::Editor, "editor", true),
        ] {
            assert_eq!(
                serde_json::to_string(&role).expect("json"),
                format!("\"{name}\"")
            );
            assert_eq!(
                serde_json::from_str::<ShareRole>(&format!("\"{name}\"")).expect("role"),
                role
            );
            assert_eq!(role.can_write(), writes);
        }
    }

    use serde_json::json;

    use super::*;

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    #[test]
    fn document_json_shape() {
        let doc = Document::default();
        assert_eq!(
            serde_json::to_value(&doc).expect("serialize"),
            json!({"schemaVersion": 2, "nodes": [], "shares": []})
        );
    }

    #[test]
    fn folder_json_shape() {
        let node = Node::Folder(Folder {
            sort_index: None,
            icon: None,
            color: None,
            id: id(1),
            parent_id: None,
            name: "Prod".into(),
            credential: CredentialRef::Id { id: id(9) },
        });
        let expected = json!({
            "type": "folder",
            "id": "00000000-0000-0000-0000-000000000001",
            "parentId": null,
            "name": "Prod",
            "credential": {"type": "id", "id": "00000000-0000-0000-0000-000000000009"}
        });
        assert_eq!(serde_json::to_value(&node).expect("serialize"), expected);
        assert_eq!(
            serde_json::from_value::<Node>(expected).expect("parse"),
            node
        );
    }

    #[test]
    fn connection_json_shape() {
        let node = Node::Connection(Connection {
            sort_index: None,
            icon: None,
            color: None,
            id: id(2),
            parent_id: Some(id(1)),
            name: "web01".into(),
            host: "web01.example.net".into(),
            port: Some(22),
            credential: CredentialRef::Inherit,
            username: Some("deploy".into()),
            tags: vec!["prod".into()],
            notes: String::new(),
            options: ConnectionOptions::Ssh {
                jump_host: None,
                keepalive_secs: Some(30),
            },
        });
        let expected = json!({
            "type": "connection",
            "id": "00000000-0000-0000-0000-000000000002",
            "parentId": "00000000-0000-0000-0000-000000000001",
            "name": "web01",
            "host": "web01.example.net",
            "port": 22,
            "credential": {"type": "inherit"},
            "username": "deploy",
            "tags": ["prod"],
            "notes": "",
            "options": {"type": "ssh", "jumpHost": null, "keepaliveSecs": 30}
        });
        assert_eq!(serde_json::to_value(&node).expect("serialize"), expected);
        assert_eq!(
            serde_json::from_value::<Node>(expected).expect("parse"),
            node
        );
    }

    #[test]
    fn username_is_optional_in_old_documents_and_round_trips_when_set() {
        // A document written before WP11 has no `username`: it loads as `None`.
        let old = json!({
            "type": "connection",
            "id": "00000000-0000-0000-0000-000000000002",
            "parentId": null,
            "name": "old",
            "host": "h",
            "port": null,
            "credential": {"type": "none"},
            "tags": [],
            "notes": "",
            "options": {"type": "ssh", "jumpHost": null, "keepaliveSecs": null}
        });
        let Node::Connection(parsed) = serde_json::from_value::<Node>(old).expect("parse old")
        else {
            panic!("expected a connection");
        };
        assert_eq!(parsed.username, None);
        // Serialized again it carries an explicit `null` (the crate's JSON convention).
        let again = serde_json::to_value(Node::Connection(parsed)).expect("serialize");
        assert_eq!(again["username"], serde_json::Value::Null);

        // With the field set it round-trips through a whole document.
        let doc = Document {
            nodes: vec![Node::Connection(Connection {
                sort_index: None,
                icon: None,
                color: None,
                id: id(5),
                parent_id: None,
                name: "new".into(),
                host: "h".into(),
                port: None,
                credential: CredentialRef::None,
                username: Some("alice".into()),
                tags: vec![],
                notes: String::new(),
                options: ConnectionOptions::Vnc { view_only: false },
            })],
            ..Document::default()
        };
        let text = serde_json::to_string(&doc).expect("serialize");
        assert!(text.contains(r#""username":"alice""#));
        assert_eq!(serde_json::from_str::<Document>(&text).expect("parse"), doc);
    }

    #[test]
    fn credential_ref_json_shape() {
        assert_eq!(
            serde_json::to_value(CredentialRef::Inherit).expect("serialize"),
            json!({"type": "inherit"})
        );
        assert_eq!(
            serde_json::to_value(CredentialRef::None).expect("serialize"),
            json!({"type": "none"})
        );
    }

    #[test]
    fn options_json_shapes() {
        let cases = [
            (
                ConnectionOptions::LocalShell {
                    program: Some("zsh".into()),
                    args: vec!["-l".into()],
                    cwd: None,
                },
                json!({"type": "localShell", "program": "zsh", "args": ["-l"], "cwd": null}),
            ),
            (
                ConnectionOptions::Rdp {
                    width: Some(1920),
                    height: Some(1080),
                    domain: Some("CORP".into()),
                    ignore_cert: false,
                    allow_without_nla: false,
                    kerberos_kdc: None,
                    share_clipboard: true,
                    mac_shortcuts: true,
                },
                json!({"type": "rdp", "width": 1920, "height": 1080, "domain": "CORP", "ignoreCert": false, "allowWithoutNla": false, "kerberosKdc": null, "shareClipboard": true, "macShortcuts": true}),
            ),
            (
                ConnectionOptions::Vnc { view_only: true },
                json!({"type": "vnc", "viewOnly": true}),
            ),
            (
                ConnectionOptions::Web {
                    url: "https://example.net".into(),
                    isolated_profile: true,
                },
                json!({"type": "web", "url": "https://example.net", "isolatedProfile": true}),
            ),
        ];
        for (options, expected) in cases {
            assert_eq!(serde_json::to_value(&options).expect("serialize"), expected);
            assert_eq!(
                serde_json::from_value::<ConnectionOptions>(expected).expect("parse"),
                options
            );
        }
    }

    #[test]
    fn rdp_document_without_the_nla_option_still_loads() {
        // A connection saved before the option existed.
        let parsed: ConnectionOptions = serde_json::from_value(
            json!({"type": "rdp", "width": null, "height": null, "domain": null, "ignoreCert": true}),
        )
        .expect("parse");
        assert_eq!(
            parsed,
            ConnectionOptions::Rdp {
                width: None,
                height: None,
                domain: None,
                ignore_cert: true,
                allow_without_nla: false,
                kerberos_kdc: None,
                share_clipboard: false,
                mac_shortcuts: false,
            }
        );
    }

    #[test]
    fn rdp_kerberos_kdc_defaults_to_none_and_round_trips() {
        let old: ConnectionOptions =
            serde_json::from_value(json!({"type": "rdp", "ignoreCert": false})).expect("parse");
        let ConnectionOptions::Rdp { kerberos_kdc, .. } = old else {
            panic!("not an RDP connection");
        };
        assert_eq!(kerberos_kdc, None);
        let set: ConnectionOptions = serde_json::from_value(
            json!({"type": "rdp", "kerberosKdc": "tcp://dc.example.com:88"}),
        )
        .expect("parse");
        let value = serde_json::to_value(&set).expect("serialize");
        assert_eq!(value["kerberosKdc"], json!("tcp://dc.example.com:88"));
        assert_eq!(
            serde_json::from_value::<ConnectionOptions>(value).expect("parse"),
            set
        );
    }

    #[test]
    fn rdp_mac_shortcuts_are_off_unless_the_document_says_otherwise() {
        // A connection saved before the option existed keeps today's behaviour.
        let old: ConnectionOptions = serde_json::from_value(
            json!({"type": "rdp", "width": null, "height": null, "domain": null, "ignoreCert": false, "allowWithoutNla": false, "shareClipboard": true}),
        )
        .expect("parse");
        let ConnectionOptions::Rdp { mac_shortcuts, .. } = old else {
            panic!("not an RDP connection");
        };
        assert!(!mac_shortcuts);
        // The option is written explicitly and survives a round trip.
        let on: ConnectionOptions =
            serde_json::from_value(json!({"type": "rdp", "macShortcuts": true})).expect("parse");
        let value = serde_json::to_value(&on).expect("serialize");
        assert_eq!(value["macShortcuts"], json!(true));
        assert_eq!(
            serde_json::from_value::<ConnectionOptions>(value).expect("parse"),
            on
        );
    }

    #[test]
    fn rdp_clipboard_sharing_is_off_unless_the_document_says_otherwise() {
        // A connection saved before the option existed: no sharing.
        let old: ConnectionOptions = serde_json::from_value(
            json!({"type": "rdp", "width": null, "height": null, "domain": null, "ignoreCert": false, "allowWithoutNla": false}),
        )
        .expect("parse");
        let ConnectionOptions::Rdp {
            share_clipboard, ..
        } = old
        else {
            panic!("not an RDP connection");
        };
        assert!(!share_clipboard);
        // The option is written explicitly and survives a round trip.
        let on: ConnectionOptions =
            serde_json::from_value(json!({"type": "rdp", "shareClipboard": true})).expect("parse");
        let value = serde_json::to_value(&on).expect("serialize");
        assert_eq!(value["shareClipboard"], json!(true));
        assert_eq!(
            serde_json::from_value::<ConnectionOptions>(value).expect("parse"),
            on
        );
    }

    #[test]
    fn missing_optional_fields_are_accepted() {
        let parsed: ConnectionOptions =
            serde_json::from_value(json!({"type": "ssh"})).expect("parse");
        assert_eq!(
            parsed,
            ConnectionOptions::Ssh {
                jump_host: None,
                keepalive_secs: None
            }
        );
    }
}
