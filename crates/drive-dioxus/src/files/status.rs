//! Two small pieces for next to an open file: where it is saved, and a
//! file on its way here. Inline styles, as in [`crate::ui`].

use dioxus::prelude::*;

use super::model;

/// Where the open file is saved.
#[derive(Clone, Debug, PartialEq)]
pub enum SaveState {
    /// On this computer, and not sent anywhere yet.
    Here,
    /// On its way to the Drive.
    Sending,
    /// On the Drive, and on this many computers.
    OnDrive { computers: usize },
    /// Sending it failed.
    NotSent { why: String },
    /// A computer that has to be on is not.
    Waiting { device: String },
}

impl SaveState {
    /// Its words, and the colour of its dot.
    fn says(&self) -> (&'static str, String) {
        const GOOD: &str = "#22c55e";
        const ON_ITS_WAY: &str = "#f0c24b";
        const BAD: &str = "#ef4444";
        match self {
            SaveState::Here => (GOOD, "Saved on this computer".into()),
            SaveState::Sending => (ON_ITS_WAY, "Sending to Drive…".into()),
            SaveState::OnDrive { computers: 0 } => (GOOD, "On Drive".into()),
            SaveState::OnDrive { computers: 1 } => (GOOD, "On Drive · 1 computer".into()),
            SaveState::OnDrive { computers } => (GOOD, format!("On Drive · {computers} computers")),
            SaveState::NotSent { why } => (BAD, format!("Not sent yet: {why}")),
            SaveState::Waiting { device } => (ON_ITS_WAY, format!("Waiting for {device}")),
        }
    }
}

/// Where the open file is saved, in one line.
#[component]
pub fn SaveStatus(state: SaveState) -> Element {
    let (colour, words) = state.says();
    rsx! {
        span {
            role: "status",
            title: "{words}",
            style: "display:inline-flex;align-items:center;gap:6px;min-width:0;max-width:100%;font:500 12px/1.3 system-ui,sans-serif;color:#a1a1aa;",
            span { style: "width:8px;height:8px;border-radius:4px;background:{colour};flex:none;" }
            span { style: "min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;",
                "{words}"
            }
        }
    }
}

/// A file on its way here: which, from where, how far it is, and a way to
/// stop it. As wide as the place it is put in.
#[component]
pub fn FetchProgress(
    #[props(into)] name: String,
    /// The computer it comes from, when one is known.
    #[props(default)]
    from: Option<String>,
    /// Bytes here so far.
    done: u64,
    /// Bytes in all.
    size: u64,
    /// Seconds left, when that can be told.
    #[props(default)]
    eta_s: Option<u64>,
    on_cancel: EventHandler<()>,
) -> Element {
    let (start, end) = model::halves(&name);
    let from = from.map(|device| format!(" from {device}"));
    let line = progress(done, size, eta_s);
    let percent = percent(done, size);
    rsx! {
        div { style: "display:flex;flex-direction:column;gap:7px;min-width:0;font:500 13px/1.3 system-ui,sans-serif;color:#a1a1aa;",
            div { style: "display:flex;align-items:center;gap:12px;min-width:0;",
                div {
                    title: "{name}",
                    style: "flex:1 1 0px;min-width:0;display:flex;white-space:pre;color:#f4f4f5;",
                    span { style: "flex:none;", "Getting " }
                    span { style: "flex:0 1 auto;min-width:0;overflow:hidden;text-overflow:ellipsis;",
                        "{start}"
                    }
                    if !end.is_empty() {
                        span { style: "flex:none;", "{end}" }
                    }
                    if let Some(from) = from {
                        span { style: "flex:none;max-width:45%;overflow:hidden;text-overflow:ellipsis;",
                            "{from}"
                        }
                    }
                }
                button {
                    style: "flex:none;border:0;border-radius:8px;min-height:32px;padding:0 12px;background:#1f1f23;color:#f4f4f5;font:inherit;font-weight:650;cursor:pointer;",
                    onclick: move |_| on_cancel.call(()),
                    "Cancel"
                }
            }
            div {
                role: "progressbar",
                "aria-label": "Getting {name}",
                "aria-valuemin": "0",
                "aria-valuemax": "100",
                "aria-valuenow": "{percent}",
                style: "height:4px;border-radius:2px;overflow:hidden;background:#2b2b31;",
                div { style: "height:100%;border-radius:2px;background:#2dd4bf;width:{percent}%;" }
            }
            div { style: "font-size:12px;font-variant-numeric:tabular-nums;", "{line}" }
        }
    }
}

/// "12 MB of 98 MB · 40 s left".
fn progress(done: u64, size: u64, eta_s: Option<u64>) -> String {
    let so_far = model::human(done);
    let far = if size == 0 {
        so_far
    } else {
        format!("{so_far} of {}", model::human(size))
    };
    match eta_s {
        Some(s) => format!("{far} · {} left", model::stretch(s)),
        None => far,
    }
}

fn percent(done: u64, size: u64) -> u64 {
    match size {
        0 => 0,
        size => (done as f64 / size as f64 * 100.0).min(100.0) as u64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn where_a_file_is_saved_in_words() {
        let says = |s: SaveState| s.says().1;
        assert_eq!(says(SaveState::OnDrive { computers: 0 }), "On Drive");
        assert_eq!(
            says(SaveState::OnDrive { computers: 1 }),
            "On Drive · 1 computer"
        );
        assert_eq!(
            says(SaveState::OnDrive { computers: 3 }),
            "On Drive · 3 computers"
        );
        let why = "the disk is full".to_string();
        assert_eq!(
            says(SaveState::NotSent { why }),
            "Not sent yet: the disk is full"
        );
    }

    #[test]
    fn how_far_a_file_is() {
        const MB: u64 = 1024 * 1024;
        assert_eq!(
            progress(12 * MB, 98 * MB, Some(40)),
            "12 MB of 98 MB · 40 s left"
        );
        assert_eq!(progress(12 * MB, 98 * MB, None), "12 MB of 98 MB");
        assert_eq!(progress(12 * MB, 0, None), "12 MB");
        assert_eq!(percent(49, 98), 50);
        assert_eq!(percent(5, 0), 0);
        assert_eq!(percent(200, 100), 100);
    }
}
