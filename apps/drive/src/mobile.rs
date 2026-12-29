//! Drive on a phone, on app-shell's phone layout: the tab pill of Drive's
//! places, the round button (upload, a new folder, a new note: what the
//! page is about), the inspector as a bottom sheet, and Quick Look full
//! screen, swiped between files. Everything here is what a phone adds; the
//! desktop browser is `shell.rs` and `browser.rs`, the uploads `uploads.rs`.

use app_shell::gestures::{Detent, Swipe};
use app_shell::ui::{
    Destination, Icon, MenuItem, PrimaryAction, Sheet, SheetSpec, Shell, Swipeable, ToastSpec,
    icons, use_shell,
};
use dioxus::prelude::*;
use drive_dioxus::{DriveCtx, use_doc, use_drive};
use drive_files::{files_doc, space_doc, tree};
use drive_spine as spine;
use drive_spine::tags::{self, NewTag};

use crate::browser::{Inspector, project_icon};
use crate::nav::{At, InTab, Nav, Navs, Place};
use crate::uploads::{UPLOAD, UploadField, UploadSheet, folder_for_new, go_to, in_app, use_within};

/// A tab's navigation is the same as another's when it is the same tab's
/// (what a component given one compares).
impl PartialEq for Nav {
    fn eq(&self, other: &Self) -> bool {
        self.pane == other.pane
    }
}

/// A phone's look: the inspector in its sheet, Quick Look full screen,
/// the uploads' accessory, the naming and projects sheets.
pub const STYLE: Asset = asset!("/assets/mobile.css");

// The uploads are crate::uploads; the browser and the window know them here.
#[allow(unused_imports)]
pub use crate::uploads::{
    UploadAccessory, UploadState, upload_files, uploads_showing, use_uploads, use_uploads_provider,
};

// ── the pill and the round button ───────────────────────────────────────

/// Drive's primary places on a phone.
///
/// Drive (the space's own files), Search (the Overview, where a query
/// looks through everything), Tags, Projects. The rest (computers,
/// kinds, apps, the spine) is in the drawer.
pub fn destinations() -> Vec<Destination> {
    vec![
        Destination::new("drive", "Drive", icons::FOLDER),
        Destination::new("search", "Search", icons::SEARCH),
        Destination::new("tags", "Tags", icons::TAG),
        Destination::new("projects", "Projects", icons::LAYERS),
    ]
}

/// Which destination a place belongs to.
pub fn destination_of(p: &Place) -> Option<String> {
    let d = match p {
        Place::Drive(_)
        | Place::Adopted(_)
        | Place::Location { .. }
        | Place::Volume { .. }
        | Place::Kind(_)
        | Place::App(_) => "drive",
        Place::Overview | Place::AllOrgs | Place::Everything => "search",
        Place::Tags | Place::Tag(_) => "tags",
        Place::Project(_) => "projects",
        _ => return None,
    };
    Some(d.to_string())
}

/// Go to a destination; Projects opens the list of projects (Drive has no
/// place that lists them: the sidebar does).
pub fn go_destination(shell: Shell, nav: Nav, id: &str, projects: SheetSpec) {
    shell.close_overlays();
    match id {
        "drive" => nav.go_home(Place::Drive(None)),
        "search" => {
            nav.go_home(Place::Overview);
            focus_search();
        }
        "tags" => nav.go_home(Place::Tags),
        "projects" => {
            shell.open_sheet(projects);
        }
        _ => {}
    }
}

fn focus_search() {
    crate::host::eval(
        "(function(){var f=function(){var el=document.querySelector('.as-search input');if(el){el.focus();return true;}return false;};if(!f()){requestAnimationFrame(function(){if(!f()){setTimeout(f,50);}});}})()",
    );
}

/// Whether there is a file field to press (Blitz has none).
const PICKS_FILES: bool = cfg!(target_arch = "wasm32");

/// What the round button can make.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum New {
    Files,
    Note,
    Named(Naming),
}

