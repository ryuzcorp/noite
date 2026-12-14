/** What every command shares: one line to stdout. Effect's own logger writes
 * to stderr with a level prefix, which reads as noise in CI. Commands that
 * need more (the git-push deploy's flags, the `/api/v1` reads) define it next to
 * the command itself, so this file stays dependency-free. */
import { Effect } from "effect";

/** One line to stdout — a command's output, not a log. Effect's own logger
 * writes to stderr with a level prefix, which reads as noise in CI. */
export const print = (line: string): Effect.Effect<void, never, never> =>
  Effect.sync(() => {
    process.stdout.write(`${line}\n`);
  });
