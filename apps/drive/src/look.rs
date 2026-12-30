//! Opening a file: what a press on one does, the way to the next and the one
//! before, and what stands where a picture cannot (nothing shows this kind
//! of file, or its computer is off). The full view itself is
//! [`crate::browser::Preview`]; what draws a file is `drive_view`.

use app_shell::ui::{FormFactor, Icon, IconView, Shell};
use dioxus::prelude::*;
use drive_dioxus::{Doc, use_doc};
use drive_files::space;
use drive_spine::kinds::Kinds;
use drive_view::ViewKind;

use crate::browser::{
    Item, KindIcon, Src, cheap, copies_of, file_url, hit_item, icon, online, s, sidecar_url,
};
use crate::common::{human, number};
use crate::nav::{Nav, use_nav};

pub const INFO: Icon = Icon(&[
    "M21 12a9 9 0 1 1-18 0 9 9 0 0 1 18 0z",
    "M12 16v-4",
    "M12 8h.01",
]);
const DOWNLOAD: Icon = Icon(&[
    "M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4",
    "m7 10 5 5 5-5",
    "M12 15V3",
]);
const BEFORE: Icon = Icon(&["m15 18-6-6 6-6"]);
const AFTER: Icon = Icon(&["m9 18 6-6-6-6"]);

// ── what a press does ───────────────────────────────────────────────────

/// Whether it opens in the full view: every file does, shown or as what it
/// is; a document opens in its own app.
pub fn lookable(item: &Item) -> bool {
    !item.dir && !matches!(item.src, Src::Doc { .. })
}

/// What draws it (`None`: nothing here does).
pub fn view_kind(item: &Item) -> Option<ViewKind> {
    lookable(item)
        .then(|| ViewKind::pick(&item.kind.id, &item.kind.parent, &item.name))
        .flatten()
}

/// A press on a file: on a phone it opens, elsewhere it is picked and its
/// details stand beside the list.
pub fn press(mut nav: Nav, shell: Shell, item: Item) {
    let phone = shell.form() == FormFactor::Phone;
    let opens = lookable(&item);
    crate::select::pick_one(nav, &item);
    nav.preview.set(phone && opens);
    nav.info.set(phone && !opens);
}

/// Open a file over the page.
pub fn open(mut nav: Nav, item: Item) {
    if lookable(&item) {
        crate::select::pick_one(nav, &item);
        nav.info.set(false);
        nav.preview.set(true);
    }
}

/// Back to the page.
pub fn close(mut nav: Nav) {
    nav.preview.set(false);
    nav.info.set(false);
}

// ── the files beside it ─────────────────────────────────────────────────

/// A file among the files listed with it: which of them it is (from 1; 0:
/// none), how many they are, and the two next to it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Beside {
    pub at: usize,
    pub of: usize,
    before: Option<Item>,
    after: Option<Item>,
}

/// Where the file `key` stands in `items`, folders and documents left out.
pub fn beside(items: &[Item], key: &str) -> Beside {
    let files: Vec<&Item> = items.iter().filter(|i| lookable(i)).collect();
    let Some(n) = files.iter().position(|i| i.key() == key) else {
        return Beside::default();
    };
    Beside {
        at: n + 1,
        of: files.len(),
        before: n.checked_sub(1).map(|b| files[b].clone()),
        after: files.get(n + 1).map(|i| (*i).clone()),
    }
}

/// Brings the picked item into view in the list, once it is marked there.
const FOLLOW_JS: &str = r#"requestAnimationFrame(() => requestAnimationFrame(() =>
  document.querySelector('[data-active-tab="1"] :is(.cell.on, .row.on)')?.scrollIntoView({ block: 'nearest' })))"#;

/// Go on to the next file of the list, or back to the one before; at an end
/// it stays. The list goes along, so closing the file leaves the person at
/// the one they saw last.
pub fn step(mut nav: Nav, forward: bool) {
    let Some(key) = nav.selected.peek().as_ref().map(Item::key) else {
        return;
    };
    let items = nav.visible.read().clone();
    let found = beside(&items, &key);
    let to = if forward { found.after } else { found.before };
    if to.is_some() {
        nav.selected.set(to);
        crate::host::eval(FOLLOW_JS);
    }
}

