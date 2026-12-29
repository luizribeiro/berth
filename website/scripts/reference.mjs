import { execFileSync } from 'node:child_process'
import {
    copyFileSync,
    existsSync,
    globSync,
    mkdirSync,
    readFileSync,
    unlinkSync,
    writeFileSync,
} from 'node:fs'
import { dirname, join, resolve } from 'node:path'

const website = resolve(import.meta.dirname, '..')
const output = join(website, '.generated/docs/reference')
const source = resolve(process.env.ROOST_SOURCE || join(website, '..'))
const api = join(source, 'crates/portable/api')
const binary =
    process.env.ROOST_CLI_REFERENCE || join(source, 'target/debug/examples/cli-reference')
const reference = JSON.parse(execFileSync(binary, { encoding: 'utf8', env: {} }))
const program = reference.command.name
const pages = new Map()

function page(route, title, description, sections) {
    const frontmatter = [
        '---',
        'title: ' + JSON.stringify(title),
        'description: ' + JSON.stringify(description),
        '---',
    ].join('\n')
    const body = [frontmatter, ...sections]
        .filter(Boolean)
        .map((text) => text.trim())
        .join('\n\n')
    pages.set(route + '/index.md', body + '\n')
}

function writePages() {
    for (const [file, content] of pages) {
        const path = join(output, file)
        if (existsSync(path) && readFileSync(path, 'utf8') === content) continue
        mkdirSync(dirname(path), { recursive: true })
        writeFileSync(path, content)
    }
    for (const file of globSync('{cli,manifest,nixos}/**/index.md', { cwd: output })) {
        if (!pages.has(file)) unlinkSync(join(output, file))
    }
}

const code = (value) => '`' + value + '`'
const link = (label, route) => `[${label}](/docs/reference/${route}/)`
const tableRow = (cells) =>
    '| ' +
    cells.map((cell) => String(cell).replaceAll('|', '\\|').replaceAll('\n', ' ')).join(' | ') +
    ' |'

const examples = {
    'vm create': 'vm create web --image debian-13 --cpus 2 --memory 2G --disk 10G',
    'vm ssh': 'vm ssh web',
    'vm exec': 'vm exec web -- uname -a',
    'vm list': 'vm list --output json',
    'vm connect': 'vm connect web 8080',
    'vm set': 'vm set web --cpu-weight 200',
    'apply diff': 'apply diff --file manifest.json',
}

function cli(node, args = []) {
    const command = [program, ...args].join(' ')
    const route = ['cli', ...args].join('/')
    const intro = args.length
        ? node.description
        : 'Use ' + code(program) + ' to manage Roost on this computer or connect to a fleet.'
    const sections = [
        intro,
        node.aliases.length && '**Aliases** ' + node.aliases.map(code).join(', '),
        '## Usage',
        '```text\n' + node.usage + '\n```',
    ]
    const example = examples[args.join(' ')]
    if (example) sections.push('## Example', '```sh\n' + program + ' ' + example + '\n```')

    if (node.children.length) {
        const rows = ['| Command | Purpose |', '| --- | --- |']
        for (const child of node.children) {
            rows.push(tableRow([link(code(child.name), route + '/' + child.name), child.about]))
            cli(child, [...args, child.name])
        }
        sections.push('## Commands', rows.join('\n'))
    }
    for (const [heading, group] of Object.entries(
        Object.groupBy(node.args, (arg) => arg.heading),
    )) {
        sections.push('## ' + heading)
        for (const { signature, help, aliases, env, defaults, choices } of group) {
            sections.push('### ' + code(signature), help)
            if (aliases.length)
                sections.push('**Aliases** ' + aliases.map((a) => code('--' + a)).join(', '))
            if (env) sections.push('**Environment** ' + code(env))
            if (defaults.length) sections.push('**Default** ' + defaults.map(code).join(', '))
            if (choices.some(([, help]) => help)) {
                sections.push(
                    '**Choices**',
                    choices
                        .map(([name, help]) => '- ' + code(name) + (help ? ' — ' + help : ''))
                        .join('\n'),
                )
            } else if (choices.length) {
                sections.push('**Choices** ' + choices.map(([name]) => name).join(', '))
            }
        }
    }

    if (args.length) {
        const parent = args.slice(0, -1)
        sections.push(
            '## Related',
            [
                '- ' +
                    link(
                        parent.length ? code(program + ' ' + parent.join(' ')) : 'All commands',
                        ['cli', ...parent].join('/'),
                    ),
                '- [Global options and environment variables](/docs/reference/cli/#global-options)',
                '- [Exit codes](/docs/reference/cli/#exit-codes)',
            ].join('\n'),
        )
    } else {
        sections.push(
            '## Exit codes',
            ['| Status | Meaning |', '| --- | --- |', ...reference.exitCodes.map(tableRow)].join(
                '\n',
            ),
            'After a timeout, check whether the change took effect before you try again. ' +
                link(code(program + ' vm exec'), 'cli/vm/exec') +
                ' returns the exit status of the command in the guest.',
        )
    }
    page(route, args.length ? command : 'Command line', intro.split('\n')[0], sections)
}

