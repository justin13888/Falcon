// The address of a camera as the wizard and the settings page take it. The
// API refuses a URL with credentials in it, so a pasted
// `rtsp://user:pass@host/…` is taken apart into the form's own fields.

export interface SplitUrl {
  url: string;
  username: string;
  password: string;
}

/** `text` without its credentials, decoded, or null when it has none. */
export function splitCredentials(text: string): SplitUrl | null {
  let url: URL;
  try {
    url = new URL(text.trim());
  } catch {
    return null;
  }
  if (url.username === "" && url.password === "") return null;
  const decode = (part: string) => {
    try {
      return decodeURIComponent(part);
    } catch {
      return part;
    }
  };
  const [username, password] = [decode(url.username), decode(url.password)];
  url.username = "";
  url.password = "";
  return { url: url.toString(), username, password };
}

/** The host part of a discovery reply's `address`, brackets kept for IPv6. */
export function hostOf(address: string): string {
  const port = address.lastIndexOf(":");
  if (address.startsWith("[")) return address.slice(0, address.indexOf("]") + 1);
  return port === -1 || address.indexOf(":") !== port ? address : address.slice(0, port);
}

/** The name a device gives itself in its ONVIF scopes, if it does. */
export function scopeName(scopes: string[]): string | null {
  for (const kind of ["name", "hardware"]) {
    const prefix = `onvif://www.onvif.org/${kind}/`;
    const scope = scopes.find((s) => s.startsWith(prefix));
    if (scope === undefined) continue;
    const name = scope.slice(prefix.length);
    try {
      return decodeURIComponent(name).replaceAll("_", " ");
    } catch {
      return name;
    }
  }
  return null;
}
