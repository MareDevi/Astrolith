//! One language server per project generation and server identity.
//!
//! Build documents share the process their server id owns (for example `.ts`,
//! `.tsx`, `.js`, and `.jsx` share `typescript`). Open Build tabs stay open on
//! their server until the tab closes, the project closes, or the user leaves
//! Build mode, keeping cross-tab diagnostics authoritative across every open
//! Build document.
//!
//! The registry owns the client, its event loop and the one-retry policy. A
//! session only keeps the handle and document URI it was attached with, which
//! keeps providers scoped to one file.

use super::*;
use crate::editor::{
    lsp::{
        DocumentSymbolEntry, ProviderSupport, ReferenceEntry, RenamePreparation, SHUTDOWN_GRACE,
        extract_workspace_edits, fallback_rename_preparation, path_from_uri,
        release_after_shutdown, request_document_symbols, request_formatting,
        request_prepare_rename, request_references, request_rename,
    },
    session::LspStatus,
};
use astrolith_lsp::{Client as LspClient, ClientHandle, Event as LspEvent, LanguageId};
use gpui_kit::base::input::DiagnosticSeverity;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    future::Future,
    pin::Pin,
    time::Duration,
};

/// Delay before the single restart a failed server earns.
pub(super) const LSP_RESTART_DELAY_MS: u64 = 500;

/// Stable server process identity (from [`LanguageId::server_id`]).
type ServerId = &'static str;

/// Distinguishes a missing executable (installable) from a real spawn/start failure.
enum LspStartError {
    NotFound(String),
    Failed(String),
}

/// A test seam for the process the registry would otherwise discover.
#[cfg(test)]
pub(super) type LspStartHook = dyn Fn(PathBuf, LanguageId) -> Pin<Box<dyn Future<Output = Result<LspClient, String>> + Send>>
    + Send
    + Sync;

/// One diagnostic entry across any open Build tab of the workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WorkspaceDiagnostic {
    pub path: PathBuf,
    pub relative_path: String,
    pub severity: DiagnosticSeverity,
    pub message: String,
    pub source: Option<String>,
    pub code: Option<String>,
    pub line: usize,
    pub column: usize,
}

#[cfg_attr(not(test), allow(dead_code))]
fn severity_rank(severity: DiagnosticSeverity) -> u8 {
    match severity {
        DiagnosticSeverity::Error => 0,
        DiagnosticSeverity::Warning => 1,
        DiagnosticSeverity::Info => 2,
        DiagnosticSeverity::Hint => 3,
    }
}

/// One running server for one server identity of the open project.
pub(super) struct LspRuntime {
    /// Keeps the process and protocol loop alive for as long as the runtime.
    client: LspClient,
    handle: ClientHandle,
    /// What the handshake advertised; empty until `Ready` arrives.
    support: ProviderSupport,
    /// Whether the handshake already landed.
    ready: bool,
    /// Documents this server has open, by canonical document URI.
    open: BTreeMap<lsp_types::Uri, PathBuf>,
    /// The project generation the process was started for.
    generation: u64,
    /// Whether this run's failure was already surfaced, so the exit that
    /// follows a handshake error does not overwrite its cause.
    failure_seen: bool,
}

/// Every server of the open project, keyed by the server identity it serves.
#[derive(Default)]
pub(super) struct LspRegistry {
    runtimes: HashMap<ServerId, LspRuntime>,
    /// Event loops, one per running server; dropping one stops its routing.
    events: HashMap<ServerId, Task<()>>,
    /// In-flight discovery/start per server id, so one server starts once.
    starts: HashMap<ServerId, Task<()>>,
    /// In-flight managed installation per server id, so clicking Install twice
    /// never spawns duplicate package-manager installs.
    installs: HashMap<ServerId, Task<()>>,
    /// Pending single restart per failed server id.
    restarts: HashMap<ServerId, Task<()>>,
    /// Server and document whose discovery failed, so one Build attachment
    /// searches once and a different attachment may try again.
    unavailable: HashMap<ServerId, PathBuf>,
    /// Server and document that already spent their single restart.
    retried: HashMap<ServerId, PathBuf>,
    /// Authoritative cross-tab diagnostics index, keyed by canonical path.
    diagnostics: BTreeMap<PathBuf, Vec<WorkspaceDiagnostic>>,
    /// In-flight formatting task for the active document.
    format_task: Option<Task<()>>,
}

/// One open Build document that can attach to a language server.
struct LspTarget {
    path: PathBuf,
    session: Entity<DocumentSession>,
    language: LanguageId,
    server_id: ServerId,
    uri: lsp_types::Uri,
}

#[cfg_attr(not(test), allow(dead_code))]
fn spawn_lsp_query<R: Send + 'static>(
    cx: &App,
    future: impl Future<Output = Result<R, String>> + Send + 'static,
) -> Task<Result<R, String>> {
    let task = runtime::spawn(cx, future);
    cx.background_spawn(async move { task.await.and_then(|result| result) })
}

impl ProjectWorkspace {
    fn lsp_target_for(
        &self,
        root: &Path,
        path: &Path,
        session: &Entity<DocumentSession>,
        cx: &App,
    ) -> Option<LspTarget> {
        let canonical = {
            let session = session.read(cx);
            if !session.is_source_view() {
                return None;
            }
            session.canonical_source().to_owned()
        };
        let document = root.join(canonical);
        let language = LanguageId::from_path(&document)?;
        let server_id = language.server_id()?;
        let uri = crate::editor::lsp::uri_for(&document)?;
        Some(LspTarget {
            path: path.to_path_buf(),
            session: session.clone(),
            language,
            server_id,
            uri,
        })
    }

    /// The active document's path, language, server id and URI, when Build shows it.
    fn lsp_target(&self, cx: &App) -> Option<LspTarget> {
        if !self.source_view {
            return None;
        }
        let root = self.project_root()?;
        let path = self.active.clone()?;
        let session = self.sessions.get(&path)?;
        self.lsp_target_for(&root, &path, session, cx)
    }

    /// Synchronize project language servers with all open Build documents.
    ///
    /// Idempotent: open Build tabs remain attached and open on their shared
    /// server across tab switches, until closed, leaving Build mode, or
    /// switching projects.
    pub(super) fn sync_lsp(&mut self, cx: &mut Context<Self>) {
        if !self.source_view {
            self.lsp.unavailable.clear();
            self.lsp.retried.clear();
            self.lsp.format_task = None;
            let attached: Vec<(PathBuf, Entity<DocumentSession>)> = self
                .sessions
                .iter()
                .filter(|(_, session)| session.read(cx).lsp_attachment().is_some())
                .map(|(path, session)| (path.clone(), session.clone()))
                .collect();
            for (path, session) in attached {
                self.detach_lsp_document(&path, session, cx);
            }
            self.lsp.diagnostics.clear();
            return;
        }

        let target = self.lsp_target(cx);

        // A failed discovery or a spent restart belongs to one Build
        // attachment of one document; a different attachment starts fresh.
        match target.as_ref() {
            Some(target) => {
                let stale: Vec<ServerId> = self
                    .lsp
                    .unavailable
                    .keys()
                    .chain(self.lsp.retried.keys())
                    .copied()
                    .filter(|server_id| {
                        *server_id != target.server_id
                            || self
                                .lsp
                                .unavailable
                                .get(server_id)
                                .is_some_and(|document| *document != target.path)
                            || self
                                .lsp
                                .retried
                                .get(server_id)
                                .is_some_and(|document| *document != target.path)
                    })
                    .collect();
                for server_id in stale {
                    self.lsp.unavailable.remove(server_id);
                    self.lsp.retried.remove(server_id);
                }
            }
            None => {
                self.lsp.unavailable.clear();
                self.lsp.retried.clear();
            }
        }

        let Some(root) = self.project_root() else {
            return;
        };

        // Detach only sessions whose Build target disappeared or changed URI
        // (for example after rename or returning a tab to Writing mode).
        let open_targets: BTreeMap<PathBuf, LspTarget> = self
            .sessions
            .iter()
            .filter_map(|(path, session)| {
                self.lsp_target_for(&root, path, session, cx)
                    .map(|target| (path.clone(), target))
            })
            .collect();

        let attached: Vec<(PathBuf, Entity<DocumentSession>)> = self
            .sessions
            .iter()
            .filter(|(_, session)| session.read(cx).lsp_attachment().is_some())
            .map(|(path, session)| (path.clone(), session.clone()))
            .collect();
        for (path, session) in attached {
            let keep = open_targets.get(&path).is_some_and(|tab| {
                session.read(cx).lsp_attachment().is_some_and(|attachment| {
                    attachment.uri.as_str() == tab.uri.as_str()
                        && attachment.language == tab.language
                })
            });
            if !keep {
                self.detach_lsp_document(&path, session, cx);
            }
        }

        // Release any stale-generation runtime before attaching tabs.
        let stale_servers: Vec<ServerId> = self
            .lsp
            .runtimes
            .iter()
            .filter(|(_, runtime)| runtime.generation != self.generation)
            .map(|(server_id, _)| *server_id)
            .collect();
        for server_id in stale_servers {
            self.release_lsp_server(server_id, cx);
            self.detach_lsp_server_sessions(server_id, cx);
            self.lsp.retried.remove(server_id);
        }

        // Ensure every open Build tab whose server is already running is open
        // and attached on that shared process.
        for tab in open_targets.values() {
            if self.lsp.runtimes.contains_key(tab.server_id) {
                self.open_lsp_document(tab, cx);
            }
        }

        let Some(target) = target else {
            return;
        };

        if self.lsp.runtimes.contains_key(target.server_id) {
            return;
        }

        if self.lsp.installs.contains_key(target.server_id) {
            target.session.update(cx, |session, cx| {
                session.note_lsp_status(LspStatus::Installing, cx)
            });
            return;
        }

        if self.lsp.starts.contains_key(target.server_id) {
            target.session.update(cx, |session, cx| {
                session.note_lsp_status(LspStatus::Starting, cx)
            });
            return;
        }
        if self.lsp.unavailable.get(target.server_id) == Some(&target.path) {
            return;
        }
        self.start_lsp_runtime(&target, root, cx);
    }

