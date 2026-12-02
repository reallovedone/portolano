//! Editing the working copy of a shared folder (owner and editor): the nodes are changed with
//! the same rules as the local document, then sanitised again, so what is kept (and later
//! signed) never carries credentials, local shells or unsafe settings.

use portolano_core_model::{Connection, ConnectionOptions, Document, ModelError, Node, RdpLocal};

use crate::error::ShareError;
use crate::sanitize::{sanitize, SanitizedNodes};

/// Switches the local-only RDP settings off in `node` and returns what they were (`None` for
/// anything but an RDP connection).
pub fn take_rdp(node: &mut Node) -> Option<RdpLocal> {
    let Node::Connection(c) = node else {
        return None;
    };
    let ConnectionOptions::Rdp {
        ignore_cert,
        allow_without_nla,
        share_clipboard,
        kerberos_kdc,
        ..
    } = &mut c.options
    else {
        return None;
    };
    Some(RdpLocal {
        ignore_cert: std::mem::take(ignore_cert),
        allow_without_nla: std::mem::take(allow_without_nla),
        share_clipboard: std::mem::take(share_clipboard),
        kerberos_kdc: kerberos_kdc.take(),
    })
}

/// Sets the local RDP settings on `c` (no effect on other connections).
pub fn put_rdp(c: &mut Connection, local: &RdpLocal) {
    if let ConnectionOptions::Rdp {
        ignore_cert,
        allow_without_nla,
        share_clipboard,
        kerberos_kdc,
        ..
    } = &mut c.options
    {
        *ignore_cert = local.ignore_cert;
        *allow_without_nla = local.allow_without_nla;
        *share_clipboard = local.share_clipboard;
        kerberos_kdc.clone_from(&local.kerberos_kdc);
    }
}

/// Why an edit of the working copy was refused.
#[derive(Debug, thiserror::Error)]
pub enum WorkError {
    #[error(transparent)]
    Model(#[from] ModelError),
    #[error(transparent)]
    Share(#[from] ShareError),
}

/// Runs `op` on a copy of `nodes` (as a document), checks the result and sanitises it.
///
/// The result is refused, and nothing changes, when `op` fails, when the tree is not valid, or
/// when sanitising would silently drop an item (a local shell, an address that cannot be
/// shared): the user must hear about it instead of losing it.
pub fn edit<T>(
    nodes: &[Node],
    op: impl FnOnce(&mut Document) -> Result<T, ModelError>,
) -> Result<(SanitizedNodes, T), WorkError> {
    let mut doc = Document {
        nodes: nodes.to_vec(),
        ..Document::default()
    };
    let value = op(&mut doc)?;
    doc.validate()?;
    let outcome = sanitize(doc.nodes)?;
    // The caller moves local settings aside first: nothing is switched off silently here.
    if !outcome.skipped.is_empty() || !outcome.adjusted.is_empty() {
        return Err(ShareError::InvalidContent(
            "local shells and unsupported addresses cannot be part of a shared folder".to_owned(),
        )
        .into());
    }
    Ok((outcome.nodes, value))
}

#[cfg(test)]
mod tests {
    use portolano_core_model::{Connection, ConnectionOptions, CredentialRef, Folder};
    use uuid::Uuid;

    use super::*;

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn root() -> Node {
        Node::Folder(Folder {
            id: id(1),
            parent_id: None,
            name: "Team".into(),
            credential: CredentialRef::Inherit,
            sort_index: None,
            icon: None,
            color: None,
        })
    }

    fn conn(n: u128, options: ConnectionOptions) -> Node {
        Node::Connection(Connection {
            id: id(n),
            parent_id: Some(id(1)),
            name: format!("conn {n}"),
            host: "h.example.net".into(),
            port: None,
            credential: CredentialRef::Id { id: id(900) },
            username: None,
            tags: vec![],
            notes: String::new(),
            options,
            sort_index: None,
            icon: None,
            color: None,
        })
    }

    fn ssh() -> ConnectionOptions {
        ConnectionOptions::Ssh {
            jump_host: None,
            keepalive_secs: None,
        }
    }

    #[test]
    fn edit_applies_the_operation_and_sanitises() {
        let (nodes, stored) = edit(&[root()], |doc| doc.upsert_node(conn(2, ssh()))).expect("edit");
        assert_eq!(nodes.len(), 2);
        let Node::Connection(c) = &stored else {
            panic!("connection")
        };
        // The stored node is what the caller sent; the kept copy has no credential.
        assert_eq!(c.credential, CredentialRef::Id { id: id(900) });
        let Some(Node::Connection(kept)) = nodes.iter().find(|n| n.id() == id(2)) else {
            panic!("kept")
        };
        assert_eq!(kept.credential, CredentialRef::Inherit);
    }

    #[test]
    fn edit_refuses_local_shells_and_a_second_root() {
        let shell = ConnectionOptions::LocalShell {
            program: None,
            args: vec![],
            cwd: None,
        };
        assert!(matches!(
            edit(&[root()], |doc| doc.upsert_node(conn(2, shell))),
            Err(WorkError::Share(_))
        ));
        let mut second = conn(3, ssh());
        second.set_parent_id(None);
        assert!(edit(&[root()], |doc| doc.upsert_node(second)).is_err());
    }

    #[test]
    fn edit_refuses_removing_the_root_and_keeps_the_input() {
        let nodes = vec![root(), conn(2, ssh())];
        assert!(edit(&nodes, |doc| doc.delete_node(id(1))).is_err());
        let (left, ()) = edit(&nodes, |doc| doc.delete_node(id(2))).expect("delete");
        assert_eq!(left.len(), 1);
        assert_eq!(nodes.len(), 2);
    }
}
