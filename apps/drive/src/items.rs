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

use app_shell::ui::{FormFactor, IconView, Shell, icons, use_shell};
use dioxus::html::geometry::PixelsVector2D;
use dioxus::html::input_data::MouseButton;
use dioxus::prelude::*;
use drive_dioxus::{use_doc, use_drive};
use drive_files::{adopt, files_doc, space_doc, tree};

use crate::browser::{
    Item, KindIcon, Nav, Place, Sort, Src, app_links, copies_label, date, folder_place, human,
    icon, sidecar_url, use_nav,
};
use crate::carry::Carry;
use crate::common::{Nothing, Waiting};
use crate::folder::inside;
use crate::item_menu::use_hands;
use crate::look;
use crate::select::{self, BandBox, Hold, Tiles};

/// Drawn beyond each edge of what is seen, so a quick scroll finds rows
/// already there and the page's head can be of any height up to this.
const AROUND: f64 = 700.0;
/// The rows drawn start and end on a multiple of this: a scroll of a few
/// pixels draws nothing anew.
const STEP: usize = 6;

/// How a grid is laid out: its style sheets draw the first frame by the same
/// numbers.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Cells {
    /// The narrowest cell, and what is between two.
    cell: f64,
    gap: f64,
    /// Beside the first and the last, and over the first row.
    side: f64,
    top: f64,
}

impl Cells {
    /// `.grid` in drive.css.
    const WIDE: Cells = Cells {
        cell: 124.0,
        gap: 6.0,
        side: 14.0,
        top: 10.0,
    };
    /// `.grid` in phone.css.
    const PHONE: Cells = Cells {
        cell: 96.0,
        gap: 12.0,
        side: 20.0,
        top: 4.0,
    };
    /// `.grid.photos` in phone.css: edge to edge.
    const PHOTOS: Cells = Cells {
        cell: 110.0,
        gap: 2.0,
        side: 0.0,
        top: 4.0,
    };

    /// How many cells stand side by side on a page this wide.
    fn across(self, width: f64) -> usize {
        let room = width - 2.0 * self.side + self.gap;
        ((room / (self.cell + self.gap)).floor() as usize).max(1)
    }
}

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
    let nav = use_nav();
    let page = nav.page;
    // The folder it shows takes what is let go on it, empty or not.
    let carry = use_context::<Carry>();
    let org = use_drive().org.clone();
    let shows = use_memo(move || {
        let folder = matches!(*nav.place.read(), Place::Drive(_));
        let own = nav.within.read().is_none() && nav.query.read().is_empty();
        (folder && own).then(|| nav.place.read().clone())
    });
    let lit = shows().is_some_and(|place| carry.lit(&org, &place));
    // A page arrived at: its top (or where it was left), once it is drawn.
    use_effect(move || {
        if (page.want)().is_some() {
            spawn(page.settle());
        }
    });
    rsx! {
        div {
            class: if lit { "content into" } else { "content" },
            onpointermove: move |_| {
                carry.over_page(page);
                if let Some(place) = shows.peek().as_ref() {
                    carry.over(&org, place);
                }
            },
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
pub fn Items(
    items: ReadSignal<Vec<Item>>,
    show_at: bool,
    /// Said when there are none (empty: nothing is drawn).
    empty: String,
    /// The picture over it.
    #[props(default = "Folder".to_string())]
    icon: String,
    loading: bool,
) -> Element {
    let mut nav = use_nav();
    let shell = use_shell();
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
                Waiting {}
            } else if !empty.is_empty() {
                Nothing { icon, words: empty }
            }
        };
    }
    let phone = shell.form() == FormFactor::Phone;
    let pictures = mostly_pictures(&list);
    let grid = (nav.view)().is_grid(phone, || pictures);
    let photos = phone && grid && pictures;
    rsx! {
        // Another view is another box: its rows are measured afresh.
        Rows {
            key: "{grid} {phone} {photos}",
            with_at: show_at || list.iter().any(tells_where),
            list: Listed(list),
            show_at,
            grid,
            phone,
            photos,
        }
    }
}

