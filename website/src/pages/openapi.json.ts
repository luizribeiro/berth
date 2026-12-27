import { readFileSync } from 'node:fs'

export function GET() {
    return new Response(readFileSync('../crates/berth-api/openapi.json'), {
        headers: { 'Content-Type': 'application/json' },
    })
}
