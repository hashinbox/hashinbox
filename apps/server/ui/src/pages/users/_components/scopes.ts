// Scopes as text (`com.hashinbox.org.wallets[x]:read`), checked by the SDK's
// port of `packages/scope`, so the picker offers only what is held.
import { DEPENDS, Scope, Scopes, type Packed } from '@hashinbox/client';

export const ROOT = 'com.hashinbox';
/** What a user or a key may hold: this or below. */
const ORG = `${ROOT}.org`;

/** The scope tree the organization's routes ask for, ids dropped, a parent before its children: `org`, `org.wallets`, `org.wallets.tags`. */
export type Resources = string[];

/** Every scope of `packed`, written in full. */
export function unpack(packed: Packed): string[] {
  return [...Scopes.parse(packed)].map(String);
}

/** `scopes` packed, as the server takes them. */
export function pack(scopes: string[]): Packed {
  return Scopes.parse(scopes.join(' ')).pack();
}

/** A scope without `com.hashinbox.`. */
export function short(scope: string): string {
  return scope.startsWith(`${ROOT}.`) ? scope.slice(ROOT.length + 1) : scope;
}

/** A scope with `com.hashinbox.` (`:read` alone: the root's). */
export function full(scope: string): string {
  if (scope.startsWith(`${ROOT}.`) || scope.startsWith(`${ROOT}:`) || scope === ROOT) return scope;
  return scope.startsWith(':') ? `${ROOT}${scope}` : `${ROOT}.${scope}`;
}

/** Whether `held` (expanded as the server does) allows everything `wanted` allows. */
export function allows(held: string[], wanted: string): boolean {
  return Scopes.parse(held.join(' ')).expand(DEPENDS).covers(wanted);
}

/** What `held` allows in an organization: all a user or a key may be given. */
export function inOrg(held: string[]): string[] {
  if (allows(held, ORG)) return [ORG];
  const inside = held.filter((scope) => scope.startsWith(ORG));
  return allows(held, `${ORG}:read`) ? [...new Set([...inside, `${ORG}:read`])] : inside;
}

/** What a scope allows, in words: `read wallets › tags`, `everything`. */
export function readable(scope: string): string {
  let parsed: Scope;
  try {
    parsed = Scope.parse(scope);
  } catch {
    return 'unknown';
  }
  const steps = parsed.path.slice(2).map((step) => step.name + (step.id ? ` ${step.id}` : ''));
  const what = steps.length === 0 ? 'everything' : steps.join(' › ');
  return parsed.read ? `read ${what}` : what === 'everything' ? what : `full ${what}`;
}

/** A tree node in words: `Networks › Endpoints`, `Everything` (`org`). */
export function label(path: string): string {
  if (path === 'org') return 'Everything';
  return path
    .split('.')
    .slice(1)
    .map((step) => step.charAt(0).toUpperCase() + step.slice(1))
    .join(' › ');
}

const ABOUT: Record<string, string> = {
  org: 'Everything in the organization',
  'org.jobs': 'The job queue: each job, its input, progress and failures',
  'org.logs': 'Log entries, the live log stream and event messages',
  markets: 'Market data sources, prices and candles; feeds on or off',
  'markets.tags': 'Tags on markets',
  networks: 'Platform networks and shared chain settings',
  'networks.endpoints': 'Platform RPC endpoints of each network, with their API keys',
  'networks.routes': 'Which platform endpoint serves which calls',
  'org.networks': 'Networks, their blocks and settings',
  'org.networks.endpoints': 'Custom RPC endpoints for this organization, with their API keys',
  'org.networks.routes': 'Which organization endpoint serves which calls',
  'org.networks.transactions': 'Transactions seen on each network',
  'org.settings': 'Server settings',
  'org.stats': 'Server statistics',
  'org.triggers': 'Triggers and what they do',
  'org.triggers.runs': 'Past runs of each trigger',
  'org.users': 'Users and their scopes',
  'org.keys': 'API keys of users',
  'org.wallets': 'Wallets, their indexes and transactions',
  'org.wallets.tags': 'Tags on wallets',
};

/** What a tree node covers, one line; unknown ones as `readable`. */
export function about(path: string): string {
  return ABOUT[path] ?? readable(full(path));
}

/** What holding `path` (full) also gives, beyond its subtree: `org.wallets`. */
export function implied(path: string): string[] {
  return (DEPENDS[`${ROOT}.${path}`] ?? []).map(short);
}

/** The scope tree the organization's routes ask for, from the server's OpenAPI document: each path, ids dropped, and its parents. */
export function resourcesOf(document: unknown): Resources {
  const paths = new Set<string>();
  const routes = (document as { paths?: Record<string, Record<string, unknown>> }).paths ?? {};
  for (const item of Object.values(routes))
    for (const operation of Object.values(item)) {
      const security = (operation as { security?: Record<string, string[]>[] }).security ?? [];
      for (const template of security.flatMap((r) => Object.values(r).flat())) {
        const steps = short(template.replace(/\[[^\]]*\]/g, '').replace(/:read$/, '')).split('.');
        if (steps[0] !== 'org') continue;
        steps.forEach((_, at) => paths.add(steps.slice(0, at + 1).join('.')));
      }
    }
  // A space sorts before every name's letter: a parent before its children.
  const key = (path: string) => path.replaceAll('.', ' ');
  return [...paths].sort((a, b) => (key(a) < key(b) ? -1 : key(a) > key(b) ? 1 : 0));
}
