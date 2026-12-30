//! The node's links (`/links/{space}`, docs/links.md), asked as this device.

use std::time::Duration;

use drive_files::links::opens_elsewhere;
use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::agent::{Agent, Config};

/// How long the node is waited on for one answer.
const WAIT: Duration = Duration::from_secs(30);

/// Why the node did not do it.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum Refused {
    /// It has no routes for links.
    #[error("This Drive server is too old to make links from here")]
    TooOld,
    /// In its own words.
    #[error("{0}")]
    Said(String),
}

/// A link as the node made it.
#[derive(Debug, PartialEq)]
pub(crate) struct Made {
    pub url: String,
    /// Whether it opens away from here.
    pub elsewhere: bool,
}

/// The node's links of one space (`/links/{space}`), as this device.
pub(crate) struct Links {
    http: reqwest::Client,
    node: String,
    space: String,
}

impl Links {
    /// As a running agent asks.
    pub(crate) fn of(a: &Agent) -> Links {
        Links::with(&a.cfg.lock().expect("cfg"), a.http())
    }

    pub(super) fn with(cfg: &Config, http: reqwest::Client) -> Links {
        Links {
            http,
            node: cfg.node_http(),
            space: cfg.space.clone(),
        }
    }

    pub(super) fn url(&self, token: Option<&str>) -> Result<reqwest::Url, Refused> {
        let bad = || Refused::Said(format!("{} is no address of a node", self.node));
        let mut url = reqwest::Url::parse(&self.node).map_err(|_| bad())?;
        url.path_segments_mut()
            .map_err(|()| bad())?
            .pop_if_empty()
            .push("links")
            .push(&self.space)
            .extend(token);
        Ok(url)
    }

    async fn ask(&self, req: reqwest::RequestBuilder) -> Result<Value, Refused> {
        // Without the address in it: a link's holds its token.
        let failed = |e: reqwest::Error| Refused::Said(format!("the node: {}", e.without_url()));
        let r = req.timeout(WAIT).send().await.map_err(failed)?;
        let status = r.status();
        let text = r.text().await.map_err(failed)?;
        answer(status, &text)
    }

    /// Every link, as `GET /links/{space}` lists them.
    pub(crate) async fn all(&self) -> Result<Vec<Value>, Refused> {
        match self.ask(self.http.get(self.url(None)?)).await? {
            Value::Array(rows) => Ok(rows),
            _ => Err(Refused::Said("the node sent no list of links".into())),
        }
    }

    /// Make the link [`super::prepare`] described.
    #[tracing::instrument(name = "drive.link.make", skip_all, fields(
        link.scope = %body["scope"].as_str().unwrap_or_default(),
        link.outcome = tracing::field::Empty,
    ))]
    pub(crate) async fn make(&self, body: &Value) -> Result<Made, Refused> {
        let asked = self.ask(self.http.post(self.url(None)?).json(body)).await;
        let outcome = if asked.is_ok() { "made" } else { "refused" };
        tracing::Span::current().record("link.outcome", outcome);
        let v = asked?;
        let url = v["url"]
            .as_str()
            .filter(|u| !u.is_empty())
            .ok_or_else(|| Refused::Said("the node sent no link".into()))?;
        Ok(Made {
            url: url.to_string(),
            elsewhere: v["elsewhere"]
                .as_bool()
                .unwrap_or_else(|| opens_elsewhere(url)),
        })
    }

    /// Take a link back; an old one leaves the registry.
    #[tracing::instrument(name = "drive.link.take_back", skip_all)]
    pub(super) async fn take_back(&self, token: &str) -> Result<(), Refused> {
        let req = self.http.delete(self.url(Some(token))?);
        self.ask(req).await.map(drop)
    }
}

/// What the node answered: its JSON, or why not in its own words. A route
/// it does not have is a bare 404 or 405, or the web app's page.
pub(super) fn answer(status: StatusCode, text: &str) -> Result<Value, Refused> {
    let text = text.trim();
    let json: Option<Value> = serde_json::from_str(text).ok();
    if status.is_success() {
        return match json {
            Some(v) => Ok(v),
            None if text.is_empty() => Ok(Value::Null),
            None if text.starts_with('<') => Err(Refused::TooOld),
            None => Ok(json!(text)),
        };
    }
    let said = match &json {
        Some(v) => ["error", "why"].into_iter().find_map(|k| v[k].as_str()),
        None => Some(text).filter(|t| !t.is_empty() && !t.starts_with('<')),
    };
    Err(match said {
        Some(why) if status == StatusCode::UNAUTHORIZED => {
            Refused::Said(format!("{why} (`drive sign-in`)"))
        }
        Some(why) => Refused::Said(why.to_string()),
        None if matches!(status.as_u16(), 404 | 405) => Refused::TooOld,
        None => Refused::Said(format!("the node answered {status}")),
    })
}
