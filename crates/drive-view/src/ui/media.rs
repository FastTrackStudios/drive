//! Images, audio (with its waveform) and video: what the browser plays and
//! draws by itself, with a time readout and anchors.

use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use super::region::{Picked, Region, Scrub};
use super::{Src, element};
use crate::{Anchor, clock, peaks};

// ── images ──────────────────────────────────────────────────────────────

/// A picture's own size in pixels, once its element has loaded it.
fn natural_size(id: &str) -> Option<(u32, u32)> {
    let img = element::<web_sys::HtmlImageElement>(id)?;
    Some((img.natural_width(), img.natural_height()))
}

/// A thumbnail smaller than this is as big as its picture is.
const SMALL: u32 = 900;

/// A picture: its thumbnail (`poster`) at once, the picture itself over it
/// when it has come.
#[component]
pub fn ImageView(
    src: Src,
    compact: bool,
    on_anchor: Option<EventHandler<Anchor>>,
    poster: Option<String>,
) -> Element {
    let id = use_hook(super::fresh_id);
    let poster_id = use_hook(super::fresh_id);
    let url = use_playable(&src, None);
    let mut actual = use_signal(|| false);
    // Natively nothing says a picture has loaded: it is shown as it comes.
    let mut arrived = use_signal(|| cfg!(not(target_arch = "wasm32")));
    let mut small = use_signal(|| false);
    let mut dims = use_signal(|| None::<(u32, u32)>);
    let mut failed = use_signal(|| false);
    let img_id = id.clone();
    let pick = move |p: Picked| {
        let Some(h) = on_anchor else { return };
        let Some(img) = element::<web_sys::HtmlImageElement>(&img_id) else {
            return;
        };
        // CSS pixels → the image's own pixels.
        let k = img.natural_width() as f32 / (img.client_width().max(1) as f32);
        let r = p.rect.map(|v| (v * k).round());
        h.call(Anchor::Region {
            page: 0,
            rect: r,
            user: None,
            text: String::new(),
        });
    };
    let on_load = {
        let id = id.clone();
        move |_| {
            dims.set(natural_size(&id));
            arrived.set(true);
        }
    };
    let on_poster = {
        let id = poster_id.clone();
        move |_| small.set(natural_size(&id).is_some_and(|(w, h)| w.max(h) < SMALL))
    };
    let (url, trouble) = match &*url.read() {
        None => (None, None),
        Some(Err(e)) => (None, Some(e.clone())),
        Some(Ok(_)) if failed() => (None, Some("This picture can't be shown here.".to_string())),
        Some(Ok(u)) => (Some(u.clone()), None),
    };
    let whole = actual() && !compact;
    let class = if arrived() { "dv-img in" } else { "dv-img" };
    let coming = url.is_some() && !arrived();
    rsx! {
        if !compact {
            div { class: "dv-bar",
                button { class: if actual() { "dv-btn" } else { "dv-btn on" }, onclick: move |_| actual.set(false), "Fit" }
                button { class: if actual() { "dv-btn on" } else { "dv-btn" }, onclick: move |_| actual.set(true), "100%" }
                if let Some((w, h)) = dims() {
                    span { class: "dv-hint", "{w} × {h}" }
                }
                if coming {
                    span { class: "dv-hint dv-late", "Loading…" }
                }
            }
        }
        div { class: if whole { "dv-stage actual" } else { "dv-stage" },
            if !arrived() {
                if let Some(p) = poster {
                    img {
                        id: "{poster_id}",
                        class: if small() { "dv-poster small" } else { "dv-poster" },
                        src: "{p}",
                        alt: "",
                        draggable: false,
                        onload: on_poster,
                    }
                } else if coming && compact {
                    span { class: "dv-hint dv-late", "Loading…" }
                }
            }
            if let Some(url) = url {
                if on_anchor.is_some() && !compact {
                    Region { on_pick: pick,
                        img { id: "{id}", class: "{class}", src: "{url}", alt: "", draggable: false, onload: on_load, onerror: move |_| failed.set(true) }
                    }
                } else {
                    img { id: "{id}", class: "{class}", src: "{url}", alt: "", draggable: false, onload: on_load, onerror: move |_| failed.set(true) }
                }
            }
        }
        if let Some(why) = trouble {
            p { class: "dv-err", "{why}" }
        }
    }
}

