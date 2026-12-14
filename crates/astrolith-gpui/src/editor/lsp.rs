//! Editor-facing language-server providers and diagnostic projection.
//!
//! The protocol client lives in `astrolith-lsp`; this module adapts it to the
//! pinned editor's provider traits. Every provider awaits the server on the
//! background executor, so rendering and typing stay independent of it.

use std::{
    collections::{BTreeMap, HashMap},
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use astrolith_lsp::{
    ClientHandle, code_action_params_with_diagnostics, completion_params, convert_positions,
    definition_params, document_symbol_params, formatting_params, hover_params, methods,
    offset_to_position, prepare_rename_params, references_params, rename_params, uri_from_path,
    utf16_position_to_char, utf16_range_to_byte_range, utf16_range_to_char_range,
};
use gpui_kit::{
    App, AppContext as _, BackgroundExecutor, Entity, SharedString, Task, Window,
    component::highlighter::{Diagnostic, DiagnosticSet},
    component::input::{
        CodeActionProvider, CompletionProvider, DefinitionProvider, EditorState, HoverProvider,
        Rope, highlight_characters,
    },
    px,
};
use lsp_types::{
    CodeAction, CodeActionOrCommand, CompletionContext, CompletionResponse,
    DocumentChangeOperation, DocumentChanges, DocumentSymbol, DocumentSymbolResponse,
    GotoDefinitionResponse, Hover, LocationLink, OneOf, PrepareRenameResponse, WorkspaceEdit,
};

/// How long a server that acknowledged `shutdown` gets to exit on its own.
pub(crate) const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// The one handle operation the stop path needs; tests supply a counter.
pub(crate) trait ShutdownSignal {
    fn request_shutdown(&self);
}

impl ShutdownSignal for ClientHandle {
    fn request_shutdown(&self) {
        self.shutdown();
    }
}

/// Ask the server to exit, then drop its client after `grace`.
///
/// The returned task must be detached: the caller never waits for the server,
/// and the client (which kills the child on drop) stays alive long enough for
/// the actor to finish its own shutdown handshake.
pub(crate) fn release_after_shutdown<C>(
    handle: &impl ShutdownSignal,
    client: C,
    executor: BackgroundExecutor,
    grace: Duration,
) -> Task<()>
where
    C: Send + 'static,
{
    handle.request_shutdown();
    let timer = executor.clone();
    executor.spawn(async move {
        timer.timer(grace).await;
        drop(client);
    })
}

/// The providers a server advertised in its `initialize` result.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ProviderSupport {
    pub completion: bool,
    pub trigger_characters: Vec<String>,
    pub hover: bool,
    pub definition: bool,
    pub code_actions: bool,
    pub document_symbol: bool,
    pub references: bool,
    pub rename: bool,
    pub prepare_rename: bool,
    pub formatting: bool,
    pub incremental_sync: bool,
}

impl ProviderSupport {
    pub(crate) fn from_capabilities(capabilities: &lsp_types::ServerCapabilities) -> Self {
        Self {
            completion: capabilities.completion_provider.is_some(),
            trigger_characters: capabilities
                .completion_provider
                .as_ref()
                .and_then(|options| options.trigger_characters.clone())
                .unwrap_or_default(),
            hover: match capabilities.hover_provider {
                Some(lsp_types::HoverProviderCapability::Simple(advertised)) => advertised,
                Some(lsp_types::HoverProviderCapability::Options(_)) => true,
                None => false,
            },
            definition: match &capabilities.definition_provider {
                Some(OneOf::Left(advertised)) => *advertised,
                Some(OneOf::Right(_)) => true,
                None => false,
            },
            code_actions: match &capabilities.code_action_provider {
                Some(lsp_types::CodeActionProviderCapability::Simple(advertised)) => *advertised,
                Some(lsp_types::CodeActionProviderCapability::Options(_)) => true,
                None => false,
            },
            document_symbol: match &capabilities.document_symbol_provider {
                Some(OneOf::Left(advertised)) => *advertised,
                Some(OneOf::Right(_)) => true,
                None => false,
            },
            references: match &capabilities.references_provider {
                Some(OneOf::Left(advertised)) => *advertised,
                Some(OneOf::Right(_)) => true,
                None => false,
            },
            rename: match &capabilities.rename_provider {
                Some(OneOf::Left(advertised)) => *advertised,
                Some(OneOf::Right(_)) => true,
                None => false,
            },
            prepare_rename: matches!(
                &capabilities.rename_provider,
                Some(OneOf::Right(options)) if options.prepare_provider == Some(true)
            ),
            formatting: match &capabilities.document_formatting_provider {
                Some(OneOf::Left(advertised)) => *advertised,
                Some(OneOf::Right(_)) => true,
                None => false,
            },
            incremental_sync: match capabilities.text_document_sync.as_ref() {
                Some(lsp_types::TextDocumentSyncCapability::Kind(kind)) => {
                    *kind == lsp_types::TextDocumentSyncKind::INCREMENTAL
                }
                Some(lsp_types::TextDocumentSyncCapability::Options(options)) => {
                    options.change == Some(lsp_types::TextDocumentSyncKind::INCREMENTAL)
                }
                None => false,
            },
        }
    }
}

/// Install the providers the server advertises on `editor`.
pub(crate) fn install(
    editor: &Entity<EditorState>,
    handle: ClientHandle,
    uri: lsp_types::Uri,
    support: &ProviderSupport,
    diagnostics: Arc<Mutex<Vec<lsp_types::Diagnostic>>>,
    cx: &mut App,
) {
    editor.update(cx, |editor, cx| {
        let provider = Rc::new(LspProvider {
            handle: handle.clone(),
            uri: uri.clone(),
            trigger_characters: support.trigger_characters.clone(),
            completions: CompletionGate::default(),
        });
        let actions = Rc::new(CodeActions {
            handle,
            uri,
            diagnostics,
        });
        let lsp = editor.lsp_mut();
        lsp.set_completion_highlighter(Rc::new(highlight_characters));
        lsp.completion_menu.max_width = px(420.);
        lsp.completion_provider = if support.completion {
            Some(provider.clone())
        } else {
            None
        };
        lsp.hover_provider = if support.hover {
            Some(provider.clone())
        } else {
            None
        };
        lsp.definition_provider = if support.definition {
            Some(provider.clone())
        } else {
            None
        };
        lsp.code_action_providers = if support.code_actions {
            vec![actions]
        } else {
            Vec::new()
        };
        editor.refresh(cx);
    });
}

