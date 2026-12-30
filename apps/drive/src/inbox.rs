//! The inbox: one list of things to do, from every app, live for everyone.

use std::rc::Rc;

use app_shell::ui::{Icon, IconView, MenuItem, Shell, icons, use_shell};
use dioxus::prelude::*;
use drive_dioxus::{Doc, Presence, use_doc, use_drive};
use drive_spine::{self as spine, Task};

use crate::browser::{app_label, safe_href};
use crate::common::{number, undoable};
use crate::day::{NothingIn, TRASH, entered, menu_at, short};

const UP: Icon = Icon(&["m18 15-6-6-6 6"]);
const TO_TOP: Icon = Icon(&["m18 17-6-6-6 6", "M6 6h12"]);

/// How many tasks are drawn before "Show more" (done ones add up).
const PAGE: usize = 200;

/// Which tasks are on show.
#[derive(Clone, Copy, PartialEq)]
enum Show {
    Open,
    All,
    Done,
}

impl Show {
    const EACH: [Show; 3] = [Show::Open, Show::All, Show::Done];

    fn name(self) -> &'static str {
        match self {
            Show::Open => "Open",
            Show::All => "All",
            Show::Done => "Done",
        }
    }

    fn has(self, t: &Task) -> bool {
        match self {
            Show::Open => !t.done,
            Show::All => true,
            Show::Done => t.done,
        }
    }

    /// What it says when no task is in it.
    fn none(self) -> &'static str {
        match self {
            Show::Open => "Nothing to do",
            Show::All => "No tasks",
            Show::Done => "Nothing done yet",
        }
    }
}

/// How many places in the whole list a task moves to pass its neighbors on
/// show; the ones hidden between them are passed too. 0: it is there.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Steps {
    top: i32,
    up: i32,
    down: i32,
}

/// The steps of the `i`th task on show, `places` being where each of them
/// is in the whole list.
fn steps(places: &[usize], i: usize) -> Steps {
    let to = |j: Option<usize>| match (places.get(i), j.and_then(|j| places.get(j))) {
        (Some(here), Some(there)) => *there as i32 - *here as i32,
        _ => 0,
    };
    Steps {
        top: to(Some(0)),
        up: to(i.checked_sub(1)),
        down: to(Some(i + 1)),
    }
}

/// What a person does to a task.
#[derive(Clone)]
enum Act {
    Done(bool),
    Rename(String),
    /// Its title has the caret, or lost it (the others see it).
    Typing(bool),
    /// So many places down (up: negative).
    Move(i32),
    Delete,
    /// Everything else that can be done, in a menu at this point.
    More(f64, f64),
}

/// A task in the list, and the list it is in.
#[derive(Clone)]
struct Row {
    doc: Doc,
    shell: Shell,
    task: Task,
    steps: Steps,
    /// Whether it goes from the list on show once it is done (or not).
    leaves: bool,
}

impl Row {
    fn act(&self, act: Act) {
        let id = &self.task.id;
        match act {
            Act::Done(on) => self.finish(on),
            Act::Rename(title) => self.doc.edit(|d| spine::rename_task(d, id, &title)),
            Act::Typing(true) => self.doc.set_presence(&serde_json::json!({ "focus": id })),
            Act::Typing(false) => self.doc.set_presence(&serde_json::json!({})),
            Act::Move(by) => self.doc.edit(|d| spine::move_task(d, id, by)),
            Act::Delete => self.delete(),
            Act::More(x, y) => self.shell.menu(x, y, self.menu()),
        }
    }

    fn finish(&self, on: bool) {
        let id = self.task.id.clone();
        self.doc.edit(|d| spine::set_done(d, &id, on));
        if self.leaves {
            let name = short(&self.task.title);
            let words = if on {
                format!("Done: {name}")
            } else {
                format!("Open again: {name}")
            };
            let doc = self.doc.clone();
            undoable(self.shell, words, move |()| {
                doc.edit(|d| spine::set_done(d, &id, !on));
            });
        }
    }

    fn delete(&self) {
        let taken = self.doc.edit(|d| {
            let found = spine::tasks(d)
                .into_iter()
                .enumerate()
                .find(|(_, t)| t.id == self.task.id);
            spine::remove_task(d, &self.task.id);
            found
        });
        let Some((at, task)) = taken else { return };
        let doc = self.doc.clone();
        undoable(
            self.shell,
            format!("Deleted: {}", short(&task.title)),
            move |()| doc.edit(|d| spine::put_back_task(d, at, &task)),
        );
    }

