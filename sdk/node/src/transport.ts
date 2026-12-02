import * as net from "node:net";
import type { Endpoint } from "./endpoint.ts";
import { FrameDecoder } from "./decoder.ts";
import { DIR_AGENT_TO_CLIENT, FRAME_ACK } from "./wire.ts";

export interface TransportOptions {
  endpoint: Endpoint;
  reconnectInitialMs: number;
  reconnectMaxMs: number;
  connectTimeoutMs: number;
  /** Stop writing when the socket has this many bytes queued in Node. */
  maxPendingBytes: number;
  /** Called once the socket is up; the client writes HELLO + registrations here. */
  onConnect: () => void;
  onDisconnect: () => void;
  onAck: (batchSeq: bigint) => void;
  /** Called at most once, ever, with a human readable reason. */
  onFirstFailure: (reason: string) => void;
}

/**
 * The socket half of the SDK.
 *
 * Guarantees, in order of importance: it never throws into the caller, never
 * blocks, and never lets a socket 'error' event go unhandled. A dead agent
 * costs one warning and then silence, with reconnects on capped exponential
 * backoff (docs/WIRE.md "Client behaviour").
 */
export class Transport {
  private socket: net.Socket | null = null;
  private decoder: FrameDecoder | null = null;
  private retryTimer: NodeJS.Timeout | null = null;
  private connectTimer: NodeJS.Timeout | null = null;
  private backoffMs: number;
  private closed = false;
  private warned = false;
  private connecting = false;

  connected = false;
  connects = 0;
  connectAttempts = 0;
  lastError: string | null = null;

  constructor(private readonly opts: TransportOptions) {
    this.backoffMs = opts.reconnectInitialMs;
  }

  start(): void {
    if (this.closed || this.connecting || this.connected || this.retryTimer !== null) return;
    this.connect();
  }

  /** Hold the event loop open (exit-time flush) / let it close again. */
  ref(): void {
    const s = this.socket;
    if (s && typeof s.ref === "function") s.ref();
  }

  unref(): void {
    const s = this.socket;
    if (s && typeof s.unref === "function") s.unref();
  }

  /** True when a write now would actually go somewhere and not pile up in Node. */
  get writable(): boolean {
    const s = this.socket;
    return (
      this.connected &&
      s !== null &&
      !s.destroyed &&
      s.writable &&
      s.writableLength < this.opts.maxPendingBytes
    );
  }

  /** Best effort, non-blocking. Returns false if the bytes were not accepted. */
  write(buf: Buffer): boolean {
    const s = this.socket;
    if (!this.connected || s === null || s.destroyed || !s.writable) return false;
    try {
      s.write(buf);
      return true;
    } catch (err) {
      this.fail(errText(err));
      return false;
    }
  }

  /** Resolves when Node has handed everything to the kernel, or after `timeoutMs`. */
  drain(timeoutMs: number): Promise<void> {
    const s = this.socket;
    if (!s || s.destroyed || s.writableLength === 0) return Promise.resolve();
    return new Promise<void>((resolve) => {
      let done = false;
      const finish = (): void => {
        if (done) return;
        done = true;
        clearTimeout(timer);
        s.removeListener("drain", finish);
        s.removeListener("close", finish);
        resolve();
      };
      const timer = setTimeout(finish, timeoutMs);
      if (typeof timer.unref === "function") timer.unref();
      s.once("drain", finish);
      s.once("close", finish);
    });
  }

  close(): void {
    this.closed = true;
    this.connected = false;
    this.clearTimers();
    const s = this.socket;
    this.socket = null;
    this.decoder = null;
    if (s) {
      s.removeAllListeners();
      s.on("error", () => {});
      try {
        s.destroy();
      } catch {
        /* never throw out of shutdown */
      }
    }
  }