/// What the round button makes at a place, the likeliest first: what the
/// page is about, or (on one about nothing that is made) anything.
fn offers(place: &Place) -> &'static [New] {
    use New::{Files, Named, Note};
    match place {
        Place::Inbox => &[Named(Naming::Task)],
        Place::Calendar => &[Named(Naming::Event)],
        Place::Notes => &[Note],
        Place::Tags | Place::Tag(_) => &[Named(Naming::Tag)],
        Place::Project(_) => &[Named(Naming::Project), Files, Named(Naming::Folder)],
        Place::Drive(_) | Place::Adopted(_) | Place::Location { .. } | Place::Volume { .. } => {
            &[Files, Named(Naming::Folder), Named(Naming::Project)]
        }
        _ => &[
            Files,
            Named(Naming::Folder),
            Note,
            Named(Naming::Task),
            Named(Naming::Event),
            Named(Naming::Project),
        ],
    }
}

impl New {
    /// Its row in the menu. Files and folders go into the folder on show
    /// only `in_drive`: anywhere else the row says where they do go.
    fn label(self, in_drive: bool) -> &'static str {
        match self {
            New::Files if in_drive => "Upload files",
            New::Files => "Upload to Drive",
            New::Note => "New note",
            New::Named(what) => what.title(in_drive),
        }
    }

    fn icon(self) -> Icon {
        match self {
            New::Files => UPLOAD,
            New::Note => NOTE,
            New::Named(Naming::Folder) => FOLDER_PLUS,
            New::Named(Naming::Project) => icons::LAYERS,
            New::Named(Naming::Task) => TASK,
            New::Named(Naming::Event) => EVENT,
            New::Named(Naming::Tag) => icons::TAG,
        }
    }

    /// Make it, or ask for its name first.
    fn make(self, navs: Navs, mut naming: Signal<Option<Naming>>) {
        match self {
            // Synchronously, in the press, so the browser opens its picker.
            New::Files => {
                crate::host::eval("document.getElementById('drive-upload').click()");
            }
            New::Note => new_note(navs),
            New::Named(what) => naming.set(Some(what)),
        }
    }
}

const FOLDER_PLUS: Icon = Icon(&[
    "M12 10v6",
    "M9 13h6",
    "M20 20a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.9a2 2 0 0 1-1.69-.9L9.6 3.9A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2Z",
]);
const NOTE: Icon = Icon(&[
    "M21 9a2.4 2.4 0 0 0-.706-1.706l-3.588-3.588A2.4 2.4 0 0 0 15 3H5a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2z",
    "M15 3v5a1 1 0 0 0 1 1h5",
]);
const TASK: Icon = Icon(&[
    "M21 10.656V19a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h12.344",
    "m9 11 3 3L22 4",
]);
const EVENT: Icon = Icon(&[
    "M16 18h6",
    "M16 2v3",
    "M19 15v6",
    "M21 11.5V5a2 2 0 0 0-2-2H5a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h8.3",
    "M3 9h18",
    "M8 2v3",
]);

/// The round button: makes what the page is about, or asks which of a few
/// things (a menu: an action sheet on a phone).
pub fn new_action(
    shell_slot: CopyValue<Option<Shell>>,
    naming: Signal<Option<Naming>>,
) -> PrimaryAction {
    let navs = consume_context::<Navs>();
    PrimaryAction::new("New", icons::PLUS, move |()| {
        let Some(shell) = *shell_slot.peek() else {
            return;
        };
        let place = navs.active_now().place.peek().clone();
        let in_drive = matches!(place, Place::Drive(_));
        let made: Vec<New> = offers(&place)
            .iter()
            .copied()
            .filter(|new| *new != New::Files || PICKS_FILES)
            .collect();
        match made.as_slice() {
            [only] => only.make(navs, naming),
            several => shell.menu(
                0.0,
                0.0,
                several
                    .iter()
                    .map(|new| {
                        let new = *new;
                        MenuItem::call(
                            new.label(in_drive),
                            Callback::new(move |()| new.make(navs, naming)),
                        )
                        .icon(new.icon())
                    })
                    .collect(),
            ),
        }
    })
}

/// A note the round button made, for the Notes page to open.
pub static NEW_NOTE: GlobalSignal<Option<String>> = Signal::global(|| None);

/// A new note, open on the Notes page.
fn new_note(navs: Navs) {
    let ctx = consume_context::<DriveCtx>();
    let id = format!(
        "{}{}",
        crate::notes::NOTE_PREFIX,
        (crate::host::random() * 1e9) as u64
    );
    let full = ctx.qualify(&id);
    let doc = ctx.drive.open(&full);
    let _ = doc.get_text("title").insert(0, "Untitled");
    ctx.drive.commit(&full);
    *NEW_NOTE.write() = Some(id);
    navs.active_now().go_home(Place::Notes);
}

