import Add from '@mui/icons-material/Add';
import People from '@mui/icons-material/People';
import Box from '@mui/material/Box';
import IconButton from '@mui/material/IconButton';
import Tooltip from '@mui/material/Tooltip';
import { useCallback, useEffect, useState } from 'react';
import {
  userUpdateOperation,
  usersCreateOperation,
  usersList,
  type OrgUser,
  type UserRead,
} from '@hashinbox/client';
import { api, openapi } from '@/api/client';
import { Empty } from '@/_components/empty';
import { Side, SideItem } from '@/_components/side';
import { Split } from '@/_components/split';
import { go, useSegments } from '@/route';
import { AddUser } from './_components/add';
import { inOrg, resourcesOf, type Resources } from './_components/scopes';
import { ChangeScopes, UserDetail } from './_components/user';
import { fail } from '@/store/app';
import { useCan, useSession } from '@/store/session';

/** Every user of the organization, page by page. */
async function allUsers(): Promise<OrgUser[]> {
  const users: OrgUser[] = [];
  let cursor: string | undefined;
  do {
    const page = await usersList(api, { limit: 500, ...(cursor !== undefined && { cursor }) });
    users.push(...page.users);
    cursor = page.next_cursor ?? undefined;
  } while (cursor !== undefined);
  return users;
}

/** Green active, red disabled, grey without a dashboard login. */
function dotOf(user: OrgUser): { color: string; label: string } {
  if (user.disabled_at != null) return { color: 'error.main', label: 'Disabled' };
  if (!user.login) return { color: 'text.disabled', label: 'No dashboard login' };
  return { color: 'success.main', label: 'Active' };
}

/** Every user beside the one open (`users/{id}`); the caller holds `users:read`. */
export function Users({ me, onMe }: { me: UserRead; onMe: () => void }) {
  const [users, setUsers] = useState<OrgUser[] | null>(null);
  const [resources, setResources] = useState<Resources>([]);
  const [, id, sub] = useSegments();
  const scopes = useSession((s) => s.held);
  const held = inOrg([...scopes].map(String));
  const creates = useCan(usersCreateOperation);
  const updates = useCan(userUpdateOperation, { id: id ?? '' });

  const refresh = useCallback(() => {
    allUsers().then(setUsers).catch(fail);
  }, []);

  useEffect(refresh, [refresh]);

  useEffect(() => {
    openapi()
      .then((document) => setResources(resourcesOf(document)))
      .catch(fail);
  }, []);

  const current = users?.find((u) => u.id === id) ?? null;
  // `users/new`: a new user; `users/{id}/scopes`: another user's scopes.
  const adding = id === 'new' && creates;
  const scoping = sub === 'scopes' && updates && current !== null && current.id !== me.user.id;

  return (
    <Split
      columns="minmax(220px, 280px) minmax(0, 1fr)"
      open={current !== null || adding}
      onClose={() => go(['users'])}
      list={
        <Side
          title="Users"
          {...(users && { count: String(users.length) })}
          empty={users?.length === 0 && 'No user.'}
          actions={
            creates && (
              <Tooltip title="Add user">
                <IconButton
                  size="small"
                  aria-label="Add user"
                  onClick={(e) => {
                    e.currentTarget.blur();
                    go(['users', 'new']);
                  }}
                >
                  <Add fontSize="small" />
                </IconButton>
              </Tooltip>
            )
          }
        >
          {users?.map((u) => (
            <SideItem
              key={u.id}
              name={u.id === me.user.id ? `${u.name} (you)` : u.name}
              dot={dotOf(u)}
              detail={u.email}
              selected={u.id === current?.id}
              onClick={() => go(['users', u.id])}
            />
          ))}
        </Side>
      }
      detail={
        <Box sx={{ px: { xs: 2, md: 4 }, py: { xs: 2.5, md: 3.5 }, minWidth: 0 }}>
          {adding ? (
            <AddUser held={held} resources={resources} onCreated={refresh} />
          ) : current && scoping ? (
            <ChangeScopes
              key={current.id}
              user={current}
              held={held}
              resources={resources}
              onChanged={refresh}
            />
          ) : current ? (
            <UserDetail
              key={current.id}
              me={me}
              user={current}
              onChanged={() => {
                refresh();
                onMe();
              }}
            />
          ) : (
            <Empty icon={<People />} title="Users">
              A user logs in to this dashboard and issues keys for servers. Pick one to see its
              scopes; your own keys, two-factor and session are on your page.
            </Empty>
          )}
        </Box>
      }
    />
  );
}
