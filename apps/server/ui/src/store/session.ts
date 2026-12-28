// Who is logged in. The session itself is the browser's cookie
// (`hashinbox_session`), which no script sees: this holds the user it is
// (`GET /api/user`) and what they may do here.
import { create } from 'zustand';
import {
  can,
  DEPENDS,
  Scopes,
  type Operation,
  type OrganizationRead,
  type UserRead,
} from '@hashinbox/client';

interface SessionState {
  /** The logged-in user; null: nobody; undefined: not asked yet. */
  me: UserRead | null | undefined;
  /** What `me` may do: everywhere, and in this organization. */
  held: Scopes;
  /** The server refused the session sent: the layout says so. */
  ended: boolean;
  /** `me` read, in organization `org`. */
  setMe: (me: UserRead, org: OrganizationRead | null) => void;
  /** Forgets the user; `ended`: the server refused the session. */
  logout: (ended?: boolean) => void;
}

export const useSession = create<SessionState>()((set) => ({
  me: undefined,
  held: new Scopes(),
  ended: false,
  setMe: (me, org) => {
    const here = me.organizations.find((organization) => organization.id === org?.id);
    const held = [...Scopes.parse(me.user.scopes), ...Scopes.parse(here?.scopes ?? {})];
    set({ me, held: new Scopes(held).compress(), ended: false });
  },
  logout: (ended = false) => set({ me: null, held: new Scopes(), ended }),
}));

/** [`useCan`], asked once, outside a component. */
export function may(operation: Operation): boolean {
  return can(useSession.getState().held.expand(DEPENDS), operation, {});
}

/** Whether the user holds every scope `operation` needs for `params`. */
export function useCan(operation: Operation, params: object = {}): boolean {
  return useSession(({ me, held }) => !!me && can(held.expand(DEPENDS), operation, params));
}
