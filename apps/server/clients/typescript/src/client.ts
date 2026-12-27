// Hand-written: what the generated operations (operations.ts) call, and the
// fetch client that does it. cligen (via apps/server/build.rs) writes
// models.ts and operations.ts beside this; it never touches this file.

import { ApiError } from "./error";
import type * as models from "./models";
import { fill } from "./scope";

/** An HTTP method. */
export type Method = "GET" | "POST" | "PUT" | "PATCH" | "DELETE";

/** An operation's static description. */
export interface Operation {
  id: string;
  method: Method;
  /** The path template: `/api/org/wallets/{id}`. */
  path: string;
  /** The request's fields that go in the query. */
  query?: readonly string[];
  /** The scope templates. */
  templates: readonly string[];
  /** A stream's events, by name. */
  events?: readonly string[];
}

/** One server-sent event, as read. */
export interface RawEvent {
  event: string;
  data: string;
  id?: string | undefined;
}

/** What holds scopes: a `Session`'s or a key's `Scopes`. */
export interface Granted {
  covers(scope: string): boolean;
}

/**
 * Sends `operation` for `request` (its path, query and body: see `path`,
 * `query`, `body`): the 2xx body decoded, else an `ApiError`.
 */
export interface Client {
  send<T>(
    operation: Operation,
    request: object,
    signal?: AbortSignal,
  ): Promise<T>;
}

/** Opens `operation` for `request` as a stream of events (see `events`). */
export interface Streamer {
  stream<E>(
    operation: Operation,
    request: object,
    signal?: AbortSignal,
  ): EventStream<E>;
}

/**
 * A stream's events across its windows: the server ends each answer after
 * a window (15 s) with `event: close`, and the stream reconnects at once
 * with the last `id` it read as `cursor`; after a failed connect
 * (a network error, a 5xx or 429) it tries again after a backoff. It
 * reconnects until `stop()` (or its `signal`), an answer that ends without
 * `close` (the stream is done), or another error (thrown).
 */
export interface EventStream<E> extends AsyncIterable<E> {
  /** The last `id` read, sent as `cursor` on a reconnect. */
  readonly cursor: string | undefined;
  /** Ends it for good: the answer read now is dropped, no reconnect. */
  stop(): void;
}

/** The wait after a failed connect: `initial` ms, doubled each time up to `max`. */
export interface Backoff {
  initial: number;
  max: number;
}

/** The kind of what `fetch` threw: a timeout, an abort, else a network error. */
function fetchKind(error: unknown): models.Kind {
  const name = (error as { name?: unknown } | null)?.name;
  if (name === "TimeoutError") return "deadline_exceeded";
  if (name === "AbortError") return "cancelled";
  return "unavailable";
}

/** `operation`'s path for `request`, each `{name}` its field, URI-encoded. */
export function path(operation: Operation, request: object): string {
  return fill(operation.path, request, encodeURIComponent);
}

/** The query pairs of `request`: its fields `operation` names, if set. */
export function query(
  operation: Operation,
  request: object,
): [string, string][] {
  const values = request as Record<string, unknown>;
  return (operation.query ?? [])
    .filter((name) => values[name] !== undefined && values[name] !== null)
    .map((name): [string, string] => [name, String(values[name])]);
}

/** `request.body` as JSON, if it has one. */
export function body(request: object): string | undefined {
  const value = (request as { body?: unknown }).body;
  return value === undefined ? undefined : JSON.stringify(value);
}

/** Whether `granted` holds every scope `operation` needs for `request` (each hole escaped). */
export function can(
  granted: Granted,
  operation: Operation,
  request: object,
): boolean {
  return operation.templates.every((template) =>
    granted.covers(fill(template, request)),
  );
}

/**
 * A stream's typed events from its raw ones: those `operation.events` names,
 * their data decoded (any other skipped); without names, every raw event.
 */
export async function* events<E>(
  operation: Operation,
  raw: AsyncIterable<RawEvent>,
): AsyncIterable<E> {
  for await (const event of raw) {
    const typed = typedEvent<E>(operation, event);
    if (typed !== undefined) yield typed;
  }
}

/** `event` typed by `operation.events`: undefined for one it does not name. */
function typedEvent<E>(operation: Operation, event: RawEvent): E | undefined {
  if (!operation.events) return event as E;
  if (!operation.events.includes(event.event)) return undefined;
  return {
    event: event.event,
    data: JSON.parse(event.data) as unknown,
    id: event.id,
  } as E;
}

/** Whether a failed connect is tried again: no answer (a network error), a 5xx or a 429. */
function retried(error: unknown): boolean {
  if (!(error instanceof ApiError)) return true;
  return error.status === 0 || error.status >= 500 || error.status === 429;
}

/** Waits `ms`, or until `signal` aborts. */
function pause(ms: number, signal: AbortSignal): Promise<void> {
  return new Promise((resolve) => {
    const timer = setTimeout(resolve, ms);
    signal.addEventListener(
      "abort",
      () => {
        clearTimeout(timer);
        resolve();
      },
      { once: true },
    );
  });
}

