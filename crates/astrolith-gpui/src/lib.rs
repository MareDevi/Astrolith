//! Native application shell and its application-owned preferences.
rust_i18n::i18n!("locales", fallback = "en");

/// Register application translations with GPUI Kit before component startup.
pub fn extend_i18n() {
    use gpui_kit::component as gpui_component;
    rust_i18n::extend!(gpui_component);
}

/// Translate one application message into an owned string.
///
/// GPUI shared strings and element text take owned values, so every UI site
/// uses this instead of calling `rust_i18n::t!` and converting by hand.
macro_rules! tr {
    ($($arg:tt)*) => {
        rust_i18n::t!($($arg)*).to_string()
    };
}

mod command_palette;
mod commands;
mod desktop_actions;
mod drag_drop;
mod editor;
mod file;
mod file_browser;
pub mod frontmatter;
mod help;
mod http;
mod ide;
mod layout;
mod preferences;
mod preview;
mod project_discovery;
mod recent_projects;
mod runtime;
mod settings;
mod shell;
mod single_instance;
mod terminal;
pub mod theme;
mod ui;
mod update;
mod url_scheme;
pub use shell::open;

#[cfg(test)]
pub(crate) fn open_test_window<V: gpui_kit::Render>(
    cx: &mut gpui_kit::TestAppContext,
    options: gpui_kit::WindowOptions,
    build: impl FnOnce(&mut gpui_kit::Window, &mut gpui_kit::App) -> gpui_kit::Entity<V> + 'static,
) -> (gpui_kit::AnyWindowHandle, gpui_kit::Entity<V>) {
    let task = cx.update(|cx| gpui_kit::open_window(options, cx, build));
    cx.foreground_executor()
        .block_test(task)
        .expect("open test window")
}
