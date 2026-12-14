//! Visible complete-source editing surface.
//!
//! The retained [`EditorState`] stays the input model: it owns the cursor,
//! selection, IME composition, highlighter and undo integration. This view
//! renders the same source text through the application-owned source layout,
//! paints line numbers, selection and caret itself, and maps pointer positions
//! back into editor byte offsets.
//!
//! Vertical virtualization selects lines; horizontal virtualization shapes only
//! the window the viewport needs. A 1 MiB single source line therefore does not
//! shape or paint the whole line. Geometry for hit-testing, the caret and IME
//! comes from the same shaped window that paints; unresolved windows fail
//! closed.

use super::input_boundaries::{grapheme_boundary, word_boundary};
use super::perf;
use super::session::DocumentSession;
use super::text_layout::source::{SourceLayout, SourceRuns, SourceStyle, SourceViewport};
use crate::ui;
use gpui_kit::assets::IconName;
use gpui_kit::base::input::{DiagnosticColors, DiagnosticEntry, DiagnosticSet, DiagnosticSeverity};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::highlighter::{HighlightTheme, SyntaxHighlighter};
use gpui_kit::component::input::{self, EditorState, Input, InputEvent, InputState, Rope, RopeExt};
use gpui_kit::component::text::TextView;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, StyledExt as _};
use gpui_kit::{
    AnyElement, App, Bounds, ClipboardItem, Context, Div, Element, ElementId, Entity,
    EntityInputHandler, Focusable, GlobalElementId, HighlightStyle, IntoElement, LayoutId,
    MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, Point, Render, ScrollHandle, SharedString,
    Stateful, TestSupportExt, TextAlign, TextRun, UTF16Selection, UnderlineStyle, WeakEntity,
    Window, div, fill, point, prelude::*, px, rems, size,
};
use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

/// Select the source surface for Build in development builds.
///
/// The stock Kit editor remains the default until the source surface reaches
/// the functional gate in the M6 decision. This switch is internal to the
/// native harness and A/B runs, not a user setting.
pub(crate) fn enabled() -> bool {
    static ENABLED: LazyLock<bool> = LazyLock::new(|| {
        cfg!(debug_assertions)
            && std::env::var_os("ASTROLITH_SOURCE_SURFACE").is_some_and(|value| value == "1")
    });
    *ENABLED
}

const HIGHLIGHT_SYNC_TIMEOUT: Duration = Duration::from_millis(2);
const HIGHLIGHT_BACKGROUND_DEBOUNCE: Duration = Duration::from_millis(120);
const GUTTER_PADDING: f32 = 10.;
const GUTTER_GAP: f32 = 10.;
/// Rows the completion menu paints at once; the window follows the selection.
const COMPLETION_ROWS: usize = 12;
const COMPLETION_ROW_HEIGHT: f32 = 22.;
const COMPLETION_PADDING: f32 = 4.;
const COMPLETION_MAX_WIDTH: f32 = 420.;
const COMPLETION_MIN_WIDTH: f32 = 160.;
const POPUP_GAP: f32 = 4.;
const DIAGNOSTIC_MAX_WIDTH: f32 = 420.;
const DIAGNOSTIC_MIN_WIDTH: f32 = 180.;
/// Debounce before a hover reaches the language server.
const HOVER_DELAY: Duration = Duration::from_millis(150);
const HOVER_MAX_WIDTH: f32 = 500.;
const HOVER_MIN_WIDTH: f32 = 200.;

#[derive(Clone, Copy, Default)]
struct FrameGeometry {
    origin: Point<Pixels>,
    viewport: Bounds<Pixels>,
    width: f32,
}

/// A symbol whose definitions the modifier-hover query resolved.
struct DefinitionHover {
    symbol_range: Range<usize>,
    locations: Vec<lsp_types::LocationLink>,
}

/// Window-space placement for a caret-anchored overlay.
#[derive(Clone, Copy)]
struct PopupPlacement {
    left: f32,
    top: f32,
    width: f32,
    row_height: f32,
    font_size: f32,
}

struct RenderState {
    layout: Option<SourceLayout>,
    geometry: FrameGeometry,
    gutter: f32,
    selection: Range<usize>,
    caret: Option<usize>,
    active_line: Option<usize>,
    caret_visible: bool,
    render_elapsed: Duration,
}

impl Default for RenderState {
    fn default() -> Self {
        Self {
            layout: None,
            geometry: FrameGeometry::default(),
            gutter: 0.,
            selection: 0..0,
            caret: None,
            active_line: None,
            caret_visible: true,
            render_elapsed: Duration::ZERO,
        }
    }
}

/// The complete-source editing surface for one retained document session.
pub(crate) struct SourceSurface {
    session: WeakEntity<DocumentSession>,
    editor: Entity<EditorState>,
    language: SharedString,
    state: Rc<RefCell<RenderState>>,
    scroll: ScrollHandle,
    text: Rope,
    styled: Option<SourceStyle>,
    highlighter: Option<SyntaxHighlighter>,
    highlighted: Rope,
    highlight_generation: u64,
    highlight_task: Option<gpui_kit::Task<()>>,
    highlight_cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    last_cursor: Option<usize>,
    follow_caret: bool,
    blink_task: Option<gpui_kit::Task<()>>,
    blink_visible: bool,
    focused: bool,
    /// Menu revision the selected completion row belongs to.
    completion_revision: u64,
    completion_selected: usize,
    /// Byte offset of the squiggle whose popover is shown.
    diagnostic_anchor: Option<usize>,
    /// Pending debounced hover request; replaced on every pointer move.
    hover_task: Option<gpui_kit::Task<anyhow::Result<()>>>,
    /// Symbol and locations from the last modifier-hover definition query.
    definition: Option<DefinitionHover>,
    definition_task: Option<gpui_kit::Task<anyhow::Result<()>>>,
    /// Menu revision the selected code action row belongs to.
    code_action_revision: u64,
    code_action_selected: usize,
    /// Query and replacement fields of the search bar this view presents.
    find_query: Entity<InputState>,
    find_replace: Entity<InputState>,
    /// Search activation revision the fields were last synchronized with.
    find_activation: u64,
    /// Whether the bar was open on the previous observation.
    find_open: bool,
    /// Match set and current index the view last revealed.
    search_key: Option<(usize, usize, usize)>,
    /// Match offset the view still has to scroll into sight.
    search_reveal: Option<usize>,
    _observe: gpui_kit::Subscription,
    _change: gpui_kit::Subscription,
    _find_query: gpui_kit::Subscription,
}

impl Drop for SourceSurface {
    fn drop(&mut self) {
        if let Some(cancel) = self.highlight_cancel.take() {
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

impl SourceSurface {
    fn paste_item(
        &mut self,
        item: Option<ClipboardItem>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        super::formatting::paste_from_surface(self.session.clone(), item, window, cx);
    }

    pub(crate) fn enabled() -> bool {
        enabled()
    }

    pub(crate) fn new(
        session: WeakEntity<DocumentSession>,
        editor: Entity<EditorState>,
        language: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let observe = cx.observe_in(&editor, window, |this, _, window, cx| {
            this.sync_find(window, cx);
            cx.notify();
        });
        let change = cx.subscribe(&editor, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                let text = this.editor.read(cx).text().clone();
                this.sync_text(&text);
                this.schedule_highlight(text, cx);
                this.clear_hover(cx);
                this.clear_definition(cx);
                this.dismiss_code_actions(cx);
                cx.notify();
            }
        });
        let find_query = cx.new(|cx| {
            InputState::new(window, cx).placeholder(tr!("editor.source.find_placeholder"))
        });
        let find_replace = cx.new(|cx| {
            InputState::new(window, cx).placeholder(tr!("editor.source.replace_placeholder"))
        });
        let find_query_events = cx.subscribe(&find_query, |this, _, event: &InputEvent, cx| {
            if !matches!(event, InputEvent::Change) {
                return;
            }
            let query = this.find_query.read(cx).value().to_string();
            let case_insensitive = this.editor.read(cx).search_session().case_insensitive;
            this.editor.update(cx, |editor, cx| {
                editor.set_search_query(query, case_insensitive, cx);
            });
        });
        let (find_activation, find_open, open_query) = {
            let editor = editor.read(cx);
            let session = editor.search_session();
            (
                editor.search_activation_revision(),
                session.open,
                session.open.then(|| session.query.clone()),
            )
        };
        if let Some(query) = open_query {
            find_query.update(cx, |input, cx| input.set_value(query, window, cx));
        }
        Self {
            session,
            editor,
            language,
            state: Rc::new(RefCell::new(RenderState::default())),
            scroll: ScrollHandle::new(),
            text: Rope::new(),
            styled: None,
            highlighter: None,
            highlighted: Rope::new(),
            highlight_generation: 0,
            highlight_task: None,
            highlight_cancel: None,
            last_cursor: None,
            follow_caret: false,
            blink_task: None,
            blink_visible: true,
            focused: false,
            completion_revision: 0,
            completion_selected: 0,
            diagnostic_anchor: None,
            hover_task: None,
            definition: None,
            definition_task: None,
            code_action_revision: 0,
            code_action_selected: 0,
            find_query,
            find_replace,
            find_activation,
            find_open,
            search_key: None,
            search_reveal: None,
            _observe: observe,
            _change: change,
            _find_query: find_query_events,
        }
    }

    /// Mirror a newly opened search session into the bar's query field.
    ///
    /// Re-invoking search advances the activation revision even when the
    /// session is already open; that path re-selects the query instead of
    /// overwriting its contents on every editor notification.
    fn sync_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (activation, open, query, replace_mode) = {
            let editor = self.editor.read(cx);
            let session = editor.search_session();
            (
                editor.search_activation_revision(),
                session.open,
                session.query.clone(),
                session.replace_mode,
            )
        };
        if !open && self.find_open {
            // A command or another action closed the session; the bar is gone,
            // so the field must not keep the keyboard.
            self.find_open = false;
            self.search_key = None;
            self.search_reveal = None;
            let focus = self.editor.read(cx).focus_handle(cx);
            focus.focus(window, cx);
        }
        self.find_open = open;
        if activation == self.find_activation {
            return;
        }
        self.find_activation = activation;
        if !open {
            return;
        }
        self.find_query.update(cx, |input, cx| {
            input.set_value(query, window, cx);
            input.select_all(window, cx);
        });
        let replaceable = self.editor.read(cx).is_replaceable();
        let field = if replace_mode && replaceable {
            &self.find_replace
        } else {
            &self.find_query
        };
        field.update(cx, |input, cx| input.focus_handle(cx).focus(window, cx));
    }

    fn sync_text(&mut self, text: &Rope) {
        if &self.text == text {
            return;
        }
        self.text = text.clone();
        let mut state = self.state.borrow_mut();
        if let Some(layout) = state.layout.as_mut() {
            layout.set_text(SharedString::from(text.to_string()));
        }
    }

