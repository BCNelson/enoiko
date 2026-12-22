import { describe, expect, it } from 'vitest';
import type { PluginAlert } from '$lib/api/endpoints/admin';
import { formatFuel, fuelAdvice } from './pluginAlerts';

function alert(
	detail: PluginAlert['detail'],
	kind: PluginAlert['kind'] = 'fuel_starved'
): PluginAlert {
	return {
		id: 'a',
		plugin_id: 'p',
		kind,
		state: 'open',
		delivery_id: null,
		detail,
		opened_at: '2026-12-22T00:00:00Z',
		updated_at: '2026-12-22T00:00:00Z',
		resolved_at: null
	};
}

describe('fuelAdvice', () => {
	it('is a full fix when the ideal is under the ceiling', () => {
		const a = fuelAdvice(
			alert({
				ideal_refill_per_s: 8e9,
				ceiling_refill_per_s: 2e10,
				suggested_refill_per_s: 8e9,
				coverage_pct: 100
			})
		);
		expect(a?.partial).toBe(false);
		expect(a?.suggested).toBe(8e9);
	});

	it('says a capped suggestion is partial, with both numbers and the setting', () => {
		// The pinned rule: above the ceiling, the advice must carry the
		// ideal AND the ceiling, so the UI can never show the capped number
		// alone as if applying it fixed the queue.
		const a = fuelAdvice(
			alert({
				ideal_refill_per_s: 8e9,
				ceiling_refill_per_s: 5e9,
				suggested_refill_per_s: 5e9,
				coverage_pct: 62,
				ceiling_setting: 'OXICLOUD_PLUGIN_FUEL_REFILL_MAX_PER_S'
			})
		);
		expect(a).toEqual({
			ideal: 8e9,
			ceiling: 5e9,
			suggested: 5e9,
			partial: true,
			coverage: 62,
			ceilingSetting: 'OXICLOUD_PLUGIN_FUEL_REFILL_MAX_PER_S'
		});
	});

	it('derives the suggestion and coverage when the server omits them', () => {
		const a = fuelAdvice(alert({ ideal_refill_per_s: 8e9, ceiling_refill_per_s: 2e9 }));
		expect(a?.suggested).toBe(2e9);
		expect(a?.coverage).toBe(25);
	});

	it('has no advice for a stuck delivery or without numbers', () => {
		expect(fuelAdvice(alert({ reason: 'trap' }, 'delivery_stuck'))).toBeNull();
		expect(fuelAdvice(alert({ ideal_refill_per_s: null, ceiling_refill_per_s: 5 }))).toBeNull();
	});
});

describe('formatFuel', () => {
	it('scales', () => {
		expect(formatFuel(8_000_000_000)).toBe('8 G');
		expect(formatFuel(1_200_000)).toBe('1.2 M');
		expect(formatFuel(250_000_000_000)).toBe('250 G');
		expect(formatFuel(999)).toBe('999');
	});
});
