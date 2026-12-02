/**
 * Bounded, preallocated record buffer.
 *
 * Records are variable length and are stored back to back, never wrapped, in a
 * single preallocated byte array (a bip-buffer: the tail of the array is left
 * dead when a record does not fit and writing resumes at 0). A parallel ring of
 * offsets/lengths/timestamps lets the oldest record be dropped in O(1), which
 * is what docs/WIRE.md requires on overflow.
 *
 * Nothing here allocates after construction.
 */
export class RecordRing {
  readonly bytes: Buffer;
  readonly capBytes: number;
  readonly maxRecords: number;

  private readonly off: Int32Array;
  private readonly len: Int32Array;
  /** Milliseconds since `performance.timeOrigin`, one per record. */
  private readonly ts: Float64Array;

  /** Index of the oldest live record in the side ring. */
  private head = 0;
  /** Number of live records. */
  private n = 0;
  /** Byte offset of the oldest live record. */
  private headOff = 0;
  /** Next write offset. */
  private wpos = 0;
  /**
   * True when the live region wraps: records live in [headOff, cap) and in
   * [0, wpos). Tracked explicitly because `wpos === headOff` is otherwise
   * ambiguous between "full" and "empty".
   */
  private wrapped = false;
  /** Sum of live record lengths. */
  private used = 0;

  /** Records dropped because the buffer was full (docs/WIRE.md "drop oldest"). */
  droppedRecords = 0;
  /** Records refused because a single record exceeded the whole buffer. */
  oversizeRecords = 0;

  constructor(capBytes: number, maxRecords: number) {
    this.capBytes = capBytes;
    this.maxRecords = maxRecords;
    this.bytes = Buffer.allocUnsafe(capBytes);
    this.off = new Int32Array(maxRecords);
    this.len = new Int32Array(maxRecords);
    this.ts = new Float64Array(maxRecords);
  }

  get count(): number {
    return this.n;
  }

  get usedBytes(): number {
    return this.used;
  }

  /** Byte offset of the i-th oldest live record. */
  offsetAt(i: number): number {
    return this.off[(this.head + i) % this.maxRecords]!;
  }

  lengthAt(i: number): number {
    return this.len[(this.head + i) % this.maxRecords]!;
  }

  /** Timestamp (ms since performance.timeOrigin) of the i-th oldest record. */
  tsAt(i: number): number {
    return this.ts[(this.head + i) % this.maxRecords]!;
  }

  /**
   * Copy `n` bytes from `src` into the buffer, dropping oldest records until it
   * fits. Returns false only when the record cannot ever fit (larger than the
   * whole buffer), in which case nothing is stored.
   */
  push(src: Buffer, n: number, tsMs: number): boolean {
    if (n > this.capBytes) {
      this.oversizeRecords++;
      return false;
    }
    if (this.n === this.maxRecords) this.dropOldest();

    const cap = this.capBytes;
    for (;;) {
      if (this.n === 0) {
        this.reset();
        break;
      }
      if (this.wrapped) {
        // Free space is the gap [wpos, headOff).
        if (this.headOff - this.wpos >= n) break;
        this.dropOldest();
      } else {
        // Live bytes are [headOff, wpos): the tail first, then wrap to the head.
        if (cap - this.wpos >= n) break;
        if (this.headOff >= n) {
          this.wpos = 0; // wrap, leaving the tail dead until the head passes it
          this.wrapped = true;
          break;
        }
        this.dropOldest();
      }
    }

    const p = this.wpos;
    src.copy(this.bytes, p, 0, n);
    const slot = (this.head + this.n) % this.maxRecords;
    this.off[slot] = p;
    this.len[slot] = n;
    this.ts[slot] = tsMs;
    this.wpos = p + n;
    this.n++;
    this.used += n;
    if (this.n === 1) this.headOff = p;
    return true;
  }

  /** Pop the oldest record, keeping the wrap bookkeeping straight. */
  private advanceHead(): void {
    this.used -= this.len[this.head]!;
    this.head = (this.head + 1) % this.maxRecords;
    this.n--;
    if (this.n === 0) {
      this.reset();
      return;
    }
    this.headOff = this.off[this.head]!;
    // In the wrapped state the head lives above wpos; once it drops below,
    // every remaining record is in the low region and the wrap is gone.
    if (this.wrapped && this.headOff < this.wpos) this.wrapped = false;
  }

  private dropOldest(): void {
    if (this.n === 0) return;
    this.advanceHead();
    this.droppedRecords++;
  }

  private reset(): void {
    this.head = 0;
    this.n = 0;
    this.used = 0;
    this.headOff = 0;
    this.wpos = 0;
    this.wrapped = false;
  }

  /** Remove the `k` oldest records after they have been handed to the socket. */
  shift(k: number): void {
    for (let i = 0; i < k && this.n > 0; i++) this.advanceHead();
  }

  clear(): void {
    this.shift(this.n);
  }
}