    fn schedule_highlight(&mut self, text: Rope, cx: &mut Context<Self>) {
        if self.highlighted == text && self.highlighter.is_some() {
            return;
        }
        self.highlighted = text.clone();
        self.highlight_generation = self.highlight_generation.wrapping_add(1);
        let language = self.language.clone();
        if self.highlighter.is_none() {
            self.highlighter = Some(SyntaxHighlighter::new(&language));
        }
        let complete = self.highlighter.as_mut().is_some_and(|highlighter| {
            highlighter.update(None, &text, Some(HIGHLIGHT_SYNC_TIMEOUT))
        });
        if complete {
            cx.notify();
            return;
        }
        let generation = self.highlight_generation;
        if self.highlight_task.is_some() {
            return;
        }
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.highlight_cancel = Some(cancel.clone());
        let executor = cx.background_executor().clone();
        let work = cx.background_spawn(async move {
            executor.timer(HIGHLIGHT_BACKGROUND_DEBOUNCE).await;
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                return None;
            }
            let mut highlighter = SyntaxHighlighter::new(&language);
            highlighter.update(None, &text, None);
            Some(highlighter)
        });
        self.highlight_task = Some(cx.spawn(async move |this, cx| {
            let parsed = work.await;
            let _ = this.update(cx, |this, cx| {
                this.highlight_task = None;
                this.highlight_cancel = None;
                if this.highlight_generation == generation
                    && let Some(highlighter) = parsed
                {
                    this.highlighter = Some(highlighter);
                    cx.notify();
                }
            });
        }));
    }

    fn update_style(&mut self, cx: &App) -> SourceStyle {
        let style = SourceStyle::from_theme(cx);
        if self.styled.as_ref() != Some(&style) {
            self.styled = Some(style.clone());
            if let Some(layout) = self.state.borrow_mut().layout.as_mut() {
                layout.set_style(std::sync::Arc::new(style.clone()));
            }
        }
        style
    }

    fn viewport_metrics(&self, window: &Window) -> (f32, f32, f32, f32) {
        let geometry = self.state.borrow().geometry;
        let fallback = window.viewport_size();
        let width = if geometry.width > 0. {
            geometry.width
        } else {
            (f32::from(fallback.width) * 0.75).max(240.)
        };
        let height = if geometry.viewport.size.height > px(0.) {
            f32::from(geometry.viewport.size.height)
        } else {
            (f32::from(fallback.height) * 0.75).max(160.)
        };
        let offset = self.scroll.offset();
        let scroll_x = (-f32::from(offset.x)).max(0.);
        let scroll_y = (-f32::from(offset.y)).max(0.);
        (width, height, scroll_x, scroll_y)
    }

    fn sync_blink(&mut self, focused: bool, cx: &mut Context<Self>) {
        if self.focused == focused {
            return;
        }
        self.focused = focused;
        self.blink_visible = true;
        self.blink_task = None;
        if focused {
            self.blink_task = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(500))
                        .await;
                    if this
                        .update(cx, |this, cx| {
                            this.blink_visible = !this.blink_visible;
                            cx.notify();
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            }));
        }
        cx.notify();
    }

    /// Move the viewport to an absolute translation. The native harness uses
    /// this instead of synthesising wheel input, which Wayland cannot inject.
    pub(crate) fn set_scroll_offset(&mut self, x: f32, y: f32, cx: &mut Context<Self>) {
        let max = self.scroll.max_offset();
        let target = point(
            px((-x).clamp(-f32::from(max.x), 0.)),
            px((-y).clamp(-f32::from(max.y), 0.)),
        );
        if target != self.scroll.offset() {
            self.scroll.set_offset(target);
        }
        self.follow_caret = false;
        cx.notify();
    }

    fn select(
        &mut self,
        position: Point<Pixels>,
        extend: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (geometry, selection, reversed) = {
            let state = self.state.borrow();
            (
                state.geometry,
                self.editor.read(cx).selected_range(),
                self.editor.read(cx).is_selection_reversed(),
            )
        };
        let offset = self.state.borrow().layout.as_ref().and_then(|layout| {
            let gutter = self.state.borrow().gutter;
            let x = position.x - geometry.origin.x - px(gutter);
            let y = position.y - geometry.origin.y;
            layout.hit_test(point(x, y))
        });
        let Some(offset) = offset else {
            return;
        };
        let anchor = if extend {
            if reversed {
                selection.end
            } else {
                selection.start
            }
        } else {
            offset
        };
        self.editor.update(cx, |editor, cx| {
            let range = anchor.min(offset)..anchor.max(offset);
            editor.set_selected_range_with_direction(range, offset < anchor, cx);
            editor.focus_handle(cx).focus(window, cx);
        });
        cx.notify();
    }

    fn navigate(
        &mut self,
        direction: &str,
        extend: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let (cursor, selection, reversed) = {
            let editor = self.editor.read(cx);
            (
                editor.cursor(),
                editor.selected_range(),
                editor.is_selection_reversed(),
            )
        };
        let anchor = if reversed {
            selection.end
        } else {
            selection.start
        };
        let line = self
            .state
            .borrow()
            .layout
            .as_ref()
            .map(|layout| layout.line_of(cursor));
        let target = match direction {
            "up" | "down" => {
                let Some(line) = line else {
                    return false;
                };
                let layout = self.state.borrow();
                let Some(layout) = layout.layout.as_ref() else {
                    return false;
                };
                let row = layout.row_height();
                if let Some((caret, _)) = layout.caret(cursor) {
                    let y = caret.y + if direction == "up" { -px(row) } else { px(row) };
                    if let Some(hit) = layout.hit_test(point(caret.x, y)) {
                        hit
                    } else {
                        let next = if direction == "up" {
                            line.checked_sub(1)
                        } else if line + 1 < layout.line_count() {
                            Some(line + 1)
                        } else {
                            None
                        };
                        let Some(next) = next else {
                            return false;
                        };
                        let start = layout.line_start(next).unwrap_or(cursor);
                        let end = layout.line_end(next).unwrap_or(start);
                        let column =
                            cursor.saturating_sub(layout.line_start(line).unwrap_or(cursor));
                        start + column.min(end.saturating_sub(start))
                    }
                } else {
                    let next = if direction == "up" {
                        line.checked_sub(1)
                    } else if line + 1 < layout.line_count() {
                        Some(line + 1)
                    } else {
                        None
                    };
                    let Some(next) = next else {
                        return false;
                    };
                    let start = layout.line_start(next).unwrap_or(cursor);
                    let end = layout.line_end(next).unwrap_or(start);
                    let column = cursor.saturating_sub(layout.line_start(line).unwrap_or(cursor));
                    start + column.min(end.saturating_sub(start))
                }
            }
            "home" => line
                .and_then(|line| self.state.borrow().layout.as_ref()?.line_start(line))
                .unwrap_or(0),
            "end" => line
                .and_then(|line| self.state.borrow().layout.as_ref()?.line_range(line))
                .map(|range| {
                    let mut end = range.end;
                    if end > range.start && self.text.chars_at(end).reversed().next() == Some('\n')
                    {
                        end -= 1;
                        if end > range.start
                            && self.text.chars_at(end).reversed().next() == Some('\r')
                        {
                            end -= 1;
                        }
                    }
                    end
                })
                .unwrap_or(0),
            _ => return false,
        };
        let (range, reversed) = if extend {
            (anchor.min(target)..anchor.max(target), target < anchor)
        } else {
            (target..target, false)
        };
        self.editor.update(cx, |editor, cx| {
            editor.set_selected_range_with_direction(range, reversed, cx);
            if !extend {
                editor.focus_handle(cx).focus(window, cx);
            }
        });
        true
    }

    fn move_or_delete(
        &mut self,
        backward: bool,
        unit: Boundary,
        extend: bool,
        delete: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (selection, cursor, editable, text) = {
            let editor = self.editor.read(cx);
            (
                editor.selected_range(),
                editor.cursor(),
                editor.is_editable(),
                editor.text().clone(),
            )
        };
        if delete && !editable {
            return;
        }
        let target = match unit {
            Boundary::Grapheme if !extend && !delete && !selection.is_empty() => {
                if backward {
                    selection.start
                } else {
                    selection.end
                }
            }
            Boundary::Grapheme => grapheme_boundary(&text, cursor, backward),
            Boundary::Word => word_boundary(&text, cursor, backward),
            Boundary::Line => {
                let row = text.offset_to_point(cursor).row;
                if backward {
                    text.line_start_offset(row)
                } else {
                    text.line_start_offset(row) + text.slice_line(row).len()
                        - usize::from(text.slice_line(row).chars().reversed().next() == Some('\r'))
                }
            }
            Boundary::Document => {
                if backward {
                    0
                } else {
                    text.len()
                }
            }
        };
        if delete {
            let range = if !selection.is_empty() {
                selection.clone()
            } else {
                cursor.min(target)..cursor.max(target)
            };
            self.editor.update(cx, |editor, cx| {
                editor.set_selected_range(range, cx);
                editor.replace("", window, cx);
            });
            return;
        }
        let (range, reversed) = if extend {
            let anchor = if self.editor.read(cx).is_selection_reversed() {
                selection.end
            } else {
                selection.start
            };
            (anchor.min(target)..anchor.max(target), target < anchor)
        } else {
            (target..target, false)
        };
        self.editor.update(cx, |editor, cx| {
            editor.set_selected_range_with_direction(range, reversed, cx);
            if !extend {
                editor.focus_handle(cx).focus(window, cx);
            }
        });
    }

    fn insert(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let editable = self.editor.read(cx).is_editable();
        if editable {
            self.editor
                .update(cx, |editor, cx| editor.replace(text.to_owned(), window, cx));
        }
    }

    fn bind_commands(&self, root: Stateful<Div>, cx: &mut Context<Self>) -> Stateful<Div> {
        macro_rules! movement {
            ($root:expr, $action:ty, $back:expr, $unit:ident, $extend:expr, $delete:expr) => {
                $root.on_action(cx.listener(|this, _: &$action, window, cx| {
                    this.move_or_delete($back, Boundary::$unit, $extend, $delete, window, cx);
                }))
            };
        }
        let root = root.key_context("Input");
        let root = movement!(root, input::Backspace, true, Grapheme, false, true);
        let root = movement!(root, input::Delete, false, Grapheme, false, true);
        let root = movement!(
            root,
            input::DeleteToPreviousWordStart,
            true,
            Word,
            false,
            true
        );
        let root = movement!(root, input::DeleteToNextWordEnd, false, Word, false, true);
        let root = movement!(
            root,
            input::DeleteToBeginningOfLine,
            true,
            Line,
            false,
            true
        );
        let root = movement!(root, input::DeleteToEndOfLine, false, Line, false, true);
        let root = movement!(root, input::MoveLeft, true, Grapheme, false, false);
        let root = movement!(root, input::MoveRight, false, Grapheme, false, false);
        let root = movement!(
            root,
            gpui_kit::base::actions::SelectLeft,
            true,
            Grapheme,
            true,
            false
        );
        let root = movement!(
            root,
            gpui_kit::base::actions::SelectRight,
            false,
            Grapheme,
            true,
            false
        );
        let root = movement!(root, input::MoveToPreviousWord, true, Word, false, false);
        let root = movement!(root, input::MoveToNextWord, false, Word, false, false);
        let root = movement!(
            root,
            input::SelectToPreviousWordStart,
            true,
            Word,
            true,
            false
        );
        let root = movement!(root, input::SelectToNextWordEnd, false, Word, true, false);
        let root = movement!(root, input::MoveToStartOfLine, true, Line, false, false);
        let root = movement!(root, input::MoveToEndOfLine, false, Line, false, false);
        let root = movement!(root, input::MoveToStart, true, Document, false, false);
        let root = movement!(root, input::MoveToEnd, false, Document, false, false);
        let root = movement!(root, input::SelectToStart, true, Document, true, false);
        let root = movement!(root, input::SelectToEnd, false, Document, true, false);
        macro_rules! navigation {
            ($root:expr, $action:ty, $key:expr, $extend:expr, $paged:expr, $menu:expr) => {
                $root.on_action(cx.listener(|this, _: &$action, window, cx| {
                    if !$extend
                        && !$paged
                        && $menu.is_some_and(|delta| {
                            this.move_completion(delta, cx) || this.move_code_action(delta, cx)
                        })
                    {
                        return;
                    }
                    let steps = if $paged { page_rows(this, window) } else { 1 };
                    for _ in 0..steps {
                        if !this.navigate($key, $extend, window, cx) {
                            break;
                        }
                    }
                }))
            };
        }
        let root = navigation!(root, input::MoveUp, "up", false, false, Some(-1_isize));
        let root = navigation!(root, input::MoveDown, "down", false, false, Some(1_isize));
        let root = navigation!(root, input::MoveHome, "home", false, false, None::<isize>);
        let root = navigation!(root, input::MoveEnd, "end", false, false, None::<isize>);
        let root = navigation!(
            root,
            gpui_kit::base::actions::SelectUp,
            "up",
            true,
            false,
            None::<isize>
        );
        let root = navigation!(
            root,
            gpui_kit::base::actions::SelectDown,
            "down",
            true,
            false,
            None::<isize>
        );
        let root = navigation!(root, input::MovePageUp, "up", false, true, None::<isize>);
        let root = navigation!(
            root,
            input::MovePageDown,
            "down",
            false,
            true,
            None::<isize>
        );
        root.on_action(cx.listener(|this, _: &input::GoToDefinition, window, cx| {
            this.go_to_definition(window, cx);
        }))
        .on_action(cx.listener(|this, _: &input::ShowCompletions, window, cx| {
            this.editor
                .update(cx, |editor, cx| editor.show_completions(window, cx));
            cx.notify();
        }))
        .on_action(
            cx.listener(|this, _: &input::ToggleCodeActions, window, cx| {
                this.trigger_code_actions(window, cx);
            }),
        )
        .on_action(cx.listener(|this, _: &input::Enter, window, cx| {
            if !this.accept_completion(window, cx) && !this.accept_code_action(window, cx) {
                this.insert("\n", window, cx);
            }
        }))
        .on_action(cx.listener(|this, _: &input::SelectAll, window, cx| {
            this.editor
                .update(cx, |editor, cx| editor.select_all(window, cx));
        }))
        .on_action(cx.listener(|this, _: &input::Copy, _, cx| this.copy(cx)))
        .on_action(cx.listener(|this, _: &input::Cut, window, cx| {
            this.copy(cx);
            if !this.editor.read(cx).selected_range().is_empty() {
                this.insert("", window, cx);
            }
        }))
        .on_action(cx.listener(|this, _: &input::Paste, window, cx| {
            let item = cx.read_from_clipboard();
            this.paste_item(item, window, cx);
        }))
        .on_action(cx.listener(|this, _: &input::Undo, window, cx| {
            if let Some(session) = this.session.upgrade() {
                session.update(cx, |session, cx| session.undo_source(window, cx));
            }
        }))
        .on_action(cx.listener(|this, _: &input::Redo, window, cx| {
            if let Some(session) = this.session.upgrade() {
                session.update(cx, |session, cx| session.redo_source(window, cx));
            }
        }))
        .on_action(cx.listener(|this, _: &input::Escape, window, cx| {
            if this.dismiss_completion(cx) || this.dismiss_code_actions(cx) {
                return;
            }
            this.editor
                .update(cx, |editor, cx| editor.unmark_text(window, cx));
        }))
    }

    fn copy(&self, cx: &mut Context<Self>) {
        let editor = self.editor.read(cx);
        if !editor.selected_range().is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                editor.selected_text().to_string(),
            ));
        }
    }

    fn register_input(&self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let focus = self.editor.read(cx).focus_handle(cx);
        window.handle_input(
            &focus,
            gpui_kit::ElementInputHandler::new(bounds, cx.entity()),
            cx,
        );
    }

    fn source_at(&self, position: Point<Pixels>) -> Option<usize> {
        let state = self.state.borrow();
        let geometry = state.geometry;
        let layout = state.layout.as_ref()?;
        layout.hit_test(point(
            position.x - geometry.origin.x - px(state.gutter),
            position.y - geometry.origin.y,
        ))
    }

    /// Paint the completion menu the retained editor model is presenting.
    ///
    /// The Kit editor element renders its own menu, so a host that owns the
    /// visible text must mirror the same public overlay state: the items and
    /// revisions come from `EditorState`, and the row geometry comes from this
    /// surface's own shaped window.
    fn completion_popup(
        &mut self,
        placement: PopupPlacement,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (open, revision, len) = {
            let editor = self.editor.read(cx);
            let menu = editor.completion_menu_state();
            (menu.open, menu.revision(), menu.items.len())
        };
        if !open || len == 0 {
            self.completion_selected = 0;
            return None;
        }
        if revision != self.completion_revision {
            self.completion_revision = revision;
            self.completion_selected = 0;
        }
        self.completion_selected = self.completion_selected.min(len - 1);
        let selected = self.completion_selected;
        let start = (selected + 1).saturating_sub(COMPLETION_ROWS);
        let end = (start + COMPLETION_ROWS).min(len);
        let items = {
            let editor = self.editor.read(cx);
            editor.completion_menu_state().items[start..end].to_vec()
        };
        let theme = cx.theme();
        let (foreground, muted, active, hover) = (
            theme.popover_foreground,
            theme.muted_foreground,
            theme.list_active,
            theme.list_hover,
        );
        let mut rows = Vec::with_capacity(items.len());
        for (offset, item) in items.iter().enumerate() {
            let index = start + offset;
            let mut row = div()
                .id(ElementId::Name(
                    format!("completion-row-{index}-{}", item.label).into(),
                ))
                .h(px(placement.row_height))
                .w_full()
                .px_1p5()
                .h_flex()
                .items_center()
                .gap_2()
                .rounded(ui::radius_sm(cx))
                .when(index == selected, |row| row.bg(active))
                .hover(|row| row.bg(hover))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_size(px(placement.font_size))
                        .text_color(foreground)
                        .child(SharedString::from(item.label.clone())),
                );
            if let Some(detail) = item.detail.clone() {
                row = row.child(
                    div()
                        .flex_none()
                        .whitespace_nowrap()
                        .text_size(px((placement.font_size - 2.).max(8.)))
                        .text_color(muted)
                        .child(SharedString::from(detail)),
                );
            }
            let row = row.on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                    this.commit_completion(index, window, cx);
                    cx.stop_propagation();
                }),
            );
            rows.push(row.into_any_element());
        }
        Some(
            ui::popover_surface(cx)
                .id("source-completion-menu")
                .absolute()
                .left(px(placement.left))
                .top(px(placement.top))
                .w(px(placement.width))
                .p_1()
                .v_flex()
                .gap_0p5()
                .occlude()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .children(rows)
                .into_any_element(),
        )
    }

    /// Move the menu selection; `false` leaves the action to the caret.
    fn move_completion(&mut self, delta: isize, cx: &mut Context<Self>) -> bool {
        let len = {
            let editor = self.editor.read(cx);
            let menu = editor.completion_menu_state();
            if !menu.open {
                return false;
            }
            menu.items.len()
        };
        if len == 0 {
            return false;
        }
        let next = (self.completion_selected as isize + delta).clamp(0, len as isize - 1);
        self.completion_selected = next as usize;
        cx.notify();
        true
    }

    /// Insert the selected completion, replacing the text that opened the menu.
    fn accept_completion(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let open = {
            let editor = self.editor.read(cx);
            let menu = editor.completion_menu_state();
            menu.open && !menu.items.is_empty()
        };
        if !open {
            return false;
        }
        self.commit_completion(self.completion_selected, window, cx);
        true
    }

    fn commit_completion(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some((item, range)) = ({
            let editor = self.editor.read(cx);
            let menu = editor.completion_menu_state();
            let end = editor.cursor();
            menu.items
                .get(index)
                .cloned()
                .map(|item| (item, menu.trigger_start_offset.unwrap_or(end)..end))
        }) else {
            return;
        };
        self.editor.update(cx, |editor, cx| {
            editor.insert_completion(&item, range, window, cx);
            editor.dismiss_completion_overlay(cx);
        });
        self.completion_selected = 0;
        cx.notify();
    }

    /// Close the completion menu; `false` when none was open.
    fn dismiss_completion(&mut self, cx: &mut Context<Self>) -> bool {
        let open = self.editor.read(cx).completion_menu_state().open;
        if !open {
            return false;
        }
        self.editor
            .update(cx, |editor, cx| editor.dismiss_completion_overlay(cx));
        self.completion_selected = 0;
        true
    }

    /// Mirror the retained editor's diagnostic popover while the pointer is
    /// over a squiggle.
    ///
    /// The entry and its content stay on `EditorState`, so an action that
    /// clears the popover there also closes this host's copy.
    fn update_diagnostic_hover(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let hit = self.source_at(position).and_then(|offset| {
            let entry = self
                .editor
                .read(cx)
                .diagnostics()
                .and_then(|set| set.for_offset(offset))
                .cloned()?;
            Some((offset, entry))
        });
        let Some((offset, entry)) = hit else {
            self.clear_diagnostic_hover(cx);
            return;
        };
        if self.editor.read(cx).diagnostic_popover().as_deref() == Some(&entry) {
            return;
        }
        self.diagnostic_anchor = Some(offset);
        self.editor
            .update(cx, |editor, cx| editor.present_diagnostic(entry, cx));
    }

    fn clear_diagnostic_hover(&mut self, cx: &mut Context<Self>) {
        self.diagnostic_anchor = None;
        self.editor
            .update(cx, |editor, cx| editor.clear_diagnostic_popover(cx));
    }

    /// Ask the language server for the hover at the pointed offset.
    ///
    /// The Kit editor element owns this trigger internally, so the host
    /// rebuilds the same sequence on its own geometry: capture the word range,
    /// debounce until the pointer rests, then publish the result through the
    /// retained editor's public hover state. Every pointer move replaces the
    /// pending task, so positions the pointer passes over never reach the
    /// server.
    fn update_hover(
        &mut self,
        position: Point<Pixels>,
        alt: bool,
        secondary: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if alt {
            self.clear_hover(cx);
            self.clear_definition(cx);
            return;
        }
        if secondary {
            self.clear_hover(cx);
            self.update_definition_hover(position, window, cx);
            return;
        }
        self.clear_definition(cx);
        let Some(offset) = self.source_at(position) else {
            self.clear_hover(cx);
            return;
        };
        let Some(provider) = self.editor.read(cx).lsp().hover_provider.clone() else {
            return;
        };
        if self
            .editor
            .read(cx)
            .hover_popover()
            .is_some_and(|popover| popover.symbol_range.contains(&offset))
        {
            return;
        }
        let text = self.editor.read(cx).text().clone();
        let mut symbol_range = text.word_range(offset).unwrap_or(offset..offset);
        let should_delay = self.editor.read(cx).hover_popover().is_none();
        let editor = self.editor.clone();
        self.hover_task = Some(cx.spawn_in(window, async move |_, cx| {
            if should_delay {
                cx.background_executor().timer(HOVER_DELAY).await;
            }
            let response = editor.update_in(cx, |editor, window, cx| {
                provider.hover(editor.text(), offset, window, cx)
            })?;
            let result = response.await;
            editor.update(cx, |editor, cx| match result {
                Ok(Some(hover)) => {
                    if let Some(range) = hover.range {
                        let start = editor.text().position_to_offset(&range.start);
                        let end = editor.text().position_to_offset(&range.end);
                        symbol_range = start..end;
                    }
                    editor.present_hover(symbol_range, hover, cx);
                }
                _ => editor.clear_hover_state(cx),
            });
            Ok(())
        }));
    }

    fn clear_hover(&mut self, cx: &mut Context<Self>) {
        self.hover_task = None;
        if self.editor.read(cx).hover_popover().is_some() {
            self.editor
                .update(cx, |editor, cx| editor.clear_hover_state(cx));
        }
    }

    /// Resolve definitions for the symbol under a modifier-held pointer.
    ///
    /// The Kit element keeps this state private, so the host stores the same
    /// range/location pair: the underline comes from its own shaped runs and a
    /// secondary click jumps through the public provider.
    fn update_definition_hover(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(offset) = self.source_at(position) else {
            self.clear_definition(cx);
            return;
        };
        let Some(provider) = self.editor.read(cx).lsp().definition_provider.clone() else {
            return;
        };
        if self
            .definition
            .as_ref()
            .is_some_and(|definition| definition.symbol_range.contains(&offset))
        {
            return;
        }
        let text = self.editor.read(cx).text().clone();
        let mut symbol_range = text.word_range(offset).unwrap_or(offset..offset);
        self.definition_task = Some(cx.spawn_in(window, async move |this, cx| {
            let response = this.update_in(cx, |_, window, cx| {
                provider.definitions(&text, offset, window, cx)
            })?;
            let locations = response.await?;
            let _ = this.update(cx, |this, cx| {
                if let Some(first) = locations.first() {
                    if let Some(range) = first.origin_selection_range {
                        let text = this.editor.read(cx).text().clone();
                        let start = text.position_to_offset(&range.start);
                        let end = text.position_to_offset(&range.end);
                        symbol_range = start..end;
                    }
                    this.definition = Some(DefinitionHover {
                        symbol_range,
                        locations,
                    });
                } else {
                    this.definition = None;
                }
                cx.notify();
            });
            Ok(())
        }));
    }

    fn clear_definition(&mut self, cx: &mut Context<Self>) {
        self.definition_task = None;
        if self.definition.take().is_some() {
            cx.notify();
        }
    }

    /// Resolve and follow the definition at the caret (F12).
    fn go_to_definition(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let offset = self.editor.read(cx).cursor();
        let Some(provider) = self.editor.read(cx).lsp().definition_provider.clone() else {
            return;
        };
        let editor = self.editor.clone();
        self.definition_task = Some(cx.spawn_in(window, async move |_, cx| {
            let response = editor.update_in(cx, |editor, window, cx| {
                provider.definitions(editor.text(), offset, window, cx)
            })?;
            let locations = response.await?;
            editor.update_in(cx, |editor, window, cx| {
                if let Some(location) = locations.first() {
                    jump_to_definition(editor, location, window, cx);
                }
            })?;
            Ok(())
        }));
    }

    /// Follow the already-resolved definition under a secondary click.
    fn follow_definition_at(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(offset) = self.source_at(position) else {
            return false;
        };
        let Some(location) = self.definition.as_ref().and_then(|definition| {
            definition
                .symbol_range
                .contains(&offset)
                .then(|| definition.locations.first().cloned())
                .flatten()
        }) else {
            return false;
        };
        self.clear_definition(cx);
        self.editor.update(cx, |editor, cx| {
            jump_to_definition(editor, &location, window, cx)
        });
        true
    }

    /// Paint the hover popover the retained editor is presenting.
    fn hover_popup(
        &self,
        placement: PopupPlacement,
        anchor: usize,
        hover: &lsp_types::Hover,
        cx: &App,
    ) -> AnyElement {
        let contents = hover_contents(hover);
        ui::popover_surface(cx)
            .id("source-hover-popover")
            .absolute()
            .left(px(placement.left))
            .top(px(placement.top))
            .w(px(placement.width))
            .px_2()
            .py_1p5()
            .text_size(px(placement.font_size))
            .child(TextView::markdown(("source-hover-text", anchor), contents).selectable(false))
            .into_any_element()
    }

    /// Ask every code action provider for actions at the current selection.
    fn trigger_code_actions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let providers = self.editor.read(cx).lsp().code_action_providers.clone();
        if providers.is_empty() {
            return;
        }
        let range = self.editor.read(cx).selected_range();
        let state = self.editor.clone();
        cx.spawn_in(window, async move |_, cx| {
            let mut responses = Vec::with_capacity(providers.len());
            cx.update(|window, cx| {
                for provider in providers {
                    let response = provider.code_actions(state.clone(), range.clone(), window, cx);
                    responses.push((provider.id(), response));
                }
            })?;
            let mut items = Vec::new();
            for (provider_id, response) in responses {
                if let Ok(actions) = response.await {
                    items.extend(actions.into_iter().map(|action| input::CodeActionItem {
                        provider_id: provider_id.clone(),
                        action,
                    }));
                }
            }
            state.update(cx, |editor, cx| editor.present_code_actions(items, cx));
            Ok::<(), anyhow::Error>(())
        })
        .detach();
    }

    /// Paint the code action menu the retained editor is presenting.
    fn code_action_popup(
        &mut self,
        placement: PopupPlacement,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (open, revision, len) = {
            let editor = self.editor.read(cx);
            let menu = editor.code_action_menu_state();
            (menu.open, menu.revision(), menu.items.len())
        };
        if !open || len == 0 {
            self.code_action_selected = 0;
            return None;
        }
        if revision != self.code_action_revision {
            self.code_action_revision = revision;
            self.code_action_selected = 0;
        }
        self.code_action_selected = self.code_action_selected.min(len - 1);
        let selected = self.code_action_selected;
        let start = (selected + 1).saturating_sub(COMPLETION_ROWS);
        let end = (start + COMPLETION_ROWS).min(len);
        let items = {
            let editor = self.editor.read(cx);
            editor.code_action_menu_state().items[start..end].to_vec()
        };
        let theme = cx.theme();
        let (foreground, active, hover) = (
            theme.popover_foreground,
            theme.list_active,
            theme.list_hover,
        );
        let mut rows = Vec::with_capacity(items.len());
        for (offset, item) in items.iter().enumerate() {
            let index = start + offset;
            let row = div()
                .id(ElementId::Name(
                    format!("code-action-row-{index}-{}", item.action.title).into(),
                ))
                .h(px(placement.row_height))
                .w_full()
                .px_1p5()
                .h_flex()
                .items_center()
                .rounded(ui::radius_sm(cx))
                .when(index == selected, |row| row.bg(active))
                .hover(|row| row.bg(hover))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_size(px(placement.font_size))
                        .text_color(foreground)
                        .child(SharedString::from(item.action.title.clone())),
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                        this.commit_code_action(index, window, cx);
                        cx.stop_propagation();
                    }),
                );
            rows.push(row.into_any_element());
        }
        Some(
            ui::popover_surface(cx)
                .id("source-code-action-menu")
                .absolute()
                .left(px(placement.left))
                .top(px(placement.top))
                .w(px(placement.width))
                .p_1()
                .v_flex()
                .gap_0p5()
                .occlude()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .children(rows)
                .into_any_element(),
        )
    }

    /// Move the menu selection; `false` leaves the action to the caret.
    fn move_code_action(&mut self, delta: isize, cx: &mut Context<Self>) -> bool {
        let len = {
            let editor = self.editor.read(cx);
            let menu = editor.code_action_menu_state();
            if !menu.open {
                return false;
            }
            menu.items.len()
        };
        if len == 0 {
            return false;
        }
        let next = (self.code_action_selected as isize + delta).clamp(0, len as isize - 1);
        self.code_action_selected = next as usize;
        cx.notify();
        true
    }

    /// Apply the selected code action; `false` when the menu was closed.
    fn accept_code_action(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let open = {
            let editor = self.editor.read(cx);
            let menu = editor.code_action_menu_state();
            menu.open && !menu.items.is_empty()
        };
        if !open {
            return false;
        }
        self.commit_code_action(self.code_action_selected, window, cx);
        true
    }

    fn commit_code_action(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = ({
            let editor = self.editor.read(cx);
            editor.code_action_menu_state().items.get(index).cloned()
        }) else {
            return;
        };
        self.editor.update(cx, |editor, cx| {
            editor.perform_code_action(&item, window, cx);
            editor.dismiss_code_action_overlay(cx);
        });
        self.code_action_selected = 0;
        cx.notify();
    }

    /// Step the retained search session; the view reveals the match it lands on.
    fn find_step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let moved = self.editor.update(cx, |editor, cx| {
            let moved = if forward {
                editor.next_search_match(cx)
            } else {
                editor.previous_search_match(cx)
            };
            if moved.is_some() {
                // The Kit element would repaint off its own scroll handle; this
                // view owns neither that layout nor its scroll, so notify here.
                cx.notify();
            }
            moved.is_some()
        });
        if moved {
            cx.notify();
        }
    }

    /// Replace the current match, or every match, with the replacement field's
    /// value.
    fn replace_matches(&mut self, all: bool, window: &mut Window, cx: &mut Context<Self>) {
        let replacement = self.find_replace.read(cx).value().to_string();
        self.editor.update(cx, |editor, cx| {
            if all {
                editor.replace_all_search_matches(&replacement, window, cx);
            } else {
                editor.replace_current_search_match(&replacement, window, cx);
            }
        });
        cx.notify();
    }

    /// Close the search session and give the editor its focus back.
    fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            editor.close_search(cx);
            editor.focus_handle(cx).focus(window, cx);
        });
        self.find_activation = self.editor.read(cx).search_activation_revision();
        self.search_key = None;
        self.search_reveal = None;
        cx.notify();
    }

    /// Paint the search bar over the shaped viewport.
    fn find_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let session = self.editor.read(cx).search_session().clone();
        if !session.open {
            return None;
        }
        let theme = cx.theme();
        let replaceable = self.editor.read(cx).is_replaceable();
        let replace_mode = session.replace_mode && replaceable;
        let has_matches = !session.matcher.is_empty();
        let count = div()
            .flex_none()
            .min_w(rems(4.5))
            .text_right()
            .font_family(theme.mono_font_family.clone())
            .text_size(px(11.))
            .text_color(if has_matches {
                theme.foreground
            } else {
                theme.muted_foreground
            })
            .child(SharedString::from(session.matcher.label()));
        let previous = {
            let view = cx.entity();
            ui::icon_button(
                "find-previous",
                IconName::ChevronUp,
                tr!("editor.source.find_previous"),
            )
            .disabled(!has_matches)
            .on_click(move |_, _, cx| {
                let view = view.clone();
                view.update(cx, |this, cx| this.find_step(false, cx));
            })
        };
        let next = {
            let view = cx.entity();
            ui::icon_button(
                "find-next",
                IconName::ChevronDown,
                tr!("editor.source.find_next"),
            )
            .disabled(!has_matches)
            .on_click(move |_, _, cx| {
                let view = view.clone();
                view.update(cx, |this, cx| this.find_step(true, cx));
            })
        };
        let close = {
            let view = cx.entity();
            ui::icon_button("find-close", IconName::X, tr!("editor.source.find_close")).on_click(
                move |_, window, cx| {
                    let view = view.clone();
                    view.update(cx, |this, cx| this.close_find(window, cx));
                },
            )
        };
        let row = div()
            .h_flex()
            .items_center()
            .gap_1()
            .child(
                div()
                    .on_action(cx.listener(|this, action: &input::Enter, _, cx| {
                        this.find_step(!action.shift, cx);
                        cx.stop_propagation();
                    }))
                    .child(
                        Input::new(&self.find_query)
                            .small()
                            .w(rems(13.75))
                            .aria_label(tr!("editor.source.find_in_document")),
                    ),
            )
            .child(count)
            .child(previous)
            .child(next)
            .child(close);
        let replace = replace_mode.then(|| {
            let replace_one = cx.entity();
            let replace_all = cx.entity();
            div()
                .h_flex()
                .items_center()
                .gap_1()
                .child(
                    div()
                        .on_action(cx.listener(|this, _: &input::Enter, window, cx| {
                            this.replace_matches(false, window, cx);
                            cx.stop_propagation();
                        }))
                        .child(
                            Input::new(&self.find_replace)
                                .small()
                                .w(rems(13.75))
                                .aria_label(tr!("editor.source.replace_with")),
                        ),
                )
                .child(
                    Button::new("find-replace")
                        .small()
                        .ghost()
                        .label(tr!("editor.source.replace"))
                        .disabled(!has_matches)
                        .on_click(move |_, window, cx| {
                            let view = replace_one.clone();
                            view.update(cx, |this, cx| this.replace_matches(false, window, cx));
                        }),
                )
                .child(
                    Button::new("find-replace-all")
                        .small()
                        .ghost()
                        .label(tr!("editor.source.replace_all"))
                        .disabled(!has_matches)
                        .on_click(move |_, window, cx| {
                            let view = replace_all.clone();
                            view.update(cx, |this, cx| this.replace_matches(true, window, cx));
                        }),
                )
        });
        Some(
            ui::popover_surface(cx)
                .id("source-find-bar")
                .absolute()
                .top_2()
                .right_2()
                .occlude()
                .v_flex()
                .gap_1()
                .p_1p5()
                .on_action(cx.listener(|this, _: &input::Escape, window, cx| {
                    this.close_find(window, cx);
                    cx.stop_propagation();
                }))
                .child(row)
                .children(replace)
                .into_any_element(),
        )
    }

    /// Close the code action menu; `false` when none was open.
    fn dismiss_code_actions(&mut self, cx: &mut Context<Self>) -> bool {
        let open = self.editor.read(cx).code_action_menu_state().open;
        if !open {
            return false;
        }
        self.editor
            .update(cx, |editor, cx| editor.dismiss_code_action_overlay(cx));
        self.code_action_selected = 0;
        true
    }

    /// Paint the diagnostic popover the retained editor is presenting.
    fn diagnostic_popup(
        &self,
        placement: PopupPlacement,
        entry: &DiagnosticEntry,
        cx: &App,
    ) -> AnyElement {
        let status = &cx.theme().highlight_theme.style.status;
        let (border, background, foreground) = match entry.severity {
            DiagnosticSeverity::Error => (
                status.error_border(cx),
                status.error_background(cx),
                status.error(cx),
            ),
            DiagnosticSeverity::Warning => (
                status.warning_border(cx),
                status.warning_background(cx),
                status.warning(cx),
            ),
            DiagnosticSeverity::Info => (
                status.info_border(cx),
                status.info_background(cx),
                status.info(cx),
            ),
            DiagnosticSeverity::Hint => (
                status.hint_border(cx),
                status.hint_background(cx),
                status.hint(cx),
            ),
        };
        let mut body = div().child(entry.message.clone());
        if let Some(code) = entry.code.as_ref() {
            body = body.child(
                div()
                    .mt_1()
                    .text_size(px((placement.font_size - 2.).max(8.)))
                    .child(code.clone()),
            );
        }
        ui::popover_surface(cx)
            .id("source-diagnostic-popover")
            .absolute()
            .left(px(placement.left))
            .top(px(placement.top))
            .w(px(placement.width))
            .px_2()
            .py_1p5()
            .border_color(border)
            .bg(background)
            .text_color(foreground)
            .text_size(px(placement.font_size))
            .child(body)
            .into_any_element()
    }
}