/// The pictures the full view would ask for: a photo's thumbnail and itself
/// (when that is cheap), a video's still.
fn pictures(item: &Item, space: &str) -> Vec<String> {
    let kind = view_kind(item);
    if !matches!(kind, Some(ViewKind::Image | ViewKind::Video)) {
        return Vec::new();
    }
    let mut urls: Vec<String> = sidecar_url(item, space, drive_sidecars::Kind::Thumb1024)
        .into_iter()
        .collect();
    if kind == Some(ViewKind::Image) && cheap(item) {
        urls.extend(file_url(item, space));
    }
    urls
}

/// The pictures of the files next to the one on show.
pub fn next_pictures(beside: &Beside, space: &str) -> Vec<String> {
    [&beside.after, &beside.before]
        .into_iter()
        .flatten()
        .flat_map(|i| pictures(i, space))
        .collect()
}

/// Loads `URLS` a moment after the picture on show has begun to, and keeps
/// them until others are asked for.
const READY_JS: &str = "(() => {
  clearTimeout(window.__driveReadyLater);
  window.__driveReadyLater = setTimeout(() => {
    const had = window.__driveReady || {}, now = {};
    for (const u of URLS) now[u] = had[u] || Object.assign(new Image(), { src: u });
    window.__driveReady = now;
  }, 300);
})()";

/// Have these pictures at hand, so that going on to the next file waits for
/// nothing (in a page; natively each is read when it is shown).
pub fn use_ready(urls: Vec<String>) {
    use_effect(use_reactive!(|urls| {
        if !urls.is_empty() {
            let list = serde_json::to_string(&urls).unwrap_or_default();
            crate::host::eval(&READY_JS.replace("URLS", &list));
        }
    }));
}

/// To the file before, which of how many this is, to the next.
#[component]
pub fn Steps(nav: Nav, at: usize, of: usize) -> Element {
    rsx! {
        div { class: "fvsteps",
            button {
                class: "fvbtn",
                title: "Previous",
                "aria-label": "Previous",
                disabled: at <= 1,
                onclick: move |_| step(nav, false),
                IconView { icon: BEFORE, size: 20.0 }
            }
            span { "{number(at)} of {number(of)}" }
            button {
                class: "fvbtn",
                title: "Next",
                "aria-label": "Next",
                disabled: at >= of,
                onclick: move |_| step(nav, true),
                IconView { icon: AFTER, size: 20.0 }
            }
        }
    }
}

// ── on or off ───────────────────────────────────────────────────────────

/// The devices connected now; `None` while that is not known.
fn connected(reg: &Doc) -> Option<Vec<String>> {
    let up = online(reg);
    (reg.synced() || !up.is_empty()).then_some(up)
}

/// Whether `device` answers: by who is connected (`up`), or, while that is
/// not known, as the list `said`.
fn answers(up: Option<&[String]>, device: &str, said: bool) -> bool {
    up.map_or(said, |up| up.iter().any(|d| d == device))
}

/// The device behind a holder's id: itself, or the one that runs the storage.
pub fn runner(r: &loro::LoroDoc, holder: &str) -> String {
    space::storages(r)
        .into_iter()
        .find(|st| st.id == holder)
        .map_or_else(|| holder.to_string(), |st| st.device)
}

/// The item as it is now: its computer may have gone off, or come back,
/// since the list was read.
pub fn as_of_now(item: Item, reg: &Doc) -> Item {
    let r = reg.loro();
    let up = connected(reg);
    let up = up.as_deref();
    let online = match &item.src {
        Src::Index { location, .. } => space::locations(&r)
            .into_iter()
            .find(|l| l.id == *location)
            .map_or(item.online, |l| answers(up, &l.device, item.online)),
        Src::Browse { device, .. } => answers(up, device, item.online),
        Src::Tree { hash, .. } => {
            let holders = space::holders(&r, hash);
            // Nobody known to have it: asked for all the same.
            holders.is_empty()
                || holders
                    .iter()
                    .any(|(who, _)| who == "node" || answers(up, &runner(&r, who), item.online))
        }
        Src::Doc { .. } | Src::Logical { .. } => item.online,
    };
    Item { online, ..item }
}

/// The computer a file is on, and when it was last seen there (0: not
/// known).
#[derive(Clone, Debug, PartialEq)]
pub struct Keeper {
    pub name: String,
    pub seen: i64,
}