    /// Open one document on its server's running runtime, idempotently.
    fn open_lsp_document(&mut self, target: &LspTarget, cx: &mut Context<Self>) {
        let Some(runtime) = self.lsp.runtimes.get_mut(target.server_id) else {
            return;
        };
        let already_open = runtime.open.contains_key(&target.uri);
        let already_attached = target.session.read(cx).lsp_attachment().is_some_and(|a| {
            a.uri.as_str() == target.uri.as_str() && a.language == target.language
        });
        if already_open && already_attached {
            return;
        }
        let handle = runtime.handle.clone();
        let support = runtime.support.clone();
        let ready = runtime.ready;
        if !already_open {
            runtime.open.insert(target.uri.clone(), target.path.clone());
            let text = target.session.read(cx).buffer.current_text().to_owned();
            handle.open(target.uri.clone(), target.language, text);
        }
        let uri = target.uri.clone();
        let language = target.language;
        target.session.update(cx, |session, cx| {
            session.attach_lsp(handle, uri, language, support, ready, cx)
        });
    }

    /// Detach one document, clear its workspace diagnostics, and close it on the server.
    pub(super) fn detach_lsp_document(
        &mut self,
        path: &Path,
        session: Entity<DocumentSession>,
        cx: &mut Context<Self>,
    ) {
        let removed_diagnostics = self.lsp.diagnostics.remove(path).is_some();
        let Some(attachment) = session.update(cx, |session, cx| session.detach_lsp(cx)) else {
            if removed_diagnostics {
                cx.notify();
            }
            return;
        };
        if let Some(server_id) = attachment.language.server_id() {
            let closed = self
                .lsp
                .runtimes
                .get_mut(server_id)
                .is_some_and(|runtime| runtime.open.remove(&attachment.uri).is_some());
            if closed {
                attachment.handle.close(attachment.uri);
            }
            let failed = self
                .lsp
                .runtimes
                .get(server_id)
                .is_some_and(|runtime| runtime.open.is_empty() && runtime.failure_seen);
            if failed {
                // A dead server with no documents is replaced by the next
                // attachment's own start, which keeps the retry per attachment.
                self.release_lsp_server(server_id, cx);
            }
        }
        if removed_diagnostics {
            cx.notify();
        }
    }

    /// Start the server for `target.server_id`; one in-flight start per server id.
    fn start_lsp_runtime(&mut self, target: &LspTarget, root: PathBuf, cx: &mut Context<Self>) {
        let server_id = target.server_id;
        let language = target.language;
        let document = target.path.clone();
        let generation = self.generation;
        target.session.update(cx, |session, cx| {
            session.note_lsp_status(LspStatus::Starting, cx)
        });
        let starter = self.lsp_starter(root, language);
        let task = cx.spawn(async move |this, cx| {
            let started = runtime::spawn(cx, starter)
                .await
                .unwrap_or_else(|error| Err(LspStartError::Failed(error)));
            let _ = this.update(cx, |project, cx| {
                project.finish_lsp_start(server_id, language, document, generation, started, cx)
            });
        });
        self.lsp.starts.insert(server_id, task);
    }

    /// The discovery/start future, or the test seam that replaces it.
    fn lsp_starter(
        &self,
        root: PathBuf,
        language: LanguageId,
    ) -> Pin<Box<dyn Future<Output = Result<LspClient, LspStartError>> + Send>> {
        #[cfg(test)]
        if let Some(hook) = self.lsp_start_hook.clone() {
            let future = hook(root, language);
            return Box::pin(async move { future.await.map_err(LspStartError::Failed) });
        }
        Box::pin(async move {
            let spec = match astrolith_lsp::discover(&root, language) {
                Ok(spec) => spec,
                Err(error @ astrolith_lsp::DiscoveryError::NotFound { .. }) => {
                    return Err(LspStartError::NotFound(error.to_string()));
                }
                Err(error) => return Err(LspStartError::Failed(error.to_string())),
            };
            LspClient::spawn_process(spec.into())
                .await
                .map_err(|error| LspStartError::Failed(error.to_string()))
        })
    }

    /// Adopt a freshly started client, or surface the start failure once.
    fn finish_lsp_start(
        &mut self,
        server_id: ServerId,
        language: LanguageId,
        document: PathBuf,
        generation: u64,
        result: Result<LspClient, LspStartError>,
        cx: &mut Context<Self>,
    ) {
        self.lsp.starts.remove(server_id);
        if generation != self.generation {
            return;
        }
        match result {
            Ok(mut client) => {
                let handle = client.handle();
                let mut events = client.take_events();
                self.lsp.runtimes.insert(
                    server_id,
                    LspRuntime {
                        client,
                        handle,
                        support: ProviderSupport::default(),
                        ready: false,
                        open: BTreeMap::new(),
                        generation,
                        failure_seen: false,
                    },
                );
                self.lsp.unavailable.remove(server_id);
                let task = cx.spawn(async move |this, cx| {
                    while let Some(event) = events.recv().await {
                        let routed = this.update(cx, |project, cx| {
                            project.route_lsp_event(server_id, event, cx)
                        });
                        if routed.is_err() {
                            break;
                        }
                    }
                });
                self.lsp.events.insert(server_id, task);
            }
            Err(LspStartError::NotFound(error)) => {
                self.lsp.unavailable.insert(server_id, document.clone());
                tracing::info!(
                    server = server_id,
                    language = language.as_str(),
                    document = %document.display(),
                    %error,
                    "language server not installed for this document"
                );
                if let Some(session) = self.sessions.get(&document).cloned() {
                    session.update(cx, |session, cx| session.note_lsp_unavailable(error, cx));
                }
            }
            Err(LspStartError::Failed(error)) => {
                self.lsp.unavailable.insert(server_id, document.clone());
                tracing::info!(
                    server = server_id,
                    language = language.as_str(),
                    document = %document.display(),
                    %error,
                    "language server unavailable for this document"
                );
                if let Some(session) = self.sessions.get(&document).cloned() {
                    session.update(cx, |session, cx| {
                        session.report_lsp_failure(LspStatus::Failed(error), false, cx)
                    });
                }
            }
        }
        self.sync_lsp(cx);
    }

    /// Route one event from a server to the open Build document it names.
    fn route_lsp_event(&mut self, server_id: ServerId, event: LspEvent, cx: &mut Context<Self>) {
        match event {
            LspEvent::Diagnostics {
                uri,
                version,
                diagnostics,
            } => {
                let path = self
                    .lsp
                    .runtimes
                    .get(server_id)
                    .and_then(|runtime| runtime.open.get(&uri).cloned());
                let Some(path) = path else {
                    tracing::debug!(
                        document = %uri.as_str(),
                        "dropping diagnostics for a document this project does not have open"
                    );
                    return;
                };
                let Some(session) = self.sessions.get(&path).cloned() else {
                    return;
                };
                let accepted = session.update(cx, |session, cx| {
                    session.apply_lsp_diagnostics(uri, version, diagnostics.clone(), cx)
                });
                if accepted {
                    self.record_workspace_diagnostics(&path, &session, &diagnostics, cx);
                    cx.notify();
                }
            }
            LspEvent::Ready(capabilities) => {
                let support = ProviderSupport::from_capabilities(&capabilities);
                let open = {
                    let Some(runtime) = self.lsp.runtimes.get_mut(server_id) else {
                        return;
                    };
                    runtime.support = support.clone();
                    runtime.ready = true;
                    runtime
                        .open
                        .iter()
                        .map(|(uri, path)| (uri.clone(), path.clone()))
                        .collect::<Vec<_>>()
                };
                for (uri, path) in open {
                    let Some(session) = self.sessions.get(&path).cloned() else {
                        continue;
                    };
                    let support = support.clone();
                    session.update(cx, |session, cx| {
                        if session
                            .lsp_attachment()
                            .is_some_and(|attachment| attachment.uri.as_str() == uri.as_str())
                        {
                            session.lsp_ready(support, cx);
                        }
                    });
                }
                cx.notify();
            }
            LspEvent::Log { level, message } => match level {
                astrolith_lsp::client::LogLevel::Error => {
                    tracing::error!(server = server_id, %message, "language server")
                }
                astrolith_lsp::client::LogLevel::Warning => {
                    tracing::warn!(server = server_id, %message, "language server")
                }
                _ => tracing::info!(server = server_id, %message, "language server"),
            },
            LspEvent::Failed(error) => {
                tracing::warn!(%error, server = server_id, "language server failed");
                self.lsp_failed(server_id, LspStatus::Failed(error), cx);
            }
            LspEvent::Exited(code) => {
                tracing::info!(?code, server = server_id, "language server exited");
                self.lsp_failed(server_id, LspStatus::Exited(code), cx);
            }
        }
    }

    fn record_workspace_diagnostics(
        &mut self,
        path: &Path,
        session: &Entity<DocumentSession>,
        diagnostics: &[lsp_types::Diagnostic],
        cx: &App,
    ) {
        if diagnostics.is_empty() {
            self.lsp.diagnostics.remove(path);
            return;
        }
        let relative_path = self
            .project_root()
            .and_then(|root| path.strip_prefix(&root).ok().map(Path::to_path_buf))
            .map(|relative| relative.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|| path.display().to_string());
        let text = session.read(cx).buffer.current_text();
        let entries: Vec<WorkspaceDiagnostic> = diagnostics
            .iter()
            .map(|diagnostic| {
                let start = astrolith_lsp::utf16_position_to_char(text, diagnostic.range.start);
                let severity = diagnostic
                    .severity
                    .map(DiagnosticSeverity::from)
                    .unwrap_or(DiagnosticSeverity::Info);
                let code = diagnostic.code.as_ref().map(|code| match code {
                    lsp_types::NumberOrString::Number(number) => number.to_string(),
                    lsp_types::NumberOrString::String(text) => text.clone(),
                });
                WorkspaceDiagnostic {
                    path: path.to_path_buf(),
                    relative_path: relative_path.clone(),
                    severity,
                    message: diagnostic.message.clone(),
                    source: diagnostic.source.clone(),
                    code,
                    line: start.line as usize + 1,
                    column: start.character as usize + 1,
                }
            })
            .collect();
        self.lsp.diagnostics.insert(path.to_path_buf(), entries);
    }

