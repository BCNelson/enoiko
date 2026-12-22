import { describe, expect, it } from 'vitest';
import type { PluginLimit } from '$lib/api/endpoints/admin';
import {
	formatLimit,
	limitSource,
	parseLimitInput,
	parseSettingInput,
	requestedLimit
} from './pluginLimits';

function limit(over: Partial<PluginLimit>): PluginLimit {
	return {
		key: 'max_inflight',
		default: 16,
		recommended: null,
		override: null,
		ceiling: 256,
		effective: 16,
		capped: false,
		ceiling_setting: 'OXICLOUD_PLUGIN_LIMIT_MAX_INFLIGHT',
		below_recommendation: false,
		...over
	};
}

describe('limit source and request', () => {
	it('is override, then recommendation, then default', () => {
		expect(limitSource(limit({}))).toBe('default');
		expect(limitSource(limit({ recommended: 32 }))).toBe('recommended');
		expect(limitSource(limit({ recommended: 32, override: 8 }))).toBe('override');
	});

	// A capped limit must show what was asked for, not only the ceiling:
	// `requestedLimit` is that number, and it is NOT `effective`.
	it('reports what was asked for even when the ceiling cut it', () => {
		const l = limit({ recommended: 999, effective: 256, capped: true });
		expect(requestedLimit(l)).toBe(999);
		expect(l.effective).toBe(256);
	});
});

describe('formatLimit', () => {
	it('uses each limit’s unit', () => {
		expect(formatLimit('memory_pages', 256)).toBe('16 MiB');
		expect(formatLimit('memory_pages', 16384)).toBe('1 GiB');
		expect(formatLimit('run_timeout_ms', 250)).toBe('250 ms');
		expect(formatLimit('action_timeout_ms', 30000)).toBe('30 s');
		expect(formatLimit('fuel_refill_per_s', 8e9)).toBe('8 G/s');
		expect(formatLimit('max_concurrent', 4)).toBe('4');
	});
});

describe('parseLimitInput', () => {
	// Clearing the field is how an override is dropped. Sending 0 instead
	// would be refused by the server (limits are at least 1).
	it('reads an empty field as "no override"', () => {
		expect(parseLimitInput('')).toBeNull();
		expect(parseLimitInput('  ')).toBeNull();
	});

	it('accepts whole numbers of at least 1 only', () => {
		expect(parseLimitInput('42')).toBe(42);
		for (const bad of ['0', '-1', '1.5', '1e3', 'lots', '99999999999999999999']) {
			expect(parseLimitInput(bad), bad).toBe('invalid');
		}
	});
});

describe('parseSettingInput', () => {
	const choice = { type: 'choice' as const, options: ['disable', 'keep'] };

	it('types the value by field', () => {
		expect(parseSettingInput({ type: 'integer', options: [] }, '30')).toBe(30);
		expect(parseSettingInput({ type: 'boolean', options: [] }, true)).toBe(true);
		expect(parseSettingInput(choice, 'keep')).toBe('keep');
		expect(parseSettingInput({ type: 'string', options: [] }, ' hi ')).toBe('hi');
	});

	it('refuses what the field cannot hold', () => {
		expect(parseSettingInput(choice, 'delete')).toBe('invalid');
		expect(parseSettingInput({ type: 'integer', options: [] }, '3.5')).toBe('invalid');
		expect(parseSettingInput({ type: 'user', options: [] }, 'bob')).toBe('invalid');
	});

	it('reads empty as "back to the default", and lower-cases ids', () => {
		expect(parseSettingInput(choice, '')).toBeNull();
		const id = '0D2F1C3A-1111-2222-3333-444455556666';
		expect(parseSettingInput({ type: 'group', options: [] }, id)).toBe(id.toLowerCase());
	});
});
