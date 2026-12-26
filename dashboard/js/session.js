// What a view remembers between visits.

/**
 * State that outlives a view switch, kept separately for each index: a query or
 * a document written for one index's fields means nothing against another's.
 * Returns a function from index name to that index's own mutable object.
 */
export function perIndex() {
  const byIndex = new Map();
  return (index) => {
    if (!byIndex.has(index)) byIndex.set(index, {});
    return byIndex.get(index);
  };
}