/// Follow an LSP definition the way the Kit editor does: let the host show
/// external/virtual documents first, then open URLs or move the selection.
fn jump_to_definition(
    editor: &mut EditorState,
    location: &lsp_types::LocationLink,
    window: &mut Window,
    cx: &mut Context<EditorState>,
) {
    let external = matches!(
        location.target_uri.scheme().map(|scheme| scheme.as_str()),
        Some("http" | "https")
    );
    if let Some(handler) = editor.lsp().show_document.clone() {
        let params = lsp_types::ShowDocumentParams {
            uri: location.target_uri.clone(),
            external: Some(external),
            take_focus: Some(true),
            selection: Some(location.target_selection_range),
        };
        if handler(&params, window, cx) {
            return;
        }
    }
    if external {
        cx.open_url(&location.target_uri.to_string());
        return;
    }
    let text = editor.text().clone();
    let start = text.position_to_offset(&location.target_selection_range.start);
    let end = text.position_to_offset(&location.target_selection_range.end);
    editor.set_selected_range(start..end, cx);
}

/// Flatten LSP hover contents into the Markdown the popover presents.
fn hover_contents(hover: &lsp_types::Hover) -> SharedString {
    let marked = |value: &lsp_types::MarkedString| match value {
        lsp_types::MarkedString::String(text) => text.clone(),
        lsp_types::MarkedString::LanguageString(code) => code.value.clone(),
    };
    let text = match &hover.contents {
        lsp_types::HoverContents::Scalar(value) => marked(value),
        lsp_types::HoverContents::Array(values) => {
            values.iter().map(marked).collect::<Vec<_>>().join("\n\n")
        }
        lsp_types::HoverContents::Markup(markup) => markup.value.clone(),
    };
    SharedString::from(text)
}

