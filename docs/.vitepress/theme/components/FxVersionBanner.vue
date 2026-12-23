<script setup lang="ts">
import { computed } from 'vue';
import { useData } from 'vitepress';

// Set by the site build only (config.site.mts); a local build shows nothing.
const { theme, page } = useData();
const site = computed(() => theme.value.ferrix);
const kind = computed(() => site.value?.current.kind);
/** The same page in the latest release, or its start page. */
const latest = computed(() => {
  const name = page.value.relativePath.replace(/\.md$/, '');
  const path = site.value?.latestPages.includes(name) ? name.replace(/(^|\/)index$/, '$1') : '';
  return `https://ferrixd.github.io${site.value?.latest.base}${path}`;
});
</script>

<template>
  <section v-if="kind === 'dev' || kind === 'old'" class="fx-version-banner" :class="kind" aria-label="Version">
    <template v-if="kind === 'dev'">
      This is the documentation of the <strong>development version</strong>. It may describe features no release has yet.
    </template>
    <template v-else-if="site.current.supported">
      This is the documentation of ferrixd <strong>{{ site.current.version }}</strong>, an older version. It gets security fixes until {{ site.current.support }}.
    </template>
    <template v-else>
      This is the documentation of ferrixd <strong>{{ site.current.version }}</strong>, which is <strong>no longer supported</strong>.
    </template>
    <a :href="latest" target="_self">Go to {{ site.latest.version }}, the latest release</a>
  </section>
</template>

<style scoped>
.fx-version-banner {
  margin: 0 0 24px;
  padding: 10px 14px;
  border-radius: 8px;
  border-left: 4px solid var(--vp-c-warning-1);
  background: var(--vp-c-warning-soft);
  font-size: 14px;
  line-height: 1.5;
}
.fx-version-banner.old { border-left-color: var(--vp-c-danger-1); background: var(--vp-c-danger-soft); }
.fx-version-banner a { font-weight: 600; color: var(--vp-c-brand-1); text-decoration: underline; }
</style>
