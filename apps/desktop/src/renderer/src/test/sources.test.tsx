// SPDX-License-Identifier: AGPL-3.0-only
/** The Sources tab: a mirror proven by its content is used without starting over. */
import { describe, expect, it } from 'vitest'
import { fireEvent, screen, waitFor } from '@testing-library/react'
import { ipc } from './setup'
import { item, renderWith, view } from './harness'
import { useI18n } from '../i18n'
import { SourcesTab } from '../windows/VaultTabs'
import type { VaultDetails } from '../tauri/platform'

function Tab({ details }: { details: VaultDetails }): JSX.Element {
  const { t, locale } = useI18n()
  return <SourcesTab d={item({ id: 7, name: 'f.iso', state: 'failed' })} details={details} t={t} locale={locale} />
}

describe('sources', () => {
  it('a mirror proven by comparing its content says so and resumes when used', async () => {
    ipc.handlers.set('use_source', () => undefined)
    const details: VaultDetails = {
      sources: {
        active: 0,
        switches: [],
        list: [
          { id: 0, url: 'https://a.example/f.iso', added_by: 'user', added_unix: 1, compatibility: 'same_by_validator', bytes_delivered: 0 },
          { id: 1, url: 'https://b.example/f.iso', added_by: 'user', added_unix: 1, compatibility: 'same_by_fingerprint', bytes_delivered: 0 }
        ]
      }
    }
    await renderWith(<Tab details={details} />, { view: view([]) })
    expect(await screen.findByText('Yes, by comparing its content')).toBeTruthy()
    const use = screen.getAllByRole('button', { name: 'Use' })
    fireEvent.click(use[use.length - 1])
    await waitFor(() => expect(ipc.called('use_source')).toEqual([{ id: 7, source: 1, restart: false }]))
    expect(screen.queryByRole('alertdialog')).toBeNull()
  })
})
