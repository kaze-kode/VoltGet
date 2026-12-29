// SPDX-License-Identifier: AGPL-3.0-only
/**
 * A small ICU MessageFormat subset: the parts VoltGet's strings use, and
 * nothing a translator could not read.
 *
 *   Plain text {name} interpolation
 *   {count, plural, one {# download} other {# downloads}}
 *   {count, plural, =0 {No downloads} other {…}}
 *   {kind, select, http {HTTP proxy} other {…}}
 *
 * `#` inside a plural branch is the number, formatted for the locale. Plural
 * categories come from `Intl.PluralRules`, so Arabic's six forms, the Slavic
 * three and the East Asian one all work without code per language.
 *
 * Apostrophes are ordinary characters: French and Italian use them constantly,
 * and ICU's quoting rules around them are a common source of broken strings.
 */

export type Vars = Record<string, string | number>

type Part =
  | { t: 'text'; v: string }
  | { t: 'var'; name: string }
  | { t: 'hash' }
  | { t: 'plural'; name: string; branches: Record<string, Part[]> }
  | { t: 'select'; name: string; branches: Record<string, Part[]> }

const cache = new Map<string, Part[]>()

export function parse(src: string): Part[] {
  const hit = cache.get(src)
  if (hit) return hit
  const [parts, end] = parseParts(src, 0, false)
  if (end !== src.length) throw new SyntaxError(`unbalanced "}" at ${end}`)
  cache.set(src, parts)
  return parts
}

function parseParts(s: string, i: number, inBranch: boolean): [Part[], number] {
  const out: Part[] = []
  let text = ''
  const flush = (): void => {
    if (text) out.push({ t: 'text', v: text })
    text = ''
  }
  while (i < s.length) {
    const c = s[i]
    if (c === '}') {
      if (!inBranch) throw new SyntaxError(`unexpected "}" at ${i}`)
      break
    }
    if (c === '#' && inBranch) {
      flush()
      out.push({ t: 'hash' })
      i++
      continue
    }
    if (c === '{') {
      flush()
      const close = s.indexOf('}', i)
      const comma = s.indexOf(',', i)
      if (close < 0) throw new SyntaxError(`unclosed "{" at ${i}`)
      if (comma < 0 || comma > close) {
        const name = s.slice(i + 1, close).trim()
        if (!/^[A-Za-z][\w]*$/.test(name)) throw new SyntaxError(`bad variable "${name}"`)
        out.push({ t: 'var', name })
        i = close + 1
        continue
      }
      const name = s.slice(i + 1, comma).trim()
      const rest = s.indexOf(',', comma + 1)
      if (rest < 0) throw new SyntaxError(`expected "," after the type in "{${name}, …"`)
      const kind = s.slice(comma + 1, rest).trim()
      if (kind !== 'plural' && kind !== 'select') throw new SyntaxError(`unknown type "${kind}"`)
      i = rest + 1
      const branches: Record<string, Part[]> = {}
      for (;;) {
        while (i < s.length && /\s/.test(s[i])) i++
        if (s[i] === '}') {
          i++
          break
        }
        const open = s.indexOf('{', i)
        if (open < 0) throw new SyntaxError(`branch without "{" in "${name}"`)
        const key = s.slice(i, open).trim()
        if (!key) throw new SyntaxError(`empty branch key in "${name}"`)
        const [body, j] = parseParts(s, open + 1, true)
        if (s[j] !== '}') throw new SyntaxError(`unclosed branch "${key}" in "${name}"`)
        branches[key] = body
        i = j + 1
      }
      if (!branches.other) throw new SyntaxError(`"${name}" has no "other" branch`)
      out.push({ t: kind, name, branches })
      continue
    }
    text += c
    i++
  }
  flush()
  return [out, i]
}

/** Variable names a message uses, plural and select selectors included. */
export function variables(src: string): Set<string> {
  const names = new Set<string>()
  const walk = (parts: Part[]): void => {
    for (const p of parts) {
      if (p.t === 'var') names.add(p.name)
      else if (p.t === 'plural' || p.t === 'select') {
        names.add(p.name)
        Object.values(p.branches).forEach(walk)
      }
    }
  }
  walk(parse(src))
  return names
}

/** Every plural expression's branch keys, for validation. */
export function pluralBranches(src: string): { name: string; keys: string[] }[] {
  const out: { name: string; keys: string[] }[] = []
  const walk = (parts: Part[]): void => {
    for (const p of parts) {
      if (p.t === 'plural') out.push({ name: p.name, keys: Object.keys(p.branches) })
      if (p.t === 'plural' || p.t === 'select') Object.values(p.branches).forEach(walk)
    }
  }
  walk(parse(src))
  return out
}

const rules = new Map<string, Intl.PluralRules>()
const numbers = new Map<string, Intl.NumberFormat>()

function pluralRules(locale: string): Intl.PluralRules {
  let r = rules.get(locale)
  if (!r) rules.set(locale, (r = new Intl.PluralRules(locale)))
  return r
}

export function numberFormat(locale: string): Intl.NumberFormat {
  let n = numbers.get(locale)
  if (!n) numbers.set(locale, (n = new Intl.NumberFormat(locale)))
  return n
}

export function format(src: string, vars: Vars | undefined, locale: string): string {
  return render(parse(src), vars ?? {}, locale, undefined)
}

function render(parts: Part[], vars: Vars, locale: string, hash: number | undefined): string {
  let out = ''
  for (const p of parts) {
    switch (p.t) {
      case 'text':
        out += p.v
        break
      case 'hash':
        out += hash === undefined ? '#' : numberFormat(locale).format(hash)
        break
      case 'var': {
        const v = vars[p.name]
        out += v === undefined ? `{${p.name}}` : typeof v === 'number' ? numberFormat(locale).format(v) : v
        break
      }
      case 'plural': {
        const n = Number(vars[p.name] ?? 0)
        const branch = p.branches[`=${n}`] ?? p.branches[pluralRules(locale).select(n)] ?? p.branches.other
        out += render(branch, vars, locale, n)
        break
      }
      case 'select': {
        const v = String(vars[p.name] ?? '')
        out += render(p.branches[v] ?? p.branches.other, vars, locale, hash)
        break
      }
    }
  }
  return out
}
