//! Language-server client for the Build mode code editor.
//!
//! This crate is GUI-free service code: it discovers language servers across
//! project-local, `mise`, `PATH`, and managed XDG storage, speaks LSP over
//! their stdio pipes, exposes an explicit managed server installer, and
//! provides a small command / event API. The GPUI layer owns presentation and
//! never blocks on a server.
//!
//! Supported servers cover the usual Astro toolchain: `astro-ls`,
//! `typescript-language-server`, the VS Code JSON/CSS/HTML servers,
//! `svelteserver` and `vue-language-server`. A language with no installed
//! server is reported as [`DiscoveryError::NotFound`]; the editor then stays a
//! plain syntax-highlighted buffer.

pub mod client;
pub mod discovery;
pub mod framing;
pub mod install;
pub mod language;
pub mod position;

pub use client::{
    Client, ClientError, ClientHandle, DEFAULT_REQUEST_TIMEOUT, Event, SpawnSpec,
    code_action_params, code_action_params_with_diagnostics, completion_params, definition_params,
    document_symbol_params, formatting_params, hover_params, methods, prepare_rename_params,
    range_offsets, references_params, rename_params, uri_from_path,
};
pub use discovery::{DiscoveryError, ServerSpec, discover, discover_with_managed_dir};
pub use install::{
    InstallError, InstallPlan, PackageManager, detect_package_manager, install_plan,
    install_server, managed_lsp_dir, resolve_package_manager,
};
pub use language::{LanguageId, ServerDef};
pub use position::{
    char_position_to_offset, char_position_to_utf16, convert_positions, offset_to_position,
    position_to_offset, utf16_position_to_char, utf16_range_to_byte_range,
    utf16_range_to_char_range,
};
