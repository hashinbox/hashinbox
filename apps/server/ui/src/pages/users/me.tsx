import Box from '@mui/material/Box';
import { useEffect, useState } from 'react';
import { keysCreateOperation, keysListOperation, type UserRead } from '@hashinbox/client';
import { openapi } from '@/api/client';
import { useSegments } from '@/route';
import { NewKey } from './_components/keys';
import { inOrg, resourcesOf, type Resources } from './_components/scopes';
import { UserDetail, type Own } from './_components/user';
import { fail } from '@/store/app';
import { useCan, useSession } from '@/store/session';

/** The logged-in user's own page (`GET /api/user`), whatever its scopes. */
export function Me({
  me,
  onMe,
  own,
}: {
  me: UserRead;
  /** The logged-in user changed: read it again. */
  onMe: () => void;
  own: Own;
}) {
  const [resources, setResources] = useState<Resources>([]);
  const held = useSession((s) => s.held);
  const [, sub, action] = useSegments();
  // `user/keys/new`: a new key.
  const readsKeys = useCan(keysListOperation);
  const creates = useCan(keysCreateOperation);
  const creating = sub === 'keys' && action === 'new' && readsKeys && creates;

  useEffect(() => {
    openapi()
      .then((document) => setResources(resourcesOf(document)))
      .catch(fail);
  }, []);

  return (
    <Box sx={{ px: { xs: 2, md: 4 }, py: { xs: 2.5, md: 3.5 }, minWidth: 0 }}>
      {creating ? (
        <NewKey held={inOrg([...held].map(String))} resources={resources} />
      ) : (
        <UserDetail me={me} user={{ ...me.user, scopes: held.pack() }} onChanged={onMe} own={own} />
      )}
    </Box>
  );
}
