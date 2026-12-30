//! Picking many things at once, in a grid or a list: a Shift-press reaches
//! from the one picked before, ⌘/Ctrl adds or takes one, ⌘/Ctrl+A picks
//! everything in view, a rectangle drawn from the empty background picks
//! what it touches, and a finger held on a thing starts picking with ticks.
//!
//! What is picked is kept as keys ([`Picked`]) beside `Nav::selected`, the
//! one item the details and Quick Look are of: the lead of many. The list
//! draws only what is on screen, so a reach or a rectangle is worked out
//! from the items' places in it ([`Tiles`]), never from the elements.

use std::collections::HashSet;
use std::ops::Range;
use std::rc::Rc;

use app_shell::ui::{FormFactor, IconView, PopupContent, Shell, icons};
use dioxus::html::input_data::MouseButton;
use dioxus::prelude::*;

use crate::browser::Item;
use crate::carry::Carry;
use crate::item_menu::Hands;
use crate::nav::{Nav, Navs, use_nav};

/// Picking's sheet: the ticks, the rectangle, the bar, the details of many.
pub const STYLE: Asset = asset!("/assets/select.css");

// ── what is picked ──────────────────────────────────────────────────────

/// What is picked in a tab.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Picked {
    keys: Rc<HashSet<String>>,
    /// Where a reach (Shift) starts.
    anchor: Option<String>,
    /// The one picked last: `Nav::selected` too, as long as these hold.
    lead: Option<String>,
    /// Ticks are out, and a press picks instead of opening.
    choosing: bool,
}

impl Picked {
    fn one(key: String) -> Self {
        Self {
            keys: Rc::new(HashSet::from([key.clone()])),
            anchor: Some(key.clone()),
            lead: Some(key),
            choosing: false,
        }
    }

    pub fn has(&self, key: &str) -> bool {
        self.keys.contains(key)
    }

    pub fn count(&self) -> usize {
        self.keys.len()
    }

    pub fn choosing(&self) -> bool {
        self.choosing
    }

    /// Whether `key` is the one the details are of, among many.
    pub fn leads(&self, key: &str) -> bool {
        self.count() > 1 && self.lead.as_deref() == Some(key)
    }

    /// These, as long as `selected` is still their lead; else what is
    /// selected, alone: it moved on by itself (an arrow key, a closed
    /// details sheet), and so the many are no more.
    fn or_selected(self, selected: Option<String>) -> Self {
        if self.choosing || (self.count() > 0 && self.lead == selected) {
            return self;
        }
        selected.map_or_else(Self::default, Self::one)
    }

    /// With `key` picked too, or no longer.
    fn toggled(&self, list: &[Item], key: &str) -> Self {
        let mut keys = (*self.keys).clone();
        let lead = if keys.insert(key.to_string()) {
            Some(key.to_string())
        } else {
            keys.remove(key);
            list.iter().rev().map(Item::key).find(|k| keys.contains(k))
        };
        Self {
            keys: Rc::new(keys),
            anchor: Some(key.to_string()),
            lead,
            choosing: self.choosing,
        }
    }

    /// Everything from the anchor to `key`; `keep`: besides what is picked.
    fn reaching(&self, list: &[Item], key: &str, keep: bool) -> Self {
        let place = |k: &str| list.iter().position(|i| i.key() == k);
        let Some(to) = place(key) else {
            return self.clone();
        };
        let from = self.anchor.as_deref().and_then(place).unwrap_or(to);
        let base = if keep {
            self.clone()
        } else {
            Self {
                choosing: self.choosing,
                ..Self::default()
            }
        };
        Self {
            anchor: Some(list[from].key()),
            lead: Some(key.to_string()),
            ..base.with(list, from.min(to)..from.max(to) + 1)
        }
    }

    /// These and the items at `places` of the list, the last one leading.
    fn with(&self, list: &[Item], places: impl IntoIterator<Item = usize>) -> Self {
        let mut keys = (*self.keys).clone();
        let mut ends: Option<(&Item, &Item)> = None;
        for i in places.into_iter().filter_map(|n| list.get(n)) {
            keys.insert(i.key());
            ends = Some((ends.map_or(i, |(first, _)| first), i));
        }
        Self {
            keys: Rc::new(keys),
            anchor: ends.map(|(a, _)| a.key()).or_else(|| self.anchor.clone()),
            lead: ends.map(|(_, z)| z.key()).or_else(|| self.lead.clone()),
            choosing: self.choosing,
        }
    }

