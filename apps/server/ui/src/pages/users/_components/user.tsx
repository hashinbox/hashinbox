import Alert from '@mui/material/Alert';
import Box from '@mui/material/Box';
import Button from '@mui/material/Button';
import Chip from '@mui/material/Chip';
import Dialog from '@mui/material/Dialog';
import DialogActions from '@mui/material/DialogActions';
import DialogContent from '@mui/material/DialogContent';
import DialogTitle from '@mui/material/DialogTitle';
import Stack from '@mui/material/Stack';
import TextField from '@mui/material/TextField';
import Typography from '@mui/material/Typography';
import { useEffect, useState, type SubmitEvent } from 'react';
import {
  ownUserUpdate,
  keysListOperation,
  sessionGet,
  userUpdate,
  userUpdateOperation,
  type OrgUser,
  type UpdateUserRequest,
  type UserRead,
} from '@hashinbox/client';
import { ApiError, api } from '@/api/client';
import { Confirm } from '@/_components/confirm';
import { When } from '@/_components/when';
import { go } from '@/route';
import { mono } from '@/theme';
import { Keys } from './keys';
import { Picker, ScopeList } from './picker';
import { pack, unpack, type Resources } from './scopes';
import { Recovery } from './recovery';
import { Row, Section } from './section';
import { Sessions } from './sessions';
import { TwoFactor } from './two-factor';
import { fail, notify } from '@/store/app';
import { useCan } from '@/store/session';

/** What the logged-in user's own page reports back to the shell. */
export interface Own {
  onLogout: (everywhere: boolean) => void;
  /** The server ended every session already (password changed, 2FA off). */
  onSignedOut: () => void;
}

/**
 * One user: its profile, and with `own` (the logged-in user's page) its
 * password, keys, two-factor, session and recovery too.
 */
export function UserDetail({
  me,
  user,
  onChanged,
  own,
}: {
  me: UserRead;
  user: OrgUser;
  onChanged: () => void;
  own?: Own;
}) {
  const updates = useCan(userUpdateOperation, { id: user.id });
  const manages = updates && user.id !== me.user.id;
  const readsKeys = useCan(keysListOperation);
  const disabled = user.disabled_at != null;
  const [password, setPassword] = useState(false);
  const [disabling, setDisabling] = useState(false);

  const update = (body: UpdateUserRequest, done: string) => {
    userUpdate(api, { id: user.id, body })
      .then(() => {
        notify(done);
        onChanged();
      })
      .catch(fail);
  };

  return (
    <Box component="article" sx={{ maxWidth: 960 }}>
      <Stack direction="row" spacing={1} sx={{ alignItems: 'center' }}>
        <Typography variant="h2" component="h1" sx={{ flexGrow: 1, minWidth: 0 }} noWrap>
          {user.name}
        </Typography>
        {disabled && <Chip size="small" color="error" label="Disabled" />}
        {!user.login && <Chip size="small" label="No dashboard login" />}
      </Stack>
      <Typography color="text.secondary" sx={{ fontFamily: mono, fontSize: 13, mt: 0.5 }}>
        {user.email}
      </Typography>

      <Section
        title="Profile"
        actions={
          <>
            {own && <Button onClick={() => setPassword(true)}>Change password</Button>}
            {manages && (
              <Button onClick={() => go(['users', user.id, 'scopes'])}>Change scopes</Button>
            )}
            {manages &&
              (disabled ? (
                <Button onClick={() => update({ disabled: false }, `${user.name} enabled.`)}>
                  Enable
                </Button>
              ) : (
                <Button color="error" onClick={() => setDisabling(true)}>
                  Disable
                </Button>
              ))}
          </>
        }
      >
        <Row label="Name">{user.name}</Row>
        <Row label="Email">{user.email}</Row>
        <Row label="Created">
          <When at={user.created_at} />
        </Row>
        {user.disabled_at != null && (
          <Row label="Disabled">
            <When at={user.disabled_at} />
          </Row>
        )}
        <Row label="Scopes">
          <ScopeList scopes={unpack(user.scopes)} />
        </Row>
      </Section>

      {own && (
        <>
          {readsKeys && <Keys />}
          <TwoFactor state={me.two_factor} onChanged={onChanged} onSignedOut={own.onSignedOut} />
          <Sessions onLogout={own.onLogout} />
          <Recovery set={me.user.recovery} onChanged={onChanged} />
          <Password
            open={password}
            onClose={() => setPassword(false)}
            onChanged={() => {
              setPassword(false);
              notify('Password changed: your other sessions are signed out.');
            }}
          />
        </>
      )}

      <Confirm
        open={disabling}
        title={`Disable ${user.name}`}
        phrase={user.email}
        action="Disable"
        onClose={() => setDisabling(false)}
        onConfirm={() => {
          setDisabling(false);
          update({ disabled: true }, `${user.name} disabled.`);
        }}
      >
        The user and its keys are refused in this organization from the next request on.
      </Confirm>
    </Box>
  );
}

