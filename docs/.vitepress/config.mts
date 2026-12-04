import { defineConfig } from 'vitepress'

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
        text: '0.2.0-beta.3',
        items: [
          { text: 'Upgrade guide', link: '/project/upgrade-guide' },
          { text: 'crates.io', link: 'https://crates.io/crates/laravel-rust-tenancy' },
          { text: 'docs.rs', link: 'https://docs.rs/laravel-rust-tenancy' },
        ],
      },
    ],

    sidebar: [
      {
        text: 'Guide',
        items: [
          { text: 'Introduction', link: '/guide/introduction' },
          { text: 'Installation', link: '/guide/installation' },
          { text: 'Quick start', link: '/guide/quick-start' },
          { text: 'How isolation works', link: '/guide/how-isolation-works' },
          { text: 'Local development with Herd', link: '/guide/local-development-with-herd' },
        ],
      },
      {
        text: 'Database per tenant',
        items: [
          { text: 'Creating and removing tenants', link: '/database/creating-and-removing-tenants' },
          { text: 'Pending databases', link: '/database/pending-databases' },
          { text: 'Database servers', link: '/database/database-servers' },
          { text: 'Database identity', link: '/database/database-identity' },
          { text: 'Connections', link: '/database/connections' },
          { text: 'Pinning central drivers', link: '/database/pinning-central-drivers' },
          { text: 'Tenant tables and the central rule', link: '/database/tenant-tables' },
          { text: 'Migrations and console commands', link: '/database/migrations' },
          { text: 'Seeding and starting over', link: '/database/seeding-and-fresh' },
          { text: 'PostgreSQL', link: '/database/postgresql' },
          { text: 'MySQL', link: '/database/mysql' },
          { text: 'SQLite', link: '/database/sqlite' },
        ],
      },
      {
        text: 'Features',
        items: [
          { text: 'Resolvers and middleware', link: '/features/resolvers-and-middleware' },
          { text: 'Identify by Origin', link: '/features/identify-by-origin' },
          { text: 'Sessions', link: '/features/sessions' },
          { text: 'Queued jobs', link: '/features/queued-jobs' },
          { text: 'Cache, locks and rate limits', link: '/features/cache' },
          { text: 'Signed URLs', link: '/features/signed-urls' },
          { text: 'Tenant URLs', link: '/features/tenant-urls' },
          { text: 'Broadcasting', link: '/features/broadcasting' },
          { text: 'Impersonation', link: '/features/impersonation' },
          { text: 'Login handoff (experimental)', link: '/features/login-handoff' },
          { text: 'Tenant storage', link: '/features/storage' },
          { text: 'Tenant settings', link: '/features/settings' },
          { text: 'Scheduled deletion (experimental)', link: '/features/scheduled-deletion' },
          { text: 'Maintenance mode', link: '/features/maintenance' },
          { text: 'Backing up and restoring tenants', link: '/features/backups' },
          { text: 'Syncing central rows into tenants (experimental)', link: '/features/resource-syncing' },
          { text: 'Commands, code and schedules for tenants', link: '/features/running-commands' },
          { text: 'Lifecycle events', link: '/features/lifecycle-events' },
          { text: 'Custom domains', link: '/features/custom-domains' },
          { text: 'Logs, traces and reported errors', link: '/features/logs-and-errors' },
          { text: 'Testing', link: '/features/testing' },
        ],
      },
      {
        text: 'Single database (experimental)',
        items: [{ text: 'Single-database mode', link: '/single-database' }],
      },
      {
        text: 'Reference',
        items: [
          { text: 'Configuration', link: '/reference/configuration' },
          { text: 'Errors', link: '/reference/errors' },
          { text: 'Console commands', link: '/reference/console-commands' },
          { text: 'Version pairing', link: '/reference/version-pairing' },
        ],
      },
      {
        text: 'Project',
        items: [
          { text: 'Known limits', link: '/project/known-limits' },
          { text: 'Roadmap', link: '/project/roadmap' },
          { text: 'Security reviews', link: '/project/security-reviews' },
          { text: 'Upgrade guide', link: '/project/upgrade-guide' },
          { text: 'Changelog', link: '/project/changelog' },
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
