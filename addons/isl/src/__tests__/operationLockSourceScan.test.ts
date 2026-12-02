/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

import * as fs from 'node:fs';
import * as path from 'node:path';

/*
 * `runOperation` refuses every operation while the embedding host locks operations. That holds
 * only if it is the one place that sends operations to the server.
 */

const SRC = path.join(__dirname, '..');

function sourceFiles(dir: string): Array<string> {
  const files: Array<string> = [];
  for (const entry of fs.readdirSync(dir, {withFileTypes: true})) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      if (!entry.name.startsWith('__')) {
        files.push(...sourceFiles(full));
      }
    } else if (
      /\.tsx?$/.test(entry.name) &&
      !/\.test\.tsx?$/.test(entry.name) &&
      !/\.d\.ts$/.test(entry.name) &&
      !['testUtils.tsx', 'testQueries.ts', 'TestingMessageBus.ts'].includes(entry.name)
    ) {
      files.push(full);
    }
  }
  return files;
}

it("posts 'runOperation' to the server only from operationsState.ts", () => {
  const posting = sourceFiles(SRC)
    .filter(file => /postMessage\(\{\s*type:\s*'runOperation'/.test(fs.readFileSync(file, 'utf8')))
    .map(file => path.relative(SRC, file).split(path.sep).join('/'));
  expect(posting).toEqual(['operationsState.ts']);
});
