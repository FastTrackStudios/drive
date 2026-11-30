# Sign-in checks

How a Drive decides who a request or a connection is, what happens when
the issuer (`auth.fasttrackstudio.app`, server code in
FastTrackStudios/auth) cannot be reached, and how each Drive checks tokens
itself (#215, phase 2).

**Status:** the issuer signs access tokens with Ed25519 and puts `orgs` in
them (FastTrackStudios/auth#6). Each Drive checks those tokens itself
([Checked here](#checked-here-phase-2a-implemented), implemented in
`crates/drive-node/src/auth/local.rs`). The issuer check below is now the
fallback for the tokens that can't be checked here. Device statements
(phase 2b) are not implemented in Drive yet.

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

## Devices (phase 2b, #183)

People's tokens are for apps. Drives trust each other through **device
keys**: each Drive's iroh key, vouched for by the account.

- **Where it's signed:** after sign-in, the Drive asks the issuer to sign a
  statement, `{ device iroh key, account (sub), orgs and roles, iat, exp }`,
  with the same asymmetric key set (a JWT, or a signed record with a `kid`
  from the JWKS). Ask for it again before it expires, and when the device
  joins or leaves an org.
- **What peers check:** in the iroh handshake, the other side presents its
  statement. The peer checks the signature against its cached JWKS, that
  the statement names the key the connection is actually from (iroh's
  authenticated node id), that it hasn't expired, and that the account or
  one of its orgs is the same as this Drive's. A device of another account
  is refused. Updates are accepted only when the statement gives the role
  they need.
- **Still needed:** an issuer route that signs device keys, and revocation
  for a lost device: short-lived statements, plus a deny list carried in
  the replicated registry.
