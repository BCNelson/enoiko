import { describe, expect, it } from 'vitest';
import { fileToBase64 } from './adminSecurityRules';

// The bundle's signature covers its EXACT bytes. Reading the upload as text
// and re-encoding it (FileReader.readAsText → btoa) mangles anything outside
// Latin-1 and turns a valid bundle into `bad_signature`, which looks like a
// tampered feed rather than a client bug.
describe('fileToBase64', () => {
	it('round-trips arbitrary bytes, including non-UTF-8 and multibyte text', async () => {
		const bytes = new Uint8Array([0x00, 0xff, 0x80, 0x7f, ...new TextEncoder().encode('é→✓')]);
		const b64 = await fileToBase64(new Blob([bytes]));
		const back = Uint8Array.from(atob(b64), (c) => c.charCodeAt(0));
		expect(Array.from(back)).toEqual(Array.from(bytes));
	});

	// One `String.fromCharCode(...bytes)` over a large array overflows the
	// engine's argument limit; the helper chunks.
	it('handles a bundle larger than one argument-spread chunk', async () => {
		const bytes = new Uint8Array(200_000).map((_, i) => i % 251);
		const b64 = await fileToBase64(new Blob([bytes]));
		expect(atob(b64).length).toBe(bytes.length);
	});
});
