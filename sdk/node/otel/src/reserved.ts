/**
 * Attribute keys that mean something to logpress.
 *
 * Both travel as ordinary OTLP string attributes, readable by any collector
 * or backend. `docs/ANOMALY-ATTRIBUTES.md` is the normative description.
 *
 * `{OriginalFormat}` is OpenTelemetry .NET's convention: the message
 * template goes there, with its arguments as named attributes. logpress
 * reads it to store the template once instead of once per line, and
 * re-renders it to check the message it gives back matches what was sent.
 */

/** The message template a record was rendered from. */
export const ORIGINAL_FORMAT = "{OriginalFormat}";

/** Which kind of declared anomaly a record carries. Absent on ordinary logs. */
export const ANOMALY_CLASS = "logpress.anomaly.class";

/** The declared name, stable across occurrences: what history is keyed on. */
export const ANOMALY_NAME = "logpress.anomaly.name";

/** Invariants only: whether the invariant held on this occurrence. */
export const ANOMALY_HELD = "logpress.anomaly.held";

/** Baselines only: the observed value. */
export const ANOMALY_VALUE = "logpress.anomaly.value";

export type AnomalyClass = "invariant" | "checkpoint" | "baseline";

/**
 * Message templates for the three declared-anomaly records.
 *
 * The holes name the reserved attributes, so the rendered line reads for a
 * human while the values stay typed and queryable for a machine; logpress
 * stores one template per class, not one string per occurrence.
 */
export const INVARIANT_HELD = `invariant {${ANOMALY_NAME}} held`;
export const INVARIANT_VIOLATED = `invariant {${ANOMALY_NAME}} violated`;
export const CHECKPOINT = `checkpoint {${ANOMALY_NAME}}`;
export const BASELINE = `baseline {${ANOMALY_NAME}} {${ANOMALY_VALUE}}`;
