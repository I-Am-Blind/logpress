/**
 * A batching queue that cannot lose records quietly.
 *
 * OpenTelemetry JS ships `BatchLogRecordProcessor` and `BatchSpanProcessor`,
 * both of which discard on a full queue without telling anyone, and whose
 * own drop counter needs an application-wired `MeterProvider` to be
 * visible. This queue is written here instead:
 *
 *   - bounded by record count, like `@logpress/node`'s buffer;
 *   - full means the oldest record is dropped, never the newest, since the
 *     newest is the one describing whatever is going wrong right now;
 *   - every drop is counted in `stats().droppedRecords` and the first one warns;
 *   - export failures are counted and named too, so a draining queue looks
 *     different from one that is falling behind.
 *
 * It cannot survive a caller that emits a large burst without ever
 * yielding to the event loop: export needs a turn of the loop to complete,
 * so a synchronous million-record loop outruns any bounded queue. That is
 * a fact about Node, not about this code; the counter is how you find out.
 */
import { context } from "@opentelemetry/api";
import { ExportResultCode, suppressTracing, type ExportResult } from "@opentelemetry/core";

/** The part of an OTLP exporter this queue uses. Logs and spans both fit. */
export interface BatchExporter<T> {
  export(items: T[], resultCallback: (result: ExportResult) => void): void;
  shutdown(): Promise<void>;
  forceFlush?(): Promise<void>;
}

export interface BatchOptions {
  /** Hard bound on queued records. Over it, the oldest is dropped. */
  maxBufferRecords: number;
  /** Largest export handed to the exporter at once. */
  maxBatchRecords: number;
  /** Timer interval for draining a partly full queue. */
  flushIntervalMs: number;
  /** Exports allowed in flight at once. */
  maxConcurrentExports: number;
  /** How long `flush()` and `shutdown()` wait for the queue to empty. */
  drainTimeoutMs: number;
}

/** Everything this queue knows about itself, for `stats()`. */
export interface BatchCounters {
  buffered: number;
  dropped: number;
  sent: number;
  batches: number;
  exportFailures: number;
}

export class BoundedBatcher<T> {
  private readonly slots: Array<T | undefined>;
  private head = 0;
  private size = 0;
  private inFlight = 0;
  private timer: NodeJS.Timeout | null = null;
  private closed = false;
  private idle: Array<() => void> = [];

  private dropped = 0;
  private sent = 0;
  private batches = 0;
  private exportFailures = 0;

  constructor(
    private readonly exporter: BatchExporter<T>,
    private readonly options: BatchOptions,
    private readonly onDrop: () => void,
    private readonly onExportError: (error: Error) => void,
    private readonly onExportSuccess: () => void,
  ) {
    this.slots = new Array<T | undefined>(options.maxBufferRecords);
  }

  get counters(): BatchCounters {
    return {
      buffered: this.size,
      dropped: this.dropped,
      sent: this.sent,
      batches: this.batches,
      exportFailures: this.exportFailures,
    };
  }

  add(item: T): void {
    if (this.closed) return;

    if (this.size === this.slots.length) {
      // Drop the oldest: refusing the new record instead would keep a stale
      // queue and discard exactly the lines describing the incident that filled it.
      this.slots[this.head] = undefined;
      this.head = (this.head + 1) % this.slots.length;
      this.size--;
      this.dropped++;
      this.onDrop();
    }

    this.slots[(this.head + this.size) % this.slots.length] = item;
    this.size++;

    // Export a full batch immediately, and run the timer regardless: when
    // every export slot is busy, the timer is what picks the queue up again.
    if (this.size >= this.options.maxBatchRecords) this.drainOnce();
    this.startTimer();
  }

  /** Export everything queued and wait for every in-flight export to finish. */
  async flush(): Promise<void> {
    while (this.size > 0 && this.inFlight < this.options.maxConcurrentExports) this.drainOnce();
    await this.settle();
  }

  async shutdown(): Promise<void> {
    if (this.closed) return;
    await this.flush();
    this.closed = true;
    this.stopTimer();
    await this.exporter.shutdown().catch(() => {
      /* a failing shutdown must not become the application's problem */
    });
  }

  private take(): T[] {
    const n = Math.min(this.size, this.options.maxBatchRecords);
    const batch = new Array<T>(n);
    for (let i = 0; i < n; i++) {
      const at = (this.head + i) % this.slots.length;
      batch[i] = this.slots[at]!;
      this.slots[at] = undefined;
    }
    this.head = (this.head + n) % this.slots.length;
    this.size -= n;
    return batch;
  }

  private drainOnce(): void {
    if (this.size === 0 || this.inFlight >= this.options.maxConcurrentExports) return;
    const batch = this.take();
    this.inFlight++;
    this.batches++;

    let settled = false;
    const done = (result: ExportResult): void => {
      // An exporter that calls back twice must not corrupt the in-flight count.
      if (settled) return;
      settled = true;
      this.inFlight--;
      if (result.code === ExportResultCode.SUCCESS) {
        this.sent += batch.length;
        this.onExportSuccess();
      } else {
        this.exportFailures += batch.length;
        this.onExportError(result.error ?? new Error("export failed without a reason"));
      }
      if (this.inFlight === 0 && this.size === 0) this.wake();
      // Deferred, not called straight through: a synchronous exporter would
      // otherwise stack one frame per batch, overflowing on a large queue.
      if (this.size > 0) queueMicrotask(() => this.drainOnce());
    };

    try {
      // Tracing is suppressed for the export, since the exporter posts over
      // HTTP and the HTTP instrumentation is watching: an unsuppressed export
      // would produce a span, which would itself be exported, recursively.
      context.with(suppressTracing(context.active()), () => this.exporter.export(batch, done));
    } catch (error) {
      done({ code: ExportResultCode.FAILED, error: asError(error) });
    }
  }

  private startTimer(): void {
    if (this.timer !== null || this.closed) return;
    this.timer = setInterval(() => {
      if (this.size === 0) {
        this.stopTimer();
        return;
      }
      this.drainOnce();
    }, this.options.flushIntervalMs);
    // The SDK never holds the process open.
    this.timer.unref?.();
  }

  private stopTimer(): void {
    if (this.timer === null) return;
    clearInterval(this.timer);
    this.timer = null;
  }

  private wake(): void {
    const waiters = this.idle;
    this.idle = [];
    for (const resolve of waiters) resolve();
  }

  /** Resolve once nothing is queued and nothing is in flight, or on timeout. */
  private settle(): Promise<void> {
    if (this.size === 0 && this.inFlight === 0) return Promise.resolve();
    return new Promise<void>((resolve) => {
      const timer = setTimeout(resolve, this.options.drainTimeoutMs);
      timer.unref?.();
      this.idle.push(() => {
        clearTimeout(timer);
        resolve();
      });
    });
  }
}

function asError(v: unknown): Error {
  return v instanceof Error ? v : new Error(String(v));
}
