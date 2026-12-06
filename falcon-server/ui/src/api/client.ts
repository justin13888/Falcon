// The typed REST client (adr/0002): openapi-fetch over the types
// openapi-typescript generates into ./schema.ts from
// falcon-api/openapi.json. Regenerate with `mise run ui:gen-api`; never edit
// schema.ts by hand, `mise run ui:gen-api:check` fails when it drifts.
import createClient, { type Client, type ClientOptions } from "openapi-fetch";

import type { paths } from "./schema";

export type { components, operations, paths } from "./schema";

/** The Falcon API as typed by the committed OpenAPI document. */
export type FalconClient = Client<paths>;

/** A client whose paths, parameters, bodies and responses are the spec's. */
export function createFalconClient(options?: ClientOptions): FalconClient {
  return createClient<paths>(options);
}
