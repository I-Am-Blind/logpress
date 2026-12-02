// What an error sentence means for the next step offered beside it. Pure.

/**
 * Whether an error says the open folder cannot be read as a store at all: it
 * is gone, it never was one, or it lost its meta.db. Choosing another folder
 * is then the way on, not trying again.
 */
export function storeUnreadable(message) {
  return /not a logpress|does not exist|store folder is gone|meta\.db/i.test(String(message ?? ""));
}

/** The sentence for a store whose folder has gone since it was opened. */
export function storeGone(path) {
  return `The store folder is gone. It was at ${path}.`;
}
