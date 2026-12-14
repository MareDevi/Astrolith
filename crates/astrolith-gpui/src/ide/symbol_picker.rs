//! Fuzzy Document Symbol Picker (`Ctrl+Shift+R` / `Cmd+Shift+R`).

use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme, Sizable, StyledExt,
    input::{Input, InputEvent, InputState},
    spinner::Spinner,
};
use gpui_kit::{
    App, Context, Entity, Focusable, IntoElement, KeyDownEvent, Render, ScrollHandle, SharedString,
    Subscription, Task, Window, div, prelude::*, rems,
};

use crate::editor::lsp::DocumentSymbolEntry;
use crate::ide::{fuzzy_score, symbol_kind_tag};
use crate::ui;

type ConfirmSymbol = Rc<dyn Fn(lsp_types::Position, &mut Window, &mut App)>;

/// Fuzzy document outline picker hosted inside a `Dialog`.
pub(crate) struct SymbolPickerDialog {
    query: Entity<InputState>,
    symbols: Vec<DocumentSymbolEntry>,
    filtered: Vec<usize>,
    selected: Option<usize>,
    loading: bool,
    error: Option<String>,
    scroll: ScrollHandle,
    on_confirm: ConfirmSymbol,
    _task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl SymbolPickerDialog {
    pub(crate) fn new(
        request: Option<Task<Result<Vec<DocumentSymbolEntry>, String>>>,
        on_confirm: ConfirmSymbol,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let query = cx.new(|cx| {
            InputState::new(window, cx).placeholder(tr!("shell.ide.symbol_picker_placeholder"))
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

        let (loading, task) = match request {
            Some(request_task) => {
                let spawned = cx.spawn_in(window, async move |this, cx| {
                    let result = request_task.await;
                    let _ = this.update(cx, |dialog, cx| {
                        dialog.loading = false;
                        match result {
                            Ok(symbols) => {
                                dialog.symbols = symbols;
                                dialog.error = None;
                                dialog.refilter(cx);
                            }
                            Err(error) => {
                                dialog.error = Some(error);
                            }
                        }
                        cx.notify();
                    });
                });
                (true, Some(spawned))
            }
            None => (false, None),
        };

        Self {
            query,
            symbols: Vec::new(),
            filtered: Vec::new(),
            selected: None,
            loading,
            error: None,
            scroll: ScrollHandle::new(),
            on_confirm,
            _task: task,
            _subscriptions: vec![sub],
        }
    }

    pub(crate) fn focus(&self, window: &mut Window, cx: &mut App) {
        self.query.read(cx).focus_handle(cx).focus(window, cx);
    }

    fn refilter(&mut self, cx: &App) {
        let query = self.query.read(cx).value().to_string();
        let mut scored: Vec<(usize, i32)> = self
            .symbols
            .iter()
            .enumerate()
            .filter_map(|(ix, symbol)| {
                let candidate = match &symbol.container {
                    Some(container) => format!("{container} {}", symbol.name),
                    None => symbol.name.clone(),
                };
                let score = fuzzy_score(&query, &symbol.name)
                    .or_else(|| fuzzy_score(&query, &candidate))?;
                Some((ix, score))
            })
            .collect();
        if !query.trim().is_empty() {
            scored.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        }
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
        let Some(&symbol_ix) = self.filtered.get(selected) else {
            return;
        };
        if let Some(symbol) = self.symbols.get(symbol_ix) {
            (self.on_confirm)(symbol.selection_range.start, window, cx);
        }
    }
}

impl Render for SymbolPickerDialog {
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
                .child(tr!("shell.ide.symbol_picker_loading"))
                .into_any_element()
        } else if let Some(error) = &self.error {
            div()
                .p_3()
                .child(ui::inline_notice(
                    "symbol-picker-error",
                    ui::NoticeTone::Danger,
                    error.clone(),
                ))
                .into_any_element()
        } else if self.filtered.is_empty() {
            ui::empty_state(
                "symbol-picker-empty",
                IconName::List,
                tr!("shell.ide.symbol_picker_empty_title"),
                tr!("shell.ide.symbol_picker_empty_body"),
                None,
                cx,
            )
            .into_any_element()
        } else {
            let rows = self
                .filtered
                .iter()
                .take(250)
                .enumerate()
                .map(|(row_ix, &symbol_ix)| {
                    let symbol = &self.symbols[symbol_ix];
                    let selected = self.selected == Some(row_ix);
                    let pos = symbol.selection_range.start;
                    let line = pos.line + 1;
                    let kind = symbol_kind_tag(symbol.kind);
                    let on_confirm = self.on_confirm.clone();
                    let row_id = SharedString::from(format!(
                        "symbol-picker-{}-{}-{}",
                        symbol.name, line, symbol_ix
                    ));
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
                        .on_click(move |_, window, cx| on_confirm(pos, window, cx))
                        .child(
                            div()
                                .h_flex()
                                .items_center()
                                .gap_2()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .px_1()
                                        .py_0p5()
                                        .rounded(ui::radius_sm(cx))
                                        .bg(cx.theme().muted)
                                        .font_family(mono.clone())
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(kind),
                                )
                                .child(
                                    div()
                                        .text_sm()
                                        .font_medium()
                                        .text_color(cx.theme().foreground)
                                        .truncate()
                                        .child(SharedString::from(symbol.name.clone())),
                                )
                                .when_some(symbol.container.clone(), |row, container| {
                                    row.child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(SharedString::from(container)),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .font_family(mono.clone())
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(SharedString::from(format!("L{line}"))),
                        )
                });

            div()
                .id("symbol-picker-list")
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
                    .aria_label(tr!("shell.ide.symbol_picker_placeholder")),
            )
            .child(body)
    }
}
