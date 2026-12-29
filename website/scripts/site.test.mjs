import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { existsSync, globSync, readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import test from 'node:test'
import { parse } from 'parse5'
import { sections } from '../src/sections.mjs'

const guides = new URL('../../docs/guide/', import.meta.url)
const output = new URL('../dist/', import.meta.url)
const source = process.env.ROOST_SOURCE || resolve(import.meta.dirname, '../..')

if (process.env.ROOST_DOCS_RELEASE === '1') {
    const start = readFileSync(new URL('start.md', guides), 'utf8').replaceAll('\\\n', ' ')

    function checkPull(url, sha, arch) {
        const command = start.split('\n').find((line) => line.includes(url))
        assert.ok(command?.includes('image pull debian-13 '), arch)
        assert.ok(command.includes('--sha256 ' + sha), arch)
        assert.ok(command.includes('--arch ' + arch), arch)
    }

    test('all Debian x86 examples use the Nix test image', () => {
        const fixture = readFileSync(resolve(source, 'nix/fixtures.nix'), 'utf8')
        const url = fixture.match(/url = "(https:\/\/cloud\.debian\.org\/[^"]+)"/)[1]
        const sha = fixture.match(/debian-cloud-image = [^}]*sha256 = "([a-f0-9]{64})"/)[1]
        checkPull(url, sha, 'x86_64')
        for (const file of [
            new URL('../../README.md', import.meta.url),
            ...globSync('*.md', { cwd: guides }).map((file) => new URL(file, guides)),
        ]) {
            const guide = readFileSync(file, 'utf8')
            for (const match of guide.matchAll(
                /https:\/\/cloud\.debian\.org\/[^"\s]*amd64[^"\s]*\.qcow2/g,
            )) {
                assert.equal(match[0], url, file.pathname)
                const next = guide.slice(match.index + url.length).split('\n')[1]
                assert.ok(next.includes(sha), file.pathname)
            }
        }
    })

    test('Mac instructions pin the Debian download tested on both backends', () => {
        const guide = readFileSync(new URL('mac-debian.md', guides), 'utf8')
        const fixture = readFileSync(
            resolve(source, 'crates/portable/image-codec/tests/fixtures/debian.rs'),
            'utf8',
        )
        const url = fixture.match(/const URL: &str = "([^"]+)"/)[1]
        const sha = fixture.match(/const QCOW_SHA: &str = "([a-f0-9]{64})"/)[1]
        checkPull(url, sha, 'aarch64')
        assert.ok(guide.includes('](' + url + ')'), 'ARM64 download link')
        for (const field of ['QCOW_BYTES', 'RAW_BYTES']) {
            const bytes = fixture.match(new RegExp(field + ': u64 = ([0-9_]+)'))[1]
            assert.ok(guide.includes(bytes.replaceAll('_', ',')), field)
        }
        const commands = guide.replaceAll('\\\n', ' ')
        const local = commands.split('\n').find((line) => line.includes('image import debian-13 '))
        assert.ok(local?.includes('--sha256 ' + sha))
        assert.ok(local.includes('--arch aarch64'))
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
    const schema = resolve(source, 'crates/portable/api/openapi.json')
    const api = readFileSync(schema)
    assert.ok(
        readFileSync(new URL('openapi.json', output)).equals(api),
        'Built OpenAPI document differs from ' + schema + '. Check ROOST_SOURCE and rebuild.',
    )
    const { paths, info } = JSON.parse(api)
    const releases = readFileSync(new URL('releases/index.html', output), 'utf8')
    assert.ok(releases.includes('<code>' + info.version + '</code>'))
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

// The pages of each section in reading order, by the address of its overview.
const trails = new Map(
    sections.map(({ link, items }) => [
        link,
        items.flatMap((item) => item.items ?? item).map((page) => page.link),
    ]),
)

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
    assert.deepEqual(tabs, [...trails.keys()], route)
    assert.deepEqual(current, [section], route)
    if (route !== '/docs/reference/api/') assert.deepEqual(sidebar, trails.get(section), route)
    return pagination
}

test('each section has its own sidebar and reading order', () => {
    const visited = new Set()
    for (const [section, trail] of trails) {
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
    for (const page of ['cli', 'manifest', 'manifest/types', 'nixos', 'api'])
        assert.ok(visited.has('/docs/reference/' + page + '/'), 'missing reference ' + page)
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

test('guide examples clear destination settings before selecting an instance', () => {
    for (const path of globSync('**/*.md', { cwd: guides })) {
        const source = readFileSync(new URL(path, guides), 'utf8')
        for (const [, example] of source.matchAll(/^```sh\n([\s\S]*?)^```$/gm)) {
            const cleared = new Set(
                [...example.matchAll(/^unset (.+)$/gm)].flatMap(([, vars]) => vars.split(/\s+/)),
            )
            if (/^export ROOST_INSTANCE=/m.test(example))
                assert.ok(cleared.has('ROOST_CONTEXT'), path)
        }
    }
})
