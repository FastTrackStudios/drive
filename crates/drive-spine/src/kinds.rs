//! Kinds: what a file or a document is, so the Drive app can show it with
//! the right icon and open it in the right app, without knowing what is
//! inside.
//!
//! Drive knows the common kinds by file extension (audio, video, images,
//! DAW projects, sample instruments, …). Apps add their own in the spine
//! document's `kinds` map: Studio registers its song sessions (by document
//! id prefix, `studio:song:`) and Meals its meal plan. A kind an app
//! registers for an extension Drive already knows wins, so an app can
//! claim the files it opens.
//!
//! A Dioxus app names its kinds in `DriveProvider { kinds }`
//! (`drive_dioxus`), which registers them; anything else calls
//! [`register`] once it has the spine as the node holds it.

use std::sync::Arc;

use loro::{LoroDoc, LoroMap, LoroValue, ValueOrContainer};

/// A kind of file or document.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Kind {
    /// `audio`, `studio.song`.
    pub id: String,
    /// What people call it: `Audio`, `Song`.
    pub name: String,
    /// The broader kind it belongs to (`audio` for MIDI), or empty.
    pub parent: String,
    /// An icon of the Drive app's set (`Audio`, `Folder`, `Package`, …).
    pub icon: String,
    /// The app that opens it (`studio`), or empty.
    pub app: String,
    /// File extensions, lower case, without the dot.
    pub extensions: Vec<String>,
    /// For an app's documents: the id prefix (`studio:song:`).
    pub doc_prefix: String,
    /// Where it opens: a path on the node, `{id}` standing for the document
    /// id after the prefix (`/studio/song/{id}`).
    pub open: String,
    /// Where it opens in the app installed on this computer: a link of the
    /// app's own scheme, `{org}` standing for the document's org and `{id}`
    /// for what [`Kind::open`] has there (`meals://open/{org}/{id}`). Empty:
    /// the app has none.
    pub open_native: String,
    /// Keep files of this kind on the node too, so they can be had (and
    /// shared) while the computer that has them is off: charts, documents,
    /// lighting shows. Big media stays where it is.
    pub available: bool,
    /// The largest file kept available (bytes; 0: no limit).
    pub max_available: u64,
}

/// Files kept available by kind are at most this big unless the kind says.
pub const SMALL: u64 = 50 * 1024 * 1024;

impl Kind {
    fn builtin(id: &str, name: &str, parent: &str, icon: &str, exts: &str) -> Kind {
        Kind {
            id: id.into(),
            name: name.into(),
            parent: parent.into(),
            icon: icon.into(),
            extensions: exts.split_whitespace().map(str::to_string).collect(),
            ..Kind::default()
        }
    }

    fn kept_available(mut self) -> Kind {
        self.available = true;
        self.max_available = SMALL;
        self
    }

    /// Whether a file of this kind and size is kept on the node.
    pub fn keeps_available(&self, size: u64) -> bool {
        self.available && (self.max_available == 0 || size <= self.max_available)
    }

    /// The link that opens this document in its app, if it has one.
    pub fn link(&self, doc_id: &str) -> Option<String> {
        if self.open.is_empty() {
            return None;
        }
        Some(self.open.replace("{id}", self.rest_of(doc_id)))
    }

    /// The link that opens this document of `org` in the app installed
    /// here, if the app has one; the org and the id percent-encoded, so
    /// neither can change what the link says.
    pub fn native_link(&self, org: &str, doc_id: &str) -> Option<String> {
        if self.open_native.is_empty() {
            return None;
        }
        let link = self
            .open_native
            .replace("{org}", &percent(org))
            .replace("{id}", &percent(self.rest_of(doc_id)));
        Some(link)
    }

    /// A document's id after the kind's prefix.
    fn rest_of<'a>(&self, doc_id: &'a str) -> &'a str {
        doc_id.strip_prefix(&self.doc_prefix).unwrap_or(doc_id)
    }
}

