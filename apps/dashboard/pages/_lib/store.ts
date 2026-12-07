// Reactive pairing state for components. The bearer itself stays in
// `session.ts` (in-memory only); this module holds no atoms at all — ilha
// forbids primitives outside a component render (ILHA001). Each component
// that branches on the session calls `readSession()` once, at the top
// level of its render: that creates one per-instance tick atom plus a
// `watch.once` registration, so pairing actions re-render every mounted
// reader without prop drilling. Registrations die with the component via
// the `watch.once` cleanup, so unmounted pages never wake.

import { atom, watch } from "ilha";

import { getSession, type Session } from "./session.ts";

const bumps = new Set<() => void>();

export function readSession(): Session | null {
  const tick = atom(0);
  watch.once(() => {
    const bump = (): void => {
      tick.update((count) => count + 1);
    };
    bumps.add(bump);
    return () => {
      bumps.delete(bump);
    };
  });
  tick();
  return getSession();
}

/** Wake every mounted `readSession` reader. Call after pair/exchange/unpair. */
export function bumpSession(): void {
  for (const bump of bumps) {
    bump();
  }
}
