<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/hashinbox-logo-dark.svg">
    <img src="docs/assets/hashinbox-logo-light.svg" alt="hashinbox" width="360">
  </picture>
</p>

<p align="center">
  <a href="https://github.com/hashinbox/hashinbox/actions/workflows/ci.yml"><img alt="ci" src="https://github.com/hashinbox/hashinbox/actions/workflows/ci.yml/badge.svg?branch=main"></a>
  <img alt="Rust 1.91+" src="https://img.shields.io/badge/rust-1.91%2B-000000?logo=rust">
  <img alt="Bitcoin" src="https://img.shields.io/badge/Bitcoin-000000?logo=bitcoin&amp;logoColor=white">
  <img alt="Ethereum" src="https://img.shields.io/badge/Ethereum-000000?logo=ethereum&amp;logoColor=white">
  <img alt="Solana" src="https://img.shields.io/badge/Solana-000000?logo=solana&amp;logoColor=white">
</p>

## What is it?

If you want to receive crypto, even from just a few customers, you need tools to manage your payment flows.

- You need to index wallets, track balances through blocks and understand the finality of transactions.
- You most likely want to give each customer a wallet and know how much they sent.
- Receiving USDT/USDC from customers means prefunding wallets with gas and sweeping them.
- You probably want to integrate it with your existing platform.
- What about sending funds? Tracking UTXOs, or guaranteeing that money doesn't get stuck, can be tricky.
- You most likely don't want to rent a server farm or run your own nodes.
- What about forwarding to cold storage? Nobody wants money sitting in hot wallets.
- Self-custodied, self-hosted, self-responsible.

hashinbox aims to solve all of these problems. We don't want third parties holding our funds.

<p align="center">
  <img src="docs/assets/screenshot.png" alt="hashinbox: a wallet's balances and its legs" width="900">
</p>

## Install

Needs Rust 1.91 or newer.

```bash
git clone git@github.com:hashinbox/hashinbox.git
cd hashinbox
cargo run --locked --release -p hashinbox -- serve --bind 127.0.0.1:3000
```

Open <http://127.0.0.1:3000/>. The first start creates `.data/hashinbox.db`, and the
dashboard asks for the first account.

To skip that step, preset the first account with `HASHINBOX_CONFIG`, as inline JSON or the path
of a JSON file:

```bash
HASHINBOX_CONFIG='{"root":{"email":"ops@shop.io","name":"Ops","password":"change-me"}}' \
  cargo run --locked --release -p hashinbox -- serve
```

## Docker

```bash
docker run -p 8080:8080 -v hashinbox:/data ghcr.io/hashinbox/hashinbox:latest
```

All data lives in the database `/data/hashinbox.db`, inside the volume `hashinbox`. Keep the
`-v hashinbox:/data`: without it, removing the container deletes the database, wallets and keys
included. Back up the volume, not the container.

## Options

Each flag of `serve` has an env fallback:

- `--db` (`HASHINBOX_DB`): the SQLite file, default `.data/hashinbox.db`; image: `/data/hashinbox.db`.
- `--bind` (`HASHINBOX_BIND`): default `127.0.0.1:8080`; image: `0.0.0.0:8080`, port 8080.
- `--tls-terminated-upstream` (`HASHINBOX_TLS_TERMINATED_UPSTREAM`): allows a non-loopback bind;
  the image runs with it.
- `--config` (`HASHINBOX_CONFIG`): the first-account preset; `--log-level` (`HASHINBOX_LOG_LEVEL`).
- Image: volume `/data`, uid 10001; health check `GET /health`.

## Develop

```bash
cargo run -p hashinbox -- serve       # the API on 127.0.0.1:8080
cd apps/server/ui && npx vite         # the dashboard, proxying the API
```

Open <http://localhost:5173/>.

### PostgreSQL initialization

The default build remains SQLite. The `pg` build currently supports initialization,
settings and the market catalogue, not `serve`. `migration` initializes an empty
database/schema; it does not upgrade or reseed existing data.

By default, PostgreSQL has separate 5-second deadlines for waiting for a pool
slot and for opening and setting up a new connection, not one 5-second total
checkout budget. Neither limits queries after the pool lends the connection.

For manual initialization, create an empty PG database named `hashinbox_init`
with your local PostgreSQL role, then run:

```bash
HASHINBOX_DB='postgresql://localhost/hashinbox_init?sslmode=disable' \
cargo run -p hashinbox --no-default-features --features pg -- migration
```

For model tests, create a separate empty, disposable database named `hashinbox_test`.
Do not point tests at the database initialized above: tests initialize the selected
schema themselves and drop their two tables afterward.

```bash
HASHINBOX_TEST_DATABASE_URL='postgresql://localhost/hashinbox_test?sslmode=disable' \
cargo test -p hashinbox --no-default-features --features pg
```

Adjust connection strings for your role and authentication. Set `sslmode` in the URL:

- `require`: use for remote PostgreSQL. It refuses plaintext, validates the
  server's certificate chain against the platform's trust roots, and checks that
  the certificate matches the URL hostname.
- `prefer` (default): tries TLS, but allows plaintext if the server does not
  offer TLS. A TLS verification error fails that connection attempt instead of
  downgrading it to plaintext.
- `disable`: use a plaintext connection, e.g. for local development.

The connector does not accept `sslnegotiation=direct`. Omit `sslnegotiation`
or set `sslnegotiation=postgres` to use PostgreSQL's standard TLS negotiation.

For a private CA, install its root in the system trust store. On Linux,
`SSL_CERT_FILE=/path/to/ca.pem` overrides the system trust store with a PEM bundle.
Use the hostname from the server certificate in the URL. To exercise TLS with
the database contract tests, point them at a TLS-enabled, disposable PostgreSQL
database where the test role can create schemas:

```bash
SSL_CERT_FILE=/path/to/ca.pem \
DSQL_TEST_DATABASE_URL='postgresql://db.example.com/dsql_test?sslmode=require' \
cargo test -p dsql --no-default-features --features pg,decimal
```

After that passes, use the same server and URL hostname on Linux. The test
server should also allow plaintext for the same role so the probe can detect a
downgrade. Point the client at a valid PEM bundle containing only an unrelated
CA and run the transport probe with `sslmode=prefer`:

```bash
env -u SSL_CERT_DIR SSL_CERT_FILE=/path/to/unrelated-ca.pem \
DSQL_TEST_DATABASE_URL='postgresql://db.example.com/dsql_test?sslmode=prefer' \
cargo test -p dsql --no-default-features --features pg,decimal --test contracts \
  -- pg_ssl_mode_controls_transport --exact --nocapture
```

Expect a TLS certificate error such as `UnknownIssuer`. A passing probe, a
timeout, or an unrelated connection error does not verify certificate rejection.

## Roadmap

- [ ] Website and docs & improve UX
- [ ] Decouple API from workers and allow multiple workers
- [ ] Introduce hashpay and payment forms 
- [ ] Build frameworks specific extensions (Shopify, WooCommernce, Next.js)
- [ ] Introduce postgres
- [ ] Introduce organizations
- [ ] Introduce high-performance node proxy
- [ ] Cloud version
- [ ] Introduce atomic swaps
- [ ] Onramp integrations
