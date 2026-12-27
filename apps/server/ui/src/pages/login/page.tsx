import Alert from '@mui/material/Alert';
import Button from '@mui/material/Button';
import Link from '@mui/material/Link';
import Stack from '@mui/material/Stack';
import TextField from '@mui/material/TextField';
import { useState, type SubmitEvent } from 'react';
import { ownUserUpdate, sessionCreate } from '@hashinbox/client';
import { ApiError, Reason, api } from '@/api/client';
import { Welcome } from '@/_components/welcome';
import { useTotp } from '@/store/totp';
import { mono } from '@/theme';

const MIN = 8;

function problemOf(error: unknown): string {
  return ApiError.wrap(error).message;
}

/**
 * Email and password, or (forgot password) the recovery passphrase, then
 * the two-factor code when the server asks for it (`useTotp`);
 * `onSession` once the browser holds the session's cookie. After a
 * passphrase sign-in a new password is asked first.
 */
export function Login({
  instance,
  onSession,
}: {
  /** The name the scene shows. */
  instance: string;
  onSession: () => void;
}) {
  const [email, setEmail] = useState('');
  const [password, setPassword] = useState('');
  const [passphrase, setPassphrase] = useState('');
  const [recovering, setRecovering] = useState(false);
  const [totp, setTotp] = useState('');
  const asked = useTotp((s) => s.asked);
  // A code sent, its answer not here yet.
  const [verifying, setVerifying] = useState(false);
  const asksCode = asked !== null || verifying;
  const [problem, setProblem] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  // Signed in with the passphrase: the new password is next.
  const [recovered, setRecovered] = useState(false);
  const wrong = recovering
    ? 'email, passphrase or code is wrong'
    : 'email, password or code is wrong';

  const submit = (event: SubmitEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (asked) {
      setVerifying(true);
      asked.answer(totp.trim());
      return;
    }
    setBusy(true);
    setProblem(null);
    const secret = recovering
      ? { passphrase: passphrase.trim().split(/\s+/).join(' ') }
      : { password };
    const login = { email: email.trim(), ...secret };
    // The dashboard opens with the session; a passphrase's waits for the new password.
    sessionCreate(api, { body: login })
      .then(() => {
        if (recovering) setRecovered(true);
        else onSession();
      })
      .catch((error: unknown) => {
        const failure = ApiError.wrap(error);
        // The code was asked, and cancelled.
        if (failure.reason === Reason.TotpRequired) return;
        if (failure.reason === Reason.WrongCredentials) setProblem(wrong);
        else setProblem(failure.message);
      })
      .finally(() => {
        setBusy(false);
        setVerifying(false);
        setTotp('');
      });
  };

  if (recovered) return <NewPassword instance={instance} onSession={onSession} />;

  return (
    <Welcome
      name={instance}
      overline={recovering ? 'Forgot password' : 'Log in'}
      title={asksCode ? 'Two-factor code' : recovering ? 'Recovery passphrase' : 'Welcome back'}
      note={
        asksCode
          ? 'Enter the 6-digit code your authenticator app shows.'
          : recovering
            ? 'Your email and your 12-word recovery passphrase. You set a new password next.'
            : 'The session stays in this browser until you log out.'
      }
    >
      <Stack component="form" spacing={2} onSubmit={submit}>
        {!asksCode && (
          <>
            <TextField
              label="Email"
              type="email"
              autoComplete="username"
              value={email}
              onChange={(e) => setEmail(e.target.value)}
              autoFocus
              required
            />
            {recovering ? (
              <TextField
                label="Recovery passphrase"
                value={passphrase}
                onChange={(e) => setPassphrase(e.target.value)}
                multiline
                minRows={3}
                autoComplete="off"
                slotProps={{ htmlInput: { spellCheck: false, style: { fontFamily: mono } } }}
                required
              />
            ) : (
              <TextField
                label="Password"
                type="password"
                autoComplete="current-password"
                value={password}
                onChange={(e) => setPassword(e.target.value)}
                required
              />
            )}
          </>
        )}
        {asksCode && (
          <TextField
            label="Code"
            value={totp}
            onChange={(e) => setTotp(e.target.value)}
            autoComplete="one-time-code"
            slotProps={{ htmlInput: { inputMode: 'numeric', pattern: '[0-9]{6}', maxLength: 6 } }}
            autoFocus
            required
          />
        )}
        {asked?.error.reason === Reason.WrongCredentials && (
          <Alert severity="error">The code is wrong.</Alert>
        )}
        {problem && <Alert severity="error">{problem}</Alert>}
        <Stack direction="row" spacing={1} sx={{ justifyContent: 'flex-end' }}>
          {asksCode && (
            <Button
              color="inherit"
              onClick={() => {
                setProblem(null);
                asked?.answer(undefined);
              }}
            >
              Back
            </Button>
          )}
          <Button type="submit" variant="contained" disabled={busy && !asked}>
            {asksCode ? 'Verify' : 'Log in'}
          </Button>
        </Stack>
        {!asksCode && (
          <Link
            component="button"
            type="button"
            color="text.secondary"
            sx={{ alignSelf: 'flex-start', fontSize: 13 }}
            onClick={() => {
              setRecovering(!recovering);
              setProblem(null);
            }}
          >
            {recovering ? 'Log in with a password' : 'Forgot password?'}
          </Link>
        )}
      </Stack>
    </Welcome>
  );
}

/**
 * Right after a passphrase sign-in: the new password (`PUT /api/user`), whose
 * answer renews the session.
 */
function NewPassword({ instance, onSession }: { instance: string; onSession: () => void }) {
  const [password, setPassword] = useState('');
  const [repeat, setRepeat] = useState('');
  const [problem, setProblem] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const mismatch = repeat !== '' && repeat !== password;

  const submit = (event: SubmitEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (password !== repeat) return;
    setBusy(true);
    setProblem(null);
    ownUserUpdate(api, { body: { password } })
      .then(onSession)
      .catch((error: unknown) => setProblem(problemOf(error)))
      .finally(() => setBusy(false));
  };

  return (
    <Welcome
      name={instance}
      overline="Forgot password"
      title="Set a new password"
      note="Signed in with the recovery passphrase. Your other sessions end."
    >
      <Stack component="form" spacing={2} onSubmit={submit}>
        <TextField
          label="New password"
          type="password"
          autoComplete="new-password"
          value={password}
          onChange={(e) => setPassword(e.target.value)}
          helperText={`${MIN} characters at least`}
          slotProps={{ htmlInput: { minLength: MIN } }}
          autoFocus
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
        {problem && <Alert severity="error">{problem}</Alert>}
        <Stack direction="row" sx={{ justifyContent: 'flex-end' }}>
          <Button type="submit" variant="contained" disabled={busy || mismatch}>
            Continue
          </Button>
        </Stack>
      </Stack>
    </Welcome>
  );
}
