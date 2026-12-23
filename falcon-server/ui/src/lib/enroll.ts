// The enrollment form of the faces screen (docs/cv/face.md "Enrollment"):
// reads the chosen photos and posts them to `POST /api/faces/enrollments`.
import type { components } from "../api/client";
import { apiFetch, failureMessage, type Problem } from "./auth";

/** What the form holds. */
export interface EnrollForm {
  name: string;
  /** The identity the photos join, or "" for a new one. */
  identityId: string;
  files: FileList;
}

/**
 * The form with nothing filled in. Its file list is empty rather than absent:
 * a file input ignores being assigned no list and keeps the files it shows.
 */
export function emptyForm(): EnrollForm {
  return { name: "", identityId: "", files: new DataTransfer().files };
}

/** A file as the bare base64 the API takes. */
async function base64(file: File): Promise<string> {
  let bytes: Uint8Array;
  try {
    bytes = new Uint8Array(await file.arrayBuffer());
  } catch {
    throw new Error(`cannot read ${file.name}`);
  }
  // In chunks: a call takes only so many arguments.
  let binary = "";
  for (let i = 0; i < bytes.length; i += 0x8000) {
    binary += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
  }
  return btoa(binary);
}

/** Enroll what `form` holds. Returns why that failed, or null once enrolled. */
export async function submitEnrollment(form: EnrollForm): Promise<string | null> {
  if (form.files.length === 0) return "Choose at least one photo.";
  try {
    const input: components["schemas"]["EnrollFace"] = {
      name: form.name,
      photos: await Promise.all(Array.from(form.files, base64)),
      ...(form.identityId === "" ? {} : { identity_id: form.identityId }),
    };
    const resp = await apiFetch("POST", "/api/faces/enrollments", input);
    if (resp.ok) return null;
    const problem = (await resp.json().catch(() => null)) as Problem | null;
    return failureMessage(resp.status, problem, null);
  } catch (e) {
    return e instanceof Error ? e.message : String(e);
  }
}
