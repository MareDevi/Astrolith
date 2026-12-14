//! 4-tier language server discovery.
//!
//! Discovery checks locations in strict precedence order:
//! 1. Project and ancestor `node_modules/.bin` (workspace hoisting)
//! 2. Project-local `mise` (`mise which <name>` when a mise config exists)
//! 3. System `PATH`
//! 4. Managed XDG LSP directory (`<managed_lsp_dir>/node_modules/.bin`)
//!
//! Discovery never installs or downloads anything implicitly.

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::Stdio,
};

use serde_json::{Value, json};

use crate::language::LanguageId;

const MISE_CONFIG_FILES: &[&str] = &[
    "mise.toml",
    ".mise.toml",
    "mise.local.toml",
    ".mise.local.toml",
    ".tool-versions",
];

/// A resolved server command ready to spawn for one project.
#[derive(Clone, Debug, PartialEq)]
pub struct ServerSpec {
    /// Stable server identity reported in logs.
    pub server_id: &'static str,
    /// Executable to run.
    pub command: PathBuf,
    /// Arguments, already including the server's fixed `--stdio`.
    pub args: Vec<OsString>,
    /// Canonical project root; also the server's workspace folder.
    pub root: PathBuf,
    /// Language this server was resolved for.
    pub language: LanguageId,
    /// Optional server-specific `initializationOptions` sent during `initialize`.
    pub initialization_options: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiscoveryError {
    /// The language has no language server (for example Markdown).
    Unsupported(LanguageId),
    /// The project root could not be canonicalized.
    InvalidRoot { root: PathBuf, message: String },
    /// No server executable was found in the project, `mise`, `PATH`, or managed storage.
    NotFound {
        language: LanguageId,
        binaries: &'static [&'static str],
    },
}

impl std::fmt::Display for DiscoveryError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(language) => {
                write!(formatter, "no language server is defined for {language:?}")
            }
            Self::InvalidRoot { root, message } => write!(
                formatter,
                "could not resolve the project root {}: {message}",
                root.display()
            ),
            Self::NotFound { language, binaries } => write!(
                formatter,
                "no {:?} language server found (looked for {})",
                language,
                binaries.join(", ")
            ),
        }
    }
}

impl std::error::Error for DiscoveryError {}

/// Find and describe the server for `language` in `root`.
pub fn discover(root: &Path, language: LanguageId) -> Result<ServerSpec, DiscoveryError> {
    let managed_dir = crate::install::managed_lsp_dir().ok();
    discover_with_managed_dir(root, language, managed_dir.as_deref())
}

/// Find and describe the server for `language` in `root`, using an explicit
/// managed LSP directory for tier-4 lookup and `astro-ls` `tsdk` fallback.
pub fn discover_with_managed_dir(
    root: &Path,
    language: LanguageId,
    managed_dir: Option<&Path>,
) -> Result<ServerSpec, DiscoveryError> {
    let paths = env_paths();
    let mise = find_mise_binary();
    discover_in_environment(root, language, managed_dir, &paths, mise.as_deref())
}

fn discover_in_environment(
    root: &Path,
    language: LanguageId,
    managed_dir: Option<&Path>,
    path_dirs: &[PathBuf],
    mise_binary: Option<&Path>,
) -> Result<ServerSpec, DiscoveryError> {
    let server = language
        .server()
        .ok_or(DiscoveryError::Unsupported(language))?;
    let root = root
        .canonicalize()
        .map_err(|error| DiscoveryError::InvalidRoot {
            root: root.to_path_buf(),
            message: error.to_string(),
        })?;

    // Tier 1: Project & ancestor node_modules/.bin
    for directory in root.ancestors() {
        let bin = directory.join("node_modules").join(".bin");
        for name in server.binaries {
            if let Some(path) = find_executable(&bin, name) {
                return Ok(spec(
                    server.id,
                    path,
                    server.args,
                    root,
                    language,
                    managed_dir,
                ));
            }
        }
    }

    // Tier 2: Project-local mise
    if has_mise_config(&root)
        && let Some(mise) = mise_binary
    {
        for name in server.binaries {
            if let Some(path) = find_via_mise(mise, &root, name) {
                return Ok(spec(
                    server.id,
                    path,
                    server.args,
                    root,
                    language,
                    managed_dir,
                ));
            }
        }
    }

    // Tier 3: System PATH
    for name in server.binaries {
        if let Some(path) = find_in_paths(name, path_dirs) {
            return Ok(spec(
                server.id,
                path,
                server.args,
                root,
                language,
                managed_dir,
            ));
        }
    }

    // Tier 4: Managed XDG LSP directory
    if let Some(managed_dir) = managed_dir {
        let bin = managed_dir.join("node_modules").join(".bin");
        for name in server.binaries {
            if let Some(path) = find_executable(&bin, name) {
                return Ok(spec(
                    server.id,
                    path,
                    server.args,
                    root,
                    language,
                    Some(managed_dir),
                ));
            }
        }
    }

    Err(DiscoveryError::NotFound {
        language,
        binaries: server.binaries,
    })
}

