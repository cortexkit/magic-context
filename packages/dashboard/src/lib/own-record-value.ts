export function ownRecordValue<T>(
  record: Readonly<Record<string, T>> | undefined,
  key: string,
): T | undefined {
  // biome-ignore lint/suspicious/noPrototypeBuiltins: The dashboard targets ES2021, before Object.hasOwn.
  return record && Object.prototype.hasOwnProperty.call(record, key) ? record[key] : undefined;
}
