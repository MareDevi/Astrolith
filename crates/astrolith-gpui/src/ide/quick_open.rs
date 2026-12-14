//! Fuzzy Quick Open file picker (`Ctrl+E` / `Cmd+E`).

use std::collections::HashSet;
use std::path::PathBuf;
use std::rc::Rc;

use astrolith_workspace::files::{ProjectFile, scan_project_files};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme, Icon, Sizable, StyledExt,
    input::{Input, InputEvent, InputState},
    spinner::Spinner,
};
use gpui_kit::{
    App, Context, Entity, Focusable, IntoElement, KeyDownEvent, Render, ScrollHandle, SharedString,
    Subscription, Task, Window, div, prelude::*, rems,
};

use crate::ide::{file_icon_for_path, fuzzy_score};
use crate::ui;

struct QuickOpenFile {
    relative: String,
    name: String,
    parent: String,
    open: bool,
}

type ConfirmFile = Rc<dyn Fn(PathBuf, &mut Window, &mut App)>;

/// Fuzzy project file picker hosted inside a `Dialog`.
pub(crate) struct QuickOpenDialog {
    query: Entity<InputState>,
    root: PathBuf,
    files: Vec<QuickOpenFile>,
    filtered: Vec<usize>,
    selected: Option<usize>,
    loading: bool,
    error: Option<String>,
    scroll: ScrollHandle,
    on_confirm: ConfirmFile,
    _task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl QuickOpenDialog {
    pub(crate) fn new(
        root: PathBuf,
        open_relative_paths: HashSet<String>,
        on_confirm: ConfirmFile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let query = cx.new(|cx| {
            InputState::new(window, cx).placeholder(tr!("shell.ide.quick_open_placeholder"))
        });
        let sub =
            cx.subscribe_in(
                &query,
                window,
                |this, _, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => {
                        this.refilter(cx);
                        cx.notify();
                    }
                    InputEvent::PressEnter { .. } => this.confirm(window, cx),
                    InputEvent::Focus | InputEvent::Blur => {}
                },
            );

        let scan_root = root.clone();
        let background = cx.background_executor().clone();
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = background
                .spawn(async move { scan_project_files(&scan_root) })
                .await;
            let _ = this.update(cx, |dialog, cx| {
                dialog.loading = false;
                match result {
                    Ok(tree) => {
                        let mut flat = Vec::new();
                        flatten_project_files(&tree.entries, &open_relative_paths, &mut flat);
                        dialog.files = flat;
                        dialog.error = None;
                        dialog.refilter(cx);
                    }
                    Err(error) => {
                        dialog.error = Some(error.to_string());
                    }
                }
                cx.notify();
            });
        });

        Self {
            query,
            root,
            files: Vec::new(),
            filtered: Vec::new(),
            selected: None,
            loading: true,
            error: None,
            scroll: ScrollHandle::new(),
            on_confirm,
            _task: Some(task),
            _subscriptions: vec![sub],
        }
    }

    pub(crate) fn focus(&self, window: &mut Window, cx: &mut App) {
        self.query.read(cx).focus_handle(cx).focus(window, cx);
    }

    fn refilter(&mut self, cx: &App) {
        let query = self.query.read(cx).value().to_string();
        let empty = query.trim().is_empty();
        let mut scored: Vec<(usize, i32)> = self
            .files
            .iter()
            .enumerate()
            .filter_map(|(ix, file)| {
                let mut score = fuzzy_score(&query, &file.relative)?;
                if file.open {
                    score += if empty { 100 } else { 15 };
                }
                Some((ix, score))
            })
            .collect();
        scored.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| self.files[a.0].relative.cmp(&self.files[b.0].relative))
        });
        self.filtered = scored.into_iter().map(|(ix, _)| ix).collect();
        self.selected = (!self.filtered.is_empty()).then_some(0);
        self.scroll.scroll_to_item(0);
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let count = self.filtered.len();
        if count == 0 {
            self.selected = None;
            return;
        }
        let start = self.selected.unwrap_or(0);
        let next = (start as isize + delta).rem_euclid(count as isize) as usize;
        self.selected = Some(next);
        self.scroll.scroll_to_item(next);
        cx.notify();
    }

    fn confirm(&self, window: &mut Window, cx: &mut App) {
        let Some(selected) = self.selected else {
            return;
        };
        let Some(&file_ix) = self.filtered.get(selected) else {
            return;
        };
        if let Some(file) = self.files.get(file_ix) {
            (self.on_confirm)(self.root.join(&file.relative), window, cx);
        }
    }
}

