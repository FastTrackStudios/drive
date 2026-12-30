//! Whose a device's copies are: the server and the account they belong to.
//!
//! An app where a person can sign in says so when it connects
//! ([`crate::Drive::connect_for`]). Its copies are then kept in a place of
//! their own, with the owner written beside them, and the client opens no
//! connection whose address and token are not that owner's.

use serde::{Deserialize, Serialize};

/// The server and the account a set of copies belongs to.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Owner {
    /// The server's address, as [`server_of`] writes it.
    pub server: String,
    pub account: Account,
}

/// Who is signed in.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Account {
    /// An account, by the issuer's own id for it: never its name or address,
    /// which can change.
    Known { issuer: String, subject: String },
    /// Nobody. Each time somebody signs out a new `spell` begins, so what is
    /// written in one is not shown in the next.
    Nobody { spell: u32 },
}

impl Account {
    /// The account an access token is for: its `iss` and `sub`. Read without
    /// checking the signature: this says where copies are kept here, and the
    /// node decides what the token opens. `None` when it does not say.
    pub fn in_token(token: &str) -> Option<Account> {
        let mut parts = token.trim().split('.');
        let (_, payload, _, None) = (parts.next()?, parts.next()?, parts.next()?, parts.next())
        else {
            return None;
        };
        let claims: serde_json::Value = serde_json::from_slice(&base64_url(payload)?).ok()?;
        let text = |name: &str| claims[name].as_str().filter(|s| !s.is_empty());
        Some(Account::Known {
            issuer: text("iss")?.trim_end_matches('/').to_string(),
            subject: text("sub")?.to_string(),
        })
    }

    pub fn is_nobody(&self) -> bool {
        matches!(self, Account::Nobody { .. })
    }
}

impl Owner {
    /// `account` on the server at `url` (`wss://host/sync`, `https://host`).
    pub fn new(url: &str, account: Account) -> Owner {
        Owner {
            server: server_of(url),
            account,
        }
    }

    /// Whether copies of this owner may be exchanged with the server at
    /// `url`, signed in with `token`.
    ///
    /// # Errors
    ///
    /// Why not, for the person.
    pub fn admits(&self, url: &str, token: Option<&str>) -> Result<(), String> {
        if server_of(url) != self.server {
            return Err("The copies on this device belong to another server.".into());
        }
        match (&self.account, token) {
            (Account::Nobody { .. }, None) => Ok(()),
            (Account::Known { .. }, None) => Err("Sign in again to send what is kept here.".into()),
            (account, Some(token)) if Account::in_token(token).as_ref() == Some(account) => Ok(()),
            _ => Err("The copies on this device belong to another account.".into()),
        }
    }

    /// The folders its copies are in, below the app's: the server's, then
    /// the account's.
    pub(crate) fn place(&self) -> [String; 2] {
        let account = match &self.account {
            Account::Known { issuer, subject } => format!("{issuer} {subject}"),
            Account::Nobody { spell } => format!("nobody-{spell}"),
        };
        [name(&self.server), name(&account)]
    }

    /// The owner whose [`Owner::place`] this is; `None` when it is not one,
    /// or its name was cut.
    #[cfg(any(test, target_arch = "wasm32"))]
    pub(crate) fn at(server: &str, account: &str) -> Option<Owner> {
        let whose = text(account)?;
        let owner = Owner {
            server: text(server)?,
            account: match whose.strip_prefix("nobody-") {
                Some(spell) => Account::Nobody {
                    spell: spell.parse().ok()?,
                },
                None => {
                    let (issuer, subject) = whose.split_once(' ')?;
                    if issuer.is_empty() || subject.is_empty() {
                        return None;
                    }
                    Account::Known {
                        issuer: issuer.into(),
                        subject: subject.into(),
                    }
                }
            },
        };
        (owner.place() == [server, account]).then_some(owner)
    }
}

/// A server's address, written one way: `http(s)://host:port/path`, without
/// a default port, `/sync` or a last `/`, the host in small letters.
pub fn server_of(url: &str) -> String {
    let url = url.trim().trim_end_matches('/');
    let url = url
        .strip_suffix("/sync")
        .unwrap_or(url)
        .trim_end_matches('/');
    let (scheme, rest) = url.split_once("://").unwrap_or(("https", url));
    let (scheme, port) = match scheme.to_ascii_lowercase().as_str() {
        "ws" | "http" => ("http", ":80"),
        _ => ("https", ":443"),
    };
    let (host, path) = rest.find('/').map_or((rest, ""), |at| rest.split_at(at));
    let host = host.to_ascii_lowercase();
    let host = host.strip_suffix(port).unwrap_or(&host);
    format!("{scheme}://{host}{path}")
}

