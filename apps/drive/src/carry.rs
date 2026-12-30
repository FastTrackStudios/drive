//! Files and folders of the Drive carried with the mouse into another of
//! its folders: one on the page, in the path, in a column, in the sidebar,
//! or open in the pane beside. The move itself is [`crate::move_to`]'s.
//!
//! Whatever could take them says so while the pointer passes over it
//! ([`Carry::over`], the innermost first); [`Carried`], round the whole
//! window, hears the same event last and settles what is lit.

use std::rc::Rc;

use app_shell::ui::Shell;
use dioxus::html::input_data::MouseButton;
use dioxus::prelude::*;
use drive_dioxus::Doc;
use drive_files::{adopt, tree, working};
use loro::TreeID;

use crate::browser::{Item, Src, icon};
use crate::common::counted;
use crate::items::PageBox;
use crate::move_to;
use crate::nav::{Nav, Place};
use crate::select::{self, roll};

/// How far the pointer goes before a press is no click any more.
const SLACK: f64 = 5.0;

/// What is pressed, and could be carried off.
#[derive(Clone)]
struct Pressed {
    shell: Shell,
    nav: Nav,
    item: Item,
    space: String,
    files: Doc,
    reg: Doc,
    at: (f64, f64),
}

/// What is carried.
#[derive(Clone)]
struct Load {
    from: Pressed,
    ids: Rc<Vec<TreeID>>,
    name: String,
    icon: String,
}

/// What the pointer is over, of what was asked.
#[derive(Clone, Debug, PartialEq)]
enum Spot {
    /// A folder of the Drive (`None`: the top).
    Folder(Option<TreeID>),
    /// A folder that is not the Drive's to fill.
    Closed,
}

impl Spot {
    fn of(place: &Place) -> Spot {
        match place {
            Place::Drive(None) => Spot::Folder(None),
            Place::Drive(Some(id)) => {
                tree::parse_id(id).map_or(Spot::Closed, |id| Spot::Folder(Some(id)))
            }
            _ => Spot::Closed,
        }
    }
}

#[derive(Clone, Copy)]
pub struct Carry {
    pressed: CopyValue<Option<Pressed>>,
    load: Signal<Option<Load>>,
    /// Where the pointer is in the window.
    at: Signal<(f64, f64)>,
    /// The folder that would take them.
    into: Signal<Option<Spot>>,
    /// What the event on its way out has passed, and what the last one did.
    spot: CopyValue<Option<Spot>>,
    last: CopyValue<Option<Spot>>,
    /// The page under the pointer, which rolls at its edges.
    page: CopyValue<Option<PageBox>>,
    /// The press that ends now went too far to be a click.
    carried: CopyValue<bool>,
}

pub fn use_carry_provider() -> Carry {
    use_context_provider(|| Carry {
        pressed: CopyValue::new(None),
        load: Signal::new(None),
        at: Signal::new((0.0, 0.0)),
        into: Signal::new(None),
        spot: CopyValue::new(None),
        last: CopyValue::new(None),
        page: CopyValue::new(None),
        carried: CopyValue::new(false),
    })
}

impl Carry {
    /// An item is pressed.
    pub fn down(
        mut self,
        shell: Shell,
        nav: Nav,
        item: &Item,
        space: &str,
        (files, reg): (&Doc, &Doc),
        e: &PointerEvent,
    ) {
        self.carried.set(false);
        self.pressed.set(None);
        let main = e.trigger_button() == Some(MouseButton::Primary);
        let ours = matches!(item.src, Src::Tree { .. }) && nav.within.peek().is_none();
        if !main || !ours || e.pointer_type() != "mouse" {
            return;
        }
        let at = e.client_coordinates();
        self.pressed.set(Some(Pressed {
            shell,
            nav,
            item: item.clone(),
            space: space.to_string(),
            files: files.clone(),
            reg: reg.clone(),
            at: (at.x, at.y),
        }));
    }

    /// The pointer moves over the folder `place`.
    pub fn over(mut self, space: &str, place: &Place) {
        let load = self.load.peek();
        let ours = load.as_ref().is_some_and(|l| l.from.space == space);
        if ours && self.spot.peek().is_none() {
            self.spot.set(Some(Spot::of(place)));
        }
    }

    /// The pointer moves over a page that can roll.
    pub fn over_page(mut self, page: PageBox) {
        if self.load.peek().is_some() {
            self.page.set(Some(page));
        }
    }

    /// Whether `place` is the folder that would take them (subscribes).
    pub fn lit(self, space: &str, place: &Place) -> bool {
        self.into.read().as_ref() == Some(&Spot::of(place))
            && (self.load.read().as_ref()).is_some_and(|l| l.from.space == space)
    }

    /// Whether the press that ended here was no click; asked once.
    pub fn was_carried(mut self) -> bool {
        let was = *self.carried.peek();
        self.carried.set(false);
        was
    }

