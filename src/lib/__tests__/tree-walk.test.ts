import { describe, expect, it } from 'vitest';
import {
  folderChain,
  folderSubtree,
  libraryName,
  nodeName,
  treeHasNode,
  walkTree,
} from '../tree-walk';
import type { LibraryTree, NodeId } from '../../types';

// lib → vms; lib → work → deep; team without folders; connections at each level.
const TREE: LibraryTree = {
  libraries: [
    { id: 'lib', name: 'Personal', createdAt: '', updatedAt: '' },
    { id: 'team', name: 'Team', createdAt: '', updatedAt: '' },
  ],
  folders: [
    { id: 'vms', libraryId: 'lib', parentId: null, name: 'VMs' },
    { id: 'work', libraryId: 'lib', parentId: null, name: 'Work' },
    { id: 'deep', libraryId: 'lib', parentId: 'work', name: 'Deep' },
  ],
  connections: [
    { id: 'c-root', name: 'Root', host: 'h', libraryId: 'lib', folderId: null },
    { id: 'c-work', name: 'Work', host: 'h', libraryId: 'lib', folderId: 'work' },
    { id: 'c-deep', name: 'Deep', host: 'h', libraryId: 'lib', folderId: 'deep' },
    { id: 'c-vms', name: 'VM', host: 'h', libraryId: 'lib', folderId: 'vms' },
    { id: 'c-team', name: 'Team', host: 'h', libraryId: 'team', folderId: null },
  ],
};
const ids = (order: NodeId[]): string[] => order.map((n) => `${n.kind}:${n.id}`);
const node = (kind: NodeId['kind'], id: string): NodeId => ({ kind, id });

describe('node lookups', () => {
  it('names a node, and an unknown node by its id', () => {
    expect(nodeName(TREE, node('library', 'lib'))).toBe('Personal');
    expect(nodeName(TREE, node('folder', 'deep'))).toBe('Deep');
    expect(nodeName(TREE, node('connection', 'c-vms'))).toBe('VM');
    expect(nodeName(TREE, node('folder', 'nope'))).toBe('nope');
    expect(libraryName(TREE, 'team')).toBe('Team');
    expect(libraryName(TREE, 'nope')).toBe('nope');
  });

  it('chains the folders from the top down, and nothing for an unknown folder', () => {
    expect(folderChain(TREE, 'deep')).toEqual(['Work', 'Deep']);
    expect(folderChain(TREE, 'nope')).toEqual([]);
  });

  it('knows whether the tree has a node', () => {
    expect(treeHasNode(TREE, node('library', 'team'))).toBe(true);
    expect(treeHasNode(TREE, node('connection', 'c-team'))).toBe(true);
    expect(treeHasNode(TREE, node('folder', 'nope'))).toBe(false);
  });
});

describe('walkTree', () => {
  it('lists every node once, a parent before its children, folders before connections', () => {
    expect(ids(walkTree(TREE))).toEqual([
      'library:lib',
      'folder:vms',
      'connection:c-vms',
      'folder:work',
      'folder:deep',
      'connection:c-deep',
      'connection:c-work',
      'connection:c-root',
      'library:team',
      'connection:c-team',
    ]);
  });

  it('lists a closed folder without its folders and connections', () => {
    expect(ids(walkTree(TREE, (id) => id !== 'work'))).toEqual([
      'library:lib',
      'folder:vms',
      'connection:c-vms',
      'folder:work',
      'connection:c-root',
      'library:team',
      'connection:c-team',
    ]);
  });

  it('lists a closed library alone', () => {
    expect(ids(walkTree(TREE, (id) => id !== 'lib'))).toEqual([
      'library:lib',
      'library:team',
      'connection:c-team',
    ]);
  });

  it('keeps the order and the closure rule on random consistent trees', () => {
    for (let seed = 1; seed <= 200; seed++) {
      const r = rng(seed);
      const tree = randomTree(r);
      const listed = ids(walkTree(tree));
      const every = [
        ...tree.libraries.map((l) => `library:${l.id}`),
        ...tree.folders.map((f) => `folder:${f.id}`),
        ...tree.connections.map((c) => `connection:${c.id}`),
      ];
      expect(listed.sort(), `seed ${seed}: every node once`).toEqual(every.sort());

      const position = new Map(ids(walkTree(tree)).map((id, i) => [id, i]));
      const parentOf = (node: NodeId): string | null => {
        if (node.kind === 'library') return null;
        if (node.kind === 'folder') {
          const parent = tree.folders.find((f) => f.id === node.id)?.parentId;
          return parent ? `folder:${parent}` : null;
        }
        const folder = tree.connections.find((c) => c.id === node.id)?.folderId;
        return folder ? `folder:${folder}` : null;
      };
      const closed = new Set<string>();
      for (const container of [...tree.libraries, ...tree.folders]) if (r() < 0.3) closed.add(container.id);
      const open = ids(walkTree(tree, (id) => !closed.has(id)));
      for (const node of walkTree(tree)) {
        const parent = parentOf(node);
        if (parent) expect(position.get(parent), `seed ${seed}: parent first`).toBeLessThan(position.get(ids([node])[0])!);
        if (parent && closed.has(parent.split(':')[1])) expect(open, `seed ${seed}: under a closed container`).not.toContain(ids([node])[0]);
      }
    }
  });
});

describe('folderSubtree', () => {
  it('holds the folder and every folder below it', () => {
    expect([...folderSubtree(TREE, 'work')].sort()).toEqual(['deep', 'work']);
    expect([...folderSubtree(TREE, 'vms')]).toEqual(['vms']);
  });

  it('holds an unknown folder alone', () => {
    expect([...folderSubtree(TREE, 'nope')]).toEqual(['nope']);
  });

  it('ends on a cycle', () => {
    const cyclic: LibraryTree = {
      ...TREE,
      folders: [
        { id: 'a', libraryId: 'lib', parentId: 'b', name: 'A' },
        { id: 'b', libraryId: 'lib', parentId: 'a', name: 'B' },
        { id: 'c', libraryId: 'lib', parentId: 'b', name: 'C' },
      ],
    };
    expect([...folderSubtree(cyclic, 'a')].sort()).toEqual(['a', 'b', 'c']);
  });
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

/** A consistent tree: every parent exists and lies in the node's library. */
function randomTree(r: () => number): LibraryTree {
  const pick = <T>(xs: T[]): T => xs[Math.floor(r() * xs.length)];
  const libraries = Array.from({ length: 1 + Math.floor(r() * 5) }, (_, i) => ({
    id: `l${i}`,
    name: `L${i}`,
    createdAt: '',
    updatedAt: '',
  }));
  const folders: LibraryTree['folders'] = [];
  for (let i = 0; i < Math.floor(r() * 18); i++) {
    const parent = folders.length && r() < 0.6 ? pick(folders) : null;
    folders.push({
      id: `f${i}`,
      libraryId: parent ? parent.libraryId : pick(libraries).id,
      parentId: parent ? parent.id : null,
      name: `F${i}`,
    });
  }
  const connections = Array.from({ length: Math.floor(r() * 30) }, (_, i) => {
    const inFolder = folders.length && r() < 0.6;
    const folder = inFolder ? pick(folders) : null;
    return {
      id: `c${i}`,
      name: `C${i}`,
      host: 'h',
      libraryId: folder ? folder.libraryId : pick(libraries).id,
      folderId: folder ? folder.id : null,
    };
  });
  return { libraries, folders, connections };
}