/// `s` as one piece of a URL: every byte but letters, digits and `-._~`
/// percent-encoded.
fn percent(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The kinds Drive knows by itself.
pub fn builtins() -> Vec<Kind> {
    let k = Kind::builtin;
    vec![
        k("folder", "Folder", "", "Folder", ""),
        k(
            "audio",
            "Audio",
            "",
            "Audio",
            "wav wave mp3 flac aif aiff aifc m4a ogg opus caf w64 rf64 bwf wv ape alac",
        ),
        k("midi", "MIDI", "audio", "Audio", "mid midi"),
        k(
            "instrument",
            "Sample instrument",
            "",
            "Collection",
            "nki nkm nkb nkx nkc ncw nicnt exs sfz sf2 signalpack mse",
        ),
        k(
            "project",
            "Session",
            "",
            "Package",
            "rpp als ptx ptf logicx cpr npr song flp dawproject aaf omf bwproject",
        ),
        k(
            "preset",
            "Preset",
            "",
            "Widget",
            "fxp fxb vstpreset aupreset nksf nksfx nmsv adg adv",
        ),
        k("chart", "Chart", "", "Book", "kf musicxml mxl").kept_available(),
        k(
            "video",
            "Video",
            "",
            "Video",
            "mp4 mov m4v mkv webm avi mts",
        ),
        k(
            "image",
            "Image",
            "",
            "Image",
            "png jpg jpeg gif webp heic heif tif tiff bmp svg avif",
        ),
        k("pdf", "PDF", "document", "Document_pdf", "pdf").kept_available(),
        k(
            "document",
            "Document",
            "",
            "Document",
            "doc docx odt rtf pages",
        )
        .kept_available(),
        k(
            "sheet",
            "Spreadsheet",
            "document",
            "Document_xls",
            "xls xlsx ods csv tsv numbers",
        )
        .kept_available(),
        k(
            "text",
            "Text",
            "document",
            "Text_txt",
            "txt md markdown log",
        )
        .kept_available(),
        k(
            "code",
            "Code",
            "",
            "TextAlt",
            "rs ts tsx js jsx py json toml yaml yml styx html css sh nix c h cpp hpp swift kt go lua",
        ),
        k(
            "archive",
            "Archive",
            "",
            "Archive",
            "zip rar 7z tar gz tgz xz zst bz2 dmg iso",
        ),
        k(
            "app",
            "App",
            "",
            "Executable",
            "app exe msi pkg deb rpm appimage apk ipa",
        ),
        k("database", "Database", "", "Database", "db sqlite sqlite3"),
        k("font", "Font", "", "Scrapbook", "ttf otf woff woff2"),
        k("other", "File", "", "Undefined", ""),
        k("doc", "Document", "", "Scrapbook", ""),
    ]
}

fn kinds_map(doc: &LoroDoc) -> LoroMap {
    doc.get_map("kinds")
}

fn s(m: &LoroMap, k: &str) -> String {
    match m.get(k) {
        Some(ValueOrContainer::Value(LoroValue::String(v))) => v.to_string(),
        _ => String::new(),
    }
}

fn fields(k: &Kind) -> [(&'static str, String); 11] {
    [
        ("id", k.id.clone()),
        ("name", k.name.clone()),
        ("parent", k.parent.clone()),
        ("icon", k.icon.clone()),
        ("app", k.app.clone()),
        ("extensions", k.extensions.join(" ")),
        ("doc_prefix", k.doc_prefix.clone()),
        ("open", k.open.clone()),
        ("open_native", k.open_native.clone()),
        (
            "available",
            if k.available {
                "yes".into()
            } else {
                String::new()
            },
        ),
        ("max_available", k.max_available.to_string()),
    ]
}

/// Register (or update) an app's kind. Writes nothing when it is already
/// registered as given, so an app can call this every time it starts.
pub fn register(doc: &LoroDoc, kind: &Kind) -> loro::LoroResult<()> {
    if registered(doc).iter().any(|k| k == kind) {
        return Ok(());
    }
    let m = kinds_map(doc).ensure_mergeable_map(&kind.id)?;
    for (key, value) in fields(kind) {
        if s(&m, key) != value {
            m.insert(key, value)?;
        }
    }
    Ok(())
}

/// The kinds apps have registered.
pub fn registered(doc: &LoroDoc) -> Vec<Kind> {
    let map = kinds_map(doc);
    let mut out = Vec::new();
    map.for_each(|_, v| {
        if let ValueOrContainer::Container(c) = v
            && let Ok(m) = c.into_map()
        {
            out.push(Kind {
                id: s(&m, "id"),
                name: s(&m, "name"),
                parent: s(&m, "parent"),
                icon: s(&m, "icon"),
                app: s(&m, "app"),
                extensions: s(&m, "extensions")
                    .split_whitespace()
                    .map(str::to_string)
                    .collect(),
                doc_prefix: s(&m, "doc_prefix"),
                open: s(&m, "open"),
                open_native: s(&m, "open_native"),
                available: s(&m, "available") == "yes",
                max_available: s(&m, "max_available").parse().unwrap_or(0),
            });
        }
    });
    out.retain(|k| !k.id.is_empty());
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// Every kind, Drive's and the apps', ready to look things up. Each is
/// shared: a listing of thousands of files holds one copy of its kinds.
#[derive(Clone, Debug, PartialEq)]
pub struct Kinds {
    all: Vec<Arc<Kind>>,
}

impl Kinds {
    /// Drive's kinds and those registered in `spine`.
    pub fn load(spine: &LoroDoc) -> Kinds {
        Kinds::from(registered(spine))
    }

    /// Drive's kinds and the given app kinds (which win on a shared extension).
    pub fn from(apps: Vec<Kind>) -> Kinds {
        let mut all = apps;
        for b in builtins() {
            if !all.iter().any(|k| k.id == b.id) {
                all.push(b);
            }
        }
        Kinds {
            all: all.into_iter().map(Arc::new).collect(),
        }
    }

    pub fn all(&self) -> &[Arc<Kind>] {
        &self.all
    }

    pub fn get(&self, id: &str) -> &Arc<Kind> {
        self.all
            .iter()
            .find(|k| k.id == id)
            .unwrap_or_else(|| self.other())
    }

    fn other(&self) -> &Arc<Kind> {
        self.all
            .iter()
            .find(|k| k.id == "other")
            .expect("the built-in kinds include other")
    }

    /// A file's kind, by its name's extension (`dir`: a folder).
    pub fn of_file(&self, name: &str, dir: bool) -> &Arc<Kind> {
        if dir {
            // A bundle with a known extension (`Song.logicx`) is its kind.
            if let Some(k) = self.by_extension(name).filter(|k| k.id != "other") {
                return k;
            }
            return self.get("folder");
        }
        self.by_extension(name).unwrap_or_else(|| self.other())
    }

    fn by_extension(&self, name: &str) -> Option<&Arc<Kind>> {
        let (_, ext) = name.rsplit_once('.')?;
        let ext = ext.to_ascii_lowercase();
        self.all.iter().find(|k| k.extensions.contains(&ext))
    }

    /// An app document's kind, by its id's prefix (the longest that fits).
    pub fn of_doc(&self, id: &str) -> &Arc<Kind> {
        self.all
            .iter()
            .filter(|k| !k.doc_prefix.is_empty() && id.starts_with(&k.doc_prefix))
            .max_by_key(|k| k.doc_prefix.len())
            .unwrap_or_else(|| self.get("doc"))
    }

    /// A kind and every kind under it.
    pub fn family(&self, id: &str) -> Vec<&Arc<Kind>> {
        self.all
            .iter()
            .filter(|k| k.id == id || k.parent == id)
            .collect()
    }

    /// The ids of these kinds and of every kind under them.
    pub fn families(&self, ids: &[String]) -> Vec<String> {
        ids.iter()
            .flat_map(|id| self.family(id))
            .map(|k| k.id.clone())
            .collect()
    }

    /// The extensions of a kind and every kind under it.
    pub fn extensions_of(&self, id: &str) -> Vec<String> {
        self.family(id)
            .into_iter()
            .flat_map(|k| k.extensions.iter().cloned())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song() -> Kind {
        Kind {
            id: "studio.song".into(),
            name: "Song".into(),
            parent: "doc".into(),
            icon: "Audio".into(),
            app: "studio".into(),
            doc_prefix: "studio:song:".into(),
            open: "/studio/song/{id}".into(),
            open_native: "studio://open/{org}/{id}".into(),
            ..Kind::default()
        }
    }

    #[test]
    fn files_by_extension() {
        let k = Kinds::from(vec![]);
        assert_eq!(k.of_file("Kick In.WAV", false).id, "audio");
        assert_eq!(k.of_file("groove.mid", false).id, "midi");
        assert_eq!(k.of_file("Grand.nki", false).id, "instrument");
        assert_eq!(k.of_file("Song A.rpp", false).id, "project");
        assert_eq!(k.of_file("Song A.logicx", true).id, "project");
        assert_eq!(k.of_file("Stems", true).id, "folder");
        assert_eq!(k.of_file("README", false).id, "other");
        assert!(k.extensions_of("audio").contains(&"mid".to_string()));
        // Charts and documents are kept on the node; audio is not.
        assert!(k.of_file("Song A.kf", false).keeps_available(4_000));
        assert!(!k.of_file("Kick In.wav", false).keeps_available(4_000));
        assert!(!k.of_file("Huge.pdf", false).keeps_available(SMALL + 1));
    }

    #[test]
    fn apps_register_their_documents_once() {
        let doc = LoroDoc::new();
        register(&doc, &song()).unwrap();
        doc.commit();
        let v = doc.oplog_vv();
        register(&doc, &song()).unwrap();
        doc.commit();
        assert_eq!(doc.oplog_vv(), v, "registering again writes nothing");

        let k = Kinds::load(&doc);
        let s = k.of_doc("studio:song:amazing-grace");
        assert_eq!(s.id, "studio.song");
        assert_eq!(
            s.link("studio:song:amazing-grace").as_deref(),
            Some("/studio/song/amazing-grace")
        );
        assert_eq!(k.of_doc("meals:plan").id, "doc");
    }

    #[test]
    fn a_native_link_names_the_org_and_the_document_and_nothing_else() {
        let link = |org: &str, id: &str| song().native_link(org, id).unwrap();
        assert_eq!(
            link("home", "studio:song:a-song"),
            "studio://open/home/a-song"
        );
        // Whatever is in an id stays inside its own piece of the link.
        assert_eq!(
            link("home", "studio:song:a/../b?x=1#y {org} é"),
            "studio://open/home/a%2F..%2Fb%3Fx%3D1%23y%20%7Borg%7D%20%C3%A9"
        );
        assert_eq!(
            link("a{id}b", "studio:song:x"),
            "studio://open/a%7Bid%7Db/x"
        );
        let none = Kind {
            open_native: String::new(),
            ..song()
        };
        assert_eq!(none.native_link("home", "studio:song:x"), None);
    }

    #[test]
    fn a_kind_reads_back_as_registered_and_an_old_one_has_no_native_link() {
        let doc = LoroDoc::new();
        register(&doc, &song()).unwrap();
        assert_eq!(registered(&doc), [song()]);

        // As a build from before `open_native` registered it.
        let old = LoroDoc::new();
        let m = kinds_map(&old).ensure_mergeable_map("studio.song").unwrap();
        for (key, value) in fields(&song()) {
            if key != "open_native" {
                m.insert(key, value).unwrap();
            }
        }
        let read = registered(&old);
        assert_eq!(read[0].open_native, "");
        assert_eq!(read[0].native_link("home", "studio:song:x"), None);
        assert_eq!(read[0].open, song().open);
        // The newer build adds what is missing, and only once.
        register(&old, &song()).unwrap();
        assert_eq!(registered(&old), [song()]);
    }

    #[test]
    fn an_app_can_claim_an_extension() {
        let doc = LoroDoc::new();
        let chart = Kind {
            id: "studio.chart".into(),
            name: "Chart".into(),
            parent: "chart".into(),
            icon: "Book".into(),
            app: "studio".into(),
            extensions: vec!["kf".into()],
            available: true,
            ..Kind::default()
        };
        register(&doc, &chart).unwrap();
        assert_eq!(
            Kinds::load(&doc).of_file("Amazing Grace.kf", false).id,
            "studio.chart"
        );
    }
}
