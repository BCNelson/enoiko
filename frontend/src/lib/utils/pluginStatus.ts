/**
 * What the plugins table says about a plugin.
 *
 * `enabled` is only the admin's switch. A plugin is *active* (events reach
 * it) when it is enabled AND every permission it marks required is granted
 * (docs/plan/plugin-actions-and-permissions.md § Permissions). Reading
 * `enabled` alone would show "Enabled" for a plugin that receives nothing.
 */
import type { PluginInfo } from '$lib/api/endpoints/admin';

export type PluginStatus = 'active' | 'disabled' | 'needs_permissions';

export function pluginStatus(p: PluginInfo): PluginStatus {
	if (!p.enabled) return 'disabled';
	// An older server sends no `active`: it had no permissions to miss.
	const active = p.active ?? (p.missing_required ?? []).length === 0;
	return active ? 'active' : 'needs_permissions';
}

/** Whether installing showed the admin something to decide. */
export function needsConsent(p: PluginInfo): boolean {
	return p.held_upgrade != null || (p.permissions ?? []).some((perm) => perm.grant === 'undecided');
}
