//! Persistent Build-mode status bar.

use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme, Disableable, Selectable, Sizable, StyledExt,
    button::{Button, ButtonVariants},
    menu::{DropdownMenu, PopupMenuItem},
    spinner::Spinner,
    status_bar::StatusBar,
};
use gpui_kit::{
    AnyElement, App, IntoElement, SharedString, TestSupportExt, Window, div, prelude::*,
};

use crate::editor::session::{EditorStatusSnapshot, LspStatus};

/// Read-only snapshot rendered by the persistent Build-mode status bar.
pub(crate) struct BuildStatusBarData {
    pub git_branch: Option<String>,
    pub git_ahead: usize,
    pub git_behind: usize,
    pub git_dirty: usize,
    pub git_open: bool,
    pub error_count: usize,
    pub warning_count: usize,
    pub problems_open: bool,
    pub lsp_status: LspStatus,
    pub lsp_server_id: Option<&'static str>,
    pub editor: Option<EditorStatusSnapshot>,
    pub file_status: SharedString,
}

pub(crate) type StatusAction = Rc<dyn Fn(&mut Window, &mut App)>;
pub(crate) type IndentationAction = Rc<dyn Fn(usize, bool, &mut Window, &mut App)>;

/// Interactive callbacks wired by `Shell`.
pub(crate) struct BuildStatusBarActions {
    pub on_toggle_git: StatusAction,
    pub on_toggle_problems: StatusAction,
    pub on_restart_lsp: StatusAction,
    pub on_install_lsp: StatusAction,
    pub on_dismiss_status: StatusAction,
    pub on_go_to_line: StatusAction,
    pub on_set_indentation: IndentationAction,
    pub on_toggle_word_wrap: StatusAction,
}