    fn menu(&self) -> Vec<MenuItem> {
        let row = |words: &str, icon: Icon, act: Act| {
            let me = self.clone();
            MenuItem::call(words, Callback::new(move |()| me.act(act.clone()))).icon(icon)
        };
        let Steps { top, up, down } = self.steps;
        let mut rows = Vec::new();
        if up != 0 && up != top {
            rows.push(row("Move to top", TO_TOP, Act::Move(top)));
        }
        if up != 0 {
            rows.push(row("Move up", UP, Act::Move(up)));
        }
        if down != 0 {
            rows.push(row("Move down", icons::CHEVRON_DOWN, Act::Move(down)));
        }
        if !rows.is_empty() {
            rows.push(MenuItem::separator());
        }
        rows.push(row("Delete", TRASH, Act::Delete).danger());
        rows
    }
}

#[component]
pub fn Inbox() -> Element {
    let doc = use_doc(spine::SPINE);
    let me = (use_drive().me)().name;
    let shell = use_shell();
    let mut draft = use_signal(String::new);
    let mut show = use_signal(|| Show::Open);
    let mut room = use_signal(|| PAGE);
    let tasks = spine::tasks(&doc.loro());
    let others = doc.others();
    let open = tasks.iter().filter(|t| !t.done).count();
    let answered = doc.synced() || !tasks.is_empty();
    let on_show = show();
    let (places, shown): (Vec<usize>, Vec<Task>) = tasks
        .into_iter()
        .enumerate()
        .filter(|(_, t)| on_show.has(t))
        .unzip();
    let mut add = {
        let (doc, me) = (doc.clone(), me.clone());
        move || {
            let title = draft().trim().to_string();
            if title.is_empty() {
                return;
            }
            doc.edit(|d| spine::add_task(d, &title, "drive", "", &me));
            draft.set(String::new());
            if on_show == Show::Done {
                show.set(Show::Open);
            }
        }
    };
    let mut add_too = add.clone();
    rsx! {
        section { class: "pane daypage",
            div { class: "panehead",
                h1 { "Inbox" }
                if open > 0 {
                    span { class: "count", "{number(open)}" }
                }
                div { class: "seg", role: "group", "aria-label": "Show",
                    for s in Show::EACH {
                        button {
                            key: "{s.name()}",
                            class: if on_show == s { "on" } else { "" },
                            "aria-pressed": on_show == s,
                            onclick: move |_| {
                                show.set(s);
                                room.set(PAGE);
                            },
                            "{s.name()}"
                        }
                    }
                }
            }
            div { class: "capture",
                input {
                    "aria-label": "New task",
                    placeholder: "New task",
                    "enterkeyhint": "done",
                    value: "{draft}",
                    oninput: move |e| draft.set(e.value()),
                    onkeydown: move |e: KeyboardEvent| {
                        if entered(&e) {
                            add_too();
                        }
                    },
                }
                button { class: "primary", onclick: move |_| add(), "Add" }
            }
            if shown.is_empty() {
                NothingIn { icon: "Document", words: on_show.none(), answered }
            } else {
                ul { class: "dayrows",
                    for (i , t) in shown.iter().take(room()).enumerate() {
                        {
                            let to = steps(&places, i);
                            let row = Row {
                                doc: doc.clone(),
                                shell,
                                task: t.clone(),
                                steps: to,
                                leaves: on_show != Show::All,
                            };
                            let here: Vec<Presence> = others
                                .iter()
                                .filter(|p| p.data.get("focus").and_then(|f| f.as_str()) == Some(t.id.as_str()))
                                .cloned()
                                .collect();
                            rsx! {
                                TaskRow {
                                    key: "{t.id}",
                                    task: t.clone(),
                                    steps: to,
                                    by: if t.by == me { String::new() } else { t.by.clone() },
                                    here,
                                    on_act: move |act: Act| row.act(act),
                                }
                            }
                        }
                    }
                }
                if shown.len() > room() {
                    div { class: "dayfoot",
                        button { class: "primary ghost", onclick: move |_| room += PAGE, "Show more" }
                    }
                }
            }
        }
    }
}

