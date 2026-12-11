use std::fs;

use portolano_core_model::prompt::{SavedCredential, SavedSecret};
use portolano_core_model::{CredentialRef, ErrorCode, Node};
use secrecy::SecretString;
use uuid::Uuid;

use super::testkit::{
    at, count_events, events, legacy_world, scratch, state_with_vault, subscribe, team_folder,
    world,
};
use super::*;
use crate::commands::model::with_document;
use crate::state::AppState;

fn summaries(state: &AppState) -> Vec<ShareSummary> {
    state
        .shares
        .with_store(|store| state.shares.summaries(store.document()))
        .expect("summaries")
}

fn find(state: &AppState, name: &str) -> Option<Node> {
    with_document(state, |doc| {
        Ok(doc.nodes.iter().find(|n| n.name() == name).cloned())
    })
    .expect("document")
}

/// Saves `node` (an id of the merged tree) the way the `doc_upsert_node` command does.
fn edit_node(state: &AppState, node: Node) -> Result<Option<Node>, AppError> {
    state.shares.with_store(|store| {
        let remote = state.shares.remote_map(store.document())?;
        state.shares.edit_work(store, &remote, WorkOp::Upsert(node))
    })
}

fn raw_document(state: &AppState) -> String {
    state
        .shares
        .with_store(|store| Ok(serde_json::to_string(store.document()).expect("json")))
        .expect("document")
}

#[tokio::test]
async fn publish_then_subscribe_round_trip() {
    let w = world();
    let owner_side = &summaries(&w.owner)[0];
    assert_eq!(owner_side.role, ShareRole::Owner);
    assert_eq!(owner_side.revision, 1);
    assert_eq!(owner_side.root_node_id, Some(w.team));

    let preview = w.sub.shares.preview(at(&w.file)).await.expect("preview");
    assert_eq!(preview.name, "Team");
    assert_eq!(preview.owner_name, "Ada");
    assert_eq!((preview.folders, preview.connections), (1, 1));
    assert!(
        preview.skipped.is_empty(),
        "local shells never reach the file"
    );
    assert_eq!(preview.fingerprint, owner_side.fingerprint);
    // Every target is listed, because subscribing confirms all of them.
    assert_eq!(preview.hosts.len(), 1);
    let host = &preview.hosts[0];
    assert_eq!(
        (
            host.name.as_str(),
            host.protocol.as_str(),
            host.host.as_str()
        ),
        ("web", "ssh", "web.example.net")
    );
    assert_eq!(host.username.as_deref(), Some("root"));

    let summary = w
        .sub
        .shares
        .subscribe(preview.preview_id, None)
        .expect("subscribe");
    assert_eq!(summary.role, ShareRole::Subscriber);
    assert_eq!(
        summary.pending_targets, 0,
        "the user saw the targets in the preview"
    );
    let root = find(&w.sub, "Team").expect("mounted root");
    assert_eq!(Some(root.id()), summary.root_node_id);
    let web = find(&w.sub, "web").expect("mounted connection");
    assert_ne!(web.id(), w.web, "mounted ids are derived, not the owner's");
    assert!(find(&w.sub, "shell").is_none());
    let Node::Connection(web) = web else {
        panic!("connection");
    };
    assert_eq!(web.credential, CredentialRef::Inherit);
    assert!(w.sub.shares.cache_path(summary.id).exists());
    // The preview is used up.
    assert_eq!(
        w.sub
            .shares
            .subscribe(preview.preview_id, None)
            .expect_err("used")
            .code,
        ErrorCode::NotFound
    );
}

#[tokio::test]
async fn subscribe_same_share_twice_is_conflict() {
    let w = world();
    subscribe(&w).await;
    let again = w.sub.shares.preview(at(&w.file)).await.expect("preview");
    assert_eq!(
        w.sub
            .shares
            .subscribe(again.preview_id, None)
            .expect_err("duplicate")
            .code,
        ErrorCode::Conflict
    );
    // The owner cannot subscribe to its own share either.
    let own = w.owner.shares.preview(at(&w.file)).await.expect("preview");
    assert_eq!(
        w.owner
            .shares
            .subscribe(own.preview_id, None)
            .expect_err("own share")
            .code,
        ErrorCode::Conflict
    );
}

#[tokio::test]
async fn republish_increments_revision() {
    let w = world();
    let summary = w.owner.shares.republish(w.link).expect("republish");
    assert_eq!(summary.revision, 2);
    let share = decode(&fs::read(&w.file).expect("file")).expect("decode");
    assert_eq!(share.payload.revision, 2);

    subscribe(&w).await;
    w.owner.shares.republish(w.link).expect("again");
    let synced = w.sub.shares.sync(None).await.expect("sync");
    assert_eq!(synced[0].revision, 3);
    assert_eq!(synced[0].last_error, None);
    assert_eq!(synced[0].status, ShareStatus::Ok);
}

#[tokio::test]
async fn publish_with_locked_vault_writes_nothing() {
    let dir = scratch();
    let state = state_with_vault(dir.path(), true);
    let (team, _) = team_folder(&state);
    state.vault.lock().expect("vault").lock().expect("lock");
    let file = dir.path().join("x.portolano-share");
    let err = state
        .shares
        .publish(team, &file.to_string_lossy())
        .expect_err("locked");
    assert_eq!(err.code, ErrorCode::VaultLocked);
    assert!(!file.exists());
    assert!(summaries(&state).is_empty());
}

#[test]
fn publish_refuses_a_folder_shared_already_and_needs_an_identity() {
    let dir = scratch();
    let state = state_with_vault(dir.path(), false);
    let (team, _) = team_folder(&state);
    let file = dir.path().join("x.portolano-share");
    assert_eq!(
        state
            .shares
            .publish(team, &file.to_string_lossy())
            .expect_err("no identity")
            .code,
        ErrorCode::NotFound
    );
    assert!(!file.exists());
    state
        .vault
        .lock()
        .expect("vault")
        .add_identity(Uuid::new_v4(), "Ada", &[1u8; 32])
        .expect("identity");
    state
        .shares
        .publish(team, &file.to_string_lossy())
        .expect("publish");
    assert_eq!(
        state
            .shares
            .publish(team, &dir.path().join("y").to_string_lossy())
            .expect_err("twice")
            .code,
        ErrorCode::Conflict
    );
}

#[tokio::test]
async fn sync_keeps_cache_on_bad_signature_and_sets_last_error() {
    let w = world();
    let summary = subscribe(&w).await;
    let cache = w.sub.shares.cache_path(summary.id);
    let cached = fs::read(&cache).expect("cache");

    let mut tampered = fs::read(&w.file).expect("file");
    let at_byte = tampered.len() / 2;
    tampered[at_byte] = if tampered[at_byte] == b'A' {
        b'B'
    } else {
        b'A'
    };
    fs::write(&w.file, &tampered).expect("tamper");
    let synced = w.sub.shares.sync(Some(summary.id)).await.expect("sync");
    assert!(synced[0].last_error.is_some());
    assert_eq!(synced[0].status, ShareStatus::Rejected);
    assert_eq!(
        fs::read(&cache).expect("cache"),
        cached,
        "the cache is untouched"
    );
    assert!(
        find(&w.sub, "web").is_some(),
        "the mounted tree is untouched"
    );

    fs::write(&w.file, b"not a share").expect("garbage");
    let synced = w.sub.shares.sync(Some(summary.id)).await.expect("sync");
    assert!(synced[0].last_error.is_some());
    assert_eq!(fs::read(&cache).expect("cache"), cached);

    // A good file again clears the error.
    w.owner.shares.republish(w.link).expect("republish");
    let synced = w.sub.shares.sync(Some(summary.id)).await.expect("sync");
    assert_eq!(synced[0].last_error, None);
    assert_eq!(synced[0].status, ShareStatus::Ok);
    assert_eq!(synced[0].revision, 2);
}

#[tokio::test]
async fn sync_refuses_same_revision_with_other_content() {
    let w = world();
    let summary = subscribe(&w).await;
    let cache = w.sub.shares.cache_path(summary.id);
    let cached = fs::read(&cache).expect("cache");

    // The owner key signs another payload under the same revision.
    let mut share = decode(&fs::read(&w.file).expect("file")).expect("decode");
    share.payload.published_at = "2030-01-01T00:00:00Z".into();
    let owner = Identity::from_secret(Uuid::new_v4(), "Ada", &[7u8; 32]);
    fs::write(&w.file, encode(&share.payload, &owner).expect("encode")).expect("rewrite");
    let synced = w.sub.shares.sync(Some(summary.id)).await.expect("sync");
    assert!(synced[0]
        .last_error
        .as_deref()
        .is_some_and(|e| e.contains("without a new revision")));
    assert_eq!(synced[0].revision, 1);
    assert_eq!(
        fs::read(&cache).expect("cache"),
        cached,
        "the cache is kept"
    );

    // A proper republish (a new revision) recovers.
    w.owner.shares.republish(w.link).expect("republish");
    let synced = w.sub.shares.sync(Some(summary.id)).await.expect("sync");
    assert_eq!(synced[0].last_error, None);
    assert_eq!(synced[0].revision, 2);
}

#[tokio::test]
async fn sync_refuses_an_older_revision_and_a_foreign_owner() {
    let w = world();
    let old = fs::read(&w.file).expect("revision 1");
    let summary = subscribe(&w).await;
    w.owner.shares.republish(w.link).expect("revision 2");
    w.sub.shares.sync(None).await.expect("sync");
    fs::write(&w.file, &old).expect("roll back");
    let synced = w.sub.shares.sync(None).await.expect("sync");
    assert_eq!(synced[0].revision, 2);
    assert!(synced[0].last_error.is_some(), "a rollback is refused");

    // Someone else publishes a file for the same share id: refused.
    let other_dir = scratch();
    let other = state_with_vault(other_dir.path(), true);
    let (team, _) = team_folder(&other);
    let forged = other_dir.path().join("forged.portolano-share");
    other
        .shares
        .publish(team, &forged.to_string_lossy())
        .expect("publish");
    fs::copy(&forged, &w.file).expect("replace");
    let synced = w.sub.shares.sync(Some(summary.id)).await.expect("sync");
    assert!(synced[0].last_error.is_some());
    assert_eq!(synced[0].revision, 2);
}

