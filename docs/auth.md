# Sign-in checks

How a Drive decides who a request or a connection is, what happens when
the issuer (`auth.fasttrackstudio.app`, server code in
FastTrackStudios/auth) cannot be reached, and what has to change for each
Drive to check tokens itself (#215, phase 2).

## Today

A browser or app signs in with the issuer (OIDC code flow, PKCE, client
`drive`) and sends its **access token** to the Drive: as a `Bearer` on HTTP,
as the `drive_token` cookie, and in the sync handshake.
`drive_node::auth::Auth::recheck` (`crates/drive-node/src/auth.rs`) then:

1. takes a connection from this computer itself (loopback, not proxied, no
   token) as `this computer` with every permission, and lets everyone in
   when the Drive has no issuer (development);
2. asks the issuer which orgs the token's person is in
   (`POST /auth/organization/list`) and who they are (`GET /oauth2/userinfo`),
   and keeps the answer for a minute;
3. remembers a refused token for a minute, so it isn't asked about (or
   logged) again;
4. when the issuer can't be reached, tries once more after 250 ms. A token
   it accepted in the last **15 minutes** is still taken, never past the
   token's own `exp`. Any other token is *unknown*: a new request is
   refused, and a live connection keeps going until the issuer answers.

A person may read and write the documents of their orgs, and the projects
other orgs shared with one of them. So the issuer is needed for every new
token and again every minute: a Drive that has been offline for more than
15 minutes signs everyone out except this computer itself.

## Why a Drive can't check tokens itself yet

The owner's decision (#215): *each Drive verifies tokens itself with the
issuer's published keys, cached so it works offline until they expire; the
issuer is only needed to sign in and refresh.* Two things the issuer does
today prevent that:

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

## What the issuer needs (FastTrackStudios/auth)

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

## What each Drive will do then (phase 2a)

- **Keys:** fetch discovery and the JWKS from the configured issuer, and
  keep them on disk in the server's data directory, so a Drive restarted
  offline still checks tokens. Refresh them on a schedule (hourly), and at
  most once a minute when a token names a `kid` that isn't known.
- **Checks:** the signature, against a key whose `kid` and `alg` match. The
  allowed algorithms are only those the JWKS keys name and only asymmetric
  ones: `none` and every `HS*` are refused outright. Then `iss` equals the
  issuer, `aud` and `client_id` are the Drive client, `token_use` is
  `access`, and `exp`/`nbf` hold with 60 s of clock skew. A token is never
  taken past its `exp`, whatever the issuer said of it before.
- **Same decisions:** the token's `orgs` and `email` become the same
  `Principal { who, orgs }` the issuer's answer gives today, so every
  permission check stays as it is.
- **Fallback:** a token the local check can't decide (no key with its `kid`
  even after a refresh, or no keys at all) goes through today's issuer check,
  so nothing that works today stops working. A token the local check
  *refuses* (bad signature, wrong `iss`/`aud`, expired, `alg: none`) is
  refused without asking.
- **Offline:** with keys on disk and no issuer, a valid token that hasn't
  expired is accepted, and an expired one is refused. The issuer is needed
  only to sign in and to refresh.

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
