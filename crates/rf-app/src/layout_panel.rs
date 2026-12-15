//! The "Layout" flyout of the command bar, shaped like Files': six layout tiles, the sort row (the address row's Sort button went into
//! this panel, the user, 2026-12-15) and switches for hidden items, file extensions and adaptive layout (plus our dual pane and
//! shelf). Everything applies to the current folder (remembered per folder). The size slider lives in the status bar, as Explorer's
//! does.

use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::folder_view::{FolderView, GridStyle, ViewMode};
use crate::t;
use crate::theme::{self, Palette};

/// (six layout tiles of 68 px since Photos came: the five of 76 px did not leave room for a sixth)
const WIDTH: f32 = 476.;

pub fn open(view: WeakEntity<FolderView>, dual: bool, shelf: bool, pos: Point<Pixels>, window: &mut Window, cx: &mut App) {
    let owner = window.window_handle();
    let dual = Rc::new(Cell::new(dual));
    let shelf = Rc::new(Cell::new(shelf));
    let body: crate::flyout::Body = Rc::new(move |p, window, cx| {
        let Some(v) = view.upgrade() else { return div().into_any_element() };
        render(&v, owner, dual.clone(), shelf.clone(), p, window, cx)
    });
    let explorer_style = cx.global::<crate::settings::Settings>().windows_file_explorer_theme;
    crate::flyout::toggle("layout", pos, WIDTH, body, explorer_style, window, cx);
}

fn section(p: &Palette, title: &str) -> Div {
    div().px_4().pt_3().pb_2().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(p.text).child(title.to_string())
}

fn divider(p: &Palette) -> Div {
    div().mt_2().h(px(1.)).w_full().bg(p.divider)
}