    /// Everything there is, the lead staying where it is.
    fn all(&self, list: &[Item]) -> Self {
        let all = self.with(list, 0..list.len());
        let lead = self.lead.clone().filter(|l| all.has(l));
        Self {
            lead: lead.or_else(|| list.first().map(Item::key)),
            ..all
        }
    }

    /// Without what the list no longer has; `None` when it has them all.
    fn still_in(&self, list: &[Item]) -> Option<Self> {
        let here: Vec<String> = list.iter().map(Item::key).filter(|k| self.has(k)).collect();
        if here.len() == self.count() {
            return None;
        }
        let lead = self
            .lead
            .clone()
            .filter(|l| here.contains(l))
            .or_else(|| here.last().cloned());
        Some(Self {
            keys: Rc::new(here.into_iter().collect()),
            anchor: self.anchor.clone(),
            lead,
            choosing: self.choosing,
        })
    }

    /// The picked items, in the list's order.
    pub fn items(&self, list: &[Item]) -> Vec<Item> {
        list.iter()
            .filter(|i| self.has(&i.key()))
            .cloned()
            .collect()
    }
}

/// The key `step` places on from `current` (the first one when nothing is
/// picked), staying inside the list.
fn stepped(list: &[Item], current: Option<&str>, step: usize, forward: bool) -> Option<String> {
    let last = list.len().checked_sub(1)?;
    let at = current.and_then(|c| list.iter().position(|i| i.key() == c));
    let to = match at {
        None => 0,
        Some(i) if forward => (i + step).min(last),
        Some(i) => i.saturating_sub(step),
    };
    Some(list[to].key())
}

// ── a tab's pick ────────────────────────────────────────────────────────

/// What is picked in the tab, for drawing (subscribes): one or many.
pub fn marks(nav: Nav) -> Picked {
    let selected = nav.selected.read().as_ref().map(Item::key);
    (nav.picked)().or_selected(selected)
}

/// [`marks`], not subscribing.
pub fn now(nav: Nav) -> Picked {
    let selected = nav.selected.peek().as_ref().map(Item::key);
    let picked = nav.picked.peek().clone();
    picked.or_selected(selected)
}

/// Whether the tab is picking many (its bar is out, a phone's details
/// sheet stays away).
pub fn picking(nav: Nav) -> bool {
    let marks = marks(nav);
    marks.choosing || marks.count() > 1
}

/// The items the tab's list has, in their order.
pub fn listed(nav: Nav) -> Rc<Vec<Item>> {
    Rc::clone(&nav.visible.peek())
}

fn put(mut nav: Nav, picked: Picked, list: &[Item]) {
    let lead = picked
        .lead
        .as_deref()
        .and_then(|l| list.iter().find(|i| i.key() == l))
        .cloned();
    nav.picked.set(picked);
    if *nav.selected.peek() != lead {
        nav.selected.set(lead);
    }
}

/// Pick this one and no other.
pub fn pick_one(mut nav: Nav, item: &Item) {
    nav.picked.set(Picked::one(item.key()));
    nav.selected.set(Some(item.clone()));
}

/// Pick everything in view.
pub fn pick_all(nav: Nav) {
    let list = listed(nav);
    put(nav, now(nav).all(&list), &list);
}

/// Nothing picked, and no ticks.
pub fn clear(mut nav: Nav) {
    if *nav.picked.peek() != Picked::default() {
        nav.picked.set(Picked::default());
    }
    if nav.selected.peek().is_some() {
        nav.selected.set(None);
    }
}

/// Bring the ticks out, `item` ticked (or what is picked already).
pub fn choose(nav: Nav, item: Option<&Item>) {
    let was = item.map_or_else(|| now(nav), |i| Picked::one(i.key()));
    let next = Picked {
        choosing: true,
        ..was
    };
    put(nav, next, &listed(nav));
}

