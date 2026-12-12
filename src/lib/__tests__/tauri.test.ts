import { DEFAULT_HOST_PROFILE } from '../host-profile';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import type { CascadedIds, ConnectionSummary, DeletionReport, Folder, Library, LibraryTree, ServerIdentityReview } from '../../types';

import * as tauri from '../tauri';
import {
  connect,
  reviewServerIdentity,
  confirmServerIdentity,
  cancelServerIdentity,
  createFolder,
  createConnection,
  updateConnection,
  frameConsumed,
  createLibrary,
  deleteConnection,
  deleteFolder,
  deleteLibrary,
  duplicateConnection,
  getLibraryStatus,
  hasSavedPassword,
  importRdpFile,
  importSshConfig,
  listDescendants,
  listTree,
  moveNode,
  reloadLibraryStore,
  renameFolder,
  renameLibrary,
} from '../tauri';

const tauriSources = import.meta.glob('../tauri.ts', {
  query: '?raw',
  import: 'default',
  eager: true,
}) as Record<string, string>;

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));

const invokeMock = vi.mocked(invoke);

beforeEach(() => {
  invokeMock.mockReset();
});

it('reviews only a saved ID and submits only the native selection to confirm or cancel', async () => {
  const review: ServerIdentityReview = {
    selection: 'opaque',
    endpoint: '[::1]:3390',
    kind: 'tls-spki',
    keyBits: null,
    previousFingerprint: null,
    observedFingerprint: 'AA',
  };
  invokeMock.mockResolvedValueOnce(review);
  expect(await reviewServerIdentity('profile')).toEqual(review);
  await confirmServerIdentity(review.selection);
  await cancelServerIdentity(review.selection);
  expect(invokeMock.mock.calls).toEqual([
    ['review_server_identity', { id: 'profile' }],
    ['confirm_server_identity', { selection: 'opaque' }],
    ['cancel_server_identity', { selection: 'opaque' }],
  ]);
});

it('connect passes optional initial physical dimensions without altering legacy callers', async () => {
  const channel = {} as Parameters<typeof connect>[1];
  const initialSize = { width: 1500, height: 900 };
  await connect('host', channel, initialSize);
  expect(invokeMock).toHaveBeenLastCalledWith('connect', { connectionId: 'host', frameChannel: channel, initialSize });
  await connect('host', channel);
  expect(invokeMock).toHaveBeenLastCalledWith('connect', { connectionId: 'host', frameChannel: channel });
});

it.each([false, true])('connection writes preserve fontSmoothing=%s', async (fontSmoothing) => {
  const config = {
    name: 'Font test', host: 'font-test.invalid', port: 3389, username: 'user',
    domain: '', colorAccent: null, tags: [], displayWidth: null, displayHeight: null,
    fontSmoothing,
  };
  invokeMock.mockResolvedValue({ ...config, id: 'font-id' });
  await createConnection(config);
  expect(invokeMock).toHaveBeenLastCalledWith('create_connection', { config });
  await updateConnection('font-id', config);
  expect(invokeMock).toHaveBeenLastCalledWith('update_connection', { id: 'font-id', config });
});

it('frameConsumed scopes consumption and recovery to session and exact receipt', async () => {
  const receipt = { generation: 'generation-a', sequence: 7 };
  await frameConsumed('session-a', receipt);
  expect(invokeMock).toHaveBeenLastCalledWith('frame_consumed', { sessionId: 'session-a', receipt, refresh: false });
  await frameConsumed('session-a', receipt, true);
  expect(invokeMock).toHaveBeenLastCalledWith('frame_consumed', { sessionId: 'session-a', receipt, refresh: true });
});

