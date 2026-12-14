//! Unified tabbed Build bottom panel: Terminal, Problems, Search, and References.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use astrolith_workspace::search::{SearchOptions, SearchReport, search_project};
use gpui_kit::assets::IconName;
use gpui_kit::base::input::DiagnosticSeverity;
use gpui_kit::component::{
    ActiveTheme, Icon, Selectable, Sizable, StyledExt,
    button::{Button, ButtonVariants},
    dock::{BasePanel, Panel, PanelEvent},
    input::{Input, InputEvent, InputState},
    scroll::ScrollableElement,
    spinner::Spinner,
    tab::{Tab, TabBar},
};
use gpui_kit::{
    App, Context, Entity, EventEmitter, FocusHandle, Focusable, IntoElement, Render, SharedString,
    Subscription, Task, TestSupportExt, Window, div, prelude::*, rems,
};

use crate::editor::lsp::ReferenceEntry;
use crate::ide::{ProblemsFilter, file_icon_for_path, filter_diagnostics, relative_display_path};
use crate::project_discovery::ProjectWorkspace;
use crate::terminal::TerminalPanel;
use crate::ui;

/// Active tab inside [`BuildBottomPanel`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum BottomPanelTab {
    #[default]
    Terminal,
    Problems,
    Search,
    References,
}

impl BottomPanelTab {
    fn index(self) -> usize {
        match self {
            Self::Terminal => 0,
            Self::Problems => 1,
            Self::Search => 2,
            Self::References => 3,
        }
    }

    fn from_index(index: usize) -> Self {
        match index {
            0 => Self::Terminal,
            1 => Self::Problems,
            2 => Self::Search,
            3 => Self::References,
            _ => Self::Terminal,
        }
    }
}

/// Shell-level notifications emitted by [`BuildBottomPanel`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BuildBottomPanelEvent {
    CloseRequested,
    ActiveTabChanged(BottomPanelTab),
}

/// Unified tabbed bottom dock panel for Build mode.
pub(crate) struct BuildBottomPanel {
    focus: FocusHandle,
    active_tab: BottomPanelTab,
    terminal: Entity<TerminalPanel>,
    project: Entity<ProjectWorkspace>,
    problems_filter: ProblemsFilter,
    search_input: Entity<InputState>,
    search_options: SearchOptions,
    search_report: Option<SearchReport>,
    search_error: Option<String>,
    search_running: bool,
    search_cancel: Option<Arc<AtomicBool>>,
    search_task: Option<Task<()>>,
    search_generation: u64,
    references_symbol: Option<String>,
    references: Vec<ReferenceEntry>,
    references_loading: bool,
    references_error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PanelEvent> for BuildBottomPanel {}
impl EventEmitter<BuildBottomPanelEvent> for BuildBottomPanel {}

impl Focusable for BuildBottomPanel {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self.active_tab {
            BottomPanelTab::Terminal => self.terminal.read(cx).focus_handle(cx),
            BottomPanelTab::Search => self.search_input.read(cx).focus_handle(cx),
            BottomPanelTab::Problems | BottomPanelTab::References => self.focus.clone(),
        }
    }
}

impl BasePanel for BuildBottomPanel {
    fn panel_name(&self) -> &'static str {
        "build-bottom-panel"
    }

    fn closable(&self, _: &App) -> bool {
        false
    }

    fn zoomable(&self, _: &App) -> bool {
        false
    }
}

impl Panel for BuildBottomPanel {
    fn title(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .child(tr!("shell.panel.terminal"))
    }

    fn tab_name(&self, _: &App) -> Option<SharedString> {
        Some(SharedString::from(tr!("shell.panel.terminal")))
    }

    fn title_bar(&self, _: &App) -> bool {
        false
    }
}