/// Remove every provider and the diagnostics the server contributed.
pub(crate) fn uninstall(editor: &Entity<EditorState>, cx: &mut App) {
    editor.update(cx, |editor, cx| {
        let lsp = editor.lsp_mut();
        lsp.completion_provider = None;
        lsp.hover_provider = None;
        lsp.definition_provider = None;
        lsp.code_action_providers.clear();
        lsp.show_document = None;
        if let Some(diagnostics) = editor.diagnostics_mut() {
            diagnostics.clear();
        }
        editor.refresh(cx);
    });
}

/// Whether two document URIs name the same server-side document.
pub(crate) fn same_document(document: &lsp_types::Uri, published: &lsp_types::Uri) -> bool {
    document.as_str() == published.as_str()
}

/// Whether one `publishDiagnostics` may replace this document's set.
///
/// A publish for another project file never paints this editor. Versioned
/// publishes only move forward; an unversioned publish can be ordered against
/// nothing, so it is accepted only while no versioned publish has been.
pub(crate) fn accepts_diagnostics(
    document: &lsp_types::Uri,
    last_accepted: Option<i32>,
    published: &lsp_types::Uri,
    version: Option<i32>,
) -> bool {
    if !same_document(document, published) {
        return false;
    }
    match (last_accepted, version) {
        (Some(last), Some(version)) => version >= last,
        (Some(_), None) => false,
        (None, _) => true,
    }
}

/// Replace the editor's diagnostics with one server publish.
///
/// The server sends UTF-16 positions; the editor counts characters, so every
/// range is converted against the text the editor currently shows (the Build
/// source view) before it is published.
pub(crate) fn apply_diagnostics(
    editor: &Entity<EditorState>,
    diagnostics: &[lsp_types::Diagnostic],
    cx: &mut App,
) {
    let text = editor.read(cx).text().clone();
    let plain = text.to_string();
    let mut set = DiagnosticSet::new(&text);
    for diagnostic in diagnostics {
        let mut converted = diagnostic.clone();
        converted.range.start = utf16_position_to_char(&plain, converted.range.start);
        converted.range.end = utf16_position_to_char(&plain, converted.range.end);
        set.push(Diagnostic::from(converted));
    }
    editor.update(cx, |editor, cx| {
        if let Some(current) = editor.diagnostics_mut() {
            *current = set;
        }
        cx.notify();
    });
}

pub(crate) fn uri_for(path: &Path) -> Option<lsp_types::Uri> {
    uri_from_path(path).ok()
}

pub(crate) fn path_from_uri(uri: &lsp_types::Uri) -> Option<PathBuf> {
    url::Url::parse(uri.as_str()).ok()?.to_file_path().ok()
}

/// Run an LSP request future inside the Tokio service runtime when available,
/// so `tokio::time::timeout` in `ClientHandle::request` always has a reactor.
fn spawn_lsp_request<T: Send + 'static>(
    cx: &App,
    future: impl std::future::Future<Output = anyhow::Result<T>> + Send + 'static,
) -> Task<anyhow::Result<T>> {
    if cx.has_global::<crate::runtime::ServiceRuntime>() {
        let task = crate::runtime::spawn(cx, future);
        cx.background_spawn(async move {
            task.await
                .map_err(|error| anyhow::anyhow!(error))
                .and_then(|result| result)
        })
    } else {
        cx.background_spawn(future)
    }
}

/// Type-ahead completion waits this long so one request serves a burst.
pub(crate) const COMPLETION_DEBOUNCE: Duration = Duration::from_millis(70);

/// One completion provider's request generations.
///
/// Every invocation claims the newest generation; a debounced request only
/// reaches the server when its claim is still current, so a burst of typed
/// characters sends one request for the text the user stopped on.
#[derive(Clone, Default)]
pub(crate) struct CompletionGate {
    generation: Arc<AtomicU64>,
}