#[tokio::test]
async fn sync_keeps_cache_when_path_missing() {
    let w = world();
    let summary = subscribe(&w).await;
    fs::remove_file(&w.file).expect("remove");
    let synced = w.sub.shares.sync(None).await.expect("sync");
    let error = synced[0].last_error.clone().expect("error");
    assert!(error.contains("could not be found"), "{error}");
    assert_eq!(synced[0].status, ShareStatus::Offline);
    assert!(
        !error.contains(&*w.file.to_string_lossy()),
        "no paths in errors"
    );
    assert!(w.sub.shares.cache_path(summary.id).exists());
    assert!(find(&w.sub, "web").is_some());
    assert!(
        synced[0].root_node_id.is_some(),
        "still mounted from the copy"
    );
}

#[tokio::test]
async fn sync_not_modified_does_nothing() {
    let w = world();
    subscribe(&w).await;
    let events_seen = count_events(&w.sub);
    let before = raw_document(&w.sub);
    for _ in 0..2 {
        let synced = w.sub.shares.sync(None).await.expect("sync");
        assert_eq!(synced[0].last_error, None);
    }
    assert_eq!(
        raw_document(&w.sub),
        before,
        "the document is not rewritten"
    );
    assert_eq!(events(&events_seen), 0, "no event without a change");

    w.owner.shares.republish(w.link).expect("republish");
    w.sub.shares.sync(None).await.expect("sync");
    assert_eq!(events(&events_seen), 1);
}

#[tokio::test]
async fn sync_of_an_unknown_link_is_not_found() {
    let w = world();
    assert_eq!(
        w.sub
            .shares
            .sync(Some(Uuid::new_v4()))
            .await
            .expect_err("unknown")
            .code,
        ErrorCode::NotFound
    );
}

#[tokio::test]
async fn changed_host_becomes_pending_until_confirmed() {
    let w = world();
    let summary = subscribe(&w).await;
    let web = find(&w.sub, "web").expect("web").id();
    let wanted = CredentialRef::Id { id: Uuid::new_v4() };
    w.sub.shares.set_credential(web, wanted).expect("choose");
    let credential = |state: &AppState| match find(state, "web") {
        Some(Node::Connection(c)) => c.credential,
        other => panic!("{other:?}"),
    };
    // Subscribing confirmed what the preview showed: the choice applies at once.
    assert_eq!(credential(&w.sub), wanted);
    assert_eq!(summaries(&w.sub)[0].pending_targets, 0);

    // The owner points the connection somewhere else.
    let Some(Node::Connection(mut c)) = find(&w.owner, "web") else {
        panic!("connection");
    };
    c.host = "elsewhere.example.net".into();
    edit_node(&w.owner, Node::Connection(c)).expect("change host");
    w.owner.shares.republish(w.link).expect("republish");
    let synced = w.sub.shares.sync(None).await.expect("sync");
    assert_eq!(synced[0].pending_targets, 1);
    assert_eq!(synced[0].pending_hosts.len(), 1);
    assert_eq!(synced[0].pending_hosts[0].host, "elsewhere.example.net");
    assert_eq!(synced[0].pending_hosts[0].node_id, web);
    assert_eq!(
        credential(&w.sub),
        CredentialRef::None,
        "pending: no credential"
    );

    // "Save to vault" for a pending host explains that the host must be confirmed first, and
    // leaves nothing behind in the vault.
    let typed = SavedCredential {
        username: "ann".into(),
        domain: None,
        secret: SavedSecret::Password(SecretString::from("fake-pw".to_owned())),
    };
    let refused =
        crate::commands::prompt::save_remote(&w.sub.vault, &w.sub.shares, web, "web", typed)
            .expect_err("pending");
    assert_eq!(refused.code, ErrorCode::InvalidInput);
    assert!(refused.message.contains("Share info"));
    assert!(w
        .sub
        .vault
        .lock()
        .expect("vault")
        .list()
        .expect("list")
        .is_empty());

    // A stale revision is refused; the one the user saw is accepted.
    assert_eq!(
        w.sub
            .shares
            .confirm_targets(summary.id, synced[0].revision + 1)
            .expect_err("stale")
            .code,
        ErrorCode::Conflict
    );
    assert_eq!(credential(&w.sub), CredentialRef::None);
    w.sub
        .shares
        .confirm_targets(summary.id, synced[0].revision)
        .expect("confirm");
    assert_eq!(credential(&w.sub), wanted);
    assert_eq!(summaries(&w.sub)[0].pending_targets, 0);
    assert!(summaries(&w.sub)[0].pending_hosts.is_empty());
}

#[tokio::test]
async fn cached_copy_is_used_at_startup_offline() {
    let w = world();
    let summary = subscribe(&w).await;
    fs::remove_file(&w.file).expect("offline");
    let restarted = AppState::new(w._sub_dir.path().to_path_buf());
    assert!(find(&restarted, "web").is_some());
    let shown = &summaries(&restarted)[0];
    assert_eq!(shown.id, summary.id);
    assert_eq!(shown.last_error, None);
    assert_eq!(shown.revision, 1);
}

#[tokio::test]
async fn unusable_cached_copy_is_dropped_with_an_error() {
    let w = world();
    let summary = subscribe(&w).await;
    let cache = w.sub.shares.cache_path(summary.id);
    fs::write(&cache, b"garbage").expect("corrupt");
    let restarted = AppState::new(w._sub_dir.path().to_path_buf());
    assert!(find(&restarted, "web").is_none());
    assert!(!cache.exists(), "the bad copy is removed");
    let shown = &summaries(&restarted)[0];
    assert!(shown.last_error.is_some());
    assert_eq!(shown.status, ShareStatus::Error);
    assert_eq!(
        shown.root_node_id, None,
        "nothing to mount until the next sync"
    );
    // The next sync brings the share back (the file is still there).
    let synced = restarted.shares.sync(None).await.expect("sync");
    assert_eq!(synced[0].last_error, None);
    assert!(find(&restarted, "web").is_some());
    assert!(cache.exists());
}

#[tokio::test]
async fn no_usable_copy_and_source_offline_is_offline_without_a_root() {
    let w = world();
    let summary = subscribe(&w).await;
    fs::write(w.sub.shares.cache_path(summary.id), b"garbage").expect("corrupt");
    fs::remove_file(&w.file).expect("remove");
    let restarted = AppState::new(w._sub_dir.path().to_path_buf());
    let synced = restarted.shares.sync(None).await.expect("sync");
    assert_eq!(synced[0].status, ShareStatus::Offline);
    assert_eq!(synced[0].root_node_id, None);
    // Still listed, so the UI can offer to sync or unsubscribe it.
    assert_eq!(summaries(&restarted).len(), 1);
    restarted
        .shares
        .unsubscribe(summary.id)
        .expect("unsubscribe");
    assert!(summaries(&restarted).is_empty());
}

#[tokio::test]
async fn unsubscribe_removes_link_cache_and_mount() {
    let w = world();
    let summary = subscribe(&w).await;
    w.sub.shares.unsubscribe(summary.id).expect("unsubscribe");
    assert!(find(&w.sub, "web").is_none());
    assert!(!w.sub.shares.cache_path(summary.id).exists());
    assert!(summaries(&w.sub).is_empty());
    assert_eq!(
        w.sub.shares.unsubscribe(summary.id).expect_err("gone").code,
        ErrorCode::NotFound
    );
}

#[tokio::test]
async fn deleted_owner_folder_shows_folder_deleted() {
    let w = legacy_world();
    w.owner
        .shares
        .with_store(|store| Ok(store.delete_node(w.team)?))
        .expect("delete");
    let shown = &summaries(&w.owner)[0];
    assert_eq!(shown.last_error.as_deref(), Some("folder deleted"));
    assert_eq!(shown.status, ShareStatus::FolderDeleted);
    assert_eq!(
        w.owner.shares.republish(w.link).expect_err("gone").code,
        ErrorCode::NotFound
    );
}

#[tokio::test]
async fn subscribe_into_a_folder_and_not_into_a_remote_one() {
    let w = world();
    let (target, _) = {
        let folder = super::testkit::folder("Shared", None);
        let id = folder.id();
        w.sub
            .shares
            .with_store(|store| {
                store.upsert_node(folder)?;
                Ok(())
            })
            .expect("folder");
        (id, ())
    };
    let preview = w.sub.shares.preview(at(&w.file)).await.expect("preview");
    let summary = w
        .sub
        .shares
        .subscribe(preview.preview_id, Some(target))
        .expect("subscribe");
    let root = find(&w.sub, "Team").expect("root");
    assert_eq!(root.parent_id(), Some(target));
    assert_eq!(summary.root_node_id, Some(root.id()));
    // Mounted content cannot be a destination.
    let again = w.sub.shares.preview(at(&w.file)).await.expect("preview");
    assert_eq!(
        w.sub
            .shares
            .subscribe(again.preview_id, Some(root.id()))
            .expect_err("remote parent")
            .code,
        ErrorCode::ReadOnly
    );
}

#[test]
fn rfc3339_has_the_expected_shape() {
    let now = now_rfc3339();
    assert_eq!(now.len(), 20, "{now}");
    assert!(now.starts_with("20") && now.ends_with('Z'));
    assert_eq!(&now[10..11], "T");
}

#[tokio::test]
async fn publishing_a_shared_folder_again_is_a_conflict() {
    let w = world();
    let dir = scratch();
    let other = dir.path().join("second.portolano-share");
    let error = w
        .owner
        .shares
        .publish(w.team, other.to_str().expect("path"))
        .expect_err("already shared");
    assert_eq!(error.code, ErrorCode::Conflict);
    assert!(!other.exists(), "nothing is written for a refused publish");
    let owners = summaries(&w.owner)
        .iter()
        .filter(|s| s.role == ShareRole::Owner)
        .count();
    assert_eq!(owners, 1);
}

#[test]
fn a_folder_edited_while_signing_is_not_published_with_old_content() {
    let w = legacy_world();
    let (signed, mut edited) = w
        .owner
        .shares
        .with_store(|store| {
            let doc = store.document();
            let signed = prepare_for_publish(doc, w.team).map_err(|e| share_error(&e))?;
            Ok((signed, doc.clone()))
        })
        .expect("snapshot");
    ShareService::unchanged_since_signing(&edited, w.team, &signed).expect("same content");

    let renamed = edited
        .nodes
        .iter_mut()
        .find(|n| n.id() == w.web)
        .expect("web connection");
    let Node::Connection(c) = renamed else {
        panic!("connection")
    };
    c.name = "renamed while signing".into();
    let err = ShareService::unchanged_since_signing(&edited, w.team, &signed)
        .expect_err("changed content");
    assert_eq!(err.code, ErrorCode::Conflict);
}

