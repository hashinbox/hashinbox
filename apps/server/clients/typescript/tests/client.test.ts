// HttpClient and its middleware against a fake fetch: URLs, bearer, errors,
// 401 rules, login, SSE.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import {
  ApiError,
  renew,
  session as sessionAuth,
  token,
  totp,
  Header,
  HttpClient,
  keyRevoke,
  logsStream,
  Reason,
  Session,
  sessionCreate,
  sessionDelete,
  SessionStore,
  twoFactorStopOperation,
  versionGet,
  versionGetOperation,
  walletGet,
  walletsList,
} from "../src/index";

const vectors = JSON.parse(
  readFileSync(new URL("../../_golden/session.json", import.meta.url), "utf8"),
) as {
  id: string;
  secret: string;
  sessions: { token: string }[];
  user: { token: string };
};

interface Sent {
  url: string;
  method: string;
  auth: string | null;
  totp: string | null;
  body: string | undefined;
}

/** A fetch answering each call with the next of `answers`, recording what it was sent. */
function fake(...answers: (() => Response)[]) {
  const sent: Sent[] = [];
  const fetch = (url: string | URL | Request, init?: RequestInit) => {
    const headers = new Headers(init?.headers);
    sent.push({
      url: String(url),
      method: init?.method ?? "GET",
      auth: headers.get("Authorization"),
      totp: headers.get(Header.Totp),
      body: init?.body as string | undefined,
    });
    const answer = answers.shift();
    assert.ok(answer, `unexpected call ${String(url)}`);
    return Promise.resolve(answer());
  };
  return { fetch: fetch as typeof globalThis.fetch, sent };
}

const json = (status: number, body: unknown) => () =>
  new Response(JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json" },
  });
const empty = () => new Response(null, { status: 204 });

const user = Session.parse(vectors.user.token);

/** A client sending `session` (a fixed bearer). */
const as = (session: Session, options: object, base = "") =>
  new HttpClient(base, options).use(token(session.token));

test("send builds the URL, query and body, sends the bearer, decodes", async () => {
  const { fetch, sent } = fake(json(200, { wallets: [] }), empty);
  const client = as(user, { fetch }, "https://h.example/");
  assert.deepEqual(await walletsList(client, { limit: 5 }), { wallets: [] });
  assert.equal(await keyRevoke(client, { id: "hip/a b" }), undefined);
  assert.equal(sent[0].url, "https://h.example/api/org/wallets?limit=5");
  assert.equal(sent[0].auth, `Bearer ${user.token}`);
  assert.equal(sent[1].url, "https://h.example/api/org/keys/hip%2Fa%20b");
  assert.equal(sent[1].method, "DELETE");
});

test("an error body is an ApiError; any 401 for the session sent drops it", async () => {
  const sessions: (Session | undefined)[] = [];
  const { fetch, sent } = fake(
    json(404, { kind: "not_found", message: "no such wallet" }),
    json(401, {
      kind: "unauthenticated",
      message: "no",
      reason: "wrong_credentials",
    }),
    json(401, {
      kind: "unauthenticated",
      message: "no",
      reason: "session_expired",
    }),
  );
  const store = new SessionStore({
    session: user,
    onSession: (session) => sessions.push(session),
  });
  const client = new HttpClient("", { fetch })
    .use(totp(store))
    .use(sessionAuth(store))
    .use(renew(store));
  const notFound = await walletGet(client, { id: "a.b.c" }).catch(
    (e: unknown) => e,
  );
  assert.ok(notFound instanceof ApiError);
  assert.equal(notFound.status, 404);
  assert.equal(notFound.kind, "not_found");
  assert.equal(notFound.message, "no such wallet");
  assert.equal(store.session, user);
  await assert.rejects(walletGet(client, { id: "a.b.c" }), {
    reason: "wrong_credentials",
  });
  assert.equal(store.session, undefined);
  await assert.rejects(walletGet(client, { id: "a.b.c" }), {
    reason: "session_expired",
  });
  assert.equal(sent[2].auth, null);
  assert.deepEqual(sessions, [undefined]);
});

