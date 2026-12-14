//! XDG-compliant managed language server storage, project package-manager
//! detection, and explicit server installation.
//!
//! Nothing here runs implicitly during discovery. Callers inspect an
//! [`InstallPlan`] and invoke [`install_server`] only on explicit user action.

use std::{
    io,
    path::{Path, PathBuf},
    process::Stdio,
};

use serde_json::Value;

use crate::{discovery, language::LanguageId};

/// Supported JavaScript package managers for managed LSP installation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackageManager {
    Pnpm,
    Bun,
    Yarn,
    Npm,
}

impl PackageManager {
    const ALL: [Self; 4] = [Self::Pnpm, Self::Bun, Self::Yarn, Self::Npm];

    /// Executable name for this package manager.
    pub fn binary_name(self) -> &'static str {
        match self {
            Self::Pnpm => "pnpm",
            Self::Bun => "bun",
            Self::Yarn => "yarn",
            Self::Npm => "npm",
        }
    }

    /// Lowercase identifier for display and logs.
    pub fn as_str(self) -> &'static str {
        self.binary_name()
    }

    fn parse_name(name: &str) -> Option<Self> {
        let base = name.split('@').next()?.trim();
        if base.eq_ignore_ascii_case("pnpm") {
            Some(Self::Pnpm)
        } else if base.eq_ignore_ascii_case("bun") {
            Some(Self::Bun)
        } else if base.eq_ignore_ascii_case("yarn") {
            Some(Self::Yarn)
        } else if base.eq_ignore_ascii_case("npm") {
            Some(Self::Npm)
        } else {
            None
        }
    }
}

impl std::fmt::Display for PackageManager {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Description of the packages, package manager, and managed directory for
/// installing one language server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallPlan {
    pub server_id: &'static str,
    pub language: LanguageId,
    pub packages: &'static [&'static str],
    pub target_dir: PathBuf,
    pub package_manager: Option<PackageManager>,
}

/// Errors returned while planning or executing a managed server installation.
#[derive(Debug)]
pub enum InstallError {
    Unsupported(LanguageId),
    NoDataDir(String),
    PackageManagerNotFound,
    Io(String),
    CommandFailed {
        manager: PackageManager,
        status: Option<i32>,
        stderr: String,
    },
}

impl std::fmt::Display for InstallError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(language) => {
                write!(
                    formatter,
                    "no managed language server is defined for {language:?}"
                )
            }
            Self::NoDataDir(message) => {
                write!(
                    formatter,
                    "could not resolve managed LSP directory: {message}"
                )
            }
            Self::PackageManagerNotFound => write!(
                formatter,
                "no supported package manager (pnpm, bun, yarn, or npm) was found"
            ),
            Self::Io(message) => write!(formatter, "managed LSP installation I/O error: {message}"),
            Self::CommandFailed {
                manager,
                status,
                stderr,
            } => {
                let code = status
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "terminated by signal".to_owned());
                if stderr.is_empty() {
                    write!(formatter, "{manager} install failed (exit status {code})")
                } else {
                    write!(
                        formatter,
                        "{manager} install failed (exit status {code}): {stderr}"
                    )
                }
            }
        }
    }
}

impl std::error::Error for InstallError {}

/// Resolve the XDG-compliant (or platform-native) directory for managed LSP
/// installations.
pub fn managed_lsp_dir() -> io::Result<PathBuf> {
    let override_dir = env_path("ASTROLITH_LSP_DIR");
    #[cfg(target_os = "windows")]
    let data_home = env_path("LOCALAPPDATA");
    #[cfg(not(target_os = "windows"))]
    let data_home = env_path("XDG_DATA_HOME");
    let home = env_path("HOME");
    resolve_managed_lsp_dir(override_dir, data_home, home)
}

