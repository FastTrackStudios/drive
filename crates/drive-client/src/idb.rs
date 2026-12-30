//! This browser's copy of each document, in IndexedDB (one database, `drive`,
//! or one per owner; one object store, `docs`: document id → snapshot bytes).
//! IndexedDB holds as much as the browser allows the site (gigabytes),
//! where `localStorage` stopped at a few megabytes.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use js_sys::Uint8Array;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use web_sys::{IdbDatabase, IdbRequest, IdbTransactionMode};

/// The database of a page that keeps one set of copies.
pub const DB: &str = "drive";
const STORE: &str = "docs";

thread_local! {
    static OPEN: RefCell<HashMap<String, IdbDatabase>> = RefCell::new(HashMap::new());
}

/// Wait for a request: its result, or `None` when it failed. Its handlers
/// live until it has answered, then are taken off it and dropped.
async fn done(r: &IdbRequest) -> Option<JsValue> {
    let (tx, rx) = futures_channel::oneshot::channel::<bool>();
    let tx = Rc::new(RefCell::new(Some(tx)));
    let answer = |ok: bool| {
        let tx = tx.clone();
        Closure::<dyn FnMut(web_sys::Event)>::new(move |_e: web_sys::Event| {
            if let Some(tx) = tx.borrow_mut().take() {
                let _ = tx.send(ok);
            }
        })
    };
    let ok = answer(true);
    let err = answer(false);
    r.set_onsuccess(Some(ok.as_ref().unchecked_ref()));
    r.set_onerror(Some(err.as_ref().unchecked_ref()));
    let succeeded = rx.await.unwrap_or(false);
    r.set_onsuccess(None);
    r.set_onerror(None);
    if succeeded { r.result().ok() } else { None }
}

async fn db(name: &str) -> Option<IdbDatabase> {
    if let Some(d) = OPEN.with(|o| o.borrow().get(name).cloned()) {
        return Some(d);
    }
    let factory = web_sys::window()?.indexed_db().ok()??;
    let open = factory.open_with_u32(name, 1).ok()?;
    let upgrade = Closure::<dyn FnMut(web_sys::Event)>::new(move |e: web_sys::Event| {
        let made = e
            .target()
            .and_then(|t| t.dyn_into::<IdbRequest>().ok())
            .and_then(|r| r.result().ok())
            .and_then(|r| r.dyn_into::<IdbDatabase>().ok());
        if let Some(d) = made
            && !d.object_store_names().contains(STORE)
        {
            let _ = d.create_object_store(STORE);
        }
    });
    open.set_onupgradeneeded(Some(upgrade.as_ref().unchecked_ref()));
    // An upgrade comes before success, so it is done with by then.
    let opened = done(&open).await;
    open.set_onupgradeneeded(None);
    drop(upgrade);
    let d: IdbDatabase = opened?.dyn_into().ok()?;
    OPEN.with(|o| o.borrow_mut().insert(name.to_string(), d.clone()));
    Some(d)
}

/// The documents of the database `name`, in a transaction of their own.
async fn docs(name: &str, mode: IdbTransactionMode) -> Result<web_sys::IdbObjectStore, String> {
    let d = db(name).await.ok_or("IndexedDB did not open")?;
    d.transaction_with_str_and_mode(STORE, mode)
        .and_then(|tx| tx.object_store(STORE))
        .map_err(|_| "IndexedDB did not start a transaction".into())
}

/// The copy of `id` in `store`; `None` only when there is none.
async fn copy(store: &web_sys::IdbObjectStore, id: &str) -> Result<Option<Vec<u8>>, String> {
    let asked = store
        .get(&JsValue::from_str(id))
        .map_err(|_| "IndexedDB refused to read")?;
    let found = done(&asked).await.ok_or("IndexedDB could not read")?;
    if found.is_undefined() {
        return Ok(None);
    }
    let bytes = found
        .dyn_into::<Uint8Array>()
        .map_err(|_| "the copy in IndexedDB is not one")?;
    Ok(Some(bytes.to_vec()))
}

async fn put(store: &web_sys::IdbObjectStore, id: &str, bytes: &[u8]) -> Result<(), String> {
    let asked = store
        .put_with_key(&Uint8Array::from(bytes), &JsValue::from_str(id))
        .map_err(|_| "IndexedDB refused the copy")?;
    done(&asked)
        .await
        .map(|_| ())
        .ok_or_else(|| "IndexedDB could not write the copy (is the browser's storage full?)".into())
}

/// The saved copy of a document; `None` only when there is none.
pub async fn load(name: &str, id: &str) -> Result<Option<Vec<u8>>, String> {
    copy(&docs(name, IdbTransactionMode::Readonly).await?, id).await
}

/// Save a document's copy: whether it was written (why not).
pub async fn save(name: &str, id: &str, bytes: &[u8]) -> Result<(), String> {
    put(&docs(name, IdbTransactionMode::Readwrite).await?, id, bytes).await
}

/// Write what `change` makes of a copy. Read and written in one transaction,
/// which waits for nothing but its own requests, so no other tab comes in
/// between.
pub async fn change(
    name: &str,
    id: &str,
    change: impl FnOnce(Option<Vec<u8>>) -> Result<Vec<u8>, String>,
) -> Result<(), String> {
    let store = docs(name, IdbTransactionMode::Readwrite).await?;
    let whole = change(copy(&store, id).await?)?;
    put(&store, id, &whole).await
}

/// The ids of the documents with a copy.
pub async fn list(name: &str) -> Result<Vec<String>, String> {
    let store = docs(name, IdbTransactionMode::Readonly).await?;
    let asked = store
        .get_all_keys()
        .map_err(|_| "IndexedDB refused to list the copies")?;
    let keys = done(&asked)
        .await
        .ok_or("IndexedDB could not list the copies")?;
    Ok(js_sys::Array::from(&keys)
        .iter()
        .filter_map(|key| key.as_string())
        .collect())
}

/// The names of this page's databases; `None` when the browser doesn't say.
pub async fn names() -> Option<Vec<String>> {
    let listed = async {
        let factory = web_sys::window()?.indexed_db().ok()??;
        let ask: js_sys::Function = js_sys::Reflect::get(&factory, &"databases".into())
            .ok()?
            .dyn_into()
            .ok()?;
        let promise: js_sys::Promise = ask.call0(&factory).ok()?.dyn_into().ok()?;
        wasm_bindgen_futures::JsFuture::from(promise).await.ok()
    };
    let names = js_sys::Array::from(&listed.await?)
        .iter()
        .filter_map(|database| {
            js_sys::Reflect::get(&database, &"name".into())
                .ok()?
                .as_string()
        })
        .collect();
    Some(names)
}