/// What the naming sheet makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Naming {
    Folder,
    Project,
    Task,
    Event,
    Tag,
}

impl Naming {
    /// A folder goes into the one on show only `in_drive`; from anywhere
    /// else to the Drive's top.
    fn title(self, in_drive: bool) -> &'static str {
        match self {
            Naming::Folder if in_drive => "New folder",
            Naming::Folder => "New folder in Drive",
            Naming::Project => "New project",
            Naming::Task => "New task",
            Naming::Event => "New event",
            Naming::Tag => "New tag",
        }
    }
}

/// A sheet asking for a name (and an event's day), then making the thing.
#[component]
pub fn NamingSheet(naming: Signal<Option<Naming>>) -> Element {
    let nav = use_context::<Navs>().active();
    let in_drive = matches!(&*nav.place.read(), Place::Drive(_));
    let what = naming();
    // The title stays while the sheet closes.
    let mut last = use_hook(|| CopyValue::new(Naming::Folder));
    if let Some(what) = what {
        last.set(what);
    }
    let render = use_callback(move |()| {
        let what = *last.peek();
        rsx! { NameForm { naming, what } }
    });
    rsx! {
        Sheet {
            open: what.is_some(),
            title: last.peek().title(in_drive),
            detent: Detent::Fit,
            detents: vec![Detent::Fit],
            render,
            on_close: move |()| naming.set(None),
        }
    }
}

#[component]
fn NameForm(naming: Signal<Option<Naming>>, what: Naming) -> Element {
    let navs = use_context::<Navs>();
    let shell = use_shell();
    let ctx = use_drive();
    let within = use_within(navs);
    let files = use_doc(files_doc(within.as_deref().unwrap_or(&ctx.org)));
    let reg = use_doc(space_doc(&ctx.org));
    let tag_doc = use_doc(tags::tags_doc(&ctx.org));
    let spine_doc = use_doc(spine::SPINE);
    let mut name = use_signal(String::new);
    let mut date = use_signal(today);
    let mut time = use_signal(String::new);
    let make = use_callback(move |()| {
        let n = name.peek().trim().to_string();
        if n.is_empty() {
            return;
        }
        let nav = navs.active_now();
        let me = ctx.me.peek().name.clone();
        let home = |place: Place| At {
            place,
            within: None,
        };
        // What to say, and where the thing is.
        let (said, at) = match what {
            Naming::Folder => {
                let id = files.edit(|d| tree::mkdir(d, folder_for_new(d, nav), &n).ok());
                let at = id.map(|id| At {
                    place: Place::Drive(Some(tree::id_string(id))),
                    within: within.clone(),
                });
                (format!("Made the folder {n}"), at)
            }
            Naming::Project => {
                let id = reg.edit(|d| drive_files::projects::add_project(d, &n, "Project").ok());
                if let Some(id) = &id {
                    nav.go_home(Place::Project(id.clone()));
                }
                let at = id.map(|id| home(Place::Project(id)));
                (format!("Made the project {n}"), at)
            }
            Naming::Task => {
                spine_doc.edit(|d| spine::add_task(d, &n, "drive", "", &me));
                (format!("Added {n}"), Some(home(Place::Inbox)))
            }
            Naming::Event => {
                let day = Some(date()).filter(|d| !d.is_empty());
                spine_doc.edit(|d| {
                    let event = spine::Event {
                        id: spine::new_id(d, "e"),
                        title: n.clone(),
                        app: "drive".into(),
                        date: day.unwrap_or_else(today),
                        time: spoken_time(&time()),
                        ..Default::default()
                    };
                    spine::put_event(d, &event);
                });
                (format!("Added {n}"), Some(home(Place::Calendar)))
            }
            Naming::Tag => {
                let by = if ctx.who.is_empty() { &me } else { &ctx.who };
                let new = NewTag {
                    name: &n,
                    ..NewTag::default()
                };
                let now = crate::host::now_ms() as i64;
                let id = tag_doc.edit(|d| tags::create(d, new, by, now).ok());
                let at = id.map(|id| home(Place::Tag(id)));
                (format!("Made the tag {n}"), at)
            }
        };
        if at.is_none() {
            // The name stays, to be tried again.
            shell.toast("That didn't work");
            return;
        }
        say_where(shell, navs, said, at);
        naming.set(None);
    });
    rsx! {
        div { class: "nameform",
            input {
                class: "nameinput",
                placeholder: "Name",
                "aria-label": "Name",
                value: "{name}",
                onmounted: move |e| async move {
                    let _ = e.data().set_focus(true).await;
                },
                oninput: move |e| name.set(e.value()),
                onkeydown: move |e: KeyboardEvent| {
                    if e.key().to_string() == "Enter" {
                        make.call(());
                    }
                },
            }
            if what == Naming::Event {
                div { class: "namewhen",
                    input {
                        class: "nameinput",
                        r#type: "date",
                        "aria-label": "Day",
                        value: "{date}",
                        oninput: move |e| date.set(e.value()),
                    }
                    input {
                        class: "nameinput",
                        r#type: "time",
                        "aria-label": "Time",
                        value: "{time}",
                        oninput: move |e| time.set(e.value()),
                    }
                }
            }
            button {
                class: "primary wide",
                disabled: name().trim().is_empty(),
                onclick: move |_| make.call(()),
                if matches!(what, Naming::Task | Naming::Event) { "Add" } else { "Make" }
            }
        }
    }
}

