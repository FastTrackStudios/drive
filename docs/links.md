# Links

A link gives someone a file, a folder or a project's files in any browser,
with nothing installed and no account: they play it, look at it, download
it, write notes on it and approve it, as the link allows. What they did
and wrote comes back to the org that sent it. Written 2026-12-29.

```text
https://drive.example.com/s/home/4f1c…           # /s/{space}/{token}
```

The token in the address is the permission. A link names one org and one
thing in it, and offers that thing's files and nothing beside them.

## The pieces

| Piece | What it is |
|---|---|
| **Link** | A record in the org's document `{space}/drive:sent` (`drive_files::links`). |
| **Activity** | What came of each link, in the same document: how often it was opened and downloaded, and the latest visits. |
| **Address** | Where links open (`settings.address` there), so a link made on a computer at home opens elsewhere. Not said yet: the address the node was asked at, and the first of those that opens elsewhere is kept. |
| **The page** | What `/s/{space}/{token}` shows (`crates/drive-node/src/share.rs`, `share/`): plain HTML and one script, served by the node. |
| **The list** | `/links/{space}`, for members: every link that is out, what came of it, a new one, a change, taking one back. |

Project links made before this document are in the org's registry
(`projects::Share`). They work as before, are listed with the others
(`old`), and can be taken back; Studio's links to work on a song together
are made there still ([web.md](web.md)).

## The record

