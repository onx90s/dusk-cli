//! `/share` (upstream `session-share.ts`): upload the branch JSONL to Radius when the `radius`
//! provider has a credential, otherwise publish the HTML export as a secret gist with `gh`.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use pi_ai::auth::AuthOverrides;
use pi_tui::terminal_image::hyperlink;
use tokio_util::sync::CancellationToken;

use super::components::bordered_loader::BorderedLoader;
use super::mode::InteractiveMode;
use crate::export::SessionSnapshot;
use crate::export::share::{
    DEFAULT_RADIUS_GATEWAY, ShareOutcome, SystemCommandRunner, check_gh_auth, create_gist, shared_session_jsonl,
    upload_radius_artifact,
};
use crate::settings::schema::SessionShareDestination;

/// Removes the temp directory of the share files when dropped.
struct ShareDir(PathBuf);

impl Drop for ShareDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl InteractiveMode {
    /// `/share` to the `sessionShareDestination`: with `auto`, Radius when signed in, else a secret
    /// GitHub gist of the HTML export.
    pub(super) fn handle_share_command(&self) {
        let session = self.session();
        let mut snapshot = {
            let manager = session.session_manager();
            let Some(file) = manager.session_file() else {
                return self.show_error("Failed to export session: Cannot export in-memory session");
            };
            if !file.exists() {
                return self.show_error("Failed to export session: Nothing to export yet - start a conversation first");
            }
            SessionSnapshot::from_manager(&manager)
        };
        let destination = self.settings().session_share_destination();
        self.spawn(move |mode| async move {
            if destination != SessionShareDestination::Gist {
                if let Some(token) = mode.radius_share_token().await {
                    let body = shared_session_jsonl(&snapshot, &session.system_prompt(), &session.export_tools());
                    return mode.share_via_radius(body.into_bytes(), token).await;
                }
                if destination == SessionShareDestination::Radius {
                    return mode.show_error("Radius authentication is not configured. Run '/login radius' first.");
                }
            }
            if let Err(error) = check_gh_auth(&SystemCommandRunner).await {
                return mode.show_error(&error.to_string());
            }
            let dir = ShareDir(std::env::temp_dir().join(format!("dusk-share-{}", crate::session::ids::uuid_v4())));
            if let Err(error) = crate::agent_session::output_file::create_private_dir(&dir.0) {
                return mode.show_error(&format!("Failed to export session: {error}"));
            }
            let html = dir.0.join("session.html");
            let theme_name = crate::theme::current_theme_name();
            snapshot.entries = snapshot.branch().into_iter().cloned().collect();
            if let Err(error) =
                session.export_snapshot_to_html(snapshot, Some(&html.to_string_lossy()), theme_name.as_deref())
            {
                return mode.show_error(&format!("Failed to export session: {error}"));
            }
            mode.share_via_gist(&html).await;
            drop(dir);
        });
    }

    /// The `radius` provider's token, valid for five more minutes, when the provider exists.
    async fn radius_share_token(&self) -> Option<String> {
        let runtime = self.session().model_runtime().clone();
        if !runtime.registry().has_provider("radius") {
            return None;
        }
        let overrides = AuthOverrides { min_oauth_validity_ms: Some(5 * 60_000), ..Default::default() };
        let resolve = async move { runtime.resolver().resolve("radius", &overrides).await.ok().flatten() };
        tokio::spawn(resolve).await.ok().flatten().and_then(|resolved| resolved.auth.api_key)
    }

    /// A loader in the editor slot; aborting it restores the editor and reports the cancel.
    fn show_share_loader(&self, message: &str) -> (Rc<RefCell<BorderedLoader>>, CancellationToken) {
        let loader = Rc::new(RefCell::new(BorderedLoader::new(&self.tui(), message, true)));
        let cancel = loader.borrow().signal();
        let weak = self.weak.clone();
        loader.borrow_mut().set_on_abort(Some(Box::new(move || {
            if let Some(mode) = weak.upgrade() {
                mode.selector.restore_editor();
                mode.show_status("Share cancelled");
            }
        })));
        self.show_in_editor_slot(loader.clone(), loader.clone());
        (loader, cancel)
    }

    async fn share_via_radius(&self, body: Vec<u8>, token: String) {
        let (loader, cancel) = self.show_share_loader("Uploading to Radius...");
        let client = pi_ai::http::shared_client();
        let result = tokio::select! {
            result = upload_radius_artifact(&client, DEFAULT_RADIUS_GATEWAY, &token, body) => result,
            () = cancel.cancelled() => return,
        };
        loader.borrow_mut().dispose();
        self.selector.restore_editor();
        match result {
            Ok(url) => self.show_status(&format!("Share URL: {}", hyperlink(&url, &url))),
            Err(error) => self.show_error(&error.to_string()),
        }
    }

    async fn share_via_gist(&self, html: &std::path::Path) {
        let (loader, cancel) = self.show_share_loader("Creating gist...");
        let result = tokio::select! {
            result = create_gist(&SystemCommandRunner, html) => result,
            () = cancel.cancelled() => return,
        };
        loader.borrow_mut().dispose();
        self.selector.restore_editor();
        match result {
            Ok(ShareOutcome::Gist { gist_url, preview_url }) => {
                let preview = hyperlink(&preview_url, &preview_url);
                self.show_status(&format!("Share URL: {preview}\nGist: {}", hyperlink(&gist_url, &gist_url)));
            }
            Ok(ShareOutcome::Radius { url }) => self.show_status(&format!("Share URL: {}", hyperlink(&url, &url))),
            Err(error) => self.show_error(&error.to_string()),
        }
    }
}