/// Estimated hover height, used to choose the side of the symbol.
fn hover_height(contents: &str, width: f32, font_size: f32) -> f32 {
    let per_line = ((width - 16.) / (font_size * 0.6)).max(8.);
    let lines = contents
        .lines()
        .map(|line| ((line.chars().count() as f32 / per_line).ceil() as usize).max(1))
        .sum::<usize>()
        .max(1);
    lines as f32 * font_size * 1.4 + 10.
}

/// Estimated popover height, used to choose the side of the squiggle.
fn diagnostic_height(entry: &DiagnosticEntry, width: f32, font_size: f32) -> f32 {
    let per_line = ((width - 16.) / (font_size * 0.6)).max(8.);
    let mut lines = 0usize;
    for line in entry.message.lines() {
        lines += ((line.chars().count() as f32 / per_line).ceil() as usize).max(1);
    }
    let code = if entry.code.is_some() {
        font_size + 3.
    } else {
        0.
    };
    lines.max(1) as f32 * font_size * 1.4 + 10. + code
}

fn page_rows(surface: &SourceSurface, window: &Window) -> usize {
    let (_, height, _, _) = surface.viewport_metrics(window);
    let row = surface
        .state
        .borrow()
        .layout
        .as_ref()
        .map_or(20., |layout| layout.row_height());
    (height / row).max(1.).floor() as usize
}