pub fn keeper(item: &Item, reg: &Doc) -> Keeper {
    let r = reg.loro();
    let device = match &item.src {
        Src::Index { location, .. } => space::locations(&r)
            .into_iter()
            .find(|l| l.id == *location)
            .map(|l| l.device),
        Src::Browse { device, .. } => Some(device.clone()),
        Src::Tree { hash, .. } => space::holders(&r, hash)
            .first()
            .map(|(who, _)| runner(&r, who)),
        Src::Doc { .. } | Src::Logical { .. } => None,
    }
    .unwrap_or_default();
    Keeper {
        name: space::devices(&r)
            .into_iter()
            .find(|d| d.id == device)
            .map(|d| d.name)
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "Its computer".to_string()),
        // A computer says every few minutes which disks it has.
        seen: space::volumes(&r)
            .iter()
            .filter(|v| v.device == device)
            .map(|v| v.seen)
            .max()
            .unwrap_or(0),
    }
}

/// `Mia's Laptop is off`, and when it was last on.
#[component]
pub fn IsOff(keeper: Keeper) -> Element {
    let when = match drive_dioxus::comments::ago(keeper.seen).as_str() {
        _ if keeper.seen <= 0 => None,
        "just now" => Some("Last on a moment ago".to_string()),
        ago => Some(format!("Last on {ago}")),
    };
    rsx! {
        span { class: "isoff",
            b { "{keeper.name} is off" }
            if let Some(when) = when {
                span { "{when}" }
            }
        }
    }
}

// ── in place of a picture ───────────────────────────────────────────────

/// `Image · 28.6 KB`; a folder's or a document's kind only.
pub fn what(item: &Item) -> String {
    if lookable(item) {
        format!("{} · {}", item.kind.name, human(item.size))
    } else {
        item.kind.name.clone()
    }
}

/// The file as a download, under its own name: a word with its sign, on a
/// phone's narrow header the sign alone (`.fvhead`).
#[cfg(not(any(feature = "mobile", feature = "native")))]
#[component]
pub fn Download(url: String, name: String, #[props(default = true)] quiet: bool) -> Element {
    rsx! {
        a {
            class: if quiet { "primary ghost download" } else { "primary download" },
            href: "{url}",
            download: "{name}",
            title: "Download",
            "aria-label": "Download",
            IconView { icon: DOWNLOAD, size: 18.0 }
            span { "Download" }
        }
    }
}

/// Fetch a file into the Downloads folder, and say how that went.
#[cfg(feature = "native")]
pub async fn downloaded(url: &str, name: &str) -> String {
    match drive_dioxus::auth::download(url, name).await {
        Ok(path) => {
            let kept = path.file_name().unwrap_or_default().to_string_lossy();
            format!("Downloaded {kept}")
        }
        Err(why) => format!("{name} was not downloaded: {why}"),
    }
}

/// The file into the Downloads folder: a link would open in the browser,
/// where nobody may be signed in.
#[cfg(feature = "native")]
#[component]
pub fn Download(url: String, name: String, #[props(default = true)] quiet: bool) -> Element {
    let shell = app_shell::ui::use_shell();
    let mut going = use_signal(|| false);
    rsx! {
        button {
            class: if quiet { "primary ghost download" } else { "primary download" },
            title: "Download",
            "aria-label": "Download",
            disabled: going(),
            onclick: move |_| {
                let (url, name) = (url.clone(), name.clone());
                going.set(true);
                // (To its end, also when the file is closed meanwhile.)
                drive_dioxus::auth::spawn_forever(async move {
                    shell.toast(downloaded(&url, &name).await);
                    let _ = going.try_write().map(|mut g| *g = false);
                });
            },
            IconView { icon: DOWNLOAD, size: 18.0 }
            span { if going() { "Downloading…" } else { "Download" } }
        }
    }
}

/// The file to the system's share sheet (Save to Files, AirDrop, another
/// app): a web view follows no link to the node, so it is fetched here.
#[cfg(feature = "mobile")]
#[component]
pub fn Download(url: String, name: String, #[props(default = true)] quiet: bool) -> Element {
    let mut said = use_signal(String::new);
    rsx! {
        button {
            class: if quiet { "primary ghost download" } else { "primary download" },
            onclick: move |_| {
                let (url, name) = (url.clone(), name.clone());
                said.set("Getting the file…".to_string());
                spawn(async move {
                    let shared = crate::host::share_file(&url, &name).await;
                    said.set(shared.err().unwrap_or_default());
                });
            },
            IconView { icon: DOWNLOAD, size: 18.0 }
            span { "Share" }
        }
        if !said().is_empty() {
            span { class: "fvstatus", "{said}" }
        }
    }
}