/// A press on an item: whether it picked. If not, it opens the item.
pub fn press(nav: Nav, item: &Item, m: Modifiers) -> bool {
    let (was, list, key) = (now(nav), listed(nav), item.key());
    let add = m.meta() || m.ctrl() || was.choosing;
    let next = if m.shift() {
        was.reaching(&list, &key, add)
    } else if add {
        was.toggled(&list, &key)
    } else {
        return false;
    };
    put(nav, next, &list);
    true
}

/// A finger held on an item: the ticks come out, or, when they are, it
/// reaches from the last one ticked.
fn held(nav: Nav, item: &Item) {
    let was = now(nav);
    if was.choosing {
        let list = listed(nav);
        put(nav, was.reaching(&list, &item.key(), true), &list);
    } else {
        choose(nav, Some(item));
    }
    crate::host::eval("navigator.vibrate && navigator.vibrate(12)");
}

/// The list shows other items now: what is not among them is not picked.
/// `loading`: they are still on their way.
pub fn keep_listed(nav: Nav, list: &[Item], loading: bool) {
    // One picked thing stays, as its details do.
    let was = nav.picked.peek().clone();
    if was.count() < 2 && !was.choosing {
        return;
    }
    if list.is_empty() {
        if !loading {
            clear(nav);
        }
    } else if let Some(next) = now(nav).still_in(list) {
        put(nav, next, list);
    }
}

/// The list is off the screen: a page without one has nothing to pick, and
/// nothing out of sight stays picked.
pub fn gone(mut nav: Nav, list: &Rc<Vec<Item>>) {
    // Another page's list may be there already: it looks after itself.
    if !Rc::ptr_eq(&listed(nav), list) {
        return;
    }
    nav.visible.set(Rc::default());
    let was = nav.picked.peek().clone();
    if was.count() > 1 || was.choosing {
        clear(nav);
    }
}

/// `Nav::selected` moved on by itself: forget the many it led.
pub fn follow_selected(mut nav: Nav) {
    let selected = nav.selected.read().as_ref().map(Item::key);
    let stale = {
        let picked = nav.picked.peek();
        !picked.choosing && picked.count() > 0 && picked.lead != selected
    };
    if stale {
        nav.picked.set(Picked::default());
    }
}

/// An item's context menu; on one of many picked, what the bar does to
/// them all.
pub fn menu(shell: Shell, nav: Nav, hands: &Hands, item: &Item, space: &str, at: (f64, f64)) {
    let (x, y) = at;
    let was = now(nav);
    if was.count() > 1 && was.has(&item.key()) {
        let space = space.to_string();
        let draw = crate::together::lasting(|| {
            Callback::new(move |()| {
                rsx! {
                    crate::mobile::WithTab { nav,
                        div { class: "pickmenu",
                            crate::together::Acts { space: space.clone() }
                            button {
                                class: "pickact",
                                onclick: move |_| {
                                    clear(nav);
                                    shell.close_popup();
                                },
                                IconView { icon: icons::X, size: 18.0 }
                                span { "Clear" }
                            }
                        }
                    }
                }
            })
        });
        shell.popup(x, y, PopupContent::Custom(draw));
        return;
    }
    // A phone's details are a sheet: it would cover the menu.
    if shell.form() != FormFactor::Phone && !was.choosing {
        pick_one(nav, item);
    }
    hands.item_menu(item, at);
}

// ── the keys ────────────────────────────────────────────────────────────