// ── audio ───────────────────────────────────────────────────────────────

/// Files read whole for their waveform (bigger ones just play).
const WAVEFORM_MAX: u64 = 96 << 20;
const BUCKETS: usize = 600;
const WAVE_H: f32 = 80.0;

/// A sound's waveform.
enum Wave {
    /// Still asked for, or made.
    Coming,
    Drawn(Vec<(f32, f32)>),
    /// None to be had: the sound only plays.
    Without,
}

/// A sound's waveform, and its length in seconds when the peaks say it:
/// from the peaks made ahead of time, else (unless `light`) by reading the
/// whole file, when it is not too big for that.
async fn waveform(src: &Src, peaks: Option<&str>, light: bool) -> (Option<f64>, Wave) {
    if let Some(url) = peaks
        && let Some(p) = fetch_peaks(url, src.bearer.as_deref()).await
    {
        let seconds = (p.frames > 0 && p.sample_rate > 0).then(|| p.seconds());
        return (seconds, Wave::Drawn(p.columns(BUCKETS)));
    }
    if light || src.size == 0 || src.size > WAVEFORM_MAX {
        return (None, Wave::Without);
    }
    let made = match src.bytes().await {
        Ok(bytes) => decode_peaks(&bytes).await,
        Err(_) => None,
    };
    (None, made.map_or(Wave::Without, Wave::Drawn))
}

/// A waveform with how far it has played, and the stretch picked in it (its
/// left edge and its width): all in percent.
#[component]
fn WaveLine(path: String, head: f64, band: Option<(f64, f64)>) -> Element {
    rsx! {
        svg {
            view_box: "0 0 {BUCKETS} {WAVE_H}",
            preserve_aspect_ratio: "none",
            path { d: "{path}", stroke: "currentColor", stroke_width: "1" }
        }
        if let Some((left, width)) = band {
            div { class: "dv-band", style: "left:{left}%;width:{width}%" }
        }
        div { class: "dv-head", style: "left:{head}%" }
    }
}

