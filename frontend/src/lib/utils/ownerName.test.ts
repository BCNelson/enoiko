// The owner-name resolver (`/recent`, `/favorites` grouping) reads author ids
// too, so a plugin's actor id must come back as the plugin's name rather than
// the short-id fallback a 404 from `/api/users/{id}` produced.
import { describe, it, expect, vi } from 'vitest';

vi.mock('$lib/api/client', () => ({
	apiFetch: vi.fn(),
	apiJson: vi.fn(),
	withBase: (p: string) => p
}));

import { apiFetch } from '$lib/api/client';
import { resolveOwnerName } from './ownerName';

const f = apiFetch as unknown as ReturnType<typeof vi.fn>;

describe('resolveOwnerName', () => {
	it('names a plugin author by its manifest name', async () => {
		f.mockResolvedValue({
			ok: true,
			status: 200,
			json: async () => ({ kind: 'plugin', id: 'a1', name: 'Deprovisioner', removed: false })
		});
		expect(await resolveOwnerName('plugin-author-1')).toBe('Deprovisioner');
		expect(f).toHaveBeenCalledWith('/api/principals/plugin-author-1', expect.anything());
	});

	it('names a person as before', async () => {
		f.mockResolvedValue({
			ok: true,
			status: 200,
			json: async () => ({ kind: 'user', id: 'u1', username: 'alice', email: 'a@x.test' })
		});
		expect(await resolveOwnerName('person-author-1')).toBe('alice');
	});
});
