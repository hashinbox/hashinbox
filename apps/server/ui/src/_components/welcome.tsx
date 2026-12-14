import Box from '@mui/material/Box';
import Stack from '@mui/material/Stack';
import { ThemeProvider } from '@mui/material/styles';
import Typography from '@mui/material/Typography';
import type { ReactNode } from 'react';
import { HashinboxMark } from '@/_components/logo';
import { brand, theme } from '@/theme';

/** Dark always: the page sits on the dark cube field in either mode. */
const dark = theme('dark');

/**
 * The logged-out page: the website's cube field over the whole screen, fading
 * out to the left behind the logo and the instance's name, and the form on a
 * frosted card on the right, glass like the website's menu (an overline, a
 * title, a line, then the form). On a phone the logo comes first, above the card.
 */
export function Welcome({
  name,
  overline,
  title,
  note,
  children,
}: {
  name: string;
  overline: string;
  title: string;
  note: ReactNode;
  children: ReactNode;
}) {
  return (
    <ThemeProvider theme={dark}>
      <Box
        component="main"
        sx={{
          position: 'relative',
          flexGrow: 1,
          minHeight: '100dvh',
          display: 'grid',
          alignItems: 'center',
          px: { xs: 2, md: 8 },
          py: { xs: 4, md: 6 },
          bgcolor: '#000',
          color: '#f1f1ef',
          overflow: 'hidden',
        }}
      >
        {/* The website's cube field, fading out to the left so the name reads clearly. */}
        <Box
          aria-hidden
          sx={{
            position: 'absolute',
            inset: 0,
            background:
              'linear-gradient(90deg, rgba(0,0,0,.88) 0%, rgba(0,0,0,.6) 45%, rgba(0,0,0,0) 75%),' +
              ' url(/assets/art/welcome.webp) center / cover no-repeat',
          }}
        />
        <Box
          sx={{
            position: 'relative',
            display: 'grid',
            gridTemplateColumns: { xs: 'minmax(0, 420px)', md: 'auto minmax(0, 420px)' },
            // The logo and the card side by side, together in the middle.
            justifyContent: 'center',
            alignItems: 'center',
            gap: { xs: 3, md: 12 },
          }}
        >
          <Stack
            spacing={{ xs: 1, md: 1.5 }}
            sx={{
              alignItems: { xs: 'center', md: 'flex-start' },
              textAlign: { xs: 'center', md: 'left' },
            }}
          >
            <Stack direction="row" spacing={{ xs: 1.5, md: 2 }} sx={{ alignItems: 'center' }}>
              <Box sx={{ display: 'flex', height: { xs: 36, md: 56 } }}>
                <HashinboxMark aria-hidden style={{ height: '100%', width: 'auto' }} />
              </Box>
              <Typography
                component="h1"
                sx={{ fontFamily: brand, fontSize: { xs: 26, md: 40 }, letterSpacing: '-.01em' }}
              >
                {name}
              </Typography>
            </Stack>
            <Typography sx={{ fontSize: { xs: 14, md: 17 }, color: 'rgba(241,241,239,.72)' }}>
              Receive, track and settle crypto payments
            </Typography>
          </Stack>
          {/* Glass as the website's menu: tint, blur, a light rim, a top shine, a soft drop. */}
          <Box
            sx={{
              p: { xs: 3, sm: 4 },
              borderRadius: '20px',
              background: 'color-mix(in srgb, #000 50%, transparent)',
              backdropFilter: 'blur(16px) saturate(1.25)',
              WebkitBackdropFilter: 'blur(16px) saturate(1.25)',
              border: '1px solid rgba(255,255,255,.14)',
              boxShadow:
                'inset 0 1px 0 rgba(255,255,255,.08), 0 1px 2px rgba(0,0,0,.4), 0 8px 24px -10px rgba(0,0,0,.4)',
            }}
          >
            <Typography variant="overline" component="p">
              {overline}
            </Typography>
            <Typography variant="h2" sx={{ mt: 0.5 }}>
              {title}
            </Typography>
            <Typography variant="body2" color="text.secondary" sx={{ mt: 1, mb: 3 }}>
              {note}
            </Typography>
            {children}
          </Box>
        </Box>
      </Box>
    </ThemeProvider>
  );
}