#[test]
fn overlapping_republishes_get_distinct_revisions() {
    let w = world();
    let shares = &w.owner.shares;
    let mut revisions: Vec<u64> = std::thread::scope(|s| {
        let a = s.spawn(|| shares.republish(w.link));
        let b = s.spawn(|| shares.republish(w.link));
        [a, b]
            .map(|h| h.join().expect("thread").expect("republish").revision)
            .into()
    });
    revisions.sort_unstable();
    assert_eq!(revisions, vec![2, 3]);
    let share = decode(&fs::read(&w.file).expect("file")).expect("decode");
    assert_eq!(share.payload.revision, 3);
}

#[test]
fn a_publish_that_cannot_write_the_file_leaves_no_link() {
    let dir = scratch();
    let state = state_with_vault(dir.path(), true);
    let (team, _) = team_folder(&state);
    let file = dir.path().join("missing").join("x.portolano-share");
    let err = state
        .shares
        .publish(team, &file.to_string_lossy())
        .expect_err("no folder");
    assert_eq!(err.code, ErrorCode::Io);
    assert!(summaries(&state).is_empty());
    let file = dir.path().join("x.portolano-share");
    state
        .shares
        .publish(team, &file.to_string_lossy())
        .expect("publish after the failure");
}

// ---- working copies (owner and editor) ----

fn local_has(state: &AppState, id: Uuid) -> bool {
    state
        .shares
        .with_store(|store| Ok(store.document().node(id).is_some()))
        .expect("document")
}

fn dirty(state: &AppState) -> bool {
    summaries(state)[0].dirty
}

fn rename(state: &AppState, from: &str, to: &str) -> Result<Option<Node>, AppError> {
    let Some(Node::Connection(mut c)) = find(state, from) else {
        panic!("connection {from}");
    };
    c.name = to.into();
    edit_node(state, Node::Connection(c))
}

#[test]
fn migrating_the_owner_keeps_ids_and_is_idempotent() {
    let w = legacy_world();
    assert!(!w.owner.shares.work_path(w.link).exists());
    let shell_before = find(&w.owner, "shell").expect("shell").id();
    w.owner
        .shares
        .with_store(|store| w.owner.shares.migrate_owner(store, w.link))
        .expect("migrate");

    let mounted = |name: &str| find(&w.owner, name).expect(name).id();
    assert_eq!(mounted("Team"), w.team);
    assert_eq!(mounted("web"), w.web);
    // The folder left the local document; what a share cannot hold stays, next to it.
    let local = raw_document(&w.owner);
    assert!(!local_has(&w.owner, w.team) && !local_has(&w.owner, w.web));
    assert_eq!(mounted("shell"), shell_before);
    assert!(w.owner.shares.work_path(w.link).exists());
    assert_eq!(summaries(&w.owner)[0].revision, 1);
    assert!(!dirty(&w.owner));

    // Repeating changes nothing.
    w.owner
        .shares
        .with_store(|store| w.owner.shares.migrate_owner(store, w.link))
        .expect("again");
    assert_eq!(raw_document(&w.owner), local);
}

#[tokio::test]
async fn subscribers_see_no_change_after_the_owner_migrates() {
    let w = legacy_world();
    let summary = subscribe(&w).await;
    let before = find(&w.sub, "web").expect("web").id();
    w.owner
        .shares
        .with_store(|store| w.owner.shares.migrate_owner(store, w.link))
        .expect("migrate");
    w.owner.shares.republish(w.link).expect("republish");
    let synced = w.sub.shares.sync(None).await.expect("sync");
    assert_eq!(synced[0].id, summary.id);
    assert_eq!(synced[0].pending_targets, 0);
    assert_eq!(find(&w.sub, "web").expect("web").id(), before);
}

#[test]
fn a_migration_interrupted_after_the_working_copy_is_finished_later() {
    let w = legacy_world();
    // The first step of a migration: the working copy is on disk, the local nodes are not gone.
    let nodes = w
        .owner
        .shares
        .with_store(|store| {
            prepare_for_publish(store.document(), w.team).map_err(|e| share_error(&e))
        })
        .expect("nodes");
    w.owner
        .shares
        .write_work(w.link, &nodes)
        .expect("working copy");
    w.owner
        .shares
        .with_store(|store| w.owner.shares.migrate_owner(store, w.link))
        .expect("finish");
    assert_eq!(find(&w.owner, "web").expect("web").id(), w.web);
    assert!(!local_has(&w.owner, w.web));
}

#[test]
fn owner_edits_go_to_the_working_copy_and_not_to_the_local_document() {
    let w = world();
    let local = raw_document(&w.owner);
    assert!(!dirty(&w.owner));

    let saved = rename(&w.owner, "web", "web 2")
        .expect("rename")
        .expect("node");
    assert_eq!(saved.id(), w.web, "answers with the shown id");
    assert_eq!(
        raw_document(&w.owner),
        local,
        "the local document is untouched"
    );
    assert!(dirty(&w.owner));

    // A new item inside the folder, then a move, a sort and a delete.
    let root = find(&w.owner, "Team").expect("root").id();
    let sub_folder = testkit::folder("Db", Some(root));
    let db = edit_node(&w.owner, sub_folder)
        .expect("folder")
        .expect("node");
    let host = testkit::ssh(
        "db",
        "db.example.net",
        Some(db.parent_id().expect("parent")),
    );
    let host = edit_node(&w.owner, host)
        .expect("connection")
        .expect("node");
    w.owner
        .shares
        .with_store(|store| {
            let remote = w.owner.shares.remote_map(store.document())?;
            let moved = WorkOp::Move {
                id: host.id(),
                new_parent: Some(db.id()),
            };
            w.owner.shares.edit_work(store, &remote, moved)?;
            w.owner
                .shares
                .edit_work(store, &remote, WorkOp::Sort(Some(root)))?;
            w.owner
                .shares
                .edit_work(store, &remote, WorkOp::Delete(db.id()))?;
            Ok(())
        })
        .expect("move, sort and delete");
    assert!(find(&w.owner, "db").is_none());
    assert_eq!(raw_document(&w.owner), local);

    // Publishing makes it the base again.
    let published = w.owner.shares.republish(w.link).expect("republish");
    assert_eq!(published.revision, 2);
    assert!(!dirty(&w.owner));
    let share = decode(&fs::read(&w.file).expect("file")).expect("decode");
    assert!(share.payload.nodes.iter().any(|n| n.name() == "web 2"));
}

#[test]
fn working_copy_edits_keep_their_limits() {
    let w = world();
    let root = find(&w.owner, "Team").expect("root").id();
    let web = find(&w.owner, "web").expect("web").id();
    let code = |r: Result<Option<Node>, AppError>| r.expect_err("refused").code;
    // No local shell in a share.
    let shell = testkit::local_shell("sh", Some(root));
    assert_eq!(code(edit_node(&w.owner, shell)), ErrorCode::InvalidInput);
    // Nothing crosses between the trees.
    let local = testkit::folder("Local", None);
    let local_id = local.id();
    w.owner
        .shares
        .with_store(|store| Ok(store.upsert_node(local)?))
        .expect("local folder");
    let to_local = |op: fn(Uuid, Uuid) -> WorkOp| {
        w.owner.shares.with_store(|store| {
            let remote = w.owner.shares.remote_map(store.document())?;
            w.owner.shares.edit_work(store, &remote, op(web, local_id))
        })
    };
    let moved = to_local(|id, to| WorkOp::Move {
        id,
        new_parent: Some(to),
    });
    assert_eq!(moved.expect_err("cross").code, ErrorCode::InvalidInput);
    // The folder itself is stopped being shared, not deleted.
    let gone = w
        .owner
        .shares
        .with_store(|store| {
            let remote = w.owner.shares.remote_map(store.document())?;
            w.owner
                .shares
                .edit_work(store, &remote, WorkOp::Delete(root))
        })
        .expect_err("root");
    assert_eq!(gone.code, ErrorCode::InvalidInput);
    assert!(!dirty(&w.owner));
}

#[tokio::test]
async fn a_subscriber_cannot_write_to_a_share() {
    let w = world();
    subscribe(&w).await;
    let before = raw_document(&w.sub);
    let err = rename(&w.sub, "web", "mine").expect_err("read only");
    assert_eq!(err.code, ErrorCode::ReadOnly);
    let root = find(&w.sub, "Team").expect("root").id();
    let err = w
        .sub
        .shares
        .with_store(|store| {
            let remote = w.sub.shares.remote_map(store.document())?;
            w.sub.shares.edit_work(store, &remote, WorkOp::Delete(root))
        })
        .expect_err("read only");
    assert_eq!(err.code, ErrorCode::ReadOnly);
    assert_eq!(raw_document(&w.sub), before);
    assert!(
        !summaries(&w.sub)[0].dirty,
        "only writers have changes to publish"
    );
}

#[test]
fn an_edited_working_copy_is_loaded_again_at_startup() {
    let w = world();
    rename(&w.owner, "web", "web 2").expect("rename");
    let restarted = AppState::new(w._owner_dir.path().to_path_buf());
    assert!(find(&restarted, "web 2").is_some());
    assert!(dirty(&restarted));
    assert_eq!(summaries(&restarted)[0].last_error, None);
    assert_eq!(summaries(&restarted)[0].root_node_id, Some(w.team));

    // Without the working copy the last published version comes back.
    fs::remove_file(w.owner.shares.work_path(w.link)).expect("remove");
    let restarted = AppState::new(w._owner_dir.path().to_path_buf());
    assert!(find(&restarted, "web").is_some());
    assert!(!dirty(&restarted));
}

#[test]
fn a_damaged_working_copy_is_set_aside_and_the_published_version_returns() {
    let w = world();
    rename(&w.owner, "web", "web 2").expect("rename");
    let path = w.owner.shares.work_path(w.link);
    fs::write(&path, b"garbage").expect("damage");
    let restarted = AppState::new(w._owner_dir.path().to_path_buf());
    assert!(find(&restarted, "web").is_some());
    let shown = &summaries(&restarted)[0];
    assert!(shown.last_error.is_some());
    assert!(!shown.dirty);
    assert!(!path.exists());
    assert!(path.with_extension("json.damaged").exists());
}

#[test]
fn stopping_a_share_gives_the_owner_the_folder_back() {
    let w = world();
    rename(&w.owner, "web", "web 2").expect("rename");
    w.owner.shares.unsubscribe(w.link).expect("stop sharing");
    assert!(summaries(&w.owner).is_empty());
    assert!(!w.owner.shares.work_path(w.link).exists());
    assert!(local_has(&w.owner, w.team) && local_has(&w.owner, w.web));
    assert_eq!(find(&w.owner, "web 2").expect("edited").id(), w.web);
}

