import type { LibraryTree, NodeId } from '../types';

// The one walk of the connection tree: the sidebar, the keyboard, the
// accessibility nodes and the filter all list the tree through it.

/**
 * Depth-first order: a parent before its children, folders before connections.
 * A container that `isOpen` refuses is listed without its children; without
 * `isOpen` every node is listed.
 */
export function walkTree(tree: LibraryTree, isOpen: (id: string) => boolean = () => true): NodeId[] {
  const out: NodeId[] = [];
  const walkFolder = (folderId: string): void => {
    out.push({ kind: 'folder', id: folderId });
    if (!isOpen(folderId)) return;
    for (const f of tree.folders) if (f.parentId === folderId) walkFolder(f.id);
    for (const c of tree.connections) if (c.folderId === folderId) out.push({ kind: 'connection', id: c.id });
  };
  for (const l of tree.libraries) {
    out.push({ kind: 'library', id: l.id });
    if (!isOpen(l.id)) continue;
    for (const f of tree.folders) if (f.libraryId === l.id && f.parentId === null) walkFolder(f.id);
    for (const c of tree.connections) if (c.libraryId === l.id && c.folderId === null) out.push({ kind: 'connection', id: c.id });
  }
  return out;
}

/** The folder and every folder below it, at any depth. Ends on a cycle. */
export function folderSubtree(tree: LibraryTree, rootId: string): Set<string> {
  const ids = new Set<string>([rootId]);
  let grew = true;
  while (grew) {
    grew = false;
    for (const f of tree.folders) {
      if (f.parentId !== null && ids.has(f.parentId) && !ids.has(f.id)) {
        ids.add(f.id);
        grew = true;
      }
    }
  }
  return ids;
}

/** The node's name, or its id when the tree does not have it. */
export function nodeName(tree: LibraryTree, node: NodeId): string {
  if (node.kind === 'library') return tree.libraries.find((l) => l.id === node.id)?.name ?? node.id;
  if (node.kind === 'folder') return tree.folders.find((f) => f.id === node.id)?.name ?? node.id;
  return tree.connections.find((c) => c.id === node.id)?.name ?? node.id;
}

/** True when the tree has the node. */
export function treeHasNode(tree: LibraryTree, node: NodeId): boolean {
  if (node.kind === 'library') return tree.libraries.some((l) => l.id === node.id);
  if (node.kind === 'folder') return tree.folders.some((f) => f.id === node.id);
  return tree.connections.some((c) => c.id === node.id);
}

/** The library's name, or its id when the tree does not have it. */
export function libraryName(tree: LibraryTree, id: string): string {
  return tree.libraries.find((l) => l.id === id)?.name ?? id;
}

/** The names of the folders from the top down to this one; empty for an unknown folder. */
export function folderChain(tree: LibraryTree, folderId: string): string[] {
  const folder = tree.folders.find((f) => f.id === folderId);
  if (!folder) return [];
  return [...(folder.parentId ? folderChain(tree, folder.parentId) : []), folder.name];
}
