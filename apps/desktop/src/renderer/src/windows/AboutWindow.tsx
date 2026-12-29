// SPDX-License-Identifier: AGPL-3.0-only
import { useEffect, useState } from 'react'
import { getVersion } from '@tauri-apps/api/app'
import { Mail } from 'lucide-react'
import { useI18n } from '../i18n'
import { closeThisWindow } from '../tauri/native'
import { copyText } from '../tauri/clipboard'
import { composeInvitation, invitationText } from '../tauri/invite'
import appIcon from '@brand/voltget-app-icon.svg'
import { Frame } from './Frame'
import { AboutUpdate } from './AboutUpdate'
import { openTool } from '../app/windows'
import { useUpdateStatus } from '../app/useUpdate'
import { productVersion } from '../app/version'
import { Glyph, ICON } from '../ui/icons'

/** What Tell a Friend last did: nothing yet, no mail app (offer the text), the app not answering, or the text copied. */
type Invite = 'idle' | 'no_mail_app' | 'failed' | 'copied'

/**
 * About VoltGet (Owner Override 04): the product, not its machinery — the
 * approved app icon (yellow on its dark field in either theme), the name, the
 * version as people read it ("Version 1.0"), the line that says what it is
 * for, Tell a Friend and Check for Updates side by side (`AboutUpdate`), and
 * under Legal notices the copyright line and the way to every open-source
 * component's notice (Help › Legal › Third-party notices), never removed.
 * About does not state a licence for VoltGet itself: none is owner-approved.
 */
export function AboutWindow(): JSX.Element {
  const { t } = useI18n()
  const [built, setBuilt] = useState('')
  const [invite, setInvite] = useState<Invite>('idle')
  const [legal, setLegal] = useState(false)
  useEffect(() => {
    void getVersion().then(setBuilt).catch(() => undefined)
  }, [])
  // The version the updater compares against, so About and the updater can
  // never disagree; the app's own until the updater has answered.
  const update = useUpdateStatus()
  const version = productVersion(update?.current_version || built)
  const tell = async (): Promise<void> => {
    const outcome = await composeInvitation()
    setInvite(outcome === 'opened' ? 'idle' : outcome)
  }
  const copy = async (): Promise<void> => {
    try {
      await copyText(await invitationText())
      setInvite('copied')
    } catch {
      /* the clipboard refused: the offer stays */
    }
  }
  return (
    <Frame kind="about" className="about" fit onEnter={() => void closeThisWindow()} buttons={<><span className="spacer" /><button className="btn btn-primary" onClick={() => void closeThisWindow()}>{t('common.close')}</button></>}>
      <div className="about-body">
        <img className="about-icon" src={appIcon} alt="" width={64} height={64} draggable={false} />
        <h1>VoltGet</h1>
        <p className="about-version num">{version ? t('about.version', { version }) : ' '}</p>
        <p className="tagline">{t('about.tagline')}</p>
        <AboutUpdate>
          <button type="button" className="btn btn-invite" title={t('about.tellFriendTip')} onClick={() => void tell()}>
            <Glyph icon={Mail} size={ICON.control} />
            {t('about.tellFriend')}
          </button>
        </AboutUpdate>
        {invite !== 'idle' && (
          <p className="about-invite-note" role="status">
            {invite === 'copied' ? (
              t('about.inviteCopied')
            ) : (
              <>
                {t(invite === 'no_mail_app' ? 'about.noMailApp' : 'about.mailFailed')}{' '}
                <button type="button" className="link-btn" onClick={() => void copy()}>
                  {t('about.copyInvite')}
                </button>
              </>
            )}
          </p>
        )}
        <div className="about-legal">
          <button type="button" className="link-btn" aria-expanded={legal} aria-controls="about-legal-text" onClick={() => setLegal((v) => !v)}>
            {t('about.legal')}
          </button>
          {legal && (
            <div id="about-legal-text" className="about-legal-text">
              <p>{t('about.copyright')}</p>
              <p>{t('about.legalText')}</p>
              <button type="button" className="link-btn" onClick={() => void openTool('help', t, { args: { article: 'legal' } })}>
                {t('about.viewNotices')}
              </button>
            </div>
          )}
        </div>
      </div>
    </Frame>
  )
}