// ---- review fixes ----

fn rdp_node(parent: Uuid) -> Node {
    let Node::Connection(mut c) = super::testkit::ssh("desk", "desk.example.net", Some(parent))
    else {
        unreachable!("ssh() builds a connection");
    };
    c.options = ConnectionOptions::Rdp {
        width: None,
        height: None,
        domain: None,
        ignore_cert: true,
        allow_without_nla: true,
        kerberos_kdc: Some("kdc.example.net".into()),
        share_clipboard: true,
        mac_shortcuts: false,
    };
    Node::Connection(c)
}

fn add_local(state: &AppState, node: Node) {
    crate::commands::model::with_store(state, |store| {
        store.upsert_node(node)?;
        Ok(())
    })
    .expect("store");
}

fn rdp_flags(node: Node) -> (bool, bool, bool, Option<String>) {
    match node {
        Node::Connection(Connection {
            options:
                ConnectionOptions::Rdp {
                    ignore_cert,
                    allow_without_nla,
                    share_clipboard,
                    kerberos_kdc,
                    ..
                },
            ..
        }) => (
            ignore_cert,
            allow_without_nla,
            share_clipboard,
            kerberos_kdc,
        ),
        _ => panic!("not rdp"),
    }
}

#[test]
fn rdp_settings_of_the_owner_survive_the_migration_and_edits_but_not_the_file() {
    let w = legacy_world();
    add_local(&w.owner, rdp_node(w.team));
    w.owner
        .shares
        .with_store(|store| w.owner.shares.migrate_owner(store, w.link))
        .expect("migrate");
    let kdc = Some("kdc.example.net".to_owned());
    let shown = rdp_flags(find(&w.owner, "desk").expect("desk"));
    assert_eq!(shown, (true, true, true, kdc.clone()));
    // The working copy, which is what gets published, carries none of it.
    let WorkRead::Valid(nodes) = w.owner.shares.read_work(w.link) else {
        panic!("work file");
    };
    let published = nodes
        .iter()
        .find(|n| n.name() == "desk")
        .cloned()
        .expect("desk");
    assert_eq!(rdp_flags(published), (false, false, false, None));

    // An edit keeps them, and a changed flag is saved as a local choice.
    rename(&w.owner, "desk", "desk 2").expect("rename");
    assert_eq!(
        rdp_flags(find(&w.owner, "desk 2").expect("desk")),
        (true, true, true, kdc)
    );
    let Some(Node::Connection(mut c)) = find(&w.owner, "desk 2") else {
        panic!("desk 2");
    };
    if let ConnectionOptions::Rdp { ignore_cert, .. } = &mut c.options {
        *ignore_cert = false;
    }
    edit_node(&w.owner, Node::Connection(c)).expect("edit");
    assert!(!rdp_flags(find(&w.owner, "desk 2").expect("desk")).0);

    // Stopping the share gives them back with the folder.
    w.owner.shares.unsubscribe(w.link).expect("stop");
    assert!(rdp_flags(find(&w.owner, "desk 2").expect("desk")).1);
}

#[test]
fn a_jump_host_outside_the_folder_stops_the_migration_with_its_name() {
    let w = legacy_world();
    let bastion = super::testkit::ssh("bastion", "bastion.example.net", None);
    let bastion_id = bastion.id();
    add_local(&w.owner, bastion);
    let Node::Connection(mut c) = super::testkit::ssh("inner", "inner.example.net", Some(w.team))
    else {
        unreachable!("ssh() builds a connection");
    };
    c.options = ConnectionOptions::Ssh {
        jump_host: Some(bastion_id),
        keepalive_secs: None,
    };
    add_local(&w.owner, Node::Connection(c));
    let err = w
        .owner
        .shares
        .with_store(|store| w.owner.shares.migrate_owner(store, w.link))
        .expect_err("must stop");
    assert!(err.message.contains("inner"), "{}", err.message);
    assert!(local_has(&w.owner, w.team) && local_has(&w.owner, w.web));
}

#[test]
fn while_the_folder_is_local_the_working_copy_is_rebuilt_from_it() {
    let w = legacy_world();
    // A stale working copy from an interrupted migration, with a different content.
    let mut stale = w
        .owner
        .shares
        .with_store(|store| {
            prepare_for_publish(store.document(), w.team).map_err(|e| share_error(&e))
        })
        .expect("nodes");
    for n in &mut stale {
        if n.id() == w.web {
            if let Node::Connection(c) = n {
                c.name = "stale".into();
            }
        }
    }
    let stale = sanitize(stale).expect("sanitize").nodes;
    w.owner
        .shares
        .write_work(w.link, &stale)
        .expect("working copy");
    // Opened at startup, the local folder wins: the stale copy is not mounted, then rebuilt.
    let restarted = AppState::new(w._owner_dir.path().to_path_buf());
    assert!(find(&restarted, "stale").is_none());
    assert!(find(&restarted, "web").is_some());
}

#[test]
fn the_mounted_root_can_be_renamed_under_a_local_folder() {
    let w = world();
    let inbox = super::testkit::folder("Inbox", None);
    let inbox_id = inbox.id();
    add_local(&w.owner, inbox);
    w.owner
        .shares
        .with_store(|store| {
            let link = w.link;
            store.apply_batch(|doc| {
                if let Some(l) = doc.shares.iter_mut().find(|l| l.id == link) {
                    l.parent_id = Some(inbox_id);
                }
                Ok(())
            })?;
            Ok(())
        })
        .expect("mount point");
    let Some(Node::Folder(mut root)) = find(&w.owner, "Team") else {
        panic!("root");
    };
    assert_eq!(root.parent_id, Some(inbox_id));
    root.name = "Squad".into();
    edit_node(&w.owner, Node::Folder(root)).expect("rename the root");
    let root = find(&w.owner, "Squad").expect("renamed");
    assert_eq!(root.parent_id(), Some(inbox_id));
    assert_eq!(summaries(&w.owner)[0].name, "Squad");
}

#[test]
fn after_a_republish_an_earlier_edit_is_not_dirty() {
    let w = world();
    rename(&w.owner, "web", "web 2").expect("rename");
    assert!(dirty(&w.owner));
    w.owner.shares.republish(w.link).expect("republish");
    assert!(!dirty(&w.owner));
}

#[test]
fn stopping_a_share_is_all_or_nothing() {
    let w = world();
    rename(&w.owner, "web", "web 2").expect("rename");
    // A local node with the id of a node in the share blocks the restore.
    let Node::Connection(mut clash) = super::testkit::ssh("clash", "c.example.net", None) else {
        unreachable!("ssh() builds a connection");
    };
    clash.id = w.web;
    add_local(&w.owner, Node::Connection(clash));
    assert!(w.owner.shares.unsubscribe(w.link).is_err());
    assert_eq!(summaries(&w.owner).len(), 1);
    assert!(w.owner.shares.work_path(w.link).exists());
    assert!(find(&w.owner, "web 2").is_some());
}

#[test]
fn a_new_item_cannot_reuse_an_id_of_the_working_copy() {
    let w = world();
    // With derived ids (an owner whose ids were taken, or an editor) a source id is not shown.
    w.owner
        .shares
        .with_store(|store| {
            let link = w.link;
            store.apply_batch(|doc| {
                if let Some(l) = doc.shares.iter_mut().find(|l| l.id == link) {
                    l.derived_ids = true;
                }
                Ok(())
            })?;
            Ok(())
        })
        .expect("derived");
    let mut node = super::testkit::ssh("twin", "t.example.net", Some(derive_id(w.link, w.team)));
    node.set_id(w.web);
    let err = edit_node(&w.owner, node).expect_err("must refuse");
    assert_eq!(err.code, ErrorCode::InvalidInput);
    assert!(find(&w.owner, "web").is_some());
}

#[test]
fn owner_ids_do_not_change_through_migration_or_restore() {
    let w = legacy_world();
    let before: Vec<Uuid> =
        with_document(&w.owner, |d| Ok(d.nodes.iter().map(Node::id).collect())).expect("ids");
    w.owner
        .shares
        .with_store(|store| w.owner.shares.migrate_owner(store, w.link))
        .expect("migrate");
    let after: Vec<Uuid> =
        with_document(&w.owner, |d| Ok(d.nodes.iter().map(Node::id).collect())).expect("ids");
    let (mut a, mut b) = (before.clone(), after);
    a.sort();
    b.sort();
    assert_eq!(a, b);
    assert!(!summaries(&w.owner)[0].last_error.is_some());
    w.owner.shares.unsubscribe(w.link).expect("stop");
    assert!(local_has(&w.owner, w.team) && local_has(&w.owner, w.web));
    let restored: Vec<Uuid> =
        with_document(&w.owner, |d| Ok(d.nodes.iter().map(Node::id).collect())).expect("ids");
    let mut c = restored;
    c.sort();
    assert_eq!(a, c);
}

#[tokio::test]
async fn a_share_mounted_inside_the_migrated_folder_keeps_its_place() {
    let w = legacy_world();
    // A second share, subscribed by the owner's state, mounted inside the folder to migrate.
    let other = super::testkit::world();
    let preview = w
        .owner
        .shares
        .preview(at(&other.file))
        .await
        .expect("preview");
    let sub = w
        .owner
        .shares
        .subscribe(preview.preview_id, Some(w.team))
        .expect("subscribe");
    let root = sub.root_node_id.expect("root");
    let parent_of_root = || {
        with_document(&w.owner, |d| Ok(d.node(root).and_then(Node::parent_id))).expect("document")
    };
    assert_eq!(parent_of_root(), Some(w.team));
    w.owner
        .shares
        .with_store(|store| w.owner.shares.migrate_owner(store, w.link))
        .expect("migrate");
    assert_eq!(parent_of_root(), Some(w.team));
    let link = |state: &AppState| {
        state
            .shares
            .with_store(|store| {
                Ok(store
                    .document()
                    .shares
                    .iter()
                    .find(|l| l.id == sub.id)
                    .and_then(|l| l.parent_id))
            })
            .expect("link")
    };
    assert_eq!(link(&w.owner), Some(w.team));
    w.owner.shares.unsubscribe(w.link).expect("stop");
    assert_eq!(link(&w.owner), Some(w.team));
}