describe('library wrappers (task 6.4, Req 10.1/10.2/10.3/10.5)', () => {
  it('createLibrary marshals the name and returns the camelCase library', async () => {
    const library: Library = {
      id: '6f1c2f76-79cf-4c85-9454-44b16a00cd64',
      name: 'Work',
      createdAt: '2026-11-14T10:00:00Z',
      updatedAt: '2026-11-14T10:00:00Z',
    };
    invokeMock.mockResolvedValueOnce(library);

    await expect(createLibrary('Work')).resolves.toEqual(library);
    expect(invokeMock).toHaveBeenCalledExactlyOnceWith('create_library', { name: 'Work' });
  });

  it('renameLibrary marshals id and name', async () => {
    invokeMock.mockResolvedValueOnce(null);
    await renameLibrary('lib-1', 'Personal');
    expect(invokeMock).toHaveBeenCalledExactlyOnceWith('rename_library', {
      id: 'lib-1',
      name: 'Personal',
    });
  });

  it('createFolder marshals camelCase libraryId and parentId (null at library root)', async () => {
    const folder: Folder = {
      id: 'folder-1',
      libraryId: 'lib-1',
      parentId: null,
      name: 'Prod',
    };
    invokeMock.mockResolvedValueOnce(folder);

    await expect(createFolder('lib-1', null, 'Prod')).resolves.toEqual(folder);
    expect(invokeMock).toHaveBeenCalledWith('create_folder', {
      libraryId: 'lib-1',
      parentId: null,
      name: 'Prod',
    });
  });

  it('createFolder passes a nested parentId through', async () => {
    invokeMock.mockResolvedValueOnce(null);
    await createFolder('lib-1', 'folder-1', 'Europe');
    expect(invokeMock).toHaveBeenCalledWith('create_folder', {
      libraryId: 'lib-1',
      parentId: 'folder-1',
      name: 'Europe',
    });
  });

  it('renameFolder marshals id and name', async () => {
    invokeMock.mockResolvedValueOnce(null);
    await renameFolder('folder-1', 'EMEA');
    expect(invokeMock).toHaveBeenCalledExactlyOnceWith('rename_folder', {
      id: 'folder-1',
      name: 'EMEA',
    });
  });

  it('listTree invokes the read model without arguments', async () => {
    const tree: LibraryTree = {
      libraries: [],
      folders: [],
      connections: [],
    };
    invokeMock.mockResolvedValueOnce(tree);
    await expect(listTree()).resolves.toEqual(tree);
    expect(invokeMock).toHaveBeenCalledExactlyOnceWith('list_tree');
  });

  it('listDescendants marshals the node kind and id', async () => {
    const summaries: ConnectionSummary[] = [
      {
        id: 'conn-1',
        name: 'web-1',
        host: 'web-1.invalid',
        libraryId: 'lib-1',
        folderId: 'folder-1',
      },
    ];
    invokeMock.mockResolvedValueOnce(summaries);
    await expect(listDescendants('folder', 'folder-1')).resolves.toEqual(summaries);
    expect(invokeMock).toHaveBeenCalledExactlyOnceWith('list_descendants', {
      kind: 'folder',
      id: 'folder-1',
    });
  });

  it('getLibraryStatus and reloadLibraryStore hit their commands', async () => {
    invokeMock.mockResolvedValueOnce({ status: 'ready' });
    await expect(getLibraryStatus()).resolves.toEqual({ status: 'ready' });
    expect(invokeMock).toHaveBeenCalledExactlyOnceWith('get_library_status');

    invokeMock.mockReset();
    invokeMock.mockResolvedValueOnce({ status: 'writeBlocked', reason: 'r', instructions: 'i' });
    await expect(reloadLibraryStore()).resolves.toEqual({
      status: 'writeBlocked',
      reason: 'r',
      instructions: 'i',
    });
    expect(invokeMock).toHaveBeenCalledExactlyOnceWith('reload_library_store');
  });

  it('CRUD wrappers reject instead of swallowing command errors', async () => {
    invokeMock.mockRejectedValueOnce(new Error('store is write-blocked'));
    await expect(createLibrary('Work')).rejects.toThrow('store is write-blocked');
  });
});

