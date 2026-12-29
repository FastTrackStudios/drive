//! A place's items as a grid or a list, sorted once, and only what is on
//! screen (and a little around it) drawn: a folder of ten thousand files
//! opens and scrolls like one of ten.
//!
//! The tab's scrolling box ([`PageBox`]) tells how far it is scrolled and how
//! big it is; the list tells how high one of its rows is (measured, so the
//! style sheet alone decides it) and draws the rows that fall in view,
//! between two empty boxes as high as the rows it left out.

use std::cmp::Ordering;
use std::ops::Range;
use std::rc::Rc;

use app_shell::ui::{FormFactor, IconView, MenuItem, Shell, icons};
use dioxus::html::geometry::PixelsVector2D;
use dioxus::html::input_data::MouseButton;
use dioxus::prelude::*;

use crate::browser::{
    Item, KindIcon, Nav, Sort, Src, View, copies_label, date, folder_place, human, icon,
    sidecar_url, use_nav, viewable,
};
use crate::select::{self, BandBox, Hold, Tiles};

/// Drawn beyond each edge of what is seen, so a quick scroll finds rows
/// already there and the page's head can be of any height up to this.
const AROUND: f64 = 700.0;
/// The rows drawn start and end on a multiple of this: a scroll of a few
/// pixels draws nothing anew.
const STEP: usize = 6;
/// The grid's cells: the narrowest one, the gap, and the box around them
/// (`.grid` in drive.css, which draws the first frame by the same numbers).
const CELL: f64 = 124.0;
const CELL_PHONE: f64 = 100.0;
const GAP: f64 = 6.0;

// ── the tab's scrolling box ─────────────────────────────────────────────

/// How far a tab's page is scrolled and how big it is.
#[derive(Clone, Copy)]
pub struct PageBox {
    top: Signal<f64>,
    size: Signal<(f64, f64)>,
    el: Signal<Option<Rc<MountedData>>>,
    /// Where the page it has arrived at was left (scrolled to once its
    /// rows are there).
    want: Signal<Option<f64>>,
}

impl PageBox {
    pub fn new(owner: ScopeId) -> Self {
        Self {
            top: Signal::new_in_scope(0.0, owner),
            size: Signal::new_in_scope((0.0, 0.0), owner),
            el: Signal::new_in_scope(None, owner),
            want: Signal::new_in_scope(None, owner),
        }
    }

    /// How far it is scrolled now.
    pub fn top(&self) -> f64 {
        *self.top.peek()
    }

    /// [`Self::top`], for drawing (subscribes).
    pub fn scrolled(&self) -> f64 {
        *self.top.read()
    }

    /// How high the box is.
    pub fn height(&self) -> f64 {
        self.size.peek().1
    }

    /// The box's top left corner in the window.
    pub async fn corner(self) -> Option<(f64, f64)> {
        let el = self.el.peek().clone()?;
        let rect = el.get_client_rect().await.ok()?;
        Some((rect.origin.x, rect.origin.y))
    }

    /// Scroll on by so many pixels.
    pub async fn scroll_by(self, by: f64) {
        let el = self.el.peek().clone();
        if let Some(el) = el {
            let to = PixelsVector2D::new(0.0, (self.top() + by).max(0.0));
            let _ = el.scroll(to, ScrollBehavior::Instant).await;
        }
    }

    /// Another page is shown: at its top, or where it was left.
    pub fn arrive(mut self, top: f64) {
        self.top.set(top);
        self.want.set(Some(top));
    }

    /// Scroll to where the page was left, as far as it reaches by now.
    async fn settle(self) {
        let Some(top) = *self.want.peek() else { return };
        let el = self.el.peek().clone();
        if let Some(el) = el {
            let _ = el
                .scroll(PixelsVector2D::new(0.0, top), ScrollBehavior::Instant)
                .await;
        }
    }

    fn resized(mut self, width: f64, height: f64) {
        if width > 0.0 && *self.size.peek() != (width, height) {
            self.size.set((width, height));
        }
    }
}

