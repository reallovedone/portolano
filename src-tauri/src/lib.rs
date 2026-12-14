//! Portolano application crate: Tauri setup, shared state and IPC commands.

mod clipboard;
mod commands;
mod error;
mod history;
#[cfg(target_os = "macos")]
mod menu;
mod quick_unlock;
mod quit;
#[cfg(target_os = "macos")]
mod quit_macos;
mod settings;
mod shares;
mod state;
mod update;

use std::sync::Arc;

use tauri::{Emitter, Manager, RunEvent, WindowEvent};
use tracing_subscriber::EnvFilter;

use crate::state::AppState;

/// Whether an event of `target` at `level` may be logged at all, whatever `RUST_LOG` says. It
/// only ever removes events, so a stricter user level (`RUST_LOG=error`) stays as it is.
///
/// - `ironrdp_cliprdr` logs file names of the remote clipboard when it has to fix or skip one;
///   file names are never logged by Portolano.
/// - `sspi` (Kerberos and NTLM) is off completely: even its error-level events can carry
///   secrets or personal data (for example the whole KDC error, with user and realm names, in
///   the AS exchange).
/// - `ironrdp_connector` can log the connection configuration, including the KDC address, at
///   debug level: it is capped at warnings.
fn log_allowed(target: &str, level: &tracing::Level) -> bool {
    let is = |name: &str| {
        target == name
            || target
                .strip_prefix(name)
                .is_some_and(|rest| rest.starts_with("::"))
    };
    if is("ironrdp_cliprdr") || is("sspi") {
        return false;
    }
    !is("ironrdp_connector") || *level <= tracing::Level::WARN
}

fn init_tracing() {
    use tracing_subscriber::filter::{filter_fn, FilterExt};
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::Layer;

    let env = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let filter = env.and(filter_fn(|meta| log_allowed(meta.target(), meta.level())));
    // `try_init` only fails when a global subscriber is already installed (for example in
    // tests); logging then goes to that subscriber, so there is nothing to recover.
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().with_filter(filter))
        .try_init()
        .ok();
}

/// Best-effort hardening: no core dump of this process (it would hold the unlocked vault and the
/// quick unlock key). The limit is lowered for good (soft and hard).
#[cfg(unix)]
fn disable_core_dumps() {
    let none = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `setrlimit` only reads the struct passed by reference.
    if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &none) } != 0 {
        tracing::warn!("could not disable core dumps");
    }
}

