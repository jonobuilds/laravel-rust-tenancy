import { readFileSync } from 'node:fs'
import { defineConfig } from 'vitepress'

// The crate's version, from the [package] table of the repository's Cargo.toml, so the nav can't
// fall behind a release. A missing file or line fails the build: no fallback label.
function crateVersion(): string {
  const path = new URL('../../Cargo.toml', import.meta.url)
  let manifest: string
  try {
    manifest = readFileSync(path, 'utf8')
  } catch (error) {
    throw new Error(`docs: can't read the crate's version: ${path.pathname} is unreadable (${error})`)
  }
  // The [package] table runs from its header to the next table header.
  const table = manifest.match(/^\[package\][ \t]*\r?\n([\s\S]*?)(?=^[ \t]*\[|(?![\s\S]))/m)
  const version = table?.[1].match(/^version[ \t]*=[ \t]*"([^"]+)"[ \t]*(?:#.*)?\r?$/m)?.[1]
  if (!version) {
    throw new Error(`docs: can't read the crate's version: no version = "..." line in the [package] table of ${path.pathname}`)
  }
  return version
}

const version = crateVersion()

const repo = 'https://github.com/jonobuilds/laravel-rust-tenancy'

export default defineConfig({
  title: 'laravel-rust-tenancy',
  description: 'Unofficial multi-tenancy for Laravel Rust: a database per tenant on PostgreSQL, MySQL or SQLite, checked on every query, failing closed.',
  base: '/laravel-rust-tenancy/',
  lang: 'en-GB',
  cleanUrls: true,
  lastUpdated: true,
  // The contributors' style guide, not a page of the site.
  srcExclude: ['STYLE.md'],

  head: [
    ['link', { rel: 'icon', type: 'image/svg+xml', href: '/laravel-rust-tenancy/favicon.svg' }],
  ],

  markdown: {
    theme: { light: 'github-light', dark: 'github-dark' },
  },

  themeConfig: {
    logo: { light: '/logo.svg', dark: '/logo-dark.svg', alt: 'laravel-rust-tenancy' },

    nav: [
      { text: 'Guide', link: '/guide/introduction', activeMatch: '/guide/' },
      { text: 'Reference', link: '/reference/configuration', activeMatch: '/reference/' },
      { text: 'Changelog', link: '/project/changelog' },
      {
        text: version,
        items: [
          { text: 'Upgrade guide', link: '/project/upgrade-guide' },
          { text: 'crates.io', link: 'https://crates.io/crates/laravel-rust-tenancy' },
          { text: 'docs.rs', link: 'https://docs.rs/laravel-rust-tenancy' },
        ],
      },
    ],

    sidebar: [
      {
        text: 'Getting started',
        items: [
          { text: 'Introduction', link: '/guide/introduction' },
          { text: 'Installation', link: '/guide/installation' },
          { text: 'Quick start', link: '/guide/quick-start' },
          { text: 'Starting from a starter kit', link: '/guide/starter-kits' },
          { text: 'Local development with Herd', link: '/guide/local-development-with-herd' },
        ],
      },
      {
        text: 'The basics',
        items: [
          { text: 'Identifying tenants', link: '/features/resolvers-and-middleware' },
          { text: 'Creating and removing tenants', link: '/database/creating-and-removing-tenants' },
          { text: 'Running code as a tenant', link: '/features/running-commands' },
          { text: 'Tenant tables', link: '/database/tenant-tables' },
          { text: 'Migrations', link: '/database/migrations' },
          { text: 'Rolling migrations', link: '/database/rolling-migrations' },
          { text: 'Seeding', link: '/database/seeding-and-fresh' },
          { text: 'Testing', link: '/features/testing' },
        ],
      },
      {
        text: 'Databases',
        items: [
          { text: 'Choosing a mode', link: '/database/choosing-a-mode' },
          { text: 'Single database (experimental)', link: '/single-database' },
          { text: 'Row-level security (experimental)', link: '/database/row-level-security' },
          { text: 'PostgreSQL', link: '/database/postgresql' },
          { text: 'Schema per tenant', link: '/database/tenant-schemas' },
          { text: 'MySQL', link: '/database/mysql' },
          { text: 'SQLite', link: '/database/sqlite' },
          { text: 'Connections', link: '/database/connections' },
          { text: 'Pending databases', link: '/database/pending-databases' },
          { text: 'Database servers', link: '/database/database-servers' },
        ],
      },
      {
        text: 'Digging deeper',
        items: [
          { text: 'Sessions', link: '/features/sessions' },
          { text: 'Authentication', link: '/features/authentication' },
          { text: 'Cache, locks and rate limits', link: '/features/cache' },
          { text: 'Queues', link: '/features/queued-jobs' },
          { text: 'Workflows', link: '/features/workflows' },
          { text: 'Storage', link: '/features/storage' },
          { text: 'Search', link: '/features/search' },
          { text: 'Broadcasting', link: '/features/broadcasting' },
          { text: 'AI SDK', link: '/features/ai' },
          { text: 'URLs', link: '/features/tenant-urls' },
          { text: 'Signed URLs', link: '/features/signed-urls' },
          { text: 'Custom domains', link: '/features/custom-domains' },
          { text: 'Identify by Origin', link: '/features/identify-by-origin' },
          { text: 'Settings', link: '/features/settings' },
          { text: 'Impersonation', link: '/features/impersonation' },
          { text: 'Login handoff (experimental)', link: '/features/login-handoff' },
          { text: 'Lifecycle events', link: '/features/lifecycle-events' },
          { text: 'Logs', link: '/features/logs-and-errors' },
        ],
      },
      {
        text: 'Operating tenants',
        items: [
          { text: 'Maintenance mode', link: '/features/maintenance' },
          { text: 'Backups and restores', link: '/features/backups' },
          { text: 'Scheduled deletion (experimental)', link: '/features/scheduled-deletion' },
          { text: 'Syncing central rows (experimental)', link: '/features/resource-syncing' },
        ],
      },
      {
        text: 'Security',
        items: [
          { text: 'How isolation works', link: '/guide/how-isolation-works' },
          { text: 'Database identity', link: '/database/database-identity' },
          { text: 'Pinning central drivers', link: '/database/pinning-central-drivers' },
          { text: 'Known limits', link: '/project/known-limits' },
          { text: 'Security reviews', link: '/project/security-reviews' },
        ],
      },
      {
        text: 'Reference',
        items: [
          { text: 'Configuration', link: '/reference/configuration' },
          { text: 'Console commands', link: '/reference/console-commands' },
          { text: 'Errors', link: '/reference/errors' },
          { text: 'Version pairing', link: '/reference/version-pairing' },
          { text: 'Upgrade guide', link: '/project/upgrade-guide' },
          { text: 'Changelog', link: '/project/changelog' },
          { text: 'Roadmap', link: '/project/roadmap' },
        ],
      },
    ],

    socialLinks: [{ icon: 'github', link: repo }],

    search: { provider: 'local' },

    editLink: {
      pattern: `${repo}/edit/main/docs/:path`,
      text: 'Edit this page on GitHub',
    },

    outline: { level: [2, 3] },

    footer: {
      message: 'An unofficial package, not affiliated with or endorsed by Laravel. Released under the MIT licence.',
    },
  },
})