/// The box a tab's page scrolls in.
#[component]
pub fn Scroller(children: Element) -> Element {
    let page = use_nav().page;
    // A page arrived at: its top (or where it was left), once it is drawn.
    use_effect(move || {
        if (page.want)().is_some() {
            spawn(page.settle());
        }
    });
    rsx! {
        div {
            class: "content",
            onmounted: move |e: MountedEvent| {
                let mut page = page;
                page.el.set(Some(e.data()));
                spawn(async move {
                    if let Ok(rect) = e.data().get_client_rect().await {
                        page.resized(rect.size.width, rect.size.height);
                    }
                });
            },
            // A browser says when the box changes size; Blitz does not, and
            // tells it with each scroll instead.
            onresize: move |e| {
                if let Ok(size) = e.data().get_content_box_size() {
                    page.resized(size.width, size.height);
                }
            },
            onscroll: move |e: ScrollEvent| {
                let mut page = page;
                let top = e.data().scroll_top();
                if *page.top.peek() != top {
                    page.top.set(top);
                }
                page.resized(f64::from(e.data().client_width()), f64::from(e.data().client_height()));
            },
            {children}
        }
    }
}

// ── which rows are on screen ────────────────────────────────────────────

/// The rows to draw of `rows`, each `pitch` high, that begin `before`
/// pixels down a page scrolled to `top` in a box `height` high.
fn in_view(rows: usize, pitch: f64, before: f64, top: f64, height: f64) -> Range<usize> {
    let at = |y: f64| (y / pitch).max(0.0);
    let first = at(top - before - AROUND).floor() as usize / STEP * STEP;
    let last = (at(top - before + height + AROUND).ceil() as usize).div_ceil(STEP) * STEP;
    let last = last.min(rows);
    first.min(last)..last
}

/// How many cells stand side by side in a grid this wide.
fn columns(width: f64) -> usize {
    let phone = width < 600.0;
    let (cell, pad) = if phone {
        (CELL_PHONE, 16.0)
    } else {
        (CELL, 28.0)
    };
    (((width - pad + GAP) / (cell + GAP)).floor() as usize).max(1)
}

// ── their order ─────────────────────────────────────────────────────────

/// Names as people order them: letters whatever their case, numbers by
/// their value (`Take 2` before `Take 10`).
pub fn natural(a: &str, b: &str) -> Ordering {
    let (mut x, mut y) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (x.peek().copied(), y.peek().copied()) {
            (None, None) => return a.cmp(b),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(p), Some(q)) if p.is_ascii_digit() && q.is_ascii_digit() => {
                let (p, q) = (digits(&mut x), digits(&mut y));
                let by_value = p.len().cmp(&q.len()).then_with(|| p.cmp(&q));
                if by_value != Ordering::Equal {
                    return by_value;
                }
            }
            (Some(p), Some(q)) => {
                let order = p.to_lowercase().cmp(q.to_lowercase());
                if order != Ordering::Equal {
                    return order;
                }
                x.next();
                y.next();
            }
        }
    }
}

/// The run of digits next in `s`, without its leading zeros.
fn digits(s: &mut std::iter::Peekable<std::str::Chars>) -> String {
    let mut run = String::new();
    while let Some(d) = s.next_if(char::is_ascii_digit) {
        if d != '0' || !run.is_empty() {
            run.push(d);
        }
    }
    run
}

/// Folders first, then by `sort`; equal ones by name.
pub fn sort_items(items: &mut [Item], sort: Sort, desc: bool) {
    items.sort_by(|a, b| {
        let by_name = || natural(&a.name, &b.name);
        let order = match sort {
            Sort::Name => by_name(),
            Sort::Kind => a.kind.name.cmp(&b.kind.name),
            Sort::Size => a.size.cmp(&b.size),
            Sort::Modified => a.mtime.cmp(&b.mtime),
        };
        let order = if desc { order.reverse() } else { order };
        b.dir.cmp(&a.dir).then(order).then_with(by_name)
    });
}

// ── the list ────────────────────────────────────────────────────────────

