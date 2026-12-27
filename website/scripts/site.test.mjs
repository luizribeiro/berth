import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { existsSync, globSync, readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import test from 'node:test'
import { parse } from 'parse5'

const guides = new URL('../../docs/guide/', import.meta.url)
const output = new URL('../dist/', import.meta.url)
const source =
    process.env.ROOST_SOURCE || process.env.BERTH_SOURCE || resolve(import.meta.dirname, '../..')

if (process.env.ROOST_DOCS_RELEASE === '1') {
    test('Mac instructions pin the Debian download tested on both backends', () => {
        const guide = readFileSync(new URL('mac-debian.md', guides), 'utf8')
        const fixture = readFileSync(
            resolve(source, 'crates/tests/e2e/tests/macos/image_worker.rs'),
            'utf8',
        )
        const url = guide.match(/^url=(https:\S+)$/m)?.[1]
        const sha = guide.match(/^sha=([0-9a-f]{64})$/m)?.[1]
        assert.ok(url && fixture.replace(/",\s*"/g, '').includes('"' + url + '"'))
        assert.ok(sha && fixture.includes('QCOW_SHA: &str = "' + sha + '"'))
        const commands = guide.replaceAll('\\\n', ' ')
        assert.match(commands, /image pull debian-13 "\$url" .*--sha256 "\$sha"/)
        assert.match(commands, /image import debian-13 .*--sha256 "\$sha"/)
    })
}

test('docs include the current reference, search index, and exact OpenAPI document', () => {
    for (const item of [
        'docs/start/index.html',
        'docs/reference/cli/vm/create/index.html',
        'docs/reference/nixos/index.html',
        'docs/reference/manifest/index.html',
        'docs/reference/api/index.html',
        'pagefind/pagefind-entry.json',
    ])
        assert.ok(existsSync(new URL(item, output)), item)
    const schema = ['crates/portable/api', 'crates/berth-api']
        .map((dir) => resolve(source, dir, 'openapi.json'))
        .find(existsSync)
    assert.ok(schema, 'OpenAPI document in the selected source tree')
    const api = readFileSync(schema)
    assert.ok(
        readFileSync(new URL('openapi.json', output)).equals(api),
        'Built OpenAPI document differs from ' + schema + '. Check ROOST_SOURCE and rebuild.',
    )
    const { paths } = JSON.parse(api)
    for (const [endpoint, command] of [
        ['/v1/vms/{vm}/move', 'vm/move'],
        ['/v1/vms/{vm}/pause', 'vm/pause'],
        ['/v1/vms/{vm}/snapshots', 'vm/snapshot/list'],
        ['/v1/backups', 'backup/list'],
    ]) {
        const page = new URL('docs/reference/cli/' + command + '/index.html', output)
        assert.equal(existsSync(page), Object.hasOwn(paths, endpoint), command)
    }
})

test('internal links, fragments and local assets resolve in the built site', () => {
    const pages = new Map()
    const links = []
    const base = 'https://roostvm.org'
    for (const file of globSync('**/*.html', { cwd: output })) {
        const route = '/' + file.replace(/index\.html$/, '')
        const ids = new Set()
        pages.set(route, ids)
        function inspect(node) {
            for (const { name, value } of node.attrs ?? []) {
                if (name === 'id') ids.add(value)
                if (name !== 'href' && name !== 'src') continue
                const url = new URL(value, base + route)
                if (url.origin === base) links.push({ route, url })
            }
            node.childNodes?.forEach(inspect)
        }
        inspect(parse(readFileSync(new URL(file, output), 'utf8')))
    }

    const errors = new Set()
    for (const { route, url } of links) {
        const { pathname, hash } = url
        if (pages.has(pathname)) {
            if (hash && !pages.get(pathname).has(decodeURIComponent(hash.slice(1)))) {
                errors.add(route + ' links to missing fragment ' + pathname + hash)
            }
        } else if (pathname.endsWith('/') || !existsSync(new URL(pathname.slice(1), output))) {
            errors.add(route + ' links to missing file ' + pathname)
        }
    }
    assert.deepEqual([...errors], [])
})

const sections = {
    '/docs/': [
        'backends',
        'start',
        'installation',
        'macos',
        'mac-debian',
        'virtual-machines',
        'images',
        'storage',
        'snapshots',
        'backups',
        'guest-agent',
        'networking',
        'sandboxes',
        'roostop',
        'operations',
        'declarative',
        'troubleshooting',
    ],
    '/docs/fleets/': [
        'fleet',
        'connections',
        'projects',
        'users',
        'access',
        'storage-pools',
        'placement',
        'portability',
        'settings',
        'grants',
        'architecture',
        'recovery',
        'nixos',
        'appliance',
    ],
    '/docs/reference/': [
        'reference/cli',
        'daemon',
        'reference/manifest',
        'reference/manifest/types',
        'reference/nixos',
        'api',
        'reference/api',
    ],
}

function inspectNavigation(route, section) {
    const page = parse(readFileSync(new URL(route.slice(1) + 'index.html', output), 'utf8'))
    const pagination = {}
    const tabs = []
    const current = []
    const sidebar = []
    function inspect(node, region) {
        const attr = (key) => node.attrs?.find(({ name }) => name === key)?.value
        if (node.tagName === 'nav' && attr('aria-label') === 'Documentation sections')
            region = 'tabs'
        if (node.tagName === 'sl-sidebar-pane') region = 'sidebar'
        if (node.tagName === 'a') {
            const href = attr('href')
            if (region === 'tabs') {
                tabs.push(href)
                if (attr('aria-current')) current.push(href)
            }
            if (region === 'sidebar' && href.startsWith('/docs/')) sidebar.push(href)
            const rel = attr('rel')
            if (rel === 'prev' || rel === 'next') pagination[rel] = href
        }
        node.childNodes?.forEach((child) => inspect(child, region))
    }
    inspect(page)
    assert.deepEqual(tabs, Object.keys(sections), route)
    assert.deepEqual(current, [section], route)
    if (route !== '/docs/reference/api/') {
        assert.deepEqual(
            sidebar,
            [section, ...sections[section].map((slug) => '/docs/' + slug + '/')],
            route,
        )
    }
    return pagination
}

test('each section has its own sidebar and reading order', () => {
    const visited = new Set()
    for (const [section, slugs] of Object.entries(sections)) {
        const trail = [section, ...slugs.map((slug) => '/docs/' + slug + '/')]
        for (const [i, route] of trail.entries()) {
            assert.ok(!visited.has(route), 'duplicate guide ' + route)
            visited.add(route)
            const { prev, next } = inspectNavigation(route, section)
            // The endpoint explorer has its own navigation.
            if (route !== '/docs/reference/api/') assert.equal(prev, trail[i - 1], route)
            assert.equal(next, trail[i + 1], route)
        }
    }
    for (const path of globSync('**/*.md', { cwd: guides })) {
        const url = '/docs/' + path.replace(/(^|\/)index\.md$/, '$1').replace(/\.md$/, '/')
        assert.ok(visited.has(url), 'missing guide ' + url)
    }
    inspectNavigation('/docs/reference/cli/vm/create/', '/docs/reference/')
})

test('shell and JSON examples in the guides parse', () => {
    for (const path of globSync('**/*.md', { cwd: guides })) {
        const source = readFileSync(new URL(path, guides), 'utf8')
        for (const [, language, example] of source.matchAll(/^```(sh|json)\n([\s\S]*?)^```$/gm)) {
            if (language === 'json') {
                assert.doesNotThrow(() => JSON.parse(example), path)
            } else {
                const result = spawnSync('sh', ['-n'], { input: example, encoding: 'utf8' })
                assert.equal(result.status, 0, path + '\n' + example + result.stderr)
            }
        }
    }
})

test('guides select the intended destination even with legacy shell settings', () => {
    for (const path of globSync('**/*.md', { cwd: guides })) {
        const source = readFileSync(new URL(path, guides), 'utf8')
        for (const [, example] of source.matchAll(/^```sh\n([\s\S]*?)^```$/gm)) {
            const cleared = new Set(
                [...example.matchAll(/^unset (.+)$/gm)].flatMap(([, vars]) => vars.split(/\s+/)),
            )
            for (const name of cleared) {
                if (name.startsWith('ROOST_'))
                    assert.ok(cleared.has(name.replace(/^ROOST_/, 'BERTH_')), path + ': ' + name)
            }
            if (/^export ROOST_INSTANCE=/m.test(example))
                assert.ok(cleared.has('ROOST_CONTEXT'), path)
        }
    }
})