/// ⌘/Ctrl+A, Shift with an arrow and Escape, for the active tab's list:
/// heard before anything else in the page, and left alone in a field and
/// under a sheet, a menu or Quick Look (whose Escape it only passes on). (The arrows alone are Quick
/// Look's.)
const KEYS_JS: &str = r#"
const own = (t) => t && (t.isContentEditable || ['INPUT', 'TEXTAREA', 'SELECT'].includes(t.tagName));
const columns = () => {
  const cells = document.querySelectorAll('[data-active-tab="1"] .grid > .cell');
  if (!cells.length) return 1;
  const top = cells[0].offsetTop;
  let n = 0;
  for (const c of cells) { if (c.offsetTop !== top) break; n++; }
  return Math.max(n, 1);
};
const onKey = (e) => {
  // What had the focus in a sheet or a menu can be gone (a button that
  // became another one): the key is on the page then, where nobody hears it.
  if (e.key === 'Escape' && e.target === document.body) {
    const over = [...document.querySelectorAll('.as-sheet-layer, .as-popup-layer')].pop();
    if (over) {
      e.stopPropagation();
      over.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
      return;
    }
  }
  if (e.altKey || own(e.target)) return;
  const mod = e.metaKey || e.ctrlKey;
  const all = mod && !e.shiftKey && e.key.toLowerCase() === 'a';
  const reach = !mod && e.shiftKey && e.key.startsWith('Arrow');
  const none = !mod && !e.shiftKey && e.key === 'Escape';
  if (!all && !reach && !none) return;
  if (!document.querySelector('[data-active-tab="1"] [role="listbox"]')) return;
  if (document.querySelector('.as-sheet-layer, .as-popup-layer, .fullview')) return;
  if (!none) { e.preventDefault(); e.stopPropagation(); }
  dioxus.send((all ? 'All' : e.key) + ':' + columns());
  if (reach) requestAnimationFrame(() => requestAnimationFrame(() => {
    const at = document.querySelector('[data-active-tab="1"] :is(.cell.lead, .row.lead)');
    if (at) at.scrollIntoView({ block: 'nearest' });
  }));
};
if (window.__drivePick) window.removeEventListener('keydown', window.__drivePick, true);
window.__drivePick = onKey;
window.addEventListener('keydown', onKey, true);
await new Promise(() => {});
"#;

/// The keys that pick, on the active tab.
pub fn use_pick_keys(navs: Navs, carry: Carry) {
    use_hook(move || {
        spawn(async move {
            let mut keys = document::eval(KEYS_JS);
            while let Ok(k) = keys.recv::<String>().await {
                let (key, cols) = k.rsplit_once(':').unwrap_or((k.as_str(), "1"));
                // Escape puts down what is carried, and no more.
                if key == "Escape" && carry.drop_it() {
                    continue;
                }
                pick_key(navs.active_now(), key, cols.parse().unwrap_or(1));
            }
        });
    });
}

fn pick_key(nav: Nav, key: &str, columns: usize) {
    match key {
        "Escape" => clear(nav),
        "All" => pick_all(nav),
        _ => {
            let (was, list) = (now(nav), listed(nav));
            let rows =
                matches!(key, "ArrowUp" | "ArrowDown") && nav.view.peek().is_grid(false, || false);
            let step = if rows { columns.max(1) } else { 1 };
            let forward = matches!(key, "ArrowDown" | "ArrowRight");
            if let Some(to) = stepped(&list, was.lead.as_deref(), step, forward) {
                put(nav, was.reaching(&list, &to, was.choosing), &list);
            }
        }
    }
}

// ── a finger on an item ─────────────────────────────────────────────────

/// How long a finger rests on a thing before it is picked, ms: before the
/// phone's own long press.
const LONG_PRESS: u32 = 420;
/// How long the second click of a double-click can take, in ms.
const DOUBLE: f64 = 500.0;
/// How far it may slip meanwhile.
const STILL: f64 = 10.0;

/// A press on one of a list's items while it lasts (one list, one of
/// these: its items find it in their context).
#[derive(Clone, Copy)]
pub struct Hold {
    /// The finger down: which press it is, and where it began.
    finger: CopyValue<Option<(u32, f64, f64)>>,
    presses: CopyValue<u32>,
    /// The press was a long one, which has picked already.
    long: CopyValue<bool>,
    /// The press began on an item (or the list's head), not beside them.
    taken: CopyValue<bool>,
}

/// A click: when (ms), and where.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Click {
    at: f64,
    x: f64,
    y: f64,
}

impl Click {
    fn of(e: &MouseEvent) -> Click {
        let p = e.client_coordinates();
        Click {
            at: crate::host::now_ms(),
            x: p.x,
            y: p.y,
        }
    }

    /// Whether this one and `first` are a double-click.
    fn doubles(self, first: Click) -> bool {
        self.at - first.at < DOUBLE && (self.x - first.x).hypot(self.y - first.y) <= STILL
    }
}

pub fn use_hold_provider() -> Hold {
    use_context_provider(|| Hold {
        finger: CopyValue::new(None),
        presses: CopyValue::new(0),
        long: CopyValue::new(false),
        taken: CopyValue::new(false),
    })
}