    /// Surface a server failure and arm the one restart that run earned.
    fn lsp_failed(&mut self, server_id: ServerId, status: LspStatus, cx: &mut Context<Self>) {
        let target = self.lsp_target(cx);
        let wants_server = target
            .as_ref()
            .is_some_and(|target| target.server_id == server_id);
        let (retry, documents) = {
            let Some(runtime) = self.lsp.runtimes.get_mut(server_id) else {
                return;
            };
            if runtime.failure_seen {
                // `Failed` is followed by `Exited` for the same dead server; the
                // first event is the cause and the one that owns the retry.
                return;
            }
            runtime.failure_seen = true;
            runtime.ready = false;
            (
                wants_server,
                runtime.open.values().cloned().collect::<Vec<_>>(),
            )
        };
        // One restart per Build attachment of one document, even though the
        // replacement server is a new runtime.
        let retry = retry
            && target
                .as_ref()
                .is_some_and(|target| self.lsp.retried.get(server_id) != Some(&target.path));
        if retry && let Some(target) = target.as_ref() {
            self.lsp.retried.insert(server_id, target.path.clone());
        }
        for path in documents {
            let Some(session) = self.sessions.get(&path).cloned() else {
                continue;
            };
            session.update(cx, |session, cx| {
                session.report_lsp_failure(status.clone(), retry, cx)
            });
        }
        if retry {
            self.arm_lsp_restart(server_id, cx);
        }
    }

