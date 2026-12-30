//! Inspect and revoke links made in the app. A project link grants access
//! to more than a path: never substitute one for a requested file share.
use crate::{joining, out};
use drive_files::projects;
use loro::LoroDoc;
use std::path::Path;

#[derive(Debug, PartialEq, Eq)]
enum Command<'a> {
    List(bool),
    Remove(&'a str),
}

fn parse(args: &[String]) -> Result<Command<'_>, &'static str> {
    match args {
        [cmd] if cmd == "shares" => Ok(Command::List(false)),
        [cmd, flag] if cmd == "shares" && flag == "--show-tokens" => Ok(Command::List(true)),
        [cmd, rm, token] if cmd == "share" && rm == "rm" && !token.is_empty() => {
            Ok(Command::Remove(token))
        }
        _ => Err("usage: drive shares [--show-tokens] | drive share rm TOKEN"),
    }
}

fn list(doc: &LoroDoc, show_tokens: bool) -> Vec<String> {
    let now = drive_files::now_ms();
    let mut lines = Vec::new();
    for project in projects::projects(doc) {
        for link in projects::shares(doc, &project.id) {
            let mut line = format!(
                "{:?} · {} · by {:?} · created {} UTC",
                project.name,
                link.level.as_str(),
                link.by,
                drive_spine::recur::iso(link.created.div_euclid(86_400_000))
            );
            if link.expired(now) {
                line.push_str(" · expired");
            } else if link.keep {
                line.push_str(" · kept on the server");
            }
            if show_tokens {
                line.push_str(" · ");
                line.push_str(&link.token.escape_debug().to_string());
            }
            lines.push(line);
        }
    }
    lines
}

fn remove(doc: &LoroDoc, token: &str) -> Result<(), String> {
    projects::share(doc, token).ok_or("no project link with that token in this space")?;
    projects::remove_share(doc, token).map_err(|e| e.to_string())
}

pub async fn run(dir: &Path, args: &[String]) -> Result<(), String> {
    let command = parse(args)?;
    let a = crate::start(dir).await?;
    a.registry(joining::WAIT).await.map_err(|e| e.to_string())?;
    match command {
        Command::List(show) => {
            let lines = list(&a.space, show);
            if lines.is_empty() {
                out("No project links in this space.");
            }
            for line in lines {
                out(line);
            }
        }
        Command::Remove(token) => {
            remove(&a.space, token)?;
            a.commit_space();
            joining::node_holds(&a, joining::READBACK)
                .await
                .map_err(|e| format!("revocation not confirmed: {e}"))?;
            out("Project link revoked.");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn the_cli_revocation_reaches_the_node_and_the_owner() {
        use crate::adopt::tests::{config, device, node, wait_until};
        let (url, _data) = node().await;
        let owner_dir = tempfile::tempdir().unwrap();
        let owner = device(&url, owner_dir.path(), "owner", "Owner").await;
        let token = "project-link-to-revoke";
        let project = projects::add_project(&owner.space, "Sunday", "music").unwrap();
        projects::add_share(&owner.space, token, &project, &[], "me").unwrap();
        owner.commit_space();
        joining::node_holds(&owner, joining::READBACK)
            .await
            .unwrap();
        let cli = tempfile::tempdir().unwrap();
        config(&url, "other", "Other").save(cli.path()).unwrap();
        crate::run(cli.path(), &["share".into(), "rm".into(), token.into()])
            .await
            .unwrap();
        wait_until("the owner sees the revocation", || {
            projects::share(&owner.space, token).is_none()
        })
        .await;
    }

    #[test]
    fn only_exact_commands_can_revoke() {
        let list = ["shares".into()];
        assert_eq!(parse(&list), Ok(Command::List(false)));
        assert_eq!(
            parse(&["shares".into(), "--show-tokens".into()]),
            Ok(Command::List(true))
        );
        let mut args = vec!["share".into(), "rm".into()];
        assert!(parse(&args).is_err());
        args.push("a-link".into());
        assert_eq!(parse(&args), Ok(Command::Remove("a-link")));
        args.push("extra".into());
        assert!(parse(&args).is_err());
        assert!(parse(&["share".into(), "folder".into()]).is_err());
    }

    #[test]
    fn lists_and_revokes_the_apps_records_without_printing_secrets_by_default() {
        let doc = LoroDoc::new();
        let a = projects::add_project(&doc, "Sunday", "music").unwrap();
        let b = projects::add_project(&doc, "Monday", "music").unwrap();
        let first = "link-for-sunday-only";
        let other = "link-for-monday-only";
        projects::add_share(&doc, first, &a, &[], "me").unwrap();
        projects::add_share(&doc, other, &b, &[], "also me").unwrap();
        projects::set_share_keep(&doc, other, true).unwrap();
        let lines = list(&doc, false);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("\"Monday\"") && lines[0].ends_with("kept on the server"));
        assert!(!lines[1].contains("kept"));
        assert!(lines.iter().all(|s| !s.contains("link-for-")));
        assert!(
            list(&doc, true)
                .iter()
                .any(|s| s.contains("Sunday") && s.contains(first))
        );
        assert!(remove(&doc, "link-for-sunday").is_err());
        assert!(projects::share(&doc, first).is_some());
        remove(&doc, first).unwrap();
        assert!(projects::share(&doc, first).is_none());
        assert!(projects::share(&doc, other).is_some());
        assert_eq!(list(&doc, true).len(), 1);
        assert!(remove(&doc, first).is_err());
    }
}
