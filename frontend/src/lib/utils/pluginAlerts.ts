/**
 * Wording for plugin fuel alerts.
 *
 * The rule this exists to keep (docs/plan/plugin-actions-and-permissions.md
 * § Queue metrics and fuel alerts): when the ideal refill rate is above the
 * instance ceiling, the admin is told that the capped value is NOT enough —
 * both numbers are shown, with the share of the load the ceiling covers and
 * the setting that raises it. Never the capped number alone, which would
 * read as "apply this and it's fixed".
 */
import type { PluginAlert } from '$lib/api/endpoints/admin';

/** `8000000000` → `8 G`, `1200000` → `1.2 M`: fuel rates are huge numbers. */
export function formatFuel(n: number): string {
	const units: [number, string][] = [
		[1e12, 'T'],
		[1e9, 'G'],
		[1e6, 'M'],
		[1e3, 'k']
	];
	for (const [scale, unit] of units) {
		if (n >= scale) {
			const v = n / scale;
			return `${v >= 100 ? Math.round(v) : Number(v.toPrecision(2))} ${unit}`;
		}
	}
	return String(Math.round(n));
}

export interface FuelAdvice {
	/** The rate that would keep up with the observed load. */
	ideal: number;
	/** The instance maximum. */
	ceiling: number;
	/** What applying the suggestion sets: `min(ideal, ceiling)`. */
	suggested: number;
	/** The ceiling is below the ideal: the suggestion is a PARTIAL fix. */
	partial: boolean;
	/** Share of the load the suggested rate covers, 0–100. */
	coverage: number;
	/** The setting that raises the ceiling. */
	ceilingSetting: string;
}

/** The suggestion an alert carries, or `null` when it has none. */
export function fuelAdvice(alert: PluginAlert): FuelAdvice | null {
	if (alert.kind !== 'fuel_starved') return null;
	const d = alert.detail;
	const ideal = d.ideal_refill_per_s;
	const ceiling = d.ceiling_refill_per_s;
	if (ideal == null || ceiling == null) return null;
	const suggested = d.suggested_refill_per_s ?? Math.min(ideal, ceiling);
	return {
		ideal,
		ceiling,
		suggested,
		partial: ideal > ceiling,
		coverage: d.coverage_pct ?? (ideal > 0 ? Math.floor((suggested / ideal) * 100) : 100),
		ceilingSetting: d.ceiling_setting ?? 'OXICLOUD_PLUGIN_FUEL_REFILL_MAX_PER_S'
	};
}