    /// Replace a failed server once, after the existing short delay.
    fn arm_lsp_restart(&mut self, server_id: ServerId, cx: &mut Context<Self>) {
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(LSP_RESTART_DELAY_MS))
                .await;
            let _ = this.update(cx, |project, cx| {
                project.lsp.restarts.remove(server_id);
                project.release_lsp_server(server_id, cx);
                project.detach_lsp_server_sessions(server_id, cx);
                project.sync_lsp(cx);
                cx.notify();
            });
        });
        self.lsp.restarts.insert(server_id, task);
    }

    /// Drop every session attachment bound to `server_id` and clear their diagnostics.
    fn detach_lsp_server_sessions(&mut self, server_id: ServerId, cx: &mut Context<Self>) {
        let sessions: Vec<_> = self
            .sessions
            .iter()
            .filter(|(_, session)| {
                session
                    .read(cx)
                    .lsp_attachment()
                    .and_then(|attachment| attachment.language.server_id())
                    == Some(server_id)
            })
            .map(|(path, session)| (path.clone(), session.clone()))
            .collect();
        for (path, session) in sessions {
            self.lsp.diagnostics.remove(&path);
            session.update(cx, |session, cx| session.detach_lsp(cx));
        }
    }

    /// Give one server a bounded, graceful exit.
    fn release_lsp_server(&mut self, server_id: ServerId, cx: &mut Context<Self>) {
        self.lsp.starts.remove(server_id);
        self.lsp.unavailable.remove(server_id);
        self.lsp.events.remove(server_id);
        if let Some(runtime) = self.lsp.runtimes.remove(server_id) {
            release_after_shutdown(
                &runtime.handle,
                runtime.client,
                cx.background_executor().clone(),
                SHUTDOWN_GRACE,
            )
            .detach();
        }
    }

    /// Stop every project server once, gracefully, and clear the registry.
    ///
    /// Project switch and quit both land here; the second call is a no-op, so
    /// the bounded grace path runs exactly once per process.
    pub(crate) fn shutdown_lsp(&mut self, cx: &mut Context<Self>) {
        self.lsp.starts.clear();
        self.lsp.installs.clear();
        self.lsp.restarts.clear();
        self.lsp.events.clear();
        self.lsp.unavailable.clear();
        self.lsp.retried.clear();
        self.lsp.diagnostics.clear();
        self.lsp.format_task = None;
        let runtimes = std::mem::take(&mut self.lsp.runtimes);
        let server_ids: HashSet<ServerId> = runtimes.keys().copied().collect();
        for server_id in server_ids {
            self.detach_lsp_server_sessions(server_id, cx);
        }
        for (_, runtime) in runtimes {
            release_after_shutdown(
                &runtime.handle,
                runtime.client,
                cx.background_executor().clone(),
                SHUTDOWN_GRACE,
            )
            .detach();
        }
    }

    /// All live diagnostics across open Build tabs, sorted by path, severity
    /// (Error -> Warning -> Info -> Hint), then line and column.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn workspace_diagnostics(&self) -> Vec<WorkspaceDiagnostic> {
        let mut all: Vec<WorkspaceDiagnostic> = self
            .lsp
            .diagnostics
            .values()
            .flat_map(|entries| entries.iter().cloned())
            .collect();
        all.sort_by(|a, b| {
            a.path
                .cmp(&b.path)
                .then_with(|| severity_rank(a.severity).cmp(&severity_rank(b.severity)))
                .then_with(|| a.line.cmp(&b.line))
                .then_with(|| a.column.cmp(&b.column))
                .then_with(|| a.message.cmp(&b.message))
        });
        all
    }

    /// Total `(errors, warnings)` across all open Build tabs.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn diagnostic_counts(&self) -> (usize, usize) {
        let mut errors = 0usize;
        let mut warnings = 0usize;
        for entry in self.lsp.diagnostics.values().flatten() {
            match entry.severity {
                DiagnosticSeverity::Error => errors += 1,
                DiagnosticSeverity::Warning => warnings += 1,
                DiagnosticSeverity::Info | DiagnosticSeverity::Hint => {}
            }
        }
        (errors, warnings)
    }

    /// Live language-server status and server id for the active Build tab.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn active_lsp_status(&self, cx: &App) -> (LspStatus, Option<&'static str>) {
        if !self.source_view {
            return (LspStatus::Inactive, None);
        }
        let Some(path) = self.active.as_ref() else {
            return (LspStatus::Inactive, None);
        };
        let Some(session) = self.sessions.get(path) else {
            return (LspStatus::Inactive, None);
        };
        let session = session.read(cx);
        let server_id = session
            .lsp_attachment()
            .and_then(|attachment| attachment.language.server_id())
            .or_else(|| {
                self.project_root()
                    .map(|root| root.join(session.canonical_source()))
                    .and_then(|doc| LanguageId::from_path(&doc))
                    .and_then(LanguageId::server_id)
            });
        (session.lsp_status().clone(), server_id)
    }

    /// Restart the active Build document's language server from a clean slate.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn restart_active_lsp(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.lsp_target(cx) else {
            return;
        };
        let server_id = target.server_id;
        if self.lsp.installs.contains_key(server_id) {
            return;
        }
        self.lsp.restarts.remove(server_id);
        self.release_lsp_server(server_id, cx);
        self.detach_lsp_server_sessions(server_id, cx);
        self.lsp.unavailable.remove(server_id);
        self.lsp.retried.remove(server_id);
        self.sync_lsp(cx);
        cx.notify();
    }

    /// Whether the active Build document has a language with a managed server definition.
    pub(super) fn has_installable_lsp(&self, cx: &App) -> bool {
        self.lsp_target(cx)
            .is_some_and(|target| target.language.server().is_some())
    }

    /// Build an installation plan for the active Build document's language server.
    pub(crate) fn active_lsp_install_plan(
        &self,
        cx: &App,
    ) -> Option<Result<astrolith_lsp::InstallPlan, String>> {
        let target = self.lsp_target(cx)?;
        target.language.server()?;
        Some(
            astrolith_lsp::install_plan(target.language, self.project_root().as_deref())
                .map_err(|error| error.to_string()),
        )
    }

    /// Install the language server described by `plan` into XDG managed storage,
    /// then launch it immediately when installation finishes.
    pub(crate) fn install_active_lsp(
        &mut self,
        plan: astrolith_lsp::InstallPlan,
        cx: &mut Context<Self>,
    ) {
        let server_id = plan.server_id;
        if self.lsp.installs.contains_key(server_id) {
            return;
        }
        self.lsp.starts.remove(server_id);
        self.lsp.restarts.remove(server_id);
        self.set_lsp_server_status(server_id, LspStatus::Installing, cx);
        self.status = tr!("shell.ide.lsp_installing_status", server = server_id);
        cx.notify();

        let root = self.project_root();
        let generation = self.generation;
        let task = cx.spawn(async move |this, cx| {
            let result = runtime::spawn(cx, async move {
                astrolith_lsp::install_server(&plan, root.as_deref())
                    .await
                    .map_err(|error| error.to_string())
            })
            .await
            .unwrap_or_else(Err);
            let _ = this.update(cx, |project, cx| {
                project.finish_lsp_install(server_id, generation, result, cx);
            });
        });
        self.lsp.installs.insert(server_id, task);
    }

    fn finish_lsp_install(
        &mut self,
        server_id: ServerId,
        generation: u64,
        result: Result<PathBuf, String>,
        cx: &mut Context<Self>,
    ) {
        self.lsp.installs.remove(server_id);
        if generation != self.generation {
            return;
        }
        match result {
            Ok(_) => {
                self.lsp.unavailable.remove(server_id);
                self.lsp.retried.remove(server_id);
                self.status = tr!("shell.ide.lsp_installed_status", server = server_id);
                self.sync_lsp(cx);
            }
            Err(error) => {
                tracing::warn!(
                    server = server_id,
                    %error,
                    "managed language server install failed"
                );
                self.set_lsp_server_status(server_id, LspStatus::Unavailable(error.clone()), cx);
                self.status = tr!("shell.ide.lsp_install_failed", error = error);
            }
        }
        cx.notify();
    }

    fn set_lsp_server_status(
        &self,
        server_id: ServerId,
        status: LspStatus,
        cx: &mut Context<Self>,
    ) {
        let Some(root) = self.project_root() else {
            return;
        };
        let matching: Vec<Entity<DocumentSession>> = self
            .sessions
            .iter()
            .filter_map(|(path, session)| {
                self.lsp_target_for(&root, path, session, cx)
                    .filter(|target| target.server_id == server_id)
                    .map(|_| session.clone())
            })
            .collect();
        for session in matching {
            session.update(cx, |session, cx| {
                session.note_lsp_status(status.clone(), cx);
            });
        }
    }

    /// Format the active Build document through its attached language server.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn format_active_document(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.source_view {
            return;
        }
        let Some(path) = self.active.clone() else {
            return;
        };
        let Some(session) = self.sessions.get(&path).cloned() else {
            return;
        };
        let (handle, uri, tab_size, insert_spaces, revision) = {
            let session = session.read(cx);
            let Some(attachment) = session.lsp_attachment() else {
                self.status = "Language server is not active for this document.".to_owned();
                cx.notify();
                return;
            };
            if !attachment.support.formatting {
                self.status =
                    "The active language server does not support document formatting.".to_owned();
                cx.notify();
                return;
            }
            session.flush_lsp_changes();
            let (tab_size, insert_spaces) = session.source_indentation();
            (
                attachment.handle.clone(),
                attachment.uri.clone(),
                tab_size,
                insert_spaces,
                session.buffer.revision(),
            )
        };
        let generation = self.generation;
        self.lsp.format_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result =
                runtime::spawn(cx, request_formatting(handle, uri, tab_size, insert_spaces))
                    .await
                    .and_then(|result| result);
            let _ = this.update_in(cx, |project, window, cx| {
                project.lsp.format_task = None;
                if project.generation != generation {
                    return;
                }
                let Some(session) = project.sessions.get(&path).cloned() else {
                    return;
                };
                match result {
                    Ok(edits) => {
                        if session.read(cx).buffer.revision() != revision {
                            project.status =
                                "Formatting skipped because the document changed.".to_owned();
                            cx.notify();
                            return;
                        }
                        if edits.is_empty() {
                            return;
                        }
                        let changed = session.update(cx, |session, cx| {
                            session.apply_lsp_text_edits(&edits, window, cx)
                        });
                        if changed {
                            project.update_tab_state(&path, cx);
                            project.status = "Document formatted.".to_owned();
                            cx.notify();
                        }
                    }
                    Err(error) => {
                        project.status = format!("Formatting failed: {error}");
                        cx.notify();
                    }
                }
            });
        }));
    }

    /// Apply a multi-file [`lsp_types::WorkspaceEdit`] across open and unopened
    /// project files, returning the number of modified files.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn apply_workspace_edit(
        &mut self,
        edit: lsp_types::WorkspaceEdit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        let Some(root) = self.project_root() else {
            return 0;
        };
        let Some(project_id) = self.project_id.clone() else {
            return 0;
        };
        let edits_by_uri = extract_workspace_edits(&edit);
        let mut modified = 0usize;
        let mut opened_any = false;

        for (_, (uri, edits)) in edits_by_uri {
            if edits.is_empty() {
                continue;
            }
            let Some(raw_path) = path_from_uri(&uri) else {
                continue;
            };
            let Ok(canonical) = raw_path.canonicalize() else {
                continue;
            };
            if !canonical.starts_with(&root) {
                tracing::warn!(
                    path = %canonical.display(),
                    "skipping workspace edit outside the open project"
                );
                continue;
            }

            if let Some(session) = self.sessions.get(&canonical).cloned() {
                let changed = session.update(cx, |session, cx| {
                    session.apply_lsp_text_edits(&edits, window, cx)
                });
                if changed {
                    self.update_tab_state(&canonical, cx);
                    modified += 1;
                }
                continue;
            }

            if !self.is_editable_project_source(&canonical) {
                continue;
            }
            let Some(source_path) = relative_source(&root, &canonical) else {
                continue;
            };
            let Ok(actual) = contained_path(&root, Path::new(source_path.as_str())) else {
                continue;
            };
            if actual != canonical {
                continue;
            }
            let Ok(source) = read_bounded(&canonical, MAX_DOCUMENT_BYTES) else {
                continue;
            };
            if source.as_bytes().contains(&0)
                || astrolith_document::validate_document(&source).is_err()
            {
                continue;
            }
            let updated = crate::editor::lsp::apply_utf16_text_edits(&source, &edits);
            if updated == source {
                continue;
            }

            // Open unopened project files as dirty retained sessions when
            // within the workspace budget so undo and guarded save govern them.
            if self.sessions.len() + self.loads.len() < 32 {
                let identity =
                    DocumentIdentity::new(project_id.clone(), self.generation, source_path);
                let session = cx.new(|cx| DocumentSession::new(identity, source, window, cx));
                let modes = self.writing;
                let source_view = self.source_view;
                let copyedit = self.copyedit.clone();
                session.update(cx, |session, cx| {
                    session.set_writing_modes(modes, window, cx);
                    session.set_source_view(source_view, window, cx);
                    session.set_copyedit_config(copyedit, cx);
                });
                self.watch_session(canonical.clone(), session.clone(), window, cx);
                self.sessions.insert(canonical.clone(), session.clone());
                if !self.tab_order.contains(&canonical) {
                    self.tab_order.push(canonical.clone());
                }
                let changed = session.update(cx, |session, cx| {
                    session.apply_lsp_text_edits(&edits, window, cx)
                });
                if changed {
                    self.update_tab_state(&canonical, cx);
                    modified += 1;
                    opened_any = true;
                }
            } else {
                tracing::warn!(
                    path = %canonical.display(),
                    "skipping workspace edit for unopened file at the 32-document limit"
                );
            }
        }

        if opened_any {
            self.sync_tabs(cx);
            self.sync_lsp(cx);
        }
        if modified > 0 {
            cx.notify();
        }
        modified
    }

    /// Request `textDocument/documentSymbol` for the active Build document.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn request_active_document_symbols(
        &self,
        cx: &App,
    ) -> Option<Task<Result<Vec<DocumentSymbolEntry>, String>>> {
        if !self.source_view {
            return None;
        }
        let path = self.active.as_ref()?;
        let session = self.sessions.get(path)?.read(cx);
        let attachment = session.lsp_attachment()?;
        if !attachment.support.document_symbol {
            return None;
        }
        session.flush_lsp_changes();
        Some(spawn_lsp_query(
            cx,
            request_document_symbols(attachment.handle.clone(), attachment.uri.clone()),
        ))
    }

    /// Request `textDocument/references` at the active Build cursor.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn request_active_references(
        &self,
        cx: &App,
    ) -> Option<Task<Result<Vec<ReferenceEntry>, String>>> {
        if !self.source_view {
            return None;
        }
        let path = self.active.as_ref()?;
        let session = self.sessions.get(path)?.read(cx);
        let attachment = session.lsp_attachment()?;
        if !attachment.support.references {
            return None;
        }
        session.flush_lsp_changes();
        let editor = session.editor.read(cx);
        let text = editor.text().to_string();
        let offset = editor.cursor();
        Some(spawn_lsp_query(
            cx,
            request_references(
                attachment.handle.clone(),
                attachment.uri.clone(),
                text,
                offset,
            ),
        ))
    }

    /// Request `textDocument/prepareRename` (or a word-span fallback when the
    /// server supports rename without `prepareProvider`) at the active cursor.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn request_active_prepare_rename(
        &self,
        cx: &App,
    ) -> Option<Task<Result<Option<RenamePreparation>, String>>> {
        if !self.source_view {
            return None;
        }
        let path = self.active.as_ref()?;
        let session = self.sessions.get(path)?.read(cx);
        let attachment = session.lsp_attachment()?;
        if !attachment.support.rename {
            return None;
        }
        session.flush_lsp_changes();
        let editor = session.editor.read(cx);
        let text = editor.text().to_string();
        let offset = editor.cursor();
        if !attachment.support.prepare_rename {
            return Some(Task::ready(Ok(fallback_rename_preparation(&text, offset))));
        }
        Some(spawn_lsp_query(
            cx,
            request_prepare_rename(
                attachment.handle.clone(),
                attachment.uri.clone(),
                text,
                offset,
            ),
        ))
    }

    /// Request `textDocument/rename` at the active Build cursor.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn request_active_rename(
        &self,
        new_name: String,
        cx: &App,
    ) -> Option<Task<Result<Option<lsp_types::WorkspaceEdit>, String>>> {
        if !self.source_view {
            return None;
        }
        let path = self.active.as_ref()?;
        let session = self.sessions.get(path)?.read(cx);
        let attachment = session.lsp_attachment()?;
        if !attachment.support.rename {
            return None;
        }
        session.flush_lsp_changes();
        let editor = session.editor.read(cx);
        let text = editor.text().to_string();
        let offset = editor.cursor();
        Some(spawn_lsp_query(
            cx,
            request_rename(
                attachment.handle.clone(),
                attachment.uri.clone(),
                text,
                offset,
                new_name,
            ),
        ))
    }
}

#[cfg(test)]
impl ProjectWorkspace {
    /// Servers the registry currently owns.
    pub(super) fn lsp_runtime_count(&self) -> usize {
        self.lsp.runtimes.len()
    }