/** The default `Backoff`: half a second, up to 8. */
const BACKOFF: Backoff = { initial: 500, max: 8000 };

/** One window's answer body, from `cursor` on; null: none. */
type Connect = (
  cursor: string | undefined,
  signal: AbortSignal,
) => Promise<ReadableStream<Uint8Array> | null>;

/** An `EventStream` over `connect`: one answer's body per window. */
class Reconnecting<E> implements EventStream<E> {
  #cursor: string | undefined;
  readonly #stopped = new AbortController();
  readonly #signal: AbortSignal;
  readonly operation: Operation;
  readonly connect: Connect;
  readonly backoff: Backoff;

  constructor(
    operation: Operation,
    connect: Connect,
    backoff: Backoff,
    signal?: AbortSignal,
  ) {
    this.operation = operation;
    this.connect = connect;
    this.backoff = backoff;
    this.#signal = signal
      ? AbortSignal.any([signal, this.#stopped.signal])
      : this.#stopped.signal;
  }

  get cursor(): string | undefined {
    return this.#cursor;
  }

  stop(): void {
    this.#stopped.abort();
  }

  async *[Symbol.asyncIterator](): AsyncIterator<E> {
    const signal = this.#signal;
    let wait = this.backoff.initial;
    try {
      while (!signal.aborted) {
        let body: ReadableStream<Uint8Array> | null;
        try {
          body = await this.connect(this.#cursor, signal);
        } catch (error) {
          if (signal.aborted) return;
          if (!retried(error)) throw error;
          await pause(wait, signal);
          wait = Math.min(wait * 2, this.backoff.max);
          continue;
        }
        wait = this.backoff.initial;
        if (!body) return;
        let closed = false;
        try {
          for await (const event of readEvents(body)) {
            if (event.id !== undefined) this.#cursor = event.id;
            if (event.event === "close") closed = true;
            const typed = closed
              ? undefined
              : typedEvent<E>(this.operation, event);
            if (typed !== undefined) yield typed;
          }
        } catch (error) {
          if (signal.aborted) return;
          if (!retried(error)) throw error;
          await pause(wait, signal);
          wait = Math.min(wait * 2, this.backoff.max);
          continue;
        }
        if (!closed) return;
      }
    } finally {
      this.stop();
    }
  }
}

/** A request about to be sent, as middleware sees and edits it. */
export interface Sent {
  operation: Operation;
  /** The operation's request: its path, query and body fields. */
  params: object;
  url: string;
  headers: Headers;
  body?: string;
  signal?: AbortSignal;
}

/**
 * What an `HttpClient` runs around each request: every `before` in the
 * order `use` added them (to edit the headers, or refuse it by throwing),
 * then the request, then every `after` in that order, each handed the
 * response the one before returned (to inspect it, keep what it says, or
 * replace it). `retry(sent)` sends `sent` (edited or not) through the whole
 * chain again and resolves to its final response; a middleware that
 * retries guards against its own loops. A call resolves only once every
 * hook of every attempt has.
 */
export interface Middleware {
  before?(sent: Sent): Promise<void> | void;
  after?(
    sent: Sent,
    response: Response,
    retry: (sent: Sent) => Promise<Response>,
  ): Promise<Response | void> | void;
}

/** `HttpClient`'s options. */
export interface ClientOptions {
  fetch?: typeof fetch;
  /** Milliseconds a call may take (a stream: until it answers); none by default. */
  timeout?: number;
  /** Headers sent with every request. */
  headers?: HeadersInit;
  /** A stream's wait after a failed connect: 500 ms doubling up to 8 s by default. */
  backoff?: Backoff;
}

/**
 * The hashinbox API over `fetch`: a `Client` and a `Streamer` for every
 * generated operation. Sessions are middleware (`use`): see `session`, `totp`, `token`.
 */
export class HttpClient implements Client, Streamer {
  readonly baseUrl: string;
  readonly #options: ClientOptions;
  readonly #middleware: Middleware[] = [];

  constructor(baseUrl = "", options: ClientOptions = {}) {
    this.baseUrl = baseUrl.replace(/\/+$/, "");
    this.#options = options;
  }

  /** Adds `middleware` after those added before. */
  use(middleware: Middleware): this {
    this.#middleware.push(middleware);
    return this;
  }

  async send<T>(
    operation: Operation,
    request: object,
    signal?: AbortSignal,
  ): Promise<T> {
    const timer = this.#timer(signal);
    try {
      const sent = this.#prepare(operation, request, timer.signal);
      const text = await (await this.#exchange(sent)).text();
      return (text === "" ? undefined : JSON.parse(text)) as T;
    } catch (error) {
      throw ApiError.wrap(error);
    } finally {
      timer.done();
    }
  }

  /**
   * `operation`'s server-sent events, raw or typed by `operation.events`,
   * window after window (see `EventStream`) until `stop()`, `signal`, or
   * the stream's end; each connect runs the middleware.
   */
  stream<E = RawEvent>(
    operation: Operation,
    request: object = {},
    signal?: AbortSignal,
  ): EventStream<E> {
    const connect = async (
      cursor: string | undefined,
      stopped: AbortSignal,
    ) => {
      const from = cursor === undefined ? request : { ...request, cursor };
      const timer = this.#timer(stopped);
      try {
        const sent = this.#prepare(operation, from, timer.signal);
        sent.headers.set("Accept", "text/event-stream");
        return (await this.#exchange(sent)).body;
      } catch (error) {
        throw ApiError.wrap(error);
      } finally {
        timer.done();
      }
    };
    const backoff = this.#options.backoff ?? BACKOFF;
    return new Reconnecting<E>(operation, connect, backoff, signal);
  }

  /** `operation` for `request` as a request, middleware not run yet. */
  #prepare(operation: Operation, request: object, signal?: AbortSignal): Sent {
    const pairs = query(operation, request);
    const search = pairs.length
      ? `?${new URLSearchParams(pairs).toString()}`
      : "";
    const headers = new Headers(this.#options.headers);
    headers.set("Accept", "application/json");
    const json = body(request);
    if (json !== undefined) headers.set("Content-Type", "application/json");
    return {
      operation,
      params: request,
      url: `${this.baseUrl}${path(operation, request)}${search}`,
      headers,
      ...(json === undefined ? {} : { body: json }),
      ...(signal === undefined ? {} : { signal }),
    };
  }

  /**
   * `sent` through the middleware: the 2xx response, else its `ApiError`
   * thrown (what `fetch` throws too).
   */
  async #exchange(sent: Sent): Promise<Response> {
    const attempts: Promise<Response>[] = [];
    const retry = (again: Sent) => {
      const attempt = this.#attempt(again, retry);
      attempts.push(attempt);
      return attempt;
    };
    const response = await this.#attempt(sent, retry);
    // Each retry, those started while waiting too.
    for (const attempt of attempts) await attempt.catch(() => undefined);
    if (!response.ok) throw await ApiError.fromResponse(response);
    return response;
  }

  /** One attempt of `sent`: every `before`, the request, every `after`. */
  async #attempt(
    sent: Sent,
    retry: (sent: Sent) => Promise<Response>,
  ): Promise<Response> {
    for (const middleware of this.#middleware) await middleware.before?.(sent);
    let response: Response;
    try {
      response = await (this.#options.fetch ?? fetch)(sent.url, {
        method: sent.operation.method,
        headers: sent.headers,
        body: sent.body ?? null,
        signal: sent.signal ?? null,
      });
    } catch (error) {
      throw ApiError.wrap(error, fetchKind(error));
    }
    for (const middleware of this.#middleware)
      response = (await middleware.after?.(sent, response, retry)) ?? response;
    return response;
  }

  /** `signal` with the timeout; `done` ends the timeout. */
  #timer(signal: AbortSignal | undefined): {
    signal: AbortSignal | undefined;
    done: () => void;
  } {
    const timeout = this.#options.timeout;
    if (timeout === undefined) return { signal, done: () => undefined };
    const controller = new AbortController();
    const timer = setTimeout(
      () => controller.abort(new DOMException("timed out", "TimeoutError")),
      timeout,
    );
    return {
      signal: signal
        ? AbortSignal.any([signal, controller.signal])
        : controller.signal,
      done: () => clearTimeout(timer),
    };
  }
}

/** The events of a `text/event-stream` body. */
async function* readEvents(
  body: ReadableStream<Uint8Array>,
): AsyncIterable<RawEvent> {
  const reader = body.getReader();
  const decoder = new TextDecoder();
  let buffer = "";
  let event: { event?: string; data: string[]; id?: string | undefined } = {
    data: [],
  };
  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) return;
      buffer += decoder.decode(value, { stream: true });
      // A `\r` at the end may be half of a `\r\n`: kept for the next chunk.
      const lines = buffer.split(/\r\n|\r(?!$)|\n/);
      buffer = lines.pop() ?? "";
      for (const line of lines) {
        if (line === "") {
          if (event.data.length > 0)
            yield {
              event: event.event ?? "message",
              data: event.data.join("\n"),
              id: event.id,
            };
          event = { data: [], id: event.id };
          continue;
        }
        const colon = line.indexOf(":");
        if (colon === 0) continue;
        const field = colon < 0 ? line : line.slice(0, colon);
        const value = colon < 0 ? "" : line.slice(colon + 1).replace(/^ /, "");
        if (field === "event") event.event = value;
        else if (field === "data") event.data.push(value);
        else if (field === "id") event.id = value;
      }
    }
  } finally {
    await reader.cancel().catch(() => undefined);
  }
}