/// Today, as a date field has it (`2026-01-31`).
fn today() -> String {
    let (month, day, year) = crate::host::date_parts(crate::host::now_ms());
    format!("{year:04}-{:02}-{day:02}", month + 1)
}

/// A time field's `19:30` as the calendar keeps times (`7:30 PM`); left
/// empty, `all day`.
fn spoken_time(field: &str) -> String {
    let read = |field: &str| {
        let (hour, minute) = field.split_once(':')?;
        let (hour, minute): (u32, u32) = (hour.parse().ok()?, minute.get(..2)?.parse().ok()?);
        let half = if hour < 12 { "AM" } else { "PM" };
        let twelve = if hour % 12 == 0 { 12 } else { hour % 12 };
        Some(format!("{twelve}:{minute:02} {half}"))
    };
    read(field).unwrap_or_else(|| "all day".to_string())
}

/// The projects, as a sheet's rows (the Projects destination).
pub fn projects_sheet(space: String) -> SheetSpec {
    SheetSpec::new(move |()| rsx! { ProjectList { space: space.clone() } })
        .title("Projects")
        .detents(Detent::Medium, &[Detent::Medium, Detent::Large])
}

#[component]
fn ProjectList(space: String) -> Element {
    let navs = use_context::<Navs>();
    let shell = use_shell();
    let reg = use_doc(space_doc(&space));
    let projects = drive_files::projects::projects(&reg.loro());
    rsx! {
        div { class: "sheetlist",
            if projects.is_empty() {
                p { class: "hint", "No projects yet: the round button makes one." }
            }
            for p in projects {
                button {
                    key: "{p.id}",
                    class: "sheetrow",
                    onclick: {
                        let id = p.id.clone();
                        move |_| {
                            shell.close_top_sheet();
                            navs.active_now().go_home(Place::Project(id.clone()));
                        }
                    },
                    img { class: "sicon", src: crate::browser::icon(project_icon(&p.kind)), alt: "" }
                    span { "{p.name}" }
                }
            }
        }
    }
}

// ── the inspector, Quick Look ───────────────────────────────────────────

/// The inspector as a bottom sheet while a file is picked (a phone): the
/// tab's own, rendered at the shell's root with the tab's navigation.
#[component]
pub fn InspectorSheet(nav: Nav, space: String, open: bool) -> Element {
    let render = Callback::new(move |()| {
        rsx! {
            WithTab { nav,
                div { class: "insheet", Inspector { space: space.clone() } }
            }
        }
    });
    let mut selected = nav.selected;
    rsx! {
        Sheet {
            open,
            render,
            detent: Detent::Medium,
            detents: vec![Detent::Medium, Detent::Large],
            on_close: move |()| selected.set(None),
        }
    }
}

/// Gives what is under it the tab's navigation (a sheet renders at the
/// shell's root, outside the tab).
#[component]
pub fn WithTab(nav: Nav, children: Element) -> Element {
    use_context_provider(|| InTab(nav));
    rsx! { {children} }
}