test("login sends no bearer: its 401 keeps the session; the caller keeps the new one", async () => {
  const { fetch, sent } = fake(
    json(401, {
      kind: "unauthenticated",
      message: "code",
      reason: "totp_required",
    }),
    json(200, { token: vectors.user.token, expires_at: 1, scopes: {} }),
    empty,
  );
  const store = new SessionStore({ session: user });
  const client = new HttpClient("", { fetch })
    .use(totp(store))
    .use(sessionAuth(store))
    .use(renew(store));
  await assert.rejects(
    sessionCreate(client, { body: { email: "a@b", password: "p" } }),
    { reason: "totp_required" },
  );
  assert.equal(store.session, user);
  const issued = await sessionCreate(client, {
    body: { email: "a@b", password: "p" },
  });
  store.session = Session.parse(issued.token);
  assert.equal(sent[0].auth, null);
  assert.equal(sent[1].auth, null);
  assert.deepEqual(JSON.parse(sent[1].body!), { email: "a@b", password: "p" });
  await sessionDelete(client, { all: true });
  assert.equal(sent[2].url, "/api/session?all=true");
  assert.equal(sent[2].auth, `Bearer ${vectors.user.token}`);
});

test("a stream yields its events, split across chunks", async () => {
  const chunks = [
    ': keep-alive\n\nevent: missed\ndata: {"missed"',
    ": 2}\r",
    '\n\r\ndata: {"id":0}\nid: 7\n\n',
  ];
  const body = new ReadableStream<Uint8Array>({
    start(controller) {
      for (const chunk of chunks)
        controller.enqueue(new TextEncoder().encode(chunk));
      controller.close();
    },
  });
  const { fetch, sent } = fake(() => new Response(body, { status: 200 }));
  const client = as(user, { fetch });
  const seen = [];
  for await (const event of logsStream(client, { level: "info" }))
    seen.push(event);
  assert.deepEqual(seen, [
    { event: "missed", data: '{"missed": 2}', id: undefined },
    { event: "message", data: '{"id":0}', id: "7" },
  ]);
  assert.equal(sent[0].url, "/api/org/logs/stream?level=info");
});

/** A 200 `text/event-stream` answer of `text`. */
const sse = (text: string) => () =>
  new Response(text, {
    status: 200,
    headers: { "Content-Type": "text/event-stream" },
  });

const fast = { initial: 1, max: 2 };

test("a stream reads on across windows, resuming after the last id", async () => {
  const { fetch, sent } = fake(
    sse("data: a\nid: 1\n\ndata: b\nid: 2\n\nevent: close\ndata: {}\n\n"),
    sse("data: c\nid: 3\n\n"),
  );
  const client = as(user, { fetch });
  const stream = logsStream(client, { level: "info" });
  const seen = [];
  for await (const event of stream) seen.push(event.data);
  assert.deepEqual(seen, ["a", "b", "c"]);
  assert.deepEqual(
    sent.map((call) => call.url),
    [
      "/api/org/logs/stream?level=info",
      "/api/org/logs/stream?level=info&cursor=2",
    ],
  );
  assert.equal(stream.cursor, "3");
});

test("stop() ends a stream: no reconnect", async () => {
  const window = sse("data: a\nid: 1\n\nevent: close\ndata: {}\n\n");
  const { fetch, sent } = fake(window, window, window);
  const client = as(user, { fetch });
  const stream = logsStream(client);
  const seen = [];
  for await (const event of stream) {
    seen.push(event.data);
    if (seen.length === 2) stream.stop();
  }
  assert.deepEqual(seen, ["a", "a"]);
  assert.equal(sent.length, 2);
});

test("a failed connect is tried again after a backoff; a 401 ends it", async () => {
  const { fetch, sent } = fake(
    json(503, { kind: "unavailable", message: "busy" }),
    () => {
      throw new TypeError("network down");
    },
    sse("data: a\nid: 1\n\nevent: close\ndata: {}\n\n"),
    json(401, { kind: "unauthenticated", message: "no" }),
  );
  const client = as(user, { fetch, backoff: fast });
  const seen: string[] = [];
  await assert.rejects(
    (async () => {
      for await (const event of logsStream(client)) seen.push(event.data);
    })(),
    (error) => error instanceof ApiError && error.status === 401,
  );
  assert.deepEqual(seen, ["a"]);
  assert.equal(sent.length, 4);
  assert.equal(sent[3].url, "/api/org/logs/stream?cursor=1");
});