/// This click opened a folder.
pub fn went(mut nav: Nav, e: &MouseEvent) {
    nav.went.set(Some(Click::of(e)));
}

/// The second click of a double-click whose first opened a folder: what is
/// under it now came there only since.
pub fn is_second(nav: Nav, e: &MouseEvent) -> bool {
    (nav.went.peek()).is_some_and(|first| Click::of(e).doubles(first))
}

impl Hold {
    /// The press is not one on the empty background.
    pub fn take(mut self) {
        self.taken.set(true);
    }

    fn was_taken(mut self) -> bool {
        let taken = *self.taken.peek();
        self.taken.set(false);
        taken
    }

    /// An item is pressed.
    pub fn down(mut self, nav: Nav, item: &Item, e: &PointerEvent) {
        self.take();
        self.long.set(false);
        self.finger.set(None);
        if e.pointer_type() == "mouse" {
            return;
        }
        let at = e.client_coordinates();
        let press = self.presses.peek().wrapping_add(1);
        self.presses.set(press);
        self.finger.set(Some((press, at.x, at.y)));
        let item = item.clone();
        spawn(async move {
            drive_dioxus::sleep(LONG_PRESS).await;
            let still = matches!(*self.finger.peek(), Some((n, _, _)) if n == press);
            if still {
                self.long.set(true);
                held(nav, &item);
            }
        });
    }

    pub fn moved(mut self, e: &PointerEvent) {
        let finger = *self.finger.peek();
        let Some((_, x, y)) = finger else { return };
        let at = e.client_coordinates();
        if (at.x - x).hypot(at.y - y) > STILL {
            self.finger.set(None);
        }
    }

    pub fn up(mut self) {
        self.finger.set(None);
    }

    /// Whether a finger, not a mouse, is what pressed last and long.
    pub fn by_finger(&self) -> bool {
        *self.long.peek() || self.finger.peek().is_some()
    }

    /// Whether the press that ended here has picked already; asked once.
    pub fn was_long(mut self) -> bool {
        let long = *self.long.peek();
        self.long.set(false);
        long
    }
}

// ── the rectangle ───────────────────────────────────────────────────────

/// Where a list's items are on its page, all of them, drawn or not.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tiles {
    /// The first row's top and the first column's left edge.
    pub top: f64,
    pub left: f64,
    /// One item's width, and from one row to the next.
    pub width: f64,
    pub pitch: f64,
    /// Between two rows and two columns.
    pub gap: f64,
    pub across: usize,
    pub len: usize,
    /// The page's right edge and the list's end: a rectangle stops there.
    pub right: f64,
    pub bottom: f64,
}

/// The rows and columns a rectangle touches.
#[derive(Clone, Debug, PartialEq)]
struct Span {
    rows: Range<usize>,
    columns: Range<usize>,
}

/// The steps, `pitch` apart with `gap` between them, that `from..to`
/// touches, at most `count` of them.
fn touched(from: f64, to: f64, pitch: f64, gap: f64, count: usize) -> Range<usize> {
    if pitch <= 0.0 || to <= 0.0 {
        return 0..0;
    }
    let end = ((to / pitch).ceil() as usize).min(count);
    let start = ((from + gap) / pitch).floor().max(0.0) as usize;
    start.min(end)..end
}

impl Tiles {
    fn span(&self, a: (f64, f64), b: (f64, f64)) -> Span {
        let (x0, x1) = (a.0.min(b.0) - self.left, a.0.max(b.0) - self.left);
        let (y0, y1) = (a.1.min(b.1) - self.top, a.1.max(b.1) - self.top);
        let rows = self.len.div_ceil(self.across.max(1));
        Span {
            rows: touched(y0, y1, self.pitch, self.gap, rows),
            columns: touched(x0, x1, self.width + self.gap, self.gap, self.across),
        }
    }

    /// The places in the list of a span's items.
    fn places(&self, span: &Span) -> impl Iterator<Item = usize> + use<> {
        let (across, len, columns) = (self.across, self.len, span.columns.clone());
        span.rows
            .clone()
            .flat_map(move |r| columns.clone().map(move |c| r * across + c))
            .filter(move |n| *n < len)
    }

