/** Endpoint resolution: docs/WIRE.md "Transport". */
export type Endpoint =
  | { kind: "unix"; path: string; label: string }
  | { kind: "tcp"; host: string; port: number; label: string };

/**
 * The default socket path. One agent per host serves every process on it, so
 * the path does not vary by service: the service name travels in HELLO.
 */
export const DEFAULT_SOCKET_PATH =
  process.platform === "win32" ? "\\\\.\\pipe\\logpress" : "/tmp/logpress.sock";

export function defaultEndpoint(): Endpoint {
  return { kind: "unix", path: DEFAULT_SOCKET_PATH, label: `unix:${DEFAULT_SOCKET_PATH}` };
}

/**
 * Parses a `LOGPRESS_ENDPOINT`-style string: `unix:/path/to.sock` or
 * `tcp:host:port`. Returns null when the string is unusable; a typo degrades
 * to the default instead of throwing.
 */
export function parseEndpoint(spec: string): Endpoint | null {
  const s = spec.trim();
  if (s.startsWith("unix:")) {
    const path = s.slice(5);
    if (path.length === 0) return null;
    return { kind: "unix", path, label: `unix:${path}` };
  }
  if (s.startsWith("tcp:")) {
    const rest = s.slice(4);
    const i = rest.lastIndexOf(":");
    if (i <= 0) return null;
    const host = rest.slice(0, i).replace(/^\[|\]$/g, "");
    const port = Number(rest.slice(i + 1));
    if (!Number.isInteger(port) || port <= 0 || port > 65535) return null;
    return { kind: "tcp", host, port, label: `tcp:${host}:${port}` };
  }
  return null;
}

/** Option > LOGPRESS_ENDPOINT > default. Never throws. */
export function resolveEndpoint(override?: string): Endpoint {
  const raw = override ?? process.env["LOGPRESS_ENDPOINT"];
  if (raw != null && raw !== "") {
    const parsed = parseEndpoint(raw);
    if (parsed) return parsed;
  }
  return defaultEndpoint();
}
