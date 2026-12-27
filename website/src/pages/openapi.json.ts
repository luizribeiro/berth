import { readFileSync } from 'node:fs'

export function GET() {
    return new Response(readFileSync('.generated/openapi.json'), {
        headers: { 'Content-Type': 'application/json' },
    })
}
