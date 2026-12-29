// SPDX-License-Identifier: AGPL-3.0-only
/**
 * A torrent's files as the tree their paths describe: shared by the Add
 * Torrent window and the Progress window's More Details.
 */

/** A folder in the file tree, with what it contains. */
export interface FileNode {
  name: string
  /** Set for a file; folders have children instead. */
  index?: number
  length: number
  children: FileNode[]
}

/**
 * Build the tree a torrent's flat file list describes.
 *
 * The paths are the Core's, which has already refused anything that is not a
 * plain relative path, so splitting on `/` cannot produce a surprise.
 */
export function treeOf(files: readonly { index: number; path: string; length: number }[]): FileNode[] {
  const root: FileNode = { name: '', length: 0, children: [] }
  for (const f of files) {
    const parts = f.path.split('/')
    let at = root
    parts.forEach((part, i) => {
      at.length += f.length
      if (i === parts.length - 1) {
        at.children.push({ name: part, index: f.index, length: f.length, children: [] })
        return
      }
      let next = at.children.find((c) => c.name === part && c.index === undefined)
      if (!next) at.children.push((next = { name: part, length: 0, children: [] }))
      at = next
    })
  }
  return root.children
}

/** Every file index under a node, so a folder ticks and unticks as one. */
export function indicesIn(node: FileNode): number[] {
  return node.index !== undefined ? [node.index] : node.children.flatMap(indicesIn)
}
