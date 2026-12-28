import Alert from '@mui/material/Alert';
import Box from '@mui/material/Box';
import Button from '@mui/material/Button';
import Checkbox from '@mui/material/Checkbox';
import FormControlLabel from '@mui/material/FormControlLabel';
import Stack from '@mui/material/Stack';
import TextField from '@mui/material/TextField';
import Typography from '@mui/material/Typography';
import { useState, type SubmitEvent } from 'react';
import { usersCreate, type OrgUser } from '@hashinbox/client';
import { ApiError, Reason, api } from '@/api/client';
import { go } from '@/route';
import { mono } from '@/theme';
import { Picker } from './picker';
import { pack, short, type Resources } from './scopes';
import { notify } from '@/store/app';

/** 64 symbols: a byte's low 6 bits pick one without bias. */
const ALPHABET = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_';

/** 20 random symbols, 120 bits. */
function generated(): string {
  const bytes = crypto.getRandomValues(new Uint8Array(20));
  return Array.from(bytes, (b) => ALPHABET[b & 63]).join('');
}

/** What the create answer's failure means to the admin. */
function problemOf(error: unknown): string {
  const failure = ApiError.wrap(error);
  if (failure.kind === 'already_exists') return 'A user with this email already exists.';
  const scope = failure.details.metadata?.scope;
  if (failure.reason === Reason.MissingScope && scope) return `You can't grant ${short(scope)}.`;
  return failure.message;
}

/**
 * A new user (`POST /api/org/users`) page: email, name, a typed or generated
 * password, scopes from the caller's; a generated password is shown once after.
 */
export function AddUser({
  held,
  resources,
  onCreated,
}: {
  held: string[];
  resources: Resources;
  onCreated: () => void;
}) {
  const [email, setEmail] = useState('');
  const [name, setName] = useState('');
  const [generate, setGenerate] = useState(false);
  const [password, setPassword] = useState('');
  const [repeat, setRepeat] = useState('');
  const [scopes, setScopes] = useState<string[]>([]);
  const [problem, setProblem] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [shown, setShown] = useState<{ user: OrgUser; password: string } | null>(null);
  const mismatch = !generate && repeat !== '' && repeat !== password;

  const submit = (event: SubmitEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (!generate && password !== repeat) return;
    setBusy(true);
    setProblem(null);
    const secret = generate ? generated() : password;
    const body = { email: email.trim(), name: name.trim(), password: secret, scopes: pack(scopes) };
    usersCreate(api, { body })
      .then(({ user }) => {
        onCreated();
        if (generate) {
          setShown({ user, password: secret });
          return;
        }
        notify(`${user.name} added.`);
        go(['users', user.id]);
      })
      .catch((error: unknown) => setProblem(problemOf(error)))
      .finally(() => setBusy(false));
  };

  if (shown)
    return (
      <Box component="article" sx={{ maxWidth: 960 }}>
        <Stack direction="row" spacing={2} sx={{ alignItems: 'center', mb: 2 }}>
          <Typography variant="h2" component="h1" sx={{ flexGrow: 1 }}>
            {shown.user.name} added
          </Typography>
          <Button
            onClick={() => {
              navigator.clipboard.writeText(shown.password).then(
                () => notify('Password copied.'),
                () => notify('Copy failed: select the password and copy it by hand.', true),
              );
            }}
          >
            Copy password
          </Button>
          <Button variant="contained" onClick={() => go(['users', shown.user.id])}>
            Done
          </Button>
        </Stack>
        <Alert severity="warning" sx={{ mb: 2 }}>
          Copy the password now: it is shown this once. Hand it over safely and ask{' '}
          {shown.user.email} to change it on /user.
        </Alert>
        <Box
          sx={{
            p: 1.5,
            border: 1,
            borderColor: 'divider',
            borderRadius: 1,
            fontFamily: mono,
            fontSize: 13,
            wordBreak: 'break-all',
            userSelect: 'all',
          }}
        >
          {shown.password}
        </Box>
      </Box>
    );

  return (
    <Box component="form" onSubmit={submit} sx={{ maxWidth: 960 }}>
      <Stack direction="row" spacing={2} sx={{ alignItems: 'center', mb: 2 }}>
        <Typography variant="h2" component="h1" sx={{ flexGrow: 1 }}>
          Add user
        </Typography>
        <Button color="inherit" onClick={() => go(['users'])}>
          Cancel
        </Button>
        <Button type="submit" variant="contained" loading={busy} disabled={mismatch}>
          Add
        </Button>
      </Stack>
      <Stack spacing={2}>
        <TextField
          label="Email"
          type="email"
          autoComplete="off"
          value={email}
          onChange={(e) => setEmail(e.target.value)}
          autoFocus
          required
        />
        <TextField
          label="Name"
          value={name}
          onChange={(e) => setName(e.target.value)}
          slotProps={{ htmlInput: { maxLength: 128 } }}
          required
        />
        <FormControlLabel
          label="Generate a password"
          control={<Checkbox checked={generate} onChange={(e) => setGenerate(e.target.checked)} />}
        />
        {!generate && (
          <>
            <TextField
              label="Initial password"
              type="password"
              autoComplete="new-password"
              value={password}
              onChange={(e) => setPassword(e.target.value)}
              helperText="8 characters at least"
              slotProps={{ htmlInput: { minLength: 8 } }}
              required
            />
            <TextField
              label="Repeat password"
              type="password"
              autoComplete="new-password"
              value={repeat}
              onChange={(e) => setRepeat(e.target.value)}
              error={mismatch}
              helperText={mismatch ? 'The passwords differ.' : ' '}
              required
            />
          </>
        )}
        <Picker resources={resources} held={held} initial={[]} onChange={setScopes} />
        {scopes.length === 0 && (
          <Typography color="text.secondary" sx={{ fontSize: 12.5 }}>
            No scope: the user can only see its own /user page.
          </Typography>
        )}
        {problem && <Alert severity="error">{problem}</Alert>}
      </Stack>
    </Box>
  );
}