impl BuildBottomPanel {
    pub(crate) fn new(
        terminal: Entity<TerminalPanel>,
        project: Entity<ProjectWorkspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle().tab_stop(true);
        let search_input = cx
            .new(|cx| InputState::new(window, cx).placeholder(tr!("shell.ide.search_placeholder")));
        let search_sub = cx.subscribe_in(
            &search_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => this.schedule_search(true, window, cx),
                InputEvent::PressEnter { .. } => this.schedule_search(false, window, cx),
                InputEvent::Focus | InputEvent::Blur => {}
            },
        );
        let project_obs = cx.observe(&project, |_, _, cx| cx.notify());
        Self {
            focus,
            active_tab: BottomPanelTab::Terminal,
            terminal,
            project,
            problems_filter: ProblemsFilter::All,
            search_input,
            search_options: SearchOptions::default(),
            search_report: None,
            search_error: None,
            search_running: false,
            search_cancel: None,
            search_task: None,
            search_generation: 0,
            references_symbol: None,
            references: Vec::new(),
            references_loading: false,
            references_error: None,
            _subscriptions: vec![search_sub, project_obs],
        }
    }

    pub(crate) fn active_tab(&self) -> BottomPanelTab {
        self.active_tab
    }

    pub(crate) fn set_active_tab(
        &mut self,
        tab: BottomPanelTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let changed = self.active_tab != tab;
        self.active_tab = tab;
        if tab == BottomPanelTab::Search {
            self.search_input
                .read(cx)
                .focus_handle(cx)
                .focus(window, cx);
        }
        if changed {
            cx.emit(BuildBottomPanelEvent::ActiveTabChanged(tab));
        }
        cx.notify();
    }

    pub(crate) fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_active_tab(BottomPanelTab::Search, window, cx);
        self.search_input
            .read(cx)
            .focus_handle(cx)
            .focus(window, cx);
    }

    pub(crate) fn set_references_loading(
        &mut self,
        symbol: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.references_symbol = symbol;
        self.references.clear();
        self.references_error = None;
        self.references_loading = true;
        cx.notify();
    }

    pub(crate) fn set_references_results(
        &mut self,
        symbol: Option<String>,
        result: Result<Vec<ReferenceEntry>, String>,
        cx: &mut Context<Self>,
    ) {
        self.references_loading = false;
        if symbol.is_some() {
            self.references_symbol = symbol;
        }
        match result {
            Ok(entries) => {
                self.references = entries;
                self.references_error = None;
            }
            Err(error) => {
                self.references.clear();
                self.references_error = Some(error);
            }
        }
        cx.notify();
    }

    pub(crate) fn retranslate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_input.update(cx, |input, cx| {
            input.set_placeholder(tr!("shell.ide.search_placeholder"), window, cx);
        });
        cx.notify();
    }

    fn schedule_search(&mut self, debounce: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(cancel) = self.search_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.search_task = None;
        self.search_generation = self.search_generation.wrapping_add(1);
        let generation = self.search_generation;

        let query = self.search_input.read(cx).value().to_string();
        if query.is_empty() {
            self.search_report = None;
            self.search_error = None;
            self.search_running = false;
            cx.notify();
            return;
        }

        let Some(root) = self.project.read(cx).project_root() else {
            self.search_report = None;
            self.search_error = Some(tr!("shell.ide.search_no_project"));
            self.search_running = false;
            cx.notify();
            return;
        };

        let options = self.search_options.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        self.search_cancel = Some(cancel.clone());
        self.search_running = true;
        self.search_error = None;
        cx.notify();

        let background = cx.background_executor().clone();
        self.search_task = Some(cx.spawn_in(window, async move |this, cx| {
            if debounce {
                background.timer(Duration::from_millis(120)).await;
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
            }
            let bg_cancel = cancel.clone();
            let result = background
                .spawn(async move { search_project(&root, &query, &options, Some(&bg_cancel)) })
                .await;
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let _ = this.update(cx, |panel, cx| {
                if panel.search_generation != generation {
                    return;
                }
                panel.search_running = false;
                panel.search_task = None;
                match result {
                    Ok(report) => {
                        panel.search_report = Some(report);
                        panel.search_error = None;
                    }
                    Err(error) => {
                        panel.search_report = None;
                        panel.search_error = Some(error.to_string());
                    }
                }
                cx.notify();
            });
        }));
    }

    fn toggle_search_option(
        &mut self,
        mutate: impl FnOnce(&mut SearchOptions),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        mutate(&mut self.search_options);
        self.schedule_search(false, window, cx);
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (errors, warnings) = self.project.read(cx).diagnostic_counts();
        let search_count = self
            .search_report
            .as_ref()
            .map(|report| report.total_matches)
            .unwrap_or(0);
        let ref_count = self.references.len();
        let mono = cx.theme().mono_font_family.clone();

        let problems_badge = (errors > 0 || warnings > 0).then(|| {
            let color = if errors > 0 {
                cx.theme().danger
            } else {
                cx.theme().warning
            };
            div()
                .ml_1p5()
                .font_family(mono.clone())
                .text_xs()
                .text_color(color)
                .child(SharedString::from(format!("({errors} / {warnings})")))
        });
        let search_badge = (search_count > 0).then(|| {
            div()
                .ml_1p5()
                .font_family(mono.clone())
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(SharedString::from(format!("{search_count}")))
        });
        let ref_badge = (ref_count > 0).then(|| {
            div()
                .ml_1p5()
                .font_family(mono)
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(SharedString::from(format!("{ref_count}")))
        });

        div()
            .id("build-bottom-panel-header")
            .h(rems(2.25))
            .flex_shrink_0()
            .h_flex()
            .items_center()
            .justify_between()
            .px_2()
            .border_b_1()
            .border_color(cx.theme().window_border)
            .bg(cx.theme().tab_bar)
            .child(
                TabBar::new("build-bottom-panel-tabs")
                    .underline()
                    .xsmall()
                    .selected_index(self.active_tab.index())
                    .on_click(cx.listener(|this, index: &usize, window, cx| {
                        this.set_active_tab(BottomPanelTab::from_index(*index), window, cx);
                    }))
                    .child(Tab::new().child(tr!("shell.ide.tab_terminal")))
                    .child(
                        Tab::new().child(
                            div()
                                .h_flex()
                                .items_center()
                                .child(tr!("shell.ide.tab_problems"))
                                .children(problems_badge),
                        ),
                    )
                    .child(
                        Tab::new().child(
                            div()
                                .h_flex()
                                .items_center()
                                .child(tr!("shell.ide.tab_search"))
                                .children(search_badge),
                        ),
                    )
                    .child(
                        Tab::new().child(
                            div()
                                .h_flex()
                                .items_center()
                                .child(tr!("shell.ide.tab_references"))
                                .children(ref_badge),
                        ),
                    ),
            )
            .child(
                ui::icon_button(
                    "build-bottom-panel-close",
                    IconName::X,
                    tr!("shell.ide.close_panel"),
                )
                .on_click(cx.listener(|_, _, _, cx| {
                    cx.emit(BuildBottomPanelEvent::CloseRequested);
                })),
            )
    }

    fn render_problems(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let diagnostics = self.project.read(cx).workspace_diagnostics();
        let (errors, warnings) = self.project.read(cx).diagnostic_counts();
        let filtered = filter_diagnostics(&diagnostics, self.problems_filter);
        let mono = cx.theme().mono_font_family.clone();

        let filter_bar = div()
            .h_flex()
            .items_center()
            .gap_1()
            .flex_shrink_0()
            .px_3()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().window_border)
            .child(
                Button::new("problems-filter-all")
                    .xsmall()
                    .ghost()
                    .selected(self.problems_filter == ProblemsFilter::All)
                    .label(SharedString::from(format!(
                        "{} ({})",
                        tr!("shell.ide.filter_all"),
                        diagnostics.len()
                    )))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.problems_filter = ProblemsFilter::All;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("problems-filter-errors")
                    .xsmall()
                    .ghost()
                    .selected(self.problems_filter == ProblemsFilter::Errors)
                    .label(SharedString::from(format!(
                        "{} ({errors})",
                        tr!("shell.ide.filter_errors")
                    )))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.problems_filter = ProblemsFilter::Errors;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("problems-filter-warnings")
                    .xsmall()
                    .ghost()
                    .selected(self.problems_filter == ProblemsFilter::Warnings)
                    .label(SharedString::from(format!(
                        "{} ({warnings})",
                        tr!("shell.ide.filter_warnings")
                    )))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.problems_filter = ProblemsFilter::Warnings;
                        cx.notify();
                    })),
            );

        let body = if filtered.is_empty() {
            ui::empty_state(
                "build-problems-empty",
                IconName::Check,
                tr!("shell.ide.problems_empty_title"),
                tr!("shell.ide.problems_empty_body"),
                None,
                cx,
            )
            .into_any_element()
        } else {
            let project = self.project.clone();
            let rows = filtered.into_iter().enumerate().map(|(seq, entry)| {
                let (icon, color) = match entry.severity {
                    DiagnosticSeverity::Error => (IconName::TriangleAlert, cx.theme().danger),
                    DiagnosticSeverity::Warning => (IconName::TriangleAlert, cx.theme().warning),
                    DiagnosticSeverity::Info | DiagnosticSeverity::Hint => {
                        (IconName::Info, cx.theme().info)
                    }
                };
                let source_meta = match (&entry.source, &entry.code) {
                    (Some(source), Some(code)) => Some(format!("{source} ({code})")),
                    (Some(source), None) => Some(source.clone()),
                    (None, Some(code)) => Some(code.clone()),
                    (None, None) => None,
                };
                let location = format!("{}:{}:{}", entry.relative_path, entry.line, entry.column);
                let target_path = entry.path.clone();
                let target_pos = lsp_types::Position::new(
                    entry.line.saturating_sub(1) as u32,
                    entry.column.saturating_sub(1) as u32,
                );
                let project = project.clone();
                let row_id = SharedString::from(format!(
                    "problem-{}:{}:{}:{}",
                    entry.relative_path, entry.line, entry.column, seq
                ));
                div()
                    .id(row_id)
                    .h_flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .w_full()
                    .min_w_0()
                    .px_2()
                    .py_1()
                    .rounded(ui::radius_sm(cx))
                    .hover(|style| style.bg(cx.theme().list_hover))
                    .on_click(move |_, window, cx| {
                        project.update(cx, |project, cx| {
                            project.open_location(target_path.clone(), Some(target_pos), window, cx)
                        });
                    })
                    .child(
                        div()
                            .h_flex()
                            .items_center()
                            .gap_2()
                            .flex_1()
                            .min_w_0()
                            .child(Icon::new(icon).xsmall().text_color(color))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .text_color(cx.theme().foreground)
                                    .child(SharedString::from(entry.message.clone())),
                            )
                            .when_some(source_meta, |row, meta| {
                                row.child(
                                    div()
                                        .flex_shrink_0()
                                        .font_family(mono.clone())
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(SharedString::from(meta)),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family(mono.clone())
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(SharedString::from(location)),
                    )
            });

            div()
                .id("build-problems-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scrollbar()
                .child(div().v_flex().p_2().gap_0p5().children(rows))
                .into_any_element()
        };

        div()
            .v_flex()
            .size_full()
            .min_h_0()
            .child(filter_bar)
            .child(body)
    }

    fn render_search(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mono = cx.theme().mono_font_family.clone();
        let query_empty = self.search_input.read(cx).value().is_empty();

        let summary = if self.search_running {
            Some(
                div()
                    .h_flex()
                    .items_center()
                    .gap_1()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(Spinner::new().xsmall())
                    .child(tr!("shell.ide.searching"))
                    .into_any_element(),
            )
        } else if let Some(report) = &self.search_report {
            let text = if report.truncated {
                tr!(
                    "shell.ide.search_summary_truncated",
                    matches = report.total_matches,
                    files = report.files.len()
                )
            } else {
                tr!(
                    "shell.ide.search_summary",
                    matches = report.total_matches,
                    files = report.files.len()
                )
            };
            Some(
                div()
                    .font_family(mono.clone())
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(SharedString::from(text))
                    .into_any_element(),
            )
        } else {
            None
        };

        let controls = div()
            .h_flex()
            .items_center()
            .gap_2()
            .flex_shrink_0()
            .px_3()
            .py_1p5()
            .border_b_1()
            .border_color(cx.theme().window_border)
            .child(
                div().flex_1().min_w_0().child(
                    Input::new(&self.search_input)
                        .small()
                        .cleanable(true)
                        .aria_label(tr!("shell.ide.search_placeholder")),
                ),
            )
            .child(
                Button::new("search-toggle-case")
                    .xsmall()
                    .ghost()
                    .selected(self.search_options.case_sensitive)
                    .tooltip(tr!("shell.ide.search_case_sensitive"))
                    .child(div().font_family(mono.clone()).text_xs().child("Aa"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_search_option(
                            |opts| opts.case_sensitive = !opts.case_sensitive,
                            window,
                            cx,
                        );
                    })),
            )
            .child(
                Button::new("search-toggle-word")
                    .xsmall()
                    .ghost()
                    .selected(self.search_options.whole_word)
                    .tooltip(tr!("shell.ide.search_whole_word"))
                    .child(div().font_family(mono.clone()).text_xs().child("W"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_search_option(
                            |opts| opts.whole_word = !opts.whole_word,
                            window,
                            cx,
                        );
                    })),
            )
            .child(
                Button::new("search-toggle-regex")
                    .xsmall()
                    .ghost()
                    .selected(self.search_options.use_regex)
                    .tooltip(tr!("shell.ide.search_regex"))
                    .child(div().font_family(mono.clone()).text_xs().child(".*"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_search_option(
                            |opts| opts.use_regex = !opts.use_regex,
                            window,
                            cx,
                        );
                    })),
            )
            .children(summary);

        let body = if let Some(error) = &self.search_error {
            div()
                .p_3()
                .child(ui::inline_notice(
                    "build-search-error",
                    ui::NoticeTone::Danger,
                    error.clone(),
                ))
                .into_any_element()
        } else if query_empty {
            ui::empty_state(
                "build-search-empty",
                IconName::Search,
                tr!("shell.ide.search_empty_title"),
                tr!("shell.ide.search_empty_body"),
                None,
                cx,
            )
            .into_any_element()
        } else if let Some(report) = &self.search_report {
            if report.files.is_empty() {
                ui::empty_state(
                    "build-search-no-results",
                    IconName::Search,
                    tr!("shell.ide.search_no_results_title"),
                    tr!("shell.ide.search_no_results_body"),
                    None,
                    cx,
                )
                .into_any_element()
            } else {
                let project = self.project.clone();
                let groups = report.files.iter().map(|file| {
                    let rel = file.relative_path.to_string_lossy().replace('\\', "/");
                    let abs = file.absolute_path.clone();
                    let count = file.matches.len();
                    let icon = file_icon_for_path(&rel);
                    let match_rows = file.matches.iter().enumerate().map(|(seq, item)| {
                        let start = item.match_start.min(item.line_text.len());
                        let end = item.match_end.min(item.line_text.len()).max(start);
                        let (before, matched, after) = if item.line_text.is_char_boundary(start)
                            && item.line_text.is_char_boundary(end)
                        {
                            (
                                item.line_text[..start].to_owned(),
                                item.line_text[start..end].to_owned(),
                                item.line_text[end..].to_owned(),
                            )
                        } else {
                            (item.line_text.clone(), String::new(), String::new())
                        };
                        let loc = format!("{}:{}", item.line, item.column);
                        let target_path = abs.clone();
                        let target_pos = lsp_types::Position::new(
                            item.line.saturating_sub(1) as u32,
                            item.column.saturating_sub(1) as u32,
                        );
                        let project = project.clone();
                        let row_id = SharedString::from(format!(
                            "search-{rel}:{}:{}:{seq}",
                            item.line, item.column
                        ));
                        div()
                            .id(row_id)
                            .h_flex()
                            .items_center()
                            .gap_2()
                            .w_full()
                            .min_w_0()
                            .pl_6()
                            .pr_2()
                            .py_0p5()
                            .rounded(ui::radius_sm(cx))
                            .hover(|style| style.bg(cx.theme().list_hover))
                            .on_click(move |_, window, cx| {
                                project.update(cx, |project, cx| {
                                    project.open_location(
                                        target_path.clone(),
                                        Some(target_pos),
                                        window,
                                        cx,
                                    )
                                });
                            })
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .font_family(mono.clone())
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(SharedString::from(loc)),
                            )
                            .child(
                                div()
                                    .h_flex()
                                    .items_center()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .font_family(mono.clone())
                                    .text_xs()
                                    .child(
                                        div()
                                            .whitespace_nowrap()
                                            .text_color(cx.theme().foreground)
                                            .child(SharedString::from(before)),
                                    )
                                    .when(!matched.is_empty(), |row| {
                                        row.child(
                                            div()
                                                .whitespace_nowrap()
                                                .px_0p5()
                                                .rounded(ui::radius_sm(cx))
                                                .bg(cx.theme().accent)
                                                .text_color(cx.theme().accent_foreground)
                                                .font_semibold()
                                                .child(SharedString::from(matched)),
                                        )
                                    })
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .text_color(cx.theme().foreground)
                                            .child(SharedString::from(after)),
                                    ),
                            )
                    });

                    div()
                        .v_flex()
                        .gap_0p5()
                        .child(
                            div()
                                .h_flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .px_2()
                                .py_1()
                                .child(
                                    div()
                                        .h_flex()
                                        .items_center()
                                        .gap_1p5()
                                        .min_w_0()
                                        .child(
                                            Icon::new(icon)
                                                .xsmall()
                                                .text_color(cx.theme().muted_foreground),
                                        )
                                        .child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .font_family(mono.clone())
                                                .text_xs()
                                                .font_medium()
                                                .text_color(cx.theme().foreground)
                                                .child(SharedString::from(rel.clone())),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .font_family(mono.clone())
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(SharedString::from(format!("{count}"))),
                                ),
                        )
                        .children(match_rows)
                });

                div()
                    .id("build-search-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(div().v_flex().p_2().gap_2().children(groups))
                    .into_any_element()
            }
        } else {
            div().flex_1().into_any_element()
        };

        div()
            .v_flex()
            .size_full()
            .min_h_0()
            .child(controls)
            .child(body)
    }

    fn render_references(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mono = cx.theme().mono_font_family.clone();
        let root = self.project.read(cx).project_root();

        if self.references_loading {
            return div()
                .size_full()
                .flex_1()
                .min_h_0()
                .h_flex()
                .items_center()
                .justify_center()
                .gap_2()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(Spinner::new().small())
                .child(tr!("shell.ide.references_loading"))
                .into_any_element();
        }

        if let Some(error) = &self.references_error {
            return div()
                .p_3()
                .child(ui::inline_notice(
                    "build-references-error",
                    ui::NoticeTone::Danger,
                    error.clone(),
                ))
                .into_any_element();
        }

        if self.references.is_empty() {
            return ui::empty_state(
                "build-references-empty",
                IconName::FileSearch,
                tr!("shell.ide.references_empty_title"),
                tr!("shell.ide.references_empty_body"),
                None,
                cx,
            )
            .into_any_element();
        }

        let header = self.references_symbol.as_ref().map(|symbol| {
            div()
                .h_flex()
                .items_center()
                .justify_between()
                .px_3()
                .py_1()
                .border_b_1()
                .border_color(cx.theme().window_border)
                .child(
                    div()
                        .font_family(mono.clone())
                        .text_xs()
                        .font_medium()
                        .text_color(cx.theme().foreground)
                        .child(SharedString::from(symbol.clone())),
                )
                .child(
                    div()
                        .font_family(mono.clone())
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(SharedString::from(tr!(
                            "shell.ide.references_count",
                            count = self.references.len()
                        ))),
                )
        });

        let project = self.project.clone();
        let rows = self.references.iter().enumerate().map(|(seq, entry)| {
            let rel = relative_display_path(root.as_deref(), &entry.path);
            let location = format!("{rel}:{}:{}", entry.line, entry.column);
            let target_path = entry.path.clone();
            let target_pos = entry.range.start;
            let project = project.clone();
            let row_id =
                SharedString::from(format!("ref-{rel}:{}:{}:{seq}", entry.line, entry.column));
            div()
                .id(row_id)
                .h_flex()
                .items_center()
                .justify_between()
                .gap_3()
                .w_full()
                .min_w_0()
                .px_2()
                .py_1()
                .rounded(ui::radius_sm(cx))
                .hover(|style| style.bg(cx.theme().list_hover))
                .on_click(move |_, window, cx| {
                    project.update(cx, |project, cx| {
                        project.open_location(target_path.clone(), Some(target_pos), window, cx)
                    });
                })
                .child(
                    div()
                        .h_flex()
                        .items_center()
                        .gap_2()
                        .flex_1()
                        .min_w_0()
                        .child(
                            Icon::new(file_icon_for_path(&rel))
                                .xsmall()
                                .text_color(cx.theme().muted_foreground),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .font_family(mono.clone())
                                .text_xs()
                                .text_color(cx.theme().foreground)
                                .child(SharedString::from(entry.preview.clone())),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(mono.clone())
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(SharedString::from(location)),
                )
        });

        div()
            .v_flex()
            .size_full()
            .min_h_0()
            .children(header)
            .child(
                div()
                    .id("build-references-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(div().v_flex().p_2().gap_0p5().children(rows)),
            )
            .into_any_element()
    }
}

impl Render for BuildBottomPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match self.active_tab {
            BottomPanelTab::Terminal => self.terminal.clone().into_any_element(),
            BottomPanelTab::Problems => self.render_problems(cx).into_any_element(),
            BottomPanelTab::Search => self.render_search(cx).into_any_element(),
            BottomPanelTab::References => self.render_references(cx).into_any_element(),
        };
        div()
            .id("build-bottom-panel")
            .test_support()
            .track_focus(&self.focus)
            .v_flex()
            .size_full()
            .min_w_0()
            .min_h_0()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(self.render_header(cx))
            .child(div().flex_1().min_w_0().min_h_0().child(body))
    }
}