fn code_of(name: &str) -> (Identity, String) {
    let who = Identity::generate(name).expect("rng");
    let code = portolano_shares::identity::encode_public_code(&who.public());
    (who, code)
}

fn published_editors(w: &testkit::World) -> (u64, Vec<String>) {
    let share = decode(&fs::read(&w.file).expect("file")).expect("decode");
    let names = share.payload.editors.keys.iter().map(|k| k.name.clone());
    (share.payload.editors.version, names.collect())
}

#[tokio::test]
async fn adding_and_removing_an_editor_republishes_a_signed_list() {
    let w = world();
    subscribe(&w).await;
    let (bob, code) = code_of("Bob");

    let seen = w
        .owner
        .shares
        .editor_preview(w.link, &code)
        .expect("preview");
    assert_eq!(seen.name, "Bob");
    assert_eq!(seen.fingerprint, fingerprint(&bob.key.verifying_key()));

    let list = w.owner.shares.editor_add(w.link, &code).expect("add");
    assert_eq!(list, vec![seen.clone()]);
    assert_eq!(published_editors(&w), (2, vec!["Bob".to_owned()]));
    assert_eq!(summaries(&w.owner)[0].revision, 2);
    // A subscriber that trusted the empty list takes the new one.
    let synced = w.sub.shares.sync(None).await.expect("sync");
    assert_eq!(
        (synced[0].revision, synced[0].last_error.clone()),
        (2, None)
    );

    // A plain republish keeps the list and its version.
    w.owner.shares.republish(w.link).expect("republish");
    assert_eq!(published_editors(&w), (2, vec!["Bob".to_owned()]));
    assert_eq!(
        w.owner.shares.editors(w.link).expect("list"),
        vec![seen.clone()]
    );

    let list = w
        .owner
        .shares
        .editor_remove(w.link, &seen.key)
        .expect("remove");
    assert!(list.is_empty());
    assert_eq!(published_editors(&w), (3, Vec::new()));
    let synced = w.sub.shares.sync(None).await.expect("sync");
    assert_eq!(
        (synced[0].revision, synced[0].last_error.clone()),
        (4, None)
    );
}

#[test]
fn editor_changes_are_checked_before_anything_is_published() {
    let w = world();
    let (_, code) = code_of("Bob");
    let own = {
        let record = w
            .owner
            .vault
            .lock()
            .expect("vault")
            .identities()
            .expect("ids")[0]
            .clone();
        let key = VerifyingKey::from_bytes(&record.public_key).expect("key");
        portolano_shares::identity::encode_public_code(
            &portolano_shares::identity::PublicIdentity {
                name: "Ada".into(),
                key,
            },
        )
    };
    let code_of_err = |r: Result<EditorInfo, AppError>| r.expect_err("refused").code;
    assert_eq!(
        code_of_err(w.owner.shares.editor_preview(w.link, "not a code")),
        ErrorCode::InvalidInput
    );
    assert_eq!(
        code_of_err(w.owner.shares.editor_preview(w.link, &own)),
        ErrorCode::InvalidInput
    );
    w.owner.shares.editor_add(w.link, &code).expect("add");
    assert_eq!(
        code_of_err(w.owner.shares.editor_preview(w.link, &code)),
        ErrorCode::Conflict
    );
    assert_eq!(
        w.owner
            .shares
            .editor_add(w.link, &code)
            .expect_err("twice")
            .code,
        ErrorCode::Conflict
    );
    assert_eq!(
        w.owner
            .shares
            .editor_remove(w.link, "AAAA")
            .expect_err("unknown")
            .code,
        ErrorCode::NotFound
    );
    // Only the first add was published.
    assert_eq!(published_editors(&w), (2, vec!["Bob".to_owned()]));
    assert_eq!(summaries(&w.owner)[0].revision, 2);
}

#[test]
fn editor_changes_need_the_unlocked_vault_and_the_owner_role() {
    let w = world();
    let (_, code) = code_of("Bob");
    w.owner.vault.lock().expect("vault").lock().expect("lock");
    let err = w
        .owner
        .shares
        .editor_add(w.link, &code)
        .expect_err("locked");
    assert_eq!(err.code, ErrorCode::VaultLocked);
    assert_eq!(published_editors(&w), (1, Vec::new()));
    assert_eq!(summaries(&w.owner)[0].revision, 1);
    // Listing and previewing need no vault.
    assert!(w.owner.shares.editors(w.link).expect("list").is_empty());
    w.owner
        .shares
        .editor_preview(w.link, &code)
        .expect("preview");
}

#[tokio::test]
async fn a_subscriber_cannot_manage_editors() {
    let w = world();
    let link = subscribe(&w).await.id;
    let (_, code) = code_of("Bob");
    for err in [
        w.sub.shares.editors(link).expect_err("list").code,
        w.sub
            .shares
            .editor_preview(link, &code)
            .expect_err("preview")
            .code,
        w.sub.shares.editor_add(link, &code).expect_err("add").code,
        w.sub
            .shares
            .editor_remove(link, "x")
            .expect_err("remove")
            .code,
    ] {
        assert_eq!(err, ErrorCode::InvalidInput);
    }
    assert_eq!(
        w.sub.shares.editors(link).expect_err("list").message,
        NOT_OWNER
    );
}

// ---- editor promotion, sync and demotion ----

fn sub_link(w: &testkit::World) -> ShareLink {
    w.sub
        .shares
        .with_store(|store| Ok(store.document().shares[0].clone()))
        .expect("document")
}

/// Gives the subscriber a signing identity and makes the owner list it as an editor.
fn make_editor(w: &testkit::World) -> String {
    let secret = [9u8; 32];
    w.sub
        .vault
        .lock()
        .expect("vault")
        .add_identity(Uuid::new_v4(), "Bob", &secret)
        .expect("identity");
    w.sub.shares.refresh_identity_keys();
    let bob = Identity::from_secret(Uuid::new_v4(), "Bob", &secret);
    let code = portolano_shares::identity::encode_public_code(&bob.public());
    w.owner.shares.editor_add(w.link, &code).expect("add");
    encode_key(&bob.key.verifying_key())
}

async fn sync_sub(w: &testkit::World) -> ShareSummary {
    w.sub.shares.sync(None).await.expect("sync").remove(0)
}

fn owner_publishes_rename(w: &testkit::World, to: &str) {
    rename(&w.owner, "web", to).expect("rename");
    w.owner.shares.republish(w.link).expect("republish");
}

#[tokio::test]
async fn a_listed_subscriber_becomes_an_editor_with_the_vault_locked() {
    let w = world();
    let first = subscribe(&w).await;
    let shown = first.root_node_id.expect("root");
    let web = find(&w.sub, "web").expect("web").id();
    let wanted = CredentialRef::Id { id: Uuid::new_v4() };
    w.sub.shares.set_credential(web, wanted).expect("choose");
    let key = make_editor(&w);
    w.sub.vault.lock().expect("vault").lock().expect("lock");

    let synced = sync_sub(&w).await;
    assert_eq!(synced.role, ShareRole::Editor);
    assert_eq!(synced.last_error, None);
    assert!(!synced.dirty);
    assert_eq!(synced.root_node_id, Some(shown));
    let link = sub_link(&w);
    assert_eq!(link.editor_key, Some(key));
    assert_eq!(link.overrides.len(), 1);
    // The nodes are writable now, with the same ids and the same credential choice.
    assert_eq!(find(&w.sub, "web").expect("web").id(), web);
    rename(&w.sub, "web", "web edited").expect("edit");
    assert!(dirty(&w.sub));
    let Some(Node::Connection(c)) = find(&w.sub, "web edited") else {
        panic!("edited node");
    };
    assert_eq!(c.credential, wanted);
}

#[tokio::test]
async fn an_editor_without_changes_follows_the_new_revision() {
    let w = world();
    subscribe(&w).await;
    make_editor(&w);
    sync_sub(&w).await;
    owner_publishes_rename(&w, "web 2");

    let synced = sync_sub(&w).await;
    assert_eq!((synced.revision, synced.dirty), (3, false));
    assert!(find(&w.sub, "web 2").is_some());
    assert!(!w.sub.shares.theirs_path(sub_link(&w).id).exists());
    assert_eq!(sub_link(&w).theirs_revision, 0);
    // Editable on the new base.
    rename(&w.sub, "web 2", "web 3").expect("edit");
    assert!(dirty(&w.sub));
}

#[tokio::test]
async fn an_editor_with_changes_keeps_the_copy_and_saves_the_remote_one_apart() {
    let w = world();
    subscribe(&w).await;
    make_editor(&w);
    let before = sync_sub(&w).await.revision;
    rename(&w.sub, "web", "mine").expect("edit");
    owner_publishes_rename(&w, "theirs");

    let synced = sync_sub(&w).await;
    assert_eq!((synced.revision, synced.dirty), (before, true));
    assert!(find(&w.sub, "mine").is_some());
    assert!(find(&w.sub, "theirs").is_none());
    let link = sub_link(&w);
    assert_eq!(link.theirs_revision, before + 1);
    let kept = decode(&fs::read(w.sub.shares.theirs_path(sub_link(&w).id)).expect("theirs"))
        .expect("file");
    assert_eq!(kept.payload.revision, before + 1);
    // The base still is the old one.
    assert_eq!(link.last_revision, before);
    // The same file again changes nothing.
    sync_sub(&w).await;
    assert_eq!(sub_link(&w).theirs_revision, before + 1);
}

#[tokio::test]
async fn an_editor_removed_without_changes_goes_back_to_subscriber() {
    let w = world();
    subscribe(&w).await;
    let key = make_editor(&w);
    sync_sub(&w).await;
    w.owner.shares.editor_remove(w.link, &key).expect("remove");

    let synced = sync_sub(&w).await;
    assert_eq!(synced.role, ShareRole::Subscriber);
    assert_eq!(synced.status, ShareStatus::Ok);
    assert!(!sub_link(&w).removed_with_changes);
    assert!(!w.sub.shares.work_path(sub_link(&w).id).exists());
    assert!(rename(&w.sub, "web", "x").is_err());
}