fn spec(
    id: &'static str,
    command: PathBuf,
    args: &'static [&'static str],
    root: PathBuf,
    language: LanguageId,
    managed_dir: Option<&Path>,
) -> ServerSpec {
    let initialization_options = if id == "astro" {
        find_typescript_sdk(&root, managed_dir)
            .map(|tsdk| json!({ "typescript": { "tsdk": tsdk.to_string_lossy() } }))
    } else {
        None
    };

    #[cfg(windows)]
    {
        let is_script = command
            .extension()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|extension| {
                extension.eq_ignore_ascii_case("cmd") || extension.eq_ignore_ascii_case("bat")
            });
        if is_script {
            let mut resolved: Vec<OsString> = vec![OsString::from("/C"), command.into()];
            resolved.extend(args.iter().map(OsString::from));
            return ServerSpec {
                server_id: id,
                command: PathBuf::from("cmd"),
                args: resolved,
                root,
                language,
                initialization_options,
            };
        }
    }
    ServerSpec {
        server_id: id,
        command,
        args: args.iter().map(OsString::from).collect(),
        root,
        language,
        initialization_options,
    }
}

/// Find the TypeScript SDK directory (`node_modules/typescript/lib`) in `root`
/// or an ancestor workspace directory, falling back to the managed LSP
/// directory when available.
fn find_typescript_sdk(root: &Path, managed_dir: Option<&Path>) -> Option<PathBuf> {
    root.ancestors()
        .map(|directory| {
            directory
                .join("node_modules")
                .join("typescript")
                .join("lib")
        })
        .find(|candidate| candidate.is_dir())
        .or_else(|| {
            managed_dir
                .map(|directory| {
                    directory
                        .join("node_modules")
                        .join("typescript")
                        .join("lib")
                })
                .filter(|candidate| candidate.is_dir())
        })
}

pub(crate) fn env_paths() -> Vec<PathBuf> {
    std::env::var_os("PATH")
        .map(|value| std::env::split_paths(&value).collect())
        .unwrap_or_default()
}

pub(crate) fn has_mise_config(root: &Path) -> bool {
    root.ancestors().any(|directory| {
        MISE_CONFIG_FILES
            .iter()
            .any(|name| directory.join(name).is_file())
    })
}

pub(crate) fn find_mise_binary() -> Option<PathBuf> {
    let paths = env_paths();
    if let Some(mise) = find_in_paths("mise", &paths) {
        return Some(mise);
    }
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)?;
    find_executable(&home.join(".local/bin"), "mise")
}

pub(crate) fn find_via_mise(mise_binary: &Path, root: &Path, name: &str) -> Option<PathBuf> {
    let output = std::process::Command::new(mise_binary)
        .args(["which", name])
        .current_dir(root)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let resolved = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    is_executable(&resolved).then_some(resolved)
}

/// Look for an executable in one directory.
pub(crate) fn find_executable(directory: &Path, name: &str) -> Option<PathBuf> {
    for candidate in candidates(name) {
        let path = directory.join(candidate);
        if is_executable(&path) {
            return Some(path);
        }
    }
    None
}

pub(crate) fn find_in_paths(name: &str, paths: &[PathBuf]) -> Option<PathBuf> {
    for candidate in candidates(name) {
        for directory in paths {
            let path = directory.join(&candidate);
            if is_executable(&path) {
                return Some(path);
            }
        }
    }
    None
}

fn candidates(name: &str) -> Vec<String> {
    #[cfg(windows)]
    {
        vec![
            format!("{name}.cmd"),
            format!("{name}.exe"),
            format!("{name}.bat"),
            name.to_owned(),
        ]
    }
    #[cfg(not(windows))]
    {
        vec![name.to_owned()]
    }
}