#[derive(Clone, Copy)]
enum Boundary {
    Grapheme,
    Word,
    Line,
    Document,
}

/// Active search session projected onto the shaped window.
struct SearchHighlights<'a> {
    ranges: &'a [Range<usize>],
    current: usize,
    active: gpui_kit::Hsla,
    inactive: gpui_kit::Hsla,
}

/// Syntax and diagnostic runs for the shaped source window.
struct ThemedSourceRuns<'a> {
    highlighter: Option<&'a SyntaxHighlighter>,
    theme: &'a HighlightTheme,
    style: Arc<SourceStyle>,
    diagnostics: Option<&'a DiagnosticSet>,
    diagnostic_colors: DiagnosticColors,
    /// The symbol range the modifier-hover definition query resolved.
    definition: Option<&'a (Range<usize>, HighlightStyle)>,
    search: Option<SearchHighlights<'a>>,
}

impl SourceRuns for ThemedSourceRuns<'_> {
    fn runs(&self, range: Range<usize>) -> Vec<TextRun> {
        let styles = self
            .highlighter
            .map(|highlighter| highlighter.styles(&range, self.theme))
            .unwrap_or_default();
        let diagnostics: Vec<(Range<usize>, HighlightStyle)> = self
            .diagnostics
            .map(|set| {
                set.range(range.clone())
                    .filter_map(|entry| {
                        let start = entry.range.start.max(range.start);
                        let end = entry.range.end.min(range.end);
                        (start < end).then(|| {
                            (
                                start..end,
                                diagnostic_underline(entry.severity, self.diagnostic_colors),
                            )
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut extras = diagnostics;
        if let Some(search) = self.search.as_ref() {
            let first = search
                .ranges
                .partition_point(|span| span.end <= range.start);
            for (index, span) in search
                .ranges
                .iter()
                .enumerate()
                .skip(first)
                .take_while(|(_, span)| span.start < range.end)
            {
                let start = span.start.max(range.start);
                let end = span.end.min(range.end);
                if start >= end {
                    continue;
                }
                extras.push((
                    start..end,
                    HighlightStyle {
                        background_color: Some(if index == search.current {
                            search.active
                        } else {
                            search.inactive
                        }),
                        ..Default::default()
                    },
                ));
            }
        }
        if let Some((span, style)) = self.definition {
            let start = span.start.max(range.start);
            let end = span.end.min(range.end);
            if start < end {
                extras.push((start..end, *style));
            }
        }
        let mut runs = Vec::with_capacity(styles.len() + extras.len());
        let mut cursor = range.start;
        let combined: Vec<(Range<usize>, HighlightStyle)> = if extras.is_empty() {
            styles
        } else {
            gpui_kit::combine_highlights(extras, styles).collect()
        };
        for (span, style) in combined {
            let start = span.start.max(range.start).min(range.end);
            let end = span.end.max(range.start).min(range.end);
            if start > cursor {
                runs.push(plain_run(&self.style, start - cursor));
                cursor = start;
            }
            if end <= cursor {
                continue;
            }
            runs.push(styled_run(&self.style, end - cursor, &style));
            cursor = end;
        }
        if cursor < range.end {
            runs.push(plain_run(&self.style, range.end - cursor));
        }
        if runs.is_empty() {
            runs.push(plain_run(&self.style, range.len()));
        }
        runs
    }
}

fn diagnostic_underline(severity: DiagnosticSeverity, colors: DiagnosticColors) -> HighlightStyle {
    let color = match severity {
        DiagnosticSeverity::Error => colors.error,
        DiagnosticSeverity::Warning => colors.warning,
        DiagnosticSeverity::Info => colors.info,
        DiagnosticSeverity::Hint => colors.hint,
    };
    HighlightStyle {
        underline: Some(UnderlineStyle {
            color: Some(color),
            thickness: px(1.),
            wavy: true,
        }),
        ..Default::default()
    }
}

fn plain_run(style: &SourceStyle, len: usize) -> TextRun {
    TextRun {
        len,
        font: style.font.clone(),
        color: style.foreground,
        background_color: None,
        underline: None,
        strikethrough: None,
    }
}

fn styled_run(style: &SourceStyle, len: usize, highlight: &HighlightStyle) -> TextRun {
    let mut font = style.font.clone();
    if let Some(weight) = highlight.font_weight {
        font.weight = weight;
    }
    if let Some(font_style) = highlight.font_style {
        font.style = font_style;
    }
    TextRun {
        len,
        font,
        color: highlight.color.unwrap_or(style.foreground),
        background_color: highlight.background_color,
        underline: highlight.underline,
        strikethrough: highlight.strikethrough,
    }
}

impl Render for SourceSurface {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let render_started = Instant::now();
        let Some(session) = self.session.upgrade() else {
            return div().size_full().into_any_element();
        };
        let _ = session;
        let (text, selection, cursor, focused) = {
            let editor = self.editor.read(cx);
            (
                editor.text().clone(),
                editor.selected_range(),
                editor.cursor(),
                editor.focus_handle(cx).is_focused(window),
            )
        };
        let style = self.update_style(cx);
        self.sync_text(&text);
        if self.highlighter.is_none() {
            self.highlighter = Some(SyntaxHighlighter::new(&self.language));
        }
        if self.highlighted != text {
            self.schedule_highlight(text.clone(), cx);
        }
        self.sync_blink(focused, cx);

        let (width, height, mut scroll_x, mut scroll_y) = self.viewport_metrics(window);
        let gutter = gutter_width(self.state.borrow().layout.as_ref(), &style);
        let content_width = (width - gutter).max(80.);
        let highlight_theme = cx.theme().highlight_theme.clone();
        let status = &highlight_theme.style.status;
        let diagnostic_colors = DiagnosticColors {
            error: status.error(cx),
            warning: status.warning(cx),
            info: status.info(cx),
            hint: status.hint(cx),
        };
        let definition_run = self.definition.as_ref().map(|definition| {
            let mut style = highlight_theme.style("link_text").unwrap_or_default();
            style.underline = Some(UnderlineStyle {
                color: style.color,
                thickness: px(1.),
                wavy: false,
            });
            (definition.symbol_range.clone(), style)
        });
        let selection_color = cx.theme().selection;
        let search_ranges = {
            let editor = self.editor.read(cx);
            let session = editor.search_session();
            (session.is_active() && !session.matcher.is_empty()).then(|| {
                (
                    session.matcher.matched_ranges(),
                    session.matcher.current_match_index(),
                )
            })
        };
        if let Some((ranges, current)) = search_ranges.as_ref() {
            let key = (Rc::as_ptr(ranges) as usize, *current, ranges.len());
            if self.search_key != Some(key) {
                self.search_key = Some(key);
                self.search_reveal = ranges.get(*current).map(|span| span.start);
            }
        } else {
            self.search_key = None;
            self.search_reveal = None;
        }
        let prepare_started = Instant::now();
        {
            let editor = self.editor.read(cx);
            let diagnostics = editor.diagnostics();
            let mut state = self.state.borrow_mut();
            if state.layout.is_none() {
                state.layout = Some(SourceLayout::new(
                    SharedString::from(text.to_string()),
                    Arc::new(style.clone()),
                    content_width,
                ));
            }
            state.selection = selection.clone();
            state.caret = Some(cursor);
            state.gutter = gutter;
            state.caret_visible = self.blink_visible && focused && selection.is_empty();
            let layout = state
                .layout
                .as_mut()
                .expect("the layout is created before it is read");
            layout.set_width(content_width);
            layout.set_style(Arc::new(style.clone()));
            let runs = ThemedSourceRuns {
                highlighter: self.highlighter.as_ref(),
                theme: &highlight_theme,
                style: Arc::new(style.clone()),
                diagnostics,
                diagnostic_colors,
                definition: definition_run.as_ref(),
                search: search_ranges
                    .as_ref()
                    .map(|(ranges, current)| SearchHighlights {
                        ranges: ranges.as_slice(),
                        current: *current,
                        active: selection_color,
                        inactive: selection_color.opacity(0.45),
                    }),
            };
            let focus = self.search_reveal.unwrap_or(cursor);
            let _prepared = layout.prepare(
                window.text_system(),
                SourceViewport {
                    scroll_x,
                    scroll_y,
                    width: content_width,
                    height,
                },
                Some(focus),
                &runs,
            );
            state.active_line = Some(layout.line_of(cursor));
        }
        let prepare_elapsed = prepare_started.elapsed();
        let (stats, total_height, total_width, row_height) = {
            let state = self.state.borrow();
            let layout = state.layout.as_ref().expect("layout exists");
            (
                layout.stats(),
                layout.total_height(),
                layout.total_width() + gutter,
                layout.row_height(),
            )
        };
        if let Some(offset) = self.search_reveal {
            let (line, x, shaped) = {
                let state = self.state.borrow();
                let layout = state.layout.as_ref().expect("layout exists");
                let (position, _) = layout.caret(offset).unzip();
                (
                    layout.line_of(offset),
                    position.map(|position| f32::from(position.x)),
                    position.is_some(),
                )
            };
            let top = line as f32 * row_height;
            let x = x.unwrap_or(0.);
            let mut next_x = scroll_x;
            let mut next_y = scroll_y;
            if x < scroll_x {
                next_x = x;
            } else if x + 1. > scroll_x + content_width {
                next_x = x + 1. - content_width;
            }
            if top < scroll_y {
                next_y = top;
            } else if top + row_height > scroll_y + height {
                next_y = top + row_height - height;
            }
            if next_x != scroll_x || next_y != scroll_y {
                let max = self.scroll.max_offset();
                self.scroll.set_offset(point(
                    px((-next_x).clamp(-f32::from(max.x), 0.)),
                    px((-next_y).clamp(-f32::from(max.y), 0.)),
                ));
                self.follow_caret = false;
            }
            scroll_x = next_x;
            scroll_y = next_y;
            if shaped {
                self.search_reveal = None;
            } else {
                window.request_animation_frame();
            }
        }
        let follow = self.last_cursor != Some(cursor);
        self.last_cursor = Some(cursor);
        if follow {
            self.follow_caret = true;
        }
        if self.follow_caret {
            let caret = self
                .state
                .borrow()
                .layout
                .as_ref()
                .and_then(|layout| layout.caret(cursor));
            let line = self
                .state
                .borrow()
                .layout
                .as_ref()
                .map_or(0, |layout| layout.line_of(cursor));
            let top = line as f32 * row_height;
            let mut next_x = scroll_x;
            let mut next_y = scroll_y;
            if let Some((caret, _)) = caret {
                let x = f32::from(caret.x);
                if x < scroll_x {
                    next_x = x;
                } else if x > scroll_x + content_width {
                    next_x = x - content_width;
                }
            }
            if top < scroll_y {
                next_y = top;
            } else if top + row_height > scroll_y + height {
                next_y = top + row_height - height;
            }
            if next_x != scroll_x || next_y != scroll_y {
                let max = self.scroll.max_offset();
                self.scroll.set_offset(point(
                    px((-next_x).clamp(-f32::from(max.x), 0.)),
                    px((-next_y).clamp(-f32::from(max.y), 0.)),
                ));
            }
            if caret.is_some()
                && top >= next_y
                && top + row_height <= next_y + height
                && next_y == scroll_y
            {
                self.follow_caret = false;
            }
        }
        let clamped_x = scroll_x.min((total_width - content_width).max(0.));
        let clamped_y = scroll_y.min((total_height - height).max(0.));
        if clamped_x != scroll_x || clamped_y != scroll_y {
            let max = self.scroll.max_offset();
            self.scroll.set_offset(point(
                px((-clamped_x).clamp(-f32::from(max.x), 0.)),
                px((-clamped_y).clamp(-f32::from(max.y), 0.)),
            ));
        }
        if stats.pending || self.follow_caret || follow {
            window.request_animation_frame();
        }
        let render_rest = {
            let mut state = self.state.borrow_mut();
            state.render_elapsed = render_started.elapsed() - prepare_elapsed;
            state.render_elapsed
        };
        perf::source_layout(stats, prepare_elapsed, total_width, total_height);

        let canvas = SourceCanvas {
            state: self.state.clone(),
            input: cx.entity(),
            prepare_elapsed,
            rendered: render_rest,
        };
        let completion = {
            let editor = self.editor.read(cx);
            let menu = editor.completion_menu_state();
            (focused && menu.open && !menu.items.is_empty()).then_some(menu.items.len())
        };
        let popup = completion.and_then(|len| {
            let caret = self
                .state
                .borrow()
                .layout
                .as_ref()
                .and_then(|layout| layout.caret(cursor));
            let (caret, caret_height) = caret?;
            let rows = len.min(COMPLETION_ROWS);
            let popup_width = COMPLETION_MAX_WIDTH
                .min(width)
                .max(COMPLETION_MIN_WIDTH.min(width));
            let popup_height = rows as f32 * COMPLETION_ROW_HEIGHT + COMPLETION_PADDING * 2.;
            let left =
                (gutter + f32::from(caret.x) - scroll_x).clamp(0., (width - popup_width).max(0.));
            let below = f32::from(caret.y) - scroll_y + f32::from(caret_height) + POPUP_GAP;
            let top = if below + popup_height <= height {
                below
            } else {
                (f32::from(caret.y) - scroll_y - popup_height - POPUP_GAP).max(0.)
            };
            self.completion_popup(
                PopupPlacement {
                    left,
                    top,
                    width: popup_width,
                    row_height: COMPLETION_ROW_HEIGHT,
                    font_size: f32::from(style.font_size),
                },
                cx,
            )
        });
        let diagnostic = self.editor.read(cx).diagnostic_popover().and_then(|entry| {
            let anchor = self.diagnostic_anchor.unwrap_or(entry.range.start);
            let (caret, _) = self.state.borrow().layout.as_ref()?.caret(anchor)?;
            let popup_width = DIAGNOSTIC_MAX_WIDTH
                .min(width)
                .max(DIAGNOSTIC_MIN_WIDTH.min(width));
            let font_size = f32::from(style.font_size);
            let estimated = diagnostic_height(&entry, popup_width, font_size);
            let left =
                (gutter + f32::from(caret.x) - scroll_x).clamp(0., (width - popup_width).max(0.));
            let below = f32::from(caret.y) - scroll_y + row_height + POPUP_GAP;
            let top = if below + estimated <= height {
                below
            } else {
                (f32::from(caret.y) - scroll_y - estimated - POPUP_GAP).max(0.)
            };
            Some(self.diagnostic_popup(
                PopupPlacement {
                    left,
                    top,
                    width: popup_width,
                    row_height,
                    font_size,
                },
                &entry,
                cx,
            ))
        });
        let hover = {
            let hover = self
                .editor
                .read(cx)
                .hover_popover()
                .map(|popover| (popover.symbol_range.clone(), popover.hover.clone()));
            hover.and_then(|(range, hover)| {
                let (caret, _) = self.state.borrow().layout.as_ref()?.caret(range.start)?;
                let popup_width = HOVER_MAX_WIDTH.min(width).max(HOVER_MIN_WIDTH.min(width));
                let font_size = f32::from(style.font_size);
                let contents = hover_contents(&hover);
                let estimated = hover_height(&contents, popup_width, font_size);
                let left = (gutter + f32::from(caret.x) - scroll_x)
                    .clamp(0., (width - popup_width).max(0.));
                let below = f32::from(caret.y) - scroll_y + row_height + POPUP_GAP;
                let top = if below + estimated <= height {
                    below
                } else {
                    (f32::from(caret.y) - scroll_y - estimated - POPUP_GAP).max(0.)
                };
                Some(self.hover_popup(
                    PopupPlacement {
                        left,
                        top,
                        width: popup_width,
                        row_height,
                        font_size,
                    },
                    range.start,
                    &hover,
                    cx,
                ))
            })
        };
        let code_actions = {
            let editor = self.editor.read(cx);
            let menu = editor.code_action_menu_state();
            (focused && menu.open && !menu.items.is_empty()).then_some(menu.items.len())
        }
        .and_then(|len| {
            let caret = self
                .state
                .borrow()
                .layout
                .as_ref()
                .and_then(|layout| layout.caret(cursor));
            let (caret, caret_height) = caret?;
            let rows = len.min(COMPLETION_ROWS);
            let popup_width = COMPLETION_MAX_WIDTH
                .min(width)
                .max(COMPLETION_MIN_WIDTH.min(width));
            let popup_height = rows as f32 * COMPLETION_ROW_HEIGHT + COMPLETION_PADDING * 2.;
            let left =
                (gutter + f32::from(caret.x) - scroll_x).clamp(0., (width - popup_width).max(0.));
            let below = f32::from(caret.y) - scroll_y + f32::from(caret_height) + POPUP_GAP;
            let top = if below + popup_height <= height {
                below
            } else {
                (f32::from(caret.y) - scroll_y - popup_height - POPUP_GAP).max(0.)
            };
            self.code_action_popup(
                PopupPlacement {
                    left,
                    top,
                    width: popup_width,
                    row_height: COMPLETION_ROW_HEIGHT,
                    font_size: f32::from(style.font_size),
                },
                cx,
            )
        });
        let scroll_area = div()
            .id(("source-surface", self.editor.entity_id()))
            .size_full()
            .cursor_text()
            .overflow_scroll()
            .track_scroll(&self.scroll)
            .child(canvas)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    if event.modifiers.secondary(cx)
                        && this.follow_definition_at(event.position, window, cx)
                    {
                        cx.stop_propagation();
                        window.prevent_default();
                        return;
                    }
                    this.dismiss_completion(cx);
                    this.dismiss_code_actions(cx);
                    this.select(event.position, event.modifiers.shift, window, cx);
                    window.prevent_default();
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, cx| {
                if event.pressed_button == Some(MouseButton::Left) {
                    this.select(event.position, true, window, cx);
                } else {
                    this.update_hover(
                        event.position,
                        event.modifiers.alt,
                        event.modifiers.secondary(cx),
                        window,
                        cx,
                    );
                    this.update_diagnostic_hover(event.position, cx);
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|_, _: &gpui_kit::MouseUpEvent, _, cx| {
                    cx.notify();
                }),
            );
        let mut root = div()
            .id(("source-surface-root", self.editor.entity_id()))
            .size_full()
            .relative()
            .child(scroll_area)
            .child(
                div()
                    .absolute()
                    .top_0()
                    .right_0()
                    .bottom_0()
                    .w(px(12.))
                    .child(
                        gpui_kit::base::Scrollbar::new(&self.scroll)
                            .axis(gpui_kit::base::ScrollbarAxis::Vertical),
                    ),
            );
        if let Some(popup) = popup {
            root = root.child(popup);
        }
        if let Some(hover) = hover {
            root = root.child(hover);
        }
        if let Some(diagnostic) = diagnostic {
            root = root.child(diagnostic);
        }
        if let Some(code_actions) = code_actions {
            root = root.child(code_actions);
        }
        let find = self.find_bar(cx);
        if let Some(find) = find {
            root = root.child(find);
        }
        let focus = self.editor.read(cx).focus_handle(cx);
        self.bind_commands(root.track_focus(&focus), cx)
            .test_support()
            .into_any_element()
    }
}

fn gutter_width(layout: Option<&SourceLayout>, style: &SourceStyle) -> f32 {
    let digits = layout.map_or(3, |layout| layout.line_count().max(1).ilog10() + 1);
    digits as f32 * f32::from(style.font_size) * 0.62 + GUTTER_PADDING * 2. + GUTTER_GAP
}

impl EntityInputHandler for SourceSurface {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        self.editor.update(cx, |editor, cx| {
            editor.text_for_range(range, adjusted, window, cx)
        })
    }

    fn selected_text_range(
        &mut self,
        ignore_disabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        self.editor.update(cx, |editor, cx| {
            editor.selected_text_range(ignore_disabled, window, cx)
        })
    }

    fn marked_text_range(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.editor
            .update(cx, |editor, cx| editor.marked_text_range(window, cx))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor
            .update(cx, |editor, cx| editor.unmark_text(window, cx));
    }

    fn paste(&mut self, item: ClipboardItem, window: &mut Window, cx: &mut Context<Self>) {
        self.paste_item(Some(item), window, cx);
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            editor.replace_text_in_range(range, text, window, cx)
        });
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            editor.replace_and_mark_text_in_range(range, text, selected, window, cx)
        });
    }

    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let text = self.editor.read(cx).text().clone();
        let offset = text.offset_utf16_to_offset(range.start);
        let state = self.state.borrow();
        let layout = state.layout.as_ref()?;
        let (position, height) = layout.caret(offset)?;
        let geometry = state.geometry;
        let gutter = state.gutter;
        Some(Bounds::new(
            point(
                geometry.origin.x + px(gutter) + position.x,
                geometry.origin.y + position.y,
            ),
            size(px(1.5), height.max(px(2.))),
        ))
    }

    fn character_index_for_point(
        &mut self,
        position: Point<Pixels>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        let offset = self.source_at(position)?;
        let text = self.editor.read(cx).text().clone();
        Some(text.offset_to_offset_utf16(offset))
    }

    fn text_length_utf16(&mut self, _: &mut Window, cx: &mut Context<Self>) -> Option<usize> {
        let text = self.editor.read(cx).text().clone();
        Some(text.offset_to_offset_utf16(text.len()))
    }

    fn set_selected_text_range(
        &mut self,
        range: Range<usize>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            let text = editor.text().clone();
            let range =
                text.offset_utf16_to_offset(range.start)..text.offset_utf16_to_offset(range.end);
            editor.set_selected_range(range, cx);
        });
    }
}