    /// Documents currently open on every server.
    pub(super) fn lsp_open_documents(&self) -> Vec<lsp_types::Uri> {
        self.lsp
            .runtimes
            .values()
            .flat_map(|runtime| runtime.open.keys().cloned())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{fixture, mount, open_project_and_wait, wait_for_session};
    use super::*;
    use crate::editor::session::LspStatus;
    use gpui_kit::base::Root;
    use gpui_kit::{TestAppContext, WindowHandle};
    use serde_json::{Value, json};
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::io::AsyncWriteExt;

    /// A scripted in-memory language server.
    ///
    /// It answers `initialize` and `shutdown` and records every frame the
    /// client sends, so didOpen/didClose ordering and the spawn count are
    /// observable without a real server on `PATH`.
    #[derive(Default)]
    struct FakeServer {
        frames: Arc<Mutex<Vec<Value>>>,
        spawns: Arc<AtomicUsize>,
        writers: Arc<Mutex<Vec<tokio::sync::mpsc::UnboundedSender<Value>>>>,
    }

    impl FakeServer {
        /// Publish from the server side, as a real server would.
        fn publish(&self, uri: &str, version: i32, message: &str) {
            self.publish_with_severity(uri, version, 1, message);
        }

        fn publish_with_severity(&self, uri: &str, version: i32, severity: u8, message: &str) {
            let writer = self
                .writers
                .lock()
                .expect("the writer list")
                .last()
                .expect("a connected server")
                .clone();
            let _ = writer.send(json!({
                "jsonrpc": "2.0",
                "method": "textDocument/publishDiagnostics",
                "params": {
                    "uri": uri,
                    "version": version,
                    "diagnostics": [{
                        "range": {
                            "start": {"line": 0, "character": 0},
                            "end": {"line": 0, "character": 1},
                        },
                        "severity": severity,
                        "message": message,
                    }],
                },
            }));
        }

        fn hook(self: &Arc<Self>) -> Arc<LspStartHook> {
            let fake = self.clone();
            Arc::new(move |root, _language| {
                let fake = fake.clone();
                Box::pin(async move {
                    fake.spawns.fetch_add(1, Ordering::SeqCst);
                    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
                    let (outgoing, incoming) = tokio::sync::mpsc::unbounded_channel();
                    fake.writers
                        .lock()
                        .expect("the writer list")
                        .push(outgoing.clone());
                    tokio::spawn(serve(
                        server_stream,
                        fake.frames.clone(),
                        incoming,
                        outgoing,
                    ));
                    let root_uri =
                        astrolith_lsp::uri_from_path(&root).map_err(|error| error.to_string())?;
                    astrolith_lsp::Client::connect(client_stream, root_uri)
                        .await
                        .map_err(|error| error.to_string())
                })
            })
        }

        fn methods(&self, method: &str) -> Vec<Value> {
            self.frames
                .lock()
                .expect("the recorded frames")
                .iter()
                .filter(|frame| frame.get("method").and_then(Value::as_str) == Some(method))
                .cloned()
                .collect()
        }

        fn documents(&self, method: &str) -> Vec<String> {
            self.methods(method)
                .iter()
                .filter_map(|frame| {
                    frame["params"]["textDocument"]["uri"]
                        .as_str()
                        .map(str::to_owned)
                })
                .collect()
        }
    }

    async fn serve(
        stream: tokio::io::DuplexStream,
        frames: Arc<Mutex<Vec<Value>>>,
        mut incoming: tokio::sync::mpsc::UnboundedReceiver<Value>,
        outgoing: tokio::sync::mpsc::UnboundedSender<Value>,
    ) {
        let (reader, mut writer) = tokio::io::split(stream);
        tokio::spawn(async move {
            while let Some(message) = incoming.recv().await {
                let Ok(bytes) = astrolith_lsp::framing::encode(&message) else {
                    break;
                };
                if writer.write_all(&bytes).await.is_err() {
                    break;
                }
            }
        });
        let mut frames_in = astrolith_lsp::framing::FrameReader::new(reader);
        while let Ok(Some(message)) = frames_in.read_message().await {
            let reply = match message.get("method").and_then(Value::as_str) {
                Some("initialize") => json!({
                    "jsonrpc": "2.0",
                    "id": message.get("id").cloned().unwrap_or(Value::Null),
                    "result": {"capabilities": {
                        "completionProvider": {"triggerCharacters": ["."]},
                        "hoverProvider": true,
                        "definitionProvider": true,
                        "documentSymbolProvider": true,
                        "referencesProvider": true,
                        "renameProvider": {"prepareProvider": true},
                        "documentFormattingProvider": true,
                    }},
                }),
                Some("textDocument/documentSymbol") => json!({
                    "jsonrpc": "2.0",
                    "id": message.get("id").cloned().unwrap_or(Value::Null),
                    "result": [{
                        "name": "one",
                        "kind": 13,
                        "range": {
                            "start": {"line": 0, "character": 0},
                            "end": {"line": 0, "character": 20},
                        },
                        "selectionRange": {
                            "start": {"line": 0, "character": 13},
                            "end": {"line": 0, "character": 16},
                        },
                    }],
                }),
                Some("textDocument/references") => json!({
                    "jsonrpc": "2.0",
                    "id": message.get("id").cloned().unwrap_or(Value::Null),
                    "result": [{
                        "uri": message["params"]["textDocument"]["uri"].clone(),
                        "range": {
                            "start": {"line": 0, "character": 13},
                            "end": {"line": 0, "character": 16},
                        },
                    }],
                }),
                Some("textDocument/prepareRename") => json!({
                    "jsonrpc": "2.0",
                    "id": message.get("id").cloned().unwrap_or(Value::Null),
                    "result": {
                        "range": {
                            "start": {"line": 0, "character": 13},
                            "end": {"line": 0, "character": 16},
                        },
                        "placeholder": "one",
                    },
                }),
                Some("textDocument/rename") => {
                    let uri = message["params"]["textDocument"]["uri"]
                        .as_str()
                        .unwrap_or_default();
                    let new_name = message["params"]["newName"].as_str().unwrap_or("renamed");
                    json!({
                        "jsonrpc": "2.0",
                        "id": message.get("id").cloned().unwrap_or(Value::Null),
                        "result": {
                            "documentChanges": [{
                                "textDocument": {"uri": uri, "version": null},
                                "edits": [{
                                    "range": {
                                        "start": {"line": 0, "character": 13},
                                        "end": {"line": 0, "character": 16},
                                    },
                                    "newText": new_name,
                                }],
                            }],
                        },
                    })
                }
                Some("textDocument/formatting") => json!({
                    "jsonrpc": "2.0",
                    "id": message.get("id").cloned().unwrap_or(Value::Null),
                    "result": [{
                        "range": {
                            "start": {"line": 0, "character": 0},
                            "end": {"line": 0, "character": 21},
                        },
                        "newText": "export const one = 1;",
                    }],
                }),
                Some("shutdown") => json!({
                    "jsonrpc": "2.0",
                    "id": message.get("id").cloned().unwrap_or(Value::Null),
                    "result": Value::Null,
                }),
                _ => Value::Null,
            };
            frames.lock().expect("the recorded frames").push(message);
            if !reply.is_null() {
                let _ = outgoing.send(reply);
            }
        }
    }

    fn document_uri(root: &Path, relative: &str) -> String {
        let path = root.join(relative).canonicalize().expect("the file exists");
        astrolith_lsp::uri_from_path(&path)
            .expect("a document URI")
            .as_str()
            .to_owned()
    }

    async fn open_source(
        cx: &mut TestAppContext,
        handle: WindowHandle<Root>,
        view: &Entity<ProjectWorkspace>,
        relative: &str,
    ) -> (PathBuf, Entity<DocumentSession>) {
        let path = view.read_with(cx, |view, _| {
            view.project_root().expect("a project root").join(relative)
        });
        let path = path.canonicalize().expect("the fixture file exists");
        let opened = path.clone();
        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |view, cx| {
                view.open_project_source(opened, window, cx)
                    .expect("the source opens")
            })
        })
        .expect("the window is open");
        wait_for_session(cx, view, &path).await;
        let session = view.read_with(cx, |view, _| {
            view.sessions
                .get(&path)
                .cloned()
                .expect("the session is retained")
        });
        (path, session)
    }

    fn enter_build(
        cx: &mut TestAppContext,
        handle: WindowHandle<Root>,
        view: &Entity<ProjectWorkspace>,
        source: bool,
    ) {
        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |view, cx| view.set_source_view(source, window, cx))
        })
        .expect("the window is open");
    }

    fn activate(
        cx: &mut TestAppContext,
        handle: WindowHandle<Root>,
        view: &Entity<ProjectWorkspace>,
        path: &Path,
    ) {
        let path = path.to_owned();
        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |view, cx| view.activate_session(&path, window, cx))
        })
        .expect("the window is open");
    }

    async fn wait_for(cx: &mut TestAppContext, mut ready: impl FnMut() -> bool, what: &str) {
        for _ in 0..600 {
            cx.run_until_parked();
            if ready() {
                return;
            }
            runtime::blocking(cx, || {
                std::thread::sleep(std::time::Duration::from_millis(5))
            })
            .await
            .expect("the test sleeps on the blocking lane");
        }
        panic!("timed out waiting for {what}");
    }

    /// Wait until one session's editor shows exactly `expected` as its first
    /// diagnostic message, or report what it shows instead.
    async fn wait_for_diagnostics(
        cx: &mut TestAppContext,
        session: &Entity<DocumentSession>,
        expected: Option<&str>,
        what: &str,
    ) {
        for _ in 0..600 {
            cx.run_until_parked();
            if diagnostics_of(cx, session).as_deref() == expected {
                return;
            }
            runtime::blocking(cx, || {
                std::thread::sleep(std::time::Duration::from_millis(5))
            })
            .await
            .expect("the test sleeps on the blocking lane");
        }
        panic!(
            "timed out waiting for {what}: {:?}",
            diagnostics_of(cx, session)
        );
    }

    async fn wait_for_status(
        cx: &mut TestAppContext,
        session: &Entity<DocumentSession>,
        expected: LspStatus,
        what: &str,
    ) {
        for _ in 0..600 {
            cx.run_until_parked();
            if session_status(cx, session) == expected {
                return;
            }
            runtime::blocking(cx, || {
                std::thread::sleep(std::time::Duration::from_millis(5))
            })
            .await
            .expect("the test sleeps on the blocking lane");
        }
        panic!(
            "timed out waiting for {what}: {:?}",
            session_status(cx, session)
        );
    }

    /// Wait until one session shows a failure, without pinning the wording.
    async fn wait_for_failure(
        cx: &mut TestAppContext,
        session: &Entity<DocumentSession>,
        what: &str,
    ) {
        for _ in 0..600 {
            cx.run_until_parked();
            if matches!(session_status(cx, session), LspStatus::Failed(_)) {
                return;
            }
            runtime::blocking(cx, || {
                std::thread::sleep(std::time::Duration::from_millis(5))
            })
            .await
            .expect("the test sleeps on the blocking lane");
        }
        panic!(
            "timed out waiting for {what}: {:?}",
            session_status(cx, session)
        );
    }

    fn diagnostics_of(cx: &TestAppContext, session: &Entity<DocumentSession>) -> Option<String> {
        session.read_with(cx, |session, cx| {
            session
                .editor
                .read(cx)
                .diagnostics()
                .and_then(|set| set.iter().next().map(|entry| entry.message.to_string()))
        })
    }

    #[test]
    fn an_empty_registry_holds_no_server() {
        let registry = LspRegistry::default();
        assert!(registry.runtimes.is_empty());
        assert!(registry.starts.is_empty());
        assert!(registry.events.is_empty());
        assert!(registry.restarts.is_empty());
        assert!(registry.unavailable.is_empty());
        assert!(registry.retried.is_empty());
    }

    #[gpui_kit::test]
    async fn two_build_documents_share_one_server_process(cx: &mut TestAppContext) {
        let dir = fixture();
        std::fs::write(dir.path().join("src/one.ts"), "export const one = 1;\n").unwrap();
        std::fs::write(
            dir.path().join("src/two.tsx"),
            "export const Two = () => <div />;\n",
        )
        .unwrap();
        let one_uri = document_uri(dir.path(), "src/one.ts");
        let two_uri = document_uri(dir.path(), "src/two.tsx");

        let (handle, view) = mount(cx);
        let fake = Arc::new(FakeServer::default());
        let hook = fake.hook();
        view.update(cx, |view, _| view.lsp_start_hook = Some(hook));
        open_project_and_wait(cx, handle, &view, dir.path()).await;

        let (one, one_session) = open_source(cx, handle, &view, "src/one.ts").await;
        enter_build(cx, handle, &view, true);
        wait_for(
            cx,
            || {
                fake.spawns.load(Ordering::SeqCst) == 1
                    && fake.documents("textDocument/didOpen") == vec![one_uri.clone()]
            },
            "the first document to open on one server",
        )
        .await;
        wait_for_status(cx, &one_session, LspStatus::Ready, "one.ts ready").await;
        assert_eq!(
            view.read_with(cx, |view, cx| view.active_lsp_status(cx)),
            (LspStatus::Ready, Some("typescript"))
        );
        assert_eq!(
            view.read_with(cx, |view, _| view.lsp_runtime_count()),
            1,
            "Build starts exactly one server"
        );
        assert_eq!(
            fake.writers.lock().expect("the writer list").len(),
            1,
            "one connection, not one per document"
        );

        // A `.tsx` document shares the same `typescript` server runtime and
        // keeps `.ts` open across the tab switch.
        let (_two, two_session) = open_source(cx, handle, &view, "src/two.tsx").await;
        wait_for(
            cx,
            || fake.documents("textDocument/didOpen") == vec![one_uri.clone(), two_uri.clone()],
            "the .tsx document to open on the shared typescript server",
        )
        .await;
        assert_eq!(
            fake.spawns.load(Ordering::SeqCst),
            1,
            ".ts and .tsx must share one typescript server process"
        );
        assert_eq!(
            fake.documents("textDocument/didClose"),
            Vec::<String>::new(),
            "switching Build tabs must not close the outgoing document on the server"
        );
        assert_eq!(
            view.read_with(cx, |view, _| view.lsp_runtime_count()),
            1,
            "one server serves both .ts and .tsx documents"
        );
        let open_docs = view.read_with(cx, |view, _| view.lsp_open_documents());
        assert_eq!(
            open_docs.len(),
            2,
            "both open Build tabs remain open on LSP"
        );
        assert_eq!(session_status(cx, &one_session), LspStatus::Ready);
        assert_eq!(session_status(cx, &two_session), LspStatus::Ready);

        // Returning to the first tab reuses the already-open attachment without churn.
        activate(cx, handle, &view, &one);
        cx.run_until_parked();
        assert_eq!(
            fake.documents("textDocument/didOpen"),
            vec![one_uri.clone(), two_uri.clone()],
            "returning to an already-open tab sends no redundant didOpen"
        );
        assert_eq!(
            fake.documents("textDocument/didClose"),
            Vec::<String>::new(),
            "switching back sends no didClose"
        );

        // Closing the first tab closes only that document on the server.
        view.update(cx, |view, cx| view.remove_session(&one, cx));
        wait_for(
            cx,
            || fake.documents("textDocument/didClose") == vec![one_uri.clone()],
            "closing a tab to send didClose for that document",
        )
        .await;
        assert_eq!(
            view.read_with(cx, |view, _| view.lsp_open_documents()),
            vec![two_uri.parse().expect("a valid URI")],
            "the remaining Build tab stays open"
        );
        assert_eq!(session_status(cx, &two_session), LspStatus::Ready);
    }

    fn session_status(cx: &TestAppContext, session: &Entity<DocumentSession>) -> LspStatus {
        session.read_with(cx, |session, _| session.lsp_status().clone())
    }

    #[gpui_kit::test]
    async fn diagnostics_route_by_document_uri(cx: &mut TestAppContext) {
        let dir = fixture();
        std::fs::write(dir.path().join("src/one.ts"), "export const one = 1;\n").unwrap();
        std::fs::write(dir.path().join("src/two.tsx"), "export const two = 2;\n").unwrap();
        let one_uri = document_uri(dir.path(), "src/one.ts");
        let two_uri = document_uri(dir.path(), "src/two.tsx");

        let (handle, view) = mount(cx);
        let fake = Arc::new(FakeServer::default());
        let hook = fake.hook();
        view.update(cx, |view, _| view.lsp_start_hook = Some(hook));
        open_project_and_wait(cx, handle, &view, dir.path()).await;

        let (one, one_session) = open_source(cx, handle, &view, "src/one.ts").await;
        let (two, two_session) = open_source(cx, handle, &view, "src/two.tsx").await;
        activate(cx, handle, &view, &one);
        enter_build(cx, handle, &view, true);
        wait_for(
            cx,
            || fake.documents("textDocument/didOpen") == vec![one_uri.clone()],
            "the first document to open",
        )
        .await;

        // A publish for a not-yet-opened document never paints the active editor.
        fake.publish(&one_uri, 1, "one-error");
        wait_for_diagnostics(
            cx,
            &one_session,
            Some("one-error"),
            "the active document's diagnostics",
        )
        .await;
        fake.publish(&two_uri, 1, "two-while-closed");
        fake.publish(&one_uri, 2, "one-error-v2");
        wait_for_diagnostics(
            cx,
            &one_session,
            Some("one-error-v2"),
            "the ordered follow-up publish",
        )
        .await;
        assert!(
            diagnostics_of(cx, &two_session).is_none(),
            "a publish for an unopened document must not attach to another session"
        );
        assert_eq!(
            view.read_with(cx, |view, _| view.diagnostic_counts()),
            (1, 0)
        );

        // Activating the second tab opens it on the shared server while keeping
        // the first tab open and retaining cross-tab diagnostics.
        activate(cx, handle, &view, &two);
        wait_for(
            cx,
            || fake.documents("textDocument/didOpen") == vec![one_uri.clone(), two_uri.clone()],
            "the second document to open",
        )
        .await;
        fake.publish_with_severity(&two_uri, 1, 2, "two-warning");
        wait_for_diagnostics(
            cx,
            &two_session,
            Some("two-warning"),
            "the second document's diagnostics",
        )
        .await;
        assert_eq!(
            diagnostics_of(cx, &one_session).as_deref(),
            Some("one-error-v2"),
            "the background Build tab retains its diagnostics"
        );
        assert_eq!(
            view.read_with(cx, |view, _| view.diagnostic_counts()),
            (1, 1),
            "workspace diagnostic counts aggregate across all open Build tabs"
        );
        let all = view.read_with(cx, |view, _| view.workspace_diagnostics());
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].relative_path, "src/one.ts");
        assert_eq!(all[0].severity, DiagnosticSeverity::Error);
        assert_eq!(all[0].message, "one-error-v2");
        assert_eq!(all[1].relative_path, "src/two.tsx");
        assert_eq!(all[1].severity, DiagnosticSeverity::Warning);
        assert_eq!(all[1].message, "two-warning");

        // Closing the first tab drops its workspace diagnostics while keeping the second.
        view.update(cx, |view, cx| view.remove_session(&one, cx));
        assert_eq!(
            view.read_with(cx, |view, _| view.diagnostic_counts()),
            (0, 1)
        );
        let remaining = view.read_with(cx, |view, _| view.workspace_diagnostics());
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].relative_path, "src/two.tsx");
    }

    #[gpui_kit::test]
    async fn ide_lsp_queries_formatting_rename_did_save_and_open_location_work(
        cx: &mut TestAppContext,
    ) {
        let dir = fixture();
        std::fs::write(dir.path().join("src/one.ts"), "export const one = 1;   \n").unwrap();
        std::fs::write(
            dir.path().join("src/target.ts"),
            "const header = 0;\nconst 🎉sym = 42;\n",
        )
        .unwrap();
        let one_uri = document_uri(dir.path(), "src/one.ts");
        let target_uri = document_uri(dir.path(), "src/target.ts");

        let (handle, view) = mount(cx);
        let fake = Arc::new(FakeServer::default());
        let hook = fake.hook();
        view.update(cx, |view, _| view.lsp_start_hook = Some(hook));
        open_project_and_wait(cx, handle, &view, dir.path()).await;

        let (_one, one_session) = open_source(cx, handle, &view, "src/one.ts").await;
        enter_build(cx, handle, &view, true);
        wait_for_status(cx, &one_session, LspStatus::Ready, "server ready").await;

        // 1. documentSymbol, references, prepareRename, rename
        let symbols_task = view
            .read_with(cx, |view, cx| view.request_active_document_symbols(cx))
            .expect("document symbols supported");
        let symbols = symbols_task.await.expect("symbols response");
        assert_eq!(symbols.len(), 1);
        assert_eq!(symbols[0].name, "one");

        let refs_task = view
            .read_with(cx, |view, cx| view.request_active_references(cx))
            .expect("references supported");
        let refs = refs_task.await.expect("references response");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].line, 1);
        assert_eq!(refs[0].column, 14);
        assert!(refs[0].preview.contains("export const one"));

        let prepare_task = view
            .read_with(cx, |view, cx| view.request_active_prepare_rename(cx))
            .expect("prepare rename supported");
        let prep = prepare_task
            .await
            .expect("prepare rename response")
            .expect("renameable");
        assert_eq!(prep.placeholder, "one");

        let rename_task = view
            .read_with(cx, |view, cx| {
                view.request_active_rename("alpha".into(), cx)
            })
            .expect("rename supported");
        let edit = rename_task
            .await
            .expect("rename response")
            .expect("workspace edit");

        // Add a second edit targeting an unopened file (`src/target.ts`) to test multi-file apply.
        let mut combined_edit = edit;
        #[allow(clippy::mutable_key_type)]
        let mut extra_changes = HashMap::new();
        extra_changes.insert(
            target_uri.parse().expect("target uri"),
            vec![lsp_types::TextEdit {
                range: lsp_types::Range::new(
                    lsp_types::Position::new(1, 8), // after `const 🎉` (UTF-16 col 8)
                    lsp_types::Position::new(1, 11),
                ),
                new_text: "renamedSym".into(),
            }],
        );
        combined_edit.changes = Some(extra_changes);

        let modified = cx
            .update_window(handle.into(), |_, window, cx| {
                view.update(cx, |view, cx| {
                    view.apply_workspace_edit(combined_edit, window, cx)
                })
            })
            .expect("window open");
        assert_eq!(
            modified, 2,
            "both open and unopened project files were edited"
        );
        assert_eq!(
            one_session.read_with(cx, |s, _| s.buffer.current_text().to_owned()),
            "export const alpha = 1;   \n"
        );
        let target_path = dir.path().join("src/target.ts").canonicalize().unwrap();
        let target_text = view.read_with(cx, |view, cx| {
            view.sessions
                .get(&target_path)
                .expect("unopened target opened as dirty session")
                .read(cx)
                .buffer
                .current_text()
                .to_owned()
        });
        assert_eq!(target_text, "const header = 0;\nconst 🎉renamedSym = 42;\n");

        // 2. didSave notification on save confirmation and direct notify_lsp_saved
        one_session.update(cx, |session, _| {
            let rev = session.buffer.revision();
            let text = session.buffer.current_text().to_owned();
            assert!(session.confirm_saved(rev, &text));
        });
        wait_for(
            cx,
            || fake.documents("textDocument/didSave") == vec![one_uri.clone()],
            "didSave notification",
        )
        .await;
        one_session.read_with(cx, |session, cx| session.notify_lsp_saved(cx));
        wait_for(
            cx,
            || fake.documents("textDocument/didSave") == vec![one_uri.clone(), one_uri.clone()],
            "direct notify_lsp_saved notification",
        )
        .await;

        // 3. Formatting the active document
        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |view, cx| view.format_active_document(window, cx))
        })
        .expect("window open");
        cx.condition(&one_session, |s, _| {
            s.buffer.current_text().starts_with("export const one = 1;")
        })
        .await;

        // 4. open_location converts cross-file UTF-16 position against target text
        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |view, cx| {
                view.open_location(
                    target_path.clone(),
                    Some(lsp_types::Position::new(1, 8)), // after `const 🎉` -> char col 7 -> 1-based col 8
                    window,
                    cx,
                )
            })
        })
        .expect("window open");
        let cursor = view.read_with(cx, |view, cx| {
            view.sessions
                .get(&target_path)
                .unwrap()
                .read(cx)
                .cursor_line_column(cx)
        });
        assert_eq!(
            cursor,
            (2, 8),
            "UTF-16 col 8 after 🎉 maps to 1-based char col 8"
        );

        // 5. restart_active_lsp replaces the runtime and re-attaches
        view.update(cx, |view, cx| view.restart_active_lsp(cx));
        wait_for(
            cx,
            || fake.spawns.load(Ordering::SeqCst) == 2,
            "restart_active_lsp to spawn a fresh server",
        )
        .await;
    }

    #[gpui_kit::test]
    async fn leaving_build_detaches_the_document_but_keeps_the_process(cx: &mut TestAppContext) {
        let dir = fixture();
        std::fs::write(dir.path().join("src/one.ts"), "export const one = 1;\n").unwrap();
        let one_uri = document_uri(dir.path(), "src/one.ts");

        let (handle, view) = mount(cx);
        let fake = Arc::new(FakeServer::default());
        let hook = fake.hook();
        view.update(cx, |view, _| view.lsp_start_hook = Some(hook));
        open_project_and_wait(cx, handle, &view, dir.path()).await;

        let (_one, one_session) = open_source(cx, handle, &view, "src/one.ts").await;
        enter_build(cx, handle, &view, true);
        wait_for(
            cx,
            || fake.documents("textDocument/didOpen") == vec![one_uri.clone()],
            "the document to open",
        )
        .await;

        enter_build(cx, handle, &view, false);
        wait_for(
            cx,
            || fake.documents("textDocument/didClose") == vec![one_uri.clone()],
            "the document to close",
        )
        .await;
        assert_eq!(
            fake.spawns.load(Ordering::SeqCst),
            1,
            "leaving Build never restarts the server"
        );
        assert_eq!(
            view.read_with(cx, |view, _| view.lsp_runtime_count()),
            1,
            "the process stays up for the next Build entry"
        );
        assert!(view.read_with(cx, |view, _| view.lsp_open_documents().is_empty()));
        assert!(
            one_session.read_with(cx, |session, _| session.lsp_attachment().is_none()),
            "the session drops its attachment"
        );
        assert_eq!(session_status(cx, &one_session), LspStatus::Inactive);

        // Re-entering Build reuses the process and reopens the document.
        enter_build(cx, handle, &view, true);
        wait_for(
            cx,
            || fake.documents("textDocument/didOpen") == vec![one_uri.clone(), one_uri.clone()],
            "the document to open again",
        )
        .await;
        assert_eq!(fake.spawns.load(Ordering::SeqCst), 1);
    }

    #[gpui_kit::test]
    async fn shutting_down_sends_one_graceful_shutdown(cx: &mut TestAppContext) {
        let dir = fixture();
        std::fs::write(dir.path().join("src/one.ts"), "export const one = 1;\n").unwrap();
        let one_uri = document_uri(dir.path(), "src/one.ts");

        let (handle, view) = mount(cx);
        let fake = Arc::new(FakeServer::default());
        let hook = fake.hook();
        view.update(cx, |view, _| view.lsp_start_hook = Some(hook));
        open_project_and_wait(cx, handle, &view, dir.path()).await;

        let (_one, one_session) = open_source(cx, handle, &view, "src/one.ts").await;
        enter_build(cx, handle, &view, true);
        wait_for(
            cx,
            || fake.documents("textDocument/didOpen") == vec![one_uri.clone()],
            "the document to open",
        )
        .await;

        view.update(cx, |view, cx| view.shutdown_lsp(cx));
        view.update(cx, |view, cx| view.shutdown_lsp(cx));
        wait_for(
            cx,
            || !fake.methods("shutdown").is_empty(),
            "the graceful shutdown request",
        )
        .await;
        assert_eq!(
            fake.methods("shutdown").len(),
            1,
            "the bounded grace path runs exactly once"
        );
        assert_eq!(view.read_with(cx, |view, _| view.lsp_runtime_count()), 0);
        assert!(
            one_session.read_with(cx, |session, _| session.lsp_attachment().is_none()),
            "shutdown detaches the document first"
        );
        wait_for(
            cx,
            || !fake.methods("exit").is_empty(),
            "the exit notification the client sends after shutdown",
        )
        .await;
    }

    #[gpui_kit::test]
    async fn a_project_switch_stops_the_outgoing_server(cx: &mut TestAppContext) {
        let dir = fixture();
        std::fs::write(dir.path().join("src/one.ts"), "export const one = 1;\n").unwrap();
        let one_uri = document_uri(dir.path(), "src/one.ts");
        let next = fixture();

        let (handle, view) = mount(cx);
        let fake = Arc::new(FakeServer::default());
        let hook = fake.hook();
        view.update(cx, |view, _| view.lsp_start_hook = Some(hook));
        open_project_and_wait(cx, handle, &view, dir.path()).await;

        open_source(cx, handle, &view, "src/one.ts").await;
        enter_build(cx, handle, &view, true);
        wait_for(
            cx,
            || fake.documents("textDocument/didOpen") == vec![one_uri.clone()],
            "the document to open",
        )
        .await;

        let root = next.path().to_owned();
        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |view, cx| view.start(root, window, cx))
        })
        .expect("the window is open");
        wait_for(
            cx,
            || !fake.methods("shutdown").is_empty(),
            "the outgoing project's shutdown",
        )
        .await;
        cx.condition(&view, |view, _| !view.is_loading()).await;
        assert_eq!(
            fake.methods("shutdown").len(),
            1,
            "a project switch shuts the outgoing server down once"
        );
        assert_eq!(view.read_with(cx, |view, _| view.lsp_runtime_count()), 0);
    }

    #[gpui_kit::test]
    async fn a_failed_start_is_attempted_once_per_attachment(cx: &mut TestAppContext) {
        let dir = fixture();
        std::fs::write(dir.path().join("src/one.ts"), "export const one = 1;\n").unwrap();
        std::fs::write(dir.path().join("src/two.ts"), "export const two = 2;\n").unwrap();

        let (handle, view) = mount(cx);
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = attempts.clone();
        let hook: Arc<LspStartHook> = Arc::new(move |_root, _language| {
            counter.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { Err("no server installed".to_owned()) })
        });
        view.update(cx, |view, _| view.lsp_start_hook = Some(hook));
        open_project_and_wait(cx, handle, &view, dir.path()).await;

        let (_one, one_session) = open_source(cx, handle, &view, "src/one.ts").await;
        enter_build(cx, handle, &view, true);
        wait_for(
            cx,
            || attempts.load(Ordering::SeqCst) == 1,
            "the first start attempt",
        )
        .await;
        wait_for_status(
            cx,
            &one_session,
            LspStatus::Failed("no server installed".into()),
            "the failed start to surface",
        )
        .await;
        assert_eq!(
            session_status(cx, &one_session),
            LspStatus::Failed("no server installed".into())
        );
        // Session notices are surfaced into the workspace status when the
        // session emits, so the user sees one copy of the failure.
        assert_eq!(
            view.read_with(cx, |view, _| view.status.clone()),
            "Language server failed: no server installed. Build continues without language support."
        );
        assert!(
            one_session.read_with(cx, |session, _| session.notice.is_none()),
            "the workspace consumed the session notice instead of duplicating it"
        );

        // Repeated synchronization for the same Build attachment never retries.
        enter_build(cx, handle, &view, true);
        view.update(cx, |view, cx| view.sync_lsp(cx));
        cx.run_until_parked();
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "one attempt per attachment"
        );

        // A different document is a different attachment: one more attempt.
        let (_two, two_session) = open_source(cx, handle, &view, "src/two.ts").await;
        wait_for(
            cx,
            || attempts.load(Ordering::SeqCst) == 2,
            "the second document's own attempt",
        )
        .await;
        wait_for_status(
            cx,
            &two_session,
            LspStatus::Failed("no server installed".into()),
            "the second document's failure",
        )
        .await;
        assert_eq!(view.read_with(cx, |view, _| view.lsp_runtime_count()), 0);
    }

    #[gpui_kit::test]
    async fn a_failed_server_is_replaced_once_per_attachment(cx: &mut TestAppContext) {
        let dir = fixture();
        std::fs::write(dir.path().join("src/one.ts"), "export const one = 1;\n").unwrap();

        let (handle, view) = mount(cx);
        let spawns = Arc::new(AtomicUsize::new(0));
        let counter = spawns.clone();
        // A server that dies before answering the handshake.
        let hook: Arc<LspStartHook> = Arc::new(move |root, _language| {
            counter.fetch_add(1, Ordering::SeqCst);
            let root = root.to_owned();
            Box::pin(async move {
                let root_uri =
                    astrolith_lsp::uri_from_path(&root).map_err(|error| error.to_string())?;
                let (client_stream, server_stream) = tokio::io::duplex(1024);
                drop(server_stream);
                astrolith_lsp::Client::connect(client_stream, root_uri)
                    .await
                    .map_err(|error| error.to_string())
            })
        });
        view.update(cx, |view, _| view.lsp_start_hook = Some(hook));
        open_project_and_wait(cx, handle, &view, dir.path()).await;

        let (_one, one_session) = open_source(cx, handle, &view, "src/one.ts").await;
        enter_build(cx, handle, &view, true);
        wait_for(cx, || spawns.load(Ordering::SeqCst) == 1, "the first start").await;
        wait_for_failure(cx, &one_session, "the first failure").await;
        let notice = view.read_with(cx, |view, _| view.status.clone());
        assert!(
            notice.starts_with("Language server failed: ") && notice.ends_with(" Retrying once."),
            "the first failure surfaces the retry: {notice}"
        );

        // The single restart fires on the existing short delay.
        for _ in 0..600 {
            cx.executor().advance_clock(Duration::from_millis(600));
            cx.run_until_parked();
            if spawns.load(Ordering::SeqCst) == 2 {
                break;
            }
            runtime::blocking(cx, || {
                std::thread::sleep(std::time::Duration::from_millis(5))
            })
            .await
            .expect("the test sleeps on the blocking lane");
        }
        assert_eq!(
            spawns.load(Ordering::SeqCst),
            2,
            "a failed server is replaced once"
        );
        wait_for_failure(cx, &one_session, "the replacement's failure").await;
        for _ in 0..600 {
            cx.run_until_parked();
            if view.read_with(cx, |view, _| {
                view.status
                    .contains("Build continues without language support.")
            }) {
                break;
            }
            runtime::blocking(cx, || {
                std::thread::sleep(std::time::Duration::from_millis(5))
            })
            .await
            .expect("the test sleeps on the blocking lane");
        }
        assert!(
            view.read_with(cx, |view, _| view
                .status
                .contains("Build continues without language support.")),
            "the spent retry is reported once: {}",
            view.read_with(cx, |view, _| view.status.clone())
        );

        // A replacement that also fails does not start a third server.
        for _ in 0..20 {
            cx.executor().advance_clock(Duration::from_millis(600));
            cx.run_until_parked();
        }
        assert_eq!(
            spawns.load(Ordering::SeqCst),
            2,
            "one restart per attachment, never a restart loop"
        );
    }

    #[gpui_kit::test]
    async fn missing_server_marks_session_unavailable_and_exposes_install_plan(
        cx: &mut TestAppContext,
    ) {
        let dir = fixture();
        std::fs::write(dir.path().join("src/one.ts"), "export const one = 1;\n").unwrap();
        std::fs::write(dir.path().join("src/notes.md"), "# Notes\n").unwrap();

        let (handle, view) = mount(cx);
        let starts = Arc::new(AtomicUsize::new(0));
        let counter = starts.clone();
        let hook: Arc<LspStartHook> = Arc::new(move |_root, _language| {
            counter.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { Err("still missing".to_owned()) })
        });
        view.update(cx, |view, _| view.lsp_start_hook = Some(hook));
        open_project_and_wait(cx, handle, &view, dir.path()).await;

        let (one_path, one_session) = open_source(cx, handle, &view, "src/one.ts").await;
        // Not in Build mode yet -> no install plan.
        assert!(view.read_with(cx, |view, cx| view.active_lsp_install_plan(cx).is_none()));

        enter_build(cx, handle, &view, true);
        wait_for(cx, || starts.load(Ordering::SeqCst) == 1, "initial start").await;
        wait_for_status(
            cx,
            &one_session,
            LspStatus::Failed("still missing".into()),
            "initial failure",
        )
        .await;

        // Simulate DiscoveryError::NotFound completion: session becomes Unavailable
        // with a clean non-error notice, and active_lsp_install_plan returns the plan.
        let generation = view.read_with(cx, |view, _| view.generation);
        view.update(cx, |view, cx| {
            view.finish_lsp_start(
                "typescript",
                LanguageId::TypeScript,
                one_path.clone(),
                generation,
                Err(LspStartError::NotFound(
                    "typescript-language-server not found".into(),
                )),
                cx,
            );
        });
        cx.run_until_parked();
        assert_eq!(
            session_status(cx, &one_session),
            LspStatus::Unavailable("typescript-language-server not found".into())
        );
        assert_eq!(
            view.read_with(cx, |view, _| view.status.clone()),
            "Language server not installed. Build continues without language support."
        );

        let plan = view
            .read_with(cx, |view, cx| view.active_lsp_install_plan(cx))
            .expect("TypeScript build document should have an install plan")
            .expect("install plan should resolve");
        assert_eq!(plan.server_id, "typescript");
        assert_eq!(plan.packages, ["typescript-language-server", "typescript"]);

        // Install failure restores Unavailable and surfaces the error in workspace status.
        view.update(cx, |view, cx| {
            view.set_lsp_server_status("typescript", LspStatus::Installing, cx);
            view.finish_lsp_install("typescript", generation, Err("network offline".into()), cx);
        });
        cx.run_until_parked();
        assert_eq!(
            session_status(cx, &one_session),
            LspStatus::Unavailable("network offline".into())
        );
        assert_eq!(
            view.read_with(cx, |view, _| view.status.clone()),
            "Could not install language server: network offline"
        );

        // Install success clears unavailable/retried and immediately launches via sync_lsp.
        view.update(cx, |view, cx| {
            view.finish_lsp_install(
                "typescript",
                generation,
                Ok(dir.path().join("node_modules/.bin")),
                cx,
            );
        });
        wait_for(
            cx,
            || starts.load(Ordering::SeqCst) == 2,
            "fresh start after install completes",
        )
        .await;

        // Markdown has no managed LSP -> active_lsp_install_plan returns None.
        let (_md_path, _md_session) = open_source(cx, handle, &view, "src/notes.md").await;
        assert!(view.read_with(cx, |view, cx| view.active_lsp_install_plan(cx).is_none()));
    }
}