    /// A point kept on the page.
    fn inside(&self, (x, y): (f64, f64)) -> (f64, f64) {
        (
            x.clamp(0.0, self.right.max(0.0)),
            y.clamp(0.0, self.bottom.max(0.0)),
        )
    }
}

/// How far the page rolls at a time while the pointer is `y` down a box
/// `height` high: only near its edges, faster past them.
pub fn roll(y: f64, height: f64) -> f64 {
    const EDGE: f64 = 32.0;
    if height <= 2.0 * EDGE {
        0.0
    } else if y < EDGE {
        -(EDGE - y).min(90.0) / 2.0
    } else if y > height - EDGE {
        (y - (height - EDGE)).min(90.0) / 2.0
    } else {
        0.0
    }
}

/// A rectangle being drawn.
#[derive(Clone, PartialEq)]
struct Drag {
    /// The page's box in the window: its corner.
    corner: (f64, f64),
    /// Where it began: on the page, and in the window.
    from: (f64, f64),
    began: (f64, f64),
    /// Where the pointer is in the window.
    at: (f64, f64),
    /// Past the few pixels that tell it from a press.
    live: bool,
    /// What it adds to (Shift, ⌘/Ctrl, the ticks out).
    base: Picked,
    span: Option<Span>,
}

impl Drag {
    /// Where the pointer is on the page, `top` scrolled away.
    fn to(&self, top: f64) -> (f64, f64) {
        (self.at.0 - self.corner.0, self.at.1 - self.corner.1 + top)
    }
}

/// The rectangle a list's empty background is drawn over with.
#[derive(Clone, Copy, PartialEq)]
pub struct Band {
    drag: Signal<Option<Drag>>,
}

pub fn use_band() -> Band {
    Band {
        drag: use_signal(|| None),
    }
}

impl Band {
    /// The list is pressed: beside its items, a rectangle may begin.
    pub fn down(self, nav: Nav, hold: Hold, e: &PointerEvent) {
        let main = e.trigger_button() == Some(MouseButton::Primary);
        if hold.was_taken() || !main || e.pointer_type() != "mouse" {
            return;
        }
        let (at, m) = (e.client_coordinates(), e.modifiers());
        let was = now(nav);
        let add = m.shift() || m.meta() || m.ctrl() || was.choosing;
        let base = if add { was } else { Picked::default() };
        let mut drag = self.drag;
        spawn(async move {
            let Some(corner) = nav.page.corner().await else {
                return;
            };
            drag.set(Some(Drag {
                corner,
                from: (at.x - corner.0, at.y - corner.1 + nav.page.top()),
                began: (at.x, at.y),
                at: (at.x, at.y),
                live: false,
                base,
                span: None,
            }));
        });
    }

    pub fn moved(self, nav: Nav, tiles: Tiles, e: &PointerEvent) {
        let mut drag = self.drag;
        let going = drag.peek().clone();
        let Some(mut d) = going else { return };
        // Let go outside the window.
        if e.held_buttons().is_empty() {
            self.up(nav);
            return;
        }
        let at = e.client_coordinates();
        d.at = (at.x, at.y);
        let starts = !d.live;
        if starts && (at.x - d.began.0).hypot(at.y - d.began.1) < 5.0 {
            return;
        }
        d.live = true;
        drag.set(Some(d));
        self.pick(nav, tiles);
        if starts {
            spawn(self.keep_rolling(nav, tiles));
        }
    }

    /// Pick what the rectangle touches now.
    fn pick(self, nav: Nav, tiles: Tiles) {
        let mut drag = self.drag;
        let going = drag.peek().clone();
        let Some(mut d) = going else { return };
        let span = tiles.span(d.from, tiles.inside(d.to(nav.page.top())));
        if d.span.as_ref() == Some(&span) {
            return;
        }
        let list = listed(nav);
        let picked = d.base.with(&list, tiles.places(&span));
        d.span = Some(span);
        drag.set(Some(d));
        put(nav, picked, &list);
    }