/// Quick Look's header on a phone: swipe left for the next file, right for
/// the one before, down to close.
#[component]
pub fn QuickLookSwipe(nav: Nav, children: Element) -> Element {
    let mut nav = nav;
    rsx! {
        Swipeable {
            style: "flex: none; min-width: 0; display: flex;".to_string(),
            on_swipe: move |s: Swipe| match s {
                Swipe::Left => crate::browser::quick_look_step(nav, true),
                Swipe::Right => crate::browser::quick_look_step(nav, false),
                Swipe::Down => nav.preview.set(false),
                Swipe::Up => {}
            },
            {children}
        }
    }
}

/// `words` in a message, with a button to where it is when the person is
/// somewhere else.
fn say_where(shell: Shell, navs: Navs, words: String, at: Option<At>) {
    let Some(at) = at.filter(|at| navs.active_now().at() != *at) else {
        shell.toast(words);
        return;
    };
    in_app(move || {
        shell.show_toast(
            ToastSpec::new(words)
                .action("Open", move |()| go_to(navs.active_now(), at.clone()))
                .duration(std::time::Duration::from_secs(6)),
        );
    });
}

/// What lives inside the shell for the app above it: it hands the app the
/// window's [`Shell`] (the round button and the pill's callbacks are the
/// app's, given before the shell exists), and draws the naming sheet.
#[component]
pub fn MobileHost(shell_slot: CopyValue<Option<Shell>>, naming: Signal<Option<Naming>>) -> Element {
    let shell = use_shell();
    let mut slot = shell_slot;
    if slot.peek().is_none() {
        slot.set(Some(shell));
    }
    // A batch that is all through says so; what did not go stays in the
    // uploads' line.
    let navs = use_context::<Navs>();
    let uploads = use_uploads();
    let mut was_busy = use_hook(|| CopyValue::new(false));
    use_effect(move || {
        let s = uploads.0.read();
        let busy = s.busy();
        if *was_busy.peek() && !busy && !s.said.is_empty() && s.failed == 0 {
            say_where(shell, navs, s.said.clone(), uploads.went_to());
        }
        was_busy.set(busy);
    });
    rsx! {
        NamingSheet { naming }
        UploadField {}
        UploadSheet {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_place_lights_the_destination_it_belongs_to() {
        assert_eq!(
            destination_of(&Place::Drive(None)).as_deref(),
            Some("drive")
        );
        assert_eq!(
            destination_of(&Place::Kind("audio".into())).as_deref(),
            Some("drive")
        );
        assert_eq!(
            destination_of(&Place::Volume {
                device: "d".into(),
                root: "/".into(),
                path: String::new(),
            })
            .as_deref(),
            Some("drive")
        );
        assert_eq!(destination_of(&Place::Overview).as_deref(), Some("search"));
        assert_eq!(
            destination_of(&Place::Tag("t".into())).as_deref(),
            Some("tags")
        );
        assert_eq!(
            destination_of(&Place::Project("p".into())).as_deref(),
            Some("projects")
        );
        assert_eq!(
            destination_of(&Place::Inbox),
            None,
            "the drawer's places light none"
        );
        let ids: Vec<String> = destinations().into_iter().map(|d| d.id).collect();
        assert_eq!(ids, ["drive", "search", "tags", "projects"]);
    }

    #[test]
    fn the_round_button_makes_what_the_page_is_about() {
        for (place, one) in [
            (Place::Notes, New::Note),
            (Place::Inbox, New::Named(Naming::Task)),
            (Place::Calendar, New::Named(Naming::Event)),
            (Place::Tags, New::Named(Naming::Tag)),
        ] {
            assert_eq!(offers(&place), [one], "at once, with no menu");
        }
        assert_eq!(offers(&Place::Drive(None))[0], New::Files);
        // On a computer an upload goes elsewhere, and says so.
        let folder = Place::Location {
            loc: "l".into(),
            path: "Takes".into(),
        };
        assert_eq!(offers(&folder)[0].label(false), "Upload to Drive");
        assert_eq!(offers(&folder)[1].label(false), "New folder in Drive");
        assert_eq!(offers(&Place::Drive(None))[1].label(true), "New folder");
    }

    #[test]
    fn a_time_field_reads_as_people_say_it() {
        assert_eq!(spoken_time("19:30"), "7:30 PM");
        assert_eq!(spoken_time("00:05"), "12:05 AM");
        assert_eq!(spoken_time("12:00:00"), "12:00 PM");
        assert_eq!(spoken_time(""), "all day");
    }
}
