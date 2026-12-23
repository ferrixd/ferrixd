<script setup lang="ts">
/** The search field in the bar at the top, in place of VitePress's, whose
 * accessible name differs from its label. */
</script>

<template>
  <button type="button" class="DocSearch fx-search" aria-keyshortcuts="Control+K Meta+K /">
    <span class="vpi-search" aria-hidden="true" />
    <span class="fx-search-label">Search</span>
    <kbd aria-hidden="true">/</kbd>
  </button>
</template>

<style>
.fx-search { display: flex; align-items: center; justify-content: center; gap: 8px; width: 48px; height: 55px; color: var(--vp-c-text-2); }
.fx-search:hover { color: var(--vp-c-text-1); }
.fx-search .vpi-search { width: 16px; height: 16px; }
.fx-search kbd { display: none; }
.fx-search-label { position: absolute; width: 1px; height: 1px; overflow: hidden; clip-path: inset(50%); white-space: nowrap; }
@media (min-width: 768px) {
  .fx-search { justify-content: flex-start; width: 100%; min-width: 200px; height: 40px; padding: 0 10px 0 12px; border: 1px solid var(--fx-line-strong); border-radius: var(--fx-radius); background: var(--vp-c-bg); font-size: 14px; }
  .fx-search-label { position: static; flex: 1; width: auto; height: auto; clip-path: none; text-align: left; }
  .fx-search kbd { display: block; min-width: 20px; padding: 0 5px; border: 1px solid var(--vp-c-divider); border-radius: 4px; font: 12px/18px var(--vp-font-family-mono); text-align: center; }
}
</style>
