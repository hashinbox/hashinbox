// Against a running server: skipped unless HASHINBOX_URL is set (with
// HASHINBOX_EMAIL, HASHINBOX_PASSWORD and, with two-factor on, HASHINBOX_TOTP).
import assert from "node:assert/strict";
import { test } from "node:test";

import {
  session,
  totp as totpCode,
  HttpClient,
  networksList,
  sessionCreate,
  Session,
  SessionStore,
  versionGet,
  walletsList,
} from "../src/index";

const url = process.env.HASHINBOX_URL;
const email = process.env.HASHINBOX_EMAIL ?? "";
const password = process.env.HASHINBOX_PASSWORD ?? "";
const totp = process.env.HASHINBOX_TOTP;

test(
  "login, version, a scoped call allowed and one refused",
  { skip: !url },
  async () => {
    const store = new SessionStore({ totp: async () => totp });
    const client = new HttpClient(url, { timeout: 10_000 })
      .use(totpCode(store))
      .use(session(store));
    assert.ok((await versionGet(client)).version);
    const issued = await sessionCreate(client, {
      body: {
        email,
        password,
        scopes: { "com.hashinbox": ["org.wallets:read"] },
      },
    });
    store.session = Session.parse(issued.token);
    assert.ok(Array.isArray((await walletsList(client)).wallets));
    await assert.rejects(networksList(client), {
      status: 403,
      reason: "missing_scope",
    });
    assert.ok(store.session, "a 403 keeps the session");
  },
);
