import assert from 'node:assert/strict'
import { globSync, readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import test from 'node:test'

const root = resolve(import.meta.dirname, '../.generated/docs/reference')
const read = (route) => readFileSync(resolve(root, route, 'index.md'), 'utf8')

if (process.env.ROOST_DOCS_RELEASE === '1') {
    test('release reference uses Roost names across the CLI, manifest, NixOS and API', () => {
        const cli = read('cli')
        assert.match(cli, /^roost \[OPTIONS\] <COMMAND>$/m)
        for (const variable of ['CONTEXT', 'INSTANCE', 'RELAY_ONLY'])
            assert.ok(cli.includes('**Environment** `ROOST_' + variable + '`'), variable)
        assert.ok(read('manifest').includes('`roost apply`'))
        const api = JSON.parse(readFileSync(resolve(root, '../../openapi.json'), 'utf8'))
        assert.equal(api.info.title, 'Roost')
        assert.match(read('nixos'), /`roost\.nixosModules\.roost`/)
        assert.match(read('nixos/node'), /services\.roost\.node\.listen\.iroh/)
    })
}

test('nested commands, subheadings, defaults and multiline usage survive clap help', () => {
    const cli = read('cli')
    assert.match(cli, /## Global options/)
    const program = cli.match(/^([a-z]+) \[OPTIONS\] <COMMAND>$/m)?.[1]
    assert.ok(['roost', 'berth'].includes(program))
    assert.match(cli, /\*\*Environment\*\* `(?:ROOST|BERTH)_INSTANCE`/)
    assert.doesNotMatch(cli, /\[env:/)
    assert.match(cli, /\| 5 \| no answer in time or outcome unknown \|/)
    assert.ok(
        read('cli/apply').includes(
            `${program} apply [OPTIONS] --file <FILE>\n${program} apply <COMMAND>`,
        ),
    )
    const create = read('cli/vm/create')
    assert.ok(create.includes(`title: "${program} vm create"`))
    assert.ok(create.includes(`${program} vm create web --image debian-13`))
    assert.match(create, /### `--agent /)
    assert.match(create, /## Placement/)
    assert.match(create, /### `--require-capability <CAPABILITY>`/)
    assert.match(create, /boot\.uefi/)
    assert.doesNotMatch(create, /## +Possible values|--context <NAME>/)
    assert.match(read('cli/vm/ssh'), /\*\*Default\*\* `22`/)
    assert.match(read('cli/fleet/invite/node'), /## Usage/)
})

test('schema fields and choices, nullable collections and NixOS defaults', () => {
    assert.match(read('manifest'), /\| `vms` \| Map of \[VmEntry\]/)
    const types = read('manifest/types')
    assert.match(types, /\| `install` \| Unique list of \[AgentInstall\].* or null/)
    assert.match(types, /## OnRemove[^#]*"keepData"/)
    assert.match(read('nixos/node'), /services\.(?:roost|berth)\.node\.listen\.iroh/)
    assert.match(read('nixos/vms'), /services\.(?:roost|berth)\.vms\.<name>\.spec\.cpu\.vcpus/)
    assert.match(read('nixos'), /services\.(?:roost|berth)\.prune[^#]*\*\*Default\*\* `true`/)
})

test('reference pages link to existing pages and headings', () => {
    for (const file of globSync('**/index.md', { cwd: root })) {
        const source = readFileSync(resolve(root, file), 'utf8')
        for (const match of source.matchAll(
            /\]\(\/docs\/reference\/([^#)]+)\/?(?:#([\w-]+))?\)/g,
        )) {
            const [, route, anchor] = match
            const target = read(route)
            if (anchor) {
                const headings = [...target.matchAll(/^## (.+)$/gm)]
                assert.ok(
                    headings.some(([, name]) => name.toLowerCase().replaceAll(' ', '-') === anchor),
                    match[0],
                )
            }
        }
    }
})
