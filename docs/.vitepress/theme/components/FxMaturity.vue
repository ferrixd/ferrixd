<script setup lang="ts">
import { withBase } from 'vitepress';
import { computed } from 'vue';

/**
 * `<Maturity level="beta" since="1.7" />`: how mature a feature is, by the
 * categories of reference/maturity.md, and the release that brought it.
 * Without `level`, only the release: `<Maturity since="1.15" />`.
 */
const props = defineProps<{ level?: 'stable' | 'beta' | 'experimental' | 'deprecated' | 'planned'; since?: string | number }>();
const text = computed(() => props.level && props.level[0].toUpperCase() + props.level.slice(1));
</script>

<template>
  <a v-if="level" class="fx-maturity" :class="level" :href="withBase('/reference/maturity')"><span class="fx-visually-hidden">Maturity: </span>{{ text }}<template v-if="since"> · since {{ since }}</template></a>
  <span v-else class="fx-maturity">since {{ since }}</span>
</template>

<style>
.vp-doc a.fx-maturity, .fx-maturity { display: inline-block; padding: 0 9px; border: 1px solid currentColor; border-radius: 99px; font: 600 12px/22px var(--vp-font-family-base); letter-spacing: 0; white-space: nowrap; vertical-align: middle; text-decoration: none; color: var(--vp-c-text-2); }
.vp-doc a.fx-maturity:hover, a.fx-maturity:hover { text-decoration: underline; }
.vp-doc a.fx-maturity.stable, .fx-maturity.stable { color: var(--vp-c-green-1); }
.vp-doc a.fx-maturity.beta, .fx-maturity.beta { color: var(--fx-info); }
.vp-doc a.fx-maturity.experimental, .fx-maturity.experimental { color: var(--vp-c-warning-1); }
.vp-doc a.fx-maturity.deprecated, .fx-maturity.deprecated { color: var(--vp-c-danger-1); }
</style>
