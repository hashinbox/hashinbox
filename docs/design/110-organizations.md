# 110: Organizations, one server for self-hosted and cloud

Status: the server's part (steps 1 to 7) is built, on top of PRs #42, #43, #44, #47 and #48. The Node app is not.

In short:

- The same binary runs self-hosted and in the cloud. One flag, `--multitenant`, is the whole difference.
- `/api/org/...` works in one organization. `/api/...` is above organizations.
- Self-hosted, the organization is always `default`. Multitenant, it is the request's `X-Org` header, set by Caddy.
- A user is one person with one login. What they may do is kept twice: on the user (everywhere) and on their `organization_user` row (in one organization).
- Everything belongs to an organization, except the app itself, market prices, cleanup and people.
- The Node app and the server share one Postgres database.

## Who serves what

| Address | Served by | For |
|---|---|---|
| `hashinbox.com/console` | Node app | every user: their organizations, billing, profile |
| `hashinbox.com/admin` | Node app | hashinbox's own admins |
| `hashinbox.com/api/...` | `apps/server`, no `X-Org` | login, the user, everything above organizations |
| `x.hashinbox.com/...` | `apps/server`, `X-Org: x` | organization `x`: its dashboard and API |
| a self-hosted address | `apps/server` | all of it, with one organization |

```mermaid
flowchart LR
    B[Browser or API client] --> C[Caddy]
    C -->|hashinbox.com/api| S[apps/server]
    C -->|"x.hashinbox.com + X-Org: x"| S
    C -->|hashinbox.com| N[Node app]
    S --> P[(Postgres)]
    N --> P
```

## The API

One schema everywhere. The dashboard and the generated clients use the same paths self-hosted and in the cloud.

**In an organization: `/api/org/...`.** Needs an organization and a caller who may act in it.

| Path under `/api/org` | Today |
|---|---|
| `wallets`, their indexes, tags, legs and transactions | `/v1/wallets...` |
| `networks`, their nodes, routes, blocks and transactions | `/v1/networks...` |
| `triggers` and their runs | `/v1/triggers...` |
| `assets` | `/v1/assets` |
| `jobs`, `logs`, `logs/stream`, `logs/targets`, `stats` | the same under `/v1`, this organization's only |
| `settings` | `/v1/settings` |
| `users`: its users | `/v1/users` |
| `keys`: the caller's keys in it | `/v1/user/keys` |
| `/api/org` itself: id, name, public settings; no login needed | part of `/v1/version` |

**Above organizations: `/api/...`.**

| Path under `/api` | Who |
|---|---|
| `session`: log in, read, log out | anyone |
| `version`, `logs/messages` | anyone |
| `user`, `user/2fa`, `user/recovery`: the caller, and the organizations they are in | any logged-in user |
| `markets`, their candles | any logged-in user |
| `logs`, `logs/stream`, `logs/targets`, `jobs`, `jobs/{id}`, `stats`: everything, filter with `?org=x` or `?org=none` (not one job) | a scope on the user |
| `markets/{name}`: turn a feed on or off | a scope on the user |
| `users`: every person, read only | a scope on the user |

- `/health` and `/openapi.json` stay where they are. `/health` is public, so it reads the networks of `default` alone: a tenant's dead node neither shows there nor takes the server down.
- `/v1` goes. Nothing is released, so there is no old path to keep.
- `/api/org/logs` never shows a row without an organization. `/api/logs` is the only place that does.

## Which organization

One middleware, on `/api/org` only:

| Mode | `X-Org` | Organization |
|---|---|---|
| single | none, or `default` | `default` |
| single | anything else | 400: someone forgot `--multitenant` |
| multitenant | a known id | that one |
| multitenant | none | 400 |
| multitenant | unknown | 404 |

- The header holds the organization's id, which is also its subdomain: `acme`.
- `X-Org` says *where*, never *who*. Forging it gains nothing: the login is still checked against that organization.
- No code outside this middleware asks which mode it is in, apart from the short list under "What the flag changes".

This removes most of #42: `organization.domain`, the `*` row, host parsing, `normalize_host` and `pick`. Which host is which organization is Caddy's business.

### Caddy

```caddy
hashinbox.com {
	handle /api/* {
		reverse_proxy server:8080 {
			header_up -X-Org
		}
	}
	handle {
		reverse_proxy node:3000
	}
}

*.hashinbox.com {
	tls {
		dns <provider>
	}
	reverse_proxy server:8080 {
		header_up X-Org {labels.2}
	}
}
```

