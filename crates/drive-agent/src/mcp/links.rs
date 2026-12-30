//! The tools for links out (docs/links.md): `share_link` makes one, `links`
//! lists them. Taking one back stays a person's: the app, or `drive share
//! rm TOKEN`.

use serde_json::{Value, json};

use super::ctx::{Ctx, page};
use crate::shares::{self, Links, Refused, Until, Wanted};

/// A link as an agent reads it. Its token and address are left out:
/// whoever has them has what it offers.
fn shown(link: &Value) -> Value {
    let came = &link["activity"];
    json!({
        "title": link["title"],
        "for": link["to"],
        "state": link["state"],
        "scope": link["scope"],
        "by": link["by"],
        "made": link["created"],
        "expires": link["expires"],
        "password": link["locked"],
        "limit": link["limit"],
        "download": link["download"],
        "comments": link["comments"],
        "approve": link["approve"],
        "opens": came["opens"],
        "last_open": came["last_open"],
        "downloads": came["downloads"],
        "last_download": came["last_download"],
    })
}

fn too_old(e: Refused) -> String {
    match e {
        Refused::TooOld => "this Drive server is too old for links".into(),
        said => said.to_string(),
    }
}

/// `links`: every link that is out; with `all`, the ended ones too.
pub async fn list(ctx: &Ctx, args: &Value) -> Result<Value, String> {
    let all = args["all"].as_bool().unwrap_or(false);
    let links = Links::of(&ctx.a).all().await.map_err(too_old)?;
    let rows: Vec<Value> = links
        .iter()
        .filter(|l| all || l["state"] == "works")
        .map(shown)
        .collect();
    let (offset, limit) = ctx.paging(args);
    Ok(page(rows, offset, limit))
}

/// An argument, `None` when it was not given. One of another type than the
/// tool's schema says is refused: a link is made as it was meant or not at
/// all.
fn given<'a, T>(
    args: &'a Value,
    name: &str,
    what: &str,
    read: impl Fn(&'a Value) -> Option<T>,
) -> Result<Option<T>, String> {
    match &args[name] {
        Value::Null => Ok(None),
        v => match read(v) {
            Some(x) => Ok(Some(x)),
            None => Err(format!("`{name}` takes {what}")),
        },
    }
}

fn wanted(args: &Value) -> Result<Wanted, String> {
    let text = |name: &str| {
        let said = given(args, name, "text", Value::as_str)?;
        Ok::<_, String>(said.unwrap_or_default().trim().to_string())
    };
    let on = |name: &str| {
        given(args, name, "true or false", Value::as_bool)
            .map(|said| said.unwrap_or(name == "download"))
    };
    let path = text("thing")?;
    if path.is_empty() {
        return Err("`thing` says what to send".into());
    }
    let until = match text("expires")?.as_str() {
        "" => Until::After(30 * 86_400_000),
        end => Until::parse(end)?,
    };
    let count = |v: &Value| v.as_i64().filter(|n| *n >= 0);
    Ok(Wanted {
        path,
        title: text("title")?,
        to: text("for")?,
        note: text("note")?,
        until,
        password: given(args, "password", "text", Value::as_str)?
            .filter(|words| !words.is_empty())
            .map(str::to_string),
        limit: given(args, "limit", "a number of downloads", count)?.unwrap_or(0),
        download: on("download")?,
        comments: on("comments")?,
        approve: on("approve")?,
    })
}

/// `share_link`: a link to one file, folder or project.
pub async fn send(ctx: &Ctx, args: &Value) -> Result<Value, String> {
    let dry = given(args, "dry_run", "true or false", Value::as_bool)?.unwrap_or(false);
    let body = shares::prepare(&ctx.a, &wanted(args)?).await?;
    let mut sent = body.clone();
    sent["password"] = json!(body["password"] != "");
    if dry {
        return Ok(json!({ "dry_run": true, "would_send": sent }));
    }
    ctx.charge(1)?;
    let made = Links::of(&ctx.a).make(&body).await.map_err(too_old)?;
    let mut done = json!({ "url": made.url, "opens_elsewhere": made.elsewhere, "sent": sent });
    if !made.elsewhere {
        done["note"] = json!(shares::ONLY_HERE);
    }
    Ok(done)
}