/// Pure path resolver backing [`managed_lsp_dir`].
pub(crate) fn resolve_managed_lsp_dir(
    override_dir: Option<PathBuf>,
    xdg_data_home: Option<PathBuf>,
    home: Option<PathBuf>,
) -> io::Result<PathBuf> {
    if let Some(dir) = override_dir {
        if dir.is_absolute() {
            return Ok(dir);
        }
        return Err(io::Error::other(
            "ASTROLITH_LSP_DIR must be an absolute path",
        ));
    }

    #[cfg(target_os = "macos")]
    {
        let _ = xdg_data_home;
        if let Some(home) = home.filter(|path| path.is_absolute()) {
            return Ok(home.join("Library/Application Support/astrolith/lsp"));
        }
        Err(io::Error::other(
            "HOME must be set to an absolute path to resolve the managed LSP directory",
        ))
    }

    #[cfg(target_os = "windows")]
    {
        let _ = home;
        if let Some(local) = xdg_data_home.filter(|path| path.is_absolute()) {
            return Ok(local.join("astrolith/lsp"));
        }
        Err(io::Error::other(
            "LOCALAPPDATA must be set to an absolute path to resolve the managed LSP directory",
        ))
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        if let Some(xdg) = xdg_data_home.filter(|path| path.is_absolute()) {
            return Ok(xdg.join("astrolith/lsp"));
        }
        if let Some(home) = home.filter(|path| path.is_absolute()) {
            return Ok(home.join(".local/share/astrolith/lsp"));
        }
        Err(io::Error::other(
            "neither XDG_DATA_HOME nor HOME is set to an absolute path",
        ))
    }
}

/// Detect the package manager configured for `root` by walking `root` and its
/// ancestors.
///
/// In each directory, `package.json`'s `"packageManager"` field takes priority
/// over lockfiles in the same directory.
pub fn detect_package_manager(root: &Path) -> Option<PackageManager> {
    const LOCKFILES: &[(&str, PackageManager)] = &[
        ("pnpm-lock.yaml", PackageManager::Pnpm),
        ("bun.lock", PackageManager::Bun),
        ("bun.lockb", PackageManager::Bun),
        ("yarn.lock", PackageManager::Yarn),
        ("package-lock.json", PackageManager::Npm),
        ("npm-shrinkwrap.json", PackageManager::Npm),
    ];

    for directory in root.ancestors() {
        if let Some(manager) = package_manager_from_manifest(&directory.join("package.json")) {
            return Some(manager);
        }
        for &(lockfile, manager) in LOCKFILES {
            if directory.join(lockfile).is_file() {
                return Some(manager);
            }
        }
    }
    None
}

/// Resolve the preferred installed package manager and its executable path.
///
/// Checks the project's detected package manager first (when `root` is given),
/// then falls back through `pnpm`, `bun`, `yarn`, and `npm`. For each
/// candidate, checks project-local `mise which <pm>`, `PATH`, and XDG `mise`
/// shims.
pub fn resolve_package_manager(root: Option<&Path>) -> Option<(PackageManager, PathBuf)> {
    let preferred = root.and_then(detect_package_manager);
    resolve_package_manager_with_preference(preferred, root)
}

fn resolve_package_manager_with_preference(
    preferred: Option<PackageManager>,
    root: Option<&Path>,
) -> Option<(PackageManager, PathBuf)> {
    let path_dirs = discovery::env_paths();
    let shims_dirs = mise_shims_dirs();
    let mise_context = root
        .filter(|dir| discovery::has_mise_config(dir))
        .and_then(|dir| discovery::find_mise_binary().map(|mise| (mise, dir)));

    for candidate in candidate_order(preferred) {
        let name = candidate.binary_name();
        if let Some((mise, dir)) = &mise_context
            && let Some(binary) = discovery::find_via_mise(mise, dir, name)
        {
            return Some((candidate, binary));
        }
        if let Some(binary) = discovery::find_in_paths(name, &path_dirs) {
            return Some((candidate, binary));
        }
        for shims_dir in &shims_dirs {
            if let Some(binary) = discovery::find_executable(shims_dir, name) {
                return Some((candidate, binary));
            }
        }
    }

    None
}

fn candidate_order(preferred: Option<PackageManager>) -> Vec<PackageManager> {
    let mut order = Vec::with_capacity(PackageManager::ALL.len());
    if let Some(manager) = preferred {
        order.push(manager);
    }
    for manager in PackageManager::ALL {
        if !order.contains(&manager) {
            order.push(manager);
        }
    }
    order
}