fn flatten_project_files(
    entries: &[ProjectFile],
    open_paths: &HashSet<String>,
    out: &mut Vec<QuickOpenFile>,
) {
    for entry in entries {
        if entry.directory {
            flatten_project_files(&entry.children, open_paths, out);
        } else {
            let parent = entry
                .relative
                .rsplit_once('/')
                .map(|(dir, _)| dir.to_owned())
                .unwrap_or_default();
            out.push(QuickOpenFile {
                open: open_paths.contains(&entry.relative),
                relative: entry.relative.clone(),
                name: entry.name.clone(),
                parent,
            });
        }
    }
}

impl Render for QuickOpenDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mono = cx.theme().mono_font_family.clone();

        let body = if self.loading {
            div()
                .flex_1()
                .min_h_0()
                .h_flex()
                .items_center()
                .justify_center()
                .gap_2()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(Spinner::new().small())
                .child(tr!("shell.ide.quick_open_loading"))
                .into_any_element()
        } else if let Some(error) = &self.error {
            div()
                .p_3()
                .child(ui::inline_notice(
                    "quick-open-error",
                    ui::NoticeTone::Danger,
                    error.clone(),
                ))
                .into_any_element()
        } else if self.filtered.is_empty() {
            ui::empty_state(
                "quick-open-empty",
                IconName::FileSearch,
                tr!("shell.ide.quick_open_empty_title"),
                tr!("shell.ide.quick_open_empty_body"),
                None,
                cx,
            )
            .into_any_element()
        } else {
            let rows = self
                .filtered
                .iter()
                .take(200)
                .enumerate()
                .map(|(row_ix, &file_ix)| {
                    let file = &self.files[file_ix];
                    let selected = self.selected == Some(row_ix);
                    let path = self.root.join(&file.relative);
                    let on_confirm = self.on_confirm.clone();
                    let row_id = SharedString::from(format!("quick-open-file-{}", file.relative));
                    div()
                        .id(row_id)
                        .h_flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .w_full()
                        .min_w_0()
                        .px_2p5()
                        .py_1p5()
                        .rounded(cx.theme().radius)
                        .when(selected, |row| row.bg(cx.theme().list_active))
                        .when(!selected, |row| {
                            row.hover(|style| style.bg(cx.theme().list_hover))
                        })
                        .on_click(move |_, window, cx| on_confirm(path.clone(), window, cx))
                        .child(
                            div()
                                .h_flex()
                                .items_center()
                                .gap_2()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    Icon::new(file_icon_for_path(&file.relative))
                                        .small()
                                        .text_color(cx.theme().muted_foreground),
                                )
                                .child(
                                    div()
                                        .text_sm()
                                        .font_medium()
                                        .text_color(cx.theme().foreground)
                                        .truncate()
                                        .child(SharedString::from(file.name.clone())),
                                )
                                .when(!file.parent.is_empty(), |row| {
                                    row.child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .font_family(mono.clone())
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(SharedString::from(file.parent.clone())),
                                    )
                                }),
                        )
                        .when(file.open, |row| {
                            row.child(ui::status_dot(cx.theme().primary))
                        })
                });

            div()
                .id("quick-open-list")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .track_scroll(&self.scroll)
                .v_flex()
                .gap_0p5()
                .py_1()
                .children(rows)
                .into_any_element()
        };

        div()
            .v_flex()
            .size_full()
            .min_h(rems(18.))
            .gap_2()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                match event.keystroke.key.as_str() {
                    "up" => {
                        this.move_selection(-1, cx);
                        cx.stop_propagation();
                    }
                    "down" => {
                        this.move_selection(1, cx);
                        cx.stop_propagation();
                    }
                    "enter" => {
                        this.confirm(window, cx);
                        cx.stop_propagation();
                    }
                    _ => {}
                }
            }))
            .child(
                Input::new(&self.query)
                    .cleanable(true)
                    .aria_label(tr!("shell.ide.quick_open_placeholder")),
            )
            .child(body)
    }
}