describe('deleteFolder wrapper (task 7.2, Req 10.16/10.18)', () => {
  it('deleteFolder marshals the id and returns the exact cascaded counts/IDs', async () => {
    const cascaded: CascadedIds = {
      deletedFolderIds: ['folder-1', 'folder-1a', 'folder-1a1'],
      deletedConnectionIds: [],
      movedConnectionIds: ['conn-1', 'conn-2'],
    };
    invokeMock.mockResolvedValueOnce(cascaded);

    await expect(deleteFolder('folder-1')).resolves.toEqual(cascaded);
    expect(invokeMock).toHaveBeenCalledExactlyOnceWith('delete_folder', { id: 'folder-1' });
  });

  it('deleteFolder rejects instead of swallowing command errors', async () => {
    invokeMock.mockRejectedValueOnce(new Error('unknown tree node'));
    await expect(deleteFolder('folder-404')).rejects.toThrow('unknown tree node');
  });
});

describe('deletion wrappers (task 7.3, Req 1.5/10.17/10.18)', () => {
  const report: DeletionReport = {
    deleted: true,
    cascaded: {
      deletedFolderIds: ['folder-1'],
      deletedConnectionIds: ['conn-1', 'conn-2'],
      movedConnectionIds: [],
    },
    stoppedSessionIds: ['ses-1', 'ses-2'],
    orphanedCredentialIds: ['conn-2'],
  };

  it('deleteConnection returns the coordination report incl. stopped sessions', async () => {
    invokeMock.mockResolvedValueOnce(report);

    await expect(deleteConnection('conn-1')).resolves.toEqual(report);
    expect(invokeMock).toHaveBeenCalledExactlyOnceWith('delete_connection', { id: 'conn-1' });
  });

  it('deleteLibrary marshals the id and returns the cascaded report', async () => {
    invokeMock.mockResolvedValueOnce(report);

    await expect(deleteLibrary('lib-1')).resolves.toEqual(report);
    expect(invokeMock).toHaveBeenCalledExactlyOnceWith('delete_library', { id: 'lib-1' });
  });

  it('deletion wrappers surface stop/persist failures instead of swallowing them', async () => {
    invokeMock.mockRejectedValueOnce(
      new Error('deletion aborted: session(s) [ses-1] did not stop within five seconds')
    );
    await expect(deleteConnection('conn-stuck')).rejects.toThrow('did not stop within five seconds');

    invokeMock.mockRejectedValueOnce(
      new Error('library operation failed to persist; sessions were stopped (2)')
    );
    await expect(deleteLibrary('lib-1')).rejects.toThrow('sessions were stopped');
  });
});

describe('move wrapper (task 6.5, Req 10.8/10.15)', () => {
  it('moveNode marshals the node and target kind/id pairs', async () => {
    invokeMock.mockResolvedValueOnce(undefined);
    await expect(moveNode('folder', 'folder-1', 'library', 'lib-2')).resolves.toBeUndefined();
    expect(invokeMock).toHaveBeenCalledExactlyOnceWith('move_node', {
      kind: 'folder',
      id: 'folder-1',
      targetKind: 'library',
      targetId: 'lib-2',
    });
  });

  it('moveNode marshals cross-library connection moves', async () => {
    invokeMock.mockResolvedValueOnce(null);
    await moveNode('connection', 'conn-1', 'folder', 'folder-9');
    expect(invokeMock).toHaveBeenCalledExactlyOnceWith('move_node', {
      kind: 'connection',
      id: 'conn-1',
      targetKind: 'folder',
      targetId: 'folder-9',
    });
  });

  it('moveNode rejects instead of swallowing command errors (Req 10.15)', async () => {
    invokeMock.mockRejectedValueOnce(
      new Error('library operation rejected: folder parent chain is cyclic at folder-1')
    );
    await expect(moveNode('folder', 'folder-1', 'folder', 'folder-3')).rejects.toThrow(
      'folder parent chain is cyclic at folder-1'
    );
  });
});

