// ../_golden/session.json, written by the server's own `Session::to_jwt`.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import {
  Secret,
  Session,
  walletGetOperation,
  walletsCreateOperation,
} from "../src/index";

interface Vectors {
  id: string;
  secret: string;
  sessions: {
    sub: string | null;
    scopes: string;
    iat: number;
    exp: number;
    jti: string;
    token: string;
  }[];
  user: {
    token: string;
    iss: string;
    sub: string;
    iat: number;
    exp: number;
    scopes: string;
    amr: string[];
  };
}

const vectors = JSON.parse(
  readFileSync(new URL("../../_golden/session.json", import.meta.url), "utf8"),
) as Vectors;

test("a key's session is the server's, byte for byte", async () => {
  const secret = Secret.parse(vectors.id, vectors.secret);
  for (const vector of vectors.sessions) {
    const session = await secret.issue({
      scopes: vector.scopes,
      subject: vector.sub ?? undefined,
      ttl: vector.exp - vector.iat,
      issuedAt: vector.iat,
      jti: vector.jti,
    });
    assert.equal(session.token, vector.token);
    assert.equal(session.issuer, vectors.id);
  }
});

test("a session's jti is 16 random base-58 characters, or the one given", async () => {
  const secret = Secret.parse(vectors.id, vectors.secret);
  const jti = (session: Session) =>
    (
      JSON.parse(
        Buffer.from(session.token.split(".")[1], "base64url").toString(),
      ) as { jti: string }
    ).jti;
  const ids = await Promise.all(
    [1, 2, 3].map(async () => jti(await secret.issue({ scopes: "" }))),
  );
  for (const id of ids) assert.match(id, /^[1-9A-HJ-NP-Za-km-z]{16}$/);
  assert.equal(new Set(ids).size, 3);
  const given = await secret.issue({ scopes: "", jti: "Ac8Fz2Pq9WxLm4Rt" });
  assert.equal(jti(given), "Ac8Fz2Pq9WxLm4Rt");
  for (const bad of ["Ac8Fz2Pq9WxLm4R", "Ac8Fz2Pq9WxLm4R0"])
    await assert.rejects(secret.issue({ scopes: "", jti: bad }));
});

test("a secret with a typo is refused", () => {
  const typo =
    vectors.secret.slice(0, 10) + (vectors.secret[10] === "a" ? "b" : "a");
  assert.throws(() =>
    Secret.parse(vectors.id, typo + vectors.secret.slice(11)),
  );
  assert.throws(() => Secret.parse(vectors.id, "his/0OIl"));
  assert.throws(() => Secret.parse("user/x", vectors.secret));
});

test("a server-made user session parses", () => {
  const { user } = vectors;
  const session = Session.parse(user.token);
  assert.equal(session.issuer, user.iss);
  assert.equal(session.subject, user.sub);
  assert.equal(session.issuedAt, user.iat);
  assert.equal(session.expiresAt, user.exp);
  assert.equal(session.scopes.toString(), user.scopes);
  assert.deepEqual(session.amr, user.amr);
  assert.equal(session.expired(user.exp - 1), false);
  assert.equal(session.expired(user.exp), true);
  assert.equal(session.can(walletGetOperation, { id: "a.b.c" }), true);
  assert.throws(() => Session.parse("a.b"));
});

test("can() fills each hole, escaped", () => {
  const session = Session.parse(vectors.sessions[0].token);
  assert.equal(
    session.can(walletGetOperation, { id: "ethereum.mainnet.0xabc" }),
    true,
  );
  assert.equal(
    session.can(walletGetOperation, { id: "ethereum.mainnet.0xdef" }),
    false,
  );
});

test("a session holds what its scopes depend on, as the server expands them", () => {
  const session = Session.parse(vectors.sessions[1].token);
  assert.equal(session.can(walletsCreateOperation), true, "triggers: wallets");
  assert.ok(session.scopes.covers("com.hashinbox.org.jobs"), "wallets: jobs");
});