    /// Let go of nothing: all stays where it is. Whether anything was
    /// carried.
    pub fn drop_it(mut self) -> bool {
        self.pressed.set(None);
        let was = self.load.peek().is_some();
        if was {
            self.load.set(None);
            self.into.set(None);
            self.last.set(None);
            self.page.set(None);
        }
        was
    }

    fn moved(mut self, e: &PointerEvent) {
        // Let go outside the window.
        if e.held_buttons().is_empty() {
            self.drop_it();
            return;
        }
        let at = e.client_coordinates();
        if self.load.peek().is_none() {
            let pressed = self.pressed.peek().clone();
            let Some(p) = pressed else { return };
            if (at.x - p.at.0).hypot(at.y - p.at.1) < SLACK {
                return;
            }
            self.pressed.set(None);
            // No click any more, even if it has to stay.
            self.carried.set(true);
            let Some(load) = lift(p) else { return };
            self.load.set(Some(load));
            spawn(self.keep_rolling());
        }
        self.at.set((at.x, at.y));
        let spot = self.spot.peek().clone();
        self.spot.set(None);
        if *self.last.peek() == spot {
            return;
        }
        let into = spot.clone().filter(|s| self.takes(s));
        self.last.set(spot);
        if *self.into.peek() != into {
            self.into.set(into);
        }
    }

    fn takes(self, spot: &Spot) -> bool {
        let load = self.load.peek();
        let (Some(l), Spot::Folder(to)) = (load.as_ref(), spot) else {
            return false;
        };
        let reg = l.from.reg.peek();
        let copies = working::working_copies(&reg);
        let kept = adopt::adoptions(&reg);
        move_to::takes(&l.from.files.peek(), &kept, &copies, &l.ids, *to)
    }

    /// Let go: into the folder that is lit, or nowhere.
    fn up(self) {
        let (load, into) = (self.load.peek().clone(), self.into.peek().clone());
        self.drop_it();
        if let (Some(l), Some(Spot::Folder(to))) = (load, into) {
            move_to::go(
                l.from.shell,
                l.from.nav,
                &l.from.files,
                &l.from.reg,
                &l.ids,
                to,
            );
        }
    }

    /// While the pointer is at the top or bottom edge of a page, the page
    /// goes along.
    async fn keep_rolling(self) {
        loop {
            drive_dioxus::sleep(24).await;
            if self.load.peek().is_none() {
                return;
            }
            let page = *self.page.peek();
            let Some(page) = page else { continue };
            let Some((left, top)) = page.corner().await else {
                continue;
            };
            let (x, y) = *self.at.peek();
            let (y, height) = (y - top, page.height());
            // Beside the page (the path, the sidebar) it stays.
            let by = roll(y, height);
            if by != 0.0 && x >= left && (0.0..=height).contains(&y) {
                page.scroll_by(by).await;
            }
        }
    }
}

/// What a press carries off: all that is picked if it is on one of them,
/// else that one. Nothing if any of it has to stay.
fn lift(from: Pressed) -> Option<Load> {
    let picked = select::now(from.nav);
    let items = if picked.has(&from.item.key()) {
        picked.items(&select::listed(from.nav))
    } else {
        vec![from.item.clone()]
    };
    let ids = crate::together::tree_ids(&items)?;
    let stays = {
        let (files, reg) = (from.files.peek(), from.reg.peek());
        tree::trashable(&files, &ids).len() < ids.len()
            || !move_to::movable(&files, &adopt::adoptions(&reg), &ids)
    };
    if stays {
        return None;
    }
    let name = match ids.len() {
        1 => from.item.name.clone(),
        n => counted(n, "item"),
    };
    Some(Load {
        icon: from.item.kind.icon.clone(),
        ids: Rc::new(ids),
        name,
        from,
    })
}

/// The window, and what is carried over it.
#[component]
pub fn Carried(children: Element) -> Element {
    let carry = use_context::<Carry>();
    let on = use_memo(move || carry.load.read().is_some());
    rsx! {
        div {
            class: if on() { "window carrying" } else { "window" },
            onpointermove: move |e: PointerEvent| carry.moved(&e),
            onpointerup: move |_| carry.up(),
            onpointercancel: move |_| {
                carry.drop_it();
            },
            {children}
            Hand {}
        }
    }
}

/// What is carried, at the pointer.
#[component]
fn Hand() -> Element {
    let carry = use_context::<Carry>();
    let load = carry.load.read();
    let Some(l) = load.as_ref() else {
        return rsx! {};
    };
    let (x, y) = (carry.at)();
    rsx! {
        div { class: "carried", style: "transform: translate({x + 12.0}px, {y + 10.0}px)",
            img { src: icon(&l.icon), alt: "", draggable: false }
            span { "{l.name}" }
        }
    }
}
