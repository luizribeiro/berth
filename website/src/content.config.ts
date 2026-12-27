import { defineCollection } from 'astro:content'
import { glob } from 'astro/loaders'
import { docsSchema } from '@astrojs/starlight/schema'

export const collections = {
    docs: defineCollection({
        loader: glob({
            base: '..',
            pattern: ['docs/guide/**/*.md', 'website/.generated/docs/**/*.md'],
            generateId: ({ entry }) =>
                entry
                    .replace(/^(docs\/guide|website\/\.generated\/docs)\//, 'docs/')
                    .replace(/(\/index)?\.md$/, ''),
        }),
        schema: docsSchema(),
    }),
}