/// Whether a folder is one of photos: they are looked at, not read.
pub fn mostly_pictures(list: &[Item]) -> bool {
    let pictures = list.iter().filter(|i| is_picture(i)).count();
    pictures >= 3 && pictures * 4 >= list.len() * 3
}

pub fn is_picture(i: &Item) -> bool {
    !i.dir && (i.kind.id == "image" || i.kind.parent == "image")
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
    phone: bool,
    /// Pictures side by side, their names left to the one that is opened.
    photos: bool,
) -> Element {
    let nav = use_nav();
    let page = nav.page;
    // The space the items are in (a project another org shared: that org).
    let org = use_drive().org.clone();
    let space = (nav.within)().unwrap_or_else(|| org.clone());
    let hands = use_hands(&space);
    let shell = use_shell();
    let carry = use_context::<Carry>();
    let on_menu = {
        let space = space.clone();
        use_callback(move |(item, at): (Item, (f64, f64))| {
            select::menu(shell, nav, &hands, &item, &space, at);
        })
    };
    // How much is in the Drive's folders is known without asking anyone.
    let (drive, reg) = (use_doc(files_doc(&org)), use_doc(space_doc(&org)));
    let on_down = {
        let (space, drive, reg) = (space.clone(), drive.clone(), reg.clone());
        use_callback(move |(item, e): (Item, PointerEvent)| {
            carry.down(shell, nav, &item, &space, (&drive, &reg), &e);
        })
    };
    let kept = use_memo(move || adopt::adoptions(&reg.loro()));
    let files = nav.within.read().is_none().then(|| (drive.loro(), kept()));
    // One row's height with the gap after it, and how far down the page the
    // first row is: measured once drawn, close to it before that.
    let mut pitch = use_signal(|| match (grid, phone) {
        (true, _) if photos => 131.0,
        (true, _) => 171.0,
        (false, true) => 66.0,
        (false, false) => 40.0,
    });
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
    let cells = match (phone, photos) {
        (_, true) => Cells::PHOTOS,
        (true, _) => Cells::PHONE,
        _ => Cells::WIDE,
    };
    let across = use_memo(move || {
        let (width, _) = (page.size)();
        if !grid || width == 0.0 {
            1
        } else {
            cells.across(width)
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
    let gap = if grid { cells.gap } else { 0.0 };
    let picked = select::marks(nav);
    let choosing = picked.choosing();
    let from = (shown.start * across).min(len);
    let to = (shown.end * across).min(len);
    // Where they all are, for a rectangle drawn over them (the paddings of
    // `.grid` and `.list` in their style sheets); it can begin anywhere down to the
    // window's foot, however short the list.
    let (page_width, height) = (page.size)();
    let rest = (height - before()).floor().max(0.0);
    let (left, width) = beside();
    let width = if width > 0.0 { width } else { page_width };
    let (pad, side) = match (grid, phone) {
        (true, _) => (cells.top, cells.side),
        (false, true) => (0.0, 0.0),
        (false, false) => (6.0, 0.0),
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
                "{}{}{}{}",
                if grid { "grid" } else { "list" },
                if photos { " photos" } else { "" },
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
                    holds: holds(files.as_ref(), &i),
                    item: i,
                    space: space.clone(),
                    grid,
                    phone,
                    photo: photos,
                    show_at,
                    on_menu,
                    on_down,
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

/// How many things are in a folder of the Drive (`None`: not one of ours),
/// the folders on computers that show in it among them.
fn holds(files: Option<&(loro::LoroDoc, Vec<adopt::Adoption>)>, i: &Item) -> Option<usize> {
    let (files, kept) = files?;
    match &i.src {
        Src::Tree { id, .. } if i.dir => {
            let id = tree::parse_id(id)?;
            let own = tree::count(files, Some(id));
            if kept.is_empty() {
                return Some(own);
            }
            let more = adopt::names_in(kept, &tree::path_of(files, id));
            let new = |name: &str| tree::lookup(files, Some(id), name).is_none();
            Some(own + more.iter().filter(|(name, _)| new(name)).count())
        }
        _ => None,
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

/// Names longer than this are cut in the middle when there is no room.
const LONG_NAME: usize = 22;
/// What is kept of a long name's end, at most.
const NAME_END: usize = 12;

/// A long name in two: a start that may be cut short, and an end that always
/// shows, since it is the end that tells two takes apart (a number, the
/// extension). The end begins at a word when one begins there.
fn name_parts(name: &str) -> (&str, &str) {
    if name.chars().count() <= LONG_NAME {
        return (name, "");
    }
    let from = name
        .char_indices()
        .rev()
        .nth(NAME_END - 1)
        .map_or(0, |(at, _)| at);
    let tail = &name[from..];
    let word = tail
        .char_indices()
        .find(|(_, c)| matches!(c, ' ' | '_' | '-'))
        .map(|(at, c)| at + if c == ' ' { 0 } else { c.len_utf8() })
        .filter(|at| tail[*at..].chars().count() >= 5);
    name.split_at(from + word.unwrap_or(0))
}

/// An item's name, its end always in sight; what was looked for is marked.
#[component]
fn Name(class: String, name: String) -> Element {
    if crate::results::hits(&name) {
        return rsx! {
            span { class: "{class}", title: "{name}", crate::results::Marked { text: name.clone() } }
        };
    }
    let (start, end) = name_parts(&name);
    if end.is_empty() {
        return rsx! {
            span { class: "{class}", title: "{name}", "{name}" }
        };
    }
    rsx! {
        span { class: "{class} cut", title: "{name}",
            span { class: "nstart", "{start}" }
            span { class: "nend", "{end}" }
        }
    }
}

/// The line under a name on a phone: where it is when that is what tells it
/// apart, else how much it is and when it was changed.
fn under_name(i: &Item, size: &str, at: Option<String>) -> String {
    let said = at.unwrap_or_else(|| {
        let when = short_date(i.mtime);
        let said: Vec<&str> = [size, when.as_str()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect();
        said.join(" · ")
    });
    if said.is_empty() {
        i.kind.name.clone()
    } else {
        said
    }
}

/// A day: without its year in this one, without its day before that.
fn short_date(ms: i64) -> String {
    let now = crate::host::date_parts(crate::host::now_ms()).2;
    let full = date(ms);
    let Some((day, year)) = full.rsplit_once(", ") else {
        return full;
    };
    if year == now.to_string() {
        return day.to_string();
    }
    let month = day.split(' ').next().unwrap_or_default();
    format!("{month} {year}")
}

fn is_a(i: &Item, kind: &str) -> bool {
    i.kind.id == kind || i.kind.parent == kind
}

/// A list row's small picture: not a sound's, whose waveform is a dash
/// there, nor a text's, whose page of words is a white square.
pub fn row_thumb(i: &Item, space: &str) -> Option<String> {
    if is_a(i, "audio") || is_a(i, "text") {
        return None;
    }
    sidecar_url(i, space, drive_sidecars::Kind::Thumb256)
}

/// A folder in a new tab (the middle button, or its menu).
fn open_in_tab(nav: Nav, shell: Shell, item: &Item) {
    if let Some(place) = folder_place(item) {
        let within = nav.within.peek().clone();
        crate::shell::open_tab(shell, crate::nav::At { place, within }, &item.name);
    }
}

/// One item: a cell of the grid or a row of the list. A press opens a
/// folder and picks a file, a second one opens the file; on a phone the
/// first does ([`look::press`]). With Shift or ⌘/Ctrl, or while the ticks
/// are out, a press picks any of them.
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
    phone: bool,
    /// One of a grid of photos: only what is no picture says its name.
    photo: bool,
    show_at: bool,
    /// How many things are in it, when that is known.
    holds: Option<usize>,
    /// Its menu, asked for at a point of the window.
    on_menu: EventHandler<(Item, (f64, f64))>,
    /// It is pressed: it may be carried off.
    on_down: EventHandler<(Item, PointerEvent)>,
    /// Its height as drawn.
    on_height: EventHandler<f64>,
) -> Element {
    let nav = use_nav();
    let shell = app_shell::ui::use_shell();
    let hold = use_context::<Hold>();
    let carry = use_context::<Carry>();
    let i = item;
    let own = nav.within.read().is_none();
    let to = folder_place(&i).filter(|_| own);
    let over = space.clone();
    let lit = use_memo(use_reactive((&over, &to), move |(space, to)| {
        to.is_some_and(|p| carry.lit(&space, &p))
    }));
    let away = !i.online && i.available.is_none() && !i.dir && !matches!(i.src, Src::Doc { .. });
    let class = format!(
        "{}{}{}{}{}",
        if grid { "cell" } else { "row" },
        if on { " on" } else { "" },
        if lead { " lead" } else { "" },
        if away { " away" } else { "" },
        if lit() { " into" } else { "" }
    );
    let at = (show_at || tells_where(&i)).then(|| crate::results::place_line(&i));
    let open = move |i: &Item, e: &MouseEvent| match folder_place(i) {
        Some(p) => {
            select::went(nav, e);
            nav.go(p);
        }
        None => look::press(nav, shell, i.clone()),
    };
    let (down, press, tab, twice, menu) = (i.clone(), i.clone(), i.clone(), i.clone(), i.clone());
    let more = i.clone();
    let links = app_links(&i, &space);
    let size = match holds {
        Some(n) => inside(n),
        None if i.dir => String::new(),
        None => human(i.size),
    };
    let thumb = if grid {
        sidecar_url(&i, &space, drive_sidecars::Kind::Thumb256)
    } else {
        row_thumb(&i, &space)
    };
    rsx! {
        div {
            class: "{class}",
            role: "option",
            "aria-selected": on,
            "aria-label": photo.then(|| i.name.clone()),
            onmounted: move |e: MountedEvent| async move {
                if let Ok(rect) = e.data().get_client_rect().await {
                    on_height.call(rect.size.height);
                }
            },
            onpointerdown: move |e: PointerEvent| {
                hold.down(nav, &down, &e);
                on_down.call((down.clone(), e));
            },
            onpointermove: move |e: PointerEvent| {
                hold.moved(&e);
                if let Some(to) = &to {
                    carry.over(&over, to);
                }
            },
            onpointerup: move |_| hold.up(),
            onpointercancel: move |_| hold.up(),
            onclick: move |e: MouseEvent| {
                if carry.was_carried() || hold.was_long() || select::is_second(nav, &e) {
                    return;
                }
                if !select::press(nav, &press, e.modifiers()) {
                    open(&press, &e);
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
                if !(choosing || m.shift() || m.meta() || m.ctrl() || select::is_second(nav, &e)) {
                    look::open(nav, twice.clone());
                    // An app's document opens in its app.
                    crate::open::open(&links);
                }
            },
            oncontextmenu: move |e: MouseEvent| {
                e.prevent_default();
                // A finger held on it picks it (`hold`).
                if !hold.by_finger() {
                    let p = e.client_coordinates();
                    on_menu.call((menu.clone(), (p.x, p.y)));
                }
            },
            if choosing {
                span { class: if on { "tick on" } else { "tick" },
                    if on {
                        IconView { icon: icons::CHECK, size: 14.0 }
                    }
                }
            }
            KindIcon { icon: icon(&i.kind.icon), thumb, class: if is_a(&i, "audio") { "sound" } else { "" } }
            if photo {
                if !is_picture(&i) {
                    Name { class: "cname", name: i.name.clone() }
                }
            } else if grid {
                Name { class: "cname", name: i.name.clone() }
                span { class: "csub", "{size}" }
                if let Some(at) = at {
                    span { class: "cat", title: "{i.at}", "{at}" }
                }
            } else if phone {
                span { class: "lname",
                    Name { class: "nm", name: i.name.clone() }
                    span { class: "lsub", {under_name(&i, &size, at)} }
                }
                if !choosing {
                    button {
                        class: "lmore",
                        "aria-label": "More for {i.name}",
                        "aria-haspopup": "menu",
                        // The row under it is not pressed, or held.
                        onpointerdown: move |e: PointerEvent| e.stop_propagation(),
                        onclick: move |e: MouseEvent| {
                            e.stop_propagation();
                            let p = e.client_coordinates();
                            on_menu.call((more.clone(), (p.x, p.y)));
                        },
                        IconView { icon: icons::MORE, size: 20.0 }
                    }
                }
            } else {
                span { class: "lname",
                    Name { class: "nm", name: i.name.clone() }
                    if let Some(at) = at {
                        span { class: "cat", title: "{i.at}", "{at}" }
                    }
                }
                span { class: "lkind", "{i.kind.name}" }
                span { class: "lsize", "{size}" }
                span { class: "ldate", "{date(i.mtime)}" }
                span { class: "lcopies",
                    if let Some((label, cls)) = copies_label(&i) {
                        span { class: "chip {cls}", "{label}" }
                    }
                    if i.available.is_some() && matches!(i.src, Src::Index { .. }) {
                        span { class: "chip any", title: "Opens even while its computer is off", "anywhere" }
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
    fn a_long_name_keeps_the_end_that_tells_it_apart() {
        assert_eq!(name_parts("Paper Boats.wav"), ("Paper Boats.wav", ""));
        assert_eq!(
            name_parts("Paper Boats lead vocal take 12.wav"),
            ("Paper Boats lead vocal", " take 12.wav")
        );
        assert_eq!(
            name_parts("paper_boats_lead_vocal_double_07.wav"),
            ("paper_boats_lead_vocal_double_", "07.wav")
        );
        // No word begins there: the last of it, whole letters only.
        let (start, end) = name_parts("ååååååååååååååååååååååååååå.wav");
        assert_eq!((start.chars().count(), end.chars().count()), (19, 12));
        assert_eq!(name_parts("Session backup from Tuesday-1.wav").1, "1.wav");
        // Not less than that: an extension alone tells nothing.
        assert_eq!(
            name_parts("Session backup from (Tuesday).wav").1,
            "Tuesday).wav"
        );
    }

    #[test]
    fn a_folder_counts_the_folders_on_computers_that_show_in_it() {
        let d = loro::LoroDoc::new();
        let band = tree::mkdir(&d, None, "Band").unwrap();
        tree::mkdir(&d, Some(band), "Takes").unwrap();
        let empty = tree::mkdir(&d, None, "Empty").unwrap();
        let kept = |at: &str| adopt::Adoption {
            at: at.into(),
            location: "l1".into(),
            sub: String::new(),
            by: "d1".into(),
            added: 1,
        };
        let kinds = drive_spine::kinds::Kinds::load(&loro::LoroDoc::new());
        let folder = |id: loro::TreeID| Item {
            name: "Band".into(),
            dir: true,
            size: 0,
            mtime: 0,
            kind: kinds.of_file("Band", true).clone(),
            src: Src::Tree {
                id: tree::id_string(id),
                hash: String::new(),
            },
            at: String::new(),
            online: true,
            copies: 0,
            kept: None,
            available: None,
        };
        let own = (d.clone(), Vec::new());
        assert_eq!(holds(Some(&own), &folder(band)), Some(1));
        assert_eq!(holds(Some(&own), &folder(empty)), Some(0));
        // One in a folder that is there, one beside it, one elsewhere.
        let with = (
            d,
            ["Band/Takes/Old", "Band/Mixes", "Other"].map(kept).to_vec(),
        );
        assert_eq!(holds(Some(&with), &folder(band)), Some(2));
        assert_eq!(holds(Some(&with), &folder(empty)), Some(0));
        assert_eq!(holds(None, &folder(band)), None);
    }

    #[test]
    fn a_grid_has_as_many_columns_as_its_style_sheet_draws() {
        assert_eq!(Cells::WIDE.across(834.0), 6);
        assert_eq!(Cells::WIDE.across(80.0), 1);
        for width in [360.0, 390.0, 430.0] {
            assert_eq!(Cells::PHONE.across(width), 3, "{width}");
            assert_eq!(Cells::PHOTOS.across(width), 3, "{width}");
        }
    }
}
