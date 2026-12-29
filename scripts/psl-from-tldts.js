// SPDX-License-Identifier: AGPL-3.0-only
// Regenerate the Public Suffix List rules from tldts' compiled trie (ENG-039).
// Usage: node scripts/psl-from-tldts.js apps/desktop/node_modules/tldts crates/voltget-core/data/public_suffix_list.dat
// The trie is [type, {label: child}] with type 0 = no rule, 1 = ICANN, 2 = private,
// `*` a wildcard label, and a separate exceptions trie (`!` rules).
const fs = require('fs');
const path = require('path');
const [pkgArg, out] = process.argv.slice(2);
const pkgDir = path.resolve(pkgArg);
const pkg = JSON.parse(fs.readFileSync(path.join(pkgDir, 'package.json'), 'utf8'));
const { rules, exceptions } = require(path.join(pkgDir, 'dist/cjs/src/data/trie.js'));

function walk(node, labels, prefix, acc) {
  const [type, children] = node;
  if (type !== 0 && labels.length > 0) {
    acc.push({ rule: prefix + labels.slice().reverse().join('.'), type });
  }
  for (const label of Object.keys(children).sort()) {
    walk(children[label], labels.concat([label]), prefix, acc);
  }
}

const acc = [];
walk(rules, [], '', acc);
walk(exceptions, [], '!', acc);
const icann = acc.filter((r) => r.type === 1).map((r) => r.rule).sort();
const priv = acc.filter((r) => r.type === 2).map((r) => r.rule).sort();
const header = [
  '// Public Suffix List rules, vendored for the per-download cookie jar (ENG-039).',
  `// Regenerated from tldts ${pkg.version} (MIT; apps/desktop/node_modules/tldts, pinned by the`,
  '// renderer lockfile), whose data is the Public Suffix List (https://publicsuffix.org/,',
  '// Mozilla Public License 2.0). Update policy: regenerated at each release from the',
  '// tldts version the lockfile pins (scripts/psl-from-tldts.js); never fetched at run time.',
  `// ${icann.length} ICANN rules, ${priv.length} private rules.`,
  '',
  '// ===BEGIN ICANN DOMAINS===',
];
const lines = header.concat(icann, ['// ===END ICANN DOMAINS===', '', '// ===BEGIN PRIVATE DOMAINS==='], priv, ['// ===END PRIVATE DOMAINS===', '']);
fs.writeFileSync(out, lines.join('\n'));
console.log(`tldts ${pkg.version}: ${icann.length} ICANN + ${priv.length} private rules -> ${out}`);
