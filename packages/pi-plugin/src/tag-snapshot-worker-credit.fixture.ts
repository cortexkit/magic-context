export function holdTagSnapshotCredit() {
	const reached = Promise.withResolvers<void>();
	const credit = Promise.withResolvers<void>();
	return {
		reached: reached.promise,
		release: credit.resolve,
		async beforeAck() {
			reached.resolve();
			await credit.promise;
		},
	};
}
