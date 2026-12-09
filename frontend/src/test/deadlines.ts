/**
 * The deadline for one test. It leaves room for a loaded CI runner, where parallel workers and slow
 * imports stretch a correct test well past its time on an idle machine; a test that hangs still
 * fails, just later. Behavior delays stay in the timing module, not here.
 */
export const TEST_TIMEOUT_MS = 30_000;

/**
 * The deadline for one testing-library lookup (`findBy*`, `waitFor`), a third of the test deadline
 * so a lookup that never resolves fails with its own message before the test itself times out.
 */
export const ASYNC_UTIL_TIMEOUT_MS = TEST_TIMEOUT_MS / 3;
