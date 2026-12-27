import { defineRouteMiddleware } from '@astrojs/starlight/route-data'
import { sectionFor } from './sections.mjs'

export const onRequest = defineRouteMiddleware(({ locals, url }) => {
    const route = locals.starlightRoute
    const section = sectionFor(url.pathname)
    const group = route.sidebar.find((entry) => entry.label === section?.label)
    if (group?.type !== 'group') return

    route.sidebar = group.entries
    // Starlight computes pagination across the full sidebar before middleware runs.
    const { prev, next } = route.pagination
    if (prev && sectionFor(prev.href) !== section) route.pagination.prev = undefined
    if (next && sectionFor(next.href) !== section) route.pagination.next = undefined
})
