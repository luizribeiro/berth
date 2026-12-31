import { defineConfig } from 'astro/config'
import starlight from '@astrojs/starlight'

import { sections } from './src/sections.mjs'

export default defineConfig({
    site: 'https://roostvm.org',
    devToolbar: { enabled: false },
    redirects: { '/docs/sandboxes': '/docs/lifetimes/' },
    integrations: [
        starlight({
            title: 'Roost',
            disable404Route: true,
            logo: { src: './public/roost.svg' },
            favicon: '/roost.svg',
            social: [
                { icon: 'github', label: 'GitHub', href: 'https://github.com/luizribeiro/roost' },
            ],
            customCss: ['./src/styles/docs.css'],
            components: { SiteTitle: './src/components/DocsTitle.astro' },
            routeMiddleware: './src/routeData.ts',
            sidebar: sections.map(({ label, items }) => ({ label, items })),
        }),
    ],
})