/// A folder's name for `text`: small letters, digits, `-` and `.` as they
/// are, every other byte `%` and its hex, so two never share one (on a
/// case-insensitive disk either). A very long one is cut, and ends in a
/// number made of the whole.
fn name(text: &str) -> String {
    const LONGEST: usize = 180;
    let mut name = String::with_capacity(text.len());
    for b in text.bytes() {
        match b {
            b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' => name.push(b as char),
            _ => name.push_str(&format!("%{b:02x}")),
        }
    }
    if name.len() > LONGEST {
        // FNV-1a.
        let hash = text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        });
        name.truncate(LONGEST);
        name.push_str(&format!("-{hash:016x}"));
    }
    name
}

/// What [`name`] made this of, if it was not cut.
#[cfg(any(test, target_arch = "wasm32"))]
fn text(name: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(name.len());
    let mut rest = name.bytes();
    while let Some(b) = rest.next() {
        bytes.push(match b {
            b'%' => {
                let hex = [rest.next()?, rest.next()?];
                u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?
            }
            b => b,
        });
    }
    String::from_utf8(bytes).ok()
}

/// Base64 as a JWT has it (`-` and `_`, no padding).
fn base64_url(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut held, mut bits) = (0u32, 0u32);
    for b in text.trim_end_matches('=').bytes() {
        let six = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        };
        held = (held << 6) | u32::from(six);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((held >> bits) as u8);
            held &= (1 << bits) - 1;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `{"iss":"https://issuer.example/","sub":"u-1"}`
    const ONE: &str = "e30.eyJpc3MiOiJodHRwczovL2lzc3Vlci5leGFtcGxlLyIsInN1YiI6InUtMSJ9.c2ln";

    fn one() -> Account {
        Account::Known {
            issuer: "https://issuer.example".into(),
            subject: "u-1".into(),
        }
    }

    #[test]
    fn a_token_says_whose_it_is() {
        assert_eq!(Account::in_token(ONE), Some(one()));
        assert_eq!(Account::in_token("opaque"), None);
        assert_eq!(Account::in_token("a.b.c"), None);
        assert_eq!(Account::in_token("e30.e30.c2ln"), None, "no iss, no sub");
    }

    #[test]
    fn one_server_is_written_one_way() {
        for url in [
            "wss://Drive.example/sync",
            "https://drive.example",
            "https://drive.example:443/",
            "drive.example",
        ] {
            assert_eq!(server_of(url), "https://drive.example", "{url}");
        }
        assert_eq!(
            server_of("ws://127.0.0.1:8096/sync"),
            "http://127.0.0.1:8096"
        );
        assert_eq!(server_of("ws://box:80/sync"), "http://box");
        assert_eq!(
            server_of("https://a.example/Studio/api/"),
            "https://a.example/Studio/api"
        );
    }

    #[test]
    fn copies_meet_only_their_own_server_and_account() {
        let owner = Owner::new("https://drive.example", one());
        assert_eq!(owner.admits("wss://drive.example/sync", Some(ONE)), Ok(()));
        assert!(owner.admits("wss://other.example/sync", Some(ONE)).is_err());
        assert!(owner.admits("wss://drive.example/sync", None).is_err());
        assert!(
            owner
                .admits("wss://drive.example/sync", Some("opaque"))
                .is_err()
        );
        let nobody = Owner::new("https://drive.example", Account::Nobody { spell: 1 });
        assert_eq!(nobody.admits("wss://drive.example/sync", None), Ok(()));
        assert!(
            nobody
                .admits("wss://drive.example/sync", Some(ONE))
                .is_err()
        );
    }

    #[test]
    fn a_place_says_whose_it_is() {
        for account in [
            one(),
            Account::Nobody {
                spell: 1_798_632_000,
            },
        ] {
            let owner = Owner::new("https://drive.example:8443/Studio", account);
            let [server, place] = owner.place();
            assert_eq!(Owner::at(&server, &place), Some(owner));
        }
        assert_eq!(Owner::at("elsewhere", "not%20",), None);
        assert_eq!(Owner::at("x", "nobody-01"), None, "nobody writes it so");
        let long = Account::Known {
            issuer: "https://issuer.example".into(),
            subject: "x".repeat(300),
        };
        let [server, place] = Owner::new("https://a.example", long).place();
        assert_eq!(Owner::at(&server, &place), None, "its name was cut");
    }

    #[test]
    fn two_owners_never_share_a_place() {
        let known = |subject: &str| Account::Known {
            issuer: "https://issuer.example".into(),
            subject: subject.into(),
        };
        let places = [
            Owner::new("https://a.example", known("u-1")),
            Owner::new("https://a.example", known("U-1")),
            Owner::new("https://b.example", known("u-1")),
            Owner::new("http://a.example", known("u-1")),
            Owner::new("https://a.example", known(&"x".repeat(300))),
            Owner::new("https://a.example", known(&"x".repeat(301))),
            Owner::new("https://a.example", Account::Nobody { spell: 1 }),
            Owner::new("https://a.example", Account::Nobody { spell: 2 }),
        ]
        .map(|owner| owner.place().join("/").to_lowercase());
        let different: std::collections::BTreeSet<_> = places.iter().collect();
        assert_eq!(different.len(), places.len(), "{places:?}");
        assert!(places.iter().all(|p| p.split('/').all(|n| n.len() < 250)));
    }
}
