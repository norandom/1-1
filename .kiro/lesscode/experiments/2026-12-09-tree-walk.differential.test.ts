// Differential check of the experiment record 2026-12-09-tree-walk (skill
// lesscode-discovery). It is not part of the suite: copy it to
// src/lib/__tests__/ and run `npx vitest run tree-walk.differential`, then
// remove the copy again. The functions marked OLD are the code of e60f056,
// copied verbatim; the tree is random, so copies and shared functions must
// agree on every one of them.
import { expect, it } from 'vitest';
import { descendantConnectionIds } from '../tree-a11y';
import {
  folderChain,
  folderSubtree,
  libraryName,
  nodeName,
  treeHasNode,
  walkTree,
} from '../tree-walk';
import type { LibraryTree, NodeId } from '../../types';

// OLD W1: stores/libraryStore.ts:88-101.
function flattenTree(tree: LibraryTree): NodeId[] {
  const out: NodeId[] = [];
  const walkFolder = (folderId: string): void => {
    out.push({ kind: 'folder', id: folderId });
    for (const f of tree.folders) if (f.parentId === folderId) walkFolder(f.id);
    for (const c of tree.connections) if (c.folderId === folderId) out.push({ kind: 'connection', id: c.id });
  };
  for (const l of tree.libraries) {
    out.push({ kind: 'library', id: l.id });
    for (const f of tree.folders) if (f.libraryId === l.id && f.parentId === null) walkFolder(f.id);
    for (const c of tree.connections) if (c.libraryId === l.id && c.folderId === null) out.push({ kind: 'connection', id: c.id });
  }
  return out;
}

// OLD W3: lib/tree-a11y.ts:88-103 (W2 and W4 of the record are the same walk).
function visibleOrder(tree: LibraryTree, expanded: Record<string, boolean>): NodeId[] {
  const out: NodeId[] = [];
  const walkFolder = (folderId: string): void => {
    out.push({ kind: 'folder', id: folderId });
    if (!expanded[folderId]) return;
    for (const f of tree.folders) if (f.parentId === folderId) walkFolder(f.id);
    for (const c of tree.connections) if (c.folderId === folderId) out.push({ kind: 'connection', id: c.id });
  };
  for (const l of tree.libraries) {
    out.push({ kind: 'library', id: l.id });
    if (!expanded[l.id]) continue;
    for (const f of tree.folders) if (f.libraryId === l.id && f.parentId === null) walkFolder(f.id);
    for (const c of tree.connections) if (c.libraryId === l.id && c.folderId === null) out.push({ kind: 'connection', id: c.id });
  }
  return out;
}

