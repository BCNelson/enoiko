import { describe, expect, it } from 'vitest';
import type { PluginInfo } from '$lib/api/endpoints/admin';
import { needsConsent, pluginStatus } from './pluginStatus';

const base: PluginInfo = { id: 'p', name: 'P', enabled: true };

describe('pluginStatus', () => {
	it('is not "active" when a required permission is missing', () => {
		// The regression this pins: the table read `enabled` and said
		// "Enabled" for a plugin the server never dispatches to.
		expect(pluginStatus({ ...base, active: false, missing_required: ['test.echo'] })).toBe(
			'needs_permissions'
		);
	});

	it('is disabled whenever the switch is off', () => {
		expect(pluginStatus({ ...base, enabled: false, active: false })).toBe('disabled');
	});

	it('is active when the server says so, or an older server sends nothing', () => {
		expect(pluginStatus({ ...base, active: true })).toBe('active');
		expect(pluginStatus(base)).toBe('active');
	});
});

describe('needsConsent', () => {
	it('asks after an install with undecided permissions or a held upgrade', () => {
		const perm = { name: 'test.echo', reason: 'r', required: false, broad: false };
		expect(needsConsent({ ...base, permissions: [{ ...perm, grant: 'undecided' }] })).toBe(true);
		expect(needsConsent({ ...base, permissions: [{ ...perm, grant: 'granted' }] })).toBe(false);
		expect(needsConsent({ ...base, held_upgrade: { version: '2', new_permissions: [] } })).toBe(
			true
		);
		expect(needsConsent(base)).toBe(false);
	});
});
