# Sign-in checks

How a Drive decides who a request or a connection is, what happens when
the issuer (`auth.fasttrackstudio.app`, server code in
FastTrackStudios/auth) cannot be reached, and how each Drive checks tokens
itself (#215, phase 2).

**Status:** the issuer signs access tokens with Ed25519 and puts `orgs` in
them (FastTrackStudios/auth#6). Each Drive checks those tokens itself
([Checked here](#checked-here-phase-2a-implemented), implemented in
`crates/drive-node/src/auth/local.rs`). The issuer check below is now the
fallback for the tokens that can't be checked here. Devices let each
other in by account-vouched keys ([Devices](#devices-phase-2b-183-implemented),
phase 2b, `crates/drive-agent/src/vouch.rs`).

## The issuer check (the fallback)

A browser or app signs in with the issuer (OIDC code flow, PKCE, client
`drive`) and sends its **access token** to the Drive: as a `Bearer` on HTTP,
as the `drive_token` cookie, and in the sync handshake.
`drive_node::auth::Auth::recheck` (`crates/drive-node/src/auth.rs`) then:

1. takes a connection from this computer itself (loopback, not proxied, no
   token) as `this computer` with every permission, and lets everyone in
   when the Drive has no issuer (development);
2. checks the token itself when it can ([below](#checked-here-phase-2a-implemented));
   only a token that can't be checked here goes on to step 3;
3. asks the issuer which orgs the token's person is in
   (`POST /auth/organization/list`) and who they are (`GET /oauth2/userinfo`),
   and keeps the answer for a minute;
4. remembers a refused token for a minute, so it isn't asked about (or
   logged) again;
5. when the issuer can't be reached, tries once more after 250 ms. A token
   it accepted in the last **15 minutes** is still taken, never past the
   token's own `exp`. Any other token is *unknown*: a new request is
   refused, and a live connection keeps going until the issuer answers.

A person may read and write the documents of their orgs, and the projects
other orgs shared with one of them. For a token that goes through this
check, the issuer is needed for every new token and again every minute: a
Drive offline for more than 15 minutes refuses those tokens. Tokens checked
here don't need the issuer.

## Why a Drive couldn't check tokens itself before

The owner's decision (#215): *each Drive verifies tokens itself with the
issuer's published keys, cached so it works offline until they expire; the
issuer is only needed to sign in and refresh.* Before
FastTrackStudios/auth#6, two things the issuer did prevented that. Tokens
signed that way (HS256) are still valid until they expire, and still go
through the issuer check:

- **The tokens are signed with a shared secret.** Access tokens are JWTs
  (`iss`, `aud`, `sub`, `sid`, `iat`, `exp`, plus `client_id`, `scope`,
  `token_use`, `grant` from the code flow), signed **HS256** with a `kid`.
  The issuer's JWKS (`/auth/jwt/jwks`, advertised in
  `/.well-known/openid-configuration`) is **empty on purpose**: the
  verifying key of HS256 is the signing secret, and publishing it would let
  anyone mint tokens for any account. A Drive can't verify an HS256 token
  without holding that secret, and no Drive should hold it. Drive does
  **not** fall back to taking a token's claims unverified.
- **The tokens don't carry memberships.** Nothing in a token says which
  orgs its person is in, or with what role. A verified token would say *who*,
  but deciding *what they may open* (the same decision as today) would still
  need `/auth/organization/list`.

## What the issuer needed (FastTrackStudios/auth, done in auth#6)

What it does now: access tokens signed `EdDSA` with `kid` = the key's
RFC 7638 thumbprint; the JWKS at `/auth/jwt/jwks` (discovery's
`jwks_uri`) lists `{"kty":"OKP","crv":"Ed25519","x","kid","alg":"EdDSA","use":"sig"}`
with `Cache-Control: max-age=300`; each key signs 30 days, is published a
day before it does, and stays listed for the session lifetime + 1 h. Claims
are flat: `iss`, `aud: "architect-auth"`, `sub`, `sid`, `iat`, `exp`,
`client_id`, `scope`, `token_use: "access"`, `email` with the email scope,
and `orgs: [{id, slug, role}]` on first-party clients' tokens. What was
asked for:

1. **Asymmetric signing for access tokens:** Ed25519 (`EdDSA`) or P-256
   (`ES256`). The public keys go in the JWKS with `kid`, `kty`, `alg` and
   `use: "sig"`, and the alg goes in discovery's signing algs. Rotation:
   publish the next key before signing with it, and keep the old one listed
   until the last token it signed has expired. The issuer keeps verifying its
   HS256 tokens until they have all expired.
2. **Memberships in the token:** a claim such as
   `orgs: [{ "slug": "…", "role": "…" }]` (the person's orgs when the token
   was minted), and `email` (today from userinfo) so a Drive can say who.
3. **Short-lived access tokens** (15 minutes, as today). A Drive checking
   locally can't see a revoked grant or a removed member until the token
   expires, so the token's lifetime bounds how stale an answer can be.
   Apps already refresh before expiry (`drive_dioxus::auth`).

## Checked here (phase 2a, implemented)

`drive_node::auth::local` (`crates/drive-node/src/auth/local.rs`), called
first by `Auth::recheck`:

- **Keys:** fetched from the configured issuer: discovery
  (`/.well-known/openid-configuration`, whose `issuer` must be the
  configured one) for `jwks_uri`, else `/auth/jwt/jwks`. Only Ed25519 keys
  (`kty: OKP`, `crv: Ed25519`, `alg` `EdDSA` or absent, `use` `sig` or
  absent) are kept, public parts only, in `issuer-keys.json` in the
  server's data folder, so a Drive restarted offline still checks tokens.
  They're fetched again when the JWKS's `max-age` has passed (between 1
  minute and 1 hour; an hour without one), in the background while the
  kept ones are still used, and right away when a token names a `kid` that
  isn't known. Never more than once a minute either way. A failed fetch
  keeps the old keys (a fetch that works replaces them: the issuer drops
  old keys on purpose).
- **Checks:** a device statement (`typ: device-statement+jwt`) and
  `alg: none` are refused outright. The algorithm comes from the key, never
  the header: a token naming a listed Ed25519 `kid` with any `alg` but
  `EdDSA` (HS256 keyed with the public key, say) is refused. Then the
  Ed25519 signature (`ring`), `iss` equals the issuer, `aud` is (or
  contains) `architect-auth`, `token_use` is `access`, `sub` is set, `exp`
  and `iat` are present, and `exp`, `nbf` and `iat` hold with 60 s of
  clock skew. A device statement fails `aud` and `token_use` as well,
  whatever its header says.
- **Same decisions:** the slugs in `orgs` become `Principal::orgs`, and
  `email` (else `name`, else `sub`) `Principal::who`, the same
  `Principal { who, orgs }` the issuer's answer gives, so every permission
  check stays as it is. Roles aren't used by any decision today (they're
  shown in an org's member list, which still comes from the issuer), so
  `role` isn't read. `client_id` isn't checked either: `organization/list`
  accepts every first-party client's token today, and only those carry
  `orgs`.
- **Fallback:** a token the local check can't decide goes through the
  issuer check, so nothing that worked stops working: not a JWT, signed
  `HS*` under a `kid` that isn't an Ed25519 key (tokens from before the
  switch), an `EdDSA` token whose `kid` isn't listed even after a fetch,
  no keys at all, and a verified token without `orgs` (a third-party
  client's, which the issuer refuses as before). A token the local check
  *refuses* (bad signature, wrong `iss` or `aud`, expired, wrong
  `token_use`, `alg: none`) is refused without asking, logged once a
  minute per token (`auth.outcome = refused`, `auth.checked = here`).
- **Offline:** with keys on disk and no issuer, a valid token that hasn't
  expired is accepted, and an expired one is refused. The issuer is needed
  only to sign in and to refresh.
- **Staleness:** a token checked here can't see a removed member or a
  revoked sign-in until it expires: the access token lifetime
  (`AUTH_OIDC_ACCESS_TOKEN_TTL_SECONDS`, 15 minutes) bounds it.

## Devices (phase 2b, #183, implemented)

People's tokens are for apps. Drives trust each other through **device
keys**: each Drive's iroh key, vouched for by the account.

- **The statement.** After sign-in, each Drive asks the issuer
  (`POST /auth/devices/statement`, `{"public_key": <its iroh key>}`, its
  session as `Bearer`) to vouch for its key. The answer is a JWT signed
  with the same Ed25519 keys as access tokens: `typ:
  device-statement+jwt`, `aud: fts-device`, `token_use: device`, `sub`,
  `orgs`, `cnf.jwk` = the key, 24 h. It is kept in the device's folder
  (`device-statement.json`, mode 600) and asked for again at half its
  life; while the issuer can't be reached the last one is presented
  until it runs out (`vouch::keep`). The issuer is the config's `issuer`
  (written by `drive sign-in`), else the server's `--issuer`, else the
  node's (`/orgs`). `sign-out` deletes the statement.
- **The exchange.** Statements travel over their own iroh protocol,
  `drive/device/1`, open to anyone: one stream, each side sends
  `{"statement": …}` and the acceptor answers with its own, but only to a
  peer it lets in (a statement says which account and orgs a device is
  of). An acceptor with no statement for a peer asks it back over that
  protocol (to the connection's own address), so every dialer (files,
  documents, the apps protocol, kache, the graph) is checked without its
  protocol changing.
- **What is checked** (`drive_node::auth::device`, every connection the
  agent's endpoint accepts, `vouch::Door`): the signature against the
  cached JWKS (`issuer-keys.json` in the device's folder; offline too), the
  algorithm from the key (`EdDSA` only), `typ`, `aud`, `token_use`, `iss`,
  `exp`/`iat`/`nbf` with 60 s of skew, `cnf.jwk` an Ed25519 key **equal to
  the endpoint id iroh authenticated the connection as**, and the account:
  this Drive's own `sub`, or a member of the space's org. The org is the
  one the node checks a signed-in person against for that space
  (`auth::device::org_of_space`: the org of its registry document,
  `<space>/drive:space`), so device trust and sign-in never disagree.
  `--space-org cody=codywright` only renames old documents once; after it
  the space is `codywright`. Anything else is refused.
- **Revocation.** `drive device revoke NAME` (or an endpoint id) puts the
  device's key on the space's deny list (`denied` in the registry). A
  denied key is refused whatever it presents, and is no longer let in by
  id. A statement can't be recalled at the issuer (it lasts 24 h), so the
  deny list is what stops a lost device; sign its session out at the
  issuer too, since a session still reaches a node over the websocket.
- **Transition.** A peer that presents no statement (an older Drive, the
  node's fetcher, which accepts nothing) is let in by id as before, if it
  is in the registry (a device's `iroh`, or `nodes`), and logged once an
  hour (`device.outcome = by-id`). Once a device holds a statement it
  publishes the `device-statement` capability in its registry entry
  (`capabilities`; `drive_proto::cap::DEVICE_STATEMENT`), and from then on
  every Drive lets it in **only** with a valid statement (strict). A peer
  that didn't answer for its statement isn't asked again for ten minutes.
- **Joining.** A device that is signed in as a member joins its space
  with no pairing code: `drive sign-in --node … --space … --name …` (the
  account approves the device-code link, wherever it is), then `drive join
  --node … --space … --name …`. `join` waits for the space's registry (a
  fresh device has none until the node sends it; two minutes, then it
  says the node did not send it), holds a current statement for this device's iroh
  key (the one its agent serves with, `transfer/iroh.key`; asked of the
  issuer with the session when the agent hasn't yet), and adds the device
  to `devices` with its `iroh` endpoint id, kind and OS, approved by
  `account:<sub>` (a device id says a device approved it, this says the
  account did). The rule is the one that lets a peer in
  (`joining::admit`, `Policy::of_space`): the statement names this key, is
  current, and its account is a member of the space's org; the account's
  own `sub` doesn't count, since it is the one asking. A key on the deny
  list is refused, whoever vouches. A key the registry already lists is
  never listed twice (the same device joining again changes nothing; an
  entry its agent half-wrote by publishing its endpoint before the join is
  completed). `join` reports success only after the node says it holds
  everything the device has of the registry (it joins the registry again
  and reads the node's version in the answer: nothing of the registry is
  downloaded, and a space's registry can be a hundred megabytes). Refused with a reason: not signed in
  (no session for that `--node`), no statement (the issuer won't vouch),
  an expired or another key's statement, an account outside the org, a
  denied key. The node needs nothing new: its rule (`Rooms::may_write`) is
  that only a member of an org changes its registry, so a signed-in member
  may write its own entry and a person outside the org, or a connection
  with no sign-in, may not.
  `drive join --code` still works as before (it now also waits for the
  registry before looking the code up), and `drive invite` prints a code
  only once the node holds it.
- **Roles** aren't used yet: every device of the account or org may sync
  and fetch, as today.

What's left: nodes have no statement (they are let in by id, from
`nodes`); a revoked device can still edit its own copy of the registry,
but no Drive lets it in to sync that edit.

## Sessions

`drive sign-in` keeps the account's session in the device's `config.json`
(mode 600): the `token`, its `issuer`, when it began (`token_since`) and
when it ends (`token_expires`). A running agent renews it, so a machine
that is on now and then stays signed in (`crates/drive-agent/src/session.rs`).

- **When.** From half of the session's own life on (15 days before its end
  when the config doesn't say when it began), looked at when the agent
  starts and every 10 minutes: `POST /auth/refresh` at the issuer. The
  answer is a new session; the old one has ended.
- **One at a time.** The process that asks holds `renew.lock`; the others
  on the device read the new session from `config.json` and reconnect with
  it. The file is replaced whole, under `config.lock`.
- **A lost answer.** The issuer gives the same new session again for 2
  minutes, and refuses the old one after that. A try without an answer is
  repeated after 5, 10, 20 and 40 seconds, then ever less often, up to
  every 10 minutes; however long the issuer was away before, the first
  answer that is lost starts this over. It is logged once.
- **A disk that is full.** The issuer is not asked while the answer could
  not be saved, except in the session's last day. A new session that still
  can't be saved is used from memory, and saving it is tried again. Until
  then an agent that stops loses it, and the device needs a sign-in.
- **The node refuses it.** The issuer is asked whatever the clock says, at
  most every 10 minutes: it renews the session, or says that it has ended.
- **No issuer saved** (a sign-in by an older Drive): the agent takes the
  one the node names (`/orgs`).
- **Ended.** The token is removed and `token_expires` stays: `drive status`
  says since when, and to run `drive sign-in`. The end of each device's
  session is in the registry too (`session_ends`, and `session_due`: when
  it is to be renewed; ms, on the device's entry), written by the device
  when it changes. A session the issuer ended while the device was away
  shows only from the end it had. The app, `drive devices`
  and the MCP `devices` tool say "signed out since" of a device that is
  away and whose session is over.

A native app renews its own tokens (`drive_dioxus::auth`) every time they
are about to run out. Opened while the issuer or the node does not answer,
it shows this device's copies and goes on trying.

A token is never logged or shown.