- `header_up X-Org` replaces whatever the client sent. `{labels.2}` counts from the right: `com` is 0, `hashinbox` 1, `acme` 2.
- One certificate for `*.hashinbox.com` needs a DNS challenge, so a Caddy build with the DNS provider's plugin.
- The server listens where only Caddy reaches it.
- **No path rewriting.** `x.hashinbox.com/api/logs` could be rewritten to `/api/org/logs`, but then the paths differ between self-hosted and cloud, and the dashboard, the docs and five clients would each need to know. With `X-Org` alone they do not.
- The website already has its own `/api/health` and `/api/openapi`. They move, because `hashinbox.com/api` is now the server's.

## Users and scopes

### Two places a scope is held

| Held in | Counts in | Example |
|---|---|---|
| `user.scopes` | everywhere | an admin who reads all logs |
| `organization_user.scopes` | that organization only | acme's accountant, who sees wallets |

A caller may do what either one allows:

```
on /api/org/...   user.scopes + this organization's organization_user.scopes
on /api/...       user.scopes
```

### Names follow the path

Today a scope is named after its route: `wallets` is `com.hashinbox.wallets`. The same rule, with the new paths:

| Route | Scope |
|---|---|
| `/api/org/wallets` | `com.hashinbox.org.wallets` |
| `/api/org/logs` | `com.hashinbox.org.logs:read` |
| `/api/logs` | `com.hashinbox.logs:read` |
| `PATCH /api/markets/{name}` | `com.hashinbox.markets` |

Scopes are a tree and a scope covers everything under it, so the roles need no new code:

| Person | `user.scopes` | `organization_user.scopes` |
|---|---|---|
| Superadmin | `com.hashinbox` | none needed |
| Cloud support, reads logs and jobs | `com.hashinbox.logs:read`, `com.hashinbox.jobs:read` | none |
| Owner of acme | none | `com.hashinbox.org` in acme |
| Accountant at acme | none | `com.hashinbox.org.wallets:read` in acme |
| Self-hosted owner | `com.hashinbox` | `com.hashinbox.org` in `default` |
| Just registered | none | none: `/console` only |

Rules:

1. `organization_user.scopes` and a key's scopes may only be `com.hashinbox.org` or below. Checked where they are written.
2. Nobody gives a scope they do not hold there. As today (`auth::narrowed`).
3. An organization's admin may create a new person, but never change an existing one: no name, email, password or `user.scopes`. Only what they may do in the organization.
4. On `/api/org`, a caller who is not in the organization and holds nothing under `com.hashinbox.org` on the user gets 404, as for an organization that is not there. Nor can they log in there: a login naming an organization (`X-Org`) that is not theirs answers as a wrong password does. A login naming none is for every organization they are in.

**A superadmin can spend every tenant's money.** `com.hashinbox` covers `org.wallets` everywhere. That is right for a self-hosted owner. In the cloud, give daily admin work narrower scopes and keep the full one for one or two people.

`/admin` opens for a user with any scope of their own. Each page asks for its own scope, as the dashboard does.

### Tables

```sql
CREATE TABLE organization (
    id         TEXT COLLATE "C" PRIMARY KEY,  -- also its subdomain; never changes
    name       TEXT NOT NULL,                 -- shown; may change
    created_at BIGINT NOT NULL,
    CHECK (length(id) BETWEEN 1 AND 63 AND id ~ '^[a-z0-9]([a-z0-9-]*[a-z0-9])?$'),
    CHECK (id NOT IN ('www', 'api', 'admin', 'console', 'docs', 'mail', 'market', 'none', 'prune'))
);

CREATE TABLE "user" (
    id             TEXT COLLATE "C" PRIMARY KEY,
    email          TEXT COLLATE "C" NOT NULL UNIQUE,
    name           TEXT NOT NULL,
    password_hash  TEXT,
    recovery_hash  TEXT,                       -- of their 12 words; NULL: none made
    scopes         TEXT NOT NULL DEFAULT '{}' CHECK (scopes IS JSON),   -- everywhere
    session_secret BYTEA NOT NULL                                       -- 32 bytes
        DEFAULT decode(replace(gen_random_uuid()::text || gen_random_uuid()::text, '-', ''), 'hex'),
    invalidated_at BIGINT,
    disabled_at    BIGINT,
    created_at     BIGINT NOT NULL
);

CREATE TABLE organization_user (
    org_id      TEXT COLLATE "C" NOT NULL REFERENCES organization (id),
    user_id     TEXT COLLATE "C" NOT NULL REFERENCES "user" (id),
    scopes      TEXT NOT NULL CHECK (scopes IS JSON),                    -- here only
    disabled_at BIGINT,
    created_at  BIGINT NOT NULL,
    PRIMARY KEY (org_id, user_id)
);
```