struct SourceCanvas {
    state: Rc<RefCell<RenderState>>,
    input: Entity<SourceSurface>,
    prepare_elapsed: Duration,
    rendered: Duration,
}

impl IntoElement for SourceCanvas {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for SourceCanvas {
    type RequestLayoutState = ();
    type PrepaintState = Duration;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui_kit::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let started = Instant::now();
        let state = self.state.borrow();
        let (height, width) = state.layout.as_ref().map_or((1., 1.), |layout| {
            (
                layout.total_height().max(1.),
                layout.total_width() + state.gutter,
            )
        });
        let style = gpui_kit::Style {
            size: size(
                gpui_kit::Length::Definite(px(width).into()),
                gpui_kit::Length::Definite(px(height).into()),
            ),
            ..Default::default()
        };
        let layout = window.request_layout(style, [], cx);
        let _ = started;
        (layout, ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui_kit::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        _: &mut App,
    ) -> Duration {
        let started = Instant::now();
        let mut state = self.state.borrow_mut();
        state.geometry.origin = bounds.origin;
        state.geometry.viewport = bounds.intersect(&window.content_mask().bounds);
        state.geometry.width = f32::from(state.geometry.viewport.size.width);
        started.elapsed()
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui_kit::InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _: &mut (),
        prepaint: &mut Duration,
        window: &mut Window,
        cx: &mut App,
    ) {
        let started = Instant::now();
        let input = self.input.clone();
        input.update(cx, |input, cx| {
            let viewport = input.state.borrow().geometry.viewport;
            input.register_input(viewport, window, cx);
        });
        let mut state = self.state.borrow_mut();
        let (origin, viewport, gutter) = {
            let geometry = state.geometry;
            let scroll = input.read(cx).scroll.offset();
            (
                geometry.origin,
                SourceViewport {
                    scroll_x: (-f32::from(scroll.x)).max(0.),
                    scroll_y: (-f32::from(scroll.y)).max(0.),
                    width: (geometry.viewport.size.width - px(state.gutter))
                        .max(px(80.))
                        .into(),
                    height: f32::from(geometry.viewport.size.height),
                },
                state.gutter,
            )
        };
        let selection = state.selection.clone();
        let caret = state.caret.filter(|_| state.caret_visible);
        let active_line = state.active_line;
        let style = state
            .layout
            .as_ref()
            .map(|layout| layout.style().clone())
            .unwrap_or_else(|| Arc::new(SourceStyle::from_theme(cx)));
        if let Some(layout) = state.layout.as_mut() {
            let content_origin = point(origin.x + px(gutter), origin.y);
            layout.paint(
                window,
                cx,
                content_origin,
                viewport,
                selection,
                caret,
                active_line,
            );
            paint_gutter(
                window,
                cx,
                layout,
                origin,
                viewport,
                gutter,
                &style,
                active_line,
            );
        }
        drop(state);
        let paint = started.elapsed();
        let rendered = std::mem::take(&mut self.rendered);
        let prepare = std::mem::take(&mut self.prepare_elapsed);
        let _ = prepaint;
        perf::source_frame(prepare, rendered, Duration::ZERO, paint);
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_gutter(
    window: &mut Window,
    cx: &mut App,
    layout: &SourceLayout,
    origin: Point<Pixels>,
    viewport: SourceViewport,
    gutter: f32,
    style: &SourceStyle,
    active_line: Option<usize>,
) {
    let row_height = layout.row_height();
    let first = ((viewport.scroll_y / row_height).floor() as usize).min(layout.line_count());
    let last = (((viewport.scroll_y + viewport.height) / row_height).ceil() as usize + 1)
        .min(layout.line_count());
    let theme = cx.theme();
    let gutter_background = theme
        .highlight_theme
        .style
        .editor_gutter_background
        .unwrap_or(theme.background);
    let line_number_color = theme
        .highlight_theme
        .style
        .editor_line_number
        .unwrap_or(theme.muted_foreground);
    let active_number_color = theme
        .highlight_theme
        .style
        .editor_active_line_number
        .unwrap_or(theme.foreground);
    let clip = window.content_mask().bounds;
    let band = Bounds::new(
        point(origin.x, clip.top()),
        size(px(gutter), clip.size.height),
    );
    window.paint_quad(fill(band.intersect(&clip), gutter_background));
    for line in first..last {
        let y = origin.y + px(line as f32 * row_height);
        let label = format!("{}", line + 1);
        let color = if Some(line) == active_line {
            active_number_color
        } else {
            line_number_color
        };
        let font = style.font.clone();
        let run = TextRun {
            len: label.len(),
            font,
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let shaped = window.text_system().shape_line(
            SharedString::from(label),
            style.font_size,
            &[run],
            None,
        );
        let x = origin.x + px(gutter - GUTTER_GAP - f32::from(shaped.width()));
        let _ = shaped.paint(
            point(x, y),
            px(row_height),
            TextAlign::Left,
            None,
            window,
            cx,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use astrolith_core::{ProjectId, SourcePath};
    use astrolith_document::DocumentIdentity;
    use gpui_kit::{
        ElementInputHandler, EntityInputHandler, FocusHandle, TestAppContext, WindowHandle,
        WindowOptions, base::Root, base::input::Diagnostic, component::input::Position,
        test::TestInput, test::TestWindowExt,
    };

    struct SourceHost {
        _session: Entity<DocumentSession>,
        surface: Entity<SourceSurface>,
        focus: FocusHandle,
    }

    impl Render for SourceHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .track_focus(&self.focus)
                .child(self.surface.clone())
        }
    }

    fn mount_source(
        cx: &mut TestAppContext,
        source: &str,
    ) -> (WindowHandle<Root>, Entity<SourceSurface>) {
        let mounted = cx.update(|cx| {
            gpui_kit::init(cx);
            let mut mounted = None;
            let (handle, _) = gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                let identity = DocumentIdentity::new(
                    ProjectId::new("window").unwrap(),
                    1,
                    SourcePath::new("src/pages/index.astro").unwrap(),
                );
                let session =
                    cx.new(|cx| DocumentSession::new(identity, source.to_owned(), window, cx));
                session.update(cx, |session, cx| {
                    session.set_source_view(true, window, cx);
                });
                let editor = session.read(cx).editor.clone();
                let weak = session.downgrade();
                let surface = cx.new(|cx| {
                    SourceSurface::new(weak, editor, SharedString::from("astro"), window, cx)
                });
                mounted = Some(surface.clone());
                cx.new(|cx| SourceHost {
                    _session: session,
                    surface,
                    focus: cx.focus_handle(),
                })
            })
            .unwrap();
            (handle.downcast::<Root>().unwrap(), mounted.unwrap())
        });
        cx.run_until_parked();
        mounted
    }

    #[gpui_kit::test]
    fn surface_renders_lines_and_exposes_input_geometry(cx: &mut TestAppContext) {
        let (handle, surface) = mount_source(cx, "alpha\nbeta\n");
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let state = surface.read(cx).state.borrow();
            let layout = state.layout.as_ref().expect("layout exists");
            assert_eq!(layout.line_count(), 3);
            assert!(state.gutter > 0., "the line-number gutter is reserved");
            assert!(
                state.geometry.viewport.size.width > px(0.),
                "the visible viewport is known"
            );
        })
        .unwrap();
        cx.update_window(handle.into(), |_, window, cx| {
            let bounds = surface.read(cx).state.borrow().geometry.viewport;
            let geometry = surface.update(cx, |surface, cx| {
                surface.bounds_for_range(0..0, bounds, window, cx)
            });
            assert!(geometry.is_some(), "IME bounds come from the shaped line");
            let mut input =
                TestInput::new(ElementInputHandler::new(bounds, surface.clone()), window);
            input.compose_text(None, "に", Some(1..1), cx);
            assert!(
                input.marked_text_range(cx).is_some(),
                "composition state stays on the retained editor model"
            );
            drop(input);
            let text = surface.update(cx, |surface, cx| {
                surface.text_for_range(0..4, &mut None, window, cx)
            });
            assert!(
                text.is_some_and(|text| text.contains('に')),
                "text_for_range reads the composed input model"
            );
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn long_line_frame_shapes_only_the_viewport(cx: &mut TestAppContext) {
        let source = "x".repeat(1024 * 1024);
        let (handle, surface) = mount_source(cx, &source);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
        })
        .unwrap();
        surface.read_with(cx, |surface, _| {
            let state = surface.state.borrow();
            let stats = state.layout.as_ref().expect("layout exists").stats();
            assert!(
                stats.shaped_lines + stats.reused_lines >= 1,
                "a visible line is shaped or reused"
            );
            assert!(
                stats.shaped_bytes < 64 * 1024,
                "one frame shapes only the visible window: {} bytes",
                stats.shaped_bytes
            );
        });
    }

