/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

import type { RelayMockPayloadGenerator } from '../index';

export type { DefaultMockResolvers, MockResolver, MockResolverContext, MockResolvers } from '../index';
export const generate: RelayMockPayloadGenerator['generate'];
export const generateWithDefer: RelayMockPayloadGenerator['generateWithDefer'];