impl CompletionGate {
    /// Claim the newest generation; earlier claims are superseded.
    pub(crate) fn claim(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Whether `claim` is still the newest generation.
    pub(crate) fn is_current(&self, claim: u64) -> bool {
        self.generation.load(Ordering::SeqCst) == claim
    }
}

/// Wait out the debounce; `false` means a newer claim superseded this one.
///
/// A zero debounce is the explicit invocation: it never waits and never
/// yields to a claim, because the user asked for this menu directly.
pub(crate) async fn complete_after_debounce(
    executor: &BackgroundExecutor,
    gate: &CompletionGate,
    claim: u64,
    debounce: Duration,
) -> bool {
    if debounce.is_zero() {
        return true;
    }
    executor.timer(debounce).await;
    gate.is_current(claim)
}

struct LspProvider {
    handle: ClientHandle,
    uri: lsp_types::Uri,
    trigger_characters: Vec<String>,
    completions: CompletionGate,
}

impl CompletionProvider for LspProvider {
    fn completions(
        &self,
        text: &Rope,
        offset: usize,
        trigger: CompletionContext,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<CompletionResponse>> {
        let claim = self.completions.claim();
        let gate = self.completions.clone();
        let handle = self.handle.clone();
        let uri = self.uri.clone();
        let text = text.clone();
        let executor = cx.background_executor().clone();
        let trigger_kind = match trigger.trigger_kind {
            lsp_types::CompletionTriggerKind::INVOKED => 1,
            lsp_types::CompletionTriggerKind::TRIGGER_CHARACTER => 2,
            lsp_types::CompletionTriggerKind::TRIGGER_FOR_INCOMPLETE_COMPLETIONS => 3,
            _ => 1,
        };
        // The user-pressed chord is explicit intent; typed characters coalesce.
        let debounce = if trigger_kind == 1 {
            Duration::ZERO
        } else {
            COMPLETION_DEBOUNCE
        };
        let trigger_character = trigger.trigger_character.clone();
        spawn_lsp_request(cx, async move {
            if !complete_after_debounce(&executor, &gate, claim, debounce).await {
                return Ok(CompletionResponse::Array(Vec::new()));
            }
            let plain = text.to_string();
            let mut params = completion_params(&uri, &plain, offset, trigger_kind);
            if let Some(character) = trigger_character {
                params["context"]["triggerCharacter"] = serde_json::Value::String(character);
            }
            let mut value = handle
                .request(methods::COMPLETION, params)
                .await
                .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            if value.is_null() {
                return Ok(CompletionResponse::Array(Vec::new()));
            }
            convert_positions(&mut value, &plain);
            serde_json::from_value(value)
                .map_err(|error| anyhow::anyhow!("invalid completion response: {error}"))
        })
    }

    fn is_completion_trigger(&self, _offset: usize, new_text: &str, _cx: &mut App) -> bool {
        if self
            .trigger_characters
            .iter()
            .any(|trigger| !trigger.is_empty() && new_text.ends_with(trigger.as_str()))
        {
            return true;
        }
        new_text.chars().next_back().is_some_and(|character| {
            character.is_alphanumeric()
                || character == '_'
                || (self.trigger_characters.is_empty()
                    && matches!(character, '.' | '$' | '@' | '/' | '-' | '"' | '\'' | '<'))
        })
    }
}

impl HoverProvider for LspProvider {
    fn hover(
        &self,
        text: &Rope,
        offset: usize,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<Option<Hover>>> {
        let handle = self.handle.clone();
        let uri = self.uri.clone();
        let plain = text.to_string();
        spawn_lsp_request(cx, async move {
            let value = handle
                .request(methods::HOVER, hover_params(&uri, &plain, offset))
                .await
                .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            if value.is_null() {
                return Ok(None);
            }
            let mut value = value;
            convert_positions(&mut value, &plain);
            serde_json::from_value(value)
                .map(Some)
                .map_err(|error| anyhow::anyhow!("invalid hover response: {error}"))
        })
    }
}

/// Convert a `textDocument/definition` response into `LocationLink`s.
///
/// Ranges pointing into the source document are converted from UTF-16 to
/// character coordinates for the current editor; cross-file target ranges keep
/// their UTF-16 positions so the workspace converts them against the target
/// file's actual text.
pub(crate) fn normalize_definition_response(
    response: GotoDefinitionResponse,
    source_uri: &lsp_types::Uri,
    source_text: &str,
) -> Vec<LocationLink> {
    let links = match response {
        GotoDefinitionResponse::Scalar(location) => vec![LocationLink {
            origin_selection_range: None,
            target_uri: location.uri,
            target_range: location.range,
            target_selection_range: location.range,
        }],
        GotoDefinitionResponse::Array(locations) => locations
            .into_iter()
            .map(|location| LocationLink {
                origin_selection_range: None,
                target_uri: location.uri,
                target_range: location.range,
                target_selection_range: location.range,
            })
            .collect(),
        GotoDefinitionResponse::Link(links) => links,
    };

    links
        .into_iter()
        .map(|mut link| {
            if let Some(origin) = link.origin_selection_range {
                link.origin_selection_range = Some(utf16_range_to_char_range(source_text, origin));
            }
            if same_document(source_uri, &link.target_uri) {
                link.target_range = utf16_range_to_char_range(source_text, link.target_range);
                link.target_selection_range =
                    utf16_range_to_char_range(source_text, link.target_selection_range);
            }
            link
        })
        .collect()
}

impl DefinitionProvider for LspProvider {
    fn definitions(
        &self,
        text: &Rope,
        offset: usize,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<Vec<LocationLink>>> {
        let handle = self.handle.clone();
        let uri = self.uri.clone();
        let plain = text.to_string();
        spawn_lsp_request(cx, async move {
            let value = handle
                .request(methods::DEFINITION, definition_params(&uri, &plain, offset))
                .await
                .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            if value.is_null() {
                return Ok(Vec::new());
            }
            let response: GotoDefinitionResponse = serde_json::from_value(value)
                .map_err(|error| anyhow::anyhow!("invalid definition response: {error}"))?;
            Ok(normalize_definition_response(response, &uri, &plain))
        })
    }
}

struct CodeActions {
    handle: ClientHandle,
    uri: lsp_types::Uri,
    diagnostics: Arc<Mutex<Vec<lsp_types::Diagnostic>>>,
}

impl CodeActionProvider for CodeActions {
    fn id(&self) -> SharedString {
        "astrolith.lsp".into()
    }