#[tokio::test]
async fn an_editor_removed_with_changes_can_save_them_as_a_local_folder() {
    let w = world();
    subscribe(&w).await;
    let key = make_editor(&w);
    sync_sub(&w).await;
    rename(&w.sub, "web", "mine").expect("edit");
    w.owner.shares.editor_remove(w.link, &key).expect("remove");

    let synced = sync_sub(&w).await;
    assert_eq!(synced.role, ShareRole::Subscriber);
    assert_eq!(synced.status, ShareStatus::RemovedWithChanges);
    assert!(find(&w.sub, "mine").is_none());
    // Not while the choice is open.
    assert!(w.sub.shares.unsubscribe(sub_link(&w).id).is_err());

    w.sub.shares.removed_save(sub_link(&w).id).expect("save");
    let after = &summaries(&w.sub)[0];
    assert_eq!(after.status, ShareStatus::Ok);
    assert!(!w.sub.shares.work_path(sub_link(&w).id).exists());
    let mine = find(&w.sub, "mine").expect("local copy");
    assert_ne!(mine.id(), w.web);
    let shown = find(&w.sub, "web").expect("mounted").id();
    assert_ne!(mine.id(), shown);
    assert!(w.sub.shares.removed_save(sub_link(&w).id).is_err());
}

#[tokio::test]
async fn an_editor_removed_with_changes_can_discard_them() {
    let w = world();
    subscribe(&w).await;
    let key = make_editor(&w);
    sync_sub(&w).await;
    rename(&w.sub, "web", "mine").expect("edit");
    w.owner.shares.editor_remove(w.link, &key).expect("remove");
    sync_sub(&w).await;

    w.sub
        .shares
        .removed_discard(sub_link(&w).id)
        .expect("discard");
    assert_eq!(summaries(&w.sub)[0].status, ShareStatus::Ok);
    assert!(!w.sub.shares.work_path(sub_link(&w).id).exists());
    assert!(find(&w.sub, "mine").is_none());
    w.sub
        .shares
        .unsubscribe(sub_link(&w).id)
        .expect("unsubscribe");
}

#[tokio::test]
async fn syncing_does_not_change_the_role_of_an_owner() {
    let w = world();
    let synced = w.owner.shares.sync(Some(w.link)).await.expect("sync");
    assert_eq!(synced[0].role, ShareRole::Owner);
    assert_eq!(summaries(&w.owner)[0].role, ShareRole::Owner);
}

// ---- automatic publication and merge (B4) ----

fn file_revision(w: &testkit::World) -> u64 {
    decode(&fs::read(&w.file).expect("file"))
        .expect("decode")
        .payload
        .revision
}

fn file_signer(w: &testkit::World) -> String {
    encode_key(
        &decode(&fs::read(&w.file).expect("file"))
            .expect("decode")
            .signer,
    )
}

fn add_folder(state: &AppState, name: &str, parent: Uuid) {
    edit_node(state, testkit::folder(name, Some(parent))).expect("add");
}

fn unlock(state: &AppState) {
    let mut vault = state.vault.lock().expect("vault");
    vault
        .unlock(SecretString::from("test password".to_owned()))
        .expect("unlock");
    drop(vault);
    state.shares.refresh_identity_keys();
}

#[test]
fn publishing_with_the_base_unchanged_signs_the_next_revision() {
    let w = world();
    rename(&w.owner, "web", "web 2").expect("rename");
    assert!(dirty(&w.owner));
    let summary = w.owner.shares.publish_now(w.link).expect("publish");
    assert_eq!((summary.revision, summary.dirty), (2, false));
    assert_eq!(file_revision(&w), 2);
    // Nothing left to publish: the file stays as it is.
    w.owner.shares.publish_now(w.link).expect("again");
    assert_eq!(file_revision(&w), 2);
}

#[tokio::test]
async fn an_editor_merges_a_newer_revision_and_the_owner_receives_the_result() {
    let w = world();
    subscribe(&w).await;
    let key = make_editor(&w);
    sync_sub(&w).await;
    rename(&w.sub, "web", "mine").expect("edit");
    add_folder(&w.owner, "Extra", w.team);
    w.owner.shares.republish(w.link).expect("republish");
    let theirs = file_revision(&w);

    // The sync merges and publishes in one go.
    let synced = sync_sub(&w).await;
    assert_eq!((synced.revision, synced.dirty), (theirs + 1, false));
    assert_eq!(file_revision(&w), theirs + 1);
    assert_eq!(file_signer(&w), key);
    assert!(find(&w.sub, "mine").is_some() && find(&w.sub, "Extra").is_some());

    let owner = w.owner.shares.sync(None).await.expect("sync").remove(0);
    assert_eq!(owner.role, ShareRole::Owner);
    assert_eq!((owner.revision, owner.dirty), (theirs + 1, false));
    assert!(find(&w.owner, "mine").is_some());
    assert!(find(&w.owner, "Extra").is_some());
}

#[tokio::test]
async fn conflicts_publish_nothing_survive_a_restart_and_resolve() {
    let w = world();
    subscribe(&w).await;
    make_editor(&w);
    sync_sub(&w).await;
    rename(&w.sub, "web", "mine").expect("edit");
    owner_publishes_rename(&w, "theirs");
    let theirs = file_revision(&w);

    let synced = sync_sub(&w).await;
    assert_eq!(synced.status, ShareStatus::Conflicts);
    assert_eq!(synced.conflicts.len(), 1);
    assert!(synced.dirty);
    assert_eq!(file_revision(&w), theirs, "nothing is written");
    let conflict = synced.conflicts[0].clone();
    assert_eq!(conflict.mine.as_ref().map(Node::name), Some("mine"));
    assert_eq!(conflict.theirs.as_ref().map(Node::name), Some("theirs"));

    let restarted = AppState::new(w._sub_dir.path().to_path_buf());
    let again = &summaries(&restarted)[0];
    assert_eq!(again.status, ShareStatus::Conflicts);
    assert_eq!(again.conflicts, synced.conflicts);

    unlock(&restarted);
    let choices = BTreeMap::from([(conflict.id, Choice::Mine)]);
    let done = restarted
        .shares
        .resolve(sub_link(&w).id, choices)
        .expect("resolve");
    assert_eq!((done.status, done.dirty), (ShareStatus::Ok, false));
    assert!(done.conflicts.is_empty());
    assert_eq!(file_revision(&w), theirs + 1);
    assert!(find(&restarted, "mine").is_some());
    let kept = w.owner.shares.sync(None).await.expect("sync").remove(0);
    assert_eq!(kept.revision, theirs + 1);
    assert!(find(&w.owner, "mine").is_some());
}

#[tokio::test]
async fn the_editor_list_follows_the_owner_and_survives_a_restart() {
    let w = world();
    subscribe(&w).await;
    make_editor(&w);
    sync_sub(&w).await;
    owner_publishes_rename(&w, "web 2");
    let synced = sync_sub(&w).await;
    assert_eq!(synced.last_error, None);

    let restarted = AppState::new(w._sub_dir.path().to_path_buf());
    assert_eq!(summaries(&restarted)[0].last_error, None);
    assert_eq!(summaries(&restarted)[0].role, ShareRole::Editor);
    assert!(find(&restarted, "web 2").is_some());
    rename(&w.owner, "web 2", "web 3").expect("rename");
    w.owner.shares.republish(w.link).expect("republish");
    let after = restarted.shares.sync(None).await.expect("sync").remove(0);
    assert_eq!(
        (after.last_error, after.revision),
        (None, file_revision(&w))
    );
}

#[test]
fn a_locked_vault_keeps_the_changes_until_it_is_unlocked() {
    let w = world();
    rename(&w.owner, "web", "web 2").expect("rename");
    w.owner.vault.lock().expect("vault").lock().expect("lock");
    assert!(w.owner.shares.publish_now(w.link).is_err());
    let summary = &summaries(&w.owner)[0];
    assert!(summary.dirty);
    assert!(summary.last_error.is_some());
    assert_eq!(file_revision(&w), 1);

    unlock(&w.owner);
    let done = w.owner.shares.publish_now(w.link).expect("publish");
    assert_eq!(
        (done.revision, done.dirty, done.last_error),
        (2, false, None)
    );
}

#[tokio::test]
async fn two_near_simultaneous_publications_do_not_overwrite_each_other() {
    let w = world();
    subscribe(&w).await;
    make_editor(&w);
    sync_sub(&w).await;
    let base = file_revision(&w);
    rename(&w.owner, "web", "owner web").expect("owner edit");
    let mounted = find(&w.sub, "Team").expect("Team").id();
    add_folder(&w.sub, "Extra", mounted);
    // The owner publishes between the editor's last read and its write.
    let owner = Arc::clone(&w.owner.shares);
    let link = w.link;
    w.sub.shares.set_before_write(move || {
        owner.republish(link).expect("owner publishes");
    });

    let done = w.sub.shares.publish_now(sub_link(&w).id).expect("publish");
    assert_eq!((done.dirty, done.status), (false, ShareStatus::Ok));
    assert_eq!(file_revision(&w), base + 2);
    let owner = w.owner.shares.sync(None).await.expect("sync").remove(0);
    assert_eq!(owner.revision, base + 2);
    assert!(find(&w.owner, "owner web").is_some());
    assert!(find(&w.owner, "Extra").is_some());
}