pub(crate) fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[cfg(unix)]
    fn executable_with_body(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).unwrap();
    }

    #[cfg(unix)]
    fn executable(path: &Path) {
        executable_with_body(path, "#!/bin/sh\n");
    }

    #[cfg(not(unix))]
    fn executable(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "").unwrap();
    }

    #[test]
    fn finds_a_project_local_astro_server() {
        let project = tempfile::tempdir().unwrap();
        let bin = project.path().join("node_modules/.bin/astro-ls");
        executable(&bin);
        let spec = discover_with_managed_dir(project.path(), LanguageId::Astro, None).unwrap();
        assert_eq!(spec.server_id, "astro");
        assert_eq!(spec.command, bin.canonicalize().unwrap());
        assert_eq!(spec.args, [OsString::from("--stdio")]);
        assert_eq!(spec.root, project.path().canonicalize().unwrap());
        assert_eq!(spec.initialization_options, None);
    }

    #[test]
    fn populates_astro_tsdk_from_project_or_ancestor_node_modules() {
        let workspace = tempfile::tempdir().unwrap();
        let bin = workspace.path().join("node_modules/.bin/astro-ls");
        executable(&bin);
        let hoisted_tsdk = workspace.path().join("node_modules/typescript/lib");
        fs::create_dir_all(&hoisted_tsdk).unwrap();

        let project = workspace.path().join("apps/site");
        fs::create_dir_all(&project).unwrap();

        let spec = discover_with_managed_dir(&project, LanguageId::Astro, None).unwrap();
        let expected_hoisted = hoisted_tsdk.canonicalize().unwrap();
        assert_eq!(
            spec.initialization_options,
            Some(json!({
                "typescript": {
                    "tsdk": expected_hoisted.to_string_lossy(),
                }
            }))
        );

        let local_tsdk = project.join("node_modules/typescript/lib");
        fs::create_dir_all(&local_tsdk).unwrap();
        let spec = discover_with_managed_dir(&project, LanguageId::Astro, None).unwrap();
        let expected_local = local_tsdk.canonicalize().unwrap();
        assert_eq!(
            spec.initialization_options,
            Some(json!({
                "typescript": {
                    "tsdk": expected_local.to_string_lossy(),
                }
            }))
        );

        let ts_bin = workspace
            .path()
            .join("node_modules/.bin/typescript-language-server");
        executable(&ts_bin);
        let ts_spec = discover_with_managed_dir(&project, LanguageId::TypeScript, None).unwrap();
        assert_eq!(ts_spec.initialization_options, None);
    }

    #[test]
    fn falls_back_to_managed_dir_and_managed_astro_tsdk() {
        let project = tempfile::tempdir().unwrap();
        let managed = tempfile::tempdir().unwrap();
        let managed_bin = managed.path().join("node_modules/.bin/astro-ls");
        let managed_tsdk = managed.path().join("node_modules/typescript/lib");
        executable(&managed_bin);
        fs::create_dir_all(&managed_tsdk).unwrap();

        let spec = discover_in_environment(
            project.path(),
            LanguageId::Astro,
            Some(managed.path()),
            &[],
            None,
        )
        .unwrap();
        assert_eq!(spec.command, managed_bin);
        assert_eq!(
            spec.initialization_options,
            Some(json!({
                "typescript": {
                    "tsdk": managed_tsdk.to_string_lossy(),
                }
            }))
        );

        // Project-local TypeScript SDK takes precedence over managed tsdk.
        let project_tsdk = project.path().join("node_modules/typescript/lib");
        fs::create_dir_all(&project_tsdk).unwrap();
        let spec = discover_in_environment(
            project.path(),
            LanguageId::Astro,
            Some(managed.path()),
            &[],
            None,
        )
        .unwrap();
        let expected_project_tsdk = project_tsdk.canonicalize().unwrap();
        assert_eq!(
            spec.initialization_options,
            Some(json!({
                "typescript": {
                    "tsdk": expected_project_tsdk.to_string_lossy(),
                }
            }))
        );
    }

    #[cfg(unix)]
    #[test]
    fn enforces_four_tier_discovery_precedence() {
        let project = tempfile::tempdir().unwrap();
        let mise_tool_dir = tempfile::tempdir().unwrap();
        let path_dir = tempfile::tempdir().unwrap();
        let managed_dir = tempfile::tempdir().unwrap();

        let tier4_bin = managed_dir.path().join("node_modules/.bin/svelteserver");
        executable(&tier4_bin);

        // Only tier 4 present.
        let spec = discover_in_environment(
            project.path(),
            LanguageId::Svelte,
            Some(managed_dir.path()),
            &[],
            None,
        )
        .unwrap();
        assert_eq!(spec.command, tier4_bin);

        // Tier 3 (PATH) beats tier 4 (managed).
        let tier3_bin = path_dir.path().join("svelteserver");
        executable(&tier3_bin);
        let spec = discover_in_environment(
            project.path(),
            LanguageId::Svelte,
            Some(managed_dir.path()),
            &[path_dir.path().to_path_buf()],
            None,
        )
        .unwrap();
        assert_eq!(spec.command, tier3_bin);

        // Tier 2 (mise) only activates when a mise config exists in the project/ancestors.
        let tier2_bin = mise_tool_dir.path().join("svelteserver");
        executable(&tier2_bin);
        let fake_mise = mise_tool_dir.path().join("mise");
        executable_with_body(
            &fake_mise,
            &format!(
                "#!/bin/sh\nif [ \"$1\" = \"which\" ] && [ \"$2\" = \"svelteserver\" ]; then\n  printf '%s\\n' '{}'\n  exit 0\nfi\nexit 1\n",
                tier2_bin.display()
            ),
        );

        let without_config = discover_in_environment(
            project.path(),
            LanguageId::Svelte,
            Some(managed_dir.path()),
            &[path_dir.path().to_path_buf()],
            Some(&fake_mise),
        )
        .unwrap();
        assert_eq!(without_config.command, tier3_bin);

        fs::write(project.path().join("mise.toml"), "[tools]\n").unwrap();
        let with_config = discover_in_environment(
            project.path(),
            LanguageId::Svelte,
            Some(managed_dir.path()),
            &[path_dir.path().to_path_buf()],
            Some(&fake_mise),
        )
        .unwrap();
        assert_eq!(with_config.command, tier2_bin);

        // Tier 1 (project node_modules/.bin) beats tier 2 (mise).
        let tier1_bin = project.path().join("node_modules/.bin/svelteserver");
        executable(&tier1_bin);
        let spec = discover_in_environment(
            project.path(),
            LanguageId::Svelte,
            Some(managed_dir.path()),
            &[path_dir.path().to_path_buf()],
            Some(&fake_mise),
        )
        .unwrap();
        assert_eq!(spec.command, tier1_bin.canonicalize().unwrap());
    }

    #[test]
    fn finds_a_hoisted_server_above_the_project() {
        let workspace = tempfile::tempdir().unwrap();
        let bin = workspace
            .path()
            .join("node_modules/.bin/typescript-language-server");
        executable(&bin);
        let project = workspace.path().join("apps/site");
        fs::create_dir_all(&project).unwrap();
        let spec = discover_with_managed_dir(&project, LanguageId::TypeScript, None).unwrap();
        assert_eq!(spec.command, bin.canonicalize().unwrap());
    }

    #[test]
    fn reports_a_missing_server_with_its_candidates() {
        let project = tempfile::tempdir().unwrap();
        let error = discover_in_environment(project.path(), LanguageId::Svelte, None, &[], None)
            .unwrap_err();
        assert_eq!(
            error,
            DiscoveryError::NotFound {
                language: LanguageId::Svelte,
                binaries: &["svelteserver"],
            }
        );
        assert!(error.to_string().contains("svelteserver"));
    }

    #[test]
    fn reports_languages_without_a_server() {
        let project = tempfile::tempdir().unwrap();
        assert_eq!(
            discover_with_managed_dir(project.path(), LanguageId::Markdown, None),
            Err(DiscoveryError::Unsupported(LanguageId::Markdown))
        );
    }

    #[test]
    fn explains_an_unreadable_root() {
        let missing = std::env::temp_dir().join("astrolith-lsp-missing-root");
        let error = discover_with_managed_dir(&missing, LanguageId::Astro, None).unwrap_err();
        assert!(matches!(error, DiscoveryError::InvalidRoot { .. }));
    }

    #[test]
    fn finds_an_executable_in_explicit_paths() {
        let directory = tempfile::tempdir().unwrap();
        let bin = directory.path().join("astro-ls");
        executable(&bin);
        assert_eq!(
            find_in_paths("astro-ls", &[directory.path().to_path_buf()]),
            Some(bin)
        );
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_non_executable_file() {
        let directory = tempfile::tempdir().unwrap();
        let bin = directory.path().join("astro-ls");
        fs::create_dir_all(&directory).unwrap();
        fs::write(&bin, "").unwrap();
        assert!(find_in_paths("astro-ls", &[directory.path().to_path_buf()]).is_none());
    }
}