    fn code_actions(
        &self,
        state: Entity<EditorState>,
        range: Range<usize>,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<Vec<CodeAction>>> {
        let handle = self.handle.clone();
        let uri = self.uri.clone();
        let plain = state.read(cx).text().to_string();
        let raw_diagnostics = self
            .diagnostics
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        spawn_lsp_request(cx, async move {
            let value = handle
                .request(
                    methods::CODE_ACTION,
                    code_action_params_with_diagnostics(&uri, &plain, range, &raw_diagnostics),
                )
                .await
                .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            if value.is_null() {
                return Ok(Vec::new());
            }
            let actions: Vec<CodeActionOrCommand> = serde_json::from_value(value)
                .map_err(|error| anyhow::anyhow!("invalid code action response: {error}"))?;
            Ok(actions
                .into_iter()
                .filter_map(|action| match action {
                    CodeActionOrCommand::CodeAction(action) => Some(action),
                    // Commands are server-side work; this client has no
                    // workspace/executeCommand flow, so it does not offer them.
                    CodeActionOrCommand::Command(_) => None,
                })
                .collect())
        })
    }

    fn perform_code_action(
        &self,
        state: Entity<EditorState>,
        action: CodeAction,
        _push_to_history: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<()>> {
        let Some(edit) = action.edit else {
            return Task::ready(Ok(()));
        };
        apply_workspace_edit_to_editor(&state, &self.uri, &edit, window, cx);
        Task::ready(Ok(()))
    }
}

/// Extract per-URI text edits from a [`WorkspaceEdit`], handling both
/// `document_changes` (`Edits` and `Operations`) and `changes`.
pub(crate) fn extract_workspace_edits(
    edit: &WorkspaceEdit,
) -> BTreeMap<String, (lsp_types::Uri, Vec<lsp_types::TextEdit>)> {
    let mut by_uri: BTreeMap<String, (lsp_types::Uri, Vec<lsp_types::TextEdit>)> = BTreeMap::new();
    let push_document_edit =
        |target: &mut BTreeMap<String, (lsp_types::Uri, Vec<lsp_types::TextEdit>)>,
         doc_edit: &lsp_types::TextDocumentEdit| {
            let entry = target
                .entry(doc_edit.text_document.uri.as_str().to_owned())
                .or_insert_with(|| (doc_edit.text_document.uri.clone(), Vec::new()));
            for text_edit in &doc_edit.edits {
                match text_edit {
                    OneOf::Left(plain) => entry.1.push(plain.clone()),
                    OneOf::Right(annotated) => entry.1.push(annotated.text_edit.clone()),
                }
            }
        };

    if let Some(document_changes) = &edit.document_changes {
        match document_changes {
            DocumentChanges::Edits(edits) => {
                for doc_edit in edits {
                    push_document_edit(&mut by_uri, doc_edit);
                }
            }
            DocumentChanges::Operations(operations) => {
                for operation in operations {
                    if let DocumentChangeOperation::Edit(doc_edit) = operation {
                        push_document_edit(&mut by_uri, doc_edit);
                    }
                }
            }
        }
    }

    if let Some(changes) = &edit.changes {
        for (uri, edits) in changes {
            // Avoid double-applying when a server sends both `documentChanges`
            // and `changes` for the same document.
            by_uri
                .entry(uri.as_str().to_owned())
                .or_insert_with(|| (uri.clone(), edits.clone()));
        }
    }

    by_uri
}

/// Apply UTF-16 LSP text edits to `text`, returning the updated document.
///
/// Edits are applied from the end of the document backward so earlier ranges
/// never shift later offsets; insertions at the same offset preserve their
/// original order per the LSP specification.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn apply_utf16_text_edits(text: &str, edits: &[lsp_types::TextEdit]) -> String {
    if edits.is_empty() {
        return text.to_owned();
    }
    let mut indexed: Vec<(Range<usize>, usize, &str)> = edits
        .iter()
        .enumerate()
        .map(|(index, edit)| {
            (
                utf16_range_to_byte_range(text, edit.range),
                index,
                edit.new_text.as_str(),
            )
        })
        .collect();
    indexed.sort_by(|a, b| {
        b.0.start
            .cmp(&a.0.start)
            .then_with(|| b.0.end.cmp(&a.0.end))
            .then_with(|| b.1.cmp(&a.1))
    });
    let mut result = text.to_owned();
    for (range, _, new_text) in indexed {
        if range.start <= range.end && range.end <= result.len() {
            result.replace_range(range, new_text);
        }
    }
    result
}

/// Convert UTF-16 LSP text edits to reverse-ordered character-based edits
/// suitable for `EditorState::apply_lsp_edits`.
fn convert_and_order_editor_edits(
    text: &str,
    edits: &[lsp_types::TextEdit],
) -> Vec<lsp_types::TextEdit> {
    let mut indexed: Vec<(usize, lsp_types::TextEdit)> = edits
        .iter()
        .enumerate()
        .map(|(index, edit)| {
            (
                index,
                lsp_types::TextEdit {
                    range: utf16_range_to_char_range(text, edit.range),
                    new_text: edit.new_text.clone(),
                },
            )
        })
        .collect();
    indexed.sort_by(|a, b| {
        b.1.range
            .start
            .cmp(&a.1.range.start)
            .then_with(|| b.1.range.end.cmp(&a.1.range.end))
            .then_with(|| b.0.cmp(&a.0))
    });
    indexed.into_iter().map(|(_, edit)| edit).collect()
}

/// Apply the edits that target the open document.
///
/// Cross-file workspace edits are skipped here: opening and editing retained
/// sessions belongs to [`crate::project_discovery::ProjectWorkspace`].
fn apply_workspace_edit_to_editor(
    state: &Entity<EditorState>,
    uri: &lsp_types::Uri,
    edit: &WorkspaceEdit,
    window: &mut Window,
    cx: &mut App,
) {
    let by_uri = extract_workspace_edits(edit);
    for (_, (target, edits)) in by_uri {
        if !same_document(uri, &target) {
            tracing::info!(
                document = %target.as_str(),
                "skipping a cross-file code action edit"
            );
            continue;
        }
        if edits.is_empty() {
            continue;
        }
        let plain = state.read(cx).text().to_string();
        let converted = convert_and_order_editor_edits(&plain, &edits);
        state.update(cx, |editor, cx| {
            editor.apply_lsp_edits(&converted, window, cx);
        });
    }
}

/// One flattened document symbol returned by `textDocument/documentSymbol`.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DocumentSymbolEntry {
    pub name: String,
    pub detail: Option<String>,
    pub kind: lsp_types::SymbolKind,
    pub container: Option<String>,
    pub range: lsp_types::Range,
    pub selection_range: lsp_types::Range,
    pub depth: usize,
}

/// Flatten both nested (`DocumentSymbol`) and flat (`SymbolInformation`) LSP
/// document symbol responses into a depth-annotated display list.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn flatten_document_symbols(
    response: DocumentSymbolResponse,
) -> Vec<DocumentSymbolEntry> {
    let mut entries = Vec::new();
    match response {
        DocumentSymbolResponse::Nested(symbols) => {
            fn visit(
                symbols: Vec<DocumentSymbol>,
                depth: usize,
                container: Option<&str>,
                out: &mut Vec<DocumentSymbolEntry>,
            ) {
                for symbol in symbols {
                    let next_container = symbol.name.clone();
                    out.push(DocumentSymbolEntry {
                        name: symbol.name,
                        detail: symbol.detail,
                        kind: symbol.kind,
                        container: container.map(str::to_owned),
                        range: symbol.range,
                        selection_range: symbol.selection_range,
                        depth,
                    });
                    if let Some(children) = symbol.children {
                        visit(children, depth + 1, Some(&next_container), out);
                    }
                }
            }
            visit(symbols, 0, None, &mut entries);
        }
        DocumentSymbolResponse::Flat(symbols) => {
            for symbol in symbols {
                entries.push(DocumentSymbolEntry {
                    name: symbol.name,
                    detail: None,
                    kind: symbol.kind,
                    container: symbol.container_name,
                    range: symbol.location.range,
                    selection_range: symbol.location.range,
                    depth: 0,
                });
            }
        }
    }
    entries
}

/// Request `textDocument/documentSymbol` for `uri`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) async fn request_document_symbols(
    handle: ClientHandle,
    uri: lsp_types::Uri,
) -> Result<Vec<DocumentSymbolEntry>, String> {
    let value = handle
        .request(methods::DOCUMENT_SYMBOL, document_symbol_params(&uri))
        .await
        .map_err(|error| error.to_string())?;
    if value.is_null() {
        return Ok(Vec::new());
    }
    let response: DocumentSymbolResponse = serde_json::from_value(value)
        .map_err(|error| format!("invalid documentSymbol response: {error}"))?;
    Ok(flatten_document_symbols(response))
}

/// One symbol reference returned by `textDocument/references`.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReferenceEntry {
    pub path: PathBuf,
    pub uri: lsp_types::Uri,
    pub range: lsp_types::Range,
    pub line: usize,
    pub column: usize,
    pub preview: String,
}

/// Request `textDocument/references` at `offset` in `uri`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) async fn request_references(
    handle: ClientHandle,
    uri: lsp_types::Uri,
    text: String,
    offset: usize,
) -> Result<Vec<ReferenceEntry>, String> {
    let value = handle
        .request(
            methods::REFERENCES,
            references_params(&uri, &text, offset, true),
        )
        .await
        .map_err(|error| error.to_string())?;
    if value.is_null() {
        return Ok(Vec::new());
    }
    let locations: Vec<lsp_types::Location> = serde_json::from_value(value)
        .map_err(|error| format!("invalid references response: {error}"))?;

    let mut file_cache: HashMap<PathBuf, Option<String>> = HashMap::new();
    if let Some(current_path) = path_from_uri(&uri) {
        let canonical = current_path.canonicalize().unwrap_or(current_path);
        file_cache.insert(canonical, Some(text));
    }

    let mut entries = Vec::with_capacity(locations.len());
    for location in locations {
        let Some(raw_path) = path_from_uri(&location.uri) else {
            continue;
        };
        let path = raw_path.canonicalize().unwrap_or(raw_path);
        let contents = file_cache
            .entry(path.clone())
            .or_insert_with(|| std::fs::read_to_string(&path).ok());
        let line_text = contents
            .as_deref()
            .and_then(|source| source.lines().nth(location.range.start.line as usize));
        let column = line_text.map_or(location.range.start.character as usize + 1, |line| {
            utf16_position_to_char(
                line,
                lsp_types::Position::new(0, location.range.start.character),
            )
            .character as usize
                + 1
        });
        let preview = line_text
            .map(|line| line.trim().to_owned())
            .unwrap_or_default();
        entries.push(ReferenceEntry {
            path,
            uri: location.uri,
            range: location.range,
            line: location.range.start.line as usize + 1,
            column,
            preview,
        });
    }
    Ok(entries)
}