/// Render the persistent Build-mode [`StatusBar`].
pub(crate) fn render_build_status_bar(
    data: BuildStatusBarData,
    actions: BuildStatusBarActions,
    cx: &App,
) -> AnyElement {
    let mono = cx.theme().mono_font_family.clone();
    let mut bar = StatusBar::new();

    // Left: Git branch
    if let Some(branch) = data.git_branch {
        let mut label = branch;
        if data.git_ahead > 0 || data.git_behind > 0 {
            label.push(' ');
            if data.git_ahead > 0 {
                label.push_str(&format!("+{}", data.git_ahead));
            }
            if data.git_behind > 0 {
                if data.git_ahead > 0 {
                    label.push('/');
                }
                label.push_str(&format!("-{}", data.git_behind));
            }
        }
        if data.git_dirty > 0 {
            label.push_str(&format!(" · {}", data.git_dirty));
        }
        let on_toggle_git = actions.on_toggle_git.clone();
        bar = bar.left(
            Button::new("status-bar-git")
                .xsmall()
                .ghost()
                .selected(data.git_open)
                .icon(IconName::GitBranch)
                .label(SharedString::from(label))
                .tooltip(tr!("shell.git.accessibility"))
                .on_click(move |_, window, cx| on_toggle_git(window, cx)),
        );
    }

    // Left: Problems summary
    {
        let problems_color = if data.error_count > 0 {
            cx.theme().danger
        } else if data.warning_count > 0 {
            cx.theme().warning
        } else {
            cx.theme().muted_foreground
        };
        let on_toggle_problems = actions.on_toggle_problems.clone();
        bar = bar.left(
            Button::new("status-bar-problems")
                .xsmall()
                .ghost()
                .selected(data.problems_open)
                .tooltip(tr!("commands.label.toggle_problems"))
                .on_click(move |_, window, cx| on_toggle_problems(window, cx))
                .child(
                    div()
                        .h_flex()
                        .items_center()
                        .gap_1()
                        .font_family(mono.clone())
                        .text_xs()
                        .text_color(problems_color)
                        .child(IconName::TriangleAlert)
                        .child(SharedString::from(format!(
                            "{} / {}",
                            data.error_count, data.warning_count
                        ))),
                ),
        );
    }

    // Left: LSP status (when a Build buffer is open)
    if data.editor.is_some() {
        let server_prefix = data.lsp_server_id.unwrap_or("LSP");
        match &data.lsp_status {
            LspStatus::Unavailable(reason) => {
                let on_install_lsp = actions.on_install_lsp.clone();
                let status_text = format!("{server_prefix}: {}", tr!("shell.ide.lsp_install"));
                let tooltip_text = format!("{reason} — {}", tr!("shell.ide.lsp_install_hint"));
                bar = bar.left(
                    Button::new("status-bar-lsp")
                        .xsmall()
                        .ghost()
                        .tooltip(SharedString::from(tooltip_text))
                        .on_click(move |_, window, cx| on_install_lsp(window, cx))
                        .child(
                            div()
                                .h_flex()
                                .items_center()
                                .gap_1()
                                .text_xs()
                                .text_color(cx.theme().info)
                                .child(IconName::Download)
                                .child(SharedString::from(status_text)),
                        ),
                );
            }
            LspStatus::Installing => {
                let status_text = format!("{server_prefix}: {}", tr!("shell.ide.lsp_installing"));
                bar = bar.left(
                    Button::new("status-bar-lsp")
                        .xsmall()
                        .ghost()
                        .disabled(true)
                        .tooltip(tr!("shell.ide.lsp_installing_hint"))
                        .child(
                            div()
                                .h_flex()
                                .items_center()
                                .gap_1()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(Spinner::new().xsmall())
                                .child(SharedString::from(status_text)),
                        ),
                );
            }
            other => {
                let (status_text, tooltip_text, tone_color) = match other {
                    LspStatus::Ready => (
                        format!("{server_prefix}: {}", tr!("shell.ide.lsp_ready")),
                        tr!("shell.ide.lsp_restart_hint"),
                        cx.theme().muted_foreground,
                    ),
                    LspStatus::Starting => (
                        format!("{server_prefix}: {}", tr!("shell.ide.lsp_starting")),
                        tr!("shell.ide.lsp_restart_hint"),
                        cx.theme().muted_foreground,
                    ),
                    LspStatus::Failed(reason) => (
                        format!("{server_prefix}: {}", tr!("shell.ide.lsp_failed")),
                        format!("{reason} — {}", tr!("shell.ide.lsp_restart_hint")),
                        cx.theme().danger,
                    ),
                    LspStatus::Exited(_) => (
                        format!("{server_prefix}: {}", tr!("shell.ide.lsp_offline")),
                        tr!("shell.ide.lsp_restart_hint"),
                        cx.theme().warning,
                    ),
                    LspStatus::Inactive | LspStatus::Unavailable(_) | LspStatus::Installing => (
                        format!("{server_prefix}: {}", tr!("shell.ide.lsp_offline")),
                        tr!("shell.ide.lsp_restart_hint"),
                        cx.theme().muted_foreground,
                    ),
                };
                let on_restart_lsp = actions.on_restart_lsp.clone();
                bar = bar.left(
                    Button::new("status-bar-lsp")
                        .xsmall()
                        .ghost()
                        .tooltip(SharedString::from(tooltip_text))
                        .on_click(move |_, window, cx| on_restart_lsp(window, cx))
                        .child(
                            div()
                                .text_xs()
                                .text_color(tone_color)
                                .child(SharedString::from(status_text)),
                        ),
                );
            }
        }
    }

    // Center: Transient file status + dismiss button
    if !data.file_status.is_empty() {
        let on_dismiss = actions.on_dismiss_status.clone();
        bar = bar.child(
            div()
                .h_flex()
                .items_center()
                .gap_1()
                .min_w_0()
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(cx.theme().foreground)
                        .child(data.file_status),
                )
                .child(
                    Button::new("file-status-dismiss")
                        .xsmall()
                        .ghost()
                        .icon(IconName::X)
                        .tooltip(tr!("shell.file.dismiss_status"))
                        .accessibility_label(tr!("shell.file.dismiss_status"))
                        .on_click(move |_, window, cx| on_dismiss(window, cx)),
                ),
        );
    }

    // Right: Active buffer cursor, indentation, line ending, encoding, wrap, language
    if let Some(snapshot) = data.editor {
        let cursor_label = if snapshot.selected_chars > 0 {
            tr!(
                "shell.ide.cursor_selected",
                line = snapshot.line,
                column = snapshot.column,
                count = snapshot.selected_chars
            )
        } else {
            tr!(
                "shell.ide.cursor_position",
                line = snapshot.line,
                column = snapshot.column
            )
        };
        let on_go_to_line = actions.on_go_to_line.clone();
        bar = bar.right(
            Button::new("status-bar-cursor")
                .xsmall()
                .ghost()
                .tooltip(tr!("commands.label.go_to_line"))
                .on_click(move |_, window, cx| on_go_to_line(window, cx))
                .child(
                    div()
                        .font_family(mono.clone())
                        .text_xs()
                        .child(SharedString::from(cursor_label)),
                ),
        );

        let indent_label = if snapshot.hard_tabs {
            tr!("shell.ide.indent_tabs", size = snapshot.tab_size)
        } else {
            tr!("shell.ide.indent_spaces", size = snapshot.tab_size)
        };
        let on_indent = actions.on_set_indentation.clone();
        let cur_size = snapshot.tab_size;
        let cur_hard = snapshot.hard_tabs;
        bar = bar.right(
            Button::new("status-bar-indentation")
                .xsmall()
                .ghost()
                .tooltip(tr!("shell.ide.indentation_tooltip"))
                .child(
                    div()
                        .font_family(mono.clone())
                        .text_xs()
                        .child(SharedString::from(indent_label)),
                )
                .dropdown_menu(move |menu, _, _| {
                    let options = [
                        (2usize, false, tr!("shell.ide.indent_spaces", size = 2)),
                        (4usize, false, tr!("shell.ide.indent_spaces", size = 4)),
                        (2usize, true, tr!("shell.ide.indent_tabs", size = 2)),
                        (4usize, true, tr!("shell.ide.indent_tabs", size = 4)),
                    ];
                    let mut menu = menu;
                    for (size, hard_tabs, label) in options {
                        let handler = on_indent.clone();
                        menu = menu.item(
                            PopupMenuItem::new(SharedString::from(label))
                                .checked(cur_size == size && cur_hard == hard_tabs)
                                .on_click(move |_, window, cx| {
                                    handler(size, hard_tabs, window, cx)
                                }),
                        );
                    }
                    menu
                }),
        );

        bar = bar.right(
            div()
                .font_family(mono.clone())
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(SharedString::from(snapshot.line_ending)),
        );
        bar = bar.right(
            div()
                .font_family(mono)
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child("UTF-8"),
        );

        let wrap_label = if snapshot.soft_wrap {
            tr!("shell.ide.wrap_on")
        } else {
            tr!("shell.ide.wrap_off")
        };
        let on_toggle_wrap = actions.on_toggle_word_wrap.clone();
        bar = bar.right(
            Button::new("status-bar-word-wrap")
                .xsmall()
                .ghost()
                .selected(snapshot.soft_wrap)
                .label(SharedString::from(wrap_label))
                .tooltip(tr!("commands.label.toggle_word_wrap"))
                .on_click(move |_, window, cx| on_toggle_wrap(window, cx)),
        );

        bar = bar.right(
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(SharedString::from(snapshot.language_display)),
        );
    }

    div()
        .id("build-status-bar")
        .test_support()
        .flex_shrink_0()
        .w_full()
        .child(bar)
        .into_any_element()
}
