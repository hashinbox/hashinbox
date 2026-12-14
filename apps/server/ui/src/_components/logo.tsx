import type { SVGProps } from 'react';

interface Props extends Omit<SVGProps<SVGSVGElement>, 'color' | 'height' | 'opacity'> {
  height?: number;
  color?: string;
  opacity?: number;
  title?: string;
}

/** The top tile, then each side's three layers, top to bottom: the website's mark. */
const TOP =
  'M121 19.5Q128 16 135 19.5L209 56.5Q216 60 209 63.5L135 100.5Q128 104 121 100.5L47 63.5Q40 60 47 56.5Z';
const LEFT = [
  'M32 72Q32 64 39 67.5L120.5 108Q124 110 124 114L124 138Q124 142 120.5 140L39 99.5Q32 96 32 88Z',
  'M32 120Q32 112 39 115.5L120.5 156Q124 158 124 162L124 186Q124 190 120.5 188L39 147.5Q32 144 32 136Z',
  'M32 168Q32 160 39 163.5L120.5 204Q124 206 124 210L124 234Q124 238 120.5 236L39 195.5Q32 192 32 184Z',
];
const RIGHT = [
  'M132 114Q132 110 135.5 108L217 67.5Q224 64 224 72L224 88Q224 96 217 99.5L135.5 140Q132 142 132 138Z',
  'M132 162Q132 158 135.5 156L217 115.5Q224 112 224 120L224 136Q224 144 217 147.5L135.5 188Q132 190 132 186Z',
  'M132 210Q132 206 135.5 204L217 163.5Q224 160 224 168L224 184Q224 192 217 195.5L135.5 236Q132 238 132 234Z',
];
/** Each layer fainter than the one above it. */
const FADE = [1, 0.6, 0.35];

/** The hashinbox mark (a tile over two stacks of layers), square, filled with `color`. */
export function HashinboxMark({
  height = 20,
  color = 'currentColor',
  title = 'hashinbox',
  ...rest
}: Props) {
  return (
    <svg
      xmlns="http://www.w3.org/2000/svg"
      viewBox="0 0 256 256"
      height={height}
      width={height}
      fill={color}
      role="img"
      {...rest}
    >
      <title>{title}</title>
      <path transform="translate(128 60) scale(.84) translate(-128 -60)" d={TOP} />
      <g transform="translate(-4 0)">
        {LEFT.map((d, i) => (
          <path key={d} d={d} fillOpacity={FADE[i]} />
        ))}
      </g>
      <g transform="translate(4 0)">
        {RIGHT.map((d, i) => (
          <path key={d} d={d} fillOpacity={FADE[i]} />
        ))}
      </g>
    </svg>
  );
}