`session_secret` and `invalidated_at` move from `organization_user` (#44) back to the user. See the next part.

## One login

Today, with #44, a session is signed with a secret per organization, so a login at `hashinbox.com` is worth nothing at `x.hashinbox.com`. The console needs the opposite: log in once, open any of your organizations.

- A session says **who**, signed with the user's own secret. It names no organization.
- **What** they may do is read on every request: the user and, on `/api/org`, their `organization_user` row. One query, as today.
- So removing a user from an organization, or narrowing their scopes, works on their next request.
- A session may ask for fewer scopes than the user has, as today. The claim becomes optional: without it, the session follows the user's scopes. When the user loses a scope it claims, the session goes on without it (403 where it is needed).

**Browsers use a cookie:** `HttpOnly`, `Secure`, `SameSite=Lax`. `Secure` needs https, or `localhost` in most browsers: a self-hosted dashboard on plain http at another address does not stay logged in.

| Mode | Cookie's domain |
|---|---|
| single | this host only |
| multitenant | `hashinbox.com`, so every subdomain gets it |

- API clients and keys keep `Authorization: Bearer`. The cookie wins when both are sent.
- Every subdomain serves only our own dashboard. If tenants could ever publish their own pages there, those must live on another domain, or they would receive this cookie.
- `SameSite=Lax`: another site cannot send a change with the cookie.
- A refused cookie is a 401, as any bad token, and the answer empties it: no script of the page can.
- The renewed session comes back as a cookie too. No token is read from a URL (`?token=`) any more.

**Keys stay in one organization.** A key's session works only with its organization's `X-Org`, and never on `/api/...` outside `org`.

### The recovery passphrase is the user's

Twelve words that sign one person in, like a wallet's seed. Each user makes their own; it works the same in both modes.

Today it is one setting for the whole organization and signs in as **any** of its users. With shared users that would let acme's passphrase open a person's other organizations. So it moves from `setting` to `user.recovery_hash`.

- Log in with email and the words, in place of the password: `POST /api/session`, as today. If two-factor is on, its code is still asked.
- The email stays, because only a hash of the words is kept, and a hash cannot be searched for.
- `PUT /api/user/recovery` sets or replaces it, `DELETE` removes it. Both ask for the current password or the current words, so a stolen session cannot leave itself a way back in.
- The words are made in the browser and shown once, as today. Replacing them ends the user's sessions, as a new password does.
- A session opened with the words may set a new password. That is what they are for. (#44 allows it in `default` only; that rule goes.)
- Nobody else can set, see or remove it, an organization's admin included.
- The setting `recovery_passphrase` and the scope `recovery` go. In `--config` it moves from `settings` to `root`.

**Not in this design:** invitations, and how an organization is created. Adding a user works as today: an admin creates a new person in their organization, and an email that already exists answers 409. `migration` makes `default`, with today's networks and nodes.

**The first user** is made as today, by the first visitor or `--config`, the same in both modes. While the database has no user at all, the first one gets `com.hashinbox` on the user and `com.hashinbox.org` in the request's organization. The cloud is set up once, before it is opened to anyone.

## What belongs to an organization

| | Tables | `org_id` |
|---|---|---|
| Theirs | `network`, `network_asset`, `network_index`, `network_endpoint` (its routes, stats and failures follow it), `block`, `transaction`, `leg`, `wallet`, `wallet_index`, `transaction_index`, `trigger`, `trigger_run`, `setting`, `user_key` | always |
| Mixed | `q`, `log` | empty only for the server's own |
| Nobody's | `market`, `market_candle_1h`, `user`, `user_2fa` | no column |

**Keys are `(org_id, id)`**, as #47 does for triggers. Ids stay as they are, `ethereum.mainnet.0xabc`, so the API does not change. Two organizations can both watch the same address, but only one can keep its key on a network (`wallet_key`): two spending from it would take each other's nonces.

**Each organization has its own networks and nodes**, and reads the chain through them. In code: one `base::Container` and one `Stores` for each organization. The SDK's stores ask by network; the organization is a field of `Stores`. `sdk/base` should not need to change. The server builds an organization's container the first time a request or a job names it. At start that is at once: each of its networks has an index job.

This costs one read of the chain, and one copy of its blocks, per organization and network. It is what makes an organization's nodes, balances and failures its own.

**Every organization starts with today's networks, assets and nodes**, all enabled, `default` too: a trigger on `organization` in `init.sql` makes them as its row is inserted. Whoever inserts the row needs no right on those tables, so the Node app's role has none.

### Jobs

- `q.org_id`: set for `index`, triggers and payments; empty for `market` and `prune`.
- The organization becomes the first segment of today's topics. The queue itself does not change.

| Kind | Today | New |
|---|---|---|
| index | `index:{chain}:{network}` | `acme.index:{chain}:{network}` |
| triggers | `{chain}:{network}` | `acme.{chain}:{network}` |
| payments | `{chain}:{network}.{address}` | `acme.{chain}:{network}.{address}` |
| market, prune | `market`, `prune` | the same |

Without it, two organizations on one network would share one index job, and one's payments would wait for the other's. An id holds no dot, so the first segment is always the organization. No organization may be called `market` or `prune`: both join the reserved ids, and so does `none` (`?org=none`).

### Logs

One rule replaces the `TENANT` list of #48: **an entry belongs to the organization its request or job runs in.**

- The `/api/org` middleware and the job executor (from its job's input) put `org` on their span. Every event inside gets it, whoever wrote it.
- Outside a job the prune keeps the newest 10 000 entries of each network of each organization, and of each organization outside a network: a failing node never pushes out what its users did.
- Without one: `app.*`, `market.*`, and `job.run` of `market` and `prune`.
- Also without one: a request outside `/api/org`, such as a login. It carries the `user`. A login is no organization's: the person may be in several.

| Event | `org_id` |
|---|---|
| `node.*`, `endpoint.*`, `network.*`, `rpc.*` | the node's organization |
| `index.*`, `send.*`, `trigger.*`, `job.run` | the job's |
| `setting.changed`, `auth.key.*`, `auth.denied` on `/api/org` | the request's |
| `auth.login.*`, `auth.2fa.*` | none |
| `api.error` | the request's, or none |
| `app.*`, `market.*` | none |

- `api.error` holds internal error text. In multitenant mode `/api/org/logs` leaves out its `error` field; `/api/logs` shows it.
- Failed logins move out of an organization's log. An organization that wants to see who logged in needs something new: see the open questions.

`Visibility` goes. The two routes ask for different things, and `default` is no longer special:

```rust
/// Whose rows a read takes.
pub(crate) enum Rows {
    /// One organization's: every `/api/org` route.
    Of(OrgId),
    /// The server's own: `?org=none`.
    Server,
    /// All: `/api/logs`, `/api/jobs`, `/api/stats`.
    All,
}
```

## The Node app and the database

Both apps use one database. Each table has one owner:

| | Server | Node app |
|---|---|---|
| Creates the tables | all in `init.sql` | its own, in schema `console` (billing, plans) |
| Registers a user | first user only | yes: inserts into `"user"` |
| Checks a password, 2FA; makes a session | yes | no: its form posts to `/api/session` |
| Shows wallet counts and the like | | reads a view, `organization_stats` |
| Wallets, payments, nodes | yes | never |

- Login has one implementation. `hashinbox.com/api` is the console's own origin, so its form posts there and the cookie is set for both.
- For a page rendered on its server, the Node app passes the cookie on to `GET /api/user` and gets the person and their organizations.
- `/admin` pages call `/api/logs`, `/api/jobs` and the rest from the browser, with the same cookie.

**The Node app must not connect as the database's owner.** The database holds wallet private keys (`wallet.secret`) and key secrets. Whoever sets up the cloud gives it a role of its own; `init.sql` makes none.

- `organization_stats`: `org_id`, `users`, `networks`, `wallets`, `triggers`.
- What it must get right: `id` is a uuid v7, `password_hash` is argon2id in PHC text, times are Unix ms. A reset sets `invalidated_at` with the new password.

## What the flag changes

```
hashinbox serve                               # one organization, as now
hashinbox serve --multitenant hashinbox.com   # HASHINBOX_MULTITENANT
```

| | single | `--multitenant <domain>` |
|---|---|---|
| Organization | `default` | `X-Org` |
| Cookie | this host | `<domain>` |
| `api.error` text in `/api/org/logs` | yes | no |

- One flag that carries the domain: the mode and the cookie's domain cannot disagree.
- `serve` refuses `--multitenant` with `?embedded=`.
- `migration` always makes `default`. Multitenant, it is an organization like any other.
- Multitenant does not need the Node app: the server's own dashboard has the login page.

**Self-hosted dashboard.** The owner holds both kinds of scope. The dashboard reads `/api/logs`, `/api/jobs` and `/api/stats` when the user may, else the `/api/org` ones. So the owner keeps seeing everything on one page, as now. A tenant's user sees their organization's, on the same page.

## What this does to the PRs

| PR | Keep | Change |
|---|---|---|
| #42 | the table, the middleware's place, `OrgId` | `domain` and host parsing go; `X-Org` comes; add `name` |
| #43 | `setting (org_id, key)` | the `recovery_passphrase` setting goes: it is the user's |
| #44 | `user` and `organization_user` | session secret and `invalidated_at` back on `user`; add `user.scopes` and `user.recovery_hash`; one cookie |
| #47 | triggers' keys, the `org` filters | `(org_id, id)` for wallets too; the 409 for another organization's address goes |
| #48 | `log.org_id` and its index | `TENANT` and `Visibility` go; `q.org_id` comes |

## Steps

Each is one PR and keeps self-hosted working.

1. Paths: `/api/org/...` and `/api/...`, scopes renamed, dashboard and clients regenerated. No tables.
2. `organization` with the middleware: `default`, or `X-Org` with `--multitenant`. (#42, #43)
3. Users: `user.scopes`, `organization_user`, one session, the cookie, the passphrase for each user. (#44)
4. `org_id` on networks, assets, nodes and index positions; a container for each organization.
5. `(org_id, id)` on wallets, blocks, transactions, legs and indexes, and `org_id` on jobs: today a payment's organization is found by its wallet's address, which no longer names one. (#47)
6. `org_id` on logs; `/api/logs`, `/api/jobs`, `/api/stats` for all. (#48)
7. `organization_stats`, the Caddyfile. Then the Node app can start.

Do not run two tenants before step 6. Every step needs a fresh database.

## Tests

- Every `/api/org` route, called as a user of another organization: 404. Generated from the OpenAPI document, so a new route cannot be missed.
- Every `/api/...` route with a scope, called as an organization's owner: 403.
- Two organizations with the same address, network and trigger id: nothing of one shows in the other.
- A single-mode server refuses `X-Org: acme`.
- One login, two organizations: both open; removed from one, that one answers 404 and the other still works.
- One user's words do not sign in another user, in the same organization or not.
- A key used with another organization's `X-Org`: 401.
- `/api/org/logs` never returns a row without `org_id`.
- The self-hosted suite passes unchanged apart from paths.

## What was tried

| Tried | Result |
|---|---|
| Caddy 2: `acme.hashinbox.com`, client sends `X-Org: evil` | the server gets `acme` |
| `hashinbox.com/api/...`, client sends `X-Org` | removed |
| `a.b.hashinbox.com` | not routed |
| Postgres 18: two organizations, one address, key `(org_id, id)` | both kept |
| user and `organization_user` in one read | two primary key lookups |

Not tried: wildcard certificates, and `docs/Caddyfile.example` as a whole. HTTP only, on one machine.

## Open questions

1. **An organization's id never changes.** It is the subdomain and is in every key. Is a changeable `name` enough, or must customers be able to rename the subdomain?
2. **`hashinbox.com` or `hashinbox.cloud`?** The console prototype shows `upcomers.hashinbox.cloud`. The design works with either, but the shared login needs the console and the organizations under one domain.
3. **Team and billing.** The prototype has an account above organizations, with its own team, and says each organization has "its own users". Here a user is shared, and an account would only be the Node app's, for billing. Is that right?
4. **Logins in an organization's log?** A login is no organization's now. Should acme see when its users first open it?
5. **Node URLs in the cloud.** A tenant types a URL and our server calls it. Refuse private addresses in multitenant mode?