    #[gpui_kit::test]
    fn completion_menu_mirrors_the_retained_overlay(cx: &mut TestAppContext) {
        let (handle, surface) = mount_source(cx, "alp\n");
        surface.update(cx, |surface, cx| {
            let editor = surface.editor.clone();
            editor.update(cx, |editor, cx| {
                editor.set_selected_range(3..3, cx);
                editor.present_completion_items(
                    0,
                    "alp",
                    vec![
                        lsp_types::CompletionItem {
                            label: "alpha".into(),
                            ..Default::default()
                        },
                        lsp_types::CompletionItem {
                            label: "alpine".into(),
                            ..Default::default()
                        },
                    ],
                    cx,
                );
            });
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
        })
        .unwrap();
        surface.read_with(cx, |surface, _| assert_eq!(surface.completion_selected, 0));
        surface.update(cx, |surface, cx| {
            assert!(
                surface.move_completion(1, cx),
                "the open menu owns MoveDown"
            );
        });
        surface.read_with(cx, |surface, _| assert_eq!(surface.completion_selected, 1));
        cx.update_window(handle.into(), |_, window, cx| {
            surface.update(cx, |surface, cx| {
                assert!(surface.accept_completion(window, cx));
            });
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn hover_popover_mirrors_and_clears_the_retained_state(cx: &mut TestAppContext) {
        let (handle, surface) = mount_source(cx, "alpha\nbeta\n");
        surface.update(cx, |surface, cx| {
            surface.editor.update(cx, |editor, cx| {
                editor.present_hover(
                    0..5,
                    lsp_types::Hover {
                        contents: lsp_types::HoverContents::Markup(lsp_types::MarkupContent {
                            kind: lsp_types::MarkupKind::Markdown,
                            value: "**alpha**".into(),
                        }),
                        range: None,
                    },
                    cx,
                );
            });
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
        })
        .unwrap();
        surface.read_with(cx, |surface, cx| {
            let popover = surface
                .editor
                .read(cx)
                .hover_popover()
                .expect("the retained editor keeps the hover state");
            assert_eq!(popover.symbol_range, 0..5);
            assert_eq!(hover_contents(&popover.hover).as_ref(), "**alpha**");
            assert!(
                surface
                    .state
                    .borrow()
                    .layout
                    .as_ref()
                    .is_some_and(|layout| layout.caret(0).is_some()),
                "the popover anchors on the shaped symbol"
            );
        });
        surface.update(cx, |surface, cx| surface.clear_hover(cx));
        surface.read_with(cx, |surface, cx| {
            assert!(surface.editor.read(cx).hover_popover().is_none());
        });
    }

    #[gpui_kit::test]
    fn hover_contents_joins_marked_strings(cx: &mut TestAppContext) {
        cx.update(|_| {
            let hover = lsp_types::Hover {
                contents: lsp_types::HoverContents::Array(vec![
                    lsp_types::MarkedString::String("first".into()),
                    lsp_types::MarkedString::LanguageString(lsp_types::LanguageString {
                        language: "ts".into(),
                        value: "const a = 1;".into(),
                    }),
                ]),
                range: None,
            };
            assert_eq!(hover_contents(&hover).as_ref(), "first\n\nconst a = 1;");
        });
    }

    #[gpui_kit::test]
    fn code_action_menu_mirrors_the_retained_overlay(cx: &mut TestAppContext) {
        let (handle, surface) = mount_source(cx, "alpha\n");
        surface.update(cx, |surface, cx| {
            let editor = surface.editor.clone();
            editor.update(cx, |editor, cx| {
                editor.set_selected_range(0..5, cx);
                editor.present_code_actions(
                    vec![
                        input::CodeActionItem {
                            provider_id: "test".into(),
                            action: lsp_types::CodeAction {
                                title: "Extract symbol".into(),
                                ..Default::default()
                            },
                        },
                        input::CodeActionItem {
                            provider_id: "test".into(),
                            action: lsp_types::CodeAction {
                                title: "Format document".into(),
                                ..Default::default()
                            },
                        },
                    ],
                    cx,
                );
            });
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
        })
        .unwrap();
        surface.read_with(cx, |surface, _| assert_eq!(surface.code_action_selected, 0));
        surface.update(cx, |surface, cx| {
            assert!(
                surface.move_code_action(1, cx),
                "the open menu owns MoveDown"
            );
        });
        surface.read_with(cx, |surface, _| assert_eq!(surface.code_action_selected, 1));
        cx.update_window(handle.into(), |_, window, cx| {
            surface.update(cx, |surface, cx| {
                assert!(surface.accept_code_action(window, cx));
            });
        })
        .unwrap();
        surface.read_with(cx, |surface, cx| {
            assert!(!surface.editor.read(cx).code_action_menu_state().open);
        });
    }

    struct FixedDefinitions;

    impl input::DefinitionProvider for FixedDefinitions {
        fn definitions(
            &self,
            _text: &Rope,
            _offset: usize,
            _window: &mut Window,
            _cx: &mut App,
        ) -> gpui_kit::Task<anyhow::Result<Vec<lsp_types::LocationLink>>> {
            gpui_kit::Task::ready(Ok(vec![lsp_types::LocationLink {
                target_uri: "file:///docs.md".parse().expect("a document URI"),
                target_range: lsp_types::Range::new(
                    lsp_types::Position::new(1, 0),
                    lsp_types::Position::new(1, 4),
                ),
                target_selection_range: lsp_types::Range::new(
                    lsp_types::Position::new(1, 0),
                    lsp_types::Position::new(1, 4),
                ),
                origin_selection_range: None,
            }]))
        }
    }

    #[gpui_kit::test]
    fn definition_request_moves_the_selection(cx: &mut TestAppContext) {
        let (handle, surface) = mount_source(cx, "alpha\nbeta\n");
        surface.update(cx, |surface, cx| {
            surface.editor.update(cx, |editor, _| {
                editor.lsp_mut().definition_provider = Some(Rc::new(FixedDefinitions));
            });
        });
        cx.update_window(handle.into(), |_, window, cx| {
            surface.update(cx, |surface, cx| surface.go_to_definition(window, cx));
        })
        .unwrap();
        cx.run_until_parked();
        surface.read_with(cx, |surface, cx| {
            assert_eq!(
                surface.editor.read(cx).selected_range(),
                6..10,
                "F12 selects the returned target range in the same document"
            );
        });
    }

    #[gpui_kit::test]
    fn definition_hover_underlines_the_resolved_symbol(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            let theme = cx.theme().highlight_theme.clone();
            let mut style = theme.style("link_text").unwrap_or_default();
            style.underline = Some(UnderlineStyle {
                color: style.color,
                thickness: px(1.),
                wavy: false,
            });
            let definition = (0..5, style);
            let runs = ThemedSourceRuns {
                highlighter: None,
                theme: &theme,
                style: Arc::new(SourceStyle::from_theme(cx)),
                diagnostics: None,
                diagnostic_colors: DiagnosticColors::default(),
                definition: Some(&definition),
                search: None,
            }
            .runs(0..11);
            let underlined: Vec<_> = runs.iter().filter(|run| run.underline.is_some()).collect();
            assert_eq!(
                underlined.len(),
                1,
                "only the resolved symbol is underlined"
            );
            assert_eq!(underlined[0].len, 5);
        });
    }

    #[gpui_kit::test]
    fn diagnostic_runs_underline_exactly_the_reported_range(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            let theme = cx.theme().highlight_theme.clone();
            let text = Rope::from("alpha\nbeta\n");
            let mut diagnostics = DiagnosticSet::new(&text);
            diagnostics.push(
                Diagnostic::new(Position::new(0, 0)..Position::new(0, 5), "unknown name")
                    .with_severity(DiagnosticSeverity::Error),
            );
            let runs = ThemedSourceRuns {
                highlighter: None,
                theme: &theme,
                style: Arc::new(SourceStyle::from_theme(cx)),
                diagnostics: Some(&diagnostics),
                diagnostic_colors: DiagnosticColors {
                    error: gpui_kit::red(),
                    ..Default::default()
                },
                definition: None,
                search: None,
            }
            .runs(0..11);
            assert_eq!(
                runs.iter().map(|run| run.len).sum::<usize>(),
                11,
                "the runs cover the shaped window"
            );
            let underlined: Vec<_> = runs.iter().filter(|run| run.underline.is_some()).collect();
            assert_eq!(underlined.len(), 1, "only the diagnostic is underlined");
            assert_eq!(underlined[0].len, 5);
            assert!(
                underlined[0]
                    .underline
                    .as_ref()
                    .is_some_and(|underline| underline.wavy),
                "diagnostics keep the squiggle"
            );
        });
    }

