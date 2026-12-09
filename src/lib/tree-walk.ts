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