/// Starts the application.
pub fn run() {
    init_tracing();
    #[cfg(unix)]
    disable_core_dumps();
    // Several TLS providers end up compiled in (the updater brings `ring`, the RDP and VNC code
    // `aws-lc-rs`): fix the process default explicitly so that no library has to guess.
    if tokio_rustls::rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .is_err()
    {
        tracing::debug!("a process-level TLS provider was already installed");
    }

    let mut builder = tauri::Builder::default();
    // One process per data folder: a second one would overwrite the first one's saves. A
    // second launch brings the open window forward instead. It goes first, before any setup.
    // A dev build with its own data folder (`PORTOLANO_DATA_DIR`) may run beside the app.
    if !cfg!(debug_assertions) || std::env::var_os(portolano_core_model::DATA_DIR_ENV).is_none() {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(window) = app.get_window("main") {
                if let Err(e) = window
                    .unminimize()
                    .and_then(|()| window.show())
                    .and_then(|()| window.set_focus())
                {
                    tracing::debug!(error = %e, "could not bring the window forward");
                }
            }
        }));
    }
    // macOS only: the default menu bar plus "Check for Updates…". Elsewhere there is no menu bar.
    #[cfg(target_os = "macos")]
    let builder = builder
        .menu(menu::build)
        .on_menu_event(menu::on_event)
        // A new page of the main webview (reload, crash recovery) starts without any capture.
        .on_page_load(|webview, payload| {
            if menu::restores_on_page_load(webview.label(), payload.event()) {
                menu::set_session_keys(webview.app_handle(), false);
            }
        });
    let app = builder
        // Native open/save file dialogs (import and export). Only the `open` and `save`
        // permissions are granted, in `capabilities/main.json`.
        .plugin(tauri_plugin_dialog::init())
        // Auto-update. Driven from Rust (`commands/update.rs`); no capability grants the webview
        // the plugin's own commands.
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            let data_dir = portolano_core_model::data_dir()?;
            portolano_core_model::private_fs::harden_data_dir(&data_dir)?;
            tracing::info!(data_dir = %data_dir.display(), "starting");
            let state = AppState::new(data_dir.clone());
            // Notices from code outside a command (hooks of a session) reach the main webview.
            let handle = app.handle().clone();
            state.notifier.connect(move |event, payload| {
                if let Err(e) = handle.emit_to("main", event, payload) {
                    tracing::debug!(error = %e, event, "notice not delivered");
                }
            });
            app.manage(state);
            app.manage(quit::Quit::default());
            // ⌘Q, the Quit menu item and Dock → Quit do not raise `ExitRequested` on macOS.
            #[cfg(target_os = "macos")]
            quit_macos::install(app.handle());
            // One settings store for the whole app: the update service and the commands share it.
            let settings = Arc::new(settings::SettingsStore::load(&data_dir));
            app.manage(Arc::clone(&settings));
            app.manage(Arc::new(history::HistoryStore::load(&data_dir)));
            // The saved auto-lock time must reach the vault before the timer's first tick.
            if let Err(e) =
                commands::vault::apply_saved_auto_lock(&app.state::<AppState>(), &settings)
            {
                tracing::warn!(error = %e, "could not apply the saved auto-lock time");
            }
            app.manage(update::UpdateService::new(
                settings,
                app.package_info().version.clone(),
            ));
            // Vault auto-lock timer (WP3).
            commands::vault::spawn_auto_lock(app.handle().clone());
            // Shared folders: sync at start-up, then every 15 minutes. Never blocks `setup`.
            app.state::<AppState>().shares.spawn_periodic();
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            // Contract commands. Keep each group together.
            commands::model::doc_get,
            commands::model::doc_upsert_node,
            commands::model::doc_delete_node,
            commands::model::doc_move_node,
            commands::model::node_reorder,
            commands::model::node_sort_by_name,
            commands::vault::vault_status,
            commands::vault::vault_create,
            commands::vault::vault_unlock,
            commands::vault::vault_change_password,
            commands::vault::vault_lock,
            commands::vault::vault_list,
            commands::vault::vault_upsert,
            commands::vault::vault_delete,
            commands::vault::vault_reveal_secret,
            commands::vault::vault_get_auto_lock,
            commands::vault::vault_set_auto_lock,
            commands::vault::vault_quick_unlock_info,
            commands::vault::vault_set_quick_unlock,
            commands::vault::vault_quick_unlock,
            commands::term::term_open,
            commands::term::term_write,
            commands::term::term_ack,
            commands::term::term_resize,
            commands::term::ssh_host_key_decision,
            commands::term::known_hosts_list,
            commands::term::known_hosts_remove,
            commands::fb::fb_open,
            commands::fb::fb_pointer,
            commands::fb::fb_key,
            commands::fb::fb_resize,
            commands::fb::fb_set_visible,
            commands::fb::fb_cert_decision,
            commands::fb::fb_unencrypted_decision,
            commands::fb::fb_forget_certificate,
            commands::fb::fb_clipboard_save,
            commands::fb::fb_clipboard_cancel,
            commands::web::web_open,
            commands::web::web_set_bounds,
            commands::web::web_navigate,
            commands::session_close,
            commands::session_credential,
            commands::session_credential_cancel,
            commands::transfer::import_preview,
            commands::transfer::import_apply,
            commands::transfer::export_document,
            commands::keyfile::read_private_key_file,
            commands::appearance::appearance_get,
            commands::appearance::appearance_set,
            commands::history::history_record,
            commands::history::history_list,
            commands::update::update_settings,
            commands::update::update_set_auto_check,
            commands::update::update_set_include_prereleases,
            commands::update::update_check,
            commands::update::update_skip,
            commands::update::update_install,
            commands::update::whats_new,
            commands::update::release_notes,
            commands::update::update_open_release_page,
            commands::update::update_open_changelog,
            // Shares
            commands::shares::identity_get,
            commands::shares::identity_create,
            commands::shares::identity_export,
            commands::shares::identity_import,
            commands::shares::share_publish,
            commands::shares::share_republish,
            commands::shares::share_publish_now,
            commands::shares::share_resolve,
            commands::shares::share_editors,
            commands::shares::share_editor_preview,
            commands::shares::share_editor_add,
            commands::shares::share_editor_remove,
            commands::shares::share_preview,
            commands::shares::share_subscribe,
            commands::shares::share_sync,
            commands::shares::share_unsubscribe,
            commands::shares::share_removed_save,
            commands::shares::share_removed_discard,
            commands::shares::share_set_credential,
            commands::shares::share_confirm_targets,
            quit::quit_reply,
            // Not in the contract table: UI-to-backend log line.
            commands::ui_log,
            commands::menu_set_session_keys,
            commands::clipboard_read_text,
        ])
        .build(tauri::generate_context!());

    match app {
        Ok(app) => app.run(|handle, event| match event {
            // The user asked to quit (⌘Q, the menu, the Dock) or closed the last window:
            // the UI decides. `code: Some(_)` is our own `exit(0)` (or the updater's restart).
            RunEvent::ExitRequested { code, api, .. } if quit::intercepts_exit(code) => {
                api.prevent_exit();
                if let Some(quit) = handle.try_state::<quit::Quit>() {
                    quit.request(handle);
                }
            }
            RunEvent::WindowEvent {
                label,
                event: WindowEvent::CloseRequested { api, .. },
                ..
            } if label == "main" => {
                api.prevent_close();
                if let Some(quit) = handle.try_state::<quit::Quit>() {
                    quit.request(handle);
                }
            }
            // The window lost the keyboard or went away while a session held it: the Edit menu
            // must not stay out of the menu bar.
            #[cfg(target_os = "macos")]
            RunEvent::WindowEvent { label, event, .. }
                if menu::restores_on_window_event(&label, &event) =>
            {
                menu::set_session_keys(handle, false);
            }
            RunEvent::Exit => {
                if let Some(state) = handle.try_state::<AppState>() {
                    state.shares.shutdown();
                    state.sessions.close_all();
                    commands::vault::lock_on_exit(&state);
                }
            }
            _ => {}
        }),
        Err(err) => {
            tracing::error!(%err, "failed to build the application");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use tracing::Level;

    /// Even `RUST_LOG=trace` must not turn on the logs of the sign-in libraries, and the cap
    /// never makes a stricter level noisier (it only removes events).
    #[test]
    fn sensitive_crates_stay_quiet_whatever_the_log_level() {
        for level in [
            Level::ERROR,
            Level::WARN,
            Level::INFO,
            Level::DEBUG,
            Level::TRACE,
        ] {
            assert!(!super::log_allowed("sspi", &level));
            assert!(!super::log_allowed("sspi::kerberos::client", &level));
            assert!(!super::log_allowed("ironrdp_cliprdr", &level));
            assert!(super::log_allowed("portolano_session_rdp::session", &level));
            assert!(super::log_allowed("sspix", &level), "only the crate itself");
        }
        assert!(super::log_allowed("ironrdp_connector", &Level::ERROR));
        assert!(super::log_allowed(
            "ironrdp_connector::credssp",
            &Level::WARN
        ));
        assert!(!super::log_allowed("ironrdp_connector", &Level::INFO));
        assert!(!super::log_allowed(
            "ironrdp_connector::credssp",
            &Level::DEBUG
        ));
        assert!(!super::log_allowed("ironrdp_connector", &Level::TRACE));
    }

    /// Release builds keep integer overflow checks (sizes and offsets come from remote servers),
    /// and every crate of the workspace declares the licence.
    #[test]
    fn the_release_profile_checks_overflow_and_every_crate_has_a_licence() {
        let workspace = include_str!("../../Cargo.toml");
        let release = workspace
            .split("[profile.release]")
            .nth(1)
            .expect("a [profile.release] section");
        assert!(release.contains("overflow-checks = true"));
        assert!(workspace.contains("license = \"MIT\""));
        for manifest in [
            include_str!("../Cargo.toml"),
            include_str!("../../crates/core-model/Cargo.toml"),
            include_str!("../../crates/importers/Cargo.toml"),
            include_str!("../../crates/session-rdp/Cargo.toml"),
            include_str!("../../crates/session-term/Cargo.toml"),
            include_str!("../../crates/session-vnc/Cargo.toml"),
            include_str!("../../crates/vault/Cargo.toml"),
        ] {
            assert!(manifest.contains("license.workspace = true"), "{manifest}");
        }
    }

    /// `default-src` does not cover `base-uri`, `form-action` or `object-src`: both policies (the
    /// release one and the one `tauri dev` uses) close them explicitly.
    #[test]
    fn the_content_security_policy_closes_what_default_src_does_not_cover() {
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).expect("tauri.conf.json");
        let security = &conf["app"]["security"];
        for key in ["csp", "devCsp"] {
            let csp = security[key].as_str().expect(key);
            for directive in ["base-uri 'none'", "form-action 'none'", "object-src 'none'"] {
                assert!(csp.contains(directive), "{key} lacks {directive}: {csp}");
            }
            assert!(csp.contains("default-src 'self'"), "{key}: {csp}");
        }
    }

    /// The updater configuration (WP13a): HTTPS endpoint only, a public key, signed update
    /// artifacts, a signature bound to the announced version, a passive (never silent) Windows
    /// installer, and no capability that would hand the updater plugin's commands to the webview.
    #[test]
    fn the_updater_is_configured_safely() {
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).expect("tauri.conf.json");
        assert_eq!(conf["bundle"]["createUpdaterArtifacts"], true);
        let updater = &conf["plugins"]["updater"];
        let endpoints = updater["endpoints"].as_array().expect("endpoints");
        assert_eq!(endpoints.len(), 1);
        for endpoint in endpoints {
            let url = endpoint.as_str().expect("endpoint text");
            assert!(url.starts_with("https://"), "{url}");
        }
        assert_eq!(
            endpoints[0],
            "https://github.com/reallovedone/portolano/releases/latest/download/latest.json"
        );
        assert!(!updater["pubkey"].as_str().expect("pubkey").is_empty());
        assert_eq!(updater["requireSignedVersion"], true);
        assert_eq!(updater["windows"]["installMode"], "passive");
        for key in [
            "dangerousInsecureTransportProtocol",
            "dangerousAcceptInvalidCerts",
            "dangerousAcceptInvalidHostnames",
            "allowDowngrades",
        ] {
            assert!(updater.get(key).is_none(), "{key} must not be set");
        }
        let capabilities = include_str!("../capabilities/main.json");
        assert!(
            !capabilities.contains("updater:") && !capabilities.contains("opener:"),
            "the webview must not receive the updater or opener commands"
        );
    }

    /// Every command of §4.3 must be registered in the single `generate_handler!` list.
    #[test]
    fn all_contract_commands_are_registered() {
        const EXPECTED: &[&str] = &[
            "doc_get",
            "doc_upsert_node",
            "doc_delete_node",
            "doc_move_node",
            "node_reorder",
            "node_sort_by_name",
            "vault_status",
            "vault_create",
            "vault_unlock",
            "vault_change_password",
            "vault_lock",
            "vault_list",
            "vault_upsert",
            "vault_delete",
            "vault_reveal_secret",
            "vault_get_auto_lock",
            "vault_set_auto_lock",
            "vault_quick_unlock_info",
            "vault_set_quick_unlock",
            "vault_quick_unlock",
            "term_open",
            "term_write",
            "term_ack",
            "term_resize",
            "ssh_host_key_decision",
            "known_hosts_list",
            "known_hosts_remove",
            "fb_open",
            "fb_pointer",
            "fb_key",
            "fb_resize",
            "fb_set_visible",
            "fb_cert_decision",
            "fb_unencrypted_decision",
            "fb_forget_certificate",
            "fb_clipboard_save",
            "fb_clipboard_cancel",
            "web_open",
            "web_set_bounds",
            "web_navigate",
            "session_close",
            "session_credential",
            "session_credential_cancel",
            "import_preview",
            "import_apply",
            "export_document",
            "read_private_key_file",
            "appearance_get",
            "appearance_set",
            "history_record",
            "history_list",
            "update_settings",
            "update_set_auto_check",
            "update_set_include_prereleases",
            "update_check",
            "update_skip",
            "update_install",
            "whats_new",
            "release_notes",
            "update_open_release_page",
            "update_open_changelog",
            "quit_reply",
            "identity_get",
            "identity_create",
            "identity_export",
            "identity_import",
            "share_publish",
            "share_republish",
            "share_publish_now",
            "share_resolve",
            "share_preview",
            "share_subscribe",
            "share_sync",
            "share_unsubscribe",
            "share_removed_save",
            "share_removed_discard",
            "share_set_credential",
            "share_confirm_targets",
        ];
        let source = include_str!("lib.rs");
        let handler = source
            .split("generate_handler![")
            .nth(1)
            .and_then(|rest| rest.split(']').next())
            .expect("generate_handler list");
        for name in EXPECTED {
            let needle = format!("::{name},");
            assert!(
                handler.contains(&needle),
                "command {name} is not registered"
            );
        }
    }
}