/// A file no viewer here draws: its thumbnail or its icon, what it is, and
/// the way to have it.
#[component]
pub fn AsItIs(space: String, item: Item, url: String) -> Element {
    rsx! {
        div { class: "fvcard",
            Portrait { space, item: item.clone() }
            Download { url, name: item.name.clone(), quiet: false }
        }
    }
}

/// Its picture, its name and what it is.
#[component]
fn Portrait(space: String, item: Item) -> Element {
    rsx! {
        KindIcon {
            icon: icon(&item.kind.icon),
            thumb: sidecar_url(&item, &space, drive_sidecars::Kind::Thumb1024),
            class: "fvpic",
        }
        h2 { "{item.name}" }
        span { class: "ikind", "{what(&item)}" }
    }
}

/// A file whose computer is off: which one and since when, and the same file
/// on a computer that is on, when there is one.
#[component]
pub fn Away(space: String, item: Item, reg: Doc) -> Element {
    let mut nav = use_nav();
    let spine_doc = use_doc(drive_spine::SPINE);
    let sampled = match &item.src {
        Src::Index { sampled, .. } => sampled.clone(),
        _ => String::new(),
    };
    let (org, size) = (space.clone(), item.size);
    let copies = use_resource(use_reactive!(|(org, sampled, size)| async move {
        if sampled.is_empty() {
            return None;
        }
        copies_of(&org, &sampled, size).await
    }));
    let up = connected(&reg);
    let other = copies()
        .flatten()
        .unwrap_or_default()
        .into_iter()
        .find(|c| answers(up.as_deref(), &s(c, "device"), c["online"] == true));
    let other = other.map(|c| {
        let kinds = Kinds::load(&spine_doc.loro());
        (s(&c, "device_name"), hit_item(&c, &kinds))
    });
    rsx! {
        div { class: "fvcard",
            Portrait { space, item: item.clone() }
            // On, but without its bytes yet: they are on their way.
            if !item.online {
                IsOff { keeper: keeper(&item, &reg) }
            }
            if let Some((computer, copy)) = other {
                button {
                    class: "primary",
                    onclick: move |_| nav.selected.set(Some(copy.clone())),
                    "Open the copy on {computer}"
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(name: &str, dir: bool) -> Item {
        let kinds = Kinds::load(&loro::LoroDoc::new());
        Item {
            name: name.into(),
            dir,
            size: 1,
            mtime: 0,
            kind: kinds.of_file(name, dir).clone(),
            src: Src::Index {
                location: "l1".into(),
                path: name.into(),
                sampled: String::new(),
            },
            at: String::new(),
            online: true,
            copies: 1,
            kept: None,
            available: None,
        }
    }

    #[test]
    fn going_on_skips_folders_and_stays_at_the_ends() {
        let items = [
            item("Artwork", true),
            item("a.jpg", false),
            item("b.zip", false),
            item("c.jpg", false),
        ];
        let first = beside(&items, &items[1].key());
        assert_eq!((first.at, first.of), (1, 3));
        assert_eq!(first.before, None, "a folder is not a file to go back to");
        assert_eq!(first.after.map(|i| i.name).as_deref(), Some("b.zip"));
        let last = beside(&items, &items[3].key());
        assert_eq!((last.at, last.of), (3, 3));
        assert_eq!(last.after, None);
        assert_eq!(last.before.map(|i| i.name).as_deref(), Some("b.zip"));
        // A file the list no longer has stands nowhere in it.
        assert_eq!(beside(&items, "gone"), Beside::default());
    }

    #[test]
    fn a_computer_is_on_when_it_is_connected() {
        let up = ["studio".to_string()];
        assert!(answers(Some(&up), "studio", false), "it came back");
        assert!(!answers(Some(&up), "laptop", true), "it went off since");
        assert!(!answers(Some(&[]), "laptop", true), "the only one went off");
        // Not known yet: what the list said stands.
        assert!(answers(None, "laptop", true) && !answers(None, "laptop", false));
    }
}
