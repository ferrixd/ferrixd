<script setup lang="ts">
import { useData } from 'vitepress';
import { computed } from 'vue';

/** The form for documentation issues, with the page filled in. */
const { page, theme } = useData();
const issue = computed(() => {
  const version = theme.value.ferrix?.current.version;
  const location = `docs/${page.value.relativePath}${version ? ` (${version})` : ''}`;
  return `https://github.com/ferrixd/ferrixd/issues/new?${new URLSearchParams({ template: 'documentation.yml', title: `docs: ${page.value.title}: `, location })}`;
});
</script>

<template>
  <p class="fx-report">Is something wrong, missing or unclear on this page? <a :href="issue">Report an issue</a></p>
</template>

<style scoped>
.fx-report { margin-bottom: 12px; font-size: 14px; color: var(--vp-c-text-2); }
.fx-report a { font-weight: 600; color: var(--vp-c-brand-1); text-decoration: underline; text-underline-offset: 3px; }
</style>
