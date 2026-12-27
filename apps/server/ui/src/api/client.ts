// The API: one HttpClient (@hashinbox/client) for the whole app. Pages
// call its generated operations (`walletGet(api, { id })`) and take their
// types from its models. The browser sends the session: a cookie the server
// sets, renews and drops.
import {
  ApiError,
  Header,
  HttpClient,
  Reason,
  sessionCreateOperation,
  SessionStore,
  totp,
  type Middleware,
} from '@hashinbox/client';
import { settings } from '@/settings';
import { useSession } from '@/store/session';
import { askTotp } from '@/store/totp';

export { ApiError, Reason };

/**
 * A 401 that is not about a code or a wrong password is the session's end.
 */
const cookie: Middleware = {
  async after(sent, response) {
    if (response.status !== 401 || sent.operation.id === sessionCreateOperation.id) return;
    if (sent.headers.has(Header.Totp)) return;
    const { reason } = await ApiError.fromResponse(response.clone());
    if (reason === Reason.TotpRequired || reason === Reason.WrongCredentials) return;
    const { me, logout } = useSession.getState();
    logout(!!me);
  },
};

export const api = new HttpClient(settings.apiBase)
  .use(totp(new SessionStore({ totp: (_sent, error) => askTotp(error) })))
  .use(cookie);

/** A key's id as its routes take it: without `hip/`. */
export function keyPath(id: string): string {
  return id.replace(/^hip\//, '');
}

const baseUrl = settings.apiBase;

// Raw requests, kept outside the SDK on purpose: the OpenAPI document (public), and the docs console's arbitrary request (any method,
// path and body, any status an answer).

/** The server's own OpenAPI document; public, so it needs no token. */
export async function openapi(): Promise<unknown> {
  const response = await fetch(`${baseUrl}/openapi.json`, {
    headers: { Accept: 'application/json' },
  });
  if (!response.ok) throw new Error(`${response.status} ${response.statusText}`);
  return response.json();
}

/** One request and its answer, whatever the status: the docs console's view. */
export interface Exchange {
  status: number;
  statusText: string;
  millis: number;
  contentType: string | null;
  body: string;
}

/**
 * Sends `method path` exactly as the docs console composed it, with the
 * browser's session. Any status is an answer, not an error; only a
 * request that never reached the server throws.
 */
export async function exchange(method: string, path: string, body?: string): Promise<Exchange> {
  const headers = new Headers({ Accept: 'application/json' });
  if (method.toUpperCase() !== 'GET') headers.set('Content-Type', 'application/json');
  const started = performance.now();
  const response = await fetch(`${baseUrl}${path}`, {
    method: method.toUpperCase(),
    headers,
    ...(body === undefined ? {} : { body }),
  });
  const text = await response.text();
  return {
    status: response.status,
    statusText: response.statusText,
    millis: Math.round(performance.now() - started),
    contentType: response.headers.get('Content-Type'),
    body: text,
  };
}

/** The absolute URL of `path` on this server, for a copied command. */
export function address(path: string): string {
  return new URL(`${baseUrl}${path}`, window.location.href).toString();
}