/// Items as a grid or a list, sorted, folders first.
#[component]
pub fn Items(items: ReadSignal<Vec<Item>>, show_at: bool, empty: String, loading: bool) -> Element {
    let mut nav = use_nav();
    let sorted = use_memo(move || {
        let (sort, desc) = (nav.sort)();
        let mut list = items.read().clone();
        sort_items(&mut list, sort, desc);
        let list = Rc::new(list);
        nav.visible.set(list.clone());
        list
    });
    // What is picked follows the list, and the one item selected.
    use_effect(use_reactive!(|loading| {
        select::keep_listed(nav, &sorted.read(), loading);
    }));
    use_effect(move || select::follow_selected(nav));
    use_drop(move || select::gone(nav, &sorted.peek()));
    let list = sorted.read().clone();
    if list.is_empty() {
        return rsx! {
            if loading {
                p { class: "empty waiting", "Loading…" }
            } else {
                p { class: "empty", "{empty}" }
            }
        };
    }
    let grid = (nav.view)() == View::Grid;
    rsx! {
        // Another view is another box: its rows are measured afresh.
        Rows { key: "{grid}", with_at: show_at || list.iter().any(tells_where), list: Listed(list), show_at, grid }
    }
}

/// Whether an item says where it is even in its own folder (one an
/// adoption put there).
fn tells_where(i: &Item) -> bool {
    matches!(i.src, Src::Logical { .. }) && !i.at.is_empty()
}

/// The sorted items: the same list is the same `Rc`.
#[derive(Clone)]
struct Listed(Rc<Vec<Item>>);