    /// While the pointer is at the page's top or bottom edge, the page
    /// goes along.
    async fn keep_rolling(self, nav: Nav, tiles: Tiles) {
        loop {
            drive_dioxus::sleep(24).await;
            let going = self.drag.peek().clone();
            let Some(d) = going else { return };
            let by = roll(d.at.1 - d.corner.1, nav.page.height());
            if by != 0.0 {
                nav.page.scroll_by(by).await;
                self.pick(nav, tiles);
            }
        }
    }

    /// Let go. A press on the background that drew nothing picks nothing.
    pub fn up(self, nav: Nav) {
        let mut drag = self.drag;
        let going = drag.peek().clone();
        let Some(d) = going else { return };
        drag.set(None);
        if !d.live && d.base == Picked::default() {
            clear(nav);
        }
    }
}

/// The rectangle as drawn, in a list whose top left `corner` is there on
/// its page. What lies over the window meanwhile hears the pointer wherever
/// it goes.
#[component]
pub fn BandBox(band: Band, tiles: Tiles, corner: (f64, f64)) -> Element {
    let nav = use_nav();
    let Some(d) = (band.drag)().filter(|d| d.live) else {
        return rsx! {};
    };
    let (a, b) = (
        tiles.inside(d.from),
        tiles.inside(d.to(nav.page.scrolled())),
    );
    let (x, y) = (a.0.min(b.0) - corner.0, a.1.min(b.1) - corner.1);
    let (w, h) = ((a.0 - b.0).abs(), (a.1 - b.1).abs());
    rsx! {
        div { class: "bandover" }
        div { class: "band", style: "left: {x}px; top: {y}px; width: {w}px; height: {h}px" }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::Src;

    fn items(n: usize) -> Vec<Item> {
        let kinds = drive_spine::kinds::Kinds::load(&loro::LoroDoc::new());
        (0..n)
            .map(|n| Item {
                name: format!("Take {n}.wav"),
                dir: false,
                size: 10,
                mtime: 0,
                kind: kinds.of_file("a.wav", false).clone(),
                src: Src::Doc {
                    id: n.to_string(),
                    peers: 0,
                },
                at: String::new(),
                online: true,
                copies: 1,
                kept: None,
                available: None,
            })
            .collect()
    }

    /// The names' numbers of what is picked, in the list's order.
    fn picked(p: &Picked, list: &[Item]) -> Vec<usize> {
        (0..list.len()).filter(|n| p.has(&list[*n].key())).collect()
    }

    #[test]
    fn a_double_click_opens_one_folder() {
        let first = Click {
            at: 1000.0,
            x: 50.0,
            y: 50.0,
        };
        assert!(
            Click {
                at: 1200.0,
                x: 51.0,
                y: 50.0
            }
            .doubles(first)
        );
        // Two clicks: later, or on something else.
        assert!(
            !Click {
                at: 1600.0,
                ..first
            }
            .doubles(first)
        );
        assert!(
            !Click {
                at: 1200.0,
                x: 50.0,
                y: 90.0
            }
            .doubles(first)
        );
    }

    #[test]
    fn a_reach_goes_from_the_anchor_either_way() {
        let list = items(10);
        let key = |n: usize| list[n].key();
        let one = Picked::one(key(4));
        let down = one.reaching(&list, &key(6), false);
        assert_eq!(picked(&down, &list), [4, 5, 6]);
        // Reaching again starts where the first one did.
        let up = down.reaching(&list, &key(2), false);
        assert_eq!(picked(&up, &list), [2, 3, 4]);
        assert!(up.leads(&key(2)));
        let more = one.toggled(&list, &key(8)).reaching(&list, &key(9), true);
        assert_eq!(picked(&more, &list), [4, 8, 9]);
        // Nothing picked before: that one alone.
        let first = Picked::default().reaching(&list, &key(3), false);
        assert_eq!(picked(&first, &list), [3]);
    }

    #[test]
    fn a_press_with_a_key_adds_one_and_takes_it_away() {
        let list = items(5);
        let key = |n: usize| list[n].key();
        let two = Picked::one(key(1)).toggled(&list, &key(3));
        assert_eq!(picked(&two, &list), [1, 3]);
        assert!(two.leads(&key(3)));
        let one = two.toggled(&list, &key(3));
        assert_eq!(picked(&one, &list), [1]);
        assert_eq!(one.lead, Some(key(1)), "another one leads");
        assert_eq!(one.toggled(&list, &key(1)).count(), 0);
    }

    #[test]
    fn many_hold_only_while_their_lead_is_selected() {
        let list = items(5);
        let key = |n: usize| list[n].key();
        let many = Picked::one(key(0)).all(&list);
        assert_eq!(many.count(), 5);
        assert_eq!(many.clone().or_selected(Some(key(0))).count(), 5);
        let moved = many.clone().or_selected(Some(key(1)));
        assert_eq!(picked(&moved, &list), [1]);
        assert_eq!(many.clone().or_selected(None).count(), 0);
        let ticked = Picked {
            choosing: true,
            ..many
        };
        assert_eq!(ticked.or_selected(None).count(), 5);
    }

    #[test]
    fn what_left_the_list_is_no_longer_picked() {
        let list = items(6);
        let many = Picked::one(list[5].key()).reaching(&list, &list[3].key(), false);
        assert!(many.still_in(&list).is_none());
        let left = many.still_in(&list[..5]).unwrap();
        assert_eq!(picked(&left, &list), [3, 4]);
        assert!(left.leads(&list[3].key()));
        let left = many.still_in(&list[4..]).unwrap();
        assert!(left.leads(&list[5].key()), "the lead left: another leads");
    }

    #[test]
    fn a_step_stays_in_the_list() {
        let list = items(10);
        let key = |n: usize| Some(list[n].key());
        assert_eq!(stepped(&list, None, 4, true), key(0));
        assert_eq!(stepped(&list, Some(&list[3].key()), 4, true), key(7));
        assert_eq!(stepped(&list, Some(&list[7].key()), 4, true), key(9));
        assert_eq!(stepped(&list, Some(&list[3].key()), 4, false), key(0));
        assert_eq!(stepped(&[], None, 1, true), None);
    }

    /// Four across, ten of them: 100 wide, 94 high, 6 between.
    fn tiles() -> Tiles {
        Tiles {
            top: 60.0,
            left: 14.0,
            width: 100.0,
            pitch: 100.0,
            gap: 6.0,
            across: 4,
            len: 10,
            right: 440.0,
            bottom: 400.0,
        }
    }

    fn within(a: (f64, f64), b: (f64, f64)) -> Vec<usize> {
        let t = tiles();
        t.places(&t.span(a, b)).collect()
    }

    #[test]
    fn a_rectangle_picks_what_it_touches() {
        assert_eq!(within((0.0, 0.0), (15.0, 61.0)), [0]);
        assert_eq!(within((0.0, 0.0), (440.0, 70.0)), [0, 1, 2, 3]);
        // Drawn upwards, over the last row, which is not full.
        assert_eq!(within((440.0, 399.0), (0.0, 200.0)), [4, 5, 6, 7, 8, 9]);
        assert_eq!(within((130.0, 170.0), (140.0, 180.0)), [5]);
    }

    #[test]
    fn a_rectangle_between_or_beside_them_picks_nothing() {
        assert!(within((114.5, 60.0), (119.0, 90.0)).is_empty());
        assert!(within((14.0, 154.5), (400.0, 159.0)).is_empty());
        assert!(within((0.0, 0.0), (440.0, 50.0)).is_empty());
        assert!(within((0.0, 380.0), (440.0, 400.0)).is_empty());
    }

    #[test]
    fn a_list_far_longer_than_the_screen_is_picked_by_numbers_alone() {
        let t = Tiles {
            top: 100.0,
            left: 0.0,
            width: 800.0,
            pitch: 40.0,
            gap: 0.0,
            across: 1,
            len: 10_000,
            right: 800.0,
            bottom: 400_100.0,
        };
        let span = t.span((5.0, 110.0), (6.0, 400_090.0));
        assert_eq!(t.places(&span).count(), 10_000);
    }

    #[test]
    fn the_page_rolls_only_at_its_edges() {
        assert_eq!(roll(400.0, 800.0), 0.0);
        assert!(roll(10.0, 800.0) < 0.0);
        assert!(roll(-300.0, 800.0) < roll(10.0, 800.0));
        assert!(roll(790.0, 800.0) > 0.0);
        assert_eq!(roll(5.0, 0.0), 0.0);
    }
}