test("a timeout, an abort, a network error: each its kind", async () => {
  const fetch = ((_url: string, init?: RequestInit) =>
    new Promise((_, reject) => {
      const signal = init?.signal;
      if (signal?.aborted) reject(signal.reason);
      signal?.addEventListener("abort", () => reject(signal.reason));
    })) as typeof globalThis.fetch;
  const client = new HttpClient("", { fetch, timeout: 10 });
  await assert.rejects(versionGet(client), {
    name: "ApiError",
    kind: "deadline_exceeded",
  });
  const aborted = new HttpClient("", { fetch });
  await assert.rejects(versionGet(aborted, {}, AbortSignal.abort()), {
    kind: "cancelled",
  });
  const offline = new HttpClient("", {
    fetch: () => Promise.reject(new TypeError("fetch failed")),
  });
  await assert.rejects(versionGet(offline), { kind: "unavailable" });
});

test("ApiError.wrap: an ApiError as is, anything else wrapped with its cause", async () => {
  const { fetch } = fake(
    json(401, {
      kind: "unauthenticated",
      message: "no",
      reason: "totp_required",
    }),
  );
  const client = new HttpClient("http://h", { fetch });
  const answer = await versionGet(client).catch((error: unknown) => error);
  assert.equal(ApiError.wrap(answer), answer);
  assert.equal(ApiError.wrap(answer).reason, Reason.TotpRequired);

  const network = new TypeError("fetch failed");
  const offline = ApiError.wrap(network);
  assert.deepEqual(
    [
      offline.status,
      offline.kind,
      offline.reason,
      offline.message,
      offline.cause,
    ],
    [0, "unknown", undefined, "fetch failed", network],
  );
  assert.equal(ApiError.wrap(network, "unavailable").kind, "unavailable");

  const odd = ApiError.wrap("odd");
  assert.deepEqual(
    [odd.status, odd.kind, odd.reason, odd.message],
    [0, "unknown", undefined, "odd"],
  );

  assert.deepEqual(
    ApiError.try(() => 1),
    [1, undefined],
  );
  const [, thrown] = ApiError.try(() => {
    throw network;
  });
  assert.equal(thrown?.cause, network);
  assert.deepEqual(await ApiError.tryAsync(() => Promise.resolve(2)), [
    2,
    undefined,
  ]);
  const [, rejected] = await ApiError.tryAsync(() => versionGet(client));
  assert.equal(rejected?.kind, "unavailable");

  const made = new ApiError({ message: "made" });
  assert.deepEqual(
    [made.status, made.kind, made.reason, made.details, made.message],
    [0, "unavailable", undefined, {}, "made"],
  );
  assert.equal(ApiError.wrap(made), made);
});

test("answers read as errors: ../_golden/error.json", async () => {
  const { answers } = JSON.parse(
    readFileSync(new URL("../../_golden/error.json", import.meta.url), "utf8"),
  ) as { answers: { status: number; body: string; error: object }[] };
  for (const { status, body, error } of answers) {
    const { fetch } = fake(() => new Response(body, { status }));
    const client = new HttpClient("http://h", { fetch });
    const got = await versionGet(client).then(
      () => assert.fail("answered"),
      (thrown: unknown) => ApiError.wrap(thrown),
    );
    assert.deepEqual(
      {
        status: got.status,
        kind: got.kind,
        message: got.message,
        reason: got.reason ?? null,
        details: got.details,
      },
      error,
      body,
    );
  }
});

const unauthenticated = (reason: string) =>
  json(401, { kind: "unauthenticated", message: reason, reason });

test("an answer's X-Session becomes the store's session", async () => {
  const renewed = vectors.sessions[0].token;
  const sessions: (Session | undefined)[] = [];
  const { fetch, sent } = fake(
    () => new Response("{}", { headers: { [Header.Session]: renewed } }),
    json(200, {}),
  );
  const store = new SessionStore({
    session: user,
    onSession: (session) => sessions.push(session),
  });
  const client = new HttpClient("", { fetch })
    .use(totp(store))
    .use(sessionAuth(store))
    .use(renew(store));
  await walletGet(client, { id: "a.b.c" });
  assert.equal(store.session?.token, renewed);
  assert.deepEqual(
    sessions.map((s) => s?.token),
    [renewed],
  );
  await walletGet(client, { id: "a.b.c" });
  assert.equal(sent[1].auth, `Bearer ${renewed}`);
});

