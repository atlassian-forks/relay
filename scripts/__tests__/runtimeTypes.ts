/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

import type {
  EntryPoint,
  EntryPointComponent,
  PreloadedQuery,
} from 'react-relay';
import type {KeyType} from 'react-relay/relay-hooks/helpers';
import type {MatchContainerProps} from 'react-relay/relay-hooks/MatchContainer';
import type {RefetchFnDynamic} from 'react-relay/relay-hooks/useRefetchableFragmentNode';
import {RecordSource} from 'relay-runtime';
import type {
  IEnvironment,
  OperationDescriptor,
  RecordProxy,
} from 'relay-runtime';
import type {
  Primitive,
  Record as StoreRecord,
} from 'relay-runtime/lib/store/RelayStoreTypes';
import type {GraphQLResponse} from 'relay-runtime/lib/network/RelayNetworkTypes';
import {createMockEnvironment, MockPayloadGenerator} from 'relay-test-utils';
import type {
  MockEnvironment,
  MockResolvers,
  OperationMockResolver,
} from 'relay-test-utils';
import type {MockResolvers as DeepMockResolvers} from 'relay-test-utils/lib/RelayMockPayloadGenerator';

export const scalarRecord: StoreRecord = {
  __id: 'user:1',
  name: 'Ada',
  count: 1,
};
export const stringRecord: StoreRecord<string> = {name: 'Ada'};
// @ts-expect-error A typed record must retain its value type.
export const invalidRecord: StoreRecord<string> = {count: 1};
const source = new RecordSource();
const stored = source.get('user:1');
if (stored != null) {
  // @ts-expect-error Untyped values are unknown until narrowed.
  const name: string = stored.name;
  void name;
}
const strings = source.get<string>('user:1');
export const maybeName: string | undefined = strings?.name;

declare const untypedProxy: RecordProxy;
export const value: Primitive | Primitive[] = untypedProxy.getValue('count');
// @ts-expect-error Untyped record values cannot be arbitrary objects.
untypedProxy.setValue({nested: true}, 'count');
declare const typedProxy: RecordProxy<{count: number}>;
export const count: number = typedProxy.getValue('count');

interface Params {
  id: string;
}
interface Props {
  onClose(): void;
}
interface ExtraProps {
  title: string;
}
export type Root = EntryPointComponent<
  Record<string, never>,
  Record<string, never>,
  Props,
  ExtraProps
>;
export type PageEntryPoint = EntryPoint<Root, Params>;
declare const entryPoint: PageEntryPoint;
entryPoint.getPreloadProps({id: 'user:1'});
// @ts-expect-error Entry-point parameters retain their declared field types.
entryPoint.getPreloadProps({id: 1});

type Query = {variables: {id: string}; response: {name: string}};
declare const environment: IEnvironment;
export const preloaded: PreloadedQuery<Query> = {
  kind: 'PreloadedQuery',
  environment,
  fetchKey: 1,
  fetchPolicy: 'store-or-network',
  name: 'UserQuery',
  variables: {id: 'user:1'},
  dispose() {},
  isDisposed: false,
};
declare const objectProps: object;
export const matchProps: Pick<MatchContainerProps, 'props'> = {
  props: objectProps,
};
export type FragmentKey = KeyType;
export type Refetch = RefetchFnDynamic<Query, FragmentKey>;

export const mock: MockEnvironment = createMockEnvironment();
export const resolvers: MockResolvers<{
  User: {name: string; profile: {age: number}};
}> = {
  User: () => ({profile: {age: 42}}),
};
export const deepResolvers: DeepMockResolvers = {User: () => ({name: 'Ada'})};
export const namespacedResolvers: MockPayloadGenerator.MockResolvers =
  deepResolvers;
export const invalidDefaults: MockResolvers = {
  // @ts-expect-error Default scalar resolvers retain their scalar types.
  ID: () => 42,
};
export const invalidResolvers: MockResolvers<{User: {name: string}}> = {
  // @ts-expect-error Typed mock resolvers reject invalid field types.
  User: () => ({name: 42}),
};
declare const operation: OperationDescriptor;
MockPayloadGenerator.generate(operation, resolvers);
export const response: GraphQLResponse = [{data: {}}];
export const operationResolver: OperationMockResolver = () => response;