/// A sound: its waveform, when there is one, over the one player. A press
/// on the waveform goes there.
#[component]
pub fn AudioView(
    src: Src,
    compact: bool,
    light: bool,
    on_anchor: Option<EventHandler<Anchor>>,
    peaks: Option<String>,
    player: Option<String>,
) -> Element {
    let id = use_hook(move || player.unwrap_or_else(super::fresh_id));
    let url = use_playable(&src, Some(READ_MAX));
    let mut wave = use_signal(|| Wave::Coming);
    let mut now = use_signal(|| 0.0f64);
    let mut length = use_signal(|| 0.0f64);
    let mut range = use_signal(|| None::<(f64, f64)>);
    let mut failed = use_signal(|| false);
    use_hook({
        let src = src.clone();
        move || {
            spawn(async move {
                let (seconds, drawn) = waveform(&src, peaks.as_deref(), light).await;
                if let Some(s) = seconds {
                    length.set(s);
                }
                wave.set(drawn);
            });
        }
    });
    let mut read_time = {
        let id = id.clone();
        move || {
            if let Some(a) = element::<web_sys::HtmlMediaElement>(&id) {
                now.set(a.current_time());
                let d = a.duration();
                if d.is_finite() {
                    length.set(d);
                }
            }
        }
    };
    let emit_time = {
        let id = id.clone();
        move |_| {
            let (Some(h), Some(a)) = (on_anchor, element::<web_sys::HtmlMediaElement>(&id)) else {
                return;
            };
            h.call(Anchor::Time {
                at: a.current_time(),
            });
        }
    };
    let mut go = {
        let id = id.clone();
        move |to: f64| {
            if let Some(m) = element::<web_sys::HtmlMediaElement>(&id) {
                m.set_current_time(to);
            }
            now.set(to);
        }
    };
    let mut scrub_to = go.clone();
    let scrub = move |along: f32| {
        let len = length();
        if len > 0.0 {
            scrub_to(f64::from(along) * len);
        }
    };
    let pick = move |p: Picked| {
        let len = length();
        if len <= 0.0 || p.width <= 0.0 {
            return;
        }
        let t = |x: f32| (x / p.width).clamp(0.0, 1.0) as f64 * len;
        let (a, b) = (t(p.rect[0]), t(p.rect[2]));
        go(a);
        if b - a < 0.05 {
            range.set(None);
            if let Some(h) = on_anchor {
                h.call(Anchor::Time { at: a });
            }
        } else {
            range.set(Some((a, b)));
            if let Some(h) = on_anchor {
                h.call(Anchor::TimeRange { start: a, end: b });
            }
        }
    };
    let (coming, path) = match &*wave.read() {
        Wave::Coming => (true, None),
        Wave::Drawn(p) => (false, Some(peaks::svg_path(p, BUCKETS as f32, WAVE_H))),
        Wave::Without => (false, None),
    };
    let (url, trouble) = match &*url.read() {
        None => (None, None),
        Some(Err(e)) => (None, Some(e.clone())),
        Some(Ok(_)) if failed() => (None, Some("This sound can't be played here.".to_string())),
        Some(Ok(u)) => (Some(u.clone()), None),
    };
    let len = length();
    let percent = move |t: f64| {
        if len > 0.0 {
            (t / len * 100.0).clamp(0.0, 100.0)
        } else {
            0.0
        }
    };
    let head = percent(now());
    let band = range().map(|(a, b)| (percent(a), percent(b - a)));
    let mut t1 = read_time.clone();
    rsx! {
        if let Some(path) = path {
            div { class: "dv-wave",
                if on_anchor.is_some() && !compact {
                    Region { on_pick: pick, band: true,
                        WaveLine { path, head, band }
                    }
                } else {
                    Scrub { on_seek: scrub,
                        WaveLine { path, head }
                    }
                }
            }
        } else if coming {
            div { class: "dv-wave" }
        }
        if let Some(url) = url {
            audio {
                id: "{id}",
                class: "dv-audio",
                controls: true,
                preload: if light { "none" } else { "metadata" },
                src: "{url}",
                ontimeupdate: move |_| t1(),
                onloadedmetadata: move |_| read_time(),
                // Not on `seeked`: a click on the waveform seeks, and its own
                // anchor (a time or a range) is the one that counts.
                onpause: emit_time,
                onerror: move |_| failed.set(true),
            }
        }
        if let Some(why) = trouble {
            p { class: "dv-err", "{why}" }
        }
        // The player has its own clock: here only what is picked.
        if let Some((a, b)) = range() {
            span { class: "dv-hint dv-time", "{clock(a)} – {clock(b)}" }
        }
    }
}

/// A sound's peaks made ahead of time (a sidecar), if they can be had.
async fn fetch_peaks(url: &str, bearer: Option<&str>) -> Option<drive_sidecars::peaks::Peaks> {
    let mut req = gloo_net::http::Request::get(url);
    if let Some(b) = bearer {
        req = req.header("authorization", b);
    }
    let r = req.send().await.ok()?;
    if !r.ok() {
        return None;
    }
    drive_sidecars::peaks::Peaks::decode(&r.binary().await.ok()?).ok()
}

/// A `blob:` URL of these bytes.
fn object_url(bytes: &[u8]) -> Option<String> {
    let arr = js_sys::Array::new();
    arr.push(&js_sys::Uint8Array::from(bytes));
    let blob = web_sys::Blob::new_with_u8_array_sequence(&arr).ok()?;
    web_sys::Url::create_object_url_with_blob(&blob).ok()
}

/// Files read whole when their element cannot load them itself (it would
/// need the bearer): bigger ones, or ones of unknown size, are loaded from
/// their URL as they are.
const READ_MAX: u64 = 96 << 20;

/// The URL an `<img>`/`<audio>`/`<video>` loads `src` from: its own, unless
/// that would need the bearer an element cannot send ([`Src::plain_ok`]);
/// then its bytes, read with the bearer, as a `blob:` URL. `max` bounds
/// what is read (`None`: any size, as for an image).
async fn playable(src: &Src, max: Option<u64>) -> Result<String, String> {
    let fits = max.is_none_or(|m| src.size > 0 && src.size <= m);
    if src.plain_ok() || !fits {
        return Ok(src.url.clone());
    }
    let bytes = src.bytes().await?;
    Ok(object_url(&bytes).unwrap_or_else(|| src.url.clone()))
}

