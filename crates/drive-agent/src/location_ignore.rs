//! `drive location ignore|unignore|ignores`: folders a location's index
//! leaves out.
//!
//! A location's ignore list lives in the space's registry
//! ([`drive_files::space::ignores`]), so it is set from any device (this
//! CLI, the Drive app, the MCP) and shown everywhere. The device that
//! walks the location sees it change and walks it again (the daemon):
//! what is now ignored leaves its index, the node's copy of it, search
//! and what is kept available; what is no longer ignored comes back.
//! Nothing on disk is opened, moved or deleted.

use drive_files::space::{self, Location};

use crate::agent::Agent;

/// What a `drive location …` ignore command asks.
#[derive(Debug, PartialEq)]
pub enum Ask {
    /// Add patterns (`ignore`).
    Ignore(String, Vec<String>),
    /// Take patterns back (`unignore`).
    Unignore(String, Vec<String>),
    /// Show the list (`ignores`).
    Show(String),
}

pub const USAGE: &str = "location ignore|unignore LOCATION PATTERN… | location ignores LOCATION";

/// `args` from the subcommand on (`["location", "ignore", …]`).
pub fn parse(args: &[String]) -> Result<Ask, String> {
    let words: Vec<&str> = args.iter().skip(1).map(String::as_str).collect();
    let (op, rest) = words.split_first().ok_or(USAGE)?;
    let (who, patterns) = rest.split_first().ok_or(USAGE)?;
    let patterns: Vec<String> = patterns.iter().map(|p| p.to_string()).collect();
    for p in &patterns {
        if space::ignore_pattern(p).is_none() {
            return Err(format!(
                "{p:?} is not a pattern (a gitignore line: `cache/`, `/backups/`, `*.log`)"
            ));
        }
    }
    match *op {
        "ignores" if patterns.is_empty() => Ok(Ask::Show(who.to_string())),
        "ignore" | "unignore" if patterns.is_empty() => Err(USAGE.into()),
        "ignore" => Ok(Ask::Ignore(who.to_string(), patterns)),
        "unignore" => Ok(Ask::Unignore(who.to_string(), patterns)),
        _ => Err(USAGE.into()),
    }
}

/// What changing a location's ignores did.
pub struct Changed {
    pub location: Location,
    /// The patterns that were added (or taken back); the others already
    /// were (or were not) in the list.
    pub changed: Vec<String>,
    /// The list now.
    pub ignores: Vec<String>,
}

impl Agent {
    /// Add (`on`) or take back patterns of a location's ignore list (see
    /// the module). Touches only the registry.
    #[tracing::instrument(name = "drive.location.ignore", skip_all, fields(
        location.id = tracing::field::Empty,
        ignore.on = on,
        ignore.changed = tracing::field::Empty,
    ))]
    pub fn set_location_ignores(
        &self,
        who: &str,
        patterns: &[String],
        on: bool,
    ) -> Result<Changed, String> {
        let loc = crate::location_rm::find(&space::locations(&self.space), &self.device_id(), who)?;
        tracing::Span::current().record("location.id", loc.id.as_str());
        let mut changed = Vec::new();
        for p in patterns {
            let pat = space::ignore_pattern(p).ok_or(format!("{p:?} is not a pattern"))?;
            if space::set_ignored(&self.space, &loc.id, &pat, on).map_err(|e| e.to_string())? {
                changed.push(pat);
            }
        }
        if !changed.is_empty() {
            self.commit_space();
        }
        tracing::Span::current().record("ignore.changed", changed.len());
        Ok(Changed {
            ignores: space::ignores(&self.space, &loc.id),
            location: loc,
            changed,
        })
    }
}

#[cfg(test)]
mod tests;