/** Another user's scopes page, picked from the caller's (`held`). */
export function ChangeScopes({
  user,
  held,
  resources,
  onChanged,
}: {
  user: OrgUser;
  held: string[];
  resources: Resources;
  onChanged: () => void;
}) {
  const [scopes, setScopes] = useState(() => unpack(user.scopes));
  const [busy, setBusy] = useState(false);
  const back = () => go(['users', user.id]);

  const save = () => {
    setBusy(true);
    userUpdate(api, { id: user.id, body: { scopes: pack(scopes) } })
      .then(() => {
        notify(`${user.name}'s scopes changed.`);
        onChanged();
        back();
      })
      .catch(fail)
      .finally(() => setBusy(false));
  };

  return (
    <Box component="article" sx={{ maxWidth: 960 }}>
      <Stack direction="row" spacing={2} sx={{ alignItems: 'center', mb: 2 }}>
        <Typography variant="h2" component="h1" sx={{ flexGrow: 1, minWidth: 0 }} noWrap>
          {user.name}'s scopes
        </Typography>
        <Button color="inherit" onClick={back}>
          Cancel
        </Button>
        <Button variant="contained" loading={busy} onClick={save}>
          Save
        </Button>
      </Stack>
      <Typography color="text.secondary" sx={{ fontSize: 13, mb: 2 }}>
        Narrowing a user here narrows its keys at once.
      </Typography>
      <Picker
        resources={resources}
        held={held}
        initial={unpack(user.scopes)}
        onChange={setScopes}
      />
    </Box>
  );
}

/**
 * The logged-in user's new password (`PUT /api/user`), asking for the current
 * one unless the session was opened with the recovery words (a forgotten
 * password); the server ends every other session and renews this one.
 */
function Password({
  open,
  onClose,
  onChanged,
}: {
  open: boolean;
  onClose: () => void;
  onChanged: () => void;
}) {
  const [current, setCurrent] = useState('');
  const [next, setNext] = useState('');
  const [repeat, setRepeat] = useState('');
  const [problem, setProblem] = useState<string | null>(null);
  // Signed in with the recovery words: the server asks no current password.
  const [recovered, setRecovered] = useState(false);
  const mismatch = repeat !== '' && repeat !== next;

  useEffect(() => {
    sessionGet(api)
      .then((session) => setRecovered(session.amr.includes('passphrase')))
      .catch(fail);
  }, []);

  const close = () => {
    setCurrent('');
    setNext('');
    setRepeat('');
    setProblem(null);
    onClose();
  };

  const submit = (event: SubmitEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (next !== repeat) return;
    setProblem(null);
    const body = recovered ? { password: next } : { password: next, current_password: current };
    ownUserUpdate(api, { body })
      .then(() => {
        close();
        onChanged();
      })
      .catch((error: unknown) => setProblem(ApiError.wrap(error).message));
  };

  return (
    <Dialog open={open} onClose={close} fullWidth maxWidth="xs">
      <Box component="form" onSubmit={submit}>
        <DialogTitle variant="h3">Change password</DialogTitle>
        <DialogContent>
          <Stack spacing={2} sx={{ pt: 1 }}>
            {!recovered && (
              <TextField
                label="Current password"
                type="password"
                autoComplete="current-password"
                value={current}
                onChange={(e) => setCurrent(e.target.value)}
                autoFocus
                required
              />
            )}
            <TextField
              label="New password"
              type="password"
              autoComplete="new-password"
              value={next}
              onChange={(e) => setNext(e.target.value)}
              autoFocus={recovered}
              helperText="8 characters at least"
              slotProps={{ htmlInput: { minLength: 8 } }}
              required
            />
            <TextField
              label="Repeat new password"
              type="password"
              autoComplete="new-password"
              value={repeat}
              onChange={(e) => setRepeat(e.target.value)}
              error={mismatch}
              helperText={mismatch ? 'The passwords differ.' : ' '}
              required
            />
            <Typography color="text.secondary" sx={{ fontSize: 12.5 }}>
              Every other session you and your keys issued is signed out; this one stays.
            </Typography>
            {problem && <Alert severity="error">{problem}</Alert>}
          </Stack>
        </DialogContent>
        <DialogActions>
          <Button color="inherit" onClick={close}>
            Cancel
          </Button>
          <Button type="submit" variant="contained" disabled={mismatch}>
            Change
          </Button>
        </DialogActions>
      </Box>
    </Dialog>
  );
}