/// [`playable`] as a signal (`None` while it is read); a `blob:` URL is
/// let go of with the component.
fn use_playable(src: &Src, max: Option<u64>) -> Signal<Option<Result<String, String>>> {
    let mut url = use_signal(|| src.plain_ok().then(|| Ok(src.url.clone())));
    use_hook({
        let src = src.clone();
        move || {
            if url.peek().is_none() {
                spawn(async move { url.set(Some(playable(&src, max).await)) });
            }
        }
    });
    use_drop(move || {
        if let Ok(u) = url.try_peek()
            && let Some(Ok(u)) = &*u
            && u.starts_with("blob:")
        {
            let _ = web_sys::Url::revoke_object_url(u);
        }
    });
    url
}

/// The sound's peaks, decoded by the browser (every format it plays).
async fn decode_peaks(bytes: &[u8]) -> Option<Vec<(f32, f32)>> {
    let ctx = web_sys::AudioContext::new().ok()?;
    let buf = js_sys::Uint8Array::from(bytes).buffer();
    let decoded = match ctx.decode_audio_data(&buf) {
        Ok(p) => wasm_bindgen_futures::JsFuture::from(p).await,
        Err(e) => Err(e),
    };
    let _ = ctx.close();
    let audio: web_sys::AudioBuffer = decoded.ok()?.dyn_into().ok()?;
    let mut out: Option<Vec<(f32, f32)>> = None;
    for ch in 0..audio.number_of_channels().min(2) {
        let data = audio.get_channel_data(ch).ok()?;
        let p = peaks::peaks(&data, BUCKETS);
        out = Some(match out {
            Some(o) => peaks::merge(&o, &p),
            None => p,
        });
    }
    out
}

// ── video ───────────────────────────────────────────────────────────────

/// What of a video this browser can play.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Plays {
    Whole,
    /// Its sound only: it has no picture, or one this browser cannot read.
    Sound,
    Nothing,
}

#[component]
pub fn VideoView(
    src: Src,
    light: bool,
    on_anchor: Option<EventHandler<Anchor>>,
    poster: Option<String>,
    player: Option<String>,
) -> Element {
    let id = use_hook(move || player.unwrap_or_else(super::fresh_id));
    let url = use_playable(&src, Some(READ_MAX));
    let mut plays = use_signal(|| Plays::Whole);
    let look = {
        let id = id.clone();
        move |_| {
            let picture = element::<web_sys::HtmlVideoElement>(&id).map(|v| v.video_width());
            if picture == Some(0) {
                plays.set(Plays::Sound);
            }
        }
    };
    let emit_time = {
        let id = id.clone();
        move |_| {
            let (Some(h), Some(v)) = (on_anchor, element::<web_sys::HtmlMediaElement>(&id)) else {
                return;
            };
            h.call(Anchor::Time {
                at: v.current_time(),
            });
        }
    };
    let (url, trouble) = match &*url.read() {
        None => (None, None),
        Some(Err(e)) => (None, Some(e.clone())),
        Some(Ok(_)) if plays() == Plays::Nothing => {
            (None, Some("This video can't be played here.".to_string()))
        }
        Some(Ok(u)) => (Some(u.clone()), None),
    };
    let Some(url) = url else {
        return rsx! {
            div { class: "dv-stage",
                if let Some(p) = poster {
                    img { class: "dv-poster", src: "{p}", alt: "", draggable: false }
                }
            }
            match trouble {
                Some(why) => rsx! { p { class: "dv-err", "{why}" } },
                None => rsx! { p { class: "dv-wait dv-late", "Loading…" } },
            }
        };
    };
    rsx! {
        video {
            id: "{id}",
            class: "dv-video",
            controls: true,
            preload: if light { "none" } else { "metadata" },
            playsinline: true,
            poster: poster.unwrap_or_default(),
            src: "{url}",
            onloadedmetadata: look,
            onpause: emit_time.clone(),
            onseeked: emit_time,
            onerror: move |_| plays.set(Plays::Nothing),
        }
        if plays() == Plays::Sound {
            p { class: "dv-hint", "Only its sound can be played here." }
        }
    }
}
