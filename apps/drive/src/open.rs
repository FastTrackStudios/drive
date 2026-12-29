//! Opening an app's document in its app: the one installed on this
//! computer, or its page on the node.

use drive_dioxus::env;
use drive_spine::kinds::Kind;

use crate::browser::safe_href;

/// Whether this is the app on a computer or a phone, not the page.
pub const NATIVE: bool = cfg!(not(target_arch = "wasm32"));

/// The links that open the document `id` of `org` in its app, the one to
/// try first first; none when its app names none, or none that is safe.
pub fn links(kind: &Kind, org: &str, id: &str) -> Vec<String> {
    let node = crate::host::origin();
    ways(kind, org, id, NATIVE.then_some(node.as_str()))
}

/// [`links`], natively with the node's address and in a browser without:
/// natively the installed app comes first, and a path on the node has to
/// name the node.
fn ways(kind: &Kind, org: &str, id: &str, node: Option<&str>) -> Vec<String> {
    let app = kind
        .native_link(org, id)
        .filter(|link| env::app_link(link).is_some());
    let page = kind.link(id).and_then(safe_href);
    let ways = match node {
        Some(node) => [app, page.map(|p| on_node(node, p))],
        None => [page, app],
    };
    ways.into_iter().flatten().collect()
}

/// A page's whole address: a path is on the node.
fn on_node(node: &str, page: String) -> String {
    if page.starts_with('/') {
        format!("{node}{page}")
    } else {
        page
    }
}

/// Open the first of a document's `links` that something here takes.
pub fn open(links: &[String]) {
    for link in links {
        if env::app_link(link).is_none() {
            env::go(link);
            return;
        }
        if env::open_app(link) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NODE: &str = "http://127.0.0.1:8096";

    fn dinner(open: &str, open_native: &str) -> Kind {
        Kind {
            doc_prefix: "meals:dinner:".into(),
            open: open.into(),
            open_native: open_native.into(),
            ..Kind::default()
        }
    }

    #[test]
    fn a_document_opens_in_the_app_here_first_and_in_a_browser_on_its_page() {
        let kind = dinner("/meals/dinner/{id}", "meals://open/{org}/{id}");
        let of = |node| ways(&kind, "home", "meals:dinner:one", node);
        assert_eq!(
            of(Some(NODE)),
            [
                "meals://open/home/one",
                "http://127.0.0.1:8096/meals/dinner/one"
            ]
        );
        assert_eq!(of(None), ["/meals/dinner/one", "meals://open/home/one"]);

        let elsewhere = dinner("https://meals.example/{id}", "");
        let on = ways(&elsewhere, "home", "meals:dinner:one", Some(NODE));
        assert_eq!(on, ["https://meals.example/one"]);
    }

    #[test]
    fn a_kind_opens_nothing_unsafe() {
        for bad in ["javascript:alert(1)", "file:///etc/passwd", "--help", ""] {
            let kind = dinner(bad, bad);
            for node in [Some(NODE), None] {
                let links = ways(&kind, "home", "meals:dinner:one", node);
                assert!(links.is_empty(), "{bad:?}: {links:?}");
            }
        }
        // A page is never opened by the native link.
        let page = dinner("", "https://a.example/{id}");
        assert!(ways(&page, "home", "meals:dinner:one", Some(NODE)).is_empty());
    }
}
