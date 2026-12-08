/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

import type {UsernameQueryData} from '../generated/graphql';

import {gitHubTokenPersistenceAtom, gitHubTokenStateAtom, gitHubUsernameAtom} from './atoms';
import {DB_NAME} from '../github/databaseInfo';
import {broadcastLogoutMessage} from '../github/logoutBroadcastChannel';
import queryGraphQL from '../github/queryGraphQL';
import {createStore} from 'jotai';

jest.mock('../diffServiceClient', () => ({}));
jest.mock('../github/logoutBroadcastChannel', () => ({
  broadcastLogoutMessage: jest.fn(),
  subscribeToLogout: jest.fn(),
}));
jest.mock('../github/queryGraphQL');

const TOKEN = 'test-token';
const USERNAME = 'test-user';
const mockQueryGraphQL = queryGraphQL as jest.MockedFunction<typeof queryGraphQL>;
const originalIndexedDB = Object.getOwnPropertyDescriptor(globalThis, 'indexedDB');

let store: ReturnType<typeof createStore>;
let deleteRequest: IDBOpenDBRequest;
let deleteDatabase: jest.Mock;
let deletionStarted: Promise<void>;

beforeEach(() => {
  jest.useFakeTimers();
  jest.clearAllMocks();
  mockQueryGraphQL.mockReset();
  localStorage.clear();
  localStorage.setItem('github.token', TOKEN);
  localStorage.setItem('github.hostname', 'github.com');
  localStorage.setItem('reviewstack-color-mode', 'night');
  store = createStore();
  store.set(gitHubTokenStateAtom, {state: 'hasValue', value: TOKEN});
  deleteRequest = {} as IDBOpenDBRequest;
  deletionStarted = new Promise(resolve => {
    deleteDatabase = jest.fn(() => {
      resolve();
      return deleteRequest;
    });
  });
  Object.defineProperty(globalThis, 'indexedDB', {
    configurable: true,
    value: {
      databases: jest.fn().mockResolvedValue([{name: DB_NAME}]),
      deleteDatabase,
    },
  });
});

afterEach(() => {
  localStorage.clear();
  jest.clearAllTimers();
  jest.useRealTimers();
  if (originalIndexedDB == null) {
    Reflect.deleteProperty(globalThis, 'indexedDB');
  } else {
    Object.defineProperty(globalThis, 'indexedDB', originalIndexedDB);
  }
});

function logout(): Promise<string | null> {
  store.set(gitHubTokenPersistenceAtom, null);
  const state = store.get(gitHubTokenStateAtom);
  if (state.state !== 'loading') {
    throw new Error('Expected logout to start clearing local data');
  }
  return state.promise;
}

describe('logout', () => {
  test('deletes IndexedDB and clears all localStorage entries', async () => {
    localStorage.setItem(`username.${TOKEN}`, USERNAME);
    const pendingLogout = logout();
    await deletionStarted;
    expect(broadcastLogoutMessage).toHaveBeenCalledTimes(1);
    expect(deleteDatabase).toHaveBeenCalledWith(DB_NAME);
    deleteRequest.onsuccess?.(new Event('success'));

    await expect(pendingLogout).resolves.toBeNull();
    expect(localStorage.length).toBe(0);
    expect(store.get(gitHubTokenStateAtom)).toEqual({state: 'hasValue', value: null});
  });

  test('reports an IndexedDB deletion error', async () => {
    localStorage.setItem(`username.${TOKEN}`, USERNAME);
    const pendingLogout = logout();
    const rejected = expect(pendingLogout).rejects.toContain('failed to delete db');
    await deletionStarted;
    deleteRequest.onerror?.(new Event('error'));
    await rejected;

    expect(store.get(gitHubTokenStateAtom).state).toBe('hasError');
    // FIXME: Failed IndexedDB deletion leaves the token and username in localStorage.
    expect(localStorage.length).toBe(4);
    expect(localStorage.getItem('github.token')).toBe(TOKEN);
  });

  test('reports an IndexedDB deletion timeout', async () => {
    localStorage.setItem(`username.${TOKEN}`, USERNAME);
    const pendingLogout = logout();
    const rejected = expect(pendingLogout).rejects.toBe('databases not dropped within 10000ms');
    await deletionStarted;
    expect(deleteDatabase).toHaveBeenCalledWith(DB_NAME);
    jest.advanceTimersByTime(10_000);
    await rejected;

    expect(store.get(gitHubTokenStateAtom).state).toBe('hasError');
    // FIXME: A blocked database prevents localStorage from being cleared.
    expect(localStorage.length).toBe(4);
    expect(localStorage.getItem('github.token')).toBe(TOKEN);
  });
});

describe('username', () => {
  test('reuses the username query within the same store', async () => {
    mockQueryGraphQL.mockResolvedValue({viewer: {login: USERNAME}});

    await expect(store.get(gitHubUsernameAtom)).resolves.toBe(USERNAME);
    await expect(store.get(gitHubUsernameAtom)).resolves.toBe(USERNAME);
    expect(mockQueryGraphQL).toHaveBeenCalledTimes(1);
  });

  test('finishes an outstanding username query after logout', async () => {
    let resolveUsername!: (value: UsernameQueryData) => void;
    mockQueryGraphQL.mockReturnValue(
      new Promise<UsernameQueryData>(resolve => {
        resolveUsername = resolve;
      }),
    );
    const pendingUsername = store.get(gitHubUsernameAtom);
    expect(mockQueryGraphQL).toHaveBeenCalledTimes(1);
    const pendingLogout = logout();
    await deletionStarted;
    deleteRequest.onsuccess?.(new Event('success'));
    await pendingLogout;
    expect(localStorage.length).toBe(0);

    resolveUsername({viewer: {login: USERNAME}});
    await pendingUsername;
    expect(store.get(gitHubTokenStateAtom)).toEqual({state: 'hasValue', value: null});
    await expect(store.get(gitHubUsernameAtom)).resolves.toBeNull();
    // FIXME: The late response recreates a localStorage key containing the token.
    expect(localStorage.getItem(`username.${TOKEN}`)).toBe(USERNAME);
    expect(localStorage.length).toBe(1);
  });
});