impl PartialEq for Listed {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

#[component]
fn Rows(
    list: Listed,
    show_at: bool,
    /// Room for where an item is, under its name (every row is one height).
    with_at: bool,
    grid: bool,
) -> Element {
    let nav = use_nav();
    let page = nav.page;
    // The space the items are in (a project another org shared: that org).
    let space = (nav.within)().unwrap_or_else(|| drive_dioxus::use_drive().org.clone());
    // One row's height with the gap after it, and how far down the page the
    // first row is: measured once drawn, close to it before that.
    let mut pitch = use_signal(|| if grid { 171.0 } else { 40.0 });
    let mut before = use_signal(|| 60.0);
    // Its left edge and width on the page (0: not measured yet), and its
    // head's height, 0 where it has none (a phone).
    let mut beside = use_signal(|| (0.0, 0.0));
    let mut head = use_signal(|| 0.0);
    let mut own = use_signal(|| None::<Rc<MountedData>>);
    let measure = move || async move {
        let (own, el) = (own.peek().clone(), page.el.peek().clone());
        let (Some(own), Some(el)) = (own, el) else {
            return;
        };
        let (Ok(own), Ok(outer)) = (own.get_client_rect().await, el.get_client_rect().await) else {
            return;
        };
        let scrolled = el.get_scroll_offset().await.map_or(0.0, |o| o.y);
        let top = (own.origin.y - outer.origin.y + scrolled).max(0.0);
        if (*before.peek() - top).abs() > 0.5 {
            before.set(top);
        }
        let across = (own.origin.x - outer.origin.x, own.size.width);
        if *beside.peek() != across {
            beside.set(across);
        }
    };
    let hold = select::use_hold_provider();
    let band = select::use_band();
    let list = list.0;
    let len = list.len();
    let across = use_memo(move || {
        let (width, _) = (page.size)();
        if !grid || width == 0.0 {
            1
        } else {
            columns(width)
        }
    });
    // Its size unknown yet (the first frame): the grid is drawn as wide as
    // it likes, for a screenful of any window.
    let unmeasured = (page.size)().0 == 0.0;
    let across = if grid && unmeasured { 8 } else { across() };
    let rows = len.div_ceil(across);
    let count = use_signal(|| rows);
    if *count.peek() != rows {
        let mut count = count;
        count.set(rows);
    }
    let range = use_memo(move || {
        let height = (page.size)().1;
        let height = if height == 0.0 { 1200.0 } else { height };
        in_view(count(), pitch(), before(), (page.top)(), height)
    });
    let shown = range();
    let above = shown.start as f64 * pitch();
    let below = rows.saturating_sub(shown.end) as f64 * pitch();
    let gap = if grid { GAP } else { 0.0 };
    let picked = select::marks(nav);
    let choosing = picked.choosing();
    let from = (shown.start * across).min(len);
    let to = (shown.end * across).min(len);
    // Where they all are, for a rectangle drawn over them (the paddings of
    // `.grid` and `.list` in drive.css); it can begin anywhere down to the
    // window's foot, however short the list.
    let (page_width, height) = (page.size)();
    let rest = (height - before()).floor().max(0.0);
    let (left, width) = beside();
    let width = if width > 0.0 { width } else { page_width };
    let (pad, side) = match (grid, page_width < 600.0) {
        (true, true) => (8.0, 8.0),
        (true, false) => (10.0, 14.0),
        (false, _) => (6.0, 0.0),
    };
    let top = before() + pad + head();
    let tiles = Tiles {
        top,
        left: left + side,
        width: (width - 2.0 * side - gap * (across as f64 - 1.0)) / across as f64,
        pitch: pitch(),
        gap,
        across,
        len,
        right: left + width,
        bottom: (top + rows as f64 * pitch() + 24.0).max(before() + rest),
    };
    let style = if grid && !unmeasured {
        format!("--rest: {rest}px; grid-template-columns: repeat({across}, minmax(0, 1fr))")
    } else {
        format!("--rest: {rest}px")
    };
    rsx! {
        div {
            class: format!(
                "{}{}{}",
                if grid { "grid" } else { "list" },
                if with_at { " wheres" } else { "" },
                if choosing { " choosing" } else { "" },
            ),
            style: "{style}",
            role: "listbox",
            "aria-multiselectable": "true",
            onpointerdown: move |e: PointerEvent| {
                spawn(measure());
                band.down(nav, hold, &e);
            },
            onpointermove: move |e: PointerEvent| band.moved(nav, tiles, &e),
            onpointerup: move |_| band.up(nav),
            // How far down the page the rows begin (its head can be of any
            // height), and, back on a page, where it was left.
            onmounted: move |e: MountedEvent| async move {
                own.set(Some(e.data()));
                measure().await;
                page.settle().await;
                let mut want = page.want;
                want.set(None);
            },
            if !grid {
                ListHead { on_height: move |height: f64| head.set(height) }
            }
            if above > 0.0 {
                div { class: "unseen", style: "height: {above - gap}px" }
            }
            for i in list[from..to].iter().cloned() {
                ItemCell {
                    key: "{i.key()}",
                    on: picked.has(&i.key()),
                    lead: picked.leads(&i.key()),
                    choosing,
                    item: i,
                    space: space.clone(),
                    grid,
                    show_at,
                    on_height: move |height: f64| {
                        if height > 8.0 && (*pitch.peek() - height - gap).abs() > 0.5 {
                            pitch.set(height + gap);
                        }
                    },
                }
            }
            if below > 0.0 {
                div { class: "unseen", style: "height: {below - gap}px" }
            }
            BandBox { band, tiles, corner: (left, before()) }
        }
    }
}

/// The list's columns: a press sorts by one, another turns it round.
#[component]
fn ListHead(on_height: EventHandler<f64>) -> Element {
    let nav = use_nav();
    let hold = use_context::<Hold>();
    let (sort, desc) = (nav.sort)();
    let column = |label: &'static str, class: &'static str, by: Sort, first: bool| {
        let on = sort == by;
        rsx! {
            button {
                class: if on { "{class} on" } else { "{class}" },
                "aria-sort": if !on { "none" } else if desc { "descending" } else { "ascending" },
                onclick: move |_| nav.set_sort((by, if on { !desc } else { first })),
                "{label}"
                if on {
                    span { class: "lsort", if desc { "↓" } else { "↑" } }
                }
            }
        }
    };
    rsx! {
        div {
            class: "lhead",
            onmounted: move |e: MountedEvent| async move {
                if let Ok(rect) = e.data().get_client_rect().await {
                    on_height.call(rect.size.height);
                }
            },
            onpointerdown: move |_| hold.take(),
            {column("Name", "lname", Sort::Name, false)}
            {column("Kind", "lkind", Sort::Kind, false)}
            {column("Size", "lsize", Sort::Size, true)}
            {column("Modified", "ldate", Sort::Modified, true)}
            span { class: "lcopies", "Copies" }
        }
    }
}

/// A folder in a new tab (the middle button, or its menu).
fn open_in_tab(nav: Nav, shell: Shell, item: &Item) {
    if let Some(place) = folder_place(item) {
        let within = nav.within.peek().clone();
        crate::shell::open_tab(shell, crate::nav::At { place, within }, &item.name);
    }
}

/// What can be done with one item: its context menu, and the bar's "More"
/// where there is no right button.
pub fn item_menu(nav: Nav, shell: Shell, item: &Item) -> Vec<MenuItem> {
    let mut rows = Vec::new();
    let mut row = |label: &str, icon, run: Box<dyn Fn()>| {
        rows.push(MenuItem::call(label, Callback::new(move |()| run())).icon(icon));
    };
    let it = item.clone();
    if let Some(place) = folder_place(item) {
        row(
            "Open",
            icons::FOLDER,
            Box::new(move || nav.go(place.clone())),
        );
        let tab = Box::new(move || open_in_tab(nav, shell, &it));
        row("Open in new tab", icons::PLUS, tab);
    } else if viewable(item) {
        let look = move || {
            let mut preview = nav.preview;
            select::pick_one(nav, &it);
            preview.set(true);
        };
        row("Quick Look", icons::MAXIMIZE, Box::new(look));
    }
    if !nav.picked.peek().choosing() {
        let it = item.clone();
        let choose = move || select::choose(nav, Some(&it));
        row("Select", icons::CHECK, Box::new(choose));
    }
    if shell.form() == FormFactor::Phone {
        let it = item.clone();
        let details = move || select::pick_one(nav, &it);
        row("Details", icons::PANEL_BOTTOM, Box::new(details));
    }
    rows
}

/// One item: a cell of the grid or a row of the list. A press opens a
/// folder and picks a file; a second one looks into the file. With Shift
/// or ⌘/Ctrl, or while the ticks are out, a press picks any of them.
#[component]
fn ItemCell(
    item: Item,
    space: String,
    on: bool,
    /// The one of many the details are of.
    lead: bool,
    /// Ticks are out.
    choosing: bool,
    grid: bool,
    show_at: bool,
    /// Its height as drawn.
    on_height: EventHandler<f64>,
) -> Element {
    let mut nav = use_nav();
    let shell = app_shell::ui::use_shell();
    let hold = use_context::<Hold>();
    let i = item;
    let away = !i.online && i.available.is_none() && !i.dir && !matches!(i.src, Src::Doc { .. });
    let class = format!(
        "{}{}{}{}",
        if grid { "cell" } else { "row" },
        if on { " on" } else { "" },
        if lead { " lead" } else { "" },
        if away { " away" } else { "" }
    );
    let at = (show_at || tells_where(&i)).then(|| i.at.clone());
    let open = move |i: &Item| match folder_place(i) {
        Some(p) => nav.go(p),
        None => select::pick_one(nav, i),
    };
    let (down, press, tab, look, menu) = (i.clone(), i.clone(), i.clone(), i.clone(), i.clone());
    let menu_space = space.clone();
    rsx! {
        div {
            class: "{class}",
            role: "option",
            "aria-selected": on,
            onmounted: move |e: MountedEvent| async move {
                if let Ok(rect) = e.data().get_client_rect().await {
                    on_height.call(rect.size.height);
                }
            },
            onpointerdown: move |e: PointerEvent| hold.down(nav, &down, &e),
            onpointermove: move |e: PointerEvent| hold.moved(&e),
            onpointerup: move |_| hold.up(),
            onpointercancel: move |_| hold.up(),
            onclick: move |e: MouseEvent| {
                if !hold.was_long() && !select::press(nav, &press, e.modifiers()) {
                    open(&press);
                }
            },
            onmousedown: move |e: MouseEvent| {
                // The middle button: no autoscroll, a tab on release.
                if e.trigger_button() == Some(MouseButton::Auxiliary) {
                    e.prevent_default();
                }
            },
            onauxclick: move |e: PointerEvent| {
                if e.trigger_button() == Some(MouseButton::Auxiliary) {
                    e.prevent_default();
                    open_in_tab(nav, shell, &tab);
                }
            },
            ondoubleclick: move |e: MouseEvent| {
                let m = e.modifiers();
                let picks = choosing || m.shift() || m.meta() || m.ctrl();
                if !picks && !look.dir && viewable(&look) {
                    select::pick_one(nav, &look);
                    nav.preview.set(true);
                }
            },
            oncontextmenu: move |e: MouseEvent| {
                e.prevent_default();
                // A finger held on it picks it (`hold`).
                if !hold.by_finger() {
                    let p = e.client_coordinates();
                    select::menu(shell, nav, &menu, &menu_space, (p.x, p.y));
                }
            },
            if choosing {
                span { class: if on { "tick on" } else { "tick" },
                    if on {
                        IconView { icon: icons::CHECK, size: 14.0 }
                    }
                }
            }
            KindIcon { icon: icon(&i.kind.icon), thumb: sidecar_url(&i, &space, drive_sidecars::Kind::Thumb256) }
            if grid {
                span { class: "cname", title: "{i.name}", "{i.name}" }
                span { class: "csub",
                    if i.dir { "{i.kind.name}" } else { "{human(i.size)}" }
                }
                if let Some(at) = at {
                    span { class: "cat", "{at}" }
                }
            } else {
                span { class: "lname",
                    span { class: "nm", title: "{i.name}", "{i.name}" }
                    if let Some(at) = at {
                        span { class: "cat", "{at}" }
                    }
                }
                span { class: "lkind", "{i.kind.name}" }
                span { class: "lsize", if !i.dir { "{human(i.size)}" } }
                span { class: "ldate", "{date(i.mtime)}" }
                span { class: "lcopies",
                    if let Some((label, cls)) = copies_label(&i) {
                        span { class: "chip {cls}", "{label}" }
                    }
                    if i.available.is_some() && matches!(i.src, Src::Index { .. }) {
                        span { class: "chip any", title: "Kept on the node: reachable while its computer is off", "anywhere" }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_in_names_go_by_their_value() {
        let mut names = [
            "Take 10", "take 2", "Take 1", "Åben", "Take 02b", "Zebra", "Take",
        ];
        names.sort_by(|a, b| natural(a, b));
        assert_eq!(
            names,
            [
                "Take", "Take 1", "take 2", "Take 02b", "Take 10", "Zebra", "Åben"
            ]
        );
        // One order for every pair, whichever comes first.
        assert_eq!(natural("a", "A"), natural("A", "a").reverse());
    }

    #[test]
    fn only_the_rows_near_the_screen_are_drawn() {
        // Ten thousand rows of 40 px, 60 px of head, a screen of 800.
        let top = in_view(10_000, 40.0, 60.0, 0.0, 800.0);
        assert_eq!(top.start, 0);
        assert!(top.end < 50, "{top:?}");
        let middle = in_view(10_000, 40.0, 60.0, 200_000.0, 800.0);
        assert!(
            middle.contains(&5_000) && middle.contains(&5_020),
            "{middle:?}"
        );
        assert!(middle.len() < 70, "{middle:?}");
        let end = in_view(10_000, 40.0, 60.0, 400_000.0, 800.0);
        assert_eq!(end.end, 10_000);
        // Scrolled past a list that has become short: nothing, no panic.
        assert!(in_view(3, 40.0, 60.0, 400_000.0, 800.0).is_empty());
        assert_eq!(in_view(3, 40.0, 60.0, 0.0, 800.0), 0..3);
    }

    #[test]
    fn a_few_pixels_of_scroll_draw_nothing_anew() {
        let a = in_view(10_000, 40.0, 60.0, 9_010.0, 800.0);
        assert_eq!(a, in_view(10_000, 40.0, 60.0, 9_030.0, 800.0));
    }

    #[test]
    fn a_grid_has_as_many_columns_as_its_style_sheet_draws() {
        assert_eq!(columns(390.0), 3);
        assert_eq!(columns(834.0), 6);
        assert_eq!(columns(80.0), 1);
    }
}
