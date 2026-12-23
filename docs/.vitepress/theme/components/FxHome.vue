<script setup lang="ts">
import { VPHomeContent, VPHomeFeatures, VPHomeHero, VPLink } from 'vitepress/theme';
import { useData } from 'vitepress';

/**
 * The start page, in place of VitePress's: the same parts inside <main>, and
 * between them the entry points of `entries:` in the front matter.
 */
const { frontmatter } = useData();
</script>

<template>
  <main class="VPHome">
    <slot name="home-hero-before" />
    <VPHomeHero />
    <nav v-if="frontmatter.entries" class="fx-entries" aria-labelledby="fx-entries">
      <h2 id="fx-entries">Where to begin</h2>
      <ul>
        <li v-for="entry in frontmatter.entries" :key="entry.title">
          <h3>{{ entry.title }}</h3>
          <p>{{ entry.details }}</p>
          <VPLink v-for="link in entry.links" :key="link.link" class="fx-entry-link" :href="link.link">{{ link.text }}</VPLink>
        </li>
      </ul>
    </nav>
    <VPHomeFeatures />
    <VPHomeContent><Content /></VPHomeContent>
  </main>
</template>

<style scoped>
.VPHome { margin-bottom: 96px; }
.fx-entries { max-width: 1200px; margin: 0 auto 48px; padding: 0 24px; }
.fx-entries h2 { margin-bottom: 16px; font-size: 24px; line-height: 32px; font-weight: 600; }
.fx-entries ul { display: grid; grid-template-columns: repeat(auto-fit, minmax(min(100%, 250px), 1fr)); gap: 16px; margin: 0; padding: 0; list-style: none; }
.fx-entries li { display: flex; flex-direction: column; align-items: flex-start; padding: 20px; border: 1px solid var(--vp-c-divider); border-top: 3px solid var(--vp-c-brand-1); border-radius: var(--fx-radius); background: var(--vp-c-bg-elv); }
.fx-entries h3 { font-size: 17px; line-height: 24px; font-weight: 600; }
.fx-entries p { flex: 1; margin: 6px 0 12px; font-size: 14px; line-height: 22px; color: var(--vp-c-text-2); }
.fx-entry-link { padding: 3px 0; font-size: 15px; font-weight: 600; color: var(--vp-c-brand-1); text-decoration: underline; text-decoration-thickness: 1px; text-underline-offset: 3px; }
.fx-entry-link:hover { text-decoration-thickness: 2px; }
@media (min-width: 640px) { .fx-entries { padding: 0 48px; } }
@media (min-width: 960px) { .fx-entries { padding: 0 64px; } }
@media (min-width: 1200px) { .fx-entries { padding: 0 24px; } }
</style>