#[tokio::test]
async fn an_edit_is_published_on_its_own_after_the_pause() {
    let w = world();
    w.owner.shares.set_auto_delay(Duration::from_millis(60));
    w.owner.shares.start_auto();
    rename(&w.owner, "web", "web 2").expect("rename");
    assert_eq!(file_revision(&w), 1, "not before the pause");
    for _ in 0..150 {
        if file_revision(&w) == 2 && !dirty(&w.owner) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(file_revision(&w), 2);
    assert!(!dirty(&w.owner));
    w.owner.shares.shutdown();
}

#[tokio::test]
async fn two_files_of_the_same_revision_from_a_sync_client_are_merged() {
    let w = world();
    subscribe(&w).await;
    make_editor(&w);
    sync_sub(&w).await;
    let base_bytes = fs::read(&w.file).expect("file");
    let base = file_revision(&w);

    // Both write revision base+1 from the same base; the sync client keeps the owner's.
    owner_publishes_rename(&w, "owner web");
    let owner_bytes = fs::read(&w.file).expect("owner file");
    fs::write(&w.file, &base_bytes).expect("back");
    let mounted = find(&w.sub, "Team").expect("Team").id();
    add_folder(&w.sub, "Extra", mounted);
    w.sub.shares.publish_now(sub_link(&w).id).expect("publish");
    assert_eq!(file_revision(&w), base + 1);
    fs::write(&w.file, &owner_bytes).expect("replaced");

    let synced = sync_sub(&w).await;
    assert_eq!(synced.last_error, None);
    assert_eq!((synced.revision, synced.dirty), (base + 2, false));
    assert_eq!(file_revision(&w), base + 2);
    assert!(find(&w.sub, "owner web").is_some() && find(&w.sub, "Extra").is_some());
    let owner = w.owner.shares.sync(None).await.expect("sync").remove(0);
    assert_eq!(owner.revision, base + 2);
    assert!(find(&w.owner, "owner web").is_some() && find(&w.owner, "Extra").is_some());
}

#[tokio::test]
async fn an_unlisted_editor_with_nothing_of_its_own_just_follows() {
    let w = world();
    subscribe(&w).await;
    let key = make_editor(&w);
    sync_sub(&w).await;
    w.owner.shares.editor_remove(w.link, &key).expect("remove");
    let theirs = file_revision(&w);
    let synced = sync_sub(&w).await;
    assert_eq!(synced.last_error, None);
    assert_eq!(
        file_revision(&w),
        theirs,
        "nothing signed by the old editor"
    );
    assert!(!synced.dirty);
}

#[tokio::test]
async fn a_stable_garbage_file_is_overwritten_by_the_owner() {
    let w = world();
    fs::write(&w.file, b"not a share at all, but new").expect("plant");
    w.owner.shares.set_settle(Duration::from_millis(10));
    rename(&w.owner, "web", "web 2").expect("rename");
    // A decode failure that is stable is overwritten by the owner.
    assert!(w.owner.shares.publish_now(w.link).is_ok());
    assert_eq!(file_revision(&w), 2);
}

#[tokio::test]
async fn a_file_that_changes_while_it_is_read_is_not_overwritten() {
    let w = world();
    fs::write(&w.file, b"half").expect("plant");
    w.owner.shares.set_settle(Duration::from_millis(1));
    let path = w.file.clone();
    w.owner.shares.set_while_settling(move || {
        fs::write(&path, b"half and more of it").expect("grow");
    });
    rename(&w.owner, "web", "web 2").expect("rename");
    let err = w.owner.shares.publish_now(w.link).expect_err("changing");
    assert!(err.message.contains("being written"));
    assert_eq!(fs::read(&w.file).expect("file"), b"half and more of it");
}

#[tokio::test]
async fn unsubscribing_removes_the_unconfirmed_copy() {
    let w = world();
    subscribe(&w).await;
    make_editor(&w);
    sync_sub(&w).await;
    let mounted = find(&w.sub, "Team").expect("Team").id();
    add_folder(&w.sub, "Extra", mounted);
    let id = sub_link(&w).id;
    w.sub.shares.publish_now(id).expect("publish");
    let prev = w
        ._sub_dir
        .path()
        .join("shares")
        .join(format!("{id}.prev.portolano-share"));
    assert!(prev.exists(), "kept until a sync reads the file back");
    sync_sub(&w).await;
    assert!(!prev.exists(), "confirmed by the sync");
    add_folder(&w.sub, "Again", mounted);
    w.sub.shares.publish_now(id).expect("publish");
    assert!(prev.exists());
    w.sub.shares.unsubscribe(id).expect("unsubscribe");
    assert!(!prev.exists());
}

#[tokio::test]
async fn edits_that_keep_coming_are_published_after_the_longest_pause() {
    let w = world();
    w.owner.shares.set_auto_delay(Duration::from_millis(50));
    w.owner.shares.start_auto();
    // An edit every 30 ms keeps pushing the pause back; the cap (10 pauses) ends it.
    let started = std::time::Instant::now();
    let mut n = 0;
    while file_revision(&w) == 1 && started.elapsed() < Duration::from_secs(5) {
        add_folder(&w.owner, &format!("f{n}"), w.team);
        n += 1;
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(file_revision(&w) >= 2, "published although edits go on");
    assert!(started.elapsed() < Duration::from_secs(2));
    w.owner.shares.shutdown();
}

// ---- the share file is not trusted (B4 review) ----

fn bob() -> Identity {
    Identity::from_secret(Uuid::new_v4(), "Bob", &[9u8; 32])
}

/// Rewrites the share file: `change` edits the payload, `signer` signs it.
fn plant(w: &testkit::World, signer: &Identity, change: impl FnOnce(&mut SharePayload)) {
    let mut payload = decode(&fs::read(&w.file).expect("file"))
        .expect("decode")
        .payload;
    change(&mut payload);
    fs::write(&w.file, encode(&payload, signer).expect("encode")).expect("plant");
}

#[tokio::test]
async fn a_file_an_editor_signed_that_cannot_be_sanitised_does_not_block_the_owner() {
    let w = world();
    subscribe(&w).await;
    let key = make_editor(&w);
    sync_sub(&w).await;
    // Valid for `accept` (listed editor, newer revision), but two items share an id.
    plant(&w, &bob(), |p| {
        p.revision += 1;
        let first = p.nodes[0].clone();
        p.nodes.push(first);
    });
    let planted = fs::read(&w.file).expect("file");

    // An editor gets an error and the file stays.
    let mounted = find(&w.sub, "Team").expect("Team").id();
    add_folder(&w.sub, "Extra", mounted);
    assert!(w.sub.shares.publish_now(sub_link(&w).id).is_err());
    assert_eq!(fs::read(&w.file).expect("file"), planted);

    // The owner can still remove the editor: the file is replaced by a good one.
    let left = w.owner.shares.editor_remove(w.link, &key).expect("remove");
    assert!(left.is_empty());
    let after = decode(&fs::read(&w.file).expect("file")).expect("decode");
    assert_ne!(encode_key(&after.signer), key);
    assert!(after.payload.editors.keys.is_empty());
    assert!(portolano_shares::sanitize::sanitize(after.payload.nodes).is_ok());
}

#[tokio::test]
async fn a_forged_editor_list_is_never_signed_again_by_the_owner() {
    let w = world();
    subscribe(&w).await;
    make_editor(&w);
    let cache = w.owner.shares.cache_path(w.link);
    fs::remove_file(&cache).ok();
    let mallory = Identity::from_secret(Uuid::new_v4(), "Mallory", &[5u8; 32]);
    let entry = KeyEntry::new("Mallory", &mallory.key.verifying_key());
    plant(&w, &mallory, |p| {
        p.editors = EditorList {
            version: p.editors.version + 1,
            owner_signature: sign_editors(
                p.share_id,
                p.editors.version + 1,
                std::slice::from_ref(&entry),
                &mallory,
            ),
            keys: vec![entry.clone()],
        };
    });
    assert!(w.owner.shares.editors(w.link).is_err());
    let code = portolano_shares::identity::encode_public_code(&bob().public());
    assert!(w.owner.shares.editor_add(w.link, &code).is_err());
    let file = decode(&fs::read(&w.file).expect("file")).expect("decode");
    assert!(file
        .payload
        .editors
        .keys
        .iter()
        .all(|k| k.name == "Mallory"));
}

#[tokio::test]
async fn a_file_that_keeps_changing_fails_after_two_rounds_and_is_tried_again() {
    let w = world();
    w.owner.shares.set_settle(Duration::from_millis(1));
    let rounds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    fn arm(
        shares: Arc<ShareService>,
        path: std::path::PathBuf,
        rounds: Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let again = Arc::clone(&shares);
        shares.set_before_write(move || {
            let n = rounds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            fs::write(&path, format!("garbage {n}")).expect("write");
            arm(Arc::clone(&again), path.clone(), Arc::clone(&rounds));
        });
    }
    arm(
        Arc::clone(&w.owner.shares),
        w.file.clone(),
        Arc::clone(&rounds),
    );
    rename(&w.owner, "web", "web 2").expect("rename");
    let result = w.owner.shares.auto_publish(w.link);
    assert!(matches!(result, AutoResult::Failed), "scheduled again");
    assert_eq!(rounds.load(std::sync::atomic::Ordering::SeqCst), 2);
    let summary = &summaries(&w.owner)[0];
    assert!(summary
        .last_error
        .as_deref()
        .is_some_and(|e| e.contains("keeps changing")));
    assert!(summary.dirty);
}

/// A restarted editor whose saved base is gone (the working copy is still there).
fn without_base(w: &testkit::World) -> AppState {
    let id = sub_link(w).id;
    fs::remove_file(
        w._sub_dir
            .path()
            .join("shares")
            .join(format!("{id}.portolano-share")),
    )
    .expect("remove cache");
    let restarted = AppState::new(w._sub_dir.path().to_path_buf());
    unlock(&restarted);
    restarted
}

#[tokio::test]
async fn a_lost_base_turns_an_item_only_in_the_file_into_a_conflict() {
    let w = world();
    subscribe(&w).await;
    make_editor(&w);
    sync_sub(&w).await;
    let mounted = find(&w.sub, "Team").expect("Team").id();
    add_folder(&w.sub, "Mine", mounted);
    add_folder(&w.owner, "Extra", w.team);
    w.owner.shares.republish(w.link).expect("republish");
    let theirs = file_revision(&w);

    let restarted = without_base(&w);
    let done = restarted
        .shares
        .publish_now(sub_link(&w).id)
        .expect("publish");
    assert_eq!(done.status, ShareStatus::Conflicts);
    assert_eq!(done.conflicts.len(), 1);
    assert_eq!(
        done.conflicts[0].theirs.as_ref().map(Node::name),
        Some("Extra")
    );
    assert_eq!(file_revision(&w), theirs, "nothing is written");
    assert!(
        find(&restarted, "Extra").is_none(),
        "not brought back silently"
    );
}

#[tokio::test]
async fn a_lost_base_with_the_file_unchanged_uses_the_file_as_base() {
    let w = world();
    subscribe(&w).await;
    make_editor(&w);
    sync_sub(&w).await;
    let base = file_revision(&w);
    let mounted = find(&w.sub, "Team").expect("Team").id();
    add_folder(&w.sub, "Mine", mounted);
    let restarted = without_base(&w);
    let done = restarted
        .shares
        .publish_now(sub_link(&w).id)
        .expect("publish");
    assert_eq!((done.status, done.revision), (ShareStatus::Ok, base + 1));
    assert!(find(&restarted, "web").is_some() && find(&restarted, "Mine").is_some());
}

#[tokio::test]
async fn an_editor_does_not_publish_with_an_editor_list_older_than_it_knows() {
    let w = world();
    subscribe(&w).await;
    let cache = w
        ._sub_dir
        .path()
        .join("shares")
        .join(format!("{}.portolano-share", sub_link(&w).id));
    let old = fs::read(&cache).expect("cache");
    make_editor(&w);
    sync_sub(&w).await;
    assert!(sub_link(&w).editors_version > 1);
    fs::write(&cache, old).expect("older list");
    fs::remove_file(&w.file).expect("file gone");
    let mounted = find(&w.sub, "Team").expect("Team").id();
    add_folder(&w.sub, "Extra", mounted);
    assert!(w.sub.shares.publish_now(sub_link(&w).id).is_err());
    assert!(!w.file.exists(), "nothing is written");
}

#[tokio::test]
async fn a_file_of_a_newer_format_or_another_share_is_never_overwritten() {
    let w = world();
    rename(&w.owner, "web", "web 2").expect("rename");

    let mut envelope: serde_json::Value =
        serde_json::from_slice(&fs::read(&w.file).expect("file")).expect("json");
    envelope["version"] = 99.into();
    let newer = serde_json::to_vec(&envelope).expect("json");
    fs::write(&w.file, &newer).expect("plant");
    assert!(w.owner.shares.publish_now(w.link).is_err());
    assert_eq!(fs::read(&w.file).expect("file"), newer);

    fs::write(&w.file, b"").expect("reset");
    let w2 = world();
    let other = fs::read(&w2.file).expect("other share");
    fs::write(&w.file, &other).expect("plant");
    assert!(w.owner.shares.publish_now(w.link).is_err());
    assert_eq!(fs::read(&w.file).expect("file"), other);
}

#[tokio::test]
async fn an_edit_that_cannot_be_put_on_the_published_result_asks_to_redo_it() {
    let w = world();
    subscribe(&w).await;
    make_editor(&w);
    sync_sub(&w).await;
    let mounted = find(&w.sub, "Team").expect("Team").id();
    add_folder(&w.sub, "A", mounted);
    add_folder(&w.sub, "B", mounted);
    w.sub.shares.publish_now(sub_link(&w).id).expect("publish");
    // A sync reads the file back: the publication is confirmed.
    sync_sub(&w).await;
    w.owner.shares.sync(None).await.expect("sync");
    let (a, b) = (
        find(&w.owner, "A").expect("A"),
        find(&w.owner, "B").expect("B"),
    );
    // The owner puts A inside B and publishes.
    let mut moved = a.clone();
    moved.set_parent_id(Some(b.id()));
    edit_node(&w.owner, moved).expect("move");
    w.owner.shares.republish(w.link).expect("republish");
    // The editor has a change of its own, and while it is published moves B inside A.
    add_folder(&w.sub, "X", find(&w.sub, "Team").expect("Team").id());
    let (sub_a, sub_b) = (find(&w.sub, "A").expect("A"), find(&w.sub, "B").expect("B"));
    let shares = Arc::clone(&w.sub.shares);
    w.sub.shares.set_before_write(move || {
        let mut node = sub_b.clone();
        node.set_parent_id(Some(sub_a.id()));
        shares
            .with_store(|store| {
                let remote = shares.remote_map(store.document())?;
                shares.edit_work(store, &remote, WorkOp::Upsert(node.clone()))
            })
            .expect("edit meanwhile");
    });
    let err = w.sub.shares.publish_now(sub_link(&w).id).expect_err("redo");
    assert!(err.message.contains("redo"));
    // The owner's change and the editor's other change stay; the move that clashed is gone.
    assert_eq!(
        find(&w.sub, "A").expect("A").parent_id(),
        Some(find(&w.sub, "B").expect("B").id())
    );
    assert!(find(&w.sub, "X").is_some());
    assert_eq!(
        find(&w.sub, "B").expect("B").parent_id(),
        Some(find(&w.sub, "Team").expect("Team").id())
    );
}

// ---- security regressions ----

#[tokio::test]
async fn a_removed_editor_cannot_push_the_revision_above_the_owner() {
    let w = world();
    subscribe(&w).await;
    let key = make_editor(&w);
    sync_sub(&w).await;
    let listed = decode(&fs::read(&w.file).expect("file"))
        .expect("decode")
        .payload
        .editors;
    w.owner.shares.editor_remove(w.link, &key).expect("remove");
    // The removed editor overwrites the file with the old (owner-signed) list and a far revision,
    // before the subscriber has fetched the removal.
    let planted = file_revision(&w) + (1 << 32) - 1;
    plant(&w, &bob(), |p| {
        p.editors = listed;
        p.revision = planted;
    });
    assert_eq!(sync_sub(&w).await.revision, planted);

    owner_publishes_rename(&w, "after");
    assert!(file_revision(&w) > planted);
    let synced = sync_sub(&w).await;
    assert_eq!(synced.revision, file_revision(&w));
    assert!(find(&w.sub, "after").is_some());
}

/// Owner tree: Team > { Prod, Misc > web }. The subscriber confirms everything and puts an
/// override on `Prod` and on `web`; returns the shown ids of `Prod` and `Misc` and the credential.
async fn pinned_world() -> (testkit::World, Uuid, Uuid, Uuid, CredentialRef) {
    let w = world();
    let prod = testkit::folder("Prod", Some(w.team));
    let misc = testkit::folder("Misc", Some(w.team));
    let (prod_id, misc_id) = (prod.id(), misc.id());
    edit_node(&w.owner, prod).expect("prod");
    edit_node(&w.owner, misc).expect("misc");
    let Some(Node::Connection(mut c)) = find(&w.owner, "web") else {
        panic!("connection");
    };
    c.parent_id = Some(misc_id);
    edit_node(&w.owner, Node::Connection(c)).expect("move");
    w.owner.shares.republish(w.link).expect("republish");
    subscribe(&w).await;
    let cred = CredentialRef::Id { id: Uuid::new_v4() };
    let shown = |name: &str| find(&w.sub, name).expect(name).id();
    w.sub
        .shares
        .set_credential(shown("Prod"), cred)
        .expect("folder credential");
    let web = shown("web");
    (w, prod_id, misc_id, web, cred)
}

fn web_credential(w: &testkit::World) -> CredentialRef {
    match find(&w.sub, "web") {
        Some(Node::Connection(c)) => c.credential,
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn moving_a_confirmed_connection_under_a_credential_folder_makes_it_pending() {
    let (w, prod, _, _, _) = pinned_world().await;
    assert_eq!(web_credential(&w), CredentialRef::Inherit);
    let Some(Node::Connection(mut c)) = find(&w.owner, "web") else {
        panic!("connection");
    };
    c.parent_id = Some(prod);
    edit_node(&w.owner, Node::Connection(c)).expect("move");
    w.owner.shares.republish(w.link).expect("republish");
    let synced = w.sub.shares.sync(None).await.expect("sync");
    assert_eq!(synced[0].pending_targets, 1);
    assert_eq!(web_credential(&w), CredentialRef::None);
}

#[tokio::test]
async fn moving_the_folder_of_a_confirmed_connection_makes_it_pending() {
    let (w, prod, misc, _, _) = pinned_world().await;
    let Some(Node::Folder(mut f)) = find(&w.owner, "Misc") else {
        panic!("folder");
    };
    assert_eq!(f.id, misc);
    f.parent_id = Some(prod);
    edit_node(&w.owner, Node::Folder(f)).expect("move");
    w.owner.shares.republish(w.link).expect("republish");
    let synced = w.sub.shares.sync(None).await.expect("sync");
    assert_eq!(synced[0].pending_targets, 1);
    assert_eq!(web_credential(&w), CredentialRef::None);
}

/// An editor with a credential on `web` (whose host the owner then changes: pending) and on
/// `db` (unchanged: confirmed). Returns the credential.
async fn editor_with_a_pending_host() -> (testkit::World, CredentialRef) {
    let w = world();
    edit_node(&w.owner, testkit::ssh("db", "db.example.net", Some(w.team))).expect("db");
    w.owner.shares.republish(w.link).expect("republish");
    subscribe(&w).await;
    make_editor(&w);
    sync_sub(&w).await;
    let cred = CredentialRef::Id { id: Uuid::new_v4() };
    for name in ["web", "db"] {
        let id = find(&w.sub, name).expect(name).id();
        w.sub.shares.set_credential(id, cred).expect("credential");
    }
    let Some(Node::Connection(mut c)) = find(&w.owner, "web") else {
        panic!("connection");
    };
    c.host = "elsewhere.example.net".into();
    edit_node(&w.owner, Node::Connection(c)).expect("change host");
    w.owner.shares.republish(w.link).expect("republish");
    assert_eq!(sync_sub(&w).await.pending_targets, 1);
    (w, cred)
}

fn local_credential(w: &testkit::World, name: &str) -> CredentialRef {
    match find(&w.sub, name) {
        Some(Node::Connection(c)) => c.credential,
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn moving_a_pending_host_does_not_confirm_it() {
    let (w, _) = editor_with_a_pending_host().await;
    let team = find(&w.sub, "Team").expect("team").id();
    edit_node(&w.sub, testkit::folder("Moved", Some(team))).expect("folder");
    let moved = find(&w.sub, "Moved").expect("moved").id();
    let Some(Node::Connection(mut c)) = find(&w.sub, "web") else {
        panic!("connection");
    };
    c.parent_id = Some(moved);
    edit_node(&w.sub, Node::Connection(c)).expect("move");
    assert_eq!(sync_sub(&w).await.pending_targets, 1);
    assert_eq!(local_credential(&w, "web"), CredentialRef::None);
}

#[tokio::test]
async fn unsubscribing_keeps_credentials_only_on_confirmed_hosts() {
    let (w, cred) = editor_with_a_pending_host().await;
    w.sub
        .shares
        .unsubscribe(sub_link(&w).id)
        .expect("unsubscribe");
    assert_eq!(local_credential(&w, "web"), CredentialRef::None);
    assert_eq!(local_credential(&w, "db"), cred);
}

#[tokio::test]
async fn saving_a_removed_copy_keeps_credentials_only_on_confirmed_hosts() {
    let (w, cred) = editor_with_a_pending_host().await;
    rename(&w.sub, "db", "mine").expect("edit");
    let key = encode_key(&bob().key.verifying_key());
    w.owner.shares.editor_remove(w.link, &key).expect("remove");
    assert_eq!(sync_sub(&w).await.status, ShareStatus::RemovedWithChanges);
    w.sub.shares.removed_save(sub_link(&w).id).expect("save");
    // The copies live next to the mounted folder, under new ids.
    let local: Vec<_> = with_document(&w.sub, |doc| Ok(doc.nodes.clone())).expect("document");
    let of = |name: &str| {
        local
            .iter()
            .find_map(|n| match n {
                Node::Connection(c) if c.name == name && c.id != w.web => Some(c.credential),
                _ => None,
            })
            .expect(name)
    };
    assert_eq!(of("web"), CredentialRef::None);
    assert_eq!(of("mine"), cred);
}