function typeOf(schema) {
    if (schema.$ref) {
        const name = schema.$ref.split('/').at(-1)
        return `[${name}](/docs/reference/manifest/types/#${name.toLowerCase()})`
    }
    if (schema.anyOf) return schema.anyOf.map(typeOf).join(' or ')
    if (schema.enum) return schema.enum.map((value) => code(JSON.stringify(value))).join(', ')
    if ('const' in schema) return code(JSON.stringify(schema.const))
    if (Array.isArray(schema.type)) {
        return schema.type
            .map((type) => (type === 'null' ? 'null' : typeOf({ ...schema, type })))
            .join(' or ')
    }
    if (schema.patternProperties) {
        const [value] = Object.values(schema.patternProperties)
        return 'Map of ' + typeOf(value)
    }
    if (schema.properties) {
        const fields = Object.entries(schema.properties).map(
            ([name, prop]) => code(name) + ' → ' + typeOf(prop),
        )
        return '{ ' + fields.join(', ') + ' }'
    }
    if (schema.items)
        return (schema.uniqueItems ? 'Unique list of ' : 'List of ') + typeOf(schema.items)
    const parts = [schema.type]
    if (schema.pattern) parts.push('matching ' + code(schema.pattern))
    if (schema.minimum != null) parts.push('≥ ' + schema.minimum)
    if (schema.maximum != null) parts.push('≤ ' + schema.maximum)
    return parts.join(' ')
}

function fields(schema) {
    return [
        '| Field | Type | Default | Description |',
        '| --- | --- | --- | --- |',
        ...Object.entries(schema.properties).map(([name, prop]) => {
            const fallback = schema.required?.includes(name) ? '**Required**' : '—'
            const value = 'default' in prop ? code(JSON.stringify(prop.default)) : fallback
            return tableRow([code(name), typeOf(prop), value, prop.description ?? ''])
        }),
    ].join('\n')
}

function manifest() {
    const json = join(api, 'schema/manifest.json')
    const schema = JSON.parse(readFileSync(json, 'utf8'))
    page('manifest', 'Manifest fields', schema.description, [
        schema.description,
        'Check a file with ' +
            link(code(program + ' apply diff'), 'cli/apply/diff') +
            '. Follow a type name to see its fields and accepted values.',
        '## Top-level fields',
        'Each map is a JSON object keyed by [name](/docs/reference/manifest/types/#name). For example, `vms.web` declares a VM named `web`.',
        fields(schema),
        'A dash means the schema does not specify a default. The node can still supply a value when it resolves the configuration.',
        '## Example',
        'This manifest declares a volume named `data` in the default storage pool.',
        '```json\n{ "volumes": { "data": { "spec": { "size": 10 } } } }\n```',
    ])
    const sections = [
        link('Top-level manifest fields', 'manifest'),
        'To configure a VM, start with [VmEntry](#vmentry) and follow its `spec` field to [VmSpec](#vmspec).',
    ]
    for (const [name, definition] of Object.entries(schema.$defs)) {
        sections.push('## ' + name, definition.description)
        if (definition.properties) sections.push(fields(definition))
        else if (definition.oneOf) {
            sections.push(
                'Choose one of the following values.',
                definition.oneOf
                    .map(
                        (variant) =>
                            '- ' +
                            typeOf(variant) +
                            (variant.description ? ' — ' + variant.description : ''),
                    )
                    .join('\n'),
            )
        } else sections.push(typeOf(definition))
    }
    page(
        'manifest/types',
        'Manifest types',
        'Fields and values for declared Roost objects.',
        sections,
    )
}

function nixos() {
    const options = JSON.parse(
        execFileSync(
            'nix',
            ['eval', '--impure', '--json', '--file', join(import.meta.dirname, 'options.nix')],
            { encoding: 'utf8' },
        ),
    )
    const groups = Object.groupBy(options, (opt) => opt.name.split('.')[2])
    const module = options[0].name.split('.')[1]
    const index = [
        'Import ' +
            code(module + '.nixosModules.' + module) +
            ' and set ' +
            code('services.' + module + '.enable = true;') +
            '. ' +
            'These options come from the NixOS module. Replace `<name>` with the name of your object.',
        '## Option groups',
    ]
    const links = []
    const common = []
    for (const [name, group] of Object.entries(groups)) {
        const sections = []
        for (const opt of group) {
            sections.push(
                '## ' + code(opt.name),
                opt.description?.replaceAll('{option}', ''),
                '**Type** ' + code(opt.type),
            )
            if (opt.default) sections.push('**Default** ' + code(opt.default.text))
            if (opt.example) sections.push('**Example** ' + code(opt.example.text))
        }
        if (group.length === 1) {
            common.push(...sections)
        } else {
            const route = 'nixos/' + name.toLowerCase()
            const title = 'services.' + module + '.' + name
            links.push('- ' + link(code(title), route))
            page(route, title, `NixOS options for ${title}.`, [
                link('All NixOS options', 'nixos'),
                ...sections,
            ])
        }
    }
    page('nixos', 'NixOS options', 'Options for configuring a Roost node with NixOS.', [
        ...index,
        links.join('\n'),
        ...common,
    ])
}

cli(reference.command)
for (const command of Object.keys(examples)) {
    if (!pages.has(['cli', ...command.split(' '), 'index.md'].join('/')))
        throw new Error(`There is an example for "${program} ${command}", which does not exist`)
}
manifest()
nixos()
writePages()
copyFileSync(join(api, 'openapi.json'), join(website, '.generated/openapi.json'))
console.log(`Wrote ${pages.size} reference pages`)