/// Build the installation plan for `language` targeting [`managed_lsp_dir`].
pub fn install_plan(
    language: LanguageId,
    project_root: Option<&Path>,
) -> Result<InstallPlan, InstallError> {
    let server = language
        .server()
        .ok_or(InstallError::Unsupported(language))?;
    let target_dir =
        managed_lsp_dir().map_err(|error| InstallError::NoDataDir(error.to_string()))?;
    let package_manager = resolve_package_manager(project_root)
        .map(|(manager, _)| manager)
        .or_else(|| project_root.and_then(detect_package_manager));
    Ok(InstallPlan {
        server_id: server.id,
        language,
        packages: server.packages,
        target_dir,
        package_manager,
    })
}

/// Install the packages described by `plan` into `plan.target_dir` using the
/// resolved package manager.
///
/// Returns the managed `node_modules/.bin` directory on success.
pub async fn install_server(
    plan: &InstallPlan,
    project_root: Option<&Path>,
) -> Result<PathBuf, InstallError> {
    let preferred = plan.package_manager;
    let root = project_root.map(Path::to_path_buf);
    let (manager, binary) = tokio::task::spawn_blocking(move || {
        let preferred = preferred.or_else(|| root.as_deref().and_then(detect_package_manager));
        resolve_package_manager_with_preference(preferred, root.as_deref())
    })
    .await
    .map_err(|error| InstallError::Io(error.to_string()))?
    .ok_or(InstallError::PackageManagerNotFound)?;

    let target_dir = plan.target_dir.clone();
    tokio::task::spawn_blocking(move || prepare_target_dir(&target_dir))
        .await
        .map_err(|error| InstallError::Io(error.to_string()))??;

    let mut command = tokio::process::Command::new(&binary);
    match manager {
        PackageManager::Pnpm | PackageManager::Bun | PackageManager::Yarn => {
            command.arg("add").args(plan.packages);
        }
        PackageManager::Npm => {
            command
                .args(["install", "--no-audit", "--no-fund", "--prefix"])
                .arg(&plan.target_dir)
                .args(plan.packages);
        }
    }

    let output = command
        .current_dir(&plan.target_dir)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|error| InstallError::Io(error.to_string()))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(InstallError::CommandFailed {
            manager,
            status: output.status.code(),
            stderr,
        });
    }

    Ok(plan.target_dir.join("node_modules").join(".bin"))
}

fn package_manager_from_manifest(manifest_path: &Path) -> Option<PackageManager> {
    let content = std::fs::read_to_string(manifest_path).ok()?;
    let json: Value = serde_json::from_str(&content).ok()?;
    let field = json.get("packageManager")?.as_str()?;
    PackageManager::parse_name(field)
}

fn prepare_target_dir(target_dir: &Path) -> Result<(), InstallError> {
    std::fs::create_dir_all(target_dir).map_err(|error| InstallError::Io(error.to_string()))?;

    let manifest = target_dir.join("package.json");
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&manifest)
    {
        Ok(mut file) => {
            use io::Write;
            file.write_all(b"{\"private\":true}\n")
                .map_err(|error| InstallError::Io(error.to_string()))?;
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(InstallError::Io(error.to_string())),
    }

    Ok(())
}

fn mise_shims_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(xdg) = env_path("XDG_DATA_HOME").filter(|path| path.is_absolute()) {
        dirs.push(xdg.join("mise").join("shims"));
    }
    if let Some(home) = env_path("HOME").filter(|path| path.is_absolute()) {
        dirs.push(home.join(".local/share/mise/shims"));
    }
    #[cfg(target_os = "windows")]
    if let Some(local) = env_path("LOCALAPPDATA").filter(|path| path.is_absolute()) {
        dirs.push(local.join("mise").join("shims"));
    }
    dirs
}