describe('connection wrappers (task 6.6, Req 1.1-1.5/10.19)', () => {
  it('duplicateConnection marshals the id and returns the copy', async () => {
    const copy = { id: 'dup-1', name: 'Web copy', hostProfile: DEFAULT_HOST_PROFILE };
    invokeMock.mockResolvedValueOnce(copy);

    await expect(duplicateConnection('conn-1')).resolves.toEqual(copy);
    expect(invokeMock).toHaveBeenCalledExactlyOnceWith('duplicate_connection', { id: 'conn-1' });
  });

  it('duplicateConnection rejects instead of swallowing command errors', async () => {
    invokeMock.mockRejectedValueOnce(new Error('store is write-blocked'));
    await expect(duplicateConnection('conn-1')).rejects.toThrow('store is write-blocked');
  });

  it('importRdpFile marshals the path and the optional destination', async () => {
    const imported = { id: 'imp-1', name: 'host.invalid (imported)', hostProfile: DEFAULT_HOST_PROFILE };
    invokeMock.mockResolvedValueOnce(imported);

    await expect(
      importRdpFile('C:/tmp/host.rdp', 'lib-1', 'folder-1')
    ).resolves.toEqual(imported);
    expect(invokeMock).toHaveBeenCalledExactlyOnceWith('import_rdp_file', {
      path: 'C:/tmp/host.rdp',
      libraryId: 'lib-1',
      folderId: 'folder-1',
    });
  });

  it('importRdpFile defaults the destination when none is given', async () => {
    invokeMock.mockResolvedValueOnce({ id: 'imported' });
    await importRdpFile('C:/tmp/host.rdp');
    expect(invokeMock).toHaveBeenCalledExactlyOnceWith('import_rdp_file', {
      path: 'C:/tmp/host.rdp',
      libraryId: null,
      folderId: null,
    });
  });

  it('importSshConfig marshals the optional destination', async () => {
    invokeMock.mockResolvedValueOnce(3);
    await expect(importSshConfig('lib-1', null)).resolves.toBe(3);
    expect(invokeMock).toHaveBeenCalledExactlyOnceWith('import_ssh_config', {
      libraryId: 'lib-1',
      folderId: null,
    });
  });
});

function invokedCommands(code: string): string[] {
  const matches = code.matchAll(/\binvoke(?:\s*<[^()]*>)?\s*\(\s*(['"`])([^'"`]+)\1/g);
  return Array.from(matches, (m) => m[2]);
}

function invokeCallCount(code: string): number {
  return Array.from(code.matchAll(/\binvoke\s*[<(]/g)).length;
}

describe('password access boundary (security-hardening task 5.1, Req 3.5)', () => {
  it('keeps hasSavedPassword invoking only has_saved_password', async () => {
    invokeMock.mockResolvedValueOnce(true);
    await expect(hasSavedPassword('conn-1')).resolves.toBe(true);
    expect(invokeMock).toHaveBeenCalledExactlyOnceWith('has_saved_password', { id: 'conn-1' });

    invokeMock.mockReset();
    invokeMock.mockResolvedValueOnce(false);
    await expect(hasSavedPassword('conn-2')).resolves.toBe(false);
    expect(invokeMock).toHaveBeenCalledExactlyOnceWith('has_saved_password', { id: 'conn-2' });
  });

  it('exposes no wrapper in tauri.ts that invokes a password command other than has_saved_password', () => {
    const source = tauriSources['../tauri.ts'];
    expect(source).toBeTruthy();

    const commands = invokedCommands(source);
    expect(commands.length).toBeGreaterThan(0);
    expect(commands.length).toBe(invokeCallCount(source));

    const passwordCommands = commands.filter((cmd) => /password/i.test(cmd));
    expect(passwordCommands).toEqual(['has_saved_password']);

    const exportedPasswordWrappers = Object.keys(tauri).filter((name) => /password/i.test(name));
    expect(exportedPasswordWrappers).toEqual(['hasSavedPassword']);
  });

  it('would catch a wrapper that invokes a password-returning command', () => {
    const sample = `
      export async function getConnectionPassword(id: string): Promise<string | null> {
        return await invoke<string>('get_connection_password', { id });
      }
    `;
    expect(invokedCommands(sample)).toEqual(['get_connection_password']);
    expect(invokeCallCount('invoke(dynamicName)')).toBe(1);
    expect(invokedCommands('invoke(dynamicName)')).toEqual([]);
    expect(invokeCallCount("invoke<import('../types').Secret>('get_connection_password')")).toBe(1);
  });
});
