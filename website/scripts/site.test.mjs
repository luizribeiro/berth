import assert from 'node:assert/strict'
import { existsSync, globSync, readFileSync } from 'node:fs'
import test from 'node:test'
import { parse } from 'parse5'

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
    assert.deepEqual(
        readFileSync(new URL('openapi.json', output)),
        readFileSync(new URL('../../crates/berth-api/openapi.json', output)),
    )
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
