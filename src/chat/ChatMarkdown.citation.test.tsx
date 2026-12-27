import { fireEvent, render, screen } from '@testing-library/react'
import { describe, expect, it } from 'vitest'
import { ChatMarkdown } from './ChatMarkdown'
import { buildCitationMap, type CitationView } from './citations'

describe('ChatMarkdown citation popover', () => {
  it('renders the popover in the viewport layer instead of the clipped message container', () => {
    const citation: CitationView = {
      kind: 'web',
      n: 4,
      title: 'Introducing Claude Opus 5',
      url: 'https://www.anthropic.com/news/claude-opus-5',
      host: 'anthropic.com',
      snippet: 'A source snippet.',
    }
    const { container } = render(
      <ChatMarkdown content="See source [4]." citations={new Map([[4, citation]])} />,
    )

    fireEvent.click(screen.getByRole('button', { name: '来源 4' }))
    const popover = screen.getByRole('dialog', { name: '来源 4' })

    expect(container.contains(popover)).toBe(false)
    expect(document.body.contains(popover)).toBe(true)

    fireEvent.keyDown(document, { key: 'Escape' })
    expect(screen.queryByRole('dialog', { name: '来源 4' })).not.toBeInTheDocument()
  })

  it('keeps [kb:...] and [n] citations hoisted from code_exec clickable', () => {
    const kbCite = 'kb:abcdefabcdefabcdefabcdefabcdefab-1'
    const map = buildCitationMap([
      {
        id: 'ce-cite',
        toolName: 'code_exec',
        source: 'native',
        status: 'success',
        structured_content: {
          type: 'code_exec',
          description: 'Search KB and web',
          knowledgeHits: [
            { n: 1, citation: kbCite, docName: 'architecture.md', score: 0.95, text: 'Code Mode sandbox rules.' },
          ],
          webCitations: [
            { n: 1, title: 'QuickJS-NG', url: 'https://quickjs-ng.github.io/quickjs/', snippet: 'Modern ES2023 engine' },
          ],
        },
      },
    ])

    render(<ChatMarkdown content={`Internal [${kbCite}] and web [1].`} citations={map} />)

    fireEvent.click(screen.getByRole('button', { name: '来源 1' }))
    expect(screen.getByRole('dialog', { name: '来源 1' })).toHaveTextContent('QuickJS-NG')
    fireEvent.keyDown(document, { key: 'Escape' })

    fireEvent.click(screen.getByRole('button', { name: '来源 2' }))
    const kbPopover = screen.getByRole('dialog', { name: '来源 2' })
    expect(kbPopover).toHaveTextContent('architecture.md')
    expect(kbPopover).toHaveTextContent('Code Mode sandbox rules.')
  })
})
