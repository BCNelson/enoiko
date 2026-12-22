/**
 * Display and input rules for plugin limits and settings
 * (docs/plan/plugin-actions-and-permissions.md § Limits, § Settings).
 *
 * Two rules this module exists to keep:
 * - a capped limit is shown with BOTH what was asked for and what runs, so
 *   the admin never reads the ceiling as the value the plugin needs;
 * - an empty limit field means "no override" (`null`), never `0`: the server
 *   refuses 0, and a field cleared to reset would otherwise fail to save.
 */
import type {
	PluginLimit,
	PluginLimitKey,
	PluginSetting,
	PluginSettingValue
} from '$lib/api/endpoints/admin';
import { formatFuel } from '$lib/utils/pluginAlerts';

/** A Wasm memory page is 64 KiB. */
const PAGE_BYTES = 64 * 1024;

export type LimitSource = 'override' | 'recommended' | 'default';

/** Where the value asked for comes from. */
export function limitSource(l: PluginLimit): LimitSource {
	if (l.override != null) return 'override';
	if (l.recommended != null) return 'recommended';
	return 'default';
}

/** The value asked for before the ceiling: what `capped` is measured from. */
export function requestedLimit(l: PluginLimit): number {
	return l.override ?? l.recommended ?? l.default;
}

/** A limit value in its own unit: fuel, time, memory or a plain count. */
export function formatLimit(key: PluginLimitKey, n: number): string {
	switch (key) {
		case 'run_fuel':
		case 'fuel_capacity':
			return formatFuel(n);
		case 'fuel_refill_per_s':
			return `${formatFuel(n)}/s`;
		case 'run_timeout_ms':
		case 'action_timeout_ms':
			return n >= 1000 ? `${Number((n / 1000).toPrecision(3))} s` : `${n} ms`;
		case 'memory_pages': {
			const mib = (n * PAGE_BYTES) / (1024 * 1024);
			return mib >= 1024
				? `${Number((mib / 1024).toPrecision(3))} GiB`
				: `${Number(mib.toPrecision(3))} MiB`;
		}
		default:
			return String(n);
	}
}

/**
 * The override an input field holds: `null` (no override) when empty, a
 * whole number of at least 1, or `'invalid'`.
 */
export function parseLimitInput(raw: string): number | null | 'invalid' {
	const s = raw.trim();
	if (s === '') return null;
	if (!/^\d+$/.test(s)) return 'invalid';
	const n = Number(s);
	if (!Number.isSafeInteger(n) || n < 1) return 'invalid';
	return n;
}

/**
 * The value a settings field holds, for its type: `null` (back to the
 * default) when empty, else the typed value, else `'invalid'`.
 */
export function parseSettingInput(
	s: Pick<PluginSetting, 'type' | 'options'>,
	raw: string | boolean
): PluginSettingValue | 'invalid' {
	if (s.type === 'boolean') return typeof raw === 'boolean' ? raw : raw === 'true';
	const v = String(raw).trim();
	if (v === '') return null;
	switch (s.type) {
		case 'integer':
			return /^-?\d+$/.test(v) && Number.isSafeInteger(Number(v)) ? Number(v) : 'invalid';
		case 'choice':
			return s.options.includes(v) ? v : 'invalid';
		case 'user':
		case 'group':
			return /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(v)
				? v.toLowerCase()
				: 'invalid';
		default:
			return v;
	}
}
