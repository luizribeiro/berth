import { defineConfig } from 'astro/config'
import starlight from '@astrojs/starlight'

const guide = (label, path) => ({ label, link: '/docs/' + path + '/' })

export default defineConfig({
    site: 'https://roostvm.org',
    devToolbar: { enabled: false },
    integrations: [
        starlight({
            title: 'Roost',
            disable404Route: true,
            logo: { src: './public/roost.svg' },
            favicon: '/roost.svg',
            social: [
                { icon: 'github', label: 'GitHub', href: 'https://github.com/luizribeiro/berth' },
            ],
            customCss: ['./src/styles/docs.css'],
            sidebar: [
                { label: 'Documentation', link: '/docs/' },
                {
                    label: 'Getting started',
                    items: [
                        guide('Your first VM', 'start'),
                        guide('Installation', 'installation'),
                        guide('NixOS', 'nixos'),
                        guide('Appliance', 'appliance'),
                    ],
                },
                {
                    label: 'Virtual machines',
                    items: [
                        guide('Managing VMs', 'virtual-machines'),
                        guide('Images and disks', 'storage'),
                        guide('Networking', 'networking'),
                        guide('Guest agent', 'guest-agent'),
                        guide('Sandboxes', 'sandboxes'),
                    ],
                },
                {
                    label: 'Operations',
                    items: [
                        guide('Fleets', 'fleet'),
                        guide('Users and permissions', 'access'),
                        guide('Declarative configuration', 'declarative'),
                        guide('Architecture', 'architecture'),
                        guide('Troubleshooting', 'troubleshooting'),
                    ],
                },
                {
                    label: 'Reference',
                    items: [
                        guide('CLI', 'reference/cli'),
                        guide('HTTP API', 'reference/api'),
                        guide('Manifest', 'reference/manifest'),
                        guide('NixOS options', 'reference/nixos'),
                    ],
                },
            ],
        }),
    ],
})
