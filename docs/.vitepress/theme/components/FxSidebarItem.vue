<script setup lang="ts">
import type { DefaultTheme } from 'vitepress/theme';
import { VPLink } from 'vitepress/theme';
import { computed, useId } from 'vue';
// @ts-expect-error not part of VitePress's typed interface
import { useSidebarControl } from 'vitepress/dist/client/theme-default/composables/sidebar.js';

/**
 * One entry of the sidebar, in place of VitePress's: there, a group's title is
 * a button around another button, and answers to Enter only.
 */
defineOptions({ name: 'VPSidebarItem' });
const props = defineProps<{ item: DefaultTheme.SidebarItem; depth: number }>();
const { collapsed, collapsible, isActiveLink, hasActiveLink, hasChildren, toggle } = useSidebarControl(computed(() => props.item));
const id = useId();
</script>

<template>
  <section v-if="hasChildren" class="VPSidebarItem fx-group" :class="[`level-${depth}`, { collapsed, 'has-active': hasActiveLink }]" :aria-labelledby="`${id}-title`">
    <h2 class="fx-group-title">
      <button v-if="collapsible" :id="`${id}-title`" type="button" :aria-expanded="!collapsed" :aria-controls="id" @click="toggle">
        {{ item.text }}<span class="vpi-chevron-right caret-icon" aria-hidden="true" />
      </button>
      <span v-else :id="`${id}-title`">{{ item.text }}</span>
    </h2>
    <ul v-show="!collapsed" :id="id">
      <li v-for="child in item.items" :key="child.text"><VPSidebarItem :item="child" :depth="depth + 1" /></li>
    </ul>
  </section>
  <VPLink v-else class="VPSidebarItem link" :class="{ active: isActiveLink }" :href="item.link" :rel="item.rel" :target="item.target" :aria-current="isActiveLink ? 'page' : undefined">{{ item.text }}</VPLink>
</template>

<style scoped>
.fx-group { padding-bottom: 14px; }
.fx-group-title { margin: 0; font: 600 12px/20px var(--vp-font-family-mono); letter-spacing: 0.06em; text-transform: uppercase; color: var(--vp-c-text-2); }
.fx-group-title > * { display: flex; width: 100%; padding: 8px 0; justify-content: space-between; align-items: center; font: inherit; letter-spacing: inherit; text-transform: inherit; text-align: left; }
.fx-group-title > button:hover, .has-active > .fx-group-title { color: var(--vp-c-text-1); }
.caret-icon { font-size: 16px; transform: rotate(90deg); transition: transform var(--fx-motion); }
.collapsed .caret-icon { transform: none; }
ul { margin: 0 0 6px; padding: 0; list-style: none; }
.link { display: block; padding: 5px 0 5px 12px; border-left: 2px solid var(--vp-c-divider); font-size: 14px; font-weight: 500; line-height: 22px; color: var(--vp-c-text-2); transition: color var(--fx-motion), border-color var(--fx-motion); }
.link:hover { color: var(--vp-c-text-1); border-left-color: var(--vp-c-text-3); }
.link.active { color: var(--vp-c-brand-1); border-left-color: var(--vp-c-brand-1); font-weight: 600; }
</style>
