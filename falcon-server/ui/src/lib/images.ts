// Where an `<img>` gets a still. A session cookie goes with any request the
// browser makes; an OIDC bearer token does not, so the still is fetched with
// it and shown from memory.
import { apiHeaders, token } from "./auth";

export interface ImageSource {
  url: string;
  release: () => void;
}

export async function imageSource(path: string): Promise<ImageSource> {
  const bearer = token();
  if (bearer === null) return { url: path, release: () => {} };
  const response = await fetch(path, { headers: apiHeaders("GET", bearer, false) });
  if (!response.ok) throw new Error(`HTTP ${response.status}`);
  const url = URL.createObjectURL(await response.blob());
  return { url, release: () => URL.revokeObjectURL(url) };
}

export const stillPath = (id: string): string => `/api/stills/${id}/image`;
