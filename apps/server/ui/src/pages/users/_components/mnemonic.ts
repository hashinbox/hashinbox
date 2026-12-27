// Hand-written: the recovery passphrase's 12 BIP39 English words, made where
// they are shown, so only `PUT /api/user/recovery` sends them (the server keeps
// their hash).

import { ENGLISH } from './wordlist';

const WORDLIST = ENGLISH.split(' ');

/** The 12 BIP39 words of 16 bytes of `entropy`, joined by single spaces. */
export async function mnemonicOf(entropy: Uint8Array<ArrayBuffer>): Promise<string> {
  if (entropy.length !== 16) throw new RangeError('entropy is 16 bytes');
  // 128 bits, then the first 4 bits of their SHA-256: 12 words of 11 bits.
  const hash = new Uint8Array(await crypto.subtle.digest('SHA-256', entropy));
  const bits = [...entropy, hash[0] ?? 0];
  const words: string[] = [];
  for (let word = 0; word < 12; word++) {
    let value = 0;
    for (let bit = 0; bit < 11; bit++) {
      const at = word * 11 + bit;
      value = (value << 1) | (((bits[at >> 3] ?? 0) >> (7 - (at & 7))) & 1);
    }
    words.push(WORDLIST[value] ?? '');
  }
  return words.join(' ');
}

/** 12 new BIP39 words: 128 bits from `crypto.getRandomValues`. */
export function generateMnemonic(): Promise<string> {
  return mnemonicOf(crypto.getRandomValues(new Uint8Array(16)));
}
