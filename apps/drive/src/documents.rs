//! The raw documents: everything the apps keep in this space, by app, and
//! who has it open now (shown with the switch for it in the sidebar).

use std::collections::HashMap;

use dioxus::prelude::*;
use drive_dioxus::env::decode_component;
use drive_dioxus::{DocInfo, use_doc, use_docs, use_drive};
use drive_files::{files_doc, projects, space, space_doc, tree};
use loro::LoroDoc;

use crate::browser::app_label;
use crate::common::{counted, human, number};
use crate::day::NothingIn;
use crate::nav::{Place, use_nav};
use crate::notes::is_note;

/// How many documents of an app are drawn before "Show all" (a space has
/// one for each thing somebody commented on).
const FEW: usize = 48;

/// What a document is called, and what it is or where it belongs.
#[derive(Clone, Debug, PartialEq)]
struct Named {
    name: String,
    what: String,
}

impl Named {
    fn new(name: impl Into<String>, what: impl Into<String>) -> Named {
        Named {
            name: name.into(),
            what: what.into(),
        }
    }
}

/// Where the names of what documents are about are looked up.
struct Names {
    files: LoroDoc,
    registry: LoroDoc,
    /// The pages' names in the tree, by the page's id.
    pages: HashMap<String, String>,
}

impl Names {
    /// What the document `id` (within its org) is called.
    fn of(&self, id: &str) -> Named {
        let (app, rest) = id.split_once(':').unwrap_or((id, ""));
        match app {
            "comments" => self.commented(rest),
            "drive" => self.own(rest),
            _ => foreign(app, rest),
        }
    }

    /// What a listed document is called: the title its app gave it, if any.
    fn listed(&self, d: &DocInfo) -> Named {
        let named = self.of(&d.id);
        match d.title.as_str() {
            "" => named,
            title => Named::new(title, named.what),
        }
    }

    /// The comments on something: named as the thing is.
    fn commented(&self, on: &str) -> Named {
        let (kind, id) = on.split_once(':').unwrap_or((on, ""));
        match kind {
            "loc" => {
                let (location, path) = id.split_once(':').unwrap_or((id, ""));
                let path = decode_component(path);
                let (folder, name) = path.rsplit_once('/').unwrap_or(("", path.as_str()));
                let root = space::locations(&self.registry)
                    .into_iter()
                    .find(|l| l.id == location)
                    .map_or_else(|| "A computer".to_string(), |l| l.name);
                let place = std::iter::once(root.as_str())
                    .chain(folder.split('/').filter(|p| !p.is_empty()))
                    .collect::<Vec<_>>()
                    .join(" › ");
                Named::new(name, place)
            }
            "file" => tree::parse_id(id)
                .and_then(|id| tree::entry(&self.files, id))
                .map_or_else(
                    || Named::new("A file", "No longer in Drive"),
                    |e| Named::new(e.name, "Drive"),
                ),
            "project" => projects::projects(&self.registry)
                .into_iter()
                .find(|p| p.id == id)
                .map_or_else(
                    || Named::new("A project", "No longer here"),
                    |p| Named::new(p.name, "Project"),
                ),
            "doc" => self.of(id),
            _ => Named::new("Comments", ""),
        }
    }

    /// Drive's own documents.
    fn own(&self, rest: &str) -> Named {
        let (kind, id) = rest.split_once(':').unwrap_or((rest, ""));
        match (kind, id) {
            ("files", _) => Named::new("Files and folders", "The Drive tree"),
            ("space", _) => Named::new("Computers and projects", ""),
            ("spine", _) => Named::new("Inbox and calendar", ""),
            ("links", _) => Named::new("Links between things", ""),
            ("tags", _) => Named::new("Tags", ""),
            ("rules", "journal") => Named::new("What the rules did", ""),
            ("rules", _) => Named::new("Rules", ""),
            ("page", id) => Named::new(self.pages.get(id).map_or("A page", String::as_str), "Page"),
            ("note", _) => Named::new("A note", "Notes"),
            _ => foreign("drive", rest),
        }
    }
}

/// Another app's document: the last part of its id is its name, the parts
/// before say what it is (`studio:set:spring_2027`).
fn foreign(app: &str, rest: &str) -> Named {
    let (what, name) = rest.rsplit_once(':').unwrap_or(("", rest));
    let words = |s: &str| decode_component(s).replace(['_', ':'], " ");
    let name = words(name);
    if name.trim().is_empty() {
        Named::new(app_label(app), "")
    } else {
        Named::new(name, app_label(&words(what)))
    }
}

/// Where a document opens in its app, for those that have a page for one.
fn link_for(id: &str) -> Option<String> {
    let mut parts = id.splitn(3, ':');
    match (parts.next(), parts.next(), parts.next()) {
        (Some("studio"), Some("set"), Some(set)) => Some(format!("/studio/set/{set}")),
        (Some("meals"), _, _) => Some("/meals/".into()),
        (Some("frame"), Some(rest), more) => Some(format!(
            "/frame/?doc={}",
            more.map_or(rest.to_string(), |m| format!("{rest}:{m}"))
        )),
        _ => None,
    }
}

fn app_of(id: &str) -> &str {
    id.split(':').next().unwrap_or("")
}

