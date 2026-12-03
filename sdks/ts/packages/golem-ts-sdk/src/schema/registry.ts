// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

import type { SchemaWalker } from './codec';

// Registration must not depend on the compiler: vendor modules register during import.
const schemaWalkers = new Map<string, SchemaWalker>();

export function getSchemaWalker(vendor: string): SchemaWalker | undefined {
  return schemaWalkers.get(vendor);
}

export function registerSchemaWalker(vendor: string, walker: SchemaWalker): void {
  schemaWalkers.set(vendor, walker);
}

export function registeredVendors(): string[] {
  return Array.from(schemaWalkers.keys());
}
