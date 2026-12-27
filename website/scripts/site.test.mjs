import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { existsSync, globSync, readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import test from 'node:test'
import { parse } from 'parse5'

const guides = new URL('../../docs/guide/', import.meta.url)
const output = new URL('../dist/', import.meta.url)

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
    const source = process.env.BERTH_SOURCE ?? resolve(import.meta.dirname, '../..')
    const schema = ['crates/portable/api', 'crates/berth-api']
        .map((dir) => resolve(source, dir, 'openapi.json'))
        .find(existsSync)
    assert.ok(schema, 'OpenAPI document in the selected source tree')
    const api = readFileSync(schema)
    assert.deepEqual(readFileSync(new URL('openapi.json', output)), api)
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

test('the Next links reach every guide after its prerequisites', () => {
    const trail = []
    let route = '/docs/'
    while (route) {
        assert.ok(!trail.includes(route), 'Next links loop at ' + route)
        trail.push(route)
        const page = parse(readFileSync(new URL(route.slice(1) + 'index.html', output), 'utf8'))
        const navigation = new Map()
        function inspect(node) {
            if (node.tagName === 'a') {
                const attr = (key) => node.attrs.find(({ name }) => name === key)?.value
                const rel = attr('rel')
                if (rel === 'prev' || rel === 'next') navigation.set(rel, attr('href'))
            }
            node.childNodes?.forEach(inspect)
        }
        inspect(page)
        // The standalone endpoint explorer has no Starlight navigation.
        if (route !== '/docs/reference/api/')
            assert.equal(navigation.get('prev'), trail.at(-2), route)
        route = navigation.get('next')
    }
    assert.equal(trail.at(-1), '/docs/reference/api/')

    for (const path of globSync('**/*.md', { cwd: guides })) {
        const url = '/docs/' + path.replace(/(^|\/)index\.md$/, '$1').replace(/\.md$/, '/')
        assert.ok(trail.includes(url), 'missing guide ' + url)
    }

    for (const sequence of [
        [
            'start',
            'installation',
            'macos',
            'projects',
            'virtual-machines',
            'images',
            'storage',
            'storage-pools',
        ],
        [
            'storage-pools',
            'snapshots',
            'backups',
            'guest-agent',
            'networking',
            'sandboxes',
            'operations',
            'fleet',
        ],
        ['virtual-machines', 'operations', 'recovery'],
        ['fleet', 'connections', 'architecture', 'recovery', 'appliance'],
        ['projects', 'fleet', 'users', 'access', 'placement', 'settings', 'grants', 'recovery'],
        ['recovery', 'declarative', 'nixos', 'appliance', 'troubleshooting', 'api'],
        ['backups', 'fleet', 'placement', 'portability', 'settings'],
        ['operations', 'api', 'reference/cli', 'reference/manifest', 'reference/nixos'],
    ]) {
        let previous = 0
        for (const slug of sequence) {
            const index = trail.indexOf('/docs/' + slug + '/')
            assert.ok(index > previous, slug + ' must follow ' + trail[previous])
            previous = index
        }
    }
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
