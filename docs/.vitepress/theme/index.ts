import { h } from 'vue'
import DefaultTheme from 'vitepress/theme-without-fonts'
import type { Theme } from 'vitepress'
import IrcTerminal from './components/IrcTerminal.vue'
import FxMaturity from './components/FxMaturity.vue'
import FxStats from './components/FxStats.vue'
import FxNotFound from './components/FxNotFound.vue'
import FxPageFoot from './components/FxPageFoot.vue'
import FxPageHead from './components/FxPageHead.vue'
import FxVersionBanner from './components/FxVersionBanner.vue'
import './fonts.css'
import './tokens.css'
import './custom.css'
import './print.css'

export default {
  extends: DefaultTheme,
  Layout() {
    return h(DefaultTheme.Layout, null, {
      'not-found': () => h(FxNotFound),
      'doc-before': () => [h(FxVersionBanner), h(FxPageHead)],
      'doc-footer-before': () => h(FxPageFoot),
      'home-hero-before': () => h(FxVersionBanner),
    })
  },
  enhanceApp({ app }) {
    app.component('IrcTerminal', IrcTerminal)
    app.component('FxStats', FxStats)
    app.component('Maturity', FxMaturity)
  },
} satisfies Theme
