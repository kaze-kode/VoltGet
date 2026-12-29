// SPDX-License-Identifier: AGPL-3.0-only
/**
 * A file's kind, as a quiet outline icon: the category the Core assigned,
 * and a small semantic accent for the one kind people scan for by colour
 * (a PDF). One icon family (lucide), never a coloured file-type pack.
 */

import { FileArchive, FileBox, FileCog, FileImage, FileMusic, FileText, FileVideo2, File } from 'lucide-react'
import { STROKE } from './icons'

const ext = (name: string): string => {
  const i = name.lastIndexOf('.')
  return i > 0 ? name.slice(i + 1).toLowerCase() : ''
}

export function FileKindIcon({ name, category, size = 18 }: { name: string; category: string; size?: number }): JSX.Element {
  const e = ext(name)
  const props = { size, strokeWidth: STROKE, 'aria-hidden': true as const }
  if (category === 'archives') return <FileArchive {...props} />
  if (category === 'video') return <FileVideo2 {...props} />
  if (category === 'audio') return <FileMusic {...props} />
  if (category === 'documents') return <FileText {...props} className={e === 'pdf' ? 'fk-pdf' : undefined} />
  if (category === 'images') return <FileImage {...props} />
  if (category === 'applications') return ['iso', 'img', 'dmg', 'vhd', 'vhdx'].includes(e) ? <FileBox {...props} /> : <FileCog {...props} />
  return <File {...props} />
}
