import Alert from '@mui/material/Alert';
import Box from '@mui/material/Box';
import Button from '@mui/material/Button';
import Dialog from '@mui/material/Dialog';
import DialogActions from '@mui/material/DialogActions';
import DialogContent from '@mui/material/DialogContent';
import DialogContentText from '@mui/material/DialogContentText';
import DialogTitle from '@mui/material/DialogTitle';
import Link from '@mui/material/Link';
import TextField from '@mui/material/TextField';
import Typography from '@mui/material/Typography';
import { useEffect, useRef, useState, type ReactNode, type SubmitEvent } from 'react';
import { recoveryDelete, recoveryUpdate } from '@hashinbox/client';
import { ApiError, Reason, api } from '@/api/client';
import { go, href } from '@/route';
import { generateMnemonic } from './mnemonic';
import { NewPassphrase } from './passphrase';
import { Row, Section } from './section';
import { notify } from '@/store/app';

/** The section's anchor, which the dashboard's banner links to. */
const ANCHOR = 'recovery';
/** Where this browser remembers the banner was dismissed. */
const DISMISSED_KEY = 'hashinbox.recovery.dismissed';

/**
 * The logged-in user's own recovery passphrase (`/api/user/recovery`):
 * whether it is set, and create, replace or remove it, each asking for the
 * current password. The words are made here, sent once and shown once.
 */
export function Recovery({ set, onChanged }: { set: boolean; onChanged: () => void }) {
  const [asking, setAsking] = useState<'create' | 'remove' | null>(null);
  const [words, setWords] = useState<string[] | null>(null);
  const anchor = useRef<HTMLDivElement>(null);

  // Linked from the dashboard's banner: scrolled to once shown.
  useEffect(() => {
    if (window.location.hash === `#${ANCHOR}`)
      anchor.current?.scrollIntoView({ behavior: 'smooth' });
  }, []);

  // Made here; the server keeps only their hash.
  const create = async (current_password: string) => {
    const passphrase = await generateMnemonic();
    await recoveryUpdate(api, { body: { passphrase, current_password } });
    setWords(passphrase.split(' '));
  };

  const remove = async (current_password: string) => {
    await recoveryDelete(api, { body: { current_password } });
    notify('Recovery passphrase removed: the words sign you in no more.');
  };

  const close = () => setAsking(null);
  const done = () => {
    close();
    onChanged();
  };

  return (
    <Box ref={anchor} id={ANCHOR}>
      <Section
        title="Recovery passphrase"
        actions={
          <>
            <Button onClick={() => setAsking('create')}>{set ? 'Replace' : 'Create'}</Button>
            {set && (
              <Button color="error" onClick={() => setAsking('remove')}>
                Remove
              </Button>
            )}
          </>
        }
      >
        <Row label="State">{set ? 'Set' : 'Not set'}</Row>
        <Typography color="text.secondary" sx={{ fontSize: 13, mt: 1 }}>
          12 words that sign you in without your password. Keep them offline.
        </Typography>
      </Section>

      {asking === 'create' && (
        <Prove
          title={set ? 'Replace the recovery passphrase' : 'Create a recovery passphrase'}
          action={set ? 'Replace' : 'Create'}
          prove={create}
          onClose={close}
          onDone={done}
        >
          {set && 'The old words stop working. '}Your other sessions are signed out.
        </Prove>
      )}
      {asking === 'remove' && (
        <Prove
          title="Remove the recovery passphrase"
          action="Remove"
          prove={remove}
          onClose={close}
          onDone={done}
        >
          The words sign you in no more.
        </Prove>
      )}
      {words && (
        <NewPassphrase key={words.join(' ')} words={words} onClose={() => setWords(null)} />
      )}
    </Box>
  );
}

/** Asks for the current password, then does `prove` with it; `onDone` after. */
function Prove({
  title,
  action,
  prove,
  onClose,
  onDone,
  children,
}: {
  title: string;
  action: string;
  prove: (password: string) => Promise<void>;
  onClose: () => void;
  onDone: () => void;
  children: ReactNode;
}) {
  const [password, setPassword] = useState('');
  const [problem, setProblem] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const submit = (event: SubmitEvent<HTMLFormElement>) => {
    event.preventDefault();
    setBusy(true);
    setProblem(null);
    prove(password)
      .then(onDone)
      .catch((error: unknown) => {
        const failure = ApiError.wrap(error);
        const wrong = failure.reason === Reason.WrongCredentials;
        setProblem(wrong ? 'The password is wrong.' : failure.message);
        setBusy(false);
      });
  };

  return (
    <Dialog open onClose={onClose} fullWidth maxWidth="xs">
      <Box component="form" onSubmit={submit}>
        <DialogTitle variant="h3">{title}</DialogTitle>
        <DialogContent>
          <DialogContentText sx={{ fontSize: 13, mb: 2 }}>{children}</DialogContentText>
          <TextField
            label="Current password"
            type="password"
            autoComplete="current-password"
            value={password}
            onChange={(e) => setPassword(e.target.value)}
            autoFocus
            required
          />
          {problem && (
            <Alert severity="error" sx={{ mt: 2 }}>
              {problem}
            </Alert>
          )}
        </DialogContent>
        <DialogActions>
          <Button color="inherit" onClick={onClose}>
            Cancel
          </Button>
          <Button type="submit" variant="contained" loading={busy}>
            {action}
          </Button>
        </DialogActions>
      </Box>
    </Dialog>
  );
}

function dismissed(): boolean {
  try {
    return localStorage.getItem(DISMISSED_KEY) !== null;
  } catch {
    return false;
  }
}

/** The dashboard's dismissible nudge for a user without a recovery passphrase. */
export function RecoveryBanner() {
  const [shown, setShown] = useState(() => !dismissed());

  if (!shown) return null;
  const target = `${href(['user'])}#${ANCHOR}`;
  return (
    <Alert
      severity="warning"
      sx={{ mb: 2.5 }}
      onClose={() => {
        setShown(false);
        try {
          localStorage.setItem(DISMISSED_KEY, '1');
        } catch {
          /* private window */
        }
      }}
    >
      No recovery passphrase yet.{' '}
      <Link
        href={target}
        onClick={(e) => {
          e.preventDefault();
          go(['user']);
          window.history.replaceState(null, '', target);
        }}
      >
        Create one
      </Link>
    </Alert>
  );
}