| Field | What it says |
|---|---|
| `token` | the secret in the address: 32 hex digits, made by the node |
| `scope` | `project` (a project's files), `path` (a file or folder of a location, on some computer) or `tree` (a file or folder of the Drive tree) |
| `project` | the project, for that scope |
| `at` | `{location, path}` for the others; the location is `drive` for the tree |
| `versions` | later versions sent on the same link, oldest first, each a `{location, path}` |
| `kinds` | only these kinds of a project's files; empty: everything |
| `title` | what the recipient sees it called; empty: the project's, file's or folder's own name |
| `to`, `note` | who it is for, in the sender's words, and a line to them |
| `by`, `created` | who sent it (a name, never an e-mail address), and when |
| `download`, `comments`, `approve` | what its holder may do beside looking and playing |
| `expires` | when it stops working (ms); `0`: never |
| `pass` | the password's hash (`pbkdf2-sha256$ROUNDS$SALT$HASH`); empty: none. It stays in the document: no answer has it |
| `limit` | how many finished downloads it is good for; `0`: any number |
| `revoked` | when it was taken back; `0`: it was not |
| `level`, `person` | for an app opened by it: view, comment or edit, and whose parts it shows ([web.md](web.md)) |

Where a link is named outside this document (on a note), it is by its id:
sixteen digits made from the token (`links::id_of`), which open nothing.

## What its holder reaches

All under `/s/{space}/{token}`. Every route opens the link first: where it
stands, then its password, then its files.

| Route | Answer |
|---|---|
| `GET` (nothing after the token) | the page |
| `POST /unlock` | the form field `password`. Right: back to the page (`303`), with a cookie that opens it. Wrong: the password page again (`401`) |
| `GET /data` | what the page shows, as JSON (below) |
| `GET /file?part=&path=[&inline=1]` | one file, `Range` honoured. `inline=1` plays or shows it in place, also with downloads off. A download limit disables inline originals. with `played=1` the page only says that its player was started (`204`) |
| `GET /ready?part=PART&path=PATH` | prepares a file for download. Retry on 202 and open the file on 200 |
| `GET /zip[?pick=PART:PATH]…` | everything that can be had now, or only what is picked (`pick` repeats, percent-encoded). What cannot be had is named in `MISSING.txt` |
| `GET /peaks?part=&path=` | a sound's waveform: `{seconds, lo:[…], hi:[…], sections:[{at, name}]}`, at most 1200 columns |
| `GET /thumb?part=&path=&w=256\|1024` | a picture of the file ([sidecars.md](sidecars.md)) |
| `GET /pages?part=&path=` | a PDF's pages: `{pages:[{w, h}]}`, in points |
| `GET /page?part=&path=&n=0&w=900` | one of them as a PNG, 200 to 2000 pixels wide |
| `GET /comments?part=&path=` | a file's notes, and where its version stands |
| `POST /comments` | `{part, path, name, body, at_ms?, until_ms?, page?, parent?}` → `{id}`: a note on the file, a moment, a stretch or a page, or a reply |
| `POST /comments/edit` | `{part, path, id, body}`: one's own |
| `POST /comments/delete` | `{part, path, id}`: one's own |
| `POST /comments/done` | `{part, path, id, done}`: a thread the link shows |
| `POST /review` | `{part, path, name, state}`: `approved`, `changes`, or `""` to take one's own word back → the file's `review` |
| `GET /grant` | what the link gives, for an app opened by it ([web.md](web.md)) |

`/data`:

```json
{"title": "Mix v2", "by": "Sam", "to": "Dana", "note": "", "created": 0,
 "expires": 0, "left": null, "download": true, "comments": true, "approve": true,
 "files": [{"part": "f", "path": "Mixes/Mix v2.wav", "name": "Mix v2.wav",
            "folder": "", "size": 0, "mtime": 0, "media": "audio", "ok": true,
            "version": "…", "stack": "sent", "v": 2, "versions": 2, "latest": true,
            "notes": 3, "open": 2,
            "review": {"state": "approved", "by": "Dana", "guest": true, "at": 0}}]}
```

- `left`: the downloads it is still good for; `null` without a limit.
- `review.guest` is true when the decision came from someone using a link.
- `media`: `audio`, `video`, `image`, `pdf`, `text` or `other`.
- `ok`: whether the file can be had now.
- `folder`: its folder inside the link, `""` at the top.
- `stack`, `v`, `versions`, `latest`: which version it is of what was sent
  (below).

No answer names a computer, an e-mail address, the token or the password's
hash.

**Where the bytes come from.** Nothing is uploaded ahead of time. A tree
file is a blob of the node's. A location's file comes from the node if it
is kept available there, else through the node from a computer that has a
copy and is on: a storage server first, then its own, then any other
([transfer.md](transfer.md)). The node relays peer bytes without saving them. Sharing adds no server copy.

## Where a link stands

| State | Status | What its holder reads |
|---|---|---|
| works | `200` | the page |
| no such link, or no such file on it | `404` | This link is not right. Check that all of it was copied. |
| taken back | `410` | Sam has taken this link back. |
| expired | `410` | This link expired on 12 January 2027. Ask Sam for a new one. |
| used | `410` | This link has been used as many times as it allows. |
| locked | `401` | This link needs a password. |
| the wrong password | `401` | That is not the password. |
| over five passwords in a minute | `429` | Too many tries. Wait a minute. |
| a download, with downloads off | `403` | This link does not allow downloads. |
| every computer with the file is off | `503` | This file is not available right now. |
| the node could not read what it needed | `500` | This link cannot be opened right now. |

A browser gets a page with these words, the JSON routes answer
`{"error": "…"}`, and `/file` and `/zip` answer the words alone to anything
that is not a browser. A link sent with no name says "Someone".

The page that asks for a password says who sent the link, and nothing of
what is on it. The browser that gave it keeps a cookie for that link alone,
made from the hash and not the password: a changed password asks again.

The page and its JSON are not stored (`no-store`), not listed by search
engines (`noindex`), and pass their address on to no other site
(`no-referrer`).

## What is kept about visits

A browser gets a random id in a cookie of the links' pages
(`drive_guest`, a year). The record keeps a mark made from that id, which
tells two visitors apart and says nothing else of them. Neither the id nor
an IP address is written down.

A visit is `{at, what, path, visitor, name, done}`. `what` is `open`,
`play`, `file`, `zip`, `note`, `approved` or `changes`; `name` is what they
typed with a note, if they wrote one.

- Opens by one browser within 30 minutes are one, and so are its plays of
  one file.
- A download counts when it has arrived whole, a zip as one. One that was
  cut short is listed and leaves the count unchanged. Treat this limit as
  a courtesy. It cannot prevent someone from keeping partial copies.
  Limited links allow resuming a transfer through the end of the file.
- On a link with a download limit, files and ZIPs share the same allowance.
  Each transfer reserves a place on the serving node until it finishes or
  stops. If all remaining places are busy the node returns `429`. Recipients
  can still preview image thumbnails and PDF pages. They download audio,
  video and text to open them.
- A chat that fetches a link to show a preview of it is not a visitor.
- The latest 100 visits of a link are kept; its counts go on.

## Limits

| What | How much |
|---|---|
| Passwords tried on a link | 5 a minute |
| Notes, changes to them and approvals by one browser on a link | 10 a minute, 300 a day |
| The same on a link, everyone together | 60 a minute |
| Threads on a file before a link's holder can start no more | 1000 |
| Visits written down per link | 200 an hour, and every download a `limit` counts |
| A name, a note | 80 and 4000 characters |
| A link's title | 200 characters |
| Changing or deleting one's own note | for 15 minutes |
| A PDF whose pages are drawn | 100 MiB |

Past the first four the answer is `429`, with words that say to wait.

## Notes and approvals

A note is a comment on the file, in the org the file belongs to: the panel
beside the file in the app has it too, and members answer there. It is
kept with the name its writer gave, marked as a guest's, and with the
link's id.

A link shows two sorts of threads, by one rule (`notes::shows`):

1. those begun on this link;
2. those a member lets links show (`shown`, on the thread's first
   comment).

Replies come with their thread, whoever wrote them. Everything else said
about the file stays in the org.

An approval is on one version of a file (its content), one word a person:
`approved`, or `changes` asked for. The version stands at `changes` while
anyone asks for them, else at `approved` once anyone approved it. Asking
for changes needs an open note on the link that says which. A link shows
what was said on it; the app shows where the version stands by everyone.

The org's Inbox gets a line when a note or an approval comes in, one for
several of a kind on a file within ten minutes. A project's files that have
notes or an approval are at `GET /review/{space}/{project}`, for members:
`{files: [{location, path, name, open, notes, last, last_by, review}]}`.

## Later versions

A later version goes out on the same link, so its holder keeps one address:
`POST /links/{space}/{token}/version` adds a file to the link's
`versions`. The page shows the newest first and keeps the earlier ones
beside it. In `/data` they share one `stack`, with `v` counted from 1 and
`latest` on the newest. Notes and approvals stay with the version they were
made on.

A project's link has no versions of its own: it shows the project's files
as they are now.

## Making and keeping them

For members of the org, signed in as for everything else
([auth.md](auth.md)):

| Route | Does |
|---|---|
| `GET /links/{space}` | every link, newest first: `{token, url, scope, title, to, note, by, created, expires, limit, locked, download, comments, approve, state, old, activity}`; `state` is `works`, `expired`, `used` or `taken back` |
| `POST /links/{space}` | makes one: `{scope, project?, location?, path?, title, to, note, kinds, keep, download, comments, approve, expires, password, limit, by}` → `201 {token, url, elsewhere}`; `elsewhere`: whether its address opens on other computers |
| `POST /links/{space}/{token}` | changes any of `title, to, note, keep, download, comments, approve, expires, password, limit`; what is not said stays, and `"password": ""` takes it off |
| `DELETE /links/{space}/{token}` | takes it back. The record stays, so its holder reads that it was |
| `DELETE /links/{space}/{token}?forget=1` | forgets it, with all that came of it |
| `POST /links/{space}/{token}/version` | `{location, path}`: a later version on it |

The node checks that what is sent is there: the project, the tree path, or
a file or folder in the index of one of the org's locations. What it
refuses it says why, as `{"error": "…"}`. In a new link, `download` is on
unless it is said otherwise, and `comments` and `approve` are off.

Project links have a **Keep on server** switch (`keep`) when created or changed.

### The app

- **Share…** on a file, folder or project opens the link sheet. Choose
  View or Download and the end date. **Copy link** makes the link and
  copies its address. On a phone the share button opens the system sheet.
  **More** holds the title, recipient, note, comments, approval, password
  and download limit. An existing link shows who opened it, **Copy**,
  **End link** and the option to make another.
- **Links** lists every link of the org, live: opened, downloaded, and
  where each stands. Opened up, a link has Change…, New version…, End link
  and what its holders did; one that has ended can be forgotten. A
  project's page lists its own.
- While links open only here, Links asks for the address they open at.

### The command line

```sh
drive share "drive:Mixes/Mix v2.wav" --for Dana --expires 7d
#   https://drive.example.com/s/home/4f1c…

drive share ~/Mixes/loop.wav --password      # asks for it
drive share "project:Night Drive" --view-only
drive share drive:Mixes | wl-copy             # the link is all of stdout

drive shares
#   Mix v2.wav · for Dana · works · opened 3 times, last 2 Jan 14:02 · downloaded once · until 5 Jan 12:00
drive share rm TOKEN                          # or the whole address
```

PATH is one of:

| Write | Means |
|---|---|
| `~/Mixes/Mix v2.wav` | a file or folder on this computer, in a folder Drive indexes or in the mount ([mount.md](mount.md)) |
| `drive:Mixes/Mix v2.wav` | one of the Drive tree |
| `Samples:Drums` | one of a location, on any computer |
| `project:Night Drive` | a project's files |

| Flag | What |
|---|---|
| `--title T` | what the recipient sees it called (its own name) |
| `--for NAME`, `--note TEXT` | who it is for, and a line to them |
| `--expires` | `12h`, `7d`, `2w`, a date (to the end of that day, here) or `never`. The default is 30 days |
| `--password [WORDS]` | a password; without words, asked for on stdin |
| `--limit N` | how many finished downloads it is good for |
| `--view-only` | no downloads |
| `--comments` | allow notes |
| `--approve` | allow notes and decisions |
| `--no-comments` | no notes, and so no approvals |
| `--no-approve` | no approvals |

Whatever is not the link goes to stderr, such as that it opens only on this
computer. `drive shares` lists the links that work; `--all` the ended ones
too, and `--show-tokens` adds each token and address. With a node from
before this page, `drive shares` and `drive share rm` work on the
registry's project links.

### Agents

Drive's MCP server ([agents.md](agents.md)) has two tools:

- `share_link` makes a link to one file, folder or project, with the
  options above, and answers its address. `dry_run` says what would be sent
  and makes nothing.
- `links` lists them, without tokens and addresses.

Changing a link and taking it back are a person's to do.

## Tests

| What | Where |
|---|---|
| The record, its states, visits and counts, addresses | `cargo test -p drive-files links` |
| The page and its routes, passwords, notes, previews, the members' routes | `cargo test -p drive-node share` |
| Threads and approvals | `cargo test -p drive-spine comments` |
| The command line, against a node in the test | `cargo test -p drive-agent shares` |
| The two tools | `cargo test -p drive-agent mcp` |
