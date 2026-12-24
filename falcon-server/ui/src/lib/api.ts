// The one typed client every screen calls (adr/0002). A middleware gives each
// request the credentials lib/auth.ts holds and hands it a 401, so a screen
// deals only in the spec's own types and in `ApiError`.
import { type components, createFalconClient } from "../api/client";
import { apiHeaders, failureMessage, onUnauthorized, type Problem, token } from "./auth";

export type Schemas = components["schemas"];

export const api = createFalconClient({
  baseUrl: typeof location === "undefined" ? "http://localhost" : location.origin,
  credentials: "same-origin",
  // Looked up for each request, where the client would keep today's.
  fetch: (request) => fetch(request),
});

api.use({
  onRequest({ request }) {
    // openapi-fetch sets the content type of the body it serialised.
    for (const [name, value] of Object.entries(apiHeaders(request.method, token(), false))) {
      request.headers.set(name, value);
    }
    return request;
  },
  onResponse({ response }) {
    if (response.status === 401) onUnauthorized();
  },
});

/** A request the server refused, with the sentence to show for it. */
export class ApiError extends Error {
  readonly status: number;

  constructor(status: number, message: string) {
    super(message);
    this.name = "ApiError";
    this.status = status;
  }
}

interface Result<T> {
  data?: T;
  error?: unknown;
  response: Response;
}

/** What a request answered. Throws an `ApiError` when it was refused. */
export async function ok<T>(request: Promise<Result<T>>): Promise<NonNullable<T>> {
  const { data, error, response } = await request;
  if (response.ok) return data as NonNullable<T>;
  const problem = error !== null && typeof error === "object" ? (error as Problem) : null;
  const message = failureMessage(response.status, problem, response.headers.get("retry-after"));
  throw new ApiError(response.status, message);
}

/** The sentence to show for whatever a request threw. */
export function describeError(e: unknown): string {
  if (e instanceof ApiError) return e.message;
  // What `fetch` throws when there is no answer at all.
  if (e instanceof TypeError) return "The server cannot be reached.";
  return e instanceof Error ? e.message : String(e);
}

/** The most rows a list endpoint returns at once. */
export const PAGE = 500;

/** Every row of a list endpoint, a page at a time. */
export async function all<T>(
  page: (limit: number, offset: number) => Promise<T[]>,
  most = 20 * PAGE,
): Promise<T[]> {
  const rows: T[] = [];
  while (rows.length < most) {
    const next = await page(PAGE, rows.length);
    rows.push(...next);
    if (next.length < PAGE) break;
  }
  return rows;
}