test("totp_required asks the store, retries with X-Totp; a wrong code asks again", async () => {
  const { fetch, sent } = fake(
    unauthenticated("totp_required"),
    unauthenticated("wrong_credentials"),
    empty,
  );
  const asked: (string | undefined)[] = [];
  const codes = ["111111", "222222"];
  const store = new SessionStore({
    session: user,
    totp: (_sent, error) => {
      asked.push(error.reason);
      return Promise.resolve(codes.shift());
    },
  });
  const client = new HttpClient("", { fetch })
    .use(totp(store))
    .use(sessionAuth(store))
    .use(renew(store));
  await client.send(twoFactorStopOperation, {});
  assert.deepEqual(asked, ["totp_required", "wrong_credentials"]);
  assert.deepEqual(
    sent.map((call) => [call.auth, call.totp, call.body]),
    [
      [`Bearer ${user.token}`, null, null],
      [`Bearer ${user.token}`, "111111", null],
      [`Bearer ${user.token}`, "222222", null],
    ],
  );
  assert.equal(store.session, user);
});

test("a cancelled code throws the 401 and keeps the session", async () => {
  const { fetch, sent } = fake(
    unauthenticated("totp_required"),
    unauthenticated("wrong_credentials"),
  );
  const codes = ["111111", undefined];
  const store = new SessionStore({
    session: user,
    totp: () => Promise.resolve(codes.shift()),
  });
  const client = new HttpClient("", { fetch })
    .use(totp(store))
    .use(sessionAuth(store))
    .use(renew(store));
  await assert.rejects(client.send(twoFactorStopOperation, {}), {
    status: 401,
    reason: "wrong_credentials",
  });
  assert.equal(sent.length, 2);
  assert.equal(store.session, user);
});

test("a login's totp_required asks too; its wrong password just throws", async () => {
  const { fetch, sent } = fake(
    unauthenticated("totp_required"),
    json(200, { token: vectors.user.token, expires_at: 1, scopes: {} }),
    unauthenticated("wrong_credentials"),
  );
  let asked = 0;
  const store = new SessionStore({
    totp: () => {
      asked += 1;
      return Promise.resolve("123456");
    },
  });
  const client = new HttpClient("", { fetch })
    .use(totp(store))
    .use(sessionAuth(store))
    .use(renew(store));
  const login = { body: { email: "a@b", password: "p" } };
  const issued = await sessionCreate(client, login);
  assert.equal(issued.token, vectors.user.token);
  assert.deepEqual(
    sent.map((call) => [call.auth, call.totp]),
    [
      [null, null],
      [null, "123456"],
    ],
  );
  assert.deepEqual(JSON.parse(sent[1].body!), login.body);
  await assert.rejects(sessionCreate(client, login), {
    reason: "wrong_credentials",
  });
  assert.equal(asked, 1);
});

test("any other 401 for the session sent logs out", async () => {
  const { fetch } = fake(unauthenticated("session_expired"));
  const store = new SessionStore({
    session: user,
    totp: () => assert.fail("asked"),
  });
  const client = new HttpClient("", { fetch })
    .use(totp(store))
    .use(sessionAuth(store))
    .use(renew(store));
  await assert.rejects(walletGet(client, { id: "a.b.c" }), {
    reason: "session_expired",
  });
  assert.equal(store.session, undefined);
});

test("a call resolves only after every hook of every attempt", async () => {
  const { fetch, sent } = fake(json(200, { n: 1 }), json(200, { n: 2 }));
  const done: number[] = [];
  const client = new HttpClient("", { fetch })
    .use({
      after(sent, _response, retry) {
        if (sent.headers.has("X-Again")) return;
        sent.headers.set("X-Again", "1");
        void retry(sent);
      },
    })
    .use({
      async after(_sent, response) {
        const { n } = (await response.clone().json()) as { n: number };
        await new Promise((resolve) => setTimeout(resolve, 5));
        done.push(n);
      },
    });
  assert.deepEqual(await client.send(versionGetOperation, {}), { n: 1 });
  assert.equal(sent.length, 2);
  assert.deepEqual(done, [1, 2]);
});
