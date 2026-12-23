import { defineConfig, devices } from '@playwright/test';

/**
 * The browser tests: the built client (`dist/`) in real browsers against a
 * real ferrixd. Each worker has a server of its own (`e2e/fixtures.ts`).
 *
 * `npm run e2e` runs every project; `-- --project=chromium` just one.
 */
const projects = [
  { name: 'chromium', use: { ...devices['Desktop Chrome'] } },
  { name: 'firefox', use: { ...devices['Desktop Firefox'] } },
  { name: 'webkit', use: { ...devices['Desktop Safari'] } },
  // Emulated: a phone's screen, touch and user agent in the desktop engine.
  // Not a replacement for a device.
  { name: 'mobile-chromium', use: { ...devices['Pixel 7'] }, testMatch: /(chat|a11y|mobile)\.spec\.ts/ },
  { name: 'mobile-webkit', use: { ...devices['iPhone 15'] }, testMatch: /(chat|a11y|mobile)\.spec\.ts/ },
];

/** CI runs one engine per job, with its emulated phone. */
const engine = process.env.BROWSER_ENGINE;

export default defineConfig({
  testDir: 'e2e',
  testMatch: '*.spec.ts',
  timeout: 40_000,
  expect: { timeout: 10_000 },
  fullyParallel: true,
  forbidOnly: !!process.env.CI,
  // No retries: a test that passes only sometimes is a finding.
  retries: 0,
  workers: 2,
  reporter: process.env.CI ? [['github'], ['list'], ['html', { open: 'never' }]] : 'list',
  use: {
    locale: 'en-US',
    actionTimeout: 10_000,
    trace: 'retain-on-failure',
    screenshot: 'only-on-failure',
  },
  projects: projects.filter(({ name }) => !engine || name.endsWith(engine)),
});