/// Target symbol span and initial placeholder for a rename operation.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RenamePreparation {
    pub placeholder: String,
    pub range: lsp_types::Range,
}

/// Extract the identifier span surrounding `offset` as a fallback when a server
/// uses `DefaultBehavior` or does not advertise `prepareProvider`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn fallback_rename_preparation(text: &str, offset: usize) -> Option<RenamePreparation> {
    let is_ident =
        |character: char| character.is_alphanumeric() || character == '_' || character == '$';
    let mut clamped = offset.min(text.len());
    while clamped > 0 && !text.is_char_boundary(clamped) {
        clamped -= 1;
    }
    let mut start = clamped;
    while start > 0 {
        let prev = text[..start].chars().next_back()?;
        if !is_ident(prev) {
            break;
        }
        start -= prev.len_utf8();
    }
    let mut end = clamped;
    while end < text.len() {
        let next = text[end..].chars().next()?;
        if !is_ident(next) {
            break;
        }
        end += next.len_utf8();
    }
    if start == end {
        return None;
    }
    Some(RenamePreparation {
        placeholder: text[start..end].to_owned(),
        range: lsp_types::Range::new(
            offset_to_position(text, start),
            offset_to_position(text, end),
        ),
    })
}

#[cfg_attr(not(test), allow(dead_code))]
fn parse_prepare_rename(
    response: PrepareRenameResponse,
    text: &str,
    offset: usize,
) -> Option<RenamePreparation> {
    match response {
        PrepareRenameResponse::Range(range) => {
            let bytes = utf16_range_to_byte_range(text, range);
            Some(RenamePreparation {
                placeholder: text[bytes].to_owned(),
                range,
            })
        }
        PrepareRenameResponse::RangeWithPlaceholder { range, placeholder } => {
            Some(RenamePreparation { placeholder, range })
        }
        PrepareRenameResponse::DefaultBehavior { default_behavior } => default_behavior
            .then(|| fallback_rename_preparation(text, offset))
            .flatten(),
    }
}

/// Request `textDocument/prepareRename` at `offset` in `uri`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) async fn request_prepare_rename(
    handle: ClientHandle,
    uri: lsp_types::Uri,
    text: String,
    offset: usize,
) -> Result<Option<RenamePreparation>, String> {
    let value = handle
        .request(
            methods::PREPARE_RENAME,
            prepare_rename_params(&uri, &text, offset),
        )
        .await
        .map_err(|error| error.to_string())?;
    if value.is_null() {
        return Ok(None);
    }
    let response: PrepareRenameResponse = serde_json::from_value(value)
        .map_err(|error| format!("invalid prepareRename response: {error}"))?;
    Ok(parse_prepare_rename(response, &text, offset))
}

/// Request `textDocument/rename` at `offset` in `uri`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) async fn request_rename(
    handle: ClientHandle,
    uri: lsp_types::Uri,
    text: String,
    offset: usize,
    new_name: String,
) -> Result<Option<WorkspaceEdit>, String> {
    let value = handle
        .request(
            methods::RENAME,
            rename_params(&uri, &text, offset, &new_name),
        )
        .await
        .map_err(|error| error.to_string())?;
    if value.is_null() {
        return Ok(None);
    }
    let edit: WorkspaceEdit = serde_json::from_value(value)
        .map_err(|error| format!("invalid rename response: {error}"))?;
    Ok(Some(edit))
}