    #[gpui_kit::test]
    fn diagnostic_hover_mirrors_and_clears_the_retained_popover(cx: &mut TestAppContext) {
        let (handle, surface) = mount_source(cx, "alpha\nbeta\n");
        surface.update(cx, |surface, cx| {
            let text = surface.editor.read(cx).text().clone();
            let mut diagnostics = DiagnosticSet::new(&text);
            diagnostics.push(
                Diagnostic::new(Position::new(0, 0)..Position::new(0, 5), "unknown name")
                    .with_severity(DiagnosticSeverity::Error),
            );
            surface.editor.update(cx, |editor, cx| {
                if let Some(set) = editor.diagnostics_mut() {
                    *set = diagnostics;
                }
                cx.notify();
            });
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
        })
        .unwrap();
        let squiggle = surface.read_with(cx, |surface, _| {
            let state = surface.state.borrow();
            let layout = state.layout.as_ref().expect("layout exists");
            let (caret, _) = layout.caret(0).expect("the first line is shaped");
            point(
                state.geometry.origin.x + px(state.gutter) + caret.x + px(2.),
                state.geometry.origin.y + caret.y + px(2.),
            )
        });
        surface.update(cx, |surface, cx| {
            surface.update_diagnostic_hover(squiggle, cx);
        });
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
        })
        .unwrap();
        surface.read_with(cx, |surface, cx| {
            assert!(
                surface.diagnostic_anchor.is_some_and(|offset| offset < 5),
                "the popover is anchored inside the squiggle"
            );
            let popover = surface
                .editor
                .read(cx)
                .diagnostic_popover()
                .expect("the retained editor presents the diagnostic");
            assert_eq!(popover.message.as_ref(), "unknown name");
        });
        surface.update(cx, |surface, cx| {
            surface.update_diagnostic_hover(squiggle + point(px(0.), px(60.)), cx);
        });
        surface.read_with(cx, |surface, cx| {
            assert_eq!(surface.diagnostic_anchor, None);
            assert!(surface.editor.read(cx).diagnostic_popover().is_none());
        });
    }

    #[gpui_kit::test]
    fn search_bar_mirrors_the_session_and_replaces(cx: &mut TestAppContext) {
        let (handle, surface) = mount_source(cx, "foo foo\n");
        cx.update_window(handle.into(), |_, _, cx| {
            surface.update(cx, |surface, cx| {
                surface.editor.update(cx, |editor, cx| {
                    editor.set_selected_range(0..3, cx);
                    editor.open_search(false, cx);
                });
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
        })
        .unwrap();
        surface.read_with(cx, |surface, cx| {
            assert_eq!(
                surface.find_query.read(cx).value().as_ref(),
                "foo",
                "opening search seeds the bar with the selected text"
            );
            assert_eq!(
                surface.editor.read(cx).search_session().matcher.len(),
                2,
                "the session matches the query the bar shows"
            );
        });
        cx.simulate_input(handle.into(), "foo");
        surface.read_with(cx, |surface, cx| {
            assert_eq!(surface.find_query.read(cx).value().as_ref(), "foo");
            assert_eq!(
                surface.editor.read(cx).search_session().query,
                "foo",
                "typing in the bar updates the retained search session"
            );
            assert_eq!(
                surface.editor.read(cx).search_session().matcher.len(),
                2,
                "the keystrokes reach the matching engine"
            );
        });
        cx.update_window(handle.into(), |_, window, cx| {
            surface.update(cx, |surface, cx| {
                surface
                    .find_replace
                    .update(cx, |input, cx| input.set_value("bar", window, cx));
                surface.replace_matches(true, window, cx);
                assert_eq!(surface.editor.read(cx).text().to_string(), "bar bar\n");
                surface.close_find(window, cx);
                assert!(!surface.editor.read(cx).search_session().open);
            });
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn search_runs_background_every_match_and_the_current_one(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            let theme = cx.theme().highlight_theme.clone();
            let selection = cx.theme().selection;
            let ranges = [0..3, 4..7];
            let runs = ThemedSourceRuns {
                highlighter: None,
                theme: &theme,
                style: Arc::new(SourceStyle::from_theme(cx)),
                diagnostics: None,
                diagnostic_colors: DiagnosticColors::default(),
                definition: None,
                search: Some(SearchHighlights {
                    ranges: &ranges,
                    current: 1,
                    active: selection,
                    inactive: selection.opacity(0.45),
                }),
            }
            .runs(0..7);
            assert_eq!(runs.iter().map(|run| run.len).sum::<usize>(), 7);
            let backgrounds: Vec<_> = runs.iter().filter_map(|run| run.background_color).collect();
            assert_eq!(backgrounds.len(), 2, "both matches are painted");
            assert_eq!(
                backgrounds[1], selection,
                "the current match uses the selection color"
            );
            assert_ne!(
                backgrounds[0], backgrounds[1],
                "other matches are dimmer than the current one"
            );
        });
    }

    #[gpui_kit::test]
    fn navigate_end_strips_crlf_line_endings(cx: &mut TestAppContext) {
        let (handle, surface) = mount_source(cx, "alpha\r\nbeta\r\n");
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            surface.update(cx, |surface, cx| {
                surface
                    .editor
                    .update(cx, |editor, cx| editor.set_selected_range(0..0, cx));
                assert!(surface.navigate("end", false, window, cx));
                assert_eq!(
                    surface.editor.read(cx).cursor(),
                    5,
                    "End on a CRLF line lands before \\r\\n"
                );
                // Trailing empty line after final CRLF stays at EOF.
                surface
                    .editor
                    .update(cx, |editor, cx| editor.set_selected_range(13..13, cx));
                assert!(surface.navigate("end", false, window, cx));
                assert_eq!(surface.editor.read(cx).cursor(), 13);
            });
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn duplicate_overlay_labels_render_and_replace_enter_replaces(cx: &mut TestAppContext) {
        let (handle, surface) = mount_source(cx, "foo foo\n");
        cx.update_window(handle.into(), |_, window, cx| {
            surface.update(cx, |surface, cx| {
                surface.editor.update(cx, |editor, cx| {
                    editor.focus_handle(cx).focus(window, cx);
                    editor.present_completion_items(
                        0,
                        "foo",
                        vec![
                            lsp_types::CompletionItem {
                                label: "dup".into(),
                                ..Default::default()
                            },
                            lsp_types::CompletionItem {
                                label: "dup".into(),
                                ..Default::default()
                            },
                        ],
                        cx,
                    );
                    editor.present_code_actions(
                        vec![
                            input::CodeActionItem {
                                provider_id: "a".into(),
                                action: lsp_types::CodeAction {
                                    title: "Fix".into(),
                                    ..Default::default()
                                },
                            },
                            input::CodeActionItem {
                                provider_id: "b".into(),
                                action: lsp_types::CodeAction {
                                    title: "Fix".into(),
                                    ..Default::default()
                                },
                            },
                        ],
                        cx,
                    );
                });
            });
            window.render_frame(cx);
        })
        .unwrap();

        // Open replace mode, focus replace input, dispatch Enter -> replaces current match.
        cx.update_window(handle.into(), |_, window, cx| {
            surface.update(cx, |surface, cx| {
                surface.editor.update(cx, |editor, cx| {
                    editor.set_selected_range(0..3, cx);
                    editor.open_search(true, cx);
                });
            });
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        // Enter in query input steps the match without replacing text.
        cx.update_window(handle.into(), |_, window, cx| {
            surface.update(cx, |surface, cx| {
                surface.find_query.update(cx, |input, cx| {
                    input.focus_handle(cx).focus(window, cx);
                });
            });
            window.render_frame(cx);
        })
        .unwrap();
        cx.simulate_keystrokes(handle.into(), "enter");
        surface.read_with(cx, |surface, cx| {
            assert_eq!(
                surface.editor.read(cx).text().to_string(),
                "foo foo\n",
                "Enter in the query field does not replace text"
            );
            assert_eq!(
                surface
                    .editor
                    .read(cx)
                    .search_session()
                    .matcher
                    .current_match_index(),
                1,
                "Enter in the query field advances to the next match"
            );
        });

        // Enter in replace input replaces the current match instead of stepping.
        cx.update_window(handle.into(), |_, window, cx| {
            surface.update(cx, |surface, cx| {
                surface.find_replace.update(cx, |input, cx| {
                    input.set_value("bar", window, cx);
                    input.focus_handle(cx).focus(window, cx);
                });
            });
            window.render_frame(cx);
        })
        .unwrap();
        cx.simulate_keystrokes(handle.into(), "enter");
        cx.run_until_parked();
        surface.read_with(cx, |surface, cx| {
            assert_eq!(
                surface.editor.read(cx).text().to_string(),
                "foo bar\n",
                "Enter in the replace field triggers replace instead of find_step"
            );
        });
    }
}
