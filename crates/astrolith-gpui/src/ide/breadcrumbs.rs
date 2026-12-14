//! Build-mode editor breadcrumb bar: clickable path segments and enclosing symbol.

use std::path::PathBuf;
use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme, StyledExt,
    breadcrumb::{Breadcrumb, BreadcrumbItem},
};
use gpui_kit::{App, IntoElement, SharedString, TestSupportExt, Window, div, prelude::*, rems};

use crate::commands::CommandId;
use crate::help;
use crate::ide::split_breadcrumb_segments;
use crate::ui;

/// Fixed rem height of the Build editor breadcrumb bar.
pub(crate) const BREADCRUMBS_HEIGHT_REM: f32 = 1.75;

pub(crate) type RevealDirHandler = Rc<dyn Fn(PathBuf, &mut Window, &mut App)>;
pub(crate) type OpenSymbolsHandler = Rc<dyn Fn(&mut Window, &mut App)>;

/// Render the Build-mode editor breadcrumb bar for `relative_path`.
pub(crate) fn render_breadcrumbs(
    project_root: Option<PathBuf>,
    relative_path: &str,
    enclosing_symbol: Option<String>,
    on_reveal_dir: RevealDirHandler,
    on_open_symbols: OpenSymbolsHandler,
    cx: &App,
) -> impl IntoElement {
    let segments = split_breadcrumb_segments(relative_path);
    let last_index = segments.len().saturating_sub(1);

    let mut crumb = Breadcrumb::new()
        .text_xs()
        .font_family(cx.theme().mono_font_family.clone());

    for (index, (label, cumulative)) in segments.into_iter().enumerate() {
        let is_dir = index < last_index;
        let mut item = BreadcrumbItem::new(SharedString::from(label));
        if is_dir && let Some(root) = project_root.as_ref() {
            let dir_path = root.join(&cumulative);
            let on_reveal = on_reveal_dir.clone();
            item = item.on_click(move |_, window, cx| {
                on_reveal(dir_path.clone(), window, cx);
            });
        }
        crumb = crumb.child(item);
    }

    if let Some(symbol) = enclosing_symbol {
        let on_symbols = on_open_symbols.clone();
        crumb = crumb.child(BreadcrumbItem::new(SharedString::from(symbol)).on_click(
            move |_, window, cx| {
                on_symbols(window, cx);
            },
        ));
    }

    let outline_click = on_open_symbols;
    div()
        .id("build-breadcrumbs")
        .test_support()
        .h(rems(BREADCRUMBS_HEIGHT_REM))
        .flex_shrink_0()
        .h_flex()
        .items_center()
        .justify_between()
        .gap_2()
        .px_4()
        .border_b_1()
        .border_color(cx.theme().window_border)
        .bg(cx.theme().background)
        .child(div().flex_1().min_w_0().overflow_hidden().child(crumb))
        .child(
            ui::icon_button_with_shortcut(
                "build-breadcrumbs-outline",
                IconName::List,
                tr!("commands.label.go_to_symbol"),
                help::formatted_shortcut(CommandId::GoToSymbol).as_deref(),
            )
            .on_click(move |_, window, cx| outline_click(window, cx)),
        )
}
