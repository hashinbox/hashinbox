import Box from '@mui/material/Box';
import Checkbox from '@mui/material/Checkbox';
import FormControlLabel from '@mui/material/FormControlLabel';
import Stack from '@mui/material/Stack';
import TextField from '@mui/material/TextField';
import Typography from '@mui/material/Typography';
import { useState } from 'react';
import { mono } from '@/theme';
import {
  ROOT,
  about,
  allows,
  full,
  implied,
  label,
  pack,
  readable,
  short,
  type Resources,
} from './scopes';

/** A node's level: none, read only, or full. */
type Level = '' | 'read' | 'full';

const RANK: Record<Level, number> = { '': 0, read: 1, full: 2 };

/** The scope of tree node `path` at `level`. */
function scopeOf(path: string, level: Level): string {
  const base = `${ROOT}.${path}`;
  return level === 'read' ? `${base}:read` : base;
}

/** The ancestors of `path`, the root (`org`) first; never `path` itself, so the root has none. */
function ancestors(path: string): string[] {
  const steps = path.split('.');
  return steps.slice(0, -1).map((_, at) => steps.slice(0, at + 1).join('.'));
}

/** The strongest level an ancestor of `path` (the root included) holds in `levels`, and the nearest one holding it. */
function inherited(path: string, levels: Record<string, Level>): { level: Level; from: string } {
  return ancestors(path).reduce<{ level: Level; from: string }>(
    (best, at) => {
      const level = levels[at] ?? '';
      return level !== '' && RANK[level] >= RANK[best.level] ? { level, from: at } : best;
    },
    { level: '', from: '' },
  );
}

/**
 * The scope tree, a row per node with Read and Full checkboxes (only `held`
 * ones present), plus scopes by id as text; starts at `initial` and reports
 * every change to `onChange`. A node covers its subtree, so a child shows its
 * ancestor's level checked and fixed, and can still go above it.
 */
export function Picker({
  resources,
  held,
  initial,
  onChange,
}: {
  resources: Resources;
  held: string[];
  initial: string[];
  onChange: (scopes: string[]) => void;
}) {
  const [levels, setLevels] = useState<Record<string, Level>>(() =>
    Object.fromEntries(
      resources.flatMap((path): [string, Level][] => {
        if (initial.includes(scopeOf(path, 'full'))) return [[path, 'full']];
        if (initial.includes(scopeOf(path, 'read'))) return [[path, 'read']];
        return [];
      }),
    ),
  );
  const tree = new Set(resources.flatMap((path) => [scopeOf(path, 'full'), scopeOf(path, 'read')]));
  const [extra, setExtra] = useState(() =>
    initial
      .filter((scope) => !tree.has(scope))
      .map(short)
      .join(' '),
  );

  const scopesOf = (next: Record<string, Level>, nextExtra: string) => [
    ...resources.flatMap((path) => {
      const own = next[path] ?? '';
      return RANK[own] > RANK[inherited(path, next).level] ? [scopeOf(path, own)] : [];
    }),
    ...nextExtra.split(/\s+/).filter(Boolean).map(full),
  ];
  const change = (next: Record<string, Level>, nextExtra: string) => {
    setLevels(next);
    setExtra(nextExtra);
    onChange(scopesOf(next, nextExtra));
  };

  return (
    <Box>
      <Box sx={{ border: 1, borderColor: 'divider', borderRadius: 1, px: 1.5, py: 0.5 }}>
        {resources.map((path) => {
          const above = inherited(path, levels);
          const own = levels[path] ?? '';
          const shown = Math.max(RANK[own], RANK[above.level]);
          const depth = path.split('.').length - 1;
          const also = implied(path).map((scope) => readable(full(scope)));
          // Read off: none; Full off: read; either on: that level.
          const toggle = (level: 'read' | 'full', on: boolean) =>
            change({ ...levels, [path]: on ? level : level === 'full' ? 'read' : '' }, extra);
          return (
            <Stack
              key={path}
              direction="row"
              sx={{ alignItems: 'center', py: 0.25, pl: depth * 2.5, gap: 1 }}
            >
              <Box sx={{ flex: 1, minWidth: 0 }}>
                <Typography sx={{ fontSize: 13 }}>{label(path)}</Typography>
                <Typography color="text.secondary" sx={{ fontSize: 11.5 }}>
                  {about(path)}
                  {also.length > 0 && ` · also ${also.join(', ')}`}
                </Typography>
              </Box>
              {above.level !== '' && (
                <Typography color="text.secondary" sx={{ fontSize: 11.5 }} noWrap>
                  from {label(above.from)}
                </Typography>
              )}
              {(['read', 'full'] as const).map((level) =>
                allows(held, scopeOf(path, level)) ? (
                  <FormControlLabel
                    key={level}
                    label={level === 'read' ? 'Read' : 'Full'}
                    disabled={RANK[above.level] >= RANK[level]}
                    control={
                      <Checkbox
                        size="small"
                        checked={shown >= RANK[level]}
                        onChange={(e) => toggle(level, e.target.checked)}
                        sx={{ py: 0.25 }}
                      />
                    }
                    slotProps={{ typography: { sx: { fontSize: 12.5 } } }}
                    sx={{ mr: 0, width: 64, flex: 'none' }}
                  />
                ) : (
                  <Box key={level} sx={{ width: 64, flex: 'none' }} />
                ),
              )}
            </Stack>
          );
        })}
      </Box>
      <TextField
        label="By id"
        value={extra}
        onChange={(e) => change(levels, e.target.value)}
        helperText="Space-separated, e.g. org.wallets[ethereum.mainnet.0xabc]:read"
        slotProps={{ htmlInput: { spellCheck: false, style: { fontFamily: mono } } }}
        sx={{ mt: 2 }}
      />
      <Typography
        sx={{ mt: 1.5, fontFamily: mono, fontSize: 11.5, color: 'text.secondary' }}
        aria-label="Packed scopes"
      >
        {JSON.stringify(pack(scopesOf(levels, extra)))}
      </Typography>
    </Box>
  );
}

/** Scopes one per line: as written, and what each allows. */
export function ScopeList({ scopes }: { scopes: string[] }) {
  if (scopes.length === 0)
    return (
      <Typography color="text.secondary" sx={{ fontSize: 13 }}>
        None.
      </Typography>
    );
  return (
    <Box component="ul" sx={{ m: 0, p: 0, listStyle: 'none' }}>
      {scopes.map((scope) => (
        <Stack component="li" key={scope} direction="row" spacing={1.5} sx={{ py: 0.25 }}>
          <Typography sx={{ fontFamily: mono, fontSize: 12.5, wordBreak: 'break-all' }}>
            {short(scope)}
          </Typography>
          <Typography color="text.secondary" sx={{ fontSize: 12.5 }}>
            {readable(scope)}
          </Typography>
        </Stack>
      ))}
    </Box>
  );
}