/// Request `textDocument/formatting` for `uri`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) async fn request_formatting(
    handle: ClientHandle,
    uri: lsp_types::Uri,
    tab_size: u32,
    insert_spaces: bool,
) -> Result<Vec<lsp_types::TextEdit>, String> {
    let value = handle
        .request(
            methods::FORMATTING,
            formatting_params(&uri, tab_size, insert_spaces),
        )
        .await
        .map_err(|error| error.to_string())?;
    if value.is_null() {
        return Ok(Vec::new());
    }
    serde_json::from_value(value).map_err(|error| format!("invalid formatting response: {error}"))
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        time::Instant,
    };

    use super::*;

    fn uri(text: &str) -> lsp_types::Uri {
        text.parse().expect("a valid document URI")
    }

    #[test]
    fn only_the_same_document_is_accepted() {
        let document = uri("file:///project/src/index.astro");
        let other = uri("file:///project/src/other.astro");

        assert!(same_document(
            &document,
            &uri("file:///project/src/index.astro")
        ));
        assert!(!same_document(&document, &other));
        assert!(!accepts_diagnostics(&document, None, &other, Some(1)));
        assert!(
            !accepts_diagnostics(&document, None, &other, None),
            "an unversioned publish for another file is still another document"
        );
    }

    #[test]
    fn an_older_publish_is_dropped() {
        let document = uri("file:///project/src/index.astro");

        assert!(!accepts_diagnostics(&document, Some(3), &document, Some(2)));
        assert!(!accepts_diagnostics(&document, Some(3), &document, Some(1)));
    }

    #[test]
    fn a_newer_or_repeated_publish_is_accepted() {
        let document = uri("file:///project/src/index.astro");

        assert!(accepts_diagnostics(&document, Some(3), &document, Some(4)));
        assert!(accepts_diagnostics(&document, Some(3), &document, Some(3)));
    }

    #[test]
    fn an_unversioned_publish_is_accepted_until_a_versioned_one() {
        let document = uri("file:///project/src/index.astro");

        assert!(accepts_diagnostics(&document, None, &document, None));
        assert!(
            !accepts_diagnostics(&document, Some(1), &document, None),
            "an unversioned publish cannot be ordered after a versioned one"
        );
    }

    #[test]
    fn capabilities_enable_exactly_the_advertised_providers() {
        let capabilities = lsp_types::ServerCapabilities {
            hover_provider: Some(lsp_types::HoverProviderCapability::Simple(true)),
            completion_provider: Some(lsp_types::CompletionOptions {
                trigger_characters: Some(vec![".".into(), ":".into()]),
                ..Default::default()
            }),
            definition_provider: Some(OneOf::Left(false)),
            code_action_provider: Some(lsp_types::CodeActionProviderCapability::Simple(false)),
            document_symbol_provider: Some(OneOf::Left(true)),
            references_provider: Some(OneOf::Left(true)),
            rename_provider: Some(OneOf::Right(lsp_types::RenameOptions {
                prepare_provider: Some(true),
                work_done_progress_options: Default::default(),
            })),
            document_formatting_provider: Some(OneOf::Left(true)),
            text_document_sync: Some(lsp_types::TextDocumentSyncCapability::Kind(
                lsp_types::TextDocumentSyncKind::INCREMENTAL,
            )),
            ..Default::default()
        };

        assert_eq!(
            ProviderSupport::from_capabilities(&capabilities),
            ProviderSupport {
                completion: true,
                trigger_characters: vec![".".into(), ":".into()],
                hover: true,
                definition: false,
                code_actions: false,
                document_symbol: true,
                references: true,
                rename: true,
                prepare_rename: true,
                formatting: true,
                incremental_sync: true,
            }
        );
    }

    #[gpui_kit::test]
    fn only_advertised_providers_are_installed_on_the_editor(cx: &mut gpui_kit::TestAppContext) {
        struct Host;
        impl gpui_kit::Render for Host {
            fn render(
                &mut self,
                _: &mut gpui_kit::Window,
                _: &mut gpui_kit::Context<Self>,
            ) -> impl gpui_kit::IntoElement {
                gpui_kit::div()
            }
        }

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a test runtime");
        let (client, _peer) = runtime.block_on(async {
            let (client_stream, peer) = tokio::io::duplex(1024);
            (
                astrolith_lsp::Client::connect(client_stream, uri("file:///project"))
                    .await
                    .expect("an in-memory client"),
                peer,
            )
        });
        cx.update(gpui_kit::init);
        let editor_slot = std::rc::Rc::new(std::cell::RefCell::new(None));
        let editor_ref = editor_slot.clone();
        let (window, _host) =
            crate::open_test_window(cx, gpui_kit::WindowOptions::default(), move |window, cx| {
                *editor_ref.borrow_mut() = Some(cx.new(|cx| EditorState::new(window, cx)));
                cx.new(|_| Host)
            });
        let editor = editor_slot
            .borrow_mut()
            .take()
            .expect("the editor is built with the window");
        let handle = client.handle();
        let support = ProviderSupport {
            hover: true,
            ..Default::default()
        };
        cx.update_window(window, |_, _, cx| {
            install(
                &editor,
                handle,
                uri("file:///project/file.ts"),
                &support,
                Arc::default(),
                cx,
            );
            let lsp = editor.read(cx).lsp();
            assert!(
                lsp.hover_provider.is_some(),
                "the advertised hover provider is installed"
            );
            assert!(lsp.completion_provider.is_none());
            assert!(lsp.definition_provider.is_none());
            assert!(lsp.code_action_providers.is_empty());
            assert_eq!(lsp.completion_menu.max_width, px(420.));
        })
        .expect("the window is open");
    }

    #[test]
    fn extract_workspace_edits_handles_changes_and_document_changes() {
        let a = uri("file:///project/src/a.ts");
        let b = uri("file:///project/src/b.ts");
        let c = uri("file:///project/src/c.ts");
        let range = lsp_types::Range::new(
            lsp_types::Position::new(0, 0),
            lsp_types::Position::new(0, 3),
        );
        let edit_a = lsp_types::TextEdit {
            range,
            new_text: "alpha".into(),
        };
        let edit_b = lsp_types::TextEdit {
            range,
            new_text: "beta".into(),
        };
        let edit_c = lsp_types::AnnotatedTextEdit {
            text_edit: lsp_types::TextEdit {
                range,
                new_text: "gamma".into(),
            },
            annotation_id: "ann-1".into(),
        };

        // 1. Plain `changes` map.
        #[allow(clippy::mutable_key_type)]
        let mut changes = HashMap::new();
        changes.insert(a.clone(), vec![edit_a.clone()]);
        let plain = WorkspaceEdit {
            changes: Some(changes.clone()),
            ..Default::default()
        };
        let extracted = extract_workspace_edits(&plain);
        assert_eq!(
            extracted.get(a.as_str()).map(|(_, edits)| edits),
            Some(&vec![edit_a.clone()])
        );

        // 2. `DocumentChanges::Edits` with both `TextEdit` and `AnnotatedTextEdit`,
        //    plus fallback to `changes` for an unrelated URI while deduplicating `a`.
        let doc_edits = WorkspaceEdit {
            changes: Some(changes),
            document_changes: Some(DocumentChanges::Edits(vec![
                lsp_types::TextDocumentEdit {
                    text_document: lsp_types::OptionalVersionedTextDocumentIdentifier {
                        uri: a.clone(),
                        version: Some(1),
                    },
                    edits: vec![OneOf::Left(edit_b.clone())],
                },
                lsp_types::TextDocumentEdit {
                    text_document: lsp_types::OptionalVersionedTextDocumentIdentifier {
                        uri: c.clone(),
                        version: None,
                    },
                    edits: vec![OneOf::Right(edit_c.clone())],
                },
            ])),
            ..Default::default()
        };
        let extracted = extract_workspace_edits(&doc_edits);
        assert_eq!(
            extracted.get(a.as_str()).map(|(_, edits)| edits),
            Some(&vec![edit_b.clone()]),
            "documentChanges takes precedence over duplicate changes for the same URI"
        );
        assert_eq!(
            extracted.get(c.as_str()).map(|(_, edits)| edits),
            Some(&vec![edit_c.text_edit.clone()])
        );

        // 3. `DocumentChanges::Operations` with `Edit` operations (resource ops ignored).
        let ops = WorkspaceEdit {
            document_changes: Some(DocumentChanges::Operations(vec![
                DocumentChangeOperation::Edit(lsp_types::TextDocumentEdit {
                    text_document: lsp_types::OptionalVersionedTextDocumentIdentifier {
                        uri: b.clone(),
                        version: Some(2),
                    },
                    edits: vec![OneOf::Left(edit_b.clone()), OneOf::Right(edit_c.clone())],
                }),
            ])),
            ..Default::default()
        };
        let extracted = extract_workspace_edits(&ops);
        assert_eq!(
            extracted.get(b.as_str()).map(|(_, edits)| edits),
            Some(&vec![edit_b, edit_c.text_edit])
        );
    }

    #[test]
    fn flatten_document_symbols_handles_nested_and_flat_responses() {
        let range = |line: u32| {
            lsp_types::Range::new(
                lsp_types::Position::new(line, 0),
                lsp_types::Position::new(line, 10),
            )
        };

        #[allow(deprecated)]
        let nested = DocumentSymbolResponse::Nested(vec![DocumentSymbol {
            name: "Counter".into(),
            detail: Some("class".into()),
            kind: lsp_types::SymbolKind::CLASS,
            tags: None,
            deprecated: None,
            range: range(0),
            selection_range: range(0),
            children: Some(vec![DocumentSymbol {
                name: "increment".into(),
                detail: Some("() => void".into()),
                kind: lsp_types::SymbolKind::METHOD,
                tags: None,
                deprecated: None,
                range: range(2),
                selection_range: range(2),
                children: None,
            }]),
        }]);
        let flat_from_nested = flatten_document_symbols(nested);
        assert_eq!(flat_from_nested.len(), 2);
        assert_eq!(flat_from_nested[0].name, "Counter");
        assert_eq!(flat_from_nested[0].depth, 0);
        assert_eq!(flat_from_nested[0].container, None);
        assert_eq!(flat_from_nested[1].name, "increment");
        assert_eq!(flat_from_nested[1].depth, 1);
        assert_eq!(flat_from_nested[1].container.as_deref(), Some("Counter"));

        #[allow(deprecated)]
        let flat = DocumentSymbolResponse::Flat(vec![lsp_types::SymbolInformation {
            name: "helper".into(),
            kind: lsp_types::SymbolKind::FUNCTION,
            tags: None,
            deprecated: None,
            location: lsp_types::Location::new(uri("file:///project/src/a.ts"), range(5)),
            container_name: Some("module".into()),
        }]);
        let entries = flatten_document_symbols(flat);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "helper");
        assert_eq!(entries[0].container.as_deref(), Some("module"));
        assert_eq!(entries[0].depth, 0);
        assert_eq!(entries[0].selection_range, range(5));
    }

    #[test]
    fn cross_file_definition_preserves_target_utf16_position() {
        let source_uri = uri("file:///project/src/short.ts");
        let target_uri = uri("file:///project/src/long.ts");
        // Source file is only 1 short line with an emoji surrogate pair.
        let source_text = "let 🎉x = target();";
        // Target file position is on line 42, column 30 — far past `source_text`.
        let target_range = lsp_types::Range::new(
            lsp_types::Position::new(42, 30),
            lsp_types::Position::new(42, 36),
        );
        let origin_range = lsp_types::Range::new(
            lsp_types::Position::new(0, 6), // after 🎉 (UTF-16 col 6 -> char col 5)
            lsp_types::Position::new(0, 7),
        );
        let response = GotoDefinitionResponse::Link(vec![
            LocationLink {
                origin_selection_range: Some(origin_range),
                target_uri: target_uri.clone(),
                target_range,
                target_selection_range: target_range,
            },
            LocationLink {
                origin_selection_range: None,
                target_uri: source_uri.clone(),
                target_range: origin_range,
                target_selection_range: origin_range,
            },
        ]);

        let normalized = normalize_definition_response(response, &source_uri, source_text);
        assert_eq!(normalized.len(), 2);

        // Cross-file link: origin converted against source; target kept verbatim in UTF-16.
        assert_eq!(
            normalized[0].origin_selection_range,
            Some(lsp_types::Range::new(
                lsp_types::Position::new(0, 5),
                lsp_types::Position::new(0, 6),
            ))
        );
        assert_eq!(normalized[0].target_uri, target_uri);
        assert_eq!(normalized[0].target_range, target_range);
        assert_eq!(normalized[0].target_selection_range, target_range);

        // Same-file link: target converted against source text.
        assert_eq!(
            normalized[1].target_selection_range,
            lsp_types::Range::new(
                lsp_types::Position::new(0, 5),
                lsp_types::Position::new(0, 6),
            )
        );
    }

    #[test]
    fn apply_utf16_text_edits_handles_reverse_order_and_surrogate_pairs() {
        let text = "let 🎉foo = 1;\nlet bar = foo;\n";
        let edits = vec![
            // Line 0: `foo` starts after `let 🎉` (UTF-16 col 6..9).
            lsp_types::TextEdit {
                range: lsp_types::Range::new(
                    lsp_types::Position::new(0, 6),
                    lsp_types::Position::new(0, 9),
                ),
                new_text: "renamed".into(),
            },
            // Line 1: `foo` at col 10..13.
            lsp_types::TextEdit {
                range: lsp_types::Range::new(
                    lsp_types::Position::new(1, 10),
                    lsp_types::Position::new(1, 13),
                ),
                new_text: "renamed".into(),
            },
        ];
        assert_eq!(
            apply_utf16_text_edits(text, &edits),
            "let 🎉renamed = 1;\nlet bar = renamed;\n"
        );
    }

    #[test]
    fn parse_prepare_rename_handles_all_response_variants() {
        let text = "let 🎉alpha = 1;\n";
        let range = lsp_types::Range::new(
            lsp_types::Position::new(0, 6),
            lsp_types::Position::new(0, 11),
        );

        assert_eq!(
            parse_prepare_rename(PrepareRenameResponse::Range(range), text, 0),
            Some(RenamePreparation {
                placeholder: "alpha".into(),
                range,
            })
        );
        assert_eq!(
            parse_prepare_rename(
                PrepareRenameResponse::RangeWithPlaceholder {
                    range,
                    placeholder: "custom".into(),
                },
                text,
                0,
            ),
            Some(RenamePreparation {
                placeholder: "custom".into(),
                range,
            })
        );
        let offset_inside_alpha = text.find("alpha").unwrap() + 2;
        assert_eq!(
            parse_prepare_rename(
                PrepareRenameResponse::DefaultBehavior {
                    default_behavior: true,
                },
                text,
                offset_inside_alpha,
            ),
            Some(RenamePreparation {
                placeholder: "alpha".into(),
                range,
            })
        );
        assert_eq!(
            parse_prepare_rename(
                PrepareRenameResponse::DefaultBehavior {
                    default_behavior: false,
                },
                text,
                offset_inside_alpha,
            ),
            None
        );
    }

    #[gpui_kit::test]
    fn completion_triggers_honor_server_advertised_characters(cx: &mut gpui_kit::TestAppContext) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a test runtime");
        let (client, _peer) = runtime.block_on(async {
            let (client_stream, peer) = tokio::io::duplex(1024);
            (
                astrolith_lsp::Client::connect(client_stream, uri("file:///project"))
                    .await
                    .expect("an in-memory client"),
                peer,
            )
        });
        let provider = LspProvider {
            handle: client.handle(),
            uri: uri("file:///project/src/style.css"),
            trigger_characters: vec![":".into(), ".".into()],
            completions: CompletionGate::default(),
        };
        cx.update(|cx| {
            assert!(provider.is_completion_trigger(0, ":", cx));
            assert!(provider.is_completion_trigger(0, ".", cx));
            assert!(provider.is_completion_trigger(0, "a", cx));
            assert!(provider.is_completion_trigger(0, "_", cx));
            assert!(!provider.is_completion_trigger(0, " ", cx));
            assert!(!provider.is_completion_trigger(0, ";", cx));
        });
    }

    #[gpui_kit::test]
    async fn rapid_typed_completions_send_only_the_newest_request(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let gate = CompletionGate::default();
        let sent = Arc::new(AtomicUsize::new(0));
        let executor = cx.executor();
        let first = gate.claim();
        let second = gate.claim();
        let mut tasks = Vec::new();
        for claim in [first, second] {
            let gate = gate.clone();
            let sent = sent.clone();
            let executor = executor.clone();
            let timer = executor.clone();
            tasks.push(executor.spawn(async move {
                if complete_after_debounce(&timer, &gate, claim, COMPLETION_DEBOUNCE).await {
                    sent.fetch_add(1, Ordering::SeqCst);
                }
            }));
        }
        cx.executor().advance_clock(COMPLETION_DEBOUNCE * 2);
        cx.run_until_parked();
        assert_eq!(
            sent.load(Ordering::SeqCst),
            1,
            "a keystroke burst must send one completion request"
        );
        drop(tasks);
    }

    #[gpui_kit::test]
    async fn an_explicit_completion_sends_without_waiting(cx: &mut gpui_kit::TestAppContext) {
        let gate = CompletionGate::default();
        let sent = Arc::new(AtomicUsize::new(0));
        let claim = gate.claim();
        let executor = cx.executor();
        let send = {
            let gate = gate.clone();
            let sent = sent.clone();
            let executor = executor.clone();
            let timer = executor.clone();
            executor.spawn(async move {
                if complete_after_debounce(&timer, &gate, claim, Duration::ZERO).await {
                    sent.fetch_add(1, Ordering::SeqCst);
                }
            })
        };
        send.await;
        assert_eq!(
            sent.load(Ordering::SeqCst),
            1,
            "an invoked completion must not wait for the debounce"
        );
    }

    struct FakeHandle(Arc<AtomicUsize>);

    impl ShutdownSignal for FakeHandle {
        fn request_shutdown(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct FakeClient(Arc<AtomicBool>);

    impl Drop for FakeClient {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[gpui_kit::test]
    async fn stopping_requests_shutdown_without_waiting_for_the_server(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let requests = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let started = Instant::now();
        let task = release_after_shutdown(
            &FakeHandle(requests.clone()),
            FakeClient(dropped.clone()),
            cx.executor(),
            Duration::from_secs(30),
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "the caller must not wait for the grace period"
        );
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        assert!(
            !dropped.load(Ordering::SeqCst),
            "the client must outlive the caller for the grace period"
        );
        drop(task);
        cx.run_until_parked();
        assert!(
            dropped.load(Ordering::SeqCst),
            "dropping the grace task releases the client"
        );
    }

    #[gpui_kit::test]
    async fn the_client_is_dropped_once_the_grace_period_expires(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let requests = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let _task = release_after_shutdown(
            &FakeHandle(requests.clone()),
            FakeClient(dropped.clone()),
            cx.executor(),
            Duration::from_millis(10),
        );
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
        assert!(dropped.load(Ordering::SeqCst));
    }
}
