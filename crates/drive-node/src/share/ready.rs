//! `/s/{space}/{token}/ready?part=&path=`: makes a file of a share ready to
//! download, and says when it is. The computer that has the file hashes it
//! on the first ask, minutes for a big one: the page shows "Preparing…"
//! until then, and starts the download after, instead of leaving its
//! reader with a blank tab.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;

use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use tokio::sync::watch;

use super::{bring, media_of, resolve};
use crate::catalog::Catalog;

/// How long one request waits before it answers "not yet"; the page asks
/// again.
const WAIT: Duration = Duration::from_secs(3);

/// A file: its org, location and path.
type Which = (String, String, String);

type Outcome = Result<(), &'static str>;

/// The shared files being made ready now, each once however many ask.
#[derive(Default)]
pub struct Preparing(Mutex<HashMap<Which, watch::Receiver<Option<Outcome>>>>);

impl Preparing {
    /// How making a file ready went; `None`: it still goes on after `wait`.
    /// `work` makes it ready, and is dropped when that is under way.
    async fn ask(
        &self,
        which: Which,
        wait: Duration,
        work: impl Future<Output = Outcome> + Send + 'static,
    ) -> Option<Outcome> {
        let mut told = self.join(which.clone(), work);
        let done = async { told.wait_for(Option::is_some).await.map(|o| *o) };
        let outcome = tokio::time::timeout(wait, done).await.ok()?.ok().flatten();
        // Told: the next ask looks afresh (its computer may be off by then).
        self.0.lock().expect("preparing").remove(&which);
        outcome
    }

    fn join(
        &self,
        which: Which,
        work: impl Future<Output = Outcome> + Send + 'static,
    ) -> watch::Receiver<Option<Outcome>> {
        let mut under_way = self.0.lock().expect("preparing");
        if let Some(told) = under_way.get(&which) {
            return told.clone();
        }
        // The ones done that nobody came back for.
        under_way.retain(|_, told| told.borrow().is_none());
        let (tell, told) = watch::channel(None);
        let work = tokio::spawn(work);
        tokio::spawn(async move {
            let outcome = work.await.unwrap_or(Err("this file could not be read"));
            let _ = tell.send(Some(outcome));
        });
        under_way.insert(which, told.clone());
        told
    }
}

/// `200`: its download starts at once; `202`: not yet, ask again; `503`:
/// it cannot be had now, and why. Who may ask is who may have the file.
pub async fn ready(
    UrlPath((space_id, token)): UrlPath<(String, String)>,
    State(c): State<Catalog>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let r = match resolve(&c, &space_id, &token).await {
        Ok(r) => r,
        Err(s) => return s.into_response(),
    };
    let Some((part, f)) = r.find(
        q.get("part").map_or("", String::as_str),
        q.get("path").map_or("", String::as_str),
    ) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !r.share.download && media_of(&f.name).is_none() {
        return (StatusCode::FORBIDDEN, "downloads are off on this link").into_response();
    }
    let (part, f) = (part.clone(), f.clone());
    let which = (
        r.space_of(&part).to_string(),
        part.location.clone(),
        f.path.clone(),
    );
    let all = c.clone();
    let work = async move { bring(&all, &r, &part, &f).await.map(|_| ()) };
    let mut res = match c.rooms.preparing.ask(which, WAIT, work).await {
        Some(Ok(())) => StatusCode::OK.into_response(),
        Some(Err(why)) => (StatusCode::SERVICE_UNAVAILABLE, why).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    };
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

/// The page's script for files on a computer: a click waits, saying so in
/// the file's line, until its download starts at once; a player says so
/// until it has the start of its file.
pub(super) const READY_JS: &str = r#"
document.querySelectorAll('.line .state').forEach(tag=>{
  const li=tag.closest('li'),a=li.querySelector('a[data-ready]'),au=li.querySelector('audio,video');
  let slow,busy=false;
  const say=t=>{clearTimeout(slow);tag.textContent=t;tag.hidden=!t};
  const wait=()=>{clearTimeout(slow);slow=setTimeout(()=>say('Preparing…'),400)};
  if(a)a.onclick=async e=>{
    if(e.ctrlKey||e.metaKey||e.shiftKey||e.altKey)return;
    e.preventDefault();
    if(busy)return;
    busy=true;say('');wait();
    let st=0;
    try{do st=(await fetch(a.dataset.ready)).status;while(st===202)}catch{}
    busy=false;
    say(st===200?'':st===503?'computer off':'not available');
    if(st===200)location.href=a.href;
  };
  if(au){
    au.addEventListener('play',()=>{if(!au.readyState)wait()});
    au.addEventListener('loadedmetadata',()=>say(''));
    au.addEventListener('error',()=>say('not available'));
  }
});
"#;

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    async fn bad() -> Outcome {
        panic!("a bad file")
    }

    #[tokio::test]
    async fn a_file_is_made_ready_once_however_many_ask() {
        let p = Preparing::default();
        let which = || {
            (
                "home".to_string(),
                "disk".to_string(),
                "big.zip".to_string(),
            )
        };
        let began = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let work = |outcome: Outcome| {
            let (began, gate) = (began.clone(), gate.clone());
            async move {
                began.fetch_add(1, Ordering::SeqCst);
                let _ = gate.acquire().await;
                outcome
            }
        };
        let short = Duration::from_millis(50);
        assert_eq!(p.ask(which(), short, work(Ok(()))).await, None);
        assert_eq!(p.ask(which(), short, work(Ok(()))).await, None);
        assert_eq!(began.load(Ordering::SeqCst), 1);
        gate.add_permits(1);
        let long = Duration::from_secs(20);
        assert_eq!(p.ask(which(), long, work(Ok(()))).await, Some(Ok(())));
        assert_eq!(began.load(Ordering::SeqCst), 1);

        // Told once: the next ask looks again, and hears what is so now.
        assert_eq!(
            p.ask(which(), long, work(Err("off"))).await,
            Some(Err("off"))
        );
        assert_eq!(began.load(Ordering::SeqCst), 2);
        assert!(matches!(p.ask(which(), long, bad()).await, Some(Err(_))));
        assert!(p.0.lock().unwrap().is_empty());
    }
}
