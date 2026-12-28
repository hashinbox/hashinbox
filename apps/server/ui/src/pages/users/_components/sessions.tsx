import Button from '@mui/material/Button';
import { useEffect, useState } from 'react';
import { sessionGet, type SessionRead } from '@hashinbox/client';
import { api } from '@/api/client';
import { When } from '@/_components/when';
import { Row, Section } from './section';
import { fail } from '@/store/app';

/** This browser's session: when it was issued, when it ends; log out. */
export function Sessions({ onLogout }: { onLogout: (everywhere: boolean) => void }) {
  const [session, setSession] = useState<SessionRead | null>(null);

  useEffect(() => {
    sessionGet(api).then(setSession).catch(fail);
  }, []);

  return (
    <Section
      title="Session"
      actions={
        <>
          <Button onClick={() => onLogout(false)}>Log out</Button>
          <Button color="error" onClick={() => onLogout(true)}>
            Log out everywhere
          </Button>
        </>
      }
    >
      {session && (
        <>
          <Row label="Issued">
            <When at={session.issued_at * 1000} />
          </Row>
          <Row label="Expires">
            <When at={session.expires_at * 1000} />
          </Row>
        </>
      )}
    </Section>
  );
}