fn document_apps<'a>(ids: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
    let mut apps: Vec<_> = ids.into_iter().map(app_of).collect();
    apps.sort_unstable();
    apps.dedup();
    apps
}

/// Everything the node keeps, by app, with who is in it right now.
#[component]
pub fn Everything() -> Element {
    let ctx = use_drive();
    let docs = use_docs("");
    let files = use_doc(files_doc(&ctx.org));
    let registry = use_doc(space_doc(&ctx.org));
    let pages = {
        let files = files.clone();
        use_memo(move || {
            tree::files(&files.loro())
                .into_iter()
                .filter(|(_, e)| !e.page.is_empty())
                .map(|(_, e)| (e.page, e.name))
                .collect::<HashMap<String, String>>()
        })
    };
    let mut whole = use_signal(Vec::<String>::new);
    let list = docs();
    let answered = ctx.drive.is_listed(&ctx.qualify(""));
    let names = Names {
        files: files.loro(),
        registry: registry.loro(),
        pages: pages(),
    };
    rsx! {
        section { class: "pane daypage",
            div { class: "panehead",
                h1 { "Raw documents" }
                if !list.is_empty() {
                    span { class: "count", "{number(list.len())}" }
                }
            }
            if list.is_empty() {
                NothingIn { icon: "Database", words: "No documents", answered }
            }
            for app in document_apps(list.iter().map(|d| d.id.as_str())) {
                {
                    let its: Vec<_> = list.iter().filter(|d| app_of(&d.id) == app).collect();
                    let all = whole.read().iter().any(|a| a == app);
                    let count = its.len();
                    let room = if all { count } else { FEW };
                    let this = app.to_string();
                    rsx! {
                        div { key: "{app}", class: "daygroup",
                            h2 {
                                "{app_label(app)}"
                                span { "{number(count)}" }
                            }
                            div { class: "docs",
                                for d in its.iter().take(room) {
                                    DocCard {
                                        key: "{d.id}",
                                        id: d.id.clone(),
                                        named: names.listed(d),
                                        peers: d.peers,
                                        bytes: d.bytes,
                                    }
                                }
                            }
                            if count > room {
                                div { class: "dayfoot",
                                    button {
                                        class: "primary ghost",
                                        onclick: move |_| whole.write().push(this.clone()),
                                        "Show all {counted(count, \"document\")}"
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// One document: a link where its app has a page for it.
#[component]
fn DocCard(id: String, named: Named, peers: u32, bytes: u64) -> Element {
    let body = rsx! {
        b { "{named.name}" }
        if !named.what.is_empty() {
            span { class: "docwhat", "{named.what}" }
        }
        span { class: "docmeta",
            if peers > 0 {
                span { class: "live" }
                "{peers} here · "
            }
            if bytes > 0 { "{human(bytes)}" } else { "Empty" }
        }
    };
    let nav = use_nav();
    if is_note(&id) {
        let at = id.clone();
        return rsx! {
            button { class: "doc", title: "{id}", onclick: move |_| nav.go(Place::Note(at.clone())),
                {body}
            }
        };
    }
    match link_for(&id) {
        Some(link) => rsx! {
            a { class: "doc", href: "{link}", title: "{id}", {body} }
        },
        None => rsx! {
            div { class: "doc", title: "{id}", {body} }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names() -> Names {
        Names {
            files: LoroDoc::new(),
            registry: LoroDoc::new(),
            pages: HashMap::from([("1a2c".to_string(), "Stage plan.md".to_string())]),
        }
    }

    #[test]
    fn groups_are_unique_for_interleaved_documents() {
        assert_eq!(
            document_apps(["studio:set:one", "meals:recipe:two", "studio:set:three"]),
            ["meals", "studio"]
        );
    }

    #[test]
    fn a_document_is_called_what_it_is_about() {
        let n = names();
        assert_eq!(
            n.of("comments:loc:3f9a:Boats%2FMixes%2FRough 2.mp3"),
            Named::new("Rough 2.mp3", "A computer › Boats › Mixes")
        );
        assert_eq!(n.of("drive:page:1a2c"), Named::new("Stage plan.md", "Page"));
        assert_eq!(
            n.of("comments:doc:drive:page:1a2c"),
            Named::new("Stage plan.md", "Page")
        );
        assert_eq!(n.of("drive:page:ffff").name, "A page");
        assert_eq!(n.of("comments:project:79f5").name, "A project");
        assert_eq!(
            n.of("studio:set:spring_2027"),
            Named::new("spring 2027", "Set")
        );
        assert_eq!(n.of("meals"), Named::new("Meals", ""));
        // The title its app gave it goes before its id.
        let mut set = DocInfo {
            id: "studio:set:spring_2027".into(),
            ..DocInfo::default()
        };
        assert_eq!(n.listed(&set), Named::new("spring 2027", "Set"));
        set.title = "Spring tour".into();
        assert_eq!(n.listed(&set), Named::new("Spring tour", "Set"));
    }

    #[test]
    fn only_a_document_with_a_page_of_its_own_is_a_link() {
        assert_eq!(
            link_for("studio:set:one").as_deref(),
            Some("/studio/set/one")
        );
        assert_eq!(link_for("frame:a:b").as_deref(), Some("/frame/?doc=a:b"));
        assert_eq!(link_for("drive:files"), None);
        assert_eq!(link_for("comments:loc:a:b"), None);
    }
}
