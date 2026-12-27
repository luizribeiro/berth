import assert from 'node:assert/strict'
import { globSync, readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import test from 'node:test'

const root = resolve(import.meta.dirname, '../.generated/docs/reference')
const read = (route) => readFileSync(resolve(root, route, 'index.md'), 'utf8')

test('nested commands, subheadings, defaults and multiline usage survive clap help', () => {
    const cli = read('cli')
    assert.match(cli, /## Global options/)
    assert.match(cli, /\*\*Environment\*\* `BERTH_INSTANCE`/)
    assert.match(cli, /\| 5 \| no answer in time or outcome unknown \|/)
    assert.match(read('cli/apply'), /berth apply \[OPTIONS\] --file <FILE>\nberth apply <COMMAND>/)
    const create = read('cli/vm/create')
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
    assert.match(read('nixos/node'), /services\.berth\.node\.listen\.iroh/)
    assert.match(read('nixos/vms'), /services\.berth\.vms\.<name>\.spec\.cpu\.vcpus/)
    assert.match(read('nixos'), /services\.berth\.prune[^#]*\*\*Default\*\* `true`/)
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