fn render(v: &Entity<FolderView>, owner: AnyWindowHandle, dual: Rc<Cell<bool>>, shelf: Rc<Cell<bool>>, p: &Palette, _window: &mut Window, cx: &mut App) -> AnyElement {
    let (mode, style, hidden) = {
        let r = v.read(cx);
        (r.view_mode, r.grid_style, r.filter.show_hidden)
    };
    let s = cx.global::<crate::settings::Settings>().clone();
    let weak = v.downgrade();

    // ---- layout tiles
    let tile = |id: &'static str, icon: L, label: &str, m: ViewMode, st: GridStyle| {
        let on = mode == m && (m != ViewMode::Grid || style == st);
        let w = weak.clone();
        v_flex()
            .id(id)
            .w(px(68.))
            .h(px(68.))
            .gap_1()
            .items_center()
            .justify_center()
            .rounded(theme::RADIUS)
            .text_xs()
            .when(on, |d| d.bg(p.accent).text_color(p.accent_text))
            .when(!on, |d| d.bg(p.hover).hover(|s| s.bg(p.pressed)))
            .child(Icon::new(icon).size(px(20.)))
            .child(label.to_string())
            .on_click(move |_, window, cx| {
                let _ = w.update(cx, |v, cx| v.set_layout(m, st, cx));
                window.refresh();
            })
    };
    let tiles = h_flex()
        .px_4()
        .gap_2()
        .justify_between()
        .child(tile("lt-details", L::List, t!("Ayrıntılar"), ViewMode::Details, GridStyle::Tiles))
        .child(tile("lt-list", L::TextAlignJustify, t!("Liste"), ViewMode::Grid, GridStyle::List))
        .child(tile("lt-cards", L::LayoutList, t!("Kartlar"), ViewMode::Grid, GridStyle::Cards))
        .child(tile("lt-grid", L::LayoutGrid, t!("Izgara"), ViewMode::Grid, GridStyle::Tiles))
        .child(tile("lt-cols", L::Columns3, t!("Sütunlar"), ViewMode::Columns, GridStyle::Tiles))
        .child(tile("lt-photos", L::Images, t!("Fotoğraflar"), ViewMode::Grid, GridStyle::Photos));

    // ---- sort (its own button left the address row: the menu opens from this row, beside the panel, the user, 2026-12-15)
    let sort_value = crate::ctx_menu::sort_panel_value(v, cx);
    let w_sort = weak.clone();
    let sort_row = h_flex()
        .id("lt-sort")
        .px_4()
        .h(px(44.))
        .gap_2()
        .items_center()
        .cursor_pointer()
        .hover(|s| s.bg(p.hover))
        .child(div().flex_1().text_sm().child(t!("Sırala ve gruplandır")))
        .child(div().text_sm().text_color(p.text_secondary).child(sort_value))
        .child(Icon::new(L::ChevronRight).size(px(14.)).text_color(p.text_tertiary))
        .on_click(move |_, window, cx| {
            // (beside the panel and not over it, so the switches stay in view next to the sort options; a menu takes focus, so the
            // panel has to be told to stay. At the right edge of the display there is no room beside it: then over the panel.)
            let Some(w) = w_sort.upgrade() else { return };
            let items = crate::ctx_menu::sort_panel_items(&w, cx);
            crate::flyout::hold_open(1500);
            let at = window.mouse_position();
            let room = window
                .display(cx)
                .is_some_and(|d| window.bounds().origin.x + px(WIDTH + 260.) <= d.bounds().origin.x + d.bounds().size.width);
            let x = if room { px(WIDTH - 8.) } else { px(12.) };
            crate::fluent_menu::show(crate::fluent_menu::Menu { quick: Vec::new(), items }, point(x, at.y - px(18.)), window, cx);
        });

    // ---- switches
    let row = |label: &str, control: AnyElement| {
        h_flex().px_4().h(px(44.)).items_center().child(div().flex_1().text_sm().child(label.to_string())).child(control)
    };
    let w_hidden = weak.clone();
    let ext = s.show_extensions;
    let thumbs = s.show_thumbnails;
    let adaptive = s.default_view == crate::settings::DefaultView::Adaptive;
    let (d, sh) = (dual.get(), shelf.get());
    let dual2 = dual.clone();
    let shelf2 = shelf.clone();
    // the List as Explorer's: each column filled from the top, scrolled sideways (issue 170); only while the List is shown
    let columns_first = s.list_columns_first;
    let list_shown = mode == ViewMode::Grid && style == GridStyle::List;

    v_flex()
        .w_full()
        .pb_2()
        .child(section(p, t!("Sayfa düzeni")))
        .child(tiles)
        .child(divider(p))
        .child(sort_row)
        .child(divider(p))
        .child(row(
            t!("Gizli öğeler"),
            crate::settings_view::switch("lt-hidden", p, hidden, move |window, cx| {
                let _ = w_hidden.update(cx, |v, cx| v.toggle_hidden(cx));
                window.refresh();
            }),
        ))
        .child(row(
            t!("Dosya uzantıları"),
            crate::settings_view::switch("lt-ext", p, ext, move |window, cx| {
                crate::settings::update(cx, |s| s.show_extensions = !ext);
                window.refresh();
            }),
        ))
        // (here as well as in Settings: a switch one changes while looking at a folder, discussion 1418)
        .child(row(
            t!("Küçük resimler"),
            crate::settings_view::switch("lt-thumbs", p, thumbs, move |window, cx| {
                crate::settings::update(cx, |s| s.show_thumbnails = !thumbs);
                window.refresh();
            }),
        ))
        .when(list_shown, |d| {
            d.child(row(
                t!("Listeyi sütun sütun doldur"),
                crate::settings_view::switch("lt-colfirst", p, columns_first, move |window, cx| {
                    crate::settings::update(cx, |s| s.list_columns_first = !columns_first);
                    window.refresh();
                }),
            ))
        })
        .child(row(
            t!("Uyarlanabilir düzen"),
            crate::settings_view::switch("lt-adaptive", p, adaptive, move |window, cx| {
                crate::settings::update(cx, |s| {
                    s.default_view = if adaptive { crate::settings::DefaultView::Details } else { crate::settings::DefaultView::Adaptive }
                });
                window.refresh();
            }),
        ))
        .child(row(
            t!("Çift panel"),
            crate::settings_view::switch("lt-dual", p, d, move |window, cx| {
                dual2.set(!dual2.get());
                let _ = owner.update(cx, |_, w, cx| w.dispatch_action(Box::new(crate::actions::ToggleDualPane), cx));
                window.refresh();
            }),
        ))
        .child(row(
            t!("Raf"),
            crate::settings_view::switch("lt-shelf", p, sh, move |window, cx| {
                shelf2.set(!shelf2.get());
                let _ = owner.update(cx, |_, w, cx| w.dispatch_action(Box::new(crate::actions::ToggleShelf), cx));
                window.refresh();
            }),
        ))
        .into_any_element()
}