  private connect(): void {
    this.connecting = true;
    this.connectAttempts++;
    const ep = this.opts.endpoint;
    let socket: net.Socket;
    try {
      socket =
        ep.kind === "unix"
          ? net.createConnection({ path: ep.path })
          : net.createConnection({ host: ep.host, port: ep.port });
    } catch (err) {
      this.connecting = false;
      this.fail(errText(err));
      return;
    }
    this.socket = socket;
    // The SDK must never hold the process open.
    if (typeof socket.unref === "function") socket.unref();
    socket.setNoDelay(true);

    // Registered before anything can emit: an unhandled 'error' would crash the host.
    socket.on("error", (err: unknown) => {
      if (this.socket !== socket) return;
      this.fail(errText(err));
    });

    socket.on("close", () => {
      if (this.socket !== socket) return;
      this.fail(this.lastError ?? "connection closed");
    });

    this.connectTimer = timer(() => {
      if (this.socket === socket && !this.connected) socket.destroy();
    }, this.opts.connectTimeoutMs);

    socket.on("connect", () => {
      if (this.socket !== socket) return;
      this.connecting = false;
      this.connected = true;
      this.connects++;
      this.backoffMs = this.opts.reconnectInitialMs;
      if (this.connectTimer) {
        clearTimeout(this.connectTimer);
        this.connectTimer = null;
      }
      const decoder = new FrameDecoder(
        (flags, type, payload) => this.onFrame(flags, type, payload),
        (err) => {
          // A malformed frame from the agent kills this connection only.
          this.lastError = err.message;
          socket.destroy();
        },
      );
      this.decoder = decoder;
      socket.on("data", (chunk: Buffer) => {
        if (this.socket !== socket) return;
        try {
          decoder.push(chunk);
        } catch {
          socket.destroy();
        }
      });
      try {
        this.opts.onConnect();
      } catch {
        /* client-side prologue must never take the process down */
      }
    });
  }

  private onFrame(flags: number, type: number, payload: Buffer): void {
    if ((flags & 1) !== DIR_AGENT_TO_CLIENT) return; // not for us; ignore
    if (type === FRAME_ACK && payload.length >= 8) {
      try {
        this.opts.onAck(payload.readBigUInt64LE(0));
      } catch {
        /* ignore */
      }
    }
    // CONTROL (0x82) and PONG (0x90) are accepted and ignored.
  }

  /** Single funnel for "the link is down": warn once, then reconnect quietly. */
  private fail(reason: string): void {
    this.lastError = reason;
    const wasConnected = this.connected;
    this.connected = false;
    this.connecting = false;
    const s = this.socket;
    this.socket = null;
    this.decoder = null;
    if (s) {
      s.removeAllListeners();
      s.on("error", () => {});
      try {
        s.destroy();
      } catch {
        /* ignore */
      }
    }
    if (this.connectTimer) {
      clearTimeout(this.connectTimer);
      this.connectTimer = null;
    }
    if (wasConnected) {
      try {
        this.opts.onDisconnect();
      } catch {
        /* ignore */
      }
    }
    if (!this.warned) {
      this.warned = true;
      try {
        this.opts.onFirstFailure(reason);
      } catch {
        /* ignore */
      }
    }
    this.scheduleReconnect();
  }

  private scheduleReconnect(): void {
    if (this.closed || this.retryTimer) return;
    const jitter = 0.75 + Math.random() * 0.5;
    const delay = Math.round(this.backoffMs * jitter);
    this.backoffMs = Math.min(this.backoffMs * 2, this.opts.reconnectMaxMs);
    this.retryTimer = timer(() => {
      this.retryTimer = null;
      if (!this.closed) this.connect();
    }, delay);
  }

  private clearTimers(): void {
    if (this.retryTimer) {
      clearTimeout(this.retryTimer);
      this.retryTimer = null;
    }
    if (this.connectTimer) {
      clearTimeout(this.connectTimer);
      this.connectTimer = null;
    }
  }
}

function timer(fn: () => void, ms: number): NodeJS.Timeout {
  const t = setTimeout(fn, ms);
  if (typeof t.unref === "function") t.unref();
  return t;
}

function errText(err: unknown): string {
  if (err && typeof err === "object") {
    const e = err as { code?: string; message?: string };
    if (e.code) return e.message ? `${e.code}: ${e.message}` : e.code;
    if (e.message) return e.message;
  }
  return String(err);
}