fn env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn resolve_managed_lsp_dir_prefers_explicit_absolute_override() {
        let override_dir = PathBuf::from("/opt/astrolith-lsp");
        let resolved = resolve_managed_lsp_dir(
            Some(override_dir.clone()),
            Some(PathBuf::from("/xdg/data")),
            Some(PathBuf::from("/home/tester")),
        )
        .unwrap();
        assert_eq!(resolved, override_dir);
    }

    #[test]
    fn resolve_managed_lsp_dir_rejects_relative_override() {
        let error = resolve_managed_lsp_dir(
            Some(PathBuf::from("relative/lsp")),
            Some(PathBuf::from("/xdg/data")),
            Some(PathBuf::from("/home/tester")),
        )
        .unwrap_err();
        assert!(error.to_string().contains("ASTROLITH_LSP_DIR"));
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    #[test]
    fn resolve_managed_lsp_dir_follows_xdg_and_home_fallback() {
        let from_xdg = resolve_managed_lsp_dir(
            None,
            Some(PathBuf::from("/xdg/data")),
            Some(PathBuf::from("/home/tester")),
        )
        .unwrap();
        assert_eq!(from_xdg, PathBuf::from("/xdg/data/astrolith/lsp"));

        // Relative XDG_DATA_HOME is invalid per the XDG Base Directory Spec and falls back to HOME.
        let from_home = resolve_managed_lsp_dir(
            None,
            Some(PathBuf::from("relative/xdg")),
            Some(PathBuf::from("/home/tester")),
        )
        .unwrap();
        assert_eq!(
            from_home,
            PathBuf::from("/home/tester/.local/share/astrolith/lsp")
        );

        let from_home_when_unset =
            resolve_managed_lsp_dir(None, None, Some(PathBuf::from("/home/tester"))).unwrap();
        assert_eq!(
            from_home_when_unset,
            PathBuf::from("/home/tester/.local/share/astrolith/lsp")
        );
    }

    #[test]
    fn detect_package_manager_prefers_manifest_field_over_lockfiles() {
        let project = tempfile::tempdir().unwrap();
        fs::write(project.path().join("package-lock.json"), "{}\n").unwrap();
        fs::write(
            project.path().join("package.json"),
            r#"{"packageManager":"pnpm@9.15.0"}"#,
        )
        .unwrap();

        assert_eq!(
            detect_package_manager(project.path()),
            Some(PackageManager::Pnpm)
        );
    }

    #[test]
    fn detect_package_manager_recognizes_lockfiles_and_ancestor_hoisting() {
        let cases = [
            ("pnpm-lock.yaml", PackageManager::Pnpm),
            ("bun.lock", PackageManager::Bun),
            ("bun.lockb", PackageManager::Bun),
            ("yarn.lock", PackageManager::Yarn),
            ("package-lock.json", PackageManager::Npm),
            ("npm-shrinkwrap.json", PackageManager::Npm),
        ];

        for (lockfile, expected) in cases {
            let workspace = tempfile::tempdir().unwrap();
            fs::write(workspace.path().join(lockfile), "").unwrap();
            let nested = workspace.path().join("apps/site");
            fs::create_dir_all(&nested).unwrap();

            assert_eq!(
                detect_package_manager(&nested),
                Some(expected),
                "lockfile {lockfile}"
            );
        }

        let empty = tempfile::tempdir().unwrap();
        assert_eq!(detect_package_manager(empty.path()), None);
    }

    #[test]
    fn install_plan_maps_supported_languages_and_rejects_markdown() {
        let astro = install_plan(LanguageId::Astro, None).unwrap();
        assert_eq!(astro.server_id, "astro");
        assert_eq!(astro.language, LanguageId::Astro);
        assert_eq!(astro.packages, ["@astrojs/language-server", "typescript"]);

        for language in [
            LanguageId::TypeScript,
            LanguageId::TypeScriptReact,
            LanguageId::JavaScript,
            LanguageId::JavaScriptReact,
        ] {
            let plan = install_plan(language, None).unwrap();
            assert_eq!(plan.server_id, "typescript");
            assert_eq!(plan.packages, ["typescript-language-server", "typescript"]);
        }

        for (language, expected_id) in [
            (LanguageId::Json, "json"),
            (LanguageId::Jsonc, "json"),
            (LanguageId::Css, "css"),
            (LanguageId::Scss, "css"),
            (LanguageId::Less, "css"),
            (LanguageId::Html, "html"),
        ] {
            let plan = install_plan(language, None).unwrap();
            assert_eq!(plan.server_id, expected_id);
            assert_eq!(plan.packages, ["vscode-langservers-extracted"]);
        }

        let svelte = install_plan(LanguageId::Svelte, None).unwrap();
        assert_eq!(svelte.server_id, "svelte");
        assert_eq!(svelte.packages, ["svelte-language-server"]);

        let vue = install_plan(LanguageId::Vue, None).unwrap();
        assert_eq!(vue.server_id, "vue");
        assert_eq!(vue.packages, ["@vue/language-server"]);

        assert!(matches!(
            install_plan(LanguageId::Markdown, None),
            Err(InstallError::Unsupported(LanguageId::Markdown))
        ));
    }
}
