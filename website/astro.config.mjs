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
                        guide('Linux on a Mac', 'macos'),
                    ],
                },
                {
                    label: 'Virtual machines',
                    items: [
                        guide('Projects', 'projects'),
                        guide('Managing VMs', 'virtual-machines'),
                        guide('Images', 'images'),
                        guide('Disks and volumes', 'storage'),
                        guide('Storage pools', 'storage-pools'),
                        guide('Local snapshots', 'snapshots'),
                        guide('Encrypted backups', 'backups'),
                        guide('Guest agent', 'guest-agent'),
                        guide('Networking', 'networking'),
                        guide('Sandboxes', 'sandboxes'),
                        guide('Tracking operations', 'operations'),
                    ],
                },
                {
                    label: 'Fleets',
                    items: [
                        guide('Your first fleet', 'fleet'),
                        guide('Connections', 'connections'),
                        guide('Architecture', 'architecture'),
                        guide('Users and groups', 'users'),
                        guide('Roles and permissions', 'access'),
                        guide('Placement', 'placement'),
                        guide('Moving VMs', 'portability'),
                        guide('Defaults and limits', 'settings'),
                        guide('Guest grants', 'grants'),
                        guide('Recovery', 'recovery'),
                    ],
                },
                {
                    label: 'Administration',
                    items: [
                        guide('Declarative configuration', 'declarative'),
                        guide('NixOS', 'nixos'),
                        guide('Appliance', 'appliance'),
                        guide('Troubleshooting', 'troubleshooting'),
                    ],
                },
                {
                    label: 'Reference',
                    items: [
                        guide('Using the HTTP API', 'api'),
                        guide('CLI', 'reference/cli'),
                        guide('Daemon commands', 'daemon'),
                        guide('Manifest', 'reference/manifest'),
                        guide('NixOS options', 'reference/nixos'),
                        guide('HTTP endpoints', 'reference/api'),
                    ],
                },
            ],
        }),
    ],
})
