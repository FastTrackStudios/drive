# The sync protocol and its versions

Every client (the app, an agent, a standalone app) talks to a node over
one websocket of `drive_proto` messages (`ToNode`, `ToClient`), encoded
with postcard. The crate's docs (`crates/drive-proto/src/lib.rs`) are the
reference for each message; this page is about versions and about peers
of different versions working together. Written 2026-11-29.

## The rule

postcard numbers an enum's variants by position, and a peer skips a
frame it cannot decode (the node logs "a message did not decode"; a
client counts it). So:

1. **A new message is appended** to the end of its enum (`ToNode`,
   `ToClient`, `Browse`, `Browsed`). It is never inserted, reordered or
   given new fields: a changed message is a new variant.
2. **A message an older peer cannot decode is not sent to it.** The node
   knows what each agent speaks (below) and refuses at once, without
   sending, an ask that agent cannot answer (`FetchError::Outdated`, HTTP
   `501` `outdated`: "update Drive on it").
3. **Old peers skip what they do not know**, so a new peer may always
   send a new message to an old one when ignoring it is harmless (as
   `ToNode::Speaks` is to a version-3 node).

## Versions

| Version | Added |
|---|---|
| 2 | the base: Hello, join/update/presence/leave, `List`, agents (`Agent`, `Fetch`, `Sidecars`), browsing (`Browse`), iroh provides (`Provide`, `ProvideLocation`), all appended over time without a bump |
| 3 | live listings: `ListSubscribe`, `ListUnsubscribe`, `Listed` (drive#159) |
| 4 | `ToNode::Speaks { version, capabilities }`; `Browse::ProvideFresh`, `Browse::ProvideLocationFresh` (capability `rehash`); `Browse::Keep` (capability `keep`: put a browsed folder in the Drive, [browse.md](browse.md)); capability `device-statement` (drive#183, docs/auth.md "Devices": the iroh `drive/device/1` exchange; in the registry, the device holds a statement and is let in only with one) |

`drive_proto::VERSION` is what a build speaks (4). `Hello.version` is
`drive_proto::HELLO` (3) whatever the build speaks: a node of version 3
answers only 2 and 3, so a version-4 client still saying 3 gets in. A
node of version 4 answers any version from 2 on (`speaks`): a newer peer
only ever appended.

## What documents are called

A listing (`ToClient::Docs`, `Listed`) says a document's id, size and who
has it open, and by rule 1 it never says more. What its documents are
called (`meta.title` of each, `drive_spine::schema::set_title`; drive#277)
comes apart from it, without a new version, since both messages are
harmless to skip:

```text
ToNode::Titles { prefix }            after ListSubscribe, for the same prefix
ToClient::Titles { prefix, titles }  what the node knows now, then what it reads and each change
```

- **Who hears.** Only a connection that follows the listing, and only of
  documents that listing shows it: a member of another org, a link's
  holder or a sandbox's guest is told of no other title.
- **What it costs.** The node keeps the titles it has read. It reads one as
  it saves the document, and the others once each, in the background, the
  first time somebody asks; the listing never waits. Drive's own documents
  and comments have none and are not read.
- **An old node** skips the question, and an old client never asks: the
  title stays empty (`DocInfo::title`), and the document goes by its id
  (`drive_dioxus::doc_name`).

## What an agent speaks (version 4)

Right after `ToNode::Agent` an agent sends

```text
ToNode::Speaks { version: 4, capabilities: ["browse", "provide", "rehash", "keep"] }
```

(`drive_proto::CAPABILITIES`; `drive_proto::cap`), and its presence in the
registry says the same (`data.protocol`, `data.capabilities`). The node
keeps it with the agent's connection (`Rooms::agent_speaks`,
`agents_speaking`); MCP `devices` shows each online device's `protocol`,
`capabilities`, and `update: "update Drive on <name>"` when it is older
than this build. The app's devices page shows "update Drive" on a
device whose agent is older than this space's other connected devices,
and a browse of a device's disk says "Update Drive on <name>" (in its
header, and in the error when the folder cannot be read) when it is older
or said it cannot `browse` (`browser::needs_update`).

An agent that never says is **version 3, capabilities unknown**
(`Speaking::default()`): it is still sent everything version 3 had
(browsing included, since a version-3 agent of the current releases
browses), but never anything newer. An agent that did say gets an ask only
if its capabilities name it (`Speaking::may_ask`, `Browse::needs`).

## Re-hash on a verification failure (drive#38)

A device serves a file over iroh under the hash it computed once per size
and time. A file changed in place with its size and time kept (some tools
restore the time) is then served under a stale hash: the device's store
finds the bytes no longer match and resets the stream, or what arrives
fails the node's check. The node's fetcher ends such a fetch at once (no
retries) with `InvalidData` (`drive_transfer::is_mismatch`), and the node
remembers the hash. The next time that device answers a provide with that
hash, the node asks it once more with `ProvideFresh` /
`ProvideLocationFresh`, which hash the file again whatever its size and
time; this happens only if the agent's capabilities include `rehash`, and
only once per hash, so a file that keeps failing never loops. Code:
`drive-node/src/transfer.rs` (`Transfer::mismatch`, `rehash`, `provide`).

## Upgrading a fleet

Any order works:

- **New node, old agents.** They say Hello 3 and no `Speaks`: version 3.
  Everything they did before still works; they are never sent the new
  asks, and a file served under a stale hash fails as before (no re-hash).
- **Old node, new agents.** Their Hello says 3 (let in); the node skips
  `Speaks` (one "did not decode" warning per connection) and never sends
  the new asks, which it does not have.
- **New and new.** Re-hash, and an at-once "update Drive on …" for any
  later capability an agent lacks.

## Tests

| Test | What |
|---|---|
| `drive-proto` `tests::version_4_leaves_version_3_alone` | a version-3 node decodes a new agent's Hello (3, let in) and `Agent`, fails only `Speaks`; a version-3 agent decodes the old provides and fails only the fresh ones |
| `drive-proto` `tests::what_may_be_asked_of_whom` | `Speaking::may_ask` for version 3, a full version 4, and one lacking a capability |
| `drive-node` `rooms::session_tests::agents_of_both_versions_and_what_each_is_sent` | an agent without `Speaks` is version 3, is refused `ProvideLocationFresh` without it being sent, and is still asked `Roots`; one with `Speaks` is recorded and sent it |
| `drive-proto` `tests::a_listing_is_the_same_bytes_with_or_without_titles`, `tests::titles_are_numbered_after_everything_else` | a listing with titles in it is the bytes it always was, and the new messages come after every other |
| `drive-sync` `tests::titles_are_read_once_and_said_as_they_change` | each document is read once, and a new name is said to those who asked |
| `drive-node` `rooms::listing_tests::titles_are_said_only_of_what_the_listing_shows`, `sandbox::tests::a_guest_hears_what_only_the_sandboxs_documents_are_called` | nobody hears the title of a document they are not listed |
| `drive-client` `tests::titles_are_put_on_the_listing_whenever_they_come` | titles before, after or never: the listing is told either way |
| `drive-app` `browser::tests::an_older_device_or_one_lacking_a_capability_wants_updating` | the app's hint: older than the space's others, or lacking a capability an action needs; never for a device not connected or alone |
| `drive-native` `tests/transfer.rs` `a_file_changed_in_place_is_hashed_again` | end to end: a file rewritten in place with its time restored fails once, is re-hashed on the next ask (once), then streams as it is now |
