<script setup lang="ts">
import { useSidebar } from 'vitepress/theme';
import { useData, withBase } from 'vitepress';
import { computed } from 'vue';
import FxMaturity from './FxMaturity.vue';

/** Above every page: where it is, and how mature its subject is
 * (`maturity:` and `since:` in the front matter). */
const { page, frontmatter } = useData();
const { sidebarGroups } = useSidebar();
const here = computed(() => page.value.relativePath.replace(/(^|\/)index\.md$/, '$1').replace(/\.md$/, ''));
const group = computed(() => sidebarGroups.value.find((g) => g.items?.some((item) => item.link?.replace(/^\//, '') === here.value)));
const first = computed(() => group.value?.items?.[0]?.link);
</script>

<template>
  <section v-if="group" class="fx-page-head" aria-label="About this page">
    <nav aria-label="Breadcrumb">
      <ol>
        <li><a :href="withBase('/')">Home</a></li>
        <li><a :href="withBase(first!)">{{ group.text }}</a></li>
        <li aria-current="page">{{ page.title }}</li>
      </ol>
    </nav>
    <FxMaturity v-if="frontmatter.maturity" :level="frontmatter.maturity" :since="frontmatter.since" />
  </section>
</template>

<style scoped>
.fx-page-head { display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: 8px 16px; margin-bottom: 20px; font-size: 13px; line-height: 24px; }
ol { display: flex; flex-wrap: wrap; margin: 0; padding: 0; list-style: none; color: var(--vp-c-text-2); }
li + li::before { content: '/' / ''; margin: 0 8px; color: var(--vp-c-text-3); }
a { color: var(--vp-c-text-2); text-decoration: underline; text-decoration-color: var(--vp-c-divider); text-underline-offset: 3px; }
a:hover { color: var(--vp-c-brand-1); text-decoration-color: currentColor; }
</style>
