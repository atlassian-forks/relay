/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 *
 * @format
 * @oncall relay
 */

'use strict';

const reactRelay = require('../dist/react-relay');
// Exercise the built CommonJS exports, rather than Jest's source-module mapping.
const runtime = require('../dist/relay-runtime');
const testUtils = require('../dist/relay-test-utils');
const babel = require('@babel/core');
const assert = require('assert');
const fs = require('fs');
const path = require('path');

const sha = process.env.RELEASE_COMMIT_SHA;
assert(sha && /^[0-9a-f]{40}$/.test(sha), 'Expected a full release commit SHA');
const version = `0.0.0-main-${sha.slice(0, 8)}`;
const packages = [
  'relay-runtime',
  'react-relay',
  'relay-test-utils',
  'babel-plugin-relay',
];
for (const name of packages) {
  const root = path.join(__dirname, '../dist', name);
  const manifest = JSON.parse(fs.readFileSync(path.join(root, 'package.json')));
  assert.strictEqual(manifest.name, `@atlassian/${name}`);
  assert.strictEqual(manifest.version, version);
  assert(fs.existsSync(path.join(root, 'index.js')));
  assert(fs.existsSync(path.join(root, 'LICENSE')));
  if (name !== 'babel-plugin-relay') {
    assert.strictEqual(manifest.types, 'index.d.ts');
    assert(fs.existsSync(path.join(root, manifest.types)));
  }
  if (name === 'react-relay' || name === 'relay-test-utils') {
    assert.strictEqual(
      manifest.dependencies['relay-runtime'],
      `npm:@atlassian/relay-runtime@${version}`,
    );
  }
}
assert.strictEqual(reactRelay.fetchQuery, runtime.fetchQuery);
assert.strictEqual(reactRelay.commitMutation, runtime.commitMutation);
assert.strictEqual(typeof testUtils.createMockEnvironment, 'function');
assert.strictEqual(typeof testUtils.MockPayloadGenerator.generate, 'function');
const environment = new runtime.Environment({
  network: runtime.Network.create(() => Promise.resolve({data: {}})),
  store: new runtime.Store(new runtime.RecordSource()),
});
environment.commitUpdate(store => {
  const record = store.create('runtime-release-check', 'User');
  record.setValue('Relay runtime release', 'name');
});
assert.strictEqual(
  environment.getStore().getSource().get('runtime-release-check').name,
  'Relay runtime release',
);
const output = babel.transformSync(
  'const query = graphql`query RuntimeReleaseQuery { viewer { id } }`;',
  {
    babelrc: false,
    configFile: false,
    plugins: [[require('../dist/babel-plugin-relay'), {eagerEsModules: false}]],
  },
);
assert(output.code.includes('RuntimeReleaseQuery.graphql'));
assert(!output.code.includes('graphql`'));
process.stdout.write(
  `Validated four Atlassian Relay runtime packages at ${version}\n`,
);
