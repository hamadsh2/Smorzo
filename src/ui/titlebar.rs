// SPDX-License-Identifier: GPL-3.0-only
//! Smorzo's own title bar, in the window's colors: the mark and name (or a back arrow
//! and the page's name), then the page's buttons, minimize and close.
//!
//! Windows still does the work. Each part is only *labelled* (drag here, minimize,
//! close) and Windows treats it as the real thing, so dragging, Alt+Space and closing
//! to the tray behave as in any other window.

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, FontWeight, InteractiveElement, IntoElement, ParentElement, Stateful, Styled,
    WindowControlArea, div, px, svg,
};

use super::assets;
use super::theme::*;

const HEIGHT: f32 = 48.0;

/// The bar. `back` replaces the mark on inner pages; `buttons` sit left of minimize.
pub fn bar(title: &'static str, back: Option<AnyElement>, buttons: Vec<AnyElement>) -> AnyElement {
    let home = back.is_none();
    div()
        .flex_none()
        .h(px(HEIGHT))
        .w_full()
        .flex()
        .items_center()
        .gap(SP_4)
        .pr(SP_8)
        .bg(c(BG))
        .children(back.map(|b| div().pl(SP_8).child(b)))
        .child(
            div()
                .flex_1()
                .h_full()
                .flex()
                .items_center()
                .gap(SP_8)
                .when(home, |d| {
                    d.pl(SP_16).child(
                        svg()
                            .path(assets::MARK)
                            .size(px(22.0))
                            .flex_none()
                            .text_color(c(ACCENT)),
                    )
                })
                .text_size(px(TITLE))
                .font_weight(FontWeight::SEMIBOLD)
                .child(title)
                .window_control_area(WindowControlArea::Drag),
        )
        .children(buttons)
        .child(icon_button("minimize", assets::MINUS).window_control_area(WindowControlArea::Min))
        .child(icon_button("close", assets::CLOSE).window_control_area(WindowControlArea::Close))
        .into_any_element()
}

/// A round-cornered square with one icon; quiet until the mouse is over it.
pub fn icon_button(id: &'static str, icon: &'static str) -> Stateful<gpui::Div> {
    div()
        .id(id)
        .group(id)
        .size(px(32.0))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(RADIUS_CONTROL)
        .hover(|d| d.bg(c(ELEVATED)))
        .child(
            svg()
                .path(icon)
                .size(px(16.0))
                .text_color(c(TEXT_SECONDARY))
                .group_hover(id, |d| d.text_color(c(TEXT_PRIMARY))),
        )
}
