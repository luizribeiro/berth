const guide = (label, slug) => ({ label, link: '/docs/' + slug + '/' })

function section(label, link, ...groups) {
    return { label, link, items: [{ label: 'Overview', link }, ...groups] }
}

export const sections = [
    section(
        'VMs',
        '/docs/',
        {
            label: 'Getting started',
            items: [guide('Installation', 'installation'), guide('Your first VM', 'start')],
        },
        {
            label: 'Machines and disks',
            items: [
                guide('Managing VMs', 'virtual-machines'),
                guide('How long VMs live', 'lifetimes'),
                guide('Images', 'images'),
                guide('Disks and volumes', 'storage'),
                guide('Local snapshots', 'snapshots'),
                guide('Encrypted backups', 'backups'),
            ],
        },
        {
            label: 'Working with VMs',
            items: [
                guide('Guest agent', 'guest-agent'),
                guide('Networking', 'networking'),
                guide('Sandboxes', 'sandboxes'),
                guide('Roostop', 'roostop'),
                guide('Tracking operations', 'operations'),
                guide('Applying a manifest', 'declarative'),
                guide('Troubleshooting', 'troubleshooting'),
            ],
        },
        {
            label: 'Advanced',
            items: [
                guide('Local services and upgrades', 'local'),
                guide('Choose a host', 'backends'),
                guide('Apple silicon disks and kernels', 'macos'),
                guide('Verify a Mac boot', 'mac-debian'),
            ],
        },
    ),
    section(
        'Fleets',
        '/docs/fleets/',
        {
            label: 'Getting started',
            items: [guide('Your first fleet', 'fleet'), guide('Connections', 'connections')],
        },
        {
            label: 'Sharing access',
            items: [
                guide('Projects', 'projects'),
                guide('Users and groups', 'users'),
                guide('Roles and permissions', 'access'),
            ],
        },
        {
            label: 'Running workloads',
            items: [
                guide('Storage pools', 'storage-pools'),
                guide('Placement', 'placement'),
                guide('Moving VMs', 'portability'),
                guide('Defaults and limits', 'settings'),
                guide('Guest grants', 'grants'),
            ],
        },
        {
            label: 'Operating a fleet',
            items: [
                guide('Architecture', 'architecture'),
                guide('Recovery', 'recovery'),
                guide('NixOS', 'nixos'),
                guide('Appliance', 'appliance'),
            ],
        },
    ),
    section(
        'Reference',
        '/docs/reference/',
        {
            label: 'Commands',
            items: [guide('CLI', 'reference/cli'), guide('Daemon commands', 'daemon')],
        },
        {
            label: 'Configuration',
            items: [
                guide('Backend capabilities', 'backend-support'),
                guide('Manifest', 'reference/manifest'),
                guide('Field types', 'reference/manifest/types'),
                guide('NixOS options', 'reference/nixos'),
            ],
        },
        {
            label: 'HTTP API',
            items: [guide('Using the API', 'api'), guide('HTTP endpoints', 'reference/api')],
        },
    ),
]

export function sectionFor(path) {
    const url = path.endsWith('/') ? path : path + '/'
    return sections.find((section) =>
        section.items.some(
            (item) => item.link === url || item.items?.some((page) => url.startsWith(page.link)),
        ),
    )
}
