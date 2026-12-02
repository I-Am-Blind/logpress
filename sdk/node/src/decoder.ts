import { FRAME_HEADER_LEN, MAX_FRAME_LEN } from "./wire.ts";

export type FrameHandler = (flags: number, type: number, payload: Buffer) => void;
export type DecodeErrorHandler = (err: Error) => void;

/**
 * Incremental frame decoder.
 *
 * The transport is stream oriented: frames may be split across any number of
 * chunks or coalesced into one, so this buffers until a full frame is available
 * (docs/WIRE.md "Transport"). A declared length above the 16 MiB maximum, or a
 * reserved flag bit set, is a protocol error: the decoder stops and reports it,
 * and the caller closes the connection.
 *
 * The `payload` handed to the handler is a view into the decoder's own buffer
 * and is only valid for the duration of the callback.
 */
export class FrameDecoder {
  private buf: Buffer;
  private start = 0;
  private end = 0;
  private failed = false;

  constructor(
    private readonly onFrame: FrameHandler,
    private readonly onError: DecodeErrorHandler = () => {},
    private readonly maxFrameLen: number = MAX_FRAME_LEN,
    initialCapacity = 8192,
  ) {
    this.buf = Buffer.allocUnsafe(initialCapacity);
  }

  /** Bytes currently held back waiting for the rest of a frame. */
  get pending(): number {
    return this.end - this.start;
  }

  push(chunk: Buffer): void {
    if (this.failed) return;
    this.append(chunk);

    for (;;) {
      const avail = this.end - this.start;
      if (avail < 4) break;
      const len = this.buf.readUInt32LE(this.start);
      if (len < 2 || len > this.maxFrameLen) {
        this.fail(new Error(`logpress: invalid frame length ${len}`));
        return;
      }
      if (avail < 4 + len) {
        // Grow eagerly so a large frame is not copied repeatedly.
        this.reserve(4 + len);
        break;
      }
      const flags = this.buf[this.start + 4]!;
      const type = this.buf[this.start + 5]!;
      if ((flags & 0xfe) !== 0) {
        this.fail(new Error(`logpress: reserved flag bits set (0x${flags.toString(16)})`));
        return;
      }
      const payloadStart = this.start + FRAME_HEADER_LEN;
      const payloadEnd = this.start + 4 + len;
      this.start = payloadEnd;
      try {
        this.onFrame(flags, type, this.buf.subarray(payloadStart, payloadEnd));
      } catch (err) {
        this.onError(err instanceof Error ? err : new Error(String(err)));
      }
    }

    if (this.start === this.end) {
      this.start = 0;
      this.end = 0;
    } else if (this.start > 0 && this.start >= this.buf.length >> 1) {
      this.buf.copyWithin(0, this.start, this.end);
      this.end -= this.start;
      this.start = 0;
    }
  }

  private fail(err: Error): void {
    this.failed = true;
    this.start = 0;
    this.end = 0;
    this.onError(err);
  }

  private append(chunk: Buffer): void {
    this.reserve(this.end - this.start + chunk.length);
    chunk.copy(this.buf, this.end);
    this.end += chunk.length;
  }

  /** Make room for `need` bytes of live data, compacting or growing. */
  private reserve(need: number): void {
    if (this.buf.length - this.end >= need - (this.end - this.start)) return;
    const live = this.end - this.start;
    if (this.buf.length >= need) {
      this.buf.copyWithin(0, this.start, this.end);
      this.start = 0;
      this.end = live;
      return;
    }
    let cap = this.buf.length;
    while (cap < need) cap *= 2;
    const next = Buffer.allocUnsafe(cap);
    this.buf.copy(next, 0, this.start, this.end);
    this.buf = next;
    this.start = 0;
    this.end = live;
  }
}