// OLD S3: lib/tree-move.ts:115-128 (S4 of the record is the same closure).
function folderSubtreeOld(tree: LibraryTree, folderId: string): Set<string> {
  const ids = new Set<string>([folderId]);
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

// OLD S2: lib/tree-confirm.ts:25-39.
function subtreeFolderIdsOld(tree: LibraryTree, rootId: string): string[] {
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
  // Tree order (folders array order), root first.
  return tree.folders.filter((f) => ids.has(f.id)).map((f) => f.id);
}

// OLD S1: lib/tree-a11y.ts:38-62.
function descendantConnectionIdsOld(tree: LibraryTree, containerId: string): string[] {
  const isLibrary = tree.libraries.some((l) => l.id === containerId);
  const folderIds = new Set<string>();
  if (isLibrary) {
    // A library's folders all carry its libraryId (moves keep them in sync).
    for (const f of tree.folders) if (f.libraryId === containerId) folderIds.add(f.id);
  } else {
    folderIds.add(containerId);
    let grew = true;
    while (grew) {
      grew = false;
      for (const f of tree.folders) {
        if (f.parentId !== null && folderIds.has(f.parentId) && !folderIds.has(f.id)) {
          folderIds.add(f.id);
          grew = true;
        }
      }
    }
  }
  return tree.connections
    .filter((c) =>
      c.folderId !== null ? folderIds.has(c.folderId) : isLibrary && c.libraryId === containerId
    )
    .map((c) => c.id);
}

// NEW S2: the body of subtreeFolderIds after the trial (private in tree-confirm.ts).
const subtreeFolderIdsNew = (tree: LibraryTree, rootId: string): string[] => {
  const ids = folderSubtree(tree, rootId);
  return tree.folders.filter((f) => ids.has(f.id)).map((f) => f.id);
};

// OLD N1 to N3: lib/tree-a11y.ts:115-119, lib/dashboard-view.ts:75-79,
// components/layout/ConnectionTree.tsx:410-414 (the same five lines three times).
function nodeNameOld(tree: LibraryTree, node: NodeId): string {
  if (node.kind === 'library') return tree.libraries.find((l) => l.id === node.id)?.name ?? node.id;
  if (node.kind === 'folder') return tree.folders.find((f) => f.id === node.id)?.name ?? node.id;
  return tree.connections.find((c) => c.id === node.id)?.name ?? node.id;
}

// OLD E2: lib/dashboard-view.ts:69-73 (E1 of the record is the same).
function nodeExistsOld(tree: LibraryTree, node: NodeId): boolean {
  if (node.kind === 'library') return tree.libraries.some((l) => l.id === node.id);
  if (node.kind === 'folder') return tree.folders.some((f) => f.id === node.id);
  return tree.connections.some((c) => c.id === node.id);
}

// OLD P1: lib/tree-move.ts:134-139 (P2 of the record is the same), with `tree` as a parameter.
const libraryNameOld = (tree: LibraryTree, id: string): string =>
  tree.libraries.find((l) => l.id === id)?.name ?? id;
const folderChainOld = (tree: LibraryTree, folderId: string): string[] => {
  const folder = tree.folders.find((f) => f.id === folderId);
  if (!folder) return [];
  return [...(folder.parentId ? folderChainOld(tree, folder.parentId) : []), folder.name];
};

it('the shared walk and subtree agree with the four walks and four closures of e60f056', () => {
  let trees = 0;
  let comparisons = 0;
  const mismatches: string[] = [];
  const same = (what: string, seed: number, a: unknown, b: unknown): void => {
    comparisons++;
    if (JSON.stringify(a) !== JSON.stringify(b)) mismatches.push(`${what} (seed ${seed})`);
  };
  const sorted = (ids: Set<string>): string[] => [...ids].sort();

  for (let seed = 1; seed <= 3000; seed++) {
    const r = rng(seed);
    const cyclic = seed % 10 === 0;
    const tree = randomTree(r, cyclic);
    trees++;
    const folders = tree.folders.map((f) => f.id);
    const libraries = tree.libraries.map((l) => l.id);

    if (!cyclic) {
      same('walk without expansion', seed, walkTree(tree), flattenTree(tree));
      const expanded: Record<string, boolean> = {};
      for (const container of [...libraries, ...folders]) {
        const roll = r();
        if (roll < 0.4) expanded[container] = true;
        else if (roll < 0.8) expanded[container] = false;
      }
      same('walk with expansion', seed, walkTree(tree, (id) => Boolean(expanded[id])), visibleOrder(tree, expanded));
    }
    for (const id of [...folders, 'nope']) {
      same('subtree as a set', seed, sorted(folderSubtree(tree, id)), sorted(folderSubtreeOld(tree, id)));
      same('subtree in array order', seed, subtreeFolderIdsNew(tree, id), subtreeFolderIdsOld(tree, id));
    }
    for (const id of [...libraries, ...folders, 'nope']) {
      same('descendant connections', seed, descendantConnectionIds(tree, id), descendantConnectionIdsOld(tree, id));
    }
    const members: NodeId[] = [
      ...libraries.map((id) => ({ kind: 'library' as const, id })),
      ...folders.map((id) => ({ kind: 'folder' as const, id })),
      ...tree.connections.map((c) => ({ kind: 'connection' as const, id: c.id })),
      { kind: 'folder', id: 'nope' },
    ];
    for (const member of members) {
      same('node name', seed, nodeName(tree, member), nodeNameOld(tree, member));
      same('node exists', seed, treeHasNode(tree, member), nodeExistsOld(tree, member));
    }
    for (const id of [...libraries, 'nope']) {
      same('library name', seed, libraryName(tree, id), libraryNameOld(tree, id));
    }
    if (!cyclic) {
      for (const id of [...folders, 'nope']) {
        same('folder chain', seed, folderChain(tree, id), folderChainOld(tree, id));
      }
    }
  }

  console.info(`differential check: ${trees} trees, ${comparisons} comparisons, ${mismatches.length} mismatches`);
  expect(mismatches).toEqual([]);
});

function rng(seed: number): () => number {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = a;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

/**
 * A random tree. It may be inconsistent on purpose: parents that do not
 * exist, a folder in another library than its parent, a connection filed
 * under a folder of another library. With `cyclic` some parent ids point to
 * folders that do not exist yet, which gives cycles now and then.
 */
function randomTree(r: () => number, cyclic: boolean): LibraryTree {
  const pick = <T>(xs: T[]): T => xs[Math.floor(r() * xs.length)];
  const libraries = Array.from({ length: Math.floor(r() * 6) }, (_, i) => ({
    id: `l${i}`,
    name: `L${i}`,
    createdAt: '',
    updatedAt: '',
  }));
  const libraryIds = [...libraries.map((l) => l.id), 'missing-library'];
  const folders: LibraryTree['folders'] = [];
  const count = Math.floor(r() * 20);
  for (let i = 0; i < count; i++) {
    const ahead = cyclic && r() < 0.08;
    const parent = ahead ? `f${Math.floor(r() * (count + 3))}` : folders.length && r() < 0.6 ? pick(folders).id : null;
    folders.push({ id: `f${i}`, libraryId: pick(libraryIds), parentId: parent, name: `F${i}` });
  }
  const folderIds = [...folders.map((f) => f.id), 'missing-folder'];
  const connections = Array.from({ length: Math.floor(r() * 40) }, (_, i) => {
    const inFolder = r() < 0.5;
    return {
      id: `c${i}`,
      name: `C${i}`,
      host: 'h',
      libraryId: pick(libraryIds),
      folderId: inFolder ? pick(folderIds) : null,
    };
  });
  return { libraries, folders, connections };
}