/// One task. Its title is a field all along, drawn over the same words cut
/// at two lines: a press puts the caret where it landed (and brings up a
/// phone's keyboard, which a field made after the press would not).
#[component]
fn TaskRow(
    task: Task,
    steps: Steps,
    by: String,
    here: Vec<Presence>,
    on_act: EventHandler<Act>,
) -> Element {
    let shell = use_shell();
    // The title as it is typed, from the first change on (until then it is
    // the task's, whoever changes that); saved when the caret leaves it.
    let mut draft = use_signal(|| None::<String>);
    let mut field = use_signal(|| None::<Rc<MountedData>>);
    let title = draft().unwrap_or_else(|| task.title.clone());
    let mut save = {
        let was = task.title.clone();
        move || {
            let typed = draft.peek().clone();
            let Some(typed) = typed else { return };
            draft.set(None);
            let typed = typed.trim();
            if !typed.is_empty() && typed != was {
                on_act.call(Act::Rename(typed.to_string()));
            }
        }
    };
    let mut save_too = save.clone();
    // Said also when nobody is: a style only left out stays as it was.
    let ring = here.first().map_or_else(
        || "none".to_string(),
        |p| format!("inset 3px 0 0 oklch(.62 .16 {})", p.hue),
    );
    let link = safe_href(task.link.clone()).map(crate::host::linked);
    let elsewhere = task.app != "drive" && !task.app.is_empty();
    rsx! {
        li { class: if task.done { "dayrow done" } else { "dayrow" }, style: "box-shadow: {ring};",
            label { class: "daytick",
                input {
                    r#type: "checkbox",
                    "aria-label": "Done",
                    checked: task.done,
                    onchange: move |e: FormEvent| on_act.call(Act::Done(e.checked())),
                }
            }
            div { class: "daymain",
                div { class: "tasktitle",
                    span { "aria-hidden": "true", "{title}\u{200b}" }
                    textarea {
                        "aria-label": "Task",
                        rows: "1",
                        "enterkeyhint": "done",
                        title: "{title}",
                        value: "{title}",
                        onmounted: move |e: MountedEvent| field.set(Some(e.data())),
                        onfocus: move |_| on_act.call(Act::Typing(true)),
                        oninput: move |e: FormEvent| draft.set(Some(e.value().replace(['\r', '\n'], " "))),
                        onblur: move |_| {
                            save();
                            on_act.call(Act::Typing(false));
                        },
                        onkeydown: move |e: KeyboardEvent| {
                            if entered(&e) {
                                e.prevent_default();
                                save_too();
                            } else if e.key() == Key::Named(NamedKey::Escape) {
                                draft.set(None);
                            } else {
                                return;
                            }
                            // Drawn natively, a field left this way does
                            // not say so.
                            on_act.call(Act::Typing(false));
                            let field = field.peek().clone();
                            spawn(async move {
                                if let Some(field) = field {
                                    let _ = field.set_focus(false).await;
                                }
                            });
                        },
                    }
                }
                if elsewhere || !by.is_empty() || !here.is_empty() {
                    div { class: "daymeta",
                        for p in here.iter() {
                            span { key: "{p.peer}", class: "editing", style: "--h:{p.hue}", "{p.name} is editing" }
                        }
                        if let Some(link) = link {
                            a { class: "dayopen", href: "{link}", "Open in {app_label(&task.app)}" }
                        } else if elsewhere {
                            span { "{app_label(&task.app)}" }
                        }
                        if !by.is_empty() {
                            span { class: "daywho", "{by}" }
                        }
                    }
                }
            }
            span { class: "daynudge",
                button {
                    title: "Move up",
                    disabled: steps.up == 0,
                    onclick: move |_| on_act.call(Act::Move(steps.up)),
                    IconView { icon: UP, size: 16.0 }
                }
                button {
                    title: "Move down",
                    disabled: steps.down == 0,
                    onclick: move |_| on_act.call(Act::Move(steps.down)),
                    IconView { icon: icons::CHEVRON_DOWN, size: 16.0 }
                }
            }
            button {
                class: "daymore",
                title: "More",
                onclick: move |e: MouseEvent| {
                    let (x, y) = menu_at(shell, &e, 5);
                    on_act.call(Act::More(x, y));
                },
                IconView { icon: icons::MORE, size: 18.0 }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_task_passes_the_hidden_ones_beside_it() {
        // On show: the 1st, 4th and 6th of a list, the rest done.
        let places = [0, 3, 5];
        let at = |i| steps(&places, i);
        assert_eq!(
            at(0),
            Steps {
                top: 0,
                up: 0,
                down: 3
            }
        );
        assert_eq!(
            at(1),
            Steps {
                top: -3,
                up: -3,
                down: 2
            }
        );
        assert_eq!(
            at(2),
            Steps {
                top: -5,
                up: -2,
                down: 0
            }
        );
    }

    #[test]
    fn each_list_has_its_tasks() {
        let task = |done| Task {
            id: "t".into(),
            title: "Order strings".into(),
            done,
            app: "drive".into(),
            link: String::new(),
            by: String::new(),
        };
        let has = |s: Show| (s.has(&task(false)), s.has(&task(true)));
        assert_eq!(has(Show::Open), (true, false));
        assert_eq!(has(Show::All), (true, true));
        assert_eq!(has(Show::Done), (false, true));
    }
}
